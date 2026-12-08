use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use hotl_engine::{EngineEvent, Outcome};
use hotl_rpc::{Inbound, OutboxConfig, Peer, PeerConfig, PeerWords, RpcError};
use hotl_tools::net::EgressState;
use hotl_tools::rules::Rules;
use hotl_tools::sandbox::SandboxStatus;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use hotl_wire::acp::client::{
    Field, RequestPermissionRequest, SessionNotification, SessionUpdate, ToolCallUpdate,
};
use hotl_wire::acp::{
    CancelNotification, ClientCapabilities, ContentBlock, FileSystemCapability, Implementation,
    InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest,
    PromptResponse, SetSessionModeRequest, StopReason, ToolCallStatus,
};

const NO_TREE_CONTROL: &str = "hotl could not set up process-tree control for this agent; \
                               stopping it may leave its own child processes running";
/// The ACP major version this client speaks.
pub const PROTOCOL_VERSION: u16 = 1;
/// Each handshake step's leash.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// After `session/cancel`, how long the agent gets to answer the prompt
/// before its process group is killed (D8).
pub const CANCEL_GRACE: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
const PERMISSION_ASKS_AT_ONCE: usize = 16;
const TEXT_KEPT: usize = 1024 * 1024;
/// The engine's own event channel width.
const EVENTS_CAP: usize = 256;

/// The re-prompt an external agent gets when it ended without a valid block.
pub const ACP_REPROMPT: &str = "End your final message now with the one fenced ```json result \
     block your brief describes (outcome, summary, files_touched, commits, citations), with \
     what you have.";

/// Everything needed to start one external agent.
pub struct AcpSpawn {
    pub program: String,
    pub args: Vec<String>,
    /// The child's worktree, or the parent's cwd: the agent's `cwd` and the
    /// root hotl's gate classifies paths against.
    pub root: PathBuf,
    /// The agent's own home state, the only widening of its write floor.
    pub state_dirs: Vec<PathBuf>,
    /// Wall clock per prompt (D7).
    pub timeout: Duration,
    /// `session/set_mode` after `session/new`, when set.
    pub mode: Option<String>,
    /// The child's rules (forced `dontask`).
    pub rules: Arc<Rules>,
    /// The parent's hooks under this child's actor; deny-only here.
    pub hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    pub sandbox_enforced: bool,
    pub sandbox: SandboxStatus,
    /// `None` resolves the session's egress at start, as `bash` does.
    pub egress: Option<EgressState>,
    /// Where the fenced report lands; `None` (the workflow runner) skips it.
    pub report_path: Option<PathBuf>,
    /// [`CANCEL_GRACE`], shortened by tests.
    pub grace: Duration,
}

impl AcpSpawn {
    /// The write roots this agent gets beyond the floor: its root and its
    /// state dirs. A state dir under a credential path is refused.
    fn extra_write(&self) -> Result<Vec<PathBuf>, String> {
        use hotl_platform::KnownPaths as _;
        let home = hotl_platform::KNOWN_PATHS.home().unwrap_or_default();
        let creds = hotl_tools::sandbox::credential_read_paths(&home);
        let mut out = vec![self.root.clone()];
        for dir in &self.state_dirs {
            let canon = dunce::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            let refused = creds.iter().any(|c| {
                let c = dunce::canonicalize(c).unwrap_or_else(|_| c.clone());
                canon.starts_with(&c) || dir.starts_with(&c)
            });
            if refused {
                return Err(format!(
                    "`state_dirs: {}` is under a credential path hotl never opens to a \
                     sub-process",
                    dir.display()
                ));
            }
            out.push(canon);
        }
        Ok(out)
    }

    pub fn command(&self, egress: &EgressState) -> Result<tokio::process::Command, String> {
        let extra = self.extra_write()?;
        let mut cmd = hotl_tools::sandbox::build_argv_with(
            &self.program,
            &self.args,
            &self.sandbox,
            egress,
            &extra,
        );
        cmd.current_dir(&self.root);
        Ok(cmd)
    }
}

/// `program` as something that will exec: a path as given (`~/` expanded),
/// or the first executable match on `PATH`.
pub fn resolve_program(program: &str) -> Result<PathBuf, String> {
    use hotl_platform::KnownPaths as _;
    let given = match program.strip_prefix("~/") {
        Some(rest) => hotl_platform::KNOWN_PATHS
            .home()
            .unwrap_or_default()
            .join(rest),
        None => PathBuf::from(program),
    };
    if given.components().count() > 1 {
        return match given.is_file() {
            true => Ok(given),
            false => Err(format!("`{program}` does not exist")),
        };
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|p| is_executable(p))
        .ok_or_else(|| format!("`{program}` is not on PATH"))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file() || p.with_extension("exe").is_file() || p.with_extension("cmd").is_file()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

type Streams = (
    Box<dyn AsyncRead + Send + Unpin>,
    Box<dyn AsyncWrite + Send + Unpin>,
);

type Wait = oneshot::Sender<()>;

struct Link {
    peer: Peer,
    caught_up: mpsc::UnboundedSender<Wait>,
}

/// What the reader, the prompt task and the handle share.
struct Shared {
    link: OnceLock<Link>,
    asks: Arc<tokio::sync::Semaphore>,
    stderr: Mutex<hotl_rpc::StderrTail>,
    events: mpsc::Sender<EngineEvent>,
    session_id: Mutex<Option<String>>,
    /// The current prompt's `agent_message_chunk` text.
    text: Mutex<String>,
    /// Why the last report block was refused; prefixes the next re-prompt.
    report_error: Mutex<Option<String>>,
    /// Tool ids with a start and no settle yet.
    open_tools: Mutex<HashMap<String, String>>,
    /// Tool ids hotl denied: the agent's later update for one is dropped.
    denied: Mutex<HashSet<String>>,
    /// The live prompt's cancel, set by `interrupt`.
    turn: Mutex<Option<CancellationToken>>,
    child: Mutex<Option<hotl_rpc::ChildStdio>>,
    last_cost: Mutex<Option<String>>,
    reports: AtomicU64,
    tools: hotl_tools::Registry,
    rules: Arc<Rules>,
    hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    sandbox_enforced: bool,
}

fn agent_words() -> PeerWords {
    PeerWords {
        closed: "the agent closed its output".into(),
        too_long: format!(
            "the agent sent a message over {} bytes with no newline",
            hotl_rpc::CLIENT_LINE_MAX
        ),
        read_error: "read error from the agent".into(),
        stderr_label: "agent stderr:".into(),
        stopped_reading: "the agent stopped reading its stdin".into(),
        input_closed: "agent pipe closed".into(),
    }
}

impl Shared {
    fn peer(&self) -> Result<&Peer, String> {
        self.link
            .get()
            .map(|l| &l.peer)
            .ok_or_else(|| "the agent is not running".to_string())
    }

    fn with_tail(&self, reason: String) -> String {
        match lock(&self.stderr).text() {
            t if t.is_empty() => reason,
            t => format!("{reason}\nagent stderr:\n{t}"),
        }
    }

    async fn gone(&self, fallback: &str) -> String {
        match self.link.get() {
            Some(l) => l.peer.death_note(fallback).await,
            None => self.with_tail(fallback.to_string()),
        }
    }

    async fn failed(&self, method: &str, e: RpcError) -> String {
        match e {
            RpcError::Remote { message, .. } => {
                self.with_tail(format!("the agent refused `{method}`: {message}"))
            }
            RpcError::Timeout { after, .. } => self.with_tail(format!(
                "`{method}` got no answer within {}s",
                after.as_secs()
            )),
            RpcError::Encode(e) => format!("hotl could not encode a message for the agent: {e}"),
            RpcError::Dead(_) | RpcError::Cancelled => {
                self.gone("the agent closed its output").await
            }
        }
    }

    /// A request answered within `leash`, its `result` or its error as text.
    async fn request<R: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
        leash: Duration,
    ) -> Result<Field<R>, String> {
        match self.peer()?.request(method, &params, leash, None).await {
            Ok(result) => Ok(Field::from_value(result)),
            Err(e) => Err(self.failed(method, e).await),
        }
    }

    async fn caught_up(&self) {
        let Some(link) = self.link.get() else {
            return;
        };
        let (done, waited) = oneshot::channel();
        if link.caught_up.send(done).is_ok() {
            let _ = waited.await;
        }
    }

    async fn emit(&self, event: EngineEvent) {
        let _ = self.events.send(event).await;
    }

    fn kill_tree(&self) {
        if let Some(c) = lock(&self.child).as_ref() {
            c.kill_tree();
        }
    }

    fn kill(&self) {
        self.kill_tree();
        if let Some(l) = self.link.get() {
            l.peer.die("the agent was stopped".into());
        }
    }
}

/// One external agent, driven like a native child. Created unstarted;
/// [`AcpChild::start`] runs the process and the handshake.
pub struct AcpChild {
    spec: AcpSpawn,
    shared: Arc<Shared>,
    events: mpsc::Receiver<EngineEvent>,
    /// Pre-supplied streams (tests): no process is started.
    streams: Mutex<Option<Streams>>,
}

impl AcpChild {
    /// Unstarted: nothing runs until [`Self::start`].
    pub fn new(spec: AcpSpawn) -> Self {
        let (tx, rx) = mpsc::channel(EVENTS_CAP);
        let shared = Arc::new(Shared {
            link: OnceLock::new(),
            asks: Arc::new(tokio::sync::Semaphore::new(PERMISSION_ASKS_AT_ONCE)),
            stderr: Mutex::new(hotl_rpc::StderrTail::new()),
            events: tx,
            session_id: Mutex::new(None),
            text: Mutex::new(String::new()),
            report_error: Mutex::new(None),
            open_tools: Mutex::new(HashMap::new()),
            denied: Mutex::new(HashSet::new()),
            turn: Mutex::new(None),
            child: Mutex::new(None),
            last_cost: Mutex::new(None),
            reports: AtomicU64::new(0),
            tools: gate::tools(&spec.root),
            rules: spec.rules.clone(),
            hooks: spec.hooks.clone(),
            sandbox_enforced: spec.sandbox_enforced,
        });
        Self {
            spec,
            shared,
            events: rx,
            streams: Mutex::new(None),
        }
    }

    /// Over arbitrary streams (tests use duplex pipes): no process.
    pub fn from_streams(
        read: impl AsyncRead + Send + Unpin + 'static,
        write: impl AsyncWrite + Send + Unpin + 'static,
        spec: AcpSpawn,
    ) -> Self {
        let child = Self::new(spec);
        *lock(&child.streams) = Some((Box::new(read), Box::new(write)));
        child
    }

    /// Start and handshake in one call.
    pub async fn spawn(spec: AcpSpawn) -> Result<Self, String> {
        let mut child = Self::new(spec);
        child.start().await?;
        Ok(child)
    }

    pub fn events(&mut self) -> &mut mpsc::Receiver<EngineEvent> {
        &mut self.events
    }

    /// The agent's process id, while it runs.
    pub fn pid(&self) -> Option<u32> {
        lock(&self.shared.child)
            .as_ref()
            .and_then(hotl_rpc::ChildStdio::pid)
    }

