//! `hotl acp` — the ACP-shaped protocol surface (M4).
//!
//! A JSON-RPC 2.0 line protocol over stdio that drives the *same* engine the
//! REPL does: an editor or orchestrator is just another client of
//! `SessionHandle`. One session per connection (process-per-session — the
//! orchestrator pattern). Model output and tool status
//! arrive as `session/update` notifications carrying a `schema_version`
//! (Tier-1 stable, not a side-channel); permission asks are
//! `session/request_permission` round-trips to the client.

use std::collections::HashMap;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use hotl_engine::{AskReply, EngineEvent, Outcome, SessionHandle};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::acp_ext::codes;
use crate::wire::{OutcomeFrameOf, UsageFrameOf};
use hotl_rpc::ErrorObject;
use hotl_wire::acp::{
    AgentCapabilities, AuthMethod, AuthenticateRequest, CancelNotification, CloseSessionRequest,
    ConfigOptionUpdate, Cost, CurrentModeUpdate, Implementation, InitializeRequest,
    InitializeResponse, ListSessionsRequest, ListSessionsResponse, LoadSessionRequest,
    LoadSessionResponse, McpCapabilities, McpServer, NewSessionRequest, NewSessionResponse, Notice,
    NoticeSeverity, PromptCapabilities, PromptRequest, PromptResponse, RequestPermissionRequest,
    ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities, SessionInfo,
    SessionInfoUpdate, SessionNotification, SessionRowMeta, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    TurnErrorData, UsageUpdate,
};
use hotl_wire::ext::{
    Ack, AcpOnlyUpdate, ChildRow, GoalAck, GrantRow, HostRow, HotlInit, JobRow, JobState,
    MemoryEntryRow, ModelAck, Queued, ReloadAck, ReloadSessionAck, RequestQuestionParams,
    RosterEntry, RuleRow, StoppedAck, TurnMeta, META_INIT, META_MODEL, META_OPEN, META_OUTPUT,
    META_OUTPUT_SCHEMA, META_SESSION, META_TURN,
};

mod writer;
pub(crate) use writer::*;
mod parked;
pub(crate) use parked::*;
mod events;
use events::*;
mod session;
use session::*;
mod handlers;
use handlers::*;

pub const ACP_PROTOCOL_VERSION: u16 = 1;

pub const ACP_SCHEMA_CHECKED: &str = "agent-client-protocol-schema 1.18.0";

pub const EXTENSION_METHODS: &[&str] = &[
    "_hotl/session/fork",
    "_hotl/session/rename",
    "_hotl/session/set_color",
    "_hotl/session/set_goal",
    "_hotl/session/remember",
    "_hotl/session/steer",
    "_hotl/session/shell_note",
    "_hotl/session/fold",
    "_hotl/session/reload_config",
    "_hotl/session/aside",
    "_hotl/session/context",
    "_hotl/session/workflows",
    "_hotl/session/jobs",
    "_hotl/session/jobs/stop",
    "_hotl/session/children",
    "_hotl/session/children/stop",
    "_hotl/session/permissions",
    "_hotl/session/permissions/forget",
    "_hotl/session/stop",
    "_hotl/session/update",
    "_hotl/session/request_question",
];

pub const META_METHODS: &str = "hotl.dev/methods";

pub(crate) const STREAM_QUEUE_LINES: usize = 64;

pub(crate) const REPLY_QUEUE_BYTES: usize = 128 * 1024 * 1024;

pub const ACP_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// JSON-RPC ids of in-flight prompt requests, answered in order on TurnDone
/// (the engine queues overlapping prompts and finishes them FIFO).
type PendingPrompt = Arc<std::sync::Mutex<PromptBook>>;

#[derive(Default)]
struct PromptBook {
    next_tag: u64,
    ids: HashMap<u64, Value>,
    current: Vec<u64>,
    cancelled: std::collections::HashSet<u64>,
    schemas: HashMap<u64, SchemaAsk>,
}

struct SchemaAsk {
    schema: Arc<Value>,
    validator: jsonschema::Validator,
    retries: u32,
    usage: hotl_types::TokenUsage,
}

fn output_schema(
    meta: Option<&hotl_wire::acp::Meta>,
) -> Result<Option<(Value, jsonschema::Validator)>, String> {
    let Some(schema) = meta.and_then(|m| m.get(META_OUTPUT_SCHEMA)) else {
        return Ok(None);
    };
    if !schema.is_object() {
        return Err("a schema must be a JSON object".into());
    }
    let validator = jsonschema::validator_for(schema).map_err(|e| e.to_string())?;
    Ok(Some((schema.clone(), validator)))
}

fn check_output(validator: &jsonschema::Validator, text: &str) -> Result<Value, String> {
    hotl_workflow::structured::validate(validator, text)
}

fn lock_prompts(book: &PendingPrompt) -> std::sync::MutexGuard<'_, PromptBook> {
    book.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn answer_dropped(
    writer: &Writer,
    book: PendingPrompt,
    dropped: oneshot::Receiver<Vec<u64>>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let writer = writer.linked();
    async move {
        let Ok(tags) = dropped.await else {
            return;
        };
        for tag in tags {
            let id = {
                let mut b = lock_prompts(&book);
                b.cancelled.remove(&tag);
                b.schemas.remove(&tag);
                b.ids.remove(&tag)
            };
            if let Some(id) = id {
                reply_cancelled(&writer, id).await;
            }
        }
    }
}

fn answer_refused(
    writer: &Writer,
    book: PendingPrompt,
    tag: u64,
    refused: oneshot::Receiver<String>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let writer = writer.linked();
    async move {
        let Ok(reason) = refused.await else {
            return;
        };
        let id = {
            let mut b = lock_prompts(&book);
            b.cancelled.remove(&tag);
            b.schemas.remove(&tag);
            b.current.retain(|t| *t != tag);
            b.ids.remove(&tag)
        };
        if let Some(id) = id {
            reply_err(&writer, id, codes::NOT_QUEUED, &reason).await;
        }
    }
}

