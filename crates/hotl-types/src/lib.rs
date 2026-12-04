//! L1 — canonical conversation types.
//!
//! Pure data + serde. Forward-compat serde is policy:
//! `#[serde(other)] Unknown` on persisted enums, `format_version` in the
//! session header, optional fields default + skip-when-none.
//!
//! Assistant content is kept as **verbatim provider blocks** (`serde_json::Value`)
//! rather than re-typed structs: signed thinking blocks must echo back to the
//! provider byte-faithfully or replay breaks (review A11), and unknown future
//! block types survive a round-trip losslessly. Typed *views* are provided for
//! the engine (`assistant_text`, `assistant_tool_uses`).

#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

pub mod debug_log;
pub mod effort;
pub mod ledger;
pub mod permission;
pub mod sanitize;
pub mod shell;
pub mod text;
pub mod tokens;

#[cfg(unix)]
pub use shell::signal_name;
pub use shell::{ShellEnd, USER_SHELL_TIMEOUT};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Bumped only on breaking changes to the persisted entry format.
pub const FORMAT_VERSION: u32 = 1;

pub const LOG_WORDS: &[&str] = &[
    "header",
    "item",
    "usage",
    "cancelled",
    "compaction",
    "branch_move",
    "supersede",
    "pending_ask",
    "ask_resolved",
    "rename",
    "title",
    "mode_set",
    "plan_set",
    "effort_set",
    "model_set",
    "pending_question",
    "question_resolved",
    "todos",
    "goal_set",
    "cleared",
    "memory_appended",
    "worktree_set",
    "color_set",
    "cwd_set",
    "system",
    "user",
    "assistant",
    "developer",
    "tool",
    "tool_results",
    "project_instructions",
    "system_reminder",
    "steer",
    "compaction_summary",
    "subagent_result",
    "doom_loop_nudge",
    "retry_feedback",
    "moim",
    "memory",
    "subdir_instructions",
    "environment",
    "goal_guidance",
    "misprediction",
    "skill_hint",
    "background_job",
    "shell_command",
    "pending",
    "in_progress",
    "completed",
    "failed",
    "needs_more_steps",
    "achieved",
    "impossible",
    "error",
    "unknown",
    "text",
    "tool_use",
    "tool_result",
    "server_tool_use",
    "thinking",
    "redacted_thinking",
    "reasoning",
    "reasoning_text",
    "summary_text",
    "message",
    "function_call",
    "function_call_output",
    "web_search_call",
    "input_text",
    "output_text",
    "input_image",
    "image",
    "image_url",
    "base64",
    "ephemeral",
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
];

/// Structural provenance on every injected user item (grok 04):
/// no consumer ever parses message text to learn where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntheticReason {
    ProjectInstructions,
    SystemReminder,
    Steer,
    CompactionSummary,
    SubagentResult,
    DoomLoopNudge,
    RetryFeedback,
    Moim,
    Memory,
    SubdirInstructions,
    Todos,
    /// Session-start environment facts (`<env …/>`, 0030 Task 6).
    Environment,
    /// Goal-loop continuation: the evaluator's "not yet met" reason,
    /// injected as the next turn's opening user item (0034).
    GoalGuidance,
    /// A tool result missed the `expect` the model stated for it (0050 T5):
    /// the rest of that batch was not run, and this reminder says which call
    /// surprised it.
    Misprediction,
    /// A tool touched a path one skill's `paths:` globs cover (0068 D3):
    /// harness text naming the skill, once per skill per session.
    SkillHint,
    /// A background job ended (0064 D3): exit status, wall time, the command
    /// and the log's tail, delivered through the steer inbox.
    BackgroundJob,
    ShellCommand,
    #[serde(other)]
    Unknown,
}

/// One conversation item. Internally tagged so `#[serde(other)]` can absorb
/// item kinds this binary doesn't know yet (payload dropped, no crash).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    System {
        text: String,
    },
    User {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        synthetic: Option<SyntheticReason>,
        /// Attached images. Empty for every synthetic item and for old logs
        /// (`skip_serializing_if` keeps imageless entries byte-identical to
        /// the pre-image shape; old binaries ignore the unknown key and keep
        /// the text, inline `[Image #N]` markers included).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<UserImage>,
    },
    /// Verbatim provider content blocks (text / tool_use / thinking / ...).
    Assistant {
        blocks: Vec<Value>,
        /// The model that produced these blocks — the session model, or a
        /// fallback the turn walked to (0067). `None` on logs written before
        /// the field existed; a session that never switches writes no key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// All results for one assistant turn's tool calls, in source order
    /// (the API requires them in a single user message).
    ToolResults {
        results: Vec<ToolResultItem>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResultItem {
    pub tool_use_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

/// One user-attached image, stored inline (base64) in the log entry.
///
/// Inline — not a blob-sidecar path — is load-bearing: the speculation
/// protocol proves wire bodies byte-identical across two build paths, and a
/// serializer that read files at build time could not make that promise;
/// retention also prunes `.blobs`, which would leave replayed sessions with
/// dangling image references.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserImage {
    /// IANA media type: image/png | image/jpeg | image/gif | image/webp.
    pub media_type: String,
    /// Base64 (standard alphabet, padded), no data-URL prefix. `Arc` because
    /// the projection is copy-on-write: a `String` here made every appended
    /// entry memcpy every live image.
    pub data: Arc<str>,
}

/// What fills the context window, by source (`/context`, plan 0028).
///
/// Declaration order IS display order — `Ord` is derived, and both the engine
/// and the TUI sort by it, so reordering these variants reorders the report.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ContextKind {
    SystemPrompt,
    ToolSchemas,
    SkillsRoster,
    AgentsRoster,
    ProjectInstructions,
    Memory,
    Todos,
    FoldedHistory,
    Messages,
    ToolResults,
    HarnessInjections,
    Images,
    /// A row this binary does not know. Absorbs a future engine's new kind
    /// without dropping its tokens on the floor — dropping them would
    /// undercount, the one direction this codebase treats as unacceptable.
    #[serde(other)]
    Unknown,
}

/// One row of a `/context` breakdown. `kind` is a stable wire tag, never a
/// display string — the client owns the label.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ContextRow {
    pub kind: ContextKind,
    pub tokens: u64,
}

/// The whole `/context` payload. `window` rides along so the client never has
/// to reconcile its handshake value against the engine's live config.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ContextBreakdown {
    pub window: u64,
    pub rows: Vec<ContextRow>,
}

/// Per-prompt ceiling on total DECODED image bytes.
pub const MAX_PROMPT_DECODED_BYTES: usize = 16 * 1024 * 1024;

/// Ceiling on base64 image bytes alive in one request. Images are the only
/// payload the token estimator deliberately under-charges (a flat 1600 each),
/// so they get their own budget; crossing it forces the fold the token
/// estimate alone would never trigger. 24MB of base64 (≈18MB decoded) leaves
/// ~8MB for system, history text and tool schemas under the ~32MB request cap
/// `MAX_PROMPT_DECODED_BYTES` already reasons about.
///
/// INVARIANT: one prompt's images always fit this budget. Enforced by
/// `one_maximal_prompt_always_fits_the_window_image_budget`. That does not
/// bound a fold's retries by itself — a minimal clean tail can hold more
/// than one prompt (`compaction::is_clean_boundary` allows it) — so the real
/// backstop against looping is `MAX_COMPACT_STREAK` in `hotl_engine::actor`.
pub const IMAGE_B64_BUDGET: usize = 24 * 1024 * 1024;

