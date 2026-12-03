use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use hotl_engine::{spawn_session, EngineConfig, EngineEvent, SessionDeps, SessionHandle};
use hotl_platform::SystemClock;
use hotl_provider::{ProviderError, SamplingRequest, ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Permission, Registry, Tool, ToolOutcome};
use hotl_types::{StopReason, TokenUsage, UserImage};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::alloc_count::{armed_runtime, measure, Counts};

const MIB: usize = 1 << 20;

struct Big;

impl Tool for Big {
    fn name(&self) -> &'static str {
        "big"
    }
    fn description(&self) -> &str {
        "returns a large result"
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn permission(&self, _input: &Value) -> Permission {
        Permission::None
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, _input: Value, _cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move { ToolOutcome::ok("x".repeat(MIB)) })
    }
}

fn registry() -> Registry {
    let mut registry = Registry::builtin();
    registry.register(Box::new(Big));
    registry
}

fn session(
    provider: Arc<ScriptedProvider>,
    dir: &std::path::Path,
    config: EngineConfig,
) -> SessionHandle {
    let log = SessionLog::create(dir, &config.model, None, Masker::empty(), 0).expect("log");
    spawn_session(SessionDeps {
        concurrency: Default::default(),
        provider,
        registry: Arc::new(registry()),
        rules: Arc::new(Rules::default()),
        sandbox_enforced: false,
        clock: Arc::new(SystemClock),
        log,
        system: "sys".into(),
        cwd: dir.to_path_buf(),
        hooks: None,
        initial_items: Vec::new(),
        initial_todos: Vec::new(),
        initial_goal: None,
        initial_decisions: Vec::new(),
        plan_files: None,
        config,
    })
}

async fn until_done(handle: &mut SessionHandle) {
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(60), handle.events.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        match ev {
            EngineEvent::Ask { reply, .. } => {
                let _ = reply.send(hotl_engine::AskReply::Allow);
            }
            EngineEvent::TurnDone { .. } => break,
            _ => {}
        }
    }
}

fn calls(uses: &[(&str, &str, Value)]) -> Vec<Result<StreamEvent, ProviderError>> {
    let blocks = uses
        .iter()
        .map(
            |(id, name, input)| json!({"type": "tool_use", "id": id, "name": name, "input": input}),
        )
        .collect();
    vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::Completed {
            stop: StopReason::ToolUse,
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 8,
                ..Default::default()
            },
            blocks,
        }),
    ]
}

fn no_eviction() -> EngineConfig {
    EngineConfig {
        evict_threshold_tokens: 0,
        evict_overrides: Vec::new(),
        context_window: 10_000_000,
        ..Default::default()
    }
}

fn one_turn(
    scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
    config: EngineConfig,
    floor: usize,
    prompt: (String, Vec<UserImage>),
) -> (Counts, Vec<SamplingRequest>) {
    let rt = armed_runtime();
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(scripts));
    let mut handle = rt.block_on(async { session(Arc::clone(&provider), dir.path(), config) });
    let ((), counts) = measure(floor, || {
        rt.block_on(async {
            handle.prompt_with(prompt.0, prompt.1).await;
            until_done(&mut handle).await;
        })
    });
    drop(handle);
    (counts, provider.requests())
}

fn report(name: &str, counts: Counts) {
    eprintln!(
        "{name}: allocations={} bytes={} large={} large_bytes={}",
        counts.allocations, counts.bytes, counts.large, counts.large_bytes
    );
}

#[test]
fn one_tool_call_with_a_one_mib_result_without_eviction() {
    let (counts, _) = one_turn(
        vec![
            ScriptedProvider::tool_call("t1", "big", json!({})),
            ScriptedProvider::text_reply("done"),
        ],
        no_eviction(),
        MIB,
        ("go".into(), Vec::new()),
    );
    report("one call, eviction off", counts);
    assert!(counts.large <= 10, "{counts:?}");
}

#[test]
fn one_tool_call_with_a_one_mib_result_with_default_eviction() {
    let (counts, _) = one_turn(
        vec![
            ScriptedProvider::tool_call("t1", "big", json!({})),
            ScriptedProvider::text_reply("done"),
        ],
        EngineConfig::default(),
        MIB,
        ("go".into(), Vec::new()),
    );
    report("one call, default eviction", counts);
}

#[test]
fn two_identical_calls_with_a_one_mib_result_without_eviction() {
    let (counts, _) = one_turn(
        vec![
            calls(&[("t1", "big", json!({})), ("t2", "big", json!({}))]),
            ScriptedProvider::text_reply("done"),
        ],
        no_eviction(),
        MIB,
        ("go".into(), Vec::new()),
    );
    report("two identical calls, eviction off", counts);
    assert!(counts.large <= 15, "{counts:?}");
}

