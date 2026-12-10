use super::COMPACT_SUMMARIZE_TIMEOUT;
use super::{
    awaiting_tool_results, close_dangling_batches, commit_prepared, fold_images, fold_into,
    pair_tool_results, push_or_fold_steer, summarize_bounded, Actor, Head, HeldSteer, Pipeline,
    ProjectionHead, Resolution, SharedDeps, FOLD_MARK, HELD_BYTES_MAX, HELD_IMAGE_B64_MAX,
};

fn notice(text: String) -> crate::SessionCmd {
    crate::SessionCmd::Notify {
        text,
        synthetic: hotl_types::SyntheticReason::BackgroundJob,
        key: None,
        charge: None,
    }
}

fn notice_text(cmd: crate::SessionCmd) -> String {
    match cmd {
        crate::SessionCmd::Notify { text, .. } => text,
        _ => panic!("only notices were sent"),
    }
}

#[hotl_test_macros::test]
async fn commands_an_actor_sends_itself_arrive_in_the_order_sent() {
    let (outside, rx) = tokio::sync::mpsc::channel::<crate::SessionCmd>(2);
    let mut inbox = super::Inbox::new(rx);
    let sent = 200;
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(sent));
    let line = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let overlaps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let arrivals = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread;
    let mut tasks = Vec::new();
    for _ in 0..sent {
        let own_tx = inbox.own_tx.clone();
        let (start, line, in_flight, overlaps, arrivals) = (
            start.clone(),
            line.clone(),
            in_flight.clone(),
            overlaps.clone(),
            arrivals.clone(),
        );
        tasks.push(tokio::spawn(async move {
            start.wait().await;
            let first = arrivals.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            if in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                overlaps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            if workers && first {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while overlaps.load(std::sync::atomic::Ordering::SeqCst) == 0
                    && std::time::Instant::now() < until
                {
                    std::hint::spin_loop();
                }
            }
            let place = {
                let mut next = line.lock().unwrap();
                let place = *next;
                *next += 1;
                let _ = own_tx.send(notice(place.to_string()));
                place
            };
            in_flight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            place
        }));
    }
    let mut order = Vec::new();
    while order.len() < sent {
        let cmd = tokio::time::timeout(std::time::Duration::from_secs(5), inbox.own_rx.recv())
            .await
            .expect("every command arrives within 5 s")
            .expect("the channel stays open");
        order.push(notice_text(cmd));
    }
    let mut places = Vec::new();
    for task in tasks {
        places.push(
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .expect("every sender ends within 5 s")
                .expect("no sender panics"),
        );
    }
    places.sort_unstable();
    let expected: Vec<String> = places.iter().map(|n| n.to_string()).collect();
    assert_eq!(order, expected);
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        assert!(
            overlaps.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "with worker threads at least two senders must be sending at once"
        );
    }
    outside
        .try_send(notice("outside".into()))
        .expect("the mailbox has room");
    let _ = inbox.own_tx.send(notice("sent".into()));
    inbox.own.push_back(notice("pushed".into()));
    let mut taken = Vec::new();
    while let Some(cmd) = inbox.next_note() {
        taken.push(notice_text(cmd));
    }
    assert_eq!(taken, vec!["pushed".to_string(), "sent".to_string()]);
    assert_eq!(
        notice_text(inbox.rx.try_recv().expect("the outside command waits")),
        "outside"
    );
}

/// 0033 Task 10: each gate clause refuses the fast admission path on its
/// own — `Sync` sessions issue no tickets, an unmasked `USER_PROMPT`
/// hook may append a leaf-moving reminder, and a held steer's release
/// commits an entry for the same reason.
#[test]
fn admission_speculates_only_when_every_gate_clause_holds() {
    use super::admission_may_speculate;
    use crate::hooks::EventMask;
    assert!(admission_may_speculate(
        crate::AckMode::Pipelined,
        EventMask::NONE,
        false
    ));
    assert!(
        !admission_may_speculate(crate::AckMode::Sync, EventMask::NONE, false),
        "a Sync session issues no tickets"
    );
    assert!(
        !admission_may_speculate(crate::AckMode::Pipelined, EventMask::USER_PROMPT, false),
        "an unmasked USER_PROMPT hook may move the leaf"
    );
    assert!(
        !admission_may_speculate(crate::AckMode::Pipelined, EventMask::ALL, false),
        "USER_PROMPT inside a wider mask still gates"
    );
    assert!(
        !admission_may_speculate(crate::AckMode::Pipelined, EventMask::NONE, true),
        "a held steer's release would move the leaf"
    );
    assert!(
        admission_may_speculate(crate::AckMode::Pipelined, EventMask::NOTIFICATION, false),
        "hooks that never write entries do not gate"
    );
}

/// 0033 Task 7: the projection's running estimate must equal a
/// from-scratch `estimate_items` walk after every mutation the projection
/// has — `apply` and `repoint` — in any interleaving.
#[test]
fn running_estimate_equals_batch_estimate_under_apply_and_repoint() {
    use hotl_context::tokens;
    let (tx, _rx) = super::head_channel();
    let mut head = Head::new(
        tx,
        vec![hotl_types::Item::System {
            text: "seed".into(),
        }],
        Vec::new(),
        Vec::new(),
        tokens::TokenProfile::CONSERVATIVE,
    );
    let mix: Vec<hotl_types::Item> = vec![
        hotl_types::Item::User {
            text: "ascii and 日本語 and 🦀".into(),
            synthetic: None,
            images: vec![hotl_types::UserImage {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            }],
        },
        hotl_types::Item::Assistant {
            blocks: vec![
                serde_json::json!({"type": "text", "text": "reply"}),
                serde_json::json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}}),
            ],
            model: None,
        },
        hotl_types::Item::ToolResults {
            results: vec![hotl_types::ToolResultItem {
                tool_use_id: "t1".into(),
                content: "result body".into(),
                is_error: false,
            }],
        },
        hotl_types::Item::Unknown,
        hotl_types::Item::User {
            text: "follow-up".into(),
            synthetic: Some(hotl_types::SyntheticReason::Steer),
            images: Vec::new(),
        },
    ];
    let check = |head: &Head, step: &str| {
        assert_eq!(
            head.estimated,
            tokens::estimate_items(head.items()),
            "running sum diverged after {step}"
        );
    };
    check(&head, "seed");
    for (round, item) in mix.iter().cycle().take(12).enumerate() {
        head.apply(item.clone());
        check(&head, &format!("apply #{round}"));
        if round == 4 || round == 9 {
            // A fold: keep the first item, splice a digest, keep the tail.
            let mut folded: Vec<std::sync::Arc<hotl_types::Item>> = vec![head.items()[0].clone()];
            folded.push(std::sync::Arc::new(hotl_types::Item::User {
                text: format!("digest of round {round}"),
                synthetic: Some(hotl_types::SyntheticReason::CompactionSummary),
                images: Vec::new(),
            }));
            folded.extend(head.items().iter().skip(round).cloned());
            head.repoint(folded);
            check(&head, &format!("repoint #{round}"));
        }
    }
}
use hotl_store::SessionLog;
use hotl_types::{EntryPayload, Item, SyntheticReason, ToolResultItem};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[test]
fn the_image_total_matches_a_full_scan_after_a_fold() {
    let (tx, rx) = super::head_channel();
    let image = |data: &str| hotl_types::UserImage {
        media_type: "image/png".into(),
        data: data.into(),
    };
    let mut head = Head::new(
        tx,
        vec![Item::User {
            text: "seed".into(),
            synthetic: None,
            images: vec![image("c2VlZA==")],
        }],
        Vec::new(),
        Vec::new(),
        hotl_context::TokenProfile::CONSERVATIVE,
    );
    let check = |head: &Head, step: &str| {
        let full = hotl_context::tokens::image_b64_bytes(head.items());
        assert_eq!(head.image_bytes, full, "after {step}");
        assert_eq!(head.snapshot().durable_image_bytes, full, "after {step}");
    };
    check(&head, "seed");
    for round in 0..12 {
        let images = (0..round % 3)
            .map(|n| image(&"QUJD".repeat(round + n + 1)))
            .collect();
        head.apply(Item::User {
            text: format!("round {round}"),
            synthetic: None,
            images,
        });
        check(&head, &format!("apply #{round}"));
        if round == 4 || round == 9 {
            let mut folded: Vec<Arc<Item>> = vec![head.items()[0].clone()];
            folded.push(Arc::new(Item::User {
                text: format!("digest of round {round}"),
                synthetic: Some(SyntheticReason::CompactionSummary),
                images: Vec::new(),
            }));
            folded.extend(head.items().iter().skip(round).cloned());
            head.repoint(folded);
            check(&head, &format!("repoint #{round}"));
            let published = rx.borrow().snapshot();
            assert_eq!(
                published.durable_image_bytes,
                hotl_context::tokens::image_b64_bytes(&published.durable),
                "published after repoint #{round}"
            );
        }
    }
}

