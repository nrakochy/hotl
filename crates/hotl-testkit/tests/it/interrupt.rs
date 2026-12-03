//! Interrupt delivery in the windows that used to swallow it: a pending
//! permission ask, the inline compaction summarize, and the actor's own
//! lifetime once every handle is gone.

use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::BoxStream;
use hotl_engine::{
    spawn_session, AskReply, EngineConfig, EngineEvent, Outcome, SessionDeps, SessionHandle,
};
use hotl_platform::SystemClock;
use hotl_provider::{Provider, ProviderError, SamplingRequest, ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Registry};
use serde_json::json;

struct Session {
    handle: SessionHandle,
    dir: tempfile::TempDir,
}

fn session(provider: Arc<dyn Provider>, config: EngineConfig) -> Session {
    session_with_hooks(provider, config, None)
}

fn session_with_hooks(
    provider: Arc<dyn Provider>,
    config: EngineConfig,
    hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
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

async fn next_event(s: &mut Session) -> EngineEvent {
    tokio::time::timeout(Duration::from_secs(30), s.handle.events.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed")
}

#[tokio::test]
async fn interrupt_ends_the_turn_while_an_ask_is_pending() {
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::tool_call(
        "t1",
        "bash",
        json!({"command": "echo hi"}),
    )]));
    let mut s = session(provider, EngineConfig::default());
    s.handle.prompt("go".into()).await;

    // Reach the ask and *hold* its reply channel open — the interrupt alone
    // must end the turn, not a dropped sender reading as a deny.
    let held_reply = loop {
        if let EngineEvent::Ask { reply, .. } = next_event(&mut s).await {
            break reply;
        }
    };
    s.handle.interrupt();
    let outcome = loop {
        if let EngineEvent::TurnDone { outcome, .. } = next_event(&mut s).await {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    drop(held_reply);
}

#[tokio::test]
async fn a_cancelled_sample_adds_its_reported_input_tokens() {
    let mut script = vec![Ok(StreamEvent::UsageSoFar {
        usage: hotl_types::TokenUsage {
            input_tokens: 10_000_000,
            ..Default::default()
        },
    })];
    script.extend(ScriptedProvider::partial_text("half"));
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::hang_after(
        script,
    )]));
    let mut s = session(
        provider,
        EngineConfig {
            model: "claude-opus-4-8".into(),
            max_tokens: 100,
            context_window: 1_000_000_000,
            max_cost_usd: 100.0,
            ..Default::default()
        },
    );
    s.handle.prompt("go".into()).await;
    let mut spend = Vec::new();
    let (outcome, usage) = loop {
        match next_event(&mut s).await {
            EngineEvent::TextDelta(_) => s.handle.interrupt(),
            EngineEvent::BudgetNotice { used_usd, .. } => spend.push(used_usd),
            EngineEvent::TurnDone { outcome, usage, .. } => break (outcome, usage),
            _ => {}
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(usage.input_tokens, 10_000_000, "{usage:?}");
    assert_eq!(spend.len(), 1, "{spend:?}");
    assert!((spend[0] - 50.0).abs() < 0.01, "{spend:?}");
}

#[tokio::test]
async fn an_abandoned_speculative_digest_is_counted() {
    let main = Arc::new(ScriptedProvider::new(Vec::new()));
    let reported = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(ReportingHungSummarize {
        main: Arc::clone(&main),
        reported: Arc::clone(&reported),
    });
    let mut s = session(
        provider,
        EngineConfig {
            context_window: 1000,
            max_turns: 10,
            ..Default::default()
        },
    );
    let file = s.dir.path().join("f.txt");
    std::fs::write(&file, "small file body").expect("fixture");
    let path = file.to_str().expect("utf8 path").to_string();
    let with_usage = |id: &str, input_tokens: u64| {
        let mut script = ScriptedProvider::tool_call(id, "read", json!({"path": path}));
        if let Some(Ok(StreamEvent::Completed { usage, .. })) = script.last_mut() {
            usage.input_tokens = input_tokens;
        }
        script
    };
    main.push_script(with_usage("t1", 650));
    main.push_script(with_usage("t2", 850));
    main.push_script(ScriptedProvider::text_reply("must never be reached"));

    s.handle.prompt("start the long task".into()).await;
    let mut tools_done = 0;
    while tools_done < 2 {
        match next_event(&mut s).await {
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::ToolDone { .. } => tools_done += 1,
            _ => {}
        }
    }
    tokio::time::timeout(Duration::from_secs(30), reported.notified())
        .await
        .expect("the digest never reported its usage");
    s.handle.interrupt();
    let (outcome, usage) = loop {
        if let EngineEvent::TurnDone { outcome, usage, .. } = next_event(&mut s).await {
            break (outcome, usage);
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(usage.input_tokens, 650 + 850 + 4_321, "{usage:?}");
}

#[tokio::test]
async fn a_fold_stopped_on_the_speculative_path_still_counts_the_digest() {
    let main = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut digest = ScriptedProvider::text_reply("GOAL: keep going");
    if let Some(Ok(StreamEvent::Completed { usage, .. })) = digest.last_mut() {
        usage.input_tokens = 4_321;
    }
    let provider = Arc::new(GatedDigest {
        main: Arc::clone(&main),
        digest: Arc::new(ScriptedProvider::new(vec![digest])),
        open: Arc::new(tokio::sync::Notify::new()),
    });
    let open = Arc::clone(&provider.open);
    open.notify_one();
    let hook = Arc::new(HungPreCompact::default());
    let mut s = session_with_hooks(
        provider,
        EngineConfig {
            context_window: 1000,
            max_turns: 10,
            ..Default::default()
        },
        Some(Arc::clone(&hook) as Arc<dyn hotl_engine::hooks::Hooks>),
    );
    let file = s.dir.path().join("f.txt");
    std::fs::write(&file, "small file body").expect("fixture");
    let path = file.to_str().expect("utf8 path").to_string();
    let with_usage = |id: &str, input_tokens: u64| {
        let mut script = ScriptedProvider::tool_call(id, "read", json!({"path": path}));
        if let Some(Ok(StreamEvent::Completed { usage, .. })) = script.last_mut() {
            usage.input_tokens = input_tokens;
        }
        script
    };
    main.push_script(with_usage("t1", 650));
    main.push_script(with_usage("t2", 850));
    main.push_script(ScriptedProvider::text_reply("must never be reached"));

    s.handle.prompt("start the long task".into()).await;
    let mut tools_done = 0;
    while tools_done < 2 {
        match next_event(&mut s).await {
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::ToolDone { .. } => tools_done += 1,
            _ => {}
        }
    }
    tokio::time::timeout(Duration::from_secs(30), hook.called.notified())
        .await
        .expect("the fold never reached the pre-compact hook");
    s.handle.interrupt();
    let (outcome, usage) = loop {
        if let EngineEvent::TurnDone { outcome, usage, .. } = next_event(&mut s).await {
            break (outcome, usage);
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(usage.input_tokens, 650 + 850 + 4_321, "{usage:?}");
}

struct ReportingHungSummarize {
    main: Arc<ScriptedProvider>,
    reported: Arc<tokio::sync::Notify>,
}

impl Provider for ReportingHungSummarize {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        use futures_util::StreamExt;
        if req.system.contains("compress") {
            let reported = Arc::clone(&self.reported);
            Box::pin(
                futures_util::stream::iter(vec![Ok(StreamEvent::UsageSoFar {
                    usage: hotl_types::TokenUsage {
                        input_tokens: 4_321,
                        ..Default::default()
                    },
                })])
                .chain(
                    futures_util::stream::once(async move {
                        reported.notify_one();
                        std::future::pending::<()>().await
                    })
                    .filter_map(|()| std::future::ready(None)),
                ),
            )
        } else {
            self.main.stream(req)
        }
    }
}

/// Routes compaction summarize requests into a stream that never completes;
/// everything else goes to the scripted main provider.
struct HangingSummarize {
    main: Arc<ScriptedProvider>,
}

impl Provider for HangingSummarize {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        if req.system.contains("compress") {
            Box::pin(futures_util::stream::pending())
        } else {
            self.main.stream(req)
        }
    }
}

#[tokio::test]
async fn interrupt_lands_during_the_inline_compaction_summarize() {
    let main = Arc::new(ScriptedProvider::new(Vec::new()));
    let provider = Arc::new(HangingSummarize {
        main: Arc::clone(&main),
    });
    // Reset-mode compaction never speculates, so the fold's summarize runs
    // inline in the actor — the window that used to swallow interrupts.
    let mut s = session(
        provider,
        EngineConfig {
            context_window: 1000,
            max_turns: 10,
            compaction_reset: true,
            ..Default::default()
        },
    );
    let file = s.dir.path().join("f.txt");
    std::fs::write(&file, "small file body").expect("fixture");
    let path = file.to_str().expect("utf8 path").to_string();
    let with_usage = |id: &str, input_tokens: u64| {
        let mut script = ScriptedProvider::tool_call(id, "read", json!({"path": path}));
        if let Some(Ok(StreamEvent::Completed { usage, .. })) = script.last_mut() {
            usage.input_tokens = input_tokens;
        }
        script
    };
    // Walk the estimate over the 80% trigger: the second sample's report puts
    // the next request past it, ending the turn in a compaction request.
    main.push_script(with_usage("t1", 650));
    main.push_script(with_usage("t2", 850));
    main.push_script(ScriptedProvider::text_reply("must never be reached"));

    s.handle.prompt("start the long task".into()).await;
    let mut tools_done = 0;
    while tools_done < 2 {
        match next_event(&mut s).await {
            // The filler `read` targets an absolute tempdir path, which is
            // outside the working directory the tool guard is anchored to, so
            // it is a protected ask. Approve it — this test is about the
            // compaction window, not about permissions. (`speculation.rs`
            // drives the same script the same way.)
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::ToolDone { .. } => tools_done += 1,
            _ => {}
        }
    }
    // Let the turn finish and the actor park in the hanging summarize, then
    // interrupt: the compaction window must honor it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.handle.interrupt();
    let outcome = loop {
        if let EngineEvent::TurnDone { outcome, .. } = next_event(&mut s).await {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    assert!(
        main.request_count() <= 2,
        "the continuation must not sample after an interrupt"
    );
}

/// T1-4: the speculative summarize hangs. The turn reaches `ContextFull`,
/// calls `take_speculation`, and must still honor the interrupt — the test
/// above sets `compaction_reset: true`, which DISABLES speculation and routes
/// around this path entirely. Do not add that flag here.
#[tokio::test]
async fn interrupt_lands_during_the_speculative_summarize() {
    let main = Arc::new(ScriptedProvider::new(Vec::new()));
    let provider = Arc::new(HangingSummarize {
        main: Arc::clone(&main),
    });
    let mut s = session(
        provider,
        EngineConfig {
            context_window: 1000,
            max_turns: 10,
            ..Default::default()
        },
    );
    let file = s.dir.path().join("f.txt");
    std::fs::write(&file, "small file body").expect("fixture");
    let path = file.to_str().expect("utf8 path").to_string();
    let with_usage = |id: &str, input_tokens: u64| {
        let mut script = ScriptedProvider::tool_call(id, "read", json!({"path": path}));
        if let Some(Ok(StreamEvent::Completed { usage, .. })) = script.last_mut() {
            usage.input_tokens = input_tokens;
        }
        script
    };
    // 650 crosses SPECULATE_TRIGGER (fires the hanging digest); 850 crosses
    // COMPACT_TRIGGER (the next build_request returns ContextFull).
    main.push_script(with_usage("t1", 650));
    main.push_script(with_usage("t2", 850));
    main.push_script(ScriptedProvider::text_reply("must never be reached"));

    s.handle.prompt("start the long task".into()).await;
    let mut tools_done = 0;
    while tools_done < 2 {
        match next_event(&mut s).await {
            // Same protected ask as the test above: the filler `read` targets
            // an absolute tempdir path outside the guard's anchor. Approve it —
            // this test is about the speculation window, not permissions.
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::ToolDone { .. } => tools_done += 1,
            _ => {}
        }
    }
    // The turn is now parked in take_speculation on a task that will never
    // finish. The interrupt must land there, not after the process is killed.
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.handle.interrupt();
    let outcome = loop {
        if let EngineEvent::TurnDone { outcome, .. } = next_event(&mut s).await {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    assert!(
        main.request_count() <= 2,
        "the continuation must not sample after an interrupt"
    );
}

#[tokio::test]
async fn actor_exits_once_the_handle_drops() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider, EngineConfig::default());
    // Detach the event receiver (as the surfaces do), then drop the handle:
    // the actor's weak command sender must let the channel close and the
    // task exit — observed as the event stream ending — instead of leaking.
    let mut events = std::mem::replace(&mut s.handle.events, tokio::sync::mpsc::channel(1).1);
    drop(s.handle);
    let closed = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("actor task never exited after the handle dropped");
    assert!(closed.is_none(), "no events expected, just channel close");
}

struct GatedDigest {
    main: Arc<ScriptedProvider>,
    digest: Arc<ScriptedProvider>,
    open: Arc<tokio::sync::Notify>,
}

impl Provider for GatedDigest {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        use futures_util::StreamExt;
        if req.system.contains("compress") {
            let open = Arc::clone(&self.open);
            let inner = self.digest.stream(req);
            Box::pin(
                futures_util::stream::once(async move { open.notified().await })
                    .filter_map(|()| std::future::ready(None))
                    .chain(inner),
            )
        } else {
            self.main.stream(req)
        }
    }
}

#[derive(Default)]
struct HungPreCompact {
    called: Arc<tokio::sync::Notify>,
}

impl hotl_engine::hooks::Hooks for HungPreCompact {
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
    fn pre_compact<'a>(
        &'a self,
        _actor: &'a str,
        _info: &'a hotl_engine::hooks::CompactInfo,
    ) -> futures_util::future::BoxFuture<'a, hotl_engine::hooks::PreCompactDecision> {
        self.called.notify_one();
        Box::pin(std::future::pending())
    }
}

fn seed_item(text: &str) -> hotl_types::Item {
    hotl_types::Item::User {
        text: text.into(),
        synthetic: None,
        images: Vec::new(),
    }
}

fn long_history() -> Vec<hotl_types::Item> {
    vec![
        seed_item("first"),
        seed_item(&"y".repeat(2_600)),
        hotl_types::Item::Assistant {
            blocks: vec![json!({"type": "text", "text": "listed"})],
            model: None,
        },
        seed_item("second"),
        hotl_types::Item::Assistant {
            blocks: vec![json!({"type": "text", "text": "noted"})],
            model: None,
        },
    ]
}

struct FoldSession {
    handle: SessionHandle,
    log_path: std::path::PathBuf,
    pause_acks: Arc<std::sync::atomic::AtomicBool>,
    fault: Box<dyn Fn(hotl_store::WriteFault) + Send + Sync>,
    _dir: tempfile::TempDir,
}

fn fold_session(
    provider: Arc<dyn Provider>,
    hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
) -> FoldSession {
    let config = EngineConfig {
        model: "test-model".into(),
        context_window: 1_000,
        keep_results_turns: 0,
        max_turns: 10,
        compaction_reset: true,
        ..Default::default()
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let mut log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let initial_items = long_history();
    for item in &initial_items {
        log.append(&hotl_types::EntryPayload::Item { item: item.clone() }, 0)
            .expect("seed append");
    }
    let log_path = log.path().to_path_buf();
    let pause_acks = log.pause_ack_handle();
    let fault = Box::new(log.fault_injector());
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
        initial_items,
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    FoldSession {
        handle,
        log_path,
        pause_acks,
        fault,
        _dir: dir,
    }
}

async fn next_fold_event(s: &mut FoldSession) -> EngineEvent {
    tokio::time::timeout(Duration::from_secs(30), s.handle.events.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed")
}

fn compaction_entries(log_path: &std::path::Path) -> usize {
    std::fs::read_to_string(log_path)
        .expect("read log")
        .lines()
        .filter_map(|l| serde_json::from_str::<hotl_types::Entry>(l).ok())
        .filter(|e| matches!(e.payload, hotl_types::EntryPayload::Compaction { .. }))
        .count()
}

fn live_items(s: &FoldSession) -> Vec<hotl_types::Item> {
    s.handle
        .head()
        .borrow()
        .snapshot()
        .durable
        .iter()
        .map(|i| (**i).clone())
        .collect()
}

fn replayed_items(s: &FoldSession) -> Vec<hotl_types::Item> {
    hotl_store::replay(&s.log_path).expect("replay").items
}

#[tokio::test]
async fn esc_while_the_fold_entry_is_being_written_keeps_log_and_head_in_step() {
    let open = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(GatedDigest {
        main: Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
            "must never be reached",
        )])),
        digest: Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
            "GOAL: keep going",
        )])),
        open: Arc::clone(&open),
    });
    let mut s = fold_session(provider, None);
    s.handle.prompt("third".into()).await;
    while !matches!(
        next_fold_event(&mut s).await,
        EngineEvent::Compacting { .. }
    ) {}
    s.pause_acks
        .store(true, std::sync::atomic::Ordering::SeqCst);
    open.notify_one();
    tokio::time::timeout(Duration::from_secs(30), async {
        while compaction_entries(&s.log_path) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the fold entry never reached the log");
    s.handle.interrupt();
    s.pause_acks
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let outcome = loop {
        if let EngineEvent::TurnDone { outcome, .. } = next_fold_event(&mut s).await {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(compaction_entries(&s.log_path), 1);
    assert_eq!(replayed_items(&s), live_items(&s));
}

#[tokio::test]
async fn a_fold_that_cannot_be_saved_still_counts_its_summary() {
    let open = Arc::new(tokio::sync::Notify::new());
    let mut digest = ScriptedProvider::text_reply("GOAL: keep going");
    if let Some(Ok(StreamEvent::Completed { usage, .. })) = digest.last_mut() {
        usage.input_tokens = 4_321;
    }
    let provider = Arc::new(GatedDigest {
        main: Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
            "must never be reached",
        )])),
        digest: Arc::new(ScriptedProvider::new(vec![digest])),
        open: Arc::clone(&open),
    });
    let mut s = fold_session(provider, None);
    s.handle.prompt("third".into()).await;
    while !matches!(
        next_fold_event(&mut s).await,
        EngineEvent::Compacting { .. }
    ) {}
    (s.fault)(hotl_store::WriteFault::FailBeforeWrite);
    open.notify_one();
    let (outcome, usage) = loop {
        if let EngineEvent::TurnDone { outcome, usage, .. } = next_fold_event(&mut s).await {
            break (outcome, usage);
        }
    };
    assert!(
        matches!(&outcome, Outcome::Error { message } if message.contains("sealed")),
        "{outcome:?}"
    );
    assert_eq!(usage.input_tokens, 4_321, "{usage:?}");
    assert_eq!(compaction_entries(&s.log_path), 0);
}