#[test]
fn a_prompt_with_one_mib_of_text_and_a_one_mib_image() {
    let image = UserImage {
        media_type: "image/png".into(),
        data: Arc::from("A".repeat(MIB)),
    };
    let (counts, requests) = one_turn(
        vec![ScriptedProvider::text_reply("done")],
        no_eviction(),
        MIB,
        ("y".repeat(MIB), vec![image]),
    );
    report("prompt fast path, 1 MiB text + 1 MiB image", counts);
    assert!(counts.large <= 6, "{counts:?}");
    let prints: Vec<u64> = requests.iter().map(request_fingerprint).collect();
    assert_eq!(prints, [0xe855_abe9_2b65_8bb7]);
}

#[test]
fn a_second_text_only_turn() {
    let rt = armed_runtime();
    let dir = tempfile::tempdir().expect("tempdir");
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_reply("first"),
        ScriptedProvider::text_reply("second"),
    ]));
    let mut handle =
        rt.block_on(async { session(Arc::clone(&provider), dir.path(), EngineConfig::default()) });
    rt.block_on(async {
        handle.prompt("first".into()).await;
        until_done(&mut handle).await;
    });
    let ((), counts) = measure(usize::MAX, || {
        rt.block_on(async {
            handle.prompt("second".into()).await;
            until_done(&mut handle).await;
        })
    });
    drop(handle);
    report("second text-only turn", counts);
    assert!(counts.allocations <= 300, "{counts:?}");
}

#[test]
fn later_calls_under_a_folder_whose_hint_is_already_in_history() {
    let rt = armed_runtime();
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/AGENTS.md"), "r".repeat(256 * 1024)).unwrap();
    for name in ["a", "b", "c", "d", "e"] {
        std::fs::write(dir.path().join(format!("sub/{name}.rs")), "fn f() {}\n").unwrap();
    }
    let read = |id: &str, name: &str| {
        let path = dir.path().join(format!("sub/{name}.rs"));
        ScriptedProvider::tool_call(id, "read", json!({"path": path}))
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        read("t1", "a"),
        ScriptedProvider::text_reply("first"),
        read("t2", "b"),
        read("t3", "c"),
        read("t4", "d"),
        read("t5", "e"),
        ScriptedProvider::text_reply("second"),
    ]));
    let mut handle =
        rt.block_on(async { session(Arc::clone(&provider), dir.path(), EngineConfig::default()) });
    rt.block_on(async {
        handle.prompt("first".into()).await;
        until_done(&mut handle).await;
    });
    let ((), counts) = measure(256 * 1024, || {
        rt.block_on(async {
            handle.prompt("second".into()).await;
            until_done(&mut handle).await;
        })
    });
    drop(handle);
    report("four later calls under a hinted folder", counts);
    assert!(counts.large <= 1, "{counts:?}");
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn request_fingerprint(request: &SamplingRequest) -> u64 {
    let pinned = json!({
        "model": request.model,
        "max_tokens": request.max_tokens,
        "system": &*request.system,
        "items": request.items.iter().map(|i| serde_json::to_value(&**i).unwrap()).collect::<Vec<_>>(),
        "tail": request.ephemeral_tail.iter().map(|i| serde_json::to_value(&**i).unwrap()).collect::<Vec<_>>(),
    });
    fnv(pinned.to_string().as_bytes())
}

#[test]
fn the_requests_around_a_large_tool_result_are_unchanged() {
    let (_, requests) = one_turn(
        vec![
            calls(&[("t1", "big", json!({})), ("t2", "big", json!({}))]),
            ScriptedProvider::text_reply("done"),
        ],
        no_eviction(),
        usize::MAX,
        ("go".into(), Vec::new()),
    );
    let samples: Vec<&SamplingRequest> = requests
        .iter()
        .filter(|r| r.max_tokens != 1 && !r.tools.is_empty())
        .collect();
    let prints: Vec<u64> = samples.iter().map(|r| request_fingerprint(r)).collect();
    assert_eq!(prints, [0xcd47_86d8_9816_dd89, 0xceee_1c79_aaa1_7aa3]);
    let roster = serde_json::to_string(&registry().without_plan_tools().defs()).unwrap();
    for request in samples {
        assert_eq!(serde_json::to_string(&*request.tools).unwrap(), roster);
    }
}

#[test]
#[ignore]
fn the_image_scan_each_sample_used_to_pay() {
    for len in [2_000usize, 20_000] {
        let items: Vec<Arc<hotl_types::Item>> = (0..len)
            .map(|n| {
                Arc::new(hotl_types::Item::User {
                    text: format!("message {n}"),
                    synthetic: None,
                    images: if n % 50 == 0 {
                        vec![UserImage {
                            media_type: "image/png".into(),
                            data: Arc::from("QUJD"),
                        }]
                    } else {
                        Vec::new()
                    },
                })
            })
            .collect();
        let rounds = 2_000u32;
        let started = std::time::Instant::now();
        let mut total = 0usize;
        for _ in 0..rounds {
            total += hotl_context::tokens::image_b64_bytes(std::hint::black_box(&items));
        }
        let per_scan = started.elapsed() / rounds;
        eprintln!("{len} items: {per_scan:?} per scan, two scans per sample ({total})");
    }
}
