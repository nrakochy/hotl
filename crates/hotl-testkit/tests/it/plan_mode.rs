//! Plan mode through the real engine. Plan is an *overlay*, not a mode: it
//! puts `write`/`edit` on the protected floor (always ask, never auto) and
//! leaves every other tool to `mode`. These tests pin both halves — the ask a
//! file edit must raise even under `Bypass`, and the shell/network call that
//! must still run without one.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use hotl_engine::{spawn_session, AskReply, EngineConfig, EngineEvent, SessionDeps, SessionHandle};
use hotl_platform::SystemClock;
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_tools::rules::{PermissionMode, Rules};
use hotl_tools::{Permission, Registry, Tool, ToolOutcome};
use hotl_types::{EntryPayload, Item};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct Session {
    handle: SessionHandle,
    dir: tempfile::TempDir,
}

async fn next_event(s: &mut Session) -> EngineEvent {
    tokio::time::timeout(Duration::from_secs(30), s.handle.events.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed")
}

/// One scripted tool call under a given (mode, plan) pair, with an extra tool
/// optionally registered. Returns the events of interest plus the log text.
struct Ran {
    asked: bool,
    auto_allowed: bool,
    denied: bool,
    log: String,
}

/// True when `hotl-tools` was compiled `security-enforced`, the build where
/// `Bypass` cannot exist at runtime (`rules::enforced_mode` coerces it to
/// `Ask`). Every bypass-premised test below is then **void**, not violated.
///
/// A runtime check rather than `#[cfg(not(feature = ...))]`: this crate has no
/// `security-enforced` feature of its own, so a `cfg` here is always false —
/// while `cargo test --workspace --all-features` turns hotl-tools' on through
/// feature unification.
fn bypass_unavailable() -> bool {
    hotl_tools::rules::enforced_build()
}

async fn run_one(
    mode: PermissionMode,
    plan: bool,
    tool: &str,
    input: Value,
    extra: Option<Box<dyn Tool>>,
    answer: AskReply,
) -> Ran {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let mut registry = Registry::builtin();
    if let Some(t) = extra {
        registry.register(t);
    }
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", tool, input),
        ScriptedProvider::text_reply("done"),
    ]));
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(registry),
        rules: Arc::new(Rules::default().with_mode(mode).with_plan(plan)),
        // The bash allow-rule carve-out needs the floor; `Bypass` gates bash on
        // it too, so a false here would make "bypass runs bash" untestable.
        sandbox_enforced: true,
        clock: Arc::new(SystemClock),
        log,
        system: "test-system".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    let mut s = Session { handle, dir };
    s.handle.prompt("go".into()).await;

    let (mut asked, mut auto_allowed, mut denied) = (false, false, false);
    loop {
        match next_event(&mut s).await {
            EngineEvent::Ask { reply, .. } => {
                asked = true;
                let _ = reply.send(answer.clone());
            }
            EngineEvent::ToolAutoAllowed { .. } => auto_allowed = true,
            EngineEvent::ToolDenied { .. } => denied = true,
            EngineEvent::TurnDone { .. } => break,
            _ => {}
        }
    }
    drop(s.handle);

    let log_path = std::fs::read_dir(s.dir.path())
        .expect("session dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .expect("session log");
    let log = std::fs::read_to_string(&log_path).expect("read log");
    Ran {
        asked,
        auto_allowed,
        denied,
        log,
    }
}

/// The `t1` tool result's (is_error, content) as the log recorded it.
fn result_of(log: &str) -> (bool, String) {
    for line in log.lines() {
        let entry: hotl_types::Entry = serde_json::from_str(line).expect("entry");
        if let EntryPayload::Item {
            item: Item::ToolResults { results },
        } = entry.payload
        {
            for r in results {
                if r.tool_use_id == "t1" {
                    return (r.is_error, r.content);
                }
            }
        }
    }
    panic!("no tool result found for t1");
}

