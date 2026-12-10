//! `hotl serve` — a detached session listening on a **unix socket** (the ACP
//! solution to backgrounding; no tmux). The engine outlives any client: you
//! `hotl attach` to drive it, detach (disconnect) freely, and reattach later.
//!
//! The load-bearing behavior: when the agent hits a permission ask while **no
//! client is attached**, the ask is **parked** (its reply channel held) and
//! re-issued the instant a client connects — so a detached session can still
//! act, once you return to approve. Render events that arrive while detached
//! are dropped (the full history is in the session log); pending asks are not.
//!
//! One session per process (process-per-session — the ACP model). Restart-
//! durability (surviving a reboot) is planned durable-asks work
//! and is deliberately out of scope; this parks in memory, in the live server.

use hotl_platform::now_ms;
use std::future::Future as _;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use hotl_engine::SessionHandle;
use serde_json::{json, Value};
use tokio::io::AsyncWrite;

use crate::acp::{ClientCaps, Connection, Hosted, HostedOpen, RunSignal};
use crate::acp_ext::codes;
use crate::run_status::{RunState, RunStatus};
use hotl_platform::{Ipc as _, IpcListener as _};

/// The session transport, bound in one place: a unix socket on Unix, a named
/// pipe on Windows. `tokio::io::split` rather than a transport-specific
/// `into_split`, because it is the one spelling both have.
type Stream = <hotl_platform::ActiveIpc as hotl_platform::Ipc>::Stream;
type Listener = <hotl_platform::ActiveIpc as hotl_platform::Ipc>::Listener;
type ReadHalf = tokio::io::ReadHalf<Stream>;
type WriteHalf = tokio::io::WriteHalf<Stream>;
type Lines = hotl_rpc::LineReader<ReadHalf>;

const FIRST_LINE_MAX: usize = 64 * 1024;
const HANDSHAKES_MAX: usize = 8;

pub(crate) const META_SOCKET_TOKEN: &str = hotl_wire::ext::META_SOCKET_TOKEN;

/// What a surface prints after a human allows a host: the grant is
/// session-scoped, and hotl does not write `config.toml` for you.
///
/// A permanent, global, cross-session egress grant reachable by one keypress
/// would invert the threat model — the durable decision would get *less*
/// friction than the temporary one. So the prompt prints the line to paste
/// instead (plan 0026 decision 9).
pub(crate) fn paste_hint(host: &str) -> String {
    format!(
        "  allowed \"{host}\" for this session\n  \
         to make it permanent, add to your config.toml:\n      \
         [network]\n      allow = [\"{host}\"]"
    )
}

pub(crate) struct Served {
    pub session_id: String,
    pub stored_session_id: String,
    pub name: Option<String>,
    pub info: crate::acp::ServerInfo,
    pub cwd: PathBuf,
    pub effort: Option<String>,
    pub handle: SessionHandle,
    pub prompt: Option<String>,
    pub ask_expiry: std::time::Duration,
    pub client_write_timeout: std::time::Duration,
    pub open: Option<HostedOpen>,
}

pub(crate) const CLIENT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) fn detached_caps() -> ClientCaps {
    ClientCaps {
        ext: true,
        notices: true,
        compaction: true,
        elicitation_form: true,
        auth_terminal: false,
        frames_only: false,
    }
}

/// The coarsest the expiry sweep ever runs. An hour-scale deadline does not
/// need a fine-grained sweep, and the loop must stay cheap while a session
/// sits idle — but a deadline shorter than this gets a sweep to match, so an
/// expiry is never rounded up to five seconds.
const ASK_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The tick for `ask_expiry`, never longer than the deadline itself and never
/// zero (a zero-period interval would spin).
fn sweep_period(ask_expiry: std::time::Duration) -> std::time::Duration {
    if ask_expiry.is_zero() {
        return ASK_SWEEP_INTERVAL;
    }
    ask_expiry
        .min(ASK_SWEEP_INTERVAL)
        .max(std::time::Duration::from_millis(50))
}

/// Directory holding one `<id>.sock` per live backgrounded session.
pub(crate) fn run_dir() -> PathBuf {
    crate::run_status::run_dir()
}

/// The per-session auth-token file, next to the socket. Written 0600 by the
/// server; read by `hotl attach` to authenticate.
pub(crate) fn token_path(id: &str) -> PathBuf {
    run_dir().join(format!("{id}.token"))
}

/// 256-bit hex secret from the OS CSPRNG. A failure fails the serve rather
/// than minting a weak token — `Entropy` forbids a PRNG fallback for exactly
/// this consumer.
fn mint_token() -> std::io::Result<String> {
    use hotl_platform::Entropy as _;
    let buf: [u8; 32] = hotl_platform::ENTROPY.token_bytes()?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Length-checked constant-time compare (token length is fixed and public).
fn tokens_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A connecting peer must be the same uid (defence in depth behind the 0600
/// socket) and open with an `initialize` carrying the session token. Returns
/// the reader, the writer and that `initialize`, or None — the connection is
/// closed without a reply and the incumbent is left alone.
async fn authenticate(stream: Stream, token: &str) -> Option<(Lines, WriteHalf, Value)> {
    if let Err(why) = hotl_platform::IPC.authenticate_peer(&stream) {
        // Defence in depth behind the endpoint's own access control, which is
        // the actual boundary — a `0600` socket mode or the pipe's DACL.
        let _ = why;
        return None;
    }
    let (read, write) = tokio::io::split(stream);
    let mut lines = hotl_rpc::LineReader::new(read, FIRST_LINE_MAX);
    let line = match tokio::time::timeout(std::time::Duration::from_secs(5), lines.next()).await {
        Ok(Ok(hotl_rpc::Line::Message(line))) => line,
        _ => return None,
    };
    let msg = serde_json::from_slice::<Value>(&line).ok()?;
    lines.set_max(hotl_rpc::SERVER_LINE_MAX);
    initialize_carries(&msg, token).then_some((lines, write, msg))
}

fn initialize_carries(msg: &Value, token: &str) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("initialize")
        && msg.get("id").is_some()
        && msg
            .pointer("/params/_meta")
            .and_then(|m| m.get(META_SOCKET_TOKEN))
            .and_then(Value::as_str)
            .is_some_and(|t| tokens_match(t, token))
}

/// Live backgrounded sessions, by id.
pub(crate) fn list_live() -> Vec<String> {
    let mut ids = hotl_platform::IPC.list_live();
    ids.sort();
    ids
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotLive {
    Missing,
    Ambiguous(Vec<String>),
}

impl NotLive {
    pub(crate) fn message(&self, asked: &str) -> String {
        match self {
            NotLive::Missing => {
                format!("no live session `{asked}` (bare `hotl attach` lists them)")
            }
            NotLive::Ambiguous(matches) => format!(
                "`{asked}` matches {} live sessions: {} — type more of the id",
                matches.len(),
                matches.join(", ")
            ),
        }
    }

    pub(crate) fn code(&self) -> i32 {
        match self {
            NotLive::Missing => 1,
            NotLive::Ambiguous(_) => 2,
        }
    }
}

pub(crate) fn resolve_live(asked: &str) -> Result<String, NotLive> {
    let exact = hotl_platform::IPC.liveness(asked) == hotl_platform::Liveness::Live;
    pick_live(asked, exact, list_live())
}

fn pick_live(asked: &str, exact: bool, live: Vec<String>) -> Result<String, NotLive> {
    if exact || live.iter().any(|id| id == asked) {
        return Ok(asked.to_string());
    }
    let mut matches: Vec<String> = live
        .into_iter()
        .filter(|id| id.starts_with(asked))
        .collect();
    match matches.len() {
        0 => Err(NotLive::Missing),
        1 => Ok(matches.remove(0)),
        _ => Err(NotLive::Ambiguous(matches)),
    }
}

/// Run a detached session bound to `run_dir/<session_id>.sock`.
pub(crate) async fn serve(served: Served) -> i32 {
    let session_id = served.session_id.clone();
    // A *live* endpoint means this id collides with a running session (pid
    // reuse, a repeated --id) — refuse rather than silently steal it. A dead
    // one is cleared by `bind_private`.
    if let Some((code, msg)) =
        refuse_live_run(&session_id, hotl_platform::IPC.liveness(&session_id))
    {
        eprintln!("hotl serve: {msg}");
        return code;
    }
    let listener = match bind_run(&session_id) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("hotl serve: cannot bind session `{session_id}`: {e}");
            return 1;
        }
    };
    let token = match mint_token().and_then(|t| write_token(&session_id, &t).map(|_| t)) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("hotl serve: cannot write the session token: {e}");
            return 1;
        }
    };
    let _guard = EndpointGuard::new(&session_id);
    let _token_guard = TokenGuard(token_path(&session_id));
    serve_on(listener, served, token).await;
    0
}

pub(crate) fn refuse_live_run(
    run_id: &str,
    liveness: hotl_platform::Liveness,
) -> Option<(i32, String)> {
    (liveness == hotl_platform::Liveness::Live)
        .then(|| (1, format!("session `{run_id}` is already running")))
}

fn bind_run(run_id: &str) -> std::io::Result<Listener> {
    crate::run_status::remove(run_id);
    hotl_platform::IPC.bind_private(run_id)
}

/// Removes the token file when the server exits.
struct TokenGuard(PathBuf);
impl Drop for TokenGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct StatusGuard(String);
impl Drop for StatusGuard {
    fn drop(&mut self) {
        crate::run_status::remove(&self.0);
    }
}

struct StatusFile {
    status: RunStatus,
    written: Option<RunState>,
}

impl StatusFile {
    fn publish(&mut self, state: RunState) {
        if self.written == Some(state) {
            return;
        }
        self.status.state = state;
        if crate::run_status::write(&self.status).is_ok() {
            self.written = Some(state);
        }
    }
}