#[tokio::test]
async fn esc_during_summarize_writes_no_fold_entry() {
    let provider = Arc::new(GatedDigest {
        main: Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
            "must never be reached",
        )])),
        digest: Arc::new(ScriptedProvider::new(Vec::new())),
        open: Arc::new(tokio::sync::Notify::new()),
    });
    let mut s = fold_session(provider, None);
    s.handle.prompt("third".into()).await;
    while !matches!(
        next_fold_event(&mut s).await,
        EngineEvent::Compacting { .. }
    ) {}
    s.handle.interrupt();
    let outcome = loop {
        if let EngineEvent::TurnDone { outcome, .. } = next_fold_event(&mut s).await {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(compaction_entries(&s.log_path), 0);
    assert_eq!(replayed_items(&s), live_items(&s));
}

#[tokio::test]
async fn a_hung_pre_compact_hook_ends_on_esc() {
    let digest = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "GOAL: keep going",
    )]));
    let provider = Arc::new(GatedDigest {
        main: Arc::new(ScriptedProvider::new(Vec::new())),
        digest: Arc::clone(&digest),
        open: Arc::new(tokio::sync::Notify::new()),
    });
    let mut s = fold_session(provider, Some(Arc::new(HungPreCompact::default())));
    assert_eq!(
        s.handle.fold(None).await,
        Some(hotl_engine::FoldAdmission::Started)
    );
    while !matches!(
        next_fold_event(&mut s).await,
        EngineEvent::Compacting { .. }
    ) {}
    s.handle.interrupt();
    match next_fold_event(&mut s).await {
        EngineEvent::FoldSkipped { reason } => assert_eq!(reason, "compaction stopped"),
        other => panic!("expected the fold to stop, got {other:?}"),
    }
    assert_eq!(digest.request_count(), 0, "no summarize after the stop");
    assert_eq!(compaction_entries(&s.log_path), 0);
    assert_eq!(replayed_items(&s), live_items(&s));
}

