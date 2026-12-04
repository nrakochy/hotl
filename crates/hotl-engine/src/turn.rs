//! One turn: sample → tools → sample, until a terminal outcome.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use hotl_provider::{retry, CachePolicy, ProviderError, SamplingRequest, StreamEvent, ToolDef};
use hotl_tools::rules::Verdict;
use hotl_tools::{Permission, Registry, ToolOutcome};
use hotl_types::{
    assistant_text, assistant_tool_uses, EntryPayload, Item, StopReason, SyntheticReason,
    TokenUsage, ToolResultItem, ToolUse,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::actor::SharedDeps;
use crate::ledger::Phase;
use crate::{AskReply, EngineEvent, Outcome, SessionCmd, TurnEnd};

/// Compaction triggers when the estimated next request crosses this share of
/// the window (M2; the estimate overcounts, so the miss direction is early).
pub(crate) const COMPACT_TRIGGER: f64 = 0.8;
/// Speculative compaction starts here: the digest summarize fires in the
/// background so it is (usually) already done when [`COMPACT_TRIGGER`] hits,
/// and the fold needs no blocking model call.
const SPECULATE_TRIGGER: f64 = 0.6;
/// The context ladder's cheapest rung (0057): at this share of the window,
/// old tool results are cleared to stubs *before* a digest is paid for. Same
/// number as [`SPECULATE_TRIGGER`] on purpose — clearing is checked first, so
/// a session that can reclaim room for free never fires the summarize at all.
const CLEAR_TRIGGER: f64 = 0.6;
/// Wall-clock bound on waiting for a speculative digest at the fold. The task
/// has had whole samples to run in, so a digest that still isn't ready is a
/// stalled provider call, not a slow one — the inline summarize is then the
/// faster path *and* the interruptible one.
/// INVARIANT: no await in the turn path is unbounded or un-cancellable.
/// Enforced by `the_speculation_bound_abandons_a_stalled_digest` (the bound),
/// `hung_speculation_falls_back_to_the_inline_summarize` (end to end), and
/// `interrupt_lands_during_the_speculative_summarize` (the cancel race).
const SPECULATION_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// What `tool_done` reports: lines and bytes of the result the model receives,
/// after the output cap and any PostToolUse rewrite. Not the raw process
/// output — `tool_progress` counts that (0061 decision 2).
fn result_counts(content: &str) -> (u64, u64) {
    let lines = if content.is_empty() {
        0
    } else {
        content.lines().count() as u64
    };
    (lines, content.len() as u64)
}

/// Whether a projection must fold before it can be sampled. Two independent
/// pressures: tokens, and the image bytes the token estimate deliberately
/// under-charges at a flat 1600 each. Pure so both are testable without a
/// session behind them.
///
/// INVARIANT: this returns `true` whenever image bytes cross
/// `IMAGE_B64_BUDGET`, regardless of the token estimate. Enforced by
/// `image_bytes_past_the_budget_force_a_fold_at_a_trivial_token_estimate`.
/// Termination is NOT guaranteed here: a fold can hand back a tail still
/// over budget (`compaction::plan`'s minimal-tail fallback); the real
/// backstop against looping is `MAX_COMPACT_STREAK` in `crate::actor`.
fn must_compact(estimate: u64, window: u64, image_bytes: usize) -> bool {
    estimate > (window as f64 * COMPACT_TRIGGER) as u64
        || image_bytes > hotl_types::IMAGE_B64_BUDGET
}

/// Whether the speculative digest should fire early (M2): tokens past
/// [`SPECULATE_TRIGGER`], or image bytes past the same trigger ratio applied
/// to [`hotl_types::IMAGE_B64_BUDGET`] (0.6 / 0.8 = 0.75 of the budget) —
/// mirrors `must_compact`'s two pressures so byte-heavy sessions get the same
/// speculative head start token-heavy ones do. Pure for the same reason
/// `must_compact` is.
///
/// INVARIANT: fires strictly before `must_compact` on the byte axis, same as
/// it already does on the token axis (`SPECULATE_TRIGGER < COMPACT_TRIGGER`):
/// 0.75 * IMAGE_B64_BUDGET < IMAGE_B64_BUDGET. Enforced by
/// `image_bytes_past_the_speculate_threshold_fire_early_at_a_trivial_token_estimate`.
fn should_speculate(estimate: u64, window: u64, image_bytes: usize) -> bool {
    estimate > (window as f64 * SPECULATE_TRIGGER) as u64
        || image_bytes as f64
            > hotl_types::IMAGE_B64_BUDGET as f64 * (SPECULATE_TRIGGER / COMPACT_TRIGGER)
}

/// Shared per-prompt budget for "intercept the end-turn, inject a reminder,
/// continue" gates (index E4): the TodoGate and the `Stop` hook veto
/// (`Turn::consult_stop`) both draw from this same counter (see
/// `Turn::turn_extensions`) rather than each having its own, so composing
/// gates can't multiply worst-case turn extensions — a turn is extended at
/// most `TURN_EXTENSION_MAX` times total, ever, regardless of which gate(s)
/// fired on any given pass. Capped above any single gate's own bound — it's
/// the *combined* ceiling.
///
/// The budget is per **prompt**, not per `drive()` call: it rides
/// [`crate::TurnContinuation`], so a compaction mid-turn no longer refills it
/// (before T2-2 that claim was false — every fold reset the counter).
/// INVARIANT: a turn is extended at most this many times per prompt, folds
/// included. Enforced by
/// `an_always_block_stop_hook_composed_with_the_todo_gate_never_exceeds_the_combined_cap`
/// (the combined cap) and `max_turns_is_enforced_across_a_compaction` (that
/// per-turn counters survive a fold).
///
/// 8 is Claude Code's Stop-hook block cap, owner-matched 2026-09-03 (0048
/// OD2); it was 3. `TODO_GATE_MAX` keeps its own bound inside this budget.
const TURN_EXTENSION_MAX: u32 = 8;
/// The TodoGate's own bound within the shared budget (01 §agent-loop's
/// `max_fires_per_prompt`).
/// INVARIANT: the gate never blocks an unattended (`Auto`/`DontAsk`) run beyond
/// this — a gate that can wedge one is a bug. Enforced by
/// `the_gate_fires_at_most_twice_then_lets_the_turn_end`.
const TODO_GATE_MAX: u32 = 2;
/// Truncation-recovery budget, separate from `TURN_EXTENSION_MAX` — that
/// budget's invariant is "end-turn intercept gates", and truncation recovery
/// must not starve the TodoGate (or vice versa).
const MAX_TOKENS_CONTINUE_MAX: u32 = 3;

const CUT_OFF_CALL_TEXT: &str = "Not executed: this call's arguments were cut off before they \
were complete, so nothing was run. Send the call again in full. If the content is long, split \
it into several smaller calls.";

const AFTER_CUT_OFF_CALL_TEXT: &str = "Not executed (an earlier call in this reply was cut off).";

const UNMATCHED_CUT_OFF_CALL_TEXT: &str = "Not executed (a call in this reply was cut off).";

/// Mid-stream re-samples one sample may spend (0050 T3). Deliberately far
/// short of the provider's pre-stream `MAX_ATTEMPTS`: a stream that dies
/// after producing bytes has already cost the output tokens it emitted, and
/// a wedged provider should surface as an error the human can see rather
/// than as a turn that quietly re-bills itself five times.
pub const STREAM_RETRY_MAX: u32 = 2;

/// Floor between two `ToolInputProgress` frames of one call (0062 T3).
const TOOL_INPUT_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// One turn's delegation record: every sub-agent's touched paths, so the
/// duplicates can be counted at the end rather than guessed at per call.
#[derive(Default)]
struct DelegationTally {
    runs: u32,
    /// One entry per child, in call order.
    files: Vec<Vec<String>>,
    false_completions: u32,
    /// The children's summed bill (0072 D11).
    usage: TokenUsage,
    tool_calls: u64,
}

impl DelegationTally {
    fn fold(&mut self, facts: &hotl_tools::DelegationFacts) {
        self.runs += 1;
        self.files.push(facts.files_touched.clone());
        self.false_completions += u32::from(facts.false_completion);
        self.usage += facts.usage;
        self.tool_calls += facts.tool_calls;
    }

    /// Paths more than one child touched. Counted per distinct path, not per
    /// collision: two siblings on one file is one duplicated path.
    fn duplicate_paths(&self) -> u32 {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut dup: HashSet<&str> = HashSet::new();
        for child in &self.files {
            for path in child.iter().collect::<HashSet<_>>() {
                if !seen.insert(path) {
                    dup.insert(path);
                }
            }
        }
        dup.len() as u32
    }
}

pub(crate) async fn run(
    shared: Arc<SharedDeps>,
    cmd_tx: mpsc::Sender<SessionCmd>,
    events: mpsc::Sender<EngineEvent>,
    cancel: CancellationToken,
    cont: crate::TurnContinuation,
    admission: Option<crate::Admission>,
) {
    let mut turn = Turn::new(shared, cmd_tx.clone(), events, cancel, cont);
    if let Some(admission) = admission {
        turn.admit(admission).await;
    }
    let end = turn.drive().await;
    turn.settle_leftovers().await;
    // Barrier (c) (commit-protocol.md §Pipelined commits): "a turn does not
    // finish while it still holds an unresolved claim on the log." Every exit
    // path from `drive` passes through here, cancellation and panic-free
    // errors included.
    let end = seal_end(end, turn.pipeline.drain().await);
    let usage = turn.usage;
    let mispredictions = turn.counters.mispredictions;
    let tools_ran = turn.counters.tools_ran;
    let unrecoverable = turn.unrecoverable;
    // Flush the ledger (§S1) on the existing event channel — never the
    // canon log — before telling the actor the turn is over.
    let report = turn.ledger.summary(crate::ledger::max_rss_bytes());
    turn.emit(EngineEvent::LedgerReport(report)).await;
    // Silent for a turn that delegated nothing: a row of zeros is not news.
    if turn.delegation.runs > 0 {
        turn.emit(EngineEvent::Delegation {
            subagent_runs: turn.delegation.runs,
            duplicate_work_paths: turn.delegation.duplicate_paths(),
            false_completions: turn.delegation.false_completions,
            usage: turn.delegation.usage,
            tool_calls: turn.delegation.tool_calls,
        })
        .await;
    }
    let _ = cmd_tx
        .send(SessionCmd::TurnFinished {
            end,
            usage,
            mispredictions,
            tools_ran,
            unrecoverable,
        })
        .await;
}

/// Reconcile a turn's end with what barrier (c) found. A commit that failed
/// after the turn thought it was finished invalidates the end reason: the log
/// does not contain what that reason names, which is the same rule
/// [`Turn::handle_doom_loop`] already applies inline ("a `DoomLoop` outcome
/// would name a batch the log will never carry"). Two ends survive: one that
/// is already an error — keep the first cause — and a cancellation, because
/// Cancelled ≠ Failed. A `Compact`/`Clear` end needs no override: the fold or
/// the clear runs against the sealed log next and fails there, with its own
/// message.
fn seal_end(end: TurnEnd, commit: Commit) -> TurnEnd {
    if commit.ok() {
        return end;
    }
    match end {
        TurnEnd::Outcome(Outcome::Cancelled) => TurnEnd::Outcome(Outcome::Cancelled),
        TurnEnd::Outcome(Outcome::Error { message }) => {
            TurnEnd::Outcome(Outcome::Error { message })
        }
        TurnEnd::Outcome(_) => TurnEnd::Outcome(commit.outcome()),
        ladder @ (TurnEnd::Compact { .. } | TurnEnd::Clear { .. }) => ladder,
    }
}

/// One gated call: ready to execute with its (possibly hook-rewritten or
/// human-edited) input, or already answered without running.
enum Gate {
    Ready {
        input: Value,
        summary: String,
        /// The plan-0022 per-command credential-read grant, if the human gave
        /// it. `execute` scopes it around the single `Tool::run` future, which
        /// is what makes "per command" structural rather than a convention.
        secret_reads: bool,
        /// The plan-0026 shown-hosts registration for this call. Held until
        /// `execute` finishes, so the egress ask can tell "the human saw this
        /// host" from "something reached out on its own". Dropped with the
        /// gate on every path, including denials and panics.
        shown: Option<hotl_tools::net::ShownHostsGuard>,
    },
    /// Answered without running. `chargeable` is false for outcomes the model
    /// cannot fix by trying again — a human denial, a hook block, an
    /// interrupted turn — so they never draw down the retry budget and never
    /// get the last-chance `<system-hint>` that contradicts the message (T3-1).
    Resolved {
        outcome: ToolOutcome,
        chargeable: bool,
    },
}

enum ShellCheck {
    Pass,
    Refused(String),
    Stopped,
}

/// What [`Turn::approve_input`] produces: the reply, plus whether a *human*
/// produced it.
///
/// The second field exists because `Verdict::Auto` and `Verdict::Ask` both
/// yield `AskReply::Allow`, and plan 0026's shown-hosts rule turns on the
/// difference. Reported, never inferred: anything that reconstructs "was there
/// a human?" downstream — checking the mode, checking whether an event was
/// emitted — is the bug that turns every allow-rule into a standing egress
/// grant (0026 watch-out 11).
struct Approval {
    reply: AskReply,
    by_human: bool,
}

impl Approval {
    /// A rule answered. An allow-rule is not a human and must never count as
    /// one.
    fn by_rule(reply: AskReply) -> Self {
        Self {
            reply,
            by_human: false,
        }
    }
}

enum AskCall<'a> {
    Tool(&'a ToolUse, &'a Value),
    Loop,
}

/// What [`Turn::execute`] produces: the result, plus whether it counts against
/// the per-tool failure budget.
struct Executed {
    outcome: ToolOutcome,
    chargeable: bool,
    expect: Option<crate::expect::Miss>,
}

struct TurnStopped;

/// Unresolved commit tickets a turn may hold before it must wait on the
/// oldest (commit-protocol.md §Pipelined commits). Counted in **tickets**,
/// not entries: a proposal yields exactly one ticket today, and a `Group`
/// will yield one for several entries (S2c) without changing this number.
///
/// The bound does two jobs — backpressure, and capping how wrong a turn can
/// be about durability: a sealed log is detected within at most this many
/// commits, not at turn end. That is why it is small and fixed rather than
/// tuned.
const ACK_WINDOW: usize = 16;

/// Why a proposal did or didn't land. `propose` returned a bare `bool`, and both
/// failure modes rendered as "session log is sealed" — so an ordinary shutdown
/// was reported to the user as log corruption (T3-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Commit {
    Committed,
    /// The actor refused the append: the log is sealed.
    Sealed,
    /// A compaction or branch move superseded this turn while its commits
    /// were in flight (commit-protocol.md §conflict table, Abort). The bytes
    /// already forwarded are canon; the turn's claim on them is not.
    Aborted,
    /// A pipelined proposal's ticket reached a caller that does not wait on
    /// tickets, so nothing ever confirmed the commit. An internal routing
    /// bug, not a disk one — and never reported as success, because "an
    /// unwaited commit" and "a durable commit" are exactly what
    /// fsync-before-ack keeps apart.
    Unconfirmed,
    /// `PreparedPayload::rules_epoch` predated the actor's current rules
    /// (commit-protocol.md §Proposal payloads' guard) and the one retry in
    /// `Turn::propose` also came back stale — vanishingly unlikely (the
    /// epoch only ever advances, and the retry reads it fresh), surfaced as
    /// a failure rather than looping.
    StaleEpoch,
    /// The actor is gone (channel closed / reply dropped): normal shutdown.
    Gone,
    BuildFailed,
}

impl Commit {
    /// The actor's reply, `None` if it never answered. A `Ticket` is not a
    /// commit yet — it is settled at a barrier, by
    /// [`TicketPipeline::resolve_oldest`] — so it must never reach here, and
    /// the arm below is a guard rather than a translation.
    fn from_reply(reply: Option<crate::ProposeReply>) -> Self {
        match reply {
            Some(crate::ProposeReply::Committed) => Commit::Committed,
            Some(crate::ProposeReply::Sealed) => Commit::Sealed,
            Some(crate::ProposeReply::StaleEpoch) => Commit::StaleEpoch,
            Some(crate::ProposeReply::Ticket(_)) => {
                // Dropping the ticket here would report an unwaited commit as
                // durable — the one thing fsync-before-ack forbids. Loud in
                // tests, safe in release.
                debug_assert!(
                    false,
                    "a ticket is not a commit: a Pipelined reply must go through TicketPipeline"
                );
                Commit::Unconfirmed
            }
            None => Commit::Gone,
        }
    }

    fn from_prepare_error(e: PrepareError) -> Self {
        match e {
            PrepareError::Serialize => Commit::BuildFailed,
            PrepareError::Offload => Commit::Gone,
        }
    }

    fn ok(self) -> bool {
        matches!(self, Commit::Committed)
    }

    /// Keep the first failure: a barrier reports why the *oldest* thing that
    /// went wrong went wrong, not the last.
    fn and(self, next: Commit) -> Commit {
        if self.ok() {
            next
        } else {
            self
        }
    }

    /// How a turn ends when a barrier reports this. **Cancelled ≠ Failed**:
    /// an abort is a clean supersession by a compaction or branch move, and
    /// nothing in the UI may report it as a failure.
    fn outcome(self) -> Outcome {
        match self {
            Commit::Aborted => Outcome::Cancelled,
            other => Outcome::Error {
                message: other.message().into(),
            },
        }
    }

    /// Every failure string is a prompt: it tells the reader what to do next.
    fn message(self) -> &'static str {
        match self {
            Commit::Committed => "committed",
            Commit::Aborted => "the turn was superseded and will be restarted",
            Commit::Unconfirmed => {
                "an internal error left a commit unconfirmed — nothing can be trusted \
                 as recorded; start a new session to keep working"
            }
            Commit::Sealed => {
                "the session log is sealed — nothing further can be recorded; \
                 start a new session to keep working"
            }
            Commit::StaleEpoch => {
                "the masking rules changed twice while committing this entry; \
                 start a new session to keep working"
            }
            Commit::Gone => "the session is shutting down",
            Commit::BuildFailed => "could not save this step (internal error)",
        }
    }
}

/// Payloads at or above this size (by [`payload_size_estimate`], checked
/// BEFORE any work runs) have both serialization and masking moved onto
/// `tokio::task::spawn_blocking` (commit-protocol.md §Proposal payloads;
/// speed-architecture design's "CpuPool past the 1ms threshold", Rule 0 —
/// the workspace has no CpuPool, so `spawn_blocking` is the sanctioned
/// stand-in). Both steps, not just masking: for the spec's own worst case
/// (ten tool results at ~19K tokens each, ~570KB), `serde_json::to_string`
/// alone is ms-scale and blocking the turn task's async executor for it
/// defeats half the point of offloading — T3-16 names masking's
/// O(pairs × len) cost, but that was never a claim that serialization is
/// free at this size, only that it's *cheaper than masking*, which still
/// leaves it too expensive to run inline unblocked past this threshold.
const PREPARE_OFFLOAD_BYTES: usize = 256 * 1024;

/// Cheap, allocation-free lower-bound estimate of `payload`'s eventual
/// serialized size — used only to decide whether `prepare_entry` offloads
/// onto `spawn_blocking`, never to size anything durable. Deliberately not a
/// full `serde_json::to_string` call: that IS the cost the offload decision
/// has to be made *before* paying, so the estimate must be cheaper than the
/// thing it estimates. An under-estimate is safe — the worst case is a large
/// payload staying inline, which is correct, just not optimally fast; the
/// only kind that can realistically cross the 256KiB threshold is `Item`
/// (a tool result or a long assistant/user message), so every other kind
/// estimates at 0 and always takes the inline path.
fn payload_size_estimate(payload: &EntryPayload) -> usize {
    match payload {
        EntryPayload::Item { item } => item_size_estimate(item),
        _ => 0,
    }
}

fn item_size_estimate(item: &Item) -> usize {
    match item {
        Item::User { text, .. } | Item::System { text } => text.len(),
        Item::ToolResults { results } => results.iter().map(|r| r.content.len()).sum(),
        Item::Assistant { blocks, .. } => blocks.iter().map(value_size_estimate).sum(),
        Item::Unknown => 0,
    }
}

