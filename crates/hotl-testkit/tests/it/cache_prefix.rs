use hotl_engine::{EngineConfig, Outcome};
use hotl_provider::{SamplingRequest, ScriptedProvider};
use hotl_testkit::wire::{
    assert_marker_budget_and_ttl_order, assert_stable_cache_prefix, cache_prefix_breaks,
    count_markers, durable_wire_body, marker_positions, marker_ttls_in_prompt_order, parsed,
    MARKER_BUDGET,
};
use hotl_testkit::{tool_batch, Harness};
use hotl_tools::Registry;
use serde_json::json;

use crate::engine_support::{cfg, compacting_session, is_steer, steered_tool_turn};

// --- Task 6 (Phase 5): cross-request cache-prefix stability -------
//
// Byte-identity between two builds of the *same* request is not enough:
// the todo-marker bug this effort exists to close passed every such test,
// because both build paths marked the same wrong block. The claims below
// are about CONSECUTIVE requests — where markers land, and whether the
// next request can still see the entry the last one wrote.

/// An instant, permission-free, parallel-safe tool. The cache scenarios
/// need *wide* turns (many `tool_use` blocks, many `tool_result` blocks)
/// to reach a stride crossing at all, and `Dawdle`'s deliberate stall
/// would turn a four-turn scenario into a multi-second test for nothing.
struct Ping;

impl hotl_tools::Tool for Ping {
    fn name(&self) -> &'static str {
        "ping"
    }
    fn description(&self) -> &str {
        "answers immediately"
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
        Box::pin(async { hotl_tools::ToolOutcome::ok("pong") })
    }
}

fn ping_registry() -> Registry {
    let mut reg = Registry::builtin();
    reg.register(Box::new(Ping));
    reg
}

/// `turns` prompts, each one wide `ping` batch followed by a text reply.
/// Every call carries a distinct id and input so the doom detector has no
/// repeating signature to trip on.
async fn tool_heavy_session(
    turns: usize,
    calls: usize,
    cache_ttl: hotl_provider::CacheTtl,
) -> Harness {
    let ids: Vec<String> = (0..turns * calls).map(|n| format!("t{n}")).collect();
    let mut scripts = Vec::new();
    for turn in 0..turns {
        let batch: Vec<(&str, &str, serde_json::Value)> = (0..calls)
            .map(|i| {
                let n = turn * calls + i;
                (ids[n].as_str(), "ping", json!({ "n": n }))
            })
            .collect();
        scripts.push(tool_batch(&batch));
        scripts.push(ScriptedProvider::text_reply("acknowledged"));
    }
    let mut h = Harness::with_registry(
        scripts,
        EngineConfig { cache_ttl, ..cfg() },
        ping_registry(),
    );
    for turn in 0..turns {
        let outcome = h.prompt_and_wait(&format!("prompt {turn}")).await;
        assert!(
            matches!(outcome, Outcome::Done { .. }),
            "turn {turn}: {outcome:?}"
        );
    }
    h
}

/// The ordinary case, and the one the effort is *for*: a tool-heavy
/// session whose history outgrows the anchor stride several times over.
/// Every consecutive pair of requests keeps the durable prefix byte-stable
/// and every marker inside the lookback, so each sample reads the entry
/// the previous sample wrote instead of re-billing the history.
///
/// Driven at the interactive 1h TTL — the mode this effort ships for
/// `hotl tui`/`acp`, and the only one that makes the TTL-ordering claim
/// non-vacuous (under `FiveMinutes` every marker renders plain).
///
/// Twelve calls per batch, not three: a turn has to grow the history by
/// more than the lookback for claim 4 to have teeth at all. At this width,
/// deleting the rolling anchors fails the assertion; at a narrow width the
/// latest marker alone would still land inside the lookback and the suite
/// would pass a session that re-bills its whole history.
#[hotl_test_macros::test]
async fn normal_turns_grow_the_prefix_byte_stably() {
    let h = tool_heavy_session(3, 12, hotl_provider::CacheTtl::OneHour).await;
    let requests = h.provider.requests();
    assert_eq!(
        requests.len(),
        6,
        "three turns, two samples each — every speculative dispatch adopted"
    );
    assert_stable_cache_prefix(&requests);

    // Non-vacuous: the history really did outgrow the stride, so rolling
    // anchors exist, the budget is actually spent, and 1h reached the wire.
    let last = parsed(&hotl_provider_anthropic::wire_body(
        requests.last().expect("requests"),
    ));
    let marked = marker_positions(&last);
    assert!(
        marked.len() >= 2,
        "the fixture must produce at least one anchor besides the latest \
         marker, else claim 4 is trivial: {marked:?}"
    );
    assert_eq!(
        count_markers(&last),
        MARKER_BUDGET,
        "the deepest request spends the whole budget: {last:#}"
    );
    assert!(
        marker_ttls_in_prompt_order(&last)
            .iter()
            .any(|t| t.as_deref() == Some("1h")),
        "OneHour must actually reach the wire"
    );
}

