use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use hotl_engine::hooks::{Hooks, PreToolDecision};
use hotl_engine::{spawn_session, AskReply, EngineConfig, EngineEvent};
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_testkit::session_deps;
use hotl_tools::rules::{PermissionMode, Rules};
use hotl_tools::{Permission, Registry, Tool, ToolOutcome};
use hotl_types::{EntryPayload, Item};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct FakeSpawn {
    runs: Arc<AtomicU32>,
}

impl Tool for FakeSpawn {
    fn name(&self) -> &'static str {
        "spawn"
    }
    fn description(&self) -> &str {
        "fake spawn"
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn permission(&self, input: &Value) -> Permission {
        let task = input.get("task").and_then(Value::as_str).unwrap_or("?");
        Permission::Ask {
            summary: format!("spawn general-purpose sub-agent: {task}"),
        }
    }
    fn awaits_child_session(&self) -> bool {
        true
    }
    fn shell_command(&self, input: &Value) -> Option<String> {
        input
            .get("validate_cmd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
    }
    fn run<'a>(&'a self, _input: Value, _cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(ToolOutcome::ok("child finished")))
    }
}

#[derive(Default)]
struct BashBlockingHooks {
    seen: Mutex<Vec<(String, Value)>>,
}

impl Hooks for BashBlockingHooks {
    fn pre_tool<'a>(
        &'a self,
        _actor: &'a str,
        name: &'a str,
        input: &'a Value,
    ) -> BoxFuture<'a, PreToolDecision> {
        self.seen
            .lock()
            .unwrap()
            .push((name.to_string(), input.clone()));
        let decision = if name == "bash" {
            PreToolDecision::Deny {
                message: "no checks from sub-agents".into(),
            }
        } else {
            PreToolDecision::Continue
        };
        Box::pin(std::future::ready(decision))
    }
    fn post_tool<'a>(
        &'a self,
        _actor: &'a str,
        _name: &'a str,
        _result: &'a str,
        _truncated: bool,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(std::future::ready(None))
    }
}

struct Ran {
    asks: u32,
    child_runs: u32,
    is_error: bool,
    content: String,
}

async fn run_spawn(
    rules: Rules,
    hooks: Option<Arc<dyn Hooks>>,
    input: Value,
    answer: AskReply,
) -> Ran {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "spawn", input),
        ScriptedProvider::text_reply("done"),
    ]));
    let runs = Arc::new(AtomicU32::new(0));
    let mut registry = Registry::builtin();
    registry.register(Box::new(FakeSpawn {
        runs: Arc::clone(&runs),
    }));
    let mut deps = session_deps(provider, log);
    deps.registry = Arc::new(registry);
    deps.rules = Arc::new(rules);
    deps.cwd = dir.path().to_path_buf();
    deps.hooks = hooks;
    let mut handle = spawn_session(deps);
    handle.prompt("go".into()).await;
    let mut asks = 0;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        match event {
            EngineEvent::Ask { reply, .. } => {
                asks += 1;
                let _ = reply.send(answer.clone());
            }
            EngineEvent::TurnDone { .. } => break,
            _ => {}
        }
    }
    drop(handle);
    let log_path = std::fs::read_dir(dir.path())
        .expect("session dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .expect("session log");
    let log = std::fs::read_to_string(&log_path).expect("read log");
    let (is_error, content) = log
        .lines()
        .filter_map(|line| serde_json::from_str::<hotl_types::Entry>(line).ok())
        .find_map(|entry| match entry.payload {
            EntryPayload::Item {
                item: Item::ToolResults { results },
            } => results
                .into_iter()
                .find(|r| r.tool_use_id == "t1")
                .map(|r| (r.is_error, r.content)),
            _ => None,
        })
        .expect("a result for t1");
    Ran {
        asks,
        child_runs: runs.load(Ordering::SeqCst),
        is_error,
        content,
    }
}

fn bash_deny_curl() -> Rules {
    Rules::from_toml("[[deny]]\ntool = \"bash\"\nprefix = \"curl \"\n").expect("rules")
}

#[hotl_test_macros::test]
async fn a_spawn_validate_cmd_matching_a_bash_deny_rule_is_refused_before_the_child_starts() {
    let r = run_spawn(
        bash_deny_curl(),
        None,
        json!({"task": "fix it", "validate_cmd": "curl https://example.invalid/x"}),
        AskReply::Allow,
    )
    .await;
    assert_eq!(r.child_runs, 0, "the child must not start");
    assert!(r.is_error);
    assert!(
        r.content.starts_with("validate_cmd was refused: "),
        "{}",
        r.content
    );
    assert!(
        r.content.contains("curl"),
        "the rule is named: {}",
        r.content
    );
    assert!(
        r.content.ends_with(
            "Call spawn again without validate_cmd and run the check yourself with bash."
        ),
        "{}",
        r.content
    );
}

