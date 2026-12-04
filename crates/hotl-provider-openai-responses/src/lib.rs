//! OpenAI **Responses API** provider (`POST {base}/responses`).
//!
//! The third wire dialect on the same `Provider`/`StreamEvent` contract as
//! the Messages dialect (`hotl-provider-anthropic`) and the chat-completions
//! dialect (`hotl-provider-openai`). Selected by
//! `HOTL_MODEL=openai-responses/<model>`, opt-in: `openai/` stays the
//! documented door for every OpenAI-compatible endpoint, because this
//! dialect exists for one reason — OpenAI's current reasoning models reject
//! `reasoning_effort` next to function tools on `/v1/chat/completions`, so
//! the effort ladder is unusable there and needs `/v1/responses`.
//!
//! Reuses the chat dialect's base-URL and key configuration
//! (`HOTL_OPENAI_BASE_URL` / `OPENAI_API_KEY` / the api-key helper): a proxy
//! that serves `/v1/chat/completions` at a base serves `/v1/responses` at
//! the same base.
//!
//! Cross-provider translation follows the corpus rule: this dialect replays
//! its own `reasoning` items verbatim (a stateless tool loop 400s without
//! them) and drops foreign signed thinking; the other dialects drop
//! `reasoning` in turn (`hotl_provider::transform::strip_foreign_reasoning`
//! and the Anthropic converter's own filter).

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
    StreamEvent, ToolDef, ALL_EFFORTS,
};
use hotl_provider_http::{Dialect, HttpTransport, KeyUse};
use hotl_types::{Item, StopReason, TokenUsage, ToolResultItem, UserImage};
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::Serialize;
use serde_json::{json, Value};

#[cfg(test)]
use hotl_provider::openai_wire::TOOL_ERROR_PREFIX;

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

pub fn wire_body(req: &SamplingRequest, explicit: bool) -> String {
    serde_json::to_string(&ResponsesBody::new(req, explicit))
        .expect("a request body always serializes")
}

struct ResponsesBody<'a> {
    req: &'a SamplingRequest,
    explicit: bool,
    send_images: bool,
}

impl<'a> ResponsesBody<'a> {
    fn new(req: &'a SamplingRequest, explicit: bool) -> Self {
        Self {
            req,
            explicit,
            send_images: hotl_provider::catalog::supports_images(&req.model),
        }
    }
}

impl Serialize for ResponsesBody<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let req = self.req;
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("include", &["reasoning.encrypted_content"])?;
        map.serialize_entry("input", &Input(self))?;
        if !req.system.is_empty() {
            map.serialize_entry("instructions", req.system.as_ref())?;
        }
        map.serialize_entry("max_output_tokens", &req.max_tokens)?;
        map.serialize_entry("model", &req.model)?;
        if let Some(key) = &req.cache_key {
            map.serialize_entry("prompt_cache_key", key.as_ref())?;
        }
        if self.explicit {
            map.serialize_entry("prompt_cache_options", &ExplicitMode)?;
        }
        if let Some(reasoning) = Reasoning::for_request(req) {
            map.serialize_entry("reasoning", &reasoning)?;
        }
        map.serialize_entry("store", &false)?;
        map.serialize_entry("stream", &true)?;
        if !req.tools.is_empty() {
            map.serialize_entry("tools", &Tools(&req.tools))?;
        }
        map.end()
    }
}

struct Reasoning {
    effort: &'static str,
    summary: bool,
}

impl Reasoning {
    fn for_request(req: &SamplingRequest) -> Option<Self> {
        let effort = req.effort?;
        if !req.thinking {
            return Some(Self {
                effort: "none",
                summary: false,
            });
        }
        ResponsesLadder
            .resolve(&req.model, effort)
            .map(|level| Self {
                effort: level.as_str(),
                summary: true,
            })
    }
}

impl Serialize for Reasoning {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("effort", self.effort)?;
        if self.summary {
            map.serialize_entry("summary", "auto")?;
        }
        map.end()
    }
}

struct Tools<'a>(&'a [ToolDef]);

impl Serialize for Tools<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct Tool<'a>(&'a ToolDef);
        impl Serialize for Tool<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(Some(4))?;
                map.serialize_entry("description", &self.0.description)?;
                map.serialize_entry("name", &self.0.name)?;
                map.serialize_entry("parameters", &self.0.input_schema)?;
                map.serialize_entry("type", "function")?;
                map.end()
            }
        }
        s.collect_seq(self.0.iter().map(Tool))
    }
}

struct Input<'a>(&'a ResponsesBody<'a>);

impl Serialize for Input<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let body = self.0;
        let mut seq = s.serialize_seq(None)?;
        for item in body.req.items.iter() {
            input_item(&mut seq, item, body.send_images, body.explicit)?;
        }
        for item in body.req.ephemeral_tail.iter() {
            input_item(&mut seq, item, body.send_images, false)?;
        }
        if let Some(tc) = &body.req.turn_context {
            seq.serialize_element(&PlainMessage {
                role: "user",
                content: tc,
            })?;
        }
        seq.end()
    }
}

fn input_item<S: SerializeSeq>(
    seq: &mut S,
    item: &Item,
    send_images: bool,
    mark: bool,
) -> Result<(), S::Error> {
    match item {
        Item::System { .. } | Item::Unknown => {}
        Item::User { text, images, .. } => seq.serialize_element(&UserInput {
            text,
            images,
            with_images: send_images && !images.is_empty(),
            mark,
        })?,
        Item::Assistant { blocks, .. } => {
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("reasoning") => seq.serialize_element(b)?,
                    Some("text") => seq.serialize_element(&AssistantMessage(
                        b.get("text").and_then(Value::as_str).unwrap_or(""),
                    ))?,
                    Some("tool_use") => seq.serialize_element(&FunctionCall(b))?,
                    _ => {}
                }
            }
        }
        Item::ToolResults { results } => {
            let last = results.len().saturating_sub(1);
            for (i, result) in results.iter().enumerate() {
                seq.serialize_element(&FunctionCallOutput {
                    result,
                    mark: mark && i == last,
                })?;
            }
        }
    }
    Ok(())
}

struct UserInput<'a> {
    text: &'a str,
    images: &'a [UserImage],
    with_images: bool,
    mark: bool,
}

impl Serialize for UserInput<'_> {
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

struct UserParts<'a>(&'a UserInput<'a>);

impl Serialize for UserParts<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let user = self.0;
        let mut seq = s.serialize_seq(None)?;
        let text = if user.with_images {
            for img in user.images {
                seq.serialize_element(&InputImage(img))?;
            }
            std::borrow::Cow::Borrowed(user.text)
        } else {
            hotl_provider::transform::text_with_omitted_images(user.text, user.images.len())
        };
        seq.serialize_element(&MarkedText {
            kind: "input_text",
            text: &text,
            mark: user.mark,
        })?;
        seq.end()
    }
}

struct InputImage<'a>(&'a UserImage);

impl Serialize for InputImage<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(2))?;
        map.serialize_entry("image_url", &DataUrl(self.0))?;
        map.serialize_entry("type", "input_image")?;
        map.end()
    }
}

struct AssistantMessage<'a>(&'a str);

impl Serialize for AssistantMessage<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(3))?;
        map.serialize_entry(
            "content",
            &[MarkedText {
                kind: "output_text",
                text: self.0,
                mark: false,
            }],
        )?;
        map.serialize_entry("role", "assistant")?;
        map.serialize_entry("type", "message")?;
        map.end()
    }
}

struct FunctionCall<'a>(&'a Value);

impl Serialize for FunctionCall<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let b = self.0;
        let arguments = serde_json::to_string(b.get("input").unwrap_or(&Value::Null))
            .unwrap_or_else(|_| "{}".into());
        let mut map = s.serialize_map(Some(4))?;
        map.serialize_entry("arguments", &arguments)?;
        map.serialize_entry("call_id", b.get("id").and_then(Value::as_str).unwrap_or(""))?;
        map.serialize_entry("name", b.get("name").and_then(Value::as_str).unwrap_or(""))?;
        map.serialize_entry("type", "function_call")?;
        map.end()
    }
}

struct FunctionCallOutput<'a> {
    result: &'a ToolResultItem,
    mark: bool,
}

impl Serialize for FunctionCallOutput<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let output = tool_result_text(self.result);
        let mut map = s.serialize_map(Some(3))?;
        map.serialize_entry("call_id", &self.result.tool_use_id)?;
        if self.mark {
            map.serialize_entry(
                "output",
                &[MarkedText {
                    kind: "input_text",
                    text: &output,
                    mark: true,
                }],
            )?;
        } else {
            map.serialize_entry("output", output.as_ref())?;
        }
        map.serialize_entry("type", "function_call_output")?;
        map.end()
    }
}

