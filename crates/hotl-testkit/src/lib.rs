//! Golden-transcript testkit.
//!
//! Scripted completions drive the *real* actor/turn/persistence stack; tests
//! assert on the normalized persisted transcript — the log is the canon, so
//! the log is what gets golden-checked. Determinism comes from the commit
//! protocol: the log fixes exactly one order for every interleaving the
//! harness can produce.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use hotl_engine::{
    spawn_session, AskReply, EngineConfig, EngineEvent, LedgerSummary, Outcome, SessionHandle,
};
use hotl_provider::{Provider, ProviderError, SamplingRequest, ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Registry};
use hotl_types::{Entry, Item};

pub use hotl_provider::ScriptedProvider as Scripted;

pub struct Harness {
    pub handle: SessionHandle,
    pub provider: Arc<ScriptedProvider>,
    /// Debug strings of every event seen, in order.
    pub seen: Vec<String>,
    log_path: std::path::PathBuf,
    /// Extra temp dirs whose lifetime must match the harness (scenario
    /// fixtures the scripted tools read/write) — kept, not leaked.
    extra_dirs: Vec<tempfile::TempDir>,
    /// Answer for every Ask event (T1: defaults to Allow).
    pub ask_reply: AskReply,
    /// One-shot steer to send when the next ToolStart is observed.
    pub steer_on_tool_start: Option<String>,
    /// One-shot steer to send when the next stream delta is observed — i.e.
    /// *inside* a sample window. Deterministic only with
    /// [`Harness::with_paused_completion`], which holds the stream open long
    /// enough for the steer to reach the actor before the sample closes.
    pub steer_on_text_delta: Option<String>,
    /// The last `TurnDone`'s misprediction count (0050 T5).
    pub mispredictions: u32,
    /// Every `EngineEvent::LedgerReport` seen, in order (§S1 instrument).
    pub ledger_reports: Vec<LedgerSummary>,
    /// The session log's live `sync_data()` counter — the group-commit
    /// counter assertions (commit-protocol.md §Test obligations) read it
    /// after the log itself has moved into the session.
    fsyncs: Arc<std::sync::atomic::AtomicU64>,
    /// The writer's test-only ack gate (0033 Task 10): closed = durable
    /// groups are written+synced but their acks are withheld. Detached
    /// before the log moves into the session, like `fsyncs`.
    pub pause_acks: Arc<std::sync::atomic::AtomicBool>,
    sync_delay_us: Arc<std::sync::atomic::AtomicU64>,
    /// Detached fault injector — seals the log on the next write.
    fault: Box<dyn Fn(hotl_store::WriteFault) + Send + Sync>,
}

/// Wraps the scripted provider so every stream stalls for `pause` right
/// before its terminal `Completed` event. That stall is the *sample window*:
/// with the `Completed` pair committing as a pipelined causal group
/// (commit-protocol.md §Causal groups), it is the only place a scenario can
/// deterministically land a steer between "the request went out" and "the
/// assistant item is durable" — the interleaving 72a6f1b is about.
struct PausedCompletion {
    inner: Arc<ScriptedProvider>,
    pause: std::time::Duration,
}

impl Provider for PausedCompletion {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> futures_util::stream::BoxStream<'static, Result<StreamEvent, ProviderError>> {
        use futures_util::StreamExt;
        let pause = self.pause;
        Box::pin(self.inner.stream(req).then(move |event| async move {
            if matches!(event, Ok(StreamEvent::Completed { .. })) {
                tokio::time::sleep(pause).await;
            }
            event
        }))
    }
}

/// A wrapper the harness installs between the engine and the scripted
/// provider — see [`Harness::build_wrapped`].
type ProviderWrap = Box<dyn FnOnce(Arc<ScriptedProvider>) -> Arc<dyn Provider>>;

impl Harness {
    /// The harness working directory (the engine's `cwd` for subdir hints;
    /// also a scratch space for files the scripted tools touch).
    pub fn dir(&self) -> &std::path::Path {
        self.sessions_dir()
    }

    /// Tie a fixture temp dir's lifetime to the harness (it is removed when
    /// the harness drops, instead of being forgotten and leaked on disk).
    pub fn keep_dir(&mut self, dir: tempfile::TempDir) {
        self.extra_dirs.push(dir);
    }