    /// Run the process (unless streams were supplied), then `initialize` →
    /// `session/new` → optional `session/set_mode`.
    pub async fn start(&mut self) -> Result<(), String> {
        let supplied = lock(&self.streams).take();
        let (read, write): Streams = match supplied {
            Some(s) => s,
            None => {
                let egress = match &self.spec.egress {
                    Some(e) => e.clone(),
                    None => hotl_tools::net::egress_state().await,
                };
                let cmd = self.spec.command(&egress)?;
                let (child, pipes) =
                    hotl_rpc::ChildStdio::spawn_as(cmd, &self.spec.program, self.spec.grace)?;
                hotl_types::debug_log::spawned("acp.agent", child.pid(), || {
                    self.spec.program.clone()
                });
                *lock(&self.shared.stderr) = child.stderr();
                let no_reaper = child.reaper_error().is_some();
                *lock(&self.shared.child) = Some(child);
                if no_reaper {
                    self.shared
                        .emit(EngineEvent::TextDelta(format!("\n[{NO_TREE_CONTROL}]\n")))
                        .await;
                }
                (Box::new(pipes.stdout), Box::new(pipes.stdin))
            }
        };
        let stderr = lock(&self.shared.stderr).clone();
        let (peer, inbound) = Peer::start(
            read,
            write,
            PeerConfig {
                line_max: hotl_rpc::CLIENT_LINE_MAX,
                outbox: OutboxConfig {
                    stream_queue: 1,
                    reply_queue_bytes: usize::MAX,
                    write_timeout: Some(WRITE_TIMEOUT),
                },
                stderr: Some(stderr),
                words: agent_words(),
            },
        );
        let (caught_up, waits) = mpsc::unbounded_channel();
        if self.shared.link.set(Link { peer, caught_up }).is_err() {
            return Err("the agent is already running".into());
        }
        tokio::spawn(read_from_agent(
            Arc::downgrade(&self.shared),
            inbound,
            waits,
        ));

        let init: Field<Value> = self
            .shared
            .request(
                "initialize",
                initialize_request(env!("CARGO_PKG_VERSION")),
                HANDSHAKE_TIMEOUT,
            )
            .await?;
        let init = init.valid();
        let version = init
            .map(|i| Field::<InitializeResponse>::from_value(i.clone()))
            .and_then(|i| i.valid().map(|i| i.protocol_version));
        match version {
            Some(PROTOCOL_VERSION) => {}
            _ => {
                let said = init
                    .and_then(|i| i.get("protocolVersion"))
                    .map(|v| Field::<u64>::from_value(v.clone()));
                let n = said
                    .as_ref()
                    .and_then(Field::valid)
                    .map_or_else(|| "?".to_string(), u64::to_string);
                return Err(self.shared.with_tail(format!(
                    "the agent speaks ACP v{n}, hotl speaks v{PROTOCOL_VERSION}"
                )));
            }
        }
        let new: Field<NewSessionResponse> = self
            .shared
            .request(
                "session/new",
                NewSessionRequest {
                    cwd: self.spec.root.clone(),
                    mcp_servers: Some(Vec::new()),
                    meta: None,
                },
                HANDSHAKE_TIMEOUT,
            )
            .await?;
        let new = new.valid();
        let Some(sid) = new.map(|n| &n.session_id) else {
            return Err(self
                .shared
                .with_tail("the agent's `session/new` reply has no sessionId".into()));
        };
        *lock(&self.shared.session_id) = Some(sid.to_string());
        if let Some(mode) = &self.spec.mode {
            let offered: Vec<&str> = new
                .and_then(|n| n.modes.as_ref())
                .map(|m| m.available_modes.iter().map(|m| m.id.as_str()).collect())
                .unwrap_or_default();
            if !offered.contains(&mode.as_str()) {
                return Err(format!(
                    "the agent does not offer mode `{mode}` (it offers: {})",
                    match offered.is_empty() {
                        true => "none".to_string(),
                        false => offered.join(", "),
                    }
                ));
            }
            self.shared
                .request::<IgnoredAny>(
                    "session/set_mode",
                    SetSessionModeRequest {
                        session_id: Some(sid.clone()),
                        mode_id: Some(mode.clone()),
                    },
                    HANDSHAKE_TIMEOUT,
                )
                .await?;
        }
        Ok(())
    }

    /// Send one prompt; its turn settles as a `TurnDone` on the events.
    /// spawn.rs's native re-prompt and wrap-up texts name `report_result`,
    /// which this agent does not have, so they are rewritten here.
    pub fn prompt(&self, text: String) {
        let text = if text == hotl_tools::report_tool::REPROMPT {
            match lock(&self.shared.report_error).take() {
                Some(e) => format!("Your result block was refused: {e}\n{ACP_REPROMPT}"),
                None => ACP_REPROMPT.to_string(),
            }
        } else if text.starts_with("Turn budget exhausted.") {
            format!("Turn budget exhausted. {ACP_REPROMPT} Do not start new work.")
        } else {
            text
        };
        let cancel = CancellationToken::new();
        *lock(&self.shared.turn) = Some(cancel.clone());
        tokio::spawn(run_prompt(
            self.shared.clone(),
            text,
            cancel,
            self.spec.timeout,
            self.spec.grace,
            self.spec.report_path.clone(),
        ));
    }

    /// An external child has nothing to continue (D7 refuses `fork`); the
    /// turn ends at once rather than leaving a drain waiting.
    pub fn continue_turn(&self) {
        let shared = self.shared.clone();
        tokio::spawn(async move {
            shared
                .emit(EngineEvent::TurnDone {
                    outcome: Outcome::Error {
                        message: "an external agent has no turn to continue".into(),
                    },
                    usage: Default::default(),
                    mispredictions: 0,
                })
                .await;
        });
    }

    /// `session/cancel` for the live prompt, then the grace, then the kill.
    pub fn interrupt(&self) {
        if let Some(t) = lock(&self.shared.turn).as_ref() {
            t.cancel();
        }
    }

    /// Stop the agent: cancel any prompt, give it `grace` to exit, then
    /// kill its process group.
    pub async fn finish(self, grace: Duration) {
        self.interrupt();
        let sid = lock(&self.shared.session_id).clone();
        if let Some(link) = self.shared.link.get() {
            if let Some(sid) = sid {
                let _ = link.peer.notify("session/cancel", &cancel_notice(sid));
                link.peer.flushed().await;
            }
            link.peer.die("the agent was stopped".into());
        }
        let child = lock(&self.shared.child).take();
        if let Some(c) = child {
            c.stop(grace).await;
        }
        self.shared.kill();
    }
}

impl Drop for AcpChild {
    fn drop(&mut self) {
        if let Some(t) = lock(&self.shared.turn).as_ref() {
            t.cancel();
        }
        self.shared.kill_tree();
    }
}

/// One `session/prompt`, to its `TurnDone`.
async fn run_prompt(
    shared: Arc<Shared>,
    text: String,
    cancel: CancellationToken,
    timeout: Duration,
    grace: Duration,
    report_path: Option<PathBuf>,
) {
    lock(&shared.text).clear();
    let outcome = prompt_outcome(
        &shared,
        text,
        &cancel,
        timeout,
        grace,
        report_path.as_deref(),
    )
    .await;
    // A tool the agent never settled settles failed, so the band row closes.
    let open: Vec<(String, String)> = lock(&shared.open_tools).drain().collect();
    for (id, name) in open {
        shared
            .emit(EngineEvent::ToolDone {
                id,
                name,
                ok: false,
                lines: 0,
                bytes: 0,
                output: String::new(),
                before: None,
            })
            .await;
    }
    shared
        .emit(EngineEvent::TurnDone {
            outcome,
            // D6: an external agent's spend is not hotl's to count.
            usage: Default::default(),
            mispredictions: 0,
        })
        .await;
}

async fn prompt_outcome(
    shared: &Arc<Shared>,
    text: String,
    cancel: &CancellationToken,
    timeout: Duration,
    grace: Duration,
    report_path: Option<&Path>,
) -> Outcome {
    let Some(sid) = lock(&shared.session_id).clone() else {
        return Outcome::Error {
            message: shared.with_tail("the agent never completed its handshake".into()),
        };
    };
    let peer = match shared.peer() {
        Ok(peer) => peer,
        Err(message) => return Outcome::Error { message },
    };
    let prompt = PromptRequest {
        session_id: Some(sid.clone()),
        prompt: vec![ContentBlock::text(text)],
        meta: None,
    };
    let mut rx = match peer.issue("session/prompt", &prompt) {
        Ok(issued) => issued.reply,
        Err(e) => {
            return Outcome::Error {
                message: shared.failed("session/prompt", e).await,
            }
        }
    };
    enum Stop {
        Cancelled,
        TimedOut,
    }
    let stop = tokio::select! {
        biased;
        _ = cancel.cancelled() => Stop::Cancelled,
        _ = tokio::time::sleep(timeout) => Stop::TimedOut,
        r = &mut rx => {
            shared.caught_up().await;
            let reply = match r {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(e)) => Err(shared.failed("session/prompt", e).await),
                Err(_) => Err(shared.gone("the agent closed its output").await),
            };
            return settle(shared, reply, report_path).await;
        }
    };
    // D8: ask, wait the grace for the prompt's answer, then kill.
    if let Ok(peer) = shared.peer() {
        let _ = peer.notify("session/cancel", &cancel_notice(sid));
    }
    // An answer keeps the agent for the next prompt; silence or an exit
    // (its group may still hold children) gets the kill.
    let answered = matches!(
        tokio::time::timeout(grace, &mut rx).await,
        Ok(Ok(Ok(_) | Err(RpcError::Remote { .. })))
    );
    if !answered {
        shared.kill();
    }
    match stop {
        Stop::Cancelled => Outcome::Cancelled,
        Stop::TimedOut => Outcome::Error {
            message: format!("timed out after {}s", timeout.as_secs()),
        },
    }
}

fn initialize_request(version: &str) -> InitializeRequest {
    InitializeRequest {
        protocol_version: Some(Value::from(PROTOCOL_VERSION)),
        client_capabilities: ClientCapabilities {
            fs: Some(FileSystemCapability {
                read_text_file: false,
                write_text_file: false,
            }),
            terminal: false,
            ..Default::default()
        },
        client_info: Some(Implementation {
            name: "hotl".into(),
            title: None,
            version: version.into(),
            meta: None,
        }),
        meta: None,
    }
}

fn cancel_notice(session_id: String) -> CancelNotification {
    CancelNotification {
        session_id: Some(session_id),
        meta: None,
    }
}

fn stop_reason(result: &Value) -> Result<StopReason, Option<String>> {
    match Field::<PromptResponse>::from_value(result.clone()) {
        Field::Valid(r) => Ok(r.stop_reason),
        _ => Err(result
            .get("stopReason")
            .map(|v| Field::<String>::from_value(v.clone()))
            .and_then(|f| f.valid().cloned())),
    }
}

/// A `session/prompt` reply as the turn's outcome.
async fn settle(
    shared: &Arc<Shared>,
    reply: Result<Value, String>,
    report_path: Option<&Path>,
) -> Outcome {
    let result = match reply {
        Ok(r) => r,
        Err(message) => return Outcome::Error { message },
    };
    let text = {
        let mut kept = lock(&shared.text);
        keep_tail(&mut kept, TEXT_KEPT);
        kept.clone()
    };
    match stop_reason(&result) {
        Ok(StopReason::EndTurn) => {
            if let Some(path) = report_path {
                record_report(shared, &text, path).await;
            }
            Outcome::Done { text }
        }
        Ok(StopReason::Cancelled) => Outcome::Cancelled,
        Ok(StopReason::Refusal) => Outcome::Refused,
        Ok(StopReason::MaxTokens | StopReason::MaxTurnRequests) => Outcome::TurnLimit,
        Err(Some(other)) => Outcome::Error {
            message: format!("the agent ended its turn with stopReason {other}"),
        },
        Err(None) => Outcome::Error {
            message: "the agent ended its turn with no stopReason".to_string(),
        },
    }
}

/// D4: the last fenced block becomes `RESPONSE.json`, announced as the same
/// `report_result` pair a native child's tool call makes.
async fn record_report(shared: &Arc<Shared>, text: &str, path: &Path) {
    let n = shared.reports.fetch_add(1, Ordering::Relaxed);
    let id = format!("acp-report-{n}");
    let (ok, summary) = match hotl_tools::report_tool::extract_fenced_report(text) {
        None => {
            *lock(&shared.report_error) =
                Some("your final message had no fenced ```json block.".into());
            return;
        }
        Some(Err(e)) => {
            // The validator speaks to a tool caller; this agent has a block.
            *lock(&shared.report_error) =
                Some(e.replace("call report_result again", "send the block again"));
            (false, "report_result (invalid)".to_string())
        }
        Some(Ok(v)) => match write_response(path, &v) {
            Ok(()) => {
                *lock(&shared.report_error) = None;
                let outcome = v.get("outcome").and_then(Value::as_str).unwrap_or("?");
                (true, format!("report_result ({outcome})"))
            }
            Err(e) => {
                *lock(&shared.report_error) = Some(format!("hotl could not record it: {e}"));
                (false, "report_result (unrecorded)".to_string())
            }
        },
    };
    shared
        .emit(EngineEvent::ToolStart {
            id: id.clone(),
            name: "report_result".into(),
            summary,
            input: Value::Null,
        })
        .await;
    shared
        .emit(EngineEvent::ToolDone {
            id,
            name: "report_result".into(),
            ok,
            lines: 0,
            bytes: 0,
            output: String::new(),
            before: None,
        })
        .await;
}

