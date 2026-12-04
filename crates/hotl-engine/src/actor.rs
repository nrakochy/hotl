//! The session actor: sole committer, projection owner, turn scheduler.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use hotl_context::breakdown::ToolTokens;
use hotl_context::{compaction, tokens};
use hotl_platform::Clock;
use hotl_provider::{Effort, Provider, SamplingRequest, StreamEvent, ToolDef};
use hotl_store::SessionLog;
use hotl_tools::{
    rules::{PermissionMode, Rules},
    Registry,
};
use hotl_types::{assistant_text, EntryPayload, Item, SyntheticReason, Todo, TokenUsage};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    turn, EngineConfig, EngineEvent, GoalVerdictKind, Outcome, SessionCmd, SessionDeps, TurnEnd,
};
use hotl_context::goal::GoalVerdict;

/// Verbatim tail kept through a compaction, as a share of the window.
pub(crate) const TAIL_RATIO: f64 = 0.3;
const SUMMARIZE_ATTEMPTS: u32 = 2;
const SUMMARIZE_MAX_TOKENS: u32 = 2_000;
/// The auto-title call (0071 T4): six words, no reasoning.
const TITLE_MAX_TOKENS: u32 = 24;
const TITLE_SYSTEM: &str = "Name this conversation in at most six words. Output only the name.";
/// Bytes of the first prompt and the first answer shown to the titler.
const TITLE_EXCERPT_BYTES: usize = 2 * 1024;
/// Wall-clock bound on a `/btw` aside (0071 T5).
const ASIDE_BOUND: std::time::Duration = std::time::Duration::from_secs(120);
/// Compactions without an intervening completed sample before giving up —
/// prevents a fold-the-digest spiral when the tail alone overflows.
/// INVARIANT: a fold with progress behind it never draws down this cap.
/// Enforced by `three_folds_with_progress_do_not_exhaust_the_streak`.
const MAX_COMPACT_STREAK: u32 = 2;
/// Wall-clock bound on the inline compaction summarize. The actor's command
/// loop is blocked for its duration (T3-4), so it is bounded even though the
/// provider call has its own retries: a degraded floor digest is a handled
/// outcome, an unresponsive session is not. Sized as one full retry budget
/// ([`SUMMARIZE_ATTEMPTS`] attempts under the provider's own per-request
/// timeout) so the outer net never cuts a legitimate retry short.
/// INVARIANT: the actor's command loop stalls for at most this long on a fold.
/// Enforced by `a_hung_inline_summarize_degrades_instead_of_wedging`.
const COMPACT_SUMMARIZE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

const FOLD_STOPPED: &str = "compaction stopped";

#[derive(Debug)]
enum FoldError {
    Stopped(TokenUsage),
    Failed(String, TokenUsage),
}

impl From<&str> for FoldError {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.to_owned(), TokenUsage::default())
    }
}
/// The goal evaluator's output is two short lines; the bound is generous.
const GOAL_EVAL_MAX_TOKENS: u32 = 300;
const GOAL_EVAL_ATTEMPTS: u32 = 2;
/// Consecutive not-yet verdicts with no tool executed before the loop pauses
/// (0051 G1, OD2) — Claude Code's Stop-hook block cap, and the same number
/// `TURN_EXTENSION_MAX` bounds a single turn's nudges by.
const GOAL_STALL_TURNS: u32 = 8;
/// Wall-clock bound on the inline goal evaluation — the same posture as
/// [`COMPACT_SUMMARIZE_TIMEOUT`] (the actor's loop blocks for its duration,
/// and admission blocking during the call is its serialization working as
/// designed); on expiry the gate fails open rather than wedging.
const GOAL_EVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Queued prompts before new ones coalesce into the last entry (T3-7).
const QUEUE_MAX: usize = 64;
const QUEUE_HARD_MAX: usize = 2 * QUEUE_MAX;
/// Bytes of held steering (or coalesced prompt) text before folding truncates
/// with a marker.
const HELD_BYTES_MAX: usize = 64 * 1024;
/// Byte cap on images buffered across held steers and queued prompts. Text
/// gets `HELD_BYTES_MAX`; base64 is three orders of magnitude denser, so it
/// gets its own — and it stays well under `hotl_types::IMAGE_B64_BUDGET` so a
/// released fold can never be the thing that trips the window budget.
const HELD_IMAGE_B64_MAX: usize = 4 * 1024 * 1024;
/// In-band disclosure that a fold dropped text. Stripped before each new fold
/// so repeated folding never stacks markers.
const FOLD_MARK: &str = "\n[… later text truncated]";

/// One forwarded unit — a single entry, or a whole causal `Group` — waiting
/// on the writer's ack (commit-protocol.md §Pipelined commits, "The actor's
/// bookkeeping").
struct PendingAck {
    ack: tokio::sync::oneshot::Receiver<std::io::Result<hotl_store::Ack>>,
    /// The projection items this unit carries, in commit order. Applied when
    /// the ack lands, in FIFO order — never on forward. A `Group` applies
    /// whole or not at all, which is what one ack for one writer message
    /// gives.
    items: Vec<Arc<Item>>,
    /// Id of this unit's **last** entry — the durable leaf once applied
    /// (§Ordering authority), and what its ticket bears.
    id: String,
    /// That entry's `seq`: the epoch the published head reaches when this
    /// unit is applied.
    seq: u64,
    /// The proposer's declaration of whether its sample had closed. Not
    /// state and not a decision input — the held-steer release's assertion
    /// reads it once, at settle, and it dies with this entry.
    stage: crate::SampleStage,
    /// Resolved when this unit is the last of its proposal: one ticket per
    /// proposal. `None` for interior entries and for every actor-originated
    /// append.
    ticket: Option<tokio::sync::oneshot::Sender<Result<crate::CommitAck, crate::CommitFailed>>>,
}

/// The projection head the actor publishes (commit-protocol.md §Read
/// invariant, amendment 2): epoch-fenced, published **only post-ack**, and
/// read by turn tasks through a `watch::Receiver` they cannot write. The
/// actor is the sole publisher — the `watch::Sender` never leaves [`Head`],
/// which only [`run`] owns.
pub struct ProjectionHead {
    /// The durable projection: exactly the items the log carries.
    /// `Arc<Item>` elements (0033 Task 5): a shared-head `make_mut` clone is
    /// pointer copies, never a deep copy of every string and image.
    items: Arc<Vec<Arc<Item>>>,
    /// The `todo_write` checklist — ephemeral session context that is never
    /// canon and never an entry in `items`. It rides the head rather than
    /// being stitched into it, so the published value stays *the durable
    /// projection*; the stitch happens per read, in [`Self::snapshot`], the
    /// same "ephemeral, request-only" shape the MOIM turn-context block has.
    /// A todo change is itself a durable `Todos` entry, so it moves
    /// `leaf`/`epoch` like any other commit.
    todos: Arc<Vec<Todo>>,
    /// The decisions log beside them (0056 T2). Rides the head for the same
    /// reason `todos` does — it is durable as a `Todos` entry, but it is not
    /// a projection item and must never become one.
    decisions: Arc<Vec<hotl_types::Decision>>,
    /// Running CONSERVATIVE-profile estimate of `items` (0033 Task 7),
    /// maintained at the two mutation sites so the pre-anchor estimate is
    /// O(1) instead of a per-char walk of the session. If a model-keyed
    /// profile ever lands, this sum must be keyed to it.
    estimated: u64,
    image_bytes: usize,
    /// Id of the newest entry applied — the **durable leaf** (§Ordering
    /// authority), and what an optimistic dispatch's `expected_leaf` is
    /// compared against. `None` before anything is applied.
    leaf: Option<String>,
    /// `seq` of that entry: the session-global commit order, which is what
    /// makes `wait_for(|p| p.epoch >= my_ack_seq)` well-formed.
    epoch: u64,
}

impl ProjectionHead {
    /// The durable leaf: id of the newest entry applied.
    pub fn leaf(&self) -> Option<&str> {
        self.leaf.as_deref()
    }

    /// `seq` of that entry — the session-global commit order.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The plan's nodes, borrowed. `plan_state` clones both halves; the
    /// effort schedule's phase check runs at every turn start and only reads.
    pub(crate) fn nodes(&self) -> &[Todo] {
        &self.todos
    }

    /// The plan as it stands — what the goal gate's machine leaves read.
    pub fn plan_state(&self) -> crate::plan_state::PlanState {
        crate::plan_state::PlanState {
            todos: (*self.todos).clone(),
            decisions: (*self.decisions).clone(),
        }
    }

    /// The snapshot a turn task samples against, as **two channels**: the
    /// durable projection the head already holds, and the ephemeral suffix
    /// regenerated per read. The reminder is never spliced into `items` — not
    /// even into a copy of it — so it can never be committed, replayed,
    /// double-counted, or (the point of the split) chosen as a cache
    /// breakpoint by a serializer that only sees a flat list.
    ///
    /// Both fields hand back an `Arc` the head or the process already holds
    /// whenever it can: the common no-todos read allocates nothing at all,
    /// which is what keeps "Vec with clone at grant" the cost model §Read
    /// invariant priced.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            durable: Arc::clone(&self.items),
            durable_estimate: self.estimated,
            durable_image_bytes: self.image_bytes,
            tail: tail_for(&self.todos),
        }
    }
}

/// The ephemeral suffix a set of todos renders to. One definition, shared by
/// the published head and by the actor's own copy ([`Head::snapshot`]) — two
/// would be two answers to "what rides after the cache marker".
fn tail_for(todos: &[Todo]) -> Arc<Vec<Arc<Item>>> {
    match hotl_tools::todo::render_reminder(todos) {
        Some(reminder) => Arc::new(vec![Arc::new(reminder)]),
        None => empty_tail(),
    }
}

/// These carry a whole roster (or, for `workflow`, the plan schema it
/// teaches) inside `description()`/`schema()`, so `/context` bills them as
/// rows of their own instead of burying a session's biggest schema line in
/// the tool-schema total.
const SKILLS_TOOL: &str = "skill";
const AGENTS_TOOLS: [&str; 2] = ["spawn", "workflow"];

/// A tool definition's share of the request: the three strings that go on the
/// wire, under the session's own [`tokens::TokenProfile`] — the same ruler the
/// compaction trigger reads, so `/context` and the fold cannot disagree.
fn estimate_tool_def(def: &ToolDef, profile: &tokens::TokenProfile) -> u64 {
    tokens::estimate_text_with(&def.name, profile)
        + tokens::estimate_text_with(&def.description, profile)
        + tokens::estimate_text_with(&def.input_schema.to_string(), profile)
}

/// The three tool rows of a `/context` report. Split by name, never by index:
/// registry order is a registration detail.
fn tool_tokens(registry: &Registry, profile: &tokens::TokenProfile) -> ToolTokens {
    let mut out = ToolTokens::default();
    for def in registry.defs() {
        let n = estimate_tool_def(&def, profile);
        match def.name.as_str() {
            SKILLS_TOOL => out.skills += n,
            name if AGENTS_TOOLS.contains(&name) => out.agents += n,
            _ => out.schemas += n,
        }
    }
    out
}

/// One read of the projection head, split by durability.
///
/// The split is the invariant: `durable` is byte-stable between supersede
/// events (append-only projection), `tail` is regenerated every read. Every
/// consumer that must not see ephemeral content — the fork seed, the cache
/// breakpoint chooser — reads `durable` and structurally cannot reach `tail`.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// The durable projection — byte-stable between supersede events.
    pub durable: Arc<Vec<Arc<Item>>>,
    /// Running CONSERVATIVE-profile estimate of `durable` — equals
    /// `tokens::estimate_items(&durable)` by construction (the projection
    /// maintains it at its two mutation sites; property-tested).
    pub durable_estimate: u64,
    pub durable_image_bytes: usize,
    /// Ephemeral per-sample suffix (todo reminder today), regenerated per
    /// read, never committed, rendered after every cache marker.
    pub tail: Arc<Vec<Arc<Item>>>,
}

/// The one shared empty ephemeral tail. A `OnceLock` rather than
/// `Arc::new(Vec::new())` per call so that a session with no todos — the
/// common case, and the one on the sample-boundary hot path — allocates
/// nothing to say "nothing ephemeral here".
pub(crate) fn empty_tail() -> Arc<Vec<Arc<Item>>> {
    static EMPTY: std::sync::OnceLock<Arc<Vec<Arc<Item>>>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

/// The head channel, created before the actor so a `SessionHandle` can hand
/// out readers immediately (see [`crate::SessionHandle::head`]). The
/// `Sender` goes to the actor and never leaves it.
pub(crate) fn head_channel() -> (
    tokio::sync::watch::Sender<Arc<ProjectionHead>>,
    tokio::sync::watch::Receiver<Arc<ProjectionHead>>,
) {
    tokio::sync::watch::channel(Arc::new(ProjectionHead {
        decisions: Arc::new(Vec::new()),
        items: Arc::new(Vec::new()),
        todos: Arc::new(Vec::new()),
        estimated: 0,
        image_bytes: 0,
        leaf: None,
        epoch: 0,
    }))
}

/// The actor's side of the published head: the live projection plus the one
/// `watch::Sender` in the process. Every projection advance goes through
/// here, which is what makes "publishes only post-ack, in ack order" a
/// property of one type rather than of every call site.
struct Head {
    tx: tokio::sync::watch::Sender<Arc<ProjectionHead>>,
    items: Arc<Vec<Arc<Item>>>,
    /// See [`ProjectionHead::estimated`] — maintained here, published there.
    estimated: u64,
    image_bytes: usize,
    todos: Arc<Vec<Todo>>,
    decisions: Arc<Vec<hotl_types::Decision>>,
    leaf: Option<String>,
    epoch: u64,
    /// The session's token profile (0057 T6). The running `estimated` sum must
    /// be keyed to the same ruler the compaction trigger reads, or the O(1)
    /// pre-anchor estimate and the trigger disagree.
    profile: tokens::TokenProfile,
    /// First entry id this head ever applied, and the id of the newest
    /// `Compaction` entry — together they bound the log span a fold's digest
    /// was computed from (`EntryPayload::Compaction::source_range`, 0057 T4).
    /// Two ids rather than a per-item id vector: the projection carries no
    /// entry ids, and putting one on every item would put a `String` clone on
    /// the commit hot path 0033 exists to keep cheap.
    first_entry: Option<String>,
    last_fold: Option<String>,
}

impl Head {
    /// Seed the head with the session's starting projection and publish it,
    /// so the very first read (a resumed session's `Continue`, or `fork`)
    /// never sees the empty placeholder [`head_channel`] created.
    fn new(
        tx: tokio::sync::watch::Sender<Arc<ProjectionHead>>,
        items: Vec<Item>,
        todos: Vec<Todo>,
        decisions: Vec<hotl_types::Decision>,
        profile: tokens::TokenProfile,
    ) -> Self {
        let items: Vec<Arc<Item>> = items.into_iter().map(Arc::new).collect();
        let estimated = tokens::estimate_items_with(&items, &profile);
        let image_bytes = tokens::image_b64_bytes(&items);
        let mut head = Self {
            tx,
            items: Arc::new(items),
            estimated,
            image_bytes,
            todos: Arc::new(todos),
            decisions: Arc::new(decisions),
            leaf: None,
            epoch: 0,
            profile,
            first_entry: None,
            last_fold: None,
        };
        head.publish();
        head
    }

    fn items(&self) -> &Arc<Vec<Arc<Item>>> {
        &self.items
    }

    fn todos(&self) -> &Arc<Vec<Todo>> {
        &self.todos
    }

    /// The plan as it stands, for the goal gate's evidence and machine leaves.
    fn plan_state(&self) -> crate::plan_state::PlanState {
        crate::plan_state::PlanState {
            todos: (*self.todos).clone(),
            decisions: (*self.decisions).clone(),
        }
    }

    fn decisions(&self) -> &Arc<Vec<hotl_types::Decision>> {
        &self.decisions
    }

    /// The same two-channel read a turn takes off the published head, taken
    /// from the actor's own copy — the freshest one there is, and no watch
    /// round-trip. Read-only: nothing here advances or publishes.
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            durable: Arc::clone(&self.items),
            durable_estimate: self.estimated,
            durable_image_bytes: self.image_bytes,
            tail: tail_for(&self.todos),
        }
    }

    /// Apply one acked item. Deliberately does NOT publish: a commit and the
    /// steer released behind it must reach the head as one visible step (see
    /// `release_steers`), or a turn's refresh could observe the commit
    /// without the steer that overtook it.
    fn apply(&mut self, item: impl Into<Arc<Item>>) {
        let item = item.into();
        self.estimated += tokens::estimate_item_with(&item, &self.profile);
        self.image_bytes += tokens::image_b64_bytes(std::slice::from_ref(&item));
        Arc::make_mut(&mut self.items).push(item);
    }

    /// Record the durable leaf and epoch an acked unit advanced the head to.
    fn advance(&mut self, leaf: String, seq: u64) {
        if self.first_entry.is_none() {
            self.first_entry = Some(leaf.clone());
        }
        self.leaf = Some(leaf);
        self.epoch = seq;
    }

    /// The log span a fold about to run covers: from the entry after the last
    /// fold (or this head's first entry) to the newest entry applied.
    fn fold_span(&self) -> Option<(String, String)> {
        let start = self
            .last_fold
            .clone()
            .or_else(|| self.first_entry.clone())?;
        Some((start, self.leaf.clone()?))
    }

    fn set_todos(&mut self, todos: Vec<Todo>) {
        self.todos = Arc::new(todos);
    }

    fn plan_snapshot(&self) -> (Arc<Vec<Todo>>, Arc<Vec<hotl_types::Decision>>) {
        (Arc::clone(&self.todos), Arc::clone(&self.decisions))
    }

    fn restore_plan(
        &mut self,
        (todos, decisions): (Arc<Vec<Todo>>, Arc<Vec<hotl_types::Decision>>),
    ) {
        self.todos = todos;
        self.decisions = decisions;
    }

    /// Append decisions, stamping each with the session clock — the model
    /// supplies `what`/`why` and never the time.
    fn append_decisions(&mut self, new: Vec<hotl_types::Decision>, now_ms: u64) {
        if new.is_empty() {
            return;
        }
        let mut all = (*self.decisions).clone();
        all.extend(new.into_iter().map(|d| hotl_types::Decision {
            when_ms: now_ms,
            ..d
        }));
        self.decisions = Arc::new(all);
    }

    /// Re-point the projection after a fold. The published head moves without
    /// an epoch bump: the compaction entry's own commit already advanced
    /// `leaf`/`epoch`, and this is that entry taking effect. Unobservable
    /// mid-turn by construction — the actor terminates a turn *before*
    /// committing a compaction (§Read invariant).
    fn repoint(&mut self, items: Vec<Arc<Item>>) {
        // O(folded list), rare, and correct by construction.
        self.estimated = tokens::estimate_items_with(&items, &self.profile);
        self.image_bytes = tokens::image_b64_bytes(&items);
        self.items = Arc::new(items);
        self.publish();
    }

    /// The one publish site. `watch::Sender::send` never fails here: the
    /// actor holds a receiver for the whole session inside `SharedDeps`.
    fn publish(&mut self) {
        let _ = self.tx.send(Arc::new(ProjectionHead {
            items: Arc::clone(&self.items),
            todos: Arc::clone(&self.todos),
            decisions: Arc::clone(&self.decisions),
            estimated: self.estimated,
            image_bytes: self.image_bytes,
            leaf: self.leaf.clone(),
            epoch: self.epoch,
        }));
    }
}

/// Why a held steer may land right now — and, for the one case that needs
/// it, the *proof*. There is no third variant, and between them they are the
/// whole of the protection the `ProposePrepared` handler's old `sampling`
/// flip gave: a steer is only ever appended at a boundary the actor itself
/// just created, so it can never precede an assistant item that could not
/// have seen it (72a6f1b).
#[derive(Clone, Copy, Debug)]
enum Boundary {
    /// A commit this turn made just landed and was applied to the head.
    /// `stage` is the proposer's own declaration that its sample had closed
    /// — the mid-sample half of the old assert's protection, checked rather
    /// than assumed (see [`crate::SampleStage`]).
    CommitSettled { stage: crate::SampleStage },
    /// The turn is over; nothing will answer an open batch now, so no sample
    /// can be in flight by construction.
    TurnEnded,
}

impl Boundary {
    /// Whether this really is a boundary a held steer may land at.
    fn is_between_samples(self) -> bool {
        match self {
            Self::CommitSettled { stage } => stage == crate::SampleStage::AtBoundary,
            Self::TurnEnded => true,
        }
    }
}

/// How a drain settles the tickets it resolves.
#[derive(Clone, Copy)]
enum Resolution {
    /// The ordinary path: the ticket reports its byte offset.
    Ack,
    /// The conflict table's Abort arm: the projection still advances over
    /// every entry the drain lands (the bytes are canon), but the turn's
    /// claim on them is discarded (commit-protocol.md §conflict table, step
    /// 3 then step 4).
    Abort,
}

/// The actor's mirror of the writer's queue (commit-protocol.md §Pipelined
/// commits). **Bookkeeping, not semantic state** (§Tripwire re-check): it
/// holds only entries already minted and already forwarded, it is fully
/// derivable from what the actor has sent, and no rule consults it as a
/// decision input — the conflict table reads the queued leaf, which is its
/// tail (and lives in `SessionLog::last_id`, not here).
///
/// Depth is bounded by the turn-side `ACK_WINDOW`: a turn may hold at most
/// that many unresolved tickets before it must wait on the oldest, and every
/// actor-originated append drains this first.
#[derive(Default)]
struct Pipeline {
    fifo: VecDeque<PendingAck>,
    /// Global commit order across the session (§Ordering authority),
    /// assigned at validation so a ticket carries it eagerly.
    ///
    /// In memory only. The shipped entry envelope has no `seq` field and
    /// golden byte-stability is defined over the parent chain exclusively,
    /// so writing one would be a wire-format change this revision does not
    /// make — and §Ordering authority already forbids a projector from
    /// consulting `seq` at all ("audit and debugging only").
    seq: u64,
}

impl Pipeline {
    fn is_empty(&self) -> bool {
        self.fifo.is_empty()
    }

    /// Assign the next commit order, at the mint that is about to happen.
    ///
    /// **Every** commit the actor makes calls this — `Sync` proposals,
    /// `Pipelined` proposals and actor-originated inline appends alike —
    /// because §Ordering authority defines `seq` as the global commit order
    /// across the whole session, not a count of the pipelined subset. A
    /// counter that skipped the other paths would also make S2c's watch
    /// predicate (`epoch >= my_ack_seq`, where `epoch` is the seq of the
    /// newest entry applied to the published head) compare two different
    /// numberings.
    ///
    /// Assigned at validation, before the write, so a ticket carries it
    /// eagerly — which means a mint the writer then refuses burns its
    /// number. That is harmless: the head simply never stops on it, and
    /// `seq` is monotonic either way.
    ///
    /// Within a proposal it is assigned per entry in proposal order, so the
    /// run is contiguous and `seq` order still equals disk order.
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Resolve every outstanding ack, in order — the barrier the actor runs
    /// before any inline append and the conflict table's step (3).
    ///
    /// INVARIANT: the projection advances strictly in ack order, and only on
    /// an ack. Enforced by `the_pipeline_advances_the_projection_in_fifo_order`
    /// and, end to end, by
    /// `a_writer_death_before_fsync_never_resolves_a_pipelined_ticket`.
    async fn drain(&mut self, head: &mut Head, resolution: Resolution) {
        while !self.is_empty() {
            // The borrow ends here, so the pop below is legal — and dropping
            // this future mid-await loses nothing: the receiver stays in the
            // FIFO for the next drain.
            let acked = {
                let Some(entry) = self.fifo.front_mut() else {
                    continue;
                };
                await_ack(&mut entry.ack).await
            };
            let Some(entry) = self.fifo.pop_front() else {
                continue;
            };
            let settled = apply_ack(entry, acked, head, resolution);
            head.publish();
            settled.resolve();
        }
    }
}

/// What woke the actor's select loop.
enum Woke {
    Ack(std::io::Result<hotl_store::Ack>),
    Cmd(Option<SessionCmd>),
}

/// The oldest pending ack, or a future that never resolves when there is
/// none — the loop's ack arm is only live while the FIFO is non-empty.
async fn next_ack(front: &mut Option<PendingAck>) -> std::io::Result<hotl_store::Ack> {
    match front {
        Some(entry) => await_ack(&mut entry.ack).await,
        None => std::future::pending().await,
    }
}

/// The writer's answer for one forwarded entry; a dropped sender means the
/// writer died before it could ack (the SIGKILL case), which is never an ack.
async fn await_ack(
    ack: &mut tokio::sync::oneshot::Receiver<std::io::Result<hotl_store::Ack>>,
) -> std::io::Result<hotl_store::Ack> {
    match ack.await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::other(
            "the log writer stopped before the entry was committed",
        )),
    }
}

/// A ticket that has been decided but not yet told. Held between the *apply*
/// and the *resolve* halves of commit-protocol.md §Read invariant's
/// "apply → publish → resolve" so the publish can sit between them — and so
/// a steer released at the same boundary joins the same published head.
#[must_use = "a decided ticket must be resolved, or its proposer waits forever"]
struct Settled {
    ticket: Option<tokio::sync::oneshot::Sender<Result<crate::CommitAck, crate::CommitFailed>>>,
    resolved: Result<crate::CommitAck, crate::CommitFailed>,
}

impl Settled {
    fn resolve(self) {
        if let Some(ticket) = self.ticket {
            let _ = ticket.send(self.resolved);
        }
    }
}

/// The *apply* half: fold one acked unit (entry or whole `Group`) into the
/// head. The caller publishes, then resolves — in that order, which is what
/// makes the turn's `epoch >= my_ack_seq` predicate a gate rather than a
/// race.
fn apply_ack(
    entry: PendingAck,
    acked: std::io::Result<hotl_store::Ack>,
    head: &mut Head,
    resolution: Resolution,
) -> Settled {
    let resolved = match acked {
        Ok(ack) => {
            for item in entry.items {
                head.apply(item);
            }
            head.advance(entry.id, entry.seq);
            match resolution {
                Resolution::Ack => Ok(crate::CommitAck { offset: ack.offset }),
                Resolution::Abort => Err(crate::CommitFailed::Aborted),
            }
        }
        // Nothing was acked, so the projection must not advance: a crash may
        // leave the log ahead of the projection, never the reverse.
        Err(_) => Err(crate::CommitFailed::LogSealed),
    };
    Settled {
        ticket: entry.ticket,
        resolved,
    }
}

/// Dependencies shared with turn tasks. The log is *not* here: only the actor
/// loop writes it, so it lives as a local in [`run`].
/// The model a session is running right now (0067): model, provider, window,
/// output cap and tokenizer profile change together or not at all. A turn
/// takes the `Arc` once, so "a switch lands on a turn boundary" is a property
/// of the type, not discipline at twenty read sites.
pub(crate) struct ActiveModel {
    /// `provider/model` as the log records it (`== model` at startup; the
    /// engine does not know the provider name).
    pub spec: String,
    pub model: String,
    pub provider: Arc<dyn Provider>,
    pub profile: crate::ModelProfile,
    /// The startup dialect is gone: the fallback chain and the housekeeping
    /// model names belonged to it.
    pub dialect_changed: bool,
}

