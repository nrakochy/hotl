//! Anthropic Messages API provider (`POST /v1/messages`, SSE streaming).
//!
//! Wire shapes per the Claude API docs: `message_start` → `content_block_start`
//! → `content_block_delta`* → `content_block_stop` → `message_delta` →
//! `message_stop`. Blocks are assembled verbatim from the wire (including
//! thinking signatures) so the next request can echo them byte-faithfully.
//!
//! M0 retry policy: 2 retries on 429/5xx/transport *before first event*,
//! honoring `retry-after` (a stream that dies mid-flight is surfaced, not
//! retried — replaying half a stream is M1 recovery work).

mod cache_plan;
mod sse;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use hotl_provider::key::{AuthAction, AuthRetry, KeySource};
use hotl_provider::{
    ArmGuard, CachePolicy, CacheTtl, Effort, EffortLadder, Provider, ProviderError,
    SamplingRequest, StreamEvent, ToolDef, Warmable, ALL_EFFORTS,
};
use hotl_types::{Item, StopReason, TokenUsage};
use serde_json::{json, Value};

/// §S3.2: bounds the warm request end-to-end (connect + TLS + response),
/// independent of (and shorter than) the client's own `connect_timeout` —
/// arming is opportunistic, so a slow/unroutable origin must not hold a
/// background task open for the client's full, much more generous, bound.
const ARM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub const DEFAULT_MODEL: &str = "claude-opus-4-8";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
const API_VERSION: &str = "2023-06-01";

/// Sent as `x-api-key` in subscription mode. Not a credential and not secret —
/// it exists only because some bridges validate that the header is *present*.
///
/// Still open (no bridge was reachable when this landed): if endpoints accept
/// the request with no `x-api-key` header at all, drop this and omit the
/// header — hotl would then transmit nothing resembling a credential, which is
/// strictly better. Nothing else in the design depends on the outcome.
const SUBSCRIPTION_PLACEHOLDER: &str = "hotl";

/// Resolve a configured base URL to the messages endpoint. Both base
/// spellings are accepted — see [`hotl_provider::v1_base`].
pub fn messages_url(base: &str) -> String {
    format!("{}/messages", hotl_provider::v1_base(base))
}

/// The one client constructor. A default `reqwest` client has no connect
/// timeout, no read timeout, and no keepalive; T1-4 traces a wedged session
/// straight back to it.
///
/// `expect` rather than a fallback to a default client on purpose: T3-12 found
/// exactly that fallback silently discarding a redirect policy and a timeout
/// elsewhere in the tree. A client that cannot be built with these options is
/// a broken TLS backend, and shipping an unbounded client instead is worse
/// than failing loudly at construction.
fn http_client(connect: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .tcp_keepalive(std::time::Duration::from_secs(30))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        // §S3.2: an HTTP/2 ping every 15s, even while the connection is
        // otherwise idle, keeps a pooled connection alive across a human's
        // multi-minute pause instead of it being reclaimed and re-paying
        // DNS+TCP+TLS on the next sample.
        .http2_keep_alive_interval(std::time::Duration::from_secs(15))
        .http2_keep_alive_while_idle(true)
        .build()
        .expect("reqwest client with timeouts (TLS backend unavailable?)")
}

pub struct AnthropicProvider {
    client: reqwest::Client,
    key_source: Arc<dyn KeySource>,
    api_url: String,
    no_credential: bool,
    headers_timeout: std::time::Duration,
    stream_idle_timeout: std::time::Duration,
    /// The endpoint refused `output_config.format` once (0073 D11): every
    /// later request from this provider leaves it off. Process-wide by way
    /// of the provider being process-wide — a gateway in front of an older
    /// model costs one wasted attempt, never a failed run.
    format_rejected: Arc<std::sync::atomic::AtomicBool>,
    /// §S3.2 idempotency: `0` when idle, else the generation token of the
    /// in-flight warm request — so a re-arm while already armed is a no-op
    /// instead of a duplicate handshake. A generation (not a plain bool) so
    /// a guard whose own task already finished can never clobber a *later*
    /// arm's state if it is dropped late: its cancel closure only clears
    /// the flag if it still holds *its own* token (see `spawn_arm`). Shared
    /// (not per-`ArmGuard`) because idempotency is a property of the
    /// provider's pool, not of any one caller's guard.
    armed: Arc<AtomicU64>,
}

/// Anthropic's five rungs, gated on the catalog's `caps.effort`.
pub struct AnthropicLadder;

impl EffortLadder for AnthropicLadder {
    fn rungs(&self, model: &str) -> &'static [Effort] {
        match hotl_provider::catalog::lookup(model) {
            Some(m) if m.caps.effort => ALL_EFFORTS,
            Some(_) => &[],
            // Uncatalogued: fail open, exactly like `supports_images`. A model
            // that rejects the field answers with its own 400, which is
            // surfaced honestly; silently dropping the user's setting is the
            // worse lie.
            None => ALL_EFFORTS,
        }
    }
}

impl AnthropicProvider {
    pub fn new(key_source: Arc<dyn KeySource>) -> Self {
        Self {
            client: http_client(hotl_provider::timeouts::CONNECT),
            key_source,
            api_url: messages_url(DEFAULT_BASE_URL),
            no_credential: false,
            headers_timeout: hotl_provider::timeouts::HEADERS,
            stream_idle_timeout: hotl_provider::timeouts::STREAM_IDLE,
            armed: Arc::new(AtomicU64::new(0)),
            format_rejected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Override the defaults (a slow local endpoint, or a test that wants a
    /// short bound). `connect` rebuilds the client.
    pub fn with_timeouts(
        mut self,
        connect: std::time::Duration,
        headers: std::time::Duration,
        stream_idle: std::time::Duration,
    ) -> Self {
        self.client = http_client(connect);
        self.headers_timeout = headers;
        self.stream_idle_timeout = stream_idle;
        self
    }

    /// Point at an Anthropic-shaped endpoint that is not Anthropic.
    pub fn with_base_url(mut self, base: &str) -> Self {
        self.api_url = messages_url(base);
        self
    }

    /// Subscription mode: hotl holds no credential; the endpoint
    /// authenticates upstream on its own.
    ///
    /// The `key_source` is never consulted once this is set. That is the
    /// point, not an optimization: a user switching to a local bridge will
    /// often still have `ANTHROPIC_API_KEY` exported, and forwarding it would
    /// hand a production credential to a proxy they never meant to trust with
    /// one. Suppression lives here as well as in provider selection so no
    /// wiring mistake upstream can leak the key.
    pub fn subscription(mut self) -> Self {
        self.no_credential = true;
        self
    }
}

/// Single-pass borrowed serialization of one request body (0033 Task 6):
/// `Serialize` writes every string — texts, tool results, base64 image
/// payloads — straight from the `Arc`ed items. No intermediate `Value` tree,
/// no clone of any payload, one serialization pass per sample.
///
/// INVARIANT: byte-identical to the retired `Value`-tree builder. The
/// workspace's serde_json has no `preserve_order`, so every `json!` map
/// serialized its keys in ASCII-alphabetical order — every map here is
/// hand-emitted in exactly that order. Enforced by
/// `wire_body_bytes_match_the_value_tree_reference`, whose oracle
/// (`build_body_reference`) is the old builder verbatim.
struct WireBody<'a> {
    req: &'a SamplingRequest,
    plan: Option<cache_plan::Plan>,
    /// The lifetime the PREFIX marker and the rolling ANCHOR markers ask
    /// for (Task 4). Meaningless when `mark` is false (`CachePolicy::Off`
    /// emits no `cache_control` at all, so this value is never read) —
    /// `FiveMinutes` is just a harmless placeholder for that case.
    ttl: CacheTtl,
    /// Derived ONCE and consulted by both the planner and both render
    /// passes: the plan's block arithmetic and the rendered block layout
    /// must agree on whether image blocks exist, or markers land on the
    /// wrong blocks and every sample re-bills its history at write price.
    send_images: bool,
    mark: bool,
    effort: Option<Effort>,
    /// `output_config.format` (0073 D8): the adapted schema a retry turn
    /// carries, when the model supports it and the endpoint has not refused.
    format: Option<&'a Value>,
    /// Markers emitted so far — the debug-only budget check the old builder
    /// ran over its finished tree, kept live during serialization. The API
    /// rejects a fifth `cache_control`, and the budget is spent by two
    /// independent pieces of code (the prefix marker, the plan's anchors).
    markers: std::cell::Cell<usize>,
}

impl<'a> WireBody<'a> {
    fn new(req: &'a SamplingRequest) -> Self {
        Self::with_format(req, true)
    }

    /// `format_on = false` renders the same request without
    /// `output_config.format` — the probe's fallback body (0073 D11).
    fn with_format(req: &'a SamplingRequest, format_on: bool) -> Self {
        let mark = req.cache.marks_breakpoints();
        let ttl = match req.cache {
            CachePolicy::Static { prefix_ttl } => prefix_ttl,
            CachePolicy::Off => CacheTtl::FiveMinutes,
        };
        let send_images = hotl_provider::catalog::supports_images(&req.model);
        // One plan per body, from the durable items alone — see `cache_plan`
        // for why the planner may not remember anything.
        let plan = mark.then(|| cache_plan::plan(&req.items, send_images));
        let effort = req
            .effort
            .and_then(|e| AnthropicLadder.resolve(&req.model, e));
        let format = req.output_format.as_deref().filter(|_| {
            format_on && hotl_provider::catalog::supports_structured_output(&req.model)
        });
        Self {
            req,
            plan,
            ttl,
            send_images,
            mark,
            effort,
            format,
            markers: std::cell::Cell::new(0),
        }
    }

    /// The marker for one durable block, if the plan named it — LATEST
    /// renders plain, anchors honor the TTL (Task 4's rule).
    fn marker(&self, item: usize, block: usize) -> Option<Value> {
        let p = self.plan.as_ref()?;
        if p.is_latest(item, block) {
            Some(json!({"type": "ephemeral"}))
        } else if p.is_anchor(item, block) {
            Some(ttl_marker(self.ttl))
        } else {
            None
        }
    }

    /// Claim one of the request's `cache_control` slots, or refuse once the
    /// budget is spent. A compare and a `Cell` store, no allocation — the
    /// release-build twin of the `debug_assert` in `serialize`, which
    /// [`cache_plan::Plan::bounded`] already makes unreachable. A dropped
    /// marker costs one cached segment; a fifth marker costs a 400.
    fn take_marker(&self) -> bool {
        let n = self.markers.get();
        if n >= cache_plan::MAX_BREAKPOINTS {
            return false;
        }
        self.markers.set(n + 1);
        true
    }
}

impl serde::Serialize for WireBody<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let req = self.req;
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("max_tokens", &req.max_tokens)?;
        map.serialize_entry("messages", &Messages(self))?;
        map.serialize_entry("model", &req.model)?;
        if self.effort.is_some() || self.format.is_some() {
            map.serialize_entry(
                "output_config",
                &OutputConfig {
                    effort: self.effort,
                    format: self.format,
                },
            )?;
        }
        map.serialize_entry("stream", &true)?;
        // ONE prefix marker, not two. Render order is tools → system, so a
        // marker on the last system block already seals tools *and* system as
        // a single cached segment. The tools marker survives only as the
        // fallback for a request with no system prompt at all.
        if !req.system.is_empty() {
            map.serialize_entry("system", &SystemField(self))?;
        }
        if req.thinking {
            map.serialize_entry("thinking", &Thinking)?;
        }
        if !req.tools.is_empty() {
            map.serialize_entry("tools", &ToolsField(self))?;
        }
        let out = map.end()?;
        debug_assert!(
            self.markers.get() <= cache_plan::MAX_BREAKPOINTS,
            "{} cache_control markers exceeds the API budget of {}",
            self.markers.get(),
            cache_plan::MAX_BREAKPOINTS
        );
        Ok(out)
    }
}

/// `{"effort": "...", "format": {"schema": …, "type": "json_schema"}}` — the
/// created-if-absent `output_config` object, keys in ASCII order (the
/// workspace's serde_json has no `preserve_order`, and the byte oracle sorts
/// the same way).
struct OutputConfig<'a> {
    effort: Option<Effort>,
    format: Option<&'a Value>,
}

impl serde::Serialize for OutputConfig<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        if let Some(e) = self.effort {
            map.serialize_entry("effort", e.as_str())?;
        }
        if let Some(schema) = self.format {
            map.serialize_entry("format", &FormatField(schema))?;
        }
        map.end()
    }
}

/// `{"schema": …, "type": "json_schema"}` — `schema` before `type`, ASCII order.
struct FormatField<'a>(&'a Value);

impl serde::Serialize for FormatField<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("schema", self.0)?;
        map.serialize_entry("type", "json_schema")?;
        map.end()
    }
}

/// `display` defaults to "omitted" on current models: without it the stream
/// still bills reasoning tokens and every `thinking_delta` arrives empty
/// (T3-15).
struct Thinking;

impl serde::Serialize for Thinking {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("display", "summarized")?;
        map.serialize_entry("type", "adaptive")?;
        map.end()
    }
}

