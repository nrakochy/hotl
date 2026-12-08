use hotl_engine::{AskReply, EngineConfig, EngineEvent, Outcome};
use hotl_provider::ScriptedProvider;
use hotl_testkit::Harness;
use hotl_types::Item;
use serde_json::json;

use crate::engine_support::cfg;

/// 0030 Task 7: an identical call repeated across batches whose results
/// keep changing is polling, not a doom loop — the turn runs to its
/// scripted end. The command reads a file it also appends to, so each
/// repeat's output genuinely differs. Absolute path: bash runs in the
/// test process's own cwd, and a bare `c` would litter the repo.
#[hotl_test_macros::test]
async fn polling_with_changing_results_is_not_a_doom_loop() {
    let dir = tempfile::tempdir().unwrap();
    let c = dir.path().join("c");
    let c = c.to_str().unwrap();
    let poll = format!("cat {c}; echo x >> {c}");
    let mut scripts = vec![ScriptedProvider::tool_call(
        "t0",
        "bash",
        json!({"command": format!("echo start > {c}")}),
    )];
    scripts.extend(
        (1..=4).map(|i| {
            ScriptedProvider::tool_call(&format!("t{i}"), "bash", json!({"command": poll}))
        }),
    );
    scripts.push(ScriptedProvider::text_reply("came up"));
    let mut h = Harness::new(
        scripts,
        EngineConfig {
            max_turns: 10,
            ..Default::default()
        },
    );
    let outcome = h.prompt_and_wait("wait for the service").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "came up".into()
        }
    );
}

#[hotl_test_macros::test]
async fn doom_loop_stops_on_deny() {
    let scripts: Vec<_> = (0..5)
        .map(|_| ScriptedProvider::tool_call("t", "read", json!({"path": "/same"})))
        .collect();
    let mut h = Harness::new(
        scripts,
        EngineConfig {
            max_turns: 10,
            ..Default::default()
        },
    );
    h.ask_reply = AskReply::Deny { message: None };
    let outcome = h.prompt_and_wait("go").await;
    assert!(
        matches!(outcome, Outcome::DoomLoop { .. }),
        "got {outcome:?}"
    );
    assert!(h.entries().iter().any(|e| matches!(
        &e.payload,
        hotl_types::EntryPayload::Cancelled { reason } if reason.contains("doom")
    )));
}

#[hotl_test_macros::test]
async fn tool_failure_budget_stops_turn() {
    // Distinct paths so the doom detector (identical sigs) stays quiet.
    let scripts: Vec<_> = (0..6)
        .map(|i| {
            ScriptedProvider::tool_call(
                &format!("t{i}"),
                "read",
                json!({"path": format!("/nope{i}")}),
            )
        })
        .collect();
    let mut h = Harness::new(
        scripts,
        EngineConfig {
            max_turns: 10,
            tool_failure_budget: 3,
            ..Default::default()
        },
    );
    let outcome = h.prompt_and_wait("read them all").await;
    assert_eq!(
        outcome,
        Outcome::ToolFailureBudget {
            tool: "read".into()
        }
    );
    // Exactly one last-chance hint, on the one-failure-left result — a
    // per-failure countdown was visible give-up pressure (0030 Task 5).
    let items = h.items();
    let hints: usize = items
        .iter()
        .map(|i| match i {
            Item::ToolResults { results } => results
                .iter()
                .filter(|r| r.content.contains("<system-hint>"))
                .count(),
            _ => 0,
        })
        .sum();
    assert_eq!(hints, 1, "one warning, one failure before the budget blows");
}

#[hotl_test_macros::test]
async fn max_turns_caps_runaway() {
    let scripts: Vec<_> = (0..10)
        .map(|i| {
            // Alternate two calls so neither doom (period ≤3 needs 3 repeats
            // of a block) nor the failure budget trips first… actually use
            // successful bash echoes: no failures, distinct args.
            ScriptedProvider::tool_call(
                &format!("t{i}"),
                "bash",
                json!({"command": format!("echo {i}")}),
            )
        })
        .collect();
    let mut h = Harness::new(
        scripts,
        EngineConfig {
            max_turns: 3,
            ..Default::default()
        },
    );
    let outcome = h.prompt_and_wait("loop").await;
    assert_eq!(outcome, Outcome::TurnLimit);
}

#[hotl_test_macros::test]
async fn negative_max_turns_never_caps() {
    // 30 tool steps — past the old hard-wired 25 — then a real answer.
    // A negative `max_turns` is the opt-in "run until the model is done"
    // posture, so the turn must reach `Done`, never `TurnLimit`.
    let mut scripts: Vec<_> = (0..30)
        .map(|i| {
            ScriptedProvider::tool_call(
                &format!("t{i}"),
                "bash",
                json!({"command": format!("echo {i}")}),
            )
        })
        .collect();
    scripts.push(ScriptedProvider::text_reply("finished"));
    let mut h = Harness::new(
        scripts,
        EngineConfig {
            max_turns: -1,
            ..Default::default()
        },
    );
    let outcome = h.prompt_and_wait("go as long as it takes").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "finished".into()
        }
    );
}

#[hotl_test_macros::test]
async fn interrupt_cancels_running_turn() {
    let mut h = Harness::new(
        vec![ScriptedProvider::tool_call(
            "t1",
            "bash",
            json!({"command": "sleep 30"}),
        )],
        cfg(),
    );
    h.handle.prompt("run forever".into()).await;
    // Wait until the tool starts, then interrupt out-of-band.
    loop {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), h.handle.events.recv())
            .await
            .expect("timeout")
            .expect("closed");
        h.seen.push(format!("{ev:?}"));
        match ev {
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::ToolStart { .. } => break,
            _ => {}
        }
    }
    h.handle.interrupt();
    let outcome = h.wait_for_outcome().await;
    assert_eq!(outcome, Outcome::Cancelled);
}
