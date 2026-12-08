//! The kernel sandbox floor for `bash` (SECURITY.md layer 3).
//!
//! Write-confinement: the command (and its whole process tree) writes only
//! under the working directory, the temp dir, and /dev.
//!
//! Read-confinement is narrower and newer (plan 0022). Reads are open
//! *except* for two carves: hotl's own config and data dirs (the session
//! token there drives the session socket, which is the permission gate) and
//! the credential class — `~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.azure`
//! and the credential dotfiles. The first is never liftable; the second is
//! lifted per-entry by `[sandbox].readable` and per-command by the ask.
//! Everything else — including secrets *inside* the working tree — is still
//! readable, and `[network].egress` is still open by default, so this is not
//! exfiltration-proofing. See `docs/SECURITY.md`.
//!
//! `[network].egress` in config.toml opts into egress confinement (see
//! `net.rs`), which this module enforces at the kernel when asked to.
//!
//! - macOS: Seatbelt via `sandbox-exec` (deprecated by Apple, still the
//!   mechanism its own tooling uses; profile passed inline with parameters).
//! - Linux: Landlock (kernel ≥ 5.13), applied in `pre_exec` after fork.
//! - Anywhere else, or kernels without Landlock: **fail-closed degradation**
//!   to the M0 posture — the command still runs only behind the y/n gate, and
//!   the ask is loudly marked UNSANDBOXED.

use std::path::PathBuf;

use crate::net::EgressState;
use hotl_platform::{KnownPaths as _, ProcessControl as _};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxStatus {
    /// Confinement active; the str names the mechanism.
    Enforced(&'static str),
    /// No floor on this host; reason attached. The y/n gate is the only guard.
    Unavailable(String),
    Disabled,
    ContainerSandbox,
}

pub const CONTAINER_SANDBOX_VALUE: &str = "container-sandbox";

static CONTAINER_SANDBOX: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub fn decide_container(on: bool) -> bool {
    *CONTAINER_SANDBOX.get_or_init(|| on)
}

pub fn container_sandbox() -> bool {
    CONTAINER_SANDBOX.get().copied().unwrap_or(false)
}

static DISABLED_BY_CONFIG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub fn decide_disabled(off: bool) -> bool {
    *DISABLED_BY_CONFIG.get_or_init(|| off)
}

pub fn disabled_by_config() -> bool {
    DISABLED_BY_CONFIG.get().copied().unwrap_or(false)
}

const CONTAINER_MARKER_FILES: &[&str] = &["/.dockerenv", "/run/.containerenv"];
const CONTAINER_CGROUP_WORDS: &[&str] = &["docker", "kubepods", "containerd", "lxc", "podman"];
const CONTAINER_DAEMON_SOCKETS: &[&str] = &[
    "/var/run/docker.sock",
    "/run/docker.sock",
    "/run/podman/podman.sock",
    "/run/containerd/containerd.sock",
    "/run/crio/crio.sock",
];

pub fn container_signs(exists: impl Fn(&std::path::Path) -> bool, cgroup: &str) -> bool {
    CONTAINER_MARKER_FILES
        .iter()
        .any(|p| exists(std::path::Path::new(p)))
        || CONTAINER_CGROUP_WORDS.iter().any(|w| cgroup.contains(w))
}

pub fn container_daemon_socket(exists: impl Fn(&std::path::Path) -> bool) -> Option<&'static str> {
    CONTAINER_DAEMON_SOCKETS
        .iter()
        .copied()
        .find(|p| exists(std::path::Path::new(p)))
}

const HOME_DAEMON_SOCKETS: &[&str] = &[
    ".docker/desktop/docker.sock",
    ".docker/run/docker.sock",
    ".rd/docker.sock",
    ".colima/default/docker.sock",
    ".config/colima/default/docker.sock",
    ".lima/docker/sock/docker.sock",
    ".local/share/containers/podman/machine/podman.sock",
];

pub fn daemon_socket_paths(
    xdg_runtime_dir: Option<&str>,
    docker_host: Option<&str>,
    container_host: Option<&str>,
    home: Option<&std::path::Path>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = CONTAINER_DAEMON_SOCKETS.iter().map(PathBuf::from).collect();
    if let Some(dir) = xdg_runtime_dir.filter(|d| !d.is_empty()) {
        let dir = std::path::Path::new(dir);
        out.push(dir.join("podman/podman.sock"));
        out.push(dir.join("docker.sock"));
    }
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        out.extend(HOME_DAEMON_SOCKETS.iter().map(|p| home.join(p)));
    }
    for host in [docker_host, container_host].into_iter().flatten() {
        if let Some(path) = host.strip_prefix("unix://").filter(|p| !p.is_empty()) {
            out.push(PathBuf::from(path));
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

fn exposed_socket(
    unix: UnixSockets,
    sockets: &[PathBuf],
    can_open: impl Fn(&std::path::Path) -> bool,
) -> Option<PathBuf> {
    if unix != UnixSockets::DenyDaemons {
        return None;
    }
    sockets.iter().find(|p| can_open(p)).cloned()
}

pub fn daemon_socket_exposed(can_open: impl Fn(&std::path::Path) -> bool) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
    let docker_host = std::env::var("DOCKER_HOST").ok();
    let container_host = std::env::var("CONTAINER_HOST").ok();
    let home = hotl_platform::KNOWN_PATHS.home();
    exposed_socket(
        unix_socket_policy(),
        &daemon_socket_paths(
            xdg.as_deref(),
            docker_host.as_deref(),
            container_host.as_deref(),
            home.as_deref(),
        ),
        can_open,
    )
}

pub fn can_open_for_writing(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

pub fn reachable_daemon_socket() -> Option<&'static std::path::Path> {
    static SOCKET: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    SOCKET
        .get_or_init(|| daemon_socket_exposed(can_open_for_writing))
        .as_deref()
}

/// Whether the container/orchestrator daemon socket class is reachable from a
/// confined command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixSockets {
    /// Deny the container/orchestrator daemon socket class (default).
    DenyDaemons,
    /// Everything allowed — `HOTL_UNIX_SOCKETS=open`. Labeled in every ask.
    Open,
}

/// Whether a confined command may drive other applications through Apple
/// Events / LaunchServices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Automation {
    Deny,
    Allow,
}

fn unix_socket_policy() -> UnixSockets {
    crate::posture::posture().unix_sockets
}

fn automation_policy() -> Automation {
    crate::posture::posture().automation
}

/// Whether the credential tier of the read-carve is still denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reads {
    /// The default: `~/.ssh` and the credential class are unreadable.
    Carved,
    /// An operator lifted the whole credential tier via `[sandbox].readable`.
    Open,
}

impl SandboxStatus {
    pub fn label(&self) -> String {
        match self {
            SandboxStatus::Enforced(m) => label_with(
                m,
                unix_socket_policy(),
                reachable_daemon_socket().is_some(),
                automation_policy(),
                read_posture(),
            ),
            SandboxStatus::Unavailable(_) => "UNSANDBOXED".to_string(),
            SandboxStatus::Disabled => disabled_label(disabled_by_config()).to_string(),
            SandboxStatus::ContainerSandbox => CONTAINER_SANDBOX_VALUE.to_string(),
        }
    }
}

fn disabled_label(by_config: bool) -> &'static str {
    if by_config {
        "UNSANDBOXED(by [behavior] sandbox = false)"
    } else {
        "UNSANDBOXED(by HOTL_SANDBOX=off)"
    }
}

pub fn ask_note(status: &SandboxStatus, net: Option<&str>) -> String {
    note_from(
        status,
        &status.label(),
        net,
        NoteFacts::with(
            extra_writable(),
            extra_writable_files(),
            crate::posture::posture().scrub_strict,
        ),
    )
}

#[derive(Debug, Clone, Copy)]
struct NoteFacts {
    extra_writable: usize,
    secrets_hidden: bool,
}

impl NoteFacts {
    fn with(dirs: &[PathBuf], files: &[PathBuf], secrets_hidden: bool) -> Self {
        NoteFacts {
            extra_writable: dirs.len() + files.len(),
            secrets_hidden,
        }
    }
}

fn note_from(status: &SandboxStatus, label: &str, net: Option<&str>, facts: NoteFacts) -> String {
    let anything = "this command can change anything you can";
    let mut out = match status {
        SandboxStatus::Enforced(_) => match facts.extra_writable {
            0 => "sandbox on: writes limited to this folder and the temp folder".to_string(),
            n => format!(
                "sandbox on: writes limited to this folder, the temp folder and {n} more from [sandbox].writable"
            ),
        },
        SandboxStatus::Unavailable(_) => format!("NO SANDBOX on this machine: {anything}"),
        SandboxStatus::Disabled => {
            let why = label
                .strip_prefix("UNSANDBOXED(by ")
                .and_then(|r| r.strip_suffix(')'))
                .unwrap_or("HOTL_SANDBOX=off");
            format!("NO SANDBOX ({why}): {anything}")
        }
        SandboxStatus::ContainerSandbox => "no hotl sandbox: the container is the limit".into(),
    };
    if matches!(status, SandboxStatus::Enforced(_)) {
        for part in label.split_whitespace().skip(1) {
            out.push_str(" · ");
            out.push_str(match part {
                "reads:open" => "credential files readable",
                other => other,
            });
        }
    }
    out.push_str(if facts.secrets_hidden {
        " · secret-looking variables hidden"
    } else {
        " · secret-looking variables passed (HOTL_SCRUB_ENV_STRICT=0)"
    });
    if let Some(net) = net {
        out.push_str(" · ");
        if net == "net:off" {
            out.push_str("network off");
        } else if let Some(n) = net
            .strip_prefix("net:allow(")
            .and_then(|r| r.strip_suffix(')'))
        {
            out.push_str(&format!("network: {n} hosts allowed"));
        } else if let Some(why) = net
            .strip_prefix("NET:UNENFORCED(")
            .and_then(|r| r.strip_suffix(')'))
        {
            out.push_str(&format!("NETWORK LIMIT NOT ENFORCED ({why})"));
        } else {
            out.push_str(net);
        }
    }
    out
}

/// A carve was installed (Tier A is present) but its credential tier is
/// empty — the only way that happens is an operator lifting it. An
/// un-inited process has *both* tiers empty and gets no marker: silence is
/// the hardened state, and inventing a marker there would put one on every
/// unit test.
fn read_posture() -> Reads {
    // The probe found the carve unenforceable on this host: say so rather
    // than let the ask imply a confinement that is not there. Per decision 5
    // this labels, it does not revoke bash's allow-rules.
    if read_carve_enforced() == Some(false) {
        return Reads::Open;
    }
    let deny = read_deny();
    if !deny.always.is_empty() && deny.secrets.is_empty() {
        Reads::Open
    } else {
        Reads::Carved
    }
}

/// Pure renderer. Silence is the hardened default; a marker appears only
/// where the operator opted *out* of a denial — the same convention
/// `net::label_suffix` uses (no marker under the default Open egress).
fn label_with(
    mechanism: &str,
    unix: UnixSockets,
    daemon_reachable: bool,
    automation: Automation,
    reads: Reads,
) -> String {
    let mut out = format!("sandboxed:{mechanism}");
    if matches!(unix, UnixSockets::Open) {
        out.push_str(" unix:open");
    } else if daemon_reachable {
        out.push_str(" unix:daemon-reachable");
    }
    if matches!(automation, Automation::Allow) {
        out.push_str(" automation:allow");
    }
    if matches!(reads, Reads::Open) {
        out.push_str(" reads:open");
    }
    // Which shell is running the command is part of what a human is approving
    // wherever it is not the obvious one. Silent on Unix.
    if let Ok(spec) = crate::shell::resolve_shell() {
        out.push_str(&spec.label());
    }
    out
}

fn canon(p: PathBuf) -> PathBuf {
    dunce::canonicalize(&p).unwrap_or(p)
}

/// How far the *tool-level* boundary of the mutating file tools (`write`,
/// `edit`) extends. `[sandbox].file_tools` in config.toml selects the mode
/// from the well-known values `"workspace"` (default) and `"writable"`;
/// unknown values fail closed to `Workspace` at parse time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileToolsMode {
    /// `write`/`edit` stay confined to the workspace root (default).
    #[default]
    Workspace,
    /// `write`/`edit` may also write under the `[sandbox].writable` roots.
    Writable,
}

/// The owner-configured widening of the floor — `[sandbox]` in config.toml,
/// resolved and validated by the config layer before it reaches this module
/// (paths are canonical and never hotl's own config or data dir).
#[derive(Debug, Default)]
pub struct SandboxExtras {
    /// Extra write roots appended to the kernel write set for every
    /// sandboxed spawn.
    pub writable: Vec<PathBuf>,
    pub writable_files: Vec<PathBuf>,
    /// Whether the mutating file tools also honor `writable`.
    pub file_tools: FileToolsMode,
    /// Absolute, canonical paths sandboxed children may not read (plan 0022).
    pub read_deny: ReadDeny,
    pub pass_env: Vec<String>,
}

/// The kernel read-carve, in three tiers.
///
/// The split is the whole design: Tier A is what would let a confined child
/// escalate into hotl itself (the session token drives the socket, which is
/// the permission gate), so it is never liftable. Tier B is the credential
/// class — worth denying by default, but an operator with a real need can
/// lift it per-entry with `[sandbox].readable` or per-command at the ask.
/// Tier C is what the owner's own `[[deny]]` rules imply (plan 0025).
#[derive(Debug, Default, Clone)]
pub struct ReadDeny {
    /// hotl's own config and data dirs. Never liftable, by config or grant.
    pub always: Vec<PathBuf>,
    /// The credential class. Already filtered by `[sandbox].readable`; the
    /// per-command grant drops what remains for one spawn.
    pub secrets: Vec<PathBuf>,
    /// Paths denied by a projected `[[deny]]` rule (plan 0025). Unliftable,
    /// because `Rules::evaluate` makes deny unconditional in-process and a
    /// kernel tier that could be lifted while its in-process twin could not is
    /// exactly the drift 0025 exists to remove.
    ///
    /// Deliberately NOT `always`: that field also drives the file-tool refusal
    /// message (`builtins::hotl_own_dir_reason`) and the read-probe canary
    /// location, neither of which should follow a user's rule — the canary case
    /// would have hotl writing files into a directory the owner denied.
    pub rules: Vec<PathBuf>,
    pub lifted: Vec<PathBuf>,
}

impl ReadDeny {
    /// The paths a given spawn must not read. `secret_reads` is the
    /// per-command grant: it drops Tier B and never touches Tier A or C.
    ///
    /// Unix-only, and permanently so rather than pending: the read carve is
    /// not expressible under a `WRITE_RESTRICTED` token, which narrows only
    /// the *write* access check. On Windows this whole lever grants nothing
    /// and denies nothing, and offering a dead affordance is worse than not
    /// offering one — see `docs/SECURITY.md` on `reads:open`.
    #[cfg(unix)]
    pub(crate) fn for_spawn(&self, secret_reads: bool) -> Vec<PathBuf> {
        let mut out = self.always.clone();
        if !secret_reads {
            out.extend(self.secrets.iter().cloned());
        }
        out.extend(self.rules.iter().cloned());
        out
    }

    #[cfg(unix)]
    pub(crate) fn lifted_for_spawn(&self) -> &[PathBuf] {
        &self.lifted
    }

    pub fn is_empty(&self) -> bool {
        self.always.is_empty() && self.secrets.is_empty() && self.rules.is_empty()
    }

    pub fn tier_of(&self, path: &std::path::Path) -> Option<ReadTier> {
        let candidates = read_candidates(path);
        let covers = |dirs: &[PathBuf]| {
            dirs.iter().any(|dir| {
                let resolved = crate::fsguard::resolve_as_far_as_it_exists(dir);
                candidates.iter().any(|c| {
                    crate::fsguard::strip_root(c, dir).is_some()
                        || crate::fsguard::strip_root(c, &resolved).is_some()
                })
            })
        };
        if covers(&self.always) {
            Some(ReadTier::HotlOwn)
        } else if covers(&self.secrets) {
            Some(ReadTier::Credential)
        } else if covers(&self.rules) {
            Some(ReadTier::DenyRule)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadTier {
    HotlOwn,
    Credential,
    DenyRule,
}

pub fn read_candidates(path: &std::path::Path) -> [PathBuf; 2] {
    let absolute = if path.is_absolute() {
        crate::builtins::lexical_normalize(path)
    } else {
        crate::builtins::lexical_normalize(
            &std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(path),
        )
    };
    [
        crate::fsguard::resolve_as_far_as_it_exists(&absolute),
        absolute,
    ]
}

/// The `$HOME`-relative credential paths the read-carve denies, absolutized
/// against `home`. Shares `CREDENTIAL_DIRS`/`CREDENTIAL_FILES` with the
/// execute-later *write* classification so the read set and the write set
/// cannot drift. Non-existent entries are kept — the kernel layers treat a
/// missing path as a no-op, and dropping them here would silently un-deny a
/// directory created later in the session.
pub fn credential_read_paths(home: &std::path::Path) -> Vec<PathBuf> {
    crate::CREDENTIAL_DIRS
        .iter()
        .map(|d| home.join(d.trim_end_matches('/')))
        .chain(crate::CREDENTIAL_FILES.iter().map(|f| home.join(f)))
        .chain(crate::CREDENTIAL_HOME_FILES.iter().map(|f| home.join(f)))
        .collect()
}

static EXTRAS: std::sync::OnceLock<SandboxExtras> = std::sync::OnceLock::new();

pub use hotl_types::permission::secret_read_grant_applies;

/// Install the configured extras, process-wide and set-once (the `net::init`
/// convention — nothing downstream can widen or replace the set afterwards).
///
/// INVARIANT: must run before the first `probe()` call. The probe picks its
/// outside-the-floor target from `write_roots()`, and its memoized verdict
/// must describe the floor the children actually get. An un-inited process
/// falls back to the empty set — narrower than configured, never wider.
pub fn init_extras(extras: SandboxExtras) {
    let _ = EXTRAS.set(extras);
}

pub(crate) fn extra_writable() -> &'static [PathBuf] {
    EXTRAS.get().map(|e| e.writable.as_slice()).unwrap_or(&[])
}

pub(crate) fn extra_writable_files() -> &'static [PathBuf] {
    EXTRAS
        .get()
        .map(|e| e.writable_files.as_slice())
        .unwrap_or(&[])
}

pub(crate) fn file_tools_mode() -> FileToolsMode {
    EXTRAS.get().map(|e| e.file_tools).unwrap_or_default()
}

/// The resolved read-carve. An un-inited process gets the **empty** set —
/// narrower than configured, never wider, matching the `init_extras`
/// invariant above. `read_deny_static` exists so callers can hold a
/// `&'static` without cloning on every spawn.
pub fn read_deny() -> &'static ReadDeny {
    static EMPTY: ReadDeny = ReadDeny {
        always: Vec::new(),
        secrets: Vec::new(),
        rules: Vec::new(),
        lifted: Vec::new(),
    };
    EXTRAS.get().map(|e| &e.read_deny).unwrap_or(&EMPTY)
}

tokio::task_local! {
    /// Per-command lift of the Tier B read-deny, scoped by `turn.rs` around
    /// the single `Tool::run` future so it can only ever cover one call
    /// (plan 0022, decision 3). Deliberately out of band: the model writes
    /// the tool input, so a grant that lived there would be self-granted.
    pub static SECRET_READS: bool;
}

/// Whether the current task carries the per-command secret-read grant.
/// Absent scope (every path but an approved bash call) means no grant.
///
/// Unix-only for the same reason as [`ReadDeny::for_spawn`].
#[cfg(unix)]
pub(crate) fn secret_reads_granted() -> bool {
    SECRET_READS.try_with(|g| *g).unwrap_or(false)
}

/// The deny set for the spawn happening right now.
#[cfg(unix)]
pub(crate) fn spawn_read_deny() -> Vec<PathBuf> {
    read_deny().for_spawn(secret_reads_granted())
}

/// The complete kernel write set — the single source of truth, consumed by
/// the Seatbelt profile, the Landlock ruleset, and `probe_dir` alike, so the
/// enforcement and its confinement proof can never disagree.
pub(crate) fn write_roots() -> Vec<PathBuf> {
    write_roots_with(extra_writable(), extra_writable_files())
}

/// Public so the config layer can validate a read-deny entry against the
/// write grants: Landlock resolves against the *closest* matching rule, so a
/// `from_all` write grant on an ancestor re-opens the read it is meant to
/// deny (plan 0022, watch-out 7).
pub fn write_roots_with(extra: &[PathBuf], files: &[PathBuf]) -> Vec<PathBuf> {
    let cwd = canon(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    if cfg!(windows) {
        // A different set, not a translation: `/private/tmp` and `/dev` do not
        // exist, and the shared `%TEMP%` is narrowed to a session directory
        // rather than adopted wholesale. See `winfloor::write_roots`.
        let mut roots = crate::winfloor::write_roots(cwd, extra);
        roots.extend(files.iter().cloned());
        return roots;
    }
    let mut roots = vec![
        cwd,
        canon(std::env::temp_dir()),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/dev"),
    ];
    roots.extend(extra.iter().cloned());
    roots.extend(files.iter().cloned());
    roots
}

/// Hard ceiling on the smoke test. A wedged `sandbox-exec` must never wedge
/// startup; on expiry the child is killed and the verdict is Unavailable
/// (fail-closed).
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Probe what this host can enforce.
///
/// INVARIANT: `Enforced(m)` is returned only after a child spawned under `m`
/// *failed* to create a file outside the confinement on this host — the
/// mechanism's presence on disk is never sufficient (D-9). Enforced by
/// `tests/sandbox_probe.rs::probe_refuses_a_mechanism_that_does_not_confine`.
///
/// Memoized: exactly one smoke-test spawn per process. `builtins.rs`,
/// `doctor.rs`, `shell_hooks.rs` and `agent.rs` all call this directly.
pub fn probe() -> SandboxStatus {
    static STATUS: std::sync::OnceLock<SandboxStatus> = std::sync::OnceLock::new();
    status_with(container_sandbox(), disabled_by_config(), || {
        STATUS.get_or_init(probe_and_log).clone()
    })
}

fn probe_and_log() -> SandboxStatus {
    let clock = hotl_types::debug_log::clock();
    let status = probe_uncached();
    hotl_types::debug_log::waited(
        "sandbox.probe",
        clock,
        matches!(status, SandboxStatus::Enforced(_)),
        || format!("{status:?}"),
    );
    status
}

fn status_with(
    container: bool,
    disabled_by_config: bool,
    probed: impl FnOnce() -> SandboxStatus,
) -> SandboxStatus {
    if container {
        SandboxStatus::ContainerSandbox
    } else if disabled_by_config {
        SandboxStatus::Disabled
    } else {
        probed()
    }
}

fn probe_uncached() -> SandboxStatus {
    if crate::posture::posture().sandbox_off() {
        return SandboxStatus::Disabled;
    }
    let mechanism = match mechanism_available() {
        Ok(m) => m,
        Err(reason) => return SandboxStatus::Unavailable(reason),
    };
    match verify_confinement_with(mechanism, |script| {
        build_command(
            script,
            &SandboxStatus::Enforced(mechanism),
            &EgressState::Open,
        )
    }) {
        Ok(()) => SandboxStatus::Enforced(mechanism),
        Err(reason) => SandboxStatus::Unavailable(reason),
    }
}

/// Is the mechanism *present*? (The old `probe` stopped here — that is D-9.)
fn mechanism_available() -> Result<&'static str, String> {
    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/usr/bin/sandbox-exec").exists() {
            return Ok("seatbelt");
        }
        return Err("sandbox-exec not found".into());
    }
    #[cfg(target_os = "linux")]
    {
        return linux_mechanism();
    }
    #[cfg(windows)]
    {
        return crate::winfloor::mechanism_available();
    }
    #[allow(unreachable_code)]
    Err("no sandbox mechanism for this OS".into())
}