/// `write` resolves against the process-global fsguard workspace root, not
/// `deps.cwd`, so a scripted write lands in the process cwd. Same shape as
/// `set_mode.rs`: a unique name, asserted on, then removed.
fn write_call(name: &str) -> (Value, std::path::PathBuf) {
    let target = std::env::current_dir().expect("cwd").join(name);
    let _ = std::fs::remove_file(&target);
    (json!({"path": name, "content": "nope"}), target)
}

/// Plan's one permission effect. Under `Bypass` the same write would run
/// silently; the overlay is what forces the human beat.
#[tokio::test]
async fn plan_asks_before_a_write_even_under_bypass() {
    let (input, target) = write_call("plan-bypass-declined.txt");
    let r = run_one(
        PermissionMode::Bypass,
        true,
        "write",
        input,
        None,
        AskReply::Deny { message: None },
    )
    .await;
    let landed = target.exists();
    let _ = std::fs::remove_file(&target);
    assert!(r.asked, "plan must raise an ask for a write under bypass");
    assert!(
        !r.auto_allowed,
        "plan's floor sits above the bypass tier — never auto"
    );
    assert!(!landed, "a declined write must not touch the filesystem");
}

/// The control for the test above: same call, plan off, and it runs unattended.
#[tokio::test]
async fn without_plan_bypass_writes_without_asking() {
    if bypass_unavailable() {
        return;
    }
    let (input, target) = write_call("plan-off-bypass-wrote.txt");
    let r = run_one(
        PermissionMode::Bypass,
        false,
        "write",
        input,
        None,
        AskReply::Allow,
    )
    .await;
    let landed = target.exists();
    let _ = std::fs::remove_file(&target);
    assert!(!r.asked, "bypass alone must not ask for a write");
    assert!(r.auto_allowed);
    assert!(landed, "the write must actually have run");
}

/// plan+dontask raises the ask rather than auto-allowing. The engine has no
/// opinion about who answers it — headless surfaces default-deny (see
/// `agent.rs`'s no-human path), which is what makes this posture refuse a
/// write in practice, landing where the old hard-blocking plan mode did.
#[tokio::test]
async fn plan_plus_dontask_asks_and_a_declined_write_never_lands() {
    let (input, target) = write_call("plan-dontask-declined.txt");
    let r = run_one(
        PermissionMode::DontAsk,
        true,
        "write",
        input,
        None,
        AskReply::Deny { message: None },
    )
    .await;
    let landed = target.exists();
    let _ = std::fs::remove_file(&target);
    assert!(r.asked, "plan's floor must ask, not silently deny");
    assert!(!r.auto_allowed);
    assert!(r.denied, "the declined ask must surface as a denial");
    let (is_error, _) = result_of(&r.log);
    assert!(is_error);
    assert!(!landed);
}

/// The motivating case for the whole change: under plan+bypass the agent can
/// still shell out — reaching JIRA, fetching a page, running `git log` — while
/// it works out what to propose.
#[tokio::test]
async fn plan_plus_bypass_still_runs_bash() {
    if bypass_unavailable() {
        return;
    }
    let r = run_one(
        PermissionMode::Bypass,
        true,
        "bash",
        json!({"command": "echo reached-the-network"}),
        None,
        AskReply::Deny { message: None },
    )
    .await;
    assert!(!r.asked, "plan must not gate bash — that is the mode's job");
    assert!(r.auto_allowed);
    let (is_error, content) = result_of(&r.log);
    assert!(!is_error, "bash must have run: {content}");
    assert!(content.contains("reached-the-network"), "{content}");
}

/// The same call under plan+ask does prompt — plan takes its cue from the
/// mode rather than overriding it.
#[tokio::test]
async fn plan_plus_ask_prompts_for_bash() {
    let r = run_one(
        PermissionMode::Ask,
        true,
        "bash",
        json!({"command": "echo hi"}),
        None,
        AskReply::Allow,
    )
    .await;
    assert!(r.asked, "plan+ask must prompt before a shell command");
    let (is_error, content) = result_of(&r.log);
    assert!(!is_error, "{content}");
}

