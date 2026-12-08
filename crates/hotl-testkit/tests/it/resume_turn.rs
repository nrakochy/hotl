use hotl_engine::Outcome;
use hotl_provider::ScriptedProvider;
use hotl_testkit::Harness;
use hotl_types::Item;
use serde_json::json;

use crate::engine_support::cfg;

#[hotl_test_macros::test]
async fn resume_continues_an_interrupted_turn() {
    // A projection ending in a user turn the model never answered (the
    // process died mid-turn). continue_turn re-samples and completes it
    // without a fresh prompt (#8).
    let seeded = vec![Item::User {
        text: "half-finished request".into(),
        synthetic: None,
        images: Vec::new(),
    }];
    let mut h = Harness::with_items(
        vec![ScriptedProvider::text_reply(
            "finished the interrupted turn",
        )],
        cfg(),
        seeded,
    );
    assert!(hotl_engine::needs_continuation(&h.items()) || h.items().is_empty());
    h.handle.continue_turn().await;
    let outcome = h.wait_for_outcome().await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "finished the interrupted turn".into()
        }
    );
    // No new user item was appended — the request the model saw is the
    // seeded one, not a duplicate.
    let user_turns = h.provider.requests()[0]
        .items
        .iter()
        .filter(|i| {
            matches!(
                &***i,
                Item::User {
                    synthetic: None,
                    ..
                }
            )
        })
        .count();
    assert_eq!(user_turns, 1, "continue must not append a second user item");
}

#[hotl_test_macros::test]
async fn continue_is_a_noop_on_a_complete_projection() {
    // Last item is an assistant reply → nothing to continue.
    let done = vec![
        Item::User {
            text: "q".into(),
            synthetic: None,
            images: Vec::new(),
        },
        Item::Assistant {
            blocks: vec![json!({"type":"text","text":"a"})],
            model: None,
        },
    ];
    assert!(!hotl_engine::needs_continuation(&done));
}