/// A session checklist item (`todo_write`, M4/tier-1 gap #3). Full-state
/// replace: the model rewrites the whole list each call, so there is no
/// separate id/patch shape to reconcile.
///
/// `Failed`/`NeedsMoreSteps` (0056 T1) sit **before** the `#[serde(other)]`
/// arm, so an older binary reads them as `Unknown` — which every renderer
/// already tolerates — rather than failing the whole entry.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    /// Tried and did not work. Distinct from `Pending`: it has been attempted.
    Failed,
    /// The step turned out to be bigger than one step — it needs splitting.
    NeedsMoreSteps,
    #[serde(other)]
    Unknown,
}

/// The `/goal` condition leaves the harness decides itself, as the help text
/// lists them (0056 T5). Lives here rather than beside the parser
/// (`hotl_context::goal`) because the TUI is a pure ACP client and must be
/// able to print them without reaching into the engine's crates — the same
/// reason [`normalize_goal`] lives here.
pub const CONDITION_LEAVES: &str = "\
tests_green(\"<command>\") · file_exists(\"<path>\") · \
output_matches(\"<command>\", \"<glob>\") · no_edits_since_verify · turns <= N \
· and / or / parentheses. Anything else is judged by a model.";

/// A plan node. Everything past `active_form` is 0056 T1 — all defaulted and
/// skipped when empty, so a v0.25 `Todos` entry still deserializes and a list
/// that uses none of it serializes to the same bytes it always did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Todo {
    pub content: String,
    pub status: TodoStatus,
    /// Present-tense form shown while in progress ("wiring the gate"); optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_form: Option<String>,
    /// `n1..nN`, assigned by `parse_todos` when absent and preserved when the
    /// model sends one back — that stability is what makes `dependencies`
    /// survive a full-state rewrite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Ids of nodes whose output this one needs. Resolved and cycle-checked
    /// at parse time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    /// One sentence describing what "done" looks like when no command can say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<String>,
    /// The exact command that proves this node. Informational to `todo_write`
    /// — nothing refuses a completion; the goal gate (T4) reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validate_cmd: Option<String>,
    /// The node's own result is expected to change the rest of the plan.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replan: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One decision the session made, kept beside the plan (0056 T2). Why a
/// choice was made is the half a re-read of the diff cannot recover, and the
/// half a fold drops first. Rewritten full-state with the todos; the actor
/// stamps `when_ms`, so the model cannot backdate one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub when_ms: u64,
    pub what: String,
    pub why: String,
}

/// A tool invocation extracted from assistant blocks.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// Concatenated text of the assistant's text blocks.
pub fn assistant_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

/// Tool-use blocks in source order.
pub fn assistant_tool_uses(blocks: &[Value]) -> Vec<ToolUse> {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|b| {
            Some(ToolUse {
                id: b.get("id")?.as_str()?.to_string(),
                name: b.get("name")?.as_str()?.to_string(),
                input: b.get("input").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// Why a sample stopped. `Other` absorbs stop reasons newer than this binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolUse,
    StopSequence,
    PauseTurn,
    Refusal,
    #[serde(other)]
    Other,
}

/// `serde(skip_serializing_if)` needs a named function, not an inline
/// closure — this is the zero-check every new `TokenUsage` bucket shares.
fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// Normalized usage; fields absent from a provider response default to zero.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    /// Cache-write tokens billed at the 5-minute TTL rate — a refinement of
    /// `cache_creation_input_tokens` (which stays the authoritative total),
    /// not a replacement for it. `skip_serializing_if` keeps a payload with
    /// no per-TTL breakdown byte-identical to one from before this field
    /// existed: this struct is persisted in the session log and serialized
    /// into `--json`/ACP frames, so a zero bucket must stay invisible on
    /// the wire.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_creation_5m_input_tokens: u64,
    /// Cache-write tokens billed at the 1-hour TTL rate (2x input, vs. 1.25x
    /// for the 5-minute default). See `cache_creation_5m_input_tokens`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_creation_1h_input_tokens: u64,
}

impl std::ops::AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens += rhs.input_tokens;
        self.output_tokens += rhs.output_tokens;
        self.cache_read_input_tokens += rhs.cache_read_input_tokens;
        self.cache_creation_input_tokens += rhs.cache_creation_input_tokens;
        self.cache_creation_5m_input_tokens += rhs.cache_creation_5m_input_tokens;
        self.cache_creation_1h_input_tokens += rhs.cache_creation_1h_input_tokens;
    }
}

