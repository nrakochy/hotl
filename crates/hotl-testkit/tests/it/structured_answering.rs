use std::sync::Arc;
use std::time::Duration;

use hotl_engine::{spawn_session, AskReply, EngineConfig, EngineEvent, SessionCmd, SessionHandle};
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_testkit::{next_event, session_deps};
use hotl_types::SyntheticReason;
use serde_json::json;
use tokio::sync::oneshot;

struct Session {
    handle: Arc<SessionHandle>,
    events: tokio::sync::mpsc::Receiver<EngineEvent>,
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

fn session(provider: Arc<ScriptedProvider>) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let mut deps = session_deps(provider, log);
    deps.system = "sys".into();
    deps.config = config;
    let mut handle = spawn_session(deps);
    let events = std::mem::replace(&mut handle.events, tokio::sync::mpsc::channel(1).1);
    Session {
        handle: Arc::new(handle),
        events,
        dir,
    }
}

async fn parked_at_an_ask(scripts: usize) -> (Session, oneshot::Sender<AskReply>) {
    let mut all = vec![ScriptedProvider::tool_call(
        "t1",
        "bash",
        json!({"command": "echo hi"}),
    )];
    all.extend((0..scripts).map(|i| ScriptedProvider::text_reply(&format!("reply {i}"))));
    let mut s = session(Arc::new(ScriptedProvider::new(all)));
    s.handle
        .prompt_answering(1, "p1".into(), Vec::new())
        .await
        .expect("the session is running");
    let reply = loop {
        if let EngineEvent::Ask { reply, .. } = next_event(&mut s.events).await {
            break reply;
        }
    };
    (s, reply)
}

async fn drain_started(s: &mut Session, window: Duration) -> Vec<Vec<u64>> {
    let mut started = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, s.events.recv()).await {
        match ev {
            EngineEvent::TurnStarted { tags } => started.push(tags),
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            _ => {}
        }
    }
    started
}

#[hotl_test_macros::test]
async fn a_tagged_structured_prompt_reports_its_tag_at_turn_start() {
    let mut s = session(Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("{}"),
    ])));
    s.handle
        .prompt_structured_answering(7, "again".into(), SyntheticReason::RetryFeedback, None)
        .await;
    let tags = loop {
        if let EngineEvent::TurnStarted { tags } = next_event(&mut s.events).await {
            break tags;
        }
    };
    assert_eq!(tags, vec![7]);
}

#[hotl_test_macros::test]
async fn a_tagged_structured_prompt_sent_after_a_cancel_still_runs() {
    let (mut s, ask) = parked_at_an_ask(4).await;
    let cmd = s.handle.commands().upgrade().expect("actor alive");
    let (go, ready) = oneshot::channel::<()>();
    let later = Arc::clone(&s.handle);
    let sender = tokio::spawn(async move {
        let _ = ready.await;
        later
            .prompt_structured_answering(
                8,
                "again".into(),
                SyntheticReason::RetryFeedback,
                Some(Arc::new(json!({"type": "object"}))),
            )
            .await;
    });
    tokio::task::yield_now().await;
    while cmd.try_send(SessionCmd::Continue).is_ok() {}
    let _ = go.send(());
    let dropped = s.handle.drop_queued();
    sender.await.expect("sender");
    assert_eq!(dropped.await.expect("reply"), Vec::<u64>::new());
    let _ = ask.send(AskReply::Allow);
    let started = drain_started(&mut s, Duration::from_millis(1500)).await;
    assert!(
        started.contains(&vec![8]),
        "the structured prompt sent after the cancel never ran: {started:?}"
    );
}

#[hotl_test_macros::test]
async fn a_queued_tagged_structured_prompt_is_dropped_by_drop_queued() {
    let (mut s, _ask) = parked_at_an_ask(4).await;
    s.handle
        .prompt_structured_answering(9, "again".into(), SyntheticReason::RetryFeedback, None)
        .await;
    loop {
        if let EngineEvent::PromptQueued = next_event(&mut s.events).await {
            break;
        }
    }
    let dropped = s.handle.drop_queued().await.expect("reply");
    assert!(dropped.contains(&9), "dropped: {dropped:?}");
}
