//! A scripted Anthropic SSE server on loopback (0074 T2): replays frames with
//! per-frame delays, routes a request by its body, carries the 5m/1h cache
//! usage fields, and records every request body. Hand-rolled HTTP/1.1 on
//! `tokio::net::TcpListener`, like the provider crates' own doubles — no HTTP
//! crate, no network beyond `127.0.0.1`, no credentials.
//!
//! The wire is built by hand, not by round-tripping the parser's types: a
//! fake that shares the parser's types cannot catch the parser misreading
//! the wire. The real parser is the oracle in this module's tests only.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One SSE frame: `event: <event>\ndata: <json>\n\n`, written after `delay`.
#[derive(Clone, Debug)]
pub struct Frame {
    pub event: &'static str,
    pub data: Value,
    pub delay: Duration,
}

/// What `message_start`/`message_delta` report. Zeros when unspecified; the
/// flat `cache_creation_input_tokens` is always the two buckets' sum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_5m: u64,
    pub cache_1h: u64,
}

#[derive(Clone, Debug)]
enum Block {
    Text(String),
    Thinking(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
        /// `Some((chunk_bytes, per_chunk_delay))` streams the input JSON in
        /// pieces — the 0062/184 shape; `None` sends it in one delta.
        chunked: Option<(usize, Duration)>,
    },
}

/// One assistant message the fake will stream. Build with [`text`],
/// [`thinking`], [`tool_use`], [`tool_use_streamed`] or [`batch`].
#[derive(Clone, Debug)]
pub struct Message {
    blocks: Vec<Block>,
    usage: Usage,
    /// Delay before the first frame (a slow model, a child that takes 3 s).
    first_delay: Duration,
    /// Delay before every frame.
    pace: Duration,
    stop: Option<String>,
    pings: bool,
}

impl Message {
    fn new(block: Block) -> Self {
        Self {
            blocks: vec![block],
            usage: Usage::default(),
            first_delay: Duration::ZERO,
            pace: Duration::ZERO,
            stop: None,
            pings: false,
        }
    }

    pub fn stop_reason(mut self, reason: &str) -> Self {
        self.stop = Some(reason.into());
        self
    }

    pub fn with_pings(mut self) -> Self {
        self.pings = true;
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    /// Wait this long before the first frame.
    pub fn after(mut self, delay: Duration) -> Self {
        self.first_delay = delay;
        self
    }

    /// Wait this long before every frame.
    pub fn paced(mut self, delay: Duration) -> Self {
        self.pace = delay;
        self
    }

    /// Deterministic ids and one delta per block: transcripts stay stable.
    pub fn frames(&self) -> Vec<Frame> {
        let mut out = Vec::new();
        let mut push = |event: &'static str, data: Value, delay: Duration| {
            out.push(Frame { event, data, delay });
        };
        let stop = match &self.stop {
            Some(reason) => reason.as_str(),
            None if self
                .blocks
                .iter()
                .any(|b| matches!(b, Block::ToolUse { .. })) =>
            {
                "tool_use"
            }
            None => "end_turn",
        };
        let cut_tool_input = stop == "max_tokens";
        push(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_smoke",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-smoke",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.usage.input,
                        "cache_read_input_tokens": self.usage.cache_read,
                        "cache_creation_input_tokens": self.usage.cache_5m + self.usage.cache_1h,
                        "cache_creation": {
                            "ephemeral_5m_input_tokens": self.usage.cache_5m,
                            "ephemeral_1h_input_tokens": self.usage.cache_1h
                        },
                        "output_tokens": 0
                    }
                }
            }),
            self.first_delay + self.pace,
        );
        for (index, block) in self.blocks.iter().enumerate() {
            match block {
                Block::Text(t) => {
                    push(
                        "content_block_start",
                        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
                        self.pace,
                    );
                    push(
                        "content_block_delta",
                        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": t}}),
                        self.pace,
                    );
                }
                Block::Thinking(t) => {
                    push(
                        "content_block_start",
                        json!({"type": "content_block_start", "index": index, "content_block": {"type": "thinking", "thinking": ""}}),
                        self.pace,
                    );
                    push(
                        "content_block_delta",
                        json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": t}}),
                        self.pace,
                    );
                    push(
                        "content_block_delta",
                        json!({"type": "content_block_delta", "index": index, "delta": {"type": "signature_delta", "signature": "sig_smoke"}}),
                        self.pace,
                    );
                }
                Block::ToolUse {
                    id,
                    name,
                    input,
                    chunked,
                } => {
                    push(
                        "content_block_start",
                        json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
                        self.pace,
                    );
                    let text = input.to_string();
                    match chunked {
                        Some((bytes, delay)) => {
                            let mut rest = text.as_str();
                            if cut_tool_input {
                                let mut half = rest.len() / 2;
                                while !rest.is_char_boundary(half) {
                                    half -= 1;
                                }
                                rest = &rest[..half];
                            }
                            while !rest.is_empty() {
                                let mut cut = (*bytes).min(rest.len());
                                while !rest.is_char_boundary(cut) {
                                    cut -= 1;
                                }
                                let (head, tail) = rest.split_at(cut);
                                push(
                                    "content_block_delta",
                                    json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": head}}),
                                    *delay + self.pace,
                                );
                                rest = tail;
                            }
                        }
                        None => push(
                            "content_block_delta",
                            json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": text}}),
                            self.pace,
                        ),
                    }
                }
            }
            push(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": index}),
                self.pace,
            );
        }
        push(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": self.usage.output}}),
            self.pace,
        );
        push("message_stop", json!({"type": "message_stop"}), self.pace);
        if !self.pings {
            return out;
        }
        let mut with_pings = Vec::with_capacity(out.len() * 2);
        for (i, frame) in out.into_iter().enumerate() {
            if i > 0 {
                with_pings.push(Frame {
                    event: "ping",
                    data: json!({"type": "ping"}),
                    delay: Duration::ZERO,
                });
            }
            with_pings.push(frame);
        }
        with_pings
    }
}

