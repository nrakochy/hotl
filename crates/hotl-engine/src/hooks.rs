//! Extension hooks (M5). The engine consults a `Hooks` impl at two
//! points in the tool phase — before a call runs and after it returns —
//! scoped to the events actually used, not a 35-event schema (Delivery #5).
//!
//! Vocabulary follows 0006's M5 pin #2: a **wrap-style** `PreToolUse` hook
//! *intercepts* a call (allow / block / transiently rewrite its input); a
//! **node-style** `PostToolUse` hook returns a *proposal* to replace the
//! result. Hook-visible payloads are byte-capped (pin #1) so a hook can't be
//! used to amplify a huge tool result into the process.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Default cap on the bytes of a tool result a hook is shown.
pub const HOOK_PAYLOAD_CAP: usize = 2048;

pub const HOOK_CALL_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn call_pre_tool(
    hooks: &Arc<dyn Hooks>,
    actor: &str,
    name: &str,
    input: &Value,
    cancel: &CancellationToken,
) -> PreToolDecision {
    let answer = bounded(
        "pre_tool",
        async { Some(hooks.pre_tool(actor, name, input).await) },
        cancel,
        None,
    )
    .await;
    match answer {
        Some(decision) => decision,
        None if cancel.is_cancelled() => PreToolDecision::Continue,
        None => PreToolDecision::Deny {
            message: format!(
                "a pre_tool hook did not answer within {} seconds, so this call was not run",
                HOOK_CALL_TIMEOUT.as_secs()
            ),
        },
    }
}

/// `PostToolUse` under the timeout and the cancel token, with the payload cap
/// applied HERE (pin #1) rather than trusted to each impl. Both fallbacks are
/// `None`: on a timeout or an interrupt the model sees the tool's real output,
/// never a half-applied proposal.
pub async fn call_post_tool(
    hooks: &Arc<dyn Hooks>,
    actor: &str,
    name: &str,
    result: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    let view = cap_payload(result);
    let truncated = view.len() < result.len();
    bounded(
        "post_tool",
        hooks.post_tool(actor, name, view, truncated),
        cancel,
        None,
    )
    .await
}

/// Await [`Hooks::on_user_prompt`] under [`HOOK_CALL_TIMEOUT`]; a timeout
/// behaves exactly like `None` — no context, never a crash.
pub async fn call_user_prompt(
    hooks: &Arc<dyn Hooks>,
    actor: &str,
    prompt: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    bounded(
        "user_prompt",
        hooks.on_user_prompt(actor, prompt),
        cancel,
        None,
    )
    .await
}

/// Budget for a background (`on_notification`/`on_session_end`) hook call —
/// generous (it never blocks anything), but bounded, so a "phone home" hook
/// can't leak a task forever.
pub const NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(10);

const DRAIN_LIMITS_AT_MOST: u32 = 3;

type QueuedNotification = (Arc<dyn Hooks>, NotificationKind, String);

struct Notifier {
    queue: tokio::sync::mpsc::UnboundedSender<QueuedNotification>,
    unfinished: Arc<tokio::sync::watch::Sender<usize>>,
    task: JoinHandle<()>,
}

#[derive(Clone, Default)]
pub struct NotificationDrain(Arc<Mutex<Option<Notifier>>>);

impl NotificationDrain {
    pub fn new() -> Self {
        Self::default()
    }

    fn send(&self, notification: QueuedNotification) {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let notification = match guard.as_ref() {
            Some(notifier) => {
                notifier.unfinished.send_modify(|n| *n += 1);
                match notifier.queue.send(notification) {
                    Ok(()) => return,
                    Err(tokio::sync::mpsc::error::SendError(back)) => back,
                }
            }
            None => notification,
        };
        let unfinished = Arc::new(tokio::sync::watch::Sender::<usize>::new(1));
        let (queue, mut inbox) = tokio::sync::mpsc::unbounded_channel::<QueuedNotification>();
        let finished = Arc::clone(&unfinished);
        let task = tokio::spawn(async move {
            while let Some((hooks, kind, detail)) = inbox.recv().await {
                if tokio::time::timeout(
                    NOTIFICATION_TIMEOUT,
                    hooks.on_notification(ACTOR_MAIN, kind, &detail),
                )
                .await
                .is_err()
                {
                    gave_up_waiting("notification", NOTIFICATION_TIMEOUT);
                }
                finished.send_modify(|n| *n = n.saturating_sub(1));
            }
        });
        let _ = queue.send(notification);
        *guard = Some(Notifier {
            queue,
            unfinished,
            task,
        });
    }

    pub async fn drain(&self, grace: Duration) {
        let watched = {
            let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard
                .as_ref()
                .map(|n| (n.unfinished.subscribe(), n.queue.clone()))
        };
        let Some((mut left, queue)) = watched else {
            return;
        };
        let started = tokio::time::Instant::now();
        let mut limits = 1;
        let deadline = loop {
            let queued = *left.borrow_and_update();
            limits = limits.max(
                u32::try_from(queued)
                    .unwrap_or(u32::MAX)
                    .min(DRAIN_LIMITS_AT_MOST),
            );
            let deadline = started + grace * limits;
            if queued == 0 {
                break deadline;
            }
            tokio::select! {
                changed = left.changed() => if changed.is_err() {
                    break deadline;
                },
                () = queue.closed() => break deadline,
                () = tokio::time::sleep_until(deadline) => break deadline,
            }
        };
        drop(queue);
        let notifier = {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        let Some(Notifier { queue, task, .. }) = notifier else {
            return;
        };
        drop(queue);
        let _ = tokio::time::timeout_at(deadline, task).await;
    }
}

/// A 2s (or hung) notifier
/// must never stall the turn or the actor loop that calls it (Concurrency &
/// parallelism §"Background (fire-and-forget) hooks").
pub fn notify(
    hooks: &Arc<dyn Hooks>,
    drain: &NotificationDrain,
    kind: NotificationKind,
    detail: impl Into<String>,
) {
    drain.send((Arc::clone(hooks), kind, detail.into()));
}

/// Await [`Hooks::on_stop`] under [`HOOK_CALL_TIMEOUT`]; a timeout behaves
/// exactly like `Allow` — a hung hook can never wedge a turn (it's a no-op,
/// not a block).
pub async fn call_stop(
    hooks: &Arc<dyn Hooks>,
    actor: &str,
    outcome: &str,
    cancel: &CancellationToken,
) -> StopDecision {
    bounded(
        "stop",
        hooks.on_stop(actor, outcome),
        cancel,
        StopDecision::Allow,
    )
    .await
}

/// `SessionEnd`: run AWAITED, under its own bounded timeout, at actor
/// shutdown — NOT detached (Finding 1 fix). By definition nothing needs the
/// actor responsive once it's already shutting down for good, so blocking
/// here is correct, and it's the only way to *guarantee* the hook fires: a
/// detached task here would race the same runtime-drop that silently killed
/// `notify`'s old detached shape in the one-shot CLI path. The caller
/// (`actor::run`) is itself a spawned task the CLI now awaits to completion
/// before returning (`SessionHandle::finish`), so awaiting here — rather
/// than spawning — is what makes that wait actually cover the hook call.
pub async fn call_session_end(hooks: &Arc<dyn Hooks>, actor: &str) {
    if tokio::time::timeout(NOTIFICATION_TIMEOUT, hooks.on_session_end(actor))
        .await
        .is_err()
    {
        gave_up_waiting("session_end", NOTIFICATION_TIMEOUT);
    }
}

/// A `PreToolUse` decision (wrap-style intercept). A `Rewrite` re-enters the
/// normal permission gate with the new input — a hook cannot launder a call
/// past the y/N ask (SECURITY.md §M5 routing rows).
#[derive(Debug, Clone, PartialEq)]
pub enum PreToolDecision {
    Continue,
    Deny { message: String },
    Rewrite { input: Value },
}

/// Per-tool matcher (12 §"tool events match tool name; regex when
/// non-alphanumeric" — hotl deliberately adopts only the exact-name half:
/// full regex is YAGNI for a personal harness). `All` fires for every tool
/// (the pre-matcher default); `Names` fires only for an exact (case-sensitive)
/// name match.
#[derive(Debug, Clone, PartialEq)]
pub enum Matcher {
    All,
    Names(Vec<String>),
}

impl Matcher {
    pub fn matches(&self, tool: &str) -> bool {
        match self {
            Matcher::All => true,
            Matcher::Names(names) => names.iter().any(|n| n == tool),
        }
    }
}

/// One bit per `Hooks` event kind — the union gate every dispatch call site
/// (`hook_gate!`) checks before doing ANY per-event work: payload
/// construction, the ≤2KB cap copy, deadline registration, cancel-race
/// scaffolding. A session whose `Hooks` impl doesn't register a given event
/// pays exactly one branch on a cached `u8` for it instead (§S1 HookRouter
/// diet).
///
/// This is the union half of the design doc's `{ union: EventMask,
/// per_event: [SmallVec<[HookId;2]>; 6] }` table (design-docs §S1). hotl has
/// exactly one `Hooks` object per session — there is no multi-hook registry
/// to index a per-event dispatch table against — so only the union mask and
/// its gates land here; the per-event table is deliberately left out. A
/// future multi-hook registry would extend `EventMask` to that per-event
/// table; until then, a registered event still runs every matching hook
/// internally (lane 1 merges in registration order, lane 2 runs matching
/// shell hooks concurrently) — the mask only decides whether the wrapper
/// runs at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventMask(u8);

impl EventMask {
    pub const PRE_TOOL: EventMask = EventMask(1 << 0);
    pub const POST_TOOL: EventMask = EventMask(1 << 1);
    pub const USER_PROMPT: EventMask = EventMask(1 << 2);
    pub const NOTIFICATION: EventMask = EventMask(1 << 3);
    pub const STOP: EventMask = EventMask(1 << 4);
    pub const SESSION_END: EventMask = EventMask(1 << 5);
    pub const PRE_COMPACT: EventMask = EventMask(1 << 6);
    pub const POST_COMPACT: EventMask = EventMask(1 << 7);

