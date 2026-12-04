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
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::acp_ext::codes;
use crate::acp_types::{
    AgentCapabilities, AuthMethod, AuthenticateRequest, CancelNotification, CloseSessionRequest,
    ConfigOptionUpdate, Cost, CurrentModeUpdate, ErrorObject, Implementation, InitializeRequest,
    InitializeResponse, ListSessionsRequest, ListSessionsResponse, LoadSessionRequest,
    LoadSessionResponse, McpCapabilities, McpServer, NewSessionRequest, NewSessionResponse, Notice,
    NoticeSeverity, PromptCapabilities, PromptRequest, PromptResponse, RequestPermissionRequest,
    ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities, SessionInfo,
    SessionInfoUpdate, SessionNotification, SessionRowMeta, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    TurnErrorData, UsageUpdate,
};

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

#[derive(Clone)]
pub(crate) struct Writer {
    outbox: hotl_rpc::Outbox,
    streaming: bool,
    client: Arc<std::sync::atomic::AtomicU64>,
    seen: Option<u64>,
    connection: Arc<std::sync::atomic::AtomicU64>,
    seen_connection: Option<u64>,
}

fn moved(seen: Option<u64>, now: &std::sync::atomic::AtomicU64) -> bool {
    seen.is_some_and(|seen| seen != now.load(std::sync::atomic::Ordering::SeqCst))
}

impl Writer {
    pub(crate) fn new(sink: impl AsyncWrite + Send + Unpin + 'static) -> Self {
        Writer::with_timeout(sink, None)
    }

    pub(crate) fn with_timeout(
        sink: impl AsyncWrite + Send + Unpin + 'static,
        write_timeout: Option<std::time::Duration>,
    ) -> Self {
        Writer {
            outbox: hotl_rpc::Outbox::start(
                sink,
                hotl_rpc::OutboxConfig {
                    stream_queue: STREAM_QUEUE_LINES,
                    reply_queue_bytes: REPLY_QUEUE_BYTES,
                    write_timeout,
                },
            ),
            streaming: false,
            client: Arc::default(),
            seen: None,
            connection: Arc::default(),
            seen_connection: None,
        }
    }

    fn streaming(&self) -> Writer {
        Writer {
            streaming: true,
            ..self.clone()
        }
    }

    fn linked(&self) -> Writer {
        Writer {
            seen: None,
            seen_connection: Some(self.connection.load(std::sync::atomic::Ordering::SeqCst)),
            ..self.clone()
        }
    }

    fn keep(&self) -> impl Fn() -> bool + Send + 'static {
        let (seen, client) = (self.seen, Arc::clone(&self.client));
        let (seen_connection, connection) = (self.seen_connection, Arc::clone(&self.connection));
        move || !moved(seen, &client) && !moved(seen_connection, &connection)
    }

    fn stamped(&self) -> Writer {
        self.stamped_for(self.client())
    }

    fn stamped_for(&self, client: u64) -> Writer {
        Writer {
            seen: Some(client),
            ..self.clone()
        }
    }

    fn client(&self) -> u64 {
        self.seen
            .unwrap_or_else(|| self.client.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub(crate) async fn next_client(
        &self,
        new_connection: bool,
        change: impl FnOnce() + Send + 'static,
    ) {
        let client = Arc::clone(&self.client);
        let connection = Arc::clone(&self.connection);
        self.outbox
            .between_lines(move || {
                change();
                client.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if new_connection {
                    connection.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .await;
    }

    pub(crate) async fn drained(&self, limit: std::time::Duration) {
        let _ = tokio::time::timeout(limit, self.outbox.flushed()).await;
    }

    fn reinitialized(&self) {
        self.client
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) enum Request {
    Ask {
        session_id: String,
        asked: Box<crate::acp_map::Asked>,
        options: Vec<crate::acp_types::PermissionOption>,
    },
    Question {
        session_id: String,
        question: hotl_types::Question,
    },
    Egress {
        session_id: String,
        host: String,
    },
}

impl Request {
    fn build(&self, id: u64, caps: &ClientCaps) -> Option<Vec<u8>> {
        let line = match self {
            Request::Ask {
                session_id,
                asked,
                options,
            } => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "session/request_permission",
                RequestPermissionRequest {
                    session_id: session_id.clone(),
                    tool_call: asked.wire(caps),
                    options: options.clone(),
                    meta: None,
                },
            )),
            Request::Egress { session_id, host } => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "session/request_permission",
                RequestPermissionRequest {
                    session_id: session_id.clone(),
                    tool_call: crate::acp_map::egress_tool_call(id, host, caps),
                    options: crate::acp_map::egress_options(),
                    meta: None,
                },
            )),
            Request::Question {
                session_id,
                question,
            } if caps.elicitation_form => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "elicitation/create",
                crate::acp_map::question_form(session_id, question, caps.ext),
            )),
            Request::Question {
                session_id,
                question,
            } if caps.ext => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "_hotl/session/request_question",
                RequestQuestionParams {
                    session_id: session_id.clone(),
                    header: question.header.clone(),
                    prompt: question.prompt.clone(),
                    options: question.options.clone(),
                    multi: question.multi,
                },
            )),
            Request::Question { .. } => return None,
        };
        line.ok()
    }

    fn announce(&self, id: u64, caps: &ClientCaps) -> Option<Vec<u8>> {
        let (session_id, call) = match self {
            Request::Ask {
                session_id, asked, ..
            } => (session_id, asked.wire(caps)),
            Request::Egress { session_id, host } => {
                (session_id, crate::acp_map::egress_tool_call(id, host, caps))
            }
            Request::Question { .. } => return None,
        };
        let params = SessionNotification {
            session_id: session_id.clone(),
            update: crate::acp_map::announce(&call),
        };
        hotl_rpc::encode(&hotl_rpc::Notification::new("session/update", &params)).ok()
    }
}

async fn read_before_off_thread(
    root: &std::path::Path,
    tool: &str,
    input: &Value,
) -> Option<hotl_tools::Before> {
    if tool != "write" {
        return None;
    }
    let (root, tool, input) = (root.to_path_buf(), tool.to_string(), input.clone());
    tokio::task::spawn_blocking(move || crate::acp_map::read_before(&root, &tool, &input))
        .await
        .ok()
        .flatten()
}

fn form_of(question: &hotl_types::Question, caps: &ClientCaps) -> Option<FormAsk> {
    caps.elicitation_form.then(|| FormAsk {
        offered: question.options.iter().map(|o| o.label.clone()).collect(),
        multi: question.multi,
    })
}

#[derive(Clone)]
pub(crate) struct ShownTo(Arc<std::sync::atomic::AtomicU64>);

impl ShownTo {
    pub(crate) fn new(client: u64) -> Self {
        ShownTo(Arc::new(std::sync::atomic::AtomicU64::new(client)))
    }