pub fn frame_bytes(frame: &Frame) -> String {
    format!("event: {}\ndata: {}\n\n", frame.event, frame.data)
}

pub fn text(s: &str) -> Message {
    Message::new(Block::Text(s.into()))
}

pub fn thinking(s: &str) -> Message {
    Message::new(Block::Thinking(s.into()))
}

pub fn tool_use(id: &str, name: &str, input: Value) -> Message {
    Message::new(Block::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
        chunked: None,
    })
}

/// The input JSON arrives in `chunk_bytes` pieces, `per_chunk` apart: a 12 KB
/// input at 1 KB per second is a 12 s write.
pub fn tool_use_streamed(
    id: &str,
    name: &str,
    input: Value,
    chunk_bytes: usize,
    per_chunk: Duration,
) -> Message {
    Message::new(Block::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
        chunked: Some((chunk_bytes.max(1), per_chunk)),
    })
}

/// Several blocks in one message (a parallel tool batch). Usage and delays
/// come from the first.
pub fn batch(messages: Vec<Message>) -> Message {
    let mut iter = messages.into_iter();
    let mut first = iter.next().expect("a batch has at least one message");
    for m in iter {
        first.blocks.extend(m.blocks);
    }
    first
}

/// What one request gets back.
#[derive(Clone, Debug)]
pub enum Reply {
    Stream(Message),
    /// An Anthropic error envelope with this status, for retry paths.
    HttpError {
        status: u16,
        kind: String,
        retry_after: Option<u64>,
    },
    Truncated {
        message: Message,
        after_frames: usize,
    },
    StreamError {
        message: Message,
        after_frames: usize,
        kind: String,
    },
    SlowHeaders {
        delay: Duration,
        reply: Box<Reply>,
    },
    SplitWrites {
        message: Message,
        at: Vec<usize>,
    },
    RawBytes(Vec<u8>),
}

impl From<Message> for Reply {
    fn from(m: Message) -> Self {
        Reply::Stream(m)
    }
}

pub fn http_error(status: u16, kind: &str) -> Reply {
    Reply::HttpError {
        status,
        kind: kind.into(),
        retry_after: None,
    }
}

pub fn http_error_retry_after(status: u16, kind: &str, seconds: u64) -> Reply {
    Reply::HttpError {
        status,
        kind: kind.into(),
        retry_after: Some(seconds),
    }
}

pub fn truncated(message: Message, after_frames: usize) -> Reply {
    Reply::Truncated {
        message,
        after_frames,
    }
}

pub fn stream_error(message: Message, after_frames: usize, kind: &str) -> Reply {
    Reply::StreamError {
        message,
        after_frames,
        kind: kind.into(),
    }
}

pub fn slow_headers(delay: Duration, reply: impl Into<Reply>) -> Reply {
    Reply::SlowHeaders {
        delay,
        reply: Box::new(reply.into()),
    }
}

pub fn split_writes(message: Message, at: Vec<usize>) -> Reply {
    Reply::SplitWrites { message, at }
}

pub fn raw_bytes(bytes: Vec<u8>) -> Reply {
    Reply::RawBytes(bytes)
}

pub const SPLIT_PAUSE: Duration = Duration::from_millis(20);

const STREAM_HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";

/// How a route picks its request.
#[derive(Clone, Debug)]
pub enum Match {
    BodyContains(String),
}

/// Routes first (consumed on first match, so a parent's follow-up that quotes
/// a child's text falls through), then the queue by ordinal, then `default`.
#[derive(Clone, Debug)]
pub struct Script {
    pub routes: Vec<(Match, Reply)>,
    pub queue: VecDeque<Reply>,
    pub default: Reply,
    pub strict: bool,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            queue: VecDeque::new(),
            default: text("ok").into(),
            strict: false,
        }
    }
}

impl Script {
    pub fn queue(replies: Vec<Reply>) -> Self {
        Self {
            queue: replies.into(),
            ..Self::default()
        }
    }

    pub fn route(mut self, needle: &str, reply: impl Into<Reply>) -> Self {
        self.routes
            .push((Match::BodyContains(needle.into()), reply.into()));
        self
    }

    pub fn strict(mut self) -> Self {
        self.strict = true;
        self
    }

    pub fn then(mut self, reply: impl Into<Reply>) -> Self {
        self.queue.push_back(reply.into());
        self
    }

