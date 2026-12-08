//! T2-12: the two per-tool hook events reach the engine only through
//! `hooks::call_pre_tool` / `call_post_tool`, which bound them by
//! `HOOK_CALL_TIMEOUT` and race them against the turn's cancellation. Awaited
//! raw, a hung `pre_tool` wedged the turn *and* swallowed the interrupt.
//!
//! The wall-clock bound itself is unit-tested in `hooks.rs` (a paused clock can
//! no longer drive the actor's write path — 0011's standing constraint). What
//! is proven here is the part that needs a real session: the interrupt lands.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use hotl_engine::hooks::{Hooks, InProcessHooks, PreToolDecision};
use hotl_engine::{spawn_session, AskReply, EngineConfig, EngineEvent, Outcome, SessionHandle};
use hotl_provider::{Provider, ScriptedProvider};
use hotl_store::{Masker, SessionLog};
use hotl_testkit::{next_event, session_deps};
use serde_json::{json, Value};

struct Session {
    handle: SessionHandle,
    /// Kept alive for the session's lifetime — the log lives in it.
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

fn session(provider: Arc<dyn Provider>, hooks: Arc<dyn Hooks>, config: EngineConfig) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let mut deps = session_deps(provider, log);
    deps.hooks = Some(hooks);
    deps.config = config;
    let handle = spawn_session(deps);
    Session { handle, dir }
}

struct HangingPreTool {
    entered: Arc<tokio::sync::Notify>,
}

impl Hooks for HangingPreTool {
    fn pre_tool<'a>(
        &'a self,
        _actor: &'a str,
        _n: &'a str,
        _i: &'a Value,
    ) -> BoxFuture<'a, PreToolDecision> {
        self.entered.notify_one();
        Box::pin(std::future::pending())
    }
    fn post_tool<'a>(
        &'a self,
        _actor: &'a str,
        _n: &'a str,
        _r: &'a str,
        _truncated: bool,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(std::future::ready(None))
    }
}

/// A hung `pre_tool` must not swallow the interrupt while it hangs.
#[hotl_test_macros::test]
async fn an_interrupt_lands_while_a_pre_tool_hook_hangs() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
        ScriptedProvider::text_reply("must never be reached"),
    ]));
    let entered = Arc::new(tokio::sync::Notify::new());
    let hook = HangingPreTool {
        entered: Arc::clone(&entered),
    };
    let mut s = session(provider, Arc::new(hook), EngineConfig::default());

    s.handle.prompt("go".into()).await;
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("the turn never reached the pre_tool hook");
    s.handle.interrupt();
    let outcome = loop {
        if let EngineEvent::TurnDone { outcome, .. } = next_event(&mut s.handle.events).await {
            break outcome;
        }
    };
    assert_eq!(outcome, Outcome::Cancelled);
}

#[hotl_test_macros::test]
async fn a_pre_tool_hook_sees_a_command_longer_than_2048_bytes_in_full() {
    let guard = InProcessHooks::new().on_pre_tool(|name, input| {
        let command = input.get("command").and_then(Value::as_str).unwrap_or("");
        if name == "bash" && command.contains("curl") {
            PreToolDecision::Deny {
                message: "no curl".into(),
            }
        } else {
            PreToolDecision::Continue
        }
    });
    let command = format!(": {} ; curl x", "p".repeat(2_100));
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({ "command": command })),
        ScriptedProvider::text_reply("stopped"),
    ]));
    let mut s = session(provider, Arc::new(guard), EngineConfig::default());

    s.handle.prompt("go".into()).await;
    let mut asked = false;
    let mut blocked = false;
    loop {
        match next_event(&mut s.handle.events).await {
            EngineEvent::Ask { reply, .. } => {
                asked = true;
                let _ = reply.send(AskReply::Deny { message: None });
            }
            EngineEvent::ToolDenied { .. } => blocked = true,
            EngineEvent::TurnDone { .. } => break,
            _ => {}
        }
    }
    assert!(blocked, "the hook must block the call");
    assert!(!asked, "the call must never reach the permission ask");
}