/// The one-element `system` array, marker included when caching is on.
struct SystemField<'a>(&'a WireBody<'a>);

impl serde::Serialize for SystemField<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        struct Block<'a>(&'a WireBody<'a>);
        impl serde::Serialize for Block<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(None)?;
                if self.0.mark && self.0.take_marker() {
                    map.serialize_entry("cache_control", &ttl_marker(self.0.ttl))?;
                }
                map.serialize_entry("text", self.0.req.system.as_ref())?;
                map.serialize_entry("type", "text")?;
                map.end()
            }
        }
        let mut seq = s.serialize_seq(Some(1))?;
        seq.serialize_element(&Block(self.0))?;
        seq.end()
    }
}

/// The `tools` array — schemas serialized by reference, the last entry
/// carrying the fallback prefix marker when there is no system prompt.
struct ToolsField<'a>(&'a WireBody<'a>);

impl serde::Serialize for ToolsField<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        struct Entry<'a> {
            body: &'a WireBody<'a>,
            tool: &'a ToolDef,
            marked: bool,
        }
        impl serde::Serialize for Entry<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(None)?;
                if self.marked && self.body.take_marker() {
                    map.serialize_entry("cache_control", &ttl_marker(self.body.ttl))?;
                }
                map.serialize_entry("description", &self.tool.description)?;
                map.serialize_entry("input_schema", &self.tool.input_schema)?;
                map.serialize_entry("name", &self.tool.name)?;
                map.end()
            }
        }
        let tools = &self.0.req.tools;
        let fallback = self.0.mark && self.0.req.system.is_empty();
        let mut seq = s.serialize_seq(Some(tools.len()))?;
        for (i, tool) in tools.iter().enumerate() {
            seq.serialize_element(&Entry {
                body: self.0,
                tool,
                marked: fallback && i + 1 == tools.len(),
            })?;
        }
        seq.end()
    }
}

/// The `messages` array: durable items (with the plan), then the ephemeral
/// suffix (planless — those items were never seen by the planner), then MOIM
/// last of all, after every cache marker (suffix position).
struct Messages<'a>(&'a WireBody<'a>);

impl serde::Serialize for Messages<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let body = self.0;
        let mut seq = s.serialize_seq(None)?;
        for (idx, item) in body.req.items.iter().enumerate() {
            // System items never reach the wire from here — the system prompt
            // travels in the request's `system` field. The skip keeps `idx`
            // aligned with the plan's item indices (the plan walks the same
            // full list).
            if matches!(&**item, Item::System { .. } | Item::Unknown) {
                continue;
            }
            seq.serialize_element(&Msg {
                body,
                item,
                idx,
                planned: true,
            })?;
        }
        for item in body.req.ephemeral_tail.iter() {
            if matches!(&**item, Item::System { .. } | Item::Unknown) {
                continue;
            }
            seq.serialize_element(&Msg {
                body,
                item,
                idx: 0,
                planned: false,
            })?;
        }
        if let Some(tc) = &body.req.turn_context {
            seq.serialize_element(&Moim(tc))?;
        }
        seq.end()
    }
}

/// One item as a wire message. `planned` is true only for durable items —
/// the ephemeral tail never carries markers.
struct Msg<'a> {
    body: &'a WireBody<'a>,
    item: &'a Item,
    idx: usize,
    planned: bool,
}

impl serde::Serialize for Msg<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        match self.item {
            Item::User { text, images, .. } => {
                map.serialize_entry(
                    "content",
                    &UserContent {
                        body: self.body,
                        idx: self.idx,
                        planned: self.planned,
                        text,
                        images,
                    },
                )?;
                map.serialize_entry("role", "user")?;
            }
            // Echoed verbatim, never marked: these blocks carry thinking
            // signatures the API validates byte for byte. The one exception
            // is the Responses dialect's `reasoning` items (a session can
            // cross dialects via /reload) — dropped by the narrow
            // [`is_foreign_reasoning`].
            Item::Assistant { blocks, .. } => {
                map.serialize_entry("content", &AssistantContent(blocks))?;
                map.serialize_entry("role", "assistant")?;
            }
            Item::ToolResults { results } => {
                map.serialize_entry(
                    "content",
                    &ResultsContent {
                        body: self.body,
                        idx: self.idx,
                        planned: self.planned,
                        results,
                    },
                )?;
                map.serialize_entry("role", "user")?;
            }
            Item::System { .. } | Item::Unknown => {
                unreachable!("Messages filters these before constructing a Msg")
            }
        }
        map.end()
    }
}

/// A user item's content: image blocks first (API guidance), then the one
/// markable text block. When the model's catalog row refuses images the
/// blocks are dropped and the text gains one deterministic omission note —
/// inside this block, never a new one, so the plan's arithmetic (built with
/// the same flag) still matches.
struct UserContent<'a> {
    body: &'a WireBody<'a>,
    idx: usize,
    planned: bool,
    text: &'a str,
    images: &'a [hotl_types::UserImage],
}

impl serde::Serialize for UserContent<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(None)?;
        if self.body.send_images {
            for img in self.images {
                seq.serialize_element(&ImageBlock(img))?;
            }
        }
        let text_block = if self.body.send_images {
            self.images.len()
        } else {
            0
        };
        let rendered = if self.body.send_images {
            std::borrow::Cow::Borrowed(self.text)
        } else {
            hotl_provider::transform::text_with_omitted_images(self.text, self.images.len())
        };
        let cc = if self.planned {
            self.body.marker(self.idx, text_block)
        } else {
            None
        };
        seq.serialize_element(&TextBlock {
            body: self.body,
            text: rendered.as_ref(),
            cc,
        })?;
        seq.end()
    }
}

/// `{"cache_control"?, "text", "type": "text"}`, keys in that (alphabetical)
/// order.
struct TextBlock<'a> {
    body: &'a WireBody<'a>,
    text: &'a str,
    cc: Option<Value>,
}

impl serde::Serialize for TextBlock<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        if let Some(cc) = self.cc.as_ref().filter(|_| self.body.take_marker()) {
            map.serialize_entry("cache_control", cc)?;
        }
        map.serialize_entry("text", self.text)?;
        map.serialize_entry("type", "text")?;
        map.end()
    }
}

/// `{"source": {"data", "media_type", "type": "base64"}, "type": "image"}` —
/// the base64 payload written borrowed, never cloned.
struct ImageBlock<'a>(&'a hotl_types::UserImage);

impl serde::Serialize for ImageBlock<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        struct Source<'a>(&'a hotl_types::UserImage);
        impl serde::Serialize for Source<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(None)?;
                map.serialize_entry("data", &*self.0.data)?;
                map.serialize_entry("media_type", &self.0.media_type)?;
                map.serialize_entry("type", "base64")?;
                map.end()
            }
        }
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("source", &Source(self.0))?;
        map.serialize_entry("type", "image")?;
        map.end()
    }
}

/// Assistant blocks by reference — stored `Value`s serialized in place.
struct AssistantContent<'a>(&'a [Value]);

impl serde::Serialize for AssistantContent<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(None)?;
        for block in self.0.iter().filter(|b| !is_foreign_reasoning(b)) {
            seq.serialize_element(block)?;
        }
        seq.end()
    }
}

/// Tool results as user content — interior positions are markable: an anchor
/// inside a wide batch is what keeps the next marker within the API's
/// lookback.
struct ResultsContent<'a> {
    body: &'a WireBody<'a>,
    idx: usize,
    planned: bool,
    results: &'a [hotl_types::ToolResultItem],
}

impl serde::Serialize for ResultsContent<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        struct Block<'a> {
            body: &'a WireBody<'a>,
            r: &'a hotl_types::ToolResultItem,
            cc: Option<Value>,
        }
        impl serde::Serialize for Block<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(None)?;
                if let Some(cc) = self.cc.as_ref().filter(|_| self.body.take_marker()) {
                    map.serialize_entry("cache_control", cc)?;
                }
                map.serialize_entry("content", &self.r.content)?;
                if self.r.is_error {
                    map.serialize_entry("is_error", &true)?;
                }
                map.serialize_entry("tool_use_id", &self.r.tool_use_id)?;
                map.serialize_entry("type", "tool_result")?;
                map.end()
            }
        }
        let mut seq = s.serialize_seq(Some(self.results.len()))?;
        for (block, r) in self.results.iter().enumerate() {
            let cc = if self.planned {
                self.body.marker(self.idx, block)
            } else {
                None
            };
            seq.serialize_element(&Block {
                body: self.body,
                r,
                cc,
            })?;
        }
        seq.end()
    }
}

/// The MOIM `<turn-context …>` message — last of all, after the cache
/// marker: it changes every sample without invalidating the cached prefix.
struct Moim<'a>(&'a str);

impl serde::Serialize for Moim<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        struct Content<'a>(&'a str);
        impl serde::Serialize for Content<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut seq = s.serialize_seq(Some(1))?;
                seq.serialize_element(&TextBlockPlain(self.0))?;
                seq.end()
            }
        }
        struct TextBlockPlain<'a>(&'a str);
        impl serde::Serialize for TextBlockPlain<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(None)?;
                map.serialize_entry("text", self.0)?;
                map.serialize_entry("type", "text")?;
                map.end()
            }
        }
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("content", &Content(self.0))?;
        map.serialize_entry("role", "user")?;
        map.end()
    }
}

/// The exact JSON bytes this provider puts on the wire for `req`.
///
/// `#[doc(hidden)] pub` so a test can assert two `SamplingRequest`s
/// serialize *identically at the wire level*, not merely structurally —
/// commit-protocol.md case 9 requires the adopted speculative request to be
/// proven equal to the sequential rebuild "against the provider-serialized
/// body". It is the same [`WireBody`] serialization
/// [`AnthropicProvider::stream`] sends, not a test-only reimplementation —
/// which is what makes an assertion over these bytes an assertion about the
/// wire. Since 0033 Task 6 it returns the final bytes themselves: no `Value`
/// round-trip stands between the assertion and the wire.
#[doc(hidden)]
pub fn wire_body(req: &SamplingRequest) -> String {
    serde_json::to_string(&WireBody::new(req)).expect("a request body always serializes")
}

#[cfg(test)] // the Value-tree reference oracle's tool renderer
/// `"strict": true` per tool would be emitted here, gated by a future
/// `Caps.strict_tools` (0073 D12) — not now: plan mode and wrap-up swap the
/// roster per turn, and every roster change recompiles the grammar.
fn tool_json(t: &ToolDef) -> Value {
    json!({"name": t.name, "description": t.description, "input_schema": t.input_schema})
}

/// A 400/422 whose structured message names the structured-output field:
/// the endpoint predates or refuses `output_config.format` (0073 D11). Like
/// the OpenAI crate's `rejects_max_completion_tokens`, matched on API error
/// text only — the RELIABILITY.md carve-out.
pub fn rejects_output_format(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Http { status, message, .. }
            if (*status == 400 || *status == 422)
                && (message.contains("output_config")
                    || message.contains("format")
                    || message.contains("json_schema"))
    )
}

/// The `cache_control` value a ttl-eligible marker (prefix or rolling anchor)
/// emits. `FiveMinutes` stays byte-identical to the pre-Task-4 wire shape —
/// no `ttl` key at all, since Anthropic's default breakpoint lifetime already
/// *is* five minutes — only `OneHour` needs to say so explicitly.
fn ttl_marker(ttl: CacheTtl) -> Value {
    match ttl {
        CacheTtl::FiveMinutes => json!({"type": "ephemeral"}),
        CacheTtl::OneHour => json!({"type": "ephemeral", "ttl": "1h"}),
    }
}

/// A Responses-dialect `reasoning` item riding in canonical assistant
/// blocks: foreign to this wire (its encrypted content is another
/// provider's), so it is dropped at render. Exactly `"reasoning"`, nothing
/// else — this dialect's own signed `thinking`/`redacted_thinking` must keep
/// round-tripping untouched. Shared with `cache_plan::item_blocks` so the
/// plan's block arithmetic and the rendered wire can never disagree about
/// how many blocks an assistant item contributes.
/// This is also what a `/model` switch across dialects relies on (0067): the
/// log is never stripped; the other dialect's blocks drop here, at render.
pub(crate) fn is_foreign_reasoning(b: &Value) -> bool {
    matches!(
        b.get("type").and_then(Value::as_str),
        Some("reasoning" | "reasoning_text")
    )
}

