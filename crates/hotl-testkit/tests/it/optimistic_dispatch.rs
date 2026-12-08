use hotl_engine::Outcome;
use hotl_provider::{SamplingRequest, ScriptedProvider};
use hotl_testkit::wire::{durable_wire_body, marker_positions};
use hotl_testkit::{tool_batch, Harness};
use hotl_types::Item;
use serde_json::json;

use crate::engine_support::{
    anchored_history, cfg_with, dawdle_registry, steered_tool_turn, without_moim,
};

/// A path-free tool round trip, so two runs in two tempdirs produce
/// byte-identical histories (a path in a tool input would differ per
/// run for reasons that have nothing to do with adoption).
///
/// The batch is two calls wide on purpose: with a single `tool_result` the
/// batch's only block *is* the latest marker, and a stride crossing that
/// lands on it is deduped away — there would be no new anchor for the two
/// build paths to disagree about. See [`anchored_history`].
async fn dawdle_then_reply(mode: hotl_engine::AckMode) -> Harness {
    let mut h = Harness::with_items_and_registry(
        vec![
            tool_batch(&[("t1", "dawdle", json!({})), ("t2", "dawdle", json!({}))]),
            ScriptedProvider::text_reply("done"),
        ],
        cfg_with(mode),
        anchored_history(),
        dawdle_registry(),
    );
    let outcome = h.prompt_and_wait("go").await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    h
}

/// [`dawdle_then_reply`] with a live ephemeral tail. The todo is
/// **completed** on purpose: the reminder renders (the list is non-empty)
/// but the TodoGate never fires, so the script still needs exactly the two
/// samples adoption is measured over.
async fn dawdle_then_reply_with_todos(mode: hotl_engine::AckMode) -> Harness {
    let mut h = Harness::with_items_and_registry(
        vec![
            tool_batch(&[("t1", "dawdle", json!({})), ("t2", "dawdle", json!({}))]),
            ScriptedProvider::text_reply("done"),
        ],
        cfg_with(mode),
        anchored_history(),
        dawdle_registry(),
    );
    h.handle
        .set_todos(vec![hotl_types::Todo {
            content: "already done".into(),
            status: hotl_types::TodoStatus::Completed,
            active_form: None,
            ..Default::default()
        }])
        .await;
    let outcome = h.prompt_and_wait("go").await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    h
}

/// Rolling anchors in a request's plan: every marker in the durable body
/// except the deepest, which is always `latest`.
fn anchor_count(req: &SamplingRequest) -> usize {
    marker_positions(&durable_wire_body(req))
        .len()
        .saturating_sub(1)
}

/// The anchor half of case 9's fixture, asserted rather than assumed: the
/// first request already carries a rolling anchor, and the turn's tool
/// batch crosses the next stride boundary, so the second request carries
/// an anchor the first did not. Without both, "the adopted request equals
/// the rebuild" is a claim about a history with no anchors in it.
///
/// Only applies to fixtures whose batch is **at least two calls wide** —
/// see [`dawdle_then_reply`]. With a one-call batch the single
/// `tool_result` block is itself `latest`, a crossing landing on it is
/// deduped away, and no new anchor appears; assert
/// [`anchor_count`] directly on such a fixture instead.
fn assert_the_speculated_tail_crossed_an_anchor(requests: &[SamplingRequest]) {
    let first = marker_positions(&durable_wire_body(&requests[0]));
    let second = marker_positions(&durable_wire_body(&requests[1]));
    assert!(
        anchor_count(&requests[0]) >= 1,
        "the seeded history must already have a rolling anchor: {first:?}"
    );
    assert!(
        anchor_count(&requests[1]) > anchor_count(&requests[0]),
        "the speculated tail must cross a stride boundary — a NEW anchor, \
         not merely a new latest: {first:?} -> {second:?}"
    );
}

/// commit-protocol.md test matrix case 9 (MANDATORY): "under leaf
/// equality, the adopted speculative request's bytes equal the
/// sequentially rebuilt request's, byte for byte".
///
/// The two runs are the same scenario in the two ack modes: `Pipelined`
/// dispatches the second sample optimistically at the boundary and adopts
/// it (proved by the request count — a refusal would show up as a third,
/// rebuilt request), `Sync` issues no ticket and so never speculates,
/// which makes its second request the sequential rebuild by construction.
///
/// Both levels the brief asks for: the `SamplingRequest` the engine
/// hands the provider, and the JSON body a real dialect puts on the wire.
#[hotl_test_macros::test]
async fn an_adopted_request_is_byte_identical_to_the_sequential_rebuild() {
    let adopted_run = dawdle_then_reply(hotl_engine::AckMode::Pipelined).await;
    let sequential_run = dawdle_then_reply(hotl_engine::AckMode::Sync).await;

    let adopted = adopted_run.provider.requests();
    let sequential = sequential_run.provider.requests();
    assert_eq!(
        adopted.len(),
        2,
        "the optimistic dispatch WAS adopted: a refusal would rebuild, making three"
    );
    assert_eq!(sequential.len(), 2, "Sync mode never speculates");
    // Anchors are in play on both paths — see the helper for why that is
    // what makes the byte-identity claim load-bearing rather than trivial.
    assert_the_speculated_tail_crossed_an_anchor(&adopted);
    assert_the_speculated_tail_crossed_an_anchor(&sequential);

    // The speculative sample IS the next prefix (0045 D1): same routing
    // key as the sample it followed, so it lands on the same cache shard.
    assert!(adopted[0].cache_key.is_some());
    assert_eq!(adopted[0].cache_key, adopted[1].cache_key);

    // Level 1: the request the engine hands the provider.
    assert_eq!(
        format!("{:?}", without_moim(&adopted[1])),
        format!("{:?}", without_moim(&sequential[1])),
        "the adopted request must equal the sequential rebuild"
    );

    // Level 2: the provider-serialized body — the actual bytes.
    assert_eq!(
        hotl_provider_anthropic::wire_body(&without_moim(&adopted[1])),
        hotl_provider_anthropic::wire_body(&without_moim(&sequential[1])),
        "…and so must the wire body built from it"
    );

    // MOIM itself is regenerated on both paths and still numbers the
    // sample it actually belongs to — the speculative build is one
    // sample ahead of the sample it was built during.
    for req in [&adopted[1], &sequential[1]] {
        let moim = req.turn_context.as_deref().expect("MOIM attached");
        assert!(moim.contains("sample=\"2\""), "was: {moim}");
    }
}