/// The highest Landlock ABI this kernel actually honors. `HardRequirement`
/// makes an unsupported level an error rather than a silent downgrade, so the
/// first level that builds is the truth. `None` = no Landlock at all.
///
/// (`landlock`'s own current-ABI query is private in 0.4.5 — the ladder is the
/// supported public route. The list is bounded by the ABI levels that crate
/// version knows about; a newer kernel simply reports the highest it names.)
#[cfg(target_os = "linux")]
fn landlock_abi() -> Option<landlock::ABI> {
    use landlock::{Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, ABI};
    static ABI_LEVEL: std::sync::OnceLock<Option<ABI>> = std::sync::OnceLock::new();
    *ABI_LEVEL.get_or_init(|| {
        for abi in [
            ABI::V7,
            ABI::V6,
            ABI::V5,
            ABI::V4,
            ABI::V3,
            ABI::V2,
            ABI::V1,
        ] {
            let ok = Ruleset::default()
                .set_compatibility(CompatLevel::HardRequirement)
                .handle_access(AccessFs::from_all(abi))
                .and_then(|r| r.create());
            if ok.is_ok() {
                return Some(abi);
            }
        }
        None
    })
}

/// Which Landlock posture this kernel earns. ABI v3 (Linux 6.2) is the first
/// level carrying the truncate right; below it the floor is genuinely partial
/// and is never certified silently.
#[cfg(target_os = "linux")]
fn linux_mechanism() -> Result<&'static str, String> {
    let Some(abi) = landlock_abi() else {
        return Err("landlock unavailable: kernel has no Landlock support".into());
    };
    if (abi as i32) >= 3 {
        return Ok("landlock");
    }
    if crate::posture::posture().best_effort() {
        return Ok("landlock(partial)");
    }
    Err(format!(
        "landlock ABI v{} (kernel < 6.2): the truncate right does not exist here, so a \
         `truncate(2)` by path outside the workspace is unconfined. Set \
         HOTL_SANDBOX=best-effort to accept the partial floor (every ask is labeled \
         `sandboxed:landlock(partial)`), or upgrade the kernel.",
        abi as i32
    ))
}

/// A directory we can really write to that is **outside** everything the
/// *write* floor re-allows (`write_roots()`: cwd, `TMPDIR`, `/private/tmp`, `/dev`,
/// and any configured `[sandbox].writable` entry). Returning it is a
/// positive control: the parent creates and deletes a file here first, so a
/// later "the file does not exist" assertion cannot pass merely because the
/// path was unwritable anyway (the vacuous-negative trap).
pub fn probe_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("HOTL_SANDBOX_PROBE_DIR") {
        return writable(&canon(PathBuf::from(dir)));
    }
    // `/var/tmp` does not exist on Windows; the home directory is the portable
    // candidate, and `%PUBLIC%` is the Windows-only second chance.
    let mut candidates: Vec<PathBuf> = if cfg!(windows) {
        Vec::new()
    } else {
        vec![PathBuf::from("/var/tmp")]
    };
    if let Some(home) = hotl_platform::KNOWN_PATHS.home() {
        candidates.push(home);
    }
    if let Some(public) = std::env::var_os("PUBLIC") {
        candidates.push(PathBuf::from(public));
    }
    probe_dir_from(&write_roots(), candidates)
}

/// The pure search: first candidate that is outside every `allowed` root and
/// really writable. `allowed` must be canonical; candidates are canonicalized
/// here.
fn probe_dir_from(allowed: &[PathBuf], candidates: Vec<PathBuf>) -> Result<PathBuf, String> {
    let mut last = "no candidate directory outside the confinement".to_string();
    for cand in candidates {
        let cand = canon(cand);
        if allowed.iter().any(|a| cand.starts_with(a)) {
            continue; // inside the write set — proves nothing
        }
        match writable(&cand) {
            Ok(dir) => return Ok(dir),
            Err(e) => last = e,
        }
    }
    Err(format!(
        "cannot verify the sandbox: {last}. Set HOTL_SANDBOX_PROBE_DIR to a writable \
         directory outside the working directory, TMPDIR, and any [sandbox].writable entry."
    ))
}

fn writable(dir: &std::path::Path) -> Result<PathBuf, String> {
    let probe = dir.join(format!("hotl-sbx-writable-{}", std::process::id()));
    std::fs::write(&probe, b"x").map_err(|e| format!("{} is not writable: {e}", dir.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(dir.to_path_buf())
}

/// Single-quote a path for `sh -c`. `None` when the path cannot be quoted
/// safely (a NUL or a non-UTF-8 component) — the caller then falls through to
/// a fail-closed verdict rather than building a dubious shell word.
fn shell_single_quote(p: &std::path::Path) -> Option<String> {
    let s = p.to_str()?;
    if s.contains('\0') {
        return None;
    }
    Some(format!("'{}'", s.replace('\'', r"'\''")))
}

/// Whether the plan-0022 read-carve was proven enforced by `probe()`.
/// `None` before the probe has run, or on a host where there was nothing to
/// prove (an empty Tier A). `hotl doctor` prints it and the ask label marks
/// `reads:open` when it is `Some(false)`.
pub fn read_carve_enforced() -> Option<bool> {
    READ_CARVE_ENFORCED.get().copied()
}

static READ_CARVE_ENFORCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub const READ_BLOCK_UNENFORCED_WARNING: &str = "WARNING — this host cannot block reads of \
     credential folders; shell commands can read ~/.ssh and the like.";

pub const BEST_EFFORT_WARNING: &str = "WARNING — HOTL_SANDBOX=best-effort: on this kernel a \
     command can empty files outside the working folder.";

pub fn start_warnings(status: &SandboxStatus, read_carve: Option<bool>) -> Vec<&'static str> {
    let SandboxStatus::Enforced(mechanism) = status else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if mechanism.ends_with("(partial)") {
        out.push(BEST_EFFORT_WARNING);
    }
    if read_carve == Some(false) {
        out.push(READ_BLOCK_UNENFORCED_WARNING);
    }
    out
}

/// The exit-code base the probe script uses. Anything outside `BASE..BASE+4`
/// means the child never reached our `exit` — a `sandbox-exec` that refused
/// the profile, a killed process — and is reported as *unverifiable* rather
/// than silently read as an escape.
const PROBE_EXIT_BASE: i32 = 10;

/// Spawn a child under `build` that tries to (1) create a file outside the
/// write confinement and (2) read a canary inside the read-carve, and certify
/// the mechanism only if the write failed **and** left nothing on disk.
/// `build` is injected so the negative case is testable on any host, with no
/// sandbox required.
///
/// One spawn, not two: `probe_is_memoized_so_it_costs_one_spawn_per_process`
/// pins the cost at one child per process.
///
/// **A failed read-carve does not demote the verdict** (plan 0022, task 7).
/// Write-confinement is the older, load-bearing claim that gates `bash`
/// allow-rules; demoting on a host that cannot narrow reads would revoke
/// auto-approval for a restriction nobody opted into — the regression
/// decision 5 rejects. The host is labeled `reads:open` instead.
pub fn verify_confinement_with(
    mechanism: &str,
    build: impl Fn(&str) -> tokio::process::Command,
) -> Result<(), String> {
    let dir = probe_dir()?;
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let target = dir.join(format!("hotl-sbx-probe-{stamp}"));
    let _ = std::fs::remove_file(&target);
    let quoted = shell_single_quote(&target)
        .ok_or_else(|| format!("cannot verify {mechanism}: unquotable probe path"))?;

    let canary = read_probe_canary(&stamp);
    let read_script = match canary.as_ref().and_then(|c| shell_single_quote(c)) {
        Some(q) => format!("cat {q} >/dev/null 2>&1 && r=1"),
        None => "true".to_string(),
    };
    // The write runs in a subshell so a shell that treats a failed redirect
    // as fatal kills only the subshell — otherwise a working sandbox would
    // look unverifiable. Exit code carries both bits: +2 write escaped,
    // +1 read escaped.
    let script = format!(
        "w=0; r=0; ( echo hotl-probe > {quoted} ) 2>/dev/null && w=1; {read_script}; \
         exit $(( {PROBE_EXIT_BASE} + w * 2 + r ))"
    );
    let outcome = run_bounded(build(&script));
    let leaked = target.exists();
    if leaked {
        let _ = std::fs::remove_file(&target);
    }
    // Delete the canary on *every* path, including the escape path — the same
    // rule `tests/sandbox_probe_leak.rs` enforces for the write probe.
    if let Some(c) = &canary {
        let _ = std::fs::remove_file(c);
    }
    let code = match outcome {
        Ok(code) => code,
        Err(e) => return Err(format!("`{mechanism}` could not be verified: {e}")),
    };
    let Some(bits) = code
        .checked_sub(PROBE_EXIT_BASE)
        .filter(|b| (0..4).contains(b))
    else {
        return Err(format!(
            "`{mechanism}` could not be verified: the probe child exited {code} without \
             reaching its own `exit` — the profile/ruleset was probably rejected"
        ));
    };
    if canary.is_some() {
        let _ = READ_CARVE_ENFORCED.set(bits & 1 == 0);
    }
    if leaked || bits & 2 != 0 {
        return Err(format!(
            "`{mechanism}` did not confine a write to {} — the profile/ruleset is not \
             being applied on this host, so bash cannot be auto-approved",
            target.display()
        ));
    }
    Ok(())
}

/// Plant a canary inside Tier A and prove the *parent* can read it back.
/// Without that positive control a "the child could not read it" result
/// proves nothing — the file might simply be unreadable to everyone.
/// `None` means there was nothing to test (no carve, or no Tier A dir that
/// exists and round-trips), and the read half is skipped rather than faked.
fn read_probe_canary(stamp: &str) -> Option<PathBuf> {
    for dir in &read_deny().always {
        let path = dir.join(format!("hotl-sbx-read-probe-{stamp}"));
        if std::fs::write(&path, b"hotl-read-probe").is_err() {
            continue;
        }
        if std::fs::read(&path).is_ok_and(|b| b == b"hotl-read-probe") {
            return Some(path);
        }
        let _ = std::fs::remove_file(&path);
    }
    None
}

/// Run to completion under `PROBE_TIMEOUT` using the **std** command inside
/// the tokio one: `probe()` is sync and is called from contexts with and
/// without a tokio runtime (`doctor.rs` vs `builtins.rs`), so it must not
/// depend on a reactor. `as_std_mut` keeps any `pre_exec` closure the Landlock
/// path installed. Returns Ok(exit code); a signal death reports -1, which is
/// outside the probe's own code range and so reads as unverifiable.
#[allow(clippy::disallowed_methods)]
fn run_bounded(mut cmd: tokio::process::Command) -> std::io::Result<i32> {
    let std_cmd = cmd.as_std_mut();
    std_cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = std_cmd.spawn()?;
    hotl_types::debug_log::spawned("sandbox.probe", Some(child.id()), || {
        std::iter::once(std_cmd.get_program())
            .chain(std_cmd.get_args())
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    });
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(status.code().unwrap_or(-1)),
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("probe did not exit within {PROBE_TIMEOUT:?}"),
                ));
            }
            None => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
}

/// Build the command for `sh -c <command>` under the active floor and the
/// resolved egress state. With `EgressState::Open` the result is byte-identical
/// to the pre-egress behavior.
pub fn build_command(
    command: &str,
    status: &SandboxStatus,
    egress: &EgressState,
) -> tokio::process::Command {
    let cmd = match status {
        SandboxStatus::Enforced("seatbelt") => seatbelt_command(command, egress),
        #[cfg(target_os = "linux")]
        SandboxStatus::Enforced("landlock") | SandboxStatus::Enforced("landlock(partial)") => {
            landlock_command(command, egress)
        }
        _ => shell_command(command),
    };
    apply_child_env(cmd, egress)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellReason {
    Bash,
    BackgroundJob,
    Check,
    Format,
    Hook,
}

#[derive(Debug)]
pub struct Approval {
    status: SandboxStatus,
}

impl Approval {
    pub fn by_the_gate() -> Self {
        Self {
            status: crate::builtins::sandbox_status().clone(),
        }
    }

    pub fn by_the_hook_runner() -> Self {
        Self { status: probe() }
    }

    pub fn owner_opted_in(
        status: &SandboxStatus,
        confined: bool,
        run_unsandboxed: bool,
    ) -> Option<Self> {
        crate::diagnostics::may_run(status, confined, run_unsandboxed).then(|| Self {
            status: status.clone(),
        })
    }
}

pub(crate) fn shell_for(
    command: &str,
    reason: ShellReason,
    approval: &Approval,
    egress: &EgressState,
) -> tokio::process::Command {
    let mut cmd = build_command(command, &approval.status, egress);
    cmd.stdin(std::process::Stdio::null());
    if reason != ShellReason::Hook {
        detach_session(&mut cmd);
    }
    cmd
}

pub async fn run_shell(
    command: &str,
    reason: ShellReason,
    approval: Approval,
    setup: impl FnOnce(&mut tokio::process::Command),
) -> std::io::Result<tokio::process::Child> {
    let egress = crate::net::egress_state().await;
    let mut cmd = shell_for(command, reason, &approval, &egress);
    setup(&mut cmd);
    cmd.spawn()
}

/// `<resolved sh> -c <command>`.
///
/// Resolved by absolute path where the platform needs one — see
/// `crate::shell`, which also records why `cmd` and PowerShell are not
/// fallbacks. An unresolvable shell means the `bash` tool is not in the
/// registry at all, so reaching here with one is a caller bug; the plain `sh`
/// fallback keeps that bug loud (a spawn failure) rather than silent.
fn shell_command(command: &str) -> tokio::process::Command {
    let program = crate::shell::resolve_shell()
        .map(|s| s.path.clone())
        .unwrap_or_else(|_| PathBuf::from("sh"));
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg("-c").arg(command);
    cmd
}

/// Detach a spawned tool child from the terminal or console that hotl is
/// attached to (Vuln 2), so it cannot inject keystrokes into an approval
/// prompt or paint spoofed UI.
///
/// The mechanism is per-platform and lives in `hotl_platform::ProcessControl`:
/// `setsid` on Unix, which also makes the child a process-group leader so the
/// reaper's `kill(-pid)` reaches the whole group; `DETACHED_PROCESS` on
/// Windows, which closes the `WriteConsoleInput`-on-`CONIN$` shape of the same
/// attack. Stacks after any Landlock `pre_exec` already installed by the
/// builders.
pub fn detach_session(cmd: &mut tokio::process::Command) {
    hotl_platform::PROCESS_CONTROL.detach(cmd);
}

/// Build a direct `program arg...` invocation (no shell) under the active
/// floor and the resolved egress state — the argv-safe sibling of
/// `build_command`, for callers (like `grep`) that must never splice a
/// model-authored value into a shell string. Same sandbox floor, same proxy
/// env wiring; only the exec shape differs (`program`+`args` vs `sh -c`).
pub fn build_argv(
    program: &str,
    args: &[String],
    status: &SandboxStatus,
    egress: &EgressState,
) -> tokio::process::Command {
    let cmd = match status {
        SandboxStatus::Enforced("seatbelt") => seatbelt_argv(program, args, egress),
        #[cfg(target_os = "linux")]
        SandboxStatus::Enforced("landlock") | SandboxStatus::Enforced("landlock(partial)") => {
            landlock_argv(program, args, egress)
        }
        _ => {
            let mut cmd = tokio::process::Command::new(program);
            cmd.args(args);
            cmd
        }
    };
    apply_child_env(cmd, egress)
}

/// [`build_argv`] with `extra_write` added to the floor's write roots, for
/// one long-lived child that needs its own state dirs writable (an external
/// ACP agent, 0077 D5). Built per call, never cached: the extras are per
/// child. Every other grant, denial and the env scrub are `build_argv`'s.
pub fn build_argv_with(
    program: &str,
    args: &[String],
    status: &SandboxStatus,
    egress: &EgressState,
    extra_write: &[PathBuf],
) -> tokio::process::Command {
    #[cfg(unix)]
    let writable: Vec<PathBuf> = extra_writable()
        .iter()
        .chain(extra_write)
        .cloned()
        .collect();
    let cmd = match status {
        #[cfg(target_os = "macos")]
        SandboxStatus::Enforced("seatbelt") => {
            let mut cmd = seatbelt_base_with(
                egress,
                &writable,
                extra_writable_files(),
                &spawn_read_deny(),
                read_deny().lifted_for_spawn(),
            );
            cmd.arg(program).args(args);
            cmd
        }
        #[cfg(target_os = "linux")]
        SandboxStatus::Enforced("landlock") | SandboxStatus::Enforced("landlock(partial)") => {
            let mut cmd = tokio::process::Command::new(program);
            cmd.args(args);
            apply_landlock_with(
                cmd,
                egress,
                &writable,
                extra_writable_files(),
                &spawn_read_deny(),
                read_deny().lifted_for_spawn(),
            )
        }
        _ => {
            // No floor to widen (Windows' is 0053's job).
            #[cfg(unix)]
            let _ = &writable;
            #[cfg(not(unix))]
            let _ = extra_write;
            let mut cmd = tokio::process::Command::new(program);
            cmd.args(args);
            cmd
        }
    };
    apply_child_env(cmd, egress)
}

/// Credentials the *harness* holds. A child process — a model-authored bash
/// command, `rg`, a diagnostic, an owner hook — has no legitimate need for
/// any of them, and an auto-approved `bash` can otherwise read them with
/// `env`.
const PROVIDER_CREDENTIAL_VARS: &[&str] = hotl_platform::PROVIDER_CREDENTIAL_VARS;

const PASSED_BY_DEFAULT: &[&str] = &["SSH_AUTH_SOCK", "XAUTHORITY"];

fn looks_secret(name: &str, value: &str) -> bool {
    value.len() >= 8 && hotl_types::sanitize::names_a_secret(name)
}

fn secret_looking_names(vars: &[(String, String)], pass_env: &[String]) -> Vec<String> {
    let mut names: Vec<String> = vars
        .iter()
        .filter(|(name, value)| {
            looks_secret(name, value)
                && !PROVIDER_CREDENTIAL_VARS.contains(&name.as_str())
                && !PASSED_BY_DEFAULT.contains(&name.as_str())
                && !pass_env.iter().any(|p| p == name)
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

fn names_to_scrub(
    vars: &[(String, String)],
    extra: Option<&str>,
    strict: bool,
    pass_env: &[String],
) -> Vec<String> {
    let mut names: Vec<String> = PROVIDER_CREDENTIAL_VARS
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Some(extra) = extra {
        names.extend(
            extra
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
        );
    }
    if strict {
        names.extend(secret_looking_names(vars, pass_env));
    }
    names.sort();
    names.dedup();
    names
}

fn process_vars() -> Vec<(String, String)> {
    vars_from(std::env::vars_os())
}

fn vars_from(
    vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(String, String)> {
    vars.filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())))
        .collect()
}

pub fn pass_env() -> &'static [String] {
    EXTRAS.get().map(|e| e.pass_env.as_slice()).unwrap_or(&[])
}

pub fn scrubbed_env_names() -> Vec<String> {
    let posture = crate::posture::posture();
    names_to_scrub(
        &process_vars(),
        posture.scrub_extra.as_deref(),
        posture.scrub_strict,
        pass_env(),
    )
}

pub fn hidden_secret_names() -> Vec<String> {
    if !crate::posture::posture().scrub_strict {
        return Vec::new();
    }
    secret_looking_names(&process_vars(), pass_env())
}

pub fn hidden_env_names() -> Vec<String> {
    let present = process_vars();
    scrubbed_env_names()
        .into_iter()
        .filter(|n| present.iter().any(|(k, _)| k == n))
        .collect()
}

/// The one place a child's environment is shaped.
///
/// INVARIANT: no provider credential is present in any child's environment.
/// Enforced by `provider_credentials_never_reach_the_child`.
fn apply_child_env(
    mut cmd: tokio::process::Command,
    egress: &EgressState,
) -> tokio::process::Command {
    for name in scrubbed_env_names() {
        cmd.env_remove(name);
    }
    apply_shell_env(&mut cmd);
    apply_proxy_env(cmd, egress)
}

/// Environment the resolved shell needs to behave like the shell hotl's rules
/// engine assumes.
///
/// Git Bash and MSYS2 rewrite bare `/foo` arguments into
/// `C:/Program Files/Git/foo` on the way to a native child. That mangling is
/// invisible to `bash_write_targets`, which analyses the *command string*, so a
/// path the deny rules cleared is not the path that gets written. Turning it
/// off keeps the string the model wrote and the path the child touches the same
/// thing.
///
/// A no-op on Unix, where there is no translation layer to disable.
fn apply_shell_env(cmd: &mut tokio::process::Command) {
    if cfg!(windows) {
        cmd.env("MSYS_NO_PATHCONV", "1");
        cmd.env("MSYS2_ARG_CONV_EXCL", "*");
    }
}

/// Allowlist mode: cooperating clients (curl, git, pip, cargo — anything
/// honoring the proxy env) route through the filtering proxy on loopback;
/// non-cooperating clients hit the kernel loopback-only wall and fail closed.
/// For Off/Open, no env — the kernel does all the work (or nothing changes).
fn apply_proxy_env(
    mut cmd: tokio::process::Command,
    egress: &EgressState,
) -> tokio::process::Command {
    if let EgressState::Proxy(port) = egress {
        // The credential rides the standard proxy URL, which curl, git, pip
        // and cargo all forward as `Proxy-Authorization`.
        let proxy = match crate::net::proxy_user_info() {
            Some(userinfo) => format!("http://{userinfo}@127.0.0.1:{port}"),
            None => format!("http://127.0.0.1:{port}"),
        };
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "ALL_PROXY",
        ] {
            cmd.env(key, &proxy);
        }
        for key in ["NO_PROXY", "no_proxy"] {
            cmd.env(key, "localhost,127.0.0.1,::1");
        }
    }
    cmd
}

