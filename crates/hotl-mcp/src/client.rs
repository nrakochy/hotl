use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use hotl_rpc::{Inbound, OutboxConfig, Peer, PeerConfig, PeerWords, RpcError};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(600);
#[cfg(not(test))]
const WRITE_TIMEOUT_SECS: u64 = 20;
#[cfg(test)]
const WRITE_TIMEOUT_SECS: u64 = 6;
pub(crate) const MAX_LINE_BYTES: u64 = hotl_rpc::CLIENT_LINE_MAX as u64;
const STDERR_GRACE: Duration = Duration::from_millis(100);
pub const STOP_GRACE: Duration = Duration::from_secs(2);
const CANCELLED: &str = "the user cancelled this call";
const DISCONNECTED: &str = "server disconnected";
pub const MAX_TOOL_PAGES: usize = 50;
pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const ACCEPTED_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Debug, Clone, Default)]
pub struct ToolListing {
    pub tools: Vec<RemoteTool>,
    pub cut_off: bool,
    pub not_declared: bool,
}

pub struct Client {
    peer: Peer,
    tools_stale: AtomicBool,
    has_tools: AtomicBool,
    lost_session: AtomicBool,
    stderr: hotl_rpc::StderrTail,
    _child: Option<hotl_rpc::ChildStdio>,
}

#[derive(Debug, Clone)]
pub struct RemoteTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct Waiting<'a> {
    peer: &'a Peer,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.peer.forget(self.id);
    }
}

fn mcp_words() -> PeerWords {
    PeerWords {
        closed: "the server disconnected (it closed its stdout or exited)".into(),
        too_long: format!(
            "the server sent a message that is too large (over {MAX_LINE_BYTES} bytes with \
             no newline terminator); the connection is now closed. Retry — hotl will start \
             a fresh server process."
        ),
        read_error: "read error from the server".into(),
        stderr_label: "server stderr:".into(),
        stopped_reading: format!(
            "the server stopped reading its stdin (write timed out after \
             {WRITE_TIMEOUT_SECS}s); the connection is now closed. Retry — hotl will start \
             a fresh server process."
        ),
        input_closed: "server pipe closed".into(),
    }
}

