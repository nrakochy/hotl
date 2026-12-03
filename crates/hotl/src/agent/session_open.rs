use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Surface {
    Interactive,
    Headless,
}

pub(crate) struct OpenSpec<'a> {
    pub lineage: Option<Resumed>,
    pub is_fork: bool,
    pub name: Option<String>,
    pub worktree: Option<crate::acp::WorktreeArg>,
    pub no_worktree: bool,
    pub base: PathBuf,
    pub home: LogHome<'a>,
    pub surface: Surface,
    pub goal: Option<String>,
    pub extra_items: Vec<hotl_types::Item>,
    pub client_mcp: Vec<hotl_mcp::config::ServerConfig>,
    pub replay: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenError {
    Usage(String),
    Failed(String),
}

impl OpenError {
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Failed(_) => 1,
        }
    }
}

impl From<OpenError> for String {
    fn from(e: OpenError) -> Self {
        match e {
            OpenError::Usage(m) | OpenError::Failed(m) => m,
        }
    }
}

pub(crate) struct Opened {
    pub session: crate::acp::SessionOpen,
    pub root: Option<PathBuf>,
    pub running_model: String,
    pub log_path: PathBuf,
    pub startup_fsyncs: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub plan_files: Option<hotl_engine::PlanFiles>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub memory_files: Option<hotl_engine::MemoryFiles>,
}

pub(crate) fn headless_spec<'a>(
    args: &mut Args,
    lineage: Option<Resumed>,
    is_fork: bool,
    base: PathBuf,
    store: &'a std::path::Path,
) -> OpenSpec<'a> {
    let name = args.name.take().or_else(|| {
        lineage
            .as_ref()
            .filter(|_| !is_fork)
            .and_then(|l| l.inherited_name.clone())
    });
    OpenSpec {
        lineage,
        is_fork,
        name,
        worktree: args.worktree.take(),
        no_worktree: args.no_worktree,
        base,
        home: if args.ephemeral {
            LogHome::Ephemeral
        } else {
            LogHome::Store(store)
        },
        surface: Surface::Headless,
        goal: args.goal.take(),
        extra_items: Vec::new(),
        client_mcp: Vec::new(),
        replay: false,
    }
}

pub(crate) fn serve_spec<'a>(
    name: Option<String>,
    worktree: Option<crate::acp::WorktreeArg>,
    lineage: Option<Resumed>,
    base: PathBuf,
    store: &'a std::path::Path,
) -> OpenSpec<'a> {
    let name = name.or_else(|| match &lineage {
        Some(l) => l.inherited_name.clone(),
        None => crate::tui::implied_name(worktree.as_ref()),
    });
    OpenSpec {
        lineage,
        is_fork: false,
        name,
        worktree,
        no_worktree: false,
        base,
        home: LogHome::Store(store),
        surface: Surface::Interactive,
        goal: None,
        extra_items: Vec::new(),
        client_mcp: Vec::new(),
        replay: false,
    }
}

pub(crate) fn structured_spec<'a>(
    name: Option<String>,
    schema: &serde_json::Value,
    base: PathBuf,
    store: &'a std::path::Path,
) -> OpenSpec<'a> {
    OpenSpec {
        lineage: None,
        is_fork: false,
        name,
        worktree: None,
        no_worktree: false,
        base,
        home: LogHome::Store(store),
        surface: Surface::Headless,
        goal: None,
        extra_items: vec![crate::structured::contract_item(schema)],
        client_mcp: Vec::new(),
        replay: false,
    }
}

pub(crate) fn open_session(
    scaffold: &mut Scaffold,
    spec: OpenSpec<'_>,
) -> Result<Opened, OpenError> {
    let current_cfg =
        crate::config::Config::load(&config_dir()).map_err(|e| OpenError::Failed(e.to_string()))?;
    open_session_in(scaffold, spec, &current_cfg, &EnvSecrets)
}

