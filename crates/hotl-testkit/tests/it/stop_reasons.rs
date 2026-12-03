//! 0030 Task 4: `MaxTokens` and `PauseTurn` must not fall into the done arm.
//! A truncated response silently accepted as a complete answer is the exact
//! opposite of what the stop reason means; the recovery is bounded
//! (`MAX_TOKENS_CONTINUE_MAX`) and the counter crosses compaction folds like
//! every other per-turn safety counter (T2-2).

use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::BoxStream;
use hotl_engine::{
    spawn_session, AskReply, EngineConfig, EngineEvent, Outcome, SessionDeps, SessionHandle,
};
use hotl_platform::SystemClock;
use hotl_provider::{Provider, ProviderError, SamplingRequest, ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Registry};
use hotl_types::{Entry, EntryPayload, Item, StopReason, SyntheticReason};
use serde_json::json;

/// Routes summarize requests (identified by the compaction system prompt) to
/// their own script; everything else goes to the scripted main provider.
struct Router {
    main: Arc<ScriptedProvider>,
    summarize: Arc<ScriptedProvider>,
}

impl Provider for Router {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        if req.system.contains("compress") {
            self.summarize.stream(req)
        } else {
            self.main.stream(req)
        }
    }
}

struct Session {
    handle: SessionHandle,
    dir: tempfile::TempDir,
    log_path: std::path::PathBuf,
}

fn session(provider: Arc<dyn Provider>, config: EngineConfig) -> Session {
    session_with_registry(provider, config, |_| Registry::builtin())
}

fn session_with_registry(
    provider: Arc<dyn Provider>,
    config: EngineConfig,
    registry: impl FnOnce(&std::path::Path) -> Registry,
) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Arc::new(registry(dir.path()));
    let log = SessionLog::create(dir.path(), &config.model, None, Masker::empty(), 0)
        .expect("session log");
    let log_path = log.path().to_path_buf();
    let handle = spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry,
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "test-system".into(),
        cwd: dir.path().to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config,
    });
    Session {
        handle,
        dir,
        log_path,
    }
}

/// Drive to the terminal outcome, allowing any asks along the way.
async fn run_to_done(s: &mut Session) -> Outcome {
    s.handle.prompt("go".into()).await;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(30), s.handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        match ev {
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(AskReply::Allow);
            }
            EngineEvent::TurnDone { outcome, .. } => return outcome,
            _ => {}
        }
    }
}

/// `SystemReminder` items whose text contains `needle`, counted in the RAW
/// log (append-only, so a compaction fold can never hide one). An empty
/// needle counts every reminder.
fn reminders_containing(path: &std::path::Path, needle: &str) -> usize {
    std::fs::read_to_string(path)
        .expect("read log")
        .lines()
        .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
        .filter(|e| {
            matches!(
                &e.payload,
                EntryPayload::Item {
                    item: Item::User {
                        text,
                        synthetic: Some(SyntheticReason::SystemReminder),
                        ..
                    },
                } if text.contains(needle)
            )
        })
        .count()
}

fn cut_off_reminders(path: &std::path::Path) -> usize {
    reminders_containing(path, "cut off")
}

/// [`ScriptedProvider::text_reply_with_stop`] with a chosen reported
/// input_tokens — the anchor (A12b) the engine's context estimate builds on.
fn text_with_stop_reporting(
    text: &str,
    stop: StopReason,
    input_tokens: u64,
) -> Vec<Result<StreamEvent, ProviderError>> {
    let mut script = ScriptedProvider::text_reply_with_stop(text, stop);
    if let Some(Ok(StreamEvent::Completed { usage, .. })) = script.last_mut() {
        usage.input_tokens = input_tokens;
    }
    script
}

#[tokio::test]
async fn max_tokens_truncation_injects_a_reminder_and_continues() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply_with_stop("partial", StopReason::MaxTokens),
        ScriptedProvider::text_reply("done"),
    ]));
    let mut s = session(provider.clone(), EngineConfig::default());

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    assert_eq!(cut_off_reminders(&s.log_path), 1);
}

