pub(crate) mod container;

use crate::agent::engine_config::concurrency_limits;
use crate::agent::engine_config::engine_config;
use crate::agent::engine_config::layer_c_resolved;
use crate::agent::engine_config::layer_c_warning;
use crate::agent::headless::args::launch_flags;
use crate::agent::headless::args::sandbox_request;
use crate::agent::paths::config_dir;
use crate::agent::paths::data_dir;
use crate::agent::paths::sessions_dir;
use crate::agent::provider_select::helper_ttl;
use crate::agent::provider_select::masker_with_helper;
use crate::agent::rules_load::admin_rules_path_from_env;
use crate::agent::rules_load::load_hooks;
use crate::agent::rules_load::load_rules_reporting;
use crate::agent::scaffold::container::container_sandbox_after_start;
use crate::agent::scaffold::container::container_sandbox_request;
use crate::agent::scaffold::container::container_sandbox_warnings;
use crate::agent::scaffold::container::sandbox_off_after_start;
use crate::agent::scaffold::container::sandbox_off_by_config;
use crate::agent::scaffold::container::ContainerSandboxFacts;
use crate::agent::scaffold::container::ContainerSandboxRequest;
use crate::agent::session::child_builder::child_builder;
use crate::agent::session::child_builder::ChildParts;
use crate::agent::session::child_builder::HotlChildBuilder;
use crate::agent::session::context::GitReads;
use crate::agent::session::lineage::Inherited;
use crate::agent::session::lineage::ResumedModel;
use crate::agent::session::wiring::build_registry;
use crate::agent::session::wiring::line_numbers_format;
use crate::agent::session::wiring::minify_config;
use crate::agent::session::wiring::skill_catalog_budget_bytes;
use crate::agent::session::wiring::system_prompt;
use crate::agent::session::wiring::BuiltRegistry;
use crate::agent::session::wiring::HookSettings;
use crate::agent::session::wiring::RecallRegistration;
use crate::agent::session::wiring::SpawnRegistration;
use hotl_engine::EngineConfig;
use hotl_engine::SessionDeps;
use hotl_platform::Clock;
use hotl_platform::SecretStore;
use hotl_platform::SystemClock;
use hotl_store::Masker;
use hotl_store::SessionLog;
use hotl_tools::rules::Rules;
use hotl_tools::sandbox;
use hotl_tools::Registry;
use std::path::PathBuf;
use std::sync::Arc;

/// The deps every session shares (provider, registry-with-spawn, rules, hooks,
/// config, sandbox, cwd). Built once per process; `deps()` stamps a per-session
/// log and initial items onto it.
pub(crate) struct Scaffold {
    pub(crate) provider: Arc<dyn hotl_provider::Provider>,
    pub(crate) model: String,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) system: String,
    pub(crate) sandbox_enforced: bool,
    pub(crate) cwd: PathBuf,
    pub(crate) config: EngineConfig,
    pub(crate) registry: Arc<Registry>,
    pub(crate) mcp_servers: Vec<hotl_mcp::config::ServerConfig>,
    /// Loadable skill names with descriptions, produced by the registry's
    /// own discovery walk so nothing walks the skill roots a second time.
    pub(crate) skills: Vec<(String, String)>,
    pub(crate) hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    /// The api-key-helper's key, acquired once at startup validation below.
    /// `None` for a static key source (nothing to register: it's already a
    /// process env var and `Masker::from_env()` already covers it).
    pub(crate) initial_helper_key: Option<String>,
    /// Builds an isolated sub-agent child (M4/tier-1 gap #6). `spawn` itself
    /// registers per-session (see `spawn_session_with_todos`), not here — a
    /// `fork` needs a weak sender bound to *that* session's own actor, which
    /// doesn't exist yet at scaffold time. Concrete, not `dyn`, so
    /// `use_sessions_dir` can re-point it.
    pub(crate) spawn_builder: Arc<HotlChildBuilder>,
    pub(crate) deps: Arc<ProcessDeps>,
    /// The resolved `[provider] stream_idle_secs`, advertised at open so the
    /// strip can name the number it is counting toward (0071 T2).
    pub(crate) stream_idle_secs: u64,
    /// `[behavior] auto_title` (0071 T4): the interactive factory titles a
    /// session that opens with no name and no title. `-p` never does.
    pub(crate) auto_title: bool,
    /// `[workflows]` (0044): the process-wide agent gate every run shares,
    /// built once here like `concurrency`, and the limits a plan may lower.
    pub(crate) workflow_gate: Arc<tokio::sync::Semaphore>,
    pub(crate) workflow_limits: hotl_workflow::Limits,
    pub(crate) retrieval: Vec<Arc<dyn hotl_retrieval::Retriever>>,
    /// Where every session in this process files its plan artifact (0056 T2)
    /// — one project id per process, computed once at scaffold time.
    pub(crate) plan_files: Option<hotl_engine::PlanFiles>,
    pub(crate) plan_repo_dir: Option<String>,
    /// Startup warnings, collected rather than printed: `/reload` rebuilds a
    /// scaffold with the alternate screen up, where a stray `eprintln!` would
    /// corrupt the display. Startup callers print these verbatim; the reload
    /// path ships them to the client as transcript notices.
    pub(crate) warnings: Vec<String>,
    early_git: std::sync::Mutex<Option<GitReads>>,
    pub(crate) housekeeping: Option<crate::housekeeping::Dirs>,
}

