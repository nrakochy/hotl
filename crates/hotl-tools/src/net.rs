//! Network-egress policy for `bash` (SECURITY.md "Network egress").
//!
//! Three modes, configured in `[network]` of `~/.config/hotl/config.toml`:
//! - **Open** (default) — today's behavior: egress unrestricted, the human
//!   gate is the exfiltration boundary.
//! - **Off** — the kernel confines the command to loopback and unix-domain
//!   sockets; no egress.
//! - **Allowlist** — the same kernel loopback-only confinement, plus a local
//!   filtering HTTP proxy for the listed hosts. Cooperating clients (anything
//!   honoring `HTTP(S)_PROXY`) reach allowed hosts through the proxy;
//!   non-cooperating clients fail closed at the kernel wall.
//!
//! The policy is process-wide, installed once at startup (mirroring
//! `sandbox_status()`); child sessions inherit it via the global. When the
//! kernel side can't back a configured restriction (no seatbelt, Landlock
//! without the net ABI) the state degrades **fail-closed**
//! to `Unenforced`: asks are loudly marked and bash allow-rules stop
//! auto-approving — the same posture as UNSANDBOXED.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::sandbox::SandboxStatus;

/// Cap on a proxied request head; a client that can't fit its request line
/// and headers in this is malformed (or hostile).
const MAX_HEAD: usize = 16 * 1024;

/// A cooperating client sends its whole request head immediately. Anything
/// slower is malformed or hostile, and without this an unfinished head pins a
/// task and a socket for the life of the process (T3-31).
const HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Ceiling on live proxied connections. Beyond it the proxy answers 503
/// rather than accepting unbounded work — the same Layer-B discipline
/// `SessionConcurrency` applies to subprocesses and requests.
const MAX_PROXY_CONNS: usize = 64;

/// Hosts an allowlist starts with: the package registries, their CDNs, and the
/// git forges a build reaches without anyone deciding to reach them. Bounds
/// accidents and drive-by fetches — NOT exfiltration: `github.com` is
/// bidirectional and a gist push leaves through it (docs/SECURITY.md).
///
/// Exact hosts, never wildcards: a default nobody can enumerate is a default
/// nobody can audit. Enforced by `starter_allow_has_no_wildcards`.
pub const STARTER_ALLOW: &[&str] = &[
    // Rust
    "crates.io",
    "static.crates.io",
    "index.crates.io",
    "static.rust-lang.org",
    "sh.rustup.rs",
    "docs.rs",
    // Node
    "registry.npmjs.org",
    "registry.yarnpkg.com",
    // Python
    "pypi.org",
    "files.pythonhosted.org",
    // Go
    "proxy.golang.org",
    "sum.golang.org",
    // Ruby
    "rubygems.org",
    // Forges
    "github.com",
    "api.github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
    "gitlab.com",
];

/// The one normalization every host comparison uses: lowercase, trailing root
/// dot stripped. Shared because a table that normalizes differently from
/// `host_matches` produces a prompt that reappears forever (0026 watch-out 5).
///
/// Deliberately does not strip a port: callers already split host from port
/// (`split_host_port`, `http_target`), and stripping here would silently
/// accept `example.com:443` as a pattern.
pub fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// An RFC 7617 `Basic` credential value, ready to compare against a
/// `Proxy-Authorization` header.
#[cfg(test)]
fn basic_auth_value(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        crate::b64::encode(format!("{user}:{pass}").as_bytes())
    )
}

/// The per-session proxy token: 128 bits from a SplitMix64 seeded on the
/// wall clock, the pid, and a stack address.
///
/// **Not cryptographic, and deliberately so.** The credential guards a
/// loopback listener against *other local processes* for the lifetime of one
/// session; it is visible to anything running as this user (it rides the
/// child's `HTTP_PROXY`), which is precisely the boundary it does not claim to
/// defend. Predicting it buys an attacker the egress allowlist they could
/// already reach by reading the environment.
fn proxy_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let local = 0u64;
        let mut state =
            nanos ^ ((std::process::id() as u64) << 32) ^ (&local as *const u64 as usize as u64);
        let mut out = String::with_capacity(32);
        for _ in 0..2 {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            out.push_str(&format!("{z:016x}"));
        }
        out
    })
}

/// The credential `handle_conn` requires, or `None` under
/// `HOTL_PROXY_AUTH=off` (for a client that honors the proxy host but drops
/// proxy credentials).
fn proxy_credential() -> Option<&'static str> {
    if !crate::posture::posture().proxy_auth {
        return None;
    }
    Some(proxy_token())
}

fn plain_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn proxy_user() -> Option<String> {
    current_session()
        .filter(|id| plain_session_id(id))
        .map(|id| format!("hotl-{id}"))
}

pub(crate) fn proxy_user_info() -> Option<String> {
    match proxy_credential() {
        Some(token) => Some(format!(
            "{}:{token}",
            proxy_user().unwrap_or_else(|| "hotl".to_string())
        )),
        None => proxy_user(),
    }
}

fn basic_credentials(value: &str) -> Option<(String, String)> {
    let (scheme, encoded) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(crate::b64::decode(encoded.trim())?).ok()?;
    let (user, pass) = decoded.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

fn proxy_session(head: &str, token: Option<&str>) -> Option<Option<String>> {
    for line in head.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("proxy-authorization") {
            continue;
        }
        let Some((user, pass)) = basic_credentials(value) else {
            continue;
        };
        if token.is_some_and(|t| !ct_eq(pass.as_bytes(), t.as_bytes())) {
            continue;
        }
        if user == "hotl" {
            return Some(None);
        }
        if let Some(id) = user.strip_prefix("hotl-").filter(|id| plain_session_id(id)) {
            return Some(Some(id.to_string()));
        }
    }
    match token {
        Some(_) => None,
        None => Some(None),
    }
}

/// Length-independent-of-content comparison over equal-length inputs.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The configured policy (what the owner asked for).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressPolicy {
    /// Egress unrestricted (the default).
    Open,
    /// Loopback + unix sockets only.
    Off,
    /// Loopback + unix sockets at the kernel, plus the filtering proxy for
    /// these host patterns (`"github.com"`, `"*.crates.io"`).
    Allowlist(Vec<String>),
}

static POLICY: OnceLock<EgressPolicy> = OnceLock::new();

/// Install the process-wide policy, once, at startup. Later calls are no-ops
/// (set-once), so nothing downstream can widen the policy back to Open —
/// child sessions inherit whatever the process started with.
pub fn init(policy: EgressPolicy) {
    let _ = POLICY.set(policy);
}

pub fn policy() -> &'static EgressPolicy {
    POLICY.get().unwrap_or(&EgressPolicy::Open)
}

/// The resolved runtime state (what the host can actually enforce).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressState {
    Open,
    Off,
    /// Allowlist active; the filtering proxy listens on 127.0.0.1 at this port.
    Proxy(u16),
    /// A restriction is configured but the kernel can't back it. Fail-closed
    /// consequences: loud ask marker, bash allow-rules stop auto-approving.
    Unenforced(String),
}

/// Resolve the policy against this host. For Allowlist the proxy is started
/// lazily, once; Off/Open pass through.
pub async fn egress_state() -> EgressState {
    let policy = policy();
    if matches!(policy, EgressPolicy::Open) {
        return EgressState::Open;
    }
    if let Err(reason) = kernel_backing(crate::builtins::sandbox_status()) {
        return EgressState::Unenforced(reason);
    }
    match policy {
        EgressPolicy::Open => EgressState::Open,
        EgressPolicy::Off => EgressState::Off,
        EgressPolicy::Allowlist(patterns) => match proxy_port(patterns).await {
            Some(port) => EgressState::Proxy(port),
            None => EgressState::Unenforced("the egress filtering proxy failed to start".into()),
        },
    }
}

/// Can the kernel back a network restriction on this host? The proxy alone is
/// never enough — only cooperating clients honor it; the kernel wall is what
/// makes the restriction real.
fn kernel_backing(status: &SandboxStatus) -> Result<(), String> {
    match status {
        SandboxStatus::Enforced("seatbelt") => Ok(()),
        // A partial *fs* floor still has a full net story: the net ABI is
        // checked independently, and hard.
        #[cfg(target_os = "linux")]
        SandboxStatus::Enforced("landlock") | SandboxStatus::Enforced("landlock(partial)") => {
            crate::sandbox::landlock_net_supported()
        }
        SandboxStatus::Enforced(m) => Err(format!("`{m}` cannot confine the network")),
        SandboxStatus::Unavailable(r) => Err(format!("no sandbox floor: {r}")),
        SandboxStatus::Disabled if crate::sandbox::disabled_by_config() => {
            Err("[behavior] sandbox = false".into())
        }
        SandboxStatus::Disabled => Err("HOTL_SANDBOX=off".into()),
        SandboxStatus::ContainerSandbox => {
            Err("container-sandbox has no kernel network wall".into())
        }
    }
}