fn write_token(id: &str, token: &str) -> std::io::Result<()> {
    use hotl_platform::PrivateFs as _;
    use std::io::Write;
    let path = token_path(id);
    if let Some(dir) = path.parent() {
        hotl_platform::PRIVATE_FS.create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&path); // clear any stale token first
    hotl_platform::PRIVATE_FS
        .create_file_new(&path, hotl_platform::Writes::FromStart)?
        .write_all(token.as_bytes())
}

struct Attached {
    write: Option<WriteHalf>,
    stall: Option<Pin<Box<tokio::time::Sleep>>>,
    limit: std::time::Duration,
}

#[derive(Clone)]
struct ClientSlot {
    attached: Arc<std::sync::Mutex<Attached>>,
    dropped: Arc<tokio::sync::Notify>,
}

impl ClientSlot {
    fn new(limit: std::time::Duration) -> Self {
        ClientSlot {
            attached: Arc::new(std::sync::Mutex::new(Attached {
                write: None,
                stall: None,
                limit,
            })),
            dropped: Arc::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Attached> {
        self.attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn replace(&self, write: Option<WriteHalf>) {
        let mut attached = self.lock();
        attached.write = write;
        attached.stall = None;
    }

    fn is_empty(&self) -> bool {
        self.lock().write.is_none()
    }

    fn poll_io<T>(
        &self,
        cx: &mut Context<'_>,
        gone: T,
        f: impl FnOnce(Pin<&mut WriteHalf>, &mut Context<'_>) -> Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        let mut attached = self.lock();
        let Some(w) = attached.write.as_mut() else {
            return Poll::Ready(Ok(gone));
        };
        let stalled = match f(Pin::new(w), cx) {
            Poll::Ready(Ok(done)) => {
                attached.stall = None;
                return Poll::Ready(Ok(done));
            }
            Poll::Ready(Err(_)) => true,
            Poll::Pending => {
                let limit = attached.limit;
                attached
                    .stall
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)))
                    .as_mut()
                    .poll(cx)
                    .is_ready()
            }
        };
        if !stalled {
            return Poll::Pending;
        }
        attached.write = None;
        attached.stall = None;
        self.dropped.notify_one();
        Poll::Ready(Ok(gone))
    }
}

impl AsyncWrite for ClientSlot {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.poll_io(cx, buf.len(), |w, cx| w.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_io(cx, (), |w, cx| w.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_io(cx, (), |w, cx| w.poll_shutdown(cx))
    }
}

/// The socket-server core over a pre-bound listener (testable without the
/// filesystem run-dir): host the session on one ACP connection whose writer
/// follows the attached client, submit the opening prompt, then serve
/// clients one at a time — the session lives across attach/detach.
pub(crate) async fn serve_on(listener: Listener, served: Served, token: String) {
    let slot = ClientSlot::new(served.client_write_timeout);
    let writer = crate::acp::Writer::new(slot.clone());
    let signal = RunSignal::default();
    let status = StatusFile {
        status: RunStatus {
            run_id: served.session_id.clone(),
            session_id: served.stored_session_id,
            pid: std::process::id(),
            cwd: served.cwd.clone(),
            name: served.name,
            version: env!("CARGO_PKG_VERSION").into(),
            started_at_ms: now_ms(),
            state: RunState::Idle,
        },
        written: None,
    };
    let _status_guard = StatusGuard(served.session_id.clone());
    let connection = Connection::hosting(
        writer,
        served.info,
        Hosted {
            handle: served.handle,
            session_id: served.session_id,
            cwd: served.cwd,
            effort: served.effort,
            caps: detached_caps(),
            signal: Some(signal.clone()),
            open: served.open,
        },
    );
    if let (Some(p), Some(handle)) = (served.prompt, connection.handle()) {
        handle.prompt(p).await;
    }
    let connection = accept_loop(
        listener,
        connection,
        slot,
        token,
        served.ask_expiry,
        status,
        signal,
    )
    .await;
    connection
        .finish(hotl_engine::hooks::NOTIFICATION_TIMEOUT)
        .await;
}

/// Removes the endpoint's on-disk artifact when the server exits — but only
/// if the path still refers to the object *this* server bound (matched by
/// identity), so a stale guard can never delete a successor's live socket.
///
/// A **documented no-op** where the platform leaves no artifact: a named pipe
/// is a kernel object that vanishes with its last handle, which is strictly
/// better than the Unix behavior. `Ipc::LEAVES_STALE_ARTIFACT` is what says so,
/// rather than dead machinery ported for symmetry.
struct EndpointGuard {
    path: Option<PathBuf>,
    id: Option<hotl_platform::NodeId>,
}

impl EndpointGuard {
    fn new(session_id: &str) -> Self {
        let path = hotl_platform::IPC.artifact_path(session_id);
        let id = path
            .as_deref()
            .and_then(|p| hotl_platform::openat::identity_at(p).ok());
        Self { path, id }
    }
}

impl Drop for EndpointGuard {
    fn drop(&mut self) {
        let Some(path) = &self.path else { return };
        let current = hotl_platform::openat::identity_at(path).ok();
        if self.id.is_none() || current == self.id {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// What one client message asks of the server.
enum ClientAction {
    Continue,
    Initialize(Value),
    Detach,
    Shutdown,
}

async fn switch_client(
    connection: &mut Connection,
    slot: &ClientSlot,
    write: Option<Option<WriteHalf>>,
    caps: ClientCaps,
) {
    connection.set_client_caps(caps);
    if write.is_some() {
        connection.forget_prompts();
    }
    let adopt = connection.caps_adopter();
    let writer = connection.writer().clone();
    let slot = slot.clone();
    writer
        .next_client(write.is_some(), move || {
            adopt();
            if let Some(write) = write {
                slot.replace(write);
            }
        })
        .await;
}

/// Accepting stays live while a client is attached — a second `hotl attach`
/// takes over (the previous client's connection is closed) instead of
/// hanging unread in the listener backlog.
async fn accept_loop(
    mut listener: Listener,
    mut connection: Connection,
    slot: ClientSlot,
    token: String,
    ask_expiry: std::time::Duration,
    mut status: StatusFile,
    signal: RunSignal,
) -> Connection {
    let mut reader: Option<Lines> = None;
    let token: Arc<str> = token.into();
    let handshakes = Arc::new(tokio::sync::Semaphore::new(HANDSHAKES_MAX));
    let (shaken_tx, mut shaken) = tokio::sync::mpsc::channel(HANDSHAKES_MAX);
    let (side_tx, mut side_answers) = tokio::sync::mpsc::channel(HANDSHAKES_MAX);
    let mut shutdown = crate::signals::Shutdown::new().ok();
    let mut sweep = tokio::time::interval(sweep_period(ask_expiry));
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        status.publish(connection.run_state());
        tokio::select! {
            () = shutdown_asked(&mut shutdown) => break,
            () = signal.changed.notified() => {}
            // A parked ask nobody ever answers holds a turn open forever
            // (0059 T5). Denying it is the fail-closed answer, and the engine
            // commits the `AskResolved` when its await returns.
            _ = sweep.tick() => {
                let closed = connection.expire_parked(ask_expiry);
                if !closed.is_empty() {
                    connection
                        .notice_closing(
                            format!(
                                "{} parked item(s) expired after {} s with no human: asks were denied, questions were left unanswered",
                                closed.len(),
                                ask_expiry.as_secs()
                            ),
                            closed,
                        )
                        .await;
                }
            }
            () = slot.dropped.notified() => {
                if reader.is_some() && slot.is_empty() {
                    reader = None;
                    switch_client(&mut connection, &slot, Some(None), detached_caps()).await;
                }
            }
            accepted = listener.accept() => {
                let Ok(stream) = accepted else {
                    // A persistent accept failure (fd exhaustion) must not
                    // busy-spin the core; back off briefly and retry.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                };
                let Ok(permit) = handshakes.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let token = token.clone();
                let shaken_tx = shaken_tx.clone();
                tokio::spawn(async move {
                    if let Some(shaken) = authenticate(stream, &token).await {
                        let _ = shaken_tx.send(shaken).await;
                    }
                    drop(permit);
                });
            }
            Some((new_reader, write, init)) = shaken.recv() => {
                // Authenticate before touching the incumbent (Vuln 1): an
                // unauthenticated connect can neither drive the session nor
                // evict the attached human.
                if is_side(&init) {
                    let caps = crate::acp::caps_of_initialize(&init);
                    let requests = connection.side_requests(&caps);
                    tokio::spawn(serve_side(new_reader, write, requests, caps, side_tx.clone()));
                    continue;
                }
                let caps = crate::acp::caps_of_initialize(&init);
                switch_client(&mut connection, &slot, Some(Some(write)), caps).await;
                reader = Some(new_reader);
                connection.on_message(&init).await;
            }
            Some((msg, caps)) = side_answers.recv() => {
                if let Some((kind, id)) = connection.answer_from_side(&msg, &caps).await {
                    if reader.is_some() {
                        connection
                            .notice_closing(
                                format!("{kind} #{id} was answered from another terminal"),
                                vec![id],
                            )
                            .await;
                    }
                }
            }
            line = next_line(&mut reader), if reader.is_some() => {
                let action = match crate::acp::incoming(line) {
                    crate::acp::ClientLine::Message(msg) => on_line(msg, &mut connection).await,
                    crate::acp::ClientLine::Refused(reply) => {
                        crate::acp::send(connection.writer(), &reply).await;
                        ClientAction::Continue
                    }
                    crate::acp::ClientLine::End => ClientAction::Detach,
                };
                match action {
                    ClientAction::Continue => {}
                    ClientAction::Initialize(init) => {
                        let caps = crate::acp::caps_of_initialize(&init);
                        switch_client(&mut connection, &slot, None, caps).await;
                        connection.on_message(&init).await;
                    }
                    ClientAction::Detach => {
                        reader = None;
                        switch_client(&mut connection, &slot, Some(None), detached_caps()).await;
                    }
                    ClientAction::Shutdown => {
                        connection.writer().drained(crate::acp::CLOSE_GRACE).await;
                        break;
                    }
                }
            }
        }
    }
    connection
}

const SIDE_REPLY_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

fn is_side(init: &Value) -> bool {
    init.pointer("/params/clientCapabilities/_meta")
        .and_then(|m| m.get(hotl_wire::ext::META_SIDE))
        .and_then(Value::as_bool)
        == Some(true)
}

async fn serve_side(
    mut lines: Lines,
    mut write: WriteHalf,
    requests: Vec<Vec<u8>>,
    caps: crate::acp::ClientCaps,
    answers: tokio::sync::mpsc::Sender<(Value, crate::acp::ClientCaps)>,
) {
    use tokio::io::AsyncWriteExt as _;
    let ready = json!({
        "jsonrpc": "2.0",
        "method": hotl_wire::ext::SIDE_READY,
        "params": {"parked": requests.len()},
    });
    let mut out = Vec::new();
    for request in &requests {
        out.extend_from_slice(request);
    }
    out.extend_from_slice(ready.to_string().as_bytes());
    out.push(b'\n');
    let sent = tokio::time::timeout(SIDE_REPLY_LIMIT, async {
        write.write_all(&out).await?;
        write.flush().await
    })
    .await;
    if matches!(sent, Ok(Ok(()))) {
        let reply = tokio::time::timeout(SIDE_REPLY_LIMIT, lines.next()).await;
        if let Ok(Ok(hotl_rpc::Line::Message(line))) = reply {
            if let Ok(msg) = serde_json::from_slice::<Value>(&line) {
                let _ = answers.send((msg, caps)).await;
            }
        }
    }
    let _ = tokio::time::timeout(SIDE_REPLY_LIMIT, write.shutdown()).await;
}

async fn shutdown_asked(shutdown: &mut Option<crate::signals::Shutdown>) {
    match shutdown {
        Some(signals) => {
            signals.recv().await;
        }
        None => std::future::pending().await,
    }
}

async fn next_line(reader: &mut Option<Lines>) -> std::io::Result<hotl_rpc::Line> {
    match reader {
        Some(lines) => lines.next().await,
        // Unreachable behind the select guard; never resolve regardless.
        None => std::future::pending().await,
    }
}

async fn on_line(msg: Value, connection: &mut Connection) -> ClientAction {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let writer = connection.writer().clone();
    let session_id = connection.session_id().unwrap_or_default().to_string();
    match msg.get("method").and_then(Value::as_str) {
        Some("initialize") => return ClientAction::Initialize(msg),
        Some(method @ ("session/new" | "session/load" | "_hotl/session/fork")) => {
            crate::acp::reply_err(
                &writer,
                id,
                codes::INVALID_PARAMS,
                &format!(
                    "{method}: this socket hosts the live session `{session_id}` — attach with session/resume"
                ),
            )
            .await;
        }
        Some("session/resume") => {
            let request = msg
                .get("params")
                .cloned()
                .map(serde_json::from_value::<hotl_wire::acp::ResumeSessionRequest>);
            match request {
                Some(Ok(r)) if r.session_id == session_id => {
                    crate::acp::reply_ok(&writer, id, &connection.resume_result()).await;
                    for request in connection.parked_requests() {
                        crate::acp::send_line(&writer, request).await;
                    }
                }
                Some(Ok(r)) => {
                    crate::acp::reply_err(
                        &writer,
                        id,
                        codes::NOT_FOUND,
                        &format!(
                            "unknown session `{}` — this socket hosts `{session_id}`",
                            r.session_id
                        ),
                    )
                    .await;
                }
                _ => {
                    crate::acp::reply_err(
                        &writer,
                        id,
                        codes::INVALID_PARAMS,
                        "session/resume requires params.sessionId and params.cwd",
                    )
                    .await;
                }
            }
        }
        Some("session/close") => {
            crate::acp::reply_ok(&writer, id, &json!({})).await;
            return ClientAction::Detach;
        }
        Some("_hotl/session/stop") => {
            connection.on_message(&msg).await;
            return ClientAction::Shutdown;
        }
        _ => connection.on_message(&msg).await,
    }
    ClientAction::Continue
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_engine::{spawn_session, EngineConfig, EngineEvent};

    use hotl_provider::ScriptedProvider;
    use hotl_store::{Masker, SessionLog};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn an_ambiguous_live_prefix_lists_the_matches() {
        let live = || {
            vec![
                "bg-k3x9q2".to_string(),
                "bg-k3zz01".to_string(),
                "bg-m00000".to_string(),
            ]
        };
        let ambiguous = pick_live("bg-k3", false, live()).unwrap_err();
        assert_eq!(
            ambiguous,
            NotLive::Ambiguous(vec!["bg-k3x9q2".into(), "bg-k3zz01".into()])
        );
        assert_eq!(
            format!("hotl attach: {}", ambiguous.message("bg-k3")),
            "hotl attach: `bg-k3` matches 2 live sessions: bg-k3x9q2, bg-k3zz01 — type more of the id"
        );
        assert_eq!(ambiguous.code(), 2);
        assert_eq!(pick_live("bg-k3x", false, live()), Ok("bg-k3x9q2".into()));
        assert_eq!(
            pick_live("bg-m00000", false, live()),
            Ok("bg-m00000".into())
        );
        assert_eq!(pick_live("bg-m", true, live()), Ok("bg-m".into()));
        let missing = pick_live("zz", false, live()).unwrap_err();
        assert_eq!(missing, NotLive::Missing);
        assert_eq!(missing.code(), 1);
        assert_eq!(
            missing.message("zz"),
            "no live session `zz` (bare `hotl attach` lists them)"
        );
    }

    fn endpoint_id(tag: &str) -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        format!(
            "t-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn scripted_session() -> SessionHandle {
        scripted_session_logged().0
    }

    fn scripted_session_logged() -> (SessionHandle, PathBuf) {
        scripted_session_hooked(None)
    }

    fn scripted_session_hooked(
        hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    ) -> (SessionHandle, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 0).unwrap();
        let log_path = log.path().to_path_buf();
        std::mem::forget(dir);
        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
            ScriptedProvider::text_reply("done in the background"),
        ]));
        let mut deps = hotl_testkit::session_deps(provider, log);
        deps.system = "sys".into();
        deps.config = EngineConfig {
            max_turns: 6,
            ..Default::default()
        };
        deps.hooks = hooks;
        let handle = spawn_session(deps);
        (handle, log_path)
    }

