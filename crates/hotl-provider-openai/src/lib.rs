//! OpenAI-compatible chat-completions provider (`POST {base}/chat/completions`).
//!
//! One crate covers every endpoint speaking this dialect — OpenAI itself,
//! Groq, Together, and local servers like Ollama (`http://localhost:11434/v1`,
//! no key needed). The base URL is configurable; auth is optional for
//! non-default bases.
//!
//! **Chat Completions only.** The Responses API is a separate dialect served
//! by the sibling crate `hotl-provider-openai-responses` (select it with
//! `HOTL_MODEL=openai-responses/<model>`); it is deliberately not implemented
//! here (R3 deleted an assembler with no HTTP client behind it — see
//! `specs/exec-plans/tech-debt-tracker.md`).
//!
//! Cross-provider translation (`transform_messages`) lives
//! in this crate's converters, where the corpus says it belongs:
//! - canonical assistant blocks are Anthropic-shaped; text and tool_use map
//!   to `content` / `tool_calls`, and **foreign thinking blocks are dropped**
//!   (signed reasoning never crosses providers);
//! - tool results become one `role:"tool"` message per result;
//! - responses map back to canonical blocks (tool_calls → `tool_use` blocks),
//!   so a session can cross dialects mid-conversation in either direction.

#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use hotl_provider::key::KeySource;
use hotl_provider::openai_wire::{
    explicit_wanted, tool_result_text, DataUrl, ExplicitMode, MarkedText, PlainMessage,
};
use hotl_provider::{
    ArmGuard, Effort, EffortLadder, Provider, ProviderError, SamplingRequest, SseAssembler,
    StreamEvent, ToolDef,
};
use hotl_provider_http::{Dialect, HttpTransport, KeyUse};
use hotl_types::{Item, StopReason, TokenUsage, ToolResultItem, UserImage};
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::Serialize;
use serde_json::{json, Value};

#[cfg(test)]
use hotl_provider::openai_wire::TOOL_ERROR_PREFIX;

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

pub struct OpenAiCompatProvider {
    transport: HttpTransport,
    dialect: Arc<ChatDialect>,
}

#[derive(Clone)]
struct ChatDialect {
    url: String,
    legacy: Arc<AtomicBool>,
    cache_breakpoints: Option<bool>,
    breakpoints_rejected: Arc<AtomicBool>,
    reasoning_rejected: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
struct ChatCaps {
    legacy: bool,
    explicit: bool,
    reasoning: bool,
}

impl ChatDialect {
    fn wants_explicit(&self, req: &SamplingRequest) -> bool {
        explicit_wanted(
            req,
            self.cache_breakpoints,
            self.breakpoints_rejected.load(Ordering::Relaxed),
        )
    }
}

impl Dialect for ChatDialect {
    type Assembler = Assembler;
    type Caps = ChatCaps;

    fn url(&self) -> &str {
        &self.url
    }

    fn key_use(&self) -> KeyUse {
        KeyUse::Optional
    }

    fn key_hint(&self) -> &'static str {
        "OPENAI_API_KEY or [provider] api_key_helper"
    }

    fn authorize(&self, rb: reqwest::RequestBuilder, key: Option<&str>) -> reqwest::RequestBuilder {
        match key {
            Some(key) => rb.bearer_auth(key),
            None => rb,
        }
    }

    fn caps(&self, req: &SamplingRequest) -> ChatCaps {
        ChatCaps {
            legacy: self.legacy.load(Ordering::Relaxed),
            explicit: self.wants_explicit(req),
            reasoning: !self.reasoning_rejected.load(Ordering::Relaxed),
        }
    }

    fn render(&self, req: &SamplingRequest, caps: &ChatCaps) -> Bytes {
        Bytes::from(wire_body(req, caps.legacy, caps.explicit, caps.reasoning))
    }

    fn on_reject(
        &self,
        err: &ProviderError,
        req: &SamplingRequest,
        caps: &mut ChatCaps,
    ) -> Option<String> {
        if !caps.legacy && rejects_max_completion_tokens(err) {
            caps.legacy = true;
            self.legacy.store(true, Ordering::Relaxed);
            return Some(
                "endpoint predates max_completion_tokens — retrying with max_tokens".into(),
            );
        }
        if caps.explicit && hotl_provider::openai_cache::rejects_breakpoints(err) {
            caps.explicit = false;
            self.breakpoints_rejected.store(true, Ordering::Relaxed);
            return Some(
                "endpoint rejects prompt-cache breakpoints — retrying without; caching falls back to implicit"
                    .into(),
            );
        }
        if caps.reasoning && sends_reasoning(req) && rejects_reasoning(err) {
            caps.reasoning = false;
            self.reasoning_rejected.store(true, Ordering::Relaxed);
            return Some("endpoint rejects returned reasoning text — retrying without it".into());
        }
        None
    }

    fn decorate(&self, err: ProviderError) -> ProviderError {
        with_responses_hint(err)
    }

    fn assembler(&self, request_id: Option<&str>) -> Assembler {
        Assembler::with_request_id(request_id)
    }
}

impl OpenAiCompatProvider {
    pub fn new(base_url: String, key_source: Arc<dyn KeySource>) -> Self {
        Self {
            transport: HttpTransport::new(key_source),
            dialect: Arc::new(ChatDialect {
                url: format!("{}/chat/completions", base_url.trim_end_matches('/')),
                legacy: Arc::new(AtomicBool::new(false)),
                cache_breakpoints: None,
                breakpoints_rejected: Arc::new(AtomicBool::new(false)),
                reasoning_rejected: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    pub fn with_timeouts(
        mut self,
        connect: std::time::Duration,
        headers: std::time::Duration,
        stream_idle: std::time::Duration,
    ) -> Self {
        self.transport = self.transport.with_timeouts(connect, headers, stream_idle);
        self
    }

    /// Send `max_tokens` instead of `max_completion_tokens` from the first
    /// request, for an endpoint already known to be old.
    pub fn legacy_max_tokens(self) -> Self {
        self.dialect.legacy.store(true, Ordering::Relaxed);
        self
    }

    /// Force GPT-5.6 explicit cache breakpoints on or off, overriding the
    /// model-name gate (a gateway alias that hides the version, or an
    /// endpoint known to reject `prompt_cache_options`).
    pub fn cache_breakpoints(mut self, on: bool) -> Self {
        Arc::make_mut(&mut self.dialect).cache_breakpoints = Some(on);
        self
    }

    /// The three-term decision `stream()` renders under: the policy asks for
    /// markers, the probe has not latched, and the override or the name gate
    /// says the model takes them.
    pub fn wants_explicit(&self, req: &SamplingRequest) -> bool {
        self.dialect.wants_explicit(req)
    }

    /// The default spelling, no cache fields. `stream()` calls
    /// [`Self::body_for`] directly because it may re-render the body
    /// mid-loop after either probe.
    #[cfg(test)]
    fn build_body(req: &SamplingRequest) -> Value {
        Self::body_with(req, false, false, true)
    }

    /// `legacy` sends the pre-2024 `max_tokens` spelling. Older
    /// OpenAI-compatible servers (llama.cpp, older vLLM/Ollama) reject
    /// `max_completion_tokens` with a 400, and this crate advertises them.
    /// `explicit` is the 0046 GPT-5.6 cache mode; the caller decides it
    /// (model gate, policy, probe latch), the renderer only obeys.
    #[cfg(test)]
    fn body_for(req: &SamplingRequest, legacy: bool, explicit: bool) -> Value {
        Self::body_with(req, legacy, explicit, true)
    }

    #[cfg(test)]
    fn body_with(req: &SamplingRequest, legacy: bool, explicit: bool, reasoning: bool) -> Value {
        // Derived once per request from static catalog data. The compat
        // family is uncatalogued, so this fails open (images always sent) —
        // a non-vision server answers with its own 400, surfaced honestly.
        let send_images = hotl_provider::catalog::supports_images(&req.model);
        let mut messages = Vec::new();
        // The system message carries no marker: it cannot (top-level
        // instructions are not markable) and the first user marker covers it.
        if !req.system.is_empty() {
            messages.push(json!({"role": "system", "content": req.system.as_ref()}));
        }
        let turn_start = current_turn_start(&req.items);
        for (i, item) in req.items.iter().enumerate() {
            convert_item(
                item,
                &mut messages,
                send_images,
                explicit,
                reasoning && i >= turn_start,
            );
        }
        // Tail and MOIM ride after the last marker: under GPT-5.6's rules a
        // marker on either would rewrite the whole prefix every sample (0046).
        for item in req.ephemeral_tail.iter() {
            convert_item(item, &mut messages, send_images, false, reasoning);
        }
        if let Some(tc) = &req.turn_context {
            messages.push(json!({"role": "user", "content": tc}));
        }
        let mut body = json!({
            "model": req.model,
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": messages,
        });
        if legacy {
            body["max_tokens"] = json!(req.max_tokens);
        } else {
            body["max_completion_tokens"] = json!(req.max_tokens);
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(req.tools.iter().map(tool_json).collect::<Vec<_>>());
        }
        // Sent unconditionally (0045 D3): a documented OpenAI parameter the
        // compat servers ignore — a deliberate exception to byte-conservatism.
        if let Some(key) = &req.cache_key {
            body["prompt_cache_key"] = json!(key.as_ref());
        }
        // `Static` → explicit-only mode with a marker on every durable
        // user-role message when the model (or the override) says GPT-5.6+;
        // `Off` → no cache fields at all, byte-identical to the implicit wire.
        if explicit {
            body["prompt_cache_options"] = hotl_provider::openai_cache::options();
        }
        // Depth: Chat Completions carries a flattened top-level
        // `reasoning_effort`, and `thinking: false` has an exact spelling here
        // (`none`) that the Anthropic dialect has no equivalent for.
        //
        // Only spoken when the session opted into the ladder: an unconfigured
        // request keeps its old bytes even with `thinking: false`, because
        // OpenAI-compatible servers vary in how they greet an unknown key.
        if req.effort.is_some() {
            // `thinking: false` wins: it is the explicit off-switch, and `none`
            // is the rung the neutral ladder deliberately does not carry.
            let level = if !req.thinking {
                Some("none")
            } else {
                req.effort
                    .and_then(|e| OpenAiLadder.resolve(&req.model, e))
                    .map(Effort::as_str)
            };
            if let Some(level) = level {
                body["reasoning_effort"] = json!(level);
            }
        }
        body
    }
}

fn wire_body(req: &SamplingRequest, legacy: bool, explicit: bool, reasoning: bool) -> String {
    serde_json::to_string(&ChatBody::new(req, legacy, explicit, reasoning))
        .expect("a request body always serializes")
}

struct ChatBody<'a> {
    req: &'a SamplingRequest,
    legacy: bool,
    explicit: bool,
    reasoning: bool,
    send_images: bool,
    turn_start: usize,
}

impl<'a> ChatBody<'a> {
    fn new(req: &'a SamplingRequest, legacy: bool, explicit: bool, reasoning: bool) -> Self {
        Self {
            req,
            legacy,
            explicit,
            reasoning,
            send_images: hotl_provider::catalog::supports_images(&req.model),
            turn_start: current_turn_start(&req.items),
        }
    }

    fn reasoning_effort(&self) -> Option<&'static str> {
        let effort = self.req.effort?;
        if !self.req.thinking {
            return Some("none");
        }
        OpenAiLadder
            .resolve(&self.req.model, effort)
            .map(Effort::as_str)
    }
}

impl Serialize for ChatBody<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let mut map = s.serialize_map(None)?;
        let max_key = if self.legacy {
            "max_tokens"
        } else {
            "max_completion_tokens"
        };
        map.serialize_entry(max_key, &req.max_tokens)?;
        map.serialize_entry("messages", &Messages(self))?;
        map.serialize_entry("model", &req.model)?;
        if let Some(key) = &req.cache_key {
            map.serialize_entry("prompt_cache_key", key.as_ref())?;
        }
        if self.explicit {
            map.serialize_entry("prompt_cache_options", &ExplicitMode)?;
        }
        if let Some(level) = self.reasoning_effort() {
            map.serialize_entry("reasoning_effort", level)?;
        }
        map.serialize_entry("stream", &true)?;
        map.serialize_entry("stream_options", &IncludeUsage)?;
        if !req.tools.is_empty() {
            map.serialize_entry("tools", &Tools(&req.tools))?;
        }
        map.end()
    }
}