#[tokio::test]
async fn max_tokens_with_complete_tool_calls_runs_the_tools() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    let file = s.dir.path().join("f.txt");
    std::fs::write(&file, "file body").expect("fixture");
    let path = file.to_str().expect("utf8 path");
    let mut tool_script = ScriptedProvider::tool_call("t1", "read", json!({ "path": path }));
    if let Some(Ok(StreamEvent::Completed { stop, .. })) = tool_script.last_mut() {
        // Complete tool call, but the stream hit the output cap after it.
        *stop = StopReason::MaxTokens;
    }
    provider.push_script(tool_script);
    provider.push_script(ScriptedProvider::text_reply("done"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    // The results are the natural continuation: the tool ran, no reminder.
    let replayed = hotl_store::replay(&s.log_path).expect("replay");
    let tool_ran = replayed.items.iter().any(|i| {
        matches!(i, Item::ToolResults { results }
            if results.iter().any(|r| !r.is_error && r.content.contains("file body")))
    });
    assert!(
        tool_ran,
        "the truncated sample's complete tool call must run"
    );
    assert_eq!(cut_off_reminders(&s.log_path), 0);
}

#[tokio::test]
async fn max_tokens_continuations_are_bounded() {
    let provider = Arc::new(ScriptedProvider::new(
        (1..=4)
            .map(|i| {
                ScriptedProvider::text_reply_with_stop(
                    &format!("partial {i}"),
                    StopReason::MaxTokens,
                )
            })
            .collect(),
    ));
    let mut s = session(provider.clone(), EngineConfig::default());

    let outcome = run_to_done(&mut s).await;

    // Three reminders, then the fourth truncated sample is accepted as done
    // rather than looping forever on an output the cap can't fit.
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "partial 4".into()
        }
    );
    assert_eq!(cut_off_reminders(&s.log_path), 3);
    assert_eq!(provider.request_count(), 4);
}

#[tokio::test]
async fn max_tokens_continues_survive_a_compaction_fold() {
    let main = Arc::new(ScriptedProvider::new(Vec::new()));
    let summarize = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("DIGEST"),
        ScriptedProvider::text_reply("DIGEST 2"),
    ]));
    let provider = Arc::new(Router {
        main: Arc::clone(&main),
        summarize,
    });
    // 650 arms speculation; 850 puts the NEXT request over the fold trigger —
    // same anchor arithmetic as `max_turns_is_enforced_across_a_compaction`.
    main.push_script(text_with_stop_reporting(
        "part 1",
        StopReason::MaxTokens,
        650,
    ));
    main.push_script(text_with_stop_reporting(
        "part 2",
        StopReason::MaxTokens,
        850,
    ));
    // Post-fold: a reset counter would grant three MORE reminders here.
    for i in 3..=8 {
        main.push_script(text_with_stop_reporting(
            &format!("part {i}"),
            StopReason::MaxTokens,
            100,
        ));
    }
    let mut s = session(
        provider,
        EngineConfig {
            context_window: 1000,
            ..Default::default()
        },
    );

    let outcome = run_to_done(&mut s).await;

    // continues spent: 2 pre-fold, 1 post-fold; the 4th truncated sample ends
    // the turn. A counter that reset at the fold would emit up to 5 reminders.
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "part 4".into()
        }
    );
    assert_eq!(
        cut_off_reminders(&s.log_path),
        3,
        "the recovery budget must cross the fold"
    );
}

#[tokio::test]
async fn pause_turn_resamples_without_a_reminder() {
    // The committed projection already ends with the paused assistant turn —
    // exactly the resume shape the API expects, so nothing is injected.
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply_with_stop("pausing", StopReason::PauseTurn),
        ScriptedProvider::text_reply("done"),
    ]));
    let mut s = session(provider.clone(), EngineConfig::default());

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    assert_eq!(reminders_containing(&s.log_path, ""), 0);
    assert_eq!(provider.request_count(), 2);
}

const CUT_OFF_TEXT: &str = "Not executed: this call's arguments were cut off before they were complete, so nothing was run. Send the call again in full. If the content is long, split it into several smaller calls.";
const AFTER_CUT_OFF_TEXT: &str = "Not executed (an earlier call in this reply was cut off).";

fn calls_with_cut_off(
    calls: &[(&str, &str, serde_json::Value, bool)],
    stop: StopReason,
) -> Vec<Result<StreamEvent, ProviderError>> {
    let mut script = vec![Ok(StreamEvent::Started { request_id: None })];
    let mut blocks = Vec::new();
    for (index, (id, name, input, cut)) in calls.iter().enumerate() {
        script.push(Ok(StreamEvent::BlockStart {
            index,
            kind: "tool_use".into(),
        }));
        if *cut {
            script.push(Ok(StreamEvent::ToolInputCutOff {
                id: (*id).to_string(),
            }));
        }
        script.push(Ok(StreamEvent::BlockEnd { index }));
        blocks.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
    }
    script.push(Ok(StreamEvent::Completed {
        stop,
        usage: hotl_types::TokenUsage {
            input_tokens: 10,
            output_tokens: 8,
            ..Default::default()
        },
        blocks,
    }));
    script
}