    fn get(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn set(&self, client: u64) {
        self.0.store(client, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) struct Sent {
    pub(crate) what: Request,
    pub(crate) at: std::time::Instant,
    pub(crate) client: ShownTo,
}

impl Sent {
    fn to(what: Request, client: ShownTo) -> Self {
        Sent {
            what,
            at: std::time::Instant::now(),
            client,
        }
    }
}

pub(crate) struct AskSlot {
    pub(crate) reply: oneshot::Sender<AskReply>,
    offered: Vec<crate::acp_types::PermissionOption>,
    ext: bool,
    pub(crate) sent: Sent,
}

pub(crate) enum Parked {
    Ask(AskSlot),
    Question(QuestionSlot),
    Egress(EgressSlot),
}

impl Parked {
    fn sent(&self) -> &Sent {
        match self {
            Parked::Ask(slot) => &slot.sent,
            Parked::Question(slot) => &slot.sent,
            Parked::Egress(slot) => &slot.sent,
        }
    }

    fn answered(&self) -> bool {
        match self {
            Parked::Ask(slot) => slot.reply.is_closed(),
            Parked::Question(slot) => slot.reply.is_closed(),
            Parked::Egress(slot) => slot.reply.is_closed(),
        }
    }

    fn settle(self) {
        match self {
            Parked::Ask(slot) => {
                let _ = slot.reply.send(AskReply::Deny { message: None });
            }
            Parked::Question(slot) => {
                let _ = slot.reply.send(hotl_types::QuestionAnswer::NoHuman);
            }
            Parked::Egress(slot) => {
                let _ = slot.reply.send(hotl_tools::net::EgressDecision::NoAnswer);
            }
        }
    }
}

type ParkedMap = Arc<hotl_rpc::Pending<Parked>>;

fn park(parked: &ParkedMap, make: impl FnOnce(u64) -> Parked) -> Option<u64> {
    let (id, guard) = parked.insert_with(make).ok()?;
    guard.disarm();
    Some(id)
}

pub(crate) struct QuestionSlot {
    pub(crate) reply: oneshot::Sender<hotl_types::QuestionAnswer>,
    form: Option<FormAsk>,
    pub(crate) sent: Sent,
}

struct FormAsk {
    offered: Vec<String>,
    multi: bool,
}

fn question_reply_of(msg: &Value, slot: &QuestionSlot) -> hotl_types::QuestionAnswer {
    match &slot.form {
        None => question_answer_from_result(msg.get("result")),
        Some(form) => msg
            .get("result")
            .and_then(|r| {
                serde_json::from_value::<crate::acp_types::CreateElicitationResponse>(r.clone())
                    .ok()
            })
            .map_or(hotl_types::QuestionAnswer::NoHuman, |r| {
                crate::acp_map::question_answer(&r, &form.offered, form.multi)
            }),
    }
}
pub(crate) struct EgressSlot {
    pub(crate) reply: oneshot::Sender<hotl_tools::net::EgressDecision>,
    pub(crate) sent: Sent,
}

fn permission_response(msg: &Value) -> Option<crate::acp_types::RequestPermissionResponse> {
    serde_json::from_value(msg.get("result")?.clone()).ok()
}

fn ask_reply_of(msg: &Value, slot: &AskSlot) -> AskReply {
    match permission_response(msg) {
        Some(r) => crate::acp_map::ask_reply(&r.outcome, r.meta.as_ref(), slot.ext, &slot.offered),
        None => AskReply::Deny { message: None },
    }
}

fn egress_decision_of(msg: &Value) -> hotl_tools::net::EgressDecision {
    match permission_response(msg) {
        Some(r) => crate::acp_map::egress_decision(&r.outcome),
        None => hotl_tools::net::EgressDecision::NoAnswer,
    }
}

/// Map an ACP client's `session/request_question` `result` to a
/// `QuestionAnswer`: `{"selected":["label", ...]}` or `{"freeText":"..."}`.
/// Anything else (including a missing/malformed result, or a client that
/// hangs up before replying) resolves to `NoHuman` — never a hang, and
/// never anything that could be mistaken for a permission grant.
fn question_answer_from_result(result: Option<&Value>) -> hotl_types::QuestionAnswer {
    let Some(r) = result else {
        return hotl_types::QuestionAnswer::NoHuman;
    };
    if let Some(text) = r.get("freeText").and_then(Value::as_str) {
        return hotl_types::QuestionAnswer::FreeText(text.to_string());
    }
    if let Some(arr) = r.get("selected").and_then(Value::as_array) {
        let labels: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        if !labels.is_empty() {
            return hotl_types::QuestionAnswer::Selected(labels);
        }
    }
    hotl_types::QuestionAnswer::NoHuman
}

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
    meta: Option<&crate::acp_types::Meta>,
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
            stop_reason: crate::acp_types::StopReason::Cancelled,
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
pub(crate) enum WorktreeArg {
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
    /// The live `workflows_report` payload (`crate::workflow::report` in the
    /// binary). A fn pointer, not a module path: this file is `#[path]`-
    /// included by the protocol tests, which cannot reach the tool.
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

    pub(crate) fn parked_requests(&self) -> Vec<Vec<u8>> {
        let caps = match self.session.as_ref() {
            Some(state) => *lock_caps(&state.caps),
            None => self.client_caps,
        };
        let client = self.writer.client();
        let fresh = |sent: &Sent| sent.client.get() != client;
        let mut parked: Vec<(u64, Vec<u8>)> = Vec::new();
        self.parked.retain(|_, slot| !slot.answered());
        self.parked.each_mut(|id, slot| {
            if !fresh(slot.sent()) {
                return;
            }
            let Some(request) = slot.sent().what.build(id, &caps) else {
                return;
            };
            match slot {
                Parked::Ask(ask) => ask.ext = caps.ext,
                Parked::Question(question) => {
                    if let Request::Question { question: q, .. } = &question.sent.what {
                        question.form = form_of(q, &caps);
                    }
                }
                Parked::Egress(_) => {}
            }
            slot.sent().client.set(client);
            parked.extend(slot.sent().what.announce(id, &caps).map(|a| (id, a)));
            parked.push((id, request));
        });
        parked.sort_by_key(|(id, _)| *id);
        parked.into_iter().map(|(_, request)| request).collect()
    }

    pub(crate) fn side_requests(&self, caps: &ClientCaps) -> Vec<Vec<u8>> {
        let mut parked: Vec<(u64, Vec<u8>)> = Vec::new();
        self.parked.each_mut(|id, slot| {
            if slot.answered() {
                return;
            }
            parked.extend(slot.sent().what.build(id, caps).map(|r| (id, r)));
        });
        parked.sort_by_key(|(id, _)| *id);
        parked.into_iter().map(|(_, request)| request).collect()
    }

    fn adopt_side_caps(&self, id: u64, caps: &ClientCaps) -> Option<&'static str> {
        let mut kind = None;
        self.parked.each_mut(|slot_id, slot| {
            if slot_id != id {
                return;
            }
            kind = Some(match slot {
                Parked::Ask(ask) => {
                    ask.ext = caps.ext;
                    "ask"
                }
                Parked::Question(question) => {
                    if let Request::Question { question: q, .. } = &question.sent.what {
                        question.form = form_of(q, caps);
                    }
                    "question"
                }
                Parked::Egress(_) => "ask",
            });
        });
        kind
    }

    pub(crate) async fn answer_from_side(
        &mut self,
        msg: &Value,
        caps: &ClientCaps,
    ) -> Option<(&'static str, u64)> {
        if msg.get("method").is_some() {
            return None;
        }
        let id = msg.get("id").and_then(Value::as_u64)?;
        let kind = self.adopt_side_caps(id, caps)?;
        self.on_message(msg).await;
        Some((kind, id))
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

    pub(crate) fn expire_parked(&self, after: std::time::Duration) -> Vec<u64> {
        if after.is_zero() {
            return Vec::new();
        }
        let message = format!("expired after {} s with no human", after.as_secs());
        let now = std::time::Instant::now();
        let expired = |sent: &Sent| now.duration_since(sent.at) >= after;
        let mut closed = Vec::new();
        let gone = self.parked.retain(|_, slot| !expired(slot.sent()));
        for (id, slot) in gone {
            match slot {
                Parked::Ask(slot) => {
                    let _ = slot.reply.send(AskReply::Deny {
                        message: Some(message.clone()),
                    });
                }
                Parked::Egress(slot) => {
                    let _ = slot.reply.send(hotl_tools::net::EgressDecision::NoAnswer);
                }
                Parked::Question(slot) => {
                    let _ = slot.reply.send(hotl_types::QuestionAnswer::NoHuman);
                }
            }
            closed.push(id);
        }
        closed.sort_unstable();
        closed
    }

    pub(crate) async fn notice_closing(&mut self, text: String, closed: Vec<u64>) {
        let mut meta = crate::acp_types::Meta::new();
        meta.insert(crate::acp_ext::META_CLOSED.to_string(), json!(closed));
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
        handle_request(
            msg,
            &self.writer,
            &mut self.factory,
            &mut self.session,
            &self.parked,
            &mut self.info,
            &mut self.reload,
            &mut self.client_caps,
            &mut self.ending,
        )
        .await;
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

struct SessionState {
    id: String,
    /// The durable id this session's log carries — what a resume (and so
    /// `_hotl/session/reload_config`) has to name.
    store_id: String,
    cwd: std::path::PathBuf,
    mcp: Vec<hotl_mcp::config::ServerConfig>,
    handle: Arc<SessionHandle>,
    config: SharedConfig,
    caps: SharedCaps,
    mode: String,
    drain: tokio::task::JoinHandle<()>,
    go: Option<oneshot::Sender<()>>,
    book: PendingPrompt,
    /// The worktree lock (0065 T7): unlocked when this state drops — a
    /// replaced session, a closed connection, a clean quit.
    _lease: Option<hotl_store::worktree::Leased>,
}

impl SessionState {
    fn release_drain(&mut self) {
        if let Some(go) = self.go.take() {
            let _ = go.send(());
        }
    }

    async fn finish(self, grace: std::time::Duration) {
        let SessionState { handle, _lease, .. } = self;
        if let Ok(handle) = Arc::try_unwrap(handle) {
            handle.finish(grace).await;
        }
        drop(_lease);
    }
}

fn finish_later(ending: &mut Vec<tokio::task::JoinHandle<()>>, retired: Option<SessionState>) {
    ending.retain(|task| !task.is_finished());
    if let Some(state) = retired {
        ending.push(tokio::spawn(
            state.finish(hotl_engine::hooks::NOTIFICATION_TIMEOUT),
        ));
    }
}

async fn open_off_thread(
    factory: &mut SessionFactory,
    spec: SessionSpec,
) -> Result<SessionOpen, String> {
    let mut taken: SessionFactory = std::mem::replace(
        factory,
        Box::new(|_| Err("sessions cannot be opened after an earlier open failed".into())),
    );
    let (taken, open) = tokio::task::spawn_blocking(move || {
        let open = taken(spec);
        (taken, open)
    })
    .await
    .map_err(|e| format!("the session could not be opened: {e}"))?;
    *factory = taken;
    open
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    msg: &Value,
    writer: &Writer,
    factory: &mut SessionFactory,
    session: &mut Option<SessionState>,
    parked: &ParkedMap,
    info: &mut ServerInfo,
    reload: &mut Option<Reload>,
    client_caps: &mut ClientCaps,
    ending: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    match msg.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => {
            let request: InitializeRequest = msg
                .get("params")
                .and_then(|p| serde_json::from_value(p.clone()).ok())
                .unwrap_or_default();
            *client_caps = client_caps_of(&request);
            reply_ok(writer, id, &initialize_response(info, *client_caps)).await;
        }
        "authenticate" => {
            let request: AuthenticateRequest = msg
                .get("params")
                .and_then(|p| serde_json::from_value(p.clone()).ok())
                .unwrap_or_default();
            match request.method_id.as_deref() {
                Some(AUTH_METHOD_KEY) => {
                    if let Some(hook) = reload.as_mut() {
                        match hook().await {
                            Ok((new_factory, new_info, _)) => {
                                *factory = new_factory;
                                *info = new_info;
                            }
                            Err(e) => return reply_err(writer, id, codes::INTERNAL, &e).await,
                        }
                    }
                    if key_available(info) {
                        reply_ok(writer, id, &json!({})).await;
                    } else {
                        reply_err(writer, id, codes::AUTH_REQUIRED, NO_KEY_MESSAGE).await;
                    }
                }
                Some(AUTH_METHOD_SETUP) => {
                    reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        "hotl-setup is a terminal method — run `hotl setup` instead of sending authenticate",
                    )
                    .await
                }
                Some(other) => {
                    reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        &format!("unknown authentication method `{other}`"),
                    )
                    .await
                }
                None => {
                    reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        "authenticate requires params.methodId",
                    )
                    .await
                }
            }
        }
        method @ ("session/new" | "session/load" | "session/resume" | "_hotl/session/fork") => {
            if !key_available(info) {
                return reply_err(writer, id, codes::AUTH_REQUIRED, NO_KEY_MESSAGE).await;
            }
            let Opening {
                mut spec,
                kind,
                client_id,
                cwd,
                mcp,
                replay_turns,
            } = match parse_open(method, msg) {
                Ok(o) => o,
                Err(e) => return reply_err(writer, id, codes::INVALID_PARAMS, &e).await,
            };
            if let Some(dir) = info.sessions_dir.clone() {
                let target = match &mut spec {
                    SessionSpec::Load { session_id, .. } | SessionSpec::Fork { session_id, .. } => {
                        Some(session_id)
                    }
                    SessionSpec::New { .. } => None,
                };
                if let Some(session_id) = target {
                    let asked = session_id.clone();
                    let resolved = tokio::task::spawn_blocking(move || {
                        stored_session(&dir, &asked)
                            .then(|| hotl_store::newest_continuation(&dir, &asked))
                    })
                    .await
                    .ok()
                    .flatten();
                    match resolved {
                        Some(newest) => *session_id = newest,
                        None => {
                            return reply_err(
                                writer,
                                id,
                                codes::NOT_FOUND,
                                &format!("no stored session `{session_id}`"),
                            )
                            .await
                        }
                    }
                }
            }
            let mut open = match open_off_thread(factory, spec).await {
                Ok(open) => open,
                Err(e) => return reply_err(writer, id, codes::INTERNAL, &e).await,
            };
            let history = std::mem::take(&mut open.history);
            let mode = open.mode.clone();
            let todos = open.todos.clone();
            let title = open.name.clone().or_else(|| open.title.clone());
            let mut extras = crate::acp_map::open_extras(&open, &info.model);
            let mcp_warnings = std::mem::take(&mut open.mcp_warnings);
            if !client_caps.notices {
                extras.warnings.extend(mcp_warnings.iter().cloned());
            }
            let sid = match (&kind, client_id) {
                (OpenKind::Load | OpenKind::Resume, Some(client_id)) => client_id,
                _ => open.session_id.clone(),
            };
            install_session(
                open,
                sid.clone(),
                cwd,
                true,
                writer,
                session,
                parked,
                &info.model,
                &info.fallback_models,
                *client_caps,
                info.context_window,
            )
            .await;
            if let Some(state) = session.as_mut() {
                state.mcp = mcp;
            }
            let context_tokens = match session.as_ref() {
                Some(state) => state
                    .handle
                    .context_breakdown()
                    .await
                    .map(|b| b.rows.iter().map(|r| r.tokens).sum::<u64>()),
                None => None,
            };
            extras.context_tokens = context_tokens;
            if kind == OpenKind::Load {
                replay(writer, &sid, &history, client_caps.ext).await;
            }
            if let Some(turns) = replay_turns.filter(|_| client_caps.ext) {
                for frame in crate::acp_map::replay_frames(&history, turns) {
                    notify_ext(writer, &sid, frame).await;
                }
            }
            let meta = client_caps.ext.then(|| {
                let mut m = serde_json::Map::new();
                m.insert(META_OPEN.into(), to_json(&extras));
                m
            });
            let modes = Some(crate::acp_map::session_modes(&mode));
            let config_options = session
                .as_ref()
                .map(|state| crate::acp_map::config_options(&lock_config(&state.config)));
            let result = match kind {
                OpenKind::New | OpenKind::Fork => to_json(&NewSessionResponse {
                    session_id: sid.clone(),
                    modes,
                    config_options,
                    meta,
                }),
                OpenKind::Load => to_json(&LoadSessionResponse {
                    modes,
                    config_options,
                    meta,
                }),
                OpenKind::Resume => to_json(&ResumeSessionResponse {
                    modes,
                    config_options,
                    meta,
                }),
            };
            reply_ok(writer, id, &result).await;
            if let Some(state) = session.as_mut() {
                state.release_drain();
            }
            if client_caps.notices {
                for warning in mcp_warnings {
                    send_update(
                        writer,
                        &sid,
                        SessionUpdate::Notice(Notice {
                            severity: NoticeSeverity::Warning,
                            title: warning,
                            description: None,
                            meta: None,
                        }),
                    )
                    .await;
                }
            }
            let commands = info
                .skills
                .iter()
                .map(|s| (s.name.as_str(), s.description.as_str()))
                .chain(
                    info.workflows
                        .iter()
                        .map(|w| (w.name.as_str(), w.description.as_str())),
                );
            send_update(
                writer,
                &sid,
                SessionUpdate::AvailableCommandsUpdate(crate::acp_map::available_commands(
                    commands,
                )),
            )
            .await;
            if !todos.is_empty() {
                send_update(
                    writer,
                    &sid,
                    SessionUpdate::Plan(crate::acp_map::plan_of(&todos)),
                )
                .await;
            }
            if let Some(used) = context_tokens {
                send_update(
                    writer,
                    &sid,
                    SessionUpdate::UsageUpdate(UsageUpdate {
                        used,
                        size: info.context_window,
                        cost: None,
                    }),
                )
                .await;
            }
            if let Some(title) = title {
                send_update(
                    writer,
                    &sid,
                    SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                        title: Some(title),
                        updated_at: None,
                        meta: None,
                    }),
                )
                .await;
            }
            if matches!(kind, OpenKind::Load | OpenKind::Resume) {
                if let Some(state) = session.as_ref() {
                    state.handle.continue_turn().await;
                }
            }
        }
        "session/list" => {
            let request: ListSessionsRequest = match msg.get("params") {
                None | Some(Value::Null) => ListSessionsRequest::default(),
                Some(p) => match serde_json::from_value(p.clone()) {
                    Ok(r) => r,
                    Err(e) => {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            &format!("invalid session/list params: {e}"),
                        )
                        .await
                    }
                },
            };
            let dir = info.sessions_dir.clone();
            let ext = client_caps.ext;
            let listed = tokio::task::spawn_blocking(move || {
                let live = if ext {
                    crate::run_status::read_live()
                } else {
                    Vec::new()
                };
                list_sessions(dir.as_deref(), &request, ext, &live)
            })
            .await
            .unwrap_or_else(|e| Err(format!("session/list failed: {e}")));
            match listed {
                Ok(list) => reply_ok(writer, id, &list).await,
                Err(e) => reply_err(writer, id, codes::INVALID_PARAMS, &e).await,
            }
        }
        "session/close" => {
            let request: CloseSessionRequest =
                match msg.get("params").cloned().map(serde_json::from_value) {
                    Some(Ok(r)) => r,
                    _ => {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            "session/close requires params.sessionId",
                        )
                        .await
                    }
                };
            if session.as_ref().is_some_and(|s| s.id == request.session_id) {
                let retired = retire_session(writer, session, parked).await;
                finish_later(ending, retired);
            }
            reply_ok(writer, id, &json!({})).await;
        }
        "_hotl/session/stop" => {
            let retired = retire_session(writer, session, parked).await;
            finish_later(ending, retired);
            reply_ok(writer, id, &Ack { ok: true }).await;
        }
        "session/prompt" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let request: PromptRequest =
                match serde_json::from_value(msg.get("params").cloned().unwrap_or(Value::Null)) {
                    Ok(r) => r,
                    Err(e) => {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            &format!(
                            "session/prompt requires params.prompt, a list of content blocks: {e}"
                        ),
                        )
                        .await
                    }
                };
            if request.session_id.as_ref().is_some_and(|s| *s != state.id) {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    &format!(
                        "unknown session `{}`",
                        request.session_id.unwrap_or_default()
                    ),
                )
                .await;
            }
            let (text, images) = match crate::acp_map::prompt_from_blocks(&request.prompt) {
                Ok(v) => v,
                Err(e) => {
                    return reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        &format!("session/prompt: {e}"),
                    )
                    .await
                }
            };
            let schema = match output_schema(request.meta.as_ref()) {
                Ok(schema) => schema,
                Err(e) => {
                    return reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        &format!(
                            "session/prompt: _meta[\"{META_OUTPUT_SCHEMA}\"] is not a valid JSON Schema: {e}"
                        ),
                    )
                    .await
                }
            };
            let text = match &schema {
                Some((schema, _)) => format!(
                    "{text}\n\n{}",
                    hotl_workflow::structured::contract_text(schema)
                ),
                None => text,
            };
            let tag = {
                let mut book = lock_prompts(&state.book);
                book.next_tag += 1;
                let tag = book.next_tag;
                book.ids.insert(tag, id);
                if let Some((schema, validator)) = schema {
                    book.schemas.insert(
                        tag,
                        SchemaAsk {
                            schema: Arc::new(schema),
                            validator,
                            retries: 0,
                            usage: hotl_types::TokenUsage::default(),
                        },
                    );
                }
                tag
            };
            match state
                .handle
                .prompt_answering_or_refused(tag, text, images)
                .await
            {
                Ok(refused) => {
                    tokio::spawn(answer_refused(writer, state.book.clone(), tag, refused));
                }
                Err(_) => {
                    let id = {
                        let mut book = lock_prompts(&state.book);
                        book.schemas.remove(&tag);
                        book.ids.remove(&tag)
                    };
                    if let Some(id) = id {
                        reply_err(writer, id, codes::INTERNAL, SESSION_GONE).await;
                    }
                }
            }
        }
        "_hotl/session/rename" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let Some(name) = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .and_then(hotl_types::normalize_session_name)
            else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "_hotl/session/rename requires params.name (1–64 chars after trimming)",
                )
                .await;
            };
            state.handle.rename(name.clone()).await;
            reply_ok(writer, id, &Ack { ok: true }).await;
            send_update(
                writer,
                &state.id,
                SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                    title: Some(name),
                    updated_at: None,
                    meta: None,
                }),
            )
            .await;
        }
        "_hotl/session/set_color" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let color = match msg.pointer("/params/color") {
                Some(Value::Null) => None,
                Some(Value::String(c)) => match hotl_theme::session_color(c) {
                    Some(c) => Some(c.to_string()),
                    None => {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            &format!("unknown color {c:?}"),
                        )
                        .await
                    }
                },
                _ => {
                    return reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        "_hotl/session/set_color requires params.color (a color name or null)",
                    )
                    .await
                }
            };
            state.handle.set_color(color).await;
            reply_ok(writer, id, &Ack { ok: true }).await;
        }
        "session/set_mode" => {
            let Some(state) = session.as_mut() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let request: SetSessionModeRequest =
                serde_json::from_value(msg.get("params").cloned().unwrap_or(Value::Null))
                    .unwrap_or(SetSessionModeRequest { mode_id: None });
            let Some(raw) = request.mode_id else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "session/set_mode requires params.modeId (ask | dontask | bypass)",
                )
                .await;
            };
            let Some(mode) = hotl_tools::rules::PermissionMode::from_str(&raw) else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    &format!("unknown mode `{raw}` — use ask, dontask or bypass"),
                )
                .await;
            };
            let effective = hotl_tools::rules::enforced_mode(mode);
            state.handle.set_mode(mode).await;
            state.mode = effective.as_str().into();
            let session_id = state.id.clone();
            reply_ok(writer, id, &json!({})).await;
            send_update(
                writer,
                &session_id,
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate {
                    current_mode_id: effective.as_str().into(),
                }),
            )
            .await;
        }
        "session/set_config_option" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let request: SetSessionConfigOptionRequest =
                serde_json::from_value(msg.get("params").cloned().unwrap_or(Value::Null))
                    .unwrap_or(SetSessionConfigOptionRequest {
                        config_id: None,
                        value: None,
                    });
            let (Some(config_id), Some(value)) = (request.config_id, request.value) else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "session/set_config_option requires params.configId and params.value",
                )
                .await;
            };
            let mut model_meta = None;
            match config_id.as_str() {
                "model" => {
                    let Some(raw) = value.as_str() else {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            "the model option takes a string (provider/model, or default)",
                        )
                        .await;
                    };
                    let Some(resolver) = info.model_resolver.as_ref() else {
                        return reply_err(
                            writer,
                            id,
                            codes::INTERNAL,
                            "the model option cannot change on this connection",
                        )
                        .await;
                    };
                    let (switch, warnings) = match resolver(raw) {
                        Ok(r) => r,
                        Err(e) => {
                            return reply_err(writer, id, codes::INVALID_PARAMS, &e).await;
                        }
                    };
                    let spec = switch.spec.clone();
                    match state.handle.set_model(switch).await {
                        Ok(applied) => {
                            if applied {
                                lock_config(&state.config).model = spec.clone();
                            }
                            model_meta = Some(ModelAck {
                                ok: true,
                                model: spec,
                                applied,
                                warnings,
                            });
                        }
                        Err(e) => {
                            return reply_err(writer, id, codes::INVALID_PARAMS, &e.to_string())
                                .await;
                        }
                    }
                }
                "effort" => {
                    let effort = match value.as_str().map(str::trim) {
                        Some("" | "default" | "unset" | "none") => None,
                        Some(other) => match other.parse::<hotl_provider::Effort>() {
                            Ok(e) => Some(e),
                            Err(_) => {
                                return reply_err(
                                    writer,
                                    id,
                                    codes::INVALID_PARAMS,
                                    "the effort option takes low | medium | high | xhigh | max | default",
                                )
                                .await;
                            }
                        },
                        None => {
                            return reply_err(
                                writer,
                                id,
                                codes::INVALID_PARAMS,
                                "the effort option takes a string",
                            )
                            .await;
                        }
                    };
                    state.handle.set_effort(effort).await;
                    lock_config(&state.config).effort =
                        effort.map_or_else(|| "default".to_string(), |e| e.as_str().to_string());
                }
                "plan" => {
                    let Some(plan) = value.as_bool() else {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            "the plan option takes a boolean",
                        )
                        .await;
                    };
                    state.handle.set_plan(plan).await;
                    lock_config(&state.config).plan = plan;
                }
                other => {
                    return reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        &format!("unknown config option `{other}` — use model, effort or plan"),
                    )
                    .await;
                }
            }
            let session_id = state.id.clone();
            let config_options = crate::acp_map::config_options(&lock_config(&state.config));
            let model_change = model_meta.is_some();
            let meta = model_meta.filter(|_| client_caps.ext).map(|ack| {
                let mut m = serde_json::Map::new();
                m.insert(META_MODEL.into(), to_json(&ack));
                m
            });
            reply_ok(
                writer,
                id,
                &SetSessionConfigOptionResponse {
                    config_options: config_options.clone(),
                    meta,
                },
            )
            .await;
            if !model_change {
                send_update(
                    writer,
                    &session_id,
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate {
                        config_options,
                        meta: None,
                    }),
                )
                .await;
            }
        }
        "_hotl/session/set_goal" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            // `null` clears; a string must survive `normalize_goal`. No
            // bespoke broadcast: the engine emits
            // `GoalChanged`, which the drain's catch-all relays to every
            // attached surface — and that path also covers the clears the
            // engine initiates itself (met/impossible verdicts), which a
            // handler-side notify never could.
            let raw = msg.pointer("/params/goal");
            let goal = match raw {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => match hotl_types::normalize_goal(s) {
                    Some(g) => Some(g),
                    None => {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            "_hotl/session/set_goal requires params.goal of 1–4000 chars \
                             (or null to clear)",
                        )
                        .await;
                    }
                },
                Some(_) => {
                    return reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        "_hotl/session/set_goal requires params.goal (a string, or null to clear)",
                    )
                    .await;
                }
            };
            state.handle.set_goal(goal.clone()).await;
            reply_ok(writer, id, &GoalAck { ok: true, goal }).await;
        }
        // `/remember` (0069). With `params.note`: the engine asks the owner
        // through the ordinary `session/request_permission` while this request
        // is in flight — a client that answers permission requests needs
        // nothing new — then replies `{"ok": true}` or the refusal text as an
        // error (read-only, declined, over the cap). Without a note: a
        // `memory_report` reply with the dial, the file and its
        // entries. The write itself reaches every surface as `memory_changed`.
        "_hotl/session/remember" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let raw = msg
                .pointer("/params/note")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(raw) = raw else {
                let Some(report) = state.handle.memory_report().await else {
                    return reply_err(
                        writer,
                        id,
                        codes::INTERNAL,
                        "_hotl/session/remember: memory is off",
                    )
                    .await;
                };
                reply_ok(
                    writer,
                    id,
                    &AcpOnlyUpdate::MemoryReport {
                        mode: report.mode.as_str().into(),
                        path: report.path.display().to_string(),
                        bytes: report.bytes,
                        cap: report.cap,
                        entries: report
                            .entries
                            .iter()
                            .map(|e| MemoryEntryRow {
                                date: e.date.clone(),
                                note: e.note.clone(),
                            })
                            .collect(),
                    },
                )
                .await;
                return;
            };
            let Some(note) = hotl_types::normalize_memory_note(raw) else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    &format!(
                        "_hotl/session/remember requires params.note of 1–{} characters on one line",
                        hotl_types::MEMORY_NOTE_MAX_CHARS
                    ),
                )
                .await;
            };
            // Off the read loop: the owner's answer to the confirm arrives
            // through this very loop, so awaiting here would deadlock it.
            let pending = state.handle.remember(note);
            let writer = writer.linked();
            tokio::spawn(async move {
                match pending.await {
                    Ok(()) => reply_ok(&writer, id, &Ack { ok: true }).await,
                    Err(why) => {
                        reply_err(
                            &writer,
                            id,
                            codes::INTERNAL,
                            &format!("_hotl/session/remember: {why}"),
                        )
                        .await
                    }
                }
            });
        }
        "_hotl/session/steer" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let Some(text) = msg.pointer("/params/text").and_then(Value::as_str) else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "_hotl/session/steer requires params.text",
                )
                .await;
            };
            let images =
                match crate::images::parse_images(msg.pointer("/params").unwrap_or(&Value::Null)) {
                    Ok(v) => v,
                    Err(e) => {
                        return reply_err(
                            writer,
                            id,
                            codes::INTERNAL,
                            &format!("_hotl/session/steer: {e}"),
                        )
                        .await
                    }
                };
            state.handle.steer_with(text.to_string(), images).await;
            reply_ok(writer, id, &Queued { queued: true }).await;
        }
        "_hotl/session/shell_note" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let command = msg.pointer("/params/command").and_then(Value::as_str);
            let output = msg.pointer("/params/output").and_then(Value::as_str);
            let (Some(command), Some(output)) = (command, output) else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "_hotl/session/shell_note requires params.command and params.output",
                )
                .await;
            };
            let exit_code = msg
                .pointer("/params/exitCode")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok());
            let end = msg
                .pointer("/params/end")
                .and_then(Value::as_str)
                .filter(|e| hotl_engine::SHELL_NOTE_ENDS.contains(e));
            state
                .handle
                .shell_note(command, output, exit_code, end)
                .await;
            reply_ok(writer, id, &Ack { ok: true }).await;
        }
        // `/compact [focus]` (0066): ack with whether it ran now or waits for
        // the turn boundary; the fold's own frames ride `session/update`.
        "_hotl/session/fold" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "no session — call session/new first",
                )
                .await;
            };
            let focus = match msg.pointer("/params/focus") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => match hotl_types::normalize_focus(raw) {
                    Ok(f) => f,
                    Err(_) => {
                        return reply_err(
                            writer,
                            id,
                            codes::INVALID_PARAMS,
                            "_hotl/session/fold: focus must be 1–4000 chars after trimming",
                        )
                        .await
                    }
                },
                Some(_) => {
                    return reply_err(
                        writer,
                        id,
                        codes::INVALID_PARAMS,
                        "_hotl/session/fold: focus must be 1–4000 chars after trimming",
                    )
                    .await
                }
            };
            match state.handle.fold(focus).await {
                Some(hotl_engine::FoldAdmission::Started) => {
                    reply_ok(writer, id, &Queued { queued: false }).await
                }
                Some(hotl_engine::FoldAdmission::Queued) => {
                    reply_ok(writer, id, &Queued { queued: true }).await
                }
                None => {
                    reply_err(
                        writer,
                        id,
                        codes::NOT_FOUND,
                        "_hotl/session/fold: the session is gone",
                    )
                    .await
                }
            }
        }
        "session/cancel" => {
            let request: CancelNotification = msg
                .get("params")
                .and_then(|p| serde_json::from_value(p.clone()).ok())
                .unwrap_or_default();
            'cancel: {
                let Some(state) = session.as_ref() else {
                    break 'cancel;
                };
                if request.session_id.is_some_and(|s| s != state.id) {
                    break 'cancel;
                }
                {
                    let mut book = lock_prompts(&state.book);
                    let running = book.current.clone();
                    book.cancelled.extend(running);
                }
                state.handle.interrupt();
                let dropped = state.handle.drop_queued();
                for (_, slot) in parked.drain() {
                    slot.settle();
                }
                tokio::spawn(answer_dropped(writer, state.book.clone(), dropped));
            }
            if msg.get("id").is_some() {
                reply_ok(writer, id, &Value::Null).await;
            }
        }
        // Re-read `config.toml` and rebuild the engine behind this connection,
        // then re-open the live session through the ordinary resume path so its
        // items, todos, name and mode carry forward. Everything a scaffold
        // owns reloads: model, `[[allow]]`, `[[mcp]]`, `[[hook]]`, skills, the
        // system prompt, `[context]`. What cannot is process-wide set-once
        // state — `[sandbox]` extras, `[network]` egress, the thread pools —
        // which the client is told about rather than left to guess at.
        "_hotl/session/reload_config" => {
            let Some(hook) = reload.as_mut() else {
                return reply_err(
                    writer,
                    id,
                    codes::INTERNAL,
                    "_hotl/session/reload_config is not supported on this connection",
                )
                .await;
            };
            // A `config.toml` with a typo must never take the live session
            // down: on failure the running engine is left exactly as it was.
            let (new_factory, new_info, warnings) = match hook().await {
                Ok(triple) => triple,
                Err(e) => {
                    let mut error =
                        ErrorObject::new(codes::INTERNAL, format!("config reload failed: {e}"));
                    error.data = Some(to_json(&AcpOnlyUpdate::ConfigReloadFailed {
                        reason: e.to_string(),
                    }));
                    reply_error(writer, id, error).await;
                    return;
                }
            };
            if !new_info.key_available && session.is_some() {
                return reply_err(writer, id, codes::AUTH_REQUIRED, NO_KEY_MESSAGE).await;
            }
            *factory = new_factory;
            *info = new_info;
            // No live session: the new factory is in place and the next
            // `session/new` gets the reloaded engine. Nothing to re-open.
            let Some((client_id, store_id, cwd, mcp)) = session.as_ref().map(|s| {
                (
                    s.id.clone(),
                    s.store_id.clone(),
                    s.cwd.clone(),
                    s.mcp.clone(),
                )
            }) else {
                return reply_ok(
                    writer,
                    id,
                    &ReloadAck {
                        ok: true,
                        model: info.model.clone(),
                        warnings,
                    },
                )
                .await;
            };
            // `name: None` so the replay inherits the session's own name, and
            // `SessionSpec::Load` so it inherits its own mode: a logged
            // `/mode` outlives a `[permissions] mode` edit, exactly as across
            // `hotl resume`. A session that never set one has nothing to
            // inherit and takes the reloaded default — which the ack and the
            // broadcast both report, so no client has to infer it.
            let spec = SessionSpec::Load {
                session_id: store_id,
                name: None,
                no_worktree: false,
                cwd: cwd.clone(),
                replay: false,
                mcp: mcp.clone(),
            };
            match open_off_thread(factory, spec).await {
                Ok(open) => {
                    let mode = open.mode.clone();
                    let plan = open.plan;
                    let sid = client_id;
                    install_session(
                        open,
                        sid.clone(),
                        cwd,
                        false,
                        writer,
                        session,
                        parked,
                        &info.model,
                        &info.fallback_models,
                        *client_caps,
                        info.context_window,
                    )
                    .await;
                    if let Some(state) = session.as_mut() {
                        state.mcp = mcp;
                    }
                    reply_ok(
                        writer,
                        id,
                        &ReloadSessionAck {
                            kind: "config_reloaded",
                            ok: true,
                            session_id: sid,
                            model: info.model.clone(),
                            mode,
                            plan,
                            context_window: info.context_window,
                            skills: skill_roster(info),
                            workflows: workflow_roster(info),
                            warnings,
                        },
                    )
                    .await;
                }
                // The factory swapped but re-opening failed: say so loudly.
                // The connection has no session now, so `session/new` is the
                // way back — and it will use the reloaded engine.
                Err(e) => {
                    reply_err(
                        writer,
                        id,
                        codes::INTERNAL,
                        &format!("config reloaded but session re-open failed: {e}"),
                    )
                    .await
                }
            }
        }
        // `/btw` (0071 T5): ack, then the engine broadcasts `aside_result`
        // (or `aside_failed`) through the update stream like any event.
        "_hotl/session/aside" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/aside requires an open session",
                )
                .await;
            };
            let Some(question) = msg
                .pointer("/params/question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|q| !q.is_empty())
            else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "_hotl/session/aside requires params.question",
                )
                .await;
            };
            state.handle.aside(question.to_string()).await;
            reply_ok(writer, id, &Ack { ok: true }).await;
        }
        "_hotl/session/context" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/context requires an open session",
                )
                .await;
            };
            match state.handle.context_breakdown().await {
                Some(b) => {
                    reply_ok(
                        writer,
                        id,
                        &AcpOnlyUpdate::ContextReport {
                            window: b.window,
                            rows: b.rows,
                        },
                    )
                    .await;
                }
                None => {
                    reply_err(
                        writer,
                        id,
                        codes::NOT_FOUND,
                        "_hotl/session/context: the session is gone",
                    )
                    .await
                }
            }
        }
        // Every workflow run this process has started (0044), live.
        "_hotl/session/workflows" => {
            if session.is_none() {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/workflows requires an open session",
                )
                .await;
            }
            let mut payload = (info.workflows_report)();
            payload["type"] = json!("workflows_report");
            reply_ok(writer, id, &payload).await;
        }
        // `/jobs` (0064): the reply is the `jobs_report`.
        "_hotl/session/jobs" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/jobs requires an open session",
                )
                .await;
            };
            let jobs = state.handle.jobs().await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let rows: Vec<JobRow> = jobs
                .iter()
                .map(|j| {
                    let (state_word, rc, ended) = match &j.state {
                        hotl_tools::jobs::JobState::Running => ("running", None, now),
                        hotl_tools::jobs::JobState::Done { rc, ended_ms } => {
                            ("done", Some(rc.to_string()), *ended_ms)
                        }
                    };
                    JobRow {
                        id: j.id.clone(),
                        pid: j.pid,
                        command: j.command.clone(),
                        started_ms: j.started_ms,
                        detached: j.detached,
                        state: state_word.into(),
                        rc,
                        secs: ended.saturating_sub(j.started_ms) / 1000,
                    }
                })
                .collect();
            reply_ok(writer, id, &AcpOnlyUpdate::JobsReport { jobs: rows }).await;
        }
        // `/agents` (0072): the reply is the `children_report`.
        "_hotl/session/children" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/children requires an open session",
                )
                .await;
            };
            let children = state.handle.children().await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let rows: Vec<ChildRow> = children
                .iter()
                .map(|c| {
                    use hotl_tools::children::ChildState;
                    let (state_word, ok) = match &c.state {
                        ChildState::Running | ChildState::Finishing => ("running", None),
                        ChildState::Done { ok, .. } => ("done", Some(*ok)),
                        ChildState::Closed => ("closed", None),
                    };
                    ChildRow {
                        id: c.id.clone(),
                        call_id: c.call_id.clone(),
                        agent_type: c.agent_type.clone(),
                        summary: c.summary.clone(),
                        started_ms: c.started_ms,
                        background: c.background,
                        isolated: c.isolated,
                        state: state_word.into(),
                        ok,
                        secs: c.secs(now),
                    }
                })
                .collect();
            reply_ok(
                writer,
                id,
                &AcpOnlyUpdate::ChildrenReport { children: rows },
            )
            .await;
        }
        // `/agents stop <id>` (0072): interrupts a running child or closes a
        // parked one; the `agent` done frame that follows is the outcome.
        "_hotl/session/children/stop" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/children/stop requires an open session",
                )
                .await;
            };
            let Some(child) = msg
                .pointer("/params/child")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "_hotl/session/children/stop requires params.child",
                )
                .await;
            };
            let stopped = state.handle.stop_child(child).await;
            reply_ok(writer, id, &StoppedAck { ok: true, stopped }).await;
        }
        // `/jobs stop <id>` (0064): kills the tree; the `job_done` frame that
        // follows is the outcome.
        "_hotl/session/jobs/stop" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/jobs/stop requires an open session",
                )
                .await;
            };
            let Some(job) = msg
                .pointer("/params/job")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "_hotl/session/jobs/stop requires params.job",
                )
                .await;
            };
            let stopped = state.handle.stop_job(job).await;
            reply_ok(writer, id, &StoppedAck { ok: true, stopped }).await;
        }
        "_hotl/session/permissions" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/permissions requires an open session",
                )
                .await;
            };
            let plan = lock_config(&state.config).plan;
            let report = permissions_report(
                &state.mode,
                plan,
                &state.handle.rules(),
                &state.handle.session_grants(),
                hotl_tools::net::session_hosts(&state.handle.network_session()),
            );
            reply_ok(writer, id, &report).await;
        }
        "_hotl/session/permissions/forget" => {
            let Some(state) = session.as_ref() else {
                return reply_err(
                    writer,
                    id,
                    codes::NOT_FOUND,
                    "_hotl/session/permissions/forget requires an open session",
                )
                .await;
            };
            let Some(target) = msg
                .pointer("/params/target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return reply_err(
                    writer,
                    id,
                    codes::INVALID_PARAMS,
                    "_hotl/session/permissions/forget requires params.target (a pass number, a host, or all)",
                )
                .await;
            };
            let network_session = state.handle.network_session();
            let reply = forget_permissions(
                target,
                &state.handle.session_grants(),
                &hotl_tools::net::session_hosts(&network_session),
                &mut |host: &str| hotl_tools::net::forget_session_host(&network_session, host),
            );
            reply_ok(writer, id, &reply).await;
        }
        other => {
            reply_err(
                writer,
                id,
                codes::METHOD_NOT_FOUND,
                &format!("unknown method `{other}`"),
            )
            .await
        }
    }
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
        mode: mode.to_string(),
        plan,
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

