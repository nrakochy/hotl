//! The goal gate (0034 `/goal`): after a Done turn with an active goal and an
//! empty queue, the evaluator judges the condition — *not yet* re-enters via
//! `start_turn` with NO intermediate `TurnDone` (the one suppression that
//! keeps every surface in "turn running"), *met*/*impossible* tombstone the
//! goal and end the turn, and anything unparseable fails open. The scripted
//! provider serves the evaluator too: `fast_model` is unset, so it falls back
//! to the session model and pops the same script queue.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use hotl_engine::{
    spawn_session, AskReply, EngineConfig, EngineEvent, GoalVerdictKind, Outcome, SessionDeps,
    SessionHandle,
};
use hotl_platform::SystemClock;
use hotl_provider::{Provider, ProviderError, SamplingRequest, ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Permission, Registry, Tool, ToolOutcome};
use hotl_types::{Item, SyntheticReason};

fn session(
    provider: Arc<dyn Provider>,
    dir: &std::path::Path,
) -> (SessionHandle, std::path::PathBuf) {
    session_with(provider, dir, Registry::builtin())
}

fn session_with(
    provider: Arc<dyn Provider>,
    dir: &std::path::Path,
    registry: Registry,
) -> (SessionHandle, std::path::PathBuf) {
    session_seeded(provider, dir, registry, EngineConfig::default(), Vec::new())
}

/// The same session with the window and the starting history chosen by the
/// test — what the context-ladder cases need and no other case here does.
fn session_seeded(
    provider: Arc<dyn Provider>,
    dir: &std::path::Path,
    registry: Registry,
    config: EngineConfig,
    initial_items: Vec<Item>,
) -> (SessionHandle, std::path::PathBuf) {
    let log = SessionLog::create(dir, &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(registry),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.to_path_buf(),
        hooks: None,
        initial_items,
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    (handle, log_path)
}

/// Drain events until the first `TurnDone`, returning everything seen
/// (the `TurnDone` included, as the last element). A permission ask is
/// allowed and dropped rather than collected — its reply channel cannot be
/// put back in the vec, and no test here asserts on the ask itself.
async fn events_until_turn_done(handle: &mut SessionHandle) -> Vec<EngineEvent> {
    let mut seen = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        if let EngineEvent::Ask { reply, .. } = ev {
            let _ = reply.send(AskReply::Allow);
            continue;
        }
        let done = matches!(ev, EngineEvent::TurnDone { .. });
        seen.push(ev);
        if done {
            return seen;
        }
    }
}

/// One idle goal turn: the model talks, the evaluator says not yet.
fn idle_turn() -> Vec<Vec<Result<StreamEvent, ProviderError>>> {
    vec![
        ScriptedProvider::text_reply("still thinking about it"),
        ScriptedProvider::text_reply("VERDICT: not_yet\nREASON: nothing has run"),
    ]
}

fn verdicts(events: &[EngineEvent]) -> Vec<(GoalVerdictKind, u32)> {
    events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::GoalVerdict { verdict, turns, .. } => Some((*verdict, *turns)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn not_yet_then_met_runs_two_turns_under_one_turn_done() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("VERDICT: not_yet\nREASON: nothing verified yet"),
        ScriptedProvider::text_reply("finished"),
        ScriptedProvider::text_reply("VERDICT: met\nREASON: the work is done"),
    ]));
    let (mut handle, log_path) = session(provider.clone(), dir.path());

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    // The one suppression the whole design rests on: the not-yet turn ended
    // with NO TurnDone — the single final one carries the cumulative spend of
    // both turns AND both evaluations (four samples at 10 in / 5 out each).
    // The evaluator is not free, so it is not invisible (0051 decision 6).
    let Some(EngineEvent::TurnDone { outcome, usage, .. }) = seen.last() else {
        unreachable!()
    };
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    assert_eq!(
        usage.input_tokens, 40,
        "cumulative, evaluator included: {usage:?}"
    );
    assert_eq!(
        usage.output_tokens, 20,
        "cumulative, evaluator included: {usage:?}"
    );
    assert_eq!(
        verdicts(&seen),
        vec![(GoalVerdictKind::NotYet, 1), (GoalVerdictKind::Met, 2)]
    );
    // Resolution cleared the goal for every surface.
    assert!(
        seen.iter()
            .any(|e| matches!(e, EngineEvent::GoalChanged { condition: None })),
        "the met verdict must broadcast the clear"
    );
    // Four samples total: two turn legs, two evaluations.
    assert_eq!(provider.request_count(), 4);
    // The evaluator's call is the fast-model shape: the goal system prompt,
    // no tools, no thinking.
    let eval_req = &provider.requests()[1];
    assert!(eval_req.system.contains("VERDICT"), "{}", eval_req.system);
    let hotl_types::Item::User { text, .. } = &*eval_req.items[0] else {
        unreachable!()
    };
    assert!(
        text.contains("<goal-condition>finish the work</goal-condition>"),
        "{text}"
    );
    assert!(text.contains("Progress: turn 1 · "), "{text}");
    assert!(eval_req.tools.is_empty());
    assert!(!eval_req.thinking);

    // The continuation's opening item is the tagged guidance, wrapped here
    // (not by start_turn), restating reason and condition.
    let replayed = hotl_store::replay(&log_path).expect("replay");
    let guidance: Vec<&Item> = replayed
        .items
        .iter()
        .filter(|i| {
            matches!(
                i,
                Item::User {
                    synthetic: Some(SyntheticReason::GoalGuidance),
                    ..
                }
            )
        })
        .collect();
    assert_eq!(guidance.len(), 1);
    let Item::User { text, .. } = guidance[0] else {
        unreachable!()
    };
    assert!(text.contains("<system-reminder>"), "{text}");
    assert!(text.contains("nothing verified yet"), "{text}");
    // The condition is data, and the worker is told where it stands (0051 T4).
    assert!(
        text.contains("<goal-condition>finish the work</goal-condition>"),
        "{text}"
    );
    assert!(text.contains("Progress: turn 1 · "), "{text}");
    // The tombstone: an achieved goal must never be restored by resume.
    assert_eq!(replayed.goal, None);
}