async fn reply_cancelled(writer: &Writer, id: Value) {
    reply_ok(
        writer,
        id,
        &PromptResponse {
            stop_reason: hotl_wire::acp::StopReason::Cancelled,
            meta: None,
        },
    )
    .await;
}

/// How much of a forked-from session's projection the fork keeps.
///
/// `Items` is the stored coordinate — the same one `BranchMove { keep_items }`
/// replays against (`items.truncate(n)`). `Turns` is a *resolver* on top of it,
/// never a second stored coordinate: raw item indices are unusable by hand
/// (compaction digests, tool-result batches and synthetic items all count),
/// but the log must record the coordinate replay understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepSpec {
    All,
    Items(usize),
    Turns(usize),
}

/// What `-w`/`--worktree` asked for (0065): a branch by name, or one derived
/// from the session id (`hotl/<id>`), which only exists once the log does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeArg {
    Derived,
    Named(String),
}

impl WorktreeArg {
    /// How `hotl bg` spells it to `hotl serve`, and the ACP `worktree`
    /// param: a derived request and an absent flag must differ on the wire.
    pub(crate) fn wire(&self) -> &str {
        match self {
            Self::Derived => "@derived",
            Self::Named(n) => n,
        }
    }

    pub(crate) fn from_wire(raw: &str) -> Self {
        match raw {
            "@derived" => Self::Derived,
            n => Self::Named(n.to_string()),
        }
    }

    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Derived => None,
            Self::Named(n) => Some(n),
        }
    }
}

/// What a client asked the factory to produce.
pub enum SessionSpec {
    New {
        name: Option<String>,
        /// `-w [name]` (0065): open a git worktree for this session.
        worktree: Option<WorktreeArg>,
        ephemeral: bool,
        cwd: std::path::PathBuf,
        mcp: Vec<hotl_mcp::config::ServerConfig>,
    },
    Load {
        session_id: String,
        name: Option<String>,
        /// `--no-worktree` (0065): reopen in the main checkout, tombstone the
        /// chain's worktree.
        no_worktree: bool,
        cwd: std::path::PathBuf,
        replay: bool,
        mcp: Vec<hotl_mcp::config::ServerConfig>,
    },
    /// A **new** session seeded with another's projection — optionally only a
    /// prefix of it — pinned to that session's fork-time tip. Unlike `Load`,
    /// the parent may still be live: the pin plus the fork's own `BranchMove`
    /// freeze the inherited history whatever the parent does next.
    Fork {
        session_id: String,
        keep: KeepSpec,
        name: Option<String>,
        /// `-w [name]` on a fork opens a new worktree from `HEAD` and does not
        /// inherit the parent's (0065).
        worktree: Option<WorktreeArg>,
        cwd: std::path::PathBuf,
        mcp: Vec<hotl_mcp::config::ServerConfig>,
    },
}

/// A session the factory opened: the handle plus its display name (the one
/// just given, or inherited from the resumed chain).
pub struct SessionOpen {
    pub handle: SessionHandle,
    pub name: Option<String>,
    /// The session's git worktree as `(path, branch)` (0065); the open reply's
    /// `worktree`. Absent for a main-checkout session.
    pub worktree: Option<(String, String)>,
    /// The worktree's lock, held for the session's life: dropping it on a
    /// clean close is what unlocks (0065 T7). `None` without a worktree.
    pub lease: Option<hotl_store::worktree::Leased>,
    pub color: Option<String>,
    /// This session's effective permission mode at open (inherited-and-coerced
    /// on resume, else the configured default).
    /// INVARIANT: equals what the engine's `Rules` will actually enforce.
    /// Enforced by `tests/acp_protocol.rs::the_session_reports_its_effective_mode`.
    pub mode: String,
    /// Plan mode at open — the axis orthogonal to `mode`, inherited from the
    /// resumed chain (a `PlanSet`, or a legacy `mode: "plan"`) else the config
    /// default.
    pub plan: bool,
    /// The session's resolved starting effort (env > config > the 0030
    /// `xhigh` default on catalogued Anthropic), display-only: what a bare
    /// `/effort` reports when the user has set nothing. `None` = the model
    /// gets no depth field (uncatalogued model, nothing configured).
    pub default_effort: Option<String>,
    /// The per-phase effort schedule, pre-rendered (`plan xhigh \u{b7} implement
    /// high`), or `None` when one rung governs the session (0059 T1). The
    /// client shows it beside the effort so a rung that moves between turns
    /// is explained rather than mysterious.
    pub effort_schedule: Option<String>,
    /// The active goal at open (0034): resume restores it, a fork never
    /// does, a fresh session has none.
    pub goal: Option<String>,
    /// The inherited todo list at open (0040): resume restores it into the
    /// engine's Head, so the client renders the same list or it lies by
    /// omission (§5.7). Empty for a fresh session.
    pub todos: Vec<hotl_types::Todo>,
    /// The effective effort the engine will run (0040): `None` = never set
    /// (client falls back to `default_effort`), `Some(None)` =
    /// inherited-cleared, `Some(Some(l))` = inherited-set. Mirrors
    /// `effort_changed`'s encoding — collapsing the tri-state would make a
    /// cleared setting indistinguishable from one never made.
    pub effort: Option<Option<String>>,
    /// The memory dial (0069) as its config word, so a console can label it
    /// and refuse `/remember <note>` locally under `read-only`. `None` on a
    /// factory that has no dial (tests).
    pub memory_mode: Option<String>,
    /// The lineage log's model when it differs from the running model (0040) —
    /// resume re-derives the model from config, and a silent switch under an
    /// inherited transcript is a §5.7 lie.
    pub previous_model: Option<String>,
    /// The **store** session id — what `hotl_store::replay_chain` resolves and
    /// what `SessionSpec::Load` takes. `_hotl/session/reload_config` resumes through
    /// this.
    pub session_id: String,
    /// Per-session startup notices (an instruction file cut at the cap,
    /// 0070 T9). The open reply carries them as `warnings`; the client shows
    /// each as a notice.
    pub warnings: Vec<String>,
    pub mcp_warnings: Vec<String>,
    /// The generated title a resume restored (0071 T4); the open reply
    /// carries it as `title` (absent when none). A name outranks it.
    pub title: Option<String>,
    /// The `provider/model` this session runs when it is not the process
    /// default (a resumed `/model` switch; 0067). The open reply's `model`.
    pub model: Option<String>,
    pub history: Vec<hotl_types::Item>,
}