struct BatchProbe {
    name: &'static str,
    asks: bool,
}

impl hotl_tools::Tool for BatchProbe {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &str {
        "test probe"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn permission(&self, _input: &serde_json::Value) -> hotl_tools::Permission {
        if self.asks {
            hotl_tools::Permission::Ask {
                summary: self.name.to_string(),
            }
        } else {
            hotl_tools::Permission::None
        }
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        true
    }
    fn run<'a>(
        &'a self,
        _input: serde_json::Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, hotl_tools::ToolOutcome> {
        Box::pin(std::future::ready(hotl_tools::ToolOutcome::ok("ran")))
    }
}

#[tokio::test]
async fn a_cancel_between_gates_starts_none_of_the_rest() {
    let mut registry = Registry::builtin();
    registry.register(Box::new(BatchProbe {
        name: "asker",
        asks: true,
    }));
    registry.register(Box::new(BatchProbe {
        name: "free",
        asks: false,
    }));
    let batch = vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::Completed {
            stop: hotl_types::StopReason::ToolUse,
            usage: hotl_types::TokenUsage::default(),
            blocks: vec![
                json!({"type": "tool_use", "id": "a1", "name": "asker", "input": {}}),
                json!({"type": "tool_use", "id": "f1", "name": "free", "input": {}}),
            ],
        }),
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![
        batch,
        ScriptedProvider::text_reply("must never be sampled"),
    ]));
    let config = EngineConfig::default();
    let dir = tempfile::tempdir().expect("tempdir");
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(registry),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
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

    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match next_event(&mut s).await {
                EngineEvent::Ask { .. } => s.handle.interrupt(),
                EngineEvent::ToolStart { id, .. } => panic!("{id} started after the cancel"),
                EngineEvent::TurnDone { outcome, .. } => return outcome,
                _ => {}
            }
        }
    })
    .await
    .expect("the cancelled batch must end");
    assert_eq!(outcome, Outcome::Cancelled);
    let free = s
        .handle
        .head()
        .borrow()
        .snapshot()
        .durable
        .iter()
        .find_map(|item| match &**item {
            hotl_types::Item::ToolResults { results } => results
                .iter()
                .find(|r| r.tool_use_id == "f1")
                .map(|r| r.content.clone()),
            _ => None,
        });
    assert_eq!(free.as_deref(), Some("Not executed (turn stopped)."));
}