    fn pick(&mut self, body: &str) -> Reply {
        if let Some(i) = self.routes.iter().position(|(m, _)| match m {
            Match::BodyContains(s) => body.contains(s.as_str()),
        }) {
            return self.routes.remove(i).1;
        }
        self.queue
            .pop_front()
            .unwrap_or_else(|| self.default.clone())
    }
}

struct State {
    script: Script,
    bodies: Vec<String>,
    rejections: Vec<String>,
}

/// The running server. Dropping it stops the accept loop.
pub struct FakeAnthropic {
    base: String,
    state: Arc<Mutex<State>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for FakeAnthropic {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl FakeAnthropic {
    /// Bind `127.0.0.1:0` and serve on the current runtime.
    pub async fn start(script: Script) -> FakeAnthropic {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let state = Arc::new(Mutex::new(State {
            script,
            bodies: Vec::new(),
            rejections: Vec::new(),
        }));
        let st = Arc::clone(&state);
        let accept = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve_one(sock, Arc::clone(&st)));
            }
        });
        FakeAnthropic {
            base,
            state,
            accept,
        }
    }

    /// `http://127.0.0.1:PORT` — what `[provider] base_url` takes.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Every raw request body, in arrival order.
    pub fn bodies(&self) -> Vec<String> {
        self.state.lock().expect("fake mutex").bodies.clone()
    }

    /// The bodies, parsed.
    pub fn requests(&self) -> Vec<Value> {
        self.bodies()
            .iter()
            .filter_map(|b| serde_json::from_str(b).ok())
            .collect()
    }

    pub fn request_count(&self) -> usize {
        self.state.lock().expect("fake mutex").bodies.len()
    }

    pub fn rejections(&self) -> Vec<String> {
        self.state.lock().expect("fake mutex").rejections.clone()
    }
}

fn has_header(head: &str, name: &str) -> bool {
    head.lines().skip(1).any(|l| {
        l.split_once(':')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case(name) && !v.trim().is_empty())
    })
}

fn content_is_empty(content: Option<&Value>) -> bool {
    match content {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        Some(_) => false,
    }
}

fn blocks(content: Option<&Value>) -> &[Value] {
    content
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn cache_markers(body: &Value) -> usize {
    let marked = |v: &Value| usize::from(v.get("cache_control").is_some());
    let in_blocks = |list: &[Value]| -> usize {
        list.iter()
            .map(|b| marked(b) + blocks(b.get("content")).iter().map(marked).sum::<usize>())
            .sum()
    };
    let system = in_blocks(blocks(body.get("system")));
    let tools = blocks(body.get("tools")).iter().map(marked).sum::<usize>();
    let messages = blocks(body.get("messages"))
        .iter()
        .map(|m| in_blocks(blocks(m.get("content"))))
        .sum::<usize>();
    system + tools + messages
}

pub fn strict_rule_broken(head: &str, body: &str) -> Option<String> {
    if !has_header(head, "x-api-key") && !has_header(head, "authorization") {
        return Some("x-api-key header is missing".into());
    }
    if !has_header(head, "anthropic-version") {
        return Some("anthropic-version header is missing".into());
    }
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return Some("the request body is not JSON".into());
    };
    let messages = blocks(body.get("messages"));
    if let Some(first) = messages.first() {
        if first.get("role").and_then(Value::as_str) != Some("user") {
            return Some("the first message is not from the user".into());
        }
    }
    for (i, m) in messages.iter().enumerate() {
        let last_assistant =
            i + 1 == messages.len() && m.get("role").and_then(Value::as_str) == Some("assistant");
        if !last_assistant && content_is_empty(m.get("content")) {
            return Some(format!("message {i} has empty content"));
        }
    }
    for (i, m) in messages.iter().enumerate() {
        if m.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(next) = messages.get(i + 1) else {
            continue;
        };
        let answered: Vec<&str> = if next.get("role").and_then(Value::as_str) == Some("user") {
            blocks(next.get("content"))
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .filter_map(|b| b.get("tool_use_id").and_then(Value::as_str))
                .collect()
        } else {
            Vec::new()
        };
        for call in blocks(m.get("content")) {
            if call.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            if !answered.contains(&id) {
                return Some(format!(
                    "tool_use {id} has no tool_result in the next user message"
                ));
            }
        }
    }
    let markers = cache_markers(&body);
    if markers > 4 {
        return Some(format!("more than four cache_control markers ({markers})"));
    }
    None
}