#[derive(Clone)]
pub(crate) struct ProcessDeps {
    pub(crate) rules: Arc<Rules>,
    /// Where this process's sessions (and its children's) are written. The
    /// real store unless `-p --ephemeral` points it at the run's temp dir.
    pub(crate) sessions_dir: PathBuf,
    /// The ONE process-wide `SessionConcurrency` (shared `Arc` semaphores) —
    /// cloned into every registration site that needs it (web tools here,
    /// `spawn`'s `agents` permit at session-registration time), never rebuilt.
    pub(crate) concurrency: hotl_tools::concurrency::SessionConcurrency,
    /// `[agents] claude` — whether `spawn`'s agent_type resolution also reads
    /// `~/.claude/agents/*.md` (mirrors `[skills] claude`).
    pub(crate) include_claude: bool,
    /// `[agents] prefix_stagger_ms`, resolved once at startup.
    pub(crate) prefix_stagger: std::time::Duration,
    /// `[agents] child_idle_secs` / `completion_grace_secs`, likewise.
    pub(crate) child_deadlines: (u64, u64),
    pub(crate) config_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) hook_settings: HookSettings,
    pub(crate) minify: hotl_tools::MinifyConfig,
}

pub(crate) struct KeyHelperRun {
    pub(crate) source: Arc<dyn hotl_provider::key::KeySource>,
    pub(crate) run: tokio::task::JoinHandle<Result<Option<String>, hotl_provider::key::KeyError>>,
}

impl KeyHelperRun {
    pub(crate) async fn start(source: Arc<dyn hotl_provider::key::KeySource>) -> Self {
        let run = tokio::spawn({
            let source = source.clone();
            async move { source.get().await }
        });
        tokio::task::yield_now().await;
        Self { source, run }
    }

    pub(crate) async fn finish(self) -> Result<Option<String>, String> {
        let got = self.run.await.map_err(|e| e.to_string())?;
        let key = got.map_err(|e| e.to_string())?;
        if self.source.refreshable() {
            crate::timing::add(crate::timing::Count::Subprocesses, 1);
        }
        crate::timing::mark("key_helper");
        Ok(key.filter(|_| self.source.refreshable()))
    }

    async fn error_first(self, other: String) -> String {
        self.finish().await.err().unwrap_or(other)
    }
}