fn open_meta(meta: Option<&crate::acp_types::Meta>) -> Result<OpenMeta, String> {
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
    serde_json::from_value(msg.get("params").cloned().unwrap_or(Value::Null))
        .map_err(|e| format!("invalid {method} params: {e}"))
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

pub(crate) fn list_sessions(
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

async fn retire_session(
    writer: &Writer,
    session: &mut Option<SessionState>,
    parked: &ParkedMap,
) -> Option<SessionState> {
    let mut old = session.take()?;
    old.handle.interrupt();
    old.drain.abort();
    let _ = (&mut old.drain).await;
    writer.reinitialized();
    drop(parked.drain());
    let outstanding: Vec<Value> = {
        let mut book = lock_prompts(&old.book);
        let mut ids: Vec<(u64, Value)> = std::mem::take(&mut book.ids).into_iter().collect();
        ids.sort_by_key(|(tag, _)| *tag);
        book.current.clear();
        book.cancelled.clear();
        book.schemas.clear();
        ids.into_iter().map(|(_, id)| id).collect()
    };
    for id in outstanding {
        reply_cancelled(writer, id).await;
    }
    Some(old)
}

fn lock_config(config: &SharedConfig) -> std::sync::MutexGuard<'_, crate::acp_map::ConfigState> {
    config
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Make `open` the connection's session, retiring whatever was there.
///
/// Replacing a session: interrupt its in-flight turn (its events are about to
/// stop rendering anywhere — it must not keep running tools invisibly in the
/// shared cwd), stop its drain task, and drop its parked state — a dropped ask
/// sender reads as a deny to the old engine, and a stale prompt id must never
/// be answered with the new session's first TurnDone.
///
/// Shared by `session/new`, `session/load` and `_hotl/session/reload_config` so the
/// three can never drift on what "retire the old session" means.
#[allow(clippy::too_many_arguments)]
async fn install_session(
    open: SessionOpen,
    id: String,
    cwd: std::path::PathBuf,
    hold_drain: bool,
    writer: &Writer,
    session: &mut Option<SessionState>,
    parked: &ParkedMap,
    model: &str,
    fallbacks: &[String],
    caps: ClientCaps,
    context_window: u64,
) {
    retire_session(writer, session, parked).await;
    let config = Arc::new(std::sync::Mutex::new(crate::acp_map::ConfigState {
        model: open.model.clone().unwrap_or_else(|| model.to_string()),
        plan: open.plan,
        effort: crate::acp_map::effort_wire(&open),
        models: std::iter::once(model.to_string())
            .chain(fallbacks.iter().cloned())
            .collect(),
        ext: caps.ext,
        context_window,
    }));
    let lease = open.lease;
    let mode = open.mode;
    let mut state = start_session(
        open.handle,
        config,
        caps,
        crate::acp_map::ToolCalls::rooted(
            open.worktree
                .as_ref()
                .map_or_else(|| cwd.clone(), |(path, _)| path.into()),
        ),
        id,
        open.session_id,
        writer.clone(),
        parked.clone(),
        model.to_string(),
        None,
    );
    state._lease = lease;
    state.mode = mode;
    state.cwd = cwd;
    if !hold_drain {
        state.release_drain();
    }
    *session = Some(state);
}

#[allow(clippy::too_many_arguments)]
fn start_session(
    mut handle: SessionHandle,
    config: SharedConfig,
    caps: ClientCaps,
    calls: crate::acp_map::ToolCalls,
    id: String,
    store_id: String,
    writer: Writer,
    parked: ParkedMap,
    model: String,
    signal: Option<RunSignal>,
) -> SessionState {
    let events = std::mem::replace(&mut handle.events, mpsc::channel(1).1);
    let prices = handle.prices();
    let handle = Arc::new(handle);
    let sid = id.clone();
    let drain_config = Arc::clone(&config);
    let link = EngineLink {
        meter: handle.meter(),
        engine: Arc::downgrade(&handle),
    };
    let book = PendingPrompt::default();
    let pending_prompt = book.clone();
    let caps: SharedCaps = Arc::new(std::sync::Mutex::new(caps));
    let drain_caps = Arc::clone(&caps);
    let (go, held) = oneshot::channel::<()>();
    let drain = tokio::spawn(async move {
        if held.await.is_ok() {
            drain_events(
                events,
                writer,
                parked,
                pending_prompt,
                sid,
                model,
                prices,
                drain_config,
                link,
                drain_caps,
                calls,
                signal,
            )
            .await;
        }
    });
    SessionState {
        id,
        store_id,
        cwd: std::path::PathBuf::new(),
        mcp: Vec::new(),
        handle,
        config,
        caps,
        mode: String::new(),
        drain,
        go: Some(go),
        book,
        _lease: None,
    }
}

struct EngineLink {
    meter: hotl_engine::Meter,
    engine: std::sync::Weak<SessionHandle>,
}

fn settle_on_answer<T: Send + 'static>(
    reply: oneshot::Sender<T>,
    writer: Writer,
    shown: ShownTo,
    session_id: String,
    tool_call_id: String,
    allowed: fn(&T) -> bool,
) -> oneshot::Sender<T> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut reply = reply;
        tokio::select! {
            answer = rx => {
                let Ok(answer) = answer else {
                    return;
                };
                let done = allowed(&answer);
                let _ = reply.send(answer);
                send_update(
                    &writer.stamped_for(shown.get()),
                    &session_id,
                    crate::acp_map::settled(tool_call_id, done),
                )
                .await;
            }
            () = reply.closed() => {
                send_update(
                    &writer.stamped_for(shown.get()),
                    &session_id,
                    crate::acp_map::settled(tool_call_id, false),
                )
                .await;
            }
        }
    });
    tx
}