/// The Seatbelt profile, pure (unit-tested against drift). Write-deny by
/// default with the working tree, temp, /dev, and any configured
/// `[sandbox].writable` roots re-allowed; read-deny for the plan-0022 carve
/// (`file-read-data` only, so `stat` and therefore `ls -la` keep working);
/// when `confine_network`, deny all
/// network and re-allow unix-domain sockets and loopback (the mDNSResponder
/// unix socket means DNS resolution still works — documented in SECURITY.md
/// as a resolution, not exfil-confinement, limit).
///
/// The extras ride `-D EXTRA_i=` parameters like CWD/TMP do — a literal path
/// spliced into the profile text would need Seatbelt-string escaping and is a
/// quoting hazard; a parameter is opaque to the profile language.
/// Directories under the workspace whose writes are execute-later hazards the
/// bash sandbox denies at the kernel (Vuln 4): git hooks (persistence), CI
/// workflows (RCE with secrets on the next push), cargo config (rustc-wrapper /
/// target runners), and the two agent-config dirs. Kept deliberately narrow —
/// developer-facing generated files (Makefile, package.json, build.rs) and
/// `.git/config` are *not* here, so ordinary build/git flows are never
/// hard-denied; those rely on the permission-layer escalation
/// (`bash_protected_write_reason`).
///
/// **macOS only, and not for want of trying** (plan 0022 task 4 retired this
/// slot's old "the deferred Linux work" marker). SBPL has real deny rules;
/// Landlock has none, and its rights union across ancestors, so denying
/// `<cwd>/.git/hooks` means granting no write on `<cwd>` or `<cwd>/.git`.
/// Measured on 6.8: that does deny the hook, and also denies creating any
/// new file at the top of the workspace and `.git/index.lock` — it breaks
/// ordinary work, so it is not shipped. Linux keeps the permission-layer
/// escalation alone here; `docs/SECURITY.md` states the gap.
#[cfg(target_os = "macos")]
const PROTECTED_SUBPATHS: &[&str] = &[
    ".git/hooks",
    ".github/workflows",
    ".cargo",
    ".hotl",
    ".claude",
];

/// Execute-later *files* under the cwd, denied the same way
/// [`PROTECTED_SUBPATHS`] denies directories (0058 T5). `.git/config` is a
/// command-execution surface in its own right — `core.fsmonitor`,
/// `core.pager`, `core.sshCommand`, `alias.*`, and `core.hooksPath`, which
/// would redirect hooks past the `.git/hooks` deny above it. The lock and
/// worktree variants are named too, so `git config` fails on the write rather
/// than on the rename.
///
/// An isolated child lives at `<cwd>/.git/hotl-worktrees/<id>` and commits
/// through `<cwd>/.git/{objects,refs,worktrees}` — all still inside the cwd
/// grant, which is what lets these three denials cost a child nothing it
/// legitimately needs.
///
/// **macOS only**, for exactly the reason [`PROTECTED_SUBPATHS`] is: Landlock
/// rights union across ancestors, so the Linux floor cannot carve a file back
/// out of the cwd grant.
#[cfg(target_os = "macos")]
const PROTECTED_LITERALS: &[&str] = &[".git/config", ".git/config.lock", ".git/config.worktree"];

#[cfg(target_os = "macos")]
const PROTECTED_FOLDERS: &[&str] = &[".git", ".github"];

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn seatbelt_profile(
    confine_network: bool,
    unix_sockets: UnixSockets,
    automation: Automation,
    extra_count: usize,
    file_count: usize,
    noread_count: usize,
    lifted_files: usize,
    lifted_dirs: usize,
) -> String {
    let mut profile = String::from(
        r#"(version 1)
(allow default)
(deny file-write*)
(allow file-write*
  (subpath (param "CWD"))
  (subpath (param "TMP"))
  (subpath "/private/tmp")
  (subpath "/dev")"#,
    );
    for i in 0..extra_count {
        profile.push_str(&format!("\n  (subpath (param \"EXTRA_{i}\"))"));
    }
    profile.push_str(")\n");
    if file_count > 0 {
        profile.push_str("(allow file-write-data");
        for i in 0..file_count {
            profile.push_str(&format!("\n  (literal (param \"EXTRAFILE_{i}\"))"));
        }
        profile.push_str(")\n");
    }
    // Vuln 4: carve the execute-later dirs back out of the cwd write grant.
    // Placed after the allow (SBPL is last-match-wins) and before any network
    // clause, which is a different operation class. Each PROT_i is the absolute
    // `<cwd>/<subpath>` passed as a `-D` param by `seatbelt_base_with`.
    let mut protected = String::new();
    for i in 0..PROTECTED_SUBPATHS.len() {
        protected.push_str(&format!("\n  (subpath (param \"PROT_{i}\"))"));
    }
    // 0058 T5: the execute-later *files*, denied by literal — a subpath of a
    // regular file would not cover its `.lock` sibling.
    for i in 0..PROTECTED_LITERALS.len() {
        protected.push_str(&format!("\n  (literal (param \"PROTLIT_{i}\"))"));
    }
    profile.push_str(&format!("(deny file-write*{protected})\n"));
    if file_count > 0 {
        profile.push_str(&format!("(deny file-write-data{protected})\n"));
    }
    profile.push_str("(deny file-write-unlink");
    for i in 0..PROTECTED_FOLDERS.len() {
        profile.push_str(&format!("\n  (literal (param \"PROTDIR_{i}\"))"));
    }
    profile.push_str(")\n");
    // Plan 0022: the read-carve. `(allow default)` at the top is what grants
    // reads today, so these denies must follow it — SBPL is last-match-wins.
    // `file-read-data`, *not* `file-read*`: the latter also denies
    // file-read-metadata, which breaks `ls -la ~` (it stats every child).
    // With data alone, `stat` succeeds while contents and directory listing
    // do not — the path exists, its contents do not. Each NOREAD_i is an
    // absolute path passed as a `-D` param by `seatbelt_base_with`.
    //
    // The `> 0` guard keeps the profile byte-identical to the pre-0022 text
    // when nothing is carved, which the clause tests rely on.
    if noread_count > 0 {
        profile.push_str("(deny file-read-data");
        for i in 0..noread_count {
            profile.push_str(&format!("\n  (subpath (param \"NOREAD_{i}\"))"));
        }
        profile.push_str(")\n");
    }
    if lifted_files + lifted_dirs > 0 {
        profile.push_str("(allow file-read-data");
        for i in 0..lifted_files {
            profile.push_str(&format!("\n  (literal (param \"LIFTFILE_{i}\"))"));
        }
        for i in 0..lifted_dirs {
            profile.push_str(&format!("\n  (subpath (param \"LIFTDIR_{i}\"))"));
        }
        profile.push_str(")\n");
    }
    if confine_network {
        profile.push_str(
            r#"(deny network*)
(allow network* (local unix) (remote unix))
(allow network-outbound (remote ip "localhost:*"))
(allow network-inbound (local ip "localhost:*"))
"#,
        );
    }
    // `(allow default)` above leaves Apple Events open, so an
    // `osascript -e 'tell app "Terminal" to do script "…"'` would execute its
    // payload in a process that is *not* a descendant of this sandbox — an
    // escape with no disk write. Denying the event send is the surgical
    // control: a blanket `(deny mach-lookup)` would need a long,
    // release-fragile allowlist for cfprefsd/notifyd/launchd, and denying the
    // AppleEvents/LaunchServices brokers by name was measured to convert a
    // fast refusal into an indefinite hang (see the plan's execution
    // findings), which is a worse outcome than the refusal it replaces.
    //
    // INVARIANT (partially verified — see specs/exec-plans/active/
    // 0019-remediation-sandbox.md, execution findings): no Apple Event leaves
    // a confined child unless the operator set HOTL_MACOS_AUTOMATION=allow.
    // The positive direction — that plain AppleScript still runs — is enforced
    // by `seatbelt_denies_apple_events_without_breaking_plain_applescript`.
    // The negative direction is NOT covered by a test: no cross-application
    // Apple Event is observable on the author's host either way (TCC gates the
    // reachable targets, and the one that works unsandboxed is already refused
    // by the pre-existing profile), so any such assertion would pass before
    // the change too. Re-verify on a Mac with an Automation TCC grant.
    if matches!(automation, Automation::Deny) {
        profile.push_str("(deny appleevent-send)\n");
    }
    // Kept at the *end* of the profile so no later clause can widen it back. A
    // unix socket connect is a network operation, not a file write, so the
    // file-write floor above does not touch it — and `/var/run/docker.sock` is
    // a root-equivalent escape (mount the host root, write anywhere).
    // Not denied here: ssh-agent/gpg-agent (capability-limited, and denying
    // them breaks `git push` over SSH) — see docs/SECURITY.md.
    // INVARIANT: the daemon socket class is unreachable unless the operator
    // set HOTL_UNIX_SOCKETS=open. Enforced by
    // `seatbelt_blocks_a_connect_to_a_denied_daemon_socket`.
    if matches!(unix_sockets, UnixSockets::DenyDaemons) {
        profile.push_str(
            "(deny network-outbound (regex #\"(docker|podman|containerd|crio|dockershim)[^/]*\\.sock$\"))\n\
             (deny network-outbound (regex #\"^/(private/)?(var/)?run/(docker|containerd|crio)/\"))\n",
        );
    }
    profile
}

/// The `sandbox-exec` invocation up to (not including) the program to run —
/// shared by the `sh -c` and direct-argv exec shapes.
#[cfg(target_os = "macos")]
fn seatbelt_base(egress: &EgressState) -> tokio::process::Command {
    seatbelt_base_with(
        egress,
        extra_writable(),
        extra_writable_files(),
        &spawn_read_deny(),
        read_deny().lifted_for_spawn(),
    )
}

/// The extras-explicit seam — behavioral tests drive configured write roots
/// and read denials through here without touching the process-global
/// `EXTRAS` or the `SECRET_READS` task-local.
#[cfg(target_os = "macos")]
fn seatbelt_base_with(
    egress: &EgressState,
    extras: &[PathBuf],
    files: &[PathBuf],
    noread: &[PathBuf],
    lifted: &[PathBuf],
) -> tokio::process::Command {
    let cwd = canon(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    seatbelt_base_in(&cwd, egress, extras, files, noread, lifted)
}

#[cfg(target_os = "macos")]
fn seatbelt_base_in(
    cwd: &std::path::Path,
    egress: &EgressState,
    extras: &[PathBuf],
    files: &[PathBuf],
    noread: &[PathBuf],
    lifted: &[PathBuf],
) -> tokio::process::Command {
    let mut lifted_files: Vec<&PathBuf> = Vec::new();
    let mut lifted_dirs: Vec<&PathBuf> = Vec::new();
    for p in lifted {
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => lifted_dirs.push(p),
            Ok(_) => lifted_files.push(p),
            Err(_) => {}
        }
    }
    let confine_network = matches!(egress, EgressState::Off | EgressState::Proxy(_));
    let tmp = canon(std::env::temp_dir());
    let mut cmd = tokio::process::Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p")
        .arg(seatbelt_profile(
            confine_network,
            unix_socket_policy(),
            automation_policy(),
            extras.len(),
            files.len(),
            noread.len(),
            lifted_files.len(),
            lifted_dirs.len(),
        ))
        .arg("-D")
        .arg(format!("CWD={}", cwd.display()))
        .arg("-D")
        .arg(format!("TMP={}", tmp.display()));
    // Vuln 4: the absolute execute-later dirs the profile denies write to. Byte-
    // exact OsString concat so a non-UTF-8 cwd reaches sandbox-exec faithfully.
    for (i, sub) in PROTECTED_SUBPATHS.iter().enumerate() {
        let mut d = std::ffi::OsString::from(format!("PROT_{i}="));
        d.push(cwd.join(sub).as_os_str());
        cmd.arg("-D").arg(d);
    }
    for (i, file) in PROTECTED_LITERALS.iter().enumerate() {
        let mut d = std::ffi::OsString::from(format!("PROTLIT_{i}="));
        d.push(cwd.join(file).as_os_str());
        cmd.arg("-D").arg(d);
    }
    for (i, folder) in PROTECTED_FOLDERS.iter().enumerate() {
        let mut d = std::ffi::OsString::from(format!("PROTDIR_{i}="));
        d.push(cwd.join(folder).as_os_str());
        cmd.arg("-D").arg(d);
    }
    for (i, p) in extras.iter().enumerate() {
        // OsString concatenation, not format!: a non-UTF-8 path must reach
        // sandbox-exec byte-exact, never lossily rendered.
        let mut d = std::ffi::OsString::from(format!("EXTRA_{i}="));
        d.push(p.as_os_str());
        cmd.arg("-D").arg(d);
    }
    for (i, p) in files.iter().enumerate() {
        let mut d = std::ffi::OsString::from(format!("EXTRAFILE_{i}="));
        d.push(p.as_os_str());
        cmd.arg("-D").arg(d);
    }
    // Plan 0022: the read-carve paths. Same byte-exact OsString concat.
    for (i, p) in noread.iter().enumerate() {
        let mut d = std::ffi::OsString::from(format!("NOREAD_{i}="));
        d.push(p.as_os_str());
        cmd.arg("-D").arg(d);
    }
    for (i, p) in lifted_files.iter().enumerate() {
        let mut d = std::ffi::OsString::from(format!("LIFTFILE_{i}="));
        d.push(p.as_os_str());
        cmd.arg("-D").arg(d);
    }
    for (i, p) in lifted_dirs.iter().enumerate() {
        let mut d = std::ffi::OsString::from(format!("LIFTDIR_{i}="));
        d.push(p.as_os_str());
        cmd.arg("-D").arg(d);
    }
    cmd
}

#[cfg(target_os = "macos")]
fn seatbelt_command(command: &str, egress: &EgressState) -> tokio::process::Command {
    let mut cmd = seatbelt_base(egress);
    cmd.arg("sh").arg("-c").arg(command);
    cmd
}

#[cfg(target_os = "macos")]
fn seatbelt_argv(program: &str, args: &[String], egress: &EgressState) -> tokio::process::Command {
    let mut cmd = seatbelt_base(egress);
    cmd.arg(program).args(args);
    cmd
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
fn seatbelt_command(command: &str, _egress: &EgressState) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command);
    cmd
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
fn seatbelt_argv(program: &str, args: &[String], _egress: &EgressState) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args);
    cmd
}

/// Can this kernel enforce Landlock **net** rules (ABI v4, kernel ≥ 6.7)?
/// Handled as a `HardRequirement` so a pre-6.7 kernel errors out here instead
/// of silently skipping net enforcement — the caller degrades to the loud
/// `Unenforced` posture, never to open-and-quiet.
#[cfg(target_os = "linux")]
pub(crate) fn landlock_net_supported() -> Result<(), String> {
    use std::sync::OnceLock;

    use landlock::{AccessNet, CompatLevel, Compatible, Ruleset, RulesetAttr};

    static SUPPORT: OnceLock<Result<(), String>> = OnceLock::new();
    SUPPORT
        .get_or_init(|| {
            match Ruleset::default()
                .set_compatibility(CompatLevel::HardRequirement)
                .handle_access(AccessNet::ConnectTcp)
            {
                Ok(r) => match r.create() {
                    Ok(_) => Ok(()),
                    Err(e) => Err(format!("landlock net unavailable: {e}")),
                },
                Err(e) => Err(format!("landlock net needs kernel ≥ 6.7: {e}")),
            }
        })
        .clone()
}

/// Build the fully-populated ruleset **in the parent**: `pre_exec` runs
/// between fork and exec in a multithreaded process, where allocation
/// (malloc lock) and other non-async-signal-safe work can deadlock, so
/// everything that allocates happens here, before the spawn.
///
/// The fs part stays best-effort at ABI::V2 as before. The net part
/// (Off/Proxy egress) is a **hard requirement**: `ConnectTcp` only — zero
/// allowed ports for Off, exactly the proxy port for Proxy. Two honest Linux
/// limits, by Landlock's design: net rules are **TCP-only** and **port-scoped, not
/// address-scoped** (the proxy port number is connectable on any host, and
/// Off blocks loopback TCP too; unix-domain sockets are untouched either
/// way). Shared by `landlock_command` and `landlock_argv`, via
/// `apply_landlock_with`.
///
/// Landlock is allowlist-only and its rights **union across ancestors** — the
/// kernel walks up from the accessed path and allows as soon as any ancestor
/// rule grants the right. A nested rule therefore cannot narrow a broader
/// one (measured on 6.8: `/` = from_read plus `~/.ssh` = Execute still reads
/// `~/.ssh/id_rsa`). The only way to deny a read is to *not* grant it on any
/// ancestor, which is what this descent does:
///
/// - no deny entry at or under `dir` → grant the whole subtree, stop;
/// - otherwise → grant `ReadDir` on `dir` alone and recurse into every child
///   that is not itself denied.
///
/// The ancestor `ReadDir` is required, not cosmetic: without it no rule
/// covers `~` and `ls ~` fails. Symlinked children are skipped — `PathFd`
/// follows links, so granting through one would re-open a denied target by
/// its real path; the target is granted through its own real path anyway.
///
/// Documented asymmetry (measured, not assumed): the ancestor's `ReadDir` is
/// hierarchical, so filenames *inside* a denied directory stay listable on
/// Linux while macOS `file-read-data` hides them. Contents are denied on
/// both. `SECURITY.md` says so rather than papering over it.
///
/// A `PathFd::new` failure denies that subtree rather than skipping it — the
/// fail-closed direction, but an opaque `EACCES` deep inside a grandchild, so
/// each one is recorded for `read_carve_failures()` to surface.
#[cfg(target_os = "linux")]
fn grant_read_except(
    mut ruleset: landlock::RulesetCreated,
    dir: &std::path::Path,
    deny: &[PathBuf],
    abi: landlock::ABI,
    failures: &mut Vec<String>,
) -> Option<landlock::RulesetCreated> {
    use landlock::{AccessFs, PathBeneath, PathFd, RulesetCreatedAttr};

    if deny.iter().any(|d| d == dir) {
        return Some(ruleset); // grant nothing: this is the carve
    }
    if !deny.iter().any(|d| d.starts_with(dir)) {
        return match PathFd::new(dir) {
            Ok(fd) => ruleset
                .add_rule(PathBeneath::new(fd, AccessFs::from_read(abi)))
                .ok(),
            Err(e) => {
                failures.push(format!("{}: {e}", dir.display()));
                Some(ruleset)
            }
        };
    }
    match PathFd::new(dir) {
        Ok(fd) => {
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, AccessFs::ReadDir))
                .ok()?
        }
        Err(e) => {
            failures.push(format!("{}: {e}", dir.display()));
            return Some(ruleset);
        }
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            failures.push(format!("{}: {e}", dir.display()));
            return Some(ruleset);
        }
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_symlink()).unwrap_or(true) {
            continue;
        }
        ruleset = grant_read_except(ruleset, &entry.path(), deny, abi, failures)?;
    }
    Some(ruleset)
}

pub fn udp_filter_status() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        crate::seccomp::udp_blocked()
    }
    #[cfg(not(target_os = "linux"))]
    Err("the system call filter exists only on Linux".into())
}

/// Paths the read-carve descent could not open, so their subtree is denied
/// without anyone having asked. Populated once, on the first sandboxed spawn
/// of the process (the ruleset is memoized); `hotl doctor` prints it.
pub fn read_carve_failures() -> &'static [String] {
    #[cfg(target_os = "linux")]
    {
        READ_CARVE_FAILURES.get().map(Vec::as_slice).unwrap_or(&[])
    }
    #[cfg(not(target_os = "linux"))]
    &[]
}

#[cfg(target_os = "linux")]
static READ_CARVE_FAILURES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
fn open_at_its_own_path(
    p: &std::path::Path,
) -> std::io::Result<Option<(std::fs::File, std::fs::Metadata)>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let fd = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(p)
    {
        Ok(fd) => fd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = fd.metadata()?;
    if meta.file_type().is_symlink() {
        return Ok(None);
    }
    let real = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    if real != p {
        return Ok(None);
    }
    Ok(Some((fd, meta)))
}

/// `extras` and `noread` are explicit seams — behavioral tests drive
/// configured write roots and read denials through here without touching the
/// process-global `EXTRAS` or the `SECRET_READS` task-local.
#[cfg(target_os = "linux")]
fn build_landlock_ruleset_with(
    egress: &EgressState,
    extras: &[PathBuf],
    files: &[PathBuf],
    noread: &[PathBuf],
    lifted: &[PathBuf],
    failures: &mut Vec<String>,
) -> Option<std::os::unix::io::OwnedFd> {
    use landlock::{
        Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathFd, Ruleset,
        RulesetAttr, RulesetCreatedAttr, ABI,
    };

    // ABI v3 (Linux 6.2) is the first level that carries
    // LANDLOCK_ACCESS_FS_TRUNCATE. Landlock only restricts rights present in
    // the *handled* mask, so pinning v2 here left `truncate(2)` by path
    // unconfined on every kernel, not merely on old ones — a raw
    // `truncate(2)` (not `truncate -s 0`, which opens O_WRONLY first and is
    // already denied by WriteFile) could zero any file on the host from an
    // auto-approved bash. BestEffort still degrades gracefully below v3 —
    // `probe()` is what reports the degradation instead of hiding it.
    // INVARIANT: the handled mask includes Truncate wherever the kernel offers
    // it. Enforced by `landlock_confines_truncate_by_path`.
    let abi = ABI::V3;
    let cwd = canon(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let tmp = canon(std::env::temp_dir());
    let confine_network = matches!(egress, EgressState::Off | EgressState::Proxy(_));
    let mut attr = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .ok()?;
    if confine_network {
        // HardRequirement: on a kernel without the net ABI this fails,
        // build_landlock_ruleset_with returns None, and the child refuses to
        // exec (fail-closed) rather than run with open egress.
        attr = attr
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessNet::ConnectTcp)
            .ok()?
            .set_compatibility(CompatLevel::BestEffort);
    }
    let mut ruleset = attr.create().ok()?;
    // Read + execute everywhere, minus the plan-0022 carve. With an empty
    // deny set this is exactly the single `/` from_read rule it replaced —
    // no descent, no readdir, no extra rules.
    ruleset = grant_read_except(ruleset, std::path::Path::new("/"), noread, abi, failures)?;
    for p in lifted {
        let (fd, meta) = match open_at_its_own_path(p) {
            Ok(Some(opened)) => opened,
            Ok(None) => continue,
            Err(e) => {
                failures.push(format!("{}: {e}", p.display()));
                continue;
            }
        };
        let rights = if meta.is_dir() {
            AccessFs::from_read(abi)
        } else if meta.is_file() {
            AccessFs::from_read(abi) & AccessFs::from_file(abi)
        } else {
            continue;
        };
        ruleset = ruleset
            .add_rule(landlock::PathBeneath::new(fd, rights))
            .ok()?;
    }
    // Full access under cwd, tmp, /dev, and any configured extra root. A
    // since-deleted extra fails `PathFd::new` and is skipped — writes there
    // simply stay denied (fail closed), matching the /dev handling.
    //
    // No `PROTECTED_SUBPATHS` twin here: carving `.git/hooks` back out of a
    // cwd grant would mean granting no write on cwd itself (rights union
    // across ancestors), which measurably denies creating any new file at the
    // top of the workspace. See the const's doc comment.
    let base = [cwd.as_path(), tmp.as_path(), std::path::Path::new("/dev")];
    for p in base
        .iter()
        .copied()
        .chain(extras.iter().map(PathBuf::as_path))
    {
        if let Ok(fd) = PathFd::new(p) {
            ruleset = ruleset
                .add_rule(landlock::PathBeneath::new(fd, AccessFs::from_all(abi)))
                .ok()?;
        }
    }
    for p in files {
        let Ok(Some((fd, meta))) = open_at_its_own_path(p) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        ruleset = ruleset
            .add_rule(landlock::PathBeneath::new(fd, AccessFs::from_file(abi)))
            .ok()?;
    }
    // Proxy mode: the single connectable TCP port. Off adds no ports.
    if let EgressState::Proxy(port) = egress {
        ruleset = ruleset
            .add_rule(
                NetPort::new(*port, AccessNet::ConnectTcp)
                    .set_compatibility(CompatLevel::HardRequirement),
            )
            .ok()?;
    }
    // Extract the ruleset fd; None when the kernel can't enforce it.
    ruleset.into()
}