/// A tool whose permission still asks (not `Permission::None`) but which is
/// structurally read-only. Plan must not touch it, and neither must `dontask`.
///
/// This used to be `RecallTool` wrapped around a static backend. It is a
/// hand-rolled tool now because `recall` left this class: its shipped backend
/// spawns an arbitrary configured program, so `RecallTool::read_only()` is
/// `false` (T2-8). The gate's behaviour is unchanged — only the vehicle is.
struct AskingReadOnlyTool;

impl Tool for AskingReadOnlyTool {
    fn name(&self) -> &'static str {
        "peek"
    }
    fn description(&self) -> &str {
        "look something up without changing it"
    }
    fn read_only(&self) -> bool {
        true
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        })
    }
    fn permission(&self, input: &Value) -> Permission {
        let query = input.get("query").and_then(Value::as_str).unwrap_or("?");
        Permission::Ask {
            summary: format!("peek: \"{query}\""),
        }
    }
    fn run<'a>(&'a self, _input: Value, _cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async { ToolOutcome::ok("Prefer thiserror for library errors.") })
    }
}

#[tokio::test]
async fn plan_does_not_block_a_read_only_tool_that_still_asks() {
    let r = run_one(
        PermissionMode::Ask,
        true,
        "peek",
        json!({"query": "error handling style"}),
        Some(Box::new(AskingReadOnlyTool)),
        AskReply::Allow,
    )
    .await;
    let (is_error, content) = result_of(&r.log);
    assert!(!r.denied, "a read-only tool must never be plan-blocked");
    assert!(!is_error, "peek must succeed: {content}");
    assert!(content.contains("thiserror"), "{content}");
}

/// A two-prompt session with no tool calls, so every request is a plain
/// sample: the roster and the reminder items are all these tests read.
struct Visible {
    requests: Vec<hotl_provider::SamplingRequest>,
    log: String,
}

/// `toggles[n]` is applied (if any) before prompt `n`.
async fn run_visible(start_in_plan: bool, toggles: [Option<bool>; 2]) -> Visible {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("one"),
        ScriptedProvider::text_reply("two"),
    ]));
    // `present_plan` is per-session in the binary (its sink holds a sender to
    // one actor), so a roster test has to register it the same way.
    let mut registry = Registry::builtin();
    registry.register(Box::new(hotl_tools::PresentPlanTool::new(
        Arc::new(|_, _| {}),
        None,
    )));
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider: provider.clone(),
        registry: Arc::new(registry),
        rules: Arc::new(
            Rules::default()
                .with_mode(PermissionMode::Ask)
                .with_plan(start_in_plan),
        ),
        sandbox_enforced: true,
        clock: Arc::new(SystemClock),
        log,
        system: "test-system".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    let mut s = Session { handle, dir };

    for (round, toggle) in toggles.into_iter().enumerate() {
        if let Some(plan) = toggle {
            s.handle.set_plan(plan).await;
        }
        s.handle.prompt(format!("go {round}")).await;
        loop {
            if let EngineEvent::TurnDone { .. } = next_event(&mut s).await {
                break;
            }
        }
    }
    drop(s.handle);

    let log_path = std::fs::read_dir(s.dir.path())
        .expect("session dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .expect("session log");
    Visible {
        requests: provider.requests(),
        log: std::fs::read_to_string(&log_path).expect("read log"),
    }
}

fn tool_names(req: &hotl_provider::SamplingRequest) -> Vec<String> {
    req.tools.iter().map(|t| t.name.clone()).collect()
}

