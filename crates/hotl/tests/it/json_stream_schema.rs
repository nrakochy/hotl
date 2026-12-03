//! Pins the `-p --json` frame schema. Nothing pinned it before, which is
//! exactly how `"outcome": "Done { text: \"…\" }"` — a Rust `Debug` string —
//! survived inside a stream declared a Tier-1 contract (evaluation §5.7).
//! Every frame must be machine-parseable and version-stamped.
//!
//! The renderer module is pulled in by path at this binary's root
//! (`main.rs`), with `acp.rs`: `crates/hotl` is a binary crate with no lib
//! target, so `wire.rs` is deliberately self-contained (it depends on
//! `hotl-engine` and `serde_json`, nothing else in the crate).

use hotl_engine::{EngineEvent, LedgerSummary, Outcome, Phase, PhaseDeltaSummary};
use hotl_types::TokenUsage;
use serde_json::json;

use crate::wire;

#[test]
fn every_frame_is_tagged_and_versioned() {
    let events = [
        EngineEvent::TextDelta("hi".into()),
        EngineEvent::ThinkingDelta("mm".into()),
        EngineEvent::ToolStart {
            id: "t1".into(),
            name: "read".into(),
            summary: "read ./x".into(),
            input: serde_json::Value::Null,
        },
        EngineEvent::ToolDone {
            id: "t1".into(),
            name: "read".into(),
            ok: true,
            lines: 3,
            bytes: 5,
            output: String::new(),
            before: None,
        },
        EngineEvent::ToolProgress {
            id: "t1".into(),
            name: "bash".into(),
            tail: "Compiling hotl-engine".into(),
            lines: 12,
            bytes: 480,
        },
        EngineEvent::ToolInputProgress {
            calls: 1,
            bytes: 4096,
        },
        EngineEvent::Compacting { items: 42 },
        EngineEvent::ToolQueued {
            id: "t1".into(),
            name: "bash".into(),
            summary: "bash: cargo test".into(),
            ahead: 2,
        },
        EngineEvent::GoalEvaluating { turn: 3 },
        EngineEvent::ToolDenied {
            id: "t2".into(),
            name: "write".into(),
        },
        EngineEvent::ToolAutoAllowed {
            id: "t3".into(),
            name: "bash".into(),
            rule: "ls*".into(),
        },
        EngineEvent::ToolFlagged {
            id: "t4".into(),
            name: "write".into(),
            summary: "write Makefile".into(),
            why: "protected write".into(),
            denied: false,
        },
        EngineEvent::ChildTool {
            parent_id: "t5".into(),
            id: "c1".into(),
            name: "read".into(),
            summary: "read ./x".into(),
            ok: None,
            tokens: None,
        },
        EngineEvent::ChildTool {
            parent_id: "t5".into(),
            id: "c1".into(),
            name: "read".into(),
            summary: String::new(),
            ok: Some(true),
            tokens: Some(12),
        },
        // The `agent` row, both phases (0072 D12): a start twin before the
        // child's first tool, the done frame with its token total.
        EngineEvent::ChildTool {
            parent_id: "t5".into(),
            id: "a1b2c3".into(),
            name: "agent".into(),
            summary: "explore · look".into(),
            ok: None,
            tokens: None,
        },
        EngineEvent::ChildTool {
            parent_id: "t5".into(),
            id: "a1b2c3".into(),
            name: "agent".into(),
            summary: "explore · look".into(),
            ok: Some(true),
            tokens: Some(345),
        },
        EngineEvent::ChildText {
            parent_id: "t5".into(),
            text: "still looking".into(),
        },
        EngineEvent::Delegation {
            subagent_runs: 3,
            duplicate_work_paths: 1,
            false_completions: 0,
            usage: Default::default(),
            tool_calls: 0,
        },
        EngineEvent::CacheWarmed {
            usage: Default::default(),
            cost_usd: Some(0.03),
        },
        EngineEvent::Retrying {
            attempt: 1,
            max: 5,
            reason: "429".into(),
            delay_ms: 1_500,
            status: Some(429),
            request_id: None,
            scope: hotl_engine::RetryScope::Sample,
            discarded_partial: false,
        },
        EngineEvent::Retrying {
            attempt: 2,
            max: 3,
            reason: "stream interrupted: HTTP 529: overloaded_error".into(),
            delay_ms: 800,
            status: Some(529),
            request_id: None,
            scope: hotl_engine::RetryScope::Summarize,
            discarded_partial: true,
        },
        EngineEvent::FallbackModel { model: "m2".into() },
        EngineEvent::PromptQueued,
        EngineEvent::Compacted {
            degraded: false,
            focus: None,
            usage: hotl_types::TokenUsage::default(),
            estimate: 0,
        },
        EngineEvent::FoldSkipped {
            reason: "nothing".into(),
        },
        EngineEvent::ModelChanged {
            model: "openai/gpt-5".into(),
            previous: "m".into(),
            context_tokens: 12,
            context_window: 200_000,
        },
        EngineEvent::ModelSwitchSkipped {
            reason: "too big".into(),
        },
        EngineEvent::Notice {
            message: "heads up".into(),
        },
        EngineEvent::JobStarted {
            id: Some("t9".into()),
            job: "a1b2c3".into(),
            pid: 4242,
            command: "cargo nextest run".into(),
            detached: false,
        },
        EngineEvent::JobDone {
            id: Some("t9".into()),
            job: "a1b2c3".into(),
            rc: "0".into(),
            secs: 252,
            stopped_by: None,
        },
        EngineEvent::TodosChanged { items: Vec::new() },
        EngineEvent::PlanPresented {
            summary: "swap the parser".into(),
            nodes: Vec::new(),
            path: Some("/tmp/plans/x/current.md".into()),
        },
        EngineEvent::GoalChanged {
            condition: Some("tests pass".into()),
        },
        EngineEvent::GoalVerdict {
            verdict: hotl_engine::GoalVerdictKind::NotYet,
            reason: "no commit yet".into(),
            turns: 1,
            usage: TokenUsage::default(),
            evidence: Vec::new(),
        },
        EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage: TokenUsage::default(),
            mispredictions: 0,
        },
    ];
    for e in events {
        let f = wire::json_frame(
            &e,
            "test-model",
            &hotl_provider::catalog::PriceBook::default(),
        );
        assert!(f["type"].is_string(), "untagged frame: {f}");
        assert_eq!(f["schema_version"], json!(wire::JSON_STREAM_SCHEMA_VERSION));
        // No frame value may be a Rust Debug rendering.
        let text = f.to_string();
        assert!(!text.contains(" { "), "Debug-formatted payload in {f}");
    }
}