pub(crate) async fn scaffold(
    provider: Arc<dyn hotl_provider::Provider>,
    model: String,
    secrets: &dyn SecretStore,
    cfg: &crate::config::Config,
    key_source: Arc<dyn hotl_provider::key::KeySource>,
    provider_warnings: Vec<String>,
) -> Result<Scaffold, String> {
    let (mut config, config_warnings) = engine_config(&model, secrets, cfg)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_read = tokio::task::spawn_blocking({
        let cwd = cwd.clone();
        move || project_id_for(&cwd)
    });
    let early_git = GitReads::start(&cwd);
    let helper = KeyHelperRun::start(key_source.clone()).await;
    let mut warnings = provider_warnings;
    warnings.extend(cfg.warnings().iter().cloned());
    warnings.extend(crate::debug_log::take_start_warning());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let config_dir = config_dir();
    let sandbox_off = sandbox_off_by_config(
        cfg.behavior.sandbox,
        sandbox_request(launch_flags().sandbox, secrets.get("HOTL_SANDBOX")).as_deref(),
    );
    static SANDBOX_OFF_DECIDED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if SANDBOX_OFF_DECIDED.set(()).is_ok() {
        if sandbox_off {
            hotl_tools::sandbox::init_disabled_by_config();
        }
    } else {
        warnings.extend(sandbox_off_after_start(
            hotl_tools::sandbox::disabled_by_config(),
            sandbox_off,
        ));
    }
    let system = system_prompt(&config_dir, cfg);
    let (rules, rule_warnings) = match load_rules_reporting(cfg) {
        Ok(loaded) => loaded,
        Err(e) => return Err(helper.error_first(e).await),
    };
    crate::timing::mark("rules");
    warnings.extend(rule_warnings);
    let (sandbox_extras, sandbox_warnings) = cfg.sandbox.resolve(&config_dir, &data_dir(), &rules);
    for w in &sandbox_warnings {
        warnings.push(format!("WARNING — {w}"));
    }
    hotl_tools::sandbox::init_extras(sandbox_extras);
    warnings.extend(hidden_env_line(&hotl_tools::sandbox::hidden_secret_names()));
    let (admin_rules_path, _) = admin_rules_path_from_env();
    static CONTAINER_SANDBOX_DECIDED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let first_decision = CONTAINER_SANDBOX_DECIDED.set(()).is_ok();
    let container_request = container_sandbox_request(
        sandbox_request(launch_flags().sandbox, secrets.get("HOTL_SANDBOX")).as_deref(),
        &ContainerSandboxFacts {
            mode: rules.mode(),
            enforced_build: hotl_tools::rules::enforced_build(),
            admin_rules: admin_rules_path.exists(),
            egress_open: matches!(
                cfg.network.egress_policy().0,
                hotl_tools::net::EgressPolicy::Open
            ),
        },
    );
    if first_decision {
        match container_request {
            ContainerSandboxRequest::Off => {}
            ContainerSandboxRequest::On => {
                hotl_tools::sandbox::init_container_sandbox();
                let cgroup = std::fs::read_to_string("/proc/1/cgroup").unwrap_or_default();
                warnings.extend(container_sandbox_warnings(|p| p.exists(), &cgroup));
            }
            ContainerSandboxRequest::Ignored(why) => warnings.push(format!("WARNING — {why}")),
            ContainerSandboxRequest::Refused(why) => return Err(helper.error_first(why).await),
        }
    } else {
        warnings.extend(container_sandbox_after_start(
            hotl_tools::sandbox::container_sandbox(),
            &container_request,
        ));
    }
    let sandbox_status = sandbox::probe();
    crate::timing::mark("sandbox_probe");
    warnings.extend(
        sandbox::start_warnings(&sandbox_status, sandbox::read_carve_enforced())
            .into_iter()
            .map(str::to_string),
    );
    warnings.extend(hotl_tools::posture::posture().start_warnings());
    // [network] egress policy — installed process-wide (set-once) before any
    // command can run; child sessions inherit it via the global, and nothing
    // downstream can re-init it back to Open.
    let (egress_policy, egress_warning) = cfg.network.egress_policy();
    if let Some(warning) = &egress_warning {
        warnings.push(format!("WARNING — {warning}"));
    }
    warnings.extend(allowlist_warning(&egress_policy, cfg!(target_os = "linux")));
    if !matches!(egress_policy, hotl_tools::net::EgressPolicy::Open) {
        let _ = sandbox::udp_filter_status();
    }
    hotl_tools::net::init(egress_policy);
    // Bash auto-allow needs the whole posture honest: the write floor
    // enforced AND any configured egress restriction kernel-backed (a policy
    // the kernel can't enforce drops bash rules back to asks, mirroring the
    // UNSANDBOXED carve-out).
    let daemon_socket = matches!(sandbox_status, sandbox::SandboxStatus::Enforced(_))
        .then(sandbox::reachable_daemon_socket)
        .flatten();
    if let Some(socket) = daemon_socket {
        warnings.push(daemon_socket_warning(socket));
    }
    warnings.extend(post_edit_skip_warning(
        cfg.hooks_toml().as_deref(),
        &sandbox_status,
        hotl_tools::net::auto_allow_permitted(&sandbox_status) && daemon_socket.is_none(),
    ));
    let sandbox_enforced = bash_may_auto_approve(
        &sandbox_status,
        hotl_tools::net::auto_allow_permitted(&sandbox_status),
        daemon_socket,
    );
    warnings.extend(
        config_warnings
            .into_iter()
            .map(|w| format!("WARNING — {w}")),
    );
    // The depth knob (0072 D9) refuses at startup; the cap on children rides
    // the engine config so every child's registry carries it too.
    let max_depth = match cfg.agents.max_depth() {
        Ok(depth) => depth,
        Err(e) => return Err(helper.error_first(e).await),
    };
    config.max_children = cfg.agents.max_children();
    config.sandbox_gaps =
        hotl_tools::posture::not_covered_line(hotl_tools::posture::not_covered_here());
    // The one process-wide SessionConcurrency (Layer-B budget): built once
    // here and cloned (shared Arc semaphores, not a fresh pool) into the
    // registry — today `web_fetch` is its only consumer.
    // `blocking_threads` is resolved and wired separately, before the tokio
    // runtime is even built (`main.rs::block_on`) — too early for anything
    // in `scaffold()` (which runs *inside* that runtime) to affect. Only
    // `worker_threads` still needs a startup warning here.
    let mut number_warnings = Vec::new();
    let (layer_c_worker_threads, _layer_c_blocking_threads) =
        layer_c_resolved(secrets, &cfg.concurrency, &mut number_warnings);
    if let Some(warning) = layer_c_warning(layer_c_worker_threads) {
        warnings.push(warning);
    }
    let concurrency = hotl_tools::concurrency::SessionConcurrency::new(concurrency_limits(
        secrets,
        cfg,
        &mut number_warnings,
    ));
    if key_source.refreshable() {
        helper_ttl(cfg, secrets, &mut number_warnings);
    }
    warnings.extend(
        number_warnings
            .into_iter()
            .map(|w| format!("WARNING — {w}")),
    );
    // Loaded before the child builder, not after: a child now runs the
    // parent's hooks (0058 T3), so the builder has to be handed them.
    let hooks = match load_hooks(cfg, concurrency.clone()) {
        Ok(hooks) => hooks,
        Err(e) => return Err(helper.error_first(e).await),
    };
    let line_numbers = match line_numbers_format(secrets.get("HOTL_READ_LINE_NUMBERS").as_deref()) {
        Ok(format) => format,
        Err(e) => return Err(helper.error_first(e).await),
    };
    let sessions_dir = sessions_dir();
    let (agents_isolation, isolation_warnings) = cfg.agents.isolation();
    warnings.extend(isolation_warnings);
    warnings.extend(hotl_tools::agents::list(&config_dir, cfg.agents.claude.unwrap_or(true)).1);
    let child_engine_config = config.clone();
    // `spawn`'s own registration (agent.rs::spawn_session_with_todos) needs a
    // *clone* of this same instance (shared Arc semaphores) — cloned before
    // `build_registry` consumes the original for the web tools, so the
    // `agents` cap and the `requests` cap draw from one shared budget, not
    // two independently-built ones.
    let catalog_budget =
        skill_catalog_budget_bytes(cfg, config.context_window, &config.token_profile);
    let BuiltRegistry {
        registry,
        skills,
        warnings: discovery_warnings,
        retrieval,
        hook_settings,
        skill_paths,
        mcp_servers,
    } = build_registry(
        cfg,
        &config_dir,
        &cwd,
        Some(catalog_budget),
        concurrency.clone(),
        line_numbers,
        rules.clone(),
    );
    crate::timing::mark("registry");
    warnings.extend(discovery_warnings);
    // The `paths:` rules ride the session config (0068 D3); `child_config`
    // clears them, so a sub-agent is never hinted.
    let mut config = config;
    config.skill_paths = Arc::from(skill_paths);
    let registry = Arc::new(registry);
    let agents_include_claude = cfg.agents.claude.unwrap_or(true);
    let prefix_stagger = cfg.agents.prefix_stagger();
    let child_deadlines = cfg.agents.child_deadlines();
    let (wf_concurrency, wf_max_agents) = cfg.workflows.limits();
    let workflow_limits = hotl_workflow::Limits {
        concurrency: wf_concurrency,
        max_agents: wf_max_agents,
    };
    let workflow_gate = Arc::new(tokio::sync::Semaphore::new(wf_concurrency));
    let project = match project_read.await {
        Ok(project) => project,
        Err(e) => return Err(helper.error_first(e.to_string()).await),
    };
    crate::timing::add(crate::timing::Count::Subprocesses, 1);
    crate::timing::mark("project_id");
    let initial_helper_key = helper.finish().await?;
    let deps = Arc::new(ProcessDeps {
        rules,
        sessions_dir,
        concurrency,
        prefix_stagger,
        child_deadlines,
        include_claude: agents_include_claude,
        config_dir,
        data_dir: data_dir(),
        hook_settings,
        minify: hotl_tools::MinifyConfig {
            line_numbers,
            ..minify_config(cfg).0
        },
    });
    let spawn_builder = child_builder(
        deps.clone(),
        ChildParts {
            provider: provider.clone(),
            hooks: hooks.clone(),
            clock: clock.clone(),
            config: child_engine_config,
            cwd: cwd.clone(),
            system: system.clone(),
            model: model.clone(),
            sandbox_enforced,
            initial_helper_key: initial_helper_key.clone(),
            default_isolation: agents_isolation,
            review_model: cfg.agents.review_model.clone(),
            max_depth,
        },
    );
    let plan_files = plan_files_at(&project, cfg.plan.repo_dir.as_deref(), &cwd);
    // The memory dial (0069): on the session config, read once here.
    let (memory_files, memory_warning) = memory_files_for(cfg, project);
    warnings.extend(memory_warning.map(|w| format!("WARNING — {w}")));
    config.memory_files = memory_files;
    config.ask_expiry = cfg.behavior.ask_expiry();
    config.max_jobs = cfg.behavior.max_jobs();
    Ok(Scaffold {
        housekeeping: (!cfg!(test)).then(crate::housekeeping::Dirs::of_process),
        plan_files,
        plan_repo_dir: cfg.plan.repo_dir.clone(),
        provider,
        model,
        clock,
        system,
        sandbox_enforced,
        cwd,
        config,
        registry,
        mcp_servers,
        skills,
        hooks,
        initial_helper_key,
        spawn_builder,
        deps,
        stream_idle_secs: cfg.provider.stream_idle().0.as_secs(),
        auto_title: cfg.behavior.auto_title(),
        workflow_gate,
        workflow_limits,
        retrieval,
        warnings,
        early_git: std::sync::Mutex::new(Some(early_git)),
    })
}

