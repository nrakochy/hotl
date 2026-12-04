#![forbid(unsafe_code)]

pub mod acp;
pub mod diff;
pub mod ext;
pub mod stream;

#[cfg(test)]
mod tests {
    use crate::ext::{AcpOnlyUpdate, ChildRow, ChildState, JobRow, JobState, ReplayUpdate};
    use crate::stream::Frame;
    use serde_json::{json, Value};

    fn type_word(v: &impl serde::Serialize) -> String {
        serde_json::to_value(v).unwrap()["type"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn every_frame_kind_is_the_type_word_it_is_written_with() {
        let words = [
            "text_delta",
            "thinking_delta",
            "tool_start",
            "tool_done",
            "goal_evaluating",
            "tool_queued",
            "compacting",
            "tool_progress",
            "tool_input_progress",
            "tool_denied",
            "tool_auto_allowed",
            "tool_flagged",
            "child_tool",
            "child_text",
            "delegation",
            "cache_warm",
            "retrying",
            "fallback_model",
            "prompt_queued",
            "unpriced_model",
            "budget_notice",
            "compacted",
            "fold_skipped",
            "model_changed",
            "model_switch_skipped",
            "notice",
            "cleared",
            "todos_changed",
            "plan_presented",
            "goal_changed",
            "memory_changed",
            "job_started",
            "job_done",
            "session_titled",
            "aside_result",
            "aside_failed",
            "ledger_report",
            "ask_denied",
            "question_no_human",
        ];
        for word in words {
            let frame: Frame = serde_json::from_value(json!({"type": word})).unwrap();
            assert_eq!(frame.kind(), word);
            assert_eq!(type_word(&frame), word);
        }
        let verdict: Frame =
            serde_json::from_value(json!({"type": "goal_verdict", "verdict": "met"})).unwrap();
        assert_eq!(verdict.kind(), type_word(&verdict));
        let done: Frame = serde_json::from_value(json!({
            "type": "turn_done",
            "outcome": {"kind": "cancelled"},
            "usage": {},
        }))
        .unwrap();
        assert_eq!(done.kind(), type_word(&done));
        for body in [
            json!({"type": "memory_report"}),
            json!({"type": "config_reload_failed"}),
            json!({"type": "context_report", "rows": []}),
            json!({"type": "jobs_report", "jobs": []}),
            json!({"type": "children_report", "children": []}),
            json!({"type": "permissions_report", "rules": [], "grants": [], "hosts": []}),
            json!({"type": "permissions_forgot"}),
        ] {
            let word = body["type"].as_str().unwrap().to_string();
            let update: AcpOnlyUpdate = serde_json::from_value(body).unwrap();
            assert_eq!(update.kind(), word);
            assert_eq!(type_word(&update), word);
        }
        for body in [
            json!({"type": "jobs_report"}),
            json!({"type": "children_report"}),
            json!({"type": "context_report"}),
            json!({"type": "permissions_report", "rules": [], "grants": []}),
        ] {
            assert!(serde_json::from_value::<AcpOnlyUpdate>(body).is_err());
        }
        for word in [
            "shell_replay",
            "replay_gap",
            "user_replay",
            "assistant_replay",
            "tool_replay",
        ] {
            let update: ReplayUpdate = serde_json::from_value(json!({"type": word})).unwrap();
            assert_eq!(update.kind(), word);
            assert_eq!(type_word(&update), word);
        }
    }

    #[test]
    fn the_tag_words_are_the_words_written() {
        use crate::stream::{GoalVerdictTag, RetryScopeTag};
        for tag in [
            GoalVerdictTag::NotYet,
            GoalVerdictTag::Met,
            GoalVerdictTag::Impossible,
            GoalVerdictTag::EvalFailed,
            GoalVerdictTag::Stalled,
            GoalVerdictTag::Errored,
        ] {
            assert_eq!(serde_json::to_value(tag).unwrap(), json!(tag.as_str()));
        }
        for tag in [
            RetryScopeTag::Sample,
            RetryScopeTag::Summarize,
            RetryScopeTag::GoalEval,
            RetryScopeTag::Title,
            RetryScopeTag::Aside,
        ] {
            assert_eq!(serde_json::to_value(tag).unwrap(), json!(tag.as_str()));
        }
    }

    #[test]
    fn a_field_an_older_server_did_not_send_reads_as_absent() {
        let frame: Frame =
            serde_json::from_value(json!({"type": "tool_done", "id": "t1", "ok": true})).unwrap();
        let Frame::ToolDone {
            id,
            ok,
            lines,
            bytes,
            ..
        } = frame
        else {
            panic!("{frame:?}");
        };
        assert_eq!((id.as_str(), ok, lines, bytes), ("t1", true, None, None));
        let frame: Frame =
            serde_json::from_value(json!({"type": "retrying", "attempt": 2})).unwrap();
        let Frame::Retrying {
            attempt,
            max,
            delay_ms,
            scope,
            ..
        } = frame
        else {
            panic!("{frame:?}");
        };
        assert_eq!((attempt, max, delay_ms, scope), (2, None, None, None));
        let frame: Frame =
            serde_json::from_value(json!({"type": "compacted", "degraded": true})).unwrap();
        let Frame::Compacted {
            usage, estimate, ..
        } = frame
        else {
            panic!("{frame:?}");
        };
        assert_eq!((usage, estimate), (None, None));
    }

    #[test]
    fn a_field_of_the_wrong_type_fails_the_frame() {
        let read = serde_json::from_value::<Frame>(json!({"type": "tool_done", "ok": "yes"}));
        assert!(read.is_err());
    }

    #[test]
    fn a_counted_field_the_server_sets_is_written_as_before() {
        let frame = Frame::ToolDone {
            id: "t1".into(),
            name: "read".into(),
            ok: true,
            lines: Some(3),
            bytes: Some(40),
        };
        assert_eq!(
            serde_json::to_value(&frame).unwrap(),
            json!({"type": "tool_done", "id": "t1", "name": "read", "ok": true, "lines": 3, "bytes": 40})
        );
    }

    #[test]
    fn the_state_words_read_back_as_the_enums() {
        for state in [JobState::Running, JobState::Done] {
            assert_eq!(JobState::parse(state.as_str()), Some(state));
        }
        for state in [ChildState::Running, ChildState::Done, ChildState::Closed] {
            assert_eq!(ChildState::parse(state.as_str()), Some(state));
        }
        assert_eq!(JobState::parse("closed"), None);
        let job: JobRow = serde_json::from_value(json!({"id": "j1", "state": "done"})).unwrap();
        assert_eq!(job.state(), Some(JobState::Done));
        let child: ChildRow = serde_json::from_value(json!({"state": "closed"})).unwrap();
        assert_eq!(child.state(), Some(ChildState::Closed));
        let unknown: Value = json!({"state": "paused"});
        let child: ChildRow = serde_json::from_value(unknown).unwrap();
        assert_eq!(child.state(), None);
    }
}