#[test]
fn appending_to_the_head_shares_existing_image_payloads() {
    let (tx, _rx) = tokio::sync::watch::channel(Arc::new(ProjectionHead {
        decisions: Arc::new(Vec::new()),
        estimated: 0,
        image_bytes: 0,
        items: Arc::new(Vec::new()),
        todos: Arc::new(Vec::new()),
        leaf: None,
        epoch: 0,
    }));
    let img = hotl_types::UserImage {
        media_type: "image/png".into(),
        data: "aW1nMQ==".into(),
    };
    let before = Arc::clone(&img.data);
    let mut head = Head::new(
        tx,
        vec![Item::User {
            text: "look".into(),
            synthetic: None,
            images: vec![img],
        }],
        Vec::new(),
        Vec::new(),
        hotl_context::TokenProfile::CONSERVATIVE,
    );
    head.apply(Item::Assistant {
        blocks: Vec::new(),
        model: None,
    });
    let Item::User { images, .. } = &*head.items()[0] else {
        panic!("user item")
    };
    // INVARIANT: `Arc::make_mut`'s clone stays pointer-sized per image.
    // Enforced by this test.
    assert!(Arc::ptr_eq(&images[0].data, &before));
}

/// T3-4. The paused clock is legal here: this drives `summarize_bounded`
/// alone, with no actor and therefore no writer-thread ack for the clock to
/// auto-advance past (0011's standing constraint). `compact` calls exactly
/// this function, so the bound under test is the shipped one.
#[tokio::test(start_paused = true)]
async fn a_hung_inline_summarize_degrades_instead_of_wedging() {
    let (hung, spent) = summarize_bounded(std::future::pending(), COMPACT_SUMMARIZE_TIMEOUT).await;
    assert!(
        hung.is_none(),
        "a hung summarize must degrade to the floor digest, not stall the command loop"
    );
    assert_eq!(
        spent,
        hotl_types::TokenUsage::default(),
        "a dropped future reports no spend"
    );
    let (answered, _) = summarize_bounded(
        std::future::ready((
            Some("DIGEST".to_string()),
            hotl_types::TokenUsage::default(),
        )),
        COMPACT_SUMMARIZE_TIMEOUT,
    )
    .await;
    assert_eq!(
        answered.as_deref(),
        Some("DIGEST"),
        "a summarize that answers inside the bound must still be used"
    );
}

fn user(text: &str) -> Item {
    Item::User {
        text: text.into(),
        synthetic: Some(SyntheticReason::Steer),
        images: Vec::new(),
    }
}

fn calls(id: &str) -> Item {
    Item::Assistant {
        blocks: vec![json!({"type": "tool_use", "id": id, "name": "read", "input": {}})],
        model: None,
    }
}

fn says(text: &str) -> Item {
    Item::Assistant {
        blocks: vec![json!({"type": "text", "text": text})],
        model: None,
    }
}

fn answers(id: &str) -> Item {
    Item::ToolResults {
        results: vec![ToolResultItem {
            tool_use_id: id.into(),
            content: "ok".into(),
            is_error: false,
        }],
    }
}

/// T3-7: dropping a user's words silently is worse than telling the model
/// some were dropped, and an unbounded buffer is worse than both.
#[test]
fn folding_bounds_the_buffer_and_discloses_the_truncation() {
    let mut dst = String::from("first");
    fold_into(&mut dst, &"x".repeat(10_000), 128);
    assert!(
        dst.len() <= 128 + 64,
        "fold must bound the entry, got {}",
        dst.len()
    );
    assert!(
        dst.starts_with("first"),
        "the oldest text is kept, not clobbered"
    );
    assert!(
        dst.contains("truncated"),
        "truncation must be disclosed in-band"
    );
    // Idempotent under repeated folding — 1000 folds stay bounded, and the
    // marker never stacks.
    for _ in 0..1_000 {
        fold_into(&mut dst, "more", 128);
    }
    assert!(dst.len() <= 128 + 64, "got {}", dst.len());
    assert!(dst.starts_with("first"));
}

#[test]
fn folding_bounds_held_images_and_reports_what_it_dropped() {
    let img = |n: usize| hotl_types::UserImage {
        media_type: "image/png".into(),
        data: "A".repeat(n).into(),
    };
    let mut dst = vec![img(8)];
    // Room for 8 more bytes: the first extra fits, the second does not.
    let dropped = fold_images(&mut dst, vec![img(8), img(8)], 16);
    assert_eq!(dropped, 1);
    assert_eq!(dst.len(), 2);
    assert!(dst.iter().map(|i| i.data.len()).sum::<usize>() <= 16);
}

#[test]
fn a_held_steer_over_the_image_cap_drops_images_rather_than_growing() {
    // INVARIANT: the held-steer buffer is bounded in BYTES, images included.
    // Enforced by a_held_steer_over_the_image_cap_drops_images_rather_than_growing.
    let mut held: Vec<HeldSteer> = Vec::new();
    let big = || hotl_types::UserImage {
        media_type: "image/png".into(),
        data: "A".repeat(HELD_IMAGE_B64_MAX).into(),
    };
    for _ in 0..4 {
        push_or_fold_steer(
            &mut held,
            HeldSteer {
                text: "go".into(),
                images: vec![big()],
                synthetic: SyntheticReason::Steer,
                key: None,
            },
        );
    }
    let total: usize = held
        .iter()
        .flat_map(|s| s.images.iter())
        .map(|i| i.data.len())
        .sum();
    assert!(total <= HELD_IMAGE_B64_MAX, "{total}");
}

#[test]
fn a_fold_that_drops_an_image_still_ends_with_fold_mark() {
    // INVARIANT: FOLD_MARK is fold_into's literal tail after a truncating
    // fold, even when that same fold also drops an image and appends a
    // disclosure note — otherwise the next fold's FOLD_MARK-stripping
    // precondition silently fails. Enforced by
    // a_fold_that_drops_an_image_still_ends_with_fold_mark.
    let mut held: Vec<HeldSteer> = Vec::new();
    let img = |n: usize| hotl_types::UserImage {
        media_type: "image/png".into(),
        data: "A".repeat(n).into(),
    };
    // First push is unconditional: seed an entry with an image total
    // that leaves no room for another byte.
    push_or_fold_steer(
        &mut held,
        HeldSteer {
            text: "seed".into(),
            images: vec![img(HELD_IMAGE_B64_MAX)],
            synthetic: SyntheticReason::Steer,
            key: None,
        },
    );
    // Second push both truncates (text alone is over HELD_BYTES_MAX) and
    // drops an image (the cap is already maxed) in the same fold.
    push_or_fold_steer(
        &mut held,
        HeldSteer {
            text: "y".repeat(HELD_BYTES_MAX + 4_096),
            images: vec![img(1)],
            synthetic: SyntheticReason::Steer,
            key: None,
        },
    );
    let text = &held[0].text;
    assert!(
        text.ends_with(FOLD_MARK),
        "a fold that also drops an image must still end in FOLD_MARK: \
         ...{}",
        &text[text.len().saturating_sub(120)..]
    );
}

#[test]
fn a_steer_never_folds_into_a_keyed_notice() {
    let mut held: Vec<HeldSteer> = vec![
        HeldSteer {
            text: "s".repeat(HELD_BYTES_MAX - 100),
            images: Vec::new(),
            synthetic: SyntheticReason::Steer,
            key: None,
        },
        HeldSteer {
            text: format!("child c1 finished {}", "c".repeat(200)),
            images: Vec::new(),
            synthetic: SyntheticReason::BackgroundJob,
            key: Some("c1".into()),
        },
    ];
    push_or_fold_steer(
        &mut held,
        HeldSteer {
            text: "also check X".into(),
            images: Vec::new(),
            synthetic: SyntheticReason::Steer,
            key: None,
        },
    );
    assert_eq!(held.len(), 2);
    assert_eq!(
        held[1].text,
        format!("child c1 finished {}", "c".repeat(200))
    );
    assert_eq!(held[1].key.as_deref(), Some("c1"));
    assert!(held[0].text.contains("also check X"));
    held.retain(|s| s.key.as_deref() != Some("c1"));
    assert!(held.iter().any(|s| s.text.contains("also check X")));
}