struct DropSignal(Arc<tokio::sync::Notify>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

struct EndlessDeltas {
    dropped: Arc<tokio::sync::Notify>,
}

impl Provider for EndlessDeltas {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        use futures_util::StreamExt;
        if req.tools.is_empty() {
            return Box::pin(futures_util::stream::iter(ScriptedProvider::text_reply(
                "a side request",
            )));
        }
        let signal = DropSignal(Arc::clone(&self.dropped));
        let head = futures_util::stream::iter(vec![
            Ok(StreamEvent::Started { request_id: None }),
            Ok(StreamEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            }),
        ]);
        let deltas = futures_util::stream::repeat_with(|| {
            Ok(StreamEvent::TextDelta {
                index: 0,
                text: "x".into(),
            })
        });
        Box::pin(head.chain(deltas).map(move |event| {
            let _ = &signal;
            event
        }))
    }
}

async fn wait_until_the_event_buffer_is_full(s: &Session) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while s.handle.events.capacity() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the turn must fill the event buffer");
}

#[tokio::test]
async fn a_full_event_channel_does_not_block_cancel() {
    let dropped = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(EndlessDeltas {
        dropped: Arc::clone(&dropped),
    });
    let mut s = session(
        provider,
        EngineConfig {
            ack_mode: hotl_engine::AckMode::Sync,
            ..EngineConfig::default()
        },
    );
    s.handle.prompt("go".into()).await;
    wait_until_the_event_buffer_is_full(&s).await;

    s.handle.interrupt();
    tokio::time::timeout(Duration::from_secs(30), dropped.notified())
        .await
        .expect("a cancelled turn must let go of its stream while nobody reads its events");

    let outcome = loop {
        if let EngineEvent::TurnDone { outcome, .. } = next_event(&mut s).await {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
}

fn deltas_then_a_write(path: &str, deltas: usize) -> Vec<Result<StreamEvent, ProviderError>> {
    let mut script = vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::BlockStart {
            index: 0,
            kind: "text".into(),
        }),
    ];
    script.extend((0..deltas).map(|_| {
        Ok(StreamEvent::TextDelta {
            index: 0,
            text: "x".into(),
        })
    }));
    let input = json!({"path": path, "content": "never written"});
    script.extend([
        Ok(StreamEvent::BlockEnd { index: 0 }),
        Ok(StreamEvent::BlockStart {
            index: 1,
            kind: "tool_use".into(),
        }),
        Ok(StreamEvent::BlockEnd { index: 1 }),
        Ok(StreamEvent::Completed {
            stop: hotl_types::StopReason::ToolUse,
            usage: hotl_types::TokenUsage::default(),
            blocks: vec![
                json!({"type": "text", "text": "x".repeat(deltas)}),
                json!({"type": "tool_use", "id": "w1", "name": "write", "input": input}),
            ],
        }),
    ]);
    script
}