/// Whether bash allow-rules may auto-approve. Auto-approval requires the
/// egress posture to be honest: policy Open (nothing promised), or a
/// restriction the kernel actually enforces. Mirrors the "bash rules need the
/// floor" carve-out in `rules.rs`.
pub fn auto_allow_permitted(status: &SandboxStatus) -> bool {
    matches!(policy(), EgressPolicy::Open) || kernel_backing(status).is_ok()
}

/// The egress marker for the bash ask label; `None` when the policy is Open
/// (the label stays exactly as it was).
pub fn label_suffix() -> Option<String> {
    if matches!(policy(), EgressPolicy::Open) {
        return None;
    }
    label_for(
        policy(),
        kernel_backing(crate::builtins::sandbox_status()),
        cfg!(target_os = "linux"),
        crate::sandbox::udp_filter_status().is_ok(),
    )
}

fn label_for(
    policy: &EgressPolicy,
    backing: Result<(), String>,
    linux: bool,
    udp_blocked: bool,
) -> Option<String> {
    let label = match policy {
        EgressPolicy::Open => return None,
        EgressPolicy::Off if linux && !udp_blocked => "net:off(tcp-only)".to_string(),
        EgressPolicy::Off => "net:off".to_string(),
        EgressPolicy::Allowlist(patterns) if linux => {
            format!("net:allow({},any-host-on-proxy-port)", patterns.len())
        }
        EgressPolicy::Allowlist(patterns) => format!("net:allow({})", patterns.len()),
    };
    match backing {
        Ok(()) => Some(label),
        Err(reason) => Some(format!("NET:UNENFORCED({reason})")),
    }
}

/// Host-pattern match, case-insensitive. Exact match, or `*.example.com`
/// which matches the apex (`example.com`) **and** any subdomain depth
/// (`a.example.com`, `a.b.example.com`). No ports in patterns; a trailing dot
/// on the host is stripped. An empty pattern list allows nothing.
fn host_matches(host: &str, patterns: &[String]) -> bool {
    let host = normalize_host(host);
    patterns.iter().any(|pattern| {
        let pattern = pattern.to_ascii_lowercase();
        match pattern.strip_prefix("*.") {
            Some(apex) => host == apex || host.ends_with(&format!(".{apex}")),
            None => host == pattern,
        }
    })
}

/// The verdict for a pre-request egress check (`web_fetch`/`web_search`): can
/// this host be reached *before* a socket is opened, with no subprocess and
/// no proxy round-trip — just the same policy bash's proxy consults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostVerdict {
    /// The policy explicitly allows this host (allowlist match).
    Allowed,
    /// The policy explicitly refuses this host; the reason is prompt-shaped
    /// (tells the model what to do: add the host, or change the policy).
    Denied(String),
    /// No restriction is configured (`Open`) — the caller falls back to the
    /// ordinary permission ask; this is not itself a grant.
    NoPolicy,
}

/// Pure decision function, testable without touching the process-wide
/// `OnceLock` (which is set-once and installed for real only at startup).
fn verdict_for(host: &str, policy: &EgressPolicy) -> HostVerdict {
    match policy {
        EgressPolicy::Open => HostVerdict::NoPolicy,
        EgressPolicy::Off => HostVerdict::Denied(format!(
            "egress is off ([network] egress = \"off\"); \"{host}\" is unreachable — \
             set egress = \"allowlist\" and add it, or egress = \"open\""
        )),
        EgressPolicy::Allowlist(patterns) => {
            if host_matches(host, patterns) {
                HostVerdict::Allowed
            } else {
                HostVerdict::Denied(format!(
                    "\"{host}\" is not in [network] allow; add it or use egress = \"open\""
                ))
            }
        }
    }
}

/// Pre-request egress check shared by `web_fetch`/`web_search` (and anything
/// else that wants to know "can I reach this host" before spending a socket
/// or a subprocess): reads the same process-wide policy bash's proxy
/// consults, so there is exactly one egress authority, never a second
/// tool-local allowlist.
pub fn host_allowed(host: &str) -> HostVerdict {
    verdict_for(host, policy())
}

// ---------------------------------------------------------------------------
// The egress ask (plan 0026)
//
// A blocked host used to be a flat 403 whose only recourse was: stop the
// session, edit config.toml, restart, re-prompt. It is now a question — but a
// question is only a control if it is rare, so three filters sit in front of
// the human, in cost order: the static allowlist, the session decision table
// below, and (engine-side) the shown-hosts rule.
//
// INVARIANT: every path that is not a live human answering `y` resolves to a
// refusal. Headless, sub-agents, cancellation, the deadline, a missing sink, a
// poisoned lock, a dropped event — all deny. Grep this section for `unwrap_or`
// before review: each one defaults to deny.
//
// The model cannot provoke an egress ask without first clearing the permission
// gate for the call that opens the connection, and the ask never manufactures
// an approval — it can only withhold one. But it *is* reachable by
// model-authored input: an injected model can put unfamiliar hostnames in
// front of a human. So the prompt names the control and the host, and grants
// nothing beyond the session.
// ---------------------------------------------------------------------------

/// Hosts a human demonstrably saw in an approval summary.
///
/// URL-**parsed**, never substring-matched, and any URL carrying a userinfo
/// component contributes nothing: `https://good.com@evil.com/` parses to host
/// `evil.com` while a reader's eye lands on `good.com`, and that mismatch is
/// exactly what the egress ask exists to surface. This is the one place where
/// being clever loses and being paranoid wins.
///
/// Only URL-shaped tokens count. Prose that merely mentions a hostname must
/// not pre-authorize it.
pub fn hosts_shown_in(summary: &str) -> Vec<String> {
    summary
        .split_whitespace()
        .filter_map(|token| {
            let token = token.trim_matches(|c: char| "\"'`,;()[]{}<>".contains(c));
            let url = reqwest::Url::parse(token).ok()?;
            if !url.username().is_empty() || url.password().is_some() {
                return None;
            }
            Some(normalize_host(url.host_str()?))
        })
        .collect()
}

/// Hosts a human approved *and saw* in a tool call that is in flight right
/// now. The egress ask is skipped for these — a human who approves
/// `curl https://docs.example.com` has read the host, and prompting again is
/// the noise that turns a gate into a rubber stamp.
///
/// **Say the invariant once:** hotl skips the egress ask only for hosts that
/// appeared, parsed as a URL host with no userinfo, in a summary a human
/// approved and that has not finished executing.
///
/// Refcounted, not a plain set: parallel tool calls are real (`Turn::execute`
/// takes `&self` precisely so approved calls in one chunk run concurrently),
/// so two calls may show the same host and must not un-show it for each other.
///
/// TRAP: process-wide `Arc`-shared state, NOT a `tokio::task_local!` like
/// plan 0022's `SECRET_READS`. The proxy's `handle_conn` runs on a task
/// spawned from a process-lifetime accept loop, not inside the tool's future,
/// so a task-local would read its default there and the rule would silently
/// never fire — a plumbing bug whose symptom (prompts for hosts you just
/// approved) reads as a logic bug.
static SHOWN_HOSTS: LazyLock<Mutex<HashMap<(String, String), usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Register `hosts` as on-screen for as long as the returned guard lives.
///
/// RAII rather than a manual remove, for the same reason `SECRET_READS` is a
/// scope rather than a set/unset pair: the registration must end on every exit
/// path from the call, including denials, early returns, and panics.
pub fn show_hosts(session: &str, hosts: Vec<String>) -> ShownHostsGuard {
    let keys: Vec<(String, String)> = hosts
        .into_iter()
        .map(|host| (session.to_string(), host))
        .collect();
    let mut shown = SHOWN_HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    for key in &keys {
        *shown.entry(key.clone()).or_insert(0) += 1;
    }
    ShownHostsGuard(keys)
}

/// Was `host` on screen in a human-approved call that is still running?
pub fn host_was_shown(session: &str, host: &str) -> bool {
    SHOWN_HOSTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&(session.to_string(), normalize_host(host)))
}

/// Drops the registration on scope exit. See [`show_hosts`].
pub struct ShownHostsGuard(Vec<(String, String)>);

impl Drop for ShownHostsGuard {
    fn drop(&mut self) {
        let mut shown = SHOWN_HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
        for key in &self.0 {
            match shown.get_mut(key) {
                Some(count) if *count > 1 => *count -= 1,
                _ => {
                    shown.remove(key);
                }
            }
        }
    }
}