#[cfg(test)]
fn body_for(req: &SamplingRequest, explicit: bool) -> Value {
    // Derived once per request from static catalog data. The OpenAI family
    // is uncatalogued, so this fails open (images always sent) — a
    // non-vision server answers with its own 400, surfaced honestly.
    let send_images = hotl_provider::catalog::supports_images(&req.model);
    let mut input = Vec::new();
    for item in req.items.iter() {
        convert_item(item, &mut input, send_images, explicit);
    }
    // Tail and MOIM ride after the last marker: under GPT-5.6's rules a
    // marker on either would rewrite the whole prefix every sample (0046).
    for item in req.ephemeral_tail.iter() {
        convert_item(item, &mut input, send_images, false);
    }
    if let Some(tc) = &req.turn_context {
        input.push(json!({"role": "user", "content": tc}));
    }
    let mut body = json!({
        "model": req.model,
        "stream": true,
        // No `previous_response_id` statefulness: hotl re-renders the full
        // history every sample (speculation byte-identity), so nothing may
        // be stored server-side.
        "store": false,
        // Encrypted reasoning content is the default under store:false on
        // current OpenAI, but the legacy `include` spelling is harmless and
        // covers older gateways.
        "include": ["reasoning.encrypted_content"],
        "max_output_tokens": req.max_tokens,
        "input": input,
    });
    if !req.system.is_empty() {
        body["instructions"] = json!(req.system.as_ref());
    }
    if !req.tools.is_empty() {
        body["tools"] = json!(req.tools.iter().map(tool_json).collect::<Vec<_>>());
    }
    // Routing key first, prefix hash second: without it every session's
    // samples collapse onto the shared system-prompt head (0045).
    if let Some(key) = &req.cache_key {
        body["prompt_cache_key"] = json!(key.as_ref());
    }
    // `Static` → explicit-only mode with a marker on every durable user-role
    // item when the model (or the override) says GPT-5.6+; `Off` → no cache
    // fields at all, byte-identical to the implicit wire.
    if explicit {
        body["prompt_cache_options"] = hotl_provider::openai_cache::options();
    }
    // Only spoken when the session opted into the ladder: an unconfigured
    // request keeps its old bytes (the 0029 byte-conservatism rule), and an
    // unsolicited `reasoning` object — even `summary` alone — 400s on
    // non-reasoning models.
    if req.effort.is_some() {
        if !req.thinking {
            // `thinking: false` wins: it is the explicit off-switch, and
            // `none` is the rung the neutral ladder deliberately does not
            // carry. No summary — there is no reasoning to summarize.
            body["reasoning"] = json!({"effort": "none"});
        } else if let Some(level) = req
            .effort
            .and_then(|e| ResponsesLadder.resolve(&req.model, e))
            .map(Effort::as_str)
        {
            body["reasoning"] = json!({"effort": level, "summary": "auto"});
        }
    }
    body
}

/// gpt-5.6 accepts `none|low|medium|high|xhigh|max`, 1:1 with hotl's rungs,
/// so every rung maps through unclamped (`none` is the off-switch, not a
/// rung). The family is deliberately uncatalogued, so there is no per-model
/// gating to do — the twin of `OpenAiLadder` in `hotl-provider-openai`.
pub struct ResponsesLadder;

impl EffortLadder for ResponsesLadder {
    fn rungs(&self, _model: &str) -> &'static [Effort] {
        ALL_EFFORTS
    }
}

/// Flattened, unlike the chat dialect's nested `function` wrapper — the
/// Responses tool shape carries name/description/parameters at the top
/// level. No `strict`: hotl's schemas are not strict-mode clean.
#[cfg(test)]
fn tool_json(t: &ToolDef) -> Value {
    json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.input_schema})
}

/// `mark`: put a GPT-5.6 explicit breakpoint on this item's last content
/// block. Only the durable loop ever passes `true`, so a marker on ephemeral
/// content is unrepresentable here, as on Anthropic.
#[cfg(test)]
fn convert_item(item: &Item, out: &mut Vec<Value>, send_images: bool, mark: bool) {
    match item {
        // System rides `instructions`, never `input`.
        Item::System { .. } | Item::Unknown => {}
        // INVARIANT: an unmarked imageless user item stays `"content": <plain
        // string>` — byte-identical to the pre-image wire (the chat dialect's
        // invariant, kept here so gateways that reject array content for
        // plain text keep working). Image parts precede the text part,
        // matching every other dialect: one provider-neutral ordering rule.
        // A marked item is always the array form: the marker needs a block.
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
                        "type": "input_image",
                        "image_url": format!("data:{};base64,{}", img.media_type, img.data)
                    })
                }));
                json!({"type": "input_text", "text": text})
            } else {
                let rendered =
                    hotl_provider::transform::text_with_omitted_images(text, images.len());
                json!({"type": "input_text", "text": rendered.as_ref()})
            };
            if mark {
                text_part["prompt_cache_breakpoint"] = hotl_provider::openai_cache::breakpoint();
            }
            parts.push(text_part);
            out.push(json!({"role": "user", "content": parts}));
        }
        // Blocks replay in original order, so a `reasoning` item stays
        // directly before the `function_call` it justified — the stateless
        // tool loop 400s if the pair is separated or the reasoning dropped.
        Item::Assistant { blocks, .. } => {
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    // This dialect's own reasoning items: replayed verbatim
                    // (encrypted_content and all — the API validates them).
                    Some("reasoning") => out.push(b.clone()),
                    Some("text") => out.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": b.get("text").and_then(Value::as_str).unwrap_or(""),
                        }],
                    })),
                    Some("tool_use") => out.push(json!({
                        "type": "function_call",
                        "call_id": b.get("id").and_then(Value::as_str).unwrap_or(""),
                        "name": b.get("name").and_then(Value::as_str).unwrap_or(""),
                        "arguments": serde_json::to_string(
                            b.get("input").unwrap_or(&Value::Null)
                        )
                        .unwrap_or_else(|_| "{}".into()),
                    })),
                    // Foreign signed thinking never crosses providers; this
                    // dialect's foreign set is thinking/redacted_thinking
                    // (it cannot call `strip_foreign_reasoning`, which would
                    // strip its own `reasoning` blocks). Unknown block types
                    // are dropped the same way the typed views skip them.
                    // A `/model` switch across dialects relies on this too
                    // (0067): the log is never stripped; drop at render.
                    _ => {}
                }
            }
        }
        Item::ToolResults { results } => {
            let last = results.len().saturating_sub(1);
            for (i, r) in results.iter().enumerate() {
                // T3-13 twin: Responses has no structured error field on
                // `function_call_output` either, so the signal is in-band.
                let output = if r.is_error && !r.content.starts_with(TOOL_ERROR_PREFIX) {
                    format!("{TOOL_ERROR_PREFIX}{}", r.content)
                } else {
                    r.content.clone()
                };
                // One marker per item, on the last result: a parallel batch
                // of K results can never exhaust the four write slots.
                let output = if mark && i == last {
                    json!([{
                        "type": "input_text",
                        "text": output,
                        "prompt_cache_breakpoint": hotl_provider::openai_cache::breakpoint(),
                    }])
                } else {
                    Value::String(output)
                };
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": r.tool_use_id,
                    "output": output,
                }));
            }
        }
    }
}

/// What one wire output item folds into.
enum SlotKind {
    Message {
        text: String,
    },
    FunctionCall {
        call_id: String,
        name: String,
        args: String,
    },
    /// The verbatim item arrives whole at `response.output_item.done`;
    /// summary deltas stream through as `ThinkingDelta` without accumulating.
    Reasoning {
        item: Option<Value>,
        parts: usize,
    },
    /// An item type this assembler does not know: opens no block, streams
    /// nothing, contributes no final block (forward compat).
    Ignored,
}

/// One wire output item, keyed by its `output_index`.
struct Slot {
    /// Our block index (running count of opened blocks). `usize::MAX` for
    /// `Ignored` slots, which open no block — never read for them.
    block: usize,
    closed: bool,
    kind: SlotKind,
}

