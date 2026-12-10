//! `Notification` (tier-1 gap #7, the `hotl watch`/desktop seam): the engine
//! tells hooks when the agent blocks on a human (`Blocked`), completes a turn
//! (`Done`), and goes idle awaiting the next prompt (`Idle`) — fire-and-forget,
//! never awaited on the turn's hot path.

use std::sync::Arc;
use std::time::Duration;

use hotl_engine::hooks::InProcessHooks;
use hotl_engine::{spawn_session, AskReply, EngineConfig, EngineEvent, NotificationKind, Outcome};
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_testkit::session_deps;
use hotl_tools::{AskUserTool, Registry};
use serde_json::json;
use tokio::sync::mpsc;

#[hotl_test_macros::test]
async fn notification_hook_sees_blocked_then_done_then_idle_in_order() {
    for _ in 0..200 {
        blocked_then_done_then_idle().await;
    }
}

async fn blocked_then_done_then_idle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    // `write` always needs an ask under the default (Ask-mode) rules — the
    // permission surfacing that must fire `Blocked` before it reaches the
    // human.
    let write_path = dir.path().join("x.txt");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call(
            "t1",
            "write",
            json!({"path": write_path.to_str().unwrap(), "content": "hi"}),
        ),
        ScriptedProvider::text_reply("done"),
    ]));
    let (tx, mut rx) = mpsc::unbounded_channel::<(NotificationKind, String)>();
    let hooks = InProcessHooks::new().on_notification(move |kind, detail| {
        let _ = tx.send((kind, detail.to_string()));
    });
    let mut deps = session_deps(provider, log);
    deps.system = "sys".into();
    deps.hooks = Some(Arc::new(hooks));
    deps.config = config;
    let mut handle = spawn_session(deps);

    handle.prompt("go".into()).await;

    loop {
        let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        match ev {
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::TurnDone { outcome, .. } => {
                assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
                break;
            }
            _ => {}
        }
    }

    let mut seen = Vec::new();
    for _ in 0..3 {
        let (kind, detail) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("a notification must arrive")
            .expect("channel closed early");
        seen.push((kind, detail));
    }
    assert!(
        matches!(seen[0].0, NotificationKind::Blocked),
        "the permission ask must notify Blocked first: {:?}",
        seen
    );
    assert!(
        matches!(seen[1].0, NotificationKind::Done),
        "turn completion must notify Done second: {:?}",
        seen
    );
    assert!(seen[1].1.contains("done"), "{:?}", seen[1]);
    assert!(
        matches!(seen[2].0, NotificationKind::Idle),
        "an empty queue must notify Idle last: {:?}",
        seen
    );
}

// Multi-thread runtime, deliberately: the hook below blocks its worker until
// released, which on the default current-thread flavor would wedge the whole
// event loop even with a correct (detached) engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_notification_hook_never_stalls_turn_done() {
    // Causal, not wall-clock: the hook blocks until the test releases it
    // *after* seeing `TurnDone`, so an engine that awaited the hook on the
    // hot path deadlocks into the timeout deterministically. (The previous
    // shape asserted a 500ms budget, which a slow Windows CI runner missed
    // by 6ms with a perfectly healthy engine.)
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "done",
    )]));
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let hook_gate = Arc::clone(&gate);
    let hooks = InProcessHooks::new().on_notification(move |_kind, _detail| {
        let (lock, cvar) = &*hook_gate;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = cvar.wait(released).unwrap();
        }
    });
    let mut deps = session_deps(provider, log);
    deps.system = "sys".into();
    deps.hooks = Some(Arc::new(hooks));
    deps.config = config;
    let mut handle = spawn_session(deps);

    handle.prompt("go".into()).await;
    let mut done = false;
    let waited = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = handle.events.recv().await {
            if matches!(ev, EngineEvent::TurnDone { .. }) {
                done = true;
                break;
            }
        }
    })
    .await;
    // Release the hook before asserting, on both paths: on success it lets
    // the blocked workers wind down so runtime teardown stays prompt; on
    // failure it frees them so the test panics cleanly instead of wedging.
    let (lock, cvar) = &*gate;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
    waited.expect("TurnDone must not wait on the notification hook");
    assert!(done, "event channel closed before TurnDone");
}

