use std::sync::Arc;

use hotl_engine::Outcome;
use hotl_provider::ScriptedProvider;
use hotl_testkit::Harness;
use hotl_types::Item;
use serde_json::json;

use crate::engine_support::cfg;

#[hotl_test_macros::test]
async fn pre_tool_hook_blocks_a_call() {
    use hotl_engine::hooks::{InProcessHooks, PreToolDecision};
    let hooks = Arc::new(InProcessHooks::new().on_pre_tool(|name, input| {
        if name == "bash" && input.get("command").and_then(|c| c.as_str()) == Some("danger") {
            PreToolDecision::Deny {
                message: "policy: no danger".into(),
            }
        } else {
            PreToolDecision::Continue
        }
    }));
    let mut h = Harness::with_hooks(
        vec![
            ScriptedProvider::tool_call("t1", "bash", json!({"command": "danger"})),
            ScriptedProvider::text_reply("understood, blocked"),
        ],
        cfg(),
        hooks,
    );
    let outcome = h.prompt_and_wait("do the dangerous thing").await;
    assert!(matches!(outcome, Outcome::Done { .. }));
    // The blocked call became an error tool result carrying the hook message.
    let blocked = h.items().into_iter().any(|i| matches!(
        i, Item::ToolResults { results } if results.iter().any(|r| r.is_error && r.content.contains("policy: no danger"))
    ));
    assert!(
        blocked,
        "the hook's denial reached the model as a tool result"
    );
}

#[hotl_test_macros::test]
async fn post_tool_hook_annotates_a_result() {
    use hotl_engine::hooks::InProcessHooks;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f.txt");
    std::fs::write(&file, "secret content").unwrap();
    let hooks =
        Arc::new(InProcessHooks::new().on_post_tool(|name, _result| {
            (name == "read").then(|| "[redacted by hook]".to_string())
        }));
    let mut h = Harness::with_hooks(
        vec![
            ScriptedProvider::tool_call("t1", "read", json!({"path": file.to_str().unwrap()})),
            ScriptedProvider::text_reply("read the redacted file"),
        ],
        cfg(),
        hooks,
    );
    h.prompt_and_wait("read it").await;
    let redacted = h.items().into_iter().any(|i| matches!(
        i, Item::ToolResults { results } if results.iter().any(|r| r.content.contains("[redacted by hook]"))
    ));
    assert!(
        redacted,
        "the post-tool hook replaced the result the model saw"
    );
    // The real content never reached the transcript.
    assert!(!h.transcript().contains("secret content"));
}