async fn write_error(
    sock: &mut tokio::net::TcpStream,
    status: u16,
    kind: &str,
    message: &str,
    retry_after: Option<u64>,
    request_number: usize,
) {
    let payload = json!({"type": "error", "error": {"type": kind, "message": message}}).to_string();
    let retry = retry_after
        .map(|s| format!("retry-after: {s}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{retry}request-id: req_fake_{request_number}\r\nconnection: close\r\n\r\n",
        payload.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(payload.as_bytes()).await;
}

async fn write_frames(sock: &mut tokio::net::TcpStream, frames: Vec<Frame>) {
    // No content-length: the body ends when the socket closes, so each
    // frame can be written and flushed after its own delay.
    if sock.write_all(STREAM_HEAD).await.is_err() {
        return;
    }
    for frame in frames {
        if !frame.delay.is_zero() {
            tokio::time::sleep(frame.delay).await;
        }
        if sock
            .write_all(frame_bytes(&frame).as_bytes())
            .await
            .is_err()
        {
            return;
        }
        let _ = sock.flush().await;
    }
}

async fn serve_one(mut sock: tokio::net::TcpStream, state: Arc<Mutex<State>>) {
    // Read to the header break, take content-length, read exactly that many.
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let body_at = loop {
        let Ok(n) = sock.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..body_at]).to_string();
    if !head.starts_with("POST ") {
        let _ = sock
            .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
            .await;
        let _ = sock.shutdown().await;
        return;
    }
    let len: usize = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split_once(':'))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < body_at + len {
        let Ok(n) = sock.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[body_at..]).to_string();
    let picked = {
        let mut st = state.lock().expect("fake mutex");
        st.bodies.push(body.clone());
        let number = st.bodies.len();
        let broken = if st.script.strict {
            strict_rule_broken(&head, &body)
        } else {
            None
        };
        match broken {
            Some(rule) => {
                eprintln!("fake strict: {rule}");
                st.rejections.push(rule.clone());
                Err((rule, number))
            }
            None => Ok((st.script.pick(&body), number)),
        }
    };
    let (mut reply, request_number) = match picked {
        Ok(picked) => picked,
        Err((rule, number)) => {
            write_error(
                &mut sock,
                400,
                "invalid_request_error",
                &format!("fake strict: {rule}"),
                None,
                number,
            )
            .await;
            let _ = sock.shutdown().await;
            return;
        }
    };
    while let Reply::SlowHeaders {
        delay,
        reply: inner,
    } = reply
    {
        tokio::time::sleep(delay).await;
        reply = *inner;
    }
    match reply {
        Reply::HttpError {
            status,
            kind,
            retry_after,
        } => {
            write_error(
                &mut sock,
                status,
                &kind,
                &format!("fake: {kind}"),
                retry_after,
                request_number,
            )
            .await;
        }
        Reply::Stream(message) => write_frames(&mut sock, message.frames()).await,
        Reply::Truncated {
            message,
            after_frames,
        } => {
            let mut frames = message.frames();
            frames.truncate(after_frames);
            write_frames(&mut sock, frames).await;
        }
        Reply::StreamError {
            message,
            after_frames,
            kind,
        } => {
            let mut frames = message.frames();
            frames.truncate(after_frames);
            frames.push(Frame {
                event: "error",
                data: json!({"type": "error", "error": {"type": kind, "message": format!("fake: {kind}")}}),
                delay: Duration::ZERO,
            });
            write_frames(&mut sock, frames).await;
        }
        Reply::SplitWrites { message, mut at } => {
            let body: Vec<u8> = message
                .frames()
                .iter()
                .flat_map(|f| frame_bytes(f).into_bytes())
                .collect();
            at.retain(|&i| i > 0 && i < body.len());
            at.sort_unstable();
            at.dedup();
            let _ = sock.set_nodelay(true);
            if sock.write_all(STREAM_HEAD).await.is_err() {
                return;
            }
            let _ = sock.flush().await;
            let mut from = 0;
            for cut in at.into_iter().chain(std::iter::once(body.len())) {
                if from > 0 {
                    tokio::time::sleep(SPLIT_PAUSE).await;
                }
                if sock.write_all(&body[from..cut]).await.is_err() {
                    return;
                }
                let _ = sock.flush().await;
                from = cut;
            }
        }
        Reply::RawBytes(bytes) => {
            let _ = sock.write_all(STREAM_HEAD).await;
            let _ = sock.write_all(&bytes).await;
        }
        Reply::SlowHeaders { .. } => unreachable!("unwrapped above"),
    }
    let _ = sock.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use hotl_provider::{Provider, SamplingRequest, StreamEvent};
    use hotl_provider_anthropic::AnthropicProvider;
    use hotl_types::{Item, StopReason};

    fn provider(base: &str) -> AnthropicProvider {
        AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(Some("x".into()))))
            .with_base_url(base)
    }

    fn req(text: &str) -> SamplingRequest {
        SamplingRequest {
            model: "claude-smoke".into(),
            max_tokens: 64,
            system: "sys".into(),
            items: hotl_provider::arc_items(vec![Item::User {
                text: text.into(),
                synthetic: None,
                images: Vec::new(),
            }]),
            ephemeral_tail: Arc::new(Vec::new()),
            tools: Arc::from(Vec::new()),
            thinking: false,
            effort: None,
            cache: hotl_provider::CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        }
    }

    async fn completed(base: &str, text: &str) -> (StopReason, hotl_types::TokenUsage, Vec<Value>) {
        let events: Vec<_> = provider(base).stream(req(text)).collect().await;
        for e in &events {
            assert!(e.is_ok(), "{events:?}");
        }
        events
            .into_iter()
            .find_map(|e| match e {
                Ok(StreamEvent::Completed {
                    stop,
                    usage,
                    blocks,
                }) => Some((stop, usage, blocks)),
                _ => None,
            })
            .expect("a Completed event")
    }

    #[hotl_test_macros::test]
    async fn fake_frames_parse_through_the_real_sse_assembler() {
        let fake = FakeAnthropic::start(Script::queue(vec![
            text("hello there").into(),
            tool_use("t1", "read", json!({"path": "a.rs"})).into(),
            thinking("hmm").into(),
            batch(vec![
                tool_use("t1", "spawn", json!({"task": "A"})),
                tool_use("t2", "spawn", json!({"task": "B"})),
            ])
            .into(),
            tool_use_streamed(
                "t9",
                "write",
                json!({"path": "big.txt", "content": "x".repeat(3000)}),
                1024,
                Duration::ZERO,
            )
            .into(),
        ]))
        .await;
        let (stop, _, blocks) = completed(fake.base_url(), "one").await;
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "hello there");

        let (stop, _, blocks) = completed(fake.base_url(), "two").await;
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(blocks[0]["type"], "tool_use");
        assert_eq!(blocks[0]["id"], "t1");
        assert_eq!(blocks[0]["input"]["path"], "a.rs");

        let (_, _, blocks) = completed(fake.base_url(), "three").await;
        assert_eq!(blocks[0]["type"], "thinking");

        let (stop, _, blocks) = completed(fake.base_url(), "four").await;
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[1]["id"], "t2");

        let (_, _, blocks) = completed(fake.base_url(), "five").await;
        assert_eq!(
            blocks[0]["input"]["content"].as_str().map(str::len),
            Some(3000),
            "chunks reassemble"
        );
    }

    #[hotl_test_macros::test]
    async fn fake_routes_a_child_request_by_body() {
        let fake = FakeAnthropic::start(
            Script::queue(vec![text("from the queue").into()]).route("child-A", text("routed")),
        )
        .await;
        // The child's own request carries its task text: routed, and the
        // route is consumed.
        let (_, _, b) = completed(fake.base_url(), "task: child-A").await;
        assert_eq!(b[0]["text"], "routed");
        // The parent's follow-up quotes the child's text: falls through.
        let (_, _, b) = completed(fake.base_url(), "results: child-A said routed").await;
        assert_eq!(b[0]["text"], "from the queue");
        // Both exhausted: the default.
        let (_, _, b) = completed(fake.base_url(), "anything").await;
        assert_eq!(b[0]["text"], "ok");
    }

    #[hotl_test_macros::test]
    async fn fake_paces_frames_by_delay() {
        let fake = FakeAnthropic::start(Script::queue(vec![text("slow")
            .paced(Duration::from_millis(60))
            .into()]))
        .await;
        let started = std::time::Instant::now();
        let (_, _, b) = completed(fake.base_url(), "x").await;
        let took = started.elapsed();
        assert_eq!(b[0]["text"], "slow");
        // Six frames at 60 ms: at least 300 ms, and well under the 2 s a slow
        // box would still pass.
        assert!(took >= Duration::from_millis(300), "{took:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    #[hotl_test_macros::test]
    async fn fake_usage_carries_both_cache_ttls() {
        let fake = FakeAnthropic::start(Script::queue(vec![text("u")
            .with_usage(Usage {
                input: 20,
                output: 9,
                cache_read: 300,
                cache_5m: 150,
                cache_1h: 300,
            })
            .into()]))
        .await;
        let (_, usage, _) = completed(fake.base_url(), "x").await;
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.cache_read_input_tokens, 300);
        assert_eq!(usage.cache_creation_input_tokens, 450, "{usage:?}");
        let frames = text("u")
            .with_usage(Usage {
                cache_5m: 150,
                cache_1h: 300,
                ..Default::default()
            })
            .frames();
        let start = &frames[0].data["message"]["usage"];
        assert_eq!(start["cache_creation"]["ephemeral_5m_input_tokens"], 150);
        assert_eq!(start["cache_creation"]["ephemeral_1h_input_tokens"], 300);
    }

    #[hotl_test_macros::test]
    async fn fake_records_every_body_in_order() {
        let fake = FakeAnthropic::start(Script::default()).await;
        completed(fake.base_url(), "first").await;
        completed(fake.base_url(), "second").await;
        assert_eq!(fake.request_count(), 2);
        let reqs = fake.requests();
        assert_eq!(reqs[0]["model"], "claude-smoke");
        assert!(fake.bodies()[0].contains("first") && fake.bodies()[1].contains("second"));
    }

    #[hotl_test_macros::test]
    async fn fake_http_error_drives_the_retry_path() {
        let fake = FakeAnthropic::start(Script::queue(vec![
            http_error(529, "overloaded_error"),
            text("after").into(),
        ]))
        .await;
        let events: Vec<_> = provider(fake.base_url()).stream(req("x")).collect().await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                Ok(StreamEvent::Retrying {
                    status: Some(529),
                    ..
                })
            )),
            "{events:?}"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, Ok(StreamEvent::Completed { .. }))));
        assert_eq!(fake.request_count(), 2);
    }

    struct Raw {
        head: String,
        body: Vec<u8>,
        first_byte: Duration,
        took: Duration,
    }

    async fn raw(base: &str) -> Raw {
        raw_post(base, "", "{}").await
    }

    async fn raw_post(base: &str, headers: &str, body: &str) -> Raw {
        let addr = base.trim_start_matches("http://");
        let mut sock = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nhost: fake\r\n{headers}content-length: {}\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(request.as_bytes())
            .await
            .expect("write request");
        let started = std::time::Instant::now();
        let mut all = Vec::new();
        let mut first_byte = None;
        let mut chunk = [0u8; 4096];
        let read_all = async {
            loop {
                let n = sock.read(&mut chunk).await.expect("read");
                if n == 0 {
                    break;
                }
                first_byte.get_or_insert_with(|| started.elapsed());
                all.extend_from_slice(&chunk[..n]);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), read_all)
            .await
            .expect("the fake closes the socket");
        let took = started.elapsed();
        let at = all
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("a header break")
            + 4;
        Raw {
            head: String::from_utf8(all[..at].to_vec()).expect("ascii head"),
            body: all[at..].to_vec(),
            first_byte: first_byte.expect("some bytes"),
            took,
        }
    }

    fn events_of(body: &[u8]) -> Vec<(String, Value)> {
        let text = std::str::from_utf8(body).expect("utf-8 body");
        assert!(text.ends_with("\n\n"), "{text:?}");
        text.split("\n\n")
            .filter(|f| !f.is_empty())
            .map(|f| {
                let (event, data) = f.split_once('\n').expect("two lines");
                (
                    event
                        .strip_prefix("event: ")
                        .expect("event line")
                        .to_string(),
                    serde_json::from_str(data.strip_prefix("data: ").expect("data line"))
                        .expect("json data"),
                )
            })
            .collect()
    }

    fn names(events: &[(String, Value)]) -> Vec<&str> {
        events.iter().map(|(e, _)| e.as_str()).collect()
    }

    #[hotl_test_macros::test]
    async fn fake_truncated_closes_after_n_frames_without_message_stop() {
        let fake = FakeAnthropic::start(Script::queue(vec![truncated(text("cut"), 3)])).await;
        let raw = raw(fake.base_url()).await;
        assert!(raw.head.starts_with("HTTP/1.1 200 OK\r\n"), "{}", raw.head);
        let events = events_of(&raw.body);
        assert_eq!(
            names(&events),
            [
                "message_start",
                "content_block_start",
                "content_block_delta"
            ]
        );
        assert_eq!(events[2].1["delta"]["text"], "cut");
    }

    #[hotl_test_macros::test]
    async fn fake_stream_error_sends_an_error_frame_mid_stream_then_closes() {
        let fake = FakeAnthropic::start(Script::queue(vec![stream_error(
            text("half"),
            2,
            "overloaded_error",
        )]))
        .await;
        let raw = raw(fake.base_url()).await;
        let events = events_of(&raw.body);
        assert_eq!(
            names(&events),
            ["message_start", "content_block_start", "error"]
        );
        assert_eq!(events[2].1["type"], "error");
        assert_eq!(events[2].1["error"]["type"], "overloaded_error");
        assert_eq!(events[2].1["error"]["message"], "fake: overloaded_error");
    }

    #[hotl_test_macros::test]
    async fn fake_slow_headers_hold_back_the_status_line() {
        let fake = FakeAnthropic::start(Script::queue(vec![slow_headers(
            Duration::from_millis(300),
            text("late"),
        )]))
        .await;
        let raw = raw(fake.base_url()).await;
        assert!(
            raw.first_byte >= Duration::from_millis(300),
            "{:?}",
            raw.first_byte
        );
        assert!(raw.head.starts_with("HTTP/1.1 200 OK\r\n"), "{}", raw.head);
        assert_eq!(
            names(&events_of(&raw.body)).last().copied(),
            Some("message_stop")
        );
    }

    #[hotl_test_macros::test]
    async fn fake_http_error_sends_retry_after_and_a_request_id() {
        let fake = FakeAnthropic::start(Script::queue(vec![
            http_error_retry_after(429, "rate_limit_error", 7),
            http_error(500, "api_error"),
        ]))
        .await;
        let first = raw(fake.base_url()).await;
        assert!(first.head.starts_with("HTTP/1.1 429 "), "{}", first.head);
        assert!(
            first.head.contains("\r\nretry-after: 7\r\n"),
            "{}",
            first.head
        );
        assert!(
            first.head.contains("\r\nrequest-id: req_fake_1\r\n"),
            "{}",
            first.head
        );
        let body: Value = serde_json::from_slice(&first.body).expect("json body");
        assert_eq!(body["error"]["type"], "rate_limit_error");
        let second = raw(fake.base_url()).await;
        assert!(second.head.starts_with("HTTP/1.1 500 "), "{}", second.head);
        assert!(!second.head.contains("retry-after"), "{}", second.head);
        assert!(
            second.head.contains("\r\nrequest-id: req_fake_2\r\n"),
            "{}",
            second.head
        );
    }

    #[hotl_test_macros::test]
    async fn fake_stop_reason_max_tokens_cuts_a_streamed_tool_call_short() {
        let input = json!({"path": "a.txt", "content": "y".repeat(40)});
        let fake = FakeAnthropic::start(Script::queue(vec![tool_use_streamed(
            "t1",
            "write",
            input.clone(),
            8,
            Duration::ZERO,
        )
        .stop_reason("max_tokens")
        .into()]))
        .await;
        let raw = raw(fake.base_url()).await;
        let events = events_of(&raw.body);
        let sent: String = events
            .iter()
            .filter_map(|(_, d)| d["delta"]["partial_json"].as_str())
            .collect();
        let whole = input.to_string();
        assert!(
            whole.starts_with(&sent) && sent.len() < whole.len(),
            "{sent}"
        );
        assert!(serde_json::from_str::<Value>(&sent).is_err(), "{sent}");
        let delta = events
            .iter()
            .find(|(e, _)| e == "message_delta")
            .expect("message_delta");
        assert_eq!(delta.1["delta"]["stop_reason"], "max_tokens");
        assert_eq!(names(&events).last().copied(), Some("message_stop"));
        for reason in ["refusal", "pause_turn"] {
            let frames = text("t").stop_reason(reason).frames();
            let delta = frames
                .iter()
                .find(|f| f.event == "message_delta")
                .expect("message_delta");
            assert_eq!(delta.data["delta"]["stop_reason"], reason);
        }
    }

    #[hotl_test_macros::test]
    async fn fake_split_writes_cut_a_character_across_two_writes() {
        let message = text("h\u{e9}llo");
        let whole: Vec<u8> = message
            .frames()
            .iter()
            .flat_map(|f| frame_bytes(f).into_bytes())
            .collect();
        let at = whole
            .windows(2)
            .position(|w| w == "\u{e9}".as_bytes())
            .expect("the two-byte character")
            + 1;
        assert!(std::str::from_utf8(&whole[..at]).is_err());
        let fake = FakeAnthropic::start(Script::queue(vec![split_writes(message, vec![at])])).await;
        let raw = raw(fake.base_url()).await;
        assert_eq!(raw.body, whole);
        assert!(raw.took >= SPLIT_PAUSE, "{:?}", raw.took);
        assert_eq!(
            names(&events_of(&raw.body)).last().copied(),
            Some("message_stop")
        );
    }

    #[hotl_test_macros::test]
    async fn fake_raw_bytes_are_sent_as_given_even_when_not_utf8() {
        let bytes = b"event: content_block_delta\ndata: \xff\xfe\n\n".to_vec();
        let fake = FakeAnthropic::start(Script::queue(vec![raw_bytes(bytes.clone())])).await;
        let raw = raw(fake.base_url()).await;
        assert!(
            raw.head.contains("content-type: text/event-stream"),
            "{}",
            raw.head
        );
        assert_eq!(raw.body, bytes);
        assert!(std::str::from_utf8(&raw.body).is_err());
    }

    #[hotl_test_macros::test]
    async fn fake_pings_fall_between_events() {
        let fake = FakeAnthropic::start(Script::queue(vec![text("p").with_pings().into()])).await;
        let raw = raw(fake.base_url()).await;
        let events = events_of(&raw.body);
        let all = names(&events);
        let real: Vec<&str> = all.iter().copied().filter(|e| *e != "ping").collect();
        assert_eq!(
            real,
            names(&events_of(&{
                text("p")
                    .frames()
                    .iter()
                    .flat_map(|f| frame_bytes(f).into_bytes())
                    .collect::<Vec<u8>>()
            }))
        );
        for (i, name) in all.iter().enumerate() {
            assert_eq!(*name == "ping", i % 2 == 1, "{all:?}");
        }
        assert_eq!(all.len(), real.len() * 2 - 1);
        assert_eq!(events[1].1, json!({"type": "ping"}));
    }

    const GOOD_HEADERS: &str = "x-api-key: k\r\nanthropic-version: 2023-06-01\r\n";

    fn user(content: Value) -> Value {
        json!({"role": "user", "content": content})
    }

    fn assistant(content: Value) -> Value {
        json!({"role": "assistant", "content": content})
    }

    fn body_of(messages: Vec<Value>) -> String {
        json!({"model": "m", "max_tokens": 8, "messages": messages}).to_string()
    }

    fn marked(text: &str) -> Value {
        json!({"type": "text", "text": text, "cache_control": {"type": "ephemeral"}})
    }

    fn strict_error(raw: &Raw) -> String {
        assert!(raw.head.starts_with("HTTP/1.1 400 "), "{}", raw.head);
        let v: Value = serde_json::from_slice(&raw.body).expect("json error body");
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        v["error"]["message"]
            .as_str()
            .expect("a message")
            .to_string()
    }

    #[hotl_test_macros::test]
    async fn fake_strict_names_the_rule_each_bad_request_breaks() {
        let tool_turn =
            assistant(json!([{"type": "tool_use", "id": "t1", "name": "bash", "input": {}}]));
        let cases: Vec<(&str, String, &str)> = vec![
            (
                "anthropic-version: 2023-06-01\r\n",
                body_of(vec![user(json!("hi"))]),
                "x-api-key header is missing",
            ),
            (
                "x-api-key: k\r\n",
                body_of(vec![user(json!("hi"))]),
                "anthropic-version header is missing",
            ),
            (
                GOOD_HEADERS,
                body_of(vec![
                    user(json!("hi")),
                    tool_turn.clone(),
                    user(json!([{"type": "text", "text": "no result"}])),
                ]),
                "tool_use t1 has no tool_result in the next user message",
            ),
            (
                GOOD_HEADERS,
                body_of(vec![user(json!("hi")), tool_turn.clone(), user(json!("plain"))]),
                "tool_use t1 has no tool_result in the next user message",
            ),
            (
                GOOD_HEADERS,
                json!({
                    "model": "m",
                    "max_tokens": 8,
                    "system": [marked("s1"), marked("s2")],
                    "tools": [{"name": "a", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
                    "messages": [user(json!([marked("u1"), marked("u2")]))],
                })
                .to_string(),
                "more than four cache_control markers (5)",
            ),
            (
                GOOD_HEADERS,
                body_of(vec![assistant(json!("hi")), user(json!("there"))]),
                "the first message is not from the user",
            ),
            (
                GOOD_HEADERS,
                body_of(vec![user(json!("")), assistant(json!("a")), user(json!("b"))]),
                "message 0 has empty content",
            ),
            (
                GOOD_HEADERS,
                body_of(vec![user(json!("a")), assistant(json!([])), user(json!("b"))]),
                "message 1 has empty content",
            ),
        ];
        let fake = FakeAnthropic::start(Script::queue(vec![text("kept").into()]).strict()).await;
        let mut expected = Vec::new();
        for (headers, body, rule) in &cases {
            let raw = raw_post(fake.base_url(), headers, body).await;
            let message = strict_error(&raw);
            assert!(message.contains(rule), "{rule:?} not in {message:?}");
            expected.push(rule.to_string());
        }
        let rejected = fake.rejections();
        assert_eq!(rejected.len(), expected.len(), "{rejected:?}");
        for (got, rule) in rejected.iter().zip(&expected) {
            assert!(got.contains(rule.as_str()), "{rule:?} not in {got:?}");
        }
        let ok = raw_post(
            fake.base_url(),
            GOOD_HEADERS,
            &body_of(vec![user(json!("hi"))]),
        )
        .await;
        assert!(ok.head.starts_with("HTTP/1.1 200 "), "{}", ok.head);
        assert!(std::str::from_utf8(&ok.body).unwrap().contains("kept"));
    }

    #[hotl_test_macros::test]
    async fn fake_strict_lets_through_what_the_real_api_accepts() {
        let fake = FakeAnthropic::start(Script::default().strict()).await;
        let bodies = vec![
            body_of(vec![
                user(json!("hi")),
                assistant(json!([
                    {"type": "text", "text": "let me look"},
                    {"type": "tool_use", "id": "t1", "name": "bash", "input": {}},
                    {"type": "tool_use", "id": "t2", "name": "read", "input": {}},
                ])),
                user(json!([
                    {"type": "tool_result", "tool_use_id": "t2", "content": "b"},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "a"},
                    {"type": "text", "text": "and this"},
                ])),
            ]),
            body_of(vec![user(json!("hi")), assistant(json!([]))]),
            body_of(vec![user(json!("hi")), assistant(json!(""))]),
            json!({
                "model": "m",
                "max_tokens": 8,
                "system": [marked("s1")],
                "tools": [{"name": "a", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
                "messages": [user(json!([marked("u1"), marked("u2")]))],
            })
            .to_string(),
        ];
        for body in &bodies {
            let raw = raw_post(fake.base_url(), GOOD_HEADERS, body).await;
            assert!(
                raw.head.starts_with("HTTP/1.1 200 "),
                "{body}: {}",
                raw.head
            );
        }
        let bearer = raw_post(
            fake.base_url(),
            "authorization: Bearer t\r\nanthropic-version: 2023-06-01\r\n",
            &body_of(vec![user(json!("hi"))]),
        )
        .await;
        assert!(bearer.head.starts_with("HTTP/1.1 200 "), "{}", bearer.head);
        assert!(fake.rejections().is_empty(), "{:?}", fake.rejections());
        assert_eq!(fake.request_count(), bodies.len() + 1);
    }

    #[hotl_test_macros::test]
    async fn fake_strict_passes_the_real_providers_tool_round_trip() {
        let fake = FakeAnthropic::start(Script::default().strict()).await;
        let mut request = req("go");
        request.items = hotl_provider::arc_items(vec![
            Item::User {
                text: "go".into(),
                synthetic: None,
                images: Vec::new(),
            },
            Item::Assistant {
                blocks: vec![json!({"type": "tool_use", "id": "t1", "name": "bash", "input": {}})],
                model: None,
            },
            Item::ToolResults {
                results: vec![hotl_types::ToolResultItem {
                    tool_use_id: "t1".into(),
                    content: "done".into(),
                    is_error: false,
                }],
            },
        ]);
        let events: Vec<_> = provider(fake.base_url()).stream(request).collect().await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(StreamEvent::Completed { .. }))),
            "{events:?} {:?}",
            fake.rejections()
        );
        assert!(fake.rejections().is_empty());
    }

    #[hotl_test_macros::test]
    async fn fake_without_strict_takes_any_request() {
        let fake = FakeAnthropic::start(Script::default()).await;
        let raw = raw_post(fake.base_url(), "", &body_of(vec![assistant(json!(""))])).await;
        assert!(raw.head.starts_with("HTTP/1.1 200 "), "{}", raw.head);
        assert!(fake.rejections().is_empty());
    }
}