#[tokio::test]
async fn impossible_resolves_the_goal_and_ends_the_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("tried"),
        ScriptedProvider::text_reply("VERDICT: impossible\nREASON: the target was deleted"),
    ]));
    let (mut handle, log_path) = session(provider, dir.path());

    handle.set_goal(Some("restore the target".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    assert_eq!(verdicts(&seen), vec![(GoalVerdictKind::Impossible, 1)]);
    assert!(seen
        .iter()
        .any(|e| matches!(e, EngineEvent::GoalChanged { condition: None })));
    assert_eq!(hotl_store::replay(&log_path).expect("replay").goal, None);
}

#[tokio::test]
async fn a_garbage_verdict_fails_open_and_keeps_the_goal() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Both evaluator attempts return unparseable text; the gate must end the
    // turn normally with the goal intact — never trap the user in a loop.
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("hmm, hard to say"),
        ScriptedProvider::text_reply("still can't tell"),
    ]));
    let (mut handle, log_path) = session(provider, dir.path());

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    assert_eq!(verdicts(&seen), vec![(GoalVerdictKind::EvalFailed, 1)]);
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, EngineEvent::GoalChanged { condition: None })),
        "failing open must not clear the goal"
    );
    let replayed = hotl_store::replay(&log_path).expect("replay");
    assert_eq!(replayed.goal.as_deref(), Some("finish the work"));
    assert!(
        !replayed.items.iter().any(|i| matches!(
            i,
            Item::User {
                synthetic: Some(SyntheticReason::GoalGuidance),
                ..
            }
        )),
        "no continuation was started, so no guidance item may exist"
    );
}

#[tokio::test]
async fn a_queued_prompt_outranks_the_continuation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("first"),
        ScriptedProvider::text_reply("second"),
        ScriptedProvider::text_reply("VERDICT: met\nREASON: both prompts answered"),
    ]));
    let (mut handle, log_path) = session(provider.clone(), dir.path());

    handle.set_goal(Some("answer everything".into())).await;
    // Both prompts enter the mailbox before the actor runs (current-thread
    // runtime): the second is queued while the first turn is live, so the
    // gate must NOT fire after turn one — the queue outranks it.
    handle.prompt("one".into()).await;
    handle.prompt("two".into()).await;

    let first = events_until_turn_done(&mut handle).await;
    assert!(
        verdicts(&first).is_empty(),
        "no evaluation may run while a prompt is queued"
    );
    let second = events_until_turn_done(&mut handle).await;
    assert_eq!(verdicts(&second), vec![(GoalVerdictKind::Met, 1)]);
    // Three samples: two prompt turns, ONE evaluation (after the queue
    // drained), and the goal resolved.
    assert_eq!(provider.request_count(), 3);
    assert_eq!(hotl_store::replay(&log_path).expect("replay").goal, None);
}

/// First `stream()` answers a scripted text turn; every later one signals
/// the test and hangs forever — a provider-shaped stand-in for a wedged
/// evaluator call.
struct HangingEvaluator {
    turn: ScriptedProvider,
    calls: Mutex<u32>,
    eval_started: tokio::sync::mpsc::UnboundedSender<()>,
}

impl Provider for HangingEvaluator {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> futures_util::stream::BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let mut calls = self.calls.lock().expect("calls mutex");
        *calls += 1;
        if *calls == 1 {
            self.turn.stream(req)
        } else {
            let _ = self.eval_started.send(());
            futures_util::stream::pending().boxed()
        }
    }
}

#[tokio::test]
async fn esc_during_goal_evaluation_reports_cancelled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (eval_started_tx, mut eval_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let provider = Arc::new(HangingEvaluator {
        turn: ScriptedProvider::new(vec![ScriptedProvider::text_reply("working")]),
        calls: Mutex::new(0),
        eval_started: eval_started_tx,
    });
    let (mut handle, log_path) = session(provider, dir.path());

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;

    tokio::time::timeout(Duration::from_secs(30), eval_started_rx.recv())
        .await
        .expect("the evaluation never started")
        .expect("signal channel closed");
    handle.interrupt();

    let seen = tokio::time::timeout(Duration::from_secs(10), events_until_turn_done(&mut handle))
        .await
        .expect("Esc must end the evaluation");
    let Some(EngineEvent::TurnDone { outcome, .. }) = seen.last() else {
        unreachable!()
    };
    assert_eq!(*outcome, Outcome::Cancelled);
    assert_eq!(verdicts(&seen), Vec::new());
    assert_eq!(
        hotl_store::replay(&log_path)
            .expect("replay")
            .goal
            .as_deref(),
        Some("finish the work")
    );
}