pub(crate) struct SharedDeps {
    /// The one thing every model read goes through. A `RwLock` held for a
    /// pointer copy — no new crate.
    active: std::sync::RwLock<Arc<ActiveModel>>,
    rosters: Rosters,
    pub registry: Arc<Registry>,
    pub rules: Arc<Rules>,
    pub grants: Arc<hotl_tools::rules::SessionGrants>,
    /// The session's *current effective* permission mode — separate from
    /// `rules.mode()` (the startup default) so `SetMode` can flip it without
    /// reallocating `Rules` (task 4: mode moves, `Rules` stays a plain
    /// cheap-to-share value). Seeded from `rules.mode()` at session start.
    mode: AtomicU8,
    /// Plan mode, the second permission axis. A separate cell rather than a
    /// bit packed into `mode`: the two are set by separate commands and no
    /// invariant couples them, so there is nothing to keep consistent across
    /// a single load. Seeded from `rules.plan()` at session start.
    plan: AtomicBool,
    /// Wrap-up mode (0058 T8): the session is out of turn budget and has one
    /// prompt left to record a result. A third roster axis rather than a
    /// second meaning for `plan`, because it narrows further — everything
    /// that is not a read or `report_result` disappears — and the two are set
    /// by different callers for different reasons.
    wrapup: AtomicBool,
    /// The session's current effort, separate from `config.effort` (the
    /// startup default) so `SetEffort` can flip it without rebuilding
    /// `EngineConfig`. Encoded `0` = unset (provider default), `1..=5` = the
    /// ladder ascending — the sentinel is why this is an `AtomicU8` and not a
    /// packed `Option`, and it keeps the same shape as `mode`'s codec.
    effort: AtomicU8,
    /// The human set a rung by hand (`/effort`, `session/set_effort`), so the
    /// phase schedule stops writing over it — a deliberate pin outranks
    /// config (0059 T1).
    effort_pinned: AtomicBool,
    /// Tool calls this session has run, against `config.max_tool_calls`.
    /// Session-scoped, not per-turn: the cap exists so an unattended session
    /// cannot run forever, and a fresh turn is not a fresh budget.
    tool_calls: AtomicU64,
    pub(crate) meter: crate::Meter,
    pub(crate) cancels: Arc<crate::CancelEpochs>,
    /// Which budget thresholds have already been announced (bit 0 = 50%,
    /// 1 = 80%, 2 = 100%), so each fires once per session.
    budget_notices: AtomicU8,
    unpriced_told: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The endpoint refused a `max_tokens: 1` keep-alive (0073 D7): the
    /// session pings once, not forever.
    pub(crate) keepalive_rejected: Arc<AtomicBool>,
    /// Did the most recent tool batch run a verify-class command and no edit?
    /// Written by the turn task, read at the next turn's start to pick the
    /// schedule's phase. An atomic rather than a `TurnContinuation` field:
    /// a compaction respawn is the same turn and must keep the same answer.
    last_batch_verified: AtomicBool,
    sandbox_gaps_shown: AtomicBool,
    pub sandbox_enforced: bool,
    pub clock: Arc<dyn Clock>,
    pub system: Arc<str>,
    /// `tokens::estimate_text(&system)` computed once — the system prompt is
    /// a byte-stable session constant (0033 Task 7).
    pub system_estimate: u64,
    pub cwd: PathBuf,
    pub config: EngineConfig,
    /// The Layer-B budget every tool call in this session's batches draws a
    /// `subproc()` permit from — see `SessionDeps::concurrency`.
    pub concurrency: hotl_tools::concurrency::SessionConcurrency,
    pub hooks: Option<Arc<dyn crate::hooks::Hooks>>,
    /// §S1 HookRouter gate (Task 5): the union of event kinds `hooks`
    /// actually wants dispatched, read by every `hook_gate!` call site as
    /// one atomic load — never a fresh `Hooks::event_mask` dyn call — to
    /// decide whether to build ANY per-event work. `NONE` when `hooks` is
    /// `None`. Prefers `hooks.mask_handle()` — the SAME cell the impl
    /// narrows on eviction, so a mid-session narrowing is visible here
    /// immediately (reviewer finding: a one-time snapshot copy would go
    /// stale the moment the impl's own state changed). Falls back to a
    /// fresh `Arc` seeded from a single `event_mask()` call when the impl
    /// has no live handle to offer (the trait's default `None`) — the same
    /// "compute once at session start" shape `mode` uses for `rules.mode()`.
    hook_mask: Arc<AtomicU8>,
    /// The session-scoped `notify` drain (Finding 1 fix) — shared with
    /// whatever built this session's `SessionHandle`, so the CLI's exit-time
    /// drain call reaches the exact same detached `Notification` hook tasks
    /// this actor (and any `question_sink`) spawns.
    pub notifications: crate::hooks::NotificationDrain,
    /// The same masker the log's inline path uses (commit-protocol.md
    /// §Proposal payloads: "there is no second masking policy — only a
    /// second, cheap, caller") — cloned from `SessionLog`'s own `Arc<Masker>`
    /// at construction, so proposal build in the turn task masks under
    /// exactly the rules the actor would have used.
    masker: Arc<hotl_store::Masker>,
    /// The session's ULID, sent as every sample's `SamplingRequest::cache_key`
    /// (0045 D1): stable across resume, distinct per fork, shared by the
    /// speculative sample — which IS the next prefix.
    pub session_id: Arc<str>,
    pub network_session: Arc<str>,
    /// Monotonic masking-rules epoch (commit-protocol.md §Proposal
    /// payloads' `rules_epoch` guard). Today masking rules never change
    /// mid-session, so this is constant for the life of a `SharedDeps` — the
    /// guard is implemented anyway, ahead of whatever eventually bumps it.
    rules_epoch: std::sync::atomic::AtomicU32,
    /// Where this session files its plan artifact, if anywhere (0056 T2).
    plan_files: Option<crate::PlanFiles>,
    plan_writer: Option<crate::plan_state::PlanWriter>,
    /// The background job registry (0064): scoped into every tool call,
    /// read by `/jobs`, killed at session end.
    pub jobs: Arc<hotl_tools::jobs::JobContext>,
    /// The sub-agent registry (0072): scoped into every tool call, read by
    /// `/agents`, stopped at session end.
    pub children: Arc<hotl_tools::children::Children>,
    /// What the harness observed commands do (0056 T4). Session-scoped, not
    /// turn-scoped: a goal loop spans turns, and "has this run since the last
    /// edit" is exactly the question a per-turn ledger could not answer.
    pub(crate) command_ledger: std::sync::Mutex<hotl_context::goal::CommandLedger>,
    /// The read side of the published head (commit-protocol.md §Read
    /// invariant): a turn's sample-boundary refresh. Only a `Receiver` is
    /// shared — the `Sender` lives in [`run`]'s [`Head`], so the actor stays
    /// the sole publisher by construction rather than by convention.
    head_rx: tokio::sync::watch::Receiver<Arc<ProjectionHead>>,
}

/// `PermissionMode` has no natural discriminant to lean on across an atomic
/// (and shouldn't grow one just for this) — a tiny, exhaustively-matched
/// codec keeps the two in lockstep instead.
fn mode_to_u8(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Ask => 0,
        PermissionMode::Bypass => 1,
        PermissionMode::DontAsk => 2,
    }
}

fn u8_to_mode(v: u8) -> PermissionMode {
    match v {
        1 => PermissionMode::Bypass,
        2 => PermissionMode::DontAsk,
        _ => PermissionMode::Ask,
    }
}

/// `0` is "unset", not a rung — the ladder starts at 1 so "the provider's own
/// default" stays representable.
fn effort_to_u8(effort: Option<Effort>) -> u8 {
    match effort {
        None => 0,
        Some(Effort::Low) => 1,
        Some(Effort::Medium) => 2,
        Some(Effort::High) => 3,
        Some(Effort::XHigh) => 4,
        Some(Effort::Max) => 5,
    }
}

fn u8_to_effort(v: u8) -> Option<Effort> {
    match v {
        1 => Some(Effort::Low),
        2 => Some(Effort::Medium),
        3 => Some(Effort::High),
        4 => Some(Effort::XHigh),
        5 => Some(Effort::Max),
        _ => None,
    }
}

impl SharedDeps {
    fn new(
        deps: SessionDeps,
        notifications: crate::hooks::NotificationDrain,
        head_rx: tokio::sync::watch::Receiver<Arc<ProjectionHead>>,
        jobs: Arc<hotl_tools::jobs::JobContext>,
        children: Arc<hotl_tools::children::Children>,
    ) -> (Self, SessionLog) {
        let mode = AtomicU8::new(mode_to_u8(deps.rules.mode()));
        let plan = AtomicBool::new(deps.rules.plan());
        let effort = AtomicU8::new(effort_to_u8(deps.config.effort));
        let effort_pinned = AtomicBool::new(false);
        let tool_calls = AtomicU64::new(0);
        let budget_notices = AtomicU8::new(0);
        let keepalive_rejected = Arc::new(AtomicBool::new(false));
        let last_batch_verified = AtomicBool::new(false);
        let sandbox_gaps_shown = AtomicBool::new(false);
        let hook_mask = deps
            .hooks
            .as_ref()
            .and_then(|h| h.mask_handle())
            .unwrap_or_else(|| {
                Arc::new(AtomicU8::new(
                    deps.hooks
                        .as_ref()
                        .map_or(crate::hooks::EventMask::NONE, |h| h.event_mask())
                        .bits(),
                ))
            });
        // Cloned before `deps.log` moves out below — cheap (an `Arc` bump),
        // and it's how a turn-side `prepare_payload` call ends up masking
        // under the exact same rules the log's own inline path uses.
        let masker = deps.log.masker_handle();
        let session_id: Arc<str> = deps.log.session_id.as_str().into();
        let network_session: Arc<str> = deps
            .config
            .network_session
            .as_deref()
            .map_or_else(|| Arc::clone(&session_id), Arc::from);
        let system: Arc<str> = deps.system.into();
        let system_estimate = tokens::estimate_text_with(&system, &deps.config.token_profile);
        let active = Arc::new(ActiveModel {
            spec: deps
                .config
                .model_spec
                .clone()
                .unwrap_or_else(|| deps.config.model.clone()),
            model: deps.config.model.clone(),
            provider: deps.provider,
            profile: crate::ModelProfile::from_config(&deps.config),
            dialect_changed: false,
        });
        let shared = Self {
            active: std::sync::RwLock::new(active),
            rosters: Rosters::of(&deps.registry),
            registry: deps.registry,
            rules: deps.rules,
            grants: Arc::new(hotl_tools::rules::SessionGrants::new(deps.cwd.clone())),
            mode,
            plan,
            wrapup: AtomicBool::new(false),
            effort,
            effort_pinned,
            tool_calls,
            meter: crate::Meter::default(),
            cancels: Arc::new(crate::CancelEpochs::default()),
            budget_notices,
            unpriced_told: std::sync::Mutex::default(),
            keepalive_rejected,
            last_batch_verified,
            sandbox_gaps_shown,
            sandbox_enforced: deps.sandbox_enforced,
            clock: deps.clock,
            system,
            system_estimate,
            cwd: deps.cwd,
            config: deps.config,
            concurrency: deps.concurrency,
            hooks: deps.hooks,
            hook_mask,
            notifications,
            masker,
            session_id,
            network_session,
            rules_epoch: std::sync::atomic::AtomicU32::new(0),
            head_rx,
            plan_files: deps.plan_files,
            plan_writer: None,
            jobs,
            children,
            command_ledger: std::sync::Mutex::new(hotl_context::goal::CommandLedger::default()),
        };
        (shared, deps.log)
    }

    /// Render the plan artifact for this session, if it files one. Every
    /// failure is swallowed: a read-only data dir must not fail a
    /// `todo_write`, and the log already holds the truth.
    fn write_plan_artifact(&self, state: &crate::plan_state::PlanState) {
        let Some(files) = self.plan_files.as_ref() else {
            return;
        };
        let artifact = crate::plan_state::PlanArtifact::new(
            files.project.clone(),
            self.session_id.to_string(),
            self.clock.now_ms(),
            state,
        );
        if let Some(writer) = self.plan_writer.as_ref() {
            writer.submit(artifact);
        }
    }

    /// The session's plan as markdown, for the compaction digest (0057's
    /// COPY VERBATIM list names the plan's DECISIONS, and the model cannot
    /// copy what it was not shown). Read off the published head, so it is the
    /// plan as it stands at the fold. `None` when there is no plan yet.
    pub(crate) fn plan_markdown(&self) -> Option<String> {
        let state = self.head_rx.borrow().plan_state();
        (!state.is_empty()).then(|| state.markdown())
    }

    /// The human-readable half of the artifact, for the `present_plan` reply
    /// and the surfaces' card. `None` when this session files none.
    pub(crate) fn plan_artifact_path(&self) -> Option<String> {
        self.plan_files
            .as_ref()
            .map(|f| f.dir.join("current.md").display().to_string())
    }

    /// A turn's read side of the published head — see the `head_rx` field
    /// doc. Cloned per turn task; `watch::Receiver` clones observe the same
    /// value, so this grants no second source of truth.
    pub(crate) fn head(&self) -> tokio::sync::watch::Receiver<Arc<ProjectionHead>> {
        self.head_rx.clone()
    }

    /// The live §S1 mask [`crate::hooks::hook_gate!`] branches on — see the
    /// `hook_mask` field doc.
    pub(crate) fn hook_mask(&self) -> crate::hooks::EventMask {
        crate::hooks::mask_of(&self.hook_mask)
    }

    /// The mode `evaluate` should gate against right now — not necessarily
    /// `rules.mode()`, which is only ever the startup default.
    pub(crate) fn effective_mode(&self) -> PermissionMode {
        u8_to_mode(self.mode.load(Ordering::Relaxed))
    }

    /// Runtime mode-mutation entry point (`SessionCmd::SetMode`, reachable
    /// via ACP `session/set_mode` and the TUI `/mode` command). Routes
    /// through [`hotl_tools::rules::enforced_mode`] — the same coercion
    /// `Rules::with_mode` applies at startup — so a `security-enforced`
    /// build can't be flipped to `Bypass` mid-session by a client request.
    /// Returns the mode actually stored (post-coercion) so the caller logs
    /// the durable `ModeSet` entry with what really took effect, not the
    /// raw request.
    fn set_mode(&self, mode: PermissionMode) -> PermissionMode {
        let mode = hotl_tools::rules::enforced_mode(mode);
        self.mode.store(mode_to_u8(mode), Ordering::Relaxed);
        mode
    }