#[test]
fn a_steer_past_the_cap_never_folds_into_a_shell_note() {
    let note = |n: usize| HeldSteer {
        text: "n".repeat(n),
        images: Vec::new(),
        synthetic: SyntheticReason::ShellCommand,
        key: None,
    };
    let mut held: Vec<HeldSteer> = Vec::new();
    push_or_fold_steer(&mut held, note(40_000));
    push_or_fold_steer(&mut held, note(40_000));
    push_or_fold_steer(
        &mut held,
        HeldSteer {
            text: "also check X".into(),
            images: Vec::new(),
            synthetic: SyntheticReason::Steer,
            key: None,
        },
    );
    let steer = held
        .iter()
        .find(|s| s.text.contains("also check X"))
        .expect("steer kept");
    assert_eq!(steer.synthetic, SyntheticReason::Steer);
    push_or_fold_steer(&mut held, note(10));
    assert!(held
        .iter()
        .filter(|s| s.synthetic == SyntheticReason::Steer)
        .all(|s| !s.text.contains("nnnnnnnnnn")));
    assert_eq!(held.len(), 3);
}

#[test]
fn folding_under_the_cap_keeps_every_word() {
    let mut dst = String::from("first");
    fold_into(&mut dst, "second", 1_024);
    assert!(dst.contains("first") && dst.contains("second"));
    assert!(!dst.contains("truncated"), "nothing was dropped: {dst}");
}

#[test]
fn only_unanswered_tool_calls_hold_the_batch_open() {
    assert!(awaiting_tool_results(&[calls("t1")]));
    assert!(!awaiting_tool_results(&[says("hello")]));
    assert!(!awaiting_tool_results(&[calls("t1"), answers("t1")]));
    assert!(!awaiting_tool_results::<Item>(&[]));
}

#[test]
fn a_stranded_steer_moves_behind_the_results_it_interrupted() {
    let repaired = pair_tool_results(vec![calls("t1"), user("wait"), answers("t1")]);
    assert_eq!(repaired, vec![calls("t1"), answers("t1"), user("wait")]);
}

#[test]
fn several_stranded_items_keep_their_order() {
    let repaired = pair_tool_results(vec![
        calls("t1"),
        user("one"),
        user("two"),
        answers("t1"),
        says("done"),
    ]);
    assert_eq!(
        repaired,
        vec![
            calls("t1"),
            answers("t1"),
            user("one"),
            user("two"),
            says("done"),
        ]
    );
}

#[test]
fn already_paired_history_is_left_alone() {
    let good = vec![
        user("start"),
        calls("t1"),
        answers("t1"),
        user("next"),
        says("done"),
    ];
    assert_eq!(pair_tool_results(good.clone()), good);
}

#[test]
fn a_gap_with_no_results_coming_is_not_reordered() {
    // Nothing answered t1, so there is no batch to move anything behind —
    // reordering here would only invent a new history.
    let orphaned = vec![calls("t1"), user("never answered"), says("moved on")];
    assert_eq!(pair_tool_results(orphaned.clone()), orphaned);
}

#[test]
fn a_trailing_gap_survives_repair() {
    let trailing = vec![calls("t1"), user("last word")];
    assert_eq!(pair_tool_results(trailing.clone()), trailing);
}

/// The synthesized answer `close_dangling_batches` inserts — same shape
/// as `close_open_batch`'s, so the two repair paths stay identical.
fn unanswered(id: &str) -> Item {
    Item::ToolResults {
        results: vec![ToolResultItem {
            tool_use_id: id.into(),
            content: "Not executed (the turn ended first).".into(),
            is_error: true,
        }],
    }
}

#[test]
fn a_dangling_tail_batch_is_answered() {
    // The reported crash shape: the log ends on an unanswered assistant
    // tool_use. Left alone it is the resume HTTP 400.
    let repaired = close_dangling_batches(vec![calls("t1")]);
    assert_eq!(repaired, vec![calls("t1"), unanswered("t1")]);
    // ...and the answered tail is now a turn worth continuing on resume.
    assert!(crate::needs_continuation(&repaired));
}

#[test]
fn a_dangling_mid_history_batch_is_answered() {
    // A prompt typed after resume shoved the dangling call into
    // mid-history (start_turn appends unconditionally), where a tail-only
    // repair would miss it and the 400 would persist across restarts.
    let repaired = close_dangling_batches(vec![calls("t1"), user("typed after resume")]);
    assert_eq!(
        repaired,
        vec![calls("t1"), unanswered("t1"), user("typed after resume")]
    );
}

#[test]
fn every_dangling_batch_is_answered_not_just_one() {
    let repaired = close_dangling_batches(vec![calls("t1"), calls("t2")]);
    assert_eq!(
        repaired,
        vec![calls("t1"), unanswered("t1"), calls("t2"), unanswered("t2")]
    );
}

#[test]
fn an_answered_history_is_left_alone_and_repair_is_idempotent() {
    let good = vec![user("start"), calls("t1"), answers("t1"), says("done")];
    assert_eq!(close_dangling_batches(good.clone()), good);
    // A plain assistant turn (no tool_use) is never touched.
    assert_eq!(close_dangling_batches(vec![says("hi")]), vec![says("hi")]);
    // Re-running over a repaired history changes nothing.
    let once = close_dangling_batches(vec![calls("t1"), user("x")]);
    assert_eq!(close_dangling_batches(once.clone()), once);
}

// --- Task 8 (S2a PreparedPayload) --------------------------------

pub(crate) fn test_deps(dir: &std::path::Path, log: hotl_store::SessionLog) -> crate::SessionDeps {
    crate::SessionDeps {
        concurrency: Default::default(),
        provider: Arc::new(hotl_provider::ScriptedProvider::new(vec![])),
        registry: Arc::new(hotl_tools::Registry::builtin()),
        rules: Arc::new(hotl_tools::rules::Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(hotl_platform::SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_decisions: Vec::new(),
        plan_files: None,
        initial_goal: None,
        config: crate::EngineConfig::default(),
    }
}

/// A `SharedDeps` + its log + a live `Head`. `commit_prepared`/`compact`
/// take the head, so the published projection is exercised by every test
/// below rather than simulated.
fn test_shared(dir: &std::path::Path) -> (Arc<SharedDeps>, SessionLog, super::Head) {
    test_shared_with(dir, Arc::new(hotl_provider::ScriptedProvider::new(vec![])))
}

fn test_shared_with(
    dir: &std::path::Path,
    provider: Arc<hotl_provider::ScriptedProvider>,
) -> (Arc<SharedDeps>, SessionLog, super::Head) {
    let log = SessionLog::create(dir, "m", None, hotl_store::Masker::empty(), 0).expect("log");
    let (head_tx, head_rx) = super::head_channel();
    let head = super::Head::new(
        head_tx,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        hotl_context::TokenProfile::CONSERVATIVE,
    );
    let mut deps = test_deps(dir, log);
    deps.provider = provider;
    let (shared, log) = SharedDeps::new(
        deps,
        crate::hooks::NotificationDrain::new(),
        head_rx,
        hotl_tools::jobs::JobContext::new(dir.join("s.jobs"), 8, Arc::new(|_| {})),
        Arc::new(hotl_tools::children::Children::default()),
    );
    (Arc::new(shared), log, head)
}

fn test_actor(
    shared: Arc<SharedDeps>,
    log: SessionLog,
    head: super::Head,
) -> (
    Actor,
    tokio::sync::mpsc::Receiver<crate::EngineEvent>,
    tokio::sync::mpsc::Sender<crate::SessionCmd>,
) {
    let (events, events_rx) = tokio::sync::mpsc::channel(8);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(8);
    let actor = Actor::new(
        shared,
        log,
        head,
        super::Inbox::new(cmd_rx),
        cmd_tx.downgrade(),
        events,
        Arc::new(std::sync::Mutex::new(crate::TurnSlot {
            token: tokio_util::sync::CancellationToken::new(),
            idle: true,
        })),
    );
    (actor, events_rx, cmd_tx)
}

pub(crate) fn test_shared_deps(dir: &std::path::Path) -> Arc<SharedDeps> {
    test_shared(dir).0
}

#[test]
fn the_rosters_are_built_once_and_follow_the_plan_and_wrap_up_flags() {
    let dir = tempfile::tempdir().unwrap();
    let shared = test_shared_deps(dir.path());
    let json = |defs: &[hotl_provider::ToolDef]| serde_json::to_string(defs).unwrap();
    let fresh = |registry: hotl_tools::Registry| json(&registry.defs());
    let registry = hotl_tools::Registry::clone(&shared.registry);

    assert_eq!(
        json(shared.current_tool_defs()),
        fresh(registry.without_plan_tools())
    );
    assert!(Arc::ptr_eq(
        shared.current_tool_defs(),
        shared.current_tool_defs()
    ));

    shared.set_plan(true);
    assert_eq!(
        json(shared.current_tool_defs()),
        fresh(registry.without_edit_tools())
    );

    shared.set_wrapup(true);
    assert_eq!(
        json(shared.current_tool_defs()),
        fresh(registry.filtered(|t| t.read_only() || t.name() == "report_result"))
    );

    shared.set_wrapup(false);
    shared.set_plan(false);
    assert_eq!(
        json(shared.current_tool_defs()),
        fresh(registry.without_plan_tools())
    );
}

#[hotl_test_macros::test]
async fn a_zero_cap_never_divides_and_never_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let log =
        SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 0).expect("log");
    let mut deps = test_deps(dir.path(), log);
    deps.config.max_cost_usd = 0.0;
    deps.config.max_tool_calls = 0;
    let (head_tx, head_rx) = super::head_channel();
    let _head = super::Head::new(
        head_tx,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        hotl_context::TokenProfile::CONSERVATIVE,
    );
    let (shared, _log) = SharedDeps::new(
        deps,
        crate::hooks::NotificationDrain::new(),
        head_rx,
        hotl_tools::jobs::JobContext::new(dir.path().join("s.jobs"), 8, Arc::new(|_| {})),
        Arc::new(hotl_tools::children::Children::default()),
    );
    assert_eq!(shared.add_spend(12.5), None);
    assert_eq!(shared.add_spend(0.0), None);
    assert!(shared.spent_usd() > 12.0);
    shared.count_tool_calls(1_000);
    assert_eq!(shared.tool_call_budget(), None);
}

