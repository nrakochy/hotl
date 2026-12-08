//! First-run wizard (`hotl setup`) — MD. Self-update lives in `update.rs`.
//!
//! `setup` writes the default config the "defaults are the safety design"
//! belief depends on, but **never silently**: it's an explicit subcommand and
//! it refuses to overwrite an existing file without `--force`, except a file
//! holding only `[settings]`, which gets the defaults added around it. Bare
//! `hotl` prints a one-line hint on first run rather than writing anything
//! itself.

use hotl_platform::PrivateFs;
use std::path::Path;

/// The shipped default allow-rules. Read-only
/// conveniences only; everything that runs code or writes files is commented
/// out for the owner to enable deliberately.
pub(crate) const DEFAULT_CONFIG: &str = "\
# ~/.config/hotl/config.toml — the single hotl config file.
# Docs: https://nrakochy.github.io/hotl/
# Every hand-editable setting lives here. Env vars override these (HOTL_MODEL,
# ANTHROPIC_API_KEY / OPENAI_API_KEY, HOTL_PROVIDER_BASE_URL,
# HOTL_PROVIDER_AUTH, HOTL_SANDBOX=off).

[provider]
# provider/model. `openai/…` covers any OpenAI-compatible endpoint;
# `openai-responses/…` speaks the OpenAI Responses API (required for effort
# on OpenAI's reasoning models; same key + base_url).
# model = \"openai/gpt-5\"
# base_url = \"http://localhost:11434/v1\"   # endpoint for the active provider
# auth = \"subscription\"                    # endpoint authenticates for you;
#                                          # hotl holds no key (needs base_url)
# fast_model = \"...\"                        # cheap model for compaction summaries
# Run a command to obtain the API key (stdout = key). Beats the static env
# key when set. For gateways with short-lived keys, see
# https://nrakochy.github.io/hotl/gateway/
# api_key_helper = \"my-mint-key\"
# api_key_helper_ttl_secs = 300

[context]
# window = 200000            # your model's context size, in tokens
# evict_tokens = 20000       # offload tool results larger than this (0 disables)
# compaction_reset = false   # fresh-slate compaction instead of in-place
# show_used_pct = true       # show context-fullness in each turn's status
# instructions_max_bytes = 32768  # cap on AGENTS.md/CLAUDE.md shown to the model; 0 lifts it

[minify]
# `read`/`edit` with minified:true serve a token-stream view of source code
# enable = true        # offers minified:true on read and edit (off by default)
# keep_comments = false # also hides comments from the view
# prompt = true        # with enable, asks the model in the system prompt to prefer it

[behavior]
# sandbox = true             # false disables the bash sandbox floor
# vim_mode = false           # true = vim-style keys in the console's input editor
# mouse = true               # false stops mouse capture (wheel scroll + drag select)
# copy_on_select = true      # false stops a mouse drag copying to the clipboard
# bell_on_ask = false        # true rings the terminal bell when hotl waits on you

[permissions]
mode = \"bypass\"   # no per-action y/N; protected paths + sandbox still guard.
                  # \"ask\" = approve every mutating/executing call.
                  # \"dontask\" = never wait for input; deny what isn't
                  # pre-approved. A security-enforced build ignores this key.
# plan = false     # the other axis: file edits always ask, never auto —
                  # everything else still follows `mode`. `/plan` toggles it.

[skills]
# claude = true   # false stops reading Claude Code skills (~/.claude/skills
                  # and the plugin cache) alongside the hotl skills dir.
# [skills.marketplaces]       # extra skill sources: name = git URL or local path
# acme = \"https://github.com/acme/skills.git\"   # managed: hotl skills add/update
# team = \"~/work/team-skills\"                   # local path: read in place

# [memory]
# mode = \"read-only\"   # read-only (default): memory files load, nothing writes;
                        # read-write: /remember and the remember tool, every write confirmed;
                        # off: no memory file loads. Takes effect next session.

# [plugins.sources]           # Agent Plugins packages (skills + MCP servers
                              # under one plugin.json): handle = git URL or
                              # local path — hotl plugins add/update/remove.
# team = \"https://github.com/acme/team-plugin.git\"
# local = \"~/work/my-plugin\"

[network]
# Egress for bash commands: \"open\" (default), \"off\" (loopback + unix sockets
# only), or \"allowlist\" (loopback + the hosts below, via a local proxy).
# egress = \"open\"
# allow = [\"github.com\", \"*.crates.io\"]