pub(crate) fn bash_may_auto_approve(
    status: &sandbox::SandboxStatus,
    egress_backed: bool,
    daemon_socket: Option<&std::path::Path>,
) -> bool {
    matches!(status, sandbox::SandboxStatus::Enforced(_))
        && egress_backed
        && daemon_socket.is_none()
}

pub(crate) fn allowlist_warning(
    policy: &hotl_tools::net::EgressPolicy,
    linux: bool,
) -> Option<String> {
    if !matches!(policy, hotl_tools::net::EgressPolicy::Allowlist(_)) {
        return None;
    }
    let first = if linux {
        "on Linux the network allowlist cannot stop a command from reaching another host on \
         the proxy's port."
    } else {
        "the network allowlist checks host names only."
    };
    Some(format!(
        "WARNING — {first} An allowed CDN host can front for other sites on the same CDN. \
         See docs/SECURITY.md, Network egress."
    ))
}

pub(crate) fn hidden_env_line(names: &[String]) -> Option<String> {
    match names.len() {
        0 => None,
        1 => Some(format!(
            "1 secret-looking variable is hidden from shell commands ({}). List a name under \
             [sandbox] pass_env to pass it.",
            names[0]
        )),
        n => Some(format!(
            "{n} secret-looking variables are hidden from shell commands ({}). List a name \
             under [sandbox] pass_env to pass it.",
            names.join(", ")
        )),
    }
}