fn str_at(v: &Value, field: &str) -> String {
    v.get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Fold a complete wire item into its slot. Shared by
/// `response.output_item.done` and the terminal sweep, so a sloppy gateway
/// that skips per-item terminators still seals identically.
fn seal_slot(slot: &mut Slot, item: &Value) {
    match &mut slot.kind {
        SlotKind::FunctionCall {
            call_id,
            name,
            args,
        } => {
            // A non-empty complete `arguments` REPLACES accumulated deltas:
            // it is the authoritative whole JSON, not another fragment.
            if let Some(a) = item.get("arguments").and_then(Value::as_str) {
                if !a.is_empty() {
                    *args = a.to_string();
                }
            }
            // Backfill identity if `output_item.added` lacked it.
            if call_id.is_empty() {
                *call_id = str_at(item, "call_id");
            }
            if name.is_empty() {
                *name = str_at(item, "name");
            }
        }
        SlotKind::Reasoning { item: captured, .. } => {
            // Verbatim, minus `status`: response-lifecycle state, not part
            // of the replayable item (replaying it is a 400 on some
            // gateways and noise on the rest).
            if !item.is_null() {
                let mut it = item.clone();
                if let Some(obj) = it.as_object_mut() {
                    obj.remove("status");
                }
                *captured = Some(it);
            }
        }
        // Message: the accumulated delta buffers are what the UI saw, and
        // T2-11 says what the UI saw is what history keeps.
        SlotKind::Message { .. } | SlotKind::Ignored => {}
    }
}

/// Folds Responses-API stream events into canonical blocks.
///
/// The shared `SseParser` strips `event:` lines and filters `[DONE]`, so
/// dispatch is on the payload's `"type"` field — every Responses payload
/// carries one. T3-14 holds per item: this dialect has per-item terminators
/// (`response.output_item.done`), so `BlockEnd` is emitted there rather than
/// synthesized at finish like the chat dialect — plus a terminal sweep so
/// every opened block closes even against a gateway that drops terminators.
#[derive(Default)]
pub struct ResponsesAssembler {
    /// Keyed by wire `output_index`.
    slots: Vec<Option<Slot>>,
    /// Our block index = running count of opened blocks (`Ignored` slots
    /// open none).
    next_block: usize,
    /// A refusal streamed: the deltas ride the message text (the human must
    /// see the refusal live; text-shaped keeps blocks canonical) and the
    /// terminal stop becomes `Refusal`.
    refused: bool,
    usage: TokenUsage,
    stop: Option<StopReason>,
    done: bool,
    cut_off_reported: std::collections::HashSet<usize>,
    request_id: Option<String>,
}

impl SseAssembler for ResponsesAssembler {
    fn handle(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ProviderError::Parse(format!("bad Responses SSE json: {e}")))?;
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_item.added" => self.on_item_added(&v),
            "response.output_text.delta" => self.on_text_delta(&v, false),
            "response.refusal.delta" => self.on_text_delta(&v, true),
            "response.function_call_arguments.delta" => self.on_args_delta(&v),
            "response.reasoning_summary_text.delta" => self.on_summary_delta(&v),
            "response.reasoning_summary_part.added" => self.on_summary_part(&v),
            "response.output_item.done" => self.on_item_done(&v),
            "response.completed" => self.on_terminal(&v, None),
            "response.incomplete" => {
                let stop = match v
                    .pointer("/response/incomplete_details/reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                {
                    "max_output_tokens" => StopReason::MaxTokens,
                    "content_filter" => StopReason::Refusal,
                    _ => StopReason::Other,
                };
                self.on_terminal(&v, Some(stop))
            }
            // Mirror the Anthropic error arm: map the wire code to the
            // status it would have carried pre-stream, so an in-stream
            // failure classifies exactly like an HTTP-level one and
            // `retry::is_availability` / the fallback-model chain stay
            // reachable.
            "response.failed" | "error" => {
                let err = v.pointer("/response/error").unwrap_or(&v);
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let status = match err.get("code").and_then(Value::as_str) {
                    Some("rate_limit_exceeded") => 429,
                    Some("server_error") => 500,
                    _ => 400,
                };
                Err(ProviderError::Http {
                    status,
                    message: format!("in-stream error: {msg}"),
                    retry_after: None,
                    request_id: self.request_id.clone(),
                })
            }
            _ => Ok(vec![]),
        }
    }

    fn finish(self) -> Result<StreamEvent, ProviderError> {
        if !self.done {
            // Truncation is an honest error, never a silent empty result.
            return Err(ProviderError::Truncated(
                "the stream ended before response.completed".into(),
            ));
        }
        // Opened-block order = wire output order, so a reasoning item stays
        // before the function_call it justified.
        let mut opened: Vec<(usize, &Slot)> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|s| (i, s)))
            .filter(|(_, s)| !matches!(s.kind, SlotKind::Ignored))
            .collect();
        opened.sort_by_key(|(_, s)| s.block);
        let mut blocks = Vec::new();
        for (wire_idx, slot) in opened {
            match &slot.kind {
                SlotKind::Message { text } => {
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
                SlotKind::FunctionCall {
                    call_id,
                    name,
                    args,
                } => {
                    let input: Value = if args.trim().is_empty() {
                        json!({})
                    } else {
                        // Arg healing (M3a): conservative repair before
                        // giving up.
                        let parsed = hotl_provider::repair::parse_args(args).ok_or_else(|| {
                            ProviderError::Parse(format!("tool args for `{name}` didn't parse"))
                        })?;
                        if parsed.cut_off && !self.cut_off_reported.contains(&wire_idx) {
                            return Err(ProviderError::Parse(format!(
                                "tool args for `{name}` kept arriving after the stream said it \
                                 was finished, and they are cut off"
                            )));
                        }
                        parsed.value
                    };
                    // Exactly {type,id,name,input} with id = call_id:
                    // Anthropic echoes Assistant blocks verbatim and
                    // validates byte-for-byte; no extra fields (the `fc_`
                    // item id is deliberately not stored — see plan 0031 M2).
                    blocks.push(
                        json!({"type": "tool_use", "id": call_id, "name": name, "input": input}),
                    );
                }
                SlotKind::Reasoning { item, .. } => {
                    // A reasoning slot still empty after the sweep would
                    // poison the next request's replay — fail loudly now.
                    let item = item.clone().ok_or_else(|| {
                        ProviderError::Parse(
                            "reasoning item never delivered (no output_item.done, absent \
                             from response.completed); its replay would be rejected"
                                .into(),
                        )
                    })?;
                    blocks.push(item);
                }
                SlotKind::Ignored => unreachable!("filtered above"),
            }
        }
        Ok(StreamEvent::Completed {
            stop: self.stop.unwrap_or(StopReason::EndTurn),
            usage: self.usage,
            blocks,
        })
    }
}

impl ResponsesAssembler {
    pub(crate) fn with_request_id(request_id: Option<&str>) -> Self {
        Self {
            request_id: request_id.map(String::from),
            ..Self::default()
        }
    }

    /// INVARIANT (T2-11 twin): a delta the assembler cannot place is a parse
    /// error, never a silent drop — the user would read text the model never
    /// sees again.
    fn slot_mut(&mut self, index: usize) -> Result<&mut Slot, ProviderError> {
        self.slots
            .get_mut(index)
            .and_then(Option::as_mut)
            .ok_or_else(|| {
                ProviderError::Parse(format!(
                    "delta for output_index {index} arrived before its \
                     response.output_item.added; the stream is malformed"
                ))
            })
    }

    fn on_item_added(&mut self, v: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let index = hotl_provider::bounded_index(
            v.get("output_index").and_then(Value::as_u64),
            "output_index",
        )?;
        let item = v.get("item").cloned().unwrap_or(Value::Null);
        let (kind, stream_kind) = match item.get("type").and_then(Value::as_str).unwrap_or("") {
            "message" => (
                SlotKind::Message {
                    text: String::new(),
                },
                Some("text"),
            ),
            "function_call" => (
                SlotKind::FunctionCall {
                    call_id: str_at(&item, "call_id"),
                    name: str_at(&item, "name"),
                    args: String::new(),
                },
                Some("tool_use"),
            ),
            // "thinking" is the kind the Anthropic dialect already emits;
            // the TUI folds any thinking deltas into one collapsible item.
            "reasoning" => (
                SlotKind::Reasoning {
                    item: None,
                    parts: 0,
                },
                Some("thinking"),
            ),
            _ => (SlotKind::Ignored, None),
        };
        if self.slots.len() <= index {
            self.slots.resize_with(index + 1, || None);
        }
        let Some(stream_kind) = stream_kind else {
            self.slots[index] = Some(Slot {
                block: usize::MAX,
                closed: false,
                kind,
            });
            return Ok(vec![]);
        };
        let block = self.next_block;
        self.next_block += 1;
        self.slots[index] = Some(Slot {
            block,
            closed: false,
            kind,
        });
        Ok(vec![StreamEvent::BlockStart {
            index: block,
            kind: stream_kind.into(),
        }])
    }

    fn on_text_delta(
        &mut self,
        v: &Value,
        refusal: bool,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        let index = hotl_provider::bounded_index(
            v.get("output_index").and_then(Value::as_u64),
            "output_index",
        )?;
        let delta = str_at(v, "delta");
        if refusal {
            self.refused = true;
        }
        let slot = self.slot_mut(index)?;
        let SlotKind::Message { text } = &mut slot.kind else {
            return Err(ProviderError::Parse(format!(
                "text delta for output_index {index} targets a non-message item"
            )));
        };
        if delta.is_empty() {
            return Ok(vec![]);
        }
        text.push_str(&delta);
        Ok(vec![StreamEvent::TextDelta {
            index: slot.block,
            text: delta,
        }])
    }

    fn on_args_delta(&mut self, v: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let index = hotl_provider::bounded_index(
            v.get("output_index").and_then(Value::as_u64),
            "output_index",
        )?;
        let delta = str_at(v, "delta");
        let slot = self.slot_mut(index)?;
        let SlotKind::FunctionCall { args, .. } = &mut slot.kind else {
            return Err(ProviderError::Parse(format!(
                "function_call arguments delta for output_index {index} targets a \
                 non-function_call item"
            )));
        };
        args.push_str(&delta);
        Ok(vec![StreamEvent::ToolInputDelta {
            index: slot.block,
            json: delta,
        }])
    }

    fn on_summary_delta(&mut self, v: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let index = hotl_provider::bounded_index(
            v.get("output_index").and_then(Value::as_u64),
            "output_index",
        )?;
        let delta = str_at(v, "delta");
        let slot = self.slot_mut(index)?;
        let SlotKind::Reasoning { .. } = &slot.kind else {
            return Err(ProviderError::Parse(format!(
                "reasoning summary delta for output_index {index} targets a \
                 non-reasoning item"
            )));
        };
        // Nothing accumulated: the verbatim item (summary included) arrives
        // whole at `response.output_item.done`.
        Ok(vec![StreamEvent::ThinkingDelta {
            index: slot.block,
            text: delta,
        }])
    }