#[hotl_test_macros::test]
async fn an_unpriced_notice_that_finds_the_buffer_full_is_sent_next_time() {
    let dir = tempfile::tempdir().unwrap();
    let log =
        SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 0).expect("log");
    let mut deps = test_deps(dir.path(), log);
    deps.config.max_cost_usd = 5.0;
    let (head_tx, head_rx) = super::head_channel();
    let _head = super::Head::new(
        head_tx,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        hotl_context::TokenProfile::CONSERVATIVE,
    );
    let (shared, _log) = SharedDeps::new(
        deps,
        crate::hooks::NotificationDrain::new(),
        head_rx,
        hotl_tools::jobs::JobContext::new(dir.path().join("s.jobs"), 8, Arc::new(|_| {})),
        Arc::new(hotl_tools::children::Children::default()),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    tx.try_send(crate::EngineEvent::PromptQueued).unwrap();
    shared.tell_unpriced(&tx, "no-price-model");
    assert!(matches!(
        rx.try_recv(),
        Ok(crate::EngineEvent::PromptQueued)
    ));
    shared.tell_unpriced(&tx, "no-price-model");
    assert!(
        matches!(rx.try_recv(), Ok(crate::EngineEvent::UnpricedModel { model }) if model == "no-price-model")
    );
    shared.tell_unpriced(&tx, "no-price-model");
    assert!(rx.try_recv().is_err());
}

/// commit-protocol.md §Proposal payloads' rules_epoch guard: "the actor
/// rejects a payload whose epoch predates the current masking rules" —
/// tested directly against `commit_prepared`, the actor's real commit
/// path for prepared entries, not just a hand-extracted predicate.
#[hotl_test_macros::test]
async fn commit_prepared_rejects_an_entry_whose_epoch_predates_current_and_commits_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());
    let before = std::fs::read_to_string(log.path()).unwrap();

    // A genuinely OLDER epoch, not merely a different one: bump the
    // actor's real epoch, then stamp the entry with what used to be
    // current — exactly the shape a real reject-then-retry produces
    // (commit-protocol.md §Proposal payloads: "rejects a payload whose
    // epoch PREDATES the current masking rules").
    let old_epoch = shared.rules_epoch();
    shared.rules_epoch.fetch_add(1, Ordering::Relaxed);
    assert!(shared.rules_epoch() > old_epoch);

    let payload = hotl_types::EntryPayload::Usage {
        usage: hotl_types::TokenUsage::default(),
        request_id: None,
    };
    let prepared = hotl_store::prepare_payload(&payload, &hotl_store::Masker::empty(), old_epoch)
        .expect("prepare");
    let entries = vec![crate::PreparedEntry::new(prepared, None)];

    let result = commit_prepared(
        &shared,
        &mut log,
        &mut head,
        &mut Pipeline::default(),
        crate::EntryProposal::of(entries),
        crate::AckMode::Sync,
        crate::SampleStage::AtBoundary,
    )
    .await;
    assert!(matches!(result, crate::ProposeReply::StaleEpoch));
    assert!(
        head.items().is_empty(),
        "a stale proposal must not touch the projection"
    );
    let after = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(before, after, "a stale proposal must not reach the log");
}

/// The check is "predates", not "differs from": an entry stamped with an
/// epoch that is not older than current — including one newer than the
/// actor has ever advanced to, which can't happen in production since
/// the actor is the epoch's sole owner, but pins the direction the guard
/// actually checks — is accepted, not rejected.
#[hotl_test_macros::test]
async fn commit_prepared_accepts_an_entry_whose_epoch_is_not_older_than_current() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());

    let newer_epoch = shared.rules_epoch() + 1;
    let payload = hotl_types::EntryPayload::Usage {
        usage: hotl_types::TokenUsage::default(),
        request_id: None,
    };
    let prepared = hotl_store::prepare_payload(&payload, &hotl_store::Masker::empty(), newer_epoch)
        .expect("prepare");
    let entries = vec![crate::PreparedEntry::new(prepared, None)];

    let result = commit_prepared(
        &shared,
        &mut log,
        &mut head,
        &mut Pipeline::default(),
        crate::EntryProposal::of(entries),
        crate::AckMode::Sync,
        crate::SampleStage::AtBoundary,
    )
    .await;
    assert!(matches!(result, crate::ProposeReply::Committed));
}

// --- Task 9 (S2b pipelined commits) ------------------------------

fn prepared(shared: &SharedDeps, item: Item) -> crate::PreparedEntry {
    let payload = EntryPayload::Item { item: item.clone() };
    let prepared =
        hotl_store::prepare_payload(&payload, &hotl_store::Masker::empty(), shared.rules_epoch())
            .expect("prepare");
    crate::PreparedEntry::new(prepared, Some(item))
}

/// commit-protocol.md §Durability ordering: `Pipelined` splits step 5.
/// The actor answers with a ticket the moment it forwards, and the
/// projection does NOT advance until the writer acks.
#[hotl_test_macros::test]
async fn a_pipelined_proposal_answers_with_a_ticket_before_the_projection_moves() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());
    let mut pipeline = Pipeline::default();

    let reply = commit_prepared(
        &shared,
        &mut log,
        &mut head,
        &mut pipeline,
        crate::EntryProposal::of(vec![prepared(&shared, user("hi"))]),
        crate::AckMode::Pipelined,
        crate::SampleStage::AtBoundary,
    )
    .await;
    let crate::ProposeReply::Ticket(ticket) = reply else {
        panic!("Pipelined must answer with a ticket, got {reply:?}")
    };
    assert_eq!(ticket.seq, 1, "seq is assigned at validation, eagerly");
    assert!(!ticket.id.is_empty(), "so is the ulid");
    assert!(
        head.items().is_empty(),
        "the projection advances only on ack, never on forward"
    );

    pipeline.drain(&mut head, Resolution::Ack).await;
    assert_eq!(head.items().len(), 1, "…and it advances when the ack lands");
    let ack = ticket
        .ack
        .await
        .expect("the actor resolves the ticket")
        .expect("committed");
    assert!(ack.offset > 0, "the ticket carries the byte offset");
}

/// "acks arrive in order (one writer, one FIFO channel) and the
/// projection advances in that order" — three proposals in, three items
/// out, same order, with strictly increasing seq and offsets.
#[hotl_test_macros::test]
async fn the_pipeline_advances_the_projection_in_fifo_order() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());
    let mut pipeline = Pipeline::default();

    let mut tickets = Vec::new();
    for text in ["one", "two", "three"] {
        let reply = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            crate::EntryProposal::of(vec![prepared(&shared, user(text))]),
            crate::AckMode::Pipelined,
            crate::SampleStage::AtBoundary,
        )
        .await;
        let crate::ProposeReply::Ticket(ticket) = reply else {
            panic!("expected a ticket")
        };
        tickets.push(ticket);
    }
    assert!(head.items().is_empty());

    pipeline.drain(&mut head, Resolution::Ack).await;
    assert_eq!(
        head.items()
            .iter()
            .map(|i| (**i).clone())
            .collect::<Vec<_>>(),
        [user("one"), user("two"), user("three")]
    );
    let mut last = 0;
    for (i, ticket) in tickets.into_iter().enumerate() {
        assert_eq!(ticket.seq, i as u64 + 1);
        let ack = ticket.ack.await.expect("resolved").expect("committed");
        assert!(ack.offset > last, "offsets follow disk order");
        last = ack.offset;
    }
}