const POST_EDIT_SKIPPED: &str = "post-edit checks and formatters are off on this host (no kernel \
     sandbox). Set run_unsandboxed = true under [diagnostics] / [formatters] to run them.";

const POST_EDIT_UNCONFINED: &str = "post-edit checks and formatters are off here: the sandbox \
     cannot stop them from reaching a container socket, or the network limit is not enforced. \
     Set run_unsandboxed = true under [diagnostics] / [formatters] to run them.";

pub(crate) fn post_edit_skip_warning(
    hooks_toml: Option<&str>,
    status: &sandbox::SandboxStatus,
    confined: bool,
) -> Option<String> {
    let text = hooks_toml?;
    let diagnostics =
        hotl_tools::diagnostics::Diagnostics::from_toml(text, status.clone(), confined);
    let formatters = hotl_tools::formatters::Formatters::from_toml(text, status.clone(), confined);
    if !(diagnostics.skipped_on_this_host() || formatters.skipped_on_this_host()) {
        return None;
    }
    let sandboxed = matches!(
        status,
        sandbox::SandboxStatus::Enforced(_) | sandbox::SandboxStatus::ContainerSandbox
    );
    Some(
        if sandboxed {
            POST_EDIT_UNCONFINED
        } else {
            POST_EDIT_SKIPPED
        }
        .to_string(),
    )
}