/// Builds a session per the client's request. The real binary wires engine
/// deps here; tests inject a scripted-provider session.
pub type SessionFactory = Box<dyn FnMut(SessionSpec) -> Result<SessionOpen, String> + Send>;

/// Rebuilds the factory (and what `initialize` advertises) from a freshly-read
/// `config.toml`, plus any warnings that read produced. This is the whole of
/// `_hotl/session/reload_config`'s engine knowledge: the protocol layer never learns
/// how a scaffold is built, only that one can be rebuilt.
///
/// `Send` because `hotl tui` `tokio::spawn`s `serve`.
pub type Reload = Box<
    dyn FnMut() -> BoxFuture<'static, Result<(SessionFactory, ServerInfo, Vec<String>), String>>
        + Send,
>;

/// `session/set_model`'s engine knowledge (0067): turn `provider/model` (or
/// `default`) into a switch the engine can install, validating the provider
/// half and the key the way startup does. `None` on connections that cannot
/// switch. Returns the switch and any warnings (an uncatalogued model, say).
pub type ModelResolver =
    Arc<dyn Fn(&str) -> Result<(hotl_engine::ModelSwitch, Vec<String>), String> + Send + Sync>;

/// One skill as `initialize` advertises it. The description is client-facing
/// only — front ends render it in the `/` completion menu. Content still
/// enters context only when asked for: the always-sent tool description
/// (`hotl_tools::skills::SkillTool`'s `describe`) omits it — the model sees
/// it only when it calls the skill tool itself.
#[derive(Debug, Clone)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

/// One saved workflow recipe (0044) as `initialize` advertises it — the same
/// client-facing shape as [`SkillInfo`], so `/<name>` completes and dispatches
/// without the client walking `<config_dir>/workflows`.
#[derive(Debug, Clone)]
pub struct WorkflowInfo {
    pub name: String,
    pub description: String,
}

/// What `serve` advertises to a client before any session exists. Bundled
/// rather than passed positionally: `serve` is already at the argument count
/// where this workspace reaches for `#[allow(clippy::too_many_arguments)]`.
#[derive(Clone)]
pub struct ServerInfo {
    pub skills: Vec<SkillInfo>,
    pub workflows: Vec<WorkflowInfo>,
    pub workflows_report: fn() -> Value,
    /// The configured permission mode a new session starts in, already run
    /// through `enforced_mode`. Clients render it; they never infer it.
    pub default_mode: String,
    /// Whether a new session starts with the plan overlay on.
    pub default_plan: bool,
    /// Model context window in tokens — what a UI's fullness gauge divides by.
    pub context_window: u64,
    /// The stream idle watchdog in seconds (0071 T2) — what the strip's
    /// `stalled … · retry at Ns` names.
    pub stream_idle_secs: u64,
    /// How `session/set_model` resolves a spec (0067); `None` = unsupported.
    pub model_resolver: Option<ModelResolver>,
    pub key_available: bool,
    pub sessions_dir: Option<std::path::PathBuf>,
    pub fallback_models: Vec<String>,
    /// The session's primary model — prices `turn_done`'s `usage.cost_usd`
    /// (Task 5 cost telemetry). One process serves one model for its whole
    /// lifetime (process-per-session), so this is fixed for every
    /// `session/new` and `session/load` this connection sees; a fallback
    /// model used mid-turn is still priced as this one (see
    /// `wire::UsageFrame::of`).
    pub model: String,
}

impl std::fmt::Debug for ServerInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerInfo")
            .field("model", &self.model)
            .field("default_mode", &self.default_mode)
            .field("default_plan", &self.default_plan)
            .field("context_window", &self.context_window)
            .field("stream_idle_secs", &self.stream_idle_secs)
            .field("skills", &self.skills.len())
            .field("workflows", &self.workflows.len())
            .field("model_resolver", &self.model_resolver.is_some())
            .finish()
    }
}

/// The `skills` array `initialize` and `config_reloaded` both carry.
fn skill_roster(info: &ServerInfo) -> Vec<RosterEntry> {
    info.skills
        .iter()
        .map(|s| RosterEntry {
            name: s.name.clone(),
            description: s.description.clone(),
        })
        .collect()
}

/// The `workflows` array beside it (0044) — additive, same shape.
fn workflow_roster(info: &ServerInfo) -> Vec<RosterEntry> {
    info.workflows
        .iter()
        .map(|w| RosterEntry {
            name: w.name.clone(),
            description: w.description.clone(),
        })
        .collect()
}

/// Drive the protocol over one connection until the client hangs up.
///
/// `reload` grants the connection the ability to rebuild its engine from
/// `config.toml` mid-flight (`_hotl/session/reload_config`). `None` is a connection
/// without that capability, and the method then answers with an explicit
/// error — never a silent no-op, which a client would read as a reload that
/// happened.
pub async fn serve(
    read: impl AsyncRead + Send + Unpin + 'static,
    write: impl AsyncWrite + Send + Unpin + 'static,
    factory: SessionFactory,
    info: ServerInfo,
    reload: Option<Reload>,
    write_timeout: Option<std::time::Duration>,
) -> ServeEnd {
    let writer = Writer::with_timeout(write, write_timeout);
    let outbox = writer.outbox.clone();
    let mut connection = Connection::new(writer, factory, info, reload);
    let mut reader = hotl_rpc::LineReader::new(read, hotl_rpc::SERVER_LINE_MAX);
    let closing = outbox.closing();
    tokio::pin!(closing);
    let mut watching = true;
    let end = loop {
        let line = tokio::select! {
            biased;
            () = &mut closing, if watching => {
                match serve_end(outbox.closed()) {
                    Some(end) => break end,
                    None => {
                        watching = false;
                        continue;
                    }
                }
            }
            line = reader.next() => line,
        };
        match incoming(line) {
            ClientLine::Message(msg) => connection.on_message(&msg).await,
            ClientLine::Refused(reply) => send(&connection.writer, &reply).await,
            ClientLine::End => break ServeEnd::InputClosed,
        }
    };
    connection
        .close(hotl_engine::hooks::NOTIFICATION_TIMEOUT)
        .await;
    connection.wait_ending().await;
    if end == ServeEnd::InputClosed {
        connection.writer.drained(CLOSE_GRACE).await;
    }
    end
}