#[hotl_test_macros::test]
async fn an_unsaved_todo_list_is_never_published_behind_an_entry_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());
    let mut pipeline = Pipeline::default();
    let old = vec![hotl_types::Todo {
        content: "keep me".into(),
        ..hotl_types::Todo::default()
    }];
    head.set_todos(old.clone());
    head.publish();
    log.inject_fault(hotl_store::WriteFault::DropAckBeforeFsync);
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            crate::EntryProposal::of(vec![prepared(&shared, user("in flight"))]),
            crate::AckMode::Pipelined,
            crate::SampleStage::AtBoundary,
        ),
    )
    .await
    .expect("the commit never answered");
    assert!(matches!(reply, crate::ProposeReply::Ticket(_)));
    let mut published = head.tx.subscribe();
    let mut seen = Vec::new();
    let committed = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        super::commit_plan(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            vec![hotl_types::Todo {
                content: "never saved".into(),
                ..hotl_types::Todo::default()
            }],
            Vec::new(),
            1,
        ),
    )
    .await
    .expect("commit_plan timeout");
    assert!(committed.is_none());
    while published.has_changed().unwrap_or(false) {
        seen.push(published.borrow_and_update().plan_state().todos);
    }
    seen.push(head.tx.borrow().plan_state().todos);
    assert!(
        seen.iter().all(|todos| *todos == old),
        "an unsaved list was published: {seen:?}"
    );
    assert_eq!(*head.todos().as_ref(), old);
}

/// The pipelined half of matrix case 4's invariant, at the seam that
/// decides it: an ack that never comes leaves the projection exactly
/// where it was, and the ticket says `LogSealed` rather than naming an
/// offset for bytes nobody synced.
#[hotl_test_macros::test]
async fn an_unacked_pipelined_entry_never_advances_the_projection() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());
    let mut pipeline = Pipeline::default();
    log.inject_fault(hotl_store::WriteFault::DropAckBeforeFsync);

    let reply = commit_prepared(
        &shared,
        &mut log,
        &mut head,
        &mut pipeline,
        crate::EntryProposal::of(vec![prepared(&shared, user("doomed"))]),
        crate::AckMode::Pipelined,
        crate::SampleStage::AtBoundary,
    )
    .await;
    let crate::ProposeReply::Ticket(ticket) = reply else {
        panic!("expected a ticket")
    };

    pipeline.drain(&mut head, Resolution::Ack).await;
    assert!(
        head.items().is_empty(),
        "a crash may leave the log ahead of the projection, never the reverse"
    );
    assert_eq!(
        ticket.ack.await.expect("resolved"),
        Err(crate::CommitFailed::LogSealed)
    );
}

/// §Ordering authority: `seq` is "global commit order across the whole
/// session", not a count of the pipelined subset. Every commit the actor
/// makes advances it — a `Sync` proposal and an actor-originated inline
/// append included — or the watch predicate S2c is built on
/// (`epoch >= my_ack_seq`, where `epoch` is the seq of the newest entry
/// applied to the published head) is comparing two different counters.
#[hotl_test_macros::test]
async fn seq_is_the_session_wide_commit_order_not_the_pipelined_subset() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());
    let mut pipeline = Pipeline::default();

    // A Sync proposal…
    commit_prepared(
        &shared,
        &mut log,
        &mut head,
        &mut pipeline,
        crate::EntryProposal::of(vec![prepared(&shared, user("sync"))]),
        crate::AckMode::Sync,
        crate::SampleStage::AtBoundary,
    )
    .await;
    // …and an actor-originated inline append.
    assert!(
        shared
            .append(
                &mut log,
                &mut pipeline,
                &mut head,
                EntryPayload::Rename {
                    name: "inline".into()
                },
            )
            .await
    );

    let reply = commit_prepared(
        &shared,
        &mut log,
        &mut head,
        &mut pipeline,
        crate::EntryProposal::of(vec![prepared(&shared, user("pipelined"))]),
        crate::AckMode::Pipelined,
        crate::SampleStage::AtBoundary,
    )
    .await;
    let crate::ProposeReply::Ticket(ticket) = reply else {
        panic!("expected a ticket")
    };
    assert_eq!(
        ticket.seq, 3,
        "the third commit of the session carries seq 3, not seq 1"
    );
}

/// commit-protocol.md test matrix case 7 + the conflict table's Abort
/// arm, steps (3)→(5): the fold drains the FIFO first, so it *builds*
/// against a projection that already contains every entry the drain
/// landed, and only then mints — chaining the compaction entry onto the
/// drained leaf. The spec's digest is deliberately one the pre-drain
/// projection could not have produced (`kept_from` past its length), so
/// a fold that built before the drain would silently skip it.
#[hotl_test_macros::test]
async fn a_compaction_drains_the_pipeline_before_it_builds_and_mints() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());
    let mut pipeline = Pipeline::default();

    let mut tickets = Vec::new();
    for text in ["first", "second"] {
        let reply = commit_prepared(
            &shared,
            &mut log,
            &mut head,
            &mut pipeline,
            crate::EntryProposal::of(vec![prepared(&shared, user(text))]),
            crate::AckMode::Pipelined,
            crate::SampleStage::AtBoundary,
        )
        .await;
        let crate::ProposeReply::Ticket(ticket) = reply else {
            panic!("expected a ticket")
        };
        tickets.push(ticket);
    }
    assert!(
        head.items().is_empty(),
        "two entries forwarded, none projected yet"
    );

    let spec = crate::SpecDigest {
        prefix_end: 0,
        kept_from: 2,
        text: "folded".into(),
        usage: hotl_types::TokenUsage::default(),
    };
    let (mut actor, _events, _cmd) = test_actor(shared, log, head);
    actor.pipeline = pipeline;
    let folded = actor
        .compact(
            Some(spec),
            None,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("the fold must see the drained projection");
    assert!(!folded.degraded);

    for ticket in tickets {
        assert_eq!(
            ticket.ack.await.expect("resolved"),
            Err(crate::CommitFailed::Aborted),
            "an aborted turn loses its claim on the log, never the bytes"
        );
    }

    // The bytes are canon and the aborting entry chains onto them: the
    // compaction entry's parent is the last entry the drain landed.
    let entries: Vec<hotl_types::Entry> = std::fs::read_to_string(actor.log.path())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).expect("entry"))
        .collect();
    let last = entries.len() - 1;
    assert!(
        matches!(entries[last].payload, EntryPayload::Compaction { .. }),
        "the fold is minted last: {:?}",
        entries[last].payload
    );
    assert_eq!(
        entries[last].parent_id.as_deref(),
        Some(entries[last - 1].id.as_str()),
        "the aborting entry chains onto the drained leaf"
    );
}

// --- Task 10 (S2c held-steer boundary proof) ---------------------

/// The mid-sample half of the held-steer rule, as a *checked* argument.
///
/// `release_steers` rests on the fact that a turn commits nothing
/// between granting itself a snapshot and the `Completed` group that
/// closes the sample — so every ack the actor settles is genuinely
/// between samples. No shipped site can violate that, which is exactly
/// why it needs an assertion rather than a comment: the spec's own
/// intra-sample `BlockEnd` pipelining (§Commit granularity) would create
/// the first violator, and a steer released behind one lands ahead of
/// the assistant item the model is still producing — 72a6f1b, silently
/// back.
///
/// This drives the guard with the declaration such a site would have to
/// make.
#[hotl_test_macros::test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "drives a debug_assert, which release builds compile out"
)]
#[should_panic(expected = "a held steer may only land between samples")]
async fn an_in_sample_commit_is_not_a_boundary_a_held_steer_may_land_at() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, log, head) = test_shared(dir.path());
    let (mut actor, _events, _cmd) = test_actor(shared, log, head);
    actor.held_steers = vec![super::HeldSteer {
        text: "hold me".to_string(),
        images: Vec::new(),
        synthetic: SyntheticReason::Steer,
        key: None,
    }];
    actor
        .release_steers(super::Boundary::CommitSettled {
            stage: crate::SampleStage::InSample,
        })
        .await;
}

#[hotl_test_macros::test]
async fn every_steer_lost_to_a_sealed_log_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, log, head) = test_shared(dir.path());
    log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
    let steer = |text: &str| super::HeldSteer {
        text: text.to_string(),
        images: Vec::new(),
        synthetic: SyntheticReason::Steer,
        key: None,
    };
    let (mut actor, mut rx, _cmd) = test_actor(shared, log, head);
    actor.held_steers = vec![steer("one"), steer("two"), steer("three")];
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        actor.release_steers(super::Boundary::TurnEnded),
    )
    .await
    .expect("the release never finished");
    let mut notices = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let crate::EngineEvent::Notice { message } = ev {
            notices.push(message);
        }
    }
    assert_eq!(
        notices,
        vec!["3 messages were not saved: the session log is sealed".to_string()]
    );
}

