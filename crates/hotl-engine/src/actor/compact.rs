use super::*;

/// Verbatim tail kept through a compaction, as a share of the window.
pub(crate) const TAIL_RATIO: f64 = 0.3;

pub(super) const SUMMARIZE_ATTEMPTS: u32 = 2;

pub(super) const SUMMARIZE_MAX_TOKENS: u32 = 2_000;

/// Compactions without an intervening completed sample before giving up —
/// prevents a fold-the-digest spiral when the tail alone overflows.
/// INVARIANT: a fold with progress behind it never draws down this cap.
/// Enforced by `three_folds_with_progress_do_not_exhaust_the_streak`.
pub(super) const MAX_COMPACT_STREAK: u32 = 2;

/// Wall-clock bound on the inline compaction summarize. The actor's command
/// loop is blocked for its duration (T3-4), so it is bounded even though the
/// provider call has its own retries: a degraded floor digest is a handled
/// outcome, an unresponsive session is not. Sized as one full retry budget
/// ([`SUMMARIZE_ATTEMPTS`] attempts under the provider's own per-request
/// timeout) so the outer net never cuts a legitimate retry short.
/// INVARIANT: the actor's command loop stalls for at most this long on a fold.
/// Enforced by `a_hung_inline_summarize_degrades_instead_of_wedging`.
pub(super) const COMPACT_SUMMARIZE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(120);

pub(super) const FOLD_STOPPED: &str = "compaction stopped";

#[derive(Debug)]
pub(super) enum FoldError {
    Stopped(TokenUsage),
    Failed(String, TokenUsage),
}

impl From<&str> for FoldError {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.to_owned(), TokenUsage::default())
    }
}

/// A human fold parked until the turn boundary (0066). Distinct from "nothing
/// pending" even with no focus.
pub(super) struct FoldRequest {
    pub(super) focus: Option<String>,
}

/// What a fold produced (0066): whether the floor digest was used, what the
/// summarize cost, and the projection's estimate after the re-point.
pub(crate) struct Folded {
    pub(super) degraded: bool,
    usage: TokenUsage,
    estimate: u64,
}

