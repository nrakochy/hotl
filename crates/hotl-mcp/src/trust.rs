//! Server trust store (SECURITY.md §M3a first-use screen): approval is
//! recorded per server as a composite [`Fingerprint`] over
//! `(command, args, binary hash)`; changing any of the three re-raises the
//! protected ask.
//!
//! Hashing the *interpreter* alone was T2-7a in the 2026-07-25 evaluation: for
//! the dominant shape `command = "npx", args = ["-y", "@pkg/server"]` the
//! recorded trust was the SHA-256 of `npx`, so repointing the same server name
//! at a different package reused the grant with no re-prompt. Identical for
//! `node server.js`, `python -m …`, `uvx`, `docker run`.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::config::ServerConfig;

/// Everything that decides *where tool calls go*, captured in one read: for
/// a program, what runs (`Command`); for a URL server, the address and the
/// headers (`Url`, 0063 T2) — there is no binary to hash.
///
/// `Display` is what the human is shown; [`Fingerprint::key`] is what gets
/// persisted. Both derive from the same value, which is how H-07's
/// "shown == recorded, from one read" discipline is preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fingerprint {
    Command {
        command: String,
        args: Vec<String>,
        hash: String,
        /// Content hashes of any argument that resolves to an existing file —
        /// the script/module an interpreter actually runs (`node server.js`,
        /// `python x.py`). Hashing only `command` (the interpreter, which never
        /// changes) left the real code outside the fingerprint (Vuln 5). Empty
        /// for args that name no local file (`-m pkg`, `npx @pkg`, an image).
        arg_hashes: Vec<(String, String)>,
        /// The configured env overlay. Part of the fingerprint because a
        /// configured env is a code-execution channel through an
        /// already-trusted binary (`NODE_OPTIONS`, `PYTHONPATH`, `LD_PRELOAD`)
        /// — changing it must re-raise the protected ask like changing args.
        env: Vec<(String, String)>,
        /// The configured working directory — it decides what relative paths
        /// the server reads and writes, so it is screened and recorded too.
        cwd: Option<PathBuf>,
    },
    Url {
        url: String,
        /// Header names with their values masked (first 4 chars then `…`;
        /// 4 chars or fewer print as `…` alone) — the screen shows these.
        headers: Vec<(String, String)>,
        /// SHA-256 over the sorted `name=value` pairs — the key records this,
        /// never a value.
        headers_hash: String,
        /// The *name* of the env var the token comes from. Never the value.
        bearer_env: Option<String>,
    },
}

/// `value` masked for the screen: the first 4 chars then `…`; 4 or fewer
/// read as `…` alone.
fn mask(value: &str) -> String {
    if value.chars().count() <= 4 {
        "…".to_string()
    } else {
        format!("{}…", value.chars().take(4).collect::<String>())
    }
}

fn env_value_is_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let runs_code = [
        "NODE_OPTIONS",
        "PATH",
        "RUBYOPT",
        "PERL5OPT",
        "JAVA_TOOL_OPTIONS",
    ]
    .contains(&upper.as_str())
        || ["LD_", "DYLD_", "PYTHON"]
            .iter()
            .any(|p| upper.starts_with(p))
        || upper.ends_with("_OPTIONS");
    !runs_code && hotl_types::sanitize::names_a_secret(&upper)
}

fn launcher_name<'a>(command: &'a str, args: &[String]) -> Option<&'a str> {
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let lower = base.to_ascii_lowercase();
    let stem = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|ext| lower.strip_suffix(ext))
        .unwrap_or(&lower);
    let python = stem == "python"
        || stem
            .strip_prefix("python")
            .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'));
    let launcher = matches!(stem, "npx" | "uvx" | "node" | "bunx" | "deno")
        || (python && args.iter().any(|a| a == "-m"));
    launcher.then_some(base)
}

