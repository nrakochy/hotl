use crate::app::{update, Msg, State, TranscriptItem};
use crate::client::{decode_owned, translate, Sent};
use hotl_types::{ContextKind, ContextRow, Todo, TokenUsage};
use hotl_wire::ext::{
    AcpOnlyUpdate, ChildRow, GrantRow, HostRow, JobRow, MemoryEntryRow, ReplayUpdate, RuleRow,
};
use hotl_wire::stream::{ChildPhase, Frame, GoalVerdictTag, RetryScopeTag};
use serde_json::{json, Value};
use std::collections::HashMap;

fn usage(input: u64, output: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        ..TokenUsage::default()
    }
}

fn server_frames() -> Vec<Value> {
    let frames = [
        Frame::ToolQueued {
            id: "t0".into(),
            name: "read".into(),
            summary: "src/lib.rs".into(),
            ahead: 2,
        },
        Frame::ToolStart {
            id: "t0".into(),
            name: "read".into(),
            summary: "src/lib.rs".into(),
        },
        Frame::ToolProgress {
            id: "t0".into(),
            name: "read".into(),
            tail: "line one".into(),
            lines: 1,
            bytes: 8,
        },
        Frame::ToolDone {
            id: "t0".into(),
            name: "read".into(),
            ok: true,
            lines: Some(3),
            bytes: Some(40),
        },
        Frame::ToolInputProgress {
            calls: 1,
            bytes: 12,
        },
        Frame::TextDelta {
            text: "hello".into(),
        },
        Frame::ThinkingDelta { text: "hm".into() },
        Frame::ToolAutoAllowed {
            id: "t1".into(),
            name: "bash".into(),
            rule: "bash(ls)".into(),
        },
        Frame::ToolStart {
            id: "t1".into(),
            name: "bash".into(),
            summary: "ls".into(),
        },
        Frame::ToolDone {
            id: "t1".into(),
            name: "bash".into(),
            ok: false,
            lines: Some(1),
            bytes: Some(9),
        },
        Frame::ToolDenied {
            id: "t2".into(),
            name: "write".into(),
        },
        Frame::ToolFlagged {
            id: "t3".into(),
            name: "bash".into(),
            summary: "rm -rf build".into(),
            why: "deletes files".into(),
            denied: true,
        },
        Frame::ToolStart {
            id: "s1".into(),
            name: "spawn".into(),
            summary: "look around".into(),
        },
        Frame::ChildTool {
            parent_id: "s1".into(),
            id: "c1".into(),
            name: "grep".into(),
            summary: "TODO".into(),
            phase: ChildPhase::Start,
            ok: None,
            tokens: None,
        },
        Frame::ChildTool {
            parent_id: "s1".into(),
            id: "c1".into(),
            name: "grep".into(),
            summary: "TODO".into(),
            phase: ChildPhase::Done,
            ok: Some(true),
            tokens: Some(77),
        },
        Frame::ChildText {
            parent_id: "s1".into(),
            text: "found two".into(),
        },
        Frame::TodosChanged {
            items: vec![Todo {
                content: "write the test".into(),
                ..Todo::default()
            }],
        },
        Frame::GoalChanged {
            goal: Some("ship it".into()),
        },
        Frame::GoalEvaluating { turn: 1 },
        Frame::GoalVerdict {
            verdict: GoalVerdictTag::NotYet,
            reason: "tests fail".into(),
            turns: 1,
            usage: Some(usage(10, 2)),
            evidence: Some(vec!["cargo test".into()]),
        },
        Frame::AsideResult {
            question: "why?".into(),
            text: "because".into(),
            usage: Some(usage(5, 1)),
        },
        Frame::AsideFailed {
            question: "how?".into(),
            reason: "offline".into(),
        },
        Frame::SessionTitled {
            usage: Some(usage(3, 1)),
            title: Some("fix the build".into()),
        },
        Frame::Retrying {
            attempt: 2,
            max: Some(5),
            reason: "overloaded".into(),
            delay_ms: Some(2_000),
            scope: Some(RetryScopeTag::Sample),
            status: Some(529),
            request_id: Some("req_1".into()),
            discarded_partial: false,
        },
        Frame::FallbackModel {
            model: "small".into(),
        },
        Frame::ModelChanged {
            model: "big".into(),
            previous: "small".into(),
            context_tokens: 1_500,
            context_window: 400_000,
        },
        Frame::ModelSwitchSkipped {
            reason: "turn failed".into(),
        },
        Frame::Notice {
            message: "plain notice".into(),
        },
        Frame::Cleared { count: 4 },
        Frame::Compacting { items: 9 },
        Frame::Compacted {
            degraded: false,
            usage: Some(usage(1_000, 200)),
            estimate: Some(30_000),
            focus: Some("the parser".into()),
        },
        Frame::FoldSkipped {
            reason: "too short".into(),
        },
        Frame::BudgetNotice {
            pct: 80,
            used_usd: 4.0,
            cap_usd: 5.0,
        },
        Frame::CacheWarm {
            usage: Some(usage(0, 0)),
            cost_usd: Some(0.01),
        },
        Frame::MemoryChanged {
            note: "use nextest".into(),
            date: "2026-12-04".into(),
            bytes: 20,
            path: "/m.md".into(),
        },
        Frame::JobStarted {
            id: Some("t4".into()),
            job: "j1".into(),
            pid: 42,
            command: "sleep 9".into(),
            detached: false,
        },
        Frame::JobDone {
            id: Some("t4".into()),
            job: "j1".into(),
            rc: "0".into(),
            secs: 9,
            stopped_by: None,
        },
        Frame::PlanPresented {
            summary: "two steps".into(),
            nodes: vec![Todo {
                content: "step one".into(),
                ..Todo::default()
            }],
            path: Some("/plan.md".into()),
        },
        Frame::PromptQueued,
        Frame::AskDenied {
            summary: "bash: make".into(),
        },
        Frame::QuestionNoHuman {
            header: "Pick one".into(),
            prompt: "which?".into(),
            options: Vec::new(),
        },
        Frame::Delegation {
            subagent_runs: 1,
            duplicate_work_paths: 0,
            false_completions: 0,
            usage: usage(1, 1),
            tool_calls: 2,
        },
        Frame::LedgerReport {
            sample_count: 1,
            overhead_p50_ns: 1,
            overhead_p99_ns: 2,
            max_rss_bytes: 3,
            phase_deltas: Vec::new(),
        },
        Frame::UnpricedModel {
            model: "local".into(),
        },
    ];
    let replays = [
        ReplayUpdate::ReplayGap { turns: 3 },
        ReplayUpdate::UserReplay {
            text: "earlier ask".into(),
            steer: false,
        },
        ReplayUpdate::UserReplay {
            text: "a steer".into(),
            steer: true,
        },
        ReplayUpdate::AssistantReplay {
            text: "earlier answer".into(),
        },
        ReplayUpdate::ToolReplay {
            id: "r1".into(),
            name: "read".into(),
            summary: "a.rs".into(),
            ok: true,
            lines: Some(2),
            bytes: Some(10),
        },
        ReplayUpdate::ShellReplay {
            command: "ls".into(),
            output: "a\n".into(),
            exit_code: Some(0),
            end: Some("exited".into()),
        },
    ];
    frames
        .iter()
        .map(|f| serde_json::to_value(f).unwrap())
        .chain(replays.iter().map(|r| serde_json::to_value(r).unwrap()))
        .collect()
}

