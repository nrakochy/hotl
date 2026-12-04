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