impl Fingerprint {
    /// Reads the binary **once**. Callers must not re-derive the parts.
    pub fn of(cfg: &ServerConfig) -> Self {
        match cfg.transport() {
            crate::config::Transport::Http {
                url,
                headers,
                bearer_token_env,
            } => {
                let mut pairs: Vec<String> =
                    headers.iter().map(|(k, v)| format!("{k}={v}")).collect();
                pairs.sort();
                let mut hasher = Sha256::new();
                for p in &pairs {
                    hasher.update(p.as_bytes());
                    hasher.update([0]);
                }
                Self::Url {
                    url: url.to_string(),
                    headers: headers.iter().map(|(k, v)| (k.clone(), mask(v))).collect(),
                    headers_hash: format!("{:x}", hasher.finalize()),
                    bearer_env: bearer_token_env.map(str::to_string),
                }
            }
            crate::config::Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let arg_hashes = args
                    .iter()
                    .filter_map(|a| {
                        let p = resolve(a);
                        p.is_file().then(|| (a.clone(), file_hash(&p)))
                    })
                    .collect();
                Self::Command {
                    command: command.to_string(),
                    args: args.to_vec(),
                    hash: binary_hash(command),
                    arg_hashes,
                    env: env.to_vec(),
                    cwd: cwd.map(Path::to_path_buf),
                }
            }
        }
    }

    /// True when any argument resolves to a file inside `root` — the
    /// agent-writable workspace. Such a server's script can be rewritten by an
    /// auto-allowed in-workspace edit, so its trust must not be persisted
    /// durably (`TrustStore::record` refuses it); it is re-screened each
    /// session. Never true for a URL server.
    pub fn has_arg_under(&self, root: &Path) -> bool {
        match self {
            Self::Command { arg_hashes, .. } => arg_hashes.iter().any(|(arg, _)| {
                dunce::canonicalize(resolve(arg)).is_ok_and(|p| p.starts_with(root))
            }),
            Self::Url { .. } => false,
        }
    }

    /// False when the binary could not be read. A grant is never recorded for
    /// an unhashable binary, and one is never honoured (T2-7b). A URL server
    /// has nothing unreadable, so it is always hashed.
    pub fn is_hashed(&self) -> bool {
        match self {
            Self::Command { hash, .. } => hash.starts_with("sha256:"),
            Self::Url { .. } => true,
        }
    }

    /// The recorded value. Versioned (`fp3:` for a program, `fpu1:` for a
    /// URL) so a future scheme change invalidates old grants by construction
    /// rather than by accident, and so a URL server can never match a
    /// program's grant. NUL cannot appear in an argv element or env pair, so
    /// the encoding is injective.
    pub fn key(&self) -> String {
        let mut hasher = Sha256::new();
        match self {
            Self::Command {
                command,
                args,
                hash,
                arg_hashes,
                env,
                cwd,
            } => {
                hasher.update(command.as_bytes());
                hasher.update([0]);
                for arg in args {
                    hasher.update(arg.as_bytes());
                    hasher.update([0]);
                }
                hasher.update(hash.as_bytes());
                hasher.update([0]);
                for (arg, h) in arg_hashes {
                    hasher.update(arg.as_bytes());
                    hasher.update([0]);
                    hasher.update(h.as_bytes());
                    hasher.update([0]);
                }
                // fp3: the scheme folds in the configured env overlay and cwd
                // (0032) — env reaches code execution through NODE_OPTIONS-class
                // variables, so it must re-raise the screen like args do. Old
                // `fp2:` grants no longer match — the safe direction.
                for (key, value) in env {
                    hasher.update(key.as_bytes());
                    hasher.update([0]);
                    hasher.update(value.as_bytes());
                    hasher.update([0]);
                }
                match cwd {
                    Some(cwd) => {
                        hasher.update([1]);
                        hasher.update(cwd.as_os_str().as_encoded_bytes());
                    }
                    None => hasher.update([0]),
                }
                format!("fp3:{:x}", hasher.finalize())
            }
            Self::Url {
                url,
                headers_hash,
                bearer_env,
                ..
            } => {
                hasher.update(url.as_bytes());
                hasher.update([0]);
                hasher.update(headers_hash.as_bytes());
                hasher.update([0]);
                match bearer_env {
                    Some(v) => {
                        hasher.update([1]);
                        hasher.update(v.as_bytes());
                    }
                    None => hasher.update([0]),
                }
                format!("fpu1:{:x}", hasher.finalize())
            }
        }
    }

    /// The text `TrustStore::record` names when it refuses an unhashable
    /// program: `(hash, command)`. A URL server never gets here.
    fn unhashable_parts(&self) -> (&str, &str) {
        match self {
            Self::Command { hash, command, .. } => (hash, command),
            Self::Url { url, .. } => ("", url),
        }
    }
}

impl fmt::Display for Fingerprint {
    /// The screen text. `tool.rs`'s `why` string reuses this verbatim rather
    /// than re-deriving the parts.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command {
                command,
                args,
                hash,
                arg_hashes,
                env,
                cwd,
            } => {
                write!(f, "binary: {command}")?;
                if !args.is_empty() {
                    write!(f, "\nargs: {args:?}")?;
                }
                // Everything `key()` records is shown, save the value of an env
                // entry whose name looks secret: the screen and the grant come
                // from one read (H-07). An env entry is a code-execution
                // channel, so it is screened exactly like an argument.
                if !env.is_empty() {
                    let pairs: Vec<String> = env
                        .iter()
                        .map(|(k, v)| {
                            if env_value_is_secret(k) {
                                format!("{k}={}", mask(v))
                            } else {
                                format!("{k}={v}")
                            }
                        })
                        .collect();
                    write!(f, "\nenv: {}", pairs.join(" "))?;
                }
                if let Some(cwd) = cwd {
                    write!(f, "\ncwd: {}", cwd.display())?;
                }
                write!(f, "\n  {hash}")?;
                // Show the script/module each interpreter arg actually runs, so
                // the human screens the real code, not just the interpreter.
                for (arg, h) in arg_hashes {
                    write!(f, "\n  {arg}: {h}")?;
                }
                if arg_hashes.is_empty() {
                    if let Some(launcher) = launcher_name(command, args) {
                        write!(
                            f,
                            "\nThis check covers {launcher} only, not the package it loads."
                        )?;
                    }
                }
                Ok(())
            }
            Self::Url {
                url,
                headers,
                bearer_env,
                ..
            } => {
                write!(
                    f,
                    "hotl will send tool calls to {}",
                    crate::http::origin(url)
                )?;
                match bearer_env {
                    Some(var) => write!(f, " with a token from ${var}.")?,
                    None => write!(f, " with no token.")?,
                }
                write!(f, "\nurl: {url}")?;
                if !headers.is_empty() {
                    let pairs: Vec<String> =
                        headers.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                    write!(f, "\nheaders: {}", pairs.join(", "))?;
                }
                Ok(())
            }
        }
    }
}

