//! The single `EngineEvent` → JSON renderer.
//!
//! There used to be three (`agent.rs::render_json`, `acp.rs::update_payload`,
//! `attach.rs::render_update`) and they had already drifted: the headless one
//! emitted a Rust `Debug` string for `outcome` while ACP emitted a structured
//! tag, and attach handled 4 of 13 variants (evaluation §7). One renderer, one
//! shape, one place to add a variant.
//!
//! INVARIANT: every `EngineEvent` variant produces a `type`-tagged object, and
//! no payload is a `Debug` rendering. Enforced by
//! `tests/json_stream_schema.rs::every_frame_is_tagged_and_versioned`.

use hotl_engine::{EngineEvent, Outcome};
use hotl_provider::catalog;
use hotl_types::TokenUsage;
use serde_json::{json, Value};

use hotl_wire::stream::{
    ChildPhase, Frame, GoalVerdictTag, JsonStreamLine, OutcomeFrame, RetryScopeTag, UsageFrame,
    JSON_STREAM_SCHEMA_ID, JSON_STREAM_SCHEMA_VERSION,
};

/// Streamable events, as clients see them. `None` = not a stream frame
/// (`Ask`/`Question` are round-trips; `TurnDone` is a result) — those callers
/// build their own envelope.
pub fn update_frame(event: &EngineEvent) -> Option<Value> {
    Frame::stream(event).map(|f| serde_json::to_value(f).expect("a frame always serializes"))
}

pub fn has_frame(event: &EngineEvent) -> bool {
    !matches!(
        event,
        EngineEvent::Ask { .. }
            | EngineEvent::Question { .. }
            | EngineEvent::EgressAsk { .. }
            | EngineEvent::TurnStarted { .. }
            | EngineEvent::TurnDone { .. }
    )
}

pub trait FrameOfEvent {
    fn stream(event: &EngineEvent) -> Option<Frame>;
}