/// Every synthetic user item in the log, in commit order.
fn reminders(log: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in log.lines() {
        let entry: hotl_types::Entry = serde_json::from_str(line).expect("entry");
        if let EntryPayload::Item {
            item:
                Item::User {
                    text,
                    synthetic: Some(_),
                    ..
                },
        } = entry.payload
        {
            out.push(text);
        }
    }
    out
}

/// A2, first half: the overlay used to be invisible in the roster too — the
/// model was offered `write`/`edit` and then refused at the gate.
#[tokio::test]
async fn plan_hides_write_and_edit_from_the_roster() {
    let v = run_visible(true, [None, None]).await;
    assert_eq!(v.requests.len(), 2, "one request per prompt");
    for req in &v.requests {
        let names = tool_names(req);
        assert!(!names.contains(&"write".to_string()), "{names:?}");
        assert!(!names.contains(&"edit".to_string()), "{names:?}");
        assert!(names.contains(&"read".to_string()), "{names:?}");
        assert!(names.contains(&"bash".to_string()), "{names:?}");
    }
}

/// A2, second half: the toggle tells the model, both ways, and the roster it
/// advertises next follows the same flag.
#[tokio::test]
async fn plan_toggle_tells_the_model_and_moves_the_roster() {
    let v = run_visible(false, [Some(true), Some(false)]).await;
    assert_eq!(v.requests.len(), 2, "one request per prompt");

    let on = tool_names(&v.requests[0]);
    assert!(!on.contains(&"write".to_string()), "{on:?}");
    assert!(!on.contains(&"edit".to_string()), "{on:?}");
    let off = tool_names(&v.requests[1]);
    assert!(off.contains(&"write".to_string()), "{off:?}");
    assert!(off.contains(&"edit".to_string()), "{off:?}");

    let said = reminders(&v.log);
    assert!(
        said.iter().any(|t| t.contains("Plan mode is on")),
        "no plan-on reminder in {said:?}"
    );
    assert!(
        said.iter().any(|t| t.contains("Plan mode is off")),
        "no plan-off reminder in {said:?}"
    );
}