    /// The session log this harness writes — for scenarios whose scripted
    /// tools have to read the canon while the turn is still running.
    pub fn log_path(&self) -> &std::path::Path {
        &self.log_path
    }

    /// The directory that log lives in — what `hotl_store::replay_chain`
    /// takes. A fork scenario seeds itself by replaying its parent from disk
    /// (the production path), not by copying the parent's in-memory items.
    pub fn sessions_dir(&self) -> &std::path::Path {
        self.log_path
            .parent()
            .expect("the harness log always lives in its temp dir")
    }

    /// This session's store id — the other half of `replay_chain`'s arguments.
    pub fn session_id(&self) -> &str {
        self.log_path
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("the harness log is named <ulid>.jsonl")
    }
}

impl Harness {
    pub fn new(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
    ) -> Self {
        Self::with_items(scripts, config, Vec::new())
    }

    /// Construct a harness with a pre-seeded projection **and its own system
    /// prompt**. The system string is byte-stable for a session's lifetime by
    /// construction, so the only way to vary it is at construction — which is
    /// exactly what the fork cache proof's negative control has to do.
    pub fn with_items_and_system(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
        system: &str,
    ) -> Self {
        Self::build_wrapped_with_system(
            scripts,
            config,
            initial_items,
            None,
            Registry::builtin(),
            Rules::default(),
            false,
            None,
            system,
        )
    }

    /// Construct a harness with a pre-seeded projection (resume scenarios).
    pub fn with_items(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
    ) -> Self {
        Self::build(scripts, config, initial_items, None)
    }

    /// Construct a harness with extension hooks (M5 scenarios).
    pub fn with_hooks(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        hooks: Arc<dyn hotl_engine::hooks::Hooks>,
    ) -> Self {
        Self::build_with(
            scripts,
            config,
            Vec::new(),
            Some(hooks),
            Registry::builtin(),
        )
    }

    /// Hooks and a custom registry at once (0072: a scripted tool registers
    /// a child, the session-end hook checks it was stopped first).
    pub fn with_hooks_and_registry(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        hooks: Arc<dyn hotl_engine::hooks::Hooks>,
        registry: Registry,
    ) -> Self {
        Self::build_with(scripts, config, Vec::new(), Some(hooks), registry)
    }

    /// Construct a harness with a custom tool registry (concurrency probes,
    /// scripted tools).
    pub fn with_registry(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        registry: Registry,
    ) -> Self {
        Self::build_with(scripts, config, Vec::new(), None, registry)
    }

    /// Construct a harness with a pre-seeded projection *and* a custom
    /// registry. The cache-prefix scenarios need both at once: a history long
    /// enough that the breakpoint planner has already placed a rolling anchor,
    /// and the scripted tools whose batches grow it.
    pub fn with_items_and_registry(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
        registry: Registry,
    ) -> Self {
        Self::build_with(scripts, config, initial_items, None, registry)
    }

    /// Construct a harness with a custom tool registry and the writer's
    /// `sync_data()` no-op'd (`hotl_store::SessionLog::set_sync_noop`) — the
    /// §S1 loop-overhead CI gate's scenario, isolating measured overhead
    /// from real disk sync latency.
    pub fn with_registry_sync_noop(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        registry: Registry,
    ) -> Self {
        Self::build_full(
            scripts,
            config,
            Vec::new(),
            None,
            registry,
            Rules::default(),
            true,
        )
    }

    fn build(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
        hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    ) -> Self {
        Self::build_with(scripts, config, initial_items, hooks, Registry::builtin())
    }

    /// Construct a harness whose every sample stalls before completing — see
    /// [`PausedCompletion`]. Pair with [`Harness::steer_on_text_delta`].
    pub fn with_paused_completion(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        pause: std::time::Duration,
    ) -> Self {
        Self::build_wrapped(
            scripts,
            config,
            Vec::new(),
            None,
            Registry::builtin(),
            Rules::default(),
            false,
            Some(Box::new(move |inner| {
                Arc::new(PausedCompletion { inner, pause })
            })),
        )
    }