/// The proxy's bridge to the human. A **grant**, unlike `ask_user`'s
/// `QuestionSink` (`ask.rs`), which explicitly authorizes nothing — hence a
/// separate type (0026 decision 2). Installed by the binary at startup; absent
/// means "no human on this surface" and every unmatched host is denied.
///
/// No `CancellationToken` parameter: `handle_conn` runs on a task spawned from
/// a process-lifetime accept loop and has no turn scope to borrow one from
/// (0026 decision 10). Cancellation is raced engine-side, inside the closure.
pub type EgressAskSink = Arc<dyn Fn(EgressAsk) -> BoxFuture<'static, EgressDecision> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct EgressAsk {
    pub session: String,
    /// The host the subprocess tried to reach, already normalized. Never a
    /// URL — the proxy sees only `CONNECT host:port` or a `Host:` header.
    pub host: String,
}

/// Three variants; the human sees two (0026 decision 17). `NoAnswer` covers
/// the deadline, a cancelled turn, a closed channel, and an absent sink: it
/// refuses the connection exactly like `Deny`, but is never written to
/// `SESSION_HOSTS`, because a timeout is not a decision and a human who
/// stepped away should be asked again rather than have silently denied a host
/// for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressDecision {
    Allow,
    Deny,
    NoAnswer,
}

tokio::task_local! {
    pub static NETWORK_SESSION: Arc<str>;
}

pub fn current_session() -> Option<Arc<str>> {
    NETWORK_SESSION.try_with(Arc::clone).ok()
}

struct AskHandler {
    sink: EgressAskSink,
    generation: u64,
}

static ASK_SINKS: LazyLock<Mutex<HashMap<String, AskHandler>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn set_ask_sink(session: &str, sink: EgressAskSink) -> AskSinkGuard {
    let generation = NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ASK_SINKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(session.to_string(), AskHandler { sink, generation });
    AskSinkGuard {
        session: session.to_string(),
        generation,
    }
}

pub struct AskSinkGuard {
    session: String,
    generation: u64,
}

impl Drop for AskSinkGuard {
    fn drop(&mut self) {
        let mut sinks = ASK_SINKS.lock().unwrap_or_else(PoisonError::into_inner);
        if sinks
            .get(&self.session)
            .is_some_and(|h| h.generation == self.generation)
        {
            sinks.remove(&self.session);
            SESSION_HOSTS
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.session);
        }
    }
}

/// Hosts decided this session, normalized. Separate from `POLICY`, which is
/// set-once by contract — an "allow" here must never widen the policy child
/// sessions inherit.
///
/// `LazyLock`, not a bare `static`: `HashMap::new` is not `const`.
static SESSION_HOSTS: LazyLock<RwLock<HashMap<String, HashMap<String, bool>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Asks in flight, so N concurrent connections to one host produce one prompt.
/// The first connection inserts and drives; the rest clone the receiver and
/// await the same answer.
///
/// This is a liveness requirement, not an optimization: a blocked connection
/// holds one of `MAX_PROXY_CONNS` permits while it waits, so without dedup one
/// `npm install` against a blocked registry wedges every later connection,
/// including allowed ones.
type InFlightTable = HashMap<(String, String), watch::Receiver<Option<EgressDecision>>>;

static IN_FLIGHT: LazyLock<Mutex<InFlightTable>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long a blocked connection waits for a human. Bounded because a pending
/// ask holds a proxy permit. The engine races the turn's cancellation token
/// independently; two guards, neither relying on the other.
const ASK_DEADLINE: Duration = Duration::from_secs(120);

#[cfg(test)]
static TEST_ASK_DEADLINE: LazyLock<RwLock<Option<Duration>>> = LazyLock::new(|| RwLock::new(None));

#[cfg(test)]
type BetweenChecks = HashMap<String, Box<dyn Fn(&str, &str) + Send>>;

#[cfg(test)]
static BETWEEN_CHECKS: LazyLock<Mutex<BetweenChecks>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
fn between_checks(session: &str, host: &str) {
    if let Some(hook) = BETWEEN_CHECKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(host)
    {
        hook(session, host);
    }
}

fn ask_target(claimed: Option<&str>) -> Option<(String, Option<(EgressAskSink, u64)>)> {
    let sinks = ASK_SINKS.lock().unwrap_or_else(PoisonError::into_inner);
    let live = |h: &AskHandler| (h.sink.clone(), h.generation);
    match claimed {
        Some(session) => Some((session.to_string(), sinks.get(session).map(live))),
        None if sinks.len() == 1 => sinks
            .iter()
            .next()
            .map(|(session, h)| (session.clone(), Some(live(h)))),
        None => None,
    }
}

fn has_ask_sink(claimed: Option<&str>) -> bool {
    ask_target(claimed).is_some_and(|(_, sink)| sink.is_some())
}

fn ask_deadline() -> Duration {
    #[cfg(test)]
    if let Some(deadline) = *TEST_ASK_DEADLINE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
    {
        return deadline;
    }
    ASK_DEADLINE
}

fn session_decision(session: &str, host: &str) -> Option<bool> {
    SESSION_HOSTS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(session)
        .and_then(|hosts| hosts.get(host).copied())
}

fn record_decision(session: &str, generation: u64, host: &str, allow: bool) {
    let sinks = ASK_SINKS.lock().unwrap_or_else(PoisonError::into_inner);
    if !sinks
        .get(session)
        .is_some_and(|h| h.generation == generation)
    {
        return;
    }
    SESSION_HOSTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(session.to_string())
        .or_default()
        .insert(host.to_string(), allow);
}

pub fn session_hosts(session: &str) -> Vec<(String, bool)> {
    let mut hosts: Vec<(String, bool)> = SESSION_HOSTS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(session)
        .map(|hosts| {
            hosts
                .iter()
                .map(|(host, allow)| (host.clone(), *allow))
                .collect()
        })
        .unwrap_or_default();
    hosts.sort();
    hosts
}

pub fn forget_session_host(session: &str, host: &str) -> bool {
    SESSION_HOSTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(session)
        .is_some_and(|hosts| hosts.remove(&normalize_host(host.trim())).is_some())
}

/// The `web_fetch`/`web_search` twin of the proxy's `decide_host`. Those tools
/// check egress *before* opening a socket, with no proxy round-trip, so
/// without this they would keep a second, private notion of what the human
/// decided. Returns `true` if the host may be reached after all.
///
/// `Off` never asks — the kernel refuses and there is no proxy in the path to
/// intercept anything, so there is nothing to ask about. Its refusal passes
/// straight through.
///
/// Redirects are deliberately not routed here: `redirect_policy` is a
/// synchronous reqwest callback with nowhere to await a human, so a redirect
/// into a denied host stays refused.
pub async fn decide_denied_host(host: &str) -> bool {
    if !matches!(policy(), EgressPolicy::Allowlist(_)) {
        return false;
    }
    resolve_host(host).await == EgressDecision::Allow
}

/// Removes the in-flight entry however the driver ends — answered, timed out,
/// panicked, or dropped because the client hung up. Without it a vanished
/// driver leaves an entry every later connection joins and instantly loses on,
/// denying the host for the rest of the process with nobody having been asked.
struct InFlightGuard((String, String));

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// Resolve a host the static allowlist did not match. Order: session table →
/// join an in-flight ask → drive a fresh one.
///
/// Public because `web_fetch`/`web_search` check egress before opening a
/// socket, with no proxy round-trip: routing their refusals through here is
/// what gives both paths one session table instead of two.
pub async fn resolve_host(host: &str) -> EgressDecision {
    resolve_host_for(current_session().as_deref(), host).await
}

async fn resolve_host_for(claimed: Option<&str>, host: &str) -> EgressDecision {
    let host = normalize_host(host);
    let Some((session, handler)) = ask_target(claimed) else {
        return EgressDecision::NoAnswer;
    };

    // 1. Already decided this session.
    if let Some(allow) = session_decision(&session, &host) {
        return if allow {
            EgressDecision::Allow
        } else {
            EgressDecision::Deny
        };
    }

    // 2. Join an in-flight ask, or become the driver. One lock, `entry`-style
    //    — never "check then insert", or two connections both drive and the
    //    human sees the stampede this whole mechanism exists to prevent.
    #[cfg(test)]
    between_checks(&session, &host);
    let key = (session.clone(), host.clone());
    let (mut rx, drive) = {
        let mut inflight = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        match inflight.get(&key) {
            Some(rx) => (rx.clone(), None),
            None => {
                if let Some(allow) = session_decision(&session, &host) {
                    return if allow {
                        EgressDecision::Allow
                    } else {
                        EgressDecision::Deny
                    };
                }
                let (tx, rx) = watch::channel(None);
                inflight.insert(key.clone(), rx.clone());
                (rx, Some(tx))
            }
        }
    };

    let Some(tx) = drive else {
        // Joiner: wait for the driver's answer. Read before awaiting — the
        // driver may already have written it. A vanished driver closes the
        // channel with no value, which denies.
        loop {
            if let Some(decision) = *rx.borrow_and_update() {
                return decision;
            }
            if rx.changed().await.is_err() {
                return EgressDecision::NoAnswer;
            }
        }
    };

    // 3. Driver. The guard clears the in-flight entry on every exit path.
    let _guard = InFlightGuard(key);
    let (decision, generation) = match handler {
        // No human on this surface (headless, or startup wiring that
        // deliberately never installs one) — deny by construction.
        None => (EgressDecision::NoAnswer, 0),
        Some((sink, generation)) => {
            let ask = EgressAsk {
                session: session.clone(),
                host: host.clone(),
            };
            // The sink is binary-supplied; a panic in it must deny, not leave
            // every joiner waiting on a channel that will never be written.
            let call = std::panic::AssertUnwindSafe(sink(ask)).catch_unwind();
            let decision = match tokio::time::timeout(ask_deadline(), call).await {
                Ok(Ok(decision)) => decision,
                Ok(Err(_panicked)) => EgressDecision::NoAnswer,
                Err(_elapsed) => EgressDecision::NoAnswer,
            };
            (decision, generation)
        }
    };

    // Record only real answers: a deadline, a panic, or a missing sink records
    // nothing, so the next connection asks again (0026 decision 5).
    match decision {
        EgressDecision::Allow => record_decision(&session, generation, &host, true),
        EgressDecision::Deny => record_decision(&session, generation, &host, false),
        EgressDecision::NoAnswer => {}
    }

    let _ = tx.send(Some(decision));
    decision
}