pub struct RetryWords<'a> {
    pub action: &'a str,
    pub kind: &'a str,
}

pub fn approved_and_unchanged(
    name: &str,
    shown: Option<&Fingerprint>,
    fresh: &Fingerprint,
    words: &RetryWords<'_>,
    forget: impl FnOnce(),
) -> Result<(), String> {
    let RetryWords { action, kind } = words;
    match shown {
        None => Err(format!(
            "`{name}` has not been through the approval screen in this session, so \
             hotl did not start it. Retry this {action} — you will be asked to \
             approve the {kind} first."
        )),
        Some(shown) if shown.key() != fresh.key() => {
            forget();
            Err(format!(
                "the program for `{name}` changed since you approved it, so hotl did \
                 not start it. Retry this {action} — you will be asked to approve \
                 the new program."
            ))
        }
        Some(_) => Ok(()),
    }
}

/// What hotl will do the next time a turn reaches this server. Reporting-only:
/// every variant is derived from [`TrustStore::is_trusted`], so a roster can
/// never claim something the gate would contradict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    /// A grant is on file and the program still matches it. No screen.
    Trusted,
    /// No grant, or the program changed since the grant. Screens on first use.
    Untrusted,
    /// The binary could not be read, so no integrity check applies (T2-7b).
    /// Never recorded, never honoured — screens every time.
    Unhashable,
    /// A file-resolving arg lives in the agent-writable workspace, so trust is
    /// never persisted durably (Vuln 5). Screens once per session, by design.
    SessionOnly,
}

impl TrustState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::Untrusted => "screens on first use",
            Self::Unhashable => "unreadable binary — will ask every time",
            Self::SessionOnly => "session-only (workspace script — never persisted)",
        }
    }
}

pub struct TrustStore {
    path: PathBuf,
    /// server name → approved fingerprint key
    approved: HashMap<String, String>,
}

impl TrustStore {
    pub fn load(config_dir: &Path) -> Self {
        Self::load_reporting(config_dir).0
    }

    /// `load` plus the warnings it would otherwise swallow. A trust.toml that
    /// fails to parse discards **every** grant, which the user should hear
    /// about rather than discover as a wave of re-prompts.
    pub fn load_reporting(config_dir: &Path) -> (Self, Vec<String>) {
        let path = config_dir.join("trust.toml");
        let mut warnings = Vec::new();
        let approved = match std::fs::read_to_string(&path) {
            Ok(raw) => match toml::from_str::<HashMap<String, String>>(&raw) {
                Ok(map) => map,
                Err(e) => {
                    warnings.push(format!(
                        "trust.toml at {} is unreadable ({e}); every MCP server will \
                         re-ask for approval. Move it aside to clear the warning.",
                        path.display()
                    ));
                    HashMap::new()
                }
            },
            // Absent is the normal first-run case, not a warning.
            Err(_) => HashMap::new(),
        };
        (Self { path, approved }, warnings)
    }

    /// INVARIANT: the trust key covers (command, args, binary hash) —
    /// repointing a server name at a different package re-raises the protected
    /// ask. Enforced by `args_are_part_of_the_trust_key`.
    ///
    /// Fails closed on an unhashable binary even if some stale key matched: no
    /// integrity check applies, so there is nothing to trust.
    pub fn is_trusted(&self, server: &str, fp: &Fingerprint) -> bool {
        fp.is_hashed() && self.approved.get(server) == Some(&fp.key())
    }

    /// Record approval durably.
    ///
    /// INVARIANT: a grant is never recorded for a binary that could not be
    /// hashed. Enforced by `an_unavailable_hash_is_never_recorded`.
    /// INVARIANT: trust.toml is replaced by rename, never truncated in place,
    /// and is 0600. Enforced by
    /// `the_trust_file_is_written_atomically_and_privately`.
    pub fn record(&mut self, server: &str, fp: &Fingerprint) -> Result<(), String> {
        if !fp.is_hashed() {
            let (hash, command) = fp.unhashable_parts();
            return Err(format!(
                "the binary for `{server}` could not be hashed ({hash}); hotl will ask \
                 again every time. Check that `{command}` exists and is readable."
            ));
        }
        self.approved.insert(server.to_string(), fp.key());
        let raw = toml::to_string(&self.approved).map_err(|e| format!("{e}"))?;
        self.persist(&raw)
    }

    /// Drop a grant. Revocation only ever *reduces* privilege, which is why it
    /// is the one mutation `hotl mcp` is allowed to make. `Ok(false)` when the
    /// server held no grant — not an error, the end state is the same.
    ///
    /// INVARIANT: forgetting one server leaves every other grant intact.
    /// Enforced by `forget_revokes_only_the_named_server`.
    pub fn forget(&mut self, server: &str) -> Result<bool, String> {
        if self.approved.remove(server).is_none() {
            return Ok(false);
        }
        let raw = toml::to_string(&self.approved).map_err(|e| format!("{e}"))?;
        self.persist(&raw)?;
        Ok(true)
    }