fn write_response(path: &Path, v: &Value) -> std::io::Result<()> {
    use hotl_platform::PrivateFs as _;
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        hotl_platform::PRIVATE_FS.create_dir_all(parent)?;
    }
    let mut f = hotl_platform::PRIVATE_FS.create_file_truncate(path)?;
    f.write_all(
        serde_json::to_string_pretty(v)
            .unwrap_or_default()
            .as_bytes(),
    )
}

async fn read_from_agent(
    shared: Weak<Shared>,
    mut inbound: mpsc::Receiver<Inbound>,
    mut waits: mpsc::UnboundedReceiver<Wait>,
) {
    let mut open = true;
    loop {
        tokio::select! {
            biased;
            msg = inbound.recv(), if open => match msg {
                Some(msg) => {
                    let Some(shared) = shared.upgrade() else {
                        return;
                    };
                    dispatch(&shared, msg).await;
                }
                None => open = false,
            },
            wait = waits.recv() => match wait {
                Some(done) => {
                    let _ = done.send(());
                }
                None => return,
            },
        }
    }
}

async fn dispatch(shared: &Arc<Shared>, msg: Inbound) {
    let (id, method, params) = match msg {
        Inbound::Request { id, method, params } => (Some(id), method, params),
        Inbound::Notification { method, params } => (None, method, params),
    };
    match (method.as_str(), id) {
        ("session/update", _) => {
            if let Field::Valid(n) = Field::<SessionNotification>::from_value(params) {
                if let Field::Valid(update) = &n.update {
                    on_update(shared, update).await;
                }
            }
        }
        ("session/request_permission", Some(id)) => {
            let shared = shared.clone();
            let req = match Field::<RequestPermissionRequest>::from_value(params) {
                Field::Valid(r) => r,
                _ => RequestPermissionRequest::default(),
            };
            tokio::spawn(async move {
                let Ok(_turn) = shared.asks.clone().acquire_owned().await else {
                    return;
                };
                let d = gate::decide(
                    &shared.rules,
                    shared.hooks.as_deref(),
                    &req,
                    &shared.tools,
                    shared.sandbox_enforced,
                )
                .await;
                if !d.allowed {
                    let tool_id = req
                        .tool_call
                        .valid()
                        .and_then(|tc| tc.tool_call_id.valid())
                        .map_or("acp-denied", String::as_str)
                        .to_string();
                    lock(&shared.open_tools).remove(&tool_id);
                    lock(&shared.denied).insert(tool_id.clone());
                    shared
                        .emit(EngineEvent::ToolDenied {
                            id: tool_id,
                            name: d.tool.clone(),
                        })
                        .await;
                    if let Some(reason) = &d.reason {
                        shared
                            .emit(EngineEvent::TextDelta(format!("\n[{reason}]\n")))
                            .await;
                    }
                }
                if let Ok(peer) = shared.peer() {
                    let _ = peer.respond(&id, &d.reply());
                }
            });
        }
        (m, Some(id)) => {
            if let Ok(peer) = shared.peer() {
                let _ = peer.respond_err(&id, -32601, &format!("hotl does not serve `{m}`"));
            }
        }
        _ => {}
    }
}

async fn on_update(shared: &Arc<Shared>, u: &SessionUpdate) {
    match u {
        SessionUpdate::AgentMessageChunk(c) => {
            if let Some(t) = c.text() {
                {
                    let mut kept = lock(&shared.text);
                    kept.push_str(t);
                    if kept.len() > 2 * TEXT_KEPT {
                        keep_tail(&mut kept, TEXT_KEPT);
                    }
                }
                shared.emit(EngineEvent::TextDelta(t.to_string())).await;
            }
        }
        SessionUpdate::AgentThoughtChunk(c) => {
            if let Some(t) = c.text() {
                shared.emit(EngineEvent::ThinkingDelta(t.to_string())).await;
            }
        }
        SessionUpdate::ToolCall(tc) => {
            let Some(id) = tc.tool_call_id.valid().cloned() else {
                return;
            };
            let name = tool_name(tc);
            lock(&shared.open_tools).insert(id.clone(), name.clone());
            shared.emit(tool_start(tc, id.clone(), name.clone())).await;
            if let Some(ok) = settled(&tc.status) {
                lock(&shared.open_tools).remove(&id);
                shared.emit(tool_done(id, name, ok)).await;
            }
        }
        SessionUpdate::ToolCallUpdate(tc) => {
            let Some(id) = tc.tool_call_id.valid().cloned() else {
                return;
            };
            let Some(ok) = settled(&tc.status) else {
                return;
            };
            if lock(&shared.denied).contains(&id) {
                return;
            }
            let opened = lock(&shared.open_tools).remove(&id);
            let name = opened.clone().unwrap_or_else(|| tool_name(tc));
            if opened.is_none() {
                shared.emit(tool_start(tc, id.clone(), name.clone())).await;
            }
            shared.emit(tool_done(id, name, ok)).await;
        }
        SessionUpdate::UsageUpdate(usage) => {
            let cost = match &usage.cost {
                Field::Absent => return,
                Field::Valid(c) => c.clone(),
                Field::Invalid => Default::default(),
            };
            let amount = cost.amount.map(|a| a.to_string()).unwrap_or_default();
            let currency = cost.currency.valid().map_or("", String::as_str);
            let line = format!("spend reported by the agent: {amount} {currency}");
            let fresh = {
                let mut last = lock(&shared.last_cost);
                let fresh = last.as_deref() != Some(line.as_str());
                *last = Some(line.clone());
                fresh
            };
            if fresh {
                shared
                    .emit(EngineEvent::TextDelta(format!("\n[{}]\n", line.trim())))
                    .await;
            }
        }
        SessionUpdate::Other => {}
    }
}

fn keep_tail(text: &mut String, max: usize) {
    let cut = text.len() - hotl_types::text::tail_bytes(text, max).len();
    text.drain(..cut);
}

fn tool_name(tc: &ToolCallUpdate) -> String {
    match &tc.name {
        Field::Absent => tc.kind.valid(),
        name => name.valid(),
    }
    .map_or("tool", String::as_str)
    .to_string()
}

fn tool_start(tc: &ToolCallUpdate, id: String, name: String) -> EngineEvent {
    let summary = tc.title.valid().cloned().unwrap_or_else(|| name.clone());
    EngineEvent::ToolStart {
        id,
        name,
        summary: hotl_types::sanitize::safe_summary(&summary),
        input: tc.raw_input.clone().unwrap_or(Value::Null),
    }
}

fn settled(status: &Field<ToolCallStatus>) -> Option<bool> {
    match status.valid()? {
        ToolCallStatus::Completed => Some(true),
        ToolCallStatus::Failed => Some(false),
        ToolCallStatus::Pending | ToolCallStatus::InProgress => None,
    }
}

fn tool_done(id: String, name: String, ok: bool) -> EngineEvent {
    EngineEvent::ToolDone {
        id,
        name,
        ok,
        lines: 0,
        bytes: 0,
        output: String::new(),
        before: None,
    }
}

/// D3: an agent's permission request, decided by hotl's own rules.
pub mod gate {
    use std::path::Path;

    use hotl_engine::hooks::{Hooks, PreToolDecision};
    use hotl_tools::rules::{CallFacts, PermissionMode, Rules, Verdict};
    use hotl_tools::{Permission, Tool as _};
    use serde_json::{json, Value};

    use hotl_wire::acp::client::{RequestPermissionRequest, ToolCallContent, ToolCallUpdate};
    use hotl_wire::acp::{
        PermissionOptionKind, RequestPermissionOutcome, RequestPermissionResponse,
        SelectedPermissionOutcome,
    };

    /// The hotl tool and input an ACP tool call is judged as.
    #[derive(Debug, Clone, PartialEq)]
    pub struct GateInput {
        pub tool: &'static str,
        pub input: Value,
    }