    pub fn with_gated_completion(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
    ) -> (Self, gate::Gate) {
        let slot: Arc<std::sync::Mutex<Option<gate::Gate>>> = Arc::default();
        let out = Arc::clone(&slot);
        let harness = Self::build_wrapped(
            scripts,
            config,
            Vec::new(),
            None,
            Registry::builtin(),
            Rules::default(),
            false,
            Some(Box::new(move |inner| {
                let gated = gate::GatedProvider::before_completed(inner);
                *out.lock().expect("gate slot") = Some(gated.gate());
                Arc::new(gated)
            })),
        );
        let gate = slot
            .lock()
            .expect("gate slot")
            .take()
            .expect("the wrap ran while the harness was built");
        (harness, gate)
    }

    /// Construct a harness with custom permission rules (mode/deny/admin
    /// scenarios).
    pub fn with_rules(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        rules: Rules,
    ) -> Self {
        Self::with_rules_and_registry(scripts, config, rules, Registry::builtin())
    }

    /// Rules *and* a custom registry. The per-session tools (`recall`,
    /// `present_plan`) are registered by the binary, not by
    /// `Registry::builtin`, so a roster scenario that means to price them has
    /// to hand them in.
    pub fn with_rules_and_registry(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        rules: Rules,
        registry: Registry,
    ) -> Self {
        Self::build_full(scripts, config, Vec::new(), None, registry, rules, false)
    }

    fn build_with(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
        hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
        registry: Registry,
    ) -> Self {
        Self::build_full(
            scripts,
            config,
            initial_items,
            hooks,
            registry,
            Rules::default(),
            false,
        )
    }

    fn build_full(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
        hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
        registry: Registry,
        rules: Rules,
        sync_noop: bool,
    ) -> Self {
        Self::build_wrapped(
            scripts,
            config,
            initial_items,
            hooks,
            registry,
            rules,
            sync_noop,
            None,
        )
    }