fn pending_ask_logged(dir: &std::path::Path) -> bool {
    let mut texts = String::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                texts.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    texts
        .lines()
        .filter_map(|l| serde_json::from_str::<hotl_types::Entry>(l).ok())
        .any(|e| matches!(e.payload, hotl_types::EntryPayload::PendingAsk { .. }))
}

#[tokio::test]
async fn an_ask_sent_into_a_full_event_channel_then_esc_runs_nothing() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(
        provider.clone(),
        EngineConfig {
            ack_mode: hotl_engine::AckMode::Sync,
            ..EngineConfig::default()
        },
    );
    let target = s.dir.path().join("out.txt");
    let path = target.to_str().expect("utf8 path").to_string();
    let events_before_the_ask = 3;
    let deltas = s.handle.events.capacity() - events_before_the_ask;
    provider.push_script(deltas_then_a_write(&path, deltas));
    s.handle.prompt("go".into()).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while !pending_ask_logged(s.dir.path()) || s.handle.events.capacity() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the turn never reached the ask with a full event buffer");

    s.handle.interrupt();
    let mut asks = 0;
    let outcome = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match s.handle.events.recv().await.expect("event channel closed") {
                EngineEvent::Ask { reply, .. } => {
                    asks += 1;
                    let _ = reply.send(AskReply::Allow);
                }
                EngineEvent::TurnDone { outcome, .. } => break outcome,
                _ => {}
            }
        }
    })
    .await
    .expect("the turn never ended");
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(
        asks, 0,
        "the ask was still waiting for room when Esc came, so it is never shown"
    );
    assert!(!target.exists(), "a cancelled ask must not run its call");
    assert_eq!(provider.request_count(), 1);
}