    fn info() -> crate::acp::ServerInfo {
        crate::acp::ServerInfo {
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

    const STORED: &str = "01STOREDSESSIONLOG";

    fn served(id: &str, handle: SessionHandle, ask_expiry: std::time::Duration) -> Served {
        Served {
            session_id: id.into(),
            stored_session_id: STORED.into(),
            name: Some("served by a test".into()),
            info: info(),
            cwd: std::env::temp_dir(),
            effort: None,
            handle,
            prompt: None,
            ask_expiry,
            client_write_timeout: CLIENT_WRITE_TIMEOUT,
            open: None,
        }
    }

    fn start(
        handle: SessionHandle,
        ask_expiry: std::time::Duration,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let id = endpoint_id("serve");
        let listener = bind_run(&id).unwrap();
        let task = tokio::spawn(serve_on(
            listener,
            served(&id, handle, ask_expiry),
            "tok".into(),
        ));
        (id, task)
    }

    struct Client {
        lines: tokio::io::Lines<BufReader<ReadHalf>>,
        write: WriteHalf,
        next_id: u64,
        session: String,
    }

    impl Client {
        async fn connect(id: &str) -> Client {
            let (read, write) = tokio::io::split(hotl_platform::IPC.connect(id).await.unwrap());
            Client {
                lines: BufReader::new(read).lines(),
                write,
                next_id: 0,
                session: id.to_string(),
            }
        }

        async fn send(&mut self, msg: Value) {
            let mut line = msg.to_string();
            line.push('\n');
            self.write.write_all(line.as_bytes()).await.unwrap();
            self.write.flush().await.unwrap();
        }

        async fn request(&mut self, method: &str, params: Value) -> u64 {
            self.next_id += 1;
            let id = self.next_id;
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
                .await;
            id
        }

        async fn next(&mut self) -> Option<Value> {
            let line =
                tokio::time::timeout(std::time::Duration::from_secs(5), self.lines.next_line())
                    .await
                    .expect("message timeout")
                    .ok()
                    .flatten()?;
            Some(serde_json::from_str(&line).expect("json line"))
        }

        async fn until(&mut self, mut found: impl FnMut(&Value) -> bool) -> Value {
            loop {
                let msg = self.next().await.expect("the server hung up");
                if found(&msg) {
                    return msg;
                }
            }
        }

        async fn reply_to(&mut self, id: u64) -> Value {
            self.until(|m| m.get("method").is_none() && m["id"] == json!(id))
                .await
        }

        async fn request_of(&mut self, method: &str) -> Value {
            self.until(|m| m["method"] == method && m.get("id").is_some())
                .await
        }

        async fn initialize(&mut self, token: Option<&str>, caps: Value) -> u64 {
            let mut params = json!({"protocolVersion": 1, "clientCapabilities": caps});
            if let Some(t) = token {
                params["_meta"] = json!({META_SOCKET_TOKEN: t});
            }
            self.request("initialize", params).await
        }

        async fn attach(id: &str, caps: Value) -> Client {
            let mut client = Client::connect(id).await;
            let init = client.initialize(Some("tok"), caps).await;
            let reply = client.reply_to(init).await;
            assert_eq!(reply["result"]["protocolVersion"], 1, "{reply}");
            let session = client.session.clone();
            let resume = client
                .request(
                    "session/resume",
                    json!({"sessionId": session, "cwd": std::env::temp_dir()}),
                )
                .await;
            let reply = client.next().await.expect("the resume reply");
            assert_eq!(
                reply["id"],
                json!(resume),
                "the resume reply comes first: {reply}"
            );
            assert!(reply.get("result").is_some(), "{reply}");
            client
        }

        async fn prompt(&mut self, text: &str) -> u64 {
            let session = self.session.clone();
            self.request(
                "session/prompt",
                json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
            )
            .await
        }

        async fn allow(&mut self, id: &Value) {
            self.send(json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}}))
                .await;
        }

