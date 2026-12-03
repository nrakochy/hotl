use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::line::{Line, LineReader};
use crate::message::{
    decode, encode, ErrorObject, ErrorResponse, Id, Incoming, Notification, Request, Response,
};
use crate::outbox::{Closed, Outbox, OutboxConfig};
use crate::pending::{Pending, PendingGuard};
use crate::stderr::StderrTail;

const INBOUND_QUEUE: usize = 64;
const STDERR_GRACE: Duration = Duration::from_millis(100);
const METHOD_NOT_FOUND: i64 = -32601;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    Dead(String),
    Timeout { method: String, after: Duration },
    Cancelled,
    Remote { code: i64, message: String },
    Encode(String),
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcError::Dead(reason) => f.write_str(reason),
            RpcError::Timeout { method, after } => {
                write!(f, "`{method}` timed out after {}s", after.as_secs())
            }
            RpcError::Cancelled => f.write_str("the user cancelled this call"),
            RpcError::Remote { message, .. } => f.write_str(message),
            RpcError::Encode(e) => write!(f, "the message could not be written as JSON: {e}"),
        }
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    Request {
        id: Id,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

#[derive(Debug, Clone)]
pub struct PeerWords {
    pub closed: String,
    pub too_long: String,
    pub read_error: String,
    pub stderr_label: String,
    pub stopped_reading: String,
    pub input_closed: String,
}

impl Default for PeerWords {
    fn default() -> Self {
        PeerWords {
            closed: "the other side closed its output".into(),
            too_long: "the other side sent a line that is too long".into(),
            read_error: "read error from the other side".into(),
            stderr_label: "stderr:".into(),
            stopped_reading: "the other side stopped reading".into(),
            input_closed: "the other side closed its input".into(),
        }
    }
}

pub struct PeerConfig {
    pub line_max: usize,
    pub outbox: OutboxConfig,
    pub stderr: Option<StderrTail>,
    pub words: PeerWords,
}

pub struct Issued {
    pub id: u64,
    pub reply: Answer,
}

type Reply = oneshot::Sender<Result<Value, RpcError>>;
type Answer = oneshot::Receiver<Result<Value, RpcError>>;

struct Shared {
    pending: Pending<Reply>,
    outbox: Outbox,
    dead: Mutex<Option<String>>,
    stderr: Option<StderrTail>,
    words: PeerWords,
    gone: CancellationToken,
}

impl Shared {
    fn die(&self, reason: String) {
        let reason = self
            .dead
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(reason)
            .clone();
        for (_, waiting) in self.pending.close(reason.clone()) {
            let _ = waiting.send(Err(RpcError::Dead(reason.clone())));
        }
        self.outbox.close(reason);
    }

    fn dead(&self) -> Option<String> {
        self.dead
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.gone.cancel();
    }
}

#[derive(Clone)]
pub struct Peer {
    shared: Arc<Shared>,
}

impl Peer {
    pub fn start(
        read: impl AsyncRead + Send + Unpin + 'static,
        write: impl AsyncWrite + Send + Unpin + 'static,
        cfg: PeerConfig,
    ) -> (Peer, mpsc::Receiver<Inbound>) {
        let gone = CancellationToken::new();
        let shared = Arc::new(Shared {
            pending: Pending::new(),
            outbox: Outbox::start(write, cfg.outbox),
            dead: Mutex::new(None),
            stderr: cfg.stderr,
            words: cfg.words.clone(),
            gone: gone.clone(),
        });
        let (inbound, incoming) = mpsc::channel(INBOUND_QUEUE);
        let reader = Reader {
            lines: LineReader::early(read, cfg.line_max),
            shared: Arc::downgrade(&shared),
            closing: shared.outbox.closing(),
            gone,
            inbound,
            words: cfg.words,
        };
        tokio::spawn(reader.run());
        (Peer { shared }, incoming)
    }

    pub async fn request<P: Serialize>(
        &self,
        method: &str,
        params: &P,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, RpcError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(RpcError::Cancelled);
        }
        let (_, guard, reply) = self.send_request(method, params)?;
        let cancelled = async {
            match cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let answer = tokio::select! {
            biased;
            _ = cancelled => return Err(RpcError::Cancelled),
            r = tokio::time::timeout(timeout, reply) => match r {
                Ok(Ok(answer)) => answer,
                Ok(Err(_)) => Err(self.gone()),
                Err(_) => return Err(RpcError::Timeout { method: method.to_string(), after: timeout }),
            },
        };
        guard.disarm();
        answer
    }

    pub fn issue<P: Serialize>(&self, method: &str, params: &P) -> Result<Issued, RpcError> {
        let (id, guard, reply) = self.send_request(method, params)?;
        guard.disarm();
        Ok(Issued { id, reply })
    }

    pub fn forget(&self, id: u64) {
        let _ = self.shared.pending.take(id);
    }

    pub fn notify<P: Serialize>(&self, method: &str, params: &P) -> Result<(), RpcError> {
        self.shared
            .outbox
            .send(encode(&Notification::new(method, params))?)
    }

    pub fn respond<R: Serialize>(&self, id: &Id, result: &R) -> Result<(), RpcError> {
        self.shared.outbox.send(encode(&Response::new(id, result))?)
    }

    pub fn respond_err(&self, id: &Id, code: i64, message: &str) -> Result<(), RpcError> {
        let error = ErrorResponse::new(id, ErrorObject::new(code, message));
        self.shared.outbox.send(encode(&error)?)
    }

    pub fn die(&self, reason: String) {
        self.shared.die(reason);
    }

    pub async fn flushed(&self) {
        self.shared.outbox.flushed().await;
    }

    pub fn dead(&self) -> Option<String> {
        self.shared.dead()
    }

    pub fn closed(&self) -> Option<Closed> {
        self.shared.outbox.closed()
    }

    pub fn dead_in_words(&self) -> Option<String> {
        let reason = self.dead()?;
        if self.shared.outbox.dead().as_deref() != Some(reason.as_str()) {
            return Some(reason);
        }
        let words = &self.shared.words;
        Some(match self.closed() {
            Some(Closed::WriteTimedOut(_)) => words.stopped_reading.clone(),
            Some(Closed::InputClosed(Some(e))) => format!("{}: {e}", words.input_closed),
            Some(Closed::InputClosed(None)) => words.input_closed.clone(),
            _ => reason,
        })
    }

    pub async fn death_note(&self, fallback: &str) -> String {
        let reason = self.dead_in_words().unwrap_or_else(|| fallback.to_string());
        let Some(tail) = &self.shared.stderr else {
            return reason;
        };
        if tail.is_empty() {
            tokio::time::sleep(STDERR_GRACE).await;
        }
        match tail.text() {
            t if t.is_empty() => reason,
            t => format!("{reason}\n{}\n{t}", self.shared.words.stderr_label),
        }
    }

    fn gone(&self) -> RpcError {
        RpcError::Dead(
            self.dead()
                .unwrap_or_else(|| "the connection is closed".to_string()),
        )
    }

    fn send_request<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<(u64, PendingGuard<'_, Reply>, Answer), RpcError> {
        let (tx, rx) = oneshot::channel();
        let (id, guard) = self.shared.pending.insert(tx)?;
        let line = encode(&Request::new(id, method, params))?;
        self.shared.outbox.send(line)?;
        Ok((id, guard, rx))
    }
}

struct Reader<R> {
    lines: LineReader<R>,
    shared: Weak<Shared>,
    closing: tokio_util::sync::WaitForCancellationFutureOwned,
    gone: CancellationToken,
    inbound: mpsc::Sender<Inbound>,
    words: PeerWords,
}

impl<R: AsyncRead + Unpin> Reader<R> {
    async fn run(mut self) {
        let mut closing = std::pin::pin!(self.closing);
        loop {
            let line = tokio::select! {
                biased;
                _ = self.gone.cancelled() => return,
                _ = &mut closing => {
                    if let Some(shared) = self.shared.upgrade() {
                        let reason = shared.outbox.dead().unwrap_or_else(|| self.words.closed.clone());
                        shared.die(reason);
                    }
                    return;
                }
                line = self.lines.next() => line,
            };
            let reason = match line {
                Ok(Line::Message(bytes)) => match decode(&bytes) {
                    Ok(msg) => {
                        if !route(&self.shared, &self.inbound, &self.gone, msg).await {
                            return;
                        }
                        continue;
                    }
                    Err(_) => continue,
                },
                Ok(Line::Eof) => self.words.closed.clone(),
                Ok(Line::TooLong { .. }) => self.words.too_long.clone(),
                Err(e) => format!("{}: {e}", self.words.read_error),
            };
            if let Some(shared) = self.shared.upgrade() {
                shared.die(reason);
            }
            return;
        }
    }
}

async fn route(
    shared: &Weak<Shared>,
    inbound: &mpsc::Sender<Inbound>,
    gone: &CancellationToken,
    msg: Incoming,
) -> bool {
    let Incoming {
        id,
        odd_id,
        method,
        params,
        result,
        error,
    } = msg;
    let id = id.or(method.as_ref().and(odd_id));
    let message = match (method, id) {
        (None, Some(id)) => {
            let Some(shared) = shared.upgrade() else {
                return false;
            };
            if let Some(waiting) = id.as_num().and_then(|n| shared.pending.take(n)) {
                let answer = match error {
                    Some(e) => Err(RpcError::Remote {
                        code: e.code,
                        message: e.message,
                    }),
                    None => Ok(result.unwrap_or(Value::Null)),
                };
                let _ = waiting.send(answer);
            }
            return true;
        }
        (Some(method), Some(id)) => Inbound::Request {
            id,
            method,
            params: params.unwrap_or(Value::Null),
        },
        (Some(method), None) => Inbound::Notification {
            method,
            params: params.unwrap_or(Value::Null),
        },
        (None, None) => return true,
    };
    let refused = tokio::select! {
        biased;
        _ = gone.cancelled() => return false,
        sent = inbound.send(message) => sent.err().map(|e| e.0),
    };
    if let Some(Inbound::Request { id, method, .. }) = refused {
        let Some(shared) = shared.upgrade() else {
            return false;
        };
        let refusal = ErrorResponse::new(
            &id,
            ErrorObject::new(METHOD_NOT_FOUND, format!("hotl does not serve `{method}`")),
        );
        if let Ok(line) = encode(&refusal) {
            let _ = shared.outbox.send(line);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::{Line, LineReader};
    use serde_json::json;
    use tokio::io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};

    const LIMIT: Duration = Duration::from_secs(10);
    const LONG: Duration = Duration::from_secs(600);

    struct Remote {
        lines: LineReader<ReadHalf<DuplexStream>>,
        write: WriteHalf<DuplexStream>,
    }

    impl Remote {
        async fn next(&mut self) -> Incoming {
            match tokio::time::timeout(LIMIT, self.lines.next())
                .await
                .expect("a line arrives")
                .expect("no read error")
            {
                Line::Message(bytes) => decode(&bytes).expect("one JSON object"),
                other => panic!("expected a message, got {other:?}"),
            }
        }

        async fn say(&mut self, msg: Value) {
            let mut line = msg.to_string().into_bytes();
            line.push(b'\n');
            self.write.write_all(&line).await.expect("write");
        }
    }

    fn config(stderr: Option<StderrTail>) -> PeerConfig {
        PeerConfig {
            line_max: 1 << 20,
            outbox: OutboxConfig {
                stream_queue: 16,
                reply_queue_bytes: 1 << 20,
                write_timeout: Some(Duration::from_secs(5)),
            },
            stderr,
            words: PeerWords::default(),
        }
    }

    fn pair_with(cfg: PeerConfig) -> (Peer, mpsc::Receiver<Inbound>, Remote) {
        let (near, far) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(near);
        let (peer, inbound) = Peer::start(read, write, cfg);
        let (far_read, far_write) = tokio::io::split(far);
        let remote = Remote {
            lines: LineReader::new(far_read, 1 << 20),
            write: far_write,
        };
        (peer, inbound, remote)
    }

    fn pair() -> (Peer, mpsc::Receiver<Inbound>, Remote) {
        pair_with(config(None))
    }

    #[tokio::test]
    async fn a_reply_reaches_its_request() {
        let (peer, _inbound, mut remote) = pair();
        let asking = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("tools/list", &json!({}), LONG, None).await }
        });
        let asked = remote.next().await;
        assert_eq!(asked.method.as_deref(), Some("tools/list"));
        let id = asked.id.expect("a request has an id").as_num().unwrap();
        remote
            .say(json!({"jsonrpc": "2.0", "id": "999999", "result": {"wrong": true}}))
            .await;
        remote
            .say(json!({"jsonrpc": "2.0", "id": id.to_string(), "result": {"tools": []}}))
            .await;
        let reply = tokio::time::timeout(LIMIT, asking).await.unwrap().unwrap();
        assert_eq!(reply, Ok(json!({"tools": []})));
        assert_eq!(peer.shared.pending.len(), 0);
    }

    #[tokio::test]
    async fn a_forgotten_request_leaves_nothing_waiting() {
        let (peer, _inbound, mut remote) = pair();
        let issued = peer.issue("tools/call", &json!({})).unwrap();
        remote.next().await;
        assert_eq!(peer.shared.pending.len(), 1);
        peer.forget(issued.id);
        assert_eq!(peer.shared.pending.len(), 0);
        let gone = tokio::time::timeout(LIMIT, issued.reply).await.unwrap();
        assert!(gone.is_err());
    }

    #[tokio::test]
    async fn an_error_reply_becomes_remote() {
        let (peer, _inbound, mut remote) = pair();
        let asking = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("tools/call", &json!({}), LONG, None).await }
        });
        let id = remote.next().await.id.unwrap();
        remote
            .say(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "bad args"}}))
            .await;
        let reply = tokio::time::timeout(LIMIT, asking).await.unwrap().unwrap();
        assert_eq!(
            reply,
            Err(RpcError::Remote {
                code: -32602,
                message: "bad args".into()
            })
        );
    }

    #[tokio::test]
    async fn end_of_input_fails_every_waiting_request() {
        let (peer, _inbound, mut remote) = pair();
        let first = peer.issue("a", &json!({})).unwrap();
        let second = peer.issue("b", &json!({})).unwrap();
        let third = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("c", &json!({}), LONG, None).await }
        });
        for _ in 0..3 {
            remote.next().await;
        }
        drop(remote);
        let closed = Err(RpcError::Dead("the other side closed its output".into()));
        assert_eq!(
            tokio::time::timeout(LIMIT, first.reply)
                .await
                .unwrap()
                .unwrap(),
            closed
        );
        assert_eq!(
            tokio::time::timeout(LIMIT, second.reply)
                .await
                .unwrap()
                .unwrap(),
            closed
        );
        assert_eq!(
            tokio::time::timeout(LIMIT, third).await.unwrap().unwrap(),
            closed
        );
        assert_eq!(
            peer.dead().as_deref(),
            Some("the other side closed its output")
        );
        assert_eq!(peer.shared.pending.len(), 0);
    }

    #[tokio::test]
    async fn a_request_issued_as_the_connection_dies_fails_at_once() {
        for round in 0..200 {
            let (peer, _inbound, _remote) = pair();
            let killer = tokio::spawn({
                let peer = peer.clone();
                async move {
                    tokio::task::yield_now().await;
                    peer.die(format!("gone {round}"));
                }
            });
            let reply = tokio::time::timeout(LIMIT, peer.request("x", &json!({}), LONG, None))
                .await
                .expect("a request on a dying connection fails at once");
            assert_eq!(reply, Err(RpcError::Dead(format!("gone {round}"))));
            killer.await.unwrap();
            assert_eq!(peer.shared.pending.len(), 0);
        }
        let (peer, _inbound, _remote) = pair();
        peer.die("first".into());
        peer.die("second".into());
        assert_eq!(peer.dead().as_deref(), Some("first"));
        assert_eq!(
            peer.issue("x", &json!({})).err(),
            Some(RpcError::Dead("first".into()))
        );
        assert_eq!(
            peer.notify("x", &json!({})),
            Err(RpcError::Dead("first".into()))
        );
    }

    #[tokio::test]
    async fn a_cancelled_request_frees_its_entry() {
        let (peer, _inbound, mut remote) = pair();
        let cancel = CancellationToken::new();
        let asking = tokio::spawn({
            let peer = peer.clone();
            let cancel = cancel.clone();
            async move { peer.request("slow", &json!({}), LONG, Some(&cancel)).await }
        });
        remote.next().await;
        assert_eq!(peer.shared.pending.len(), 1);
        cancel.cancel();
        let reply = tokio::time::timeout(LIMIT, asking).await.unwrap().unwrap();
        assert_eq!(reply, Err(RpcError::Cancelled));
        assert_eq!(peer.shared.pending.len(), 0);
        let early = peer.request("never", &json!({}), LONG, Some(&cancel)).await;
        assert_eq!(early, Err(RpcError::Cancelled));
        assert_eq!(peer.shared.pending.len(), 0);
    }

    #[tokio::test]
    async fn a_timed_out_request_frees_its_entry() {
        let (peer, _inbound, mut remote) = pair();
        let reply = peer
            .request("slow", &json!({}), Duration::from_millis(50), None)
            .await;
        assert_eq!(
            reply,
            Err(RpcError::Timeout {
                method: "slow".into(),
                after: Duration::from_millis(50)
            })
        );
        assert_eq!(peer.shared.pending.len(), 0);
        let asked = remote.next().await;
        assert_eq!(asked.method.as_deref(), Some("slow"));
        peer.notify("cancel", &json!({"id": 1})).unwrap();
        assert_eq!(remote.next().await.method.as_deref(), Some("cancel"));
    }

    #[tokio::test]
    async fn dropping_the_last_peer_ends_the_reader() {
        let (peer, mut inbound, mut remote) = pair();
        let other = peer.clone();
        drop(peer);
        other.notify("still here", &json!({})).unwrap();
        assert_eq!(remote.next().await.method.as_deref(), Some("still here"));
        drop(other);
        let end = tokio::time::timeout(LIMIT, inbound.recv())
            .await
            .expect("the reader ends");
        assert!(end.is_none());
        let eof = tokio::time::timeout(LIMIT, remote.lines.next())
            .await
            .expect("the write side closes")
            .expect("no read error");
        assert_eq!(eof, Line::Eof);
    }

    #[tokio::test]
    async fn requests_and_notices_from_the_other_side_come_in_and_are_answered() {
        let (peer, mut inbound, mut remote) = pair();
        remote
            .say(json!({"jsonrpc": "2.0", "method": "note", "params": {"n": 1}}))
            .await;
        remote.write.write_all(b"not json\n[1,2]\n").await.unwrap();
        remote
            .say(json!({"jsonrpc": "2.0", "id": "q1", "method": "ask"}))
            .await;
        let first = tokio::time::timeout(LIMIT, inbound.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first,
            Inbound::Notification {
                method: "note".into(),
                params: json!({"n": 1})
            }
        );
        let second = tokio::time::timeout(LIMIT, inbound.recv())
            .await
            .unwrap()
            .unwrap();
        let Inbound::Request { id, method, params } = second else {
            panic!("expected a request, got {second:?}");
        };
        assert_eq!((method.as_str(), params), ("ask", Value::Null));
        peer.respond(&id, &json!({"ok": true})).unwrap();
        peer.respond_err(&id, -32601, "no").unwrap();
        let answer = remote.next().await;
        assert_eq!(answer.id, Some(Id::Str("q1".into())));
        assert_eq!(answer.result, Some(json!({"ok": true})));
        let refusal = remote.next().await;
        assert_eq!(
            refusal.error.map(|e| (e.code, e.message)),
            Some((-32601, "no".into()))
        );
    }

    #[tokio::test]
    async fn a_request_is_answered_with_its_id_exactly_as_it_was_sent() {
        let (peer, mut inbound, mut remote) = pair();
        for id in [json!("901"), json!(null), json!([1])] {
            remote
                .say(json!({"jsonrpc": "2.0", "id": id, "method": "ask"}))
                .await;
            let asked = tokio::time::timeout(LIMIT, inbound.recv())
                .await
                .unwrap()
                .unwrap();
            let Inbound::Request { id: got, .. } = asked else {
                panic!("expected a request, got {asked:?}");
            };
            peer.respond(&got, &json!({})).unwrap();
            let answer = tokio::time::timeout(LIMIT, remote.lines.next())
                .await
                .unwrap()
                .unwrap();
            let Line::Message(bytes) = answer else {
                panic!("expected a line, got {answer:?}");
            };
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(answer["id"], id);
        }
    }

    #[tokio::test]
    async fn an_over_long_line_ends_the_connection() {
        let (peer, _inbound, mut remote) = pair_with(PeerConfig {
            line_max: 64,
            ..config(None)
        });
        let waiting = peer.issue("x", &json!({})).unwrap();
        remote.write.write_all(&[b'x'; 200]).await.unwrap();
        let reply = tokio::time::timeout(LIMIT, waiting.reply)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            Err(RpcError::Dead(
                "the other side sent a line that is too long".into()
            ))
        );
    }

    #[tokio::test]
    async fn the_death_note_adds_the_stderr_tail() {
        let tail = StderrTail::new();
        let (peer, _inbound, _remote) = pair_with(PeerConfig {
            words: PeerWords {
                stderr_label: "server stderr:".into(),
                ..PeerWords::default()
            },
            ..config(Some(tail.clone()))
        });
        assert_eq!(peer.death_note("not dead").await, "not dead");
        peer.die("it exited".into());
        assert_eq!(peer.death_note("unused").await, "it exited");
        tail.push("panic: boom");
        assert_eq!(
            peer.death_note("unused").await,
            "it exited\nserver stderr:\npanic: boom"
        );
        let (bare, _inbound, _remote) = pair();
        bare.die("gone".into());
        assert_eq!(bare.death_note("unused").await, "gone");
    }

    #[tokio::test]
    async fn a_stalled_write_is_told_in_the_callers_words_whatever_its_text() {
        let (near, far) = tokio::io::duplex(16);
        let (read, write) = tokio::io::split(near);
        let mut cfg = config(None);
        cfg.outbox.write_timeout = Some(Duration::from_millis(100));
        cfg.words.stopped_reading = "the server stopped reading".into();
        let (peer, _inbound) = Peer::start(read, write, cfg);
        peer.notify("big", &json!({"blob": "x".repeat(4096)}))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while peer.dead().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the stalled write ends the peer");
        assert_eq!(
            peer.closed(),
            Some(Closed::WriteTimedOut(Duration::from_millis(100)))
        );
        assert_eq!(
            peer.death_note("unused").await,
            "the server stopped reading"
        );
        drop(far);
    }
}
