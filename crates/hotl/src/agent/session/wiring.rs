use crate::agent::paths::data_dir;
use crate::agent::scaffold::post_edit_confined;
use hotl_context::load_system_prompt;
use hotl_engine::SessionDeps;
use hotl_engine::SessionHandle;
use hotl_tools::rules::Rules;
use hotl_tools::sandbox;
use hotl_tools::Registry;
use std::path::PathBuf;
use std::sync::Arc;

/// Spawn a session with `todo_write` *and* `ask_user` registered and wired
/// to *its own* actor. Both tools' sinks need a live sender before the actor
/// exists (the registry is part of `SessionDeps`, which has to be built
/// before `spawn_session` runs), so the command *and* event channels are
/// split via `hotl_engine::session_channel`/`event_channel` +
/// `spawn_session_with_channels` — the same "reach the actor through an mpsc
/// sender" shape `spawn`'s child wiring uses, but pointed at this session
/// rather than a new child. Every session (top-level and child) gets its own
/// checklist and its own question round-trip: each call here builds a fresh
/// registry clone (cheap — `Registry` is Arc-backed) with sinks bound to
/// that particular session, so a child's `todo_write`/`ask_user` can never
/// reach into its parent's session or vice versa.
///
/// Both sinks capture *weak* senders (`.downgrade()`), upgraded on each use,
/// mirroring the actor's own weak-sender pattern
/// (`hotl_engine::spawn_session_with_channels`: "the actor gets only a weak
/// sender"). The registry these sinks live in becomes `SharedDeps.registry`,
/// which the actor holds for the whole of `run()` — a *strong* clone here
/// would be a reference cycle (the actor holding, via its own registry, a
/// strong sender to the very channel it's waiting to see close) and the
/// actor task would never exit: `cmd_rx.recv()` only returns `None` once
/// every strong sender (the handle, and any in-flight turn task) is gone,
/// and a captured strong sink sender would count as one, forever — this is
/// exactly the leak an early cut of `todo_write`'s sink had. An upgrade
/// failure (the handle already dropped, so the channel is closing) just
/// drops the send/resolves to `NoHuman` — nobody is listening any more.
/// What a top-level session's `spawn` tool needs, threaded in per-session
/// (not baked into the shared `Scaffold.registry`) because `fork` needs a
/// reader of *this* session's own published head — see `snapshot_provider`,
/// which holds a `HeadCell` (a `watch::Receiver`), not a sender of any kind.
/// `None` for a child session whose depth or scope rules `spawn` out (0072
/// D9); a child under `[agents] max_depth` gets its own, built by its
/// parent's `HotlChildBuilder` for one level deeper.
pub(crate) struct SpawnRegistration {
    pub(crate) builder: Arc<dyn crate::spawn::ChildBuilder>,
    /// This registration belongs to a child session (0072 D10): its
    /// foreground `spawn` draws no `agents` permit and takes no shared-tree
    /// lock, because the blocked parent already holds both.
    pub(crate) nested: bool,
    /// Register the `remember` tool (0069): only a top-level session under
    /// `[memory] mode = "read-write"`, never headless, never a child.
    pub(crate) memory_write: bool,
    /// `[agents] prefix_stagger_ms` — how long identical siblings queue
    /// behind the first one's first byte.
    pub(crate) prefix_stagger: std::time::Duration,
    /// `[agents] child_idle_secs` / `completion_grace_secs`.
    pub(crate) child_deadlines: (u64, u64),
    pub(crate) concurrency: hotl_tools::concurrency::SessionConcurrency,
    pub(crate) config_dir: PathBuf,
    pub(crate) include_claude: bool,
    /// This session's own store id — what a forked child records as its
    /// parent. Per-session, like the head reader beside it; the builder itself
    /// is process-wide and cannot know it.
    pub(crate) session_id: String,
    /// The `workflow` tool's share (0044): the one process-wide gate and the
    /// configured limits. `None` for a child: `workflow` never nests (D9).
    pub(crate) workflow: Option<(Arc<tokio::sync::Semaphore>, hotl_workflow::Limits)>,
    pub(crate) data_dir: PathBuf,
}

