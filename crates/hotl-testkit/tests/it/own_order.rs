use std::sync::Arc;
use std::time::Duration;

use hotl_engine::{
    spawn_session, AskReply, EngineConfig, EngineEvent, Outcome, SessionCmd, SessionHandle,
};
#[cfg(unix)]
use hotl_provider::SamplingRequest;
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
#[cfg(unix)]
use hotl_testkit::Harness;
use hotl_testkit::{next_event, session_deps};
#[cfg(unix)]
use hotl_types::{Item, SyntheticReason};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

const ROUNDS: usize = 200;
const LIMIT: Duration = Duration::from_secs(5);

#[cfg(unix)]
fn last_user_is_the_job_notice(req: &SamplingRequest) -> bool {
    req.items.iter().rev().find_map(|item| match &**item {
        Item::User { synthetic, .. } => Some(*synthetic == Some(SyntheticReason::BackgroundJob)),
        _ => None,
    }) == Some(true)
}

#[cfg(unix)]
#[hotl_test_macros::test]
async fn a_finished_job_is_answered_with_three_workers() {
    for round in 0..ROUNDS {
        let mut h = Harness::new(
            vec![
                ScriptedProvider::tool_call(
                    "t1",
                    "bash",
                    json!({"command": "sleep 0.05; exit 0", "background": true}),
                ),
                ScriptedProvider::text_reply("started it"),
                ScriptedProvider::text_reply("it finished"),
            ],
            EngineConfig::default(),
        );
        h.prompt_and_wait("run it").await;
        let answered = tokio::time::timeout(LIMIT, async {
            loop {
                while let Ok(event) = h.handle.events.try_recv() {
                    if let EngineEvent::Ask { reply, .. } = event {
                        let _ = reply.send(AskReply::Allow);
                    }
                }
                if h.provider
                    .requests()
                    .iter()
                    .any(last_user_is_the_job_notice)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await;
        assert!(
            answered.is_ok(),
            "round {round}: the model was never asked about the finished job; items: {:?}",
            h.items()
        );
    }
}

struct Session {
    handle: Arc<SessionHandle>,
    events: mpsc::Receiver<EngineEvent>,
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

fn session(provider: Arc<dyn hotl_provider::Provider>) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = EngineConfig::default();
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0).expect("log");
    let mut deps = session_deps(provider, log);
    deps.system = "sys".into();
    deps.config = config;
    let mut handle = spawn_session(deps);
    let events = std::mem::replace(&mut handle.events, mpsc::channel(1).1);
    Session {
        handle: Arc::new(handle),
        events,
        dir,
    }
}

async fn event_within(s: &mut Session, round: usize, waiting_for: &str) -> EngineEvent {
    tokio::time::timeout(LIMIT, next_event(&mut s.events))
        .await
        .unwrap_or_else(|_| {
            panic!("round {round}: no event within 5 s while waiting for {waiting_for}")
        })
}

#[hotl_test_macros::test]
async fn an_esc_ends_the_turn_before_the_next_prompt_starts() {
    for round in 0..ROUNDS {
        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::hang_after(ScriptedProvider::partial_text("half")),
            ScriptedProvider::text_reply("second"),
        ]));
        let mut s = session(provider);
        s.handle.prompt("one".into()).await;
        loop {
            if let EngineEvent::TextDelta(_) = event_within(&mut s, round, "the first sample").await
            {
                break;
            }
        }
        s.handle.interrupt();
        s.handle.prompt("two".into()).await;
        let mut order = Vec::new();
        loop {
            match event_within(&mut s, round, "the second turn").await {
                EngineEvent::TurnDone { outcome, .. } => {
                    order.push(format!("TurnDone({outcome:?})"));
                    if order.len() > 1 {
                        break;
                    }
                }
                EngineEvent::TurnStarted { .. } => {
                    order.push("TurnStarted".to_string());
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(
            order,
            vec![
                format!("TurnDone({:?})", Outcome::Cancelled),
                "TurnStarted".to_string()
            ],
            "round {round}"
        );
    }
}

async fn parked_at_an_ask(round: usize) -> (Session, oneshot::Sender<AskReply>) {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "true"})),
        ScriptedProvider::text_reply("reply 1"),
        ScriptedProvider::text_reply("reply 2"),
        ScriptedProvider::text_reply("reply 3"),
    ]));
    let mut s = session(provider);
    s.handle
        .prompt_answering(1, "p1".into(), Vec::new())
        .await
        .expect("the session is running");
    let reply = loop {
        if let EngineEvent::Ask { reply, .. } = event_within(&mut s, round, "the ask").await {
            break reply;
        }
    };
    (s, reply)
}

#[hotl_test_macros::test]
async fn drop_queued_with_a_full_mailbox_drops_only_prompts_sent_before_it() {
    for round in 0..ROUNDS {
        let (mut s, ask) = parked_at_an_ask(round).await;
        s.handle
            .prompt_answering(2, "p2".into(), Vec::new())
            .await
            .expect("the session is running");
        loop {
            if let EngineEvent::PromptQueued = event_within(&mut s, round, "p2 to queue").await {
                break;
            }
        }
        let cmd = s.handle.commands().upgrade().expect("actor alive");
        while cmd.try_send(SessionCmd::Continue).is_ok() {}
        let dropped = s.handle.drop_queued();
        s.handle
            .prompt_answering(3, "p3".into(), Vec::new())
            .await
            .expect("the session is running");
        let dropped = tokio::time::timeout(LIMIT, dropped)
            .await
            .unwrap_or_else(|_| panic!("round {round}: drop_queued never answered"))
            .expect("reply");
        assert_eq!(dropped, vec![2], "round {round}");
        let _ = ask.send(AskReply::Allow);
        let mut started = Vec::new();
        loop {
            match event_within(&mut s, round, "p3 to start").await {
                EngineEvent::TurnStarted { tags } => {
                    let last = tags == vec![3];
                    started.push(tags);
                    if last {
                        break;
                    }
                }
                EngineEvent::Ask { reply, .. } => {
                    let _ = reply.send(AskReply::Allow);
                }
                _ => {}
            }
        }
        assert_eq!(started, vec![vec![3]], "round {round}");
    }
}
