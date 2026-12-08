use hotl_engine::{EngineConfig, Outcome};
use hotl_provider::ScriptedProvider;
use hotl_testkit::{Harness, TrajectoryMatch};
use serde_json::json;

use crate::engine_support::cfg;

#[hotl_test_macros::test]
async fn golden_tool_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hello.txt");
    std::fs::write(&file, "hello from disk\n").unwrap();
    let mut h = Harness::new(
        vec![
            ScriptedProvider::tool_call("t1", "read", json!({"path": file.to_str().unwrap()})),
            ScriptedProvider::text_reply("The file says hello."),
        ],
        cfg(),
    );
    let outcome = h.prompt_and_wait("what does hello.txt say?").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "The file says hello.".into()
        }
    );
    // The fixture is an absolute tempdir path, i.e. outside the working
    // directory, so the read is a protected ask before it runs. The
    // pending_ask/ask_resolved pair is part of the golden: it pins that an
    // out-of-tree read is gated and that the gate is journalled.
    assert_eq!(
        h.kinds(),
        [
            "header",
            "item",
            "item",
            "usage",
            "pending_ask",
            "ask_resolved",
            "item",
            "item",
            "usage"
        ]
    );
    // Golden: the normalized transcript is stable across runs.
    let t1 = h.transcript();
    assert!(t1.contains("hello from disk"));
    assert!(t1.contains("tool_use"));
}

#[hotl_test_macros::test]
async fn transcript_normalization_is_deterministic() {
    let make = || async {
        let mut h = Harness::new(vec![ScriptedProvider::text_reply("stable")], cfg());
        h.prompt_and_wait("say something stable").await;
        h.transcript()
    };
    let (a, b) = (make().await, make().await);
    assert_eq!(
        a, b,
        "normalized transcripts must be byte-identical across runs"
    );
}

async fn harness_read_then_write() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("x.txt");
    std::fs::write(&f, "content").unwrap();
    let mut h = Harness::new(
        vec![
            ScriptedProvider::tool_call("t1", "read", json!({"path": f.to_str().unwrap()})),
            ScriptedProvider::tool_call(
                "t2",
                "write",
                json!({"path": f.to_str().unwrap(), "content": "new"}),
            ),
            ScriptedProvider::text_reply("did both"),
        ],
        EngineConfig {
            max_turns: 6,
            ..Default::default()
        },
    );
    h.keep_dir(dir);
    h.prompt_and_wait("read then write").await;
    h
}

#[hotl_test_macros::test]
async fn trajectory_matches() {
    let h = harness_read_then_write().await;
    h.assert_trajectory(&["read", "write"], TrajectoryMatch::Exact);
    h.assert_trajectory(&["write", "read"], TrajectoryMatch::Unordered);
    h.assert_trajectory(&["write"], TrajectoryMatch::Subset);
    assert_eq!(h.tool_calls()[0].0, "read");
    assert_eq!(h.tool_calls()[1].1["content"], "new");
}

#[hotl_test_macros::test]
#[should_panic(expected = "trajectory")]
async fn trajectory_exact_rejects_wrong_order() {
    let h = harness_read_then_write().await;
    h.assert_trajectory(&["write", "read"], TrajectoryMatch::Exact);
}