#[tokio::test]
async fn clearing_an_active_goal_appends_the_tombstone_and_a_bare_clear_is_a_noop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut handle, log_path) = session(provider, dir.path());

    // Clearing when nothing is active: silent no-op — no entry, no event.
    handle.set_goal(None).await;
    handle.set_goal(Some("finish".into())).await;
    let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed");
    assert!(
        matches!(&ev, EngineEvent::GoalChanged { condition: Some(c) } if c == "finish"),
        "{ev:?}"
    );
    handle.set_goal(None).await;
    let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed");
    assert!(
        matches!(&ev, EngineEvent::GoalChanged { condition: None }),
        "{ev:?}"
    );

    let replayed = hotl_store::replay(&log_path).expect("replay");
    assert_eq!(replayed.goal, None, "the cleared goal must not survive");
}

/// 0051 G1: a goal loop that never runs a tool is not making progress. Eight
/// consecutive idle not-yet verdicts pause it — one `TurnDone`, and the goal
/// stays set so the next prompt can re-arm it.
#[tokio::test]
async fn eight_idle_not_yet_turns_pause_the_loop_and_keep_the_goal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script: Vec<_> = (0..8).flat_map(|_| idle_turn()).collect();
    let provider = Arc::new(ScriptedProvider::new(script));
    let (mut handle, log_path) = session(provider.clone(), dir.path());

    handle.set_goal(Some("the suite is green".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    let mut expected: Vec<_> = (1..=8).map(|n| (GoalVerdictKind::NotYet, n)).collect();
    expected.push((GoalVerdictKind::Stalled, 8));
    assert_eq!(verdicts(&seen), expected);
    assert_eq!(
        seen.iter()
            .filter(|e| matches!(e, EngineEvent::TurnDone { .. }))
            .count(),
        1,
        "the pause ends the logical turn exactly once"
    );
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, EngineEvent::GoalChanged { condition: None })),
        "a stall is a pause, not a tombstone"
    );
    assert_eq!(
        hotl_store::replay(&log_path)
            .expect("replay")
            .goal
            .as_deref(),
        Some("the suite is green")
    );
    // Eight turn legs and eight evaluations, and no ninth leg.
    assert_eq!(provider.request_count(), 16);
}

/// The reset is the proof the brake counts *idle* turns, not turns: one
/// executed tool at turn 8 buys eight more, so the pause lands at turn 16.
#[tokio::test]
async fn a_tool_call_resets_the_idle_count() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut script: Vec<_> = (0..7).flat_map(|_| idle_turn()).collect();
    // Turn 8 runs a tool, so it is not idle however little it says.
    script.push(ScriptedProvider::tool_call(
        "t1",
        "bash",
        serde_json::json!({"command": "echo ok"}),
    ));
    script.push(ScriptedProvider::text_reply("ran it"));
    script.push(ScriptedProvider::text_reply(
        "VERDICT: not_yet\nREASON: one step done",
    ));
    script.extend((0..8).flat_map(|_| idle_turn()));
    let provider = Arc::new(ScriptedProvider::new(script));
    let (mut handle, log_path) = session(provider.clone(), dir.path());

    handle.set_goal(Some("the suite is green".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    let mut expected: Vec<_> = (1..=16).map(|n| (GoalVerdictKind::NotYet, n)).collect();
    expected.push((GoalVerdictKind::Stalled, 16));
    assert_eq!(verdicts(&seen), expected);
    assert_eq!(
        hotl_store::replay(&log_path)
            .expect("replay")
            .goal
            .as_deref(),
        Some("the suite is green")
    );
    // 15 talk-only legs + 15 evaluations + the tool turn's extra sample.
    assert_eq!(provider.request_count(), 33);
}

/// 0051 G6: an unrecoverable provider failure tombstones the goal, so a
/// resume never re-arms the loop against a dead credential.
#[tokio::test]
async fn an_unrecoverable_error_tombstones_the_goal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("VERDICT: not_yet\nREASON: nothing verified yet"),
        vec![Err(ProviderError::Auth {
            status: Some(401),
            message: "revoked".into(),
            request_id: None,
        })],
    ]));
    let (mut handle, log_path) = session(provider, dir.path());

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    let Some(EngineEvent::TurnDone { outcome, .. }) = seen.last() else {
        unreachable!()
    };
    assert!(matches!(outcome, Outcome::Error { .. }), "{outcome:?}");
    assert_eq!(
        verdicts(&seen),
        vec![(GoalVerdictKind::NotYet, 1), (GoalVerdictKind::Errored, 1)]
    );
    assert!(seen
        .iter()
        .any(|e| matches!(e, EngineEvent::GoalChanged { condition: None })));
    let replayed = hotl_store::replay(&log_path).expect("replay");
    assert_eq!(replayed.goal, None);
    // The tombstone names why, additively — `"error"` beside achieved and
    // impossible. Read from the log itself: `replay` folds `GoalSet` down to
    // the condition and drops the outcome word.
    let raw = std::fs::read_to_string(&log_path).expect("log");
    assert!(
        raw.contains(r#""kind":"goal_set""#) && raw.contains(r#""outcome":"error""#),
        "the goal tombstone must record why it ended: {raw}"
    );
}

