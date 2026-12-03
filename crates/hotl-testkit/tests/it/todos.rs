//! `SessionCmd::SetTodos` appends a durable `todos` entry (mirrors
//! `rename.rs`/`set_mode.rs`) and emits `TodosChanged`. The list itself is
//! ephemeral session context: it rides the snapshot's *ephemeral tail* (like
//! the MOIM turn-context block) but never lands in the durable projection
//! replay reconstructs — nor in the request's durable `items`.

use std::sync::Arc;
use std::time::Duration;

use hotl_engine::{spawn_session, EngineConfig, EngineEvent, SessionDeps};
use hotl_platform::SystemClock;
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Registry};
use hotl_types::{EntryPayload, Item, SyntheticReason, Todo, TodoStatus};

fn todo(content: &str, status: TodoStatus) -> Todo {
    Todo {
        content: content.into(),
        status,
        active_form: None,
        ..Default::default()
    }
}

fn is_todos<I: std::borrow::Borrow<Item>>(item: &I) -> bool {
    matches!(
        item.borrow(),
        Item::User {
            synthetic: Some(SyntheticReason::Todos),
            ..
        }
    )
}

#[tokio::test]
async fn set_todos_appends_a_durable_entry_and_emits_todos_changed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let mut handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider: Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
            "ok",
        )])),
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });

    let sent = vec![
        todo("wire the gate", TodoStatus::InProgress),
        todo("write docs", TodoStatus::Pending),
    ];
    handle.set_todos(sent.clone()).await;

    // Drain events until TodosChanged shows up (SetTodos is processed FIFO
    // by the actor, ahead of anything sent after it).
    let mut saw_changed = None;
    for _ in 0..8 {
        let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        if let EngineEvent::TodosChanged { items } = ev {
            saw_changed = Some(items);
            break;
        }
    }
    assert_eq!(saw_changed, Some(sent.clone()));

    // (a)+(reload): the durable log carries exactly the one `Todos` entry,
    // last-wins shape (log-only, like `Rename`/`ModeSet`).
    let logged: Vec<Vec<Todo>> = std::fs::read_to_string(&log_path)
        .expect("read log")
        .lines()
        .filter_map(|l| serde_json::from_str::<hotl_types::Entry>(l).ok())
        .filter_map(|e| match e.payload {
            EntryPayload::Todos { items, .. } => Some(items),
            _ => None,
        })
        .collect();
    assert_eq!(logged, vec![sent]);
}

#[tokio::test]
async fn the_todo_reminder_rides_the_snapshot_but_never_the_durable_projection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "ok",
    )]));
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
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });

    handle
        .set_todos(vec![todo("wire the gate", TodoStatus::InProgress)])
        .await;
    handle.prompt("go".into()).await;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        if matches!(ev, EngineEvent::TurnDone { .. }) {
            break;
        }
    }

    // The model saw the reminder — on the request's EPHEMERAL channel, which
    // is the only place it can appear...
    let request = provider.last_request().expect("one request");
    let last = request
        .ephemeral_tail
        .last()
        .expect("the reminder rides the tail");
    match &**last {
        Item::User {
            text, synthetic, ..
        } => {
            assert_eq!(*synthetic, Some(SyntheticReason::Todos));
            assert!(text.contains("[~] wire the gate"), "text: {text}");
        }
        other => panic!("expected the todo reminder in the tail, got {other:?}"),
    }
    // ...and never on the durable one the cache breakpoint planner reads.
    assert!(
        !request.items.iter().any(is_todos),
        "`items` is durable-only: {:#?}",
        request.items
    );

    // ...but replay's projection (what the durable log actually holds)
    // carries no such item — the reminder never got committed.
    let replayed = hotl_store::replay(&log_path).expect("replay");
    assert!(
        !replayed.items.iter().any(is_todos),
        "the todo reminder must never land in the durable projection"
    );
}