/// The reminder rides the projection the model actually sees, not just the
/// log: a `SetPlan` that appended nowhere the request reads would pass the
/// test above and teach the model nothing.
#[tokio::test]
async fn the_plan_reminder_reaches_the_next_request() {
    let v = run_visible(false, [Some(true), None]).await;
    let req = &v.requests[0];
    let rendered: String = req
        .items
        .iter()
        .chain(req.ephemeral_tail.iter())
        .filter_map(|i| match i.as_ref() {
            Item::User { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("Plan mode is on"),
        "the first request never carried the reminder: {rendered}"
    );
}

/// 0056 T3, the roster's other direction: plan mode is normally a strict
/// subset, and `present_plan` is the one tool that only exists inside it.
#[tokio::test]
async fn present_plan_is_advertised_only_in_plan_mode() {
    let v = run_visible(true, [None, Some(false)]).await;
    let on = tool_names(&v.requests[0]);
    assert!(on.contains(&"present_plan".to_string()), "{on:?}");
    let off = tool_names(&v.requests[1]);
    assert!(
        !off.contains(&"present_plan".to_string()),
        "plan off must not advertise present_plan: {off:?}"
    );
}

/// The tool's whole point: the plan becomes durable state and reaches the
/// surface as an event, rather than prose the human has to find in the
/// transcript.
#[tokio::test]
async fn present_plan_writes_the_artifact_and_emits_the_event() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = tempfile::tempdir().expect("tempdir");
    let plan_dir = data.path().join("plans").join("proj");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let mut registry = Registry::builtin();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, Vec<hotl_types::Todo>)>(4);
    registry.register(Box::new(hotl_tools::PresentPlanTool::new(
        Arc::new(move |summary, nodes| {
            let _ = tx.try_send((summary, nodes));
        }),
        Some(plan_dir.join("current.md").display().to_string()),
    )));
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call(
            "t1",
            "present_plan",
            json!({
                "summary": "swap the parser",
                "todos": [
                    {"content": "write the lexer", "status": "pending",
                     "validate_cmd": "cargo test -p lex"},
                    {"content": "wire it up", "status": "pending", "dependencies": ["n1"]}
                ]
            }),
        ),
        ScriptedProvider::text_reply("waiting"),
    ]));
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(registry),
        rules: Arc::new(Rules::default().with_plan(true)),
        sandbox_enforced: true,
        clock: Arc::new(SystemClock),
        log,
        system: "test-system".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: Some(hotl_engine::PlanFiles {
            project: "proj".into(),
            dir: plan_dir.clone(),
            repo_mirror: None,
        }),
        initial_goal: None,
        config,
    });
    let mut s = Session { handle, dir };
    s.handle.prompt("plan it".into()).await;

    // The tool's own sink is a test double here, so the actor is driven the
    // way the binary drives it — the command, not the tool internals.
    let (summary, nodes) = tokio::time::timeout(Duration::from_secs(30), rx.recv())
        .await
        .expect("sink timeout")
        .expect("sink closed");
    assert_eq!(summary, "swap the parser");
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[1].dependencies, vec!["n1".to_string()]);
    s.handle.present_plan(summary, nodes).await;

    let mut presented = None;
    loop {
        match next_event(&mut s).await {
            EngineEvent::PlanPresented {
                summary,
                nodes,
                path,
            } => presented = Some((summary, nodes, path)),
            EngineEvent::TurnDone { .. } if presented.is_some() => break,
            EngineEvent::TurnDone { .. } => {}
            _ => {}
        }
    }
    let (summary, nodes, path) = presented.expect("no PlanPresented event");
    assert_eq!(summary, "swap the parser");
    assert_eq!(nodes.len(), 2);
    assert_eq!(
        path.as_deref(),
        Some(plan_dir.join("current.md").display().to_string().as_str())
    );

    let a = hotl_engine::plan_state::read_artifact(&plan_dir).expect("artifact");
    assert_eq!(a.nodes.len(), 2);
    let md = std::fs::read_to_string(plan_dir.join("current.md")).expect("md");
    assert!(md.contains("write the lexer"), "{md}");
    assert!(md.contains("→ verify: cargo test -p lex"), "{md}");

    // The reply tells the model to stop — a plan mode that kept going would
    // spend the whole budget re-planning.
    let log_path = std::fs::read_dir(s.dir.path())
        .expect("session dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .expect("session log");
    let (is_error, content) = result_of(&std::fs::read_to_string(&log_path).expect("read log"));
    assert!(!is_error, "{content}");
    assert!(content.contains("Stop here"), "{content}");
    assert!(content.contains("current.md"), "{content}");
}

struct PausedFinish {
    inner: Arc<ScriptedProvider>,
}

impl hotl_provider::Provider for PausedFinish {
    fn stream(
        &self,
        req: hotl_provider::SamplingRequest,
    ) -> futures_util::stream::BoxStream<
        'static,
        Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>,
    > {
        use futures_util::StreamExt;
        Box::pin(self.inner.stream(req).then(|event| async move {
            if matches!(event, Ok(hotl_provider::StreamEvent::Completed { .. })) {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            event
        }))
    }
}

fn toggle_session(provider: Arc<dyn hotl_provider::Provider>) -> Session {
    toggle_session_in(provider, false)
}

fn toggle_session_in(provider: Arc<dyn hotl_provider::Provider>, plan: bool) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(Registry::builtin()),
        rules: Arc::new(
            Rules::default()
                .with_mode(PermissionMode::Ask)
                .with_plan(plan),
        ),
        sandbox_enforced: true,
        clock: Arc::new(SystemClock),
        log,
        system: "test-system".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    Session { handle, dir }
}

async fn until_turn_done(s: &mut Session) {
    loop {
        if let EngineEvent::TurnDone { .. } = next_event(s).await {
            return;
        }
    }
}