/// Bounds one coalesced delta line's size; a burst that large is already a
/// caught-up backlog, not a live stream.
const DELTA_COALESCE_MAX: usize = 16 * 1024;

/// Map engine events to `session/update` notifications, turn permission asks
/// into `session/request_permission` requests, questions into
/// `session/request_question` requests, and answer the pending prompt on
/// TurnDone.
#[allow(clippy::too_many_arguments)]
async fn drain_events(
    mut events: mpsc::Receiver<EngineEvent>,
    writer: Writer,
    parked: ParkedMap,
    pending_prompt: PendingPrompt,
    session_id: String,
    model: String,
    prices: Arc<hotl_provider::catalog::PriceBook>,
    config: SharedConfig,
    link: EngineLink,
    shared_caps: SharedCaps,
    mut calls: crate::acp_map::ToolCalls,
    signal: Option<RunSignal>,
) {
    let writer = writer.streaming();
    let mut held: Option<EngineEvent> = None;
    loop {
        let event = match held.take() {
            Some(e) => e,
            None => match events.recv().await {
                Some(e) => e,
                None => break,
            },
        };
        let out = writer.stamped();
        let caps = *lock_caps(&shared_caps);
        // Fold a burst that is already sitting in the queue into one frame —
        // one JSON line, one flush, one client parse. Cross-kind or control
        // events end the fold and are handled next iteration, in order.
        // Child prose folds per parent (0062 T1).
        let event = match event {
            EngineEvent::TextDelta(mut t) => {
                while t.len() < DELTA_COALESCE_MAX {
                    match events.try_recv() {
                        Ok(EngineEvent::TextDelta(next)) => t.push_str(&next),
                        Ok(other) => {
                            held = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                EngineEvent::TextDelta(t)
            }
            EngineEvent::ThinkingDelta(mut t) => {
                while t.len() < DELTA_COALESCE_MAX {
                    match events.try_recv() {
                        Ok(EngineEvent::ThinkingDelta(next)) => t.push_str(&next),
                        Ok(other) => {
                            held = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                EngineEvent::ThinkingDelta(t)
            }
            EngineEvent::ChildText {
                parent_id,
                text: mut t,
            } => {
                while t.len() < DELTA_COALESCE_MAX {
                    match events.try_recv() {
                        Ok(EngineEvent::ChildText {
                            parent_id: p,
                            text: next,
                        }) if p == parent_id => t.push_str(&next),
                        Ok(other) => {
                            held = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                EngineEvent::ChildText { parent_id, text: t }
            }
            other => other,
        };
        if let EngineEvent::ModelChanged {
            model,
            previous,
            context_tokens,
            context_window,
        } = &event
        {
            let (config_options, ext) = {
                let mut state = lock_config(&config);
                state.model = model.clone();
                state.context_window = *context_window;
                (crate::acp_map::config_options(&state), state.ext)
            };
            let meta = ext.then(|| {
                let mut m = serde_json::Map::new();
                m.insert(
                    META_MODEL.into(),
                    to_json(&crate::acp_ext::ModelChange {
                        model: model.clone(),
                        previous: previous.clone(),
                        context_tokens: *context_tokens,
                        context_window: *context_window,
                    }),
                );
                m
            });
            send_update(
                &out,
                &session_id,
                SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate {
                    config_options,
                    meta,
                }),
            )
            .await;
            continue;
        }
        let state_moves = matches!(
            event,
            EngineEvent::Ask { .. }
                | EngineEvent::Question { .. }
                | EngineEvent::EgressAsk { .. }
                | EngineEvent::TurnDone { .. }
                | EngineEvent::TurnStarted { .. }
        );
        match event {
            EngineEvent::Ask {
                summary,
                protected_why,
                call_id,
                tool,
                input,
                origin,
                session_grant,
                reply,
            } => {
                let view = crate::acp_map::AskView {
                    call_id: &call_id,
                    tool: &tool,
                    input: &input,
                    summary: &summary,
                    protected_why: protected_why.as_deref(),
                    session_grant: session_grant.as_deref(),
                };
                let announced = calls.announced(&call_id);
                let before = read_before_off_thread(calls.root(), &tool, &input).await;
                let asked = calls.asked(&view, before);
                let mut request = None;
                if !announced {
                    let shown = asked.wire(&caps);
                    send_update(&out, &session_id, crate::acp_map::announce(&shown)).await;
                }
                let shown = ShownTo::new(out.client());
                let reply = if origin.is_synthetic() {
                    settle_on_answer(
                        reply,
                        writer.clone(),
                        shown.clone(),
                        session_id.clone(),
                        asked.tool_call_id(),
                        |r: &AskReply| {
                            matches!(
                                r,
                                AskReply::Allow
                                    | AskReply::AllowWithSecretReads
                                    | AskReply::AllowForSession
                            )
                        },
                    )
                } else {
                    reply
                };
                let options = crate::acp_map::ask_options(&summary, session_grant.is_some());
                park(&parked, |id| {
                    let what = Request::Ask {
                        session_id: session_id.clone(),
                        asked: Box::new(asked),
                        options: options.clone(),
                    };
                    request = what.build(id, &caps);
                    Parked::Ask(AskSlot {
                        reply,
                        offered: options,
                        ext: caps.ext,
                        sent: Sent::to(what, shown),
                    })
                });
                if let Some(request) = request {
                    send_line(&out, request).await;
                }
            }
            EngineEvent::Question {
                question, reply, ..
            } => {
                let form = form_of(&question, &caps);
                let mut request = None;
                let id = park(&parked, |id| {
                    let what = Request::Question {
                        session_id: session_id.clone(),
                        question,
                    };
                    request = what.build(id, &caps);
                    Parked::Question(QuestionSlot {
                        reply,
                        form,
                        sent: Sent::to(what, ShownTo::new(out.client())),
                    })
                });
                match (request, id) {
                    (Some(request), _) => send_line(&out, request).await,
                    (None, Some(id)) => {
                        if let Some(slot) = parked.take(id) {
                            slot.settle();
                        }
                    }
                    (None, None) => {}
                }
            }
            // Plan 0026. Both surfaces already carried a two-way allow/deny
            // reply and already defaulted to deny, so excluding ACP would only
            // mean the eventual egress default flip silently breaks every
            // editor integration with no in-protocol recourse.
            EngineEvent::EgressAsk { host, reply } => {
                let shown = ShownTo::new(out.client());
                let mut call = None;
                let mut request = None;
                park(&parked, |id| {
                    let announce = crate::acp_map::egress_tool_call(id, &host, &caps);
                    let reply = settle_on_answer(
                        reply,
                        writer.clone(),
                        shown.clone(),
                        session_id.clone(),
                        announce.tool_call_id.clone(),
                        |d: &hotl_tools::net::EgressDecision| {
                            *d == hotl_tools::net::EgressDecision::Allow
                        },
                    );
                    let what = Request::Egress {
                        session_id: session_id.clone(),
                        host,
                    };
                    request = what.build(id, &caps);
                    call = Some(announce);
                    Parked::Egress(EgressSlot {
                        reply,
                        sent: Sent::to(what, shown),
                    })
                });
                if let Some(call) = call {
                    send_update(&out, &session_id, crate::acp_map::announce(&call)).await;
                }
                if let Some(request) = request {
                    send_line(&out, request).await;
                }
            }
            EngineEvent::TurnDone {
                outcome,
                usage,
                mispredictions,
            } => {
                if let Some(signal) = &signal {
                    signal.turn(false);
                }
                // A turn that ended without its asks/questions being answered
                // left dead reply channels behind — drop them so they can't
                // leak.
                drop(parked.retain(|_, slot| !slot.answered()));
                calls.end_turn();
                let misses = (mispredictions > 0).then_some(mispredictions);
                let (size, ext) = {
                    let state = lock_config(&config);
                    (state.context_window, state.ext)
                };
                let spent = link.meter.spent_usd();
                send_update(
                    &out,
                    &session_id,
                    SessionUpdate::UsageUpdate(UsageUpdate {
                        used: link.meter.context_tokens(),
                        size,
                        cost: (spent > 0.0).then(|| Cost {
                            amount: spent,
                            currency: "USD".into(),
                        }),
                    }),
                )
                .await;
                let replies = writer.linked();
                let answered: Vec<(u64, Value, bool, Option<SchemaAsk>)> = {
                    let mut book = lock_prompts(&pending_prompt);
                    let tags = std::mem::take(&mut book.current);
                    tags.into_iter()
                        .filter_map(|tag| {
                            let cancelled = book.cancelled.contains(&tag);
                            let id = book.ids.get(&tag).cloned()?;
                            Some((tag, id, cancelled, book.schemas.remove(&tag)))
                        })
                        .collect()
                };
                for (tag, id, cancelled, ask) in answered {
                    let mut total = usage;
                    let mut output = None;
                    let mut invalid = None;
                    if let Some(mut ask) = ask {
                        ask.usage += usage;
                        total = ask.usage;
                        if let (false, Outcome::Done { text }) = (cancelled, &outcome) {
                            match check_output(&ask.validator, text) {
                                Ok(value) => output = Some(value),
                                Err(e) if ask.retries < hotl_workflow::structured::MAX_RETRIES => {
                                    ask.retries += 1;
                                    let format = hotl_workflow::structured::api_schema(&ask.schema)
                                        .map(Arc::new);
                                    {
                                        let mut book = lock_prompts(&pending_prompt);
                                        book.schemas.insert(tag, ask);
                                        book.current.push(tag);
                                    }
                                    let engine = link.engine.clone();
                                    let feedback = hotl_workflow::structured::retry_feedback(&e);
                                    let book = pending_prompt.clone();
                                    let refusal_writer = replies.linked();
                                    tokio::spawn(async move {
                                        if let Some(engine) = engine.upgrade() {
                                            let refused = engine
                                                .prompt_structured_answering_or_refused(
                                                    tag,
                                                    feedback,
                                                    hotl_types::SyntheticReason::RetryFeedback,
                                                    format,
                                                )
                                                .await;
                                            answer_refused(&refusal_writer, book, tag, refused)
                                                .await;
                                        }
                                    });
                                    continue;
                                }
                                Err(e) => invalid = Some(e),
                            }
                        }
                    }
                    let turn = TurnMeta {
                        outcome: crate::wire::OutcomeFrame::of(&outcome),
                        usage: crate::wire::UsageFrame::of(&prices, &model, &total),
                        mispredictions: misses,
                    };
                    match invalid {
                        Some(reason) => {
                            reply_output_invalid(&replies, id, &reason, ext, turn).await
                        }
                        None => {
                            reply_turn_end(&replies, id, &outcome, cancelled, ext, turn, output)
                                .await
                        }
                    }
                    let mut book = lock_prompts(&pending_prompt);
                    book.ids.remove(&tag);
                    book.cancelled.remove(&tag);
                }
            }
            EngineEvent::TurnStarted { tags } => {
                lock_prompts(&pending_prompt).current = tags;
                if let Some(signal) = &signal {
                    signal.turn(true);
                }
            }
            other => match crate::acp_map::outgoing_at(
                &other,
                &caps,
                &mut calls,
                std::time::Instant::now(),
            ) {
                Some(crate::acp_map::Outgoing::Update(update)) => {
                    send_update(&out, &session_id, update).await
                }
                Some(crate::acp_map::Outgoing::Ext(update)) => {
                    notify_ext(&out, &session_id, update).await
                }
                None => {}
            },
        }
        if let (true, Some(signal)) = (state_moves, &signal) {
            signal.changed.notify_one();
        }
    }
    let orphans: Vec<Value> = {
        let mut book = lock_prompts(&pending_prompt);
        let mut ids: Vec<(u64, Value)> = std::mem::take(&mut book.ids).into_iter().collect();
        ids.sort_by_key(|(tag, _)| *tag);
        book.current.clear();
        book.cancelled.clear();
        book.schemas.clear();
        ids.into_iter().map(|(_, id)| id).collect()
    };
    let replies = writer.linked();
    for id in orphans {
        reply_err(&replies, id, codes::INTERNAL, SESSION_GONE).await;
    }
    for (_, slot) in parked.drain() {
        slot.settle();
    }
}

const SESSION_GONE: &str = "session/prompt: the session is gone";

async fn reply_turn_end(
    writer: &Writer,
    id: Value,
    outcome: &Outcome,
    cancelled: bool,
    ext: bool,
    turn: TurnMeta,
    output: Option<Value>,
) {
    let mut meta = ext.then(|| {
        let mut m = serde_json::Map::new();
        m.insert(META_TURN.into(), to_json(&turn));
        m
    });
    if let Some(output) = output {
        meta.get_or_insert_with(serde_json::Map::new)
            .insert(META_OUTPUT.into(), output);
    }
    let stop = if cancelled {
        Ok(crate::acp_types::StopReason::Cancelled)
    } else {
        crate::acp_map::stop_reason(outcome)
    };
    match stop {
        Ok(stop_reason) => reply_ok(writer, id, &PromptResponse { stop_reason, meta }).await,
        Err(mut data) => {
            if let (Some(meta), Some(obj)) = (meta, data.as_object_mut()) {
                obj.insert("_meta".into(), Value::Object(meta));
            }
            let message = match outcome {
                Outcome::Error { message } => message.clone(),
                _ => "the turn failed".into(),
            };
            reply_error(
                writer,
                id,
                ErrorObject {
                    code: codes::INTERNAL,
                    message,
                    data: Some(data),
                },
            )
            .await;
        }
    }
}

async fn reply_output_invalid(writer: &Writer, id: Value, reason: &str, ext: bool, turn: TurnMeta) {
    let data = ext.then(|| {
        let mut meta = serde_json::Map::new();
        meta.insert(META_TURN.into(), to_json(&turn));
        to_json(&TurnErrorData { meta })
    });
    reply_error(
        writer,
        id,
        ErrorObject {
            code: codes::OUTPUT_INVALID,
            message: format!(
                "output did not validate after {} retries: {reason}",
                hotl_workflow::structured::MAX_RETRIES
            ),
            data,
        },
    )
    .await;
}

#[derive(Serialize)]
struct ExtParams<'a> {
    #[serde(rename = "sessionId")]
    session_id: &'a str,
    update: Value,
}

#[derive(Serialize)]
struct ReplayParams<'a, U> {
    #[serde(rename = "sessionId")]
    session_id: &'a str,
    update: &'a U,
}

async fn replay(writer: &Writer, session_id: &str, history: &[hotl_types::Item], ext: bool) {
    let ext_method = crate::acp_ext::ext("session/update");
    for out in crate::acp_map::replay_updates(history, ext) {
        let line = match &out {
            crate::acp_map::Outgoing::Update(update) => hotl_rpc::encode(
                &hotl_rpc::Notification::new("session/update", ReplayParams { session_id, update }),
            ),
            crate::acp_map::Outgoing::Ext(update) => hotl_rpc::encode(
                &hotl_rpc::Notification::new(&ext_method, ReplayParams { session_id, update }),
            ),
        };
        let Ok(line) = line else {
            continue;
        };
        if writer.outbox.stream_if(line, writer.keep()).await.is_err() {
            return;
        }
    }
}

async fn notify_ext(writer: &Writer, session_id: &str, update: Value) {
    let method = crate::acp_ext::ext("session/update");
    send(
        writer,
        &hotl_rpc::Notification::new(&method, ExtParams { session_id, update }),
    )
    .await;
}

pub(crate) async fn send_update(writer: &Writer, session_id: &str, update: SessionUpdate) {
    let params = SessionNotification {
        session_id: session_id.to_string(),
        update,
    };
    send(
        writer,
        &hotl_rpc::Notification::new("session/update", &params),
    )
    .await;
}

pub(crate) async fn reply_ok(writer: &Writer, id: Value, result: &impl Serialize) {
    send(writer, &hotl_rpc::Response::new(&id, result)).await;
}

pub(crate) async fn reply_err(writer: &Writer, id: Value, code: i64, message: &str) {
    reply_error(writer, id, ErrorObject::new(code, message)).await;
}

async fn reply_error(writer: &Writer, id: Value, error: ErrorObject) {
    send(writer, &hotl_rpc::ErrorResponse::new(&id, error)).await;
}

pub(crate) async fn send(writer: &Writer, msg: &impl Serialize) {
    let Ok(line) = hotl_rpc::encode(msg) else {
        return;
    };
    send_line(writer, line).await;
}

pub(crate) async fn send_line(writer: &Writer, line: Vec<u8>) {
    let keep = writer.keep();
    let _ = if writer.streaming {
        writer.outbox.stream_if(line, keep).await
    } else {
        writer.outbox.send_if(line, keep)
    };
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use hotl_types::TokenUsage;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    /// Run `drain_events` to completion over a pre-closed channel, capturing
    /// every line it writes.
    async fn run_drain_events_capturing_writer(rx: mpsc::Receiver<EngineEvent>) -> Vec<String> {
        drain_with_queue(rx, PendingPrompt::default()).await
    }

    fn test_config() -> SharedConfig {
        Arc::new(std::sync::Mutex::new(crate::acp_map::ConfigState {
            model: "test-model".into(),
            plan: false,
            effort: "default".into(),
            models: Vec::new(),
            ext: false,
            context_window: 200_000,
        }))
    }

    async fn drain_with_queue(
        rx: mpsc::Receiver<EngineEvent>,
        queue: PendingPrompt,
    ) -> Vec<String> {
        drain_with(rx, queue, test_config()).await
    }

    async fn drain_with(
        rx: mpsc::Receiver<EngineEvent>,
        queue: PendingPrompt,
        config: SharedConfig,
    ) -> Vec<String> {
        let caps = ClientCaps {
            ext: true,
            ..ClientCaps::default()
        };
        drain_for(rx, queue, config, caps).await
    }

    async fn drain_for(
        rx: mpsc::Receiver<EngineEvent>,
        queue: PendingPrompt,
        config: SharedConfig,
        caps: ClientCaps,
    ) -> Vec<String> {
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        drain_events(
            rx,
            writer.clone(),
            ParkedMap::default(),
            queue,
            "acp-test".into(),
            "test-model".into(),
            Arc::default(),
            config,
            EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            Arc::new(std::sync::Mutex::new(caps)),
            crate::acp_map::ToolCalls::default(),
            None,
        )
        .await;
        drop(writer); // close the duplex so read_to_string sees EOF
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        buf.lines().map(str::to_string).collect()
    }

    #[tokio::test]
    async fn a_prompt_reply_in_flight_survives_a_new_initialize_on_the_same_connection() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(1, json!(7));
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let (write, mut read) = tokio::io::duplex(16);
        let writer = Writer::new(write);
        let mut filler = vec![b'.'; 64];
        filler.push(b'\n');
        send_line(&writer, filler).await;
        let drain = tokio::spawn(drain_events(
            rx,
            writer.clone(),
            ParkedMap::default(),
            book,
            "acp-test".into(),
            "test-model".into(),
            Arc::default(),
            test_config(),
            EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            Arc::new(std::sync::Mutex::new(ClientCaps::default())),
            crate::acp_map::ToolCalls::default(),
            None,
        ));
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        writer.reinitialized();
        drain.await.unwrap();
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        assert!(
            buf.lines()
                .any(|l| l.contains("\"id\":7") && l.contains("end_turn")),
            "{buf}"
        );
    }

    #[tokio::test]
    async fn cancelled_replies_for_dropped_prompts_survive_a_new_initialize() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(2, json!(8));
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let (dropped_tx, dropped) = oneshot::channel();
        let answering = answer_dropped(&writer, book, dropped);
        writer.reinitialized();
        dropped_tx.send(vec![2]).unwrap();
        answering.await;
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(buf.trim()).unwrap(),
            json!({"jsonrpc": "2.0", "id": 8, "result": {"stopReason": "cancelled"}})
        );
    }

    #[tokio::test]
    async fn a_refused_prompt_is_answered_with_the_reason() {
        let book = PendingPrompt::default();
        {
            let mut b = lock_prompts(&book);
            b.ids.insert(3, json!(9));
            b.ids.insert(4, json!(10));
        }
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let (refuse, refused) = oneshot::channel();
        let (accept, accepted) = oneshot::channel::<String>();
        let reason = "prompt not queued: 128 prompts are already waiting. Wait for the current turn, or press Esc to stop it.";
        refuse.send(reason.to_string()).unwrap();
        drop(accept);
        answer_refused(&writer, book.clone(), 3, refused).await;
        answer_refused(&writer, book.clone(), 4, accepted).await;
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        let reply: Value = serde_json::from_str(buf.trim()).unwrap();
        assert_eq!(reply["id"], json!(9));
        assert_eq!(reply["error"]["code"], json!(-32004));
        assert_eq!(reply["error"]["message"], json!(reason));
        let b = lock_prompts(&book);
        assert!(!b.ids.contains_key(&3));
        assert!(b.ids.contains_key(&4));
    }

    #[tokio::test]
    async fn every_outgoing_line_parses_to_the_same_value_as_before() {
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let mut before = Vec::new();

        let usage = SessionUpdate::UsageUpdate(UsageUpdate {
            used: 5,
            size: 10,
            cost: Some(Cost {
                amount: 0.5,
                currency: "USD".into(),
            }),
        });
        before.push(json!({"jsonrpc": "2.0", "method": "session/update", "params": to_json(&SessionNotification {
            session_id: "acp-test".into(),
            update: usage.clone(),
        })}));
        send_update(&writer, "acp-test", usage).await;

        before.push(json!({
            "jsonrpc": "2.0",
            "method": crate::acp_ext::ext("session/update"),
            "params": {"sessionId": "acp-test", "update": {"kind": "job_done", "n": 1}},
        }));
        notify_ext(&writer, "acp-test", json!({"kind": "job_done", "n": 1})).await;

        let done = PromptResponse {
            stop_reason: crate::acp_types::StopReason::EndTurn,
            meta: None,
        };
        before.push(json!({"jsonrpc": "2.0", "id": 7, "result": to_json(&done)}));
        reply_ok(&writer, json!(7), &done).await;

        before.push(json!({"jsonrpc": "2.0", "id": "a", "result": {}}));
        reply_ok(&writer, json!("a"), &json!({})).await;

        before.push(json!({"jsonrpc": "2.0", "id": 8, "result": null}));
        reply_ok(&writer, json!(8), &Value::Null).await;

        before.push(json!({"jsonrpc": "2.0", "id": 9, "error": ErrorObject::new(codes::INVALID_PARAMS, "bad")}));
        reply_err(&writer, json!(9), codes::INVALID_PARAMS, "bad").await;

        before.push(json!({"jsonrpc": "2.0", "id": null, "error": ErrorObject::new(codes::INTERNAL, "gone")}));
        reply_err(&writer, Value::Null, codes::INTERNAL, "gone").await;

        reply_cancelled(&writer, json!(10)).await;
        before.push(json!({"jsonrpc": "2.0", "id": 10, "result": {"stopReason": "cancelled"}}));

        let egress = Request::Egress {
            session_id: "acp-test".into(),
            host: "example.com".into(),
        };
        let requests = [
            (ask_request("ls"), ClientCaps::default()),
            (
                ask_request("ls"),
                ClientCaps {
                    ext: true,
                    ..ClientCaps::default()
                },
            ),
            (egress, ClientCaps::default()),
            (
                question_request(&["a", "b"]),
                ClientCaps {
                    ext: true,
                    ..ClientCaps::default()
                },
            ),
            (
                question_request(&["a", "b"]),
                ClientCaps {
                    elicitation_form: true,
                    ..ClientCaps::default()
                },
            ),
        ];
        for (n, (what, caps)) in requests.iter().enumerate() {
            let id = 100 + n as u64;
            let (method, params) = match what {
                Request::Ask {
                    session_id,
                    asked,
                    options,
                } => (
                    "session/request_permission",
                    to_json(&RequestPermissionRequest {
                        session_id: session_id.clone(),
                        tool_call: asked.wire(caps),
                        options: options.clone(),
                        meta: None,
                    }),
                ),
                Request::Egress { session_id, host } => (
                    "session/request_permission",
                    to_json(&RequestPermissionRequest {
                        session_id: session_id.clone(),
                        tool_call: crate::acp_map::egress_tool_call(id, host, caps),
                        options: crate::acp_map::egress_options(),
                        meta: None,
                    }),
                ),
                Request::Question {
                    session_id,
                    question,
                } if caps.elicitation_form => (
                    "elicitation/create",
                    to_json(&crate::acp_map::question_form(
                        session_id, question, caps.ext,
                    )),
                ),
                Request::Question {
                    session_id,
                    question,
                } => (
                    "_hotl/session/request_question",
                    to_json(&RequestQuestionParams {
                        session_id: session_id.clone(),
                        header: question.header.clone(),
                        prompt: question.prompt.clone(),
                        options: question.options.clone(),
                        multi: question.multi,
                    }),
                ),
            };
            if let Some(announce) = what.announce(id, caps) {
                let sent = serde_json::from_slice::<Value>(&announce).unwrap();
                let session_id = params["sessionId"].clone();
                let call = sent["params"]["update"].clone();
                before.push(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session_id, "update": call}}));
                send_line(&writer, announce).await;
            }
            before.push(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            send_line(&writer, what.build(id, caps).expect("a request")).await;
        }

        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        let after: Vec<Value> = buf
            .lines()
            .map(|l| serde_json::from_str(l).expect("every line is JSON"))
            .collect();
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn a_reply_is_never_written_before_stream_lines_queued_ahead_of_it() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(1, json!(7));
        let (tx, rx) = mpsc::channel(512);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        for n in 0..200 {
            tx.send(EngineEvent::TextDelta(format!("chunk-{n} ")))
                .await
                .unwrap();
            tx.send(EngineEvent::ThinkingDelta("t".into()))
                .await
                .unwrap();
        }
        tx.send(EngineEvent::TextDelta("the-last-chunk".into()))
            .await
            .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let (write, read) = tokio::io::duplex(256);
        let writer = Writer::new(write);
        let reading = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(read).lines();
            let mut got = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                tokio::time::sleep(std::time::Duration::from_micros(200)).await;
                got.push(line);
            }
            got
        });
        drain_events(
            rx,
            writer.clone(),
            ParkedMap::default(),
            book,
            "acp-test".into(),
            "test-model".into(),
            Arc::default(),
            test_config(),
            EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            Arc::new(std::sync::Mutex::new(ClientCaps::default())),
            crate::acp_map::ToolCalls::default(),
            None,
        )
        .await;
        drop(writer);
        let got = tokio::time::timeout(std::time::Duration::from_secs(20), reading)
            .await
            .expect("every line is read in time")
            .unwrap();
        let last = got
            .iter()
            .position(|l| l.contains("the-last-chunk"))
            .expect("the last chunk was written");
        let reply = got
            .iter()
            .position(|l| l.contains("\"id\":7") && l.contains("end_turn"))
            .expect("the prompt was answered");
        assert!(last < reply, "{got:?}");
    }

    #[tokio::test]
    async fn writer_drop_rules() {
        #[derive(Debug, Clone, Copy)]
        enum Kind {
            StreamLine,
            PromptReply,
            Reply,
        }
        let table = [
            (false, false, Kind::StreamLine, true),
            (true, false, Kind::StreamLine, false),
            (false, true, Kind::StreamLine, true),
            (true, true, Kind::StreamLine, false),
            (false, false, Kind::PromptReply, true),
            (true, false, Kind::PromptReply, true),
            (false, true, Kind::PromptReply, false),
            (true, true, Kind::PromptReply, false),
            (false, false, Kind::Reply, true),
            (true, false, Kind::Reply, true),
            (false, true, Kind::Reply, true),
            (true, true, Kind::Reply, true),
        ];
        for (client_changed, connection_changed, kind, kept) in table {
            let (write, mut read) = tokio::io::duplex(16);
            let base = Writer::new(write);
            let mut filler = vec![b'.'; 64];
            filler.push(b'\n');
            send_line(&base, filler).await;
            let writer = match kind {
                Kind::StreamLine => base.streaming().stamped(),
                Kind::PromptReply => base.streaming().linked(),
                Kind::Reply => base.clone(),
            };
            send_line(&writer, b"{\"mark\":1}\n".to_vec()).await;
            if client_changed {
                base.reinitialized();
            }
            if connection_changed {
                base.connection
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            drop((base, writer));
            let mut buf = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                read.read_to_string(&mut buf),
            )
            .await
            .expect("the writer finishes")
            .unwrap();
            assert_eq!(
                buf.contains("mark"),
                kept,
                "client changed {client_changed}, connection changed {connection_changed}, {kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn prompts_in_flight_when_the_session_ends_are_all_answered() {
        let book = PendingPrompt::default();
        {
            let mut b = lock_prompts(&book);
            b.ids.insert(1, json!(7));
            b.ids.insert(2, json!("eight"));
            b.ids.insert(3, json!(9));
            b.cancelled.insert(3);
        }
        let parked = ParkedMap::default();
        let (ask_tx, ask_rx) = oneshot::channel();
        park(&parked, |_| {
            Parked::Ask(AskSlot {
                reply: ask_tx,
                offered: Vec::new(),
                ext: false,
                sent: Sent::to(ask_request("ls"), ShownTo::new(0)),
            })
        });
        let (question_tx, question_rx) = oneshot::channel();
        park(&parked, |_| {
            Parked::Question(QuestionSlot {
                reply: question_tx,
                form: None,
                sent: Sent::to(question_request(&["a"]), ShownTo::new(0)),
            })
        });
        let (egress_tx, egress_rx) = oneshot::channel();
        park(&parked, |_| {
            Parked::Egress(EgressSlot {
                reply: egress_tx,
                sent: Sent::to(
                    Request::Egress {
                        session_id: "acp-test".into(),
                        host: "example.com".into(),
                    },
                    ShownTo::new(0),
                ),
            })
        });
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        drop(tx);
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        drain_events(
            rx,
            writer.clone(),
            parked.clone(),
            book.clone(),
            "acp-test".into(),
            "test-model".into(),
            Arc::default(),
            test_config(),
            EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            Arc::new(std::sync::Mutex::new(ClientCaps::default())),
            crate::acp_map::ToolCalls::default(),
            None,
        )
        .await;
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        let answers: Vec<Value> = buf
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let gone = |id: Value| json!({"jsonrpc": "2.0", "id": id, "error": {"code": codes::INTERNAL, "message": SESSION_GONE}});
        assert_eq!(
            answers,
            vec![gone(json!(7)), gone(json!("eight")), gone(json!(9))]
        );
        assert!(lock_prompts(&book).ids.is_empty());
        assert_eq!(ask_rx.await.unwrap(), AskReply::Deny { message: None });
        assert_eq!(
            question_rx.await.unwrap(),
            hotl_types::QuestionAnswer::NoHuman
        );
        assert_eq!(
            egress_rx.await.unwrap(),
            hotl_tools::net::EgressDecision::NoAnswer
        );
    }

    fn turn_done() -> EngineEvent {
        EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage: TokenUsage::default(),
            mispredictions: 0,
        }
    }

    #[tokio::test]
    async fn a_turn_cancelled_by_the_client_answers_cancelled_whatever_its_outcome() {
        let book = PendingPrompt::default();
        {
            let mut b = lock_prompts(&book);
            b.ids.insert(1, json!(7));
            b.cancelled.insert(1);
        }
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        tx.send(EngineEvent::TurnDone {
            outcome: Outcome::Error {
                message: "stream aborted".into(),
            },
            usage: TokenUsage::default(),
            mispredictions: 0,
        })
        .await
        .unwrap();
        drop(tx);
        let lines = drain_with_queue(rx, book.clone()).await;
        let reply: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
        assert_eq!(
            reply,
            json!({"jsonrpc": "2.0", "id": 7, "result": {"stopReason": "cancelled"}})
        );
        let b = lock_prompts(&book);
        assert!(b.cancelled.is_empty() && b.ids.is_empty());
    }

    #[tokio::test]
    async fn a_turn_that_names_no_prompt_answers_nobody() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(1, json!(7));
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: Vec::new() })
            .await
            .unwrap();
        tx.send(EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "x".into() },
            usage: TokenUsage::default(),
            mispredictions: 0,
        })
        .await
        .unwrap();
        drop(tx);
        let lines = drain_with_queue(rx, book.clone()).await;
        let answers: Vec<&String> = lines.iter().filter(|l| l.contains("\"id\":7")).collect();
        assert_eq!(answers.len(), 1, "{lines:?}");
        assert!(answers[0].contains(SESSION_GONE), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("usage_update")),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn a_fallback_lasts_one_turn_and_never_becomes_the_model_option() {
        let (tx, rx) = mpsc::channel(8);
        tx.send(EngineEvent::FallbackModel {
            model: "backup".into(),
        })
        .await
        .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let config = test_config();
        let lines = drain_with(rx, PendingPrompt::default(), Arc::clone(&config)).await;
        assert!(
            lines.iter().all(|l| !l.contains("config_option_update")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("_hotl/session/update") && l.contains("fallback_model")),
            "{lines:?}"
        );
        let options = crate::acp_map::config_options(&lock_config(&config));
        let model = serde_json::to_value(&options[0]).unwrap();
        assert_eq!(model["currentValue"], "test-model");
    }

    /// 0033 Task 2: a burst already sitting in the queue folds into ONE
    /// frame — one JSON line, one flush, one client parse.
    #[tokio::test]
    async fn queued_text_deltas_coalesce_into_one_update() {
        let (tx, rx) = mpsc::channel(64);
        for chunk in ["a", "b", "c"] {
            tx.send(EngineEvent::TextDelta(chunk.into())).await.unwrap();
        }
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let lines = run_drain_events_capturing_writer(rx).await;
        let updates: Vec<_> = lines.iter().filter(|l| l.contains("text_delta")).collect();
        assert_eq!(updates.len(), 1, "burst must fold: {lines:?}");
        assert!(updates[0].contains("\"text\":\"abc\""), "{updates:?}");
    }

    /// 0062 T1: a queued burst of one child's prose is one frame; a chunk
    /// from a different child ends the fold, in order.
    #[tokio::test]
    async fn queued_child_text_coalesces_per_parent() {
        let standard = ClientCaps {
            ext: true,
            ..ClientCaps::default()
        };
        let frames_only = ClientCaps {
            frames_only: true,
            ..standard
        };
        for caps in [standard, frames_only] {
            let (tx, rx) = mpsc::channel(64);
            for id in ["s1", "s2"] {
                tx.send(EngineEvent::ToolStart {
                    id: id.into(),
                    name: "spawn".into(),
                    summary: "spawn".into(),
                    input: json!({"prompt": "look"}),
                })
                .await
                .unwrap();
            }
            for (p, t) in [("s1", "a"), ("s1", "b"), ("s2", "c"), ("s1", "d")] {
                tx.send(EngineEvent::ChildText {
                    parent_id: p.into(),
                    text: t.into(),
                })
                .await
                .unwrap();
            }
            tx.send(turn_done()).await.unwrap();
            drop(tx);
            let lines = drain_for(rx, PendingPrompt::default(), test_config(), caps).await;
            let frames: Vec<_> = lines.iter().filter(|l| l.contains("child_text")).collect();
            assert_eq!(frames.len(), 3, "s1 burst folds, s2 splits it: {lines:?}");
            assert!(
                frames[0].contains("\"parent_id\":\"s1\"") && frames[0].contains("\"text\":\"ab\""),
                "{frames:?}"
            );
            assert!(
                frames[1].contains("\"parent_id\":\"s2\"") && frames[1].contains("\"text\":\"c\""),
                "{frames:?}"
            );
            assert!(
                frames[2].contains("\"parent_id\":\"s1\"") && frames[2].contains("\"text\":\"d\""),
                "{frames:?}"
            );
            if caps.frames_only {
                for line in lines
                    .iter()
                    .filter(|l| l.contains("\"s1\"") || l.contains("\"s2\""))
                {
                    assert!(line.contains("\"_hotl/session/update\""), "{line}");
                    assert!(!line.contains("\"content\""), "{line}");
                }
            }
        }
    }

    /// Only *adjacent same-kind* deltas merge — a cross-kind event ends the
    /// fold and everything stays in order.
    #[tokio::test]
    async fn a_cross_kind_event_ends_the_fold_in_order() {
        let (tx, rx) = mpsc::channel(64);
        tx.send(EngineEvent::TextDelta("a".into())).await.unwrap();
        tx.send(EngineEvent::TextDelta("b".into())).await.unwrap();
        tx.send(EngineEvent::ToolStart {
            id: "t1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            input: serde_json::Value::Null,
        })
        .await
        .unwrap();
        tx.send(EngineEvent::TextDelta("c".into())).await.unwrap();
        tx.send(EngineEvent::ThinkingDelta("t1".into()))
            .await
            .unwrap();
        tx.send(EngineEvent::ThinkingDelta("t2".into()))
            .await
            .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let lines = run_drain_events_capturing_writer(rx).await;
        let kinds: Vec<&str> = lines
            .iter()
            .filter_map(|l| {
                let v: Value = serde_json::from_str(l).ok()?;
                match v["params"]["update"]["_meta"][crate::acp_map::META_FRAME]["type"].as_str()? {
                    "text_delta" => Some("text"),
                    "thinking_delta" => Some("thinking"),
                    "tool_start" => Some("tool"),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(kinds, ["text", "tool", "text", "thinking"], "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("\"text\":\"ab\"")));
        assert!(lines.iter().any(|l| l.contains("\"text\":\"t1t2\"")));
    }
}

