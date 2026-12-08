use std::path::{Path, PathBuf};

use hotl_platform::SecretStore;
use hotl_tools::rules::PermissionMode;
use hotl_tools::sandbox::SandboxStatus;

use crate::config::Config;

pub(crate) const USAGE: &str = "usage: hotl config show [--json] | hotl config path\n  show prints each setting in force and where it came from; --json prints it as JSON.\n  path prints where hotl reads config.toml.";

const NOT_SHOWN: &str = "not shown: flags on a run (--plan, --sandbox) and a resumed session's own mode, model and effort";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Show { json: bool },
    Path,
}

pub(crate) fn parse(args: &[String]) -> Result<Command, String> {
    let Some(verb) = args.first() else {
        return Err("say show or path".into());
    };
    let rest = &args[1..];
    match verb.as_str() {
        "show" => {
            let mut json = false;
            for a in rest {
                match a.as_str() {
                    "--json" => json = true,
                    other => return Err(format!("unknown argument `{other}`")),
                }
            }
            Ok(Command::Show { json })
        }
        "path" => match rest.first() {
            Some(extra) => Err(format!("unknown argument `{extra}`")),
            None => Ok(Command::Path),
        },
        other => Err(format!("unknown argument `{other}`")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Default,
    File,
    Env(&'static str),
    Build,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Default => f.write_str("default"),
            Source::File => f.write_str("config.toml"),
            Source::Env(name) => write!(f, "env {name}"),
            Source::Build => f.write_str("build"),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Setting {
    pub key: &'static str,
    pub value: String,
    pub source: Source,
}

#[derive(Debug)]
pub(crate) enum FileState {
    Loaded,
    Missing,
    NotLoaded(String),
}

#[derive(Debug)]
pub(crate) struct Report {
    pub path: PathBuf,
    pub state: FileState,
    pub settings: Vec<Setting>,
    pub problems: Vec<String>,
}

impl Report {
    pub(crate) fn exit_code(&self) -> i32 {
        match self.state {
            FileState::NotLoaded(_) => 1,
            FileState::Loaded | FileState::Missing => 0,
        }
    }
}

pub(crate) struct Facts<'a> {
    pub secrets: &'a dyn SecretStore,
    pub sandbox: &'a dyn Fn() -> SandboxStatus,
    pub admin_default_exists: bool,
}

pub(crate) fn config_main(args: &[String]) -> i32 {
    let command = match parse(args) {
        Ok(c) => c,
        Err(_) if args.is_empty() => {
            eprintln!("{USAGE}");
            return 2;
        }
        Err(e) => {
            eprintln!("hotl config: {e}\n{USAGE}");
            return 2;
        }
    };
    let config_dir = crate::agent::paths::config_dir();
    match command {
        Command::Path => {
            emit(&format!("{}\n", config_dir.join("config.toml").display()));
            0
        }
        Command::Show { json } => {
            let secrets = hotl_platform::EnvSecrets;
            let report = report(
                &config_dir,
                &Facts {
                    secrets: &secrets,
                    sandbox: &hotl_tools::sandbox::probe,
                    admin_default_exists: present(Path::new(
                        crate::agent::rules_load::ADMIN_RULES_PATH,
                    )),
                },
            );
            if json {
                emit(&format!("{}\n", render_json(&report)));
            } else {
                emit(&render_text(&report));
            }
            report.exit_code()
        }
    }
}

fn emit(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

pub(crate) fn report(config_dir: &Path, facts: &Facts) -> Report {
    let path = config_dir.join("config.toml");
    let exists = present(&path);
    match Config::load(config_dir) {
        Ok(cfg) => {
            let (settings, problems) = settings(&cfg, facts);
            Report {
                path,
                state: if exists {
                    FileState::Loaded
                } else {
                    FileState::Missing
                },
                settings,
                problems,
            }
        }
        Err(e) => Report {
            path,
            state: FileState::NotLoaded(e.message.trim_end().to_string()),
            settings: Vec::new(),
            problems: Vec::new(),
        },
    }
}

fn present(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn env_or(
    secrets: &dyn SecretStore,
    names: &[&'static str],
    even_empty: bool,
    in_file: bool,
) -> Source {
    let set = |name: &str| {
        if even_empty {
            secrets.get_even_empty(name).is_some()
        } else {
            secrets.get(name).is_some()
        }
    };
    match names.iter().copied().find(|n| set(n)) {
        Some(name) => Source::Env(name),
        None if in_file => Source::File,
        None => Source::Default,
    }
}

fn cap(n: u64) -> String {
    if n == 0 {
        "no cap".into()
    } else {
        n.to_string()
    }
}

pub(crate) fn settings(cfg: &Config, facts: &Facts) -> (Vec<Setting>, Vec<String>) {
    let secrets = facts.secrets;
    let mut problems: Vec<String> = Vec::new();
    let mut out: Vec<Setting> = Vec::new();
    let mut row = |key: &'static str, value: String, source: Source| {
        out.push(Setting { key, value, source });
    };

    let (provider, model) = crate::agent::provider_select::selected_model(cfg, secrets);
    let openai = matches!(
        crate::agent::provider_select::Dialect::parse(&provider),
        Some(
            crate::agent::provider_select::Dialect::OpenAi
                | crate::agent::provider_select::Dialect::OpenAiResponses
        )
    );
    row(
        "provider.model",
        format!("{provider}/{model}"),
        env_or(
            secrets,
            &["HOTL_MODEL"],
            false,
            cfg.provider.model.is_some(),
        ),
    );

    let legacy_base = if openai {
        "HOTL_OPENAI_BASE_URL"
    } else {
        "HOTL_ANTHROPIC_BASE_URL"
    };
    row(
        "provider.base_url",
        crate::agent::provider_select::active_endpoint(cfg, secrets)
            .unwrap_or_else(|| "the provider's own".into()),
        env_or(
            secrets,
            &[legacy_base, "HOTL_PROVIDER_BASE_URL"],
            false,
            cfg.provider.base_url.is_some(),
        ),
    );

    let auth = crate::agent::provider_select::auth_mode(cfg, secrets);
    let auth_source = env_or(
        secrets,
        &["HOTL_PROVIDER_AUTH"],
        false,
        cfg.provider.auth.is_some(),
    );
    let subscription = matches!(
        auth,
        Ok(crate::agent::provider_select::AuthMode::Subscription)
    );
    row(
        "provider.auth",
        match &auth {
            Ok(crate::agent::provider_select::AuthMode::ApiKey) => "api_key".into(),
            Ok(crate::agent::provider_select::AuthMode::Subscription) => "subscription".into(),
            Err(e) => {
                problems.push(e.clone());
                "not valid".into()
            }
        },
        auth_source,
    );

    let key_name = if openai {
        "OPENAI_API_KEY"
    } else {
        "ANTHROPIC_API_KEY"
    };
    let static_key = secrets.get(key_name);
    let has_static_key = static_key.is_some();
    let helper =
        crate::agent::provider_select::key_source_for(cfg, secrets, static_key).refreshable();
    let (key_value, key_source) = if subscription {
        ("not needed (subscription)".to_string(), Source::Default)
    } else if helper {
        (
            "set (api_key_helper)".to_string(),
            env_or(secrets, &["HOTL_API_KEY_HELPER"], false, true),
        )
    } else if has_static_key {
        ("set".to_string(), Source::Env(key_name))
    } else {
        ("not set".to_string(), Source::Default)
    };
    row("provider key", key_value, key_source);

    let engine = match crate::agent::engine_config::engine_config(&model, secrets, cfg) {
        Ok((config, _)) => Some(config),
        Err(e) => {
            problems.push(e);
            None
        }
    };
    let from_engine = |f: &dyn Fn(&hotl_engine::EngineConfig) -> String| {
        engine.as_ref().map_or_else(|| "not valid".to_string(), f)
    };

    row(
        "provider.effort",
        from_engine(&|c| {
            let base = c
                .effort
                .map_or_else(|| "the provider's own".to_string(), |e| e.as_str().into());
            match c.effort_schedule {
                Some(_) => format!("{base}, with a per-phase table"),
                None => base,
            }
        }),
        env_or(
            secrets,
            &["HOTL_EFFORT"],
            false,
            cfg.provider.effort.is_some(),
        ),
    );
    row(
        "provider.max_tokens",
        from_engine(&|c| c.max_tokens.to_string()),
        env_or(
            secrets,
            &["HOTL_MAX_TOKENS"],
            false,
            cfg.provider.max_tokens.is_some(),
        ),
    );
    row(
        "provider.fast_model",
        from_engine(&|c| {
            c.fast_model
                .clone()
                .unwrap_or_else(|| "the main model".into())
        }),
        env_or(
            secrets,
            &["HOTL_FAST_MODEL"],
            false,
            cfg.provider.fast_model.is_some(),
        ),
    );

    let env_mode = secrets.get_even_empty("HOTL_PERMISSIONS");
    let env_plan = secrets.get_even_empty("HOTL_PLAN");
    let resolved = cfg
        .permissions
        .resolve(env_mode.as_deref(), env_plan.as_deref());
    problems.extend(resolved.warning.clone());
    let in_force = hotl_tools::rules::enforced_mode(resolved.mode);
    row(
        "permissions.mode",
        in_force.as_str().into(),
        mode_source(in_force, resolved.mode, env_mode.is_some(), cfg),
    );
    let legacy_word = |s: Option<&str>| s.is_some_and(hotl_tools::rules::is_legacy_plan_word);
    let plan_source = if env_plan.is_some() {
        Source::Env("HOTL_PLAN")
    } else if cfg.permissions.plan.is_some() {
        Source::File
    } else if env_mode.is_some() {
        if legacy_word(env_mode.as_deref()) {
            Source::Env("HOTL_PERMISSIONS")
        } else {
            Source::Default
        }
    } else if legacy_word(cfg.permissions.mode.as_deref()) {
        Source::File
    } else {
        Source::Default
    };
    row(
        "permissions.plan",
        if resolved.plan { "on" } else { "off" }.into(),
        plan_source,
    );

    let (sandbox_value, sandbox_source) = sandbox_row(cfg, facts);
    row("sandbox", sandbox_value, sandbox_source);

    let (policy, egress_warning) = cfg.network.egress_policy();
    problems.extend(egress_warning);
    row(
        "network.egress",
        match policy {
            hotl_tools::net::EgressPolicy::Open => "open".into(),
            hotl_tools::net::EgressPolicy::Off => "off".into(),
            hotl_tools::net::EgressPolicy::Allowlist(hosts) => {
                format!("allowlist ({} hosts)", hosts.len())
            }
        },
        if cfg.network.egress.is_some() {
            Source::File
        } else {
            Source::Default
        },
    );

    row(
        "sandbox.pass_env",
        if cfg.sandbox.pass_env.is_empty() {
            "none".into()
        } else {
            cfg.sandbox.pass_env.join(", ")
        },
        file_or_default(!cfg.sandbox.pass_env.is_empty()),
    );
    for section in ["diagnostics", "formatters"] {
        let set = run_unsandboxed(cfg.hooks_toml().as_deref(), section);
        row(
            if section == "diagnostics" {
                "diagnostics.run_unsandboxed"
            } else {
                "formatters.run_unsandboxed"
            },
            if set == Some(true) { "on" } else { "off" }.into(),
            file_or_default(set.is_some()),
        );
    }
    row(
        "behavior.max_turns",
        from_engine(&|c| {
            if c.max_turns < 0 {
                "no cap".into()
            } else {
                c.max_turns.to_string()
            }
        }),
        env_or(
            secrets,
            &["HOTL_MAX_TURNS"],
            true,
            cfg.behavior.max_turns.is_some(),
        ),
    );
    row(
        "behavior.max_tool_calls",
        from_engine(&|c| cap(c.max_tool_calls)),
        env_or(
            secrets,
            &["HOTL_MAX_TOOL_CALLS"],
            true,
            cfg.behavior.max_tool_calls.is_some(),
        ),
    );
    row(
        "behavior.max_cost_usd",
        from_engine(&|c| {
            if c.max_cost_usd > 0.0 {
                c.max_cost_usd.to_string()
            } else {
                "no cap".into()
            }
        }),
        env_or(
            secrets,
            &["HOTL_MAX_COST_USD"],
            true,
            cfg.behavior.max_cost_usd.is_some(),
        ),
    );
    row(
        "context.evict_tokens",
        from_engine(&|c| c.evict_threshold_tokens.to_string()),
        env_or(
            secrets,
            &["HOTL_EVICT_TOKENS"],
            false,
            cfg.context.evict_tokens.is_some(),
        ),
    );

    let memory = match cfg.memory.mode() {
        Ok(m) => m,
        Err(w) => {
            problems.push(w);
            hotl_engine::MemoryMode::ReadOnly
        }
    };
    row(
        "memory.mode",
        match memory {
            hotl_engine::MemoryMode::ReadOnly => "read-only",
            hotl_engine::MemoryMode::ReadWrite => "read-write",
            hotl_engine::MemoryMode::Off => "off",
        }
        .into(),
        file_or_default(cfg.memory.mode.is_some()),
    );

    row(
        "agents.max_depth",
        match cfg.agents.max_depth() {
            Ok(n) => n.to_string(),
            Err(e) => {
                problems.push(e);
                "not valid".into()
            }
        },
        file_or_default(cfg.agents.max_depth.is_some()),
    );
    row(
        "agents.max_children",
        cfg.agents.max_children().to_string(),
        file_or_default(cfg.agents.max_children.is_some()),
    );
    row(
        "retention.max_age_days",
        cfg.retention
            .max_age_days
            .map_or_else(|| "none".into(), |n| n.to_string()),
        file_or_default(cfg.retention.max_age_days.is_some()),
    );
    row(
        "retention.max_sessions",
        cfg.retention
            .max_sessions
            .map_or_else(|| "none".into(), |n| n.to_string()),
        file_or_default(cfg.retention.max_sessions.is_some()),
    );
    row(
        "debug.log",
        match cfg
            .debug
            .log_setting(secrets.get("HOTL_LOG").as_deref(), Path::new(""))
        {
            crate::debug_log::Setting::Off => "off".into(),
            crate::debug_log::Setting::InDir(_) => "on, one file per run in <data dir>/logs".into(),
            crate::debug_log::Setting::At(path) => format!("on, at {}", path.display()),
        },
        env_or(secrets, &["HOTL_LOG"], false, cfg.debug.log.is_some()),
    );
    let crate::WorkerThreadsInForce {
        threads,
        from,
        ignored,
    } = crate::worker_threads_in_force(secrets, &cfg.concurrency);
    row(
        "concurrency.worker_threads",
        match ignored {
            Some(warning) => format!("{threads} ({warning})"),
            None => threads.to_string(),
        },
        match from {
            crate::WorkerThreadsFrom::Default => Source::Default,
            crate::WorkerThreadsFrom::ConfigFile => Source::File,
            crate::WorkerThreadsFrom::Env => Source::Env(crate::WORKER_THREADS_ENV),
        },
    );

    let allow = entries(cfg.allow_toml(), "allow");
    let deny = entries(cfg.deny_toml(), "deny");
    let mcp = cfg.mcp_servers().len();
    let hooks = entries(cfg.hooks_toml(), "hook");
    for (key, n) in [
        ("allow rules", allow),
        ("deny rules", deny),
        ("MCP servers", mcp),
        ("hooks", hooks),
    ] {
        row(key, n.to_string(), file_or_default(n > 0));
    }

    let env_admin = secrets.get("HOTL_PREAPPROVED");
    let (admin, admin_warning) = crate::agent::rules_load::admin_rules_path(
        env_admin.as_deref(),
        facts.admin_default_exists,
        hotl_tools::rules::enforced_build(),
    );
    problems.extend(admin_warning);
    if present(&admin) {
        let source = if admin == Path::new(crate::agent::rules_load::ADMIN_RULES_PATH) {
            Source::Default
        } else {
            Source::Env("HOTL_PREAPPROVED")
        };
        row("admin rules", admin.display().to_string(), source);
    }

    (out, problems)
}

fn run_unsandboxed(hooks_toml: Option<&str>, section: &str) -> Option<bool> {
    let table: toml::Table = toml::from_str(hooks_toml?).ok()?;
    table
        .get(section)?
        .get(hotl_tools::diagnostics::RUN_UNSANDBOXED)?
        .as_bool()
}

fn file_or_default(in_file: bool) -> Source {
    if in_file {
        Source::File
    } else {
        Source::Default
    }
}

fn mode_source(in_force: PermissionMode, asked: PermissionMode, env: bool, cfg: &Config) -> Source {
    if in_force != asked {
        Source::Build
    } else if env {
        Source::Env("HOTL_PERMISSIONS")
    } else if cfg.permissions.mode.is_some() {
        Source::File
    } else {
        Source::Default
    }
}

fn sandbox_row(cfg: &Config, facts: &Facts) -> (String, Source) {
    let env = facts.secrets.get("HOTL_SANDBOX");
    let source = env_or(
        facts.secrets,
        &["HOTL_SANDBOX"],
        false,
        cfg.behavior.sandbox.is_some(),
    );
    if env.as_deref() == Some(hotl_tools::sandbox::CONTAINER_SANDBOX_VALUE) {
        return (
            "container-sandbox (no kernel sandbox; applies in bypass mode only)".into(),
            source,
        );
    }
    if env.as_deref() == Some("off")
        || crate::agent::scaffold::container::sandbox_off_by_config(
            cfg.behavior.sandbox,
            env.as_deref(),
        )
    {
        return ("off".into(), source);
    }
    let value = match (facts.sandbox)() {
        SandboxStatus::Enforced(m) => format!("on, enforced ({m})"),
        SandboxStatus::Unavailable(why) => format!("on, but not available here: {why}"),
        SandboxStatus::Disabled => "off".into(),
        SandboxStatus::ContainerSandbox => "container-sandbox".into(),
    };
    (value, source)
}

fn entries(section: Option<String>, key: &str) -> usize {
    section
        .and_then(|t| t.parse::<toml::Value>().ok())
        .and_then(|v| v.get(key).and_then(|a| a.as_array()).map(Vec::len))
        .unwrap_or(0)
}

pub(crate) fn render_text(report: &Report) -> String {
    let state = match &report.state {
        FileState::Loaded => "loaded".to_string(),
        FileState::Missing => "none".to_string(),
        FileState::NotLoaded(e) => format!("NOT loaded: {e}"),
    };
    let mut out = format!("config file: {} ({state})\n", report.path.display());
    if let FileState::NotLoaded(_) = report.state {
        out.push_str("a session will not start until the file loads; fix it and run again\n");
        return out;
    }
    let width = report
        .settings
        .iter()
        .map(|s| s.key.len())
        .max()
        .unwrap_or(0)
        .max(21);
    for s in &report.settings {
        out.push_str(&format!(
            "{:<width$} = {:<27} ({})\n",
            s.key, s.value, s.source
        ));
    }
    for p in &report.problems {
        out.push_str(&format!("problem: {p}\n"));
    }
    out.push_str(NOT_SHOWN);
    out.push('\n');
    out
}

pub(crate) fn render_json(report: &Report) -> serde_json::Value {
    let settings: Vec<serde_json::Value> = report
        .settings
        .iter()
        .map(|s| {
            serde_json::json!({
                "key": s.key,
                "value": s.value,
                "source": s.source.to_string(),
            })
        })
        .collect();
    let mut doc = serde_json::json!({
        "schema_version": 1,
        "config_file": report.path.display().to_string(),
        "loaded": matches!(report.state, FileState::Loaded),
        "settings": settings,
        "problems": report.problems,
    });
    if let FileState::NotLoaded(e) = &report.state {
        doc["error"] = serde_json::Value::String(e.clone());
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Keys(HashMap<String, String>);

    impl SecretStore for Keys {
        fn get(&self, name: &str) -> Option<String> {
            self.0.get(name).filter(|v| !v.is_empty()).cloned()
        }
        fn get_even_empty(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
    }

    fn keys(pairs: &[(&str, &str)]) -> Keys {
        Keys(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn enforced() -> SandboxStatus {
        SandboxStatus::Enforced("seatbelt")
    }

    fn report_for(toml: Option<&str>, secrets: &Keys) -> Report {
        let dir = tempfile::tempdir().unwrap();
        if let Some(text) = toml {
            std::fs::write(dir.path().join("config.toml"), text).unwrap();
        }
        report(
            dir.path(),
            &Facts {
                secrets,
                sandbox: &enforced,
                admin_default_exists: false,
            },
        )
    }

    fn find<'a>(report: &'a Report, key: &str) -> &'a Setting {
        report
            .settings
            .iter()
            .find(|s| s.key == key)
            .unwrap_or_else(|| panic!("no row {key}"))
    }

    const ROWS: &[&str] = &[
        "provider.model",
        "provider.base_url",
        "provider.auth",
        "provider key",
        "provider.effort",
        "provider.max_tokens",
        "provider.fast_model",
        "permissions.mode",
        "permissions.plan",
        "sandbox",
        "network.egress",
        "sandbox.pass_env",
        "diagnostics.run_unsandboxed",
        "formatters.run_unsandboxed",
        "behavior.max_turns",
        "behavior.max_tool_calls",
        "behavior.max_cost_usd",
        "context.evict_tokens",
        "memory.mode",
        "agents.max_depth",
        "agents.max_children",
        "retention.max_age_days",
        "retention.max_sessions",
        "debug.log",
        "concurrency.worker_threads",
        "allow rules",
        "deny rules",
        "MCP servers",
        "hooks",
    ];

    type Case = (
        &'static str,
        &'static str,
        &'static str,
        Option<(&'static str, &'static str, &'static str)>,
    );

    const CASES: &[Case] = &[
        (
            "provider.model",
            "[provider]\nmodel = \"openai/gpt-5\"\n",
            "openai/gpt-5",
            Some((
                "HOTL_MODEL",
                "anthropic/claude-haiku-4-5",
                "anthropic/claude-haiku-4-5",
            )),
        ),
        (
            "provider.base_url",
            "[provider]\nbase_url = \"https://gw.example/v1\"\n",
            "https://gw.example/v1",
            Some((
                "HOTL_PROVIDER_BASE_URL",
                "http://127.0.0.1:9/v1",
                "http://127.0.0.1:9/v1",
            )),
        ),
        (
            "provider.auth",
            "[provider]\nauth = \"subscription\"\nbase_url = \"http://127.0.0.1:9\"\n",
            "subscription",
            Some(("HOTL_PROVIDER_AUTH", "api_key", "api_key")),
        ),
        (
            "provider key",
            "[provider]\napi_key_helper = \"echo k\"\n",
            "set (api_key_helper)",
            Some(("ANTHROPIC_API_KEY", "sk-ant-x", "set")),
        ),
        (
            "provider.effort",
            "[provider]\neffort = \"low\"\n",
            "low",
            Some(("HOTL_EFFORT", "medium", "medium")),
        ),
        (
            "provider.max_tokens",
            "[provider]\nmax_tokens = 1000\n",
            "1000",
            Some(("HOTL_MAX_TOKENS", "2000", "2000")),
        ),
        (
            "provider.fast_model",
            "[provider]\nfast_model = \"claude-sonnet-4-5\"\n",
            "claude-sonnet-4-5",
            Some(("HOTL_FAST_MODEL", "claude-opus-4-1", "claude-opus-4-1")),
        ),
        (
            "permissions.mode",
            "[permissions]\nmode = \"dontask\"\n",
            "dontask",
            Some(("HOTL_PERMISSIONS", "ask", "ask")),
        ),
        (
            "permissions.plan",
            "[permissions]\nplan = true\n",
            "on",
            Some(("HOTL_PLAN", "1", "on")),
        ),
        (
            "sandbox",
            "[behavior]\nsandbox = false\n",
            "off",
            Some(("HOTL_SANDBOX", "off", "off")),
        ),
        (
            "network.egress",
            "[network]\negress = \"off\"\n",
            "off",
            None,
        ),
        (
            "sandbox.pass_env",
            "[sandbox]\npass_env = [\"GITHUB_TOKEN\"]\n",
            "GITHUB_TOKEN",
            None,
        ),
        (
            "diagnostics.run_unsandboxed",
            "[diagnostics]\nrun_unsandboxed = true\n",
            "on",
            None,
        ),
        (
            "formatters.run_unsandboxed",
            "[formatters]\nrun_unsandboxed = true\n",
            "on",
            None,
        ),
        (
            "behavior.max_turns",
            "[behavior]\nmax_turns = 7\n",
            "7",
            Some(("HOTL_MAX_TURNS", "-1", "no cap")),
        ),
        (
            "behavior.max_tool_calls",
            "[behavior]\nmax_tool_calls = 50\n",
            "50",
            Some(("HOTL_MAX_TOOL_CALLS", "9", "9")),
        ),
        (
            "behavior.max_cost_usd",
            "[behavior]\nmax_cost_usd = 2.5\n",
            "2.5",
            Some(("HOTL_MAX_COST_USD", "5", "5")),
        ),
        (
            "context.evict_tokens",
            "[context]\nevict_tokens = 1234\n",
            "1234",
            Some(("HOTL_EVICT_TOKENS", "4321", "4321")),
        ),
        ("memory.mode", "[memory]\nmode = \"off\"\n", "off", None),
        ("agents.max_depth", "[agents]\nmax_depth = 2\n", "2", None),
        (
            "agents.max_children",
            "[agents]\nmax_children = 3\n",
            "3",
            None,
        ),
        (
            "retention.max_age_days",
            "[retention]\nmax_age_days = 30\n",
            "30",
            None,
        ),
        (
            "retention.max_sessions",
            "[retention]\nmax_sessions = 100\n",
            "100",
            None,
        ),
        (
            "debug.log",
            "[debug]\nlog = true\n",
            "on, one file per run in <data dir>/logs",
            Some((
                "HOTL_LOG",
                "/tmp/hotl-debug.log",
                "on, at /tmp/hotl-debug.log",
            )),
        ),
        (
            "concurrency.worker_threads",
            "[concurrency]\nworker_threads = 2\n",
            "2",
            Some(("HOTL_CONCURRENCY_WORKER_THREADS", "0", "0")),
        ),
        (
            "allow rules",
            "[[allow]]\ntool = \"bash\"\nprefix = \"cargo \"\n",
            "1",
            None,
        ),
        (
            "deny rules",
            "[[deny]]\ntool = \"read\"\npath_prefix = \"/x\"\n",
            "1",
            None,
        ),
        (
            "MCP servers",
            "[[mcp]]\nname = \"docs\"\ncommand = \"/bin/docs\"\n",
            "1",
            None,
        ),
        (
            "hooks",
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"/bin/guard\"\n",
            "1",
            None,
        ),
    ];

    #[test]
    fn every_row_reports_default_config_and_env() {
        let none = keys(&[]);
        let defaults = report_for(None, &none);
        let got: Vec<&str> = defaults.settings.iter().map(|s| s.key).collect();
        assert_eq!(got, ROWS);
        assert_eq!(CASES.len(), ROWS.len());
        let enforced = hotl_tools::rules::enforced_build();
        for &(key, text, file_value, env) in CASES {
            let row = find(&defaults, key);
            let default_source = if enforced && key == "permissions.mode" {
                Source::Build
            } else {
                Source::Default
            };
            assert_eq!(row.source, default_source, "{key}: {row:?}");

            let filed = report_for(Some(text), &none);
            let row = find(&filed, key);
            assert_eq!(row.source, Source::File, "{key}: {row:?}");
            assert_eq!(row.value, file_value, "{key}");

            if let Some((name, value, shown)) = env {
                let with_env = report_for(None, &keys(&[(name, value)]));
                let row = find(&with_env, key);
                assert_eq!(row.source, Source::Env(name), "{key}: {row:?}");
                assert_eq!(row.value, shown, "{key}");
                if key != "provider key" {
                    let both = report_for(Some(text), &keys(&[(name, value)]));
                    assert_eq!(find(&both, key).source, Source::Env(name), "{key}");
                }
            }
        }
        assert_eq!(
            find(&defaults, "permissions.mode").value,
            if enforced { "ask" } else { "bypass" }
        );
        assert_eq!(find(&defaults, "sandbox").value, "on, enforced (seatbelt)");
        assert_eq!(find(&defaults, "network.egress").value, "open");
        assert_eq!(find(&defaults, "provider key").value, "not set");
        assert_eq!(
            find(&defaults, "provider.base_url").value,
            "the provider's own"
        );
        assert_eq!(find(&defaults, "retention.max_age_days").value, "none");
        assert_eq!(find(&defaults, "debug.log").value, "off");
    }

    #[test]
    fn config_show_lists_worker_threads() {
        let row = |toml: Option<&str>, env: &[(&str, &str)]| {
            let r = report_for(toml, &keys(env));
            let s = find(&r, "concurrency.worker_threads");
            (s.value.clone(), s.source.clone())
        };
        assert_eq!(row(None, &[]), ("3".to_string(), Source::Default));
        assert_eq!(
            row(Some("[concurrency]\nworker_threads = 0\n"), &[]),
            ("0".to_string(), Source::File)
        );
        assert_eq!(
            row(
                Some("[concurrency]\nworker_threads = 0\n"),
                &[("HOTL_CONCURRENCY_WORKER_THREADS", "5")]
            ),
            (
                "5".to_string(),
                Source::Env("HOTL_CONCURRENCY_WORKER_THREADS")
            )
        );
        assert_eq!(
            row(None, &[("HOTL_CONCURRENCY_WORKER_THREADS", "many")]),
            (
                "3 (HOTL_CONCURRENCY_WORKER_THREADS=`many` is not a number — ignored)".to_string(),
                Source::Default
            )
        );
        let text = render_text(&report_for(None, &keys(&[])));
        assert!(
            text.lines()
                .any(|l| l.starts_with("concurrency.worker_threads") && l.contains("= 3")),
            "{text}"
        );
    }

    #[test]
    fn an_admin_rules_file_gets_its_own_row() {
        let dir = tempfile::tempdir().unwrap();
        let admin = dir.path().join("preapproved.toml");
        assert!(report_for(None, &keys(&[]))
            .settings
            .iter()
            .all(|s| s.key != "admin rules"));
        std::fs::write(&admin, "").unwrap();
        let admin_str = admin.display().to_string();
        let r = report_for(None, &keys(&[("HOTL_PREAPPROVED", admin_str.as_str())]));
        if hotl_tools::rules::enforced_build() {
            assert!(r.settings.iter().all(|s| s.key != "admin rules"));
            assert!(r
                .problems
                .iter()
                .any(|p| p.contains("HOTL_PREAPPROVED ignored in a security-enforced build")));
            return;
        }
        let row = find(&r, "admin rules");
        assert_eq!(row.value, admin_str);
        assert_eq!(row.source, Source::Env("HOTL_PREAPPROVED"));
    }

    #[test]
    fn the_key_row_never_prints_the_key() {
        let secret = "sk-ant-api03-very-secret-value";
        let r = report_for(None, &keys(&[("ANTHROPIC_API_KEY", secret)]));
        assert_eq!(find(&r, "provider key").value, "set");
        assert_eq!(
            find(&r, "provider key").source,
            Source::Env("ANTHROPIC_API_KEY")
        );
        assert!(!render_text(&r).contains(secret));
        assert!(!render_json(&r).to_string().contains(secret));
        let openai = report_for(
            Some("[provider]\nmodel = \"openai/gpt-5\"\n"),
            &keys(&[("OPENAI_API_KEY", secret)]),
        );
        assert_eq!(find(&openai, "provider key").value, "set");
        assert!(!render_text(&openai).contains(secret));
        assert!(!render_json(&openai).to_string().contains(secret));
    }

    #[test]
    fn values_match_engine_config() {
        let text = "[provider]\nmodel = \"claude-opus-4-8\"\neffort = \"high\"\nmax_tokens = 4096\n\n[behavior]\nmax_turns = 12\nmax_tool_calls = 40\nmax_cost_usd = 3.5\n\n[context]\nevict_tokens = 9000\n";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), text).unwrap();
        let cfg = Config::load(dir.path()).unwrap();
        let secrets = keys(&[("HOTL_FAST_MODEL", "claude-haiku-4-5")]);
        let (_, model) = crate::agent::provider_select::selected_model(&cfg, &secrets);
        let (engine, _) =
            crate::agent::engine_config::engine_config(&model, &secrets, &cfg).unwrap();
        let r = report(
            dir.path(),
            &Facts {
                secrets: &secrets,
                sandbox: &enforced,
                admin_default_exists: false,
            },
        );
        let value = |key: &str| find(&r, key).value.clone();
        assert_eq!(value("provider.effort"), engine.effort.unwrap().as_str());
        assert_eq!(value("provider.max_tokens"), engine.max_tokens.to_string());
        assert_eq!(value("provider.fast_model"), engine.fast_model.unwrap());
        assert_eq!(value("behavior.max_turns"), engine.max_turns.to_string());
        assert_eq!(
            value("behavior.max_tool_calls"),
            engine.max_tool_calls.to_string()
        );
        assert_eq!(
            value("behavior.max_cost_usd"),
            engine.max_cost_usd.to_string()
        );
        assert_eq!(
            value("context.evict_tokens"),
            engine.evict_threshold_tokens.to_string()
        );
        let resolved = cfg.permissions.resolve(None, None);
        assert_eq!(
            value("permissions.mode"),
            hotl_tools::rules::enforced_mode(resolved.mode).as_str()
        );
        assert_eq!(
            value("agents.max_children"),
            cfg.agents.max_children().to_string()
        );
    }

    #[test]
    fn an_unloadable_config_is_reported_and_exits_1() {
        let r = report_for(Some("[provider\nmodel = 3\n"), &keys(&[]));
        assert!(matches!(r.state, FileState::NotLoaded(_)), "{r:?}");
        assert_eq!(r.exit_code(), 1);
        let text = render_text(&r);
        let first = text.lines().next().unwrap();
        assert!(first.starts_with("config file: "), "{text}");
        assert!(first.contains("(NOT loaded: "), "{text}");
        let json = render_json(&r);
        assert_eq!(json["loaded"], false);
        assert!(json["error"].as_str().is_some());

        let missing = report_for(None, &keys(&[]));
        assert_eq!(missing.exit_code(), 0);
        assert!(render_text(&missing)
            .lines()
            .next()
            .unwrap()
            .ends_with("(none)"));
        let loaded = report_for(Some("[behavior]\nmax_turns = 3\n"), &keys(&[]));
        assert_eq!(loaded.exit_code(), 0);
        let text = render_text(&loaded);
        assert!(text.lines().next().unwrap().ends_with("(loaded)"));
        assert!(text.trim_end().ends_with(NOT_SHOWN), "{text}");
        assert!(
            text.lines().any(|l| l.starts_with("behavior.max_turns ")
                && l.contains(" = 3 ")
                && l.ends_with("(config.toml)")),
            "{text}"
        );
    }

    #[test]
    fn json_form_has_one_object_per_row() {
        let r = report_for(
            Some("[permissions]\nmode = \"ask\"\n"),
            &keys(&[("HOTL_MODEL", "anthropic/claude-opus-4-1")]),
        );
        let json = render_json(&r);
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["loaded"], true);
        assert!(json["config_file"]
            .as_str()
            .unwrap()
            .ends_with("config.toml"));
        let settings = json["settings"].as_array().unwrap();
        assert_eq!(settings.len(), r.settings.len());
        for (obj, row) in settings.iter().zip(&r.settings) {
            let obj = obj.as_object().unwrap();
            let mut fields: Vec<&str> = obj.keys().map(String::as_str).collect();
            fields.sort_unstable();
            assert_eq!(fields, ["key", "source", "value"]);
            assert_eq!(obj["key"], row.key);
            assert_eq!(obj["value"], row.value.as_str());
        }
        let mode = settings
            .iter()
            .find(|s| s["key"] == "permissions.mode")
            .unwrap();
        assert_eq!(mode["value"], "ask");
        assert_eq!(mode["source"], "config.toml");
        let model = settings
            .iter()
            .find(|s| s["key"] == "provider.model")
            .unwrap();
        assert_eq!(model["source"], "env HOTL_MODEL");
    }

    #[test]
    fn config_takes_show_or_path() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse(&v(&["show"])), Ok(Command::Show { json: false }));
        assert_eq!(
            parse(&v(&["show", "--json"])),
            Ok(Command::Show { json: true })
        );
        assert_eq!(parse(&v(&["path"])), Ok(Command::Path));
        assert!(parse(&v(&[])).is_err());
        assert!(parse(&v(&["show", "--jsno"])).is_err());
        assert!(parse(&v(&["path", "x"])).is_err());
        assert!(parse(&v(&["edit"])).is_err());
        assert_eq!(config_main(&v(&[])), 2);
        assert_eq!(config_main(&v(&["shwo"])), 2);
    }
}
