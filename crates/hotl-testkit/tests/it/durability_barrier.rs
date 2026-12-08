use std::sync::Arc;

use hotl_engine::Outcome;
use hotl_provider::ScriptedProvider;
use hotl_testkit::{tool_batch, Harness};
use hotl_tools::Registry;
use hotl_types::Item;
use serde_json::json;

use crate::engine_support::cfg;

/// A tool that reports how much of the session log was on disk at the
/// moment it ran — barrier (a)'s only observable: "no external side
/// effect until the `tool_use` blocks that caused it are durable".
struct LogWatcher(Arc<std::sync::Mutex<Option<std::path::PathBuf>>>);

impl hotl_tools::Tool for LogWatcher {
    fn name(&self) -> &'static str {
        "watch_log"
    }
    fn description(&self) -> &str {
        "counts durable log lines"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn permission(&self, _: &serde_json::Value) -> hotl_tools::Permission {
        hotl_tools::Permission::None
    }
    fn read_only(&self) -> bool {
        true
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn run<'a>(
        &'a self,
        _input: serde_json::Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, hotl_tools::ToolOutcome> {
        let path = self.0.lock().expect("log path").clone();
        Box::pin(async move {
            match path.and_then(|p| std::fs::read_to_string(p).ok()) {
                Some(text) => hotl_tools::ToolOutcome::ok(text.lines().count().to_string()),
                None => hotl_tools::ToolOutcome::err("no log"),
            }
        })
    }
}

async fn watched_batch(calls: &[(&str, &str, serde_json::Value)]) -> Vec<String> {
    // The registry has to exist before the session log does, so the tool
    // is handed a cell the harness fills in once the log is created.
    let cell = Arc::new(std::sync::Mutex::new(None));
    let mut registry = Registry::builtin();
    registry.register(Box::new(LogWatcher(cell.clone())));
    let mut h = Harness::with_registry(
        vec![tool_batch(calls), ScriptedProvider::text_reply("done")],
        cfg(),
        registry,
    );
    *cell.lock().unwrap() = Some(h.log_path().to_path_buf());
    let outcome = h.prompt_and_wait("watch the log").await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    let items = h.items();
    let Item::ToolResults { results } = items
        .iter()
        .find(|i| matches!(i, Item::ToolResults { .. }))
        .expect("results")
    else {
        unreachable!()
    };
    results.iter().map(|r| r.content.clone()).collect()
}

/// commit-protocol.md §Pipelined commits barrier (a): "no external side
/// effect until the `tool_use` blocks that caused it are durable … and it
/// holds on the inline single-tool execution path exactly as it does on
/// the spawned batch path". By the time a call runs, every entry this
/// turn committed — header, prompt, assistant blocks, usage — is on
/// disk, and the turn holds no unresolved ticket.
#[hotl_test_macros::test]
async fn the_inline_tool_path_dispatches_only_behind_the_durability_barrier() {
    let seen = watched_batch(&[("t1", "watch_log", json!({}))]).await;
    assert_eq!(
        seen,
        vec!["4".to_string()],
        "header + prompt + assistant + usage must all be durable before the call runs"
    );
}

#[hotl_test_macros::test]
async fn the_batch_tool_path_dispatches_only_behind_the_durability_barrier() {
    let seen = watched_batch(&[
        ("t1", "watch_log", json!({})),
        ("t2", "watch_log", json!({})),
    ])
    .await;
    assert_eq!(seen, vec!["4".to_string(), "4".to_string()]);
}