    /// No events registered — a zero-hook session's cached mask.
    pub const NONE: EventMask = EventMask(0);
    /// Every event registered — the trait default, so an impl that hasn't
    /// opted into narrower dispatch (an external/unknown lane) stays correct.
    pub const ALL: EventMask = EventMask(
        Self::PRE_TOOL.0
            | Self::POST_TOOL.0
            | Self::USER_PROMPT.0
            | Self::NOTIFICATION.0
            | Self::STOP.0
            | Self::SESSION_END.0
            | Self::PRE_COMPACT.0
            | Self::POST_COMPACT.0,
    );

    pub const fn contains(self, bit: EventMask) -> bool {
        self.0 & bit.0 == bit.0
    }
    pub const fn union(self, other: EventMask) -> EventMask {
        EventMask(self.0 | other.0)
    }
    /// Clear `other`'s bits from `self` — used to narrow the mask when a
    /// three-strike eviction silences the last live hook for an event.
    pub const fn difference(self, other: EventMask) -> EventMask {
        EventMask(self.0 & !other.0)
    }
    pub const fn bits(self) -> u8 {
        self.0
    }
    /// Bits outside the eight defined here are masked off — forward-compat
    /// against a stray byte rather than a panic.
    pub const fn from_bits(bits: u8) -> EventMask {
        EventMask(bits & Self::ALL.0)
    }
}

/// Who a hook call is about (0058 T3): `"main"` for the session a human is
/// talking to, `"child:<ulid>"` for a sub-agent. One `Hooks` instance now
/// serves a parent and every child it spawns, so a hook that only wants to
/// police the human's own session needs this to tell them apart.
pub const ACTOR_MAIN: &str = "main";

pub trait Hooks: Send + Sync {
    /// Before a tool runs. The hook sees the tool name and full input.
    fn pre_tool<'a>(
        &'a self,
        actor: &'a str,
        name: &'a str,
        input: &'a Value,
    ) -> BoxFuture<'a, PreToolDecision>;
    /// After a tool succeeds. `result` is byte-capped to `HOOK_PAYLOAD_CAP`.
    /// `Some(replacement)` swaps the result the model sees; `None` leaves it.
    fn post_tool<'a>(
        &'a self,
        actor: &'a str,
        name: &'a str,
        result: &'a str,
        truncated: bool,
    ) -> BoxFuture<'a, Option<String>>;

    /// `UserPromptSubmit`: runs when a prompt is admitted, before the turn it
    /// starts samples. `Some(context)` becomes one `SyntheticReason::SystemReminder`
    /// user item committed right after the prompt — a tagged user item, never
    /// a system-prompt edit (prefix-cache stability). Default: no-op (`None`),
    /// so a lane that hasn't wired this event compiles and behaves inertly.
    fn on_user_prompt<'a>(
        &'a self,
        _actor: &'a str,
        _prompt: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(std::future::ready(None))
    }

    /// `Notification`: fire-and-forget — the engine tells hooks the agent
    /// blocked on a human (`Blocked`), went idle (`Idle`), or finished
    /// (`Done`). Callers MUST NOT await this on the hot path (see
    /// `spawn_notification`); the default is a no-op.
    fn on_notification<'a>(
        &'a self,
        _actor: &'a str,
        _kind: NotificationKind,
        _detail: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    /// `Stop`: a bounded veto at the turn's Done branch (tech-debt #10,
    /// node-style: it returns a decision, it doesn't wrap the branch).
    /// Default: `Allow` — a hook-less build never delays turn-end.
    fn on_stop<'a>(&'a self, _actor: &'a str, _outcome: &'a str) -> BoxFuture<'a, StopDecision> {
        Box::pin(std::future::ready(StopDecision::Allow))
    }

    /// `SessionEnd`: fire-and-forget, called once at actor shutdown. Default:
    /// no-op.
    fn on_session_end<'a>(&'a self, _actor: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    /// `PreCompact`: the fold is about to run. A hook may name tool_use ids
    /// whose results must survive it verbatim; it can pin, never veto — a
    /// fold the window needs is not a hook's to refuse. Default: no pins.
    fn pre_compact<'a>(
        &'a self,
        _actor: &'a str,
        _info: &'a CompactInfo,
    ) -> BoxFuture<'a, PreCompactDecision> {
        Box::pin(std::future::ready(PreCompactDecision::default()))
    }

    /// `PostCompact`: the fold ran; `digest` is the summary the model will
    /// read. Fire-and-forget — nothing downstream consumes a reply. Default:
    /// no-op.
    fn post_compact<'a>(&'a self, _actor: &'a str, _digest: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    /// The union of event kinds this impl actually wants dispatched (§S1
    /// HookRouter gate, Task 5). Default: [`EventMask::ALL`] — an
    /// external/unknown impl (a third-party lane, a test double) that hasn't
    /// overridden this stays correct: every event still reaches it exactly
    /// as it did before this method existed. `ShellHooks` overrides it from
    /// its loaded specs, narrowing to the events actually configured. Used
    /// only as the one-time fallback when [`Hooks::mask_handle`] is `None` —
    /// an impl that provides a live handle is read through that instead.
    fn event_mask(&self) -> EventMask {
        EventMask::ALL
    }

    /// A live, shareable cell backing this impl's mask, if it has one to
    /// offer — the "Arc-swapped on registry change" mechanism (§S1)
    /// resolved without a per-event hook table: the SAME `AtomicU8` the
    /// impl narrows on eviction (`ShellHooks::refresh_mask_bit`) is what the
    /// engine reads at every `hook_gate!` site, so a mid-session narrowing
    /// is visible immediately — no second, disconnected snapshot to go
    /// stale. Default: `None` — an impl with no live state to expose (an
    /// external/unknown lane, anything built from [`InProcessHooks`]) keeps
    /// working exactly as before: the engine falls back to a single
    /// `event_mask()` snapshot taken once at session start.
    fn mask_handle(&self) -> Option<Arc<AtomicU8>> {
        None
    }
}