/// What a session's `recall` tool needs (0057 T5), threaded in per-session
/// for the same reason `spawn` is: the built-in `session-log` backend indexes
/// *this* session's own log, which does not exist at scaffold time.
pub(crate) struct RecallRegistration {
    pub(crate) sessions_dir: PathBuf,
    pub(crate) session_id: String,
    pub(crate) backends: Vec<Arc<dyn hotl_retrieval::Retriever>>,
}

pub(crate) fn recall_tool(recall: RecallRegistration) -> hotl_retrieval::RecallTool {
    let RecallRegistration {
        sessions_dir,
        session_id,
        backends,
    } = recall;
    let mut retrievers: Vec<Box<dyn hotl_retrieval::Retriever>> = vec![Box::new(
        hotl_retrieval::session_log::SessionLogRetriever::new(sessions_dir, session_id),
    )];
    retrievers.extend(
        backends
            .into_iter()
            .map(|b| Box::new(b) as Box<dyn hotl_retrieval::Retriever>),
    );
    hotl_retrieval::RecallTool::new(retrievers)
}

#[cfg(test)]
thread_local! {
    pub(crate) static HOOK_SETTINGS_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static RETRIEVAL_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Default)]
pub(crate) struct HookSettings {
    pub(crate) formatters: hotl_tools::formatters::Formatters,
    pub(crate) diagnostics: hotl_tools::diagnostics::Diagnostics,
}

impl HookSettings {
    pub(crate) fn parse(hooks_toml: Option<&str>) -> Self {
        #[cfg(test)]
        HOOK_SETTINGS_PARSES.with(|n| n.set(n.get() + 1));
        let Some(text) = hooks_toml else {
            return Self::default();
        };
        Self {
            formatters: hotl_tools::formatters::Formatters::from_toml(
                text,
                sandbox::probe(),
                post_edit_confined(&sandbox::probe()),
            ),
            diagnostics: hotl_tools::diagnostics::Diagnostics::from_toml(
                text,
                sandbox::probe(),
                post_edit_confined(&sandbox::probe()),
            ),
        }
    }
}

fn build_retrievers(
    backends: Vec<hotl_retrieval::config::BackendConfig>,
    config_dir: &std::path::Path,
) -> (Vec<Arc<dyn hotl_retrieval::Retriever>>, Vec<String>) {
    #[cfg(test)]
    RETRIEVAL_BUILDS.with(|n| n.set(n.get() + 1));
    let (built, warnings) = hotl_retrieval::config::build(backends, config_dir);
    (built.into_iter().map(Arc::from).collect(), warnings)
}

/// A session on a surface that can put a question in front of a human, so it
/// also installs the plan-0026 egress ask sink.
///
/// The split is the enforcement: headless (`-p`, `--schema`) and sub-agent
/// sessions go through [`spawn_session_with_todos`] and never install a sink,
/// which is what makes them deny egress *by construction* rather than by a
/// conditional somebody deletes in a refactor.
pub(crate) fn spawn_interactive_session(
    registry: Registry,
    spawn: Option<SpawnRegistration>,
    recall: Option<RecallRegistration>,
    hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    plan_artifact_path: Option<String>,
    build_deps: impl FnOnce(Arc<Registry>) -> SessionDeps,
) -> SessionHandle {
    spawn_session_inner(
        registry,
        spawn,
        recall,
        hooks,
        true,
        plan_artifact_path,
        false,
        build_deps,
    )
}