impl FrameOfEvent for Frame {
    /// The stream frame for an event; `None` for the round-trips and the
    /// turn result (see [`json_frame`]).
    fn stream(event: &EngineEvent) -> Option<Frame> {
        Some(match event {
            EngineEvent::TextDelta(t) => Frame::TextDelta { text: t.clone() },
            EngineEvent::ThinkingDelta(t) => Frame::ThinkingDelta { text: t.clone() },
            EngineEvent::ToolStart {
                id, name, summary, ..
            } => Frame::ToolStart {
                id: id.clone(),
                name: name.clone(),
                summary: summary.clone(),
            },
            EngineEvent::ToolDone {
                id,
                name,
                ok,
                lines,
                bytes,
                ..
            } => Frame::ToolDone {
                id: id.clone(),
                name: name.clone(),
                ok: *ok,
                lines: Some(*lines),
                bytes: Some(*bytes),
            },
            EngineEvent::GoalEvaluating { turn } => Frame::GoalEvaluating { turn: *turn },
            EngineEvent::ToolQueued {
                id,
                name,
                summary,
                ahead,
            } => Frame::ToolQueued {
                id: id.clone(),
                name: name.clone(),
                summary: summary.clone(),
                ahead: *ahead,
            },
            EngineEvent::Compacting { items } => Frame::Compacting { items: *items },
            EngineEvent::ToolProgress {
                id,
                name,
                tail,
                lines,
                bytes,
            } => Frame::ToolProgress {
                id: id.clone(),
                name: name.clone(),
                tail: tail.clone(),
                lines: *lines,
                bytes: *bytes,
            },
            EngineEvent::ToolInputProgress { calls, bytes } => Frame::ToolInputProgress {
                calls: *calls,
                bytes: *bytes,
            },
            EngineEvent::ToolDenied { id, name } => Frame::ToolDenied {
                id: id.clone(),
                name: name.clone(),
            },
            EngineEvent::ToolAutoAllowed { id, name, rule } => Frame::ToolAutoAllowed {
                id: id.clone(),
                name: name.clone(),
                rule: rule.clone(),
            },
            EngineEvent::ToolFlagged {
                id,
                name,
                summary,
                why,
                denied,
            } => Frame::ToolFlagged {
                id: id.clone(),
                name: name.clone(),
                summary: summary.clone(),
                why: why.clone(),
                denied: *denied,
            },
            EngineEvent::ChildTool {
                parent_id,
                id,
                name,
                summary,
                ok,
                tokens,
            } => Frame::ChildTool {
                parent_id: parent_id.clone(),
                id: id.clone(),
                name: name.clone(),
                summary: summary.clone(),
                phase: if ok.is_some() {
                    ChildPhase::Done
                } else {
                    ChildPhase::Start
                },
                ok: *ok,
                tokens: *tokens,
            },
            EngineEvent::ChildText { parent_id, text } => Frame::ChildText {
                parent_id: parent_id.clone(),
                text: text.clone(),
            },
            EngineEvent::Delegation {
                subagent_runs,
                duplicate_work_paths,
                false_completions,
                usage,
                tool_calls,
            } => Frame::Delegation {
                subagent_runs: *subagent_runs,
                duplicate_work_paths: *duplicate_work_paths,
                false_completions: *false_completions,
                usage: *usage,
                tool_calls: *tool_calls,
            },
            EngineEvent::CacheWarmed { usage, cost_usd } => Frame::CacheWarm {
                usage: Some(*usage),
                cost_usd: *cost_usd,
            },
            EngineEvent::Retrying {
                attempt,
                max,
                reason,
                delay_ms,
                status,
                request_id,
                scope,
                discarded_partial,
            } => Frame::Retrying {
                attempt: *attempt,
                max: Some(*max),
                reason: reason.clone(),
                delay_ms: Some(*delay_ms),
                scope: Some(retry_scope_tag(*scope)),
                status: *status,
                request_id: request_id.clone(),
                discarded_partial: *discarded_partial,
            },
            EngineEvent::FallbackModel { model } => Frame::FallbackModel {
                model: model.clone(),
            },
            EngineEvent::PromptQueued => Frame::PromptQueued,
            EngineEvent::UnpricedModel { model } => Frame::UnpricedModel {
                model: model.clone(),
            },
            EngineEvent::BudgetNotice {
                pct,
                used_usd,
                cap_usd,
            } => Frame::BudgetNotice {
                pct: *pct,
                used_usd: *used_usd,
                cap_usd: *cap_usd,
            },
            EngineEvent::Compacted {
                degraded,
                focus,
                usage,
                estimate,
            } => Frame::Compacted {
                degraded: *degraded,
                usage: Some(*usage),
                estimate: Some(*estimate),
                focus: focus.clone(),
            },
            EngineEvent::FoldSkipped { reason } => Frame::FoldSkipped {
                reason: reason.clone(),
            },
            EngineEvent::ModelChanged {
                model,
                previous,
                context_tokens,
                context_window,
            } => Frame::ModelChanged {
                model: model.clone(),
                previous: previous.clone(),
                context_tokens: *context_tokens,
                context_window: *context_window,
            },
            EngineEvent::ModelSwitchSkipped { reason } => Frame::ModelSwitchSkipped {
                reason: reason.clone(),
            },
            EngineEvent::Notice { message } => Frame::Notice {
                message: message.clone(),
            },
            EngineEvent::Cleared { count } => Frame::Cleared { count: *count },
            EngineEvent::TodosChanged { items } => Frame::TodosChanged {
                items: items.clone(),
            },
            EngineEvent::PlanPresented {
                summary,
                nodes,
                path,
            } => Frame::PlanPresented {
                summary: summary.clone(),
                nodes: nodes.clone(),
                path: path.clone(),
            },
            EngineEvent::GoalChanged { condition } => Frame::GoalChanged {
                goal: condition.clone(),
            },
            EngineEvent::MemoryChanged {
                note,
                date,
                bytes,
                path,
            } => Frame::MemoryChanged {
                note: note.clone(),
                date: date.clone(),
                bytes: *bytes,
                path: path.clone(),
            },
            EngineEvent::JobStarted {
                id,
                job,
                pid,
                command,
                detached,
            } => Frame::JobStarted {
                id: id.clone(),
                job: job.clone(),
                pid: *pid,
                command: command.clone(),
                detached: *detached,
            },
            EngineEvent::JobDone {
                id,
                job,
                rc,
                secs,
                stopped_by,
            } => Frame::JobDone {
                id: id.clone(),
                job: job.clone(),
                rc: rc.clone(),
                secs: *secs,
                stopped_by: stopped_by.clone(),
            },
            EngineEvent::SessionTitled { title, usage } => Frame::SessionTitled {
                usage: Some(*usage),
                title: title.clone(),
            },
            EngineEvent::AsideDone {
                question,
                text,
                usage,
            } => Frame::AsideResult {
                question: question.clone(),
                text: text.clone(),
                usage: Some(*usage),
            },
            EngineEvent::AsideFailed { question, reason } => Frame::AsideFailed {
                question: question.clone(),
                reason: reason.clone(),
            },
            EngineEvent::GoalVerdict {
                verdict,
                reason,
                turns,
                usage,
                evidence,
            } => Frame::GoalVerdict {
                verdict: goal_verdict_tag(*verdict),
                reason: reason.clone(),
                turns: *turns,
                usage: Some(*usage),
                // Omitted, not `[]`, when nothing was observed.
                evidence: (!evidence.is_empty()).then(|| evidence.clone()),
            },
            EngineEvent::LedgerReport(summary) => Frame::LedgerReport {
                sample_count: summary.sample_count,
                overhead_p50_ns: summary.overhead_p50_ns,
                overhead_p99_ns: summary.overhead_p99_ns,
                max_rss_bytes: summary.max_rss_bytes,
                phase_deltas: summary.phase_deltas.clone(),
            },
            EngineEvent::Ask { .. }
            | EngineEvent::Question { .. }
            // `EgressAsk` is a round-trip like `Ask`, and the JSON stream is
            // the headless surface, which has no human to answer it.
            | EngineEvent::EgressAsk { .. }
            | EngineEvent::TurnStarted { .. }
            | EngineEvent::TurnDone { .. } => return None,
        })
    }
}