[sandbox]
# Extra directories and files sandboxed commands (bash, grep, diagnostics,
# hooks) may write to, on top of the working directory, temp, and /dev — for
# tools that keep caches outside the workspace (bazel, ccache, …). `~/` expands.
# A directory entry makes everything under it writable. A file entry makes only
# that one file writable: commands may change what is in it, but may not delete
# it, rename it, or create anything beside it. A missing entry that ends in `/`
# is created as a directory at startup; a missing entry without `/` is skipped
# with a warning. hotl's own config (~/.config/hotl) and state
# (~/.local/share/hotl) are refused, so `~` and `/` can never be listed;
# system roots like /etc or /usr are honored with a loud warning.
# writable = [\"~/Library/Caches/bazel/\", \"~/.bazel_disk_cache/\", \"~/.ssh/known_hosts\"]
#
# How far the write/edit *file tools* follow those entries:
#   \"workspace\" (default) — file tools stay confined to the working
#                            directory; writable only widens bash & friends.
#   \"writable\"            — write/edit may also touch the writable entries
#                            (ordinary ask, same tier as in-workspace writes;
#                            protected filenames still escalate).
# Unknown values fall back to \"workspace\" with a warning.
# file_tools = \"workspace\"

[retention]
# Prune old sessions/blobs (run `hotl gc`, or auto at startup once set).
# max_age_days = 30
# max_sessions = 200

[history]
# Console prompt recall (Up/Down, Ctrl-R search), persisted across sessions.
# enabled = true                # false: recall works in-session, nothing on disk
# path = \"...\"                   # default: <xdg-data>/hotl/history.jsonl (~ expanded)
# max_entries = 1000            # oldest entries trimmed past this
# max_bytes = 2097152           # ...and past this size (2 MiB); smaller cap wins

# --- allow-rules: auto-approve trusted tool calls (TRUST GRANTS, not scopes) ---
# In \"ask\" mode anything not matched asks, and protected paths (ssh, credentials,
# build.rs, git hooks) ask whatever the rules say. In \"bypass\" (set above) nothing
# asks: these rules change nothing, and protected paths run or are refused with a ⚑ notice.
# Read-only conveniences are safe to auto-allow (in ask and dontask mode):
[[allow]]
tool = \"bash\"
prefix = \"ls \"

[[allow]]
tool = \"bash\"
prefix = \"cat \"

[[allow]]
tool = \"bash\"
prefix = \"git status\"

[[allow]]
tool = \"bash\"
prefix = \"git diff\"

[[allow]]
tool = \"bash\"
prefix = \"git log\"

# build/test runs code — opt in deliberately:
# [[allow]]
# tool = \"bash\"
# prefix = \"cargo test\"
#
# [[allow]]
# tool = \"edit\"
# path_prefix = \"src/\"

# --- MCP tool servers (first use asks, shows the binary + hash) ---
# `hotl mcp add <name> <command> [args...]` prints a block like this one;
# `hotl mcp` lists what is configured and whether it is trusted.
# [[mcp]]
# name = \"docs\"
# command = \"/usr/local/bin/docs-mcp\"
# args = [\"--stdio\"]
# description = \"project documentation search\"

# --- post-edit formatters: format a file after edits ($FILE = the path) ---
# [formatters]
# rs = \"rustfmt --edition 2021 $FILE\"

# --- post-edit diagnostics: run your check command after edits ---
# [diagnostics]
# rs = \"cargo check -q --message-format=short\"

# --- hooks: intercept tool calls (pre_tool: deny/rewrite; post_tool: replace) ---
# [[hook]]
# event = \"pre_tool\"
# command = \"/usr/local/bin/guard\"
";