/// Case 9 again, now with a live ephemeral tail — the half the split adds.
///
/// `Turn::predicted_snapshot` *carries* the tail rather than re-deriving
/// it; if that carry were wrong (dropped, duplicated, or folded back into
/// `items`) the adopted request would stop matching the sequential rebuild
/// here, and only here. Also pins the structural guarantee the later
/// breakpoint planner is built on: `items` is durable-only on BOTH paths.
#[hotl_test_macros::test]
async fn an_adopted_request_with_an_ephemeral_tail_still_equals_the_rebuild() {
    let adopted_run = dawdle_then_reply_with_todos(hotl_engine::AckMode::Pipelined).await;
    let sequential_run = dawdle_then_reply_with_todos(hotl_engine::AckMode::Sync).await;

    let adopted = adopted_run.provider.requests();
    let sequential = sequential_run.provider.requests();
    assert_eq!(adopted.len(), 2, "the optimistic dispatch WAS adopted");
    assert_eq!(sequential.len(), 2, "Sync mode never speculates");
    assert_the_speculated_tail_crossed_an_anchor(&adopted);

    // Non-vacuous: there really is an ephemeral tail on both paths.
    for req in [&adopted[1], &sequential[1]] {
        assert_eq!(
            req.ephemeral_tail.len(),
            1,
            "fixture: the todo reminder must be live"
        );
        assert!(
            !req.items.iter().any(|i| matches!(
                &**i,
                Item::User {
                    synthetic: Some(hotl_types::SyntheticReason::Todos),
                    ..
                }
            )),
            "`items` must stay durable-only: {:#?}",
            req.items
        );
    }

    assert_eq!(
        format!("{:?}", without_moim(&adopted[1])),
        format!("{:?}", without_moim(&sequential[1])),
        "the adopted request must equal the sequential rebuild"
    );
    assert_eq!(
        hotl_provider_anthropic::wire_body(&without_moim(&adopted[1])),
        hotl_provider_anthropic::wire_body(&without_moim(&sequential[1])),
        "…and so must the wire body built from it"
    );
}

/// The mispredict half of case 9: "the mispredict path (a steer at the
/// boundary) cancels without emitting an entry, without a `Failed`
/// outcome, and produces the same transcript as the sequential path."
#[hotl_test_macros::test]
async fn a_mispredicted_speculation_cancels_without_a_trace() {
    let mispredicted = steered_tool_turn(hotl_engine::AckMode::Pipelined).await;

    assert_eq!(
        mispredicted.provider.request_count(),
        3,
        "the mispredict costs exactly one cancelled request, and nothing else"
    );
    // Un-adopted deltas are ephemeral: they die before any proposal, so
    // they never reach the surface. The scripted reply emits exactly one
    // TextDelta — seeing two would mean the cancelled stream leaked.
    let deltas = mispredicted
        .seen
        .iter()
        .filter(|e| e.starts_with("TextDelta("))
        .count();
    assert_eq!(
        deltas, 1,
        "an un-adopted stream's deltas must never be forwarded: {:?}",
        mispredicted.seen
    );
    // Cancelled ≠ Failed: cancelling an un-adopted stream is not a turn
    // outcome and produces no entry — "not even a `cancelled` one".
    assert!(
        !mispredicted.kinds().iter().any(|k| k == "cancelled"),
        "kinds: {:?}",
        mispredicted.kinds()
    );

    // The mispredict path must be exercised WITH rolling anchors present,
    // or it proves nothing about the planner. `steered_tool_turn`'s
    // `anchored_history` seed is what supplies them, and nothing else in
    // this test would fail if that seed shrank — so say it here.
    //
    // `assert_the_speculated_tail_crossed_an_anchor` does NOT fit this
    // fixture: its batch is a single `dawdle` call, so the one
    // `tool_result` block *is* `latest` and the crossing that lands on it
    // is deduped away — both requests carry exactly one anchor, and the
    // helper's "strictly more anchors" half would fail. The claim here is
    // only that anchors exist at all.
    let reqs = mispredicted.provider.requests();
    for (label, req) in [
        ("the cancelled speculation", &reqs[1]),
        ("its sequential rebuild", &reqs[2]),
    ] {
        assert!(
            anchor_count(req) >= 1,
            "{label} must plan over a history that already has a rolling \
             anchor: {:?}",
            marker_positions(&durable_wire_body(req))
        );
    }

    // …and the transcript is the one a never-speculated run produces.
    let sequential = steered_tool_turn(hotl_engine::AckMode::Sync).await;
    assert_eq!(
        sequential.provider.request_count(),
        2,
        "Sync mode never speculates, so it never mispredicts"
    );
    assert!(
        anchor_count(&sequential.provider.requests()[1]) >= 1,
        "the never-speculated rebuild plans over the same anchored history"
    );
    assert_eq!(mispredicted.transcript(), sequential.transcript());
}