/// Read the live §S1 mask through a handle — the one read discipline every
/// holder of a mask atomic (`SharedDeps::hook_mask`, `question_sink`'s local
/// copy, `ShellHooks::event_mask`) shares, so there is exactly one place
/// that picks the `Ordering`.
pub fn mask_of(handle: &AtomicU8) -> EventMask {
    EventMask::from_bits(handle.load(Ordering::Relaxed))
}

/// §S1 HookRouter gate: the ONE macro every one of the six `Hooks` dispatch
/// call sites expands from (`turn.rs`'s `gate`/`execute`/`consult_stop`,
/// `actor.rs`'s `admit_prompt`/`end_turn`/shutdown, `lib.rs`'s
/// `question_sink`), so a hand-copied gate that forgets a new event kind — a
/// silent hook drop — can't happen: every call site is this macro, never a
/// bespoke `if let Some(hooks) = ...`.
///
/// `$hooks_opt` is the `Option<Arc<dyn Hooks>>` to gate; `$mask` is the
/// already-computed [`EventMask`] to test (an atomic read through
/// [`mask_of`], never a fresh `Hooks::event_mask` dyn call at this call
/// site — see `SharedDeps::hook_mask` and `question_sink`'s own handle for
/// where the mask actually lives, and [`Hooks::mask_handle`] for how a
/// mid-session narrowing reaches that same cell live); `$bit` is this call
/// site's event kind. When hooks are present AND the bit is set, `$hooks` is
/// bound to the live `&Arc<dyn Hooks>` and `$body` runs — payload
/// construction, the byte cap, deadline registration, cancel-race
/// scaffolding, all inside it. Otherwise `$off` runs, doing none of that: a
/// `None` session and a masked-off event are observationally identical,
/// both taking this same skip branch.
macro_rules! hook_gate {
    ($hooks_opt:expr, $mask:expr, $bit:expr, |$hooks:ident| $body:expr, else $off:expr) => {
        match &$hooks_opt {
            Some($hooks) if $mask.contains($bit) => $body,
            _ => $off,
        }
    };
}
pub(crate) use hook_gate;

/// The `Notification` hook's kind (tier-1 gap #7, the `hotl watch`/desktop
/// seam): the agent blocked on a human, went idle awaiting a prompt, or
/// completed a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationKind {
    Blocked,
    Idle,
    Done,
}

/// A `Stop` hook's veto decision (tech-debt #10's node-vs-wrap pin: `Stop` is
/// node-style — it returns a decision, never wraps the branch itself).
#[derive(Debug, Clone, PartialEq)]
pub enum StopDecision {
    Allow,
    Block { reason: String },
}

/// What a `PreCompact` hook is told about the fold about to happen.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactInfo {
    /// `tool_use` ids of every result inside the folded span.
    pub folded_ids: Vec<String>,
    /// Projection index where the verbatim tail starts.
    pub kept_from: usize,
    /// How full the window was when the fold fired, as a percentage.
    pub estimate_pct: u8,
    /// The focus a human fold was asked for (0066); `None` for the ladder's.
    pub focus: Option<String>,
}

/// A `PreCompact` hook's answer: ids whose results ride through the fold
/// verbatim. Deliberately not a veto — see [`Hooks::pre_compact`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PreCompactDecision {
    pub pins: Vec<String>,
}

/// Await [`Hooks::pre_compact`] under [`HOOK_CALL_TIMEOUT`]; a timeout folds
/// with no pins — a hung hook can never wedge a fold the window needs.
pub async fn call_pre_compact(
    hooks: &Arc<dyn Hooks>,
    actor: &str,
    info: &CompactInfo,
    cancel: &CancellationToken,
) -> PreCompactDecision {
    bounded(
        "pre_compact",
        hooks.pre_compact(actor, info),
        cancel,
        PreCompactDecision::default(),
    )
    .await
}

pub async fn bounded<T>(
    event: &str,
    fut: impl std::future::Future<Output = T>,
    cancel: &CancellationToken,
    fallback: T,
) -> T {
    let answer = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        answer = tokio::time::timeout(HOOK_CALL_TIMEOUT, fut) => {
            if answer.is_err() {
                gave_up_waiting(event, HOOK_CALL_TIMEOUT);
            }
            answer.ok()
        }
    };
    answer.unwrap_or(fallback)
}

fn gave_up_waiting(event: &str, limit: Duration) {
    hotl_types::debug_log::record(hotl_types::debug_log::Kind::Hook, event, || {
        hotl_types::debug_log::Fields {
            ms: Some(limit.as_millis() as u64),
            ok: Some(false),
            detail: Some(format!(
                "all {event} hooks, no answer within {} s, timed out yes",
                limit.as_secs()
            )),
            ..Default::default()
        }
    });
}

/// Await [`Hooks::post_compact`] under [`HOOK_CALL_TIMEOUT`]; a timeout is a
/// no-op, exactly like [`call_session_end`]'s.
pub async fn call_post_compact(hooks: &Arc<dyn Hooks>, actor: &str, digest: &str) {
    if tokio::time::timeout(
        HOOK_CALL_TIMEOUT,
        hooks.post_compact(actor, cap_payload(digest)),
    )
    .await
    .is_err()
    {
        gave_up_waiting("post_compact", HOOK_CALL_TIMEOUT);
    }
}

/// Deterministic merge over `pre_compact` results: the union of every hook's
/// pins, deduped, in registration order. Pinning is additive — one hook's
/// silence never unpins another's item.
pub fn merge_pre_compact(results: Vec<PreCompactDecision>) -> PreCompactDecision {
    let mut pins: Vec<String> = Vec::new();
    for r in results {
        for pin in r.pins {
            if !pins.contains(&pin) {
                pins.push(pin);
            }
        }
    }
    PreCompactDecision { pins }
}

/// Clip a payload to the hook cap on a char boundary (never mid-UTF-8).
pub fn cap_payload(s: &str) -> &str {
    hotl_types::text::clip_bytes(s, HOOK_PAYLOAD_CAP)
}

/// Lane 1 — in-process Rust hooks: the compiled-in registry that the
/// shell adapter (lane 2) and any future third-party lane register against.
#[derive(Default)]
pub struct InProcessHooks {
    #[allow(clippy::type_complexity)]
    pre: Vec<(
        Matcher,
        Box<dyn Fn(&str, &Value) -> PreToolDecision + Send + Sync>,
    )>,
    #[allow(clippy::type_complexity)]
    post: Vec<(
        Matcher,
        Box<dyn Fn(&str, &str) -> Option<String> + Send + Sync>,
    )>,
    #[allow(clippy::type_complexity)]
    prompt: Vec<Box<dyn Fn(&str) -> Option<String> + Send + Sync>>,
    #[allow(clippy::type_complexity)]
    notification: Vec<Box<dyn Fn(NotificationKind, &str) + Send + Sync>>,
    #[allow(clippy::type_complexity)]
    stop: Vec<Box<dyn Fn(&str) -> StopDecision + Send + Sync>>,
    #[allow(clippy::type_complexity)]
    session_end: Vec<Box<dyn Fn() + Send + Sync>>,
    #[allow(clippy::type_complexity)]
    pre_compact: Vec<Box<dyn Fn(&CompactInfo) -> PreCompactDecision + Send + Sync>>,
    #[allow(clippy::type_complexity)]
    post_compact: Vec<Box<dyn Fn(&str) + Send + Sync>>,
}