/// The other half of the rule: a transient failure is not the owner's to fix,
/// so the goal stays armed and a later prompt picks it back up.
#[tokio::test]
async fn a_transient_error_leaves_the_goal_armed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("VERDICT: not_yet\nREASON: nothing verified yet"),
        vec![Err(ProviderError::Http {
            status: 429,
            message: "slow down".into(),
            retry_after: None,
            request_id: None,
        })],
    ]));
    let (mut handle, log_path) = session(provider, dir.path());

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    let Some(EngineEvent::TurnDone { outcome, .. }) = seen.last() else {
        unreachable!()
    };
    assert!(matches!(outcome, Outcome::Error { .. }), "{outcome:?}");
    assert_eq!(verdicts(&seen), vec![(GoalVerdictKind::NotYet, 1)]);
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, EngineEvent::GoalChanged { condition: None })),
        "a rate limit must not clear the goal"
    );
    assert_eq!(
        hotl_store::replay(&log_path)
            .expect("replay")
            .goal
            .as_deref(),
        Some("finish the work")
    );
}

/// The pause hands control back without giving up: the next user prompt
/// re-enters the gate with a fresh idle budget.
#[tokio::test]
async fn a_stalled_goal_re_arms_on_the_next_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut script: Vec<_> = (0..8).flat_map(|_| idle_turn()).collect();
    script.push(ScriptedProvider::text_reply("done now"));
    script.push(ScriptedProvider::text_reply(
        "VERDICT: met\nREASON: the suite is green",
    ));
    let provider = Arc::new(ScriptedProvider::new(script));
    let (mut handle, log_path) = session(provider, dir.path());

    handle.set_goal(Some("the suite is green".into())).await;
    handle.prompt("go".into()).await;
    let stalled = events_until_turn_done(&mut handle).await;
    assert_eq!(
        verdicts(&stalled).last(),
        Some(&(GoalVerdictKind::Stalled, 8))
    );

    handle.prompt("again".into()).await;
    let resolved = events_until_turn_done(&mut handle).await;
    assert_eq!(verdicts(&resolved), vec![(GoalVerdictKind::Met, 9)]);
    assert_eq!(hotl_store::replay(&log_path).expect("replay").goal, None);
}

/// A tool that blocks on a nested session, as `spawn` and `workflow` do —
/// so 0055 exempts it from the Layer-B subprocess permit entirely.
struct NestingProbe;

impl Tool for NestingProbe {
    fn name(&self) -> &'static str {
        "nest"
    }
    fn description(&self) -> &str {
        "test nesting probe"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn permission(&self, _input: &serde_json::Value) -> Permission {
        Permission::None
    }
    fn awaits_child_session(&self) -> bool {
        true
    }
    fn run<'a>(
        &'a self,
        _input: serde_json::Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, ToolOutcome> {
        Box::pin(async move { ToolOutcome::ok("spawned") })
    }
}

/// A goal making progress through sub-agents must not read as idle. 0055
/// gave `spawn`/`workflow` a subprocess-permit exemption, so a nesting call
/// draws no permit at all; the stall brake counts what `finish_call` saw
/// execute, which is downstream of the permit and independent of it. If the
/// two were ever coupled, this call would count zero and the pause would
/// land at turn 8 instead of turn 16.
#[tokio::test]
async fn a_permit_exempt_nesting_tool_still_counts_as_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut script: Vec<_> = (0..7).flat_map(|_| idle_turn()).collect();
    script.push(ScriptedProvider::tool_call(
        "n1",
        "nest",
        serde_json::json!({}),
    ));
    script.push(ScriptedProvider::text_reply("the child did the work"));
    script.push(ScriptedProvider::text_reply(
        "VERDICT: not_yet\nREASON: the child reported back",
    ));
    script.extend((0..8).flat_map(|_| idle_turn()));
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut registry = Registry::builtin();
    registry.register(Box::new(NestingProbe));
    let (mut handle, log_path) = session_with(provider.clone(), dir.path(), registry);

    handle.set_goal(Some("the suite is green".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    let mut expected: Vec<_> = (1..=16).map(|n| (GoalVerdictKind::NotYet, n)).collect();
    expected.push((GoalVerdictKind::Stalled, 16));
    assert_eq!(
        verdicts(&seen),
        expected,
        "a permit-exempt tool that ran is still a tool that ran"
    );
    assert_eq!(
        hotl_store::replay(&log_path)
            .expect("replay")
            .goal
            .as_deref(),
        Some("the suite is green")
    );
    assert_eq!(provider.request_count(), 33);
}

// ── 0056 T4/T5: evidence, the rubric's post-filter, and machine leaves ─────

/// A step the model has already marked `completed` — the case the whole
/// post-filter exists for. It is also what keeps the TodoGate out of these
/// tests: an open todo makes the turn re-sample, which is a different
/// mechanism entirely.
fn node(id: &str, cmd: &str) -> hotl_types::Todo {
    hotl_types::Todo {
        content: format!("step {id}"),
        status: hotl_types::TodoStatus::Completed,
        id: Some(id.into()),
        validate_cmd: Some(cmd.into()),
        ..Default::default()
    }
}

/// A tool that reports an exit status the way `bash` does, without a shell.
/// `bash` itself resolves against the process-global fsguard root and needs
/// the sandbox floor, neither of which this test is about.
struct FakeBash(i32);

impl Tool for FakeBash {
    fn name(&self) -> &'static str {
        "bash"
    }
    fn description(&self) -> &str {
        "run a command"
    }
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"command":{"type":"string"}},
                           "required":["command"]})
    }
    fn permission(&self, _input: &serde_json::Value) -> Permission {
        Permission::None
    }
    fn run<'a>(
        &'a self,
        _input: serde_json::Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            ToolOutcome::ok("ran it, printed 180ms").with_facts(hotl_tools::OutcomeFacts {
                exit: Some(self.0),
                ..Default::default()
            })
        })
    }
}