    /// The active model, provider and profile (0067): a pointer copy.
    pub(crate) fn active(&self) -> Arc<ActiveModel> {
        Arc::clone(
            &self
                .active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Install a switched model (0067). The turn that is running keeps its
    /// own `Arc`; the next `Turn::new` reads this one.
    pub(crate) fn set_active(&self, next: Arc<ActiveModel>) {
        *self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    }

    /// The model a one-off call takes. Same dialect: `utility_model` →
    /// `fast_model` → the session model, as configured. After a
    /// cross-dialect switch: the active session model — the configured names
    /// belong to the startup provider (0067 decision 7).
    pub(crate) fn housekeeping_model(&self) -> String {
        let active = self.active();
        if active.dialect_changed {
            active.model.clone()
        } else {
            self.config.utility()
        }
    }

    /// Plan mode right now — the second axis `evaluate` gates against.
    pub(crate) fn effective_plan(&self) -> bool {
        self.plan.load(Ordering::Relaxed)
    }

    /// Wrap-up right now (0058 T8). Not durable: it belongs to one prompt at
    /// the end of a child's life, and a resumed session has a fresh budget.
    pub(crate) fn effective_wrapup(&self) -> bool {
        self.wrapup.load(Ordering::Relaxed)
    }

    pub(crate) fn current_tool_defs(&self) -> &Arc<[ToolDef]> {
        if self.effective_wrapup() {
            &self.rosters.wrapup
        } else if self.effective_plan() {
            &self.rosters.plan
        } else {
            &self.rosters.all
        }
    }

    fn set_wrapup(&self, on: bool) {
        self.wrapup.store(on, Ordering::Relaxed);
    }

    /// Runtime plan-mutation entry point (`SessionCmd::SetPlan`, reachable via
    /// ACP `session/set_plan` and the TUI `/plan` command). No `enforced_mode`
    /// counterpart: the overlay only ever adds an ask, so no build tightens it.
    fn set_plan(&self, plan: bool) {
        self.plan.store(plan, Ordering::Relaxed);
    }

    /// The depth the next request should carry — not `config.effort`, which is
    /// only ever the startup default.
    pub(crate) fn effective_effort(&self) -> Option<Effort> {
        u8_to_effort(self.effort.load(Ordering::Relaxed))
    }

    /// Runtime effort-mutation entry point (`SessionCmd::SetEffort`, reachable
    /// via ACP `session/set_effort` and the TUI `/effort` command). No
    /// `enforced_mode` counterpart: no build tightens effort.
    fn set_effort(&self, effort: Option<Effort>) {
        self.effort.store(effort_to_u8(effort), Ordering::Relaxed);
        // A hand-set rung is a decision, and the schedule is configuration:
        // the decision wins for the rest of the session.
        self.effort_pinned.store(true, Ordering::Relaxed);
    }

    /// Would this batch cross `max_tool_calls`? Checked once per batch, so a
    /// wide batch may cross by its own width — the cap is a runaway backstop.
    /// `Some((used, cap))` refuses.
    pub(crate) fn tool_call_budget(&self) -> Option<(f64, f64)> {
        let cap = self.config.max_tool_calls;
        if cap == 0 {
            return None;
        }
        let used = self.tool_calls.load(Ordering::Relaxed);
        (used >= cap).then_some((used as f64, cap as f64))
    }

    /// Count `n` calls against the session's tool-call budget.
    pub(crate) fn count_tool_calls(&self, n: u64) {
        self.tool_calls.fetch_add(n, Ordering::Relaxed);
    }

    /// A child's bill against this session's caps (0072 D11): its tokens
    /// priced at its own model, its tool calls counted. Same threshold
    /// notice `add_spend` gives a sample.
    pub(crate) fn charge_child(&self, charge: &hotl_tools::children::ChildCharge) -> Option<u8> {
        self.count_tool_calls(charge.tool_calls);
        let cost = self
            .config
            .prices
            .cost_usd(&charge.model, &charge.usage)
            .unwrap_or(0.0);
        self.add_spend(cost)
    }

    pub(crate) fn unpriced_notice(&self, model: &str) -> Option<EngineEvent> {
        if self.config.max_cost_usd <= 0.0 || self.config.prices.prices(model).is_some() {
            return None;
        }
        let mut told = self
            .unpriced_told
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        told.insert(model.to_owned())
            .then(|| EngineEvent::UnpricedModel {
                model: model.to_owned(),
            })
    }

    pub(crate) fn tell_unpriced(&self, events: &mpsc::Sender<EngineEvent>, model: &str) {
        let Some(notice) = self.unpriced_notice(model) else {
            return;
        };
        if events.try_send(notice).is_err() {
            self.unpriced_told
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(model);
        }
    }

    /// Session spend so far, in USD.
    pub(crate) fn spent_usd(&self) -> f64 {
        self.meter.spent_usd()
    }

    /// Fold one sample's cost into the session total and report any spend
    /// threshold it just crossed. Each threshold is announced once.
    pub(crate) fn add_spend(&self, usd: f64) -> Option<u8> {
        if usd > 0.0 {
            self.meter.add_spend_micros((usd * 1_000_000.0) as u64);
        }
        let cap = self.config.max_cost_usd;
        if cap <= 0.0 {
            return None;
        }
        let pct = (self.spent_usd() / cap * 100.0) as u32;
        // Highest crossed threshold first: a jump straight past 80 to 100
        // should say 100, not 50.
        for (bit, threshold) in [(2u8, 100u32), (1, 80), (0, 50)] {
            if pct >= threshold {
                let mask = 1u8 << bit;
                let before = self.budget_notices.fetch_or(mask, Ordering::Relaxed);
                if before & mask == 0 {
                    return Some(threshold as u8);
                }
                return None;
            }
        }
        None
    }

    pub(crate) fn first_bash_ask_note(&self) -> Option<&str> {
        let gaps = self.config.sandbox_gaps.as_deref()?;
        (!self.sandbox_gaps_shown.swap(true, Ordering::Relaxed)).then_some(gaps)
    }

    /// What the last tool batch was: a verify-class command with no edit
    /// alongside it. The turn task's half of the phase derivation (0059 T1).
    pub(crate) fn note_batch_verified(&self, verified: bool) {
        self.last_batch_verified.store(verified, Ordering::Relaxed);
    }

    /// Which phase the next turn opens in. `plan` when plan mode is on, or
    /// when the plan is between steps; a previous batch that only verified
    /// means `verify`; else `implement`. Plan outranks verify deliberately —
    /// deciding what a green test run means is planning, not verifying.
    fn turn_phase(&self) -> hotl_provider::Phase {
        if self.effective_plan() || self.plan_is_between_steps() {
            hotl_provider::Phase::Plan
        } else if self.last_batch_verified.load(Ordering::Relaxed) {
            hotl_provider::Phase::Verify
        } else {
            hotl_provider::Phase::Implement
        }
    }

    /// Work left, and nothing being worked on (0056 T1) — the moment the last
    /// step landed and the next has not been chosen.
    ///
    /// Both guards are load-bearing. An **empty** plan is not a plan: without
    /// the `has_open_nodes` clause every session that never calls `todo_write`
    /// would sit in `plan` forever, since a list of nothing trivially has no
    /// node in progress. An **all-completed** plan is finished work, not an
    /// unfinished one. `Failed` and `NeedsMoreSteps` count as open, which is
    /// exactly right: those are the nodes worth thinking about rather than
    /// grinding at. A `replan` node needs no special case — while it runs it
    /// is implementation, and when it lands the plan is between steps again.
    fn plan_is_between_steps(&self) -> bool {
        let head = self.head_rx.borrow();
        let nodes = head.nodes();
        crate::plan_state::has_open_nodes(nodes)
            && !nodes
                .iter()
                .any(|n| n.status == hotl_types::TodoStatus::InProgress)
    }

    /// Write the schedule's rung for this turn's phase, at turn start only —
    /// so every sample inside one turn carries one depth. Appends no
    /// `EffortSet` entry: the schedule is config, and `hotl resume` re-derives
    /// it. A pinned session is left alone.
    fn apply_effort_schedule(&self) {
        let Some(schedule) = self.config.effort_schedule else {
            return;
        };
        if self.effort_pinned.load(Ordering::Relaxed) {
            return;
        }
        let rung = schedule.rung(self.turn_phase()).or(self.config.effort);
        self.effort.store(effort_to_u8(rung), Ordering::Relaxed);
    }

    /// Commit one entry: forward it to the writer at the `Durable` tier and
    /// await the ack ("Writer fsyncs, acks with the byte offset" —
    /// commit-protocol.md §Durability ordering). `false` = the log is sealed,
    /// and the caller must NOT advance the projection.
    ///
    /// INVARIANT: the projection only ever advances after this returns `true`,
    /// so a crash can leave the log ahead of the projection but never the
    /// reverse. Enforced by
    /// `a_writer_death_before_fsync_never_leaves_the_projection_ahead_of_the_log`.
    ///
    /// The failure surfaces to the user via the turn outcome, not stderr.
    ///
    /// The pipeline is drained first, always: this entry's ack sits *behind*
    /// everything already forwarded, so projecting it before those would
    /// invert the ack order the whole design rests on.
    ///
    /// The payload is taken **by value** and its item (if any) applied here,
    /// so the head advances — and publishes — in exactly one place per
    /// commit path. A caller that appended and then pushed for itself could
    /// leave the published head one entry behind the projection it names.
    async fn append(
        &self,
        log: &mut SessionLog,
        pipeline: &mut Pipeline,
        head: &mut Head,
        payload: EntryPayload,
    ) -> bool {
        pipeline.drain(head, Resolution::Ack).await;
        let seq = pipeline.next_seq();
        if log
            .append_acked(&payload, self.clock.now_ms())
            .await
            .is_err()
        {
            return false;
        }
        if let EntryPayload::Item { item } = payload {
            head.apply(item);
        }
        // `append_acked` only advances the chain on a committed entry, so
        // this is the id of the line that just landed.
        if let Some(id) = log.last_id() {
            head.advance(id.to_string(), seq);
        }
        head.publish();
        true
    }

    /// The masker turn-side proposal build masks under
    /// ([`crate::turn`]'s `prepare_entry`) — see the `masker` field doc.
    pub(crate) fn masker(&self) -> &Arc<hotl_store::Masker> {
        &self.masker
    }

    /// The current masking-rules epoch — see the `rules_epoch` field doc.
    pub(crate) fn rules_epoch(&self) -> u32 {
        self.rules_epoch.load(Ordering::Relaxed)
    }

    /// Commit one already-prepared entry: no serialization, no masking here
    /// (commit-protocol.md §Proposal payloads) — splice and forward only.
    /// Mirrors `append`'s durable-tier/await-ack shape.
    async fn append_prepared(
        &self,
        log: &mut SessionLog,
        prepared: hotl_store::PreparedPayload,
    ) -> bool {
        log.append_prepared(prepared, self.clock.now_ms())
            .await
            .is_ok()
    }

    /// The `Pipelined` half: mint, splice, forward, and hand the ack channel
    /// to the actor's FIFO — no await (commit-protocol.md §Durability
    /// ordering, step 3 answering before step 5).
    fn forward_prepared(
        &self,
        log: &mut SessionLog,
        prepared: hotl_store::PreparedPayload,
    ) -> Result<hotl_store::Forwarded, hotl_store::AppendError> {
        log.forward_prepared(prepared, self.clock.now_ms())
    }

    /// The `Group` half of the same (commit-protocol.md §Causal groups): one
    /// writer message, one `sync_data`, one ack bearing the group's last
    /// entry id.
    fn forward_group(
        &self,
        log: &mut SessionLog,
        group: Vec<hotl_store::PreparedPayload>,
    ) -> Result<hotl_store::Forwarded, hotl_store::AppendError> {
        log.forward_group(group, self.clock.now_ms())
    }
}

const PLAN_SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    mut deps: SessionDeps,
    cmd_rx: mpsc::Receiver<SessionCmd>,
    cmd_tx: mpsc::WeakSender<SessionCmd>,
    events: mpsc::Sender<EngineEvent>,
    current_turn: Arc<Mutex<crate::TurnSlot>>,
    notifications: crate::hooks::NotificationDrain,
    head_tx: tokio::sync::watch::Sender<Arc<ProjectionHead>>,
    meter: crate::Meter,
    cancels: Arc<crate::CancelEpochs>,
    grants: Arc<hotl_tools::rules::SessionGrants>,
) {
    // Resumed history is repaired on the way in, both for a steer that landed
    // mid-batch (`pair_tool_results`) and for a crash that persisted an
    // assistant's tool calls without their results (`close_dangling_batches`)
    // — either would otherwise fail every request on the session forever.
    //
    // The `todo_write` checklist (M4/tier-1 gap #3) is actor-owned, ephemeral
    // session context: it never lives in the durable projection — it is
    // stitched onto a *read* of the head only (`ProjectionHead::snapshot`),
    // the same "ephemeral, request-only" shape as the MOIM turn-context
    // block. A resumed session seeds it from its replayed `Todos` entry
    // (`SessionDeps::initial_todos`); a fresh session starts empty.
    let head_rx = head_tx.subscribe();
    let mut head = Head::new(
        head_tx,
        close_dangling_batches(pair_tool_results(std::mem::take(&mut deps.initial_items))),
        std::mem::take(&mut deps.initial_todos),
        std::mem::take(&mut deps.initial_decisions),
        deps.config.token_profile,
    );
    let mut running = false;
    // The active goal (0034). In-memory beyond the seed, so the turn counter
    // resets on resume by design; the condition itself is durable (`GoalSet`).
    let goal_started_ms = deps.clock.now_ms();
    let mut goal: Option<GoalState> = deps
        .initial_goal
        .take()
        .map(|c| GoalState::new(c, goal_started_ms));
    let mut queue: VecDeque<QueuedPrompt> = VecDeque::new();
    // Steers that arrived while a turn was live (or a tool batch open),
    // waiting for a boundary before they can be appended.
    let mut held_steers: Vec<HeldSteer> = Vec::new();
    // A notification released at a mid-turn commit boundary that the model
    // may never sample against (the sample it landed behind ended the turn):
    // `TurnFinished` turns it into a `Continue` (0064 D3, 0072 T3).
    let mut released_notice = false;
    // The job registry (0064): `<session>.jobs` beside the log. Its notify
    // closure reaches this very actor — a weak sender, like every sink the
    // actor's own state holds — and a completion rides `send` on a spawned
    // task, never `try_send`: a full channel must not drop it.
    let jobs = {
        let cmd_tx = cmd_tx.clone();
        let events = events.clone();
        hotl_tools::jobs::JobContext::new(
            deps.log.path().with_extension("jobs"),
            deps.config.max_jobs,
            Arc::new(move |event| match event {
                hotl_tools::jobs::JobEvent::Started {
                    id,
                    call_id,
                    pid,
                    command,
                    detached,
                } => {
                    let _ = events.try_send(EngineEvent::JobStarted {
                        id: call_id,
                        job: id,
                        pid,
                        command,
                        detached,
                    });
                }
                hotl_tools::jobs::JobEvent::Done {
                    id,
                    call_id,
                    command,
                    rc,
                    secs,
                    tail,
                    stopped_by,
                    log,
                } => {
                    let rc = rc.to_string();
                    let _ = events.try_send(EngineEvent::JobDone {
                        id: call_id,
                        job: id.clone(),
                        rc: rc.clone(),
                        secs,
                        stopped_by: stopped_by.map(str::to_string),
                    });
                    let text =
                        crate::job_notification(&id, &command, &rc, secs, &tail, stopped_by, &log);
                    let cmd_tx = cmd_tx.clone();
                    tokio::spawn(async move {
                        if let Some(tx) = cmd_tx.upgrade() {
                            let _ = tx
                                .send(SessionCmd::Notify {
                                    text,
                                    synthetic: SyntheticReason::BackgroundJob,
                                    key: None,
                                    charge: None,
                                })
                                .await;
                        }
                    });
                }
            }),
        )
    };
    // The sub-agent registry (0072): the tools reach it through the
    // `CHILDREN` task-local a turn scopes around each call.
    let children = Arc::new(hotl_tools::children::Children::new(
        deps.config.max_children,
    ));
    let (mut shared, mut log) = SharedDeps::new(deps, notifications, head_rx, jobs, children);
    shared.meter = meter;
    shared.cancels = cancels;
    shared.grants = grants;
    shared.plan_writer = shared
        .plan_files
        .clone()
        .map(crate::plan_state::PlanWriter::spawn);
    let shared = Arc::new(shared);
    let mut plan_note = PlanNote::new(shared.effective_plan());
    // Usage carried across compaction respawns within one logical turn.
    let mut carry_usage = TokenUsage::default();
    // The misprediction count's twin of `carry_usage` (0050 T5): a compaction
    // respawn or a goal-loop continuation is still one prompt, and the single
    // `TurnDone` reports the whole prompt's number.
    let mut carry_mispredictions: u32 = 0;
    let mut compact_streak: u32 = 0;
    let mut pipeline = Pipeline::default();
    // A human fold waiting for the turn boundary (0066). Newest wins; a
    // process exit drops it (decision 6).
    let mut pending_fold: Option<FoldRequest> = None;
    // A `/model` switch waiting for the turn boundary (0067). Newest wins.
    let mut pending_model: Option<crate::ModelSwitch> = None;
    // Auto-title bookkeeping (0071 T4): at most one title call per process,
    // and a `/rename` that lands first wins over it.
    let mut title = TitleState {
        armed: shared.config.auto_title,
        renamed: false,
    };
    let mut inbox = Inbox::new(cmd_rx, cmd_tx.clone());

    loop {
        let held = match inbox.held.pop_front() {
            Some(Held::Model(switch)) => {
                pending_model = Some(switch);
                if !running && !awaiting_tool_results(head.items()) {
                    land_parked_switch(
                        &shared,
                        &mut log,
                        &mut head,
                        &mut pipeline,
                        &mut pending_model,
                        &events,
                    )
                    .await;
                }
                continue;
            }
            Some(Held::Cmd(cmd)) => Some(cmd),
            None => None,
        };
        // The oldest pending ack is held out of the FIFO for the duration of
        // the select, so the ack future borrows a local rather than the
        // pipeline every command handler also needs. It goes straight back
        // when a command wins the race — before any handler runs, so a
        // handler's own drain still sees a whole FIFO.
        let mut front = match held {
            Some(_) => None,
            None => pipeline.fifo.pop_front(),
        };
        // Acks are polled first: the projection is what every command reads,
        // and the FIFO is bounded, so this can never starve the mailbox.
        let woke = match held {
            Some(cmd) => Woke::Cmd(Some(cmd)),
            None => tokio::select! {
                biased;
                acked = next_ack(&mut front) => Woke::Ack(acked),
                cmd = inbox.rx.recv() => Woke::Cmd(cmd),
            },
        };
        let cmd = match woke {
            Woke::Ack(acked) => {
                let Some(entry) = front else {
                    continue;
                };
                let stage = entry.stage;
                let settled = apply_ack(entry, acked, &mut head, Resolution::Ack);
                // A commit this turn made just landed: that is the boundary a
                // held steer was waiting for. It is appended BEFORE the
                // publish below, so a turn's refresh sees the commit and the
                // steer as one step — which is what turns a steer at the
                // boundary into a clean adoption miss instead of a race
                // (commit-protocol.md §Causal groups, the adoption rule).
                released_notice |= release_steers(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    &mut held_steers,
                    &mut plan_note,
                    Boundary::CommitSettled { stage },
                    &events,
                )
                .await;
                head.publish();
                // The turn may have finished while this ack was in flight —
                // its `TurnFinished` arm has run and found nothing to
                // release. A notice released here, behind that turn, has
                // nobody to answer it: ask for the continuation now (0064
                // D3), the same way `TurnFinished` does.
                if !running && std::mem::take(&mut released_notice) {
                    if let Some(tx) = cmd_tx.upgrade() {
                        tokio::spawn(async move {
                            let _ = tx.send(SessionCmd::Continue).await;
                        });
                    }
                }
                settled.resolve();
                continue;
            }
            Woke::Cmd(cmd) => {
                if let Some(entry) = front {
                    pipeline.fifo.push_front(entry);
                }
                match cmd {
                    Some(cmd) => cmd,
                    None => break,
                }
            }
        };
        let Some(cmd) = answer_read(&shared, &head, cmd) else {
            continue;
        };
        match cmd {
            SessionCmd::Prompt {
                text,
                images,
                tag,
                epoch,
                refused,
            } => {
                running = admit_prompt(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    &mut queue,
                    running,
                    QueuedPrompt {
                        text,
                        images,
                        synthetic: None,
                        output_format: None,
                        tags: tag.into_iter().collect(),
                        epoch,
                    },
                    &cmd_tx,
                    &events,
                    &current_turn,
                    !held_steers.is_empty(),
                    refused,
                )
                .await;
            }
            SessionCmd::PromptTagged {
                text,
                synthetic,
                output_format,
                tag,
                epoch,
                refused,
            } => {
                running = admit_prompt(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    &mut queue,
                    running,
                    QueuedPrompt {
                        text,
                        images: Vec::new(),
                        synthetic: Some(synthetic),
                        output_format,
                        tags: tag.into_iter().collect(),
                        epoch,
                    },
                    &cmd_tx,
                    &events,
                    &current_turn,
                    !held_steers.is_empty(),
                    refused,
                )
                .await;
            }
            SessionCmd::DropQueued { upto, reply } => {
                let mut dropped = Vec::new();
                queue.retain(|q| {
                    if q.tags.is_empty() || q.epoch >= upto {
                        return true;
                    }
                    dropped.extend(q.tags.iter().copied());
                    false
                });
                shared.cancels.handle(upto);
                let _ = reply.send(dropped);
            }
            SessionCmd::Continue => {
                if !running && crate::needs_continuation(head.items()) {
                    let token = install_turn_token(&current_turn);
                    let _ = events
                        .send(EngineEvent::TurnStarted { tags: Vec::new() })
                        .await;
                    spawn_turn(&shared, &cmd_tx, &events, token, None, None);
                    running = true;
                }
            }
            SessionCmd::Steer { text, images } => {
                admit_steer(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    &mut held_steers,
                    running,
                    HeldSteer {
                        text,
                        images,
                        synthetic: SyntheticReason::Steer,
                        key: None,
                    },
                    &events,
                )
                .await
            }
            SessionCmd::ShellNote { text } => {
                admit_steer(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    &mut held_steers,
                    running,
                    HeldSteer {
                        text,
                        images: Vec::new(),
                        synthetic: SyntheticReason::ShellCommand,
                        key: None,
                    },
                    &events,
                )
                .await
            }
            SessionCmd::Notify {
                text,
                synthetic,
                key,
                charge,
            } => {
                // A child's bill is spend the moment it is known (0072 D11),
                // whether the text lands now or at the next boundary.
                if let Some(c) = charge {
                    shared.tell_unpriced(&events, &c.model);
                    if let Some(pct) = shared.charge_child(&c) {
                        let _ = events.try_send(EngineEvent::BudgetNotice {
                            pct,
                            used_usd: shared.spent_usd(),
                            cap_usd: shared.config.max_cost_usd,
                        });
                    }
                }
                // D3: idle → a tagged turn starts; running → held like a
                // steer, so it can never split a tool batch or precede the
                // assistant item the model is still producing.
                if running || awaiting_tool_results(head.items()) {
                    push_or_fold_steer(
                        &mut held_steers,
                        HeldSteer {
                            text,
                            images: Vec::new(),
                            synthetic,
                            key,
                        },
                    );
                } else {
                    running = admit_prompt(
                        &shared,
                        &mut log,
                        &mut head,
                        &mut pipeline,
                        &mut queue,
                        running,
                        QueuedPrompt {
                            text,
                            images: Vec::new(),
                            synthetic: Some(synthetic),
                            output_format: None,
                            tags: Vec::new(),
                            epoch: 0,
                        },
                        &cmd_tx,
                        &events,
                        &current_turn,
                        !held_steers.is_empty(),
                        None,
                    )
                    .await;
                }
            }
            SessionCmd::Unnotify { key } => {
                // Held means not yet seen; released means the model has it,
                // and the duplicate is its own (D5).
                held_steers.retain(|s| s.key.as_deref() != Some(key.as_str()));
            }
            SessionCmd::Children { .. }
            | SessionCmd::Jobs { .. }
            | SessionCmd::MemoryEntries { .. }
            | SessionCmd::ContextBreakdown { .. }
            | SessionCmd::FoldReady { .. }
            | SessionCmd::GoalVerdict { .. } => {}
            SessionCmd::StopChild { id, reply } => {
                let _ = reply.send(shared.children.stop(&id));
            }
            SessionCmd::StopJob { id, reply } => {
                let _ = reply.send(shared.jobs.jobs.stop(&id));
            }
            SessionCmd::Rename(name) => {
                title.renamed = true;
                let _ = shared
                    .append(
                        &mut log,
                        &mut pipeline,
                        &mut head,
                        EntryPayload::Rename { name },
                    )
                    .await;
            }
            SessionCmd::SetColor(color) => {
                let _ = shared
                    .append(
                        &mut log,
                        &mut pipeline,
                        &mut head,
                        EntryPayload::ColorSet { color },
                    )
                    .await;
            }
            SessionCmd::Aside { question } => {
                spawn_aside(&shared, &cmd_tx, &events, &head, question);
            }
            SessionCmd::Fold { focus, reply } => {
                if running {
                    pending_fold = Some(FoldRequest { focus });
                    let _ = reply.send(crate::FoldAdmission::Queued);
                } else {
                    // Reply first: the ACP arm awaits it, and the fold can
                    // take two minutes.
                    let _ = reply.send(crate::FoldAdmission::Started);
                    fold_now(
                        &shared,
                        &mut log,
                        &mut head,
                        &mut pipeline,
                        focus.as_deref(),
                        &events,
                        &mut carry_usage,
                        &current_turn,
                        &mut inbox,
                    )
                    .await;
                }
            }
            SessionCmd::AsideResult { question, result } => {
                // Log-only spend: replay drops `Usage`, no `Item` is written,
                // so compaction and replay never see the aside.
                let event = match result {
                    Ok((text, usage)) => {
                        let _ = shared
                            .append(
                                &mut log,
                                &mut pipeline,
                                &mut head,
                                EntryPayload::Usage {
                                    usage,
                                    request_id: None,
                                },
                            )
                            .await;
                        EngineEvent::AsideDone {
                            question,
                            text,
                            usage,
                        }
                    }
                    Err(reason) => EngineEvent::AsideFailed { question, reason },
                };
                let _ = events.send(event).await;
            }
            SessionCmd::SetTitle { title: t, usage } => {
                // A name that landed meanwhile outranks the title: the entry
                // is not written, the spend is still reported.
                let t = t.filter(|_| !title.renamed);
                if let Some(t) = &t {
                    let _ = shared
                        .append(
                            &mut log,
                            &mut pipeline,
                            &mut head,
                            EntryPayload::Title { title: t.clone() },
                        )
                        .await;
                }
                let _ = events
                    .send(EngineEvent::SessionTitled { title: t, usage })
                    .await;
            }
            SessionCmd::SetMode(mode) => {
                // Effective immediately: the atomic, not a rebuilt `Rules`,
                // is what `evaluate` reads. The durable entry is what lets
                // `hotl resume` restore it, exactly like `Rename`/name — it
                // records the post-coercion mode, so a security-enforced
                // build's log never claims `bypass` while it actually ran
                // `ask`.
                let mode = shared.set_mode(mode);
                let _ = shared
                    .append(
                        &mut log,
                        &mut pipeline,
                        &mut head,
                        EntryPayload::ModeSet {
                            mode: mode.as_str().into(),
                        },
                    )
                    .await;
            }
            SessionCmd::SetWrapUp(on) => shared.set_wrapup(on),
            SessionCmd::SetPlan(plan) => {
                // The plan axis, same shape as `SetMode`: atomic first so it
                // gates the running session immediately, then the durable
                // entry `hotl resume` replays. No coercion — see `set_plan`.
                shared.set_plan(plan);
                let _ = shared
                    .append(
                        &mut log,
                        &mut pipeline,
                        &mut head,
                        EntryPayload::PlanSet { on: plan },
                    )
                    .await;
                plan_note.set(plan);
                if !running && !awaiting_tool_results(head.items()) {
                    if let Some(on) = plan_note.take() {
                        let _ = shared
                            .append(&mut log, &mut pipeline, &mut head, plan_reminder(on))
                            .await;
                    }
                }
            }
            SessionCmd::SetModel { switch, reply } => {
                let verdict = admit_model_switch(&shared, &head, &switch);
                match verdict {
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                    Ok(false) => {
                        let _ = reply.send(Ok(true)); // already the active model
                    }
                    Ok(true) if running || awaiting_tool_results(head.items()) => {
                        pending_model = Some(switch);
                        let _ = reply.send(Ok(false));
                    }
                    Ok(true) => {
                        apply_model_switch(
                            &shared,
                            &mut log,
                            &mut head,
                            &mut pipeline,
                            switch,
                            &events,
                        )
                        .await;
                        let _ = reply.send(Ok(true));
                    }
                }
            }
            SessionCmd::SetEffort(effort) => {
                // Same shape as `SetPlan`: atomic first so the next request
                // carries it, then the durable entry `hotl resume` replays.
                // Without the entry a resumed session would silently revert to
                // the config default while the status line still showed what
                // the user set.
                shared.set_effort(effort);
                let _ = shared
                    .append(
                        &mut log,
                        &mut pipeline,
                        &mut head,
                        EntryPayload::EffortSet {
                            effort: effort.map(|e| e.as_str().to_string()),
                        },
                    )
                    .await;
            }
            SessionCmd::PresentPlan { summary, nodes } => {
                // The same durable path a `todo_write` takes — a presented
                // plan IS the plan, not a proposal held somewhere else — plus
                // the event that puts it in front of the human.
                if let Some((items, decisions)) = commit_plan(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    nodes,
                    Vec::new(),
                    shared.clock.now_ms(),
                )
                .await
                {
                    shared.write_plan_artifact(&crate::plan_state::PlanState {
                        todos: items.clone(),
                        decisions,
                    });
                    let _ = events
                        .send(EngineEvent::TodosChanged {
                            items: items.clone(),
                        })
                        .await;
                    let _ = events
                        .send(EngineEvent::PlanPresented {
                            summary,
                            nodes: items,
                            path: shared.plan_artifact_path(),
                        })
                        .await;
                }
            }
            SessionCmd::SetTodos {
                todos: new_todos,
                decisions: new_decisions,
            } => {
                // Nodes replace, decisions append: the model rewrites the
                // whole list every call, but "why we chose this" is a fact
                // that happened — a rewrite must not be able to erase one.
                if let Some((items, decisions)) = commit_plan(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    new_todos,
                    new_decisions,
                    shared.clock.now_ms(),
                )
                .await
                {
                    // After the durable append, never before: the artifact is a
                    // convenience view of the log, and a file that leads it would
                    // be a second source of truth for the plan.
                    shared.write_plan_artifact(&crate::plan_state::PlanState {
                        todos: items.clone(),
                        decisions,
                    });
                    let _ = events.send(EngineEvent::TodosChanged { items }).await;
                }
            }
            SessionCmd::SetGoal(condition) => {
                // The `SetTodos` append+emit shape. Clearing when no goal is
                // active is a silent no-op — no tombstone, no event.
                let clearing_nothing = condition.is_none() && goal.is_none();
                if !clearing_nothing {
                    // Resume/replace restarts the counters with the rest of it.
                    let now_ms = shared.clock.now_ms();
                    goal = condition.clone().map(|c| GoalState::new(c, now_ms));
                    let outcome = condition.is_none().then(|| "cleared".to_string());
                    let _ = shared
                        .append(
                            &mut log,
                            &mut pipeline,
                            &mut head,
                            EntryPayload::GoalSet {
                                condition: condition.clone(),
                                outcome,
                            },
                        )
                        .await;
                    let _ = events.send(EngineEvent::GoalChanged { condition }).await;
                }
            }
            SessionCmd::Remember { note, reply } => {
                // Refused here, before any ask, unless the dial says write.
                match shared.config.memory_files.as_ref().map(|f| f.mode) {
                    Some(crate::MemoryMode::ReadWrite) => {
                        crate::memory_confirm(
                            cmd_tx.clone(),
                            events.clone(),
                            shared.hooks.clone(),
                            shared.hook_mask(),
                            shared.notifications.clone(),
                            shared.config.ask_expiry,
                            note,
                            reply,
                        );
                    }
                    Some(_) | None => {
                        let _ = reply.send(Err("memory is read-only ([memory] mode)".into()));
                    }
                }
            }
            SessionCmd::MemoryAppend { note, reply } => {
                // The one writer. The confirm already happened (slash task or
                // tool gate); the dial is checked again because the tool path
                // reaches here directly.
                let files = match shared.config.memory_files.as_ref() {
                    Some(f) if f.mode == crate::MemoryMode::ReadWrite => f,
                    _ => {
                        let _ = reply.send(Err("memory is read-only ([memory] mode)".into()));
                        continue;
                    }
                };
                let date = hotl_context::civil_date_utc(shared.clock.now_ms());
                let (dir, project, line, day) = (
                    files.dir.clone(),
                    files.project.clone(),
                    note.clone(),
                    date.clone(),
                );
                let appended = tokio::task::spawn_blocking(move || {
                    hotl_context::memory::append(&dir, &project, &line, &day)
                        .map_err(|e| e.to_string())
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                match appended {
                    Ok(appended) => {
                        let path = appended.path.display().to_string();
                        let _ = shared
                            .append(
                                &mut log,
                                &mut pipeline,
                                &mut head,
                                EntryPayload::MemoryAppended {
                                    path: path.clone(),
                                    note: note.clone(),
                                    date: date.clone(),
                                },
                            )
                            .await;
                        let _ = events
                            .send(EngineEvent::MemoryChanged {
                                note,
                                date,
                                bytes: appended.bytes,
                                path,
                            })
                            .await;
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            SessionCmd::Propose { entries, reply } => {
                let committed = commit(&shared, &mut log, &mut head, &mut pipeline, entries).await;
                let _ = reply.send(committed);
            }
            SessionCmd::ProposePrepared {
                proposal,
                stage,
                mode,
                reply,
            } => {
                let result = commit_prepared(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    proposal,
                    mode,
                    stage,
                )
                .await;
                // `Sync` applies inline, so the boundary a held steer waits
                // for is *here*; `Pipelined` reaches it at the ack, in the
                // loop's FIFO arm above. A stale-epoch reject is not a
                // boundary at all — nothing was committed and the turn is
                // about to resend the SAME entries, so releasing here would
                // land the steer BEFORE the retried assistant blocks it was
                // held to avoid preceding (72a6f1b).
                if mode == crate::AckMode::Sync
                    && !matches!(result, crate::ProposeReply::StaleEpoch)
                {
                    released_notice |= release_steers(
                        &shared,
                        &mut log,
                        &mut head,
                        &mut pipeline,
                        &mut held_steers,
                        &mut plan_note,
                        Boundary::CommitSettled { stage },
                        &events,
                    )
                    .await;
                }
                let _ = reply.send(result);
            }
            SessionCmd::WriteBlob {
                tool_use_id,
                content,
                reply,
            } => {
                let result = match log.write_blob_acked(&tool_use_id, &content).await {
                    Ok(path) => Ok(path.display().to_string()),
                    Err(_) => Err(content), // hand the content back — never lose it
                };
                let _ = reply.send(result);
            }
            SessionCmd::TurnFinished {
                end,
                usage,
                mispredictions,
                tools_ran,
                unrecoverable,
            } => {
                // The turn is over, so nothing will answer an open batch now.
                // Close it, then let held steers land before a queued prompt
                // starts the next turn behind them.
                // A turn that died mid-sample must not strand its steers.
                close_open_batch(&shared, &mut log, &mut head, &mut pipeline).await;
                let notified = release_steers(
                    &shared,
                    &mut log,
                    &mut head,
                    &mut pipeline,
                    &mut held_steers,
                    &mut plan_note,
                    Boundary::TurnEnded,
                    &events,
                )
                .await;
                on_turn_finished(
                    TurnFinishedCtx {
                        shared: &shared,
                        steers_held: !held_steers.is_empty(),
                        log: &mut log,
                        head: &mut head,
                        pipeline: &mut pipeline,
                        queue: &mut queue,
                        running: &mut running,
                        carry_usage: &mut carry_usage,
                        carry_mispredictions: &mut carry_mispredictions,
                        compact_streak: &mut compact_streak,
                        goal: &mut goal,
                        title: &mut title,
                        pending_fold: &mut pending_fold,
                        pending_model: &mut pending_model,
                        cmd_tx: &cmd_tx,
                        events: &events,
                        current_turn: &current_turn,
                        inbox: &mut inbox,
                    },
                    end,
                    usage,
                    mispredictions,
                    tools_ran,
                    unrecoverable,
                )
                .await;
                // A notification released at turn end — or behind the sample
                // that ended the turn — has nobody to answer it: ask for a
                // continuation (D3). A turn that did answer it, or a queued
                // prompt that just started, makes it a no-op (the last item
                // is then not a user item); a closing session drops it.
                if notified || std::mem::take(&mut released_notice) {
                    if let Some(tx) = cmd_tx.upgrade() {
                        tokio::spawn(async move {
                            let _ = tx.send(SessionCmd::Continue).await;
                        });
                    }
                }
            }
            SessionCmd::BumpRulesEpoch => {
                shared.rules_epoch.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    // Jobs and children die with the session (0064 D5, 0072 D6), before the
    // hook sees the end.
    shared.jobs.jobs.kill_all();
    shared.children.stop_all();
    if let Some(writer) = shared.plan_writer.as_ref() {
        writer.settle(PLAN_SETTLE_LIMIT).await;
    }
    // SessionEnd (Finding 1 fix): AWAITED, not fire-and-forget — the command
    // channel closed (every `SessionHandle`/turn task dropped its sender), so
    // this actor is shutting down for good and nothing needs it responsive
    // any more. Blocking here (bounded by `call_session_end`'s own timeout)
    // is what actually guarantees the hook runs to completion: this task is
    // itself the one `SessionHandle::finish` awaits before the one-shot
    // CLI's `block_on` drops its runtime, so a detached spawn here would
    // just move the same race somewhere else.
    // §S1 HookRouter gate: a masked-off (or hook-less) session skips the
    // call (and its timeout registration) entirely.
    crate::hooks::hook_gate!(
        shared.hooks,
        shared.hook_mask(),
        crate::hooks::EventMask::SESSION_END,
        |hooks| {
            crate::hooks::call_session_end(hooks, crate::hooks::ACTOR_MAIN).await;
        },
        else {}
    );
}

/// The mutable session state `on_turn_finished` threads back into the loop.
struct TurnFinishedCtx<'a> {
    shared: &'a Arc<SharedDeps>,
    /// Whether steers are held for release right now — a gate clause of the
    /// fast admission path (0033 Task 10).
    steers_held: bool,
    log: &'a mut SessionLog,
    head: &'a mut Head,
    pipeline: &'a mut Pipeline,
    queue: &'a mut VecDeque<QueuedPrompt>,
    running: &'a mut bool,
    carry_usage: &'a mut TokenUsage,
    /// `carry_usage`'s twin for mispredictions (0050 T5).
    carry_mispredictions: &'a mut u32,
    compact_streak: &'a mut u32,
    goal: &'a mut Option<GoalState>,
    title: &'a mut TitleState,
    pending_fold: &'a mut Option<FoldRequest>,
    pending_model: &'a mut Option<crate::ModelSwitch>,
    cmd_tx: &'a mpsc::WeakSender<SessionCmd>,
    events: &'a mpsc::Sender<EngineEvent>,
    current_turn: &'a Arc<Mutex<crate::TurnSlot>>,
    inbox: &'a mut Inbox,
}

/// Whether a switch may be applied (0067): `Ok(false)` = it is already the
/// active model (nothing to do); `Err` = the projection would not fit the
/// new window (decision 4: refuse with the numbers, never 400 later).
fn admit_model_switch(
    shared: &SharedDeps,
    head: &Head,
    switch: &crate::ModelSwitch,
) -> Result<bool, String> {
    let active = shared.active();
    if switch.spec == active.spec {
        return Ok(false);
    }
    let window = switch.profile.context_window.max(1);
    let limit = (window as f64 * crate::turn::COMPACT_TRIGGER) as u64;
    if head.estimated > limit {
        return Err(format!(
            "context ~{} tok exceeds {}'s {} tok window (80% = {} tok) — fold first (/compact) \
             or pick a larger model",
            head.estimated, switch.spec, window, limit
        ));
    }
    Ok(true)
}

async fn land_parked_switch(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    pending: &mut Option<crate::ModelSwitch>,
    events: &mpsc::Sender<EngineEvent>,
) {
    let Some(switch) = pending.take() else {
        return;
    };
    match admit_model_switch(shared, head, &switch) {
        Ok(true) => apply_model_switch(shared, log, head, pipeline, switch, events).await,
        Ok(false) => {}
        Err(reason) => {
            let _ = events
                .send(EngineEvent::ModelSwitchSkipped { reason })
                .await;
        }
    }
}

/// Install the switch: swap the active model, then the durable `ModelSet`,
/// then the event — a reader of the log sees the entry before any item the
/// new model produced (0067 decision 9).
async fn apply_model_switch(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    switch: crate::ModelSwitch,
    events: &mpsc::Sender<EngineEvent>,
) {
    let current = shared.active();
    let dialect_changed = current.dialect_changed || switch.provider.is_some();
    let next = Arc::new(ActiveModel {
        spec: switch.spec.clone(),
        model: switch.model,
        provider: switch
            .provider
            .unwrap_or_else(|| Arc::clone(&current.provider)),
        profile: switch.profile,
        dialect_changed,
    });
    let context_window = next.profile.context_window;
    let unpriced = shared.unpriced_notice(&next.model);
    shared.set_active(Arc::clone(&next));
    let _ = shared
        .append(
            log,
            pipeline,
            head,
            EntryPayload::ModelSet {
                model: switch.spec.clone(),
            },
        )
        .await;
    let _ = events
        .send(EngineEvent::ModelChanged {
            model: switch.spec,
            previous: current.spec.clone(),
            context_tokens: head.estimated,
            context_window,
        })
        .await;
    if let Some(notice) = unpriced {
        let _ = events.send(notice).await;
    }
}

/// A human fold parked until the turn boundary (0066). Distinct from "nothing
/// pending" even with no focus.
struct FoldRequest {
    focus: Option<String>,
}

enum Held {
    Cmd(SessionCmd),
    Model(crate::ModelSwitch),
}

struct Inbox {
    rx: mpsc::Receiver<SessionCmd>,
    tx: mpsc::WeakSender<SessionCmd>,
    held: VecDeque<Held>,
    minted: u64,
}

impl Inbox {
    fn new(rx: mpsc::Receiver<SessionCmd>, tx: mpsc::WeakSender<SessionCmd>) -> Self {
        Self {
            rx,
            tx,
            held: VecDeque::new(),
            minted: 0,
        }
    }

    fn mint(&mut self) -> u64 {
        self.minted += 1;
        self.minted
    }

    async fn wait_for(
        &mut self,
        shared: &SharedDeps,
        head: &Head,
        cancel: &CancellationToken,
        mut task: tokio::task::JoinHandle<()>,
        mine: impl Fn(&SessionCmd) -> bool,
    ) -> Waited {
        let got = loop {
            let cmd = tokio::select! {
                biased;
                _ = cancel.cancelled() => break Waited::Stopped,
                cmd = self.rx.recv() => cmd,
                _ = &mut task => break Waited::Lost,
            };
            let Some(cmd) = cmd else {
                break Waited::Stopped;
            };
            if mine(&cmd) {
                break Waited::Mine(cmd);
            }
            let Some(cmd) = answer_read(shared, head, cmd) else {
                continue;
            };
            match cmd {
                SessionCmd::SetModel { switch, reply } => {
                    match admit_model_switch(shared, head, &switch) {
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                        Ok(false) => {
                            let _ = reply.send(Ok(true));
                        }
                        Ok(true) => {
                            self.held.push_back(Held::Model(switch));
                            let _ = reply.send(Ok(false));
                        }
                    }
                }
                cmd => self.held.push_back(Held::Cmd(cmd)),
            }
        };
        task.abort();
        got
    }
}

enum Waited {
    Mine(SessionCmd),
    Stopped,
    Lost,
}

fn answer_read(shared: &SharedDeps, head: &Head, cmd: SessionCmd) -> Option<SessionCmd> {
    match cmd {
        SessionCmd::Children { reply } => {
            let _ = reply.send(shared.children.list());
        }
        SessionCmd::Jobs { reply } => {
            let _ = reply.send(shared.jobs.jobs.list());
        }
        SessionCmd::MemoryEntries { reply } => {
            let files = shared.config.memory_files.clone();
            tokio::spawn(async move {
                let report = match files {
                    Some(f) => tokio::task::spawn_blocking(move || {
                        let path = f.dir.join(hotl_context::memory::MEMORY_FILE);
                        crate::MemoryReport {
                            mode: f.mode,
                            bytes: std::fs::metadata(&path).map_or(0, |m| m.len() as usize),
                            cap: hotl_context::memory::MEMORY_BUDGET_BYTES,
                            entries: hotl_context::memory::entries(&f.dir),
                            path,
                        }
                    })
                    .await
                    .ok(),
                    None => None,
                };
                let _ = reply.send(report);
            });
        }
        SessionCmd::ContextBreakdown { reply } => {
            // The one arm that reads and returns. No append, no publish,
            // no `.await` — that is what makes `/context` safe mid-turn.
            let snap = head.snapshot();
            let active = shared.active();
            let _ = reply.send(hotl_context::breakdown::breakdown(
                &shared.system,
                tool_tokens(&shared.registry, &active.profile.token_profile),
                &snap.durable,
                &snap.tail,
                active.profile.context_window,
                &active.profile.token_profile,
            ));
        }
        SessionCmd::FoldReady { .. } | SessionCmd::GoalVerdict { .. } => {}
        cmd => return Some(cmd),
    }
    None
}

/// What a fold produced (0066): whether the floor digest was used, what the
/// summarize cost, and the projection's estimate after the re-point.
pub(crate) struct Folded {
    degraded: bool,
    usage: TokenUsage,
    estimate: u64,
}

/// Run a human fold now: `Compacted` on success (the digest's spend joins
/// `carry_usage`, billed by the next `TurnDone`), `FoldSkipped` when there is
/// nothing to fold. No streak accounting — a fold with nothing between it
/// and the last one is the human's call.
#[allow(clippy::too_many_arguments)]
async fn fold_now(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    focus: Option<&str>,
    events: &mpsc::Sender<EngineEvent>,
    carry_usage: &mut TokenUsage,
    current_turn: &Arc<Mutex<crate::TurnSlot>>,
    inbox: &mut Inbox,
) {
    let cancel = install_turn_token(current_turn);
    let folded = compact(
        shared, log, head, pipeline, None, events, focus, &cancel, inbox,
    )
    .await;
    install_idle_token(current_turn);
    match folded {
        Ok(folded) => {
            *carry_usage += folded.usage;
            let _ = events
                .send(EngineEvent::Compacted {
                    degraded: folded.degraded,
                    focus: focus.map(str::to_owned),
                    usage: folded.usage,
                    estimate: folded.estimate,
                })
                .await;
        }
        Err(FoldError::Stopped(spent)) => {
            *carry_usage += spent;
            let _ = events
                .send(EngineEvent::FoldSkipped {
                    reason: FOLD_STOPPED.into(),
                })
                .await;
        }
        Err(FoldError::Failed(reason, spent)) => {
            *carry_usage += spent;
            let _ = events.send(EngineEvent::FoldSkipped { reason }).await;
        }
    }
}

/// Auto-title bookkeeping (0071 T4). `armed` is the config flag, cleared the
/// moment the one call is spawned; `renamed` records a `/rename` so the
/// title arm can yield to it.
struct TitleState {
    armed: bool,
    renamed: bool,
}

/// The first real prompt and the first assistant text after it, each capped
/// — what the titler reads. `None` until both exist.
fn title_material(items: &[Arc<Item>]) -> Option<String> {
    let mut prompt: Option<&str> = None;
    for item in items {
        match &**item {
            Item::User {
                text,
                synthetic: None,
                ..
            } if prompt.is_none() => prompt = Some(text),
            Item::Assistant { blocks, .. } if prompt.is_some() => {
                let answer = assistant_text(blocks);
                if answer.trim().is_empty() {
                    continue;
                }
                let cap = |s| hotl_types::text::clip_bytes(s, TITLE_EXCERPT_BYTES);
                return Some(format!(
                    "User:\n{}\n\nAssistant:\n{}",
                    cap(prompt.unwrap_or_default()),
                    cap(&answer)
                ));
            }
            _ => {}
        }
    }
    None
}

pub(crate) struct Rosters {
    all: Arc<[ToolDef]>,
    plan: Arc<[ToolDef]>,
    wrapup: Arc<[ToolDef]>,
}

impl Rosters {
    fn of(registry: &Registry) -> Self {
        Self {
            all: registry.without_plan_tools().defs().into(),
            plan: registry.without_edit_tools().defs().into(),
            wrapup: registry
                .filtered(|t| t.read_only() || t.name() == "report_result")
                .defs()
                .into(),
        }
    }
}

/// `/btw` (0071 T5): one sample over the turn's exact request plus the
/// question on the ephemeral tail. The durable prefix is byte-identical by
/// construction, so the whole history is cache-read priced. Detached: the
/// loop stays responsive, and the answer comes back as `AsideResult`.
fn spawn_aside(
    shared: &Arc<SharedDeps>,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    head: &Head,
    question: String,
) {
    let snapshot = head.snapshot();
    let mut tail: Vec<Arc<Item>> = (*snapshot.tail).clone();
    tail.push(Arc::new(Item::User {
        text: format!(
            "<aside>Side question from the operator. Answer briefly. This exchange is not \
             part of the task and will not be remembered.\n{question}</aside>"
        ),
        synthetic: None,
        images: Vec::new(),
    }));
    let request = SamplingRequest {
        // The session model, not the utility one: the point is the cached
        // prefix, and only the session model has it.
        model: shared.active().model.clone(),
        max_tokens: shared.active().profile.max_tokens,
        system: Arc::clone(&shared.system),
        items: Arc::clone(&snapshot.durable),
        ephemeral_tail: Arc::new(tail),
        tools: Arc::clone(shared.current_tool_defs()),
        thinking: false,
        effort: None,
        cache: if shared.config.cache_static {
            hotl_provider::CachePolicy::Static {
                prefix_ttl: shared.config.cache_ttl,
            }
        } else {
            hotl_provider::CachePolicy::Off
        },
        turn_context: None,
        cache_key: Some(Arc::clone(&shared.session_id)),
        output_format: None,
    };
    let shared = Arc::clone(shared);
    let cmd_tx = cmd_tx.clone();
    let events = events.clone();
    tokio::spawn(async move {
        let result = match tokio::time::timeout(
            ASIDE_BOUND,
            aside_sample(&shared, request, &events),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(format!(
                "the aside took longer than {}s and was dropped",
                ASIDE_BOUND.as_secs()
            )),
        };
        if let Some(tx) = cmd_tx.upgrade() {
            let _ = tx.send(SessionCmd::AsideResult { question, result }).await;
        }
    });
}

/// One aside sample. A `tool_use` stop is reported, never run — an aside has
/// no permission context.
async fn aside_sample(
    shared: &SharedDeps,
    request: SamplingRequest,
    events: &mpsc::Sender<EngineEvent>,
) -> Result<(String, TokenUsage), String> {
    let mut stream = shared.active().provider.stream(request);
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::Completed {
                stop,
                blocks,
                usage,
            }) => {
                let mut text = assistant_text(&blocks);
                if stop == hotl_types::StopReason::ToolUse {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(
                        "(the aside wanted to run a tool — asides can't; ask in the main prompt)",
                    );
                }
                return Ok((text, usage));
            }
            Ok(StreamEvent::Retrying {
                attempt,
                max,
                reason,
                delay_ms,
                status,
                request_id,
            }) => {
                let _ = events
                    .send(EngineEvent::Retrying {
                        attempt,
                        max,
                        reason,
                        delay_ms,
                        status,
                        request_id,
                        scope: crate::RetryScope::Aside,
                        discarded_partial: false,
                    })
                    .await;
            }
            Ok(_) => {}
            Err(e) => {
                crate::turn::drain_to_end(&mut stream).await;
                return Err(e.to_string());
            }
        }
    }
    Err("the aside's stream ended without an answer".into())
}

/// Spawn the one auto-title call after the first completed turn, detached
/// so the loop stays responsive; the answer comes back as `SetTitle`.
fn spawn_title(shared: &Arc<SharedDeps>, cmd_tx: &mpsc::WeakSender<SessionCmd>, head: &Head) {
    let Some(material) = title_material(&head.snapshot().durable) else {
        return;
    };
    let request = SamplingRequest {
        model: shared.housekeeping_model(),
        max_tokens: TITLE_MAX_TOKENS,
        system: TITLE_SYSTEM.into(),
        items: Arc::new(vec![Arc::new(Item::User {
            text: material,
            synthetic: None,
            images: Vec::new(),
        })]),
        ephemeral_tail: empty_tail(),
        tools: Vec::new().into(),
        thinking: false,
        effort: None,
        cache: hotl_provider::CachePolicy::Off,
        turn_context: None,
        cache_key: None,
        output_format: None,
    };
    let shared = Arc::clone(shared);
    let cmd_tx = cmd_tx.clone();
    tokio::spawn(async move {
        let (text, usage) = one_shot_text(&shared, request, None, crate::RetryScope::Title).await;
        let title = text
            .as_deref()
            .and_then(|t| t.lines().next())
            .and_then(hotl_types::normalize_session_name);
        if let Some(tx) = cmd_tx.upgrade() {
            let _ = tx.send(SessionCmd::SetTitle { title, usage }).await;
        }
    });
}

/// The active `/goal` (0034). In-memory only (the condition is separately
/// durable as `GoalSet`), so the turn counter resets to zero on resume —
/// per the docs, elapsed time and turns-taken restart with the process.
struct GoalState {
    condition: String,
    turns: u32,
    /// Consecutive not-yet verdicts with no tool executed. Zeroed by any
    /// turn that ran one, and by the stall itself — the pause is a rest, not
    /// a tombstone, so the next prompt starts from a full budget again.
    idle_turns: u32,
    /// When the goal was set (or restored), for the progress line's elapsed.
    started_ms: u64,
    /// Tokens spent since then, the evaluator's own calls included (0051 G4)
    /// — what the loop actually cost, not what the last turn cost.
    spent: TokenUsage,
}

impl GoalState {
    fn new(condition: String, now_ms: u64) -> Self {
        Self {
            condition,
            turns: 0,
            idle_turns: 0,
            started_ms: now_ms,
            spent: TokenUsage::default(),
        }
    }

    fn progress(&self, now_ms: u64) -> hotl_context::goal::GoalProgress {
        hotl_context::goal::GoalProgress {
            turns: self.turns,
            elapsed_secs: now_ms.saturating_sub(self.started_ms) / 1_000,
            input_tokens: self.spent.input_tokens
                + self.spent.cache_read_input_tokens
                + self.spent.cache_creation_input_tokens,
            output_tokens: self.spent.output_tokens,
        }
    }
}

/// A turn ended: either report it (and promote the queue) or, on a compaction
/// request, fold and respawn the continuation.
async fn on_turn_finished(
    ctx: TurnFinishedCtx<'_>,
    end: TurnEnd,
    mut usage: TokenUsage,
    mut mispredictions: u32,
    tools_ran: u32,
    unrecoverable: bool,
) {
    // Compaction's own dead end (the streak cap) is the third unrecoverable
    // class, and only `try_compact` knows it happened.
    let mut unrecoverable = unrecoverable;
    // What a rung of the context ladder parks for the final `TurnDone`: the
    // segment that ended, the summarizer, a clear's abandoned digest. Held
    // apart from `carry_usage` only long enough to bill the goal too — the
    // gate below sees `usage`, which the respawn resets (tracker 172).
    let mut folded = TokenUsage::default();
    let outcome = match end {
        TurnEnd::Outcome(outcome) => Some(outcome),
        TurnEnd::Compact { spec, cont } => {
            folded += usage;
            usage = TokenUsage::default();
            // The continuation carries its own running count in
            // `TurnContinuation`, so folding it here too would double it.
            mispredictions = 0;
            try_compact(
                ctx.shared,
                ctx.log,
                ctx.head,
                ctx.pipeline,
                ctx.compact_streak,
                spec,
                cont,
                ctx.cmd_tx,
                ctx.events,
                ctx.current_turn,
                &mut unrecoverable,
                &mut folded,
                ctx.pending_fold,
                ctx.inbox,
            )
            .await
        }
        TurnEnd::Clear {
            ids,
            cont,
            spec_usage,
        } => {
            folded += usage;
            // A digest the clear abandoned was still billed (0051 decision 6).
            folded += spec_usage;
            usage = TokenUsage::default();
            mispredictions = 0;
            try_clear(
                ctx.shared,
                ctx.log,
                ctx.head,
                ctx.pipeline,
                ids,
                cont,
                ctx.cmd_tx,
                ctx.events,
                ctx.current_turn,
            )
            .await
        }
    };
    *ctx.carry_usage += folded;
    // The goal's own total, not just the last segment's: a `/goal` loop whose
    // turns fold or clear was reporting a progress line and a verdict below
    // what it was billed (tracker 172). Counted once — the arms above zeroed
    // `usage`, which is all the gate adds.
    if let Some(state) = ctx.goal.as_mut() {
        state.spent += folded;
    }
    if let Some(mut outcome) = outcome {
        land_parked_switch(
            ctx.shared,
            ctx.log,
            ctx.head,
            ctx.pipeline,
            ctx.pending_model,
            ctx.events,
        )
        .await;
        *ctx.compact_streak = 0;
        // The owner has to act (0051 G6): tombstone, so resume never re-arms
        // the loop against a dead key. Before the Done gate deliberately —
        // an error outcome never reaches it, and leaving the goal armed here
        // is how a revoked credential burns a whole session's budget.
        if let (true, Outcome::Error { message }) = (unrecoverable, &outcome) {
            if let Some(state) = ctx.goal.take() {
                let _ = ctx
                    .shared
                    .append(
                        ctx.log,
                        ctx.pipeline,
                        ctx.head,
                        EntryPayload::GoalSet {
                            condition: None,
                            outcome: Some("error".into()),
                        },
                    )
                    .await;
                let _ = ctx
                    .events
                    .send(EngineEvent::GoalChanged { condition: None })
                    .await;
                let _ = ctx
                    .events
                    .send(EngineEvent::GoalVerdict {
                        verdict: GoalVerdictKind::Errored,
                        reason: message.clone(),
                        turns: state.turns,
                        usage: state.spent,
                        // An unrecoverable error is about the provider, not
                        // about the work: no validation has anything to say.
                        evidence: Vec::new(),
                    })
                    .await;
            }
        }
        // The goal gate (0034): between outcome resolution and `end_turn`,
        // exactly where the compaction respawn sits. Fires only on Done +
        // active goal + empty queue — a user-queued prompt outranks the
        // continuation (the goal re-evaluates after it), and a non-Done
        // outcome (interrupt, error) returns control with the goal intact.
        // D8 (0064): a running job of this session is work in flight; its
        // completion turn re-enters the gate.
        if matches!(outcome, Outcome::Done { .. })
            && ctx.queue.is_empty()
            && ctx.shared.jobs.jobs.running_attached() == 0
            && ctx.shared.children.running() == 0
        {
            if let Some(state) = ctx.goal.as_mut() {
                state.turns += 1;
                let turns = state.turns;
                // The turn's own tokens join the goal's running total before
                // the evaluator reads the progress line, so the number the
                // evaluator judges a token bound against is current.
                state.spent += usage;
                let now_ms = ctx.shared.clock.now_ms();
                let progress = state.progress(now_ms);
                let cancel = ctx
                    .current_turn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .token
                    .clone();
                let snapshot = Arc::clone(ctx.head.items());
                // What the harness itself observed (0056 T4/T5), read once:
                // the evidence the evaluator reads, the machine leaves that
                // may settle the condition outright, and the post-filter that
                // refuses a `met` the validations refute.
                let plan = ctx.head.plan_state();
                let (evidence, machine, prose) = {
                    let ledger = ctx
                        .shared
                        .command_ledger
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let evidence = hotl_context::goal::evidence_lines(
                        &plan.todos,
                        &ledger,
                        &hotl_tools::rules::argv,
                    );
                    let oracle = hotl_context::goal::Oracle {
                        ledger: &ledger,
                        cwd: &ctx.shared.cwd,
                        turns,
                        argv: &hotl_tools::rules::argv,
                    };
                    let partial = hotl_context::goal::evaluate_machine(
                        &hotl_context::goal::parse(&state.condition),
                        &oracle,
                    );
                    (evidence, partial.decided, partial.prose)
                };
                // A machine leaf that settled it needs no model at all — the
                // cheapest verdict there is, and the one a transcript cannot
                // argue with.
                let settled = match (machine, prose.is_empty()) {
                    (Some(false), _) => Some((
                        GoalVerdict::NotYetMet,
                        "a check in the condition is not satisfied".to_string(),
                    )),
                    (Some(true), true) => Some((
                        GoalVerdict::Met,
                        "every check in the condition is satisfied".to_string(),
                    )),
                    _ => None,
                };
                let mut stopped = false;
                let (verdict, eval_usage) = if let Some(v) = settled {
                    (Some(v), TokenUsage::default())
                } else {
                    // Only the prose remainder reaches the model.
                    let condition = if prose.is_empty() {
                        state.condition.clone()
                    } else {
                        prose.join(" and ")
                    };
                    // 0061 T18: a model-backed evaluation is a wait the human
                    // sits through with the turn already over.
                    let _ = ctx
                        .events
                        .send(EngineEvent::GoalEvaluating { turn: turns })
                        .await;
                    let id = ctx.inbox.mint();
                    let task = {
                        let shared = Arc::clone(ctx.shared);
                        let events = ctx.events.clone();
                        let evidence = evidence.clone();
                        let tx = ctx.inbox.tx.clone();
                        tokio::spawn(async move {
                            let verdict = tokio::time::timeout(
                                GOAL_EVAL_TIMEOUT,
                                evaluate_goal(
                                    &shared,
                                    &snapshot[..],
                                    &condition,
                                    progress,
                                    &evidence,
                                    &events,
                                ),
                            )
                            .await
                            .unwrap_or_default();
                            if let Some(tx) = tx.upgrade() {
                                let _ = tx.send(SessionCmd::GoalVerdict { id, verdict }).await;
                            }
                        })
                    };
                    let ready = ctx
                        .inbox
                        .wait_for(ctx.shared, ctx.head, &cancel, task, |cmd| {
                            matches!(cmd, SessionCmd::GoalVerdict { id: got, .. } if *got == id)
                        })
                        .await;
                    match ready {
                        Waited::Mine(SessionCmd::GoalVerdict { verdict, .. }) => verdict,
                        Waited::Lost => (None, TokenUsage::default()),
                        _ => {
                            stopped = true;
                            (None, TokenUsage::default())
                        }
                    }
                };
                // The post-filter (0056 T4): a `met` the harness's own
                // observations contradict is downgraded, naming the command.
                // A rubric asks the model to be honest; this does not ask.
                let verdict = match verdict {
                    Some((GoalVerdict::Met, reason)) => {
                        match evidence.iter().find(|e| !e.status.is_green()) {
                            Some(e) => Some((
                                GoalVerdict::NotYetMet,
                                format!(
                                    "`{}` has not run green this turn ({})",
                                    e.command, e.status
                                ),
                            )),
                            None => Some((GoalVerdict::Met, reason)),
                        }
                    }
                    other => other,
                };
                let evidence: Vec<String> = evidence.iter().map(ToString::to_string).collect();
                // Before every branch (0051 decision 6): met, impossible,
                // failed and stalled all report the evaluator's spend in the
                // final TurnDone, and not-yet accumulates it like a
                // compaction respawn.
                state.spent += eval_usage;
                *ctx.carry_usage += eval_usage;
                // Captured now: the met/impossible arm tombstones the goal
                // before it can report what the goal cost.
                let spent = state.spent;
                match verdict {
                    Some((GoalVerdict::NotYetMet, reason)) => {
                        let _ = ctx
                            .events
                            .send(EngineEvent::GoalVerdict {
                                verdict: GoalVerdictKind::NotYet,
                                reason: reason.clone(),
                                turns,
                                usage: spent,
                                evidence: evidence.clone(),
                            })
                            .await;
                        // A turn that only talked is idle (0051 decision 1);
                        // judged after the verdict, since a talk-only turn
                        // can legitimately be the one the evaluator calls met.
                        if tools_ran == 0 {
                            state.idle_turns += 1;
                        } else {
                            state.idle_turns = 0;
                        }
                        if state.idle_turns >= GOAL_STALL_TURNS {
                            // A pause, not a tombstone: the goal stays set and
                            // the next user prompt re-enters the gate with a
                            // full idle budget.
                            state.idle_turns = 0;
                            let _ = ctx
                                .events
                                .send(EngineEvent::GoalVerdict {
                                    verdict: GoalVerdictKind::Stalled,
                                    reason: format!(
                                        "no tool ran in the last {GOAL_STALL_TURNS} goal turns"
                                    ),
                                    turns,
                                    usage: spent,
                                    evidence: evidence.clone(),
                                })
                                .await;
                            // Falls through to `end_turn`: one TurnDone, as
                            // every other resolution.
                        } else if cancel.is_cancelled() {
                            outcome = Outcome::Cancelled;
                        } else {
                            // No `end_turn`, so no intermediate `TurnDone`:
                            // that one suppression keeps every surface in
                            // "turn running" (TUI phase machine, ACP's parked
                            // reply, headless run_until_idle), and the usage
                            // folds into carry like a compaction respawn so
                            // the single final TurnDone reports cumulative
                            // spend.
                            *ctx.carry_usage += usage;
                            *ctx.carry_mispredictions += mispredictions;
                            let guidance = hotl_context::goal::guidance_text(
                                &reason,
                                &state.condition,
                                state.progress(now_ms),
                            );
                            *ctx.running = start_turn(
                                ctx.shared,
                                ctx.log,
                                ctx.head,
                                ctx.pipeline,
                                QueuedPrompt {
                                    text: guidance,
                                    images: Vec::new(),
                                    synthetic: Some(SyntheticReason::GoalGuidance),
                                    output_format: None,
                                    tags: Vec::new(),
                                    epoch: 0,
                                },
                                ctx.cmd_tx,
                                ctx.events,
                                ctx.current_turn,
                                ctx.steers_held,
                                false,
                            )
                            .await;
                            return;
                        }
                    }
                    Some((v @ (GoalVerdict::Met | GoalVerdict::Impossible), reason)) => {
                        let (kind, word) = if v == GoalVerdict::Met {
                            (GoalVerdictKind::Met, "achieved")
                        } else {
                            (GoalVerdictKind::Impossible, "impossible")
                        };
                        // The tombstone: resume must never restore this goal.
                        *ctx.goal = None;
                        let _ = ctx
                            .shared
                            .append(
                                ctx.log,
                                ctx.pipeline,
                                ctx.head,
                                EntryPayload::GoalSet {
                                    condition: None,
                                    outcome: Some(word.into()),
                                },
                            )
                            .await;
                        let _ = ctx
                            .events
                            .send(EngineEvent::GoalChanged { condition: None })
                            .await;
                        let _ = ctx
                            .events
                            .send(EngineEvent::GoalVerdict {
                                verdict: kind,
                                reason,
                                turns,
                                usage: spent,
                                evidence: evidence.clone(),
                            })
                            .await;
                    }
                    None if stopped => outcome = Outcome::Cancelled,
                    None => {
                        // Fail open: keep the goal, end the turn — never
                        // trap the user in a loop on a broken evaluator.
                        let _ = ctx
                            .events
                            .send(EngineEvent::GoalVerdict {
                                verdict: GoalVerdictKind::EvalFailed,
                                reason: "goal evaluation returned no verdict".into(),
                                turns,
                                usage: spent,
                                evidence: evidence.clone(),
                            })
                            .await;
                    }
                }
            }
        }
        // The first completed turn titles the session (0071 T4): once, never
        // after an error or a cancel, and only while nothing has named it.
        if ctx.title.armed
            && !ctx.title.renamed
            && !matches!(outcome, Outcome::Error { .. } | Outcome::Cancelled)
        {
            ctx.title.armed = false;
            spawn_title(ctx.shared, ctx.cmd_tx, ctx.head);
        }
        let mut total = usage;
        total += std::mem::take(ctx.carry_usage);
        let total_mispredictions = mispredictions + std::mem::take(ctx.carry_mispredictions);
        *ctx.running = end_turn(
            ctx.shared,
            ctx.log,
            ctx.head,
            ctx.pipeline,
            ctx.queue,
            outcome,
            total,
            total_mispredictions,
            ctx.cmd_tx,
            ctx.events,
            ctx.current_turn,
            ctx.steers_held,
            ctx.pending_fold,
            ctx.carry_usage,
            ctx.inbox,
        )
        .await;
    }
}

/// One compaction attempt on behalf of a turn that hit the threshold: fold,
/// announce, respawn the continuation. `Some(outcome)` means compaction can't
/// proceed (streak cap, nothing to fold, sealed log) and the turn ends.
#[allow(clippy::too_many_arguments)]
async fn try_compact(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    compact_streak: &mut u32,
    spec: Option<crate::SpecDigest>,
    cont: Box<crate::TurnContinuation>,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    current_turn: &Arc<Mutex<crate::TurnSlot>>,
    // Set when the streak cap is what ended the turn: no retry, fallback or
    // further fold can make room, so the goal gate must tombstone (0051 G6).
    unrecoverable: &mut bool,
    // The fold's own summarize is spend the turn pays for, so it joins the
    // ending segment's on the way to carry and to the goal (0051 decision 6).
    folded: &mut TokenUsage,
    // A human fold that was waiting for this boundary (0066): one fold, not
    // two. A focused one drops the speculative digest, which never saw it.
    pending_fold: &mut Option<FoldRequest>,
    inbox: &mut Inbox,
) -> Option<Outcome> {
    let focus = pending_fold.take().and_then(|r| r.focus);
    let spec_usage = spec.as_ref().map(|s| s.usage).unwrap_or_default();
    *folded += spec_usage;
    let spec = if focus.is_none() { spec } else { None };
    // INVARIANT: the streak counts folds with no intervening completed sample
    // — a long, productive turn folds as often as it needs to, and only a
    // fold-the-digest spiral (no progress between folds) trips the cap.
    // Enforced by `three_folds_with_progress_do_not_exhaust_the_streak`.
    if cont.counters.samples_since_compact > 0 {
        *compact_streak = 0;
    }
    *compact_streak += 1;
    // The token interrupt() cancels right now belongs to the turn that just
    // ended with `Compact`. Honor it through the whole compaction window —
    // race the inline summarize against it, and hand the *same* token to the
    // continuation — so an interrupt anywhere in the window ends the logical
    // turn instead of being silently swallowed.
    let cancel = current_turn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .token
        .clone();
    let compacted = if *compact_streak > MAX_COMPACT_STREAK {
        *unrecoverable = true;
        Err("context window exhausted — compaction can no longer make room".into())
    } else if cancel.is_cancelled() {
        return Some(Outcome::Cancelled);
    } else {
        compact(
            shared,
            log,
            head,
            pipeline,
            spec,
            events,
            focus.as_deref(),
            &cancel,
            inbox,
        )
        .await
    };
    match compacted {
        Ok(f) => {
            *folded += f.usage;
            let mut usage = f.usage;
            usage += spec_usage;
            let _ = events
                .send(EngineEvent::Compacted {
                    degraded: f.degraded,
                    focus,
                    usage,
                    estimate: f.estimate,
                })
                .await;
            if cancel.is_cancelled() {
                return Some(Outcome::Cancelled);
            }
            respawn_turn(shared, cmd_tx, events, cancel, *cont, None);
            None // still running: same logical turn continues
        }
        Err(FoldError::Stopped(spent)) => {
            *folded += spent;
            Some(Outcome::Cancelled)
        }
        Err(FoldError::Failed(message, spent)) => {
            *folded += spent;
            Some(Outcome::Error { message })
        }
    }
}

/// The ladder's cheap rung (0057): commit one `Cleared` entry, re-point the
/// projection to the stubs, and respawn the continuation. No streak cap —
/// unlike a fold this spends no model call and, being once per prompt
/// (`TurnContinuation::cleared`), it cannot spiral.
#[allow(clippy::too_many_arguments)]
async fn try_clear(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    ids: Vec<String>,
    cont: Box<crate::TurnContinuation>,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    current_turn: &Arc<Mutex<crate::TurnSlot>>,
) -> Option<Outcome> {
    let cancel = current_turn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .token
        .clone();
    // Drain before reading `items`, exactly as `compact` does: a rewrite
    // planned against the pre-drain projection would miss entries the drain
    // landed.
    pipeline.drain(head, Resolution::Abort).await;
    if !shared
        .append(
            log,
            pipeline,
            head,
            EntryPayload::Cleared { ids: ids.clone() },
        )
        .await
    {
        return Some(Outcome::Error {
            message: "session log is sealed".into(),
        });
    }
    let mut items = head.items().as_ref().clone();
    let count = hotl_types::clear_results(&mut items, &ids);
    head.repoint(items);
    let _ = events.send(EngineEvent::Cleared { count }).await;
    if cancel.is_cancelled() {
        return Some(Outcome::Cancelled);
    }
    respawn_turn(shared, cmd_tx, events, cancel, *cont, None);
    None // still running: same logical turn continues
}

/// Annotate + report a finished turn, then promote the next queued prompt.
/// Returns whether a turn is (still) running.
#[allow(clippy::too_many_arguments)]
async fn end_turn(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    queue: &mut VecDeque<QueuedPrompt>,
    outcome: Outcome,
    usage: TokenUsage,
    mispredictions: u32,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    current_turn: &Arc<Mutex<crate::TurnSlot>>,
    steers_held: bool,
    pending_fold: &mut Option<FoldRequest>,
    carry_usage: &mut TokenUsage,
    inbox: &mut Inbox,
) -> bool {
    annotate(shared, log, head, pipeline, &outcome).await;
    // Notification: the turn completed — fire-and-forget, computed before
    // `outcome` moves into the event below. §S1 HookRouter gate: masked-off
    // (or hook-less) skips even the `outcome_detail` computation.
    crate::hooks::hook_gate!(
        shared.hooks,
        shared.hook_mask(),
        crate::hooks::EventMask::NOTIFICATION,
        |hooks| {
            crate::hooks::notify(
                hooks,
                &shared.notifications,
                crate::hooks::NotificationKind::Done,
                outcome_detail(&outcome),
            );
        },
        else {}
    );
    install_idle_token(current_turn);
    let _ = events
        .send(EngineEvent::TurnDone {
            outcome,
            usage,
            mispredictions,
        })
        .await;
    // The turn boundary (0066 decision 3): after `TurnDone`, before the next
    // queued prompt — `turn_done → compacting → compacted → next prompt`.
    if let Some(req) = pending_fold.take() {
        fold_now(
            shared,
            log,
            head,
            pipeline,
            req.focus.as_deref(),
            events,
            carry_usage,
            current_turn,
            inbox,
        )
        .await;
    }
    let next = queue
        .iter()
        .position(|q| q.tags.is_empty() || !shared.cancels.holds(q.epoch))
        .and_then(|i| queue.remove(i));
    match next {
        Some(next) => {
            start_turn(
                shared,
                log,
                head,
                pipeline,
                next,
                cmd_tx,
                events,
                current_turn,
                steers_held,
                true,
            )
            .await
        }
        None => {
            // Notification: nothing queued behind it — the session goes
            // idle awaiting the next prompt.
            crate::hooks::hook_gate!(
                shared.hooks,
                shared.hook_mask(),
                crate::hooks::EventMask::NOTIFICATION,
                |hooks| {
                    crate::hooks::notify(
                        hooks,
                        &shared.notifications,
                        crate::hooks::NotificationKind::Idle,
                        "awaiting a prompt",
                    );
                },
                else {}
            );
            false
        }
    }
}

/// A short human-readable rendering of an outcome for `Notification` hooks
/// (a `hotl watch`/desktop consumer, not a protocol payload — free-form text
/// is fine).
fn outcome_detail(outcome: &Outcome) -> String {
    crate::outcome_sentence(outcome)
}

/// Append `text` to `dst`, keeping the *head* and disclosing any truncation
/// in-band. Dropping a user's words silently is worse than telling the model
/// some were dropped, and an unbounded buffer is worse than both.
/// INVARIANT: neither the prompt queue nor the held-steer buffer grows without
/// bound. Enforced by `folding_bounds_the_buffer_and_discloses_the_truncation`.
///
/// Callers (`push_or_fold_steer`, `admit_prompt`'s queue-full arm) append
/// their own image-drop note onto `text`'s tail before calling in. A fold
/// triggered by the *text* cap can then truncate that note away along with
/// the rest of the tail — FOLD_MARK still discloses that something was
/// dropped, just not what. The image-only-full case (text under cap, only
/// images over) keeps the note intact. Correct trade, not a bug.
fn fold_into(dst: &mut String, text: &str, max_bytes: usize) {
    if dst.ends_with(FOLD_MARK) {
        dst.truncate(dst.len() - FOLD_MARK.len());
    }
    if !dst.is_empty() {
        dst.push_str("\n\n");
    }
    dst.push_str(text);
    if dst.len() > max_bytes {
        let end = hotl_types::text::clip_bytes(dst, max_bytes).len();
        dst.truncate(end);
        dst.push_str(FOLD_MARK);
    }
}

/// Append what fits of `src` to `dst` under `max_bytes` of base64, returning
/// how many images were dropped. Dropping is disclosed in-band by the caller,
/// the same bargain `fold_into` makes for text.
fn fold_images(
    dst: &mut Vec<hotl_types::UserImage>,
    src: Vec<hotl_types::UserImage>,
    max_bytes: usize,
) -> usize {
    let mut total: usize = dst.iter().map(|i| i.data.len()).sum();
    let mut dropped = 0;
    for img in src {
        if total + img.data.len() > max_bytes {
            dropped += 1;
            continue;
        }
        total += img.data.len();
        dst.push(img);
    }
    dropped
}

/// Whether the projection is mid-batch: it ends on an assistant turn whose
/// tool calls have no results yet. Both APIs require those results to be the
/// very next message, so nothing else may be appended in this window.
fn awaiting_tool_results<I: std::borrow::Borrow<Item>>(items: &[I]) -> bool {
    matches!(
        items.last().map(std::borrow::Borrow::borrow),
        Some(Item::Assistant { blocks, .. }) if !hotl_types::assistant_tool_uses(blocks).is_empty()
    )
}

/// Durable admission on arrival; projection advances only after the append
/// (commit-protocol §durability). Linear-log M1 records the steer as a
/// tagged user item; the `steer_admission` entry kind arrives with M3b's tree.
///
/// Steering mid-batch is the normal case — the human reacts while a tool runs
/// — and that is precisely the window where appending would strand the batch's
/// results away from the calls they answer. Such a steer is held instead and
/// released once the results land. The model sees it at the same moment either
/// way: the next sample happens after the batch closes.
///
/// `running` is the same hold one step earlier, and one step wider: a steer
/// that arrives while a request is in flight would otherwise commit *ahead*
/// of the assistant item that request is about to produce. A live turn is
/// always either mid-sample or mid-batch, so holding for its whole life
/// costs nothing — [`release_steers`] runs at every boundary the actor
/// creates, which is where the steer would have landed anyway.
/// INVARIANT: a steer never precedes an assistant item that could not have seen
/// it. Enforced by `a_mid_stream_steer_commits_after_the_reply_it_did_not_see`
/// and `a_steer_inside_the_boundary_group_lands_after_the_assistant_item`.
#[allow(clippy::too_many_arguments)]
async fn admit_steer(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    held: &mut Vec<HeldSteer>,
    running: bool,
    steer: HeldSteer,
    events: &mpsc::Sender<EngineEvent>,
) {
    if running || awaiting_tool_results(head.items()) {
        // Past either byte cap — text or images — fold into the last held
        // steer rather than grow without bound; it all commits at release.
        push_or_fold_steer(held, steer);
        return;
    }
    if !append_steer(shared, log, head, pipeline, steer).await {
        let _ = events
            .send(EngineEvent::Notice {
                message: STEER_NOT_SAVED.into(),
            })
            .await;
    }
}

/// Push a steer onto the held buffer, or fold it into the last entry of its kind once
/// either cap is reached. Sync and self-contained so the bound is unit-testable
/// without a session behind it.
fn push_or_fold_steer(held: &mut Vec<HeldSteer>, steer: HeldSteer) {
    let text_total: usize = held.iter().map(|s| s.text.len()).sum();
    let image_total: usize = held
        .iter()
        .flat_map(|s| s.images.iter())
        .map(|i| i.data.len())
        .sum();
    let incoming: usize = steer.images.iter().map(|i| i.data.len()).sum();
    let full = text_total >= HELD_BYTES_MAX || image_total + incoming > HELD_IMAGE_B64_MAX;
    let is_note = steer.synthetic == SyntheticReason::ShellCommand;
    let same_kind = held
        .iter_mut()
        .rev()
        .find(|s| s.key.is_none() && (s.synthetic == SyntheticReason::ShellCommand) == is_note);
    match same_kind {
        Some(last) if full => {
            // Images first, disclosure on the INCOMING text, one fold_into
            // call — keeps FOLD_MARK the literal tail so it never stacks.
            let dropped = fold_images(&mut last.images, steer.images, HELD_IMAGE_B64_MAX);
            let mut text = steer.text;
            if dropped > 0 {
                text.push_str(&format!(
                    "\n[{dropped} image(s) not attached: steer buffer full]"
                ));
            }
            fold_into(&mut last.text, &text, HELD_BYTES_MAX);
        }
        _ => held.push(steer),
    }
}

/// A steer waiting for a between-samples boundary, with the images its
/// committed `Item::User` will carry. A harness notification (0064) rides the
/// same hold with its own reason.
struct HeldSteer {
    text: String,
    images: Vec<hotl_types::UserImage>,
    synthetic: SyntheticReason,
    /// A child's result (0072): `Unnotify` withdraws it by this while held.
    key: Option<String>,
}

async fn append_steer(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    steer: HeldSteer,
) -> bool {
    // The other half of the held-steer rule, as a structural guard: a steer
    // that split a tool batch would strand the results from the calls they
    // answer, and every API rejects that history outright.
    debug_assert!(
        !awaiting_tool_results(head.items()),
        "a steer must never land while a tool batch is open"
    );
    shared
        .append(
            log,
            pipeline,
            head,
            EntryPayload::Item {
                item: Item::User {
                    text: steer.text,
                    synthetic: Some(steer.synthetic),
                    images: steer.images,
                },
            },
        )
        .await
}

const STEER_NOT_SAVED: &str = "your message was not saved: the session log is sealed";

/// Append the steers that were waiting on a sample or a batch, oldest first,
/// once the reply has landed and the pairing is closed.
///
/// `at` carries the two halves of the held-steer rule's proof, and both are
/// checked here rather than argued in a comment:
///
/// - **mid-sample** — [`Boundary::is_between_samples`]: the commit that
///   created this boundary closed its sample, so the model's reply is
///   already durable. Assert-only, because no site can violate it today; it
///   is aimed squarely at §Commit granularity's intra-sample `BlockEnd`
///   pipelining, which would otherwise reintroduce 72a6f1b silently.
/// - **mid-batch** — `awaiting_tool_results`: a steer that split an open
///   tool batch would strand the results from the calls they answer.
///
/// Returns whether anything but a shell note was released — at turn end that
/// is what earns a `Continue` (0064 D3).
#[allow(clippy::too_many_arguments)]
async fn release_steers(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    held: &mut Vec<HeldSteer>,
    plan: &mut PlanNote,
    at: Boundary,
    events: &mpsc::Sender<EngineEvent>,
) -> bool {
    debug_assert!(
        at.is_between_samples(),
        "a held steer may only land between samples: releasing behind an in-sample \
         commit would put it ahead of the assistant item the model is still \
         producing — the inversion 72a6f1b fixed ({at:?})"
    );
    if awaiting_tool_results(head.items()) {
        return false;
    }
    if let Some(on) = plan.take() {
        shared.append(log, pipeline, head, plan_reminder(on)).await;
    }
    if held.is_empty() {
        return false;
    }
    let earns_turn = held
        .iter()
        .any(|s| s.synthetic != SyntheticReason::ShellCommand);
    let steers = std::mem::take(held);
    let total = steers.len();
    for (saved, steer) in steers.into_iter().enumerate() {
        if !append_steer(shared, log, head, pipeline, steer).await {
            let lost = total - saved;
            let message = if lost == 1 {
                STEER_NOT_SAVED.to_string()
            } else {
                format!("{lost} messages were not saved: the session log is sealed")
            };
            let _ = events.send(EngineEvent::Notice { message }).await;
            return false;
        }
    }
    earns_turn
}

#[allow(clippy::too_many_arguments)]
async fn commit_plan(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    todos: Vec<Todo>,
    new_decisions: Vec<hotl_types::Decision>,
    now_ms: u64,
) -> Option<(Vec<Todo>, Vec<hotl_types::Decision>)> {
    pipeline.drain(head, Resolution::Ack).await;
    let previous = head.plan_snapshot();
    head.set_todos(todos);
    head.append_decisions(new_decisions, now_ms);
    let items = (**head.todos()).clone();
    let decisions = (**head.decisions()).clone();
    if shared
        .append(
            log,
            pipeline,
            head,
            EntryPayload::Todos {
                items: items.clone(),
                decisions: decisions.clone(),
            },
        )
        .await
    {
        Some((items, decisions))
    } else {
        head.restore_plan(previous);
        head.publish();
        None
    }
}

struct PlanNote {
    told: bool,
    pending: Option<bool>,
}

impl PlanNote {
    fn new(told: bool) -> Self {
        Self {
            told,
            pending: None,
        }
    }

    fn set(&mut self, plan: bool) {
        self.pending = (plan != self.told).then_some(plan);
    }

    fn take(&mut self) -> Option<bool> {
        let on = self.pending.take()?;
        self.told = on;
        Some(on)
    }
}

fn plan_reminder(on: bool) -> EntryPayload {
    let body = if on {
        hotl_context::PLAN_ON_REMINDER
    } else {
        hotl_context::PLAN_OFF_REMINDER
    };
    EntryPayload::Item {
        item: Item::User {
            text: format!("<system-reminder>{body}</system-reminder>"),
            synthetic: Some(SyntheticReason::SystemReminder),
            images: Vec::new(),
        },
    }
}

/// The error results a batch nothing will ever answer gets, so the request
/// built from it is well-formed. Empty when the blocks hold no tool_use.
fn unanswered_results(blocks: &[serde_json::Value]) -> Vec<hotl_types::ToolResultItem> {
    hotl_types::assistant_tool_uses(blocks)
        .iter()
        .map(|tu| hotl_types::ToolResultItem {
            tool_use_id: tu.id.clone(),
            content: "Not executed (the turn ended first).".into(),
            is_error: true,
        })
        .collect()
}

/// Answer a batch nothing will answer any more. A turn that dies before it can
/// report leaves calls hanging; the next request would be rejected for the
/// missing results, so the protocol gets completed here instead.
async fn close_open_batch(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
) {
    let Some(Item::Assistant { blocks, .. }) = head.items().last().map(Arc::as_ref) else {
        return;
    };
    let results = unanswered_results(blocks);
    if results.is_empty() {
        return;
    }
    let payload = EntryPayload::Item {
        item: Item::ToolResults { results },
    };
    shared.append(log, pipeline, head, payload).await;
}

/// Restore tool_use/tool_result adjacency in history written before steers
/// were held. Items that landed in the gap move to just after the results
/// they interrupted — the order the model would have seen anyway, since the
/// gap only ever opened while a batch was still running. Nothing is dropped.
pub(crate) fn pair_tool_results(items: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    // Items pulled out of an open batch, waiting to go back in behind it.
    let mut stranded: Vec<Item> = Vec::new();
    for item in items {
        if !awaiting_tool_results(&out) && stranded.is_empty() {
            out.push(item);
            continue;
        }
        match item {
            Item::ToolResults { .. } => {
                out.push(item);
                out.append(&mut stranded);
            }
            // Another assistant turn means no results were ever coming; the
            // gap was not an open batch, so leave the order as it was found.
            Item::Assistant { .. } => {
                out.append(&mut stranded);
                out.push(item);
            }
            _ => stranded.push(item),
        }
    }
    out.append(&mut stranded);
    out
}

/// Answer every unanswered assistant tool_use, not just the tail: a later
/// prompt can shove a crash-orphaned call into mid-history. Runs after
/// `pair_tool_results`, so real results are already adjacent. In-memory only
/// (an append-only log has no mid-history edit) — re-runs each resume, no-ops
/// on an answered history.
pub(crate) fn close_dangling_batches(items: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::with_capacity(items.len() + 1);
    let mut it = items.into_iter().peekable();
    while let Some(item) = it.next() {
        if let Item::Assistant { blocks, .. } = &item {
            let results = unanswered_results(blocks);
            if !results.is_empty() && !matches!(it.peek(), Some(Item::ToolResults { .. })) {
                out.push(item);
                out.push(Item::ToolResults { results });
                continue;
            }
        }
        out.push(item);
    }
    out
}

/// Commit a proposal: append each entry durably, then project it.
async fn commit(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    entries: Vec<EntryPayload>,
) -> bool {
    for payload in entries {
        if !shared.append(log, pipeline, head, payload).await {
            return false;
        }
    }
    true
}

/// Commit a proposal of already-prepared entries (commit-protocol.md
/// §Proposal payloads): no serialization, no masking here — see `commit`
/// above for the actor-built-entries twin this mirrors. The rules-epoch
/// guard is checked once, for the whole batch, before anything is
/// appended: every entry in one turn-task proposal is built from one
/// `rules_epoch` reading (`crate::turn::Turn::propose`), so a mixed batch
/// would itself be a bug upstream, not something to partially commit around.
async fn commit_prepared(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    proposal: crate::EntryProposal,
    mode: crate::AckMode,
    stage: crate::SampleStage,
) -> crate::ProposeReply {
    let current_epoch = shared.rules_epoch();
    // "Predates" (commit-protocol.md §Proposal payloads), not merely
    // "differs": epoch only ever advances, and the actor is its sole owner,
    // so a proposal can never legitimately carry an epoch newer than the
    // actor's own — but an equal-or-newer stamp is never rejected either,
    // matching the spec's literal wording rather than a stricter `!=`.
    if proposal
        .entries()
        .iter()
        .any(|e| e.payload().rules_epoch() < current_epoch)
    {
        return crate::ProposeReply::StaleEpoch;
    }
    if proposal.is_empty() {
        return crate::ProposeReply::Committed;
    }
    match mode {
        // The pre-revision path, entry at a time. It is the arm the
        // revision's own counter assertions are measured against ("the same
        // session driven through `Sync` and `Pipelined` modes produces the
        // same normalized transcript", and the `Completed` boundary's 2→1
        // fsync), so it deliberately does NOT collapse a group into one
        // writer message — that collapse is exactly what is being measured.
        crate::AckMode::Sync => {
            // This proposal's acks sit behind everything already forwarded,
            // so those have to land (and project) first.
            pipeline.drain(head, Resolution::Ack).await;
            for entry in into_entries(proposal) {
                let (payload, item) = entry.into_parts();
                let seq = pipeline.next_seq();
                if !shared.append_prepared(log, payload).await {
                    return crate::ProposeReply::Sealed;
                }
                if let Some(item) = item {
                    head.apply(item);
                }
                if let Some(id) = log.last_id() {
                    head.advance(id.to_string(), seq);
                }
                head.publish();
            }
            crate::ProposeReply::Committed
        }
        // Validate → mint → assign seq → forward → answer, with no await in
        // between (commit-protocol.md §Durability ordering: `Pipelined`
        // splits step 5). One ticket per proposal, bearing the last entry's
        // id and seq.
        crate::AckMode::Pipelined => match proposal {
            crate::EntryProposal::Single(entry) => {
                let (payload, item) = entry.into_parts();
                let seq = pipeline.next_seq();
                match shared.forward_prepared(log, payload) {
                    Ok(forwarded) => crate::ProposeReply::Ticket(push_pending(
                        pipeline,
                        forwarded,
                        item.into_iter().collect(),
                        seq,
                        stage,
                    )),
                    // Sealed before the entry was even minted. Anything
                    // already forwarded is canon and still lands; the turn
                    // learns the log is gone from this reply.
                    Err(_) => crate::ProposeReply::Sealed,
                }
            }
            // One causal event: one writer message, one `sync_data`, one
            // ack, one ticket (commit-protocol.md §Causal groups). `seq` is
            // assigned per entry in group order, so the run stays contiguous
            // and `seq` order still equals disk order; the ticket bears the
            // last one, which is the epoch the head reaches when the group
            // is applied.
            crate::EntryProposal::Group(entries) => {
                let mut payloads = Vec::with_capacity(entries.len());
                let mut items = Vec::with_capacity(entries.len());
                let mut seq = 0;
                for entry in entries {
                    let (payload, item) = entry.into_parts();
                    seq = pipeline.next_seq();
                    payloads.push(payload);
                    items.extend(item);
                }
                match shared.forward_group(log, payloads) {
                    Ok(forwarded) => crate::ProposeReply::Ticket(push_pending(
                        pipeline, forwarded, items, seq, stage,
                    )),
                    Err(_) => crate::ProposeReply::Sealed,
                }
            }
        },
    }
}

/// Consume a proposal into its entries — the `Sync` arm's shared tail, which
/// treats both shapes identically (see that arm's comment).
fn into_entries(proposal: crate::EntryProposal) -> Vec<crate::PreparedEntry> {
    match proposal {
        crate::EntryProposal::Single(entry) => vec![entry],
        crate::EntryProposal::Group(entries) => entries,
    }
}

/// Record one forwarded unit in the actor's FIFO and mint its ticket.
fn push_pending(
    pipeline: &mut Pipeline,
    forwarded: hotl_store::Forwarded,
    items: Vec<Arc<Item>>,
    seq: u64,
    stage: crate::SampleStage,
) -> crate::CommitTicket {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let ticket = crate::CommitTicket {
        id: forwarded.id.clone(),
        seq,
        ack: rx,
    };
    pipeline.fifo.push_back(PendingAck {
        ack: forwarded.ack,
        items,
        id: forwarded.id,
        seq,
        stage,
        ticket: Some(tx),
    });
    ticket
}

/// Non-Done outcomes leave a durable annotation in the log.
async fn annotate(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    outcome: &Outcome,
) {
    let reason = match outcome {
        Outcome::Cancelled => Some("user interrupt".to_string()),
        Outcome::TurnLimit => Some(format!("max_turns ({}) reached", shared.config.max_turns)),
        Outcome::DoomLoop { pattern } => Some(format!("doom loop: {pattern}")),
        Outcome::ToolFailureBudget { tool } => Some(format!("tool failure budget: {tool}")),
        Outcome::DenialSpiral { consecutive, total } => Some(format!(
            "denial spiral: {consecutive} in a row, {total} total"
        )),
        Outcome::Budget { kind, used, cap } => Some(crate::budget_refusal(kind, *used, *cap)),
        Outcome::Error { message } => Some(format!("error: {message}")),
        Outcome::Done { .. } | Outcome::Refused => None,
    };
    if let Some(reason) = reason {
        shared
            .append(log, pipeline, head, EntryPayload::Cancelled { reason })
            .await;
    }
}

/// Compact the projection (M2): fold `[prefix..kept_from)` into a typed
/// digest via the fast model, floor to a placeholder if summarize fails, and
/// re-point the projection with an appended `compaction` entry — the log
/// keeps everything.
#[allow(clippy::too_many_arguments)]
async fn compact(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    spec: Option<crate::SpecDigest>,
    events: &mpsc::Sender<EngineEvent>,
    focus: Option<&str>,
    cancel: &CancellationToken,
    inbox: &mut Inbox,
) -> Result<Folded, FoldError> {
    // Drain-before-BUILD-and-mint (commit-protocol.md §conflict table, the
    // Abort arm's steps 3→5). Both halves are load-bearing and fail
    // differently: minting after the drain keeps the fold chained onto the
    // drained leaf, and *building* after it is what makes the digest's
    // content and visibility set cover every entry the drain landed — a fold
    // computed against the pre-drain projection would leave a pipeline of
    // assistant blocks visible below a fold that never saw them. Every
    // `items` read below therefore happens after this line, and the tickets
    // resolve `Aborted`: the bytes are canon, the turn's claim on them is
    // not.
    pipeline.drain(head, Resolution::Abort).await;
    // Speculative hit: the digest was planned against this same projection
    // lineage (it only appends between folds), so its indices still name the
    // same items. Reset mode folds a wider span than the speculation covered,
    // so it never uses one; the turn doesn't speculate in reset mode.
    // A spec digest never saw a focus, so a focused fold pays for a fresh one.
    if !shared.config.compaction_reset && focus.is_none() {
        if let Some(spec) = spec {
            if spec.prefix_end < spec.kept_from && spec.kept_from <= head.items().len() {
                let plan = compaction::Plan {
                    prefix_end: spec.prefix_end,
                    kept_from: spec.kept_from,
                };
                let pins = pre_compact_pins(shared, head, &plan, None, cancel).await;
                if cancel.is_cancelled() {
                    return Err(FoldError::Stopped(TokenUsage::default()));
                }
                let digest = vec![compaction::digest_item(&spec.text)];
                let payload = EntryPayload::Compaction {
                    digest: digest.clone(),
                    prefix_end: spec.prefix_end,
                    kept_from: spec.kept_from,
                    degraded: false,
                    pinned: pins.clone(),
                    source_range: head.fold_span(),
                    focus: None,
                };
                if !shared.append(log, pipeline, head, payload).await {
                    return Err("session log is sealed".into());
                }
                head.last_fold = head.leaf.clone();
                head.repoint(compaction::apply(head.items(), &plan, &digest, &pins));
                post_compact(shared, &spec.text).await;
                return Ok(Folded {
                    degraded: false,
                    usage: TokenUsage::default(),
                    estimate: head.estimated,
                });
            }
        }
    }
    let tail_budget = (shared.active().profile.context_window as f64 * TAIL_RATIO) as u64;
    let Some(plan) = compaction::plan(head.items(), tail_budget, hotl_types::IMAGE_B64_BUDGET)
    else {
        return Err("context window exhausted — nothing left to compact".into());
    };
    // Reset mode (#9): fold *everything* after the preserved prefix into the
    // digest and keep no verbatim tail — the continuation is a fresh slate.
    // In-place mode (default): fold [prefix..kept_from) and keep the tail.
    let plan = if shared.config.compaction_reset {
        compaction::Plan {
            prefix_end: plan.prefix_end,
            kept_from: head.items().len(),
        }
    } else {
        plan
    };
    // The window opens here (0061 T14, tracker #35): the `PreCompact` hook is
    // allowed 15 s of its own and the summarize is a model call, so both
    // belong inside the announced silence rather than before it.
    let _ = events
        .send(EngineEvent::Compacting {
            items: plan.kept_from - plan.prefix_end,
        })
        .await;
    let snapshot = Arc::clone(head.items());
    let pins = pre_compact_pins(shared, head, &plan, focus, cancel).await;
    if cancel.is_cancelled() {
        return Err(FoldError::Stopped(TokenUsage::default()));
    }
    let billed = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let spent = || {
        *billed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let id = inbox.mint();
    let task = {
        let shared = Arc::clone(shared);
        let billed = Arc::clone(&billed);
        let events = events.clone();
        let focus = focus.map(str::to_owned);
        let tx = inbox.tx.clone();
        let span = plan.prefix_end..plan.kept_from;
        tokio::spawn(async move {
            // Timeout or two failed attempts: the floor digest keeps the session moving
            // rather than ending the turn on housekeeping.
            let summary = summarize_bounded(
                summarize(
                    &shared,
                    &snapshot[span],
                    Some(&events),
                    focus.as_deref(),
                    &billed,
                ),
                COMPACT_SUMMARIZE_TIMEOUT,
            )
            .await;
            if let Some(tx) = tx.upgrade() {
                let _ = tx.send(SessionCmd::FoldReady { id, summary }).await;
            }
        })
    };
    let ready = inbox
        .wait_for(
            shared,
            head,
            cancel,
            task,
            |cmd| matches!(cmd, SessionCmd::FoldReady { id: got, .. } if *got == id),
        )
        .await;
    let summary = match ready {
        Waited::Mine(SessionCmd::FoldReady {
            summary: (summary, _),
            ..
        }) => summary,
        Waited::Lost => None,
        _ => return Err(FoldError::Stopped(spent())),
    };
    let fold_usage = spent();
    // `text` is the digest body the `PostCompact` hook reads; the floor
    // digest has no summary to hand it, so it hands the empty string.
    let (digest, degraded, text) = match summary {
        Some(text) => (vec![compaction::digest_item(&text)], false, text),
        None => (vec![compaction::floor_digest()], true, String::new()),
    };
    let payload = EntryPayload::Compaction {
        digest: digest.clone(),
        prefix_end: plan.prefix_end,
        kept_from: plan.kept_from,
        degraded,
        pinned: pins.clone(),
        source_range: head.fold_span(),
        focus: focus.map(str::to_owned),
    };
    if !shared.append(log, pipeline, head, payload).await {
        return Err(FoldError::Failed(
            "session log is sealed".into(),
            fold_usage,
        ));
    }
    head.last_fold = head.leaf.clone();
    head.repoint(compaction::apply(head.items(), &plan, &digest, &pins));
    post_compact(shared, &text).await;
    Ok(Folded {
        degraded,
        usage: fold_usage,
        estimate: head.estimated,
    })
}

/// Ask the `PreCompact` hooks what to keep. Bounded by
/// [`crate::hooks::HOOK_CALL_TIMEOUT`], and never a veto: a hung or silent
/// hook folds with no pins rather than wedging a fold the window needs.
async fn pre_compact_pins(
    shared: &SharedDeps,
    head: &Head,
    plan: &compaction::Plan,
    focus: Option<&str>,
    cancel: &CancellationToken,
) -> Vec<String> {
    crate::hooks::hook_gate!(
        shared.hooks,
        shared.hook_mask(),
        crate::hooks::EventMask::PRE_COMPACT,
        |hooks| {
            let items = head.items();
            let folded_ids: Vec<String> = items[plan.prefix_end..plan.kept_from]
                .iter()
                .filter_map(|i| match &**i {
                    Item::ToolResults { results } => Some(results),
                    _ => None,
                })
                .flatten()
                .map(|r| r.tool_use_id.clone())
                .collect();
            let info = crate::hooks::CompactInfo {
                folded_ids,
                kept_from: plan.kept_from,
                estimate_pct: ((head.estimated.saturating_mul(100)
                    / shared.active().profile.context_window.max(1))
                .min(100)) as u8,
                focus: focus.map(str::to_owned),
            };
            crate::hooks::call_pre_compact(hooks, crate::hooks::ACTOR_MAIN, &info, cancel)
                .await
                .pins
        },
        else Vec::new()
    )
}

/// Tell the `PostCompact` hooks what the model will read. Awaited under the
/// hook timeout like `SessionEnd`: no turn is in flight during a fold.
async fn post_compact(shared: &SharedDeps, digest: &str) {
    crate::hooks::hook_gate!(
        shared.hooks,
        shared.hook_mask(),
        crate::hooks::EventMask::POST_COMPACT,
        |hooks| crate::hooks::call_post_compact(hooks, crate::hooks::ACTOR_MAIN, digest).await,
        else ()
    );
}

/// The inline fold's summarize under a wall-clock bound. `None` on either a
/// failed summarize or an exceeded bound — both degrade to the floor digest,
/// which is why one return type covers them. Split out from [`compact`] so the
/// bound is testable without a session behind it.
async fn summarize_bounded(
    fut: impl std::future::Future<Output = (Option<String>, TokenUsage)>,
    bound: std::time::Duration,
) -> (Option<String>, TokenUsage) {
    tokio::time::timeout(bound, fut).await.unwrap_or_default()
}

/// Returns the digest text and what producing it cost: housekeeping the
/// session pays for is housekeeping the session's totals must show (0051
/// decision 6).
pub(crate) async fn summarize(
    shared: &SharedDeps,
    folded: &[Arc<Item>],
    // `None` for the speculative digest: background work, and a retry there is
    // not a wait the human is sitting through (0061 T16).
    events: Option<&mpsc::Sender<EngineEvent>>,
    // A human fold's focus (0066); the ladder and the speculation pass `None`.
    focus: Option<&str>,
    billed: &std::sync::Mutex<TokenUsage>,
) -> (Option<String>, TokenUsage) {
    let model = shared.housekeeping_model();
    let request = SamplingRequest {
        model,
        max_tokens: SUMMARIZE_MAX_TOKENS,
        system: compaction::SUMMARIZE_SYSTEM.into(),
        items: Arc::new(vec![Arc::new(Item::User {
            // The plan rides along (0056 T2): its DECISIONS are on the
            // digest's COPY VERBATIM list, and the model cannot copy what it
            // was not shown.
            text: compaction::summarize_prompt(folded, shared.plan_markdown().as_deref(), focus),
            synthetic: None,
            images: Vec::new(),
        })]),
        // A summarize is a one-shot call against a prompt that is different
        // every time: nothing to cache, and nothing ephemeral to append.
        ephemeral_tail: empty_tail(),
        tools: Vec::new().into(),
        thinking: false,
        // Compaction summarizes; it does not reason. Both depth knobs stay off
        // regardless of the session's setting — a `max`-effort session should
        // not pay `max` to fold its own history.
        effort: None,
        cache: hotl_provider::CachePolicy::Off,
        turn_context: None,
        // Keyless (0045 D2): a different prefix every call would only spend
        // the session key's ~15 req/min routing budget.
        cache_key: None,
        output_format: None,
    };
    let mut spent = TokenUsage::default();
    let publish = |usage: TokenUsage| {
        *billed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = usage;
    };
    for _ in 0..SUMMARIZE_ATTEMPTS {
        let mut stream = shared.active().provider.stream(request.clone());
        let mut text: Option<String> = None;
        let mut so_far = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::UsageSoFar { usage }) => {
                    so_far = Some(usage);
                    let mut total = spent;
                    total += usage;
                    publish(total);
                }
                Ok(StreamEvent::Completed { blocks, usage, .. }) => {
                    so_far = None;
                    spent += usage;
                    publish(spent);
                    text = Some(assistant_text(&blocks));
                }
                // The utility model's ladder is a wait like any other, and
                // used to be swallowed here (0061 T16).
                Ok(StreamEvent::Retrying {
                    attempt,
                    max,
                    reason,
                    delay_ms,
                    status,
                    request_id,
                }) => {
                    if let Some(events) = events {
                        let _ = events
                            .send(EngineEvent::Retrying {
                                attempt,
                                max,
                                reason,
                                delay_ms,
                                status,
                                request_id,
                                scope: crate::RetryScope::Summarize,
                                discarded_partial: false,
                            })
                            .await;
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    text = None;
                    // Finish the stream rather than abandoning it
                    // mid-flight: an error event is terminal for the
                    // provider's own generator, so this is one more poll,
                    // and it is what marks the attempt as really consumed
                    // rather than left in flight.
                    crate::turn::drain_to_end(&mut stream).await;
                    break;
                }
            }
        }
        if let Some(usage) = so_far {
            spent += usage;
            publish(spent);
        }
        if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
            // 0075 D4: the FILES section is the harness's list or it is
            // replaced. Here, so the speculative digest gets it too.
            let block = compaction::files_block(folded);
            return (Some(compaction::enforce_files(&t, block.as_deref())), spent);
        }
    }
    (None, spent)
}

/// One bounded, retried text sample for a housekeeping call (0071 T4): the
/// loop `summarize` and `evaluate_goal` each carry, lifted so the title and
/// aside calls do not grow a fourth copy. Returns the first non-empty text
/// and everything the attempts cost.
pub(crate) async fn one_shot_text(
    shared: &SharedDeps,
    request: SamplingRequest,
    events: Option<&mpsc::Sender<EngineEvent>>,
    scope: crate::RetryScope,
) -> (Option<String>, TokenUsage) {
    let mut spent = TokenUsage::default();
    for _ in 0..SUMMARIZE_ATTEMPTS {
        let mut stream = shared.active().provider.stream(request.clone());
        let mut text: Option<String> = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::Completed { blocks, usage, .. }) => {
                    spent += usage;
                    text = Some(assistant_text(&blocks));
                }
                Ok(StreamEvent::Retrying {
                    attempt,
                    max,
                    reason,
                    delay_ms,
                    status,
                    request_id,
                }) => {
                    if let Some(events) = events {
                        let _ = events
                            .send(EngineEvent::Retrying {
                                attempt,
                                max,
                                reason,
                                delay_ms,
                                status,
                                request_id,
                                scope,
                                discarded_partial: false,
                            })
                            .await;
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    text = None;
                    crate::turn::drain_to_end(&mut stream).await;
                    break;
                }
            }
        }
        if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
            return (Some(t), spent);
        }
    }
    (None, spent)
}