    /// What hotl answers.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Decision {
        /// `None` is the `cancelled` outcome: hotl wanted to reject and no
        /// `reject_once` option was offered.
        pub option_id: Option<String>,
        pub allowed: bool,
        /// The hotl tool it was judged as (`unknown` when untranslatable).
        pub tool: String,
        pub reason: Option<String>,
    }

    impl Decision {
        pub fn reply(&self) -> RequestPermissionResponse {
            let outcome = match &self.option_id {
                Some(id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
                    option_id: id.clone(),
                    meta: None,
                }),
                None => RequestPermissionOutcome::Cancelled,
            };
            RequestPermissionResponse {
                outcome,
                meta: None,
            }
        }
    }

    fn raw_str<'a>(tc: &'a ToolCallUpdate, key: &str) -> Option<&'a str> {
        tc.raw_input.as_ref()?.get(key)?.as_str()
    }

    fn path_of(tc: &ToolCallUpdate) -> Option<String> {
        tc.locations
            .0
            .first()
            .and_then(|l| l.valid().map(|l| &l.path))
            .or_else(|| {
                let diff = tc.content.valid().find_map(|c| match c {
                    ToolCallContent::Diff(d) => Some(d),
                    ToolCallContent::Other => None,
                })?;
                diff.path.valid()
            })
            .map(String::as_str)
            .or_else(|| raw_str(tc, "path"))
            .or_else(|| raw_str(tc, "file_path"))
            .map(str::to_string)
    }

    fn command_of(tc: &ToolCallUpdate) -> Option<String> {
        let raw = tc.raw_input.as_ref();
        let from = |v: Option<&Value>| match v? {
            Value::String(s) => Some(s.clone()),
            Value::Array(a) => {
                let parts: Option<Vec<&str>> = a.iter().map(Value::as_str).collect();
                parts.map(|p| p.join(" "))
            }
            _ => None,
        };
        from(raw.and_then(|r| r.get("command")))
            .or_else(|| from(raw.and_then(|r| r.get("cmd"))))
            .or_else(|| tc.title.valid().cloned())
            .filter(|c| !c.trim().is_empty())
    }

    /// An ACP `toolCall` as a hotl call, or `None` when it cannot be judged
    /// (an unknown kind, or one whose input is not where D3 looks).
    pub fn translate(tc: &ToolCallUpdate) -> Option<GateInput> {
        let kind = tc.kind.valid()?;
        let (tool, input) = match kind.as_str() {
            "execute" => ("bash", json!({"command": command_of(tc)?})),
            "edit" => ("edit", json!({"path": path_of(tc)?})),
            "delete" | "move" => ("write", json!({"path": path_of(tc)?})),
            "read" => ("read", json!({"path": path_of(tc)?})),
            "search" => ("grep", json!({"path": path_of(tc)?})),
            "fetch" => {
                let url = raw_str(tc, "url")
                    .or_else(|| tc.title.valid().map(String::as_str))
                    .filter(|u| u.starts_with("http://") || u.starts_with("https://"))?;
                ("web_fetch", json!({"urls": [url]}))
            }
            _ => return None,
        };
        Some(GateInput { tool, input })
    }

    pub fn tools(root: &Path) -> hotl_tools::Registry {
        hotl_tools::Registry::builtin_with_root(
            Default::default(),
            Default::default(),
            hotl_tools::MinifyConfig::default(),
            std::sync::Arc::from(root),
            Default::default(),
        )
    }

    /// The permission hotl's own tool would ask for this call, rooted at the
    /// child's root — so "outside the root" means what it means natively.
    fn permission(
        tools: &hotl_tools::Registry,
        g: &GateInput,
    ) -> Result<(Permission, bool, bool), String> {
        let tool = |name: &str| {
            tools
                .get(name)
                .ok_or_else(|| format!("hotl has no tool named `{name}`"))
        };
        Ok(match g.tool {
            "web_fetch" => {
                let t = hotl_tools::web::WebFetchTool::new(Default::default());
                (t.permission(&g.input), t.read_only(), t.edits_files())
            }
            // A search is placed like a read of its path: native `grep` asks
            // nothing, but an agent's search outside the root is a read there.
            "grep" => {
                let t = tool("read")?;
                (t.permission(&g.input), true, false)
            }
            name => {
                let t = tool(name)?;
                (t.permission(&g.input), t.read_only(), t.edits_files())
            }
        })
    }

    /// Whether hotl's rules (and the deny-only hooks) let this call through.
    pub async fn allowed(
        rules: &Rules,
        hooks: Option<&dyn Hooks>,
        g: &GateInput,
        tools: &hotl_tools::Registry,
        sandbox_enforced: bool,
    ) -> Result<bool, String> {
        if rules.denied(g.tool, &g.input).is_some() {
            return Ok(false);
        }
        let (perm, read_only, edits_files) = permission(tools, g)?;
        let by_rules = match perm {
            Permission::None => true,
            Permission::Ask { .. } => matches!(
                rules.evaluate(
                    PermissionMode::DontAsk,
                    false,
                    g.tool,
                    &g.input,
                    CallFacts {
                        sandbox_enforced,
                        container_sandbox: false,
                        protected: None,
                        read_only,
                        edits_files
                    }
                ),
                Verdict::Auto { .. }
            ),
            Permission::AskProtected { class, .. } => matches!(
                rules.evaluate(
                    PermissionMode::DontAsk,
                    false,
                    g.tool,
                    &g.input,
                    CallFacts {
                        sandbox_enforced,
                        container_sandbox: false,
                        protected: Some(class),
                        read_only,
                        edits_files
                    }
                ),
                Verdict::Auto { .. }
            ),
        };
        if !by_rules {
            return Ok(false);
        }
        // After the rules, deny-only: a rewrite cannot be applied to a call
        // the agent makes itself, so it rejects too.
        Ok(match hooks {
            Some(h) => matches!(
                h.pre_tool("", g.tool, &g.input).await,
                PreToolDecision::Continue
            ),
            None => true,
        })
    }

    /// Decide one `session/request_permission`. Never `allow_always` or
    /// `reject_always`: hotl persists no grant (the rules.rs rule).
    pub async fn decide(
        rules: &Rules,
        hooks: Option<&dyn Hooks>,
        req: &RequestPermissionRequest,
        tools: &hotl_tools::Registry,
        sandbox_enforced: bool,
    ) -> Decision {
        let g = req.tool_call.valid().and_then(translate);
        let tool = g.as_ref().map_or("unknown", |g| g.tool).to_string();
        let (allow, reason) = match &g {
            Some(g) => match allowed(rules, hooks, g, tools, sandbox_enforced).await {
                Ok(allow) => (allow, None),
                Err(reason) => (false, Some(reason)),
            },
            None => (false, None),
        };
        if allow {
            if let Some(id) = req.option(PermissionOptionKind::AllowOnce) {
                return Decision {
                    option_id: Some(id.to_string()),
                    allowed: true,
                    tool,
                    reason,
                };
            }
        }
        Decision {
            option_id: req
                .option(PermissionOptionKind::RejectOnce)
                .map(str::to_string),
            allowed: false,
            tool,
            reason,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    pub(crate) type Handler = Box<dyn FnMut(&Value) -> Vec<Value> + Send>;

    /// A scripted ACP agent on the far end of a duplex pipe: every message
    /// it receives is recorded, and `handler` answers it. `None` from the
    /// handler's caller-side `close` ends the pipe.
    pub(crate) struct Fake {
        seen: Arc<Mutex<Vec<Value>>>,
        raw: Arc<Mutex<Vec<String>>>,
        close: Option<oneshot::Sender<()>>,
    }

    impl Fake {
        pub(crate) fn seen(&self) -> Vec<Value> {
            lock(&self.seen).clone()
        }
        pub(crate) fn raw(&self) -> Vec<String> {
            lock(&self.raw).clone()
        }
        pub(crate) fn methods(&self) -> Vec<String> {
            self.seen()
                .iter()
                .filter_map(|m| m.get("method").and_then(Value::as_str).map(str::to_string))
                .collect()
        }
        fn hang_up(&mut self) {
            if let Some(c) = self.close.take() {
                let _ = c.send(());
            }
        }
    }

    /// Put a line in the agent's stderr tail, as a dying agent would.
    pub(crate) fn note_stderr(child: &AcpChild, line: &str) {
        lock(&child.shared.stderr).push(line);
    }

    pub(crate) fn reply(msg: &Value, result: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": msg["id"], "result": result})
    }

    pub(crate) fn update(u: Value) -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": u}})
    }

    pub(crate) fn chunk(text: &str) -> Value {
        update(
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
        )
    }

    /// `initialize` and `session/new` answered the conformant way.
    pub(crate) fn handshake(msg: &Value) -> Option<Vec<Value>> {
        match msg.get("method").and_then(Value::as_str)? {
            "initialize" => Some(vec![reply(
                msg,
                json!({"protocolVersion": 1, "agentCapabilities": {}, "authMethods": []}),
            )]),
            "session/new" => Some(vec![reply(msg, json!({"sessionId": "s1"}))]),
            _ => None,
        }
    }

    pub(crate) fn fake(mut handler: Handler) -> (Fake, tokio::io::DuplexStream) {
        let (client, agent) = tokio::io::duplex(1 << 20);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let (close, mut closed) = oneshot::channel::<()>();
        let rec = seen.clone();
        let rec_raw = raw.clone();
        tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(agent);
            let mut lines = BufReader::new(r).lines();
            loop {
                tokio::select! {
                    _ = &mut closed => return,
                    line = lines.next_line() => {
                        let Ok(Some(line)) = line else { return };
                        let msg: Value = serde_json::from_str(&line).unwrap();
                        lock(&rec_raw).push(line.clone());
                        lock(&rec).push(msg.clone());
                        for out in handler(&msg) {
                            let mut l = match &out {
                                Value::String(s) if s.starts_with("RAW:") => s[4..].to_string(),
                                _ => out.to_string(),
                            };
                            l.push('\n');
                            if w.write_all(l.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        (
            Fake {
                seen,
                raw,
                close: Some(close),
            },
            client,
        )
    }

    pub(crate) fn spec(root: &Path, report: Option<PathBuf>) -> AcpSpawn {
        AcpSpawn {
            program: "fake-agent".into(),
            args: Vec::new(),
            root: root.to_path_buf(),
            state_dirs: Vec::new(),
            timeout: Duration::from_secs(30),
            mode: None,
            rules: Arc::new(Rules::default()),
            hooks: None,
            sandbox_enforced: false,
            sandbox: SandboxStatus::Disabled,
            egress: Some(EgressState::Open),
            report_path: report,
            grace: Duration::from_millis(200),
        }
    }

    async fn connect(handler: Handler, spec: AcpSpawn) -> (AcpChild, Fake, Result<(), String>) {
        let (fake, client) = fake(handler);
        let (r, w) = tokio::io::split(client);
        let mut child = AcpChild::from_streams(r, w, spec);
        let started = child.start().await;
        (child, fake, started)
    }

    /// Every event up to and including the turn's `TurnDone`.
    async fn turn(child: &mut AcpChild) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(10), child.events().recv())
                .await
                .expect("turn timed out")
                .expect("events closed");
            let done = matches!(ev, EngineEvent::TurnDone { .. });
            out.push(ev);
            if done {
                return out;
            }
        }
    }

    fn outcome(events: &[EngineEvent]) -> Outcome {
        match events.last() {
            Some(EngineEvent::TurnDone { outcome, usage, .. }) => {
                assert_eq!(*usage, Default::default(), "D6: never a usage");
                outcome.clone()
            }
            other => panic!("no TurnDone: {other:?}"),
        }
    }

    pub(crate) fn method(msg: &Value) -> &str {
        msg.get("method").and_then(Value::as_str).unwrap_or("")
    }

    /// A prompt answered with `chunks` then `stopReason`.
    fn answering(chunks: Vec<Value>, stop: &'static str) -> Handler {
        Box::new(move |m| {
            handshake(m).unwrap_or_else(|| match method(m) {
                "session/prompt" => {
                    let mut out = chunks.clone();
                    out.push(reply(m, json!({"stopReason": stop})));
                    out
                }
                _ => Vec::new(),
            })
        })
    }

    #[hotl_test_macros::test]
    async fn initialize_sends_v1_and_no_fs_or_terminal_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let (_c, fake, started) =
            connect(answering(vec![], "end_turn"), spec(dir.path(), None)).await;
        started.unwrap();
        let init = &fake.seen()[0];
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(
            init["params"]["clientCapabilities"],
            json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false})
        );
        assert_eq!(init["params"]["clientInfo"]["name"], "hotl");
    }

    #[hotl_test_macros::test]
    async fn a_v2_only_agent_is_refused_before_session_new() {
        let dir = tempfile::tempdir().unwrap();
        let handler: Handler = Box::new(|m| match method(m) {
            "initialize" => vec![reply(m, json!({"protocolVersion": 2}))],
            _ => handshake(m).unwrap_or_default(),
        });
        let (_c, fake, started) = connect(handler, spec(dir.path(), None)).await;
        let err = started.unwrap_err();
        assert!(err.contains("ACP v2, hotl speaks v1"), "{err}");
        assert_eq!(fake.methods(), vec!["initialize"]);
    }

    #[hotl_test_macros::test]
    async fn session_new_carries_the_child_root_as_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let (_c, fake, started) =
            connect(answering(vec![], "end_turn"), spec(dir.path(), None)).await;
        started.unwrap();
        let new = fake
            .seen()
            .into_iter()
            .find(|m| method(m) == "session/new")
            .unwrap();
        assert_eq!(new["params"]["cwd"], json!(dir.path()));
        assert_eq!(new["params"]["mcpServers"], json!([]));
    }

    #[hotl_test_macros::test]
    async fn a_mode_the_agent_does_not_offer_fails_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let handler: Handler = Box::new(|m| match method(m) {
            "session/new" => vec![reply(
                m,
                json!({"sessionId": "s1", "modes": {"currentModeId": "auto", "availableModes": [{"id": "auto"}, {"id": "ask"}]}}),
            )],
            "session/set_mode" => vec![reply(m, json!({}))],
            _ => handshake(m).unwrap_or_default(),
        });
        let mut s = spec(dir.path(), None);
        s.mode = Some("ask".into());
        let (_c, fake, started) = connect(handler, s).await;
        started.unwrap();
        let set = fake
            .seen()
            .into_iter()
            .find(|m| method(m) == "session/set_mode")
            .unwrap();
        assert_eq!(set["params"], json!({"sessionId": "s1", "modeId": "ask"}));

        let handler: Handler = Box::new(|m| handshake(m).unwrap_or_default());
        let mut s = spec(dir.path(), None);
        s.mode = Some("ask".into());
        let (_c, _f, started) = connect(handler, s).await;
        assert!(started.unwrap_err().contains("does not offer mode `ask`"));
    }

    #[hotl_test_macros::test]
    async fn message_and_thought_chunks_become_text_deltas_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = vec![
            update(
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hmm"}}),
            ),
            chunk("one "),
            update(json!({"sessionUpdate": "plan", "entries": []})),
            chunk("two"),
        ];
        let (mut c, _f, started) =
            connect(answering(chunks, "end_turn"), spec(dir.path(), None)).await;
        started.unwrap();
        c.prompt("go".into());
        let events = turn(&mut c).await;
        let texts: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::TextDelta(t) => Some(format!("t:{t}")),
                EngineEvent::ThinkingDelta(t) => Some(format!("th:{t}")),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["th:hmm", "t:one ", "t:two"]);
        assert_eq!(
            outcome(&events),
            Outcome::Done {
                text: "one two".into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn tool_call_and_update_become_start_and_done_with_the_title_as_summary() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = vec![
            update(
                json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Reading lib.rs", "kind": "read", "status": "pending"}),
            ),
            update(
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress"}),
            ),
            update(
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}),
            ),
            // Never announced: a start and a settle in one.
            update(
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "t2", "kind": "execute", "title": "ls", "status": "failed"}),
            ),
        ];
        let (mut c, _f, started) =
            connect(answering(chunks, "end_turn"), spec(dir.path(), None)).await;
        started.unwrap();
        c.prompt("go".into());
        let events = turn(&mut c).await;
        let tools: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::ToolStart {
                    id, name, summary, ..
                } => Some(format!("start {id} {name} {summary}")),
                EngineEvent::ToolDone { id, name, ok, .. } => {
                    Some(format!("done {id} {name} {ok}"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            vec![
                "start t1 read Reading lib.rs",
                "done t1 read true",
                "start t2 execute ls",
                "done t2 execute false",
            ]
        );
    }

    pub(crate) const VALID: &str = "done.\n```json\n{\"outcome\": \"completed\", \"summary\": \"listed them\", \"citations\": [\"a.rs:1\"]}\n```\n";

    #[hotl_test_macros::test]
    async fn an_end_turn_with_a_valid_fenced_block_writes_response_json_and_reports() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("scratch").join("RESPONSE.json");
        let (mut c, _f, started) = connect(
            answering(vec![chunk(VALID)], "end_turn"),
            spec(dir.path(), Some(report.clone())),
        )
        .await;
        started.unwrap();
        c.prompt("go".into());
        let events = turn(&mut c).await;
        let v = hotl_tools::report_tool::read_response(&report).expect("RESPONSE.json");
        assert_eq!(v["outcome"], "completed");
        assert_eq!(v["files_touched"], json!([]));
        let pair: Vec<(bool, String)> = events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::ToolStart { name, .. } if name == "report_result" => {
                    Some((true, name.clone()))
                }
                EngineEvent::ToolDone { name, ok, .. } if name == "report_result" => {
                    assert!(ok);
                    Some((false, name.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(pair.len(), 2, "a start and an ok done: {pair:?}");
        assert!(matches!(outcome(&events), Outcome::Done { .. }));
    }

    #[hotl_test_macros::test]
    async fn a_very_long_answer_keeps_its_last_megabyte_and_its_report_block() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("RESPONSE.json");
        let mut chunks: Vec<Value> = ["a", "b", "c"]
            .iter()
            .map(|c| chunk(&c.repeat(600 * 1024)))
            .collect();
        chunks.push(chunk(VALID));
        let (mut c, _f, started) = connect(
            answering(chunks, "end_turn"),
            spec(dir.path(), Some(report.clone())),
        )
        .await;
        started.unwrap();
        c.prompt("go".into());
        let events = turn(&mut c).await;
        let Outcome::Done { text } = outcome(&events) else {
            panic!("{:?}", outcome(&events));
        };
        assert_eq!(text.len(), 1024 * 1024);
        assert!(text.ends_with(VALID));
        assert!(!text.contains("aaaa"), "the oldest text is dropped");
        let v = hotl_tools::report_tool::read_response(&report).expect("RESPONSE.json");
        assert_eq!(v["outcome"], "completed");
    }

    #[hotl_test_macros::test]
    async fn an_invalid_block_is_reprompted_with_the_validation_error_then_unverifiable() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("RESPONSE.json");
        let bad = "```json\n{\"outcome\": \"vibes\", \"summary\": \"s\"}\n```";
        let (mut c, fake, started) = connect(
            answering(vec![chunk(bad)], "end_turn"),
            spec(dir.path(), Some(report.clone())),
        )
        .await;
        started.unwrap();
        c.prompt("go".into());
        let events = turn(&mut c).await;
        assert!(events.iter().any(|e| matches!(e, EngineEvent::ToolDone { name, ok: false, .. } if name == "report_result")));
        assert!(!report.exists(), "an invalid block records nothing");
        // spawn.rs re-prompts with the native text; the agent gets its own,
        // led by why the block was refused.
        c.prompt(hotl_tools::report_tool::REPROMPT.into());
        turn(&mut c).await;
        let prompts: Vec<String> = fake
            .seen()
            .iter()
            .filter(|m| method(m) == "session/prompt")
            .map(|m| {
                m["params"]["prompt"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(prompts.len(), 2);
        assert!(
            prompts[1].contains("`outcome` was `vibes`"),
            "{}",
            prompts[1]
        );
        assert!(prompts[1].contains("```json") && !prompts[1].contains("report_result"));
    }

    #[hotl_test_macros::test]
    async fn cancelled_refusal_and_max_turn_requests_map_to_the_engine_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        for (stop, want) in [
            ("cancelled", Outcome::Cancelled),
            ("refusal", Outcome::Refused),
            ("max_turn_requests", Outcome::TurnLimit),
            ("max_tokens", Outcome::TurnLimit),
        ] {
            let (mut c, _f, started) =
                connect(answering(vec![], stop), spec(dir.path(), None)).await;
            started.unwrap();
            c.prompt("go".into());
            assert_eq!(outcome(&turn(&mut c).await), want, "{stop}");
        }
    }

    #[hotl_test_macros::test]
    async fn eof_mid_prompt_is_an_error_carrying_the_stderr_tail() {
        let dir = tempfile::tempdir().unwrap();
        let handler: Handler = Box::new(|m| handshake(m).unwrap_or_default());
        let (mut c, mut fake, started) = connect(handler, spec(dir.path(), None)).await;
        started.unwrap();
        lock(&c.shared.stderr).push("codex-acp: not logged in");
        c.prompt("go".into());
        hotl_platform::testing::wait::until("the agent to get the prompt", || {
            fake.seen().iter().any(|m| m["method"] == "session/prompt")
        })
        .await;
        fake.hang_up();
        match outcome(&turn(&mut c).await) {
            Outcome::Error { message } => {
                assert!(message.contains("closed its output"), "{message}");
                assert!(message.contains("not logged in"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[hotl_test_macros::test]
    async fn interrupt_sends_cancel_then_kills_after_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        // Never answers the prompt, even after a cancel.
        let handler: Handler = Box::new(|m| handshake(m).unwrap_or_default());
        let (mut c, fake, started) = connect(handler, spec(dir.path(), None)).await;
        started.unwrap();
        c.prompt("go".into());
        hotl_platform::testing::wait::until("the agent to get the prompt", || {
            fake.seen().iter().any(|m| m["method"] == "session/prompt")
        })
        .await;
        let t0 = std::time::Instant::now();
        c.interrupt();
        assert_eq!(outcome(&turn(&mut c).await), Outcome::Cancelled);
        assert!(
            t0.elapsed() >= Duration::from_millis(200),
            "waited the grace"
        );
        let cancel = fake
            .seen()
            .into_iter()
            .find(|m| method(m) == "session/cancel")
            .unwrap();
        assert_eq!(cancel["params"]["sessionId"], "s1");
        assert!(cancel.get("id").is_none(), "a notification");
        assert!(
            c.shared.link.get().and_then(|l| l.peer.dead()).is_some(),
            "killed after the grace"
        );
    }

    #[hotl_test_macros::test]
    async fn the_timeout_cancels_and_errors_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let handler: Handler = Box::new(|m| handshake(m).unwrap_or_default());
        let mut s = spec(dir.path(), None);
        s.timeout = Duration::from_millis(100);
        let (mut c, fake, started) = connect(handler, s).await;
        started.unwrap();
        c.prompt("go".into());
        match outcome(&turn(&mut c).await) {
            Outcome::Error { message } => assert!(message.contains("timed out"), "{message}"),
            other => panic!("{other:?}"),
        }
        assert!(fake.methods().contains(&"session/cancel".to_string()));
    }

    #[hotl_test_macros::test]
    async fn usage_update_cost_is_forwarded_as_text_and_never_as_usage() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = vec![
            update(
                json!({"sessionUpdate": "usage_update", "used": 1000, "size": 200000, "cost": {"amount": 0.42, "currency": "USD"}}),
            ),
            update(
                json!({"sessionUpdate": "usage_update", "used": 1200, "size": 200000, "cost": {"amount": 0.42, "currency": "USD"}}),
            ),
            chunk("hi"),
        ];
        let (mut c, _f, started) =
            connect(answering(chunks, "end_turn"), spec(dir.path(), None)).await;
        started.unwrap();
        c.prompt("go".into());
        let events = turn(&mut c).await;
        let texts: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::TextDelta(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(texts.len(), 2, "the same spend once: {texts:?}");
        assert!(texts[0].contains("spend reported by the agent: 0.42 USD"));
        // Informational only: not part of the turn's text.
        assert_eq!(outcome(&events), Outcome::Done { text: "hi".into() });
    }

    #[hotl_test_macros::test]
    async fn fs_and_terminal_requests_are_refused_with_method_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let handler: Handler = Box::new(|m| {
            handshake(m).unwrap_or_else(|| match method(m) {
                "session/prompt" => vec![
                    json!({"jsonrpc": "2.0", "id": 900, "method": "fs/read_text_file", "params": {"sessionId": "s1", "path": "/etc/hosts"}}),
                    json!({"jsonrpc": "2.0", "id": 901, "method": "terminal/create", "params": {"sessionId": "s1", "command": "ls"}}),
                    reply(m, json!({"stopReason": "end_turn"})),
                ],
                _ => Vec::new(),
            })
        });
        let (mut c, fake, started) = connect(handler, spec(dir.path(), None)).await;
        started.unwrap();
        c.prompt("go".into());
        turn(&mut c).await;
        hotl_platform::testing::wait::until("both refusals to reach the agent", || {
            fake.seen()
                .iter()
                .filter(|m| m.get("error").is_some())
                .count()
                >= 2
        })
        .await;
        let errs: Vec<Value> = fake
            .seen()
            .into_iter()
            .filter(|m| m.get("error").is_some())
            .collect();
        assert_eq!(errs.len(), 2, "{errs:?}");
        for e in errs {
            assert_eq!(e["error"]["code"], -32601);
        }
    }

    #[hotl_test_macros::test]
    async fn every_line_hotl_sends_an_agent_is_pinned_byte_for_byte() {
        let (_d, root) = root();
        let inside = root.join("a.rs");
        let handler: Handler = Box::new(move |m| match method(m) {
            "session/new" => vec![reply(
                m,
                json!({"sessionId": "s1", "modes": {"currentModeId": "auto", "availableModes": [{"id": "auto"}, {"id": "ask"}]}}),
            )],
            "session/set_mode" => vec![reply(m, json!({}))],
            "session/prompt" => vec![
                json!({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": req(json!({"toolCallId": "t1", "kind": "execute", "title": "rm -rf /"}))}),
                json!({"jsonrpc": "2.0", "id": "s-901", "method": "fs/read_text_file", "params": {"sessionId": "s1", "path": "/etc/hosts"}}),
                json!({"jsonrpc": "2.0", "id": 902, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t2", "kind": "execute", "title": "ls"}, "options": [{"optionId": "aa", "name": "Always", "kind": "allow_always"}]}}),
                json!({"jsonrpc": "2.0", "id": 903, "method": "session/request_permission", "params": req(json!({"toolCallId": "t3", "kind": "read", "locations": [{"path": inside}]}))}),
            ],
            "session/cancel" => {
                vec![json!({"jsonrpc": "2.0", "id": 4, "result": {"stopReason": "cancelled"}})]
            }
            _ => handshake(m).unwrap_or_default(),
        });
        let mut s = spec(&root, None);
        s.mode = Some("ask".into());
        let (mut c, fake, started) = connect(handler, s).await;
        started.unwrap();
        c.prompt("go".into());
        let answered = |f: &Fake| {
            f.seen()
                .iter()
                .filter(|m| m.get("method").is_none())
                .count()
        };
        hotl_platform::testing::wait::until("four answers to reach the agent", || {
            answered(&fake) >= 4
        })
        .await;
        c.interrupt();
        assert_eq!(outcome(&turn(&mut c).await), Outcome::Cancelled);
        c.finish(Duration::from_millis(50)).await;
        let cwd = serde_json::to_string(&root).unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let mut want = vec![
            format!(r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1,"clientCapabilities":{{"fs":{{"readTextFile":false,"writeTextFile":false}},"terminal":false}},"clientInfo":{{"name":"hotl","version":"{version}"}}}}}}"#),
            format!(r#"{{"jsonrpc":"2.0","id":2,"method":"session/new","params":{{"cwd":{cwd},"mcpServers":[]}}}}"#),
            r#"{"jsonrpc":"2.0","id":3,"method":"session/set_mode","params":{"sessionId":"s1","modeId":"ask"}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"go"}]}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":900,"result":{"outcome":{"outcome":"selected","optionId":"r1"}}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":"s-901","error":{"code":-32601,"message":"hotl does not serve `fs/read_text_file`"}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":902,"result":{"outcome":{"outcome":"cancelled"}}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":903,"result":{"outcome":{"outcome":"selected","optionId":"a1"}}}"#.to_string(),
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#.to_string(),
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#.to_string(),
        ];
        hotl_platform::testing::wait::until("every line to reach the agent", || {
            fake.raw().len() >= want.len()
        })
        .await;
        let mut got = fake.raw();
        want.sort();
        got.sort();
        assert_eq!(got, want);
    }

    #[hotl_test_macros::test]
    async fn malformed_agent_lines_and_fields_are_tolerated_the_same_way() {
        let (_d, root) = root();
        let raw_lines: Vec<String> = vec![
            "not json at all".into(),
            r#"["text", "hi"]"#.into(),
            r#""a string""#.into(),
            r#"{"jsonrpc": "2.0", "method": 5, "id": 77, "result": {}}"#.into(),
        ];
        let handler: Handler = Box::new(move |m| {
            handshake(m).unwrap_or_else(|| match method(m) {
                "session/prompt" => {
                    let mut out: Vec<Value> = raw_lines
                        .iter()
                        .map(|l| Value::String(format!("RAW:{l}")))
                        .collect();
                    out.extend([
                        update(json!({"sessionUpdate": "agent_message_chunk", "content": ["text", "no"], "extra": 1})),
                        update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": 5}})),
                        update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": 0, "text": "no"}})),
                        update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image", "data": "x"}})),
                        update(json!({"sessionUpdate": 3, "content": {"type": "text", "text": "no"}})),
                        update(json!({"sessionUpdate": "brand_new_kind", "content": {"type": "text", "text": "no"}})),
                        json!({"jsonrpc": "2.0", "method": "session/update", "params": [{"update": {}}]}),
                        update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok", "annotations": {"x": 1}}, "_meta": {"a": 1}})),
                        update(json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "name": null, "kind": "read", "title": 5, "status": "pending"})),
                        update(json!({"sessionUpdate": "tool_call", "toolCallId": "t2", "kind": "custom_kind", "status": "weird"})),
                        update(json!({"sessionUpdate": "tool_call", "toolCallId": 9, "kind": "read"})),
                        update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "unknown": true})),
                        update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "failed"})),
                        update(json!({"sessionUpdate": "usage_update", "cost": null})),
                        update(json!({"sessionUpdate": "usage_update", "cost": {"amount": "3", "currency": 7}})),
                        update(json!({"sessionUpdate": "usage_update", "used": 1})),
                        json!({"jsonrpc": "2.0", "id": null, "method": "fs/write_text_file", "params": {}}),
                        json!({"jsonrpc": "2.0", "id": [1], "method": "terminal/output"}),
                        json!({"jsonrpc": "2.0", "id": 950, "method": "session/request_permission", "params": [1]}),
                        json!({"jsonrpc": "2.0", "id": 951, "method": "session/request_permission", "params": {"toolCall": {"toolCallId": "t5", "kind": "read", "locations": [5, {"path": "/etc/hosts"}]}, "options": [5, {"kind": "reject_once", "optionId": 6}, {"kind": "reject_once", "optionId": "r2"}]}}),
                        reply(m, json!({"stopReason": "weird", "extra": [1]})),
                    ]);
                    out
                }
                _ => Vec::new(),
            })
        });
        let (mut c, fake, started) = connect(handler, spec(&root, None)).await;
        started.unwrap();
        c.prompt("go".into());
        let mut events = turn(&mut c).await;
        hotl_platform::testing::wait::until("four answers to reach the agent", || {
            fake.seen()
                .iter()
                .filter(|m| m.get("method").is_none())
                .count()
                >= 4
        })
        .await;
        let done = events.pop().unwrap();
        while let Ok(e) = c.events().try_recv() {
            events.push(e);
        }
        events.push(done);
        let seen: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::TextDelta(t) => Some(format!("text {t:?}")),
                EngineEvent::ThinkingDelta(t) => Some(format!("thought {t:?}")),
                EngineEvent::ToolStart {
                    id,
                    name,
                    summary,
                    input,
                } => Some(format!("start {id} {name} {summary} {input}")),
                EngineEvent::ToolDone { id, name, ok, .. } => {
                    Some(format!("done {id} {name} {ok}"))
                }
                EngineEvent::ToolDenied { id, name } => Some(format!("denied {id} {name}")),
                _ => None,
            })
            .collect();
        let mut sorted = seen.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            vec![
                "denied acp-denied unknown",
                "denied t5 unknown",
                "done t1 tool true",
                "done t2 custom_kind false",
                "start t1 tool tool null",
                "start t2 custom_kind custom_kind null",
                "text \"\\n[spend reported by the agent: \\\"3\\\"]\\n\"",
                "text \"\\n[spend reported by the agent:]\\n\"",
                "text \"ok\"",
            ],
            "{seen:?}"
        );
        match outcome(&events) {
            Outcome::Error { message } => {
                assert_eq!(message, "the agent ended its turn with stopReason weird")
            }
            other => panic!("{other:?}"),
        }
        let mut answers: Vec<String> = fake
            .raw()
            .into_iter()
            .filter(|l| !l.contains("\"method\""))
            .collect();
        answers.sort();
        assert_eq!(
            answers,
            vec![
                r#"{"jsonrpc":"2.0","id":950,"result":{"outcome":{"outcome":"cancelled"}}}"#,
                r#"{"jsonrpc":"2.0","id":951,"result":{"outcome":{"outcome":"cancelled"}}}"#,
                r#"{"jsonrpc":"2.0","id":[1],"error":{"code":-32601,"message":"hotl does not serve `terminal/output`"}}"#,
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"hotl does not serve `fs/write_text_file`"}}"#,
            ]
        );
    }

    #[hotl_test_macros::test]
    async fn malformed_handshake_replies_fail_the_start_the_same_way() {
        let dir = tempfile::tempdir().unwrap();
        let cases: Vec<(Value, Value, &str)> = vec![
            (
                json!({"error": null}),
                json!({"sessionId": "s1"}),
                "the agent refused `initialize`: unknown error",
            ),
            (
                json!({"error": {"code": 1, "message": 5}}),
                json!({"sessionId": "s1"}),
                "the agent refused `initialize`: unknown error",
            ),
            (
                json!({"error": {"message": "nope", "data": [1]}}),
                json!({"sessionId": "s1"}),
                "the agent refused `initialize`: nope",
            ),
            (
                json!({"result": {"protocolVersion": "1"}}),
                json!({"sessionId": "s1"}),
                "the agent speaks ACP v?, hotl speaks v1",
            ),
            (
                json!({"result": [1]}),
                json!({"sessionId": "s1"}),
                "the agent speaks ACP v?, hotl speaks v1",
            ),
            (
                json!({"result": {"protocolVersion": 1.0}}),
                json!({"sessionId": "s1"}),
                "the agent speaks ACP v?, hotl speaks v1",
            ),
            (
                json!({"result": {"protocolVersion": 1, "agentCapabilities": "odd"}}),
                json!({"sessionId": 5}),
                "the agent's `session/new` reply has no sessionId",
            ),
            (
                json!({"result": {"protocolVersion": 1}}),
                json!(null),
                "the agent's `session/new` reply has no sessionId",
            ),
        ];
        for (init, new, want) in cases {
            let handler: Handler = Box::new(move |m| match method(m) {
                "initialize" => {
                    let mut r = init.clone();
                    r["jsonrpc"] = json!("2.0");
                    r["id"] = m["id"].clone();
                    vec![r]
                }
                "session/new" => vec![reply(m, new.clone())],
                _ => Vec::new(),
            });
            let (_c, _f, started) = connect(handler, spec(dir.path(), None)).await;
            assert_eq!(started.unwrap_err(), want);
        }
        let handler: Handler = Box::new(|m| match method(m) {
            "session/new" => vec![reply(
                m,
                json!({"sessionId": "s1", "modes": {"availableModes": [{"id": "auto"}, 5, {"id": 7}, {"name": "x"}, {"id": "ask", "extra": 1}]}}),
            )],
            _ => handshake(m).unwrap_or_default(),
        });
        let mut s = spec(dir.path(), None);
        s.mode = Some("plan".into());
        let (_c, _f, started) = connect(handler, s).await;
        assert_eq!(
            started.unwrap_err(),
            "the agent does not offer mode `plan` (it offers: auto, ask)"
        );
    }

    #[test]
    fn provider_credentials_never_reach_the_acp_child() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = spec(dir.path(), None).command(&EgressState::Open).unwrap();
        let envs: Vec<(String, Option<String>)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "OPENAI_API_KEY",
        ] {
            assert!(
                envs.iter().any(|(k, v)| k == key && v.is_none()),
                "{key} must be removed from the agent's env: {envs:?}"
            );
        }
        assert_eq!(cmd.as_std().get_current_dir(), Some(dir.path()));
    }

    #[test]
    fn state_dirs_widen_the_write_roots_and_never_a_credential_dir() {
        use hotl_platform::KnownPaths as _;
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let mut s = spec(dir.path(), None);
        s.state_dirs = vec![state.path().to_path_buf()];
        let extra = s.extra_write().unwrap();
        assert!(extra.contains(&dir.path().to_path_buf()), "the root");
        assert!(
            extra.contains(&dunce::canonicalize(state.path()).unwrap()),
            "the state dir: {extra:?}"
        );
        #[cfg(target_os = "macos")]
        {
            s.sandbox = SandboxStatus::Enforced("seatbelt");
            let cmd = s.command(&EgressState::Open).unwrap();
            let args: Vec<String> = cmd
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let canon = dunce::canonicalize(state.path()).unwrap();
            assert!(
                args.iter()
                    .any(|a| a.starts_with("EXTRA_") && a.ends_with(&*canon.to_string_lossy())),
                "{args:?}"
            );
        }
        let home = hotl_platform::KNOWN_PATHS.home().unwrap_or_default();
        s.state_dirs = vec![home.join(".ssh")];
        let err = s.command(&EgressState::Open).unwrap_err();
        assert!(err.contains("credential"), "{err}");
    }

    #[test]
    fn a_program_not_on_path_is_named() {
        let err = resolve_program("hotl-no-such-agent-binary").unwrap_err();
        assert!(err.contains("not on PATH"), "{err}");
        #[cfg(unix)]
        assert!(resolve_program("sh").is_ok());
    }

    // ---- T4: the gate -------------------------------------------------

    fn options() -> Value {
        json!([
            {"optionId": "aa", "name": "Always", "kind": "allow_always"},
            {"optionId": "a1", "name": "Once", "kind": "allow_once"},
            {"optionId": "r1", "name": "No", "kind": "reject_once"},
            {"optionId": "ra", "name": "Never", "kind": "reject_always"},
        ])
    }

    fn req(tool_call: Value) -> Value {
        json!({"sessionId": "s1", "toolCall": tool_call, "options": options()})
    }

    fn ask(v: Value) -> hotl_wire::acp::client::RequestPermissionRequest {
        serde_json::from_value(v).unwrap()
    }

    fn call(v: Value) -> hotl_wire::acp::client::ToolCallUpdate {
        serde_json::from_value(v).unwrap()
    }

    fn answer(d: &gate::Decision) -> Value {
        serde_json::to_value(d.reply()).unwrap()
    }

    async fn decide_with(rules: &Rules, root: &Path, tc: Value, sandbox: bool) -> gate::Decision {
        gate::decide(rules, None, &ask(req(tc)), &gate::tools(root), sandbox).await
    }

    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canon = dunce::canonicalize(dir.path()).unwrap();
        (dir, canon)
    }

    #[test]
    fn execute_requests_are_gated_as_bash_with_the_raw_command() {
        let g = gate::translate(&call(
            json!({"kind": "execute", "title": "Run tests", "rawInput": {"command": "cargo test"}}),
        ))
        .unwrap();
        assert_eq!(
            g,
            gate::GateInput {
                tool: "bash",
                input: json!({"command": "cargo test"})
            }
        );
        let g = gate::translate(&call(
            json!({"kind": "execute", "rawInput": {"cmd": ["git", "status"]}}),
        ))
        .unwrap();
        assert_eq!(g.input, json!({"command": "git status"}));
        let g = gate::translate(&call(json!({"kind": "execute", "title": "ls -la"}))).unwrap();
        assert_eq!(g.input, json!({"command": "ls -la"}));
    }

    #[hotl_test_macros::test]
    async fn an_edit_outside_the_child_root_is_rejected_as_protected() {
        let (_d, root) = root();
        // Even an allow rule for every write cannot carry an outside path.
        let rules = Rules::from_toml("[[allow]]\ntool = \"edit\"\npath_prefix = \"\"\n").unwrap();
        let tc = json!({"toolCallId": "t1", "kind": "edit", "locations": [{"path": "/etc/hosts"}]});
        let d = decide_with(&rules, &root, tc, true).await;
        assert_eq!(
            (d.allowed, d.option_id.as_deref(), d.tool.as_str()),
            (false, Some("r1"), "edit")
        );
        // The same rule inside the root allows it once.
        let inside = root.join("src/lib.rs");
        let tc = json!({"toolCallId": "t2", "kind": "edit", "content": [{"type": "diff", "path": inside, "newText": "x"}]});
        let d = decide_with(&rules, &root, tc, true).await;
        assert_eq!((d.allowed, d.option_id.as_deref()), (true, Some("a1")));
    }

    #[hotl_test_macros::test]
    async fn read_and_search_kinds_are_read_only_and_allowed_without_a_rule() {
        let (_d, root) = root();
        let rules = Rules::default();
        for kind in ["read", "search"] {
            let tc = json!({"toolCallId": "t", "kind": kind, "locations": [{"path": root.join("a.rs")}]});
            let d = decide_with(&rules, &root, tc, false).await;
            assert_eq!(
                (d.allowed, d.option_id.as_deref()),
                (true, Some("a1")),
                "{kind}"
            );
            // Outside the root is a protected read: rejected.
            let tc =
                json!({"toolCallId": "t", "kind": kind, "locations": [{"path": "/etc/hosts"}]});
            let d = decide_with(&rules, &root, tc, false).await;
            assert!(!d.allowed, "{kind} outside");
        }
        // A deny rule still reaches a read.
        let rules =
            Rules::from_toml("[[deny]]\ntool = \"read\"\npath_prefix = \"secret\"\n").unwrap();
        let tc = json!({"toolCallId": "t", "kind": "read", "locations": [{"path": "secret/k"}]});
        assert!(!decide_with(&rules, &root, tc, false).await.allowed);
    }

    #[hotl_test_macros::test]
    async fn an_allow_rule_for_cargo_test_selects_allow_once() {
        let (_d, root) = root();
        let rules =
            Rules::from_toml("[[allow]]\ntool = \"bash\"\nprefix = \"cargo test\"\n").unwrap();
        let tc = json!({"toolCallId": "t", "kind": "execute", "rawInput": {"command": "cargo test -p x"}});
        let d = decide_with(&rules, &root, tc.clone(), true).await;
        assert_eq!(
            (d.allowed, d.option_id.as_deref(), d.tool.as_str()),
            (true, Some("a1"), "bash")
        );
        // No rule: dontask rejects.
        let d = decide_with(&Rules::default(), &root, tc.clone(), true).await;
        assert_eq!((d.allowed, d.option_id.as_deref()), (false, Some("r1")));
        // Bash allow rules need the floor, natively and here.
        let d = decide_with(&rules, &root, tc, false).await;
        assert!(!d.allowed);
    }

    #[hotl_test_macros::test]
    async fn an_unknown_kind_is_rejected() {
        let (_d, root) = root();
        let rules = Rules::from_toml("[[allow]]\ntool = \"bash\"\nprefix = \"\"\n").unwrap();
        for kind in [
            json!("think"),
            json!("switch_mode"),
            json!("other"),
            Value::Null,
        ] {
            let tc = json!({"toolCallId": "t", "kind": kind, "title": "x"});
            let d = decide_with(&rules, &root, tc, true).await;
            assert_eq!((d.allowed, d.tool.as_str()), (false, "unknown"), "{kind}");
        }
    }

    #[hotl_test_macros::test]
    async fn a_kind_with_no_findable_input_is_rejected() {
        let (_d, root) = root();
        let rules = Rules::from_toml("[[allow]]\ntool = \"write\"\npath_prefix = \"\"\n").unwrap();
        for tc in [
            json!({"toolCallId": "t", "kind": "delete", "title": "remove it"}),
            json!({"toolCallId": "t", "kind": "fetch", "title": "the docs"}),
            json!({"toolCallId": "t", "kind": "execute", "title": "  "}),
        ] {
            assert!(gate::translate(&call(tc.clone())).is_none(), "{tc}");
            assert!(!decide_with(&rules, &root, tc, true).await.allowed);
        }
    }

    #[hotl_test_macros::test]
    async fn allow_always_and_reject_always_are_never_selected() {
        let (_d, root) = root();
        let allow = Rules::from_toml("[[allow]]\ntool = \"bash\"\nprefix = \"\"\n").unwrap();
        for (rules, sandbox) in [(&allow, true), (&Rules::default(), true), (&allow, false)] {
            let tc = json!({"toolCallId": "t", "kind": "execute", "title": "ls"});
            let d = decide_with(rules, &root, tc, sandbox).await;
            let id = d.option_id.unwrap();
            assert!(id == "a1" || id == "r1", "{id}");
        }
        // Only the `always` kinds on offer: hotl cancels rather than persist.
        let tc = json!({"toolCallId": "t", "kind": "execute", "title": "ls"});
        let r = json!({"toolCall": tc, "options": [{"optionId": "aa", "kind": "allow_always"}, {"optionId": "ra", "kind": "reject_always"}]});
        let d = gate::decide(&allow, None, &ask(r), &gate::tools(&root), true).await;
        assert_eq!(d.option_id, None);
        assert_eq!(answer(&d), json!({"outcome": {"outcome": "cancelled"}}));
    }

    #[hotl_test_macros::test]
    async fn a_pre_tool_hook_deny_rejects_after_the_rules_allowed() {
        let (_d, root) = root();
        let rules = Rules::from_toml("[[allow]]\ntool = \"bash\"\nprefix = \"\"\n").unwrap();
        let hooks = hotl_engine::hooks::InProcessHooks::new().on_pre_tool(|name, input| {
            match name == "bash" && input["command"] == "rm -rf build" {
                true => hotl_engine::hooks::PreToolDecision::Deny {
                    message: "no".into(),
                },
                false => hotl_engine::hooks::PreToolDecision::Continue,
            }
        });
        let tc = json!({"toolCallId": "t", "kind": "execute", "title": "rm -rf build"});
        let d = gate::decide(
            &rules,
            Some(&hooks),
            &ask(req(tc)),
            &gate::tools(&root),
            true,
        )
        .await;
        assert_eq!((d.allowed, d.option_id.as_deref()), (false, Some("r1")));
        let tc = json!({"toolCallId": "t", "kind": "execute", "title": "ls"});
        let d = gate::decide(
            &rules,
            Some(&hooks),
            &ask(req(tc)),
            &gate::tools(&root),
            true,
        )
        .await;
        assert!(d.allowed);
    }

    #[hotl_test_macros::test]
    async fn a_rejection_emits_tool_denied_on_the_parent_stream() {
        let (_d, root) = root();
        let handler: Handler = Box::new(|m| {
            handshake(m).unwrap_or_else(|| match method(m) {
                "session/prompt" => vec![
                    update(json!({"sessionUpdate": "tool_call", "toolCallId": "t9", "title": "rm -rf /", "kind": "execute", "status": "pending"})),
                    json!({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": req(json!({"toolCallId": "t9", "kind": "execute", "title": "rm -rf /"}))}),
                ],
                // The permission answer: settle the call and end the turn.
                "" if m["id"] == 900 => vec![
                    update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "t9", "status": "failed"})),
                    json!({"jsonrpc": "2.0", "id": 1000, "result": null}),
                ],
                _ => Vec::new(),
            })
        });
        // The prompt reply is sent once the answer is seen; its id is 3
        // (initialize 1, session/new 2).
        let handler: Handler = {
            let mut inner = handler;
            Box::new(move |m| {
                let mut out = inner(m);
                if m["id"] == 900 {
                    out.pop();
                    out.push(
                        json!({"jsonrpc": "2.0", "id": 3, "result": {"stopReason": "end_turn"}}),
                    );
                }
                out
            })
        };
        let (mut c, fake, started) = connect(handler, spec(&root, None)).await;
        started.unwrap();
        c.prompt("go".into());
        let events = turn(&mut c).await;
        let denied: Vec<&EngineEvent> = events
            .iter()
            .filter(|e| matches!(e, EngineEvent::ToolDenied { .. }))
            .collect();
        assert_eq!(denied.len(), 1, "{events:?}");
        assert!(
            matches!(denied[0], EngineEvent::ToolDenied { id, name } if id == "t9" && name == "bash")
        );
        // The agent's own `failed` for the denied call is not a second row.
        assert!(!events
            .iter()
            .any(|e| matches!(e, EngineEvent::ToolDone { id, .. } if id == "t9")));
        let answer = fake.seen().into_iter().find(|m| m["id"] == 900).unwrap();
        assert_eq!(
            answer["result"],
            json!({"outcome": {"outcome": "selected", "optionId": "r1"}})
        );
    }

    #[hotl_test_macros::test]
    async fn an_unknown_tool_name_is_denied_not_a_panic() {
        let (_d, root) = root();
        let rules = Rules::from_toml("[[allow]]\ntool = \"bash\"\nprefix = \"\"\n").unwrap();
        let cases = [
            (
                "bash",
                json!({"toolCallId": "t", "kind": "execute", "title": "ls"}),
            ),
            (
                "read",
                json!({"toolCallId": "t", "kind": "search", "locations": [{"path": root.join("a.rs")}]}),
            ),
        ];
        for (missing, tc) in cases {
            let tools = gate::tools(&root).filtered(|t| t.name() != missing);
            let d = gate::decide(&rules, None, &ask(req(tc)), &tools, true).await;
            assert_eq!(
                (d.allowed, d.option_id.as_deref()),
                (false, Some("r1")),
                "{missing}"
            );
            assert_eq!(
                d.reason.as_deref(),
                Some(format!("hotl has no tool named `{missing}`").as_str())
            );
        }
    }

    #[hotl_test_macros::test]
    async fn no_reject_once_option_means_cancelled() {
        let (_d, root) = root();
        let tc = json!({"toolCallId": "t", "kind": "execute", "title": "ls"});
        let r = json!({"toolCall": tc, "options": [{"optionId": "a1", "kind": "allow_once"}]});
        let d = gate::decide(&Rules::default(), None, &ask(r), &gate::tools(&root), true).await;
        assert_eq!((d.allowed, d.option_id.clone()), (false, None));
        assert_eq!(answer(&d), json!({"outcome": {"outcome": "cancelled"}}));
    }

    struct Holding {
        now: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
        gate: tokio::sync::Semaphore,
    }

    impl hotl_engine::hooks::Hooks for Holding {
        fn pre_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _input: &'a Value,
        ) -> futures_util::future::BoxFuture<'a, hotl_engine::hooks::PreToolDecision> {
            Box::pin(async move {
                let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                let _ = self.gate.acquire().await;
                self.now.fetch_sub(1, Ordering::SeqCst);
                hotl_engine::hooks::PreToolDecision::Continue
            })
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
    }

    #[hotl_test_macros::test]
    async fn a_flood_of_permission_requests_runs_at_most_sixteen_at_a_time() {
        let (_d, root) = root();
        let inside = root.join("a.rs");
        let handler: Handler = Box::new(move |m| {
            handshake(m).unwrap_or_else(|| match method(m) {
                "session/prompt" => {
                    let mut out: Vec<Value> = (0..40)
                        .map(|n| {
                            json!({"jsonrpc": "2.0", "id": 1000 + n, "method": "session/request_permission", "params": req(json!({"toolCallId": format!("t{n}"), "kind": "read", "locations": [{"path": inside}]}))})
                        })
                        .collect();
                    out.push(chunk("still reading"));
                    out
                }
                _ => Vec::new(),
            })
        });
        let holding = Arc::new(Holding {
            now: Default::default(),
            most: Default::default(),
            gate: tokio::sync::Semaphore::new(0),
        });
        let mut s = spec(&root, None);
        s.hooks = Some(holding.clone());
        let (mut c, fake, started) = connect(handler, s).await;
        started.unwrap();
        c.prompt("go".into());
        let text = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(EngineEvent::TextDelta(t)) = c.events().recv().await {
                    return t;
                }
            }
        })
        .await
        .expect("the agent's text arrives while the asks wait");
        assert_eq!(text, "still reading");
        let t0 = std::time::Instant::now();
        while holding.now.load(Ordering::SeqCst) < 16 {
            assert!(t0.elapsed() < Duration::from_secs(10), "16 asks start");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(holding.most.load(Ordering::SeqCst), 16);
        holding.gate.add_permits(1000);
        let answered = |f: &Fake| {
            f.seen()
                .iter()
                .filter(|m| m.get("result").is_some())
                .count()
        };
        while answered(&fake) < 40 {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "every ask is answered"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(holding.most.load(Ordering::SeqCst), 16);
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn an_agent_that_writes_invalid_bytes_to_stderr_still_answers() {
        let dir = tempfile::tempdir().unwrap();
        let script = "printf '\\377\\n' >&2; \
                      head -c 204800 /dev/zero | tr '\\0' x >&2; \
                      printf '\\n' >&2; \
                      read line; \
                      printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{},\"authMethods\":[]}}\\n'; \
                      read line; \
                      printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"s1\"}}\\n'; \
                      sleep 5";
        let mut s = spec(dir.path(), None);
        s.program = "/bin/sh".into();
        s.args = vec!["-c".into(), script.into()];
        let mut child = AcpChild::new(s);
        tokio::time::timeout(Duration::from_secs(10), child.start())
            .await
            .expect("the agent answers while its stderr is still being read")
            .expect("the handshake completes");
    }

    #[hotl_test_macros::test]
    async fn an_unbounded_line_from_the_agent_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let (client, agent) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (_r, mut w) = tokio::io::split(agent);
            let chunk = vec![b'x'; 64 * 1024];
            while w.write_all(&chunk).await.is_ok() {}
        });
        let (r, w) = tokio::io::split(client);
        let mut child = AcpChild::from_streams(r, w, spec(dir.path(), None));
        let err = tokio::time::timeout(Duration::from_secs(20), child.start())
            .await
            .expect("must not hang")
            .expect_err("an endless line ends the connection");
        assert!(err.contains("with no newline"), "{err}");
    }

    #[test]
    fn a_cancel_notice_carries_the_session_id_alone() {
        assert_eq!(
            serde_json::to_string(&cancel_notice("s1".into())).unwrap(),
            r#"{"sessionId":"s1"}"#
        );
    }

    #[test]
    fn the_modes_an_agent_offers_read_to_the_same_ids() {
        let modes: hotl_wire::acp::client::Items<hotl_wire::acp::SessionMode> =
            serde_json::from_value(json!([
                {"id": "auto"},
                5,
                {"id": 7},
                {"name": "x"},
                {"id": "ask", "extra": 1},
                {"id": "plan", "name": 5, "description": ["x"]},
                ["code"],
            ]))
            .unwrap();
        let ids: Vec<&str> = modes.valid().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["auto", "ask", "plan"]);
    }

    #[test]
    fn a_set_mode_request_carries_the_session_and_the_mode() {
        let sent = SetSessionModeRequest {
            session_id: Some("s1".into()),
            mode_id: Some("ask".into()),
        };
        assert_eq!(
            serde_json::to_string(&sent).unwrap(),
            r#"{"sessionId":"s1","modeId":"ask"}"#
        );
    }

    #[test]
    fn a_wrong_typed_session_id_does_not_hide_the_mode_the_server_reads() {
        let read: SetSessionModeRequest =
            serde_json::from_value(json!({"sessionId": 5, "modeId": "ask"})).unwrap();
        assert_eq!(read.session_id, None);
        assert_eq!(read.mode_id.as_deref(), Some("ask"));
    }

    #[test]
    fn a_prompt_request_carries_the_session_and_the_text() {
        let sent = PromptRequest {
            session_id: Some("s1".into()),
            prompt: vec![ContentBlock::text("go")],
            meta: None,
        };
        assert_eq!(
            serde_json::to_string(&sent).unwrap(),
            r#"{"sessionId":"s1","prompt":[{"type":"text","text":"go"}]}"#
        );
    }

    #[test]
    fn a_new_session_request_carries_the_root_and_no_mcp_servers() {
        let sent = NewSessionRequest {
            cwd: PathBuf::from("/w"),
            mcp_servers: Some(Vec::new()),
            meta: None,
        };
        assert_eq!(
            serde_json::to_string(&sent).unwrap(),
            r#"{"cwd":"/w","mcpServers":[]}"#
        );
    }

    #[test]
    fn the_client_capabilities_offer_no_files_and_no_terminal() {
        let sent = ClientCapabilities {
            fs: Some(FileSystemCapability {
                read_text_file: false,
                write_text_file: false,
            }),
            terminal: false,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&sent).unwrap(),
            r#"{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}"#
        );
    }

    #[test]
    fn a_wrong_typed_fs_offer_leaves_the_other_capabilities_readable() {
        let read: ClientCapabilities =
            serde_json::from_value(json!({"fs": 5, "terminal": true})).unwrap();
        assert!(read.fs.is_none());
        assert!(read.terminal);
    }

    #[test]
    fn the_initialize_request_names_the_version_the_offer_and_hotl() {
        assert_eq!(
            serde_json::to_string(&initialize_request("9.9.9")).unwrap(),
            r#"{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"hotl","version":"9.9.9"}}"#
        );
    }

    #[test]
    fn a_mode_state_an_agent_sends_reads_to_the_same_offer() {
        let offer = |v: Value| -> Option<Vec<String>> {
            Field::<hotl_wire::acp::SessionModeState>::from_value(v)
                .valid()
                .map(|m| m.available_modes.iter().map(|m| m.id.clone()).collect())
        };
        assert_eq!(
            offer(
                json!({"currentModeId": "auto", "availableModes": [{"id": "auto"}, 5, {"id": "ask"}]})
            ),
            Some(vec!["auto".to_string(), "ask".to_string()])
        );
        assert_eq!(
            offer(json!({"currentModeId": 5, "availableModes": [{"id": "a"}]})),
            Some(vec!["a".to_string()])
        );
        assert_eq!(offer(json!({"availableModes": "x"})), Some(Vec::new()));
        assert_eq!(offer(json!({})), Some(Vec::new()));
        assert_eq!(offer(json!([{"availableModes": []}])), None);
        assert_eq!(offer(json!("auto")), None);
    }

    #[test]
    fn a_session_new_reply_an_agent_sends_reads_to_the_same_session_and_modes() {
        let read = |v: Value| -> (Option<String>, Option<Vec<String>>) {
            let new = Field::<NewSessionResponse>::from_value(v);
            let new = new.valid();
            (
                new.map(|n| n.session_id.clone()),
                new.and_then(|n| n.modes.as_ref())
                    .map(|m| m.available_modes.iter().map(|m| m.id.clone()).collect()),
            )
        };
        let s1 = Some("s1".to_string());
        assert_eq!(read(json!({"sessionId": "s1"})), (s1.clone(), None));
        assert_eq!(read(json!({"sessionId": 5})), (None, None));
        assert_eq!(read(json!(null)), (None, None));
        assert_eq!(read(json!([{"sessionId": "s1"}])), (None, None));
        assert_eq!(
            read(json!({"sessionId": "s1", "modes": [1]})),
            (s1.clone(), None)
        );
        assert_eq!(
            read(
                json!({"sessionId": "s1", "modes": {"availableModes": [{"id": "a"}]}, "configOptions": "x", "_meta": 5})
            ),
            (s1, Some(vec!["a".to_string()]))
        );
    }

    #[hotl_test_macros::test]
    async fn a_protocol_version_hotl_cannot_hold_is_refused_with_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (json!(1), None),
            (json!(2), Some("the agent speaks ACP v2, hotl speaks v1")),
            (
                json!(65537),
                Some("the agent speaks ACP v65537, hotl speaks v1"),
            ),
            (
                json!(u64::MAX),
                Some("the agent speaks ACP v18446744073709551615, hotl speaks v1"),
            ),
            (json!(1e20), Some("the agent speaks ACP v?, hotl speaks v1")),
            (json!(-1), Some("the agent speaks ACP v?, hotl speaks v1")),
        ];
        for (version, want) in cases {
            let handler: Handler = Box::new(move |m| match method(m) {
                "initialize" => vec![reply(
                    m,
                    json!({"protocolVersion": version, "agentCapabilities": "odd", "authMethods": 5, "agentInfo": [1]}),
                )],
                _ => handshake(m).unwrap_or_default(),
            });
            let (_c, _f, started) = connect(handler, spec(dir.path(), None)).await;
            assert_eq!(started.err().as_deref(), want);
        }
    }

    #[test]
    fn a_prompt_reply_an_agent_sends_reads_to_the_same_stop_reason() {
        let read = |v: Value| stop_reason(&v);
        assert_eq!(
            read(json!({"stopReason": "end_turn"})),
            Ok(StopReason::EndTurn)
        );
        assert_eq!(
            read(json!({"stopReason": "cancelled", "_meta": 5})),
            Ok(StopReason::Cancelled)
        );
        assert_eq!(
            read(json!({"stopReason": "weird", "extra": [1]})),
            Err(Some("weird".to_string()))
        );
        assert_eq!(read(json!({"stopReason": 5})), Err(None));
        assert_eq!(read(json!({})), Err(None));
        assert_eq!(read(json!(null)), Err(None));
        assert_eq!(read(json!([{"stopReason": "end_turn"}])), Err(None));
    }

    #[test]
    fn message_chunks_an_agent_sends_read_to_the_same_text() {
        let text = |content: Value| -> Option<String> {
            let mut u = json!({"sessionUpdate": "agent_message_chunk", "content": content});
            if u["content"].is_null() {
                u.as_object_mut().unwrap().remove("content");
            }
            match Field::<SessionUpdate>::from_value(u) {
                Field::Valid(SessionUpdate::AgentMessageChunk(c)) => c.text().map(str::to_string),
                _ => None,
            }
        };
        assert_eq!(
            text(json!({"type": "text", "text": "ok", "annotations": {"x": 1}})),
            Some("ok".to_string())
        );
        assert_eq!(text(json!(["text", "no"])), None);
        assert_eq!(text(json!({"type": "text", "text": 5})), None);
        assert_eq!(text(json!({"type": 0, "text": "no"})), None);
        assert_eq!(text(json!({"type": "image", "data": "x"})), None);
        assert_eq!(text(json!({"type": "resource", "resource": ["x"]})), None);
        assert_eq!(text(Value::Null), None);
        let with_meta = |meta: Value| -> Option<String> {
            match Field::<SessionUpdate>::from_value(
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}, "_meta": meta}),
            ) {
                Field::Valid(SessionUpdate::AgentThoughtChunk(c)) => c.text().map(str::to_string),
                _ => None,
            }
        };
        assert_eq!(with_meta(json!({"a": 1})), Some("hm".to_string()));
        assert_eq!(with_meta(json!(5)), Some("hm".to_string()));
    }

    #[test]
    fn the_first_location_an_agent_names_reads_to_the_same_path() {
        let path = |locations: Value| -> Option<Value> {
            gate::translate(&call(json!({"kind": "read", "locations": locations})))
                .map(|g| g.input["path"].clone())
        };
        assert_eq!(path(json!([{"path": "/a"}])), Some(json!("/a")));
        assert_eq!(path(json!([{"path": "/a", "line": 3}])), Some(json!("/a")));
        assert_eq!(path(json!([{"path": "/a", "line": -1}])), Some(json!("/a")));
        assert_eq!(
            path(json!([{"path": "/a", "line": "7"}])),
            Some(json!("/a"))
        );
        assert_eq!(path(json!([5, {"path": "/b"}])), None);
        assert_eq!(path(json!([{"path": 5}, {"path": "/b"}])), None);
        assert_eq!(path(json!([{"line": 3}, {"path": "/b"}])), None);
        assert_eq!(path(json!([["/a"]])), None);
        assert_eq!(path(json!({"path": "/a"})), None);
    }
}