async fn until_ask(s: &mut Session) -> tokio::sync::oneshot::Sender<AskReply> {
    loop {
        if let EngineEvent::Ask { reply, .. } = next_event(s).await {
            return reply;
        }
    }
}

async fn until_text(s: &mut Session) {
    loop {
        if let EngineEvent::TextDelta(_) = next_event(s).await {
            return;
        }
    }
}

fn session_log(s: &Session) -> String {
    let log_path = std::fs::read_dir(s.dir.path())
        .expect("session dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .expect("session log");
    std::fs::read_to_string(&log_path).expect("read log")
}

fn logged_items(log: &str) -> Vec<Item> {
    log.lines()
        .map(|line| serde_json::from_str::<hotl_types::Entry>(line).expect("entry"))
        .filter_map(|entry| match entry.payload {
            EntryPayload::Item { item } => Some(item),
            _ => None,
        })
        .collect()
}

fn is_plan_reminder(item: &Item) -> bool {
    matches!(item, Item::User { text, synthetic: Some(_), .. } if text.contains("Plan mode is"))
}

fn calls_a_tool(item: &Item) -> bool {
    matches!(item, Item::Assistant { blocks, .. } if !hotl_types::assistant_tool_uses(blocks).is_empty())
}

#[tokio::test]
async fn a_plan_toggle_during_a_tool_call_lands_after_the_results() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
        ScriptedProvider::text_reply("done"),
        ScriptedProvider::text_reply("done"),
    ]));
    let mut s = toggle_session(provider.clone());
    s.handle.prompt("go".into()).await;
    let reply = until_ask(&mut s).await;
    s.handle.set_plan(true).await;
    let _ = reply.send(AskReply::Allow);
    until_turn_done(&mut s).await;

    let seen = provider.requests();
    let last = seen.last().expect("requests");
    assert!(seen.len() >= 2, "the turn must sample again after the tool");
    let items: Vec<Item> = last.items.iter().map(|i| (**i).clone()).collect();
    let call = items
        .iter()
        .position(calls_a_tool)
        .expect("the tool call is in the next request");
    assert!(
        matches!(items.get(call + 1), Some(Item::ToolResults { .. })),
        "the results must follow the call directly: {items:#?}"
    );
    assert!(
        items.get(call + 2).is_some_and(is_plan_reminder),
        "the reminder must follow the results: {items:#?}"
    );
    let logged = logged_items(&session_log(&s));
    let call = logged.iter().position(calls_a_tool).expect("logged call");
    assert!(matches!(
        logged.get(call + 1),
        Some(Item::ToolResults { .. })
    ));
}

#[tokio::test]
async fn a_plan_toggle_mid_sample_lands_after_that_reply() {
    let inner = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("one"),
        ScriptedProvider::text_reply("two"),
    ]));
    let mut s = toggle_session(Arc::new(PausedFinish {
        inner: inner.clone(),
    }));
    s.handle.prompt("go 0".into()).await;
    until_text(&mut s).await;
    s.handle.set_plan(true).await;
    until_turn_done(&mut s).await;
    s.handle.prompt("go 1".into()).await;
    until_turn_done(&mut s).await;

    let seen = inner.requests();
    assert_eq!(seen.len(), 2);
    let items: Vec<Item> = seen[1].items.iter().map(|i| (**i).clone()).collect();
    let reply = items
        .iter()
        .position(|i| matches!(i, Item::Assistant { .. }))
        .expect("the first reply is in the next request");
    assert!(
        items.get(reply + 1).is_some_and(is_plan_reminder),
        "the reminder must follow the reply it did not see: {items:#?}"
    );
    assert_eq!(items.iter().filter(|i| is_plan_reminder(i)).count(), 1);
}