#[cfg(test)]
mod parked_tests {
    use super::*;

    fn connection() -> Connection {
        let writer = Writer::new(tokio::io::sink());
        let info = ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        };
        let mut connection = Connection::new(writer, Box::new(|_| Err("no".into())), info, None);
        connection.set_client_caps(ClientCaps {
            ext: true,
            elicitation_form: true,
            ..ClientCaps::default()
        });
        connection
    }

    fn parked_values(connection: &Connection) -> Vec<Value> {
        connection
            .parked_requests()
            .iter()
            .map(|line| serde_json::from_slice(line).expect("a parked request is JSON"))
            .collect()
    }

    fn sent_at(what: Request, at: std::time::Instant) -> Sent {
        Sent {
            what,
            at,
            client: ShownTo::new(u64::MAX),
        }
    }

    fn ask(at: std::time::Instant) -> (AskSlot, oneshot::Receiver<AskReply>) {
        let (reply, rx) = oneshot::channel();
        (
            AskSlot {
                reply,
                offered: crate::acp_map::ask_options("bash: ls", false),
                ext: true,
                sent: sent_at(ask_request("bash: ls"), at),
            },
            rx,
        )
    }

    fn two_hours_ago() -> std::time::Instant {
        std::time::Instant::now() - std::time::Duration::from_secs(7200)
    }

    #[tokio::test]
    async fn only_asks_past_the_deadline_are_denied_and_the_denial_says_why() {
        let connection = connection();
        let (old, old_rx) = ask(two_hours_ago());
        let (fresh, fresh_rx) = ask(std::time::Instant::now());
        park(&connection.parked, |_| Parked::Ask(old));
        park(&connection.parked, |_| Parked::Ask(fresh));
        assert_eq!(
            connection.expire_parked(std::time::Duration::from_secs(3600)),
            vec![1]
        );
        match old_rx.await.expect("the expired ask was answered") {
            AskReply::Deny { message } => assert_eq!(
                message.as_deref(),
                Some("expired after 3600 s with no human")
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(connection.parked.len(), 1);
        let parked = parked_values(&connection);
        assert_eq!(parked.len(), 2);
        assert_eq!(parked[0]["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(parked[1]["id"], 2);
        drop(fresh_rx);
        assert!(connection.parked_requests().is_empty());
    }

    #[tokio::test]
    async fn an_expired_egress_ask_is_no_answer_not_a_session_deny() {
        let connection = connection();
        let (reply, rx) = oneshot::channel();
        park(&connection.parked, |_| {
            Parked::Egress(EgressSlot {
                reply,
                sent: sent_at(
                    Request::Egress {
                        session_id: "s".into(),
                        host: "example.com".into(),
                    },
                    two_hours_ago(),
                ),
            })
        });
        assert_eq!(
            connection.expire_parked(std::time::Duration::from_secs(3600)),
            vec![1]
        );
        assert_eq!(
            rx.await.expect("the expired egress ask was answered"),
            hotl_tools::net::EgressDecision::NoAnswer
        );
    }

    #[tokio::test]
    async fn a_parked_question_expires_like_an_ask() {
        let connection = connection();
        let (ask_slot, ask_rx) = ask(two_hours_ago());
        let (old_tx, old_rx) = oneshot::channel();
        let (fresh_tx, fresh_rx) = oneshot::channel();
        park(&connection.parked, |_| Parked::Ask(ask_slot));
        park(&connection.parked, |_| {
            Parked::Question(QuestionSlot {
                reply: old_tx,
                form: None,
                sent: sent_at(question_request(&[]), two_hours_ago()),
            })
        });
        let fresh = park(&connection.parked, |_| {
            Parked::Question(QuestionSlot {
                reply: fresh_tx,
                form: None,
                sent: sent_at(question_request(&[]), std::time::Instant::now()),
            })
        })
        .expect("the fresh question is parked");
        assert_eq!(
            connection.expire_parked(std::time::Duration::ZERO),
            Vec::<u64>::new(),
            "a zero expiry never expires anything"
        );
        assert_eq!(
            connection.expire_parked(std::time::Duration::from_secs(3600)),
            vec![1, 2]
        );
        assert!(matches!(ask_rx.await, Ok(AskReply::Deny { .. })));
        assert_eq!(
            old_rx.await.expect("the expired question was answered"),
            hotl_types::QuestionAnswer::NoHuman
        );
        let parked = parked_values(&connection);
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0]["method"], "elicitation/create");
        assert_eq!(parked[0]["id"], fresh);
        drop(fresh_rx);
    }

    fn line_values(buf: &[u8]) -> Vec<Value> {
        buf.split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).expect("a line is JSON"))
            .collect()
    }

    #[tokio::test]
    async fn an_ask_reads_the_file_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "before\n").unwrap();
        let parked = ParkedMap::default();
        let (tx, rx) = mpsc::channel(4);
        let (reply, reply_rx) = oneshot::channel();
        tx.send(EngineEvent::Ask {
            summary: "write old.txt".into(),
            protected_why: None,
            call_id: "w1".into(),
            tool: "write".into(),
            input: json!({"path": "old.txt", "content": "after\n"}),
            origin: hotl_engine::AskOrigin::Tool,
            session_grant: None,
            reply,
        })
        .await
        .unwrap();
        let (write, read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let caps = ClientCaps {
            ext: true,
            ..ClientCaps::default()
        };
        let drain = tokio::spawn(drain_events(
            rx,
            writer.clone(),
            Arc::clone(&parked),
            PendingPrompt::default(),
            "s".into(),
            "m".into(),
            Arc::default(),
            Arc::new(std::sync::Mutex::new(crate::acp_map::ConfigState {
                model: "m".into(),
                plan: false,
                effort: "default".into(),
                models: Vec::new(),
                ext: false,
                context_window: 200_000,
            })),
            EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            Arc::new(std::sync::Mutex::new(caps)),
            crate::acp_map::ToolCalls::rooted(dir.path()),
            None,
        ));
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(read));
        let request = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines.next_line().await.unwrap().expect("a line");
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["method"] == "session/request_permission" {
                    return value;
                }
            }
        })
        .await
        .expect("the ask was sent");
        assert_eq!(
            request["params"]["toolCall"]["content"][0]["oldText"],
            "before\n"
        );
        std::fs::write(dir.path().join("old.txt"), "changed on disk\n").unwrap();
        let mut rebuilt = Vec::new();
        parked.each_mut(|id, slot| {
            rebuilt.extend(slot.sent().what.build(id, &ClientCaps::default()));
        });
        let rebuilt = line_values(&rebuilt.concat());
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(
            rebuilt[0]["params"]["toolCall"]["content"][0]["oldText"], "before\n",
            "a rebuilt ask uses the text read when the ask arrived"
        );
        assert!(!rebuilt[0].to_string().contains("changed on disk"));
        drop(tx);
        tokio::time::timeout(std::time::Duration::from_secs(10), drain)
            .await
            .expect("the drain ends when its events end")
            .unwrap();
        drop(reply_rx);
    }

    #[tokio::test]
    async fn a_parked_ask_is_rebuilt_for_a_client_with_different_capabilities() {
        let mut connection = connection();
        let input = json!({"path": "a.rs", "old_string": "x", "new_string": "y"});
        let view = crate::acp_map::AskView {
            call_id: "e1",
            tool: "edit",
            input: &input,
            summary: "edit a.rs",
            protected_why: Some("a protected file"),
            session_grant: None,
        };
        let asked = crate::acp_map::ToolCalls::rooted("/r").asked(&view, None);
        let (reply, _rx) = oneshot::channel();
        park(&connection.parked, |_| {
            Parked::Ask(AskSlot {
                reply,
                offered: crate::acp_map::ask_options("edit a.rs", false),
                ext: true,
                sent: sent_at(
                    Request::Ask {
                        session_id: "s".into(),
                        asked: Box::new(asked),
                        options: crate::acp_map::ask_options("edit a.rs", false),
                    },
                    std::time::Instant::now(),
                ),
            })
        });
        connection.set_client_caps(ClientCaps::default());
        let plain = parked_values(&connection);
        let call = &plain[1]["params"]["toolCall"];
        assert_eq!(call["title"], "edit a.rs — a protected file");
        assert!(call.get("_meta").is_none(), "{call}");
        assert_eq!(call["content"][0]["oldText"], "x");
        connection.writer.reinitialized();
        connection.set_client_caps(ClientCaps {
            ext: true,
            ..ClientCaps::default()
        });
        let ext = parked_values(&connection);
        let call = &ext[1]["params"]["toolCall"];
        assert_eq!(call["title"], "edit a.rs");
        assert_eq!(
            call["_meta"][crate::acp_map::META_ASK]["diff"],
            json!([{"op": "del", "text": "x"}, {"op": "add", "text": "y"}])
        );
        assert_eq!(call["content"][0]["newText"], "y");
    }
}