pub(crate) const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeEnd {
    InputClosed,
    ClientNotReading,
    RepliesNotRead,
}

fn serve_end(closed: Option<hotl_rpc::Closed>) -> Option<ServeEnd> {
    match closed {
        Some(hotl_rpc::Closed::InputClosed(_)) => None,
        Some(hotl_rpc::Closed::NotReading) => Some(ServeEnd::RepliesNotRead),
        _ => Some(ServeEnd::ClientNotReading),
    }
}

pub(crate) enum ClientLine {
    Message(Value),
    Refused(Value),
    End,
}

pub(crate) fn incoming(line: std::io::Result<hotl_rpc::Line>) -> ClientLine {
    let bytes = match line {
        Ok(hotl_rpc::Line::Message(bytes)) => bytes,
        Ok(hotl_rpc::Line::TooLong { .. }) => {
            return refused(
                codes::INVALID_REQUEST,
                &format!(
                    "message too large: over {} bytes on one line",
                    hotl_rpc::SERVER_LINE_MAX
                ),
            )
        }
        Ok(hotl_rpc::Line::Eof) | Err(_) => return ClientLine::End,
    };
    match hotl_rpc::decode_object(&bytes) {
        Ok(fields) => ClientLine::Message(Value::Object(fields)),
        Err(hotl_rpc::Malformed::Batch) => {
            refused(codes::INVALID_REQUEST, "batch requests are not supported")
        }
        Err(hotl_rpc::Malformed::NotAnObject) => {
            refused(codes::INVALID_REQUEST, "invalid request: not a JSON object")
        }
        Err(hotl_rpc::Malformed::NotJson) => refused(
            codes::PARSE_ERROR,
            "parse error: the line is not valid JSON",
        ),
    }
}

fn refused(code: i64, message: &str) -> ClientLine {
    ClientLine::Refused(
        json!({"jsonrpc": "2.0", "id": null, "error": ErrorObject::new(code, message)}),
    )
}

pub(crate) struct Connection {
    writer: Writer,
    factory: SessionFactory,
    info: ServerInfo,
    reload: Option<Reload>,
    client_caps: ClientCaps,
    parked: ParkedMap,
    session: Option<SessionState>,
    run_signal: Option<RunSignal>,
    ending: Vec<tokio::task::JoinHandle<()>>,
}

#[derive(Clone, Default)]
pub(crate) struct RunSignal {
    pub turn_active: Arc<std::sync::atomic::AtomicBool>,
    pub changed: Arc<tokio::sync::Notify>,
}

impl RunSignal {
    fn turn(&self, active: bool) {
        self.turn_active
            .store(active, std::sync::atomic::Ordering::SeqCst);
    }

    fn turn_is_active(&self) -> bool {
        self.turn_active.load(std::sync::atomic::Ordering::SeqCst)
    }
}

pub(crate) struct Hosted {
    pub(crate) handle: SessionHandle,
    pub(crate) session_id: String,
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) effort: Option<String>,
    pub(crate) caps: ClientCaps,
    pub(crate) signal: Option<RunSignal>,
    pub(crate) open: Option<HostedOpen>,
}

pub struct HostedOpen {
    pub mode: String,
    pub plan: bool,
    pub model: Option<String>,
    pub store_id: String,
    pub lease: Option<hotl_store::worktree::Leased>,
}

impl Connection {
    pub(crate) fn new(
        writer: Writer,
        factory: SessionFactory,
        info: ServerInfo,
        reload: Option<Reload>,
    ) -> Self {
        Connection {
            writer,
            factory,
            info,
            reload,
            client_caps: ClientCaps::default(),
            parked: ParkedMap::default(),
            session: None,
            run_signal: None,
            ending: Vec::new(),
        }
    }

    pub(crate) fn hosting(writer: Writer, info: ServerInfo, hosted: Hosted) -> Self {
        let factory: SessionFactory =
            Box::new(|_| Err("this connection hosts one session that is already open".into()));
        let mut connection = Connection::new(writer, factory, info, None);
        connection.client_caps = hosted.caps;
        connection.run_signal = hosted.signal.clone();
        let (mode, plan, model, store_id, lease) = match hosted.open {
            Some(open) => (
                open.mode,
                open.plan,
                open.model.unwrap_or_else(|| connection.info.model.clone()),
                open.store_id,
                open.lease,
            ),
            None => (
                connection.info.default_mode.clone(),
                connection.info.default_plan,
                connection.info.model.clone(),
                hosted.session_id.clone(),
                None,
            ),
        };
        let config = Arc::new(std::sync::Mutex::new(crate::acp_map::ConfigState {
            model,
            plan,
            effort: hosted.effort.unwrap_or_else(|| "default".into()),
            models: std::iter::once(connection.info.model.clone())
                .chain(connection.info.fallback_models.iter().cloned())
                .collect(),
            ext: hosted.caps.ext,
            context_window: connection.info.context_window,
        }));
        let mut state = start_session(
            hosted.handle,
            config,
            hosted.caps,
            crate::acp_map::ToolCalls::rooted(&hosted.cwd),
            hosted.session_id,
            store_id,
            connection.writer.clone(),
            connection.parked.clone(),
            connection.info.model.clone(),
            hosted.signal,
        );
        state._lease = lease;
        state.mode = mode;
        state.cwd = hosted.cwd;
        state.release_drain();
        connection.session = Some(state);
        connection
    }