#[tokio::test]
async fn plan_on_then_off_inside_one_batch_leaves_no_reminder() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
        ScriptedProvider::text_reply("done"),
    ]));
    let mut s = toggle_session(provider.clone());
    s.handle.prompt("go".into()).await;
    let reply = until_ask(&mut s).await;
    s.handle.set_plan(true).await;
    s.handle.set_plan(false).await;
    let _ = reply.send(AskReply::Allow);
    until_turn_done(&mut s).await;

    let log = session_log(&s);
    assert!(
        !logged_items(&log).iter().any(is_plan_reminder),
        "a toggle that came back to where it started must not tell the model anything"
    );
    let plan_sets = log
        .lines()
        .map(|line| serde_json::from_str::<hotl_types::Entry>(line).expect("entry"))
        .filter(|e| matches!(e.payload, EntryPayload::PlanSet { .. }))
        .count();
    assert_eq!(plan_sets, 2, "both toggles are still recorded");
    let names = tool_names(&provider.last_request().expect("requests"));
    assert!(names.contains(&"write".to_string()), "{names:?}");
}

#[tokio::test]
async fn a_parked_plan_reminder_does_not_start_a_turn() {
    let inner = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "one",
    )]));
    let mut s = toggle_session(Arc::new(PausedFinish {
        inner: inner.clone(),
    }));
    s.handle.prompt("go".into()).await;
    until_text(&mut s).await;
    s.handle.set_plan(true).await;
    until_turn_done(&mut s).await;

    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(500), s.handle.events.recv()).await
    {
        assert!(
            !matches!(event, EngineEvent::TurnStarted { .. }),
            "a plan reminder must not start a turn"
        );
    }
    assert_eq!(inner.request_count(), 1);
    let logged = logged_items(&session_log(&s));
    assert!(
        logged.last().is_some_and(is_plan_reminder),
        "the reminder lands at the end of the turn, after the reply: {logged:#?}"
    );
}

async fn toggles_inside_one_batch(start_in_plan: bool, toggles: [bool; 2]) -> Vec<Item> {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
        ScriptedProvider::text_reply("done"),
        ScriptedProvider::text_reply("done"),
    ]));
    let mut s = toggle_session_in(provider, start_in_plan);
    s.handle.prompt("go".into()).await;
    let reply = until_ask(&mut s).await;
    for plan in toggles {
        s.handle.set_plan(plan).await;
    }
    let _ = reply.send(AskReply::Allow);
    until_turn_done(&mut s).await;
    logged_items(&session_log(&s))
}

fn reminder_texts(items: &[Item]) -> Vec<String> {
    items
        .iter()
        .filter(|i| is_plan_reminder(i))
        .filter_map(|i| match i {
            Item::User { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn plan_on_while_on_then_off_inside_one_batch_tells_the_model_it_is_off() {
    let items = toggles_inside_one_batch(true, [true, false]).await;
    let said = reminder_texts(&items);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Plan mode is off"), "{said:?}");
    let call = items.iter().position(calls_a_tool).expect("logged call");
    assert!(matches!(
        items.get(call + 1),
        Some(Item::ToolResults { .. })
    ));
    assert!(
        items.get(call + 2).is_some_and(is_plan_reminder),
        "{items:#?}"
    );
}

#[tokio::test]
async fn plan_off_while_off_then_on_inside_one_batch_tells_the_model_it_is_on() {
    let items = toggles_inside_one_batch(false, [false, true]).await;
    let said = reminder_texts(&items);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Plan mode is on"), "{said:?}");
}

#[tokio::test]
async fn a_repeated_plan_toggle_outside_a_batch_adds_no_second_reminder() {
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "one",
    )]));
    let mut s = toggle_session(provider);
    s.handle.set_plan(true).await;
    s.handle.set_plan(true).await;
    s.handle.prompt("go".into()).await;
    until_turn_done(&mut s).await;
    let said = reminder_texts(&logged_items(&session_log(&s)));
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Plan mode is on"), "{said:?}");
}