#[cfg(test)]
fn ask_request(summary: &str) -> Request {
    let input = json!({"command": "ls"});
    let view = crate::acp_map::AskView {
        call_id: "c1",
        tool: "bash",
        input: &input,
        summary,
        protected_why: None,
        session_grant: None,
    };
    let mut calls = crate::acp_map::ToolCalls::default();
    Request::Ask {
        session_id: "s".into(),
        asked: Box::new(calls.asked(&view, None)),
        options: crate::acp_map::ask_options(summary, false),
    }
}

#[cfg(test)]
fn question_request(labels: &[&str]) -> Request {
    Request::Question {
        session_id: "s".into(),
        question: hotl_types::Question {
            header: "h".into(),
            prompt: "p".into(),
            options: labels
                .iter()
                .map(|l| hotl_types::QuestionOption {
                    label: l.to_string(),
                    description: None,
                })
                .collect(),
            multi: false,
        },
    }
}

#[cfg(test)]
mod question_reply_tests {
    use super::*;

    #[test]
    fn a_permission_shaped_reply_to_a_question_is_no_human() {
        let (tx, _rx) = oneshot::channel();
        let slot = QuestionSlot {
            reply: tx,
            form: Some(FormAsk {
                offered: vec!["MVP".into()],
                multi: false,
            }),
            sent: Sent {
                what: question_request(&["MVP"]),
                at: std::time::Instant::now(),
                client: ShownTo::new(0),
            },
        };
        let msg =
            json!({"id": 1, "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}});
        assert_eq!(
            question_reply_of(&msg, &slot),
            hotl_types::QuestionAnswer::NoHuman
        );
    }
}

#[cfg(test)]
mod ask_reply_tests {
    use super::*;

    fn slot(summary: &str, ext: bool) -> (AskSlot, oneshot::Receiver<AskReply>) {
        let (reply, rx) = oneshot::channel();
        (
            AskSlot {
                reply,
                offered: crate::acp_map::ask_options(summary, false),
                ext,
                sent: Sent {
                    what: ask_request(summary),
                    at: std::time::Instant::now(),
                    client: ShownTo::new(0),
                },
            },
            rx,
        )
    }

    #[test]
    fn documented_client_replies_parse_and_validate() {
        use hotl_types::QuestionAnswer;
        let (ext, _rx) = slot("bash [sandboxed:seatbelt]: cat ~/.ssh/id", true);
        let answer = |result: Value| ask_reply_of(&json!({"id": 1, "result": result}), &ext);
        let examples = [
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-secret-reads"}}),
            json!({"outcome": {"outcome": "selected", "optionId": "deny"}, "_meta": {"hotl.dev/reply": {"message": "no"}}}),
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}, "_meta": {"hotl.dev/reply": {"respond": "use main"}}}),
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}, "_meta": {"hotl.dev/reply": {"input": {"command": "ls"}}}}),
            json!({"outcome": {"outcome": "cancelled"}}),
        ];
        assert_eq!(answer(examples[0].clone()), AskReply::Allow);
        assert_eq!(answer(examples[1].clone()), AskReply::AllowWithSecretReads);
        assert_eq!(
            answer(examples[2].clone()),
            AskReply::Deny {
                message: Some("no".into())
            }
        );
        assert_eq!(
            answer(examples[3].clone()),
            AskReply::Respond {
                content: "use main".into()
            }
        );
        assert_eq!(
            answer(examples[4].clone()),
            AskReply::AllowEdited {
                input: json!({"command": "ls"})
            }
        );
        assert_eq!(
            answer(examples[5].clone()),
            AskReply::Deny { message: None }
        );
        let q = |v: Value| question_answer_from_result(Some(&v));
        assert_eq!(
            q(json!({"selected": ["MVP"]})),
            QuestionAnswer::Selected(vec!["MVP".into()])
        );
        assert_eq!(
            q(json!({"freeText": "later"})),
            QuestionAnswer::FreeText("later".into())
        );
        let schema = crate::acp_ext::schema();
        let defs = &schema["$defs"];
        let mut cases: Vec<(&str, Value)> = examples
            .iter()
            .filter_map(|e| e.pointer("/_meta/hotl.dev~1reply"))
            .map(|r| ("Reply", r.clone()))
            .collect();
        assert_eq!(cases.len(), 3);
        cases.push(("QuestionReply", json!({"selected": ["MVP"]})));
        cases.push(("QuestionReply", json!({"freeText": "later"})));
        for (def, example) in cases {
            let mut sub = defs[def].clone();
            sub["$defs"] = defs.clone();
            let v = jsonschema::validator_for(&sub).expect("a valid schema");
            assert!(v.is_valid(&example), "{def} rejects {example}");
        }
    }

    #[test]
    fn a_reply_that_is_not_a_permission_response_denies() {
        let (plain, _rx) = slot("bash: ls", false);
        for msg in [
            json!({"id": 1}),
            json!({"id": 1, "error": {"code": -32603, "message": "x"}}),
            json!({"id": 1, "result": {"allow": true}}),
            json!({"id": 1, "result": {"outcome": {"outcome": "maybe"}}}),
            json!({"id": 1, "result": {"outcome": {"outcome": "selected"}}}),
        ] {
            assert_eq!(
                ask_reply_of(&msg, &plain),
                AskReply::Deny { message: None },
                "{msg}"
            );
        }
    }

    #[test]
    fn an_egress_reply_allows_on_allow_denies_on_deny_and_is_no_answer_otherwise() {
        use hotl_tools::net::EgressDecision;
        let decide = |result: Value| egress_decision_of(&json!({"id": 1, "result": result}));
        assert_eq!(
            decide(json!({"outcome": {"outcome": "selected", "optionId": "allow"}})),
            EgressDecision::Allow
        );
        assert_eq!(
            decide(json!({"outcome": {"outcome": "selected", "optionId": "deny"}})),
            EgressDecision::Deny
        );
        for result in [
            json!({"outcome": {"outcome": "selected", "optionId": "allow-secret-reads"}}),
            json!({"outcome": {"outcome": "cancelled"}}),
            json!({"allow": true}),
        ] {
            assert_eq!(decide(result.clone()), EgressDecision::NoAnswer, "{result}");
        }
        assert_eq!(
            egress_decision_of(&json!({"id": 1})),
            EgressDecision::NoAnswer
        );
        assert_eq!(
            egress_decision_of(&json!({"id": 1, "error": {"code": -32603, "message": "x"}})),
            EgressDecision::NoAnswer
        );
    }
}