fn server_reports() -> Vec<Value> {
    let reports = [
        AcpOnlyUpdate::MemoryReport {
            mode: "on".into(),
            path: "/m.md".into(),
            bytes: 20,
            cap: 4_000,
            entries: vec![MemoryEntryRow {
                date: "2026-12-04".into(),
                note: "use nextest".into(),
            }],
        },
        AcpOnlyUpdate::ContextReport {
            window: Some(400_000),
            rows: vec![ContextRow {
                kind: ContextKind::Messages,
                tokens: 1_200,
            }],
        },
        AcpOnlyUpdate::JobsReport {
            jobs: vec![JobRow {
                id: "j1".into(),
                pid: 42,
                command: "sleep 9".into(),
                started_ms: 1,
                detached: true,
                state: "done".into(),
                rc: Some("0".into()),
                secs: 9,
            }],
        },
        AcpOnlyUpdate::ChildrenReport {
            children: vec![ChildRow {
                id: "a1".into(),
                call_id: Some("s1".into()),
                agent_type: "explore".into(),
                summary: "look around".into(),
                started_ms: 1,
                background: true,
                isolated: false,
                state: "running".into(),
                ok: None,
                secs: 4,
            }],
        },
        AcpOnlyUpdate::PermissionsReport {
            mode: Some("ask".into()),
            plan: Some(false),
            rules: vec![RuleRow {
                kind: "allow".into(),
                source: "user".into(),
                text: "bash(ls)".into(),
            }],
            grants: vec![GrantRow {
                id: 1,
                tool: "bash".into(),
                text: "make".into(),
            }],
            hosts: vec![HostRow {
                host: "example.com".into(),
                allowed: true,
            }],
        },
        AcpOnlyUpdate::PermissionsForgot {
            target: "1".into(),
            grants: vec![GrantRow {
                id: 1,
                tool: "bash".into(),
                text: "make".into(),
            }],
            hosts: Vec::new(),
        },
        AcpOnlyUpdate::ConfigReloadFailed {
            reason: "bad toml".into(),
        },
    ];
    let mut out: Vec<Value> = reports
        .iter()
        .map(|r| serde_json::to_value(r).unwrap())
        .collect();
    out.push(json!({
        "type": "workflows_report",
        "runs": [{"name": "review", "status": "done", "tokens": 10, "elapsed_ms": 2000,
                  "phases": [{"title": "read", "agents": [{"status": "done"}, {"status": "failed"}]}]}],
    }));
    out.push(json!({
        "type": "config_reloaded", "ok": true, "sessionId": "s", "model": "m2",
        "mode": "ask", "plan": true, "contextWindow": 300_000,
        "skills": [{"name": "review", "description": "reads a diff"}], "workflows": [],
        "warnings": ["a warning"],
    }));
    out
}