#[derive(Default)]
struct SessionEndCount(std::sync::atomic::AtomicU32);

impl hotl_engine::hooks::Hooks for SessionEndCount {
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
    fn on_session_end<'a>(&'a self, _actor: &'a str) -> futures_util::future::BoxFuture<'a, ()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(std::future::ready(()))
    }
    fn event_mask(&self) -> hotl_engine::hooks::EventMask {
        hotl_engine::hooks::EventMask::SESSION_END
    }
}

#[tokio::test]
async fn finish_runs_the_session_end_hook_with_a_full_event_buffer() {
    let mut reply = vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::BlockStart {
            index: 0,
            kind: "text".into(),
        }),
    ];
    for _ in 0..400 {
        reply.push(Ok(StreamEvent::TextDelta {
            index: 0,
            text: "x".into(),
        }));
    }
    reply.push(Ok(StreamEvent::BlockEnd { index: 0 }));
    reply.push(Ok(StreamEvent::Completed {
        stop: hotl_types::StopReason::EndTurn,
        usage: hotl_types::TokenUsage::default(),
        blocks: vec![json!({"type": "text", "text": "x".repeat(400)})],
    }));
    let provider = Arc::new(ScriptedProvider::new(vec![reply]));
    let hooks = Arc::new(SessionEndCount::default());
    let config = EngineConfig::default();
    let dir = tempfile::tempdir().expect("tempdir");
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
        hooks: Some(hooks.clone()),
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    let s = Session { handle, dir };
    s.handle.prompt("go".into()).await;
    wait_until_the_event_buffer_is_full(&s).await;

    tokio::time::timeout(
        Duration::from_secs(30),
        s.handle.finish(Duration::from_secs(5)),
    )
    .await
    .expect("finish is bounded by its grace");
    assert_eq!(hooks.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_call_gated_before_esc_with_a_free_slot_never_starts() {
    let mut registry = Registry::builtin();
    registry.register(Box::new(BatchProbe {
        name: "asker",
        asks: true,
    }));
    registry.register(Box::new(BatchProbe {
        name: "free",
        asks: false,
    }));
    let batch = vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::Completed {
            stop: hotl_types::StopReason::ToolUse,
            usage: hotl_types::TokenUsage::default(),
            blocks: vec![
                json!({"type": "tool_use", "id": "f0", "name": "free", "input": {}}),
                json!({"type": "tool_use", "id": "a1", "name": "asker", "input": {}}),
            ],
        }),
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![
        batch,
        ScriptedProvider::text_reply("must never be sampled"),
    ]));
    let config = EngineConfig::default();
    let dir = tempfile::tempdir().expect("tempdir");
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(registry),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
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

    let (outcome, closed) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut closed = None;
        loop {
            match next_event(&mut s).await {
                EngineEvent::Ask { .. } => s.handle.interrupt(),
                EngineEvent::ToolStart { id, .. } => panic!("{id} started after the cancel"),
                EngineEvent::ToolDone { id, ok, output, .. } if id == "f0" => {
                    closed = Some((ok, output))
                }
                EngineEvent::TurnDone { outcome, .. } => return (outcome, closed),
                _ => {}
            }
        }
    })
    .await
    .expect("the cancelled batch must end");
    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(
        closed,
        Some((false, "Not executed (turn stopped).".to_string())),
        "the stopped call must be closed"
    );
    let free = s
        .handle
        .head()
        .borrow()
        .snapshot()
        .durable
        .iter()
        .find_map(|item| match &**item {
            hotl_types::Item::ToolResults { results } => results
                .iter()
                .find(|r| r.tool_use_id == "f0")
                .map(|r| r.content.clone()),
            _ => None,
        });
    assert_eq!(free.as_deref(), Some("Not executed (turn stopped)."));
}

