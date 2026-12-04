//! The Elm core: `State` × `Msg` → mutations + `Cmd` effects. Pure — elapsed
//! time is tick counts (8/sec), never wall-clock, so every transition is
//! golden-testable.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;

use hotl_tools::ask::Question;
use hotl_tools::user_shell::ShellEnd;
use hotl_types::{ContextKind, ContextRow};
use serde_json::Value;

use crate::complete::{self, Completion};
use crate::focus::{focus, Focus};
use crate::modal::{AskModal, EgressModal, Modal, QuestionModal};
use crate::paste;
use crate::select;
use crate::vim::{Editor, EditorEvent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Sampling { ticks: u64 },
    Streaming { ticks: u64, chars: u64 },
    Tool { name: String, ticks: u64 },
}

/// One row of a proposed change, as it arrives on the wire. The generator
/// lives in the runtime crate (`hotl::diffgen` — `write`'s "before" is a file
/// read); this crate only renders what it is handed, so the core stays pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffOp {
    Ctx,
    Add,
    Del,
    /// The `[+N more lines]` trailer; never file content.
    Trailer,
}

impl DiffOp {
    pub fn from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "ctx" => DiffOp::Ctx,
            "add" => DiffOp::Add,
            "del" => DiffOp::Del,
            "trailer" => DiffOp::Trailer,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub op: DiffOp,
    pub text: String,
}

/// Append-only text with a revision that bumps on every mutation, so the
/// render memo can fingerprint it in O(1) as (seed, rev, len) instead of
/// hashing the whole content per frame. Privacy of `text` is what keeps the
/// old content-hash guarantee — no mutation path can skip the bump. `seed`
/// hashes the construction-time content once: a *different* item landing at
/// the same transcript index can never fingerprint equal to the old one.
#[derive(Debug, Clone, Eq)]
pub struct Streamed {
    text: String,
    seed: u64,
    rev: u64,
}

impl Streamed {
    pub fn push_str(&mut self, s: &str) {
        self.text.push_str(s);
        self.rev += 1;
    }
    pub fn as_str(&self) -> &str {
        &self.text
    }
    pub fn rev(&self) -> u64 {
        self.rev
    }
    /// Cut back to `len` bytes (a re-sample discarding partial text, 0050
    /// T3). Bumps `rev` so every render cache treats it as new content.
    pub fn truncate(&mut self, len: usize) {
        if len < self.text.len() && self.text.is_char_boundary(len) {
            self.text.truncate(len);
            self.rev += 1;
        }
    }
    pub fn seed(&self) -> u64 {
        self.seed
    }
}

/// Content equality — `seed`/`rev` are cache hints, not identity.
impl PartialEq for Streamed {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl PartialEq<&str> for Streamed {
    fn eq(&self, other: &&str) -> bool {
        self.text == **other
    }
}

impl PartialEq<str> for Streamed {
    fn eq(&self, other: &str) -> bool {
        self.text == *other
    }
}

impl PartialEq<String> for Streamed {
    fn eq(&self, other: &String) -> bool {
        self.text == *other
    }
}

impl std::ops::Deref for Streamed {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Display for Streamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.text.fmt(f)
    }
}

impl From<String> for Streamed {
    fn from(text: String) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        Self {
            seed: h.finish(),
            text,
            rev: 0,
        }
    }
}

impl From<&str> for Streamed {
    fn from(text: &str) -> Self {
        Self::from(text.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptItem {
    User {
        text: Streamed,
    },
    /// `queued=true` → pinned chip until the engine admits it (`prompt_queued`).
    Steer {
        text: Streamed,
        queued: bool,
    },
    Shell {
        command: String,
        output: String,
        end: Option<hotl_tools::user_shell::ShellEnd>,
        running: bool,
        ticks: u64,
    },
    /// Grows via `text_delta`.
    Assistant {
        text: Streamed,
    },
    /// Model reasoning, when the provider returns it. Billed on every turn
    /// (`EngineConfig.thinking` defaults true) and, before this, never shown
    /// — T3-15. Collapsed to `view::THINKING_COLLAPSED_LINES` unless
    /// `State.thinking_expanded`. Its own variant rather than part of
    /// `Assistant`: the spine marker and style differ. Empty deltas create no item — until R3 sends
    /// `thinking.display: "summarized"` the text really is empty.
    Thinking {
        text: Streamed,
    },
    Tool {
        /// The engine's `tool_use` id (0037). Cards settle by id, never by
        /// name: N concurrent same-name calls would otherwise all land their
        /// `tool_done`s on the newest card and strand the other N−1.
        id: String,
        name: String,
        summary: String,
        status: ToolStatus,
        ticks: u64,
        /// Every call this card absorbed (0039 D5), the anchor included —
        /// INVARIANT: `id == calls[0].id`. Per-id settle state is what makes
        /// the merged status (D4) computable out of order.
        calls: Vec<ToolCall>,
        children: Vec<ChildCall>,
        /// The child's own words (0058 T2), tail-capped at
        /// [`CHILD_TEXT_CAP`]. Drill-in only, so outside the fingerprint
        /// invariant for the same reason the tick stamps are.
        child_text: String,
        /// The newest output line a running tool reported (0061 T25). `None`
        /// is exactly today's card: a tool with no sink, a settled one, or an
        /// older peer.
        progress: Option<ToolProgress>,
    },
    /// Retrying / fallback / compacted / controlled stops.
    Notice {
        text: Streamed,
    },
    /// A `/btw` exchange (0071 T5): the question and its answer, muted — it
    /// is not part of the task and the model will not remember it.
    Aside {
        question: String,
        text: Streamed,
    },
    /// A turn that failed outright (provider/transport error, sealed log, panic).
    /// Its own variant, not a `Notice`: an error must not read as muted chatter.
    Error {
        text: Streamed,
    },
    /// A multi-line block a command produced — `/context`. Raw numbers,
    /// never formatted strings: `view.rs` owns column alignment, so these
    /// tests can assert tokens instead of whitespace.
    Report(ContextReport),
    /// `/workflows` (0044): every run of the `workflow` tool this process has
    /// started, one row each. Parsed ad hoc from the payload like `ContextRow`.
    WorkflowsReport(Vec<WorkflowRun>),
    /// `/jobs` (0064): this session's background jobs, one row each.
    JobsReport(Vec<JobRow>),
    /// `/agents` (0072): this session's sub-agents, one row each.
    ChildrenReport(Vec<ChildRow>),
    PermissionsReport(PermissionsReport),
    /// A plan the model handed over (`present_plan`, 0056 T3). Its own item
    /// rather than a `Notice`: it carries the two answers, and a plan the
    /// human is meant to act on must not read as muted chatter.
    Plan(PresentedPlan),
    /// One line closing a turn (0061 T9): how long it took, how many tool
    /// calls it made, and the wall time it finished at. The clock comes from
    /// the runtime — the core has none — so `finished_at` is `None` under an
    /// older peer and in tests.
    TurnSummary {
        secs: u64,
        calls: usize,
        finished_at: Option<String>,
    },
}

/// What approving a plan sends. One sentence, and it says *how* to work the
/// plan — an approval that only said "go" would leave the model to guess
/// whether to batch the steps.
pub const PLAN_APPROVED_PROMPT: &str =
    "Approved. Implement the plan, one step at a time, verifying each.";

/// The plan card's content, plus whether it is still the live one — an
/// answered card stays in the transcript as a record, without the keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PresentedPlan {
    pub summary: String,
    /// `(content, verify-or-acceptance, dependencies)` per step, resolved on
    /// the way in so the view renders rather than reasons.
    pub steps: Vec<PlanStep>,
    pub path: Option<String>,
    /// Cleared the moment the human approves, revises, or sends anything.
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlanStep {
    pub content: String,
    /// The command that proves it, else the acceptance sentence.
    pub proof: Option<String>,
    pub after: Vec<String>,
}

/// One `workflow` run as `/workflows` shows it.
/// One `/agents` row (0072), parsed from the `children_report` payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChildRow {
    pub id: String,
    pub agent_type: String,
    /// `running` | `done` | `closed`, verbatim from the wire.
    pub state: String,
    /// How a done child ended.
    pub ok: Option<bool>,
    pub secs: u64,
    pub summary: String,
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PermissionsReport {
    pub mode: String,
    pub plan: bool,
    pub rules: Vec<PermissionRule>,
    pub grants: Vec<PermissionGrant>,
    pub hosts: Vec<(String, bool)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PermissionRule {
    pub kind: String,
    pub source: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PermissionGrant {
    pub id: u64,
    pub tool: String,
    pub text: String,
}

/// One `/jobs` row (0064), parsed from the `jobs_report` payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobRow {
    pub id: String,
    /// `running` | `done`, verbatim from the wire.
    pub state: String,
    /// The `rc` text once done.
    pub rc: Option<String>,
    pub secs: u64,
    pub command: String,
    pub detached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkflowRun {
    pub name: String,
    /// `running` | `done` | `failed` | `cancelled`, verbatim from the wire.
    pub status: String,
    pub tokens: u64,
    pub elapsed_ms: u64,
    pub phases: Vec<WorkflowPhase>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkflowPhase {
    pub title: String,
    /// Agents settled (done or failed) / started so far, and how many failed.
    pub settled: usize,
    pub started: usize,
    pub failed: usize,
}

/// How much of a child's own prose a spawn card keeps. The tail, not the
/// head: what a child is saying now is what a human watching it wants.
pub const CHILD_TEXT_CAP: usize = 4000;

/// The two tool cards that own a row of the agent band (0039/0044): a
/// running `spawn` or `workflow` call, whose forwarded children the drill-in
/// shows. Three sites test this; one helper keeps them agreeing.
pub fn is_agent_card(name: &str) -> bool {
    matches!(name, "spawn" | "workflow")
}

/// A card with a sub-agent still working under it (0072 D12): a background
/// spawn's own call settled the moment it started, but its `agent` row stays
/// open until the child's done frame — the band keeps the row and the marker
/// keeps walking until then.
pub fn has_live_child(children: &[ChildCall]) -> bool {
    children.iter().any(|c| c.name == "agent" && c.ok.is_none())
}

/// A `/context` answer, ready to render. Everything a row needs is here; the
/// view resolves labels, colors and widths.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContextReport {
    pub model: String,
    pub window: u64,
    /// The provider's exact figure for the last turn; `None` before the first
    /// turn, and then the report simply omits that line.
    pub reported: Option<u64>,
    /// The sum of ALL rows, including the zeros `rows` drops.
    pub estimated: u64,
    /// Canonical order, zero rows already dropped.
    pub rows: Vec<(ContextKind, u64)>,
    /// `window - max(estimated, reported)`. Taking the max is what keeps the
    /// estimator's overcount bias pointing the safe way: `/context` may
    /// understate your remaining room, never overstate it.
    pub free: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    /// Approved, but waiting on the subprocess budget (0061 T24). `ahead` is
    /// how many callers were queued in front. No clock: nothing has started.
    Queued {
        ahead: usize,
    },
    Running,
    Done,
    Failed,
    Denied,
    AutoAllowed {
        rule: String,
    },
}

/// A running tool's newest output line and the counts behind it (0061 T25).
/// One `Option` rather than three loose fields, so "no progress" is one check
/// and cannot half-exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProgress {
    pub tail: String,
    pub lines: u64,
    /// Not rendered; kept because the frame carries it and a later surface
    /// (the inspector) will want it.
    pub bytes: u64,
    /// The card's own tick when this landed — what `quiet Ns` counts from.
    pub at_ticks: u64,
}

/// The model is writing a tool call (0062 T3): a sample-wide count, not a
/// card — no card exists until `tool_start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolInputProgress {
    pub calls: u32,
    pub bytes: u64,
}

/// A backoff the surface is counting down (0061 T22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retry {
    pub attempt: u64,
    /// The ladder's ceiling; `None` from a peer that does not send one.
    pub max: Option<u64>,
    /// `HTTP 429`, or the first words of the reason when there was no status.
    pub status: String,
    /// The sleep the provider said it would take; `None` from an older peer,
    /// which simply gets no countdown.
    pub delay_ticks: Option<u64>,
    pub ticks: u64,
}

/// One call absorbed into a tool card (0039 D5). `ok: None` = outstanding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub ok: Option<bool>,
    /// What the model received (0061 T1). `None` = an older peer that sends
    /// no counts, which renders as no result row rather than `0 lines`.
    pub lines: Option<u64>,
    pub bytes: Option<u64>,
}

/// A sub-agent's tool call, nested on its spawn card (0039).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildCall {
    pub id: String,
    pub name: String,
    pub summary: String,
    /// `None` = running; `Some(ok)` = settled.
    pub ok: Option<bool>,
    /// Parent-card tick stamps for the drill-in's per-call durations.
    /// Deliberately outside the fingerprint invariant: `item_block` never
    /// reads them (the drill-in renders outside the cache, D7).
    pub started_at: u64,
    pub settled_at: Option<u64>,
    /// Token total from the done frame (0044) — drill-in only, so outside the
    /// fingerprint invariant for the same reason as the stamps above.
    pub tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scroll {
    Follow,
    Row(usize),
}

/// A row of the agent band (0043): `main` or one spawn card, by anchor id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BandRow {
    Main,
    Spawn(String),
}

/// Running totals across every turn in this session. Per-turn usage is
/// overwritten by design (the strip shows one line); these are what a human
/// actually budgets against.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct SessionUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    /// Cache writes, cumulative. The signal a write-heavy, read-poor session
    /// shows (GPT-5.6 bills writes at 1.25×; Anthropic likewise) — 0046.
    pub cache_written: u64,
    /// Last completed turn's split, for the /cost hit-rate line — a cold
    /// cache mid-session is the biggest latency bug we can have and the
    /// cumulative counter hides it. Overwritten, never accumulated.
    pub last_input: u64,
    pub last_cache_read: u64,
    /// Accumulated only across turns that reported a price. `None` means no
    /// turn ever did — the UI must then show nothing rather than `$0.00`.
    pub cost_usd: Option<f64>,
    /// Cache keep-alive pings this session sent (0073 D6), and what they cost.
    pub warm_pings: u32,
    pub warm_cost_usd: Option<f64>,
}

impl SessionUsage {
    /// Fold one turn's usage payload in. Absent keys count as zero, which is
    /// what `TokenUsage`'s own `#[serde(default)]` fields already mean.
    pub fn add(&mut self, usage: &Value) {
        let n = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        self.input += n("input_tokens");
        self.output += n("output_tokens");
        self.cache_read += n("cache_read_input_tokens");
        self.cache_written += n("cache_creation_input_tokens");
        self.last_input = n("input_tokens") + n("cache_creation_input_tokens");
        self.last_cache_read = n("cache_read_input_tokens");
        if let Some(c) = usage.get("cost_usd").and_then(Value::as_f64) {
            *self.cost_usd.get_or_insert(0.0) += c;
        }
    }
}

/// The library's context window, used until the handshake reports the real
/// one (`initialize`'s `contextWindow`). Only a fallback: an older server
/// that does not report it still leaves the client rendering something
/// honest rather than dividing by zero.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;

#[derive(Debug)]
pub struct State {
    pub phase: Phase,
    /// Whole-turn clock for the activity animation. Unlike `Phase::*.ticks`
    /// (which reset on every sub-phase change), this advances on every tick the
    /// turn is actually moving — thinking, writing, *and* tool sub-phases alike
    /// — and pauses while a prompt is blocked on you. Reset to 0 at every turn
    /// end (→ `Idle`), so each new working turn restarts the animation's cycle
    /// from the beginning. This is what drives the travel→look→reverse cycle in
    /// `anim`; the per-phase `ticks` still drive the "· 3s ·" elapsed readouts.
    pub work_ticks: u64,
    pub transcript: Vec<TranscriptItem>,
    pub changed_from: usize,
    pub scroll: Scroll,
    pub viewport: crate::scroll::Viewport,
    pub editor: Editor,
    pub vim_mode: bool,
    pub shift_enter: bool,
    pub model: String,
    /// Set on the prompt result (real usage; streaming shows `chars/4`).
    pub usage_line: Option<String>,
    /// Running count of `tool_flagged` notices (0036) — bypass-mode calls
    /// allowed or refused with a ⚑ instead of an ask. Never clears
    /// mid-session, so an unattended run's flags survive scrollback.
    pub flag_count: u64,
    /// Running totals across every turn, the basis of `usage_line`.
    pub session_usage: SessionUsage,
    pub help_open: bool,
    pub theme_picker: Option<ThemePicker>,
    pub theme_name: String,
    /// Row offset into an ask/question/help body taller than the frame;
    /// reset whenever a modal opens. The view clamps the top.
    pub modal_scroll: usize,
    pub modal_rows: usize,
    pub bell_on_ask: bool,
    /// A draft the user entered before the session opened (0033 Task 8b):
    /// `pre_open_input` sets it instead of submitting — there is no session
    /// to send to yet — and `fire_queued_submit` replays it through the
    /// normal path the moment the session opens.
    pub queued_submit: bool,
    /// First Esc sent a cancel; suppresses duplicate notices until the result.
    pub interrupt_sent: bool,
    /// Turns the user detached from (second Esc) whose prompt results are
    /// still in flight. Everything a detached turn emits is absorbed until
    /// its result arrives and decrements this — the phase belongs to the
    /// user now, and nothing the dead turn says may take it back.
    pub detached_turns: u32,
    pub modals: std::collections::VecDeque<Modal>,
    pub now_ms: u64,
    pub last_key_ms: u64,
    pub quit_armed_ms: Option<u64>,
    pub draft_cleared: bool,
    pub front_armed: bool,
    pub plan_focus: bool,
    /// `tool_auto_allowed` arrives before its `tool_start`; each rule parks
    /// here, keyed by call id, until its card exists — a parallel chunk
    /// resolves every gate before any call starts, so several can be pending
    /// at once (0037).
    pub pending_auto_rules: std::collections::HashMap<String, String>,
    /// Display name (badge + titles); seeded from the open handshake,
    /// updated by `/rename`.
    pub session_name: Option<String>,
    /// A generated title (0071 T4), shown by the badge and the terminal title
    /// only while the session has no name — a label, never an address.
    pub session_title: Option<String>,
    /// The git branch of the session's worktree (0065), from the open reply;
    /// rides the title so `hotl watch` can show it.
    pub session_branch: Option<String>,
    pub session_root: Option<std::path::PathBuf>,
    pub shell_running: Option<String>,
    pub held_prompt: Option<(String, paste::PromptPayload)>,
    pub held_count: u64,
    pub session_color: Option<String>,
    pub session_id: Option<String>,
    /// A `/btw` in flight (0071 T5): the question and ticks since it was
    /// sent, for the strip's `aside · Ns` segment. `None` = none pending.
    pub aside_pending: Option<(String, u64)>,
    /// Effective permission mode (`ask` | `bypass` | `dontask`).
    /// Seeded from the open handshake and corrected by every `mode_changed`
    /// notification, so it is what the engine enforces rather than what the
    /// user asked for. `/mode` updates it optimistically; the notification is
    /// what makes an engine coercion visible.
    pub mode: String,
    /// Plan mode, the axis orthogonal to `mode`: file edits always ask.
    /// Same seed-then-correct shape, via `plan_changed`. No coercion exists
    /// for it, so the optimistic update is always the one that sticks.
    pub plan: bool,
    /// Reasoning depth. `None` = the provider's own default, which is a real
    /// setting and not merely "unknown" — `/effort default` restores it. Same
    /// seed-then-correct shape as `plan`, via `effort_changed`.
    pub effort: Option<String>,
    /// The session's resolved starting effort from the open handshake
    /// (0030 Task 8), display-only: a bare `/effort` with nothing explicitly
    /// set reports this instead of the lie "default". Never sent anywhere —
    /// the engine already holds the same resolved value.
    pub default_effort: Option<String>,
    /// Session spend against `[behavior] max_cost_usd` (0059 T5), from the
    /// last `budget_notice`. `None` = no cap, or none crossed yet.
    pub budget: Option<(f64, f64)>,
    /// The per-phase effort schedule (0059 T1), pre-rendered by the server.
    /// Reported by `/effort` and `/status` so a rung that moves between turns
    /// reads as configuration, not drift.
    pub effort_schedule: Option<String>,
    /// Model context window in tokens, from the handshake. What the context
    /// gauge divides by; `DEFAULT_CONTEXT_WINDOW` until a server reports one.
    pub context_window: u64,
    /// The server's stream idle watchdog in seconds (0071 T2), so the strip
    /// can say when a stalled stream will be retried. `None` = not advertised.
    pub stream_idle_secs: Option<u64>,
    /// The memory dial (0069) as the server spelled it (`read-only`,
    /// `read-write`, `off`); `None` on an older server. `/remember <note>`
    /// refuses locally unless it reads `read-write`.
    pub memory_mode: Option<String>,
    /// Background jobs running right now (0064): `job_started` adds,
    /// `job_done` removes. The strip's `⚙ N` chip.
    pub jobs_running: usize,
    pub live_context: Option<u64>,
    /// The engine's at-open context estimate, from the open reply (0040):
    /// what the strip's `% ctx` shows before any turn completes — a resumed
    /// session inherits real fullness, and a fresh session's seed items
    /// already occupy tokens. Superseded by `usage_line` the moment
    /// `on_prompt_result` builds one, and never shown as `/context`'s
    /// `reported` row — that row is provider-reported truth, this is an
    /// estimate (§5.7 in miniature).
    pub open_context: Option<u64>,
    /// Length of the open assistant bubble at the start of the current
    /// sample — where a mid-stream re-sample (0050 T3) truncates back to, so
    /// a half-written answer is not left above the whole one. Marked on
    /// every non-delta frame, which is the only sample boundary the wire
    /// makes visible.
    pub stream_mark: usize,
    /// Every loadable skill name, from the `initialize` result. `/<name>`
    /// resolves against this, so an unknown slash stays an unknown
    /// command instead of becoming a wasted turn.
    pub skills: Vec<String>,
    /// Every saved workflow recipe name (0044), from the same handshake.
    /// `/<name>` falls through to this after the built-ins and skills.
    pub workflows: Vec<String>,
    /// The rosters as advertised, kept so either `set_*` can rebuild the
    /// completion table without the other's input.
    skill_roster: Vec<(String, String)>,
    workflow_roster: Vec<(String, String)>,
    /// The skill the human requested via `/<name>`, held until the turn ends.
    /// If no successful `skill` load names it by then, the model silently
    /// skipped it — the one skill failure the per-load cards cannot show.
    pub pending_skill: Option<String>,
    /// Transcript spacing, from `[settings] density`. Drives the blank line
    /// between turns and the left-gutter width the role spine lives in.
    pub density: hotl_theme::Density,
    /// Prose wrap width from `[settings] measure`; `usize::MAX` = full width.
    pub measure: usize,
    /// The `todo_write` checklist, from `todos_changed` updates. Empty means
    /// either no list yet or the model cleared it — both render as nothing.
    pub todos: Vec<hotl_tools::todo::Todo>,
    /// The active `/goal` condition. Seeded from the open handshake (resume
    /// restores it) and corrected by every `goal_changed` — which also
    /// carries the engine's own clears (met/impossible verdicts).
    pub goal: Option<String>,
    /// Ticks since the goal was set/restored — the strip's elapsed readout.
    pub goal_ticks: u64,
    last_tick_drew: bool,
    /// Turns the evaluator has judged, from `goal_verdict`.
    pub goal_turns: u64,
    /// The latest evaluator reason, shown by bare `/goal` so the human can
    /// see what the loop thinks is still missing without scrolling.
    pub goal_last_reason: Option<String>,
    /// What the harness observed each plan step's `validate_cmd` do, from the
    /// newest `goal_verdict` (0056 T4). Rendered by bare `/goal`.
    pub goal_evidence: Vec<String>,
    /// The loop's cumulative spend, read from `goal_verdict`'s `usage` —
    /// never summed locally, because the evaluator's own calls are in it.
    pub goal_usage: SessionUsage,
    /// Set by a `stalled` verdict, cleared by the next one: the goal is armed
    /// but resting, which the status line has to say out loud.
    pub goal_stalled: bool,
    /// A model-backed goal evaluation is running (0061 T26). The turn is over
    /// and the phase is Sampling, so without this the strip says `thinking`
    /// for a call the human did not ask for.
    pub goal_evaluating: bool,
    /// The last goal that resolved this session: condition, outcome word,
    /// turns. Bare `/goal` shows it when nothing is active.
    pub goal_resolved: Option<(String, String, u64)>,
    /// The condition an engine-initiated `goal_changed(None)` just cleared,
    /// held until the verdict that explains it lands — the clear always
    /// arrives first, and by then `goal` no longer knows what resolved.
    pub goal_resolving: Option<String>,
    /// Every completable `/` command: the built-ins, plus one row per skill
    /// name the handshake advertised. Built once at startup.
    pub commands: Vec<complete::Command>,
    /// The open completion popup, or `None`. Derived from the editor buffer
    /// after every keystroke — never a mode that can outlive what is typed.
    pub completion: Option<Completion>,
    /// Esc closed the popup; suppresses it until the buffer stops being a
    /// `/` command, so the next fresh slash opens it again.
    pub dismissed: bool,
    /// `Ctrl-T`: show model reasoning in full rather than collapsed.
    /// Reasoning is context for a decision, not the decision — collapsed is
    /// the default posture.
    pub thinking_expanded: bool,
    /// `Ctrl-O`: show every tool card instead of folding settled runs into
    /// one rollup line. The twin of `thinking_expanded` for work (0061 T6).
    pub tools_expanded: bool,
    /// Ticks since the last frame the wire delivered (0061 T19). The core has
    /// no clock, so this *is* the clock: it counts only while a turn runs,
    /// and a `quiet Ns` past `anim::QUIET_AFTER` is the one honest thing a
    /// surface can say when nothing has arrived.
    pub since_frame: u64,
    /// Set while a tool call's input streams; the strip reads it (0062 T3).
    pub tool_input: Option<ToolInputProgress>,
    /// A provider backoff in flight (0061 T22). Nothing is computing during
    /// one, so the countdown *is* the liveness; cleared by the first frame
    /// that proves the re-send landed.
    pub retry: Option<Retry>,
    /// A model-backed fold is running (0061 T23, tracker #35). The actor is
    /// blocked for a hook and a model call — up to two minutes with nothing
    /// else on screen.
    pub compacting: bool,
    /// Compacted pastes riding the current draft (`paste::Attachment`),
    /// keyed positionally to their `[Image #N]` / `[Pasted text #N …]`
    /// tokens. Lives here rather than in `Editor` so `$EDITOR` round-trips
    /// and history recall (both replace the buffer via `set_text`) cannot
    /// orphan valid tokens. Cleared on every submit; a mangled token's
    /// entry is silently dropped at expansion (the orphan rule).
    pub attachments: Vec<paste::Attachment>,
    /// The live mouse drag, in *screen* cell coordinates rather than transcript
    /// offsets. Transient: it survives only until the next real user action
    /// (see the clearing rule at the top of `update`).
    pub selection: Option<select::Selection>,
    /// Lines copied by the last drag, shown in the hint until the next action
    /// clears it. There is no timer to expire it — the runtime's ticker is
    /// armed only while a turn runs, so an idle console would keep a timed
    /// notice forever.
    pub copy_notice: Option<usize>,
    /// The agent whose stream fills the region above the strip (0039): a
    /// spawn card's anchor id, `None` = main. Survives back-to-main and
    /// typing so you can watch a child while composing; a dangling id
    /// renders main.
    pub selected_agent: Option<String>,
    pub agent_scroll: Scroll,
    pub agent_viewport: crate::scroll::Viewport,
    /// The highlighted agent-band row (0043 D3); `None` = disengaged. Id-based
    /// so a row settling above it never shifts the highlight onto another agent.
    pub band_cursor: Option<BandRow>,
}

impl State {
    pub fn new(vim_mode: bool, model: String) -> Self {
        State {
            phase: Phase::Idle,
            work_ticks: 0,
            transcript: Vec::new(),
            changed_from: 0,
            scroll: Scroll::Follow,
            viewport: crate::scroll::Viewport::default(),
            editor: Editor::new(vim_mode),
            vim_mode,
            shift_enter: false,
            model,
            usage_line: None,
            flag_count: 0,
            session_usage: SessionUsage::default(),
            help_open: false,
            theme_picker: None,
            theme_name: "tokyo-night".into(),
            modal_scroll: 0,
            modal_rows: 0,
            bell_on_ask: false,
            queued_submit: false,
            interrupt_sent: false,
            detached_turns: 0,
            modals: VecDeque::new(),
            now_ms: 0,
            last_key_ms: 0,
            quit_armed_ms: None,
            draft_cleared: false,
            front_armed: false,
            plan_focus: false,
            pending_auto_rules: std::collections::HashMap::new(),
            session_name: None,
            session_title: None,
            session_branch: None,
            session_root: None,
            shell_running: None,
            held_prompt: None,
            held_count: 0,
            session_color: None,
            session_id: None,
            aside_pending: None,
            mode: "ask".into(),
            plan: false,
            effort: None,
            default_effort: None,
            budget: None,
            effort_schedule: None,
            context_window: DEFAULT_CONTEXT_WINDOW,
            stream_idle_secs: None,
            live_context: None,
            open_context: None,
            stream_mark: 0,
            skills: Vec::new(),
            workflows: Vec::new(),
            skill_roster: Vec::new(),
            workflow_roster: Vec::new(),
            pending_skill: None,
            density: hotl_theme::Density::default(),
            measure: 110,
            todos: Vec::new(),
            goal: None,
            memory_mode: None,
            jobs_running: 0,
            goal_ticks: 0,
            last_tick_drew: false,
            goal_turns: 0,
            goal_last_reason: None,
            goal_evidence: Vec::new(),
            goal_usage: SessionUsage::default(),
            goal_stalled: false,
            goal_evaluating: false,
            goal_resolved: None,
            goal_resolving: None,
            commands: complete::builtins(),
            completion: None,
            dismissed: false,
            thinking_expanded: false,
            tools_expanded: false,
            since_frame: 0,
            tool_input: None,
            retry: None,
            compacting: false,
            attachments: Vec::new(),
            selection: None,
            copy_notice: None,
            selected_agent: None,
            agent_scroll: Scroll::Follow,
            agent_viewport: crate::scroll::Viewport::default(),
            band_cursor: None,
        }
    }

    pub fn waiting(&self) -> bool {
        !self.modals.is_empty()
    }

    pub fn card_held(&self) -> bool {
        let Some(front) = self.modals.front() else {
            return false;
        };
        !self.front_armed
            && self.now_ms < front.shown_ms().max(self.last_key_ms) + crate::modal::ASK_QUIET_MS
    }

    pub fn wants_tick(&self) -> bool {
        is_working(&self.phase)
            || self.shell_running.is_some()
            || self.aside_pending.is_some()
            || self.transcript.iter().rev().any(|i| {
                matches!(i, TranscriptItem::Tool { name, children, .. }
                    if is_agent_card(name) && has_live_child(children))
            })
    }

    pub fn tick_draws(&self) -> bool {
        self.last_tick_drew
    }

    /// The agent band's spawn rows (0043 D1), transcript order: running while
    /// the turn is live, a background child still working (0072 D12), plus
    /// the shown and the highlighted spawn, pinned until left.
    pub fn band_spawns(&self) -> Vec<&TranscriptItem> {
        self.transcript
            .iter()
            .filter(|i| self.in_band_unpinned(i) || self.pinned_in_band(i))
            .collect()
    }

    fn in_band_unpinned(&self, item: &TranscriptItem) -> bool {
        let live = self.phase != Phase::Idle;
        matches!(item, TranscriptItem::Tool { name, status, children, .. }
            if is_agent_card(name)
                && ((live && matches!(status, ToolStatus::Running | ToolStatus::AutoAllowed { .. }))
                    || has_live_child(children)))
    }

    fn pinned_in_band(&self, item: &TranscriptItem) -> bool {
        matches!(item, TranscriptItem::Tool { id, name, .. }
            if is_agent_card(name)
                && (self.selected_agent.as_deref() == Some(id.as_str())
                    || matches!(&self.band_cursor, Some(BandRow::Spawn(c)) if c == id)))
    }

    fn edit_last_where(
        &mut self,
        found: impl Fn(&TranscriptItem) -> bool,
    ) -> Option<&mut TranscriptItem> {
        let i = self.transcript.iter().rposition(found)?;
        self.changed_from = self.changed_from.min(i);
        self.transcript.get_mut(i)
    }

    fn last_item_edited(&mut self) {
        self.changed_from = self
            .changed_from
            .min(self.transcript.len().saturating_sub(1));
    }

    fn edit_each(&mut self, mut edit: impl FnMut(&mut TranscriptItem) -> bool) {
        for (i, item) in self.transcript.iter_mut().enumerate() {
            if edit(item) {
                self.changed_from = self.changed_from.min(i);
            }
        }
    }

    /// Seed the loadable-skill roster and the completion table from it.
    ///
    /// One path for both the open handshake and `/reload`, so `skills` (what
    /// `/<name>` dispatch resolves against) and `commands` (what the popup
    /// offers) can never disagree about which skills exist.
    pub fn set_skills(&mut self, skills: Vec<(String, String)>) {
        self.skills = skills.iter().map(|(name, _)| name.clone()).collect();
        self.skill_roster = skills;
        self.rebuild_commands();
    }

    /// The saved-workflow roster (0044), same contract as `set_skills`. A
    /// recipe named like a built-in or a skill is hidden from completion —
    /// dispatch precedence (builtin > skill > workflow) would never reach it.
    pub fn set_workflows(&mut self, workflows: Vec<(String, String)>) {
        self.workflows = workflows.iter().map(|(name, _)| name.clone()).collect();
        self.workflow_roster = workflows;
        self.rebuild_commands();
    }

    fn rebuild_commands(&mut self) {
        self.commands = complete::builtins();
        let row = |(name, description): &(String, String)| complete::Command {
            name: name.clone(),
            description: description.clone(),
            builtin: false,
        };
        self.commands.extend(self.skill_roster.iter().map(row));
        let shadowed: Vec<String> = self.commands.iter().map(|c| c.name.clone()).collect();
        self.commands.extend(
            self.workflow_roster
                .iter()
                .filter(|(name, _)| !shadowed.contains(name))
                .map(row),
        );
    }

    #[cfg(test)]
    pub(crate) fn test_default() -> Self {
        State::new(true, "test-model".into())
    }
}

#[derive(Debug, PartialEq)]
pub enum Msg {
    ShellDone {
        output: String,
        end: hotl_tools::user_shell::ShellEnd,
    },
    /// The `update` object from a `session/update` notification.
    Update(Value),
    PermissionRequest {
        req_id: u64,
        summary: String,
        protected_why: Option<String>,
        /// The proposed change, when the server sent one — empty for every
        /// ask until the engine's ask carries tool input (RQ-2).
        diff: Vec<DiffLine>,
        shell: Option<crate::modal::ShellAsk>,
        session_grant: Option<String>,
    },
    QuestionRequest {
        req_id: u64,
        question: Question,
    },
    EgressRequest {
        req_id: u64,
        host: String,
    },
    PromptResult {
        outcome_kind: String,
        outcome_text: Option<String>,
        usage: Value,
        /// Local `HH:MM`, stamped by the runtime (0061 T9). `None` off unix
        /// and in tests, where the summary simply omits the clock.
        finished_at: Option<String>,
    },
    /// The server refused a steer — image validation, most often. The
    /// transcript's pinned "queued" chip must not outlive this.
    SteerRejected {
        why: String,
    },
    /// `session/set_model`'s ack (0067): `Ok` carries `applied`, `model` and
    /// `warnings`; `Err` the resolver's or the engine's refusal.
    ModelAck {
        result: Result<serde_json::Value, String>,
    },
    /// `_hotl/session/remember`'s ack (0069): `Ok` is silent (the `memory_changed`
    /// frame carries the notice); `Err` is the refusal text.
    RememberAck {
        result: Result<(), String>,
    },
    ShellNoteRejected {
        why: String,
    },
    RequestRefused {
        method: String,
        why: String,
    },
    Key(KeyEvent),
    /// Bracketed-paste payload. Literal text, never keys — see `Msg::Key`.
    /// A multi-line paste used to arrive as one `Enter` per line and submit
    /// one turn per line.
    Paste(String),
    /// Transcript scroll from a key or the mouse wheel. Vim's `j`/`k` reach
    /// the same `scroll::apply` via `EditorEvent::Scroll*`.
    Scroll(crate::scroll::Intent),
    Tick,
    /// `$EDITOR` result; `None` = unchanged/aborted.
    /// `Ok(None)` = unchanged or aborted; `Err` = the editor never ran, which
    /// is a different thing and has to be said out loud rather than look like
    /// a no-op.
    EditorDone(Result<Option<String>, String>),
    /// Left button pressed: anchor a new selection at this cell.
    SelectStart {
        col: u16,
        row: u16,
    },
    /// Left button dragged: move the selection head. One per cell crossed.
    SelectExtend {
        col: u16,
        row: u16,
    },
    /// Left button released: copy, unless the drag never left its anchor.
    SelectEnd,
    /// The runtime finished a copy and reports how much reached the clipboard.
    /// `0` means the region held nothing worth copying.
    Copied {
        lines: usize,
    },
    /// The runtime re-read the client-side half of `config.toml`
    /// (`Cmd::ReloadSettings`). Theme, mouse and copy-on-select live in the
    /// runtime's own locals; these three live in `State`.
    SettingsReloaded {
        vim_mode: bool,
        bell_on_ask: bool,
        density: hotl_theme::Density,
        measure: usize,
        warnings: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePicker {
    pub cursor: usize,
    pub original: String,
    pub first_run: bool,
}

impl ThemePicker {
    pub fn open(original: &str, first_run: bool) -> Self {
        let cursor = hotl_theme::PRESETS
            .iter()
            .position(|name| *name == original)
            .unwrap_or(0);
        Self {
            cursor,
            original: original.to_string(),
            first_run,
        }
    }

    pub fn highlighted(&self) -> &'static str {
        hotl_theme::PRESETS[self.cursor]
    }
}

fn theme_picker_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    let Some(picker) = state.theme_picker.as_mut() else {
        return Vec::new();
    };
    let count = hotl_theme::PRESETS.len();
    let moved = match key.code {
        KeyCode::Down | KeyCode::Char('j') => Some((picker.cursor + 1) % count),
        KeyCode::Up | KeyCode::Char('k') => Some((picker.cursor + count - 1) % count),
        KeyCode::Char(c @ '1'..='9') => {
            let n = c as usize - '1' as usize;
            (n < count).then_some(n)
        }
        _ => None,
    };
    if let Some(cursor) = moved {
        picker.cursor = cursor;
        return vec![Cmd::PreviewTheme(picker.highlighted().to_string())];
    }
    match key.code {
        KeyCode::Enter => {
            let name = picker.highlighted().to_string();
            state.theme_picker = None;
            vec![Cmd::SetTheme(name)]
        }
        KeyCode::Esc => {
            let picker = state.theme_picker.take().expect("picker is open");
            let mut cmds = vec![Cmd::PreviewTheme(picker.original.clone())];
            if picker.first_run {
                cmds.push(Cmd::SetTheme(picker.original));
            }
            cmds
        }
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    PreviewTheme(String),
    SetTheme(String),
    /// The wire-bound draft: paste tokens already expanded, `[Image #N]`
    /// tokens inline, image paths riding with `data: None` until the
    /// runtime seam reads and encodes the files.
    SendPrompt(paste::PromptPayload),
    SendSteer(paste::PromptPayload),
    RunShell {
        command: String,
        cwd: std::path::PathBuf,
    },
    CancelShell,
    ShellNote {
        command: String,
        output: String,
        exit_code: Option<i32>,
        end: &'static str,
    },
    /// Send `_hotl/session/rename` (fire-and-forget; the ack is noise).
    Rename(String),
    /// Send `session/set_mode` (fire-and-forget; the ack is noise). Payload
    /// is the mode name (`"ask" | "bypass" | "dontask"`) — already validated
    /// by `slash_command` before this is emitted.
    SetMode(String),
    /// Send `session/set_plan` (fire-and-forget). The other permission axis.
    SetPlan(bool),
    /// Send `session/set_effort` (fire-and-forget). `None` = back to the
    /// provider's default, sent as the wire word `"default"`.
    SetEffort(Option<String>),
    /// Send `session/set_model` (0067). Not optimistic: the engine's
    /// `model_changed` event is the only thing that moves the strip; the ack
    /// comes back as `Msg::ModelAck` (queued, warnings, or the error).
    SetModel(String),
    /// Send `_hotl/session/set_goal` (fire-and-forget; the ack is noise — the
    /// engine's `goal_changed` broadcast is what corrects the optimism).
    /// `None` clears.
    SetGoal(Option<String>),
    /// Send `_hotl/session/remember` (0069): `None` asks for the report, `Some`
    /// proposes a note. The ack comes back as `Msg::RememberAck`; the confirm
    /// arrives as an ordinary `Msg::PermissionRequest`.
    Remember(Option<String>),
    /// Send `_hotl/session/aside` (0071 T5); the answer comes back as
    /// `aside_result`.
    Aside(String),
    /// Send `_hotl/session/fold` (fire-and-forget; the ack is noise — the engine's
    /// `compacting`/`compacted`/`fold_skipped` frames are the outcome). The
    /// payload is the already-normalized focus (0066).
    Fold(Option<String>),
    /// Tell the terminal what the program is doing (OSC 7501, 0071 T6).
    /// Emitted beside every `SetTitle`; the runtime dedupes and gates it.
    ProgramStatus(crate::program_status::ProgramStatus),
    Cancel,
    ReplyPermission {
        req_id: u64,
        allow: bool,
        /// Plan 0022: approved *and* the credential read-deny lifted for this
        /// one command. Only ever set from the `s` key on a bash ask.
        secret_reads: bool,
        message: Option<String>,
    },
    ReplyPermissionForSession {
        req_id: u64,
    },
    /// Answer an `elicitation/create` question. Exactly one of `selected`
    /// (a single label — v1 is single-select even when `multi` was set) or
    /// `free_text` is populated.
    /// Answer a network `session/request_permission`. Two answers only, both scoped to
    /// this session: hotl does not write `config.toml`, so a permanent grant
    /// stays a deliberate edit (plan 0026 decision 9).
    ReplyEgress {
        req_id: u64,
        allow: bool,
    },
    ReplyQuestion {
        req_id: u64,
        selected: Vec<String>,
        free_text: Option<String>,
    },
    /// Send `_hotl/session/reload_config` (fire-and-forget; the reply is
    /// `config_reloaded`, which is what the client actually acts on).
    ReloadConfig,
    /// Send `_hotl/session/context` (fire-and-forget; the reply is the
    /// `context_report`, which is what the client acts on).
    RequestContext,
    /// Send `_hotl/session/workflows` (0044; same fire-and-forget shape — the
    /// reply is the `workflows_report`).
    RequestWorkflows,
    /// Send `_hotl/session/jobs` (0064); the report comes back as `jobs_report`.
    RequestJobs,
    /// Send `_hotl/session/jobs/stop` for one job id (0064); the `job_done` frame
    /// is the outcome.
    StopJob(String),
    /// Send `_hotl/session/children` (0072); the report comes back as
    /// `children_report`.
    RequestChildren,
    /// Send `_hotl/session/children/stop` for one sub-agent id (0072); its `agent`
    /// done frame is the outcome.
    StopChild(String),
    RequestPermissions,
    ForgetPermission(String),
    /// Re-read the client-side half of `config.toml` — theme, density, vim
    /// mode, mouse. The runtime owns this one: `hotl-tui` never touches the
    /// filesystem.
    ReloadSettings,
    SetColor(Option<String>),
    /// `/resume [arg]`: switch this console to another saved session. The
    /// runtime owns it — the listing and the lookup read the sessions dir.
    Resume(String),
    OpenEditor(String),
    SetTitle(String),
    /// Append a submitted prompt to the on-disk history file (the runtime
    /// owns the file; the core just names what to persist).
    AppendHistory(String),
    /// Copy this screen region to the clipboard. The core names the region;
    /// the runtime resolves it against the rendered buffer and writes OSC 52,
    /// then reports back as `Msg::Copied`.
    CopySelection(select::Selection),
    CopyText(String),
    Bell,
    Wake {
        after_ms: u64,
    },
    Quit,
}

/// Terminal-tab title: `hotl` / `hotl · <name>`, plus a state suffix.
/// The terminal's two views of the session at once: the title string and
/// the OSC 7501 status the phase means (0071 T6).
fn title_cmds(state: &State, suffix: &str) -> Vec<Cmd> {
    vec![
        Cmd::SetTitle(title(state, suffix)),
        Cmd::ProgramStatus(crate::program_status::ProgramStatus::for_state(state)),
    ]
}

/// The idle title for a session the runtime just opened in place (`/resume`).
pub fn opened_cmds(state: &State) -> Vec<Cmd> {
    title_cmds(state, "")
}

fn title(state: &State, suffix: &str) -> String {
    // The branch (0065) sits between the name and the phase: `hotl watch`
    // reads the prefix and the suffix and parses the branch from between.
    let branch = state
        .session_branch
        .as_deref()
        .map(|b| format!(" ⎇ {b}"))
        .unwrap_or_default();
    let color = state
        .session_color
        .as_deref()
        .map(|c| format!(" ● {c}"))
        .unwrap_or_default();
    match state.session_name.as_ref().or(state.session_title.as_ref()) {
        Some(n) => format!("hotl · {n}{color}{branch}{suffix}"),
        None => format!("hotl{color}{branch}{suffix}"),
    }
}

/// Did this message come off the wire? Anything that did is proof the engine
/// is alive, whatever it said (0061 T19).
fn from_wire(msg: &Msg) -> bool {
    matches!(
        msg,
        Msg::Update(_)
            | Msg::PermissionRequest { .. }
            | Msg::QuestionRequest { .. }
            | Msg::EgressRequest { .. }
            | Msg::PromptResult { .. }
            | Msg::SteerRejected { .. }
            | Msg::ModelAck { .. }
            | Msg::RememberAck { .. }
            | Msg::ShellNoteRejected { .. }
            | Msg::RequestRefused { .. }
    )
}

pub fn update(state: &mut State, msg: Msg) -> Vec<Cmd> {
    let was_waiting = state.waiting();
    let mut cmds = apply_msg(state, msg);
    if state.bell_on_ask && !was_waiting && state.waiting() {
        cmds.push(Cmd::Bell);
    }
    cmds
}

fn apply_msg(state: &mut State, msg: Msg) -> Vec<Cmd> {
    if from_wire(&msg) {
        state.since_frame = 0;
    }
    // A selection is a region of the *screen*, so any deliberate user action
    // retires it — but not the two message kinds that arrive on their own
    // schedule. Excluding `Update` is what lets a drag work mid-turn, and it
    // is safe to exclude: the highlight is painted at fixed cells and the copy
    // scrapes the live buffer, so the two agree even as text moves underneath.
    //
    // INVARIANT: a live drag survives arriving stream tokens. Enforced by
    // `streaming_updates_do_not_clear_a_live_drag`.
    if !matches!(
        &msg,
        Msg::SelectStart { .. }
            | Msg::SelectExtend { .. }
            | Msg::SelectEnd
            | Msg::Copied { .. }
            | Msg::Tick
            | Msg::Update(_)
    ) {
        state.selection = None;
        state.copy_notice = None;
    }
    // A detached turn (second Esc) is dead to the UI but alive on the wire
    // until its prompt result arrives. The wire is FIFO, so everything it
    // emits lands before that result: absorb it all here — except durable
    // session state — so nothing a dead turn says can reclaim the phase the
    // user took back. Its asks go unanswered on purpose: their reply channels
    // die with the cancelled turn and the server prunes them.
    if state.detached_turns > 0 {
        match &msg {
            Msg::Update(v) => {
                let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
                // The reload pair joins the durable-state exceptions: a
                // `/reload` issued after an esc-esc detach replaces the session
                // outright, and swallowing that would leave the badge, the
                // model and the skill roster describing an engine that is gone.
                if !matches!(
                    kind,
                    "mode_changed"
                        | "effort_changed"
                        | "config_options"
                        | "todos_changed"
                        | "goal_changed"
                        | "goal_verdict"
                        // A confirmed memory write and a report are the
                        // owner's own doing, not the dead turn's.
                        | "memory_changed"
                        | "memory_report"
                        // A job runs on past the dead turn; its frames are
                        // session state, not the turn's.
                        | "job_started"
                        | "job_done"
                        | "jobs_report"
                        // A background sub-agent too (0072 D6).
                        | "children_report"
                        | "permissions_report"
                        | "permissions_forgot"
                        // A plan presented while detached must be on screen
                        // when you come back: it is waiting on you.
                        | "plan_presented"
                        | "config_reloaded"
                        | "config_reload_failed"
                ) {
                    return Vec::new();
                }
            }
            Msg::PermissionRequest { .. }
            | Msg::QuestionRequest { .. }
            | Msg::EgressRequest { .. } => return Vec::new(),
            Msg::PromptResult { usage, .. } => {
                state.detached_turns -= 1;
                state.session_usage.add(usage);
                return Vec::new();
            }
            _ => {}
        }
    }
    match msg {
        Msg::Update(v) => on_update(state, &v),
        Msg::PermissionRequest {
            req_id,
            summary,
            protected_why,
            diff,
            shell,
            session_grant,
        } => {
            let turn_bound = state.phase != Phase::Idle;
            push_modal(
                state,
                Modal::Ask(AskModal {
                    req_id,
                    summary,
                    protected_why,
                    input: String::new(),
                    denying: false,
                    diff_open: false,
                    diff,
                    shell,
                    session_grant,
                    turn_bound,
                    shown_ms: 0,
                }),
            )
        }
        Msg::QuestionRequest { req_id, question } => {
            let turn_bound = state.phase != Phase::Idle;
            push_modal(
                state,
                Modal::Question(QuestionModal {
                    req_id,
                    header: question.header,
                    prompt: question.prompt,
                    options: question.options,
                    input: String::new(),
                    selected: 0,
                    turn_bound,
                    shown_ms: 0,
                }),
            )
        }
        Msg::EgressRequest { req_id, host } => {
            let turn_bound = state.phase != Phase::Idle;
            push_modal(
                state,
                Modal::Egress(EgressModal {
                    req_id,
                    host,
                    turn_bound,
                    shown_ms: 0,
                }),
            )
        }
        Msg::PromptResult {
            outcome_kind,
            outcome_text,
            usage,
            finished_at,
        } => on_prompt_result(state, &outcome_kind, outcome_text, &usage, finished_at),
        Msg::ShellNoteRejected { why } => {
            notice(
                state,
                format!("couldn't share the ! output with the model: {why}"),
            );
            Vec::new()
        }
        Msg::RequestRefused { method, why } => {
            notice(state, format!("`{method}` was refused: {why}"));
            Vec::new()
        }
        Msg::RememberAck { result } => {
            if let Err(e) = result {
                notice(state, e);
            }
            Vec::new()
        }
        Msg::ModelAck { result } => {
            match result {
                Ok(v) => {
                    let model = v.get("model").and_then(Value::as_str).unwrap_or("?");
                    if v.get("applied").and_then(Value::as_bool) == Some(false) {
                        notice(
                            state,
                            format!("model → {model} queued for the turn boundary"),
                        );
                    }
                    for w in v
                        .get("warnings")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        notice(state, w.to_string());
                    }
                }
                Err(e) => notice(state, e),
            }
            Vec::new()
        }
        Msg::SteerRejected { why } => {
            clear_newest_queued_steer(state);
            notice(state, format!("steer rejected: {why}"));
            Vec::new()
        }
        Msg::Key(key) => {
            let cmds = on_key(state, key);
            state.last_key_ms = state.now_ms;
            cmds
        }
        Msg::Paste(text) => match focus(state) {
            Focus::ThemePicker | Focus::Help => Vec::new(),
            Focus::Modal if state.card_held() => Vec::new(),
            Focus::PlanCard => {
                state.plan_focus = false;
                Vec::new()
            }
            Focus::Modal => {
                paste_into_modal(state, &text);
                Vec::new()
            }
            _ => paste_into_draft(state, text),
        },
        Msg::Scroll(intent) => {
            match focus(state) {
                Focus::Modal | Focus::Help => modal_wheel(state, intent),
                _ => scroll_route(state, intent),
            }
            Vec::new()
        }
        Msg::Tick => {
            on_tick(state);
            Vec::new()
        }
        Msg::ShellDone { output, end } => shell_done(state, output, end),
        Msg::EditorDone(content) => {
            match content {
                Ok(Some(text)) => {
                    state.editor.set_text(text.trim_end_matches('\n'));
                    refresh(state);
                }
                Ok(None) => {}
                Err(why) => notice(state, why),
            }
            Vec::new()
        }
        Msg::SelectStart { col, row } => {
            state.selection = Some(select::Selection::new(col, row));
            state.copy_notice = None;
            Vec::new()
        }
        Msg::SelectExtend { col, row } => {
            if let Some(sel) = &mut state.selection {
                sel.head = (col, row);
            }
            Vec::new()
        }
        // The highlight deliberately stays up after the copy — it is the only
        // confirmation of *what* was copied. The clearing rule above retires it
        // on the next action.
        Msg::SelectEnd => match state.selection {
            Some(sel) if !sel.is_empty() => vec![Cmd::CopySelection(sel)],
            _ => {
                state.selection = None;
                Vec::new()
            }
        },
        Msg::Copied { lines } => {
            state.copy_notice = (lines > 0).then_some(lines);
            Vec::new()
        }
        // The runtime already applied the settings it owns (theme, mouse,
        // copy-on-select); these two live here. `vim_mode` also has to reach
        // the editor, which holds its own copy.
        Msg::SettingsReloaded {
            vim_mode,
            bell_on_ask,
            density,
            measure,
            warnings,
        } => {
            state.vim_mode = vim_mode;
            state.bell_on_ask = bell_on_ask;
            state.editor.set_vim_mode(vim_mode);
            state.density = density;
            state.measure = measure;
            for w in warnings {
                notice(state, w);
            }
            Vec::new()
        }
    }
}

fn paste_into_draft(state: &mut State, text: String) -> Vec<Cmd> {
    // A dropped image path or a 3+-line paste compacts to a token;
    // the content parks in the side table until submit. Numbering is
    // per-kind and per-draft. Everything else inserts literally —
    // `insert_text`'s never-submits invariant carries over either
    // way (tokens contain no newline).
    match paste::classify(&text) {
        paste::PasteKind::Image { path, media_type } => {
            let n = 1 + state
                .attachments
                .iter()
                .filter(|a| matches!(a, paste::Attachment::Image { .. }))
                .count();
            state.editor.insert_text(&paste::image_marker(n));
            state
                .attachments
                .push(paste::Attachment::Image { path, media_type });
        }
        paste::PasteKind::Text { text, lines } => {
            let n = 1 + state
                .attachments
                .iter()
                .filter(|a| matches!(a, paste::Attachment::Paste { .. }))
                .count();
            state.editor.insert_text(&paste::paste_marker(n, lines));
            state
                .attachments
                .push(paste::Attachment::Paste { text, lines });
        }
        paste::PasteKind::Literal => state.editor.insert_text(&text),
    }
    // INVARIANT: the editor's live-token set matches `State.attachments`.
    // Enforced by `backspace_swallows_a_token_only_while_its_attachment_lives`.
    state
        .editor
        .set_live_tokens(paste::live_tokens(&state.attachments));
    refresh(state);
    Vec::new()
}

/// A card's merge identity (0039 D3): the first ` · `-separated summary
/// segment — for `read`, the (already elided) path with the page details
/// stripped. Deterministic: both sides of the comparison are post-elision.
fn merge_key(summary: &str) -> &str {
    summary.split(" · ").next().unwrap_or(summary)
}

fn on_update(state: &mut State, v: &Value) -> Vec<Cmd> {
    let text_of = |key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
    // `retrying` is excluded: it is the frame that *reads* the mark, and the
    // re-sample it announces resumes from the same place.
    if !matches!(kind, "text_delta" | "thinking_delta" | "retrying") {
        state.stream_mark = open_assistant_len(state);
    }
    match kind {
        "text_delta" => {
            state.tool_input = None;
            append_assistant(state, &text_of("text"));
            state.retry = None;
            enter_streaming(state);
        }
        "tool_start" => {
            state.tool_input = None;
            state.retry = None;
            let id = text_of("id");
            let status = match state.pending_auto_rules.remove(&id) {
                Some(rule) => ToolStatus::AutoAllowed { rule },
                None => ToolStatus::Running,
            };
            let name = text_of("name");
            // A queued card promotes in place (0061 T24), never at the tail:
            // it is the same call, and moving it would reorder the transcript
            // around whatever landed while it waited. A promoted card does not
            // merge — a queued run of same-key reads is N cards, not `×N`.
            if let Some(TranscriptItem::Tool {
                status: prev,
                ticks,
                ..
            }) = state.edit_last_where(|i| {
                matches!(i, TranscriptItem::Tool { id: card, status, .. }
                    if *card == id && matches!(status, ToolStatus::Queued { .. }))
            }) {
                *prev = status;
                *ticks = 0;
                state.phase = Phase::Tool { name, ticks: 0 };
                return Vec::new();
            }
            let summary = text_of("summary");
            // 0039 D3: a consecutive same-key call absorbs into the previous
            // card instead of stacking an identical row — adjacency alone
            // enforces the turn boundary. The running flavor becomes the
            // newest start's (two different auto-allow rules on one merged
            // card show the newest — cosmetic, D4). Ticks keep accumulating:
            // on_tick ticks any Running card in the turn.
            let key = merge_key(&summary);
            if let Some(TranscriptItem::Tool {
                name: prev_name,
                summary: prev_summary,
                status: prev_status,
                calls,
                children,
                ..
            }) = state.transcript.last_mut()
            {
                // Never into/out of an agent card, a card with children, or a
                // settled failure (a retry after failure starts fresh — D3).
                if *prev_name == name
                    && !is_agent_card(&name)
                    && children.is_empty()
                    && merge_key(prev_summary) == key
                    && !matches!(prev_status, ToolStatus::Failed | ToolStatus::Denied)
                {
                    calls.push(ToolCall {
                        id,
                        ok: None,
                        lines: None,
                        bytes: None,
                    });
                    *prev_summary = key.to_string();
                    *prev_status = status;
                    state.last_item_edited();
                    state.phase = Phase::Tool { name, ticks: 0 };
                    return Vec::new();
                }
            }
            state.transcript.push(TranscriptItem::Tool {
                id: id.clone(),
                name: name.clone(),
                summary,
                status,
                ticks: 0,
                calls: vec![ToolCall {
                    id,
                    ok: None,
                    lines: None,
                    bytes: None,
                }],
                children: Vec::new(),
                child_text: String::new(),
                progress: None,
            });
            state.phase = Phase::Tool { name, ticks: 0 };
        }
        // Settles by id, never by name (0037): with N concurrent same-name
        // calls, "the newest matching card" was whichever start happened to
        // land last — N−1 cards stranded as spinners forever. Since 0039 the
        // id lives in `calls` (a merged card holds several), and the card
        // settles only when every absorbed call has (D4: any failed → Failed).
        "tool_done" => {
            let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
            // Absent from an older peer, and absent is not zero: no counts
            // means no result row at all (0061 T1).
            let lines = v.get("lines").and_then(Value::as_u64);
            let bytes = v.get("bytes").and_then(Value::as_u64);
            let id = text_of("id");
            let mut found = false;
            if let Some(TranscriptItem::Tool {
                status,
                calls,
                progress,
                ..
            }) = state.edit_last_where(|i| {
                matches!(i, TranscriptItem::Tool { calls, .. }
                        if calls.iter().any(|c| c.id == id && c.ok.is_none()))
            }) {
                found = true;
                if let Some(call) = calls.iter_mut().find(|c| c.id == id && c.ok.is_none()) {
                    call.ok = Some(ok);
                    call.lines = lines;
                    call.bytes = bytes;
                }
                // The tail row gives way to the result row (0061 T25).
                *progress = None;
                if calls.iter().all(|c| c.ok.is_some()) {
                    *status = if calls.iter().any(|c| c.ok == Some(false)) {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Done
                    };
                }
            }
            band_tidy(state);
            if !found {
                // No card: the human answered *as* the tool (§2b Respond
                // skips execution, so no `tool_start` ever ran). The settle
                // is still worth a card — the call happened. An absorbed id
                // can never land here: its outstanding call is findable (D5).
                let id2 = id.clone();
                state.transcript.push(TranscriptItem::Tool {
                    id,
                    name: text_of("name"),
                    summary: text_of("name"),
                    status: if ok {
                        ToolStatus::Done
                    } else {
                        ToolStatus::Failed
                    },
                    ticks: 0,
                    calls: vec![ToolCall {
                        id: id2,
                        ok: Some(ok),
                        lines,
                        bytes,
                    }],
                    children: Vec::new(),
                    child_text: String::new(),
                    progress: None,
                });
            }
            settle_phase(state);
        }
        // The model is writing a tool call (0062 T3); like `tool_progress`,
        // no phase change.
        "tool_input_progress" => {
            state.tool_input = Some(ToolInputProgress {
                calls: v.get("calls").and_then(Value::as_u64).unwrap_or(0) as u32,
                bytes: v.get("bytes").and_then(Value::as_u64).unwrap_or(0),
            });
        }
        // A running tool's newest output line (0061 T25). Settles by id like
        // `tool_done`; deliberately no phase change and no `enter_streaming`
        // — it is not a `text_delta`, and the strip already follows the cards.
        "tool_progress" => {
            let id = text_of("id");
            if let Some(TranscriptItem::Tool {
                name,
                status,
                ticks,
                progress,
                ..
            }) = state.edit_last_where(|i| {
                matches!(i, TranscriptItem::Tool { calls, .. }
                    if calls.iter().any(|c| c.id == id && c.ok.is_none()))
            }) {
                // An agent card's second row is its own account of itself,
                // and a settled card is a late frame the drain raced (T12's
                // guard covers the engine side; this is belt and braces).
                if !is_agent_card(name)
                    && matches!(status, ToolStatus::Running | ToolStatus::AutoAllowed { .. })
                {
                    *progress = Some(ToolProgress {
                        tail: text_of("tail"),
                        lines: v.get("lines").and_then(Value::as_u64).unwrap_or(0),
                        bytes: v.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                        at_ticks: *ticks,
                    });
                }
            }
        }
        // Approved but waiting on the subprocess budget (0061 T24). Its own
        // card, parked without a clock, promoted in place by its `tool_start`.
        "tool_queued" => {
            state.tool_input = None;
            let id = text_of("id");
            let ahead = v.get("ahead").and_then(Value::as_u64).unwrap_or(0) as usize;
            state.transcript.push(TranscriptItem::Tool {
                id: id.clone(),
                name: text_of("name"),
                summary: text_of("summary"),
                status: ToolStatus::Queued { ahead },
                ticks: 0,
                calls: vec![ToolCall {
                    id,
                    ok: None,
                    lines: None,
                    bytes: None,
                }],
                children: Vec::new(),
                child_text: String::new(),
                progress: None,
            });
        }
        // Denied tools never get a `tool_start` (the engine returns before
        // running them) — the denial itself is the card, its one call
        // already settled.
        "tool_denied" => {
            let name = text_of("name");
            let id = text_of("id");
            state.transcript.push(TranscriptItem::Tool {
                id: id.clone(),
                name: name.clone(),
                summary: name,
                status: ToolStatus::Denied,
                ticks: 0,
                calls: vec![ToolCall {
                    id,
                    ok: Some(false),
                    lines: None,
                    bytes: None,
                }],
                children: Vec::new(),
                child_text: String::new(),
                progress: None,
            });
            settle_phase(state);
        }
        // A sub-agent's forwarded tool activity (0039): nests under its own
        // spawn card, routed by parent_id. No parent card → drop silently
        // (reattach replays no tool frames — pre-existing gap). Deliberately
        // no `enter_streaming`: child activity must not perturb the parent's
        // phase.
        "child_tool" => {
            let parent_id = text_of("parent_id");
            let mut finished: Option<(String, String, bool)> = None;
            if let Some(TranscriptItem::Tool {
                ticks,
                children,
                status,
                ..
            }) = state.edit_last_where(
                |i| matches!(i, TranscriptItem::Tool { id, .. } if *id == parent_id),
            ) {
                let card_running =
                    matches!(status, ToolStatus::Running | ToolStatus::AutoAllowed { .. });
                let id = text_of("id");
                match v.get("ok").and_then(Value::as_bool) {
                    None => children.push(ChildCall {
                        id,
                        name: text_of("name"),
                        summary: text_of("summary"),
                        ok: None,
                        started_at: *ticks,
                        settled_at: None,
                        tokens: None,
                    }),
                    Some(ok) => {
                        let tokens = v.get("tokens").and_then(Value::as_u64);
                        if let Some(c) = children
                            .iter_mut()
                            .rev()
                            .find(|c| c.id == id && c.ok.is_none())
                        {
                            c.ok = Some(ok);
                            c.settled_at = Some(*ticks);
                            c.tokens = tokens;
                            // A background child's end (0072 D12): its card
                            // settled long ago, so the row leaving the band
                            // is not enough — say so.
                            if c.name == "agent" && !card_running {
                                finished = Some((id.clone(), c.summary.clone(), ok));
                            }
                        } else {
                            // Settled in one frame — a denied child never
                            // got a start.
                            children.push(ChildCall {
                                id,
                                name: text_of("name"),
                                summary: text_of("summary"),
                                ok: Some(ok),
                                started_at: *ticks,
                                settled_at: Some(*ticks),
                                tokens,
                            });
                        }
                    }
                }
            }
            if let Some((id, summary, ok)) = finished {
                notice(
                    state,
                    format!(
                        "sub-agent {id} finished · {} · {summary}",
                        if ok { "completed" } else { "failed" }
                    ),
                );
            }
        }
        // A child's own words (0058 T2): appended to its spawn card's tail
        // for the drill-in. Like `child_tool`, no `enter_streaming` — child
        // prose must not perturb the parent's phase — and no parent card
        // means drop.
        "child_text" => {
            let parent_id = text_of("parent_id");
            if let Some(TranscriptItem::Tool { child_text, .. }) = state
                .transcript
                .iter_mut()
                .rev()
                .find(|i| matches!(i, TranscriptItem::Tool { id, .. } if *id == parent_id))
            {
                child_text.push_str(&text_of("text"));
                // One count and an in-place drain, not two counts and a rebuild.
                let over = child_text.chars().count().saturating_sub(CHILD_TEXT_CAP);
                if over > 0 {
                    let cut = child_text
                        .char_indices()
                        .nth(over)
                        .map(|(i, _)| i)
                        .unwrap_or(child_text.len());
                    child_text.drain(..cut);
                }
            }
        }
        // T3-15: thinking is billed on every turn and used to be dropped on
        // the floor (`_ => {}`). Deltas accumulate into one item so a burst
        // of reasoning is one collapsible block, not fifty.
        "thinking_delta" => {
            let delta = text_of("text");
            if !delta.is_empty() {
                match state.transcript.last_mut() {
                    Some(TranscriptItem::Thinking { text }) => {
                        text.push_str(&delta);
                        state.last_item_edited();
                    }
                    _ => state
                        .transcript
                        .push(TranscriptItem::Thinking { text: delta.into() }),
                }
                // 0061 T21: thinking is not writing. `enter_streaming` here
                // put the strip on `writing · ~0 tok` for the whole reasoning
                // pass, since `Streaming.chars` counts Assistant text only.
                // A `Tool` phase with running cards keeps the strip on the
                // cards (0049 T1b), so only `Streaming` is corrected.
                state.retry = None;
                if matches!(state.phase, Phase::Streaming { .. }) {
                    state.phase = Phase::Sampling { ticks: 0 };
                }
            }
        }
        "tool_auto_allowed" => {
            state
                .pending_auto_rules
                .insert(text_of("id"), text_of("rule"));
        }
        // The bypass floor's notification (0036): the flag *is* the ask's
        // replacement, so it rides a Notice (no new TranscriptItem kind — a
        // new kind breaks two view.rs matches at once) plus a running chip
        // the strip keeps for the whole session.
        "tool_flagged" => {
            state.flag_count += 1;
            let summary = text_of("summary");
            let why = text_of("why");
            let denied = v.get("denied").and_then(Value::as_bool).unwrap_or(false);
            notice(
                state,
                if denied {
                    format!("⚑ refused: {summary} — {why}")
                } else {
                    format!("⚑ allowed with notice: {summary} — {why}")
                },
            );
        }
        "todos_changed" => {
            state.todos = v
                .get("items")
                .cloned()
                .and_then(|items| serde_json::from_value(items).ok())
                .unwrap_or_default();
        }
        // Seed-then-correct like `mode_changed`: covers a change made on
        // another attached surface AND the engine's own clears (a met or
        // impossible verdict). A confirmation of this surface's optimistic
        // update leaves the counters alone.
        "goal_evaluating" => state.goal_evaluating = true,
        // `/btw` (0071 T5): a card, never a modal — the human may be steering
        // a live turn while the aside is in flight.
        "aside_result" => {
            state.aside_pending = None;
            if let Some(usage) = v.get("usage") {
                state.session_usage.add(usage);
            }
            state.transcript.push(TranscriptItem::Aside {
                question: text_of("question"),
                text: text_of("text").into(),
            });
        }
        "aside_failed" => {
            state.aside_pending = None;
            notice(state, format!("aside failed — {}", text_of("reason")));
        }
        // 0071 T4: the title is a label the badge shows while the session has
        // no name; the call's spend joins the totals like any other sample.
        "session_titled" => {
            if let Some(t) = v.get("title").and_then(Value::as_str) {
                state.session_title = Some(t.to_string());
            }
            if let Some(usage) = v.get("usage") {
                state.session_usage.add(usage);
            }
            if state.session_name.is_none() && state.session_title.is_some() {
                return title_cmds(state, phase_suffix(state));
            }
        }
        "shell_replay" => {
            if let Some(card) = replayed_shell_card(v) {
                state.transcript.push(card);
            }
        }
        "replay_gap" => {
            let turns = v.get("turns").and_then(Value::as_u64).unwrap_or(0);
            let id = state.session_id.as_deref().unwrap_or("<id>");
            notice(
                state,
                format!("… {turns} earlier turns not shown · hotl export {id} prints them"),
            );
        }
        "user_replay" => {
            let text = text_of("text").into();
            let item = if v.get("steer").and_then(Value::as_bool).unwrap_or(false) {
                TranscriptItem::Steer {
                    text,
                    queued: false,
                }
            } else {
                TranscriptItem::User { text }
            };
            state.transcript.push(item);
        }
        "assistant_replay" => state.transcript.push(TranscriptItem::Assistant {
            text: text_of("text").into(),
        }),
        "tool_replay" => {
            let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let id = text_of("id");
            state.transcript.push(TranscriptItem::Tool {
                id: id.clone(),
                name: text_of("name"),
                summary: text_of("summary"),
                status: if ok {
                    ToolStatus::Done
                } else {
                    ToolStatus::Failed
                },
                ticks: 0,
                calls: vec![ToolCall {
                    id,
                    ok: Some(ok),
                    lines: v.get("lines").and_then(Value::as_u64),
                    bytes: v.get("bytes").and_then(Value::as_u64),
                }],
                children: Vec::new(),
                child_text: String::new(),
                progress: None,
            });
        }
        "goal_changed" => {
            state.goal_evaluating = false;
            let goal = v.get("goal").and_then(Value::as_str).map(str::to_string);
            if goal != state.goal {
                state.goal_ticks = 0;
                state.goal_turns = 0;
                state.goal_last_reason = None;
                state.goal_evidence.clear();
                state.goal_usage = SessionUsage::default();
                state.goal_stalled = false;
                // An engine-initiated clear is a resolution whose verdict is
                // still in flight: stash what it cleared, since `goal` is
                // about to stop knowing. A local `/goal clear` already set
                // `goal` to None, so this never fires for one.
                state.goal_resolving = match (&goal, &state.goal) {
                    (None, Some(c)) => Some(c.clone()),
                    _ => None,
                };
            }
            state.goal = goal;
        }
        // Memory (0069) rides as notices too: a confirmed write, and the
        // bare `/remember` report — one line per entry, then the file.
        "memory_changed" => {
            notice(
                state,
                format!("remembered — loads next session: {}", text_of("note")),
            );
        }
        "memory_report" => {
            let entries: Vec<(String, String)> = v
                .get("entries")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|e| {
                            let s = |k: &str| {
                                e.get(k).and_then(Value::as_str).unwrap_or("").to_string()
                            };
                            (s("date"), s("note"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if entries.is_empty() {
                notice(state, "no notes yet".into());
            }
            for (date, note) in entries {
                notice(state, format!("- {date}: {note}"));
            }
            let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
            notice(
                state,
                format!(
                    "{} · {}/{} B · mode {}",
                    text_of("path"),
                    n("bytes"),
                    n("cap"),
                    text_of("mode")
                ),
            );
        }
        // The verdict rides as a Notice — no new view arms, and the reason
        // is worth keeping in the transcript. `turns` comes from the event,
        // not local state: on met/impossible the `goal_changed` clear (which
        // resets counters) lands first.
        "goal_verdict" => {
            state.goal_evaluating = false;
            let turns = v.get("turns").and_then(Value::as_u64).unwrap_or(0);
            state.goal_turns = turns;
            let reason = text_of("reason");
            let verdict = text_of("verdict");
            state.goal_last_reason = (!reason.is_empty()).then(|| reason.clone());
            state.goal_evidence = v
                .get("evidence")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            // Cumulative, evaluator included — replace, never accumulate.
            if let Some(usage) = v.get("usage") {
                state.goal_usage = SessionUsage::default();
                state.goal_usage.add(usage);
            }
            state.goal_stalled = verdict == "stalled";
            if let Some(word) = match verdict.as_str() {
                "met" => Some("achieved"),
                "impossible" => Some("impossible"),
                "error" => Some("failed"),
                _ => None,
            } {
                // The condition the clear took away, or — for a surface that
                // never saw the clear — the one still on screen.
                if let Some(condition) = state.goal_resolving.take().or_else(|| state.goal.clone())
                {
                    state.goal_resolved = Some((condition, word.into(), turns));
                }
            }
            notice(
                state,
                match verdict.as_str() {
                    "not_yet" => format!("◎ goal check (turn {turns}): not yet — {reason}"),
                    "met" => format!("◎ goal achieved after {turns} turn(s) — {reason}"),
                    "impossible" => {
                        format!("◎ goal impossible after {turns} turn(s) — {reason}")
                    }
                    // The goal stays set here: only `goal_changed` clears it.
                    "stalled" => format!(
                        "◎ goal paused after {turns} turn(s) without a tool call — it stays \
                         set; your next prompt re-arms it"
                    ),
                    "error" => format!(
                        "◎ goal cleared after an unrecoverable error — {reason}; run /goal \
                         again to continue"
                    ),
                    _ => "◎ goal check failed — no verdict; the goal stays active".into(),
                },
            );
        }
        "retrying" => {
            let attempt = v.get("attempt").and_then(Value::as_u64).unwrap_or(0);
            // The re-sample regenerates from the mark, so anything rendered
            // since is about to be said again (0050 T3).
            if v.get("discarded_partial").and_then(Value::as_bool) == Some(true) {
                truncate_open_assistant(state);
            }
            // The request id is what a support ticket wants.
            let id = match v.get("request_id").and_then(Value::as_str) {
                Some(id) => format!(" · request-id {id}"),
                None => String::new(),
            };
            notice(
                state,
                format!("retrying (attempt {attempt}) — {}{id}", text_of("reason")),
            );
            // The countdown the strip runs (0061 T22): the phase kept
            // animating its old text through the whole backoff, which read as
            // work in progress when nothing at all was computing.
            let reason = text_of("reason");
            state.retry = Some(Retry {
                attempt,
                max: v.get("max").and_then(Value::as_u64),
                status: match v.get("status").and_then(Value::as_u64) {
                    Some(code) => format!("HTTP {code}"),
                    None => reason.chars().take(24).collect(),
                },
                delay_ticks: v
                    .get("delay_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| ms * crate::anim::TICK_HZ / 1000),
                ticks: 0,
            });
        }
        "fallback_model" => {
            state.model = text_of("model");
            notice(state, format!("model fallback → {}", state.model));
        }
        // `/model` applied (0067): server-driven like `fallback_model`. The
        // frame carries the new window so the ctx chip divides by what the
        // engine uses, and the cache cost the next turn pays.
        "context_used" => {
            if let Some(used) = v.get("used").and_then(Value::as_u64).filter(|n| *n > 0) {
                state.live_context = Some(used);
            }
        }
        "model_changed" => {
            state.model = text_of("model");
            if let Some(w) = v.get("context_window").and_then(Value::as_u64) {
                if w > 0 {
                    state.context_window = w;
                }
            }
            let rebuild = v.get("context_tokens").and_then(Value::as_u64).unwrap_or(0);
            notice(
                state,
                format!(
                    "model → {} · prefix cache cold: ~{} tok rebuild on the next turn",
                    state.model,
                    tok(rebuild)
                ),
            );
            return title_cmds(state, phase_suffix(state));
        }
        // Server-side truth, not a client guess: the badge showed "ask" while
        // the shipped default ran "bypass" (evaluation §5.7). Optimistic
        // /mode updates are corrected here when the engine coerces them
        // (a security-enforced build forces Bypass→Ask).
        // INVARIANT: `state.mode` is what the engine enforces, never what the
        // user asked for. Enforced by `mode_changed_updates_the_badge_state`.
        "mode_changed" => state.mode = text_of("mode"),
        // The other axis. No coercion exists for it, so this only ever
        // confirms the optimistic update — or carries a change another
        // attached surface made.
        "plan_changed" => state.plan = v.get("plan").and_then(Value::as_bool).unwrap_or(false),
        "config_options" => {
            if let Some(plan) = v.get("plan").and_then(Value::as_bool) {
                state.plan = plan;
            }
            match v.get("effort").and_then(Value::as_str) {
                Some("default") => {
                    state.effort = None;
                    state.default_effort = None;
                }
                Some(level)
                    if state.effort.as_deref().or(state.default_effort.as_deref())
                        != Some(level) =>
                {
                    state.effort = Some(level.to_string());
                }
                Some(_) => {}
                None => {}
            }
        }
        // Null is meaningful here, not missing: it is "the provider's own
        // default", which is exactly what `/effort default` sets.
        "effort_changed" => {
            state.effort = v.get("effort").and_then(Value::as_str).map(str::to_string);
            if state.effort.is_none() {
                // Cleared (here or on another attached surface): the session
                // default no longer describes this session — see `set_effort`.
                state.default_effort = None;
            }
        }
        // `/reload` landed: the engine now runs a scaffold built from the
        // config on disk, and the session was re-opened onto it. Everything
        // here is server-side truth — the client re-seeds rather than guesses,
        // exactly as it does at the open handshake.
        "config_reloaded" => {
            state.model = text_of("model");
            state.mode = text_of("mode");
            state.plan = v.get("plan").and_then(Value::as_bool).unwrap_or(false);
            if let Some(w) = v
                .get("context_window")
                .and_then(Value::as_u64)
                .filter(|&w| w > 0)
            {
                state.context_window = w;
            }
            state.set_skills(crate::client::parse_skills(v));
            state.set_workflows(crate::client::parse_workflows(v));
            for w in v
                .get("warnings")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                notice(state, w.to_string());
            }
            notice(
                state,
                format!(
                    "config reloaded — model {} · mode {} · {} skill(s). \
                     [sandbox], [network] and the thread pools are process-wide — restart to change those.",
                    state.model,
                    state.mode,
                    state.skills.len()
                ),
            );
        }
        // The rebuild failed (a typo in config.toml, an unreachable provider).
        // The engine deliberately kept running the old scaffold, and saying so
        // is the whole point: a silent failure here reads as "reloaded".
        "config_reload_failed" => notice(
            state,
            format!(
                "config reload failed: {} — the previous config is still live",
                text_of("reason")
            ),
        ),
        // The answer to `/context`.
        "context_report" => push_context_report(state, v),
        "workflows_report" => push_workflows_report(state, v),
        // Jobs (0064): the chip counts, a finished job is one notice line.
        "job_started" => state.jobs_running += 1,
        "job_done" => {
            state.jobs_running = state.jobs_running.saturating_sub(1);
            let secs = v.get("secs").and_then(Value::as_u64).unwrap_or(0);
            let by = v
                .get("stopped_by")
                .and_then(Value::as_str)
                .map(|b| format!(" · stopped by {b}"))
                .unwrap_or_default();
            notice(
                state,
                format!(
                    "job {} ended · exit {} · {}{by}",
                    text_of("job"),
                    text_of("rc"),
                    crate::view::fmt_elapsed(secs)
                ),
            );
        }
        "jobs_report" => push_jobs_report(state, v),
        "permissions_report" => push_permissions_report(state, v),
        "permissions_forgot" => permissions_forgot_notice(state, v),
        // A cache keep-alive ping (0073 D6): its tokens join the totals (so
        // `cache_read` and the cost stay honest) and the warm count moves.
        "cache_warm" => {
            if let Some(u) = v.get("usage") {
                state.session_usage.add(u);
            }
            state.session_usage.warm_pings += 1;
            if let Some(c) = v.get("cost_usd").and_then(Value::as_f64) {
                *state.session_usage.warm_cost_usd.get_or_insert(0.0) += c;
            }
        }
        "children_report" => push_children_report(state, v),
        // 0056 T3. Only one plan is ever live: a second `present_plan`
        // supersedes the first, so the old card loses its keys.
        "plan_presented" => {
            state.plan_focus = false;
            state.edit_each(|item| match item {
                TranscriptItem::Plan(p) => std::mem::replace(&mut p.live, false),
                _ => false,
            });
            let steps = v
                .get("nodes")
                .and_then(Value::as_array)
                .map(|ns| ns.iter().map(plan_step).collect())
                .unwrap_or_default();
            state.transcript.push(TranscriptItem::Plan(PresentedPlan {
                summary: v
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                steps,
                path: v.get("path").and_then(Value::as_str).map(str::to_string),
                live: true,
            }));
        }
        "prompt_queued" => clear_newest_queued_steer(state),
        // The spend meter (0059 T5): the strip shows it from here on, and the
        // threshold itself is worth a line in the transcript.
        "budget_notice" => {
            let num = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            let (used, cap) = (num("used_usd"), num("cap_usd"));
            state.budget = Some((used, cap));
            let pct = v.get("pct").and_then(Value::as_u64).unwrap_or(0);
            notice(
                state,
                format!(
                    "session spend {pct}% of budget (${used:.2} of ${cap:.2}) — \
                     raise [behavior] max_cost_usd or start a new session"
                ),
            );
        }
        "compacting" => state.compacting = true,
        "compacted" => {
            state.compacting = false;
            if state.phase == Phase::Idle {
                state.interrupt_sent = false;
            }
            let degraded = v.get("degraded").and_then(Value::as_bool).unwrap_or(false);
            let mut line = if degraded {
                "history folded — degraded".to_string()
            } else {
                "history folded".to_string()
            };
            // 0066: the focus and the digest's cost ride the frame. Totals
            // are NOT touched here — the digest bills through the next
            // `turn_done`, which the TUI already sums (decision 10).
            if let Some(f) = v.get("focus").and_then(Value::as_str) {
                line.push_str(&format!(" · focus: {f}"));
            }
            let digest = v.get("usage").map(|u| {
                (
                    u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                    u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                )
            });
            if let Some((input, output)) = digest {
                line.push_str(&format!(
                    " · digest {} in / {} out",
                    tok(input),
                    tok(output)
                ));
            }
            notice(state, line);
            // The strip: what the fold cost and what the next turn re-writes
            // into the cache, until the next turn's usage line replaces it;
            // the ctx chip takes the engine's estimate at once (decision 9).
            if let Some(estimate) = v.get("estimate").and_then(Value::as_u64) {
                let tail = match digest {
                    Some((input, output)) => {
                        format!(
                            " · folded {} · rewrite ~{}",
                            tok(input + output),
                            tok(estimate)
                        )
                    }
                    None => format!(" · rewrite ~{}", tok(estimate)),
                };
                match &mut state.usage_line {
                    Some(line) => line.push_str(&tail),
                    None => state.usage_line = Some(tail.trim_start_matches(" · ").to_string()),
                }
                state.live_context = Some(estimate);
            }
        }
        // A human fold with nothing to fold (0066): say so, never silently.
        "fold_skipped" => {
            state.compacting = false;
            let reason = text_of("reason");
            if reason == "compaction stopped" {
                if state.phase == Phase::Idle {
                    state.interrupt_sent = false;
                }
                notice(state, reason);
            } else {
                notice(state, format!("nothing to fold — {reason}"));
            }
        }
        "model_switch_skipped" => {
            notice(state, format!("model not switched: {}", text_of("reason")));
        }
        "notice" => {
            notice(state, text_of("message"));
        }
        // The rung below `compacted`: no history was lost, so the notice says
        // so rather than sounding like a fold.
        "cleared" => {
            state.compacting = false;
            let count = v.get("count").and_then(Value::as_u64).unwrap_or(0);
            notice(state, format!("cleared {count} results"));
        }
        // 0061 T26: an ask or a question that reached no human is a fact the
        // model acted on, and the surface used to drop it on the floor.
        // Harness voice, past tense.
        "ask_denied" => notice(
            state,
            format!(
                "ask skipped — no human was attached to answer: {}",
                text_of("summary")
            ),
        ),
        "server_notice" => notice(state, text_of("text")),
        "question_no_human" => notice(
            state,
            format!(
                "question skipped — no human was attached to answer: {}",
                text_of("header")
            ),
        ),
        // Dropped by name (0061 decision 12): both are telemetry with no
        // `/status` consumer yet, and a notice each would be noise.
        "delegation" | "ledger_report" => {}
        // `turn_done` rides in the prompt result; thinking stays in Sampling.
        _ => {}
    }
    Vec::new()
}

/// Turn a `context_report` payload into a `TranscriptItem::Report`.
///
/// A payload whose `rows` will not deserialize degrades to a notice, never to
/// an empty table: an empty table reads as "your context is empty", which is a
/// worse lie than admitting the report could not be read.
fn push_context_report(state: &mut State, v: &Value) {
    let Some(rows) = v
        .get("rows")
        .cloned()
        .and_then(|r| serde_json::from_value::<Vec<ContextRow>>(r).ok())
    else {
        notice(
            state,
            "could not read the context report the engine sent".into(),
        );
        return;
    };
    // A present `window` is used verbatim, zero included — only an absent one
    // falls back. The engine's window is the one that governs compaction.
    let window = v
        .get("window")
        .and_then(Value::as_u64)
        .unwrap_or(state.context_window);
    // Every row counts toward the total, including the ones the table hides
    // and the ones this binary does not recognize.
    let estimated = rows.iter().map(|r| r.tokens).sum::<u64>();
    let reported = state.live_context;
    let mut display: Vec<(ContextKind, u64)> = rows
        .into_iter()
        .filter(|r| r.tokens > 0)
        .map(|r| (r.kind, r.tokens))
        .collect();
    // Sorted here rather than trusted from the wire: display order is this
    // client's business.
    display.sort_by_key(|(kind, _)| *kind);
    state.transcript.push(TranscriptItem::Report(ContextReport {
        model: state.model.clone(),
        window,
        reported,
        estimated,
        free: window.saturating_sub(estimated.max(reported.unwrap_or(0))),
        rows: display,
    }));
}

/// Turn a `children_report` payload into a `TranscriptItem::ChildrenReport`
/// (0072).
fn push_children_report(state: &mut State, v: &Value) {
    let Some(children) = v.get("children").and_then(Value::as_array) else {
        notice(
            state,
            "could not read the sub-agent report the engine sent".into(),
        );
        return;
    };
    if children.is_empty() {
        notice(state, "no sub-agents in this session".into());
        return;
    }
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    let rows = children
        .iter()
        .map(|c| ChildRow {
            id: str_of(c, "id"),
            agent_type: str_of(c, "agent_type"),
            state: str_of(c, "state"),
            ok: c.get("ok").and_then(Value::as_bool),
            secs: c.get("secs").and_then(Value::as_u64).unwrap_or(0),
            summary: str_of(c, "summary"),
            background: c
                .get("background")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
        .collect();
    state.transcript.push(TranscriptItem::ChildrenReport(rows));
}

fn push_permissions_report(state: &mut State, v: &Value) {
    let (Some(rules), Some(grants), Some(hosts)) = (
        v.get("rules").and_then(Value::as_array),
        v.get("grants").and_then(Value::as_array),
        v.get("hosts").and_then(Value::as_array),
    ) else {
        notice(
            state,
            "could not read the permissions report the engine sent".into(),
        );
        return;
    };
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    let report = PermissionsReport {
        mode: v
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or(&state.mode)
            .to_string(),
        plan: v.get("plan").and_then(Value::as_bool).unwrap_or(state.plan),
        rules: rules
            .iter()
            .map(|r| PermissionRule {
                kind: str_of(r, "kind"),
                source: str_of(r, "source"),
                text: str_of(r, "text"),
            })
            .collect(),
        grants: permission_grants(grants),
        hosts: permission_hosts(hosts),
    };
    state
        .transcript
        .push(TranscriptItem::PermissionsReport(report));
}

fn permission_grants(grants: &[Value]) -> Vec<PermissionGrant> {
    grants
        .iter()
        .map(|g| PermissionGrant {
            id: g.get("id").and_then(Value::as_u64).unwrap_or(0),
            tool: g.get("tool").and_then(Value::as_str).unwrap_or("?").into(),
            text: g.get("text").and_then(Value::as_str).unwrap_or("?").into(),
        })
        .collect()
}

fn permission_hosts(hosts: &[Value]) -> Vec<(String, bool)> {
    hosts
        .iter()
        .map(|h| {
            (
                h.get("host").and_then(Value::as_str).unwrap_or("?").into(),
                h.get("allowed").and_then(Value::as_bool).unwrap_or(false),
            )
        })
        .collect()
}

fn permissions_forgot_notice(state: &mut State, v: &Value) {
    let empty = Vec::new();
    let target = v.get("target").and_then(Value::as_str).unwrap_or("");
    let grants = permission_grants(v.get("grants").and_then(Value::as_array).unwrap_or(&empty));
    let hosts = permission_hosts(v.get("hosts").and_then(Value::as_array).unwrap_or(&empty));
    let plural = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let text = if target == "all" {
        format!(
            "forgot {} and {}",
            plural(grants.len(), "session pass", "session passes"),
            plural(hosts.len(), "host", "hosts")
        )
    } else if let [g] = grants.as_slice() {
        format!("forgot session pass {} ({} {})", g.id, g.tool, g.text)
    } else if let [(host, _)] = hosts.as_slice() {
        format!("forgot \"{host}\" — it will ask again")
    } else {
        format!("nothing matches \"{target}\"")
    };
    notice(state, text);
}

/// Turn a `jobs_report` payload into a `TranscriptItem::JobsReport` (0064).
fn push_jobs_report(state: &mut State, v: &Value) {
    let Some(jobs) = v.get("jobs").and_then(Value::as_array) else {
        notice(
            state,
            "could not read the jobs report the engine sent".into(),
        );
        return;
    };
    if jobs.is_empty() {
        notice(state, "no background jobs in this session".into());
        return;
    }
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    let rows = jobs
        .iter()
        .map(|j| JobRow {
            id: str_of(j, "id"),
            state: str_of(j, "state"),
            rc: j.get("rc").and_then(Value::as_str).map(str::to_string),
            secs: j.get("secs").and_then(Value::as_u64).unwrap_or(0),
            command: str_of(j, "command"),
            detached: j.get("detached").and_then(Value::as_bool).unwrap_or(false),
        })
        .collect();
    state.transcript.push(TranscriptItem::JobsReport(rows));
}

/// Turn a `workflows_report` payload into a `TranscriptItem::WorkflowsReport`.
/// Same honesty rule as `push_context_report`: a payload without a `runs`
/// array is a notice, never an empty table.
fn push_workflows_report(state: &mut State, v: &Value) {
    let Some(runs) = v.get("runs").and_then(Value::as_array) else {
        notice(
            state,
            "could not read the workflows report the engine sent".into(),
        );
        return;
    };
    if runs.is_empty() {
        notice(state, "no workflows have run in this process".into());
        return;
    }
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?").to_string();
    let u64_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let rows = runs
        .iter()
        .map(|r| WorkflowRun {
            name: str_of(r, "name"),
            status: str_of(r, "status"),
            tokens: u64_of(r, "tokens"),
            elapsed_ms: u64_of(r, "elapsed_ms"),
            phases: r
                .get("phases")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|p| {
                    let agents: Vec<&Value> = p
                        .get("agents")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .collect();
                    let statuses: Vec<&str> = agents
                        .iter()
                        .map(|a| a.get("status").and_then(Value::as_str).unwrap_or(""))
                        .collect();
                    WorkflowPhase {
                        title: str_of(p, "title"),
                        settled: statuses
                            .iter()
                            .filter(|s| matches!(**s, "done" | "failed"))
                            .count(),
                        started: agents.len(),
                        failed: statuses.iter().filter(|s| **s == "failed").count(),
                    }
                })
                .collect(),
        })
        .collect();
    state.transcript.push(TranscriptItem::WorkflowsReport(rows));
}

fn on_prompt_result(
    state: &mut State,
    kind: &str,
    text: Option<String>,
    usage: &Value,
    finished_at: Option<String>,
) -> Vec<Cmd> {
    state.tool_input = None;
    state.edit_each(|item| match item {
        TranscriptItem::Steer { queued, .. } => std::mem::replace(queued, false),
        _ => false,
    });
    // A turn that streamed nothing still shows its outcome text.
    if turn_chars(&state.transcript) == 0 {
        if let Some(t) = text.as_deref().filter(|t| kind == "done" && !t.is_empty()) {
            state
                .transcript
                .push(TranscriptItem::Assistant { text: t.into() });
        }
    }
    // A real execution error gets its own loud item; controlled stops
    // (cancelled / turn_limit / refused / …) stay muted notices.
    if kind == "error" {
        let msg = text.as_deref().map(str::trim).filter(|t| !t.is_empty());
        state.transcript.push(TranscriptItem::Error {
            text: msg.unwrap_or("the turn failed").into(),
        });
    } else if let Some(n) = outcome_notice(kind, text.as_deref()) {
        notice(state, n);
    }
    // Warn only when the model never called the tool — a ✓/✗ card is its own
    // feedback — and only on a clean finish.
    if let Some(requested) = state.pending_skill.take() {
        if kind == "done" && !skill_addressed_this_turn(&state.transcript, &requested) {
            notice(
                state,
                format!(
                    "skill `{requested}` was not loaded — the model didn't call the skill \
                     tool this turn. Re-run /{requested}, or ask it to load the skill."
                ),
            );
        }
    }
    // The turn's own closing line, last so it reads as the full stop it is.
    // `work_ticks` is still this turn's; it resets below.
    state.transcript.push(TranscriptItem::TurnSummary {
        secs: state.work_ticks / crate::anim::TICK_HZ,
        calls: turn_tool_calls(&state.transcript),
        finished_at,
    });
    state.session_usage.add(usage);
    state.usage_line = Some(format_usage(state, usage));
    state.phase = Phase::Idle;
    band_tidy(state);
    state.work_ticks = 0;
    state.interrupt_sent = false;
    state.retry = None;
    state.compacting = false;
    state.goal_evaluating = false;
    let wake = drop_turn_cards(state);
    if state.waiting() {
        let mut cmds = wake;
        cmds.extend(title_cmds(state, phase_suffix(state)));
        return cmds;
    }
    vec![
        Cmd::SetTitle(title(state, "")),
        Cmd::ProgramStatus(crate::program_status::ProgramStatus::finished(
            state,
            kind == "error",
        )),
    ]
}

/// Every tool call this turn made — merged cards count all their absorbed
/// calls, since each one really ran.
fn turn_tool_calls(transcript: &[TranscriptItem]) -> usize {
    transcript
        .iter()
        .rev()
        .take_while(|i| !matches!(i, TranscriptItem::User { .. }))
        .filter_map(|i| match i {
            TranscriptItem::Tool { calls, .. } => Some(calls.len()),
            _ => None,
        })
        .sum()
}

/// Did any `skill` card name `requested` this turn (the trailing run since the
/// last user prompt)? Only its absence is worth a warning.
fn skill_addressed_this_turn(transcript: &[TranscriptItem], requested: &str) -> bool {
    transcript
        .iter()
        .rev()
        .take_while(|i| !matches!(i, TranscriptItem::User { .. }))
        .any(|i| {
            matches!(i, TranscriptItem::Tool { name, summary, .. }
                if name == "skill" && skill_summary_loads(summary, requested))
        })
}

/// A `skill` summary that *loads* `requested`, not a `search:`/`list:` browse.
/// Leaf-name compare, so bare `/brainstorming` matches `superpowers:brainstorming`.
fn skill_summary_loads(summary: &str, requested: &str) -> bool {
    let Some(body) = summary.strip_prefix("skill ") else {
        return false;
    };
    let body = body.trim();
    if body.starts_with("search:") || body.starts_with("list:") || body == "list" {
        return false;
    }
    skill_leaf(body) == skill_leaf(requested)
}

/// A skill name without its `source:` qualifier.
fn skill_leaf(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name).trim()
}

fn outcome_notice(kind: &str, text: Option<&str>) -> Option<String> {
    Some(match kind {
        "done" => return None,
        "cancelled" => "turn cancelled".into(),
        // Name the knob: hitting this looks like an unexplained stop, and the
        // fix ([behavior] max_turns, or -1 for no cap) is not guessable.
        "turn_limit" => "turn limit reached — raise [behavior] max_turns (-1 = no cap)".into(),
        "refused" => "provider refused the request".into(),
        // Both carry their own sentence on the wire (`wire::outcome_frame`),
        // which already names the knob and the next action.
        "denial_spiral" | "budget" => text
            .unwrap_or("the session budget stopped the turn")
            .to_string(),
        other => format!("{other}: {}", text.unwrap_or(""))
            .trim_end_matches([':', ' '])
            .to_string(),
    })
}

/// Compact token count: verbatim below 1000, else one decimal with a `k`/`M`
/// suffix. The strip has one line to spend, so `12.0k` beats `12000`.
pub fn tok(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// The strip's usage line: session totals, this turn's context fullness, and
/// cost when — and only when — the payload reported one.
///
/// Per-turn input/output is overwritten by design (the strip shows one line);
/// the *totals* are what a human actually budgets against. The context gauge
/// reads the latest turn, because that is what the next turn will carry.
///
/// INVARIANT: no cost segment is rendered unless the turn result carried
/// `cost_usd` — the UI never estimates prices. R4 owns the catalog that
/// populates it (see the plan's RQ table). Enforced by
/// `cost_is_shown_only_when_the_payload_carries_it`.
/// Context fullness as a whole percentage, capped at 100; `None` on a zero
/// window. The one fullness formula: the strip's ctx chip
/// (`view::strip_chips`) and `/context` cannot drift.
pub(crate) fn ctx_pct(live: u64, window: u64) -> Option<u64> {
    (live * 100).checked_div(window).map(|pct| pct.min(100))
}

fn format_usage(state: &State, usage: &Value) -> String {
    let u = &state.session_usage;
    let mut parts = vec![
        format!("{} in", tok(u.input)),
        format!("{} out", tok(u.output)),
    ];
    if u.cache_read > 0 {
        parts.push(format!("{} cached", tok(u.cache_read)));
    }
    // Strip width is scarce: writes show only once there are some.
    if u.cache_written > 0 {
        parts.push(format!("{} written", tok(u.cache_written)));
    }
    // Per-turn, not accumulated (a session-wide average would blur a cold
    // first turn into a warm tenth one) — present only when this turn had
    // cache activity to report (§S1 cache telemetry).
    if let Some(ratio) = usage.get("hit_ratio").and_then(Value::as_f64) {
        parts.push(format!("{:.0}% hit", ratio * 100.0));
    }
    // The context share is the strip's ctx chip (0049 T1), read from
    // `State.live_context` — not a part of this line.
    if let Some(cost) = u.cost_usd {
        parts.push(format!("${cost:.2}"));
    }
    parts.join(" · ")
}

/// Recompute the popup from the editor buffer. Called after every key that
/// reaches the editor and after a splice, so the popup is always a function
/// of what is actually typed. A buffer that is no longer a `/` command
/// re-arms `dismissed` — that is the only thing that clears it.
fn refresh(state: &mut State) {
    // 0043: typing disengages the band cursor.
    if !state.editor.is_empty() {
        state.band_cursor = None;
    }
    if matches!(
        focus(state),
        Focus::ThemePicker | Focus::Help | Focus::Modal | Focus::Search
    ) {
        state.completion = None;
        return;
    }
    let text = state.editor.text();
    if !text.starts_with('/') {
        state.dismissed = false;
    }
    state.completion = complete::recompute(
        &state.commands,
        &text,
        state.editor.cursor(),
        state.dismissed,
    );
}

/// Splice the highlighted command into the buffer. The spliced text carries a
/// trailing space, so `refresh` closes the popup on the way out.
fn accept_selected(state: &mut State) {
    let Some(idx) = state
        .completion
        .as_ref()
        .and_then(|c| c.matches.get(c.selected).copied())
    else {
        return;
    };
    let Some(name) = state.commands.get(idx).map(|c| c.name.clone()) else {
        return;
    };
    let text = complete::accept(&state.editor.text(), state.editor.cursor(), &name);
    state.editor.set_text(&text);
    refresh(state);
}

fn on_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        state.help_open = false;
        let mut cmds: Vec<Cmd> = state
            .theme_picker
            .take()
            .map(|picker| Cmd::PreviewTheme(picker.original))
            .into_iter()
            .collect();
        let picker_closed = !cmds.is_empty();
        if state.interrupt_sent || (state.phase == Phase::Idle && picker_closed) {
            cmds.push(Cmd::Quit);
            return cmds;
        }
        if state.phase == Phase::Idle {
            return idle_ctrl_c(state);
        }
        state.quit_armed_ms = None;
        state.draft_cleared = false;
        state.interrupt_sent = true;
        // No notice (0061 T20): the strip says `interrupting` and the hint
        // names the second press — a transcript item said it a third time.
        cmds.push(Cmd::Cancel);
        return cmds;
    }
    state.quit_armed_ms = None;
    state.draft_cleared = false;
    if focus(state) == Focus::Modal {
        if state.card_held() {
            return held_key(state, key);
        }
        state.front_armed = true;
    }
    // Ctrl-T expands model reasoning. Above the editor for the same reason as
    // the scroll keys: `Editor::handle` swallows every Ctrl chord it does not
    // itself bind.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('t') {
        state.thinking_expanded = !state.thinking_expanded;
        return Vec::new();
    }
    // Ctrl-O unfolds the tool rollups, the same way and for the same reason.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('o') {
        state.tools_expanded = !state.tools_expanded;
        return Vec::new();
    }
    match focus(state) {
        Focus::ThemePicker => return theme_picker_key(state, key),
        Focus::Help => return help_key(state, key),
        Focus::Modal => {
            return match state.modals.front() {
                Some(Modal::Ask(_)) => on_ask_key(state, key),
                Some(Modal::Question(_)) => on_question_key(state, key),
                Some(Modal::Egress(_)) => on_egress_key(state, key),
                None => Vec::new(),
            }
        }
        Focus::PlanCard => return plan_card_key(state, key),
        Focus::Search
        | Focus::Completion
        | Focus::BandCursor
        | Focus::AgentStream
        | Focus::Editor => {}
    }
    // Transcript scrolling, unconditional — not gated on vim mode, which is
    // the whole defect (`vim.rs::vertical` was the only emitter and needs
    // `[behavior] vim_mode = true`). PageUp/PageDown have no meaning in a
    // ten-row input box, so they need no layering; Ctrl-Home/Ctrl-End is the
    // document-start/end convention, leaving bare Home/End as line motions.
    // This sits above the editor because the generic Ctrl swallow in
    // `Editor::handle` would otherwise eat Ctrl-Home.
    // INVARIANT: reachable with `[behavior] vim_mode = false`. Enforced by
    // `page_keys_scroll_the_transcript_without_vim_mode`.
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let intent = match key.code {
        KeyCode::PageUp => Some(crate::scroll::Intent::PageUp),
        KeyCode::PageDown => Some(crate::scroll::Intent::PageDown),
        KeyCode::Home if ctrl => Some(crate::scroll::Intent::Top),
        KeyCode::End if ctrl => Some(crate::scroll::Intent::Bottom),
        _ => None,
    };
    if let Some(intent) = intent {
        scroll_route(state, intent);
        return Vec::new();
    }
    // The esc ladder (0042 D2, 0043 D5): child stream shown → back to main
    // (band cursor kept); band cursor engaged → disengage; else a busy turn
    // interrupts. Under vim this fires only from Normal with nothing pending
    // (Insert esc always reaches the editor); an open completion popup keeps
    // its own esc, layered below.
    if key.code == KeyCode::Esc && esc_at_top_level(state) {
        if state.selected_agent.is_some() {
            state.selected_agent = None;
            state.agent_scroll = Scroll::Follow;
            band_tidy(state);
            return Vec::new();
        }
        if state.band_cursor.is_some() {
            state.band_cursor = None;
            return Vec::new();
        }
        if (state.phase != Phase::Idle || state.shell_running.is_some() || state.compacting)
            && state.completion.is_none()
        {
            return interrupt_or_detach(state);
        }
    }
    if key.code == KeyCode::Tab
        && state.editor.is_empty()
        && state.completion.is_none()
        && !(state.vim_mode && state.editor.pending_active())
        && live_plan(state).is_some()
    {
        state.plan_focus = true;
        return Vec::new();
    }
    if key.code == KeyCode::Char('?') && state.editor.is_empty() {
        state.help_open = true;
        state.modal_scroll = 0;
        return Vec::new();
    }
    // The popup owns these four keys while it is open. Esc is layered — it
    // dismisses here and only reaches the editor's Insert→Normal transition
    // on a second press. Enter splices and then falls through, so submitting
    // takes its ordinary path.
    if let Some(c) = &state.completion {
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                let last = c.matches.len().saturating_sub(1);
                let next = if key.code == KeyCode::Up {
                    c.selected.saturating_sub(1)
                } else {
                    (c.selected + 1).min(last)
                };
                if let Some(c) = &mut state.completion {
                    c.selected = next;
                }
                return Vec::new();
            }
            KeyCode::Esc => {
                state.dismissed = true;
                state.completion = None;
                return Vec::new();
            }
            KeyCode::Tab => {
                accept_selected(state);
                return Vec::new();
            }
            KeyCode::Enter => accept_selected(state),
            _ => {}
        }
    }
    // 0043 D2: the agent band owns ↑/↓ on an empty input — non-vim whenever
    // the band shows, vim from Normal only (Insert keeps history recall).
    // Sits above the editor so `handle_insert`'s recall never sees the key.
    let band = band_of(state);
    let band_keys = state.editor.is_empty()
        && !band.is_empty()
        && (!state.vim_mode || state.editor.mode() == crate::vim::Mode::Normal);
    if band_keys && matches!(key.code, KeyCode::Up | KeyCode::Down) {
        band_move(state, key.code == KeyCode::Up, &band);
        return Vec::new();
    }
    // 0043 D3: Enter on the highlighted row opens it — a spawn's stream, or
    // main. The cursor stays engaged.
    if key.code == KeyCode::Enter && state.editor.is_empty() {
        if let Some(row) = state.band_cursor.clone() {
            state.selected_agent = match row {
                BandRow::Spawn(id) => Some(id),
                BandRow::Main => None,
            };
            state.agent_scroll = Scroll::Follow;
            band_tidy_from(state, &band);
            return Vec::new();
        }
    }
    let event = state.editor.handle(key);
    refresh(state);
    match event {
        EditorEvent::Submit(text) if text.trim().is_empty() => {
            // The editor already reset its buffer; stale attachments must
            // not leak their numbering into the next draft.
            state.attachments.clear();
            // INVARIANT: the editor's live-token set matches `State.attachments`.
            // Enforced by `empty_submit_syncs_live_tokens_so_a_stale_look_alike_stays_prose`.
            state
                .editor
                .set_live_tokens(paste::live_tokens(&state.attachments));
            Vec::new()
        }
        EditorEvent::Submit(text)
            if command_word(&text)
                .is_some_and(|w| !w.contains('/') && !is_known_command(state, w)) =>
        {
            let word = command_word(&text).unwrap_or_default().to_string();
            unknown_command(state, &word);
            state.editor.set_text(&text);
            refresh(state);
            Vec::new()
        }
        EditorEvent::Submit(text) => {
            // Expand while the side table is alive — it dies with this
            // draft. The wire gets paste content + image paths; disk history
            // gets the fully-expanded text (exactly the bytes pre-compaction
            // behavior wrote, so a recalled entry is self-contained).
            let history_text = paste::expand_for_history(&text, &state.attachments);
            // INVARIANT: the recall ring holds fully-expanded text, so a
            // recalled prompt is self-contained. Enforced by
            // `recalling_an_image_prompt_replays_the_path_not_a_dead_token`.
            state.editor.remember(history_text.clone());
            let payload = paste::expand_for_wire(&text, &state.attachments);
            state.attachments.clear();
            // INVARIANT: the editor's live-token set matches `State.attachments`.
            // Enforced by `normal_submit_syncs_live_tokens_so_a_stale_look_alike_stays_prose`.
            state
                .editor
                .set_live_tokens(paste::live_tokens(&state.attachments));
            let held_before = state.held_count;
            let cmds = submit(state, text.clone(), payload);
            let was_held = state.held_count != held_before;
            // Persist only prompt-starting submissions (they emit SendPrompt),
            // and only when the literal text wasn't a slash command — a skill
            // invocation desugars to a prompt but shouldn't leave its `/name`
            // (or the expanded template) on disk. In-session recall still walks
            // everything via the editor's own ring.
            let starts_turn = was_held || cmds.iter().any(|c| matches!(c, Cmd::SendPrompt(_)));
            let runs_shell = cmds.iter().any(|c| matches!(c, Cmd::RunShell { .. }));
            let plan_task = text
                .trim_start()
                .strip_prefix('/')
                .is_some_and(|r| r.split_whitespace().next() == Some("plan"));
            if (starts_turn && (plan_task || !is_command(state, &text))) || runs_shell {
                let mut out = vec![Cmd::AppendHistory(history_text)];
                out.extend(cmds);
                out
            } else {
                cmds
            }
        }
        EditorEvent::OpenExternal(text) => vec![Cmd::OpenEditor(text)],
        EditorEvent::ScrollUp => {
            if band.is_empty() {
                scroll_route(state, crate::scroll::Intent::Up(1));
            } else {
                band_move(state, true, &band);
            }
            Vec::new()
        }
        EditorEvent::ScrollDown => {
            if band.is_empty() {
                scroll_route(state, crate::scroll::Intent::Down(1));
            } else {
                band_move(state, false, &band);
            }
            Vec::new()
        }
        EditorEvent::None => Vec::new(),
    }
}

/// 0033 Task 8b: composer-only handling for the pre-open window — the
/// terminal is up but the session is not. Typing, editing and paste behave
/// exactly as normal; Enter marks the draft queued instead of submitting
/// (`fire_queued_submit` replays it on open); everything session-addressed
/// — slash commands included — stays inert, buffered as text.
pub fn pre_open_input(state: &mut State, msg: Msg) -> Vec<Cmd> {
    match msg {
        Msg::Key(key) if state.theme_picker.is_some() => {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                let picker = state.theme_picker.take().expect("picker is open");
                return vec![Cmd::PreviewTheme(picker.original), Cmd::Quit];
            }
            return theme_picker_key(state, key);
        }
        Msg::Key(key) => {
            let event = state.editor.handle(key);
            refresh(state);
            if let EditorEvent::Submit(text) = event {
                // The editor already reset its buffer; put the draft back so
                // the open transition submits exactly what was typed.
                state.editor.set_text(&text);
                if !text.trim().is_empty() {
                    state.queued_submit = true;
                }
            }
            // Scroll/external-editor events are inert: there is no transcript
            // to scroll and no suspend machinery running yet.
        }
        // The paste arm of `update` touches only the editor and the
        // attachment side table — safe pre-open, and reusing it keeps the
        // marker bookkeeping in one place.
        Msg::Paste(_) if state.theme_picker.is_none() => {
            let _ = update(state, msg);
        }
        _ => {}
    }
    Vec::new()
}

/// The open transition (0033 Task 8b): replay the queued draft through the
/// normal Enter path — history append, token expansion, exactly one
/// `Cmd::SendPrompt` — as if the user had pressed Enter right now.
pub fn fire_queued_submit(state: &mut State) -> Vec<Cmd> {
    if !std::mem::take(&mut state.queued_submit) {
        return Vec::new();
    }
    on_key(state, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
}

fn chorded_letter(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && key.modifiers.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::META
                | KeyModifiers::HYPER,
        )
}

fn plan_card_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    if chorded_letter(key) {
        return Vec::new();
    }
    state.plan_focus = false;
    match key.code {
        KeyCode::Char('a' | 'A') => {
            settle_plan(state);
            notice(state, "plan approved — leaving plan mode".into());
            let approval = crate::paste::PromptPayload::text_only(PLAN_APPROVED_PROMPT.into());
            if hold_prompt(state, PLAN_APPROVED_PROMPT, &approval) {
                return vec![Cmd::SetPlan(false)];
            }
            vec![Cmd::SetPlan(false), Cmd::SendPrompt(approval)]
        }
        KeyCode::Char('r' | 'R') => {
            settle_plan(state);
            notice(
                state,
                "revising — say what to change and the model replans".into(),
            );
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn esc_at_top_level(state: &State) -> bool {
    if state.vim_mode {
        state.editor.mode() == crate::vim::Mode::Normal && !state.editor.pending_active()
    } else {
        state.completion.is_none() && state.editor.search_prompt().is_none()
    }
}

const QUIT_ARM_MS: u64 = 2_000;

pub(crate) fn quit_armed(state: &State) -> bool {
    state
        .quit_armed_ms
        .is_some_and(|at| state.now_ms < at.saturating_add(QUIT_ARM_MS))
}

fn idle_ctrl_c(state: &mut State) -> Vec<Cmd> {
    if !state.waiting() && !state.editor.is_empty() {
        let text = state.editor.text();
        state
            .editor
            .remember(paste::expand_for_history(&text, &state.attachments));
        state.editor.clear();
        state.attachments.clear();
        state
            .editor
            .set_live_tokens(paste::live_tokens(&state.attachments));
        refresh(state);
        state.draft_cleared = true;
    } else if quit_armed(state) {
        state.quit_armed_ms = None;
        state.draft_cleared = false;
        return vec![Cmd::Quit];
    } else {
        state.draft_cleared = false;
    }
    state.quit_armed_ms = Some(state.now_ms);
    vec![Cmd::Wake {
        after_ms: QUIT_ARM_MS,
    }]
}

/// The band cursor (0043 D3) over rows `[main, spawn₁..spawnₙ]`, clamped at
/// both ends. Disengaged, it engages at the shown row and then moves, so ↓
/// from main lands on spawn₁ in one press. An empty band never engages.
fn band_move(state: &mut State, up: bool, band: &[BandSpawn]) {
    let mut rows = vec![BandRow::Main];
    rows.extend(band.iter().map(|b| BandRow::Spawn(b.id.clone())));
    if rows.len() == 1 {
        return;
    }
    let shown = state
        .selected_agent
        .as_deref()
        .map(|id| BandRow::Spawn(id.into()))
        .unwrap_or(BandRow::Main);
    let from = state
        .band_cursor
        .as_ref()
        .and_then(|c| rows.iter().position(|r| r == c))
        .or_else(|| rows.iter().position(|r| *r == shown))
        .unwrap_or(0);
    let to = if up {
        from.saturating_sub(1)
    } else {
        (from + 1).min(rows.len() - 1)
    };
    state.band_cursor = Some(rows[to].clone());
    band_tidy_from(state, band);
}

/// A cursor has nothing to sit in once the band is gone, and must not
/// resurface when the next turn spawns.
fn band_tidy(state: &mut State) {
    if state.band_spawns().is_empty() {
        state.band_cursor = None;
    }
}

struct BandSpawn {
    id: String,
    unpinned: bool,
}

fn band_of(state: &State) -> Vec<BandSpawn> {
    state
        .band_spawns()
        .into_iter()
        .filter_map(|item| match item {
            TranscriptItem::Tool { id, .. } => Some(BandSpawn {
                id: id.clone(),
                unpinned: state.in_band_unpinned(item),
            }),
            _ => None,
        })
        .collect()
}

fn band_tidy_from(state: &mut State, band: &[BandSpawn]) {
    let stays = band.iter().any(|b| {
        b.unpinned
            || state.selected_agent.as_deref() == Some(b.id.as_str())
            || matches!(&state.band_cursor, Some(BandRow::Spawn(c)) if *c == b.id)
    });
    if !stays {
        state.band_cursor = None;
    }
}

/// Route a scroll intent (0039 D8): the shown child stream's line offset
/// when one is selected, the transcript otherwise.
fn scroll_route(state: &mut State, intent: crate::scroll::Intent) {
    if state.selected_agent.is_none() {
        state.scroll = crate::scroll::apply(state.scroll, state.viewport, intent);
    } else {
        state.agent_scroll = crate::scroll::apply(state.agent_scroll, state.agent_viewport, intent);
    }
}

/// The Esc ladder: the first press asks the engine to cancel; the second
/// stops waiting for the answer. Control returns unconditionally — the
/// client must never depend on the server to hand the prompt line back.
fn interrupt_or_detach(state: &mut State) -> Vec<Cmd> {
    if state.shell_running.is_some() {
        return vec![Cmd::CancelShell];
    }
    if !state.interrupt_sent {
        state.interrupt_sent = true;
        return vec![Cmd::Cancel];
    }
    if state.phase == Phase::Idle {
        return vec![Cmd::Cancel];
    }
    let bash_was_running = state
        .transcript
        .iter()
        .rev()
        .take_while(|i| !matches!(i, TranscriptItem::User { .. }))
        .any(|item| {
            matches!(item, TranscriptItem::Tool { name, status: ToolStatus::Running, .. } if name == "bash")
        });
    state.detached_turns += 1;
    state.phase = Phase::Idle;
    let wake = drop_turn_cards(state);
    state.retry = None;
    state.compacting = false;
    band_tidy(state);
    state.work_ticks = 0;
    state.interrupt_sent = false;
    let mut text =
        String::from("control is yours · the turn is abandoned · edits already made are kept");
    if bash_was_running {
        text.push_str(" · a stop was sent to the running command");
    }
    notice(state, text);
    // One more cancel for the road: harmless if the turn is already dead,
    // decisive if the first one raced the wire.
    let mut cmds = vec![Cmd::Cancel];
    cmds.extend(wake);
    cmds.extend(title_cmds(state, phase_suffix(state)));
    cmds
}

/// The display/wire fork: the transcript keeps `text` (tokens and all — what
/// the human typed), the wire gets `payload` (tokens expanded, image paths
/// riding). A built-in slash command drops the payload; the skill desugar
/// re-uses its images.
fn submit(state: &mut State, text: String, payload: paste::PromptPayload) -> Vec<Cmd> {
    if let Some(rest) = text.trim().strip_prefix('/') {
        if !is_command(state, &text) {
            return send_text(state, text, payload);
        }
        return slash_command(state, rest, payload);
    }
    if text.trim_start().starts_with('!') {
        if !payload.images.is_empty() {
            notice(
                state,
                "images are ignored for ! commands — only the text runs".into(),
            );
        }
        let command = payload
            .text
            .trim_start()
            .strip_prefix('!')
            .unwrap_or_default()
            .trim();
        return run_shell(state, command);
    }
    send_text(state, text, payload)
}

fn run_shell(state: &mut State, command: &str) -> Vec<Cmd> {
    if command.is_empty() {
        notice(
            state,
            "usage: !<command> — runs it here and shares the output with the model".into(),
        );
        return Vec::new();
    }
    if state.shell_running.is_some() {
        notice(
            state,
            "a shell command is already running — esc cancels it".into(),
        );
        return Vec::new();
    }
    state.transcript.push(TranscriptItem::Shell {
        command: command.to_string(),
        output: String::new(),
        end: None,
        running: true,
        ticks: 0,
    });
    state.shell_running = Some(command.to_string());
    state.scroll = Scroll::Follow;
    let cwd = state
        .session_root
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    vec![Cmd::RunShell {
        command: command.to_string(),
        cwd,
    }]
}

fn replayed_shell_card(v: &Value) -> Option<TranscriptItem> {
    let command = v.get("command").and_then(Value::as_str)?.to_string();
    let mut output = v
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let exit_code = v
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|c| i32::try_from(c).ok());
    let end = match (v.get("end").and_then(Value::as_str), exit_code) {
        (None | Some("exited"), Some(code)) => Some(ShellEnd::Exited(code)),
        (Some("timed_out"), _) => Some(ShellEnd::TimedOut),
        (Some("failed"), _) => Some(ShellEnd::Failed),
        (Some("cancelled"), _) => Some(ShellEnd::Cancelled),
        #[cfg(unix)]
        (Some("signaled"), _) => signal_from_label(&output),
        _ => None,
    };
    if let Some(label) = end.and_then(ShellEnd::shared_label) {
        if output == label {
            output.clear();
        } else if let Some(kept) = output.strip_suffix(&format!("\n{label}")) {
            output = kept.to_string();
        }
    }
    Some(TranscriptItem::Shell {
        command,
        output,
        end,
        running: false,
        ticks: 0,
    })
}

#[cfg(unix)]
fn signal_from_label(output: &str) -> Option<ShellEnd> {
    let last = output.rsplit('\n').next()?;
    (1..=64)
        .map(ShellEnd::Signaled)
        .find(|end| end.label().as_deref() == Some(last))
}

fn shell_done(state: &mut State, output: String, end: ShellEnd) -> Vec<Cmd> {
    let Some(command) = state.shell_running.take() else {
        return Vec::new();
    };
    let mut shared = output.clone();
    if let Some(label) = end.shared_label() {
        if !shared.is_empty() && !shared.ends_with('\n') {
            shared.push('\n');
        }
        shared.push_str(&label);
    }
    if let Some(TranscriptItem::Shell {
        output: o,
        end: e,
        running,
        ..
    }) = state.edit_last_where(|i| matches!(i, TranscriptItem::Shell { running: true, .. }))
    {
        *o = output;
        *e = Some(end);
        *running = false;
    }
    let mut cmds = Vec::new();
    if end != ShellEnd::Cancelled {
        cmds.push(Cmd::ShellNote {
            command,
            output: shared,
            exit_code: end.exit_code(),
            end: end.wire(),
        });
    }
    if let Some((text, payload)) = state.held_prompt.take() {
        cmds.extend(send_text(state, text, payload));
    }
    cmds
}

fn hold_prompt(state: &mut State, text: &str, payload: &paste::PromptPayload) -> bool {
    let Some(command) = state.shell_running.clone() else {
        return false;
    };
    let preview: String = text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(40)
        .collect();
    let replacing = state.held_prompt.is_some();
    let line = if replacing {
        format!(
            "waiting for !{command} — \"{preview}\" goes next (replaced the earlier held message)"
        )
    } else {
        format!("waiting for !{command} — \"{preview}\" goes next")
    };
    state.held_prompt = Some((text.to_string(), payload.clone()));
    state.held_count += 1;
    let slot = state.edit_last_where(
        |i| matches!(i, TranscriptItem::Notice { text } if text.as_str().starts_with("waiting for !")),
    );
    match slot {
        Some(item) if replacing => *item = TranscriptItem::Notice { text: line.into() },
        _ => notice(state, line),
    }
    true
}

fn send_text(state: &mut State, text: String, payload: paste::PromptPayload) -> Vec<Cmd> {
    if hold_prompt(state, &text, &payload) {
        return Vec::new();
    }
    // Anything the human sends answers a live plan card — usually a revision.
    settle_plan(state);
    if state.phase == Phase::Idle {
        state
            .transcript
            .push(TranscriptItem::User { text: text.into() });
        state.phase = Phase::Sampling { ticks: 0 };
        state.scroll = Scroll::Follow;
        // The new turn's silence starts at the send, not at the last frame of
        // the turn before it.
        state.since_frame = 0;
        state.tool_input = None;
        let mut cmds = vec![Cmd::SendPrompt(payload)];
        cmds.extend(title_cmds(state, " — working"));
        cmds
    } else {
        state.transcript.push(TranscriptItem::Steer {
            text: text.into(),
            queued: true,
        });
        vec![Cmd::SendSteer(payload)]
    }
}

/// The TUI's slash commands. Built-ins resolve first; an unmatched
/// `/<skill>` asks the model to load that skill, which is the human
/// override for skills the tool description no longer names. Anything
/// else is a transcript notice — unresolved slash input never reaches the
/// model.
fn slash_command(state: &mut State, rest: &str, payload: paste::PromptPayload) -> Vec<Cmd> {
    let (cmd, arg) = rest
        .split_once(char::is_whitespace)
        .map(|(c, a)| (c, a.trim()))
        .unwrap_or((rest.trim(), ""));
    match cmd {
        "rename" => {
            // The one source of truth for what a session name may be — the
            // same function `acp.rs` validates against, so the TUI and the
            // wire can never disagree (this file already imports
            // `hotl_tools::rules::PermissionMode` for exactly that reason).
            let Some(name) = hotl_types::normalize_session_name(arg) else {
                notice(state, "usage: /rename <name> (1–64 chars)".into());
                return Vec::new();
            };
            state.session_name = Some(name.clone());
            notice(state, format!("session renamed to {name}"));
            let suffix = if state.phase == Phase::Idle {
                ""
            } else {
                " — working"
            };
            let mut cmds = vec![Cmd::Rename(name)];
            cmds.extend(title_cmds(state, suffix));
            cmds
        }
        "theme" => {
            if arg.is_empty() {
                state.theme_picker = Some(ThemePicker::open(&state.theme_name, false));
                return Vec::new();
            }
            match hotl_theme::PRESETS
                .iter()
                .find(|n| n.eq_ignore_ascii_case(arg))
            {
                Some(name) => vec![
                    Cmd::PreviewTheme((*name).to_string()),
                    Cmd::SetTheme((*name).to_string()),
                ],
                None => {
                    notice(
                        state,
                        format!(
                            "no theme \"{arg}\" — themes: {}",
                            hotl_theme::PRESETS.join(", ")
                        ),
                    );
                    Vec::new()
                }
            }
        }
        "color" => {
            if arg.is_empty() {
                let names: Vec<&str> = hotl_theme::SESSION_COLORS.iter().map(|(n, _)| *n).collect();
                let now = state.session_color.as_deref().unwrap_or("default");
                notice(
                    state,
                    format!("colors: {}, default (now: {now})", names.join(", ")),
                );
                state.editor.set_text("/color ");
                return Vec::new();
            }
            let color = if arg.eq_ignore_ascii_case("default") {
                notice(state, "session color: default".into());
                None
            } else if let Some(c) = hotl_theme::session_color(arg) {
                notice(state, format!("session color: {c}"));
                Some(c)
            } else if arg.eq_ignore_ascii_case("random") {
                let colors = &hotl_theme::SESSION_COLORS;
                let c = colors[(state.now_ms % colors.len() as u64) as usize].0;
                notice(state, format!("session color: {c}"));
                Some(c)
            } else {
                notice(state, format!("no color \"{arg}\" — /color lists them"));
                return Vec::new();
            };
            state.session_color = color.map(String::from);
            let suffix = if state.phase == Phase::Idle {
                ""
            } else {
                " — working"
            };
            let mut cmds = vec![Cmd::SetColor(state.session_color.clone())];
            cmds.extend(title_cmds(state, suffix));
            cmds
        }
        // A toggle, not a mode switch: plan composes with whatever `/mode`
        // says. `on`/`off` are for scripted input, where a toggle is a race.
        "plan" => {
            let word = arg.trim();
            let is_word = |names: &[&str]| names.iter().any(|n| word.eq_ignore_ascii_case(n));
            let want = if word.is_empty() {
                !state.plan
            } else if is_word(&["on", "true", "yes", "enable"]) {
                true
            } else if is_word(&["off", "false", "no", "disable"]) {
                false
            } else {
                let expanded = payload
                    .text
                    .trim_start()
                    .strip_prefix('/')
                    .and_then(|r| r.split_once(char::is_whitespace))
                    .map(|(_, a)| a.strip_suffix('\n').unwrap_or(a).to_string())
                    .unwrap_or_default();
                let mut cmds = if state.plan {
                    Vec::new()
                } else {
                    set_plan(state, true)
                };
                let payload = paste::PromptPayload {
                    text: expanded.clone(),
                    images: payload.images,
                };
                cmds.extend(send_text(state, expanded, payload));
                return cmds;
            };
            set_plan(state, want)
        }
        "mode" => {
            // Delegate to `PermissionMode::from_str` — the same parser ACP's
            // `session/set_mode` uses — so the TUI and the wire protocol
            // share one source of truth on what a valid mode name is
            // (including the `dont_ask`/`dont-ask` aliases a hand-rolled
            // list here previously rejected). The canonical `as_str()` form
            // is what gets stored/sent, so the badge and the wire payload
            // never disagree with what the alias actually meant.
            // `/mode plan` predates the split; send the user to `/plan`
            // rather than calling their old muscle memory a typo.
            if hotl_tools::rules::is_legacy_plan_word(arg.trim()) {
                notice(state, "plan is now its own toggle — use /plan".into());
                return Vec::new();
            }
            if arg.trim().is_empty() {
                let report = format!("mode {} — /mode <ask|bypass|dontask> to change", state.mode);
                notice(state, report);
                return Vec::new();
            }
            let Some(mode) = hotl_tools::rules::PermissionMode::from_str(arg.trim()) else {
                notice(state, "usage: /mode <ask|bypass|dontask>".into());
                return Vec::new();
            };
            set_mode(state, mode.as_str())
        }
        // Reports rather than cycles when bare: a five-rung cycle is
        // unguessable, unlike `/plan`'s two-state toggle.
        // `/model [provider/model|default]` (0067): bare reports; a spec is
        // sent and NOT shown on the strip until the engine says it applied.
        "model" => match arg.trim() {
            "" => {
                let report = format!("model {}", state.model);
                notice(state, report);
                Vec::new()
            }
            spec => vec![Cmd::SetModel(spec.to_string())],
        },
        "effort" => match arg.trim() {
            "" => {
                let report = format!("effort {}", effort_report(state));
                notice(state, report);
                Vec::new()
            }
            "default" | "unset" | "none" => set_effort(state, None),
            other => match other.parse::<hotl_tools::agents::Effort>() {
                Ok(e) => set_effort(state, Some(e.as_str())),
                Err(_) => {
                    notice(
                        state,
                        "usage: /effort <low|medium|high|xhigh|max|default>".into(),
                    );
                    Vec::new()
                }
            },
        },
        // `/goal <condition>` sets/replaces, bare reports, and any of the
        // clear words ends it early. Optimistic like `/mode`; the engine's
        // `goal_changed` broadcast is the correction channel.
        // `/remember` (0069): bare any time (a read); with a note only idle
        // and only under `read-write` — the confirm uses the same modal a
        // tool ask does, and the dial is a session-start fact.
        "remember" => match arg.trim() {
            "" => vec![Cmd::Remember(None)],
            raw => match hotl_types::normalize_memory_note(raw) {
                None => {
                    notice(
                        state,
                        format!(
                            "usage: /remember <note> — one line, 1–{} characters",
                            hotl_types::MEMORY_NOTE_MAX_CHARS
                        ),
                    );
                    Vec::new()
                }
                Some(_) if state.memory_mode.as_deref() != Some("read-write") => {
                    notice(
                        state,
                        "memory is read-only — set `[memory] mode = \"read-write\"` in \
                         config.toml; takes effect next session"
                            .into(),
                    );
                    Vec::new()
                }
                Some(_) if state.phase != Phase::Idle => {
                    notice(
                        state,
                        "wait for the turn to end — the confirm uses the same prompt a tool \
                         ask does"
                            .into(),
                    );
                    Vec::new()
                }
                Some(note) => vec![Cmd::Remember(Some(note))],
            },
        },
        "goal" => match arg.trim() {
            "" => {
                let report = match (&state.goal, &state.goal_resolved) {
                    // Armed and resting: a stall keeps the goal but stops
                    // spending, and the line has to say which of the two it is.
                    (Some(c), _) => format!(
                        "◎ goal {} · {}m · {} turn(s) · {} in / {} out — {c}",
                        if state.goal_stalled {
                            "armed (paused after idle turns)"
                        } else {
                            "active"
                        },
                        state.goal_ticks / (60 * crate::anim::TICK_HZ),
                        state.goal_turns,
                        tok(state.goal_usage.input),
                        tok(state.goal_usage.output),
                    ),
                    (None, Some((c, word, turns))) => {
                        format!("◎ last goal {word} after {turns} turn(s) — {c}")
                    }
                    (None, None) => format!(
                        "no goal set — /goal <condition> keeps the turn going until the \
                         condition is satisfied. Checks the harness decides itself, no \
                         model involved: {}",
                        hotl_types::CONDITION_LEAVES
                    ),
                };
                notice(state, report);
                // The evaluator's own words, on their own line: what it says
                // is missing is the most actionable thing on the screen.
                if state.goal.is_some() {
                    if let Some(reason) = state.goal_last_reason.clone() {
                        notice(state, format!("last check: {reason}"));
                    }
                    // What the harness itself saw each validate_cmd do —
                    // the line that says why a `met` was refused.
                    for line in state.goal_evidence.clone() {
                        notice(state, format!("  {line}"));
                    }
                }
                Vec::new()
            }
            "clear" | "stop" | "off" | "reset" | "none" | "cancel" => {
                if let Some(condition) = state.goal.take() {
                    state.goal_ticks = 0;
                    state.goal_turns = 0;
                    state.goal_last_reason = None;
                    state.goal_evidence.clear();
                    state.goal_usage = SessionUsage::default();
                    state.goal_stalled = false;
                    notice(state, format!("goal cleared: {condition}"));
                    vec![Cmd::SetGoal(None)]
                } else {
                    notice(state, "no goal set".into());
                    Vec::new()
                }
            }
            // The one validator every entry point funnels through, so the
            // TUI and the wire cannot disagree on what a goal may be.
            _ => match hotl_types::normalize_goal(arg) {
                Some(goal) => {
                    state.goal = Some(goal.clone());
                    state.goal_ticks = 0;
                    state.goal_turns = 0;
                    state.goal_last_reason = None;
                    state.goal_evidence.clear();
                    state.goal_usage = SessionUsage::default();
                    state.goal_stalled = false;
                    // Idle: the condition is the directive (0048), submitted
                    // behind the set — the engine's command channel is FIFO,
                    // so the goal is armed before the turn it gates is
                    // admitted. Not via `submit`: a condition may begin with
                    // `/` (a path) and must never read as a slash command.
                    // Mid-turn: set only; the gate fires when this turn ends.
                    let goal_payload = paste::PromptPayload::text_only(goal.clone());
                    if state.phase == Phase::Idle && hold_prompt(state, &goal, &goal_payload) {
                        notice(
                            state,
                            format!("◎ goal set — it starts after the ! command: {goal}"),
                        );
                        vec![Cmd::SetGoal(Some(goal))]
                    } else if state.phase == Phase::Idle {
                        notice(state, format!("◎ goal set — working toward it now: {goal}"));
                        state.transcript.push(TranscriptItem::User {
                            text: goal.clone().into(),
                        });
                        state.phase = Phase::Sampling { ticks: 0 };
                        state.scroll = Scroll::Follow;
                        let mut cmds = vec![
                            Cmd::SetGoal(Some(goal.clone())),
                            Cmd::SendPrompt(paste::PromptPayload::text_only(goal)),
                        ];
                        cmds.extend(title_cmds(state, " — working"));
                        cmds
                    } else {
                        notice(
                            state,
                            format!("◎ goal set — the turn keeps going until it is met: {goal}"),
                        );
                        vec![Cmd::SetGoal(Some(goal))]
                    }
                }
                None => {
                    notice(
                        state,
                        "usage: /goal <condition> (1–4000 chars) | /goal clear".into(),
                    );
                    Vec::new()
                }
            },
        },
        // Re-read `config.toml` without losing the session. The settings half
        // goes first so the theme flips at once while the engine rebuild — a
        // provider handshake and a skill walk — is still in flight.
        //
        // Idle-only, deliberately: a rebuild replaces the session, and the
        // reply a running turn is mid-way through producing would die with it.
        // Abandoning a turn stays the user's call (the esc ladder), never a
        // side effect of a command about configuration.
        "reload" => {
            if state.phase != Phase::Idle {
                notice(
                    state,
                    "/reload needs an idle session — finish the turn or press esc twice".into(),
                );
                return Vec::new();
            }
            notice(state, "reloading config…".into());
            vec![Cmd::ReloadSettings, Cmd::ReloadConfig]
        }
        // `?` only opens help while the buffer is empty, so the moment you
        // have typed anything help is unreachable — a discoverability bug,
        // not a new feature.
        "help" => {
            state.help_open = true;
            state.modal_scroll = 0;
            Vec::new()
        }
        // The single highest-value "what am I actually running?" answer, and
        // exactly the state the §5.7 mode bug proved users could not see.
        "status" => {
            let titled = state
                .session_title
                .as_deref()
                .map(|t| format!("title: {t} (auto)"));
            let name = state
                .session_name
                .as_deref()
                .or(titled.as_deref())
                .unwrap_or("(unnamed)");
            let todos = state.todos.len();
            let plan = if state.plan { " · plan" } else { "" };
            let goal = match &state.goal {
                Some(_) => " · ◎ goal active",
                None => "",
            };
            let memory = state
                .memory_mode
                .as_deref()
                .map(|m| format!(" · memory {m}"))
                .unwrap_or_default();
            notice(
                state,
                format!(
                    "{name} · model {} · mode {}{plan} · effort {} · context {} tok · \
                     {todos} todo(s){goal}{memory} · /permissions /cost /context for more",
                    state.model,
                    state.mode,
                    effort_report(state),
                    state.context_window
                ),
            );
            Vec::new()
        }
        // The breakdown `/status` and `/cost` cannot give: what is *in* the
        // window, by source. Round-trips through the engine — only the actor
        // can see the system prompt, the tool schemas and the real projection.
        //
        // No idle guard, unlike `/reload`: this appends nothing and replaces
        // nothing, so it is safe mid-turn.
        "context" => vec![Cmd::RequestContext],
        // `/compact [focus]` (0066): the fold the ladder runs at 80%, on
        // demand. Never a prompt; the engine queues it behind a live turn.
        "compact" => {
            let focus = match hotl_types::normalize_focus(arg) {
                Ok(f) => f,
                Err(_) => {
                    notice(state, "usage: /compact [focus] (focus ≤ 4000 chars)".into());
                    return Vec::new();
                }
            };
            if state.compacting {
                notice(state, "already folding".into());
                return Vec::new();
            }
            if state.phase != Phase::Idle {
                notice(state, "fold queued — runs when this turn ends".into());
            }
            vec![Cmd::Fold(focus)]
        }
        // Every run of the `workflow` tool this process has started, with
        // per-phase progress — read-only, safe mid-turn like `/context`.
        "workflows" => vec![Cmd::RequestWorkflows],
        // `/agents` lists, `/agents stop <id>` interrupts (0072 D12).
        "agents" => match arg.trim().split_once(char::is_whitespace) {
            None if arg.trim().is_empty() => vec![Cmd::RequestChildren],
            Some(("stop", id)) if !id.trim().is_empty() => {
                vec![Cmd::StopChild(id.trim().into())]
            }
            _ => {
                notice(state, "usage: /agents | /agents stop <id>".into());
                Vec::new()
            }
        },
        "permissions" => match arg.split_once(char::is_whitespace) {
            None if arg.is_empty() => vec![Cmd::RequestPermissions],
            Some(("forget", what)) if !what.trim().is_empty() => {
                vec![Cmd::ForgetPermission(what.trim().into())]
            }
            _ => {
                notice(
                    state,
                    "usage: /permissions | /permissions forget <n> | /permissions forget <host> | /permissions forget all".into(),
                );
                Vec::new()
            }
        },
        // `/jobs` lists, `/jobs stop <id>` kills (0064 D10).
        "jobs" => match arg.trim().split_once(char::is_whitespace) {
            None if arg.trim().is_empty() => vec![Cmd::RequestJobs],
            Some(("stop", id)) if !id.trim().is_empty() => vec![Cmd::StopJob(id.trim().into())],
            _ => {
                notice(state, "usage: /jobs | /jobs stop <id>".into());
                Vec::new()
            }
        },
        // The strip shows a compact line; this prints the breakdown without
        // stealing strip width.
        "cost" => {
            let u = state.session_usage;
            let mut text = format!(
                "session: {} in · {} out · {} cached · {} written",
                tok(u.input),
                tok(u.output),
                tok(u.cache_read),
                tok(u.cache_written)
            );
            // Recent, not averaged: a session-wide ratio would blur a cold
            // cache mid-session into the warm turns before it (0032).
            let denom = u.last_input + u.last_cache_read;
            if let Some(pct) = (u.last_cache_read * 100).checked_div(denom) {
                text.push_str(&format!(" · cache {pct}% last turn"));
            }
            match u.cost_usd {
                Some(c) => text.push_str(&format!(" · ${c:.2}")),
                // R4 owns the price catalog; inventing a number here would be
                // worse than saying nothing.
                None => text.push_str(" · cost not reported by the provider"),
            }
            // Only when something was pinged (0073): a zero is not news.
            if u.warm_pings > 0 {
                match u.warm_cost_usd {
                    Some(c) => {
                        text.push_str(&format!(" · cache kept warm {}× (${c:.2})", u.warm_pings))
                    }
                    None => text.push_str(&format!(" · cache kept warm {}×", u.warm_pings)),
                }
            }
            notice(state, text);
            Vec::new()
        }
        "copy" => {
            let last = state.transcript.iter().rev().find_map(|item| match item {
                TranscriptItem::Assistant { text } if !text.as_str().is_empty() => {
                    Some(text.as_str().to_string())
                }
                _ => None,
            });
            let picked = match (arg, last) {
                ("" | "code", None) => Err("nothing to copy yet"),
                ("", Some(answer)) => Ok(answer),
                ("code", Some(answer)) => {
                    last_code_block(&answer).ok_or("no code block in the last answer")
                }
                _ => Err("usage: /copy | /copy code"),
            };
            match picked {
                Ok(text) => vec![Cmd::CopyText(text)],
                Err(why) => {
                    notice(state, why.into());
                    Vec::new()
                }
            }
        }
        // The transcript is a projection, so clearing the *view* is safe and
        // client-side. The notice must say so: a user who thinks this
        // truncated the model's context is worse off than one who never ran it.
        "clear" => {
            state.transcript.clear();
            state.changed_from = 0;
            state.scroll = Scroll::Follow;
            // 0039/0043: neither a selection id nor a band row may dangle
            // into the next transcript.
            state.selected_agent = None;
            state.agent_scroll = Scroll::Follow;
            state.band_cursor = None;
            notice(
                state,
                "cleared the transcript view — the session log and the model's context are untouched"
                    .into(),
            );
            Vec::new()
        }
        // `/resume [arg]` is `hotl -r [arg]` without leaving the console.
        // Idle only: the switch interrupts the session being left.
        "resume" => {
            if state.phase != Phase::Idle {
                notice(
                    state,
                    "a turn is running — press esc to stop it, then /resume".into(),
                );
                return Vec::new();
            }
            vec![Cmd::Resume(arg.to_string())]
        }
        "quit" | "exit" => vec![Cmd::Quit],
        // `/btw <question>` (0071 T5): a side question over the cached
        // prefix, answered as a card, never remembered. Allowed mid-turn.
        "btw" => {
            let question = payload
                .text
                .trim()
                .strip_prefix('/')
                .and_then(|r| r.split_once(char::is_whitespace))
                .map(|(_, a)| a.trim().to_string())
                .filter(|q| !q.is_empty());
            let Some(question) = question else {
                notice(
                    state,
                    "usage: /btw <question> — a side question the model answers but will not \
                     remember"
                        .into(),
                );
                return Vec::new();
            };
            state.aside_pending = Some((question.clone(), 0));
            vec![Cmd::Aside(question)]
        }
        // The built-in reviewer (0070 T11): a prompt, never an engine call.
        // The model spawns the read-only `review` def; a skill of this name
        // is shadowed, as every built-in shadows.
        "review" => {
            let target = payload
                .text
                .trim()
                .strip_prefix('/')
                .and_then(|r| r.split_once(char::is_whitespace))
                .map(|(_, a)| a.trim())
                .filter(|a| !a.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    "the uncommitted changes in the working tree (`git diff` and untracked files)"
                        .to_string()
                });
            let text = format!(
                "Use the `spawn` tool with `agent_type: \"review\"` and this task: \"Review {target}. \
                 Report findings as path:line — severity — what and why, ordered by severity, and \
                 end with a one-line verdict.\" Relay its findings verbatim; do not act on them."
            );
            let payload = paste::PromptPayload {
                text: text.clone(),
                images: payload.images,
            };
            submit(state, text, payload)
        }
        other if state.skills.iter().any(|s| s == other) => {
            // Desugars to an ordinary prompt: the model calls the skill tool,
            // so the TUI never reads skill files itself. The ARGUMENTS come
            // from the expanded payload, not the raw buffer, so pastes arrive
            // as content and image markers keep pointing at real attachments.
            let expanded_arg = payload
                .text
                .trim()
                .strip_prefix('/')
                .and_then(|r| r.split_once(char::is_whitespace))
                .map(|(_, a)| a.trim())
                .unwrap_or("");
            // With arguments the prompt names the exact tool call so the
            // body's `$ARGUMENTS` get filled at load (0068 D5); the
            // `ARGUMENTS:` line stays for a model that ignores the field.
            let text = if expanded_arg.is_empty() {
                format!("Load the skill `{other}` and follow it for this task.")
            } else {
                // Keys in a fixed order: a `json!` map's order follows serde_json's
                // `preserve_order`, which a dependency can switch on.
                let call = format!(
                    "{{\"arguments\":{},\"name\":{}}}",
                    serde_json::Value::from(expanded_arg),
                    serde_json::Value::String(other.to_string())
                );
                format!(
                    "Load the skill `{other}` by calling the skill tool with `{call}` and \
                     follow it for this task.\n\nARGUMENTS: {expanded_arg}"
                )
            };
            let payload = paste::PromptPayload {
                text: text.clone(),
                images: payload.images,
            };
            // Record the request to confirm it loaded — only a fresh turn's;
            // a queued skill is that turn's to verify, not this one's.
            if state.phase == Phase::Idle {
                state.pending_skill = Some(other.to_string());
            }
            submit(state, text, payload)
        }
        // A saved workflow recipe (0044), after the built-ins and skills —
        // the precedence `set_workflows` hides shadowed names by. Desugars
        // to a prompt naming the recipe; the tool call is the model's.
        other if state.workflows.iter().any(|w| w == other) => {
            let rest = payload
                .text
                .trim()
                .strip_prefix('/')
                .and_then(|r| r.split_once(char::is_whitespace))
                .map(|(_, a)| a.trim())
                .unwrap_or("");
            let mut text = format!(
                "Run the saved workflow `{other}` with the `workflow` tool (name = \"{other}\")."
            );
            if !rest.is_empty() {
                text.push_str(&format!(" Arguments: {rest}"));
            }
            let payload = paste::PromptPayload {
                text: text.clone(),
                images: payload.images,
            };
            submit(state, text, payload)
        }
        other => {
            unknown_command(state, other);
            Vec::new()
        }
    }
}

fn command_word(text: &str) -> Option<&str> {
    text.trim()
        .strip_prefix('/')
        .map(|rest| rest.split(char::is_whitespace).next().unwrap_or(""))
}

fn is_known_command(state: &State, word: &str) -> bool {
    complete::is_builtin(word)
        || state.skills.iter().any(|s| s == word)
        || state.workflows.iter().any(|w| w == word)
}

fn is_command(state: &State, text: &str) -> bool {
    command_word(text).is_some_and(|w| !w.contains('/') || is_known_command(state, w))
}

fn unknown_command(state: &mut State, word: &str) {
    let mut names: Vec<&str> = complete::known_names().collect();
    names.extend(state.skills.iter().map(String::as_str));
    names.extend(state.workflows.iter().map(String::as_str));
    let text = match complete::nearest(&word.to_lowercase(), names) {
        Some(near) => {
            format!("unknown command /{word} — did you mean /{near}? (/help lists commands)")
        }
        None => format!("unknown command /{word} (/help lists commands)"),
    };
    notice(state, text);
}

/// Rows a PageUp/PageDown moves a modal body (0049 T6).
const MODAL_PAGE: usize = 5;

/// PageUp/PageDown scroll a tall ask/question/help body; the view clamps
/// the top. True when the key was consumed.
fn modal_page(state: &mut State, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::PageUp => {
            state.modal_scroll = state
                .modal_scroll
                .min(state.modal_rows)
                .saturating_sub(MODAL_PAGE)
        }
        KeyCode::PageDown => {
            state.modal_scroll = state
                .modal_scroll
                .saturating_add(MODAL_PAGE)
                .min(state.modal_rows)
        }
        _ => return false,
    }
    true
}

// The help table scrolls on the arrow and page keys (0049 T7); every
// other key closes it.
fn help_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    match key.code {
        KeyCode::PageUp | KeyCode::PageDown => {
            modal_page(state, key);
        }
        KeyCode::Up => {
            state.modal_scroll = state.modal_scroll.min(state.modal_rows).saturating_sub(1)
        }
        KeyCode::Down => {
            state.modal_scroll = state.modal_scroll.saturating_add(1).min(state.modal_rows)
        }
        _ => state.help_open = false,
    }
    Vec::new()
}

fn modal_wheel(state: &mut State, intent: crate::scroll::Intent) {
    use crate::scroll::Intent;
    let at = state.modal_scroll.min(state.modal_rows);
    state.modal_scroll = match intent {
        Intent::Up(n) => at.saturating_sub(n),
        Intent::Down(n) => at.saturating_add(n).min(state.modal_rows),
        Intent::PageUp => at.saturating_sub(MODAL_PAGE),
        Intent::PageDown => at.saturating_add(MODAL_PAGE).min(state.modal_rows),
        Intent::Top => 0,
        Intent::Bottom => state.modal_rows,
    };
}

fn one_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

fn paste_into_modal(state: &mut State, text: &str) {
    match state.modals.front_mut() {
        Some(Modal::Question(QuestionModal { input, .. }))
        | Some(Modal::Ask(AskModal {
            input,
            denying: true,
            ..
        })) => input.push_str(&one_line(text)),
        _ => {}
    }
}

fn on_ask_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    if modal_page(state, key) || chorded_letter(key) {
        return Vec::new();
    }
    let Some(Modal::Ask(AskModal {
        req_id,
        summary,
        input,
        denying,
        diff,
        diff_open,
        session_grant,
        ..
    })) = state.modals.front_mut()
    else {
        return Vec::new();
    };
    let req_id = *req_id;
    let session_grant = session_grant.clone();
    let diff_cut = diff.len() > crate::modal::CARD_DIFF_LINES;
    let offers_secret_reads = secret_read_grant_applies(summary);
    if *denying {
        match key.code {
            KeyCode::Char(c) => input.push(c),
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Esc => {
                *denying = false;
                input.clear();
            }
            KeyCode::Enter => {
                let message = Some(input.clone()).filter(|m| !m.trim().is_empty());
                return answer_ask(state, req_id, false, false, message);
            }
            _ => {}
        }
        return Vec::new();
    }
    match key.code {
        KeyCode::Char('y' | 'Y') => answer_ask(state, req_id, true, false, None),
        // Plan 0022: approve *and* lift the credential read-deny, for this one
        // command. Ignored unless the ask is one the grant can reach, so the
        // key never silently does nothing.
        KeyCode::Char('s' | 'S') if offers_secret_reads => {
            answer_ask(state, req_id, true, true, None)
        }
        KeyCode::Char('n' | 'N') => {
            *denying = true;
            Vec::new()
        }
        KeyCode::Char('a' | 'A') => match session_grant {
            Some(words) => {
                notice(
                    state,
                    format!(
                        "allowed for this session: {words} · /permissions lists and removes these"
                    ),
                );
                answer_front(state, Cmd::ReplyPermissionForSession { req_id })
            }
            None => Vec::new(),
        },
        KeyCode::Char('d' | 'D') if diff_cut => {
            *diff_open = !*diff_open;
            if !*diff_open {
                state.modal_scroll = 0;
            }
            Vec::new()
        }
        KeyCode::Esc => esc_on_card(state, |s| answer_ask(s, req_id, false, false, None)),
        _ => Vec::new(),
    }
}

/// Does the per-command credential-read grant mean anything for this ask?
///
/// Only `bash` spawns a confined child, and only while the credential tier is
/// still denied — the sandbox label carries `reads:open` once an operator
/// lifted it via `[sandbox].readable`. Reading the label rather than the
/// process globals is deliberate: in attach mode the TUI is a *different
/// process* from the engine, where those globals are un-inited.
pub(crate) fn secret_read_grant_applies(summary: &str) -> bool {
    hotl_tools::sandbox::secret_read_grant_applies(summary)
}

/// `ask_user`'s modal (tier-1 gap #4): number keys 1-N pick an option
/// instantly (submits right away — no confirm step, matching `on_ask_key`'s
/// `y`), as does `Enter` on the `↑`/`↓` cursor (0049 T6); any other
/// printable character starts free text instead (typing commits to free
/// text — once `input` is non-empty, digits are just more text, never a
/// late option pick). Esc while typing free text backs out to the picker
/// rather than submitting a partial answer.
fn on_question_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    if modal_page(state, key) {
        return Vec::new();
    }
    let Some(Modal::Question(QuestionModal {
        req_id,
        options,
        input,
        selected,
        ..
    })) = state.modals.front_mut()
    else {
        return Vec::new();
    };
    let req_id = *req_id;
    if !input.is_empty() {
        match key.code {
            KeyCode::Char(c) => input.push(c),
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Esc => input.clear(),
            KeyCode::Enter => {
                let text = input.clone();
                return answer_question(state, req_id, Vec::new(), Some(text));
            }
            _ => {}
        }
        return Vec::new();
    }
    match key.code {
        KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
            let idx = c as usize - '1' as usize;
            if let Some(opt) = options.get(idx) {
                let label = opt.label.clone();
                return answer_question(state, req_id, vec![label], None);
            }
        }
        KeyCode::Up => *selected = selected.saturating_sub(1),
        KeyCode::Down => *selected = (*selected + 1).min(options.len().saturating_sub(1)),
        KeyCode::Enter => {
            if let Some(opt) = options.get(*selected) {
                let label = opt.label.clone();
                return answer_question(state, req_id, vec![label], None);
            }
        }
        KeyCode::Char(c) => input.push(c),
        KeyCode::Esc => {
            return esc_on_card(state, |s| answer_question(s, req_id, Vec::new(), None));
        }
        _ => {}
    }
    Vec::new()
}

fn answer_question(
    state: &mut State,
    req_id: u64,
    selected: Vec<String>,
    free_text: Option<String>,
) -> Vec<Cmd> {
    answer_front(
        state,
        Cmd::ReplyQuestion {
            req_id,
            selected,
            free_text,
        },
    )
}

/// The egress modal: two keys, both session-scoped. `y` allows the host for
/// the rest of the session; anything else denies, which is also the safe
/// default for a stray keypress. Esc takes the same interrupt-or-detach ladder
/// the other modals use.
fn on_egress_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    if chorded_letter(key) {
        return Vec::new();
    }
    let Some(Modal::Egress(EgressModal { req_id, host, .. })) = state.modals.front() else {
        return Vec::new();
    };
    let (req_id, host) = (*req_id, host.clone());
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => answer_egress(state, req_id, true, &host),
        KeyCode::Char('n') | KeyCode::Char('N') => answer_egress(state, req_id, false, &host),
        KeyCode::Esc => esc_on_card(state, |s| answer_egress(s, req_id, false, &host)),
        _ => Vec::new(),
    }
}

fn answer_egress(state: &mut State, req_id: u64, allow: bool, host: &str) -> Vec<Cmd> {
    if allow {
        // The grant is session-scoped, and hotl never writes config.toml for
        // you — so say what to paste (plan 0026 decision 9).
        notice(
            state,
            format!(
                "allowed \"{host}\" for this session — to make it permanent, \
                 add it to [network].allow in config.toml"
            ),
        );
    } else {
        notice(state, format!("denied \"{host}\" for this session"));
    }
    answer_front(state, Cmd::ReplyEgress { req_id, allow })
}

fn answer_ask(
    state: &mut State,
    req_id: u64,
    allow: bool,
    secret_reads: bool,
    message: Option<String>,
) -> Vec<Cmd> {
    answer_front(
        state,
        Cmd::ReplyPermission {
            req_id,
            allow,
            secret_reads,
            message,
        },
    )
}

fn esc_on_card(state: &mut State, deny: impl FnOnce(&mut State) -> Vec<Cmd>) -> Vec<Cmd> {
    let turn_bound = state.modals.front().is_some_and(Modal::turn_bound);
    if !turn_bound && state.phase == Phase::Idle {
        return deny(state);
    }
    interrupt_or_detach(state)
}

fn push_modal(state: &mut State, modal: Modal) -> Vec<Cmd> {
    let first = state.modals.is_empty();
    state.modals.push_back(modal);
    state.completion = None;
    state.plan_focus = false;
    state.editor.clear_search();
    let mut cmds = if first { show_front(state) } else { Vec::new() };
    cmds.extend(title_cmds(state, " — waiting on you"));
    cmds
}

fn show_front(state: &mut State) -> Vec<Cmd> {
    state.modal_scroll = 0;
    state.front_armed = false;
    let now = state.now_ms;
    match state.modals.front_mut() {
        Some(front) => {
            front.set_shown_ms(now);
            vec![Cmd::Wake {
                after_ms: crate::modal::ASK_QUIET_MS,
            }]
        }
        None => Vec::new(),
    }
}

fn answer_front(state: &mut State, reply: Cmd) -> Vec<Cmd> {
    state.modals.pop_front();
    let mut cmds = vec![reply];
    cmds.extend(show_front(state));
    cmds.extend(title_cmds(state, phase_suffix(state)));
    cmds
}

fn drop_turn_cards(state: &mut State) -> Vec<Cmd> {
    let front = state.modals.front().map(Modal::req_id);
    state
        .modals
        .retain(|m| matches!(m, Modal::Egress(_)) || !m.turn_bound());
    for m in &mut state.modals {
        if let Modal::Egress(e) = m {
            e.turn_bound = false;
        }
    }
    if state.modals.front().map(Modal::req_id) != front {
        return show_front(state);
    }
    Vec::new()
}

fn held_key(state: &mut State, key: KeyEvent) -> Vec<Cmd> {
    match key.code {
        KeyCode::PageUp | KeyCode::PageDown => {
            modal_page(state, key);
        }
        KeyCode::Up => modal_wheel(state, crate::scroll::Intent::Up(1)),
        KeyCode::Down => modal_wheel(state, crate::scroll::Intent::Down(1)),
        _ => {}
    }
    vec![Cmd::Wake {
        after_ms: crate::modal::ASK_QUIET_MS,
    }]
}

fn phase_suffix(state: &State) -> &'static str {
    if state.waiting() {
        " — waiting on you"
    } else if state.phase == Phase::Idle {
        ""
    } else {
        " — working"
    }
}

fn is_working(phase: &Phase) -> bool {
    matches!(
        phase,
        Phase::Sampling { .. } | Phase::Streaming { .. } | Phase::Tool { .. }
    )
}

fn step_clock(ticks: &mut u64, spinner: bool) -> bool {
    let shown = |t: u64| {
        (
            t / crate::anim::TICK_HZ,
            spinner.then(|| crate::view::marker_frame(t)),
        )
    };
    let before = shown(*ticks);
    *ticks += 1;
    shown(*ticks) != before
}

fn on_tick(state: &mut State) {
    let mut drew = false;
    let working = is_working(&state.phase) && !state.waiting();
    if state.goal.is_some() && working {
        state.goal_ticks += 1;
    }
    if let Some((_, ticks)) = &mut state.aside_pending {
        drew |= step_clock(ticks, false);
    }
    match &mut state.phase {
        Phase::Sampling { ticks } | Phase::Streaming { ticks, .. } if working => *ticks += 1,
        Phase::Tool { ticks, .. } if working => *ticks += 1,
        _ => {}
    }
    // The animation's whole-turn clock advances only while the turn is moving —
    // the same phases that animate. A blocked prompt pauses the cycle where it
    // stood; a fresh turn restarts it from 0 (reset on entry to `Idle`).
    if working {
        state.work_ticks += 1;
        // Silence only counts while a turn is running: waiting on you is not
        // the engine being quiet.
        state.since_frame += 1;
        if let Some(retry) = &mut state.retry {
            retry.ticks += 1;
        }
    }
    // EVERY running card ticks (0037), not just the newest: a sibling's
    // tool_done keeps the phase in `Tool` on the oldest card's clock (0049
    // T1b); running cards tick regardless. Bounded to this turn: running
    // cards cannot predate the last prompt. A background child's card can
    // (0072 D12) — it ticks while its `agent` row is open, idle or not, from
    // wherever it sits.
    let mut this_turn = true;
    for item in state.transcript.iter_mut().rev() {
        if matches!(item, TranscriptItem::User { .. }) {
            this_turn = false;
            continue;
        }
        match item {
            TranscriptItem::Tool {
                ticks,
                status,
                name,
                children,
                ..
            } => {
                let running =
                    matches!(status, ToolStatus::Running | ToolStatus::AutoAllowed { .. });
                if (working && this_turn && running)
                    || (is_agent_card(name) && has_live_child(children))
                {
                    drew |= step_clock(ticks, true);
                }
            }
            TranscriptItem::Shell {
                running: true,
                ticks,
                ..
            } => drew |= step_clock(ticks, false),
            _ => {}
        }
    }
    state.last_tick_drew = working || drew;
}

fn append_assistant(state: &mut State, text: &str) {
    if let Some(TranscriptItem::Assistant { text: t }) = state.transcript.last_mut() {
        t.push_str(text);
        state.last_item_edited();
    } else {
        state
            .transcript
            .push(TranscriptItem::Assistant { text: text.into() });
    }
}

/// The trailing open assistant bubble's length, or 0 when the last item is
/// something else (a tool card, a notice) — then the next delta starts a new
/// bubble and there is nothing to take back.
fn open_assistant_len(state: &State) -> usize {
    match state.transcript.last() {
        Some(TranscriptItem::Assistant { text }) => text.as_str().len(),
        _ => 0,
    }
}

/// Cut the open assistant bubble back to [`State::stream_mark`], dropping it
/// entirely when nothing was there before this sample.
fn truncate_open_assistant(state: &mut State) {
    let mark = state.stream_mark;
    let Some(TranscriptItem::Assistant { text }) = state.transcript.last_mut() else {
        return;
    };
    if text.as_str().len() <= mark {
        return;
    }
    if mark == 0 {
        state.transcript.pop();
        state.changed_from = state.changed_from.min(state.transcript.len());
    } else {
        text.truncate(mark);
        state.last_item_edited();
    }
}

/// Cards still running this turn, transcript order, as `(name, count,
/// oldest ticks)` — bounded to the turn: cards cannot predate the last prompt.
pub fn running_cards(state: &State) -> Vec<(String, usize, u64)> {
    let mut out: Vec<(String, usize, u64)> = Vec::new();
    for item in state.transcript.iter().rev() {
        match item {
            TranscriptItem::User { .. } => break,
            TranscriptItem::Tool {
                name,
                ticks,
                status: ToolStatus::Running | ToolStatus::AutoAllowed { .. },
                ..
            } => match out.iter_mut().find(|(n, ..)| n == name) {
                Some((_, count, oldest)) => {
                    *count += 1;
                    *oldest = (*oldest).max(*ticks);
                }
                None => out.push((name.clone(), 1, *ticks)),
            },
            _ => {}
        }
    }
    out.reverse();
    out
}

/// The newest running card's reported line count (0061 T25), for the strip's
/// rank-2 slot. `None` when nothing running has spoken.
pub fn running_lines(state: &State) -> Option<u64> {
    state
        .transcript
        .iter()
        .rev()
        .take_while(|i| !matches!(i, TranscriptItem::User { .. }))
        .find_map(|i| match i {
            TranscriptItem::Tool {
                status: ToolStatus::Running | ToolStatus::AutoAllowed { .. },
                progress: Some(pr),
                ..
            } => Some(pr.lines),
            _ => None,
        })
}

/// After a tool settles: another card still running keeps the turn in the
/// tool phase (on the oldest one's clock, so the strip's timer never resets
/// while work continues); none left → the model is sampling its next step.
/// Only `text_delta` enters `Streaming` (0049 T1b) — before this, a sibling
/// finishing read `writing · ~0 tok` over cards still running.
fn settle_phase(state: &mut State) {
    let running = running_cards(state);
    state.phase = match running.iter().max_by_key(|(_, _, t)| *t) {
        Some((name, _, ticks)) => Phase::Tool {
            name: name.clone(),
            ticks: *ticks,
        },
        None => Phase::Sampling { ticks: 0 },
    };
}

/// Streaming resumes with this turn's running char total (chars survive a
/// tool interlude by recount, not by stashing — the recount happens at the
/// first delta after the interlude).
fn enter_streaming(state: &mut State) {
    let ticks = match state.phase {
        Phase::Streaming { ticks, .. } => ticks,
        _ => 0,
    };
    state.phase = Phase::Streaming {
        ticks,
        chars: turn_chars(&state.transcript),
    };
}

/// Reasoning characters since the last prompt (0061 T21) — the counterpart of
/// [`turn_chars`], which counts only what was written.
pub(crate) fn thinking_chars(transcript: &[TranscriptItem]) -> u64 {
    transcript
        .iter()
        .rev()
        .take_while(|i| !matches!(i, TranscriptItem::User { .. }))
        .map(|i| match i {
            TranscriptItem::Thinking { text } => text.len() as u64,
            _ => 0,
        })
        .sum()
}

fn turn_chars(transcript: &[TranscriptItem]) -> u64 {
    transcript
        .iter()
        .rev()
        .take_while(|i| !matches!(i, TranscriptItem::User { .. }))
        .map(|i| match i {
            TranscriptItem::Assistant { text } => text.len() as u64,
            _ => 0,
        })
        .sum()
}

fn plan_step(v: &Value) -> PlanStep {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    PlanStep {
        content: text("content").unwrap_or_default(),
        proof: text("validate_cmd").or_else(|| text("acceptance")),
        after: v
            .get("dependencies")
            .and_then(Value::as_array)
            .map(|d| {
                d.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// The live plan card, if one is still awaiting an answer.
pub(crate) fn live_plan(state: &State) -> Option<&PresentedPlan> {
    state.transcript.iter().rev().find_map(|i| match i {
        TranscriptItem::Plan(p) if p.live => Some(p),
        _ => None,
    })
}

/// Retire the live plan card. Called by the two answers and by any ordinary
/// prompt — a human who typed something answered the card by doing so.
fn settle_plan(state: &mut State) {
    state.plan_focus = false;
    state.edit_each(|item| match item {
        TranscriptItem::Plan(p) => std::mem::replace(&mut p.live, false),
        _ => false,
    });
}

fn last_code_block(answer: &str) -> Option<String> {
    let mut open: Option<Vec<&str>> = None;
    let mut last = None;
    for line in answer.lines() {
        if line.trim_start().starts_with("```") {
            match open.take() {
                Some(body) => last = Some(body.join("\n")),
                None => open = Some(Vec::new()),
            }
        } else if let Some(body) = open.as_mut() {
            body.push(line);
        }
    }
    last
}

fn notice(state: &mut State, text: String) {
    state
        .transcript
        .push(TranscriptItem::Notice { text: text.into() });
}

/// Un-pin the newest queued steer chip (`SteerRejected`, `prompt_queued`).
/// Newest-only is wrong once two steers can queue at once (tracker #43) —
/// the real fix needs an id on `TranscriptItem::Steer` — but until then this
/// is the one place that decision lives.
fn clear_newest_queued_steer(state: &mut State) {
    if let Some(TranscriptItem::Steer { queued, .. }) =
        state.edit_last_where(|i| matches!(i, TranscriptItem::Steer { queued: true, .. }))
    {
        *queued = false;
    }
}

/// `/mode <name>`: optimistic local update (the badge flips immediately) plus
/// the durable `SetMode` the surface issues. Never starts a turn — a mode
/// switch is session bookkeeping, not a prompt.
fn set_mode(state: &mut State, mode: &str) -> Vec<Cmd> {
    state.mode = mode.to_string();
    let what = match mode {
        "ask" => "hotl asks before a tool call that changes something",
        "bypass" => "tool calls now run without asking",
        "dontask" => "a call no rule allows is refused without asking",
        _ => "",
    };
    notice(state, format!("mode {mode} — {what}"));
    vec![Cmd::SetMode(mode.to_string())]
}

/// What a bare `/effort` (and `/status`) reports (0030 Task 8): the explicit
/// setting, else the session's resolved default marked as such, else the
/// bare word for "the provider decides".
fn effort_report(state: &State) -> String {
    let base = match (&state.effort, &state.default_effort) {
        (Some(e), _) => e.clone(),
        (None, Some(d)) => format!("{d} (default)"),
        (None, None) => "default".into(),
    };
    // A pinned rung outranks the schedule, so naming the schedule beside it
    // would be a lie — it is only shown while it still governs.
    match (&state.effort_schedule, &state.effort) {
        (Some(sched), None) => format!("{base} (schedule: {sched})"),
        _ => base,
    }
}

/// `/effort <level>`: optimistic local update plus the durable `SetEffort`.
/// Never starts a turn — same session-bookkeeping shape as `/mode`.
fn set_effort(state: &mut State, effort: Option<&str>) -> Vec<Cmd> {
    state.effort = effort.map(str::to_string);
    if effort.is_none() {
        // Cleared ≠ the session default: the provider's own default governs
        // from here on, so the handshake-seeded default no longer describes
        // this session.
        state.default_effort = None;
    }
    notice(
        state,
        match effort {
            Some(e) => format!("effort set to {e}"),
            None => "effort cleared — the provider's own default applies \
                     (not the session default a fresh session starts with)"
                .into(),
        },
    );
    vec![Cmd::SetEffort(effort.map(str::to_string))]
}

/// `/plan`: same shape on the other axis.
fn set_plan(state: &mut State, plan: bool) -> Vec<Cmd> {
    state.plan = plan;
    notice(
        state,
        if plan {
            "plan mode on — file edits will ask, everything else follows the mode".into()
        } else {
            "plan mode off".to_string()
        },
    );
    vec![Cmd::SetPlan(plan)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_tools::ask::QuestionOption;
    use serde_json::json;

    fn upd(s: &mut State, v: Value) -> Vec<Cmd> {
        update(s, Msg::Update(v))
    }

    fn press(s: &mut State, code: KeyCode) -> Vec<Cmd> {
        s.now_ms += 1_000;
        update(s, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn key_at(s: &mut State, at: u64, code: KeyCode) -> Vec<Cmd> {
        s.now_ms = at;
        update(s, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn ctrl(s: &mut State, c: char) -> Vec<Cmd> {
        update(
            s,
            Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)),
        )
    }

    /// A non-`Char` key with modifiers (Ctrl-Home, Ctrl-End, …).
    fn press_mod(s: &mut State, code: KeyCode, mods: KeyModifiers) -> Vec<Cmd> {
        update(s, Msg::Key(KeyEvent::new(code, mods)))
    }

    /// 0033 Task 8b: printable keys land in the composer; Enter queues the
    /// draft (no Cmd, no transcript item, no phase change — there is no
    /// session yet); the open transition then fires exactly one SendPrompt.
    #[test]
    fn pre_open_typing_queues_and_the_open_transition_submits_once() {
        let mut s = State::new(false, "m".into());
        for c in "hi there".chars() {
            pre_open_input(
                &mut s,
                Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
            );
        }
        assert_eq!(s.editor.text(), "hi there");
        assert!(!s.queued_submit, "typing alone must not queue");
        pre_open_input(
            &mut s,
            Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        );
        assert!(s.queued_submit, "Enter queues the draft");
        assert_eq!(s.editor.text(), "hi there", "the draft survives the queue");
        assert!(s.transcript.is_empty(), "nothing echoes before the session");
        assert_eq!(s.phase, Phase::Idle);

        let cmds = fire_queued_submit(&mut s);
        let prompts: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                Cmd::SendPrompt(p) => Some(p.text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(prompts, ["hi there"], "exactly one SendPrompt: {cmds:?}");
        assert!(!s.queued_submit, "the queue is one-shot");
        assert!(
            fire_queued_submit(&mut s).is_empty(),
            "a second transition fires nothing"
        );
    }

    /// An empty Enter pre-open queues nothing, and an unqueued open
    /// transition emits nothing.
    #[test]
    fn pre_open_empty_enter_never_queues() {
        let mut s = State::new(false, "m".into());
        pre_open_input(
            &mut s,
            Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        );
        assert!(!s.queued_submit);
        assert!(fire_queued_submit(&mut s).is_empty());
    }

    fn picker_state(original: &str, first_run: bool) -> State {
        let mut s = State::test_default();
        s.theme_picker = Some(ThemePicker::open(original, first_run));
        s
    }

    fn preview(name: &str) -> Cmd {
        Cmd::PreviewTheme(name.into())
    }

    fn char_key(s: &mut State, c: char) -> Vec<Cmd> {
        update(
            s,
            Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
        )
    }

    #[test]
    fn the_picker_opens_on_the_active_preset() {
        assert_eq!(ThemePicker::open("nord", false).cursor, 3);
        assert_eq!(ThemePicker::open("nope", false).cursor, 0);
        assert_eq!(ThemePicker::open("nord", true).original, "nord");
    }

    #[test]
    fn picker_moves_and_previews_each_name() {
        let mut s = picker_state("tokyo-night", true);
        assert_eq!(press(&mut s, KeyCode::Down), vec![preview("catppuccin")]);
        assert_eq!(char_key(&mut s, 'j'), vec![preview("gruvbox")]);
        assert_eq!(press(&mut s, KeyCode::Up), vec![preview("catppuccin")]);
        assert_eq!(char_key(&mut s, 'k'), vec![preview("tokyo-night")]);
        assert_eq!(s.theme_picker.as_ref().unwrap().cursor, 0);
    }

    #[test]
    fn picker_wraps_at_both_ends() {
        let mut s = picker_state("tokyo-night", false);
        assert_eq!(press(&mut s, KeyCode::Up), vec![preview("warm")]);
        assert_eq!(press(&mut s, KeyCode::Down), vec![preview("tokyo-night")]);
    }

    #[test]
    fn picker_digits_jump_and_other_digits_do_nothing() {
        let mut s = picker_state("tokyo-night", false);
        assert_eq!(char_key(&mut s, '5'), vec![preview("dracula")]);
        assert_eq!(char_key(&mut s, '1'), vec![preview("tokyo-night")]);
        assert_eq!(char_key(&mut s, '6'), vec![preview("warm")]);
        assert!(char_key(&mut s, '7').is_empty());
        assert!(char_key(&mut s, '0').is_empty());
        assert_eq!(s.theme_picker.as_ref().unwrap().cursor, 5);
    }

    #[test]
    fn picker_enter_sets_the_highlighted_name_and_closes() {
        let mut s = picker_state("tokyo-night", true);
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Down);
        let cmds = press(&mut s, KeyCode::Enter);
        assert_eq!(cmds, vec![Cmd::SetTheme("gruvbox".into())]);
        assert!(s.theme_picker.is_none());
    }

    #[test]
    fn picker_esc_restores_and_writes_only_on_first_run() {
        let mut s = picker_state("nord", false);
        press(&mut s, KeyCode::Down);
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(cmds, vec![preview("nord")]);
        assert!(s.theme_picker.is_none());

        let mut s = picker_state("tokyo-night", true);
        press(&mut s, KeyCode::Down);
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(
            cmds,
            vec![preview("tokyo-night"), Cmd::SetTheme("tokyo-night".into())]
        );
        assert!(s.theme_picker.is_none());
    }

    #[test]
    fn ctrl_c_with_the_picker_open_quits_and_sets_nothing() {
        let mut s = picker_state("tokyo-night", true);
        let cmds = ctrl(&mut s, 'c');
        assert_eq!(cmds, vec![preview("tokyo-night"), Cmd::Quit]);
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::SetTheme(_))));
    }

    #[test]
    fn ctrl_c_with_the_picker_open_while_busy_restores_the_palette() {
        let mut s = picker_state("nord", false);
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        press(&mut s, KeyCode::Down);
        let cmds = ctrl(&mut s, 'c');
        assert_eq!(cmds, vec![preview("nord"), Cmd::Cancel]);
        assert!(s.theme_picker.is_none());
    }

    #[test]
    fn ctrl_c_with_the_picker_open_when_idle_restores_then_quits() {
        let mut s = picker_state("nord", true);
        press(&mut s, KeyCode::Down);
        let cmds = ctrl(&mut s, 'c');
        assert_eq!(cmds, vec![preview("nord"), Cmd::Quit]);
    }

    #[test]
    fn a_paste_while_the_picker_is_open_never_reaches_the_composer() {
        let mut s = picker_state("tokyo-night", false);
        let cmds = update(&mut s, Msg::Paste("hello\nthere\nfriend\nnow".into()));
        assert!(cmds.is_empty());
        assert_eq!(s.editor.text(), "");
        assert!(s.theme_picker.is_some());
    }

    #[test]
    fn picker_swallows_other_keys_before_the_composer() {
        let mut s = picker_state("tokyo-night", false);
        for c in ['a', 'x', '?', '/'] {
            assert!(char_key(&mut s, c).is_empty());
        }
        press(&mut s, KeyCode::Tab);
        assert_eq!(s.editor.text(), "");
        assert!(s.theme_picker.is_some());
        assert!(!s.help_open);
    }

    #[test]
    fn pre_open_picker_returns_its_cmds_and_swallows_keys() {
        let mut s = State::new(false, "m".into());
        s.theme_picker = Some(ThemePicker::open("tokyo-night", true));
        let key = |code| Msg::Key(KeyEvent::new(code, KeyModifiers::NONE));
        assert_eq!(
            pre_open_input(&mut s, key(KeyCode::Down)),
            vec![preview("catppuccin")]
        );
        assert!(pre_open_input(&mut s, key(KeyCode::Char('z'))).is_empty());
        assert_eq!(s.editor.text(), "");
        assert_eq!(
            pre_open_input(&mut s, key(KeyCode::Enter)),
            vec![Cmd::SetTheme("catppuccin".into())]
        );
        assert!(!s.queued_submit);
        assert!(s.theme_picker.is_none());
        assert!(pre_open_input(&mut s, key(KeyCode::Char('h'))).is_empty());
        assert_eq!(s.editor.text(), "h");
    }

    fn notices(n: usize) -> Vec<TranscriptItem> {
        (0..n)
            .map(|i| TranscriptItem::Notice {
                text: i.to_string().into(),
            })
            .collect()
    }

    fn type_str(s: &mut State, text: &str) {
        for c in text.chars() {
            press(s, KeyCode::Char(c));
        }
    }

    fn ask(s: &mut State) {
        update(
            s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 7,
                summary: "run bash: rm -rf ./x".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
    }

    fn on_result(s: &mut State, kind: &str, text: Option<String>, usage: &Value) -> Vec<Cmd> {
        update(
            s,
            Msg::PromptResult {
                outcome_kind: kind.into(),
                outcome_text: text,
                usage: usage.clone(),
                finished_at: None,
            },
        )
    }

    /// A provider/transport failure must land as a loud `Error` item, never
    /// the muted `Notice` used for routine chatter — that is the whole point
    /// of surfacing it. Controlled stops stay notices.
    #[test]
    fn a_provider_error_is_a_loud_error_item_not_a_muted_notice() {
        let mut s = State::test_default();
        on_result(
            &mut s,
            "error",
            Some("the provider rejected the request (HTTP 400): invalid_request_error: dangling tool_calls".into()),
            &json!({}),
        );
        assert!(
            matches!(
                last_spoken(&s),
                Some(TranscriptItem::Error { text }) if text.contains("HTTP 400")
            ),
            "an execution error must be an Error item: {:?}",
            last_spoken(&s)
        );

        // A controlled stop is still a muted notice, not an error.
        let mut s = State::test_default();
        on_result(&mut s, "turn_limit", None, &json!({}));
        assert!(matches!(
            last_spoken(&s),
            Some(TranscriptItem::Notice { .. })
        ));
    }

    fn skill_card(summary: &str, status: ToolStatus) -> TranscriptItem {
        TranscriptItem::Tool {
            id: "t1".into(),
            name: "skill".into(),
            summary: summary.into(),
            status,
            ticks: 0,
            calls: vec![ToolCall {
                id: "t1".into(),
                ok: None,
                lines: None,
                bytes: None,
            }],
            children: Vec::new(),
            child_text: String::new(),
            progress: None,
        }
    }

    // A recorded `/<skill>` dispatch: the turn's user item plus the request.
    fn requested_skill(s: &mut State, name: &str) {
        s.transcript.push(TranscriptItem::User {
            text: format!("Load the skill `{name}`").into(),
        });
        s.pending_skill = Some(name.into());
    }

    /// The last item a turn produced, past the closing summary every
    /// `PromptResult` now appends (0061 T9).
    fn last_spoken(s: &State) -> Option<&TranscriptItem> {
        s.transcript
            .iter()
            .rev()
            .find(|i| !matches!(i, TranscriptItem::TurnSummary { .. }))
    }

    fn warned_unloaded(s: &State) -> bool {
        matches!(last_spoken(s), Some(TranscriptItem::Notice { text }) if text.contains("not loaded"))
    }

    /// 0061 T9: every turn closes with one line saying what it cost. It goes
    /// last, after the outcome notice — a full stop, not a preamble.
    #[test]
    fn a_prompt_result_appends_a_turn_summary_after_the_outcome_notice() {
        let mut s = State::test_default();
        s.transcript
            .push(TranscriptItem::User { text: "go".into() });
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: echo"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"bash","ok":true,"lines":1,"bytes":2}),
        );
        s.work_ticks = 134 * crate::anim::TICK_HZ;
        on_result(&mut s, "turn_limit", None, &json!({}));
        assert!(
            matches!(
                s.transcript.last(),
                Some(TranscriptItem::TurnSummary {
                    secs: 134,
                    calls: 1,
                    finished_at: None
                })
            ),
            "{:?}",
            s.transcript.last()
        );
        assert!(
            matches!(last_spoken(&s), Some(TranscriptItem::Notice { .. })),
            "the outcome notice comes first: {:?}",
            s.transcript
        );
        // Merged cards count every call they absorbed.
        let mut s = State::test_default();
        s.transcript
            .push(TranscriptItem::User { text: "go".into() });
        for id in ["p1", "p2", "p3"] {
            upd(
                &mut s,
                json!({"type":"tool_start","id":id,"name":"read","summary":"read app.rs"}),
            );
            upd(
                &mut s,
                json!({"type":"tool_done","id":id,"name":"read","ok":true,"lines":1,"bytes":2}),
            );
        }
        on_result(&mut s, "done", None, &json!({}));
        assert!(
            matches!(
                s.transcript.last(),
                Some(TranscriptItem::TurnSummary { calls: 3, .. })
            ),
            "{:?}",
            s.transcript.last()
        );
    }

    #[test]
    fn a_requested_skill_that_never_loaded_warns_and_is_forgotten() {
        let mut s = State::test_default();
        requested_skill(&mut s, "brainstorming");
        on_result(&mut s, "done", None, &json!({}));
        assert!(warned_unloaded(&s), "{:?}", s.transcript.last());
        assert_eq!(s.pending_skill, None);
    }

    #[test]
    fn a_loaded_skill_is_not_warned_even_when_qualified() {
        // Bare /brainstorming, model loads the plugin form — leaf-name match.
        let mut s = State::test_default();
        requested_skill(&mut s, "brainstorming");
        s.transcript.push(skill_card(
            "skill superpowers:brainstorming",
            ToolStatus::Done,
        ));
        on_result(&mut s, "done", None, &json!({}));
        assert!(!warned_unloaded(&s), "{:?}", s.transcript.last());
    }

    #[test]
    fn a_failed_skill_load_is_not_double_reported() {
        // The ✗ card is the feedback; a warning on top would be noise.
        let mut s = State::test_default();
        requested_skill(&mut s, "brainstorming");
        s.transcript
            .push(skill_card("skill brainstorming", ToolStatus::Failed));
        on_result(&mut s, "done", None, &json!({}));
        assert!(!warned_unloaded(&s), "{:?}", s.transcript.last());
    }

    #[test]
    fn an_interrupted_skill_turn_is_forgotten_without_a_warning() {
        let mut s = State::test_default();
        requested_skill(&mut s, "brainstorming");
        on_result(&mut s, "cancelled", None, &json!({}));
        assert!(!warned_unloaded(&s));
        assert_eq!(s.pending_skill, None);
    }

    #[test]
    fn the_usage_line_shows_cache_reads_and_session_totals() {
        let mut s = State::test_default();
        s.context_window = 200_000;
        let usage = |i, o, c| {
            json!({
                "input_tokens": i, "output_tokens": o,
                "cache_read_input_tokens": c, "cache_creation_input_tokens": 0
            })
        };
        on_result(&mut s, "done", None, &usage(1_000, 500, 4_000));
        on_result(&mut s, "done", None, &usage(2_000, 500, 8_000));

        let line = s.usage_line.clone().unwrap();
        assert!(line.contains("3.0k in"), "session totals: {line}");
        assert!(line.contains("1.0k out"), "{line}");
        assert!(
            line.contains("12.0k cached"),
            "cache reads must show: {line}"
        );
        assert!(!line.contains("ctx"), "the gauge is a chip: {line}");
    }

    #[test]
    fn a_two_call_turn_shows_the_last_calls_context_not_the_sum() {
        let mut s = State::test_default();
        s.context_window = 200_000;
        upd(&mut s, json!({"type": "context_used", "used": 12_000}));
        on_result(
            &mut s,
            "done",
            None,
            &json!({
                "input_tokens": 2_000, "output_tokens": 300,
                "cache_read_input_tokens": 18_000, "cache_creation_input_tokens": 2_000
            }),
        );
        assert_eq!(s.live_context, Some(12_000));
        assert_eq!(ctx_pct(s.live_context.unwrap(), s.context_window), Some(6));
    }

    #[test]
    fn a_zero_context_figure_keeps_the_last_known_one() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type": "context_used", "used": 9_000}));
        upd(&mut s, json!({"type": "context_used", "used": 0}));
        assert_eq!(s.live_context, Some(9_000));
    }

    #[test]
    fn hit_ratio_percentage_shows_when_present() {
        let mut s = State::test_default();
        s.context_window = 200_000;
        on_result(
            &mut s,
            "done",
            None,
            &json!({
                "input_tokens": 25, "output_tokens": 5,
                "cache_read_input_tokens": 50, "cache_creation_input_tokens": 25,
                "hit_ratio": 0.5
            }),
        );
        let line = s.usage_line.clone().unwrap();
        assert!(line.contains("50% hit"), "hit ratio must show: {line}");
    }

    #[test]
    fn hit_ratio_is_omitted_when_the_payload_carries_none() {
        let mut s = State::test_default();
        on_result(&mut s, "done", None, &json!({"input_tokens": 10}));
        assert!(
            !s.usage_line.as_ref().unwrap().contains("hit"),
            "no cache activity in the payload, no hit-ratio segment: {:?}",
            s.usage_line
        );
    }

    #[test]
    fn cost_shows_the_last_turns_cache_split() {
        let mut s = State::test_default();
        on_result(
            &mut s,
            "done",
            None,
            &json!({
                "input_tokens": 5, "output_tokens": 1,
                "cache_read_input_tokens": 90, "cache_creation_input_tokens": 5,
            }),
        );
        slash(&mut s, "cost");
        let text = last_notice(&s);
        assert!(text.contains("cache 90% last turn"), "{text}");
    }

    /// Cache writes accumulate like reads and surface on `/cost` always and
    /// on the strip only once nonzero (0046 D6).
    #[test]
    fn cache_writes_accumulate_and_show_once_nonzero() {
        let mut s = State::test_default();
        s.context_window = 200_000;
        let usage = |i, c, w| {
            json!({
                "input_tokens": i, "output_tokens": 1,
                "cache_read_input_tokens": c, "cache_creation_input_tokens": w
            })
        };
        on_result(&mut s, "done", None, &usage(100, 50, 0));
        let line = s.usage_line.clone().unwrap();
        assert!(
            !line.contains("written"),
            "zero writes stay off the strip: {line}"
        );
        slash(&mut s, "cost");
        assert!(
            last_notice(&s).contains("· 0 written"),
            "{}",
            last_notice(&s)
        );

        on_result(&mut s, "done", None, &usage(100, 50, 700));
        on_result(&mut s, "done", None, &usage(100, 50, 500));
        assert_eq!(s.session_usage.cache_written, 1_200);
        let line = s.usage_line.clone().unwrap();
        assert!(line.contains("1.2k written"), "{line}");
        slash(&mut s, "cost");
        assert!(
            last_notice(&s).contains("1.2k written"),
            "{}",
            last_notice(&s)
        );
    }

    /// A `cache_warm` frame (0073 D6) joins the totals and the `/cost` line;
    /// the strip is unchanged (width is scarce; the hit ratio already shows
    /// the effect).
    #[test]
    fn a_cache_warm_frame_shows_on_cost_and_not_on_the_strip() {
        let mut s = State::test_default();
        s.context_window = 200_000;
        on_result(
            &mut s,
            "done",
            None,
            &json!({
                "input_tokens": 100, "output_tokens": 1,
                "cache_read_input_tokens": 50, "cache_creation_input_tokens": 0,
            }),
        );
        let strip_before = s.usage_line.clone();
        upd(
            &mut s,
            json!({
                "type": "cache_warm",
                "usage": {"input_tokens": 0, "output_tokens": 1, "cache_read_input_tokens": 100_000, "cache_creation_input_tokens": 0},
                "cost_usd": 0.05
            }),
        );
        upd(
            &mut s,
            json!({
                "type": "cache_warm",
                "usage": {"input_tokens": 0, "output_tokens": 1, "cache_read_input_tokens": 100_000, "cache_creation_input_tokens": 0},
                "cost_usd": 0.05
            }),
        );
        assert_eq!(s.session_usage.warm_pings, 2);
        assert_eq!(
            s.session_usage.cache_read, 200_050,
            "the pings' reads join the totals"
        );
        assert_eq!(
            s.usage_line, strip_before,
            "the strip does not move on a ping"
        );
        slash(&mut s, "cost");
        let text = last_notice(&s);
        assert!(text.contains("cache kept warm 2× ($0.10)"), "{text}");
    }

    #[test]
    fn cost_omits_the_warm_segment_when_nothing_was_pinged() {
        let mut s = State::test_default();
        on_result(
            &mut s,
            "done",
            None,
            &json!({"input_tokens": 5, "output_tokens": 1}),
        );
        slash(&mut s, "cost");
        let text = last_notice(&s);
        assert!(!text.contains("kept warm"), "{text}");
    }

    #[test]
    fn cost_omits_cache_health_with_no_denominator() {
        let mut s = State::test_default();
        slash(&mut s, "cost");
        let text = last_notice(&s);
        assert!(!text.contains("% last turn"), "{text}");
    }

    #[test]
    fn the_last_turn_split_overwrites_not_accumulates() {
        let mut s = State::test_default();
        // A cold first turn followed by a warm one: the pair must describe
        // the warm turn alone, or the health line blurs exactly the
        // regression it exists to catch.
        on_result(
            &mut s,
            "done",
            None,
            &json!({"input_tokens": 100, "cache_read_input_tokens": 0}),
        );
        on_result(
            &mut s,
            "done",
            None,
            &json!({"input_tokens": 10, "cache_read_input_tokens": 90}),
        );
        assert_eq!(s.session_usage.last_input, 10);
        assert_eq!(s.session_usage.last_cache_read, 90);
    }

    #[test]
    fn cost_is_shown_only_when_the_payload_carries_it() {
        let mut s = State::test_default();
        on_result(&mut s, "done", None, &json!({"input_tokens": 10}));
        assert!(
            !s.usage_line.as_ref().unwrap().contains('$'),
            "no invented prices"
        );

        on_result(
            &mut s,
            "done",
            None,
            &json!({"input_tokens": 10, "cost_usd": 0.0123}),
        );
        assert!(s.usage_line.as_ref().unwrap().contains("$0.01"));
    }

    #[test]
    fn the_context_gauge_is_omitted_without_a_window() {
        let mut s = State::test_default();
        s.context_window = 0;
        upd(&mut s, json!({"type": "context_used", "used": 10}));
        assert_eq!(ctx_pct(s.live_context.unwrap(), s.context_window), None);
    }

    #[test]
    fn ctx_pct_caps_at_one_hundred_and_refuses_a_zero_window() {
        assert_eq!(ctx_pct(24_000, 200_000), Some(12));
        assert_eq!(ctx_pct(0, 200_000), Some(0));
        // An over-full window (compaction pending) still reads as full,
        // never as an absurd 150%.
        assert_eq!(ctx_pct(300_000, 200_000), Some(100));
        assert_eq!(ctx_pct(10, 0), None);
    }

    #[test]
    fn thinking_deltas_accumulate_into_one_item() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type": "thinking_delta", "text": "first "}));
        upd(&mut s, json!({"type": "thinking_delta", "text": "second"}));
        assert_eq!(
            s.transcript,
            vec![TranscriptItem::Thinking {
                text: "first second".into()
            }]
        );
        // Text after thinking starts a separate assistant item.
        upd(&mut s, json!({"type": "text_delta", "text": "answer"}));
        assert_eq!(s.transcript.len(), 2);
    }

    #[test]
    fn empty_thinking_deltas_create_nothing() {
        // Until R3 sends `thinking.display: "summarized"` the deltas are empty
        // — that must render as nothing, not as an empty dimmed block.
        let mut s = State::test_default();
        upd(&mut s, json!({"type": "thinking_delta", "text": ""}));
        assert!(s.transcript.is_empty());
    }

    #[test]
    fn ctrl_t_toggles_thinking_expansion() {
        let mut s = State::test_default();
        assert!(!s.thinking_expanded);
        ctrl(&mut s, 't');
        assert!(s.thinking_expanded);
        ctrl(&mut s, 't');
        assert!(!s.thinking_expanded);
    }

    /// 0061 T26: an ask or question that reached no human is a fact the model
    /// acted on. Four frames hit `on_update`'s catch-all; two of them said
    /// something the human needed to know.
    #[test]
    fn ask_denied_and_question_no_human_become_notices() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type":"ask_denied","summary":"bash: rm -rf build"}),
        );
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text })
                if text.contains("ask skipped") && text.contains("rm -rf build")),
            "{:?}",
            s.transcript.last()
        );
        upd(
            &mut s,
            json!({"type":"question_no_human","header":"Which scope?","prompt":"","options":[]}),
        );
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text })
                if text.contains("question skipped") && text.contains("Which scope?")),
            "{:?}",
            s.transcript.last()
        );
    }

    /// The other two stay dropped — telemetry with no consumer yet, and a
    /// notice each would be noise (decision 12).
    #[test]
    fn delegation_and_ledger_report_stay_dropped() {
        let mut s = State::test_default();
        let before = s.transcript.len();
        upd(&mut s, json!({"type":"delegation","runs":2}));
        upd(&mut s, json!({"type":"ledger_report","samples":1}));
        assert_eq!(s.transcript.len(), before);
    }

    /// The evaluation holds the strip until its verdict lands — or until
    /// something else says the loop moved on.
    #[test]
    fn goal_evaluating_holds_until_the_verdict() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"goal_evaluating","turn":3}));
        assert!(s.goal_evaluating);
        upd(
            &mut s,
            json!({"type":"goal_verdict","verdict":"not_yet","reason":"more to do","turns":3}),
        );
        assert!(!s.goal_evaluating);

        for clearing in [
            json!({"type":"goal_changed","goal":"something else"}),
            json!({"type":"goal_changed"}),
        ] {
            let mut s = State::test_default();
            upd(&mut s, json!({"type":"goal_evaluating","turn":1}));
            upd(&mut s, clearing);
            assert!(!s.goal_evaluating);
        }

        let mut s = State::test_default();
        upd(&mut s, json!({"type":"goal_evaluating","turn":1}));
        on_result(&mut s, "done", None, &json!({}));
        assert!(!s.goal_evaluating);
    }

    /// 0062 T3: the frame lands in state, resets the quiet clock, and clears
    /// the moment the call starts or prose arrives.
    #[test]
    fn tool_input_progress_is_held_until_the_call_starts() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        s.since_frame = 5 * crate::anim::TICK_HZ;
        update(
            &mut s,
            Msg::Update(json!({"type": "tool_input_progress", "calls": 1, "bytes": 10})),
        );
        assert_eq!(
            s.tool_input,
            Some(ToolInputProgress {
                calls: 1,
                bytes: 10
            })
        );
        assert_eq!(s.since_frame, 0, "a wire frame resets the quiet clock");
        assert!(
            matches!(s.phase, Phase::Sampling { .. }),
            "liveness never moves the phase"
        );
        update(
            &mut s,
            Msg::Update(
                json!({"type": "tool_start", "id": "t1", "name": "read", "summary": "read x"}),
            ),
        );
        assert_eq!(s.tool_input, None);

        update(
            &mut s,
            Msg::Update(json!({"type": "tool_input_progress", "calls": 1, "bytes": 10})),
        );
        update(
            &mut s,
            Msg::Update(json!({"type": "text_delta", "text": "hi"})),
        );
        assert_eq!(
            s.tool_input, None,
            "prose after a call means the input finished"
        );
    }

    /// 0061 T25: liveness lands on the card and nowhere else — it is not a
    /// `text_delta`, and the strip already follows the cards.
    #[test]
    fn tool_progress_lands_on_its_card_without_touching_the_phase() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: cargo build"}),
        );
        let phase = s.phase.clone();
        upd(
            &mut s,
            json!({"type":"tool_progress","id":"p1","name":"bash","tail":"Compiling hotl","lines":12,"bytes":480}),
        );
        assert_eq!(s.phase, phase, "progress moved the phase");
        let Some(TranscriptItem::Tool { progress, .. }) = s.transcript.last() else {
            panic!("the card is the last item")
        };
        let pr = progress.clone().expect("the tail landed");
        assert_eq!(pr.tail, "Compiling hotl");
        assert_eq!((pr.lines, pr.bytes), (12, 480));
    }

    /// An agent card's second row is its own account of itself; a child's
    /// bash tail has no place on it (0061 decision 3).
    #[test]
    fn tool_progress_on_an_agent_card_is_ignored() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"s1","name":"spawn","summary":"spawn survey"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_progress","id":"s1","name":"spawn","tail":"anything","lines":1,"bytes":1}),
        );
        let Some(TranscriptItem::Tool { progress, .. }) = s.transcript.last() else {
            panic!("the card is the last item")
        };
        assert!(progress.is_none());
    }

    /// The tail row gives way to the result row when the tool settles.
    #[test]
    fn tool_done_clears_progress() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: cargo build"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_progress","id":"p1","name":"bash","tail":"Compiling","lines":1,"bytes":9}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"bash","ok":true,"lines":1,"bytes":9}),
        );
        let Some(TranscriptItem::Tool { progress, .. }) = s.transcript.last() else {
            panic!("the card is the last item")
        };
        assert!(progress.is_none());
    }

    /// A tool that is printing is not a session that has gone quiet.
    #[test]
    fn a_tool_progress_frame_counts_as_activity() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: cargo build"}),
        );
        s.since_frame = 30 * crate::anim::TICK_HZ;
        upd(
            &mut s,
            json!({"type":"tool_progress","id":"p1","name":"bash","tail":"Compiling","lines":1,"bytes":9}),
        );
        assert_eq!(s.since_frame, 0);
    }

    /// 0061 T24: a call waiting on the subprocess budget gets a parked card
    /// that its own `tool_start` promotes — the same card, not a second one.
    #[test]
    fn a_tool_queued_frame_parks_a_queued_card_that_its_tool_start_promotes() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_queued","id":"p1","name":"bash","summary":"bash: cargo test","ahead":2}),
        );
        assert_eq!(
            tool_statuses(&s),
            vec![("p1".into(), ToolStatus::Queued { ahead: 2 })]
        );
        assert!(
            matches!(s.phase, Phase::Sampling { .. }),
            "a queued card is not a running tool: {:?}",
            s.phase
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: cargo test"}),
        );
        assert_eq!(
            tool_statuses(&s),
            vec![("p1".into(), ToolStatus::Running)],
            "one card, promoted"
        );
        assert!(matches!(s.phase, Phase::Tool { .. }));
    }

    /// No clock and no place on the strip: nothing has started.
    #[test]
    fn a_queued_card_never_ticks_or_enters_the_strip() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_queued","id":"p1","name":"bash","summary":"bash: ls","ahead":0}),
        );
        update(&mut s, Msg::Tick);
        update(&mut s, Msg::Tick);
        let Some(TranscriptItem::Tool { ticks, .. }) = s.transcript.last() else {
            panic!("the queued card is the last item")
        };
        assert_eq!(*ticks, 0, "a parked card has no clock");
        assert!(running_cards(&s).is_empty(), "it is not running");
    }

    /// Promoting at the tail would reorder the transcript around whatever
    /// landed while the call waited.
    #[test]
    fn a_queued_card_promotes_in_place_not_at_the_tail() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_queued","id":"p1","name":"bash","summary":"bash: cargo test","ahead":0}),
        );
        upd(&mut s, json!({"type":"text_delta","text":"meanwhile"}));
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: cargo test"}),
        );
        assert_eq!(tool_statuses(&s).len(), 1, "no second card");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Assistant { .. })),
            "the prose that landed while it waited stays last: {:?}",
            s.transcript.last()
        );
    }

    /// 0061 T23 (tracker #35): the fold blocks the actor for a hook and a
    /// model call, and until now emitted nothing until it was over.
    #[test]
    fn a_compacting_frame_sets_the_fold_flag_and_compacted_clears_it() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"compacting","items":42}));
        assert!(s.compacting);
        upd(&mut s, json!({"type":"compacted","degraded":false}));
        assert!(!s.compacting);
    }

    #[test]
    fn cleared_and_the_prompt_result_also_clear_the_fold_flag() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"compacting","items":4}));
        upd(&mut s, json!({"type":"cleared","count":2}));
        assert!(!s.compacting);

        let mut s = State::test_default();
        upd(&mut s, json!({"type":"compacting","items":4}));
        on_result(&mut s, "done", None, &json!({}));
        assert!(!s.compacting);
    }

    /// 0071 T6: every phase change the terminal title reports, OSC 7501
    /// reports too, with the spec's vocabulary.
    #[test]
    fn every_set_title_site_also_reports_a_program_status() {
        use crate::program_status::{Kind, ProgramState, ProgramStatus};
        fn status(cmds: &[Cmd]) -> ProgramStatus {
            let mut found = cmds.iter().filter_map(|c| match c {
                Cmd::ProgramStatus(s) => Some(s.clone()),
                _ => None,
            });
            let s = found.next().expect("a program status beside the title");
            assert!(found.next().is_none(), "exactly one per batch");
            assert!(
                cmds.iter().any(|c| matches!(c, Cmd::SetTitle(_))),
                "it rides beside the title: {cmds:?}"
            );
            s
        }
        let mut s = State::test_default();
        s.session_name = Some("fix-auth".into());
        let st = status(&type_and_submit(&mut s, "go"));
        assert_eq!(st.state, ProgramState::Working);
        assert_eq!(st.msg.as_deref(), Some("fix-auth"));
        let st = status(&update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 1,
                summary: "bash: rm".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        ));
        assert_eq!(
            (st.state, st.kind),
            (ProgramState::Blocked, Some(Kind::Permission))
        );
        let st = status(&press(&mut s, KeyCode::Char('y')));
        assert_eq!(st.state, ProgramState::Working);
        let st = status(&update(
            &mut s,
            Msg::QuestionRequest {
                req_id: 2,
                question: Question {
                    header: "Scope".into(),
                    prompt: "How far?".into(),
                    options: vec![QuestionOption {
                        label: "MVP".into(),
                        description: None,
                    }],
                    multi: false,
                },
            },
        ));
        assert_eq!(
            (st.state, st.kind),
            (ProgramState::Blocked, Some(Kind::Question))
        );
        let st = status(&press(&mut s, KeyCode::Char('1')));
        assert_eq!(st.state, ProgramState::Working);
        let st = status(&update(
            &mut s,
            Msg::EgressRequest {
                req_id: 3,
                host: "example.com".into(),
            },
        ));
        assert_eq!(
            (st.state, st.kind),
            (ProgramState::Blocked, Some(Kind::Permission))
        );
        let st = status(&press(&mut s, KeyCode::Char('y')));
        assert_eq!(st.state, ProgramState::Working);
        let st = status(&on_result(&mut s, "done", None, &json!({})));
        assert_eq!(st.state, ProgramState::Done);
        type_and_submit(&mut s, "again");
        let st = status(&on_result(&mut s, "error", Some("boom".into()), &json!({})));
        assert_eq!(st.state, ProgramState::Error);
        type_and_submit(&mut s, "once more");
        press(&mut s, KeyCode::Esc); // Insert → Normal
        press(&mut s, KeyCode::Esc); // interrupt
        let st = status(&press(&mut s, KeyCode::Esc)); // detach: control is yours
        assert_eq!(st.state, ProgramState::Idle);
        assert_eq!(st.kind, None);
    }

    /// 0071 T5: `/btw` sends the aside and parks a faint strip segment; the
    /// answer lands as a card and clears it; a bare `/btw` prints usage.
    #[test]
    fn slash_btw_sends_an_aside_and_parks_a_strip_segment() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        let cmds = slash(&mut s, "btw what does this return?");
        assert!(
            matches!(&cmds[..], [Cmd::Aside(q)] if q == "what does this return?"),
            "{cmds:?}"
        );
        assert_eq!(
            s.aside_pending.as_ref().map(|(q, _)| q.as_str()),
            Some("what does this return?")
        );
        for _ in 0..(3 * crate::anim::TICK_HZ) {
            update(&mut s, Msg::Tick);
        }
        assert!(
            crate::anim::strip_segments(&s)
                .iter()
                .any(|g| g.text == "aside · 3s"),
            "{:?}",
            crate::anim::strip_segments(&s)
        );
    }

    #[test]
    fn an_aside_result_lands_as_a_card_and_clears_the_segment() {
        let mut s = State::test_default();
        slash(&mut s, "btw why?");
        upd(
            &mut s,
            json!({"type":"aside_result","question":"why?","text":"because","usage":{"input_tokens":4,"output_tokens":1}}),
        );
        assert!(s.aside_pending.is_none());
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::Aside { question, text }) if question == "why?" && text.as_str() == "because"
        ));
        assert_eq!((s.session_usage.input, s.session_usage.output), (4, 1));
        slash(&mut s, "btw again?");
        upd(
            &mut s,
            json!({"type":"aside_failed","question":"again?","reason":"timed out"}),
        );
        assert!(s.aside_pending.is_none());
        assert_eq!(last_notice(&s), "aside failed — timed out");
    }

    #[test]
    fn a_bare_btw_prints_usage() {
        let mut s = State::test_default();
        let cmds = slash(&mut s, "btw");
        assert!(cmds.is_empty());
        assert!(last_notice(&s).starts_with("usage: /btw <question>"));
        assert!(s.aside_pending.is_none());
    }

    /// 0065 T9: the worktree branch rides the title between the name and the
    /// phase suffix — and alone after `hotl` when the session has no name.
    #[test]
    fn title_carries_the_branch_between_name_and_phase() {
        let mut s = State::test_default();
        s.session_branch = Some("fix-auth".into());
        assert_eq!(title(&s, " — working"), "hotl ⎇ fix-auth — working");
        s.session_name = Some("fix-auth".into());
        assert_eq!(
            title(&s, " — working"),
            "hotl · fix-auth ⎇ fix-auth — working"
        );
        assert_eq!(title(&s, ""), "hotl · fix-auth ⎇ fix-auth");
        s.session_branch = None;
        assert_eq!(title(&s, ""), "hotl · fix-auth");
    }

    /// 0071 T4: the badge and the terminal title show the generated title
    /// only while the session has no name; the call's spend joins the totals.
    #[test]
    fn session_titled_fills_the_badge_unless_the_session_is_named() {
        let mut s = State::test_default();
        let cmds = upd(
            &mut s,
            json!({"type":"session_titled","title":"Fix the auth flow","usage":{"input_tokens":10,"output_tokens":5}}),
        );
        assert_eq!(s.session_title.as_deref(), Some("Fix the auth flow"));
        assert_eq!(title(&s, ""), "hotl · Fix the auth flow");
        assert!(
            matches!(&cmds[..], [Cmd::SetTitle(t), Cmd::ProgramStatus(_)] if t == "hotl · Fix the auth flow")
        );
        assert_eq!((s.session_usage.input, s.session_usage.output), (10, 5));
        slash(&mut s, "status");
        assert!(last_notice(&s).starts_with("title: Fix the auth flow (auto) ·"));

        let mut named = State::test_default();
        named.session_name = Some("fix-auth".into());
        let cmds = upd(
            &mut named,
            json!({"type":"session_titled","title":"Generated","usage":{}}),
        );
        assert!(cmds.is_empty(), "a name outranks: {cmds:?}");
        assert_eq!(title(&named, ""), "hotl · fix-auth");
        // An unusable title: no key, only the spend.
        let mut s2 = State::test_default();
        upd(
            &mut s2,
            json!({"type":"session_titled","usage":{"input_tokens":3}}),
        );
        assert_eq!(s2.session_title, None);
        assert_eq!(s2.session_usage.input, 3);
    }

    /// 0071 T2: a stall retry takes back the answer, never the reasoning
    /// that streamed — it is still true, and the notice says why there will
    /// be a second block.
    #[test]
    fn a_thinking_stall_retry_keeps_the_streamed_reasoning_on_screen() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"thinking_delta","text":"let me reason"}),
        );
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"thinking block stalled for 120s","discarded_partial":false}),
        );
        assert!(
            s.transcript
                .iter()
                .any(|i| matches!(i, TranscriptItem::Thinking { text } if text.as_str() == "let me reason")),
            "{:?}",
            s.transcript
        );
        // Even a discarding retry leaves a thinking item alone.
        upd(
            &mut s,
            json!({"type":"retrying","attempt":2,"reason":"x","discarded_partial":true}),
        );
        assert!(s
            .transcript
            .iter()
            .any(|i| matches!(i, TranscriptItem::Thinking { .. })));
        assert_eq!(last_notice(&s), "retrying (attempt 2) — x");
    }

    /// 0071 T1: the retry notice names the request id when there is one —
    /// what the owner pastes into a support ticket.
    #[test]
    fn a_retry_notice_names_the_request_id() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"HTTP 529: overloaded","request_id":"req_abc"}),
        );
        assert_eq!(
            last_notice(&s),
            "retrying (attempt 1) — HTTP 529: overloaded · request-id req_abc"
        );
        upd(
            &mut s,
            json!({"type":"retrying","attempt":2,"reason":"HTTP 529: overloaded"}),
        );
        assert_eq!(
            last_notice(&s),
            "retrying (attempt 2) — HTTP 529: overloaded"
        );
    }

    /// 0061 T22: a backoff parks a countdown, and the first frame that proves
    /// the re-send landed clears it.
    #[test]
    fn a_retrying_frame_parks_a_countdown_that_the_next_delta_clears() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"retrying","attempt":2,"max":5,"reason":"HTTP 429: slow","delay_ms":4000,"status":429}),
        );
        let retry = s.retry.clone().expect("the backoff parked");
        assert_eq!(retry.attempt, 2);
        assert_eq!(retry.max, Some(5));
        assert_eq!(retry.status, "HTTP 429");
        assert_eq!(retry.delay_ticks, Some(4 * crate::anim::TICK_HZ));
        upd(&mut s, json!({"type":"text_delta","text":"back"}));
        assert!(s.retry.is_none(), "the delta proved the re-send landed");

        // A thinking delta counts too.
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"stream idle for 300s"}),
        );
        let retry = s.retry.clone().expect("the backoff parked");
        assert_eq!(retry.max, None);
        assert_eq!(
            retry.status, "stream idle for 300s",
            "no status, the reason"
        );
        assert_eq!(retry.delay_ticks, None, "an older peer sends no delay");
        upd(&mut s, json!({"type":"thinking_delta","text":"mm"}));
        assert!(s.retry.is_none());
    }

    #[test]
    fn a_tool_start_clears_the_retry() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"boom"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: ls"}),
        );
        assert!(s.retry.is_none());
    }

    /// The countdown rides the same clock everything else does: it advances
    /// only while a turn runs.
    #[test]
    fn retry_ticks_advance_only_while_running() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"boom"}),
        );
        update(&mut s, Msg::Tick);
        assert_eq!(s.retry.as_ref().unwrap().ticks, 1);
        s.phase = Phase::Idle;
        update(&mut s, Msg::Tick);
        assert_eq!(s.retry.as_ref().unwrap().ticks, 1, "idle ticks nothing");
    }

    /// 0061 T21: thinking is not writing. `enter_streaming` on a thinking
    /// delta put the strip on `writing · ~0 tok` for the whole reasoning pass,
    /// because `Streaming.chars` counts Assistant text only.
    #[test]
    fn thinking_deltas_keep_the_sampling_phase() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 5 };
        upd(&mut s, json!({"type":"thinking_delta","text":"mulling"}));
        assert_eq!(
            s.phase,
            Phase::Sampling { ticks: 5 },
            "the clock kept running"
        );
    }

    /// A model that thinks again after writing goes back to thinking.
    #[test]
    fn thinking_after_writing_returns_to_sampling() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(&mut s, json!({"type":"text_delta","text":"half an answer"}));
        assert!(matches!(s.phase, Phase::Streaming { .. }));
        upd(&mut s, json!({"type":"thinking_delta","text":"wait"}));
        assert!(matches!(s.phase, Phase::Sampling { .. }), "{:?}", s.phase);
        // A tool phase with a running card is not disturbed (0049 T1b).
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"bash: ls"}),
        );
        upd(&mut s, json!({"type":"thinking_delta","text":"wait"}));
        assert!(matches!(s.phase, Phase::Tool { .. }), "{:?}", s.phase);
    }

    /// 0061 T20: the strip and the hint both say it now, so a transcript item
    /// saying it a third time is noise the answer has to scroll past.
    #[test]
    fn an_interrupt_pushes_no_notice() {
        for key in [KeyCode::Esc, KeyCode::Char('c')] {
            let mut s = State::test_default();
            s.phase = Phase::Streaming { ticks: 0, chars: 0 };
            let before = s.transcript.len();
            if key == KeyCode::Esc {
                press(&mut s, KeyCode::Esc); // Insert → Normal (0042 D2)
                press(&mut s, KeyCode::Esc);
            } else {
                ctrl(&mut s, 'c');
            }
            assert!(s.interrupt_sent, "{key:?}");
            assert_eq!(s.transcript.len(), before, "{key:?} pushed a notice");
        }
        // The detach notice stays: control changing hands is a fact about the
        // session, not a repeat of the strip.
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Esc);
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { .. })),
            "{:?}",
            s.transcript.last()
        );
    }

    /// 0061 T19: anything off the wire is proof the engine is alive, whatever
    /// it said — so every wire-borne message restarts the gap.
    #[test]
    fn every_wire_message_resets_the_quiet_gap() {
        let msgs = || {
            vec![
                Msg::Update(json!({"type":"text_delta","text":"hi"})),
                Msg::PermissionRequest {
                    shell: None,
                    session_grant: None,
                    req_id: 1,
                    summary: "bash: ls".into(),
                    protected_why: None,
                    diff: Vec::new(),
                },
                Msg::QuestionRequest {
                    req_id: 2,
                    question: Question {
                        header: "which?".into(),
                        prompt: "pick".into(),
                        options: Vec::new(),
                        multi: false,
                    },
                },
                Msg::EgressRequest {
                    req_id: 3,
                    host: "example.com".into(),
                },
                Msg::PromptResult {
                    outcome_kind: "done".into(),
                    outcome_text: None,
                    usage: json!({}),
                    finished_at: None,
                },
                Msg::SteerRejected { why: "no".into() },
            ]
        };
        for msg in msgs() {
            let mut s = State::test_default();
            s.since_frame = 5 * crate::anim::TICK_HZ;
            update(&mut s, msg);
            assert_eq!(s.since_frame, 0, "a wire frame left the gap running");
        }
        // A key press is not the engine speaking.
        let mut s = State::test_default();
        s.since_frame = 5 * crate::anim::TICK_HZ;
        ctrl(&mut s, 'o');
        assert_eq!(s.since_frame, 5 * crate::anim::TICK_HZ);
    }

    /// Waiting on you is not the engine being quiet, and neither is idle.
    #[test]
    fn the_quiet_gap_grows_only_while_a_turn_runs() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        update(&mut s, Msg::Tick);
        assert_eq!(s.since_frame, 1);
        s.phase = Phase::Idle;
        update(&mut s, Msg::Tick);
        assert_eq!(s.since_frame, 1, "idle ticks nothing");
        s.modals.push_back(Modal::Ask(AskModal {
            shell: None,
            session_grant: None,
            req_id: 1,
            summary: "bash: ls".into(),
            protected_why: None,
            input: String::new(),
            denying: false,
            diff_open: false,
            diff: Vec::new(),
            turn_bound: true,
            shown_ms: 0,
        }));
        update(&mut s, Msg::Tick);
        assert_eq!(s.since_frame, 1, "an ask ticks nothing");
    }

    /// A new turn's silence starts at the send, not at the last frame of the
    /// turn before it.
    #[test]
    fn submit_restarts_the_quiet_gap() {
        let mut s = State::test_default();
        s.since_frame = 30 * crate::anim::TICK_HZ;
        for c in "go".chars() {
            update(
                &mut s,
                Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
            );
        }
        update(
            &mut s,
            Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        );
        assert_eq!(s.since_frame, 0);
    }

    /// 0061 T7: the twin of Ctrl-T for work.
    #[test]
    fn ctrl_o_toggles_tool_expansion() {
        let mut s = State::test_default();
        assert!(!s.tools_expanded);
        ctrl(&mut s, 'o');
        assert!(s.tools_expanded);
        ctrl(&mut s, 'o');
        assert!(!s.tools_expanded);
    }

    /// `Editor::handle` swallows every Ctrl chord it does not itself bind, so
    /// the toggle has to be caught above it — including mid-draft.
    #[test]
    fn ctrl_o_is_intercepted_above_the_editor_in_insert_mode() {
        let mut s = State::test_default();
        for c in "cargo".chars() {
            update(
                &mut s,
                Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)),
            );
        }
        ctrl(&mut s, 'o');
        assert!(s.tools_expanded, "the editor ate the chord");
        assert_eq!(s.editor.text(), "cargo", "the draft survived");
    }

    #[test]
    fn a_modal_transition_clears_the_editor_search() {
        let mut s = State::test_default();
        s.editor.load_history(vec!["cargo test".into()]);
        s.editor
            .handle(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(s.editor.search_prompt().is_some());
        update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 1,
                summary: "write ./x".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        assert!(
            s.editor.search_prompt().is_none(),
            "search survived the ask"
        );
    }

    #[test]
    fn mode_changed_updates_the_badge_state() {
        let mut s = State::test_default();
        assert_eq!(s.mode, "ask");
        upd(&mut s, json!({"type": "mode_changed", "mode": "auto"}));
        assert_eq!(s.mode, "auto");
    }

    #[test]
    fn a_multiline_paste_fires_no_turns() {
        let mut s = State::new(false, "m".into());
        let cmds = update(&mut s, Msg::Paste("a\nb\nc\nd".into()));
        assert!(cmds.is_empty(), "paste must not emit SendPrompt: {cmds:?}");
        // 3+ lines compact to a token; the content parks in the side table.
        assert_eq!(s.editor.text(), "[Pasted text #1 +4 lines]");
        assert_eq!(
            s.attachments,
            vec![paste::Attachment::Paste {
                text: "a\nb\nc\nd".into(),
                lines: 4
            }]
        );
        assert_eq!(s.phase, Phase::Idle);
        assert!(s.transcript.is_empty());
    }

    #[test]
    fn a_two_line_paste_stays_literal() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("a\nb".into()));
        assert_eq!(s.editor.text(), "a\nb");
        assert!(s.attachments.is_empty());
    }

    #[test]
    fn an_image_path_paste_compacts_to_a_token() {
        let mut s = State::new(false, "m".into());
        // The dropped form: escaped space, trailing space — one smoke case;
        // the full form table lives in paste.rs.
        update(&mut s, Msg::Paste("/tmp/My\\ Shot.png ".into()));
        assert_eq!(s.editor.text(), "[Image #1]");
        assert_eq!(
            s.attachments,
            vec![paste::Attachment::Image {
                path: "/tmp/My Shot.png".into(),
                media_type: "image/png".into()
            }]
        );
    }

    #[test]
    fn submit_expands_pastes_ships_image_paths_and_clears_the_table() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/tmp/shot.png".into()));
        type_str(&mut s, " and ");
        update(&mut s, Msg::Paste("x\ny\nz".into()));
        let cmds = press(&mut s, KeyCode::Enter);
        // Transcript shows what the human typed, tokens and all.
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::User { text })
                if text == "[Image #1] and [Pasted text #1 +3 lines]"
        ));
        // History gets the fully-expanded bytes; the wire gets paste content
        // plus the image path with data unfilled (the runtime seam's job).
        let [Cmd::AppendHistory(h), Cmd::SendPrompt(p), Cmd::SetTitle(_), Cmd::ProgramStatus(_)] =
            &cmds[..]
        else {
            panic!("unexpected cmds: {cmds:?}");
        };
        assert_eq!(h, "/tmp/shot.png and x\ny\nz");
        assert_eq!(p.text, "[Image #1] and x\ny\nz");
        assert_eq!(p.images.len(), 1);
        assert_eq!(p.images[0].path, "/tmp/shot.png");
        assert_eq!(p.images[0].data, None);
        assert!(s.attachments.is_empty(), "the table dies with the draft");
    }

    #[test]
    fn recalling_an_image_prompt_replays_the_path_not_a_dead_token() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/tmp/shot.png".into()));
        type_str(&mut s, " what is this?");
        press(&mut s, KeyCode::Enter);
        // Up recalls the EXPANDED prompt, so a re-submit is self-contained.
        press(&mut s, KeyCode::Up);
        assert_eq!(s.editor.text(), "/tmp/shot.png what is this?");
    }

    #[test]
    fn markers_number_per_kind_and_reset_after_submit() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/a/1.png".into()));
        update(&mut s, Msg::Paste("l1\nl2\nl3".into()));
        update(&mut s, Msg::Paste("/a/2.png".into()));
        assert_eq!(
            s.editor.text(),
            "[Image #1][Pasted text #1 +3 lines][Image #2]"
        );
        press(&mut s, KeyCode::Enter);
        // A fresh draft numbers from #1 again.
        update(&mut s, Msg::Paste("/a/3.png".into()));
        assert_eq!(s.editor.text(), "[Image #1]");
        assert_eq!(s.attachments.len(), 1);
    }

    #[test]
    fn a_mangled_token_submits_literally_and_drops_the_orphan() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/a/b.png".into()));
        // The human deletes a char INSIDE the token (backspace at its end
        // would swallow it whole — that path has its own vim.rs test).
        s.editor.cursor_to((0, 9));
        press(&mut s, KeyCode::Backspace);
        let cmds = press(&mut s, KeyCode::Enter);
        let Some(Cmd::SendPrompt(p)) = cmds.iter().find(|c| matches!(c, Cmd::SendPrompt(_))) else {
            panic!("expected a prompt: {cmds:?}");
        };
        assert_eq!(p.text, "[Image #]");
        assert!(p.images.is_empty(), "the orphan must not ship");
    }

    #[test]
    fn backspace_swallows_a_token_only_while_its_attachment_lives() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/tmp/shot.png".into()));
        assert_eq!(s.editor.text(), "[Image #1]");
        press(&mut s, KeyCode::Backspace);
        assert_eq!(s.editor.text(), "", "a live token deletes whole");

        // Same grammar, no side-table entry: one char, like any other prose.
        type_str(&mut s, "why does it render [Image #2]");
        press(&mut s, KeyCode::Backspace);
        assert_eq!(s.editor.text(), "why does it render [Image #2");
    }

    #[test]
    fn normal_submit_syncs_live_tokens_so_a_stale_look_alike_stays_prose() {
        // Without the sync-after-clear in the non-empty Submit arm, the
        // live set would still hold "[Image #1]" from the paste and the
        // whole re-typed token below would get swallowed instead of one char.
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/tmp/shot.png".into()));
        press(&mut s, KeyCode::Enter);
        assert!(s.attachments.is_empty());
        type_str(&mut s, "why does it render [Image #1]");
        press(&mut s, KeyCode::Backspace);
        assert_eq!(s.editor.text(), "why does it render [Image #1");
    }

    #[test]
    fn empty_submit_syncs_live_tokens_so_a_stale_look_alike_stays_prose() {
        // Same discriminator, via the empty-buffer Submit arm: swallow the
        // token (buffer empties, `attachments` still holds it), submit the
        // empty buffer, then confirm a re-typed look-alike is just prose.
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/tmp/shot.png".into()));
        press(&mut s, KeyCode::Backspace);
        assert_eq!(s.editor.text(), "");
        assert_eq!(s.attachments.len(), 1);
        press(&mut s, KeyCode::Enter);
        assert!(s.attachments.is_empty());
        type_str(&mut s, "why does it render [Image #1]");
        press(&mut s, KeyCode::Backspace);
        assert_eq!(s.editor.text(), "why does it render [Image #1");
    }

    #[test]
    fn a_steer_carries_images_identically() {
        let mut s = State::new(false, "m".into());
        s.phase = Phase::Sampling { ticks: 0 };
        update(&mut s, Msg::Paste("/a/b.png".into()));
        let cmds = press(&mut s, KeyCode::Enter);
        let [Cmd::SendSteer(p)] = &cmds[..] else {
            panic!("expected a steer: {cmds:?}");
        };
        assert_eq!(p.text, "[Image #1]");
        assert_eq!(p.images[0].path, "/a/b.png");
    }

    #[test]
    fn an_empty_submit_clears_stale_attachments() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/a/b.png".into()));
        // Delete the whole token, then submit the empty buffer.
        for _ in 0.."[Image #1]".len() {
            press(&mut s, KeyCode::Backspace);
        }
        press(&mut s, KeyCode::Enter);
        assert!(s.attachments.is_empty());
    }

    #[test]
    fn editor_roundtrip_keeps_attachments() {
        let mut s = State::new(false, "m".into());
        update(&mut s, Msg::Paste("/a/b.png".into()));
        // `$EDITOR` replaces the whole buffer via set_text; the token
        // survives textually and the side table lives in State, so the
        // attachment still ships at submit.
        let cmds = update(
            &mut s,
            Msg::EditorDone(Ok(Some("look: [Image #1] please".into()))),
        );
        assert!(cmds.is_empty(), "{cmds:?}");
        let cmds = press(&mut s, KeyCode::Enter);
        let Some(Cmd::SendPrompt(p)) = cmds.iter().find(|c| matches!(c, Cmd::SendPrompt(_))) else {
            panic!("expected a prompt: {cmds:?}");
        };
        assert_eq!(p.images.len(), 1);
        assert_eq!(p.images[0].path, "/a/b.png");
    }

    #[test]
    fn page_keys_scroll_the_transcript_without_vim_mode() {
        // The regression: scroll used to be reachable only from vim Normal
        // mode, which `[behavior] vim_mode = false` (the default) makes
        // unreachable.
        let mut s = State::new(false, "m".into());
        s.transcript = notices(30);
        s.viewport = crate::scroll::Viewport {
            total_rows: 30,
            height: 10,
        };
        press(&mut s, KeyCode::PageUp);
        assert_eq!(s.scroll, Scroll::Row(11));
        press_mod(&mut s, KeyCode::Home, KeyModifiers::CONTROL);
        assert_eq!(s.scroll, Scroll::Row(0));
        press_mod(&mut s, KeyCode::End, KeyModifiers::CONTROL);
        assert_eq!(s.scroll, Scroll::Follow);
        press(&mut s, KeyCode::PageDown);
        assert_eq!(s.scroll, Scroll::Follow);
        assert!(s.editor.text().is_empty(), "scroll keys must not type");
    }

    #[test]
    fn bare_home_and_end_are_line_motions_not_scroll() {
        let mut s = State::new(false, "m".into());
        s.transcript = notices(30);
        s.editor.set_text("hello world");
        press(&mut s, KeyCode::Home);
        assert_eq!(s.editor.cursor(), (0, 0));
        assert_eq!(s.scroll, Scroll::Follow, "bare Home must not scroll");
        press(&mut s, KeyCode::End);
        assert_eq!(s.editor.cursor(), (0, 11));
    }

    #[test]
    fn prompt_echoes_immediately_and_enters_sampling() {
        let mut s = State::test_default();
        type_str(&mut s, "hello");
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::User { text }) if text == "hello")
        );
        assert!(matches!(s.phase, Phase::Sampling { .. }));
        assert!(matches!(
            cmds[..],
            [
                Cmd::AppendHistory(_),
                Cmd::SendPrompt(_),
                Cmd::SetTitle(_),
                Cmd::ProgramStatus(_)
            ]
        ));
    }

    fn live_card(s: &mut State) {
        upd(
            s,
            json!({"type":"plan_presented","summary":"x","nodes":[
                {"content":"a","status":"pending"}]}),
        );
    }

    #[test]
    fn tab_then_a_approves_the_plan() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type":"plan_presented","summary":"swap the parser","path":"/p/current.md",
                   "nodes":[
                       {"content":"write the lexer","status":"pending",
                        "validate_cmd":"cargo test -p lex","id":"n1"},
                       {"content":"wire it up","status":"pending","dependencies":["n1"]}]}),
        );
        let Some(TranscriptItem::Plan(plan)) = s.transcript.last() else {
            panic!("no plan card: {:?}", s.transcript);
        };
        assert!(plan.live);
        assert_eq!(plan.summary, "swap the parser");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].proof.as_deref(), Some("cargo test -p lex"));
        assert_eq!(plan.steps[1].after, vec!["n1".to_string()]);
        assert_eq!(plan.path.as_deref(), Some("/p/current.md"));

        assert!(press(&mut s, KeyCode::Tab).is_empty());
        assert_eq!(focus(&s), Focus::PlanCard);
        let cmds = press(&mut s, KeyCode::Char('a'));
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::SetPlan(false))),
            "approve must leave plan mode: {cmds:?}"
        );
        let Some(Cmd::SendPrompt(p)) = cmds.iter().find(|c| matches!(c, Cmd::SendPrompt(_))) else {
            panic!("approve must send the implement prompt: {cmds:?}");
        };
        assert_eq!(p.text, PLAN_APPROVED_PROMPT);
        assert!(live_plan(&s).is_none(), "an answered card keeps no keys");
        assert!(!s.plan_focus);
        assert_eq!(focus(&s), Focus::Editor);
        // …and the key is an ordinary character again.
        press(&mut s, KeyCode::Char('a'));
        assert_eq!(s.editor.text(), "a");
    }

    #[test]
    fn upper_case_a_approves_the_plan_with_focus() {
        let mut s = State::test_default();
        live_card(&mut s);
        press(&mut s, KeyCode::Tab);
        let cmds = press(&mut s, KeyCode::Char('A'));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::SetPlan(false))));
        assert!(live_plan(&s).is_none());
    }

    #[test]
    fn tab_then_r_revises_the_plan() {
        let mut s = State::test_default();
        live_card(&mut s);
        press(&mut s, KeyCode::Tab);
        let cmds = press(&mut s, KeyCode::Char('r'));
        assert!(cmds.is_empty(), "revise sends nothing: {cmds:?}");
        assert!(live_plan(&s).is_none());
        assert!(!s.plan_focus);
        assert!(s.transcript.iter().any(|i| matches!(i,
            TranscriptItem::Notice { text } if text.starts_with("revising"))));
        assert_eq!(s.editor.text(), "");
    }

    #[test]
    fn a_reply_starting_with_a_does_not_approve_the_plan() {
        let mut s = State::test_default();
        live_card(&mut s);
        let mut cmds = Vec::new();
        for c in "add tests too".chars() {
            cmds.extend(press(&mut s, KeyCode::Char(c)));
        }
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::SetPlan(_))),
            "{cmds:?}"
        );
        assert_eq!(s.editor.text(), "add tests too");
        assert!(live_plan(&s).is_some(), "the card is still waiting");
    }

    #[test]
    fn a_reply_starting_with_r_does_not_dismiss_the_plan() {
        let mut s = State::test_default();
        live_card(&mut s);
        let mut cmds = Vec::new();
        for c in "rename the step".chars() {
            cmds.extend(press(&mut s, KeyCode::Char(c)));
        }
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.editor.text(), "rename the step");
        assert!(live_plan(&s).is_some(), "the card is still waiting");
    }

    #[test]
    fn any_other_key_gives_focus_back_and_types_nothing() {
        let mut s = State::test_default();
        live_card(&mut s);
        press(&mut s, KeyCode::Tab);
        assert!(press(&mut s, KeyCode::Char('x')).is_empty());
        assert!(!s.plan_focus);
        assert_eq!(s.editor.text(), "");
        assert!(live_plan(&s).is_some());
        press(&mut s, KeyCode::Char('a'));
        assert_eq!(s.editor.text(), "a");
        assert!(live_plan(&s).is_some());

        let mut s = State::test_default();
        live_card(&mut s);
        press(&mut s, KeyCode::Tab);
        assert!(press(&mut s, KeyCode::Esc).is_empty());
        assert!(!s.plan_focus);
        assert_eq!(s.editor.mode(), crate::vim::Mode::Insert);
        assert!(live_plan(&s).is_some());
    }

    #[test]
    fn tab_does_not_focus_the_plan_with_a_draft() {
        let mut s = State::test_default();
        live_card(&mut s);
        press(&mut s, KeyCode::Char('w'));
        press(&mut s, KeyCode::Tab);
        assert!(!s.plan_focus);
        assert_ne!(focus(&s), Focus::PlanCard);
    }

    #[test]
    fn vim_normal_a_is_append_again_with_a_live_plan_card() {
        let mut s = State::test_default();
        live_card(&mut s);
        press(&mut s, KeyCode::Esc);
        assert_eq!(s.editor.mode(), crate::vim::Mode::Normal);
        let cmds = press(&mut s, KeyCode::Char('a'));
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::SetPlan(_))),
            "{cmds:?}"
        );
        assert_eq!(s.editor.mode(), crate::vim::Mode::Insert);
        assert!(live_plan(&s).is_some());
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Tab);
        assert_eq!(focus(&s), Focus::PlanCard);
    }

    #[test]
    fn settling_the_plan_by_sending_a_prompt_clears_plan_focus() {
        let mut s = State::test_default();
        live_card(&mut s);
        press(&mut s, KeyCode::Tab);
        assert!(s.plan_focus);
        settle_plan(&mut s);
        assert!(!s.plan_focus);
        live_card(&mut s);
        press(&mut s, KeyCode::Tab);
        live_card(&mut s);
        assert!(!s.plan_focus);
    }

    #[test]
    fn todos_changed_populates_state() {
        let mut s = State::test_default();
        assert!(s.todos.is_empty());
        upd(
            &mut s,
            json!({"type":"todos_changed","items":[
                {"content":"wire the gate","status":"in_progress"},
                {"content":"write docs","status":"pending"}
            ]}),
        );
        assert_eq!(s.todos.len(), 2);
        assert_eq!(s.todos[0].content, "wire the gate");
        assert_eq!(s.todos[0].status, hotl_tools::todo::TodoStatus::InProgress);

        // A later `todos_changed` fully replaces the list (including down
        // to empty — the model clearing it is a real, renderable state).
        upd(&mut s, json!({"type":"todos_changed","items":[]}));
        assert!(s.todos.is_empty());
    }

    #[test]
    fn text_delta_moves_sampling_to_streaming_and_counts_chars() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 8 };
        upd(&mut s, json!({"type":"text_delta","text":"hi you"}));
        assert!(matches!(s.phase, Phase::Streaming { chars: 6, .. }));
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Assistant { text }) if text == "hi you")
        );
    }

    #[test]
    fn tool_start_and_done_drive_tool_phase_and_card() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(&mut s, json!({"type":"text_delta","text":"hi you"}));
        upd(
            &mut s,
            json!({"type":"tool_start","id":"t1","name":"bash","summary":"echo hi"}),
        );
        assert!(matches!(&s.phase, Phase::Tool { name, .. } if name == "bash"));
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::Tool {
                status: ToolStatus::Running,
                ..
            })
        ));
        upd(
            &mut s,
            json!({"type":"tool_done","id":"t1","name":"bash","ok":true}),
        );
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::Tool {
                status: ToolStatus::Done,
                ..
            })
        ));
        assert!(
            matches!(s.phase, Phase::Sampling { .. }),
            "nothing runs, so the model is thinking: {:?}",
            s.phase
        );
    }

    /// 0049 T1b: `tool_done` settles into the tool phase while a sibling
    /// still runs (the strip lists every running card on the oldest clock),
    /// into sampling once none does, and only a delta writes.
    #[test]
    fn a_sibling_settling_keeps_the_tool_phase_while_others_run() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"s1","name":"spawn","summary":"explore a"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"s2","name":"spawn","summary":"explore b"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"g1","name":"grep","summary":"grep foo"}),
        );
        update(&mut s, Msg::Tick);
        upd(
            &mut s,
            json!({"type":"tool_done","id":"g1","name":"grep","ok":true}),
        );
        assert!(
            matches!(&s.phase, Phase::Tool { name, .. } if name == "spawn"),
            "{:?}",
            s.phase
        );
        assert!(
            crate::anim::strip_text(&s).starts_with("spawn ×2 · "),
            "{}",
            crate::anim::strip_text(&s)
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"s1","name":"spawn","ok":true}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"s2","name":"spawn","ok":true}),
        );
        assert!(
            matches!(s.phase, Phase::Sampling { ticks: 0 }),
            "nothing runs → thinking: {:?}",
            s.phase
        );
        assert!(crate::anim::strip_text(&s).starts_with("thinking · 0s"));
        upd(&mut s, json!({"type":"text_delta","text":"done"}));
        assert!(
            matches!(s.phase, Phase::Streaming { chars: 4, .. }),
            "only a delta writes: {:?}",
            s.phase
        );
    }

    #[test]
    fn chars_still_survive_a_tool_interlude_by_recount() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(&mut s, json!({"type":"text_delta","text":"hi you"}));
        upd(
            &mut s,
            json!({"type":"tool_start","id":"t1","name":"bash","summary":"echo hi"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"t1","name":"bash","ok":true}),
        );
        assert!(
            matches!(s.phase, Phase::Sampling { .. }),
            "settled, sampling: {:?}",
            s.phase
        );
        upd(&mut s, json!({"type":"text_delta","text":"!"}));
        assert!(
            matches!(s.phase, Phase::Streaming { chars: 7, .. }),
            "{:?}",
            s.phase
        );
    }

    /// The card statuses of every `TranscriptItem::Tool`, in transcript order.
    fn tool_statuses(s: &State) -> Vec<(String, ToolStatus)> {
        s.transcript
            .iter()
            .filter_map(|i| match i {
                TranscriptItem::Tool { id, status, .. } => Some((id.clone(), status.clone())),
                _ => None,
            })
            .collect()
    }

    /// 0037's cards-per-page rendering, narrowed by 0039 D3: calls with
    /// DISTINCT merge keys (different paths) still keep their own cards and
    /// settle each under their own id, dones arriving in any order.
    #[test]
    fn distinct_key_calls_keep_their_own_cards() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        for id in ["p1", "p2", "p3"] {
            upd(
                &mut s,
                json!({"type":"tool_start","id":id,"name":"read","summary":format!("read {id}.rs · 2 lines")}),
            );
        }
        // Out of order, mixed outcomes: p2 fails, then p1, then p3 succeed.
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p2","name":"read","ok":false}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"read","ok":true}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p3","name":"read","ok":true}),
        );
        assert_eq!(
            tool_statuses(&s),
            vec![
                ("p1".into(), ToolStatus::Done),
                ("p2".into(), ToolStatus::Failed),
                ("p3".into(), ToolStatus::Done),
            ],
            "every card settles under its own id; none is left Running"
        );
    }

    /// 0039 D3 — DELIBERATELY supersedes 0037 D4's cards-per-page rendering
    /// (the owner chose merging): same-key concurrent calls absorb into ONE
    /// accumulating card, every id settles out of order via `calls` (D5), and
    /// a mixed batch settles Failed (D4). The `tool_done` no-card fallback
    /// must never fire for an absorbed id — no orphans, no duplicates.
    #[test]
    fn same_key_concurrent_calls_merge_and_settle_each_id_out_of_order() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        for (id, line) in [("p1", 1), ("p2", 501), ("p3", 1001)] {
            upd(
                &mut s,
                json!({"type":"tool_start","id":id,"name":"read","summary":format!("read app.rs · from line {line}")}),
            );
        }
        assert_eq!(
            tool_statuses(&s),
            vec![("p1".into(), ToolStatus::Running)],
            "one ×3 card, anchored on the first id"
        );
        // Second and third dones land while the first is still outstanding.
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p2","name":"read","ok":false}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p3","name":"read","ok":true}),
        );
        assert_eq!(
            tool_statuses(&s),
            vec![("p1".into(), ToolStatus::Running)],
            "still running while p1 is outstanding — and no orphan card"
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"read","ok":true}),
        );
        assert_eq!(
            tool_statuses(&s),
            vec![("p1".into(), ToolStatus::Failed)],
            "a card summarizing three calls must not hide p2's failure"
        );
        let Some(TranscriptItem::Tool { calls, summary, .. }) = s.transcript.last() else {
            panic!("the merged card is the last item");
        };
        assert_eq!(calls.len(), 3, "all three ids on the one card");
        assert_eq!(summary, "read app.rs", "summary is the merge key");
    }

    /// 0039: a consecutive same-key call re-opens the settled card — Done
    /// re-enters Running and the card's clock resumes (on_tick ticks every
    /// running card, so duration accumulates across absorbed calls).
    #[test]
    fn consecutive_same_key_reads_absorb_and_resume_ticking() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"read","summary":"read app.rs · from line 1"}),
        );
        update(&mut s, Msg::Tick);
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"read","ok":true}),
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p2","name":"read","summary":"read app.rs · from line 501"}),
        );
        assert_eq!(
            tool_statuses(&s),
            vec![("p1".into(), ToolStatus::Running)],
            "the Done card re-enters Running"
        );
        update(&mut s, Msg::Tick);
        let Some(TranscriptItem::Tool { ticks, .. }) = s.transcript.last() else {
            panic!("the merged card is the last item");
        };
        assert_eq!(*ticks, 2, "the clock resumed instead of resetting");
    }

    /// 0061 T2: the counts on `tool_done` land on the call that settled, so
    /// the card can render `N lines` without the stream carrying the body.
    #[test]
    fn tool_done_records_line_and_byte_counts_on_its_call() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"cargo build"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"bash","ok":true,"lines":1204,"bytes":51233}),
        );
        let Some(TranscriptItem::Tool { calls, .. }) = s.transcript.last() else {
            panic!("the card is the last item");
        };
        assert_eq!(calls[0].lines, Some(1204));
        assert_eq!(calls[0].bytes, Some(51_233));
    }

    /// An older peer sends no counts. `None` is not `0`: the card must render
    /// no result row at all rather than claiming the tool printed nothing.
    #[test]
    fn tool_done_without_counts_leaves_them_none() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"bash","summary":"cargo build"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"bash","ok":true}),
        );
        let Some(TranscriptItem::Tool { calls, .. }) = s.transcript.last() else {
            panic!("the card is the last item");
        };
        assert_eq!(calls[0].lines, None);
        assert_eq!(calls[0].bytes, None);

        // The no-card fallback (§2b Respond) carries them too.
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type":"tool_done","id":"r1","name":"read","ok":true,"lines":3,"bytes":5}),
        );
        let Some(TranscriptItem::Tool { calls, .. }) = s.transcript.last() else {
            panic!("the fallback card is the last item");
        };
        assert_eq!((calls[0].lines, calls[0].bytes), (Some(3), Some(5)));
    }

    /// 0039 D3: failures are never laundered — a retry after a failed call
    /// starts a fresh card instead of being absorbed into the red one.
    #[test]
    fn a_failed_card_never_absorbs_the_retry() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"read","summary":"read app.rs"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"read","ok":false}),
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p2","name":"read","summary":"read app.rs"}),
        );
        assert_eq!(
            tool_statuses(&s),
            vec![
                ("p1".into(), ToolStatus::Failed),
                ("p2".into(), ToolStatus::Running),
            ],
            "the failure stays visible; the retry is its own card"
        );
    }

    /// 0039 D3: absorb reaches only the immediately previous item — an
    /// interleaving item breaks the run — and `spawn` never merges.
    #[test]
    fn merge_stops_at_an_interleaving_item_and_never_touches_spawn() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p1","name":"read","summary":"read app.rs"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p1","name":"read","ok":true}),
        );
        upd(&mut s, json!({"type":"text_delta","text":"looking…"}));
        upd(
            &mut s,
            json!({"type":"tool_start","id":"p2","name":"read","summary":"read app.rs"}),
        );
        assert_eq!(
            tool_statuses(&s).len(),
            2,
            "the assistant text between them breaks the run"
        );
        // Two same-summary spawns stay two cards.
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        for id in ["s1", "s2"] {
            upd(
                &mut s,
                json!({"type":"tool_start","id":id,"name":"spawn","summary":"spawn survey"}),
            );
        }
        assert_eq!(
            tool_statuses(&s),
            vec![
                ("s1".into(), ToolStatus::Running),
                ("s2".into(), ToolStatus::Running),
            ],
            "spawn never merges"
        );
    }

    /// 0039: interleaved `child_tool` frames route to their OWN spawn card by
    /// parent_id; a denied child (settled in one frame) lands failed.
    #[test]
    fn child_tool_frames_nest_under_their_own_spawn_card() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        for id in ["s1", "s2"] {
            upd(
                &mut s,
                json!({"type":"tool_start","id":id,"name":"spawn","summary":"spawn survey"}),
            );
        }
        // Interleaved: s2's child starts first, then s1's; s1's settles ok,
        // s2's second child arrives already denied.
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"s2","id":"c1","name":"read","summary":"read a.rs","phase":"start"}),
        );
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"s1","id":"c2","name":"grep","summary":"grep foo","phase":"start"}),
        );
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"s1","id":"c2","name":"grep","summary":"","phase":"done","ok":true}),
        );
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"s2","id":"c3","name":"write","summary":"write (denied)","phase":"done","ok":false}),
        );
        let children_of = |s: &State, spawn: &str| -> Vec<(String, Option<bool>)> {
            s.transcript
                .iter()
                .find_map(|i| match i {
                    TranscriptItem::Tool { id, children, .. } if id == spawn => Some(
                        children
                            .iter()
                            .map(|c| (c.id.clone(), c.ok))
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(
            children_of(&s, "s1"),
            vec![("c2".into(), Some(true))],
            "s1 owns only its own child, settled ok"
        );
        assert_eq!(
            children_of(&s, "s2"),
            vec![("c1".into(), None), ("c3".into(), Some(false))],
            "s2's running child plus the denied one, settled-failed"
        );
        // 0044: a done frame's `tokens` lands on the settled child; absent
        // stays `None`.
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"s2","id":"c1","name":"read","summary":"","phase":"done","ok":true,"tokens":777}),
        );
        let tokens_of = |s: &State, spawn: &str| -> Vec<Option<u64>> {
            s.transcript
                .iter()
                .find_map(|i| match i {
                    TranscriptItem::Tool { id, children, .. } if id == spawn => {
                        Some(children.iter().map(|c| c.tokens).collect::<Vec<_>>())
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(tokens_of(&s, "s2"), vec![Some(777), None]);
        assert_eq!(tokens_of(&s, "s1"), vec![None]);
        // Child activity must not perturb the parent's phase.
        assert!(matches!(s.phase, Phase::Tool { .. }), "{:?}", s.phase);
        // A frame whose parent card is gone (reattach) drops silently.
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"nope","id":"c9","name":"read","summary":"read b.rs","phase":"start"}),
        );
    }

    fn start_spawn(s: &mut State, id: &str) {
        upd(
            s,
            json!({"type":"tool_start","id":id,"name":"spawn","summary":format!("spawn {id}")}),
        );
    }

    fn settle(s: &mut State, id: &str) {
        upd(s, json!({"type":"tool_done","id":id,"ok":true}));
    }

    fn band_ids(s: &State) -> Vec<&str> {
        s.band_spawns()
            .into_iter()
            .filter_map(|i| match i {
                TranscriptItem::Tool { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 0058 T2: a child's prose accumulates on its OWN spawn card, is
    /// tail-capped, and never touches the parent's streaming phase.
    #[test]
    fn child_text_lands_on_its_own_card_tail_capped() {
        let mut s = State::new(false, "m".into());
        upd(
            &mut s,
            json!({"type":"tool_start","id":"s1","name":"spawn","summary":"spawn explore"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"s2","name":"spawn","summary":"spawn plan"}),
        );
        let phase_before = s.phase.clone();
        upd(
            &mut s,
            json!({"type":"child_text","parent_id":"s1","text":"reading "}),
        );
        upd(
            &mut s,
            json!({"type":"child_text","parent_id":"s1","text":"the parser"}),
        );
        upd(
            &mut s,
            json!({"type":"child_text","parent_id":"nope","text":"dropped"}),
        );
        assert_eq!(
            s.phase, phase_before,
            "child prose must not move the parent's phase"
        );
        let text_of_card = |s: &State, want: &str| -> String {
            s.transcript
                .iter()
                .find_map(|i| match i {
                    TranscriptItem::Tool { id, child_text, .. } if id == want => {
                        Some(child_text.clone())
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(text_of_card(&s, "s1"), "reading the parser");
        assert_eq!(text_of_card(&s, "s2"), "", "siblings never bleed");

        upd(
            &mut s,
            json!({"type":"child_text","parent_id":"s1","text":"x".repeat(CHILD_TEXT_CAP)}),
        );
        let kept = text_of_card(&s, "s1");
        assert_eq!(kept.chars().count(), CHILD_TEXT_CAP);
        assert!(kept.ends_with('x'), "the tail is what a watcher wants");
    }

    /// 0044: a running `workflow` card is a band row like a spawn, and two
    /// workflow cards with equal summaries never merge (D3's spawn rule).
    #[test]
    fn a_running_workflow_card_is_a_band_row_and_never_merges() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        let start = |s: &mut State, id: &str| {
            upd(
                s,
                json!({"type":"tool_start","id":id,"name":"workflow","summary":"workflow `x` — 1 phase"}),
            )
        };
        start(&mut s, "w1");
        start(&mut s, "w2");
        assert_eq!(band_ids(&s), vec!["w1", "w2"]);
        let cards = s
            .transcript
            .iter()
            .filter(|i| matches!(i, TranscriptItem::Tool { name, .. } if name == "workflow"))
            .count();
        assert_eq!(cards, 2, "equal summaries must not merge into one card");
        // Its forwarded agents land on the card like a spawn's children.
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"w1","id":"r:A:a:0","name":"agent","summary":"A · a","phase":"start"}),
        );
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"w1","id":"r:A:a:0","name":"agent","summary":"","phase":"done","ok":true,"tokens":1200}),
        );
        let Some(TranscriptItem::Tool { children, .. }) = s
            .transcript
            .iter()
            .find(|i| matches!(i, TranscriptItem::Tool { id, .. } if id == "w1"))
        else {
            panic!()
        };
        assert_eq!(
            (children[0].ok, children[0].tokens),
            (Some(true), Some(1200))
        );
        settle(&mut s, "w1");
        assert_eq!(band_ids(&s), vec!["w2"]);
    }

    /// 0043 D1: a spawn row exists while its card runs — the settle drops it.
    #[test]
    fn settled_spawns_leave_the_band() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        start_spawn(&mut s, "s2");
        assert_eq!(band_ids(&s), vec!["s1", "s2"]);
        settle(&mut s, "s1");
        assert_eq!(band_ids(&s), vec!["s2"]);
        settle(&mut s, "s2");
        assert!(band_ids(&s).is_empty());
    }

    /// 0043 D1: a card stranded running by a cancelled turn must not hold
    /// the band open.
    #[test]
    fn a_stranded_running_spawn_leaves_the_band_when_the_turn_goes_idle() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        assert_eq!(band_ids(&s), vec!["s1"]);
        s.phase = Phase::Idle;
        assert!(band_ids(&s).is_empty());
    }

    /// 0043 D1: the shown spawn is pinned — settled or not, it stays listed
    /// until you leave its stream.
    #[test]
    fn the_shown_spawn_stays_in_the_band_after_it_settles_until_you_leave() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        s.selected_agent = Some("s1".into());
        settle(&mut s, "s1");
        assert_eq!(band_ids(&s), vec!["s1"], "pinned by the shown stream");
        press(&mut s, KeyCode::Esc); // Insert → Normal
        press(&mut s, KeyCode::Esc); // stream → main
        assert_eq!(s.selected_agent, None);
        assert!(band_ids(&s).is_empty());
    }

    /// 0043 D1: the highlighted spawn is pinned until the cursor moves off.
    #[test]
    fn the_highlighted_spawn_stays_in_the_band_until_you_move_off() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        start_spawn(&mut s, "s2");
        press(&mut s, KeyCode::Esc); // Insert → Normal
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Down);
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s2".into())));
        settle(&mut s, "s2");
        assert_eq!(band_ids(&s), vec!["s1", "s2"], "pinned by the cursor");
        press(&mut s, KeyCode::Up);
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s1".into())));
        assert_eq!(band_ids(&s), vec!["s1"]);
    }

    /// 0043: a `Main` cursor has nothing to sit in once the band is gone.
    #[test]
    fn the_band_cursor_clears_when_the_band_empties() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Up);
        assert_eq!(s.band_cursor, Some(BandRow::Main));
        settle(&mut s, "s1");
        assert_eq!(s.band_cursor, None);
    }

    /// 0043 D2: non-vim ↑/↓ move the band cursor while the band shows and
    /// the input is empty — clamped, no wrap, and no history recall fires.
    #[test]
    fn arrows_move_the_band_cursor_without_vim_mode_when_the_band_is_visible() {
        let mut s = State::new(false, "m".into());
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        start_spawn(&mut s, "s2");
        s.editor.remember("older".into());
        press(&mut s, KeyCode::Down);
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s1".into())));
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Down);
        assert_eq!(
            s.band_cursor,
            Some(BandRow::Spawn("s2".into())),
            "clamped at the last row"
        );
        press(&mut s, KeyCode::Up);
        press(&mut s, KeyCode::Up);
        assert_eq!(s.band_cursor, Some(BandRow::Main));
        press(&mut s, KeyCode::Up);
        assert_eq!(s.band_cursor, Some(BandRow::Main), "clamped at main");
        assert_eq!(s.editor.text(), "", "no recall fired");
    }

    /// 0043 D2: with no band, non-vim ↑/↓ recall history exactly as before.
    #[test]
    fn arrows_recall_history_without_vim_mode_when_no_band() {
        let mut s = State::new(false, "m".into());
        s.editor.remember("older".into());
        press(&mut s, KeyCode::Up);
        assert_eq!(s.editor.text(), "older");
        assert_eq!(s.band_cursor, None);
    }

    /// 0043 D2: vim Insert keeps history on the arrows unconditionally.
    #[test]
    fn arrows_recall_history_in_vim_insert_even_with_a_band() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        s.editor.remember("older".into());
        press(&mut s, KeyCode::Up);
        assert_eq!(s.editor.text(), "older");
        assert_eq!(s.band_cursor, None);
    }

    /// 0043 D2: vim Normal + empty input — j/k and ↑/↓ both move the band cursor.
    #[test]
    fn jk_and_arrows_move_the_band_cursor_in_vim_normal() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        press(&mut s, KeyCode::Esc); // Insert → Normal
        press(&mut s, KeyCode::Char('j'));
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s1".into())));
        press(&mut s, KeyCode::Char('k'));
        assert_eq!(s.band_cursor, Some(BandRow::Main));
        press(&mut s, KeyCode::Down);
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s1".into())));
    }

    #[test]
    fn jk_scroll_the_transcript_with_no_band() {
        let mut s = State::test_default();
        s.transcript = notices(30);
        s.viewport = crate::scroll::Viewport {
            total_rows: 30,
            height: 10,
        };
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Char('k'));
        assert_eq!(s.scroll, Scroll::Row(19));
        assert_eq!(s.band_cursor, None);
    }

    /// 0043 D3: Enter on a spawn row opens its stream; Enter on `main`
    /// returns. Neither submits, and the cursor stays engaged.
    #[test]
    fn enter_on_a_band_row_opens_its_stream_and_enter_on_main_returns() {
        let mut s = State::new(false, "m".into());
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        press(&mut s, KeyCode::Down);
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.selected_agent.as_deref(), Some("s1"));
        assert_eq!(s.agent_scroll, Scroll::Follow);
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s1".into())));
        press(&mut s, KeyCode::Up);
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.selected_agent, None);
        assert_eq!(s.band_cursor, Some(BandRow::Main));
    }

    /// 0043 D5: esc in Normal walks the ladder — stream → main (cursor
    /// kept), cursor → disengaged, then interrupt.
    #[test]
    fn esc_in_normal_walks_stream_then_band_cursor_then_interrupt() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        press(&mut s, KeyCode::Esc); // Insert → Normal
        press(&mut s, KeyCode::Char('j'));
        press(&mut s, KeyCode::Enter);
        assert_eq!(s.selected_agent.as_deref(), Some("s1"));

        let cmds = press(&mut s, KeyCode::Esc); // stream → main
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.selected_agent, None);
        assert_eq!(
            s.band_cursor,
            Some(BandRow::Spawn("s1".into())),
            "back to main keeps the cursor"
        );

        let cmds = press(&mut s, KeyCode::Esc); // cursor → disengaged
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.band_cursor, None);

        let cmds = press(&mut s, KeyCode::Esc); // now the turn
        assert!(cmds.contains(&Cmd::Cancel), "{cmds:?}");
    }

    /// 0043: a buffer going non-empty disengages the band cursor, and the
    /// typed char lands in the prompt.
    #[test]
    fn typing_disengages_the_band_cursor_and_lands_in_the_prompt() {
        let mut s = State::new(false, "m".into());
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        press(&mut s, KeyCode::Down);
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s1".into())));
        press(&mut s, KeyCode::Char('h'));
        assert_eq!(s.editor.text(), "h", "the char lands in the prompt");
        assert_eq!(s.band_cursor, None, "typing disengages");
    }

    /// 0039/0043: `/clear` drops the band cursor, the selection and its
    /// scroll — neither an id may dangle into the next transcript.
    #[test]
    fn clear_drops_band_cursor_selection_and_scroll() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        s.phase = Phase::Idle;
        s.selected_agent = Some("s1".into());
        s.agent_scroll = Scroll::Row(1);
        s.band_cursor = Some(BandRow::Main);
        type_and_submit(&mut s, "/clear");
        assert_eq!(s.selected_agent, None);
        assert_eq!(s.agent_scroll, Scroll::Follow);
        assert_eq!(s.band_cursor, None);
    }

    /// 0043: the cursor is id-based — a row settling above it never shifts
    /// the highlight onto another agent.
    #[test]
    fn a_settled_row_above_the_cursor_does_not_shift_the_highlight() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        for id in ["s1", "s2", "s3"] {
            start_spawn(&mut s, id);
        }
        press(&mut s, KeyCode::Esc);
        for _ in 0..3 {
            press(&mut s, KeyCode::Down);
        }
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s3".into())));
        settle(&mut s, "s1");
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s3".into())));
        assert_eq!(band_ids(&s), vec!["s2", "s3"]);
    }

    /// 0042 D2: esc in Insert always reaches the editor — empty buffer and
    /// running turn included. Pre-0042 this esc interrupted the turn, which
    /// made vim Normal unreachable mid-turn.
    #[test]
    fn esc_in_insert_enters_normal_and_never_interrupts() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(!cmds.contains(&Cmd::Cancel), "{cmds:?}");
        assert_eq!(s.editor.mode(), crate::vim::Mode::Normal);
    }

    /// 0039 D8: scroll keys target the shown child stream's line offset; the
    /// transcript's own scroll is untouched.
    #[test]
    fn scroll_keys_target_the_selected_child_stream() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        for i in 0..12 {
            upd(
                &mut s,
                json!({"type":"child_tool","parent_id":"s1","id":format!("c{i}"),"name":"read","summary":format!("read c{i}.rs"),"phase":"start"}),
            );
        }
        s.selected_agent = Some("s1".into());
        s.agent_viewport = crate::scroll::Viewport {
            total_rows: 14,
            height: 5,
        };
        press(&mut s, KeyCode::PageUp);
        assert_eq!(
            s.agent_scroll,
            Scroll::Row(5),
            "pgup scrolls the child stream"
        );
        assert_eq!(s.scroll, Scroll::Follow, "the transcript never moved");
        press(&mut s, KeyCode::PageDown);
        assert_eq!(
            s.agent_scroll,
            Scroll::Follow,
            "pgdn returns to follow-tail"
        );
    }

    /// vim_mode = false stays byte-identical (0042): empty-editor esc still
    /// interrupts in one press.
    #[test]
    fn esc_with_empty_editor_still_interrupts_without_vim_mode() {
        let mut s = State::new(false, "m".into());
        s.phase = Phase::Sampling { ticks: 0 };
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(cmds.contains(&Cmd::Cancel), "{cmds:?}");
    }

    /// vim_mode = false (0042/0043 D6): Enter with text still submits — the
    /// band intercept needs an empty buffer.
    #[test]
    fn enter_still_submits_without_vim_mode() {
        let mut s = State::new(false, "m".into());
        s.transcript = notices(3);
        type_str(&mut s, "hi");
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::SendPrompt(_))),
            "{cmds:?}"
        );
        assert_eq!(s.band_cursor, None);
    }

    /// 0037: several `tool_auto_allowed` frames can park before any of their
    /// `tool_start`s arrive (a parallel chunk gates every call up front) —
    /// each rule must reach its own card, not the next start to happen by.
    #[test]
    fn parked_auto_rules_attach_by_id_not_arrival_order() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_auto_allowed","id":"a","name":"read","rule":"reads"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_auto_allowed","id":"b","name":"read","rule":"pages"}),
        );
        // Starts arrive in the opposite order.
        upd(
            &mut s,
            json!({"type":"tool_start","id":"b","name":"read","summary":"read y"}),
        );
        upd(
            &mut s,
            json!({"type":"tool_start","id":"a","name":"read","summary":"read x"}),
        );
        let statuses = tool_statuses(&s);
        assert_eq!(statuses[0].0, "b");
        assert!(
            matches!(&statuses[0].1, ToolStatus::AutoAllowed { rule } if rule == "pages"),
            "{statuses:?}"
        );
        assert!(
            matches!(&statuses[1].1, ToolStatus::AutoAllowed { rule } if rule == "reads"),
            "{statuses:?}"
        );
    }

    /// 0037: every running card ticks, not just the newest — and a sibling's
    /// tool_done flipping the phase to Streaming must not freeze the cards
    /// still running (pre-0037 they froze at 0s: ticks only reached the
    /// newest card, and only in Phase::Tool).
    #[test]
    fn every_running_card_ticks_settled_ones_do_not() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        // Distinct paths — distinct merge keys, so the three stay three
        // cards (same-key consecutive calls would merge, 0039 D3).
        for id in ["p1", "p2", "p3"] {
            upd(
                &mut s,
                json!({"type":"tool_start","id":id,"name":"read","summary":format!("read {id}.rs")}),
            );
        }
        // p3 settles; p1/p2 keep running and keep the phase in `Tool`.
        upd(
            &mut s,
            json!({"type":"tool_done","id":"p3","name":"read","ok":true}),
        );
        assert!(matches!(&s.phase, Phase::Tool { name, .. } if name == "read"));
        update(&mut s, Msg::Tick);
        update(&mut s, Msg::Tick);
        let ticks: Vec<(String, u64)> = s
            .transcript
            .iter()
            .filter_map(|i| match i {
                TranscriptItem::Tool { id, ticks, .. } => Some((id.clone(), *ticks)),
                _ => None,
            })
            .collect();
        assert_eq!(
            ticks,
            vec![("p1".into(), 2), ("p2".into(), 2), ("p3".into(), 0)],
            "running cards advance, the settled one holds"
        );
    }

    /// A `tool_done` with no card (§2b Respond skips execution, so no
    /// `tool_start` ever ran) still surfaces as a settled card — before ids
    /// it silently re-marked some older same-name card instead.
    #[test]
    fn a_done_without_a_start_becomes_its_own_settled_card() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        upd(
            &mut s,
            json!({"type":"tool_done","id":"r1","name":"read","ok":true}),
        );
        assert_eq!(tool_statuses(&s), vec![("r1".into(), ToolStatus::Done)]);
    }

    #[test]
    fn permission_request_freezes_into_waiting_ask() {
        let mut s = State::test_default();
        s.phase = Phase::Tool {
            name: "bash".into(),
            ticks: 3,
        };
        update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 7,
                summary: "run bash".into(),
                protected_why: Some("prod".into()),
                diff: Vec::new(),
            },
        );
        let before = s.phase.clone();
        assert!(
            matches!(s.modals.front(), Some(Modal::Ask(AskModal { req_id: 7, summary, protected_why: Some(w), turn_bound: true, .. }))
            if summary == "run bash" && w == "prod")
        );
        update(&mut s, Msg::Tick);
        assert_eq!(
            s.phase, before,
            "the loop halts — ticks do not advance in an ask"
        );
    }

    #[test]
    fn ask_y_allows_and_n_with_reason_denies() {
        let mut s = State::test_default();
        ask(&mut s);
        let cmds = press(&mut s, KeyCode::Char('y'));
        assert!(matches!(
            cmds[..],
            [
                Cmd::ReplyPermission {
                    req_id: 7,
                    allow: true,
                    secret_reads: false,
                    message: None
                },
                ..
            ]
        ));
        assert!(!matches!(s.modals.front(), Some(Modal::Ask(_))));

        ask(&mut s);
        press(&mut s, KeyCode::Char('n'));
        type_str(&mut s, "wrong dir");
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(
            matches!(&cmds[..], [Cmd::ReplyPermission { req_id: 7, allow: false, message: Some(m), .. }, ..]
            if m == "wrong dir")
        );
        assert!(!matches!(s.modals.front(), Some(Modal::Ask(_))));
    }

    /// Plan 0026: two keys, both session-scoped, and anything else is inert
    /// rather than an accidental grant.
    #[test]
    fn egress_modal_answers_y_and_n_and_says_the_grant_is_session_scoped() {
        let raise = |s: &mut State| {
            update(
                s,
                Msg::EgressRequest {
                    req_id: 11,
                    host: "registry.npmjs.org".into(),
                },
            );
        };

        let mut s = State::test_default();
        raise(&mut s);
        assert!(matches!(
            s.modals.front(),
            Some(Modal::Egress(EgressModal { req_id: 11, .. }))
        ));
        // A stray key is not an answer.
        assert!(press(&mut s, KeyCode::Char('q')).is_empty());
        assert!(matches!(s.modals.front(), Some(Modal::Egress(_))));

        let cmds = press(&mut s, KeyCode::Char('y'));
        assert!(
            matches!(
                cmds[..],
                [
                    Cmd::ReplyEgress {
                        req_id: 11,
                        allow: true
                    },
                    ..
                ]
            ),
            "{cmds:?}"
        );
        assert!(!matches!(s.modals.front(), Some(Modal::Egress(_))));
        // The grant is session-scoped and hotl does not write config.toml, so
        // the transcript has to say where a permanent grant goes.
        let notices = format!("{:?}", s.transcript);
        assert!(
            notices.contains("for this session") && notices.contains("[network].allow"),
            "{notices}"
        );

        let mut s = State::test_default();
        raise(&mut s);
        let cmds = press(&mut s, KeyCode::Char('n'));
        assert!(
            matches!(
                cmds[..],
                [
                    Cmd::ReplyEgress {
                        req_id: 11,
                        allow: false
                    },
                    ..
                ]
            ),
            "{cmds:?}"
        );
    }

    /// Plan 0022: `s` allows *and* lifts the credential read-deny, but only
    /// on an ask the grant can reach. Everywhere else the key must fall
    /// through to the catch-all, because an option that does nothing is worse
    /// than no option.
    #[test]
    fn ask_s_grants_credential_reads_only_where_it_applies() {
        let ask_with = |s: &mut State, summary: &str| {
            update(
                s,
                Msg::PermissionRequest {
                    shell: None,
                    session_grant: None,
                    req_id: 7,
                    summary: summary.into(),
                    protected_why: None,
                    diff: Vec::new(),
                },
            );
        };
        let mut s = State::test_default();
        ask_with(&mut s, "bash [sandboxed:seatbelt]: cat ~/.ssh/id_ed25519");
        let cmds = press(&mut s, KeyCode::Char('s'));
        assert!(
            matches!(
                cmds[..],
                [
                    Cmd::ReplyPermission {
                        req_id: 7,
                        allow: true,
                        secret_reads: true,
                        message: None
                    },
                    ..
                ]
            ),
            "{cmds:?}"
        );

        for summary in [
            // Not bash: nothing spawns, so there is nothing to lift.
            "write ~/.ssh/config",
            // Already lifted by [sandbox].readable — the label says so.
            "bash [sandboxed:landlock reads:open]: cat ~/.ssh/id_ed25519",
        ] {
            let mut s = State::test_default();
            ask_with(&mut s, summary);
            assert!(
                press(&mut s, KeyCode::Char('s')).is_empty(),
                "`s` must be inert for `{summary}`"
            );
            assert!(
                matches!(s.modals.front(), Some(Modal::Ask(_))),
                "`{summary}` must still be waiting"
            );
        }
    }

    fn question(s: &mut State) {
        update(
            s,
            Msg::QuestionRequest {
                req_id: 9,
                question: Question {
                    header: "Scope".into(),
                    prompt: "How far?".into(),
                    options: vec![
                        QuestionOption {
                            label: "MVP".into(),
                            description: None,
                        },
                        QuestionOption {
                            label: "Full".into(),
                            description: Some("everything".into()),
                        },
                    ],
                    multi: false,
                },
            },
        );
    }

    #[test]
    fn question_request_freezes_into_waiting_question_with_the_options() {
        let mut s = State::test_default();
        s.phase = Phase::Idle;
        question(&mut s);
        assert!(matches!(
            s.modals.front(),
            Some(Modal::Question(QuestionModal { req_id: 9, header, options, .. }))
            if header == "Scope" && options.len() == 2
        ));
        update(&mut s, Msg::Tick);
        assert!(
            matches!(s.modals.front(), Some(Modal::Question(_))),
            "the loop halts on a question exactly like a permission ask"
        );
    }

    #[test]
    fn selecting_option_index_by_digit_emits_the_answer_with_that_label() {
        let mut s = State::test_default();
        question(&mut s);
        let cmds = press(&mut s, KeyCode::Char('2'));
        assert!(matches!(
            &cmds[..],
            [Cmd::ReplyQuestion { req_id: 9, selected, free_text: None }, ..]
            if selected == &vec!["Full".to_string()]
        ));
        assert!(!matches!(s.modals.front(), Some(Modal::Question(_))));
    }

    #[test]
    fn typing_instead_of_a_digit_switches_to_free_text_and_enter_submits_it() {
        let mut s = State::test_default();
        question(&mut s);
        type_str(&mut s, "neither, do it differently");
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(matches!(
            &cmds[..],
            [Cmd::ReplyQuestion { req_id: 9, selected, free_text: Some(t) }, ..]
            if selected.is_empty() && t == "neither, do it differently"
        ));
        assert!(!matches!(s.modals.front(), Some(Modal::Question(_))));
    }

    #[test]
    fn a_digit_out_of_range_is_a_no_op_and_a_digit_after_typing_is_just_text() {
        let mut s = State::test_default();
        question(&mut s);
        // Only 2 options: '9' is out of range and does not submit.
        let cmds = press(&mut s, KeyCode::Char('9'));
        assert!(cmds.is_empty());
        assert!(matches!(s.modals.front(), Some(Modal::Question(_))));

        // Once free text has started, a digit is just another character.
        type_str(&mut s, "opt");
        press(&mut s, KeyCode::Char('2'));
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(matches!(
            &cmds[..],
            [Cmd::ReplyQuestion { free_text: Some(t), .. }, ..] if t == "opt2"
        ));
    }

    #[test]
    fn typing_mid_turn_queues_steer() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        type_str(&mut s, "wait");
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(matches!(&cmds[..], [Cmd::SendSteer(t)] if t.text == "wait"));
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::Steer { queued: true, .. })
        ));
        upd(&mut s, json!({"type":"prompt_queued"}));
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::Steer { queued: false, .. })
        ));
    }

    #[test]
    fn steer_rejected_clears_the_chip_and_notices_why() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        type_str(&mut s, "wait");
        press(&mut s, KeyCode::Enter);
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::Steer { queued: true, .. })
        ));
        update(
            &mut s,
            Msg::SteerRejected {
                why: "images[0] is empty".into(),
            },
        );
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("images[0]")),
            "the rejection reason must reach the transcript"
        );
        let chip = s
            .transcript
            .iter()
            .rev()
            .find(|i| matches!(i, TranscriptItem::Steer { .. }));
        assert!(
            matches!(chip, Some(TranscriptItem::Steer { queued: false, .. })),
            "the pinned chip must not outlive the rejection"
        );
    }

    /// A rejection with no matching queued chip (already cleared by a racing
    /// `prompt_queued`, or a stale id) must degrade to a notice-only, not panic.
    #[test]
    fn a_turn_ending_unpins_every_queued_steer_chip() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        type_str(&mut s, "first");
        press(&mut s, KeyCode::Enter);
        type_str(&mut s, "second");
        press(&mut s, KeyCode::Enter);
        update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "done".into(),
                outcome_text: Some("ok".into()),
                usage: Value::Null,
                finished_at: None,
            },
        );
        assert!(
            !s.transcript
                .iter()
                .any(|i| matches!(i, TranscriptItem::Steer { queued: true, .. })),
            "{:?}",
            s.transcript
        );
    }

    #[test]
    fn steer_rejected_with_no_queued_chip_only_notices() {
        let mut s = State::test_default();
        update(&mut s, Msg::SteerRejected { why: "boom".into() });
        assert!(matches!(
            s.transcript.last(),
            Some(TranscriptItem::Notice { text }) if text.contains("boom")
        ));
    }

    #[test]
    fn esc_interrupts_then_second_esc_takes_control_back() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        press(&mut s, KeyCode::Esc); // Insert → Normal (0042 D2)
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(matches!(cmds[..], [Cmd::Cancel]));
        assert!(s.interrupt_sent);
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(s.phase, Phase::Idle, "the second esc hands the prompt back");
        assert!(!s.interrupt_sent);
        assert_eq!(s.detached_turns, 1);
        assert!(cmds.contains(&Cmd::Cancel), "the dying turn is still told");
        assert!(
            matches!(cmds.get(1), Some(Cmd::SetTitle(t)) if t == "hotl"),
            "the working suffix is dropped: {cmds:?}"
        );
    }

    /// The wire is FIFO, so everything a detached turn emits arrives before
    /// its prompt result. None of it may touch the phase the user took back —
    /// only durable session state (mode, todos) still lands.
    #[test]
    fn a_detached_turns_updates_and_asks_cannot_reclaim_the_screen() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        press(&mut s, KeyCode::Esc); // Insert → Normal (0042 D2)
        press(&mut s, KeyCode::Esc); // interrupt
        press(&mut s, KeyCode::Esc); // detach
        let items = s.transcript.len();
        upd(&mut s, json!({"type":"text_delta","text":"zombie"}));
        assert_eq!(
            s.phase,
            Phase::Idle,
            "a dead turn's delta restarted the spinner"
        );
        assert_eq!(s.transcript.len(), items);
        update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 9,
                summary: "write ./x".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        assert_eq!(s.phase, Phase::Idle, "a dead turn's ask opened a modal");
        upd(&mut s, json!({"type":"mode_changed","mode":"plan"}));
        assert_eq!(s.mode, "plan", "durable session state still lands");
    }

    /// After a detach the old turn's result must be absorbed — usage folds
    /// into the session totals (those tokens were billed) but the phase
    /// belongs to whatever the user is doing now.
    #[test]
    fn a_detached_turns_late_result_is_absorbed_without_clobbering_a_new_turn() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        press(&mut s, KeyCode::Esc); // Insert → Normal (0042 D2)
        press(&mut s, KeyCode::Esc); // interrupt
        press(&mut s, KeyCode::Esc); // detach
        press(&mut s, KeyCode::Char('i')); // back to Insert to type
        type_str(&mut s, "hi");
        press(&mut s, KeyCode::Enter);
        assert!(matches!(s.phase, Phase::Sampling { .. }));
        let cmds = on_result(&mut s, "cancelled", None, &json!({"input_tokens": 7}));
        assert!(
            matches!(s.phase, Phase::Sampling { .. }),
            "the dead turn's result yanked the new turn back to idle"
        );
        assert_eq!(s.detached_turns, 0);
        assert_eq!(s.session_usage.input, 7, "billed tokens still count");
        assert!(
            cmds.is_empty(),
            "no title/notice churn for an abandoned turn"
        );
        // The next result is the live turn's and lands normally.
        on_result(&mut s, "done", None, &json!({}));
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn ctrl_c_escalates_to_quit_on_the_second_press() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        assert!(matches!(ctrl(&mut s, 'c')[..], [Cmd::Cancel]));
        assert!(s.interrupt_sent, "the first ctrl-c is an interrupt");
        assert!(matches!(ctrl(&mut s, 'c')[..], [Cmd::Quit]));
    }

    #[test]
    fn ctrl_c_after_an_esc_interrupt_quits() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        press(&mut s, KeyCode::Esc); // Insert → Normal (0042 D2)
        press(&mut s, KeyCode::Esc); // interrupt
        assert!(matches!(ctrl(&mut s, 'c')[..], [Cmd::Quit]));
    }

    /// 0049 T6 (LD5): `↓` moves the cursor and `Enter` picks exactly what
    /// the digit would; PageDown scrolls the body without answering.
    #[test]
    fn question_options_list_with_a_cursor_and_enter_picks() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::QuestionRequest {
                req_id: 9,
                question: Question {
                    header: "h".into(),
                    prompt: "p".into(),
                    options: vec![
                        QuestionOption {
                            label: "A".into(),
                            description: Some("first".into()),
                        },
                        QuestionOption {
                            label: "B".into(),
                            description: None,
                        },
                    ],
                    multi: false,
                },
            },
        );
        s.modal_rows = 20;
        press(&mut s, KeyCode::PageDown);
        assert_eq!(s.modal_scroll, MODAL_PAGE, "pgdn scrolls, never answers");
        assert!(matches!(s.modals.front(), Some(Modal::Question(_))));
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Down);
        assert!(
            matches!(
                s.modals.front(),
                Some(Modal::Question(QuestionModal { selected: 1, .. }))
            ),
            "clamped at the last option: {:?}",
            s.phase
        );
        let cmds = press(&mut s, KeyCode::Enter);
        // The same reply shape the digit path produces for option 2.
        assert!(s.modals.is_empty());
        assert!(
            matches!(&cmds[..], [Cmd::ReplyQuestion { req_id: 9, selected, free_text: None }, ..]
                if selected == &vec!["B".to_string()]),
            "{cmds:?}"
        );
    }

    /// 0049 T7: the help table scrolls on ↓/pgdn and closes on anything else.
    #[test]
    fn help_scrolls_on_arrows_and_page_keys_and_closes_on_any_other_key() {
        let mut s = State::test_default();
        press(&mut s, KeyCode::Char('?'));
        assert!(s.help_open);
        s.modal_rows = 20;
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::PageDown);
        assert!(s.help_open, "scroll keys keep it open");
        assert_eq!(s.modal_scroll, 1 + MODAL_PAGE);
        press(&mut s, KeyCode::Up);
        assert_eq!(s.modal_scroll, MODAL_PAGE);
        press(&mut s, KeyCode::Char('x'));
        assert!(!s.help_open, "any other key closes");
        assert!(s.editor.is_empty(), "the closing key is swallowed");
        press(&mut s, KeyCode::Char('?'));
        assert_eq!(s.modal_scroll, 0, "reopening starts at the top");
    }

    #[test]
    fn paging_past_the_end_then_one_page_up_moves_the_view() {
        let mut s = State::test_default();
        ask(&mut s);
        s.modal_rows = 7;
        for _ in 0..10 {
            press(&mut s, KeyCode::PageDown);
        }
        assert_eq!(s.modal_scroll, 7, "paging stops at the last window");
        press(&mut s, KeyCode::PageUp);
        assert_eq!(s.modal_scroll, 7 - MODAL_PAGE);
        s.modals.clear();
        press(&mut s, KeyCode::Char('?'));
        s.modal_rows = 2;
        for _ in 0..5 {
            press(&mut s, KeyCode::Down);
        }
        assert_eq!(s.modal_scroll, 2, "the arrow stops at the last window too");
        press(&mut s, KeyCode::Up);
        assert_eq!(s.modal_scroll, 1);
    }

    fn ask_with_rows(s: &mut State, rows: usize) {
        update(
            s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 7,
                summary: "write ./x.rs".into(),
                protected_why: None,
                diff: (0..rows)
                    .map(|i| DiffLine {
                        op: DiffOp::Add,
                        text: format!("row {i}"),
                    })
                    .collect(),
            },
        );
    }

    fn diff_open(s: &State) -> bool {
        matches!(
            s.modals.front(),
            Some(Modal::Ask(AskModal {
                diff_open: true,
                ..
            }))
        )
    }

    #[test]
    fn d_opens_and_closes_the_whole_diff() {
        let mut s = State::test_default();
        ask_with_rows(&mut s, 300);
        assert!(!diff_open(&s));
        assert!(press(&mut s, KeyCode::Char('d')).is_empty());
        assert!(diff_open(&s), "d shows every row");
        press(&mut s, KeyCode::Char('d'));
        assert!(!diff_open(&s), "d again goes back to the first rows");
        press(&mut s, KeyCode::Char('D'));
        assert!(diff_open(&s), "D works like d");
        assert!(matches!(s.modals.front(), Some(Modal::Ask(_))));
    }

    #[test]
    fn d_does_nothing_when_the_diff_fits() {
        let mut s = State::test_default();
        ask_with_rows(&mut s, crate::modal::CARD_DIFF_LINES);
        let before = s.modals.front().cloned();
        assert!(press(&mut s, KeyCode::Char('d')).is_empty());
        assert_eq!(s.modals.front().cloned(), before);
    }

    fn bells(cmds: &[Cmd]) -> usize {
        cmds.iter().filter(|c| matches!(c, Cmd::Bell)).count()
    }

    #[test]
    fn entering_a_waiting_phase_rings_once_when_enabled() {
        let mut s = State::test_default();
        s.bell_on_ask = true;
        let cmds = update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 1,
                summary: "bash: rm".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        assert_eq!(bells(&cmds), 1, "{cmds:?}");
        assert_eq!(bells(&press(&mut s, KeyCode::Char('x'))), 0);
        assert_eq!(bells(&press(&mut s, KeyCode::PageDown)), 0);
        press(&mut s, KeyCode::Char('y'));
        assert!(!matches!(s.modals.front(), Some(Modal::Ask(_))));
        let cmds = update(
            &mut s,
            Msg::QuestionRequest {
                req_id: 2,
                question: Question {
                    header: "h".into(),
                    prompt: "p".into(),
                    options: Vec::new(),
                    multi: false,
                },
            },
        );
        assert_eq!(bells(&cmds), 1, "{cmds:?}");
    }

    #[test]
    fn no_bell_by_default() {
        let mut s = State::test_default();
        assert!(!s.bell_on_ask);
        let cmds = update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 1,
                summary: "bash: rm".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        assert_eq!(bells(&cmds), 0, "{cmds:?}");
    }

    #[test]
    fn ctrl_c_is_never_swallowed_by_the_help_overlay() {
        let mut s = State::test_default();
        s.help_open = true;
        assert_eq!(ctrl(&mut s, 'c'), vec![Cmd::Wake { after_ms: 2_000 }]);
        assert!(!s.help_open);
    }

    /// Esc in the ask picker joins the same ladder: the modal is the model
    /// waiting on you, and wanting out of it is wanting the turn gone.
    #[test]
    fn esc_interrupts_from_the_ask_picker_and_detaches_on_the_second_press() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(matches!(cmds[..], [Cmd::Cancel]));
        press(&mut s, KeyCode::Esc);
        assert_eq!(s.phase, Phase::Idle, "the second esc closes the modal too");
    }

    #[test]
    fn esc_interrupts_from_the_question_picker() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        update(
            &mut s,
            Msg::QuestionRequest {
                req_id: 3,
                question: Question {
                    header: "Pick".into(),
                    prompt: "which?".into(),
                    options: vec![],
                    multi: false,
                },
            },
        );
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(matches!(cmds[..], [Cmd::Cancel]));
        assert!(s.interrupt_sent);
    }

    #[test]
    fn prompt_result_returns_to_idle_with_usage() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 4, chars: 9 };
        let cmds = update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "done".into(),
                outcome_text: Some("fin".into()),
                usage: json!({"input_tokens": 120, "output_tokens": 45}),
                finished_at: None,
            },
        );
        assert_eq!(s.phase, Phase::Idle);
        // Session totals; no cache segment (this turn read none), no cost
        // (the payload carried none), and the gauge is the strip's chip.
        assert_eq!(s.usage_line.as_deref(), Some("120 in · 45 out"));
        assert_eq!(s.live_context, None);
        assert!(matches!(&cmds[..], [Cmd::SetTitle(t), Cmd::ProgramStatus(_)] if t == "hotl"));
    }

    // `no_unreachable_phase_variants` retired here (0061 T23, decision 14):
    // the engine now emits a compaction-*start* event, and the fold renders as
    // a strip segment rather than a `Phase` variant — so a source grep for the
    // word `Compacting` no longer says anything about reachability, and it was
    // never a reachability check to begin with.

    #[test]
    fn an_unframed_notice_reaches_the_transcript() {
        let mut s = State::test_default();
        let line = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {"sessionUpdate": "notice", "severity": "warning", "title": "1 parked ask(s) expired"}}});
        let decoded = crate::client::decode(&line).expect("a notice decodes");
        let msg = crate::client::translate(decoded, &mut std::collections::HashMap::new())
            .expect("a notice is a message for the app");
        update(&mut s, msg);
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if &**text == "1 parked ask(s) expired"),
            "{:?}",
            s.transcript.last()
        );
    }

    #[test]
    fn compacted_and_retrying_become_notices() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"compacted","degraded":false}));
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("folded"))
        );
        upd(
            &mut s,
            json!({"type":"retrying","attempt":2,"reason":"overloaded"}),
        );
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("overloaded"))
        );
    }

    /// 0050 T3: a re-sample regenerates the answer, so the half-written one
    /// has to come off the screen — otherwise the turn reads as two replies.
    #[test]
    fn a_discarded_partial_is_taken_back_off_the_transcript() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"text_delta","text":"half a th"}));
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"stream interrupted","discarded_partial":true}),
        );
        assert!(
            !s.transcript
                .iter()
                .any(|i| matches!(i, TranscriptItem::Assistant { .. })),
            "the partial bubble survived: {:?}",
            s.transcript
        );
        upd(
            &mut s,
            json!({"type":"text_delta","text":"the whole answer"}),
        );
        let full: Vec<&str> = s
            .transcript
            .iter()
            .filter_map(|i| match i {
                TranscriptItem::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(full, vec!["the whole answer"]);
    }

    /// The retry only takes back what *this* sample wrote: text the previous
    /// sample already finished stays.
    #[test]
    fn a_discarded_partial_keeps_the_text_that_came_before_it() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"text_delta","text":"settled. "}));
        // Any non-delta frame closes the sample and marks the boundary.
        upd(&mut s, json!({"type":"prompt_queued"}));
        upd(&mut s, json!({"type":"text_delta","text":"half a th"}));
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"x","discarded_partial":true}),
        );
        let kept: Vec<&str> = s
            .transcript
            .iter()
            .filter_map(|i| match i {
                TranscriptItem::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(kept, vec!["settled. "]);
    }

    /// A pre-stream retry rendered nothing, so it takes nothing back.
    #[test]
    fn a_retry_without_the_flag_leaves_the_transcript_alone() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"text_delta","text":"keep me"}));
        upd(
            &mut s,
            json!({"type":"retrying","attempt":1,"reason":"429"}),
        );
        assert!(s
            .transcript
            .iter()
            .any(|i| matches!(i, TranscriptItem::Assistant { text } if text == "keep me")));
    }

    #[test]
    fn tick_only_advances_active_phases() {
        let mut s = State::test_default();
        let cmds = update(&mut s, Msg::Tick);
        assert!(cmds.is_empty());
        assert_eq!(s.phase, Phase::Idle);
        s.phase = Phase::Sampling { ticks: 0 };
        update(&mut s, Msg::Tick);
        assert!(matches!(s.phase, Phase::Sampling { ticks: 1 }));
    }

    #[test]
    fn work_ticks_advances_running_pauses_blocked_and_resets_at_turn_end() {
        // The whole-turn clock the activity animation rides (`anim::snake`).
        let mut s = State::test_default();

        // Idle does not advance it.
        update(&mut s, Msg::Tick);
        assert_eq!(s.work_ticks, 0, "idle must not advance the animation clock");

        // A running turn advances it — and keeps advancing across a
        // thinking → tool switch, which resets the *per-phase* ticks but not
        // this clock. That continuity is the whole reason it exists.
        s.phase = Phase::Sampling { ticks: 0 };
        update(&mut s, Msg::Tick);
        update(&mut s, Msg::Tick);
        assert_eq!(s.work_ticks, 2);
        s.phase = Phase::Tool {
            name: "bash".into(),
            ticks: 0,
        };
        update(&mut s, Msg::Tick);
        assert_eq!(s.work_ticks, 3, "the clock survives a sub-phase change");

        // Blocked on the user: the cycle freezes where it stood.
        s.modals.push_back(Modal::Ask(AskModal {
            shell: None,
            session_grant: None,
            req_id: 1,
            summary: "s".into(),
            protected_why: None,
            input: String::new(),
            denying: false,
            diff_open: false,
            diff: Vec::new(),
            turn_bound: true,
            shown_ms: 0,
        }));
        update(&mut s, Msg::Tick);
        assert_eq!(s.work_ticks, 3, "a blocked prompt freezes the cycle");

        // Turn end restarts the cycle from 0 — here via the esc-detach ladder
        // (the other reset is on a normal prompt result).
        s.phase = Phase::Sampling { ticks: 0 };
        s.interrupt_sent = true; // an interrupt esc already sent
        press(&mut s, KeyCode::Esc); // Insert → Normal (0042 D2)
        press(&mut s, KeyCode::Esc); // the next esc abandons the turn
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(s.work_ticks, 0, "a new turn restarts the animation cycle");
    }

    #[test]
    fn ctrl_c_quits_when_idle_cancels_when_running() {
        let mut s = State::test_default();
        ctrl(&mut s, 'c');
        assert!(matches!(ctrl(&mut s, 'c')[..], [Cmd::Quit]));
        s.quit_armed_ms = None;
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        assert!(matches!(ctrl(&mut s, 'c')[..], [Cmd::Cancel]));
    }

    fn plain_state() -> State {
        State::new(false, "test-model".into())
    }

    #[test]
    fn ctrl_c_at_idle_with_a_draft_clears_it_and_does_not_quit() {
        let mut s = plain_state();
        type_str(&mut s, "half a thought ");
        update(&mut s, Msg::Paste("one\ntwo\nthree\nfour".into()));
        assert!(!s.attachments.is_empty());
        s.now_ms = 50_000;
        let cmds = ctrl(&mut s, 'c');
        assert!(!cmds.contains(&Cmd::Quit), "{cmds:?}");
        assert!(s.editor.is_empty(), "{:?}", s.editor.text());
        assert!(s.attachments.is_empty());
        assert_eq!(s.quit_armed_ms, Some(50_000));
        assert!(s.draft_cleared);
    }

    #[test]
    fn up_brings_the_cleared_draft_back() {
        let mut s = plain_state();
        type_str(&mut s, "half a thought");
        ctrl(&mut s, 'c');
        assert!(s.editor.is_empty());
        press(&mut s, KeyCode::Up);
        assert_eq!(s.editor.text(), "half a thought");
    }

    #[test]
    fn ctrl_c_twice_at_idle_quits() {
        let mut s = plain_state();
        s.now_ms = 10_000;
        let first = ctrl(&mut s, 'c');
        assert_eq!(first, vec![Cmd::Wake { after_ms: 2_000 }]);
        assert_eq!(s.quit_armed_ms, Some(10_000));
        assert!(!s.draft_cleared);
        s.now_ms = 11_500;
        assert_eq!(ctrl(&mut s, 'c'), vec![Cmd::Quit]);
    }

    #[test]
    fn ctrl_c_at_idle_after_clearing_a_draft_quits_on_the_next_press() {
        let mut s = plain_state();
        type_str(&mut s, "draft");
        s.now_ms = 20_000;
        ctrl(&mut s, 'c');
        s.now_ms = 20_400;
        assert_eq!(ctrl(&mut s, 'c'), vec![Cmd::Quit]);
    }

    #[test]
    fn ctrl_c_then_a_key_then_ctrl_c_does_not_quit() {
        let mut s = plain_state();
        s.now_ms = 10_000;
        ctrl(&mut s, 'c');
        key_at(&mut s, 10_100, KeyCode::Left);
        assert_eq!(s.quit_armed_ms, None);
        s.now_ms = 10_200;
        let cmds = ctrl(&mut s, 'c');
        assert!(!cmds.contains(&Cmd::Quit), "{cmds:?}");
        assert_eq!(s.quit_armed_ms, Some(10_200));
    }

    #[test]
    fn ctrl_c_after_two_seconds_arms_again() {
        let mut s = plain_state();
        s.now_ms = 10_000;
        ctrl(&mut s, 'c');
        s.now_ms = 12_000;
        let cmds = ctrl(&mut s, 'c');
        assert_eq!(cmds, vec![Cmd::Wake { after_ms: 2_000 }]);
        assert_eq!(s.quit_armed_ms, Some(12_000));
    }

    #[test]
    fn ctrl_c_during_a_turn_still_interrupts_then_quits() {
        let mut s = plain_state();
        type_str(&mut s, "a steer");
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        assert_eq!(ctrl(&mut s, 'c'), vec![Cmd::Cancel]);
        assert_eq!(s.editor.text(), "a steer");
        assert_eq!(s.quit_armed_ms, None);
        assert_eq!(ctrl(&mut s, 'c'), vec![Cmd::Quit]);
    }

    #[test]
    fn esc_interrupts_a_turn_with_a_draft_and_keeps_the_draft() {
        let mut s = plain_state();
        type_str(&mut s, "a steer");
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        assert_eq!(press(&mut s, KeyCode::Esc), vec![Cmd::Cancel]);
        assert!(s.interrupt_sent);
        assert_eq!(s.editor.text(), "a steer");
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(cmds.contains(&Cmd::Cancel), "{cmds:?}");
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(s.editor.text(), "a steer");
        assert_eq!(
            last_notice(&s),
            "control is yours · the turn is abandoned · edits already made are kept"
        );
    }

    #[test]
    fn taking_control_back_during_a_bash_call_says_a_stop_was_sent() {
        let mut s = plain_state();
        upd(
            &mut s,
            json!({"type":"tool_start","id":"b1","name":"bash","summary":"bash: sleep 60"}),
        );
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Esc);
        assert_eq!(
            last_notice(&s),
            "control is yours · the turn is abandoned · edits already made are kept \
             · a stop was sent to the running command"
        );
    }

    #[test]
    fn a_bash_card_from_an_earlier_abandoned_turn_does_not_count_as_running() {
        let mut s = plain_state();
        upd(
            &mut s,
            json!({"type":"tool_start","id":"b1","name":"bash","summary":"bash: sleep 60"}),
        );
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Esc);
        s.transcript.push(TranscriptItem::User {
            text: "next".into(),
        });
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        press(&mut s, KeyCode::Esc);
        press(&mut s, KeyCode::Esc);
        assert_eq!(
            last_notice(&s),
            "control is yours · the turn is abandoned · edits already made are kept"
        );
    }

    #[test]
    fn vim_insert_esc_with_a_draft_still_only_changes_mode() {
        let mut s = State::test_default();
        type_str(&mut s, "a steer");
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(!s.interrupt_sent);
        assert_eq!(s.editor.mode(), crate::vim::Mode::Normal);
        assert_eq!(s.editor.text(), "a steer");
    }

    fn with_skills(names: &[(&str, &str)]) -> State {
        let mut s = State::test_default();
        for (name, description) in names {
            s.commands.push(crate::complete::Command {
                name: (*name).into(),
                description: (*description).into(),
                builtin: false,
            });
            s.skills.push((*name).into());
        }
        s
    }

    fn selected(s: &State) -> String {
        let c = s.completion.as_ref().expect("popup open");
        s.commands[c.matches[c.selected]].name.clone()
    }

    #[test]
    fn typing_a_slash_opens_the_popup_and_narrows_as_you_type() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/");
        assert_eq!(s.completion.as_ref().map(|c| c.matches.len()), Some(26));
        type_str(&mut s, "re");
        assert_eq!(selected(&s), "reload");
        // `reload`, `rename`, `resume`, `review` and `remember` prefix-match,
        // then the `refactor` skill; no other built-in contains "re".
        assert_eq!(s.completion.as_ref().map(|c| c.matches.len()), Some(6));
    }

    #[test]
    fn arrows_move_the_selection_and_saturate_at_both_ends() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/re");
        press(&mut s, KeyCode::Down);
        assert_eq!(selected(&s), "rename");
        assert_eq!(
            s.editor.text(),
            "/re",
            "the popup owns the arrows while open — no history recall, no buffer change"
        );
        press(&mut s, KeyCode::Up);
        press(&mut s, KeyCode::Up);
        assert_eq!(selected(&s), "reload", "up saturates at the top");
        for _ in 0..10 {
            press(&mut s, KeyCode::Down);
        }
        assert_eq!(selected(&s), "refactor", "down saturates at the bottom");
    }

    #[test]
    fn tab_completes_the_selection_without_starting_a_turn() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/re");
        let cmds = press(&mut s, KeyCode::Tab);
        assert!(cmds.is_empty(), "tab is not a submit: {cmds:?}");
        assert_eq!(s.editor.text(), "/reload ");
        assert!(
            s.completion.is_none(),
            "the trailing space closes the popup"
        );
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn enter_runs_the_highlighted_command_not_the_literal_text() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/pl");
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(matches!(&cmds[..], [Cmd::SetPlan(true)]), "got {cmds:?}");
        assert!(
            !matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("unknown")),
            "the partial word must never reach slash_command"
        );
    }

    /// Finding 5: the one interaction the `State::skills`/`State::commands`
    /// split risks — both are populated at a single site (`tui.rs`) and
    /// cannot drift today, but nothing previously exercised selecting a
    /// *skill* row (as opposed to a builtin) through the popup and running
    /// it. `enter_runs_the_highlighted_command_not_the_literal_text` covers
    /// the builtin case; this is its skill-row counterpart.
    #[test]
    fn selecting_a_skill_in_the_popup_and_pressing_enter_dispatches_it() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/ref");
        assert_eq!(
            selected(&s),
            "refactor",
            "the skill is the highlighted match"
        );
        let cmds = press(&mut s, KeyCode::Enter);
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("expected a prompt, got {cmds:?}");
        };
        assert!(
            p.text.contains("Load the skill `refactor`"),
            "the popup selection must dispatch the skill, not the literal typed word: {}",
            p.text
        );
    }

    #[test]
    fn esc_dismisses_and_stays_dismissed_until_the_slash_is_gone() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/re");
        press(&mut s, KeyCode::Esc);
        assert!(s.completion.is_none());
        type_str(&mut s, "n");
        assert!(s.completion.is_none(), "still dismissed while typing");

        // Clearing the buffer past the slash re-arms it.
        for _ in 0.."/ren".chars().count() {
            press(&mut s, KeyCode::Backspace);
        }
        type_str(&mut s, "/re");
        assert!(s.completion.is_some(), "a fresh slash opens it again");
    }

    /// Esc is layered: it belongs to the popup first, and only reaches the
    /// editor's Insert→Normal transition once the popup is gone.
    #[test]
    fn the_first_esc_dismisses_the_popup_and_the_second_reaches_normal_mode() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/re");
        press(&mut s, KeyCode::Esc);
        assert_eq!(s.editor.mode(), crate::vim::Mode::Insert);
        press(&mut s, KeyCode::Esc);
        assert_eq!(s.editor.mode(), crate::vim::Mode::Normal);
    }

    /// Finding 1 (blocking): reverse-i-search must own the keyboard the
    /// instant it starts. Before the fix, `state.completion` survived the
    /// `Ctrl-R` that started the search, so the popup's own Esc handler
    /// swallowed the first Esc — the search only ended on the second one.
    #[test]
    fn ctrl_r_closes_a_stale_popup_and_the_first_esc_ends_the_search() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/re");
        assert!(s.completion.is_some(), "popup open before ctrl-r");
        ctrl(&mut s, 'r');
        assert!(
            s.editor.search_prompt().is_some(),
            "ctrl-r must still start the search"
        );
        assert!(
            s.completion.is_none(),
            "the search owns the input area now — the popup must not survive it"
        );
        press(&mut s, KeyCode::Esc);
        assert!(
            s.editor.search_prompt().is_none(),
            "one esc must end the search outright, not get swallowed by a stale popup"
        );
    }

    /// A permission ask arriving mid-typing (the popup was open on a partial
    /// `/` word) must close the popup immediately — the ask owns the
    /// keyboard, and a stale menu must not linger over its card.
    #[test]
    fn a_permission_ask_mid_typing_closes_the_open_popup() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/re");
        assert!(s.completion.is_some(), "popup open before the ask arrives");
        ask(&mut s);
        assert!(
            s.completion.is_none(),
            "the ask must close a popup left open from mid-typing"
        );
    }

    #[test]
    fn an_argument_closes_the_popup_before_submit() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/mode ");
        assert!(s.completion.is_none());
        let cmds = type_and_submit(&mut s, "bypass");
        assert!(
            matches!(&cmds[..], [Cmd::SetMode(m)] if m == "bypass"),
            "got {cmds:?}"
        );
    }

    /// The `$EDITOR` round trip replaces the whole buffer outside the normal
    /// key path. If the popup from a stale `/re` survives that replacement,
    /// the next Enter splices against a selection that no longer describes
    /// what's on screen — silently destroying the user's freehand prompt in
    /// favor of a bogus `/rename`.
    #[test]
    fn editor_done_clears_a_stale_popup_so_enter_submits_the_real_text() {
        let mut s = with_skills(&[("refactor", "refactor a module")]);
        type_str(&mut s, "/re");
        assert!(
            s.completion.is_some(),
            "popup open before the editor round trip"
        );
        update(&mut s, Msg::EditorDone(Ok(Some("explain the bug".into()))));
        assert!(
            s.completion.is_none(),
            "the popup must not survive a buffer replaced out from under it"
        );
        let cmds = press(&mut s, KeyCode::Enter);
        assert_eq!(s.editor.text(), "");
        assert!(
            matches!(
                &cmds[..],
                [Cmd::AppendHistory(h), Cmd::SendPrompt(p), Cmd::SetTitle(_), Cmd::ProgramStatus(_)]
                    if h == "explain the bug" && p.text == "explain the bug"
            ),
            "the editor's real content must reach the model unchanged, got {cmds:?}"
        );
    }

    /// The regression the `Result` exists for: an editor that never started
    /// must not look like an editor the user closed without changing anything.
    ///
    /// Both used to be `None`, so on a box with no POSIX shell the key did
    /// nothing at all and said nothing — indistinguishable from a no-op, every
    /// time, forever.
    #[test]
    fn an_editor_that_never_ran_says_so_instead_of_looking_like_a_no_op() {
        let mut s = State::new(false, "m".into());

        // Aborted or unchanged: silent, and the draft is untouched.
        update(&mut s, Msg::EditorDone(Ok(None)));
        assert!(
            !matches!(s.transcript.last(), Some(TranscriptItem::Notice { .. })),
            "an abort must stay silent"
        );

        // Never started: the reason reaches the transcript.
        update(
            &mut s,
            Msg::EditorDone(Err("cannot open $EDITOR: no POSIX shell resolved".into())),
        );
        assert!(
            matches!(
                s.transcript.last(),
                Some(TranscriptItem::Notice { text }) if text.contains("no POSIX shell")
            ),
            "a failure must name itself: {:?}",
            s.transcript.last()
        );
    }

    fn type_and_submit(s: &mut State, text: &str) -> Vec<Cmd> {
        type_str(s, text);
        press(s, KeyCode::Enter)
    }

    #[test]
    fn slash_resume_hands_its_argument_to_the_runtime_only_when_idle() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/resume");
        assert!(
            matches!(&cmds[..], [Cmd::Resume(a)] if a.is_empty()),
            "{cmds:?}"
        );
        let cmds = type_and_submit(&mut s, "/resume  fix-auth ");
        assert!(
            matches!(&cmds[..], [Cmd::Resume(a)] if a == "fix-auth"),
            "{cmds:?}"
        );

        // Mid-turn it would kill the running turn without a word.
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        let cmds = slash(&mut s, "resume 3");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(
            last_notice(&s).contains("a turn is running"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn opened_cmds_title_the_tab_after_the_session() {
        let mut s = State::test_default();
        s.session_name = Some("fix-auth".into());
        assert!(
            matches!(&opened_cmds(&s)[..], [Cmd::SetTitle(t), Cmd::ProgramStatus(_)] if t == "hotl · fix-auth"),
        );
    }

    #[test]
    fn slash_color_sets_resets_and_titles_the_tab() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/color RED");
        assert_eq!(s.session_color.as_deref(), Some("red"));
        assert!(
            matches!(&cmds[..], [Cmd::SetColor(Some(c)), Cmd::SetTitle(t), Cmd::ProgramStatus(_)]
                if c == "red" && t == "hotl ● red"),
            "got {cmds:?}"
        );
        assert_eq!(last_notice(&s), "session color: red");

        s.session_name = Some("fix-auth".into());
        s.session_branch = Some("feat".into());
        assert_eq!(
            title(&s, " — working"),
            "hotl · fix-auth ● red ⎇ feat — working"
        );

        let cmds = type_and_submit(&mut s, "/color DEFAULT");
        assert_eq!(s.session_color, None);
        assert!(
            matches!(&cmds[..], [Cmd::SetColor(None), Cmd::SetTitle(t), _] if t == "hotl · fix-auth ⎇ feat"),
            "got {cmds:?}"
        );
        assert_eq!(last_notice(&s), "session color: default");
    }

    #[test]
    fn bare_slash_color_lists_the_names_and_fills_the_input() {
        let mut s = State::test_default();
        s.session_color = Some("cyan".into());
        let cmds = type_and_submit(&mut s, "/color");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.session_color.as_deref(), Some("cyan"), "sets nothing");
        let n = last_notice(&s);
        for name in [
            "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan", "default",
        ] {
            assert!(n.contains(name), "{name} in {n}");
        }
        assert!(n.contains("now: cyan"), "{n}");
        assert_eq!(s.editor.text(), "/color ");
        let cmds = type_and_submit(&mut s, "pink");
        assert!(
            matches!(&cmds[..], [Cmd::SetColor(Some(c)), ..] if c == "pink"),
            "{cmds:?}"
        );
    }

    #[test]
    fn bare_slash_theme_opens_the_picker_on_the_active_preset() {
        let mut s = State::test_default();
        s.theme_name = "nord".into();
        let cmds = type_and_submit(&mut s, "/theme");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.theme_picker, Some(ThemePicker::open("nord", false)));
        assert_eq!(s.editor.text(), "");
        assert_eq!(
            press(&mut s, KeyCode::Esc),
            vec![Cmd::PreviewTheme("nord".into())]
        );
    }

    #[test]
    fn slash_theme_with_a_name_previews_and_sets_it() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/theme Gruvbox");
        assert_eq!(
            cmds,
            vec![
                Cmd::PreviewTheme("gruvbox".into()),
                Cmd::SetTheme("gruvbox".into())
            ]
        );
        assert!(s.theme_picker.is_none());
    }

    #[test]
    fn slash_theme_with_an_unknown_name_lists_the_names_and_changes_nothing() {
        let mut s = State::test_default();
        s.theme_name = "nord".into();
        let cmds = type_and_submit(&mut s, "/theme bogus");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(s.theme_picker.is_none());
        assert_eq!(s.theme_name, "nord");
        assert_eq!(
            last_notice(&s),
            "no theme \"bogus\" — themes: tokyo-night, catppuccin, gruvbox, nord, dracula, warm"
        );
    }

    #[test]
    fn pre_open_ctrl_c_with_the_picker_open_restores_and_quits() {
        let mut s = State::new(false, "m".into());
        s.theme_picker = Some(ThemePicker::open("tokyo-night", true));
        let key = |code| Msg::Key(KeyEvent::new(code, KeyModifiers::NONE));
        pre_open_input(&mut s, key(KeyCode::Down));
        let cmds = pre_open_input(
            &mut s,
            Msg::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        );
        assert_eq!(cmds, vec![preview("tokyo-night"), Cmd::Quit]);
        assert!(s.theme_picker.is_none());
    }

    #[test]
    fn pre_open_ctrl_c_without_the_picker_does_nothing() {
        let mut s = State::new(false, "m".into());
        let cmds = pre_open_input(
            &mut s,
            Msg::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        );
        assert!(cmds.is_empty(), "{cmds:?}");
    }

    #[test]
    fn a_new_state_starts_on_tokyo_night() {
        assert_eq!(State::new(false, "m".into()).theme_name, "tokyo-night");
    }

    #[test]
    fn slash_rename_sets_name_emits_cmd_and_title_not_a_prompt() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/rename fix-auth");
        assert_eq!(s.session_name.as_deref(), Some("fix-auth"));
        assert!(
            matches!(&cmds[..], [Cmd::Rename(n), Cmd::SetTitle(t), Cmd::ProgramStatus(_)]
                if n == "fix-auth" && t == "hotl · fix-auth"),
            "got {cmds:?}"
        );
        assert_eq!(s.phase, Phase::Idle, "a slash command never starts a turn");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("fix-auth"))
        );
    }

    #[test]
    fn slash_rename_without_arg_shows_usage() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/rename");
        assert!(cmds.is_empty());
        assert_eq!(s.session_name, None);
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("usage"))
        );
    }

    /// `/plan` is a toggle on its own axis now: it never touches `s.mode`,
    /// and a second invocation turns it back off.
    #[test]
    fn slash_plan_toggles_and_does_not_start_a_turn() {
        let mut s = State::test_default();
        let before = s.mode.clone();
        let cmds = type_and_submit(&mut s, "/plan");
        assert!(matches!(&cmds[..], [Cmd::SetPlan(true)]), "got {cmds:?}");
        assert!(s.plan);
        assert_eq!(s.mode, before, "the plan toggle must not move the mode");
        assert_eq!(s.phase, Phase::Idle);

        let cmds = type_and_submit(&mut s, "/plan");
        assert!(matches!(&cmds[..], [Cmd::SetPlan(false)]), "got {cmds:?}");
        assert!(!s.plan);
    }

    /// `on`/`off` exist because a bare toggle is a race for scripted input.
    #[test]
    fn slash_plan_accepts_explicit_on_and_off() {
        let mut s = State::test_default();
        assert!(matches!(
            &type_and_submit(&mut s, "/plan on")[..],
            [Cmd::SetPlan(true)]
        ));
        assert!(matches!(
            &type_and_submit(&mut s, "/plan on")[..],
            [Cmd::SetPlan(true)],
        ));
        assert!(s.plan, "`on` is idempotent, not a toggle");
        assert!(matches!(
            &type_and_submit(&mut s, "/plan off")[..],
            [Cmd::SetPlan(false)]
        ));
        assert!(!s.plan);
    }

    #[test]
    fn slash_plan_with_a_description_turns_plan_on_and_sends_it() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/plan migrate the store to sqlite");
        assert!(matches!(&cmds[1], Cmd::SetPlan(true)), "got {cmds:?}");
        assert!(
            cmds.iter().any(
                |c| matches!(c, Cmd::SendPrompt(p) if p.text == "migrate the store to sqlite")
            ),
            "got {cmds:?}"
        );
        assert!(s.plan);
        assert!(matches!(s.phase, Phase::Sampling { .. }));
    }

    #[test]
    fn slash_plan_with_a_description_when_already_on_only_sends_it() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "/plan on");
        let cmds = type_and_submit(&mut s, "/plan sketch it");
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::SetPlan(_))),
            "got {cmds:?}"
        );
        assert!(cmds
            .iter()
            .any(|c| matches!(c, Cmd::SendPrompt(p) if p.text == "sketch it")));
    }

    #[test]
    fn slash_plan_with_a_description_mid_turn_queues_it_after_plan_on() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        let cmds = type_and_submit(&mut s, "/plan then do the rest");
        assert!(
            matches!(&cmds[..], [Cmd::SetPlan(true), Cmd::SendSteer(p)] if p.text == "then do the rest"),
            "got {cmds:?}"
        );
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Steer { text, queued: true }) if text == "then do the rest")
        );
    }

    #[test]
    fn slash_plan_with_a_task_that_starts_with_a_slash_sends_it_verbatim() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/plan /tmp/x is wrong, plan a fix");
        let prompts: Vec<&str> = cmds
            .iter()
            .filter_map(|c| match c {
                Cmd::SendPrompt(p) => Some(p.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(prompts, vec!["/tmp/x is wrong, plan a fix"], "got {cmds:?}");
        assert!(!s
            .transcript
            .iter()
            .any(|i| matches!(i, TranscriptItem::Notice { text } if text.contains("unknown"))));
    }

    #[test]
    fn slash_plan_task_persists_to_history() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/plan draft it");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::AppendHistory(t) if t == "/plan draft it")),
            "got {cmds:?}"
        );
        let toggles = type_and_submit(&mut s, "/plan off");
        assert!(
            !toggles.iter().any(|c| matches!(c, Cmd::AppendHistory(_))),
            "got {toggles:?}"
        );
    }

    #[test]
    fn slash_plan_accepts_yes_no_enable_disable() {
        let mut s = State::test_default();
        for (line, want) in [
            ("/plan yes", true),
            ("/plan no", false),
            ("/plan Enable", true),
            ("/plan DISABLE", false),
        ] {
            let cmds = type_and_submit(&mut s, line);
            assert!(
                matches!(&cmds[..], [Cmd::SetPlan(w)] if *w == want),
                "{line}: got {cmds:?}"
            );
            assert_eq!(s.plan, want, "{line}");
        }
    }

    #[test]
    fn slash_plan_task_keeps_its_inner_spacing() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/plan  two  spaces ");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::SendPrompt(p) if p.text == " two  spaces ")),
            "got {cmds:?}"
        );
    }

    #[test]
    fn slash_plan_with_only_spaces_is_a_bare_toggle() {
        let mut s = State::test_default();
        assert!(matches!(
            &type_and_submit(&mut s, "/plan    ")[..],
            [Cmd::SetPlan(true)]
        ));
    }

    #[test]
    fn slash_plan_with_a_task_carries_its_attached_images() {
        let mut s = State::test_default();
        type_str(&mut s, "/plan fix this layout ");
        update(&mut s, Msg::Paste("/tmp/mockup.png".into()));
        let cmds = press(&mut s, KeyCode::Enter);
        let Some(p) = cmds.iter().find_map(|c| match c {
            Cmd::SendPrompt(p) => Some(p.clone()),
            _ => None,
        }) else {
            panic!("got {cmds:?}");
        };
        assert_eq!(p.images.len(), 1);
        assert_eq!(p.images[0].path, "/tmp/mockup.png");
        assert!(p.text.starts_with("fix this layout"), "{}", p.text);
        assert!(p.text.contains("[Image #1]"), "{}", p.text);
        assert!(!p.text.contains("/plan"), "{}", p.text);
    }

    #[test]
    fn slash_plan_on_off_words_are_case_insensitive() {
        let mut s = State::test_default();
        assert!(matches!(
            &type_and_submit(&mut s, "/plan ON")[..],
            [Cmd::SetPlan(true)]
        ));
        assert!(matches!(
            &type_and_submit(&mut s, "/plan Off")[..],
            [Cmd::SetPlan(false)]
        ));
    }

    /// `/mode plan` was valid before the split. It must point at `/plan`
    /// rather than read as a typo.
    #[test]
    fn slash_mode_plan_redirects_to_the_toggle() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/mode plan");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert!(!s.plan, "the redirect notice must not also flip the axis");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("/plan"))
        );
    }

    #[test]
    fn slash_mode_sets_the_named_mode() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/mode dontask");
        assert!(
            matches!(&cmds[..], [Cmd::SetMode(m)] if m == "dontask"),
            "got {cmds:?}"
        );
        assert_eq!(s.mode, "dontask");
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn slash_mode_accepts_dont_ask_alias_via_shared_parser() {
        // Finding 2 (Plan 2 review, MINOR): the old hardcoded
        // ["ask","auto","plan","dontask"] list rejected the `dont_ask`
        // alias that `PermissionMode::from_str` (and ACP) accept. Now that
        // `/mode` delegates to that parser, the alias must work, and the
        // canonical `as_str()` form ("dontask") is what gets sent/stored —
        // not the raw alias the user typed.
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/mode dont_ask");
        assert!(
            matches!(&cmds[..], [Cmd::SetMode(m)] if m == "dontask"),
            "got {cmds:?}"
        );
        assert_eq!(s.mode, "dontask");
    }

    #[test]
    fn slash_mode_unknown_shows_usage_and_never_reaches_model() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/mode wat");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(s.phase, Phase::Idle);
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("usage"))
        );
    }

    #[test]
    fn slash_effort_sets_the_level() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/effort xhigh");
        assert!(
            matches!(&cmds[..], [Cmd::SetEffort(Some(e))] if e == "xhigh"),
            "got {cmds:?}"
        );
        assert_eq!(s.effort.as_deref(), Some("xhigh"));
        assert_eq!(s.phase, Phase::Idle);
        // The alias goes through the same parser the wire uses, and the
        // canonical spelling is what gets stored and sent.
        let cmds = type_and_submit(&mut s, "/effort x-high");
        assert!(
            matches!(&cmds[..], [Cmd::SetEffort(Some(e))] if e == "xhigh"),
            "got {cmds:?}"
        );
    }

    /// No cycling: five rungs are unguessable, unlike `/plan`'s two states.
    /// 0067: `/model` reports bare, sends a spec without touching the strip,
    /// and the engine's `model_changed` is what moves it — with the cache cost.
    #[test]
    fn slash_model_bare_reports_and_emits_no_cmd() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/model");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(last_notice(&s), "model test-model");
    }

    #[test]
    fn slash_model_emits_set_model_without_touching_the_strip() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/model openai-responses/gpt-5.6");
        assert_eq!(cmds, vec![Cmd::SetModel("openai-responses/gpt-5.6".into())]);
        assert_eq!(s.model, "test-model", "no optimistic update");
    }

    #[test]
    fn slash_model_default_emits_the_default_word() {
        let mut s = State::test_default();
        assert_eq!(
            type_and_submit(&mut s, "/model default"),
            vec![Cmd::SetModel("default".into())]
        );
    }

    #[test]
    fn model_changed_updates_the_strip_and_says_the_cache_cost() {
        let mut s = State::test_default();
        let cmds = upd(
            &mut s,
            json!({"type":"model_changed","model":"openai/gpt-5","previous":"test-model",
                   "context_tokens":41_000,"context_window":400_000}),
        );
        assert_eq!(s.model, "openai/gpt-5");
        assert_eq!(s.context_window, 400_000);
        assert_eq!(
            last_notice(&s),
            "model → openai/gpt-5 · prefix cache cold: ~41.0k tok rebuild on the next turn"
        );
        assert!(cmds.iter().any(|c| matches!(c, Cmd::SetTitle(_))));
    }

    #[test]
    fn a_queued_ack_notices_the_boundary() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::ModelAck {
                result: Ok(json!({"ok": true, "model": "anthropic/x", "applied": false,
                                  "warnings": ["`x` is not in the catalog"]})),
            },
        );
        let notices: Vec<String> = s
            .transcript
            .iter()
            .filter_map(|i| match i {
                TranscriptItem::Notice { text } => Some(text.as_str().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            vec![
                "model → anthropic/x queued for the turn boundary".to_string(),
                "`x` is not in the catalog".to_string()
            ]
        );
        assert_eq!(s.model, "test-model", "the ack never moves the strip");
        update(
            &mut s,
            Msg::ModelAck {
                result: Err("session/set_model: unknown provider `nope`".into()),
            },
        );
        assert_eq!(
            last_notice(&s),
            "session/set_model: unknown provider `nope`"
        );
    }

    #[test]
    fn slash_effort_bare_reports_and_emits_no_cmd() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/effort");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("default"))
        );
    }

    /// 0030 Task 8: bare `/effort` reports the resolved value, never the lie
    /// "default" when the session genuinely runs at the seeded default.
    #[test]
    fn slash_effort_bare_reports_the_session_default_honestly() {
        // Unset with a known session default: named, and marked as a default.
        let mut s = State::test_default();
        s.default_effort = Some("xhigh".into());
        type_and_submit(&mut s, "/effort");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("effort xhigh (default)")),
            "got {:?}",
            s.transcript.last()
        );
        // An explicit set wins, with no default marker.
        type_and_submit(&mut s, "/effort max");
        type_and_submit(&mut s, "/effort");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("effort max") && !text.contains("(default)"))
        );
        // An explicit clear means the provider default — NOT the session
        // default the handshake seeded.
        type_and_submit(&mut s, "/effort default");
        type_and_submit(&mut s, "/effort");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("effort default") && !text.contains("xhigh")),
            "got {:?}",
            s.transcript.last()
        );
    }

    /// The other surface's clear also stops the default being reported.
    #[test]
    fn effort_changed_null_drops_the_session_default() {
        let mut s = State::test_default();
        s.default_effort = Some("xhigh".into());
        upd(&mut s, json!({"type": "effort_changed", "effort": null}));
        assert_eq!(s.effort, None);
        assert_eq!(s.default_effort, None);
    }

    #[test]
    fn slash_effort_default_clears_it() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "/effort max");
        let cmds = type_and_submit(&mut s, "/effort default");
        assert!(matches!(&cmds[..], [Cmd::SetEffort(None)]), "got {cmds:?}");
        assert_eq!(s.effort, None);
    }

    /// `ultra` is the word someone arriving from another harness will try —
    /// the usage line naming the five rungs is what makes that recoverable.
    #[test]
    fn slash_effort_unknown_shows_usage_and_never_reaches_model() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/effort ultra");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(s.effort, None);
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("usage"))
        );
    }

    #[test]
    fn status_line_shows_the_effort() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "/status");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("effort default")),
            "got {:?}",
            s.transcript.last()
        );
        type_and_submit(&mut s, "/effort high");
        type_and_submit(&mut s, "/status");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("effort high"))
        );
    }

    /// 0036: a `tool_flagged` update is a loud Notice plus the running chip
    /// count — allowed and refused directions worded apart, and the count
    /// only ever grows.
    #[test]
    fn tool_flagged_notices_and_bumps_the_chip_count() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "tool_flagged", "name": "write", "summary": "write Makefile",
                   "why": "protected write", "denied": false}),
        );
        assert_eq!(s.flag_count, 1);
        assert!(
            last_notice(&s).starts_with("⚑ allowed with notice: write Makefile"),
            "{}",
            last_notice(&s)
        );
        upd(
            &mut s,
            json!({"type": "tool_flagged", "name": "write", "summary": "write /outside",
                   "why": "outside-session write", "denied": true}),
        );
        assert_eq!(s.flag_count, 2, "the chip is a running count");
        assert!(
            last_notice(&s).starts_with("⚑ refused: write /outside"),
            "{}",
            last_notice(&s)
        );
    }

    /// A change made by another attached surface reaches this one.
    #[test]
    fn effort_changed_updates_the_state() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type": "effort_changed", "effort": "max"}));
        assert_eq!(s.effort.as_deref(), Some("max"));
        // Null is "the provider's own default", not "missing".
        upd(&mut s, json!({"type": "effort_changed", "effort": null}));
        assert_eq!(s.effort, None);
    }

    #[test]
    fn config_options_update_plan_and_effort() {
        let mut s = State::test_default();
        s.default_effort = Some("xhigh".into());
        upd(
            &mut s,
            json!({"type": "config_options", "plan": true, "effort": "xhigh"}),
        );
        assert!(s.plan);
        assert_eq!(s.effort, None);
        upd(
            &mut s,
            json!({"type": "config_options", "plan": false, "effort": "max"}),
        );
        assert!(!s.plan);
        assert_eq!(s.effort.as_deref(), Some("max"));
        upd(
            &mut s,
            json!({"type": "config_options", "plan": false, "effort": "default"}),
        );
        assert_eq!(s.effort, None);
        assert_eq!(s.default_effort, None);
    }

    // --- /goal (plan 0034) ------------------------------------------

    #[test]
    fn slash_goal_when_idle_sets_and_submits_the_condition_as_the_prompt() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/goal   all tests pass  ");
        // Set first, then the prompt: the engine's command channel is FIFO,
        // so the goal is armed before the turn it should gate is admitted.
        assert!(
            matches!(
                &cmds[..],
                [Cmd::SetGoal(Some(g)), Cmd::SendPrompt(p), Cmd::SetTitle(_), Cmd::ProgramStatus(_)]
                    if g == "all tests pass" && p.text == "all tests pass" && p.images.is_empty()
            ),
            "got {cmds:?}"
        );
        assert_eq!(s.goal.as_deref(), Some("all tests pass"));
        assert_eq!(s.phase, Phase::Sampling { ticks: 0 });
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::User { text }) if text == "all tests pass"),
            "the condition is the directive, and it shows as one"
        );
        // The notice precedes the directive it announces.
        let n = s.transcript.len();
        assert!(
            matches!(&s.transcript[n - 2], TranscriptItem::Notice { text } if text.as_str().contains("working toward it now")),
            "{:?}",
            s.transcript[n - 2]
        );
    }

    /// Mid-turn, `/goal` only arms the gate (it fires when this turn ends);
    /// nothing is submitted and nothing is steered.
    #[test]
    fn slash_goal_while_a_turn_runs_only_sets() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 7 };
        let before = s.transcript.len();
        let cmds = type_and_submit(&mut s, "/goal ship it");
        assert!(
            matches!(&cmds[..], [Cmd::SetGoal(Some(g))] if g == "ship it"),
            "got {cmds:?}"
        );
        assert_eq!(s.phase, Phase::Sampling { ticks: 7 });
        assert!(
            !s.transcript[before..].iter().any(|i| matches!(
                i,
                TranscriptItem::User { .. } | TranscriptItem::Steer { .. }
            )),
            "a mid-turn set neither prompts nor steers"
        );
        assert!(
            last_notice(&s).contains("keeps going until it is met"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn slash_goal_every_clear_word_ends_it_and_clearing_nothing_stays_local() {
        for word in ["clear", "stop", "off", "reset", "none", "cancel"] {
            let mut s = State::test_default();
            type_and_submit(&mut s, "/goal ship it");
            s.goal_ticks = 5;
            s.goal_turns = 2;
            let cmds = type_and_submit(&mut s, &format!("/goal {word}"));
            assert!(
                matches!(&cmds[..], [Cmd::SetGoal(None)]),
                "{word}: {cmds:?}"
            );
            assert_eq!(s.goal, None, "{word}");
            assert_eq!((s.goal_ticks, s.goal_turns), (0, 0), "{word}");
        }
        // Clearing when none is active sends nothing — the engine treats it
        // as a no-op and so does the surface.
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/goal clear");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert!(
            last_notice(&s).contains("no goal set"),
            "{}",
            last_notice(&s)
        );
    }

    /// 0051: clearing echoes what it ended — a goal set an hour ago is not
    /// something the human still has on screen.
    #[test]
    fn slash_goal_clear_echoes_the_condition() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "/goal ship it");
        let cmds = type_and_submit(&mut s, "/goal clear");
        assert_eq!(cmds, vec![Cmd::SetGoal(None)]);
        assert!(
            last_notice(&s).contains("goal cleared: ship it"),
            "{}",
            last_notice(&s)
        );
    }

    /// Bare `/goal` is the status surface: spend from the event, the
    /// evaluator's last words on their own line, the stall named, and — with
    /// nothing active — the goal that resolved this session.
    #[test]
    fn slash_goal_bare_shows_spend_reason_and_the_resolved_summary() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "goal_changed", "goal": "tests pass"}),
        );
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "not_yet", "reason": "no commit yet",
                   "turns": 4, "usage": {"input_tokens": 41_214, "output_tokens": 3_100}}),
        );
        s.goal_ticks = 12 * 60 * crate::anim::TICK_HZ;
        type_and_submit(&mut s, "/goal");
        let lines = tail_notices(&s, 2);
        assert!(
            lines[0].contains("◎ goal active · 12m · 4 turn(s) · 41.2k in / 3.1k out — tests pass"),
            "{lines:?}"
        );
        assert!(lines[1].contains("last check: no commit yet"), "{lines:?}");

        // A stall keeps the goal, and the line says it is resting.
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "stalled",
                   "reason": "no tool ran in the last 8 goal turns", "turns": 8,
                   "usage": {"input_tokens": 80_000, "output_tokens": 6_000}}),
        );
        type_and_submit(&mut s, "/goal");
        let lines = tail_notices(&s, 2);
        assert!(
            lines[0].contains("◎ goal armed (paused after idle turns) · 12m"),
            "{lines:?}"
        );

        // Resolution: the clear lands first and takes the condition with it,
        // so the verdict has to be told what it resolved.
        upd(&mut s, json!({"type": "goal_changed", "goal": null}));
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "met", "reason": "green",
                   "turns": 9, "usage": {"input_tokens": 90_000, "output_tokens": 7_000}}),
        );
        type_and_submit(&mut s, "/goal");
        assert!(
            last_notice(&s).contains("◎ last goal achieved after 9 turn(s) — tests pass"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn slash_goal_bare_reports_and_overlong_shows_usage() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/goal");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert!(
            last_notice(&s).contains("no goal set"),
            "{}",
            last_notice(&s)
        );

        type_and_submit(&mut s, "/goal ship it");
        s.goal_ticks = 2 * 60 * crate::anim::TICK_HZ;
        s.goal_turns = 3;
        type_and_submit(&mut s, "/goal");
        let text = last_notice(&s);
        assert!(
            text.contains("◎ goal active · 2m · 3 turn(s) · 0 in / 0 out — ship it"),
            "{text}"
        );

        let cmds = slash(&mut s, &format!("goal {}", "x".repeat(4001)));
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert!(last_notice(&s).contains("usage"), "{}", last_notice(&s));
        assert_eq!(
            s.goal.as_deref(),
            Some("ship it"),
            "a rejected set must not clobber the active goal"
        );
    }

    /// Seed-then-correct like `mode_changed`: another surface's set resets
    /// the counters, a confirmation of this surface's own optimistic update
    /// leaves them alone, and the engine's own clear (a met verdict) lands.
    #[test]
    fn goal_changed_seeds_corrects_and_resets_counters() {
        let mut s = State::test_default();
        s.goal_ticks = 99;
        s.goal_turns = 4;
        upd(
            &mut s,
            json!({"type": "goal_changed", "goal": "tests pass"}),
        );
        assert_eq!(s.goal.as_deref(), Some("tests pass"));
        assert_eq!((s.goal_ticks, s.goal_turns), (0, 0));
        s.goal_ticks = 7;
        upd(
            &mut s,
            json!({"type": "goal_changed", "goal": "tests pass"}),
        );
        assert_eq!(s.goal_ticks, 7, "a confirmation must not reset the clock");
        upd(&mut s, json!({"type": "goal_changed", "goal": null}));
        assert_eq!(s.goal, None);
    }

    #[test]
    fn goal_verdict_updates_turns_and_leaves_a_notice() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "not_yet",
                   "reason": "no commit yet", "turns": 2}),
        );
        assert_eq!(s.goal_turns, 2);
        assert!(
            last_notice(&s).contains("(turn 2): not yet — no commit yet"),
            "{}",
            last_notice(&s)
        );
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "met", "reason": "done", "turns": 3}),
        );
        assert!(
            last_notice(&s).contains("achieved after 3 turn(s)"),
            "{}",
            last_notice(&s)
        );
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "eval_failed", "reason": "", "turns": 4}),
        );
        assert!(
            last_notice(&s).contains("stays active"),
            "{}",
            last_notice(&s)
        );
    }

    /// A `stalled` verdict names what to do next and leaves the goal alone:
    /// the clear, when it comes, arrives as `goal_changed` — never inferred
    /// from a verdict tag (0051 T1).
    #[test]
    fn goal_verdict_stalled_and_error_notices_name_the_next_step() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "goal_changed", "goal": "tests pass"}),
        );
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "stalled",
                   "reason": "no tool ran in the last 8 goal turns", "turns": 8}),
        );
        let text = last_notice(&s);
        assert!(
            text.contains("◎ goal paused after 8 turn(s) without a tool call"),
            "{text}"
        );
        assert!(text.contains("your next prompt re-arms it"), "{text}");
        assert_eq!(
            s.goal.as_deref(),
            Some("tests pass"),
            "a stall must not clear the goal locally"
        );

        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "error",
                   "reason": "authentication failed: revoked", "turns": 2}),
        );
        let text = last_notice(&s);
        assert!(
            text.contains("◎ goal cleared after an unrecoverable error"),
            "{text}"
        );
        assert!(text.contains("authentication failed: revoked"), "{text}");
        assert!(text.contains("run /goal again to continue"), "{text}");
    }

    /// Durable session state, like `mode_changed`: a detached turn's goal
    /// updates still land — the engine may resolve the goal mid-detach.
    #[test]
    fn an_idle_confirm_returns_to_idle_when_answered() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 9,
                summary: "remember → project memory: \"x\"".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        assert!(matches!(s.modals.front(), Some(Modal::Ask(_))));
        let cmds = press(&mut s, KeyCode::Char('y'));
        assert!(matches!(
            cmds[..],
            [
                Cmd::ReplyPermission {
                    req_id: 9,
                    allow: true,
                    ..
                },
                ..
            ]
        ));
        assert_eq!(s.phase, Phase::Idle, "no turn to resume");
        // A tool ask mid-turn still resumes the turn.
        s.phase = Phase::Sampling { ticks: 0 };
        update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 10,
                summary: "bash: ls".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        press(&mut s, KeyCode::Char('y'));
        assert_eq!(s.phase, Phase::Sampling { ticks: 0 });
    }

    #[test]
    fn remember_bare_requests_a_report_any_time() {
        let mut s = State::test_default();
        assert_eq!(
            type_and_submit(&mut s, "/remember"),
            vec![Cmd::Remember(None)]
        );
        s.phase = Phase::Sampling { ticks: 0 };
        assert_eq!(
            type_and_submit(&mut s, "/remember   "),
            vec![Cmd::Remember(None)],
            "a read is safe mid-turn"
        );
    }

    #[test]
    fn remember_with_text_is_refused_mid_turn_and_in_read_only_mode() {
        let mut s = State::test_default();
        // No dial known / read-only: refused locally, nothing sent.
        assert!(type_and_submit(&mut s, "/remember x").is_empty());
        assert!(
            last_notice(&s).contains("memory is read-only"),
            "{}",
            last_notice(&s)
        );
        s.memory_mode = Some("read-only".into());
        assert!(type_and_submit(&mut s, "/remember x").is_empty());
        assert!(
            last_notice(&s).contains("[memory] mode"),
            "{}",
            last_notice(&s)
        );
        // read-write but a turn is running: wait.
        s.memory_mode = Some("read-write".into());
        s.phase = Phase::Sampling { ticks: 0 };
        assert!(type_and_submit(&mut s, "/remember x").is_empty());
        assert!(
            last_notice(&s).contains("wait for the turn to end"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn remember_with_text_sends_the_normalized_note_when_idle() {
        let mut s = State::test_default();
        s.memory_mode = Some("read-write".into());
        let cmds = type_and_submit(&mut s, "/remember   the tests   need nextest  ");
        assert_eq!(
            cmds,
            vec![Cmd::Remember(Some("the tests need nextest".into()))]
        );
        // The ack: an error is a notice, a success is silent (memory_changed speaks).
        update(
            &mut s,
            Msg::RememberAck {
                result: Err("not saved".into()),
            },
        );
        assert_eq!(last_notice(&s), "not saved");
        let before = s.transcript.len();
        update(&mut s, Msg::RememberAck { result: Ok(()) });
        assert_eq!(s.transcript.len(), before);
    }

    #[test]
    fn memory_changed_and_memory_report_become_notices() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "memory_changed", "note": "tests need nextest", "bytes": 80}),
        );
        assert_eq!(
            last_notice(&s),
            "remembered — loads next session: tests need nextest"
        );
        upd(
            &mut s,
            json!({"type": "memory_report", "mode": "read-only", "path": "/d/MEMORY.md",
                   "bytes": 45, "cap": 16384,
                   "entries": [{"date": "2026-10-01", "note": "one"}, {"date": "2026-10-02", "note": "two"}]}),
        );
        let n = s.transcript.len();
        let texts: Vec<String> = s.transcript[n - 3..]
            .iter()
            .map(|t| match t {
                TranscriptItem::Notice { text } => text.as_str().to_string(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(texts[0], "- 2026-10-01: one");
        assert_eq!(texts[1], "- 2026-10-02: two");
        assert_eq!(texts[2], "/d/MEMORY.md · 45/16384 B · mode read-only");
        upd(
            &mut s,
            json!({"type": "memory_report", "mode": "read-write", "path": "/d/MEMORY.md",
                   "bytes": 0, "cap": 16384, "entries": []}),
        );
        let n = s.transcript.len();
        assert!(
            matches!(&s.transcript[n - 2], TranscriptItem::Notice { text } if text.as_str() == "no notes yet")
        );
    }

    #[test]
    fn memory_updates_are_not_absorbed_by_a_detached_turn() {
        let mut s = State::test_default();
        s.detached_turns = 1;
        upd(
            &mut s,
            json!({"type": "memory_changed", "note": "kept", "bytes": 10}),
        );
        assert!(last_notice(&s).contains("kept"), "{}", last_notice(&s));
        upd(
            &mut s,
            json!({"type": "memory_report", "mode": "read-write", "path": "/p", "bytes": 0, "cap": 1, "entries": []}),
        );
        assert!(last_notice(&s).contains("mode read-write"));
    }

    #[test]
    fn status_line_shows_the_memory_dial() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "/status");
        assert!(
            !last_notice(&s).contains("memory"),
            "unknown dial stays silent"
        );
        s.memory_mode = Some("read-write".into());
        type_and_submit(&mut s, "/status");
        assert!(
            last_notice(&s).contains("· memory read-write"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn goal_updates_survive_a_detached_turn() {
        let mut s = State::test_default();
        s.detached_turns = 1;
        upd(
            &mut s,
            json!({"type": "goal_changed", "goal": "tests pass"}),
        );
        assert_eq!(s.goal.as_deref(), Some("tests pass"));
        upd(
            &mut s,
            json!({"type": "goal_verdict", "verdict": "not_yet", "reason": "r", "turns": 2}),
        );
        assert_eq!(s.goal_turns, 2);
    }

    /// The goal's clock advances only while a goal is set (and, like every
    /// tick, only arrives while a turn runs).
    #[test]
    fn the_goal_clock_advances_only_while_a_goal_is_set() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        update(&mut s, Msg::Tick);
        assert_eq!(s.goal_ticks, 0);
        s.goal = Some("g".into());
        update(&mut s, Msg::Tick);
        assert_eq!(s.goal_ticks, 1);
    }

    #[test]
    fn status_line_shows_an_active_goal() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "/goal ship it");
        type_and_submit(&mut s, "/status");
        assert!(
            last_notice(&s).contains("◎ goal active"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn unknown_slash_command_never_reaches_the_model() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/frobnicate now");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert!(
            matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.contains("/frobnicate"))
        );
    }

    fn slash(s: &mut State, rest: &str) -> Vec<Cmd> {
        slash_command(s, rest, paste::PromptPayload::text_only(format!("/{rest}")))
    }

    fn last_notice(s: &State) -> String {
        match s.transcript.last() {
            Some(TranscriptItem::Notice { text }) => text.as_str().to_string(),
            other => panic!("expected a notice, got {other:?}"),
        }
    }

    /// The last `n` notices, oldest first — for the commands that answer on
    /// more than one line.
    fn tail_notices(s: &State, n: usize) -> Vec<String> {
        let mut found: Vec<String> = s
            .transcript
            .iter()
            .rev()
            .filter_map(|i| match i {
                TranscriptItem::Notice { text } => Some(text.as_str().to_string()),
                _ => None,
            })
            .take(n)
            .collect();
        found.reverse();
        found
    }

    /// 0070 T11: `/review [target]` is a prompt the model turns into a
    /// `spawn` of the built-in reviewer — never an engine call of its own.
    #[test]
    fn slash_review_desugars_to_a_spawn_prompt_with_the_target() {
        let mut s = State::test_default();
        let cmds = slash(&mut s, "review src/foo.rs");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("expected a prompt, got {cmds:?}");
        };
        assert!(
            cmds.iter().all(|c| matches!(
                c,
                Cmd::SendPrompt(_) | Cmd::SetTitle(_) | Cmd::ProgramStatus(_)
            )),
            "a prompt and nothing engine-side: {cmds:?}"
        );
        assert!(p.text.contains("agent_type: \"review\""), "{}", p.text);
        assert!(p.text.contains("Review src/foo.rs."), "{}", p.text);
        assert!(p.text.ends_with("do not act on them."));
    }

    #[test]
    fn slash_review_without_a_target_reviews_the_working_tree() {
        let mut s = State::test_default();
        let cmds = slash(&mut s, "review");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("{cmds:?}");
        };
        assert!(
            p.text
                .contains("Review the uncommitted changes in the working tree"),
            "{}",
            p.text
        );
    }

    #[test]
    fn slash_review_is_a_builtin_so_a_skill_named_review_is_shadowed() {
        let mut s = State::test_default();
        s.set_skills(vec![("review".into(), "a skill".into())]);
        let cmds = slash(&mut s, "review HEAD~1..HEAD");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("{cmds:?}");
        };
        assert!(p.text.contains("agent_type: \"review\""), "{}", p.text);
        assert!(!p.text.contains("Load the skill"));
        // And the popup lists it once, as the built-in.
        assert_eq!(s.commands.iter().filter(|c| c.name == "review").count(), 2);
        assert!(
            s.commands
                .iter()
                .find(|c| c.name == "review")
                .unwrap()
                .builtin
        );
    }

    /// 0044: `/<recipe>` desugars to a prompt naming the saved workflow; the
    /// model makes the tool call. Arguments ride verbatim; none means no
    /// trailing clause. Precedence is builtin > skill > workflow.
    #[test]
    fn a_saved_workflow_slash_desugars_to_a_prompt_below_builtins_and_skills() {
        let mut s = State::test_default();
        s.set_skills(vec![("refactor".into(), String::new())]);
        s.set_workflows(vec![
            ("review-changes".into(), String::new()),
            ("refactor".into(), String::new()),
            ("context".into(), String::new()),
        ]);
        let cmds = slash(&mut s, "review-changes crates/hotl-workflow");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("expected a prompt, got {cmds:?}");
        };
        assert_eq!(
            p.text,
            "Run the saved workflow `review-changes` with the `workflow` tool (name = \"review-changes\"). Arguments: crates/hotl-workflow"
        );
        let mut s2 = State::test_default();
        s2.set_workflows(vec![("review-changes".into(), String::new())]);
        let cmds = slash(&mut s2, "review-changes");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("{cmds:?}")
        };
        assert!(
            p.text.ends_with("(name = \"review-changes\")."),
            "{}",
            p.text
        );

        // A skill wins over a same-named recipe; a builtin over both.
        s.phase = Phase::Idle;
        let cmds = slash(&mut s, "refactor");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("{cmds:?}")
        };
        assert!(
            p.text.starts_with("Load the skill `refactor`"),
            "{}",
            p.text
        );
        assert_eq!(slash(&mut s, "context"), vec![Cmd::RequestContext]);
        assert_eq!(slash(&mut s, "workflows"), vec![Cmd::RequestWorkflows]);
    }

    #[test]
    fn a_job_started_frame_adds_the_chip_and_job_done_removes_it() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "job_started", "id": "t1", "job": "a1b2c3", "pid": 42, "command": "cargo test", "detached": false}),
        );
        assert_eq!(s.jobs_running, 1);
        upd(
            &mut s,
            json!({"type": "job_started", "id": "t2", "job": "d4e5f6", "pid": 43, "command": "sleep 9", "detached": true}),
        );
        assert_eq!(s.jobs_running, 2);
        upd(
            &mut s,
            json!({"type": "job_done", "id": "t1", "job": "a1b2c3", "rc": "0", "secs": 252, "stopped_by": null}),
        );
        assert_eq!(s.jobs_running, 1);
        // A stray done never underflows.
        upd(
            &mut s,
            json!({"type": "job_done", "job": "x", "rc": "0", "secs": 1}),
        );
        upd(
            &mut s,
            json!({"type": "job_done", "job": "y", "rc": "0", "secs": 1}),
        );
        assert_eq!(s.jobs_running, 0);
    }

    #[test]
    fn job_done_pushes_a_notice_with_exit_and_duration() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "job_done", "job": "a1b2c3", "rc": "0", "secs": 252, "stopped_by": null}),
        );
        assert_eq!(last_notice(&s), "job a1b2c3 ended · exit 0 · 4m 12s");
        upd(
            &mut s,
            json!({"type": "job_done", "job": "d4e5f6", "rc": "killed:SIGKILL", "secs": 38, "stopped_by": "timeout"}),
        );
        assert_eq!(
            last_notice(&s),
            "job d4e5f6 ended · exit killed:SIGKILL · 38s · stopped by timeout"
        );
    }

    #[test]
    fn slash_jobs_requests_the_report_and_stop_sends_the_id() {
        let mut s = State::test_default();
        assert_eq!(type_and_submit(&mut s, "/jobs"), vec![Cmd::RequestJobs]);
        assert_eq!(
            type_and_submit(&mut s, "/jobs stop a1b2c3"),
            vec![Cmd::StopJob("a1b2c3".into())]
        );
        assert!(type_and_submit(&mut s, "/jobs frob").is_empty());
        assert!(
            last_notice(&s).contains("usage: /jobs"),
            "{}",
            last_notice(&s)
        );
        assert!(type_and_submit(&mut s, "/jobs stop").is_empty());
    }

    #[test]
    fn slash_permissions_requests_the_report() {
        let mut s = State::test_default();
        assert_eq!(
            type_and_submit(&mut s, "/permissions"),
            vec![Cmd::RequestPermissions]
        );
        s.phase = Phase::Sampling { ticks: 0 };
        assert_eq!(
            type_and_submit(&mut s, "/permissions"),
            vec![Cmd::RequestPermissions],
            "works while a turn runs"
        );
        upd(
            &mut s,
            json!({"type": "permissions_report", "mode": "ask", "plan": false,
                "rules": [
                    {"kind": "allow", "source": "user", "text": "bash prefix \"cargo \""},
                    {"kind": "deny", "source": "admin", "text": "bash prefix \"git push\""},
                ],
                "grants": [{"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"}],
                "hosts": [{"host": "example.com", "allowed": false}]}),
        );
        let Some(TranscriptItem::PermissionsReport(r)) = s.transcript.last() else {
            panic!("{:?}", s.transcript.last());
        };
        assert_eq!(r.mode, "ask");
        assert!(!r.plan);
        assert_eq!(r.rules.len(), 2);
        assert_eq!(r.rules[1].kind, "deny");
        assert_eq!(r.rules[1].source, "admin");
        assert_eq!(r.grants[0].id, 1);
        assert_eq!(r.grants[0].text, "cargo test -p hotl-tui");
        assert_eq!(r.hosts, vec![("example.com".to_string(), false)]);
        upd(&mut s, json!({"type": "permissions_report"}));
        assert_eq!(
            last_notice(&s),
            "could not read the permissions report the engine sent"
        );
    }

    #[test]
    fn slash_permissions_forget_sends_the_argument() {
        let mut s = State::test_default();
        for arg in ["1", "example.com", "all"] {
            assert_eq!(
                type_and_submit(&mut s, &format!("/permissions forget {arg}")),
                vec![Cmd::ForgetPermission(arg.into())]
            );
        }
        for bad in ["/permissions forget", "/permissions frob"] {
            assert!(type_and_submit(&mut s, bad).is_empty());
            assert!(
                last_notice(&s).starts_with("usage: /permissions"),
                "{}",
                last_notice(&s)
            );
        }
        let grant = json!({"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"});
        let host = |h: &str, a: bool| json!({"host": h, "allowed": a});
        let forgot = |target: &str, grants: Value, hosts: Value| json!({"type": "permissions_forgot", "target": target, "grants": grants, "hosts": hosts});
        upd(&mut s, forgot("1", json!([grant]), json!([])));
        assert_eq!(
            last_notice(&s),
            "forgot session pass 1 (bash cargo test -p hotl-tui)"
        );
        upd(
            &mut s,
            forgot(
                "example.com",
                json!([]),
                json!([host("example.com", false)]),
            ),
        );
        assert_eq!(
            last_notice(&s),
            "forgot \"example.com\" — it will ask again"
        );
        let two = json!([grant, {"id": 2, "tool": "edit", "text": "src/lib.rs"}]);
        upd(
            &mut s,
            forgot(
                "all",
                two,
                json!([host("a.example", true), host("b.example", false)]),
            ),
        );
        assert_eq!(last_notice(&s), "forgot 2 session passes and 2 hosts");
        upd(
            &mut s,
            forgot("all", json!([grant]), json!([host("a.example", true)])),
        );
        assert_eq!(last_notice(&s), "forgot 1 session pass and 1 host");
        upd(&mut s, forgot("7", json!([]), json!([])));
        assert_eq!(last_notice(&s), "nothing matches \"7\"");
    }

    #[test]
    fn the_command_table_has_permissions() {
        let cmds = complete::builtins();
        let permissions = cmds
            .iter()
            .find(|c| c.name == "permissions")
            .expect("permissions is a built-in");
        assert_eq!(
            permissions.description,
            "what is allowed, and session passes to remove"
        );
        let mut s = State::test_default();
        slash(&mut s, "status");
        assert!(
            last_notice(&s).ends_with(" · /permissions /cost /context for more"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn a_jobs_report_renders_one_row_per_job_and_malformed_or_empty_ones_notice() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "jobs_report", "jobs": [
                {"id": "a1b2c3", "pid": 42, "command": "cargo nextest run", "started_ms": 1, "detached": false, "state": "running", "rc": null, "secs": 252},
                {"id": "d4e5f6", "pid": 43, "command": "sleep 1", "started_ms": 1, "detached": true, "state": "done", "rc": "0", "secs": 1}
            ]}),
        );
        let Some(TranscriptItem::JobsReport(rows)) = s.transcript.last() else {
            panic!("{:?}", s.transcript.last());
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            JobRow {
                id: "a1b2c3".into(),
                state: "running".into(),
                rc: None,
                secs: 252,
                command: "cargo nextest run".into(),
                detached: false,
            }
        );
        assert_eq!(rows[1].rc.as_deref(), Some("0"));
        assert!(rows[1].detached);
        upd(&mut s, json!({"type": "jobs_report", "jobs": []}));
        assert_eq!(last_notice(&s), "no background jobs in this session");
        upd(&mut s, json!({"type": "jobs_report"}));
        assert!(
            last_notice(&s).contains("could not read"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn the_chip_survives_a_turn_end_and_a_detached_turn() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "job_started", "job": "a1b2c3", "pid": 42, "command": "x", "detached": false}),
        );
        update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "end_turn".into(),
                outcome_text: None,
                usage: json!({}),
                finished_at: None,
            },
        );
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(s.jobs_running, 1, "a job outlives the turn");
        // And a detached turn's job frames are not absorbed.
        s.detached_turns = 1;
        upd(
            &mut s,
            json!({"type": "job_done", "job": "a1b2c3", "rc": "0", "secs": 3}),
        );
        assert_eq!(s.jobs_running, 0);
        assert!(last_notice(&s).contains("job a1b2c3 ended"));
    }

    #[test]
    fn a_workflows_report_becomes_an_item_and_malformed_or_empty_ones_notice() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::Update(json!({"type": "workflows_report", "runs": [{
                "id": "r1", "name": "review-changes", "status": "running", "tokens": 41_200, "elapsed_ms": 192_000,
                "phases": [
                    {"title": "Review", "agents": [{"status": "done"}, {"status": "done"}]},
                    {"title": "Verify", "agents": [{"status": "done"}, {"status": "failed"}, {"status": "running"}]},
                    {"title": "Find", "agents": []}
                ]
            }]})),
        );
        let Some(TranscriptItem::WorkflowsReport(runs)) = s.transcript.last() else {
            panic!("{:?}", s.transcript.last());
        };
        assert_eq!(runs.len(), 1);
        assert_eq!(
            (
                runs[0].name.as_str(),
                runs[0].status.as_str(),
                runs[0].tokens,
                runs[0].elapsed_ms
            ),
            ("review-changes", "running", 41_200, 192_000)
        );
        assert_eq!(
            runs[0].phases,
            vec![
                WorkflowPhase {
                    title: "Review".into(),
                    settled: 2,
                    started: 2,
                    failed: 0
                },
                WorkflowPhase {
                    title: "Verify".into(),
                    settled: 2,
                    started: 3,
                    failed: 1
                },
                WorkflowPhase {
                    title: "Find".into(),
                    settled: 0,
                    started: 0,
                    failed: 0
                },
            ]
        );
        update(&mut s, Msg::Update(json!({"type": "workflows_report"})));
        assert!(last_notice(&s).contains("could not read the workflows report"));
        update(
            &mut s,
            Msg::Update(json!({"type": "workflows_report", "runs": []})),
        );
        assert_eq!(last_notice(&s), "no workflows have run in this process");
    }

    #[test]
    fn rename_uses_the_shared_normalizer() {
        let mut s = State::test_default();
        slash(&mut s, "rename   spaced name  ");
        assert_eq!(s.session_name.as_deref(), Some("spaced name"));
        slash(&mut s, &format!("rename {}", "x".repeat(65)));
        assert!(last_notice(&s).contains("1–64"));
        // The one source of truth, not a copy of its rules.
        assert_eq!(
            hotl_types::normalize_session_name("  ok  ").as_deref(),
            Some("ok")
        );
    }

    #[test]
    fn the_new_builtins_dispatch_and_are_completable() {
        // `complete::BUILTINS` and `slash_command`'s arms must agree — the pin
        // test below covers the set; this covers each one's effect.
        let mut s = State::test_default();
        assert!(slash(&mut s, "help").is_empty());
        assert!(s.help_open);

        let mut s = State::test_default();
        s.mode = "bypass".into();
        s.plan = true;
        s.model = "claude-opus-4-8".into();
        slash(&mut s, "status");
        let text = last_notice(&s);
        assert!(
            text.contains("bypass") && text.contains("plan") && text.contains("claude-opus-4-8"),
            "{text}"
        );

        let mut s = State::test_default();
        s.session_usage.input = 1_500;
        slash(&mut s, "cost");
        assert!(last_notice(&s).contains("1.5k"), "{}", last_notice(&s));

        let mut s = State::test_default();
        s.transcript = vec![TranscriptItem::Notice { text: "old".into() }];
        slash(&mut s, "clear");
        assert_eq!(
            s.transcript.len(),
            1,
            "the clear notice replaces the transcript"
        );
        assert!(
            last_notice(&s).contains("view"),
            "must not imply the log was cleared: {}",
            last_notice(&s)
        );

        let mut s = State::test_default();
        assert_eq!(slash(&mut s, "quit"), vec![Cmd::Quit]);
    }

    #[test]
    fn unknown_slash_still_reaches_no_model() {
        let mut s = State::test_default();
        let cmds = slash(&mut s, "frobnicate");
        assert!(cmds.is_empty(), "an unknown word must not become a prompt");
        assert!(last_notice(&s).contains("unknown command"));
    }

    #[test]
    fn a_prompt_starting_with_a_path_is_sent_as_a_prompt() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/etc/hosts has a duplicate");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::SendPrompt(p) if p.text == "/etc/hosts has a duplicate")),
            "{cmds:?}"
        );
        assert!(
            cmds.contains(&Cmd::AppendHistory("/etc/hosts has a duplicate".into())),
            "{cmds:?}"
        );
    }

    #[test]
    fn an_unknown_command_keeps_the_draft_and_suggests_one() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/exti");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(
            last_notice(&s),
            "unknown command /exti — did you mean /exit? (/help lists commands)"
        );
        assert_eq!(s.editor.text(), "/exti");
        assert_eq!(s.editor.cursor(), (0, 5));
    }

    #[test]
    fn an_unknown_command_with_no_near_match_points_at_help() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/zzzzzz now");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(
            last_notice(&s),
            "unknown command /zzzzzz (/help lists commands)"
        );
        assert_eq!(s.editor.text(), "/zzzzzz now");
    }

    #[test]
    fn a_word_a_command_starts_with_counts_as_near() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "/permis x");
        assert_eq!(
            last_notice(&s),
            "unknown command /permis — did you mean /permissions? (/help lists commands)"
        );
    }

    #[test]
    fn slash_exit_quits() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/exit");
        assert!(cmds.contains(&Cmd::Quit), "{cmds:?}");
        assert!(
            !crate::complete::builtins().iter().any(|c| c.name == "exit"),
            "/exit stays out of the popup"
        );
    }

    #[test]
    fn a_skill_named_like_a_path_segment_still_runs() {
        let mut s = with_skills(&[("etc", "a skill")]);
        let cmds = type_and_submit(&mut s, "/etc run");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::SendPrompt(p) if p.text.contains("skill `etc`"))),
            "{cmds:?}"
        );
    }

    #[test]
    fn bare_mode_reports_the_current_mode() {
        let mut s = State::test_default();
        s.mode = "dontask".into();
        let cmds = slash(&mut s, "mode");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(
            last_notice(&s),
            "mode dontask — /mode <ask|bypass|dontask> to change"
        );
    }

    #[test]
    fn mode_bypass_says_what_changed() {
        let mut s = State::test_default();
        assert_eq!(
            slash(&mut s, "mode bypass"),
            vec![Cmd::SetMode("bypass".into())]
        );
        assert_eq!(
            last_notice(&s),
            "mode bypass — tool calls now run without asking"
        );
        slash(&mut s, "mode ask");
        assert_eq!(
            last_notice(&s),
            "mode ask — hotl asks before a tool call that changes something"
        );
        slash(&mut s, "mode dontask");
        assert_eq!(
            last_notice(&s),
            "mode dontask — a call no rule allows is refused without asking"
        );
    }

    #[test]
    fn an_unknown_color_changes_nothing() {
        let mut s = State::test_default();
        s.session_color = Some("blue".into());
        let cmds = slash(&mut s, "color bleu");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.session_color.as_deref(), Some("blue"));
        assert_eq!(last_notice(&s), "no color \"bleu\" — /color lists them");
    }

    #[test]
    fn color_random_picks_one() {
        let names: Vec<&str> = hotl_theme::SESSION_COLORS.iter().map(|(n, _)| *n).collect();
        let mut seen = std::collections::BTreeSet::new();
        for at in 0..16 {
            let mut s = State::test_default();
            s.now_ms = at;
            let cmds = slash(&mut s, "color random");
            let picked = s.session_color.clone().expect("a color");
            assert!(names.contains(&picked.as_str()), "{picked}");
            assert_eq!(cmds[0], Cmd::SetColor(Some(picked.clone())));
            assert_eq!(last_notice(&s), format!("session color: {picked}"));
            seen.insert(picked);
        }
        assert!(seen.len() > 1, "{seen:?}");
    }

    /// 0066: `/compact` asks the engine to fold and is never a prompt.
    #[test]
    fn slash_compact_asks_the_engine_to_fold_and_never_prompts() {
        let mut s = State::test_default();
        let before = s.transcript.len();
        assert_eq!(slash(&mut s, "compact"), vec![Cmd::Fold(None)]);
        assert_eq!(
            slash(&mut s, "compact finish the auth refactor"),
            vec![Cmd::Fold(Some("finish the auth refactor".into()))]
        );
        assert_eq!(s.transcript.len(), before, "no notice at idle");
    }

    #[test]
    fn slash_compact_mid_turn_still_sends_and_says_queued() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        assert_eq!(slash(&mut s, "compact"), vec![Cmd::Fold(None)]);
        assert!(last_notice(&s).contains("queued"));
    }

    #[test]
    fn slash_compact_while_folding_sends_nothing() {
        let mut s = State::test_default();
        s.compacting = true;
        assert!(slash(&mut s, "compact").is_empty());
        assert!(last_notice(&s).contains("already"));
    }

    #[test]
    fn slash_compact_rejects_an_oversized_focus() {
        let mut s = State::test_default();
        let long = format!("compact {}", "x".repeat(4001));
        assert!(slash(&mut s, &long).is_empty());
        assert!(last_notice(&s).contains("usage"));
    }

    #[test]
    fn a_compacted_frame_shows_focus_cost_and_drops_the_ctx_chip() {
        let mut s = State::test_default();
        s.session_usage.input = 999;
        s.compacting = true;
        upd(
            &mut s,
            json!({"type":"compacted","degraded":false,"focus":"the auth refactor",
                   "usage":{"input_tokens":300,"output_tokens":40},"estimate":41000}),
        );
        assert!(!s.compacting);
        let n = last_notice(&s);
        assert!(n.contains("focus: the auth refactor"), "{n}");
        assert!(n.contains("digest 300 in / 40 out"), "{n}");
        assert!(
            s.usage_line.as_deref().unwrap().contains("rewrite ~41.0k"),
            "{:?}",
            s.usage_line
        );
        assert!(s.usage_line.as_deref().unwrap().contains("folded 340"));
        assert_eq!(s.live_context, Some(41_000));
        assert_eq!(
            s.session_usage.input, 999,
            "totals are billed by turn_done, not here"
        );
    }

    #[test]
    fn a_compacted_frame_without_the_new_fields_still_notices() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type":"compacted","degraded":false}));
        assert_eq!(last_notice(&s), "history folded");
        assert_eq!(s.usage_line, None);
        assert_eq!(s.live_context, None);
    }

    #[test]
    fn a_fold_skipped_frame_becomes_a_notice_and_clears_the_fold_flag() {
        let mut s = State::test_default();
        s.compacting = true;
        upd(
            &mut s,
            json!({"type":"fold_skipped","reason":"nothing left to compact"}),
        );
        assert!(!s.compacting);
        assert_eq!(last_notice(&s), "nothing to fold — nothing left to compact");
    }

    #[test]
    fn esc_while_an_idle_fold_runs_stops_it() {
        let mut s = State::new(false, "m".into());
        s.compacting = true;
        let cmds = press(&mut s, KeyCode::Esc);
        assert!(cmds.contains(&Cmd::Cancel), "{cmds:?}");
        upd(
            &mut s,
            json!({"type":"fold_skipped","reason":"compaction stopped"}),
        );
        assert!(!s.compacting);
        assert_eq!(last_notice(&s), "compaction stopped");
        assert!(!s.interrupt_sent, "the next Esc is a fresh one");
    }

    #[test]
    fn two_escs_during_an_idle_fold_never_hide_the_next_turn() {
        let mut s = State::new(false, "m".into());
        s.compacting = true;
        assert_eq!(press(&mut s, KeyCode::Esc), vec![Cmd::Cancel]);
        assert_eq!(press(&mut s, KeyCode::Esc), vec![Cmd::Cancel]);
        assert_eq!(s.detached_turns, 0);
        assert!(s.compacting, "the fold is still running");
        upd(&mut s, json!({"type":"compacted","degraded":false}));
        type_str(&mut s, "hi");
        press(&mut s, KeyCode::Enter);
        assert!(matches!(s.phase, Phase::Sampling { .. }));
        upd(&mut s, json!({"type":"text_delta","text":"visible"}));
        assert!(
            matches!(s.phase, Phase::Streaming { .. }),
            "the turn's output is shown: {:?}",
            s.phase
        );
        on_result(&mut s, "done", None, &json!({}));
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn an_idle_fold_that_finished_before_the_esc_landed_leaves_the_next_esc_fresh() {
        let mut s = State::new(false, "m".into());
        s.compacting = true;
        press(&mut s, KeyCode::Esc);
        upd(&mut s, json!({"type":"compacted","degraded":false}));
        assert!(!s.interrupt_sent);
    }

    #[test]
    fn a_notice_frame_becomes_a_notice() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type":"notice","message":"your message was not saved: the session log is sealed"}),
        );
        assert_eq!(
            last_notice(&s),
            "your message was not saved: the session log is sealed"
        );
    }

    #[test]
    fn a_model_switch_skipped_frame_becomes_a_notice() {
        let mut s = State::test_default();
        let model = s.model.clone();
        upd(
            &mut s,
            json!({"type":"model_switch_skipped","reason":"the context does not fit"}),
        );
        assert_eq!(
            last_notice(&s),
            "model not switched: the context does not fit"
        );
        assert_eq!(s.model, model);
    }

    #[test]
    fn every_builtin_name_dispatches_to_something_other_than_unknown_command() {
        for cmd in complete::builtins() {
            let mut s = State::test_default();
            type_and_submit(&mut s, &format!("/{}", cmd.name));
            let unknown = format!("unknown command /{} ", cmd.name);
            assert!(
                !matches!(s.transcript.last(), Some(TranscriptItem::Notice { text }) if text.starts_with(&unknown)),
                "BUILTINS lists `{}` but slash_command has no matching dispatch arm for it",
                cmd.name
            );
        }
    }

    // --- /context (plan 0028) ------------------------------------------

    /// The report the engine sends, as JSON. Rows not named here are
    /// absent, which is a shape the client must tolerate even though the real
    /// engine always emits all twelve.
    fn context_report(window: u64, rows: &[(&str, u64)]) -> Value {
        json!({
            "type": "context_report",
            "window": window,
            "rows": rows.iter().map(|(k, n)| json!({"kind": k, "tokens": n}))
                .collect::<Vec<_>>(),
        })
    }

    fn last_report(s: &State) -> ContextReport {
        match s.transcript.last() {
            Some(TranscriptItem::Report(r)) => r.clone(),
            other => panic!("expected a report, got {other:?}"),
        }
    }

    #[test]
    fn slash_context_asks_the_engine() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/context");
        assert_eq!(cmds, vec![Cmd::RequestContext]);
        assert!(
            s.transcript.is_empty(),
            "the report is the reply's job, not the command's"
        );
    }

    /// Contrast `slash_reload_is_refused_while_a_turn_runs`: a reload replaces
    /// the session, a context read touches nothing.
    #[test]
    fn slash_context_works_mid_turn() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        assert_eq!(slash(&mut s, "context"), vec![Cmd::RequestContext]);
        assert_eq!(s.phase, Phase::Sampling { ticks: 0 });
    }

    #[test]
    fn a_context_report_becomes_a_report_item() {
        let mut s = State::test_default();
        s.model = "claude-opus-5".into();
        update(
            &mut s,
            Msg::Update(context_report(
                1_000_000,
                &[
                    ("system_prompt", 5_312),
                    ("messages", 102_438),
                    ("tool_results", 138_800),
                ],
            )),
        );
        let r = last_report(&s);
        assert_eq!(r.model, "claude-opus-5");
        assert_eq!(r.window, 1_000_000);
        assert_eq!(r.estimated, 5_312 + 102_438 + 138_800);
        assert_eq!(
            r.rows,
            vec![
                (ContextKind::SystemPrompt, 5_312),
                (ContextKind::Messages, 102_438),
                (ContextKind::ToolResults, 138_800),
            ]
        );
        assert_eq!(r.free, 1_000_000 - r.estimated);
    }

    #[test]
    fn zero_rows_are_dropped_from_the_report() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::Update(context_report(
                200_000,
                &[
                    ("system_prompt", 100),
                    ("memory", 0),
                    ("todos", 0),
                    ("images", 0),
                ],
            )),
        );
        let r = last_report(&s);
        assert_eq!(r.rows, vec![(ContextKind::SystemPrompt, 100)]);
        assert_eq!(r.estimated, 100, "the zeros still summed, they just add 0");
    }

    /// Rows arrive out of order from a hand-rolled client; display order is
    /// this client's business, so it sorts rather than trusts.
    #[test]
    fn report_rows_are_sorted_into_canonical_order() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::Update(context_report(
                200_000,
                &[("messages", 7), ("system_prompt", 3), ("memory", 5)],
            )),
        );
        assert_eq!(
            last_report(&s).rows,
            vec![
                (ContextKind::SystemPrompt, 3),
                (ContextKind::Memory, 5),
                (ContextKind::Messages, 7),
            ]
        );
    }

    #[test]
    fn free_space_never_overstates_the_room() {
        let mut s = State::test_default();
        s.live_context = Some(150_000);
        update(
            &mut s,
            Msg::Update(context_report(200_000, &[("messages", 10_000)])),
        );
        let r = last_report(&s);
        assert_eq!(r.reported, Some(150_000));
        assert_eq!(r.estimated, 10_000);
        assert_eq!(
            r.free, 50_000,
            "free space comes off the LARGER total, never the smaller"
        );
    }

    #[test]
    fn a_zero_window_does_not_divide() {
        let mut s = State::test_default();
        update(&mut s, Msg::Update(context_report(0, &[("messages", 10)])));
        let r = last_report(&s);
        assert_eq!(r.window, 0);
        assert_eq!(r.free, 0);
    }

    /// A newer engine's row must still be counted. Dropping it would report a
    /// smaller context than exists — the one direction this codebase refuses.
    #[test]
    fn an_unknown_row_kind_is_kept() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::Update(context_report(
                200_000,
                &[("messages", 10), ("future_thing", 99)],
            )),
        );
        let r = last_report(&s);
        assert_eq!(r.estimated, 109);
        assert!(r.rows.contains(&(ContextKind::Unknown, 99)));
    }

    /// 0044: the workflow roster joins completion after the skills; a recipe
    /// named like a built-in or a skill is hidden, since dispatch
    /// (builtin > skill > workflow) could never reach it.
    #[test]
    fn set_workflows_extends_completion_below_skills_and_hides_shadowed_names() {
        let mut s = State::test_default();
        s.set_skills(vec![("refactor".into(), "a skill".into())]);
        s.set_workflows(vec![
            ("review-changes".into(), "a recipe".into()),
            ("refactor".into(), "shadowed by the skill".into()),
            ("help".into(), "shadowed by a builtin".into()),
        ]);
        assert_eq!(s.workflows, vec!["review-changes", "refactor", "help"]);
        let names: Vec<&str> = s.commands.iter().map(|c| c.name.as_str()).collect();
        let review_at = names.iter().position(|n| *n == "refactor").unwrap();
        let recipe_at = names.iter().position(|n| *n == "review-changes").unwrap();
        assert!(review_at < recipe_at, "skills before workflows: {names:?}");
        assert_eq!(names.iter().filter(|n| **n == "refactor").count(), 1);
        assert_eq!(names.iter().filter(|n| **n == "help").count(), 1);
        assert!(!s.commands[recipe_at].builtin);
        // Re-seeding skills keeps the workflow rows (a reload sends both).
        s.set_skills(Vec::new());
        assert!(s.commands.iter().any(|c| c.name == "review-changes"));
        assert!(
            s.commands.iter().any(|c| c.name == "refactor"),
            "no longer shadowed"
        );
    }

    #[test]
    fn a_malformed_context_report_notices_instead_of_panicking() {
        let mut s = State::test_default();
        update(&mut s, Msg::Update(json!({"type": "context_report"})));
        assert!(
            last_notice(&s).contains("could not read the context report"),
            "an empty table would read as an empty context"
        );
    }

    #[test]
    fn the_report_carries_the_last_turns_reported_total() {
        let mut s = State::test_default();
        upd(&mut s, json!({"type": "context_used", "used": 41_300}));
        update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "done".into(),
                outcome_text: None,
                usage: json!({
                    "input_tokens": 1_000,
                    "cache_read_input_tokens": 40_000,
                    "cache_creation_input_tokens": 300,
                }),
                finished_at: None,
            },
        );
        assert_eq!(s.live_context, Some(41_300));
        update(
            &mut s,
            Msg::Update(context_report(200_000, &[("messages", 10)])),
        );
        assert_eq!(last_report(&s).reported, Some(41_300));
    }

    #[test]
    fn slash_reload_emits_the_settings_half_before_the_wire_half() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/reload");
        assert_eq!(
            cmds,
            vec![Cmd::ReloadSettings, Cmd::ReloadConfig],
            "the theme must flip before the engine rebuild is awaited"
        );
        assert_eq!(s.phase, Phase::Idle, "a reload never starts a turn");
        assert!(last_notice(&s).contains("reloading"));
    }

    /// A rebuild replaces the session, taking the in-flight turn's reply with
    /// it. Abandoning a turn stays the esc ladder's job.
    #[test]
    fn slash_reload_is_refused_while_a_turn_runs() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        let cmds = slash(&mut s, "reload");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(
            s.phase,
            Phase::Sampling { ticks: 0 },
            "the turn is untouched"
        );
        assert!(last_notice(&s).contains("idle session"));
    }

    #[test]
    fn config_reloaded_reseeds_model_mode_window_and_the_skill_roster() {
        let mut s = State::test_default();
        s.set_skills(vec![("old".into(), "gone after the reload".into())]);
        let cmds = update(
            &mut s,
            Msg::Update(json!({
                "type": "config_reloaded",
                "model": "anthropic/claude-opus-5",
                "mode": "plan",
                "context_window": 900_000,
                "skills": [{"name": "run", "description": "launch the app"}],
                "warnings": ["[skills.marketplaces] `bad name` — entry skipped"],
            })),
        );
        assert!(cmds.is_empty(), "a reload notification commands nothing");
        assert_eq!(s.model, "anthropic/claude-opus-5");
        assert_eq!(s.mode, "plan");
        assert_eq!(s.context_window, 900_000);
        assert_eq!(s.skills, vec!["run".to_string()], "the old roster is gone");
        assert!(
            s.commands.iter().any(|c| c.name == "run" && !c.builtin),
            "the completion table follows the roster"
        );
        assert!(
            s.commands.iter().any(|c| c.name == "reload" && c.builtin),
            "built-ins survive a roster swap"
        );
        assert!(!s.commands.iter().any(|c| c.name == "old"));
        let notices: Vec<&str> = s
            .transcript
            .iter()
            .filter_map(|i| match i {
                TranscriptItem::Notice { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notices.iter().any(|t| t.contains("entry skipped")),
            "server-side warnings reach the transcript: {notices:?}"
        );
        assert!(
            notices.iter().any(|t| t.contains("config reloaded")),
            "{notices:?}"
        );
    }

    /// A zero (or absent) window is an older server saying nothing, not a
    /// claim that the model has no context — the gauge must keep dividing by
    /// what it already knows.
    #[test]
    fn config_reloaded_keeps_the_known_window_when_the_server_reports_none() {
        let mut s = State::test_default();
        s.context_window = 200_000;
        update(
            &mut s,
            Msg::Update(json!({"type": "config_reloaded", "model": "m", "mode": "ask"})),
        );
        assert_eq!(s.context_window, 200_000);
    }

    #[test]
    fn a_failed_reload_says_the_previous_config_is_still_live() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::Update(json!({
                "type": "config_reload_failed",
                "reason": "TOML parse error at line 3",
            })),
        );
        let text = last_notice(&s);
        assert!(text.contains("TOML parse error"), "{text}");
        assert!(text.contains("still live"), "{text}");
    }

    /// The detached-turn filter swallows everything a dead turn emits. A
    /// reload is not the dead turn talking — it replaced the session outright,
    /// and a swallowed `config_reloaded` would leave the badge, the model and
    /// the roster describing an engine that is gone.
    #[test]
    fn a_detached_turn_does_not_swallow_the_reload_notifications() {
        let mut s = State::test_default();
        s.detached_turns = 1;
        update(
            &mut s,
            Msg::Update(
                json!({"type": "config_reloaded", "model": "m2", "mode": "auto",
                               "skills": [], "context_window": 123_456}),
            ),
        );
        assert_eq!(s.model, "m2");
        assert_eq!(s.mode, "auto");
        assert_eq!(s.context_window, 123_456);

        // …while an ordinary update from the dead turn still is swallowed.
        let before = s.transcript.len();
        update(
            &mut s,
            Msg::Update(json!({"type": "assistant_delta", "text": "ghost"})),
        );
        assert_eq!(s.transcript.len(), before);
    }

    #[test]
    fn settings_reloaded_applies_vim_mode_and_density_and_shows_warnings() {
        let mut s = State::test_default();
        assert!(s.vim_mode, "test default is vim on");
        update(
            &mut s,
            Msg::SettingsReloaded {
                vim_mode: false,
                bell_on_ask: true,
                density: hotl_theme::Density::Compact,
                measure: 80,
                warnings: vec!["unknown density 'wat' — using comfortable".into()],
            },
        );
        assert!(!s.vim_mode);
        assert!(s.bell_on_ask);
        assert_eq!(s.density, hotl_theme::Density::Compact);
        assert_eq!(s.measure, 80);
        assert!(last_notice(&s).contains("unknown density"));
        // The editor holds its own copy; a stale one would leave modal keys
        // live after vim mode was turned off.
        s.editor.set_text("abc");
        assert_eq!(s.editor.text(), "abc");
    }

    #[test]
    fn a_known_skill_name_after_slash_prompts_for_that_skill() {
        let mut s = State::test_default();
        s.skills = vec!["brainstorming".into(), "superpowers:brainstorming".into()];

        let cmds = type_and_submit(&mut s, "/brainstorming redesign the skill system");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("expected a prompt, got {cmds:?}");
        };
        assert!(p.text.contains("`brainstorming`"), "{}", p.text);
        assert!(
            p.text.contains(
                "calling the skill tool with `{\"arguments\":\"redesign the skill system\",\"name\":\"brainstorming\"}`"
            ),
            "the exact call is named so $ARGUMENTS fill at load: {}",
            p.text
        );
        assert!(
            p.text.ends_with("ARGUMENTS: redesign the skill system"),
            "the argument rides along: {}",
            p.text
        );
        assert_eq!(s.phase, Phase::Sampling { ticks: 0 });

        // Qualified names resolve too, and take no argument fine — and the
        // bare form is byte-identical to the pre-0068 prompt.
        let mut s = State::test_default();
        s.skills = vec!["superpowers:brainstorming".into()];
        let cmds = type_and_submit(&mut s, "/superpowers:brainstorming");
        let Some(Cmd::SendPrompt(p)) = cmds.first() else {
            panic!("expected a prompt, got {cmds:?}");
        };
        assert_eq!(
            p.text,
            "Load the skill `superpowers:brainstorming` and follow it for this task."
        );
    }

    #[test]
    fn a_skill_invocation_carries_its_attached_images() {
        let mut s = State::new(false, "m".into());
        s.skills = vec!["brainstorming".into()];
        type_str(&mut s, "/brainstorming ");
        update(&mut s, Msg::Paste("/tmp/mockup.png".into()));
        let cmds = press(&mut s, KeyCode::Enter);
        let Some(Cmd::SendPrompt(p)) = cmds.iter().find_map(|c| match c {
            Cmd::SendPrompt(p) => Some(Cmd::SendPrompt(p.clone())),
            _ => None,
        }) else {
            panic!("a skill desugars to a prompt: {cmds:?}");
        };
        assert_eq!(p.images.len(), 1, "the mockup must ride along");
        assert_eq!(p.images[0].path, "/tmp/mockup.png");
        assert!(
            p.text.contains("[Image #1]"),
            "and its marker stays inline: {}",
            p.text
        );
        assert!(
            p.text.starts_with("Load the skill `brainstorming`"),
            "{}",
            p.text
        );
    }

    #[test]
    fn a_builtin_wins_over_a_skill_of_the_same_name() {
        let mut s = State::test_default();
        s.skills = vec!["rename".into()];
        let cmds = type_and_submit(&mut s, "/rename fix-auth");
        assert!(
            matches!(&cmds[..], [Cmd::Rename(n), _, _] if n == "fix-auth"),
            "got {cmds:?}"
        );
    }

    #[test]
    fn a_prompt_turn_persists_to_history_the_literal_text() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "fix the bug");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::AppendHistory(t) if t == "fix the bug")),
            "got {cmds:?}"
        );
    }

    fn shell_cards(s: &State) -> Vec<&TranscriptItem> {
        s.transcript
            .iter()
            .filter(|i| matches!(i, TranscriptItem::Shell { .. }))
            .collect()
    }

    fn done(output: &str, end: ShellEnd) -> Msg {
        Msg::ShellDone {
            output: output.into(),
            end,
        }
    }

    #[test]
    fn bang_runs_a_shell_command_without_starting_a_turn() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "!git status");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::RunShell { command, .. } if command == "git status")),
            "{cmds:?}"
        );
        assert!(!cmds
            .iter()
            .any(|c| matches!(c, Cmd::SendPrompt(_) | Cmd::SendSteer(_))));
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(s.shell_running.as_deref(), Some("git status"));
        assert!(matches!(
            shell_cards(&s)[..],
            [TranscriptItem::Shell { running: true, .. }]
        ));
    }

    #[test]
    fn a_pasted_bang_command_runs_the_pasted_text() {
        let mut s = State::test_default();
        type_str(&mut s, "!");
        update(&mut s, Msg::Paste("echo one\necho two\necho three".into()));
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Cmd::RunShell { command, .. } if command == "echo one\necho two\necho three"
            )),
            "{cmds:?}"
        );
    }

    #[test]
    fn a_bang_command_with_an_image_says_the_image_is_ignored() {
        let mut s = State::test_default();
        type_str(&mut s, "!ls ");
        update(&mut s, Msg::Paste("/tmp/shot.png".into()));
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::RunShell { .. })),
            "{cmds:?}"
        );
        assert!(
            s.transcript.iter().any(|i| matches!(
                i,
                TranscriptItem::Notice { text, .. } if text.contains("images are ignored")
            )),
            "{:?}",
            s.transcript
        );
    }

    #[test]
    fn bang_lines_persist_to_history() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "!git status");
        assert!(
            cmds.contains(&Cmd::AppendHistory("!git status".into())),
            "{cmds:?}"
        );
    }

    #[test]
    fn bang_alone_is_usage() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "!   ");
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(last_notice(&s).starts_with("usage: !<command>"));
        assert!(s.shell_running.is_none());
    }

    #[test]
    fn bang_while_one_runs_is_refused() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        let cmds = type_and_submit(&mut s, "!ls");
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::RunShell { .. })),
            "{cmds:?}"
        );
        assert!(last_notice(&s).contains("already running"));
        assert_eq!(s.shell_running.as_deref(), Some("sleep 5"));
    }

    #[test]
    fn plan_task_starting_with_bang_is_a_prompt_not_a_shell() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/plan !foo");
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::SendPrompt(p) if p.text == "!foo")),
            "{cmds:?}"
        );
        assert!(s.shell_running.is_none());
    }

    fn sent_texts(cmds: &[Cmd]) -> Vec<String> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::SendPrompt(p) | Cmd::SendSteer(p) => Some(p.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_prompt_sent_while_bang_runs_waits_for_its_output() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        let cmds = type_and_submit(&mut s, "what did it print");
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, Cmd::SendPrompt(_) | Cmd::SendSteer(_))),
            "{cmds:?}"
        );
        assert_eq!(s.phase, Phase::Idle);
        assert!(
            s.transcript.iter().any(|i| matches!(i, TranscriptItem::Notice { text } if text.contains("waiting for !sleep 5"))),
            "{:?}",
            s.transcript
        );
        let cmds = update(&mut s, done("hi\n", ShellEnd::Exited(0)));
        assert!(
            matches!(&cmds[..], [Cmd::ShellNote { .. }, Cmd::SendPrompt(p), ..] if p.text == "what did it print"),
            "{cmds:?}"
        );
        assert!(s.held_prompt.is_none());
        assert!(matches!(s.phase, Phase::Sampling { .. }));
        let again = update(&mut s, done("", ShellEnd::Exited(0)));
        assert!(again.is_empty());
    }

    #[test]
    fn a_held_prompt_survives_a_cancelled_bang() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        type_and_submit(&mut s, "carry on");
        let cmds = update(&mut s, done("", ShellEnd::Cancelled));
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::ShellNote { .. })),
            "{cmds:?}"
        );
        assert_eq!(sent_texts(&cmds), vec!["carry on".to_string()]);
        assert!(matches!(cmds[0], Cmd::SendPrompt(_)));
    }

    #[test]
    fn a_second_held_prompt_replaces_the_first() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        type_and_submit(&mut s, "first");
        type_and_submit(&mut s, "second");
        assert!(last_notice(&s).contains("replaced"), "{}", last_notice(&s));
        assert!(!last_notice(&s).contains("first\""), "{}", last_notice(&s));
        let waiting = s.transcript.iter().filter(|i| matches!(i, TranscriptItem::Notice { text } if text.as_str().starts_with("waiting for !"))).count();
        assert_eq!(waiting, 1);
        let cmds = update(&mut s, done("x", ShellEnd::Exited(0)));
        assert_eq!(sent_texts(&cmds), vec!["second".to_string()]);
    }

    #[test]
    fn a_held_prompt_mid_turn_is_sent_as_a_steer() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        type_and_submit(&mut s, "later");
        s.phase = Phase::Sampling { ticks: 0 };
        let cmds = update(&mut s, done("x", ShellEnd::Exited(0)));
        assert!(
            matches!(&cmds[..], [Cmd::ShellNote { .. }, Cmd::SendSteer(p)] if p.text == "later"),
            "{cmds:?}"
        );
    }

    #[test]
    fn a_plan_task_during_a_bang_sets_plan_now_and_holds_the_task() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        let cmds = type_and_submit(&mut s, "/plan write it");
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::SetPlan(true))),
            "{cmds:?}"
        );
        assert!(sent_texts(&cmds).is_empty());
        let cmds = update(&mut s, done("x", ShellEnd::Exited(0)));
        assert_eq!(sent_texts(&cmds), vec!["write it".to_string()]);
    }

    fn history_lines(cmds: &[Cmd]) -> Vec<String> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::AppendHistory(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_held_prompt_reaches_history_when_typed() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        let cmds = type_and_submit(&mut s, "remember me");
        assert_eq!(history_lines(&cmds), vec!["remember me".to_string()]);
        let cmds = type_and_submit(&mut s, "/plan sketch it");
        assert_eq!(history_lines(&cmds).len(), 1, "{cmds:?}");
        let cmds = update(&mut s, done("x", ShellEnd::Exited(0)));
        assert!(history_lines(&cmds).is_empty(), "{cmds:?}");
    }

    #[test]
    fn a_slash_command_during_a_bang_with_a_held_prompt_is_not_history() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        type_and_submit(&mut s, "held");
        let cmds = type_and_submit(&mut s, "/rename x");
        assert!(history_lines(&cmds).is_empty(), "{cmds:?}");
    }

    #[test]
    fn plan_approval_waits_for_a_running_bang() {
        let mut s = State::test_default();
        s.transcript.push(TranscriptItem::Plan(PresentedPlan {
            summary: "do it".into(),
            steps: Vec::new(),
            path: None,
            live: true,
        }));
        type_and_submit(&mut s, "!sleep 5");
        press(&mut s, KeyCode::Tab);
        let cmds = press(&mut s, KeyCode::Char('a'));
        assert!(matches!(&cmds[..], [Cmd::SetPlan(false)]), "{cmds:?}");
        let cmds = update(&mut s, done("x", ShellEnd::Exited(0)));
        assert!(
            matches!(&cmds[..], [Cmd::ShellNote { .. }, Cmd::SendPrompt(p), ..] if p.text == PLAN_APPROVED_PROMPT),
            "{cmds:?}"
        );
    }

    #[test]
    fn an_idle_goal_waits_for_a_running_bang() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        let cmds = type_and_submit(&mut s, "/goal ship it");
        assert!(
            matches!(&cmds[..], [Cmd::SetGoal(Some(g))] if g == "ship it"),
            "{cmds:?}"
        );
        assert_eq!(s.phase, Phase::Idle);
        let cmds = update(&mut s, done("x", ShellEnd::Exited(0)));
        assert!(
            matches!(&cmds[..], [Cmd::ShellNote { .. }, Cmd::SendPrompt(p), ..] if p.text == "ship it"),
            "{cmds:?}"
        );
    }

    #[test]
    fn a_held_prompt_follows_a_timed_out_note() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 500");
        type_and_submit(&mut s, "and now");
        let cmds = update(&mut s, done("", ShellEnd::TimedOut));
        assert!(
            matches!(&cmds[..], [Cmd::ShellNote { end: "timed_out", .. }, Cmd::SendPrompt(p), ..] if p.text == "and now"),
            "{cmds:?}"
        );
    }

    #[test]
    fn a_held_prompt_keeps_its_image_on_release() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        let image = paste::ImageAttachment {
            marker: "[Image #1]".into(),
            path: "/tmp/a.png".into(),
            media_type: "image/png".into(),
            data: None,
        };
        let payload = paste::PromptPayload {
            text: "look [Image #1]".into(),
            images: vec![image.clone()],
        };
        assert!(submit(&mut s, "look [Image #1]".into(), payload).is_empty());
        let cmds = update(&mut s, done("x", ShellEnd::Exited(0)));
        let Some(Cmd::SendPrompt(p)) = cmds.iter().find(|c| matches!(c, Cmd::SendPrompt(_))) else {
            panic!("{cmds:?}");
        };
        assert_eq!(p.images, vec![image]);
    }

    #[test]
    fn a_rejected_shell_note_says_so() {
        let mut s = State::test_default();
        update(
            &mut s,
            Msg::ShellNoteRejected {
                why: "no session".into(),
            },
        );
        assert_eq!(
            last_notice(&s),
            "couldn't share the ! output with the model: no session"
        );
    }

    #[test]
    fn shell_done_fills_the_card_and_shares_the_output() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!false");
        let cmds = update(&mut s, done("boom\n", ShellEnd::Exited(1)));
        assert_eq!(
            cmds,
            vec![Cmd::ShellNote {
                command: "false".into(),
                output: "boom\n".into(),
                exit_code: Some(1),
                end: "exited",
            }]
        );
        assert!(s.shell_running.is_none());
        assert!(matches!(
            shell_cards(&s)[..],
            [TranscriptItem::Shell { output, end: Some(ShellEnd::Exited(1)), running: false, .. }] if output == "boom\n"
        ));
    }

    #[test]
    fn a_timed_out_shell_command_says_so_and_is_shared() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 999");
        let cmds = update(
            &mut s,
            Msg::ShellDone {
                output: "x".into(),
                end: ShellEnd::TimedOut,
            },
        );
        assert!(
            matches!(&cmds[..], [Cmd::ShellNote { output, end: "timed_out", .. }] if output.contains("[timed out after 120s]")),
            "{cmds:?}"
        );
        assert!(matches!(
            shell_cards(&s)[..],
            [TranscriptItem::Shell {
                end: Some(ShellEnd::TimedOut),
                ..
            }]
        ));
    }

    #[test]
    fn a_cancelled_shell_command_is_not_shared() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 999");
        let cmds = update(
            &mut s,
            Msg::ShellDone {
                output: "".into(),
                end: ShellEnd::Cancelled,
            },
        );
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(s.shell_running.is_none());
        assert!(matches!(
            shell_cards(&s)[..],
            [TranscriptItem::Shell {
                end: Some(ShellEnd::Cancelled),
                running: false,
                ..
            }]
        ));
    }

    #[test]
    fn esc_cancels_a_shell_command_while_the_session_is_idle() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 999");
        assert_eq!(s.phase, Phase::Idle);
        let first = press(&mut s, KeyCode::Esc);
        assert!(first.is_empty(), "{first:?}");
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(cmds, vec![Cmd::CancelShell]);
    }

    #[test]
    fn one_esc_cancels_a_shell_command_without_vim_mode() {
        let mut s = State::new(false, "test-model".into());
        type_and_submit(&mut s, "!sleep 999");
        assert_eq!(s.phase, Phase::Idle);
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(cmds, vec![Cmd::CancelShell]);
    }

    #[test]
    fn esc_cancels_the_shell_command_before_the_turn() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        type_and_submit(&mut s, "!sleep 999");
        let first = press(&mut s, KeyCode::Esc);
        assert!(first.is_empty(), "{first:?}");
        assert!(!s.interrupt_sent);
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(cmds, vec![Cmd::CancelShell]);
        assert!(!s.interrupt_sent);
    }

    #[test]
    fn bang_mid_turn_runs_and_leaves_the_turn_alone() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        let cmds = type_and_submit(&mut s, "!ls");
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::RunShell { .. })),
            "{cmds:?}"
        );
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::SendSteer(_))));
        assert!(matches!(s.phase, Phase::Streaming { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_death_is_shared_with_its_name_and_no_exit_code() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!x");
        let cmds = update(&mut s, done("", ShellEnd::Signaled(15)));
        assert!(
            matches!(&cmds[..], [Cmd::ShellNote { output, exit_code: None, end: "signaled", .. }] if output.contains("[killed by SIGTERM]")),
            "{cmds:?}"
        );
        assert!(matches!(
            shell_cards(&s)[..],
            [TranscriptItem::Shell {
                end: Some(ShellEnd::Signaled(15)),
                running: false,
                ..
            }]
        ));
    }

    fn replayed(s: &mut State, v: Value) -> TranscriptItem {
        let before = s.transcript.len();
        let cmds = upd(s, v);
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.transcript.len(), before + 1);
        assert!(s.shell_running.is_none());
        s.transcript.last().cloned().unwrap()
    }

    #[test]
    fn a_replayed_shell_note_is_a_finished_shell_card() {
        let mut s = State::test_default();
        let card = replayed(
            &mut s,
            json!({"type": "shell_replay", "command": "cargo test", "output": "FAILED one", "exit_code": 101, "end": "exited"}),
        );
        assert_eq!(
            card,
            TranscriptItem::Shell {
                command: "cargo test".into(),
                output: "FAILED one".into(),
                end: Some(ShellEnd::Exited(101)),
                running: false,
                ticks: 0,
            }
        );
        let card = replayed(
            &mut s,
            json!({"type": "shell_replay", "command": "ls", "output": "a b", "exit_code": 0}),
        );
        assert!(matches!(
            card,
            TranscriptItem::Shell {
                end: Some(ShellEnd::Exited(0)),
                running: false,
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_replayed_signal_death_is_a_signaled_card_with_its_label_once() {
        let mut s = State::test_default();
        let card = replayed(
            &mut s,
            json!({"type": "shell_replay", "command": "x", "output": "partial\n[killed by SIGTERM]", "exit_code": null, "end": "signaled"}),
        );
        assert_eq!(
            card,
            TranscriptItem::Shell {
                command: "x".into(),
                output: "partial".into(),
                end: Some(ShellEnd::Signaled(15)),
                running: false,
                ticks: 0,
            }
        );
        let card = replayed(
            &mut s,
            json!({"type": "shell_replay", "command": "x", "output": "[killed by SIGTERM]", "exit_code": null, "end": "signaled"}),
        );
        assert!(matches!(
            card,
            TranscriptItem::Shell { end: Some(ShellEnd::Signaled(15)), ref output, .. } if output.is_empty()
        ));
        let card = replayed(
            &mut s,
            json!({"type": "shell_replay", "command": "x", "output": "no label here", "exit_code": null, "end": "signaled"}),
        );
        assert!(matches!(
            card,
            TranscriptItem::Shell { end: None, ref output, .. } if output == "no label here"
        ));
    }

    #[test]
    fn replay_frames_build_settled_items_and_leave_the_phase_idle() {
        let mut s = State::test_default();
        s.session_id = Some("01ABC".into());
        let frames = [
            json!({"type": "replay_gap", "turns": 3}),
            json!({"type": "user_replay", "text": "fix the build", "steer": false}),
            json!({"type": "user_replay", "text": "and the tests", "steer": true}),
            json!({"type": "assistant_replay", "text": "Looking."}),
            json!({"type": "tool_replay", "id": "t1", "name": "bash", "summary": "bash: cargo build",
                   "ok": true, "lines": 4, "bytes": 120}),
            json!({"type": "tool_replay", "id": "t2", "name": "read", "summary": "read x.rs",
                   "ok": false, "lines": 1, "bytes": 12}),
            json!({"type": "assistant_replay", "text": "Fixed."}),
        ];
        let mut cmds = Vec::new();
        for f in frames {
            cmds.extend(upd(&mut s, f));
        }
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(s.work_ticks, 0);
        assert_eq!(s.session_usage, SessionUsage::default());
        assert_eq!(s.transcript.len(), 7);
        assert_eq!(
            s.transcript[0],
            TranscriptItem::Notice {
                text: "… 3 earlier turns not shown · hotl export 01ABC prints them".into()
            }
        );
        assert_eq!(
            s.transcript[1],
            TranscriptItem::User {
                text: "fix the build".into()
            }
        );
        assert_eq!(
            s.transcript[2],
            TranscriptItem::Steer {
                text: "and the tests".into(),
                queued: false
            }
        );
        assert_eq!(
            s.transcript[3],
            TranscriptItem::Assistant {
                text: "Looking.".into()
            }
        );
        assert_eq!(
            s.transcript[4],
            TranscriptItem::Tool {
                id: "t1".into(),
                name: "bash".into(),
                summary: "bash: cargo build".into(),
                status: ToolStatus::Done,
                ticks: 0,
                calls: vec![ToolCall {
                    id: "t1".into(),
                    ok: Some(true),
                    lines: Some(4),
                    bytes: Some(120),
                }],
                children: Vec::new(),
                child_text: String::new(),
                progress: None,
            }
        );
        assert!(matches!(
            &s.transcript[5],
            TranscriptItem::Tool { status: ToolStatus::Failed, calls, .. } if calls[0].ok == Some(false)
        ));
        assert_eq!(
            s.transcript[6],
            TranscriptItem::Assistant {
                text: "Fixed.".into()
            }
        );
    }

    #[test]
    fn a_replayed_shell_note_shows_its_end_label_once() {
        let mut s = State::test_default();
        let card = replayed(
            &mut s,
            json!({"type": "shell_replay", "command": "sleep 999", "output": "partial\n[timed out after 120s]", "exit_code": null, "end": "timed_out"}),
        );
        assert_eq!(
            card,
            TranscriptItem::Shell {
                command: "sleep 999".into(),
                output: "partial".into(),
                end: Some(ShellEnd::TimedOut),
                running: false,
                ticks: 0,
            }
        );
        let card = replayed(
            &mut s,
            json!({"type": "shell_replay", "command": "y", "output": "[timed out after 120s]", "exit_code": null}),
        );
        assert!(matches!(
            card,
            TranscriptItem::Shell { end: None, ref output, .. } if output == "[timed out after 120s]"
        ));
    }

    #[test]
    fn slash_commands_and_steers_do_not_persist_to_disk_history() {
        // A slash command never starts a turn → nothing to persist.
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/rename foo");
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::AppendHistory(_))));

        // A skill invocation desugars to a prompt, but the *literal* was a
        // slash command — it is not written to the on-disk history either.
        let mut s = State::test_default();
        s.skills = vec!["brainstorming".into()];
        let cmds = type_and_submit(&mut s, "/brainstorming redesign");
        assert!(cmds.iter().any(|c| matches!(c, Cmd::SendPrompt(_))));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::AppendHistory(_))));

        // A steer (typed mid-turn) uses SendSteer, not SendPrompt → not persisted.
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        let cmds = type_and_submit(&mut s, "wait, use X");
        assert!(cmds.iter().any(|c| matches!(c, Cmd::SendSteer(_))));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::AppendHistory(_))));
    }

    #[test]
    fn named_session_titles_carry_the_name() {
        let mut s = State::test_default();
        s.session_name = Some("fix-auth".into());
        let cmds = type_and_submit(&mut s, "hello");
        assert!(
            matches!(&cmds[..], [Cmd::AppendHistory(_), Cmd::SendPrompt(_), Cmd::SetTitle(t), Cmd::ProgramStatus(_)] if t == "hotl · fix-auth — working"),
            "got {cmds:?}"
        );
    }

    /// Press, drag to `(col, row)`, release — one whole mouse gesture.
    fn drag_to(s: &mut State, col: u16, row: u16) -> Vec<Cmd> {
        update(s, Msg::SelectStart { col: 2, row: 1 });
        update(s, Msg::SelectExtend { col, row });
        update(s, Msg::SelectEnd)
    }

    #[test]
    fn a_finished_drag_asks_the_runtime_to_copy() {
        let mut s = State::test_default();
        let cmds = drag_to(&mut s, 9, 3);
        assert!(
            matches!(&cmds[..], [Cmd::CopySelection(sel)] if sel.anchor == (2, 1) && sel.head == (9, 3)),
            "got {cmds:?}"
        );
    }

    #[test]
    fn a_finished_drag_leaves_the_highlight_up() {
        let mut s = State::test_default();
        drag_to(&mut s, 9, 3);
        assert!(
            s.selection.is_some(),
            "the copied region stays visible until the next action"
        );
    }

    #[test]
    fn a_click_that_never_dragged_copies_nothing() {
        let mut s = State::test_default();
        update(&mut s, Msg::SelectStart { col: 2, row: 1 });
        let cmds = update(&mut s, Msg::SelectEnd);
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert!(s.selection.is_none(), "a bare click leaves nothing painted");
    }

    #[test]
    fn a_keypress_clears_the_selection_and_the_notice() {
        let mut s = State::test_default();
        drag_to(&mut s, 9, 3);
        update(&mut s, Msg::Copied { lines: 3 });
        press(&mut s, KeyCode::Char('x'));
        assert!(s.selection.is_none());
        assert!(s.copy_notice.is_none());
    }

    #[test]
    fn streaming_updates_do_not_clear_a_live_drag() {
        let mut s = State::test_default();
        update(&mut s, Msg::SelectStart { col: 2, row: 1 });
        upd(
            &mut s,
            json!({"type": "text_delta", "text": "still writing"}),
        );
        update(&mut s, Msg::SelectExtend { col: 9, row: 3 });
        let cmds = update(&mut s, Msg::SelectEnd);
        assert!(
            matches!(&cmds[..], [Cmd::CopySelection(_)]),
            "a drag must survive arriving tokens, got {cmds:?}"
        );
    }

    #[test]
    fn a_copy_of_nothing_raises_no_notice() {
        let mut s = State::test_default();
        drag_to(&mut s, 9, 3);
        update(&mut s, Msg::Copied { lines: 0 });
        assert_eq!(s.copy_notice, None);
    }

    #[test]
    fn a_copy_records_the_line_count_for_the_hint() {
        let mut s = State::test_default();
        drag_to(&mut s, 9, 3);
        update(&mut s, Msg::Copied { lines: 3 });
        assert_eq!(s.copy_notice, Some(3));
    }

    fn answer(s: &mut State, text: &str) {
        upd(s, json!({"type": "text_delta", "text": text}));
    }

    #[test]
    fn copy_takes_the_last_answer_verbatim() {
        let mut s = State::test_default();
        answer(&mut s, "first answer");
        s.transcript.push(TranscriptItem::User {
            text: "again".into(),
        });
        let last = "  **bold**\tand `code`\n\n```sh\nls -la\n```\ntrailing  ";
        answer(&mut s, last);
        notice(&mut s, "a notice after the answer".into());
        let cmds = type_and_submit(&mut s, "/copy");
        assert_eq!(cmds, vec![Cmd::CopyText(last.to_string())]);
    }

    #[test]
    fn copy_code_takes_the_last_fenced_block_without_fences() {
        let mut s = State::test_default();
        answer(
            &mut s,
            "Two blocks:\n```rust\nfn first() {}\n```\nand\n  ```go\nfunc main() {\n\tprintln(\"hi\")\n}\n  ```\ndone",
        );
        let cmds = type_and_submit(&mut s, "/copy code");
        assert_eq!(
            cmds,
            vec![Cmd::CopyText(
                "func main() {\n\tprintln(\"hi\")\n}".to_string()
            )]
        );
    }

    #[test]
    fn copy_with_no_answer_says_so_and_sends_nothing() {
        let mut s = State::test_default();
        let cmds = type_and_submit(&mut s, "/copy");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(last_notice(&s), "nothing to copy yet");
        let cmds = type_and_submit(&mut s, "/copy code");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(last_notice(&s), "nothing to copy yet");
        answer(&mut s, "plain prose, no code");
        let cmds = type_and_submit(&mut s, "/copy code");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(last_notice(&s), "no code block in the last answer");
        let cmds = type_and_submit(&mut s, "/copy everything");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(last_notice(&s), "usage: /copy | /copy code");
    }

    #[test]
    fn copy_ignores_a_fence_still_open_in_a_streaming_answer() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        answer(
            &mut s,
            "```py\nprint('done')\n```\nnext:\n```py\nprint('half",
        );
        let cmds = type_and_submit(&mut s, "/copy code");
        assert_eq!(cmds, vec![Cmd::CopyText("print('done')".to_string())]);
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        answer(&mut s, "only an open one:\n```py\nprint('half");
        let cmds = type_and_submit(&mut s, "/copy code");
        assert!(cmds.is_empty(), "got {cmds:?}");
        assert_eq!(last_notice(&s), "no code block in the last answer");
    }

    // ---- 0072 T7: background sub-agents in the band, `/agents` ----

    fn agent_start(s: &mut State, parent: &str, child: &str) {
        upd(
            s,
            json!({"type":"child_tool","parent_id":parent,"id":child,"name":"agent","summary":"explore · look","phase":"start"}),
        );
    }

    fn agent_done(s: &mut State, parent: &str, child: &str, ok: bool) {
        upd(
            s,
            json!({"type":"child_tool","parent_id":parent,"id":child,"name":"agent","summary":"explore · look","phase":"done","ok":ok,"tokens":345}),
        );
    }

    /// 0072 D12: a background spawn's card settles the moment the child
    /// starts, but its `agent` row is open — the band keeps it, idle or not.
    #[test]
    fn a_background_spawn_card_stays_in_the_band_after_its_tool_done() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        agent_start(&mut s, "s1", "a1b2c3");
        settle(&mut s, "s1");
        assert_eq!(band_ids(&s), vec!["s1"], "settled, but its child works");
        s.phase = Phase::Idle;
        assert_eq!(band_ids(&s), vec!["s1"], "across idle too");
    }

    #[test]
    fn the_card_leaves_the_band_on_the_agent_done_frame() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        agent_start(&mut s, "s1", "a1b2c3");
        settle(&mut s, "s1");
        s.phase = Phase::Idle;
        assert_eq!(band_ids(&s), vec!["s1"]);
        agent_done(&mut s, "s1", "a1b2c3", true);
        assert!(
            band_ids(&s).is_empty(),
            "the done frame is the end of the row"
        );
    }

    /// The foreground shape is untouched: start, agent start, agent done,
    /// then the card settles and leaves at idle as before.
    #[test]
    fn a_foreground_card_still_leaves_at_idle() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        agent_start(&mut s, "s1", "a1b2c3");
        agent_done(&mut s, "s1", "a1b2c3", true);
        assert_eq!(band_ids(&s), vec!["s1"], "its own call still runs");
        settle(&mut s, "s1");
        assert!(band_ids(&s).is_empty());
        assert!(
            !last_notice_opt(&s).is_some_and(|n| n.contains("sub-agent")),
            "a foreground finish is the card's own result, not a notice"
        );
    }

    #[test]
    fn band_tidy_keeps_a_cursor_on_a_background_row_across_turn_end() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        agent_start(&mut s, "s1", "a1b2c3");
        settle(&mut s, "s1");
        press(&mut s, KeyCode::Esc); // Insert → Normal
        press(&mut s, KeyCode::Down);
        assert_eq!(s.band_cursor, Some(BandRow::Spawn("s1".into())));
        update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "end_turn".into(),
                outcome_text: None,
                usage: json!({}),
                finished_at: None,
            },
        );
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(
            s.band_cursor,
            Some(BandRow::Spawn("s1".into())),
            "the row is still there, so is the cursor"
        );
        agent_done(&mut s, "s1", "a1b2c3", true);
        assert_eq!(band_ids(&s), vec!["s1"], "pinned by the cursor (0043 D1)");
        press(&mut s, KeyCode::Up);
        assert!(band_ids(&s).is_empty());
        assert_eq!(s.band_cursor, None);
    }

    /// A background child's tools and prose keep landing on its card while
    /// the parent is idle — the drill-in is live for as long as the child is.
    #[test]
    fn the_drill_in_of_a_background_child_keeps_streaming_while_idle() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        agent_start(&mut s, "s1", "a1b2c3");
        settle(&mut s, "s1");
        update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "end_turn".into(),
                outcome_text: None,
                usage: json!({}),
                finished_at: None,
            },
        );
        assert_eq!(s.phase, Phase::Idle);
        upd(
            &mut s,
            json!({"type":"child_tool","parent_id":"s1","id":"c1","name":"read","summary":"read a.rs","phase":"start"}),
        );
        upd(
            &mut s,
            json!({"type":"child_text","parent_id":"s1","text":"still reading"}),
        );
        let ticks_before = card_ticks(&s, "s1");
        update(&mut s, Msg::Tick);
        let Some(TranscriptItem::Tool {
            children,
            child_text,
            ticks,
            ..
        }) = s
            .transcript
            .iter()
            .find(|i| matches!(i, TranscriptItem::Tool { id, .. } if id == "s1"))
        else {
            panic!()
        };
        assert_eq!(children.len(), 2);
        assert_eq!(children[1].name, "read");
        assert_eq!(child_text, "still reading");
        assert_eq!(*ticks, ticks_before + 1, "a live card ticks while idle");
        assert_eq!(s.phase, Phase::Idle, "none of it moved the parent's phase");
    }

    fn card_ticks(s: &State, want: &str) -> u64 {
        s.transcript
            .iter()
            .find_map(|i| match i {
                TranscriptItem::Tool { id, ticks, .. } if id == want => Some(*ticks),
                _ => None,
            })
            .unwrap()
    }

    fn idle_with_background_child(s: &mut State) {
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(s, "s1");
        agent_start(s, "s1", "a1b2c3");
        settle(s, "s1");
        update(
            s,
            Msg::PromptResult {
                outcome_kind: "end_turn".into(),
                outcome_text: None,
                usage: json!({}),
                finished_at: None,
            },
        );
        assert_eq!(s.phase, Phase::Idle);
    }

    fn open_ask() -> Modal {
        Modal::Ask(AskModal {
            shell: None,
            session_grant: None,
            req_id: 1,
            summary: "bash: ls".into(),
            protected_why: None,
            input: String::new(),
            denying: false,
            diff_open: false,
            diff: Vec::new(),
            turn_bound: true,
            shown_ms: 0,
        })
    }

    #[test]
    fn an_open_ask_with_nothing_running_wants_no_tick() {
        let mut s = State::test_default();
        assert!(!s.wants_tick(), "idle");
        s.modals.push_back(open_ask());
        assert!(!s.wants_tick(), "an ask");
        s.modals.push_back(Modal::Question(QuestionModal {
            req_id: 2,
            header: "h".into(),
            prompt: "p".into(),
            options: Vec::new(),
            input: String::new(),
            selected: 0,
            turn_bound: true,
            shown_ms: 0,
        }));
        assert!(!s.wants_tick(), "a question");
        s.modals.clear();
        type_and_submit(&mut s, "!sleep 5");
        assert!(s.wants_tick(), "a running ! command");
    }

    #[test]
    fn an_idle_main_turn_with_a_live_background_child_wants_ticks() {
        let mut s = State::test_default();
        idle_with_background_child(&mut s);
        assert!(s.wants_tick());
        s.modals.push_back(open_ask());
        assert!(s.wants_tick(), "an ask with a child still working");
        s.phase = Phase::Idle;
        agent_done(&mut s, "s1", "a1b2c3", true);
        assert!(!s.wants_tick(), "the child is done");
    }

    #[test]
    fn a_background_child_clock_advances_while_idle() {
        let mut s = State::test_default();
        idle_with_background_child(&mut s);
        let before = card_ticks(&s, "s1");
        for _ in 0..crate::anim::TICK_HZ {
            update(&mut s, Msg::Tick);
        }
        assert_eq!(card_ticks(&s, "s1"), before + crate::anim::TICK_HZ);
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn background_ticks_do_not_advance_the_goal_clock() {
        let mut s = State::test_default();
        idle_with_background_child(&mut s);
        s.goal = Some("ship it".into());
        s.goal_ticks = 0;
        update(&mut s, Msg::Tick);
        assert_eq!(s.goal_ticks, 0, "idle");
        s.modals.push_back(open_ask());
        update(&mut s, Msg::Tick);
        assert_eq!(s.goal_ticks, 0, "an open ask with a background child");
        s.modals.clear();
        s.phase = Phase::Sampling { ticks: 0 };
        update(&mut s, Msg::Tick);
        assert_eq!(s.goal_ticks, 1, "a running turn");
    }

    #[test]
    fn a_background_only_tick_draws_only_when_a_spinner_frame_or_second_changes() {
        let mut s = State::test_default();
        idle_with_background_child(&mut s);
        let start = card_ticks(&s, "s1");
        let shown = |t: u64| (t / crate::anim::TICK_HZ, crate::view::marker_frame(t));
        let mut drew = 0;
        for _ in 0..crate::anim::TICK_HZ {
            let before = shown(card_ticks(&s, "s1"));
            update(&mut s, Msg::Tick);
            let after = shown(card_ticks(&s, "s1"));
            assert_eq!(
                s.tick_draws(),
                before != after,
                "at {}",
                card_ticks(&s, "s1")
            );
            drew += u64::from(s.tick_draws());
        }
        assert!(
            drew > 0 && drew < crate::anim::TICK_HZ,
            "{drew} of a second's ticks"
        );
        assert_eq!(card_ticks(&s, "s1"), start + crate::anim::TICK_HZ);
        s.phase = Phase::Sampling { ticks: 0 };
        update(&mut s, Msg::Tick);
        assert!(s.tick_draws(), "a working turn draws every tick");
    }

    #[test]
    fn a_running_shell_card_ticks_and_draws_once_a_second() {
        let mut s = State::test_default();
        type_and_submit(&mut s, "!sleep 5");
        let mut drew = 0;
        for _ in 0..2 * crate::anim::TICK_HZ {
            update(&mut s, Msg::Tick);
            drew += u64::from(s.tick_draws());
        }
        assert_eq!(drew, 2, "one draw per whole second");
        assert!(matches!(
            shell_cards(&s)[..],
            [TranscriptItem::Shell { running: true, ticks, .. }] if *ticks == 2 * crate::anim::TICK_HZ
        ));
    }

    fn last_notice_opt(s: &State) -> Option<String> {
        s.transcript.iter().rev().find_map(|i| match i {
            TranscriptItem::Notice { text } => Some(text.to_string()),
            _ => None,
        })
    }

    #[test]
    fn slash_agents_requests_the_report_and_stop_sends_the_id() {
        let mut s = State::test_default();
        assert_eq!(
            type_and_submit(&mut s, "/agents"),
            vec![Cmd::RequestChildren]
        );
        assert_eq!(
            type_and_submit(&mut s, "/agents stop a1b2c3"),
            vec![Cmd::StopChild("a1b2c3".into())]
        );
        assert!(type_and_submit(&mut s, "/agents frob").is_empty());
        assert!(
            last_notice(&s).contains("usage: /agents"),
            "{}",
            last_notice(&s)
        );
        assert!(type_and_submit(&mut s, "/agents stop").is_empty());
        assert!(
            crate::complete::builtins()
                .iter()
                .any(|c| c.name == "agents"),
            "the builtin is in the popup"
        );
    }

    #[test]
    fn a_children_report_renders_one_row_per_child_and_malformed_or_empty_ones_notice() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type": "children_report", "children": [
                {"id": "a1b2c3", "call_id": "t1", "agent_type": "explore", "summary": "find every place", "started_ms": 1, "background": true, "isolated": false, "state": "running", "ok": null, "secs": 130},
                {"id": "d4e5f6", "call_id": "t2", "agent_type": "general-purpose", "summary": "fix it", "started_ms": 1, "background": false, "isolated": true, "state": "done", "ok": false, "secs": 7}
            ]}),
        );
        let Some(TranscriptItem::ChildrenReport(rows)) = s.transcript.last() else {
            panic!("{:?}", s.transcript.last());
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            ChildRow {
                id: "a1b2c3".into(),
                agent_type: "explore".into(),
                state: "running".into(),
                ok: None,
                secs: 130,
                summary: "find every place".into(),
                background: true,
            }
        );
        assert_eq!(rows[1].ok, Some(false));
        assert!(!rows[1].background);
        upd(&mut s, json!({"type": "children_report", "children": []}));
        assert_eq!(last_notice(&s), "no sub-agents in this session");
        upd(&mut s, json!({"type": "children_report"}));
        assert!(
            last_notice(&s).contains("could not read"),
            "{}",
            last_notice(&s)
        );
    }

    #[test]
    fn a_background_finish_pushes_a_notice() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_spawn(&mut s, "s1");
        agent_start(&mut s, "s1", "a1b2c3");
        settle(&mut s, "s1");
        s.phase = Phase::Idle;
        agent_done(&mut s, "s1", "a1b2c3", true);
        assert_eq!(
            last_notice(&s),
            "sub-agent a1b2c3 finished · completed · explore · look"
        );
        start_spawn(&mut s, "s2");
        agent_start(&mut s, "s2", "d4e5f6");
        settle(&mut s, "s2");
        agent_done(&mut s, "s2", "d4e5f6", false);
        assert_eq!(
            last_notice(&s),
            "sub-agent d4e5f6 finished · failed · explore · look"
        );
    }

    fn egress(s: &mut State, req_id: u64, host: &str) {
        update(
            s,
            Msg::EgressRequest {
                req_id,
                host: host.into(),
            },
        );
    }

    fn start_tool(s: &mut State, id: &str) {
        upd(
            s,
            json!({"type": "tool_start", "id": id, "name": "bash", "summary": "run bash"}),
        );
    }

    fn egress_replies(cmds: &[Cmd]) -> Vec<(u64, bool)> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::ReplyEgress { req_id, allow } => Some((*req_id, *allow)),
                _ => None,
            })
            .collect()
    }

    fn permission_replies(cmds: &[Cmd]) -> Vec<(u64, bool)> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::ReplyPermission { req_id, allow, .. } => Some((*req_id, *allow)),
                _ => None,
            })
            .collect()
    }

    fn front_req_id(s: &State) -> Option<u64> {
        s.modals.front().map(crate::modal::Modal::req_id)
    }

    #[test]
    fn a_tool_done_under_a_network_ask_keeps_the_ask() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        start_tool(&mut s, "a");
        start_tool(&mut s, "b");
        egress(&mut s, 21, "example.com");
        upd(
            &mut s,
            json!({"type":"tool_done","id":"b","name":"bash","ok":true,"lines":1,"bytes":2}),
        );
        assert_eq!(front_req_id(&s), Some(21));
        let cmds = press(&mut s, KeyCode::Char('y'));
        assert_eq!(egress_replies(&cmds), [(21, true)], "{cmds:?}");
    }

    #[test]
    fn a_text_delta_under_a_network_ask_keeps_the_ask() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        egress(&mut s, 22, "example.com");
        upd(
            &mut s,
            json!({"type": "text_delta", "text": "still writing"}),
        );
        assert_eq!(front_req_id(&s), Some(22));
        assert!(matches!(s.phase, Phase::Streaming { .. }), "{:?}", s.phase);
        let cmds = press(&mut s, KeyCode::Char('y'));
        assert_eq!(egress_replies(&cmds), [(22, true)], "{cmds:?}");
    }

    #[test]
    fn a_network_ask_does_not_replace_a_tool_ask() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        egress(&mut s, 23, "example.com");
        assert_eq!(front_req_id(&s), Some(7));
        let cmds = press(&mut s, KeyCode::Char('y'));
        assert_eq!(permission_replies(&cmds), [(7, true)], "{cmds:?}");
        assert!(egress_replies(&cmds).is_empty(), "{cmds:?}");
        assert_eq!(front_req_id(&s), Some(23));
        let cmds = press(&mut s, KeyCode::Char('y'));
        assert_eq!(egress_replies(&cmds), [(23, true)], "{cmds:?}");
        assert!(s.modals.is_empty());
    }

    #[test]
    fn two_network_asks_are_answered_in_order() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        egress(&mut s, 24, "one.example");
        egress(&mut s, 25, "two.example");
        let first = press(&mut s, KeyCode::Char('y'));
        let second = press(&mut s, KeyCode::Char('n'));
        assert_eq!(egress_replies(&first), [(24, true)], "{first:?}");
        assert_eq!(egress_replies(&second), [(25, false)], "{second:?}");
        assert!(!s.waiting());
    }

    fn enter_line(s: &mut State, text: &str) -> Vec<Cmd> {
        type_str(s, text);
        press(s, KeyCode::Enter)
    }

    fn sends_a_prompt_not_a_steer(cmds: &[Cmd]) {
        assert!(
            cmds.iter().any(|c| matches!(c, Cmd::SendPrompt(_))),
            "{cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| matches!(c, Cmd::SendSteer(_))),
            "{cmds:?}"
        );
    }

    #[test]
    fn a_network_ask_while_idle_leaves_the_session_idle() {
        let mut s = State::test_default();
        egress(&mut s, 26, "example.com");
        press(&mut s, KeyCode::Char('y'));
        assert_eq!(s.phase, Phase::Idle);
        sends_a_prompt_not_a_steer(&enter_line(&mut s, "hello"));
    }

    #[test]
    fn a_question_while_idle_leaves_the_session_idle() {
        let mut s = State::test_default();
        question(&mut s);
        let cmds = press(&mut s, KeyCode::Char('1'));
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::ReplyQuestion { req_id: 9, .. })),
            "{cmds:?}"
        );
        assert_eq!(s.phase, Phase::Idle);
        sends_a_prompt_not_a_steer(&enter_line(&mut s, "hello"));
    }

    #[test]
    fn a_prompt_result_drops_the_turns_asks_and_keeps_every_network_ask() {
        let mut s = State::test_default();
        egress(&mut s, 27, "background.example");
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        egress(&mut s, 28, "turn.example");
        assert_eq!(s.modals.len(), 3);
        let cmds = on_result(&mut s, "cancelled", None, &json!({}));
        assert!(permission_replies(&cmds).is_empty(), "{cmds:?}");
        assert!(egress_replies(&cmds).is_empty(), "{cmds:?}");
        assert_eq!(s.modals.len(), 2);
        assert_eq!(front_req_id(&s), Some(27));
        assert!(s.waiting());
        let cmds = press(&mut s, KeyCode::Char('y'));
        assert_eq!(egress_replies(&cmds), [(27, true)], "{cmds:?}");
        assert_eq!(front_req_id(&s), Some(28));
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(egress_replies(&cmds), [(28, false)], "{cmds:?}");
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Cancel)), "{cmds:?}");
        assert!(!s.waiting());
    }

    #[test]
    fn esc_on_an_idle_network_ask_denies_it_and_sends_no_cancel() {
        let mut s = State::test_default();
        egress(&mut s, 29, "example.com");
        let cmds = press(&mut s, KeyCode::Esc);
        assert_eq!(egress_replies(&cmds), [(29, false)], "{cmds:?}");
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Cancel)), "{cmds:?}");
        assert!(!s.waiting());
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn paste_into_a_question_goes_to_the_answer_not_the_draft() {
        let mut s = State::test_default();
        question(&mut s);
        s.now_ms = 1_000;
        let cmds = update(&mut s, Msg::Paste("keep it\r\nsmall\nplease".into()));
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(s.editor.is_empty(), "draft: {:?}", s.editor.text());
        assert!(s.attachments.is_empty());
        assert!(matches!(
            s.modals.front(),
            Some(Modal::Question(QuestionModal { input, .. })) if input == "keep it small please"
        ));
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(matches!(
            &cmds[..],
            [Cmd::ReplyQuestion { req_id: 9, free_text: Some(t), .. }, ..] if t == "keep it small please"
        ));
    }

    #[test]
    fn paste_into_a_deny_reason_goes_to_the_reason() {
        let mut s = State::test_default();
        ask(&mut s);
        press(&mut s, KeyCode::Char('n'));
        type_str(&mut s, "no: ");
        update(&mut s, Msg::Paste("wrong\nfolder".into()));
        assert!(s.editor.is_empty(), "draft: {:?}", s.editor.text());
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(
            matches!(&cmds[..], [Cmd::ReplyPermission { req_id: 7, allow: false, message: Some(m), .. }, ..]
            if m == "no: wrong folder"),
            "{cmds:?}"
        );
    }

    #[test]
    fn paste_on_a_yes_no_ask_is_dropped() {
        let mut s = State::test_default();
        type_str(&mut s, "draft");
        ask(&mut s);
        let cmds = update(&mut s, Msg::Paste("y".into()));
        assert!(cmds.is_empty(), "{cmds:?}");
        assert_eq!(s.editor.text(), "draft");
        assert!(matches!(
            s.modals.front(),
            Some(Modal::Ask(AskModal { input, denying: false, .. })) if input.is_empty()
        ));

        let mut s = State::test_default();
        update(
            &mut s,
            Msg::EgressRequest {
                req_id: 11,
                host: "example.com".into(),
            },
        );
        assert!(update(&mut s, Msg::Paste("y".into())).is_empty());
        assert!(s.editor.is_empty());
        assert!(matches!(s.modals.front(), Some(Modal::Egress(_))));

        let mut s = State::test_default();
        press(&mut s, KeyCode::Char('?'));
        assert!(update(&mut s, Msg::Paste("text".into())).is_empty());
        assert!(s.help_open, "help stays open");
        assert!(s.editor.is_empty());
    }

    #[test]
    fn the_wheel_scrolls_the_card_not_the_transcript() {
        let mut s = State::test_default();
        ask(&mut s);
        s.modal_rows = 20;
        let before = s.scroll;
        update(&mut s, Msg::Scroll(crate::scroll::Intent::Down(3)));
        assert_eq!(s.modal_scroll, 3);
        assert_eq!(s.scroll, before, "the transcript stays put");
        update(&mut s, Msg::Scroll(crate::scroll::Intent::Down(30)));
        assert_eq!(s.modal_scroll, 20, "the card stops at its last window");
        update(&mut s, Msg::Scroll(crate::scroll::Intent::Up(1)));
        assert_eq!(s.modal_scroll, 19);

        let mut s = State::test_default();
        press(&mut s, KeyCode::Char('?'));
        s.modal_rows = 10;
        update(&mut s, Msg::Scroll(crate::scroll::Intent::Down(3)));
        assert_eq!(s.modal_scroll, 3, "the help table scrolls");
        assert!(s.help_open);
        assert_eq!(s.scroll, before);
    }

    #[test]
    fn a_y_typed_mid_steer_does_not_approve_the_ask() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        key_at(&mut s, 0, KeyCode::Char('t'));
        key_at(&mut s, 50, KeyCode::Char('r'));
        s.now_ms = 60;
        ask(&mut s);
        let cmds = key_at(&mut s, 80, KeyCode::Char('y'));
        assert!(permission_replies(&cmds).is_empty(), "{cmds:?}");
        assert_eq!(front_req_id(&s), Some(7));
        assert_eq!(s.editor.text(), "tr");
    }

    #[test]
    fn typing_keeps_the_ask_held() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        for at in (200..=3_000).step_by(200) {
            let cmds = key_at(&mut s, at, KeyCode::Char('y'));
            assert!(permission_replies(&cmds).is_empty(), "at {at}: {cmds:?}");
        }
        assert_eq!(front_req_id(&s), Some(7));
    }

    #[test]
    fn a_y_after_a_pause_approves() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        let cmds = key_at(&mut s, 600, KeyCode::Char('y'));
        assert_eq!(permission_replies(&cmds), [(7, true)], "{cmds:?}");
    }

    #[test]
    fn the_next_card_in_the_queue_starts_held() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        egress(&mut s, 30, "example.com");
        let cmds = key_at(&mut s, 600, KeyCode::Char('y'));
        assert_eq!(permission_replies(&cmds), [(7, true)], "{cmds:?}");
        let cmds = key_at(&mut s, 700, KeyCode::Char('y'));
        assert!(egress_replies(&cmds).is_empty(), "{cmds:?}");
        assert_eq!(front_req_id(&s), Some(30));
        let cmds = key_at(&mut s, 1_300, KeyCode::Char('y'));
        assert_eq!(egress_replies(&cmds), [(30, true)], "{cmds:?}");
    }

    #[test]
    fn a_stray_y_does_not_allow_a_host() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        key_at(&mut s, 0, KeyCode::Char('o'));
        s.now_ms = 100;
        egress(&mut s, 31, "example.com");
        for code in [KeyCode::Char('y'), KeyCode::Char('Y'), KeyCode::Esc] {
            let cmds = key_at(&mut s, 150, code);
            assert!(egress_replies(&cmds).is_empty(), "{cmds:?}");
            assert!(!cmds.contains(&Cmd::Cancel), "{cmds:?}");
        }
        assert_eq!(front_req_id(&s), Some(31));
    }

    #[test]
    fn a_stray_digit_does_not_answer_a_question() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        question(&mut s);
        for code in [KeyCode::Char('1'), KeyCode::Enter, KeyCode::Char('x')] {
            let cmds = key_at(&mut s, 100, code);
            assert!(
                !cmds.iter().any(|c| matches!(c, Cmd::ReplyQuestion { .. })),
                "{cmds:?}"
            );
        }
        assert!(matches!(
            s.modals.front(),
            Some(Modal::Question(QuestionModal { input, .. })) if input.is_empty()
        ));
        let cmds = key_at(&mut s, 700, KeyCode::Char('2'));
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::ReplyQuestion { req_id: 9, .. })),
            "{cmds:?}"
        );
    }

    #[test]
    fn ctrl_c_and_page_keys_work_while_an_ask_is_held() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        s.modal_rows = 20;
        key_at(&mut s, 10, KeyCode::PageDown);
        assert_eq!(s.modal_scroll, MODAL_PAGE);
        key_at(&mut s, 20, KeyCode::Down);
        assert_eq!(s.modal_scroll, MODAL_PAGE + 1);
        key_at(&mut s, 30, KeyCode::Up);
        key_at(&mut s, 40, KeyCode::PageUp);
        assert_eq!(s.modal_scroll, 0);
        assert!(s.card_held());
        s.now_ms = 50;
        let cmds = ctrl(&mut s, 'c');
        assert_eq!(cmds, [Cmd::Cancel]);
        assert_eq!(front_req_id(&s), Some(7));
    }

    #[test]
    fn esc_on_a_held_ask_is_dropped() {
        let mut s = State::test_default();
        egress(&mut s, 31, "held.example");
        let cmds = key_at(&mut s, 10, KeyCode::Esc);
        assert!(egress_replies(&cmds).is_empty(), "{cmds:?}");
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Cancel)), "{cmds:?}");
        assert_eq!(front_req_id(&s), Some(31));
        assert!(s.card_held());
    }

    #[test]
    fn a_paste_into_a_held_question_is_dropped() {
        let mut s = State::test_default();
        question(&mut s);
        s.now_ms = 10;
        let cmds = update(&mut s, Msg::Paste("Full".into()));
        assert!(cmds.is_empty(), "{cmds:?}");
        assert!(s.editor.is_empty(), "draft: {:?}", s.editor.text());
        assert!(matches!(
            s.modals.front(),
            Some(Modal::Question(QuestionModal { input, .. })) if input.is_empty()
        ));
    }

    fn session_ask(s: &mut State, req_id: u64, offer: Option<&str>) {
        update(
            s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: offer.map(String::from),
                req_id,
                summary: "bash: cargo test".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
    }

    fn session_replies(cmds: &[Cmd]) -> Vec<u64> {
        cmds.iter()
            .filter_map(|c| match c {
                Cmd::ReplyPermissionForSession { req_id } => Some(*req_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_letter_with_ctrl_or_alt_does_not_answer_a_card() {
        let chords = [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SUPER,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ];
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        session_ask(
            &mut s,
            5,
            Some("this exact command text, whatever it runs, until hotl exits"),
        );
        s.now_ms = 600;
        for m in chords {
            for c in ['y', 'Y', 'a', 'A', 'n', 's'] {
                let cmds = update(&mut s, Msg::Key(KeyEvent::new(KeyCode::Char(c), m)));
                assert!(session_replies(&cmds).is_empty(), "{c} {m:?} {cmds:?}");
                assert!(permission_replies(&cmds).is_empty(), "{c} {m:?} {cmds:?}");
            }
        }
        assert_eq!(front_req_id(&s), Some(5));
        assert!(
            matches!(
                s.modals.front(),
                Some(Modal::Ask(AskModal { denying: false, .. }))
            ),
            "a chord does not start a deny either"
        );
        key_at(&mut s, 2_000, KeyCode::Char('n'));
        key_at(&mut s, 2_000, KeyCode::Enter);
        assert!(s.modals.is_empty());

        s.now_ms = 3_000;
        egress(&mut s, 31, "chord.example");
        s.now_ms = 3_600;
        for m in chords {
            for c in ['y', 'Y', 'n'] {
                let cmds = update(&mut s, Msg::Key(KeyEvent::new(KeyCode::Char(c), m)));
                assert!(egress_replies(&cmds).is_empty(), "{c} {m:?} {cmds:?}");
            }
        }
        assert_eq!(front_req_id(&s), Some(31));
    }

    #[test]
    fn a_letter_with_ctrl_or_alt_does_not_answer_the_plan_card() {
        let mut s = State::test_default();
        upd(
            &mut s,
            json!({"type":"plan_presented","summary":"swap the parser","path":"/p/current.md",
                   "nodes":[{"content":"write the lexer","status":"pending","id":"n1"}]}),
        );
        assert!(press(&mut s, KeyCode::Tab).is_empty());
        assert_eq!(focus(&s), Focus::PlanCard);
        for m in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            for c in ['a', 'r'] {
                let cmds = update(&mut s, Msg::Key(KeyEvent::new(KeyCode::Char(c), m)));
                assert!(cmds.is_empty(), "{c} {m:?} {cmds:?}");
            }
        }
        assert!(live_plan(&s).is_some());
        assert_eq!(focus(&s), Focus::PlanCard);
    }

    #[test]
    fn a_allows_for_the_session_only_when_offered() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        session_ask(&mut s, 5, None);
        let cmds = key_at(&mut s, 600, KeyCode::Char('a'));
        assert!(session_replies(&cmds).is_empty(), "{cmds:?}");
        assert!(permission_replies(&cmds).is_empty(), "{cmds:?}");
        assert_eq!(front_req_id(&s), Some(5), "a does nothing when not offered");
        key_at(&mut s, 700, KeyCode::Char('y'));
        assert!(s.modals.is_empty());

        s.now_ms = 1_000;
        session_ask(
            &mut s,
            6,
            Some("this exact command text, whatever it runs, until hotl exits"),
        );
        let cmds = key_at(&mut s, 1_600, KeyCode::Char('a'));
        assert_eq!(session_replies(&cmds), [6], "{cmds:?}");
        assert!(s.modals.is_empty());
        assert!(
            s.transcript.iter().any(|i| matches!(
                i,
                TranscriptItem::Notice { text } if &**text
                    == "allowed for this session: this exact command text, whatever it runs, until hotl exits · /permissions lists and removes these"
            )),
            "the notice says what was allowed"
        );

        s.now_ms = 2_000;
        session_ask(&mut s, 7, Some("edits to src/lib.rs, until hotl exits"));
        let cmds = key_at(&mut s, 2_600, KeyCode::Char('A'));
        assert_eq!(session_replies(&cmds), [7], "{cmds:?}");
    }

    #[test]
    fn a_stray_a_does_not_grant_a_session_allow() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        key_at(&mut s, 0, KeyCode::Char('c'));
        s.now_ms = 40;
        session_ask(
            &mut s,
            8,
            Some("this exact command text, whatever it runs, until hotl exits"),
        );
        for (at, code) in [(60, KeyCode::Char('a')), (90, KeyCode::Char('A'))] {
            let cmds = key_at(&mut s, at, code);
            assert!(session_replies(&cmds).is_empty(), "{cmds:?}");
        }
        assert_eq!(front_req_id(&s), Some(8));
        assert!(!s.transcript.iter().any(|i| matches!(
            i,
            TranscriptItem::Notice { text } if text.contains("allowed for this session")
        )));
    }

    #[test]
    fn upper_case_answers_work_on_the_tool_ask() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        ask(&mut s);
        let cmds = key_at(&mut s, 600, KeyCode::Char('Y'));
        assert_eq!(permission_replies(&cmds), [(7, true)], "{cmds:?}");

        s.now_ms = 1_000;
        ask(&mut s);
        key_at(&mut s, 1_600, KeyCode::Char('N'));
        type_str(&mut s, "no");
        let cmds = press(&mut s, KeyCode::Enter);
        assert!(
            matches!(&cmds[..], [Cmd::ReplyPermission { req_id: 7, allow: false, message: Some(m), .. }, ..] if m == "no"),
            "{cmds:?}"
        );

        s.now_ms = 10_000;
        update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 8,
                summary: "bash [sandboxed:seatbelt]: cat ~/.ssh/id_ed25519".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        let cmds = key_at(&mut s, 10_600, KeyCode::Char('S'));
        assert!(
            matches!(
                cmds[..],
                [
                    Cmd::ReplyPermission {
                        req_id: 8,
                        allow: true,
                        secret_reads: true,
                        ..
                    },
                    ..
                ]
            ),
            "{cmds:?}"
        );
    }

    #[test]
    fn a_new_front_card_asks_for_a_wake() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        let wake = Cmd::Wake { after_ms: 500 };
        let cmds = update(
            &mut s,
            Msg::PermissionRequest {
                shell: None,
                session_grant: None,
                req_id: 7,
                summary: "run bash: ls".into(),
                protected_why: None,
                diff: Vec::new(),
            },
        );
        assert!(cmds.contains(&wake), "{cmds:?}");
        let cmds = update(
            &mut s,
            Msg::EgressRequest {
                req_id: 40,
                host: "example.com".into(),
            },
        );
        assert!(!cmds.contains(&wake), "a card behind the front: {cmds:?}");
        let cmds = key_at(&mut s, 100, KeyCode::Char('q'));
        assert_eq!(cmds, std::slice::from_ref(&wake), "an ignored key");
        let cmds = key_at(&mut s, 700, KeyCode::Char('y'));
        assert!(cmds.contains(&wake), "the next card: {cmds:?}");
    }
}