pub(crate) fn post_edit_confined(status: &sandbox::SandboxStatus) -> bool {
    hotl_tools::net::auto_allow_permitted(status)
        && !(matches!(status, sandbox::SandboxStatus::Enforced(_))
            && sandbox::reachable_daemon_socket().is_some())
}

pub(crate) fn daemon_socket_warning(socket: &std::path::Path) -> String {
    format!(
        "WARNING — {} is open to this user and the Linux sandbox cannot block it; a shell \
         command could use it to act as root. Shell commands will ask first. Leave the \
         socket's group, or set HOTL_UNIX_SOCKETS=open to accept this.",
        socket.display()
    )
}

pub(crate) fn unsandboxed(status: &sandbox::SandboxStatus) -> bool {
    matches!(
        status,
        sandbox::SandboxStatus::Unavailable(_) | sandbox::SandboxStatus::Disabled
    )
}

pub(crate) fn headless_sandbox_warning(status: &sandbox::SandboxStatus) -> Vec<String> {
    if !unsandboxed(status) {
        return Vec::new();
    }
    vec![format!(
        "WARNING — shell commands will be refused in this run: there is no kernel sandbox here \
         ({}) and a headless run has nobody to approve them. Run where the sandbox works, or \
         inside a disposable container set HOTL_SANDBOX=container-sandbox with \
         permissions.mode=bypass.",
        status.label()
    )]
}

pub(crate) fn headless_bash_denial(
    summary: &str,
    status: &sandbox::SandboxStatus,
    daemon_reachable: bool,
) -> Option<String> {
    (summary.starts_with("bash") && (unsandboxed(status) || daemon_reachable)).then(|| {
        "shell commands are unavailable in this run: there is no kernel sandbox on this host \
         and nobody to approve them. Do not retry bash. Use the file tools, or stop and say \
         what you need."
            .to_string()
    })
}

/// Print a scaffold's collected warnings. The startup paths call this the
/// moment `scaffold()` returns, so a terminal-bound run's output is what it
/// always was: plain lines, before any guard takes the screen (T3-23).
pub(crate) fn print_warnings(warnings: &[String]) {
    for w in warnings {
        eprintln!("hotl: {w}");
    }
}