/// `is_child`: a sub-agent's session (0072 D9) — `ask_user` tells it nobody
/// is reachable, whatever tools it carries.
#[allow(clippy::type_complexity)]
pub(crate) fn spawn_session_with_todos(
    registry: Registry,
    spawn: Option<SpawnRegistration>,
    recall: Option<RecallRegistration>,
    hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    plan_artifact_path: Option<String>,
    is_child: bool,
    build_deps: impl FnOnce(Arc<Registry>) -> SessionDeps,
) -> SessionHandle {
    spawn_session_inner(
        registry,
        spawn,
        recall,
        hooks,
        false,
        plan_artifact_path,
        is_child,
        build_deps,
    )
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
pub(crate) fn spawn_session_inner(
    mut registry: Registry,
    spawn: Option<SpawnRegistration>,
    recall: Option<RecallRegistration>,
    hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    egress_ask: bool,
    plan_artifact_path: Option<String>,
    is_child: bool,
    build_deps: impl FnOnce(Arc<Registry>) -> SessionDeps,
) -> SessionHandle {
    let (cmd_tx, cmd_rx) = hotl_engine::session_channel();
    let (event_tx, event_rx) = hotl_engine::event_channel();
    // Finding 2 fix: `ask_user`'s sink needs the *same* hooks handle and
    // notification drain the actor below is built with, so a `Blocked`
    // notification fired from `question_sink` both actually happens (Finding
    // 1's drain) and reaches the configured hook at all (Finding 2) —
    // `scaffold()` has already loaded `hooks` by the time any caller reaches
    // this function, so there's no chicken-and-egg here despite the actor
    // not existing yet.
    let notifications = hotl_engine::hooks::NotificationDrain::new();
    let head_cell: HeadCell = Arc::new(std::sync::Mutex::new(None));
    let weak = cmd_tx.downgrade();
    registry.register(Box::new(hotl_tools::TodoWriteTool::new(Arc::new(
        move |todos, decisions| {
            if let Some(tx) = weak.upgrade() {
                let _ = tx.try_send(hotl_engine::SessionCmd::SetTodos { todos, decisions });
            }
        },
    ))));
    // `present_plan` is per-session for the same reason `todo_write` is: its
    // sink holds a sender to *this* actor. The roster hides it whenever plan
    // mode is off (`Registry::without_plan_tools`).
    let weak = cmd_tx.downgrade();
    registry.register(Box::new(hotl_tools::PresentPlanTool::new(
        Arc::new(move |summary, nodes| {
            if let Some(tx) = weak.upgrade() {
                let _ = tx.try_send(hotl_engine::SessionCmd::PresentPlan { summary, nodes });
            }
        }),
        plan_artifact_path.clone(),
    )));
    // A child has nobody reachable from it (0058 T9), whether or not it
    // carries `spawn` (0072 D9): `ask_user` tells it to escalate through its
    // typed return instead of inventing an assumption.
    let question_sink = hotl_engine::question_sink(
        cmd_tx.downgrade(),
        event_tx.downgrade(),
        hooks.clone(),
        notifications.clone(),
    );
    let ask_user = hotl_tools::AskUserTool::new(question_sink.clone());
    registry.register(Box::new(match is_child {
        false => ask_user,
        true => ask_user.with_no_human(hotl_tools::ask::CHILD_NO_HUMAN),
    }));
    // `recall`, always: the `session-log` backend needs no configuration, so
    // the tool is advertised for every session — one schema change at the
    // version boundary, never mid-session.
    if let Some(recall) = recall {
        registry.register(Box::new(recall_tool(recall)));
    }
    if let Some(SpawnRegistration {
        builder,
        nested,
        memory_write,
        prefix_stagger,
        child_deadlines,
        concurrency,
        config_dir,
        include_claude,
        session_id,
        workflow,
        data_dir,
    }) = spawn
    {
        // `remember` (0069): its gate is the confirm, so the sink goes
        // straight to the actor's one writer. Top-level `read-write` only.
        if memory_write {
            registry.register(Box::new(hotl_tools::RememberTool::new(
                hotl_engine::memory_sink(cmd_tx.downgrade()),
            )));
        }
        let snapshot = snapshot_provider(Arc::clone(&head_cell), session_id);
        // `.with_events`: one hop, child to parent — a grandchild's frames
        // reach its own parent's stream, which `drain_child` re-emits.
        registry.register(Box::new(
            crate::spawn::SpawnTool::new(
                builder.clone(),
                config_dir.clone(),
                data_dir.join("spawn"),
                include_claude,
                concurrency,
            )
            .with_prefix_stagger(prefix_stagger)
            .with_deadlines(child_deadlines.0, child_deadlines.1)
            .with_plan(plan_provider(Arc::clone(&head_cell)))
            .with_snapshot(snapshot)
            .with_events(event_tx.downgrade())
            .with_notify(cmd_tx.downgrade())
            .under_parent_permit(nested),
        ));
        // The three verbs for a background child (0072 D1), beside `spawn`.
        registry.register(Box::new(crate::children_tools::WaitTool::new(Some(
            cmd_tx.downgrade(),
        ))));
        registry.register(Box::new(crate::children_tools::SendTool));
        registry.register(Box::new(
            crate::children_tools::ResumeTool::new(Some(cmd_tx.downgrade()))
                .under_parent_permit(nested),
        ));
        // The workflow runner (0044) drives the same child builder; its
        // agents never see it either (`Registry::filtered`), and neither does
        // any child (D9: a batch runner under a batch runner is fan-out
        // squared with one ask).
        if let Some((workflow_gate, workflow_limits)) = workflow {
            registry.register(Box::new(
                crate::workflow::WorkflowTool::new(
                    builder,
                    config_dir,
                    include_claude,
                    data_dir,
                    workflow_limits,
                    workflow_gate,
                )
                .with_prefix_stagger(prefix_stagger)
                // A `human_input` phase asks through the same sink `ask_user`
                // does, so a workflow pause parks and re-issues like any other
                // question.
                .with_ask(question_sink)
                .with_events(event_tx.downgrade()),
            ));
        }
    }
    let deps = build_deps(Arc::new(registry));
    let network_session = deps
        .config
        .network_session
        .clone()
        .unwrap_or_else(|| deps.log.session_id.clone());
    let weak_events = event_tx.downgrade();
    let mut handle = hotl_engine::spawn_session_with_channels(
        deps,
        cmd_tx,
        cmd_rx,
        event_tx,
        event_rx,
        notifications,
    );
    if egress_ask {
        let guard = hotl_tools::net::set_ask_sink(
            &network_session,
            hotl_engine::egress_ask_sink(weak_events, handle.turn_cancel()),
        );
        handle.keep_until_dropped(Box::new(guard));
    }
    // Filled the instant the session exists — and always before any turn
    // (and so any `fork`) can run, since a turn only starts on a prompt.
    *head_cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle.head());
    handle
}