#[hotl_test_macros::test]
async fn a_steer_released_onto_a_sealed_log_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, log, head) = test_shared(dir.path());
    log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
    let (mut actor, mut rx, _cmd) = test_actor(shared, log, head);
    actor.held_steers = vec![super::HeldSteer {
        text: "keep me".to_string(),
        images: Vec::new(),
        synthetic: SyntheticReason::Steer,
        key: None,
    }];
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        actor.release_steers(super::Boundary::TurnEnded),
    )
    .await
    .expect("the release never finished");
    let mut notices = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let crate::EngineEvent::Notice { message } = ev {
            notices.push(message);
        }
    }
    assert_eq!(
        notices,
        vec!["your message was not saved: the session log is sealed".to_string()]
    );
    assert!(actor.head.items().is_empty());
}

/// …and the boundary every shipped site actually declares does release.
#[hotl_test_macros::test]
async fn a_commit_that_closed_its_sample_releases_the_steer_it_held() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, log, head) = test_shared(dir.path());
    let (mut actor, _events, _cmd) = test_actor(shared, log, head);
    actor.held_steers = vec![super::HeldSteer {
        text: "hold me".to_string(),
        images: Vec::new(),
        synthetic: SyntheticReason::Steer,
        key: None,
    }];
    actor
        .release_steers(super::Boundary::CommitSettled {
            stage: crate::SampleStage::AtBoundary,
        })
        .await;
    assert!(actor.held_steers.is_empty(), "the steer must have landed");
    assert_eq!(actor.head.items().len(), 1, "…and reached the projection");
}

#[hotl_test_macros::test]
async fn commit_prepared_commits_a_fresh_entry_and_updates_the_projection() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, mut log, mut head) = test_shared(dir.path());

    let epoch = shared.rules_epoch();
    let payload = EntryPayload::Item { item: user("hi") };
    let prepared = hotl_store::prepare_payload(&payload, &hotl_store::Masker::empty(), epoch)
        .expect("prepare");
    let entries = vec![crate::PreparedEntry::new(prepared, Some(user("hi")))];

    let result = commit_prepared(
        &shared,
        &mut log,
        &mut head,
        &mut Pipeline::default(),
        crate::EntryProposal::of(entries),
        crate::AckMode::Sync,
        crate::SampleStage::AtBoundary,
    )
    .await;
    assert!(matches!(result, crate::ProposeReply::Committed));
    assert_eq!(
        head.items().len(),
        1,
        "a fresh proposal must reach the projection"
    );

    let replayed = hotl_store::replay(log.path()).expect("replay");
    assert_eq!(
        replayed.items.len(),
        1,
        "and the disk, chained after the header"
    );
}

type HeldStream = futures_util::stream::BoxStream<
    'static,
    Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>,
>;

struct Holding {
    main: Arc<hotl_provider::ScriptedProvider>,
    held: Arc<hotl_provider::ScriptedProvider>,
    gate: Arc<tokio::sync::Semaphore>,
    panics: bool,
}

impl hotl_provider::Provider for Holding {
    fn stream(&self, req: hotl_provider::SamplingRequest) -> HeldStream {
        use futures_util::StreamExt;
        let housekeeping = &*req.system == hotl_context::compaction::SUMMARIZE_SYSTEM
            || &*req.system == hotl_context::goal::GOAL_EVAL_SYSTEM;
        if !housekeeping {
            return self.main.stream(req);
        }
        if self.panics {
            return futures_util::stream::once(async { panic!("housekeeping task panicked") })
                .boxed();
        }
        let gate = Arc::clone(&self.gate);
        let inner = self.held.stream(req);
        futures_util::stream::once(async move {
            if let Ok(permit) = gate.acquire_owned().await {
                permit.forget();
            }
        })
        .filter_map(|()| futures_util::future::ready(None))
        .chain(inner)
        .boxed()
    }
}

struct HeldSession {
    handle: crate::SessionHandle,
    log_path: std::path::PathBuf,
    main: Arc<hotl_provider::ScriptedProvider>,
    gate: Arc<tokio::sync::Semaphore>,
    _dir: tempfile::TempDir,
}

fn digest(text: &str) -> Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>> {
    hotl_provider::ScriptedProvider::text_reply(text)
}

fn seeded_history() -> Vec<Item> {
    let call = |id: &str| Item::Assistant {
        blocks: vec![
            json!({"type": "tool_use", "id": id, "name": "bash", "input": {"command": "ls"}}),
        ],
        model: None,
    };
    let result = |id: &str, content: String| Item::ToolResults {
        results: vec![ToolResultItem {
            tool_use_id: id.into(),
            content,
            is_error: false,
        }],
    };
    vec![
        user("first"),
        call("t1"),
        result("t1", "kept".into()),
        call("t2"),
        result("t2", "y".repeat(2_600)),
        Item::Assistant {
            blocks: vec![json!({"type": "text", "text": "listed"})],
            model: None,
        },
        user("second"),
        Item::Assistant {
            blocks: vec![json!({"type": "text", "text": "noted"})],
            model: None,
        },
    ]
}

fn held_session(
    initial_items: Vec<Item>,
    main: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
    held: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
) -> HeldSession {
    session_with_housekeeping(initial_items, main, held, false)
}

fn session_with_housekeeping(
    initial_items: Vec<Item>,
    main: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
    held: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
    panics: bool,
) -> HeldSession {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = crate::EngineConfig {
        model: "test-model".into(),
        context_window: 1_600,
        keep_results_turns: 0,
        max_turns: 10,
        ..Default::default()
    };
    let log = SessionLog::create(
        dir.path(),
        &config.model,
        None,
        hotl_store::Masker::empty(),
        0,
    )
    .expect("log");
    let log_path = log.path().to_path_buf();
    let main = Arc::new(hotl_provider::ScriptedProvider::new(main));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let provider = Holding {
        main: Arc::clone(&main),
        held: Arc::new(hotl_provider::ScriptedProvider::new(held)),
        gate: Arc::clone(&gate),
        panics,
    };
    let mut deps = test_deps(dir.path(), log);
    deps.provider = Arc::new(provider);
    deps.initial_items = initial_items;
    deps.config = config;
    HeldSession {
        handle: crate::spawn_session(deps),
        log_path,
        main,
        gate,
        _dir: dir,
    }
}

async fn wait_for(
    s: &mut HeldSession,
    want: impl Fn(&crate::EngineEvent) -> bool,
) -> Vec<crate::EngineEvent> {
    let mut seen = Vec::new();
    loop {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(30), s.handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        let done = want(&ev);
        seen.push(ev);
        if done {
            return seen;
        }
    }
}

fn compactions(log_path: &std::path::Path) -> usize {
    std::fs::read_to_string(log_path)
        .expect("read log")
        .lines()
        .filter_map(|l| serde_json::from_str::<hotl_types::Entry>(l).ok())
        .filter(|e| matches!(e.payload, EntryPayload::Compaction { .. }))
        .count()
}

#[hotl_test_macros::test]
async fn a_fold_whose_summary_task_panics_lands_the_floor_digest() {
    let mut s = session_with_housekeeping(seeded_history(), vec![], vec![], true);
    assert_eq!(
        s.handle.fold(None).await,
        Some(crate::FoldAdmission::Started)
    );
    wait_for(&mut s, |e| {
        matches!(e, crate::EngineEvent::Compacted { .. })
    })
    .await;
    assert_eq!(compactions(&s.log_path), 1);
}

#[hotl_test_macros::test]
async fn a_goal_check_whose_task_panics_still_ends_the_turn() {
    let mut s = session_with_housekeeping(
        Vec::new(),
        vec![hotl_provider::ScriptedProvider::text_reply("working")],
        vec![],
        true,
    );
    s.handle.set_goal(Some("the work is done".into())).await;
    s.handle.prompt("go".into()).await;
    wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await;
    let breakdown = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        s.handle.context_breakdown(),
    )
    .await
    .expect("the actor is free again");
    assert!(breakdown.is_some());
}

#[hotl_test_macros::test]
async fn a_read_command_is_answered_while_a_fold_is_summarizing() {
    let mut s = held_session(seeded_history(), vec![], vec![digest("GOAL: folded")]);
    assert_eq!(
        s.handle.fold(None).await,
        Some(crate::FoldAdmission::Started)
    );
    wait_for(&mut s, |e| {
        matches!(e, crate::EngineEvent::Compacting { .. })
    })
    .await;
    let breakdown = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        s.handle.context_breakdown(),
    )
    .await
    .expect("the actor answers while the summary is held");
    assert!(breakdown.is_some());
    let jobs = tokio::time::timeout(std::time::Duration::from_secs(1), s.handle.jobs()).await;
    assert!(jobs.is_ok());
    assert_eq!(compactions(&s.log_path), 0);
    s.gate.add_permits(1);
    wait_for(&mut s, |e| {
        matches!(e, crate::EngineEvent::Compacted { .. })
    })
    .await;
    assert_eq!(compactions(&s.log_path), 1);
}