/// `hotl setup [--force]`: write the default config.toml, never silently.
pub(crate) fn setup_main(config_dir: &Path, force: bool) -> i32 {
    if let Err(e) = hotl_platform::PRIVATE_FS.create_dir_all(config_dir) {
        eprintln!("hotl: could not create {}: {e}", config_dir.display());
        return 1;
    }
    let cfg = config_dir.join("config.toml");
    match write_if_absent(&cfg, DEFAULT_CONFIG, force, &backup_stamp()) {
        Wrote::Created => println!("wrote {}", cfg.display()),
        Wrote::KeptSettings => println!(
            "wrote {} (defaults added, your [settings] kept)",
            cfg.display()
        ),
        Wrote::Replaced(backup) => {
            println!("wrote {}", cfg.display());
            println!("your previous config is at {}", backup.display());
        }
        Wrote::Exists => println!(
            "kept existing {} (--force replaces it and keeps a dated copy)",
            cfg.display()
        ),
        Wrote::BackupFailed(e) => {
            eprintln!(
                "hotl: could not keep a copy of {} ({e}) — nothing was changed",
                cfg.display()
            );
            return 1;
        }
        Wrote::Failed(e) => {
            eprintln!("hotl: could not write {}: {e}", cfg.display());
            return 1;
        }
    }
    println!(
        "config dir: {}\nnext: set a provider in [provider] (or HOTL_MODEL + a key), \
         then `hotl doctor` to verify.",
        config_dir.display()
    );
    0
}

enum Wrote {
    Created,
    KeptSettings,
    Replaced(std::path::PathBuf),
    Exists,
    BackupFailed(std::io::Error),
    Failed(std::io::Error),
}

fn backup_stamp() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let secs = ms / 1000 % 86_400;
    format!(
        "{}-{:02}{:02}{:02}",
        hotl_context::civil_date_utc(ms).replace('-', ""),
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn keep_copy(path: &Path, stamp: &str) -> std::io::Result<std::path::PathBuf> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".bak-{stamp}"));
    let backup = path.with_file_name(name);
    let mut src = std::fs::File::open(path)?;
    let mut dst =
        hotl_platform::PRIVATE_FS.create_file_new(&backup, hotl_platform::Writes::FromStart)?;
    let copied = std::io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all());
    drop(dst);
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&backup);
        return Err(e);
    }
    Ok(backup)
}

fn write_if_absent(path: &Path, content: &str, force: bool, stamp: &str) -> Wrote {
    if path.exists() && !force {
        let Some(filled) = std::fs::read_to_string(path)
            .ok()
            .and_then(|old| defaults_around_settings(content, &old))
        else {
            return Wrote::Exists;
        };
        return match crate::settings_write::write_atomic(path, &filled) {
            Ok(()) => Wrote::KeptSettings,
            Err(e) => Wrote::Failed(e),
        };
    }
    let backup = if path.exists() {
        match keep_copy(path, stamp) {
            Ok(b) => Some(b),
            Err(e) => return Wrote::BackupFailed(e),
        }
    } else {
        None
    };
    match crate::settings_write::write_atomic(path, content) {
        Ok(()) => backup.map_or(Wrote::Created, Wrote::Replaced),
        Err(e) => Wrote::Failed(e),
    }
}

fn settings_only_table(text: &str) -> Option<toml::Table> {
    let table: toml::Table = toml::from_str(text).ok()?;
    (table.len() == 1 && table.contains_key("settings")).then_some(table)
}

fn defaults_around_settings(defaults: &str, old: &str) -> Option<String> {
    let old_table = settings_only_table(old)?;
    let sep = if defaults.ends_with('\n') { "" } else { "\n" };
    let filled = format!("{defaults}{sep}{old}");
    let mut parsed: toml::Table = toml::from_str(&filled).ok()?;
    let settings = parsed.remove("settings")?;
    let defaults_table: toml::Table = toml::from_str(defaults).ok()?;
    (Some(&settings) == old_table.get("settings") && parsed == defaults_table).then_some(filled)
}

/// One-line first-run hint printed by bare `hotl` when no config exists.
/// Never writes anything — pointing, not doing.
pub(crate) fn first_run_hint(config_dir: &Path) -> Option<String> {
    if config_dir.exists() {
        let settings_only = std::fs::read_to_string(config_dir.join("config.toml"))
            .ok()
            .is_some_and(|t| settings_only_table(&t).is_some());
        if !settings_only {
            return None;
        }
    }
    Some(format!(
        "first run — no config at {}. `hotl setup` writes a starter config; `hotl doctor` checks your setup.",
        config_dir.display()
    ))
}

pub(crate) struct FileRefPolicy {
    pub rules: std::sync::Arc<hotl_tools::rules::Rules>,
    pub read_deny: hotl_tools::sandbox::ReadDeny,
    pub typed: bool,
    rules_unread: bool,
}

impl FileRefPolicy {
    pub(crate) fn not_typed() -> Self {
        Self {
            rules: Default::default(),
            read_deny: Default::default(),
            typed: false,
            rules_unread: false,
        }
    }