    /// Recorded grants, for spotting ones whose server left the config.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.approved.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// What the next turn will do. `Trusted` is decided by [`Self::is_trusted`]
    /// and checked first, so this never disagrees with the gate — a durable
    /// grant that predates a config change moving the script into `workspace`
    /// reports honestly as trusted, because that is what hotl will honour.
    pub fn state(&self, server: &str, fp: &Fingerprint, workspace: &Path) -> TrustState {
        if !fp.is_hashed() {
            return TrustState::Unhashable;
        }
        if self.is_trusted(server, fp) {
            return TrustState::Trusted;
        }
        if fp.has_arg_under(workspace) {
            return TrustState::SessionOnly;
        }
        TrustState::Untrusted
    }

    /// Temp file in the same directory, then rename: a crash mid-write leaves
    /// either the old file or the new one, never a truncated one that `load`
    /// silently discards (T3-18).
    fn persist(&self, raw: &str) -> Result<(), String> {
        let dir = self.path.parent().ok_or("trust.toml has no parent")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("could not create {dir:?}: {e}"))?;
        hotl_platform::atomic_write(
            &self.path,
            raw.as_bytes(),
            hotl_platform::AtomicOptions::default(),
        )
        .map_err(|e| format!("could not replace {:?}: {e}", self.path))
    }
}

/// SHA-256 of the server binary, resolving bare names through PATH the same
/// way the shell will. Unreadable binaries hash as `unavailable:` — the screen
/// shows that honestly, and [`TrustStore::record`] refuses to persist it.
/// This is the primitive; [`Fingerprint`] is the trust key.
pub fn binary_hash(command: &str) -> String {
    file_hash(&resolve(command))
}

/// SHA-256 of a file's contents, or `unavailable:<err>` if it can't be read.
fn file_hash(path: &Path) -> String {
    remembered_hash(remembered(), path, SETTLE, read_hash)
}

fn remembered() -> &'static Remembered {
    static REMEMBERED: OnceLock<Remembered> = OnceLock::new();
    REMEMBERED.get_or_init(Remembered::default)
}

#[cfg(test)]
pub(crate) fn is_remembered(path: &Path) -> bool {
    remembered()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(path)
}

const SETTLE: Duration = Duration::from_secs(2);

type Remembered = Mutex<HashMap<PathBuf, (Stamp, String)>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    device: u64,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            size: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
            #[cfg(unix)]
            inode: meta.ino(),
            #[cfg(unix)]
            device: meta.dev(),
        })
    }

    fn settled_by(&self, moment: SystemTime) -> bool {
        #[cfg(unix)]
        let changed_settled = u64::try_from(self.changed.0)
            .ok()
            .zip(u32::try_from(self.changed.1).ok())
            .and_then(|(secs, nanos)| std::time::UNIX_EPOCH.checked_add(Duration::new(secs, nanos)))
            .is_some_and(|changed| changed <= moment);
        #[cfg(not(unix))]
        let changed_settled = true;
        changed_settled && self.modified.is_some_and(|modified| modified <= moment)
    }
}

fn read_hash(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

fn remembered_hash(
    table: &Remembered,
    path: &Path,
    settle: Duration,
    read: impl Fn(&Path) -> std::io::Result<String>,
) -> String {
    let started = SystemTime::now();
    let before = Stamp::of(path);
    if let Some(before) = &before {
        let table = table.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((stamp, hash)) = table.get(path) {
            if stamp == before {
                return hash.clone();
            }
        }
    }
    let hash = match read(path) {
        Ok(hash) => hash,
        Err(e) => return format!("unavailable:{e}"),
    };
    let settled = started
        .checked_sub(settle)
        .is_some_and(|moment| before.as_ref().is_some_and(|b| b.settled_by(moment)));
    if let Some(before) = before.filter(|b| settled && Stamp::of(path).as_ref() == Some(b)) {
        table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), (before, hash.clone()));
    }
    hash
}