/// One goal evaluation against the durable projection (0034): `summarize`'s
/// shape — fast model with session-model fallback, no thinking, no cache,
/// bounded attempts. `None` = no parseable verdict (the gate fails open).
async fn evaluate_goal(
    shared: &SharedDeps,
    items: &[Arc<Item>],
    condition: &str,
    progress: hotl_context::goal::GoalProgress,
    evidence: &[hotl_context::goal::EvidenceLine],
    events: &mpsc::Sender<EngineEvent>,
) -> (Option<(GoalVerdict, String)>, TokenUsage) {
    let model = shared.housekeeping_model();
    let request = SamplingRequest {
        model,
        max_tokens: GOAL_EVAL_MAX_TOKENS,
        system: hotl_context::goal::GOAL_EVAL_SYSTEM.into(),
        items: Arc::new(vec![Arc::new(Item::User {
            text: hotl_context::goal::eval_prompt(condition, progress, evidence, items),
            synthetic: None,
            images: Vec::new(),
        })]),
        // A one-shot call against a prompt that is different every time:
        // nothing to cache, and nothing ephemeral to append (`summarize`).
        ephemeral_tail: empty_tail(),
        tools: Vec::new().into(),
        thinking: false,
        effort: None,
        cache: hotl_provider::CachePolicy::Off,
        turn_context: None,
        // Keyless (0045 D2), as `summarize`.
        cache_key: None,
        output_format: None,
    };
    // The evaluator is not free: its tokens are the goal loop's, and every
    // attempt counts even when the reply is unparseable (0051 decision 6).
    let mut spent = TokenUsage::default();
    for _ in 0..GOAL_EVAL_ATTEMPTS {
        let mut stream = shared.active().provider.stream(request.clone());
        let mut text: Option<String> = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(StreamEvent::Completed { blocks, usage, .. }) => {
                    spent += usage;
                    text = Some(assistant_text(&blocks));
                }
                // Same as `summarize`: the human is waiting on this ladder
                // too (0061 T16).
                Ok(StreamEvent::Retrying {
                    attempt,
                    max,
                    reason,
                    delay_ms,
                    status,
                    request_id,
                }) => {
                    let _ = events
                        .send(EngineEvent::Retrying {
                            attempt,
                            max,
                            reason,
                            delay_ms,
                            status,
                            request_id,
                            scope: crate::RetryScope::GoalEval,
                            discarded_partial: false,
                        })
                        .await;
                }
                Ok(_) => {}
                Err(_) => {
                    text = None;
                    // Finish the stream rather than abandoning it mid-flight
                    // — same reasoning as `summarize`.
                    crate::turn::drain_to_end(&mut stream).await;
                    break;
                }
            }
        }
        if let Some(v) = text.as_deref().and_then(hotl_context::goal::parse_verdict) {
            return (Some(v), spent);
        }
    }
    (None, spent)
}

