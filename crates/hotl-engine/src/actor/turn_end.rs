use super::*;

/// Consecutive not-yet verdicts with no tool executed before the loop pauses
/// (0051 G1, OD2) — Claude Code's Stop-hook block cap, and the same number
/// `TURN_EXTENSION_MAX` bounds a single turn's nudges by.
pub(super) const GOAL_STALL_TURNS: u32 = 8;

/// Wall-clock bound on the inline goal evaluation — the same posture as
/// [`COMPACT_SUMMARIZE_TIMEOUT`] (the actor's loop blocks for its duration,
/// and admission blocking during the call is its serialization working as
/// designed); on expiry the gate fails open rather than wedging.
pub(super) const GOAL_EVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The mutable session state `on_turn_finished` threads back into the loop.
pub(super) struct TurnFinishedCtx<'a> {
    pub(super) shared: &'a Arc<SharedDeps>,
    /// Whether steers are held for release right now — a gate clause of the
    /// fast admission path (0033 Task 10).
    pub(super) steers_held: bool,
    pub(super) log: &'a mut SessionLog,
    pub(super) head: &'a mut Head,
    pub(super) pipeline: &'a mut Pipeline,
    pub(super) queue: &'a mut VecDeque<QueuedPrompt>,
    pub(super) running: &'a mut bool,
    pub(super) carry_usage: &'a mut TokenUsage,
    /// `carry_usage`'s twin for mispredictions (0050 T5).
    pub(super) carry_mispredictions: &'a mut u32,
    pub(super) compact_streak: &'a mut u32,
    pub(super) goal: &'a mut Option<GoalState>,
    pub(super) title: &'a mut TitleState,
    pub(super) pending_fold: &'a mut Option<FoldRequest>,
    pub(super) pending_model: &'a mut Option<crate::ModelSwitch>,
    pub(super) cmd_tx: &'a mpsc::WeakSender<SessionCmd>,
    pub(super) events: &'a mpsc::Sender<EngineEvent>,
    pub(super) current_turn: &'a Arc<Mutex<crate::TurnSlot>>,
    pub(super) inbox: &'a mut Inbox,
}

/// The active `/goal` (0034). In-memory only (the condition is separately
/// durable as `GoalSet`), so the turn counter resets to zero on resume —
/// per the docs, elapsed time and turns-taken restart with the process.
pub(super) struct GoalState {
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
    pub(super) fn new(condition: String, now_ms: u64) -> Self {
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
pub(super) async fn on_turn_finished(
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

/// Annotate + report a finished turn, then promote the next queued prompt.
/// Returns whether a turn is (still) running.
#[allow(clippy::too_many_arguments)]
pub(super) async fn end_turn(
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
pub(super) fn outcome_detail(outcome: &Outcome) -> String {
    crate::outcome_sentence(outcome)
}