/// An empty roster plus the fake. Emptied rather than filtered by name:
/// `Registry::builtin` ships a real `bash`, and `register` refuses a
/// duplicate name.
fn ran(exit: i32) -> Registry {
    let mut out = Registry::builtin().filtered(|_| false);
    out.register(Box::new(FakeBash(exit)));
    out
}

/// The gate's whole point (0056 T4): a scripted `met` while a node's
/// `validate_cmd` is red becomes `not_yet`, with the command named.
#[tokio::test]
async fn a_met_verdict_is_refused_while_a_validate_cmd_is_red() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", serde_json::json!({"command": "cargo test"})),
        ScriptedProvider::text_reply("all good, tests pass"),
        ScriptedProvider::text_reply("VERDICT: met\nREASON: the transcript says so"),
    ]));
    let (mut handle, _) = session_with(provider, dir.path(), ran(1));
    handle
        .set_plan_nodes(vec![node("n1", "cargo test")], Vec::new())
        .await;
    handle.set_goal(Some("the work is finished".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    let v: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            EngineEvent::GoalVerdict {
                verdict,
                reason,
                evidence,
                ..
            } => Some((*verdict, reason.clone(), evidence.clone())),
            _ => None,
        })
        .collect();
    let (kind, reason, evidence) = v.last().expect("a verdict");
    assert_eq!(
        *kind,
        GoalVerdictKind::NotYet,
        "a red validation must refuse a met: {reason}"
    );
    assert!(reason.contains("cargo test"), "{reason}");
    assert_eq!(evidence, &["n1 `cargo test`: red (exit 1)".to_string()]);
}

/// The control: the same script with the command green passes `met` through.
#[tokio::test]
async fn a_met_verdict_stands_when_every_validation_is_green() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", serde_json::json!({"command": "cargo test"})),
        ScriptedProvider::text_reply("done"),
        ScriptedProvider::text_reply("VERDICT: met\nREASON: cargo test exited 0"),
    ]));
    let (mut handle, _) = session_with(provider, dir.path(), ran(0));
    handle
        .set_plan_nodes(vec![node("n1", "cargo test")], Vec::new())
        .await;
    handle.set_goal(Some("the work is finished".into())).await;
    handle.prompt("go".into()).await;

    let seen = events_until_turn_done(&mut handle).await;
    let (kind, evidence) = seen
        .iter()
        .rev()
        .find_map(|e| match e {
            EngineEvent::GoalVerdict {
                verdict, evidence, ..
            } => Some((*verdict, evidence.clone())),
            _ => None,
        })
        .expect("a verdict");
    assert_eq!(kind, GoalVerdictKind::Met);
    assert_eq!(evidence.len(), 1);
    assert!(evidence[0].contains("green"), "{evidence:?}");
}

/// The evaluator reads the harness's own observations, not just the
/// transcript's account of them.
#[tokio::test]
async fn the_evaluator_prompt_carries_the_evidence_block() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("thinking"),
        ScriptedProvider::text_reply("VERDICT: not_yet\nREASON: nothing ran"),
    ]));
    let (mut handle, _) = session_with(provider.clone(), dir.path(), ran(0));
    handle
        .set_plan_nodes(vec![node("n1", "cargo test -p fx")], Vec::new())
        .await;
    handle.set_goal(Some("the suite is green".into())).await;
    handle.prompt("go".into()).await;
    let _ = events_until_turn_done(&mut handle).await;

    let eval = &provider.requests()[1];
    let text = match eval.items[0].as_ref() {
        Item::User { text, .. } => text.clone(),
        other => panic!("the evaluator prompt is a user item: {other:?}"),
    };
    assert!(text.contains("EVIDENCE"), "{text}");
    assert!(text.contains("n1 `cargo test -p fx`: not run"), "{text}");
    assert!(
        eval.system
            .contains("A claim without a command result is not evidence"),
        "the rubric must reach the evaluator"
    );
}