fn standard_updates() -> Vec<Value> {
    vec![
        json!({"sessionUpdate": "current_mode_update", "currentModeId": "bypass"}),
        json!({"sessionUpdate": "usage_update", "used": 1_234, "size": 400_000}),
        json!({"sessionUpdate": "notice", "title": "a standard notice"}),
        json!({"sessionUpdate": "config_option_update", "configOptions": [
            {"id": "plan", "currentValue": true},
            {"id": "effort", "currentValue": "high"},
        ]}),
        json!({"sessionUpdate": "config_option_update", "configOptions": [],
               "_meta": {"hotl.dev/model": {"model": "huge", "previous": "big",
                                            "contextTokens": 2_000, "contextWindow": 500_000}}}),
    ]
}

fn feed(s: &mut State, line: Value, sent: &mut HashMap<u64, Sent>) {
    if let Some(msg) = decode_owned(line).and_then(|m| translate(m, sent)) {
        update(s, msg);
    }
}

fn run_session() -> State {
    let mut s = State::new(false, "m".into());
    let mut sent = HashMap::new();
    for frame in server_frames() {
        feed(
            &mut s,
            json!({"jsonrpc": "2.0", "method": "_hotl/session/update",
                   "params": {"sessionId": "s", "update": frame}}),
            &mut sent,
        );
    }
    for update in standard_updates() {
        feed(
            &mut s,
            json!({"jsonrpc": "2.0", "method": "session/update",
                   "params": {"sessionId": "s", "update": update}}),
            &mut sent,
        );
    }
    for (id, report) in (100..).zip(server_reports()) {
        sent.insert(
            id,
            Sent::Other {
                method: "_hotl/session/report",
            },
        );
        feed(
            &mut s,
            json!({"jsonrpc": "2.0", "id": id, "result": report}),
            &mut sent,
        );
    }
    s
}

