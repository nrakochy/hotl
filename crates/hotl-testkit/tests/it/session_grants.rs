use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use hotl_engine::{spawn_session, AskReply, EngineConfig, EngineEvent, SessionHandle};
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_testkit::session_deps;
use hotl_tools::{rules::Rules, Permission, Registry, Tool, ToolOutcome};
use serde_json::{json, Value};

struct FakeBash {
    host: String,
    ran: Arc<Mutex<Vec<bool>>>,
}

impl Tool for FakeBash {
    fn name(&self) -> &'static str {
        "bash"
    }
    fn description(&self) -> &str {
        "test stand-in for bash"
    }
    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {"command": {"type": "string"}}})
    }
    fn permission(&self, input: &Value) -> Permission {
        Permission::Ask {
            summary: format!(
                "bash: {}",
                input.get("command").and_then(Value::as_str).unwrap_or("")
            ),
        }
    }
    fn run<'a>(
        &'a self,
        _input: Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            self.ran.lock().unwrap().push(
                hotl_tools::net::current_session()
                    .is_some_and(|session| hotl_tools::net::host_was_shown(&session, &self.host)),
            );
            ToolOutcome::ok("ran")
        })
    }
}

struct GuardedTool {
    name: &'static str,
    edits: bool,
    protected: bool,
    ran: Arc<Mutex<Vec<bool>>>,
}

impl Tool for GuardedTool {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &str {
        "test stand-in"
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn edits_files(&self) -> bool {
        self.edits
    }
    fn permission(&self, input: &Value) -> Permission {
        let summary = format!("{}: {input}", self.name);
        if self.protected {
            Permission::AskProtected {
                summary,
                why: "writes into a protected place".into(),
                class: hotl_tools::ProtectedClass::ExecuteLater,
            }
        } else {
            Permission::Ask { summary }
        }
    }
    fn run<'a>(
        &'a self,
        _input: Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'a, ToolOutcome> {
        self.ran.lock().unwrap().push(true);
        Box::pin(std::future::ready(ToolOutcome::ok("ran")))
    }
}

fn guarded_session(tool: GuardedTool, input: Value, sandbox_enforced: bool) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let ran = tool.ran.clone();
    let name = tool.name;
    let mut registry = Registry::builtin();
    registry.replace(Box::new(tool));
    let script = vec![
        ScriptedProvider::tool_call("t0", name, input),
        ScriptedProvider::text_reply("done"),
    ];
    let mut deps = session_deps(Arc::new(ScriptedProvider::new(script)), log);
    deps.registry = Arc::new(registry);
    deps.rules = Arc::new(Rules::default());
    deps.system = "sys".into();
    deps.config = config;
    deps.sandbox_enforced = sandbox_enforced;
    Session {
        handle: spawn_session(deps),
        ran,
        dir,
    }
}

struct Session {
    handle: SessionHandle,
    ran: Arc<Mutex<Vec<bool>>>,
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

fn session(host: &str, commands: &[&str], rules: Rules) -> Session {
    session_with(host, commands, rules, true)
}

fn session_with(host: &str, commands: &[&str], rules: Rules, sandbox_enforced: bool) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let ran = Arc::new(Mutex::new(Vec::new()));
    let mut registry = Registry::builtin();
    registry.replace(Box::new(FakeBash {
        host: host.to_string(),
        ran: ran.clone(),
    }));
    let mut script: Vec<_> = commands
        .iter()
        .enumerate()
        .map(|(i, cmd)| {
            ScriptedProvider::tool_call(&format!("t{i}"), "bash", json!({"command": cmd}))
        })
        .collect();
    script.push(ScriptedProvider::text_reply("done"));
    let mut deps = session_deps(Arc::new(ScriptedProvider::new(script)), log);
    deps.registry = Arc::new(registry);
    deps.rules = Arc::new(rules);
    deps.system = "sys".into();
    deps.config = config;
    deps.sandbox_enforced = sandbox_enforced;
    Session {
        handle: spawn_session(deps),
        ran,
        dir,
    }
}

#[derive(Default, Debug)]
struct Seen {
    offers: Vec<Option<String>>,
    auto: Vec<String>,
    denied: usize,
}