#[hotl_test_macros::test]
async fn a_read_command_is_answered_while_the_goal_is_being_checked() {
    let mut s = held_session(
        Vec::new(),
        vec![hotl_provider::ScriptedProvider::text_reply("working")],
        vec![hotl_provider::ScriptedProvider::text_reply(
            "VERDICT: met\nREASON: the work is done",
        )],
    );
    s.handle.set_goal(Some("the work is done".into())).await;
    s.handle.prompt("go".into()).await;
    wait_for(&mut s, |e| {
        matches!(e, crate::EngineEvent::GoalEvaluating { .. })
    })
    .await;
    let breakdown = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        s.handle.context_breakdown(),
    )
    .await
    .expect("the actor answers while the goal check is held");
    assert!(breakdown.is_some());
    let children =
        tokio::time::timeout(std::time::Duration::from_secs(1), s.handle.children()).await;
    assert!(children.is_ok());
    s.gate.add_permits(1);
    let seen = wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await;
    assert!(seen.iter().any(|e| matches!(
        e,
        crate::EngineEvent::GoalVerdict {
            verdict: crate::GoalVerdictKind::Met,
            ..
        }
    )));
}

#[hotl_test_macros::test]
async fn a_prompt_sent_during_a_fold_runs_after_it_and_in_order() {
    let mut s = held_session(
        seeded_history(),
        vec![
            hotl_provider::ScriptedProvider::text_reply("one"),
            hotl_provider::ScriptedProvider::text_reply("two"),
        ],
        vec![digest("GOAL: folded")],
    );
    assert_eq!(
        s.handle.fold(None).await,
        Some(crate::FoldAdmission::Started)
    );
    wait_for(&mut s, |e| {
        matches!(e, crate::EngineEvent::Compacting { .. })
    })
    .await;
    s.handle.prompt("alpha".into()).await;
    s.handle.prompt("beta".into()).await;
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        s.handle.context_breakdown(),
    )
    .await
    .expect("the actor answers while the summary is held");
    assert!(
        s.main.requests().is_empty(),
        "no prompt runs before the fold"
    );
    s.gate.add_permits(1);
    let mut seen = wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await;
    seen.extend(wait_for(&mut s, |e| matches!(e, crate::EngineEvent::TurnDone { .. })).await);
    let compacted = seen
        .iter()
        .position(|e| matches!(e, crate::EngineEvent::Compacted { .. }))
        .expect("the fold finished");
    let started = seen
        .iter()
        .position(|e| matches!(e, crate::EngineEvent::TurnStarted { .. }))
        .expect("a turn started");
    assert!(
        compacted < started,
        "the fold lands before the first prompt runs"
    );
    let last_user = |req: &hotl_provider::SamplingRequest| {
        req.items.iter().rev().find_map(|i| match &**i {
            Item::User { text, .. } => Some(text.clone()),
            _ => None,
        })
    };
    let requests = s.main.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(last_user(&requests[0]).as_deref(), Some("alpha"));
    assert_eq!(last_user(&requests[1]).as_deref(), Some("beta"));
    assert!(requests[0]
        .items
        .iter()
        .any(|i| matches!(&**i, Item::User { text, .. } if text.contains("GOAL: folded"))));
}

#[hotl_test_macros::test]
async fn esc_during_a_fold_writes_no_compaction_entry() {
    let mut s = held_session(seeded_history(), vec![], vec![digest("GOAL: folded")]);
    assert_eq!(
        s.handle.fold(None).await,
        Some(crate::FoldAdmission::Started)
    );
    wait_for(&mut s, |e| {
        matches!(e, crate::EngineEvent::Compacting { .. })
    })
    .await;
    s.handle.interrupt();
    wait_for(&mut s, |e| {
        matches!(e, crate::EngineEvent::FoldSkipped { .. })
    })
    .await;
    s.gate.add_permits(1);
    let breakdown = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        s.handle.context_breakdown(),
    )
    .await
    .expect("the actor answers after the cancel");
    assert!(breakdown.is_some());
    assert_eq!(compactions(&s.log_path), 0);
}

struct PlanSession {
    handle: crate::SessionHandle,
    plan_dir: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn plan_session(write: crate::plan_state::PlanWrite) -> PlanSession {
    let dir = tempfile::tempdir().expect("tempdir");
    let plan_dir = dir.path().join("plans").join("p");
    crate::plan_state::TEST_WRITES
        .lock()
        .unwrap()
        .push((plan_dir.clone(), write));
    let log =
        SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 0).expect("log");
    let mut deps = test_deps(dir.path(), log);
    deps.plan_files = Some(crate::PlanFiles {
        project: "p".into(),
        dir: plan_dir.clone(),
        repo_mirror: None,
    });
    PlanSession {
        handle: crate::spawn_session(deps),
        plan_dir,
        _dir: dir,
    }
}

fn step(content: &str) -> Vec<hotl_types::Todo> {
    vec![hotl_types::Todo {
        content: content.into(),
        status: hotl_types::TodoStatus::Pending,
        ..Default::default()
    }]
}

async fn set_step(s: &mut PlanSession, content: &str) {
    s.handle.set_plan_nodes(step(content), Vec::new()).await;
    loop {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(30), s.handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        if matches!(ev, crate::EngineEvent::TodosChanged { .. }) {
            return;
        }
    }
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ok() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

fn on_disk(plan_dir: &std::path::Path) -> Option<String> {
    crate::plan_state::read_artifact(plan_dir)
        .and_then(|a| a.nodes.first().map(|n| n.content.clone()))
}

#[hotl_test_macros::test]
async fn todo_write_does_not_wait_for_the_plan_file() {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let mut s = plan_session(Arc::new(move |files, artifact| {
        let _ = held
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(10));
        crate::plan_state::real_write()(files, artifact);
    }));
    let started = std::time::Instant::now();
    set_step(&mut s, "first").await;
    let breakdown = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        s.handle.context_breakdown(),
    )
    .await
    .expect("the actor answers while the plan file is being written");
    assert!(breakdown.is_some());
    let waited = started.elapsed();
    release.send(()).expect("release");
    assert!(
        waited < std::time::Duration::from_secs(2),
        "todo_write waited {waited:?} for the plan file"
    );
    let dir = s.plan_dir.clone();
    until("the plan file is written once released", || {
        on_disk(&dir).as_deref() == Some("first")
    })
    .await;
}

#[hotl_test_macros::test]
async fn the_newest_plan_state_is_the_one_on_disk() {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let written = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&written);
    let mut s = plan_session(Arc::new(move |files, artifact| {
        let first = {
            let mut w = seen.lock().unwrap();
            w.push(artifact.nodes[0].content.clone());
            w.len() == 1
        };
        if first {
            let _ = held
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
        }
        crate::plan_state::real_write()(files, artifact);
    }));
    set_step(&mut s, "one").await;
    let w = Arc::clone(&written);
    until("the first write starts", || !w.lock().unwrap().is_empty()).await;
    set_step(&mut s, "two").await;
    set_step(&mut s, "three").await;
    release.send(()).expect("release");
    let dir = s.plan_dir.clone();
    until("the newest state reaches the disk", || {
        on_disk(&dir).as_deref() == Some("three")
    })
    .await;
    assert_eq!(*written.lock().unwrap(), ["one", "three"]);
}

mod one_shot_calls {
    use super::super::{aside_sample, evaluate_goal, summarize, title_sample};
    use super::test_shared_with;
    use crate::{EngineEvent, RetryScope};
    use hotl_provider::{ProviderError, ScriptedProvider, StreamEvent};
    use hotl_types::TokenUsage;
    use std::sync::Arc;

    type Script = Vec<Result<StreamEvent, ProviderError>>;

    #[derive(Debug, PartialEq)]
    struct Seen {
        attempt: u32,
        max: u32,
        reason: String,
        delay_ms: u64,
        status: Option<u16>,
        request_id: Option<String>,
        scope: RetryScope,
        discarded_partial: bool,
    }

    fn retrying(attempt: u32) -> Result<StreamEvent, ProviderError> {
        Ok(StreamEvent::Retrying {
            attempt,
            max: 5,
            reason: format!("busy {attempt}"),
            delay_ms: 7,
            status: Some(529),
            request_id: Some(format!("req-{attempt}")),
        })
    }

    fn seen(attempt: u32, scope: RetryScope) -> Seen {
        Seen {
            attempt,
            max: 5,
            reason: format!("busy {attempt}"),
            delay_ms: 7,
            status: Some(529),
            request_id: Some(format!("req-{attempt}")),
            scope,
            discarded_partial: false,
        }
    }