fn digest(s: &State) -> Vec<String> {
    let mut out: Vec<String> = s
        .transcript
        .iter()
        .map(|item| match item {
            TranscriptItem::Notice { text } => format!("notice: {}", text.as_str()),
            TranscriptItem::Tool {
                id,
                name,
                summary,
                status,
                calls,
                children,
                child_text,
                progress,
                ..
            } => format!(
                "tool {id} {name} {summary:?} {status:?} {calls:?} {children:?} {child_text:?} {progress:?}"
            ),
            TranscriptItem::Assistant { text } => format!("assistant: {}", text.as_str()),
            TranscriptItem::Thinking { text } => format!("thinking: {}", text.as_str()),
            TranscriptItem::User { text } => format!("user: {}", text.as_str()),
            TranscriptItem::Steer { text, queued } => {
                format!("steer: {} {queued}", text.as_str())
            }
            TranscriptItem::Aside { question, text } => {
                format!("aside: {question} {}", text.as_str())
            }
            TranscriptItem::JobsReport(rows) => rows
                .iter()
                .map(|r| {
                    format!(
                        "job {} {} {:?} {} {} {}",
                        r.id, r.state, r.rc, r.secs, r.command, r.detached
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
            TranscriptItem::ChildrenReport(rows) => rows
                .iter()
                .map(|r| {
                    format!(
                        "child {} {} {} {:?} {} {} {}",
                        r.id, r.agent_type, r.state, r.ok, r.secs, r.summary, r.background
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
            other => format!("{other:?}"),
        })
        .collect();
    out.push(format!(
        "model {} mode {} plan {} effort {:?} window {} live {:?}",
        s.model, s.mode, s.plan, s.effort, s.context_window, s.live_context
    ));
    out.push(format!(
        "goal {:?} turns {} reason {:?} evidence {:?} evaluating {} goal usage {:?}",
        s.goal, s.goal_turns, s.goal_last_reason, s.goal_evidence, s.goal_evaluating, s.goal_usage
    ));
    out.push(format!(
        "todos {} jobs {} flags {} budget {:?} title {:?} compacting {} input {:?}",
        s.todos.len(),
        s.jobs_running,
        s.flag_count,
        s.budget,
        s.session_title,
        s.compacting,
        s.tool_input
    ));
    out.push(format!("retry {:?}", s.retry));
    out.push(format!(
        "usage {:?} line {:?}",
        s.session_usage, s.usage_line
    ));
    out.push(format!("skills {:?}", s.skills));
    out
}

#[test]
fn every_frame_the_server_writes_reads_the_same_way() {
    let got = digest(&run_session());
    let want: Vec<&str> = include_str!("frame_pins.txt").lines().collect();
    assert_eq!(got, want, "\n{}", got.join("\n"));
}

fn read_one(s: &mut State, frame: Value) -> String {
    update(s, Msg::Update(frame.into()));
    digest(s).swap_remove(s.transcript.len() - 1)
}

#[test]
fn a_frame_an_older_server_wrote_reads_as_it_did() {
    let mut s = State::new(false, "m".into());
    update(
        &mut s,
        Msg::Update(
            json!({"type": "tool_start", "id": "t1", "name": "read", "summary": "a"}).into(),
        ),
    );
    let got = read_one(&mut s, json!({"type": "tool_done", "id": "t1", "ok": true}));
    assert!(got.contains("lines: None, bytes: None"), "{got:?}");
    let got = read_one(
        &mut s,
        json!({"type": "retrying", "attempt": 3, "reason": "busy"}),
    );
    assert_eq!(got, "notice: retrying (attempt 3) — busy");
    assert_eq!(
        s.retry.as_ref().map(|r| (r.max, r.delay_ticks)),
        Some((None, None))
    );
    let got = read_one(&mut s, json!({"type": "compacted", "degraded": true}));
    assert_eq!(got, "notice: history folded — degraded");
    s.context_window = 123;
    let got = read_one(
        &mut s,
        json!({"type": "context_report", "rows": [{"kind": "messages", "tokens": 10}]}),
    );
    assert!(got.contains("window: 123"), "{got:?}");
    s.mode = "bypass".into();
    let got = read_one(
        &mut s,
        json!({"type": "permissions_report", "rules": [], "grants": [], "hosts": []}),
    );
    assert!(got.contains("mode: \"bypass\""), "{got:?}");
}

#[test]
fn a_frame_that_does_not_read_is_reported_by_kind() {
    let mut s = State::new(false, "m".into());
    let got = read_one(
        &mut s,
        json!({"type": "tool_done", "id": "t1", "ok": "yes"}),
    );
    assert_eq!(
        got,
        "notice: could not read the tool_done update the engine sent"
    );
    let got = read_one(&mut s, json!({"type": "jobs_report"}));
    assert_eq!(
        got,
        "notice: could not read the jobs_report update the engine sent"
    );
    let got = read_one(&mut s, json!({"type": "brand_new_kind", "x": 1}));
    assert_eq!(
        got,
        "notice: could not read the brand_new_kind update the engine sent"
    );
}