        async fn hung_up(&mut self) -> bool {
            matches!(
                tokio::time::timeout(std::time::Duration::from_secs(5), self.lines.next_line())
                    .await,
                Ok(Ok(None)) | Ok(Err(_))
            )
        }
    }

    fn hotl_caps() -> Value {
        json!({"session": {"notices": {}}, "_meta": {"hotl.dev/extensions": 1}})
    }

    fn log_has(path: &std::path::Path, text: &str) -> bool {
        std::fs::read_to_string(path).is_ok_and(|s| s.contains(text))
    }

    #[hotl_test_macros::test]
    async fn a_peer_we_opened_ourselves_authenticates() {
        let id = endpoint_id("peer");
        let mut listener = hotl_platform::IPC.bind_private(&id).unwrap();
        let connecting = {
            let id = id.clone();
            tokio::spawn(async move { hotl_platform::IPC.connect(&id).await.unwrap() })
        };
        let server_side = listener.accept().await.unwrap();
        let _client = connecting.await.unwrap();
        assert!(hotl_platform::IPC.authenticate_peer(&server_side).is_ok());
        if let Some(p) = hotl_platform::IPC.artifact_path(&id) {
            let _ = std::fs::remove_file(p);
        }
    }

    #[hotl_test_macros::test]
    async fn prompt_round_trip_answers_with_a_stop_reason() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        let prompt = client.prompt("go").await;
        let ask = client.request_of("session/request_permission").await;
        client.allow(&ask["id"]).await;
        let reply = client.reply_to(prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        assert_eq!(
            reply["result"]["_meta"]["hotl.dev/turn"]["outcome"]["text"],
            "done in the background"
        );
    }

    #[hotl_test_macros::test]
    async fn attach_receives_a_parked_ask_as_request_permission() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut first = Client::attach(&id, hotl_caps()).await;
        first.prompt("go").await;
        let asked = first.request_of("session/request_permission").await;
        drop(first);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut second = Client::attach(&id, hotl_caps()).await;
        let announced = second.next().await.expect("the parked call");
        assert_eq!(announced["params"]["update"]["sessionUpdate"], "tool_call");
        let reissued = second.next().await.expect("the parked ask");
        assert_eq!(reissued["method"], "session/request_permission");
        assert_eq!(reissued["id"], asked["id"], "the same parked ask, same id");
        assert_eq!(reissued["params"], asked["params"]);

