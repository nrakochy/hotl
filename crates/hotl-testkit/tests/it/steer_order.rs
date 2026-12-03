//! T3-3: a steer that arrives while the model is *streaming* used to pass the
//! `awaiting_tool_results` check and be appended immediately, ahead of the
//! assistant item for the sample already in flight. The durable projection then
//! read `[…, steer, assistant]` — the reply appearing to answer a steer it never
//! saw, and a prefix-cache break on every later request. `pair_tool_results`
//! repairs only the tool-result case, so this survived a resume.

use std::sync::Arc;

use hotl_engine::{
    spawn_session, AckMode, EngineConfig, EngineEvent, Outcome, SessionDeps, SessionHandle,
};
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_testkit::gate::{Gate, GatedProvider};
use hotl_testkit::{items, next_event, run_to_done, session_deps, WAIT_LIMIT};
use hotl_types::{Item, SyntheticReason};

struct Session {
    handle: SessionHandle,
    log_path: std::path::PathBuf,
    gate: Gate,
    _dir: tempfile::TempDir,
}

fn session(replies: &[&str]) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = SessionLog::create(
        dir.path(),
        &EngineConfig::default().model,
        None,
        Masker::empty(),
        0,
    )
    .expect("session log");
    let log_path = log.path().to_path_buf();
    let gated = GatedProvider::before_completed(Arc::new(ScriptedProvider::new(
        replies
            .iter()
            .map(|r| ScriptedProvider::text_reply(r))
            .collect(),
    )));
    let gate = gated.gate();
    let handle = spawn_session(SessionDeps {
        config: EngineConfig {
            ack_mode: AckMode::Sync,
            ..EngineConfig::default()
        },
        ..session_deps(Arc::new(gated), log)
    });
    Session {
        handle,
        log_path,
        gate,
        _dir: dir,
    }
}

async fn steer_inside_the_sample(s: &Session, text: &str) {
    s.handle.prompt("go".into()).await;
    s.gate.entered().await;
    s.handle.steer(text.into()).await;
    tokio::time::timeout(WAIT_LIMIT, s.handle.jobs())
        .await
        .expect("the session stopped answering commands");
    s.gate.release();
}

#[tokio::test]
async fn a_mid_stream_steer_commits_after_the_reply_it_did_not_see() {
    let mut s = session(&["the reply"]);
    steer_inside_the_sample(&s, "actually, do it differently").await;
    let (outcome, _) = run_to_done(&mut s.handle.events).await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "the reply".into()
        }
    );

    let items = items(&s.log_path);
    let assistant = items
        .iter()
        .position(|i| matches!(i, Item::Assistant { .. }))
        .expect("assistant");
    let steer = items
        .iter()
        .position(|i| {
            matches!(
                i,
                Item::User {
                    synthetic: Some(SyntheticReason::Steer),
                    ..
                }
            )
        })
        .expect("steer");
    assert!(
        steer > assistant,
        "a steer must never precede the reply that could not have seen it; got {items:?}"
    );
}

#[tokio::test]
async fn a_steer_sent_during_the_final_reply_is_answered_not_stranded() {
    let mut s = session(&["the reply", "answered the steer"]);
    steer_inside_the_sample(&s, "and also give me a status update").await;
    let mut texts = Vec::new();
    while texts.len() < 2 {
        if let EngineEvent::TurnDone {
            outcome: Outcome::Done { text },
            ..
        } = next_event(&mut s.handle.events).await
        {
            texts.push(text);
        }
    }
    assert!(
        texts.iter().any(|t| t == "answered the steer"),
        "the steer landed in the log and nothing answered it; turns: {texts:?}"
    );
}
