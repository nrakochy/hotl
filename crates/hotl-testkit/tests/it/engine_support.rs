use hotl_engine::{EngineConfig, Outcome};
use hotl_provider::{ProviderError, ScriptedProvider, StreamEvent};
use hotl_testkit::Harness;
use hotl_tools::Registry;
use hotl_types::{Item, SyntheticReason};
use serde_json::json;

pub(crate) fn cfg() -> EngineConfig {
    EngineConfig {
        max_turns: 6,
        ..Default::default()
    }
}

pub(crate) fn is_steer<I: std::borrow::Borrow<Item>>(i: &I) -> bool {
    matches!(
        i.borrow(),
        Item::User {
            synthetic: Some(SyntheticReason::Steer),
            ..
        }
    )
}

pub(crate) fn cfg_with(mode: hotl_engine::AckMode) -> EngineConfig {
    EngineConfig {
        ack_mode: mode,
        ..cfg()
    }
}

/// A permission-free call that stays running long enough for a steer to
/// arrive mid-batch. Deliberately path-free and ask-free: the two ack
/// modes are compared on the *normalized transcript*, and a `bash` ask
/// would put a freshly-minted `pending_ask` id (and a tempdir path) into
/// it, which normalization does not erase and which differs per run
/// regardless of ack mode.
struct Dawdle;

impl hotl_tools::Tool for Dawdle {
    fn name(&self) -> &'static str {
        "dawdle"
    }
    fn description(&self) -> &str {
        "waits, then answers"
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
    fn run<'a>(
        &'a self,
        _input: serde_json::Value,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> futures_util::future::BoxFuture<'a, hotl_tools::ToolOutcome> {
        Box::pin(async {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            hotl_tools::ToolOutcome::ok("waited")
        })
    }
}

pub(crate) fn dawdle_registry() -> Registry {
    let mut reg = Registry::builtin();
    reg.register(Box::new(Dawdle));
    reg
}

/// The steer-during-tools scenario, driven through both ack modes.
///
/// Seeded with [`anchored_history`] so the mispredict path is exercised
/// *with rolling anchors present* — the cancelled speculation and the
/// sequential rebuild both plan over a history that has already crossed a
/// stride boundary. The seed is a projection seed only, so the normalized
/// transcripts these callers compare are unaffected.
pub(crate) async fn steered_tool_turn(mode: hotl_engine::AckMode) -> Harness {
    let mut h = Harness::with_items_and_registry(
        vec![
            ScriptedProvider::tool_call("t1", "dawdle", json!({})),
            ScriptedProvider::text_reply("Done, and noted your steer."),
        ],
        cfg_with(mode),
        anchored_history(),
        dawdle_registry(),
    );
    h.steer_on_tool_start = Some("also check the README".into());
    let outcome = h.prompt_and_wait("run the thing").await;
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    h
}

/// A request with its MOIM turn-context block replaced by a constant.
///
/// MOIM is the **sanctioned ephemeral suffix** (commit-protocol.md
/// §Causal groups): it carries a wall-clock timestamp and the working
/// directory, is regenerated on both paths, rides after the cache marker
/// and never persists. The cache key is session identity (0045 D1) and
/// the two runs compared are two sessions, so it is normalized too.
/// Everything else is what byte-identity is claimed over.
pub(crate) fn without_moim(req: &hotl_provider::SamplingRequest) -> hotl_provider::SamplingRequest {
    hotl_provider::SamplingRequest {
        turn_context: Some("<MOIM>".into()),
        cache_key: None,
        output_format: None,
        ..req.clone()
    }
}

/// A session driven past its compaction trigger. Window 1000 → trigger at
/// 800, tail budget 300: a big first tool result, then a sample that
/// "reports" 750 tokens, so the next estimate crosses the trigger and the
/// turn folds. Shared by the golden fold test and the two cache claims
/// about it, so all three are talking about the same fold.
pub(crate) async fn compacting_session() -> Harness {
    let cfg = EngineConfig {
        context_window: 1000,
        max_turns: 10,
        ..Default::default()
    };
    let scripts = vec![
        ScriptedProvider::tool_call(
            "t1",
            "bash",
            json!({"command": format!("echo {}", "A".repeat(1100))}),
        ),
        tool_call_reporting(
            "t2",
            "bash",
            json!({"command": format!("echo {}", "B".repeat(200))}),
            750,
        ),
        ScriptedProvider::text_reply("GOAL: digest of earlier work"),
        ScriptedProvider::text_reply("finished after compaction"),
    ];
    let mut h = Harness::new(scripts, cfg);
    let outcome = h.prompt_and_wait("summarize both outputs").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "finished after compaction".into()
        }
    );
    h
}

/// A synthetic history long enough that the breakpoint planner has already
/// placed a rolling anchor before the scenario's own turn starts — 14
/// user/assistant pairs, so 28 wire blocks and a crossing at block 15.
///
/// Case 9's byte-identity claim is only interesting where the two build
/// paths have anchors to disagree about, and it is strongest where the
/// speculated tail crosses the *next* stride boundary: the sample-2
/// request carries an anchor the sample-1 request did not.
///
/// Seeded through `initial_items`, so it is a projection seed and never
/// reaches the log — normalized-transcript comparisons are unaffected.
pub(crate) fn anchored_history() -> Vec<Item> {
    (0..14)
        .flat_map(|i| {
            vec![
                Item::User {
                    text: format!("earlier request {i}"),
                    synthetic: None,
                    images: Vec::new(),
                },
                Item::Assistant {
                    blocks: vec![json!({"type": "text", "text": format!("earlier reply {i}")})],
                    model: None,
                },
            ]
        })
        .collect()
}

/// A tool-call sample whose Completed reports a chosen input_tokens —
/// compaction tests anchor on provider-reported usage (A12b), so the
/// script must be able to "report" a nearly-full window.
pub(crate) fn tool_call_reporting(
    id: &str,
    name: &str,
    input: serde_json::Value,
    input_tokens: u64,
) -> Vec<Result<StreamEvent, ProviderError>> {
    let mut script = ScriptedProvider::tool_call(id, name, input);
    if let Some(Ok(StreamEvent::Completed { usage, .. })) = script.last_mut() {
        usage.input_tokens = input_tokens;
    }
    script
}