/// 0061 T18: the evaluation runs with the turn already over, so nothing else
/// is on screen while it waits. The announcement precedes its verdict and
/// names the turn the verdict will report.
#[tokio::test]
async fn a_model_evaluation_is_announced_before_its_verdict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("VERDICT: met\nREASON: the work is done"),
    ]));
    let (mut handle, _) = session(provider, dir.path());
    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;
    let seen = events_until_turn_done(&mut handle).await;

    let announced = seen
        .iter()
        .position(|e| matches!(e, EngineEvent::GoalEvaluating { .. }))
        .expect("the evaluation must announce itself");
    let settled = seen
        .iter()
        .position(|e| matches!(e, EngineEvent::GoalVerdict { .. }))
        .expect("the verdict");
    assert!(announced < settled, "announced after the fact");
    let (Some(EngineEvent::GoalEvaluating { turn }), Some(EngineEvent::GoalVerdict { turns, .. })) =
        (seen.get(announced), seen.get(settled))
    else {
        unreachable!()
    };
    assert_eq!(turn, turns, "the notice and the verdict name the same turn");
}

/// A machine leaf costs no call and no wait, so it announces nothing.
#[tokio::test]
async fn a_machine_settled_condition_announces_no_evaluation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("working still"),
    ]));
    let (mut handle, _) = session_with(provider, dir.path(), ran(0));
    handle
        .set_goal(Some("file_exists(\"never-written.json\")".into()))
        .await;
    handle.prompt("go".into()).await;
    let seen = events_until_turn_done(&mut handle).await;
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, EngineEvent::GoalEvaluating { .. })),
        "a free verdict announced a wait"
    );
}

/// T5: a false machine leaf settles the goal with no evaluator call at all —
/// the scripted provider records exactly one request, the turn's own.
#[tokio::test]
async fn a_false_machine_leaf_calls_no_model() {
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("working still"),
    ]));
    let (mut handle, _) = session_with(provider.clone(), dir.path(), ran(0));
    handle
        .set_goal(Some("file_exists(\"never-written.json\")".into()))
        .await;
    handle.prompt("go".into()).await;
    let seen = events_until_turn_done(&mut handle).await;

    assert_eq!(
        verdicts(&seen).first().map(|(k, _)| *k),
        Some(GoalVerdictKind::NotYet)
    );
    assert!(
        provider
            .requests()
            .iter()
            .all(|r| !r.system.contains("You judge whether an agent session")),
        "a false machine leaf must settle the goal with no evaluator call"
    );
}

/// …and a machine leaf that is true, with no prose left, says met without a
/// model either.
#[tokio::test]
async fn a_true_machine_leaf_meets_the_goal_without_a_model() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("out.json"), "{}").expect("write");
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "wrote it",
    )]));
    let (mut handle, _) = session_with(provider.clone(), dir.path(), ran(0));
    handle
        .set_goal(Some("file_exists(\"out.json\")".into()))
        .await;
    handle.prompt("go".into()).await;
    let seen = events_until_turn_done(&mut handle).await;

    assert_eq!(
        verdicts(&seen).first().map(|(k, _)| *k),
        Some(GoalVerdictKind::Met)
    );
    assert!(
        provider
            .requests()
            .iter()
            .all(|r| !r.system.contains("You judge whether an agent session")),
        "a true machine leaf must meet the goal with no evaluator call"
    );
}

/// Three lanes through one provider: the fold's summarize (`compress`), the
/// evaluator (`VERDICT`) and the turn itself, each billed on its own so the
/// goal's reported spend can be attributed to a spender.
struct Lanes {
    main: Arc<ScriptedProvider>,
    summarize: Arc<ScriptedProvider>,
    eval: Arc<ScriptedProvider>,
}

impl Provider for Lanes {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> futures_util::stream::BoxStream<'static, Result<StreamEvent, ProviderError>> {
        if req.system.contains("compress") {
            self.summarize.stream(req)
        } else if req.system.contains("VERDICT") {
            self.eval.stream(req)
        } else {
            self.main.stream(req)
        }
    }
}

/// A sample whose `Completed` reports the token counts the test chose.
fn billed(
    mut script: Vec<Result<StreamEvent, ProviderError>>,
    input_tokens: u64,
    output_tokens: u64,
) -> Vec<Result<StreamEvent, ProviderError>> {
    if let Some(Ok(StreamEvent::Completed { usage, .. })) = script.last_mut() {
        usage.input_tokens = input_tokens;
        usage.output_tokens = output_tokens;
    }
    script
}

fn call(id: &str) -> Item {
    Item::Assistant {
        blocks: vec![serde_json::json!({
            "type": "tool_use", "id": id, "name": "bash", "input": {"command": "ls"}
        })],
        model: None,
    }
}

fn results(id: &str, content: &str) -> Item {
    Item::ToolResults {
        results: vec![hotl_types::ToolResultItem {
            tool_use_id: id.into(),
            content: content.into(),
            is_error: false,
        }],
    }
}

/// A finished turn whose one result is already past 80% of the window below:
/// the goal turn folds before it samples at all.
fn oversized_history() -> Vec<Item> {
    vec![
        Item::User {
            text: "first".into(),
            synthetic: None,
            images: Vec::new(),
        },
        call("t1"),
        results("t1", &"y".repeat(2_600)),
        Item::Assistant {
            blocks: vec![serde_json::json!({"type": "text", "text": "listed"})],
            model: None,
        },
    ]
}

fn goal_usage(events: &[EngineEvent]) -> hotl_types::TokenUsage {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            EngineEvent::GoalVerdict { usage, .. } => Some(*usage),
            _ => None,
        })
        .expect("a verdict")
}

