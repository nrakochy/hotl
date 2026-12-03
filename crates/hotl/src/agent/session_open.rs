use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Surface {
    Interactive,
    #[cfg_attr(not(test), allow(dead_code))]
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
    #[cfg_attr(not(test), allow(dead_code))]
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

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Opened {
    pub session: crate::acp::SessionOpen,
    pub root: Option<PathBuf>,
    pub running_model: String,
}

pub(crate) fn open_session(
    scaffold: &mut Scaffold,
    spec: OpenSpec<'_>,
) -> Result<Opened, OpenError> {
    let current_cfg =
        crate::config::Config::load(&config_dir()).map_err(|e| OpenError::Failed(e.to_string()))?;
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
    open_on_log(scaffold, spec, log, current_cfg)
}

fn open_on_log(
    scaffold: &mut Scaffold,
    spec: OpenSpec<'_>,
    mut log: SessionLog,
    current_cfg: crate::config::Config,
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
    let auto_title = scaffold.auto_title && requested.is_none() && inherited_title.is_none();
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
        let (p, m) = selected_model(&current_cfg, &EnvSecrets);
        format!("{p}/{m}")
    };
    let mut running_spec = configured_spec.clone();
    let mut resumed_model: Option<ResumedModel> = None;
    let mut model_notices: Vec<String> = Vec::new();
    if let Some(spec) = resumed.as_ref().and_then(|r| r.model.clone()) {
        if spec != configured_spec {
            match resolve_switch(&current_cfg, &EnvSecrets, &spec) {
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
    let (plan_files, memory_files) = match &root {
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
    let handle = spawn_interactive_session(
        session_registry,
        Some(scaffold.spawn_registration(session_id.clone(), root.as_deref())),
        Some(scaffold.recall_registration(session_id.clone())),
        scaffold.hooks.clone(),
        plan_artifact,
        |registry| {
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
        },
    );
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
        let Err(err) = open_on_log(&mut scaffold, spec, log, cfg) else {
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