async fn run_turn(s: &mut Session, answer: AskReply) -> Seen {
    s.handle.prompt("go".into()).await;
    let drive = async {
        let mut seen = Seen::default();
        while let Some(event) = s.handle.events.recv().await {
            match event {
                EngineEvent::Ask {
                    session_grant,
                    reply,
                    ..
                } => {
                    seen.offers.push(session_grant);
                    let _ = reply.send(answer.clone());
                }
                EngineEvent::ToolAutoAllowed { rule, .. } => seen.auto.push(rule),
                EngineEvent::ToolDenied { .. } => seen.denied += 1,
                EngineEvent::TurnDone { .. } => return seen,
                _ => {}
            }
        }
        seen
    };
    tokio::time::timeout(Duration::from_secs(20), drive)
        .await
        .expect("turn should not hang")
}

#[hotl_test_macros::test]
async fn a_granted_command_runs_again_without_an_ask() {
    let mut s = session(
        "grant-again.invalid",
        &["cargo test", "  cargo test ", "cargo build"],
        Rules::default(),
    );
    let seen = run_turn(&mut s, AskReply::AllowForSession).await;
    assert_eq!(
        seen.offers,
        vec![
            Some("this exact command text, whatever it runs, until hotl exits".to_string()),
            Some("this exact command text, whatever it runs, until hotl exits".to_string()),
        ],
        "the first and third calls ask, the repeat does not"
    );
    assert_eq!(seen.auto, vec!["session: bash cargo test".to_string()]);
    assert_eq!(s.ran.lock().unwrap().len(), 3);
    assert_eq!(s.handle.session_grants().list().len(), 2);
}

#[hotl_test_macros::test]
async fn a_deny_rule_beats_a_session_grant() {
    let rules = Rules::from_toml("[[deny]]\ntool = \"bash\"\nprefix = \"cargo test\"\n").unwrap();
    let mut s = session("grant-deny.invalid", &["cargo test"], rules);
    s.handle
        .session_grants()
        .add("bash", &json!({"command": "cargo test"}))
        .unwrap();
    let seen = run_turn(&mut s, AskReply::Allow).await;
    assert!(seen.offers.is_empty(), "{seen:?}");
    assert!(seen.auto.is_empty(), "{seen:?}");
    assert_eq!(seen.denied, 1);
    assert!(s.ran.lock().unwrap().is_empty());
}

#[hotl_test_macros::test]
async fn a_granted_call_does_not_mark_its_hosts_as_shown() {
    let host = "grant-shown.invalid";
    let cmd = format!("curl https://{host}/x");
    let mut s = session(host, &[&cmd, &cmd], Rules::default());
    let seen = run_turn(&mut s, AskReply::AllowForSession).await;
    assert_eq!(seen.offers.len(), 1, "{seen:?}");
    assert_eq!(seen.auto.len(), 1, "{seen:?}");
    assert_eq!(
        *s.ran.lock().unwrap(),
        vec![true, false],
        "the person read the host on the first call; nobody read it on the second"
    );
}

#[hotl_test_macros::test]
async fn a_denied_ask_adds_no_session_grant() {
    let mut s = session("grant-plain.invalid", &["cargo test"], Rules::default());
    let seen = run_turn(&mut s, AskReply::Deny { message: None }).await;
    assert_eq!(seen.offers.len(), 1);
    assert!(s.ran.lock().unwrap().is_empty());
    assert!(s.handle.session_grants().list().is_empty());
}

#[hotl_test_macros::test]
async fn a_session_grant_does_not_answer_a_protected_ask() {
    let input = json!({"command": "cargo test"});
    let mut s = guarded_session(
        GuardedTool {
            name: "bash",
            edits: false,
            protected: true,
            ran: Arc::default(),
        },
        input.clone(),
        true,
    );
    s.handle.session_grants().add("bash", &input).unwrap();
    let seen = run_turn(&mut s, AskReply::Allow).await;
    assert_eq!(seen.offers, vec![None], "{seen:?}");
    assert!(seen.auto.is_empty(), "{seen:?}");
    assert_eq!(s.ran.lock().unwrap().len(), 1);
}

#[hotl_test_macros::test]
async fn a_session_grant_does_not_answer_a_file_change_in_plan_mode() {
    let input = json!({"path": "notes.txt"});
    let mut s = guarded_session(
        GuardedTool {
            name: "edit",
            edits: true,
            protected: false,
            ran: Arc::default(),
        },
        input.clone(),
        true,
    );
    s.handle.session_grants().add("edit", &input).unwrap();
    s.handle.set_plan(true).await;
    let seen = run_turn(&mut s, AskReply::Allow).await;
    assert_eq!(seen.offers, vec![None], "{seen:?}");
    assert!(seen.auto.is_empty(), "{seen:?}");
    assert_eq!(s.ran.lock().unwrap().len(), 1);
}

