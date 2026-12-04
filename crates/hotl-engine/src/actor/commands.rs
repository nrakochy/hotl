use super::*;

impl Actor {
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