/// Finding 2 (IMPORTANT): `Notification::Blocked` must also fire at the
/// `ask_user` structured-question surface (`hotl_engine::question_sink`),
/// not just `Turn::ask` (the permission-ask surface) — this is the dominant
/// "agent needs input" signal, the exact thing `hotl watch` exists to
/// surface. Wires `question_sink` the same way `ask_user.rs` does (a
/// pre-split command/event channel, since the sink needs live senders
/// before the actor exists), but also threads a `hooks` handle and the
/// session's own `NotificationDrain` through — the two arguments this test
/// exists to prove actually reach `question_sink` and actually fire.
#[hotl_test_macros::test]
async fn ask_user_question_fires_a_blocked_notification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call(
            "t1",
            "ask_user",
            json!({
                "header": "Scope", "prompt": "How far?",
                "options": [{"label": "MVP"}, {"label": "Full"}]
            }),
        ),
        ScriptedProvider::text_reply("done"),
    ]));
    let (tx, mut rx) = mpsc::unbounded_channel::<(NotificationKind, String)>();
    let hooks: Arc<dyn hotl_engine::hooks::Hooks> =
        Arc::new(InProcessHooks::new().on_notification(move |kind, detail| {
            let _ = tx.send((kind, detail.to_string()));
        }));

    let (cmd_tx, cmd_rx) = hotl_engine::session_channel();
    let (event_tx, event_rx) = hotl_engine::event_channel();
    let notifications = hotl_engine::hooks::NotificationDrain::new();
    let mut registry = Registry::builtin();
    registry.register(Box::new(AskUserTool::new(hotl_engine::question_sink(
        cmd_tx.downgrade(),
        event_tx.downgrade(),
        Some(hooks.clone()),
        notifications.clone(),
    ))));
    let mut deps = session_deps(provider, log);
    deps.registry = Arc::new(registry);
    deps.system = "sys".into();
    deps.hooks = Some(hooks);
    deps.config = config;
    let mut handle = hotl_engine::spawn_session_with_channels(
        deps,
        cmd_tx,
        cmd_rx,
        event_tx,
        event_rx,
        notifications,
    );

    handle.prompt("go".into()).await;

    loop {
        let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        match ev {
            EngineEvent::Question { reply, .. } => {
                let _ = reply.send(hotl_types::QuestionAnswer::Selected(vec!["MVP".into()]));
            }
            EngineEvent::TurnDone { outcome, .. } => {
                assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
                break;
            }
            _ => {}
        }
    }

    // Fire-and-forget: poll rather than assume it's already landed.
    let (kind, detail) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a Blocked notification must arrive from the ask_user surface")
        .expect("channel closed early");
    assert!(
        matches!(kind, NotificationKind::Blocked),
        "ask_user surfacing a question must notify Blocked: {kind:?}"
    );
    assert_eq!(
        detail, "Scope",
        "the detail should be the question's header"
    );
}

struct SlowRecorder {
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

impl hotl_engine::hooks::Hooks for SlowRecorder {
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
    fn on_notification<'a>(
        &'a self,
        _actor: &'a str,
        _kind: NotificationKind,
        detail: &'a str,
    ) -> futures_util::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            self.seen.lock().unwrap().push(detail.to_string());
        })
    }
}

#[hotl_test_macros::test]
async fn finish_waits_for_a_notification_queued_while_the_engine_shuts_down() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder: Arc<dyn hotl_engine::hooks::Hooks> =
        Arc::new(SlowRecorder { seen: seen.clone() });
    let drain = hotl_engine::hooks::NotificationDrain::new();
    let late = drain.clone();
    let hooks = InProcessHooks::new().on_session_end(move || {
        hotl_engine::hooks::notify(&recorder, &late, NotificationKind::Idle, "late");
    });
    let mut deps = session_deps(Arc::new(ScriptedProvider::new(vec![])), log);
    deps.system = "sys".into();
    deps.hooks = Some(Arc::new(hooks));
    deps.config = config;
    let (cmd_tx, cmd_rx) = hotl_engine::session_channel();
    let (event_tx, event_rx) = hotl_engine::event_channel();
    let handle =
        hotl_engine::spawn_session_with_channels(deps, cmd_tx, cmd_rx, event_tx, event_rx, drain);
    tokio::time::timeout(
        Duration::from_secs(30),
        handle.finish(Duration::from_secs(10)),
    )
    .await
    .expect("finish returned");
    assert_eq!(*seen.lock().unwrap(), vec!["late".to_string()]);
}