#[tokio::test]
async fn an_idle_compact_stopped_by_esc_leaves_a_fresh_stop_signal() {
    let digest = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "GOAL: keep going",
    )]));
    let provider = Arc::new(GatedDigest {
        main: Arc::new(ScriptedProvider::new(Vec::new())),
        digest: Arc::clone(&digest),
        open: Arc::new(tokio::sync::Notify::new()),
    });
    let mut s = fold_session(provider, Some(Arc::new(HungPreCompact::default())));
    assert_eq!(
        s.handle.fold(None).await,
        Some(hotl_engine::FoldAdmission::Started)
    );
    while !matches!(
        next_fold_event(&mut s).await,
        EngineEvent::Compacting { .. }
    ) {}
    s.handle.interrupt();
    while !matches!(
        next_fold_event(&mut s).await,
        EngineEvent::FoldSkipped { .. }
    ) {}
    assert!(
        !s.handle.turn_cancel().token().is_cancelled(),
        "an idle session must not keep the stopped fold's signal"
    );
}

#[tokio::test]
async fn an_interrupt_while_idle_leaves_a_fresh_stop_signal() {
    let s = session(
        Arc::new(ScriptedProvider::new(Vec::new())),
        EngineConfig::default(),
    );
    s.handle.interrupt();
    assert!(
        !s.handle.turn_cancel().token().is_cancelled(),
        "an Esc with nothing running must not refuse later network asks"
    );
}
