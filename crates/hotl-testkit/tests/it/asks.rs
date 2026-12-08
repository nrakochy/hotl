use hotl_engine::{AskReply, Outcome};
use hotl_provider::ScriptedProvider;
use hotl_testkit::Harness;
use hotl_types::Item;
use serde_json::json;

use crate::engine_support::cfg;

#[hotl_test_macros::test]
async fn denied_ask_feeds_error_back() {
    let mut h = Harness::new(
        vec![
            ScriptedProvider::tool_call("t1", "bash", json!({"command": "rm -rf /"})),
            ScriptedProvider::text_reply("Understood."),
        ],
        cfg(),
    );
    h.ask_reply = AskReply::Deny { message: None };
    let outcome = h.prompt_and_wait("clean up").await;
    assert!(matches!(outcome, Outcome::Done { .. }));
    let items = h.items();
    let Item::ToolResults { results } = &items[2] else {
        panic!("expected results")
    };
    assert!(results[0].is_error && results[0].content.contains("declined"));
    assert!(h.seen.iter().any(|e| e.starts_with("Ask(")));
}

#[hotl_test_macros::test]
async fn deny_with_message_reaches_the_model() {
    // A denial that carries a reason surfaces as the tool-result feedback
    // (a steer fused with a "no").
    let mut h = Harness::new(
        vec![
            ScriptedProvider::tool_call("t1", "write", json!({"path": "a.md", "content": "x"})),
            ScriptedProvider::text_reply("understood, using notes.md"),
        ],
        cfg(),
    );
    h.ask_reply = AskReply::Deny {
        message: Some("wrong file — use notes.md".into()),
    };
    let outcome = h.prompt_and_wait("write it").await;
    assert!(matches!(outcome, Outcome::Done { .. }));
    let items = h.items();
    let Item::ToolResults { results } = &items[2] else {
        panic!("expected results")
    };
    assert!(results[0].is_error);
    assert!(
        results[0]
            .content
            .contains("declined this tool call: wrong file — use notes.md"),
        "the denial reason must reach the model: {}",
        results[0].content
    );
}
