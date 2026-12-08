use hotl_engine::Outcome;
use hotl_provider::ScriptedProvider;
use hotl_testkit::{tool_batch, Harness};
use hotl_types::{Item, SyntheticReason};
use serde_json::json;

use crate::engine_support::{cfg, cfg_with, dawdle_registry, is_steer, steered_tool_turn};

/// commit-protocol.md test matrix case 6: "Steer between pipelined
/// blocks → the steer is held per 72a6f1b, lands at the boundary after
/// the assistant blocks it did not see, and the normalized transcript
/// matches the same run in `Sync` mode."
#[hotl_test_macros::test]
async fn a_steer_between_pipelined_commits_lands_after_the_drained_batch() {
    let pipelined = steered_tool_turn(hotl_engine::AckMode::Pipelined).await;

    let items = pipelined.items();
    let results = items
        .iter()
        .position(|i| matches!(i, Item::ToolResults { .. }))
        .expect("the batch committed");
    let steer = items.iter().position(is_steer).expect("the steer landed");
    assert!(
        steer > results,
        "a steer must never precede the results it did not see: {items:#?}"
    );

    // …and the pipeline changed nothing about what the log says.
    let sync = steered_tool_turn(hotl_engine::AckMode::Sync).await;
    assert_eq!(pipelined.kinds(), sync.kinds());
    assert_eq!(
        pipelined.transcript(),
        sync.transcript(),
        "pipelining must not reorder entries"
    );
}

/// The revision's second counter assertion: "the same session driven
/// through `Sync` and `Pipelined` modes produces the same normalized
/// transcript". A mode switch can only move ids and timestamps, which
/// normalization already erases — anything else is a reordering.
#[hotl_test_macros::test]
async fn both_ack_modes_produce_the_same_normalized_transcript() {
    let run = |mode| async move {
        let mut h = Harness::with_registry(
            vec![
                ScriptedProvider::tool_call("t1", "dawdle", json!({})),
                ScriptedProvider::text_reply("waited, as asked"),
            ],
            cfg_with(mode),
            dawdle_registry(),
        );
        h.prompt_and_wait("take your time").await;
        h.transcript()
    };
    assert_eq!(
        run(hotl_engine::AckMode::Pipelined).await,
        run(hotl_engine::AckMode::Sync).await
    );
}

/// A multi-entry proposal is **one causal group**: one writer message,
/// one ack, and its items applied to the head whole or not at all (S2c).
/// So a held steer released at that ack can only land after the entire
/// group — there is no longer an instant where the first entry is
/// projected and its siblings are still in the writer's queue.
///
/// Task 9 wrote this against exactly that instant, which the group
/// closes structurally; it is kept, repurposed, because it still pins
/// the observable that instant used to break — the projection the next
/// request is built from agrees with the log, item for item, in the
/// log's order. That is the invariant, whichever mechanism holds it.
#[hotl_test_macros::test]
async fn a_steer_lands_after_a_whole_group_and_the_next_request_agrees_with_the_log() {
    let mut h = Harness::new(vec![], cfg());
    for sub in ["web", "api"] {
        let dir = h.dir().join(sub);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), format!("{sub} subproject rules")).unwrap();
        std::fs::write(dir.join("page.txt"), "content").unwrap();
    }
    // One batch, two fresh subdirs: tool results + two subdir-instruction
    // entries travel as ONE pipelined proposal.
    h.provider.push_script(tool_batch(&[
        (
            "t1",
            "read",
            json!({"path": h.dir().join("web/page.txt").to_str().unwrap()}),
        ),
        (
            "t2",
            "read",
            json!({"path": h.dir().join("api/page.txt").to_str().unwrap()}),
        ),
    ]));
    h.provider
        .push_script(ScriptedProvider::text_reply("read both"));
    h.steer_on_tool_start = Some("also check the README".into());
    let outcome = h.prompt_and_wait("read both pages").await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");

    // What the log says…
    let logged = h.items();
    let last_hint = logged
        .iter()
        .rposition(|i| {
            matches!(
                i,
                Item::User {
                    synthetic: Some(SyntheticReason::SubdirInstructions),
                    ..
                }
            )
        })
        .expect("both hints committed");
    let steer = logged.iter().position(is_steer).expect("the steer landed");
    assert!(
        steer > last_hint,
        "the steer is logged after the whole proposal: {logged:#?}"
    );

    // …and what the next sample was built from must agree with it, item
    // for item. A projection that ran ahead of the log would order these
    // differently even though both contain the same items.
    let requests = h.provider.requests();
    let sampled: Vec<Item> = requests[1].items.iter().map(|i| (**i).clone()).collect();
    assert_eq!(
        sampled.as_slice(),
        &logged[..sampled.len()],
        "the projection must be the log, in the log's order"
    );
}