impl Scaffold {
    pub(crate) fn take_early_git(&self) -> Option<GitReads> {
        self.early_git
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Point every session this process writes — children and `recall`'s
    /// lineage walk included — at `dir` instead of the real store. Both
    /// capture sites move together so an ephemeral run cannot half-leak.
    pub(crate) fn use_sessions_dir(&mut self, dir: PathBuf) {
        Arc::make_mut(&mut self.deps).sessions_dir = dir;
        self.spawn_builder = Arc::new(HotlChildBuilder {
            deps: self.deps.clone(),
            ..(*self.spawn_builder).clone()
        });
    }

    /// Session masker: env-named secrets plus the helper-acquired key.
    /// Refreshed keys are NOT re-registered: keys never enter log entries;
    /// this registration is defense-in-depth for the startup key.
    pub(crate) fn masker(&self) -> Masker {
        masker_with_helper(self.initial_helper_key.as_deref())
    }

    /// The shared registry with its file tools rooted at `root` (0065 T5): a
    /// worktree session's `read`/`write`/`edit`/`glob`/`grep`/`bash` resolve
    /// there while MCP, skills and the rest ride along untouched. `None` is
    /// today's registry, cloned.
    pub(crate) fn registry_rooted(&self, root: Option<&std::path::Path>) -> Registry {
        let Some(root) = root else {
            return (*self.registry).clone();
        };
        self.registry.rerooted(
            self.deps.hook_settings.formatters.clone(),
            self.deps.hook_settings.diagnostics.clone(),
            self.deps.minify.clone(),
            root.into(),
            self.deps.rules.clone(),
        )
    }

    /// What every top-level session's `spawn_session_with_todos` call needs
    /// to register a per-session `spawn` tool. `root` (0065): a worktree
    /// session's children are built from it — `Worktree::create(&root, …)`
    /// nests them under the main `.git` and merges back into the worktree.
    pub(crate) fn spawn_registration(
        &self,
        session_id: String,
        root: Option<&std::path::Path>,
    ) -> SpawnRegistration {
        let builder = Arc::new(HotlChildBuilder {
            cwd: root.map_or_else(
                || self.spawn_builder.cwd.clone(),
                std::path::Path::to_path_buf,
            ),
            parent_session: session_id.clone(),
            network_session: Some(session_id.clone()),
            ..(*self.spawn_builder).clone()
        });
        SpawnRegistration {
            builder: builder as Arc<dyn crate::spawn::ChildBuilder>,
            nested: false,
            memory_write: self
                .config
                .memory_files
                .as_ref()
                .is_some_and(|f| f.mode == hotl_engine::MemoryMode::ReadWrite),
            prefix_stagger: self.deps.prefix_stagger,
            child_deadlines: self.deps.child_deadlines,
            concurrency: self.deps.concurrency.clone(),
            config_dir: self.deps.config_dir.clone(),
            include_claude: self.deps.include_claude,
            session_id,
            workflow: Some((self.workflow_gate.clone(), self.workflow_limits)),
            data_dir: self.deps.data_dir.clone(),
        }
    }

    /// What a session needs to register its own `recall` (0057 T5). Every
    /// session gets one — the `session-log` backend needs no configuration,
    /// so the tool is always advertised.
    pub(crate) fn recall_registration(&self, session_id: String) -> RecallRegistration {
        RecallRegistration {
            sessions_dir: self.deps.sessions_dir.clone(),
            session_id,
            backends: self.retrieval.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn deps_with_model(
        &self,
        log: SessionLog,
        initial_items: Vec<hotl_types::Item>,
        inherited: Inherited,
        initial_todos: Vec<hotl_types::Todo>,
        initial_decisions: Vec<hotl_types::Decision>,
        initial_goal: Option<String>,
        model: Option<ResumedModel>,
    ) -> SessionDeps {
        let Inherited {
            mode: mode_override,
            plan: plan_override,
            effort: effort_override,
            auto_title,
        } = inherited;
        let rules = match (mode_override, plan_override) {
            (None, None) => self.deps.rules.clone(),
            (m, p) => {
                let mut r = (*self.deps.rules).clone();
                if let Some(m) = m {
                    r = r.with_mode(m);
                }
                if let Some(p) = p {
                    r = r.with_plan(p);
                }
                Arc::new(r)
            }
        };
        let mut config = self.config.clone();
        if let Some(e) = effort_override {
            config.effort = e;
        }
        config.auto_title = auto_title;
        let mut provider = self.provider.clone();
        if let Some(ResumedModel {
            switch,
            dialect_changed,
        }) = model
        {
            config.model = switch.model;
            config.model_spec = Some(switch.spec);
            config.context_window = switch.profile.context_window;
            config.max_tokens = switch.profile.max_tokens;
            config.token_profile = switch.profile.token_profile;
            if let Some(p) = switch.provider {
                provider = p;
            }
            if dialect_changed {
                // The configured names belong to the startup provider
                // (0067 decisions 5 and 7).
                config.fallback_models.clear();
                config.fast_model = None;
                config.utility_model = None;
            }
        }
        SessionDeps {
            provider,
            registry: self.registry.clone(),
            rules,
            sandbox_enforced: self.sandbox_enforced,
            clock: self.clock.clone(),
            log,
            system: self.system.clone(),
            cwd: self.cwd.clone(),
            hooks: self.hooks.clone(),
            initial_items,
            initial_todos,
            initial_decisions,
            plan_files: self.plan_files.clone(),
            initial_goal,
            config,
            concurrency: self.deps.concurrency.clone(),
        }
    }
}

/// The per-project memory file (0069): `<data>/memory/<project id>`, same key
/// as the plan artifact, plus the `[memory] mode` dial. A bad dial word warns
/// and reads as `read-only`.
fn memory_files_for(
    cfg: &crate::config::Config,
    project: String,
) -> (Option<hotl_engine::MemoryFiles>, Option<String>) {
    let (mode, warning) = match cfg.memory.mode() {
        Ok(m) => (m, None),
        Err(w) => (hotl_engine::MemoryMode::ReadOnly, Some(w)),
    };
    (memory_files_at(project, mode), warning)
}

pub(crate) fn project_id_for(root: &std::path::Path) -> String {
    let ids = hotl_store::project::ids(root);
    if let Some(old) = &ids.previous {
        move_old_project_files(&data_dir(), old, &ids.current);
    }
    ids.current
}

pub(crate) fn move_old_project_files(data: &std::path::Path, old: &str, new: &str) {
    move_old_folder(
        &data.join("memory"),
        &[hotl_context::memory::MEMORY_FILE],
        old,
        new,
    );
    move_old_folder(
        &data.join("plans"),
        &["current.json", "current.md"],
        old,
        new,
    );
}

pub(crate) fn move_old_folder(base: &std::path::Path, files: &[&str], old: &str, new: &str) {
    let (old_dir, new_dir) = (base.join(old), base.join(new));
    let Some(marker) = files.first() else {
        return;
    };
    if new_dir.join(marker).exists() || !old_dir.join(marker).is_file() {
        return;
    }
    let _ = std::fs::remove_dir(&new_dir);
    if std::fs::rename(&old_dir, &new_dir).is_err() {
        for file in files {
            let _ = std::fs::rename(old_dir.join(file), new_dir.join(file));
        }
    }
}

pub(crate) fn memory_files_at(
    project: String,
    mode: hotl_engine::MemoryMode,
) -> Option<hotl_engine::MemoryFiles> {
    Some(hotl_engine::MemoryFiles {
        dir: data_dir().join("memory").join(&project),
        project,
        mode,
    })
}

pub(crate) fn files_for_root(
    plan: Option<&hotl_engine::PlanFiles>,
    plan_repo_dir: Option<&str>,
    memory: Option<&hotl_engine::MemoryFiles>,
    root: &std::path::Path,
) -> (
    Option<hotl_engine::PlanFiles>,
    Option<hotl_engine::MemoryFiles>,
) {
    if plan.is_none() && memory.is_none() {
        return (None, None);
    }
    let project = project_id_for(root);
    (
        plan.and_then(|_| plan_files_at(&project, plan_repo_dir, root)),
        memory.and_then(|m| memory_files_at(project.clone(), m.mode)),
    )
}

/// Headless `-p` never writes memory (0069 decision 6): `/remember` is not
/// parsed there and every ask is denied, so the tool could only ever fail.
/// The dial is clamped to `read-only` and the tool stays unregistered.
pub(crate) fn clamp_headless_memory(memory_files: &mut Option<hotl_engine::MemoryFiles>) {
    if let Some(files) = memory_files.as_mut() {
        if files.mode == hotl_engine::MemoryMode::ReadWrite {
            files.mode = hotl_engine::MemoryMode::ReadOnly;
        }
    }
}

/// Where this process files plan artifacts (0056 T2): `<data>/plans/<project
/// id>`, plus the optional in-repo mirror `[plan] repo_dir` asks for. A
/// relative `repo_dir` is resolved against the workspace; the mirror is the
/// markdown only.
pub(crate) fn plan_files_at(
    project: &str,
    repo_dir: Option<&str>,
    cwd: &std::path::Path,
) -> Option<hotl_engine::PlanFiles> {
    let dir = data_dir().join("plans").join(project);
    Some(hotl_engine::PlanFiles {
        project: project.to_string(),
        dir,
        repo_mirror: plan_mirror_at(repo_dir, cwd),
    })
}

pub(crate) fn plan_mirror_at(repo_dir: Option<&str>, cwd: &std::path::Path) -> Option<PathBuf> {
    repo_dir.map(|d| {
        let base = std::path::Path::new(d);
        let base = if base.is_absolute() {
            base.to_path_buf()
        } else {
            cwd.join(base)
        };
        base.join("hotl-plan.md")
    })
}