/// Task 3 Step 1(c): a resumed actor's live todos come back from the
/// replayed log — mirrors the `Rename`/`ModeSet` resume-inheritance shape.
/// This drives `SessionDeps::initial_todos` (the seeding mechanism) the same
/// way `hotl`'s `session/load` resume path does: replay the parent log, then
/// hand the replayed `todos` to a fresh actor's starting state — never a
/// post-spawn `SetTodos` call, so resume never appends a second `Todos`
/// entry to the log.
#[tokio::test]
async fn a_resumed_actor_seeds_its_live_todos_from_the_replayed_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();

    // The "parent" session: durably records a todo list, same as a real
    // `todo_write` call would via `SetTodos`.
    let mut parent_log =
        SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let parent_path = parent_log.path().to_path_buf();
    let restored = vec![todo("finish the gate", TodoStatus::InProgress)];
    parent_log
        .append(
            &EntryPayload::Todos {
                decisions: Vec::new(),
                items: restored.clone(),
            },
            1,
        )
        .expect("append todos");
    drop(parent_log);

    let replayed = hotl_store::replay(&parent_path).expect("replay");
    assert_eq!(
        replayed.todos, restored,
        "sanity: the fixture actually replays"
    );

    // The "resumed" session: a fresh log/actor seeded from the replayed
    // todos — no `set_todos()` call on this handle at all.
    let child_log =
        SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let child_log_path = child_log.path().to_path_buf();
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "ok",
    )]));
    let mut handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider: provider.clone(),
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log: child_log,
        system: "sys".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: replayed.todos,
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });

    handle.prompt("go".into()).await;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        if matches!(ev, EngineEvent::TurnDone { .. }) {
            break;
        }
    }

    // The seeded list reached `turn.rs`'s reminder injection, same as a live
    // `set_todos()` would — proving the actor's *starting* state carried it.
    let request = provider.last_request().expect("one request");
    let last = request
        .ephemeral_tail
        .last()
        .expect("the reminder rides the tail");
    match &**last {
        Item::User {
            text, synthetic, ..
        } => {
            assert_eq!(*synthetic, Some(SyntheticReason::Todos));
            assert!(text.contains("[~] finish the gate"), "text: {text}");
        }
        other => panic!("expected the todo reminder in the tail, got {other:?}"),
    }
    assert!(
        !request.items.iter().any(is_todos),
        "`items` is durable-only"
    );

    // Seeding must not re-log: the resumed session's own log carries no
    // `Todos` entry of its own (it never called `SetTodos`).
    let logged: Vec<Vec<Todo>> = std::fs::read_to_string(&child_log_path)
        .expect("read log")
        .lines()
        .filter_map(|l| serde_json::from_str::<hotl_types::Entry>(l).ok())
        .filter_map(|e| match e.payload {
            EntryPayload::Todos { items, .. } => Some(items),
            _ => None,
        })
        .collect();
    assert!(
        logged.is_empty(),
        "seeding initial_todos must not append a duplicate durable Todos entry: {logged:?}"
    );
}

#[tokio::test]
async fn a_failed_todo_append_leaves_the_old_list() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
    let old = vec![todo("keep me", TodoStatus::InProgress)];
    let mut handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider: Arc::new(ScriptedProvider::new(Vec::new())),
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: old.clone(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });

    handle
        .set_todos(vec![todo("never saved", TodoStatus::Pending)])
        .await;
    handle
        .present_plan(
            "plan".into(),
            vec![todo("never shown", TodoStatus::Pending)],
        )
        .await;
    tokio::time::timeout(Duration::from_secs(30), handle.context_breakdown())
        .await
        .expect("breakdown timeout");

    while let Ok(ev) = handle.events.try_recv() {
        assert!(
            !matches!(
                ev,
                EngineEvent::TodosChanged { .. } | EngineEvent::PlanPresented { .. }
            ),
            "a list that was not saved was announced: {ev:?}"
        );
    }
    assert_eq!(handle.head().borrow().plan_state().todos, old);
}