// --- Typed payloads (0076 D2) -------------------------------------------------
//
// Every result and notification body this server writes, as types, so the
// published schema (`acp_ext::schema`) is generated from what is actually sent.
// Field order is the wire order (`preserve_order` serializes declaration order).

/// `{name, description}` — a skill or workflow in a roster.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RosterEntry {
    pub name: String,
    pub description: String,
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
    let ext = meta(crate::acp_ext::META_EXT).and_then(Value::as_u64) == Some(1);
    ClientCaps {
        ext,
        notices: session.is_some_and(|s| s.notices.is_some()),
        compaction: session.is_some_and(|s| s.compaction.is_some()),
        elicitation_form: caps.elicitation.as_ref().is_some_and(|e| e.form.is_some()),
        auth_terminal: caps.auth.terminal,
        frames_only: ext
            && meta(crate::acp_ext::META_FRAMES).and_then(Value::as_str) == Some("only"),
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HotlInit {
    pub skills: Vec<RosterEntry>,
    pub workflows: Vec<RosterEntry>,
    pub default_mode: String,
    pub default_plan: bool,
    pub context_window: u64,
    pub stream_idle_secs: u64,
    pub acp_schema: String,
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

pub const META_INIT: &str = "hotl.dev/init";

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

/// `{path, branch}` of a session's worktree.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: String,
}

pub const META_OPEN: &str = "hotl.dev/open";
pub const META_SESSION: &str = "hotl.dev/session";
pub const META_MODEL: &str = "hotl.dev/model";

/// Absent keys mean something different from `null` (probe failed / never
/// set / same model).
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionOpenExtras {
    pub name: Option<String>,
    pub plan: bool,
    pub default_effort: Option<String>,
    pub goal: Option<String>,
    /// Feature detection: an old server never sends it.
    pub images: bool,
    pub todos: Vec<hotl_types::Todo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Absent = never set; `null` = explicitly cleared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_schedule: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

pub const META_TURN: &str = "hotl.dev/turn";

pub const META_OUTPUT_SCHEMA: &str = "hotl.dev/outputSchema";

pub const META_OUTPUT: &str = "hotl.dev/output";

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TurnMeta {
    pub outcome: crate::wire::OutcomeFrame,
    pub usage: crate::wire::UsageFrame,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mispredictions: Option<u32>,
}

/// `{"ok": true}`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Ack {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ModelAck {
    pub ok: bool,
    pub model: String,
    /// `false` = parked until the running turn ends.
    pub applied: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GoalAck {
    pub ok: bool,
    pub goal: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct StoppedAck {
    pub ok: bool,
    pub stopped: bool,
}

/// `_hotl/session/reload_config` with no open session.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReloadAck {
    pub ok: bool,
    pub model: String,
    pub warnings: Vec<String>,
}

/// `_hotl/session/reload_config` with an open session (it is re-opened).
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReloadSessionAck {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub ok: bool,
    pub session_id: String,
    pub model: String,
    pub mode: String,
    pub plan: bool,
    pub context_window: u64,
    pub skills: Vec<RosterEntry>,
    pub workflows: Vec<RosterEntry>,
    pub warnings: Vec<String>,
}

/// `_hotl/session/steer` and `_hotl/session/aside`: `false` = there was no turn to queue on.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Queued {
    pub queued: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryEntryRow {
    pub date: String,
    pub note: String,
}

/// One background job in a `jobs_report`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct JobRow {
    pub id: String,
    pub pid: u32,
    pub command: String,
    pub started_ms: u64,
    pub detached: bool,
    /// `running` | `done`.
    pub state: String,
    /// The exit status once `done`; `null` while running.
    pub rc: Option<String>,
    pub secs: u64,
}

/// One sub-agent in a `children_report`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ChildRow {
    pub id: String,
    pub call_id: Option<String>,
    pub agent_type: String,
    pub summary: String,
    pub started_ms: u64,
    pub background: bool,
    pub isolated: bool,
    /// `running` | `done` | `closed`.
    pub state: String,
    /// Set once `done`.
    pub ok: Option<bool>,
    pub secs: u64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(
    description = "One allow or deny rule from config.toml or the admin file, in a permissions_report"
)]
pub struct RuleRow {
    #[schemars(description = "allow or deny")]
    pub kind: String,
    #[schemars(description = "admin (the admin file) or user (config.toml)")]
    pub source: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(
    description = "One allow-for-this-session pass; id is the number /permissions forget takes"
)]
pub struct GrantRow {
    pub id: u32,
    pub tool: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(description = "One host a person allowed or denied at a network ask in this session")]
pub struct HostRow {
    pub host: String,
    pub allowed: bool,
}

/// `session/update` bodies only the ACP surface sends.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpOnlyUpdate {
    MemoryReport {
        mode: String,
        path: String,
        bytes: usize,
        cap: usize,
        entries: Vec<MemoryEntryRow>,
    },
    ConfigReloadFailed {
        reason: String,
    },
    ContextReport {
        window: u64,
        rows: Vec<hotl_types::ContextRow>,
    },
    JobsReport {
        jobs: Vec<JobRow>,
    },
    ChildrenReport {
        children: Vec<ChildRow>,
    },
    #[schemars(
        description = "The reply to _hotl/session/permissions: the mode, the rules, the session passes and the hosts answered at a network ask"
    )]
    PermissionsReport {
        mode: String,
        plan: bool,
        rules: Vec<RuleRow>,
        grants: Vec<GrantRow>,
        hosts: Vec<HostRow>,
    },
    #[schemars(
        description = "The reply to _hotl/session/permissions/forget: what was removed; both lists are empty when nothing matched the target"
    )]
    PermissionsForgot {
        target: String,
        grants: Vec<GrantRow>,
        hosts: Vec<HostRow>,
    },
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReplayUpdate {
    #[schemars(
        description = "A stored ! command note, replayed as a finished shell card by session/load and by a session/resume that asked for replayTurns"
    )]
    ShellReplay {
        command: String,
        output: String,
        exit_code: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schemars(description = "One of exited, signaled, failed, timed_out, cancelled")]
        end: Option<String>,
    },
    #[schemars(
        description = "Sent first by a session/resume that asked for replayTurns when earlier turns were left out"
    )]
    ReplayGap { turns: usize },
    #[schemars(
        description = "A stored prompt, replayed by a session/resume that asked for replayTurns"
    )]
    UserReplay { text: String, steer: bool },
    #[schemars(
        description = "A stored answer, replayed by a session/resume that asked for replayTurns"
    )]
    AssistantReplay { text: String },
    #[schemars(
        description = "A stored tool call, replayed by a session/resume that asked for replayTurns; it carries the counts of the result, never the result"
    )]
    ToolReplay {
        id: String,
        name: String,
        summary: String,
        ok: bool,
        lines: u64,
        bytes: u64,
    },
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
pub enum ExtUpdate {
    Stream(crate::wire::Frame),
    Replay(ReplayUpdate),
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExtSessionUpdateParams {
    pub session_id: String,
    pub update: ExtUpdate,
}

/// Server → client `_hotl/session/request_question` params.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestQuestionParams {
    pub session_id: String,
    pub header: String,
    pub prompt: String,
    pub options: Vec<hotl_types::QuestionOption>,
    pub multi: bool,
}

/// What a client answers `_hotl/session/request_question` with. Schema only.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)] // schema-only
pub enum QuestionReply {
    /// Option labels, as shown.
    Selected { selected: Vec<String> },
    FreeText {
        #[serde(rename = "freeText")]
        free_text: String,
    },
}

fn to_json<T: Serialize>(payload: &T) -> Value {
    serde_json::to_value(payload).expect("an ACP payload always serializes")
}