/// Where `spawn_session_with_todos` parks this session's head reader for the
/// `fork` tool, which has to be registered before the session it reads from
/// exists.
pub(crate) type HeadCell =
    Arc<std::sync::Mutex<Option<tokio::sync::watch::Receiver<Arc<hotl_engine::ProjectionHead>>>>>;

/// `fork`'s history seed: reads *this session's own* published projection
/// head — the same epoch-fenced `watch` a turn task refreshes from at sample
/// boundaries (commit-protocol.md §Read invariant), just reached from a tool
/// instead of from inside the engine. A read, never a mailbox round trip, so
/// a fork can no longer queue behind an 8MiB blob ack; and only a
/// `watch::Receiver` is held, so this is a reader and never a second
/// publisher. `None` (the cell is still empty) degrades exactly as a dropped
/// sender used to: `fork` reports it has no history to seed from.
///
/// **`durable` only.** A child is seeded by *committing* the history it
/// inherits, so anything ephemeral in the seed would become durable in the
/// child's own log — permanently, and stale the moment the parent's todo list
/// moves. The reminder's own contract (`hotl_tools::todo::render_reminder`)
/// says never committed; taking one half of the [`hotl_engine::Snapshot`] is
/// what makes that structural here rather than a filter someone must remember.
/// **Lineage, from the same read.** The head's `leaf` is the id of the newest
/// entry applied — which is exactly the entry the durable projection ends at,
/// so taking both from one `borrow()` makes the seed and its fork-point pin
/// coherent by construction rather than by capture order. That matters here
/// more than anywhere else: a forked child's parent is live *by definition*
/// (it just issued the spawn), so an unpinned lineage would have the child
/// replay everything the parent does next.
pub(crate) fn snapshot_provider(cell: HeadCell, session_id: String) -> crate::spawn::SnapshotFn {
    Arc::new(move || {
        let head = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let session_id = session_id.clone();
        Box::pin(async move {
            let head = head?;
            let published = head.borrow();
            Some(crate::spawn::ForkSeed {
                // Boundary rule (0033 Task 5): the store side keeps plain
                // `Item`, so a fork seed deep-copies once, here.
                history: published
                    .snapshot()
                    .durable
                    .iter()
                    .map(|i| (**i).clone())
                    .collect(),
                parent_session_id: session_id,
                parent_tip_entry_id: published.leaf().map(str::to_string),
            })
        })
    })
}

