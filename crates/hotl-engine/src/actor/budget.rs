use super::*;

/// `PermissionMode` has no natural discriminant to lean on across an atomic
/// (and shouldn't grow one just for this) — a tiny, exhaustively-matched
/// codec keeps the two in lockstep instead.
pub(super) fn mode_to_u8(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Ask => 0,
        PermissionMode::Bypass => 1,
        PermissionMode::DontAsk => 2,
    }
}

pub(super) fn u8_to_mode(v: u8) -> PermissionMode {
    match v {
        1 => PermissionMode::Bypass,
        2 => PermissionMode::DontAsk,
        _ => PermissionMode::Ask,
    }
}

/// `0` is "unset", not a rung — the ladder starts at 1 so "the provider's own
/// default" stays representable.
pub(super) fn effort_to_u8(effort: Option<Effort>) -> u8 {
    match effort {
        None => 0,
        Some(Effort::Low) => 1,
        Some(Effort::Medium) => 2,
        Some(Effort::High) => 3,
        Some(Effort::XHigh) => 4,
        Some(Effort::Max) => 5,
    }
}

pub(super) fn u8_to_effort(v: u8) -> Option<Effort> {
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
    pub(super) fn set_mode(&self, mode: PermissionMode) -> PermissionMode {
        let mode = hotl_tools::rules::enforced_mode(mode);
        self.mode.store(mode_to_u8(mode), Ordering::Relaxed);
        mode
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

    pub(super) fn set_wrapup(&self, on: bool) {
        self.wrapup.store(on, Ordering::Relaxed);
    }

    /// Runtime plan-mutation entry point (`SessionCmd::SetPlan`, reachable via
    /// ACP `session/set_plan` and the TUI `/plan` command). No `enforced_mode`
    /// counterpart: the overlay only ever adds an ask, so no build tightens it.
    pub(super) fn set_plan(&self, plan: bool) {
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
    pub(super) fn set_effort(&self, effort: Option<Effort>) {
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

    pub(crate) fn budget_notice(&self, pct: u8) -> EngineEvent {
        EngineEvent::BudgetNotice {
            pct,
            used_usd: self.spent_usd(),
            cap_usd: self.config.max_cost_usd,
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
}