fn done_usage(events: &[EngineEvent]) -> hotl_types::TokenUsage {
    match events.last() {
        Some(EngineEvent::TurnDone { usage, .. }) => *usage,
        other => panic!("the last event is the TurnDone: {other:?}"),
    }
}

/// A window small enough to force one rung of the context ladder, with the
/// cheap rung off (`keep_results_turns: 0`) so the fold is what fires.
fn folding_config() -> EngineConfig {
    EngineConfig {
        model: "test-model".into(),
        context_window: 1_000,
        keep_results_turns: 0,
        max_turns: 10,
        ..Default::default()
    }
}

/// 0051 T4, tracker 172: the goal reports what the goal cost, the fold
/// included. `TurnEnd::Compact` parks the ending segment and the summarizer
/// in `carry_usage` — the final `TurnDone` finds them there, but the gate
/// used to see only the segment *after* the fold, so a goal loop that folded
/// showed a progress line and a verdict lower than what was billed.
#[tokio::test]
async fn a_goal_turn_that_folds_counts_the_summarizer_in_its_spend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = Arc::new(ScriptedProvider::new(vec![billed(
        ScriptedProvider::text_reply("finished"),
        10,
        5,
    )]));
    let summarize = Arc::new(ScriptedProvider::new(vec![billed(
        ScriptedProvider::text_reply("GOAL: keep going"),
        700,
        40,
    )]));
    let eval = Arc::new(ScriptedProvider::new(vec![billed(
        ScriptedProvider::text_reply("VERDICT: met\nREASON: the work is done"),
        20,
        7,
    )]));
    let provider = Arc::new(Lanes {
        main: Arc::clone(&main),
        summarize: Arc::clone(&summarize),
        eval: Arc::clone(&eval),
    });
    let (mut handle, _) = session_seeded(
        provider,
        dir.path(),
        Registry::builtin(),
        folding_config(),
        oversized_history(),
    );

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;
    let seen = events_until_turn_done(&mut handle).await;

    assert!(
        seen.iter()
            .any(|e| matches!(e, EngineEvent::Compacted { .. })),
        "the turn must fold for this test to mean anything"
    );
    // One of each: a second summarize (a speculative digest, say) would move
    // the numbers below without moving the defect.
    assert_eq!(summarize.request_count(), 1, "one fold to account for");
    assert_eq!(main.request_count(), 1, "one segment after the fold");
    assert_eq!(eval.request_count(), 1, "one evaluation");
    assert_eq!(verdicts(&seen), vec![(GoalVerdictKind::Met, 1)]);

    let goal = goal_usage(&seen);
    assert_eq!(
        goal.input_tokens,
        10 + 700 + 20,
        "segment + summarizer + evaluator: {goal:?}"
    );
    assert_eq!(goal.output_tokens, 5 + 40 + 7, "{goal:?}");
    // The two are the same billing seen twice, so this catches the fix
    // overshooting as loudly as it catches the miss: the goal was set for
    // this one prompt, so its spend is exactly the prompt's.
    assert_eq!(
        goal,
        done_usage(&seen),
        "the goal reports what the turn does"
    );
}

/// The clear rung's half of the same rule (0057): `TurnEnd::Clear` parks the
/// segment that was running when the stubs were minted, and the goal must
/// count it. The abandoned speculative digest rides the same line and is not
/// asserted here — `abandon_speculation` deliberately does not wait, so what
/// it reports is a race (tracker 171), not a number a test can pin.
#[tokio::test]
async fn a_goal_turn_that_clears_counts_the_segment_it_respawned() {
    let dir = tempfile::tempdir().expect("tempdir");
    let big = dir.path().join("big.txt");
    // Sized so the read result tips the estimate over 60% (the clear) only
    // after the first sample, and so the projection falls back under it once
    // the seeded result is a stub — nothing speculates, nothing folds.
    std::fs::write(&big, "y".repeat(1_050)).expect("fixture");
    let path = big.to_str().expect("utf8 path").to_string();
    let main = Arc::new(ScriptedProvider::new(vec![
        billed(
            ScriptedProvider::tool_call("t2", "read", serde_json::json!({ "path": path })),
            300,
            20,
        ),
        billed(ScriptedProvider::text_reply("finished"), 10, 5),
    ]));
    let summarize = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "GOAL: keep going",
    )]));
    let eval = Arc::new(ScriptedProvider::new(vec![billed(
        ScriptedProvider::text_reply("VERDICT: met\nREASON: the work is done"),
        20,
        7,
    )]));
    let provider = Arc::new(Lanes {
        main: Arc::clone(&main),
        summarize: Arc::clone(&summarize),
        eval: Arc::clone(&eval),
    });
    let config = EngineConfig {
        // One turn of results protected, so the seeded turn's is clearable.
        keep_results_turns: 1,
        ..folding_config()
    };
    let (mut handle, _) = session_seeded(
        provider,
        dir.path(),
        Registry::builtin(),
        config,
        vec![
            Item::User {
                text: "first".into(),
                synthetic: None,
                images: Vec::new(),
            },
            call("t1"),
            results("t1", &"y".repeat(1_350)),
            Item::Assistant {
                blocks: vec![serde_json::json!({"type": "text", "text": "listed"})],
                model: None,
            },
        ],
    );

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;
    let seen = events_until_turn_done(&mut handle).await;

    assert!(
        seen.iter()
            .any(|e| matches!(e, EngineEvent::Cleared { .. })),
        "the clear rung must fire for this test to mean anything"
    );
    assert_eq!(summarize.request_count(), 0, "the cheap rung, not the fold");
    assert_eq!(
        main.request_count(),
        2,
        "one segment each side of the clear"
    );
    assert_eq!(verdicts(&seen), vec![(GoalVerdictKind::Met, 1)]);

    let goal = goal_usage(&seen);
    assert_eq!(
        goal.input_tokens,
        300 + 10 + 20,
        "the pre-clear segment counts too: {goal:?}"
    );
    assert_eq!(goal.output_tokens, 20 + 5 + 7, "{goal:?}");
    assert_eq!(
        goal,
        done_usage(&seen),
        "the goal reports what the turn does"
    );
}