#[cfg(test)]
mod line_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

    const LIMIT: Duration = Duration::from_secs(20);

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    struct Peer {
        write: WriteHalf<DuplexStream>,
        lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    }

    impl Peer {
        fn start() -> Peer {
            let (client, server) = tokio::io::duplex(64 * 1024);
            let (read, write) = tokio::io::split(server);
            tokio::spawn(serve(
                read,
                write,
                Box::new(|_| Err("no".into())),
                info(),
                None,
                None,
            ));
            let (read, write) = tokio::io::split(client);
            Peer {
                write,
                lines: BufReader::new(read).lines(),
            }
        }

        async fn raw(&mut self, bytes: &[u8]) {
            tokio::time::timeout(LIMIT, self.write.write_all(bytes))
                .await
                .expect("the server keeps reading")
                .unwrap();
        }

        async fn initialize(&mut self, id: u64) {
            let line = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {"protocolVersion": 1}});
            self.raw(format!("{line}\n").as_bytes()).await;
        }

        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(LIMIT, self.lines.next_line())
                .await
                .expect("a reply in time")
                .unwrap()
                .expect("the server is still there");
            serde_json::from_str(&line).unwrap()
        }

        async fn served(&mut self, id: u64) {
            self.initialize(id).await;
            let reply = self.next().await;
            assert_eq!(reply["id"], json!(id), "{reply}");
            assert!(reply.get("result").is_some(), "{reply}");
        }
    }

    fn refusal(code: i64, message: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": message}})
    }

    #[tokio::test]
    async fn a_line_that_is_not_utf8_gets_a_parse_error_and_the_next_request_is_served() {
        let mut peer = Peer::start();
        peer.raw(b"\xff\xfe\n").await;
        assert_eq!(
            peer.next().await,
            refusal(-32700, "parse error: the line is not valid JSON")
        );
        peer.raw(b"{not json\n").await;
        assert_eq!(
            peer.next().await,
            refusal(-32700, "parse error: the line is not valid JSON")
        );
        peer.served(7).await;
    }

    #[tokio::test]
    async fn an_over_long_line_gets_an_error_and_the_connection_stays_open() {
        let mut peer = Peer::start();
        let mut big = vec![b'x'; hotl_rpc::SERVER_LINE_MAX + 1];
        big.push(b'\n');
        peer.raw(&big).await;
        drop(big);
        assert_eq!(
            peer.next().await,
            refusal(-32600, "message too large: over 67108864 bytes on one line")
        );
        peer.served(8).await;
    }

    #[tokio::test]
    async fn a_batch_is_refused_by_name() {
        let mut peer = Peer::start();
        peer.raw(b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}]\n")
            .await;
        assert_eq!(
            peer.next().await,
            refusal(-32600, "batch requests are not supported")
        );
        peer.raw(b"42\n").await;
        assert_eq!(
            peer.next().await,
            refusal(-32600, "invalid request: not a JSON object")
        );
        peer.served(9).await;
    }

    #[tokio::test]
    async fn a_cancel_with_an_id_is_answered_with_null() {
        let mut peer = Peer::start();
        peer.raw(b"{\"jsonrpc\":\"2.0\",\"id\":\"c1\",\"method\":\"session/cancel\",\"params\":{\"sessionId\":\"s1\"}}\n")
            .await;
        assert_eq!(
            peer.next().await,
            json!({"jsonrpc": "2.0", "id": "c1", "result": null})
        );
    }

    #[tokio::test]
    async fn a_cancel_without_an_id_is_not_answered() {
        let mut peer = Peer::start();
        peer.raw(b"{\"jsonrpc\":\"2.0\",\"method\":\"session/cancel\",\"params\":{\"sessionId\":\"s1\"}}\n")
            .await;
        peer.served(10).await;
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    use hotl_provider::{ScriptedProvider, StreamEvent};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    fn long_stream() -> Vec<Result<StreamEvent, hotl_provider::ProviderError>> {
        let mut events = vec![
            Ok(StreamEvent::Started { request_id: None }),
            Ok(StreamEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            }),
        ];
        for _ in 0..400 {
            events.push(Ok(StreamEvent::TextDelta {
                index: 0,
                text: "x".repeat(512),
            }));
        }
        ScriptedProvider::hang_after(events)
    }

    fn factory() -> SessionFactory {
        factory_ending(false)
    }

    fn factory_ending(gone: bool) -> SessionFactory {
        Box::new(move |spec| {
            let name = match spec {
                SessionSpec::New { name, .. }
                | SessionSpec::Load { name, .. }
                | SessionSpec::Fork { name, .. } => name,
            };
            let log =
                hotl_store::SessionLog::create_ephemeral("m", None, hotl_store::Masker::empty(), 0)
                    .expect("log");
            let session_id = log.session_id.clone();
            Ok(SessionOpen {
                history: Vec::new(),
                memory_mode: None,
                worktree: None,
                lease: None,
                color: None,
                handle: spawn(gone, {
                    let mut deps = hotl_testkit::session_deps(
                        Arc::new(ScriptedProvider::new(vec![long_stream()])),
                        log,
                    );
                    deps.system = "sys".into();
                    deps.cwd = std::env::temp_dir();
                    deps.config = hotl_engine::EngineConfig {
                        max_turns: 6,
                        ..Default::default()
                    };
                    deps
                }),
                name,
                mode: "ask".to_string(),
                plan: false,
                default_effort: None,
                effort_schedule: None,
                goal: None,
                todos: Vec::new(),
                effort: None,
                previous_model: None,
                session_id,
                warnings: Vec::new(),
                mcp_warnings: Vec::new(),
                title: None,
                model: None,
            })
        })
    }

    fn spawn(gone: bool, deps: hotl_engine::SessionDeps) -> SessionHandle {
        if !gone {
            return hotl_engine::spawn_session(deps);
        }
        let (cmd, unread) = hotl_engine::session_channel();
        drop(unread);
        let (ended, commands) = hotl_engine::session_channel();
        drop(ended);
        hotl_engine::spawn_session_with(deps, cmd, commands)
    }

    #[tokio::test]
    async fn a_prompt_sent_after_the_session_ended_gets_an_error() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        tokio::spawn(serve(
            sread,
            swrite,
            factory_ending(true),
            info(),
            None,
            None,
        ));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        let mut answer = async |id: u64| -> Value {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let line = lines.next_line().await.expect("read").expect("a line");
                    let msg: Value = serde_json::from_str(&line).expect("json");
                    if msg["id"] == id {
                        return msg;
                    }
                }
            })
            .await
            .expect("answered in time")
        };
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
        )
        .await;
        assert!(answer(1).await.get("result").is_some());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        assert_eq!(
            answer(2).await,
            json!({"jsonrpc": "2.0", "id": 2, "error": {"code": codes::INTERNAL, "message": SESSION_GONE}})
        );
    }

    async fn send_line(w: &mut (impl AsyncWrite + Unpin), v: Value) {
        let mut line = v.to_string();
        line.push('\n');
        w.write_all(line.as_bytes()).await.expect("write");
        w.flush().await.expect("flush");
    }

    #[tokio::test]
    async fn a_client_that_writes_without_reading_does_not_stop_the_server_reading() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        tokio::spawn(serve(sread, swrite, factory(), info(), None, None));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();

        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines.next_line().await.expect("read").expect("a line");
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["id"] == 1 {
                    break;
                }
            }
        })
        .await
        .expect("session/new answered");

        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":3,"method":"_hotl/session/jobs","params":{}}),
        )
        .await;
        let big = json!({"jsonrpc":"2.0","id":4,"method":"_hotl/session/steer","params":{"text":"y".repeat(200 * 1024)}});
        let wrote = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            send_line(&mut cwrite, big),
        )
        .await;
        assert!(
            wrote.is_ok(),
            "the server stopped reading while its own output was not being read"
        );
        drop(lines);
    }

    #[tokio::test]
    async fn a_client_that_never_reads_ends_serve_with_client_not_reading() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        let served = tokio::spawn(serve(
            sread,
            swrite,
            factory(),
            info(),
            None,
            Some(std::time::Duration::from_millis(300)),
        ));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines.next_line().await.expect("read").expect("a line");
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["id"] == 1 {
                    break;
                }
            }
        })
        .await
        .expect("session/new answered");
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        let end = tokio::time::timeout(std::time::Duration::from_secs(10), served)
            .await
            .expect("serve ends when the client stops reading")
            .unwrap();
        assert_eq!(end, ServeEnd::ClientNotReading);
        drop(lines);
    }

    #[test]
    fn serve_names_why_the_client_was_dropped() {
        use hotl_rpc::Closed;
        assert_eq!(serve_end(Some(Closed::InputClosed(None))), None);
        assert_eq!(
            serve_end(Some(Closed::WriteTimedOut(ACP_WRITE_TIMEOUT))),
            Some(ServeEnd::ClientNotReading)
        );
        assert_eq!(
            serve_end(Some(Closed::NotReading)),
            Some(ServeEnd::RepliesNotRead)
        );
    }

    #[tokio::test]
    async fn every_reply_is_written_before_serve_returns_on_end_of_input() {
        use futures_util::FutureExt;
        use tokio::io::AsyncReadExt;
        let mut input = Vec::new();
        for id in 1..=400 {
            input.extend_from_slice(
                format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"nope\"}}\n").as_bytes(),
            );
        }
        let (mut client, server) = tokio::io::duplex(8 * 1024 * 1024);
        let end = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            serve(
                std::io::Cursor::new(input),
                server,
                factory(),
                info(),
                None,
                None,
            ),
        )
        .await
        .expect("serve ends when its input ends");
        assert_eq!(end, ServeEnd::InputClosed);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        while let Some(Ok(n)) = client.read(&mut buf).now_or_never() {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let replies = out.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count();
        assert_eq!(replies, 400);
    }
}

#[cfg(test)]
mod caps_tests {
    use super::*;

    fn caps(meta: Value) -> ClientCaps {
        caps_of_initialize(&json!({
            "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {"_meta": meta}}
        }))
    }

    #[test]
    fn the_frames_only_key_is_read_from_initialize() {
        let asked = caps(json!({"hotl.dev/extensions": 1, "hotl.dev/frames": "only"}));
        assert!(asked.ext && asked.frames_only, "{asked:?}");
        assert!(!caps(json!({"hotl.dev/extensions": 1})).frames_only);
        assert!(!caps(json!({"hotl.dev/extensions": 1, "hotl.dev/frames": "all"})).frames_only);
        assert!(!caps(json!({"hotl.dev/extensions": 1, "hotl.dev/frames": true})).frames_only);
        assert!(!caps(json!({"hotl.dev/frames": "only"})).frames_only);
    }
}

#[cfg(test)]
mod no_key_tests {
    #[test]
    fn the_acp_no_key_message_does_not_mention_setup() {
        assert!(!super::NO_KEY_MESSAGE.contains("setup"));
        assert_eq!(
            super::NO_KEY_MESSAGE,
            "no API key — set ANTHROPIC_API_KEY (or HOTL_MODEL and that provider's key) in the \
             environment hotl starts from, then run `hotl doctor`"
        );
    }
}

#[cfg(test)]
pub(crate) mod serve_tests {
    use super::*;
    use hotl_engine::spawn_session;
    use hotl_store::{Masker, SessionLog};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    pub(crate) struct SlowSessionEnd(std::path::PathBuf);

    impl hotl_engine::hooks::Hooks for SlowSessionEnd {
        fn pre_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _input: &'a serde_json::Value,
        ) -> futures_util::future::BoxFuture<'a, hotl_engine::hooks::PreToolDecision> {
            Box::pin(async { hotl_engine::hooks::PreToolDecision::Continue })
        }
        fn post_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _result: &'a str,
            _truncated: bool,
        ) -> futures_util::future::BoxFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn on_session_end<'a>(
            &'a self,
            _actor: &'a str,
        ) -> futures_util::future::BoxFuture<'a, ()> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                std::fs::write(&self.0, "ended").unwrap();
            })
        }
    }

    pub(crate) fn slow_session_end(
        marker: &std::path::Path,
    ) -> std::sync::Arc<dyn hotl_engine::hooks::Hooks> {
        std::sync::Arc::new(SlowSessionEnd(marker.to_path_buf()))
    }

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    fn hooked_factory(hooks: Arc<dyn hotl_engine::hooks::Hooks>) -> SessionFactory {
        Box::new(move |_spec| {
            let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0)
                .map_err(|e| e.to_string())?;
            let session_id = log.session_id.clone();
            let provider = Arc::new(hotl_provider::ScriptedProvider::new(vec![
                hotl_provider::ScriptedProvider::text_reply("done"),
            ]));
            Ok(SessionOpen {
                history: Vec::new(),
                memory_mode: None,
                worktree: None,
                lease: None,
                color: None,
                handle: {
                    let mut deps = hotl_testkit::session_deps(provider, log);
                    deps.system = "sys".into();
                    deps.hooks = Some(Arc::clone(&hooks));
                    spawn_session(deps)
                },
                name: None,
                mode: "ask".into(),
                plan: false,
                default_effort: None,
                effort_schedule: None,
                goal: None,
                todos: Vec::new(),
                effort: None,
                previous_model: None,
                session_id,
                warnings: Vec::new(),
                mcp_warnings: Vec::new(),
                title: None,
                model: None,
            })
        })
    }

    #[tokio::test]
    async fn an_acp_client_that_disconnects_lets_session_end_finish() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ended");
        let factory = hooked_factory(slow_session_end(&marker));
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        let task = tokio::spawn(serve(sread, swrite, factory, info(), None, None));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        for msg in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": std::env::temp_dir(), "mcpServers": []}}),
        ] {
            cwrite
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("the server hung up");
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["id"] == 2 {
                    assert!(msg.get("result").is_some(), "{msg}");
                    break;
                }
            }
        })
        .await
        .expect("the session opens");
        drop(cwrite);
        drop(lines);
        tokio::time::timeout(std::time::Duration::from_secs(30), task)
            .await
            .expect("the server returns once the client is gone")
            .unwrap();
        assert!(
            marker.exists(),
            "the session end hook finished before the server returned"
        );
    }
}

#[cfg(test)]
mod permissions_tests {
    use super::*;
    use hotl_provider::ScriptedProvider;
    use hotl_tools::rules::{AdminRules, Rules, SessionGrants};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn rules() -> Rules {
        let (mut rules, _) = Rules::from_sections(
            Some("[[allow]]\ntool = \"bash\"\nprefix = \"cargo \"\n"),
            Some("[[deny]]\ntool = \"bash\"\nprefix = \"git push\"\n"),
        )
        .unwrap();
        rules.merge_admin(
            AdminRules::from_toml("[[allow]]\ntool = \"bash\"\nprefix = \"make \"\n").unwrap(),
        );
        rules
    }

    fn grants() -> SessionGrants {
        let grants = SessionGrants::new(std::env::temp_dir());
        grants
            .add("bash", &json!({"command": "cargo test -p hotl-tui"}))
            .unwrap();
        grants
            .add("bash", &json!({"command": "cargo clippy"}))
            .unwrap();
        grants
    }

    fn hosts() -> Vec<(String, bool)> {
        vec![
            ("example.com".into(), false),
            ("registry.npmjs.org".into(), true),
        ]
    }

    #[test]
    fn the_permissions_report_lists_rules_grants_and_hosts() {
        let report = serde_json::to_value(permissions_report(
            "ask",
            true,
            &rules(),
            &grants(),
            hosts(),
        ))
        .unwrap();
        assert_eq!(
            report,
            json!({
                "type": "permissions_report",
                "mode": "ask",
                "plan": true,
                "rules": [
                    {"kind": "allow", "source": "admin", "text": "bash prefix \"make \""},
                    {"kind": "allow", "source": "user", "text": "bash prefix \"cargo \""},
                    {"kind": "deny", "source": "user", "text": "bash prefix \"git push\""},
                ],
                "grants": [
                    {"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"},
                    {"id": 2, "tool": "bash", "text": "cargo clippy"},
                ],
                "hosts": [
                    {"host": "example.com", "allowed": false},
                    {"host": "registry.npmjs.org", "allowed": true},
                ],
            })
        );
    }

    #[test]
    fn forget_removes_one_grant() {
        let grants = grants();
        let mut asked = Vec::new();
        let mut forget_host = |h: &str| {
            asked.push(h.to_string());
            false
        };
        let reply =
            serde_json::to_value(forget_permissions("1", &grants, &hosts(), &mut forget_host))
                .unwrap();
        assert_eq!(
            reply,
            json!({
                "type": "permissions_forgot",
                "target": "1",
                "grants": [{"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"}],
                "hosts": [],
            })
        );
        assert_eq!(grants.list().len(), 1);
        assert_eq!(grants.list()[0].id, 2);
        assert!(asked.is_empty());

        let mut table = hosts();
        let mut forget_host = |h: &str| {
            let before = table.len();
            table.retain(|(host, _)| host != h);
            table.len() != before
        };
        let reply = serde_json::to_value(forget_permissions(
            "Example.COM",
            &grants,
            &hosts(),
            &mut forget_host,
        ))
        .unwrap();
        assert_eq!(
            reply["hosts"],
            json!([{"host": "example.com", "allowed": false}])
        );
        assert_eq!(reply["grants"], json!([]));
        assert_eq!(table.len(), 1);

        let mut never = |_: &str| false;
        let reply =
            serde_json::to_value(forget_permissions("9", &grants, &hosts(), &mut never)).unwrap();
        assert_eq!(reply["grants"], json!([]));
        assert_eq!(reply["hosts"], json!([]));
        assert_eq!(grants.list().len(), 1);
    }

    #[test]
    fn forget_all_clears_grants_and_hosts() {
        let grants = grants();
        let mut table = hosts();
        let mut forget_host = |h: &str| {
            let before = table.len();
            table.retain(|(host, _)| host != h);
            table.len() != before
        };
        let reply = serde_json::to_value(forget_permissions(
            "all",
            &grants,
            &hosts(),
            &mut forget_host,
        ))
        .unwrap();
        assert_eq!(reply["grants"].as_array().map(Vec::len), Some(2), "{reply}");
        assert_eq!(
            reply["hosts"],
            json!([
                {"host": "example.com", "allowed": false},
                {"host": "registry.npmjs.org", "allowed": true},
            ])
        );
        assert!(grants.list().is_empty());
        assert!(table.is_empty());
    }

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    fn factory() -> SessionFactory {
        Box::new(move |spec| {
            let name = match spec {
                SessionSpec::New { name, .. }
                | SessionSpec::Load { name, .. }
                | SessionSpec::Fork { name, .. } => name,
            };
            let log =
                hotl_store::SessionLog::create_ephemeral("m", None, hotl_store::Masker::empty(), 0)
                    .expect("log");
            let session_id = log.session_id.clone();
            let mut deps =
                hotl_testkit::session_deps(Arc::new(ScriptedProvider::new(Vec::new())), log);
            deps.cwd = std::env::temp_dir();
            deps.rules = Arc::new(rules());
            let handle = hotl_engine::spawn_session(deps);
            handle
                .session_grants()
                .add("bash", &json!({"command": "cargo test -p hotl-tui"}));
            Ok(SessionOpen {
                history: Vec::new(),
                memory_mode: None,
                worktree: None,
                lease: None,
                color: None,
                handle,
                name,
                mode: "ask".to_string(),
                plan: false,
                default_effort: None,
                effort_schedule: None,
                goal: None,
                todos: Vec::new(),
                effort: None,
                previous_model: None,
                session_id,
                warnings: Vec::new(),
                mcp_warnings: Vec::new(),
                title: None,
                model: None,
            })
        })
    }

    #[tokio::test]
    async fn the_permissions_methods_answer_over_the_wire() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        tokio::spawn(serve(sread, swrite, factory(), info(), None, None));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        let call = |id: u64, method: &str, params: Value| {
            let mut line =
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
            line.push('\n');
            line
        };
        let new = call(
            1,
            "session/new",
            json!({"cwd": std::env::temp_dir(), "mcpServers": []}),
        );
        let report = call(2, "_hotl/session/permissions", json!({}));
        let forget = call(
            3,
            "_hotl/session/permissions/forget",
            json!({"target": "1"}),
        );
        let bare = call(4, "_hotl/session/permissions/forget", json!({}));
        let mut answers = std::collections::HashMap::new();
        for line in [new, report, forget, bare] {
            cwrite.write_all(line.as_bytes()).await.unwrap();
            cwrite.flush().await.unwrap();
            let want = serde_json::from_str::<Value>(&line).unwrap()["id"].clone();
            let got = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    if msg["id"] == want && msg.get("method").is_none() {
                        break msg;
                    }
                }
            })
            .await
            .expect("an answer");
            answers.insert(want.as_u64().unwrap(), got);
        }
        let report = &answers[&2]["result"];
        assert_eq!(report["type"], "permissions_report");
        assert_eq!(report["mode"], "ask");
        assert_eq!(report["rules"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            report["grants"],
            json!([{"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"}])
        );
        let forgot = &answers[&3]["result"];
        assert_eq!(forgot["type"], "permissions_forgot");
        assert_eq!(forgot["grants"].as_array().map(Vec::len), Some(1));
        assert_eq!(answers[&4]["error"]["code"], codes::INVALID_PARAMS);
    }
}