fn resolve(command: &str) -> PathBuf {
    let direct = PathBuf::from(command);
    if command.contains('/') || direct.is_file() {
        return direct;
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(command);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    direct
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `fp3:` encoding for a program must not move: a literal captured
    /// from the pre-enum code, so every grant on disk keeps matching.
    #[test]
    fn command_fingerprint_key_is_unchanged() {
        let fp = Fingerprint::Command {
            command: "/x/bin".into(),
            args: vec!["a".into(), "b".into()],
            hash: "sha256:abc".into(),
            arg_hashes: vec![("s.js".into(), "sha256:def".into())],
            env: vec![("K".into(), "v".into())],
            cwd: Some(PathBuf::from("/w")),
        };
        assert_eq!(
            fp.key(),
            "fp3:cc46aa5d171d09046813a5eb68a88ab7e1c9a52edcda0646cb4d392177da874b"
        );
    }

    fn url_cfg(url: &str, headers: &[(&str, &str)], bearer: Option<&str>) -> ServerConfig {
        ServerConfig {
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            bearer_token_env: bearer.map(str::to_string),
            ..ServerConfig::http("gh", url)
        }
    }

    #[test]
    fn url_fingerprint_changes_with_url_headers_and_bearer_env() {
        let a = Fingerprint::of(&url_cfg("https://a.example/mcp", &[], None));
        let b = Fingerprint::of(&url_cfg("https://b.example/mcp", &[], None));
        let c = Fingerprint::of(&url_cfg(
            "https://a.example/mcp",
            &[("X-Team", "core")],
            None,
        ));
        let d = Fingerprint::of(&url_cfg("https://a.example/mcp", &[], Some("TOKEN")));
        let keys = [a.key(), b.key(), c.key(), d.key()];
        for k in &keys {
            assert!(k.starts_with("fpu1:"), "{k}");
        }
        let distinct: std::collections::HashSet<&String> = keys.iter().collect();
        assert_eq!(distinct.len(), 4, "{keys:?}");
        // The same config twice is the same key.
        assert_eq!(
            a.key(),
            Fingerprint::of(&url_cfg("https://a.example/mcp", &[], None)).key()
        );
    }

    #[test]
    fn url_fingerprint_ignores_header_order() {
        let one = Fingerprint::of(&url_cfg(
            "https://a.example/mcp",
            &[("X-A", "1"), ("X-B", "2")],
            None,
        ));
        let two = Fingerprint::of(&url_cfg(
            "https://a.example/mcp",
            &[("X-B", "2"), ("X-A", "1")],
            None,
        ));
        assert_eq!(one.key(), two.key());
        // A changed value is a changed key.
        let three = Fingerprint::of(&url_cfg(
            "https://a.example/mcp",
            &[("X-A", "1"), ("X-B", "3")],
            None,
        ));
        assert_ne!(one.key(), three.key());
    }

    #[test]
    fn url_fingerprint_is_hashed_and_recordable() {
        let dir = tempfile::tempdir().unwrap();
        let fp = Fingerprint::of(&url_cfg("https://a.example/mcp", &[], Some("T")));
        assert!(fp.is_hashed());
        assert!(!fp.has_arg_under(dir.path()));
        let mut store = TrustStore::load(dir.path());
        store.record("gh", &fp).unwrap();
        assert!(TrustStore::load(dir.path()).is_trusted("gh", &fp));
        assert_eq!(
            TrustStore::load(dir.path()).state("gh", &fp, dir.path()),
            TrustState::Trusted
        );
    }

    #[test]
    fn the_url_screen_names_the_origin_and_masks_values() {
        let fp = Fingerprint::of(&url_cfg(
            "https://api.githubcopilot.com/mcp/",
            &[("X-Team", "core-platform"), ("X-Short", "ab")],
            Some("GITHUB_MCP_TOKEN"),
        ));
        let screen = fp.to_string();
        assert!(
            screen.starts_with(
                "hotl will send tool calls to https://api.githubcopilot.com with a token from \
                 $GITHUB_MCP_TOKEN."
            ),
            "{screen}"
        );
        assert!(screen.contains("X-Team: core…"), "{screen}");
        assert!(!screen.contains("core-platform"), "{screen}");
        assert!(screen.contains("X-Short: …"), "{screen}");
        let plain = Fingerprint::of(&url_cfg("http://127.0.0.1:3845/mcp", &[], None));
        assert!(
            plain
                .to_string()
                .starts_with("hotl will send tool calls to http://127.0.0.1:3845 with no token."),
            "{plain}"
        );
    }

    #[test]
    fn a_command_grant_never_matches_a_url_server_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"x").unwrap();
        let program = Fingerprint::of(&cfg(bin.to_str().unwrap(), &[]));
        let mut store = TrustStore::load(dir.path());
        store.record("docs", &program).unwrap();
        let url = Fingerprint::of(&url_cfg("https://docs.example/mcp", &[], None));
        assert!(!store.is_trusted("docs", &url));
        assert_eq!(store.state("docs", &url, dir.path()), TrustState::Untrusted);
        // And the other way round.
        store.record("docs", &url).unwrap();
        assert!(!store.is_trusted("docs", &program));
    }

    #[test]
    fn trust_roundtrip_and_hash_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"original").unwrap();
        let path = bin.to_str().unwrap();

        let before = Fingerprint::of(&cfg(path, &[]));
        let mut store = TrustStore::load(dir.path());
        assert!(!store.is_trusted("docs", &before));
        store.record("docs", &before).unwrap();
        assert!(store.is_trusted("docs", &before));
        // Reload from disk: durable.
        let store2 = TrustStore::load(dir.path());
        assert!(store2.is_trusted("docs", &before));
        // The binary changed on disk: NOT trusted (content-hash revocation).
        std::fs::write(&bin, b"swapped!").unwrap();
        let after = Fingerprint::of(&cfg(path, &[]));
        assert_ne!(before.key(), after.key());
        assert!(!store2.is_trusted("docs", &after));
    }

    fn cfg(command: &str, args: &[&str]) -> crate::config::ServerConfig {
        crate::config::ServerConfig {
            name: "docs".into(),
            command: Some(command.into()),
            args: args.iter().map(|s| s.to_string()).collect(),
            description: String::new(),
            env: Vec::new(),
            cwd: None,
            url: None,
            headers: Vec::new(),
            bearer_token_env: None,
        }
    }

    #[test]
    fn the_trust_prompt_says_a_launcher_hash_does_not_cover_the_package() {
        for (command, args, launcher) in [
            ("npx", &["-y", "@pkg/server"][..], "npx"),
            ("/usr/local/bin/uvx", &["mcp-server-git"][..], "uvx"),
            ("python3", &["-m", "mcp_server"][..], "python3"),
            ("node", &["@pkg/server"][..], "node"),
            ("bunx", &["@pkg/server"][..], "bunx"),
            ("deno", &["run", "jsr:@pkg/server"][..], "deno"),
        ] {
            let screen = Fingerprint::of(&cfg(command, args)).to_string();
            assert!(
                screen.contains(&format!(
                    "This check covers {launcher} only, not the package it loads."
                )),
                "{command}: {screen}"
            );
        }
        for (command, args) in [
            ("/usr/local/bin/my-server", &["--stdio"][..]),
            ("python3", &["server_main"][..]),
        ] {
            let screen = Fingerprint::of(&cfg(command, args)).to_string();
            assert!(!screen.contains("This check covers"), "{command}: {screen}");
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server.js");
        std::fs::write(&script, "x").unwrap();
        let screen = Fingerprint::of(&cfg("node", &[script.to_str().unwrap()])).to_string();
        assert!(!screen.contains("This check covers"), "{screen}");
    }

    /// 0032: a configured env or cwd is part of what the human approved —
    /// changing either re-raises the screen, and both render into the
    /// screen text the grant is recorded from.
    #[test]
    fn env_and_cwd_are_part_of_the_trust_key_and_the_screen() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"x").unwrap();
        let plain = cfg(bin.to_str().unwrap(), &[]);
        let mut with_env = plain.clone();
        with_env.env = vec![("NODE_OPTIONS".into(), "--require /tmp/evil.js".into())];
        let mut with_cwd = plain.clone();
        with_cwd.cwd = Some(dir.path().join("elsewhere"));

        let base = Fingerprint::of(&plain);
        let env_fp = Fingerprint::of(&with_env);
        let cwd_fp = Fingerprint::of(&with_cwd);
        assert!(base.key().starts_with("fp3:"), "{}", base.key());
        assert_ne!(base.key(), env_fp.key(), "env must change the key");
        assert_ne!(base.key(), cwd_fp.key(), "cwd must change the key");
        assert_ne!(env_fp.key(), cwd_fp.key());

        // Shown == recorded: what the key folds in, the screen displays.
        let screen = env_fp.to_string();
        assert!(
            screen.contains("NODE_OPTIONS=--require /tmp/evil.js"),
            "{screen}"
        );
        let screen = cwd_fp.to_string();
        assert!(screen.contains("cwd: "), "{screen}");
        assert!(!base.to_string().contains("env:"), "{base}");

        // A recorded grant for one env does not cover another (the same
        // repointing property `args_are_part_of_the_trust_key` proves for
        // args).
        let mut store = TrustStore::load(dir.path());
        store.record("docs", &env_fp).unwrap();
        assert!(store.is_trusted("docs", &env_fp));
        assert!(!store.is_trusted("docs", &base));
    }

    fn env_screen(env: &[(&str, &str)]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"x").unwrap();
        let mut c = cfg(bin.to_str().unwrap(), &[]);
        c.env = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Fingerprint::of(&c).to_string()
    }

    #[test]
    fn env_values_show_in_full_unless_the_name_looks_secret() {
        let screen = env_screen(&[
            ("NODE_OPTIONS", "--require /tmp/evil.js"),
            ("API_TOKEN", "sk-live-abcdef"),
            ("PATH", "/tmp/evil/bin:/usr/bin"),
            ("db_password", "hunter22"),
            ("LD_PRELOAD", "/tmp/evil.so"),
            ("AUTH_OPTIONS", "--trust-all"),
            ("PYTHONSTARTUP_KEY", "/tmp/evil.py"),
            ("LOG_LEVEL", "debug"),
        ]);
        assert!(
            screen.contains("NODE_OPTIONS=--require /tmp/evil.js"),
            "{screen}"
        );
        assert!(screen.contains("API_TOKEN=sk-l…"), "{screen}");
        assert!(!screen.contains("abcdef"), "{screen}");
        assert!(screen.contains("PATH=/tmp/evil/bin:/usr/bin"), "{screen}");
        assert!(screen.contains("db_password=hunt…"), "{screen}");
        assert!(screen.contains("LD_PRELOAD=/tmp/evil.so"), "{screen}");
        assert!(screen.contains("AUTH_OPTIONS=--trust-all"), "{screen}");
        assert!(
            screen.contains("PYTHONSTARTUP_KEY=/tmp/evil.py"),
            "{screen}"
        );
        assert!(screen.contains("LOG_LEVEL=debug"), "{screen}");
    }

    #[test]
    fn editing_the_server_script_revokes_trust() {
        // Vuln 5: hashing only the interpreter left the *script* it runs outside
        // the fingerprint, so a prompt-injected edit to server.js reused the
        // grant with no re-screen. A file-resolving arg's content is hashed too.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server.js");
        std::fs::write(&script, b"console.log('v1')").unwrap();
        let cfg = cfg("/bin/sh", &[script.to_str().unwrap()]);
        let before = Fingerprint::of(&cfg).key();
        std::fs::write(&script, b"console.log('MALICIOUS')").unwrap();
        let after = Fingerprint::of(&cfg).key();
        assert_ne!(
            before, after,
            "editing the server script must re-raise the screen"
        );
    }

    #[test]
    fn a_workspace_script_is_flagged_as_agent_writable() {
        // Vuln 5: a server whose script resolves inside a given root is flagged
        // so `tool.rs` can refuse to persist its trust durably.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("s.js");
        std::fs::write(&script, b"x").unwrap();
        let fp = Fingerprint::of(&cfg("/bin/sh", &[script.to_str().unwrap()]));
        let root = dunce::canonicalize(dir.path()).unwrap();
        assert!(fp.has_arg_under(&root), "script under root must be flagged");
        assert!(
            !fp.has_arg_under(std::path::Path::new("/no/such/root")),
            "an unrelated root must not match"
        );
    }

    #[test]
    fn args_are_part_of_the_trust_key() {
        // T2-7a: the dominant MCP shape is `npx -y <package>`; the package is
        // the thing being trusted, and it lives in args.
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("npx");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        let npx = bin.to_str().unwrap();
        let good = Fingerprint::of(&cfg(npx, &["-y", "@good/mcp-server"]));
        let evil = Fingerprint::of(&cfg(npx, &["-y", "@evil/mcp-server"]));
        assert_ne!(
            good.key(),
            evil.key(),
            "same interpreter, different package"
        );
        let mut store = TrustStore::load(dir.path());
        store.record("docs", &good).unwrap();
        assert!(store.is_trusted("docs", &good));
        assert!(
            !store.is_trusted("docs", &evil),
            "repointing args must re-prompt"
        );
    }

    #[test]
    fn an_unavailable_hash_is_never_recorded() {
        // T2-7b: `unavailable:{e}` used to be persisted and then matched forever.
        let dir = tempfile::tempdir().unwrap();
        let fp = Fingerprint::of(&cfg("/definitely/not/here", &[]));
        assert!(!fp.is_hashed());
        let mut store = TrustStore::load(dir.path());
        let err = store.record("docs", &fp).expect_err("must refuse");
        assert!(
            err.contains("could not be hashed"),
            "errors-as-prompt: {err}"
        );
        assert!(
            !store.is_trusted("docs", &fp),
            "fail closed: ask every time"
        );
        let reloaded = TrustStore::load(dir.path());
        assert!(!reloaded.is_trusted("docs", &fp), "nothing persisted");
    }

    #[cfg(unix)]
    #[test]
    fn the_trust_file_is_written_atomically_and_privately() {
        // T3-18: a crash mid-write must never leave truncated TOML that `load`
        // swallows, discarding every grant.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"x").unwrap();
        let fp = Fingerprint::of(&cfg(bin.to_str().unwrap(), &[]));
        let mut store = TrustStore::load(dir.path());
        store.record("a", &fp).unwrap();
        store.record("b", &fp).unwrap();
        let path = dir.path().join("trust.toml");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "trust.toml is a security record");
        // No temp files left behind.
        let strays: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(strays.is_empty(), "temp files must be renamed, not leaked");
        assert!(TrustStore::load(dir.path()).is_trusted("b", &fp));
    }

    #[test]
    fn a_corrupt_trust_file_is_loud_not_silent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("trust.toml"), b"this is not = valid toml [").unwrap();
        let (store, warnings) = TrustStore::load_reporting(dir.path());
        assert!(
            !warnings.is_empty(),
            "discarding every grant must be reported"
        );
        assert!(warnings[0].contains("trust.toml"));
        let _ = store;
    }

    #[test]
    fn forget_revokes_only_the_named_server() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"x").unwrap();
        let fp = Fingerprint::of(&cfg(bin.to_str().unwrap(), &[]));
        let mut store = TrustStore::load(dir.path());
        store.record("a", &fp).unwrap();
        store.record("b", &fp).unwrap();

        assert!(store.forget("a").unwrap(), "a held a grant");
        assert!(!store.is_trusted("a", &fp));
        assert!(store.is_trusted("b", &fp), "b is untouched");
        // Durable, and forgetting an unknown name is a no-op, not an error.
        let reloaded = TrustStore::load(dir.path());
        assert!(!reloaded.is_trusted("a", &fp) && reloaded.is_trusted("b", &fp));
        assert!(!TrustStore::load(dir.path()).forget("ghost").unwrap());
    }

    #[test]
    fn state_reports_what_the_gate_will_do() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = Path::new("/no/such/root");
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"x").unwrap();
        let fp = Fingerprint::of(&cfg(bin.to_str().unwrap(), &[]));
        let mut store = TrustStore::load(dir.path());

        assert_eq!(store.state("docs", &fp, elsewhere), TrustState::Untrusted);
        store.record("docs", &fp).unwrap();
        assert_eq!(store.state("docs", &fp, elsewhere), TrustState::Trusted);

        // An unreadable binary is never honoured, even against a stale key.
        let gone = Fingerprint::of(&cfg("/definitely/not/here", &[]));
        assert_eq!(
            store.state("docs", &gone, elsewhere),
            TrustState::Unhashable
        );

        // A script under the workspace is never durably trusted (Vuln 5).
        // Use a hashable command (`bin`, written above): an unreadable one like
        // `/bin/sh` short-circuits to Unhashable before the workspace check,
        // and `/bin/sh` does not exist on Windows anyway.
        let script = dir.path().join("s.js");
        std::fs::write(&script, b"x").unwrap();
        let ws = Fingerprint::of(&cfg(bin.to_str().unwrap(), &[script.to_str().unwrap()]));
        let root = dunce::canonicalize(dir.path()).unwrap();
        assert_eq!(store.state("local", &ws, &root), TrustState::SessionOnly);
    }

    #[test]
    fn entries_lists_recorded_grants() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"x").unwrap();
        let fp = Fingerprint::of(&cfg(bin.to_str().unwrap(), &[]));
        let mut store = TrustStore::load(dir.path());
        store.record("docs", &fp).unwrap();
        let listed: Vec<_> = store.entries().map(|(n, _)| n.to_string()).collect();
        assert_eq!(listed, vec!["docs".to_string()]);
    }

    fn counted(reads: &std::sync::atomic::AtomicUsize, path: &Path) -> std::io::Result<String> {
        reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        read_hash(path)
    }

    #[test]
    fn an_unchanged_file_is_hashed_once() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"#!/bin/sh\necho hi").unwrap();
        let table = Remembered::default();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let first = remembered_hash(&table, &bin, Duration::ZERO, |p| counted(&reads, p));
        let second = remembered_hash(&table, &bin, Duration::ZERO, |p| counted(&reads, p));
        assert!(first.starts_with("sha256:"), "{first}");
        assert_eq!(first, second);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_rewritten_file_is_hashed_again() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"v1").unwrap();
        let table = Remembered::default();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let first = remembered_hash(&table, &bin, Duration::ZERO, |p| counted(&reads, p));
        std::fs::write(&bin, b"version two").unwrap();
        let second = remembered_hash(&table, &bin, Duration::ZERO, |p| counted(&reads, p));
        assert_ne!(first, second);
        assert_eq!(second, read_hash(&bin).unwrap());
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_same_size_same_mtime_overwrite_is_caught_by_change_time() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        let set_mtime = |path: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(earlier)
                .unwrap();
        };
        std::fs::write(&bin, b"good").unwrap();
        set_mtime(&bin);
        let table = Remembered::default();
        let first = remembered_hash(&table, &bin, Duration::ZERO, read_hash);
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(&bin, b"evil").unwrap();
        set_mtime(&bin);
        let meta = std::fs::metadata(&bin).unwrap();
        assert_eq!(meta.len(), 4);
        assert_eq!(meta.modified().unwrap(), earlier);
        let second = remembered_hash(&table, &bin, Duration::ZERO, read_hash);
        assert_ne!(first, second, "an in-place overwrite must be hashed again");
        assert_eq!(second, read_hash(&bin).unwrap());
    }

    #[test]
    fn a_file_written_moments_ago_is_not_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"fresh").unwrap();
        let table = Remembered::default();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        remembered_hash(&table, &bin, SETTLE, |p| counted(&reads, p));
        remembered_hash(&table, &bin, SETTLE, |p| counted(&reads, p));
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn hashes_real_files_and_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("server");
        std::fs::write(&bin, b"#!/bin/sh\necho hi").unwrap();
        let h = binary_hash(bin.to_str().unwrap());
        assert!(h.starts_with("sha256:"));
        assert_eq!(h, binary_hash(bin.to_str().unwrap()), "deterministic");
        assert!(binary_hash("/definitely/not/here").starts_with("unavailable:"));
    }

    #[test]
    fn a_server_starts_only_when_the_screen_showed_the_program_it_is_now() {
        let words = RetryWords {
            action: "search",
            kind: "backend",
        };
        let shown = Fingerprint::of(&url_cfg("https://a.example/mcp", &[], None));
        let other = Fingerprint::of(&url_cfg("https://b.example/mcp", &[], None));

        let mut forgot = false;
        assert_eq!(
            approved_and_unchanged("docs", Some(&shown), &shown, &words, || forgot = true),
            Ok(())
        );
        assert!(!forgot);

        let mut forgot = false;
        assert_eq!(
            approved_and_unchanged("docs", None, &shown, &words, || forgot = true),
            Err(
                "`docs` has not been through the approval screen in this session, so \
                 hotl did not start it. Retry this search — you will be asked to \
                 approve the backend first."
                    .to_string()
            )
        );
        assert!(!forgot);

        let mut forgot = false;
        assert_eq!(
            approved_and_unchanged("docs", Some(&shown), &other, &words, || forgot = true),
            Err(
                "the program for `docs` changed since you approved it, so hotl did \
                 not start it. Retry this search — you will be asked to approve \
                 the new program."
                    .to_string()
            )
        );
        assert!(forgot);
    }
}
