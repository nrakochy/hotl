use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hotl_engine::{AskReply, EngineConfig, EngineEvent, Outcome, SessionDeps};
use hotl_platform::SystemClock;
use hotl_provider::Provider;
use hotl_store::SessionLog;
use hotl_tools::{rules::Rules, Registry};
use hotl_types::{Entry, EntryPayload, Item};
use tokio::sync::mpsc;

pub const WAIT_LIMIT: Duration = Duration::from_secs(60);

pub const DEFAULT_SYSTEM: &str = "test-system";

pub fn session_deps(provider: Arc<dyn Provider>, log: SessionLog) -> SessionDeps {
    SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        system: DEFAULT_SYSTEM.into(),
        cwd: log.dir().to_path_buf(),
        log,
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config: EngineConfig::default(),
    }
}

pub async fn next_event(events: &mut mpsc::Receiver<EngineEvent>) -> EngineEvent {
    tokio::time::timeout(WAIT_LIMIT, events.recv())
        .await
        .expect("no engine event arrived within the time limit")
        .expect("the session's event channel closed")
}

pub fn event_name(event: &EngineEvent) -> String {
    let debug = format!("{event:?}");
    debug.split('(').next().unwrap_or_default().to_string()
}

pub async fn run_to_done(events: &mut mpsc::Receiver<EngineEvent>) -> (Outcome, Vec<String>) {
    let mut names = Vec::new();
    loop {
        let event = next_event(events).await;
        names.push(event_name(&event));
        match event {
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::TurnDone { outcome, .. } => return (outcome, names),
            _ => {}
        }
    }
}

pub fn entries(log_path: &Path) -> Vec<Entry> {
    std::fs::read_to_string(log_path)
        .expect("read log")
        .lines()
        .map(|l| serde_json::from_str(l).expect("parse entry"))
        .collect()
}

pub fn items(log_path: &Path) -> Vec<Item> {
    entries(log_path)
        .into_iter()
        .filter_map(|e| match e.payload {
            EntryPayload::Item { item } => Some(item),
            _ => None,
        })
        .collect()
}

pub fn kinds(log_path: &Path) -> Vec<String> {
    entries(log_path)
        .iter()
        .map(|e| {
            serde_json::to_value(&e.payload)
                .ok()
                .and_then(|v| v.get("kind").and_then(|k| k.as_str().map(String::from)))
                .unwrap_or_else(|| "?".into())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_engine::spawn_session;
    use hotl_provider::ScriptedProvider;
    use hotl_store::Masker;

    fn user(text: &str) -> Item {
        Item::User {
            text: text.into(),
            synthetic: None,
            images: Vec::new(),
        }
    }

    fn fresh_log(dir: &Path) -> SessionLog {
        SessionLog::create(dir, "test-model", None, Masker::empty(), 0).expect("session log")
    }

    #[test]
    fn session_deps_carries_the_harness_defaults_and_takes_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = fresh_log(dir.path());
        let log_dir = log.dir().to_path_buf();
        let deps = SessionDeps {
            config: EngineConfig {
                max_turns: 3,
                ..EngineConfig::default()
            },
            ..session_deps(Arc::new(ScriptedProvider::new(Vec::new())), log)
        };
        assert_eq!(deps.system, DEFAULT_SYSTEM);
        assert_eq!(deps.cwd, log_dir);
        assert!(!deps.sandbox_enforced);
        assert!(deps.hooks.is_none());
        assert!(deps.initial_items.is_empty());
        assert!(deps.initial_goal.is_none());
        assert_eq!(deps.config.max_turns, 3);
    }

    #[tokio::test]
    async fn next_event_returns_the_event_that_is_waiting() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(EngineEvent::TextDelta("hi".into()))
            .await
            .expect("send");
        let event = next_event(&mut rx).await;
        assert!(matches!(event, EngineEvent::TextDelta(t) if t == "hi"));
    }

    #[tokio::test]
    #[should_panic(expected = "event channel closed")]
    async fn next_event_panics_when_the_session_is_gone() {
        let (tx, mut rx) = mpsc::channel::<EngineEvent>(1);
        drop(tx);
        next_event(&mut rx).await;
    }

    #[tokio::test]
    async fn run_to_done_allows_each_ask_and_returns_the_outcome() {
        let outside = tempfile::tempdir().expect("tempdir");
        let file = outside.path().join("f.txt");
        std::fs::write(&file, "body").expect("fixture");
        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::tool_call(
                "t1",
                "read",
                serde_json::json!({"path": file.to_str().expect("utf8 path")}),
            ),
            ScriptedProvider::text_reply("done"),
        ]));
        let dir = tempfile::tempdir().expect("tempdir");
        let mut handle = spawn_session(session_deps(provider, fresh_log(dir.path())));
        handle.prompt("go".into()).await;
        let (outcome, names) = run_to_done(&mut handle.events).await;
        assert_eq!(
            outcome,
            Outcome::Done {
                text: "done".into()
            }
        );
        assert!(names.iter().any(|n| n == "Ask"), "{names:?}");
        assert_eq!(names.last().map(String::as_str), Some("TurnDone"));
    }

    #[test]
    fn the_readers_return_the_log_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut log = fresh_log(dir.path());
        for text in ["one", "two"] {
            log.append(&EntryPayload::Item { item: user(text) }, 0)
                .expect("append");
        }
        let path = log.path().to_path_buf();
        assert_eq!(items(&path), vec![user("one"), user("two")]);
        let kinds = kinds(&path);
        assert_eq!(kinds.len(), entries(&path).len());
        assert_eq!(&kinds[kinds.len() - 2..], ["item", "item"]);
    }
}
