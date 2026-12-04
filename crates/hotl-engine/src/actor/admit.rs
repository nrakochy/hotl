use super::*;

/// Queued prompts before new ones coalesce into the last entry (T3-7).
pub(super) const QUEUE_MAX: usize = 64;

pub(super) const QUEUE_HARD_MAX: usize = 2 * QUEUE_MAX;

/// Bytes of held steering (or coalesced prompt) text before folding truncates
/// with a marker.
pub(super) const HELD_BYTES_MAX: usize = 64 * 1024;

/// Byte cap on images buffered across held steers and queued prompts. Text
/// gets `HELD_BYTES_MAX`; base64 is three orders of magnitude denser, so it
/// gets its own — and it stays well under `hotl_types::IMAGE_B64_BUDGET` so a
/// released fold can never be the thing that trips the window budget.
pub(super) const HELD_IMAGE_B64_MAX: usize = 4 * 1024 * 1024;

/// In-band disclosure that a fold dropped text. Stripped before each new fold
/// so repeated folding never stacks markers.
pub(super) const FOLD_MARK: &str = "\n[… later text truncated]";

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
pub(super) fn fold_into(dst: &mut String, text: &str, max_bytes: usize) {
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
pub(super) fn fold_images(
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

impl Actor {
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
    pub(super) async fn admit_steer(&mut self, steer: HeldSteer) {
        let Self {
            ref shared,
            ref mut log,
            ref mut head,
            ref mut pipeline,
            held_steers: ref mut held,
            running,
            ref events,
            ..
        } = *self;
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
}

/// Push a steer onto the held buffer, or fold it into the last entry of its kind once
/// either cap is reached. Sync and self-contained so the bound is unit-testable
/// without a session behind it.
pub(super) fn push_or_fold_steer(held: &mut Vec<HeldSteer>, steer: HeldSteer) {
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
pub(super) struct HeldSteer {
    pub(super) text: String,
    pub(super) images: Vec<hotl_types::UserImage>,
    pub(super) synthetic: SyntheticReason,
    /// A child's result (0072): `Unnotify` withdraws it by this while held.
    pub(super) key: Option<String>,
}

pub(super) async fn append_steer(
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

pub(super) const STEER_NOT_SAVED: &str = "your message was not saved: the session log is sealed";

impl Actor {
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
    pub(super) async fn release_steers(&mut self, at: Boundary) -> bool {
        let Self {
            ref shared,
            ref mut log,
            ref mut head,
            ref mut pipeline,
            held_steers: ref mut held,
            plan_note: ref mut plan,
            ref events,
            ..
        } = *self;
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
}

/// A prompt waiting its turn (one-at-a-time promotion), with everything the
/// committed `Item::User` will carry.
pub(super) struct QueuedPrompt {
    pub(super) text: String,
    pub(super) images: Vec<hotl_types::UserImage>,
    pub(super) synthetic: Option<SyntheticReason>,
    /// 0073 D8: the retry turn's schema; a folded prompt inherits the entry's.
    pub(super) output_format: Option<Arc<serde_json::Value>>,
    pub(super) tags: Vec<u64>,
    pub(super) epoch: u64,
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

impl Actor {
    /// Start a turn now, or queue the prompt if one is running (one-at-a-time
    /// promotion). Carries an optional provenance tag (T2).
    pub(super) async fn admit_prompt(
        &mut self,
        prompt: QueuedPrompt,
        refused: Option<tokio::sync::oneshot::Sender<String>>,
    ) -> bool {
        let Self {
            ref mut queue,
            running,
            ref events,
            ..
        } = *self;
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
        self.start_turn(prompt, true).await
    }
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
pub(super) fn admission_may_speculate(
    ack_mode: crate::AckMode,
    hook_mask: crate::hooks::EventMask,
    steers_held: bool,
) -> bool {
    ack_mode == crate::AckMode::Pipelined
        && !hook_mask.contains(crate::hooks::EventMask::USER_PROMPT)
        && !steers_held
}

impl Actor {
    pub(super) async fn start_turn(&mut self, prompt: QueuedPrompt, announce: bool) -> bool {
        let steers_held = !self.held_steers.is_empty();
        let Self {
            ref shared,
            ref mut log,
            ref mut head,
            ref mut pipeline,
            ref cmd_tx,
            ref events,
            ref current_turn,
            ..
        } = *self;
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
}

pub(super) fn install_turn_token(current_turn: &Arc<Mutex<crate::TurnSlot>>) -> CancellationToken {
    install(current_turn, false)
}

pub(super) fn install_idle_token(current_turn: &Arc<Mutex<crate::TurnSlot>>) {
    install(current_turn, true);
}

pub(super) fn install(current_turn: &Arc<Mutex<crate::TurnSlot>>, idle: bool) -> CancellationToken {
    let token = CancellationToken::new();
    *current_turn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = crate::TurnSlot {
        token: token.clone(),
        idle,
    };
    token
}

pub(super) fn spawn_turn(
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
pub(super) fn respawn_turn(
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
