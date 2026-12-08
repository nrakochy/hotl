use crate::agent::engine_config::engine_config;
use crate::agent::headless::args::launch_flags;
use crate::agent::headless::args::plan_request;
use crate::agent::provider_select::selected_model;
use hotl_platform::SecretStore;
use hotl_tools::rules::Rules;
use std::sync::Arc;

/// Lane-2 shell hooks from config.toml `[[hook]]`, or None (M5). Threads in
/// the process-wide `SessionConcurrency` (the same shared budget `bash`/
/// `grep` draw from) — every shell hook process acquires a `subproc()`
/// permit before it spawns.
pub(crate) fn load_hooks(
    cfg: &crate::config::Config,
    concurrency: hotl_tools::concurrency::SessionConcurrency,
) -> Result<Option<Arc<dyn hotl_engine::hooks::Hooks>>, String> {
    let Some(toml) = cfg.hooks_toml() else {
        return Ok(None);
    };
    Ok(crate::shell_hooks::load_str(&toml, concurrency)?
        .map(|h| Arc::new(h) as Arc<dyn hotl_engine::hooks::Hooks>))
}

pub(crate) const ADMIN_RULES_PATH: &str = "/etc/hotl/preapproved.toml";

pub(crate) fn admin_rules_path(
    env: Option<&str>,
    default_exists: bool,
    enforced: bool,
) -> (std::path::PathBuf, Option<String>) {
    let default = std::path::PathBuf::from(ADMIN_RULES_PATH);
    let Some(env) = env.filter(|p| *p != ADMIN_RULES_PATH) else {
        return (default, None);
    };
    if default_exists {
        return (
            default,
            Some(format!(
                "HOTL_PREAPPROVED ignored: {ADMIN_RULES_PATH} is this machine's admin rules file \
                 and an environment variable cannot replace it"
            )),
        );
    }
    if enforced {
        return (
            default,
            Some("HOTL_PREAPPROVED ignored in a security-enforced build".into()),
        );
    }
    let path = std::path::PathBuf::from(env);
    let warning = (!path_present(&path)).then(|| {
        format!(
            "HOTL_PREAPPROVED=`{}` does not exist \u{2014} no admin rules are loaded",
            path.display()
        )
    });
    (path, warning)
}