/// The `goal_verdict` frame's stable wire tag — never a `Debug` rendering.
/// Which ladder a `retrying` frame came from (0061 T15).
fn retry_scope_tag(scope: hotl_engine::RetryScope) -> RetryScopeTag {
    match scope {
        hotl_engine::RetryScope::Sample => RetryScopeTag::Sample,
        hotl_engine::RetryScope::Summarize => RetryScopeTag::Summarize,
        hotl_engine::RetryScope::GoalEval => RetryScopeTag::GoalEval,
        hotl_engine::RetryScope::Title => RetryScopeTag::Title,
        hotl_engine::RetryScope::Aside => RetryScopeTag::Aside,
    }
}

fn goal_verdict_tag(verdict: hotl_engine::GoalVerdictKind) -> GoalVerdictTag {
    match verdict {
        hotl_engine::GoalVerdictKind::NotYet => GoalVerdictTag::NotYet,
        hotl_engine::GoalVerdictKind::Met => GoalVerdictTag::Met,
        hotl_engine::GoalVerdictKind::Impossible => GoalVerdictTag::Impossible,
        hotl_engine::GoalVerdictKind::EvalFailed => GoalVerdictTag::EvalFailed,
        hotl_engine::GoalVerdictKind::Stalled => GoalVerdictTag::Stalled,
        hotl_engine::GoalVerdictKind::Errored => GoalVerdictTag::Errored,
    }
}

/// A turn outcome as a tagged object. The headless stream used
/// `format!("{outcome:?}")` instead — unparseable, and un-versionable, since a
/// field rename in `Outcome` would have changed the wire silently.
pub fn outcome_frame(outcome: &Outcome) -> Value {
    serde_json::to_value(OutcomeFrame::of(outcome)).expect("an outcome always serializes")
}

pub trait OutcomeFrameOf {
    fn of(outcome: &Outcome) -> OutcomeFrame;
}