struct IncludeUsage;

impl Serialize for IncludeUsage {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(1))?;
        map.serialize_entry("include_usage", &true)?;
        map.end()
    }
}

struct Tools<'a>(&'a [ToolDef]);

impl Serialize for Tools<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct Function<'a>(&'a ToolDef);
        impl Serialize for Function<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(Some(3))?;
                map.serialize_entry("description", &self.0.description)?;
                map.serialize_entry("name", &self.0.name)?;
                map.serialize_entry("parameters", &self.0.input_schema)?;
                map.end()
            }
        }
        struct Tool<'a>(&'a ToolDef);
        impl Serialize for Tool<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(Some(2))?;
                map.serialize_entry("function", &Function(self.0))?;
                map.serialize_entry("type", "function")?;
                map.end()
            }
        }
        s.collect_seq(self.0.iter().map(Tool))
    }
}

struct Messages<'a>(&'a ChatBody<'a>);

impl Serialize for Messages<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let body = self.0;
        let req = body.req;
        let mut seq = s.serialize_seq(None)?;
        if !req.system.is_empty() {
            seq.serialize_element(&PlainMessage {
                role: "system",
                content: &req.system,
            })?;
        }
        for (i, item) in req.items.iter().enumerate() {
            chat_item(
                &mut seq,
                item,
                body.send_images,
                body.explicit,
                body.reasoning && i >= body.turn_start,
            )?;
        }
        for item in req.ephemeral_tail.iter() {
            chat_item(&mut seq, item, body.send_images, false, body.reasoning)?;
        }
        if let Some(tc) = &req.turn_context {
            seq.serialize_element(&PlainMessage {
                role: "user",
                content: tc,
            })?;
        }
        seq.end()
    }
}

fn chat_item<S: SerializeSeq>(
    seq: &mut S,
    item: &Item,
    send_images: bool,
    mark: bool,
    keep_reasoning: bool,
) -> Result<(), S::Error> {
    match item {
        Item::System { .. } | Item::Unknown => {}
        Item::User { text, images, .. } => seq.serialize_element(&UserMessage {
            text,
            images,
            with_images: send_images && !images.is_empty(),
            mark,
        })?,
        Item::Assistant { blocks, .. } => seq.serialize_element(&AssistantMessage {
            blocks,
            reasoning: if keep_reasoning {
                kept_reasoning(blocks)
            } else {
                None
            },
        })?,
        Item::ToolResults { results } => {
            let last = results.len().saturating_sub(1);
            for (i, result) in results.iter().enumerate() {
                seq.serialize_element(&ToolMessage {
                    result,
                    mark: mark && i == last,
                })?;
            }
        }
    }
    Ok(())
}

struct UserMessage<'a> {
    text: &'a str,
    images: &'a [UserImage],
    with_images: bool,
    mark: bool,
}

impl Serialize for UserMessage<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(2))?;
        if !self.with_images && !self.mark {
            let rendered =
                hotl_provider::transform::text_with_omitted_images(self.text, self.images.len());
            map.serialize_entry("content", rendered.as_ref())?;
        } else {
            map.serialize_entry("content", &UserParts(self))?;
        }
        map.serialize_entry("role", "user")?;
        map.end()
    }
}

struct UserParts<'a>(&'a UserMessage<'a>);

impl Serialize for UserParts<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let user = self.0;
        let mut seq = s.serialize_seq(None)?;
        let text = if user.with_images {
            for img in user.images {
                seq.serialize_element(&ImagePart(img))?;
            }
            std::borrow::Cow::Borrowed(user.text)
        } else {
            hotl_provider::transform::text_with_omitted_images(user.text, user.images.len())
        };
        seq.serialize_element(&MarkedText {
            kind: "text",
            text: &text,
            mark: user.mark,
        })?;
        seq.end()
    }
}

struct ImagePart<'a>(&'a UserImage);

impl Serialize for ImagePart<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct Url<'a>(&'a UserImage);
        impl Serialize for Url<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(Some(1))?;
                map.serialize_entry("url", &DataUrl(self.0))?;
                map.end()
            }
        }
        let mut map = s.serialize_map(Some(2))?;
        map.serialize_entry("image_url", &Url(self.0))?;
        map.serialize_entry("type", "image_url")?;
        map.end()
    }
}

fn text_blocks(blocks: &[Value]) -> impl Iterator<Item = &str> {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
}

fn tool_use_blocks(blocks: &[Value]) -> impl Iterator<Item = (&str, &str, &Value)> {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|b| {
            Some((
                b.get("id")?.as_str()?,
                b.get("name")?.as_str()?,
                b.get("input").unwrap_or(&Value::Null),
            ))
        })
}

struct JoinedText<'a>(&'a [Value]);

impl std::fmt::Display for JoinedText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        text_blocks(self.0).try_for_each(|t| f.write_str(t))
    }
}

impl Serialize for JoinedText<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

struct AssistantMessage<'a> {
    blocks: &'a [Value],
    reasoning: Option<(&'static str, String)>,
}

impl Serialize for AssistantMessage<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(None)?;
        if text_blocks(self.blocks).any(|t| !t.is_empty()) {
            map.serialize_entry("content", &JoinedText(self.blocks))?;
        } else {
            map.serialize_entry("content", &())?;
        }
        if let Some((field, text)) = &self.reasoning {
            map.serialize_entry(field, text)?;
        }
        map.serialize_entry("role", "assistant")?;
        if tool_use_blocks(self.blocks).next().is_some() {
            map.serialize_entry("tool_calls", &ToolCalls(self.blocks))?;
        }
        map.end()
    }
}

struct ToolCalls<'a>(&'a [Value]);

impl Serialize for ToolCalls<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct Function<'a> {
            name: &'a str,
            input: &'a Value,
        }
        impl Serialize for Function<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let arguments = serde_json::to_string(self.input).unwrap_or_else(|_| "{}".into());
                let mut map = s.serialize_map(Some(2))?;
                map.serialize_entry("arguments", &arguments)?;
                map.serialize_entry("name", self.name)?;
                map.end()
            }
        }
        struct Call<'a>((&'a str, &'a str, &'a Value));
        impl Serialize for Call<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let (id, name, input) = self.0;
                let mut map = s.serialize_map(Some(3))?;
                map.serialize_entry("function", &Function { name, input })?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("type", "function")?;
                map.end()
            }
        }
        s.collect_seq(tool_use_blocks(self.0).map(Call))
    }
}

struct ToolMessage<'a> {
    result: &'a ToolResultItem,
    mark: bool,
}

impl Serialize for ToolMessage<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let content = tool_result_text(self.result);
        let mut map = s.serialize_map(Some(3))?;
        if self.mark {
            map.serialize_entry(
                "content",
                &[MarkedText {
                    kind: "text",
                    text: &content,
                    mark: true,
                }],
            )?;
        } else {
            map.serialize_entry("content", content.as_ref())?;
        }
        map.serialize_entry("role", "tool")?;
        map.serialize_entry("tool_call_id", &self.result.tool_use_id)?;
        map.end()
    }
}

/// Real OpenAI-compatible servers accept `minimal|low|medium|high` for
/// `reasoning_effort` — no `xhigh`/`max`. Declaring only the shared rungs
/// lets the trait's default `resolve` clamp `XHigh`/`Max` to `High`.
/// (hotl's ladder has no `minimal` rung; `low` is the floor.)
pub struct OpenAiLadder;

impl EffortLadder for OpenAiLadder {
    fn rungs(&self, _model: &str) -> &'static [Effort] {
        &[Effort::Low, Effort::Medium, Effort::High]
    }
}

/// A 400/422 naming `max_completion_tokens` — the one wire error that means
/// "this server predates the parameter", not "your request is wrong".
/// Deliberately narrow: it matches on *structured API error text*, which is
/// the carve-out RELIABILITY.md allows (the rule is about model prose).
fn rejects_max_completion_tokens(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Http { status, message, .. }
            if (*status == 400 || *status == 422) && message.contains("max_completion_tokens")
    )
}

fn sends_reasoning(req: &SamplingRequest) -> bool {
    let start = current_turn_start(&req.items);
    req.items[start..]
        .iter()
        .chain(req.ephemeral_tail.iter())
        .any(|item| matches!(item.as_ref(), Item::Assistant { blocks, .. } if kept_reasoning(blocks).is_some()))
}

fn rejects_reasoning(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Http { status, message, .. }
            if (*status == 400 || *status == 422)
                && message.contains("reasoning")
                && !message.contains("reasoning_effort")
    )
}

/// A 400 whose structured message names `reasoning_effort` and
/// `/v1/responses`: OpenAI's reasoning models refusing effort next to
/// function tools on this endpoint. Like [`rejects_max_completion_tokens`],
/// deliberately narrow and matched on *structured API error text* (the
/// RELIABILITY.md carve-out). Unlike it, the fix is a different dialect, not
/// a different spelling — so the caller appends a pointer instead of
/// retrying or degrading.
fn needs_responses_dialect(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Http { status: 400, message, .. }
            if message.contains("reasoning_effort") && message.contains("/v1/responses")
    )
}

/// Append the Responses-dialect pointer to the one error it explains; every
/// other error passes through untouched.
fn with_responses_hint(err: ProviderError) -> ProviderError {
    if !needs_responses_dialect(&err) {
        return err;
    }
    match err {
        ProviderError::Http {
            status,
            message,
            retry_after,
            request_id,
        } => ProviderError::Http {
            status,
            message: format!(
                "{message} — this model speaks the Responses API; select it with \
                 HOTL_MODEL=openai-responses/<model>"
            ),
            retry_after,
            request_id,
        },
        other => other,
    }
}

#[cfg(test)]
fn tool_json(t: &ToolDef) -> Value {
    json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.input_schema}})
}

/// `mark`: put a GPT-5.6 explicit breakpoint on this item's last content
/// part. Only the durable loop ever passes `true`, so a marker on ephemeral
/// content is unrepresentable here, as on Anthropic.
const REASONING_BLOCK: &str = "reasoning_text";
const REASONING_FIELDS: [&str; 2] = ["reasoning_content", "reasoning"];
const THINKING_INDEX: usize = hotl_provider::MAX_BLOCK_INDEX + 2;

fn current_turn_start(items: &[Arc<Item>]) -> usize {
    items
        .iter()
        .rposition(|item| {
            matches!(
                item.as_ref(),
                Item::User {
                    synthetic: None,
                    ..
                }
            )
        })
        .map_or(0, |i| i + 1)
}

fn kept_reasoning(blocks: &[Value]) -> Option<(&'static str, String)> {
    let mut field = None;
    let mut text = String::new();
    for b in blocks {
        if b.get("type").and_then(Value::as_str) != Some(REASONING_BLOCK) {
            continue;
        }
        let named = b.get("field").and_then(Value::as_str);
        field = field.or_else(|| REASONING_FIELDS.into_iter().find(|f| Some(*f) == named));
        text.push_str(b.get("text").and_then(Value::as_str).unwrap_or(""));
    }
    (!text.is_empty()).then(|| (field.unwrap_or(REASONING_FIELDS[0]), text))
}

