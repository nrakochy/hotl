//! Hand-run the scripted Anthropic SSE server (0074 T4):
//!
//! ```sh
//! cargo run -p hotl-testkit --example fake_anthropic -- [--strict] script.jsonl
//! # prints http://127.0.0.1:PORT, then serves until ctrl-c
//! ANTHROPIC_API_KEY=x HOTL_ANTHROPIC_BASE_URL=http://127.0.0.1:PORT hotl -p "go"
//! ```
//!
//! `script.jsonl` is one reply per line, a direct mapping onto the fake's
//! builders — no second format:
//!
//! ```text
//! {"text": "hello"}
//! {"thinking": "hmm", "text": "then this"}
//! {"tool_use": {"id": "t1", "name": "bash", "input": {"command": "ls"}}}
//! {"tool_use": {"id": "t2", "name": "write", "input": {"path": "big.txt", "content": "…"}}, "chunk_bytes": 1024, "per_chunk_ms": 1000}
//! {"route": "child-A", "text": "the child's answer", "after_ms": 3000}
//! {"text": "priced", "usage": {"input": 20, "output": 9, "cache_read": 300, "cache_5m": 150, "cache_1h": 300}}
//! {"http_error": 529, "kind": "overloaded_error"}
//! {"http_error": 429, "kind": "rate_limit_error", "retry_after": 7}
//! {"text": "cut off", "truncate_after": 3}
//! {"text": "broken", "error_after": 2, "error_kind": "overloaded_error"}
//! {"text": "late", "headers_after_ms": 2000}
//! {"tool_use": {"id": "t3", "name": "write", "input": {"path": "a.txt", "content": "…"}}, "chunk_bytes": 64, "stop_reason": "max_tokens"}
//! {"text": "no", "stop_reason": "refusal"}
//! {"text": "h\u00e9llo", "split_at": [120]}
//! {"raw_bytes": [101, 118, 101, 110, 116, 58, 32, 255, 10, 10]}
//! {"text": "with pings", "pings": true}
//! ```
//!
//! Every error reply carries a `request-id` header; `retry_after` adds a
//! `retry-after` header in seconds. `truncate_after` closes the socket after
//! that many frames with no `message_stop`; `error_after` sends an `error`
//! frame of `error_kind` after that many frames, then closes.
//! `headers_after_ms` holds back the status line of any reply, an error
//! included. `stop_reason` sets `max_tokens`, `refusal` or `pause_turn`;
//! `max_tokens` with `chunk_bytes` sends only the first half of the tool
//! call's JSON. `split_at` writes the stream in pieces at those byte offsets
//! of the body. `raw_bytes` sends those bytes as the body, valid UTF-8 or
//! not. `pings` puts a `ping` frame between events.
//!
//! `--strict` answers 400 `invalid_request_error` to a request the real API
//! would refuse, naming the rule, and prints `fake strict: <rule>` to stderr.
//!
//! A line with `route` is tried first against any request whose body
//! contains it (consumed on first match); every other line joins the queue
//! in order; when both run out, a short text reply.

use std::time::Duration;

use hotl_testkit::fake_anthropic::{self as fake, FakeAnthropic, Message, Reply, Script, Usage};
use serde_json::Value;