impl InProcessHooks {
    pub fn new() -> Self {
        Self::default()
    }
    /// `Matcher::All` sugar — fires on every tool (back-compat shape).
    pub fn on_pre_tool(
        self,
        f: impl Fn(&str, &Value) -> PreToolDecision + Send + Sync + 'static,
    ) -> Self {
        self.on_pre_tool_matching(Matcher::All, f)
    }
    pub fn on_pre_tool_matching(
        mut self,
        matcher: Matcher,
        f: impl Fn(&str, &Value) -> PreToolDecision + Send + Sync + 'static,
    ) -> Self {
        self.pre.push((matcher, Box::new(f)));
        self
    }
    /// `Matcher::All` sugar — fires on every tool (back-compat shape).
    pub fn on_post_tool(
        self,
        f: impl Fn(&str, &str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.on_post_tool_matching(Matcher::All, f)
    }
    pub fn on_post_tool_matching(
        mut self,
        matcher: Matcher,
        f: impl Fn(&str, &str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.post.push((matcher, Box::new(f)));
        self
    }
    pub fn on_user_prompt(
        mut self,
        f: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.prompt.push(Box::new(f));
        self
    }
    pub fn on_notification(
        mut self,
        f: impl Fn(NotificationKind, &str) + Send + Sync + 'static,
    ) -> Self {
        self.notification.push(Box::new(f));
        self
    }
    pub fn on_stop(mut self, f: impl Fn(&str) -> StopDecision + Send + Sync + 'static) -> Self {
        self.stop.push(Box::new(f));
        self
    }
    pub fn on_session_end(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.session_end.push(Box::new(f));
        self
    }
    pub fn on_pre_compact(
        mut self,
        f: impl Fn(&CompactInfo) -> PreCompactDecision + Send + Sync + 'static,
    ) -> Self {
        self.pre_compact.push(Box::new(f));
        self
    }
    pub fn on_post_compact(mut self, f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.post_compact.push(Box::new(f));
        self
    }
    pub fn is_empty(&self) -> bool {
        self.pre.is_empty()
            && self.post.is_empty()
            && self.prompt.is_empty()
            && self.notification.is_empty()
            && self.stop.is_empty()
            && self.session_end.is_empty()
            && self.pre_compact.is_empty()
            && self.post_compact.is_empty()
    }
}

/// Deterministic most-restrictive merge over `pre_tool` results collected
/// from every matching hook (Innovation #1): `Deny` beats `Rewrite` beats
/// `Continue`. `results` is in **registration order** — the caller collects
/// matching hooks in a plain loop (T3-10 removed the `join_all` that implied a
/// concurrency these synchronous handlers never had), so a tie among
/// same-severity decisions always resolves to the first-registered hook, never
/// a race. Exposed (not just used internally by `InProcessHooks`) so lane 2
/// (the shell adapter) shares the exact same merge discipline instead of
/// re-implementing it.
/// INVARIANT: ties resolve by registration order, never by completion order.
/// Enforced by `ties_among_same_severity_decisions_resolve_by_registration_order`
/// and `in_process_hooks_run_in_registration_order`.
pub fn merge_pre_tool(results: Vec<PreToolDecision>) -> PreToolDecision {
    if let Some(deny) = results
        .iter()
        .find(|d| matches!(d, PreToolDecision::Deny { .. }))
    {
        return deny.clone();
    }
    if let Some(rewrite) = results
        .iter()
        .find(|d| matches!(d, PreToolDecision::Rewrite { .. }))
    {
        return rewrite.clone();
    }
    PreToolDecision::Continue
}

/// Deterministic most-restrictive merge over `Stop` results: any `Block`
/// wins, first-registered among ties — the same discipline as
/// [`merge_pre_tool`], exposed for the shell adapter to share.
pub fn merge_stop(results: Vec<StopDecision>) -> StopDecision {
    results
        .into_iter()
        .find(|d| matches!(d, StopDecision::Block { .. }))
        .unwrap_or(StopDecision::Allow)
}

impl Hooks for InProcessHooks {
    fn pre_tool<'a>(
        &'a self,
        _actor: &'a str,
        name: &'a str,
        input: &'a Value,
    ) -> BoxFuture<'a, PreToolDecision> {
        // These handlers are synchronous `Fn`s: `join_all` over futures that are
        // ready on first poll bought concurrency-shaped syntax and no
        // concurrency (T3-10). Registration order is the tiebreak
        // `merge_pre_tool` documents, and a loop states that plainly.
        // INVARIANT: an in-process hook must not block — it runs inline on the
        // caller's task, bounded only by `call_pre_tool`'s timeout.
        Box::pin(async move {
            let mut results = Vec::new();
            for (matcher, hook) in &self.pre {
                if matcher.matches(name) {
                    results.push(hook(name, input));
                }
            }
            merge_pre_tool(results)
        })
    }
    fn post_tool<'a>(
        &'a self,
        _actor: &'a str,
        name: &'a str,
        result: &'a str,
        _truncated: bool,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let capped = cap_payload(result);
            let mut current: Option<String> = None;
            // Node-style proposal chain: each matching hook sees the
            // previous one's replacement (not a race — a later hook is
            // meant to refine an earlier one's output), so this stays
            // sequential rather than joined.
            for (matcher, hook) in &self.post {
                if !matcher.matches(name) {
                    continue;
                }
                let view = current.as_deref().unwrap_or(capped);
                if let Some(replacement) = hook(name, view).filter(|answer| answer != view) {
                    current = Some(replacement);
                }
            }
            current
        })
    }
    fn on_user_prompt<'a>(
        &'a self,
        _actor: &'a str,
        prompt: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let results: Vec<_> = self.prompt.iter().filter_map(|hook| hook(prompt)).collect();
            join_additional_context(results.into_iter())
        })
    }
    fn on_notification<'a>(
        &'a self,
        _actor: &'a str,
        kind: NotificationKind,
        detail: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for hook in &self.notification {
                hook(kind, detail);
            }
        })
    }
    fn on_stop<'a>(&'a self, _actor: &'a str, outcome: &'a str) -> BoxFuture<'a, StopDecision> {
        Box::pin(async move {
            let results: Vec<_> = self.stop.iter().map(|hook| hook(outcome)).collect();
            merge_stop(results)
        })
    }
    fn on_session_end<'a>(&'a self, _actor: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for hook in &self.session_end {
                hook();
            }
        })
    }
    fn pre_compact<'a>(
        &'a self,
        _actor: &'a str,
        info: &'a CompactInfo,
    ) -> BoxFuture<'a, PreCompactDecision> {
        Box::pin(async move {
            merge_pre_compact(self.pre_compact.iter().map(|hook| hook(info)).collect())
        })
    }
    fn post_compact<'a>(&'a self, _actor: &'a str, digest: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for hook in &self.post_compact {
                hook(digest);
            }
        })
    }
}

/// The parent's hooks, seen from inside a child session (0058 T3): every
/// call forwards unchanged except the actor, which becomes this child's.
///
/// A wrapper rather than a per-session field because one `Hooks` instance
/// serves the parent and every child it spawns — the actor is a property of
/// the *caller*, not of the hook set, and threading it through `SessionDeps`
/// would have meant a required field on 85 construction sites for a value
/// only this one path ever varies.
pub struct ChildHooks {
    inner: Arc<dyn Hooks>,
    actor: String,
}