/// Render `items` as Anthropic messages, placing a cache breakpoint on every
/// block `plan` names.
///
/// `plan` is only ever `Some` for a request's **durable** items: the ephemeral
/// suffix is a separate list ([`SamplingRequest::ephemeral_tail`]) rendered by
/// a second, planless call, so there is no ephemeral item in scope here to
/// mis-mark. Ephemerality is positional now, not a tag to test — a
/// `Todos`-tagged item that really is durable (an old fork log seeded before
/// the split committed one) is a legitimate marker candidate like any other.
///
/// The plan's item indices index `items` (skipped items included), so this
/// loop and [`cache_plan::plan`] must walk the list the same way — that shared
/// walk is why `cache_plan::item_blocks` is required to mirror the match arms
/// below, and why `send_images` here MUST be the same flag the plan was built
/// with (the body serializer derives it once from the model's catalog row).
///
/// `ttl` is only ever consulted for a rolling ANCHOR: the LATEST marker
/// (`Plan::is_latest`) always renders plain (Task 4's rule — see
/// `CachePolicy::Static`'s doc comment for why), regardless of what the
/// caller passed. Ignored entirely when `plan` is `None` (the ephemeral tail
/// has no plan and so never marks anything).
#[cfg(test)] // the Value-tree reference oracle's message renderer
fn build_messages<I: std::borrow::Borrow<Item>>(
    items: &[I],
    plan: Option<&cache_plan::Plan>,
    ttl: CacheTtl,
    send_images: bool,
) -> Vec<Value> {
    let marker = |idx: usize, block: usize| -> Option<Value> {
        let p = plan?;
        if p.is_latest(idx, block) {
            Some(json!({"type": "ephemeral"}))
        } else if p.is_anchor(idx, block) {
            Some(ttl_marker(ttl))
        } else {
            None
        }
    };
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        match item.borrow() {
            // System items never reach the wire from here — the system prompt
            // travels in the request's `system` field (context assembly owns it).
            Item::System { .. } | Item::Unknown => continue,
            Item::User { text, images, .. } => {
                // Images render before the text block (API guidance), and the
                // text block is the only markable one: a marker there seals
                // the image bytes before it into the cached prefix. When the
                // model's catalog row refuses images, the blocks are dropped
                // and the text gains one deterministic omission note — inside
                // this block, never a new one, so the plan's arithmetic
                // (which was built with the same flag) still matches.
                let mut content = Vec::with_capacity(images.len() + 1);
                if send_images {
                    for img in images {
                        content.push(json!({"type": "image", "source": {
                            "type": "base64",
                            "media_type": img.media_type,
                            "data": img.data,
                        }}));
                    }
                }
                let text_block = if send_images { images.len() } else { 0 };
                let rendered = if send_images {
                    std::borrow::Cow::Borrowed(text.as_str())
                } else {
                    hotl_provider::transform::text_with_omitted_images(text, images.len())
                };
                let mut block = json!({"type": "text", "text": rendered.as_ref()});
                if let Some(cc) = marker(idx, text_block) {
                    block["cache_control"] = cc;
                }
                content.push(block);
                out.push(json!({"role": "user", "content": content}));
            }
            // Echoed verbatim, never marked: these blocks carry thinking
            // signatures the API validates byte for byte. The one exception
            // is the Responses dialect's `reasoning` items (a session can
            // cross dialects via /reload) — dropped here by the narrow
            // [`is_foreign_reasoning`], never by the broader
            // `strip_foreign_reasoning`, which would also strip this
            // dialect's own signed thinking.
            Item::Assistant { blocks, .. } => {
                let content: Vec<&Value> =
                    blocks.iter().filter(|b| !is_foreign_reasoning(b)).collect();
                out.push(json!({"role": "assistant", "content": content}));
            }
            Item::ToolResults { results } => {
                let content: Vec<Value> = results
                    .iter()
                    .enumerate()
                    .map(|(block, r)| {
                        let mut v = json!({
                            "type": "tool_result",
                            "tool_use_id": r.tool_use_id,
                            "content": r.content,
                        });
                        if r.is_error {
                            v["is_error"] = json!(true);
                        }
                        // Interior positions are markable: an anchor inside a
                        // wide batch is what keeps the next marker within the
                        // API's lookback.
                        if let Some(cc) = marker(idx, block) {
                            v["cache_control"] = cc;
                        }
                        v
                    })
                    .collect();
                out.push(json!({"role": "user", "content": content}));
            }
        }
    }
    out
}

/// Every `cache_control` in a built body, counted structurally.
#[cfg(test)] // the live path counts during serialization (`WireBody::markers`)
fn count_markers(v: &Value) -> usize {
    match v {
        Value::Object(map) => {
            usize::from(map.contains_key("cache_control"))
                + map.values().map(count_markers).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_markers).sum(),
        _ => 0,
    }
}

/// One send attempt, classified. Keeps the stream generator small while
/// letting it yield `Retrying` events live (during the backoff, not after).
enum Attempt {
    Ok(reqwest::Response),
    Retry {
        reason: String,
        wait: std::time::Duration,
        /// The status behind it, when there was one (0061 T15).
        status: Option<u16>,
        /// The failed response's request id, when it had one.
        request_id: Option<String>,
    },
    Fail(ProviderError),
}

fn classify_send(err: ProviderError, attempt: u32, reason: String) -> Attempt {
    match hotl_provider::retry::classify(&err, attempt) {
        hotl_provider::retry::Decision::Retry { delay } => Attempt::Retry {
            reason,
            wait: hotl_provider::retry::with_jitter(delay),
            status: hotl_provider::retry::status_of(&err),
            request_id: match &err {
                ProviderError::Http { request_id, .. } => request_id.clone(),
                _ => None,
            },
        },
        hotl_provider::retry::Decision::Fatal => Attempt::Fail(err),
    }
}

async fn classify_response(resp: reqwest::Response, attempt: u32) -> Attempt {
    if resp.status().is_success() {
        return Attempt::Ok(resp);
    }
    let status = resp.status().as_u16();
    let request_id = hotl_provider::request_id_of(|h| {
        resp.headers()
            .get(h)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    });
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| hotl_provider::retry::parse_retry_after(v, hotl_provider::retry::now_unix()));
    // Read the error class before the body consumes the response.
    let error_type = resp
        .headers()
        .get("x-amzn-errortype")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body = resp.text().await.unwrap_or_default();
    let message = hotl_provider::api_error::detail(error_type.as_deref(), &body);
    if status == 401 || status == 403 {
        return Attempt::Fail(ProviderError::Auth(message));
    }
    let err = ProviderError::Http {
        status,
        message,
        retry_after,
        request_id,
    };
    classify_send(err, attempt, format!("HTTP {status}"))
}

async fn send_attempt(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    body: &[u8],
    attempt: u32,
) -> Attempt {
    let sent = client
        .post(url)
        .header("x-api-key", api_key)
        .header("anthropic-version", API_VERSION)
        .header("content-type", "application/json")
        // Pre-serialized once per request (`WireBody`); a retry re-sends the
        // same bytes instead of re-serializing the whole session.
        .body(body.to_vec())
        .send()
        .await;
    match sent {
        Ok(resp) => classify_response(resp, attempt).await,
        Err(e) => {
            let reason = e.to_string();
            classify_send(ProviderError::Transport(reason.clone()), attempt, reason)
        }
    }
}

/// Handles one `Attempt::Fail(Auth)` outcome: refresh-and-retry once per
/// request (via `auth_retry`), or surface. `Ok(reason)` means the key was
/// refreshed — yield a `Retrying` event with `reason` and loop again.
/// `Err` means surface the auth error and stop.
async fn handle_auth_fail(
    source: &Arc<dyn KeySource>,
    auth_retry: &mut AuthRetry,
    msg: String,
) -> Result<String, ProviderError> {
    match auth_retry.on_auth_error(source.refreshable()) {
        AuthAction::RefreshAndRetry => match source.refresh().await {
            Ok(()) => Ok("auth failed — re-running api_key_helper".into()),
            Err(ke) => Err(ProviderError::Auth(format!(
                "{msg} (key refresh also failed: {ke})"
            ))),
        },
        AuthAction::Surface => Err(ProviderError::Auth(msg)),
    }
}

/// Process-wide source of `spawn_arm` generation tokens (§S3.2). Global
/// rather than per-provider: uniqueness across the process's lifetime is all
/// a token needs, and a single counter is simpler than threading a
/// per-provider one through — see the field doc on `AnthropicProvider::armed`
/// for why a token, not a plain bool, is load-bearing here.
static NEXT_ARM_TOKEN: AtomicU64 = AtomicU64::new(1);

/// §S3.2: fire one lightweight, credential-free GET at `url` to populate
/// `client`'s connection pool — the TCP+TLS handshake is the point; a 4xx
/// response is a fine outcome and every error is swallowed (failure must be
/// invisible: arming a session must never surface a warning, let alone fail
/// it, over a background optimization). `armed` makes concurrent/back-to-back
/// arms idempotent: a re-arm while a warm request is already in flight is a
/// no-op rather than a second connection. Each real (non-noop) call claims a
/// fresh generation token and only ever clears `armed` via a
/// compare-exchange against *that* token, so a guard whose task already
/// finished can't clobber a later, still-in-flight arm if it's dropped late.
fn spawn_arm(client: reqwest::Client, url: String, armed: Arc<AtomicU64>) -> ArmGuard {
    if armed.load(Ordering::Acquire) != 0 {
        return ArmGuard::noop();
    }
    let token = NEXT_ARM_TOKEN.fetch_add(1, Ordering::Relaxed);
    if armed
        .compare_exchange(0, token, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Lost a race to another concurrent arm() — that one owns arming now.
        return ArmGuard::noop();
    }
    let task_flag = armed.clone();
    let handle = tokio::spawn(async move {
        let _ = tokio::time::timeout(ARM_TIMEOUT, client.get(&url).send()).await;
        let _ = task_flag.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    });
    let cancel_flag = armed;
    ArmGuard::new(move || {
        handle.abort();
        // A no-op if the task already cleared it (raced us to completion)
        // or if a later arm() has already superseded this token — either
        // way, this guard only ever clears state it still owns.
        let _ = cancel_flag.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    })
}

impl Warmable for AnthropicProvider {
    fn arm(&self) -> ArmGuard {
        spawn_arm(
            self.client.clone(),
            self.api_url.clone(),
            self.armed.clone(),
        )
    }
}

impl Provider for AnthropicProvider {
    fn arm(&self) -> ArmGuard {
        <Self as Warmable>::arm(self)
    }

    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let client = self.client.clone();
        // One borrowed pass, straight to bytes — serialization is still
        // charged here, before the first await point, so the ledger's
        // `RequestBuilt` stamp keeps meaning what it says.
        // The structured-output probe (0073 D11): the format rides until the
        // endpoint refuses it once, then never again from this provider.
        let format_rejected = self.format_rejected.clone();
        let mut with_format = req.output_format.is_some()
            && hotl_provider::catalog::supports_structured_output(&req.model)
            && !format_rejected.load(Ordering::Relaxed);
        let mut body = serde_json::to_vec(&WireBody::with_format(&req, with_format))
            .expect("a request body always serializes");
        let source = self.key_source.clone();
        let api_url = self.api_url.clone();
        let no_credential = self.no_credential;
        let headers_timeout = self.headers_timeout;
        let stream_idle_timeout = self.stream_idle_timeout;

        Box::pin(async_stream::stream! {
            // INVARIANT (T2-16): `attempt` counts network/HTTP attempts only.
            // An auth refresh is a separate, once-per-request budget owned by
            // `AuthRetry`, so a 401 → refresh → 429 sequence still has its
            // full retry allowance. Enforced by
            // `the_auth_refresh_does_not_consume_a_retry_slot`.
            let mut attempts_used: u32 = 0;
            let mut auth_retry = AuthRetry::default();
            let response = loop {
                let attempt = attempts_used + 1;
                // Subscription mode short-circuits before `source.get()` — the
                // key source is never consulted, so an environment key cannot
                // reach a bridge even if one is configured.
                let key = if no_credential {
                    SUBSCRIPTION_PLACEHOLDER.to_string()
                } else {
                    match source.get().await {
                        Ok(Some(k)) => k,
                        Ok(None) => {
                            yield Err(ProviderError::Auth(
                                "no Anthropic key: set ANTHROPIC_API_KEY, configure [provider] api_key_helper, \
                                 or point [provider] base_url at an endpoint that authenticates for you and set \
                                 auth = \"subscription\"".into(),
                            ));
                            return;
                        }
                        Err(e) => {
                            yield Err(ProviderError::Auth(e.0));
                            return;
                        }
                    }
                };
                let sent = tokio::time::timeout(
                    headers_timeout,
                    send_attempt(&client, &api_url, &key, &body, attempt),
                )
                .await;
                let outcome = match sent {
                    Ok(a) => a,
                    // A timed-out attempt is retryable, not terminal.
                    Err(_) => classify_send(
                        ProviderError::Transport(format!(
                            "no response headers within {}s",
                            headers_timeout.as_secs()
                        )),
                        attempt,
                        "response header timeout".into(),
                    ),
                };
                match outcome {
                    Attempt::Ok(resp) => break resp,
                    Attempt::Retry { reason, wait, status, request_id } => {
                        attempts_used = attempt;
                        // The delay reported is the one about to be slept, so
                        // a countdown on screen is the truth.
                        yield Ok(StreamEvent::Retrying {
                            attempt,
                            max: hotl_provider::retry::MAX_ATTEMPTS,
                            reason,
                            delay_ms: wait.as_millis() as u64,
                            status,
                            request_id,
                        });
                        tokio::time::sleep(wait).await;
                    }
                    Attempt::Fail(ProviderError::Auth(msg)) => {
                        // attempts_used deliberately unchanged.
                        match handle_auth_fail(&source, &mut auth_retry, msg).await {
                            Ok(reason) => yield Ok(StreamEvent::Retrying { attempt, max: hotl_provider::retry::MAX_ATTEMPTS, reason, delay_ms: 0, status: None, request_id: None }),
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        }
                    }
                    // 0046 D4's shape: one wasted attempt per process, no
                    // retry slot consumed, the same sample re-sent without the
                    // field; the client-side validation loop still applies.
                    Attempt::Fail(e) if with_format && rejects_output_format(&e) => {
                        with_format = false;
                        format_rejected.store(true, Ordering::Relaxed);
                        body = serde_json::to_vec(&WireBody::with_format(&req, false))
                            .expect("a request body always serializes");
                        let status = match &e {
                            ProviderError::Http { status, .. } => Some(*status),
                            _ => None,
                        };
                        yield Ok(StreamEvent::Retrying {
                            attempt,
                            max: hotl_provider::retry::MAX_ATTEMPTS,
                            reason: "endpoint rejects output_config.format — retrying without; the validation loop still applies".into(),
                            delay_ms: 0,
                            status,
                            request_id: None,
                        });
                    }
                    Attempt::Fail(e) => {
                        yield Err(e);
                        return;
                    }
                }
            };
            yield Ok(StreamEvent::Started {
                request_id: hotl_provider::request_id_of(|h| response.headers().get(h).and_then(|v| v.to_str().ok()).map(String::from)),
            });
            let inner = hotl_provider::drive_sse(
                response.bytes_stream(),
                sse::Assembler::default(),
                stream_idle_timeout,
            );
            futures_util::pin_mut!(inner);
            while let Some(ev) = inner.next().await {
                yield ev;
            }
        })
    }
}