/// Sum of string byte lengths in a `serde_json::Value` tree — an
/// under-estimate of its eventual JSON size (it ignores structural
/// punctuation, key names, and escaping expansion), which is exactly the
/// safe direction for [`payload_size_estimate`]'s purpose.
fn value_size_estimate(value: &Value) -> usize {
    match value {
        Value::String(s) => s.len(),
        Value::Array(items) => items.iter().map(value_size_estimate).sum(),
        Value::Object(map) => map.values().map(value_size_estimate).sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

#[derive(Debug)]
pub(crate) enum PrepareError {
    Serialize,
    /// The `spawn_blocking` task preparing a large payload panicked or was
    /// aborted (a runtime shutting down mid-proposal) — unlike `Serialize`,
    /// this CAN legitimately happen on a real shutdown race, so it is never
    /// asserted against.
    Offload,
}

impl From<serde_json::Error> for PrepareError {
    fn from(_: serde_json::Error) -> Self {
        PrepareError::Serialize
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Proposed {
    Item(Arc<Item>),
    Other(EntryPayload),
}

impl From<EntryPayload> for Proposed {
    fn from(payload: EntryPayload) -> Self {
        match payload {
            EntryPayload::Item { item } => Proposed::Item(Arc::new(item)),
            other => Proposed::Other(other),
        }
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ItemPayloadRef<'a> {
    Item { item: &'a Item },
}

impl Proposed {
    pub(crate) fn item(item: Item) -> Self {
        Proposed::Item(Arc::new(item))
    }

    fn size_estimate(&self) -> usize {
        match self {
            Proposed::Item(item) => item_size_estimate(item),
            Proposed::Other(payload) => payload_size_estimate(payload),
        }
    }

    fn kind(&self) -> hotl_store::EntryKind {
        match self {
            Proposed::Item(_) => hotl_store::EntryKind::Item,
            Proposed::Other(payload) => hotl_store::EntryKind::from(payload),
        }
    }

    fn serialize(&self) -> serde_json::Result<String> {
        match self {
            Proposed::Item(item) => serde_json::to_string(&ItemPayloadRef::Item { item }),
            Proposed::Other(payload) => hotl_store::serialize_payload(payload),
        }
    }

    fn shared_item(&self) -> Option<Arc<Item>> {
        match self {
            Proposed::Item(item) => Some(Arc::clone(item)),
            Proposed::Other(_) => None,
        }
    }
}

pub(crate) trait Proposable {
    fn proposed(&self) -> std::borrow::Cow<'_, Proposed>;
}

impl Proposable for Proposed {
    fn proposed(&self) -> std::borrow::Cow<'_, Proposed> {
        std::borrow::Cow::Borrowed(self)
    }
}

impl Proposable for EntryPayload {
    fn proposed(&self) -> std::borrow::Cow<'_, Proposed> {
        std::borrow::Cow::Owned(Proposed::from(self.clone()))
    }
}

/// Build one entry's `PreparedPayload` — the turn-side half of
/// commit-protocol.md §Proposal payloads. A free function (not `&Turn`), so
/// it is directly unit-testable (masking correctness, the epoch stamp, the
/// offload threshold) without spinning up a session.
pub(crate) async fn prepare_entry(
    payload: &(impl Proposable + ?Sized),
    masker: &Arc<hotl_store::Masker>,
    rules_epoch: u32,
) -> Result<crate::PreparedEntry, PrepareError> {
    let proposed = payload.proposed();
    let item = proposed.shared_item();
    let kind = proposed.kind();
    let bytes = if proposed.size_estimate() >= PREPARE_OFFLOAD_BYTES {
        let masker = Arc::clone(masker);
        let owned = proposed.into_owned();
        tokio::task::spawn_blocking(move || -> Result<hotl_store::MaskedBytes, PrepareError> {
            let json = owned.serialize()?;
            Ok(hotl_store::mask_json(&masker, json))
        })
        .await
        .map_err(|_| PrepareError::Offload)??
    } else {
        let json = proposed.serialize()?;
        hotl_store::mask_json(masker, json)
    };
    Ok(crate::PreparedEntry::shared(
        hotl_store::PreparedPayload::new(bytes, kind, rules_epoch),
        item,
    ))
}

/// Chunk a batch for execution: contiguous runs of parallel-safe calls form
/// one chunk (they may overlap); every other call is its own single-entry
/// chunk, keeping strict source order around anything mutating or unknown.
fn parallel_chunks<'a>(uses: &'a [ToolUse], registry: &hotl_tools::Registry) -> Vec<&'a [ToolUse]> {
    let safe = |tu: &ToolUse| registry.get(&tu.name).is_some_and(|t| t.parallel_safe());
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < uses.len() {
        let mut end = start + 1;
        if safe(&uses[start]) {
            while end < uses.len() && safe(&uses[end]) {
                end += 1;
            }
        }
        chunks.push(&uses[start..end]);
        start = end;
    }
    chunks
}

/// Fire the compaction summarize against the current snapshot in the
/// background. The plan is fixed now; items appended later simply extend the
/// verbatim tail the fold keeps. `None` when there is nothing to fold yet.
fn spawn_speculation(
    shared: &Arc<SharedDeps>,
    snapshot: &Arc<Vec<Arc<Item>>>,
    cancel: &CancellationToken,
) -> Option<SpecTask> {
    let tail_budget =
        (shared.active().profile.context_window as f64 * crate::actor::TAIL_RATIO) as u64;
    let plan = hotl_context::compaction::plan(snapshot, tail_budget, hotl_types::IMAGE_B64_BUDGET)?;
    let shared = Arc::clone(shared);
    let snapshot = Arc::clone(snapshot);
    let cancel = cancel.clone();
    let billed = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let task_billed = Arc::clone(&billed);
    let handle = tokio::spawn(async move {
        let folded = &snapshot[plan.prefix_end..plan.kept_from];
        // A cancelled turn stops paying for a digest nobody will fold.
        let (text, usage) = tokio::select! {
            biased;
            _ = cancel.cancelled() => (None, hotl_types::TokenUsage::default()),
            summarized = crate::actor::summarize(&shared, folded, None, None, &task_billed) => summarized,
        };
        Some(crate::SpecDigest {
            prefix_end: plan.prefix_end,
            kept_from: plan.kept_from,
            text: text?,
            usage,
        })
    });
    Some(SpecTask { handle, billed })
}

struct SpecTask {
    handle: tokio::task::JoinHandle<Option<crate::SpecDigest>>,
    billed: Arc<std::sync::Mutex<TokenUsage>>,
}

impl SpecTask {
    fn billed(&self) -> TokenUsage {
        *self
            .billed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Race a speculative digest against the turn's cancellation and a wall-clock
/// bound, aborting the task on either. Abandoning the digest is a handled path
/// — `actor::compact` falls back to the inline summarize — so this never waits
/// on a stalled provider call. Split out from [`Turn::take_speculation`] so the
/// race is unit-testable without a session behind it.
async fn await_speculation(
    handle: tokio::task::JoinHandle<Option<crate::SpecDigest>>,
    cancel: &CancellationToken,
    wait: std::time::Duration,
) -> Option<crate::SpecDigest> {
    // Cloned out first: `handle` itself moves into the select arm below.
    let abort = handle.abort_handle();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => { abort.abort(); None }
        _ = tokio::time::sleep(wait) => { abort.abort(); None }
        digest = handle => digest.ok().flatten(),
    }
}

/// The turn's bounded window of unresolved commit tickets
/// (commit-protocol.md §Pipelined commits). A turn pushes a ticket and goes
/// back to work; the three hard barriers — before a tool batch, before the
/// sample-boundary snapshot refresh, and at turn end — drain it whole.
///
/// INVARIANT: the window never exceeds [`ACK_WINDOW`] tickets, and a turn
/// never finishes holding one. Enforced by
/// `the_ticket_window_waits_on_the_oldest_before_it_overflows` and barrier
/// (c) in [`run`].
#[derive(Default)]
struct TicketPipeline {
    tickets: VecDeque<crate::CommitTicket>,
    /// `(id, seq)` of the newest ticket this turn submitted — the identity
    /// and commit order the actor assigned **eagerly**, before the write.
    /// `id` is the `expected_leaf` an optimistic dispatch is adopted
    /// against; `seq` is the `my_ack_seq` the refresh waits for. Kept after
    /// a drain empties `tickets`: the refresh runs *after* barrier (b), so
    /// the numbers have to outlive the tickets that carried them.
    last: Option<(String, u64)>,
}

impl TicketPipeline {
    fn is_empty(&self) -> bool {
        self.tickets.is_empty()
    }

    fn len(&self) -> usize {
        self.tickets.len()
    }

    /// The `seq` the sample-boundary refresh waits for, or `None` when this
    /// turn has committed nothing yet.
    fn ack_seq(&self) -> Option<u64> {
        self.last.as_ref().map(|(_, seq)| *seq)
    }

    /// The id of this turn's newest committed unit — an optimistic
    /// dispatch's `expected_leaf`.
    fn leaf(&self) -> Option<&str> {
        self.last.as_ref().map(|(id, _)| id.as_str())
    }

    /// Push a ticket, waiting on the oldest first once the window is full —
    /// the backpressure half of the bound.
    async fn submit(&mut self, ticket: crate::CommitTicket) -> Commit {
        let mut commit = Commit::Committed;
        while self.len() >= ACK_WINDOW {
            commit = commit.and(self.resolve_oldest().await);
        }
        self.last = Some((ticket.id.clone(), ticket.seq));
        self.tickets.push_back(ticket);
        commit
    }

    /// A barrier: resolve every outstanding ticket, oldest first, and report
    /// the first failure.
    async fn drain(&mut self) -> Commit {
        let mut commit = Commit::Committed;
        while !self.tickets.is_empty() {
            commit = commit.and(self.resolve_oldest().await);
        }
        commit
    }

    async fn resolve_oldest(&mut self) -> Commit {
        let Some(ticket) = self.tickets.pop_front() else {
            return Commit::Committed;
        };
        match ticket.ack.await {
            Ok(Ok(_)) => Commit::Committed,
            Ok(Err(crate::CommitFailed::LogSealed)) => Commit::Sealed,
            Ok(Err(crate::CommitFailed::Aborted)) => Commit::Aborted,
            // The actor dropped the ticket: an ordinary shutdown, never log
            // corruption (T3-5).
            Err(_) => Commit::Gone,
        }
    }
}

/// A next-sample request built and **sent before the boundary group it
/// follows is durable** (commit-protocol.md §Causal groups (b)). The stream
/// is held un-adopted: its events are buffered here and never forwarded, so
/// nothing it produces can reach the transcript, the projection or the event
/// channel until the refresh proves the leaf. A mispredict drops this whole
/// value — which is the cancellation: the buffer dies with it (ephemeral by
/// §Commit granularity, deltas that never reached a `BlockEnd` proposal) and
/// the stream itself is closed.
struct Speculation {
    /// Id of the last entry of the turn's own committed group. The ticket
    /// carried it eagerly, at issue — which is exactly what buys the early
    /// build, and exactly what does NOT buy the adoption (§Causal groups:
    /// "Knowing the id early buys the speculative build, never the
    /// adoption").
    expected_leaf: String,
    stream: SyncStream,
    /// Events pulled while the boundary group was still committing — the
    /// overlap this whole mechanism exists for.
    buffered: Vec<Result<StreamEvent, ProviderError>>,
    /// Set once a terminal event (`Completed`, an error, or end-of-stream)
    /// has been buffered: there is nothing further to overlap.
    terminal: bool,
}

/// A provider stream parked in a `Turn` field.
///
/// `BoxStream` is `Send` but not `Sync`, and a `Turn` must stay `Sync`: the
/// spawned turn future holds `&self` across awaits in several places
/// (`emit`, `gate`, `execute`), and `tokio::spawn` needs that future `Send`.
/// The mutex is never contended — every access goes through `&mut self` —
/// so it is only ever taken by `get_mut`/`into_inner`, which cannot block.
struct SyncStream(std::sync::Mutex<BoxStream<'static, Result<StreamEvent, ProviderError>>>);

impl SyncStream {
    fn new(stream: BoxStream<'static, Result<StreamEvent, ProviderError>>) -> Self {
        Self(std::sync::Mutex::new(stream))
    }

    fn get_mut(&mut self) -> &mut BoxStream<'static, Result<StreamEvent, ProviderError>> {
        self.0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn into_inner(self) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        self.0
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Speculation {
    /// Pull events into the buffer until the stream reaches its terminal
    /// event. Cancel-safe: each event is buffered the moment it arrives, so
    /// dropping this future (the refresh finished first, or the provider
    /// stalled) keeps everything already pulled and leaves the rest in the
    /// stream.
    async fn fill(&mut self) {
        while !self.terminal {
            match self.stream.get_mut().next().await {
                Some(event) => {
                    self.terminal = matches!(event, Ok(StreamEvent::Completed { .. }) | Err(_));
                    self.buffered.push(event);
                }
                None => self.terminal = true,
            }
        }
    }

    /// Adopt: the buffered prefix, then the rest of the same stream. The
    /// consumer drives this to end-of-stream exactly as it would a fresh
    /// one. The request itself is not carried out — it was handed to the
    /// provider at dispatch and nothing downstream reads it again.
    fn adopt(self) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        Box::pin(futures_util::stream::iter(self.buffered).chain(self.stream.into_inner()))
    }

    fn reported(&mut self) -> Option<TokenUsage> {
        use futures_util::FutureExt;
        while !self.terminal {
            match self.stream.get_mut().next().now_or_never() {
                Some(Some(event)) => {
                    self.terminal = matches!(event, Ok(StreamEvent::Completed { .. }) | Err(_));
                    self.buffered.push(event);
                }
                Some(None) => self.terminal = true,
                None => break,
            }
        }
        self.buffered.iter().rev().find_map(|event| match event {
            Ok(StreamEvent::Completed { usage, .. } | StreamEvent::UsageSoFar { usage }) => {
                Some(*usage)
            }
            _ => None,
        })
    }
}

/// A sample's terminal result, or why it couldn't produce one.
enum SampleEnd {
    Completed {
        stop: StopReason,
        blocks: Vec<Value>,
        cut_off: Vec<String>,
    },
    Cancelled,
    /// Availability-class failure: eligible for a model fallback.
    Unavailable(String),
    /// The next request won't fit (threshold or provider overflow): the turn
    /// ends and the actor compacts, then respawns a continuation.
    ContextFull,
    /// Old tool results can be cleared to stubs: the turn ends, the actor
    /// re-points the projection and respawns the continuation — the same
    /// shape as `ContextFull`, one rung cheaper.
    Clear {
        ids: Vec<String>,
    },
    /// The stream died after producing bytes but before sealing anything
    /// irreversible. Handled entirely inside [`Turn::sample`] — `drive` never
    /// sees it.
    Interrupted {
        attempt: u32,
        delay: std::time::Duration,
        reason: String,
        /// The status behind it, when there was one (0061 T15).
        status: Option<u16>,
        /// The dead attempt's request id, when the provider sent one.
        request_id: Option<String>,
        discarded_partial: bool,
    },
    Fatal(String),
    /// A session budget refused this sample before it was sent (0059 T5).
    BudgetExhausted {
        kind: String,
        used: f64,
        cap: f64,
    },
}

struct Turn {
    shared: Arc<SharedDeps>,
    cmd_tx: mpsc::Sender<SessionCmd>,
    events: mpsc::Sender<EngineEvent>,
    cancel: CancellationToken,
    /// The model, provider and profile this turn runs on, taken once at
    /// `new` (0067): a `/model` switch never reaches a running turn.
    active: Arc<crate::actor::ActiveModel>,
    models: Vec<String>,
    counters: crate::PromptCounters,
    usage: TokenUsage,
    /// (provider-reported tokens, projection length) at the last completed
    /// sample — the anchor for context estimates (A12b).
    anchor: Option<(u64, usize)>,
    samples: u32,
    /// Subdir hints already injected (per turn) + the latest snapshot for
    /// cross-turn dedup against the projection.
    injected_hints: HashSet<String>,
    last_snapshot: Option<crate::actor::Snapshot>,
    /// The request the provider last saw and when it left (0073 D1): the
    /// keep-alive re-sends exactly this, never a rebuild.
    last_request: Option<SamplingRequest>,
    last_dispatched: Option<tokio::time::Instant>,
    /// The last sample's own usage, not the turn's total: what the next
    /// sample would rewrite if the cache went cold.
    last_usage: TokenUsage,
    /// In-flight speculative compaction digest: fired once the estimate
    /// crosses [`SPECULATE_TRIGGER`], consumed when the turn ends in
    /// `Compact`, aborted otherwise.
    speculation: Option<SpecTask>,
    /// What this turn delegated (0058 T2). Not carried across a compaction
    /// respawn: each `Turn` task emits its own frame when it ends, exactly
    /// like the ledger beside it.
    delegation: DelegationTally,
    /// A spiral this batch tripped, read once the batch's results are
    /// committed — the same shape as `budget_blown`.
    denial_spiral: Option<(u32, u32)>,
    /// The turn's error, if it has one, is the owner's to fix (0051 G6).
    /// Set where the `ProviderError` is still typed; never carried across a
    /// fold, because a continuation has not failed yet.
    unrecoverable: bool,
    /// Loop-overhead instrument (§S1) — one per `Turn`, flushed once as an
    /// `EngineEvent::LedgerReport` when [`run`] returns.
    ledger: crate::ledger::LoopLedger,
    /// Commit tickets this turn is still carrying (§Pipelined commits).
    /// Deliberately NOT carried across a compaction respawn: barrier (c)
    /// empties it before the turn reports, so a continuation starts clean.
    pipeline: TicketPipeline,
    /// The read side of the actor's published head (§Read invariant): the
    /// sample-boundary refresh, and the only thing this turn ever reads.
    head: tokio::sync::watch::Receiver<Arc<crate::actor::ProjectionHead>>,
    /// The un-adopted next sample, when this turn dispatched one
    /// optimistically at the last boundary (§Causal groups (b)).
    speculative: Option<Speculation>,
    /// Items this turn committed since `last_snapshot` was granted, in
    /// commit order — the tail a speculative build predicts the next head
    /// will carry. Under leaf equality that prediction is exact, which is
    /// what makes the adopted request byte-identical to the sequential
    /// rebuild.
    projected_tail: Vec<Arc<Item>>,
    usage_so_far: Option<TokenUsage>,
}

impl Drop for Turn {
    /// A speculation the fold never consumed has nothing to serve — stop it on
    /// *every* exit path, including an unwind (a panicked turn would otherwise
    /// leak a live provider call, T1-5).
    /// INVARIANT: no speculation outlives its turn. Enforced by
    /// `interrupt_lands_during_the_speculative_summarize` on the cancel path;
    /// structural on the unwind path.
    fn drop(&mut self) {
        if let Some(task) = self.speculation.take() {
            task.handle.abort();
        }
    }
}

impl Turn {
    fn new(
        shared: Arc<SharedDeps>,
        cmd_tx: mpsc::Sender<SessionCmd>,
        events: mpsc::Sender<EngineEvent>,
        cancel: CancellationToken,
        cont: crate::TurnContinuation,
    ) -> Self {
        // The turn pins the model it starts on (0067): `models` is rebuilt
        // from the active model — only the *index* carries. The fallback
        // chain is the startup dialect's; a cross-dialect switch drops it.
        let active = shared.active();
        let mut models = vec![active.model.clone()];
        if !active.dialect_changed {
            models.extend(shared.config.fallback_models.iter().cloned());
        }
        let head = shared.head();
        let mut counters = cont.counters;
        counters
            .started_ms
            .get_or_insert_with(|| shared.clock.now_ms());
        counters.model_idx = counters.model_idx.min(models.len() - 1);
        // A continuation starts a fresh progress count: the value it
        // inherited was already read by `try_compact`, and re-carrying it
        // would let one productive stretch excuse every later fold.
        counters.samples_since_compact = 0;
        Self {
            shared,
            active,
            cmd_tx,
            events,
            cancel,
            models,
            counters,
            usage: TokenUsage::default(),
            // `anchor`/`injected_hints`/`last_snapshot` deliberately do NOT
            // carry: the fold rewrites the projection, so a stale anchor would
            // mis-slice it and a hint whose item was just folded away *should*
            // be re-injected. Not carrying the anchor costs nothing: the
            // pre-anchor fallback is the projection's O(1) running sum.
            anchor: None,
            samples: 0,
            injected_hints: HashSet::new(),
            last_snapshot: None,
            last_request: None,
            last_dispatched: None,
            last_usage: TokenUsage::default(),
            speculation: None,
            denial_spiral: None,
            unrecoverable: false,
            // Deliberately NOT carried across a compaction respawn: each
            // `Turn` task flushes its own report when it ends (see `run`).
            ledger: crate::ledger::LoopLedger::new(),
            pipeline: TicketPipeline::default(),
            delegation: DelegationTally::default(),
            head,
            speculative: None,
            projected_tail: Vec::new(),
            usage_so_far: None,
        }
    }

    /// The state the continuation inherits.
    fn continuation(&mut self) -> crate::TurnContinuation {
        crate::TurnContinuation {
            counters: std::mem::take(&mut self.counters),
        }
    }

    async fn drive(&mut self) -> TurnEnd {
        // A negative bound is the opt-in "no cap" posture (`EngineConfig::
        // max_turns`): the loop then only ever leaves through one of the
        // branches below — done, cancelled, compaction, refusal, tool budget
        // — so cancellation and the context-full path stay the real floor.
        let bound = self.shared.config.max_turns;
        while bound < 0 || self.counters.spent < bound {
            self.counters.spent += 1;
            // `BoundaryEnd` (§S1) closes the ledger slot `sample()` opened
            // with `BoundaryStart` — stamped at every way this iteration can
            // end (return or `continue`), never by falling off the loop body,
            // since a `return` from inside `while` skips straight past it.
            let (stop, blocks, cut_off) = match self.sample().await {
                SampleEnd::Completed {
                    stop,
                    blocks,
                    cut_off,
                } => (stop, blocks, cut_off),
                SampleEnd::Cancelled => {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Outcome(Outcome::Cancelled);
                }
                SampleEnd::ContextFull => {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Compact {
                        spec: self.take_speculation().await,
                        cont: Box::new(self.continuation()),
                    };
                }
                SampleEnd::Clear { ids } => {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    self.counters.cleared = true;
                    return TurnEnd::Clear {
                        ids,
                        spec_usage: self.abandon_speculation(),
                        cont: Box::new(self.continuation()),
                    };
                }
                SampleEnd::Unavailable(_) if self.counters.model_idx + 1 < self.models.len() => {
                    self.counters.model_idx += 1;
                    self.emit(EngineEvent::FallbackModel {
                        model: self.models[self.counters.model_idx].clone(),
                    })
                    .await;
                    self.ledger.stamp(Phase::BoundaryEnd);
                    continue;
                }
                SampleEnd::Unavailable(m) | SampleEnd::Fatal(m) => {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Outcome(Outcome::Error { message: m });
                }
                SampleEnd::BudgetExhausted { kind, used, cap } => {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Outcome(Outcome::Budget { kind, used, cap });
                }
                // `sample()` owns the whole re-sample loop; an `Interrupted`
                // reaching here would mean it returned one it should have
                // consumed.
                SampleEnd::Interrupted { reason, .. } => {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Outcome(Outcome::Error { message: reason });
                }
            };
            if !cut_off.is_empty() && matches!(stop, StopReason::ToolUse | StopReason::MaxTokens) {
                let end_with = if self.counters.max_tokens_continues < MAX_TOKENS_CONTINUE_MAX {
                    self.counters.max_tokens_continues += 1;
                    None
                } else {
                    let times = MAX_TOKENS_CONTINUE_MAX + 1;
                    let message = if stop == StopReason::MaxTokens {
                        format!(
                            "the model's tool call was cut off by the output-token limit {times} \
                             times in a row. Raise the output-token limit or ask for smaller steps."
                        )
                    } else {
                        format!(
                            "the model's tool call arrived cut off {times} times in a row. Ask \
                             for smaller steps, or check the model server."
                        )
                    };
                    Some(Outcome::Error { message })
                };
                let outcome = self.run_tool_phase(&blocks, &cut_off, end_with).await;
                self.ledger.stamp(Phase::BoundaryEnd);
                if let Some(outcome) = outcome {
                    return TurnEnd::Outcome(outcome);
                }
                continue;
            }
            if !cut_off.is_empty() {
                let uses = assistant_tool_uses(&blocks);
                let commit = self.commit_refusals(refused_results(&uses, &cut_off)).await;
                if !commit.ok() {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Outcome(commit.outcome());
                }
            }
            match stop {
                StopReason::ToolUse => {
                    let outcome = self.run_tool_phase(&blocks, &[], None).await;
                    self.ledger.stamp(Phase::BoundaryEnd);
                    if let Some(outcome) = outcome {
                        return TurnEnd::Outcome(outcome);
                    }
                }
                StopReason::Refusal => {
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Outcome(Outcome::Refused);
                }
                StopReason::MaxTokens => {
                    // Truncated AFTER complete tool calls: run them — the
                    // results are the natural continuation.
                    if !assistant_tool_uses(&blocks).is_empty() {
                        let outcome = self.run_tool_phase(&blocks, &[], None).await;
                        self.ledger.stamp(Phase::BoundaryEnd);
                        if let Some(outcome) = outcome {
                            return TurnEnd::Outcome(outcome);
                        }
                    } else if self.counters.max_tokens_continues < MAX_TOKENS_CONTINUE_MAX {
                        self.counters.max_tokens_continues += 1;
                        let commit = self
                            .inject_reminder(
                                "Your previous response was cut off at the \
                                 output-token limit. Continue exactly where \
                                 you left off."
                                    .into(),
                            )
                            .await;
                        if !commit.ok() {
                            self.ledger.stamp(Phase::BoundaryEnd);
                            return TurnEnd::Outcome(commit.outcome());
                        }
                        self.ledger.stamp(Phase::BoundaryEnd);
                        continue;
                    } else {
                        // Bounded: accept the truncated text as done rather
                        // than looping forever on an output the cap can't fit.
                        self.ledger.stamp(Phase::BoundaryEnd);
                        return TurnEnd::Outcome(Outcome::Done {
                            text: assistant_text(&blocks),
                        });
                    }
                }
                StopReason::PauseTurn => {
                    // Server-side pause: re-sending with the trailing
                    // assistant turn resumes it. Bounded by max_turns.
                    self.ledger.stamp(Phase::BoundaryEnd);
                    continue;
                }
                _ => {
                    // Done branch (index E4): the TodoGate and a `Stop` hook
                    // veto both intercept "the model just stopped" and can
                    // inject-and-continue — evaluated in FIXED order
                    // (TodoGate first, the model's own bookkeeping; `on_stop`
                    // second, owner policy gets the last word) against the
                    // SAME pre-increment `turn_extensions` snapshot, so
                    // either (or both) firing in this pass costs exactly one
                    // unit of the shared combined budget, never one each.
                    let text = assistant_text(&blocks);
                    let todo_fires = self.todo_gate_should_fire();
                    let stop_reason = self.consult_stop(&text).await;
                    if (todo_fires || stop_reason.is_some()) && !self.cancel.is_cancelled() {
                        self.counters.turn_extensions += 1;
                        let commit = self.inject_gate_nudge(todo_fires, stop_reason).await;
                        if !commit.ok() {
                            // The reminder never landed: looping would burn a
                            // sample on a nudge the model will never see (T3-6).
                            self.ledger.stamp(Phase::BoundaryEnd);
                            return TurnEnd::Outcome(commit.outcome());
                        }
                        self.ledger.stamp(Phase::BoundaryEnd);
                        continue;
                    }
                    self.ledger.stamp(Phase::BoundaryEnd);
                    return TurnEnd::Outcome(Outcome::Done { text });
                }
            }
        }
        TurnEnd::Outcome(Outcome::TurnLimit)
    }

    /// The bounded "finish your work" nudge (01 §agent-loop's TodoGate,
    /// verbatim shape): true only when the model just answered with no tool
    /// calls, the todo reminder it sampled against still lists open work,
    /// and both the gate's own bound and the shared per-prompt budget have
    /// room left. Never true past [`TODO_GATE_MAX`] fires — the gate must
    /// never wedge an unattended (`Auto`/`DontAsk`) run.
    fn todo_gate_should_fire(&self) -> bool {
        // The room left is whichever bound is tighter — today that's always
        // `TODO_GATE_MAX` (it's the smaller constant), but writing it this
        // way keeps the check correct if a second gate ever starts drawing
        // down the same shared `turn_extensions` counter ahead of this one.
        self.counters.turn_extensions < TODO_GATE_MAX.min(TURN_EXTENSION_MAX)
            && self
                .last_snapshot
                .as_ref()
                .is_some_and(|s| unfinished_todos(&s.tail))
    }

    /// `Stop` hook veto (Task 4, tech-debt #10): consulted only when the
    /// shared [`TURN_EXTENSION_MAX`] budget still has room and hooks are
    /// configured — a `Block{reason}` asks the turn to continue;
    /// `Allow`/no-hooks/no-room all resolve to `None` (never extends). Bounded
    /// by the SAME counter the TodoGate draws down, so a hook that always
    /// blocks can compose with the TodoGate without multiplying worst-case
    /// turn extensions (index E4).
    async fn consult_stop(&self, outcome_text: &str) -> Option<String> {
        if self.counters.turn_extensions >= TURN_EXTENSION_MAX {
            return None;
        }
        // §S1 HookRouter gate: a masked-off (or hook-less) session skips the
        // call (and its timeout registration) entirely.
        crate::hooks::hook_gate!(
            self.shared.hooks,
            self.shared.hook_mask(),
            crate::hooks::EventMask::STOP,
            |hooks| {
                match crate::hooks::call_stop(hooks, crate::hooks::ACTOR_MAIN, outcome_text, &self.cancel).await {
                    crate::hooks::StopDecision::Block { reason } => Some(reason),
                    crate::hooks::StopDecision::Allow => None,
                }
            },
            else None
        )
    }

    /// Commit the Done-branch gate nudge(s) as ONE tagged `SystemReminder`
    /// user item (Innovation #7 — one injection per commit point): when both
    /// the TodoGate and a Stop-hook `Block` land in the same continuation,
    /// their sections ride inside a single `<system-reminder>`, in fixed
    /// order (TodoGate section first, Stop section second), never as two
    /// adjacent items.
    async fn inject_gate_nudge(&mut self, todo_fires: bool, stop_reason: Option<String>) -> Commit {
        let mut body = String::new();
        if todo_fires {
            body.push_str(
                "You still have open items on your todo list. Continue working on them, \
                 or call todo_write to mark them completed or drop them, before ending \
                 your turn.",
            );
        }
        if let Some(reason) = stop_reason {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&reason);
        }
        self.inject_reminder(body).await
    }

    /// Commit one tagged `SystemReminder` user item at the sample boundary —
    /// the shared shape under the gate nudge and truncation recovery.
    /// The roster this turn advertises right now — the live plan flag, not a
    /// snapshot, so a `/plan` between samples moves it at the next boundary.
    fn tool_defs(&self) -> &Arc<[ToolDef]> {
        self.shared.current_tool_defs()
    }

    async fn inject_reminder(&mut self, body: String) -> Commit {
        self.propose_pipelined(
            vec![Proposed::item(Item::User {
                text: format!("<system-reminder>{body}</system-reminder>"),
                synthetic: Some(SyntheticReason::SystemReminder),
                images: Vec::new(),
            })],
            crate::SampleStage::AtBoundary,
        )
        .await
    }

    /// One provider sample against a fresh snapshot; commits the assistant
    /// item + usage on completion.
    async fn sample(&mut self) -> SampleEnd {
        self.ledger.start_sample();
        self.ledger.stamp(Phase::BoundaryStart);
        let (commit, head) = self.boundary().await;
        if !commit.ok() {
            if let Some(spec) = self.speculative.take() {
                self.drop_speculative(spec).await;
            }
            return match commit {
                Commit::Aborted => SampleEnd::Cancelled,
                other => SampleEnd::Fatal(other.message().into()),
            };
        }
        let Some(head) = head else {
            return SampleEnd::Fatal("the session ended before the model could be called".into());
        };
        let snapshot = head.snapshot();
        self.ledger.stamp(Phase::SnapshotReady);
        self.samples += 1;
        // The adoption rule, in one line (commit-protocol.md §Causal groups):
        // adopt iff the refreshed head's leaf equals `expected_leaf`. Leaf
        // equality is the proof that nothing intervened — no steer, no queued
        // prompt, no todo write, no compaction, no branch move. Anything else
        // cancels (by dropping) and the turn rebuilds through the sequential
        // path.
        let adopted = match self.speculative.take() {
            Some(spec) if head.leaf() == Some(spec.expected_leaf.as_str()) => Some(spec.adopt()),
            Some(spec) => {
                self.drop_speculative(spec).await;
                None
            }
            None => None,
        };
        let stream = match adopted {
            Some(adopted) => {
                // The adopted request was built (and its threshold checked)
                // at the last boundary, so `build_request` never runs for
                // this sample — but the fold's head start still has to.
                let estimate = self.estimate_tokens(&snapshot);
                let image_bytes = snapshot.durable_image_bytes;
                self.maybe_speculate_digest(&snapshot, estimate, image_bytes);
                adopted
            }
            None => {
                let request = match self.build_request(&snapshot) {
                    Ok(request) => request,
                    Err(end) => return end,
                };
                self.note_dispatch(&request);
                self.active.provider.stream(request)
            }
        };
        self.ledger.stamp(Phase::RequestBuilt);
        self.last_snapshot = Some(snapshot.clone());
        self.projected_tail.clear();

        // The re-sample loop (0050 T3). The snapshot is fixed: a rebuilt
        // request is the *same* request, `sample_no` included — this is one
        // step of the agent loop that had to be paid for twice, not two
        // steps. Nothing here commits, so an interrupted attempt leaves the
        // projection exactly as the boundary published it.
        let mut stream = stream;
        let mut attempt = 1;
        let (stop, usage, mut blocks, request_id, cut_off) = loop {
            let collected = self.collect_stream(stream, attempt).await;
            if collected.is_err() {
                self.bill_unfinished().await;
            }
            match collected {
                Ok(completed) => break completed,
                Err(SampleEnd::Interrupted {
                    attempt: failed,
                    delay,
                    reason,
                    status,
                    request_id,
                    discarded_partial,
                }) => {
                    // Jitter first, then report: what the surface counts down
                    // has to be the sleep actually taken.
                    let wait = retry::with_jitter(delay);
                    self.emit(EngineEvent::Retrying {
                        attempt: failed,
                        max: STREAM_RETRY_MAX,
                        reason,
                        delay_ms: wait.as_millis() as u64,
                        status,
                        request_id,
                        scope: crate::RetryScope::Sample,
                        discarded_partial,
                    })
                    .await;
                    tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => return SampleEnd::Cancelled,
                        _ = tokio::time::sleep(wait) => {}
                    }
                    let request = match self.build_request(&snapshot) {
                        Ok(request) => request,
                        Err(end) => return end,
                    };
                    self.note_dispatch(&request);
                    stream = self.active.provider.stream(request);
                    attempt = failed + 1;
                }
                Err(end) => return end,
            }
        };
        if stop == StopReason::MaxTokens {
            prune_unsigned_trailing_thinking(&mut blocks);
        }
        self.last_usage = usage;
        self.shared.meter.set_context_tokens(
            usage.input_tokens + usage.cache_read_input_tokens + usage.cache_creation_input_tokens,
        );
        // Session spend, and the one-per-threshold notice it may cross
        // (0059 T5). Priced at the model this sample actually used.
        self.bill(usage).await;
        // A completed sample is the "intervening progress" the compaction
        // streak is defined against (T2-3).
        self.counters.samples_since_compact += 1;
        // Anchor: what the provider says this request cost, plus its output —
        // the base cost of the next request before any new items.
        let reported = usage.input_tokens
            + usage.cache_read_input_tokens
            + usage.cache_creation_input_tokens
            + usage.output_tokens;
        // `+ 1` for the assistant item this sample produced, which `reported`
        // already covers through `output_tokens`. The position indexes the
        // *durable* projection, which is now the only list it could index —
        // the ephemeral tail is a separate channel and can never slip into
        // the count (T2-1).
        self.anchor = Some((reported, snapshot.durable.len() + 1));
        // The dispatched model (0067): the session's, or the fallback the
        // turn walked to. Stamped once here — the projected tail and the
        // committed item are the same value, so speculation's leaf check
        // (`is_structural_prefix`) keeps matching.
        let assistant = Arc::new(Item::Assistant {
            blocks: blocks.clone(),
            model: Some(self.models[self.counters.model_idx].clone()),
        });
        self.projected_tail.push(Arc::clone(&assistant));
        self.ledger.stamp(Phase::BatchProposed);
        // The `Completed` boundary is ONE causal event — the assistant item
        // and the usage it was billed at — so it commits as one `Group`:
        // chained parent→child, one writer message, one `sync_data` (2→1),
        // one ticket (commit-protocol.md §Causal groups). Pipelined, which
        // is where S2b's structural win goes live: the tool phase that
        // follows waits on this commit at barrier (a) instead of the turn
        // blocking on its fsync here.
        let commit = self
            .propose_pipelined(
                vec![
                    Proposed::Item(assistant),
                    Proposed::Other(EntryPayload::Usage { usage, request_id }),
                ],
                // This commit IS what closes the sample: the stream is
                // drained and the blocks are final.
                crate::SampleStage::AtBoundary,
            )
            .await;
        self.ledger.stamp(Phase::WatermarkDurable);
        if !commit.ok() {
            return SampleEnd::Fatal(commit.message().into());
        }
        SampleEnd::Completed {
            stop,
            blocks,
            cut_off,
        }
    }

    /// Extract this sample's tool calls and dispatch them. The doom-loop
    /// guard now lives at the top of [`Turn::run_tool_batch`] itself (§S1
    /// diet 2) — folded in at dispatch time rather than a separate
    /// pre-dispatch pass here, since a call's args are already final the
    /// moment `uses` exists.
    async fn run_tool_phase(
        &mut self,
        blocks: &[Value],
        cut_off: &[String],
        end_with: Option<Outcome>,
    ) -> Option<Outcome> {
        let uses = assistant_tool_uses(blocks);
        let runnable = if cut_off.is_empty() {
            uses.len()
        } else {
            uses.iter()
                .position(|tu| cut_off.contains(&tu.id))
                .unwrap_or(0)
        };
        self.run_tool_batch(&uses, runnable, cut_off, end_with)
            .await
    }

    /// Fold this batch's new call signatures into the trailing window and
    /// check it (§S1 diet 2: `fold_call_sigs` — at dispatch time, not a
    /// batch pass between the tool join and the next sample).
    fn fold_doom_window(&mut self, uses: &[ToolUse]) -> Option<String> {
        fold_call_sigs(&mut self.counters.call_sigs, uses);
        detect_doom_loop(self.counters.call_sigs.make_contiguous())
    }

    /// A detected pattern: hard-stop in an unattended mode, else ask
    /// whether to continue. `Some(outcome)` ends the turn (doom-aborted, or
    /// a commit failure reporting why); `None` means the human allowed it —
    /// the window is cleared so continuing doesn't immediately re-trigger
    /// the same warning on the very next batch.
    async fn handle_doom_loop(&mut self, uses: &[ToolUse], pattern: String) -> Option<Outcome> {
        // Bypass and DontAsk are the unattended postures: nobody is watching,
        // and the doom guard is a malfunction brake, not a permission —
        // stop the turn instead of asking a question no one will answer.
        // Plan is orthogonal and does not participate: plan+ask still has a
        // human at the keyboard.
        // INVARIANT: an unattended mode never emits an unanswerable Ask.
        // Enforced by `dont_ask_mode_hard_stops_on_a_doom_loop`.
        let unattended = matches!(
            self.shared.effective_mode(),
            hotl_tools::rules::PermissionMode::Bypass | hotl_tools::rules::PermissionMode::DontAsk
        );
        let stop = if unattended {
            true
        } else {
            let cont = self
                .ask(
                    AskCall::Loop,
                    format!("the agent keeps repeating: {pattern} — let it continue?"),
                    None,
                    None,
                )
                .await;
            !matches!(cont, AskReply::Allow | AskReply::AllowEdited { .. })
        };
        if stop {
            let commit = self
                .abort_batch(uses, "Stopped: a repeating tool-call loop was detected.")
                .await;
            if !commit.ok() {
                // A `DoomLoop` outcome would name a batch the log will
                // never carry; report why the record failed instead (T3-6).
                return Some(commit.outcome());
            }
            return Some(Outcome::DoomLoop { pattern });
        }
        self.counters.call_sigs.clear();
        None
    }

    /// Execute the batch with results paired in source order. Doom-loop
    /// detection for this batch's own new calls happens first — see
    /// [`Turn::fold_doom_window`]/[`Turn::handle_doom_loop`] — before either
    /// dispatch path below runs anything, so a detected pattern never
    /// executes the call that completed it. A single-tool batch — the
    /// majority case — runs inline, skipping the chunking and `join_all`
    /// machinery below (§S1 diet (1)). Everything else is split into
    /// chunks: contiguous runs of parallel-safe calls (pure reads, isolated
    /// children) execute concurrently; everything else runs alone, in
    /// order. Gating stays serial — asks are one-at-a-time human moments.
    async fn run_tool_batch(
        &mut self,
        all_uses: &[ToolUse],
        runnable: usize,
        cut_off: &[String],
        end_with: Option<Outcome>,
    ) -> Option<Outcome> {
        let (uses, refused) = all_uses.split_at(runnable);
        // Barrier (a) (commit-protocol.md §Pipelined commits): write-ahead
        // semantics — no external side effect until the `tool_use` blocks
        // that caused it are durable. It is absolute for anything this
        // process cannot take back (§The side-effect ruling), and it covers
        // BOTH dispatch paths below, because it sits ahead of both.
        let commit = self.pipeline.drain().await;
        if !commit.ok() {
            return Some(commit.outcome());
        }
        // The phase fact the next turn's effort schedule reads (0059 T1),
        // recorded per batch so the *last* batch is what it sees.
        self.shared.note_batch_verified(batch_is_verify(
            uses,
            &self.shared.registry,
            &self.shared.config.verify_commands,
        ));
        if let Some((used, cap)) = self.shared.tool_call_budget() {
            let commit = self
                .abort_batch(all_uses, &crate::budget_refusal("tool_calls", used, cap))
                .await;
            if !commit.ok() {
                return Some(commit.outcome());
            }
            return Some(Outcome::Budget {
                kind: "tool_calls".into(),
                used,
                cap,
            });
        }
        self.shared.count_tool_calls(uses.len() as u64);
        if let Some(pattern) = self.fold_doom_window(uses) {
            if let Some(outcome) = self.handle_doom_loop(all_uses, pattern).await {
                return Some(outcome);
            }
            // The human allowed continuing past the warning; `handle_doom_
            // loop` already cleared the window. Fall through and dispatch
            // this same batch normally.
        }
        // In-batch identical-call dedup (0037 D6), after the doom fold (the
        // window and its backfill keep seeing the model's real traffic),
        // before chunking: N literally identical read-only parallel-safe
        // calls run once, and the outcome fans out to every id below.
        let deduped = dedup_batch(uses, &self.shared.registry);
        let run_uses: &[ToolUse] = deduped
            .as_ref()
            .map_or(uses, |(unique, _)| unique.as_slice());
        let fan = deduped.as_ref().map(|(_, fan)| fan.as_slice());
        let mut results = Vec::with_capacity(run_uses.len());
        let mut budget_blown: Option<String> = None;
        // The first call whose result missed its stated `expect` (0050 T5).
        // Same short-circuit shape as `budget_blown`: everything after it in
        // the batch is reported "not executed" rather than run against a
        // belief the model already knows is wrong.
        let mut miss: Option<(usize, crate::expect::Miss)> = None;
        self.ledger.stamp(Phase::ToolsSpawned);
        // The cache keep-alive (0073 D2): armed for as long as this batch
        // runs, dropped (aborted) with the guard when the results are in.
        let keepalive = self.arm_keepalive();
        // Barrier (a) again, as an assertion rather than a wait: the inline
        // path is the one the spec names explicitly, and this is what makes a
        // future proposal site between the barrier and dispatch fail loudly.
        debug_assert!(
            self.pipeline.is_empty(),
            "barrier (a): no tool may run while a commit is unresolved"
        );
        if let [only] = run_uses {
            // §S1 diet (1): a single-tool batch is the majority case — skip
            // `parallel_chunks` and `join_all` entirely and run the one call
            // inline. Same gate → execute → outcome-handling body the
            // multi-tool branch below runs per call (via `finish_call`), same
            // `self.cancel` race inside `gate`/`execute` — there is just
            // nothing to wrap it in a concurrency combinator for.
            if self.cancel.is_cancelled() {
                results.push(pair(only, "Not executed (turn stopped).", true));
            } else {
                let gate = self.gate(only).await;
                let executed = self.execute(only, gate).await;
                results.push(
                    self.finish_call(
                        only,
                        executed,
                        &mut budget_blown,
                        original_call(fan, 1),
                        &mut miss,
                    )
                    .await,
                );
            }
        } else {
            let mut call_index = 0usize;
            for chunk in parallel_chunks(run_uses, &self.shared.registry) {
                if self.cancel.is_cancelled() || budget_blown.is_some() || miss.is_some() {
                    for tu in chunk {
                        call_index += 1;
                        let text = match &miss {
                            // Cancel and the failure budget keep their own
                            // text; a misprediction names the call instead,
                            // because "the turn stopped" would be a lie.
                            Some((at, m)) if !self.cancel.is_cancelled() => m.skip_text(*at),
                            _ => "Not executed (turn stopped).".to_string(),
                        };
                        results.push(pair(tu, &text, true));
                    }
                    continue;
                }
                let mut gates = Vec::with_capacity(chunk.len());
                for tu in chunk {
                    if self.cancel.is_cancelled() {
                        gates.push(Gate::Resolved {
                            outcome: ToolOutcome::err("Not executed (turn stopped)."),
                            chargeable: false,
                        });
                    } else {
                        gates.push(self.gate(tu).await);
                    }
                }
                // A chunk is one serial call or a run of parallel-safe calls
                // that overlap; join_all returns outcomes in source order
                // either way.
                // `&*self` (a `Copy` shared borrow) so each future can hold
                // its own handle; `&mut self` could only move into one.
                let this: &Turn = self;
                let outcomes =
                    futures_util::future::join_all(chunk.iter().zip(gates).map(|(tu, gate)| {
                        // Inside the future, not the closure: gating stays
                        // serial, dispatch order and join order are unchanged,
                        // and only the execution itself queues on the budget.
                        async move { this.execute(tu, gate).await }
                    }))
                    .await;
                for (tu, executed) in chunk.iter().zip(outcomes) {
                    call_index += 1;
                    results.push(
                        self.finish_call(
                            tu,
                            executed,
                            &mut budget_blown,
                            original_call(fan, call_index),
                            &mut miss,
                        )
                        .await,
                    );
                }
            }
        }
        self.ledger.stamp(Phase::ToolsJoined);
        // Fan the deduplicated outcomes back out: the provider requires one
        // result per `tool_use_id`, so every duplicate id gets its own
        // `ToolResultItem` carrying the shared outcome (0037 D6). Before the
        // backfill, which aligns against the window's per-original-call fold.
        // The keep-alive's bill (0073 D6): into the turn's usage and the cost
        // meter, labelled on the wire, committed with this batch's results.
        let mut ping_entries = Vec::new();
        let pings = match keepalive {
            Some(guard) => guard.drain().await,
            None => Vec::new(),
        };
        for u in pings {
            let cost = self.bill(u).await;
            self.emit(EngineEvent::CacheWarmed {
                usage: u,
                cost_usd: cost,
            })
            .await;
            ping_entries.push(Proposed::Other(EntryPayload::Usage {
                usage: u,
                request_id: None,
            }));
        }
        if let Some((_, fan)) = &deduped {
            results = fan_results(uses, fan, results);
        }
        // Results are final: stamp them onto this batch's window entries so
        // the next dispatch's doom check can tell repetition from polling.
        backfill_result_hashes(&mut self.counters.call_sigs, &results);
        let nudge_calls = nudge_ledger(uses, &results, &self.shared.registry);
        results.extend(refused_results(refused, cut_off));
        let cancelled = self.cancel.is_cancelled();
        let not_run = results
            .iter()
            .filter(|r| r.content.starts_with("Not executed"))
            .count();
        let mut entries = vec![Proposed::item(Item::ToolResults { results })];
        entries.extend(ping_entries);
        entries.extend(self.subdir_hints(uses).into_iter().map(Proposed::item));
        // The misprediction reminder rides in the SAME proposal as the
        // results (the `subdir_hints` precedent), not `inject_reminder` —
        // which would be a second proposal after `speculate()` and so a
        // request the speculation never predicted.
        if let Some((at, m)) = &miss {
            let name = uses
                .get(at.saturating_sub(1))
                .map(|tu| tu.name.as_str())
                .unwrap_or("the call");
            entries.push(Proposed::item(Item::User {
                text: format!(
                    "<system-reminder>Call {at} (`{name}`) did not match your \
                     expectation: {}; observed {}. The remaining {not_run} call(s) in \
                     this batch were not run. Revise your understanding of why before \
                     continuing — `recall` (backend session-log) can show you every \
                     earlier result for this command.</system-reminder>",
                    m.what(),
                    m.got(),
                ),
                synthetic: Some(hotl_types::SyntheticReason::Misprediction),
                images: Vec::new(),
            }));
        }
        // The stagnation nudges (0059 T4). They ride in the SAME proposal as
        // the results, for the misprediction reminder's reason: a second
        // proposal after `speculate()` is a request the speculation never
        // predicted, and so a billed mispredict.
        for body in self.counters.nudges.observe(&nudge_calls) {
            entries.push(Proposed::item(Item::User {
                text: format!("<system-reminder>{body}</system-reminder>"),
                synthetic: Some(hotl_types::SyntheticReason::SystemReminder),
                images: Vec::new(),
            }));
        }
        // The tail the next head will carry if nothing intervenes — recorded
        // before `entries` moves into the proposal.
        self.projected_tail
            .extend(entries.iter().filter_map(Proposed::shared_item));
        // `restamp`, not `stamp`: this sample already proposed its own
        // assistant+usage entry in `sample()` — the tool-results commit here
        // is the sample's REAL final propose, so it must overwrite that
        // earlier stamp rather than lose to first-stamp-wins (§S1 fix — see
        // `batch_proposed_and_watermark_durable_track_each_samples_own_final_commit`).
        self.ledger.restamp(Phase::BatchProposed);
        let commit = self
            .propose_pipelined(entries, crate::SampleStage::AtBoundary)
            .await;
        self.ledger.restamp(Phase::WatermarkDurable);
        if !commit.ok() {
            return Some(commit.outcome());
        }
        if cancelled {
            return Some(Outcome::Cancelled);
        }
        let outcome = budget_blown
            .map(|tool| Outcome::ToolFailureBudget { tool })
            .or_else(|| {
                self.denial_spiral
                    .take()
                    .map(|(consecutive, total)| Outcome::DenialSpiral { consecutive, total })
            })
            .or(end_with);
        if outcome.is_none() {
            // This is the sample boundary §Causal groups (b) names: the
            // group carrying the blocks and results is forwarded, its id is
            // in hand, and the next request can go out now — under no claim
            // — while that group is still reaching the disk.
            self.speculate();
        }
        outcome
    }

    /// The outcome-handling tail every concurrency wrapper in
    /// [`Turn::run_tool_batch`] runs once per already-executed call, in
    /// source order: evict an oversized result, score it against the
    /// failure budget, and build its `ToolResultItem`. Shared so the inline
    /// single-tool path (diet 1) and a `join_all`'d multi-tool chunk commit
    /// identical result shapes from identical `Executed` values — only how
    /// `gate`+`execute` got run (one await vs. concurrently) differs.
    async fn finish_call(
        &mut self,
        tu: &ToolUse,
        mut executed: Executed,
        budget_blown: &mut Option<String>,
        call_index: usize,
        miss: &mut Option<(usize, crate::expect::Miss)>,
    ) -> ToolResultItem {
        self.maybe_evict(tu, &mut executed.outcome).await;
        if let Some(d) = &executed.outcome.facts.delegation {
            self.delegation.fold(d);
            // A foreground child's bill (0072 D11): the parent's caps charge
            // it here, the way a background child's rides `Notify.charge`.
            let charge = hotl_tools::children::ChildCharge {
                usage: d.usage,
                model: d.model.clone(),
                tool_calls: d.tool_calls,
            };
            if let Some(notice) = self.shared.unpriced_notice(&charge.model) {
                self.emit(notice).await;
            }
            if let Some(pct) = self.shared.charge_child(&charge) {
                self.emit(EngineEvent::BudgetNotice {
                    pct,
                    used_usd: self.shared.spent_usd(),
                    cap_usd: self.shared.config.max_cost_usd,
                })
                .await;
            }
        }
        // The expectation check (0050 T5), before the outcome moves into the
        // failure budget. Only the *first* miss in a batch is recorded: the
        // calls after it did not run, so nothing later can surprise anyone.
        let found = if miss.is_none() {
            executed.expect.take()
        } else {
            None
        };
        // Read before `executed` moves into the failure budget.
        let chargeable = executed.chargeable;
        let exit = executed.outcome.facts.exit;
        let (mut content, failed) = self.apply_failure_budget(tu, executed, budget_blown);
        if call_executed(failed, chargeable) {
            self.counters.tools_ran += 1;
            self.counters.denials_consecutive = 0;
        } else {
            // The not-a-malfunction-and-not-retryable branch: a human said no,
            // a hook blocked it, or the turn was interrupted (0059 T5).
            self.counters.denials_consecutive += 1;
            self.counters.denials_total += 1;
            if (self.counters.denials_consecutive >= crate::DENIAL_SPIRAL_CONSECUTIVE
                || self.counters.denials_total >= crate::DENIAL_SPIRAL_TOTAL)
                && self.denial_spiral.is_none()
            {
                self.denial_spiral = Some((
                    self.counters.denials_consecutive,
                    self.counters.denials_total,
                ));
            }
        }
        self.record_evidence(tu, exit, failed, &content);
        if let Some(m) = found {
            content.push_str(&m.trailer());
            // A malformed prediction is the model's own mistake, not a
            // surprise about the world: it is reported and the batch runs on.
            if !matches!(m, crate::expect::Miss::Malformed(_)) {
                self.counters.mispredictions += 1;
                *miss = Some((call_index, m));
            }
        }
        ToolResultItem {
            tool_use_id: tu.id.clone(),
            content,
            // A surprise is not an error: the call did exactly what it did,
            // and `is_error` is the tool's own report of whether it worked.
            is_error: failed,
        }
    }

    /// What the harness saw this call do (0056 T4). A shell command's argv
    /// and exit status, or the fact that an edit landed — the two facts the
    /// goal gate needs and the transcript cannot be trusted for.
    ///
    /// `exit` comes from `OutcomeFacts` (0050 T5), never from parsing the
    /// tool's content: the content is the model's to read, not the harness's.
    fn record_evidence(&self, tu: &ToolUse, exit: Option<i32>, failed: bool, content: &str) {
        let mut ledger = self
            .shared
            .command_ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match tu.name.as_str() {
            "bash" => {
                let Some(cmd) = tu.input.get("command").and_then(serde_json::Value::as_str) else {
                    return;
                };
                if let Some(argv) = hotl_tools::rules::argv(cmd) {
                    ledger.record_run(argv, exit, content);
                }
            }
            "edit" | "write" if !failed => ledger.record_edit(),
            _ => {}
        }
    }

    /// Track per-tool consecutive failures; warn once, at one failure left
    /// (a per-failure countdown reads as give-up pressure on every sample),
    /// and flag the budget when it hits zero.
    fn apply_failure_budget(
        &mut self,
        tu: &ToolUse,
        executed: Executed,
        budget_blown: &mut Option<String>,
    ) -> (String, bool) {
        let Executed {
            outcome,
            chargeable,
            ..
        } = executed;
        let mut content = outcome.content;
        if outcome.is_error && !chargeable {
            // Not a malfunction and not retryable: it neither draws down the
            // budget nor earns a hint contradicting its own message.
            // It must not *clear* the counter either — a denial cannot launder
            // a genuinely failing tool's streak (T3-1).
            return (content, true);
        }
        if outcome.is_error {
            let n = self
                .counters
                .consecutive_failures
                .entry(tu.name.clone())
                .or_insert(0);
            *n += 1;
            let left = self.shared.config.tool_failure_budget.saturating_sub(*n);
            if left == 1 {
                content.push_str(
                    "\n<system-hint>this tool has failed repeatedly; one more \
                     consecutive failure ends the turn — try a different \
                     approach</system-hint>",
                );
            }
            // A parallel chunk may keep reporting after the first blow —
            // the outcome names the tool that blew the budget first.
            if left == 0 && budget_blown.is_none() {
                *budget_blown = Some(tu.name.clone());
            }
        } else {
            // Missing key == zero; keeps the map bounded to failing tools.
            self.counters.consecutive_failures.remove(&tu.name);
        }
        (content, outcome.is_error)
    }

    /// PreToolUse hook (M5) → permission (allow-rules first, then the human).
    /// A hook `Deny` skips execution; a `Rewrite` swaps the input and
    /// re-enters the permission gate with it. Runs serially per call, before
    /// any execution in its chunk — the ask is a one-at-a-time human moment.
    /// (`&mut self` for the flag memo; the serial gating order is what makes
    /// that borrow free.)
    async fn gate(&mut self, tu: &ToolUse) -> Gate {
        let Some(tool) = self.shared.registry.get(&tu.name) else {
            // Chargeable: an invalid tool name is a model mistake the model can
            // fix, and repeating it is what the budget exists to stop.
            return Gate::Resolved {
                outcome: unknown_tool(self.tool_defs(), &tu.name),
                chargeable: true,
            };
        };
        // PreToolUse: a wrap-style intercept may block or rewrite the call.
        let mut input = tu.input.clone();
        crate::hooks::hook_gate!(
            self.shared.hooks,
            self.shared.hook_mask(),
            crate::hooks::EventMask::PRE_TOOL,
            |hooks| {
                match crate::hooks::call_pre_tool(hooks, crate::hooks::ACTOR_MAIN, &tu.name, &input, &self.cancel).await {
                    crate::hooks::PreToolDecision::Continue => {}
                    crate::hooks::PreToolDecision::Deny { message } => {
                        self.emit(EngineEvent::ToolDenied {
                            id: tu.id.clone(),
                            name: tu.name.clone(),
                        })
                        .await;
                        return Gate::Resolved {
                            outcome: ToolOutcome::err(format!(
                                "A hook blocked this tool call: {message}"
                            )),
                            chargeable: false,
                        };
                    }
                    crate::hooks::PreToolDecision::Rewrite { input: rewritten } => {
                        input = rewritten
                    }
                }
                // The hook may have been abandoned by an interrupt rather
                // than answered; a cancelled turn executes nothing further.
                if self.cancel.is_cancelled() {
                    return Gate::Resolved {
                        outcome: ToolOutcome::err("Not executed (turn stopped)."),
                        chargeable: false,
                    };
                }
            },
            else {}
        );
        let (summary, why, class) = match tool.permission(&input) {
            Permission::None => (None, None, None),
            Permission::Ask { summary } => (Some(summary), None, None),
            Permission::AskProtected {
                summary,
                why,
                class,
            } => (Some(summary), Some(why), Some(class)),
        };
        // A gate-free tool has no permission summary; let it name the call
        // (`skill <name>`) so its card is not a bare, identical `skill`.
        let display = hotl_types::sanitize::safe_summary(
            &summary
                .clone()
                .or_else(|| tool.display_summary(&input))
                .unwrap_or_else(|| tu.name.clone()),
        );
        let mut secret_reads = false;
        let mut shown = None;
        let mut person_allowed = false;
        if let Some(summary) = summary {
            let Approval { reply, by_human } =
                self.approve_input(tu, &input, summary, why, class).await;
            person_allowed = by_human && matches!(reply, AskReply::Allow);
            // Plan 0026: register the hosts the human actually read, and only
            // those. `display` is `safe_summary(summary)` — byte-for-byte what
            // `Turn::ask` renders — so the invariant is checkable rather than
            // asserted: hotl skips the egress ask only for hosts that were on
            // screen when the human said yes.
            //
            // `by_human` is *reported* by `approve_input`, never inferred:
            // `Verdict::Auto` and `Verdict::Ask` both return `AskReply::Allow`,
            // and anything that reconstructs "was there a human?" downstream is
            // the bug that turns every allow-rule into a standing egress grant.
            //
            // `AllowEdited` registers nothing: the human edited the input after
            // reading the summary, so the summary is no longer evidence of what
            // is about to run.
            if by_human && matches!(reply, AskReply::Allow | AskReply::AllowWithSecretReads) {
                shown = Some(hotl_tools::net::show_hosts(
                    hotl_tools::net::hosts_shown_in(&display),
                ));
            }
            match reply {
                AskReply::Allow | AskReply::AllowForSession => {}
                // Plan 0022: approved *and* the credential read-deny lifted,
                // for this call only. Carried on the Gate rather than in the
                // tool input — the model writes the input, so a grant living
                // there would be self-granted.
                AskReply::AllowWithSecretReads => secret_reads = true,
                AskReply::AllowEdited { input: edited } => input = edited, // §2b
                AskReply::Respond { content } => {
                    // §2b: the human answered as the tool — skip execution.
                    let (lines, bytes) = result_counts(&content);
                    self.emit(EngineEvent::ToolDone {
                        id: tu.id.clone(),
                        name: tu.name.clone(),
                        ok: true,
                        lines,
                        bytes,
                        output: content.clone(),
                        before: None,
                    })
                    .await;
                    return Gate::Resolved {
                        outcome: ToolOutcome::ok(content),
                        chargeable: true,
                    };
                }
                AskReply::Deny { message } => {
                    self.emit(EngineEvent::ToolDenied {
                        id: tu.id.clone(),
                        name: tu.name.clone(),
                    })
                    .await;
                    return Gate::Resolved {
                        outcome: match message {
                            Some(m) => ToolOutcome::err(format!("The user declined this tool call: {m}")),
                            None => ToolOutcome::err(
                                "The user declined this tool call. Ask what they'd like to do instead, or proceed another way.",
                            ),
                        },
                        chargeable: false,
                    };
                }
            }
        } else if let Some(rule) = self.shared.rules.denied(&tu.name, &input) {
            // Vuln 6: a `Permission::None` tool (read/glob/grep in-workspace)
            // skips the ask path above, but a `[[deny]]` on it must still
            // refuse — deny is a "never" the gate owes regardless of how
            // low-risk the tool's own permission is.
            self.emit(EngineEvent::ToolDenied {
                id: tu.id.clone(),
                name: tu.name.clone(),
            })
            .await;
            return Gate::Resolved {
                outcome: ToolOutcome::err(format!(
                    "a deny rule refused this call ({rule}); do not retry it"
                )),
                chargeable: false,
            };
        }
        let command = self
            .shared
            .registry
            .get(&tu.name)
            .and_then(|tool| tool.shell_command(&input));
        if let Some(command) = command {
            let reason = match self.judge_shell_command(&command, person_allowed).await {
                ShellCheck::Pass => None,
                ShellCheck::Stopped => {
                    return Gate::Resolved {
                        outcome: ToolOutcome::err("Not executed (turn stopped)."),
                        chargeable: false,
                    };
                }
                ShellCheck::Refused(reason) => Some(reason),
            };
            if let Some(reason) = reason {
                self.emit(EngineEvent::ToolDenied {
                    id: tu.id.clone(),
                    name: tu.name.clone(),
                })
                .await;
                return Gate::Resolved {
                    outcome: ToolOutcome::err(format!(
                        "validate_cmd was refused: {reason}. Call spawn again without \
                         validate_cmd and run the check yourself with bash."
                    )),
                    chargeable: false,
                };
            }
        }
        Gate::Ready {
            input,
            summary: display,
            secret_reads,
            shown,
        }
    }

    async fn judge_shell_command(&mut self, command: &str, person_allowed: bool) -> ShellCheck {
        let Some(bash) = self.shared.registry.get("bash") else {
            return ShellCheck::Refused("this session has no bash tool".into());
        };
        let input = serde_json::json!({ "command": command });
        let facts = hotl_tools::rules::CallFacts {
            sandbox_enforced: self.shared.sandbox_enforced,
            container_sandbox: hotl_tools::sandbox::container_sandbox(),
            protected: match bash.permission(&input) {
                Permission::AskProtected { class, .. } => Some(class),
                Permission::Ask { .. } | Permission::None => None,
            },
            read_only: bash.read_only(),
            edits_files: bash.edits_files(),
        };
        crate::hooks::hook_gate!(
            self.shared.hooks,
            self.shared.hook_mask(),
            crate::hooks::EventMask::PRE_TOOL,
            |hooks| {
                if let crate::hooks::PreToolDecision::Deny { message } = crate::hooks::call_pre_tool(
                    hooks,
                    crate::hooks::ACTOR_MAIN,
                    "bash",
                    &input,
                    &self.cancel,
                )
                .await
                {
                    return ShellCheck::Refused(format!("a hook blocked it: {message}"));
                }
                if self.cancel.is_cancelled() {
                    return ShellCheck::Stopped;
                }
            },
            else {}
        );
        let protected = facts.protected.is_some();
        match self.shared.rules.evaluate(
            self.shared.effective_mode(),
            self.shared.effective_plan(),
            "bash",
            &input,
            facts,
        ) {
            Verdict::Deny { rule } | Verdict::DenyFlagged { rule } => ShellCheck::Refused(rule),
            _ if protected => ShellCheck::Refused(
                "it writes a protected path, which needs its own approval as a bash call".into(),
            ),
            Verdict::Auto { .. } | Verdict::AutoFlagged { .. } => ShellCheck::Pass,
            Verdict::Ask if person_allowed => ShellCheck::Pass,
            Verdict::Ask => ShellCheck::Refused(
                "shell commands need approval in this session and nobody approved this one".into(),
            ),
        }
    }

    /// A Layer-B subprocess permit for one call, awaited immediately before
    /// the call runs. `None` for a tool that blocks on a nested session
    /// (`spawn`, `workflow`): a parent holding a leaf permit across its
    /// child's own tool calls deadlocks a small `subprocs` budget.
    ///
    /// A call that has to wait says so first (0061 T17): the permit is the
    /// one wait that produced no event at all, so a queued `bash` looked
    /// exactly like a hung session.
    async fn subproc_permit(
        &self,
        tu: &ToolUse,
        summary: &str,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, TurnStopped> {
        if self
            .shared
            .registry
            .get(&tu.name)
            .is_some_and(hotl_tools::Tool::awaits_child_session)
        {
            return Ok(None);
        }
        if let Some(permit) = self.shared.concurrency.try_subproc() {
            return Ok(Some(permit));
        }
        // Joined the queue before the announcement, so `ahead` is the depth
        // the caller really found and not a later re-read.
        let queue = self.shared.concurrency.subproc_queued();
        self.emit(EngineEvent::ToolQueued {
            id: tu.id.clone(),
            name: tu.name.clone(),
            summary: summary.to_string(),
            ahead: queue.ahead,
        })
        .await;
        queue
            .acquire_until(&self.cancel)
            .await
            .map(Some)
            .ok_or(TurnStopped)
    }

    /// Execute an approved call: ToolStart → run → PostToolUse hook →
    /// ToolDone. `&self` only, so approved parallel-safe calls in one chunk
    /// can run concurrently; a call the gate already resolved passes through.
    async fn execute(&self, tu: &ToolUse, gate: Gate) -> Executed {
        // Exhaustive by construction: a new `Gate` variant is a compile error
        // here, not a runtime panic on a supervised task (T1-5).
        // `_shown` is held, never read: dropping it at the end of `execute` is
        // the whole lifetime management for the 0026 shown-hosts rule, and the
        // egress ask reads the registry it feeds, not this binding.
        let (input, summary, secret_reads, _shown) = match gate {
            Gate::Ready {
                input,
                summary,
                secret_reads,
                shown,
            } => (input, summary, secret_reads, shown),
            Gate::Resolved {
                outcome,
                chargeable,
            } => {
                return Executed {
                    outcome,
                    chargeable,
                    expect: None,
                }
            }
        };
        // The permit is drawn here, after the gate resolved (0061 T17): a
        // denied or hook-refused call used to take one and never run, and the
        // summary a queued card shows is only in hand once the gate is past.
        // `ToolStart` still marks the real start, so no card's clock moves.
        let slot = if self.cancel.is_cancelled() {
            Err(TurnStopped)
        } else {
            self.subproc_permit(tu, &summary).await
        };
        let Ok(_permit) = slot else {
            let text = "Not executed (turn stopped).";
            let (lines, bytes) = result_counts(text);
            self.emit(EngineEvent::ToolDone {
                id: tu.id.clone(),
                name: tu.name.clone(),
                ok: false,
                lines,
                bytes,
                output: text.to_string(),
                before: None,
            })
            .await;
            return Executed {
                outcome: ToolOutcome::err(text),
                chargeable: false,
                expect: None,
            };
        };
        self.emit(EngineEvent::ToolStart {
            id: tu.id.clone(),
            name: tu.name.clone(),
            summary: summary.clone(),
            input: input.clone(),
        })
        .await;
        // The sink captures the id `ToolStart` just carried, so every frame is
        // paired with its call by construction rather than by lookup. Lossy:
        // a full channel drops the frame — `ToolDone` is the truth.
        let sink: hotl_tools::ProgressSink = {
            let (events, id, name) = (self.events.clone(), tu.id.clone(), tu.name.clone());
            std::sync::Arc::new(move |p: hotl_tools::Progress| {
                let _ = events.try_send(EngineEvent::ToolProgress {
                    id: id.clone(),
                    name: name.clone(),
                    tail: p.tail,
                    lines: p.lines,
                    bytes: p.bytes,
                });
            })
        };
        let Some(tool) = self.shared.registry.get(&tu.name) else {
            // Gate checked; defensive. Chargeable for the same reason the gate's
            // own `unknown_tool` is: a bad name is a model mistake it can fix.
            return Executed {
                outcome: unknown_tool(self.tool_defs(), &tu.name),
                chargeable: true,
                expect: None,
            };
        };
        // Plan 0022: the grant lives in a task-local scoped around exactly
        // this future, so `sandbox::build_command` sees it for this spawn and
        // no other. A later call in the same turn re-enters with `false`.
        // 0039: the call id rides the same shape, so `spawn` can stamp
        // forwarded child events with its own card's id.
        // 0064: the job registry rides the same shape, so `bash
        // {background}` reaches this session's jobs and no other's.
        // 0072: the sub-agent registry too, for `spawn`/`wait`/`send`/`resume`.
        let mut outcome = hotl_tools::PROGRESS_SINK
            .scope(
                sink,
                hotl_tools::CURRENT_CALL_ID.scope(
                    tu.id.clone(),
                    hotl_tools::sandbox::SECRET_READS.scope(
                        secret_reads,
                        hotl_tools::jobs::JOBS.scope(
                            Arc::clone(&self.shared.jobs),
                            hotl_tools::children::CHILDREN.scope(
                                Arc::clone(&self.shared.children),
                                hotl_tools::net::NETWORK_SESSION.scope(
                                    Arc::clone(&self.shared.network_session),
                                    tool.run(input, self.cancel.clone()),
                                ),
                            ),
                        ),
                    ),
                ),
            )
            .await;
        let expect = crate::expect::check(&tu.name, &tu.input, &outcome);
        // PostToolUse: a node-style proposal may replace a successful result.
        // §S1 HookRouter gate: a masked-off (or hook-less) session never
        // reaches `call_post_tool` — no cap copy, no timeout/cancel race.
        if !outcome.is_error {
            crate::hooks::hook_gate!(
                self.shared.hooks,
                self.shared.hook_mask(),
                crate::hooks::EventMask::POST_TOOL,
                |hooks| {
                    if let Some(replacement) = crate::hooks::call_post_tool(
                        hooks,
                        crate::hooks::ACTOR_MAIN,
                        &tu.name,
                        &outcome.content,
                        &self.cancel,
                    )
                    .await
                    {
                        outcome.content = replacement;
                    }
                },
                else {}
            );
        }
        if let Some(why) = outcome.facts.flag.clone() {
            self.emit(EngineEvent::ToolFlagged {
                id: tu.id.clone(),
                name: tu.name.clone(),
                summary,
                why,
                denied: false,
            })
            .await;
        }
        let (lines, bytes) = result_counts(&outcome.content);
        self.emit(EngineEvent::ToolDone {
            id: tu.id.clone(),
            name: tu.name.clone(),
            ok: !outcome.is_error,
            lines,
            bytes,
            output: outcome.content.clone(),
            before: outcome.facts.before.clone(),
        })
        .await;
        // A tool that actually ran and failed is exactly what the budget is for.
        Executed {
            outcome,
            chargeable: true,
            expect,
        }
    }

    /// Allow-rules (deny-first, sandbox-gated, protected carve-out) or the
    /// ask, evaluated against `input` (which a PreToolUse hook may have
    /// rewritten — a rewritten call re-enters the gate, never bypasses it).
    async fn approve_input(
        &mut self,
        tu: &ToolUse,
        input: &Value,
        summary: String,
        why: Option<String>,
        class: Option<hotl_tools::ProtectedClass>,
    ) -> Approval {
        let tool = self.shared.registry.get(&tu.name);
        let facts = hotl_tools::rules::CallFacts {
            sandbox_enforced: self.shared.sandbox_enforced,
            container_sandbox: hotl_tools::sandbox::container_sandbox(),
            protected: class,
            read_only: tool.as_ref().is_some_and(|t| t.read_only()),
            edits_files: tool.as_ref().is_some_and(|t| t.edits_files()),
        };
        match self.shared.rules.evaluate(
            self.shared.effective_mode(),
            self.shared.effective_plan(),
            &tu.name,
            input,
            facts,
        ) {
            Verdict::Auto { rule } => {
                self.emit(EngineEvent::ToolAutoAllowed {
                    id: tu.id.clone(),
                    name: tu.name.clone(),
                    rule,
                })
                .await;
                Approval::by_rule(AskReply::Allow)
            }
            Verdict::Deny { rule } => Approval::by_rule(AskReply::Deny {
                message: Some(format!(
                    "a deny rule refused this call ({rule}); do not retry it"
                )),
            }),
            // The bypass floor's two non-blocking answers (0036): the gate
            // resolves the call itself and `ToolFlagged` is the notification
            // that replaces the ask. `why` never is None for a protected
            // class; the summary is the fallback, not an unwrap. The notice
            // is coalesced per turn (0037 D5) — six page reads of one outside
            // file are one boundary decision, not six ⚑ lines — while the
            // evaluation and the resolution stay per-call.
            Verdict::AutoFlagged { rule: _ } => {
                let why = why.unwrap_or_else(|| summary.clone());
                if self.first_flag(tu, input, class, false) {
                    self.emit(EngineEvent::ToolFlagged {
                        id: tu.id.clone(),
                        name: tu.name.clone(),
                        summary,
                        why,
                        denied: false,
                    })
                    .await;
                }
                Approval::by_rule(AskReply::Allow)
            }
            Verdict::DenyFlagged { rule } => {
                let why = why.unwrap_or_else(|| summary.clone());
                if self.first_flag(tu, input, class, true) {
                    self.emit(EngineEvent::ToolFlagged {
                        id: tu.id.clone(),
                        name: tu.name.clone(),
                        summary,
                        why: why.clone(),
                        denied: true,
                    })
                    .await;
                }
                Approval::by_rule(AskReply::Deny {
                    message: Some(format!(
                        "refused without prompting ({rule}): {why}. The session boundary is \
                         the working directory; do not retry — work inside it, or tell the \
                         user what you need and why so they can grant it (an allow rule, a \
                         [sandbox].writable entry, or ask mode)."
                    )),
                })
            }
            // The only path through `Turn::ask`, and therefore the only path
            // on which a human read the summary.
            Verdict::Ask => {
                let plan = self.shared.effective_plan();
                if hotl_tools::rules::SessionGrants::may_use(&tu.name, facts, plan) {
                    if let Some(label) = self.shared.grants.matches(&tu.name, input) {
                        self.emit(EngineEvent::ToolAutoAllowed {
                            id: tu.id.clone(),
                            name: tu.name.clone(),
                            rule: format!("session: {label}"),
                        })
                        .await;
                        return Approval::by_rule(AskReply::Allow);
                    }
                }
                let offer = self.shared.grants.offer(&tu.name, input, facts, plan);
                let reply = self
                    .ask(AskCall::Tool(tu, input), summary, why, offer.clone())
                    .await;
                let reply = match reply {
                    AskReply::AllowForSession if offer.is_some() => {
                        self.shared.grants.add(&tu.name, input);
                        AskReply::Allow
                    }
                    AskReply::AllowForSession => AskReply::Deny { message: None },
                    other => other,
                };
                Approval {
                    reply,
                    by_human: true,
                }
            }
        }
    }

    /// The per-turn flag-notice memo (0037 D5): true exactly once per
    /// distinct flagged decision per prompt. Carried across compaction folds
    /// (one logical prompt), reset by a new prompt — the human may have
    /// looked away, so nothing stays buried across a session. Display-only:
    /// the caller resolves the call identically whether or not this fires.
    fn first_flag(
        &mut self,
        tu: &ToolUse,
        input: &Value,
        class: Option<hotl_tools::ProtectedClass>,
        denied: bool,
    ) -> bool {
        self.counters
            .flagged
            .insert(FlagKey::new(tu, input, class, denied))
    }

    /// Complete protocol pairing for a batch that will not execute.
    async fn abort_batch(&mut self, uses: &[ToolUse], message: &str) -> Commit {
        let results = uses.iter().map(|tu| pair(tu, message, true)).collect();
        self.commit_refusals(results).await
    }

    async fn commit_refusals(&mut self, results: Vec<ToolResultItem>) -> Commit {
        // Same reasoning as `run_tool_batch`'s propose (§S1 fix): this is
        // the doom-loop-terminated sample's real final commit, so it must
        // overwrite `sample()`'s earlier stamp via `restamp`.
        self.ledger.restamp(Phase::BatchProposed);
        let commit = self
            .propose_pipelined(
                vec![Proposed::item(Item::ToolResults { results })],
                crate::SampleStage::AtBoundary,
            )
            .await;
        self.ledger.restamp(Phase::WatermarkDurable);
        commit
    }

    /// Pre-flight: the compaction threshold check (M2), then the request with
    /// the MOIM turn-context attached. Past the speculation threshold the
    /// digest summarize starts here, overlapping the samples still to come.
    fn build_request(
        &mut self,
        snapshot: &crate::actor::Snapshot,
    ) -> Result<SamplingRequest, SampleEnd> {
        let window = self.active.profile.context_window.max(1);
        let estimate = self.estimate_tokens(snapshot);
        let image_bytes = snapshot.durable_image_bytes;
        // The ladder, cheapest first: clearing costs no model call and no
        // history, so it is checked ahead of both the fold and the digest —
        // including on the pass where the fold would also have fired.
        if let Some(ids) = self.clear_candidates(snapshot, estimate, window) {
            return Err(SampleEnd::Clear { ids });
        }
        if must_compact(estimate, window, image_bytes) {
            return Err(SampleEnd::ContextFull);
        }
        if let Some((used, cap)) = self.cost_preflight(estimate) {
            return Err(SampleEnd::BudgetExhausted {
                kind: "cost_usd".into(),
                used,
                cap,
            });
        }
        self.maybe_speculate_digest(snapshot, estimate, image_bytes);
        Ok(self.compose_request(snapshot, estimate, self.samples))
    }

    /// Results this turn may clear, or `None` when the rung does not apply.
    /// The empty-set case is `None` too: an entry naming nothing would break
    /// the cache prefix for no reclaimed tokens.
    fn clear_candidates(
        &self,
        snapshot: &crate::actor::Snapshot,
        estimate: u64,
        window: u64,
    ) -> Option<Vec<String>> {
        let keep = self.shared.config.keep_results_turns;
        if self.counters.cleared || keep == 0 || estimate < (window as f64 * CLEAR_TRIGGER) as u64 {
            return None;
        }
        let ids = crate::clearing::candidates(&snapshot.durable, keep);
        (!ids.is_empty()).then_some(ids)
    }

    fn cost_preflight(&self, estimate: u64) -> Option<(f64, f64)> {
        let cap = self.shared.config.max_cost_usd;
        if cap <= 0.0 {
            return None;
        }
        let info = self
            .shared
            .config
            .prices
            .prices(&self.models[self.counters.model_idx])?;
        let projected = self.shared.spent_usd()
            + (estimate as f64 * info.input_usd_per_mtok
                + self.active.profile.max_tokens as f64 * info.output_usd_per_mtok)
                / 1_000_000.0;
        (projected > cap).then(|| (self.shared.spent_usd(), cap))
    }

    /// Fire the speculative compaction digest once the estimate crosses
    /// [`SPECULATE_TRIGGER`] (M2). Called once per sample on **both** paths:
    /// an adopted optimistic dispatch never reaches `build_request`, and the
    /// fold must still get its head start.
    fn maybe_speculate_digest(
        &mut self,
        snapshot: &crate::actor::Snapshot,
        estimate: u64,
        image_bytes: usize,
    ) {
        let window = self.active.profile.context_window.max(1);
        if self.speculation.is_none()
            && !self.shared.config.compaction_reset
            && should_speculate(estimate, window, image_bytes)
        {
            // Durable only, deliberately: `actor::compact` plans and applies
            // against `head.items()`, so a speculative plan's `prefix_end` /
            // `kept_from` are only the same indices if it was planned against
            // the same list. (Before the split they were not — the reminder
            // rode the snapshot and could itself be chosen as `kept_from`.)
            self.speculation = spawn_speculation(&self.shared, &snapshot.durable, &self.cancel);
        }
    }

    /// The speculative twin of [`Turn::build_request`]: the same compose,
    /// against the *predicted* snapshot and the sample number that snapshot
    /// will belong to. `None` when the predicted request would cross the
    /// compaction trigger, or when the ladder's cheap rung is due — the next
    /// sample is going to reclaim rather than sample, and a speculative call
    /// there would be pure waste (and, being a real billed call, waste of the
    /// kind §The side-effect ruling makes us account for). Skipping it is
    /// also what makes the clear reachable at all: an adopted stream never
    /// re-enters `build_request`, so a dispatched speculation would carry the
    /// unreclaimed history straight past the trigger.
    ///
    /// Deliberately does NOT fire the speculative *compaction* digest: that
    /// is `build_request`'s, once, on the sequential path.
    fn speculative_request(&self, snapshot: &crate::actor::Snapshot) -> Option<SamplingRequest> {
        let window = self.active.profile.context_window.max(1);
        let estimate = self.estimate_tokens(snapshot);
        // A speculative sample spends real money: the cost cap applies to it
        // exactly as to the sequential build. Declining to speculate is all
        // that is needed — `build_request` refuses the turn on its own path.
        if self.cost_preflight(estimate).is_some() {
            return None;
        }
        if must_compact(estimate, window, snapshot.durable_image_bytes)
            || self.clear_candidates(snapshot, estimate, window).is_some()
        {
            return None;
        }
        Some(self.compose_request(snapshot, estimate, self.samples + 1))
    }

    /// Build the request itself. Everything here is a pure function of
    /// `snapshot`, `estimate` and `sample_no` — which is what makes the
    /// adopted request byte-identical to the sequential rebuild under leaf
    /// equality (spec case 9). The one exception is the MOIM turn-context
    /// block, whose timestamp is read at build time: it is the sanctioned
    /// ephemeral suffix, regenerated on both paths and never persisted.
    ///
    /// The snapshot's two channels stay two channels all the way to the wire:
    /// `durable` is the only thing a provider may mark, `tail` is serialized
    /// after every marker. This is also where `EngineConfig::cache_static`
    /// (still a bool this phase) becomes a [`CachePolicy`], carrying
    /// `EngineConfig::cache_ttl` straight through as `prefix_ttl` — the
    /// serializer, not this layer, decides which markers actually honor it.
    fn compose_request(
        &self,
        snapshot: &crate::actor::Snapshot,
        estimate: u64,
        sample_no: u32,
    ) -> SamplingRequest {
        let window = self.active.profile.context_window.max(1);
        let used_pct = self
            .shared
            .config
            .show_context_pct
            .then(|| (estimate.saturating_mul(100) / window).min(100) as u8);
        let now_ms = self.shared.clock.now_ms();
        let turn_context = hotl_context::turn_context(
            now_ms,
            &self.shared.cwd,
            used_pct,
            sample_no,
            &hotl_context::TurnBudget {
                // `spent` crosses a fold and `sample_no` does not, but a
                // speculative build runs one step ahead of `spent` (admission
                // dispatches before `drive` counts). The larger is the step
                // this request actually is.
                spent: self.counters.spent.max(sample_no as i64),
                max: self.shared.config.max_turns,
                elapsed_s: now_ms.saturating_sub(self.counters.started_ms.unwrap_or(now_ms)) / 1000,
                // No producer yet: the goal loop is deliberately uncapped
                // (0048 OD1) and a workflow's deadline never reaches the
                // engine. The seam is here for the first one that does.
                remaining: None,
            },
        );
        SamplingRequest {
            model: self.models[self.counters.model_idx].clone(),
            max_tokens: self.active.profile.max_tokens,
            system: Arc::clone(&self.shared.system),
            items: Arc::clone(&snapshot.durable),
            ephemeral_tail: Arc::clone(&snapshot.tail),
            tools: Arc::clone(self.tool_defs()),
            thinking: self.shared.config.thinking,
            effort: self.shared.effective_effort(),
            cache: if self.shared.config.cache_static {
                CachePolicy::Static {
                    prefix_ttl: self.shared.config.cache_ttl,
                }
            } else {
                CachePolicy::Off
            },
            turn_context: Some(turn_context),
            cache_key: Some(Arc::clone(&self.shared.session_id)),
            output_format: self.counters.output_format.clone(),
        }
    }

    /// Drain the provider stream (cancel-biased), forwarding deltas. Takes
    /// the stream rather than the request because an adopted speculative
    /// sample arrives as a stream that is already part-consumed — the
    /// buffered prefix chained onto the rest (§Causal groups (b)).
    async fn collect_stream(
        &mut self,
        stream: BoxStream<'static, Result<StreamEvent, ProviderError>>,
        attempt: u32,
    ) -> Result<
        (
            StopReason,
            TokenUsage,
            Vec<Value>,
            Option<String>,
            Vec<String>,
        ),
        SampleEnd,
    > {
        let mut stream = stream;
        let mut completed = None;
        self.usage_so_far = None;
        let mut cut_off: Vec<String> = Vec::new();
        // The provider's request id for this attempt, from `Started`.
        let mut request_id: Option<String> = None;
        // The two facts the re-sample decision needs. `saw_first_byte`
        // separates "the provider never answered" (the availability ladder's
        // job, model fallback and all) from "it answered and then died";
        // `sealed_tool_use` is the veto — a closed `tool_use` block is the
        // model's committed intent, and re-sampling would either duplicate
        // its side effects or drop them silently.
        let mut saw_first_byte = false;
        let mut sealed_tool_use = false;
        let mut open_tool_use: Option<usize> = None;
        // Answer text the surface rendered: what a re-sample has to take
        // back. Streamed reasoning stays on screen — it is still true.
        let mut forwarded_answer = false;
        // The thinking-stall watchdog (0071 T2): armed from a thinking
        // block's start to its end, reset by every delta inside it.
        let mut open_thinking: Option<usize> = None;
        let mut last_thinking = tokio::time::Instant::now();
        let stall = self.shared.config.thinking_stall;
        // 0062 T3: writing-a-tool-call liveness, cumulative per sample; a new
        // call reports at once, then at most every 250 ms, and once more sealed.
        let mut input_calls: u32 = 0;
        let mut input_bytes: u64 = 0;
        let mut input_last_frame: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(SampleEnd::Cancelled),
                // Fires only while a thinking block is open and has gone
                // quiet. Dropping the stream closes the body — no drain: the
                // socket is alive and would ping forever.
                _ = tokio::time::sleep_until(last_thinking + stall), if open_thinking.is_some() => {
                    drop(stream);
                    let reason = format!("thinking block stalled for {}s", stall.as_secs());
                    if !sealed_tool_use && attempt <= STREAM_RETRY_MAX {
                        return Err(SampleEnd::Interrupted {
                            attempt,
                            delay: retry::base_delay(attempt),
                            reason,
                            status: None,
                            request_id: request_id.clone(),
                            discarded_partial: forwarded_answer,
                        });
                    }
                    return Err(SampleEnd::Fatal(reason));
                }
                next = stream.next() => match next {
                    Some(Ok(event)) => {
                        if !matches!(event, StreamEvent::Retrying { .. }) {
                            saw_first_byte = true;
                            self.ledger.stamp(Phase::FirstByte);
                        }
                        match &event {
                            StreamEvent::Started { request_id: id } => {
                                request_id = id.clone();
                            }
                            StreamEvent::BlockStart { index, kind } if kind == "tool_use" => {
                                open_tool_use = Some(*index);
                                input_calls += 1;
                                input_last_frame = None;
                            }
                            StreamEvent::BlockStart { index, kind } if kind == "thinking" => {
                                open_thinking = Some(*index);
                                last_thinking = tokio::time::Instant::now();
                            }
                            StreamEvent::ToolInputDelta { json, .. } => {
                                input_bytes += json.len() as u64;
                            }
                            StreamEvent::ToolInputCutOff { id } => {
                                cut_off.push(id.clone());
                            }
                            StreamEvent::UsageSoFar { usage } => {
                                self.usage_so_far = Some(*usage);
                            }
                            StreamEvent::BlockEnd { index } if open_tool_use == Some(*index) => {
                                sealed_tool_use = true;
                            }
                            StreamEvent::BlockEnd { index } if open_thinking == Some(*index) => {
                                open_thinking = None;
                            }
                            StreamEvent::TextDelta { .. } => {
                                forwarded_answer = true;
                            }
                            // A delta is a delta, empty ones included.
                            StreamEvent::ThinkingDelta { .. } => {
                                last_thinking = tokio::time::Instant::now();
                            }
                            _ => {}
                        }
                        // A sealed block flushes its final count past the throttle.
                        let sealed_now = matches!(&event, StreamEvent::BlockEnd { index } if open_tool_use == Some(*index));
                        if sealed_now
                            || matches!(&event, StreamEvent::BlockStart { kind, .. } if kind == "tool_use")
                            || matches!(&event, StreamEvent::ToolInputDelta { .. })
                        {
                            let now = tokio::time::Instant::now();
                            if sealed_now
                                || input_last_frame
                                    .is_none_or(|t| now - t >= TOOL_INPUT_PROGRESS_INTERVAL)
                            {
                                input_last_frame = Some(now);
                                // Lossy on purpose: `ToolStart` is the truth.
                                let _ = self.events.try_send(EngineEvent::ToolInputProgress {
                                    calls: input_calls,
                                    bytes: input_bytes,
                                });
                            }
                        }
                        if let StreamEvent::Completed { stop, usage, blocks } = event {
                            self.usage_so_far = None;
                            self.ledger.stamp(Phase::LastBlockEnd);
                            completed = Some((
                                stop,
                                usage,
                                blocks,
                                request_id.clone(),
                                std::mem::take(&mut cut_off),
                            ));
                        } else {
                            self.forward(event).await;
                        }
                    }
                    // An error event is terminal for the provider's own
                    // generator, so draining to end-of-stream here costs one
                    // more poll — and it is what tells a stream it was
                    // consumed rather than abandoned mid-flight.
                    Some(Err(e)) if retry::is_context_overflow(&e) => {
                        drain_to_end(&mut stream).await;
                        return Err(SampleEnd::ContextFull);
                    }
                    Some(Err(e)) => {
                        // A3: the provider's own ladder wraps only the
                        // pre-stream send, so before this a 529 one byte in
                        // ended the turn. Nothing before the first byte
                        // changes — that path still falls through to the
                        // availability rung below.
                        if saw_first_byte && !sealed_tool_use && attempt <= STREAM_RETRY_MAX {
                            if let retry::Decision::Retry { delay, .. } = retry::classify(&e, attempt) {
                                drain_to_end(&mut stream).await;
                                return Err(SampleEnd::Interrupted {
                                    attempt,
                                    delay,
                                    reason: e.to_string(),
                                    status: retry::status_of(&e),
                                    request_id: request_id.clone(),
                                    discarded_partial: forwarded_answer,
                                });
                            }
                        }
                        // The one place the error is still typed (0050 T3
                        // moved this arm out of `sample`), so it is where the
                        // goal gate's "the owner must act" fact is decided.
                        self.unrecoverable = retry::is_unrecoverable(&e);
                        drain_to_end(&mut stream).await;
                        return Err(if retry::is_availability(&e) {
                            SampleEnd::Unavailable(e.to_string())
                        } else {
                            SampleEnd::Fatal(e.to_string())
                        });
                    }
                    None => break,
                }
            }
        }
        completed.ok_or_else(|| {
            SampleEnd::Fatal(
                "the model's reply ended early with no finish signal. Send the prompt again."
                    .into(),
            )
        })
    }

    /// Anchored context estimate for the next request: the provider-reported
    /// cost of the last sample plus the (overcounting) estimate of everything
    /// appended since, plus the ephemeral tail.
    ///
    /// The tail is a visible, named term rather than something riding inside
    /// the anchored slice — but it is the *same* term: `estimate_items` is a
    /// sum over items, so `durable[len..] ++ tail` and `durable[len..]` plus
    /// `tail` are equal by construction. The totals are identical to what a
    /// flat snapshot produced.
    fn estimate_tokens(&self, snapshot: &crate::actor::Snapshot) -> u64 {
        let profile = &self.active.profile.token_profile;
        anchored_estimate(
            self.anchor,
            self.shared.system_estimate,
            &snapshot.durable,
            snapshot.durable_estimate,
            profile,
        ) + hotl_context::tokens::estimate_items_with(&snapshot.tail, profile)
    }

    /// Just-in-time nested AGENTS.md injection (M2) and the skill `paths:`
    /// hint (0068 D3), deduped per turn and against the projection (hints
    /// from earlier turns are in the snapshot).
    fn subdir_hints(&mut self, uses: &[ToolUse]) -> Vec<Item> {
        let mut out = Vec::new();
        for tu in uses {
            let Some(path) = tu.input.get("path").and_then(Value::as_str) else {
                continue;
            };
            // The human half of a truncation notice has no channel mid-turn;
            // the model half rides inside the envelope.
            for (marker, item, _notice) in hotl_context::nested_instructions_unless(
                &self.shared.cwd,
                Path::new(path),
                self.shared.config.instructions_max_bytes,
                |marker| self.injected_hints.contains(marker),
            ) {
                if self.fresh_hint(marker) {
                    out.push(item);
                }
            }
            // One hint per skill per session; a path outside cwd never matches.
            let Some(rel) = hotl_context::relative_to_cwd(&self.shared.cwd, Path::new(path)) else {
                continue;
            };
            for rule in self.shared.config.skill_paths.clone().iter() {
                if !rule.matches(&rel) {
                    continue;
                }
                let (marker, item) = hotl_context::skill_hint(&rule.name, &rel);
                if self.fresh_hint(marker) {
                    out.push(item);
                }
            }
        }
        out
    }

    fn fresh_hint(&mut self, marker: String) -> bool {
        if self.injected_hints.contains(&marker) {
            return false;
        }
        let fresh = !self.in_projection(&marker);
        self.injected_hints.insert(marker);
        fresh
    }

    fn in_projection(&self, marker: &str) -> bool {
        let Some(snapshot) = &self.last_snapshot else {
            return false;
        };
        // Durable only: a hint is deduped against what is actually committed,
        // and nothing ephemeral is ever a hint item anyway.
        snapshot.durable.iter().any(|i| {
            matches!(
                &**i,
                Item::User {
                    text,
                    synthetic: Some(
                        hotl_types::SyntheticReason::SubdirInstructions
                            | hotl_types::SyntheticReason::SkillHint
                    ),
                    ..
                } if text.contains(marker)
            )
        })
    }

    /// Evict an oversized *successful* tool result to a masked blob (T4),
    /// replacing it in-context with a head+tail preview + a read-it pointer.
    /// The deliberate 3-chars/token overcount (M2) evicts a bit early. A
    /// failed blob write leaves the full content in place — eviction is an
    /// optimization, never a data-loss path.
    async fn maybe_evict(&self, tu: &ToolUse, outcome: &mut ToolOutcome) {
        let threshold = evict_threshold(&self.shared.config, &tu.name);
        if threshold == 0 || outcome.is_error {
            return;
        }
        if hotl_context::tokens::estimate_text_with(
            &outcome.content,
            &self.active.profile.token_profile,
        ) <= threshold
        {
            return;
        }
        // Cut the preview before the content moves; on any failure the
        // content comes back — eviction is never a data-loss path.
        let content = std::mem::take(&mut outcome.content);
        let (preview, tail_line) = spill_preview(&content);
        let total = content.len();
        let (tx, rx) = oneshot::channel();
        let cmd = SessionCmd::WriteBlob {
            tool_use_id: tu.id.clone(),
            content,
            reply: tx,
        };
        if let Err(mpsc::error::SendError(cmd)) = self.cmd_tx.send(cmd).await {
            if let SessionCmd::WriteBlob { content, .. } = cmd {
                outcome.content = content;
            }
            return;
        }
        match rx.await {
            Ok(Ok(path)) => {
                outcome.content = format!(
                    "{preview}\n<evicted total_bytes={total} file=\"{path}\">Full output saved. \
                     Read it with the read tool (path above); use offset/limit to page — the \
                     tail is at offset {tail_line}.</evicted>"
                );
            }
            // Blob write failed: the actor handed the content back.
            Ok(Err(content)) => outcome.content = content,
            // Actor gone mid-write (session closing): keep the preview.
            Err(_) => outcome.content = preview,
        }
    }

    /// The speculative digest, if one was fired and finished in time.
    async fn take_speculation(&mut self) -> Option<crate::SpecDigest> {
        let task = self.speculation.take()?;
        let billed = Arc::clone(&task.billed);
        let digest = await_speculation(task.handle, &self.cancel, SPECULATION_WAIT).await;
        if digest.is_none() {
            self.usage += *billed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        digest
    }

    /// Give up a speculative digest and report only what it cost (0051
    /// decision 6). The clearing rung, unlike a fold, has no use for the
    /// digest — reclaiming results drops the estimate back below
    /// [`SPECULATE_TRIGGER`], so the fold it was computed for is not going to
    /// happen.
    fn abandon_speculation(&mut self) -> TokenUsage {
        let Some(task) = self.speculation.take() else {
            return TokenUsage::default();
        };
        task.handle.abort();
        task.billed()
    }

    async fn bill(&mut self, usage: TokenUsage) -> Option<f64> {
        self.usage += usage;
        let cost = self
            .shared
            .config
            .prices
            .cost_usd(&self.models[self.counters.model_idx], &usage);
        if let Some(pct) = self.shared.add_spend(cost.unwrap_or(0.0)) {
            self.emit(EngineEvent::BudgetNotice {
                pct,
                used_usd: self.shared.spent_usd(),
                cap_usd: self.shared.config.max_cost_usd,
            })
            .await;
        }
        cost
    }

    async fn bill_unfinished(&mut self) {
        if let Some(usage) = self.usage_so_far.take() {
            self.bill(usage).await;
        }
    }

    async fn drop_speculative(&mut self, mut spec: Speculation) {
        if let Some(usage) = spec.reported() {
            self.bill(usage).await;
        }
    }

    async fn settle_leftovers(&mut self) {
        if let Some(spec) = self.speculative.take() {
            self.drop_speculative(spec).await;
        }
        let abandoned = self.abandon_speculation();
        self.usage += abandoned;
    }

    /// The sample boundary: barrier (b)'s ticket drain, then the refresh —
    /// with an un-adopted speculative stream pulled **concurrently**. That
    /// overlap is what §Causal groups (b) buys: the boundary group's fsync
    /// and the next sample's first bytes are in flight at the same time.
    ///
    /// The refresh is what the boundary waits on, never the stream: a
    /// stalled provider must not wedge a turn, so filling the buffer only
    /// ever gets the time the refresh takes.
    async fn boundary(&mut self) -> (Commit, Option<Arc<crate::actor::ProjectionHead>>) {
        // Disjoint field borrows, so the two futures below can run at once.
        let Turn {
            pipeline,
            speculative,
            head,
            ..
        } = self;
        let refresh = async {
            // Barrier (b) (commit-protocol.md §Pipelined commits): what the
            // next sample is built from must be a projection that already
            // contains everything this turn committed. The drain IS the
            // barrier — a ticket is the only place a sealed log is reported,
            // so waiting on the published head alone would wait forever on
            // one — and the watch wait below FOLLOWS it, never replaces it.
            let commit = pipeline.drain().await;
            // The wait FOLLOWS the drain and never substitutes for it: on a
            // sealed log the published head stops advancing at precisely the
            // moment the news is sitting in an unread ticket, so a turn that
            // waited here would wait forever (§Read invariant).
            if !commit.ok() {
                return (commit, None);
            }
            let head = match pipeline.ack_seq() {
                Some(my_ack_seq) => head
                    .wait_for(|head| head.epoch() >= my_ack_seq)
                    .await
                    .ok()
                    .map(|head| Arc::clone(&head)),
                // Nothing committed yet this turn (its first sample):
                // whatever the actor last published already contains the
                // prompt that spawned this turn — appended, applied and
                // published before the spawn.
                None => Some(Arc::clone(&head.borrow())),
            };
            (commit, head)
        };
        let mut refresh = std::pin::pin!(refresh);
        match speculative.as_mut() {
            Some(spec) => tokio::select! {
                refreshed = &mut refresh => refreshed,
                // The buffer filled first: stop overlapping and finish the
                // refresh, which is the only thing adoption may be gated on.
                _ = spec.fill() => refresh.await,
            },
            None => refresh.await,
        }
    }

    /// Optimistic next-sample dispatch (commit-protocol.md §Causal groups
    /// (b)): the boundary group is forwarded and its id is already known, so
    /// build the next request from the blocks and results in hand and send
    /// it — un-adopted, under no claim at all. The refresh at the next
    /// boundary decides whether it counts.
    ///
    /// Only ever called where the turn is about to sample again, and only
    /// under `AckMode::Pipelined` (a `Sync` proposal issues no ticket, so
    /// there is no `expected_leaf` to adopt against — which is also what
    /// keeps the `Sync` comparison run speculation-free).
    fn speculate(&mut self) {
        // A turn that has spent its step budget ends at the top of the next
        // `drive` iteration without sampling, so a dispatch here would be a
        // billed call for a sample that never happens. Mirrors `drive`'s own
        // loop condition, negative = unlimited included.
        let bound = self.shared.config.max_turns;
        let will_sample_again = bound < 0 || self.counters.spent < bound;
        if self.cancel.is_cancelled() || self.speculative.is_some() || !will_sample_again {
            return;
        }
        let Some(predicted) = self.predicted_snapshot() else {
            return;
        };
        self.dispatch_speculative(predicted);
    }

    /// 0033 Task 10: the admission handoff. Park the prompt's ticket (the
    /// window is empty — never blocks) and dispatch sample 1 speculatively;
    /// the first `boundary()` then does everything else unmodified — waits
    /// this turn's own `ack_seq`, refreshes the head (which applied the
    /// prompt on ack), and the existing leaf-equality filter in `sample()`
    /// adopts or drops.
    async fn admit(&mut self, admission: crate::Admission) {
        let _ = self.pipeline.submit(admission.ticket).await;
        self.dispatch_speculative(admission.predicted);
    }

    /// Remember what just went on the wire (0073 D1).
    fn note_dispatch(&mut self, request: &SamplingRequest) {
        self.last_request = Some(request.clone());
        self.last_dispatched = Some(tokio::time::Instant::now());
    }

    /// Arm the cache keep-alive for the tool batch about to run (0073 D2,
    /// D3): `None` when the gate says a ping would not pay for itself.
    fn arm_keepalive(&self) -> Option<crate::keepalive::KeepAliveGuard> {
        use crate::keepalive;
        let last = self.last_request.as_ref()?;
        let dispatched = self.last_dispatched?;
        let model = &self.models[self.counters.model_idx];
        let prefix = keepalive::prefix_tokens(&self.last_usage);
        let book = &self.shared.config.prices;
        let saving = keepalive::projected_saving_usd(book, model, prefix);
        let ping_cost = keepalive::ping_cost_usd(book, model, prefix).unwrap_or(0.0);
        if !keepalive::should_ping(
            last.cache,
            self.shared.config.cache_warming,
            self.shared
                .keepalive_rejected
                .load(std::sync::atomic::Ordering::Relaxed),
            saving,
            self.shared.spent_usd(),
            self.shared.config.max_cost_usd,
            ping_cost,
        ) {
            return None;
        }
        let after = self.shared.config.cache_keepalive_after;
        Some(keepalive::KeepAlive::arm(
            Arc::clone(&self.active.provider),
            keepalive::ping_request(last),
            dispatched + after,
            after,
            Arc::clone(&self.shared.keepalive_rejected),
        ))
    }

    /// The shared dispatch tail of [`Turn::speculate`] and the admission
    /// path: build the predicted request and put it on the wire un-adopted.
    /// `expected_leaf` is the pipeline's newest committed unit in both —
    /// at admission, that names the prompt entry itself.
    fn dispatch_speculative(&mut self, predicted: crate::actor::Snapshot) {
        let Some(expected_leaf) = self.pipeline.leaf().map(str::to_string) else {
            return;
        };
        let Some(request) = self.speculative_request(&predicted) else {
            return;
        };
        self.note_dispatch(&request);
        let stream = self.active.provider.stream(request);
        self.speculative = Some(Speculation {
            expected_leaf,
            stream: SyncStream::new(stream),
            buffered: Vec::new(),
            terminal: false,
        });
    }

    /// What the next head will contain if nothing intervenes: the durable
    /// projection this sample was built from, plus everything this turn
    /// committed since. Under leaf equality this is not a guess: no other
    /// entry can have landed, so it is the same list the sequential rebuild
    /// would read.
    ///
    /// The ephemeral tail is *carried*, not re-derived: todos can only have
    /// changed by way of a durable `Todos` entry, which would move the leaf
    /// and refuse the adoption. With the two channels separate there is no
    /// splice to undo and redo — the prediction is an append, which is what
    /// the projection is.
    fn predicted_snapshot(&self) -> Option<crate::actor::Snapshot> {
        let last = self.last_snapshot.as_ref()?;
        let mut durable = Vec::with_capacity(last.durable.len() + self.projected_tail.len());
        durable.extend(last.durable.iter().cloned());
        durable.extend(self.projected_tail.iter().cloned());
        Some(crate::actor::Snapshot {
            durable: Arc::new(durable),
            // A handful of items at most — summed on demand, not tracked.
            durable_estimate: last.durable_estimate
                + self
                    .projected_tail
                    .iter()
                    .map(|i| {
                        hotl_context::tokens::estimate_item_with(
                            i,
                            &self.active.profile.token_profile,
                        )
                    })
                    .sum::<u64>(),
            durable_image_bytes: last.durable_image_bytes
                + hotl_context::tokens::image_b64_bytes(&self.projected_tail),
            tail: Arc::clone(&last.tail),
        })
    }

    /// Serialize + mask every entry (commit-protocol.md §Proposal payloads)
    /// and commit them via [`SessionCmd::ProposePrepared`] — the type-level
    /// single-serialization-site enforcement point (task 8 requirement 4):
    /// this is the ONLY place a `Turn` reaches the log, and it can only
    /// reach it with `PreparedPayload`, never a raw `EntryPayload`.
    async fn propose(&self, entries: Vec<Proposed>, stage: crate::SampleStage) -> Commit {
        let epoch = self.shared.rules_epoch();
        let commit = self.propose_at_epoch(&entries, epoch, stage).await;
        if commit != Commit::StaleEpoch {
            return commit;
        }
        // Rare (today unreachable in production — `rules_epoch` is constant
        // for the life of a session): the masking rules' epoch advanced
        // between build and send. Re-mask under the now-current epoch and
        // resend once (commit-protocol.md: "the turn re-masks and
        // re-proposes ... rare, correct"). `entries` was only ever borrowed
        // by `propose_at_epoch`, so this costs nothing on the common path.
        let epoch = self.shared.rules_epoch();
        self.propose_at_epoch(&entries, epoch, stage).await
    }

    async fn propose_at_epoch(
        &self,
        entries: &[Proposed],
        epoch: u32,
        stage: crate::SampleStage,
    ) -> Commit {
        match self.send(entries, epoch, crate::AckMode::Sync, stage).await {
            Ok(reply) => Commit::from_reply(Some(reply)),
            Err(commit) => commit,
        }
    }

    /// [`Turn::propose`]'s pipelined twin (commit-protocol.md §Pipelined
    /// commits): the actor answers with a ticket the moment it forwards, and
    /// the turn goes back to work. Durability is settled at the next barrier
    /// — which is where a sealed log is reported, at most [`ACK_WINDOW`]
    /// commits later.
    ///
    /// Only proposals the protocol lets run ahead reach here: the
    /// `Completed`-boundary assistant+usage `Group` (S2c), the tool-results
    /// batch entry (plus any subdir-instruction entries riding with it) and
    /// the Done-branch gate nudge. The ask journal stays `Sync`, because §2b
    /// requires the ask to be durable *before* it surfaces.
    ///
    /// `stage` is the proposer's declaration that its sample had closed —
    /// what the actor's held-steer release checks (see
    /// [`crate::SampleStage`]). Every site here passes `AtBoundary` today;
    /// a future intra-sample commit must pass `InSample` and will then trip
    /// that assertion rather than silently invert a held steer.
    async fn propose_pipelined(
        &mut self,
        entries: Vec<Proposed>,
        stage: crate::SampleStage,
    ) -> Commit {
        if self.shared.config.ack_mode == crate::AckMode::Sync {
            return self.propose(entries, stage).await;
        }
        let epoch = self.shared.rules_epoch();
        let commit = self.submit_pipelined(&entries, epoch, stage).await;
        if commit != Commit::StaleEpoch {
            return commit;
        }
        let epoch = self.shared.rules_epoch();
        self.submit_pipelined(&entries, epoch, stage).await
    }

    async fn submit_pipelined(
        &mut self,
        entries: &[Proposed],
        epoch: u32,
        stage: crate::SampleStage,
    ) -> Commit {
        match self
            .send(entries, epoch, crate::AckMode::Pipelined, stage)
            .await
        {
            Ok(crate::ProposeReply::Ticket(ticket)) => self.pipeline.submit(ticket).await,
            Ok(other) => Commit::from_reply(Some(other)),
            Err(commit) => commit,
        }
    }

    /// Prepare every entry and hand the proposal to the actor. `Err` is a
    /// build or send failure, never the actor's own answer.
    async fn send(
        &self,
        entries: &[Proposed],
        epoch: u32,
        mode: crate::AckMode,
        stage: crate::SampleStage,
    ) -> Result<crate::ProposeReply, Commit> {
        let masker = self.shared.masker();
        let mut prepared = Vec::with_capacity(entries.len());
        for payload in entries {
            match prepare_entry(payload, masker, epoch).await {
                Ok(entry) => prepared.push(entry),
                Err(e) => {
                    debug_assert!(
                        matches!(e, PrepareError::Offload),
                        "EntryPayload serialization must not fail for hotl's own payload shapes"
                    );
                    return Err(Commit::from_prepare_error(e));
                }
            }
        }
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCmd::ProposePrepared {
                proposal: crate::EntryProposal::of(prepared),
                stage,
                mode,
                reply: tx,
            })
            .await
            .is_err()
        {
            return Err(Commit::Gone);
        }
        rx.await.map_err(|_| Commit::Gone)
    }

    /// Ask the human via the event channel; a dropped reply means deny.
    /// The ask is committed durably *before* it surfaces (§2b `pending_ask`)
    /// and its resolution *after* (`ask_resolved`) — so a process that dies
    /// mid-ask leaves a dangling record that resume re-surfaces. The log
    /// records are best-effort: a sealed log never blocks the ask itself.
    async fn ask(
        &self,
        call: AskCall<'_>,
        summary: String,
        why: Option<String>,
        session_grant: Option<String>,
    ) -> AskReply {
        // Chokepoint (Vuln 8): `summary`/`why` are model-influenced text about
        // to be rendered into the human's y/N prompt. Flatten each to a single
        // control-free line here — once, for every tool — so none can smuggle a
        // terminal escape or a line-erase into the approval the human acts on.
        let summary = hotl_types::sanitize::safe_summary(&summary);
        let why = why.map(|w| hotl_types::sanitize::safe_summary(&w));
        let bash = matches!(&call, AskCall::Tool(tu, _) if tu.name == "bash");
        let why = match bash.then(|| self.shared.first_bash_ask_note()).flatten() {
            Some(gaps) => Some(match why {
                Some(w) => format!("{w} · {gaps}"),
                None => gaps.to_string(),
            }),
            None => why,
        };
        let id = hotl_types::new_ulid();
        // INVARIANT: the ask itself never blocks on the log — a sealed log
        // degrades the audit record, never the human moment. Enforced by
        // construction (both results are deliberately discarded).
        let _ = self
            .propose(
                vec![Proposed::Other(EntryPayload::PendingAsk {
                    id: id.clone(),
                    summary: summary.clone(),
                    protected_why: why.clone(),
                })],
                // An ask only ever fires from inside a tool phase, i.e.
                // after the sample that requested the call has closed.
                crate::SampleStage::AtBoundary,
            )
            .await;
        // Notification (tier-1 gap #7, the `hotl watch`/desktop seam): the
        // agent is blocked on a human, right before the ask actually
        // surfaces. Fire-and-forget — never awaited on this hot path.
        // §S1 HookRouter gate: a masked-off (or hook-less) session skips
        // even the `summary.clone()` this would otherwise pay for.
        crate::hooks::hook_gate!(
            self.shared.hooks,
            self.shared.hook_mask(),
            crate::hooks::EventMask::NOTIFICATION,
            |hooks| {
                crate::hooks::notify(
                    hooks,
                    &self.shared.notifications,
                    crate::hooks::NotificationKind::Blocked,
                    summary.clone(),
                );
            },
            else {}
        );
        let (tx, rx) = oneshot::channel();
        let (call_id, tool, input, origin) = match call {
            AskCall::Tool(tu, input) => (
                tu.id.clone(),
                tu.name.clone(),
                input.clone(),
                crate::AskOrigin::Tool,
            ),
            AskCall::Loop => (
                format!("loop-{id}"),
                String::new(),
                Value::Null,
                crate::AskOrigin::Loop,
            ),
        };
        let event = EngineEvent::Ask {
            summary,
            protected_why: why,
            call_id,
            tool,
            input,
            origin,
            session_grant,
            reply: tx,
        };
        let interrupted = || AskReply::Deny {
            message: Some("the user interrupted the turn".into()),
        };
        let sent = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            sent = self.events.send(event) => Some(sent.is_ok()),
        };
        let reply = match sent {
            None => interrupted(),
            Some(false) => AskReply::Deny { message: None },
            Some(true) => {
                // Race the human's reply against the interrupt token: an ask must
                // never pin a turn the user has already cancelled (the batch loop
                // sees the cancellation at the next chunk boundary and ends).
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => interrupted(),
                    reply = rx => reply.unwrap_or(AskReply::Deny { message: None }),
                }
            }
        };
        let allowed = matches!(
            reply,
            AskReply::Allow
                | AskReply::AllowWithSecretReads
                | AskReply::AllowForSession
                | AskReply::AllowEdited { .. }
                | AskReply::Respond { .. }
        );
        let _ = self
            .propose(
                vec![Proposed::Other(EntryPayload::AskResolved { id, allowed })],
                crate::SampleStage::AtBoundary,
            )
            .await;
        reply
    }

    async fn emit(&self, event: EngineEvent) {
        tokio::select! {
            biased;
            _ = self.events.send(event) => {}
            _ = self.cancel.cancelled() => {}
        }
    }

    /// Forward a provider delta as a surface event.
    async fn forward(&self, event: StreamEvent) {
        let mapped = match event {
            StreamEvent::TextDelta { text, .. } => EngineEvent::TextDelta(text),
            StreamEvent::ThinkingDelta { text, .. } => EngineEvent::ThinkingDelta(text),
            // The provider's own pre-stream ladder: nothing was rendered yet,
            // so there is nothing to take back.
            StreamEvent::Retrying {
                attempt,
                max,
                reason,
                delay_ms,
                status,
                request_id,
            } => EngineEvent::Retrying {
                attempt,
                max,
                reason,
                delay_ms,
                status,
                request_id,
                scope: crate::RetryScope::Sample,
                discarded_partial: false,
            },
            _ => return,
        };
        self.emit(mapped).await;
    }
}