impl Client {
    pub fn connect(command: &str, args: &[String]) -> Result<Arc<Self>, String> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args);
        Self::connect_command(cmd)
    }

    pub fn connect_command(cmd: tokio::process::Command) -> Result<Arc<Self>, String> {
        let command = cmd.as_std().get_program().to_string_lossy().into_owned();
        let (child, pipes) = hotl_rpc::ChildStdio::spawn(cmd, STOP_GRACE)?;
        hotl_types::debug_log::spawned("mcp.server", child.pid(), || command.clone());
        Ok(Self::start(pipes.stdout, pipes.stdin, Some(child)))
    }

    pub fn from_streams(
        read: impl AsyncRead + Send + Unpin + 'static,
        write: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Arc<Self> {
        Self::start(read, write, None)
    }

    fn start(
        read: impl AsyncRead + Send + Unpin + 'static,
        write: impl AsyncWrite + Send + Unpin + 'static,
        child: Option<hotl_rpc::ChildStdio>,
    ) -> Arc<Self> {
        let (peer, inbound) = Peer::start(
            read,
            write,
            PeerConfig {
                line_max: hotl_rpc::CLIENT_LINE_MAX,
                outbox: OutboxConfig {
                    stream_queue: 1,
                    reply_queue_bytes: usize::MAX,
                    write_timeout: Some(Duration::from_secs(WRITE_TIMEOUT_SECS)),
                },
                stderr: None,
                words: mcp_words(),
            },
        );
        let client = Arc::new(Self {
            peer,
            tools_stale: AtomicBool::new(false),
            has_tools: AtomicBool::new(true),
            lost_session: AtomicBool::new(false),
            stderr: child
                .as_ref()
                .map_or_else(hotl_rpc::StderrTail::new, hotl_rpc::ChildStdio::stderr),
            _child: child,
        });
        tokio::spawn(answer_the_server(inbound, Arc::downgrade(&client)));
        client
    }

    pub fn is_dead(&self) -> bool {
        self.peer.dead().is_some()
    }

    pub fn lost_session(&self) -> bool {
        self.lost_session.load(Ordering::Relaxed)
    }

    pub(crate) fn lose_session(&self, reason: String) {
        self.lost_session.store(true, Ordering::Relaxed);
        self.die(reason);
    }

    pub fn last_error(&self) -> Option<String> {
        let reason = self.reason()?;
        let tail = self.stderr.text();
        Some(if tail.is_empty() {
            reason
        } else {
            format!("{reason}\nserver stderr:\n{tail}")
        })
    }

    pub fn reason(&self) -> Option<String> {
        self.peer.dead_in_words()
    }

    pub fn tools_changed(&self) -> bool {
        self.tools_stale.swap(false, Ordering::Relaxed)
    }

    pub(crate) fn die(&self, reason: String) {
        self.peer.die(reason);
    }

    async fn death_note(&self, fallback: &str) -> String {
        if self.stderr.is_empty() {
            tokio::time::sleep(STDERR_GRACE).await;
        }
        self.last_error().unwrap_or_else(|| fallback.to_string())
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.request_with_timeout(method, params, REQUEST_TIMEOUT, None)
            .await
    }

    pub(crate) async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, String> {
        if self.is_dead() {
            return Err(self.death_note(DISCONNECTED).await);
        }
        let issued = match self.peer.issue(method, &params) {
            Ok(issued) => issued,
            Err(RpcError::Dead(_)) => return Err(self.death_note(DISCONNECTED).await),
            Err(e) => return Err(e.to_string()),
        };
        let id = issued.id;
        let _waiting = Waiting {
            peer: &self.peer,
            id,
        };
        let cancelled = async {
            match cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let answer = tokio::select! {
            biased;
            _ = cancelled => {
                self.cancel_server_side(id, CANCELLED);
                return Err(CANCELLED.to_string());
            }
            answer = tokio::time::timeout(timeout, issued.reply) => answer,
        };
        match answer {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(RpcError::Remote { message, .. }))) => {
                Err(format!("server error on `{method}`: {message}"))
            }
            Ok(_) => Err(self.death_note(DISCONNECTED).await),
            Err(_) => {
                let secs = timeout.as_secs();
                self.cancel_server_side(id, &format!("timed out after {secs}s"));
                Err(format!("`{method}` timed out after {secs}s"))
            }
        }
    }

    fn cancel_server_side(&self, id: u64, reason: &str) {
        let _ = self.peer.notify(
            "notifications/cancelled",
            &json!({"requestId": id, "reason": reason}),
        );
    }

    pub async fn notify(&self, method: &str) -> Result<(), String> {
        if self.is_dead() {
            return Err(self.death_note(DISCONNECTED).await);
        }
        match self.peer.notify(method, &json!({})) {
            Ok(()) => Ok(()),
            Err(RpcError::Dead(_)) => Err(self.death_note(DISCONNECTED).await),
            Err(e) => Err(e.to_string()),
        }
    }

    pub async fn initialize(&self) -> Result<(), String> {
        self.handshake("the server").await
    }

    pub async fn initialize_named(&self, name: &str) -> Result<(), String> {
        self.handshake(&format!("`{name}`")).await
    }

    async fn handshake(&self, server: &str) -> Result<(), String> {
        let reply = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "hotl", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        if let Some(version) = reply.get("protocolVersion") {
            let version = version
                .as_str()
                .map_or_else(|| version.to_string(), str::to_string);
            if !ACCEPTED_VERSIONS.contains(&version.as_str()) {
                return Err(format!(
                    "{server} speaks MCP {version}; hotl speaks {PROTOCOL_VERSION}"
                ));
            }
        }
        let has_tools = reply
            .pointer("/capabilities/tools")
            .is_some_and(|tools| !tools.is_null());
        self.has_tools.store(has_tools, Ordering::Relaxed);
        self.notify("notifications/initialized").await
    }

    pub async fn list_tools(&self) -> Result<Vec<RemoteTool>, String> {
        Ok(self.tool_listing().await?.tools)
    }

    pub async fn tool_listing(&self) -> Result<ToolListing, String> {
        self.tools_stale.store(false, Ordering::Relaxed);
        let mut listing = ToolListing::default();
        if !self.has_tools.load(Ordering::Relaxed) {
            listing.not_declared = true;
            return Ok(listing);
        }
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = self.request("tools/list", params).await?;
            if let Some(tools) = page.get("tools").and_then(Value::as_array) {
                listing.tools.extend(tools.iter().map(|t| {
                    RemoteTool {
                        name: str_field(t, "name"),
                        description: str_field(t, "description"),
                        input_schema: t
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or(json!({"type": "object"})),
                    }
                }));
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                return Ok(listing);
            }
        }
        listing.cut_off = true;
        Ok(listing)
    }

    #[cfg(test)]
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<(String, bool), String> {
        self.call_tool_inner(name, arguments, None).await
    }

    pub async fn call_tool_cancellable(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<(String, bool), String> {
        self.call_tool_inner(name, arguments, Some(cancel)).await
    }

    async fn call_tool_inner(
        &self,
        name: &str,
        arguments: Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<(String, bool), String> {
        let result = self
            .request_with_timeout(
                "tools/call",
                json!({"name": name, "arguments": arguments}),
                TOOL_CALL_TIMEOUT,
                cancel,
            )
            .await?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok((result_text(&result), is_error))
    }
}

fn result_text(result: &Value) -> String {
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| blocks.iter().map(block_line).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default();
    match result.get("structuredContent") {
        Some(structured) if text.is_empty() && !structured.is_null() => structured.to_string(),
        _ => text,
    }
}

fn block_line(block: &Value) -> String {
    let field = |name: &str| str_field(block, name);
    match block.get("type").and_then(Value::as_str) {
        Some("text") => field("text"),
        Some(kind @ ("image" | "audio")) => format!(
            "[{kind}, {}, {}, not shown]",
            field("mimeType"),
            size_words(base64_bytes(&field("data")))
        ),
        Some("resource_link") => format!("[resource link: {}]", field("uri")),
        Some("resource") => format!(
            "[embedded resource: {}, not shown]",
            block
                .pointer("/resource/uri")
                .and_then(Value::as_str)
                .unwrap_or_default()
        ),
        Some(kind) => format!("[{kind} block, not shown]"),
        None => "[unknown block, not shown]".to_string(),
    }
}

fn base64_bytes(data: &str) -> u64 {
    let chars = data.bytes().filter(|b| !b.is_ascii_whitespace()).count() as u64;
    let padding = data
        .trim_end()
        .bytes()
        .rev()
        .take_while(|&b| b == b'=')
        .count() as u64;
    (chars / 4 * 3 + (chars % 4).saturating_sub(1)).saturating_sub(padding)
}

fn size_words(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} bytes")
    } else if bytes < MIB {
        format!("{} KiB", (bytes + KIB / 2) / KIB)
    } else {
        format!("{} MiB", (bytes + MIB / 2) / MIB)
    }
}