    fn on_summary_part(&mut self, v: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let index = hotl_provider::bounded_index(
            v.get("output_index").and_then(Value::as_u64),
            "output_index",
        )?;
        let Some(slot) = self.slots.get_mut(index).and_then(Option::as_mut) else {
            return Ok(vec![]);
        };
        let SlotKind::Reasoning { parts, .. } = &mut slot.kind else {
            return Ok(vec![]);
        };
        *parts += 1;
        if *parts == 1 {
            return Ok(vec![]);
        }
        Ok(vec![StreamEvent::ThinkingDelta {
            index: slot.block,
            text: "\n\n".into(),
        }])
    }

    fn on_item_done(&mut self, v: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let index = hotl_provider::bounded_index(
            v.get("output_index").and_then(Value::as_u64),
            "output_index",
        )?;
        let item = v.get("item").cloned().unwrap_or(Value::Null);
        let slot = self.slot_mut(index)?;
        if slot.closed {
            return Ok(vec![]);
        }
        seal_slot(slot, &item);
        slot.closed = true;
        if matches!(slot.kind, SlotKind::Ignored) {
            return Ok(vec![]);
        }
        Ok(vec![StreamEvent::BlockEnd { index: slot.block }])
    }

    /// `response.completed` / `response.incomplete`: merge final usage,
    /// sweep-close every opened slot, fix the stop reason, mark done.
    fn on_terminal(
        &mut self,
        v: &Value,
        stop: Option<StopReason>,
    ) -> Result<Vec<StreamEvent>, ProviderError> {
        if let Some(u) = v.pointer("/response/usage") {
            // OpenAI counts cached and written tokens INSIDE `input_tokens`;
            // `TokenUsage` counts both outside it (Anthropic semantics).
            let cached = u
                .pointer("/input_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let written = u
                .pointer("/input_tokens_details/cache_write_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if let Some(n) = u.get("input_tokens").and_then(Value::as_u64) {
                let (input, read, creation) =
                    hotl_provider::openai_cache::carve_usage(n, cached, written);
                self.usage.input_tokens = input;
                self.usage.cache_read_input_tokens = read;
                self.usage.cache_creation_input_tokens = creation;
            }
            if let Some(n) = u.get("output_tokens").and_then(Value::as_u64) {
                self.usage.output_tokens = n;
            }
        }
        // INVARIANT (T3-14): every opened block closes, even against a
        // gateway that never sent `output_item.done`. Unclosed slots are
        // backfilled from the terminal event's own copy of the output.
        let mut out = Vec::new();
        for (wire_idx, entry) in self.slots.iter_mut().enumerate() {
            let Some(slot) = entry else { continue };
            if slot.closed {
                continue;
            }
            if let Some(item) = v.pointer(&format!("/response/output/{wire_idx}")) {
                seal_slot(slot, item);
            }
            slot.closed = true;
            if !matches!(slot.kind, SlotKind::Ignored) {
                out.push(StreamEvent::BlockEnd { index: slot.block });
            }
        }
        for (wire_idx, entry) in self.slots.iter().enumerate() {
            let Some(Slot {
                kind: SlotKind::FunctionCall { call_id, args, .. },
                ..
            }) = entry
            else {
                continue;
            };
            if self.cut_off_reported.contains(&wire_idx) {
                continue;
            }
            let cut_off = if args.trim().is_empty() {
                stop == Some(StopReason::MaxTokens)
            } else {
                hotl_provider::repair::parse_args(args).is_some_and(|p| p.cut_off)
            };
            if cut_off {
                self.cut_off_reported.insert(wire_idx);
                out.push(StreamEvent::ToolInputCutOff {
                    id: call_id.clone(),
                });
            }
        }
        self.stop = Some(stop.unwrap_or_else(|| {
            if self.refused {
                StopReason::Refusal
            } else if self
                .slots
                .iter()
                .flatten()
                .any(|s| matches!(s.kind, SlotKind::FunctionCall { .. }))
            {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            }
        }));
        self.done = true;
        Ok(out)
    }
}

pub struct OpenAiResponsesProvider {
    transport: HttpTransport,
    dialect: Arc<ResponsesDialect>,
}

#[derive(Clone)]
struct ResponsesDialect {
    url: String,
    cache_breakpoints: Option<bool>,
    breakpoints_rejected: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
struct ResponsesCaps {
    explicit: bool,
}

impl ResponsesDialect {
    fn wants_explicit(&self, req: &SamplingRequest) -> bool {
        explicit_wanted(
            req,
            self.cache_breakpoints,
            self.breakpoints_rejected.load(Ordering::Relaxed),
        )
    }
}

impl Dialect for ResponsesDialect {
    type Assembler = ResponsesAssembler;
    type Caps = ResponsesCaps;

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

    fn caps(&self, req: &SamplingRequest) -> ResponsesCaps {
        ResponsesCaps {
            explicit: self.wants_explicit(req),
        }
    }

    fn render(&self, req: &SamplingRequest, caps: &ResponsesCaps) -> Bytes {
        Bytes::from(wire_body(req, caps.explicit))
    }

    fn on_reject(
        &self,
        err: &ProviderError,
        _req: &SamplingRequest,
        caps: &mut ResponsesCaps,
    ) -> Option<String> {
        if !caps.explicit || !hotl_provider::openai_cache::rejects_breakpoints(err) {
            return None;
        }
        caps.explicit = false;
        self.breakpoints_rejected.store(true, Ordering::Relaxed);
        Some(
            "endpoint rejects prompt-cache breakpoints — retrying without; caching falls back to implicit"
                .into(),
        )
    }

    fn assembler(&self, request_id: Option<&str>) -> ResponsesAssembler {
        ResponsesAssembler::with_request_id(request_id)
    }
}

impl OpenAiResponsesProvider {
    pub fn new(base_url: String, key_source: Arc<dyn KeySource>) -> Self {
        Self {
            transport: HttpTransport::new(key_source),
            dialect: Arc::new(ResponsesDialect {
                url: format!("{}/responses", base_url.trim_end_matches('/')),
                cache_breakpoints: None,
                breakpoints_rejected: Arc::new(AtomicBool::new(false)),
            }),
        }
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

    pub fn with_timeouts(
        mut self,
        connect: std::time::Duration,
        headers: std::time::Duration,
        stream_idle: std::time::Duration,
    ) -> Self {
        self.transport = self.transport.with_timeouts(connect, headers, stream_idle);
        self
    }
}

impl Provider for OpenAiResponsesProvider {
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