/// Poll a stream that has already reported its terminal error to its end,
/// bounded so a misbehaving provider cannot turn "finish the stream" into a
/// second unbounded await.
pub(crate) async fn drain_to_end(
    stream: &mut BoxStream<'static, Result<StreamEvent, ProviderError>>,
) {
    for _ in 0..DRAIN_MAX {
        if stream.next().await.is_none() {
            return;
        }
    }
}

/// Events [`drain_to_end`] will poll past a terminal error before giving up.
const DRAIN_MAX: usize = 64;

/// Anchored context estimate for the next request: the provider-reported cost
/// of the last sample plus the (overcounting) estimate of everything appended
/// since. Falls back to the projection's O(1) running sum before the first
/// sample (0033 Task 7 — `durable_estimate` equals a full walk of `durable`
/// by construction). Takes the **durable** projection — the ephemeral tail is
/// added by the one caller, [`Turn::estimate_tokens`], as its own term.
/// INVARIANT: everything committed after the anchored sample is counted exactly
/// once. Enforced by `the_anchor_counts_tool_results_even_with_todos_active` and
/// `compaction_still_triggers_with_todos_active`.
fn anchored_estimate<I: std::borrow::Borrow<Item>>(
    anchor: Option<(u64, usize)>,
    system_estimate: u64,
    durable: &[I],
    durable_estimate: u64,
    profile: &hotl_context::TokenProfile,
) -> u64 {
    use hotl_context::tokens;
    match anchor {
        Some((reported, len)) if durable.len() >= len => {
            reported + tokens::estimate_items_with(&durable[len..], profile)
        }
        _ => system_estimate + durable_estimate,
    }
}