#[cfg(test)]
fn convert_item(
    item: &Item,
    out: &mut Vec<Value>,
    send_images: bool,
    mark: bool,
    keep_reasoning: bool,
) {
    match item {
        Item::System { .. } | Item::Unknown => {}
        // INVARIANT: an unmarked imageless user item stays `"content": <plain
        // string>` — byte-identical to the pre-image wire. Some OpenAI-compat
        // servers reject the array content form, so it appears only when
        // images ride or a marker needs a part to sit on. Image parts precede
        // the text part, matching the Anthropic dialect: one provider-neutral
        // ordering rule.
        Item::User { text, images, .. } => {
            let with_images = send_images && !images.is_empty();
            if !with_images && !mark {
                let rendered =
                    hotl_provider::transform::text_with_omitted_images(text, images.len());
                out.push(json!({"role": "user", "content": rendered.as_ref()}));
                return;
            }
            let mut parts: Vec<Value> = Vec::new();
            let mut text_part = if with_images {
                parts.extend(images.iter().map(|img| {
                    json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", img.media_type, img.data)
                        }
                    })
                }));
                json!({"type": "text", "text": text})
            } else {
                let rendered =
                    hotl_provider::transform::text_with_omitted_images(text, images.len());
                json!({"type": "text", "text": rendered.as_ref()})
            };
            if mark {
                text_part["prompt_cache_breakpoint"] = hotl_provider::openai_cache::breakpoint();
            }
            parts.push(text_part);
            out.push(json!({"role": "user", "content": parts}));
        }
        Item::Assistant { blocks, .. } => {
            // Named canonicalization stage: provider-bound reasoning from a
            // foreign dialect never crosses (hotl_provider::transform).
            let reasoning = if keep_reasoning {
                kept_reasoning(blocks)
            } else {
                None
            };
            let blocks = hotl_provider::transform::strip_foreign_reasoning(blocks);
            let text = hotl_types::assistant_text(&blocks);
            let tool_calls: Vec<Value> = hotl_types::assistant_tool_uses(&blocks)
                .into_iter()
                .map(|tu| {
                    json!({
                        "id": tu.id,
                        "type": "function",
                        "function": {
                            "name": tu.name,
                            "arguments": serde_json::to_string(&tu.input).unwrap_or_else(|_| "{}".into()),
                        }
                    })
                })
                .collect();
            // Thinking blocks are dropped here by construction: only text and
            // tool_use views are read.
            let mut msg = json!({"role": "assistant"});
            msg["content"] = if text.is_empty() {
                Value::Null
            } else {
                Value::String(text)
            };
            if !tool_calls.is_empty() {
                msg["tool_calls"] = json!(tool_calls);
            }
            if let Some((field, reasoning)) = reasoning {
                msg[field] = Value::String(reasoning);
            }
            out.push(msg);
        }
        Item::ToolResults { results } => {
            let last = results.len().saturating_sub(1);
            for (i, r) in results.iter().enumerate() {
                let content = if r.is_error && !r.content.starts_with(TOOL_ERROR_PREFIX) {
                    format!("{TOOL_ERROR_PREFIX}{}", r.content)
                } else {
                    r.content.clone()
                };
                // One marker per item, on the last result: a parallel batch
                // of K results can never exhaust the four write slots.
                let content = if mark && i == last {
                    json!([{
                        "type": "text",
                        "text": content,
                        "prompt_cache_breakpoint": hotl_provider::openai_cache::breakpoint(),
                    }])
                } else {
                    Value::String(content)
                };
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": r.tool_use_id,
                    "content": content,
                }));
            }
        }
    }
}

fn in_stream_status(error: &Value) -> u16 {
    let code = error.get("code");
    let code_text = code.and_then(Value::as_str);
    let code_number = code
        .and_then(Value::as_u64)
        .or_else(|| code_text.and_then(|c| c.parse().ok()));
    let kind = error.get("type").and_then(Value::as_str);
    let named = |name: &str| kind == Some(name) || code_text == Some(name);
    if code_number == Some(429) || named("rate_limit_exceeded") || named("rate_limit_error") {
        429
    } else if let Some(n @ 500..=599) = code_number {
        n as u16
    } else if named("overloaded_error") {
        529
    } else if named("server_error") {
        500
    } else {
        400
    }
}

fn map_finish(reason: &str) -> StopReason {
    match reason {
        "stop" => StopReason::EndTurn,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        _ => StopReason::Other,
    }
}

fn call_id(slot: usize, id: &str) -> String {
    if id.is_empty() {
        format!("call_hotl_{slot}")
    } else {
        id.to_owned()
    }
}

/// Folds chat-completions stream chunks into canonical blocks.
#[derive(Default)]
struct Assembler {
    text: String,
    text_started: bool,
    tools: Vec<(String, String, String)>,
    newest_slot_for_index: std::collections::HashMap<usize, usize>,
    refused: bool,
    request_id: Option<String>,
    finish: Option<StopReason>,
    usage: TokenUsage,
    got_final: bool,
    reasoning: String,
    reasoning_field: Option<&'static str>,
    reasoning_open: bool,
    cut_off_reported: std::collections::HashSet<usize>,
}

impl Assembler {
    fn with_request_id(request_id: Option<&str>) -> Self {
        Self {
            request_id: request_id.map(str::to_owned),
            ..Self::default()
        }
    }

    fn in_stream_error(&self, v: &Value, data: &str) -> Option<ProviderError> {
        let error = v.get("error")?;
        let status = match error {
            Value::Object(_) => in_stream_status(error),
            Value::String(text) if !text.is_empty() => 400,
            _ => return None,
        };
        Some(ProviderError::Http {
            status,
            message: format!(
                "in-stream error: {}",
                hotl_provider::api_error::detail(None, data)
            ),
            retry_after: None,
            request_id: self.request_id.clone(),
        })
    }

    fn open_slot(&mut self, out: &mut Vec<StreamEvent>) -> Result<usize, ProviderError> {
        let slot = self.tools.len();
        if slot >= hotl_provider::MAX_BLOCK_INDEX {
            return Err(ProviderError::Parse(format!(
                "tool call {slot} exceeds the {} block limit",
                hotl_provider::MAX_BLOCK_INDEX
            )));
        }
        self.tools
            .push((String::new(), String::new(), String::new()));
        out.push(StreamEvent::BlockStart {
            index: slot + 1,
            kind: "tool_use".into(),
        });
        Ok(slot)
    }

    fn slot_for(
        &mut self,
        call: &Value,
        out: &mut Vec<StreamEvent>,
    ) -> Result<usize, ProviderError> {
        let id = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let Some(raw) = call.get("index").and_then(Value::as_u64) else {
            return match self.tools.last() {
                Some(last) if id.is_none_or(|id| id == last.0) => Ok(self.tools.len() - 1),
                _ => self.open_slot(out),
            };
        };
        let index = hotl_provider::bounded_index(Some(raw), "tool_call index")?;
        let reuse = self
            .newest_slot_for_index
            .get(&index)
            .copied()
            .filter(|&slot| {
                let held = &self.tools[slot].0;
                match id {
                    Some(id) => held.is_empty() || held == id,
                    None => true,
                }
            });
        if let Some(slot) = reuse {
            return Ok(slot);
        }
        let slot = self.open_slot(out)?;
        self.newest_slot_for_index.insert(index, slot);
        Ok(slot)
    }

    fn report_cut_off_tools(&mut self, length_stop: bool, out: &mut Vec<StreamEvent>) {
        for (slot, (id, _, args)) in self.tools.iter().enumerate() {
            if self.cut_off_reported.contains(&slot) {
                continue;
            }
            let cut_off = if args.trim().is_empty() {
                length_stop
            } else {
                hotl_provider::repair::parse_args(args).is_some_and(|p| p.cut_off)
            };
            if cut_off {
                self.cut_off_reported.insert(slot);
                out.push(StreamEvent::ToolInputCutOff {
                    id: call_id(slot, id),
                });
            }
        }
    }

    fn close_reasoning(&mut self, out: &mut Vec<StreamEvent>) {
        if self.reasoning_open {
            self.reasoning_open = false;
            out.push(StreamEvent::BlockEnd {
                index: THINKING_INDEX,
            });
        }
    }
}

impl SseAssembler for Assembler {
    fn handle(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ProviderError::Parse(format!("bad SSE json: {e}")))?;
        if let Some(err) = self.in_stream_error(&v, data) {
            return Err(err);
        }
        let mut out = Vec::new();
        if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
            // OpenAI counts cached and written tokens INSIDE `prompt_tokens`;
            // `TokenUsage` counts both outside it (Anthropic semantics).
            let cached = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let written = u
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if let Some(n) = u.get("prompt_tokens").and_then(Value::as_u64) {
                let (input, read, creation) =
                    hotl_provider::openai_cache::carve_usage(n, cached, written);
                self.usage.input_tokens = input;
                self.usage.cache_read_input_tokens = read;
                self.usage.cache_creation_input_tokens = creation;
            }
            if let Some(n) = u.get("completion_tokens").and_then(Value::as_u64) {
                self.usage.output_tokens = n;
            }
        }
        let Some(choice) = v.pointer("/choices/0") else {
            return Ok(out);
        };
        if let Some(delta) = choice.get("delta") {
            let thought = REASONING_FIELDS.into_iter().find_map(|field| {
                let text = delta.get(field).and_then(Value::as_str)?;
                (!text.is_empty()).then_some((field, text))
            });
            if let Some((field, text)) = thought {
                self.reasoning_field.get_or_insert(field);
                if !self.reasoning_open {
                    self.reasoning_open = true;
                    out.push(StreamEvent::BlockStart {
                        index: THINKING_INDEX,
                        kind: "thinking".into(),
                    });
                }
                self.reasoning.push_str(text);
                out.push(StreamEvent::ThinkingDelta {
                    index: THINKING_INDEX,
                    text: text.to_string(),
                });
            }
            let refusal = delta
                .get("refusal")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            if refusal.is_some() {
                self.refused = true;
            }
            let answer = delta.get("content").and_then(Value::as_str).into_iter();
            for text in answer.chain(refusal) {
                if !text.is_empty() {
                    self.close_reasoning(&mut out);
                    if !self.text_started {
                        self.text_started = true;
                        out.push(StreamEvent::BlockStart {
                            index: 0,
                            kind: "text".into(),
                        });
                    }
                    self.text.push_str(text);
                    out.push(StreamEvent::TextDelta {
                        index: 0,
                        text: text.to_string(),
                    });
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                if !calls.is_empty() {
                    self.close_reasoning(&mut out);
                }
                for call in calls {
                    let idx = self.slot_for(call, &mut out)?;
                    let slot = &mut self.tools[idx];
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        if slot.0.is_empty() {
                            slot.0 = id.to_string();
                        }
                    }
                    if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                        if slot.1.is_empty() {
                            slot.1 = name.to_string();
                        } else if slot.1 != name {
                            slot.1.push_str(name);
                        }
                    }
                    if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str)
                    {
                        slot.2.push_str(args);
                        out.push(StreamEvent::ToolInputDelta {
                            index: idx + 1,
                            json: args.to_string(),
                        });
                    }
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish = Some(map_finish(reason));
            // INVARIANT (T3-14): close every block that opened. The
            // chat-completions wire has no per-block terminator, so
            // `finish_reason` is the point at which the block set is final —
            // emitted in the same order `finish()` assembles them. Enforced by
            // `every_block_start_has_a_matching_block_end`.
            self.close_reasoning(&mut out);
            if !self.got_final {
                self.report_cut_off_tools(self.finish == Some(StopReason::MaxTokens), &mut out);
                if self.text_started {
                    out.push(StreamEvent::BlockEnd { index: 0 });
                }
                for idx in 0..self.tools.len() {
                    out.push(StreamEvent::BlockEnd { index: idx + 1 });
                }
            }
            self.got_final = true;
        }
        Ok(out)
    }

    fn finish(self) -> Result<StreamEvent, ProviderError> {
        if !self.got_final {
            return Err(ProviderError::Truncated(
                "the stream ended before a finish_reason".into(),
            ));
        }
        let mut blocks = Vec::new();
        if !self.reasoning.is_empty() {
            blocks.push(json!({
                "type": REASONING_BLOCK,
                "text": self.reasoning,
                "field": self.reasoning_field.unwrap_or(REASONING_FIELDS[0]),
            }));
        }
        if !self.text.is_empty() {
            blocks.push(json!({"type": "text", "text": self.text}));
        }
        for (slot, (id, name, args)) in self.tools.iter().enumerate() {
            let input: Value = if args.trim().is_empty() {
                json!({})
            } else {
                // Arg healing (M3a): conservative repair before giving up.
                let parsed = hotl_provider::repair::parse_args(args).ok_or_else(|| {
                    ProviderError::Parse(format!("tool arguments for `{name}` didn't parse"))
                })?;
                if parsed.cut_off && !self.cut_off_reported.contains(&slot) {
                    return Err(ProviderError::Parse(format!(
                        "tool arguments for `{name}` kept arriving after the stream said it \
                         was finished, and they are cut off"
                    )));
                }
                parsed.value
            };
            let id = call_id(slot, id);
            blocks.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
        }
        let stop = if self.refused {
            StopReason::Refusal
        } else {
            self.finish.unwrap_or(StopReason::EndTurn)
        };
        Ok(StreamEvent::Completed {
            stop,
            usage: self.usage,
            blocks,
        })
    }
}