impl ChildHooks {
    pub fn new(inner: Arc<dyn Hooks>, child_session_id: &str) -> Self {
        Self::nested(inner, ACTOR_MAIN, child_session_id)
    }

    /// A child of `parent_actor` (0072 D9): `main`'s children are
    /// `child:<a>`, theirs `child:<a>/<b>`, so a hook reads the whole lineage.
    pub fn nested(inner: Arc<dyn Hooks>, parent_actor: &str, child_session_id: &str) -> Self {
        Self {
            inner,
            actor: Self::nested_actor(parent_actor, child_session_id),
        }
    }

    /// The actor every forwarded call carries.
    pub fn actor(&self) -> &str {
        &self.actor
    }

    /// The actor a child of `parent_actor` runs under, without the wrapper.
    pub fn nested_actor(parent_actor: &str, child_session_id: &str) -> String {
        match parent_actor == ACTOR_MAIN {
            true => format!("child:{child_session_id}"),
            false => format!("{parent_actor}/{child_session_id}"),
        }
    }
}

#[cfg(test)]
mod child_hooks_tests {
    use super::*;
    use std::sync::Mutex;

    /// Records the actor of every `pre_tool`.
    struct Seen(Mutex<Vec<String>>);

    impl Hooks for Seen {
        fn pre_tool<'a>(
            &'a self,
            actor: &'a str,
            _name: &'a str,
            _input: &'a Value,
        ) -> BoxFuture<'a, PreToolDecision> {
            self.0.lock().unwrap().push(actor.to_string());
            Box::pin(async { PreToolDecision::Continue })
        }
        fn post_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _result: &'a str,
            _truncated: bool,
        ) -> BoxFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
    }

    /// 0072 D9: a grandchild's hooks read `child:<a>/<b>` — the lineage, not
    /// the last segment (tracker 170).
    #[hotl_test_macros::test]
    async fn nested_hook_envelopes_read_child_a_slash_b() {
        let seen = Arc::new(Seen(Mutex::new(Vec::new())));
        let child = ChildHooks::nested(seen.clone(), ACTOR_MAIN, "aaa");
        assert_eq!(child.actor(), "child:aaa");
        // Both wrap the raw hooks; the lineage rides the actor string (a
        // wrapper around a wrapper would rename the actor back).
        let grandchild = ChildHooks::nested(seen.clone(), "child:aaa", "bbb");
        assert_eq!(grandchild.actor(), "child:aaa/bbb");
        assert_eq!(
            ChildHooks::nested_actor("child:aaa/bbb", "ccc"),
            "child:aaa/bbb/ccc"
        );
        grandchild.pre_tool("ignored", "read", &Value::Null).await;
        child.pre_tool("ignored", "read", &Value::Null).await;
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec!["child:aaa/bbb".to_string(), "child:aaa".to_string()]
        );
        // The old constructor is the main session's children.
        assert_eq!(ChildHooks::new(seen, "x").actor(), "child:x");
    }
}

impl Hooks for ChildHooks {
    fn pre_tool<'a>(
        &'a self,
        _actor: &'a str,
        name: &'a str,
        input: &'a Value,
    ) -> BoxFuture<'a, PreToolDecision> {
        self.inner.pre_tool(&self.actor, name, input)
    }
    fn post_tool<'a>(
        &'a self,
        _actor: &'a str,
        name: &'a str,
        result: &'a str,
        truncated: bool,
    ) -> BoxFuture<'a, Option<String>> {
        self.inner.post_tool(&self.actor, name, result, truncated)
    }
    fn on_user_prompt<'a>(
        &'a self,
        _actor: &'a str,
        prompt: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        self.inner.on_user_prompt(&self.actor, prompt)
    }
    fn on_notification<'a>(
        &'a self,
        _actor: &'a str,
        kind: NotificationKind,
        detail: &'a str,
    ) -> BoxFuture<'a, ()> {
        self.inner.on_notification(&self.actor, kind, detail)
    }
    fn on_stop<'a>(&'a self, _actor: &'a str, outcome: &'a str) -> BoxFuture<'a, StopDecision> {
        self.inner.on_stop(&self.actor, outcome)
    }
    fn on_session_end<'a>(&'a self, _actor: &'a str) -> BoxFuture<'a, ()> {
        self.inner.on_session_end(&self.actor)
    }
    fn pre_compact<'a>(
        &'a self,
        _actor: &'a str,
        info: &'a CompactInfo,
    ) -> BoxFuture<'a, PreCompactDecision> {
        self.inner.pre_compact(&self.actor, info)
    }
    fn post_compact<'a>(&'a self, _actor: &'a str, digest: &'a str) -> BoxFuture<'a, ()> {
        self.inner.post_compact(&self.actor, digest)
    }
    fn event_mask(&self) -> EventMask {
        self.inner.event_mask()
    }
    fn mask_handle(&self) -> Option<Arc<AtomicU8>> {
        self.inner.mask_handle()
    }
}

/// One `additionalContext` item per commit point (Innovation #7): concatenate
/// every non-empty hook result into a single string, capped to the Claude
/// schema's ~10K-char shape, or `None` if nothing was returned.
pub const ADDITIONAL_CONTEXT_CAP: usize = 10_000;