/// Leading characters kept in a spill preview: enough to see what the command
/// was doing.
const EVICT_HEAD_CHARS: usize = 1536;
/// Trailing characters kept in a spill preview. A build log's verdict, a test
/// runner's summary and a stack trace's cause all live at the *end*, which the
/// old head-only preview threw away.
const EVICT_TAIL_CHARS: usize = 512;

/// The spill threshold for one tool: its own override if it has one, else the
/// session-wide [`EngineConfig::evict_threshold_tokens`].
fn evict_threshold(config: &crate::EngineConfig, tool: &str) -> u64 {
    config
        .evict_overrides
        .iter()
        .find(|(name, _)| name == tool)
        .map(|(_, t)| *t)
        .unwrap_or(config.evict_threshold_tokens)
}

/// A spilled result's in-context preview, plus the 1-based line the tail
/// starts on so the model can `read` straight to it. Head and tail are cut on
/// char boundaries; a body too small to split comes back whole (with line 1),
/// which keeps this total rather than conditional at the call site.
fn spill_preview(content: &str) -> (String, usize) {
    if content.len() <= EVICT_HEAD_CHARS + EVICT_TAIL_CHARS {
        return (content.to_string(), 1);
    }
    let head = hotl_types::text::clip_bytes(content, EVICT_HEAD_CHARS);
    let start = content.len() - hotl_types::text::tail_bytes(content, EVICT_TAIL_CHARS).len();
    let omitted = start - head.len();
    let tail_line = content[..start].matches('\n').count() + 1;
    (
        format!(
            "{head}\n… <{omitted} bytes omitted> …\n{}",
            &content[start..]
        ),
        tail_line,
    )
}