    pub(crate) fn typed(
        rules: std::sync::Arc<hotl_tools::rules::Rules>,
        config_dir: &Path,
        data_dir: &Path,
        home: Option<&Path>,
    ) -> Self {
        let containment = hotl_tools::rules::project(&rules, &|p| dunce::canonicalize(p).ok());
        let read_deny = hotl_tools::sandbox::ReadDeny {
            always: vec![config_dir.to_path_buf(), data_dir.to_path_buf()],
            secrets: home
                .map(hotl_tools::sandbox::credential_read_paths)
                .unwrap_or_default(),
            rules: containment.read_deny.into_iter().map(|d| d.path).collect(),
            lifted: Vec::new(),
        };
        Self {
            rules,
            read_deny,
            typed: true,
            rules_unread: false,
        }
    }

    pub(crate) fn typed_for(text: &str) -> Self {
        if text.contains("@[") {
            Self::typed_from_config()
        } else {
            Self::not_typed()
        }
    }

    pub(crate) fn typed_from_config() -> Self {
        let config_dir = crate::agent::paths::config_dir();
        let rules = crate::config::Config::load(&config_dir)
            .map_err(|e| e.to_string())
            .and_then(|cfg| crate::agent::rules_load::load_rules_reporting(&cfg))
            .map(|(rules, _)| rules);
        Self::typed_from_loaded(
            rules,
            &config_dir,
            &crate::agent::paths::data_dir(),
            crate::config::home_dir().as_deref(),
        )
    }

    pub(crate) fn typed_from_loaded(
        rules: Result<std::sync::Arc<hotl_tools::rules::Rules>, String>,
        config_dir: &Path,
        data_dir: &Path,
        home: Option<&Path>,
    ) -> Self {
        let rules_unread = rules.is_err();
        Self {
            rules_unread,
            ..Self::typed(rules.unwrap_or_default(), config_dir, data_dir, home)
        }
    }

    fn refusal(&self, path: &str) -> Option<&'static str> {
        use hotl_tools::sandbox::ReadTier;
        if self.rules_unread {
            return Some("hotl could not load your config, so it cannot check your deny rules");
        }
        match self.read_deny.tier_of(Path::new(path)) {
            Some(ReadTier::HotlOwn) => {
                return Some("hotl's own files are never read into a prompt")
            }
            Some(ReadTier::Credential) => {
                return Some("credential files are never read into a prompt")
            }
            Some(ReadTier::DenyRule) => return Some("a deny rule covers it"),
            None => {}
        }
        let [resolved, _] = hotl_tools::sandbox::read_candidates(Path::new(path));
        let denied = |p: &str| {
            self.rules
                .denied("read", &serde_json::json!({ "path": p }))
                .is_some()
        };
        (denied(path) || denied(&resolved.to_string_lossy())).then_some("a deny rule covers it")
    }
}

/// Expand `@[path]` tokens in a prompt to the file's contents (zsh `@[file]`
/// capture, M1 residual). A missing/unreadable file leaves the token in place
/// with an inline note — never silently dropped, never a hard error. Each
/// captured file is wrapped so the model knows where the text came from.
pub(crate) fn expand_typed_file_refs(text: &str) -> String {
    expand_file_refs(text, &FileRefPolicy::typed_for(text))
}

pub(crate) fn expand_file_refs(text: &str, policy: &FileRefPolicy) -> String {
    if !policy.typed {
        return text.to_string();
    }
    let mut taken = 0u64;
    each_file_ref(text, |path| match policy.refusal(path) {
        Some(reason) => format!("@[{path}] (not read: {reason})"),
        None => read_file_ref(path, &mut taken),
    })
}

pub(crate) const FILE_REF_MAX_BYTES: u64 = 256 * 1024;
pub(crate) const FILE_REF_PROMPT_MAX_BYTES: u64 = 1024 * 1024;
pub(crate) const FILE_REF_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) async fn expand_file_refs_off_thread(text: &str) -> String {
    expand_file_refs_within(text, FILE_REF_WAIT, expand_typed_file_refs).await
}

pub(crate) async fn expand_file_refs_within(
    text: &str,
    wait: std::time::Duration,
    expand: fn(&str) -> String,
) -> String {
    if !text.contains("@[") {
        return text.to_owned();
    }
    let owned = text.to_owned();
    let job = tokio::task::spawn_blocking(move || expand(&owned));
    match tokio::time::timeout(wait, job).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => each_file_ref(text, |path| format!("@[{path}] (could not read: {e})")),
        Err(_) => each_file_ref(text, |path| {
            format!(
                "@[{path}] (not read: the disk did not answer in {} s)",
                wait.as_secs()
            )
        }),
    }
}

