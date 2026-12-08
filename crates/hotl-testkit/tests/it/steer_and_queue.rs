use hotl_engine::Outcome;
use hotl_provider::ScriptedProvider;
use hotl_testkit::Harness;
use hotl_types::{Item, SyntheticReason};
use serde_json::json;

use crate::engine_support::{cfg, is_steer};

#[hotl_test_macros::test]
async fn steer_mid_turn_reaches_next_sample() {
    // Turn 1 runs a (slow-ish) bash; the harness steers when ToolStart
    // appears; sample 2 must include the steer in its request items.
    let mut h = Harness::new(
        vec![
            ScriptedProvider::tool_call("t1", "bash", json!({"command": "sleep 0.2; echo done"})),
            ScriptedProvider::text_reply("Done, and noted your steer."),
        ],
        cfg(),
    );
    h.steer_on_tool_start = Some("also check the README".into());
    let outcome = h.prompt_and_wait("run the thing").await;
    assert!(matches!(outcome, Outcome::Done { .. }));

    // The steer is durably recorded with provenance…
    let steer_items: Vec<_> = h
        .items()
        .into_iter()
        .filter(|i| {
            matches!(
                i,
                Item::User {
                    synthetic: Some(SyntheticReason::Steer),
                    ..
                }
            )
        })
        .collect();
    assert_eq!(steer_items.len(), 1);

    // …and the sample that actually ran next contained it (rebase row of
    // the conflict table: woven into the next sample, not the current).
    //
    // Three requests, not two: the steer lands exactly at the boundary
    // where the turn optimistically dispatched the next sample, so the
    // refreshed leaf is the steer's and the speculation is refused. That
    // costs one cancelled request and nothing else (commit-protocol.md
    // §Causal groups: "one cancelled request … with no other
    // consequence") — the last request is the sequential rebuild.
    let requests = h.provider.requests();
    assert_eq!(
        requests.len(),
        3,
        "sample 1, the mispredicted optimistic dispatch, and the rebuild"
    );
    assert!(
        !requests[0].items.iter().any(is_steer),
        "steer must not appear in the sample that was already running"
    );
    assert!(
        !requests[1].items.iter().any(is_steer),
        "the speculative request was built before the steer landed"
    );
    assert!(
        requests[2].items.iter().any(is_steer),
        "steer must be woven into the sample that actually ran"
    );
}

#[hotl_test_macros::test]
async fn queued_prompt_promotes_after_turn() {
    let mut h = Harness::new(
        vec![
            ScriptedProvider::tool_call("t1", "bash", json!({"command": "sleep 0.2"})),
            ScriptedProvider::text_reply("first done"),
            ScriptedProvider::text_reply("second done"),
        ],
        cfg(),
    );
    h.handle.prompt("first".into()).await;
    // Queue a second prompt immediately (turn is running).
    h.handle.prompt("second".into()).await;
    let first = h.wait_for_outcome().await;
    assert_eq!(
        first,
        Outcome::Done {
            text: "first done".into()
        }
    );
    let second = h.wait_for_outcome().await;
    assert_eq!(
        second,
        Outcome::Done {
            text: "second done".into()
        }
    );
    assert!(h.seen.iter().any(|e| e == "PromptQueued"));
}