    pub(crate) fn writer(&self) -> &Writer {
        &self.writer
    }

    async fn close(&mut self, grace: std::time::Duration) {
        let Some(mut state) = self.session.take() else {
            return;
        };
        state.handle.interrupt();
        state.release_drain();
        let SessionState { handle, drain, .. } = state;
        let ending = async move {
            if let Ok(handle) = Arc::try_unwrap(handle) {
                handle.finish(grace).await;
            }
            let _ = drain.await;
        };
        let _ = tokio::time::timeout(grace, ending).await;
    }

    pub(crate) fn handle(&self) -> Option<&SessionHandle> {
        self.session.as_ref().map(|s| &*s.handle)
    }

    pub(crate) fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.id.as_str())
    }

    pub(crate) fn run_state(&self) -> crate::run_status::RunState {
        let mut waiting = false;
        self.parked
            .each_mut(|_, parked| waiting |= !parked.answered());
        if waiting {
            crate::run_status::RunState::Waiting
        } else if self
            .run_signal
            .as_ref()
            .is_some_and(RunSignal::turn_is_active)
        {
            crate::run_status::RunState::Running
        } else {
            crate::run_status::RunState::Idle
        }
    }

    pub(crate) fn caps_adopter(&self) -> impl FnOnce() + Send + 'static {
        let caps = self.client_caps;
        let shared = self
            .session
            .as_ref()
            .map(|state| (Arc::clone(&state.caps), Arc::clone(&state.config)));
        move || {
            if let Some((shared_caps, config)) = shared {
                *lock_caps(&shared_caps) = caps;
                lock_config(&config).ext = caps.ext;
            }
        }
    }

    pub(crate) fn resume_result(&self) -> Value {
        let Some(state) = self.session.as_ref() else {
            return json!({});
        };
        to_json(&ResumeSessionResponse {
            modes: Some(crate::acp_map::session_modes(&state.mode)),
            config_options: Some(crate::acp_map::config_options(&lock_config(&state.config))),
            meta: None,
        })
    }

    pub(crate) fn set_client_caps(&mut self, caps: ClientCaps) {
        self.client_caps = caps;
    }

    pub(crate) fn forget_prompts(&self) {
        let Some(state) = self.session.as_ref() else {
            return;
        };
        let mut book = lock_prompts(&state.book);
        book.ids.clear();
        book.cancelled.clear();
        book.schemas.clear();
    }

    pub(crate) async fn notice_closing(&mut self, text: String, closed: Vec<u64>) {
        let mut meta = hotl_wire::acp::Meta::new();
        meta.insert(hotl_wire::ext::META_CLOSED.to_string(), json!(closed));
        let Some(session_id) = self.session_id() else {
            return;
        };
        if self.client_caps.notices {
            send_update(
                &self.writer,
                session_id,
                SessionUpdate::Notice(Notice {
                    severity: NoticeSeverity::Warning,
                    title: text,
                    description: None,
                    meta: Some(meta),
                }),
            )
            .await;
        }
    }

    pub(crate) async fn on_message(&mut self, msg: &Value) {
        if msg.get("method").is_none() {
            if let Some(slot) = msg
                .get("id")
                .and_then(Value::as_u64)
                .and_then(|id| self.parked.take(id))
            {
                match slot {
                    Parked::Question(slot) => {
                        let answer = question_reply_of(msg, &slot);
                        let _ = slot.reply.send(answer);
                    }
                    Parked::Egress(slot) => {
                        let _ = slot.reply.send(egress_decision_of(msg));
                    }
                    Parked::Ask(slot) => {
                        let reply = ask_reply_of(msg, &slot);
                        let _ = slot.reply.send(reply);
                    }
                }
            }
            return;
        }
        if msg.get("id").is_none()
            && msg.get("method").and_then(Value::as_str) != Some("session/cancel")
        {
            return;
        }
        self.handle_request(msg).await;
    }

    pub(crate) async fn finish(mut self, grace: std::time::Duration) {
        let current = retire_session(&self.writer, &mut self.session, &self.parked).await;
        if let Some(state) = current {
            state.finish(grace).await;
        }
        self.wait_ending().await;
    }

    async fn wait_ending(&mut self) {
        for ending in std::mem::take(&mut self.ending) {
            let _ = ending.await;
        }
    }
}

type SharedConfig = Arc<std::sync::Mutex<crate::acp_map::ConfigState>>;
type SharedCaps = Arc<std::sync::Mutex<ClientCaps>>;

fn lock_caps(caps: &SharedCaps) -> std::sync::MutexGuard<'_, ClientCaps> {
    caps.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn grant_row(grant: hotl_tools::rules::SessionGrant) -> GrantRow {
    GrantRow {
        id: grant.id,
        tool: grant.tool,
        text: grant.text,
    }
}

fn permissions_report(
    mode: &str,
    plan: bool,
    rules: &hotl_tools::rules::Rules,
    grants: &hotl_tools::rules::SessionGrants,
    hosts: Vec<(String, bool)>,
) -> AcpOnlyUpdate {
    AcpOnlyUpdate::PermissionsReport {
        mode: Some(mode.to_string()),
        plan: Some(plan),
        rules: rules
            .describe()
            .into_iter()
            .map(|line| RuleRow {
                kind: line.kind.as_str().into(),
                source: line.source.as_str().into(),
                text: line.text,
            })
            .collect(),
        grants: grants.list().into_iter().map(grant_row).collect(),
        hosts: hosts
            .into_iter()
            .map(|(host, allowed)| HostRow { host, allowed })
            .collect(),
    }
}