fn each_file_ref(text: &str, mut replace: impl FnMut(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("@[") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find(']') else {
            out.push_str(&rest[start..]);
            return out;
        };
        out.push_str(&replace(&after[..end]));
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn read_file_ref(path: &str, taken: &mut u64) -> String {
    use std::io::Read;
    let not_regular = || format!("@[{path}] (not read: not a regular file)");
    let over_cap = |bytes: u64| {
        format!(
            "@[{path}] (not read: {} KB is over the {} KB limit for @[file]; ask for it to be read instead)",
            bytes.div_ceil(1024),
            FILE_REF_MAX_BYTES / 1024
        )
    };
    let over_total = || {
        format!(
            "@[{path}] (not read: this prompt's @[file] total is over {} MB)",
            FILE_REF_PROMPT_MAX_BYTES / (1024 * 1024)
        )
    };
    let could_not = |e: std::io::Error| format!("@[{path}] (could not read: {e})");
    if *taken > FILE_REF_PROMPT_MAX_BYTES {
        return over_total();
    }
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => return could_not(e),
    };
    if !meta.is_file() {
        return not_regular();
    }
    if meta.len() > FILE_REF_MAX_BYTES {
        return over_cap(meta.len());
    }
    if *taken + meta.len() > FILE_REF_PROMPT_MAX_BYTES {
        *taken = FILE_REF_PROMPT_MAX_BYTES + 1;
        return over_total();
    }
    let file = match open_without_waiting(path) {
        Ok(file) => file,
        Err(e) => return could_not(e),
    };
    match file.metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return not_regular(),
        Err(e) => return could_not(e),
    }
    let mut content = String::new();
    let read = match file
        .take(FILE_REF_MAX_BYTES + 1)
        .read_to_string(&mut content)
    {
        Ok(read) => read as u64,
        Err(e) => return could_not(e),
    };
    if read > FILE_REF_MAX_BYTES {
        return over_cap(read);
    }
    if *taken + read > FILE_REF_PROMPT_MAX_BYTES {
        *taken = FILE_REF_PROMPT_MAX_BYTES + 1;
        return over_total();
    }
    *taken += read;
    format!("\n<file path=\"{path}\">\n{content}\n</file>\n")
}