/// The other direction, and the reason the fold's tokens are billed to the
/// goal where they land rather than read back off `carry_usage` at the gate:
/// carry outlives a *not yet* turn (the branch that suppresses `TurnDone`
/// folds the turn's own usage into it), so a gate that read carry would
/// count the whole loop again on every later turn.
#[tokio::test]
async fn a_folded_goal_loop_counts_the_fold_once_across_turns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = Arc::new(ScriptedProvider::new(vec![
        billed(ScriptedProvider::text_reply("working"), 10, 5),
        billed(ScriptedProvider::text_reply("finished"), 10, 5),
    ]));
    let summarize = Arc::new(ScriptedProvider::new(vec![billed(
        ScriptedProvider::text_reply("GOAL: keep going"),
        700,
        40,
    )]));
    let eval = Arc::new(ScriptedProvider::new(vec![
        billed(
            ScriptedProvider::text_reply("VERDICT: not_yet\nREASON: nothing verified yet"),
            20,
            7,
        ),
        billed(
            ScriptedProvider::text_reply("VERDICT: met\nREASON: the work is done"),
            20,
            7,
        ),
    ]));
    let provider = Arc::new(Lanes {
        main: Arc::clone(&main),
        summarize: Arc::clone(&summarize),
        eval: Arc::clone(&eval),
    });
    let (mut handle, _) = session_seeded(
        provider,
        dir.path(),
        Registry::builtin(),
        folding_config(),
        oversized_history(),
    );

    handle.set_goal(Some("finish the work".into())).await;
    handle.prompt("go".into()).await;
    let seen = events_until_turn_done(&mut handle).await;

    assert_eq!(summarize.request_count(), 1, "one fold in the whole loop");
    assert_eq!(
        verdicts(&seen),
        vec![(GoalVerdictKind::NotYet, 1), (GoalVerdictKind::Met, 2)]
    );
    let goal = goal_usage(&seen);
    assert_eq!(
        goal.input_tokens,
        700 + 2 * (10 + 20),
        "the fold once, both turns and both evaluations: {goal:?}"
    );
    assert_eq!(goal.output_tokens, 40 + 2 * (5 + 7), "{goal:?}");
    assert_eq!(
        goal,
        done_usage(&seen),
        "the goal reports what the turn does"
    );
}

struct HungStop {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
}

impl hotl_engine::hooks::Hooks for HungStop {
    fn pre_tool<'a>(
        &'a self,
        _actor: &'a str,
        _name: &'a str,
        _input: &'a serde_json::Value,
    ) -> futures_util::future::BoxFuture<'a, hotl_engine::hooks::PreToolDecision> {
        Box::pin(std::future::ready(
            hotl_engine::hooks::PreToolDecision::Continue,
        ))
    }
    fn post_tool<'a>(
        &'a self,
        _actor: &'a str,
        _name: &'a str,
        _result: &'a str,
        _truncated: bool,
    ) -> futures_util::future::BoxFuture<'a, Option<String>> {
        Box::pin(std::future::ready(None))
    }
    fn on_stop<'a>(
        &'a self,
        _actor: &'a str,
        _outcome: &'a str,
    ) -> futures_util::future::BoxFuture<'a, hotl_engine::hooks::StopDecision> {
        let _ = self.entered.send(());
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn esc_before_the_next_goal_turn_ends_the_loop_as_cancelled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("working"),
        ScriptedProvider::text_reply("must never be sampled"),
    ]));
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider: provider.clone(),
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.path().to_path_buf(),
        hooks: Some(Arc::new(HungStop {
            entered: entered_tx,
        })),
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });

    handle
        .set_goal(Some("file_exists(\"absent.txt\")".into()))
        .await;
    handle.prompt("go".into()).await;
    tokio::time::timeout(Duration::from_secs(30), entered_rx.recv())
        .await
        .expect("the stop hook never ran")
        .expect("signal channel closed");
    handle.interrupt();

    let seen = tokio::time::timeout(Duration::from_secs(10), events_until_turn_done(&mut handle))
        .await
        .expect("Esc must end the goal loop");
    let Some(EngineEvent::TurnDone { outcome, .. }) = seen.last() else {
        unreachable!()
    };
    assert_eq!(*outcome, Outcome::Cancelled);
    assert_eq!(provider.request_count(), 1, "no goal turn after Esc");
    assert_eq!(
        hotl_store::replay(&log_path)
            .expect("replay")
            .goal
            .as_deref(),
        Some("file_exists(\"absent.txt\")")
    );
}