/// Lazily start the proxy (once per process) and return its port; `None` if
/// the listener could not bind.
async fn proxy_port(patterns: &'static [String]) -> Option<u16> {
    static PROXY: tokio::sync::OnceCell<Option<u16>> = tokio::sync::OnceCell::const_new();
    *PROXY.get_or_init(|| start_proxy(patterns)).await
}

/// Bind 127.0.0.1:0 and serve connections forever, one task each. No global
/// state beyond the listener; the allowlist is the static policy.
async fn start_proxy(patterns: &'static [String]) -> Option<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.ok()?;
    let port = listener.local_addr().ok()?.port();
    let credential = proxy_credential();
    let limit = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_PROXY_CONNS));
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                // Accepts stay cheap; *live* connections are capped. Over the
                // limit the client gets an immediate 503 rather than joining
                // an unbounded task queue.
                Ok((stream, _)) => match limit.clone().try_acquire_owned() {
                    Ok(permit) => {
                        tokio::spawn(handle_conn(stream, patterns, permit, credential));
                    }
                    Err(_) => {
                        tokio::spawn(async move {
                            let mut s = stream;
                            respond(
                                &mut s,
                                "503 Service Unavailable",
                                "hotl egress proxy: too many concurrent connections",
                            )
                            .await;
                        });
                    }
                },
                // Transient accept failure (fd pressure): back off, keep serving.
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            }
        }
    });
    Some(port)
}

/// One proxied connection: read the request head, check the target host,
/// tunnel or deny. The 403 body is an errors-as-prompts message — the model
/// sees it in tool output and learns which control blocked it.
async fn handle_conn(
    mut client: TcpStream,
    patterns: &'static [String],
    _permit: tokio::sync::OwnedSemaphorePermit, // released when the conn ends
    credential: Option<&'static str>,
) {
    // Read until the end of the head (CRLFCRLF), capped and time-bounded.
    let read_head = async {
        let mut buf: Vec<u8> = Vec::with_capacity(1024);
        loop {
            if let Some(end) = find_head_end(&buf) {
                return Some((buf, end));
            }
            if buf.len() >= MAX_HEAD {
                return None;
            }
            let mut chunk = [0u8; 4096];
            match client.read(&mut chunk).await {
                Ok(0) | Err(_) => return None, // client went away mid-head
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    };
    let Ok(head_read) = tokio::time::timeout(HEAD_TIMEOUT, read_head).await else {
        return respond(
            &mut client,
            "408 Request Timeout",
            "request head not completed",
        )
        .await;
    };
    let Some((buf, head_end)) = head_read else {
        return;
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    // INVARIANT: only a caller holding this session's credential can spend the
    // egress allowlist. Enforced by `the_proxy_requires_its_credential`.
    let Some(claimed) = proxy_session(&head, credential) else {
        return respond(
            &mut client,
            "407 Proxy Authentication Required",
            "hotl egress proxy: this proxy serves only the hotl session that started it",
        )
        .await;
    };
    let mut parts = head.lines().next().unwrap_or("").split_ascii_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));

    if method == "CONNECT" {
        // CONNECT host:port — establish a blind tunnel (TLS goes through here).
        let Some((host, port)) = split_host_port(target, None) else {
            return respond(&mut client, "400 Bad Request", "malformed CONNECT target").await;
        };
        // Order matters: the 200 below goes out only after the decision, or
        // the client learns the connection was allowed before the human said
        // anything.
        if !host_matches(&host, patterns)
            && !decide_host(&mut client, claimed.as_deref(), &host).await
        {
            return;
        }
        let Ok(mut upstream) = TcpStream::connect((host.as_str(), port)).await else {
            return respond(&mut client, "502 Bad Gateway", "upstream connect failed").await;
        };
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        // Bytes the client pipelined past the head belong to the tunnel.
        tunnel(&mut client, &mut upstream, &buf[head_end..]).await;
        return;
    }

    // Absolute-form plain HTTP (`GET http://host/path`), Host header fallback.
    let Some((host, port)) = http_target(target, &head) else {
        return respond(&mut client, "400 Bad Request", "no target host in request").await;
    };
    if !host_matches(&host, patterns) && !decide_host(&mut client, claimed.as_deref(), &host).await
    {
        return;
    }
    let Ok(mut upstream) = TcpStream::connect((host.as_str(), port)).await else {
        return respond(&mut client, "502 Bad Gateway", "upstream connect failed").await;
    };
    // Forward everything already read (head + any pipelined bytes), then relay.
    tunnel(&mut client, &mut upstream, &buf).await;
}

/// Decide whether a host the allowlist did not match may be reached. Returns
/// `true` to tunnel; on `false` the 403 has already been written.
async fn decide_host(client: &mut TcpStream, claimed: Option<&str>, host: &str) -> bool {
    if resolve_host_for(claimed, host).await == EgressDecision::Allow {
        return true;
    }
    let body = match has_ask_sink(claimed) {
        // Byte-identical to the pre-0026 body: existing tests assert on it and
        // the model reads it as an errors-as-prompt.
        true => format!("hotl egress: \"{host}\" is not in [network].allow"),
        // No human on this surface, so say what the human reading the
        // transcript can actually do about it.
        false => format!(
            "hotl egress: \"{host}\" is not in [network].allow \
             (no interactive surface — add it to config.toml or run interactively)"
        ),
    };
    respond(client, "403 Forbidden", &body).await;
    false
}

async fn respond(client: &mut TcpStream, status: &str, body: &str) {
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = client.write_all(reply.as_bytes()).await;
    let _ = client.shutdown().await;
}

/// Send `prelude` upstream, then relay both directions until either side closes.
async fn tunnel(client: &mut TcpStream, upstream: &mut TcpStream, prelude: &[u8]) {
    if !prelude.is_empty() && upstream.write_all(prelude).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(client, upstream).await;
}

/// Index just past the head terminator (`\r\n\r\n`), if present.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// The (host, port) of a non-CONNECT request: absolute-form URI first, the
/// Host header as fallback. Default port 80.
fn http_target(target: &str, head: &str) -> Option<(String, u16)> {
    let authority = match target.strip_prefix("http://") {
        Some(rest) => rest.split(['/', '?']).next().unwrap_or("").to_string(),
        None => host_header(head)?,
    };
    split_host_port(&authority, Some(80))
}

/// The `Host` header, or `None` when there is not exactly one. Two `Host`
/// headers let the policy check one value while the upstream honors the other
/// — request smuggling by construction, so it is refused (400), not resolved.
///
/// INVARIANT: exactly one `Host` header reaches the policy check. Enforced by
/// `duplicate_host_headers_are_refused_not_silently_first_wins`.
fn host_header(head: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for line in head.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("host") {
            continue;
        }
        if found.is_some() {
            return None; // more than one
        }
        found = Some(value.trim().to_string());
    }
    found
}