pub(crate) fn open_session_in(
    scaffold: &mut Scaffold,
    spec: OpenSpec<'_>,
    current_cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<Opened, OpenError> {
    if let LogHome::Store(dir) = spec.home {
        scaffold.use_sessions_dir(dir.to_path_buf());
    }
    if let Some(arg) = &spec.worktree {
        hotl_store::worktree::SessionWorktree::precheck(&spec.base, arg.name())
            .map_err(OpenError::Usage)?;
    }
    let log = create_session_log_in(
        spec.home,
        &scaffold.model,
        scaffold.masker(),
        scaffold.clock.now_ms(),
        spec.lineage.as_ref(),
        spec.is_fork,
    )
    .map_err(OpenError::Failed)?;
    if matches!(spec.home, LogHome::Ephemeral) {
        scaffold.use_sessions_dir(log.dir().to_path_buf());
    }
    let mut opened = open_on_log(scaffold, spec, log, current_cfg, secrets)?;
    if let Some(dirs) = scaffold.housekeeping.clone() {
        let started = crate::housekeeping::start(
            dirs,
            opened.log_path.clone(),
            crate::gc::policy(&current_cfg.retention),
            scaffold.masker(),
        );
        opened.session.warnings.extend(started);
    }
    Ok(opened)
}

fn open_on_log(
    scaffold: &mut Scaffold,
    spec: OpenSpec<'_>,
    mut log: SessionLog,
    current_cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<Opened, OpenError> {
    let OpenSpec {
        lineage: resumed,
        is_fork,
        name: requested,
        worktree: worktree_arg,
        no_worktree,
        base,
        home: _,
        surface,
        goal,
        extra_items,
        client_mcp,
        replay,
    } = spec;
    // §Task 4 (mode-derived 1h TTL): `hotl tui`/`hotl acp` sessions are
    // human-approval-gated and long-lived — pauses > 5 min are the dominant
    // cost pattern, and the stable prefix and rolling anchors are read every
    // sample, so the 1h write premium pays for itself interactively. Set
    // AFTER `scaffold()` returns, on the config `Scaffold::deps` clones per
    // session — `spawn_builder`'s captured config predates this mutation
    // (see `HotlChildBuilder::spawn_child`), so children are unaffected.
    if surface == Surface::Interactive {
        scaffold.config.cache_ttl = CacheTtl::OneHour;
    }
    log_or_stop(
        &mut log,
        &hotl_types::EntryPayload::CwdSet {
            path: dunce::canonicalize(&base)
                .unwrap_or_else(|_| base.clone())
                .display()
                .to_string(),
        },
        scaffold.clock.now_ms(),
        "the working directory",
    )
    .map_err(OpenError::Failed)?;
    // Copy-forward: the resumed name lives in this log too, so listing
    // and name resolution stay a single-file scan.
    if let Some(n) = &requested {
        log_or_stop(
            &mut log,
            &hotl_types::EntryPayload::Rename { name: n.clone() },
            scaffold.clock.now_ms(),
            "the session name",
        )
        .map_err(OpenError::Failed)?;
    }
    // The title copies forward the same way (0071 T4); a fork inherits
    // neither label (D-A3).
    let resumed_color = resumed.as_ref().and_then(|r| r.color.clone());
    let inherited_title = resumed
        .as_ref()
        .filter(|_| !is_fork)
        .and_then(|r| r.title.clone());
    if let Some(t) = &inherited_title {
        log_or_stop(
            &mut log,
            &hotl_types::EntryPayload::Title { title: t.clone() },
            scaffold.clock.now_ms(),
            "the session title",
        )
        .map_err(OpenError::Failed)?;
    }
    // Title once, on the first completed turn, unless the session already
    // has a name or a title (a resumed one is never re-titled).
    let auto_title = surface == Surface::Interactive
        && scaffold.auto_title
        && requested.is_none()
        && inherited_title.is_none();
    // Copy-forward the inherited mode too (same reasoning as the name):
    // this log is now the single-file source of truth for `hotl resume`.
    // An unrecognized mode string (a future build's mode this binary
    // doesn't know) copies forward as history but never overrides —
    // `mode_override` stays `None`, so the session keeps its own default.
    let inherited_mode = resumed.as_ref().and_then(|r| r.mode.clone());
    let mode_override = inherited_mode
        .as_deref()
        .and_then(hotl_tools::rules::PermissionMode::from_str);
    // A log written before plan became its own axis says `mode: "plan"`.
    // That turns the overlay on and leaves the mode alone — it never
    // named one. An explicit `PlanSet` (newer log) outranks it.
    let legacy_plan = inherited_mode
        .as_deref()
        .is_some_and(hotl_tools::rules::is_legacy_plan_word);
    let plan_override = resumed
        .as_ref()
        .and_then(|r| r.plan)
        .or(legacy_plan.then_some(true));
    copy_forward_mode(
        &mut log,
        inherited_mode,
        mode_override,
        legacy_plan,
        plan_override,
        scaffold.clock.now_ms(),
    )
    .map_err(OpenError::Failed)?;
    // A resumed `/model` switch (0067): run it when this machine can
    // serve it, else warn and run the configured model. A fork inherits
    // the model too (it is the history's dialect). The entry copies
    // forward so this log is self-contained.
    let configured_spec = {
        let (p, m) = selected_model(current_cfg, secrets);
        format!("{p}/{m}")
    };
    let mut running_spec = configured_spec.clone();
    let mut resumed_model: Option<ResumedModel> = None;
    let mut model_notices: Vec<String> = Vec::new();
    if let Some(spec) = resumed.as_ref().and_then(|r| r.model.clone()) {
        if spec != configured_spec {
            match resolve_switch(current_cfg, secrets, &spec) {
                Ok((switch, mut switch_warnings)) => {
                    model_notices.append(&mut switch_warnings);
                    running_spec = switch.spec.clone();
                    log_or_stop(
                        &mut log,
                        &hotl_types::EntryPayload::ModelSet {
                            model: switch.spec.clone(),
                        },
                        scaffold.clock.now_ms(),
                        "the model",
                    )
                    .map_err(OpenError::Failed)?;
                    resumed_model = Some(ResumedModel {
                        dialect_changed: switch.provider.is_some(),
                        switch,
                    });
                }
                Err(e) => model_notices.push(format!(
                    "this session last ran `{spec}`, which this machine cannot serve ({e}); \
                     running the configured model instead"
                )),
            }
        }
    }
    // Copy-forward the inherited effort, same shape as the mode: this log
    // is the single-file source of truth for `hotl resume`. An
    // unrecognized level (a future build's rung) copies forward as history
    // but leaves this session on its configured default.
    let effort_override = resumed
        .as_ref()
        .and_then(|r| r.effort.clone())
        .map(|raw| raw.and_then(|s| s.parse::<Effort>().ok()));
    if let Some(e) = effort_override {
        log_or_stop(
            &mut log,
            &hotl_types::EntryPayload::EffortSet {
                effort: e.map(|e| e.as_str().to_string()),
            },
            scaffold.clock.now_ms(),
            "the effort level",
        )
        .map_err(OpenError::Failed)?;
    }
    if let Some(g) = &goal {
        log_or_stop(
            &mut log,
            &hotl_types::EntryPayload::GoalSet {
                condition: Some(g.clone()),
                outcome: None,
            },
            scaffold.clock.now_ms(),
            "the goal",
        )
        .map_err(OpenError::Failed)?;
    }
    // Unlike name/mode, the inherited todos are *not* copy-forwarded
    // into this log: `hotl_store::replay`/`session_name` never need a
    // single-file todos scan the way listing needs the name, and
    // re-appending here would durably log a second `Todos` entry this
    // session never actually wrote (`SetTodos` was never called). The
    // list instead seeds the actor's starting state directly below.
    let inherited_todos = resumed
        .as_ref()
        .map(|r| r.todos.clone())
        .unwrap_or_default();
    let inherited_decisions = resumed
        .as_ref()
        .map(|r| r.decisions.clone())
        .unwrap_or_default();
    // Like todos, the goal seeds the actor directly and is never
    // copy-forwarded (chain replay already finds the parent's `GoalSet`).
    // A fork never inherits it, even at the head (0034 decision 6): a
    // fork exists to be redirected, and inheriting would immediately
    // spend money driving the parent's target — mirroring "a fork never
    // auto-continues".
    let inherited_goal = goal.or_else(|| {
        if is_fork {
            None
        } else {
            resumed.as_ref().and_then(|r| r.goal.clone())
        }
    });
    // The effective mode this session will actually run under: the
    // inherited-and-coerced override, else the configured default. The
    // same value `deps()` hands the actor — computed once, reported once,
    // never inferred by a client.
    let mode = mode_override
        .map(hotl_tools::rules::enforced_mode)
        .unwrap_or_else(|| scaffold.rules.mode())
        .as_str()
        .to_string();
    let plan = plan_override.unwrap_or_else(|| scaffold.rules.plan());
    let session_id = log.session_id.clone();
    // The session root (0065): a new worktree, the chain's reopened, or
    // the main checkout. `-w` on a fork opens a new one and does not
    // inherit the parent's.
    let opened = match (
        &worktree_arg,
        resumed.as_ref().and_then(|r| r.worktree.clone()),
    ) {
        (Some(arg), _) => Some(
            open_worktree(&base, scaffold.clock.now_ms(), &mut log, arg)
                .map_err(OpenError::Failed)?,
        ),
        (None, Some(inherited)) => reopen_worktree(
            &base,
            scaffold.clock.now_ms(),
            &mut log,
            &inherited,
            resumed.as_ref().map_or("", |r| r.parent_id.as_str()),
            no_worktree,
        )
        .map_err(OpenError::Failed)?,
        (None, None) => None,
    };
    let root = opened
        .as_ref()
        .map(|o| o.lease.path().to_path_buf())
        .or_else(|| (base != scaffold.cwd).then(|| base.clone()));
    let (plan_files, mut memory_files) = match &root {
        Some(r) => files_for_root(
            scaffold.plan_files.as_ref(),
            scaffold.plan_repo_dir.as_deref(),
            scaffold.config.memory_files.as_ref(),
            r,
        ),
        None => (
            scaffold.plan_files.clone(),
            scaffold.config.memory_files.clone(),
        ),
    };
    if surface == Surface::Headless {
        clamp_headless_memory(&mut memory_files);
    }
    let git = session_git(
        scaffold.take_early_git(),
        resumed.is_none(),
        root.as_deref(),
        &scaffold.cwd,
    );
    let (mut initial, mut notices) = session_context_with(
        scaffold,
        &resumed,
        plan,
        root.as_deref(),
        opened.as_ref().map(|o| o.note.as_str()),
        plan_files.as_ref(),
        memory_files.as_ref(),
        git,
    );
    crate::timing::mark("seed_built");
    initial.extend(extra_items);
    if let Some(o) = &opened {
        if resumed.is_some() {
            notices.push(o.note.clone());
        }
    }
    notices.append(&mut model_notices);
    if resumed.is_none() {
        record_fresh_seed(&mut log, &initial, scaffold.clock.now_ms())
            .map_err(OpenError::Failed)?;
    }
    crate::timing::mark("seed_logged");
    let startup_fsyncs = log.fsync_count();
    // What the open reply needs, taken before the engine-spawn closure
    // moves the inherited state (0040): the client seeds its status
    // surface from these, or it lies by omission at open (§5.7). The
    // wire mirrors the engine even for an unrecognized inherited level —
    // it parsed to `Some(None)` above, so both run the provider default.
    let todos_wire = inherited_todos.clone();
    let effort_wire = effort_override.map(|o| o.map(|e| e.as_str().to_string()));
    // Compared against the model actually running (0067): a resumed
    // switch this machine serves is not a change.
    let running_bare = running_spec
        .split_once('/')
        .map_or(running_spec.as_str(), |(_, m)| m);
    let previous_model = resumed
        .as_ref()
        .map(|r| r.parent_model.clone())
        .filter(|m| {
            let bare = m.split_once('/').map_or(m.as_str(), |(_, b)| b);
            bare != running_bare
        });
    let open_model = (running_spec != configured_spec).then(|| running_spec.clone());
    let worktree_wire = opened.as_ref().map(|o| {
        (
            o.lease.path().display().to_string(),
            o.lease.branch().to_string(),
        )
    });
    let history = resumed
        .as_ref()
        .filter(|_| replay)
        .map(|r| r.items.clone())
        .unwrap_or_default();
    let plan_artifact = plan_files
        .as_ref()
        .map(|f| f.dir.join("current.md").display().to_string());
    let mut session_registry = scaffold.registry_rooted(root.as_deref());
    let mcp_warnings = if client_mcp.is_empty() {
        Vec::new()
    } else {
        let (merged, warnings) = crate::acp_map::merge_mcp(&scaffold.mcp_servers, client_mcp);
        session_registry.replace(Box::new(hotl_mcp::McpTool::new(
            merged,
            hotl_mcp::trust::TrustStore::load(&scaffold.config_dir),
        )));
        warnings
    };
    let deps_root = root.clone();
    let log_path = log.path().to_path_buf();
    let opened_plan_files = plan_files.clone();
    let opened_memory_files = memory_files.clone();
    let mut spawn_reg = scaffold.spawn_registration(session_id.clone(), root.as_deref());
    let recall_reg = scaffold.recall_registration(session_id.clone());
    let hooks = scaffold.hooks.clone();
    let scaffold: &Scaffold = scaffold;
    let build_deps = |registry| {
        let mut deps = scaffold.deps_with_model(
            log,
            initial,
            Inherited {
                mode: mode_override,
                plan: plan_override,
                effort: effort_override,
                auto_title,
            },
            inherited_todos,
            inherited_decisions,
            inherited_goal.clone(),
            resumed_model,
        );
        deps.registry = registry;
        if let Some(r) = &deps_root {
            deps.cwd = r.clone();
        }
        deps.plan_files = plan_files;
        deps.config.memory_files = memory_files;
        deps
    };
    let handle = match surface {
        Surface::Interactive => spawn_interactive_session(
            session_registry,
            Some(spawn_reg),
            Some(recall_reg),
            hooks,
            plan_artifact,
            build_deps,
        ),
        Surface::Headless => {
            spawn_reg.memory_write = false;
            spawn_session_with_todos(
                session_registry,
                Some(spawn_reg),
                Some(recall_reg),
                hooks,
                plan_artifact,
                false,
                build_deps,
            )
        }
    };
    crate::timing::mark("actor");
    let session = crate::acp::SessionOpen {
        handle,
        color: resumed_color,
        worktree: worktree_wire,
        lease: opened.map(|o| o.lease),
        name: requested,
        mode,
        plan,
        goal: inherited_goal,
        todos: todos_wire,
        effort: effort_wire,
        previous_model,
        memory_mode: scaffold
            .config
            .memory_files
            .as_ref()
            .map(|f| f.mode.as_str().to_string()),
        // Display-only: what a bare `/effort` reports as the session
        // default. The engine already holds the same resolved value.
        default_effort: scaffold.config.effort.map(|e| e.as_str().to_string()),
        effort_schedule: scaffold.config.effort_schedule.map(|s| s.to_string()),
        // This log's own id — the one a later `session/load` (and so
        // `_hotl/session/reload_config`) must name to replay this chain.
        session_id,
        warnings: notices,
        mcp_warnings,
        title: inherited_title,
        model: open_model,
        history,
    };
    Ok(Opened {
        session,
        root,
        running_model: running_spec,
        log_path,
        startup_fsyncs,
        plan_files: opened_plan_files,
        memory_files: opened_memory_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Keys;

    impl SecretStore for Keys {
        fn get(&self, name: &str) -> Option<String> {
            match name {
                "ANTHROPIC_API_KEY" => Some("sk-ant-x".into()),
                "HOTL_ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:9".into()),
                _ => None,
            }
        }
    }

    async fn test_scaffold() -> (Scaffold, crate::config::Config) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "").unwrap();
        let cfg = crate::config::Config::load(dir.path()).unwrap();
        let Ok((provider, model, key_source, provider_warnings)) =
            select_provider_typed(&cfg, &Keys)
        else {
            panic!("a key is set, so a provider is chosen");
        };
        let scaffold = scaffold(provider, model, &Keys, &cfg, key_source, provider_warnings)
            .await
            .unwrap();
        (scaffold, crate::config::Config::load(dir.path()).unwrap())
    }

    fn fresh_spec(home: LogHome<'_>, base: PathBuf, surface: Surface) -> OpenSpec<'_> {
        OpenSpec {
            lineage: None,
            is_fork: false,
            name: None,
            worktree: None,
            no_worktree: false,
            base,
            home,
            surface,
            goal: None,
            extra_items: Vec::new(),
            client_mcp: Vec::new(),
            replay: false,
        }
    }

    #[tokio::test]
    async fn interactive_open_sets_the_one_hour_cache_lifetime() {
        let (mut scaffold, _) = test_scaffold().await;
        let store = tempfile::tempdir().unwrap();
        let base = scaffold.cwd.clone();
        assert_eq!(scaffold.config.cache_ttl, CacheTtl::FiveMinutes);
        let opened = open_session(
            &mut scaffold,
            fresh_spec(
                LogHome::Store(store.path()),
                base.clone(),
                Surface::Headless,
            ),
        )
        .unwrap();
        drop(opened);
        assert_eq!(scaffold.config.cache_ttl, CacheTtl::FiveMinutes);
        let opened = open_session(
            &mut scaffold,
            fresh_spec(LogHome::Store(store.path()), base, Surface::Interactive),
        )
        .unwrap();
        assert_eq!(opened.root, None);
        assert!(
            opened.running_model.ends_with(&scaffold.model),
            "{}",
            opened.running_model
        );
        drop(opened);
        assert_eq!(scaffold.config.cache_ttl, CacheTtl::OneHour);
    }

    #[tokio::test]
    async fn a_console_open_starts_housekeeping() {
        let (mut scaffold, cfg) = test_scaffold().await;
        let data = tempfile::tempdir().unwrap();
        let store = data.path().join("sessions");
        std::fs::create_dir_all(&store).unwrap();
        let earlier = store.join("01EARLIER.jsonl");
        let state = data.path().join("housekeeping.json");
        std::fs::write(
            &state,
            serde_json::json!({
                "audit_hits": [earlier],
                "audit_first": earlier,
            })
            .to_string(),
        )
        .unwrap();
        scaffold.housekeeping = Some(crate::housekeeping::Dirs {
            data: data.path().to_path_buf(),
            sessions: store.clone(),
            run: data.path().join("run"),
        });
        let base = scaffold.cwd.clone();
        let opened = open_session_in(
            &mut scaffold,
            fresh_spec(LogHome::Store(&store), base, Surface::Interactive),
            &cfg,
            &Keys,
        )
        .unwrap();
        let expected = format!(
            "WARNING — 1 earlier session log(s) contain values that are now secrets \
             (written before masking could apply). Rotate those secrets. First: {}",
            earlier.display()
        );
        assert!(
            opened.session.warnings.contains(&expected),
            "{:?}",
            opened.session.warnings
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let written: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&state).unwrap_or_default())
                    .unwrap_or_default();
            if written["audited_at_ms"].as_u64().unwrap_or(0) > 0 {
                assert_eq!(written["audit_hits"], serde_json::json!([]), "{written}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "housekeeping never ran: {written}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[tokio::test]
    async fn a_failed_log_append_stops_the_open_with_a_clear_message() {
        let (mut scaffold, cfg) = test_scaffold().await;
        let store = tempfile::tempdir().unwrap();
        let base = scaffold.cwd.clone();
        let log = create_session_log_in(
            LogHome::Store(store.path()),
            &scaffold.model,
            scaffold.masker(),
            scaffold.clock.now_ms(),
            None,
            false,
        )
        .unwrap();
        log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
        let spec = fresh_spec(LogHome::Store(store.path()), base, Surface::Interactive);
        let Err(err) = open_on_log(&mut scaffold, spec, log, &cfg, &Keys) else {
            panic!("a log that cannot be written must stop the open");
        };
        assert_eq!(err.exit_code(), 1);
        let OpenError::Failed(message) = err else {
            panic!("a write failure is not a usage error");
        };
        assert!(
            message.starts_with("could not write the working directory to the session log: "),
            "{message}"
        );
    }

    struct KeysWithOpenAi;

    impl SecretStore for KeysWithOpenAi {
        fn get(&self, name: &str) -> Option<String> {
            match name {
                "OPENAI_API_KEY" => Some("sk-oai-x".into()),
                "HOTL_OPENAI_BASE_URL" => Some("http://127.0.0.1:9/v1".into()),
                other => Keys.get(other),
            }
        }
    }

    fn stored_chain(store: &std::path::Path, extra: &[hotl_types::EntryPayload]) -> Resumed {
        let mut log = SessionLog::create(store, DEFAULT_MODEL, None, Masker::empty(), 1).unwrap();
        for item in [
            hotl_types::Item::User {
                text: "what is in the box".into(),
                synthetic: None,
                images: Vec::new(),
            },
            hotl_types::Item::Assistant {
                blocks: vec![serde_json::json!({"type":"text","text":"a stored answer"})],
                model: None,
            },
        ] {
            log.append(&hotl_types::EntryPayload::Item { item }, 2)
                .unwrap();
        }
        for payload in extra {
            log.append(payload, 3).unwrap();
        }
        let id = log.session_id.clone();
        drop(log);
        load_lineage(store, &id, KeepSpec::All).unwrap()
    }

    fn headless_open(
        scaffold: &mut Scaffold,
        args: &mut Args,
        lineage: Option<Resumed>,
        store: &std::path::Path,
        cfg: &crate::config::Config,
        secrets: &dyn SecretStore,
    ) -> Result<Opened, OpenError> {
        let base = scaffold.cwd.clone();
        let spec = headless_spec(args, lineage, false, base, store);
        open_session_in(scaffold, spec, cfg, secrets)
    }

    #[tokio::test]
    async fn headless_resume_runs_the_sessions_switched_model() {
        let (mut scaffold, cfg) = test_scaffold().await;
        let store = tempfile::tempdir().unwrap();
        let lineage = stored_chain(
            store.path(),
            &[hotl_types::EntryPayload::ModelSet {
                model: "openai/gpt-5".into(),
            }],
        );
        let opened = headless_open(
            &mut scaffold,
            &mut Args::default(),
            Some(lineage),
            store.path(),
            &cfg,
            &KeysWithOpenAi,
        )
        .unwrap();
        assert_eq!(opened.running_model, "openai/gpt-5");
        assert_eq!(opened.session.model.as_deref(), Some("openai/gpt-5"));
        let written =
            load_lineage(store.path(), &opened.session.session_id, KeepSpec::All).unwrap();
        assert_eq!(written.model.as_deref(), Some("openai/gpt-5"));
    }

    #[tokio::test]
    async fn headless_resume_of_a_model_this_machine_cannot_serve_says_so_and_runs_the_configured_one(
    ) {
        let (mut scaffold, cfg) = test_scaffold().await;
        let store = tempfile::tempdir().unwrap();
        let lineage = stored_chain(
            store.path(),
            &[hotl_types::EntryPayload::ModelSet {
                model: "openai/gpt-5".into(),
            }],
        );
        let opened = headless_open(
            &mut scaffold,
            &mut Args::default(),
            Some(lineage),
            store.path(),
            &cfg,
            &Keys,
        )
        .unwrap();
        assert!(opened.running_model.ends_with(&scaffold.model));
        assert!(
            opened
                .session
                .warnings
                .iter()
                .any(|w| w.starts_with(
                    "this session last ran `openai/gpt-5`, which this machine cannot serve ("
                ) && w.ends_with("); running the configured model instead")),
            "{:?}",
            opened.session.warnings
        );
    }

    #[tokio::test]
    async fn headless_resume_of_a_legacy_plan_session_keeps_plan_on() {
        let (mut scaffold, cfg) = test_scaffold().await;
        let store = tempfile::tempdir().unwrap();
        let lineage = stored_chain(
            store.path(),
            &[hotl_types::EntryPayload::ModeSet {
                mode: "plan".into(),
            }],
        );
        assert_eq!(lineage.plan, None);
        let opened = headless_open(
            &mut scaffold,
            &mut Args::default(),
            Some(lineage),
            store.path(),
            &cfg,
            &Keys,
        )
        .unwrap();
        assert!(opened.session.plan);
        let written =
            load_lineage(store.path(), &opened.session.session_id, KeepSpec::All).unwrap();
        assert_eq!(written.plan, Some(true));
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> Option<std::process::Output> {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .ok()
            .filter(|o| o.status.success())
    }

    fn repo() -> Option<tempfile::TempDir> {
        if !hotl_store::worktree::git_available() {
            return None;
        }
        let tmp = tempfile::tempdir().ok()?;
        let d = tmp.path();
        git(d, &["init", "-q", "-b", "main"])?;
        git(d, &["config", "user.email", "t@example.com"])?;
        git(d, &["config", "user.name", "t"])?;
        std::fs::write(d.join("a.txt"), "a\n").unwrap();
        git(d, &["add", "-A"])?;
        git(d, &["commit", "-qm", "init"])?;
        Some(tmp)
    }

    #[tokio::test]
    async fn headless_worktree_session_files_its_plan_under_the_worktree_project() {
        let Some(repo) = repo() else { return };
        let (mut scaffold, cfg) = test_scaffold().await;
        scaffold.cwd = repo.path().to_path_buf();
        let store = tempfile::tempdir().unwrap();
        let mut args = Args {
            worktree: Some(crate::acp::WorktreeArg::Named("fix-auth".into())),
            ..Args::default()
        };
        let opened =
            headless_open(&mut scaffold, &mut args, None, store.path(), &cfg, &Keys).unwrap();
        let root = opened
            .root
            .clone()
            .expect("the worktree is the session root");
        assert!(root.ends_with("fix-auth"), "{}", root.display());
        let project = project_id_for(&root);
        assert_ne!(project, project_id_for(repo.path()));
        let plan = opened.plan_files.as_ref().expect("plan files are on");
        assert_eq!(plan.project, project);
        let memory = opened.memory_files.as_ref().expect("memory is on");
        assert_eq!(memory.project, project);
        assert_eq!(
            memory.mode,
            hotl_engine::MemoryMode::ReadOnly,
            "headless never writes memory"
        );
    }

    #[tokio::test]
    async fn a_fresh_headless_seed_is_byte_identical_to_before() {
        let (mut scaffold, cfg) = test_scaffold().await;
        let store = tempfile::tempdir().unwrap();
        let git = session_git(None, true, None, &scaffold.cwd);
        let (before, _) = session_context(&scaffold, &None, scaffold.rules.plan(), None, None, git);
        let opened = headless_open(
            &mut scaffold,
            &mut Args::default(),
            None,
            store.path(),
            &cfg,
            &Keys,
        )
        .unwrap();
        let written =
            load_lineage(store.path(), &opened.session.session_id, KeepSpec::All).unwrap();
        assert_eq!(
            serde_json::to_string(&written.items).unwrap(),
            serde_json::to_string(&before).unwrap()
        );
        assert_eq!(opened.root, None);
        assert_eq!(scaffold.config.cache_ttl, CacheTtl::FiveMinutes);
    }

    #[tokio::test]
    async fn a_backgrounded_worktree_session_files_its_plan_under_the_worktree_project() {
        let Some(repo) = repo() else { return };
        let (mut scaffold, cfg) = test_scaffold().await;
        scaffold.cwd = repo.path().to_path_buf();
        let store = tempfile::tempdir().unwrap();
        let spec = serve_spec(
            None,
            Some(crate::acp::WorktreeArg::Named("fix-auth".into())),
            None,
            repo.path().to_path_buf(),
            store.path(),
        );
        let opened = open_session_in(&mut scaffold, spec, &cfg, &Keys).unwrap();
        let root = opened
            .root
            .clone()
            .expect("the worktree is the session root");
        assert!(root.ends_with("fix-auth"), "{}", root.display());
        let project = project_id_for(&root);
        assert_ne!(project, project_id_for(repo.path()));
        let plan = opened.plan_files.as_ref().expect("plan files are on");
        assert_eq!(plan.project, project);
        let memory = opened.memory_files.as_ref().expect("memory is on");
        assert_eq!(memory.project, project);
        assert_eq!(
            Some(memory.mode),
            scaffold.config.memory_files.as_ref().map(|m| m.mode),
            "a background session is not clamped like a headless run"
        );
        assert_eq!(opened.session.name.as_deref(), Some("fix-auth"));
        assert_eq!(scaffold.config.cache_ttl, CacheTtl::OneHour);
    }

    fn contract_schema() -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"ok":{"type":"boolean"}}})
    }

    fn structured_seed(scaffold: &mut Scaffold, cfg: &crate::config::Config) -> Vec<String> {
        let store = tempfile::tempdir().unwrap();
        let base = scaffold.cwd.clone();
        let spec = structured_spec(Some("typed".into()), &contract_schema(), base, store.path());
        let opened = open_session_in(scaffold, spec, cfg, &Keys).unwrap();
        assert_eq!(opened.session.name.as_deref(), Some("typed"));
        let written =
            load_lineage(store.path(), &opened.session.session_id, KeepSpec::All).unwrap();
        written
            .items
            .iter()
            .map(|i| serde_json::to_string(i).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_structured_run_with_plan_on_carries_the_plan_note() {
        let (mut scaffold, cfg) = test_scaffold().await;
        scaffold.rules = Arc::new(scaffold.rules.as_ref().clone().with_plan(true));
        let seed = structured_seed(&mut scaffold, &cfg);
        let note = serde_json::to_string(&hotl_types::Item::User {
            text: format!(
                "<system-reminder>{}</system-reminder>",
                hotl_context::PLAN_ON_REMINDER
            ),
            synthetic: Some(hotl_types::SyntheticReason::SystemReminder),
            images: Vec::new(),
        })
        .unwrap();
        assert!(seed.contains(&note), "{seed:?}");
        assert_eq!(
            seed.last().unwrap(),
            &serde_json::to_string(&crate::structured::contract_item(&contract_schema())).unwrap()
        );
        assert_eq!(scaffold.config.cache_ttl, CacheTtl::FiveMinutes);
    }

    #[tokio::test]
    async fn a_headless_open_leaves_memory_off_when_the_config_turns_it_off() {
        let (mut scaffold, cfg) = test_scaffold().await;
        let files = scaffold
            .config
            .memory_files
            .as_mut()
            .expect("memory is on by default");
        files.mode = hotl_engine::MemoryMode::Off;
        let config_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(config_dir.path().join("memory")).unwrap();
        std::fs::write(
            config_dir.path().join("memory/MEMORY.md"),
            "a note the user turned off\n",
        )
        .unwrap();
        scaffold.config_dir = config_dir.path().to_path_buf();
        let seed_off = structured_seed(&mut scaffold, &cfg);
        let store = tempfile::tempdir().unwrap();
        let opened = headless_open(
            &mut scaffold,
            &mut Args::default(),
            None,
            store.path(),
            &cfg,
            &Keys,
        )
        .unwrap();
        assert_eq!(
            opened.memory_files.as_ref().map(|m| m.mode),
            Some(hotl_engine::MemoryMode::Off)
        );
        let (mut before, _) = initial_items_capped(
            &scaffold.config_dir,
            &scaffold.cwd,
            &scaffold.model,
            &hotl_context::civil_date_utc(scaffold.clock.now_ms()),
            scaffold.config.instructions_max_bytes,
            scaffold.config.memory_files.as_ref(),
            session_git(None, true, None, &scaffold.cwd),
        );
        before.push(crate::structured::contract_item(&contract_schema()));
        let before: Vec<String> = before
            .iter()
            .map(|i| serde_json::to_string(i).unwrap())
            .collect();
        assert_eq!(seed_off, before);
    }

    #[tokio::test]
    async fn a_structured_seed_with_plan_off_is_byte_identical_to_before() {
        let (mut scaffold, cfg) = test_scaffold().await;
        assert!(!scaffold.rules.plan());
        let (mut before, _) = initial_items_capped(
            &scaffold.config_dir,
            &scaffold.cwd,
            &scaffold.model,
            &hotl_context::civil_date_utc(scaffold.clock.now_ms()),
            scaffold.config.instructions_max_bytes,
            scaffold.config.memory_files.as_ref(),
            session_git(None, true, None, &scaffold.cwd),
        );
        before.push(crate::structured::contract_item(&contract_schema()));
        let before: Vec<String> = before
            .iter()
            .map(|i| serde_json::to_string(i).unwrap())
            .collect();
        assert_eq!(structured_seed(&mut scaffold, &cfg), before);
    }

    #[test]
    fn a_usage_error_exits_two_and_a_failure_exits_one() {
        assert_eq!(OpenError::Usage("x".into()).exit_code(), 2);
        assert_eq!(OpenError::Failed("x".into()).exit_code(), 1);
        assert_eq!(
            String::from(OpenError::Usage("bad name".into())),
            "bad name"
        );
    }
}