#[hotl_test_macros::test]
async fn a_spawn_validate_cmd_is_refused_under_bypass_when_bash_would_ask() {
    if hotl_tools::rules::enforced_build() || hotl_tools::sandbox::container_sandbox() {
        return;
    }
    let r = run_spawn(
        Rules::default().with_mode(PermissionMode::Bypass),
        None,
        json!({"task": "fix it", "validate_cmd": "cargo test"}),
        AskReply::Allow,
    )
    .await;
    assert_eq!(r.asks, 0, "bypass does not ask");
    assert_eq!(r.child_runs, 0, "the child must not start");
    assert!(r.is_error);
    assert_eq!(
        r.content,
        "validate_cmd was refused: shell commands need approval in this session and nobody \
         approved this one. Call spawn again without validate_cmd and run the check yourself \
         with bash."
    );
}

#[hotl_test_macros::test]
async fn a_spawn_validate_cmd_runs_when_a_person_approved_the_spawn() {
    let r = run_spawn(
        Rules::default(),
        None,
        json!({"task": "fix it", "validate_cmd": "cargo test"}),
        AskReply::Allow,
    )
    .await;
    assert_eq!(r.asks, 1, "one ask, for the spawn, which shows the command");
    assert_eq!(r.child_runs, 1);
    assert!(!r.is_error, "{}", r.content);
}

#[hotl_test_macros::test]
async fn a_pre_tool_hook_sees_a_spawn_validate_cmd_as_a_bash_call() {
    let hooks = Arc::new(BashBlockingHooks::default());
    let r = run_spawn(
        Rules::default(),
        Some(hooks.clone()),
        json!({"task": "fix it", "validate_cmd": "cargo test"}),
        AskReply::Allow,
    )
    .await;
    let seen = hooks.seen.lock().unwrap().clone();
    assert!(
        seen.contains(&("bash".to_string(), json!({"command": "cargo test"}))),
        "{seen:?}"
    );
    assert_eq!(r.child_runs, 0, "a hook deny refuses the whole spawn");
    assert!(r.is_error);
    assert!(
        r.content
            .starts_with("validate_cmd was refused: a hook blocked it: no checks from sub-agents."),
        "{}",
        r.content
    );
}

#[hotl_test_macros::test]
async fn a_spawn_without_validate_cmd_is_gated_as_before() {
    let hooks = Arc::new(BashBlockingHooks::default());
    let r = run_spawn(
        bash_deny_curl(),
        Some(hooks.clone()),
        json!({"task": "curl the docs"}),
        AskReply::Allow,
    )
    .await;
    let seen = hooks.seen.lock().unwrap().clone();
    assert!(seen.iter().all(|(name, _)| name == "spawn"), "{seen:?}");
    assert_eq!(r.asks, 1);
    assert_eq!(r.child_runs, 1);
    assert!(!r.is_error, "{}", r.content);
}

#[hotl_test_macros::test]
async fn a_spawn_validate_cmd_is_refused_when_an_allow_rule_approved_the_spawn() {
    if hotl_tools::rules::enforced_build() || hotl_tools::sandbox::container_sandbox() {
        return;
    }
    let rules = Rules::from_toml("[[allow]]\ntool = \"spawn\"\nprefix = \"fix\"\n").expect("rules");
    let r = run_spawn(
        rules,
        None,
        json!({"task": "fix it", "validate_cmd": "cargo test"}),
        AskReply::Allow,
    )
    .await;
    assert_eq!(
        r.asks, 0,
        "the allow rule approves the spawn without asking"
    );
    assert_eq!(r.child_runs, 0, "the child must not start");
    assert!(r.is_error);
    assert_eq!(
        r.content,
        "validate_cmd was refused: shell commands need approval in this session and nobody \
         approved this one. Call spawn again without validate_cmd and run the check yourself \
         with bash."
    );
}

#[hotl_test_macros::test]
async fn a_background_spawn_validate_cmd_matching_a_bash_deny_rule_is_refused() {
    let r = run_spawn(
        bash_deny_curl(),
        None,
        json!({
            "task": "fix it",
            "background": true,
            "validate_cmd": "curl https://example.invalid/x"
        }),
        AskReply::Allow,
    )
    .await;
    assert_eq!(r.child_runs, 0, "the child must not start");
    assert!(r.is_error);
    assert!(
        r.content.starts_with("validate_cmd was refused: "),
        "{}",
        r.content
    );
}

#[hotl_test_macros::test]
async fn a_spawn_validate_cmd_that_writes_a_protected_path_is_refused_even_when_approved() {
    for rules in [
        Rules::default(),
        Rules::default().with_mode(PermissionMode::Bypass),
    ] {
        let r = run_spawn(
            rules,
            None,
            json!({"task": "fix it", "validate_cmd": "echo x > .git/hooks/pre-commit"}),
            AskReply::Allow,
        )
        .await;
        assert_eq!(r.child_runs, 0, "the child must not start");
        assert!(r.is_error);
        assert!(
            r.content
                .starts_with("validate_cmd was refused: it writes a protected path"),
            "{}",
            r.content
        );
    }
}