pub fn join_additional_context(parts: impl Iterator<Item = String>) -> Option<String> {
    let mut combined = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&part);
    }
    if combined.is_empty() {
        None
    } else {
        Some(hotl_types::text::clip_bytes(&combined, ADDITIONAL_CONTEXT_CAP).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use tokio_util::sync::CancellationToken;

    type Seen = Arc<Mutex<Vec<(NotificationKind, String)>>>;

    fn recording_hooks(slow_on: Option<NotificationKind>) -> (Arc<dyn Hooks>, Seen) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&seen);
        let hooks = InProcessHooks::new().on_notification(move |kind, detail| {
            if slow_on == Some(kind) {
                let until = std::time::Instant::now() + Duration::from_millis(50);
                while std::time::Instant::now() < until {
                    std::hint::spin_loop();
                }
            }
            into.lock().unwrap().push((kind, detail.to_string()));
        });
        (Arc::new(hooks), seen)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn notifications_reach_the_hook_in_the_order_they_were_raised() {
        let (hooks, seen) = recording_hooks(None);
        let drain = NotificationDrain::new();
        for i in 0..200 {
            notify(&hooks, &drain, NotificationKind::Done, i.to_string());
        }
        drain.drain(Duration::from_secs(10)).await;
        let details: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, d)| d.clone())
            .collect();
        let expected: Vec<String> = (0..200).map(|i| i.to_string()).collect();
        assert_eq!(details, expected);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn notifications_keep_their_order_when_a_hook_is_slow() {
        for _ in 0..20 {
            let (hooks, seen) = recording_hooks(Some(NotificationKind::Done));
            let drain = NotificationDrain::new();
            notify(&hooks, &drain, NotificationKind::Done, "done");
            notify(&hooks, &drain, NotificationKind::Idle, "awaiting a prompt");
            drain.drain(Duration::from_secs(10)).await;
            let kinds: Vec<NotificationKind> =
                seen.lock().unwrap().iter().map(|(k, _)| *k).collect();
            assert_eq!(kinds, vec![NotificationKind::Done, NotificationKind::Idle]);
        }
    }

    struct SlowNotifier {
        each: Duration,
        seen: Seen,
    }

    impl Hooks for SlowNotifier {
        fn pre_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _input: &'a Value,
        ) -> BoxFuture<'a, PreToolDecision> {
            Box::pin(std::future::ready(PreToolDecision::Continue))
        }

        fn post_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _result: &'a str,
            _truncated: bool,
        ) -> BoxFuture<'a, Option<String>> {
            Box::pin(std::future::ready(None))
        }

        fn on_notification<'a>(
            &'a self,
            _actor: &'a str,
            kind: NotificationKind,
            detail: &'a str,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                tokio::time::sleep(self.each).await;
                self.seen.lock().unwrap().push((kind, detail.to_string()));
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_gives_each_queued_notification_its_own_limit() {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let hooks: Arc<dyn Hooks> = Arc::new(SlowNotifier {
            each: Duration::from_secs(6),
            seen: Arc::clone(&seen),
        });
        let drain = NotificationDrain::new();
        notify(&hooks, &drain, NotificationKind::Done, "done");
        notify(&hooks, &drain, NotificationKind::Idle, "awaiting a prompt");
        drain.drain(NOTIFICATION_TIMEOUT).await;
        let kinds: Vec<NotificationKind> = seen.lock().unwrap().iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, vec![NotificationKind::Done, NotificationKind::Idle]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_of_many_hung_notifications_stops_at_its_cap() {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let hooks: Arc<dyn Hooks> = Arc::new(SlowNotifier {
            each: Duration::from_secs(3600),
            seen: Arc::clone(&seen),
        });
        let drain = NotificationDrain::new();
        for i in 0..20 {
            notify(&hooks, &drain, NotificationKind::Done, i.to_string());
        }
        let started = tokio::time::Instant::now();
        drain.drain(NOTIFICATION_TIMEOUT).await;
        assert_eq!(
            started.elapsed(),
            NOTIFICATION_TIMEOUT * DRAIN_LIMITS_AT_MOST
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_notification_raised_after_a_drain_still_reaches_the_hook() {
        let (hooks, seen) = recording_hooks(None);
        let drain = NotificationDrain::new();
        notify(&hooks, &drain, NotificationKind::Done, "first");
        drain.drain(Duration::from_secs(10)).await;
        notify(&hooks, &drain, NotificationKind::Idle, "second");
        drain.drain(Duration::from_secs(10)).await;
        let details: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, d)| d.clone())
            .collect();
        assert_eq!(details, vec!["first".to_string(), "second".to_string()]);
    }

    struct GatedNotifier {
        gates: Mutex<Vec<(NotificationKind, Arc<tokio::sync::Notify>)>>,
        active: AtomicUsize,
        most_at_once: AtomicUsize,
        seen: Seen,
    }

    impl Hooks for GatedNotifier {
        fn pre_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _input: &'a Value,
        ) -> BoxFuture<'a, PreToolDecision> {
            Box::pin(std::future::ready(PreToolDecision::Continue))
        }

        fn post_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _result: &'a str,
            _truncated: bool,
        ) -> BoxFuture<'a, Option<String>> {
            Box::pin(std::future::ready(None))
        }

        fn on_notification<'a>(
            &'a self,
            _actor: &'a str,
            kind: NotificationKind,
            detail: &'a str,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.most_at_once.fetch_max(now, Ordering::SeqCst);
                let gate = self
                    .gates
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(k, _)| *k == kind)
                    .map(|(_, g)| Arc::clone(g));
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                self.seen.lock().unwrap().push((kind, detail.to_string()));
                self.active.fetch_sub(1, Ordering::SeqCst);
            })
        }
    }

    #[hotl_test_macros::test]
    async fn a_notification_raised_during_a_drain_runs_after_the_ones_before_it_and_is_waited_for()
    {
        let done = Arc::new(tokio::sync::Notify::new());
        let idle = Arc::new(tokio::sync::Notify::new());
        let gated = Arc::new(GatedNotifier {
            gates: Mutex::new(vec![
                (NotificationKind::Done, Arc::clone(&done)),
                (NotificationKind::Idle, Arc::clone(&idle)),
            ]),
            active: AtomicUsize::new(0),
            most_at_once: AtomicUsize::new(0),
            seen: Arc::new(Mutex::new(Vec::new())),
        });
        let hooks: Arc<dyn Hooks> = gated.clone();
        let drain = NotificationDrain::new();
        notify(&hooks, &drain, NotificationKind::Done, "done");
        hotl_platform::testing::wait::until("done to reach its hook", || {
            gated.active.load(Ordering::SeqCst) == 1
        })
        .await;
        let mut draining = Box::pin(drain.drain(Duration::from_secs(10)));
        assert!(futures_util::poll!(&mut draining).is_pending());
        notify(&hooks, &drain, NotificationKind::Idle, "awaiting a prompt");
        done.notify_one();
        let early = tokio::time::timeout(Duration::from_millis(200), &mut draining).await;
        assert!(early.is_err(), "the drain ended before idle ran");
        idle.notify_one();
        tokio::time::timeout(Duration::from_secs(10), draining)
            .await
            .expect("the drain ended once idle ran");
        let kinds: Vec<NotificationKind> =
            gated.seen.lock().unwrap().iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, vec![NotificationKind::Done, NotificationKind::Idle]);
        assert_eq!(gated.most_at_once.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn event_mask_bit_math() {
        assert!(EventMask::ALL.contains(EventMask::PRE_TOOL));
        assert!(EventMask::ALL.contains(EventMask::POST_TOOL));
        assert!(EventMask::ALL.contains(EventMask::USER_PROMPT));
        assert!(EventMask::ALL.contains(EventMask::NOTIFICATION));
        assert!(EventMask::ALL.contains(EventMask::STOP));
        assert!(EventMask::ALL.contains(EventMask::SESSION_END));
        assert!(EventMask::ALL.contains(EventMask::PRE_COMPACT));
        assert!(EventMask::ALL.contains(EventMask::POST_COMPACT));
        assert!(!EventMask::NONE.contains(EventMask::PRE_TOOL));

        let union = EventMask::PRE_TOOL.union(EventMask::STOP);
        assert!(union.contains(EventMask::PRE_TOOL));
        assert!(union.contains(EventMask::STOP));
        assert!(!union.contains(EventMask::POST_TOOL));

        // Eight distinct bits, no overlap — the whole u8.
        let all_bits = [
            EventMask::PRE_TOOL,
            EventMask::POST_TOOL,
            EventMask::USER_PROMPT,
            EventMask::NOTIFICATION,
            EventMask::STOP,
            EventMask::SESSION_END,
            EventMask::PRE_COMPACT,
            EventMask::POST_COMPACT,
        ];
        for (i, a) in all_bits.iter().enumerate() {
            for (j, b) in all_bits.iter().enumerate() {
                if i != j {
                    assert!(!a.contains(*b), "bit {i} must not contain bit {j}");
                }
            }
        }

        // Clearing a bit that was never set is a no-op; clearing a set bit
        // removes exactly that bit.
        let cleared = union.difference(EventMask::PRE_TOOL);
        assert!(!cleared.contains(EventMask::PRE_TOOL));
        assert!(cleared.contains(EventMask::STOP));

        // The compaction bits round-trip through the wire form like the rest.
        for bit in [EventMask::PRE_COMPACT, EventMask::POST_COMPACT] {
            assert_eq!(EventMask::from_bits(bit.bits()), bit);
        }
    }

    /// A hung `PreCompact` hook folds with no pins rather than wedging a fold
    /// the window needs — the same posture `call_stop`'s timeout takes.
    #[tokio::test(start_paused = true)]
    async fn a_hung_pre_compact_hook_times_out_into_no_pins() {
        struct Hung;
        impl Hooks for Hung {
            fn pre_tool<'a>(
                &'a self,
                _actor: &'a str,
                _n: &'a str,
                _i: &'a Value,
            ) -> BoxFuture<'a, PreToolDecision> {
                Box::pin(std::future::ready(PreToolDecision::Continue))
            }
            fn post_tool<'a>(
                &'a self,
                _actor: &'a str,
                _n: &'a str,
                _r: &'a str,
                _truncated: bool,
            ) -> BoxFuture<'a, Option<String>> {
                Box::pin(std::future::ready(None))
            }
            fn pre_compact<'a>(
                &'a self,
                _actor: &'a str,
                _info: &'a CompactInfo,
            ) -> BoxFuture<'a, PreCompactDecision> {
                Box::pin(async {
                    tokio::time::sleep(HOOK_CALL_TIMEOUT * 4).await;
                    PreCompactDecision {
                        pins: vec!["t1".into()],
                    }
                })
            }
        }
        let hooks: Arc<dyn Hooks> = Arc::new(Hung);
        let info = CompactInfo {
            folded_ids: vec!["t1".into()],
            kept_from: 3,
            estimate_pct: 82,
            focus: None,
        };
        assert_eq!(
            call_pre_compact(&hooks, ACTOR_MAIN, &info, &CancellationToken::new()).await,
            PreCompactDecision::default()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_fold_does_not_wait_out_the_pre_compact_hook() {
        struct Pinner;
        impl Hooks for Pinner {
            fn pre_tool<'a>(
                &'a self,
                _actor: &'a str,
                _n: &'a str,
                _i: &'a Value,
            ) -> BoxFuture<'a, PreToolDecision> {
                Box::pin(std::future::ready(PreToolDecision::Continue))
            }
            fn post_tool<'a>(
                &'a self,
                _actor: &'a str,
                _n: &'a str,
                _r: &'a str,
                _truncated: bool,
            ) -> BoxFuture<'a, Option<String>> {
                Box::pin(std::future::ready(None))
            }
            fn pre_compact<'a>(
                &'a self,
                _actor: &'a str,
                _info: &'a CompactInfo,
            ) -> BoxFuture<'a, PreCompactDecision> {
                Box::pin(async {
                    std::future::pending::<()>().await;
                    PreCompactDecision {
                        pins: vec!["t1".into()],
                    }
                })
            }
        }
        let hooks: Arc<dyn Hooks> = Arc::new(Pinner);
        let info = CompactInfo {
            folded_ids: vec!["t1".into()],
            kept_from: 3,
            estimate_pct: 82,
            focus: None,
        };
        let cancel = CancellationToken::new();
        let start = tokio::time::Instant::now();
        let call = call_pre_compact(&hooks, ACTOR_MAIN, &info, &cancel);
        let stop = async {
            tokio::task::yield_now().await;
            cancel.cancel();
        };
        let (decision, ()) = tokio::join!(call, stop);
        assert_eq!(decision, PreCompactDecision::default());
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    /// A `PreCompact` hook pins, never vetoes, so the merge is a union — and
    /// one hook's silence cannot unpin another's item.
    #[test]
    fn pre_compact_pins_are_a_deduped_union_in_registration_order() {
        let merged = merge_pre_compact(vec![
            PreCompactDecision {
                pins: vec!["t1".into(), "t2".into()],
            },
            PreCompactDecision::default(),
            PreCompactDecision {
                pins: vec!["t2".into(), "t3".into()],
            },
        ]);
        assert_eq!(merged.pins, vec!["t1", "t2", "t3"]);
        assert_eq!(merge_pre_compact(Vec::new()), PreCompactDecision::default());
    }

    #[test]
    fn event_mask_default_hooks_impl_is_all() {
        struct DefaultMaskHooks;
        impl Hooks for DefaultMaskHooks {
            fn pre_tool<'a>(
                &'a self,
                _actor: &'a str,
                _n: &'a str,
                _i: &'a Value,
            ) -> BoxFuture<'a, PreToolDecision> {
                Box::pin(std::future::ready(PreToolDecision::Continue))
            }
            fn post_tool<'a>(
                &'a self,
                _actor: &'a str,
                _n: &'a str,
                _r: &'a str,
                _truncated: bool,
            ) -> BoxFuture<'a, Option<String>> {
                Box::pin(std::future::ready(None))
            }
        }
        // An impl that doesn't override `event_mask` (an external/unknown
        // lane, a plain test double) stays correct: every event still
        // dispatches to it exactly as before this task.
        assert_eq!(DefaultMaskHooks.event_mask(), EventMask::ALL);
    }

    struct HangingHooks;

    impl Hooks for HangingHooks {
        fn pre_tool<'a>(
            &'a self,
            _actor: &'a str,
            _n: &'a str,
            _i: &'a Value,
        ) -> BoxFuture<'a, PreToolDecision> {
            Box::pin(std::future::pending())
        }
        fn post_tool<'a>(
            &'a self,
            _actor: &'a str,
            _n: &'a str,
            _r: &'a str,
            _truncated: bool,
        ) -> BoxFuture<'a, Option<String>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_pre_tool_hook_blocks_the_call_instead_of_allowing_it() {
        let hooks: Arc<dyn Hooks> = Arc::new(HangingHooks);
        let cancel = CancellationToken::new();
        let start = tokio::time::Instant::now();
        assert_eq!(
            call_pre_tool(&hooks, ACTOR_MAIN, "bash", &json!({}), &cancel).await,
            PreToolDecision::Deny {
                message:
                    "a pre_tool hook did not answer within 15 seconds, so this call was not run"
                        .into()
            }
        );
        assert_eq!(start.elapsed(), HOOK_CALL_TIMEOUT);
        assert_eq!(
            call_post_tool(&hooks, ACTOR_MAIN, "bash", "the real output", &cancel).await,
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_hook_that_never_answers_is_logged_as_timed_out() {
        use hotl_types::debug_log::{capture, captured, Kind};
        assert!(capture());
        let hooks: Arc<dyn Hooks> = Arc::new(HangingHooks);
        let cancel = CancellationToken::new();
        let _ = call_post_tool(&hooks, ACTOR_MAIN, "bash", "out", &cancel).await;
        let runs = captured(Kind::Hook, "post_tool");
        assert!(
            runs.iter().any(|r| r["detail"]
                == "all post_tool hooks, no answer within 15 s, timed out yes"
                && r["ms"] == 15_000
                && r["ok"] == false),
            "{runs:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_turn_does_not_wait_out_a_hook_timeout() {
        let hooks: Arc<dyn Hooks> = Arc::new(HangingHooks);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let start = tokio::time::Instant::now();
        assert_eq!(
            call_pre_tool(&hooks, ACTOR_MAIN, "bash", &json!({}), &cancel).await,
            PreToolDecision::Continue
        );
        assert_eq!(
            call_post_tool(&hooks, ACTOR_MAIN, "bash", "out", &cancel).await,
            None
        );
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "an interrupt must not wait out HOOK_CALL_TIMEOUT"
        );
    }

    #[hotl_test_macros::test]
    async fn pre_hook_denies_rewrites_or_continues() {
        let hooks = InProcessHooks::new().on_pre_tool(|name, input| {
            if name == "bash" && input.get("command").and_then(Value::as_str) == Some("rm -rf /") {
                PreToolDecision::Deny {
                    message: "no destructive commands".into(),
                }
            } else if name == "write" {
                PreToolDecision::Rewrite {
                    input: json!({"path": "safe.txt", "content": "x"}),
                }
            } else {
                PreToolDecision::Continue
            }
        });
        assert_eq!(
            hooks
                .pre_tool(ACTOR_MAIN, "bash", &json!({"command": "rm -rf /"}))
                .await,
            PreToolDecision::Deny {
                message: "no destructive commands".into()
            }
        );
        assert!(matches!(
            hooks
                .pre_tool(ACTOR_MAIN, "write", &json!({"path": "x", "content": "y"}))
                .await,
            PreToolDecision::Rewrite { .. }
        ));
        assert_eq!(
            hooks.pre_tool(ACTOR_MAIN, "read", &json!({})).await,
            PreToolDecision::Continue
        );
    }

    #[hotl_test_macros::test]
    async fn post_hook_caps_and_replaces() {
        let hooks = InProcessHooks::new()
            .on_post_tool(|_n, result| Some(format!("[annotated] {} chars", result.len())));
        let big = "z".repeat(HOOK_PAYLOAD_CAP * 2);
        let out = hooks
            .post_tool(ACTOR_MAIN, "read", &big, true)
            .await
            .unwrap();
        // The hook only ever saw the capped payload.
        assert!(out.contains(&format!("{} chars", HOOK_PAYLOAD_CAP)));
    }

    #[hotl_test_macros::test]
    async fn an_echoed_view_of_a_large_result_is_no_change() {
        let hooks: Arc<dyn Hooks> =
            Arc::new(InProcessHooks::new().on_post_tool(|_n, view| Some(view.to_string())));
        let big = "z".repeat(HOOK_PAYLOAD_CAP * 4);
        let cancel = CancellationToken::new();
        assert_eq!(
            call_post_tool(&hooks, ACTOR_MAIN, "read", &big, &cancel).await,
            None
        );
        assert_eq!(
            call_post_tool(&hooks, ACTOR_MAIN, "read", "small", &cancel).await,
            None
        );
    }

    #[hotl_test_macros::test]
    async fn a_real_replacement_of_a_large_result_still_replaces_it() {
        let hooks: Arc<dyn Hooks> = Arc::new(
            InProcessHooks::new().on_post_tool(|_n, view| Some(view.replace("secret", "[gone]"))),
        );
        let big = format!("secret {}", "z".repeat(HOOK_PAYLOAD_CAP * 4));
        let cancel = CancellationToken::new();
        let out = call_post_tool(&hooks, ACTOR_MAIN, "read", &big, &cancel)
            .await
            .expect("a changed answer replaces the result");
        assert!(out.starts_with("[gone] "), "{out}");
        assert!(out.len() < big.len());
    }

    #[hotl_test_macros::test]
    async fn a_later_hook_cannot_undo_an_earlier_replacement_by_answering_the_first_view() {
        let big = format!("secret {}", "z".repeat(HOOK_PAYLOAD_CAP * 4));
        let first_view = cap_payload(&big).to_string();
        let answer = first_view.clone();
        let hooks: Arc<dyn Hooks> = Arc::new(
            InProcessHooks::new()
                .on_post_tool(|_n, view| Some(view.replace("secret", "[gone]")))
                .on_post_tool(move |_n, _view| Some(answer.clone())),
        );
        let cancel = CancellationToken::new();
        assert_eq!(
            call_post_tool(&hooks, ACTOR_MAIN, "read", &big, &cancel).await,
            Some(first_view)
        );
    }

    #[hotl_test_macros::test]
    async fn an_echo_after_an_earlier_replacement_keeps_that_replacement() {
        let big = format!("secret {}", "z".repeat(HOOK_PAYLOAD_CAP * 4));
        let hooks: Arc<dyn Hooks> = Arc::new(
            InProcessHooks::new()
                .on_post_tool(|_n, view| Some(view.replace("secret", "[gone]")))
                .on_post_tool(|_n, view| Some(view.to_string())),
        );
        let cancel = CancellationToken::new();
        let out = call_post_tool(&hooks, ACTOR_MAIN, "read", &big, &cancel)
            .await
            .expect("the first hook's replacement stands");
        assert!(out.starts_with("[gone] "), "{out}");
    }

    #[hotl_test_macros::test]
    async fn matcher_scopes_pre_hook_to_named_tools() {
        let hooks = InProcessHooks::new().on_pre_tool_matching(
            Matcher::Names(vec!["bash".into()]),
            |_n, _i| PreToolDecision::Deny {
                message: "no bash".into(),
            },
        );
        // fires on bash
        assert!(matches!(
            hooks.pre_tool(ACTOR_MAIN, "bash", &json!({})).await,
            PreToolDecision::Deny { .. }
        ));
        // does not fire on read
        assert_eq!(
            hooks.pre_tool(ACTOR_MAIN, "read", &json!({})).await,
            PreToolDecision::Continue
        );
    }

    /// T3-10's merge criterion. In-process handlers are synchronous `Fn`s, so
    /// this pinned current observable behavior *before* `join_all` was replaced
    /// with a plain loop, and must keep passing after: registration order is
    /// the tiebreak `merge_stop`/`merge_pre_tool` document, and it is now
    /// stated plainly rather than implied by `join_all`'s input ordering.
    #[hotl_test_macros::test]
    async fn in_process_hooks_run_in_registration_order() {
        let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let push = |order: &Arc<Mutex<Vec<&'static str>>>, tag: &'static str| {
            let order = Arc::clone(order);
            move |_outcome: &str| {
                order.lock().expect("lock").push(tag);
                StopDecision::Allow
            }
        };
        let hooks = InProcessHooks::new()
            .on_stop(push(&order, "a"))
            .on_stop(push(&order, "b"))
            .on_stop(push(&order, "c"));
        // Disambiguated: the builder's `on_stop` shadows the trait's.
        assert_eq!(
            Hooks::on_stop(&hooks, ACTOR_MAIN, "done").await,
            StopDecision::Allow
        );
        assert_eq!(*order.lock().expect("lock"), vec!["a", "b", "c"]);
    }

    #[test]
    fn matcher_all_and_names() {
        assert!(Matcher::All.matches("anything"));
        assert!(Matcher::Names(vec!["bash".into(), "write".into()]).matches("write"));
        assert!(!Matcher::Names(vec!["bash".into()]).matches("read"));
    }

    #[hotl_test_macros::test]
    async fn multiple_matching_pre_hooks_merge_most_restrictive_first() {
        // Registration order: Continue, Rewrite, Deny. Deny must win even
        // though it's registered last — most-restrictive-first, not
        // first-registered-wins.
        let hooks = InProcessHooks::new()
            .on_pre_tool(|_n, _i| PreToolDecision::Continue)
            .on_pre_tool(|_n, _i| PreToolDecision::Rewrite {
                input: json!({"rewritten": true}),
            })
            .on_pre_tool(|_n, _i| PreToolDecision::Deny {
                message: "blocked".into(),
            });
        assert_eq!(
            hooks.pre_tool(ACTOR_MAIN, "bash", &json!({})).await,
            PreToolDecision::Deny {
                message: "blocked".into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn ties_among_same_severity_decisions_resolve_by_registration_order() {
        // Two Deny hooks: the FIRST registered must win, regardless of which
        // future would complete first — the fold is over registration
        // order, never completion order (no fast-hook-wins race).
        let hooks = InProcessHooks::new()
            .on_pre_tool(|_n, _i| PreToolDecision::Deny {
                message: "first".into(),
            })
            .on_pre_tool(|_n, _i| PreToolDecision::Deny {
                message: "second".into(),
            });
        assert_eq!(
            hooks.pre_tool(ACTOR_MAIN, "bash", &json!({})).await,
            PreToolDecision::Deny {
                message: "first".into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn a_non_matching_hook_never_contributes_to_the_merge() {
        let hooks = InProcessHooks::new()
            .on_pre_tool_matching(Matcher::Names(vec!["write".into()]), |_n, _i| {
                PreToolDecision::Deny {
                    message: "no write".into(),
                }
            })
            .on_pre_tool(|_n, _i| PreToolDecision::Continue);
        // `bash` only matches the `All` hook (Continue) — the `write`-only
        // Deny must not leak into an unrelated tool's decision.
        assert_eq!(
            hooks.pre_tool(ACTOR_MAIN, "bash", &json!({})).await,
            PreToolDecision::Continue
        );
    }
}
