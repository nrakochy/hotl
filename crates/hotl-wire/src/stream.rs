use hotl_types::{Todo, TokenUsage};
use schemars::JsonSchema;
use serde::Serialize;

/// Stable schema version of the `-p --json` event stream (an MD Tier-1
/// contract; bump only on a breaking change to a frame's shape).
///
/// **v2** — `turn_done.outcome` changed from a Rust `Debug` string
/// (`"Done { text: \"…\" }"`) to the tagged object `{"kind": …, …}`, and
/// `thinking_delta` gained `text`. Pinned by `tests/json_stream_schema.rs`.
///
/// Image-bearing user prompts (`Item::User { images }`) were assessed and
/// need no bump: prompts are inputs, never stream frames — no `EngineEvent`
/// carries an `Item`, so nothing in this vocabulary changed.
pub const JSON_STREAM_SCHEMA_VERSION: u32 = 2;

/// One `-p --json` frame (and, via `update_frame`, every ACP update body that
/// mirrors one). Field order is the wire order: under `serde_json`'s
/// `preserve_order` (on in the default build) a struct serializes in
/// declaration order, so each variant lists its keys as the old literals did
/// (0076 D2). Omitted-not-null fields are `Option` + `skip_serializing_if`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    /// Streamed answer text.
    TextDelta { text: String },
    /// Streamed reasoning text.
    ThinkingDelta { text: String },
    /// A tool call started; `id` is the provider's `tool_use` id.
    ToolStart {
        id: String,
        name: String,
        summary: String,
    },
    /// A tool call finished; `lines`/`bytes` count the result the model got.
    ToolDone {
        id: String,
        name: String,
        ok: bool,
        lines: u64,
        bytes: u64,
    },
    /// The goal evaluator is judging the turn just finished.
    GoalEvaluating { turn: u32 },
    /// A call waits for a concurrency permit behind `ahead` others.
    ToolQueued {
        id: String,
        name: String,
        summary: String,
        ahead: usize,
    },
    /// A fold of `items` history items is starting.
    Compacting { items: usize },
    /// Liveness of a running tool: the tail of its output so far.
    ToolProgress {
        id: String,
        name: String,
        tail: String,
        lines: u64,
        bytes: u64,
    },
    /// The model is writing tool-call input: `calls` calls, `bytes` so far.
    ToolInputProgress { calls: u32, bytes: u64 },
    /// A call was denied before it ran.
    ToolDenied { id: String, name: String },
    /// A call ran without an ask because an allow rule matched.
    ToolAutoAllowed {
        id: String,
        name: String,
        rule: String,
    },
    /// A protected-class call ran or was refused under bypass, with a notice.
    ToolFlagged {
        id: String,
        name: String,
        summary: String,
        why: String,
        denied: bool,
    },
    /// A sub-agent's tool activity; `ok` only on the done phase.
    ChildTool {
        parent_id: String,
        id: String,
        name: String,
        summary: String,
        phase: ChildPhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
    },
    /// A sub-agent's own words.
    ChildText { parent_id: String, text: String },
    /// One turn's delegation summary.
    Delegation {
        subagent_runs: u32,
        duplicate_work_paths: u32,
        false_completions: u32,
        usage: TokenUsage,
        tool_calls: u64,
    },
    /// A cache keep-alive ping was billed.
    CacheWarm {
        usage: TokenUsage,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    /// A request is being retried after `delay_ms`.
    Retrying {
        attempt: u32,
        max: u32,
        reason: String,
        delay_ms: u64,
        scope: RetryScopeTag,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        #[schemars(default)]
        discarded_partial: bool,
    },
    /// The turn moved to a fallback model.
    FallbackModel { model: String },
    /// A prompt was queued behind the running turn.
    PromptQueued,
    #[serde(rename = "unpriced_model")]
    #[schemars(
        description = "The session started using `model`, which has no price, so what it spends is not counted towards `max_cost_usd`. Sent once per model."
    )]
    UnpricedModel { model: String },
    /// Session spend crossed `pct` of `max_cost_usd`.
    BudgetNotice {
        pct: u8,
        used_usd: f64,
        cap_usd: f64,
    },
    /// A fold finished.
    Compacted {
        degraded: bool,
        usage: TokenUsage,
        estimate: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// A requested fold had nothing to fold.
    FoldSkipped { reason: String },
    /// The session's model changed; `context_tokens` is the cold-cache rebuild.
    ModelChanged {
        model: String,
        previous: String,
        context_tokens: u64,
        context_window: u64,
    },
    #[schemars(
        description = "A `/model` switch waiting for the turn to end was not made; the session keeps its model."
    )]
    ModelSwitchSkipped { reason: String },
    #[schemars(
        description = "Something the user should know that is not tied to a tool call or a turn's end."
    )]
    Notice { message: String },
    /// The context ladder cleared `count` old tool results.
    Cleared { count: usize },
    /// The todo list changed.
    TodosChanged { items: Vec<Todo> },
    /// The model presented a plan.
    PlanPresented {
        summary: String,
        nodes: Vec<Todo>,
        path: Option<String>,
    },
    /// The goal was set (or cleared: `null`).
    GoalChanged { goal: Option<String> },
    /// A memory note was written.
    MemoryChanged {
        note: String,
        date: String,
        bytes: usize,
        path: String,
    },
    /// A background job started.
    JobStarted {
        id: Option<String>,
        job: String,
        pid: u32,
        command: String,
        detached: bool,
    },
    /// A background job ended.
    JobDone {
        id: Option<String>,
        job: String,
        rc: String,
        secs: u64,
        stopped_by: Option<String>,
    },
    /// The session got a generated title (omitted when none was usable).
    SessionTitled {
        usage: TokenUsage,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// A `/btw` side question was answered.
    AsideResult {
        question: String,
        text: String,
        usage: TokenUsage,
    },
    /// A `/btw` side question failed.
    AsideFailed { question: String, reason: String },
    /// The goal evaluator's verdict; `usage` is the goal loop's spend.
    GoalVerdict {
        verdict: GoalVerdictTag,
        reason: String,
        turns: u32,
        usage: TokenUsage,
        #[serde(skip_serializing_if = "Option::is_none")]
        evidence: Option<Vec<String>>,
    },
    /// The loop ledger's per-turn profile.
    LedgerReport {
        sample_count: usize,
        overhead_p50_ns: u64,
        overhead_p99_ns: u64,
        max_rss_bytes: u64,
        phase_deltas: Vec<hotl_types::ledger::PhaseDeltaSummary>,
    },
    /// The turn ended (`-p --json` only; ACP carries it as the prompt result).
    TurnDone {
        outcome: OutcomeFrame,
        usage: UsageFrame,
        #[serde(skip_serializing_if = "Option::is_none")]
        mispredictions: Option<u32>,
    },
    /// Headless has no human: an ask was denied.
    AskDenied { summary: String },
    /// Headless has no human: a question went unanswered.
    QuestionNoHuman {
        header: String,
        prompt: String,
        options: Vec<hotl_types::QuestionOption>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChildPhase {
    Start,
    Done,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetryScopeTag {
    Sample,
    Summarize,
    GoalEval,
    Title,
    Aside,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoalVerdictTag {
    NotYet,
    Met,
    Impossible,
    EvalFailed,
    Stalled,
    #[serde(rename = "error")]
    Errored,
}

/// A turn outcome, tagged by `kind`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutcomeFrame {
    Done {
        text: String,
    },
    Cancelled,
    TurnLimit,
    Refused,
    DoomLoop {
        pattern: String,
    },
    ToolFailureBudget {
        tool: String,
    },
    /// `message` names the knob, for clients that show an outcome's text.
    DenialSpiral {
        consecutive: u32,
        total: u32,
        message: String,
    },
    Budget {
        budget: String,
        used: f64,
        cap: f64,
        message: String,
    },
    Error {
        message: String,
    },
}

/// `TokenUsage` plus the derived `hit_ratio` and `cost_usd`, each omitted
/// when there is nothing to report.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UsageFrame {
    #[serde(flatten)]
    pub usage: TokenUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hit_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// One `-p --json` line: a frame plus the stream's schema version. The
/// version is last, as the old renderer appended it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct JsonStreamLine {
    #[serde(flatten)]
    pub frame: Frame,
    /// Always the current `JSON_STREAM_SCHEMA_VERSION`.
    pub schema_version: u32,
}

/// Where the stream schema is published (0076 D3); bump the file with the major.
pub const JSON_STREAM_SCHEMA_ID: &str =
    "https://nrakochy.github.io/hotl/schema/json-stream-v2.schema.json";