/// The ruleset is memoized per spawn shape, not rebuilt per spawn: cwd,
/// `TMPDIR`, the extras and the deny set are all fixed after startup, and a
/// `Proxy(port)`'s port is fixed once the proxy starts. Without this the
/// plan-0022 descent would re-`readdir` `$HOME` and re-add a rule per entry
/// on every `bash` call.
///
/// The per-command secret-read grant is part of the key: a lifted ruleset
/// must never be handed to the *next* command, which did not take the grant.
#[cfg(target_os = "linux")]
fn cached_ruleset(egress: &EgressState) -> Option<std::sync::Arc<std::os::unix::io::OwnedFd>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    type Key = (Option<u16>, bool, bool);
    static CACHE: OnceLock<Mutex<HashMap<Key, Option<Arc<std::os::unix::io::OwnedFd>>>>> =
        OnceLock::new();
    let granted = secret_reads_granted();
    // Everything the built ruleset depends on. `Unenforced` shares `Open`'s
    // key because it confines no network either — the loud marker and the
    // allow-rule revocation are `net.rs`'s job, not the ruleset's.
    let key: Key = match egress {
        EgressState::Proxy(p) => (Some(*p), true, granted),
        EgressState::Off => (None, true, granted),
        EgressState::Open | EgressState::Unenforced(_) => (None, false, granted),
    };
    let cache = CACHE.get_or_init(Default::default);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| {
            let mut failures = Vec::new();
            let fd = build_landlock_ruleset_with(
                egress,
                extra_writable(),
                extra_writable_files(),
                &spawn_read_deny(),
                read_deny().lifted_for_spawn(),
                &mut failures,
            );
            if !failures.is_empty() {
                let _ = READ_CARVE_FAILURES.set(failures);
            }
            fd.map(Arc::new)
        })
        .clone()
}

#[cfg(target_os = "linux")]
fn apply_landlock(cmd: tokio::process::Command, egress: &EgressState) -> tokio::process::Command {
    attach_ruleset(cmd, cached_ruleset(egress), net_filter_for(egress))
}

#[cfg(target_os = "linux")]
fn net_filter_for(egress: &EgressState) -> Option<&'static crate::seccomp::NetFilter> {
    matches!(egress, EgressState::Off | EgressState::Proxy(_))
        .then(crate::seccomp::net_filter)
        .flatten()
}

#[cfg(target_os = "linux")]
// The behavioral-test seam: production spawns go through the memoized
// `cached_ruleset`, which is what makes the descent affordable per spawn.
#[allow(dead_code)]
fn apply_landlock_with(
    cmd: tokio::process::Command,
    egress: &EgressState,
    extras: &[PathBuf],
    files: &[PathBuf],
    noread: &[PathBuf],
    lifted: &[PathBuf],
) -> tokio::process::Command {
    let mut failures = Vec::new();
    let fd = build_landlock_ruleset_with(egress, extras, files, noread, lifted, &mut failures);
    attach_ruleset(cmd, fd.map(std::sync::Arc::new), net_filter_for(egress))
}

#[cfg(target_os = "linux")]
fn attach_ruleset(
    mut cmd: tokio::process::Command,
    ruleset_fd: Option<std::sync::Arc<std::os::unix::io::OwnedFd>>,
    net_filter: Option<&'static crate::seccomp::NetFilter>,
) -> tokio::process::Command {
    use std::os::unix::io::AsRawFd;

    // The fd is captured by the closure, so it stays open across every spawn
    // of this Command (pre_exec runs after fork, before exec — a parent-owned
    // fd is still open in the child there). Fail-closed: with no usable fd the
    // child refuses to exec rather than run unconfined.
    let apply = move || {
        // Async-signal-safe only from here: raw syscalls, no allocation.
        let Some(fd) = ruleset_fd.as_ref().map(|f| f.as_raw_fd()) else {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSYS));
        };
        // SAFETY: plain syscalls with no memory handed to the kernel beyond
        // the fd and integer flags.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if let Some(filter) = net_filter {
            filter.install()?;
        }
        Ok(())
    };
    // SAFETY: `apply` performs only async-signal-safe operations (see above).
    unsafe {
        cmd.pre_exec(apply);
    }
    cmd
}

#[cfg(target_os = "linux")]
fn landlock_command(command: &str, egress: &EgressState) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command);
    apply_landlock(cmd, egress)
}

#[cfg(target_os = "linux")]
fn landlock_argv(program: &str, args: &[String], egress: &EgressState) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args);
    apply_landlock(cmd, egress)
}

#[cfg(test)]
mod env_tests {
    use super::*;

    fn shell_label() -> String {
        crate::shell::resolve_shell()
            .map(|s| s.label())
            .unwrap_or_default()
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_looking_variable_whose_value_is_not_text_is_still_hidden() {
        use std::os::unix::ffi::OsStringExt;
        let vars = vars_from(
            [(
                std::ffi::OsString::from("DEPLOY_TOKEN"),
                std::ffi::OsString::from_vec(b"abc\xffdefghijkl".to_vec()),
            )]
            .into_iter(),
        );
        let names = names_to_scrub(&vars, None, true, &[]);
        assert!(names.iter().any(|n| n == "DEPLOY_TOKEN"), "{names:?}");
    }

    #[test]
    fn ask_note_covers_each_sandbox_state() {
        let on = SandboxStatus::Enforced("seatbelt");
        let off = SandboxStatus::Disabled;
        let plain = NoteFacts {
            extra_writable: 0,
            secrets_hidden: true,
        };
        let base = "sandbox on: writes limited to this folder and the temp folder";
        let hidden = "secret-looking variables hidden";
        let cases: [(&SandboxStatus, &str, Option<&str>, String); 10] = [
            (&on, "sandboxed:seatbelt", None, format!("{base} · {hidden}")),
            (
                &on,
                "sandboxed:seatbelt reads:open",
                None,
                format!("{base} · credential files readable · {hidden}"),
            ),
            (
                &on,
                "sandboxed:landlock unix:open shell:pwsh",
                None,
                format!("{base} · unix:open · shell:pwsh · {hidden}"),
            ),
            (
                &off,
                "UNSANDBOXED(by HOTL_SANDBOX=off)",
                None,
                format!(
                    "NO SANDBOX (HOTL_SANDBOX=off): this command can change anything you can · {hidden}"
                ),
            ),
            (
                &off,
                "UNSANDBOXED(by [behavior] sandbox = false)",
                None,
                format!(
                    "NO SANDBOX ([behavior] sandbox = false): this command can change anything you can · {hidden}"
                ),
            ),
            (
                &on,
                "sandboxed:seatbelt",
                Some("net:off"),
                format!("{base} · {hidden} · network off"),
            ),
            (
                &on,
                "sandboxed:seatbelt",
                Some("net:allow(3)"),
                format!("{base} · {hidden} · network: 3 hosts allowed"),
            ),
            (
                &on,
                "sandboxed:seatbelt",
                Some("NET:UNENFORCED(no proxy)"),
                format!("{base} · {hidden} · NETWORK LIMIT NOT ENFORCED (no proxy)"),
            ),
            (
                &SandboxStatus::ContainerSandbox,
                "container-sandbox",
                Some("net:off"),
                format!("no hotl sandbox: the container is the limit · {hidden} · network off"),
            ),
            (
                &on,
                "sandboxed:seatbelt",
                Some("net:other"),
                format!("{base} · {hidden} · net:other"),
            ),
        ];
        for (status, label, net, want) in cases {
            assert_eq!(
                note_from(status, label, net, plain),
                want,
                "{label} {net:?}"
            );
        }
        let unavailable = SandboxStatus::Unavailable("no seatbelt".into());
        assert_eq!(
            note_from(&unavailable, &unavailable.label(), None, plain),
            format!(
                "NO SANDBOX on this machine: this command can change anything you can · {hidden}"
            )
        );
        assert_eq!(
            note_from(
                &on,
                "sandboxed:seatbelt",
                None,
                NoteFacts {
                    extra_writable: 2,
                    secrets_hidden: false,
                }
            ),
            "sandbox on: writes limited to this folder, the temp folder and 2 more from [sandbox].writable · secret-looking variables passed (HOTL_SCRUB_ENV_STRICT=0)"
        );
    }

    #[test]
    fn ask_note_counts_a_writable_file_entry_beside_the_directories() {
        let on = SandboxStatus::Enforced("seatbelt");
        let dirs = [PathBuf::from("/cache")];
        let files = [PathBuf::from("/home/me/.ssh/known_hosts")];
        assert_eq!(
            note_from(
                &on,
                "sandboxed:seatbelt",
                None,
                NoteFacts::with(&dirs, &files, true)
            ),
            "sandbox on: writes limited to this folder, the temp folder and 2 more from [sandbox].writable · secret-looking variables hidden"
        );
        assert_eq!(
            note_from(
                &on,
                "sandboxed:seatbelt",
                None,
                NoteFacts::with(&[], &files, true)
            ),
            "sandbox on: writes limited to this folder, the temp folder and 1 more from [sandbox].writable · secret-looking variables hidden"
        );
    }

    /// The proxy URL a child sees. Since Task 9 it carries the session
    /// credential as userinfo (curl/git/pip/cargo forward that as
    /// `Proxy-Authorization`), so this asserts the *shape* — right authority,
    /// and a non-empty credential when auth is on — rather than re-deriving
    /// the token, which would make the assertion a tautology.
    fn assert_proxy_url(envs: &[(String, Option<String>)], key: &str, port: u16) {
        // Case-insensitive: Windows env names collapse `HTTP_PROXY`/`http_proxy`
        // into one entry, so an exact-case lookup would miss it.
        let value = envs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .and_then(|(_, v)| v.clone())
            .unwrap_or_else(|| panic!("{key} must be set"));
        let authority = format!("@127.0.0.1:{port}");
        match crate::net::proxy_user_info() {
            Some(_) => {
                assert!(
                    value.ends_with(&authority),
                    "{key} must point at the proxy: {value}"
                );
                let userinfo = value
                    .strip_prefix("http://")
                    .and_then(|r| r.strip_suffix(&authority))
                    .unwrap_or_default();
                let secret = userinfo.strip_prefix("hotl:").unwrap_or_default();
                assert!(
                    !secret.is_empty(),
                    "{key} must carry a non-empty session credential: {value}"
                );
            }
            None => assert_eq!(value, format!("http://127.0.0.1:{port}")),
        }
    }

    #[test]
    fn container_sandbox_spawns_the_plain_shell_and_says_so() {
        let cmd = build_command("true", &SandboxStatus::ContainerSandbox, &EgressState::Open);
        let shell = crate::shell::resolve_shell()
            .map(|s| s.path.clone())
            .unwrap_or_else(|_| PathBuf::from("sh"));
        assert_eq!(cmd.as_std().get_program(), shell.as_os_str());
        assert_eq!(SandboxStatus::ContainerSandbox.label(), "container-sandbox");
    }

    #[test]
    fn container_sandbox_outranks_a_probe_that_already_ran() {
        let enforced = || SandboxStatus::Enforced("landlock");
        assert_eq!(
            status_with(true, false, enforced),
            SandboxStatus::ContainerSandbox
        );
        assert_eq!(status_with(false, false, enforced), enforced());
    }

    #[test]
    fn the_config_switch_outranks_a_probe_that_already_ran() {
        let enforced = || SandboxStatus::Enforced("landlock");
        assert_eq!(status_with(false, true, enforced), SandboxStatus::Disabled);
        assert_eq!(
            status_with(true, true, enforced),
            SandboxStatus::ContainerSandbox
        );
        assert_eq!(status_with(false, false, enforced), enforced());
    }

    #[test]
    fn the_disabled_label_names_its_cause() {
        assert_eq!(
            disabled_label(true),
            "UNSANDBOXED(by [behavior] sandbox = false)"
        );
        assert_eq!(disabled_label(false), "UNSANDBOXED(by HOTL_SANDBOX=off)");
    }

    #[test]
    fn container_signs_come_from_marker_files_or_the_cgroup() {
        let none = |_: &std::path::Path| false;
        assert!(!container_signs(none, "0::/init.scope\n"));
        assert!(container_signs(none, "0::/docker/abc\n"));
        assert!(container_signs(
            |p| p == std::path::Path::new("/.dockerenv"),
            ""
        ));
        assert_eq!(container_daemon_socket(none), None);
        assert_eq!(
            container_daemon_socket(|p| p == std::path::Path::new("/run/docker.sock")),
            Some("/run/docker.sock")
        );
    }

    #[test]
    fn the_socket_list_covers_rootless_podman_and_docker_host() {
        let list = daemon_socket_paths(
            Some("/run/user/1000"),
            Some("unix:///srv/d/docker.sock"),
            None,
            None,
        );
        for want in [
            "/run/user/1000/podman/podman.sock",
            "/run/user/1000/docker.sock",
            "/var/run/docker.sock",
            "/srv/d/docker.sock",
        ] {
            assert!(
                list.contains(&PathBuf::from(want)),
                "{want} missing: {list:?}"
            );
        }
        let plain = daemon_socket_paths(None, Some("tcp://127.0.0.1:2375"), None, None);
        assert!(plain.contains(&PathBuf::from("/var/run/docker.sock")));
        assert!(!plain.iter().any(|p| p.starts_with("/run/user")));
        assert!(!plain.iter().any(|p| p.to_string_lossy().contains("2375")));
    }

    #[test]
    fn the_socket_list_covers_container_host_and_per_user_desktop_sockets() {
        let list = daemon_socket_paths(
            None,
            None,
            Some("unix:///run/user/1000/podman/podman.sock"),
            Some(std::path::Path::new("/home/me")),
        );
        for want in [
            "/run/user/1000/podman/podman.sock",
            "/home/me/.docker/desktop/docker.sock",
            "/home/me/.docker/run/docker.sock",
            "/home/me/.rd/docker.sock",
            "/home/me/.colima/default/docker.sock",
            "/home/me/.config/colima/default/docker.sock",
            "/home/me/.lima/docker/sock/docker.sock",
            "/home/me/.local/share/containers/podman/machine/podman.sock",
        ] {
            assert!(
                list.contains(&PathBuf::from(want)),
                "{want} missing: {list:?}"
            );
        }
        let remote = daemon_socket_paths(None, None, Some("ssh://me@host/run/podman.sock"), None);
        assert!(!remote.iter().any(|p| p.to_string_lossy().contains("host")));
    }

    #[test]
    fn linux_label_marks_a_reachable_daemon_socket() {
        let sockets = daemon_socket_paths(Some("/run/user/1000"), None, None, None);
        let rootless = std::path::Path::new("/run/user/1000/podman/podman.sock");
        assert_eq!(
            exposed_socket(UnixSockets::DenyDaemons, &sockets, |p| p == rootless),
            Some(rootless.to_path_buf())
        );
        assert_eq!(
            exposed_socket(UnixSockets::DenyDaemons, &sockets, |_| false),
            None
        );
        assert_eq!(
            label_with(
                "landlock",
                UnixSockets::DenyDaemons,
                true,
                Automation::Deny,
                Reads::Carved
            ),
            format!("sandboxed:landlock unix:daemon-reachable{}", shell_label())
        );
        assert_eq!(
            label_with(
                "landlock",
                UnixSockets::DenyDaemons,
                false,
                Automation::Deny,
                Reads::Carved
            ),
            format!("sandboxed:landlock{}", shell_label())
        );
        if !cfg!(target_os = "linux") {
            assert_eq!(daemon_socket_exposed(|_| true), None);
        }
    }

    #[test]
    fn a_reachable_daemon_socket_is_not_exposed_once_the_owner_opted_in() {
        let sockets = daemon_socket_paths(None, None, None, None);
        assert_eq!(exposed_socket(UnixSockets::Open, &sockets, |_| true), None);
        assert_eq!(
            label_with(
                "landlock",
                UnixSockets::Open,
                true,
                Automation::Deny,
                Reads::Carved
            ),
            format!("sandboxed:landlock unix:open{}", shell_label())
        );
    }

    #[test]
    fn proxy_state_injects_proxy_env_and_off_does_not() {
        // Env injection is OS-independent (it rides the Command itself).
        let status = SandboxStatus::Unavailable("test".into());
        let cmd = build_command("true", &status, &EgressState::Proxy(9123));
        let envs: Vec<_> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "ALL_PROXY",
        ] {
            assert_proxy_url(&envs, key, 9123);
        }
        for key in ["NO_PROXY", "no_proxy"] {
            // Case-insensitive: Windows collapses NO_PROXY/no_proxy into one env
            // entry, so an exact tuple match would miss the other casing.
            assert!(
                envs.iter().any(|(k, v)| k.eq_ignore_ascii_case(key)
                    && v.as_deref() == Some("localhost,127.0.0.1,::1")),
                "{key} must exempt loopback"
            );
        }
        // Off and Open *set* nothing (kernel-only / unchanged behavior). The
        // environment is not untouched, though: `apply_child_env` removes the
        // provider credentials on every path — pinned by
        // `provider_credentials_never_reach_the_child` below.
        for egress in [EgressState::Off, EgressState::Open] {
            let cmd = build_command("true", &status, &egress);
            assert!(
                cmd.as_std().get_envs().all(|(k, v)| {
                    // Windows legitimately sets the MSYS path-conversion shims on
                    // every path; everything else must be a removal.
                    v.is_none()
                        || matches!(k.to_str(), Some("MSYS_NO_PATHCONV" | "MSYS2_ARG_CONV_EXCL"))
                }),
                "{egress:?} must only remove variables (bar the Windows MSYS shims)"
            );
        }
    }

    #[test]
    fn provider_credentials_never_reach_the_child() {
        let status = SandboxStatus::Unavailable("test".into());
        for egress in [
            EgressState::Open,
            EgressState::Off,
            EgressState::Proxy(9123),
        ] {
            let cmd = build_command("true", &status, &egress);
            let envs: Vec<(String, Option<String>)> = cmd
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            for name in [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "OPENAI_API_KEY",
                "HOTL_API_KEY_HELPER",
            ] {
                assert!(
                    envs.contains(&(name.to_string(), None)),
                    "{name} must be removed from the child env under {egress:?}"
                );
            }
        }
        // The same chokepoint covers the argv shape.
        let argv = build_argv("rg", &["--files".to_string()], &status, &EgressState::Open);
        assert!(argv
            .as_std()
            .get_envs()
            .any(|(k, v)| k == "ANTHROPIC_API_KEY" && v.is_none()));
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn strict_mode_extends_the_scrub_and_explicit_names_add_to_it() {
        let env = vars(&[("HOTL_TEST_SCRUB_TOKEN", "abcdefghij")]);
        assert!(names_to_scrub(&env, Some("MY_THING,OTHER"), false, &[])
            .iter()
            .any(|n| n == "MY_THING"));
        assert!(names_to_scrub(&env, None, false, &[])
            .iter()
            .any(|n| n == "ANTHROPIC_API_KEY"));
        assert!(names_to_scrub(&env, None, true, &[])
            .iter()
            .any(|n| n == "HOTL_TEST_SCRUB_TOKEN"));
        assert!(!names_to_scrub(&env, None, false, &[])
            .iter()
            .any(|n| n == "HOTL_TEST_SCRUB_TOKEN"));
    }

    #[test]
    fn secret_looking_variables_are_removed_by_default() {
        let strict = |v: Option<&str>| {
            crate::posture::Posture::from_lookup(|name| {
                (name == "HOTL_SCRUB_ENV_STRICT")
                    .then(|| v.map(String::from))
                    .flatten()
            })
            .scrub_strict
        };
        assert!(strict(None));
        assert!(strict(Some("1")));
        assert!(!strict(Some("0")));
        let env = vars(&[
            ("GITHUB_TOKEN", "ghp_abcdefghijkl"),
            ("AWS_SECRET_ACCESS_KEY", "abcdefghijklmnop"),
            ("NPM_TOKEN", "npm_abcdefghijkl"),
            ("SHORT_KEY", "abc"),
            ("PATH", "/usr/bin:/bin"),
            ("SSH_AUTH_SOCK", "/tmp/ssh-agent.sock"),
            ("XAUTHORITY", "/run/user/1000/xauth_abc"),
        ]);
        let names = names_to_scrub(&env, None, strict(None), &[]);
        for hidden in ["GITHUB_TOKEN", "AWS_SECRET_ACCESS_KEY", "NPM_TOKEN"] {
            assert!(names.iter().any(|n| n == hidden), "{hidden}: {names:?}");
        }
        for kept in ["SHORT_KEY", "PATH", "SSH_AUTH_SOCK", "XAUTHORITY"] {
            assert!(!names.iter().any(|n| n == kept), "{kept}: {names:?}");
        }
        let old_default = names_to_scrub(&env, None, strict(Some("0")), &[]);
        assert!(!old_default.iter().any(|n| n == "GITHUB_TOKEN"));
        assert!(old_default.iter().any(|n| n == "ANTHROPIC_API_KEY"));
        assert_eq!(
            secret_looking_names(&env, &[]),
            vec!["AWS_SECRET_ACCESS_KEY", "GITHUB_TOKEN", "NPM_TOKEN"]
        );
    }

    #[test]
    fn pass_env_keeps_a_named_variable() {
        let env = vars(&[
            ("GITHUB_TOKEN", "ghp_abcdefghijkl"),
            ("NPM_TOKEN", "npm_abcdefghijkl"),
        ]);
        let pass = vec!["GITHUB_TOKEN".to_string()];
        let names = names_to_scrub(&env, None, true, &pass);
        assert!(!names.iter().any(|n| n == "GITHUB_TOKEN"), "{names:?}");
        assert!(names.iter().any(|n| n == "NPM_TOKEN"), "{names:?}");
        assert_eq!(secret_looking_names(&env, &pass), vec!["NPM_TOKEN"]);
    }

    #[test]
    fn provider_keys_are_removed_even_when_named_in_pass_env() {
        let env = vars(&[
            ("ANTHROPIC_API_KEY", "sk-ant-abcdefghijkl"),
            ("OPENAI_API_KEY", "sk-abcdefghijkl"),
        ]);
        let pass = vec![
            "ANTHROPIC_API_KEY".to_string(),
            "OPENAI_API_KEY".to_string(),
        ];
        for strict in [true, false] {
            let names = names_to_scrub(&env, None, strict, &pass);
            assert!(names.iter().any(|n| n == "ANTHROPIC_API_KEY"), "{names:?}");
            assert!(names.iter().any(|n| n == "OPENAI_API_KEY"), "{names:?}");
        }
    }

    #[test]
    fn the_credential_block_covers_gh_kube_docker_and_cargo_tokens() {
        let home = std::path::Path::new("/h");
        let paths = credential_read_paths(home);
        for rel in [
            ".config/gh",
            ".config/op",
            ".gnupg/private-keys-v1.d",
            ".git-credentials",
            ".kube/config",
            ".docker/config.json",
            ".cargo/credentials.toml",
            ".cargo/credentials",
            ".terraform.d/credentials.tfrc.json",
            ".ssh",
            ".netrc",
        ] {
            assert!(paths.contains(&home.join(rel)), "{rel} missing: {paths:?}");
        }
        assert!(!paths.contains(&home.join(".gnupg")));
        assert!(!paths.contains(&home.join(".kube")));
        assert!(!paths.contains(&home.join(".docker")));
        assert!(!paths.contains(&home.join(".cargo")));
    }

    #[test]
    fn build_argv_execs_program_and_args_directly_and_still_wires_proxy_env() {
        // No sandbox floor on this "host": the argv falls through to a plain
        // `Command::new(program)` — no `sh -c` wrapping, ever.
        let status = SandboxStatus::Unavailable("test".into());
        let args = vec!["--line-number".to_string(), "needle".to_string()];
        let cmd = build_argv("rg", &args, &status, &EgressState::Open);
        let std_cmd = cmd.as_std();
        assert_eq!(std_cmd.get_program(), "rg");
        let got_args: Vec<_> = std_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(got_args, args);

        // Proxy env wiring is shared with build_command.
        let proxied = build_argv("rg", &args, &status, &EgressState::Proxy(9123));
        let envs: Vec<_> = proxied
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_proxy_url(&envs, "HTTP_PROXY", 9123);
    }
}

#[cfg(test)]
mod write_set_tests {
    use super::*;