/// The revision's first counter assertion, at the engine level, measured
/// against a real baseline rather than a bound that is true by accident:
/// the SAME session in `Sync` mode spends exactly one `sync_data` per
/// entry (queue depth 1, by construction), and `Pipelined` must beat it.
/// (The 3-entries-1-sync property itself is pinned deterministically in
/// hotl-store's
/// `a_queued_batch_syncs_once_and_acks_every_entry_with_its_own_offset`;
/// this is the end-to-end half, where the grouping is a real race against
/// a real writer thread.)
#[hotl_test_macros::test]
async fn a_multi_entry_pipelined_proposal_spends_fewer_syncs_than_sync_mode() {
    // One batch, two fresh subdirs: the tool-results entry plus two
    // subdir-instruction entries travel as ONE proposal — three entries
    // that a group commit collapses to one sync.
    async fn run(mode: hotl_engine::AckMode) -> (u64, u64) {
        let mut h = Harness::new(vec![], cfg_with(mode));
        for sub in ["web", "api"] {
            let dir = h.dir().join(sub);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("AGENTS.md"), format!("{sub} rules")).unwrap();
            std::fs::write(dir.join("page.txt"), "content").unwrap();
        }
        h.provider.push_script(tool_batch(&[
            (
                "t1",
                "read",
                json!({"path": h.dir().join("web/page.txt").to_str().unwrap()}),
            ),
            (
                "t2",
                "read",
                json!({"path": h.dir().join("api/page.txt").to_str().unwrap()}),
            ),
        ]));
        h.provider
            .push_script(ScriptedProvider::text_reply("read both"));
        let outcome = h.prompt_and_wait("read both pages").await;
        assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
        (h.fsync_count(), h.entries().len() as u64)
    }

    let (sync_syncs, sync_entries) = run(hotl_engine::AckMode::Sync).await;
    assert_eq!(
        sync_syncs, sync_entries,
        "without pipelining every entry pays its own fsync"
    );

    let (syncs, entries) = run(hotl_engine::AckMode::Pipelined).await;
    assert_eq!(entries, sync_entries, "the same session, the same log");
    assert!(
        syncs < sync_syncs,
        "group commit must beat the serial baseline: {syncs} syncs vs {sync_syncs} \
         for {entries} entries"
    );
}

/// commit-protocol.md §Causal groups (a), the revision's own counter
/// assertion: "the `Completed` boundary spends exactly one `sync_data`
/// (not two)". Both counts are deterministic — every commit here is one
/// writer message on an otherwise idle queue, so the only difference
/// between the modes is the boundary pair collapsing 2→1.
#[hotl_test_macros::test]
async fn the_completed_boundary_spends_one_sync_instead_of_two() {
    async fn run(mode: hotl_engine::AckMode) -> (u64, Vec<String>) {
        let mut h = Harness::new(vec![ScriptedProvider::text_reply("hi")], cfg_with(mode));
        let outcome = h.prompt_and_wait("say hi").await;
        assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
        (h.fsync_count(), h.kinds())
    }

    let (sync_syncs, sync_kinds) = run(hotl_engine::AckMode::Sync).await;
    assert_eq!(
        sync_kinds,
        ["header", "item", "item", "usage"],
        "the scenario is header + prompt + the Completed pair"
    );
    assert_eq!(
        sync_syncs, 4,
        "entry at a time: header, prompt, assistant, usage — one sync each"
    );

    let (syncs, kinds) = run(hotl_engine::AckMode::Pipelined).await;
    assert_eq!(kinds, sync_kinds, "the same session, the same log");
    assert_eq!(
        syncs, 3,
        "the assistant item and its usage are ONE causal group: 2 syncs become 1"
    );
}