fn message(line: &Value) -> Option<Message> {
    let mut parts: Vec<Message> = Vec::new();
    if let Some(t) = line.get("thinking").and_then(Value::as_str) {
        parts.push(fake::thinking(t));
    }
    if let Some(t) = line.get("text").and_then(Value::as_str) {
        parts.push(fake::text(t));
    }
    if let Some(tu) = line.get("tool_use") {
        let id = tu.get("id").and_then(Value::as_str).unwrap_or("t1");
        let name = tu.get("name").and_then(Value::as_str).unwrap_or("bash");
        let input = tu
            .get("input")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));
        let m = match line.get("chunk_bytes").and_then(Value::as_u64) {
            Some(bytes) => fake::tool_use_streamed(
                id,
                name,
                input,
                bytes as usize,
                Duration::from_millis(
                    line.get("per_chunk_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                ),
            ),
            None => fake::tool_use(id, name, input),
        };
        parts.push(m);
    }
    if parts.is_empty() {
        return None;
    }
    let mut m = fake::batch(parts);
    if let Some(u) = line.get("usage") {
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        m = m.with_usage(Usage {
            input: n("input"),
            output: n("output"),
            cache_read: n("cache_read"),
            cache_5m: n("cache_5m"),
            cache_1h: n("cache_1h"),
        });
    }
    if let Some(ms) = line.get("after_ms").and_then(Value::as_u64) {
        m = m.after(Duration::from_millis(ms));
    }
    if let Some(ms) = line.get("pace_ms").and_then(Value::as_u64) {
        m = m.paced(Duration::from_millis(ms));
    }
    if let Some(reason) = line.get("stop_reason").and_then(Value::as_str) {
        m = m.stop_reason(reason);
    }
    if line.get("pings").and_then(Value::as_bool) == Some(true) {
        m = m.with_pings();
    }
    Some(m)
}

fn faulted(line: &Value, m: Message) -> Reply {
    let n = |k: &str| line.get(k).and_then(Value::as_u64);
    if let Some(after) = n("truncate_after") {
        return fake::truncated(m, after as usize);
    }
    if let Some(after) = n("error_after") {
        let kind = line
            .get("error_kind")
            .and_then(Value::as_str)
            .unwrap_or("api_error");
        return fake::stream_error(m, after as usize, kind);
    }
    if let Some(at) = line.get("split_at").and_then(Value::as_array) {
        let at = at.iter().filter_map(Value::as_u64).map(|i| i as usize);
        return fake::split_writes(m, at.collect());
    }
    m.into()
}

fn reply(line: &Value) -> Option<Reply> {
    let r = if let Some(status) = line.get("http_error").and_then(Value::as_u64) {
        let kind = line
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("api_error");
        match line.get("retry_after").and_then(Value::as_u64) {
            Some(secs) => fake::http_error_retry_after(status as u16, kind, secs),
            None => fake::http_error(status as u16, kind),
        }
    } else if let Some(bytes) = line.get("raw_bytes").and_then(Value::as_array) {
        fake::raw_bytes(
            bytes
                .iter()
                .filter_map(Value::as_u64)
                .map(|b| b as u8)
                .collect(),
        )
    } else {
        faulted(line, message(line)?)
    };
    Some(match line.get("headers_after_ms").and_then(Value::as_u64) {
        Some(ms) => fake::slow_headers(Duration::from_millis(ms), r),
        None => r,
    })
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let strict = args.iter().any(|a| a == "--strict");
    let path = args
        .into_iter()
        .find(|a| a != "--strict")
        .unwrap_or_else(|| {
            eprintln!("usage: fake_anthropic [--strict] <script.jsonl>");
            std::process::exit(2);
        });
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!("{path}: {e}");
        std::process::exit(2);
    });
    let mut script = Script::default();
    if strict {
        script = script.strict();
    }
    for (n, raw) in text.lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let line: Value = serde_json::from_str(raw).unwrap_or_else(|e| {
            eprintln!("{path}:{}: {e}", n + 1);
            std::process::exit(2);
        });
        let Some(r) = reply(&line) else {
            eprintln!("{path}:{}: no reply in this line", n + 1);
            std::process::exit(2);
        };
        match line.get("route").and_then(Value::as_str) {
            Some(needle) => script = script.route(needle, r),
            None => script = script.then(r),
        }
    }
    let fake = FakeAnthropic::start(script).await;
    println!("{}", fake.base_url());
    let _ = tokio::signal::ctrl_c().await;
    eprintln!("{} request(s) served", fake.request_count());
}