/// A completed todo, so the reminder renders (the list is non-empty) while
/// the TodoGate — a different subsystem, with its own tests — never fires
/// and never adds samples this scenario would have to script for.
fn done_todo(content: &str) -> hotl_types::Todo {
    hotl_types::Todo {
        content: content.into(),
        status: hotl_types::TodoStatus::Completed,
        active_form: None,
        ..Default::default()
    }
}

/// The live billing bug, stated across requests. The `<todos>` reminder's
/// bytes change whenever the list is edited; the original bug marked it,
/// so every edit wrote a cache entry nothing ever read and re-billed the
/// whole history at write price. With the reminder in the ephemeral tail
/// the durable prefix is unmoved by any of it: no list → a list → an
/// edited list changes only the appended, unmarked tail message.
#[hotl_test_macros::test]
async fn todos_toggle_keeps_prefix_bytes_identical() {
    let mut h = Harness::with_registry(
        vec![
            ScriptedProvider::text_reply("no list yet"),
            ScriptedProvider::text_reply("list noted"),
            ScriptedProvider::text_reply("list edited"),
        ],
        cfg(),
        ping_registry(),
    );
    let first = h.prompt_and_wait("first").await;
    assert!(matches!(first, Outcome::Done { .. }), "turn 1: {first:?}");
    h.handle.set_todos(vec![done_todo("write the suite")]).await;
    let second = h.prompt_and_wait("second").await;
    assert!(matches!(second, Outcome::Done { .. }), "turn 2: {second:?}");
    h.handle
        .set_todos(vec![
            done_todo("write the suite"),
            done_todo("sweep the docs"),
        ])
        .await;
    let third = h.prompt_and_wait("third").await;
    assert!(matches!(third, Outcome::Done { .. }), "turn 3: {third:?}");

    let requests = h.provider.requests();
    assert_eq!(requests.len(), 3, "one sample per turn");
    assert_stable_cache_prefix(&requests);

    // Non-vacuous: three genuinely different tails — absent, then two
    // different renders of the same reminder.
    assert!(requests[0].ephemeral_tail.is_empty(), "no list yet");
    assert_eq!(requests[1].ephemeral_tail.len(), 1);
    assert_eq!(requests[2].ephemeral_tail.len(), 1);
    assert_ne!(
        requests[1].ephemeral_tail, requests[2].ephemeral_tail,
        "the fixture must actually edit the list"
    );

    for (i, req) in requests.iter().enumerate() {
        let full = parsed(&hotl_provider_anthropic::wire_body(req));
        let durable = durable_wire_body(req);
        let full_msgs = full["messages"].as_array().expect("messages");
        let durable_msgs = durable["messages"].as_array().expect("messages");
        // The durable region, markers included, is untouched by the tail.
        assert_eq!(
            full_msgs[..durable_msgs.len()],
            durable_msgs[..],
            "request {i}: the tail disturbed a durable byte or a marker"
        );
        // …and nothing after it carries a marker.
        for msg in &full_msgs[durable_msgs.len()..] {
            for block in msg["content"].as_array().expect("content") {
                assert!(
                    block.get("cache_control").is_none(),
                    "request {i}: the ephemeral tail carries a marker: {block:#}"
                );
            }
        }
    }
}