impl OutcomeFrameOf for OutcomeFrame {
    fn of(outcome: &Outcome) -> OutcomeFrame {
        match outcome {
            Outcome::Done { text } => OutcomeFrame::Done { text: text.clone() },
            Outcome::Cancelled => OutcomeFrame::Cancelled,
            Outcome::TurnLimit => OutcomeFrame::TurnLimit,
            Outcome::Refused => OutcomeFrame::Refused,
            Outcome::DoomLoop { pattern } => OutcomeFrame::DoomLoop {
                pattern: pattern.clone(),
            },
            Outcome::ToolFailureBudget { tool } => {
                OutcomeFrame::ToolFailureBudget { tool: tool.clone() }
            }
            // Both carry a `message` as well as their numbers: every client
            // that reads an outcome's text then shows the refusal that names
            // the knob, not a bare kind word.
            Outcome::DenialSpiral { consecutive, total } => OutcomeFrame::DenialSpiral {
                consecutive: *consecutive,
                total: *total,
                message: format!(
                    "{consecutive} calls denied in a row ({total} this turn) — change what \
                     you are asking for, or relax the rule that is denying it"
                ),
            },
            Outcome::Budget { kind, used, cap } => OutcomeFrame::Budget {
                budget: kind.clone(),
                used: *used,
                cap: *cap,
                message: hotl_engine::budget_refusal(kind, *used, *cap),
            },
            Outcome::Error { message } => OutcomeFrame::Error {
                message: message.clone(),
            },
        }
    }
}

pub trait UsageFrameOf {
    fn of(prices: &catalog::PriceBook, model: &str, usage: &TokenUsage) -> UsageFrame;
}

impl UsageFrameOf for UsageFrame {
    /// A turn's usage as JSON, `hit_ratio` and `cost_usd` added on top when there
    /// is something to report (§S1 cache telemetry; Task 5 cost telemetry).
    /// Single derivation site so headless `--json` and the ACP wire (`acp.rs`'s
    /// `TurnDone` handling) can't drift on either formula. Both are omitted, not
    /// `null`, when absent — a plain, uncached turn's usage bytes on an
    /// uncatalogued model are unchanged from before these fields existed.
    ///
    /// `model` prices the whole turn at the session's PRIMARY model. A turn can
    /// aggregate samples served by a fallback model mid-turn (`FallbackModel`
    /// events) at a different rate — this is accepted imprecision, not a bug:
    /// the alternative (pricing per-sample) would need usage attribution this
    /// wire shape doesn't carry.
    fn of(prices: &catalog::PriceBook, model: &str, usage: &TokenUsage) -> UsageFrame {
        UsageFrame {
            usage: *usage,
            hit_ratio: usage.hit_ratio(),
            cost_usd: prices.cost_usd(model, usage),
        }
    }
}

/// One `-p --json` line: an update frame, or the turn-done/ask/question frames
/// only that stream emits — always version-stamped.
///
/// Pure and total: it returns a `Value` for *every* variant, including the two
/// that need side effects (`Ask` and `Question` must resolve their reply
/// channels). Those side effects stay in `agent.rs::render_json`; only the
/// shape lives here, which is what makes the whole stream pin-testable.
///
/// `model` is the session's primary model, needed only for the `TurnDone`
/// arm's `cost_usd` — see `UsageFrame::of`.
pub fn json_frame(event: &EngineEvent, model: &str, prices: &catalog::PriceBook) -> Value {
    let frame = Frame::stream(event).unwrap_or_else(|| match event {
        EngineEvent::TurnDone {
            outcome,
            usage,
            mispredictions,
        } => Frame::TurnDone {
            outcome: OutcomeFrame::of(outcome),
            usage: UsageFrame::of(prices, model, usage),
            // Omitted at zero rather than written as `0`/`null`.
            mispredictions: (*mispredictions > 0).then_some(*mispredictions),
        },
        EngineEvent::Ask { summary, .. } => Frame::AskDenied {
            summary: summary.clone(),
        },
        EngineEvent::Question { question, .. } => Frame::QuestionNoHuman {
            header: question.header.clone(),
            prompt: question.prompt.clone(),
            options: question.options.clone(),
        },
        _ => unreachable!("Frame::stream covers every other variant"),
    });
    serde_json::to_value(JsonStreamLine {
        frame,
        schema_version: JSON_STREAM_SCHEMA_VERSION,
    })
    .expect("a stream line always serializes")
}

/// The published schema of one `-p --json` line, `$id` set to its URL.
pub fn json_stream_schema() -> Value {
    let mut v = serde_json::to_value(schemars::schema_for!(JsonStreamLine))
        .expect("a schema always serializes");
    v["$id"] = json!(JSON_STREAM_SCHEMA_ID);
    v["title"] = json!("hotl -p --json stream line");
    v
}