/// A prompt waiting its turn (one-at-a-time promotion), with everything the
/// committed `Item::User` will carry.
struct QueuedPrompt {
    text: String,
    images: Vec<hotl_types::UserImage>,
    synthetic: Option<SyntheticReason>,
    /// 0073 D8: the retry turn's schema; a folded prompt inherits the entry's.
    output_format: Option<Arc<serde_json::Value>>,
    tags: Vec<u64>,
    epoch: u64,
}

impl QueuedPrompt {
    fn folds_with(&self, other: &QueuedPrompt) -> bool {
        match (self.tags.is_empty(), other.tags.is_empty()) {
            (true, true) => true,
            (false, false) => self.epoch == other.epoch,
            _ => false,
        }
    }
}

/// Start a turn now, or queue the prompt if one is running (one-at-a-time
/// promotion). Carries an optional provenance tag (T2).
#[allow(clippy::too_many_arguments)]
async fn admit_prompt(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    queue: &mut VecDeque<QueuedPrompt>,
    running: bool,
    prompt: QueuedPrompt,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    current_turn: &Arc<Mutex<crate::TurnSlot>>,
    steers_held: bool,
    refused: Option<tokio::sync::oneshot::Sender<String>>,
) -> bool {
    if running {
        let full = queue.len() >= QUEUE_MAX;
        let folds = full && queue.back().is_some_and(|last| last.folds_with(&prompt));
        if !folds && queue.len() >= QUEUE_HARD_MAX {
            let message = format!(
                "prompt not queued: {} prompts are already waiting. Wait for the current \
                 turn, or press Esc to stop it.",
                queue.len()
            );
            if let Some(refused) = refused {
                let _ = refused.send(message.clone());
            }
            let _ = events.send(EngineEvent::Notice { message }).await;
            return true;
        }
        match queue.back_mut().filter(|_| folds) {
            // Past the cap the prompt is folded into the last pending entry,
            // when it is of the same kind, rather than pushed: memory is bounded and nothing
            // vanishes without the model being told. It *was* absorbed, so the
            // event is still `PromptQueued`. A folded prompt inherits the tag
            // of the entry it joins — only reachable past QUEUE_MAX pending
            // prompts, where provenance has already stopped being per-prompt.
            // Its images ride along up to `HELD_IMAGE_B64_MAX`; the overflow is
            // dropped and disclosed. Two folded prompts may then both say
            // `[Image #1]`, and renumbering would mean parsing message text,
            // which types-layer policy forbids — accepted on this
            // pathological path (text folding already truncates far worse).
            Some(last) => {
                // Images first, disclosure on the INCOMING text, one fold_into
                // call — keeps FOLD_MARK the literal tail so it never stacks.
                let dropped = fold_images(&mut last.images, prompt.images, HELD_IMAGE_B64_MAX);
                let mut text = prompt.text;
                if dropped > 0 {
                    text.push_str(&format!(
                        "\n[{dropped} image(s) not attached: prompt queue full]"
                    ));
                }
                fold_into(&mut last.text, &text, HELD_BYTES_MAX);
                last.tags.extend(prompt.tags);
            }
            None => queue.push_back(prompt),
        }
        let _ = events.send(EngineEvent::PromptQueued).await;
        return true;
    }
    start_turn(
        shared,
        log,
        head,
        pipeline,
        prompt,
        cmd_tx,
        events,
        current_turn,
        steers_held,
        true,
    )
    .await
}

