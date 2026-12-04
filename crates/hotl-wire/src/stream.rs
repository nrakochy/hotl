use hotl_types::{Todo, TokenUsage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    /// Streamed answer text.
    TextDelta {
        #[serde(default)]
        #[schemars(!default)]
        text: String,
    },
    /// Streamed reasoning text.
    ThinkingDelta {
        #[serde(default)]
        #[schemars(!default)]
        text: String,
    },
    /// A tool call started; `id` is the provider's `tool_use` id.
    ToolStart {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        summary: String,
    },
    /// A tool call finished; `lines`/`bytes` count the result the model got.
    ToolDone {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        ok: bool,
        #[serde(default)]
        #[schemars(!default, with = "u64")]
        lines: Option<u64>,
        #[serde(default)]
        #[schemars(!default, with = "u64")]
        bytes: Option<u64>,
    },
    /// The goal evaluator is judging the turn just finished.
    GoalEvaluating {
        #[serde(default)]
        #[schemars(!default)]
        turn: u32,
    },
    /// A call waits for a concurrency permit behind `ahead` others.
    ToolQueued {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        summary: String,
        #[serde(default)]
        #[schemars(!default)]
        ahead: usize,
    },
    /// A fold of `items` history items is starting.
    Compacting {
        #[serde(default)]
        #[schemars(!default)]
        items: usize,
    },
    /// Liveness of a running tool: the tail of its output so far.
    ToolProgress {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        tail: String,
        #[serde(default)]
        #[schemars(!default)]
        lines: u64,
        #[serde(default)]
        #[schemars(!default)]
        bytes: u64,
    },
    /// The model is writing tool-call input: `calls` calls, `bytes` so far.
    ToolInputProgress {
        #[serde(default)]
        #[schemars(!default)]
        calls: u32,
        #[serde(default)]
        #[schemars(!default)]
        bytes: u64,
    },
    /// A call was denied before it ran.
    ToolDenied {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
    },
    /// A call ran without an ask because an allow rule matched.
    ToolAutoAllowed {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        rule: String,
    },
    /// A protected-class call ran or was refused under bypass, with a notice.
    ToolFlagged {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        summary: String,
        #[serde(default)]
        #[schemars(!default)]
        why: String,
        #[serde(default)]
        #[schemars(!default)]
        denied: bool,
    },
    /// A sub-agent's tool activity; `ok` only on the done phase.
    ChildTool {
        #[serde(default)]
        #[schemars(!default)]
        parent_id: String,
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        summary: String,
        #[serde(default)]
        #[schemars(!default)]
        phase: ChildPhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
    },
    /// A sub-agent's own words.
    ChildText {
        #[serde(default)]
        #[schemars(!default)]
        parent_id: String,
        #[serde(default)]
        #[schemars(!default)]
        text: String,
    },
    /// One turn's delegation summary.
    Delegation {
        #[serde(default)]
        #[schemars(!default)]
        subagent_runs: u32,
        #[serde(default)]
        #[schemars(!default)]
        duplicate_work_paths: u32,
        #[serde(default)]
        #[schemars(!default)]
        false_completions: u32,
        #[serde(default)]
        #[schemars(!default)]
        usage: TokenUsage,
        #[serde(default)]
        #[schemars(!default)]
        tool_calls: u64,
    },
    /// A cache keep-alive ping was billed.
    CacheWarm {
        #[serde(default)]
        #[schemars(!default, with = "TokenUsage")]
        usage: Option<TokenUsage>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    /// A request is being retried after `delay_ms`.
    Retrying {
        #[serde(default)]
        #[schemars(!default)]
        attempt: u32,
        #[serde(default)]
        #[schemars(!default, with = "u32")]
        max: Option<u32>,
        #[serde(default)]
        #[schemars(!default)]
        reason: String,
        #[serde(default)]
        #[schemars(!default, with = "u64")]
        delay_ms: Option<u64>,
        #[serde(default)]
        #[schemars(!default, with = "RetryScopeTag")]
        scope: Option<RetryScopeTag>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        #[schemars(default)]
        #[serde(default)]
        discarded_partial: bool,
    },
    /// The turn moved to a fallback model.
    FallbackModel {
        #[serde(default)]
        #[schemars(!default)]
        model: String,
    },
    /// A prompt was queued behind the running turn.
    PromptQueued,
    #[serde(rename = "unpriced_model")]
    #[schemars(
        description = "The session started using `model`, which has no price, so what it spends is not counted towards `max_cost_usd`. Sent once per model."
    )]
    UnpricedModel {
        #[serde(default)]
        #[schemars(!default)]
        model: String,
    },
    /// Session spend crossed `pct` of `max_cost_usd`.
    BudgetNotice {
        #[serde(default)]
        #[schemars(!default)]
        pct: u8,
        #[serde(default)]
        #[schemars(!default)]
        used_usd: f64,
        #[serde(default)]
        #[schemars(!default)]
        cap_usd: f64,
    },
    /// A fold finished.
    Compacted {
        #[serde(default)]
        #[schemars(!default)]
        degraded: bool,
        #[serde(default)]
        #[schemars(!default, with = "TokenUsage")]
        usage: Option<TokenUsage>,
        #[serde(default)]
        #[schemars(!default, with = "u64")]
        estimate: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// A requested fold had nothing to fold.
    FoldSkipped {
        #[serde(default)]
        #[schemars(!default)]
        reason: String,
    },
    /// The session's model changed; `context_tokens` is the cold-cache rebuild.
    ModelChanged {
        #[serde(default)]
        #[schemars(!default)]
        model: String,
        #[serde(default)]
        #[schemars(!default)]
        previous: String,
        #[serde(default)]
        #[schemars(!default)]
        context_tokens: u64,
        #[serde(default)]
        #[schemars(!default)]
        context_window: u64,
    },
    #[schemars(
        description = "A `/model` switch waiting for the turn to end was not made; the session keeps its model."
    )]
    ModelSwitchSkipped {
        #[serde(default)]
        #[schemars(!default)]
        reason: String,
    },
    #[schemars(
        description = "Something the user should know that is not tied to a tool call or a turn's end."
    )]
    Notice {
        #[serde(default)]
        #[schemars(!default)]
        message: String,
    },
    /// The context ladder cleared `count` old tool results.
    Cleared {
        #[serde(default)]
        #[schemars(!default)]
        count: usize,
    },
    /// The todo list changed.
    TodosChanged {
        #[serde(default)]
        #[schemars(!default)]
        items: Vec<Todo>,
    },
    /// The model presented a plan.
    PlanPresented {
        #[serde(default)]
        #[schemars(!default)]
        summary: String,
        #[serde(default)]
        #[schemars(!default)]
        nodes: Vec<Todo>,
        path: Option<String>,
    },
    /// The goal was set (or cleared: `null`).
    GoalChanged { goal: Option<String> },
    /// A memory note was written.
    MemoryChanged {
        #[serde(default)]
        #[schemars(!default)]
        note: String,
        #[serde(default)]
        #[schemars(!default)]
        date: String,
        #[serde(default)]
        #[schemars(!default)]
        bytes: usize,
        #[serde(default)]
        #[schemars(!default)]
        path: String,
    },
    /// A background job started.
    JobStarted {
        id: Option<String>,
        #[serde(default)]
        #[schemars(!default)]
        job: String,
        #[serde(default)]
        #[schemars(!default)]
        pid: u32,
        #[serde(default)]
        #[schemars(!default)]
        command: String,
        #[serde(default)]
        #[schemars(!default)]
        detached: bool,
    },
    /// A background job ended.
    JobDone {
        id: Option<String>,
        #[serde(default)]
        #[schemars(!default)]
        job: String,
        #[serde(default)]
        #[schemars(!default)]
        rc: String,
        #[serde(default)]
        #[schemars(!default)]
        secs: u64,
        stopped_by: Option<String>,
    },
    /// The session got a generated title (omitted when none was usable).
    SessionTitled {
        #[serde(default)]
        #[schemars(!default, with = "TokenUsage")]
        usage: Option<TokenUsage>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// A `/btw` side question was answered.
    AsideResult {
        #[serde(default)]
        #[schemars(!default)]
        question: String,
        #[serde(default)]
        #[schemars(!default)]
        text: String,
        #[serde(default)]
        #[schemars(!default, with = "TokenUsage")]
        usage: Option<TokenUsage>,
    },
    /// A `/btw` side question failed.
    AsideFailed {
        #[serde(default)]
        #[schemars(!default)]
        question: String,
        #[serde(default)]
        #[schemars(!default)]
        reason: String,
    },
    /// The goal evaluator's verdict; `usage` is the goal loop's spend.
    GoalVerdict {
        verdict: GoalVerdictTag,
        #[serde(default)]
        #[schemars(!default)]
        reason: String,
        #[serde(default)]
        #[schemars(!default)]
        turns: u32,
        #[serde(default)]
        #[schemars(!default, with = "TokenUsage")]
        usage: Option<TokenUsage>,
        #[serde(skip_serializing_if = "Option::is_none")]
        evidence: Option<Vec<String>>,
    },
    /// The loop ledger's per-turn profile.
    LedgerReport {
        #[serde(default)]
        #[schemars(!default)]
        sample_count: usize,
        #[serde(default)]
        #[schemars(!default)]
        overhead_p50_ns: u64,
        #[serde(default)]
        #[schemars(!default)]
        overhead_p99_ns: u64,
        #[serde(default)]
        #[schemars(!default)]
        max_rss_bytes: u64,
        #[serde(default)]
        #[schemars(!default)]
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
    AskDenied {
        #[serde(default)]
        #[schemars(!default)]
        summary: String,
    },
    /// Headless has no human: a question went unanswered.
    QuestionNoHuman {
        #[serde(default)]
        #[schemars(!default)]
        header: String,
        #[serde(default)]
        #[schemars(!default)]
        prompt: String,
        #[serde(default)]
        #[schemars(!default)]
        options: Vec<hotl_types::QuestionOption>,
    },
}

impl Frame {
    pub fn kind(&self) -> &'static str {
        match self {
            Frame::TextDelta { .. } => "text_delta",
            Frame::ThinkingDelta { .. } => "thinking_delta",
            Frame::ToolStart { .. } => "tool_start",
            Frame::ToolDone { .. } => "tool_done",
            Frame::GoalEvaluating { .. } => "goal_evaluating",
            Frame::ToolQueued { .. } => "tool_queued",
            Frame::Compacting { .. } => "compacting",
            Frame::ToolProgress { .. } => "tool_progress",
            Frame::ToolInputProgress { .. } => "tool_input_progress",
            Frame::ToolDenied { .. } => "tool_denied",
            Frame::ToolAutoAllowed { .. } => "tool_auto_allowed",
            Frame::ToolFlagged { .. } => "tool_flagged",
            Frame::ChildTool { .. } => "child_tool",
            Frame::ChildText { .. } => "child_text",
            Frame::Delegation { .. } => "delegation",
            Frame::CacheWarm { .. } => "cache_warm",
            Frame::Retrying { .. } => "retrying",
            Frame::FallbackModel { .. } => "fallback_model",
            Frame::PromptQueued => "prompt_queued",
            Frame::UnpricedModel { .. } => "unpriced_model",
            Frame::BudgetNotice { .. } => "budget_notice",
            Frame::Compacted { .. } => "compacted",
            Frame::FoldSkipped { .. } => "fold_skipped",
            Frame::ModelChanged { .. } => "model_changed",
            Frame::ModelSwitchSkipped { .. } => "model_switch_skipped",
            Frame::Notice { .. } => "notice",
            Frame::Cleared { .. } => "cleared",
            Frame::TodosChanged { .. } => "todos_changed",
            Frame::PlanPresented { .. } => "plan_presented",
            Frame::GoalChanged { .. } => "goal_changed",
            Frame::MemoryChanged { .. } => "memory_changed",
            Frame::JobStarted { .. } => "job_started",
            Frame::JobDone { .. } => "job_done",
            Frame::SessionTitled { .. } => "session_titled",
            Frame::AsideResult { .. } => "aside_result",
            Frame::AsideFailed { .. } => "aside_failed",
            Frame::GoalVerdict { .. } => "goal_verdict",
            Frame::LedgerReport { .. } => "ledger_report",
            Frame::TurnDone { .. } => "turn_done",
            Frame::AskDenied { .. } => "ask_denied",
            Frame::QuestionNoHuman { .. } => "question_no_human",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChildPhase {
    #[default]
    Start,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetryScopeTag {
    Sample,
    Summarize,
    GoalEval,
    Title,
    Aside,
}

impl RetryScopeTag {
    pub fn as_str(self) -> &'static str {
        match self {
            RetryScopeTag::Sample => "sample",
            RetryScopeTag::Summarize => "summarize",
            RetryScopeTag::GoalEval => "goal_eval",
            RetryScopeTag::Title => "title",
            RetryScopeTag::Aside => "aside",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

impl GoalVerdictTag {
    pub fn as_str(self) -> &'static str {
        match self {
            GoalVerdictTag::NotYet => "not_yet",
            GoalVerdictTag::Met => "met",
            GoalVerdictTag::Impossible => "impossible",
            GoalVerdictTag::EvalFailed => "eval_failed",
            GoalVerdictTag::Stalled => "stalled",
            GoalVerdictTag::Errored => "error",
        }
    }
}

/// A turn outcome, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutcomeFrame {
    Done {
        #[serde(default)]
        #[schemars(!default)]
        text: String,
    },
    Cancelled,
    TurnLimit,
    Refused,
    DoomLoop {
        #[serde(default)]
        #[schemars(!default)]
        pattern: String,
    },
    ToolFailureBudget {
        #[serde(default)]
        #[schemars(!default)]
        tool: String,
    },
    /// `message` names the knob, for clients that show an outcome's text.
    DenialSpiral {
        #[serde(default)]
        #[schemars(!default)]
        consecutive: u32,
        #[serde(default)]
        #[schemars(!default)]
        total: u32,
        #[serde(default)]
        #[schemars(!default)]
        message: String,
    },
    Budget {
        #[serde(default)]
        #[schemars(!default)]
        budget: String,
        #[serde(default)]
        #[schemars(!default)]
        used: f64,
        #[serde(default)]
        #[schemars(!default)]
        cap: f64,
        #[serde(default)]
        #[schemars(!default)]
        message: String,
    },
    Error {
        #[serde(default)]
        #[schemars(!default)]
        message: String,
    },
}

/// `TokenUsage` plus the derived `hit_ratio` and `cost_usd`, each omitted
/// when there is nothing to report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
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