fn str_field(v: &Value, field: &str) -> String {
    v.get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

async fn answer_the_server(mut inbound: mpsc::Receiver<Inbound>, client: Weak<Client>) {
    while let Some(message) = inbound.recv().await {
        let Some(client) = client.upgrade() else {
            return;
        };
        match message {
            Inbound::Request { id, method, .. } if method == "ping" => {
                let _ = client.peer.respond(&id, &json!({}));
            }
            Inbound::Request { id, .. } => {
                let _ = client
                    .peer
                    .respond_err(&id, -32601, "hotl does not serve requests");
            }
            Inbound::Notification { method, .. } => {
                if method == "notifications/tools/list_changed" {
                    client.tools_stale.store(true, Ordering::Relaxed);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    /// Reads one line from a raw half without a `BufReader` wrapper, so the
    /// caller keeps ownership of the stream for the rest of the exchange.
    async fn next_line(read: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> Option<String> {
        loop {
            if let Some(i) = buf.iter().position(|&b| b == b'\n') {
                let line = String::from_utf8(buf[..i].to_vec()).ok()?;
                buf.drain(..=i);
                return Some(line);
            }
            let mut chunk = [0u8; 4096];
            match read.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    #[hotl_test_macros::test]
    async fn a_string_id_response_completes_the_request() {
        // T2-13d: `"id": "1"` used to match no arm; the caller waited 30s.
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server_end);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let id = msg.get("id").and_then(Value::as_u64).unwrap();
                // Echo the id back as a *string* — legal JSON-RPC 2.0.
                let out = json!({"jsonrpc":"2.0","id":id.to_string(),"result":{"ok":true}});
                write
                    .write_all(format!("{out}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let (r, w) = tokio::io::split(client_end);
        let client = Client::from_streams(r, w);
        let got = tokio::time::timeout(Duration::from_secs(2), client.request("ping", json!({})))
            .await
            .expect("must not wait out the 30s timeout")
            .expect("ok");
        assert_eq!(got, json!({"ok": true}));
    }

    #[hotl_test_macros::test]
    async fn a_server_request_with_a_string_id_is_answered() {
        // T2-13d second half: the -32601 wedge-breaker must fire for string
        // ids too, echoing the id back in the same JSON type it arrived in.
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let (r, w) = tokio::io::split(client_end);
        let _client = Client::from_streams(r, w);
        let (mut sread, mut swrite) = tokio::io::split(server_end);
        swrite
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":\"abc\",\"method\":\"sampling/createMessage\"}\n",
            )
            .await
            .unwrap();
        let mut buf = Vec::new();
        let line = tokio::time::timeout(Duration::from_secs(5), next_line(&mut sread, &mut buf))
            .await
            .expect("a server request must be answered, not ignored")
            .expect("a reply line");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            reply.get("id"),
            Some(&json!("abc")),
            "same JSON type: {line}"
        );
        assert_eq!(reply.pointer("/error/code"), Some(&json!(-32601)));
    }

    #[hotl_test_macros::test]
    async fn an_unbounded_line_is_bounded() {
        // Endless bytes, never a newline: must fail fast, not grow until OOM.
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (_r, mut write) = tokio::io::split(server_end);
            let chunk = vec![b'x'; 64 * 1024];
            while write.write_all(&chunk).await.is_ok() {}
        });
        let (r, w) = tokio::io::split(client_end);
        let client = Client::from_streams(r, w);
        let err = tokio::time::timeout(Duration::from_secs(10), client.request("ping", json!({})))
            .await
            .expect("must not hang")
            .expect_err("oversized line is a protocol error");
        assert!(
            err.contains("too large") || err.contains("disconnected"),
            "{err}"
        );
        assert!(client.is_dead(), "a desynced stream is dead, not reusable");
    }

    // Real time, not `start_paused`: pausing needs tokio's `test-util` feature,
    // and this plan adds no workspace dependency changes. The cost is one test
    // that waits out `WRITE_TIMEOUT_SECS`.
    #[hotl_test_macros::test]
    async fn a_blocked_writer_does_not_hang_forever() {
        // T2-13b: the server never reads stdin; the pipe fills; `send` used to
        // block inside the writer mutex, wedging every other request.
        let (client_end, server_end) = tokio::io::duplex(1024); // tiny pipe
                                                                // Held, never read, never closed — the pipe must stay full.
        let _kept = server_end;
        let (r, w) = tokio::io::split(client_end);
        let client = Client::from_streams(r, w);
        let big = json!({"blob": "x".repeat(1024 * 1024)});
        let err = tokio::time::timeout(Duration::from_secs(60), client.request("ping", big))
            .await
            .expect("must not hang past the write timeout")
            .expect_err("write must time out");
        assert!(
            err.contains("stopped reading") || err.contains("timed out"),
            "{err}"
        );
        assert!(client.is_dead());
    }

    #[hotl_test_macros::test]
    async fn eof_fails_pending_immediately() {
        // A request already in flight when the server dies must not wait out
        // the timeout for a reply that can never arrive.
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (read, _write) = tokio::io::split(server_end);
            let mut lines = BufReader::new(read).lines();
            let _ = lines.next_line().await; // take the request, then hang up
        });
        let (r, w) = tokio::io::split(client_end);
        let client = Client::from_streams(r, w);
        let err = tokio::time::timeout(Duration::from_secs(5), client.request("ping", json!({})))
            .await
            .expect("must not wait out the 30s timeout")
            .expect_err("the server hung up");
        assert!(err.contains("disconnected"), "{err}");
        assert!(client.is_dead());
    }

    // Spawns a real `/bin/sh`; the portable stderr-tail path (EPIPE on write)
    // is covered by `a_failed_write_still_carries_the_stderr_tail` below.
    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn stderr_tail_reaches_the_disconnect_error() {
        // T2-13e: a crashing server's own diagnostics used to go to /dev/null.
        let client = Client::connect(
            "/bin/sh",
            &[
                "-c".into(),
                "echo 'FATAL: config.json not found' >&2; exit 1".into(),
            ],
        )
        .unwrap();
        let err = client
            .initialize()
            .await
            .expect_err("the server exits immediately");
        assert!(
            err.contains("config.json not found"),
            "stderr tail must be included: {err}"
        );
    }

    #[hotl_test_macros::test]
    async fn a_failed_write_still_carries_the_stderr_tail() {
        // The other way a crashed server surfaces: its stdin is already gone
        // when the request is written, so the failure is EPIPE on the write,
        // not EOF on the read. The tail must reach that error too — on a slow
        // machine the test above lands on this path, which is what failed the
        // v0.5.2 and v0.7.0 release gates.
        let (reader, _held_open) = tokio::io::duplex(64);
        let (writer, closed) = tokio::io::duplex(64);
        drop(closed); // every write now fails with BrokenPipe
        let client = Client::from_streams(reader, writer);
        client.stderr.push("FATAL: config.json not found");
        let err = client
            .request("ping", json!({}))
            .await
            .expect_err("the write must fail");
        assert!(
            err.contains("config.json not found"),
            "stderr tail must be included: {err}"
        );
        assert!(client.is_dead());
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn a_server_that_writes_invalid_bytes_to_stderr_still_answers() {
        let script = "printf '\\377\\n' >&2; \
                      head -c 204800 /dev/zero | tr '\\0' x >&2; \
                      printf '\\n' >&2; \
                      read line; \
                      printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\\n'; \
                      sleep 5";
        let client = Client::connect("/bin/sh", &["-c".into(), script.into()]).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(10), client.request("ping", json!({})))
            .await
            .expect("the answer arrives while stderr is still being read")
            .expect("ok");
        assert_eq!(got, json!({"ok": true}));
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn dropping_the_last_client_stops_the_server_and_what_it_started_unix() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let script = format!(
            "sleep 600 & echo $! > \"{0}.tmp\"; echo $$ >> \"{0}.tmp\"; mv \"{0}.tmp\" \"{0}\"; trap '' TERM; while :; do sleep 1; done",
            pids.display()
        );
        let client = Client::connect("/bin/sh", &["-c".into(), script]).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !pids.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the server never started"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let started: Vec<u32> = std::fs::read_to_string(&pids)
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(started.len(), 2);
        drop(client);
        let deadline = std::time::Instant::now() + STOP_GRACE * 2 + Duration::from_secs(10);
        for pid in started {
            while running(pid) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "process {pid} outlived the client"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    fn running(pid: u32) -> bool {
        if std::path::Path::new("/proc/self/stat").exists() {
            return std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit(')').next().map(|r| r.trim().to_string()))
                .is_some_and(|r| !r.starts_with('Z'));
        }
        let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        else {
            return hotl_platform::process::pid_alive(pid);
        };
        let stat = String::from_utf8_lossy(&out.stdout);
        let stat = stat.trim();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    #[hotl_test_macros::test]
    async fn a_ping_from_the_server_is_answered_with_an_empty_result() {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let (r, w) = tokio::io::split(client_end);
        let _client = Client::from_streams(r, w);
        let (mut sread, mut swrite) = tokio::io::split(server_end);
        swrite
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"p1\",\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        let line = tokio::time::timeout(Duration::from_secs(5), next_line(&mut sread, &mut buf))
            .await
            .expect("the ping is answered")
            .expect("a reply line");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply, json!({"jsonrpc":"2.0","id":"p1","result":{}}));
    }

    type Seen = Arc<std::sync::Mutex<Vec<Value>>>;

    fn fake_server(
        answer: impl Fn(&Value) -> Option<Value> + Send + 'static,
    ) -> (Arc<Client>, Seen) {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let seen: Seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server_end);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                log.lock().unwrap().push(msg.clone());
                let Some(result) = answer(&msg) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let out = json!({"jsonrpc":"2.0","id":id,"result":result});
                if write
                    .write_all(format!("{out}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        let (r, w) = tokio::io::split(client_end);
        (Client::from_streams(r, w), seen)
    }

    fn method(msg: &Value) -> Option<&str> {
        msg.get("method").and_then(Value::as_str)
    }

    fn calls_to(seen: &Seen, name: &str) -> Vec<Value> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|m| method(m) == Some(name))
            .cloned()
            .collect()
    }

    #[hotl_test_macros::test]
    async fn a_paged_tool_list_is_read_to_the_end() {
        let (client, seen) = fake_server(|msg| match method(msg) {
            Some("tools/list") => {
                let page = msg.pointer("/params/cursor").and_then(Value::as_str);
                Some(match page {
                    None => json!({"tools":[{"name":"a"}],"nextCursor":"p2"}),
                    Some("p2") => json!({"tools":[{"name":"b"}],"nextCursor":"p3"}),
                    _ => json!({"tools":[{"name":"c"}]}),
                })
            }
            _ => None,
        });
        let tools = tokio::time::timeout(Duration::from_secs(5), client.list_tools())
            .await
            .expect("the listing ends")
            .expect("ok");
        let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
        let cursors: Vec<_> = calls_to(&seen, "tools/list")
            .iter()
            .map(|m| m.pointer("/params/cursor").cloned())
            .collect();
        assert_eq!(cursors, [None, Some(json!("p2")), Some(json!("p3"))]);
    }

    #[hotl_test_macros::test]
    async fn an_endless_tool_list_stops_at_fifty_pages() {
        let (client, seen) = fake_server(|msg| match method(msg) {
            Some("tools/list") => Some(json!({"tools":[{"name":"x"}],"nextCursor":"more"})),
            _ => None,
        });
        let listing = tokio::time::timeout(Duration::from_secs(10), client.tool_listing())
            .await
            .expect("the listing stops")
            .expect("ok");
        assert_eq!(listing.tools.len(), 50);
        assert!(listing.cut_off);
        assert_eq!(calls_to(&seen, "tools/list").len(), 50);
    }

    async fn call(client: &Client) -> String {
        tokio::time::timeout(Duration::from_secs(5), client.call_tool("t", json!({})))
            .await
            .expect("the call is answered")
            .expect("ok")
            .0
    }

    #[hotl_test_macros::test]
    async fn an_image_only_result_names_the_image() {
        let image = "A".repeat(65536);
        let audio = "A".repeat(2 * 1024 * 1024 / 3 * 4 + 4);
        let (client, _) = fake_server(move |msg| match method(msg) {
            Some("tools/call") => Some(json!({"content":[
                {"type":"image","mimeType":"image/png","data":image},
                {"type":"text","text":"between"},
                {"type":"audio","mimeType":"audio/wav","data":audio},
                {"type":"resource_link","uri":"file:///a.rs","name":"a.rs"},
                {"type":"resource","resource":{"uri":"file:///b.rs","text":"fn b() {}"}},
                {"type":"hologram"}
            ]})),
            _ => None,
        });
        assert_eq!(
            call(&client).await,
            "[image, image/png, 48 KiB, not shown]\n\
             between\n\
             [audio, audio/wav, 2 MiB, not shown]\n\
             [resource link: file:///a.rs]\n\
             [embedded resource: file:///b.rs, not shown]\n\
             [hologram block, not shown]"
        );
    }

    #[hotl_test_macros::test]
    async fn structured_content_is_used_when_there_is_no_text() {
        let (client, _) = fake_server(|msg| match method(msg) {
            Some("tools/call") => Some(json!({
                "content": [],
                "structuredContent": {"temperature": 22.5, "ok": true}
            })),
            _ => None,
        });
        assert_eq!(call(&client).await, r#"{"ok":true,"temperature":22.5}"#);
    }

    #[hotl_test_macros::test]
    async fn text_blocks_join_with_newlines() {
        let (client, _) = fake_server(|msg| match method(msg) {
            Some("tools/call") => Some(json!({
                "content": [{"type":"text","text":"one"},{"type":"text","text":"two"}],
                "structuredContent": {"ignored": true}
            })),
            _ => None,
        });
        assert_eq!(call(&client).await, "one\ntwo");
    }

    #[test]
    fn a_base64_size_counts_padding_and_line_breaks() {
        assert_eq!(base64_bytes("AAAAAA=="), 4);
        assert_eq!(base64_bytes("AAAAAA"), 4);
        assert_eq!(base64_bytes("AAAA\nAAA="), 5);
        assert_eq!(base64_bytes(""), 0);
        assert_eq!(size_words(500), "500 bytes");
        assert_eq!(size_words(49152), "48 KiB");
        assert_eq!(size_words(2 * 1024 * 1024), "2 MiB");
    }

    #[hotl_test_macros::test]
    async fn esc_returns_at_once_when_the_server_has_stopped_reading() {
        let (client_end, server_end) = tokio::io::duplex(1024);
        let _kept = server_end;
        let (r, w) = tokio::io::split(client_end);
        let client = Client::from_streams(r, w);
        let cancel = CancellationToken::new();
        let pressed = cancel.clone();
        let args = json!({"blob": "x".repeat(16 * 1024)});
        let caller =
            tokio::spawn(async move { client.call_tool_cancellable("t", args, &cancel).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = std::time::Instant::now();
        pressed.cancel();
        let err = tokio::time::timeout(Duration::from_secs(10), caller)
            .await
            .expect("the call ends")
            .unwrap()
            .expect_err("cancelled");
        assert!(
            started.elapsed() < Duration::from_secs(WRITE_TIMEOUT_SECS / 2),
            "took {:?}: {err}",
            started.elapsed()
        );
        assert_eq!(err, "the user cancelled this call");
    }

    #[hotl_test_macros::test]
    async fn an_unknown_protocol_version_fails_the_connect() {
        let (client, seen) = fake_server(|msg| match method(msg) {
            Some("initialize") => Some(json!({
                "protocolVersion": "1999-01-01",
                "capabilities": {"tools": {}}
            })),
            _ => None,
        });
        let err = tokio::time::timeout(Duration::from_secs(5), client.initialize_named("docs"))
            .await
            .expect("the handshake ends")
            .expect_err("the version is refused");
        assert_eq!(err, "`docs` speaks MCP 1999-01-01; hotl speaks 2025-06-18");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(calls_to(&seen, "notifications/initialized").is_empty());
    }

    #[hotl_test_macros::test]
    async fn every_handshake_version_of_the_spec_is_accepted() {
        for version in ACCEPTED_VERSIONS {
            let (client, _) = fake_server(move |msg| match method(msg) {
                Some("initialize") => Some(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}}
                })),
                _ => None,
            });
            tokio::time::timeout(Duration::from_secs(5), client.initialize())
                .await
                .expect("the handshake ends")
                .expect("accepted");
        }
    }

    #[hotl_test_macros::test]
    async fn a_server_without_tools_lists_nothing() {
        let (client, seen) = fake_server(|msg| match method(msg) {
            Some("initialize") => Some(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"prompts": {}}
            })),
            Some("tools/list") => Some(json!({"tools":[{"name":"x"}]})),
            _ => None,
        });
        tokio::time::timeout(Duration::from_secs(5), client.initialize())
            .await
            .expect("the handshake ends")
            .expect("accepted");
        let listing = client.tool_listing().await.expect("ok");
        assert!(listing.tools.is_empty());
        assert!(listing.not_declared);
        assert!(calls_to(&seen, "tools/list").is_empty());
    }
}