#[cfg(unix)]
fn open_without_waiting(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_without_waiting(path: &str) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_text_without_a_file_ref_loads_no_policy() {
        assert!(!FileRefPolicy::typed_for("hello there").typed);
        assert!(!FileRefPolicy::typed_for("mail me @ home [later]").typed);
        assert!(FileRefPolicy::typed_for("see @[src/a.rs]").typed);
    }

    #[test]
    fn a_typed_file_ref_is_not_read_when_the_rules_could_not_be_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "secret-canary\n").unwrap();
        let policy = FileRefPolicy::typed_from_loaded(
            Err("config.toml line 3: expected a table".into()),
            &dir.path().join("config"),
            &dir.path().join("data"),
            None,
        );
        let text = format!("see @[{}]", file.display());
        let out = expand_file_refs(&text, &policy);
        assert!(!out.contains("secret-canary"), "{out}");
        assert!(out.contains("not read"), "{out}");
        let policy = FileRefPolicy::typed_from_loaded(
            Ok(Default::default()),
            &dir.path().join("config"),
            &dir.path().join("data"),
            None,
        );
        assert!(expand_file_refs(&text, &policy).contains("secret-canary"));
    }

    #[test]
    fn the_starter_config_does_not_promise_a_prompt_under_bypass() {
        assert!(!DEFAULT_CONFIG.contains("ALWAYS ask"));
        assert!(!DEFAULT_CONFIG.contains("still asks"));
        assert!(DEFAULT_CONFIG.contains("In \"bypass\" (set above) nothing"));
    }

    #[test]
    fn setup_writes_then_preserves() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("hotl");
        assert_eq!(setup_main(&cfg, false), 0);
        assert!(cfg.join("config.toml").exists());
        // Second run without --force keeps the (possibly edited) file.
        std::fs::write(cfg.join("config.toml"), "# edited\n").unwrap();
        setup_main(&cfg, false);
        assert_eq!(
            std::fs::read_to_string(cfg.join("config.toml")).unwrap(),
            "# edited\n"
        );
        // --force overwrites.
        setup_main(&cfg, true);
        assert!(std::fs::read_to_string(cfg.join("config.toml"))
            .unwrap()
            .contains("allow"));
    }

    #[test]
    fn setup_creates_a_private_directory_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("hotl");
        assert_eq!(setup_main(&cfg, false), 0);
        for p in [cfg.clone(), cfg.join("config.toml")] {
            let access = hotl_platform::PRIVATE_FS.effective_access(&p).unwrap();
            assert!(
                access.owner_only,
                "{p:?} readable by {:?}",
                access.other_readers
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&cfg), 0o700);
            assert_eq!(mode(&cfg.join("config.toml")), 0o600);
        }
    }

    #[test]
    fn force_keeps_a_dated_copy_of_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "# mine\n").unwrap();
        let wrote = write_if_absent(&cfg, DEFAULT_CONFIG, true, "20261202-101500");
        let backup = dir.path().join("config.toml.bak-20261202-101500");
        assert!(matches!(&wrote, Wrote::Replaced(b) if *b == backup));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "# mine\n");
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), DEFAULT_CONFIG);
    }

    #[test]
    fn force_writes_nothing_when_the_copy_fails() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "# mine\n").unwrap();
        std::fs::create_dir(dir.path().join("config.toml.bak-20261202-101500")).unwrap();
        let wrote = write_if_absent(&cfg, DEFAULT_CONFIG, true, "20261202-101500");
        assert!(matches!(wrote, Wrote::BackupFailed(_)));
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "# mine\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_copy_leaves_no_partial_backup() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::create_dir(&cfg).unwrap();
        let wrote = write_if_absent(&cfg, DEFAULT_CONFIG, true, "20261202-101500");
        assert!(matches!(wrote, Wrote::BackupFailed(_)));
        assert!(!dir.path().join("config.toml.bak-20261202-101500").exists());
    }

    #[test]
    fn force_with_no_existing_file_makes_no_backup() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let wrote = write_if_absent(&cfg, DEFAULT_CONFIG, true, "20261202-101500");
        assert!(matches!(wrote, Wrote::Created));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn setup_fills_a_theme_only_config_and_keeps_the_palette() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("hotl");
        std::fs::create_dir_all(&cfg).unwrap();
        let theme = "[settings.theme]\npreset = \"nord\"\n";
        std::fs::write(cfg.join("config.toml"), theme).unwrap();
        assert_eq!(setup_main(&cfg, false), 0);
        let text = std::fs::read_to_string(cfg.join("config.toml")).unwrap();
        assert!(text.starts_with(DEFAULT_CONFIG), "{text}");
        assert!(text.ends_with(theme), "{text}");
        let parsed: toml::Value = toml::from_str(&text).expect("valid toml");
        assert_eq!(parsed["settings"]["theme"]["preset"].as_str(), Some("nord"));
        assert!(parsed.get("provider").is_some());
    }

    #[test]
    fn setup_keeps_a_config_with_more_than_settings() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("hotl");
        std::fs::create_dir_all(&cfg).unwrap();
        for text in [
            "[settings.theme]\npreset = \"nord\"\n[provider]\nmodel = \"x/y\"\n",
            "[settings.theme\npreset = \"nord\"\n",
            "settings = { theme = { preset = \"nord\" } }\n",
            "# nothing\n",
        ] {
            std::fs::write(cfg.join("config.toml"), text).unwrap();
            assert_eq!(setup_main(&cfg, false), 0);
            assert_eq!(
                std::fs::read_to_string(cfg.join("config.toml")).unwrap(),
                text
            );
        }
    }

    #[test]
    fn first_run_hint_only_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(first_run_hint(&dir.path().join("nope")).is_some());
        assert!(first_run_hint(dir.path()).is_none());
    }

    #[test]
    fn first_run_hint_shows_while_config_holds_only_settings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "[settings.theme]\npreset = \"nord\"\n").unwrap();
        assert!(first_run_hint(dir.path()).is_some());
        std::fs::write(&file, "[settings]\nx = 1\n[provider]\nmodel = \"m\"\n").unwrap();
        assert!(first_run_hint(dir.path()).is_none());
        std::fs::write(&file, "[provider]\nmodel = \"m\"\n").unwrap();
        assert!(first_run_hint(dir.path()).is_none());
    }

    #[test]
    fn file_refs_expand_and_degrade() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("note.txt");
        std::fs::write(&f, "hello from file").unwrap();
        let prompt = format!("summarize @[{}] please", f.display());
        let out = expand_file_refs(&prompt, &plain_policy());
        assert!(out.contains("hello from file") && out.contains("<file path="));
        assert!(out.starts_with("summarize") && out.trim_end().ends_with("please"));
        // A missing file leaves an inline note, not an error.
        let missing = expand_file_refs("see @[/no/such/file]", &plain_policy());
        assert!(missing.contains("could not read"));
        // Text with no token is untouched.
        assert_eq!(
            expand_file_refs("plain prompt", &plain_policy()),
            "plain prompt"
        );
        // Unclosed token is left verbatim.
        assert_eq!(
            expand_file_refs("oops @[unclosed", &plain_policy()),
            "oops @[unclosed"
        );
    }

    fn plain_policy() -> FileRefPolicy {
        FileRefPolicy::typed(
            Default::default(),
            Path::new("/nonexistent-hotl-config"),
            Path::new("/nonexistent-hotl-data"),
            None,
        )
    }

    struct Layout {
        _dir: tempfile::TempDir,
        root: std::path::PathBuf,
        home: std::path::PathBuf,
        config: std::path::PathBuf,
        data: std::path::PathBuf,
    }

    fn layout() -> Layout {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        let config = root.join("config");
        let data = root.join("data");
        for d in [&home, &config, &data] {
            std::fs::create_dir_all(d).unwrap();
        }
        Layout {
            _dir: dir,
            root,
            home,
            config,
            data,
        }
    }

    fn policy_for(l: &Layout, rules: hotl_tools::rules::Rules) -> FileRefPolicy {
        FileRefPolicy::typed(
            std::sync::Arc::new(rules),
            &l.config,
            &l.data,
            Some(&l.home),
        )
    }

    fn token(path: &Path) -> String {
        format!("look at @[{}] now", path.display())
    }

    #[test]
    fn a_piped_prompt_keeps_its_at_tokens_unexpanded() {
        let l = layout();
        let f = l.root.join("notes.txt");
        std::fs::write(&f, "SECRET BODY").unwrap();
        let text = token(&f);
        assert_eq!(expand_file_refs(&text, &FileRefPolicy::not_typed()), text);
    }

    #[test]
    fn a_typed_token_naming_a_credential_file_is_not_read() {
        let l = layout();
        let key = l.home.join(".ssh").join("id_ed25519");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "PRIVATE KEY").unwrap();
        let out = expand_file_refs(
            &token(&key),
            &policy_for(&l, hotl_tools::rules::Rules::default()),
        );
        assert!(!out.contains("PRIVATE KEY"), "{out}");
        assert!(
            out.contains(&format!(
                "@[{}] (not read: credential files are never read into a prompt)",
                key.display()
            )),
            "{out}"
        );
    }

    #[test]
    fn a_typed_token_naming_hotls_own_folder_is_not_read() {
        let l = layout();
        let token_file = l.data.join("run").join("abc.token");
        std::fs::create_dir_all(token_file.parent().unwrap()).unwrap();
        std::fs::write(&token_file, "SESSION TOKEN").unwrap();
        let hooks = l.config.join("hooks.toml");
        std::fs::write(&hooks, "HOOKS").unwrap();
        let policy = policy_for(&l, hotl_tools::rules::Rules::default());
        for f in [&token_file, &hooks] {
            let out = expand_file_refs(&token(f), &policy);
            assert!(
                !out.contains("SESSION TOKEN") && !out.contains("HOOKS"),
                "{out}"
            );
            assert!(
                out.contains(&format!(
                    "@[{}] (not read: hotl's own files are never read into a prompt)",
                    f.display()
                )),
                "{out}"
            );
        }
    }

    #[test]
    fn a_typed_token_a_read_deny_rule_covers_is_not_read() {
        let l = layout();
        let vault = l.root.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        let f = vault.join("plan.txt");
        std::fs::write(&f, "HIDDEN PLAN").unwrap();
        let rules = hotl_tools::rules::Rules::from_toml(&format!(
            "[[deny]]\ntool = \"read\"\npath_prefix = '{}'\n",
            vault.display()
        ))
        .unwrap();
        let out = expand_file_refs(&token(&f), &policy_for(&l, rules));
        assert!(!out.contains("HIDDEN PLAN"), "{out}");
        assert!(
            out.contains(&format!(
                "@[{}] (not read: a deny rule covers it)",
                f.display()
            )),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_credential_file_is_not_read() {
        let l = layout();
        let key = l.home.join(".aws").join("credentials");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "AWS SECRET").unwrap();
        let link = l.root.join("innocent.txt");
        std::os::unix::fs::symlink(&key, &link).unwrap();
        let out = expand_file_refs(
            &token(&link),
            &policy_for(&l, hotl_tools::rules::Rules::default()),
        );
        assert!(!out.contains("AWS SECRET"), "{out}");
        assert!(
            out.contains(&format!(
                "@[{}] (not read: credential files are never read into a prompt)",
                link.display()
            )),
            "{out}"
        );
    }

    #[test]
    fn a_typed_token_for_an_ordinary_file_is_read() {
        let l = layout();
        let f = l.root.join("elsewhere").join("notes.txt");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "ORDINARY BODY").unwrap();
        let out = expand_file_refs(
            &token(&f),
            &policy_for(&l, hotl_tools::rules::Rules::default()),
        );
        assert!(out.contains("ORDINARY BODY"), "{out}");
        assert!(
            out.contains(&format!("<file path=\"{}\">", f.display())),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        let prompt = format!("see @[{}]", fifo.display());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(expand_file_refs(&prompt, &plain_policy()));
        });
        let out = rx.recv_timeout(std::time::Duration::from_secs(5));
        let writer = std::os::unix::fs::OpenOptionsExt::custom_flags(
            std::fs::OpenOptions::new().write(true),
            libc::O_NONBLOCK,
        )
        .open(&fifo);
        drop(writer);
        let out = out.expect("the expansion opened the pipe and waited on it");
        assert_eq!(
            out,
            format!("see @[{}] (not read: not a regular file)", fifo.display())
        );
        let dir_ref = format!("@[{}]", dir.path().display());
        assert_eq!(
            expand_file_refs(&dir_ref, &plain_policy()),
            format!("{dir_ref} (not read: not a regular file)")
        );
    }

    #[test]
    fn a_file_over_the_cap_is_left_as_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.log");
        std::fs::write(&big, vec![b'x'; 300 * 1024]).unwrap();
        let at_cap = dir.path().join("at_cap.log");
        std::fs::write(&at_cap, vec![b'y'; 256 * 1024]).unwrap();
        let out = expand_file_refs(
            &format!("@[{}] @[{}]", big.display(), at_cap.display()),
            &plain_policy(),
        );
        assert!(
            out.starts_with(&format!(
                "@[{}] (not read: 300 KB is over the 256 KB limit for @[file]; ask for it to be read instead)",
                big.display()
            )),
            "{}",
            &out[..200]
        );
        assert!(!out.contains(&"x".repeat(1024)));
        assert!(out.contains(&"y".repeat(256 * 1024)));
    }

    #[test]
    fn the_per_prompt_total_stops_further_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut refs = Vec::new();
        for i in 0..5 {
            let f = dir.path().join(format!("part{i}.txt"));
            std::fs::write(&f, vec![b'a' + i as u8; 250 * 1024]).unwrap();
            refs.push(format!("@[{}]", f.display()));
        }
        let small = dir.path().join("small.txt");
        std::fs::write(&small, "tiny").unwrap();
        refs.push(format!("@[{}]", small.display()));
        let out = expand_file_refs(&refs.join(" "), &plain_policy());
        for i in 0..4u8 {
            assert!(out.contains(&((b'a' + i) as char).to_string().repeat(250 * 1024)));
        }
        assert!(!out.contains(&"e".repeat(1024)));
        for r in &refs[4..] {
            assert!(
                out.contains(&format!(
                    "{r} (not read: this prompt's @[file] total is over 1 MB)"
                )),
                "{r}"
            );
        }
    }

    #[test]
    fn a_silent_disk_leaves_every_ref_as_a_note() {
        #[allow(clippy::disallowed_methods)]
        fn silent(text: &str) -> String {
            std::thread::sleep(std::time::Duration::from_secs(2));
            text.to_owned()
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = runtime.block_on(expand_file_refs_within(
            "see @[a.txt] and @[b.txt]",
            std::time::Duration::from_secs(1),
            silent,
        ));
        assert_eq!(
            out,
            "see @[a.txt] (not read: the disk did not answer in 1 s) and @[b.txt] (not read: the disk did not answer in 1 s)"
        );
    }

    // Version comparison moved to `update.rs` with its only caller.
}
