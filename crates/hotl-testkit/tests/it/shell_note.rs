use std::sync::Arc;

use hotl_engine::{spawn_session, AckMode, EngineConfig, EngineEvent, Outcome, SessionHandle};
use hotl_provider::{ProviderError, ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_testkit::gate::{Gate, GatedProvider};
use hotl_testkit::{items, next_event, run_to_done, session_deps, WAIT_LIMIT};
use hotl_types::{Item, StopReason, SyntheticReason};
use serde_json::json;

type Script = Vec<Result<StreamEvent, ProviderError>>;

struct Session {
    handle: SessionHandle,
    log_path: std::path::PathBuf,
    provider: Arc<ScriptedProvider>,
    gate: Gate,
    _dir: tempfile::TempDir,
}

fn session(scripts: Vec<Script>, ack_mode: AckMode) -> Session {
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
    let provider = Arc::new(ScriptedProvider::new(scripts));
    let gated = GatedProvider::new(provider.clone(), |event| {
        matches!(
            event,
            StreamEvent::Completed {
                stop: StopReason::EndTurn,
                ..
            }
        )
    });
    let gate = gated.gate();
    let mut deps = session_deps(Arc::new(gated), log);
    deps.config = EngineConfig {
        ack_mode,
        ..EngineConfig::default()
    };
    let handle = spawn_session(deps);
    Session {
        handle,
        log_path,
        provider,
        gate,
        _dir: dir,
    }
}

async fn commands_handled(s: &Session) {
    tokio::time::timeout(WAIT_LIMIT, s.handle.jobs())
        .await
        .expect("the session stopped answering commands");
}

fn is_note(item: &Item) -> bool {
    matches!(
        item,
        Item::User {
            synthetic: Some(SyntheticReason::ShellCommand),
            ..
        }
    )
}

fn is_prompt(item: &Item, prompt: &str) -> bool {
    matches!(item, Item::User { text, synthetic: None, .. } if text == prompt)
}

fn is_steer(item: &Item) -> bool {
    matches!(
        item,
        Item::User {
            synthetic: Some(SyntheticReason::Steer),
            ..
        }
    )
}

fn request_has(s: &Session, n: usize, pick: impl Fn(&Item) -> bool) -> bool {
    s.provider.requests()[n].items.iter().any(|i| pick(i))
}

#[hotl_test_macros::test]
async fn an_idle_shell_note_is_logged_and_starts_no_turn() {
    let mut s = session(
        vec![ScriptedProvider::text_reply("the reply")],
        AckMode::default(),
    );
    s.gate.release();
    s.handle
        .shell_note("git status", "clean", Some(0), None)
        .await;
    s.handle.prompt("next".into()).await;
    run_to_done(&mut s.handle.events).await;
    assert_eq!(s.provider.request_count(), 1);
    assert!(
        request_has(&s, 0, |i| is_prompt(i, "next")),
        "the only sample is the prompt's own"
    );
    let items = items(&s.log_path);
    let note = items.iter().find(|i| is_note(i)).expect("note logged");
    let Item::User { text, .. } = note else {
        unreachable!()
    };
    assert!(text.contains("$ git status"), "{text}");
    assert!(text.contains("clean"), "{text}");
}

#[hotl_test_macros::test]
async fn a_shell_note_mid_reply_lands_after_it_and_earns_no_continuation() {
    let mut s = session(
        vec![
            ScriptedProvider::text_reply("the reply"),
            ScriptedProvider::text_reply("next answer"),
        ],
        AckMode::Sync,
    );
    s.handle.prompt("go".into()).await;
    s.gate.entered().await;
    s.handle.shell_note("ls", "a b", Some(0), None).await;
    commands_handled(&s).await;
    s.gate.release();
    let (outcome, _) = run_to_done(&mut s.handle.events).await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "the reply".into()
        }
    );
    s.handle.prompt("next".into()).await;
    run_to_done(&mut s.handle.events).await;
    assert_eq!(s.provider.request_count(), 2);
    assert!(
        request_has(&s, 1, |i| is_prompt(i, "next")),
        "the second sample answers the next prompt, not the note"
    );
    let items = items(&s.log_path);
    let assistant = items
        .iter()
        .position(|i| matches!(i, Item::Assistant { .. }))
        .expect("assistant");
    let note = items.iter().position(is_note).expect("note");
    assert!(note > assistant, "{items:?}");
}

#[hotl_test_macros::test]
async fn the_next_prompt_carries_the_note() {
    let mut s = session(
        vec![ScriptedProvider::text_reply("the reply")],
        AckMode::default(),
    );
    s.gate.release();
    s.handle
        .shell_note("cargo test", "FAILED one", Some(101), None)
        .await;
    s.handle.prompt("what failed?".into()).await;
    run_to_done(&mut s.handle.events).await;
    let requests = s.provider.requests();
    let items = &requests[0].items;
    let note = items
        .iter()
        .position(|i| is_note(i))
        .expect("note in request");
    let prompt = items
        .iter()
        .position(|i| is_prompt(i, "what failed?"))
        .expect("prompt in request");
    assert!(note < prompt);
}

#[hotl_test_macros::test]
async fn a_shell_note_behind_an_answered_steer_starts_no_extra_turn() {
    let mut s = session(
        vec![
            ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
            ScriptedProvider::text_reply("the reply"),
            ScriptedProvider::text_reply("after"),
        ],
        AckMode::Sync,
    );
    s.handle.prompt("go".into()).await;
    let reply = loop {
        if let EngineEvent::Ask { reply, .. } = next_event(&mut s.handle.events).await {
            break reply;
        }
    };
    s.handle.steer("also check X".into()).await;
    let _ = reply.send(hotl_engine::AskReply::Allow);
    s.gate.entered().await;
    assert!(
        request_has(&s, 1, is_steer),
        "the second sample answers the steer"
    );
    s.handle.shell_note("ls", "a b", Some(0), None).await;
    commands_handled(&s).await;
    s.gate.release();
    run_to_done(&mut s.handle.events).await;
    s.handle.prompt("next".into()).await;
    let (outcome, _) = run_to_done(&mut s.handle.events).await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "after".into()
        }
    );
    assert_eq!(s.provider.request_count(), 3);
    assert!(request_has(&s, 2, |i| is_prompt(i, "next")));
    let items = items(&s.log_path);
    let next = items
        .iter()
        .position(|i| is_prompt(i, "next"))
        .expect("next prompt");
    assert!(is_note(&items[next - 1]), "{items:?}");
}