/// commit-protocol.md test matrix case 6, extended to the boundary group:
/// a steer that arrives *inside* the sample window — after the request
/// went out, while the `Completed` group is still in flight — is held,
/// lands after the assistant item it could not have seen, and produces
/// the same normalized transcript as the same run in `Sync` mode.
///
/// This is the interleaving the boundary group creates: before S2c the
/// pair committed synchronously, so there was no window between "the
/// group was forwarded" and "the group is durable" for a steer to land
/// in. The hold now ends at the *settle*, and the released steer joins
/// the same published head as the group it followed.
#[hotl_test_macros::test]
async fn a_steer_inside_the_boundary_group_lands_after_the_assistant_item() {
    async fn run(mode: hotl_engine::AckMode) -> Harness {
        let mut h = Harness::with_paused_completion(
            vec![
                ScriptedProvider::text_reply("the reply"),
                ScriptedProvider::text_reply("the answer to the steer"),
            ],
            cfg_with(mode),
            std::time::Duration::from_millis(150),
        );
        h.steer_on_text_delta = Some("actually, do it differently".into());
        let outcome = h.prompt_and_wait("go").await;
        assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
        hotl_platform::testing::wait::until("the turn the steer earned to finish", || {
            let replies = h
                .items()
                .iter()
                .filter(|i| matches!(i, Item::Assistant { .. }))
                .count();
            replies == 2 && h.kinds().last().is_some_and(|k| k == "usage")
        })
        .await;
        h
    }

    let pipelined = run(hotl_engine::AckMode::Pipelined).await;
    let items = pipelined.items();
    let assistant = items
        .iter()
        .position(|i| matches!(i, Item::Assistant { .. }))
        .expect("the assistant item committed");
    let steer = items.iter().position(is_steer).expect("the steer landed");
    assert!(
        steer > assistant,
        "a steer must never precede the reply that could not have seen it: {items:#?}"
    );

    let sync = run(hotl_engine::AckMode::Sync).await;
    assert_eq!(
        pipelined.transcript(),
        sync.transcript(),
        "the boundary group must not reorder anything"
    );
}

#[hotl_test_macros::test]
#[ignore = "engine race handed to plan 0090: in Pipelined mode a steer sent before the prompt's own write is acknowledged is released at that acknowledgement, ahead of the assistant item"]
async fn a_steer_sent_before_the_prompt_is_acknowledged_lands_after_the_assistant_item() {
    let (mut h, gate) = Harness::with_gated_completion(
        vec![ScriptedProvider::text_reply("the reply")],
        cfg_with(hotl_engine::AckMode::Pipelined),
    );
    h.pause_writer(true);
    h.handle.prompt("go".into()).await;
    gate.entered().await;
    h.handle.steer("actually, do it differently".into()).await;
    h.commands_handled().await;
    h.pause_writer(false);
    gate.release();
    let outcome = h.wait_for_outcome().await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    let items = h.items();
    let assistant = items
        .iter()
        .position(|i| matches!(i, Item::Assistant { .. }))
        .expect("the assistant item committed");
    let steer = items.iter().position(is_steer).expect("the steer landed");
    assert!(
        steer > assistant,
        "a steer must never precede the reply that could not have seen it: {items:#?}"
    );
}