fn refused_results(refused: &[ToolUse], cut_off: &[String]) -> Vec<ToolResultItem> {
    let mut seen_cut = false;
    refused
        .iter()
        .map(|tu| {
            let text = if cut_off.contains(&tu.id) {
                seen_cut = true;
                CUT_OFF_CALL_TEXT
            } else if seen_cut {
                AFTER_CUT_OFF_CALL_TEXT
            } else {
                UNMATCHED_CUT_OFF_CALL_TEXT
            };
            pair(tu, text, true)
        })
        .collect()
}

fn pair(tu: &ToolUse, message: &str, is_error: bool) -> ToolResultItem {
    ToolResultItem {
        tool_use_id: tu.id.clone(),
        content: message.to_string(),
        is_error,
    }
}

/// In-batch identical-call dedup (0037 D6): calls in one batch with identical
/// `(name, input)` whose tool is `read_only && parallel_safe` execute once.
/// Returns the unique calls plus, per original call, the index of the unique
/// call that answers it — or `None` when nothing is duplicated (the common
/// case stays allocation-free). Mutating tools never dedup: duplicate
/// mutations are the model's to own and the doom guard's to catch. Identity
/// is [`CallSig`]'s own spelling, so "identical" here and in the doom
/// detector can never drift apart.
fn dedup_batch(
    uses: &[ToolUse],
    registry: &hotl_tools::Registry,
) -> Option<(Vec<ToolUse>, Vec<usize>)> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut unique: Vec<ToolUse> = Vec::with_capacity(uses.len());
    let mut fan: Vec<usize> = Vec::with_capacity(uses.len());
    let mut any_dup = false;
    for tu in uses {
        let dedupable = registry
            .get(&tu.name)
            .is_some_and(|t| t.read_only() && t.parallel_safe());
        let sig = format!("{}({})", tu.name, tu.input);
        match seen.get(&sig) {
            Some(&at) if dedupable => {
                fan.push(at);
                any_dup = true;
            }
            _ => {
                if dedupable {
                    seen.insert(sig, unique.len());
                }
                fan.push(unique.len());
                unique.push(tu.clone());
            }
        }
    }
    any_dup.then_some((unique, fan))
}

