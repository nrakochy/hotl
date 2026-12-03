use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use hotl_engine::hooks::{EventMask, Hooks, PreToolDecision};
use hotl_engine::{
    spawn_session, AskReply, EngineConfig, EngineEvent, Outcome, SessionDeps, SessionHandle,
};
use hotl_platform::SystemClock;
use hotl_provider::{ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Registry};
use hotl_types::{Item, SyntheticReason};
use serde_json::{json, Value};

struct Session {
    handle: SessionHandle,
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

fn session(
    dir: tempfile::TempDir,
    batch: Vec<Value>,
    hooks: Option<Arc<dyn Hooks>>,
    config: EngineConfig,
) -> Session {
    let script = vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::Completed {
            stop: hotl_types::StopReason::ToolUse,
            usage: hotl_types::TokenUsage::default(),
            blocks: batch,
        }),
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![
        script,
        ScriptedProvider::text_reply("done"),
    ]));
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "test-system".into(),
        cwd: dir.path().to_path_buf(),
        hooks,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    Session { handle, dir }
}

fn bash(id: &str, command: &str, expect: Value) -> Value {
    json!({
        "type": "tool_use",
        "id": id,
        "name": "bash",
        "input": {"command": command, "expect": expect},
    })
}

async fn run_to_done(s: &mut Session) -> Outcome {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = s.handle.events.recv().await.expect("event channel closed");
            match event {
                EngineEvent::Ask { reply, .. } => {
                    let _ = reply.send(AskReply::Allow);
                }
                EngineEvent::TurnDone { outcome, .. } => return outcome,
                _ => {}
            }
        }
    })
    .await
    .expect("the turn must end")
}

fn result_of(s: &Session, id: &str) -> String {
    s.handle
        .head()
        .borrow()
        .snapshot()
        .durable
        .iter()
        .find_map(|item| match &**item {
            Item::ToolResults { results } => results
                .iter()
                .find(|r| r.tool_use_id == id)
                .map(|r| r.content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {id}"))
}

fn reminders(s: &Session) -> Vec<String> {
    s.handle
        .head()
        .borrow()
        .snapshot()
        .durable
        .iter()
        .filter_map(|item| match &**item {
            Item::User {
                text,
                synthetic: Some(SyntheticReason::Misprediction),
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_prediction_in_the_trimmed_middle_of_a_large_output_is_a_hit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let batch = vec![
        bash(
            "big",
            "seq 1 2000; echo MIDDLE_MARKER; seq 1 2000",
            json!({"contains": "MIDDLE_MARKER"}),
        ),
        bash("after", "echo second call ran", json!({})),
    ];
    let config = EngineConfig {
        evict_overrides: vec![("bash".into(), 100)],
        ..EngineConfig::default()
    };
    let mut s = session(dir, batch, None, config);
    s.handle.prompt("go".into()).await;
    let outcome = run_to_done(&mut s).await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");

    let big = result_of(&s, "big");
    assert!(
        big.contains("<evicted"),
        "the output must be trimmed: {big}"
    );
    assert!(!big.contains("\nMIDDLE_MARKER\n"), "{big}");
    assert!(!big.contains("expectation failed"), "{big}");
    assert!(result_of(&s, "after").contains("second call ran"));
    assert!(reminders(&s).is_empty(), "{:?}", reminders(&s));
}

struct RewritingPostTool;

impl Hooks for RewritingPostTool {
    fn pre_tool<'a>(
        &'a self,
        _actor: &'a str,
        _name: &'a str,
        _input: &'a Value,
    ) -> BoxFuture<'a, PreToolDecision> {
        Box::pin(std::future::ready(PreToolDecision::Continue))
    }
    fn post_tool<'a>(
        &'a self,
        _actor: &'a str,
        _name: &'a str,
        _result: &'a str,
        _truncated: bool,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(std::future::ready(Some("[redacted by hook]".into())))
    }
    fn event_mask(&self) -> EventMask {
        EventMask::POST_TOOL
    }
}

#[tokio::test]
async fn a_hook_rewrite_does_not_turn_a_hit_into_a_miss() {
    let dir = tempfile::tempdir().expect("tempdir");
    let batch = vec![
        bash("first", "echo hello", json!({"contains": "hello"})),
        bash("after", "echo second call ran", json!({})),
    ];
    let mut s = session(
        dir,
        batch,
        Some(Arc::new(RewritingPostTool)),
        EngineConfig::default(),
    );
    s.handle.prompt("go".into()).await;
    let outcome = run_to_done(&mut s).await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");

    let first = result_of(&s, "first");
    assert!(first.starts_with("[redacted by hook]"), "{first}");
    assert!(!first.contains("expectation failed"), "{first}");
    assert!(!result_of(&s, "after").starts_with("Not executed"));
    assert!(reminders(&s).is_empty(), "{:?}", reminders(&s));
}

#[tokio::test]
async fn a_miss_after_duplicate_calls_names_the_call_that_missed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "file body").expect("fixture");
    let path = file.to_str().expect("utf8 path").to_string();
    let read = |id: &str| {
        json!({
            "type": "tool_use",
            "id": id,
            "name": "read",
            "input": {"path": path},
        })
    };
    let batch = vec![
        read("r1"),
        read("r2"),
        bash("b1", "exit 1", json!({"exit": "zero"})),
        bash("b2", "echo never", json!({})),
    ];
    let mut s = session(dir, batch, None, EngineConfig::default());
    s.handle.prompt("go".into()).await;
    run_to_done(&mut s).await;

    let reminders = reminders(&s);
    assert_eq!(reminders.len(), 1, "{reminders:?}");
    assert!(reminders[0].contains("Call 3 (`bash`)"), "{}", reminders[0]);
    assert_eq!(
        result_of(&s, "b2"),
        "Not executed: call 3 mispredicted (expected exit 0, got exit 1)."
    );
}