fn forget_permissions(
    target: &str,
    grants: &hotl_tools::rules::SessionGrants,
    hosts: &[(String, bool)],
    forget_host: &mut dyn FnMut(&str) -> bool,
) -> AcpOnlyUpdate {
    let target = target.trim();
    let mut forgot_grants = Vec::new();
    let mut forgot_hosts = Vec::new();
    if target == "all" {
        forgot_grants = grants.list().into_iter().map(grant_row).collect();
        grants.clear();
        for (host, allowed) in hosts {
            if forget_host(host) {
                forgot_hosts.push(HostRow {
                    host: host.clone(),
                    allowed: *allowed,
                });
            }
        }
    } else if let Ok(n) = target.parse::<u32>() {
        if let Some(grant) = grants.list().into_iter().find(|g| g.id == n) {
            if grants.forget(n) {
                forgot_grants.push(grant_row(grant));
            }
        }
    } else {
        let host = hotl_tools::net::normalize_host(target);
        if let Some((_, allowed)) = hosts.iter().find(|(h, _)| *h == host) {
            if forget_host(&host) {
                forgot_hosts.push(HostRow {
                    host,
                    allowed: *allowed,
                });
            }
        }
    }
    AcpOnlyUpdate::PermissionsForgot {
        target: target.to_string(),
        grants: forgot_grants,
        hosts: forgot_hosts,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    New,
    Load,
    Resume,
    Fork,
}

struct Opening {
    spec: SessionSpec,
    kind: OpenKind,
    client_id: Option<String>,
    cwd: std::path::PathBuf,
    mcp: Vec<hotl_mcp::config::ServerConfig>,
    replay_turns: Option<usize>,
}

#[derive(Default)]
struct OpenMeta {
    name: Option<String>,
    worktree: Option<WorktreeArg>,
    no_worktree: bool,
    ephemeral: bool,
    replay_turns: Option<usize>,
}

fn session_name_param(v: Option<&Value>, field: &str) -> Result<Option<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .and_then(hotl_types::normalize_session_name)
            .map(Some)
            .ok_or_else(|| format!("{field} must be 1–64 chars after trimming")),
    }
}

fn open_meta(meta: Option<&hotl_wire::acp::Meta>) -> Result<OpenMeta, String> {
    let Some(open) = meta.and_then(|m| m.get(META_OPEN)) else {
        return Ok(OpenMeta::default());
    };
    Ok(OpenMeta {
        name: session_name_param(open.get("name"), "_meta[\"hotl.dev/open\"].name")?,
        worktree: open
            .get("worktree")
            .and_then(Value::as_str)
            .map(WorktreeArg::from_wire),
        no_worktree: open
            .get("noWorktree")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ephemeral: open
            .get("ephemeral")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        replay_turns: open
            .get("replayTurns")
            .and_then(Value::as_u64)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
    })
}

fn session_root(cwd: &std::path::Path) -> Result<std::path::PathBuf, String> {
    if !cwd.is_absolute() {
        return Err(format!("params.cwd must be an absolute path, got {cwd:?}"));
    }
    if !cwd.is_dir() {
        return Err(format!("params.cwd is not an existing directory: {cwd:?}"));
    }
    Ok(cwd.to_path_buf())
}

fn mcp_servers_param(msg: &Value) -> Result<Vec<hotl_mcp::config::ServerConfig>, String> {
    let listed: Vec<McpServer> = match msg.pointer("/params/mcpServers") {
        None | Some(Value::Null) => Vec::new(),
        Some(v @ Value::Array(_)) => serde_json::from_value(v.clone())
            .map_err(|e| format!("invalid params.mcpServers: {e}"))?,
        Some(_) => return Err("params.mcpServers must be an array".into()),
    };
    crate::acp_map::mcp_from_acp(&listed)
}

fn parse_params<T: serde::de::DeserializeOwned>(method: &str, msg: &Value) -> Result<T, String> {
    params(msg).map_err(|e| format!("invalid {method} params: {e}"))
}

const EPHEMERAL_ON_NEW_ONLY: &str = "ephemeral only applies to session/new";

fn parse_open(method: &str, msg: &Value) -> Result<Opening, String> {
    if method == "session/new" {
        parse_new(method, msg)
    } else if method == "session/load" || method == "session/resume" {
        parse_load(method, msg)
    } else {
        parse_fork(method, msg)
    }
}

fn parse_new(method: &str, msg: &Value) -> Result<Opening, String> {
    let mcp = mcp_servers_param(msg)?;
    let request: NewSessionRequest = parse_params(method, msg)?;
    let cwd = session_root(&request.cwd)?;
    let meta = open_meta(request.meta.as_ref())?;
    if meta.no_worktree {
        return Err("noWorktree only applies to session/load or session/resume".into());
    }
    if meta.ephemeral && meta.worktree.is_some() {
        return Err("an ephemeral session cannot own a worktree".into());
    }
    Ok(Opening {
        spec: SessionSpec::New {
            name: meta.name,
            worktree: meta.worktree,
            ephemeral: meta.ephemeral,
            cwd: cwd.clone(),
            mcp: mcp.clone(),
        },
        kind: OpenKind::New,
        client_id: None,
        cwd,
        mcp,
        replay_turns: None,
    })
}

fn parse_load(method: &str, msg: &Value) -> Result<Opening, String> {
    for key in ["fork", "keepItems", "keepTurns"] {
        if msg.pointer(&format!("/params/{key}")).is_some() {
            return Err(format!(
                "params.{key} is not part of {method} — fork with _hotl/session/fork"
            ));
        }
    }
    let mcp = mcp_servers_param(msg)?;
    let (session_id, cwd, meta, kind) = if method == "session/load" {
        let r: LoadSessionRequest = parse_params(method, msg)?;
        (r.session_id, r.cwd, r.meta, OpenKind::Load)
    } else {
        let r: ResumeSessionRequest = parse_params(method, msg)?;
        (r.session_id, r.cwd, r.meta, OpenKind::Resume)
    };
    let cwd = session_root(&cwd)?;
    let meta = open_meta(meta.as_ref())?;
    let replay_turns = meta.replay_turns.filter(|_| kind == OpenKind::Resume);
    if meta.ephemeral {
        return Err(EPHEMERAL_ON_NEW_ONLY.into());
    }
    if meta.worktree.is_some() {
        return Err(
            "worktree only applies to a new session or a fork — a resumed session \
             already has a worktree, or had none"
                .into(),
        );
    }
    Ok(Opening {
        spec: SessionSpec::Load {
            session_id: session_id.clone(),
            name: meta.name,
            no_worktree: meta.no_worktree,
            cwd: cwd.clone(),
            replay: kind == OpenKind::Load || replay_turns.is_some(),
            mcp: mcp.clone(),
        },
        kind,
        client_id: Some(session_id),
        cwd,
        mcp,
        replay_turns,
    })
}