    fn partial(input: u64) -> Result<StreamEvent, ProviderError> {
        Ok(StreamEvent::UsageSoFar {
            usage: TokenUsage {
                input_tokens: input,
                ..Default::default()
            },
        })
    }

    fn failed() -> Result<StreamEvent, ProviderError> {
        Err(ProviderError::Transport("wire cut".into()))
    }

    fn reply(text: &str) -> Script {
        ScriptedProvider::text_reply(text)
    }

    fn with_retry(attempt: u32, mut rest: Script) -> Script {
        rest.insert(0, retrying(attempt));
        rest
    }

    fn request() -> hotl_provider::SamplingRequest {
        hotl_provider::SamplingRequest {
            model: "m".into(),
            max_tokens: 64,
            system: "sys".into(),
            items: Arc::new(Vec::new()),
            ephemeral_tail: super::super::empty_tail(),
            tools: Vec::new().into(),
            thinking: false,
            effort: None,
            cache: hotl_provider::CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        }
    }

    fn drain(rx: &mut tokio::sync::mpsc::Receiver<EngineEvent>) -> Vec<Seen> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                EngineEvent::Retrying {
                    attempt,
                    max,
                    reason,
                    delay_ms,
                    status,
                    request_id,
                    scope,
                    discarded_partial,
                } => out.push(Seen {
                    attempt,
                    max,
                    reason,
                    delay_ms,
                    status,
                    request_id,
                    scope,
                    discarded_partial,
                }),
                _ => panic!("a one-shot call sends only Retrying events"),
            }
        }
        out
    }

    fn ten_five() -> TokenUsage {
        TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        }
    }

    fn input(n: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: n,
            ..Default::default()
        }
    }

    async fn run_summarize(
        scripts: Vec<Script>,
        forward: bool,
    ) -> ((Option<String>, TokenUsage), Vec<Seen>, TokenUsage, usize) {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(scripts));
        let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let billed = std::sync::Mutex::new(TokenUsage::default());
        let folded = vec![Arc::new(hotl_types::Item::User {
            text: "fold me".into(),
            synthetic: None,
            images: Vec::new(),
        })];
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            summarize(&shared, &folded, forward.then_some(&tx), None, &billed),
        )
        .await
        .expect("summarize ends within 10 s");
        let billed = *billed.lock().unwrap();
        (out, drain(&mut rx), billed, provider.request_count())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn summarize_forwards_each_retry_and_answers_after_one() {
        let ((text, spent), events, billed, requests) =
            run_summarize(vec![with_retry(1, reply("digest"))], true).await;
        assert!(text.expect("a digest").starts_with("digest"));
        assert_eq!(events, [seen(1, RetryScope::Summarize)]);
        assert_eq!((spent, billed, requests), (ten_five(), ten_five(), 1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn summarize_gives_up_after_two_failed_attempts_and_bills_their_partial_usage() {
        let ((text, spent), events, billed, requests) = run_summarize(
            vec![
                vec![retrying(1), partial(3), failed()],
                vec![retrying(2), partial(4), failed()],
                reply("never asked"),
            ],
            true,
        )
        .await;
        assert_eq!(text, None);
        assert_eq!(
            events,
            [
                seen(1, RetryScope::Summarize),
                seen(2, RetryScope::Summarize)
            ]
        );
        assert_eq!((spent, billed, requests), (input(7), input(7), 2));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn summarize_without_a_sink_forwards_nothing_and_retries_an_empty_reply() {
        let ((text, _), events, _, requests) =
            run_summarize(vec![with_retry(1, reply("  ")), reply("digest")], false).await;
        assert!(text.expect("a digest").starts_with("digest"));
        assert!(events.is_empty());
        assert_eq!(requests, 2);
    }

    async fn run_goal(
        scripts: Vec<Script>,
    ) -> (
        (
            Option<(hotl_context::goal::GoalVerdict, String)>,
            TokenUsage,
        ),
        Vec<Seen>,
        usize,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(scripts));
        let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            evaluate_goal(
                &shared,
                &[],
                "tests pass",
                hotl_context::goal::GoalProgress::default(),
                &[],
                &tx,
            ),
        )
        .await
        .expect("the evaluation ends within 10 s");
        (out, drain(&mut rx), provider.request_count())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn goal_eval_forwards_each_retry_and_reads_the_verdict_after_one() {
        let ((verdict, spent), events, requests) =
            run_goal(vec![with_retry(1, reply("VERDICT: met\nREASON: green"))]).await;
        assert_eq!(
            verdict,
            Some((hotl_context::goal::GoalVerdict::Met, "green".into()))
        );
        assert_eq!(events, [seen(1, RetryScope::GoalEval)]);
        assert_eq!((spent, requests), (ten_five(), 1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn goal_eval_gives_up_after_two_attempts_and_bills_only_completed_ones() {
        let ((verdict, spent), events, requests) = run_goal(vec![
            with_retry(1, reply("no verdict here")),
            vec![retrying(2), partial(4), failed()],
            reply("VERDICT: met"),
        ])
        .await;
        assert_eq!(verdict, None);
        assert_eq!(
            events,
            [seen(1, RetryScope::GoalEval), seen(2, RetryScope::GoalEval)]
        );
        assert_eq!((spent, requests), (ten_five(), 2));
    }

    async fn run_text(
        scripts: Vec<Script>,
        forward: bool,
    ) -> ((Option<String>, TokenUsage), Vec<Seen>, usize) {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(scripts));
        let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            title_sample(&shared, request(), forward.then_some(&tx)),
        )
        .await
        .expect("the call ends within 10 s");
        (out, drain(&mut rx), provider.request_count())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_shot_text_forwards_each_retry_and_answers_after_one() {
        let ((text, spent), events, requests) =
            run_text(vec![with_retry(1, reply("A title"))], true).await;
        assert_eq!(text.as_deref(), Some("A title"));
        assert_eq!(events, [seen(1, RetryScope::Title)]);
        assert_eq!((spent, requests), (ten_five(), 1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_shot_text_gives_up_after_two_attempts_and_bills_only_completed_ones() {
        let ((text, spent), events, requests) = run_text(
            vec![
                with_retry(1, reply(" ")),
                vec![retrying(2), partial(4), failed()],
                reply("never asked"),
            ],
            true,
        )
        .await;
        assert_eq!(text, None);
        assert_eq!(
            events,
            [seen(1, RetryScope::Title), seen(2, RetryScope::Title)]
        );
        assert_eq!((spent, requests), (ten_five(), 2));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_shot_text_without_a_sink_forwards_nothing() {
        let ((text, _), events, _) = run_text(vec![with_retry(1, reply("A title"))], false).await;
        assert_eq!(text.as_deref(), Some("A title"));
        assert!(events.is_empty());
    }

    async fn run_aside(
        scripts: Vec<Script>,
    ) -> (Result<(String, TokenUsage), String>, Vec<Seen>, usize) {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(ScriptedProvider::new(scripts));
        let (shared, _log, _head) = test_shared_with(dir.path(), Arc::clone(&provider));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            aside_sample(&shared, request(), &tx),
        )
        .await
        .expect("the aside ends within 10 s");
        (out, drain(&mut rx), provider.request_count())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aside_forwards_its_retry_and_answers_after_it() {
        let (out, events, requests) = run_aside(vec![with_retry(1, reply("42"))]).await;
        assert_eq!(out, Ok(("42".into(), ten_five())));
        assert_eq!(events, [seen(1, RetryScope::Aside)]);
        assert_eq!(requests, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aside_makes_one_attempt_and_reports_the_error_text() {
        let (out, events, requests) = run_aside(vec![
            vec![retrying(1), partial(4), failed()],
            reply("never asked"),
        ])
        .await;
        assert_eq!(
            out,
            Err(ProviderError::Transport("wire cut".into()).to_string())
        );
        assert_eq!(events, [seen(1, RetryScope::Aside)]);
        assert_eq!(requests, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aside_keeps_an_empty_answer_and_names_a_stream_that_ends_without_one() {
        let (out, _, _) = run_aside(vec![reply("")]).await;
        assert_eq!(out, Ok((String::new(), ten_five())));
        let (out, events, _) = run_aside(vec![vec![retrying(1)]]).await;
        assert_eq!(
            out,
            Err("the aside's stream ended without an answer".into())
        );
        assert_eq!(events, [seen(1, RetryScope::Aside)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn aside_notes_a_tool_use_stop_instead_of_running_it() {
        let (out, _, _) = run_aside(vec![ScriptedProvider::text_reply_with_stop(
            "let me look",
            hotl_types::StopReason::ToolUse,
        )])
        .await;
        assert_eq!(
            out.expect("an answer").0,
            "let me look\n(the aside wanted to run a tool — asides can't; ask in the main prompt)"
        );
    }
}