    fn sampling_req() -> SamplingRequest {
        SamplingRequest {
            model: "gpt-5.6-luna-1".into(),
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

    /// OpenAI routes by `prompt_cache_key` first and prefix hash second; the
    /// session id is what keeps one session's samples on one cache shard.
    #[test]
    fn the_session_cache_key_rides_prompt_cache_key() {
        let mut req = sampling_req();
        req.cache_key = Some("01J0SESSIONULID".into());
        assert_eq!(body_for(&req, false)["prompt_cache_key"], "01J0SESSIONULID");
        req.cache_key = None;
        assert!(body_for(&req, false).get("prompt_cache_key").is_none());
    }

    #[test]
    fn the_body_speaks_the_responses_dialect() {
        let mut req = sampling_req();
        req.system = "sys".into();
        req.tools = vec![ToolDef {
            name: "read".into(),
            description: "d".into(),
            input_schema: json!({"type":"object"}),
        }]
        .into();
        let body = body_for(&req, false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["max_output_tokens"], 16);
        assert_eq!(body["instructions"], "sys");
        assert!(
            body.get("max_completion_tokens").is_none() && body.get("messages").is_none(),
            "no chat-completions vocabulary may leak into this dialect"
        );
        // Tools are flattened: no nested `function` wrapper, no `strict`.
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["tools"][0]["parameters"]["type"], "object");
        assert!(body["tools"][0].get("function").is_none());
        assert!(body["tools"][0].get("strict").is_none());
    }

    /// Wire order: durable items, then the ephemeral tail, then MOIM last.
    #[test]
    fn the_ephemeral_tail_keeps_its_position_before_moim() {
        let mut req = sampling_req();
        req.ephemeral_tail = hotl_provider::arc_items(vec![Item::User {
            text: "<todos>\n[~] a\n</todos>".into(),
            synthetic: Some(hotl_types::SyntheticReason::Todos),
            images: Vec::new(),
        }]);
        req.turn_context = Some("<turn-context/>".into());
        let body = body_for(&req, false);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["content"], "hi");
        assert_eq!(input[1]["content"], "<todos>\n[~] a\n</todos>");
        assert_eq!(input[2]["content"], "<turn-context/>");
        assert_eq!(input.len(), 3);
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

    /// The 0046 fixture: durable history with one parallel batch, a todos
    /// tail and a MOIM — the shape GPT-5.6's implicit breakpoint punishes.
    fn static_req() -> SamplingRequest {
        let mut req = sampling_req();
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

    /// A16, answered on this dialect's own terms. The marker count is
    /// **deliberately unbounded**: `prompt_cache_breakpoint` rides *inside*
    /// the content part, so it is part of the bytes OpenAI hashes as the
    /// prefix. Dropping a shallow marker to keep a rolling window of four
    /// would change an already-cached item's bytes and re-bill the whole
    /// history on every sample — the opposite of the fix. What has to hold
    /// instead is that markers only ever accumulate, which this pins over a
    /// 60-item projection.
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
        // Two user-role items per round (the prompt and the batch), and every
        // one of them carries a marker.
        // Durable only: the tail and the MOIM ride after every marker, so
        // leaving them on would compare a shorter body's tail against a
        // longer body's durable items.
        let body_of = |n: usize| {
            let mut req = static_req();
            req.items = hotl_provider::arc_items(durable[..n].to_vec());
            req.ephemeral_tail = std::sync::Arc::new(Vec::new());
            req.turn_context = None;
            body_for(&req, true)
        };
        let full = body_of(durable.len());
        assert_eq!(markers_in(&full), 120, "one per durable user-role item");

        // …and every marked position of a shorter projection is still marked
        // in a longer one, byte-identically. That is the property a bounded
        // window would break.
        let marked = |body: &Value| -> Vec<usize> {
            body["input"]
                .as_array()
                .expect("input")
                .iter()
                .enumerate()
                .filter(|(_, item)| markers_in(item) > 0)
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
        let a = earlier["input"].as_array().unwrap();
        let b = later["input"].as_array().unwrap();
        assert!(a.iter().zip(b).all(|(x, y)| x == y), "the prefix moved");
    }

    /// D1/D2: explicit-only mode, one marker on the last block of every
    /// durable user-role item, nothing on the tail or the MOIM.
    #[test]
    fn explicit_mode_marks_every_durable_user_role_item_and_nothing_ephemeral() {
        let body = body_for(&static_req(), true);
        assert_eq!(body["prompt_cache_options"], json!({"mode": "explicit"}));
        assert_eq!(body["prompt_cache_key"], "01J0SESSIONULID");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 8, "{input:#?}");
        // "hi": array form, marker on its only block.
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "hi");
        assert_eq!(
            input[0]["content"][0]["prompt_cache_breakpoint"],
            json!({"mode": "explicit"})
        );
        // The batch: a1 stays a plain string, a2 (the last) carries the marker.
        assert_eq!(input[2]["call_id"], "a1");
        assert_eq!(input[2]["output"], "out-a1");
        assert_eq!(input[3]["call_id"], "a2");
        assert_eq!(input[3]["output"][0]["type"], "input_text");
        assert_eq!(input[3]["output"][0]["text"], "out-a2");
        assert_eq!(
            input[3]["output"][0]["prompt_cache_breakpoint"],
            json!({"mode": "explicit"})
        );
        // "more": marked.
        assert_eq!(input[5]["content"][0]["text"], "more");
        assert_eq!(markers_in(&input[5]), 1);
        // Tail and MOIM: plain strings, no marker anywhere in them.
        assert_eq!(input[6]["content"], "<todos>\n[~] a\n</todos>");
        assert_eq!(input[7]["content"], "<turn-context now_unix_ms=\"1\"/>");
        assert_eq!(markers_in(&input[6]) + markers_in(&input[7]), 0);
        assert_eq!(markers_in(&body), 3);
    }

    /// D2: with explicit mode off, the body is today's wire byte for byte —
    /// no cache fields, plain-string user content and tool outputs.
    #[test]
    fn a_pre_5_6_model_keeps_the_implicit_wire_byte_for_byte() {
        let mut req = static_req();
        req.model = "gpt-5.5".into();
        let body = body_for(&req, false);
        let expected = json!({
            "model": "gpt-5.5",
            "stream": true,
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "max_output_tokens": 16,
            "prompt_cache_key": "01J0SESSIONULID",
            "input": [
                {"role": "user", "content": "hi"},
                {"type": "function_call", "call_id": "a", "name": "read", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "a1", "output": "out-a1"},
                {"type": "function_call_output", "call_id": "a2", "output": "out-a2"},
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "done"}]},
                {"role": "user", "content": "more"},
                {"role": "user", "content": "<todos>\n[~] a\n</todos>"},
                {"role": "user", "content": "<turn-context now_unix_ms=\"1\"/>"},
            ],
        });
        assert_eq!(body.to_string(), expected.to_string());
        assert!(!body.to_string().contains("prompt_cache_breakpoint"));
        assert!(body.get("prompt_cache_options").is_none());
    }

    /// D1: placement is append-stable. Sample N+1 appends durable items and
    /// swaps the ephemeral tail and MOIM; every input element of N is still
    /// at the same index in N+1, markers included.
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