fn parse_fork(method: &str, msg: &Value) -> Result<Opening, String> {
    let session_id = msg
        .pointer("/params/sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{method} requires params.sessionId"))?;
    if open_meta(msg.pointer("/params/_meta").and_then(Value::as_object))?.ephemeral {
        return Err(EPHEMERAL_ON_NEW_ONLY.into());
    }
    let mcp = mcp_servers_param(msg)?;
    let keep = keep_spec(msg)?;
    let name = session_name_param(msg.pointer("/params/name"), "params.name")?;
    let worktree = msg
        .pointer("/params/worktree")
        .and_then(Value::as_str)
        .map(WorktreeArg::from_wire);
    let cwd = match msg.pointer("/params/cwd").and_then(Value::as_str) {
        Some(c) => session_root(std::path::Path::new(c))?,
        None => std::env::current_dir().map_err(|e| format!("no working directory: {e}"))?,
    };
    Ok(Opening {
        spec: SessionSpec::Fork {
            session_id: session_id.to_string(),
            keep,
            name,
            worktree,
            cwd: cwd.clone(),
            mcp: mcp.clone(),
        },
        kind: OpenKind::Fork,
        client_id: None,
        cwd,
        mcp,
        replay_turns: None,
    })
}

const SESSION_LIST_PAGE: usize = 50;

pub(crate) fn stored_session(dir: &std::path::Path, session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.chars().all(|c| c.is_ascii_alphanumeric())
        && dir.join(format!("{session_id}.jsonl")).is_file()
}

fn canonical(path: &std::path::Path) -> String {
    dunce::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

struct Chains<'a> {
    rows: std::collections::HashSet<&'a str>,
    row_of: HashMap<&'a str, &'a str>,
    root_of: HashMap<&'a str, &'a str>,
}

fn chain_rows(logs: &[hotl_store::SessionSummary]) -> Chains<'_> {
    let present: std::collections::HashSet<&str> = logs.iter().map(|s| s.id.as_str()).collect();
    let mut newest: HashMap<&str, &str> = HashMap::new();
    let mut continues: HashMap<&str, &str> = HashMap::new();
    let mut roots = Vec::new();
    for head in logs {
        let id = &head.id;
        match head.parent.as_deref() {
            Some(parent) if !head.fork && present.contains(parent) => {
                let listable = if head.cwd.is_some() { id.as_str() } else { "" };
                newest.entry(parent).or_insert(listable);
                continues.insert(id.as_str(), parent);
            }
            _ => roots.push(id.as_str()),
        }
    }
    let mut chains = Chains {
        rows: std::collections::HashSet::new(),
        row_of: HashMap::new(),
        root_of: HashMap::new(),
    };
    let mut row_of_root: HashMap<&str, &str> = HashMap::new();
    for root in roots {
        let mut seen = std::collections::HashSet::from([root]);
        let mut row = root;
        for _ in 0..hotl_store::LINEAGE_DEPTH_CAP {
            match newest.get(row) {
                Some(next) if !next.is_empty() && seen.insert(next) => row = next,
                _ => break,
            }
        }
        chains.rows.insert(row);
        chains.root_of.insert(row, root);
        row_of_root.insert(root, row);
    }
    for &id in &present {
        let mut at = id;
        for _ in 0..hotl_store::LINEAGE_DEPTH_CAP {
            match continues.get(at) {
                Some(parent) => at = parent,
                None => break,
            }
        }
        if let Some(&row) = row_of_root.get(at) {
            chains.row_of.insert(id, row);
        }
    }
    chains
}

fn forked_from<'a>(
    chains: &Chains<'a>,
    heads: &HashMap<&str, &'a hotl_store::SessionSummary>,
    row: &str,
) -> Option<&'a str> {
    let head = heads.get(chains.root_of.get(row)?)?;
    if !head.fork {
        return None;
    }
    let source = *chains.row_of.get(head.parent.as_deref()?)?;
    chains.rows.contains(source).then_some(source)
}

pub fn list_sessions(
    dir: Option<&std::path::Path>,
    request: &ListSessionsRequest,
    ext: bool,
    live: &[crate::run_status::RunStatus],
) -> Result<ListSessionsResponse, String> {
    let start = match request.cursor.as_deref() {
        None => 0,
        Some(c) => c
            .parse::<usize>()
            .map_err(|_| format!("params.cursor {c:?} is not a cursor this server gave out"))?,
    };
    let want = request.cwd.as_deref().map(canonical);
    let logs: Vec<hotl_store::SessionSummary> = dir.map(hotl_store::summaries).unwrap_or_default();
    let chains = chain_rows(&logs);
    let heads: HashMap<&str, &hotl_store::SessionSummary> =
        logs.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut sessions: Vec<SessionInfo> = logs
        .iter()
        .filter(|head| chains.rows.contains(head.id.as_str()))
        .filter_map(|head| {
            let session_id = &head.id;
            let cwd = head.cwd.clone()?;
            if want.as_ref().is_some_and(|w| *w != cwd) {
                return None;
            }
            let meta = ext
                .then(|| SessionRowMeta {
                    parent_id: forked_from(&chains, &heads, session_id).map(str::to_string),
                    run_id: live
                        .iter()
                        .find(|status| status.session_id == *session_id)
                        .map(|status| status.run_id.clone()),
                })
                .filter(|row| *row != SessionRowMeta::default())
                .map(|row| {
                    let mut m = serde_json::Map::new();
                    m.insert(META_SESSION.into(), to_json(&row));
                    m
                });
            Some(SessionInfo {
                session_id: session_id.clone(),
                cwd: cwd.into(),
                title: head.name.clone().or_else(|| head.title.clone()),
                updated_at: Some(crate::acp_map::rfc3339(head.modified)),
                meta,
            })
        })
        .skip(start)
        .take(SESSION_LIST_PAGE + 1)
        .collect();
    let next_cursor = (sessions.len() > SESSION_LIST_PAGE).then(|| {
        sessions.truncate(SESSION_LIST_PAGE);
        (start + SESSION_LIST_PAGE).to_string()
    });
    Ok(ListSessionsResponse {
        sessions,
        next_cursor,
    })
}

