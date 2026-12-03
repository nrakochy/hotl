//! `UserPromptSubmit` (tier-1 gap #7): a hook's `additionalContext` becomes
//! one tagged `SystemReminder` user item committed right after the prompt it
//! answers — never a system-prompt edit (prefix-cache stability).

use std::sync::Arc;
use std::time::Duration;

use hotl_engine::hooks::InProcessHooks;
use hotl_engine::{spawn_session, EngineConfig, EngineEvent, Outcome, SessionDeps};
use hotl_platform::SystemClock;
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Registry};
use hotl_types::{Item, SyntheticReason};

#[tokio::test]
async fn user_prompt_hook_injects_additional_context_after_the_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "done",
    )]));
    let hooks = InProcessHooks::new().on_user_prompt(|prompt| {
        assert_eq!(prompt, "go");
        Some("remember: use pnpm".to_string())
    });
    let mut handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.path().to_path_buf(),
        hooks: Some(Arc::new(hooks)),
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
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
        if let EngineEvent::TurnDone { outcome, .. } = ev {
            assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
            break;
        }
    }

    let replayed = hotl_store::replay(&log_path).expect("replay");
    // The prompt, then the injected reminder, positioned right after it.
    let prompt_idx = replayed
        .items
        .iter()
        .position(|i| matches!(i, Item::User { text, synthetic: None, .. } if text == "go"))
        .expect("the prompt itself must be in the projection");
    let reminder_idx = replayed
        .items
        .iter()
        .position(|i| {
            matches!(
                i,
                Item::User {
                    synthetic: Some(SyntheticReason::SystemReminder),
                    text,
                    ..
                } if text.contains("remember: use pnpm")
            )
        })
        .expect("the hook's additionalContext must land as a SystemReminder item");
    assert_eq!(
        reminder_idx,
        prompt_idx + 1,
        "the reminder must be positioned immediately after the prompt"
    );
}

#[tokio::test]
async fn multiple_user_prompt_hooks_concatenate_into_one_item() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "done",
    )]));
    let hooks = InProcessHooks::new()
        .on_user_prompt(|_p| Some("first".to_string()))
        .on_user_prompt(|_p| Some("second".to_string()));
    let mut handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.path().to_path_buf(),
        hooks: Some(Arc::new(hooks)),
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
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

    let replayed = hotl_store::replay(&log_path).expect("replay");
    let reminders: Vec<&Item> = replayed
        .items
        .iter()
        .filter(|i| {
            matches!(
                i,
                Item::User {
                    synthetic: Some(SyntheticReason::SystemReminder),
                    ..
                }
            )
        })
        .collect();
    // One item per commit point (Innovation #7) — not two adjacent items.
    assert_eq!(
        reminders.len(),
        1,
        "expected exactly one merged reminder item"
    );
    let Item::User { text, .. } = reminders[0] else {
        unreachable!()
    };
    assert!(text.contains("first") && text.contains("second"), "{text}");
}

#[tokio::test]
async fn no_hooks_means_no_injected_reminder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "done",
    )]));
    let mut handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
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
    let replayed = hotl_store::replay(&log_path).expect("replay");
    assert!(!replayed.items.iter().any(|i| matches!(
        i,
        Item::User {
            synthetic: Some(SyntheticReason::SystemReminder),
            ..
        }
    )));
}

struct HungUserPrompt {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
}

impl hotl_engine::hooks::Hooks for HungUserPrompt {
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
    fn on_user_prompt<'a>(
        &'a self,
        _actor: &'a str,
        _prompt: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Option<String>> {
        let _ = self.entered.send(());
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn esc_during_the_prompt_hook_starts_no_sample() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let log_path = log.path().to_path_buf();
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "must never be sampled",
    )]));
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
        hooks: Some(Arc::new(HungUserPrompt {
            entered: entered_tx,
        })),
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });

    handle.prompt("go".into()).await;
    tokio::time::timeout(Duration::from_secs(30), entered_rx.recv())
        .await
        .expect("the prompt hook never ran")
        .expect("signal channel closed");
    let pressed = std::time::Instant::now();
    handle.interrupt();
    let outcome = loop {
        let ev = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        if let EngineEvent::TurnDone { outcome, .. } = ev {
            break outcome;
        }
    };
    assert!(
        pressed.elapsed() < hotl_engine::hooks::HOOK_CALL_TIMEOUT / 3,
        "the hook was waited out instead of stopped: {:?}",
        pressed.elapsed()
    );
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(provider.request_count(), 0, "no sample after Esc");
    let replayed = hotl_store::replay(&log_path).expect("replay");
    assert!(
        replayed
            .items
            .iter()
            .any(|i| matches!(i, Item::User { text, synthetic: None, .. } if text == "go")),
        "the prompt stays in the log"
    );
}