/// Reads *this session's own* plan for a child's brief (0058 T1). The same
/// published-head read `snapshot_provider` does, and a read rather than a
/// mailbox round trip for the same reason: writing a brief must not queue
/// behind an in-flight turn.
fn plan_provider(cell: HeadCell) -> crate::spawn::PlanFn {
    Arc::new(move || {
        let head = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let plan = head.borrow().plan_state();
        (!plan.is_empty()).then_some(plan)
    })
}

/// Builtins + the `mcp` meta-tool (M3a). `spawn` is *not* registered here —
/// it's per-session (see `spawn_session_with_todos`/`SpawnRegistration`), so
/// a `fork` can bind to that session's own actor. `web_fetch` is always
/// registered; `web_search` only when `[web] search` is configured (the
/// `recall` gate).
/// The tool registry, the skill catalog for `/`-dispatch, and the warnings
/// discovery produced.
///
/// INVARIANT: no output from this function — it can run with the alternate
/// screen active, where a stray `eprintln!` corrupts the TUI (T3-23).
/// Warnings are returned to the one caller that owns stdout, matching the
/// pattern `load_rules_with` already establishes in this file. Enforced by
/// `build_registry_has_no_direct_output`.
/// The `[minify]` section, with a warning rather than a silent default when it
/// is present but malformed — a typo'd key that quietly disabled a feature is
/// exactly the thing the returned-warnings channel exists for.
pub(crate) fn minify_config(
    cfg: &crate::config::Config,
) -> (hotl_tools::MinifyConfig, Option<String>) {
    match cfg.minify_toml() {
        None => (hotl_tools::MinifyConfig::default(), None),
        Some(t) => match toml::from_str::<hotl_tools::MinifyConfig>(&t) {
            Ok(parsed) => (parsed, None),
            Err(e) => (
                hotl_tools::MinifyConfig::default(),
                Some(format!("[minify] section ignored ({e}); using defaults")),
            ),
        },
    }
}

pub(crate) fn system_prompt(config_dir: &std::path::Path, cfg: &crate::config::Config) -> String {
    let system = load_system_prompt(config_dir);
    match hotl_tools::minify_prompt_line(&minify_config(cfg).0) {
        Some(line) => format!("{}\n\n{line}", system.trim_end()),
        None => system,
    }
}

pub(crate) fn line_numbers_format(raw: Option<&str>) -> Result<hotl_tools::LineNumbers, String> {
    match raw {
        None => Ok(hotl_tools::LineNumbers::default()),
        Some("padded") => Ok(hotl_tools::LineNumbers::Padded),
        Some("compact") => Ok(hotl_tools::LineNumbers::Compact),
        Some("off") => Ok(hotl_tools::LineNumbers::Off),
        Some(other) => Err(format!(
            "HOTL_READ_LINE_NUMBERS=`{other}` is not one of `padded`, `compact` or `off`, so \
             hotl did not start."
        )),
    }
}