impl Provider for OpenAiCompatProvider {
    fn arm(&self) -> ArmGuard {
        self.transport.arm(self.dialect.url())
    }

    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        self.transport.stream(self.dialect.clone(), req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use hotl_types::ToolResultItem;

    /// R3/T1: the Responses-API assembler was deleted (dead code, and its two
    /// tests read as dialect coverage that did not exist). If this crate grows a
    /// Responses dialect again, it arrives with an HTTP client and an
    /// HTTP-level test, not an assembler nothing constructs.
    #[test]
    fn only_the_chat_completions_dialect_is_compiled_in() {
        let src = include_str!("lib.rs");
        // Split so this test's own source is not a match for itself.
        assert!(
            !src.contains(concat!("mod ", "responses")),
            "responses.rs is dead code — delete it or wire it to a real endpoint"
        );
    }

    /// INVARIANT (T3-13): a failed tool is legible as failed in both dialects.
    /// The chat-completions wire has no `is_error` field on a role:"tool"
    /// message, so the marker is in-band — but it must be there.
    #[test]
    fn tool_result_errors_are_legible_in_the_openai_dialect() {
        let req = SamplingRequest {
            model: "m".into(),
            max_tokens: 16,
            system: "".into(),
            items: hotl_provider::arc_items(vec![Item::ToolResults {
                results: vec![
                    ToolResultItem {
                        tool_use_id: "ok".into(),
                        content: "all good".into(),
                        is_error: false,
                    },
                    ToolResultItem {
                        tool_use_id: "bad".into(),
                        content: "No such file: a.rs. Check the path with `glob`.".into(),
                        is_error: true,
                    },
                ],
            }]),
            ephemeral_tail: std::sync::Arc::new(Vec::new()),
            tools: std::sync::Arc::from(Vec::<ToolDef>::new()),
            thinking: false,
            effort: None,
            cache: hotl_provider::CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        };
        let body = OpenAiCompatProvider::build_body(&req);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(
            msgs[0]["content"], "all good",
            "success must not be decorated"
        );
        let failed = msgs[1]["content"].as_str().unwrap();
        assert!(failed.starts_with(TOOL_ERROR_PREFIX), "{failed}");
        assert!(
            failed.contains("Check the path"),
            "the prompt content must survive: {failed}"
        );
    }

    /// 0067: a projection a Claude session wrote — items stamped with its
    /// model, signed thinking inside — renders for this dialect with no
    /// thinking anywhere: not as a block, not as prose.
    #[test]
    fn a_projection_from_an_anthropic_session_renders_without_thinking() {
        let req = SamplingRequest {
            model: "gpt-test".into(),
            max_tokens: 512,
            system: "sys".into(),
            items: hotl_provider::arc_items(vec![
                Item::User {
                    text: "hi".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                Item::Assistant {
                    blocks: vec![
                        json!({"type": "thinking", "thinking": "secret chain", "signature": "sig=="}),
                        json!({"type": "text", "text": "answer"}),
                    ],
                    model: Some("anthropic/claude-opus-5".into()),
                },
            ]),
            ephemeral_tail: hotl_provider::arc_items(vec![]),
            tools: Vec::new().into(),
            thinking: false,
            effort: None,
            cache: hotl_provider::CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        };
        let body = OpenAiCompatProvider::body_for(&req, false, false);
        let text = body.to_string();
        assert!(!text.contains("secret chain"), "{text}");
        assert!(!text.contains("thinking"), "{text}");
        assert!(
            !text.contains("claude-opus-5"),
            "the stamp is never on the wire: {text}"
        );
        assert!(text.contains("answer"));
    }

    #[test]
    fn body_shape_drops_thinking_and_splits_tool_results() {
        let req = SamplingRequest {
            model: "gpt-test".into(),
            max_tokens: 512,
            system: "sys".into(),
            items: hotl_provider::arc_items(vec![
                Item::User {
                    text: "hi".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                Item::Assistant {
                    blocks: vec![
                        // A signed Claude thinking block crossing providers: must vanish.
                        json!({"type": "thinking", "thinking": "secret chain", "signature": "sig=="}),
                        json!({"type": "text", "text": "I'll check."}),
                        json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}}),
                    ],
                    model: None,
                },
                Item::ToolResults {
                    results: vec![
                        ToolResultItem {
                            tool_use_id: "toolu_1".into(),
                            content: "out1".into(),
                            is_error: false,
                        },
                        ToolResultItem {
                            tool_use_id: "toolu_2".into(),
                            content: "out2".into(),
                            is_error: true,
                        },
                    ],
                },
            ]),
            ephemeral_tail: hotl_provider::arc_items(vec![Item::User {
                text: "<todos>\n[~] a\n</todos>".into(),
                synthetic: Some(hotl_types::SyntheticReason::Todos),
                images: Vec::new(),
            }]),
            tools: vec![ToolDef {
                name: "read".into(),
                description: "d".into(),
                input_schema: json!({"type":"object"}),
            }]
            .into(),
            thinking: true,
            effort: None,
            cache: hotl_provider::CachePolicy::Static {
                prefix_ttl: hotl_provider::CacheTtl::FiveMinutes,
            },
            turn_context: Some("<turn-context/>".into()),
            cache_key: None,
            output_format: None,
        };
        let body = OpenAiCompatProvider::build_body(&req);
        assert_eq!(
            body["messages"].as_array().unwrap().last().unwrap()["content"],
            "<turn-context/>"
        );
        let s = body.to_string();
        assert!(
            !s.contains("secret chain"),
            "foreign thinking must not cross providers"
        );
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "toolu_1");
        assert_eq!(
            msgs[2]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a\"}"
        );
        // tool results become one role:"tool" message each
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "toolu_1");
        assert_eq!(msgs[4]["role"], "tool");
        // …then the ephemeral tail as a plain user message, THEN MOIM: the
        // suffix keeps its position in this dialect even though nothing here
        // is cached explicitly.
        assert_eq!(msgs[5]["role"], "user");
        assert_eq!(msgs[5]["content"], "<todos>\n[~] a\n</todos>");
        assert_eq!(msgs[6]["content"], "<turn-context/>");
        assert_eq!(msgs.len(), 7);
        assert_eq!(body["tools"][0]["function"]["name"], "read");
    }

    #[test]
    fn a_clean_early_end_is_truncated_not_unreadable() {
        let mut a = Assembler::default();
        a.handle(r#"{"choices":[{"delta":{"content":"half"}}]}"#)
            .unwrap();
        match a.finish() {
            Err(ProviderError::Truncated(m)) => {
                assert_eq!(m, "the stream ended before a finish_reason")
            }
            other => panic!("expected a cut-off reply, got {other:?}"),
        }
    }

    /// The chat-completions twin of T2-9: `while self.tools.len() <= idx { push }`.
    #[test]
    fn an_absurd_tool_call_index_is_a_parse_error() {
        let mut a = Assembler::default();
        let data = r#"{"choices":[{"delta":{"tool_calls":[
            {"index":4000000000,"id":"c","function":{"name":"read","arguments":""}}]}}]}"#;
        assert!(matches!(a.handle(data), Err(ProviderError::Parse(_))));
    }

    /// INVARIANT (T3-14): every block the assembler opens is closed, in every
    /// dialect. `BlockEnd` is the contract's flush signal; a consumer must not
    /// have to know which provider is behind it.
    #[test]
    fn every_block_start_has_a_matching_block_end() {
        let chunks = [
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"read","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c1","function":{"name":"glob","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ];
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for c in chunks {
            events.extend(a.handle(c).unwrap());
        }
        let starts: Vec<usize> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::BlockStart { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        let ends: Vec<usize> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::BlockEnd { index } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![0, 1, 2]);
        assert_eq!(ends, vec![0, 1, 2], "every opened block must be closed");
        // And every BlockEnd follows its BlockStart.
        for i in &starts {
            let s = events
                .iter()
                .position(|e| matches!(e, StreamEvent::BlockStart { index, .. } if index == i))
                .unwrap();
            let e = events
                .iter()
                .position(|e| matches!(e, StreamEvent::BlockEnd { index } if index == i))
                .unwrap();
            assert!(s < e, "BlockEnd {i} preceded its BlockStart");
        }
    }

    /// A text-only response closes block 0 and nothing else.
    #[test]
    fn a_text_only_response_closes_exactly_one_block() {
        let mut a = Assembler::default();
        let mut events = a
            .handle(r#"{"choices":[{"delta":{"content":"hi"}}]}"#)
            .unwrap();
        events.extend(
            a.handle(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#)
                .unwrap(),
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, StreamEvent::BlockEnd { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn assembles_streamed_text_and_tool_calls() {
        let chunks = [
            r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
            r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":5}}}"#,
        ];
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for c in chunks {
            events.extend(a.handle(c).unwrap());
        }
        let StreamEvent::Completed {
            stop,
            usage,
            blocks,
        } = a.finish().unwrap()
        else {
            panic!("wrong terminal")
        };
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(usage.input_tokens, 15);
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.cache_read_input_tokens, 5);
        assert_eq!(blocks[0]["text"], "Hello");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "call_1");
        assert_eq!(blocks[1]["input"]["path"], "a.rs");
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::TextDelta { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputDelta { .. })));
    }

    fn run_chunks(chunks: &[&str]) -> (Vec<StreamEvent>, StopReason, Vec<Value>) {
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for c in chunks {
            events.extend(a.handle(c).unwrap());
        }
        let StreamEvent::Completed { stop, blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        (events, stop, blocks)
    }

    fn in_stream_status(chunk: &str) -> (u16, String) {
        match Assembler::default().handle(chunk) {
            Err(ProviderError::Http {
                status, message, ..
            }) => (status, message),
            other => panic!("expected an HTTP error, got {other:?}"),
        }
    }

    #[test]
    fn an_in_stream_error_carries_the_request_id() {
        let err = Assembler::with_request_id(Some("req-7"))
            .handle(r#"{"error":{"code":429,"message":"slow down"}}"#)
            .unwrap_err();
        match &err {
            ProviderError::Http { request_id, .. } => {
                assert_eq!(request_id.as_deref(), Some("req-7"))
            }
            other => panic!("{other:?}"),
        }
        assert!(err.to_string().ends_with(" (request-id req-7)"), "{err}");
    }

    #[test]
    fn an_in_stream_error_object_is_an_http_error_with_its_status() {
        let cases = [
            (r#"{"error":{"code":429,"message":"slow down"}}"#, 429),
            (r#"{"error":{"code":"429","message":"slow down"}}"#, 429),
            (
                r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
                429,
            ),
            (
                r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
                429,
            ),
            (r#"{"error":{"code":503,"message":"busy"}}"#, 503),
            (
                r#"{"error":{"type":"overloaded_error","message":"busy"}}"#,
                529,
            ),
            (r#"{"error":{"type":"server_error","message":"boom"}}"#, 500),
            (r#"{"error":{"code":"server_error","message":"boom"}}"#, 500),
            (
                r#"{"error":{"type":"invalid_request_error","message":"no"}}"#,
                400,
            ),
            (r#"{"error":{"code":404,"message":"no"}}"#, 400),
        ];
        for (chunk, want) in cases {
            let (status, message) = in_stream_status(chunk);
            assert_eq!(status, want, "{chunk}");
            assert!(message.starts_with("in-stream error: "), "{message}");
        }
        let (_, message) =
            in_stream_status(r#"{"choices":[],"error":{"type":"server_error","message":"boom"}}"#);
        assert_eq!(message, "in-stream error: server_error: boom");
    }

    #[test]
    fn an_in_stream_error_string_is_a_400() {
        let (status, message) = in_stream_status(r#"{"error":"the upstream went away"}"#);
        assert_eq!(status, 400);
        assert_eq!(message, "in-stream error: the upstream went away");
        assert!(Assembler::default()
            .handle(r#"{"error":"","choices":[{"delta":{"content":"hi"}}]}"#)
            .is_ok());
    }

    #[test]
    fn a_null_error_field_is_ignored() {
        let (_, stop, blocks) = run_chunks(&[
            r#"{"error":null,"choices":[{"delta":{"content":"hi"}}]}"#,
            r#"{"error":null,"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ]);
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(blocks[0]["text"], "hi");
    }

    #[test]
    fn two_whole_calls_without_an_index_stay_two_calls() {
        let (events, stop, blocks) = run_chunks(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"b","function":{"name":"glob","arguments":"{\"pattern\":\"*\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["id"], "a");
        assert_eq!(blocks[0]["name"], "read");
        assert_eq!(blocks[0]["input"]["path"], "a");
        assert_eq!(blocks[1]["id"], "b");
        assert_eq!(blocks[1]["name"], "glob");
        assert_eq!(blocks[1]["input"]["pattern"], "*");
        let starts = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::BlockStart { .. }))
            .count();
        assert_eq!(starts, 2);
    }

    #[test]
    fn a_reused_index_with_a_new_id_opens_a_new_call() {
        let (events, _, blocks) = run_chunks(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"b","function":{"name":"glob","arguments":"{\"pattern\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"*\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["id"], "a");
        assert_eq!(blocks[0]["name"], "read");
        assert_eq!(blocks[0]["input"]["path"], "a");
        assert_eq!(blocks[1]["id"], "b");
        assert_eq!(blocks[1]["name"], "glob");
        assert_eq!(blocks[1]["input"]["pattern"], "*");
        let starts: Vec<usize> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::BlockStart { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![1, 2]);
    }

    #[test]
    fn a_name_repeated_on_every_chunk_is_not_doubled() {
        let (_, _, blocks) = run_chunks(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["name"], "read");
        assert_eq!(blocks[0]["input"]["path"], "a");
        let (_, _, split) = run_chunks(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"re","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"ad","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(split[0]["name"], "read");
    }

    #[test]
    fn a_call_with_no_id_gets_a_start_event_and_a_fixed_id() {
        let chunks = [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"name":"glob","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ];
        let (events, _, blocks) = run_chunks(&chunks);
        let starts: Vec<usize> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::BlockStart { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![1, 2]);
        assert_eq!(blocks[0]["id"], "call_hotl_0");
        assert_eq!(blocks[1]["id"], "call_hotl_1");
        let (_, _, again) = run_chunks(&chunks);
        assert_eq!(again, blocks, "the same stream gives the same ids");
    }

    #[test]
    fn a_refusal_is_shown_and_stops_as_a_refusal() {
        let (events, stop, blocks) = run_chunks(&[
            r#"{"choices":[{"delta":{"refusal":"I can't "}}]}"#,
            r#"{"choices":[{"delta":{"refusal":"help with that."}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ]);
        assert_eq!(stop, StopReason::Refusal);
        assert_eq!(blocks[0]["text"], "I can't help with that.");
        let shown: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(shown, "I can't help with that.");
    }

    use std::sync::{Arc, Mutex as StdMutex};

    use hotl_provider::key::KeySource;

    const SSE_OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

    async fn tcp_double(responses: Vec<&'static str>, seen: Arc<StdMutex<Vec<String>>>) -> String {
        hotl_provider_http::test_support::tcp_double(
            responses,
            hotl_provider_http::test_support::Record::Header("authorization"),
            seen,
        )
        .await
    }

    async fn tcp_double_bodies(
        responses: Vec<&'static str>,
        seen: Arc<StdMutex<Vec<String>>>,
    ) -> String {
        hotl_provider_http::test_support::tcp_double(
            responses,
            hotl_provider_http::test_support::Record::Body,
            seen,
        )
        .await
    }

    const UNKNOWN_PARAM_400: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 85\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"Unrecognized request argument supplied: max_completion_tokens\"}}";

    /// An endpoint that predates `max_completion_tokens` gets the old spelling on
    /// a second try, rather than a dead end — the crate doc advertises Ollama.
    #[tokio::test]
    async fn an_older_endpoint_falls_back_to_max_tokens() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        const REFUSED: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nx-request-id: req-old\r\ncontent-length: 85\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"Unrecognized request argument supplied: max_completion_tokens\"}}";
        let base = tcp_double_bodies(vec![REFUSED, SSE_OK], seen.clone()).await;
        let p = OpenAiCompatProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        assert!(
            matches!(&events[0], Ok(StreamEvent::Retrying { delay_ms: 0, status: Some(400), request_id: Some(id), .. }) if id == "req-old"),
            "{events:?}"
        );
        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("max_completion_tokens"));
        assert!(bodies[1].contains("\"max_tokens\""));
        assert!(!bodies[1].contains("max_completion_tokens"));
    }

    #[tokio::test]
    async fn an_old_server_is_probed_once_per_process_not_once_per_sample() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double_bodies(vec![UNKNOWN_PARAM_400, SSE_OK, SSE_OK], seen.clone()).await;
        let p = OpenAiCompatProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        for _ in 0..2 {
            let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
            assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        }
        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        assert!(bodies[0].contains("max_completion_tokens"));
        assert!(bodies[1].contains("\"max_tokens\""));
        assert!(bodies[2].contains("\"max_tokens\""));
        assert!(!bodies[2].contains("max_completion_tokens"));
    }

    /// The one 400 whose fix is a different dialect gains the pointer to it
    /// — surfaced, never retried or degraded (plan 0031 task 7) — while a
    /// plain 400 stays untouched.
    #[tokio::test]
    async fn a_reasoning_effort_400_carries_the_responses_hint() {
        const LUNA_400: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"Function tools with reasoning_effort are not supported for gpt-5.6-luna-1 in /v1/chat/completions. Please use /v1/responses instead.\",\"type\":\"invalid_request_error\"}}";
        const PLAIN_400: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"bad schema\",\"type\":\"invalid_request_error\"}}";
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![LUNA_400, PLAIN_400], seen.clone()).await;
        let p = OpenAiCompatProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));

        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        let Some(Err(ProviderError::Http {
            status, message, ..
        })) = events.last()
        else {
            panic!("expected a terminal Http error: {events:?}");
        };
        assert_eq!(*status, 400);
        assert!(
            message.contains("HOTL_MODEL=openai-responses/<model>"),
            "{message}"
        );
        assert!(
            message.contains("reasoning_effort"),
            "the API's own sentence must survive: {message}"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "no retry, no degradation probe"
        );

        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        let Some(Err(ProviderError::Http { message, .. })) = events.last() else {
            panic!("expected a terminal Http error: {events:?}");
        };
        assert!(
            !message.contains("openai-responses"),
            "a plain 400 must not gain the hint: {message}"
        );
    }

    /// The success path over HTTP: the event sequence a consumer actually
    /// sees, including the `BlockEnd` that T3-14 was missing.
    #[tokio::test]
    async fn a_successful_stream_yields_the_full_event_sequence() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_OK], seen.clone()).await;
        let p = OpenAiCompatProvider::new(
            base,
            Arc::new(hotl_provider::key::StaticKey(Some("k".into()))),
        );
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert_eq!(*seen.lock().unwrap(), vec!["Bearer k"]);
        let oks: Vec<_> = events.into_iter().map(|e| e.expect("no error")).collect();
        assert!(matches!(oks[0], StreamEvent::Started { .. }));
        assert!(oks
            .iter()
            .any(|e| matches!(e, StreamEvent::BlockStart { index: 0, .. })));
        assert!(oks
            .iter()
            .any(|e| matches!(e, StreamEvent::TextDelta { text, .. } if text == "hi")));
        assert!(
            oks.iter()
                .any(|e| matches!(e, StreamEvent::BlockEnd { index: 0 })),
            "T3-14: every dialect closes its blocks"
        );
        let Some(StreamEvent::Completed {
            stop,
            usage,
            blocks,
        }) = oks.last()
        else {
            panic!("no terminal event: {oks:?}")
        };
        assert_eq!(*stop, StopReason::EndTurn);
        assert_eq!(usage.input_tokens, 1);
        assert_eq!(blocks[0]["text"], "hi");
    }

    /// The unterminated-final-line case at the HTTP layer (Task 3): a server
    /// that closes the socket right after its last `data:` line still
    /// produces a complete response.
    #[tokio::test]
    async fn a_stream_ending_without_a_trailing_newline_still_completes() {
        const SSE_NO_TRAILING_NEWLINE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}";
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_NO_TRAILING_NEWLINE], seen.clone()).await;
        let p = OpenAiCompatProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(
            matches!(events.last(), Some(Ok(StreamEvent::Completed { .. }))),
            "the terminal event was dropped with the unterminated line: {events:?}"
        );
    }

    #[tokio::test]
    async fn provider_arm_does_not_panic_against_a_refused_target() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let p = OpenAiCompatProvider::new(
            format!("http://{addr}"),
            Arc::new(hotl_provider::key::StaticKey(None)),
        );
        let guard = Provider::arm(&p);
        drop(guard);
    }

    /// The explicit opt-in skips the probe entirely.
    #[test]
    fn legacy_max_tokens_uses_the_old_spelling_from_the_start() {
        let body = OpenAiCompatProvider::body_for(&sampling_req(), true, false);
        assert_eq!(body["max_tokens"], 16);
        assert!(body.get("max_completion_tokens").is_none());
    }

    fn sampling_req() -> SamplingRequest {
        SamplingRequest {
            model: "m".into(),
            max_tokens: 16,
            system: "".into(),
            items: hotl_provider::arc_items(vec![Item::User {
                text: "hi".into(),
                synthetic: None,
                images: Vec::new(),
            }]),
            ephemeral_tail: std::sync::Arc::new(Vec::new()),
            tools: std::sync::Arc::from(Vec::<ToolDef>::new()),
            thinking: false,
            effort: None,
            cache: hotl_provider::CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        }
    }

    /// Sent unconditionally (D3): `prompt_cache_key` is a documented OpenAI
    /// parameter and the compat servers hotl names ignore unknown fields.
    #[test]
    fn the_session_cache_key_rides_prompt_cache_key() {
        let mut req = sampling_req();
        req.cache_key = Some("01J0SESSIONULID".into());
        let body = OpenAiCompatProvider::body_for(&req, false, false);
        assert_eq!(body["prompt_cache_key"], "01J0SESSIONULID");
        req.cache_key = None;
        let body = OpenAiCompatProvider::body_for(&req, false, false);
        assert!(body.get("prompt_cache_key").is_none());
    }

    fn user(text: &str) -> Item {
        Item::User {
            text: text.into(),
            synthetic: None,
            images: Vec::new(),
        }
    }

    fn todos(text: &str) -> Item {
        Item::User {
            text: text.into(),
            synthetic: Some(hotl_types::SyntheticReason::Todos),
            images: Vec::new(),
        }
    }

    fn tool_use(id: &str) -> Item {
        Item::Assistant {
            blocks: vec![json!({"type": "tool_use", "id": id, "name": "read", "input": {}})],
            model: None,
        }
    }

    fn results(ids: &[&str]) -> Item {
        Item::ToolResults {
            results: ids
                .iter()
                .map(|id| ToolResultItem {
                    tool_use_id: (*id).into(),
                    content: format!("out-{id}"),
                    is_error: false,
                })
                .collect(),
        }
    }

    /// The 0046 fixture: a system message, durable history with one parallel
    /// batch, a todos tail and a MOIM.
    fn static_req() -> SamplingRequest {
        let mut req = sampling_req();
        req.model = "gpt-5.6-luna-1".into();
        req.system = "sys".into();
        req.cache = hotl_provider::CachePolicy::Static {
            prefix_ttl: hotl_provider::CacheTtl::FiveMinutes,
        };
        req.cache_key = Some("01J0SESSIONULID".into());
        req.items = hotl_provider::arc_items(vec![
            user("hi"),
            tool_use("a"),
            results(&["a1", "a2"]),
            Item::Assistant {
                blocks: vec![json!({"type": "text", "text": "done"})],
                model: None,
            },
            user("more"),
        ]);
        req.ephemeral_tail = hotl_provider::arc_items(vec![todos("<todos>\n[~] a\n</todos>")]);
        req.turn_context = Some("<turn-context now_unix_ms=\"1\"/>".into());
        req
    }

    fn markers_in(v: &Value) -> usize {
        v.to_string().matches("\"prompt_cache_breakpoint\"").count()
    }

    /// A16, on the chat wire: the twin of the Responses dialect's
    /// `explicit_breakpoints_accumulate_rather_than_roll`, and for the same
    /// reason — `prompt_cache_breakpoint` rides inside the content part, so a
    /// rolling window of four would rewrite already-cached bytes and re-bill
    /// the history every sample. Markers accumulate; they never move.
    #[test]
    fn explicit_breakpoints_accumulate_rather_than_roll() {
        let durable: Vec<Item> = (0..60)
            .flat_map(|i| {
                vec![
                    user(&format!("turn {i}")),
                    tool_use(&format!("c{i}")),
                    results(&[&format!("c{i}")]),
                ]
            })
            .collect();
        // Durable only: the tail and the MOIM ride after every marker.
        let body_of = |n: usize| {
            let mut req = static_req();
            req.items = hotl_provider::arc_items(durable[..n].to_vec());
            req.ephemeral_tail = std::sync::Arc::new(Vec::new());
            req.turn_context = None;
            OpenAiCompatProvider::body_for(&req, false, true)
        };
        let full = body_of(durable.len());
        assert_eq!(markers_in(&full), 120, "one per durable user-role message");

        let marked = |body: &Value| -> Vec<usize> {
            body["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .enumerate()
                .filter(|(_, m)| markers_in(m) > 0)
                .map(|(i, _)| i)
                .collect()
        };
        let earlier = body_of(durable.len() - 3);
        let later = body_of(durable.len());
        assert!(
            marked(&later).starts_with(&marked(&earlier)),
            "a marker moved: {:?} then {:?}",
            marked(&earlier),
            marked(&later)
        );
        let a = earlier["messages"].as_array().unwrap();
        let b = later["messages"].as_array().unwrap();
        assert!(a.iter().zip(b).all(|(x, y)| x == y), "the prefix moved");
    }

    /// D1/D2 on the chat wire: explicit-only mode, one marker on the last
    /// part of every durable user-role message, nothing on the system
    /// message, the tail or the MOIM.
    #[test]
    fn explicit_mode_marks_every_durable_user_role_message_and_nothing_ephemeral() {
        let body = OpenAiCompatProvider::body_for(&static_req(), false, true);
        assert_eq!(body["prompt_cache_options"], json!({"mode": "explicit"}));
        assert_eq!(body["prompt_cache_key"], "01J0SESSIONULID");
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 9, "{msgs:#?}");
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "sys");
        assert_eq!(msgs[1]["content"][0]["type"], "text");
        assert_eq!(msgs[1]["content"][0]["text"], "hi");
        assert_eq!(
            msgs[1]["content"][0]["prompt_cache_breakpoint"],
            json!({"mode": "explicit"})
        );
        // The batch: a1 stays a plain string, a2 (the last) carries the marker.
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["content"], "out-a1");
        assert_eq!(msgs[4]["tool_call_id"], "a2");
        assert_eq!(msgs[4]["content"][0]["type"], "text");
        assert_eq!(msgs[4]["content"][0]["text"], "out-a2");
        assert_eq!(markers_in(&msgs[4]), 1);
        assert_eq!(msgs[6]["content"][0]["text"], "more");
        assert_eq!(markers_in(&msgs[6]), 1);
        assert_eq!(msgs[7]["content"], "<todos>\n[~] a\n</todos>");
        assert_eq!(msgs[8]["content"], "<turn-context now_unix_ms=\"1\"/>");
        assert_eq!(
            markers_in(&msgs[0]) + markers_in(&msgs[7]) + markers_in(&msgs[8]),
            0
        );
        assert_eq!(markers_in(&body), 3);
    }

    /// D2: with explicit mode off, the body is today's wire byte for byte.
    #[test]
    fn a_pre_5_6_model_keeps_the_implicit_wire_byte_for_byte() {
        let mut req = static_req();
        req.model = "gpt-5.5".into();
        let body = OpenAiCompatProvider::body_for(&req, false, false);
        let expected = json!({
            "model": "gpt-5.5",
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_completion_tokens": 16,
            "prompt_cache_key": "01J0SESSIONULID",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "a", "type": "function", "function": {"name": "read", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "a1", "content": "out-a1"},
                {"role": "tool", "tool_call_id": "a2", "content": "out-a2"},
                {"role": "assistant", "content": "done"},
                {"role": "user", "content": "more"},
                {"role": "user", "content": "<todos>\n[~] a\n</todos>"},
                {"role": "user", "content": "<turn-context now_unix_ms=\"1\"/>"},
            ],
        });
        assert_eq!(body.to_string(), expected.to_string());
        assert!(!body.to_string().contains("prompt_cache_breakpoint"));
        assert!(body.get("prompt_cache_options").is_none());
    }

    /// D1: placement is append-stable across samples, markers included.
    #[test]
    fn consecutive_samples_keep_every_earlier_marker_in_place() {
        let req_n = static_req();
        let mut req_n1 = static_req();
        let mut items: Vec<Item> = req_n.items.iter().map(|i| (**i).clone()).collect();
        items.push(tool_use("b"));
        items.push(results(&["b1"]));
        req_n1.items = hotl_provider::arc_items(items);
        req_n1.ephemeral_tail = hotl_provider::arc_items(vec![todos("<todos>\n[x] a\n</todos>")]);
        req_n1.turn_context = Some("<turn-context now_unix_ms=\"2\"/>".into());

        let msgs_n = OpenAiCompatProvider::body_for(&req_n, false, true)["messages"]
            .as_array()
            .unwrap()
            .clone();
        let msgs_n1 = OpenAiCompatProvider::body_for(&req_n1, false, true)["messages"]
            .as_array()
            .unwrap()
            .clone();
        let marked = |msgs: &[Value]| -> Vec<usize> {
            msgs.iter()
                .enumerate()
                .filter(|(_, v)| markers_in(v) > 0)
                .map(|(i, _)| i)
                .collect()
        };
        let (m_n, m_n1) = (marked(&msgs_n), marked(&msgs_n1));
        assert_eq!(m_n, vec![1, 4, 6]);
        assert!(
            m_n1.starts_with(&m_n),
            "{m_n:?} is not a prefix of {m_n1:?}"
        );
        assert_eq!(m_n1, vec![1, 4, 6, 8]);
        // system + 5 items rendering as 6 messages = the durable prefix of N.
        let n = 1 + req_n.items.len() + 1;
        assert_eq!(msgs_n[..n], msgs_n1[..n]);
    }

    /// D3: the override beats the name gate in both directions; the policy
    /// beats both.
    #[test]
    fn the_override_and_the_policy_gate_the_markers() {
        let key: Arc<dyn KeySource> = Arc::new(hotl_provider::key::StaticKey(None));
        let p = |b: String| OpenAiCompatProvider::new(b, key.clone());
        let with_model = |m: &str| {
            let mut req = static_req();
            req.model = m.into();
            req
        };
        assert!(p("b".into())
            .cache_breakpoints(true)
            .wants_explicit(&with_model("sol-fast")));
        assert!(!p("b".into())
            .cache_breakpoints(false)
            .wants_explicit(&with_model("gpt-5.6")));
        let mut off = with_model("gpt-5.6");
        off.cache = hotl_provider::CachePolicy::Off;
        assert!(!p("b".into()).wants_explicit(&off));
        assert!(!p("b".into()).wants_explicit(&with_model("gpt-5.5")));
        assert!(p("b".into()).wants_explicit(&with_model("gpt-5.6-luna-1")));
    }

    /// D5: `cache_write_tokens` is a cache write, not input.
    #[test]
    fn cache_write_tokens_land_in_cache_creation_and_leave_input() {
        let mut a = Assembler::default();
        a.handle(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#)
            .unwrap();
        a.handle(
            r#"{"choices":[],"usage":{"prompt_tokens":2600,"completion_tokens":8,"prompt_tokens_details":{"cached_tokens":2000,"cache_write_tokens":400}}}"#,
        )
        .unwrap();
        let StreamEvent::Completed { usage, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        assert_eq!(usage.input_tokens, 200);
        assert_eq!(usage.cache_read_input_tokens, 2000);
        assert_eq!(usage.cache_creation_input_tokens, 400);
        assert_eq!(usage.hit_ratio(), Some(2000.0 / 2600.0));
    }

    /// D4 on the chat wire, with both probes firing on one stream: the
    /// breakpoint 400 re-sends without cache fields, the legacy 400 then
    /// re-sends with `max_tokens` — each flips only its own flag — and the
    /// breakpoint latch survives into the next `stream()`.
    ///
    /// The request-level `prompt_cache_options` for Chat Completions is
    /// documented in the prompt-caching guide, but the API reference's
    /// request section did not render in the 2026-08-20 scrape; the live
    /// check confirms the chat twin, and this probe is the safety net.
    #[tokio::test]
    async fn a_rejected_breakpoint_probes_once_then_latches_independently_of_legacy() {
        const REJECT_400: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 97\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"Unknown parameter: 'prompt_cache_options'.\",\"type\":\"invalid_request_error\"}}";
        assert_eq!(REJECT_400.split("\r\n\r\n").nth(1).unwrap().len(), 97);
        let has_cache_fields =
            |b: &str| b.contains("prompt_cache_options") || b.contains("prompt_cache_breakpoint");
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double_bodies(
            vec![REJECT_400, UNKNOWN_PARAM_400, SSE_OK, SSE_OK],
            seen.clone(),
        )
        .await;
        let p = OpenAiCompatProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        assert!(p.wants_explicit(&static_req()));

        let events: Vec<_> = p.stream(static_req()).collect::<Vec<_>>().await;
        let oks: Vec<_> = events.into_iter().map(|e| e.expect("no error")).collect();
        assert!(
            matches!(&oks[0], StreamEvent::Retrying { reason, delay_ms: 0, status: Some(400), .. }
                if reason.contains("prompt-cache breakpoints")),
            "{oks:?}"
        );
        assert!(
            matches!(&oks[1], StreamEvent::Retrying { reason, .. }
                if reason.contains("max_completion_tokens")),
            "{oks:?}"
        );
        assert!(matches!(oks[2], StreamEvent::Started { .. }));
        {
            let bodies = seen.lock().unwrap();
            assert_eq!(bodies.len(), 3);
            assert!(has_cache_fields(&bodies[0]) && bodies[0].contains("max_completion_tokens"));
            assert!(!has_cache_fields(&bodies[1]) && bodies[1].contains("max_completion_tokens"));
            assert!(!has_cache_fields(&bodies[2]) && bodies[2].contains("\"max_tokens\""));
            assert!(bodies[2].contains("\"prompt_cache_key\""), "{}", bodies[2]);
        }

        // Latched: the second call never probes breakpoints again (the legacy
        // probe is a per-call local and fires again — tracker follow-up).
        assert!(!p.wants_explicit(&static_req()));
        let events: Vec<_> = p.stream(static_req()).collect::<Vec<_>>().await;
        assert!(
            matches!(events[0], Ok(StreamEvent::Started { .. })),
            "{events:?}"
        );
        let bodies = seen.lock().unwrap();
        assert_eq!(bodies.len(), 4);
        assert!(!has_cache_fields(&bodies[3]), "{}", bodies[3]);
    }

    /// OpenAI's `prompt_tokens` includes `cached_tokens`; `TokenUsage` counts
    /// cached tokens outside `input_tokens`, so the assembler carves them out.
    #[test]
    fn cached_tokens_are_carved_out_of_openais_input_total() {
        let mut a = Assembler::default();
        a.handle(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#)
            .unwrap();
        a.handle(
            r#"{"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":8,"prompt_tokens_details":{"cached_tokens":30}}}"#,
        )
        .unwrap();
        let StreamEvent::Completed { usage, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.cache_read_input_tokens, 30);
        assert_eq!(usage.hit_ratio(), Some(30.0 / 42.0));
    }

    #[test]
    fn effort_rides_top_level_as_reasoning_effort() {
        let mut req = sampling_req();
        req.thinking = true;
        req.effort = Some(Effort::XHigh);
        let body = OpenAiCompatProvider::build_body(&req);
        // `xhigh` is not a real OpenAI-compat rung; the ladder clamps it.
        assert_eq!(body["reasoning_effort"], "high");
    }

    /// Real servers 400 on `xhigh`/`max`; the ladder clamps down to the
    /// dialect's ceiling while the floor passes through untouched.
    #[test]
    fn max_clamps_to_high_on_the_openai_dialect() {
        let mut req = sampling_req();
        req.thinking = true;
        req.effort = Some(Effort::Max);
        let body = OpenAiCompatProvider::build_body(&req);
        assert_eq!(body["reasoning_effort"], "high");
        req.effort = Some(Effort::Low);
        let body = OpenAiCompatProvider::build_body(&req);
        assert_eq!(body["reasoning_effort"], "low");
    }

    /// The byte-identity guard.
    #[test]
    fn an_unset_effort_with_thinking_on_emits_nothing() {
        let mut req = sampling_req();
        req.thinking = true;
        let body = OpenAiCompatProvider::build_body(&req);
        assert!(body.get("reasoning_effort").is_none());
    }

    /// The shipped narrowing of the plan's 3.3: depth is only spoken about at
    /// all once the session opted into the ladder, so a `thinking: false`
    /// request that never set an effort keeps its pre-ladder bytes.
    #[test]
    fn thinking_off_alone_still_emits_nothing() {
        let req = sampling_req();
        assert!(!req.thinking && req.effort.is_none());
        let body = OpenAiCompatProvider::build_body(&req);
        assert!(body.get("reasoning_effort").is_none());
    }

    /// The off-switch wins: `none` is the rung the neutral ladder does not
    /// carry, and this dialect is the only one with a word for it.
    #[test]
    fn thinking_off_beats_a_set_effort() {
        let mut req = sampling_req();
        req.thinking = false;
        req.effort = Some(Effort::Max);
        let body = OpenAiCompatProvider::build_body(&req);
        assert_eq!(body["reasoning_effort"], "none");
    }

    /// The compat family is uncatalogued by design, so nothing gates the field.
    #[test]
    fn a_local_model_gets_the_field_too() {
        let mut req = sampling_req();
        req.model = "llama3".into();
        req.thinking = true;
        req.effort = Some(Effort::Low);
        let body = OpenAiCompatProvider::build_body(&req);
        assert_eq!(body["reasoning_effort"], "low");
    }

    /// An image-bearing user item renders as the array content form: data-URL
    /// image parts first, the text part last (the same ordering as the
    /// Anthropic dialect). Model "m" is uncatalogued → the gate fails open.
    #[test]
    fn image_parts_render_as_data_urls_before_the_text_part() {
        let mut req = sampling_req();
        req.items = hotl_provider::arc_items(vec![Item::User {
            text: "what is this?".into(),
            synthetic: None,
            images: vec![hotl_types::UserImage {
                media_type: "image/png".into(),
                data: "aW1n".into(),
            }],
        }]);
        let body = OpenAiCompatProvider::build_body(&req);
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["image_url"]["url"], "data:image/png;base64,aW1n");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "what is this?");
    }

    /// INVARIANT: an imageless user item keeps the plain-string content form,
    /// byte-identical to the pre-image wire — some OpenAI-compat servers
    /// reject array content.
    fn thought(text: &str, field: &str) -> Value {
        json!({"type": "reasoning_text", "text": text, "field": field})
    }

    fn assistant(blocks: Vec<Value>) -> Item {
        Item::Assistant {
            blocks,
            model: None,
        }
    }

    fn req_with(items: Vec<Item>) -> SamplingRequest {
        SamplingRequest {
            items: hotl_provider::arc_items(items),
            ..sampling_req()
        }
    }

    #[test]
    fn streamed_reasoning_becomes_a_block_and_thinking_events() {
        let chunks = [
            r#"{"choices":[{"delta":{"content":"","reasoning":"plan ","reasoning_details":[{"type":"reasoning.text","text":"plan "}]}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"A"}}]}"#,
            r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"read","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ];
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for c in chunks {
            events.extend(a.handle(c).unwrap());
        }
        let shape: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::BlockStart { index, kind } => Some(format!("start {kind} {index}")),
                StreamEvent::ThinkingDelta { index, text } => Some(format!("think {index} {text}")),
                StreamEvent::BlockEnd { index } => Some(format!("end {index}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            shape,
            [
                format!("start thinking {THINKING_INDEX}"),
                format!("think {THINKING_INDEX} plan "),
                format!("think {THINKING_INDEX} A"),
                format!("end {THINKING_INDEX}"),
                "start text 0".to_string(),
                "start tool_use 1".to_string(),
                "end 0".to_string(),
                "end 1".to_string(),
            ]
        );
        let StreamEvent::Completed { blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        assert_eq!(blocks[0], thought("plan A", "reasoning"));
        assert_eq!(blocks[1]["text"], "ok");
        assert_eq!(blocks[2]["type"], "tool_use");
    }

    #[test]
    fn a_cut_off_tool_call_is_reported_before_completed() {
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for line in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"path\": \"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"write","arguments":"{\"path\": \"b.rs\", \"content\": \"fn ma"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
        ] {
            events.extend(a.handle(line).unwrap());
        }
        let cut: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolInputCutOff { id } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(cut, vec!["c2"]);
        let StreamEvent::Completed { stop, blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        assert_eq!(stop, StopReason::MaxTokens);
        assert_eq!(blocks[1]["input"]["content"], "fn ma");
    }

    #[test]
    fn a_call_with_no_arguments_on_a_length_stop_is_cut_off() {
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for line in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
        ] {
            events.extend(a.handle(line).unwrap());
        }
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputCutOff { id } if id == "c1")));
    }

    #[test]
    fn a_cut_off_call_with_no_id_is_reported_under_the_id_its_block_gets() {
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for line in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"write","arguments":"{\"path\": \"b.rs\", \"content\": \"fn ma"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
        ] {
            events.extend(a.handle(line).unwrap());
        }
        let cut: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolInputCutOff { id } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let StreamEvent::Completed { blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        assert_eq!(blocks[0]["id"], "call_hotl_0");
        assert_eq!(cut, vec!["call_hotl_0"]);
    }

    #[test]
    fn a_call_with_no_arguments_on_a_tool_calls_stop_is_not_cut_off() {
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for line in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"list"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ] {
            events.extend(a.handle(line).unwrap());
        }
        assert!(!events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputCutOff { .. })));
    }

    #[test]
    fn a_stream_with_no_finish_reason_says_so() {
        let mut a = Assembler::default();
        a.handle(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"path\": \"a.rs"}}]}}]}"#)
            .unwrap();
        match a.finish() {
            Err(ProviderError::Truncated(m)) => {
                assert_eq!(m, "the stream ended before a finish_reason")
            }
            other => panic!("expected a cut-off reply, got {other:?}"),
        }
    }

    #[test]
    fn arguments_cut_off_after_the_finish_reason_are_a_parse_error() {
        let mut a = Assembler::default();
        for line in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"path\": "}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs"}}]}}]}"#,
        ] {
            a.handle(line).unwrap();
        }
        assert!(matches!(a.finish(), Err(ProviderError::Parse(_))));
    }

    #[test]
    fn reasoning_content_is_read_and_a_reasoning_only_stream_closes_its_block() {
        let mut a = Assembler::default();
        let mut events = a
            .handle(r#"{"choices":[{"delta":{"reasoning_content":"hm"}}]}"#)
            .unwrap();
        events.extend(
            a.handle(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#)
                .unwrap(),
        );
        assert!(matches!(
            events.last(),
            Some(StreamEvent::BlockEnd { index }) if *index == THINKING_INDEX
        ));
        let StreamEvent::Completed { blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        assert_eq!(blocks, vec![thought("hm", "reasoning_content")]);
    }

    #[test]
    fn a_stream_without_reasoning_stores_no_reasoning_block() {
        let mut a = Assembler::default();
        a.handle(r#"{"choices":[{"delta":{"content":"hi"}}]}"#)
            .unwrap();
        a.handle(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#)
            .unwrap();
        let StreamEvent::Completed { blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal")
        };
        assert_eq!(blocks, vec![json!({"type": "text", "text": "hi"})]);
    }

    #[test]
    fn reasoning_goes_back_under_its_wire_name_for_the_current_turn_only() {
        let req = req_with(vec![
            user("first task"),
            assistant(vec![
                thought("old thinking", "reasoning"),
                json!({"type": "text", "text": "done one"}),
            ]),
            user("second task"),
            assistant(vec![
                thought("pick ", "reasoning"),
                thought("OpDup", "reasoning"),
                json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}}),
            ]),
            results(&["t1"]),
            Item::User {
                text: "<system-reminder>note</system-reminder>".into(),
                synthetic: Some(hotl_types::SyntheticReason::SystemReminder),
                images: Vec::new(),
            },
            assistant(vec![
                thought("keep OpDup", "reasoning_content"),
                json!({"type": "text", "text": "editing"}),
            ]),
        ]);
        let body = OpenAiCompatProvider::build_body(&req);
        let assistants: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .collect();
        assert_eq!(assistants.len(), 3);
        assert!(
            assistants[0].get("reasoning").is_none(),
            "{}",
            assistants[0]
        );
        assert_eq!(assistants[1]["reasoning"], "pick OpDup");
        assert!(assistants[1]["content"].is_null());
        assert_eq!(assistants[1]["tool_calls"][0]["id"], "t1");
        assert_eq!(assistants[2]["reasoning_content"], "keep OpDup");
        assert_eq!(assistants[2]["content"], "editing");
        let text = body.to_string();
        assert!(!text.contains("old thinking"), "{text}");
        assert!(!text.contains("reasoning_text"), "{text}");
    }

    #[test]
    fn an_unknown_wire_name_falls_back_and_a_session_with_no_user_item_keeps_reasoning() {
        let req = req_with(vec![assistant(vec![
            thought("x", "content"),
            json!({"type": "text", "text": "y"}),
        ])]);
        let body = OpenAiCompatProvider::build_body(&req);
        let msg = &body["messages"][0];
        assert_eq!(msg["reasoning_content"], "x");
        assert_eq!(msg["content"], "y");
    }

    #[tokio::test]
    async fn an_endpoint_that_rejects_returned_reasoning_is_retried_without_it_and_remembered() {
        const REJECT_400: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 96\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"Unrecognized field: messages[1].reasoning\",\"type\":\"invalid_request_error\"}}";
        assert_eq!(REJECT_400.split("\r\n\r\n").nth(1).unwrap().len(), 96);
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double_bodies(vec![REJECT_400, SSE_OK, SSE_OK], seen.clone()).await;
        let p = OpenAiCompatProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        let req = || {
            req_with(vec![
                user("task"),
                assistant(vec![
                    thought("my plan", "reasoning"),
                    json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}}),
                ]),
                results(&["t1"]),
            ])
        };
        let events: Vec<_> = p.stream(req()).collect::<Vec<_>>().await;
        let oks: Vec<_> = events.into_iter().map(|e| e.expect("no error")).collect();
        assert!(
            matches!(&oks[0], StreamEvent::Retrying { reason, delay_ms: 0, status: Some(400), .. }
                if reason.contains("returned reasoning text")),
            "{oks:?}"
        );
        assert!(matches!(oks[1], StreamEvent::Started { .. }), "{oks:?}");
        let events: Vec<_> = p.stream(req()).collect::<Vec<_>>().await;
        assert!(
            matches!(events[0], Ok(StreamEvent::Started { .. })),
            "{events:?}"
        );
        let bodies = seen.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        assert!(bodies[0].contains("my plan"), "{}", bodies[0]);
        assert!(!bodies[1].contains("my plan"), "{}", bodies[1]);
        assert!(!bodies[2].contains("my plan"), "{}", bodies[2]);
    }

    #[test]
    fn a_reasoning_effort_error_is_not_read_as_rejecting_returned_reasoning() {
        let effort = ProviderError::Http {
            status: 400,
            message: "Function tools with reasoning_effort are not supported".into(),
            retry_after: None,
            request_id: None,
        };
        assert!(!rejects_reasoning(&effort));
    }

    #[test]
    fn an_imageless_user_item_stays_a_plain_string() {
        let body = OpenAiCompatProvider::build_body(&sampling_req());
        assert_eq!(body["messages"][0]["content"], "hi");
    }

    /// The gated path: images dropped, one deterministic omission note inside
    /// the plain-string content. Threaded directly through `convert_item`
    /// because no catalog row combines the OpenAI dialect with images: false.
    #[test]
    fn a_gated_model_gets_the_plain_string_with_an_omission_note() {
        let mut out = Vec::new();
        convert_item(
            &Item::User {
                text: "see [Image #1]".into(),
                synthetic: None,
                images: vec![hotl_types::UserImage {
                    media_type: "image/png".into(),
                    data: "aW1n".into(),
                }],
            },
            &mut out,
            false,
            false,
            true,
        );
        let content = out[0]["content"].as_str().unwrap();
        assert!(content.starts_with("see [Image #1]\n\n[note: 1 attached image(s)"));
    }

    mod pinned_wire {
        use super::*;
        use hotl_provider::{CachePolicy, CacheTtl};
        use hotl_types::{SyntheticReason, ToolResultItem, UserImage};
        use std::path::PathBuf;

        const MODEL: &str = "gpt-5.6-luna-1";

        fn render(req: &SamplingRequest) -> String {
            let provider = OpenAiCompatProvider::new(
                "http://127.0.0.1:9/v1".into(),
                Arc::new(hotl_provider::key::StaticKey(None)),
            );
            let explicit = provider.wants_explicit(req);
            wire_body(req, false, explicit, true)
        }

        fn user(text: &str, images: usize) -> Item {
            Item::User {
                text: text.into(),
                synthetic: None,
                images: (0..images)
                    .map(|i| UserImage {
                        media_type: "image/png".into(),
                        data: format!("aGVsbG8t{i}").into(),
                    })
                    .collect(),
            }
        }

        fn assistant(blocks: Vec<Value>) -> Item {
            Item::Assistant {
                blocks,
                model: None,
            }
        }

        fn call(id: &str, name: &str) -> Value {
            json!({"type": "tool_use", "id": id, "name": name, "input": {"path": "src/lib.rs"}})
        }

        fn results(outcomes: &[(&str, bool)]) -> Item {
            Item::ToolResults {
                results: outcomes
                    .iter()
                    .map(|(id, failed)| ToolResultItem {
                        tool_use_id: (*id).into(),
                        content: format!("output of {id} with \"quotes\" and \nnewlines"),
                        is_error: *failed,
                    })
                    .collect(),
            }
        }

        fn request(items: Vec<Item>) -> SamplingRequest {
            SamplingRequest {
                model: MODEL.into(),
                max_tokens: 4096,
                system: "you are a careful assistant".into(),
                items: hotl_provider::arc_items(items),
                ephemeral_tail: hotl_provider::arc_items(Vec::new()),
                tools: vec![
                    ToolDef {
                        name: "read".into(),
                        description: "read a file".into(),
                        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                    },
                    ToolDef {
                        name: "bash".into(),
                        description: "run a command".into(),
                        input_schema: json!({"type": "object"}),
                    },
                ]
                .into(),
                thinking: false,
                effort: None,
                cache: CachePolicy::Off,
                turn_context: None,
                cache_key: None,
                output_format: None,
            }
        }

        fn tool_turn(failed: bool) -> Vec<Item> {
            vec![
                user("read the file", 0),
                assistant(vec![
                    json!({"type": "text", "text": "reading it"}),
                    call("tu-0", "read"),
                ]),
                results(&[("tu-0", failed)]),
                user("thanks", 0),
            ]
        }

        fn long_history() -> Vec<Item> {
            let mut items = vec![user("hello with [Image #1]", 1)];
            for turn in 0..6 {
                let ids = [format!("a{turn}"), format!("b{turn}"), format!("c{turn}")];
                items.push(assistant(vec![
                    json!({"type": "text", "text": format!("step {turn}")}),
                    call(&ids[0], "read"),
                    call(&ids[1], "bash"),
                    call(&ids[2], "read"),
                ]));
                items.push(results(&[
                    (&ids[0], false),
                    (&ids[1], turn == 2),
                    (&ids[2], false),
                ]));
                if turn % 2 == 1 {
                    items.push(user(&format!("keep going {turn}"), 0));
                }
            }
            items.push(user("latest question", 0));
            items
        }

        fn pinned_requests() -> Vec<(&'static str, SamplingRequest)> {
            let mut tail = request(tool_turn(false));
            tail.ephemeral_tail = hotl_provider::arc_items(vec![Item::User {
                text: "<todos>\n[~] a\n</todos>".into(),
                synthetic: Some(SyntheticReason::Todos),
                images: Vec::new(),
            }]);
            tail.turn_context = Some("<turn-context t=1/>".into());
            let mut effort = request(tool_turn(false));
            effort.effort = Some(Effort::High);
            let mut cached = request(long_history());
            cached.cache = CachePolicy::Static {
                prefix_ttl: CacheTtl::FiveMinutes,
            };
            vec![
                ("plain-text", request(vec![user("plain", 0)])),
                (
                    "text-and-two-images",
                    request(vec![user("look at [Image #1] and [Image #2]", 2)]),
                ),
                ("tool-call-and-result", request(tool_turn(false))),
                ("failed-tool-result", request(tool_turn(true))),
                (
                    "three-result-batch",
                    request(vec![
                        user("run all three", 0),
                        assistant(vec![
                            call("t0", "read"),
                            call("t1", "bash"),
                            call("t2", "read"),
                        ]),
                        results(&[("t0", false), ("t1", false), ("t2", false)]),
                    ]),
                ),
                ("ephemeral-tail-and-turn-context", tail),
                ("effort-without-thinking", effort),
                ("static-cache-with-markers", cached),
            ]
        }

        fn odd_corners() -> Vec<SamplingRequest> {
            let mut out = Vec::new();
            let mut mixed = request(vec![
                Item::System {
                    text: "ignored".into(),
                },
                Item::Unknown,
                user("start", 0),
                assistant(vec![
                    json!({"type": "reasoning_text", "text": "first ", "field": "reasoning"}),
                    json!({"type": "reasoning_text", "text": "second"}),
                    json!({"type": "thinking", "thinking": "secret", "signature": "sig=="}),
                    json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "gAAA=="}),
                    json!({"type": "tool_use", "id": "c1", "name": "read", "input": {"path": "a\"b.rs", "n": [1, 2.5, null]}}),
                    json!({"type": "tool_use", "id": "c2", "name": "bash"}),
                    json!({"type": "tool_use"}),
                    json!({"type": "text"}),
                    json!({"type": "text", "text": ""}),
                    json!({"no_type": true}),
                ]),
                Item::ToolResults {
                    results: vec![
                        ToolResultItem {
                            tool_use_id: "c1".into(),
                            content: "[tool_error] already marked".into(),
                            is_error: true,
                        },
                        ToolResultItem {
                            tool_use_id: "c2".into(),
                            content: "".into(),
                            is_error: true,
                        },
                    ],
                },
                Item::ToolResults {
                    results: Vec::new(),
                },
                assistant(vec![
                    json!({"type": "reasoning_text", "text": "empty answer", "field": "reasoning_content"}),
                ]),
                user("unicode \u{1F600} \t tab", 2),
                assistant(vec![
                    json!({"type": "reasoning_text", "text": "kept", "field": "reasoning_content"}),
                    json!({"type": "text", "text": "a "}),
                    json!({"type": "text", "text": "b"}),
                ]),
                Item::User {
                    text: "<todos/>".into(),
                    synthetic: Some(SyntheticReason::Todos),
                    images: Vec::new(),
                },
                assistant(vec![
                    json!({"type": "reasoning_text", "text": "after synthetic"}),
                ]),
            ]);
            mixed.cache = CachePolicy::Static {
                prefix_ttl: CacheTtl::OneHour,
            };
            mixed.cache_key = Some("01J0SESSION".into());
            mixed.ephemeral_tail = hotl_provider::arc_items(vec![
                user("tail with an image", 1),
                assistant(vec![
                    json!({"type": "reasoning_text", "text": "tail thought"}),
                ]),
                results(&[("t9", true), ("t10", false)]),
            ]);
            mixed.turn_context = Some("<turn-context \"q\"/>".into());
            out.push(mixed.clone());
            let mut bare = mixed.clone();
            bare.system = "".into();
            bare.tools = Vec::new().into();
            bare.cache_key = None;
            bare.turn_context = None;
            out.push(bare);
            for &effort in hotl_provider::ALL_EFFORTS {
                for thinking in [false, true] {
                    let mut r = request(tool_turn(false));
                    r.effort = Some(effort);
                    r.thinking = thinking;
                    out.push(r);
                }
            }
            let mut thinking_only = request(tool_turn(true));
            thinking_only.thinking = true;
            out.push(thinking_only);
            out
        }

        #[test]
        fn rendered_bytes_match_the_value_tree_reference() {
            let corpus = pinned_requests()
                .into_iter()
                .map(|(_, req)| req)
                .chain(odd_corners());
            let mut checked = 0;
            for req in corpus {
                for legacy in [false, true] {
                    for explicit in [false, true] {
                        for reasoning in [false, true] {
                            let want = serde_json::to_string(&OpenAiCompatProvider::body_with(
                                &req, legacy, explicit, reasoning,
                            ))
                            .unwrap();
                            assert_eq!(wire_body(&req, legacy, explicit, reasoning), want);
                            let mut body = ChatBody::new(&req, legacy, explicit, reasoning);
                            body.send_images = false;
                            let mut reference = Vec::new();
                            if !req.system.is_empty() {
                                reference.push(
                                    json!({"role": "system", "content": req.system.as_ref()}),
                                );
                            }
                            for (i, item) in req.items.iter().enumerate() {
                                convert_item(
                                    item,
                                    &mut reference,
                                    false,
                                    explicit,
                                    reasoning && i >= body.turn_start,
                                );
                            }
                            for item in req.ephemeral_tail.iter() {
                                convert_item(item, &mut reference, false, false, reasoning);
                            }
                            if let Some(tc) = &req.turn_context {
                                reference.push(json!({"role": "user", "content": tc}));
                            }
                            assert_eq!(
                                serde_json::to_string(&Messages(&body)).unwrap(),
                                serde_json::to_string(&reference).unwrap()
                            );
                            checked += 1;
                        }
                    }
                }
            }
            assert!(checked > 100, "the corpus covers {checked} renders");
        }

        fn golden_dir() -> PathBuf {
            PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it"))
                .join("tests")
                .join("golden")
        }

        #[test]
        fn request_bytes_match_the_pinned_files() {
            let update = std::env::var("UPDATE_WIRE_GOLDEN").as_deref() == Ok("1");
            let mut changed = Vec::new();
            for (name, req) in pinned_requests() {
                let path = golden_dir().join(format!("{name}.json"));
                let want = render(&req);
                let have = std::fs::read_to_string(&path).unwrap_or_default();
                if have == want {
                    continue;
                }
                if update {
                    std::fs::create_dir_all(golden_dir()).unwrap();
                    std::fs::write(&path, &want).unwrap();
                    continue;
                }
                changed.push(name);
            }
            assert!(
                changed.is_empty(),
                "the request bytes changed for {changed:?}. If that is on purpose, regenerate: \
                 UPDATE_WIRE_GOLDEN=1 cargo nextest run -p {} request_bytes_match_the_pinned_files",
                env!("CARGO_PKG_NAME")
            );
        }

        #[tokio::test]
        async fn a_retry_resends_the_same_bytes() {
            const RETRY_500: &str = "HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom";
            let req = pinned_requests()
                .into_iter()
                .find(|(name, _)| *name == "tool-call-and-result")
                .map(|(_, req)| req)
                .expect("the pinned case exists");
            let pinned = render(&req);
            let seen = Arc::new(StdMutex::new(Vec::new()));
            let base = hotl_provider_http::test_support::tcp_double(
                vec![RETRY_500, SSE_OK],
                hotl_provider_http::test_support::Record::Body,
                seen.clone(),
            )
            .await;
            let p = OpenAiCompatProvider::new(
                base,
                Arc::new(hotl_provider::key::StaticKey(Some("k".into()))),
            );
            let events: Vec<_> = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                p.stream(req).collect::<Vec<_>>(),
            )
            .await
            .expect("the stream ends");
            assert!(
                events.iter().all(Result::is_ok),
                "the retry succeeded: {events:?}"
            );
            let bodies = seen.lock().unwrap().clone();
            assert_eq!(bodies.len(), 2, "one 500, one retry");
            assert_eq!(bodies[0], bodies[1], "the retry sent the same bytes");
            assert_eq!(bodies[0], pinned, "the bytes are the pinned rendering");
        }
    }
}