/// Split `host[:port]` (brackets tolerated for IPv6 literals). With no
/// explicit port, `default` applies — `None` means a port is required.
fn split_host_port(authority: &str, default: Option<u16>) -> Option<(String, u16)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        let port = match rest.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default?,
        };
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            Some((host.to_string(), port.parse().ok()?))
        }
        _ => Some((authority.to_string(), default?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static SINK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    static NEXT_TEST_SESSION: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    fn test_session_id() -> String {
        format!(
            "test-session-{}",
            NEXT_TEST_SESSION.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        )
    }

    /// Installs a sink (and a short deadline) for the life of the guard.
    struct SinkGuard {
        session: String,
        sink: Option<AskSinkGuard>,
        /// Held, never read: the point is that no other sink test runs while
        /// this one owns the cell.
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl SinkGuard {
        fn install(sink: EgressAskSink, deadline: Duration) -> Self {
            let lock = SINK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            *TEST_ASK_DEADLINE
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(deadline);
            let session = test_session_id();
            let guard = set_ask_sink(&session, sink);
            Self {
                session,
                sink: Some(guard),
                _lock: lock,
            }
        }

        /// No sink at all — the headless posture.
        fn none() -> Self {
            let lock = SINK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            *TEST_ASK_DEADLINE
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
            Self {
                session: test_session_id(),
                sink: None,
                _lock: lock,
            }
        }
    }

    impl Drop for SinkGuard {
        fn drop(&mut self) {
            self.sink.take();
            *TEST_ASK_DEADLINE
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    fn recorded(host: &str) -> bool {
        SESSION_HOSTS
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .any(|hosts| hosts.contains_key(host))
    }

    /// A sink that answers `decision` for exactly one host and counts how
    /// often it was consulted about it — the counter is how "one prompt per
    /// host" is asserted.
    ///
    /// Host-scoped on purpose: the cell is process-wide, so a sink that
    /// answered unconditionally would also answer for whatever host an
    /// unrelated proxy test happens to be probing at the same moment.
    /// Everything else gets `NoAnswer`, which refuses and records nothing.
    fn counting_sink(
        host: &'static str,
        decision: EgressDecision,
    ) -> (EgressAskSink, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let sink: EgressAskSink = Arc::new(move |ask: EgressAsk| {
            let answer = if ask.host == host {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                decision
            } else {
                EgressDecision::NoAnswer
            };
            Box::pin(async move { answer })
        });
        (sink, calls)
    }

    fn patterns(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn host_allowed_matrix() {
        let p = patterns(&["github.com", "*.crates.io"]);
        // Exact.
        assert!(host_matches("github.com", &p));
        assert!(!host_matches("api.github.com", &p)); // exact is not a wildcard
                                                      // Wildcard covers the apex and every subdomain depth.
        assert!(host_matches("crates.io", &p));
        assert!(host_matches("static.crates.io", &p));
        assert!(host_matches("a.b.crates.io", &p));
        // Case-insensitive both sides; trailing dot stripped.
        assert!(host_matches("GitHub.COM", &p));
        assert!(host_matches("github.com.", &p));
        assert!(host_matches(
            "Static.Crates.IO",
            &patterns(&["*.CRATES.io"])
        ));
        // No suffix tricks: evilcrates.io is not *.crates.io.
        assert!(!host_matches("evilcrates.io", &p));
        assert!(!host_matches("crates.io.evil.example", &p));
        // No match, and the empty list allows nothing.
        assert!(!host_matches("example.com", &p));
        assert!(!host_matches("github.com", &[]));
    }

    #[test]
    fn the_linux_allowlist_label_says_any_host_on_the_proxy_port() {
        let allow = EgressPolicy::Allowlist(patterns(&["github.com", "*.crates.io"]));
        assert_eq!(
            label_for(&allow, Ok(()), true, true).as_deref(),
            Some("net:allow(2,any-host-on-proxy-port)")
        );
        assert_eq!(
            label_for(&allow, Ok(()), true, false).as_deref(),
            Some("net:allow(2,any-host-on-proxy-port)")
        );
        assert_eq!(
            label_for(&allow, Ok(()), false, false).as_deref(),
            Some("net:allow(2)")
        );
        assert_eq!(
            label_for(&allow, Err("no floor".into()), true, true).as_deref(),
            Some("NET:UNENFORCED(no floor)")
        );
    }

    #[test]
    fn the_off_label_says_tcp_only_when_the_filter_is_missing() {
        assert_eq!(
            label_for(&EgressPolicy::Off, Ok(()), true, false).as_deref(),
            Some("net:off(tcp-only)")
        );
        assert_eq!(
            label_for(&EgressPolicy::Off, Ok(()), true, true).as_deref(),
            Some("net:off")
        );
        assert_eq!(
            label_for(&EgressPolicy::Off, Ok(()), false, false).as_deref(),
            Some("net:off")
        );
        assert_eq!(label_for(&EgressPolicy::Open, Ok(()), true, false), None);
    }

    /// Task 1: `host_allowed` is the pre-request egress check `web_fetch`/
    /// `web_search` consult — same policy bash's proxy uses, no subprocess,
    /// no second allowlist. `Open` (the default) yields `NoPolicy` — the
    /// caller still asks; `Off` denies every host; `Allowlist` matches like
    /// the proxy does, with a prompt-shaped reason on denial.
    #[test]
    fn host_allowed_reads_the_configured_policy() {
        let allow = EgressPolicy::Allowlist(patterns(&["github.com", "*.crates.io"]));
        assert_eq!(verdict_for("github.com", &allow), HostVerdict::Allowed);
        assert_eq!(verdict_for("api.crates.io", &allow), HostVerdict::Allowed);
        match verdict_for("evil.com", &allow) {
            HostVerdict::Denied(reason) => {
                assert!(reason.contains("evil.com") && reason.contains("[network] allow"));
            }
            other => panic!("expected Denied, got {other:?}"),
        }

        assert_eq!(
            verdict_for("anything.example", &EgressPolicy::Open),
            HostVerdict::NoPolicy
        );

        match verdict_for("anything.example", &EgressPolicy::Off) {
            HostVerdict::Denied(reason) => assert!(reason.contains("egress is off")),
            other => panic!("expected Denied, got {other:?}"),
        }

        // The public entrypoint reads the (unset-in-tests, so default Open)
        // process-wide policy.
        assert_eq!(host_allowed("anything.example"), HostVerdict::NoPolicy);
    }

    /// 0026 watch-out 8: every host on the starter list is one hotl asserts is
    /// fine to reach by default. A wildcard would make that set unenumerable,
    /// so widening it has to be a deliberate edit to this test too.
    #[test]
    fn starter_allow_has_no_wildcards() {
        assert!(STARTER_ALLOW.iter().all(|host| !host.contains('*')));
    }

    #[test]
    fn starter_allow_is_lowercase_and_has_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for host in STARTER_ALLOW {
            assert_eq!(*host, normalize_host(host), "{host} is not normalized");
            assert!(seen.insert(*host), "{host} appears twice");
        }
    }

    #[test]
    fn head_and_target_parsing() {
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n\r\nbody"), Some(18));
        assert_eq!(find_head_end(b"partial\r\n"), None);
        assert_eq!(
            split_host_port("example.com:443", None),
            Some(("example.com".into(), 443))
        );
        assert_eq!(split_host_port("example.com", None), None); // CONNECT needs a port
        assert_eq!(
            split_host_port("example.com", Some(80)),
            Some(("example.com".into(), 80))
        );
        assert_eq!(
            split_host_port("[::1]:8080", None),
            Some(("::1".into(), 8080))
        );
        assert_eq!(
            http_target("http://example.com:8080/path", ""),
            Some(("example.com".into(), 8080))
        );
        assert_eq!(
            http_target("http://example.com/path", ""),
            Some(("example.com".into(), 80))
        );
        // Origin-form falls back to the Host header.
        assert_eq!(
            http_target(
                "/path",
                "GET /path HTTP/1.1\r\nHost: fallback.example:81\r\n"
            ),
            Some(("fallback.example".into(), 81))
        );
        assert_eq!(http_target("/path", "GET /path HTTP/1.1\r\n"), None);
    }

    /// Spawn a proxy loop on an ephemeral port with the given allowlist and
    /// (optionally) a required credential — the same shape `start_proxy`
    /// builds, so the tests exercise the production `handle_conn`.
    async fn test_proxy_with(allow: &[&str], credential: Option<&'static str>) -> u16 {
        let patterns: &'static [String] = Box::leak(Box::new(patterns(allow)));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let limit = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_PROXY_CONNS));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if let Ok(permit) = limit.clone().try_acquire_owned() {
                    tokio::spawn(handle_conn(stream, patterns, permit, credential));
                }
            }
        });
        port
    }

    async fn test_proxy(allow: &[&str]) -> u16 {
        test_proxy_with(allow, None).await
    }

    async fn test_proxy_authed(allow: &[&str], secret: &str) -> u16 {
        let token: &'static str = Box::leak(secret.to_string().into_boxed_str());
        test_proxy_with(allow, Some(token)).await
    }

    #[hotl_test_macros::test]
    async fn an_unfinished_head_does_not_hold_the_connection_forever() {
        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(b"CONNECT 127.0.0.1:1 HTTP/1.1\r\n")
            .await
            .unwrap(); // no CRLFCRLF
        let mut reply = String::new();
        let read = tokio::time::timeout(
            HEAD_TIMEOUT + std::time::Duration::from_secs(2),
            client.read_to_string(&mut reply),
        )
        .await;
        assert!(
            read.is_ok(),
            "the proxy must close an idle half-open request head"
        );
        assert!(
            reply.is_empty() || reply.starts_with("HTTP/1.1 408"),
            "got: {reply}"
        );
    }

    #[test]
    fn duplicate_host_headers_are_refused_not_silently_first_wins() {
        assert_eq!(
            host_header("GET / HTTP/1.1\r\nHost: a.example\r\n"),
            Some("a.example".to_string())
        );
        assert_eq!(
            host_header("GET / HTTP/1.1\r\nHost: a.example\r\nhost: b.example\r\n"),
            None,
            "two Host headers is a smuggling attempt, not a first-wins choice"
        );
        assert_eq!(
            http_target("/p", "GET /p HTTP/1.1\r\nHost: a\r\nHost: b\r\n"),
            None
        );
    }

    #[hotl_test_macros::test]
    async fn the_proxy_requires_its_credential() {
        let proxy = test_proxy_authed(&["127.0.0.1"], "s3cret").await;
        // No credential: 407, and no tunnel.
        let mut anon = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        anon.write_all(b"CONNECT 127.0.0.1:1 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        anon.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 407"), "got: {reply}");
        // With it: the request reaches the policy check (403 for an unlisted host).
        let mut authed = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        let cred = basic_auth_value("hotl", "s3cret");
        authed
            .write_all(
                format!("CONNECT evil.example:443 HTTP/1.1\r\nproxy-authorization: {cred}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut reply = String::new();
        authed.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"), "got: {reply}");
    }

    #[test]
    fn basic_auth_encodes_like_rfc7617() {
        assert_eq!(basic_auth_value("hotl", "s3cret"), "Basic aG90bDpzM2NyZXQ=");
        assert_eq!(basic_auth_value("a", "b"), "Basic YTpi"); // 3 bytes → no pad
        assert_eq!(basic_auth_value("a", "bc"), "Basic YTpiYw=="); // 4 bytes → two pads
    }

    async fn read_until_head_end(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        while find_head_end(&buf).is_none() {
            let mut chunk = [0u8; 1024];
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[hotl_test_macros::test]
    async fn connect_tunnels_bytes_both_ways() {
        // Local TCP "origin": reads 4 bytes, answers `pong`.
        let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = origin.accept().await.unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            s.write_all(b"pong").await.unwrap();
        });

        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(format!("CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let reply = read_until_head_end(&mut client).await;
        assert!(
            reply.starts_with("HTTP/1.1 200"),
            "expected tunnel established, got: {reply}"
        );
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
    }

    #[hotl_test_macros::test]
    async fn connect_to_unlisted_host_is_403() {
        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(b"CONNECT evil.example:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"), "got: {reply}");
        assert!(
            reply.contains("hotl egress: \"evil.example\" is not in [network].allow"),
            "the deny body must be the errors-as-prompts message: {reply}"
        );
    }

    #[hotl_test_macros::test]
    async fn absolute_form_get_forwards_to_origin() {
        // Local HTTP origin: consume the head, answer 200 `ok`.
        let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = origin.accept().await.unwrap();
            let head = read_until_head_end(&mut s).await;
            assert!(
                head.starts_with("GET "),
                "origin should see the GET: {head}"
            );
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(
                format!("GET http://127.0.0.1:{origin_port}/x HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "got: {reply}");
        assert!(reply.ends_with("ok"));
    }

    // --- the shown-hosts rule (0026 Task 4) --------------------------------

    /// Parse-based, never substring-based. The userinfo row is the one that
    /// matters: a reader's eye lands on `good.com` while the connection goes
    /// to `evil.com`, so that summary must be worth nothing.
    #[test]
    fn hosts_shown_in_is_parse_based() {
        let cases: &[(&str, &[&str])] = &[
            ("curl https://docs.example.com/x", &["docs.example.com"]),
            ("curl https://good.com@evil.com/", &[]),
            ("curl https://user:pw@x.com/", &[]),
            ("curl https://EXAMPLE.com./", &["example.com"]),
            ("curl http://127.0.0.1:8080/", &["127.0.0.1"]),
            ("echo \"not a url: example.com\"", &[]),
            ("curl https://a.com https://b.com", &["a.com", "b.com"]),
            ("curl \"https://x.com#@y.com\"", &["x.com"]),
            ("curl https://x.com,", &["x.com"]),
            ("git clone git@github.com:o/r", &[]),
        ];
        for (input, expected) in cases {
            let got = hosts_shown_in(input);
            assert_eq!(
                &got.iter().map(String::as_str).collect::<Vec<_>>(),
                expected,
                "for {input:?}"
            );
        }
    }

    #[test]
    fn show_is_refcounted_across_overlapping_guards() {
        let outer = show_hosts("refcount", vec!["refcount.example".into()]);
        let inner = show_hosts("refcount", vec!["refcount.example".into()]);
        assert!(host_was_shown("refcount", "refcount.example"));
        drop(inner);
        assert!(
            host_was_shown("refcount", "refcount.example"),
            "one of two parallel calls finishing must not un-show the host"
        );
        drop(outer);
        assert!(!host_was_shown("refcount", "refcount.example"));
    }

    #[test]
    fn guard_drop_unshows_even_on_panic() {
        let caught = std::panic::catch_unwind(|| {
            let _guard = show_hosts("panicky", vec!["panicky.example".into()]);
            panic!("deliberate");
        });
        assert!(caught.is_err());
        assert!(
            !host_was_shown("panicky", "panicky.example"),
            "a panicking call must not leave a standing egress suppression"
        );
    }

    /// The registry is a live-call view, never a grant: nothing it holds is
    /// written to the session table.
    #[test]
    fn shown_hosts_are_matched_normalized() {
        let _guard = show_hosts(
            "normalized",
            hosts_shown_in("curl https://Normalized.Example./x"),
        );
        assert!(host_was_shown("normalized", "normalized.example"));
        assert!(host_was_shown("normalized", "NORMALIZED.EXAMPLE."));
        assert!(!host_was_shown("another", "normalized.example"));
        assert!(!recorded("normalized.example"));
    }

    // --- the egress ask (0026 Tasks 2 and 3) -------------------------------

    /// The headless posture: no sink installed. Denies, does not hang, and
    /// leaves the session table alone so an interactive surface later in the
    /// same process still gets to ask.
    #[hotl_test_macros::test]
    async fn absent_sink_denies() {
        let _guard = SinkGuard::none();
        assert_eq!(
            resolve_host("absent-sink.example").await,
            EgressDecision::NoAnswer
        );
        assert!(!recorded("absent-sink.example"));
    }

    /// A timeout is not a decision (0026 decision 5): the connection is
    /// refused, but nothing is written, so a human who stepped away is asked
    /// again rather than having silently denied the host for the session.
    #[hotl_test_macros::test]
    async fn deadline_denies_without_recording() {
        let never: EgressAskSink =
            Arc::new(|_ask| Box::pin(std::future::pending::<EgressDecision>()));
        let _guard = SinkGuard::install(never, Duration::from_millis(50));
        let started = std::time::Instant::now();
        assert_eq!(
            resolve_host("deadline.example").await,
            EgressDecision::NoAnswer
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the deadline did not fire"
        );
        assert!(!recorded("deadline.example"));
    }

    #[hotl_test_macros::test]
    async fn answered_deny_is_recorded() {
        let (sink, calls) = counting_sink("answered-deny.example", EgressDecision::Deny);
        let _guard = SinkGuard::install(sink, Duration::from_secs(5));
        assert_eq!(
            resolve_host("answered-deny.example").await,
            EgressDecision::Deny
        );
        assert_eq!(
            resolve_host("answered-deny.example").await,
            EgressDecision::Deny
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a deny is remembered, so a retry loop cannot use the human as a rate limiter"
        );
    }

    #[hotl_test_macros::test]
    async fn answered_allow_is_recorded() {
        let (sink, calls) = counting_sink("answered-allow.example", EgressDecision::Allow);
        let _guard = SinkGuard::install(sink, Duration::from_secs(5));
        assert_eq!(
            resolve_host("answered-allow.example").await,
            EgressDecision::Allow
        );
        assert_eq!(
            resolve_host("answered-allow.example").await,
            EgressDecision::Allow
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// One `npm install` opens many connections at once. Without the dedup the
    /// human gets a stampede of identical prompts *and* the proxy semaphore
    /// fills with blocked handlers — a liveness bug, not just noise.
    #[hotl_test_macros::test]
    async fn concurrent_asks_for_one_host_produce_one_prompt() {
        let slow: EgressAskSink = Arc::new(|ask: EgressAsk| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                if ask.host == "stampede.example" {
                    STAMPEDE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    EgressDecision::Allow
                } else {
                    EgressDecision::NoAnswer
                }
            })
        });
        let _guard = SinkGuard::install(slow, Duration::from_secs(5));
        let mut tasks = Vec::new();
        for _ in 0..20 {
            tasks.push(tokio::spawn(resolve_host("stampede.example")));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), EgressDecision::Allow);
        }
        assert_eq!(
            STAMPEDE_CALLS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "20 concurrent connections must produce exactly one prompt"
        );
    }

    static STAMPEDE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[hotl_test_macros::test]
    async fn a_host_answered_just_before_a_connection_looks_for_an_ask_is_not_asked_again() {
        let (sink, calls) = counting_sink("answered-meanwhile.example", EgressDecision::Allow);
        let _guard = SinkGuard::install(sink, Duration::from_secs(5));
        BETWEEN_CHECKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                "answered-meanwhile.example".into(),
                Box::new(|session, host| {
                    let generation = ASK_SINKS
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(session)
                        .map(|h| h.generation)
                        .unwrap();
                    record_decision(session, generation, host, true);
                }),
            );
        let decision = resolve_host("answered-meanwhile.example").await;
        BETWEEN_CHECKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove("answered-meanwhile.example");
        assert_eq!(decision, EgressDecision::Allow);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a host answered a moment ago must not be asked about again"
        );
    }

    /// A panicking sink must deny — and must not leave the in-flight entry
    /// behind, or every later connection to that host joins a channel nobody
    /// will ever write.
    #[hotl_test_macros::test]
    async fn a_panicking_sink_denies() {
        let boom: EgressAskSink = Arc::new(|ask: EgressAsk| {
            Box::pin(async move {
                assert_ne!(ask.host, "panic.example", "deliberate test panic");
                EgressDecision::NoAnswer
            })
        });
        let _guard = SinkGuard::install(boom, Duration::from_secs(5));
        assert_eq!(
            resolve_host("panic.example").await,
            EgressDecision::NoAnswer
        );
        assert!(!IN_FLIGHT
            .lock()
            .unwrap()
            .keys()
            .any(|(_, host)| host == "panic.example"));
        assert!(!recorded("panic.example"));
    }

    /// Watch-out 5: if the table and `host_matches` normalized differently, a
    /// host could be "allowed" in one and rejected by the other — a bug that
    /// presents as the prompt reappearing forever.
    #[hotl_test_macros::test]
    async fn host_normalization_is_shared_with_the_matcher() {
        let (sink, calls) = counting_sink("normalize.example", EgressDecision::Allow);
        let _guard = SinkGuard::install(sink, Duration::from_secs(5));
        assert_eq!(
            resolve_host("Normalize.EXAMPLE.").await,
            EgressDecision::Allow
        );
        assert_eq!(
            resolve_host("normalize.example").await,
            EgressDecision::Allow
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(host_matches(
            "Normalize.EXAMPLE.",
            &patterns(&["normalize.example"])
        ));
    }

    /// Task 3's regression guard for every existing deployment: with nothing
    /// installed the proxy behaves exactly as it did before 0026.
    #[hotl_test_macros::test]
    async fn unlisted_host_with_no_sink_is_still_403() {
        let _guard = SinkGuard::none();
        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(b"CONNECT no-sink.example:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"), "got: {reply}");
        assert!(
            reply.contains("hotl egress: \"no-sink.example\" is not in [network].allow"),
            "got: {reply}"
        );
        assert!(
            reply.contains("no interactive surface"),
            "with no human to ask, say what the reader can do instead: {reply}"
        );
    }

    /// Watch-out 4: the model reads the deny body and adapts. When a sink is
    /// installed and the human says no, that body must be byte-identical to
    /// the pre-0026 one.
    #[hotl_test_macros::test]
    async fn the_403_body_is_unchanged_when_a_sink_is_installed() {
        let (sink, _calls) = counting_sink("body.example", EgressDecision::Deny);
        let _guard = SinkGuard::install(sink, Duration::from_secs(5));
        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(b"CONNECT body.example:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        let body = reply.rsplit("\r\n\r\n").next().unwrap();
        assert_eq!(
            body,
            "hotl egress: \"body.example\" is not in [network].allow"
        );
    }

    /// A human `y` tunnels, and the next connection to that host does not ask
    /// again.
    #[hotl_test_macros::test]
    async fn allow_tunnels_and_the_second_connection_does_not_ask() {
        // A local origin standing in for the granted host.
        let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = origin.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4];
                    let _ = s.read_exact(&mut buf).await;
                    let _ = s.write_all(b"pong").await;
                });
            }
        });
        let (sink, calls) = counting_sink("127.0.0.1", EgressDecision::Allow);
        // Empty allowlist, so 127.0.0.1 reaches the ask rather than matching.
        let _guard = SinkGuard::install(sink, Duration::from_secs(5));
        let proxy = test_proxy(&[]).await;
        for _ in 0..2 {
            let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
            client
                .write_all(format!("CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let reply = read_until_head_end(&mut client).await;
            assert!(reply.starts_with("HTTP/1.1 200"), "got: {reply}");
            client.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            client.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"pong");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Watch-out 7: the `200 Connection Established` must not go out before
    /// the human has answered, or the client believes it is already through.
    #[hotl_test_macros::test]
    async fn connect_does_not_send_200_before_the_decision() {
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let blocking: EgressAskSink = Arc::new(move |ask: EgressAsk| {
            let mut rx = release_rx.clone();
            Box::pin(async move {
                if ask.host != "blocking.example" {
                    return EgressDecision::NoAnswer;
                }
                while !*rx.borrow_and_update() {
                    if rx.changed().await.is_err() {
                        return EgressDecision::NoAnswer;
                    }
                }
                EgressDecision::Deny
            })
        });
        let _guard = SinkGuard::install(blocking, Duration::from_secs(10));
        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(b"CONNECT blocking.example:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut byte = [0u8; 1];
        let peeked = tokio::time::timeout(Duration::from_millis(200), client.read(&mut byte)).await;
        assert!(
            peeked.is_err(),
            "the proxy answered before the human did: {byte:?}"
        );
        release_tx.send(true).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"), "got: {reply}");
    }

    /// A deny is remembered symmetrically with an allow, so a retrying command
    /// cannot use the human as a rate limiter.
    #[hotl_test_macros::test]
    async fn deny_is_remembered_for_the_session() {
        let (sink, calls) = counting_sink("remembered.example", EgressDecision::Deny);
        let _guard = SinkGuard::install(sink, Duration::from_secs(5));
        let proxy = test_proxy(&["127.0.0.1"]).await;
        for _ in 0..2 {
            let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
            client
                .write_all(b"CONNECT remembered.example:443 HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).await.unwrap();
            assert!(reply.starts_with("HTTP/1.1 403"), "got: {reply}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[hotl_test_macros::test]
    async fn a_second_ask_handler_replaces_the_first() {
        let held = SinkGuard::none();
        let (first, first_calls) = counting_sink("replaced.example", EgressDecision::Deny);
        let (second, second_calls) = counting_sink("replaced.example", EgressDecision::Allow);
        let first_guard = set_ask_sink(&held.session, first);
        let _second_guard = set_ask_sink(&held.session, second);
        drop(first_guard);
        let session: Arc<str> = held.session.as_str().into();
        assert_eq!(
            NETWORK_SESSION
                .scope(session, resolve_host("replaced.example"))
                .await,
            EgressDecision::Allow
        );
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[hotl_test_macros::test]
    async fn a_host_allowed_in_one_session_is_asked_again_in_the_next() {
        let (first, first_calls) = counting_sink("next-session.example", EgressDecision::Allow);
        let guard = SinkGuard::install(first, Duration::from_secs(5));
        assert_eq!(
            resolve_host("next-session.example").await,
            EgressDecision::Allow
        );
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(guard);
        let (second, second_calls) = counting_sink("next-session.example", EgressDecision::Deny);
        let _guard = SinkGuard::install(second, Duration::from_secs(5));
        assert_eq!(
            resolve_host("next-session.example").await,
            EgressDecision::Deny
        );
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[hotl_test_macros::test]
    async fn two_live_sessions_each_get_their_own_network_ask() {
        let _held = SinkGuard::none();
        let (sink_a, calls_a) = counting_sink("two-sessions.example", EgressDecision::Allow);
        let (sink_b, calls_b) = counting_sink("two-sessions.example", EgressDecision::Deny);
        let session_a = test_session_id();
        let session_b = test_session_id();
        let _guard_a = set_ask_sink(&session_a, sink_a);
        let _guard_b = set_ask_sink(&session_b, sink_b);
        assert_eq!(
            NETWORK_SESSION
                .scope(
                    session_a.as_str().into(),
                    resolve_host("two-sessions.example")
                )
                .await,
            EgressDecision::Allow
        );
        assert_eq!(calls_a.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(calls_b.load(std::sync::atomic::Ordering::SeqCst), 0);
        let proxy = test_proxy_authed(&[], "two-token").await;
        let cred = basic_auth_value(&format!("hotl-{session_b}"), "two-token");
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(
                format!(
                    "CONNECT two-sessions.example:443 HTTP/1.1\r\nproxy-authorization: {cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut reply = String::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_string(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"), "got: {reply}");
        assert_eq!(calls_a.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(calls_b.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn shown_or_counted(
        host: &'static str,
    ) -> (EgressAskSink, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let sink: EgressAskSink = Arc::new(move |ask: EgressAsk| {
            let answer = if host_was_shown(&ask.session, &ask.host) {
                EgressDecision::Allow
            } else if ask.host == host {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                EgressDecision::Deny
            } else {
                EgressDecision::NoAnswer
            };
            Box::pin(async move { answer })
        });
        (sink, calls)
    }

    #[hotl_test_macros::test]
    async fn a_host_shown_in_one_session_does_not_let_another_through() {
        let _held = SinkGuard::none();
        let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        let (sink_a, calls_a) = shown_or_counted("127.0.0.1");
        let (sink_b, calls_b) = shown_or_counted("127.0.0.1");
        let session_a = test_session_id();
        let session_b = test_session_id();
        let _guard_a = set_ask_sink(&session_a, sink_a);
        let _guard_b = set_ask_sink(&session_b, sink_b);
        let _shown = show_hosts(&session_a, vec!["127.0.0.1".into()]);
        let proxy = test_proxy_authed(&[], "shown-token").await;
        let cred = basic_auth_value(&format!("hotl-{session_b}"), "shown-token");
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(
                format!(
                    "CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\nproxy-authorization: {cred}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(10), read_until_head_end(&mut client))
            .await
            .expect("the proxy never answered");
        assert!(
            reply.starts_with("HTTP/1.1 403"),
            "a host shown in session A let session B's connection through: {reply}"
        );
        assert_eq!(calls_b.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            NETWORK_SESSION
                .scope(session_a.as_str().into(), resolve_host("127.0.0.1"))
                .await,
            EgressDecision::Allow
        );
        assert_eq!(calls_a.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[hotl_test_macros::test]
    async fn an_ask_in_one_session_is_not_answered_by_another() {
        let _held = SinkGuard::none();
        let (asked_tx, mut asked_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let waiting: EgressAskSink = Arc::new(move |ask: EgressAsk| {
            let asked = asked_tx.clone();
            let mut release = release_rx.clone();
            Box::pin(async move {
                if ask.host != "one-ask.example" {
                    return EgressDecision::NoAnswer;
                }
                let _ = asked.send(());
                while !*release.borrow_and_update() {
                    if release.changed().await.is_err() {
                        return EgressDecision::NoAnswer;
                    }
                }
                EgressDecision::Allow
            })
        });
        let (sink_b, calls_b) = counting_sink("one-ask.example", EgressDecision::Deny);
        let session_a = test_session_id();
        let session_b = test_session_id();
        let _guard_a = set_ask_sink(&session_a, waiting);
        let _guard_b = set_ask_sink(&session_b, sink_b);
        let ask_a = tokio::spawn(
            NETWORK_SESSION.scope(session_a.as_str().into(), resolve_host("one-ask.example")),
        );
        tokio::time::timeout(Duration::from_secs(10), asked_rx.recv())
            .await
            .expect("session A was never asked")
            .unwrap();
        let in_b = tokio::time::timeout(
            Duration::from_secs(10),
            NETWORK_SESSION.scope(session_b.as_str().into(), resolve_host("one-ask.example")),
        )
        .await
        .expect("session B waited on session A's ask");
        assert_eq!(in_b, EgressDecision::Deny);
        assert_eq!(calls_b.load(std::sync::atomic::Ordering::SeqCst), 1);
        release_tx.send(true).unwrap();
        let in_a = tokio::time::timeout(Duration::from_secs(10), ask_a)
            .await
            .expect("session A's ask did not finish")
            .unwrap();
        assert_eq!(in_a, EgressDecision::Allow);
        assert_eq!(session_decision(&session_a, "one-ask.example"), Some(true));
        assert_eq!(session_decision(&session_b, "one-ask.example"), Some(false));
    }

    #[hotl_test_macros::test]
    async fn a_request_without_a_session_id_goes_to_the_only_live_session() {
        let (sink, calls) = counting_sink("no-id.example", EgressDecision::Deny);
        let held = SinkGuard::install(sink, Duration::from_secs(5));
        let proxy = test_proxy(&[]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        client
            .write_all(b"CONNECT no-id.example:443 HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_string(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert!(reply.starts_with("HTTP/1.1 403"), "got: {reply}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (other, other_calls) = counting_sink("no-id-two.example", EgressDecision::Allow);
        let _other_guard = set_ask_sink(&test_session_id(), other);
        assert_eq!(
            resolve_host("no-id-two.example").await,
            EgressDecision::NoAnswer
        );
        assert_eq!(other_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(held);
    }

    #[hotl_test_macros::test]
    async fn ending_a_session_forgets_its_allowed_hosts() {
        let held = SinkGuard::none();
        let (sink, _calls) = counting_sink("forgotten.example", EgressDecision::Allow);
        let guard = set_ask_sink(&held.session, sink);
        let session: Arc<str> = held.session.as_str().into();
        assert_eq!(
            NETWORK_SESSION
                .scope(session.clone(), resolve_host("forgotten.example"))
                .await,
            EgressDecision::Allow
        );
        assert_eq!(
            session_decision(&held.session, "forgotten.example"),
            Some(true)
        );
        drop(guard);
        assert_eq!(session_decision(&held.session, "forgotten.example"), None);
        assert!(!SESSION_HOSTS.read().unwrap().contains_key(&held.session));
        assert_eq!(
            NETWORK_SESSION
                .scope(session, resolve_host("forgotten.example"))
                .await,
            EgressDecision::NoAnswer
        );
    }

    #[test]
    fn the_proxy_reads_the_session_from_the_user_name() {
        let head =
            |cred: &str| format!("CONNECT a:443 HTTP/1.1\r\nProxy-Authorization: {cred}\r\n");
        let with_id = basic_auth_value("hotl-01ABC", "tok");
        assert_eq!(
            proxy_session(&head(&with_id), Some("tok")),
            Some(Some("01ABC".to_string()))
        );
        assert_eq!(
            proxy_session(&head(&basic_auth_value("hotl", "tok")), Some("tok")),
            Some(None)
        );
        assert_eq!(proxy_session(&head(&with_id), Some("other")), None);
        assert_eq!(
            proxy_session(&head(&basic_auth_value("someone", "tok")), Some("tok")),
            None
        );
        assert_eq!(
            proxy_session("CONNECT a:443 HTTP/1.1\r\n", Some("tok")),
            None
        );
        assert_eq!(
            proxy_session("CONNECT a:443 HTTP/1.1\r\n", None),
            Some(None)
        );
        assert_eq!(
            proxy_session(&head(&with_id), None),
            Some(Some("01ABC".to_string()))
        );
    }

    #[hotl_test_macros::test]
    async fn the_proxy_url_names_the_session_a_command_runs_for() {
        let outside = proxy_user_info();
        let inside = NETWORK_SESSION
            .scope("01SESSION".into(), async { proxy_user_info() })
            .await;
        match proxy_credential() {
            Some(token) => {
                assert_eq!(outside, Some(format!("hotl:{token}")));
                assert_eq!(inside, Some(format!("hotl-01SESSION:{token}")));
            }
            None => {
                assert_eq!(outside, None);
                assert_eq!(inside.as_deref(), Some("hotl-01SESSION"));
            }
        }
    }

    #[hotl_test_macros::test]
    async fn a_forgotten_host_asks_again() {
        let (sink, calls) = counting_sink("forgotten-again.example", EgressDecision::Deny);
        let guard = SinkGuard::install(sink, Duration::from_secs(5));
        let session: Arc<str> = guard.session.as_str().into();
        assert_eq!(
            NETWORK_SESSION
                .scope(session.clone(), resolve_host("forgotten-again.example"))
                .await,
            EgressDecision::Deny
        );
        assert!(
            session_hosts(&guard.session).contains(&("forgotten-again.example".to_string(), false))
        );
        assert!(session_hosts(&test_session_id()).is_empty());
        assert!(!forget_session_host(
            &test_session_id(),
            "forgotten-again.example"
        ));
        assert!(forget_session_host(
            &guard.session,
            "Forgotten-Again.Example."
        ));
        assert!(!session_hosts(&guard.session)
            .iter()
            .any(|(h, _)| h == "forgotten-again.example"));
        assert!(!forget_session_host(
            &guard.session,
            "forgotten-again.example"
        ));
        assert_eq!(
            NETWORK_SESSION
                .scope(session, resolve_host("forgotten-again.example"))
                .await,
            EgressDecision::Deny
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[hotl_test_macros::test]
    async fn malformed_head_is_400() {
        let proxy = test_proxy(&["127.0.0.1"]).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
        // A complete head with no CONNECT target, no absolute-form URI, and
        // no Host header: nothing to check a policy against.
        client.write_all(b"garbage\r\n\r\n").await.unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 400"), "got: {reply}");
    }
}