/// `keepItems` / `keepTurns` off a `_hotl/session/fork` request. Mutually exclusive:
/// they are two coordinate systems onto the same cut, and a request naming both
/// has no single meaning worth guessing at.
fn keep_spec(msg: &Value) -> Result<KeepSpec, String> {
    let read = |key: &str| -> Result<Option<usize>, String> {
        match msg.pointer(&format!("/params/{key}")) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .map(|n| Some(n as usize))
                .ok_or_else(|| format!("params.{key} must be a non-negative integer")),
        }
    };
    match (read("keepItems")?, read("keepTurns")?) {
        (Some(_), Some(_)) => {
            Err("params.keepItems and params.keepTurns are mutually exclusive".to_string())
        }
        (Some(n), None) => Ok(KeepSpec::Items(n)),
        (None, Some(t)) => Ok(KeepSpec::Turns(t)),
        (None, None) => Ok(KeepSpec::All),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCaps {
    pub ext: bool,
    pub notices: bool,
    pub compaction: bool,
    pub elicitation_form: bool,
    pub auth_terminal: bool,
    pub frames_only: bool,
}

pub fn caps_of_initialize(msg: &Value) -> ClientCaps {
    let request: InitializeRequest = msg
        .get("params")
        .and_then(|p| serde_json::from_value(p.clone()).ok())
        .unwrap_or_default();
    client_caps_of(&request)
}

pub fn client_caps_of(req: &InitializeRequest) -> ClientCaps {
    let caps = &req.client_capabilities;
    let session = caps.session.as_ref();
    let meta = |key: &str| caps.meta.as_ref().and_then(|m| m.get(key));
    let ext = meta(hotl_wire::ext::META_EXT).and_then(Value::as_u64) == Some(1);
    ClientCaps {
        ext,
        notices: session.is_some_and(|s| s.notices.is_some()),
        compaction: session.is_some_and(|s| s.compaction.is_some()),
        elicitation_form: caps.elicitation.as_ref().is_some_and(|e| e.form.is_some()),
        auth_terminal: caps.auth.terminal,
        frames_only: ext
            && meta(hotl_wire::ext::META_FRAMES).and_then(Value::as_str) == Some("only"),
    }
}

pub const AUTH_METHOD_KEY: &str = "hotl-key";
pub const AUTH_METHOD_SETUP: &str = "hotl-setup";
pub const NO_KEY_MESSAGE: &str = "no API key — set ANTHROPIC_API_KEY (or HOTL_MODEL and that provider's key) in the environment hotl starts from, then run `hotl doctor`";

pub fn key_available(info: &ServerInfo) -> bool {
    info.key_available
}

fn auth_methods(client_caps: ClientCaps) -> Vec<AuthMethod> {
    let mut methods = vec![AuthMethod::Agent {
        id: AUTH_METHOD_KEY.into(),
        name: "API key from hotl config".into(),
        description: Some("Uses the key hotl setup stored, or the provider's env var".into()),
        meta: None,
    }];
    if client_caps.auth_terminal {
        methods.push(AuthMethod::Terminal {
            id: AUTH_METHOD_SETUP.into(),
            name: "Run hotl setup".into(),
            args: vec!["setup".into()],
            env: None,
            description: None,
            meta: None,
        });
    }
    methods
}

pub fn initialize_response(info: &ServerInfo, client_caps: ClientCaps) -> InitializeResponse {
    let meta = client_caps.ext.then(|| {
        let init = HotlInit {
            skills: skill_roster(info),
            workflows: workflow_roster(info),
            default_mode: info.default_mode.clone(),
            default_plan: info.default_plan,
            context_window: info.context_window,
            stream_idle_secs: info.stream_idle_secs,
            acp_schema: ACP_SCHEMA_CHECKED.into(),
        };
        let mut m = serde_json::Map::new();
        m.insert(META_INIT.into(), to_json(&init));
        m.insert(META_METHODS.into(), json!(EXTENSION_METHODS));
        m.insert(META_OUTPUT_SCHEMA.into(), Value::Bool(true));
        m
    });
    InitializeResponse {
        protocol_version: ACP_PROTOCOL_VERSION,
        agent_capabilities: AgentCapabilities {
            load_session: true,
            prompt_capabilities: PromptCapabilities {
                image: true,
                audio: false,
                embedded_context: true,
            },
            mcp_capabilities: McpCapabilities {
                http: true,
                sse: false,
            },
            session_capabilities: SessionCapabilities {
                list: Some(Default::default()),
                resume: Some(Default::default()),
                close: Some(Default::default()),
            },
            meta,
        },
        auth_methods: auth_methods(client_caps),
        agent_info: Implementation {
            name: "hotl".into(),
            title: Some("hotl".into()),
            version: env!("CARGO_PKG_VERSION").into(),
            meta: None,
        },
        meta: None,
    }
}

fn to_json<T: Serialize>(payload: &T) -> Value {
    serde_json::to_value(payload).expect("an ACP payload always serializes")
}

#[cfg(test)]
pub(crate) mod tests;
