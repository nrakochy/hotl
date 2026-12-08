use hotl_engine::{EngineConfig, Outcome};
use hotl_provider::{ProviderError, ScriptedProvider};
use hotl_testkit::Harness;
use hotl_types::{Item, SyntheticReason};
use serde_json::json;

use crate::engine_support::{compacting_session, tool_call_reporting};

#[hotl_test_macros::test]
async fn compaction_folds_history_and_continues() {
    // The plan folds the big early history and keeps the small recent
    // exchange verbatim — see `compacting_session` for the arithmetic.
    let h = compacting_session().await;
    assert!(
        h.seen.iter().any(|e| e == "Compacted(false)"),
        "events: {:?}",
        h.seen
    );

    // The log records the compaction; the projection was re-pointed.
    assert!(h.kinds().iter().any(|k| k == "compaction"));
    let requests = h.provider.requests();
    assert_eq!(requests.len(), 4);
    // Request 3 is the summarize call (its own tiny conversation)…
    assert!(requests[2].system.contains("compress"));
    // …and the continuation request opens with the digest, tail verbatim.
    let continuation = &requests[3];
    assert!(matches!(
        &*continuation.items[0],
        Item::User { synthetic: Some(SyntheticReason::CompactionSummary), text, .. }
            if text.contains("GOAL: digest of earlier work")
    ));
    let flat = format!("{:?}", continuation.items);
    assert!(
        !flat.contains(&"A".repeat(64)),
        "folded history must not ride along"
    );
    assert!(flat.contains(&"B".repeat(64)), "the tail stays verbatim");
}

#[hotl_test_macros::test]
async fn compaction_floor_survives_summarize_failure() {
    let scripts = vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo start"})),
        tool_call_reporting("t2", "bash", json!({"command": "echo more"}), 900),
        // Both summarize attempts fail: the floor placeholder applies.
        vec![Err(ProviderError::Transport("summarizer down".into()))],
        vec![Err(ProviderError::Transport(
            "summarizer still down".into(),
        ))],
        ScriptedProvider::text_reply("continued on the floor"),
    ];
    let mut h = Harness::new(
        scripts,
        EngineConfig {
            context_window: 1000,
            max_turns: 10,
            ..Default::default()
        },
    );
    // ~1500 estimated tokens of tool results pushes past the 800 trigger.
    let outcome = h.prompt_and_wait(&"x".repeat(1200)).await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "continued on the floor".into()
        }
    );
    assert!(
        h.seen.iter().any(|e| e == "Compacted(true)"),
        "events: {:?}",
        h.seen
    );
    let degraded = h.entries().iter().any(|e| {
        matches!(
            &e.payload,
            hotl_types::EntryPayload::Compaction { degraded: true, .. }
        )
    });
    assert!(degraded, "the compaction entry records the floor");
}

#[hotl_test_macros::test]
async fn reset_mode_compaction_drops_the_verbatim_tail() {
    // Same overflow setup as the in-place test, but compaction_reset=true:
    // the continuation request carries the digest and NO verbatim tail.
    let cfg = EngineConfig {
        context_window: 1000,
        max_turns: 10,
        compaction_reset: true,
        ..Default::default()
    };
    let scripts = vec![
        ScriptedProvider::tool_call(
            "t1",
            "bash",
            json!({"command": format!("echo {}", "A".repeat(1100))}),
        ),
        tool_call_reporting(
            "t2",
            "bash",
            json!({"command": format!("echo {}", "B".repeat(200))}),
            750,
        ),
        ScriptedProvider::text_reply("GOAL: digest"),
        ScriptedProvider::text_reply("done after reset compaction"),
    ];
    let mut h = Harness::new(scripts, cfg);
    let outcome = h.prompt_and_wait("do the thing").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done after reset compaction".into()
        }
    );
    assert!(h.seen.iter().any(|e| e.starts_with("Compacted")));
    let continuation = h.provider.last_request().unwrap();
    // The digest is present…
    assert!(continuation.items.iter().any(|i| matches!(
        &**i,
        Item::User {
            synthetic: Some(SyntheticReason::CompactionSummary),
            ..
        }
    )));
    // …and no ToolResults / Assistant verbatim tail rode along (fresh slate).
    assert!(
        !continuation
            .items
            .iter()
            .any(|i| matches!(&**i, Item::ToolResults { .. } | Item::Assistant { .. })),
        "reset-mode continuation must not carry the verbatim tail: {:?}",
        continuation.items
    );
}