fn results_by_id(path: &std::path::Path) -> std::collections::HashMap<String, (String, bool)> {
    let replayed = hotl_store::replay(path).expect("replay");
    replayed
        .items
        .iter()
        .filter_map(|i| match i {
            Item::ToolResults { results } => Some(results.clone()),
            _ => None,
        })
        .flatten()
        .map(|r| (r.tool_use_id, (r.content, r.is_error)))
        .collect()
}

#[tokio::test]
async fn a_cut_off_write_is_not_executed() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    let target = s.dir.path().join("half.rs");
    let path = target.to_str().expect("utf8 path").to_string();
    provider.push_script(calls_with_cut_off(
        &[(
            "w1",
            "write",
            json!({"path": path, "content": "fn main() { println!(\"hel"}),
            true,
        )],
        StopReason::MaxTokens,
    ));
    provider.push_script(ScriptedProvider::text_reply("done"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    assert!(!target.exists(), "a cut-off write must not save anything");
    let results = results_by_id(&s.log_path);
    assert_eq!(results.get("w1"), Some(&(CUT_OFF_TEXT.to_string(), true)));
    assert_eq!(provider.request_count(), 2);
}

#[tokio::test]
async fn a_cut_off_call_under_plan_mode_is_not_run() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    s.handle.set_plan(true).await;
    let target = s.dir.path().join("half.rs");
    let path = target.to_str().expect("utf8 path").to_string();
    provider.push_script(calls_with_cut_off(
        &[(
            "w1",
            "write",
            json!({"path": path, "content": "fn ma"}),
            true,
        )],
        StopReason::MaxTokens,
    ));
    provider.push_script(ScriptedProvider::text_reply("done"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    assert!(!target.exists());
    assert_eq!(
        results_by_id(&s.log_path).get("w1"),
        Some(&(CUT_OFF_TEXT.to_string(), true))
    );
    assert_eq!(provider.request_count(), 2);
}

#[tokio::test]
async fn a_cut_off_report_result_records_nothing() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session_with_registry(provider.clone(), EngineConfig::default(), |dir| {
        let mut registry = Registry::builtin();
        registry.register(Box::new(hotl_tools::report_tool::ReportResultTool::new(
            dir.join("RESPONSE.json"),
        )));
        registry
    });
    provider.push_script(calls_with_cut_off(
        &[(
            "rr1",
            "report_result",
            json!({"outcome": "completed", "summary": "the parser is fi"}),
            true,
        )],
        StopReason::MaxTokens,
    ));
    provider.push_script(ScriptedProvider::text_reply("done"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    assert!(!s.dir.path().join("RESPONSE.json").exists());
    assert_eq!(
        results_by_id(&s.log_path).get("rr1"),
        Some(&(CUT_OFF_TEXT.to_string(), true))
    );
}

#[tokio::test]
async fn complete_calls_before_a_cut_off_call_still_run() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    let file = s.dir.path().join("f.txt");
    std::fs::write(&file, "file body").expect("fixture");
    let read_path = file.to_str().expect("utf8 path").to_string();
    let target = s.dir.path().join("half.rs");
    let write_path = target.to_str().expect("utf8 path").to_string();
    provider.push_script(calls_with_cut_off(
        &[
            ("r1", "read", json!({"path": read_path}), false),
            (
                "w1",
                "write",
                json!({"path": write_path, "content": "fn ma"}),
                true,
            ),
            ("r2", "read", json!({"path": read_path}), false),
        ],
        StopReason::ToolUse,
    ));
    provider.push_script(ScriptedProvider::text_reply("done"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    assert!(!target.exists());
    let results = results_by_id(&s.log_path);
    let (first, first_failed) = results.get("r1").expect("r1 result");
    assert!(!first_failed && first.contains("file body"), "{first}");
    assert_eq!(results.get("w1"), Some(&(CUT_OFF_TEXT.to_string(), true)));
    assert_eq!(
        results.get("r2"),
        Some(&(AFTER_CUT_OFF_TEXT.to_string(), true))
    );
    assert_eq!(provider.request_count(), 2);
}

#[tokio::test]
async fn four_cut_off_calls_in_a_row_end_the_turn() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    let target = s.dir.path().join("half.rs");
    let path = target.to_str().expect("utf8 path").to_string();
    for i in 1..=4 {
        provider.push_script(calls_with_cut_off(
            &[(
                &format!("w{i}"),
                "write",
                json!({"path": path, "content": "fn ma"}),
                true,
            )],
            StopReason::MaxTokens,
        ));
    }
    provider.push_script(ScriptedProvider::text_reply("never reached"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Error {
            message: "the model's tool call was cut off by the output-token limit 4 times in a row. Raise the output-token limit or ask for smaller steps.".into()
        }
    );
    assert_eq!(provider.request_count(), 4);
    assert!(!target.exists());
    let results = results_by_id(&s.log_path);
    for i in 1..=4 {
        assert_eq!(
            results.get(&format!("w{i}")),
            Some(&(CUT_OFF_TEXT.to_string(), true)),
            "every cut-off call is paired with its refusal"
        );
    }
}

const UNMATCHED_CUT_OFF_TEXT: &str = "Not executed (a call in this reply was cut off).";

#[tokio::test]
async fn a_refusal_with_a_cut_off_call_runs_nothing_and_ends_refused() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    let file = s.dir.path().join("f.txt");
    std::fs::write(&file, "file body").expect("fixture");
    let read_path = file.to_str().expect("utf8 path").to_string();
    let target = s.dir.path().join("half.rs");
    let write_path = target.to_str().expect("utf8 path").to_string();
    provider.push_script(calls_with_cut_off(
        &[
            ("r1", "read", json!({"path": read_path}), false),
            (
                "w1",
                "write",
                json!({"path": write_path, "content": "fn ma"}),
                true,
            ),
        ],
        StopReason::Refusal,
    ));
    provider.push_script(ScriptedProvider::text_reply("never reached"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(outcome, Outcome::Refused);
    assert_eq!(provider.request_count(), 1);
    assert!(!target.exists());
    let results = results_by_id(&s.log_path);
    assert_eq!(
        results.get("r1"),
        Some(&(UNMATCHED_CUT_OFF_TEXT.to_string(), true))
    );
    assert_eq!(results.get("w1"), Some(&(CUT_OFF_TEXT.to_string(), true)));
}

#[tokio::test]
async fn an_end_turn_with_a_cut_off_call_runs_nothing_and_ends_the_turn() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    let target = s.dir.path().join("half.rs");
    let path = target.to_str().expect("utf8 path").to_string();
    provider.push_script(calls_with_cut_off(
        &[(
            "w1",
            "write",
            json!({"path": path, "content": "fn ma"}),
            true,
        )],
        StopReason::EndTurn,
    ));
    provider.push_script(ScriptedProvider::text_reply("never reached"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(outcome, Outcome::Done { text: "".into() });
    assert_eq!(provider.request_count(), 1);
    assert!(!target.exists());
    let results = results_by_id(&s.log_path);
    assert_eq!(results.get("w1"), Some(&(CUT_OFF_TEXT.to_string(), true)));
}

#[tokio::test]
async fn a_cut_off_id_that_matches_no_call_refuses_the_whole_batch() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    let target = s.dir.path().join("whole.rs");
    let path = target.to_str().expect("utf8 path").to_string();
    let mut script = calls_with_cut_off(
        &[("w1", "write", json!({"path": path, "content": "x"}), false)],
        StopReason::ToolUse,
    );
    script.insert(
        1,
        Ok(StreamEvent::ToolInputCutOff {
            id: "nowhere".into(),
        }),
    );
    provider.push_script(script);
    provider.push_script(ScriptedProvider::text_reply("done"));

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    assert!(!target.exists());
    let results = results_by_id(&s.log_path);
    assert_eq!(
        results.get("w1"),
        Some(&(UNMATCHED_CUT_OFF_TEXT.to_string(), true))
    );
}

#[tokio::test]
async fn four_cut_off_calls_on_a_tool_use_stop_do_not_blame_the_output_token_limit() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let mut s = session(provider.clone(), EngineConfig::default());
    for i in 1..=4 {
        provider.push_script(calls_with_cut_off(
            &[(
                &format!("w{i}"),
                "write",
                json!({"path": "x.rs", "content": "fn ma"}),
                true,
            )],
            StopReason::ToolUse,
        ));
    }

    let outcome = run_to_done(&mut s).await;

    assert_eq!(
        outcome,
        Outcome::Error {
            message: "the model's tool call arrived cut off 4 times in a row. Ask for smaller steps, or check the model server.".into()
        }
    );
}

#[tokio::test]
async fn a_reply_with_no_finish_signal_says_what_to_do() {
    let mut script = ScriptedProvider::text_reply("half an answer");
    script.retain(|e| !matches!(e, Ok(StreamEvent::Completed { .. })));
    let mut s = session(
        Arc::new(ScriptedProvider::new(vec![script])),
        EngineConfig::default(),
    );
    match run_to_done(&mut s).await {
        Outcome::Error { message } => assert_eq!(
            message,
            "the model's reply ended early with no finish signal. Send the prompt again."
        ),
        other => {
            panic!("a reply with no finish signal must end the turn as an error, got {other:?}")
        }
    }
}
