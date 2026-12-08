//! `hotl doctor` (MD): report what this machine's setup will actually do —
//! provider selection, sandbox floor, config, store health — before the user
//! burns a prompt finding out. Checks never mutate state, with one deliberate
//! exception: missing `[sandbox].writable` dirs are created exactly as agent
//! startup would create them, so a creation failure is diagnosable here.

use std::path::Path;

use hotl_mcp::trust::TrustState;
use hotl_platform::{EnvSecrets, SecretStore};
use hotl_store::Masker;
use hotl_tools::sandbox;

use crate::agent::provider_select::AuthMode;
use crate::doctor_rows::{label_of, ROW_LABELS};

#[derive(Debug, PartialEq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

struct Check {
    status: Status,
    line: String,
}

fn ok(line: String) -> Check {
    Check {
        status: Status::Ok,
        line,
    }
}
fn warn(line: String) -> Check {
    Check {
        status: Status::Warn,
        line,
    }
}
fn fail(line: String) -> Check {
    Check {
        status: Status::Fail,
        line,
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DoctorArgs {
    pub audit_days: Option<u64>,
}

pub(crate) fn parse_args(args: &[String]) -> Result<DoctorArgs, String> {
    let mut audit = false;
    let mut days = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--args" => audit = true,
            "--days" => {
                days = Some(
                    it.next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .ok_or("--days needs a whole number of days")?,
                )
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if days.is_some() && !audit {
        return Err("--days goes with --args".to_string());
    }
    Ok(DoctorArgs {
        audit_days: audit.then(|| days.unwrap_or(7)),
    })
}

pub(crate) fn doctor_main(args: DoctorArgs) -> i32 {
    let config_dir = crate::agent::paths::config_dir();
    let sessions_dir = crate::agent::paths::sessions_dir();
    if let Some(days) = args.audit_days {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        print!(
            "{}",
            crate::arg_audit::run(&sessions_dir, days, now_ms).render()
        );
        return 0;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build doctor's single-threaded runtime");
    let loaded = crate::config::Config::load(&config_dir);
    let fallback = crate::config::Config::default();
    let cfg = loaded.as_ref().unwrap_or(&fallback);
    let (key_helper, gateway) = key_checks(&rt, cfg, &EnvSecrets);
    let (rules, rule_report) = match crate::agent::rules_load::load_rules_reporting(cfg) {
        Ok((rules, warnings)) => (rules, Ok(warnings)),
        Err(why) => (Default::default(), Err(why)),
    };
    let mut checks = vec![provider_check(cfg)];
    checks.extend(sandbox_check(&config_dir, &rules, cfg));
    checks.extend(egress_checks(cfg));
    checks.push(posture_section(
        hotl_tools::posture::posture(),
        hotl_tools::sandbox::pass_env(),
    ));
    checks.push(not_covered_section(&host_gaps(cfg)));
    checks.push(config_check(&config_dir, &loaded));
    checks.extend(config_warning_rows(&loaded));
    checks.extend(config_file_access_check(&config_dir.join("config.toml")));
    checks.push(permissions_check(cfg));
    checks.extend(rules_check(rule_report, cfg, effective_mode(cfg)));
    checks.extend(hooks_check(cfg));
    checks.push(sessions_check(&sessions_dir));
    checks.extend(mcp_check(&config_dir, cfg));
    checks.extend(skills_check(
        &config_dir,
        &std::env::current_dir().unwrap_or_default(),
    ));
    checks.extend([
        memory_check(
            &config_dir,
            &std::env::current_dir().unwrap_or_default(),
            cfg,
        ),
        audit_check(&sessions_dir, &Masker::from_env()),
        key_helper,
        gateway,
    ]);
    checks.push(runtime_check(&EnvSecrets, cfg));
    checks.extend(features_check(&config_dir));
    checks.extend(color_checks(&crate::term::color_env()));
    checks.push(debug_log_check(
        std::env::var("HOTL_LOG").ok().as_deref(),
        cfg,
        &crate::agent::paths::data_dir(),
    ));
    let (report, failed) = render(&checks);
    print!(
        "hotl {} \u{2014} doctor\n{report}",
        env!("CARGO_PKG_VERSION")
    );
    if failed {
        1
    } else {
        0
    }
}

fn color_checks(env: &hotl_theme::ColorEnv) -> Vec<Check> {
    let choice = hotl_theme::color_choice(env);
    let mut rows = vec![ok(format!(
        "colour: {} ({})",
        choice.depth.label(),
        choice.rule
    ))];
    rows.extend(choice.warning.map(warn));
    rows
}

fn in_row_order(checks: &[Check]) -> Vec<&Check> {
    let mut place = 0;
    let mut keyed: Vec<(usize, &Check)> = checks
        .iter()
        .map(|check| {
            let label = label_of(&check.line);
            if let Some(i) = ROW_LABELS.iter().position(|l| *l == label) {
                place = i;
            }
            (place, check)
        })
        .collect();
    keyed.sort_by_key(|(place, _)| *place);
    keyed.into_iter().map(|(_, check)| check).collect()
}

fn render(checks: &[Check]) -> (String, bool) {
    let mut out = String::new();
    let mut failed = false;
    for check in in_row_order(checks) {
        let tag = match check.status {
            Status::Ok => "ok  ",
            Status::Warn => "warn",
            Status::Fail => {
                failed = true;
                "FAIL"
            }
        };
        out.push_str(&format!("  {tag}  {}\n", check.line));
    }
    (out, failed)
}

fn source_kind(auth: AuthMode, refreshable: bool) -> &'static str {
    match auth {
        AuthMode::Subscription => "subscription — no credential held",
        AuthMode::ApiKey if refreshable => "helper",
        AuthMode::ApiKey => "static env key",
    }
}

/// Where the capability probe goes. Shares `v1_base` with the providers so a
/// bare-origin base can't make doctor call a live endpoint unreachable.
fn models_url(base: &str) -> String {
    format!("{}/models", hotl_provider::v1_base(base))
}

fn probe_line(base: &str, result: Result<u16, String>, auth: AuthMode) -> String {
    let url = models_url(base);
    let subscription = auth == AuthMode::Subscription;
    match result {
        // Nothing was authenticated from hotl's side in subscription mode, so
        // don't claim a key was accepted.
        Ok(s) if s < 400 && subscription => format!("gateway: {url} reachable (HTTP {s})"),
        Ok(s) if s < 400 => format!("gateway: {url} reachable (HTTP {s}, key accepted)"),
        // "check the key source" is wrong guidance when hotl holds no key —
        // the endpoint failed to authenticate upstream, not hotl.
        Ok(s) if (s == 401 || s == 403) && subscription => format!(
            "gateway: {url} reachable but the endpoint is not authenticated (HTTP {s}) — \
             hotl holds no credential in subscription mode; re-authenticate the endpoint"
        ),
        Ok(s) if s == 401 || s == 403 => format!(
            "gateway: {url} reachable but rejected the key (HTTP {s}) — check the key source"
        ),
        Ok(s) => format!("gateway: {url} responded HTTP {s}"),
        Err(e) => format!("gateway: {url} unreachable ({e}) — is the gateway running?"),
    }
}

fn provider_check(cfg: &crate::config::Config) -> Check {
    let auth =
        crate::agent::provider_select::auth_mode(cfg, &EnvSecrets).unwrap_or(AuthMode::ApiKey);
    match crate::agent::provider_select::select_provider(cfg, &EnvSecrets) {
        Ok((_, model, source, warnings)) => {
            let line = format!(
                "provider: {model} selected (auth: {})",
                source_kind(auth, source.refreshable())
            );
            match warnings.is_empty() {
                true => ok(line),
                false => warn(format!("{line} — {}", warnings.join(" "))),
            }
        }
        Err(msg) => fail(format!("provider: {}", msg.lines().next().unwrap_or(&msg))),
    }
}

struct Fetched {
    key: Result<Option<String>, String>,
    took: std::time::Duration,
}

fn key_checks(
    rt: &tokio::runtime::Runtime,
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> (Check, Check) {
    let helper = secrets
        .get("HOTL_API_KEY_HELPER")
        .or_else(|| cfg.provider.api_key_helper.clone());
    let base = crate::agent::provider_select::active_endpoint(cfg, secrets);
    let auth = crate::agent::provider_select::auth_mode(cfg, secrets);
    let subscription = auth == Ok(AuthMode::Subscription);
    let fetched = (!subscription && (helper.is_some() || base.is_some()))
        .then(|| crate::agent::provider_select::select_provider(cfg, secrets).ok())
        .flatten()
        .map(|(_, _, source, _)| {
            let start = std::time::Instant::now();
            let key = rt.block_on(source.get()).map_err(|e| e.to_string());
            Fetched {
                key,
                took: start.elapsed(),
            }
        });
    (
        key_helper_check(helper.is_some(), subscription, fetched.as_ref()),
        gateway_check(rt, base, auth.unwrap_or(AuthMode::ApiKey), fetched.as_ref()),
    )
}

fn key_helper_check(configured: bool, subscription: bool, fetched: Option<&Fetched>) -> Check {
    if !configured {
        return ok("key helper: not configured (static env keys)".into());
    }
    // Subscription mode never consults a key source, so running the helper
    // here would report a success that has no bearing on what hotl does.
    if subscription {
        return ok("key helper: configured but unused (auth = \"subscription\")".into());
    }
    let Some(fetched) = fetched else {
        return warn("key helper: configured, but provider selection failed (see above)".into());
    };
    match &fetched.key {
        Ok(Some(_)) => ok(format!(
            "key helper: OK ({:.1}s, key masked)",
            fetched.took.as_secs_f32()
        )),
        Ok(None) => warn("key helper: ran but produced no key".into()),
        Err(e) => fail(format!("key helper: {e}")),
    }
}

fn gateway_check(
    rt: &tokio::runtime::Runtime,
    base: Option<String>,
    auth: AuthMode,
    fetched: Option<&Fetched>,
) -> Check {
    // Provider-aware: whichever provider is active, probe the endpoint it
    // will actually use. `None` means a direct connection to the vendor.
    let Some(base) = base else {
        return ok("gateway: no custom base_url (direct provider)".into());
    };
    let key = if auth == AuthMode::Subscription {
        None
    } else {
        fetched.and_then(|f| f.key.clone().ok().flatten())
    };
    let result = gateway_probe(rt, &base, key.as_deref());
    match &result {
        Ok(s) if *s == 401 || *s == 403 => warn(probe_line(&base, result, auth)),
        Ok(s) if *s < 500 => ok(probe_line(&base, result, auth)),
        _ => fail(probe_line(&base, result, auth)),
    }
}

fn gateway_probe(
    rt: &tokio::runtime::Runtime,
    base: &str,
    key: Option<&str>,
) -> Result<u16, String> {
    rt.block_on(async {
        let client = reqwest::Client::new();
        let mut req = client
            .get(models_url(base))
            .timeout(std::time::Duration::from_secs(5));
        if let Some(k) = key {
            req = req.bearer_auth(k);
        }
        req.send()
            .await
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string())
    })
}

fn join_paths(paths: &[std::path::PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn writable_note(dirs: &[std::path::PathBuf], files: &[std::path::PathBuf]) -> String {
    match (dirs.is_empty(), files.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!(" · [sandbox].writable: {}", join_paths(dirs)),
        (true, false) => format!(" · [sandbox].writable files: {}", join_paths(files)),
        (false, false) => format!(
            " · [sandbox].writable: {} · files: {}",
            join_paths(dirs),
            join_paths(files)
        ),
    }
}

/// The read-carve as a traced section: every denied path on its own line, with
/// what put it there and whether anything can lift it. A containment set nobody
/// can trace back to a rule is one nobody will trust or maintain (plan 0025
/// task 4). Continuation lines are indented to sit under the status tag.
fn hidden_env_row(names: &[String]) -> Check {
    if names.is_empty() {
        ok("environment: no secret-looking variables to hide from shell commands".into())
    } else {
        ok(format!(
            "environment: hidden from shell commands: {} (list a name under [sandbox] pass_env \
             to pass it; provider keys are always hidden)",
            names.join(", ")
        ))
    }
}

fn containment_section(
    deny: &hotl_tools::sandbox::ReadDeny,
    containment: &hotl_tools::rules::Containment,
) -> String {
    let mut out = String::from("sandbox: containment · reads denied to shell commands");
    let mut line = |text: String| {
        out.push_str("\n        ");
        out.push_str(&text);
    };
    let row = |path: &std::path::Path, why: &str| format!("{}    {why}", path.display());
    for p in &deny.always {
        line(row(p, "built-in, not liftable"));
    }
    for p in &deny.secrets {
        line(row(p, "hotl default (lift: [sandbox].readable)"));
        for lifted in deny.lifted.iter().filter(|l| l.starts_with(p)) {
            line(format!("  readable inside it: {}", lifted.display()));
        }
    }
    for p in &deny.rules {
        // The rule text, or a fallback that still says where the path came from
        // rather than leaving a line nobody can account for.
        let why = containment
            .rule_for(p)
            .map(str::to_string)
            .unwrap_or_else(|| "a [[deny]] rule".to_string());
        line(row(p, &why));
    }
    if deny.secrets.is_empty() {
        out.push_str("\n        (every credential path lifted by [sandbox].readable)");
    }
    out.push_str(&unprojectable_block(containment));
    out
}

/// The deny rules with no kernel expression, as continuation lines. Not an
/// error: each is enforced in full in-process and only lacks kernel reach, so
/// the wording says what it still governs and what to write instead.
fn unprojectable_block(containment: &hotl_tools::rules::Containment) -> String {
    if containment.unprojectable.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\n        not reaching shell commands ({}) — still enforced for hotl's own tools:",
        containment.unprojectable.len()
    );
    for why in &containment.unprojectable {
        out.push_str(&format!("\n          {why}"));
    }
    out
}

/// Resolves and *installs* the `[sandbox]` extras (set-once) before probing —
/// the same order agent startup uses — so the verdict certifies the widened
/// floor, and each refused/dubious entry gets its own warn line.
fn sandbox_check(
    config_dir: &Path,
    rules: &hotl_tools::rules::Rules,
    cfg: &crate::config::Config,
) -> Vec<Check> {
    let (extras, warnings) =
        cfg.sandbox
            .resolve(config_dir, &crate::agent::paths::data_dir(), rules);
    let mut checks: Vec<Check> = warnings
        .into_iter()
        .map(|w| warn(format!("sandbox: {w}")))
        .collect();
    let extra_note = writable_note(&extras.writable, &extras.writable_files);
    // The resolved read-carve, printed so `hotl doctor` describes the floor
    // children actually get rather than the one config asked for (plan 0022),
    // and traced back to what put each path there (plan 0025).
    let containment = hotl_tools::rules::project(rules, &|p| dunce::canonicalize(p).ok());
    checks.push(if extras.read_deny.is_empty() {
        warn(format!(
            "sandbox: read-carve empty — sandboxed commands can read everything{}",
            unprojectable_block(&containment)
        ))
    } else {
        ok(containment_section(&extras.read_deny, &containment))
    });
    hotl_tools::sandbox::init_extras(extras);
    checks.push(hidden_env_row(&hotl_tools::sandbox::hidden_env_names()));
    // Which shell runs bash commands, and how it was found — the "how" is what
    // tells a user what to install when it is missing.
    checks.push(match hotl_tools::shell::resolve_shell() {
        Ok(spec) => ok(format!(
            "shell: {} (found via {})",
            spec.path.display(),
            spec.how
        )),
        Err(why) => warn(format!(
            "shell: none — the `bash` tool is absent from the registry. {why}"
        )),
    });
    let request = hotl_tools::posture::posture().sandbox_request.as_deref();
    if request == Some(sandbox::CONTAINER_SANDBOX_VALUE) {
        checks.push(warn(
            "sandbox: container-sandbox requested — in a bypass session no kernel floor is \
             applied and the container is the only limit; the next row is what this host \
             would otherwise enforce"
                .into(),
        ));
    }
    let disabled_by_config = sandbox::decide_disabled(
        crate::agent::scaffold::container::sandbox_off_by_config(cfg.behavior.sandbox, request),
    );
    checks.push(sandbox_row(
        sandbox::probe(),
        disabled_by_config,
        &extra_note,
    ));
    if cfg!(target_os = "linux") {
        checks.push(daemon_socket_row(sandbox::reachable_daemon_socket()));
    }
    // The probe tests the read carve in the same spawn; a host that cannot
    // enforce it keeps its `bash` allow-rules and says so instead (plan 0022
    // decision 5).
    match hotl_tools::sandbox::read_carve_enforced() {
        Some(true) => checks.push(ok(
            "sandbox: read carve enforced (verified by the probe)".into()
        )),
        Some(false) => checks.push(warn(
            "sandbox: the read carve is NOT enforced on this host — a sandboxed command \
             can read hotl's own config/state and your credentials; every ask is marked \
             `reads:open`"
                .into(),
        )),
        None => {}
    }
    for failure in hotl_tools::sandbox::read_carve_failures() {
        checks.push(warn(format!(
            "sandbox: the read carve could not open {failure} — reads under it are denied \
             to sandboxed commands, which is fail-closed but was not asked for"
        )));
    }
    checks
}

fn posture_section(posture: &hotl_tools::posture::Posture, pass_env: &[String]) -> Check {
    let mut out = String::from("posture · security settings, read once at start");
    for row in posture.rows(pass_env) {
        out.push_str(&format!("\n        {row}"));
    }
    ok(out)
}

fn host_gaps(cfg: &crate::config::Config) -> Vec<hotl_tools::posture::Gap> {
    let (policy, _) = cfg.network.egress_policy();
    let status = sandbox::probe();
    let udp = if matches!(policy, hotl_tools::net::EgressPolicy::Open) {
        Ok(())
    } else {
        sandbox::udp_filter_status()
    };
    hotl_tools::posture::not_covered(&hotl_tools::posture::HostFacts {
        os: std::env::consts::OS,
        status: &status,
        unix_sockets: hotl_tools::posture::posture().unix_sockets,
        daemon_socket: sandbox::reachable_daemon_socket(),
        egress: &policy,
        udp,
    })
}

fn not_covered_section(gaps: &[hotl_tools::posture::Gap]) -> Check {
    if gaps.is_empty() {
        return ok(
            "not covered · nothing known: the sandbox covers every case hotl checks on this system"
                .into(),
        );
    }
    let mut out = String::from("not covered · what this sandbox does not cover on this system");
    for gap in gaps {
        out.push_str(&format!("\n        {}    {}", gap.name, gap.detail));
    }
    warn(out)
}

fn daemon_socket_row(socket: Option<&Path>) -> Check {
    match socket {
        Some(path) => warn(format!(
            "container socket: {} reachable (not blocked on Linux)",
            path.display()
        )),
        None => ok("container socket: none found".into()),
    }
}

fn sandbox_row(status: sandbox::SandboxStatus, by_config: bool, extra_note: &str) -> Check {
    match status {
        sandbox::SandboxStatus::Enforced(m) => ok(format!("sandbox: enforced ({m}){extra_note}")),
        sandbox::SandboxStatus::Disabled if by_config => warn(
            "sandbox: disabled by [behavior] sandbox = false — every exec is individually gated"
                .into(),
        ),
        sandbox::SandboxStatus::Disabled => {
            warn("sandbox: disabled via HOTL_SANDBOX=off — every exec is individually gated".into())
        }
        sandbox::SandboxStatus::Unavailable(reason) => warn(format!(
            "sandbox: unavailable ({reason}) — every exec is individually gated"
        )),
        sandbox::SandboxStatus::ContainerSandbox => warn(
            "sandbox: container-sandbox — no kernel floor; the container is the only limit on \
             shell commands"
                .into(),
        ),
    }
}

/// The egress posture, with the effective allowlist split by source. The list
/// hotl ships is the one an eventual default flip imposes on everyone, so it
/// has to be enumerable without reading source (0026 Step 1.3).
///
/// Reads the config rather than `egress_state()`: resolving the state starts
/// the filtering proxy, and `doctor` reports posture, it does not open sockets.
fn egress_checks(cfg: &crate::config::Config) -> Vec<Check> {
    let (policy, warning) = cfg.network.egress_policy();
    let mut checks: Vec<Check> = Vec::new();
    if let Some(warning) = warning {
        checks.push(fail(format!("egress: {warning}")));
    }
    match &policy {
        hotl_tools::net::EgressPolicy::Open => {
            checks.push(ok("egress: open — unrestricted; the human gate is the \
                            exfiltration boundary"
                .into()));
        }
        hotl_tools::net::EgressPolicy::Off => {
            checks.push(ok(
                "egress: off — loopback and unix sockets only, no ask (no proxy in the path)"
                    .into(),
            ));
        }
        hotl_tools::net::EgressPolicy::Allowlist(effective) => {
            let starter = cfg.network.starter_count();
            let custom: Vec<&String> = effective.iter().skip(starter).collect();
            checks.push(ok(format!(
                "egress: allowlist — {} host{} total",
                effective.len(),
                if effective.len() == 1 { "" } else { "s" }
            )));
            if starter > 0 {
                checks.push(ok(format!(
                    "egress: {starter} from hotl's starter list \
                     (set [network].defaults = false to drop): {}",
                    hotl_tools::net::STARTER_ALLOW.join(", ")
                )));
            }
            checks.push(if custom.is_empty() {
                ok("egress: 0 from config.toml [network].allow".into())
            } else {
                ok(format!(
                    "egress: {} from config.toml [network].allow: {}",
                    custom.len(),
                    custom
                        .iter()
                        .map(|h| h.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            });
        }
    }
    if cfg!(target_os = "linux") {
        checks.extend(linux_egress_rows(
            &policy,
            hotl_tools::sandbox::udp_filter_status(),
        ));
    }
    checks
}

fn linux_egress_rows(
    policy: &hotl_tools::net::EgressPolicy,
    udp: Result<(), String>,
) -> Vec<Check> {
    if matches!(policy, hotl_tools::net::EgressPolicy::Open) {
        return Vec::new();
    }
    let mut rows = vec![match udp {
        Ok(()) => ok("egress: UDP blocked (system call filter, verified by the probe)".into()),
        Err(reason) => warn(format!(
            "egress: UDP is NOT blocked ({reason}) — only TCP is limited, and asks say \
             net:off(tcp-only)"
        )),
    }];
    if matches!(policy, hotl_tools::net::EgressPolicy::Allowlist(_)) {
        rows.push(warn(
            "egress: on Linux the allowlist cannot stop a command from reaching another host \
             on the proxy's port"
                .into(),
        ));
    }
    rows
}

fn config_check(
    config_dir: &Path,
    loaded: &Result<crate::config::Config, crate::config::ConfigError>,
) -> Check {
    let path = config_dir.join("config.toml");
    match loaded {
        Err(e) => {
            let mut lines = e.message.trim_end().lines();
            let first = lines.next().unwrap_or("");
            let mut line = format!("config: {} not loaded \u{2014} {first}", e.path.display());
            for rest in e.message.trim_end().lines() {
                line.push_str("\n  ");
                line.push_str(rest);
            }
            fail(line)
        }
        Ok(_) if path.is_file() => ok(format!("config: {} loaded", path.display())),
        Ok(_) => ok(format!(
            "config: none at {} (defaults; run `hotl setup`)",
            path.display()
        )),
    }
}

fn config_file_access_check(path: &Path) -> Option<Check> {
    use hotl_platform::PrivateFs;
    let access = hotl_platform::PRIVATE_FS.effective_access(path).ok()?;
    if access.owner_only {
        return Some(ok("config file: only you can read it".to_string()));
    }
    let fix = if cfg!(windows) {
        format!(
            "icacls \"{}\" /inheritance:r /grant:r \"%USERNAME%:F\"",
            path.display()
        )
    } else {
        format!("chmod 600 {}", path.display())
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).ok()?.permissions().mode();
        if mode & 0o022 != 0 {
            return Some(fail(format!(
                "config file: {} can be changed by other users \u{2014} anyone who can write it can make hotl run commands. Fix: {fix}",
                path.display()
            )));
        }
    }
    Some(warn(format!(
        "config file: {} can be read by {} \u{2014} it can hold tokens and it decides what runs without asking. Fix: {fix}",
        path.display(),
        access.other_readers.join(", ")
    )))
}

fn config_warning_rows(
    loaded: &Result<crate::config::Config, crate::config::ConfigError>,
) -> Vec<Check> {
    loaded
        .as_ref()
        .map(|cfg| cfg.warnings().iter().cloned().map(warn).collect())
        .unwrap_or_default()
}

fn permissions_check(cfg: &crate::config::Config) -> Check {
    let resolved = cfg.permissions.resolve(
        std::env::var("HOTL_PERMISSIONS").ok().as_deref(),
        std::env::var("HOTL_PLAN").ok().as_deref(),
    );
    let (admin, _) = crate::agent::rules_load::admin_rules_path_from_env();
    let admin_note = match crate::agent::rules_load::load_admin(&admin) {
        Ok(Some(_)) => format!(" · admin rules: {}", admin.display()),
        Ok(None) => String::new(),
        Err(refused) => return fail(format!("permissions: {}", refused.message(&admin))),
    };
    if let Some(w) = resolved.warning {
        return warn(format!("permissions: {w}"));
    }
    if hotl_tools::rules::enforced_build() {
        return ok("permissions: enforced (build) — mode config is ignored".into());
    }
    let mode_word = resolved.mode.as_str();
    let plan_note = if resolved.plan { " · plan" } else { "" };
    // 0036: bypass never blocks — the protected floor notifies (⚑) or
    // refuses instead of prompting; the other modes keep the blocking ask.
    let floor_note = if resolved.mode == hotl_tools::rules::PermissionMode::Bypass {
        "protected paths run or are refused with a ⚑ notice, never a prompt; \
         outside-session writes are refused"
    } else {
        "protected paths always ask"
    };
    ok(format!(
        "permissions: {mode_word}{plan_note} ({floor_note}){admin_note}"
    ))
}

/// The rule set, plus its lint. `Rules::lint` reports rules that can never
/// match and `lint_containment` adds the ones the kernel cannot reach; a lint
/// line nobody prints is a rule that fails silently, which is the shape of T1-7.
fn effective_mode(cfg: &crate::config::Config) -> hotl_tools::rules::PermissionMode {
    if hotl_tools::rules::enforced_build() {
        return hotl_tools::rules::PermissionMode::Ask;
    }
    cfg.permissions
        .resolve(
            std::env::var("HOTL_PERMISSIONS").ok().as_deref(),
            std::env::var("HOTL_PLAN").ok().as_deref(),
        )
        .mode
}

fn rules_check(
    loaded: Result<Vec<String>, String>,
    cfg: &crate::config::Config,
    mode: hotl_tools::rules::PermissionMode,
) -> Vec<Check> {
    let rule_warnings = match loaded {
        Ok(warnings) => warnings,
        Err(why) => return vec![fail(format!("rules: {why}"))],
    };
    let allow_ignored = rule_warnings
        .iter()
        .any(|w| w.starts_with("config.toml [[allow]] ignored: "));
    let mut checks = if cfg.allow_toml().is_none() && cfg.deny_toml().is_none() {
        let meaning = match mode {
            hotl_tools::rules::PermissionMode::Ask => "ask mode: every gated tool call asks",
            hotl_tools::rules::PermissionMode::Bypass => "bypass: nothing asks",
            hotl_tools::rules::PermissionMode::DontAsk => {
                "dontask: every gated tool call is refused"
            }
        };
        vec![ok(format!("allow rules: none ({meaning})"))]
    } else if allow_ignored {
        Vec::new()
    } else {
        vec![ok(
            "allow rules: [[allow]]/[[deny]] in config.toml loaded".into()
        )]
    };
    for line in rule_warnings {
        if line.starts_with("note: ") {
            continue;
        }
        checks.push(warn(format!("rules: {line}")));
    }
    checks
}

fn hooks_check(cfg: &crate::config::Config) -> Option<Check> {
    let concurrency = hotl_tools::concurrency::SessionConcurrency::new(Default::default());
    crate::agent::rules_load::load_hooks(cfg, concurrency)
        .err()
        .map(|why| fail(format!("hooks: {why}")))
}

/// MCP servers and what the trust gate will do with each. This is also where
/// `trust.toml`'s parse warnings surface: `build_registry` loads the store with
/// `TrustStore::load`, which drops them, so a corrupt file would otherwise show
/// up only as an unexplained wave of re-prompts.
fn mcp_check(config_dir: &Path, cfg: &crate::config::Config) -> Vec<Check> {
    let servers = cfg.mcp_servers();
    let (store, warnings) = hotl_mcp::trust::TrustStore::load_reporting(config_dir);
    let mut checks: Vec<Check> = warnings
        .into_iter()
        .map(|w| warn(format!("mcp: {w}")))
        .collect();
    // Stale grants are reported even with nothing configured — removing the
    // last `[[mcp]]` entry is precisely how a grant is orphaned.
    if servers.is_empty() {
        checks.push(ok("mcp: no servers configured".into()));
        checks.extend(stale_grant_checks(&store, &servers));
        return checks;
    }
    let workspace = hotl_tools::workspace_root();
    let states: Vec<_> = servers
        .iter()
        .map(|s| {
            let fp = hotl_mcp::trust::Fingerprint::of(s);
            (s.name.as_str(), store.state(&s.name, &fp, workspace))
        })
        .collect();
    let count = |want| states.iter().filter(|(_, s)| *s == want).count();
    let remote = servers.iter().filter(|s| s.is_remote()).count();
    checks.push(ok(format!(
        "mcp: {} server(s) configured ({} trusted, {} screen on first use, {remote} over HTTP)",
        servers.len(),
        count(TrustState::Trusted),
        count(TrustState::Untrusted)
    )));
    // URL servers (0063 T6): a token var that is not set, and a host the
    // egress policy would refuse. `host_allowed` only — doctor never asks.
    for s in servers.iter().filter(|s| s.is_remote()) {
        if let Some(var) = &s.bearer_token_env {
            let set = EnvSecrets.get(var).is_some_and(|v| !v.trim().is_empty());
            if !set {
                checks.push(warn(format!(
                    "mcp: `{}` reads its token from `${var}`, which is not set — export it \
                     before a turn reaches the server",
                    s.name
                )));
            }
        }
        if let Some(url) = &s.url {
            if let hotl_tools::net::HostVerdict::Denied(reason) =
                hotl_tools::net::host_allowed(hotl_mcp::http::url_host(url))
            {
                checks.push(warn(format!(
                    "mcp: `{}` would be refused — {reason}",
                    s.name
                )));
            }
        }
    }
    for (name, _) in states.iter().filter(|(_, s)| *s == TrustState::Unhashable) {
        checks.push(warn(format!(
            "mcp: `{name}`'s binary cannot be read, so hotl will ask every time — \
             fix the path, or run: hotl mcp untrust {name}"
        )));
    }
    checks.extend(stale_grant_checks(&store, &servers));
    checks
}

/// The skill roster as the next session will see it (0068 T8): one `ok`
/// line, or a `warn` per collision, unreachable skill, bad glob and budget
/// step. Built by `skills_cli::discover_for_cli`, which loads it the way
/// `build_registry` does.
fn skills_check(config_dir: &Path, cwd: &Path) -> Vec<Check> {
    let (tool, warnings, roots) =
        crate::skills_cli::discover_for_cli(config_dir, &crate::agent::paths::data_dir(), cwd);
    let mut checks: Vec<Check> = warnings
        .into_iter()
        .map(|w| warn(format!("skills: {w}")))
        .collect();
    let Some(tool) = tool else {
        checks.push(ok("skills: none discovered".into()));
        return checks;
    };
    let report = tool.catalog_report();
    checks.push(ok(format!(
        "skills: {} discovered from {roots} roots, catalog {} bytes of {}",
        tool.roster().count(),
        report.bytes,
        report.budget_bytes.unwrap_or(0)
    )));
    for step in &report.steps {
        checks.push(warn(format!(
            "skills: the roster was over its budget — {step} (raise [skills] catalog_tokens or trim a source)"
        )));
    }
    checks
}

/// Grants whose server has left the config. Harmless — the fingerprint must
/// still match — but they are the residue nothing else reports.
fn stale_grant_checks(
    store: &hotl_mcp::trust::TrustStore,
    servers: &[hotl_mcp::config::ServerConfig],
) -> Vec<Check> {
    let mut stale: Vec<_> = store
        .entries()
        .map(|(n, _)| n.to_string())
        .filter(|n| !servers.iter().any(|s| &s.name == n))
        .collect();
    stale.sort();
    stale
        .into_iter()
        .map(|n| {
            warn(format!(
                "mcp: trust.toml holds a grant for `{n}`, which is no longer \
                 configured — run: hotl mcp untrust {n}"
            ))
        })
        .collect()
}

fn sessions_check(sessions_dir: &Path) -> Check {
    if let Err(e) = std::fs::create_dir_all(sessions_dir) {
        return fail(format!(
            "sessions: cannot create {}: {e}",
            sessions_dir.display()
        ));
    }
    let probe = sessions_dir.join(".doctor-probe");
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            ok(format!("sessions: {} (writable)", sessions_dir.display()))
        }
        Err(e) => fail(format!(
            "sessions: {} not writable: {e}",
            sessions_dir.display()
        )),
    }
}

/// The dial, the per-user file and the project file for this cwd (0069).
fn memory_check(config_dir: &Path, cwd: &Path, cfg: &crate::config::Config) -> Check {
    let mode = match cfg.memory.mode() {
        Ok(m) => m,
        Err(w) => return warn(format!("memory: {w}")),
    };
    if mode == hotl_engine::MemoryMode::Off {
        return ok("memory: off ([memory] mode) — no memory file loads".into());
    }
    let user = match hotl_context::load_memory(config_dir) {
        Some((_, Some(notice))) => format!("user file loads, but is cut — {notice}"),
        Some((_, None)) => "user file loads".into(),
        None => format!("no user file ({}/memory/MEMORY.md)", config_dir.display()),
    };
    let project = crate::agent::scaffold::project_id_for(cwd);
    let dir = crate::agent::paths::data_dir()
        .join("memory")
        .join(&project);
    let path = dir.join(hotl_context::memory::MEMORY_FILE);
    let project_line = match std::fs::metadata(&path) {
        Ok(m) => format!(
            "project file {} ({} of {} B)",
            path.display(),
            m.len(),
            hotl_context::MEMORY_BUDGET_BYTES
        ),
        Err(_) => format!("no project file yet ({})", path.display()),
    };
    ok(format!(
        "memory: {} · {user} · {project_line}",
        mode.as_str()
    ))
}

fn runtime_check(secrets: &dyn SecretStore, cfg: &crate::config::Config) -> Check {
    let crate::WorkerThreadsInForce {
        threads,
        from,
        ignored,
    } = crate::worker_threads_in_force(secrets, &cfg.concurrency);
    let shape = match threads {
        0 => "everything on one thread".to_string(),
        1 => "console on the main thread, engine on 1 worker thread".to_string(),
        n => format!("console on the main thread, engine on {n} worker threads"),
    };
    let from = match from {
        crate::WorkerThreadsFrom::Default => "the default",
        crate::WorkerThreadsFrom::ConfigFile => "config.toml",
        crate::WorkerThreadsFrom::Env => crate::WORKER_THREADS_ENV,
    };
    let line = format!("runtime: {shape} (from {from})");
    match ignored {
        Some(warning) => warn(format!("{line}; {warning}")),
        None => ok(line),
    }
}

fn debug_log_check(env: Option<&str>, cfg: &crate::config::Config, data_dir: &Path) -> Check {
    ok(crate::debug_log::describe(
        &cfg.debug.log_setting(env, data_dir),
    ))
}

fn audit_check(sessions_dir: &Path, masker: &Masker) -> Check {
    let hits = hotl_store::audit_secrets(sessions_dir, masker);
    if hits.is_empty() {
        ok("secrets audit: no current secret values found in stored logs".into())
    } else {
        warn(format!(
            "secrets audit: {} log(s) contain values that are now secrets — rotate them (first: {})",
            hits.len(),
            hits[0].display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sandbox_row_lists_file_entries_separately() {
        let dirs: Vec<std::path::PathBuf> = vec!["/c/bazel".into(), "/c/npm".into()];
        let files: Vec<std::path::PathBuf> = vec!["/home/u/.ssh/known_hosts".into()];
        assert_eq!(writable_note(&[], &[]), "");
        assert_eq!(
            writable_note(&dirs, &[]),
            " · [sandbox].writable: /c/bazel, /c/npm"
        );
        assert_eq!(
            writable_note(&dirs, &files),
            " · [sandbox].writable: /c/bazel, /c/npm · files: /home/u/.ssh/known_hosts"
        );
        assert_eq!(
            writable_note(&[], &files),
            " · [sandbox].writable files: /home/u/.ssh/known_hosts"
        );
        let row = sandbox_row(
            sandbox::SandboxStatus::Enforced("seatbelt"),
            false,
            &writable_note(&dirs, &files),
        );
        assert_eq!(
            row.line,
            "sandbox: enforced (seatbelt) · [sandbox].writable: /c/bazel, /c/npm · files: /home/u/.ssh/known_hosts"
        );
    }

    #[test]
    fn the_read_deny_rows_show_what_is_readable_inside_a_credential_dir() {
        let deny = hotl_tools::sandbox::ReadDeny {
            always: vec!["/data/hotl".into()],
            secrets: vec!["/home/u/.ssh".into(), "/home/u/.aws".into()],
            rules: Vec::new(),
            lifted: vec!["/home/u/.ssh/known_hosts".into()],
        };
        let text = containment_section(&deny, &hotl_tools::rules::Containment::default());
        assert_eq!(
            text,
            "sandbox: containment · reads denied to shell commands\n        \
             /data/hotl    built-in, not liftable\n        \
             /home/u/.ssh    hotl default (lift: [sandbox].readable)\n          \
             readable inside it: /home/u/.ssh/known_hosts\n        \
             /home/u/.aws    hotl default (lift: [sandbox].readable)"
        );
    }

    #[test]
    fn doctor_names_the_colour_level_and_the_rule_that_chose_it() {
        let rows = color_checks(&hotl_theme::ColorEnv {
            term: Some("tmux-256color".into()),
            ..Default::default()
        });
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].status, Status::Ok));
        assert_eq!(
            rows[0].line,
            "colour: 256 colours (TERM names a 256-colour terminal and COLORTERM does not say 24-bit)"
        );
        let rows = color_checks(&hotl_theme::ColorEnv {
            hotl_color: Some("bright".into()),
            no_color: Some("1".into()),
            ..Default::default()
        });
        assert_eq!(rows[0].line, "colour: no colour (NO_COLOR is set)");
        assert!(matches!(rows[1].status, Status::Warn));
        assert!(
            rows[1].line.contains("HOTL_COLOR=\"bright\""),
            "{}",
            rows[1].line
        );
    }

    #[test]
    fn doctor_always_runs_the_full_secrets_check() {
        let data = tempfile::tempdir().unwrap();
        let sessions = data.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let old = sessions.join("old.jsonl");
        std::fs::write(&old, "{\"text\":\"sk-doctor-value-1\"}\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400))
            .unwrap();
        let masker = Masker::empty().with_value("DOCTOR_KEY", "sk-doctor-value-1");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        std::fs::write(
            data.path().join("housekeeping.json"),
            format!("{{\"audited_at_ms\":{now},\"full_audit_at_ms\":{now}}}"),
        )
        .unwrap();

        let check = audit_check(&sessions, &masker);
        assert!(matches!(check.status, Status::Warn), "{}", check.line);
        assert!(
            check
                .line
                .starts_with("secrets audit: 1 log(s) contain values"),
            "{}",
            check.line
        );
    }

    #[test]
    fn the_printer_puts_rows_in_row_label_order_and_keeps_unlisted_rows_with_the_row_before() {
        let checks = vec![
            ok("provider: m selected (auth: api key)".into()),
            ok("sandbox: containment".into()),
            ok("shell: /bin/bash (found via PATH)".into()),
            ok("sandbox: enforced (seatbelt)".into()),
            ok("egress: open".into()),
            ok("config: none".into()),
            warn("config.toml: unknown key a.b — ignored".into()),
            ok("config file: only you can read it".into()),
            ok("permissions: bypass".into()),
            ok("allow rules: none (bypass: nothing asks)".into()),
            warn("rules: never matches".into()),
            ok("sessions: /s (writable)".into()),
            ok("mcp: no servers configured".into()),
            ok("skills: none discovered".into()),
            ok("memory: off".into()),
            ok("secrets audit: none".into()),
            ok("key helper: not configured".into()),
            ok("gateway: no custom base_url".into()),
            ok("runtime: everything on one thread (from config.toml)".into()),
            ok("features: no experimental or deprecated switches set".into()),
            ok("colour: 256 colours (TERM names a 256-colour terminal)".into()),
        ];
        let (out, failed) = render(&checks);
        assert!(!failed);
        let labels: Vec<&str> = out
            .lines()
            .map(|l| label_of(l.trim_start()[6..].trim_start()))
            .collect();
        assert_eq!(
            labels,
            [
                "provider",
                "sandbox",
                "sandbox",
                "shell",
                "egress",
                "config",
                "config.toml",
                "config file",
                "permissions",
                "allow rules",
                "rules",
                "sessions",
                "mcp",
                "skills",
                "memory",
                "secrets audit",
                "key helper",
                "gateway",
                "runtime",
                "features",
                "colour",
            ]
        );
        let mut seen: Vec<&str> = labels
            .iter()
            .copied()
            .filter(|l| ROW_LABELS.contains(l))
            .collect();
        seen.dedup();
        assert_eq!(seen, ROW_LABELS);
    }

    #[test]
    fn doctor_takes_args_and_days_only() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_args(&a(&[])), Ok(DoctorArgs::default()));
        assert_eq!(
            parse_args(&a(&["--args"])),
            Ok(DoctorArgs {
                audit_days: Some(7)
            })
        );
        assert_eq!(
            parse_args(&a(&["--days", "3", "--args"])),
            Ok(DoctorArgs {
                audit_days: Some(3)
            })
        );
        assert_eq!(
            parse_args(&a(&["--days", "3"])),
            Err("--days goes with --args".to_string())
        );
        assert_eq!(
            parse_args(&a(&["--args", "--days", "x"])),
            Err("--days needs a whole number of days".to_string())
        );
        assert_eq!(
            parse_args(&a(&["--arg"])),
            Err("unknown argument `--arg`".to_string())
        );
    }

    fn load_check(text: &str) -> (Check, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), text).unwrap();
        let loaded = crate::config::Config::load(dir.path());
        let check = config_check(dir.path(), &loaded);
        let (report, _) = render(std::slice::from_ref(&check));
        (check, report)
    }

    #[cfg(unix)]
    fn config_with_mode(mode: u32) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        (dir, path)
    }

    #[test]
    fn a_private_config_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        drop(
            hotl_platform::PrivateFs::create_file_new(
                &hotl_platform::PRIVATE_FS,
                &path,
                hotl_platform::Writes::FromStart,
            )
            .unwrap(),
        );
        let check = config_file_access_check(&path).unwrap();
        assert_eq!(check.status, Status::Ok);
        assert_eq!(check.line, "config file: only you can read it");
        assert!(config_file_access_check(&dir.path().join("nope.toml")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_world_readable_config_is_a_warning() {
        let (_dir, path) = config_with_mode(0o644);
        let check = config_file_access_check(&path).unwrap();
        assert_eq!(check.status, Status::Warn);
        assert!(check.line.contains("can be read by"), "{}", check.line);
        assert!(check
            .line
            .contains(&format!("Fix: chmod 600 {}", path.display())));
    }

    #[cfg(unix)]
    #[test]
    fn a_world_writable_config_is_a_failure() {
        for mode in [0o666, 0o664] {
            let (_dir, path) = config_with_mode(mode);
            let check = config_file_access_check(&path).unwrap();
            assert_eq!(check.status, Status::Fail);
            assert!(
                check.line.contains("can be changed by other users"),
                "{}",
                check.line
            );
            assert!(check
                .line
                .contains(&format!("Fix: chmod 600 {}", path.display())));
        }
    }

    #[test]
    fn config_check_fails_on_a_wrong_typed_value() {
        let (check, _) = load_check("[sandbox]\nwritable = 5\n");
        assert!(matches!(check.status, Status::Fail));
        assert!(check.line.contains("not loaded"), "{}", check.line);
        assert!(check.line.contains("writable"), "{}", check.line);
    }

    #[test]
    fn config_check_fails_on_a_syntax_error() {
        let (check, _) = load_check("[sandbox\n");
        assert!(matches!(check.status, Status::Fail));
        assert!(check.line.contains("not loaded"), "{}", check.line);
    }

    #[test]
    fn config_check_is_ok_for_a_file_that_loads() {
        let (check, _) = load_check("[sandbox]\nwritable = []\n");
        assert!(matches!(check.status, Status::Ok));
        assert!(check.line.contains("loaded"), "{}", check.line);
        assert!(!check.line.contains("not loaded"));
    }

    #[test]
    fn a_broken_config_makes_one_row() {
        let (_, report) = load_check("[sandbox]\nwritable = 5\n");
        assert_eq!(report.matches("not loaded").count(), 1, "{report}");
    }

    #[test]
    fn an_unknown_key_is_a_warn_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[behavior]\nmax_turn = 5\n").unwrap();
        let loaded = crate::config::Config::load(dir.path());
        let rows = config_warning_rows(&loaded);
        assert_eq!(
            lines(&rows),
            "warn config.toml: unknown key behavior.max_turn \u{2014} did you mean behavior.max_turns? \u{2014} ignored\n"
        );
    }

    #[test]
    fn an_unknown_section_is_a_fail_row() {
        let (check, _) = load_check("[permission]\nmode = \"ask\"\n");
        assert!(matches!(check.status, Status::Fail));
        assert!(
            check.line.contains("did you mean [permissions]"),
            "{}",
            check.line
        );
    }

    #[test]
    fn doctor_reports_the_sandbox_as_disabled_by_config() {
        let row = sandbox_row(sandbox::SandboxStatus::Disabled, true, "");
        assert!(matches!(row.status, Status::Warn));
        assert_eq!(
            row.line,
            "sandbox: disabled by [behavior] sandbox = false — every exec is individually gated"
        );
        let row = sandbox_row(sandbox::SandboxStatus::Disabled, false, "");
        assert_eq!(
            row.line,
            "sandbox: disabled via HOTL_SANDBOX=off — every exec is individually gated"
        );
    }

    #[test]
    fn the_linux_egress_rows_say_what_the_filter_and_the_allowlist_cover() {
        use hotl_tools::net::EgressPolicy;
        assert!(linux_egress_rows(&EgressPolicy::Open, Ok(())).is_empty());
        let off = linux_egress_rows(&EgressPolicy::Off, Ok(()));
        assert_eq!(off.len(), 1);
        assert!(matches!(off[0].status, Status::Ok));
        assert!(off[0].line.contains("UDP blocked"));
        let missing = linux_egress_rows(&EgressPolicy::Off, Err("no filter".into()));
        assert!(matches!(missing[0].status, Status::Warn));
        assert!(missing[0].line.contains("UDP is NOT blocked (no filter)"));
        let allow = linux_egress_rows(&EgressPolicy::Allowlist(vec!["a.com".into()]), Ok(()));
        assert_eq!(allow.len(), 2);
        assert!(allow[1].line.contains("another host on the proxy's port"));
    }

    #[test]
    fn the_environment_row_lists_hidden_names() {
        let row = hidden_env_row(&["GITHUB_TOKEN".into(), "NPM_TOKEN".into()]);
        assert!(
            row.line
                .starts_with("environment: hidden from shell commands: GITHUB_TOKEN, NPM_TOKEN"),
            "{}",
            row.line
        );
        assert!(row.line.contains("[sandbox] pass_env"), "{}", row.line);
        let none = hidden_env_row(&[]);
        assert!(
            none.line.contains("no secret-looking variables"),
            "{}",
            none.line
        );
    }

    #[test]
    fn the_container_socket_row_names_a_reachable_socket() {
        let row = daemon_socket_row(Some(std::path::Path::new("/var/run/docker.sock")));
        assert!(matches!(row.status, Status::Warn));
        assert_eq!(
            row.line,
            "container socket: /var/run/docker.sock reachable (not blocked on Linux)"
        );
        let row = daemon_socket_row(None);
        assert!(matches!(row.status, Status::Ok));
        assert_eq!(row.line, "container socket: none found");
    }

    #[test]
    fn doctor_lists_what_the_sandbox_does_not_cover() {
        let status = sandbox::SandboxStatus::Enforced("landlock");
        let allow = hotl_tools::net::EgressPolicy::Allowlist(vec!["github.com".into()]);
        let gaps = hotl_tools::posture::not_covered(&hotl_tools::posture::HostFacts {
            os: "linux",
            status: &status,
            unix_sockets: sandbox::UnixSockets::DenyDaemons,
            daemon_socket: Some(std::path::Path::new("/var/run/docker.sock")),
            egress: &allow,
            udp: Err("no seccomp".into()),
        });
        let row = not_covered_section(&gaps);
        assert!(matches!(row.status, Status::Warn));
        let mut lines = row.line.lines();
        assert_eq!(
            lines.next(),
            Some("not covered · what this sandbox does not cover on this system")
        );
        let names: Vec<&str> = lines
            .map(|l| l.trim_start().split("    ").next().unwrap_or(""))
            .collect();
        assert_eq!(
            names,
            [
                "protected sub-paths",
                "container sockets",
                "UDP",
                "proxy-port reach"
            ]
        );
        assert!(row.line.contains(".git/hooks"), "{}", row.line);
        let none = not_covered_section(&[]);
        assert!(matches!(none.status, Status::Ok));
        assert!(none.line.starts_with("not covered · nothing known"));
    }

    #[test]
    fn doctor_prints_the_posture() {
        let posture = hotl_tools::posture::Posture::from_lookup(|name| {
            (name == "HOTL_UNIX_SOCKETS").then(|| "open".to_string())
        });
        let row = posture_section(&posture, &["GITHUB_TOKEN".to_string()]);
        assert!(matches!(row.status, Status::Ok));
        assert!(row
            .line
            .starts_with("posture · security settings, read once at start"));
        assert!(
            row.line.contains("open (HOTL_UNIX_SOCKETS=open)"),
            "{}",
            row.line
        );
        assert!(
            row.line
                .contains("passed by [sandbox] pass_env: GITHUB_TOKEN"),
            "{}",
            row.line
        );
    }

    fn lines(checks: &[Check]) -> String {
        checks
            .iter()
            .map(|c| {
                let tag = match c.status {
                    Status::Ok => "ok",
                    Status::Warn => "warn",
                    Status::Fail => "FAIL",
                };
                format!("{tag} {}\n", c.line)
            })
            .collect()
    }

    fn rules_rows(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), text).unwrap();
        let cfg = crate::config::Config::load(dir.path()).unwrap();
        let loaded = crate::agent::rules_load::load_rules_with(&cfg, None, None, None);
        lines(&rules_check(
            loaded.map(|(_, w)| w),
            &cfg,
            hotl_tools::rules::PermissionMode::Ask,
        ))
    }

    #[test]
    fn the_allow_rules_row_names_the_mode() {
        use hotl_tools::rules::PermissionMode::*;
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::Config::load(dir.path()).unwrap();
        for (mode, want) in [
            (
                Ask,
                "ok allow rules: none (ask mode: every gated tool call asks)",
            ),
            (Bypass, "ok allow rules: none (bypass: nothing asks)"),
            (
                DontAsk,
                "ok allow rules: none (dontask: every gated tool call is refused)",
            ),
        ] {
            let report = lines(&rules_check(Ok(Vec::new()), &cfg, mode));
            assert_eq!(report, format!("{want}\n"), "{mode:?}");
        }
    }

    #[test]
    fn rules_check_fails_when_deny_does_not_parse() {
        let report = rules_rows(
            "[[allow]]\ntool = \"bash\"\nprefix = \"cargo \"\n\n[[deny]]\ntool = \"read\"\npath_prefix = 5\n",
        );
        assert!(
            report.starts_with(
                "FAIL rules: config.toml [[deny]] could not be read, so hotl did not start: "
            ),
            "{report}"
        );
        assert_eq!(report.matches("FAIL ").count(), 1, "{report}");
        assert!(!report.contains("ok allow rules"), "{report}");
    }

    #[test]
    fn rules_check_fails_when_a_deny_entry_matches_nothing() {
        let report = rules_rows("[[deny]]\ntool = \"bash\"\nprefx = \"curl \"\n");
        assert_eq!(
            report,
            "FAIL rules: config.toml [[deny]] could not be read, so hotl did not start: the rule \
             for `bash` has unknown key `prefx`; valid keys are tool, prefix, path_prefix, field, \
             args_must_not_contain. A deny rule that is not loaded blocks nothing.\n"
        );
    }

    #[test]
    fn rules_check_warns_once_when_allow_does_not_parse() {
        let report = rules_rows(
            "[[allow]]\ntool = \"bash\"\nprefix = 5\n\n[[deny]]\ntool = \"read\"\npath_prefix = \"/x\"\n",
        );
        assert!(!report.contains("FAIL"), "{report}");
        assert_eq!(
            report
                .matches("warn rules: config.toml [[allow]] ignored: ")
                .count(),
            1,
            "{report}"
        );
        assert!(
            report.contains(" — no allow rule is in force; [[deny]] rules still apply"),
            "{report}"
        );
    }

    #[test]
    fn doctor_says_bash_deny_rules_stop_a_spelling_not_a_program() {
        let report = rules_rows("[[deny]]\ntool = \"bash\"\nprefix = \"curl \"\n");
        assert!(
            report.contains(
                "warn rules: [[deny]] bash rules stop the plain spelling of a command. A script \
                 file, an interpreter one-liner (python -c, awk) or a copied binary gets past \
                 them. The kernel sandbox and [network] limits are the boundary.\n"
            ),
            "{report}"
        );
        let report = rules_rows("[[deny]]\ntool = \"read\"\npath_prefix = \"/x\"\n");
        assert!(!report.contains("[[deny]] bash rules"), "{report}");
    }

    #[test]
    fn rules_check_is_ok_for_rules_that_load() {
        let report = rules_rows("[[allow]]\ntool = \"bash\"\nprefix = \"cargo \"\n");
        assert!(
            report.starts_with("ok allow rules: [[allow]]/[[deny]] in config.toml loaded"),
            "{report}"
        );
    }

    #[test]
    fn skills_check_warns_on_collisions_unreachable_skills_and_an_over_budget_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        let skill = |root: &str, name: &str, extra: &str| {
            let d = cwd.join(root).join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: d\n{extra}---\nbody\n"),
            )
            .unwrap();
        };
        skill(".agents/skills", "deploy", "");
        skill(".claude/skills", "deploy", "");
        skill(
            ".agents/skills",
            "ghost",
            "user-invocable: false\ndisable-model-invocation: true\n",
        );
        skill(".agents/skills", "broken", "paths: [\"src/[**\"]\n");
        for i in 0..20 {
            skill(".agents/skills", &format!("filler-{i:02}"), "");
        }
        std::fs::write(
            dir.path().join("config.toml"),
            "[skills]\nclaude = false\nagents = false\ncatalog_tokens = 100\n",
        )
        .unwrap();
        let out = lines(&skills_check(dir.path(), &cwd));
        assert!(out.contains("warn skills: skill `project:deploy`"), "{out}");
        assert!(
            out.contains("warn skills: skill `ghost`") && out.contains("nothing can reach it"),
            "{out}"
        );
        assert!(
            out.contains("warn skills: skill `broken`: bad `paths:` glob"),
            "{out}"
        );
        assert!(
            out.contains("warn skills: the roster was over its budget — project:"),
            "{out}"
        );
        assert!(
            out.contains("ok skills: 23 discovered from 3 roots"),
            "{out}"
        );

        // Nothing configured, nothing found: one ok line.
        let empty = tempfile::tempdir().unwrap();
        std::fs::write(
            empty.path().join("config.toml"),
            "[skills]\nclaude = false\nagents = false\nproject = false\n",
        )
        .unwrap();
        assert_eq!(
            lines(&skills_check(empty.path(), empty.path())),
            "ok skills: none discovered\n"
        );
    }

    #[test]
    fn mcp_check_counts_states_and_flags_unreadable_binaries() {
        let dir = tempfile::tempdir().unwrap();
        assert!(lines(&mcp_check(
            dir.path(),
            &crate::config::Config::load(dir.path()).unwrap_or_default()
        ))
        .contains("ok mcp: no servers configured"));

        let bin = dir.path().join("server-bin");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[[mcp]]\nname = \"docs\"\ncommand = {}\n\n\
                 [[mcp]]\nname = \"broken\"\ncommand = \"/definitely/not/here\"\n",
                crate::config::toml_path(&bin)
            ),
        )
        .unwrap();
        let out = lines(&mcp_check(
            dir.path(),
            &crate::config::Config::load(dir.path()).unwrap_or_default(),
        ));
        assert!(out.contains("2 server(s) configured"), "{out}");
        assert!(out.contains("0 trusted, 1 screen on first use"), "{out}");
        assert!(
            out.contains("warn mcp: `broken`'s binary cannot be read"),
            "{out}"
        );
    }

    #[test]
    fn mcp_check_warns_about_an_unset_bearer_env() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[[mcp]]\nname = \"gh\"\nurl = \"https://api.githubcopilot.com/mcp/\"\n\
             bearer_token_env = \"HOTL_TEST_UNSET_TOKEN_0063\"\n",
        )
        .unwrap();
        let out = lines(&mcp_check(
            dir.path(),
            &crate::config::Config::load(dir.path()).unwrap_or_default(),
        ));
        assert!(out.contains("1 server(s) configured"), "{out}");
        assert!(out.contains("1 over HTTP"), "{out}");
        assert!(
            out.contains("warn mcp: `gh` reads its token from `$HOTL_TEST_UNSET_TOKEN_0063`"),
            "{out}"
        );
    }

    /// `build_registry` loads the trust store with `load`, which drops parse
    /// warnings. Doctor is where they surface.
    #[test]
    fn mcp_check_surfaces_a_corrupt_trust_file_and_stale_grants() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("trust.toml"), b"not = valid toml [").unwrap();
        let out = lines(&mcp_check(
            dir.path(),
            &crate::config::Config::load(dir.path()).unwrap_or_default(),
        ));
        assert!(
            out.contains("warn mcp:") && out.contains("trust.toml"),
            "{out}"
        );

        std::fs::write(dir.path().join("trust.toml"), b"ghost = \"fp2:abc\"\n").unwrap();
        let out = lines(&mcp_check(
            dir.path(),
            &crate::config::Config::load(dir.path()).unwrap_or_default(),
        ));
        assert!(out.contains("hotl mcp untrust ghost"), "{out}");
    }

    #[test]
    fn doctor_reports_the_runtime_and_where_it_came_from() {
        struct Vars(Option<&'static str>);
        impl SecretStore for Vars {
            fn get(&self, name: &str) -> Option<String> {
                (name == "HOTL_CONCURRENCY_WORKER_THREADS")
                    .then_some(self.0)
                    .flatten()
                    .map(str::to_string)
            }
        }
        let cfg = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), text).unwrap();
            crate::config::Config::load(dir.path()).unwrap()
        };
        let line = |env: Option<&'static str>, text: &str| {
            let row = runtime_check(&Vars(env), &cfg(text));
            assert_eq!(row.status, Status::Ok);
            row.line
        };
        assert_eq!(
            line(None, ""),
            "runtime: console on the main thread, engine on 3 worker threads (from the default)"
        );
        assert_eq!(
            line(None, "[concurrency]\nworker_threads = 2\n"),
            "runtime: console on the main thread, engine on 2 worker threads (from config.toml)"
        );
        assert_eq!(
            line(Some("4"), "[concurrency]\nworker_threads = 2\n"),
            "runtime: console on the main thread, engine on 4 worker threads \
             (from HOTL_CONCURRENCY_WORKER_THREADS)"
        );
        assert_eq!(
            line(None, "[concurrency]\nworker_threads = 0\n"),
            "runtime: everything on one thread (from config.toml)"
        );
        assert_eq!(
            line(Some("0"), ""),
            "runtime: everything on one thread (from HOTL_CONCURRENCY_WORKER_THREADS)"
        );
        assert_eq!(
            line(None, "[concurrency]\nworker_threads = 1\n"),
            "runtime: console on the main thread, engine on 1 worker thread (from config.toml)"
        );
        let ignored = runtime_check(
            &Vars(Some("O")),
            &cfg("[concurrency]\nworker_threads = 2\n"),
        );
        assert_eq!(ignored.status, Status::Warn);
        assert_eq!(
            ignored.line,
            "runtime: console on the main thread, engine on 2 worker threads (from config.toml); \
             HOTL_CONCURRENCY_WORKER_THREADS=`O` is not a number — ignored"
        );
    }

    #[test]
    fn doctor_names_the_debug_log_path() {
        let data = Path::new("/data/hotl");
        let off = crate::config::Config::default();
        let row = debug_log_check(None, &off, data);
        assert_eq!(row.status, Status::Ok);
        assert_eq!(row.line, "debug log: off");
        let row = debug_log_check(Some("1"), &off, data);
        assert_eq!(
            row.line,
            format!(
                "debug log: on \u{2192} {}",
                data.join("logs").join("hotl-<time>-<pid>.jsonl").display()
            )
        );
        let row = debug_log_check(Some("/tmp/shared.jsonl"), &off, data);
        assert_eq!(row.line, "debug log: on \u{2192} /tmp/shared.jsonl");
    }

    #[test]
    fn key_source_line_names_active_source() {
        assert_eq!(source_kind(AuthMode::ApiKey, true), "helper");
        assert_eq!(source_kind(AuthMode::ApiKey, false), "static env key");
    }

    /// A user in subscription mode must not be told a credential is in play.
    #[test]
    fn subscription_source_line_says_no_credential_is_held() {
        let line = source_kind(AuthMode::Subscription, false);
        assert!(line.contains("subscription"), "{line}");
        assert!(!line.contains("key"), "{line}");
    }

    #[test]
    fn gateway_probe_line_formats() {
        assert_eq!(
            probe_line("http://localhost:8080/v1", Ok(200), AuthMode::ApiKey),
            "gateway: http://localhost:8080/v1/models reachable (HTTP 200, key accepted)"
        );
        assert_eq!(
            probe_line("http://localhost:8080/v1", Ok(401), AuthMode::ApiKey),
            "gateway: http://localhost:8080/v1/models reachable but rejected the key (HTTP 401) — check the key source"
        );
        assert!(probe_line(
            "http://x/v1",
            Err("connection refused".into()),
            AuthMode::ApiKey
        )
        .contains("connection refused"));
    }

    /// The probe must resolve a bare-origin base the same way the provider
    /// does, or doctor reports a working endpoint as unreachable.
    #[test]
    fn probe_normalizes_a_bare_origin_base() {
        assert_eq!(
            probe_line("http://127.0.0.1:3456", Ok(200), AuthMode::Subscription),
            "gateway: http://127.0.0.1:3456/v1/models reachable (HTTP 200)"
        );
    }

    /// "check the key source" is actively wrong guidance when hotl holds no
    /// key — the endpoint is what failed to authenticate, not hotl.
    #[test]
    fn subscription_probe_401_does_not_blame_the_key_source() {
        let line = probe_line("http://127.0.0.1:3456/v1", Ok(401), AuthMode::Subscription);
        assert!(!line.contains("key source"), "{line}");
        assert!(line.contains("endpoint"), "{line}");
    }

    #[cfg(unix)]
    #[test]
    fn doctor_runs_the_key_helper_once() {
        struct Secrets;
        impl SecretStore for Secrets {
            fn get(&self, _: &str) -> Option<String> {
                None
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[provider]\napi_key_helper = \"echo run >> '{}'; echo k\"\nbase_url = \"http://127.0.0.1:9\"\n",
                runs.display()
            ),
        )
        .unwrap();
        let cfg = crate::config::Config::load(dir.path()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (helper, gateway) = key_checks(&rt, &cfg, &Secrets);
        assert_eq!(helper.status, Status::Ok, "{}", helper.line);
        assert!(gateway.line.starts_with("gateway: "), "{}", gateway.line);
        let text = std::fs::read_to_string(&runs).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    #[test]
    fn subscription_probe_200_does_not_claim_a_key_was_accepted() {
        let line = probe_line("http://127.0.0.1:3456/v1", Ok(200), AuthMode::Subscription);
        assert!(!line.contains("key accepted"), "{line}");
        assert!(line.contains("reachable"), "{line}");
    }
}

/// One `warn` per experimental, beta or deprecated switch that is on, else
/// one `ok` line (0076 D8): the full table is `hotl features`.
fn features_check(config_dir: &Path) -> Vec<Check> {
    let raw = std::fs::read_to_string(config_dir.join("config.toml")).unwrap_or_default();
    let table: toml::Table = raw.parse().unwrap_or_default();
    feature_lines(
        crate::features::FEATURES,
        |k| std::env::var(k).ok(),
        |key| config_has(&table, key),
    )
}

/// `table.key` present in a parsed config.
fn config_has(table: &toml::Table, key: &str) -> bool {
    let (section, field) = key.split_once('.').unwrap_or(("", key));
    table
        .get(section)
        .and_then(toml::Value::as_table)
        .is_some_and(|t| t.contains_key(field))
}

fn feature_lines(
    features: &[crate::features::Feature],
    env_get: impl Fn(&str) -> Option<String>,
    config_has: impl Fn(&str) -> bool,
) -> Vec<Check> {
    use crate::features::Stage;
    let on = crate::features::set_switches(features, env_get, config_has);
    if on.is_empty() {
        return vec![ok(format!(
            "features: no experimental or deprecated switches set ({} registered; \
             `hotl features` lists them)",
            features.len()
        ))];
    }
    on.into_iter()
        .map(|(f, set)| match (f.stage, f.replacement) {
            (Stage::Deprecated, Some(r)) => warn(format!("feature: {set} is deprecated — use {r}")),
            (stage, _) => warn(format!(
                "feature: {set} is {} (since {}) — {}",
                stage.as_str(),
                f.since,
                f.doc
            )),
        })
        .collect()
}

#[cfg(test)]
mod feature_check_tests {
    use super::*;

    fn lines(env: &[(&str, &str)], config: &[&str]) -> Vec<(bool, String)> {
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        feature_lines(
            crate::features::FEATURES,
            |k| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()),
            |c| config.contains(&c),
        )
        .into_iter()
        .map(|c| (matches!(c.status, Status::Warn), c.line))
        .collect()
    }

    #[test]
    fn features_check_warns_only_for_set_non_stable_switches() {
        let out = lines(
            &[
                ("HOTL_MACOS_AUTOMATION", "allow"),
                ("HOTL_MODEL", "claude-opus-5"),
            ],
            &["agents.max_depth"],
        );
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out.iter().all(|(warned, _)| *warned));
        assert!(
            out[0]
                .1
                .contains("HOTL_MACOS_AUTOMATION=allow is experimental (since 0.5.2)"),
            "{}",
            out[0].1
        );
        assert!(
            out[1].1.contains("[agents.max_depth] is experimental"),
            "{}",
            out[1].1
        );
    }

    #[test]
    fn features_check_is_one_ok_line_when_nothing_is_set() {
        let out = lines(&[("HOTL_MODEL", "m")], &[]);
        assert_eq!(out.len(), 1);
        assert!(!out[0].0);
        assert!(
            out[0]
                .1
                .starts_with("features: no experimental or deprecated switches set"),
            "{}",
            out[0].1
        );
    }

    #[test]
    fn a_deprecated_switch_names_its_replacement() {
        let out = lines(&[("HOTL_OPENAI_BASE_URL", "http://x")], &[]);
        assert_eq!(
            out[0].1,
            "feature: HOTL_OPENAI_BASE_URL=http://x is deprecated — use HOTL_PROVIDER_BASE_URL"
        );
    }

    #[test]
    fn config_has_reads_a_dotted_key() {
        let t: toml::Table = "[agents]\nmax_depth = 2\n".parse().unwrap();
        assert!(config_has(&t, "agents.max_depth"));
        assert!(!config_has(&t, "agents.max_children"));
        assert!(!config_has(&t, "provider.cache_warming"));
    }
}