        second.allow(&reissued["id"]).await;
        let done = second
            .until(|m| m["params"]["update"]["sessionUpdate"] == "usage_update")
            .await;
        assert_eq!(done["params"]["sessionId"], json!(id));
    }

    #[hotl_test_macros::test]
    async fn detached_render_events_are_dropped() {
        let (handle, log_path) = scripted_session_logged();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut first = Client::attach(&id, hotl_caps()).await;
        first.prompt("go").await;
        let ask = first.request_of("session/request_permission").await;
        first.allow(&ask["id"]).await;
        drop(first);

        hotl_platform::testing::wait::until("the turn to finish", || {
            log_has(&log_path, "done in the background")
        })
        .await;
        state_becomes(&id, crate::run_status::RunState::Idle).await;

        let mut second = Client::attach(&id, hotl_caps()).await;
        let quiet = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            second.lines.next_line(),
        )
        .await;
        assert!(
            quiet.is_err(),
            "nothing rendered while detached reaches the next client: {quiet:?}"
        );
    }

    #[hotl_test_macros::test]
    async fn a_bad_byte_from_the_attached_client_does_not_detach_it() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        client.write.write_all(b"\xff\n").await.unwrap();
        client.write.flush().await.unwrap();
        let refused = client.next().await.expect("the client is still attached");
        assert_eq!(
            refused,
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error: the line is not valid JSON"}})
        );
        let asked = client.request("session/new", json!({})).await;
        let reply = client.reply_to(asked).await;
        assert_eq!(
            reply["error"]["code"],
            json!(codes::INVALID_PARAMS),
            "{reply}"
        );
    }

    #[hotl_test_macros::test]
    async fn an_endless_first_line_from_an_unknown_peer_is_dropped() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut peer = Client::connect(&id).await;
        peer.write
            .write_all(&vec![b'x'; 1024 * 1024])
            .await
            .unwrap();
        peer.write.flush().await.unwrap();
        let closed =
            tokio::time::timeout(std::time::Duration::from_secs(15), peer.lines.next_line())
                .await
                .expect("the peer is dropped in time");
        assert!(matches!(closed, Ok(None) | Err(_)), "{closed:?}");
        let mut client = Client::attach(&id, hotl_caps()).await;
        let asked = client.request("session/new", json!({})).await;
        let reply = client.reply_to(asked).await;
        assert!(reply.get("error").is_some(), "{reply}");
    }

    #[hotl_test_macros::test]
    async fn a_second_client_takes_over_and_the_first_is_closed() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut first = Client::attach(&id, hotl_caps()).await;
        let mut second = Client::attach(&id, hotl_caps()).await;
        assert!(
            first.hung_up().await,
            "the first client is closed on takeover"
        );
        let prompt = second.prompt("go").await;
        let ask = second.request_of("session/request_permission").await;
        second.allow(&ask["id"]).await;
        assert_eq!(
            second.reply_to(prompt).await["result"]["stopReason"],
            "end_turn"
        );
    }

    #[hotl_test_macros::test]
    async fn a_wrong_or_missing_token_is_refused_and_keeps_the_incumbent() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut incumbent = Client::attach(&id, hotl_caps()).await;
        let prompt = incumbent.prompt("go").await;
        let ask = incumbent.request_of("session/request_permission").await;

        for token in [Some("WRONG"), None] {
            let mut intruder = Client::connect(&id).await;
            intruder.initialize(token, json!({})).await;
            assert!(
                intruder.hung_up().await,
                "an unauthenticated initialize is closed without a reply ({token:?})"
            );
        }
        let mut wrong_first = Client::connect(&id).await;
        wrong_first.prompt("hijack").await;
        assert!(
            wrong_first.hung_up().await,
            "anything before initialize is refused"
        );

        incumbent.allow(&ask["id"]).await;
        assert_eq!(
            incumbent.reply_to(prompt).await["result"]["stopReason"],
            "end_turn"
        );
    }

    async fn allowed_in_time(client: &mut Client, prompt: u64, ask: &Value) {
        let started = std::time::Instant::now();
        client.allow(&ask["id"]).await;
        let reply =
            tokio::time::timeout(std::time::Duration::from_secs(3), client.reply_to(prompt))
                .await
                .expect("the attached client's reply does not wait out the 5 s handshake limit");
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[hotl_test_macros::test]
    async fn a_silent_connect_does_not_delay_a_permission_reply() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        let prompt = client.prompt("go").await;
        let ask = client.request_of("session/request_permission").await;
        let _silent = Client::connect(&id).await;
        settle().await;
        allowed_in_time(&mut client, prompt, &ask).await;
    }

    #[hotl_test_macros::test]
    async fn nine_silent_connects_leave_the_attached_client_working() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        let prompt = client.prompt("go").await;
        let ask = client.request_of("session/request_permission").await;
        let mut silent = Vec::new();
        for _ in 0..8 {
            silent.push(Client::connect(&id).await);
            settle().await;
        }
        let mut ninth = Client::connect(&id).await;
        let closed = tokio::time::timeout(
            std::time::Duration::from_millis(1000),
            ninth.lines.next_line(),
        )
        .await
        .expect("the ninth connect is closed at once");
        assert!(matches!(closed, Ok(None) | Err(_)), "{closed:?}");
        allowed_in_time(&mut client, prompt, &ask).await;
        for mut peer in silent {
            assert!(
                peer.hung_up().await,
                "a silent connect is dropped after 5 s"
            );
        }
    }

    #[hotl_test_macros::test]
    async fn the_socket_hosts_one_live_session() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::connect(&id).await;
        let init = client.initialize(Some("tok"), hotl_caps()).await;
        client.reply_to(init).await;
        let other = client
            .request(
                "session/resume",
                json!({"sessionId": "elsewhere", "cwd": std::env::temp_dir()}),
            )
            .await;
        assert_eq!(client.reply_to(other).await["error"]["code"], -32002);
        let new = client
            .request(
                "session/new",
                json!({"cwd": std::env::temp_dir(), "mcpServers": []}),
            )
            .await;
        assert_eq!(client.reply_to(new).await["error"]["code"], -32602);
        let resume = client
            .request(
                "session/resume",
                json!({"sessionId": id, "cwd": std::env::temp_dir()}),
            )
            .await;
        let reply = client.reply_to(resume).await;
        assert_eq!(reply["result"]["modes"]["currentModeId"], "ask", "{reply}");
    }

    #[hotl_test_macros::test]
    async fn session_close_detaches_and_the_session_lives_on() {
        let (id, task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        let close = client
            .request("session/close", json!({"sessionId": id}))
            .await;
        assert!(client.reply_to(close).await.get("result").is_some());
        assert!(client.hung_up().await);
        assert!(!task.is_finished());
        let mut again = Client::attach(&id, hotl_caps()).await;
        let prompt = again.prompt("go").await;
        let ask = again.request_of("session/request_permission").await;
        again.allow(&ask["id"]).await;
        assert_eq!(
            again.reply_to(prompt).await["result"]["stopReason"],
            "end_turn"
        );
    }

    #[hotl_test_macros::test]
    async fn stop_ends_the_session() {
        let (id, task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        let stop = client.request("_hotl/session/stop", json!({})).await;
        assert_eq!(client.reply_to(stop).await["result"]["ok"], true);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the server exits on stop")
            .unwrap();
        assert!(client.hung_up().await);
    }

    #[hotl_test_macros::test]
    async fn the_stop_reply_is_written_before_the_server_process_ends() {
        let id = endpoint_id("stopw");
        let handle = scripted_session();
        let (bound_tx, bound_rx) = std::sync::mpsc::channel();
        let server_id = id.clone();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let listener = bind_run(&server_id).unwrap();
                bound_tx.send(()).unwrap();
                serve_on(
                    listener,
                    served(&server_id, handle, std::time::Duration::ZERO),
                    "tok".into(),
                )
                .await;
            });
        });
        bound_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the server bound its socket");
        let mut client = Client::attach(&id, hotl_caps()).await;
        let stop = client.request("_hotl/session/stop", json!({})).await;
        assert_eq!(client.reply_to(stop).await["result"]["ok"], true);
        assert!(client.hung_up().await);
        tokio::task::spawn_blocking(move || server.join())
            .await
            .unwrap()
            .unwrap();
    }

    #[hotl_test_macros::test]
    async fn a_stopped_background_session_runs_a_slow_session_end_hook() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ended");
        let (handle, _) = scripted_session_hooked(Some(
            crate::acp::tests::serve_tests::slow_session_end(&marker),
        ));
        let (id, task) = start(handle, std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        let stop = client.request("_hotl/session/stop", json!({})).await;
        assert_eq!(client.reply_to(stop).await["result"]["ok"], true);
        tokio::time::timeout(std::time::Duration::from_secs(30), task)
            .await
            .expect("the server exits on stop")
            .unwrap();
        assert!(
            marker.exists(),
            "the session end hook finished before the server returned"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sigterm_removes_the_socket_token_and_status_files() {
        if !crate::testsupport::runs_in_its_own_process(
            module_path!(),
            "sigterm_removes_the_socket_token_and_status_files",
        ) {
            return;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let id = endpoint_id("term");
        let socket = hotl_platform::IPC
            .artifact_path(&id)
            .expect("a unix socket is a file");
        let token = token_path(&id);
        let status = crate::run_status::status_path(&id);
        let code = runtime.block_on(async {
            let server = tokio::spawn(serve(served(
                &id,
                scripted_session(),
                std::time::Duration::ZERO,
            )));
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !(socket.exists() && token.exists() && status.exists()) {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the server comes up");
            unsafe {
                libc::kill(libc::getpid(), libc::SIGTERM);
            }
            tokio::time::timeout(std::time::Duration::from_secs(30), server)
                .await
                .expect("the server returns on SIGTERM")
                .unwrap()
        });
        assert_eq!(code, 0);
        assert!(!socket.exists(), "the socket is gone");
        assert!(!token.exists(), "the token file is gone");
        assert!(!status.exists(), "the status file is gone");
    }

    #[hotl_test_macros::test]
    async fn a_parked_ask_expires_and_is_denied() {
        let (handle, log_path) = scripted_session_logged();
        let (id, _task) = start(handle, std::time::Duration::from_millis(200));
        let mut client = Client::attach(&id, hotl_caps()).await;
        let prompt = client.prompt("go").await;
        let asked = client.request_of("session/request_permission").await;
        let notice = client
            .until(|m| m["params"]["update"]["sessionUpdate"] == "notice")
            .await;
        assert!(
            notice["params"]["update"]["title"]
                .as_str()
                .unwrap_or("")
                .contains("expired"),
            "{notice}"
        );
        assert_eq!(
            notice["params"]["update"]["_meta"][hotl_wire::ext::META_CLOSED],
            json!([asked["id"]]),
            "{notice}"
        );
        assert_eq!(
            client.reply_to(prompt).await["result"]["stopReason"],
            "end_turn"
        );
        let resolutions: Vec<bool> = std::fs::read_to_string(&log_path)
            .expect("read log")
            .lines()
            .filter_map(|l| serde_json::from_str::<hotl_types::Entry>(l).ok())
            .filter_map(|e| match e.payload {
                hotl_types::EntryPayload::AskResolved { allowed, .. } => Some(allowed),
                _ => None,
            })
            .collect();
        assert_eq!(
            resolutions,
            vec![false],
            "the expiry is recorded as a denial"
        );
    }

    fn injected() -> (SessionHandle, tokio::sync::mpsc::Sender<EngineEvent>) {
        let mut handle = scripted_session();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        handle.events = rx;
        (handle, tx)
    }

    #[hotl_test_macros::test]
    async fn a_question_parks_and_is_re_issued_on_attach() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::from_secs(3600));
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        events
            .send(EngineEvent::Question {
                id: "q1".into(),
                question: hotl_types::Question {
                    header: "Approve".into(),
                    prompt: "Ship it?".into(),
                    options: vec![
                        hotl_types::QuestionOption {
                            label: "ship".into(),
                            description: None,
                        },
                        hotl_types::QuestionOption {
                            label: "redo".into(),
                            description: None,
                        },
                    ],
                    multi: false,
                },
                reply: reply_tx,
            })
            .await
            .unwrap();
        state_becomes(&id, crate::run_status::RunState::Waiting).await;

        let mut client = Client::attach(
            &id,
            json!({"elicitation": {"form": {}}, "_meta": {"hotl.dev/extensions": 1}}),
        )
        .await;
        let asked = client.next().await.expect("the parked question");
        assert_eq!(asked["method"], "elicitation/create", "{asked}");
        assert_eq!(asked["params"]["message"], "Approve: Ship it?");
        client
            .send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"action": "accept", "content": {"answer": "ship"}}}))
            .await;
        assert_eq!(
            reply_rx.await.unwrap(),
            hotl_types::QuestionAnswer::Selected(vec!["ship".into()])
        );
    }

    #[hotl_test_macros::test]
    async fn an_egress_ask_parks_and_a_malformed_reply_denies() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let (allow_tx, allow_rx) = tokio::sync::oneshot::channel();
        events
            .send(EngineEvent::EgressAsk {
                host: "registry.npmjs.org".into(),
                reply: allow_tx,
            })
            .await
            .unwrap();
        state_becomes(&id, crate::run_status::RunState::Waiting).await;
        let mut client = Client::attach(&id, hotl_caps()).await;
        let asked = client.request_of("session/request_permission").await;
        assert_eq!(
            asked["params"]["toolCall"]["_meta"]["hotl.dev/egress"]["host"],
            "registry.npmjs.org"
        );
        client.allow(&asked["id"]).await;
        assert_eq!(
            allow_rx.await.unwrap(),
            hotl_tools::net::EgressDecision::Allow
        );

        let (deny_tx, deny_rx) = tokio::sync::oneshot::channel();
        events
            .send(EngineEvent::EgressAsk {
                host: "evil.example".into(),
                reply: deny_tx,
            })
            .await
            .unwrap();
        let asked = client.request_of("session/request_permission").await;
        client
            .send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"allow": true}}))
            .await;
        assert_eq!(
            deny_rx.await.unwrap(),
            hotl_tools::net::EgressDecision::NoAnswer
        );
    }

    #[hotl_test_macros::test]
    async fn an_egress_ask_is_announced_before_the_request_and_settled_after_it() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut client = Client::attach(&id, plain_caps()).await;
        for (option, status, decision) in [
            ("allow", "completed", hotl_tools::net::EgressDecision::Allow),
            ("deny", "failed", hotl_tools::net::EgressDecision::Deny),
        ] {
            let rx = inject_egress(&events).await;
            let announced = client
                .until(|m| m["params"]["update"]["sessionUpdate"] == "tool_call")
                .await;
            let call = announced["params"]["update"]["toolCallId"].clone();
            assert_eq!(announced["params"]["update"]["status"], "pending");
            assert_eq!(announced["params"]["update"]["kind"], "fetch");
            let asked = client.next().await.expect("the egress request");
            assert_eq!(asked["method"], "session/request_permission", "{asked}");
            assert_eq!(asked["params"]["toolCall"]["toolCallId"], call);
            client
                .send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"outcome": {"outcome": "selected", "optionId": option}}}))
                .await;
            assert_eq!(rx.await.unwrap(), decision);
            let settled = client
                .until(|m| m["params"]["update"]["toolCallId"] == call)
                .await;
            assert_eq!(
                settled["params"]["update"]["sessionUpdate"], "tool_call_update",
                "{settled}"
            );
            assert_eq!(settled["params"]["update"]["status"], status, "{settled}");
        }
    }

    fn plain_caps() -> Value {
        json!({})
    }

    async fn inject_ask(
        events: &tokio::sync::mpsc::Sender<EngineEvent>,
    ) -> tokio::sync::oneshot::Receiver<hotl_engine::AskReply> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        events
            .send(EngineEvent::Ask {
                summary: "bash: rm -rf build".into(),
                protected_why: Some("touches the build dir".into()),
                call_id: "c1".into(),
                tool: "bash".into(),
                input: json!({"command": "rm -rf build"}),
                origin: hotl_engine::AskOrigin::Tool,
                session_grant: None,
                reply,
            })
            .await
            .unwrap();
        rx
    }

    async fn inject_question(
        events: &tokio::sync::mpsc::Sender<EngineEvent>,
    ) -> tokio::sync::oneshot::Receiver<hotl_types::QuestionAnswer> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        events
            .send(EngineEvent::Question {
                id: "q".into(),
                question: hotl_types::Question {
                    header: "Ship".into(),
                    prompt: "now?".into(),
                    options: vec![hotl_types::QuestionOption {
                        label: "yes".into(),
                        description: None,
                    }],
                    multi: false,
                },
                reply,
            })
            .await
            .unwrap();
        rx
    }

    async fn inject_egress(
        events: &tokio::sync::mpsc::Sender<EngineEvent>,
    ) -> tokio::sync::oneshot::Receiver<hotl_tools::net::EgressDecision> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        events
            .send(EngineEvent::EgressAsk {
                host: "example.com".into(),
                reply,
            })
            .await
            .unwrap();
        rx
    }

    async fn settle() {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    async fn parked_count_reaches(id: &str, want: u64) -> (Client, Vec<Value>, Value) {
        tokio::time::timeout(hotl_platform::testing::wait::LIMIT, async {
            loop {
                let (client, items, ready) = side(id).await;
                if ready["params"]["parked"] == want {
                    return (client, items, ready);
                }
                drop(client);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{want} items never parked"))
    }

    async fn drained(client: &mut Client) -> Vec<Value> {
        let mut got = Vec::new();
        while let Ok(Ok(Some(line))) = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            client.lines.next_line(),
        )
        .await
        {
            got.push(serde_json::from_str(&line).unwrap());
        }
        got
    }

    #[hotl_test_macros::test]
    async fn a_plain_client_resumes_to_standard_requests_only() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let _ask = inject_ask(&events).await;
        let _question = inject_question(&events).await;
        let _egress = inject_egress(&events).await;
        drop(parked_count_reaches(&id, 3).await);

        let mut plain = Client::attach(&id, plain_caps()).await;
        let got = drained(&mut plain).await;
        let text = serde_json::to_string(&got).unwrap();
        assert!(!text.contains("hotl.dev/"), "{text}");
        assert!(
            got.iter().all(|m| m["method"] == "session/request_permission"
                || m["params"]["update"]["sessionUpdate"] == "tool_call"),
            "only the two permission requests and their calls, nothing the client did not offer: {text}"
        );
        assert_eq!(got.len(), 4, "{text}");
        drop(plain);
        settle().await;

        let mut hotl = Client::attach(
            &id,
            json!({"elicitation": {"form": {}}, "_meta": {"hotl.dev/extensions": 1}}),
        )
        .await;
        let got = drained(&mut hotl).await;
        let requests: Vec<&Value> = got.iter().filter(|m| m.get("id").is_some()).collect();
        let methods: Vec<&str> = requests
            .iter()
            .filter_map(|m| m["method"].as_str())
            .collect();
        assert_eq!(
            methods,
            [
                "session/request_permission",
                "elicitation/create",
                "session/request_permission"
            ],
            "the question stayed parked for a client that can answer it"
        );
        assert_eq!(
            requests[0]["params"]["toolCall"]["_meta"]["hotl.dev/ask"]["summary"],
            "bash: rm -rf build"
        );
        assert_eq!(
            requests[2]["params"]["toolCall"]["_meta"]["hotl.dev/egress"]["host"],
            "example.com"
        );
    }

    #[hotl_test_macros::test]
    async fn a_question_raised_after_a_plain_client_left_still_parks() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        drop(Client::attach(&id, plain_caps()).await);
        settle().await;
        let mut answer = inject_question(&events).await;
        state_becomes(&id, crate::run_status::RunState::Waiting).await;
        assert!(answer.try_recv().is_err(), "parked, not answered by nobody");
        let mut hotl = Client::attach(
            &id,
            json!({"elicitation": {"form": {}}, "_meta": {"hotl.dev/extensions": 1}}),
        )
        .await;
        let asked = hotl.next().await.expect("the parked question");
        assert_eq!(asked["method"], "elicitation/create", "{asked}");
    }

    #[hotl_test_macros::test]
    async fn an_egress_raised_after_a_plain_client_left_is_still_an_egress() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        drop(Client::attach(&id, plain_caps()).await);
        settle().await;
        let _egress = inject_egress(&events).await;
        state_becomes(&id, crate::run_status::RunState::Waiting).await;
        let mut hotl = Client::attach(&id, hotl_caps()).await;
        let asked = hotl.request_of("session/request_permission").await;
        assert!(
            matches!(
                hotl_tui::client::decode(&asked),
                Some(hotl_tui::client::ServerMsg::EgressRequest { .. })
            ),
            "{asked}"
        );
    }

    #[hotl_test_macros::test]
    async fn an_ask_raised_before_resume_is_sent_once() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut client = Client::connect(&id).await;
        let init = client.initialize(Some("tok"), hotl_caps()).await;
        client.reply_to(init).await;
        let _ask = inject_ask(&events).await;
        state_becomes(&id, crate::run_status::RunState::Waiting).await;
        client
            .request(
                "session/resume",
                json!({"sessionId": id, "cwd": std::env::temp_dir()}),
            )
            .await;
        let got = drained(&mut client).await;
        let asks = got
            .iter()
            .filter(|m| m["method"] == "session/request_permission")
            .count();
        assert_eq!(asks, 1, "{got:?}");
    }

    #[hotl_test_macros::test]
    async fn a_second_resume_resends_nothing_and_a_new_initialize_starts_over() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let _ask = inject_ask(&events).await;
        state_becomes(&id, crate::run_status::RunState::Waiting).await;
        let mut client = Client::attach(&id, hotl_caps()).await;
        assert_eq!(
            drained(&mut client).await.len(),
            2,
            "the parked ask and its call, once"
        );
        let resume = json!({"sessionId": id, "cwd": std::env::temp_dir()});
        client.request("session/resume", resume.clone()).await;
        let again = drained(&mut client).await;
        assert_eq!(again.len(), 1, "only the resume reply: {again:?}");

        let init = client.initialize(Some("tok"), plain_caps()).await;
        client.reply_to(init).await;
        client.request("session/resume", resume).await;
        let fresh = drained(&mut client).await;
        let asks: Vec<&Value> = fresh
            .iter()
            .filter(|m| m["method"] == "session/request_permission")
            .collect();
        assert_eq!(asks.len(), 1, "{fresh:?}");
        assert!(
            !serde_json::to_string(&asks).unwrap().contains("hotl.dev/"),
            "rebuilt for the caps of the new initialize"
        );
    }

    #[hotl_test_macros::test]
    async fn the_next_client_never_gets_replies_owed_to_the_last_one() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut first = Client::attach(&id, hotl_caps()).await;
        let prompt = first.prompt("go").await;
        first.request_of("session/request_permission").await;
        drop(first);
        settle().await;
        let mut second = Client::attach(&id, hotl_caps()).await;
        let ask = second.request_of("session/request_permission").await;
        second.allow(&ask["id"]).await;
        let mut got = Vec::new();
        loop {
            let msg = second.next().await.expect("the server hung up");
            let done = msg["params"]["update"]["sessionUpdate"] == "usage_update";
            got.push(msg);
            if done {
                break;
            }
        }
        state_becomes(&id, crate::run_status::RunState::Idle).await;
        got.extend(drained(&mut second).await);
        assert!(
            got.iter()
                .all(|m| m.get("method").is_some() || m["id"] != json!(prompt)),
            "{got:?}"
        );
    }

    #[hotl_test_macros::test]
    async fn a_parked_ask_is_announced_again_before_it_is_re_sent() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let _ask = inject_ask(&events).await;
        let _egress = inject_egress(&events).await;
        drop(parked_count_reaches(&id, 2).await);
        let mut plain = Client::attach(&id, plain_caps()).await;
        let got = drained(&mut plain).await;
        let shape: Vec<(String, String)> = got
            .iter()
            .map(|m| {
                let call = m["params"]["update"]["toolCallId"]
                    .as_str()
                    .or(m["params"]["toolCall"]["toolCallId"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let kind = m["params"]["update"]["sessionUpdate"]
                    .as_str()
                    .or(m["method"].as_str())
                    .unwrap_or_default()
                    .to_string();
                (kind, call)
            })
            .collect();
        let egress = shape[3].1.clone();
        assert!(egress.starts_with("egress-"), "{shape:?}");
        assert_eq!(
            shape,
            [
                ("tool_call".to_string(), "c1".to_string()),
                ("session/request_permission".to_string(), "c1".to_string()),
                ("tool_call".to_string(), egress.clone()),
                ("session/request_permission".to_string(), egress),
            ],
            "{got:?}"
        );
        assert_eq!(got[0]["params"]["update"]["status"], "pending");
        assert_eq!(got[2]["params"]["update"]["kind"], "fetch");
    }

    #[hotl_test_macros::test]
    async fn a_settle_reaches_only_the_client_the_ask_was_shown_to() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::from_millis(300));
        let mut first = Client::attach(&id, plain_caps()).await;
        let expired = inject_egress(&events).await;
        first.request_of("session/request_permission").await;
        drop(first);
        settle().await;
        let mut second = Client::connect(&id).await;
        let init = second.initialize(Some("tok"), plain_caps()).await;
        second.reply_to(init).await;
        assert_eq!(
            expired.await.unwrap(),
            hotl_tools::net::EgressDecision::NoAnswer
        );
        let got = drained(&mut second).await;
        assert!(got.is_empty(), "a settle for a call it never saw: {got:?}");

        let answered = inject_egress(&events).await;
        second
            .request(
                "session/resume",
                json!({"sessionId": id, "cwd": std::env::temp_dir()}),
            )
            .await;
        let asked = second.request_of("session/request_permission").await;
        let call = asked["params"]["toolCall"]["toolCallId"].clone();
        second.allow(&asked["id"]).await;
        assert_eq!(
            answered.await.unwrap(),
            hotl_tools::net::EgressDecision::Allow
        );
        let settled = second
            .until(|m| {
                m["params"]["update"]["toolCallId"] == call
                    && m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            })
            .await;
        assert_eq!(settled["params"]["update"]["status"], "completed");
    }

    #[hotl_test_macros::test]
    async fn an_egress_ask_the_engine_abandons_settles_its_call_as_failed() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut client = Client::attach(&id, plain_caps()).await;
        let abandoned = inject_egress(&events).await;
        let asked = client.request_of("session/request_permission").await;
        let call = asked["params"]["toolCall"]["toolCallId"].clone();
        drop(abandoned);
        let settled = client
            .until(|m| {
                m["params"]["update"]["toolCallId"] == call
                    && m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            })
            .await;
        assert_eq!(settled["params"]["update"]["status"], "failed", "{settled}");
    }

    #[hotl_test_macros::test]
    async fn a_new_initialize_on_the_same_connection_keeps_the_prompt_reply_it_is_owed() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        let mut client = Client::attach(&id, hotl_caps()).await;
        let prompt = client.prompt("go").await;
        client.request_of("session/request_permission").await;
        let init = client.initialize(Some("tok"), hotl_caps()).await;
        client.reply_to(init).await;
        client
            .request(
                "session/resume",
                json!({"sessionId": id, "cwd": std::env::temp_dir()}),
            )
            .await;
        let ask = client.request_of("session/request_permission").await;
        client.allow(&ask["id"]).await;
        assert_eq!(
            client.reply_to(prompt).await["result"]["stopReason"],
            "end_turn"
        );
    }

    fn start_with_write_stall(
        handle: SessionHandle,
        stall: std::time::Duration,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let id = endpoint_id("stall");
        let listener = hotl_platform::IPC.bind_private(&id).unwrap();
        let mut served = served(&id, handle, std::time::Duration::ZERO);
        served.client_write_timeout = stall;
        let task = tokio::spawn(serve_on(listener, served, "tok".into()));
        (id, task)
    }

    #[hotl_test_macros::test]
    async fn a_client_that_stops_reading_is_dropped_and_takeover_and_stop_proceed() {
        let (handle, events) = injected();
        let (id, task) = start_with_write_stall(handle, std::time::Duration::from_millis(300));
        let mut stalled = Client::attach(&id, hotl_caps()).await;
        let flooding = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flood = {
            let flooding = Arc::clone(&flooding);
            let events = events.clone();
            tokio::spawn(async move {
                let chunk = "x".repeat(64 * 1024);
                while flooding.load(std::sync::atomic::Ordering::SeqCst) {
                    if events
                        .send(EngineEvent::TextDelta(chunk.clone()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let mut next = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut next = Client::connect(&id).await;
            let init = next.initialize(Some("tok"), hotl_caps()).await;
            next.reply_to(init).await;
            next
        })
        .await
        .expect("takeover waits behind the stalled client's write");
        flooding.store(false, std::sync::atomic::Ordering::SeqCst);
        let asking = tokio::spawn(async move {
            flood.await.unwrap();
            Some(inject_ask(&events).await)
        });
        let asked = next.request_of("session/request_permission").await;
        assert_eq!(asked["params"]["toolCall"]["toolCallId"], "c1");
        let _answer = asking.await.unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "the stalled client was never closed"
            );
            match tokio::time::timeout(std::time::Duration::from_secs(5), stalled.lines.next_line())
                .await
            {
                Ok(Ok(Some(_))) => continue,
                Ok(Ok(None)) | Ok(Err(_)) => break,
                Err(_) => panic!("the stalled client is still open"),
            }
        }

        let stop = next.request("_hotl/session/stop", json!({})).await;
        assert_eq!(next.reply_to(stop).await["result"]["ok"], true);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the server exits on stop")
            .unwrap();
    }

    #[hotl_test_macros::test]
    async fn a_lone_client_that_stops_reading_is_detached_and_its_ask_stays_parked() {
        let (handle, events) = injected();
        let (id, _task) = start_with_write_stall(handle, std::time::Duration::from_millis(300));
        let mut stalled = Client::attach(&id, hotl_caps()).await;
        let mut answer = inject_ask(&events).await;
        let chunk = "x".repeat(64 * 1024);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            for _ in 0..(crate::acp::STREAM_QUEUE_LINES + 96) {
                events
                    .send(EngineEvent::TextDelta(chunk.clone()))
                    .await
                    .unwrap();
            }
        })
        .await
        .expect("the drain waits behind the stalled client's write");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "the stalled client was never closed"
            );
            match tokio::time::timeout(std::time::Duration::from_secs(5), stalled.lines.next_line())
                .await
            {
                Ok(Ok(Some(_))) => continue,
                Ok(Ok(None)) | Ok(Err(_)) => break,
                Err(_) => panic!("the stalled client is still open"),
            }
        }
        assert!(answer.try_recv().is_err(), "the ask stays parked");
        let mut next = Client::attach(&id, hotl_caps()).await;
        let asked = next.request_of("session/request_permission").await;
        next.allow(&asked["id"]).await;
        assert_eq!(answer.await.unwrap(), hotl_engine::AskReply::Allow);
    }

    #[hotl_test_macros::test]
    async fn approve_sees_a_question_first_sent_as_a_hotl_request() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut ext_only = Client::attach(&id, json!({"_meta": {"hotl.dev/extensions": 1}})).await;
        let _answer = inject_question(&events).await;
        let first = ext_only.next().await.expect("the question");
        assert_eq!(first["method"], "_hotl/session/request_question");
        drop(ext_only);
        settle().await;

        let (_side_client, items, ready) = side(&id).await;
        assert_eq!(ready["params"]["parked"], 1, "{ready}");
        assert!(
            matches!(
                hotl_tui::client::decode(&items[0]),
                Some(hotl_tui::client::ServerMsg::QuestionRequest { .. })
            ),
            "{items:?}"
        );
    }

    #[hotl_test_macros::test]
    async fn the_attach_client_opens_with_the_token_and_is_closed_without_it() {
        let (id, _task) = start(scripted_session(), std::time::Duration::ZERO);
        for (token, attached) in [("tok", true), ("WRONG", false)] {
            let (read, write) = tokio::io::split(hotl_platform::IPC.connect(&id).await.unwrap());
            let mut client = hotl_tui::client::AcpClient::new(write);
            let mut lines = crate::attach::line_reader(read);
            let opened = crate::attach::open(&mut client, &mut lines, &id, token).await;
            match opened {
                crate::attach::Opened::Attached => assert!(attached, "{token}"),
                crate::attach::Opened::Closed => assert!(!attached, "{token}"),
                crate::attach::Opened::Refused(e) => panic!("{token}: {e}"),
            }
        }
    }

    fn side_caps() -> Value {
        json!({
            "session": {"notices": {}},
            "elicitation": {"form": {}},
            "_meta": {"hotl.dev/extensions": 1, "hotl.dev/side": true},
        })
    }

    async fn side(id: &str) -> (Client, Vec<Value>, Value) {
        let mut client = Client::connect(id).await;
        client.initialize(Some("tok"), side_caps()).await;
        let mut items = Vec::new();
        loop {
            let msg = client.next().await.expect("the side connection hung up");
            if msg["method"] == hotl_wire::ext::SIDE_READY {
                return (client, items, msg);
            }
            items.push(msg);
        }
    }

    #[hotl_test_macros::test]
    async fn a_side_connection_does_not_replace_the_attached_client() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut first = Client::attach(&id, hotl_caps()).await;
        let (mut side_client, items, _) = side(&id).await;
        assert!(items.is_empty(), "{items:?}");
        assert!(side_client.hung_up().await, "the side connection is closed");
        let _ask = inject_ask(&events).await;
        let asked = first.request_of("session/request_permission").await;
        assert_eq!(asked["params"]["toolCall"]["toolCallId"], "c1", "{asked}");
    }

    #[hotl_test_macros::test]
    async fn a_side_connection_lists_parked_items_then_ready() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let _ask = inject_ask(&events).await;
        let _question = inject_question(&events).await;
        let _egress = inject_egress(&events).await;
        let (mut side_client, items, ready) = parked_count_reaches(&id, 3).await;
        let methods: Vec<&str> = items
            .iter()
            .map(|m| m["method"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            methods,
            [
                "session/request_permission",
                "elicitation/create",
                "session/request_permission"
            ],
            "{items:?}"
        );
        assert_eq!(
            items[2]["params"]["toolCall"]["_meta"]["hotl.dev/egress"]["host"],
            "example.com"
        );
        assert_eq!(ready["params"]["parked"], 3, "{ready}");
        assert!(side_client.hung_up().await, "closed after the reply limit");

        let mut attached = Client::attach(&id, hotl_caps()).await;
        let got = drained(&mut attached).await;
        let requests = got.iter().filter(|m| m.get("id").is_some()).count();
        assert_eq!(requests, 3, "still parked for the next client: {got:?}");
    }

    #[hotl_test_macros::test]
    async fn a_side_answer_resolves_the_ask_and_notifies_the_attached_client() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut first = Client::attach(&id, hotl_caps()).await;
        let answer = inject_ask(&events).await;
        let asked = first.request_of("session/request_permission").await;
        let (mut side_client, items, _) = side(&id).await;
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["id"], asked["id"]);
        side_client.allow(&asked["id"]).await;
        assert!(side_client.hung_up().await);
        assert_eq!(answer.await.unwrap(), hotl_engine::AskReply::Allow);
        let want = format!(
            "ask #{} was answered from another terminal",
            asked["id"].as_u64().unwrap()
        );
        let notice = first.until(|m| m.to_string().contains(&want)).await;
        assert_eq!(notice["method"], "session/update", "{notice}");
        assert_eq!(
            notice["params"]["update"]["_meta"][hotl_wire::ext::META_CLOSED],
            json!([asked["id"]]),
            "{notice}"
        );
    }

    #[hotl_test_macros::test]
    async fn a_side_answer_to_a_question_is_read_the_way_the_side_was_sent_it() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut ext_only = Client::attach(
            &id,
            json!({"session": {"notices": {}}, "_meta": {"hotl.dev/extensions": 1}}),
        )
        .await;
        let answer = inject_question(&events).await;
        let first = ext_only.request_of("_hotl/session/request_question").await;
        let (mut side_client, items, _) = side(&id).await;
        assert_eq!(items[0]["method"], "elicitation/create", "{items:?}");
        side_client
            .send(json!({"jsonrpc": "2.0", "id": items[0]["id"], "result": {"action": "accept", "content": {"answer": "yes"}}}))
            .await;
        assert_eq!(
            answer.await.unwrap(),
            hotl_types::QuestionAnswer::Selected(vec!["yes".into()])
        );
        let want = format!(
            "question #{} was answered from another terminal",
            first["id"].as_u64().unwrap()
        );
        ext_only.until(|m| m.to_string().contains(&want)).await;
    }

    #[hotl_test_macros::test]
    async fn the_attached_clients_late_reply_to_an_answered_ask_is_ignored() {
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        let mut first = Client::attach(&id, hotl_caps()).await;
        let answer = inject_ask(&events).await;
        let asked = first.request_of("session/request_permission").await;
        let (mut side_client, _, _) = side(&id).await;
        side_client
            .send(json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"outcome": {"outcome": "selected", "optionId": "deny"}}}))
            .await;
        assert!(side_client.hung_up().await);
        assert!(matches!(
            answer.await.unwrap(),
            hotl_engine::AskReply::Deny { .. }
        ));
        first.allow(&asked["id"]).await;
        let next = inject_ask(&events).await;
        let again = first.request_of("session/request_permission").await;
        assert_ne!(again["id"], asked["id"]);
        first.allow(&again["id"]).await;
        assert_eq!(next.await.unwrap(), hotl_engine::AskReply::Allow);
    }

    fn status_text(id: &str) -> Option<String> {
        std::fs::read_to_string(crate::run_status::status_path(id)).ok()
    }

    async fn state_becomes(id: &str, want: crate::run_status::RunState) {
        hotl_platform::testing::wait::until(&format!("the status to read {want:?}"), || {
            status_text(id)
                .and_then(|t| serde_json::from_str::<crate::run_status::RunStatus>(&t).ok())
                .map(|s| s.state)
                == Some(want)
        })
        .await;
    }

    fn turn_done() -> EngineEvent {
        EngineEvent::TurnDone {
            outcome: hotl_engine::Outcome::Done { text: "ok".into() },
            usage: hotl_types::TokenUsage::default(),
            mispredictions: 0,
        }
    }

    #[hotl_test_macros::test]
    async fn a_served_session_writes_its_status_and_removes_it_on_stop() {
        use crate::run_status::{RunState, RunStatus};
        let (id, task) = start(scripted_session(), std::time::Duration::ZERO);
        state_becomes(&id, RunState::Idle).await;
        let text = status_text(&id).expect("the status file");
        let status: RunStatus = serde_json::from_str(&text).unwrap();
        assert_eq!(status.run_id, id);
        assert_eq!(status.session_id, STORED);
        assert_eq!(status.pid, std::process::id());
        assert_eq!(status.cwd, std::env::temp_dir());
        assert_eq!(status.name.as_deref(), Some("served by a test"));
        assert_eq!(status.version, env!("CARGO_PKG_VERSION"));
        assert!(status.started_at_ms > 0);
        let keys: Vec<String> = serde_json::from_str::<serde_json::Map<String, Value>>(&text)
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            keys.len(),
            8,
            "nothing beyond the eight status fields: {text}"
        );
        assert!(!text.contains("\"tok\""), "{text}");

        let mut client = Client::attach(&id, hotl_caps()).await;
        let stop = client.request("_hotl/session/stop", json!({})).await;
        assert_eq!(client.reply_to(stop).await["result"]["ok"], true);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the server exits on stop")
            .unwrap();
        assert!(!crate::run_status::status_path(&id).exists());
    }

    #[hotl_test_macros::test]
    async fn status_follows_the_turn() {
        use crate::run_status::RunState;
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        state_becomes(&id, RunState::Idle).await;
        events
            .send(EngineEvent::TurnStarted { tags: Vec::new() })
            .await
            .unwrap();
        state_becomes(&id, RunState::Running).await;
        events.send(turn_done()).await.unwrap();
        state_becomes(&id, RunState::Idle).await;
    }

    #[hotl_test_macros::test]
    async fn a_parked_ask_reads_as_waiting_until_answered() {
        use crate::run_status::RunState;
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        events
            .send(EngineEvent::TurnStarted { tags: Vec::new() })
            .await
            .unwrap();
        let answer = inject_ask(&events).await;
        state_becomes(&id, RunState::Waiting).await;
        let mut client = Client::attach(&id, hotl_caps()).await;
        let asked = client.request_of("session/request_permission").await;
        client.allow(&asked["id"]).await;
        assert_eq!(answer.await.unwrap(), hotl_engine::AskReply::Allow);
        state_becomes(&id, RunState::Running).await;
    }

    #[hotl_test_macros::test]
    async fn an_ask_the_engine_abandons_stops_reading_as_waiting() {
        use crate::run_status::RunState;
        let (handle, events) = injected();
        let (id, _task) = start(handle, std::time::Duration::ZERO);
        events
            .send(EngineEvent::TurnStarted { tags: Vec::new() })
            .await
            .unwrap();
        let abandoned = inject_ask(&events).await;
        state_becomes(&id, RunState::Waiting).await;
        drop(abandoned);
        events.send(turn_done()).await.unwrap();
        state_becomes(&id, RunState::Idle).await;
    }

    #[hotl_test_macros::test]
    async fn a_stale_file_is_not_listed() {
        use crate::run_status::{RunState, RunStatus};
        let stale = endpoint_id("stale");
        crate::run_status::write(&RunStatus {
            run_id: stale.clone(),
            session_id: STORED.into(),
            pid: 1,
            cwd: std::env::temp_dir(),
            name: None,
            version: "0.0.0".into(),
            started_at_ms: 1,
            state: RunState::Running,
        })
        .unwrap();
        let (live, _task) = start(scripted_session(), std::time::Duration::ZERO);
        state_becomes(&live, RunState::Idle).await;
        let listed: Vec<String> = crate::run_status::read_live()
            .into_iter()
            .map(|s| s.run_id)
            .collect();
        crate::run_status::remove(&stale);
        assert!(!listed.contains(&stale), "{listed:?}");
        assert!(listed.contains(&live), "{listed:?}");
    }

    #[hotl_test_macros::test]
    async fn a_stale_status_of_the_same_run_id_is_gone_once_the_run_binds() {
        use crate::run_status::{RunState, RunStatus};
        let id = endpoint_id("reused");
        crate::run_status::write(&RunStatus {
            run_id: id.clone(),
            session_id: "01JSTALESESSION".into(),
            pid: 1,
            cwd: std::env::temp_dir(),
            name: None,
            version: "0.0.0".into(),
            started_at_ms: 1,
            state: RunState::Running,
        })
        .unwrap();
        let listener = bind_run(&id).unwrap();
        let listed_at_bind: Vec<RunStatus> = crate::run_status::read_live()
            .into_iter()
            .filter(|s| s.run_id == id)
            .collect();
        let _task = tokio::spawn(serve_on(
            listener,
            served(&id, scripted_session(), std::time::Duration::ZERO),
            "tok".into(),
        ));
        state_becomes(&id, RunState::Idle).await;
        let listed: Vec<RunStatus> = crate::run_status::read_live()
            .into_iter()
            .filter(|s| s.run_id == id)
            .collect();
        assert!(listed_at_bind.is_empty(), "{listed_at_bind:?}");
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].session_id, STORED);
        assert_eq!(listed[0].pid, std::process::id());
    }

    #[test]
    fn a_live_run_id_is_refused_and_a_dead_one_is_not() {
        assert_eq!(
            refuse_live_run("bg-7", hotl_platform::Liveness::Live),
            Some((1, "session `bg-7` is already running".to_string()))
        );
        assert_eq!(refuse_live_run("bg-7", hotl_platform::Liveness::Dead), None);
    }

    #[test]
    fn only_an_initialize_with_the_token_authenticates() {
        let init = |meta: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"_meta": meta}});
        assert!(initialize_carries(
            &init(json!({META_SOCKET_TOKEN: "tok"})),
            "tok"
        ));
        assert!(!initialize_carries(
            &init(json!({META_SOCKET_TOKEN: "nope"})),
            "tok"
        ));
        assert!(!initialize_carries(&init(json!({})), "tok"));
        assert!(!initialize_carries(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "session/prompt", "params": {"_meta": {META_SOCKET_TOKEN: "tok"}}}),
            "tok"
        ));
    }
}