/// Re-exported for the honesty test and the CLI.
pub fn stop_reason_from_wire(s: &str) -> StopReason {
    serde_json::from_value(Value::String(s.to_string())).unwrap_or(StopReason::Other)
}

/// Merge usage fields that may arrive on message_start and message_delta.
///
/// The per-TTL creation breakdown (`cache_creation.ephemeral_5m_input_tokens`
/// / `.ephemeral_1h_input_tokens`) is a nested object the wire may or may not
/// send alongside the flat `cache_creation_input_tokens` total — absent means
/// the buckets stay at their default (0), never a guessed split.
pub(crate) fn merge_usage(into: &mut TokenUsage, v: &Value) {
    if let Some(n) = v.get("input_tokens").and_then(Value::as_u64) {
        into.input_tokens = n;
    }
    if let Some(n) = v.get("output_tokens").and_then(Value::as_u64) {
        into.output_tokens = n;
    }
    if let Some(n) = v.get("cache_read_input_tokens").and_then(Value::as_u64) {
        into.cache_read_input_tokens = n;
    }
    if let Some(n) = v.get("cache_creation_input_tokens").and_then(Value::as_u64) {
        into.cache_creation_input_tokens = n;
    }
    if let Some(n) = v
        .pointer("/cache_creation/ephemeral_5m_input_tokens")
        .and_then(Value::as_u64)
    {
        into.cache_creation_5m_input_tokens = n;
    }
    if let Some(n) = v
        .pointer("/cache_creation/ephemeral_1h_input_tokens")
        .and_then(Value::as_u64)
    {
        into.cache_creation_1h_input_tokens = n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_provider::{CachePolicy, CacheTtl};
    use hotl_types::{SyntheticReason, ToolResultItem};

    use std::sync::{Arc, Mutex as StdMutex};

    /// The retired `Value`-tree builder, verbatim — the oracle
    /// `wire_body_bytes_match_the_value_tree_reference` compares the live
    /// borrowed serializer against. Never delete: it IS the byte contract.
    fn build_body_reference(req: &SamplingRequest) -> Value {
        let mark = req.cache.marks_breakpoints();
        let ttl = match req.cache {
            CachePolicy::Static { prefix_ttl } => prefix_ttl,
            CachePolicy::Off => CacheTtl::FiveMinutes,
        };
        let send_images = hotl_provider::catalog::supports_images(&req.model);
        let plan = mark.then(|| cache_plan::plan(&req.items, send_images));
        let mut messages = build_messages(&req.items, plan.as_ref(), ttl, send_images);
        messages.extend(build_messages(&req.ephemeral_tail, None, ttl, send_images));
        if let Some(tc) = &req.turn_context {
            messages.push(json!({"role": "user", "content": [{"type": "text", "text": tc}]}));
        }
        let mut body = json!({
            "model": req.model,
            "max_tokens": req.max_tokens,
            "stream": true,
            "messages": messages,
        });
        if !req.system.is_empty() {
            let mut sys = json!({"type": "text", "text": req.system.as_ref()});
            if mark {
                sys["cache_control"] = ttl_marker(ttl);
            }
            body["system"] = json!([sys]);
        }
        if !req.tools.is_empty() {
            let mut tools: Vec<Value> = req.tools.iter().map(tool_json).collect();
            if mark && req.system.is_empty() {
                if let Some(last) = tools.last_mut() {
                    last["cache_control"] = ttl_marker(ttl);
                }
            }
            body["tools"] = json!(tools);
        }
        if req.thinking {
            body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        }
        if let Some(e) = req
            .effort
            .and_then(|e| AnthropicLadder.resolve(&req.model, e))
        {
            body["output_config"]["effort"] = json!(e.as_str());
        }
        if let Some(schema) = req
            .output_format
            .as_deref()
            .filter(|_| hotl_provider::catalog::supports_structured_output(&req.model))
        {
            body["output_config"]["format"] = json!({"schema": schema, "type": "json_schema"});
        }
        debug_assert!(
            count_markers(&body) <= cache_plan::MAX_BREAKPOINTS,
            "{} cache_control markers exceeds the API budget of {}",
            count_markers(&body),
            cache_plan::MAX_BREAKPOINTS
        );
        body
    }

    /// The live wire bytes, parsed — what the structural assertions below
    /// inspect, so they keep testing the real path.
    fn body_json(req: &SamplingRequest) -> Value {
        serde_json::from_str(&wire_body(req)).expect("wire body is valid JSON")
    }

    fn corpus_user(text: &str, images: usize) -> Item {
        Item::User {
            text: text.into(),
            synthetic: None,
            images: (0..images)
                .map(|i| hotl_types::UserImage {
                    media_type: "image/png".into(),
                    data: format!("aGVsbG8t{i}").into(),
                })
                .collect(),
        }
    }

    fn corpus_results(n: usize, with_error: bool) -> Item {
        Item::ToolResults {
            results: (0..n)
                .map(|i| ToolResultItem {
                    tool_use_id: format!("tu-{i}"),
                    content: format!("result {i} with \"quotes\" and \nnewlines"),
                    is_error: with_error && i == 0,
                })
                .collect(),
        }
    }

    /// Requests exercising every serializer branch: images ×
    /// cache Off/Static (both TTLs), anchors + latest landing on user text
    /// AND interior tool-result blocks (enough blocks to cross the
    /// 15-block anchor stride several times), `is_error`, foreign-reasoning
    /// block filtering, ephemeral tail, MOIM, thinking, effort, and the
    /// empty-system tools-marker fallback. (`send_images == false` cannot be
    /// reached via a model name — every catalogued row accepts images and
    /// unknown models fail open — so that branch is covered separately by
    /// `refused_images_render_the_omission_note`.)
    fn corpus() -> Vec<(&'static str, SamplingRequest)> {
        let history: Vec<Item> = vec![
            Item::System {
                text: "seed".into(),
            },
            corpus_user("hello with [Image #1]", 2),
            Item::Assistant {
                blocks: vec![
                    json!({"type": "thinking", "thinking": "mm", "signature": "s1"}),
                    json!({"type": "reasoning", "encrypted_content": "foreign"}),
                    json!({"type": "text", "text": "calling tools"}),
                    json!({"type": "tool_use", "id": "tu-0", "name": "read", "input": {"path": "x"}}),
                ],
                model: None,
            },
            corpus_results(20, true),
            Item::Unknown,
            corpus_user("follow-up", 0),
            Item::Assistant {
                blocks: vec![json!({"type": "text", "text": "more"})],
                model: None,
            },
            corpus_results(18, false),
            corpus_user("latest question", 0),
        ];
        let tail = vec![Item::User {
            text: "<todos>\n[~] a\n</todos>".into(),
            synthetic: Some(SyntheticReason::Todos),
            images: Vec::new(),
        }];
        let tools: Vec<ToolDef> = vec![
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
        ];
        let full = SamplingRequest {
            model: "claude-opus-4-8".into(),
            max_tokens: 4096,
            system: "you are a careful assistant".into(),
            items: hotl_provider::arc_items(history.clone()),
            ephemeral_tail: hotl_provider::arc_items(tail),
            tools: tools.clone().into(),
            thinking: true,
            effort: Some(Effort::High),
            cache: CachePolicy::Static {
                prefix_ttl: CacheTtl::FiveMinutes,
            },
            turn_context: Some("<turn-context t=1/>".into()),
            cache_key: None,
            output_format: None,
        };
        let mut one_hour = full.clone();
        one_hour.cache = CachePolicy::Static {
            prefix_ttl: CacheTtl::OneHour,
        };
        let mut off = full.clone();
        off.cache = CachePolicy::Off;
        let mut tools_fallback = full.clone();
        tools_fallback.system = "".into();
        tools_fallback.effort = None;
        tools_fallback.thinking = false;
        tools_fallback.turn_context = None;
        let mut bare = sampling_req();
        bare.items = hotl_provider::arc_items(vec![corpus_user("plain", 0)]);
        vec![
            ("full-static-5m", full),
            ("full-static-1h", one_hour),
            ("cache-off", off),
            ("tools-marker-fallback", tools_fallback),
            ("bare-minimal", bare),
        ]
    }

    /// 0033 Task 6: the borrowed serializer is byte-identical to the retired
    /// `Value`-tree builder over the whole corpus.
    #[test]
    fn wire_body_bytes_match_the_value_tree_reference() {
        for (name, req) in corpus() {
            let new = wire_body(&req);
            let old = serde_json::to_string(&build_body_reference(&req)).unwrap();
            assert_eq!(new, old, "wire bytes diverged for corpus case `{name}`");
        }
        // 0073 D8: the same proof with `output_config.format` beside `effort`
        // — the oracle sorts keys, so this pins `schema` before `type`.
        let mut with_format = corpus()[0].1.clone();
        with_format.model = "claude-opus-5".into();
        with_format.effort = Some(Effort::High);
        with_format.output_format = Some(schema());
        assert_eq!(
            wire_body(&with_format),
            serde_json::to_string(&build_body_reference(&with_format)).unwrap(),
            "wire bytes diverged with output_config.format"
        );
        assert!(wire_body(&with_format).contains("\"json_schema\""));
        // Non-vacuous: the corpus really exercises markers, both marker
        // kinds, and error results.
        let full = body_json(&corpus()[0].1);
        assert!(
            count_markers(&full) >= 3,
            "corpus must place prefix + anchor + latest markers: {full}"
        );
        assert!(full.to_string().contains("\"is_error\":true"));
        assert!(
            !full.to_string().contains("foreign"),
            "foreign reasoning blocks must be dropped"
        );
    }

    /// The one branch no model name can reach today (every catalogued row
    /// accepts images; unknown models fail open): a `send_images == false`
    /// body drops image blocks and renders the omission note in place.
    #[test]
    fn refused_images_render_the_omission_note() {
        let mut req = sampling_req();
        req.items = hotl_provider::arc_items(vec![corpus_user("see [Image #1]", 1)]);
        let body = WireBody {
            send_images: false,
            ..WireBody::new(&req)
        };
        let text = serde_json::to_string(&body).unwrap();
        assert!(!text.contains("\"type\":\"image\""), "{text}");
        assert!(text.contains("omitted"), "the note must be present: {text}");
    }

    use futures_util::future::BoxFuture;
    use hotl_provider::key::{KeyError, KeySource};

    /// Key source yielding key-1, then key-2 after refresh.
    struct FlippingKey(StdMutex<u32>);
    impl KeySource for FlippingKey {
        fn get(&self) -> BoxFuture<'_, Result<Option<String>, KeyError>> {
            let n = *self.0.lock().unwrap();
            Box::pin(async move { Ok(Some(format!("key-{n}"))) })
        }
        fn refresh(&self) -> BoxFuture<'_, Result<(), KeyError>> {
            *self.0.lock().unwrap() += 1;
            Box::pin(async { Ok(()) })
        }
        fn refreshable(&self) -> bool {
            true
        }
    }

    const SSE_OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    const AUTH_401: &str = "HTTP/1.1 401 Unauthorized\r\ncontent-type: text/plain\r\ncontent-length: 11\r\nconnection: close\r\n\r\nbad api key";
    const RETRY_429: &str = "HTTP/1.1 429 Too Many Requests\r\ncontent-type: text/plain\r\nretry-after: 0\r\ncontent-length: 5\r\nconnection: close\r\n\r\nslow!";
    /// No `retry-after`, so the ladder's own 1 s base applies — and is
    /// jittered before it is reported (0061 T15).
    const RETRY_500: &str = "HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom";

    /// Serve `responses` to consecutive connections; record each request's
    /// `x-api-key` header (lowercased) into `seen`.
    async fn tcp_double(responses: Vec<&'static str>, seen: Arc<StdMutex<Vec<String>>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for resp in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let mut req = String::new();
                loop {
                    let n = sock.read(&mut buf).await.unwrap();
                    req.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if req.contains("\r\n\r\n") {
                        break;
                    }
                }
                let auth = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("x-api-key:"))
                    .map(|l| l.split_once(':').unwrap().1.trim().to_string())
                    .unwrap_or_default();
                seen.lock().unwrap().push(auth);
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.ok();
            }
        });
        base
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
            cache: CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        }
    }

    fn schema() -> Arc<Value> {
        Arc::new(json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
            "additionalProperties": false
        }))
    }

    #[test]
    fn an_output_format_rides_in_output_config_beside_effort() {
        let mut req = sampling_req();
        req.model = "claude-opus-5".into();
        req.effort = Some(Effort::High);
        req.output_format = Some(schema());
        let body = body_json(&req);
        assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(body["output_config"]["format"]["type"], "json_schema");
        assert_eq!(body["output_config"]["format"]["schema"], *schema());
        // ASCII key order, `schema` before `type` — what the oracle sorts to.
        let text = wire_body(&req);
        let fmt = text.find("\"format\":{").expect("format object");
        assert!(
            text[fmt..].find("\"schema\"").unwrap()
                < text[fmt..].find("\"type\":\"json_schema\"").unwrap()
        );
        assert!(text.find("\"effort\"").unwrap() < fmt);
    }

    #[test]
    fn an_output_format_without_effort_still_creates_output_config() {
        let mut req = sampling_req();
        req.model = "claude-opus-5".into();
        req.output_format = Some(schema());
        let body = body_json(&req);
        assert!(body["output_config"].get("effort").is_none());
        assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    }

    /// The byte-identity guard: `output_format: None` is today's wire, with
    /// no `output_config` at all.
    #[test]
    fn no_output_format_keeps_the_wire_byte_identical() {
        let req = sampling_req();
        let text = wire_body(&req);
        assert!(!text.contains("output_config"), "{text}");
        assert!(!text.contains("json_schema"));
        assert_eq!(
            text,
            r#"{"max_tokens":16,"messages":[{"content":[{"text":"hi","type":"text"}],"role":"user"}],"model":"m","stream":true}"#
        );
    }

    /// D9 fails closed: a model the catalog does not mark sends no format.
    #[test]
    fn an_unsupported_model_sends_no_format() {
        for model in [
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-sonnet-4-6",
            "m",
        ] {
            let mut req = sampling_req();
            req.model = model.into();
            req.output_format = Some(schema());
            let body = body_json(&req);
            assert!(body.get("output_config").is_none(), "{model}: {body}");
        }
    }

    #[test]
    fn rejects_output_format_matches_a_400_naming_the_field_only() {
        let http = |status: u16, message: &str| ProviderError::Http {
            status,
            message: message.into(),
            retry_after: None,
            request_id: None,
        };
        assert!(rejects_output_format(&http(
            400,
            "output_config.format: unsupported"
        )));
        assert!(rejects_output_format(&http(
            422,
            "json_schema is not supported by this model"
        )));
        assert!(!rejects_output_format(&http(
            400,
            "max_tokens: 1 is below the minimum"
        )));
        assert!(!rejects_output_format(&http(500, "output_config.format")));
        assert!(!rejects_output_format(&ProviderError::Transport(
            "format".into()
        )));
    }

    /// Like `tcp_double`, but keeps each request's body: the probe test reads
    /// what went on the wire, not who sent it.
    async fn tcp_double_bodies(
        responses: Vec<String>,
        bodies: Arc<StdMutex<Vec<String>>>,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for resp in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let mut req: Vec<u8> = Vec::new();
                let body_at = loop {
                    let n = sock.read(&mut buf).await.unwrap();
                    req.extend_from_slice(&buf[..n]);
                    if let Some(i) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&req[..body_at]).to_string();
                let len: usize = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split_once(':').unwrap().1.trim().parse().ok())
                    .unwrap_or(0);
                while req.len() < body_at + len {
                    let n = sock.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                bodies
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req[body_at..]).to_string());
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.ok();
            }
        });
        base
    }

    fn format_400() -> String {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"output_config.format: unsupported on this endpoint"}}"#;
        format!(
            "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// D11: a 400 naming the field re-sends the same sample without it,
    /// announces itself as a zero-delay `Retrying`, consumes no retry slot,
    /// and latches — the next `stream()` sends no format and no probe.
    #[tokio::test]
    async fn a_rejected_format_probes_once_and_latches() {
        let bodies = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double_bodies(
            vec![format_400(), SSE_OK.to_string(), SSE_OK.to_string()],
            bodies.clone(),
        )
        .await;
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(Some("k".into()))))
            .with_base_url(&base);
        let mut req = sampling_req();
        req.model = "claude-opus-5".into();
        req.output_format = Some(schema());

        let events: Vec<_> = p.stream(req.clone()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        let probe = events
            .iter()
            .find_map(|e| match e {
                Ok(StreamEvent::Retrying {
                    attempt,
                    reason,
                    delay_ms,
                    status,
                    ..
                }) => Some((*attempt, reason.clone(), *delay_ms, *status)),
                _ => None,
            })
            .expect("the probe announced itself");
        assert_eq!(probe.0, 1, "no retry slot consumed");
        assert!(
            probe.1.starts_with("endpoint rejects output_config.format"),
            "{}",
            probe.1
        );
        assert_eq!((probe.2, probe.3), (0, Some(400)));
        {
            let b = bodies.lock().unwrap();
            assert_eq!(b.len(), 2);
            assert!(b[0].contains("\"json_schema\""), "{}", b[0]);
            assert!(!b[1].contains("output_config"), "{}", b[1]);
        }
        assert!(p.format_rejected.load(Ordering::Relaxed));

        // Latched: the next request sends no format and no probe.
        let events: Vec<_> = p.stream(req).collect::<Vec<_>>().await;
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, Ok(StreamEvent::Retrying { .. }))),
            "{events:?}"
        );
        let b = bodies.lock().unwrap();
        assert_eq!(b.len(), 3);
        assert!(!b[2].contains("output_config"), "{}", b[2]);
    }

    #[test]
    fn effort_rides_in_output_config() {
        let mut req = sampling_req();
        req.model = "claude-opus-4-8".into();
        req.effort = Some(Effort::High);
        let body = body_json(&req);
        assert_eq!(body["output_config"]["effort"], "high");
    }

    /// The byte-identity guard: an unconfigured session's wire shape is
    /// exactly what it was before the ladder existed.
    #[test]
    fn an_unset_effort_emits_no_output_config() {
        let mut req = sampling_req();
        req.model = "claude-opus-4-8".into();
        let body = body_json(&req);
        assert!(body.get("output_config").is_none());
    }

    /// `claude-haiku-4-5` is the one catalogued row with `caps: NO_EFFORT`
    /// (`hotl-provider/src/catalog.rs`). A catalog edit that flips it shows up
    /// here.
    #[test]
    fn a_model_without_the_cap_omits_the_field() {
        let mut req = sampling_req();
        req.model = "claude-haiku-4-5".into();
        req.effort = Some(Effort::Max);
        let body = body_json(&req);
        assert!(body.get("output_config").is_none());
    }

    /// Fails open on an unknown model, the same posture `supports_images`
    /// takes: hotl never allowlists model names.
    #[test]
    fn an_uncatalogued_model_fails_open() {
        let mut req = sampling_req();
        req.model = "llama3".into();
        req.effort = Some(Effort::Low);
        let body = body_json(&req);
        assert_eq!(body["output_config"]["effort"], "low");
    }

    #[test]
    fn effort_and_thinking_are_independent() {
        let mut req = sampling_req();
        req.model = "claude-opus-4-8".into();
        req.thinking = true;
        req.effort = Some(Effort::Low);
        let body = body_json(&req);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "low");
    }

    /// Guards against a five-rung ladder being written as four.
    #[test]
    fn xhigh_reaches_the_wire_unclamped() {
        let mut req = sampling_req();
        req.model = "claude-opus-4-8".into();
        req.effort = Some(Effort::XHigh);
        let body = body_json(&req);
        assert_eq!(body["output_config"]["effort"], "xhigh");
    }

    /// INVARIANT (T1-4): the HTTP client is never the default one.
    /// `Client::new()` has no connect timeout, so a stalled TLS handshake
    /// hangs the session forever and Ctrl-C cannot reach it.
    #[test]
    fn the_client_is_built_with_timeouts() {
        let src = include_str!("lib.rs");
        // Split so this test's own source is not a match for itself.
        assert!(
            !src.contains(concat!("reqwest::Client", "::new()")),
            "use http_client(); a default reqwest client has no timeout of any kind"
        );
        assert!(src.contains("connect_timeout"));
    }

    #[tokio::test]
    async fn auth_401_refreshes_key_once_and_retries() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![AUTH_401, SSE_OK], seen.clone()).await;
        let p =
            AnthropicProvider::new(Arc::new(FlippingKey(StdMutex::new(1)))).with_base_url(&base);
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        assert_eq!(*seen.lock().unwrap(), vec!["key-1", "key-2"]);
    }

    /// INVARIANT (T2-16): an auth refresh is not a retry. A 401 → refresh →
    /// 429 sequence must still have its full retry budget.
    #[tokio::test]
    async fn the_auth_refresh_does_not_consume_a_retry_slot() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        // 401 (refresh), then 429 (retry #1), then success.
        let base = tcp_double(vec![AUTH_401, RETRY_429, SSE_OK], seen.clone()).await;
        let p =
            AnthropicProvider::new(Arc::new(FlippingKey(StdMutex::new(1)))).with_base_url(&base);
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        assert_eq!(seen.lock().unwrap().len(), 3);
        // The HTTP retry reports attempt 1, not attempt 2 — the auth pass did
        // not consume the counter.
        let attempts: Vec<u32> = events
            .iter()
            .filter_map(|e| match e {
                Ok(StreamEvent::Retrying {
                    attempt, reason, ..
                }) if reason.starts_with("HTTP") => Some(*attempt),
                _ => None,
            })
            .collect();
        assert_eq!(attempts, vec![1]);
        // 0061 T15: the auth pass is a re-send, not a backoff — no sleep, no
        // status to report.
        let refresh = events
            .iter()
            .find_map(|e| match e {
                Ok(StreamEvent::Retrying {
                    reason,
                    delay_ms,
                    status,
                    ..
                }) if reason.starts_with("auth") => Some((*delay_ms, *status)),
                _ => None,
            })
            .expect("the refresh announced itself");
        assert_eq!(refresh, (0, None));
    }

    /// 0061 T15: with no `retry-after`, the ladder's 1 s base is jittered to
    /// somewhere in `[500ms, 1s]` — and what the event reports is the sleep
    /// actually taken, so a countdown on screen never outlives the wait.
    #[tokio::test]
    async fn a_500_reports_the_jittered_delay_it_sleeps() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![RETRY_500, SSE_OK], seen.clone()).await;
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(Some("k".into()))))
            .with_base_url(&base);
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        let (delay_ms, status) = events
            .iter()
            .find_map(|e| match e {
                Ok(StreamEvent::Retrying {
                    delay_ms, status, ..
                }) => Some((*delay_ms, *status)),
                _ => None,
            })
            .expect("the 500 was retried");
        assert_eq!(status, Some(500));
        assert!(
            (500..=1000).contains(&delay_ms),
            "full jitter of a 1s base: {delay_ms}"
        );
    }

    /// End-to-end retry: 429 → backoff → success, over a real socket.
    /// `retry-after: 0` keeps it instant; the policy itself is unit-tested.
    /// 0071 T1: `request-id` rides `Started` on success and the error text on a
    /// failure, on this dialect.
    #[tokio::test]
    async fn the_request_id_header_rides_started_and_http_errors() {
        const WITH_ID_500: &str = "HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\nrequest-id: req_bad\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom";
        let ok_with_id: &'static str = Box::leak(
            SSE_OK
                .replacen("\r\n\r\n", "\r\nrequest-id: req_ok\r\n\r\n", 1)
                .into_boxed_str(),
        );
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![WITH_ID_500, ok_with_id], seen.clone()).await;
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(Some("k".into()))))
            .with_base_url(&base);
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        let retry_id = events.iter().find_map(|e| match e {
            Ok(StreamEvent::Retrying { request_id, .. }) => Some(request_id.clone()),
            _ => None,
        });
        assert_eq!(retry_id, Some(Some("req_bad".into())), "{events:?}");
        let started_id = events.iter().find_map(|e| match e {
            Ok(StreamEvent::Started { request_id }) => Some(request_id.clone()),
            _ => None,
        });
        assert_eq!(started_id, Some(Some("req_ok".into())), "{events:?}");
    }

    #[tokio::test]
    async fn a_429_is_retried_over_a_real_socket() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![RETRY_429, SSE_OK], seen.clone()).await;
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(Some("k".into()))))
            .with_base_url(&base);
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        assert_eq!(seen.lock().unwrap().len(), 2, "the request was not retried");
        let retrying: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Ok(StreamEvent::Retrying {
                    max,
                    delay_ms,
                    status,
                    ..
                }) => Some((*max, *delay_ms, *status)),
                _ => None,
            })
            .collect();
        assert_eq!(retrying.len(), 1, "the user must be told a retry happened");
        // 0061 T15: the status is what a surface shows, and `retry-after: 0`
        // means there is no countdown to run.
        assert_eq!(
            retrying[0],
            (hotl_provider::retry::MAX_ATTEMPTS, 0, Some(429))
        );
        assert!(matches!(
            events.last(),
            Some(Ok(StreamEvent::Completed { .. }))
        ));
    }

    /// §S3.2: the HTTP/2 keep-alive knobs must ride the same builder as the
    /// existing timeouts, not a separate client construction path a future
    /// edit could drift out of sync with.
    #[test]
    fn the_client_enables_http2_keep_alive() {
        let src = include_str!("lib.rs");
        assert!(src.contains("http2_keep_alive_interval"));
        assert!(src.contains("http2_keep_alive_while_idle"));
    }

    /// §S3.2 unit: dropping an armed guard resets "currently arming" state
    /// synchronously — the RAII contract, tested directly against
    /// `spawn_arm` rather than by racing a mock server's socket-close timing
    /// (hyper's own cancel-to-close latency is an implementation detail,
    /// not the contract this guard promises).
    #[tokio::test]
    async fn spawn_arm_drop_resets_the_armed_flag_immediately() {
        let armed = Arc::new(AtomicU64::new(0));
        // Never resolved before the test ends — irrelevant here, since the
        // assertion is about `drop`'s synchronous effect, not the task's.
        let guard = spawn_arm(
            http_client(std::time::Duration::from_secs(1)),
            "http://192.0.2.1/".into(),
            armed.clone(),
        );
        assert_ne!(
            armed.load(Ordering::Acquire),
            0,
            "arm() must mark the provider as arming"
        );
        drop(guard);
        assert_eq!(
            armed.load(Ordering::Acquire),
            0,
            "drop must reset armed state immediately — not wait for the background \
             task or its internal timeout"
        );
    }

    /// §S3.2 unit: a second `arm()` while the first is still armed is a
    /// no-op — dropping it must not disturb the still-live first guard's
    /// state (only dropping *that one* resets `armed`).
    #[tokio::test]
    async fn spawn_arm_second_call_while_armed_is_a_noop() {
        let armed = Arc::new(AtomicU64::new(0));
        let client = http_client(std::time::Duration::from_secs(1));
        let g1 = spawn_arm(client.clone(), "http://192.0.2.1/".into(), armed.clone());
        let before = armed.load(Ordering::Acquire);
        let g2 = spawn_arm(client, "http://192.0.2.1/".into(), armed.clone());
        drop(g2);
        assert_eq!(
            armed.load(Ordering::Acquire),
            before,
            "a no-op re-arm's drop must not reset state owned by the still-live first guard"
        );
        drop(g1);
        assert_eq!(armed.load(Ordering::Acquire), 0);
    }

    /// §S3.2 unit: arming against a target nothing is listening on (a
    /// connection-refused failure — the fastest-failing "unroutable" shape
    /// available offline) must not panic and must not leak its background
    /// task: `armed` comes back down to idle on its own well within the arm
    /// timeout.
    #[tokio::test]
    async fn spawn_arm_against_a_refused_target_does_not_leak_its_task() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener); // nothing listens on `addr` from here on: refused fast
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(
            http_client(std::time::Duration::from_secs(1)),
            format!("http://{addr}/"),
            armed.clone(),
        );
        // Windows refuses a connection to a dropped-listener port slowly, so
        // bound this well above ARM_TIMEOUT rather than at 1s (as the sibling
        // black-holed test already does).
        tokio::time::timeout(ARM_TIMEOUT + std::time::Duration::from_secs(3), async {
            while armed.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a refused warm request must not leak its background task");
        drop(guard); // already finished — a no-op abort, must not panic
    }

    /// §S3.2 unit: a target that never answers at all (no refusal, no
    /// response — the genuinely "unroutable" case, RFC 5737 TEST-NET-1) must
    /// still be bounded by the internal arm timeout rather than hanging
    /// forever.
    #[tokio::test]
    async fn spawn_arm_against_a_black_holed_target_is_bounded_by_the_arm_timeout() {
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(
            http_client(std::time::Duration::from_secs(1)),
            "http://192.0.2.1/".into(),
            armed.clone(),
        );
        tokio::time::timeout(ARM_TIMEOUT + std::time::Duration::from_secs(3), async {
            while armed.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a black-holed target must not hang past the internal arm timeout");
        drop(guard);
    }

    /// §S3.2 unit: a guard whose own warm request already finished (on its
    /// own, before the guard was dropped) must not clobber a *later,
    /// still-in-flight* arm when it is finally dropped late. Without this,
    /// "idempotent" would only hold while callers never hold a guard past
    /// their task's own completion — a real usage pattern this API invites
    /// (nothing stops a caller from holding a guard and re-arming later).
    #[tokio::test]
    async fn a_late_dropped_stale_guard_does_not_clobber_a_newer_arm() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener); // refused fast: g1's task finishes quickly, on its own
        let armed = Arc::new(AtomicU64::new(0));
        let client = http_client(std::time::Duration::from_secs(1));
        let g1 = spawn_arm(client.clone(), format!("http://{addr}/"), armed.clone());
        // Windows refuses a connection to a dropped-listener port slowly, so
        // bound this well above ARM_TIMEOUT rather than at 1s (as the sibling
        // black-holed test already does).
        tokio::time::timeout(ARM_TIMEOUT + std::time::Duration::from_secs(3), async {
            while armed.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("g1's task must finish on its own before we proceed");
        // A genuinely new, still-in-flight arm — legitimate, since g1 is done.
        let g2 = spawn_arm(client, "http://192.0.2.1/".into(), armed.clone());
        assert_ne!(armed.load(Ordering::Acquire), 0, "g2 must be in flight");
        // g1 is stale (its own task is long finished) but still held — drop
        // it now, late.
        drop(g1);
        assert_ne!(
            armed.load(Ordering::Acquire),
            0,
            "dropping the stale g1 must not clobber g2's still-in-flight state"
        );
        drop(g2);
        assert_eq!(armed.load(Ordering::Acquire), 0);
    }

    /// The public wiring: `Provider::arm` (the dyn-dispatchable entry point
    /// every call site outside this crate uses) must reach the same
    /// `Warmable` impl, not a stray default. A fast-refusing target keeps
    /// this smoke test quick.
    #[tokio::test]
    async fn provider_arm_reaches_the_warmable_impl_without_panicking() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(None)))
            .with_base_url(&format!("http://{addr}"));
        let guard = Provider::arm(&p);
        drop(guard); // must not panic
    }

    /// A 400 is terminal — no blind retry, and the message reaches the user.
    #[tokio::test]
    async fn a_400_is_not_retried() {
        const BAD_REQUEST: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: text/plain\r\ncontent-length: 11\r\nconnection: close\r\n\r\nbad request";
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![BAD_REQUEST], seen.clone()).await;
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(Some("k".into()))))
            .with_base_url(&base);
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(matches!(
            events.last(),
            Some(Err(ProviderError::Http { status: 400, .. }))
        ));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn base_url_accepts_bare_origin_and_v1_suffix() {
        // Bridges document the bare origin; hotl's own convention includes /v1.
        assert_eq!(
            messages_url("http://127.0.0.1:3456"),
            "http://127.0.0.1:3456/v1/messages"
        );
        assert_eq!(
            messages_url("http://127.0.0.1:3456/v1"),
            "http://127.0.0.1:3456/v1/messages"
        );
        // Trailing slashes are noise in either spelling.
        assert_eq!(
            messages_url("http://127.0.0.1:3456/"),
            "http://127.0.0.1:3456/v1/messages"
        );
        assert_eq!(
            messages_url("http://127.0.0.1:3456/v1/"),
            "http://127.0.0.1:3456/v1/messages"
        );
        assert_eq!(
            messages_url(DEFAULT_BASE_URL),
            "https://api.anthropic.com/v1/messages"
        );
    }

    /// The security guard. Do not delete: a user switching to a local bridge
    /// will often still have ANTHROPIC_API_KEY exported, and forwarding it
    /// hands a production credential to a proxy they never meant to trust.
    #[tokio::test]
    async fn subscription_mode_never_sends_a_real_key() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_OK], seen.clone()).await;
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(Some(
            "sk-ant-real-secret".into(),
        ))))
        .with_base_url(&base)
        .subscription();
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
        let sent = seen.lock().unwrap()[0].clone();
        assert!(
            !sent.contains("sk-ant") && !sent.contains("real-secret"),
            "subscription mode leaked the environment key: {sent}"
        );
    }

    /// Subscription mode must work with no credential available at all.
    #[tokio::test]
    async fn subscription_mode_succeeds_with_a_keyless_source() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_OK], seen.clone()).await;
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(None)))
            .with_base_url(&base)
            .subscription();
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");
    }

    #[tokio::test]
    async fn keyless_source_is_an_auth_error_with_instruction() {
        let p = AnthropicProvider::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let events: Vec<_> = p.stream(sampling_req()).collect::<Vec<_>>().await;
        match events.last() {
            Some(Err(ProviderError::Auth(m))) => assert!(m.contains("ANTHROPIC_API_KEY"), "{m}"),
            other => panic!("expected Auth error, got {other:?}"),
        }
    }

    /// INVARIANT (T3-15): reasoning that is billed is also *sent*. Without
    /// `display: "summarized"` the model's default is `"omitted"` and every
    /// `ThinkingDelta` carries an empty string — paid for, never visible.
    #[test]
    fn thinking_requests_a_visible_summary() {
        let mut req = sampling_req();
        req.thinking = true;
        let body = body_json(&req);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");

        // And it is absent entirely when thinking is off.
        let mut off = sampling_req();
        off.thinking = false;
        assert!(body_json(&off).get("thinking").is_none());
    }

    #[test]
    fn body_shape_and_cache_placement() {
        let req = SamplingRequest {
            model: DEFAULT_MODEL.into(),
            max_tokens: 1024,
            system: "sys".into(),
            items: hotl_provider::arc_items(vec![
                Item::User {
                    text: "instructions".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                Item::Assistant {
                    blocks: vec![serde_json::json!({"type":"text","text":"ok"})],
                    model: None,
                },
                Item::ToolResults {
                    results: vec![ToolResultItem {
                        tool_use_id: "t1".into(),
                        content: "out".into(),
                        is_error: false,
                    }],
                },
            ]),
            ephemeral_tail: std::sync::Arc::new(Vec::new()),
            tools: vec![ToolDef {
                name: "read".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type":"object"}),
            }]
            .into(),
            thinking: true,
            effort: None,
            cache: CachePolicy::Static {
                prefix_ttl: CacheTtl::FiveMinutes,
            },
            turn_context: Some("<turn-context sample=\"1\"/>".into()),
            cache_key: None,
            output_format: None,
        };
        let body = body_json(&req);
        assert_eq!(body["stream"], true);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        // ONE prefix marker: the system block. Tools render before system, so
        // the system marker already seals them — a second marker on the tool
        // tail would spend budget the rolling anchors need.
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(
            body["tools"][0].get("cache_control").is_none(),
            "a non-empty system prompt owns the prefix marker"
        );
        let msgs = body["messages"].as_array().unwrap();
        // 3 items + the ephemeral MOIM block at the end
        assert_eq!(msgs.len(), 4);
        assert_eq!(
            msgs[3]["content"][0]["text"],
            "<turn-context sample=\"1\"/>"
        );
        assert!(
            msgs[3]["content"][0].get("cache_control").is_none(),
            "MOIM is never cached"
        );
        // last *item* user-role message (the tool results) carries the marker —
        // the MOIM block after it doesn't shift the cache point
        let last = &msgs[2];
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"][0]["type"], "tool_result");
        assert_eq!(last["content"][0]["cache_control"]["type"], "ephemeral");
        // the earlier user message does NOT carry a marker
        assert!(msgs[0]["content"][0].get("cache_control").is_none());
    }

    /// The live cache-billing bug, closed structurally (Phase 1). The
    /// `<todos>` reminder's text changes on every todo edit; a marker on it
    /// would write a cache entry that is never read again and re-bill the
    /// whole prefix at full price every sample. It now arrives in
    /// `ephemeral_tail`, which the marker chooser never sees — so there is
    /// nothing to skip and nothing to remember to skip.
    ///
    /// Asserts both halves: the tail carries no `cache_control`, and the
    /// deepest marker sits on the last **durable** user-role item.
    #[test]
    fn todo_write_turns_never_mark_the_tail() {
        let mut req = sampling_req();
        req.cache = CachePolicy::Static {
            prefix_ttl: CacheTtl::FiveMinutes,
        };
        req.items = hotl_provider::arc_items(vec![
            Item::User {
                text: "durable instructions".into(),
                synthetic: None,
                images: Vec::new(),
            },
            Item::ToolResults {
                results: vec![ToolResultItem {
                    tool_use_id: "t1".into(),
                    content: "out".into(),
                    is_error: false,
                }],
            },
        ]);
        req.ephemeral_tail = hotl_provider::arc_items(vec![Item::User {
            text: "<todos>do the thing</todos>".into(),
            synthetic: Some(SyntheticReason::Todos),
            images: Vec::new(),
        }]);
        req.turn_context = Some("<turn-context/>".into());

        let body = body_json(&req);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4, "2 durable + tail + MOIM");

        // Wire order: durable items, then the tail, then MOIM last.
        let todos_msg = &msgs[2];
        assert_eq!(
            todos_msg["content"][0]["text"],
            "<todos>do the thing</todos>"
        );
        assert!(
            todos_msg["content"][0].get("cache_control").is_none(),
            "the ephemeral tail must never carry a cache marker"
        );
        assert_eq!(msgs[3]["content"][0]["text"], "<turn-context/>");
        assert!(msgs[3]["content"][0].get("cache_control").is_none());

        // The deepest marker: the last durable user-role item (tool results).
        let last_durable = &msgs[1];
        assert_eq!(last_durable["role"], "user");
        assert_eq!(last_durable["content"][0]["type"], "tool_result");
        assert_eq!(
            last_durable["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        // The earlier user message does NOT carry a marker.
        assert!(msgs[0]["content"][0].get("cache_control").is_none());
    }

    /// The two invariants the phase is judged on, as a differential test.
    ///
    /// (a) todos INACTIVE under `Static` is the same wire body an ordinary
    /// request produces when the tail is simply empty — nothing about
    /// markers, order or MOIM depends on the tail feature existing at all.
    /// (This is no longer byte-identical to what `cache_static: true`
    /// produced before the split: today's rolling-anchor scheme folds the
    /// tools marker into the system marker for short histories, so a request
    /// like this one now carries two markers where the pre-split code wrote
    /// three.) (b) todos ACTIVE differs from (a) by exactly one appended
    /// unmarked message, inserted before MOIM: every durable byte and every
    /// marker is untouched.
    #[test]
    fn an_active_tail_changes_nothing_but_appends_one_unmarked_message() {
        let base = SamplingRequest {
            model: DEFAULT_MODEL.into(),
            max_tokens: 1024,
            system: "sys".into(),
            items: hotl_provider::arc_items(vec![
                Item::User {
                    text: "instructions".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                Item::Assistant {
                    blocks: vec![serde_json::json!({"type":"text","text":"ok"})],
                    model: None,
                },
                Item::ToolResults {
                    results: vec![ToolResultItem {
                        tool_use_id: "t1".into(),
                        content: "out".into(),
                        is_error: false,
                    }],
                },
            ]),
            ephemeral_tail: std::sync::Arc::new(Vec::new()),
            tools: vec![ToolDef {
                name: "read".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type":"object"}),
            }]
            .into(),
            thinking: false,
            effort: None,
            cache: CachePolicy::Static {
                prefix_ttl: CacheTtl::FiveMinutes,
            },
            turn_context: Some("<turn-context/>".into()),
            cache_key: None,
            output_format: None,
        };
        let mut active = base.clone();
        active.ephemeral_tail = hotl_provider::arc_items(vec![Item::User {
            text: "<todos>\n[~] a\n</todos>".into(),
            synthetic: Some(SyntheticReason::Todos),
            images: Vec::new(),
        }]);

        let inactive_body = body_json(&base);
        let active_body = body_json(&active);

        // Everything outside `messages` is untouched by the tail.
        for key in ["system", "tools", "model", "max_tokens", "stream"] {
            assert_eq!(inactive_body[key], active_body[key], "{key} moved");
        }
        let quiet = inactive_body["messages"].as_array().unwrap();
        let loud = active_body["messages"].as_array().unwrap();
        assert_eq!(loud.len(), quiet.len() + 1);

        // The durable messages are byte-identical, and MOIM is still last.
        let durable = quiet.len() - 1;
        assert_eq!(quiet[..durable], loud[..durable], "durable bytes moved");
        assert_eq!(quiet[durable], loud[durable + 1], "MOIM must stay last");

        // The one new message is the tail — appended, unmarked.
        assert_eq!(
            loud[durable]["content"][0]["text"],
            "<todos>\n[~] a\n</todos>"
        );
        assert!(loud[durable]["content"][0].get("cache_control").is_none());

        // And `Off` means no markers anywhere (today's `cache_static: false`).
        let mut off = base.clone();
        off.cache = CachePolicy::Off;
        assert!(
            !body_json(&off).to_string().contains("cache_control"),
            "CachePolicy::Off must emit zero markers"
        );
    }

    fn tool_results(n: usize) -> Item {
        Item::ToolResults {
            results: (0..n)
                .map(|i| ToolResultItem {
                    tool_use_id: format!("t{i}"),
                    content: "out".into(),
                    is_error: false,
                })
                .collect(),
        }
    }

    fn assistant(blocks: usize) -> Item {
        Item::Assistant {
            blocks: (0..blocks)
                .map(|i| serde_json::json!({"type": "text", "text": format!("b{i}")}))
                .collect(),
            model: None,
        }
    }

    /// Cross-dialect hygiene: a Responses-dialect `reasoning` item in the
    /// history (a session crossed dialects via /reload) never reaches this
    /// wire — while this dialect's own signed thinking keeps round-tripping
    /// verbatim, which is why the filter is narrower than
    /// `strip_foreign_reasoning`.
    #[test]
    fn foreign_reasoning_items_are_dropped_but_signed_thinking_survives() {
        let thinking =
            serde_json::json!({"type": "thinking", "thinking": "chain", "signature": "sig=="});
        let req = SamplingRequest {
            items: hotl_provider::arc_items(vec![Item::Assistant {
                blocks: vec![
                    serde_json::json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "gAAA=="}),
                    serde_json::json!({"type": "reasoning_text", "text": "plain chain", "field": "reasoning"}),
                    thinking.clone(),
                    serde_json::json!({"type": "text", "text": "ok"}),
                ],
                model: None,
            }]),
            ..sampling_req()
        };
        let body = body_json(&req);
        assert!(
            !body.to_string().contains("encrypted_content"),
            "a foreign reasoning item must not reach the Anthropic wire"
        );
        assert!(!body.to_string().contains("plain chain"), "{body}");
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(
            content[0], thinking,
            "signed thinking round-trips untouched"
        );
        assert_eq!(content[1]["type"], "text");
    }

    fn static_req(system: &str, items: Vec<Item>) -> SamplingRequest {
        SamplingRequest {
            system: system.into(),
            items: hotl_provider::arc_items(items),
            cache: CachePolicy::Static {
                prefix_ttl: CacheTtl::FiveMinutes,
            },
            ..sampling_req()
        }
    }

    /// 1-based wire block indices (across the whole `messages` array) that
    /// carry a marker — the coordinate space the API's lookback counts in.
    fn marked_block_indices(body: &Value) -> Vec<usize> {
        let mut idx = 0usize;
        let mut out = Vec::new();
        for msg in body["messages"].as_array().unwrap() {
            for block in msg["content"].as_array().unwrap() {
                idx += 1;
                if block.get("cache_control").is_some() {
                    out.push(idx);
                }
            }
        }
        out
    }

    /// In wire order, every marker's `ttl` field (`None` when the marker is
    /// plain — no `ttl` key at all, whether because it's the LATEST marker or
    /// because the whole request is `FiveMinutes`).
    fn marker_ttls(body: &Value) -> Vec<Option<String>> {
        let mut out = Vec::new();
        for msg in body["messages"].as_array().unwrap() {
            for block in msg["content"].as_array().unwrap() {
                if let Some(cc) = block.get("cache_control") {
                    out.push(cc.get("ttl").map(|v| v.as_str().unwrap().to_string()));
                }
            }
        }
        out
    }

    /// The prefix marker's fallback. With no system prompt there is no system
    /// block to seal tools with, so the marker goes back on the last tool def
    /// — otherwise the tool schemas (often thousands of tokens) sit outside
    /// every cached segment.
    #[test]
    fn an_empty_system_prompt_moves_the_prefix_marker_to_the_last_tool_def() {
        let mut req = static_req(
            "",
            vec![Item::User {
                text: "hi".into(),
                synthetic: None,
                images: Vec::new(),
            }],
        );
        req.tools = vec![
            ToolDef {
                name: "read".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type":"object"}),
            },
            ToolDef {
                name: "write".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type":"object"}),
            },
        ]
        .into();
        let body = body_json(&req);
        assert!(body.get("system").is_none(), "no system prompt was set");
        assert!(
            body["tools"][0].get("cache_control").is_none(),
            "only the LAST tool def seals the block"
        );
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        // Prefix marker + latest, and nothing else.
        assert_eq!(count_markers(&body), 2);
    }

    /// Task 4: the tools-fallback prefix marker (no system prompt) must honor
    /// `prefix_ttl` exactly like the system-block prefix marker does. This
    /// combination — empty system + `OneHour` — has its own branch in
    /// the body serializer (`mark && req.system.is_empty()`) that the two other new
    /// TTL tests never exercise (both use `static_req("sys", ...)`), so it
    /// gets its own test rather than riding along on an assumption.
    #[test]
    fn empty_system_prompt_fallback_marker_honors_the_one_hour_ttl() {
        let mut req = static_req(
            "",
            vec![Item::User {
                text: "hi".into(),
                synthetic: None,
                images: Vec::new(),
            }],
        );
        req.cache = CachePolicy::Static {
            prefix_ttl: CacheTtl::OneHour,
        };
        req.tools = vec![
            ToolDef {
                name: "read".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type":"object"}),
            },
            ToolDef {
                name: "write".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type":"object"}),
            },
        ]
        .into();
        let body = body_json(&req);
        assert!(body.get("system").is_none(), "no system prompt was set");
        assert!(
            body["tools"][0].get("cache_control").is_none(),
            "only the LAST tool def seals the block"
        );
        assert_eq!(
            body["tools"][1]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "1h"}),
            "the tools-fallback prefix marker must honor prefix_ttl too"
        );
        // The single durable item is also `latest` (only one candidate
        // exists) and must still render plain, same as every other case.
        assert_eq!(
            marker_ttls(&body),
            vec![None],
            "the latest marker never carries a ttl"
        );
        assert_eq!(count_markers(&body), 2, "prefix (tools fallback) + latest");
    }

    /// The one sanctioned byte change for small histories: a `Static` request
    /// with no ephemeral tail and too few blocks to cross a stride serializes
    /// exactly the system marker plus the latest marker — no tools marker, no
    /// anchors.
    #[test]
    fn a_short_static_history_serializes_exactly_two_markers() {
        let mut req = static_req(
            "sys",
            vec![
                Item::User {
                    text: "instructions".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                assistant(1),
                tool_results(2),
            ],
        );
        req.tools = vec![ToolDef {
            name: "read".into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type":"object"}),
        }]
        .into();
        let body = body_json(&req);
        assert_eq!(count_markers(&body), 2, "{body:#}");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["tools"][0].get("cache_control").is_none());
        // The one message marker is the last tool_result block.
        assert_eq!(marked_block_indices(&body), vec![4]);
    }

    /// The bug this phase exists to close. A 40-result batch is far wider than
    /// the API's ~20-block cache lookback: with only the latest block marked,
    /// the new marker cannot see the entry the previous sample wrote and the
    /// whole history re-bills at write price. Anchors keep every consecutive
    /// pair of markers inside the lookback.
    #[test]
    fn a_wide_tool_batch_keeps_every_marker_within_the_lookback() {
        let req = static_req(
            "sys",
            vec![
                Item::User {
                    text: "go".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                assistant(1),
                tool_results(40),
            ],
        );
        let body = body_json(&req);
        // 1 prefix + 2 anchors + 1 latest, the full budget and not one more.
        assert_eq!(
            count_markers(&body),
            cache_plan::MAX_BREAKPOINTS,
            "{body:#}"
        );
        // user@1, assistant@2, tool_result j@3+j → crossings at 15 and 30,
        // latest at 42.
        let marked = marked_block_indices(&body);
        assert_eq!(marked, vec![15, 30, 42]);
        for pair in marked.windows(2) {
            assert!(
                pair[1] - pair[0] <= 20,
                "markers {pair:?} straddle the lookback"
            );
        }
        // Two of the three sit *inside* the batch's message, which is the
        // whole trick — a per-item scheme could not place them.
        let batch = &body["messages"].as_array().unwrap()[2];
        let inside = batch["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b.get("cache_control").is_some())
            .count();
        assert_eq!(inside, 3, "two anchors and the latest, all interior");
    }

    /// Task 4: under `OneHour`, the PREFIX marker (system) and every rolling
    /// ANCHOR carry `"ttl":"1h"`; the LATEST marker never does — and, in the
    /// prompt order the API actually parses (tools/system prefix, then
    /// messages in wire order — commit-protocol's "prefix < anchors <
    /// latest"), every ttl-carrying marker precedes the one plain marker.
    #[test]
    fn ttl_ordering_one_hour_markers_precede_five_minute() {
        let mut req = static_req(
            "sys",
            vec![
                Item::User {
                    text: "go".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                assistant(1),
                tool_results(40),
            ],
        );
        req.cache = CachePolicy::Static {
            prefix_ttl: CacheTtl::OneHour,
        };
        let body = body_json(&req);

        // The prefix marker.
        assert_eq!(body["system"][0]["cache_control"]["ttl"], "1h");

        // The two anchors and the latest, in wire order: ttl, ttl, then the
        // one marker with no ttl key at all.
        let ttls = marker_ttls(&body);
        assert_eq!(
            ttls,
            vec![Some("1h".to_string()), Some("1h".to_string()), None],
            "anchors carry ttl, latest does not: {ttls:?}"
        );
        // Restated as the ordering claim itself: the only plain marker is the
        // last one — every ttl-carrying marker precedes it.
        let (ttl_carrying, plain): (Vec<_>, Vec<_>) = ttls.iter().partition(|t| t.is_some());
        assert_eq!(plain.len(), 1, "exactly one plain marker: the latest");
        assert_eq!(ttl_carrying.len(), 2, "prefix's sibling anchors both ttl'd");
        assert!(
            ttls.iter().position(|t| t.is_none()) == Some(ttls.len() - 1),
            "the plain marker must be the last one in wire order: {ttls:?}"
        );
    }

    /// Golden, both modes: `FiveMinutes` stays byte-identical to the
    /// pre-Task-4 wire shape (no `"ttl"` anywhere); `OneHour` differs from it
    /// *only* by adding `"ttl":"1h"` to the prefix and anchor markers — the
    /// latest marker and everything else is untouched.
    #[test]
    fn golden_five_minutes_has_no_ttl_one_hour_adds_it_structurally() {
        let five = static_req(
            "sys",
            vec![
                Item::User {
                    text: "go".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
                assistant(1),
                tool_results(40),
            ],
        );
        let five_body = body_json(&five);
        assert!(
            !five_body.to_string().contains("\"ttl\""),
            "FiveMinutes must never emit a ttl key: {five_body}"
        );

        let mut one = five.clone();
        one.cache = CachePolicy::Static {
            prefix_ttl: CacheTtl::OneHour,
        };
        let one_body = body_json(&one);

        // Strip every `ttl` field a ttl-marker may carry; what's left must be
        // byte-identical to the FiveMinutes body.
        fn strip_ttl(v: &mut Value) {
            match v {
                Value::Object(map) => {
                    map.remove("ttl");
                    for val in map.values_mut() {
                        strip_ttl(val);
                    }
                }
                Value::Array(items) => items.iter_mut().for_each(strip_ttl),
                _ => {}
            }
        }
        let mut one_stripped = one_body.clone();
        strip_ttl(&mut one_stripped);
        assert_eq!(
            five_body, one_stripped,
            "OneHour must differ from FiveMinutes only by added ttl fields"
        );

        // And the ttl fields it adds land exactly on the prefix + 2 anchors,
        // never on the latest.
        assert_eq!(one_body["system"][0]["cache_control"]["ttl"], "1h");
        let ttls = marker_ttls(&one_body);
        assert_eq!(ttls.iter().filter(|t| t.is_some()).count(), 2, "{ttls:?}");
        assert_eq!(ttls.last().unwrap(), &None, "latest stays plain: {ttls:?}");
    }

    /// The release-build backstop, stated on a plan the planner can no longer
    /// produce: five markers are wanted, four reach the wire. Which one is
    /// refused is deliberately unspecified beyond "the fifth in wire order" —
    /// `Plan::bounded` is what decides *which* markers exist, and it makes
    /// this path unreachable. The point is only that the body is valid.
    ///
    /// Profile-independent on purpose: it must hold under
    /// `cargo test --release -p hotl-provider-anthropic`, where the
    /// `debug_assert` that used to be the only guard is compiled out.
    #[test]
    fn release_body_never_carries_a_fifth_marker() {
        let req = static_req("sys", vec![tool_results(60)]);
        // Three anchors + latest + the system prefix marker = five wanted.
        let over = cache_plan::Plan {
            anchors: vec![
                cache_plan::Mark { item: 0, block: 10 },
                cache_plan::Mark { item: 0, block: 20 },
                cache_plan::Mark { item: 0, block: 30 },
            ],
            latest: Some(cache_plan::Mark { item: 0, block: 59 }),
        };
        let body = WireBody {
            plan: Some(over),
            ..WireBody::new(&req)
        };
        let text = serde_json::to_string(&body).expect("serializes");
        let value: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(
            count_markers(&value),
            cache_plan::MAX_BREAKPOINTS,
            "{value:#}"
        );
    }

    /// The budget assertion is a `debug_assert` in the body serializer; this is the
    /// same claim held over shapes chosen to stress it, so a regression fails
    /// as a test rather than as a 400 from the API.
    #[test]
    fn no_request_shape_exceeds_the_marker_budget() {
        let shapes: Vec<Vec<Item>> = vec![
            vec![],
            vec![tool_results(0)],
            vec![tool_results(15)],
            vec![tool_results(200)],
            vec![assistant(50), tool_results(50)],
            vec![user_with_images("look", 8), tool_results(30)],
            (0..10)
                .flat_map(|i| {
                    vec![
                        user_with_images(&format!("img{i}"), 1 + i % 3),
                        assistant(1),
                        tool_results(1 + (i * 3) % 7),
                    ]
                })
                .collect(),
            (0..30)
                .flat_map(|i| {
                    vec![
                        Item::User {
                            text: format!("u{i}"),
                            synthetic: None,
                            images: Vec::new(),
                        },
                        assistant(1 + i % 4),
                        tool_results(1 + (i * 3) % 11),
                    ]
                })
                .collect(),
        ];
        for (n, items) in shapes.into_iter().enumerate() {
            for system in ["", "sys"] {
                let mut req = static_req(system, items.clone());
                req.tools = vec![ToolDef {
                    name: "read".into(),
                    description: "d".into(),
                    input_schema: serde_json::json!({"type":"object"}),
                }]
                .into();
                req.turn_context = Some("<turn-context/>".into());
                req.ephemeral_tail = hotl_provider::arc_items(vec![Item::User {
                    text: "<todos/>".into(),
                    synthetic: Some(SyntheticReason::Todos),
                    images: Vec::new(),
                }]);
                let body = body_json(&req);
                let markers = count_markers(&body);
                assert!(
                    markers <= cache_plan::MAX_BREAKPOINTS,
                    "shape {n} / system {system:?}: {markers} markers"
                );
                // The tail and MOIM ride after every marker, always.
                let msgs = body["messages"].as_array().unwrap();
                for msg in &msgs[msgs.len() - 2..] {
                    for block in msg["content"].as_array().unwrap() {
                        assert!(block.get("cache_control").is_none(), "{block:#}");
                    }
                }
            }
        }
    }

    /// Plan coordinates index `items`, but `build_messages` *skips* System and
    /// Unknown items. If the two walks ever disagreed the markers would land
    /// on the wrong blocks; this pins that they agree.
    #[test]
    fn skipped_items_do_not_displace_the_wire_markers() {
        let core = vec![
            Item::User {
                text: "go".into(),
                synthetic: None,
                images: Vec::new(),
            },
            assistant(1),
            tool_results(40),
        ];
        let mut padded = vec![Item::System {
            text: "not on the wire".into(),
        }];
        padded.extend(core.iter().cloned());
        padded.insert(2, Item::Unknown);

        let plain = body_json(&static_req("sys", core));
        let interleaved = body_json(&static_req("sys", padded));
        assert_eq!(
            marked_block_indices(&plain),
            marked_block_indices(&interleaved)
        );
        assert_eq!(plain["messages"], interleaved["messages"]);
    }

    /// The planner is a pure function of the item list, which is what lets the
    /// speculative rebuild stay byte-identical to the sequential one. Two
    /// independently constructed requests with equal items must serialize to
    /// the same bytes, markers included.
    #[test]
    fn equal_item_lists_serialize_to_equal_bytes() {
        let items = || {
            (0..12)
                .flat_map(|i| {
                    vec![
                        Item::User {
                            text: format!("u{i}"),
                            synthetic: None,
                            images: Vec::new(),
                        },
                        assistant(2),
                        tool_results(1 + (i * 7) % 13),
                    ]
                })
                .collect::<Vec<_>>()
        };
        let a = body_json(&static_req("sys", items()));
        let b = body_json(&static_req("sys", items()));
        assert_eq!(a.to_string(), b.to_string());
        assert!(count_markers(&a) > 2, "fixture must produce anchors");
    }

    fn user_with_images(text: &str, n: usize) -> Item {
        Item::User {
            text: text.into(),
            synthetic: None,
            images: (0..n)
                .map(|i| hotl_types::UserImage {
                    media_type: "image/png".into(),
                    data: format!("aW1n{i}==").into(),
                })
                .collect(),
        }
    }

    /// The wire shape of an image-bearing user item: image blocks first
    /// (base64 source form), the text block last. Model "m" is uncatalogued,
    /// so the gate fails open — images are sent.
    #[test]
    fn image_blocks_render_before_the_text_block_with_base64_sources() {
        let req = static_req("sys", vec![user_with_images("what is this?", 2)]);
        let body = body_json(&req);
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(
            content[0]["source"],
            serde_json::json!({"type": "base64", "media_type": "image/png", "data": "aW1n0=="})
        );
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[2]["type"], "text");
        assert_eq!(content[2]["text"], "what is this?");
    }

    /// Lockstep: the plan prices an image-bearing item at 1 + n blocks and
    /// marks ONLY the text block — never an image block — so the marker seals
    /// the image bytes before it into the cached prefix.
    #[test]
    fn an_image_bearing_item_marks_only_its_text_block() {
        let body = body_json(&static_req("sys", vec![user_with_images("go", 2)]));
        // Wire blocks: image@1, image@2, text@3 — the latest marker is at 3.
        assert_eq!(marked_block_indices(&body), vec![3]);
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert!(content[0].get("cache_control").is_none());
        assert!(content[1].get("cache_control").is_none());
        assert!(content[2].get("cache_control").is_some());

        // And image widths shift later crossings exactly like rendered blocks
        // (they are rendered blocks): 12 images + text = 13, results at
        // 14..=43, so the 15-crossing lands inside the batch at block 1.
        let items = vec![user_with_images("wide", 12), tool_results(30)];
        let p = cache_plan::plan(&items, true);
        assert_eq!(p.latest, Some(cache_plan::Mark { item: 1, block: 29 }));
        assert!(p
            .anchors
            .iter()
            .all(|m| m.item == 1 || (m.item == 0 && m.block == 12)));
    }

    /// `send_images = false` (a catalogued non-vision model): image blocks
    /// are dropped, the text block gains one deterministic omission note, and
    /// the plan built with the same flag prices the item at exactly 1 block.
    #[test]
    fn a_gated_model_drops_images_and_notes_the_omission_in_the_text_block() {
        let items = vec![user_with_images("see [Image #1]", 2)];
        let plan = cache_plan::plan(&items, false);
        assert_eq!(plan.latest, Some(cache_plan::Mark { item: 0, block: 0 }));
        let msgs = build_messages(&items, Some(&plan), CacheTtl::FiveMinutes, false);
        let content = msgs[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "images dropped, no extra block");
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("see [Image #1]\n\n[note: 2 attached image(s)"));
        assert!(content[0].get("cache_control").is_some(), "still markable");
    }

    /// Speculative-vs-sequential byte identity holds for image-bearing
    /// histories: base64 lives inline in the items, so two independent
    /// rebuilds serialize the same bytes.
    #[test]
    fn equal_image_bearing_item_lists_serialize_to_equal_bytes() {
        let items = || {
            (0..8)
                .flat_map(|i| {
                    vec![
                        user_with_images(&format!("u{i}"), 1 + i % 3),
                        assistant(2),
                        tool_results(1 + (i * 7) % 13),
                    ]
                })
                .collect::<Vec<_>>()
        };
        let a = body_json(&static_req("sys", items()));
        let b = body_json(&static_req("sys", items()));
        assert_eq!(a.to_string(), b.to_string());
        assert!(count_markers(&a) > 2, "fixture must produce anchors");
    }

    mod pinned_wire {
        use super::*;
        use hotl_provider::{CachePolicy, CacheTtl};
        use hotl_types::{SyntheticReason, ToolResultItem, UserImage};
        use std::path::PathBuf;

        const MODEL: &str = "claude-opus-4-8";
        const LIST_KEY: &str = "messages";

        fn render(req: &SamplingRequest) -> String {
            wire_body(req)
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
    }
}