#[hotl_test_macros::test]
async fn a_deny_rule_beats_a_session_grant_in_every_spelling_the_reader_catches() {
    let rules = Rules::from_toml("[[deny]]\ntool = \"bash\"\nprefix = \"curl\"\n").unwrap();
    let spellings = [
        "curl https://x.invalid",
        "sh -c \"curl https://x.invalid\"",
        "bash -c 'sh -c \"curl https://x.invalid\"'",
        "timeout 5 curl https://x.invalid",
        "env A=1 curl https://x.invalid",
        "eval curl https://x.invalid",
        "find . -name a -exec curl https://x.invalid \\;",
        "cat <<EOF\nhello\nEOF\ncurl https://x.invalid",
        "true && curl https://x.invalid",
        "echo hi | curl https://x.invalid",
        "echo hi\ncurl https://x.invalid",
        "sh -c 'echo \"#\" ; curl https://x.invalid'",
    ];
    for command in spellings {
        let mut s = session("grant-deny-spellings.invalid", &[command], rules.clone());
        s.handle
            .session_grants()
            .add("bash", &json!({"command": command}))
            .unwrap();
        let seen = run_turn(&mut s, AskReply::Allow).await;
        assert!(seen.offers.is_empty(), "{command:?} {seen:?}");
        assert!(seen.auto.is_empty(), "{command:?} {seen:?}");
        assert_eq!(seen.denied, 1, "{command:?} {seen:?}");
        assert!(s.ran.lock().unwrap().is_empty(), "{command:?}");
    }
}

struct FakeSpawn {
    runs: Arc<Mutex<Vec<bool>>>,
}

impl Tool for FakeSpawn {
    fn name(&self) -> &'static str {
        "spawn"
    }
    fn description(&self) -> &str {
        "test stand-in for spawn"
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn permission(&self, _input: &Value) -> Permission {
        Permission::Ask {
            summary: "spawn a sub-agent".into(),
        }
    }
    fn awaits_child_session(&self) -> bool {
        true
    }
    fn shell_command(&self, input: &Value) -> Option<String> {
        input
            .get("validate_cmd")
            .and_then(Value::as_str)
            .map(str::to_string)
    }
    fn run<'a>(
        &'a self,
        _input: Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'a, ToolOutcome> {
        self.runs.lock().unwrap().push(true);
        Box::pin(std::future::ready(ToolOutcome::ok("child finished")))
    }
}

fn spawn_check_session(rules: Rules) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let runs = Arc::new(Mutex::new(Vec::new()));
    let mut registry = Registry::builtin();
    registry.register(Box::new(FakeSpawn { runs: runs.clone() }));
    let script = vec![
        ScriptedProvider::tool_call(
            "t0",
            "spawn",
            json!({"task": "check it", "validate_cmd": "cargo test"}),
        ),
        ScriptedProvider::text_reply("done"),
    ];
    let mut deps = session_deps(Arc::new(ScriptedProvider::new(script)), log);
    deps.registry = Arc::new(registry);
    deps.rules = Arc::new(rules);
    deps.cwd = dir.path().to_path_buf();
    deps.system = "sys".into();
    deps.config = config;
    let s = Session {
        handle: spawn_session(deps),
        ran: runs,
        dir,
    };
    s.handle
        .session_grants()
        .add("bash", &json!({"command": "cargo test"}))
        .unwrap();
    s
}

#[hotl_test_macros::test]
async fn a_spawn_with_a_check_command_is_never_offered_a_session_grant() {
    let mut s = spawn_check_session(Rules::default());
    let seen = run_turn(&mut s, AskReply::AllowForSession).await;
    assert_eq!(seen.offers, vec![None], "{seen:?}");
    assert!(seen.auto.is_empty(), "{seen:?}");
    assert_eq!(seen.denied, 1, "{seen:?}");
    assert!(s.ran.lock().unwrap().is_empty());
    assert_eq!(s.handle.session_grants().list().len(), 1);
}