fn path_present(path: &std::path::Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

pub(crate) fn admin_rules_path_from_env() -> (std::path::PathBuf, Option<String>) {
    admin_rules_path(
        std::env::var("HOTL_PREAPPROVED").ok().as_deref(),
        path_present(std::path::Path::new(ADMIN_RULES_PATH)),
        hotl_tools::rules::enforced_build(),
    )
}

pub(crate) fn load_rules_reporting(
    cfg: &crate::config::Config,
) -> Result<(Arc<Rules>, Vec<String>), String> {
    let (admin_path, admin_warning) = admin_rules_path_from_env();
    let env_mode = std::env::var("HOTL_PERMISSIONS").ok();
    let env_plan = plan_request(launch_flags().plan, std::env::var("HOTL_PLAN").ok());
    let (rules, mut warnings) = load_rules_with(
        cfg,
        Some(&admin_path),
        env_mode.as_deref(),
        env_plan.as_deref(),
    )?;
    if let Some(w) = admin_warning {
        warnings.insert(0, w);
    }
    Ok((rules, warnings))
}

pub(crate) fn refuse_before_serving(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<(), String> {
    let (_, model) = selected_model(cfg, secrets);
    engine_config(&model, secrets, cfg)?;
    load_rules_reporting(cfg)?;
    cfg.agents.max_depth()?;
    load_hooks(
        cfg,
        hotl_tools::concurrency::SessionConcurrency::new(Default::default()),
    )?;
    Ok(())
}

pub(crate) fn load_rules_with(
    cfg: &crate::config::Config,
    admin_path: Option<&std::path::Path>,
    env_mode: Option<&str>,
    env_plan: Option<&str>,
) -> Result<(Arc<Rules>, Vec<String>), String> {
    load_rules_checked(cfg, admin_path, &load_admin, env_mode, env_plan)
}

pub(crate) type AdminLoader =
    dyn Fn(&std::path::Path) -> Result<Option<hotl_tools::rules::AdminRules>, AdminRefused>;

pub(crate) fn load_rules_checked(
    cfg: &crate::config::Config,
    admin_path: Option<&std::path::Path>,
    admin_loader: &AdminLoader,
    env_mode: Option<&str>,
    env_plan: Option<&str>,
) -> Result<(Arc<Rules>, Vec<String>), String> {
    let mut warnings = Vec::new();
    let (mut rules, allow_error) =
        Rules::from_sections(cfg.allow_toml().as_deref(), cfg.deny_toml().as_deref()).map_err(
            |e| {
                format!(
                    "config.toml [[deny]] could not be read, so hotl did not start: {e}. \
                     A deny rule that is not loaded blocks nothing."
                )
            },
        )?;
    if let Some(e) = allow_error {
        warnings.push(format!(
            "config.toml [[allow]] ignored: {e} — no allow rule is in force; [[deny]] rules still apply"
        ));
    }
    let resolved = cfg.permissions.resolve(env_mode, env_plan);
    warnings.extend(resolved.warning);
    if hotl_tools::rules::enforced_build()
        && resolved.mode == hotl_tools::rules::PermissionMode::Bypass
    {
        warnings.push(
            "permissions.mode=bypass requested, but this is a security-enforced build — \
             per-action asks stay on"
                .into(),
        );
    }
    rules = rules.with_mode(resolved.mode); // enforced builds coerce Bypass→Ask inside
    rules = rules.with_plan(resolved.plan);
    // `~/`-rooted path_prefix values expand against this (plan 0025 task 1).
    rules = rules.with_home(crate::config::home_dir());
    if let Some(path) = admin_path {
        match admin_loader(path) {
            Ok(Some(admin)) => rules.merge_admin(admin),
            Ok(None) => {}
            Err(refused) => return Err(refused.message(path)),
        }
        if let Some(why) = rules.admin_deny_fault() {
            return Err(AdminRefused::Unreadable(why).message(path));
        }
    }
    if let Some(why) = rules.deny_fault() {
        return Err(format!(
            "config.toml [[deny]] could not be read, so hotl did not start: {why}. \
             A deny rule that is not loaded blocks nothing."
        ));
    }
    // After the admin merge, so the lint sees the full set. A rule that matches
    // nothing, or that the kernel cannot reach, used to be silent — and a silent
    // permission rule is the whole shape of T1-7.
    warnings.extend(rules.lint_containment(&|p| dunce::canonicalize(p).ok()));
    Ok((Arc::new(rules), warnings))
}

/// Read + trust-check the admin file. `Ok(None)` = file absent (normal).
#[cfg(unix)]
pub(crate) fn load_admin(
    path: &std::path::Path,
) -> Result<Option<hotl_tools::rules::AdminRules>, AdminRefused> {
    use std::os::unix::fs::MetadataExt;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(AdminRefused::Unreadable(e.to_string())),
    };
    hotl_tools::rules::admin_file_trusted(meta.uid(), meta.mode())
        .map_err(AdminRefused::OwnerOrMode)?;
    read_admin(path)
}

#[cfg(any(unix, test))]
pub(crate) fn read_admin(
    path: &std::path::Path,
) -> Result<Option<hotl_tools::rules::AdminRules>, AdminRefused> {
    let text =
        std::fs::read_to_string(path).map_err(|e| AdminRefused::Unreadable(e.to_string()))?;
    hotl_tools::rules::AdminRules::from_toml(&text)
        .map(Some)
        .map_err(|e| AdminRefused::Unreadable(e.to_string()))
}

#[derive(Debug)]
pub(crate) enum AdminRefused {
    #[cfg_attr(windows, allow(dead_code))]
    OwnerOrMode(String),
    #[cfg_attr(all(windows, not(test)), allow(dead_code))]
    Unreadable(String),
}

impl AdminRefused {
    pub(crate) fn message(&self, path: &std::path::Path) -> String {
        let path = path.display();
        match self {
            AdminRefused::OwnerOrMode(why) => format!(
                "the admin rules file {path} exists but was not loaded ({why}), so hotl did not \
                 start: its deny rules would be missing. To fix it: sudo chown root {path} && \
                 sudo chmod 644 {path}"
            ),
            AdminRefused::Unreadable(why) => format!(
                "the admin rules file {path} exists but was not loaded ({why}), so hotl did not \
                 start: its deny rules would be missing."
            ),
        }
    }
}

/// **The admin tier is absent on Windows**, not approximated.
///
/// `admin_file_trusted` asks a Unix-shaped question — owned by root, not
/// group- or world-writable. The Windows analogue ("owned by SYSTEM or
/// Administrators *and* not writable by Users", via `GetNamedSecurityInfoW`)
/// is a genuinely different predicate, not a translation, and a **weaker**
/// trust check on a pre-approval file is worse than no tier at all: it would
/// let a file nobody vetted pre-approve tool calls.
///
/// The precedent is in-tree — `config.rs` reasons identically about a missing
/// `$HOME`: no home simply means no Tier B, narrower and never wider.
/// `%ProgramData%\hotl\preapproved.toml` with a correct DACL predicate is a
/// follow-up, not a gap to paper over here.
#[cfg(windows)]
pub(crate) fn load_admin(
    _path: &std::path::Path,
) -> Result<Option<hotl_tools::rules::AdminRules>, AdminRefused> {
    Ok(None)
}