/// A steer landing at a sample boundary is an **append**, not a rewrite:
/// the cancelled speculative request is a strict prefix of the sequential
/// rebuild that replaces it, so no cache entry the session already wrote
/// is orphaned by the interruption.
#[hotl_test_macros::test]
async fn steer_injection_appends_without_prefix_break() {
    let h = steered_tool_turn(hotl_engine::AckMode::Pipelined).await;
    let requests = h.provider.requests();
    assert_eq!(
        requests.len(),
        3,
        "the first sample, the cancelled speculation, and the rebuild"
    );
    assert_stable_cache_prefix(&requests);

    // Non-vacuous: the steer really did land, and it landed as an append.
    let speculative = &requests[1];
    let rebuilt = requests.last().expect("requests");
    assert!(
        rebuilt.items.iter().any(is_steer),
        "the steer must reach the rebuilt request: {:#?}",
        rebuilt.items
    );
    assert!(
        speculative.items.len() < rebuilt.items.len(),
        "the rebuild must be strictly longer than the speculation it replaced"
    );
    assert_eq!(
        speculative.items[..],
        rebuilt.items[..speculative.items.len()],
        "the speculative request must be a prefix of its rebuild, byte for byte"
    );
}

/// Compaction is the ONE place the durable prefix is allowed to change out
/// from under the cache: the fold rewrites history, so the entries behind
/// it are dead by construction. What must survive is the *prefix* segment
/// — system + tools, sealed by the system marker — since that is the part
/// a fold does not touch and the part most expensive to rebuild.
#[hotl_test_macros::test]
async fn compaction_is_the_single_sanctioned_discontinuity() {
    let h = compacting_session().await;
    let all = h.provider.requests();
    // The summarize call is its own tiny conversation on the cache-off
    // path; the session's own requests are what the prefix claim is about.
    let session: Vec<SamplingRequest> = all
        .iter()
        .filter(|r| r.cache != hotl_provider::CachePolicy::Off)
        .cloned()
        .collect();
    assert_eq!(
        session.len(),
        3,
        "two samples before the fold, one continuation after"
    );
    for (i, req) in session.iter().enumerate() {
        assert_marker_budget_and_ttl_order(req, &format!("session request {i}"));
    }
    assert_eq!(
        cache_prefix_breaks(&session),
        vec![1],
        "exactly one discontinuity, and it is the fold"
    );

    let before = parsed(&hotl_provider_anthropic::wire_body(&session[1]));
    let after = parsed(&hotl_provider_anthropic::wire_body(&session[2]));
    assert_eq!(
        before["system"], after["system"],
        "the system segment — and so the entry the system marker wrote — \
         must survive the fold byte for byte"
    );
    assert_eq!(before["tools"], after["tools"], "tools must survive too");
    assert_eq!(
        after["system"][0]["cache_control"]["type"], "ephemeral",
        "…and the continuation must still mark it"
    );
}

/// `CachePolicy::Off` is a policy, not a hint. The compaction summarize
/// call is the production path that uses it: a one-shot conversation that
/// will never be sampled against again, so a marker on it would be a write
/// nothing can ever read.
#[hotl_test_macros::test]
async fn cache_off_paths_emit_zero_markers() {
    let h = compacting_session().await;
    let all = h.provider.requests();
    let off: Vec<&SamplingRequest> = all
        .iter()
        .filter(|r| r.cache == hotl_provider::CachePolicy::Off)
        .collect();
    assert_eq!(
        off.len(),
        1,
        "this scenario has exactly one cache-off path: the summarize call"
    );
    assert!(
        off[0].system.contains("compress"),
        "…and it is the summarize call: {}",
        off[0].system
    );
    let body = hotl_provider_anthropic::wire_body(off[0]);
    assert!(
        !body.to_string().contains("cache_control"),
        "a cache-off request must put no marker on the wire: {body:#}"
    );
    // Non-vacuous: the same run's session requests do mark.
    assert!(
        all.iter()
            .any(|r| count_markers(&parsed(&hotl_provider_anthropic::wire_body(r))) > 0),
        "the fixture must also exercise the marking path"
    );
}
