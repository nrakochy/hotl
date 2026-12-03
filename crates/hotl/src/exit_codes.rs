use hotl_engine::Outcome;

pub(crate) const EXIT_PLAN_CHANGED: i32 = 3;
/// Exit 4: a cap you set stopped the run (`max_turns`, `max_tool_calls`,
/// `max_cost_usd`).
pub(crate) const EXIT_CAP: i32 = 4;
/// Exit 5: a brake the harness pulled (doom loop, tool-failure budget,
/// denial spiral, a stalled goal).
pub(crate) const EXIT_BRAKE: i32 = 5;
pub(crate) const EXIT_CANCELLED: i32 = 130;
pub(crate) const EXIT_OUTPUT_CLOSED: i32 = 141;
pub(crate) const EXIT_TERMINATED: i32 = 143;

#[cfg(test)]
pub(crate) const EXIT_CODES: &[(i32, &str)] = &[
    (0, "done"),
    (1, "failed or refused"),
    (2, "usage"),
    (EXIT_PLAN_CHANGED, "plan mode changed files"),
    (EXIT_CAP, "stopped by a cap"),
    (EXIT_BRAKE, "stopped by a safety brake"),
    (EXIT_CANCELLED, "interrupted"),
    (EXIT_OUTPUT_CLOSED, "output closed"),
    (EXIT_TERMINATED, "terminated"),
];

/// The shell's twin of `turn_done.outcome.kind`: 0 done, 1 failed or
/// refused, 4 a cap you set, 5 a brake the harness pulled, 130 interrupted.
pub(crate) fn exit_code(outcome: &Outcome) -> i32 {
    match outcome {
        Outcome::Done { .. } => 0,
        Outcome::Cancelled => EXIT_CANCELLED,
        Outcome::TurnLimit | Outcome::Budget { .. } => EXIT_CAP,
        Outcome::DoomLoop { .. }
        | Outcome::ToolFailureBudget { .. }
        | Outcome::DenialSpiral { .. } => EXIT_BRAKE,
        Outcome::Error { .. } | Outcome::Refused => 1,
    }
}