fn original_call(fan: Option<&[usize]>, unique_call: usize) -> usize {
    fan.and_then(|fan| fan.iter().position(|&at| at + 1 == unique_call))
        .map_or(unique_call, |at| at + 1)
}

/// Expand a deduplicated batch's results back to one `ToolResultItem` per
/// original call, in source order — the wire requires a result for every id.
fn fan_results(
    uses: &[ToolUse],
    fan: &[usize],
    mut unique: Vec<ToolResultItem>,
) -> Vec<ToolResultItem> {
    let mut left = vec![0usize; unique.len()];
    for &at in fan {
        left[at] += 1;
    }
    uses.iter()
        .zip(fan)
        .map(|(tu, &at)| {
            left[at] -= 1;
            let content = if left[at] == 0 {
                std::mem::take(&mut unique[at].content)
            } else {
                unique[at].content.clone()
            };
            ToolResultItem {
                tool_use_id: tu.id.clone(),
                content,
                is_error: unique[at].is_error,
            }
        })
        .collect()
}

/// Whether the todo reminder in a snapshot's **ephemeral tail** (see
/// [`crate::actor::Snapshot`] — the tail holds the rendered reminder, and only
/// when the list is non-empty) lists any `pending`/`in_progress` work. Reads
/// the render text directly rather than round-tripping through `Vec<Todo>`:
/// it's exactly what the model just sampled against, so the gate's read
/// matches what produced the reply.
fn unfinished_todos<I: std::borrow::Borrow<Item>>(tail: &[I]) -> bool {
    matches!(
        tail.last().map(std::borrow::Borrow::borrow),
        Some(Item::User {
            text,
            synthetic: Some(SyntheticReason::Todos),
            ..
        }) if text.contains("[ ]") || text.contains("[~]") || text.contains("[?]")
    )
}

fn unknown_tool(defs: &[ToolDef], name: &str) -> ToolOutcome {
    let available: Vec<_> = defs.iter().map(|d| d.name.as_str()).collect();
    ToolOutcome::err(format!(
        "Unknown tool `{name}`. Available tools: {}.",
        available.join(", ")
    ))
}

/// Doom-loop lookback: max period (3) × required repeats (3). The detector
/// only ever reads this many trailing signatures.
const DOOM_WINDOW: usize = 9;

/// One tool-call signature: a hash for cheap equality plus the display text
/// the ask embeds. The display rides along (bounded by [`DOOM_WINDOW`])
/// because the repeating block can span batches — it can't always be
/// re-derived from the current batch's tool uses.
#[derive(Debug)]
pub(crate) struct CallSig {
    hash: u64,
    display: String,
    /// Hash of the completed call's result content, backfilled by
    /// [`backfill_result_hashes`] once the batch joins; `None` while the call
    /// is still in flight (a just-dispatched batch, by construction).
    result_hash: Option<u64>,
}

impl CallSig {
    fn new(tu: &ToolUse) -> Self {
        let display = format!("{}({})", tu.name, tu.input);
        Self {
            hash: content_hash(&display),
            display,
            result_hash: None,
        }
    }
}

/// One flagged decision, keying the per-turn notice memo (0037 D5). `denied`
/// is part of the key so a `DenyFlagged` is never buried by an earlier
/// `AutoFlagged` on the same target (they are different decisions a human
/// reviews differently).
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct FlagKey {
    name: String,
    class: Option<hotl_tools::ProtectedClass>,
    /// The call's canonical path (or url) when the input carries one — page
    /// reads of one file share a key while distinct files don't — else the
    /// whole input, so unrelated calls of a pathless tool never coalesce.
    target: String,
    denied: bool,
}