/// 0033 Task 10: whether prompt admission may take the ticketed fast path —
/// forward the prompt, spawn the turn immediately, and let it dispatch
/// sample 1 speculatively while the fsync resolves. ALL clauses must hold,
/// else the awaited path runs unchanged:
/// - `Pipelined` ack mode: a `Sync` session issues no tickets (the same
///   predicate that keeps `Turn::speculate` off the `Sync` comparison run);
/// - no `USER_PROMPT` hook unmasked: a hook may append a reminder entry,
///   which would move the leaf and turn every admission dispatch into a
///   billed mispredict;
/// - no steer held for release at this admission: its release commits an
///   entry for the same reason.
fn admission_may_speculate(
    ack_mode: crate::AckMode,
    hook_mask: crate::hooks::EventMask,
    steers_held: bool,
) -> bool {
    ack_mode == crate::AckMode::Pipelined
        && !hook_mask.contains(crate::hooks::EventMask::USER_PROMPT)
        && !steers_held
}

#[allow(clippy::too_many_arguments)]
async fn start_turn(
    shared: &Arc<SharedDeps>,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    prompt: QueuedPrompt,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    current_turn: &Arc<Mutex<crate::TurnSlot>>,
    steers_held: bool,
    announce: bool,
) -> bool {
    let token = install_turn_token(current_turn);
    if announce {
        let _ = events
            .send(EngineEvent::TurnStarted {
                tags: prompt.tags.clone(),
            })
            .await;
    }
    // Captured before `text` moves into the committed item — `UserPromptSubmit`
    // hooks (tier-1 gap #7) see the prompt exactly as submitted. Text only:
    // images are not exposed to hooks (v1) — the inline `[Image #N]` markers
    // still tell a hook one was attached.
    let prompt_for_hooks = prompt.text.clone();
    let output_format = prompt.output_format;
    let item = Arc::new(Item::User {
        text: prompt.text,
        synthetic: prompt.synthetic,
        images: prompt.images,
    });
    // The fast path (0033 Task 10): the prompt rides the same ticketed
    // forward every proposal takes, the turn spawns with the ticket plus a
    // predicted snapshot, and the fsync resolves during TLS + TTFB. Any
    // intervening entry moves the leaf and refuses adoption (sequential
    // rebuild, byte-identical); a crash after dispatch but before the fsync
    // loses a prompt whose only effect was an un-adopted provider call —
    // exactly the exposure §Causal groups (b) already accepts, and barrier
    // (a) still guarantees no tool runs first.
    if admission_may_speculate(shared.config.ack_mode, shared.hook_mask(), steers_held) {
        let payload = crate::turn::Proposed::Item(Arc::clone(&item));
        if let Ok(entry) =
            crate::turn::prepare_entry(&payload, shared.masker(), shared.rules_epoch()).await
        {
            let (prepared, _) = entry.into_parts();
            let seq = pipeline.next_seq();
            match shared.forward_prepared(log, prepared) {
                Ok(forwarded) => {
                    let ticket = push_pending(
                        pipeline,
                        forwarded,
                        vec![Arc::clone(&item)],
                        seq,
                        crate::SampleStage::AtBoundary,
                    );
                    // The next head, predicted: cheap pointer clones after
                    // Task 5. The head applies the real prompt on ack, as
                    // pending items always do — the projection invariant is
                    // untouched.
                    let mut durable: Vec<Arc<Item>> = (**head.items()).clone();
                    let durable_estimate =
                        head.estimated + tokens::estimate_item_with(&item, &head.profile);
                    let durable_image_bytes =
                        head.image_bytes + tokens::image_b64_bytes(std::slice::from_ref(&item));
                    durable.push(item);
                    let predicted = Snapshot {
                        durable: Arc::new(durable),
                        durable_estimate,
                        durable_image_bytes,
                        tail: tail_for(head.todos()),
                    };
                    spawn_turn(
                        shared,
                        cmd_tx,
                        events,
                        token,
                        Some(crate::Admission { ticket, predicted }),
                        output_format.clone(),
                    );
                    return true;
                }
                // Sealed at forward time: the same failure surface the
                // awaited path reports below.
                Err(_) => {
                    install_idle_token(current_turn);
                    let _ = events
                        .send(EngineEvent::TurnDone {
                            outcome: Outcome::Error {
                                message: "session log is sealed".into(),
                            },
                            usage: TokenUsage::default(),
                            mispredictions: 0,
                        })
                        .await;
                    return false;
                }
            }
        }
        // Prepare failed (serialization) — fall through to the awaited path,
        // which will surface the same failure through `append`.
    }
    let payload = EntryPayload::Item {
        item: Arc::unwrap_or_clone(item),
    };
    if !shared.append(log, pipeline, head, payload).await {
        install_idle_token(current_turn);
        let _ = events
            .send(EngineEvent::TurnDone {
                outcome: Outcome::Error {
                    message: "session log is sealed".into(),
                },
                usage: TokenUsage::default(),
                mispredictions: 0,
            })
            .await;
        return false;
    }
    // UserPromptSubmit: a hook's `additionalContext` becomes one tagged
    // `SystemReminder` user item committed right after the prompt it answers
    // — never a system-prompt edit (prefix-cache stability), the one
    // reminder chokepoint every injection site shares. Best-effort: a sealed
    // log here doesn't fail the turn (the prompt itself already landed).
    // §S1 HookRouter gate: a masked-off (or hook-less) session skips the
    // call (and its timeout registration) entirely.
    crate::hooks::hook_gate!(
        shared.hooks,
        shared.hook_mask(),
        crate::hooks::EventMask::USER_PROMPT,
        |hooks| {
            if let Some(context) = crate::hooks::call_user_prompt(hooks, crate::hooks::ACTOR_MAIN, &prompt_for_hooks, &token).await {
                let reminder = EntryPayload::Item {
                    item: Item::User {
                        text: format!("<system-reminder>{context}</system-reminder>"),
                        synthetic: Some(SyntheticReason::SystemReminder), images: Vec::new()
                    },
                };
                shared.append(log, pipeline, head, reminder).await;
            }
        },
        else {}
    );
    if token.is_cancelled() {
        let Some(tx) = cmd_tx.upgrade() else {
            return false;
        };
        tokio::spawn(async move {
            let _ = tx
                .send(SessionCmd::TurnFinished {
                    end: TurnEnd::Outcome(Outcome::Cancelled),
                    usage: TokenUsage::default(),
                    mispredictions: 0,
                    tools_ran: 0,
                    unrecoverable: false,
                })
                .await;
        });
        return true;
    }
    spawn_turn(shared, cmd_tx, events, token, None, output_format);
    true
}

fn install_turn_token(current_turn: &Arc<Mutex<crate::TurnSlot>>) -> CancellationToken {
    install(current_turn, false)
}

fn install_idle_token(current_turn: &Arc<Mutex<crate::TurnSlot>>) {
    install(current_turn, true);
}

fn install(current_turn: &Arc<Mutex<crate::TurnSlot>>, idle: bool) -> CancellationToken {
    let token = CancellationToken::new();
    *current_turn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = crate::TurnSlot {
        token: token.clone(),
        idle,
    };
    token
}

fn spawn_turn(
    shared: &Arc<SharedDeps>,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    token: CancellationToken,
    admission: Option<crate::Admission>,
    output_format: Option<Arc<serde_json::Value>>,
) {
    // Turn start is the only place the phase schedule moves the rung —
    // `respawn_turn` below is a continuation of the same turn and must not.
    shared.apply_effort_schedule();
    // A fresh prompt is a fresh turn: no counters carry in.
    respawn_turn(
        shared,
        cmd_tx,
        events,
        token,
        crate::TurnContinuation {
            counters: crate::PromptCounters {
                output_format,
                ..Default::default()
            },
        },
        admission,
    );
}