#[hotl_test_macros::test]
async fn a_bash_session_grant_does_not_let_a_spawn_check_command_through() {
    if hotl_tools::rules::enforced_build() || hotl_tools::sandbox::container_sandbox() {
        return;
    }
    let rules = Rules::from_toml("[[allow]]\ntool = \"spawn\"\nprefix = \"check\"\n").unwrap();
    let mut s = spawn_check_session(rules);
    let seen = run_turn(&mut s, AskReply::Allow).await;
    assert!(seen.offers.is_empty(), "{seen:?}");
    assert_eq!(seen.denied, 1, "{seen:?}");
    assert!(s.ran.lock().unwrap().is_empty());
}

#[hotl_test_macros::test]
async fn a_session_grant_does_not_survive_a_resume() {
    let mut first = session("grant-resume.invalid", &["cargo test"], Rules::default());
    let seen = run_turn(&mut first, AskReply::AllowForSession).await;
    assert_eq!(seen.offers.len(), 1, "{seen:?}");
    assert_eq!(first.handle.session_grants().list().len(), 1);
    let log_path = std::fs::read_dir(first.dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .expect("the session log");
    let Session { handle, dir, .. } = first;
    drop(handle);
    let items = hotl_store::replay(&log_path).expect("replay").items;
    assert!(!items.is_empty());

    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let ran = Arc::new(Mutex::new(Vec::new()));
    let mut registry = Registry::builtin();
    registry.replace(Box::new(FakeBash {
        host: "grant-resume.invalid".into(),
        ran: ran.clone(),
    }));
    let script = vec![
        ScriptedProvider::tool_call("r0", "bash", json!({"command": "cargo test"})),
        ScriptedProvider::text_reply("done"),
    ];
    let mut deps = session_deps(Arc::new(ScriptedProvider::new(script)), log);
    deps.registry = Arc::new(registry);
    deps.rules = Arc::new(Rules::default());
    deps.system = "sys".into();
    deps.initial_items = items;
    deps.config = config;
    deps.sandbox_enforced = true;
    let mut resumed = Session {
        handle: spawn_session(deps),
        ran,
        dir,
    };
    assert!(resumed.handle.session_grants().list().is_empty());
    let seen = run_turn(&mut resumed, AskReply::Deny { message: None }).await;
    assert_eq!(
        seen.offers.len(),
        1,
        "the resumed session asks again: {seen:?}"
    );
    assert!(seen.auto.is_empty(), "{seen:?}");
    assert!(resumed.ran.lock().unwrap().is_empty());
}

#[hotl_test_macros::test]
async fn a_bash_session_grant_is_neither_offered_nor_used_without_the_sandbox() {
    let mut s = session_with(
        "grant-no-sandbox.invalid",
        &["make test", "make test"],
        Rules::default(),
        false,
    );
    s.handle
        .session_grants()
        .add("bash", &json!({"command": "make test"}))
        .unwrap();
    let seen = run_turn(&mut s, AskReply::Allow).await;
    assert_eq!(seen.offers, vec![None, None], "{seen:?}");
    assert!(seen.auto.is_empty(), "{seen:?}");
    assert_eq!(s.ran.lock().unwrap().len(), 2);
}

#[hotl_test_macros::test]
async fn an_unoffered_session_answer_without_the_sandbox_adds_no_grant() {
    let mut s = session_with(
        "grant-no-sandbox-answer.invalid",
        &["make test"],
        Rules::default(),
        false,
    );
    let seen = run_turn(&mut s, AskReply::AllowForSession).await;
    assert_eq!(seen.offers, vec![None], "{seen:?}");
    assert_eq!(seen.denied, 1, "{seen:?}");
    assert!(s.ran.lock().unwrap().is_empty());
    assert!(s.handle.session_grants().list().is_empty());
}

#[hotl_test_macros::test]
async fn a_file_session_grant_still_works_without_the_sandbox() {
    let input = json!({"path": "notes.txt"});
    let mut s = guarded_session(
        GuardedTool {
            name: "edit",
            edits: true,
            protected: false,
            ran: Arc::default(),
        },
        input.clone(),
        false,
    );
    s.handle.session_grants().add("edit", &input).unwrap();
    let seen = run_turn(&mut s, AskReply::Deny { message: None }).await;
    assert!(seen.offers.is_empty(), "{seen:?}");
    assert_eq!(seen.auto, vec!["session: edit notes.txt".to_string()]);
    assert_eq!(s.ran.lock().unwrap().len(), 1);
}
