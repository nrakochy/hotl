use super::*;

impl Actor {
    pub(super) async fn dispatch(&mut self, cmd: SessionCmd) {
        let Some(cmd) = answer_read(&self.shared, &self.head, cmd) else {
            return;
        };
        match cmd {
            SessionCmd::Prompt {
                text,
                images,
                tag,
                epoch,
                refused,
            } => {
                self.prompt(
                    QueuedPrompt {
                        text,
                        images,
                        synthetic: None,
                        output_format: None,
                        tags: tag.into_iter().collect(),
                        epoch,
                    },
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
                self.prompt(
                    QueuedPrompt {
                        text,
                        images: Vec::new(),
                        synthetic: Some(synthetic),
                        output_format,
                        tags: tag.into_iter().collect(),
                        epoch,
                    },
                    refused,
                )
                .await;
            }
            SessionCmd::DropQueued { upto, reply } => {
                self.drop_queued(upto, reply);
            }
            SessionCmd::Continue => {
                self.continue_turn().await;
            }
            SessionCmd::Steer { text, images } => {
                self.admit_steer(HeldSteer {
                    text,
                    images,
                    synthetic: SyntheticReason::Steer,
                    key: None,
                })
                .await
            }
            SessionCmd::ShellNote { text } => {
                self.admit_steer(HeldSteer {
                    text,
                    images: Vec::new(),
                    synthetic: SyntheticReason::ShellCommand,
                    key: None,
                })
                .await
            }
            SessionCmd::Notify {
                text,
                synthetic,
                key,
                charge,
            } => {
                self.notify(text, synthetic, key, charge).await;
            }
            SessionCmd::Unnotify { key } => {
                self.unnotify(key);
            }
            SessionCmd::Children { .. }
            | SessionCmd::Jobs { .. }
            | SessionCmd::MemoryEntries { .. }
            | SessionCmd::ContextBreakdown { .. }
            | SessionCmd::FoldReady { .. }
            | SessionCmd::GoalVerdict { .. } => {}
            SessionCmd::StopChild { id, reply } => {
                let _ = reply.send(self.shared.children.stop(&id));
            }
            SessionCmd::StopJob { id, reply } => {
                let _ = reply.send(self.shared.jobs.jobs.stop(&id));
            }
            SessionCmd::Rename(name) => {
                self.rename(name).await;
            }
            SessionCmd::SetColor(color) => {
                self.set_color(color).await;
            }
            SessionCmd::Aside { question } => {
                spawn_aside(
                    &self.shared,
                    &self.cmd_tx,
                    &self.events,
                    &self.head,
                    question,
                );
            }
            SessionCmd::Fold { focus, reply } => {
                self.fold(focus, reply).await;
            }
            SessionCmd::AsideResult { question, result } => {
                self.aside_result(question, result).await;
            }
            SessionCmd::SetTitle { title: t, usage } => {
                self.set_title(t, usage).await;
            }
            SessionCmd::SetMode(mode) => {
                self.set_mode(mode).await;
            }
            SessionCmd::SetWrapUp(on) => self.shared.set_wrapup(on),
            SessionCmd::SetPlan(plan) => {
                self.set_plan(plan).await;
            }
            SessionCmd::SetModel { switch, reply } => {
                self.set_model(switch, reply).await;
            }
            SessionCmd::SetEffort(effort) => {
                self.set_effort(effort).await;
            }
            SessionCmd::PresentPlan { summary, nodes } => {
                self.present_plan(summary, nodes).await;
            }
            SessionCmd::SetTodos {
                todos: new_todos,
                decisions: new_decisions,
            } => {
                self.set_todos(new_todos, new_decisions).await;
            }
            SessionCmd::SetGoal(condition) => {
                self.set_goal(condition).await;
            }
            SessionCmd::Remember { note, reply } => {
                self.remember(note, reply);
            }
            SessionCmd::MemoryAppend { note, reply } => {
                self.memory_append(note, reply).await;
            }
            SessionCmd::Propose { entries, reply } => {
                self.propose(entries, reply).await;
            }
            SessionCmd::ProposePrepared {
                proposal,
                stage,
                mode,
                reply,
            } => {
                self.propose_prepared(proposal, stage, mode, reply).await;
            }
            SessionCmd::WriteBlob {
                tool_use_id,
                content,
                reply,
            } => {
                self.write_blob(tool_use_id, content, reply).await;
            }
            SessionCmd::TurnFinished {
                end,
                usage,
                mispredictions,
                tools_ran,
                unrecoverable,
            } => {
                self.turn_finished(end, usage, mispredictions, tools_ran, unrecoverable)
                    .await;
            }
            SessionCmd::BumpRulesEpoch => {
                self.shared.rules_epoch.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(super) async fn settle_ack(
        &mut self,
        entry: PendingAck,
        acked: std::io::Result<hotl_store::Ack>,
    ) {
        let stage = entry.stage;
        let settled = apply_ack(entry, acked, &mut self.head, Resolution::Ack);
        // A commit this turn made just landed: that is the boundary a
        // held steer was waiting for. It is appended BEFORE the
        // publish below, so a turn's refresh sees the commit and the
        // steer as one step — which is what turns a steer at the
        // boundary into a clean adoption miss instead of a race
        // (commit-protocol.md §Causal groups, the adoption rule).
        self.released_notice |= self.release_steers(Boundary::CommitSettled { stage }).await;
        self.head.publish();
        // The turn may have finished while this ack was in flight —
        // its `TurnFinished` arm has run and found nothing to
        // release. A notice released here, behind that turn, has
        // nobody to answer it: ask for the continuation now (0064
        // D3), the same way `TurnFinished` does.
        if !self.running && std::mem::take(&mut self.released_notice) {
            if let Some(tx) = self.cmd_tx.upgrade() {
                tokio::spawn(async move {
                    let _ = tx.send(SessionCmd::Continue).await;
                });
            }
        }
        settled.resolve();
    }

    pub(super) async fn prompt(
        &mut self,
        prompt: QueuedPrompt,
        refused: Option<tokio::sync::oneshot::Sender<String>>,
    ) {
        self.running = self.admit_prompt(prompt, refused).await;
    }

    pub(super) fn drop_queued(&mut self, upto: u64, reply: tokio::sync::oneshot::Sender<Vec<u64>>) {
        let mut dropped = Vec::new();
        self.queue.retain(|q| {
            if q.tags.is_empty() || q.epoch >= upto {
                return true;
            }
            dropped.extend(q.tags.iter().copied());
            false
        });
        self.shared.cancels.handle(upto);
        let _ = reply.send(dropped);
    }

    pub(super) async fn continue_turn(&mut self) {
        if !self.running && crate::needs_continuation(self.head.items()) {
            let token = install_turn_token(&self.current_turn);
            let _ = self
                .events
                .send(EngineEvent::TurnStarted { tags: Vec::new() })
                .await;
            spawn_turn(&self.shared, &self.cmd_tx, &self.events, token, None, None);
            self.running = true;
        }
    }

    pub(super) async fn notify(
        &mut self,
        text: String,
        synthetic: SyntheticReason,
        key: Option<String>,
        charge: Option<hotl_tools::children::ChildCharge>,
    ) {
        // A child's bill is spend the moment it is known (0072 D11),
        // whether the text lands now or at the next boundary.
        if let Some(c) = charge {
            self.shared.tell_unpriced(&self.events, &c.model);
            if let Some(pct) = self.shared.charge_child(&c) {
                let _ = self.events.try_send(EngineEvent::BudgetNotice {
                    pct,
                    used_usd: self.shared.spent_usd(),
                    cap_usd: self.shared.config.max_cost_usd,
                });
            }
        }
        // D3: idle → a tagged turn starts; running → held like a
        // steer, so it can never split a tool batch or precede the
        // assistant item the model is still producing.
        if self.running || awaiting_tool_results(self.head.items()) {
            push_or_fold_steer(
                &mut self.held_steers,
                HeldSteer {
                    text,
                    images: Vec::new(),
                    synthetic,
                    key,
                },
            );
        } else {
            self.prompt(
                QueuedPrompt {
                    text,
                    images: Vec::new(),
                    synthetic: Some(synthetic),
                    output_format: None,
                    tags: Vec::new(),
                    epoch: 0,
                },
                None,
            )
            .await;
        }
    }

    pub(super) fn unnotify(&mut self, key: String) {
        // Held means not yet seen; released means the model has it,
        // and the duplicate is its own (D5).
        self.held_steers
            .retain(|s| s.key.as_deref() != Some(key.as_str()));
    }
}

impl Actor {
    pub(super) async fn set_mode(&mut self, mode: PermissionMode) {
        // Effective immediately: the atomic, not a rebuilt `Rules`,
        // is what `evaluate` reads. The durable entry is what lets
        // `hotl resume` restore it, exactly like `Rename`/name — it
        // records the post-coercion mode, so a security-enforced
        // build's log never claims `bypass` while it actually ran
        // `ask`.
        let mode = self.shared.set_mode(mode);
        let _ = self
            .shared
            .append(
                &mut self.log,
                &mut self.pipeline,
                &mut self.head,
                EntryPayload::ModeSet {
                    mode: mode.as_str().into(),
                },
            )
            .await;
    }

    pub(super) async fn set_plan(&mut self, plan: bool) {
        // The plan axis, same shape as `SetMode`: atomic first so it
        // gates the running session immediately, then the durable
        // entry `hotl resume` replays. No coercion — see `set_plan`.
        self.shared.set_plan(plan);
        let _ = self
            .shared
            .append(
                &mut self.log,
                &mut self.pipeline,
                &mut self.head,
                EntryPayload::PlanSet { on: plan },
            )
            .await;
        self.plan_note.set(plan);
        if !self.running && !awaiting_tool_results(self.head.items()) {
            if let Some(on) = self.plan_note.take() {
                let _ = self
                    .shared
                    .append(
                        &mut self.log,
                        &mut self.pipeline,
                        &mut self.head,
                        plan_reminder(on),
                    )
                    .await;
            }
        }
    }

    pub(super) async fn set_model(
        &mut self,
        switch: crate::ModelSwitch,
        reply: tokio::sync::oneshot::Sender<Result<bool, String>>,
    ) {
        let verdict = admit_model_switch(&self.shared, &self.head, &switch);
        match verdict {
            Err(e) => {
                let _ = reply.send(Err(e));
            }
            Ok(false) => {
                let _ = reply.send(Ok(true)); // already the active model
            }
            Ok(true) if self.running || awaiting_tool_results(self.head.items()) => {
                self.pending_model = Some(switch);
                let _ = reply.send(Ok(false));
            }
            Ok(true) => {
                self.apply_model_switch(switch).await;
                let _ = reply.send(Ok(true));
            }
        }
    }

    pub(super) async fn set_effort(&mut self, effort: Option<Effort>) {
        // Same shape as `SetPlan`: atomic first so the next request
        // carries it, then the durable entry `hotl resume` replays.
        // Without the entry a resumed session would silently revert to
        // the config default while the status line still showed what
        // the user set.
        self.shared.set_effort(effort);
        let _ = self
            .shared
            .append(
                &mut self.log,
                &mut self.pipeline,
                &mut self.head,
                EntryPayload::EffortSet {
                    effort: effort.map(|e| e.as_str().to_string()),
                },
            )
            .await;
    }
}

impl Actor {
    pub(super) async fn present_plan(&mut self, summary: String, nodes: Vec<Todo>) {
        // The same durable path a `todo_write` takes — a presented
        // plan IS the plan, not a proposal held somewhere else — plus
        // the event that puts it in front of the human.
        if let Some((items, decisions)) = commit_plan(
            &self.shared,
            &mut self.log,
            &mut self.head,
            &mut self.pipeline,
            nodes,
            Vec::new(),
            self.shared.clock.now_ms(),
        )
        .await
        {
            self.shared
                .write_plan_artifact(&crate::plan_state::PlanState {
                    todos: items.clone(),
                    decisions,
                });
            let _ = self
                .events
                .send(EngineEvent::TodosChanged {
                    items: items.clone(),
                })
                .await;
            let _ = self
                .events
                .send(EngineEvent::PlanPresented {
                    summary,
                    nodes: items,
                    path: self.shared.plan_artifact_path(),
                })
                .await;
        }
    }

    pub(super) async fn set_todos(
        &mut self,
        new_todos: Vec<Todo>,
        new_decisions: Vec<hotl_types::Decision>,
    ) {
        // Nodes replace, decisions append: the model rewrites the
        // whole list every call, but "why we chose this" is a fact
        // that happened — a rewrite must not be able to erase one.
        if let Some((items, decisions)) = commit_plan(
            &self.shared,
            &mut self.log,
            &mut self.head,
            &mut self.pipeline,
            new_todos,
            new_decisions,
            self.shared.clock.now_ms(),
        )
        .await
        {
            // After the durable append, never before: the artifact is a
            // convenience view of the log, and a file that leads it would
            // be a second source of truth for the plan.
            self.shared
                .write_plan_artifact(&crate::plan_state::PlanState {
                    todos: items.clone(),
                    decisions,
                });
            let _ = self.events.send(EngineEvent::TodosChanged { items }).await;
        }
    }

    pub(super) async fn set_goal(&mut self, condition: Option<String>) {
        // The `SetTodos` append+emit shape. Clearing when no goal is
        // active is a silent no-op — no tombstone, no event.
        let clearing_nothing = condition.is_none() && self.goal.is_none();
        if !clearing_nothing {
            // Resume/replace restarts the counters with the rest of it.
            let now_ms = self.shared.clock.now_ms();
            self.goal = condition.clone().map(|c| GoalState::new(c, now_ms));
            let outcome = condition.is_none().then(|| "cleared".to_string());
            let _ = self
                .shared
                .append(
                    &mut self.log,
                    &mut self.pipeline,
                    &mut self.head,
                    EntryPayload::GoalSet {
                        condition: condition.clone(),
                        outcome,
                    },
                )
                .await;
            let _ = self
                .events
                .send(EngineEvent::GoalChanged { condition })
                .await;
        }
    }
}

impl Actor {
    pub(super) async fn fold(
        &mut self,
        focus: Option<String>,
        reply: tokio::sync::oneshot::Sender<crate::FoldAdmission>,
    ) {
        if self.running {
            self.pending_fold = Some(FoldRequest { focus });
            let _ = reply.send(crate::FoldAdmission::Queued);
        } else {
            // Reply first: the ACP arm awaits it, and the fold can
            // take two minutes.
            let _ = reply.send(crate::FoldAdmission::Started);
            self.fold_now(focus.as_deref()).await;
        }
    }

    pub(super) async fn aside_result(
        &mut self,
        question: String,
        result: Result<(String, TokenUsage), String>,
    ) {
        // Log-only spend: replay drops `Usage`, no `Item` is written,
        // so compaction and replay never see the aside.
        let event = match result {
            Ok((text, usage)) => {
                let _ = self
                    .shared
                    .append(
                        &mut self.log,
                        &mut self.pipeline,
                        &mut self.head,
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
        let _ = self.events.send(event).await;
    }

    pub(super) async fn set_title(&mut self, t: Option<String>, usage: TokenUsage) {
        // A name that landed meanwhile outranks the title: the entry
        // is not written, the spend is still reported.
        let t = t.filter(|_| !self.title.renamed);
        if let Some(t) = &t {
            let _ = self
                .shared
                .append(
                    &mut self.log,
                    &mut self.pipeline,
                    &mut self.head,
                    EntryPayload::Title { title: t.clone() },
                )
                .await;
        }
        let _ = self
            .events
            .send(EngineEvent::SessionTitled { title: t, usage })
            .await;
    }
}

impl Actor {
    pub(super) async fn rename(&mut self, name: String) {
        self.title.renamed = true;
        let _ = self
            .shared
            .append(
                &mut self.log,
                &mut self.pipeline,
                &mut self.head,
                EntryPayload::Rename { name },
            )
            .await;
    }

    pub(super) async fn set_color(&mut self, color: Option<String>) {
        let _ = self
            .shared
            .append(
                &mut self.log,
                &mut self.pipeline,
                &mut self.head,
                EntryPayload::ColorSet { color },
            )
            .await;
    }

    pub(super) fn remember(
        &mut self,
        note: String,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    ) {
        // Refused here, before any ask, unless the dial says write.
        match self.shared.config.memory_files.as_ref().map(|f| f.mode) {
            Some(crate::MemoryMode::ReadWrite) => {
                crate::memory_confirm(
                    self.cmd_tx.clone(),
                    self.events.clone(),
                    self.shared.hooks.clone(),
                    self.shared.hook_mask(),
                    self.shared.notifications.clone(),
                    self.shared.config.ask_expiry,
                    note,
                    reply,
                );
            }
            Some(_) | None => {
                let _ = reply.send(Err("memory is read-only ([memory] mode)".into()));
            }
        }
    }

    pub(super) async fn memory_append(
        &mut self,
        note: String,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    ) {
        // The one writer. The confirm already happened (slash task or
        // tool gate); the dial is checked again because the tool path
        // reaches here directly.
        let files = match self.shared.config.memory_files.as_ref() {
            Some(f) if f.mode == crate::MemoryMode::ReadWrite => f,
            _ => {
                let _ = reply.send(Err("memory is read-only ([memory] mode)".into()));
                return;
            }
        };
        let date = hotl_context::civil_date_utc(self.shared.clock.now_ms());
        let (dir, project, line, day) = (
            files.dir.clone(),
            files.project.clone(),
            note.clone(),
            date.clone(),
        );
        let appended = tokio::task::spawn_blocking(move || {
            hotl_context::memory::append(&dir, &project, &line, &day).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match appended {
            Ok(appended) => {
                let path = appended.path.display().to_string();
                let _ = self
                    .shared
                    .append(
                        &mut self.log,
                        &mut self.pipeline,
                        &mut self.head,
                        EntryPayload::MemoryAppended {
                            path: path.clone(),
                            note: note.clone(),
                            date: date.clone(),
                        },
                    )
                    .await;
                let _ = self
                    .events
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
}

impl Actor {
    pub(super) async fn propose(
        &mut self,
        entries: Vec<EntryPayload>,
        reply: tokio::sync::oneshot::Sender<bool>,
    ) {
        let committed = commit(
            &self.shared,
            &mut self.log,
            &mut self.head,
            &mut self.pipeline,
            entries,
        )
        .await;
        let _ = reply.send(committed);
    }

    pub(super) async fn propose_prepared(
        &mut self,
        proposal: crate::EntryProposal,
        stage: crate::SampleStage,
        mode: crate::AckMode,
        reply: tokio::sync::oneshot::Sender<crate::ProposeReply>,
    ) {
        let result = commit_prepared(
            &self.shared,
            &mut self.log,
            &mut self.head,
            &mut self.pipeline,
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
        if mode == crate::AckMode::Sync && !matches!(result, crate::ProposeReply::StaleEpoch) {
            self.released_notice |= self.release_steers(Boundary::CommitSettled { stage }).await;
        }
        let _ = reply.send(result);
    }

    pub(super) async fn write_blob(
        &mut self,
        tool_use_id: String,
        content: String,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    ) {
        let result = match self.log.write_blob_acked(&tool_use_id, &content).await {
            Ok(path) => Ok(path.display().to_string()),
            Err(_) => Err(content), // hand the content back — never lose it
        };
        let _ = reply.send(result);
    }

    pub(super) async fn turn_finished(
        &mut self,
        end: TurnEnd,
        usage: TokenUsage,
        mispredictions: u32,
        tools_ran: u32,
        unrecoverable: bool,
    ) {
        // The turn is over, so nothing will answer an open batch now.
        // Close it, then let held steers land before a queued prompt
        // starts the next turn behind them.
        // A turn that died mid-sample must not strand its steers.
        close_open_batch(
            &self.shared,
            &mut self.log,
            &mut self.head,
            &mut self.pipeline,
        )
        .await;
        let notified = self.release_steers(Boundary::TurnEnded).await;
        self.on_turn_finished(end, usage, mispredictions, tools_ran, unrecoverable)
            .await;
        // A notification released at turn end — or behind the sample
        // that ended the turn — has nobody to answer it: ask for a
        // continuation (D3). A turn that did answer it, or a queued
        // prompt that just started, makes it a no-op (the last item
        // is then not a user item); a closing session drops it.
        if notified || std::mem::take(&mut self.released_notice) {
            if let Some(tx) = self.cmd_tx.upgrade() {
                tokio::spawn(async move {
                    let _ = tx.send(SessionCmd::Continue).await;
                });
            }
        }
    }

    pub(super) async fn shut_down(&self) {
        // Jobs and children die with the session (0064 D5, 0072 D6), before the
        // hook sees the end.
        self.shared.jobs.jobs.kill_all();
        self.shared.children.stop_all();
        if let Some(writer) = self.shared.plan_writer.as_ref() {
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
            self.shared.hooks,
            self.shared.hook_mask(),
            crate::hooks::EventMask::SESSION_END,
            |hooks| {
                crate::hooks::call_session_end(hooks, crate::hooks::ACTOR_MAIN).await;
            },
            else {}
        );
    }
}