    /// `wrap`, when present, sits between the engine and the scripted
    /// provider: the harness keeps the `ScriptedProvider` for `requests()`
    /// and `push_script`, while the engine talks to the wrapper.
    #[allow(clippy::too_many_arguments)]
    fn build_wrapped(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
        hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
        registry: Registry,
        rules: Rules,
        sync_noop: bool,
        wrap: Option<ProviderWrap>,
    ) -> Self {
        Self::build_wrapped_with_system(
            scripts,
            config,
            initial_items,
            hooks,
            registry,
            rules,
            sync_noop,
            wrap,
            session::DEFAULT_SYSTEM,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_wrapped_with_system(
        scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>,
        config: EngineConfig,
        initial_items: Vec<Item>,
        hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
        registry: Registry,
        rules: Rules,
        sync_noop: bool,
        wrap: Option<ProviderWrap>,
        system: &str,
    ) -> Self {
        // The store's own throwaway log: one discipline for "where does a
        // temp log live", shared with `hotl -p --ephemeral`.
        let mut log = SessionLog::create_ephemeral(&config.model, None, Masker::empty(), 0)
            .expect("session log");
        if sync_noop {
            log.set_sync_noop(true);
        }
        let fsyncs = log.fsync_counter();
        let pause_acks = log.pause_ack_handle();
        let sync_delay_us = log.sync_delay_handle();
        let fault = Box::new(log.fault_injector());
        let log_path = log.path().to_path_buf();
        // Mirror the binary's `record_fresh_seed`: a session's seed is part of
        // the projection it runs with, so it has to be part of the log too —
        // otherwise a replay (and so any fork of this session) reconstructs the
        // conversation one block short of what actually went on the wire.
        for item in &initial_items {
            log.append(&hotl_types::EntryPayload::Item { item: item.clone() }, 0)
                .expect("seed append");
        }
        let provider = Arc::new(ScriptedProvider::new(scripts));
        let engine_provider: Arc<dyn Provider> = match wrap {
            Some(wrap) => wrap(Arc::clone(&provider)),
            None => provider.clone(),
        };
        let mut deps = session::session_deps(engine_provider, log);
        deps.registry = Arc::new(registry);
        deps.rules = Arc::new(rules);
        deps.system = system.into();
        deps.hooks = hooks;
        deps.initial_items = initial_items;
        deps.config = config;
        let handle = spawn_session(deps);
        Self {
            handle,
            provider,
            seen: Vec::new(),
            log_path,
            extra_dirs: Vec::new(),

            ask_reply: AskReply::Allow,
            steer_on_tool_start: None,
            steer_on_text_delta: None,
            mispredictions: 0,
            ledger_reports: Vec::new(),
            fsyncs,
            pause_acks,
            sync_delay_us,
            fault,
        }
    }

    /// `sync_data()` calls the session's writer has completed so far.
    pub fn fsync_count(&self) -> u64 {
        self.fsyncs.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Close (`true`) or open (`false`) the writer's ack gate — see
    /// [`Harness::pause_acks`].
    pub fn pause_writer(&self, paused: bool) {
        self.pause_acks
            .store(paused, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn delay_syncs(&self, delay: std::time::Duration) {
        self.sync_delay_us.store(
            delay.as_micros() as u64,
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// Inject a one-shot write fault at the session's writer.
    pub fn inject_fault(&self, fault: hotl_store::WriteFault) {
        (self.fault)(fault);
    }

    /// Send a prompt and drain events until the turn finishes.
    pub async fn prompt_and_wait(&mut self, text: &str) -> Outcome {
        self.handle.prompt(text.to_string()).await;
        self.wait_for_outcome().await
    }

    pub async fn commands_handled(&self) {
        tokio::time::timeout(session::WAIT_LIMIT, self.handle.jobs())
            .await
            .expect("the session stopped answering commands");
    }

    pub async fn wait_for_outcome(&mut self) -> Outcome {
        loop {
            let event = tokio::time::timeout(session::WAIT_LIMIT, self.handle.events.recv())
                .await
                .unwrap_or_else(|_| panic!("event timeout; seen so far: {:#?}", self.seen))
                .expect("event channel closed");
            self.seen.push(format!("{event:?}"));
            match event {
                EngineEvent::Ask { reply, .. } => {
                    let _ = reply.send(self.ask_reply.clone());
                }
                EngineEvent::ToolStart { .. } => {
                    if let Some(steer) = self.steer_on_tool_start.take() {
                        self.handle.steer(steer).await;
                    }
                }
                EngineEvent::TextDelta(_) | EngineEvent::ThinkingDelta(_) => {
                    if let Some(steer) = self.steer_on_text_delta.take() {
                        self.handle.steer(steer).await;
                    }
                }
                EngineEvent::TurnDone {
                    outcome,
                    mispredictions,
                    ..
                } => {
                    self.mispredictions = mispredictions;
                    return outcome;
                }
                EngineEvent::LedgerReport(summary) => self.ledger_reports.push(summary),
                _ => {}
            }
        }
    }

    /// The persisted entry kinds, in order — the coarse golden signature.
    pub fn kinds(&self) -> Vec<String> {
        session::kinds(&self.log_path)
    }

    /// The full normalized transcript: ids/parents/timestamps zeroed so runs
    /// are byte-comparable.
    pub fn transcript(&self) -> String {
        self.entries()
            .iter()
            .map(|e| {
                let mut v = serde_json::to_value(e).expect("entry to value");
                v["id"] = "ID".into();
                v["parent_id"] = if e.parent_id.is_some() {
                    "PARENT".into()
                } else {
                    serde_json::Value::Null
                };
                v["ts_ms"] = 0.into();
                if let Some(h) = v.pointer_mut("/payload/header") {
                    h["session_id"] = "SESSION".into();
                    h["created_at_ms"] = 0.into();
                }
                v.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn entries(&self) -> Vec<Entry> {
        session::entries(&self.log_path)
    }

    /// Conversation items as persisted, in order.
    pub fn items(&self) -> Vec<Item> {
        session::items(&self.log_path)
    }

    /// (tool name, input) for every persisted assistant tool_use, in log order
    /// — the *trajectory* a scenario produced.
    pub fn tool_calls(&self) -> Vec<(String, serde_json::Value)> {
        self.items()
            .iter()
            .filter_map(|i| match i {
                Item::Assistant { blocks, .. } => Some(hotl_types::assistant_tool_uses(blocks)),
                _ => None,
            })
            .flatten()
            .map(|tu| (tu.name, tu.input))
            .collect()
    }

    /// Assert on the tool-call sequence a scenario produced (not just entry
    /// kinds). Panics — with both sequences — when the mode's relation fails.
    pub fn assert_trajectory(&self, expected: &[&str], mode: TrajectoryMatch) {
        let actual: Vec<String> = self.tool_calls().into_iter().map(|(n, _)| n).collect();
        let ok = match mode {
            TrajectoryMatch::Exact => actual
                .iter()
                .map(String::as_str)
                .eq(expected.iter().copied()),
            TrajectoryMatch::Unordered => {
                let mut a: Vec<&str> = actual.iter().map(String::as_str).collect();
                let mut e = expected.to_vec();
                a.sort_unstable();
                e.sort_unstable();
                a == e
            }
            TrajectoryMatch::Subset => is_subsequence(expected, &actual),
        };
        assert!(
            ok,
            "trajectory {mode:?} failed:\n expected: {expected:?}\n actual:   {actual:?}"
        );
    }
}

/// How `assert_trajectory` relates the expected names to the actual sequence.
#[derive(Debug, Clone, Copy)]
pub enum TrajectoryMatch {
    /// Exactly this sequence, in order.
    Exact,
    /// The same multiset of names, any order.
    Unordered,
    /// These names appear in order (an in-order subsequence).
    Subset,
}

/// A one-sample script whose assistant turn calls several tools in one batch.
pub fn tool_batch(
    calls: &[(&str, &str, serde_json::Value)],
) -> Vec<Result<StreamEvent, ProviderError>> {
    let blocks: Vec<serde_json::Value> = calls
        .iter()
        .map(|(id, name, input)| {
            serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": input})
        })
        .collect();
    vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::Completed {
            stop: hotl_types::StopReason::ToolUse,
            usage: hotl_types::TokenUsage {
                input_tokens: 10,
                output_tokens: 8,
                ..Default::default()
            },
            blocks,
        }),
    ]
}

/// Is `needles` an in-order subsequence of `haystack`?
fn is_subsequence(needles: &[&str], haystack: &[String]) -> bool {
    let mut it = haystack.iter();
    needles.iter().all(|n| it.any(|h| h == n))
}

pub fn test_runtime() -> tokio::runtime::Runtime {
    hotl_test_macros::test_runtime()
}

pub fn stays_live<F: std::future::Future>(future: F) -> std::time::Duration {
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::{Duration, Instant};
    struct Watch {
        since_tick: Instant,
        parked_at: Option<Instant>,
        parked: Duration,
        held: Duration,
    }
    impl Watch {
        fn tick(&mut self) {
            let busy = self.since_tick.elapsed().saturating_sub(self.parked);
            self.held = self.held.max(busy);
            self.since_tick = Instant::now();
            self.parked = Duration::ZERO;
        }
    }
    fn lock(watch: &Mutex<Watch>) -> MutexGuard<'_, Watch> {
        watch.lock().unwrap_or_else(|e| e.into_inner())
    }
    let watch = Arc::new(Mutex::new(Watch {
        since_tick: Instant::now(),
        parked_at: None,
        parked: Duration::ZERO,
        held: Duration::ZERO,
    }));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_park({
            let watch = Arc::clone(&watch);
            move || lock(&watch).parked_at = Some(Instant::now())
        })
        .on_thread_unpark({
            let watch = Arc::clone(&watch);
            move || {
                let mut watch = lock(&watch);
                if let Some(at) = watch.parked_at.take() {
                    watch.parked += at.elapsed();
                }
            }
        })
        .build()
        .expect("a test runtime");
    runtime.block_on(async {
        lock(&watch).since_tick = Instant::now();
        let ticker = tokio::spawn({
            let watch = Arc::clone(&watch);
            async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    lock(&watch).tick();
                }
            }
        });
        tokio::task::yield_now().await;
        future.await;
        ticker.abort();
        let mut watch = lock(&watch);
        watch.tick();
        watch.held
    })
}

/// The cache-assert vocabulary: what "the durable prefix only ever grew"
/// means on the wire, expressed once so every cache claim in the workspace is
/// the same claim.
///
/// Public because the property is not one crate's: a *fork*'s first request
/// has to extend its *parent's* last request byte for byte, which is a
/// cross-session version of exactly what `assert_stable_cache_prefix` says
/// within one. Asserting that from a second hand-rolled comparison would let
/// the two definitions of "unchanged prefix" drift.
pub mod fake_anthropic;
pub mod gate;
pub mod process;
pub mod retrieval;
pub mod session;
pub mod tmux;

pub use process::{own_process_output_with, runs_in_its_own_process, runs_in_its_own_process_with};
pub use session::{
    entries, event_name, items, kinds, next_event, run_to_done, session_deps, WAIT_LIMIT,
};

pub mod wire {
    use std::sync::Arc;

    use hotl_provider::SamplingRequest;

    /// The API's cache lookback, in wire content blocks. A marker further than
    /// this past the nearest entry the previous request wrote cannot see it,
    /// and the segment before it re-bills at write price.
    pub const CACHE_LOOKBACK: usize = 20;

    /// The API's per-request `cache_control` budget (a fifth is a 400).
    pub const MARKER_BUDGET: usize = 4;

    /// The request as the wire would carry it with **only its durable half**:
    /// ephemeral tail emptied, MOIM dropped. Built by re-serializing the
    /// `SamplingRequest` (the `without_moim` pattern), never by fishing
    /// messages back out of a built body — a tail user message is
    /// byte-indistinguishable from a durable one once it is JSON, which is
    /// precisely why the split had to happen upstream of the serializer.
    pub fn durable_wire_body(req: &SamplingRequest) -> serde_json::Value {
        parsed(&hotl_provider_anthropic::wire_body(&SamplingRequest {
            ephemeral_tail: Arc::new(Vec::new()),
            turn_context: None,
            ..req.clone()
        }))
    }

    /// `wire_body` returns the final bytes (0033 Task 6); the structural
    /// helpers here still want a tree to walk.
    pub fn parsed(body: &str) -> serde_json::Value {
        serde_json::from_str(body).expect("a wire body is valid JSON")
    }

    /// Every `cache_control` key removed, recursively.
    ///
    /// Markers are *metadata*: they are not part of the prefix the API hashes,
    /// so moving one between requests does not invalidate an entry. "The same
    /// conversation, grown" therefore has to compare equal whether or not an
    /// anchor rolled — which is exactly what makes anchor-rolling safe.
    pub fn without_markers(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.iter()
                    .filter(|(k, _)| k.as_str() != "cache_control")
                    .map(|(k, val)| (k.clone(), without_markers(val)))
                    .collect(),
            ),
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(without_markers).collect())
            }
            other => other.clone(),
        }
    }

    /// Every `cache_control` in a built body, counted structurally.
    pub fn count_markers(v: &serde_json::Value) -> usize {
        match v {
            serde_json::Value::Object(map) => {
                usize::from(map.contains_key("cache_control"))
                    + map.values().map(count_markers).sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter().map(count_markers).sum(),
            _ => 0,
        }
    }

    /// 1-based wire content-block index of every marker in `messages` — the
    /// coordinate space the lookback counts in. The prefix marker (system, or
    /// the last tool def) sits *before* block 1 and is represented by the
    /// implicit start position 0.
    pub fn marker_positions(body: &serde_json::Value) -> Vec<usize> {
        let mut idx = 0usize;
        let mut out = Vec::new();
        for msg in body["messages"].as_array().expect("messages") {
            for block in msg["content"].as_array().expect("content") {
                idx += 1;
                if block.get("cache_control").is_some() {
                    out.push(idx);
                }
            }
        }
        out
    }

    /// Every marker's `ttl` (`None` = plain, i.e. the API's default 5m), in
    /// the order the API parses the prompt: tools, then system, then messages
    /// in wire order. That order is what "longer TTL before shorter" is a
    /// claim about.
    pub fn marker_ttls_in_prompt_order(body: &serde_json::Value) -> Vec<Option<String>> {
        let mut out = Vec::new();
        let mut take = |v: &serde_json::Value| {
            if let Some(cc) = v.get("cache_control") {
                out.push(cc.get("ttl").and_then(|t| t.as_str()).map(String::from));
            }
        };
        for section in ["tools", "system"] {
            for entry in body[section].as_array().into_iter().flatten() {
                take(entry);
            }
        }
        for msg in body["messages"].as_array().expect("messages") {
            for block in msg["content"].as_array().expect("content") {
                take(block);
            }
        }
        out
    }

    /// Claims 2 and 3, held over one request: the marker budget, and TTL
    /// ordering (the API requires longer-lived breakpoints to precede
    /// shorter-lived ones).
    pub fn assert_marker_budget_and_ttl_order(req: &SamplingRequest, label: &str) {
        let body = parsed(&hotl_provider_anthropic::wire_body(req));
        let markers = count_markers(&body);
        assert!(
            markers <= MARKER_BUDGET,
            "{label}: {markers} cache_control markers exceeds the API budget of \
             {MARKER_BUDGET}:\n{body:#}"
        );
        let ttls = marker_ttls_in_prompt_order(&body);
        if let Some(plain) = ttls.iter().position(Option::is_none) {
            assert!(
                ttls[plain..].iter().all(|t| t.as_deref() != Some("1h")),
                "{label}: a 1h marker follows a plain (5m) one — longer TTLs must \
                 come first: {ttls:?}"
            );
        }
    }

    /// Is `earlier`'s durable body a **structural prefix** of `later`'s: the
    /// same system, the same tools, and every message `earlier` carried still
    /// present, unchanged, at the same index? Markers are ignored (see
    /// [`without_markers`]) — a rolled anchor is growth, not a rewrite.
    pub fn is_structural_prefix(earlier: &serde_json::Value, later: &serde_json::Value) -> bool {
        if without_markers(&earlier["system"]) != without_markers(&later["system"])
            || without_markers(&earlier["tools"]) != without_markers(&later["tools"])
        {
            return false;
        }
        let a = earlier["messages"].as_array().expect("messages");
        let b = later["messages"].as_array().expect("messages");
        a.len() <= b.len()
            && a.iter()
                .zip(b)
                .all(|(x, y)| without_markers(x) == without_markers(y))
    }

    // ─────────── Responses-dialect twins (GPT-5.6 explicit breakpoints, 0046) ───────────

    /// Responses-dialect twin of [`durable_wire_body`]: tail and MOIM
    /// stripped, explicit markers forced on (the gate lives in the provider,
    /// not the renderer).
    pub fn responses_durable_body(req: &SamplingRequest) -> serde_json::Value {
        serde_json::from_str(&hotl_provider_openai_responses::wire_body(
            &SamplingRequest {
                ephemeral_tail: Arc::new(Vec::new()),
                turn_context: None,
                ..req.clone()
            },
            true,
        ))
        .expect("a rendered body is JSON")
    }

    /// Every `prompt_cache_breakpoint` in a Responses body, counted
    /// structurally — the twin of [`count_markers`].
    pub fn count_breakpoints(v: &serde_json::Value) -> usize {
        match v {
            serde_json::Value::Object(map) => {
                usize::from(map.contains_key("prompt_cache_breakpoint"))
                    + map.values().map(count_breakpoints).sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter().map(count_breakpoints).sum(),
            _ => 0,
        }
    }

    /// Indices into `input` whose item carries a breakpoint.
    pub fn responses_marker_positions(body: &serde_json::Value) -> Vec<usize> {
        body["input"]
            .as_array()
            .expect("input")
            .iter()
            .enumerate()
            .filter(|(_, item)| count_breakpoints(item) > 0)
            .map(|(i, _)| i)
            .collect()
    }

    /// `instructions`, `tools` and the first `earlier.input.len()` input items
    /// equal byte for byte — markers included, because OpenAI hashes the
    /// marked block as part of the prefix and placement is append-stable by
    /// design (no anchor ever rolls on this dialect).
    pub fn is_responses_prefix(earlier: &serde_json::Value, later: &serde_json::Value) -> bool {
        if earlier["instructions"] != later["instructions"] || earlier["tools"] != later["tools"] {
            return false;
        }
        let a = earlier["input"].as_array().expect("input");
        let b = later["input"].as_array().expect("input");
        a.len() <= b.len() && a.iter().zip(b).all(|(x, y)| x == y)
    }

    /// Every input index that carries a marker in `earlier` carries one in
    /// `later`: sample N+1 re-presents sample N's newest marker over the same
    /// prefix, so the read hits before any write.
    pub fn responses_markers_are_append_stable(
        earlier: &serde_json::Value,
        later: &serde_json::Value,
    ) -> bool {
        let a = responses_marker_positions(earlier);
        let b = responses_marker_positions(later);
        b.starts_with(&a)
    }

    /// Indices `i` where request `i + 1` broke the prefix relation with
    /// request `i`. Empty for an ordinary session; exactly one across a
    /// compaction fold, which is the only sanctioned discontinuity.
    pub fn cache_prefix_breaks(requests: &[SamplingRequest]) -> Vec<usize> {
        requests
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| {
                !is_structural_prefix(&durable_wire_body(&pair[0]), &durable_wire_body(&pair[1]))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// THE suite. Over a sequence of requests one session actually issued:
    ///
    /// 1. every request's durable body is a structural prefix of the next's;
    /// 2. no request exceeds the `cache_control` budget;
    /// 3. no plain marker precedes a `1h` one in prompt order;
    /// 4. the lookback guarantee, in its two halves — (4a) the **deepest**
    ///    entry request N wrote is reachable from a marker in request N+1
    ///    (else the longest cached prefix N+1 can find is shallower than the
    ///    one N just paid to write, and everything past it re-bills — this is
    ///    the billing claim); and (4b) no marker is more than a lookback past
    ///    the nearest marker at or before it, counting request N's markers,
    ///    request N+1's own shallower markers, and the start.
    ///
    /// Claim 4 is the one a byte-identity test cannot make: it is a statement
    /// about two *different* requests, and it is what the original bug broke.
    ///
    /// Claim 4a is therefore not a universal property of the planner: a
    /// fixture whose single turn appends ≥3 stride crossings at once (a
    /// ~45+ block user-role turn) will fail it even though the code is
    /// behaving exactly as designed — see the budget-exhaustion note in
    /// `cache_plan`'s module doc. That one request legitimately re-bills its
    /// history once and self-heals on the next sample, so such a fixture
    /// needs its own assertion, not this one.
    ///
    /// (4b) deliberately admits N+1's own shallower markers as chain links.
    /// Not because a deeper breakpoint can *read* one — within a single
    /// request the lookup runs against entries that already existed, and
    /// nothing can read an entry this same request is still creating. The
    /// reason is that the content between N+1's own markers is **new**: it has
    /// to be written this request no matter where the markers sit, so there is
    /// no miss to price. What matters is the state afterwards — entries now
    /// exist at both positions, so the chain N+2 walks back through is intact.
    /// Requiring every marker to reach a marker of N alone would fail on
    /// correct code: a request that adds an anchor deeper than anything the
    /// previous request marked is exactly what a growing history is supposed
    /// to do.
    pub fn assert_stable_cache_prefix(requests: &[SamplingRequest]) {
        assert!(
            requests.len() >= 2,
            "a cross-request claim needs at least two requests"
        );
        for (i, req) in requests.iter().enumerate() {
            assert_marker_budget_and_ttl_order(req, &format!("request {i}"));
        }
        let breaks = cache_prefix_breaks(requests);
        assert!(
            breaks.is_empty(),
            "the durable prefix must only ever grow; it changed at {breaks:?}"
        );
        for (i, pair) in requests.windows(2).enumerate() {
            // The start (0) is always an entry: the prefix marker on
            // system/tools seals everything before block 1.
            let written: Vec<usize> = std::iter::once(0)
                .chain(marker_positions(&durable_wire_body(&pair[0])))
                .collect();
            let now = marker_positions(&durable_wire_body(&pair[1]));
            let deepest = *written.last().expect("0 is always written");

            // (4a) the billing claim.
            assert!(
                now.iter()
                    .any(|m| *m >= deepest && m - deepest <= CACHE_LOOKBACK),
                "requests {i}->{}: nothing in {now:?} can see the deepest entry \
                 request {i} wrote (block {deepest}) from within the \
                 {CACHE_LOOKBACK}-block lookback — the history past it re-bills",
                i + 1
            );

            // (4b) no marker outruns the chain.
            let mut reachable = written.clone();
            for p in &now {
                let nearest = reachable
                    .iter()
                    .copied()
                    .filter(|q| q <= p)
                    .max()
                    .expect("0 is always a candidate");
                assert!(
                    p - nearest <= CACHE_LOOKBACK,
                    "requests {i}->{}: the marker at block {p} is {} blocks past the \
                     nearest reachable entry ({reachable:?}) — outside the \
                     {CACHE_LOOKBACK}-block lookback",
                    i + 1,
                    p - nearest
                );
                reachable.push(*p);
                reachable.sort_unstable();
            }
        }
    }
}