/// 0056 T3: the plan reaches a headless client as data, not as prose it
/// would have to scrape out of `text_delta`.
#[test]
fn plan_presented_carries_the_summary_nodes_and_path() {
    let f = wire::json_frame(
        &EngineEvent::PlanPresented {
            summary: "swap the parser".into(),
            nodes: vec![hotl_types::Todo {
                content: "write the lexer".into(),
                status: hotl_types::TodoStatus::Pending,
                id: Some("n1".into()),
                validate_cmd: Some("cargo test -p lex".into()),
                ..Default::default()
            }],
            path: Some("/tmp/plans/x/current.md".into()),
        },
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert_eq!(f["type"], "plan_presented");
    assert_eq!(f["summary"], "swap the parser");
    assert_eq!(f["path"], "/tmp/plans/x/current.md");
    assert_eq!(f["nodes"][0]["content"], "write the lexer");
    assert_eq!(f["nodes"][0]["id"], "n1");
    assert_eq!(f["nodes"][0]["validate_cmd"], "cargo test -p lex");
}

#[test]
fn turn_done_carries_a_structured_outcome() {
    let f = wire::json_frame(
        &EngineEvent::TurnDone {
            outcome: Outcome::DoomLoop {
                pattern: "read ./x".into(),
            },
            usage: TokenUsage::default(),
            mispredictions: 0,
        },
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert_eq!(f["type"], "turn_done");
    assert_eq!(f["outcome"]["kind"], "doom_loop");
    assert_eq!(f["outcome"]["pattern"], "read ./x");
    assert!(f["usage"]["input_tokens"].is_u64());
}

/// Every `Outcome` variant is a distinguishable tag — a consumer must be able
/// to tell `Done` from `DoomLoop` without a Rust `Debug` parser.
#[test]
fn every_outcome_variant_is_tagged_and_carries_its_payload() {
    let cases = [
        (
            Outcome::Done { text: "t".into() },
            "done",
            Some(("text", "t")),
        ),
        (Outcome::Cancelled, "cancelled", None),
        (Outcome::TurnLimit, "turn_limit", None),
        (Outcome::Refused, "refused", None),
        (
            Outcome::DoomLoop {
                pattern: "p".into(),
            },
            "doom_loop",
            Some(("pattern", "p")),
        ),
        (
            Outcome::ToolFailureBudget {
                tool: "bash".into(),
            },
            "tool_failure_budget",
            Some(("tool", "bash")),
        ),
        (
            Outcome::DenialSpiral {
                consecutive: 3,
                total: 7,
            },
            "denial_spiral",
            None,
        ),
        (
            Outcome::Budget {
                kind: "tool_calls".into(),
                used: 5.0,
                cap: 5.0,
            },
            "budget",
            Some(("budget", "tool_calls")),
        ),
        (
            Outcome::Error {
                message: "m".into(),
            },
            "error",
            Some(("message", "m")),
        ),
    ];
    for (outcome, kind, payload) in cases {
        let f = wire::outcome_frame(&outcome);
        assert_eq!(f["kind"], kind, "outcome tag for {kind}");
        if let Some((key, value)) = payload {
            assert_eq!(f[key], value, "{kind} must carry `{key}`");
        }
    }
}

/// 0059 T5: both new outcomes carry their numbers AND a sentence naming the
/// knob — a consumer that renders only the text still tells the human what to
/// do next.
#[test]
fn the_budget_outcomes_carry_numbers_and_a_next_action() {
    let f = wire::outcome_frame(&Outcome::DenialSpiral {
        consecutive: 3,
        total: 7,
    });
    assert_eq!(f["kind"], "denial_spiral");
    assert_eq!(f["consecutive"], 3);
    assert_eq!(f["total"], 7);
    assert!(
        f["message"].as_str().unwrap().contains("denied in a row"),
        "{f}"
    );

    let f = wire::outcome_frame(&Outcome::Budget {
        kind: "cost_usd".into(),
        used: 3.2,
        cap: 5.0,
    });
    assert_eq!(f["kind"], "budget");
    assert_eq!(f["budget"], "cost_usd");
    assert_eq!(f["used"], 3.2);
    assert_eq!(f["cap"], 5.0);
    let message = f["message"].as_str().unwrap();
    assert!(message.contains("$3.20 of $5.00"), "{message}");
    assert!(message.contains("max_cost_usd"), "{message}");
}

/// The spend meter's own frame (0059 T5) — additive, so
/// `JSON_STREAM_SCHEMA_VERSION` stands.
#[test]
fn budget_notice_is_tagged_and_carries_its_numbers() {
    let f = wire::update_frame(&EngineEvent::BudgetNotice {
        pct: 80,
        used_usd: 4.0,
        cap_usd: 5.0,
    })
    .expect("budget_notice is an update frame");
    assert_eq!(f["type"], "budget_notice");
    assert_eq!(f["pct"], 80);
    assert_eq!(f["used_usd"], 4.0);
    assert_eq!(f["cap_usd"], 5.0);
}

/// 0034: the goal frames are additive (`JSON_STREAM_SCHEMA_VERSION` stands).
/// `job_started` / `job_done` (0064) carry the starting call's id and the
/// short job id, so a surface can pair the job with its card.
#[test]
fn job_frames_are_tagged_and_carry_the_call_and_job_ids() {
    let s = wire::update_frame(&EngineEvent::JobStarted {
        id: Some("t9".into()),
        job: "a1b2c3".into(),
        pid: 4242,
        command: "cargo nextest run".into(),
        detached: true,
    })
    .unwrap();
    assert_eq!(s["type"], "job_started");
    assert_eq!(s["id"], "t9");
    assert_eq!(s["job"], "a1b2c3");
    assert_eq!(s["pid"], 4242);
    assert_eq!(s["command"], "cargo nextest run");
    assert_eq!(s["detached"], true);
    let d = wire::update_frame(&EngineEvent::JobDone {
        id: None,
        job: "a1b2c3".into(),
        rc: "killed:SIGKILL".into(),
        secs: 900,
        stopped_by: Some("timeout".into()),
    })
    .unwrap();
    assert_eq!(d["type"], "job_done");
    assert_eq!(d["id"], json!(null));
    assert_eq!(d["rc"], "killed:SIGKILL");
    assert_eq!(d["secs"], 900);
    assert_eq!(d["stopped_by"], "timeout");
}

/// `memory_changed` (0069) is additive: note, date, the file's size and path.
#[test]
fn memory_frames_carry_their_payloads() {
    let f = wire::update_frame(&EngineEvent::MemoryChanged {
        note: "tests need nextest".into(),
        date: "2026-10-22".into(),
        bytes: 128,
        path: "/data/memory/p/MEMORY.md".into(),
    })
    .unwrap();
    assert_eq!(f["type"], "memory_changed");
    assert_eq!(f["note"], "tests need nextest");
    assert_eq!(f["date"], "2026-10-22");
    assert_eq!(f["bytes"], 128);
    assert_eq!(f["path"], "/data/memory/p/MEMORY.md");
}

/// `goal_changed` carries the condition or an explicit `null` on clear;
/// `goal_verdict` carries a stable snake_case tag, never a Debug rendering.
#[test]
fn goal_frames_carry_their_payloads() {
    let set = wire::update_frame(&EngineEvent::GoalChanged {
        condition: Some("tests pass".into()),
    })
    .unwrap();
    assert_eq!(set["type"], "goal_changed");
    assert_eq!(set["goal"], "tests pass");
    let cleared = wire::update_frame(&EngineEvent::GoalChanged { condition: None }).unwrap();
    assert_eq!(cleared["goal"], json!(null));

    for (kind, tag) in [
        (hotl_engine::GoalVerdictKind::NotYet, "not_yet"),
        (hotl_engine::GoalVerdictKind::Met, "met"),
        (hotl_engine::GoalVerdictKind::Impossible, "impossible"),
        (hotl_engine::GoalVerdictKind::EvalFailed, "eval_failed"),
        (hotl_engine::GoalVerdictKind::Stalled, "stalled"),
        (hotl_engine::GoalVerdictKind::Errored, "error"),
    ] {
        let f = wire::update_frame(&EngineEvent::GoalVerdict {
            verdict: kind,
            reason: "because".into(),
            turns: 3,
            usage: TokenUsage {
                input_tokens: 40,
                output_tokens: 20,
                ..Default::default()
            },
            evidence: vec!["n1 `cargo test`: green (seq 3)".into()],
        })
        .unwrap();
        assert_eq!(f["type"], "goal_verdict");
        assert_eq!(f["verdict"], tag);
        assert_eq!(f["reason"], "because");
        assert_eq!(f["turns"], 3);
        // 0051: the loop's cumulative spend, evaluator included, rides the
        // verdict — the surface never sums it locally.
        assert_eq!(f["usage"]["input_tokens"], 40);
        assert_eq!(f["usage"]["output_tokens"], 20);
        // 0056 T4: what the harness observed, so a client can show why.
        assert_eq!(f["evidence"][0], "n1 `cargo test`: green (seq 3)");
    }
}

/// 0037: every tool lifecycle frame carries the provider's `tool_use` id —
/// additive (`JSON_STREAM_SCHEMA_VERSION` stands, same ruling as the goal
/// frames) — so a client can pair a `tool_done` with its own `tool_start`
/// when N same-name calls run concurrently.
#[test]
fn tool_frames_carry_the_call_id() {
    let events = [
        EngineEvent::ToolStart {
            id: "toolu_1".into(),
            name: "read".into(),
            summary: "read ./x".into(),
            input: serde_json::Value::Null,
        },
        EngineEvent::ToolDone {
            id: "toolu_1".into(),
            name: "read".into(),
            ok: true,
            lines: 3,
            bytes: 5,
            output: String::new(),
            before: None,
        },
        EngineEvent::ToolDenied {
            id: "toolu_1".into(),
            name: "write".into(),
        },
        EngineEvent::ToolAutoAllowed {
            id: "toolu_1".into(),
            name: "bash".into(),
            rule: "ls*".into(),
        },
        EngineEvent::ToolFlagged {
            id: "toolu_1".into(),
            name: "write".into(),
            summary: "write Makefile".into(),
            why: "protected write".into(),
            denied: false,
        },
    ];
    for e in events {
        let f = wire::update_frame(&e).expect("tool events are stream frames");
        assert_eq!(f["id"], "toolu_1", "missing call id on {}", f["type"]);
    }
}

/// 0061 T1: `tool_done` reports how much result the model got, so a card can
/// say `N lines` without the stream carrying the body. Both fields are always
/// present — a client that sees neither is talking to an older peer.
#[test]
fn tool_done_carries_result_line_and_byte_counts() {
    let f = wire::update_frame(&EngineEvent::ToolDone {
        id: "t1".into(),
        name: "bash".into(),
        ok: true,
        lines: 1204,
        bytes: 51_233,
        output: String::new(),
        before: None,
    })
    .expect("tool_done is a stream frame");
    assert_eq!(f["type"], "tool_done");
    assert_eq!(f["lines"], 1204);
    assert_eq!(f["bytes"], 51_233);

    // Zero is a count, not an absence: `(no output)` must not read as "older
    // peer" on the client.
    let empty = wire::update_frame(&EngineEvent::ToolDone {
        id: "t2".into(),
        name: "bash".into(),
        ok: true,
        lines: 0,
        bytes: 0,
        output: String::new(),
        before: None,
    })
    .expect("tool_done is a stream frame");
    assert_eq!(empty["lines"], 0);
    assert_eq!(empty["bytes"], 0);
}

/// 0061 T13: liveness for a running tool. Additive and never persisted, like
/// `child_tool` — a client that ignores it sees exactly today's stream.
#[test]
fn tool_progress_is_a_tagged_frame_with_tail_and_counts() {
    let f = wire::update_frame(&EngineEvent::ToolProgress {
        id: "t1".into(),
        name: "bash".into(),
        tail: "Compiling hotl-engine".into(),
        lines: 12,
        bytes: 480,
    })
    .expect("tool_progress is a stream frame");
    assert_eq!(f["type"], "tool_progress");
    assert_eq!(f["id"], "t1");
    assert_eq!(f["name"], "bash");
    assert_eq!(f["tail"], "Compiling hotl-engine");
    assert_eq!(f["lines"], 12);
    assert_eq!(f["bytes"], 480);
}

/// 0061 T18: a model-backed goal evaluation runs with the turn already over,
/// so the surface has nothing else to show while it waits.
#[test]
fn goal_evaluating_carries_the_turn() {
    let f = wire::update_frame(&EngineEvent::GoalEvaluating { turn: 3 })
        .expect("goal_evaluating is a stream frame");
    assert_eq!(f["type"], "goal_evaluating");
    assert_eq!(f["turn"], 3);
}

/// 0061 T17: the `subprocs` permit was the one wait that emitted nothing at
/// all, so a queued `bash` looked exactly like a hung session.
#[test]
fn tool_queued_carries_summary_and_ahead() {
    let f = wire::update_frame(&EngineEvent::ToolQueued {
        id: "t1".into(),
        name: "bash".into(),
        summary: "bash: cargo test".into(),
        ahead: 2,
    })
    .expect("tool_queued is a stream frame");
    assert_eq!(f["type"], "tool_queued");
    assert_eq!(f["id"], "t1");
    assert_eq!(f["name"], "bash");
    assert_eq!(f["summary"], "bash: cargo test");
    assert_eq!(f["ahead"], 2);
}

/// 0061 T15: a backoff is dead air, so the frame carries everything a
/// countdown needs — how long, how far through the ladder, and why.
#[test]
fn retrying_carries_delay_max_status_and_scope() {
    let f = wire::update_frame(&EngineEvent::Retrying {
        attempt: 2,
        max: 5,
        reason: "HTTP 429".into(),
        delay_ms: 4_000,
        status: Some(429),
        request_id: None,
        scope: hotl_engine::RetryScope::Sample,
        discarded_partial: false,
    })
    .expect("retrying is a stream frame");
    assert_eq!(f["type"], "retrying");
    assert_eq!(f["attempt"], 2);
    assert_eq!(f["max"], 5);
    assert_eq!(f["delay_ms"], 4_000);
    assert_eq!(f["status"], 429);
    assert_eq!(f["scope"], "sample");

    for (scope, tag) in [
        (hotl_engine::RetryScope::Summarize, "summarize"),
        (hotl_engine::RetryScope::GoalEval, "goal_eval"),
    ] {
        let f = wire::update_frame(&EngineEvent::Retrying {
            attempt: 1,
            max: 3,
            reason: "boom".into(),
            delay_ms: 0,
            status: None,
            request_id: None,
            scope,
            discarded_partial: false,
        })
        .expect("retrying is a stream frame");
        assert_eq!(f["scope"], tag);
    }
}

/// Omitted, not `null`: a transport error has no status, and a client must be
/// able to tell that from "the status was zero".
#[test]
fn retrying_omits_status_when_the_error_had_none() {
    let f = wire::update_frame(&EngineEvent::Retrying {
        attempt: 1,
        max: 5,
        reason: "stream idle for 300s".into(),
        delay_ms: 900,
        status: None,
        request_id: None,
        scope: hotl_engine::RetryScope::Sample,
        discarded_partial: false,
    })
    .expect("retrying is a stream frame");
    assert!(f.get("status").is_none(), "{f}");
    assert_eq!(f["delay_ms"], 900);
}

/// 0067: `model_changed` is an additive stream frame with the cache cost.
#[test]
fn model_changed_is_a_stream_frame_with_the_cache_cost() {
    let f = wire::update_frame(&EngineEvent::ModelChanged {
        model: "openai/gpt-5".into(),
        previous: "anthropic/claude-opus-5".into(),
        context_tokens: 41_000,
        context_window: 200_000,
    })
    .expect("model_changed is a stream frame");
    assert_eq!(f["type"], "model_changed");
    assert_eq!(f["model"], "openai/gpt-5");
    assert_eq!(f["previous"], "anthropic/claude-opus-5");
    assert_eq!(f["context_tokens"], 41_000);
    assert_eq!(f["context_window"], 200_000);
}

/// 0066: `compacted` carries the focus only when there was one, the digest's
/// usage, and the post-fold estimate; `fold_skipped` is its own frame.
#[test]
fn compacted_carries_focus_usage_and_estimate() {
    let frame = |focus: Option<String>| {
        wire::update_frame(&EngineEvent::Compacted {
            degraded: false,
            focus,
            usage: hotl_types::TokenUsage {
                input_tokens: 300,
                output_tokens: 40,
                ..Default::default()
            },
            estimate: 41_000,
        })
        .expect("compacted is a stream frame")
    };
    let bare = frame(None);
    assert!(bare.get("focus").is_none(), "{bare}");
    assert_eq!(bare["usage"]["input_tokens"], 300);
    assert_eq!(bare["usage"]["output_tokens"], 40);
    assert!(bare["usage"].get("cache_read_input_tokens").is_some());
    assert!(bare["usage"].get("cache_creation_input_tokens").is_some());
    assert_eq!(bare["estimate"], 41_000);
    assert_eq!(
        frame(Some("the auth refactor".into()))["focus"],
        "the auth refactor"
    );
}

#[test]
fn fold_skipped_is_a_stream_frame() {
    let f = wire::update_frame(&EngineEvent::FoldSkipped {
        reason: "nothing left to compact".into(),
    })
    .expect("fold_skipped is a stream frame");
    assert_eq!(f["type"], "fold_skipped");
    assert_eq!(f["reason"], "nothing left to compact");
}

/// 0071 T4: `session_titled` carries the title only when there is one, and
/// always the spend.
#[test]
fn session_titled_omits_the_title_when_unusable() {
    let frame = |title: Option<String>| {
        wire::update_frame(&EngineEvent::SessionTitled {
            title,
            usage: hotl_types::TokenUsage {
                input_tokens: 7,
                ..Default::default()
            },
        })
        .expect("session_titled is a stream frame")
    };
    let none = frame(None);
    assert_eq!(none["type"], "session_titled");
    assert!(none.get("title").is_none(), "{none}");
    assert_eq!(none["usage"]["input_tokens"], 7);
    assert_eq!(frame(Some("Fix auth".into()))["title"], "Fix auth");
}

/// 0071 T1: the request id rides the frame only when the provider sent one.
#[test]
fn retrying_omits_request_id_when_the_provider_sent_none() {
    let frame = |request_id: Option<String>| {
        wire::update_frame(&EngineEvent::Retrying {
            attempt: 1,
            max: 5,
            reason: "HTTP 529".into(),
            delay_ms: 900,
            status: Some(529),
            request_id,
            scope: hotl_engine::RetryScope::Sample,
            discarded_partial: false,
        })
        .expect("retrying is a stream frame")
    };
    assert!(frame(None).get("request_id").is_none());
    assert_eq!(frame(Some("req_1".into()))["request_id"], "req_1");
}

/// 0061 T14: a fold blocks the actor for a hook and a model call. The size
/// is what a surface shows while it waits.
#[test]
fn compacting_carries_the_fold_size() {
    let f = wire::update_frame(&EngineEvent::Compacting { items: 42 })
        .expect("compacting is a stream frame");
    assert_eq!(f["type"], "compacting");
    assert_eq!(f["items"], 42);
}

/// 0039 D1: `child_tool` frames route by `parent_id`, carry an explicit
/// `phase`, and `ok` rides only the done frame — omitted, not `null`, on
/// start (the `hit_ratio` precedent), so later phases fit without reshaping.
/// `tokens` (0044) follows the same rule: present only when known.
#[test]
fn child_tool_frames_carry_parent_id_phase_and_ok_only_on_done() {
    let start = wire::update_frame(&EngineEvent::ChildTool {
        parent_id: "toolu_spawn".into(),
        id: "toolu_child".into(),
        name: "read".into(),
        summary: "read ./x".into(),
        ok: None,
        tokens: None,
    })
    .expect("child_tool is a stream frame");
    assert_eq!(start["type"], "child_tool");
    assert_eq!(start["parent_id"], "toolu_spawn");
    assert_eq!(start["id"], "toolu_child");
    assert_eq!(start["phase"], "start");
    assert!(start.get("ok").is_none(), "start must omit ok: {start}");
    assert!(
        start.get("tokens").is_none(),
        "start must omit tokens: {start}"
    );

    let done = wire::update_frame(&EngineEvent::ChildTool {
        parent_id: "toolu_spawn".into(),
        id: "toolu_child".into(),
        name: "read".into(),
        summary: String::new(),
        ok: Some(false),
        tokens: None,
    })
    .expect("child_tool is a stream frame");
    assert_eq!(done["phase"], "done");
    assert_eq!(done["ok"], json!(false));
    assert!(
        done.get("tokens").is_none(),
        "an unknown total is omitted, not null: {done}"
    );

    let counted = wire::update_frame(&EngineEvent::ChildTool {
        parent_id: "toolu_spawn".into(),
        id: "toolu_child".into(),
        name: "spawn".into(),
        summary: String::new(),
        ok: Some(true),
        tokens: Some(1234),
    })
    .expect("child_tool is a stream frame");
    assert_eq!(counted["tokens"], json!(1234));
}

/// 0072 D12: the `agent` row's start twin is the same `child_tool` frame
/// with `phase: "start"` and no `ok`/`tokens`; its id is the child's registry
/// id, so a client keys the row and the later `/agents stop` alike.
#[test]
fn the_agent_start_frame_is_tagged_with_phase_start_and_no_ok() {
    let start = wire::update_frame(&EngineEvent::ChildTool {
        parent_id: "toolu_spawn".into(),
        id: "a1b2c3".into(),
        name: "agent".into(),
        summary: "explore · find every place TokenUsage is summed".into(),
        ok: None,
        tokens: None,
    })
    .expect("the agent start frame is a stream frame");
    assert_eq!(start["type"], "child_tool");
    assert_eq!(start["name"], "agent");
    assert_eq!(start["id"], "a1b2c3");
    assert_eq!(start["phase"], "start");
    assert!(start.get("ok").is_none(), "{start}");
    assert!(start.get("tokens").is_none(), "{start}");
    let done = wire::update_frame(&EngineEvent::ChildTool {
        parent_id: "toolu_spawn".into(),
        id: "a1b2c3".into(),
        name: "agent".into(),
        summary: "explore · find every place TokenUsage is summed".into(),
        ok: Some(true),
        tokens: Some(345),
    })
    .expect("the agent done frame is a stream frame");
    assert_eq!(done["phase"], "done");
    assert_eq!(done["ok"], json!(true));
    assert_eq!(done["tokens"], json!(345));
}

/// 0058 T2: a child's own prose and the per-turn delegation summary are both
/// ordinary tagged frames, additive to the schema.
#[test]
fn child_text_and_delegation_are_tagged_additive_frames() {
    let t = wire::update_frame(&EngineEvent::ChildText {
        parent_id: "toolu_spawn".into(),
        text: "reading the parser".into(),
    })
    .expect("child_text is a stream frame");
    assert_eq!(t["type"], "child_text");
    assert_eq!(t["parent_id"], "toolu_spawn");
    assert_eq!(t["text"], "reading the parser");

    let d = wire::update_frame(&EngineEvent::Delegation {
        subagent_runs: 4,
        duplicate_work_paths: 2,
        false_completions: 1,
        usage: hotl_types::TokenUsage {
            input_tokens: 7,
            ..Default::default()
        },
        tool_calls: 9,
    })
    .expect("delegation is a stream frame");
    assert_eq!(d["type"], "delegation");
    assert_eq!(d["subagent_runs"], json!(4));
    assert_eq!(d["duplicate_work_paths"], json!(2));
    assert_eq!(d["false_completions"], json!(1));
    assert_eq!(d["usage"]["input_tokens"], json!(7));
    assert_eq!(d["tool_calls"], json!(9));
}

/// 0073 D6: a keep-alive ping is a stream frame — usage, and a price when
/// the model has one. Additive: `JSON_STREAM_SCHEMA_VERSION` stands.
#[test]
fn cache_warm_frames_are_streamable_and_versioned() {
    let ev = EngineEvent::CacheWarmed {
        usage: hotl_types::TokenUsage {
            cache_read_input_tokens: 120_000,
            output_tokens: 1,
            ..Default::default()
        },
        cost_usd: Some(0.06),
    };
    let u = wire::update_frame(&ev).expect("cache_warm is a stream frame");
    assert_eq!(u["type"], "cache_warm");
    assert_eq!(u["usage"]["cache_read_input_tokens"], json!(120_000));
    assert_eq!(u["usage"]["output_tokens"], json!(1));
    assert_eq!(u["cost_usd"], json!(0.06));
    let f = wire::json_frame(
        &ev,
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert_eq!(f["schema_version"], json!(wire::JSON_STREAM_SCHEMA_VERSION));
    // No price, no key — the additive rule `UsageFrame::of` follows.
    let unpriced = wire::update_frame(&EngineEvent::CacheWarmed {
        usage: Default::default(),
        cost_usd: None,
    })
    .unwrap();
    assert!(unpriced.get("cost_usd").is_none());
}

#[test]
fn thinking_deltas_carry_their_text() {
    // T3-15: the payload had no `text` field, so a consumer could not render
    // reasoning it is being billed for.
    let f = wire::json_frame(
        &EngineEvent::ThinkingDelta("reasoning".into()),
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert_eq!(f["type"], "thinking_delta");
    assert_eq!(f["text"], "reasoning");
}

#[test]
fn turn_done_usage_carries_hit_ratio_when_cache_activity_is_present() {
    let usage = TokenUsage {
        input_tokens: 25,
        output_tokens: 5,
        cache_read_input_tokens: 50,
        cache_creation_input_tokens: 25,
        ..Default::default()
    };
    let f = wire::json_frame(
        &EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage,
            mispredictions: 0,
        },
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert_eq!(f["usage"]["hit_ratio"], json!(0.5));
}

#[test]
fn turn_done_usage_omits_hit_ratio_without_cache_activity() {
    // Today's exact bytes for a plain, uncached scripted scenario: no
    // `hit_ratio` key at all, not `null` — the golden-transcript byte
    // stability rule extended to this new derived field.
    let f = wire::json_frame(
        &EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage: TokenUsage::default(),
            mispredictions: 0,
        },
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert!(
        f["usage"].get("hit_ratio").is_none(),
        "no cache activity must mean no hit_ratio key: {f}"
    );
}

/// 0050 T5: the misprediction count is additive on `turn_done`, and omitted
/// at zero rather than written as `0` — the same omitted-not-null rule
/// `UsageFrame::of` follows, so an existing client's bytes do not move.
#[test]
fn turn_done_carries_mispredictions_only_when_there_were_any() {
    let with = wire::json_frame(
        &EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage: TokenUsage::default(),
            mispredictions: 1,
        },
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert_eq!(with["mispredictions"], json!(1));
    let without = wire::json_frame(
        &EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage: TokenUsage::default(),
            mispredictions: 0,
        },
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert!(
        without.get("mispredictions").is_none(),
        "zero must be omitted, never null: {without}"
    );
    // Additive: the version does not move.
    assert_eq!(with["schema_version"], without["schema_version"]);
}

/// Task 5: `cost_usd` rides the same `usage` object once the frame's model is
/// catalogued — it is `catalog::cost_usd` computed at the frame site, not a
/// UI estimate.
#[test]
fn turn_done_usage_carries_cost_usd_for_a_catalogued_model() {
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    };
    let f = wire::json_frame(
        &EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage,
            mispredictions: 0,
        },
        "claude-opus-4-8",
        &hotl_provider::catalog::PriceBook::default(),
    );
    // Opus 4.8: 5.00 input + 25.00 output per million tokens.
    let cost = f["usage"]["cost_usd"]
        .as_f64()
        .expect("a catalogued model must carry cost_usd");
    assert!((cost - 30.0).abs() < 1e-9, "was {cost}");
}

#[test]
fn turn_done_usage_prices_a_model_from_the_users_price_table() {
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    };
    let prices = hotl_provider::catalog::PriceBook::new(vec![
        (
            "gateway-alias".into(),
            hotl_provider::catalog::Prices::from_user(1.0, 2.0, None, None),
        ),
        (
            "claude-opus-4-8".into(),
            hotl_provider::catalog::Prices::from_user(1.0, 2.0, None, None),
        ),
    ]);
    for model in ["gateway-alias", "claude-opus-4-8"] {
        let f = wire::json_frame(
            &EngineEvent::TurnDone {
                outcome: Outcome::Done { text: "ok".into() },
                usage,
                mispredictions: 0,
            },
            model,
            &prices,
        );
        let cost = f["usage"]["cost_usd"]
            .as_f64()
            .expect("a user price is a price");
        assert!((cost - 3.0).abs() < 1e-9, "{model} was {cost}");
    }
}

/// The acceptance instrument's other half: an uncatalogued model must never
/// fabricate a price — the key is absent entirely, not `null` and not `0`.
#[test]
fn turn_done_usage_omits_cost_usd_for_an_uncatalogued_model() {
    let usage = TokenUsage {
        input_tokens: 10,
        ..Default::default()
    };
    let f = wire::json_frame(
        &EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage,
            mispredictions: 0,
        },
        "totally-unheard-of-model",
        &hotl_provider::catalog::PriceBook::default(),
    );
    assert!(
        f["usage"].get("cost_usd").is_none(),
        "an uncatalogued model must omit cost_usd, not guess: {f}"
    );
}