#[allow(clippy::type_complexity)]
/// The skill roster's byte budget (0068 D6): `[skills] catalog_tokens`, else
/// 2 % of the window clamped to 400..=10,000 tokens, converted with the
/// session's tokenizer profile. The tool crate never learns about tokens.
pub(crate) fn skill_catalog_budget_bytes(
    cfg: &crate::config::Config,
    context_window: u64,
    profile: &hotl_context::tokens::TokenProfile,
) -> usize {
    let tokens = cfg
        .skills
        .catalog_tokens
        .map(u64::from)
        .unwrap_or_else(|| (context_window / 50).clamp(400, 10_000));
    (tokens as f64 * f64::from(profile.ascii_chars_per_token.max(1.0))) as usize
}

/// What one `build_registry` walk produced.
pub(crate) struct BuiltRegistry {
    pub(crate) registry: Registry,
    /// `(name, description)` for `/`-dispatch and the ACP `skills` roster.
    pub(crate) skills: Vec<(String, String)>,
    pub(crate) warnings: Vec<String>,
    pub(crate) retrieval: Vec<Arc<dyn hotl_retrieval::Retriever>>,
    pub(crate) hook_settings: HookSettings,
    /// Skills with `paths:` (0068 D3), for the session config.
    pub(crate) skill_paths: Vec<hotl_tools::skills::SkillPathRule>,
    pub(crate) mcp_servers: Vec<hotl_mcp::config::ServerConfig>,
}