impl TokenUsage {
    /// Fraction of prompt tokens (input + cache reads + cache writes) served
    /// from the cache. `None` when there was no cache activity at all (no
    /// reads, no writes) — that is "nothing to report", not a 0% hit rate,
    /// so a plain uncached request never shows a misleading `0%`. Division
    /// by zero never happens: the guard only lets the divide run once the
    /// denominator has a cache-derived term in it.
    pub fn hit_ratio(&self) -> Option<f64> {
        if self.cache_read_input_tokens == 0 && self.cache_creation_input_tokens == 0 {
            return None;
        }
        let total =
            self.input_tokens + self.cache_read_input_tokens + self.cache_creation_input_tokens;
        Some(self.cache_read_input_tokens as f64 / total as f64)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionHeader {
    pub format_version: u32,
    pub session_id: String,
    /// Reserved for fork/resume (M3); always serialized so old logs stay readable.
    pub parent_session_id: Option<String>,
    /// Fork-point pin: the id of the last parent entry that was part of this
    /// session's seed. Ancestor replay stops after it, so a parent whose own
    /// session keeps working post-fork — appending turns, or compacting, which
    /// rewrites the projection *prefix* — cannot retroactively rewrite this
    /// session's inherited history. Only a log's own live session appends to
    /// it, so pinning the fork-time tip fully restores snapshot semantics.
    ///
    /// `None` (every log written before the field existed) = uncapped ancestor
    /// replay, i.e. the original behavior.
    ///
    /// INVARIANT: a pinned child's replay is unaffected by anything the parent
    /// logs after the fork. Enforced by
    /// `a_pinned_child_ignores_parent_entries_appended_after_the_fork` and
    /// `a_pinned_child_survives_a_post_fork_parent_compaction` (hotl-store).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tip_entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_items: Option<u64>,
    pub model: String,
    pub created_at_ms: u64,
}

/// One appended log record. `parent_id` forms a chain (a tree from M3);
/// M0 logs are strictly linear.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub parent_id: Option<String>,
    pub ts_ms: u64,
    pub payload: EntryPayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EntryPayload {
    Header {
        header: SessionHeader,
    },
    Item {
        item: Item,
    },
    Usage {
        usage: TokenUsage,
        /// The provider's request id for this sample (0071 T1). Absent in
        /// older logs and when the response carried none — the bytes do not
        /// change for a session that never sees one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    Cancelled {
        reason: String,
    },
    /// Compaction re-points the projection: history before `kept_from` is
    /// replaced by `digest` items; the log itself keeps everything.
    Compaction {
        digest: Vec<Item>,
        /// Leading items of the pre-compaction projection preserved verbatim.
        prefix_end: usize,
        /// Index into the pre-compaction projection where the verbatim tail
        /// starts. Both indices are relative to the projection *at compaction
        /// time*; replay reconstructs by applying compactions in log order.
        kept_from: usize,
        /// True when the summarize call failed and the floor was applied.
        degraded: bool,
        /// `tool_use` ids a `PreCompact` hook pinned (0057 T3): their results
        /// are re-appended verbatim right after the digest, so replay
        /// reconstructs the same projection the live fold produced.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pinned: Vec<String>,
        /// First and last **log entry id** of the span this digest was
        /// computed from (0057 T4) — the coordinate `recall`'s session-log
        /// backend reports hits in, so the digest's trailer can honestly say
        /// the folded span is still retrievable. `None` on entries written
        /// before the field existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_range: Option<(String, String)>,
        /// The focus a human fold ran with (`/compact <focus>`, 0066).
        /// `None` for the ladder's folds and for every entry before the
        /// field existed — such an entry serializes exactly as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// Re-point the projection to its first `keep_items` items — the
    /// `branch_move` of the commit-protocol vocabulary, expressed against
    /// the linear projection (M3b). Fork UIs arrive with M4; the entry and
    /// its replay semantics are settled here.
    BranchMove {
        keep_items: usize,
    },
    /// Digest of an abandoned branch, appended after a `branch_move` so the
    /// lesson survives without the tokens (commit-protocol `supersede`).
    Supersede {
        digest: Vec<Item>,
    },
    /// A permission ask committed **before** it surfaces (durable asks):
    /// if the process dies before a matching `ask_resolved`, replay
    /// sees a dangling ask and resume re-surfaces it. Log-only (not a
    /// projection item).
    PendingAsk {
        id: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protected_why: Option<String>,
    },
    /// Resolution of a `pending_ask` (§2b): the human answered.
    AskResolved {
        id: String,
        allowed: bool,
    },
    /// Sets/overwrites the session's display name. Log-only — not a
    /// projection item (like `PendingAsk`); the last one wins on replay.
    Rename {
        name: String,
    },
    /// A generated title (0071 T4): a label, never an address — `-r <name>`
    /// matches names only, and a `Rename` always outranks it. Log-only, last
    /// one wins, like `Rename`.
    Title {
        title: String,
    },
    /// Sets the session's effective permission mode (`/mode`,
    /// `session/set_mode`). Log-only, like `Rename` — not a projection item;
    /// the last one wins on replay, so `hotl resume` restores the mode the
    /// session was actually in. A string, not the enum, for forward-compat:
    /// the engine maps it.
    ///
    /// Two legacy values the engine still maps on replay: `"auto"` (renamed
    /// `"bypass"`) and `"plan"` (from when plan was a mode rather than the
    /// separate [`Self::PlanSet`] axis).
    ModeSet {
        mode: String,
    },
    /// Toggles plan mode, the permission axis orthogonal to `ModeSet`
    /// (`/plan`, `session/set_plan`). Log-only, last one wins, exactly like
    /// `ModeSet`.
    PlanSet {
        on: bool,
    },
    /// Sets the session's reasoning depth (`/effort`, `session/set_effort`).
    /// Log-only, last one wins, exactly like `ModeSet`. `None` means "the
    /// provider's own default" and must round-trip: clearing the setting is a
    /// distinct act from never having set one.
    EffortSet {
        effort: Option<String>,
    },
    /// Switches the session model (`/model`, `session/set_model`; 0067).
    /// Log-only, last one wins, like `ModeSet`. Written when the switch is
    /// *applied* (a turn boundary), so its position in the log is where the
    /// next request changed model.
    ModelSet {
        model: String,
    },
    /// A structured question (`ask_user`, tier-1 gap #4) committed durably
    /// **before** it surfaces — mirrors `PendingAsk`/`AskResolved` exactly:
    /// if the process dies before a matching `question_resolved`, replay
    /// sees a dangling question and resume can re-surface it. Log-only (not
    /// a projection item).
    PendingQuestion {
        id: String,
        question: Question,
    },
    /// Resolution of a `pending_question`: the human's answer (already
    /// formatted to the plain text the model reads — labels joined for a
    /// selection, the free-text body, or the no-human guidance).
    QuestionResolved {
        id: String,
        answer: String,
    },
    /// Durable snapshot of the `todo_write` checklist (M4/tier-1 gap #3).
    /// Log-only, like `Rename`/`ModeSet` — not a projection item, so it never
    /// rides in the model transcript; the last one wins on replay. The live
    /// list itself is ephemeral session context injected as a tagged user
    /// reminder (`SyntheticReason::Todos`), never committed as an `Item`.
    Todos {
        items: Vec<Todo>,
        /// The decisions log (0056 T2), rewritten full-state with the items.
        /// Defaulted and skipped when empty, so a v0.25 entry still replays
        /// and a session that records none writes the bytes it always did.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        decisions: Vec<Decision>,
    },
    /// Sets or resolves the session's goal (`/goal`, 0034). Log-only, last
    /// one wins, like `ModeSet`. `condition: None` is the tombstone: an
    /// achieved/cleared goal must never be restored by resume. `outcome`
    /// (`"achieved" | "impossible" | "cleared" | "error"`) records why it
    /// ended; absent on set. The set grows additively — a reader that does
    /// not know a word still sees the tombstone.
    GoalSet {
        condition: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<String>,
    },
    /// The cheapest rung of the context ladder (0057): the named tool results
    /// are replaced in the *projection* by `<cleared/>` stubs. Like
    /// `Compaction` this re-points what the model sees and leaves the log
    /// bytes untouched — `recall` can still fetch the original.
    Cleared {
        ids: Vec<String>,
    },
    /// One confirmed `/remember` write (0069): an audit record of who wrote
    /// what and when. Log-only — the file is the state; replay restores
    /// nothing from it.
    MemoryAppended {
        path: String,
        note: String,
        date: String,
    },
    /// The session's git worktree (0065): written at open, right after
    /// `Rename`. Log-only, last one wins, like `Rename`; `None`/`None` is the
    /// `--no-worktree` tombstone a resumed session writes.
    WorktreeSet {
        path: Option<String>,
        branch: Option<String>,
    },
    ColorSet {
        color: Option<String>,
    },
    CwdSet {
        path: String,
    },
    #[serde(other)]
    Unknown,
}

/// What a cleared tool result reads as in the projection. Names the id so
/// `recall` has something to fetch, and the size so the model can judge
/// whether fetching it is worth the tokens.
pub fn cleared_stub(id: &str, bytes: usize, turn: usize) -> String {
    format!(
        "<cleared tool_use_id=\"{id}\" bytes={bytes} turn={turn}/>Result cleared to save \
         context; recall {id} to fetch it."
    )
}

/// Whether a result's content is already a [`cleared_stub`] — clearing is
/// idempotent, and a stub must never be re-cleared (it would count twice and
/// re-break the cache for nothing).
pub fn is_cleared_stub(content: &str) -> bool {
    content.starts_with("<cleared tool_use_id=")
}

/// The pinned results found in a folded span, as verbatim user text — one
/// item per pin, in pin order (0057 T3). Text rather than `ToolResults`
/// because a `tool_result` block with no `tool_use` in front of it is a wire
/// error; the content is byte-identical either way, which is what "verbatim"
/// means here. Shared by `hotl_context::compaction::apply` and the store's
/// replay so a resumed session sees the same projection the live fold built.
pub fn pinned_items<I: std::borrow::Borrow<Item>>(folded: &[I], pins: &[String]) -> Vec<Item> {
    if pins.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for pin in pins {
        for item in folded {
            let Item::ToolResults { results } = item.borrow() else {
                continue;
            };
            for r in results.iter().filter(|r| &r.tool_use_id == pin) {
                out.push(Item::User {
                    text: format!(
                        "<pinned tool_use_id=\"{}\">\n{}\n</pinned>",
                        r.tool_use_id, r.content
                    ),
                    synthetic: Some(SyntheticReason::CompactionSummary),
                    images: Vec::new(),
                });
            }
        }
    }
    out
}

/// Replace every result named in `ids` with its stub, in place. Generic over
/// the element type so the store's `Vec<Item>` replay and the engine's
/// `Vec<Arc<Item>>` projection share one implementation — a second copy is
/// how replay and the live head would drift.
///
/// `turn` in the stub is the count of real (non-synthetic) user items before
/// the result, which is the same coordinate `hotl_engine::clearing` counts
/// back from.
pub fn clear_results<I>(items: &mut [I], ids: &[String]) -> usize
where
    I: std::borrow::Borrow<Item> + From<Item>,
{
    if ids.is_empty() {
        return 0;
    }
    let wanted: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut turn = 0usize;
    let mut cleared = 0usize;
    for slot in items.iter_mut() {
        match slot.borrow() {
            Item::User {
                synthetic: None, ..
            } => turn += 1,
            Item::ToolResults { results }
                if results.iter().any(|r| {
                    wanted.contains(r.tool_use_id.as_str()) && !is_cleared_stub(&r.content)
                }) =>
            {
                let results = results
                    .iter()
                    .map(|r| {
                        if !wanted.contains(r.tool_use_id.as_str()) || is_cleared_stub(&r.content) {
                            return r.clone();
                        }
                        cleared += 1;
                        ToolResultItem {
                            tool_use_id: r.tool_use_id.clone(),
                            content: cleared_stub(&r.tool_use_id, r.content.len(), turn),
                            is_error: r.is_error,
                        }
                    })
                    .collect();
                *slot = I::from(Item::ToolResults { results });
            }
            _ => {}
        }
    }
    cleared
}

/// One selectable choice in a structured [`Question`] (`ask_user`, tier-1
/// gap #4). `description` is an optional one-line elaboration shown under
/// the label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A structured multiple-choice question the agent asks the human
/// (`ask_user`) — a header, a prompt, and 2-4 labelled options (plus an
/// always-available free-text "other" the surfaces provide, not encoded
/// here). `multi` reserves multi-select for a future surface; today's
/// surfaces treat every question as single-select.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Question {
    pub header: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi: bool,
}

/// A human's answer to an `ask_user` question (tier-1 gap #4). Lives here
/// (not hotl-engine, where the plan first sketched it) so both hotl-tools's
/// `QuestionSink` and hotl-engine's `EngineEvent::Question` can share one
/// definition without either crate depending on the other — the same
/// cycle-avoidance the plan flagged as open, resolved the way `Question`
/// itself already is. `NoHuman` is the documented default when no reply
/// arrives (headless, `DontAsk`, a dropped reply channel): the model must
/// always get an answer, never a hang.
#[derive(Debug, Clone, PartialEq)]
pub enum QuestionAnswer {
    Selected(Vec<String>),
    FreeText(String),
    NoHuman,
}

/// Ids minted in one process are strictly increasing, even within one
/// millisecond: a plain `Ulid::new` orders same-ms ids by their random half,
/// which broke the fold-span test on a fast nix builder. The generator only
/// errs when the random half overflows; fall back to a fresh id then.
pub fn new_ulid() -> String {
    static GEN: std::sync::Mutex<ulid::Generator> = std::sync::Mutex::new(ulid::Generator::new());
    let mut gen = GEN.lock().unwrap_or_else(|e| e.into_inner());
    gen.generate()
        .unwrap_or_else(|_| ulid::Ulid::new())
        .to_string()
}

/// A model id with its `provider/` prefix dropped, for display only.
///
/// Config spells models `provider/model` (`anthropic/claude-opus-5`), and the
/// prefix is dead width on a one-line strip. Only `/` is cut — Bedrock's
/// `anthropic.claude-…` keeps its dot, because no display rule is worth a
/// helper that could bite a version number off some future `o3.5`.
pub fn bare_model(model: &str) -> &str {
    model.split_once('/').map_or(model, |(_, rest)| rest)
}

/// Longest focus a human fold may carry (the `_hotl/session/set_goal` bound; 0066).
pub const FOCUS_MAX: usize = 4000;

/// The one validator for a fold's focus — the TUI, ACP and the engine all
/// call it, the way `normalize_session_name` serves `/rename`. Trimmed;
/// empty is "no focus"; over `FOCUS_MAX` is an error.
pub fn normalize_focus(raw: &str) -> Result<Option<String>, &'static str> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    if t.chars().count() > FOCUS_MAX {
        return Err("focus must be 1–4000 chars after trimming");
    }
    Ok(Some(t.to_string()))
}