/// Spawn a turn task under an existing token, seeded with `cont`. Compaction
/// respawns use this directly (no new user item, same logical turn — the
/// interrupt token carries over so a cancel during the fold still lands, and
/// `cont` carries the per-turn safety counters so `max_turns`, the doom
/// detector and the failure budget bound the *whole* turn).
/// INVARIANT: a compaction respawn continues the same logical turn, counters
/// included. Enforced by `max_turns_is_enforced_across_a_compaction`.
fn respawn_turn(
    shared: &Arc<SharedDeps>,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    token: CancellationToken,
    cont: crate::TurnContinuation,
    admission: Option<crate::Admission>,
) {
    // The turn task holds a strong sender for its lifetime; a failed upgrade
    // means the handle is gone and there is nobody left to run for.
    let Some(cmd_tx) = cmd_tx.upgrade() else {
        return;
    };
    let supervisor_tx = cmd_tx.clone();
    let handle = tokio::spawn(turn::run(
        shared.clone(),
        cmd_tx,
        events.clone(),
        token,
        cont,
        admission,
    ));
    // INVARIANT: exactly one `TurnFinished` per spawned turn, panic included —
    // `running` is cleared and the prompt queue drains on every exit path.
    // Enforced by `a_panicking_turn_reports_an_error_and_the_session_keeps_working`.
    // The supervisor's strong sender drops the moment the turn task ends, so it
    // never keeps the command channel (or the actor) alive on its own.
    tokio::spawn(async move {
        if handle.await.is_err() {
            let _ = supervisor_tx
                .send(SessionCmd::TurnFinished {
                    end: TurnEnd::Outcome(Outcome::Error {
                        message: "the turn ended unexpectedly (internal error). \
                                  The session is intact — retry, or rephrase the request."
                            .into(),
                    }),
                    usage: TokenUsage::default(),
                    mispredictions: 0,
                    tools_ran: 0,
                    // A panic is a hotl bug, not a dead credential.
                    unrecoverable: false,
                })
                .await;
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::COMPACT_SUMMARIZE_TIMEOUT;
    use super::{
        awaiting_tool_results, close_dangling_batches, commit_prepared, compact, fold_images,
        fold_into, pair_tool_results, push_or_fold_steer, release_steers, summarize_bounded, Head,
        HeldSteer, Pipeline, ProjectionHead, Resolution, SharedDeps, FOLD_MARK, HELD_BYTES_MAX,
        HELD_IMAGE_B64_MAX,
    };

    #[tokio::test(flavor = "current_thread")]
    async fn commands_an_actor_sends_itself_arrive_in_the_order_sent() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::SessionCmd>(2);
        let weak = tx.downgrade();
        let sent = 200;
        for n in 0..sent {
            let weak = weak.clone();
            tokio::spawn(async move {
                if let Some(tx) = weak.upgrade() {
                    let _ = tx
                        .send(crate::SessionCmd::Notify {
                            text: n.to_string(),
                            synthetic: hotl_types::SyntheticReason::BackgroundJob,
                            key: None,
                            charge: None,
                        })
                        .await;
                }
            });
        }
        let mut order = Vec::new();
        while order.len() < sent {
            let cmd = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("every command arrives within 5 s")
                .expect("the channel stays open");
            match cmd {
                crate::SessionCmd::Notify { text, .. } => order.push(text),
                _ => panic!("only notices were sent"),
            }
        }
        let expected: Vec<String> = (0..sent).map(|n| n.to_string()).collect();
        assert_eq!(order, expected);
    }

    /// 0033 Task 10: each gate clause refuses the fast admission path on its
    /// own — `Sync` sessions issue no tickets, an unmasked `USER_PROMPT`
    /// hook may append a leaf-moving reminder, and a held steer's release
    /// commits an entry for the same reason.
    #[test]
    fn admission_speculates_only_when_every_gate_clause_holds() {
        use super::admission_may_speculate;
        use crate::hooks::EventMask;
        assert!(admission_may_speculate(
            crate::AckMode::Pipelined,
            EventMask::NONE,
            false
        ));
        assert!(
            !admission_may_speculate(crate::AckMode::Sync, EventMask::NONE, false),
            "a Sync session issues no tickets"
        );
        assert!(
            !admission_may_speculate(crate::AckMode::Pipelined, EventMask::USER_PROMPT, false),
            "an unmasked USER_PROMPT hook may move the leaf"
        );
        assert!(
            !admission_may_speculate(crate::AckMode::Pipelined, EventMask::ALL, false),
            "USER_PROMPT inside a wider mask still gates"
        );
        assert!(
            !admission_may_speculate(crate::AckMode::Pipelined, EventMask::NONE, true),
            "a held steer's release would move the leaf"
        );
        assert!(
            admission_may_speculate(crate::AckMode::Pipelined, EventMask::NOTIFICATION, false),
            "hooks that never write entries do not gate"
        );
    }

    /// 0033 Task 7: the projection's running estimate must equal a
    /// from-scratch `estimate_items` walk after every mutation the projection
    /// has — `apply` and `repoint` — in any interleaving.
    #[test]
    fn running_estimate_equals_batch_estimate_under_apply_and_repoint() {
        use hotl_context::tokens;
        let (tx, _rx) = super::head_channel();
        let mut head = Head::new(
            tx,
            vec![hotl_types::Item::System {
                text: "seed".into(),
            }],
            Vec::new(),
            Vec::new(),
            tokens::TokenProfile::CONSERVATIVE,
        );
        let mix: Vec<hotl_types::Item> = vec![
            hotl_types::Item::User {
                text: "ascii and 日本語 and 🦀".into(),
                synthetic: None,
                images: vec![hotl_types::UserImage {
                    media_type: "image/png".into(),
                    data: "aGVsbG8=".into(),
                }],
            },
            hotl_types::Item::Assistant {
                blocks: vec![
                    serde_json::json!({"type": "text", "text": "reply"}),
                    serde_json::json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}}),
                ],
                model: None,
            },
            hotl_types::Item::ToolResults {
                results: vec![hotl_types::ToolResultItem {
                    tool_use_id: "t1".into(),
                    content: "result body".into(),
                    is_error: false,
                }],
            },
            hotl_types::Item::Unknown,
            hotl_types::Item::User {
                text: "follow-up".into(),
                synthetic: Some(hotl_types::SyntheticReason::Steer),
                images: Vec::new(),
            },
        ];
        let check = |head: &Head, step: &str| {
            assert_eq!(
                head.estimated,
                tokens::estimate_items(head.items()),
                "running sum diverged after {step}"
            );
        };
        check(&head, "seed");
        for (round, item) in mix.iter().cycle().take(12).enumerate() {
            head.apply(item.clone());
            check(&head, &format!("apply #{round}"));
            if round == 4 || round == 9 {
                // A fold: keep the first item, splice a digest, keep the tail.
                let mut folded: Vec<std::sync::Arc<hotl_types::Item>> =
                    vec![head.items()[0].clone()];
                folded.push(std::sync::Arc::new(hotl_types::Item::User {
                    text: format!("digest of round {round}"),
                    synthetic: Some(hotl_types::SyntheticReason::CompactionSummary),
                    images: Vec::new(),
                }));
                folded.extend(head.items().iter().skip(round).cloned());
                head.repoint(folded);
                check(&head, &format!("repoint #{round}"));
            }
        }
    }
    use hotl_store::SessionLog;
    use hotl_types::{EntryPayload, Item, SyntheticReason, ToolResultItem};
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    #[test]
    fn the_image_total_matches_a_full_scan_after_a_fold() {
        let (tx, rx) = super::head_channel();
        let image = |data: &str| hotl_types::UserImage {
            media_type: "image/png".into(),
            data: data.into(),
        };
        let mut head = Head::new(
            tx,
            vec![Item::User {
                text: "seed".into(),
                synthetic: None,
                images: vec![image("c2VlZA==")],
            }],
            Vec::new(),
            Vec::new(),
            hotl_context::TokenProfile::CONSERVATIVE,
        );
        let check = |head: &Head, step: &str| {
            let full = hotl_context::tokens::image_b64_bytes(head.items());
            assert_eq!(head.image_bytes, full, "after {step}");
            assert_eq!(head.snapshot().durable_image_bytes, full, "after {step}");
        };
        check(&head, "seed");
        for round in 0..12 {
            let images = (0..round % 3)
                .map(|n| image(&"QUJD".repeat(round + n + 1)))
                .collect();
            head.apply(Item::User {
                text: format!("round {round}"),
                synthetic: None,
                images,
            });
            check(&head, &format!("apply #{round}"));
            if round == 4 || round == 9 {
                let mut folded: Vec<Arc<Item>> = vec![head.items()[0].clone()];
                folded.push(Arc::new(Item::User {
                    text: format!("digest of round {round}"),
                    synthetic: Some(SyntheticReason::CompactionSummary),
                    images: Vec::new(),
                }));
                folded.extend(head.items().iter().skip(round).cloned());
                head.repoint(folded);
                check(&head, &format!("repoint #{round}"));
                let published = rx.borrow().snapshot();
                assert_eq!(
                    published.durable_image_bytes,
                    hotl_context::tokens::image_b64_bytes(&published.durable),
                    "published after repoint #{round}"
                );
            }
        }
    }

    #[test]
    fn appending_to_the_head_shares_existing_image_payloads() {
        let (tx, _rx) = tokio::sync::watch::channel(Arc::new(ProjectionHead {
            decisions: Arc::new(Vec::new()),
            estimated: 0,
            image_bytes: 0,
            items: Arc::new(Vec::new()),
            todos: Arc::new(Vec::new()),
            leaf: None,
            epoch: 0,
        }));
        let img = hotl_types::UserImage {
            media_type: "image/png".into(),
            data: "aW1nMQ==".into(),
        };
        let before = Arc::clone(&img.data);
        let mut head = Head::new(
            tx,
            vec![Item::User {
                text: "look".into(),
                synthetic: None,
                images: vec![img],
            }],
            Vec::new(),
            Vec::new(),
            hotl_context::TokenProfile::CONSERVATIVE,
        );
        head.apply(Item::Assistant {
            blocks: Vec::new(),
            model: None,
        });
        let Item::User { images, .. } = &*head.items()[0] else {
            panic!("user item")
        };
        // INVARIANT: `Arc::make_mut`'s clone stays pointer-sized per image.
        // Enforced by this test.
        assert!(Arc::ptr_eq(&images[0].data, &before));
    }

    /// T3-4. The paused clock is legal here: this drives `summarize_bounded`
    /// alone, with no actor and therefore no writer-thread ack for the clock to
    /// auto-advance past (0011's standing constraint). `compact` calls exactly
    /// this function, so the bound under test is the shipped one.
    #[tokio::test(start_paused = true)]
    async fn a_hung_inline_summarize_degrades_instead_of_wedging() {
        let (hung, spent) =
            summarize_bounded(std::future::pending(), COMPACT_SUMMARIZE_TIMEOUT).await;
        assert!(
            hung.is_none(),
            "a hung summarize must degrade to the floor digest, not stall the command loop"
        );
        assert_eq!(
            spent,
            hotl_types::TokenUsage::default(),
            "a dropped future reports no spend"
        );
        let (answered, _) = summarize_bounded(
            std::future::ready((
                Some("DIGEST".to_string()),
                hotl_types::TokenUsage::default(),
            )),
            COMPACT_SUMMARIZE_TIMEOUT,
        )
        .await;
        assert_eq!(
            answered.as_deref(),
            Some("DIGEST"),
            "a summarize that answers inside the bound must still be used"
        );
    }

    fn user(text: &str) -> Item {
        Item::User {
            text: text.into(),
            synthetic: Some(SyntheticReason::Steer),
            images: Vec::new(),
        }
    }

    fn calls(id: &str) -> Item {
        Item::Assistant {
            blocks: vec![json!({"type": "tool_use", "id": id, "name": "read", "input": {}})],
            model: None,
        }
    }

    fn says(text: &str) -> Item {
        Item::Assistant {
            blocks: vec![json!({"type": "text", "text": text})],
            model: None,
        }
    }

    fn answers(id: &str) -> Item {
        Item::ToolResults {
            results: vec![ToolResultItem {
                tool_use_id: id.into(),
                content: "ok".into(),
                is_error: false,
            }],
        }
    }

    /// T3-7: dropping a user's words silently is worse than telling the model
    /// some were dropped, and an unbounded buffer is worse than both.
    #[test]
    fn folding_bounds_the_buffer_and_discloses_the_truncation() {
        let mut dst = String::from("first");
        fold_into(&mut dst, &"x".repeat(10_000), 128);
        assert!(
            dst.len() <= 128 + 64,
            "fold must bound the entry, got {}",
            dst.len()
        );
        assert!(
            dst.starts_with("first"),
            "the oldest text is kept, not clobbered"
        );
        assert!(
            dst.contains("truncated"),
            "truncation must be disclosed in-band"
        );
        // Idempotent under repeated folding — 1000 folds stay bounded, and the
        // marker never stacks.
        for _ in 0..1_000 {
            fold_into(&mut dst, "more", 128);
        }
        assert!(dst.len() <= 128 + 64, "got {}", dst.len());
        assert!(dst.starts_with("first"));
    }

    #[test]
    fn folding_bounds_held_images_and_reports_what_it_dropped() {
        let img = |n: usize| hotl_types::UserImage {
            media_type: "image/png".into(),
            data: "A".repeat(n).into(),
        };
        let mut dst = vec![img(8)];
        // Room for 8 more bytes: the first extra fits, the second does not.
        let dropped = fold_images(&mut dst, vec![img(8), img(8)], 16);
        assert_eq!(dropped, 1);
        assert_eq!(dst.len(), 2);
        assert!(dst.iter().map(|i| i.data.len()).sum::<usize>() <= 16);
    }

    #[test]
    fn a_held_steer_over_the_image_cap_drops_images_rather_than_growing() {
        // INVARIANT: the held-steer buffer is bounded in BYTES, images included.
        // Enforced by a_held_steer_over_the_image_cap_drops_images_rather_than_growing.
        let mut held: Vec<HeldSteer> = Vec::new();
        let big = || hotl_types::UserImage {
            media_type: "image/png".into(),
            data: "A".repeat(HELD_IMAGE_B64_MAX).into(),
        };
        for _ in 0..4 {
            push_or_fold_steer(
                &mut held,
                HeldSteer {
                    text: "go".into(),
                    images: vec![big()],
                    synthetic: SyntheticReason::Steer,
                    key: None,
                },
            );
        }
        let total: usize = held
            .iter()
            .flat_map(|s| s.images.iter())
            .map(|i| i.data.len())
            .sum();
        assert!(total <= HELD_IMAGE_B64_MAX, "{total}");
    }

    #[test]
    fn a_fold_that_drops_an_image_still_ends_with_fold_mark() {
        // INVARIANT: FOLD_MARK is fold_into's literal tail after a truncating
        // fold, even when that same fold also drops an image and appends a
        // disclosure note — otherwise the next fold's FOLD_MARK-stripping
        // precondition silently fails. Enforced by
        // a_fold_that_drops_an_image_still_ends_with_fold_mark.
        let mut held: Vec<HeldSteer> = Vec::new();
        let img = |n: usize| hotl_types::UserImage {
            media_type: "image/png".into(),
            data: "A".repeat(n).into(),
        };
        // First push is unconditional: seed an entry with an image total
        // that leaves no room for another byte.
        push_or_fold_steer(
            &mut held,
            HeldSteer {
                text: "seed".into(),
                images: vec![img(HELD_IMAGE_B64_MAX)],
                synthetic: SyntheticReason::Steer,
                key: None,
            },
        );
        // Second push both truncates (text alone is over HELD_BYTES_MAX) and
        // drops an image (the cap is already maxed) in the same fold.
        push_or_fold_steer(
            &mut held,
            HeldSteer {
                text: "y".repeat(HELD_BYTES_MAX + 4_096),
                images: vec![img(1)],
                synthetic: SyntheticReason::Steer,
                key: None,
            },
        );
        let text = &held[0].text;
        assert!(
            text.ends_with(FOLD_MARK),
            "a fold that also drops an image must still end in FOLD_MARK: \
             ...{}",
            &text[text.len().saturating_sub(120)..]
        );
    }

    #[test]
    fn a_steer_never_folds_into_a_keyed_notice() {
        let mut held: Vec<HeldSteer> = vec![
            HeldSteer {
                text: "s".repeat(HELD_BYTES_MAX - 100),
                images: Vec::new(),
                synthetic: SyntheticReason::Steer,
                key: None,
            },
            HeldSteer {
                text: format!("child c1 finished {}", "c".repeat(200)),
                images: Vec::new(),
                synthetic: SyntheticReason::BackgroundJob,
                key: Some("c1".into()),
            },
        ];
        push_or_fold_steer(
            &mut held,
            HeldSteer {
                text: "also check X".into(),
                images: Vec::new(),
                synthetic: SyntheticReason::Steer,
                key: None,
            },
        );
        assert_eq!(held.len(), 2);
        assert_eq!(
            held[1].text,
            format!("child c1 finished {}", "c".repeat(200))
        );
        assert_eq!(held[1].key.as_deref(), Some("c1"));
        assert!(held[0].text.contains("also check X"));
        held.retain(|s| s.key.as_deref() != Some("c1"));
        assert!(held.iter().any(|s| s.text.contains("also check X")));
    }

    #[test]
    fn a_steer_past_the_cap_never_folds_into_a_shell_note() {
        let note = |n: usize| HeldSteer {
            text: "n".repeat(n),
            images: Vec::new(),
            synthetic: SyntheticReason::ShellCommand,
            key: None,
        };
        let mut held: Vec<HeldSteer> = Vec::new();
        push_or_fold_steer(&mut held, note(40_000));
        push_or_fold_steer(&mut held, note(40_000));
        push_or_fold_steer(
            &mut held,
            HeldSteer {
                text: "also check X".into(),
                images: Vec::new(),
                synthetic: SyntheticReason::Steer,
                key: None,
            },
        );
        let steer = held
            .iter()
            .find(|s| s.text.contains("also check X"))
            .expect("steer kept");
        assert_eq!(steer.synthetic, SyntheticReason::Steer);
        push_or_fold_steer(&mut held, note(10));
        assert!(held
            .iter()
            .filter(|s| s.synthetic == SyntheticReason::Steer)
            .all(|s| !s.text.contains("nnnnnnnnnn")));
        assert_eq!(held.len(), 3);
    }

    #[test]
    fn folding_under_the_cap_keeps_every_word() {
        let mut dst = String::from("first");
        fold_into(&mut dst, "second", 1_024);
        assert!(dst.contains("first") && dst.contains("second"));
        assert!(!dst.contains("truncated"), "nothing was dropped: {dst}");
    }

    #[test]
    fn only_unanswered_tool_calls_hold_the_batch_open() {
        assert!(awaiting_tool_results(&[calls("t1")]));
        assert!(!awaiting_tool_results(&[says("hello")]));
        assert!(!awaiting_tool_results(&[calls("t1"), answers("t1")]));
        assert!(!awaiting_tool_results::<Item>(&[]));
    }

    #[test]
    fn a_stranded_steer_moves_behind_the_results_it_interrupted() {
        let repaired = pair_tool_results(vec![calls("t1"), user("wait"), answers("t1")]);
        assert_eq!(repaired, vec![calls("t1"), answers("t1"), user("wait")]);
    }

    #[test]
    fn several_stranded_items_keep_their_order() {
        let repaired = pair_tool_results(vec![
            calls("t1"),
            user("one"),
            user("two"),
            answers("t1"),
            says("done"),
        ]);
        assert_eq!(
            repaired,
            vec![
                calls("t1"),
                answers("t1"),
                user("one"),
                user("two"),
                says("done"),
            ]
        );
    }

    #[test]
    fn already_paired_history_is_left_alone() {
        let good = vec![
            user("start"),
            calls("t1"),
            answers("t1"),
            user("next"),
            says("done"),
        ];
        assert_eq!(pair_tool_results(good.clone()), good);
    }

    #[test]
    fn a_gap_with_no_results_coming_is_not_reordered() {
        // Nothing answered t1, so there is no batch to move anything behind —
        // reordering here would only invent a new history.
        let orphaned = vec![calls("t1"), user("never answered"), says("moved on")];
        assert_eq!(pair_tool_results(orphaned.clone()), orphaned);
    }

    #[test]
    fn a_trailing_gap_survives_repair() {
        let trailing = vec![calls("t1"), user("last word")];
        assert_eq!(pair_tool_results(trailing.clone()), trailing);
    }

    /// The synthesized answer `close_dangling_batches` inserts — same shape
    /// as `close_open_batch`'s, so the two repair paths stay identical.
    fn unanswered(id: &str) -> Item {
        Item::ToolResults {
            results: vec![ToolResultItem {
                tool_use_id: id.into(),
                content: "Not executed (the turn ended first).".into(),
                is_error: true,
            }],
        }
    }

    #[test]
    fn a_dangling_tail_batch_is_answered() {
        // The reported crash shape: the log ends on an unanswered assistant
        // tool_use. Left alone it is the resume HTTP 400.
        let repaired = close_dangling_batches(vec![calls("t1")]);
        assert_eq!(repaired, vec![calls("t1"), unanswered("t1")]);
        // ...and the answered tail is now a turn worth continuing on resume.
        assert!(crate::needs_continuation(&repaired));
    }

    #[test]
    fn a_dangling_mid_history_batch_is_answered() {
        // A prompt typed after resume shoved the dangling call into
        // mid-history (start_turn appends unconditionally), where a tail-only
        // repair would miss it and the 400 would persist across restarts.
        let repaired = close_dangling_batches(vec![calls("t1"), user("typed after resume")]);
        assert_eq!(
            repaired,
            vec![calls("t1"), unanswered("t1"), user("typed after resume")]
        );
    }

    #[test]
    fn every_dangling_batch_is_answered_not_just_one() {
        let repaired = close_dangling_batches(vec![calls("t1"), calls("t2")]);
        assert_eq!(
            repaired,
            vec![calls("t1"), unanswered("t1"), calls("t2"), unanswered("t2")]
        );
    }

    #[test]
    fn an_answered_history_is_left_alone_and_repair_is_idempotent() {
        let good = vec![user("start"), calls("t1"), answers("t1"), says("done")];
        assert_eq!(close_dangling_batches(good.clone()), good);
        // A plain assistant turn (no tool_use) is never touched.
        assert_eq!(close_dangling_batches(vec![says("hi")]), vec![says("hi")]);
        // Re-running over a repaired history changes nothing.
        let once = close_dangling_batches(vec![calls("t1"), user("x")]);
        assert_eq!(close_dangling_batches(once.clone()), once);
    }

    // --- Task 8 (S2a PreparedPayload) --------------------------------

    pub(crate) fn test_deps(
        dir: &std::path::Path,
        log: hotl_store::SessionLog,
    ) -> crate::SessionDeps {
        crate::SessionDeps {
            concurrency: Default::default(),
            provider: Arc::new(hotl_provider::ScriptedProvider::new(vec![])),
            registry: Arc::new(hotl_tools::Registry::builtin()),
            rules: Arc::new(hotl_tools::rules::Rules::default()),
            sandbox_enforced: false,
            clock: Arc::new(hotl_platform::SystemClock),
            log,
            system: "sys".into(),
            cwd: dir.to_path_buf(),
            hooks: None,
            initial_items: Vec::new(),
            initial_todos: Vec::new(),
            initial_decisions: Vec::new(),
            plan_files: None,
            initial_goal: None,
            config: crate::EngineConfig::default(),
        }
    }

    /// A `SharedDeps` + its log + a live `Head`. `commit_prepared`/`compact`
    /// take the head, so the published projection is exercised by every test
    /// below rather than simulated.
    fn test_shared(dir: &std::path::Path) -> (Arc<SharedDeps>, SessionLog, super::Head) {
        test_shared_with(dir, Arc::new(hotl_provider::ScriptedProvider::new(vec![])))
    }

    fn test_shared_with(
        dir: &std::path::Path,
        provider: Arc<hotl_provider::ScriptedProvider>,
    ) -> (Arc<SharedDeps>, SessionLog, super::Head) {
        let log = SessionLog::create(dir, "m", None, hotl_store::Masker::empty(), 0).expect("log");
        let (head_tx, head_rx) = super::head_channel();
        let head = super::Head::new(
            head_tx,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            hotl_context::TokenProfile::CONSERVATIVE,
        );
        let mut deps = test_deps(dir, log);
        deps.provider = provider;
        let (shared, log) = SharedDeps::new(
            deps,
            crate::hooks::NotificationDrain::new(),
            head_rx,
            hotl_tools::jobs::JobContext::new(dir.join("s.jobs"), 8, Arc::new(|_| {})),
            Arc::new(hotl_tools::children::Children::default()),
        );
        (Arc::new(shared), log, head)
    }

    pub(crate) fn test_shared_deps(dir: &std::path::Path) -> Arc<SharedDeps> {
        test_shared(dir).0
    }

    #[test]
    fn the_rosters_are_built_once_and_follow_the_plan_and_wrap_up_flags() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared_deps(dir.path());
        let json = |defs: &[hotl_provider::ToolDef]| serde_json::to_string(defs).unwrap();
        let fresh = |registry: hotl_tools::Registry| json(&registry.defs());
        let registry = hotl_tools::Registry::clone(&shared.registry);

        assert_eq!(
            json(shared.current_tool_defs()),
            fresh(registry.without_plan_tools())
        );
        assert!(Arc::ptr_eq(
            shared.current_tool_defs(),
            shared.current_tool_defs()
        ));

        shared.set_plan(true);
        assert_eq!(
            json(shared.current_tool_defs()),
            fresh(registry.without_edit_tools())
        );

        shared.set_wrapup(true);
        assert_eq!(
            json(shared.current_tool_defs()),
            fresh(registry.filtered(|t| t.read_only() || t.name() == "report_result"))
        );

        shared.set_wrapup(false);
        shared.set_plan(false);
        assert_eq!(
            json(shared.current_tool_defs()),
            fresh(registry.without_plan_tools())
        );
    }

    #[tokio::test]
    async fn a_zero_cap_never_divides_and_never_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let log =
            SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 0).expect("log");
        let mut deps = test_deps(dir.path(), log);
        deps.config.max_cost_usd = 0.0;
        deps.config.max_tool_calls = 0;
        let (head_tx, head_rx) = super::head_channel();
        let _head = super::Head::new(
            head_tx,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            hotl_context::TokenProfile::CONSERVATIVE,
        );
        let (shared, _log) = SharedDeps::new(
            deps,
            crate::hooks::NotificationDrain::new(),
            head_rx,
            hotl_tools::jobs::JobContext::new(dir.path().join("s.jobs"), 8, Arc::new(|_| {})),
            Arc::new(hotl_tools::children::Children::default()),
        );
        assert_eq!(shared.add_spend(12.5), None);
        assert_eq!(shared.add_spend(0.0), None);
        assert!(shared.spent_usd() > 12.0);
        shared.count_tool_calls(1_000);
        assert_eq!(shared.tool_call_budget(), None);
    }

    #[tokio::test]
    async fn an_unpriced_notice_that_finds_the_buffer_full_is_sent_next_time() {
        let dir = tempfile::tempdir().unwrap();
        let log =
            SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 0).expect("log");
        let mut deps = test_deps(dir.path(), log);
        deps.config.max_cost_usd = 5.0;
        let (head_tx, head_rx) = super::head_channel();
        let _head = super::Head::new(
            head_tx,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            hotl_context::TokenProfile::CONSERVATIVE,
        );
        let (shared, _log) = SharedDeps::new(
            deps,
            crate::hooks::NotificationDrain::new(),
            head_rx,
            hotl_tools::jobs::JobContext::new(dir.path().join("s.jobs"), 8, Arc::new(|_| {})),
            Arc::new(hotl_tools::children::Children::default()),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(crate::EngineEvent::PromptQueued).unwrap();
        shared.tell_unpriced(&tx, "no-price-model");
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::EngineEvent::PromptQueued)
        ));
        shared.tell_unpriced(&tx, "no-price-model");
        assert!(
            matches!(rx.try_recv(), Ok(crate::EngineEvent::UnpricedModel { model }) if model == "no-price-model")
        );
        shared.tell_unpriced(&tx, "no-price-model");
        assert!(rx.try_recv().is_err());
    }

    /// commit-protocol.md §Proposal payloads' rules_epoch guard: "the actor
    /// rejects a payload whose epoch predates the current masking rules" —
    /// tested directly against `commit_prepared`, the actor's real commit
    /// path for prepared entries, not just a hand-extracted predicate.
    #[tokio::test]
    async fn commit_prepared_rejects_an_entry_whose_epoch_predates_current_and_commits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let before = std::fs::read_to_string(log.path()).unwrap();

        // A genuinely OLDER epoch, not merely a different one: bump the
        // actor's real epoch, then stamp the entry with what used to be
        // current — exactly the shape a real reject-then-retry produces
        // (commit-protocol.md §Proposal payloads: "rejects a payload whose
        // epoch PREDATES the current masking rules").
        let old_epoch = shared.rules_epoch();
        shared.rules_epoch.fetch_add(1, Ordering::Relaxed);
        assert!(shared.rules_epoch() > old_epoch);

        let payload = hotl_types::EntryPayload::Usage {
            usage: hotl_types::TokenUsage::default(),
            request_id: None,
        };
        let prepared =
            hotl_store::prepare_payload(&payload, &hotl_store::Masker::empty(), old_epoch)
                .expect("prepare");
        let entries = vec![crate::PreparedEntry::new(prepared, None)];

        let result = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut Pipeline::default(),
            crate::EntryProposal::of(entries),
            crate::AckMode::Sync,
            crate::SampleStage::AtBoundary,
        )
        .await;
        assert!(matches!(result, crate::ProposeReply::StaleEpoch));
        assert!(
            head.items().is_empty(),
            "a stale proposal must not touch the projection"
        );
        let after = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(before, after, "a stale proposal must not reach the log");
    }

    /// The check is "predates", not "differs from": an entry stamped with an
    /// epoch that is not older than current — including one newer than the
    /// actor has ever advanced to, which can't happen in production since
    /// the actor is the epoch's sole owner, but pins the direction the guard
    /// actually checks — is accepted, not rejected.
    #[tokio::test]
    async fn commit_prepared_accepts_an_entry_whose_epoch_is_not_older_than_current() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());

        let newer_epoch = shared.rules_epoch() + 1;
        let payload = hotl_types::EntryPayload::Usage {
            usage: hotl_types::TokenUsage::default(),
            request_id: None,
        };
        let prepared =
            hotl_store::prepare_payload(&payload, &hotl_store::Masker::empty(), newer_epoch)
                .expect("prepare");
        let entries = vec![crate::PreparedEntry::new(prepared, None)];

        let result = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut Pipeline::default(),
            crate::EntryProposal::of(entries),
            crate::AckMode::Sync,
            crate::SampleStage::AtBoundary,
        )
        .await;
        assert!(matches!(result, crate::ProposeReply::Committed));
    }

    // --- Task 9 (S2b pipelined commits) ------------------------------

    fn prepared(shared: &SharedDeps, item: Item) -> crate::PreparedEntry {
        let payload = EntryPayload::Item { item: item.clone() };
        let prepared = hotl_store::prepare_payload(
            &payload,
            &hotl_store::Masker::empty(),
            shared.rules_epoch(),
        )
        .expect("prepare");
        crate::PreparedEntry::new(prepared, Some(item))
    }

    /// commit-protocol.md §Durability ordering: `Pipelined` splits step 5.
    /// The actor answers with a ticket the moment it forwards, and the
    /// projection does NOT advance until the writer acks.
    #[tokio::test]
    async fn a_pipelined_proposal_answers_with_a_ticket_before_the_projection_moves() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut pipeline = Pipeline::default();

        let reply = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            crate::EntryProposal::of(vec![prepared(&shared, user("hi"))]),
            crate::AckMode::Pipelined,
            crate::SampleStage::AtBoundary,
        )
        .await;
        let crate::ProposeReply::Ticket(ticket) = reply else {
            panic!("Pipelined must answer with a ticket, got {reply:?}")
        };
        assert_eq!(ticket.seq, 1, "seq is assigned at validation, eagerly");
        assert!(!ticket.id.is_empty(), "so is the ulid");
        assert!(
            head.items().is_empty(),
            "the projection advances only on ack, never on forward"
        );

        pipeline.drain(&mut head, Resolution::Ack).await;
        assert_eq!(head.items().len(), 1, "…and it advances when the ack lands");
        let ack = ticket
            .ack
            .await
            .expect("the actor resolves the ticket")
            .expect("committed");
        assert!(ack.offset > 0, "the ticket carries the byte offset");
    }

    /// "acks arrive in order (one writer, one FIFO channel) and the
    /// projection advances in that order" — three proposals in, three items
    /// out, same order, with strictly increasing seq and offsets.
    #[tokio::test]
    async fn the_pipeline_advances_the_projection_in_fifo_order() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut pipeline = Pipeline::default();

        let mut tickets = Vec::new();
        for text in ["one", "two", "three"] {
            let reply = commit_prepared(
                &shared,
                &mut log,
                &mut head,
                &mut pipeline,
                crate::EntryProposal::of(vec![prepared(&shared, user(text))]),
                crate::AckMode::Pipelined,
                crate::SampleStage::AtBoundary,
            )
            .await;
            let crate::ProposeReply::Ticket(ticket) = reply else {
                panic!("expected a ticket")
            };
            tickets.push(ticket);
        }
        assert!(head.items().is_empty());

        pipeline.drain(&mut head, Resolution::Ack).await;
        assert_eq!(
            head.items()
                .iter()
                .map(|i| (**i).clone())
                .collect::<Vec<_>>(),
            [user("one"), user("two"), user("three")]
        );
        let mut last = 0;
        for (i, ticket) in tickets.into_iter().enumerate() {
            assert_eq!(ticket.seq, i as u64 + 1);
            let ack = ticket.ack.await.expect("resolved").expect("committed");
            assert!(ack.offset > last, "offsets follow disk order");
            last = ack.offset;
        }
    }

    #[tokio::test]
    async fn an_unsaved_todo_list_is_never_published_behind_an_entry_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut pipeline = Pipeline::default();
        let old = vec![hotl_types::Todo {
            content: "keep me".into(),
            ..hotl_types::Todo::default()
        }];
        head.set_todos(old.clone());
        head.publish();
        log.inject_fault(hotl_store::WriteFault::DropAckBeforeFsync);
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            commit_prepared(
                &shared,
                &mut log,
                &mut head,
                &mut pipeline,
                crate::EntryProposal::of(vec![prepared(&shared, user("in flight"))]),
                crate::AckMode::Pipelined,
                crate::SampleStage::AtBoundary,
            ),
        )
        .await
        .expect("the commit never answered");
        assert!(matches!(reply, crate::ProposeReply::Ticket(_)));
        let mut published = head.tx.subscribe();
        let mut seen = Vec::new();
        let committed = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            super::commit_plan(
                &shared,
                &mut log,
                &mut head,
                &mut pipeline,
                vec![hotl_types::Todo {
                    content: "never saved".into(),
                    ..hotl_types::Todo::default()
                }],
                Vec::new(),
                1,
            ),
        )
        .await
        .expect("commit_plan timeout");
        assert!(committed.is_none());
        while published.has_changed().unwrap_or(false) {
            seen.push(published.borrow_and_update().plan_state().todos);
        }
        seen.push(head.tx.borrow().plan_state().todos);
        assert!(
            seen.iter().all(|todos| *todos == old),
            "an unsaved list was published: {seen:?}"
        );
        assert_eq!(*head.todos().as_ref(), old);
    }

    /// The pipelined half of matrix case 4's invariant, at the seam that
    /// decides it: an ack that never comes leaves the projection exactly
    /// where it was, and the ticket says `LogSealed` rather than naming an
    /// offset for bytes nobody synced.
    #[tokio::test]
    async fn an_unacked_pipelined_entry_never_advances_the_projection() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut pipeline = Pipeline::default();
        log.inject_fault(hotl_store::WriteFault::DropAckBeforeFsync);

        let reply = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            crate::EntryProposal::of(vec![prepared(&shared, user("doomed"))]),
            crate::AckMode::Pipelined,
            crate::SampleStage::AtBoundary,
        )
        .await;
        let crate::ProposeReply::Ticket(ticket) = reply else {
            panic!("expected a ticket")
        };

        pipeline.drain(&mut head, Resolution::Ack).await;
        assert!(
            head.items().is_empty(),
            "a crash may leave the log ahead of the projection, never the reverse"
        );
        assert_eq!(
            ticket.ack.await.expect("resolved"),
            Err(crate::CommitFailed::LogSealed)
        );
    }

    /// §Ordering authority: `seq` is "global commit order across the whole
    /// session", not a count of the pipelined subset. Every commit the actor
    /// makes advances it — a `Sync` proposal and an actor-originated inline
    /// append included — or the watch predicate S2c is built on
    /// (`epoch >= my_ack_seq`, where `epoch` is the seq of the newest entry
    /// applied to the published head) is comparing two different counters.
    #[tokio::test]
    async fn seq_is_the_session_wide_commit_order_not_the_pipelined_subset() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut pipeline = Pipeline::default();

        // A Sync proposal…
        commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            crate::EntryProposal::of(vec![prepared(&shared, user("sync"))]),
            crate::AckMode::Sync,
            crate::SampleStage::AtBoundary,
        )
        .await;
        // …and an actor-originated inline append.
        assert!(
            shared
                .append(
                    &mut log,
                    &mut pipeline,
                    &mut head,
                    EntryPayload::Rename {
                        name: "inline".into()
                    },
                )
                .await
        );

        let reply = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            crate::EntryProposal::of(vec![prepared(&shared, user("pipelined"))]),
            crate::AckMode::Pipelined,
            crate::SampleStage::AtBoundary,
        )
        .await;
        let crate::ProposeReply::Ticket(ticket) = reply else {
            panic!("expected a ticket")
        };
        assert_eq!(
            ticket.seq, 3,
            "the third commit of the session carries seq 3, not seq 1"
        );
    }

    /// commit-protocol.md test matrix case 7 + the conflict table's Abort
    /// arm, steps (3)→(5): the fold drains the FIFO first, so it *builds*
    /// against a projection that already contains every entry the drain
    /// landed, and only then mints — chaining the compaction entry onto the
    /// drained leaf. The spec's digest is deliberately one the pre-drain
    /// projection could not have produced (`kept_from` past its length), so
    /// a fold that built before the drain would silently skip it.
    #[tokio::test]
    async fn a_compaction_drains_the_pipeline_before_it_builds_and_mints() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut pipeline = Pipeline::default();

        let mut tickets = Vec::new();
        for text in ["first", "second"] {
            let reply = commit_prepared(
                &shared,
                &mut log,
                &mut head,
                &mut pipeline,
                crate::EntryProposal::of(vec![prepared(&shared, user(text))]),
                crate::AckMode::Pipelined,
                crate::SampleStage::AtBoundary,
            )
            .await;
            let crate::ProposeReply::Ticket(ticket) = reply else {
                panic!("expected a ticket")
            };
            tickets.push(ticket);
        }
        assert!(
            head.items().is_empty(),
            "two entries forwarded, none projected yet"
        );

        let spec = crate::SpecDigest {
            prefix_end: 0,
            kept_from: 2,
            text: "folded".into(),
            usage: hotl_types::TokenUsage::default(),
        };
        let (events, _rx) = tokio::sync::mpsc::channel(8);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(8);
        let folded = compact(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            Some(spec),
            &events,
            None,
            &tokio_util::sync::CancellationToken::new(),
            &mut super::Inbox::new(cmd_rx, cmd_tx.downgrade()),
        )
        .await
        .expect("the fold must see the drained projection");
        assert!(!folded.degraded);

        for ticket in tickets {
            assert_eq!(
                ticket.ack.await.expect("resolved"),
                Err(crate::CommitFailed::Aborted),
                "an aborted turn loses its claim on the log, never the bytes"
            );
        }

        // The bytes are canon and the aborting entry chains onto them: the
        // compaction entry's parent is the last entry the drain landed.
        let entries: Vec<hotl_types::Entry> = std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("entry"))
            .collect();
        let last = entries.len() - 1;
        assert!(
            matches!(entries[last].payload, EntryPayload::Compaction { .. }),
            "the fold is minted last: {:?}",
            entries[last].payload
        );
        assert_eq!(
            entries[last].parent_id.as_deref(),
            Some(entries[last - 1].id.as_str()),
            "the aborting entry chains onto the drained leaf"
        );
    }

    // --- Task 10 (S2c held-steer boundary proof) ---------------------

    /// The mid-sample half of the held-steer rule, as a *checked* argument.
    ///
    /// `release_steers` rests on the fact that a turn commits nothing
    /// between granting itself a snapshot and the `Completed` group that
    /// closes the sample — so every ack the actor settles is genuinely
    /// between samples. No shipped site can violate that, which is exactly
    /// why it needs an assertion rather than a comment: the spec's own
    /// intra-sample `BlockEnd` pipelining (§Commit granularity) would create
    /// the first violator, and a steer released behind one lands ahead of
    /// the assistant item the model is still producing — 72a6f1b, silently
    /// back.
    ///
    /// This drives the guard with the declaration such a site would have to
    /// make.
    #[tokio::test]
    #[cfg_attr(
        not(debug_assertions),
        ignore = "drives a debug_assert, which release builds compile out"
    )]
    #[should_panic(expected = "a held steer may only land between samples")]
    async fn an_in_sample_commit_is_not_a_boundary_a_held_steer_may_land_at() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut held = vec![super::HeldSteer {
            text: "hold me".to_string(),
            images: Vec::new(),
            synthetic: SyntheticReason::Steer,
            key: None,
        }];
        release_steers(
            &shared,
            &mut log,
            &mut head,
            &mut Pipeline::default(),
            &mut held,
            &mut super::PlanNote::new(false),
            super::Boundary::CommitSettled {
                stage: crate::SampleStage::InSample,
            },
            &tokio::sync::mpsc::channel(8).0,
        )
        .await;
    }

    #[tokio::test]
    async fn every_steer_lost_to_a_sealed_log_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
        let steer = |text: &str| super::HeldSteer {
            text: text.to_string(),
            images: Vec::new(),
            synthetic: SyntheticReason::Steer,
            key: None,
        };
        let mut held = vec![steer("one"), steer("two"), steer("three")];
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            release_steers(
                &shared,
                &mut log,
                &mut head,
                &mut Pipeline::default(),
                &mut held,
                &mut super::PlanNote::new(false),
                super::Boundary::TurnEnded,
                &tx,
            ),
        )
        .await
        .expect("the release never finished");
        let mut notices = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let crate::EngineEvent::Notice { message } = ev {
                notices.push(message);
            }
        }
        assert_eq!(
            notices,
            vec!["3 messages were not saved: the session log is sealed".to_string()]
        );
    }

    #[tokio::test]
    async fn a_steer_released_onto_a_sealed_log_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
        let mut held = vec![super::HeldSteer {
            text: "keep me".to_string(),
            images: Vec::new(),
            synthetic: SyntheticReason::Steer,
            key: None,
        }];
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            release_steers(
                &shared,
                &mut log,
                &mut head,
                &mut Pipeline::default(),
                &mut held,
                &mut super::PlanNote::new(false),
                super::Boundary::TurnEnded,
                &tx,
            ),
        )
        .await
        .expect("the release never finished");
        let mut notices = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let crate::EngineEvent::Notice { message } = ev {
                notices.push(message);
            }
        }
        assert_eq!(
            notices,
            vec!["your message was not saved: the session log is sealed".to_string()]
        );
        assert!(head.items().is_empty());
    }

    /// …and the boundary every shipped site actually declares does release.
    #[tokio::test]
    async fn a_commit_that_closed_its_sample_releases_the_steer_it_held() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());
        let mut held = vec![super::HeldSteer {
            text: "hold me".to_string(),
            images: Vec::new(),
            synthetic: SyntheticReason::Steer,
            key: None,
        }];
        release_steers(
            &shared,
            &mut log,
            &mut head,
            &mut Pipeline::default(),
            &mut held,
            &mut super::PlanNote::new(false),
            super::Boundary::CommitSettled {
                stage: crate::SampleStage::AtBoundary,
            },
            &tokio::sync::mpsc::channel(8).0,
        )
        .await;
        assert!(held.is_empty(), "the steer must have landed");
        assert_eq!(head.items().len(), 1, "…and reached the projection");
    }

    #[tokio::test]
    async fn commit_prepared_commits_a_fresh_entry_and_updates_the_projection() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, mut log, mut head) = test_shared(dir.path());

        let epoch = shared.rules_epoch();
        let payload = EntryPayload::Item { item: user("hi") };
        let prepared = hotl_store::prepare_payload(&payload, &hotl_store::Masker::empty(), epoch)
            .expect("prepare");
        let entries = vec![crate::PreparedEntry::new(prepared, Some(user("hi")))];

        let result = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut Pipeline::default(),
            crate::EntryProposal::of(entries),
            crate::AckMode::Sync,
            crate::SampleStage::AtBoundary,
        )
        .await;
        assert!(matches!(result, crate::ProposeReply::Committed));
        assert_eq!(
            head.items().len(),
            1,
            "a fresh proposal must reach the projection"
        );

        let replayed = hotl_store::replay(log.path()).expect("replay");
        assert_eq!(
            replayed.items.len(),
            1,
            "and the disk, chained after the header"
        );
    }

    type HeldStream = futures_util::stream::BoxStream<
        'static,
        Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>,
    >;

    struct Holding {
        main: Arc<hotl_provider::ScriptedProvider>,
        held: Arc<hotl_provider::ScriptedProvider>,
        gate: Arc<tokio::sync::Semaphore>,
        panics: bool,
    }

    impl hotl_provider::Provider for Holding {
        fn stream(&self, req: hotl_provider::SamplingRequest) -> HeldStream {
            use futures_util::StreamExt;
            let housekeeping = &*req.system == hotl_context::compaction::SUMMARIZE_SYSTEM
                || &*req.system == hotl_context::goal::GOAL_EVAL_SYSTEM;
            if !housekeeping {
                return self.main.stream(req);
            }
            if self.panics {
                return futures_util::stream::once(async { panic!("housekeeping task panicked") })
                    .boxed();
            }
            let gate = Arc::clone(&self.gate);
            let inner = self.held.stream(req);
            futures_util::stream::once(async move {
                if let Ok(permit) = gate.acquire_owned().await {
                    permit.forget();
                }
            })
            .filter_map(|()| futures_util::future::ready(None))
            .chain(inner)
            .boxed()
        }
    }

    struct HeldSession {
        handle: crate::SessionHandle,
        log_path: std::path::PathBuf,
        main: Arc<hotl_provider::ScriptedProvider>,
        gate: Arc<tokio::sync::Semaphore>,
        _dir: tempfile::TempDir,
    }

    fn digest(text: &str) -> Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>> {
        hotl_provider::ScriptedProvider::text_reply(text)
    }

    fn seeded_history() -> Vec<Item> {
        let call = |id: &str| Item::Assistant {
            blocks: vec![
                json!({"type": "tool_use", "id": id, "name": "bash", "input": {"command": "ls"}}),
            ],
            model: None,
        };
        let result = |id: &str, content: String| Item::ToolResults {
            results: vec![ToolResultItem {
                tool_use_id: id.into(),
                content,
                is_error: false,
            }],
        };
        vec![
            user("first"),
            call("t1"),
            result("t1", "kept".into()),
            call("t2"),
            result("t2", "y".repeat(2_600)),
            Item::Assistant {
                blocks: vec![json!({"type": "text", "text": "listed"})],
                model: None,
            },
            user("second"),
            Item::Assistant {
                blocks: vec![json!({"type": "text", "text": "noted"})],
                model: None,
            },
        ]
    }

    fn held_session(
        initial_items: Vec<Item>,
        main: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
        held: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
    ) -> HeldSession {
        session_with_housekeeping(initial_items, main, held, false)
    }

    fn session_with_housekeeping(
        initial_items: Vec<Item>,
        main: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
        held: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
        panics: bool,
    ) -> HeldSession {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = crate::EngineConfig {
            model: "test-model".into(),
            context_window: 1_600,
            keep_results_turns: 0,
            max_turns: 10,
            ..Default::default()
        };
        let log = SessionLog::create(
            dir.path(),
            &config.model,
            None,
            hotl_store::Masker::empty(),
            0,
        )
        .expect("log");
        let log_path = log.path().to_path_buf();
        let main = Arc::new(hotl_provider::ScriptedProvider::new(main));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let provider = Holding {
            main: Arc::clone(&main),
            held: Arc::new(hotl_provider::ScriptedProvider::new(held)),
            gate: Arc::clone(&gate),
            panics,
        };
        let mut deps = test_deps(dir.path(), log);
        deps.provider = Arc::new(provider);
        deps.initial_items = initial_items;
        deps.config = config;
        HeldSession {
            handle: crate::spawn_session(deps),
            log_path,
            main,
            gate,
            _dir: dir,
        }
    }

    async fn wait_for(
        s: &mut HeldSession,
        want: impl Fn(&crate::EngineEvent) -> bool,
    ) -> Vec<crate::EngineEvent> {
        let mut seen = Vec::new();
        loop {
            let ev =
                tokio::time::timeout(std::time::Duration::from_secs(30), s.handle.events.recv())
                    .await
                    .expect("event timeout")
                    .expect("event channel closed");
            let done = want(&ev);
            seen.push(ev);
            if done {
                return seen;
            }
        }
    }

    fn compactions(log_path: &std::path::Path) -> usize {
        std::fs::read_to_string(log_path)
            .expect("read log")
            .lines()
            .filter_map(|l| serde_json::from_str::<hotl_types::Entry>(l).ok())
            .filter(|e| matches!(e.payload, EntryPayload::Compaction { .. }))
            .count()
    }

    #[tokio::test]
    async fn a_fold_whose_summary_task_panics_lands_the_floor_digest() {
        let mut s = session_with_housekeeping(seeded_history(), vec![], vec![], true);
        assert_eq!(
            s.handle.fold(None).await,
            Some(crate::FoldAdmission::Started)
        );
        wait_for(&mut s, |e| {
            matches!(e, crate::EngineEvent::Compacted { .. })
        })
        .await;
        assert_eq!(compactions(&s.log_path), 1);
    }

    #[tokio::test]
    async fn a_goal_check_whose_task_panics_still_ends_the_turn() {
        let mut s = session_with_housekeeping(
            Vec::new(),
            vec![hotl_provider::ScriptedProvider::text_reply("working")],
            vec![],
            true,
        );
        s.handle.set_goal(Some("the work is done".into())).await;
        s.handle.prompt("go".into()).await;
        wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await;
        let breakdown = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            s.handle.context_breakdown(),
        )
        .await
        .expect("the actor is free again");
        assert!(breakdown.is_some());
    }

    #[tokio::test]
    async fn a_read_command_is_answered_while_a_fold_is_summarizing() {
        let mut s = held_session(seeded_history(), vec![], vec![digest("GOAL: folded")]);
        assert_eq!(
            s.handle.fold(None).await,
            Some(crate::FoldAdmission::Started)
        );
        wait_for(&mut s, |e| {
            matches!(e, crate::EngineEvent::Compacting { .. })
        })
        .await;
        let breakdown = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            s.handle.context_breakdown(),
        )
        .await
        .expect("the actor answers while the summary is held");
        assert!(breakdown.is_some());
        let jobs = tokio::time::timeout(std::time::Duration::from_secs(1), s.handle.jobs()).await;
        assert!(jobs.is_ok());
        assert_eq!(compactions(&s.log_path), 0);
        s.gate.add_permits(1);
        wait_for(&mut s, |e| {
            matches!(e, crate::EngineEvent::Compacted { .. })
        })
        .await;
        assert_eq!(compactions(&s.log_path), 1);
    }

    #[tokio::test]
    async fn a_read_command_is_answered_while_the_goal_is_being_checked() {
        let mut s = held_session(
            Vec::new(),
            vec![hotl_provider::ScriptedProvider::text_reply("working")],
            vec![hotl_provider::ScriptedProvider::text_reply(
                "VERDICT: met\nREASON: the work is done",
            )],
        );
        s.handle.set_goal(Some("the work is done".into())).await;
        s.handle.prompt("go".into()).await;
        wait_for(&mut s, |e| {
            matches!(e, crate::EngineEvent::GoalEvaluating { .. })
        })
        .await;
        let breakdown = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            s.handle.context_breakdown(),
        )
        .await
        .expect("the actor answers while the goal check is held");
        assert!(breakdown.is_some());
        let children =
            tokio::time::timeout(std::time::Duration::from_secs(1), s.handle.children()).await;
        assert!(children.is_ok());
        s.gate.add_permits(1);
        let seen = wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await;
        assert!(seen.iter().any(|e| matches!(
            e,
            crate::EngineEvent::GoalVerdict {
                verdict: crate::GoalVerdictKind::Met,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn a_prompt_sent_during_a_fold_runs_after_it_and_in_order() {
        let mut s = held_session(
            seeded_history(),
            vec![
                hotl_provider::ScriptedProvider::text_reply("one"),
                hotl_provider::ScriptedProvider::text_reply("two"),
            ],
            vec![digest("GOAL: folded")],
        );
        assert_eq!(
            s.handle.fold(None).await,
            Some(crate::FoldAdmission::Started)
        );
        wait_for(&mut s, |e| {
            matches!(e, crate::EngineEvent::Compacting { .. })
        })
        .await;
        s.handle.prompt("alpha".into()).await;
        s.handle.prompt("beta".into()).await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            s.handle.context_breakdown(),
        )
        .await
        .expect("the actor answers while the summary is held");
        assert!(
            s.main.requests().is_empty(),
            "no prompt runs before the fold"
        );
        s.gate.add_permits(1);
        let mut seen = wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await;
        seen.extend(wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await);
        let compacted = seen
            .iter()
            .position(|e| matches!(e, crate::EngineEvent::Compacted { .. }))
            .expect("the fold finished");
        let started = seen
            .iter()
            .position(|e| matches!(e, crate::EngineEvent::TurnStarted { .. }))
            .expect("a turn started");
        assert!(
            compacted < started,
            "the fold lands before the first prompt runs"
        );
        let last_user = |req: &hotl_provider::SamplingRequest| {
            req.items.iter().rev().find_map(|i| match &**i {
                Item::User { text, .. } => Some(text.clone()),
                _ => None,
            })
        };
        let requests = s.main.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(last_user(&requests[0]).as_deref(), Some("alpha"));
        assert_eq!(last_user(&requests[1]).as_deref(), Some("beta"));
        assert!(requests[0]
            .items
            .iter()
            .any(|i| matches!(&**i, Item::User { text, .. } if text.contains("GOAL: folded"))));
    }

    #[tokio::test]
    async fn esc_during_a_fold_writes_no_compaction_entry() {
        let mut s = held_session(seeded_history(), vec![], vec![digest("GOAL: folded")]);
        assert_eq!(
            s.handle.fold(None).await,
            Some(crate::FoldAdmission::Started)
        );
        wait_for(&mut s, |e| {
            matches!(e, crate::EngineEvent::Compacting { .. })
        })
        .await;
        s.handle.interrupt();
        wait_for(&mut s, |e| {
            matches!(e, crate::EngineEvent::FoldSkipped { .. })
        })
        .await;
        s.gate.add_permits(1);
        let breakdown = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            s.handle.context_breakdown(),
        )
        .await
        .expect("the actor answers after the cancel");
        assert!(breakdown.is_some());
        assert_eq!(compactions(&s.log_path), 0);
    }

    struct PlanSession {
        handle: crate::SessionHandle,
        plan_dir: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    fn plan_session(write: crate::plan_state::PlanWrite) -> PlanSession {
        let dir = tempfile::tempdir().expect("tempdir");
        let plan_dir = dir.path().join("plans").join("p");
        crate::plan_state::TEST_WRITES
            .lock()
            .unwrap()
            .push((plan_dir.clone(), write));
        let log =
            SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 0).expect("log");
        let mut deps = test_deps(dir.path(), log);
        deps.plan_files = Some(crate::PlanFiles {
            project: "p".into(),
            dir: plan_dir.clone(),
            repo_mirror: None,
        });
        PlanSession {
            handle: crate::spawn_session(deps),
            plan_dir,
            _dir: dir,
        }
    }

    fn step(content: &str) -> Vec<hotl_types::Todo> {
        vec![hotl_types::Todo {
            content: content.into(),
            status: hotl_types::TodoStatus::Pending,
            ..Default::default()
        }]
    }

    async fn set_step(s: &mut PlanSession, content: &str) {
        s.handle.set_plan_nodes(step(content), Vec::new()).await;
        loop {
            let ev =
                tokio::time::timeout(std::time::Duration::from_secs(30), s.handle.events.recv())
                    .await
                    .expect("event timeout")
                    .expect("event channel closed");
            if matches!(ev, crate::EngineEvent::TodosChanged { .. }) {
                return;
            }
        }
    }

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ok() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn on_disk(plan_dir: &std::path::Path) -> Option<String> {
        crate::plan_state::read_artifact(plan_dir)
            .and_then(|a| a.nodes.first().map(|n| n.content.clone()))
    }

    #[tokio::test]
    async fn todo_write_does_not_wait_for_the_plan_file() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let mut s = plan_session(Arc::new(move |files, artifact| {
            let _ = held
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
            crate::plan_state::real_write()(files, artifact);
        }));
        let started = std::time::Instant::now();
        set_step(&mut s, "first").await;
        let breakdown = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            s.handle.context_breakdown(),
        )
        .await
        .expect("the actor answers while the plan file is being written");
        assert!(breakdown.is_some());
        let waited = started.elapsed();
        release.send(()).expect("release");
        assert!(
            waited < std::time::Duration::from_secs(2),
            "todo_write waited {waited:?} for the plan file"
        );
        let dir = s.plan_dir.clone();
        until("the plan file is written once released", || {
            on_disk(&dir).as_deref() == Some("first")
        })
        .await;
    }

    #[tokio::test]
    async fn the_newest_plan_state_is_the_one_on_disk() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let written = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&written);
        let mut s = plan_session(Arc::new(move |files, artifact| {
            let first = {
                let mut w = seen.lock().unwrap();
                w.push(artifact.nodes[0].content.clone());
                w.len() == 1
            };
            if first {
                let _ = held
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10));
            }
            crate::plan_state::real_write()(files, artifact);
        }));
        set_step(&mut s, "one").await;
        let w = Arc::clone(&written);
        until("the first write starts", || !w.lock().unwrap().is_empty()).await;
        set_step(&mut s, "two").await;
        set_step(&mut s, "three").await;
        release.send(()).expect("release");
        let dir = s.plan_dir.clone();
        until("the newest state reaches the disk", || {
            on_disk(&dir).as_deref() == Some("three")
        })
        .await;
        assert_eq!(*written.lock().unwrap(), ["one", "three"]);
    }

    mod one_shot_calls {
        use super::super::{aside_sample, evaluate_goal, one_shot_text, summarize};
        use super::test_shared_with;
        use crate::{EngineEvent, RetryScope};
        use hotl_provider::{ProviderError, ScriptedProvider, StreamEvent};
        use hotl_types::TokenUsage;
        use std::sync::Arc;

        type Script = Vec<Result<StreamEvent, ProviderError>>;

        #[derive(Debug, PartialEq)]
        struct Seen {
            attempt: u32,
            max: u32,
            reason: String,
            delay_ms: u64,
            status: Option<u16>,
            request_id: Option<String>,
            scope: RetryScope,
            discarded_partial: bool,
        }

        fn retrying(attempt: u32) -> Result<StreamEvent, ProviderError> {
            Ok(StreamEvent::Retrying {
                attempt,
                max: 5,
                reason: format!("busy {attempt}"),
                delay_ms: 7,
                status: Some(529),
                request_id: Some(format!("req-{attempt}")),
            })
        }

        fn seen(attempt: u32, scope: RetryScope) -> Seen {
            Seen {
                attempt,
                max: 5,
                reason: format!("busy {attempt}"),
                delay_ms: 7,
                status: Some(529),
                request_id: Some(format!("req-{attempt}")),
                scope,
                discarded_partial: false,
            }
        }

        fn partial(input: u64) -> Result<StreamEvent, ProviderError> {
            Ok(StreamEvent::UsageSoFar {
                usage: TokenUsage {
                    input_tokens: input,
                    ..Default::default()
                },
            })
        }

        fn failed() -> Result<StreamEvent, ProviderError> {
            Err(ProviderError::Transport("wire cut".into()))
        }

        fn reply(text: &str) -> Script {
            ScriptedProvider::text_reply(text)
        }

        fn with_retry(attempt: u32, mut rest: Script) -> Script {
            rest.insert(0, retrying(attempt));
            rest
        }

        fn request() -> hotl_provider::SamplingRequest {
            hotl_provider::SamplingRequest {
                model: "m".into(),
                max_tokens: 64,
                system: "sys".into(),
                items: Arc::new(Vec::new()),
                ephemeral_tail: super::super::empty_tail(),
                tools: Vec::new().into(),
                thinking: false,
                effort: None,
                cache: hotl_provider::CachePolicy::Off,
                turn_context: None,
                cache_key: None,
                output_format: None,
            }
        }

        fn drain(rx: &mut tokio::sync::mpsc::Receiver<EngineEvent>) -> Vec<Seen> {
            let mut out = Vec::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    EngineEvent::Retrying {
                        attempt,
                        max,
                        reason,
                        delay_ms,
                        status,
                        request_id,
                        scope,
                        discarded_partial,
                    } => out.push(Seen {
                        attempt,
                        max,
                        reason,
                        delay_ms,
                        status,
                        request_id,
                        scope,
                        discarded_partial,
                    }),
                    _ => panic!("a one-shot call sends only Retrying events"),
                }
            }
            out
        }

        fn ten_five() -> TokenUsage {
            TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            }
        }

        fn input(n: u64) -> TokenUsage {
            TokenUsage {
                input_tokens: n,
                ..Default::default()
            }
        }

        async fn run_summarize(
            scripts: Vec<Script>,
            forward: bool,
        ) -> ((Option<String>, TokenUsage), Vec<Seen>, TokenUsage, usize) {
            let dir = tempfile::tempdir().unwrap();
            let provider = Arc::new(ScriptedProvider::new(scripts));
            let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let billed = std::sync::Mutex::new(TokenUsage::default());
            let folded = vec![Arc::new(hotl_types::Item::User {
                text: "fold me".into(),
                synthetic: None,
                images: Vec::new(),
            })];
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                summarize(&shared, &folded, forward.then_some(&tx), None, &billed),
            )
            .await
            .expect("summarize ends within 10 s");
            let billed = *billed.lock().unwrap();
            (out, drain(&mut rx), billed, provider.request_count())
        }

        #[tokio::test(flavor = "current_thread")]
        async fn summarize_forwards_each_retry_and_answers_after_one() {
            let ((text, spent), events, billed, requests) =
                run_summarize(vec![with_retry(1, reply("digest"))], true).await;
            assert!(text.expect("a digest").starts_with("digest"));
            assert_eq!(events, [seen(1, RetryScope::Summarize)]);
            assert_eq!((spent, billed, requests), (ten_five(), ten_five(), 1));
        }

        #[tokio::test(flavor = "current_thread")]
        async fn summarize_gives_up_after_two_failed_attempts_and_bills_their_partial_usage() {
            let ((text, spent), events, billed, requests) = run_summarize(
                vec![
                    vec![retrying(1), partial(3), failed()],
                    vec![retrying(2), partial(4), failed()],
                    reply("never asked"),
                ],
                true,
            )
            .await;
            assert_eq!(text, None);
            assert_eq!(
                events,
                [
                    seen(1, RetryScope::Summarize),
                    seen(2, RetryScope::Summarize)
                ]
            );
            assert_eq!((spent, billed, requests), (input(7), input(7), 2));
        }

        #[tokio::test(flavor = "current_thread")]
        async fn summarize_without_a_sink_forwards_nothing_and_retries_an_empty_reply() {
            let ((text, _), events, _, requests) =
                run_summarize(vec![with_retry(1, reply("  ")), reply("digest")], false).await;
            assert!(text.expect("a digest").starts_with("digest"));
            assert!(events.is_empty());
            assert_eq!(requests, 2);
        }

        async fn run_goal(
            scripts: Vec<Script>,
        ) -> (
            (
                Option<(hotl_context::goal::GoalVerdict, String)>,
                TokenUsage,
            ),
            Vec<Seen>,
            usize,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let provider = Arc::new(ScriptedProvider::new(scripts));
            let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                evaluate_goal(
                    &shared,
                    &[],
                    "tests pass",
                    hotl_context::goal::GoalProgress::default(),
                    &[],
                    &tx,
                ),
            )
            .await
            .expect("the evaluation ends within 10 s");
            (out, drain(&mut rx), provider.request_count())
        }

        #[tokio::test(flavor = "current_thread")]
        async fn goal_eval_forwards_each_retry_and_reads_the_verdict_after_one() {
            let ((verdict, spent), events, requests) =
                run_goal(vec![with_retry(1, reply("VERDICT: met\nREASON: green"))]).await;
            assert_eq!(
                verdict,
                Some((hotl_context::goal::GoalVerdict::Met, "green".into()))
            );
            assert_eq!(events, [seen(1, RetryScope::GoalEval)]);
            assert_eq!((spent, requests), (ten_five(), 1));
        }

        #[tokio::test(flavor = "current_thread")]
        async fn goal_eval_gives_up_after_two_attempts_and_bills_only_completed_ones() {
            let ((verdict, spent), events, requests) = run_goal(vec![
                with_retry(1, reply("no verdict here")),
                vec![retrying(2), partial(4), failed()],
                reply("VERDICT: met"),
            ])
            .await;
            assert_eq!(verdict, None);
            assert_eq!(
                events,
                [seen(1, RetryScope::GoalEval), seen(2, RetryScope::GoalEval)]
            );
            assert_eq!((spent, requests), (ten_five(), 2));
        }

        async fn run_text(
            scripts: Vec<Script>,
            forward: bool,
        ) -> ((Option<String>, TokenUsage), Vec<Seen>, usize) {
            let dir = tempfile::tempdir().unwrap();
            let provider = Arc::new(ScriptedProvider::new(scripts));
            let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                one_shot_text(
                    &shared,
                    request(),
                    forward.then_some(&tx),
                    RetryScope::Title,
                ),
            )
            .await
            .expect("the call ends within 10 s");
            (out, drain(&mut rx), provider.request_count())
        }

        #[tokio::test(flavor = "current_thread")]
        async fn one_shot_text_forwards_each_retry_and_answers_after_one() {
            let ((text, spent), events, requests) =
                run_text(vec![with_retry(1, reply("A title"))], true).await;
            assert_eq!(text.as_deref(), Some("A title"));
            assert_eq!(events, [seen(1, RetryScope::Title)]);
            assert_eq!((spent, requests), (ten_five(), 1));
        }

        #[tokio::test(flavor = "current_thread")]
        async fn one_shot_text_gives_up_after_two_attempts_and_bills_only_completed_ones() {
            let ((text, spent), events, requests) = run_text(
                vec![
                    with_retry(1, reply(" ")),
                    vec![retrying(2), partial(4), failed()],
                    reply("never asked"),
                ],
                true,
            )
            .await;
            assert_eq!(text, None);
            assert_eq!(
                events,
                [seen(1, RetryScope::Title), seen(2, RetryScope::Title)]
            );
            assert_eq!((spent, requests), (ten_five(), 2));
        }

        #[tokio::test(flavor = "current_thread")]
        async fn one_shot_text_without_a_sink_forwards_nothing() {
            let ((text, _), events, _) =
                run_text(vec![with_retry(1, reply("A title"))], false).await;
            assert_eq!(text.as_deref(), Some("A title"));
            assert!(events.is_empty());
        }

        async fn run_aside(
            scripts: Vec<Script>,
        ) -> (Result<(String, TokenUsage), String>, Vec<Seen>, usize) {
            let dir = tempfile::tempdir().unwrap();
            let provider = Arc::new(ScriptedProvider::new(scripts));
            let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                aside_sample(&shared, request(), &tx),
            )
            .await
            .expect("the aside ends within 10 s");
            (out, drain(&mut rx), provider.request_count())
        }

        #[tokio::test(flavor = "current_thread")]
        async fn aside_forwards_its_retry_and_answers_after_it() {
            let (out, events, requests) = run_aside(vec![with_retry(1, reply("42"))]).await;
            assert_eq!(out, Ok(("42".into(), ten_five())));
            assert_eq!(events, [seen(1, RetryScope::Aside)]);
            assert_eq!(requests, 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn aside_makes_one_attempt_and_reports_the_error_text() {
            let (out, events, requests) = run_aside(vec![
                vec![retrying(1), partial(4), failed()],
                reply("never asked"),
            ])
            .await;
            assert_eq!(
                out,
                Err(ProviderError::Transport("wire cut".into()).to_string())
            );
            assert_eq!(events, [seen(1, RetryScope::Aside)]);
            assert_eq!(requests, 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn aside_keeps_an_empty_answer_and_names_a_stream_that_ends_without_one() {
            let (out, _, _) = run_aside(vec![reply("")]).await;
            assert_eq!(out, Ok((String::new(), ten_five())));
            let (out, events, _) = run_aside(vec![vec![retrying(1)]]).await;
            assert_eq!(
                out,
                Err("the aside's stream ended without an answer".into())
            );
            assert_eq!(events, [seen(1, RetryScope::Aside)]);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn aside_notes_a_tool_use_stop_instead_of_running_it() {
            let (out, _, _) = run_aside(vec![ScriptedProvider::text_reply_with_stop(
                "let me look",
                hotl_types::StopReason::ToolUse,
            )])
            .await;
            assert_eq!(
                out.expect("an answer").0,
                "let me look\n(the aside wanted to run a tool — asides can't; ask in the main prompt)"
            );
        }
    }
}