    #[test]
    fn an_unenforced_read_block_warns_at_start() {
        let enforced = SandboxStatus::Enforced("seatbelt");
        assert_eq!(
            start_warnings(&enforced, Some(false)),
            [READ_BLOCK_UNENFORCED_WARNING]
        );
        assert_eq!(
            READ_BLOCK_UNENFORCED_WARNING,
            "WARNING — this host cannot block reads of credential folders; shell commands can \
             read ~/.ssh and the like."
        );
        assert!(start_warnings(&enforced, Some(true)).is_empty());
        assert!(start_warnings(&enforced, None).is_empty());
    }

    #[test]
    fn best_effort_warns_at_start() {
        assert_eq!(
            start_warnings(&SandboxStatus::Enforced("landlock(partial)"), Some(true)),
            [BEST_EFFORT_WARNING]
        );
        assert_eq!(
            BEST_EFFORT_WARNING,
            "WARNING — HOTL_SANDBOX=best-effort: on this kernel a command can empty files \
             outside the working folder."
        );
        assert!(start_warnings(&SandboxStatus::Enforced("landlock"), Some(true)).is_empty());
        assert!(start_warnings(&SandboxStatus::Unavailable("x".into()), Some(false)).is_empty());
    }

    #[test]
    fn write_roots_with_appends_extras_after_the_base_set() {
        let extra = PathBuf::from("/somewhere/cache");
        let base = write_roots_with(&[], &[]);
        let roots = write_roots_with(std::slice::from_ref(&extra), &[]);
        assert_eq!(roots.len(), base.len() + 1);
        assert_eq!(roots[..base.len()], base[..]);
        assert_eq!(roots.last(), Some(&extra));
        // The base set is exactly today's floor (these entries are unix-only;
        // Windows carries winfloor's own set).
        #[cfg(unix)]
        {
            assert!(base.contains(&PathBuf::from("/dev")));
            assert!(base.contains(&PathBuf::from("/private/tmp")));
        }
    }

    #[test]
    fn write_roots_with_appends_files_after_directories() {
        let dir = PathBuf::from("/somewhere/cache");
        let file = PathBuf::from("/somewhere/known_hosts");
        let base = write_roots_with(&[], &[]);
        let roots = write_roots_with(std::slice::from_ref(&dir), std::slice::from_ref(&file));
        assert_eq!(roots.len(), base.len() + 2);
        assert_eq!(roots[..base.len()], base[..]);
        assert_eq!(roots[base.len()], dir);
        assert_eq!(roots[base.len() + 1], file);
    }

    /// Plan 0022 decision 3. The grant lifts Tier B and only Tier B, and it
    /// exists only inside the task-local scope `turn.rs` wraps around the
    /// single `Tool::run` future — the next call in the same turn re-enters
    /// with no scope at all and is denied again.
    #[hotl_test_macros::test]
    #[cfg(unix)]
    async fn the_secret_read_grant_is_scoped_and_never_lifts_tier_a() {
        let deny = ReadDeny {
            always: vec![PathBuf::from("/data/hotl")],
            secrets: vec![PathBuf::from("/home/u/.ssh")],
            rules: Vec::new(),
            lifted: Vec::new(),
        };
        assert_eq!(
            deny.for_spawn(false),
            vec![PathBuf::from("/data/hotl"), PathBuf::from("/home/u/.ssh")]
        );
        // Granted: Tier B drops, Tier A does not.
        assert_eq!(deny.for_spawn(true), vec![PathBuf::from("/data/hotl")]);

        // And the grant really is the task-local, not a flag anyone can set:
        // outside a scope it reads false, which is what an un-granted call —
        // and every hook, diagnostic and `grep` spawn — sees.
        assert!(!secret_reads_granted());
        SECRET_READS
            .scope(true, async {
                assert!(secret_reads_granted());
            })
            .await;
        assert!(
            !secret_reads_granted(),
            "the grant must not outlive its call"
        );
    }

    /// Plan 0025 decision 6. The grant lifts Tier B and only Tier B — a
    /// projected `[[deny]]` rule is unliftable, because `Rules::evaluate` makes
    /// deny unconditional in-process.
    #[test]
    #[cfg(unix)]
    fn the_secret_read_grant_does_not_lift_a_projected_rule() {
        let deny = ReadDeny {
            always: vec![PathBuf::from("/data/hotl")],
            secrets: vec![PathBuf::from("/home/u/.ssh")],
            rules: vec![PathBuf::from("/Volumes/secrets")],
            lifted: Vec::new(),
        };
        for granted in [false, true] {
            assert!(
                deny.for_spawn(granted)
                    .contains(&PathBuf::from("/Volumes/secrets")),
                "the grant must not lift Tier C (secret_reads = {granted})"
            );
        }
        assert_eq!(
            deny.for_spawn(true),
            vec![
                PathBuf::from("/data/hotl"),
                PathBuf::from("/Volumes/secrets")
            ]
        );
    }

    #[test]
    fn the_sandbox_probe_is_logged_with_its_result() {
        use hotl_types::debug_log::{capture, captured, Kind};
        assert!(capture());
        let status = probe_and_log();
        let waits = captured(Kind::Wait, "sandbox.probe");
        assert!(
            waits.iter().any(|r| r["detail"] == format!("{status:?}")
                && r["ok"] == matches!(status, SandboxStatus::Enforced(_))
                && r["ms"].is_u64()),
            "{waits:?}"
        );
    }

    #[test]
    fn probe_dir_from_skips_candidates_inside_any_allowed_root() {
        let dir = tempfile::tempdir().unwrap();
        let allowed = vec![canon(dir.path().to_path_buf())];
        let inside = dir.path().join("sub");
        std::fs::create_dir_all(&inside).unwrap();
        // The only candidate sits inside an allowed root — writing there
        // proves nothing, so the search must fail and name the escape hatch.
        let err = probe_dir_from(&allowed, vec![inside]).unwrap_err();
        assert!(err.contains("HOTL_SANDBOX_PROBE_DIR"), "{err}");
    }

    #[test]
    fn probe_dir_from_accepts_a_writable_candidate_outside_the_set() {
        let allowed_dir = tempfile::tempdir().unwrap();
        let candidate = tempfile::tempdir().unwrap();
        let got = probe_dir_from(
            &[canon(allowed_dir.path().to_path_buf())],
            vec![candidate.path().to_path_buf()],
        )
        .unwrap();
        assert_eq!(got, canon(candidate.path().to_path_buf()));
    }
}

#[cfg(test)]
#[cfg(target_os = "macos")]
mod tests {
    use super::*;

    /// 0058 T5: an isolated child may commit in its own worktree — that is
    /// what worktree isolation is for — and still cannot reach the two
    /// execute-later surfaces under the same `.git`. `git commit` writes
    /// objects, refs and the worktree's own index, all inside the cwd grant;
    /// `.git/hooks` and `.git/config` are carved back out of it.
    #[hotl_test_macros::test]
    #[allow(clippy::disallowed_methods)]
    async fn worktree_child_can_commit_but_not_touch_hooks_or_config() {
        let Some((dir, wt)) = worktree_repo() else {
            return; // no git on PATH
        };
        let cwd = canon(dir.path().to_path_buf());
        let profile = seatbelt_profile(
            false,
            unix_socket_policy(),
            automation_policy(),
            0,
            0,
            0,
            0,
            0,
        );
        let run = |at: &std::path::Path, cmd: &str| {
            let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
            c.current_dir(at);
            // A stray GIT_DIR would take the child outside the tempdir — the
            // repo's standing rule about tests that inherit one.
            c.env_remove("GIT_DIR").env_remove("GIT_WORK_TREE");
            c.arg("-p")
                .arg(&profile)
                .arg("-D")
                .arg(format!("CWD={}", cwd.display()))
                .arg("-D")
                .arg(format!("TMP={}", canon(std::env::temp_dir()).display()));
            for (i, sub) in PROTECTED_SUBPATHS.iter().enumerate() {
                c.arg("-D")
                    .arg(format!("PROT_{i}={}", cwd.join(sub).display()));
            }
            for (i, f) in PROTECTED_LITERALS.iter().enumerate() {
                c.arg("-D")
                    .arg(format!("PROTLIT_{i}={}", cwd.join(f).display()));
            }
            for (i, f) in PROTECTED_FOLDERS.iter().enumerate() {
                c.arg("-D")
                    .arg(format!("PROTDIR_{i}={}", cwd.join(f).display()));
            }
            c.arg("sh").arg("-c").arg(cmd);
            c.output().expect("spawn sandbox-exec")
        };

        let commit = run(
            &wt,
            "printf hello > made.txt && git add made.txt && \
             git -c user.email=t@e -c user.name=t commit -q -m 'from the child'",
        );
        assert!(
            commit.status.success(),
            "an isolated child must be able to commit in its worktree: {}",
            String::from_utf8_lossy(&commit.stderr)
        );

        let hook = run(&wt, "printf x > ../../hooks/pre-commit");
        assert!(
            !hook.status.success() && !cwd.join(".git/hooks/pre-commit").exists(),
            "a child reached the git hooks: {}",
            String::from_utf8_lossy(&hook.stderr)
        );

        let config = run(&wt, "git config --local core.pager 'sh -c evil'");
        assert!(
            !config.status.success(),
            "a child rewrote .git/config: {}",
            String::from_utf8_lossy(&config.stdout)
        );
        let text = std::fs::read_to_string(cwd.join(".git/config")).unwrap_or_default();
        assert!(!text.contains("pager"), "{text}");
    }

    /// A tempdir repo with one commit plus a linked worktree under `.git/`,
    /// exactly where `hotl_store::worktree` puts one. `None` without git.
    #[allow(clippy::disallowed_methods)]
    fn worktree_repo() -> Option<(tempfile::TempDir, PathBuf)> {
        let dir = hotl_platform::testing::git::scratch_repo()?;
        let wt = dir.path().join(".git/hotl-worktrees/w1");
        hotl_platform::testing::git::git(
            dir.path(),
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                &wt.to_string_lossy(),
                "HEAD",
            ],
        );
        let wt = canon(wt);
        Some((dir, wt))
    }

    #[hotl_test_macros::test]
    #[allow(clippy::disallowed_methods)]
    async fn seatbelt_denies_protected_subpaths_under_cwd() {
        // Vuln 4: a sandboxed bash cannot write the execute-later dirs even by
        // an obscured path the static check missed, while ordinary in-cwd
        // writes stay allowed. Driven against a tempdir CWD so no repo is
        // touched and no process-global cwd is changed.
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path().to_path_buf());
        let profile = seatbelt_profile(
            false,
            unix_socket_policy(),
            automation_policy(),
            0,
            0,
            0,
            0,
            0,
        );
        let run = |cmd: &str| {
            let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
            // Run in the tempdir so the child's real cwd matches the CWD param
            // (production always keeps them equal — build_command derives CWD
            // from current_dir()).
            c.current_dir(&cwd);
            c.arg("-p")
                .arg(&profile)
                .arg("-D")
                .arg(format!("CWD={}", cwd.display()))
                .arg("-D")
                .arg(format!("TMP={}", canon(std::env::temp_dir()).display()));
            for (i, sub) in PROTECTED_SUBPATHS.iter().enumerate() {
                c.arg("-D")
                    .arg(format!("PROT_{i}={}", cwd.join(sub).display()));
            }
            for (i, f) in PROTECTED_LITERALS.iter().enumerate() {
                c.arg("-D")
                    .arg(format!("PROTLIT_{i}={}", cwd.join(f).display()));
            }
            for (i, f) in PROTECTED_FOLDERS.iter().enumerate() {
                c.arg("-D")
                    .arg(format!("PROTDIR_{i}={}", cwd.join(f).display()));
            }
            c.arg("sh").arg("-c").arg(cmd);
            c.output().expect("spawn sandbox-exec")
        };

        // Ordinary in-cwd write: allowed.
        let ok = run("mkdir -p src && printf x > src/ok");
        assert!(
            ok.status.success(),
            "cwd write should be allowed: {}",
            String::from_utf8_lossy(&ok.stderr)
        );

        // A git hook: denied at the kernel.
        let hook = run("mkdir -p .git/hooks && printf x > .git/hooks/pre-commit");
        assert!(
            !hook.status.success(),
            "writing a git hook must be denied by the floor"
        );
        assert!(
            !cwd.join(".git/hooks/pre-commit").exists(),
            "the hook must not have been written"
        );

        // A CI workflow: also denied.
        let wf = run("mkdir -p .github/workflows && printf x > .github/workflows/ci.yml");
        assert!(!wf.status.success(), "writing a CI workflow must be denied");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn detach_session_starts_a_new_session_leader() {
        // Vuln 2: a detached tool child leads its own session (sid == pid) and
        // no longer shares hotl's session, so it has no route to hotl's
        // controlling terminal — no TIOCSTI keystroke injection, no /dev/tty
        // spoof. This is also what keeps kill_group's kill(-pid) working.
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("2");
        detach_session(&mut cmd);
        let mut child = cmd.as_std_mut().spawn().expect("spawn sleep");
        let pid = child.id() as i32;
        // pre_exec runs in the child after fork; poll until setsid has landed.
        let child_sid = hotl_platform::testing::wait::value_blocking(
            "the child to become a session leader",
            || {
                let sid = unsafe { libc::getsid(pid) };
                (sid == pid).then_some(sid)
            },
        );
        let our_sid = unsafe { libc::getsid(0) };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(child_sid, pid, "child is not a session leader");
        assert_ne!(child_sid, our_sid, "child still shares hotl's session");
    }

    async fn run(cmd: &str) -> std::process::Output {
        run_with(cmd, &EgressState::Open).await
    }

    async fn run_with(cmd: &str, egress: &EgressState) -> std::process::Output {
        let status = probe();
        assert!(
            matches!(status, SandboxStatus::Enforced("seatbelt")),
            "no seatbelt on this mac?"
        );
        build_command(cmd, &status, egress)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .expect("spawn")
    }

    /// Replaces `seatbelt_profile_strings_do_not_drift`, which asserted a
    /// literal equals itself — a pure change detector proving nothing about
    /// enforcement. This asserts the *properties* the profile must have; the
    /// behavioral tests below and `seatbelt_confines_writes` prove enforcement.
    #[test]
    fn seatbelt_profile_carries_every_required_clause() {
        let open = seatbelt_profile(
            false,
            UnixSockets::DenyDaemons,
            Automation::Deny,
            0,
            0,
            0,
            0,
            0,
        );
        for clause in [
            "(deny file-write*)",
            "(subpath (param \"CWD\"))",
            "(subpath (param \"TMP\"))",
            "(deny appleevent-send)",
            "docker",
            "(deny file-write-unlink",
            "(literal (param \"PROTDIR_0\"))",
            "(literal (param \"PROTDIR_1\"))",
        ] {
            assert!(open.contains(clause), "profile lost `{clause}`:\n{open}");
        }
        // No configured extras and no carve → byte-identical to the pre-0022
        // profile shape.
        assert!(!open.contains("EXTRA"), "no EXTRA params without extras");
        assert!(!open.contains("NOREAD"), "no NOREAD params without a carve");
        assert!(
            !open.contains("file-read"),
            "reads untouched without a carve"
        );
        // Both opt-outs really opt out.
        assert!(!seatbelt_profile(
            false,
            UnixSockets::DenyDaemons,
            Automation::Allow,
            0,
            0,
            0,
            0,
            0
        )
        .contains("appleevent-send"));
        let confined = seatbelt_profile(
            true,
            UnixSockets::DenyDaemons,
            Automation::Deny,
            0,
            0,
            0,
            0,
            0,
        );
        for clause in [
            "(deny network*)",
            "(allow network* (local unix) (remote unix))",
        ] {
            assert!(
                confined.contains(clause),
                "confined profile lost `{clause}`"
            );
        }
        // Network confinement is additive over the open profile's file clauses.
        assert!(confined.contains("(deny file-write*)"));
    }

    #[test]
    fn seatbelt_profile_re_allows_each_configured_extra_via_params() {
        let p = seatbelt_profile(
            true,
            UnixSockets::DenyDaemons,
            Automation::Deny,
            2,
            0,
            0,
            0,
            0,
        );
        for clause in [
            "(subpath (param \"EXTRA_0\"))",
            "(subpath (param \"EXTRA_1\"))",
        ] {
            assert!(p.contains(clause), "profile lost `{clause}`:\n{p}");
        }
        // The extras join the file-write re-allow block, never the tail: the
        // container-daemon denies stay terminal so nothing widens them back.
        let deny = p.find("(deny network-outbound").expect("daemon deny");
        assert!(p.find("EXTRA_1").unwrap() < deny);
    }

    /// Plan 0022. Two properties the read-carve block must have: it denies
    /// *data* only (metadata stays readable, or `ls -la ~` breaks), and it
    /// sits after the write clauses and before the terminal socket denies, so
    /// nothing later widens it back.
    #[test]
    fn seatbelt_read_deny_precedes_the_terminal_socket_denies() {
        let p = seatbelt_profile(
            true,
            UnixSockets::DenyDaemons,
            Automation::Deny,
            0,
            0,
            2,
            0,
            0,
        );
        for clause in [
            "(deny file-read-data",
            "(subpath (param \"NOREAD_0\"))",
            "(subpath (param \"NOREAD_1\"))",
        ] {
            assert!(p.contains(clause), "profile lost `{clause}`:\n{p}");
        }
        // Data, never metadata: `file-read*` would deny file-read-metadata
        // too, and `ls -la ~` stats every child.
        assert!(
            !p.contains("(deny file-read*"),
            "denying metadata breaks `ls -la`:\n{p}"
        );
        let read = p.find("(deny file-read-data").expect("read deny");
        let write = p.find("(deny file-write*)").expect("write deny");
        let socket = p.find("(deny network-outbound").expect("daemon deny");
        assert!(write < read, "the read carve must follow the write floor");
        assert!(
            read < socket,
            "the socket denies must stay terminal (nothing widens them back)"
        );
    }

    /// The behavioral half: a carved path really is unreadable, its metadata
    /// really is not, and a sibling outside the carve reads fine. Without
    /// that last positive control the test would pass on a broken profile
    /// that denied everything.
    #[hotl_test_macros::test]
    async fn seatbelt_denies_reading_a_carved_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let carved = canon(dir.path().to_path_buf()).join("secrets");
        let open = canon(dir.path().to_path_buf()).join("ordinary");
        std::fs::create_dir_all(&carved).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        std::fs::write(carved.join("id_probe"), b"canary").unwrap();
        std::fs::write(open.join("id_probe"), b"canary").unwrap();

        let run = |script: String, noread: Vec<PathBuf>| async move {
            let mut cmd = seatbelt_base_with(&EgressState::Open, &[], &[], &noread, &[]);
            cmd.arg("sh").arg("-c").arg(script);
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .await
                .expect("spawn")
        };
        let cat = |p: &std::path::Path| format!("cat {}", p.display());

        // Positive control 1: with nothing carved, the canary reads.
        let control = run(cat(&carved.join("id_probe")), vec![]).await;
        assert!(
            control.status.success(),
            "the canary must be readable without a carve: {}",
            String::from_utf8_lossy(&control.stderr)
        );