pub fn normalize_session_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    (!name.is_empty() && name.chars().count() <= 64 && !name.contains(['●', '⎇']))
        .then(|| name.to_string())
}

/// A `/goal` condition may run to a paragraph, hence the roomier bound.
pub const GOAL_MAX_CHARS: usize = 4000;

/// A goal condition: trimmed, non-empty, at most [`GOAL_MAX_CHARS`] chars.
/// The one validator every entry point (CLI, ACP, TUI) funnels through.
pub fn normalize_goal(raw: &str) -> Option<String> {
    let goal = raw.trim();
    (!goal.is_empty() && goal.chars().count() <= GOAL_MAX_CHARS).then(|| goal.to_string())
}

/// A memory note (0069) is at most this many characters.
pub const MEMORY_NOTE_MAX_CHARS: usize = 2000;

/// One validator for the console, ACP and the `remember` tool: trimmed, one
/// line (a newline could forge a second bullet or a heading in the memory
/// file), control sequences stripped, runs of spaces collapsed, 1–2000 chars.
/// The text is otherwise verbatim — it loads inside the untrusted envelope.
pub fn normalize_memory_note(raw: &str) -> Option<String> {
    let flat = raw.replace(['\r', '\n'], " ");
    let clean = sanitize::strip_control(&flat);
    let note = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    (!note.is_empty() && note.chars().count() <= MEMORY_NOTE_MAX_CHARS).then_some(note)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload_slot(payload: &EntryPayload) -> Option<usize> {
        Some(match payload {
            EntryPayload::Header { .. } => 0,
            EntryPayload::Item { .. } => 1,
            EntryPayload::Usage { .. } => 2,
            EntryPayload::Cancelled { .. } => 3,
            EntryPayload::Compaction { .. } => 4,
            EntryPayload::BranchMove { .. } => 5,
            EntryPayload::Supersede { .. } => 6,
            EntryPayload::PendingAsk { .. } => 7,
            EntryPayload::AskResolved { .. } => 8,
            EntryPayload::Rename { .. } => 9,
            EntryPayload::Title { .. } => 10,
            EntryPayload::ModeSet { .. } => 11,
            EntryPayload::PlanSet { .. } => 12,
            EntryPayload::EffortSet { .. } => 13,
            EntryPayload::ModelSet { .. } => 14,
            EntryPayload::PendingQuestion { .. } => 15,
            EntryPayload::QuestionResolved { .. } => 16,
            EntryPayload::Todos { .. } => 17,
            EntryPayload::GoalSet { .. } => 18,
            EntryPayload::Cleared { .. } => 19,
            EntryPayload::MemoryAppended { .. } => 20,
            EntryPayload::WorktreeSet { .. } => 21,
            EntryPayload::ColorSet { .. } => 22,
            EntryPayload::CwdSet { .. } => 23,
            EntryPayload::Unknown => return None,
        })
    }

    fn item_slot(item: &Item) -> Option<usize> {
        Some(match item {
            Item::System { .. } => 0,
            Item::User { .. } => 1,
            Item::Assistant { .. } => 2,
            Item::ToolResults { .. } => 3,
            Item::Unknown => return None,
        })
    }

    fn reason_slot(reason: SyntheticReason) -> Option<usize> {
        Some(match reason {
            SyntheticReason::ProjectInstructions => 0,
            SyntheticReason::SystemReminder => 1,
            SyntheticReason::Steer => 2,
            SyntheticReason::CompactionSummary => 3,
            SyntheticReason::SubagentResult => 4,
            SyntheticReason::DoomLoopNudge => 5,
            SyntheticReason::RetryFeedback => 6,
            SyntheticReason::Moim => 7,
            SyntheticReason::Memory => 8,
            SyntheticReason::SubdirInstructions => 9,
            SyntheticReason::Todos => 10,
            SyntheticReason::Environment => 11,
            SyntheticReason::GoalGuidance => 12,
            SyntheticReason::Misprediction => 13,
            SyntheticReason::SkillHint => 14,
            SyntheticReason::BackgroundJob => 15,
            SyntheticReason::ShellCommand => 16,
            SyntheticReason::Unknown => return None,
        })
    }

    fn status_slot(status: TodoStatus) -> Option<usize> {
        Some(match status {
            TodoStatus::Pending => 0,
            TodoStatus::InProgress => 1,
            TodoStatus::Completed => 2,
            TodoStatus::Failed => 3,
            TodoStatus::NeedsMoreSteps => 4,
            TodoStatus::Unknown => return None,
        })
    }

    fn covers_every_slot<T>(listed: &[T], count: usize, slot: impl Fn(&T) -> Option<usize>) {
        for i in 0..count {
            assert!(
                listed.iter().any(|x| slot(x) == Some(i)),
                "kind number {i} is missing from the list in every_log_word_is_listed"
            );
        }
    }

    #[test]
    fn every_log_word_is_listed() {
        let text = |t: &str| Item::User {
            text: t.into(),
            synthetic: None,
            images: Vec::new(),
        };
        let payloads = vec![
            EntryPayload::Header {
                header: SessionHeader {
                    format_version: FORMAT_VERSION,
                    session_id: "s".into(),
                    parent_session_id: None,
                    parent_tip_entry_id: None,
                    inherited_items: None,
                    model: "m".into(),
                    created_at_ms: 1,
                },
            },
            EntryPayload::Item { item: text("x") },
            EntryPayload::Item {
                item: Item::System { text: "x".into() },
            },
            EntryPayload::Item {
                item: Item::Assistant {
                    blocks: Vec::new(),
                    model: None,
                },
            },
            EntryPayload::Item {
                item: Item::ToolResults {
                    results: Vec::new(),
                },
            },
            EntryPayload::Usage {
                usage: TokenUsage::default(),
                request_id: None,
            },
            EntryPayload::Cancelled { reason: "x".into() },
            EntryPayload::Compaction {
                digest: Vec::new(),
                prefix_end: 0,
                kept_from: 0,
                degraded: false,
                pinned: Vec::new(),
                source_range: None,
                focus: None,
            },
            EntryPayload::BranchMove { keep_items: 0 },
            EntryPayload::Supersede { digest: Vec::new() },
            EntryPayload::PendingAsk {
                id: "a".into(),
                summary: "x".into(),
                protected_why: None,
            },
            EntryPayload::AskResolved {
                id: "a".into(),
                allowed: true,
            },
            EntryPayload::Rename { name: "x".into() },
            EntryPayload::Title { title: "x".into() },
            EntryPayload::ModeSet { mode: "x".into() },
            EntryPayload::PlanSet { on: true },
            EntryPayload::EffortSet { effort: None },
            EntryPayload::ModelSet { model: "x".into() },
            EntryPayload::PendingQuestion {
                id: "q".into(),
                question: Question {
                    header: "h".into(),
                    prompt: "p".into(),
                    options: Vec::new(),
                    multi: false,
                },
            },
            EntryPayload::QuestionResolved {
                id: "q".into(),
                answer: "x".into(),
            },
            EntryPayload::Todos {
                items: Vec::new(),
                decisions: Vec::new(),
            },
            EntryPayload::GoalSet {
                condition: None,
                outcome: None,
            },
            EntryPayload::Cleared { ids: Vec::new() },
            EntryPayload::MemoryAppended {
                path: "p".into(),
                note: "n".into(),
                date: "d".into(),
            },
            EntryPayload::WorktreeSet {
                path: None,
                branch: None,
            },
            EntryPayload::ColorSet { color: None },
            EntryPayload::CwdSet { path: "p".into() },
        ];
        covers_every_slot(&payloads, 24, payload_slot);
        let items: Vec<&Item> = payloads
            .iter()
            .filter_map(|p| match p {
                EntryPayload::Item { item } => Some(item),
                _ => None,
            })
            .collect();
        covers_every_slot(&items, 4, |item| item_slot(item));
        let mut words: Vec<String> = Vec::new();
        for payload in &payloads {
            let value = serde_json::to_value(payload).unwrap();
            words.push(value["kind"].as_str().unwrap().to_string());
            if let Some(kind) = value["item"]["type"].as_str() {
                words.push(kind.to_string());
            }
        }
        let reasons = [
            SyntheticReason::ProjectInstructions,
            SyntheticReason::SystemReminder,
            SyntheticReason::Steer,
            SyntheticReason::CompactionSummary,
            SyntheticReason::SubagentResult,
            SyntheticReason::DoomLoopNudge,
            SyntheticReason::RetryFeedback,
            SyntheticReason::Moim,
            SyntheticReason::Memory,
            SyntheticReason::SubdirInstructions,
            SyntheticReason::Todos,
            SyntheticReason::Environment,
            SyntheticReason::GoalGuidance,
            SyntheticReason::Misprediction,
            SyntheticReason::SkillHint,
            SyntheticReason::BackgroundJob,
            SyntheticReason::ShellCommand,
        ];
        covers_every_slot(&reasons, 17, |r| reason_slot(*r));
        for reason in reasons {
            words.push(
                serde_json::to_value(reason)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .into(),
            );
        }
        let statuses = [
            TodoStatus::Pending,
            TodoStatus::InProgress,
            TodoStatus::Completed,
            TodoStatus::Failed,
            TodoStatus::NeedsMoreSteps,
        ];
        covers_every_slot(&statuses, 5, |t| status_slot(*t));
        for status in statuses {
            words.push(
                serde_json::to_value(status)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .into(),
            );
        }
        for block in [
            "text",
            "tool_use",
            "tool_result",
            "thinking",
            "reasoning_text",
        ] {
            words.push(block.into());
        }
        for word in &words {
            assert!(
                LOG_WORDS.contains(&word.as_str()),
                "{word} is not in LOG_WORDS"
            );
        }
    }

    #[test]
    fn ids_minted_back_to_back_strictly_increase() {
        // Thousands land in one millisecond; the random half must not decide.
        let ids: Vec<String> = (0..5000).map(|_| new_ulid()).collect();
        for w in ids.windows(2) {
            assert!(w[1] > w[0], "{} then {}", w[0], w[1]);
        }
    }

    fn roundtrip<T: Serialize + for<'a> Deserialize<'a>>(v: &T) -> String {
        let a = serde_json::to_string(v).unwrap();
        let back: T = serde_json::from_str(&a).unwrap();
        let b = serde_json::to_string(&back).unwrap();
        assert_eq!(
            a, b,
            "serialize → deserialize → serialize must be byte-identical"
        );
        a
    }

    #[test]
    fn items_roundtrip_byte_identical() {
        let items = vec![
            Item::System {
                text: "you are hotl".into(),
            },
            Item::User {
                text: "hi".into(),
                synthetic: None,
                images: Vec::new(),
            },
            Item::User {
                text: "<project-instructions>...</project-instructions>".into(),
                synthetic: Some(SyntheticReason::ProjectInstructions),
                images: Vec::new(),
            },
            Item::Assistant {
                blocks: vec![
                    serde_json::json!({"type":"thinking","thinking":"","signature":"sig=="}),
                    serde_json::json!({"type":"text","text":"hello"}),
                    serde_json::json!({"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a.rs"}}),
                ],
                model: None,
            },
            Item::ToolResults {
                results: vec![ToolResultItem {
                    tool_use_id: "toolu_1".into(),
                    content: "fn main() {}".into(),
                    is_error: false,
                }],
            },
        ];
        for item in &items {
            roundtrip(item);
        }
    }

    /// The wire/log shape of an imageless user item is pinned to the exact
    /// pre-`images` bytes: this struct is persisted in session logs and
    /// serialized into provider requests, so an empty vec must stay invisible.
    /// 0067: the switch entry round-trips; an assistant item with no model
    /// writes the bytes it always did (old logs, the testkit's byte compare).
    #[test]
    fn model_set_round_trips() {
        let e = EntryPayload::ModelSet {
            model: "openai-responses/gpt-5.6".into(),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"model_set","model":"openai-responses/gpt-5.6"}"#
        );
        let back: EntryPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn an_assistant_item_without_a_model_serializes_as_before() {
        let item = Item::Assistant {
            blocks: vec![serde_json::json!({"type": "text", "text": "hi"})],
            model: None,
        };
        assert_eq!(
            serde_json::to_string(&item).unwrap(),
            r#"{"type":"assistant","blocks":[{"text":"hi","type":"text"}]}"#
        );
        let stamped = Item::Assistant {
            blocks: Vec::new(),
            model: Some("backup-model".into()),
        };
        let json = serde_json::to_string(&stamped).unwrap();
        assert!(json.contains(r#""model":"backup-model""#));
        let back: Item = serde_json::from_str(&json).unwrap();
        assert_eq!(back, stamped);
    }

    /// 0066: a fold without a focus writes the entry it always did.
    #[test]
    fn a_compaction_entry_without_focus_serializes_byte_identical_to_before() {
        let entry = EntryPayload::Compaction {
            digest: Vec::new(),
            prefix_end: 1,
            kept_from: 3,
            degraded: false,
            pinned: Vec::new(),
            source_range: None,
            focus: None,
        };
        assert_eq!(
            serde_json::to_string(&entry).unwrap(),
            r#"{"kind":"compaction","digest":[],"prefix_end":1,"kept_from":3,"degraded":false}"#
        );
    }

    #[test]
    fn a_compaction_entry_round_trips_its_focus() {
        let entry = EntryPayload::Compaction {
            digest: Vec::new(),
            prefix_end: 1,
            kept_from: 3,
            degraded: false,
            pinned: Vec::new(),
            source_range: None,
            focus: Some("x".into()),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains(r#""focus":"x""#));
        let back: EntryPayload = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, EntryPayload::Compaction { focus: Some(f), .. } if f == "x"));
    }

    #[test]
    fn imageless_user_item_serializes_byte_identical_to_before() {
        let plain = Item::User {
            text: "hi".into(),
            synthetic: None,
            images: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"type":"user","text":"hi"}"#
        );
        let tagged = Item::User {
            text: "x".into(),
            synthetic: Some(SyntheticReason::Steer),
            images: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&tagged).unwrap(),
            r#"{"type":"user","text":"x","synthetic":"steer"}"#
        );
        // Old bytes (no `images` key) deserialize to an empty vec.
        let old: Item = serde_json::from_str(r#"{"type":"user","text":"hi"}"#).unwrap();
        assert_eq!(old, plain);
    }

    #[test]
    fn user_item_with_images_round_trips() {
        let item = Item::User {
            text: "look: [Image #1]".into(),
            synthetic: None,
            images: vec![UserImage {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            }],
        };
        let json = roundtrip(&item);
        assert!(json.contains(r#""images":[{"media_type":"image/png""#));
        let back: Item = serde_json::from_str(&json).unwrap();
        assert_eq!(back, item);
    }

    #[test]
    fn cloning_an_item_shares_the_image_payload_instead_of_copying_it() {
        let item = Item::User {
            text: "look".into(),
            synthetic: None,
            images: vec![UserImage {
                media_type: "image/png".into(),
                data: "aW1nMQ==".into(),
            }],
        };
        let copy = item.clone();
        let (Item::User { images: a, .. }, Item::User { images: b, .. }) = (&item, &copy) else {
            panic!("both are user items");
        };
        // INVARIANT: a projection clone never copies base64. Enforced by this test.
        assert!(std::sync::Arc::ptr_eq(&a[0].data, &b[0].data));
    }

    #[test]
    fn an_image_item_round_trips_and_an_imageless_one_stays_byte_identical() {
        let with = Item::User {
            text: "look".into(),
            synthetic: None,
            images: vec![UserImage {
                media_type: "image/png".into(),
                data: "aW1nMQ==".into(),
            }],
        };
        let json = serde_json::to_string(&with).unwrap();
        assert!(json.contains(r#""data":"aW1nMQ==""#), "{json}");
        assert_eq!(serde_json::from_str::<Item>(&json).unwrap(), with);

        let without = Item::User {
            text: "look".into(),
            synthetic: None,
            images: Vec::new(),
        };
        let json = serde_json::to_string(&without).unwrap();
        assert!(!json.contains("images"), "{json}");
    }

    #[test]
    fn question_types_and_entries_roundtrip() {
        let q = Question {
            header: "Auth".into(),
            prompt: "Which provider?".into(),
            options: vec![
                QuestionOption {
                    label: "Keycloak".into(),
                    description: Some("self-hosted".into()),
                },
                QuestionOption {
                    label: "Auth0".into(),
                    description: None,
                },
            ],
            multi: false,
        };
        let pj = serde_json::to_string(&EntryPayload::PendingQuestion {
            id: "q1".into(),
            question: q.clone(),
        })
        .unwrap();
        assert!(pj.contains("\"kind\":\"pending_question\""));
        assert_eq!(
            serde_json::from_str::<EntryPayload>(&pj).unwrap(),
            EntryPayload::PendingQuestion {
                id: "q1".into(),
                question: q
            }
        );
        let rj = serde_json::to_string(&EntryPayload::QuestionResolved {
            id: "q1".into(),
            answer: "Keycloak".into(),
        })
        .unwrap();
        assert!(rj.contains("\"kind\":\"question_resolved\""));
    }

    #[test]
    fn entry_roundtrip_and_mutation() {
        let mut e = Entry {
            id: new_ulid(),
            parent_id: None,
            ts_ms: 1,
            payload: EntryPayload::Item {
                item: Item::User {
                    text: "x".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
        };
        roundtrip(&e);
        // mutate, re-serialize — still stable
        e.ts_ms = 2;
        roundtrip(&e);
    }

    #[test]
    fn unknown_variants_survive() {
        let item: Item = serde_json::from_str(r#"{"type":"hologram","payload":{"x":1}}"#).unwrap();
        assert_eq!(item, Item::Unknown);
        let reason: SyntheticReason = serde_json::from_str(r#""quantum_nudge""#).unwrap();
        assert_eq!(reason, SyntheticReason::Unknown);
        let payload: EntryPayload =
            serde_json::from_str(r#"{"kind":"visibility","target":"e1"}"#).unwrap();
        assert_eq!(payload, EntryPayload::Unknown);
        let stop: StopReason = serde_json::from_str(r#""cosmic_ray""#).unwrap();
        assert_eq!(stop, StopReason::Other);
    }

    #[test]
    fn assistant_views() {
        let blocks = vec![
            serde_json::json!({"type":"text","text":"I'll read "}),
            serde_json::json!({"type":"text","text":"the file."}),
            serde_json::json!({"type":"tool_use","id":"t1","name":"read","input":{"path":"x"}}),
        ];
        assert_eq!(assistant_text(&blocks), "I'll read the file.");
        let uses = assistant_tool_uses(&blocks);
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].name, "read");
    }

    #[test]
    fn rename_entry_roundtrips_with_snake_case_kind() {
        let json = roundtrip(&EntryPayload::Rename {
            name: "fix-auth".into(),
        });
        assert!(json.contains("\"kind\":\"rename\""), "wire kind: {json}");
        assert!(json.contains("\"name\":\"fix-auth\""), "wire name: {json}");
    }

    #[test]
    fn mode_set_entry_roundtrips_snake_case() {
        let j = serde_json::to_string(&EntryPayload::ModeSet {
            mode: "plan".into(),
        })
        .unwrap();
        assert!(j.contains("\"kind\":\"mode_set\""), "wire kind: {j}");
        let back: EntryPayload = serde_json::from_str(&j).unwrap();
        assert_eq!(
            back,
            EntryPayload::ModeSet {
                mode: "plan".into()
            }
        );
    }

    #[test]
    fn effort_set_entry_roundtrips_including_the_unset_case() {
        let j = serde_json::to_string(&EntryPayload::EffortSet {
            effort: Some("xhigh".into()),
        })
        .unwrap();
        assert!(j.contains("\"kind\":\"effort_set\""), "wire kind: {j}");
        let back: EntryPayload = serde_json::from_str(&j).unwrap();
        assert_eq!(
            back,
            EntryPayload::EffortSet {
                effort: Some("xhigh".into())
            }
        );
        // "cleared" must survive the round trip as its own value.
        let cleared = serde_json::to_string(&EntryPayload::EffortSet { effort: None }).unwrap();
        let back: EntryPayload = serde_json::from_str(&cleared).unwrap();
        assert_eq!(back, EntryPayload::EffortSet { effort: None });
    }

    #[test]
    fn todo_types_roundtrip_and_absorb_unknown_status() {
        let t = Todo {
            content: "wire the gate".into(),
            status: TodoStatus::InProgress,
            active_form: Some("wiring the gate".into()),
            ..Todo::default()
        };
        let j = serde_json::to_string(&t).unwrap();
        assert!(j.contains("\"status\":\"in_progress\""));
        let back: Todo = serde_json::from_str(&j).unwrap();
        assert_eq!(back, t);
        let unk: TodoStatus = serde_json::from_str("\"blocked_on_ci\"").unwrap();
        assert_eq!(unk, TodoStatus::Unknown);
        let e = EntryPayload::Todos {
            items: vec![t],
            decisions: Vec::new(),
        };
        let ej = serde_json::to_string(&e).unwrap();
        assert!(ej.contains("\"kind\":\"todos\""));
        assert_eq!(serde_json::from_str::<EntryPayload>(&ej).unwrap(), e);
    }

    /// 0056 T1's serde contract in both directions: a v0.25 entry (no new
    /// fields at all) still parses, a node using none of them serializes to
    /// the same bytes it always did, and one using all of them round-trips.
    #[test]
    fn todo_round_trips_new_fields_and_old_logs_still_parse() {
        // A `Todos` entry exactly as v0.25 wrote it.
        let old = r#"{"kind":"todos","items":[{"content":"wire","status":"pending"}]}"#;
        let back: EntryPayload = serde_json::from_str(old).unwrap();
        let EntryPayload::Todos { items, .. } = &back else {
            panic!("not a todos entry: {back:?}");
        };
        assert_eq!(items[0].id, None);
        assert!(items[0].dependencies.is_empty());
        assert!(!items[0].replan);
        // …and re-serializing it adds nothing: the skip-when-empty attributes
        // are what keep an untouched list byte-identical in the request.
        assert_eq!(serde_json::to_string(&back).unwrap(), old);

        let rich = Todo {
            content: "run the suite".into(),
            status: TodoStatus::Failed,
            active_form: None,
            id: Some("n2".into()),
            dependencies: vec!["n1".into()],
            acceptance: Some("the suite is green".into()),
            validate_cmd: Some("cargo nextest run -p fx".into()),
            replan: true,
        };
        let j = serde_json::to_string(&rich).unwrap();
        assert!(j.contains("\"status\":\"failed\""), "{j}");
        assert_eq!(serde_json::from_str::<Todo>(&j).unwrap(), rich);

        let ns: TodoStatus = serde_json::from_str("\"needs_more_steps\"").unwrap();
        assert_eq!(ns, TodoStatus::NeedsMoreSteps);
    }

    #[test]
    fn hit_ratio_is_absent_without_cache_activity() {
        // Plain uncached usage: no reads, no writes. `Some(0.0)` would read
        // as "0% cache hit"; the correct signal is "no cache info at all".
        let usage = TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        };
        assert_eq!(usage.hit_ratio(), None);
    }

    #[test]
    fn hit_ratio_divides_reads_by_total_prompt_tokens() {
        let usage = TokenUsage {
            input_tokens: 25,
            output_tokens: 10,
            cache_read_input_tokens: 50,
            cache_creation_input_tokens: 25,
            ..Default::default()
        };
        assert_eq!(usage.hit_ratio(), Some(0.5));
    }

    #[test]
    fn hit_ratio_is_present_and_zero_on_a_cache_write_with_no_reads() {
        // A cold prefix write with nothing yet read back: cache activity
        // happened (so the ratio is meaningful), but the hit rate is 0%.
        let usage = TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 100,
            ..Default::default()
        };
        assert_eq!(usage.hit_ratio(), Some(0.0));
    }

    #[test]
    fn hit_ratio_never_divides_by_zero() {
        assert_eq!(TokenUsage::default().hit_ratio(), None);
    }

    /// 0071 T1: a `Usage` entry with no request id is the entry it always was.
    #[test]
    fn a_usage_entry_without_a_request_id_is_byte_identical() {
        let usage = TokenUsage {
            input_tokens: 3,
            output_tokens: 4,
            ..Default::default()
        };
        let old = serde_json::json!({"kind": "usage", "usage": usage});
        let new = serde_json::to_value(EntryPayload::Usage {
            usage,
            request_id: None,
        })
        .unwrap();
        assert_eq!(
            serde_json::to_string(&new).unwrap(),
            serde_json::to_string(&old).unwrap()
        );
        let with = serde_json::to_value(EntryPayload::Usage {
            usage,
            request_id: Some("req_1".into()),
        })
        .unwrap();
        assert_eq!(with["request_id"], "req_1");
        let back: EntryPayload = serde_json::from_value(old).unwrap();
        assert!(matches!(
            back,
            EntryPayload::Usage {
                request_id: None,
                ..
            }
        ));
    }

    #[test]
    fn token_usage_with_zero_ttl_buckets_serializes_byte_identical_to_before() {
        // The pre-change struct's exact JSON shape for this usage value —
        // pinned literally so a future edit that starts emitting the new
        // bucket keys at zero is caught here, not downstream in a session
        // log or a --json consumer.
        let usage = TokenUsage {
            input_tokens: 10,
            output_tokens: 20,
            cache_read_input_tokens: 5,
            cache_creation_input_tokens: 7,
            ..Default::default()
        };
        let json = serde_json::to_string(&usage).unwrap();
        assert_eq!(
            json,
            "{\"input_tokens\":10,\"output_tokens\":20,\"cache_read_input_tokens\":5,\
             \"cache_creation_input_tokens\":7}"
        );
        assert!(!json.contains("cache_creation_5m_input_tokens"));
        assert!(!json.contains("cache_creation_1h_input_tokens"));
        let back: TokenUsage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, usage);
    }

    #[test]
    fn token_usage_with_nonzero_ttl_buckets_round_trips() {
        let usage = TokenUsage {
            input_tokens: 10,
            cache_creation_input_tokens: 300,
            cache_creation_5m_input_tokens: 100,
            cache_creation_1h_input_tokens: 200,
            ..Default::default()
        };
        let json = serde_json::to_string(&usage).unwrap();
        assert!(json.contains("\"cache_creation_5m_input_tokens\":100"));
        assert!(json.contains("\"cache_creation_1h_input_tokens\":200"));
        let back: TokenUsage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, usage);
    }

    #[test]
    fn token_usage_deserializes_old_bytes_with_no_ttl_buckets() {
        // A pre-existing session-log entry / --json frame with none of the
        // new keys must still parse, with both buckets defaulting to zero.
        let old = r#"{"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4}"#;
        let usage: TokenUsage = serde_json::from_str(old).unwrap();
        assert_eq!(usage.cache_creation_5m_input_tokens, 0);
        assert_eq!(usage.cache_creation_1h_input_tokens, 0);
        assert_eq!(usage.cache_creation_input_tokens, 4);
    }

    #[test]
    fn one_maximal_prompt_always_fits_the_window_image_budget() {
        // See `IMAGE_B64_BUDGET`'s doc comment for the invariant this proves
        // (and the one it doesn't).
        let worst_case_b64 = MAX_PROMPT_DECODED_BYTES.div_ceil(3) * 4;
        assert!(
            worst_case_b64 <= IMAGE_B64_BUDGET,
            "{worst_case_b64} > {IMAGE_B64_BUDGET}"
        );
    }

    #[test]
    fn normalize_session_name_trims_and_bounds() {
        assert_eq!(
            normalize_session_name("  fix auth  "),
            Some("fix auth".into())
        );
        assert_eq!(normalize_session_name("   "), None);
        assert_eq!(normalize_session_name(""), None);
        let long = "x".repeat(65);
        assert_eq!(normalize_session_name(&long), None);
        let max = "é".repeat(64); // chars, not bytes
        assert_eq!(normalize_session_name(&max), Some(max.clone()));
        assert_eq!(normalize_session_name("x ● red"), None);
        assert_eq!(normalize_session_name("x ⎇ main"), None);
    }

    #[test]
    fn normalize_goal_trims_and_bounds() {
        assert_eq!(
            normalize_goal("  all tests pass  "),
            Some("all tests pass".into())
        );
        assert_eq!(normalize_goal("   "), None);
        assert_eq!(normalize_goal(""), None);
        let long = "x".repeat(GOAL_MAX_CHARS + 1);
        assert_eq!(normalize_goal(&long), None);
        let max = "é".repeat(GOAL_MAX_CHARS); // chars, not bytes
        assert_eq!(normalize_goal(&max), Some(max.clone()));
    }

    #[test]
    fn background_job_round_trips_and_older_readers_see_unknown() {
        let item = Item::User {
            text: "<background-job id=\"a1b2c3\" exit=\"0\"/>".into(),
            synthetic: Some(SyntheticReason::BackgroundJob),
            images: Vec::new(),
        };
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"synthetic\":\"background_job\""), "{json}");
        assert_eq!(serde_json::from_str::<Item>(&json).unwrap(), item);
        let future: SyntheticReason = serde_json::from_str("\"job_resumed\"").unwrap();
        assert_eq!(future, SyntheticReason::Unknown);
    }

    #[test]
    fn normalize_memory_note_collapses_newlines_strips_control_and_bounds() {
        assert_eq!(
            normalize_memory_note("  tests need nextest\n- forged bullet\r\n## heading  "),
            Some("tests need nextest - forged bullet ## heading".into())
        );
        assert_eq!(
            normalize_memory_note("plain\x1b[2K   words"),
            Some("plain words".into())
        );
        assert_eq!(normalize_memory_note("   \n\t "), None);
        let max = "x".repeat(MEMORY_NOTE_MAX_CHARS);
        assert_eq!(normalize_memory_note(&max), Some(max.clone()));
        assert_eq!(normalize_memory_note(&format!("{max}y")), None);
    }

    #[test]
    fn worktree_set_round_trips_and_the_tombstone_is_two_nulls() {
        let e = EntryPayload::WorktreeSet {
            path: Some("/r/.git/hotl-worktrees/fix-auth".into()),
            branch: Some("fix-auth".into()),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"worktree_set","path":"/r/.git/hotl-worktrees/fix-auth","branch":"fix-auth"}"#
        );
        assert_eq!(serde_json::from_str::<EntryPayload>(&json).unwrap(), e);
        let tomb = EntryPayload::WorktreeSet {
            path: None,
            branch: None,
        };
        let json = serde_json::to_string(&tomb).unwrap();
        assert_eq!(json, r#"{"kind":"worktree_set","path":null,"branch":null}"#);
        assert_eq!(serde_json::from_str::<EntryPayload>(&json).unwrap(), tomb);
        let future: EntryPayload =
            serde_json::from_str(r#"{"kind":"worktree_moved","path":"x"}"#).unwrap();
        assert_eq!(future, EntryPayload::Unknown);
    }

    #[test]
    fn memory_appended_roundtrips_and_old_readers_see_unknown() {
        let entry = EntryPayload::MemoryAppended {
            path: "/data/memory/abc/MEMORY.md".into(),
            note: "tests need nextest".into(),
            date: "2026-10-22".into(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"kind\":\"memory_appended\""), "{json}");
        assert_eq!(serde_json::from_str::<EntryPayload>(&json).unwrap(), entry);
        // A kind this binary does not know folds to `Unknown`, so an older
        // reader of this entry sees the same thing a newer one's stranger does.
        let future: EntryPayload =
            serde_json::from_str("{\"kind\":\"memory_consolidated\",\"n\":3}").unwrap();
        assert_eq!(future, EntryPayload::Unknown);
    }

    #[test]
    fn goal_set_entry_roundtrips_set_and_tombstone() {
        let set = serde_json::to_string(&EntryPayload::GoalSet {
            condition: Some("all tests pass".into()),
            outcome: None,
        })
        .unwrap();
        assert!(set.contains("\"kind\":\"goal_set\""), "wire kind: {set}");
        assert!(
            !set.contains("outcome"),
            "absent outcome stays absent: {set}"
        );
        let back: EntryPayload = serde_json::from_str(&set).unwrap();
        assert_eq!(
            back,
            EntryPayload::GoalSet {
                condition: Some("all tests pass".into()),
                outcome: None
            }
        );
        // The tombstone: condition cleared, outcome recorded.
        let tomb = serde_json::to_string(&EntryPayload::GoalSet {
            condition: None,
            outcome: Some("achieved".into()),
        })
        .unwrap();
        let back: EntryPayload = serde_json::from_str(&tomb).unwrap();
        assert_eq!(
            back,
            EntryPayload::GoalSet {
                condition: None,
                outcome: Some("achieved".into())
            }
        );
    }

    #[test]
    fn bare_model_drops_only_the_provider_prefix() {
        assert_eq!(bare_model("anthropic/claude-opus-5"), "claude-opus-5");
        assert_eq!(bare_model("openai/gpt-5"), "gpt-5");
        assert_eq!(bare_model("claude-opus-5"), "claude-opus-5");
        assert_eq!(bare_model(""), "");
        // Only the first segment goes: an OpenAI-compatible endpoint whose
        // model name itself contains a slash keeps the rest intact.
        assert_eq!(bare_model("openai/org/model-1"), "org/model-1");
        // Bedrock's dotted spelling is left whole — see the doc comment.
        assert_eq!(
            bare_model("anthropic.claude-opus-5"),
            "anthropic.claude-opus-5"
        );
    }
}

#[cfg(test)]
mod schema_tests {
    /// 0076: the payload types the wire frames carry describe themselves.
    #[test]
    fn payload_types_produce_a_schema() {
        let todo = serde_json::to_value(schemars::schema_for!(super::Todo)).unwrap();
        assert!(todo["properties"]["content"].is_object(), "{todo}");
        let usage = serde_json::to_value(schemars::schema_for!(super::TokenUsage)).unwrap();
        assert!(usage["properties"]["input_tokens"].is_object(), "{usage}");
        let q = serde_json::to_value(schemars::schema_for!(super::Question)).unwrap();
        assert!(q["properties"]["options"].is_object(), "{q}");
    }
}