impl FlagKey {
    fn new(
        tu: &ToolUse,
        input: &Value,
        class: Option<hotl_tools::ProtectedClass>,
        denied: bool,
    ) -> Self {
        let target = input
            .get("path")
            .or_else(|| input.get("url"))
            .and_then(Value::as_str)
            .map(|p| {
                // Canonical so two spellings of one file are one decision; the
                // raw string when it can't resolve (the target of a refused
                // write may not exist). A memo key, never displayed.
                dunce::canonicalize(p)
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| p.to_string())
            })
            .unwrap_or_else(|| input.to_string());
        Self {
            name: tu.name.clone(),
            class,
            target,
            denied,
        }
    }
}

fn content_hash(s: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

/// Fold a batch's new call signatures into the trailing window, evicting
/// from the front past [`DOOM_WINDOW`] (§S1 diet 2). A call's args are
/// final the moment it exists in `uses` — there is nothing to gain by
/// waiting for dispatch or a result — so `Turn::fold_doom_window` runs this
/// right at dispatch time instead of a separate pass in the caller. Kept
/// free of `Turn` so the fold order is unit-testable without an engine
/// harness (`fold_call_sigs_preserves_source_order_and_evicts_from_the_front`).
fn fold_call_sigs(window: &mut VecDeque<CallSig>, uses: &[ToolUse]) {
    window.extend(uses.iter().map(CallSig::new));
    while window.len() > DOOM_WINDOW {
        window.pop_front();
    }
}

/// Stamp a joined batch's window entries with their result hashes. The
/// window only evicts from the front, so the batch's sigs are its last
/// `results.len()` entries in order — align tails (a batch longer than
/// [`DOOM_WINDOW`] kept only its own tail at fold time).
fn backfill_result_hashes(window: &mut VecDeque<CallSig>, results: &[ToolResultItem]) {
    let n = results.len().min(window.len());
    let skip = window.len() - n;
    for (sig, r) in window
        .iter_mut()
        .skip(skip)
        .zip(&results[results.len() - n..])
    {
        sig.result_hash = Some(content_hash(&r.content));
    }
}

/// Repeating suffix patterns over tool-call signatures: any period p ≤ 3
/// whose block repeats 3× at the tail (a repetition detector).
fn detect_doom_loop(sigs: &[CallSig]) -> Option<String> {
    const REPEATS: usize = 3;
    for period in 1..=3usize {
        let need = period * REPEATS;
        if sigs.len() < need {
            continue;
        }
        let tail = &sigs[sigs.len() - need..];
        let block = &tail[..period];
        // Hash first (cheap), then the display string it already carries: a
        // 64-bit collision must not terminate a turn that was working (T3-8).
        // INVARIANT: only genuinely identical calls count as a repetition.
        // Enforced by `a_hash_collision_alone_is_not_a_doom_loop`.
        let same = |a: &CallSig, b: &CallSig| a.hash == b.hash && a.display == b.display;
        let identical_calls = tail
            .chunks(period)
            .all(|c| c.iter().zip(block).all(|(a, b)| same(a, b)));
        // Same call, same answer, no progress — the two *completed* repeat
        // blocks must agree elementwise before the just-dispatched third
        // (results unknown by construction) condemns the turn. Legitimate
        // polling repeats a call whose results keep changing; any `None` or
        // mismatch is conservative toward allowing, with `max_turns` as the
        // runaway backstop (0030 Task 7).
        let no_progress = tail[..period]
            .iter()
            .zip(&tail[period..2 * period])
            .all(|(a, b)| a.result_hash.is_some() && a.result_hash == b.result_hash);
        if identical_calls && no_progress {
            return Some(
                block
                    .iter()
                    .map(|s| s.display.as_str())
                    .collect::<Vec<_>>()
                    .join(" → "),
            );
        }
    }
    None
}

/// This batch's finished calls, in the shape [`crate::nudge`] reads. Only
/// calls that actually paired with a result are folded in — a batch cut short
/// after the first `expect` miss reports fewer results than uses.
fn nudge_ledger(
    uses: &[ToolUse],
    results: &[ToolResultItem],
    registry: &Registry,
) -> Vec<crate::nudge::Call> {
    uses.iter()
        .zip(results)
        .map(|(tu, r)| crate::nudge::Call {
            tool: tu.name.clone(),
            args_hash: content_hash(&tu.input.to_string()),
            result_hash: content_hash(&r.content),
            failure_hash: crate::nudge::failure_hash(&r.content),
            is_error: r.is_error,
            target: registry
                .get(&tu.name)
                .filter(|t| t.edits_files())
                .and_then(|_| tu.input.get("path"))
                .and_then(Value::as_str)
                .map(str::to_string),
            error_line: r.content.lines().next().unwrap_or_default().to_string(),
        })
        .collect()
}

/// Commands that mean "check the work" rather than "change it". Deliberately
/// short and prefix-matched at a word boundary: a table nobody can extend is
/// worse than one that misses a niche runner, which is what
/// `[behavior] verify_commands` is for.
const VERIFY_PREFIXES: &[&str] = &[
    "cargo test",
    "cargo nextest",
    "cargo check",
    "cargo clippy",
    "pytest",
    "npm test",
    "pnpm test",
    "yarn test",
    "go test",
    "make test",
    "just test",
];

/// Did this batch verify and nothing else? A batch that edited anything is
/// implementation however it ends — the effort schedule's `verify` rung is
/// for the read-and-check turn that follows the work, not the work itself.
fn batch_is_verify(uses: &[ToolUse], registry: &Registry, extra: &[String]) -> bool {
    let edited = uses
        .iter()
        .any(|tu| registry.get(&tu.name).is_some_and(|t| t.edits_files()));
    let verified = uses.iter().any(|tu| {
        tu.name == "bash"
            && tu
                .input
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|c| is_verify_command(c, extra))
    });
    verified && !edited
}

/// Any `&&`/`||`/`;`/`|`-separated segment whose first words name a runner.
/// Word-boundary matched, so `cargo testify` is not `cargo test`.
fn is_verify_command(command: &str, extra: &[String]) -> bool {
    command
        .split(['&', '|', ';', '\n'])
        .map(|seg| seg.split_whitespace().collect::<Vec<_>>().join(" "))
        .any(|seg| {
            VERIFY_PREFIXES
                .iter()
                .copied()
                .chain(extra.iter().map(String::as_str))
                .any(|p| {
                    let p = p.trim();
                    !p.is_empty()
                        && seg.starts_with(p)
                        && seg[p.len()..]
                            .chars()
                            .next()
                            .is_none_or(char::is_whitespace)
                })
        })
}

/// A MaxTokens stream can end inside a thinking block, leaving it unsigned;
/// echoed verbatim next request that is a 400. Signed blocks always pass.
fn prune_unsigned_trailing_thinking(blocks: &mut Vec<Value>) {
    if blocks.last().is_some_and(|b| {
        b.get("type").and_then(Value::as_str) == Some("thinking") && b.get("signature").is_none()
    }) {
        blocks.pop();
    }
}