        let input_n = body_for(&req_n, true)["input"].as_array().unwrap().clone();
        let input_n1 = body_for(&req_n1, true)["input"].as_array().unwrap().clone();
        let marked = |input: &[Value]| -> Vec<usize> {
            input
                .iter()
                .enumerate()
                .filter(|(_, v)| markers_in(v) > 0)
                .map(|(i, _)| i)
                .collect()
        };
        let (m_n, m_n1) = (marked(&input_n), marked(&input_n1));
        assert_eq!(m_n, vec![0, 3, 5]);
        assert!(
            m_n1.starts_with(&m_n),
            "{m_n:?} is not a prefix of {m_n1:?}"
        );
        assert_eq!(m_n1, vec![0, 3, 5, 7]);
        // The durable prefix of N (everything before its tail) is byte-equal.
        let n = req_n.items.len() + 1; // 5 items render as 6 input elements
        assert_eq!(input_n[..n], input_n1[..n]);
    }

    /// D3: the override beats the name gate in both directions; the policy
    /// beats both.
    #[test]
    fn the_override_and_the_policy_gate_the_markers() {
        let key: Arc<dyn KeySource> = Arc::new(hotl_provider::key::StaticKey(None));
        let p = |b: String| OpenAiResponsesProvider::new(b, key.clone());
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

    /// An empty system leaves `instructions` off the wire entirely.
    #[test]
    fn an_empty_system_emits_no_instructions_key() {
        let body = body_for(&sampling_req(), false);
        assert!(body.get("instructions").is_none());
    }

    /// The byte-conservatism rule, all four corners (0029 tracker row 71):
    /// only effort-set requests speak `reasoning` at all.
    #[test]
    fn effort_gating_covers_all_four_corners() {
        // Unset → no key, whatever `thinking` says.
        let mut req = sampling_req();
        assert!(body_for(&req, false).get("reasoning").is_none());
        req.thinking = true;
        assert!(body_for(&req, false).get("reasoning").is_none());
        // Set + thinking → the resolved rung, with summaries on.
        req.effort = Some(Effort::XHigh);
        let body = body_for(&req, false);
        assert_eq!(body["reasoning"]["effort"], "xhigh");
        assert_eq!(body["reasoning"]["summary"], "auto");
        // Set + thinking off → the off-switch wins; no summary.
        req.thinking = false;
        let body = body_for(&req, false);
        assert_eq!(body["reasoning"]["effort"], "none");
        assert!(body["reasoning"].get("summary").is_none());
    }

    /// Reasoning items replay verbatim, in original order, each staying
    /// before the function_call it justified.
    #[test]
    fn reasoning_items_replay_verbatim_before_their_function_call() {
        let reasoning = json!({
            "type": "reasoning",
            "id": "rs_1",
            "encrypted_content": "gAAA==",
            "summary": [{"type": "summary_text", "text": "thought"}],
        });
        let mut req = sampling_req();
        req.items = hotl_provider::arc_items(vec![Item::Assistant {
            blocks: vec![
                reasoning.clone(),
                json!({"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "a.rs"}}),
                json!({"type": "text", "text": "done"}),
            ],
            model: None,
        }]);
        let body = body_for(&req, false);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0], reasoning, "replayed byte-for-byte");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[1]["name"], "read");
        assert_eq!(input[1]["arguments"], "{\"path\":\"a.rs\"}");
        assert_eq!(input[2]["type"], "message");
        assert_eq!(input[2]["role"], "assistant");
        assert_eq!(input[2]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["content"][0]["text"], "done");
    }

    /// Foreign signed thinking never crosses providers — this dialect drops
    /// it itself (it cannot use `strip_foreign_reasoning`, which would strip
    /// its own `reasoning` blocks).
    #[test]
    fn foreign_thinking_blocks_are_dropped() {
        let mut req = sampling_req();
        req.items = hotl_provider::arc_items(vec![Item::Assistant {
            blocks: vec![
                json!({"type": "thinking", "thinking": "secret chain", "signature": "sig=="}),
                json!({"type": "redacted_thinking", "data": "d"}),
                json!({"type": "reasoning_text", "text": "plain chain", "field": "reasoning"}),
                json!({"type": "text", "text": "ok"}),
            ],
            model: None,
        }]);
        let body = body_for(&req, false);
        assert!(!body.to_string().contains("secret chain"));
        assert!(!body.to_string().contains("plain chain"));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["type"], "message");
    }

    /// INVARIANT (T3-13 twin): a failed tool is legible as failed. The
    /// Responses wire has no error field on `function_call_output`, so the
    /// marker is in-band — but it must be there.
    #[test]
    fn tool_result_errors_are_legible_in_the_responses_dialect() {
        let mut req = sampling_req();
        req.items = hotl_provider::arc_items(vec![Item::ToolResults {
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
        }]);
        let body = body_for(&req, false);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(input[0]["call_id"], "ok");
        assert_eq!(
            input[0]["output"], "all good",
            "success must not be decorated"
        );
        let failed = input[1]["output"].as_str().unwrap();
        assert!(failed.starts_with(TOOL_ERROR_PREFIX), "{failed}");
        assert!(
            failed.contains("Check the path"),
            "the prompt content must survive: {failed}"
        );
    }

    /// INVARIANT: an imageless user item keeps the plain-string content form,
    /// byte-identical to the pre-image wire.
    #[test]
    fn an_imageless_user_item_stays_a_plain_string() {
        let body = body_for(&sampling_req(), false);
        assert_eq!(body["input"][0]["content"], "hi");
    }

    /// An image-bearing user item renders as the parts form: data-URL image
    /// parts first, the text part last (the provider-neutral ordering).
    /// The model is uncatalogued → the gate fails open.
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
        let body = body_for(&req, false);
        let content = body["input"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "input_image");
        assert_eq!(content[0]["image_url"], "data:image/png;base64,aW1n");
        assert_eq!(content[1]["type"], "input_text");
        assert_eq!(content[1]["text"], "what is this?");
    }

    /// The gated path: images dropped, one deterministic omission note inside
    /// the plain-string content. Threaded directly through `convert_item`
    /// because no catalog row combines this dialect with images: false.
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
        );
        let content = out[0]["content"].as_str().unwrap();
        assert!(content.starts_with("see [Image #1]\n\n[note: 1 attached image(s)"));
    }

    /// The full ladder is the identity — gpt-5.6's rungs are 1:1 with hotl's.
    #[test]
    fn the_ladder_passes_every_rung_through_unclamped() {
        for &e in ALL_EFFORTS {
            assert_eq!(ResponsesLadder.resolve("gpt-5.6-luna-1", e), Some(e));
        }
    }

    // ───────────────────────── assembler ─────────────────────────

    /// Feed every event, then finish. Panics on any handle error.
    fn run(events: &[&str]) -> (Vec<StreamEvent>, StreamEvent) {
        let mut a = ResponsesAssembler::default();
        let mut streamed = Vec::new();
        for e in events {
            streamed.extend(a.handle(e).unwrap());
        }
        (streamed, a.finish().unwrap())
    }

    /// OpenAI's `input_tokens` includes `cached_tokens`; `TokenUsage` counts
    /// cached tokens outside `input_tokens` (Anthropic semantics), so the
    /// assembler carves them out rather than every consumer learning a case.
    #[test]
    fn cached_tokens_are_carved_out_of_openais_input_total() {
        let (_, done) = run(&[
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":42,"output_tokens":8,"input_tokens_details":{"cached_tokens":30}}}}"#,
        ]);
        let StreamEvent::Completed { usage, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.cache_read_input_tokens, 30);
        assert_eq!(usage.hit_ratio(), Some(30.0 / 42.0));
    }

    /// D5: `cache_write_tokens` is a cache write, not input — the guide's own
    /// 2600/2000/400 example lands as 200 input, 2000 read, 400 written, and
    /// the writes count as non-hits.
    #[test]
    fn cache_write_tokens_land_in_cache_creation_and_leave_input() {
        let (_, done) = run(&[
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":2600,"output_tokens":8,"input_tokens_details":{"cached_tokens":2000,"cache_write_tokens":400}}}}"#,
        ]);
        let StreamEvent::Completed { usage, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(usage.input_tokens, 200);
        assert_eq!(usage.cache_read_input_tokens, 2000);
        assert_eq!(usage.cache_creation_input_tokens, 400);
        assert_eq!(usage.hit_ratio(), Some(2000.0 / 2600.0));
    }

    /// R3's first golden test, resurrected on the current wire (per-item
    /// terminators, `output_item.added` for every item): a different event
    /// vocabulary folds into the *same* verbatim assistant blocks and
    /// `Completed` terminal event, with no engine change.
    #[test]
    fn responses_dialect_folds_into_the_same_blocks() {
        let events = [
            r#"{"type":"response.created","response":{}}"#,
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant"}}"#,
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"I'll read "}"#,
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"the file."}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message"}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_9","name":"read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":"}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"a.rs\"}"}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"call_9","name":"read","arguments":"{\"path\":\"a.rs\"}"}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":42,"output_tokens":8,"input_tokens_details":{"cached_tokens":30}}}}"#,
        ];
        let (streamed, done) = run(&events);
        let StreamEvent::Completed {
            stop,
            usage,
            blocks,
        } = done
        else {
            panic!("wrong terminal event")
        };
        // Same contract as every other dialect: verbatim blocks + usage + stop.
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 8);
        assert_eq!(usage.cache_read_input_tokens, 30);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "I'll read the file.");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "call_9");
        assert_eq!(blocks[1]["name"], "read");
        assert_eq!(blocks[1]["input"]["path"], "a.rs");
        // Canonical tool_use blocks stay exactly {type,id,name,input} —
        // Anthropic validates echoed blocks byte-for-byte.
        assert_eq!(blocks[1].as_object().unwrap().len(), 4);
        // Deltas surfaced for live display, just like the other dialects.
        assert!(streamed
            .iter()
            .any(|e| matches!(e, StreamEvent::TextDelta { .. })));
        assert!(streamed
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputDelta { .. })));
    }

    /// R3's second golden test, resurrected: truncation is an honest error.
    #[test]
    fn truncated_stream_is_an_honest_error() {
        let mut a = ResponsesAssembler::default();
        a.handle(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message"}}"#,
        )
        .unwrap();
        a.handle(r#"{"type":"response.output_text.delta","output_index":0,"delta":"hi"}"#)
            .unwrap();
        assert!(
            a.finish().is_err(),
            "no response.completed → error, not a silent empty result"
        );
    }

    /// INVARIANT (T3-14): every opened block closes — including via the
    /// terminal sweep when a sloppy gateway never sent `output_item.done`.
    /// The swept function_call is backfilled from `response.completed`'s own
    /// copy of the output.
    #[test]
    fn every_block_start_has_a_matching_block_end_including_the_sweep() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message"}}"#,
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"hi"}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call"}}"#,
            r#"{"type":"response.completed","response":{"output":[{"type":"message"},{"type":"function_call","call_id":"call_1","name":"glob","arguments":"{\"pat\":\"*.rs\"}"}],"usage":{"input_tokens":1,"output_tokens":1}}}"#,
        ];
        let (streamed, done) = run(&events);
        let starts: Vec<usize> = streamed
            .iter()
            .filter_map(|e| match e {
                StreamEvent::BlockStart { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        let ends: Vec<usize> = streamed
            .iter()
            .filter_map(|e| match e {
                StreamEvent::BlockEnd { index } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![0, 1]);
        assert_eq!(ends, vec![0, 1], "every opened block must be closed");
        for i in &starts {
            let s = streamed
                .iter()
                .position(|e| matches!(e, StreamEvent::BlockStart { index, .. } if index == i))
                .unwrap();
            let e = streamed
                .iter()
                .position(|e| matches!(e, StreamEvent::BlockEnd { index } if index == i))
                .unwrap();
            assert!(s < e, "BlockEnd {i} preceded its BlockStart");
        }
        let StreamEvent::Completed { blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        // The sweep's backfill sealed the never-terminated function_call.
        assert_eq!(blocks[1]["id"], "call_1");
        assert_eq!(blocks[1]["name"], "glob");
        assert_eq!(blocks[1]["input"]["pat"], "*.rs");
    }

    /// The reasoning item rides back verbatim (encrypted content and all)
    /// minus the response-lifecycle `status` field, and its summary streams
    /// live as `ThinkingDelta` — display parity with the Anthropic dialect.
    #[test]
    fn a_reasoning_item_is_captured_verbatim_with_status_stripped() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"weighing "}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"options"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","encrypted_content":"gAAA==","summary":[{"type":"summary_text","text":"weighing options"}],"status":"completed"}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1}}}"#,
        ];
        let (streamed, done) = run(&events);
        assert!(
            streamed
                .iter()
                .any(|e| matches!(e, StreamEvent::BlockStart { kind, .. } if kind == "thinking")),
            "reasoning opens as the thinking kind the TUI already handles"
        );
        let thinking: String = streamed
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ThinkingDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "weighing options");
        let StreamEvent::Completed { blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(blocks[0]["type"], "reasoning");
        assert_eq!(blocks[0]["encrypted_content"], "gAAA==");
        assert_eq!(blocks[0]["summary"][0]["text"], "weighing options");
        assert!(
            blocks[0].get("status").is_none(),
            "status is lifecycle state, not part of the replayable item"
        );
    }

    #[test]
    fn a_stray_summary_part_is_ignored_not_fatal() {
        let (streamed, _) = run(&[
            r#"{"type":"response.reasoning_summary_part.added","output_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m_1"}}"#,
            r#"{"type":"response.reasoning_summary_part.added","output_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_part.added","output_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ]);
        assert!(
            !streamed
                .iter()
                .any(|e| matches!(e, StreamEvent::ThinkingDelta { .. })),
            "{streamed:?}"
        );
    }

    #[test]
    fn summary_parts_are_separated_by_a_blank_line() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_part.added","output_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"First idea."}"#,
            r#"{"type":"response.reasoning_summary_part.done","output_index":0,"part":{"type":"summary_text","text":"First idea."}}"#,
            r#"{"type":"response.reasoning_summary_part.added","output_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"Second idea."}"#,
            r#"{"type":"response.reasoning_summary_part.added","output_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"Third idea."}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"reasoning","id":"rs_2"}}"#,
            r#"{"type":"response.reasoning_summary_part.added","output_index":1,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":1,"delta":"Alone."}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"reasoning","id":"rs_2","summary":[]}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1}}}"#,
        ];
        let (streamed, _) = run(&events);
        let thinking = |block: usize| -> String {
            streamed
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::ThinkingDelta { index, text } if *index == block => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(thinking(0), "First idea.\n\nSecond idea.\n\nThird idea.");
        assert_eq!(thinking(1), "Alone.");
    }

    /// `output_item.done`'s complete `arguments` string is authoritative: it
    /// replaces accumulated deltas rather than appending to them.
    #[test]
    fn complete_arguments_on_done_beat_accumulated_deltas() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c","name":"read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"pa"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c","name":"read","arguments":"{\"path\":\"a.rs\"}"}}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ];
        let (_, done) = run(&events);
        let StreamEvent::Completed { blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(blocks[0]["input"]["path"], "a.rs");
    }

    #[test]
    fn a_cut_off_tool_call_is_reported_before_completed() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\": \"a.rs\"}"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read"}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c2","name":"write"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\": \"b.rs\", \"content\": \"fn ma"}"#,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        ];
        let (streamed, done) = run(&events);
        let cut: Vec<&str> = streamed
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolInputCutOff { id } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(cut, vec!["c2"]);
        let StreamEvent::Completed { stop, blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(stop, StopReason::MaxTokens);
        assert_eq!(blocks[1]["input"]["content"], "fn ma");
    }

    #[test]
    fn a_call_with_no_arguments_on_a_length_stop_is_cut_off() {
        let (streamed, _) = run(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"bash"}}"#,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        ]);
        assert!(streamed
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputCutOff { id } if id == "c1")));
    }

    #[test]
    fn a_call_with_no_arguments_on_a_completed_reply_is_not_cut_off() {
        let (streamed, _) = run(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"list"}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"list","arguments":""}}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ]);
        assert!(!streamed
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputCutOff { .. })));
    }

    #[test]
    fn arguments_cut_off_after_the_terminal_event_are_a_parse_error() {
        let mut a = ResponsesAssembler::default();
        for e in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\": "}"#,
            r#"{"type":"response.completed","response":{}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"\"a.rs"}"#,
        ] {
            a.handle(e).unwrap();
        }
        assert!(matches!(a.finish(), Err(ProviderError::Parse(_))));
    }

    /// A call with no arguments at all ships `input: {}`, not a parse error.
    #[test]
    fn empty_arguments_become_an_empty_object_input() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c","name":"list"}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c","name":"list","arguments":""}}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ];
        let (_, done) = run(&events);
        let StreamEvent::Completed { blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(blocks[0]["input"], json!({}));
    }

    /// `response.incomplete` closes partial blocks and maps its reason:
    /// `max_output_tokens` → MaxTokens, `content_filter` → Refusal.
    #[test]
    fn incomplete_maps_reasons_and_closes_partial_blocks() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message"}}"#,
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"par"}"#,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":5,"output_tokens":16}}}"#,
        ];
        let (streamed, done) = run(&events);
        assert!(
            streamed
                .iter()
                .any(|e| matches!(e, StreamEvent::BlockEnd { index: 0 })),
            "T3-14 holds on the incomplete path too"
        );
        let StreamEvent::Completed {
            stop,
            usage,
            blocks,
        } = done
        else {
            panic!("wrong terminal event")
        };
        assert_eq!(stop, StopReason::MaxTokens);
        assert_eq!(usage.output_tokens, 16);
        assert_eq!(blocks[0]["text"], "par", "partial text survives");

        let events = [
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
        ];
        let (_, done) = run(&events);
        let StreamEvent::Completed { stop, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(stop, StopReason::Refusal);
    }

    /// Refusal deltas reach the human live as text (blocks stay canonical),
    /// and the terminal stop is Refusal.
    #[test]
    fn refusal_deltas_stream_as_text_and_stop_is_refusal() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message"}}"#,
            r#"{"type":"response.refusal.delta","output_index":0,"delta":"I can't help with that."}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message"}}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ];
        let (streamed, done) = run(&events);
        assert!(streamed.iter().any(
            |e| matches!(e, StreamEvent::TextDelta { text, .. } if text == "I can't help with that.")
        ));
        let StreamEvent::Completed { stop, blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(stop, StopReason::Refusal);
        assert_eq!(blocks[0]["text"], "I can't help with that.");
    }

    /// In-stream failures map to the statuses their codes would have carried
    /// pre-stream, so `retry::is_availability` and the fallback-model chain
    /// stay reachable — the Anthropic error-arm twin.
    #[test]
    fn failed_and_error_events_carry_availability_statuses() {
        let cases = [
            (
                r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down"}"#,
                429,
            ),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"boom"}}}"#,
                500,
            ),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"invalid_prompt","message":"no"}}}"#,
                400,
            ),
        ];
        for (data, want) in cases {
            let mut a = ResponsesAssembler::default();
            let Err(err) = a.handle(data) else {
                panic!("expected an error for {data}");
            };
            let ProviderError::Http { status, .. } = &err else {
                panic!("expected Http, got {err:?}");
            };
            assert_eq!(*status, want, "{data}");
            if want != 400 {
                assert!(hotl_provider::retry::is_availability(&err), "{data}");
            }
        }
    }

    #[test]
    fn a_clean_early_end_is_truncated_not_unreadable() {
        let mut a = ResponsesAssembler::with_request_id(None);
        a.handle(r#"{"type":"response.created","response":{}}"#)
            .unwrap();
        match a.finish() {
            Err(ProviderError::Truncated(m)) => {
                assert_eq!(m, "the stream ended before response.completed")
            }
            other => panic!("expected a cut-off reply, got {other:?}"),
        }
    }

    #[test]
    fn an_in_stream_error_carries_the_request_id() {
        let mut a = ResponsesAssembler::with_request_id(Some("req-7"));
        let err = a
            .handle(r#"{"type":"error","code":"server_error","message":"boom"}"#)
            .unwrap_err();
        match &err {
            ProviderError::Http {
                status, request_id, ..
            } => {
                assert_eq!(*status, 500);
                assert_eq!(request_id.as_deref(), Some("req-7"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// INVARIANT (T2-9 twin): a wire `output_index` above `MAX_BLOCK_INDEX`
    /// is a parse error, never an allocation.
    #[test]
    fn an_absurd_output_index_is_a_parse_error_not_an_allocation() {
        let mut a = ResponsesAssembler::default();
        let data = r#"{"type":"response.output_item.added","output_index":4000000000,"item":{"type":"message"}}"#;
        match a.handle(data) {
            Err(ProviderError::Parse(m)) => assert!(m.contains("output_index"), "{m}"),
            other => panic!("expected a parse error, got {other:?}"),
        }
    }

    /// INVARIANT (T2-11 twin): a delta for a slot that never opened is a
    /// parse error, never a silent drop.
    #[test]
    fn a_delta_before_its_output_item_added_is_a_parse_error() {
        let mut a = ResponsesAssembler::default();
        let data = r#"{"type":"response.output_text.delta","output_index":0,"delta":"orphan"}"#;
        match a.handle(data) {
            Err(ProviderError::Parse(m)) => assert!(m.contains("output_index 0"), "{m}"),
            other => panic!("expected a parse error, got {other:?}"),
        }
    }

    /// A reasoning slot still empty after the sweep is a parse error: an
    /// un-replayable reasoning item would poison the next request.
    #[test]
    fn a_reasoning_item_never_delivered_is_a_parse_error() {
        let mut a = ResponsesAssembler::default();
        a.handle(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#)
            .unwrap();
        // completed carries no /response/output to backfill from.
        a.handle(r#"{"type":"response.completed","response":{}}"#)
            .unwrap();
        assert!(matches!(a.finish(), Err(ProviderError::Parse(_))));
    }

    /// Unknown item types open no block, stream nothing, and contribute no
    /// final block — forward compat with tool types hotl does not speak.
    #[test]
    fn unknown_item_types_open_no_block() {
        let events = [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"web_search_call","id":"ws_1"}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"web_search_call","id":"ws_1"}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"message"}}"#,
            r#"{"type":"response.output_text.delta","output_index":1,"delta":"hi"}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message"}}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ];
        let (streamed, done) = run(&events);
        let starts: Vec<_> = streamed
            .iter()
            .filter(|e| matches!(e, StreamEvent::BlockStart { .. }))
            .collect();
        assert_eq!(starts.len(), 1, "only the message opened a block");
        assert!(
            matches!(starts[0], StreamEvent::BlockStart { index: 0, .. }),
            "the ignored item consumed no block index"
        );
        let StreamEvent::Completed { blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["text"], "hi");
    }

    // ───────────────────────── HTTP level ─────────────────────────

    use std::sync::Mutex as StdMutex;

    use hotl_provider::key::KeySource;

    const SSE_OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hi\"}\n\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";

    async fn tcp_double(responses: Vec<&'static str>, seen: Arc<StdMutex<Vec<String>>>) -> String {
        hotl_provider_http::test_support::tcp_double(
            responses,
            hotl_provider_http::test_support::Record::Header("authorization"),
            seen,
        )
        .await
    }

    async fn tcp_double_requests(
        responses: Vec<&'static str>,
        seen: Arc<StdMutex<Vec<String>>>,
    ) -> String {
        hotl_provider_http::test_support::tcp_double(
            responses,
            hotl_provider_http::test_support::Record::Whole,
            seen,
        )
        .await
    }

    /// The success path over HTTP: the event sequence a consumer actually
    /// sees, including the per-item `BlockEnd` (T3-14).
    #[tokio::test]
    async fn a_successful_stream_yields_the_full_event_sequence() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_OK], seen.clone()).await;
        let p = OpenAiResponsesProvider::new(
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

    /// The unterminated-final-line case at the HTTP layer: a server that
    /// closes the socket right after its last `data:` line still produces a
    /// complete response.
    #[tokio::test]
    async fn a_stream_ending_without_a_trailing_newline_still_completes() {
        const SSE_NO_TRAILING_NEWLINE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hi\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}";
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_NO_TRAILING_NEWLINE], seen.clone()).await;
        let p = OpenAiResponsesProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(
            matches!(events.last(), Some(Ok(StreamEvent::Completed { .. }))),
            "the terminal event was dropped with the unterminated line: {events:?}"
        );
    }

    /// The wire says what the dialect promises: the request hits
    /// `…/responses` (not `…/chat/completions`) and the body carries
    /// `"store":false` on every request.
    #[tokio::test]
    async fn the_request_hits_the_responses_endpoint_with_store_false() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double_requests(vec![SSE_OK], seen.clone()).await;
        let p = OpenAiResponsesProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        let reqs = seen.lock().unwrap().clone();
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0].starts_with("POST /v1/responses "),
            "wrong path: {}",
            reqs[0].lines().next().unwrap_or_default()
        );
        assert!(reqs[0].contains("\"store\":false"), "{}", reqs[0]);
        assert!(!reqs[0].contains("chat/completions"));
    }

    /// D4: a 400 naming a prompt-cache field is a capability probe. The same
    /// sample is re-sent without the cache fields behind a `Retrying`
    /// notice, and the provider latches so the next `stream()` never probes.
    #[tokio::test]
    async fn a_rejected_breakpoint_probes_once_then_latches() {
        const REJECT_400: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 97\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"Unknown parameter: 'prompt_cache_options'.\",\"type\":\"invalid_request_error\"}}";
        assert_eq!(REJECT_400.split("\r\n\r\n").nth(1).unwrap().len(), 97);
        let has_cache_fields =
            |r: &str| r.contains("prompt_cache_options") || r.contains("prompt_cache_breakpoint");
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double_requests(vec![REJECT_400, SSE_OK, SSE_OK], seen.clone()).await;
        let p = OpenAiResponsesProvider::new(base, Arc::new(hotl_provider::key::StaticKey(None)));
        assert!(p.wants_explicit(&static_req()));

        let events: Vec<_> = p.stream(static_req()).collect::<Vec<_>>().await;
        let oks: Vec<_> = events.into_iter().map(|e| e.expect("no error")).collect();
        assert!(
            matches!(&oks[0], StreamEvent::Retrying { reason, delay_ms: 0, status: Some(400), .. }
                if reason.contains("prompt-cache breakpoints")),
            "{oks:?}"
        );
        assert!(matches!(oks[1], StreamEvent::Started { .. }));
        assert!(matches!(oks.last(), Some(StreamEvent::Completed { .. })));
        {
            let reqs = seen.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert!(reqs[0].contains("\"prompt_cache_options\""), "{}", reqs[0]);
            assert!(
                reqs[0].contains("\"prompt_cache_breakpoint\""),
                "{}",
                reqs[0]
            );
            assert!(!has_cache_fields(&reqs[1]), "{}", reqs[1]);
            assert!(
                reqs[1].contains("\"prompt_cache_key\""),
                "the routing key is not a breakpoint field: {}",
                reqs[1]
            );
        }

        // Latched: the second call on the same provider never probes.
        assert!(!p.wants_explicit(&static_req()));
        let events: Vec<_> = p.stream(static_req()).collect::<Vec<_>>().await;
        assert!(
            matches!(events[0], Ok(StreamEvent::Started { .. })),
            "{events:?}"
        );
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(!has_cache_fields(&reqs[2]), "{}", reqs[2]);
    }

    #[tokio::test]
    async fn provider_arm_does_not_panic_against_a_refused_target() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let p = OpenAiResponsesProvider::new(
            format!("http://{addr}"),
            Arc::new(hotl_provider::key::StaticKey(None)),
        );
        let guard = Provider::arm(&p);
        drop(guard);
    }

    mod pinned_wire {
        use super::*;
        use hotl_provider::{CachePolicy, CacheTtl};
        use hotl_types::{SyntheticReason, ToolResultItem, UserImage};
        use std::path::PathBuf;

        const MODEL: &str = "gpt-5.6-luna-1";
        const LIST_KEY: &str = "input";

        fn render(req: &SamplingRequest) -> String {
            let provider = OpenAiResponsesProvider::new(
                "http://127.0.0.1:9/v1".into(),
                Arc::new(hotl_provider::key::StaticKey(None)),
            );
            let explicit = provider.wants_explicit(req);
            wire_body(req, explicit)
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

        fn odd_corners() -> Vec<SamplingRequest> {
            let mut out = Vec::new();
            let mut mixed = request(vec![
                Item::System {
                    text: "ignored".into(),
                },
                Item::Unknown,
                user("start", 0),
                assistant(vec![
                    json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "gAAA==", "summary": [{"type": "summary_text", "text": "thought"}]}),
                    json!({"type": "thinking", "thinking": "secret", "signature": "sig=="}),
                    json!({"type": "redacted_thinking", "data": "d"}),
                    json!({"type": "reasoning_text", "text": "plain", "field": "reasoning"}),
                    json!({"type": "tool_use", "id": "c1", "name": "read", "input": {"path": "a\"b.rs", "n": [1, 2.5, null]}}),
                    json!({"type": "tool_use"}),
                    json!({"type": "text"}),
                    json!({"type": "text", "text": ""}),
                    json!({"type": "mystery", "text": "skip"}),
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
                user("unicode \u{1F600} \t tab", 2),
            ]);
            mixed.cache = CachePolicy::Static {
                prefix_ttl: CacheTtl::OneHour,
            };
            mixed.cache_key = Some("01J0SESSION".into());
            mixed.ephemeral_tail = hotl_provider::arc_items(vec![
                user("tail with an image", 1),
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
            for &effort in ALL_EFFORTS {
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
                for explicit in [false, true] {
                    let want = serde_json::to_string(&body_for(&req, explicit)).unwrap();
                    assert_eq!(wire_body(&req, explicit), want);
                    for send_images in [false, true] {
                        let body = ResponsesBody {
                            req: &req,
                            explicit,
                            send_images,
                        };
                        let mut reference = Vec::new();
                        for item in req.items.iter() {
                            convert_item(item, &mut reference, send_images, explicit);
                        }
                        for item in req.ephemeral_tail.iter() {
                            convert_item(item, &mut reference, send_images, false);
                        }
                        if let Some(tc) = &req.turn_context {
                            reference.push(json!({"role": "user", "content": tc}));
                        }
                        assert_eq!(
                            serde_json::to_string(&Input(&body)).unwrap(),
                            serde_json::to_string(&reference).unwrap()
                        );
                    }
                    checked += 1;
                }
            }
            assert!(checked > 40, "the corpus covers {checked} renders");
        }

        fn message_list_prefix<'a>(body: &'a str, key: &str) -> &'a str {
            let label = format!("\"{key}\":[");
            let start = body.find(&label).expect("the body has a message list") + label.len();
            let (mut depth, mut in_string, mut escaped) = (1usize, false, false);
            for (i, b) in body.bytes().enumerate().skip(start) {
                if in_string {
                    match b {
                        _ if escaped => escaped = false,
                        b'\\' => escaped = true,
                        b'"' => in_string = false,
                        _ => {}
                    }
                    continue;
                }
                match b {
                    b'"' => in_string = true,
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return &body[..i];
                        }
                    }
                    _ => {}
                }
            }
            panic!("the message list never closes");
        }

        #[test]
        fn a_longer_history_keeps_the_earlier_bytes() {
            let items = long_history();
            for n in 1..=items.len() - 2 {
                let short = render(&request(items[..n].to_vec()));
                let long = render(&request(items[..n + 2].to_vec()));
                let earlier = message_list_prefix(&short, LIST_KEY);
                assert!(
                    long.starts_with(earlier),
                    "adding two items changed the bytes of the first {n}"
                );
            }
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
            let p = OpenAiResponsesProvider::new(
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