impl Actor {
    /// Run a human fold now: `Compacted` on success (the digest's spend joins
    /// `carry_usage`, billed by the next `TurnDone`), `FoldSkipped` when there is
    /// nothing to fold. No streak accounting — a fold with nothing between it
    /// and the last one is the human's call.
    pub(super) async fn fold_now(&mut self, focus: Option<&str>) {
        let cancel = install_turn_token(&self.current_turn);
        let folded = self.compact(None, focus, &cancel).await;
        let Self {
            ref events,
            ref mut carry_usage,
            ref current_turn,
            ..
        } = *self;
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

    /// One compaction attempt on behalf of a turn that hit the threshold: fold,
    /// announce, respawn the continuation. `Some(outcome)` means compaction can't
    /// proceed (streak cap, nothing to fold, sealed log) and the turn ends.
    pub(super) async fn try_compact(
        &mut self,
        spec: Option<crate::SpecDigest>,
        cont: Box<crate::TurnContinuation>,
        // Set when the streak cap is what ended the turn: no retry, fallback or
        // further fold can make room, so the goal gate must tombstone (0051 G6).
        unrecoverable: &mut bool,
        // The fold's own summarize is spend the turn pays for, so it joins the
        // ending segment's on the way to carry and to the goal (0051 decision 6).
        folded: &mut TokenUsage,
    ) -> Option<Outcome> {
        let Self {
            ref mut compact_streak,
            ref current_turn,
            // A human fold that was waiting for this boundary (0066): one fold, not
            // two. A focused one drops the speculative digest, which never saw it.
            ref mut pending_fold,
            ..
        } = *self;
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
            self.compact(spec, focus.as_deref(), &cancel).await
        };
        let Self {
            ref shared,
            ref cmd_tx,
            ref inbox,
            ref events,
            ..
        } = *self;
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
                respawn_turn(shared, cmd_tx, &inbox.own_tx, events, cancel, *cont, None);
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
    pub(super) async fn try_clear(
        &mut self,
        ids: Vec<String>,
        cont: Box<crate::TurnContinuation>,
    ) -> Option<Outcome> {
        let Self {
            ref shared,
            ref mut log,
            ref mut head,
            ref mut pipeline,
            ref cmd_tx,
            ref inbox,
            ref events,
            ref current_turn,
            ..
        } = *self;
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
        respawn_turn(shared, cmd_tx, &inbox.own_tx, events, cancel, *cont, None);
        None // still running: same logical turn continues
    }

    /// Compact the projection (M2): fold `[prefix..kept_from)` into a typed
    /// digest via the fast model, floor to a placeholder if summarize fails, and
    /// re-point the projection with an appended `compaction` entry — the log
    /// keeps everything.
    pub(super) async fn compact(
        &mut self,
        spec: Option<crate::SpecDigest>,
        focus: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Folded, FoldError> {
        let Self {
            ref shared,
            ref mut log,
            ref mut head,
            ref mut pipeline,
            ref events,
            ref mut inbox,
            ..
        } = *self;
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
                    return land_fold(
                        shared,
                        log,
                        head,
                        pipeline,
                        Landing {
                            plan,
                            digest,
                            degraded: false,
                            pins,
                            focus: None,
                            text: &spec.text,
                            usage: TokenUsage::default(),
                        },
                    )
                    .await;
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
            let tx = inbox.own_tx.clone();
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
                let _ = tx.send(SessionCmd::FoldReady { id, summary });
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
        land_fold(
            shared,
            log,
            head,
            pipeline,
            Landing {
                plan,
                digest,
                degraded,
                pins,
                focus,
                text: &text,
                usage: fold_usage,
            },
        )
        .await
    }
}

struct Landing<'a> {
    plan: compaction::Plan,
    digest: Vec<Item>,
    degraded: bool,
    pins: Vec<String>,
    focus: Option<&'a str>,
    text: &'a str,
    usage: TokenUsage,
}

async fn land_fold(
    shared: &SharedDeps,
    log: &mut SessionLog,
    head: &mut Head,
    pipeline: &mut Pipeline,
    fold: Landing<'_>,
) -> Result<Folded, FoldError> {
    let payload = EntryPayload::Compaction {
        digest: fold.digest.clone(),
        prefix_end: fold.plan.prefix_end,
        kept_from: fold.plan.kept_from,
        degraded: fold.degraded,
        pinned: fold.pins.clone(),
        source_range: head.fold_span(),
        focus: fold.focus.map(str::to_owned),
    };
    if !shared.append(log, pipeline, head, payload).await {
        return Err(FoldError::Failed(
            "session log is sealed".into(),
            fold.usage,
        ));
    }
    head.last_fold = head.leaf.clone();
    head.repoint(compaction::apply(
        head.items(),
        &fold.plan,
        &fold.digest,
        &fold.pins,
    ));
    post_compact(shared, fold.text).await;
    Ok(Folded {
        degraded: fold.degraded,
        usage: fold.usage,
        estimate: head.estimated,
    })
}

/// Ask the `PreCompact` hooks what to keep. Bounded by
/// [`crate::hooks::HOOK_CALL_TIMEOUT`], and never a veto: a hung or silent
/// hook folds with no pins rather than wedging a fold the window needs.
pub(super) async fn pre_compact_pins(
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
pub(super) async fn post_compact(shared: &SharedDeps, digest: &str) {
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
pub(super) async fn summarize_bounded(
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
    one_shot_text(
        shared,
        request,
        events,
        crate::RetryScope::Summarize,
        SUMMARIZE_ATTEMPTS,
        Some(billed),
        |t| {
            if t.trim().is_empty() {
                return None;
            }
            // 0075 D4: the FILES section is the harness's list or it is
            // replaced. Here, so the speculative digest gets it too.
            let block = compaction::files_block(folded);
            Some(compaction::enforce_files(&t, block.as_deref()))
        },
    )
    .await
}