/// 0033 Task 1: the per-phase deltas are the point of a wall-clock profiler —
/// they ride the frame (additive, `UPDATE_SCHEMA_VERSION` stands); only the
/// raw `samples` array stays off the wire.
#[test]
fn ledger_report_frame_carries_phase_deltas() {
    let summary = LedgerSummary {
        sample_count: 1,
        overhead_p50_ns: 10,
        overhead_p99_ns: 20,
        phase_deltas: vec![PhaseDeltaSummary {
            from: Phase::SnapshotReady,
            to: Phase::RequestBuilt,
            p50_ns: 5,
            p99_ns: 9,
        }],
        max_rss_bytes: 0,
        samples: vec![],
    };
    let frame = wire::update_frame(&EngineEvent::LedgerReport(summary)).unwrap();
    assert_eq!(frame["phase_deltas"][0]["from"], "SnapshotReady");
    assert_eq!(frame["phase_deltas"][0]["to"], "RequestBuilt");
    assert_eq!(frame["phase_deltas"][0]["p50_ns"], 5);
    assert_eq!(frame["phase_deltas"][0]["p99_ns"], 9);
    assert!(
        frame.get("samples").is_none(),
        "raw samples stay off the wire"
    );
}

#[test]
fn the_schema_version_reflects_the_breaking_outcome_change() {
    // Read off a real frame rather than the constant: what a consumer pins to
    // is the stamped value, and this way the stamping itself is under test.
    let stamped = wire::json_frame(
        &EngineEvent::PromptQueued,
        "test-model",
        &hotl_provider::catalog::PriceBook::default(),
    )["schema_version"]
        .as_u64()
        .expect("every frame carries a numeric schema_version");
    assert!(
        stamped >= 2,
        "the outcome shape changed from a Debug string to a tagged object"
    );
}

#[test]
fn model_switch_skipped_is_a_stream_frame() {
    let f = wire::update_frame(&EngineEvent::ModelSwitchSkipped {
        reason: "the context does not fit".into(),
    })
    .expect("model_switch_skipped is a stream frame");
    assert_eq!(f["type"], "model_switch_skipped");
    assert_eq!(f["reason"], "the context does not fit");
}

#[test]
fn notice_is_a_stream_frame() {
    let f = wire::update_frame(&EngineEvent::Notice {
        message: "your message was not saved: the session log is sealed".into(),
    })
    .expect("notice is a stream frame");
    assert_eq!(f["type"], "notice");
    assert_eq!(
        f["message"],
        "your message was not saved: the session log is sealed"
    );
}
