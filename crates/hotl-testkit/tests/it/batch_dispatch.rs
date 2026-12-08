use std::sync::Arc;

use hotl_engine::Outcome;
use hotl_provider::ScriptedProvider;
use hotl_testkit::{tool_batch, Harness};
use hotl_tools::Registry;
use hotl_types::Item;
use serde_json::json;

use crate::engine_support::cfg;

/// A concurrency probe: each call bumps a shared running-counter and
/// records the high-water mark, then waits (bounded) for the mark to hit
/// 2. Overlapping calls drive the mark to 2; serial execution never does.
/// The mark is monotonic, so a fast partner can't be missed between
/// polls, and no cross-call state survives a timeout (unlike a barrier).
struct OverlapProbe {
    safe: bool,
    running: Arc<std::sync::atomic::AtomicUsize>,
    peak: Arc<std::sync::atomic::AtomicUsize>,
}

impl hotl_tools::Tool for OverlapProbe {
    fn name(&self) -> &'static str {
        "probe"
    }
    fn description(&self) -> &str {
        "waits for a partner call"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn permission(&self, _: &serde_json::Value) -> hotl_tools::Permission {
        hotl_tools::Permission::None
    }
    fn parallel_safe(&self) -> bool {
        self.safe
    }
    fn run<'a>(
        &'a self,
        _input: serde_json::Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, hotl_tools::ToolOutcome> {
        use std::sync::atomic::Ordering;
        Box::pin(async move {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            let mut saw_partner = self.peak.load(Ordering::SeqCst) >= 2;
            for _ in 0..50 {
                if saw_partner {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                saw_partner = self.peak.load(Ordering::SeqCst) >= 2;
            }
            self.running.fetch_sub(1, Ordering::SeqCst);
            if saw_partner {
                hotl_tools::ToolOutcome::ok("overlapped")
            } else {
                hotl_tools::ToolOutcome::err("did not overlap")
            }
        })
    }
}

fn probe_registry(safe: bool) -> Registry {
    let mut reg = Registry::builtin();
    reg.register(Box::new(OverlapProbe {
        safe,
        running: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        peak: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }));
    reg
}

#[hotl_test_macros::test]
async fn parallel_safe_calls_in_one_batch_overlap() {
    let mut h = Harness::with_registry(
        vec![
            tool_batch(&[("t1", "probe", json!({})), ("t2", "probe", json!({}))]),
            ScriptedProvider::text_reply("both ran"),
        ],
        cfg(),
        probe_registry(true),
    );
    let outcome = h.prompt_and_wait("probe twice").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "both ran".into()
        }
    );
    let items = h.items();
    let Item::ToolResults { results } = &items[2] else {
        panic!("expected results, got {items:#?}")
    };
    // Both calls passed the barrier — they ran concurrently…
    assert!(
        results
            .iter()
            .all(|r| !r.is_error && r.content == "overlapped"),
        "{results:?}"
    );
    // …and the paired results keep assistant source order.
    let ids: Vec<_> = results.iter().map(|r| r.tool_use_id.as_str()).collect();
    assert_eq!(ids, ["t1", "t2"]);
}

#[hotl_test_macros::test]
async fn unsafe_calls_in_one_batch_stay_serial() {
    let mut h = Harness::with_registry(
        vec![
            tool_batch(&[("t1", "probe", json!({})), ("t2", "probe", json!({}))]),
            ScriptedProvider::text_reply("done"),
        ],
        cfg(),
        probe_registry(false),
    );
    let outcome = h.prompt_and_wait("probe twice").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "done".into()
        }
    );
    let items = h.items();
    let Item::ToolResults { results } = &items[2] else {
        panic!("expected results, got {items:#?}")
    };
    // Neither call may see the other running: both time out at the barrier.
    assert!(
        results
            .iter()
            .all(|r| r.is_error && r.content.contains("did not overlap")),
        "{results:?}"
    );
}