pub(crate) fn build_registry(
    cfg: &crate::config::Config,
    config_dir: &std::path::Path,
    cwd: &std::path::Path,
    catalog_budget_bytes: Option<usize>,
    concurrency: hotl_tools::concurrency::SessionConcurrency,
    line_numbers: hotl_tools::LineNumbers,
    rules: Arc<Rules>,
) -> BuiltRegistry {
    let mut discovery_warnings: Vec<String> = Vec::new();
    // Everything is config.toml: [diagnostics] and [[mcp]] sections.
    let hook_settings = HookSettings::parse(cfg.hooks_toml().as_deref());
    discovery_warnings.extend(hook_settings.formatters.warnings().iter().cloned());
    discovery_warnings.extend(hook_settings.diagnostics.warnings().iter().cloned());
    let (mut minify, minify_warning) = minify_config(cfg);
    minify.line_numbers = line_numbers;
    discovery_warnings.extend(minify_warning);
    let mut registry = Registry::builtin_with(
        hook_settings.formatters.clone(),
        hook_settings.diagnostics.clone(),
        minify,
        rules,
    );
    // Agent Plugins (0032): loaded once, feeding both the MCP roster and
    // the skill tier below — one discovery walk, one warnings channel.
    let (plugins, plugin_warnings) = cfg.plugins.load(config_dir, &data_dir());
    discovery_warnings.extend(plugin_warnings);
    // The shared roster composition: `hotl mcp` renders the same call, so
    // the CLI can never disagree with what a turn loads.
    let (servers, mcp_warnings) = crate::config::all_mcp_servers_reporting(cfg, &plugins);
    discovery_warnings.extend(mcp_warnings);
    if !servers.is_empty() {
        let trust = hotl_mcp::trust::TrustStore::load(config_dir);
        registry.register(Box::new(hotl_mcp::McpTool::new(servers.clone(), trust)));
    }
    // Every skill root (0068 D1): hotl's own, the project walk from cwd,
    // plugins, marketplaces, and the user convention dirs — each optional
    // tier switched by its `[skills]` key.
    let (marketplaces, warnings) = cfg.skills.marketplace_roots(config_dir);
    discovery_warnings.extend(warnings);
    let plugin_skills: Vec<(String, Vec<std::path::PathBuf>)> = plugins
        .iter()
        .map(|p| (p.name.clone(), p.skill_dirs.clone()))
        .collect();
    let roots = hotl_tools::skills::SkillRoots {
        catalog_budget_bytes,
        ..hotl_tools::skills::SkillRoots::new(
            config_dir,
            cwd,
            cfg.skills.project.unwrap_or(true),
            cfg.skills.agents.unwrap_or(true),
            cfg.skills.claude.unwrap_or(true),
            marketplaces,
            plugin_skills,
        )
    };
    // One discovery walk: the names for `/`-dispatch and their descriptions
    // come off the same tool that goes into the registry, never a second
    // scan of the roots.
    let mut skills_catalog: Vec<(String, String)> = Vec::new();
    let mut skill_paths = Vec::new();
    let (skills, skill_warnings) = hotl_tools::skills::SkillTool::with_roots(&roots);
    discovery_warnings.extend(skill_warnings);
    if let Some(skills) = skills {
        skills_catalog = skills
            .catalog()
            .map(|(n, d)| (n.to_string(), d.to_string()))
            .collect();
        skill_paths = skills.path_rules().to_vec();
        registry.register(Box::new(skills));
    }
    // `recall` is registered per session (`RecallRegistration`), not here: its
    // built-in `session-log` backend indexes *this* session's own log, and no
    // session exists yet. Configured `[[retrieval]]` entries are parsed once,
    // here, so a bad entry warns at startup rather than at first search.
    let retrieval_entries = cfg
        .retrieval_toml()
        .and_then(|t| toml::from_str::<hotl_retrieval::config::RetrievalConfig>(&t).ok())
        .map(|c| c.backends)
        .unwrap_or_default();
    let mut retrieval = Vec::new();
    if !retrieval_entries.is_empty() {
        let (built, warnings) = build_retrievers(retrieval_entries, config_dir);
        retrieval = built;
        discovery_warnings.extend(warnings);
    }
    // `web_fetch` needs no backend — always registered, gated by the human
    // (Permission::Ask) and by the process-wide [network] egress policy.
    // Cloned (shared `Arc` semaphores, not a fresh budget) before the move
    // below: `web_search`, registered next, draws from the same `requests`
    // semaphore, not a second, ungoverned lane.
    let search_concurrency = concurrency.clone();
    registry.register(Box::new(hotl_tools::web::WebFetchTool::new(concurrency)));
    // `web_search` is backend-pluggable and absent unless `[web] search` is
    // configured — nothing phones home by default (the `recall`/MCP gate).
    let web_search = cfg
        .web_toml()
        .and_then(|t| toml::from_str::<hotl_tools::web::WebConfig>(&t).ok())
        .and_then(|c| c.search);
    if let Some(search) = web_search {
        // The API key is a *name of an env var*, not the key itself, and is
        // never stored in config.toml (the `api_key_helper` rule) — read
        // once, here, at registration.
        let api_key = search
            .api_key_env
            .as_deref()
            .and_then(|name| std::env::var(name).ok())
            .filter(|v| !v.trim().is_empty());
        let backend = hotl_tools::web::SearchBackend {
            url: search.url,
            api_key,
            result_cap: search.result_cap,
        };
        registry.register(Box::new(hotl_tools::web::WebSearchTool::new(
            backend,
            search_concurrency,
        )));
    }
    // Capability subtraction, last: with no POSIX shell the `bash` tool leaves
    // the registry entirely, so the model is told it is unavailable rather than
    // handed a shell whose grammar the deny rules cannot analyze.
    let registry = match hotl_tools::shell::resolve_shell() {
        Ok(_) => registry,
        Err(why) => {
            discovery_warnings.push(format!("the `bash` tool is unavailable: {why}"));
            hotl_tools::filter_for_shell(registry, false)
        }
    };
    BuiltRegistry {
        registry,
        skills: skills_catalog,
        warnings: discovery_warnings,
        retrieval,
        hook_settings,
        skill_paths,
        mcp_servers: servers,
    }
}