/// Did the call actually run (0051 decision 1)? Everything except the
/// not-a-malfunction-and-not-retryable branch of [`Turn::apply_failure_budget`]
/// — a human denial, a hook block, an interrupted turn. `failed` is the
/// tool's own `is_error`; `chargeable` is whether the model could fix it by
/// trying again.
fn call_executed(failed: bool, chargeable: bool) -> bool {
    !(failed && !chargeable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The goal gate's stall brake rests on this line: a denied tool is not
    /// progress, so plan mode and `dontask` stall out cleanly. The
    /// end-to-end proof is `goal_gate::a_tool_call_resets_the_idle_count`.
    #[test]
    fn only_a_denial_fails_to_count_as_execution() {
        // A denial / hook block: `is_error`, not chargeable.
        assert!(!call_executed(true, false));
        // An ok result, and a genuine tool failure the model can retry.
        assert!(call_executed(false, true));
        assert!(call_executed(true, true));
        // A non-error the gate resolved without running (no such outcome
        // today) would still count — "it answered" is the weaker claim.
        assert!(call_executed(false, false));
    }

    fn sig(name: &str, input: Value) -> CallSig {
        CallSig::new(&ToolUse {
            id: "t".into(),
            name: name.into(),
            input,
        })
    }

    /// A haystack tool spills at its own, much lower threshold; a `read` —
    /// a file the model asked for in full — keeps the session-wide one.
    #[test]
    fn bash_and_grep_spill_at_their_own_threshold() {
        let config = crate::EngineConfig::default();
        assert_eq!(evict_threshold(&config, "bash"), 6_000);
        assert_eq!(evict_threshold(&config, "grep"), 6_000);
        assert_eq!(evict_threshold(&config, "read"), 20_000);
        // A ~7k-token body: over bash's threshold, under read's.
        let seven_k = hotl_context::tokens::estimate_text(&"x".repeat(21_000));
        assert!(seven_k > evict_threshold(&config, "bash"));
        assert!(seven_k <= evict_threshold(&config, "read"));
        // An override the owner set wins for the tool it names, and only it.
        let config = crate::EngineConfig {
            evict_overrides: vec![("bash".into(), 100)],
            ..Default::default()
        };
        assert_eq!(evict_threshold(&config, "bash"), 100);
        assert_eq!(evict_threshold(&config, "grep"), 20_000);
    }

    #[test]
    fn spill_preview_keeps_head_and_tail() {
        let body = format!(
            "{}{}{}",
            "H".repeat(EVICT_HEAD_CHARS),
            "M\n".repeat(4_000),
            "T".repeat(EVICT_TAIL_CHARS)
        );
        let (preview, tail_line) = spill_preview(&body);
        assert!(preview.starts_with(&"H".repeat(EVICT_HEAD_CHARS)));
        assert!(preview.ends_with(&"T".repeat(EVICT_TAIL_CHARS)));
        assert!(
            preview.contains("bytes omitted"),
            "the gap is named: {preview:.200}"
        );
        assert!(
            preview.len() < EVICT_HEAD_CHARS + EVICT_TAIL_CHARS + 64,
            "the preview is the two ends and a marker, nothing else"
        );
        assert_eq!(tail_line, 4_001, "the tail's 1-based line, for read offset");
        // Anything that already fits comes back whole rather than mangled.
        assert_eq!(spill_preview("short"), ("short".into(), 1));
    }

    #[test]
    fn prune_drops_only_an_unsigned_trailing_thinking_block() {
        let unsigned = json!({"type": "thinking", "thinking": "partial"});
        let signed = json!({"type": "thinking", "thinking": "done", "signature": "sig"});
        let text = json!({"type": "text", "text": "hi"});

        let mut blocks = vec![text.clone(), unsigned.clone()];
        prune_unsigned_trailing_thinking(&mut blocks);
        assert_eq!(blocks, vec![text.clone()]);

        let mut blocks = vec![text.clone(), signed.clone()];
        prune_unsigned_trailing_thinking(&mut blocks);
        assert_eq!(blocks, vec![text.clone(), signed]);

        // Non-thinking last block survives even when truncated.
        let mut blocks = vec![unsigned, text.clone()];
        prune_unsigned_trailing_thinking(&mut blocks);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1], text);
    }

    /// `sig` with a completed result — the shape a prior batch's entries
    /// have once `backfill_result_hashes` ran.
    fn done(name: &str, input: Value, result: &str) -> CallSig {
        let mut s = sig(name, input);
        s.result_hash = Some(content_hash(result));
        s
    }

    #[test]
    fn doom_detector_finds_periods() {
        // The last repeat block is the just-dispatched batch: in flight,
        // results unknown. The completed prior blocks carry identical results.
        let a = || done("read", json!({"path":"x"}), "same body");
        let b = || done("bash", json!({"command":"ls"}), "same listing");
        let a_now = || sig("read", json!({"path":"x"}));
        let b_now = || sig("bash", json!({"command":"ls"}));
        assert!(detect_doom_loop(&[a(), a(), a_now()]).is_some());
        let sigs = vec![a(), b(), a(), b(), a_now(), b_now()];
        assert!(detect_doom_loop(&sigs).is_some());
        assert!(detect_doom_loop(&[a(), a(), b_now()]).is_none());
        assert!(detect_doom_loop(&[a(), a()]).is_none());
        // The ask still shows the human-readable signatures.
        let pattern = detect_doom_loop(&[a(), a(), a_now()]).unwrap();
        assert_eq!(pattern, "read({\"path\":\"x\"})");
    }

    /// 0030 Task 7: identical calls whose completed results kept changing are
    /// polling — progress, not a loop. Only "same call, same answer" fires.
    #[test]
    fn changing_results_are_polling_not_a_doom_loop() {
        let poll = |r: &str| done("bash", json!({"command":"curl status"}), r);
        let now = || sig("bash", json!({"command":"curl status"}));
        assert!(detect_doom_loop(&[poll("queued"), poll("running"), now()]).is_none());
        // An all-in-flight triple (one batch of three) cannot fire either.
        assert!(detect_doom_loop(&[now(), now(), now()]).is_none());
        // Control: identical answers still condemn the third dispatch.
        assert!(detect_doom_loop(&[poll("queued"), poll("queued"), now()]).is_some());
    }

    #[test]
    fn backfill_stamps_the_windows_tail_in_order() {
        let mut window: VecDeque<CallSig> = VecDeque::new();
        fold_call_sigs(&mut window, &uses(&[("read", json!({"path": "old"}))]));
        window[0].result_hash = Some(1);
        fold_call_sigs(
            &mut window,
            &uses(&[
                ("read", json!({"path": "a"})),
                ("bash", json!({"command": "b"})),
            ]),
        );
        let results: Vec<ToolResultItem> = ["ra", "rb"]
            .iter()
            .map(|c| ToolResultItem {
                tool_use_id: "t".into(),
                content: (*c).into(),
                is_error: false,
            })
            .collect();
        backfill_result_hashes(&mut window, &results);
        assert_eq!(window[0].result_hash, Some(1), "prior entries untouched");
        assert_eq!(window[1].result_hash, Some(content_hash("ra")));
        assert_eq!(window[2].result_hash, Some(content_hash("rb")));

        // A batch longer than the window: only its tail survived the fold,
        // so the result slice's tail aligns with the window's tail.
        let mut window: VecDeque<CallSig> = VecDeque::new();
        let big: Vec<(&str, Value)> = (0..DOOM_WINDOW + 2).map(|i| ("t", json!(i))).collect();
        fold_call_sigs(&mut window, &uses(&big));
        assert_eq!(window.len(), DOOM_WINDOW);
        let results: Vec<ToolResultItem> = (0..DOOM_WINDOW + 2)
            .map(|i| ToolResultItem {
                tool_use_id: "t".into(),
                content: format!("r{i}"),
                is_error: false,
            })
            .collect();
        backfill_result_hashes(&mut window, &results);
        // Window entry 0 is call #2 (the first two were evicted) → result r2.
        assert_eq!(window[0].result_hash, Some(content_hash("r2")));
        assert_eq!(
            window[DOOM_WINDOW - 1].result_hash,
            Some(content_hash(&format!("r{}", DOOM_WINDOW + 1)))
        );
    }

    fn uses(pairs: &[(&str, Value)]) -> Vec<ToolUse> {
        pairs
            .iter()
            .enumerate()
            .map(|(i, (name, input))| ToolUse {
                id: i.to_string(),
                name: (*name).into(),
                input: input.clone(),
            })
            .collect()
    }

    /// §S1 diet 2: `fold_call_sigs` is what `Turn::fold_doom_window` calls
    /// at dispatch time instead of the old pre-dispatch batch pass. Pins two
    /// properties across a multi-tool batch: entries land in source order
    /// (never reordered, e.g. by a concurrent fold), and the window still
    /// evicts from the front once a fold crosses `DOOM_WINDOW` — including
    /// evicting an entire *prior* batch's entries when a later batch is big
    /// enough to push them out.
    #[test]
    fn fold_call_sigs_preserves_source_order_and_evicts_from_the_front() {
        let mut window: VecDeque<CallSig> = VecDeque::new();
        let batch1 = uses(&[
            ("read", json!({"path": "a"})),
            ("bash", json!({"command": "ls"})),
        ]);
        fold_call_sigs(&mut window, &batch1);
        let displays: Vec<&str> = window.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(
            displays,
            vec![r#"read({"path":"a"})"#, r#"bash({"command":"ls"})"#]
        );

        // A second batch exactly `DOOM_WINDOW` long pushes the combined
        // fold to `DOOM_WINDOW` + 2: trimming must evict batch1's two
        // entries first (oldest first) and leave batch2 intact, in order.
        let batch2 = uses(
            &(0..DOOM_WINDOW)
                .map(|i| ("t", json!(i)))
                .collect::<Vec<_>>(),
        );
        fold_call_sigs(&mut window, &batch2);
        assert_eq!(window.len(), DOOM_WINDOW);
        let displays: Vec<String> = window.iter().map(|s| s.display.clone()).collect();
        let expected: Vec<String> = (0..DOOM_WINDOW).map(|i| format!("t({i})")).collect();
        assert_eq!(displays, expected);
    }

    /// Sets its flag when dropped — proof that an aborted task's future was
    /// actually torn down, not merely abandoned by the `select!`.
    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The paused clock is legal here: these drive `await_speculation` alone,
    /// with no actor and therefore no writer-thread ack for the clock to
    /// auto-advance past (0011's standing constraint).
    #[tokio::test(start_paused = true)]
    async fn the_speculation_bound_abandons_a_stalled_digest() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&dropped));
        let handle = tokio::spawn(async move {
            let _flag = flag;
            std::future::pending::<()>().await;
            None
        });
        let got = await_speculation(handle, &CancellationToken::new(), SPECULATION_WAIT).await;
        assert!(got.is_none(), "a stalled digest must be abandoned");
        tokio::task::yield_now().await;
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "the abandoned speculation must be aborted, not left burning a provider call"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_turn_abandons_its_speculation_without_waiting_out_the_bound() {
        let handle = tokio::spawn(async {
            std::future::pending::<()>().await;
            None
        });
        let cancel = CancellationToken::new();
        cancel.cancel();
        let start = tokio::time::Instant::now();
        let got = await_speculation(handle, &cancel, SPECULATION_WAIT).await;
        assert!(got.is_none());
        assert_eq!(
            start.elapsed(),
            std::time::Duration::ZERO,
            "an interrupt must not wait out the speculation bound"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_speculation_still_reaches_the_fold() {
        let handle = tokio::spawn(async {
            Some(crate::SpecDigest {
                prefix_end: 1,
                kept_from: 4,
                text: "DIGEST".into(),
                usage: hotl_types::TokenUsage::default(),
            })
        });
        // Let the task complete before the race, so the assertion is about the
        // happy path rather than about which arm happened to be ready first.
        tokio::task::yield_now().await;
        let got = await_speculation(handle, &CancellationToken::new(), SPECULATION_WAIT)
            .await
            .expect("a finished digest must reach the fold");
        assert_eq!(got.text, "DIGEST");
        assert_eq!((got.prefix_end, got.kept_from), (1, 4));
    }

    /// T3-8: `CallSig` already carries the exact display string, so a 64-bit
    /// `DefaultHasher` collision must not terminate a turn that was working.
    #[test]
    fn a_hash_collision_alone_is_not_a_doom_loop() {
        // Completed entries share a result so only call identity is under test.
        let collide = |display: &str, in_flight: bool| CallSig {
            hash: 7,
            display: display.into(),
            result_hash: (!in_flight).then_some(9),
        };
        assert!(
            detect_doom_loop(&[collide("a", false), collide("b", false), collide("c", true)])
                .is_none()
        );
        assert!(
            detect_doom_loop(&[collide("a", false), collide("a", false), collide("a", true)])
                .is_some()
        );
    }

    fn todos_item(text: &str) -> Item {
        Item::User {
            text: text.into(),
            synthetic: Some(SyntheticReason::Todos),
            images: Vec::new(),
        }
    }

    /// T3-5: `propose` returned a bare `bool`, and both failure modes rendered
    /// as "session log is sealed" — so an ordinary shutdown was reported to the
    /// user as log corruption.
    #[test]
    fn a_dropped_actor_is_not_reported_as_a_sealed_log() {
        assert_eq!(
            Commit::from_reply(Some(crate::ProposeReply::Committed)),
            Commit::Committed
        );
        assert_eq!(
            Commit::from_reply(Some(crate::ProposeReply::Sealed)),
            Commit::Sealed
        );
        assert_eq!(Commit::from_reply(None), Commit::Gone);
        assert!(Commit::Sealed.message().contains("sealed"));
        assert!(!Commit::Gone.message().contains("sealed"));
        assert!(Commit::Gone.message().contains("shutting down"));
        assert!(Commit::Committed.ok() && !Commit::Sealed.ok() && !Commit::Gone.ok());
    }

    #[test]
    fn a_payload_that_could_not_be_built_is_not_reported_as_a_shutdown() {
        assert_eq!(
            Commit::from_prepare_error(PrepareError::Serialize).message(),
            "could not save this step (internal error)"
        );
        assert_eq!(
            Commit::from_prepare_error(PrepareError::Offload),
            Commit::Gone
        );
    }

    fn tool_results(content: &str) -> Item {
        Item::ToolResults {
            results: vec![ToolResultItem {
                tool_use_id: "t1".into(),
                content: content.into(),
                is_error: false,
            }],
        }
    }

    #[test]
    fn the_anchor_counts_tool_results_even_with_todos_active() {
        // D = 1 durable item at sample 1, with a todo list active. The anchor
        // indexes the durable projection, which the ephemeral reminder is no
        // longer part of — so the tool results committed between the two
        // samples stay inside the anchored slice (T2-1).
        let prompt = Item::User {
            text: "go".into(),
            synthetic: None,
            images: Vec::new(),
        };
        let sample1 = [prompt.clone()];
        let anchor = Some((500, sample1.len() + 1));

        let big = "x".repeat(3_000);
        let sample2 = vec![
            prompt,
            Item::Assistant {
                blocks: vec![json!({"type": "text", "text": "ok"})],
                model: None,
            },
            tool_results(&big),
        ];
        let estimate = anchored_estimate(
            anchor,
            hotl_context::tokens::estimate_text("sys"),
            &sample2,
            hotl_context::tokens::estimate_items(&sample2),
            &hotl_context::TokenProfile::CONSERVATIVE,
        );
        assert!(
            estimate >= 500 + 1_000,
            "tool results must be inside the estimate, got {estimate}"
        );
    }

    /// The whole ladder reads one ruler (0057 T6, tracker #63): a denser
    /// profile raises the estimate, so the fold point moves earlier.
    #[test]
    fn the_estimate_follows_the_model_profile() {
        let durable = vec![tool_results(&"ordinary English prose. ".repeat(200))];
        let dense = hotl_context::TokenProfile {
            ascii_chars_per_token: 2.0,
            ..hotl_context::TokenProfile::CONSERVATIVE
        };
        let est = |p: &hotl_context::TokenProfile| {
            anchored_estimate(
                Some((0, 0)),
                0,
                &durable,
                hotl_context::tokens::estimate_items_with(&durable, p),
                p,
            )
        };
        let loose = est(&hotl_context::TokenProfile::CONSERVATIVE);
        let tight = est(&dense);
        assert!(tight > loose, "{tight} !> {loose}");
        // A window whose 80% trigger falls between the two estimates: the
        // same history folds under the denser ruler and not under the looser
        // one, which is exactly the behaviour tracker #63 deferred.
        let window = 2_500;
        assert!(must_compact(tight, window, 0) && !must_compact(loose, window, 0));
    }

    /// The tail is a separate term, and it is the SAME term: splitting a flat
    /// snapshot into durable + tail must not move the total by a token, on
    /// either the anchored or the pre-first-sample path.
    #[test]
    fn splitting_the_tail_out_leaves_the_estimate_unchanged() {
        use hotl_context::tokens;
        let durable = vec![
            Item::User {
                text: "go".into(),
                synthetic: None,
                images: Vec::new(),
            },
            tool_results(&"x".repeat(600)),
        ];
        let reminder = todos_item("<todos>\n[~] wire the gate\n</todos>");
        let flat: Vec<Item> = durable.iter().cloned().chain([reminder.clone()]).collect();
        let tail = vec![reminder];

        for anchor in [None, Some((500, 1)), Some((500, 2))] {
            assert_eq!(
                anchored_estimate(
                    anchor,
                    tokens::estimate_text("sys"),
                    &durable,
                    tokens::estimate_items(&durable),
                    &hotl_context::TokenProfile::CONSERVATIVE,
                ) + tokens::estimate_items(&tail),
                anchored_estimate(
                    anchor,
                    tokens::estimate_text("sys"),
                    &flat,
                    tokens::estimate_items(&flat),
                    &hotl_context::TokenProfile::CONSERVATIVE,
                ),
                "anchor {anchor:?}"
            );
        }
    }

    #[test]
    fn unfinished_todos_reads_only_the_tagged_last_item() {
        assert!(!unfinished_todos::<Item>(&[]));
        // Untagged last item (an ordinary reply) never counts, even if it
        // happens to contain the marker text.
        assert!(!unfinished_todos(&[Item::User {
            text: "[ ] not a todo reminder".into(),
            synthetic: None,
            images: Vec::new()
        }]));
        assert!(unfinished_todos(&[todos_item("<todos>\n[ ] a\n</todos>")]));
        assert!(unfinished_todos(&[todos_item("<todos>\n[~] a\n</todos>")]));
        assert!(!unfinished_todos(&[todos_item("<todos>\n[x] a\n</todos>")]));
        // 0056 T1's two new marks. `needs_more_steps` IS open work — the
        // model said the step needs splitting, and splitting it is the next
        // action. `failed` is not: it was attempted and reported, and nudging
        // the model back at a step it just said did not work is how a gate
        // becomes a loop.
        assert!(unfinished_todos(&[todos_item("<todos>\n[?] a\n</todos>")]));
        assert!(!unfinished_todos(&[todos_item(
            "<todos failed=\"1\">\n[!] a\n</todos>"
        )]));
    }

    // --- Task 8 (S2a PreparedPayload) --------------------------------

    #[tokio::test]
    async fn prepare_entry_masks_and_stamps_the_epoch() {
        let masker = Arc::new(hotl_store::Masker::from_vars([(
            "HOTL_T8_TURN_TOKEN".into(),
            "sk-super-secret-turntest-1".into(),
        )]));
        let payload = EntryPayload::Item {
            item: Item::User {
                text: "key: sk-super-secret-turntest-1".into(),
                synthetic: None,
                images: Vec::new(),
            },
        };
        let prepared = prepare_entry(&payload, &masker, 7).await.expect("prepare");
        assert_eq!(prepared.payload.rules_epoch(), 7);
        assert_eq!(prepared.payload.kind(), hotl_store::EntryKind::Item);
        let text = std::str::from_utf8(prepared.payload.bytes()).unwrap();
        assert!(
            !text.contains("sk-super-secret-turntest-1"),
            "secret must be masked before it ever reaches the actor: {text}"
        );
        assert!(matches!(prepared.item.as_deref(), Some(Item::User { .. })));
    }

    #[tokio::test]
    async fn prepare_entry_has_no_item_for_non_item_kinds() {
        let masker = Arc::new(hotl_store::Masker::empty());
        let payload = EntryPayload::Usage {
            usage: TokenUsage::default(),
            request_id: None,
        };
        let prepared = prepare_entry(&payload, &masker, 0).await.expect("prepare");
        assert!(prepared.item.is_none());
        assert_eq!(prepared.payload.kind(), hotl_store::EntryKind::Usage);
    }

    #[tokio::test]
    async fn prepare_entry_clean_input_matches_raw_serialization_byte_for_byte() {
        let masker = Arc::new(
            hotl_store::Masker::empty().with_value("HOTL_T8_UNUSED", "not-present-anywhere-12345"),
        );
        let payload = EntryPayload::Usage {
            usage: TokenUsage::default(),
            request_id: None,
        };
        let prepared = prepare_entry(&payload, &masker, 0).await.expect("prepare");
        let raw = hotl_store::serialize_payload(&payload).unwrap();
        assert_eq!(prepared.payload.bytes().as_ref(), raw.as_bytes());
    }

    #[tokio::test]
    async fn prepare_entry_dirty_input_matches_masker_apply() {
        let masker = Arc::new(
            hotl_store::Masker::empty().with_value("HOTL_T8_DIRTY", "present-secret-value-67890"),
        );
        let payload = EntryPayload::Item {
            item: Item::User {
                text: "token present-secret-value-67890 here".into(),
                synthetic: None,
                images: Vec::new(),
            },
        };
        let prepared = prepare_entry(&payload, &masker, 0).await.expect("prepare");
        let raw = hotl_store::serialize_payload(&payload).unwrap();
        let expected = masker.apply(&raw);
        assert_eq!(prepared.payload.bytes().as_ref(), expected.as_bytes());
    }

    /// requirement 7: payloads at/above `PREPARE_OFFLOAD_BYTES` still
    /// produce byte-identical output — only *where* masking runs changes.
    #[tokio::test]
    async fn prepare_entry_offloads_large_payloads_with_identical_bytes() {
        let masker = Arc::new(hotl_store::Masker::empty());
        let big_text = "x".repeat(PREPARE_OFFLOAD_BYTES + 4096);
        let payload = EntryPayload::Item {
            item: Item::User {
                text: big_text,
                synthetic: None,
                images: Vec::new(),
            },
        };
        let raw = hotl_store::serialize_payload(&payload).unwrap();
        assert!(
            raw.len() >= PREPARE_OFFLOAD_BYTES,
            "fixture must actually cross the offload threshold"
        );
        let prepared = prepare_entry(&payload, &masker, 0).await.expect("prepare");
        assert_eq!(prepared.payload.bytes().as_ref(), raw.as_bytes());
    }

    /// IMPORTANT 2 (task 8 review): the offload decision has to be made
    /// BEFORE serialization, from an estimate — this pins that the
    /// estimator actually reflects the spec's own worst case (many tool
    /// results, none individually huge, together well past the threshold),
    /// not just a single large field.
    #[test]
    fn payload_size_estimate_sums_tool_result_content_across_the_batch() {
        // Each result alone is well under the threshold; only the sum
        // crosses it — proves the estimator aggregates across the batch
        // instead of looking at (say) just the largest result.
        let each = PREPARE_OFFLOAD_BYTES / 5;
        let payload = EntryPayload::Item {
            item: Item::ToolResults {
                results: (0..10)
                    .map(|i| ToolResultItem {
                        tool_use_id: format!("t{i}"),
                        content: "x".repeat(each),
                        is_error: false,
                    })
                    .collect(),
            },
        };
        assert!(
            each < PREPARE_OFFLOAD_BYTES,
            "fixture must keep each individual result under the threshold"
        );
        assert!(
            payload_size_estimate(&payload) >= PREPARE_OFFLOAD_BYTES,
            "ten results at PREPARE_OFFLOAD_BYTES/5 each must sum past the threshold"
        );
    }

    #[test]
    fn payload_size_estimate_is_zero_for_kinds_that_never_offload() {
        assert_eq!(
            payload_size_estimate(&EntryPayload::Usage {
                usage: TokenUsage::default(),
                request_id: None,
            }),
            0
        );
    }

    /// The estimate is what gates offload — confirm the gate itself fires
    /// from the estimate alone, without needing to serialize first (unlike
    /// the pre-fix version, which checked `json.len()` after the inline
    /// `serde_json::to_string` had already run).
    #[tokio::test]
    async fn prepare_entry_offload_decision_uses_the_pre_serialization_estimate() {
        let masker = Arc::new(hotl_store::Masker::empty());
        let payload = EntryPayload::Item {
            item: Item::ToolResults {
                results: vec![ToolResultItem {
                    tool_use_id: "t1".into(),
                    content: "y".repeat(PREPARE_OFFLOAD_BYTES + 4096),
                    is_error: false,
                }],
            },
        };
        assert!(payload_size_estimate(&payload) >= PREPARE_OFFLOAD_BYTES);
        let raw = hotl_store::serialize_payload(&payload).unwrap();
        let prepared = prepare_entry(&payload, &masker, 3).await.expect("prepare");
        assert_eq!(prepared.payload.bytes().as_ref(), raw.as_bytes());
        assert_eq!(prepared.payload.rules_epoch(), 3);
    }

    #[test]
    fn commit_from_reply_distinguishes_stale_epoch_from_sealed() {
        assert_eq!(
            Commit::from_reply(Some(crate::ProposeReply::StaleEpoch)),
            Commit::StaleEpoch
        );
        assert_eq!(
            Commit::from_reply(Some(crate::ProposeReply::Sealed)),
            Commit::Sealed
        );
        assert_eq!(
            Commit::from_reply(Some(crate::ProposeReply::Committed)),
            Commit::Committed
        );
        assert_eq!(Commit::from_reply(None), Commit::Gone);
    }

    // --- Task 9 (S2b pipelined commits) ------------------------------

    /// A ticket plus the handle that decides its fate, so the window's
    /// behaviour can be driven without an actor behind it.
    fn ticket(
        seq: u64,
    ) -> (
        crate::CommitTicket,
        oneshot::Sender<Result<crate::CommitAck, crate::CommitFailed>>,
    ) {
        let (tx, rx) = oneshot::channel();
        (
            crate::CommitTicket {
                id: format!("id-{seq}"),
                seq,
                ack: rx,
            },
            tx,
        )
    }

    fn resolved(
        seq: u64,
        result: Result<crate::CommitAck, crate::CommitFailed>,
    ) -> crate::CommitTicket {
        let (ticket, tx) = ticket(seq);
        let _ = tx.send(result);
        ticket
    }

    /// commit-protocol.md §Pipelined commits: "a turn holding 16 unresolved
    /// tickets waits on the oldest before it may propose again". The window
    /// is the backpressure, so it can never grow past [`ACK_WINDOW`].
    #[tokio::test]
    async fn the_ticket_window_waits_on_the_oldest_before_it_overflows() {
        let mut pipeline = TicketPipeline::default();
        for seq in 0..ACK_WINDOW as u64 {
            let commit = pipeline
                .submit(resolved(seq, Ok(crate::CommitAck { offset: seq })))
                .await;
            assert_eq!(commit, Commit::Committed);
        }
        assert_eq!(pipeline.len(), ACK_WINDOW);

        let commit = pipeline
            .submit(resolved(99, Ok(crate::CommitAck { offset: 99 })))
            .await;
        assert_eq!(commit, Commit::Committed);
        assert_eq!(
            pipeline.len(),
            ACK_WINDOW,
            "the window is the bound, not a suggestion"
        );
    }

    /// The bound's second job: "it caps how wrong a turn can be about
    /// durability" — a sealed log is reported through the ticket, at the
    /// barrier that resolves it.
    #[tokio::test]
    async fn a_barrier_reports_the_first_failing_ticket_and_empties_the_window() {
        let mut pipeline = TicketPipeline::default();
        pipeline
            .submit(resolved(1, Ok(crate::CommitAck { offset: 1 })))
            .await;
        pipeline
            .submit(resolved(2, Err(crate::CommitFailed::LogSealed)))
            .await;
        pipeline
            .submit(resolved(3, Ok(crate::CommitAck { offset: 3 })))
            .await;

        assert_eq!(pipeline.drain().await, Commit::Sealed);
        assert!(
            pipeline.is_empty(),
            "a barrier resolves every ticket, failure included"
        );
    }

    /// Cancelled ≠ Failed: an `Aborted` ticket means a compaction or branch
    /// move superseded the turn, which is a clean termination, never an
    /// error outcome.
    #[tokio::test]
    async fn an_aborted_ticket_ends_the_turn_cancelled_not_failed() {
        let mut pipeline = TicketPipeline::default();
        pipeline
            .submit(resolved(1, Err(crate::CommitFailed::Aborted)))
            .await;
        let commit = pipeline.drain().await;
        assert_eq!(commit, Commit::Aborted);
        assert_eq!(commit.outcome(), Outcome::Cancelled);
    }

    /// A dropped actor is a shutdown, not log corruption (T3-5) — the same
    /// distinction `Commit::Gone` already draws for the `Sync` path.
    #[tokio::test]
    async fn a_dropped_ticket_channel_is_a_shutdown_not_a_seal() {
        let mut pipeline = TicketPipeline::default();
        let (ticket, tx) = ticket(1);
        drop(tx);
        pipeline.submit(ticket).await;
        assert_eq!(pipeline.drain().await, Commit::Gone);
    }

    /// A ticket is an unresolved claim, never a durable commit. Reporting one
    /// as `Committed` would be a fsync-before-ack hole: the turn would go on
    /// as though bytes it never waited for were on disk. Unreachable today —
    /// the actor branches on `AckMode` — so the guard is what keeps it that
    /// way through S2c, which rewrites exactly this routing.
    #[test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "drives a debug_assert, which release builds compile out"
    )]
    #[should_panic(expected = "a ticket is not a commit")]
    fn from_reply_refuses_to_treat_a_ticket_as_a_durable_commit() {
        let (_tx, rx) = oneshot::channel();
        let _ = Commit::from_reply(Some(crate::ProposeReply::Ticket(crate::CommitTicket {
            id: "x".into(),
            seq: 1,
            ack: rx,
        })));
    }

    /// …and in release, where the `debug_assert` is compiled out, the same
    /// misroute has to fail safe rather than silently succeed.
    #[test]
    fn an_unconfirmed_commit_is_never_ok() {
        assert!(!Commit::Unconfirmed.ok());
        assert!(matches!(
            Commit::Unconfirmed.outcome(),
            Outcome::Error { .. }
        ));
    }

    /// Barrier (c): a commit that failed after the turn thought it was
    /// finished replaces the end reason, because the log does not contain
    /// what that reason names — the same T3-6 rule
    /// `Turn::handle_doom_loop` already applies inline ("a `DoomLoop`
    /// outcome would name a batch the log will never carry"). The two
    /// exceptions are an end that is already an error (keep the first
    /// cause) and a cancellation (Cancelled ≠ Failed).
    #[test]
    fn a_failed_barrier_c_replaces_every_end_reason_it_invalidates() {
        let sealed = |outcome| match seal_end(TurnEnd::Outcome(outcome), Commit::Sealed) {
            TurnEnd::Outcome(o) => o,
            TurnEnd::Compact { .. } | TurnEnd::Clear { .. } => unreachable!(),
        };
        for outcome in [
            Outcome::Done { text: "hi".into() },
            Outcome::TurnLimit,
            Outcome::Refused,
            Outcome::DoomLoop {
                pattern: "read".into(),
            },
            Outcome::ToolFailureBudget {
                tool: "bash".into(),
            },
        ] {
            assert!(
                matches!(sealed(outcome.clone()), Outcome::Error { .. }),
                "{outcome:?} names a record the log never took"
            );
        }
        assert_eq!(sealed(Outcome::Cancelled), Outcome::Cancelled);
        let first = Outcome::Error {
            message: "the original cause".into(),
        };
        assert_eq!(sealed(first.clone()), first);
    }

    #[test]
    fn a_clean_barrier_c_leaves_the_end_alone() {
        let end = seal_end(
            TurnEnd::Outcome(Outcome::Done { text: "hi".into() }),
            Commit::Committed,
        );
        assert!(matches!(end, TurnEnd::Outcome(Outcome::Done { .. })));
    }

    #[test]
    fn image_bytes_past_the_budget_force_a_fold_at_a_trivial_token_estimate() {
        let window = 200_000;
        // Tokens nowhere near the trigger, bytes over budget: only the byte guard
        // can catch this, and it is the case that bricks a session.
        assert!(must_compact(1, window, hotl_types::IMAGE_B64_BUDGET + 1));
        assert!(!must_compact(1, window, hotl_types::IMAGE_B64_BUDGET));
        // The token trigger is unchanged.
        assert!(must_compact(
            (window as f64 * COMPACT_TRIGGER) as u64 + 1,
            window,
            0
        ));
        assert!(!must_compact(
            (window as f64 * COMPACT_TRIGGER) as u64,
            window,
            0
        ));
    }

    #[test]
    fn image_bytes_past_the_speculate_threshold_fire_early_at_a_trivial_token_estimate() {
        let window = 200_000;
        let threshold =
            (hotl_types::IMAGE_B64_BUDGET as f64 * (SPECULATE_TRIGGER / COMPACT_TRIGGER)) as usize;
        // Tokens nowhere near the trigger, bytes past the scaled threshold: only
        // the byte guard can catch this — the case `maybe_speculate_digest`
        // used to miss, leaving byte-triggered folds with no head start.
        assert!(should_speculate(1, window, threshold + 1));
        assert!(!should_speculate(1, window, threshold));
        // The token trigger is unchanged.
        assert!(should_speculate(
            (window as f64 * SPECULATE_TRIGGER) as u64 + 1,
            window,
            0
        ));
        assert!(!should_speculate(
            (window as f64 * SPECULATE_TRIGGER) as u64,
            window,
            0
        ));
    }

    /// Duplicated work is counted per distinct path, not per collision: two
    /// siblings on one file is one duplicated path, and a child listing the
    /// same path twice is not a duplicate at all.
    #[test]
    fn the_delegation_tally_counts_distinct_paths_touched_by_more_than_one_child() {
        let child = |files: &[&str], false_completion: bool| hotl_tools::DelegationFacts {
            files_touched: files.iter().map(|s| s.to_string()).collect(),
            false_completion,
            ..Default::default()
        };
        let mut t = DelegationTally::default();
        assert_eq!(
            (t.runs, t.duplicate_paths(), t.false_completions),
            (0, 0, 0)
        );

        t.fold(&child(&["a.rs", "a.rs", "b.rs"], false));
        assert_eq!(t.duplicate_paths(), 0, "one child cannot duplicate itself");

        t.fold(&child(&["b.rs", "c.rs"], true));
        t.fold(&child(&["c.rs"], false));
        assert_eq!(t.runs, 3);
        assert_eq!(t.duplicate_paths(), 2, "b.rs and c.rs, each once");
        assert_eq!(t.false_completions, 1);
    }

    #[tokio::test]
    async fn a_continuation_clamps_its_model_index() {
        let dir = tempfile::tempdir().unwrap();
        let shared = crate::actor::tests::test_shared_deps(dir.path());
        let (cmd_tx, _cmd_rx) = mpsc::channel(4);
        let (events, _events_rx) = mpsc::channel(4);
        let cont = crate::TurnContinuation {
            counters: crate::PromptCounters {
                model_idx: 3,
                ..Default::default()
            },
        };
        let turn = Turn::new(shared, cmd_tx, events, CancellationToken::new(), cont);
        assert_eq!(turn.models.len(), 1);
        assert_eq!(turn.counters.model_idx, 0);
        assert_eq!(
            turn.models[turn.counters.model_idx],
            crate::EngineConfig::default().model
        );
    }

    #[tokio::test]
    async fn every_prompt_counter_crosses_a_fold_as_one_value() {
        let dir = tempfile::tempdir().unwrap();
        let shared = crate::actor::tests::test_shared_deps(dir.path());
        let (cmd_tx, _cmd_rx) = mpsc::channel(4);
        let (events, _events_rx) = mpsc::channel(4);
        let mut nudges = crate::nudge::Detectors::default();
        nudges.observe(&[crate::nudge::Call {
            tool: "edit".into(),
            args_hash: 1,
            result_hash: 2,
            failure_hash: 3,
            is_error: true,
            target: Some("a.rs".into()),
            error_line: "no match".into(),
        }]);
        let nudges_text = format!("{nudges:?}");
        let schema = Arc::new(json!({"type": "object"}));
        let counters = crate::PromptCounters {
            spent: 5,
            started_ms: Some(1_000),
            model_idx: 0,
            call_sigs: VecDeque::from([CallSig::new(&ToolUse {
                id: "t1".into(),
                name: "read".into(),
                input: json!({"path": "a.rs"}),
            })]),
            nudges,
            flagged: HashSet::from([FlagKey {
                name: "bash".into(),
                class: None,
                target: "ls".into(),
                denied: true,
            }]),
            consecutive_failures: HashMap::from([("bash".to_string(), 2)]),
            turn_extensions: 3,
            mispredictions: 4,
            cleared: true,
            max_tokens_continues: 6,
            samples_since_compact: 7,
            tools_ran: 8,
            denials_consecutive: 9,
            denials_total: 10,
            output_format: Some(Arc::clone(&schema)),
        };
        let expected = format!("{counters:?}");
        let mut first = Turn::new(
            shared.clone(),
            cmd_tx.clone(),
            events.clone(),
            CancellationToken::new(),
            crate::TurnContinuation { counters },
        );
        assert_eq!(first.counters.samples_since_compact, 0);
        first.counters.samples_since_compact = 7;
        let cont = first.continuation();
        assert_eq!(format!("{:?}", cont.counters), expected);

        let second = Turn::new(shared, cmd_tx, events, CancellationToken::new(), cont);
        let crate::PromptCounters {
            spent,
            started_ms,
            model_idx,
            call_sigs,
            nudges,
            flagged,
            consecutive_failures,
            turn_extensions,
            mispredictions,
            cleared,
            max_tokens_continues,
            samples_since_compact,
            tools_ran,
            denials_consecutive,
            denials_total,
            output_format,
        } = &second.counters;
        assert_eq!(*spent, 5);
        assert_eq!(*started_ms, Some(1_000));
        assert_eq!(*model_idx, 0);
        assert_eq!(call_sigs.len(), 1);
        assert_eq!(call_sigs[0].display, r#"read({"path":"a.rs"})"#);
        assert_eq!(format!("{nudges:?}"), nudges_text);
        assert!(flagged.contains(&FlagKey {
            name: "bash".into(),
            class: None,
            target: "ls".into(),
            denied: true,
        }));
        assert_eq!(flagged.len(), 1);
        assert_eq!(consecutive_failures.get("bash"), Some(&2));
        assert_eq!(consecutive_failures.len(), 1);
        assert_eq!(*turn_extensions, 3);
        assert_eq!(*mispredictions, 4);
        assert!(*cleared);
        assert_eq!(*max_tokens_continues, 6);
        assert_eq!(*samples_since_compact, 0);
        assert_eq!(*tools_ran, 8);
        assert_eq!(*denials_consecutive, 9);
        assert_eq!(*denials_total, 10);
        assert!(output_format
            .as_ref()
            .is_some_and(|f| Arc::ptr_eq(f, &schema)));
    }

    #[tokio::test]
    async fn a_tool_result_item_is_shared_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let shared = crate::actor::tests::test_shared_deps(dir.path());
        let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
        let (events, _events_rx) = mpsc::channel(256);
        let mut turn = Turn::new(
            shared,
            cmd_tx,
            events,
            CancellationToken::new(),
            Default::default(),
        );
        let proposed = tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if let SessionCmd::ProposePrepared {
                    proposal, reply, ..
                } = cmd
                {
                    let _ = reply.send(crate::ProposeReply::Committed);
                    return Some(proposal);
                }
            }
            None
        });
        let uses = vec![ToolUse {
            id: "t1".into(),
            name: "no_such_tool".into(),
            input: json!({}),
        }];
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            turn.run_tool_batch(&uses, 1, &[], None),
        )
        .await
        .expect("the batch finishes");
        let proposal = tokio::time::timeout(std::time::Duration::from_secs(10), proposed)
            .await
            .expect("the batch is proposed")
            .expect("the proposal task")
            .expect("a proposal");
        let entries = match proposal {
            crate::EntryProposal::Single(entry) => vec![entry],
            crate::EntryProposal::Group(entries) => entries,
        };
        let (_, item) = entries.into_iter().next().expect("one entry").into_parts();
        let item = item.expect("the results item");
        assert!(matches!(&*item, Item::ToolResults { .. }));
        assert_eq!(turn.projected_tail.len(), 1);
        assert!(Arc::ptr_eq(&item, &turn.projected_tail[0]));
    }

    #[test]
    fn fanned_results_give_every_call_its_shared_outcome_in_source_order() {
        let tu = |id: &str| ToolUse {
            id: id.into(),
            name: "read".into(),
            input: json!({}),
        };
        let result = |content: &str, is_error: bool| ToolResultItem {
            tool_use_id: "unique".into(),
            content: content.into(),
            is_error,
        };
        let uses = [tu("a"), tu("b"), tu("c"), tu("d")];
        let fanned = fan_results(
            &uses,
            &[0, 1, 0, 0],
            vec![result("first", false), result("second", true)],
        );
        let got: Vec<(&str, &str, bool)> = fanned
            .iter()
            .map(|r| (r.tool_use_id.as_str(), r.content.as_str(), r.is_error))
            .collect();
        assert_eq!(
            got,
            [
                ("a", "first", false),
                ("b", "second", true),
                ("c", "first", false),
                ("d", "first", false),
            ]
        );
    }
}