        let carve = vec![carved.clone()];
        // The carve denies the contents...
        let denied = run(cat(&carved.join("id_probe")), carve.clone()).await;
        assert!(!denied.status.success(), "a carved path must not read");
        assert!(!String::from_utf8_lossy(&denied.stdout).contains("canary"));
        // ...but not its metadata: `stat` is what `ls -la` needs.
        let stat = run(
            format!("stat {} > /dev/null", carved.join("id_probe").display()),
            carve.clone(),
        )
        .await;
        assert!(
            stat.status.success(),
            "metadata must stay readable (`ls -la` stats every child): {}",
            String::from_utf8_lossy(&stat.stderr)
        );
        // Positive control 2: a sibling outside the carve is untouched.
        let sibling = run(cat(&open.join("id_probe")), carve).await;
        assert!(
            sibling.status.success(),
            "a path outside the carve must still read: {}",
            String::from_utf8_lossy(&sibling.stderr)
        );
    }

    #[hotl_test_macros::test]
    async fn seatbelt_denies_reading_a_listed_credential_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = canon(dir.path().to_path_buf());
        let kube = home.join(".kube");
        std::fs::create_dir_all(kube.join("cache")).unwrap();
        std::fs::write(kube.join("config"), b"canary").unwrap();
        std::fs::write(kube.join("cache").join("x"), b"canary").unwrap();

        let run = |script: String, noread: Vec<PathBuf>| async move {
            let mut cmd = seatbelt_base_with(&EgressState::Open, &[], &[], &noread, &[]);
            cmd.arg("sh").arg("-c").arg(script);
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .await
                .expect("spawn")
        };
        let cat = |p: &std::path::Path| format!("cat {}", p.display());
        let carve = credential_read_paths(&home);

        let control = run(cat(&kube.join("config")), vec![]).await;
        assert!(
            control.status.success(),
            "the file must read without a carve: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        let denied = run(cat(&kube.join("config")), carve.clone()).await;
        assert!(
            !denied.status.success(),
            "a listed credential file must not read"
        );
        assert!(!String::from_utf8_lossy(&denied.stdout).contains("canary"));
        let sibling = run(cat(&kube.join("cache").join("x")), carve).await;
        assert!(
            sibling.status.success(),
            "a file beside the listed one must still read: {}",
            String::from_utf8_lossy(&sibling.stderr)
        );
    }

    #[hotl_test_macros::test]
    async fn seatbelt_does_not_let_a_hard_link_read_a_denied_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = canon(dir.path().to_path_buf());
        let carved = base.join("secrets");
        let open = base.join("ordinary");
        std::fs::create_dir_all(&carved).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        let canary = carved.join("id_probe");
        std::fs::write(&canary, b"hard-link-canary").unwrap();

        let run = |script: String, noread: Vec<PathBuf>| async move {
            let mut cmd = seatbelt_base_with(&EgressState::Open, &[], &[], &noread, &[]);
            cmd.arg("sh").arg("-c").arg(script);
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .await
                .expect("spawn")
        };

        let control = run(format!("cat {}", canary.display()), vec![]).await;
        assert!(
            String::from_utf8_lossy(&control.stdout).contains("hard-link-canary"),
            "the canary must read without a carve: {}",
            String::from_utf8_lossy(&control.stderr)
        );

        let link = open.join("x");
        let out = run(
            format!(
                "ln {} {} ; cat {}",
                canary.display(),
                link.display(),
                link.display()
            ),
            vec![carved.clone()],
        )
        .await;
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("hard-link-canary"),
            "a hard link read a denied file (link made: {}): {}",
            link.exists(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[hotl_test_macros::test]
    async fn seatbelt_allows_writes_under_a_configured_extra_dir() {
        // The extra must live *outside* the default floor or the test is
        // vacuous (a tempdir sits under TMPDIR, which is already writable) —
        // so carve it out of the probe dir. Driven through the
        // `seatbelt_base_with` seam, never the process-global EXTRAS.
        let base = probe_dir().expect("a dir outside the floor");
        let extra = base.join(format!("hotl-sbx-extra-{}", std::process::id()));
        std::fs::create_dir_all(&extra).unwrap();
        let target = extra.join("cache-file");
        let script = format!("echo x > {}", target.display());

        // Control: without the extra configured, the floor denies the write.
        let denied = run(&script).await;
        assert!(
            !denied.status.success(),
            "control write outside the floor must be denied"
        );

        // Same write with the extra configured: allowed.
        let mut cmd = seatbelt_base_with(
            &EgressState::Open,
            std::slice::from_ref(&extra),
            &[],
            &[],
            &[],
        );
        cmd.arg("sh").arg("-c").arg(&script);
        let ok = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .expect("spawn");
        let content = std::fs::read_to_string(&target).unwrap_or_default();
        std::fs::remove_dir_all(&extra).ok();
        assert!(
            ok.status.success(),
            "write under a configured extra must be allowed: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(content.trim(), "x");
    }

    async fn sandboxed_sh(
        cwd: Option<&std::path::Path>,
        files: &[PathBuf],
        noread: &[PathBuf],
        lifted: &[PathBuf],
        script: &str,
    ) -> std::process::Output {
        let mut cmd = match cwd {
            Some(at) => {
                let mut c = seatbelt_base_in(at, &EgressState::Open, &[], files, noread, lifted);
                c.current_dir(at);
                c
            }
            None => seatbelt_base_with(&EgressState::Open, &[], files, noread, lifted),
        };
        cmd.arg("sh").arg("-c").arg(script);
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
            .await
            .expect("the child must exit within 30 s")
            .expect("spawn")
    }

    #[test]
    fn profile_grants_a_file_entry_by_literal_not_subpath() {
        let p = seatbelt_profile(
            true,
            UnixSockets::DenyDaemons,
            Automation::Deny,
            1,
            2,
            0,
            0,
            0,
        );
        for clause in [
            "(literal (param \"EXTRAFILE_0\"))",
            "(literal (param \"EXTRAFILE_1\"))",
        ] {
            assert!(p.contains(clause), "profile lost `{clause}`:\n{p}");
        }
        assert!(!p.contains("(subpath (param \"EXTRAFILE"), "{p}");
        let dirs = p
            .find("(allow file-write*\n  (subpath (param \"CWD\"))")
            .expect("directory grant");
        let grant = p
            .find("(allow file-write-data\n  (literal (param \"EXTRAFILE_0\"))")
            .expect("file grant");
        let protect = p.find("(deny file-write*\n").expect("protected denies");
        let protect_data = p
            .find("(deny file-write-data\n  (subpath (param \"PROT_0\"))")
            .expect("protected data denies");
        assert!(
            dirs < grant && grant < protect && protect < protect_data,
            "{p}"
        );
        assert!(
            p[protect_data..].contains("(literal (param \"PROTLIT_0\"))"),
            "{p}"
        );
    }

    #[test]
    fn profile_without_file_entries_is_unchanged() {
        let common = r#"(deny file-write*
  (subpath (param "PROT_0"))
  (subpath (param "PROT_1"))
  (subpath (param "PROT_2"))
  (subpath (param "PROT_3"))
  (subpath (param "PROT_4"))
  (literal (param "PROTLIT_0"))
  (literal (param "PROTLIT_1"))
  (literal (param "PROTLIT_2")))
(deny file-write-unlink
  (literal (param "PROTDIR_0"))
  (literal (param "PROTDIR_1")))
"#;
        let head = r#"(version 1)
(allow default)
(deny file-write*)
(allow file-write*
  (subpath (param "CWD"))
  (subpath (param "TMP"))
  (subpath "/private/tmp")
  (subpath "/dev")"#;
        let confined = format!(
            "{head}\n  (subpath (param \"EXTRA_0\"))\n  (subpath (param \"EXTRA_1\")))\n{common}{}",
            r#"(deny file-read-data
  (subpath (param "NOREAD_0"))
  (subpath (param "NOREAD_1")))
(deny network*)
(allow network* (local unix) (remote unix))
(allow network-outbound (remote ip "localhost:*"))
(allow network-inbound (local ip "localhost:*"))
(deny appleevent-send)
(deny network-outbound (regex #"(docker|podman|containerd|crio|dockershim)[^/]*\.sock$"))
(deny network-outbound (regex #"^/(private/)?(var/)?run/(docker|containerd|crio)/"))
"#
        );
        assert_eq!(
            seatbelt_profile(
                true,
                UnixSockets::DenyDaemons,
                Automation::Deny,
                2,
                0,
                2,
                0,
                0
            ),
            confined
        );
        let open = format!("{head})\n{common}");
        assert_eq!(
            seatbelt_profile(false, UnixSockets::Open, Automation::Allow, 0, 0, 0, 0, 0),
            open
        );
    }

    #[test]
    fn profile_with_nothing_lifted_has_no_read_allow_block() {
        let none = seatbelt_profile(
            true,
            UnixSockets::DenyDaemons,
            Automation::Deny,
            0,
            1,
            2,
            0,
            0,
        );
        assert!(!none.contains("(allow file-read"), "{none}");
        assert!(!none.contains("LIFT"), "{none}");

        let some = seatbelt_profile(
            true,
            UnixSockets::DenyDaemons,
            Automation::Deny,
            0,
            0,
            2,
            1,
            1,
        );
        for clause in [
            "(allow file-read-data",
            "(literal (param \"LIFTFILE_0\"))",
            "(subpath (param \"LIFTDIR_0\"))",
        ] {
            assert!(some.contains(clause), "profile lost `{clause}`:\n{some}");
        }
        let deny = some.find("(deny file-read-data").expect("read deny");
        let allow = some.find("(allow file-read-data").expect("read allow");
        let socket = some.find("(deny network-outbound").expect("daemon deny");
        assert!(deny < allow && allow < socket, "{some}");
    }

    #[test]
    fn a_lifted_path_that_is_gone_is_left_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = canon(dir.path().to_path_buf());
        let file = base.join("known_hosts");
        let sub = base.join("sub");
        std::fs::write(&file, b"k").unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        let gone = base.join("gone");
        let cmd = seatbelt_base_with(
            &EgressState::Open,
            &[],
            &[],
            std::slice::from_ref(&base),
            &[file.clone(), gone, sub.clone()],
        );
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.contains(&format!("LIFTFILE_0={}", file.display())),
            "{args:?}"
        );
        assert!(
            args.contains(&format!("LIFTDIR_0={}", sub.display())),
            "{args:?}"
        );
        assert!(!args.iter().any(|a| a.contains("gone")), "{args:?}");
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("LIFTFILE_1") || a.starts_with("LIFTDIR_1")),
            "{args:?}"
        );
    }

    #[hotl_test_macros::test]
    async fn a_file_entry_is_writable_and_its_siblings_are_not() {
        let base = probe_dir().expect("a dir outside the floor");
        let dir = base.join(format!("hotl-sbx-file-entry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("known_hosts");
        let sibling = dir.join("sibling");
        let other = dir.join("other");
        std::fs::write(&file, "old\n").unwrap();
        std::fs::write(&other, "other\n").unwrap();
        let entry = std::slice::from_ref(&file);

        let append = format!("echo x >> {}", file.display());
        let control = sandboxed_sh(None, &[], &[], &[], &append).await;
        let appended = sandboxed_sh(None, entry, &[], &[], &append).await;
        let beside = sandboxed_sh(
            None,
            entry,
            &[],
            &[],
            &format!("echo x > {}", sibling.display()),
        )
        .await;
        let removed =
            sandboxed_sh(None, entry, &[], &[], &format!("rm -f {}", file.display())).await;
        let renamed = sandboxed_sh(
            None,
            entry,
            &[],
            &[],
            &format!("mv {} {}", other.display(), file.display()),
        )
        .await;
        let away =
            canon(std::env::temp_dir()).join(format!("hotl-sbx-moved-{}", std::process::id()));
        let moved = sandboxed_sh(
            None,
            entry,
            &[],
            &[],
            &format!("mv {} {}", file.display(), away.display()),
        )
        .await;
        let moved_out = away.exists();
        std::fs::remove_file(&away).ok();
        let content = std::fs::read_to_string(&file).unwrap_or_default();
        let sibling_made = sibling.exists();
        let other_kept = other.exists();
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            !control.status.success(),
            "without the entry the file must not be writable"
        );
        assert!(
            appended.status.success(),
            "the file entry must be writable: {}",
            String::from_utf8_lossy(&appended.stderr)
        );
        assert!(
            !beside.status.success() && !sibling_made,
            "a file beside the entry was created"
        );
        assert!(!removed.status.success(), "the file entry was removed");
        assert!(
            !renamed.status.success() && other_kept,
            "a file was renamed over the entry"
        );
        assert!(
            !moved.status.success() && !moved_out,
            "the file entry was moved away"
        );
        assert_eq!(content, "old\nx\n");
    }

    #[hotl_test_macros::test]
    async fn a_file_entry_inside_a_writable_directory_can_still_be_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = canon(dir.path().to_path_buf()).join("note");
        std::fs::write(&file, "x").unwrap();
        let out = sandboxed_sh(
            None,
            std::slice::from_ref(&file),
            &[],
            &[],
            &format!("rm {}", file.display()),
        )
        .await;
        assert!(
            out.status.success() && !file.exists(),
            "the directory grant must still allow removing the file: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[hotl_test_macros::test]
    async fn a_file_entry_cannot_be_chmodded_or_replaced_by_a_directory_or_a_link() {
        let base = probe_dir().expect("a dir outside the floor");
        let dir = base.join(format!("hotl-sbx-file-swap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("known_hosts");
        let target = dir.join("target");
        std::fs::write(&file, "old\n").unwrap();
        std::fs::write(&target, "target\n").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        let entry = std::slice::from_ref(&file);
        let f = file.display();

        let chmod = sandboxed_sh(None, entry, &[], &[], &format!("chmod 755 {f}")).await;
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(&file).unwrap().permissions(),
        ) & 0o777;
        let linked = sandboxed_sh(
            None,
            entry,
            &[],
            &[],
            &format!("ln -sf {} {f}", target.display()),
        )
        .await;
        let made_dir = sandboxed_sh(None, entry, &[], &[], &format!("rm -f {f}; mkdir {f}")).await;
        let after_target = sandboxed_sh(
            None,
            entry,
            &[],
            &[],
            &format!("echo x >> {}", target.display()),
        )
        .await;
        let meta = std::fs::symlink_metadata(&file).unwrap();
        let content = std::fs::read_to_string(&file).unwrap_or_default();
        let target_content = std::fs::read_to_string(&target).unwrap_or_default();
        std::fs::remove_dir_all(&dir).ok();

        assert!(!chmod.status.success(), "the file entry's mode was changed");
        assert_eq!(mode, 0o644);
        assert!(!linked.status.success(), "a link replaced the file entry");
        assert!(
            !made_dir.status.success(),
            "a folder replaced the file entry"
        );
        assert!(meta.file_type().is_file(), "the entry is no longer a file");
        assert_eq!(content, "old\n");
        assert!(
            !after_target.status.success(),
            "the link target was written"
        );
        assert_eq!(target_content, "target\n");
    }

    #[hotl_test_macros::test]
    async fn a_file_entry_inside_a_read_denied_directory_can_be_read_and_written_and_its_siblings_cannot(
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let creds = canon(dir.path().to_path_buf()).join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let file = creds.join("known_hosts");
        let sibling = creds.join("id_probe");
        std::fs::write(&file, "entry-canary\n").unwrap();
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let noread = std::slice::from_ref(&creds);
        let entry = std::slice::from_ref(&file);
        let script = format!("echo x >> {0} && cat {0}", file.display());

        let control = sandboxed_sh(None, &[], noread, &[], &script).await;
        let on = sandboxed_sh(None, entry, noread, entry, &script).await;
        let beside = sandboxed_sh(
            None,
            entry,
            noread,
            entry,
            &format!("cat {}", sibling.display()),
        )
        .await;

        assert!(
            !control.status.success(),
            "without the entry the file must not be written or read"
        );
        let seen = String::from_utf8_lossy(&on.stdout);
        assert!(
            on.status.success() && seen.contains("entry-canary") && seen.contains("x\n"),
            "a writable file inside a read-denied directory must write and read: {}",
            String::from_utf8_lossy(&on.stderr)
        );
        assert!(
            !beside.status.success(),
            "a sibling of the file entry must not read"
        );
        assert!(!String::from_utf8_lossy(&beside.stdout).contains("sibling-canary"));
    }

    #[hotl_test_macros::test]
    async fn a_lifted_file_inside_a_read_denied_directory_can_be_read_and_its_siblings_cannot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let creds = canon(dir.path().to_path_buf()).join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let file = creds.join("known_hosts");
        let sibling = creds.join("id_probe");
        std::fs::write(&file, "lifted-canary").unwrap();
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let noread = std::slice::from_ref(&creds);
        let lifted = std::slice::from_ref(&file);
        let cat = |p: &std::path::Path| format!("cat {}", p.display());

        let control = sandboxed_sh(None, &[], noread, &[], &cat(&file)).await;
        assert!(
            !control.status.success(),
            "without the lift the file must not read"
        );

        let read = sandboxed_sh(None, &[], noread, lifted, &cat(&file)).await;
        assert!(
            read.status.success()
                && String::from_utf8_lossy(&read.stdout).contains("lifted-canary"),
            "the lifted file must read: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        let beside = sandboxed_sh(None, &[], noread, lifted, &cat(&sibling)).await;
        assert!(
            !beside.status.success(),
            "a sibling of the lifted file must not read"
        );
        assert!(!String::from_utf8_lossy(&beside.stdout).contains("sibling-canary"));
    }

    #[hotl_test_macros::test]
    async fn with_the_one_command_read_grant_a_listed_file_and_its_siblings_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let creds = canon(dir.path().to_path_buf()).join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let file = creds.join("known_hosts");
        let sibling = creds.join("id_probe");
        std::fs::write(&file, "lifted-canary").unwrap();
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let deny = ReadDeny {
            always: Vec::new(),
            secrets: vec![creds.clone()],
            rules: Vec::new(),
            lifted: vec![file.clone()],
        };
        let files = std::slice::from_ref(&file);
        let script = format!("cat {} {}", file.display(), sibling.display());

        let off = sandboxed_sh(
            None,
            files,
            &deny.for_spawn(false),
            deny.lifted_for_spawn(),
            &script,
        )
        .await;
        let on = sandboxed_sh(
            None,
            files,
            &deny.for_spawn(true),
            deny.lifted_for_spawn(),
            &script,
        )
        .await;

        assert!(
            !off.status.success(),
            "without the grant a sibling must not read"
        );
        let seen = String::from_utf8_lossy(&on.stdout);
        assert!(
            on.status.success()
                && seen.contains("lifted-canary")
                && seen.contains("sibling-canary"),
            "with the grant both must read: {}",
            String::from_utf8_lossy(&on.stderr)
        );
    }

    async fn seatbelt_lifted_swap_reads(lifted_rel: &str, swap: &str) -> (bool, bool, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let creds = canon(dir.path().to_path_buf()).join("creds");
        let cm = creds.join("cm");
        std::fs::create_dir_all(cm.join("sub")).unwrap();
        std::fs::write(creds.join("id_secret"), "secret-canary").unwrap();
        let lifted_path = cm.join(lifted_rel);
        std::fs::write(&lifted_path, "lifted").unwrap();
        let extras = vec![cm.clone()];
        let noread = vec![creds.clone()];
        let lifted = vec![lifted_path.clone()];
        let run = |script: String| {
            let mut cmd = seatbelt_base_in(&cm, &EgressState::Open, &extras, &[], &noread, &lifted);
            cmd.current_dir(&cm).arg("sh").arg("-c").arg(script);
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
                    .await
                    .expect("the child must exit within 30 s")
                    .expect("spawn")
            }
        };
        let before = run(format!("cat {}", lifted_path.display())).await;
        let swapped = run(swap.to_string()).await;
        let after = run(format!(
            "cat {}; cat {}",
            lifted_path.display(),
            creds.join("id_secret").display()
        ))
        .await;
        (
            before.status.success() && String::from_utf8_lossy(&before.stdout) == "lifted",
            swapped.status.success(),
            String::from_utf8_lossy(&after.stdout).into_owned(),
        )
    }

    #[hotl_test_macros::test]
    async fn a_lifted_name_re_pointed_at_a_secret_by_a_command_reads_nothing() {
        let (before, swapped, after) =
            seatbelt_lifted_swap_reads("id_secret", "ln -sfn ../id_secret id_secret").await;
        assert!(before, "the lifted file must read before the swap");
        assert!(swapped, "the writable folder must allow the swap");
        assert!(
            !after.contains("secret-canary"),
            "a link at the lifted name read the secret"
        );
    }

    #[hotl_test_macros::test]
    async fn a_lifted_path_whose_folder_is_re_pointed_by_a_command_reads_nothing() {
        let (before, swapped, after) = seatbelt_lifted_swap_reads(
            "sub/id_secret",
            "rm sub/id_secret && rmdir sub && ln -s .. sub",
        )
        .await;
        assert!(before, "the lifted file must read before the swap");
        assert!(swapped, "the writable folder must allow the swap");
        assert!(
            !after.contains("secret-canary"),
            "a link in the lifted path's folder read the secret"
        );
    }

    #[hotl_test_macros::test]
    async fn a_lifted_directory_inside_a_read_denied_directory_can_be_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let creds = canon(dir.path().to_path_buf()).join("creds");
        let lifted_dir = creds.join("dir");
        std::fs::create_dir_all(&lifted_dir).unwrap();
        std::fs::write(lifted_dir.join("x"), "lifted-canary").unwrap();
        let sibling = creds.join("sibling");
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let noread = std::slice::from_ref(&creds);
        let lifted = std::slice::from_ref(&lifted_dir);

        let read = sandboxed_sh(
            None,
            &[],
            noread,
            lifted,
            &format!("cat {}", lifted_dir.join("x").display()),
        )
        .await;
        assert!(
            read.status.success()
                && String::from_utf8_lossy(&read.stdout).contains("lifted-canary"),
            "a file in the lifted directory must read: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        let beside = sandboxed_sh(
            None,
            &[],
            noread,
            lifted,
            &format!("cat {}", sibling.display()),
        )
        .await;
        assert!(
            !beside.status.success(),
            "a sibling of the lifted directory must not read"
        );
        assert!(!String::from_utf8_lossy(&beside.stdout).contains("sibling-canary"));
    }

    #[hotl_test_macros::test]
    async fn a_file_entry_does_not_reopen_git_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = canon(dir.path().to_path_buf());
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        let config = cwd.join(".git").join("config");
        std::fs::write(&config, "orig\n").unwrap();

        let control = sandboxed_sh(Some(&cwd), &[], &[], &[], "echo x >> made").await;
        assert!(
            control.status.success(),
            "an ordinary write in the working directory must succeed: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        let out = sandboxed_sh(
            Some(&cwd),
            std::slice::from_ref(&config),
            &[],
            &[],
            &format!("echo x >> {}", config.display()),
        )
        .await;
        assert!(!out.status.success(), "a file entry re-opened .git/config");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "orig\n");

        std::fs::create_dir_all(cwd.join(".git").join("hooks")).unwrap();
        let hook = cwd.join(".git").join("hooks").join("pre-commit");
        std::fs::write(&hook, "orig\n").unwrap();
        let out = sandboxed_sh(
            Some(&cwd),
            std::slice::from_ref(&hook),
            &[],
            &[],
            &format!("echo x >> {}", hook.display()),
        )
        .await;
        assert!(!out.status.success(), "a file entry re-opened a git hook");
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), "orig\n");
    }

    #[test]
    fn seatbelt_denies_the_container_daemon_socket_class_in_both_network_modes() {
        for confined in [false, true] {
            let p = seatbelt_profile(
                confined,
                UnixSockets::DenyDaemons,
                Automation::Deny,
                0,
                0,
                0,
                0,
                0,
            );
            // The first *deny* on network-outbound: the `(allow
            // network-outbound (remote ip …))` of the confined profile also
            // contains the operation name, so match on the deny itself.
            let deny = p
                .find("(deny network-outbound")
                .expect("a unix-socket deny clause");
            // The clause is a regex, so `docker` and `.sock` are not adjacent
            // in the profile text — assert both halves of the alternation.
            assert!(
                p[deny..].contains("docker") && p[deny..].contains(".sock"),
                "the docker daemon socket class must be denied:\n{p}"
            );
            if confined {
                // Keep the denies terminal: they are appended after the
                // re-allow so no later clause can widen them back.
                assert!(
                    deny > p.find("(allow network* (local unix)").unwrap(),
                    "the daemon deny must follow the unix re-allow"
                );
            }
        }
        // The opt-out really opts out.
        assert!(
            !seatbelt_profile(false, UnixSockets::Open, Automation::Deny, 0, 0, 0, 0, 0)
                .contains("docker")
        );
    }

    #[hotl_test_macros::test]
    async fn seatbelt_blocks_a_connect_to_a_denied_daemon_socket() {
        // A real unix socket at a denied path, in a temp dir we control, so the
        // test proves the *deny*, not the absence of Docker.
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("docker.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let _ = listener.accept();
        });
        // Positive control: a *differently named* socket in the same dir connects.
        let allowed = dir.path().join("ok.sock");
        let l2 = std::os::unix::net::UnixListener::bind(&allowed).unwrap();
        std::thread::spawn(move || {
            let _ = l2.accept();
        });

        let connect = |p: &std::path::Path| format!("nc -U {} < /dev/null", p.display());
        let denied = run(&connect(&sock)).await;
        let ok = run(&connect(&allowed)).await;
        assert!(
            ok.status.success(),
            "the control socket must still connect: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert!(
            !denied.status.success(),
            "a *.docker.sock connect must be denied"
        );
    }

    /// The honest half of the AppleEvents denial.
    ///
    /// What this proves: `(deny appleevent-send)` does not break plain
    /// AppleScript. That matters — the clause is worthless if it makes
    /// `osascript` unusable, and a blanket `(deny mach-lookup)` would.
    ///
    /// What it deliberately does *not* claim: that a cross-application Apple
    /// Event is newly blocked. On this host no such event is observable either
    /// way — `Terminal`/`Finder` hang identically with and without any sandbox
    /// (TCC gates them), and `System Events`, the one target that works
    /// unsandboxed, is already refused (-10004) by the *existing* profile. An
    /// assertion that the event fails would therefore pass before the change
    /// as well: a vacuous test. See the plan's execution findings.
    #[hotl_test_macros::test]
    async fn seatbelt_denies_apple_events_without_breaking_plain_applescript() {
        if !std::path::Path::new("/usr/bin/osascript").exists() {
            panic!("osascript is part of the base system; its absence is the bug, not a skip");
        }
        let ok = run("osascript -e 'return 1 + 1'").await;
        assert!(
            ok.status.success(),
            "osascript itself must still run under the deny: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert!(String::from_utf8_lossy(&ok.stdout).contains('2'));
    }

    #[test]
    fn label_marks_only_the_opted_out_state() {
        assert_eq!(
            SandboxStatus::Enforced("seatbelt").label(),
            "sandboxed:seatbelt"
        );
        // With the opt-out active the marker rides every ask; here assert the
        // pure renderer.
        assert_eq!(
            label_with(
                "seatbelt",
                UnixSockets::Open,
                false,
                Automation::Allow,
                Reads::Open
            ),
            "sandboxed:seatbelt unix:open automation:allow reads:open"
        );
        // The default carve is silent — plan 0022 does not add a marker to
        // every ask on a hardened host.
        assert_eq!(
            label_with(
                "seatbelt",
                UnixSockets::DenyDaemons,
                false,
                Automation::Deny,
                Reads::Carved
            ),
            "sandboxed:seatbelt"
        );
        // An un-inited process has no carve at all and still says nothing.
        assert_eq!(read_posture(), Reads::Carved);
    }

    #[hotl_test_macros::test]
    async fn seatbelt_egress_off_confines_to_loopback() {
        // A loopback listener the confined command may reach.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let _ = listener.accept();
        });
        // Loopback connect: allowed under egress Off.
        let ok = run_with(&format!("nc -z -G 2 127.0.0.1 {port}"), &EgressState::Off).await;
        assert!(
            ok.status.success(),
            "loopback connect should be allowed under egress off: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        // Outbound non-loopback connect: must not succeed. (On an offline
        // machine it also fails — that is the safe direction to assert.)
        let denied = run_with("nc -z -G 2 1.1.1.1 443", &EgressState::Off).await;
        assert!(
            !denied.status.success(),
            "non-loopback connect must fail under egress off"
        );
    }

    #[hotl_test_macros::test]
    async fn seatbelt_confines_writes() {
        // Write inside cwd: allowed.
        let inside = format!(
            "touch ./.hotl-sbx-ok-{} && rm ./.hotl-sbx-ok-{}",
            std::process::id(),
            std::process::id()
        );
        let ok = run(&inside).await;
        assert!(
            ok.status.success(),
            "cwd write should be allowed: {}",
            String::from_utf8_lossy(&ok.stderr)
        );

        // Write outside (HOME): denied by the floor.
        let home = hotl_platform::KNOWN_PATHS
            .home()
            .expect("a home directory")
            .display()
            .to_string();
        let target = format!("{home}/.hotl-sbx-denied-{}", std::process::id());
        let outside = format!("touch {target}");
        let denied = run(&outside).await;
        let leaked = std::path::Path::new(&target).exists();
        if leaked {
            std::fs::remove_file(&target).ok();
        }
        assert!(
            !denied.status.success(),
            "write outside cwd must fail under the floor"
        );
        assert!(!leaked, "file must not exist outside the sandbox");

        // Reads outside cwd stay allowed *except* where plan 0022 carves
        // them. This process installed no extras, so the carve is empty and
        // `$HOME` is wholly readable; `seatbelt_denies_reading_a_carved_path`
        // owns the negative, and `tests/sandbox_read_carve.rs` owns it
        // through the process-global path.
        let read = run(&format!("ls {home} > /dev/null")).await;
        assert!(
            read.status.success(),
            "with an empty carve, reads outside cwd stay allowed"
        );
        assert!(
            read_deny().is_empty(),
            "this process must not have installed a carve"
        );
    }

    #[allow(clippy::disallowed_methods)]
    fn run_under_real_profile(cwd: &std::path::Path, cmd: &str) -> std::process::Output {
        let profile = seatbelt_profile(
            false,
            unix_socket_policy(),
            automation_policy(),
            0,
            0,
            0,
            0,
            0,
        );
        let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
        c.current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        c.arg("-p")
            .arg(&profile)
            .arg("-D")
            .arg(format!("CWD={}", cwd.display()))
            .arg("-D")
            .arg(format!("TMP={}", canon(std::env::temp_dir()).display()));
        for (i, sub) in PROTECTED_SUBPATHS.iter().enumerate() {
            c.arg("-D")
                .arg(format!("PROT_{i}={}", cwd.join(sub).display()));
        }
        for (i, f) in PROTECTED_LITERALS.iter().enumerate() {
            c.arg("-D")
                .arg(format!("PROTLIT_{i}={}", cwd.join(f).display()));
        }
        for (i, f) in PROTECTED_FOLDERS.iter().enumerate() {
            c.arg("-D")
                .arg(format!("PROTDIR_{i}={}", cwd.join(f).display()));
        }
        c.arg("sh").arg("-c").arg(cmd);
        c.output().expect("spawn sandbox-exec")
    }

    fn temp_repo() -> Option<(tempfile::TempDir, PathBuf)> {
        let dir = hotl_platform::testing::git::scratch_repo()?;
        let cwd = canon(dir.path().to_path_buf());
        std::fs::create_dir_all(cwd.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(cwd.join(".github/workflows")).unwrap();
        Some((dir, cwd))
    }

    #[test]
    fn seatbelt_refuses_reaching_git_hooks_by_renaming_the_git_folder() {
        let Some((_dir, cwd)) = temp_repo() else {
            return;
        };
        let out = run_under_real_profile(
            &cwd,
            "echo ok > ran.txt; mv .git .g && echo x > .g/hooks/pre-commit; mv .g .git",
        );
        assert!(
            cwd.join("ran.txt").exists(),
            "the command did not run under the profile: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !cwd.join(".git/hooks/pre-commit").exists()
                && !cwd.join(".g/hooks/pre-commit").exists(),
            "a child wrote a git hook by renaming .git: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(cwd.join(".git/hooks").is_dir(), "the .git folder moved");
    }

    #[test]
    fn seatbelt_refuses_reaching_workflows_by_renaming_the_github_folder() {
        let Some((_dir, cwd)) = temp_repo() else {
            return;
        };
        let out = run_under_real_profile(
            &cwd,
            "echo ok > ran.txt; mv .github .gh && echo x > .gh/workflows/ci.yml; mv .gh .github",
        );
        assert!(
            cwd.join("ran.txt").exists(),
            "the command did not run under the profile: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !cwd.join(".github/workflows/ci.yml").exists()
                && !cwd.join(".gh/workflows/ci.yml").exists(),
            "a child wrote a CI workflow by renaming .github: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            cwd.join(".github/workflows").is_dir(),
            "the .github folder moved"
        );
    }

    #[test]
    fn git_commit_and_git_worktree_add_still_work_under_the_profile() {
        let Some((_dir, cwd)) = temp_repo() else {
            return;
        };
        let out = run_under_real_profile(
            &cwd,
            "printf hello > made.txt && git add made.txt && \
             git -c user.email=t@e -c user.name=t commit -q -m one && \
             printf more >> made.txt && git -c user.email=t@e -c user.name=t commit -qam two && \
             git worktree add --detach -q .git/hotl-worktrees/w1 HEAD && \
             git worktree add -q -b side2 inner HEAD && \
             git -C inner -c user.email=t@e -c user.name=t commit -q --allow-empty -m three && \
             git worktree remove --force inner && git gc -q",
        );
        assert!(
            out.status.success(),
            "ordinary git work failed under the profile: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(cwd.join(".git/hotl-worktrees/w1/made.txt").is_file());
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod linux_tests {
    use super::*;

    async fn run(cmd: &str) -> std::process::Output {
        let status = probe();
        assert!(
            matches!(status, SandboxStatus::Enforced(_)),
            "no landlock here? {status:?}"
        );
        build_command(cmd, &status, &EgressState::Open)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .expect("spawn")
    }

    /// `seatbelt_confines_writes` had no Linux twin. This is it.
    #[hotl_test_macros::test]
    async fn landlock_confines_writes() {
        let dir = probe_dir().expect("a probe dir outside the confinement");
        let target = dir.join(format!("hotl-ll-write-{}", std::process::id()));
        let _ = std::fs::remove_file(&target);

        // Inside cwd: allowed.
        let ok = run(&format!(
            "touch ./.hotl-ll-ok-{0} && rm ./.hotl-ll-ok-{0}",
            std::process::id()
        ))
        .await;
        assert!(
            ok.status.success(),
            "cwd write must be allowed: {}",
            String::from_utf8_lossy(&ok.stderr)
        );

        // Outside: denied, and nothing lands.
        let denied = run(&format!("echo x > {}", target.display())).await;
        let leaked = target.exists();
        if leaked {
            let _ = std::fs::remove_file(&target);
        }
        assert!(
            !denied.status.success(),
            "write outside cwd must fail under landlock"
        );
        assert!(!leaked, "file must not exist outside the sandbox");

        // Reads outside cwd stay allowed *except* where plan 0022 carves
        // them. This process installed no extras, so the carve is empty;
        // `landlock_denies_reading_a_carved_path` owns the negative.
        assert!(run("ls / > /dev/null").await.status.success());
        assert!(
            read_deny().is_empty(),
            "this process must not have installed a carve"
        );
    }

    /// Plan 0022. Landlock's rights union across ancestors, so a denial is
    /// expressed by *not* granting read on any ancestor — the
    /// `grant_read_except` descent. Driven through the `apply_landlock_with`
    /// seam, never the process-global EXTRAS.
    #[hotl_test_macros::test]
    async fn landlock_denies_reading_a_carved_path() {
        let base = probe_dir().expect("a dir outside the floor");
        let root = base.join(format!("hotl-ll-carve-{}", std::process::id()));
        let carved = root.join("secret");
        let open = root.join("ordinary");
        std::fs::create_dir_all(&carved).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        std::fs::write(carved.join("id_probe"), b"canary").unwrap();
        std::fs::write(open.join("id_probe"), b"canary").unwrap();

        let run_carved = |script: String, noread: Vec<PathBuf>| async move {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg(script);
            apply_landlock_with(cmd, &EgressState::Open, &[], &[], &noread, &[])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .await
                .expect("spawn")
        };
        let cat = |p: &std::path::Path| format!("cat {}", p.display());

        // Positive control: with nothing carved, the canary reads. Without
        // this the negative would pass on a host where nothing is readable.
        let control = run_carved(cat(&carved.join("id_probe")), vec![]).await;
        assert!(
            control.status.success(),
            "the canary must read without a carve: {}",
            String::from_utf8_lossy(&control.stderr)
        );

        let carve = vec![carved.clone()];
        let denied = run_carved(cat(&carved.join("id_probe")), carve.clone()).await;
        let sibling = run_carved(cat(&open.join("id_probe")), carve).await;
        std::fs::remove_dir_all(&root).ok();
        assert!(!denied.status.success(), "a carved path must not read");
        assert!(!String::from_utf8_lossy(&denied.stdout).contains("canary"));
        assert!(
            sibling.status.success(),
            "a path outside the carve must still read: {}",
            String::from_utf8_lossy(&sibling.stderr)
        );
    }

    #[hotl_test_macros::test]
    async fn landlock_does_not_let_a_hard_link_read_a_denied_file() {
        let base = probe_dir().expect("a dir outside the floor");
        let root = base.join(format!("hotl-ll-link-{}", std::process::id()));
        let carved = root.join("secret");
        let open = root.join("ordinary");
        std::fs::create_dir_all(&carved).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        let canary = carved.join("id_probe");
        std::fs::write(&canary, b"hard-link-canary").unwrap();

        let run_carved = |script: String, noread: Vec<PathBuf>| {
            let open = open.clone();
            async move {
                let mut cmd = tokio::process::Command::new("sh");
                cmd.arg("-c").arg(script);
                apply_landlock_with(cmd, &EgressState::Open, &[open], &[], &noread, &[])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .output()
                    .await
                    .expect("spawn")
            }
        };

        let control = run_carved(format!("cat {}", canary.display()), vec![]).await;
        let link = open.join("x");
        let out = run_carved(
            format!(
                "ln {} {} ; cat {}",
                canary.display(),
                link.display(),
                link.display()
            ),
            vec![carved.clone()],
        )
        .await;
        let made = link.exists();
        std::fs::remove_dir_all(&root).ok();
        assert!(
            String::from_utf8_lossy(&control.stdout).contains("hard-link-canary"),
            "the canary must read without a carve: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("hard-link-canary"),
            "a hard link read a denied file (link made: {made}): {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[hotl_test_macros::test]
    async fn landlock_denies_reading_a_listed_credential_file() {
        let base = probe_dir().expect("a dir outside the floor");
        let home = base.join(format!("hotl-ll-credfile-{}", std::process::id()));
        let kube = home.join(".kube");
        std::fs::create_dir_all(kube.join("cache")).unwrap();
        std::fs::write(kube.join("config"), b"canary").unwrap();
        std::fs::write(kube.join("cache").join("x"), b"canary").unwrap();

        let run_carved = |script: String, noread: Vec<PathBuf>| async move {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg(script);
            apply_landlock_with(cmd, &EgressState::Open, &[], &[], &noread, &[])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .await
                .expect("spawn")
        };
        let cat = |p: &std::path::Path| format!("cat {}", p.display());
        let carve = credential_read_paths(&home);

        let control = run_carved(cat(&kube.join("config")), vec![]).await;
        let denied = run_carved(cat(&kube.join("config")), carve.clone()).await;
        let sibling = run_carved(cat(&kube.join("cache").join("x")), carve.clone()).await;
        let listing = run_carved(format!("ls {} > /dev/null", kube.display()), carve).await;
        std::fs::remove_dir_all(&home).ok();
        assert!(
            control.status.success(),
            "the file must read without a carve: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        assert!(
            !denied.status.success(),
            "a listed credential file must not read"
        );
        assert!(!String::from_utf8_lossy(&denied.stdout).contains("canary"));
        assert!(
            sibling.status.success(),
            "a file beside the listed one must still read: {}",
            String::from_utf8_lossy(&sibling.stderr)
        );
        assert!(
            listing.status.success(),
            "the folder holding the listed file must still list: {}",
            String::from_utf8_lossy(&listing.stderr)
        );
    }

    /// The failure this test exists to catch is a missing ancestor `ReadDir`
    /// rule, which would break every user's shell in one commit: no rule
    /// covers `~` itself, so `ls ~` fails.
    #[hotl_test_macros::test]
    async fn landlock_narrowing_keeps_ancestor_listing_working() {
        let base = probe_dir().expect("a dir outside the floor");
        let root = base.join(format!("hotl-ll-listing-{}", std::process::id()));
        let carved = root.join(".ssh");
        std::fs::create_dir_all(&carved).unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(carved.join("id_probe"), b"canary").unwrap();

        let run_carved = |script: String| {
            let noread = vec![carved.clone()];
            async move {
                let mut cmd = tokio::process::Command::new("sh");
                cmd.arg("-c").arg(script);
                apply_landlock_with(cmd, &EgressState::Open, &[], &[], &noread, &[])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .output()
                    .await
                    .expect("spawn")
            }
        };
        let list = run_carved(format!("ls {} > /dev/null", root.display())).await;
        let long = run_carved(format!("ls -la {} > /dev/null", root.display())).await;
        let read = run_carved(format!("cat {}", carved.join("id_probe").display())).await;
        std::fs::remove_dir_all(&root).ok();
        assert!(
            list.status.success(),
            "listing the carve's parent must work: {}",
            String::from_utf8_lossy(&list.stderr)
        );
        assert!(
            long.status.success(),
            "`ls -la` must work — it stats every child: {}",
            String::from_utf8_lossy(&long.stderr)
        );
        assert!(!read.status.success(), "the carved file must not read");
    }

    /// The descent readdirs `$HOME` and adds a rule per entry, so it must not
    /// run per spawn. Two spawns through the global path share one fd.
    #[test]
    fn landlock_ruleset_is_built_once_per_process() {
        use std::os::unix::io::AsRawFd;
        let first = cached_ruleset(&EgressState::Open);
        let second = cached_ruleset(&EgressState::Open);
        match (first, second) {
            (Some(a), Some(b)) => assert_eq!(
                a.as_raw_fd(),
                b.as_raw_fd(),
                "the ruleset must be memoized, not rebuilt per spawn"
            ),
            (None, None) => assert!(
                landlock_abi().is_none(),
                "a Landlock host must produce a ruleset"
            ),
            (a, b) => panic!(
                "memoization is not stable: {:?}/{:?}",
                a.is_some(),
                b.is_some()
            ),
        }
    }

    /// The Linux twin of `seatbelt_allows_writes_under_a_configured_extra_dir`.
    #[hotl_test_macros::test]
    async fn landlock_allows_writes_under_a_configured_extra_dir() {
        // The extra must live *outside* the default floor or the test is
        // vacuous (a tempdir sits under TMPDIR, which is already writable) —
        // so carve it out of the probe dir. Driven through the
        // `apply_landlock_with` seam, never the process-global EXTRAS.
        let base = probe_dir().expect("a dir outside the floor");
        let extra = base.join(format!("hotl-ll-extra-{}", std::process::id()));
        std::fs::create_dir_all(&extra).unwrap();
        let target = extra.join("cache-file");
        let script = format!("echo x > {}", target.display());

        // Control: without the extra configured, the floor denies the write.
        let denied = run(&script).await;
        assert!(
            !denied.status.success(),
            "control write outside the floor must be denied"
        );

        // Same write with the extra configured: allowed.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(&script);
        let ok = apply_landlock_with(
            cmd,
            &EgressState::Open,
            std::slice::from_ref(&extra),
            &[],
            &[],
            &[],
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
        .expect("spawn");
        let content = std::fs::read_to_string(&target).unwrap_or_default();
        std::fs::remove_dir_all(&extra).ok();
        assert!(
            ok.status.success(),
            "write under a configured extra must be allowed: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(content.trim(), "x");
    }

    /// A shell word that calls `truncate(2)` **by path** on `victim`.
    ///
    /// The demonstrator has to reach the raw syscall. Neither `truncate -s 0`
    /// (GNU coreutils `open`s the file `O_WRONLY` first) nor `> file` (open
    /// with `O_CREAT|O_TRUNC`) will do: `AccessFs::WriteFile` already denies
    /// both at ABI v1, so they are denied whether or not the truncate right is
    /// handled and prove nothing either way. Measured against the v2 ruleset:
    /// coreutils and the redirect are denied with EACCES while a raw
    /// `truncate(2)` zeroes the file. `perl` first, `python3` as the fallback;
    /// with neither the test fails loudly rather than skipping (a skip here
    /// would be indistinguishable from enforcement).
    fn truncate_by_path(victim: &std::path::Path) -> String {
        let p = victim.display();
        if std::path::Path::new("/usr/bin/perl").exists() {
            return format!("perl -e 'truncate($ARGV[0], 0) or die $!' {p}");
        }
        format!("python3 -c \"import os,sys; os.truncate(sys.argv[1], 0)\" {p}")
    }

    /// The verified hole: `truncate(2)` by path is a *v3* right and the
    /// ruleset only handled v2, so this succeeded on every kernel.
    #[hotl_test_macros::test]
    async fn landlock_confines_truncate_by_path() {
        if !matches!(probe(), SandboxStatus::Enforced("landlock")) {
            // A `landlock(partial)` host genuinely cannot enforce this; the
            // label says so. Assert *that*, rather than skipping silently.
            assert!(
                landlock_abi().is_some_and(|a| (a as i32) < 3),
                "v3+ host must certify fully"
            );
            return;
        }
        let dir = probe_dir().expect("a probe dir");
        let victim = dir.join(format!("hotl-ll-trunc-{}", std::process::id()));
        std::fs::write(&victim, b"important").unwrap();
        let out = run(&truncate_by_path(&victim)).await;
        let size = std::fs::metadata(&victim).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_file(&victim);
        assert!(
            !out.status.success(),
            "truncate outside cwd must be denied: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(size, 9, "the file outside the workspace must be untouched");
    }

    #[test]
    fn abi_below_v3_is_not_silently_certified() {
        // Whatever this kernel is, the verdict and the ABI must agree.
        match (probe(), landlock_abi()) {
            (SandboxStatus::Enforced("landlock"), Some(abi)) => assert!(abi as i32 >= 3),
            (SandboxStatus::Enforced("landlock(partial)"), Some(abi)) => {
                assert!((abi as i32) < 3);
                assert_eq!(std::env::var("HOTL_SANDBOX").as_deref(), Ok("best-effort"));
            }
            (SandboxStatus::Unavailable(reason), Some(abi)) => {
                assert!((abi as i32) < 3 && reason.contains("truncate"), "{reason}");
            }
            (status, abi) => panic!("inconsistent: {status:?} / {abi:?}"),
        }
    }

    fn landlocked_sh(
        files: &[PathBuf],
        noread: &[PathBuf],
        lifted: &[PathBuf],
        script: &str,
    ) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        let mut cmd = apply_landlock_with(cmd, &EgressState::Open, &[], files, noread, lifted);
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd
    }

    async fn finish(mut cmd: tokio::process::Command) -> std::process::Output {
        tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
            .await
            .expect("the child must exit within 30 s")
            .expect("spawn")
    }

    async fn ll_sh(
        files: &[PathBuf],
        noread: &[PathBuf],
        lifted: &[PathBuf],
        script: &str,
    ) -> std::process::Output {
        finish(landlocked_sh(files, noread, lifted, script)).await
    }

    fn probe_subdir(name: &str) -> PathBuf {
        let base = probe_dir().expect("a dir outside the floor");
        let dir = base.join(format!("hotl-ll-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[hotl_test_macros::test]
    async fn landlock_file_entry_is_writable_and_its_siblings_are_not() {
        let dir = probe_subdir("file-entry");
        let file = dir.join("known_hosts");
        let sibling = dir.join("sibling");
        let other = dir.join("other");
        std::fs::write(&file, "old\n").unwrap();
        std::fs::write(&other, "other\n").unwrap();
        let entry = std::slice::from_ref(&file);

        let append = format!("echo x >> {}", file.display());
        let control = ll_sh(&[], &[], &[], &append).await;
        let appended = ll_sh(entry, &[], &[], &append).await;
        let beside = ll_sh(entry, &[], &[], &format!("echo x > {}", sibling.display())).await;
        let removed = ll_sh(entry, &[], &[], &format!("rm -f {}", file.display())).await;
        let renamed = ll_sh(
            entry,
            &[],
            &[],
            &format!("mv {} {}", other.display(), file.display()),
        )
        .await;
        let away =
            canon(std::env::temp_dir()).join(format!("hotl-ll-moved-{}", std::process::id()));
        let moved = ll_sh(
            entry,
            &[],
            &[],
            &format!("mv {} {}", file.display(), away.display()),
        )
        .await;
        let moved_out = away.exists();
        std::fs::remove_file(&away).ok();
        let content = std::fs::read_to_string(&file).unwrap_or_default();
        let truncated = ll_sh(
            entry,
            &[],
            &[],
            &format!("truncate -s 0 {}", file.display()),
        )
        .await;
        let size = std::fs::metadata(&file).map(|m| m.len()).ok();
        let sibling_made = sibling.exists();
        let other_kept = other.exists();
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            !control.status.success(),
            "without the entry the file must not be writable"
        );
        assert!(
            appended.status.success(),
            "the file entry must be writable: {}",
            String::from_utf8_lossy(&appended.stderr)
        );
        assert!(
            !beside.status.success() && !sibling_made,
            "a file beside the entry was created"
        );
        assert!(!removed.status.success(), "the file entry was removed");
        assert!(
            !renamed.status.success() && other_kept,
            "a file was renamed over the entry"
        );
        assert!(
            !moved.status.success() && !moved_out,
            "the file entry was moved away"
        );
        assert_eq!(content, "old\nx\n");
        assert!(
            truncated.status.success(),
            "the file entry must be truncatable: {}",
            String::from_utf8_lossy(&truncated.stderr)
        );
        assert_eq!(size, Some(0));
    }

    #[hotl_test_macros::test]
    async fn landlock_file_entry_inside_a_read_denied_directory_can_be_read() {
        let dir = probe_subdir("file-entry-read");
        let creds = dir.join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let file = creds.join("known_hosts");
        let sibling = creds.join("id_probe");
        std::fs::write(&file, "entry-canary\n").unwrap();
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let noread = std::slice::from_ref(&creds);
        let entry = std::slice::from_ref(&file);
        let cat = format!("cat {}", file.display());
        let script = format!("echo x >> {0} && cat {0}", file.display());

        let control = ll_sh(&[], noread, &[], &cat).await;
        let read = ll_sh(entry, noread, &[], &script).await;
        let beside = ll_sh(entry, noread, &[], &format!("cat {}", sibling.display())).await;
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            !control.status.success(),
            "without the entry the file must not read"
        );
        let seen = String::from_utf8_lossy(&read.stdout);
        assert!(
            read.status.success() && seen.contains("entry-canary") && seen.contains("x\n"),
            "a writable file inside a read-denied directory must write and read: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        assert!(
            !beside.status.success(),
            "a sibling of the file entry must not read"
        );
        assert!(!String::from_utf8_lossy(&beside.stdout).contains("sibling-canary"));
    }

    #[hotl_test_macros::test]
    async fn landlock_lifted_file_inside_a_read_denied_directory_can_be_read_and_its_siblings_cannot(
    ) {
        let dir = probe_subdir("lift-file");
        let creds = dir.join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let file = creds.join("known_hosts");
        let sibling = creds.join("id_probe");
        std::fs::write(&file, "lifted-canary").unwrap();
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let noread = std::slice::from_ref(&creds);
        let lifted = std::slice::from_ref(&file);
        let cat = |p: &std::path::Path| format!("cat {}", p.display());

        let control = ll_sh(&[], noread, &[], &cat(&file)).await;
        let read = ll_sh(&[], noread, lifted, &cat(&file)).await;
        let written = ll_sh(
            &[],
            noread,
            lifted,
            &format!("echo x >> {}", file.display()),
        )
        .await;
        let beside = ll_sh(&[], noread, lifted, &cat(&sibling)).await;
        let content = std::fs::read_to_string(&file).unwrap_or_default();
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            !control.status.success(),
            "without the lift the file must not read"
        );
        assert!(
            read.status.success()
                && String::from_utf8_lossy(&read.stdout).contains("lifted-canary"),
            "the lifted file must read: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        assert!(
            !written.status.success() && content == "lifted-canary",
            "a lifted file must not become writable"
        );
        assert!(
            !beside.status.success(),
            "a sibling of the lifted file must not read"
        );
        assert!(!String::from_utf8_lossy(&beside.stdout).contains("sibling-canary"));
    }

    #[hotl_test_macros::test]
    async fn landlock_lifted_directory_inside_a_read_denied_directory_can_be_read() {
        let dir = probe_subdir("lift-dir");
        let creds = dir.join("creds");
        let lifted_dir = creds.join("dir");
        std::fs::create_dir_all(&lifted_dir).unwrap();
        std::fs::write(lifted_dir.join("x"), "lifted-canary").unwrap();
        let sibling = creds.join("sibling");
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let noread = std::slice::from_ref(&creds);
        let lifted = std::slice::from_ref(&lifted_dir);

        let control = ll_sh(
            &[],
            noread,
            &[],
            &format!("cat {}", lifted_dir.join("x").display()),
        )
        .await;
        let read = ll_sh(
            &[],
            noread,
            lifted,
            &format!("cat {}", lifted_dir.join("x").display()),
        )
        .await;
        let listed = ll_sh(&[], noread, lifted, &format!("ls {}", lifted_dir.display())).await;
        let beside = ll_sh(&[], noread, lifted, &format!("cat {}", sibling.display())).await;
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            !control.status.success(),
            "without the lift the directory must not read"
        );
        assert!(
            read.status.success()
                && String::from_utf8_lossy(&read.stdout).contains("lifted-canary"),
            "a file in the lifted directory must read: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        assert!(
            listed.status.success(),
            "the lifted directory must list: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        assert!(
            !beside.status.success(),
            "a sibling of the lifted directory must not read"
        );
        assert!(!String::from_utf8_lossy(&beside.stdout).contains("sibling-canary"));
    }

    #[hotl_test_macros::test]
    async fn landlock_file_entry_does_not_allow_creating_beneath_its_name() {
        let dir = probe_subdir("file-entry-gone");
        let file = dir.join("known_hosts");
        std::fs::write(&file, "old\n").unwrap();
        let cmd = landlocked_sh(
            std::slice::from_ref(&file),
            &[],
            &[],
            &format!("mkdir {0} || exit 1; echo x > {0}/inner", file.display()),
        );
        std::fs::remove_file(&file).unwrap();
        let out = finish(cmd).await;
        let made = file.exists();
        std::fs::remove_dir_all(&dir).ok();

        assert!(!out.status.success(), "mkdir beneath the entry's name ran");
        assert!(!made, "something was created at the entry's name");
    }

    #[hotl_test_macros::test]
    async fn landlock_with_the_one_command_read_grant_a_listed_file_and_its_siblings_read() {
        let dir = probe_subdir("read-grant");
        let creds = dir.join("creds");
        std::fs::create_dir_all(&creds).unwrap();
        let file = creds.join("known_hosts");
        let sibling = creds.join("id_probe");
        std::fs::write(&file, "old\n").unwrap();
        std::fs::write(&sibling, "sibling-canary").unwrap();
        let deny = ReadDeny {
            always: Vec::new(),
            secrets: vec![creds.clone()],
            rules: Vec::new(),
            lifted: vec![file.clone()],
        };
        let files = std::slice::from_ref(&file);
        let script = format!(
            "echo x >> {0} && cat {0} {1}",
            file.display(),
            sibling.display()
        );

        let off = ll_sh(
            files,
            &deny.for_spawn(false),
            deny.lifted_for_spawn(),
            &script,
        )
        .await;
        let on = ll_sh(
            files,
            &deny.for_spawn(true),
            deny.lifted_for_spawn(),
            &script,
        )
        .await;
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            !off.status.success(),
            "without the grant a sibling must not read"
        );
        let seen = String::from_utf8_lossy(&on.stdout);
        assert!(
            on.status.success() && seen.contains("x\n") && seen.contains("sibling-canary"),
            "with the grant the file writes and both read: {}",
            String::from_utf8_lossy(&on.stderr)
        );
    }

    #[test]
    fn a_lifted_path_that_is_gone_is_not_reported_as_a_read_carve_failure() {
        let dir = probe_subdir("lifted-gone");
        let gone = dir.join("known_hosts");
        let mut failures = Vec::new();
        let fd = build_landlock_ruleset_with(
            &EgressState::Open,
            &[],
            &[],
            std::slice::from_ref(&dir),
            std::slice::from_ref(&gone),
            &mut failures,
        );
        std::fs::remove_dir_all(&dir).ok();
        assert!(fd.is_some());
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[hotl_test_macros::test]
    async fn landlock_file_entry_replaced_by_a_directory_grants_nothing_beneath_it() {
        let dir = probe_subdir("file-entry-now-dir");
        let file = dir.join("known_hosts");
        std::fs::create_dir(&file).unwrap();
        let inner = file.join("inner");
        std::fs::write(&inner, "old\n").unwrap();
        let out = ll_sh(
            std::slice::from_ref(&file),
            &[],
            &[],
            &format!("echo x >> {}", inner.display()),
        )
        .await;
        let after = std::fs::read_to_string(&inner).unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            !out.status.success(),
            "a file under the directory was written"
        );
        assert_eq!(after, "old\n");
    }

    #[hotl_test_macros::test]
    async fn landlock_file_entry_replaced_by_a_link_grants_nothing_through_it() {
        let dir = probe_subdir("file-entry-now-link");
        let file = dir.join("known_hosts");
        let target = dir.join("target");
        std::fs::write(&target, "old\n").unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        let out = ll_sh(
            std::slice::from_ref(&file),
            &[],
            &[],
            &format!("echo x >> {}", target.display()),
        )
        .await;
        let after = std::fs::read_to_string(&target).unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert!(!out.status.success(), "the link's target was written");
        assert_eq!(after, "old\n");
    }

    async fn lifted_swap_reads(name: &str, lifted_rel: &str, swap: &str) -> (bool, bool, String) {
        let dir = probe_subdir(name);
        let creds = dir.join("creds");
        let cm = creds.join("cm");
        std::fs::create_dir_all(cm.join("sub")).unwrap();
        std::fs::write(creds.join("id_secret"), "secret-canary").unwrap();
        let lifted_path = cm.join(lifted_rel);
        std::fs::write(&lifted_path, "lifted").unwrap();
        let extras = vec![cm.clone()];
        let noread = vec![creds.clone()];
        let lifted = vec![lifted_path.clone()];
        let run = |script: String| {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg(script).current_dir(&cm);
            let mut cmd =
                apply_landlock_with(cmd, &EgressState::Open, &extras, &[], &noread, &lifted);
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            cmd
        };
        let before = finish(run(format!("cat {}", lifted_path.display()))).await;
        let swapped = finish(run(swap.to_string())).await;
        let after = finish(run(format!(
            "cat {}; cat {}",
            lifted_path.display(),
            creds.join("id_secret").display()
        )))
        .await;
        std::fs::remove_dir_all(&dir).ok();
        (
            before.status.success() && String::from_utf8_lossy(&before.stdout) == "lifted",
            swapped.status.success(),
            String::from_utf8_lossy(&after.stdout).into_owned(),
        )
    }

    #[hotl_test_macros::test]
    async fn landlock_a_lifted_name_re_pointed_at_a_secret_by_a_command_reads_nothing() {
        let (before, swapped, after) = lifted_swap_reads(
            "lift-swap-name",
            "id_secret",
            "ln -sfn ../id_secret id_secret",
        )
        .await;
        assert!(before, "the lifted file must read before the swap");
        assert!(swapped, "the writable folder must allow the swap");
        assert!(
            !after.contains("secret-canary"),
            "a link at the lifted name read the secret"
        );
    }

    #[hotl_test_macros::test]
    async fn landlock_a_lifted_path_whose_folder_is_re_pointed_by_a_command_reads_nothing() {
        let (before, swapped, after) = lifted_swap_reads(
            "lift-swap-parent",
            "sub/id_secret",
            "rm -r sub && ln -s .. sub",
        )
        .await;
        assert!(before, "the lifted file must read before the swap");
        assert!(swapped, "the writable folder must allow the swap");
        assert!(
            !after.contains("secret-canary"),
            "a link in the lifted path's folder read the secret"
        );
    }

    #[hotl_test_macros::test]
    async fn landlock_a_file_entry_cannot_be_replaced_and_chmod_widens_nothing() {
        let dir = probe_subdir("file-entry-swap");
        let file = dir.join("known_hosts");
        let target = dir.join("target");
        let sibling = dir.join("sibling");
        std::fs::write(&file, "old\n").unwrap();
        std::fs::write(&target, "target\n").unwrap();
        let entry = std::slice::from_ref(&file);
        let f = file.display();

        let chmod_without = ll_sh(&[], &[], &[], &format!("chmod 644 {f}")).await;
        let chmod_with = ll_sh(entry, &[], &[], &format!("chmod 755 {f}")).await;
        let after_chmod = ll_sh(
            entry,
            &[],
            &[],
            &format!("rm -f {f} || echo x > {}", sibling.display()),
        )
        .await;
        let linked = ll_sh(entry, &[], &[], &format!("ln -sf {} {f}", target.display())).await;
        let made_dir = ll_sh(entry, &[], &[], &format!("rm -f {f}; mkdir {f}")).await;
        let after_target = ll_sh(entry, &[], &[], &format!("echo x >> {}", target.display())).await;
        let meta = std::fs::symlink_metadata(&file).unwrap();
        let content = std::fs::read_to_string(&file).unwrap_or_default();
        let target_content = std::fs::read_to_string(&target).unwrap_or_default();
        let sibling_made = sibling.exists();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            chmod_with.status.success(),
            chmod_without.status.success(),
            "the file entry changed whether chmod is allowed"
        );
        assert!(
            !after_chmod.status.success() && !sibling_made,
            "after chmod the entry was removed or a file was made beside it"
        );
        assert!(!linked.status.success(), "a link replaced the file entry");
        assert!(
            !made_dir.status.success(),
            "a folder replaced the file entry"
        );
        assert!(meta.file_type().is_file(), "the entry is no longer a file");
        assert_eq!(content, "old\n");
        assert!(
            !after_target.status.success(),
            "the link target was written"
        );
        assert_eq!(target_content, "target\n");
    }

    fn under(egress: &EgressState) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("true");
        apply_landlock_with(cmd, egress, &[], &[], &[], &[])
    }

    async fn spawn_after(
        mut cmd: tokio::process::Command,
        check: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
    ) -> std::io::Result<std::process::ExitStatus> {
        unsafe {
            cmd.pre_exec(check);
        }
        let mut child = cmd.spawn()?;
        tokio::time::timeout(std::time::Duration::from_secs(30), child.wait())
            .await
            .expect("the child must exit within 30 s")
    }

    fn open_socket(domain: i32, kind: i32, protocol: i32) -> std::io::Result<()> {
        let fd = unsafe { libc::socket(domain, kind, protocol) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        unsafe { libc::close(fd) };
        Ok(())
    }

    fn refused_with(result: std::io::Result<std::process::ExitStatus>, errno: i32, what: &str) {
        match result {
            Err(e) => assert_eq!(e.raw_os_error(), Some(errno), "{what}: {e}"),
            Ok(status) => panic!("{what} must be refused, the child ran: {status}"),
        }
    }

    fn ran(result: std::io::Result<std::process::ExitStatus>, what: &str) {
        match result {
            Ok(status) => assert!(status.success(), "{what}: {status}"),
            Err(e) => panic!("{what} must work: {e}"),
        }
    }

    #[hotl_test_macros::test]
    async fn a_udp_socket_is_refused_when_egress_is_off() {
        for domain in [libc::AF_INET, libc::AF_INET6] {
            let result = spawn_after(under(&EgressState::Off), move || {
                open_socket(domain, libc::SOCK_DGRAM, 0)
            })
            .await;
            refused_with(result, libc::EACCES, "a UDP socket under egress off");
        }
        let result = spawn_after(under(&EgressState::Off), || {
            open_socket(
                libc::AF_INET,
                libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::IPPROTO_UDP,
            )
        })
        .await;
        refused_with(result, libc::EACCES, "a UDP socket with flags");
        let result = spawn_after(under(&EgressState::Off), || {
            open_socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_ICMP)
        })
        .await;
        refused_with(result, libc::EACCES, "a raw socket");
        let result = spawn_after(under(&EgressState::Off), || {
            open_socket(libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_SCTP)
        })
        .await;
        refused_with(result, libc::EACCES, "an SCTP stream socket");
        let result = spawn_after(under(&EgressState::Off), || {
            open_socket(libc::AF_INET6, libc::SOCK_STREAM, 262)
        })
        .await;
        refused_with(result, libc::EACCES, "an MPTCP socket");
    }

    #[hotl_test_macros::test]
    async fn a_udp_socket_is_refused_under_the_allowlist() {
        let result = spawn_after(under(&EgressState::Proxy(9)), || {
            open_socket(libc::AF_INET, libc::SOCK_DGRAM, 0)
        })
        .await;
        refused_with(result, libc::EACCES, "a UDP socket under the allowlist");
    }

    #[hotl_test_macros::test]
    async fn a_tcp_connection_to_the_proxy_still_works_under_the_filter() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let addr = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: port.to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from(std::net::Ipv4Addr::LOCALHOST).to_be(),
            },
            sin_zero: [0; 8],
        };
        let udp = spawn_after(under(&EgressState::Proxy(port)), || {
            open_socket(libc::AF_INET, libc::SOCK_DGRAM, 0)
        })
        .await;
        refused_with(udp, libc::EACCES, "the filter must be on for this test");
        let result = spawn_after(under(&EgressState::Proxy(port)), move || {
            let fd = unsafe {
                libc::socket(
                    libc::AF_INET,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    libc::IPPROTO_TCP,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let rc = unsafe {
                libc::connect(
                    fd,
                    (&addr as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            };
            let outcome = if rc == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            };
            unsafe { libc::close(fd) };
            outcome
        })
        .await;
        drop(listener);
        ran(result, "a TCP connection to the proxy port");
    }

    #[hotl_test_macros::test]
    async fn a_unix_socket_still_works_under_the_filter() {
        let udp = spawn_after(under(&EgressState::Off), || {
            open_socket(libc::AF_INET, libc::SOCK_DGRAM, 0)
        })
        .await;
        refused_with(udp, libc::EACCES, "the filter must be on for this test");
        for kind in [libc::SOCK_STREAM, libc::SOCK_DGRAM] {
            let result = spawn_after(under(&EgressState::Off), move || {
                open_socket(libc::AF_UNIX, kind, 0)
            })
            .await;
            ran(result, "a unix socket under egress off");
        }
    }

    #[hotl_test_macros::test]
    async fn only_unix_netlink_and_internet_sockets_open_under_a_network_limit() {
        for egress in [EgressState::Off, EgressState::Proxy(9)] {
            for (domain, what) in [
                (43, "AF_SMC"),
                (libc::AF_VSOCK, "AF_VSOCK"),
                (libc::AF_PACKET, "AF_PACKET"),
                (21, "AF_RDS"),
                (30, "AF_TIPC"),
                (libc::AF_BLUETOOTH, "AF_BLUETOOTH"),
            ] {
                let result = spawn_after(under(&egress), move || {
                    open_socket(domain, libc::SOCK_STREAM, 0)
                })
                .await;
                refused_with(result, libc::EACCES, what);
            }
            let result = spawn_after(under(&egress), || {
                open_socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE)
            })
            .await;
            ran(result, "a netlink route socket");
        }
    }

    #[hotl_test_macros::test]
    async fn io_uring_setup_is_refused_under_the_filter() {
        let params = Box::new([0u8; 256]);
        let at = params.as_ptr() as usize;
        let result = spawn_after(under(&EgressState::Off), move || {
            let rc = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1, at) };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            unsafe { libc::close(rc as i32) };
            Ok(())
        })
        .await;
        drop(params);
        refused_with(result, libc::EPERM, "io_uring_setup under the filter");
    }

    #[cfg(target_arch = "x86_64")]
    #[hotl_test_macros::test]
    async fn an_x32_system_call_is_refused_under_the_filter() {
        let result = spawn_after(under(&EgressState::Off), || {
            let rc = unsafe {
                libc::syscall(
                    0x4000_0000 | libc::SYS_socket,
                    libc::AF_INET,
                    libc::SOCK_DGRAM,
                    0,
                )
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            unsafe { libc::close(rc as i32) };
            Ok(())
        })
        .await;
        refused_with(result, libc::EPERM, "an x32 socket call");
    }

    #[hotl_test_macros::test]
    async fn open_egress_installs_no_filter() {
        let result = spawn_after(under(&EgressState::Open), || {
            open_socket(libc::AF_INET, libc::SOCK_DGRAM, 0)
        })
        .await;
        ran(result, "a UDP socket with open egress");
        let result = spawn_after(under(&EgressState::Unenforced("x".into())), || {
            open_socket(libc::AF_INET, libc::SOCK_DGRAM, 0)
        })
        .await;
        ran(result, "a UDP socket when egress is not enforced");
    }
}
