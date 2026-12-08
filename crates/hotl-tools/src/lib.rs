//! L4 — the tool system.
//!
//! Four built-ins (read / edit / write / bash), a permission-gate seam, and
//! the protected execute-later path class (SECURITY.md). Every failure
//! message is a prompt: it tells the model what to do next. Erasure happens
//! once: tools are `dyn Tool` in the registry.

#![deny(clippy::print_stderr, clippy::print_stdout)]

pub mod agents;
pub mod ask;
pub mod b64;
mod builtins;
mod capture;
pub mod children;
pub mod coerce;
pub mod concurrency;
pub mod diagnostics;
pub mod formatters;
pub(crate) mod fsguard;
pub mod jobs;
pub(crate) mod matcher;
pub(crate) mod minified;
pub mod net;
pub mod path;
pub mod plugins;
pub mod posture;
#[cfg(test)]
mod prop_matcher;
pub mod remember;
pub mod report_tool;
pub mod rules;
pub mod sandbox;
#[cfg(target_os = "linux")]
pub(crate) mod seccomp;
pub mod shell;
pub mod shlex;
pub mod skills;
#[cfg(test)]
pub(crate) mod testsupport;
pub mod todo;
pub mod user_shell;
pub mod web;
pub mod winfloor;

pub use ask::AskUserTool;
pub use builtins::{
    before_write, BashTool, EditTool, GlobTool, GrepTool, LineNumbers, ReadTool, WriteTool,
};
pub use minified::{minify_prompt_line, MinifyConfig};
pub use remember::RememberTool;
pub use report_tool::ReportResultTool;
pub use todo::{PresentPlanTool, TodoWriteTool};
pub use web::{WebFetchTool, WebSearchTool};

use std::sync::{Arc, OnceLock};

use futures_util::future::BoxFuture;
use hotl_types::ToolDef;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// What executing a call requires from the human on the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permission {
    /// Read-only: runs without asking.
    None,
    /// Mutating/executing: y/n ask with this one-line summary.
    Ask { summary: String },
    /// A protected-floor hit: escalated warning ask under ask/dontask/plan;
    /// `class` is what bypass mode maps to a non-blocking flagged verdict
    /// (see `Rules::evaluate`).
    AskProtected {
        summary: String,
        why: String,
        class: ProtectedClass,
    },
}

/// *Why* a call is on the protected floor. The gate maps this to a per-mode
/// disposition: ask/dontask/plan always ask; bypass flags (allow-or-refuse
/// with a loud notice) instead of blocking — except `TrustFirstUse`, which
/// asks in every interactive mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtectedClass {
    /// Read of a path outside the session root.
    OutsideRead,
    /// Write/edit of a path outside the session root and every granted extra.
    OutsideWrite,
    /// Write into the execute-later class inside the boundary.
    ExecuteLater,
    /// hotl's own config/data dirs — the permission gate itself (Tier A).
    HotlOwn,
    /// First-use (or changed-program) trust screen for an MCP/retrieval server.
    TrustFirstUse,
    /// Web fetch targeting the private network or loopback.
    PrivateNet,
    /// Web fetch targeting a cloud-metadata endpoint.
    Metadata,
}

impl ProtectedClass {
    /// Short human label, feeding both the flagged verdict's rule string and
    /// the TUI notice line.
    pub fn label(self) -> &'static str {
        match self {
            Self::OutsideRead => "outside-session read",
            Self::OutsideWrite => "outside-session write",
            Self::ExecuteLater => "protected write",
            Self::HotlOwn => "hotl config",
            Self::TrustFirstUse => "first-use trust",
            Self::PrivateNet => "private-network fetch",
            Self::Metadata => "metadata fetch",
        }
    }
}

/// Machine-readable facts about a result, beside the prose the model reads.
/// Every field is `None` when the tool cannot say — a killed process has no
/// exit code, and a tool that does not search has nothing to report about
/// matches. The engine's expectation check (0050 T5) is the only consumer;
/// it never parses the content, which is the model's, not the harness's.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutcomeFacts {
    /// The process's exit status, when it exited on its own.
    pub exit: Option<i32>,
    /// Whether a search found anything.
    pub matched: Option<bool>,
    /// What one delegated sub-agent run reported (0058 T2). `Some` only for
    /// `spawn`; the turn folds these into its per-turn `delegation` frame.
    /// Boxed: a `ToolOutcome` rides every `Result<_, ToolOutcome>` in here.
    pub delegation: Option<Box<DelegationFacts>>,
    pub before: Option<Before>,
    pub flag: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Before {
    Absent,
    Text(String),
    Unshown,
}

/// One `spawn` call's contribution to the turn's delegation summary.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DelegationFacts {
    /// Paths the child said it touched. Two siblings naming the same path is
    /// duplicated work, which is the number worth watching.
    pub files_touched: Vec<String>,
    /// The child claimed `completed` and the caller's own `validate_cmd`
    /// disagreed.
    pub false_completion: bool,
    /// The child's own token bill, summed over its turns (0072 D11): the
    /// parent's caps charge it, its context fullness does not.
    pub usage: hotl_types::TokenUsage,
    /// The model the child sampled with — what `usage` is priced at.
    pub model: String,
    /// Tool calls the child made, against the parent's `max_tool_calls`.
    pub tool_calls: u64,
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    pub facts: OutcomeFacts,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            facts: OutcomeFacts::default(),
        }
    }
    /// Errors-as-prompts: `content` must tell the model how to proceed.
    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            facts: OutcomeFacts::default(),
        }
    }
    /// Attach the machine-readable half. Chained onto `ok`/`err` so no
    /// construction site has to name every field.
    pub fn with_facts(mut self, facts: OutcomeFacts) -> Self {
        self.facts = facts;
        self
    }
}

pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &str;
    fn schema(&self) -> Value;
    fn permission(&self, input: &Value) -> Permission;
    /// Card label for a gate-free (`Permission::None`) call, whose card would
    /// otherwise show only the bare tool name. Cosmetic: never a gate.
    fn display_summary(&self, _input: &Value) -> Option<String> {
        None
    }
    /// May calls to this tool run concurrently with other parallel-safe calls
    /// in the same assistant batch? Only for tools whose calls cannot observe
    /// or affect each other (pure reads, isolated child sessions). Mutating or
    /// executing tools stay serial: the default is the safe answer.
    fn parallel_safe(&self) -> bool {
        false
    }
    /// Does this tool only ever read (no filesystem mutation, no execution,
    /// no network side effects)? Read-only tools still run under `dontask`,
    /// and they are the set a `ToolScope::ReadOnly` sub-agent gets. Like
    /// `parallel_safe`, the default is the safe answer (false), and each read
    /// tool opts in.
    fn read_only(&self) -> bool {
        false
    }
    /// Does this tool exist to change files? Plan mode puts these on the same
    /// footing as a protected path: always ask, never auto.
    ///
    /// Default false, unlike `read_only`'s safe-answer default, and
    /// deliberately: a tool hotl cannot classify is governed by `mode` alone,
    /// which is exactly what plan mode promises for everything it can't prove.
    /// Defaulting true would block MCP-backed tools, which cannot know.
    fn edits_files(&self) -> bool {
        false
    }
    /// Is this tool only offered while plan mode is on (`present_plan`)?
    /// Plan mode's roster is otherwise a strict subset of the ordinary one;
    /// this is the single tool that goes the other way.
    fn plan_only(&self) -> bool {
        false
    }
    /// Does this tool block on a nested hotl session (`spawn`, `workflow`)?
    /// Such a call draws no subprocess permit: holding a leaf permit while
    /// the child runs its own tools deadlocks a small `subprocs` budget.
    fn awaits_child_session(&self) -> bool {
        false
    }
    fn shell_command(&self, _input: &Value) -> Option<String> {
        None
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome>;
}

/// The human on the loop. Native CLI implements a y/n prompt; headless
/// default-denies. No allow-rule persistence exists until the
/// M1 sandbox floor — every ask is asked.
pub trait PermissionGate: Send + Sync {
    fn ask<'a>(&'a self, summary: &'a str, protected_why: Option<&'a str>) -> BoxFuture<'a, bool>;
}

/// Test/headless gates.
pub struct StaticGate(pub bool);
impl PermissionGate for StaticGate {
    fn ask<'a>(&'a self, _s: &'a str, _p: Option<&'a str>) -> BoxFuture<'a, bool> {
        Box::pin(std::future::ready(self.0))
    }
}

/// Tools are `Arc<dyn Tool>`, not `Box<dyn Tool>`: a `Registry` is cheap to
/// `Clone` (an Arc-bump per tool, no re-walk of skill roots or MCP config),
/// which lets a caller layer one session-specific tool (`todo_write`, wired
/// to that session's own actor) onto the process-wide shared registry
/// without rebuilding it or making every tool instance `Clone` itself.
#[derive(Clone)]
pub struct Registry {
    tools: Vec<Arc<dyn Tool>>,
}

impl Registry {
    /// The six builtins, cheap to call repeatedly: the tool instances are
    /// built once — `is_read_only` (agents.rs) is the hot no-diagnostics
    /// caller, a spawn-gate check per `spawn` call (T3-30) — and every call
    /// after the first just clones the `Vec<Arc<dyn Tool>>` (an Arc-bump
    /// per tool, no reconstruction). Registering onto the returned
    /// `Registry` only ever mutates the caller's own clone, never the
    /// memoized prototype.
    pub fn builtin() -> Self {
        static BUILTIN: OnceLock<Registry> = OnceLock::new();
        BUILTIN
            .get_or_init(|| {
                Self::builtin_with(
                    formatters::Formatters::default(),
                    diagnostics::Diagnostics::default(),
                    MinifyConfig::default(),
                    Arc::default(),
                )
            })
            .clone()
    }

    /// Builtins with post-mutation diagnostics (M3a) shared by edit/write, and
    /// the `[minify]` section read/edit consult. Both are caller-supplied per
    /// call, so unlike `builtin` above this always builds fresh.
    pub fn builtin_with(
        fmt: formatters::Formatters,
        diag: diagnostics::Diagnostics,
        minify: MinifyConfig,
        rules: Arc<rules::Rules>,
    ) -> Self {
        Self::builtin_with_root(
            fmt,
            diag,
            minify,
            Arc::from(fsguard::workspace_root()),
            rules,
        )
    }

    /// The same builtins, resolving every relative path against `root` instead
    /// of the process workspace. An isolated sub-agent gets one of these rooted
    /// at its git worktree (`hotl::agent::HotlChildBuilder::spawn_child`), which
    /// is how two mutating children stop sharing one working directory.
    ///
    /// `root` must be the process workspace root or a directory beneath it —
    /// the kernel write floor is process-wide and set once at startup, so a
    /// root outside it would pass `fsguard` and then be refused by the sandbox.
    pub fn builtin_with_root(
        fmt: formatters::Formatters,
        diag: diagnostics::Diagnostics,
        minify: MinifyConfig,
        root: Arc<std::path::Path>,
        rules: Arc<rules::Rules>,
    ) -> Self {
        let fmt = Arc::new(fmt);
        let diag = Arc::new(diag);
        Self {
            tools: vec![
                Arc::new(ReadTool {
                    minify: minify.clone(),
                    root: root.clone(),
                }),
                Arc::new(EditTool {
                    fmt: fmt.clone(),
                    diag: diag.clone(),
                    minify,
                    root: root.clone(),
                }),
                Arc::new(WriteTool {
                    fmt,
                    diag,
                    root: root.clone(),
                }),
                Arc::new(BashTool { root: root.clone() }),
                Arc::new(GlobTool {
                    root: root.clone(),
                    rules: rules.clone(),
                }),
                Arc::new(GrepTool { root, rules }),
            ],
        }
    }

    /// The six rooted builtins — what [`Self::builtin_with_root`] makes.
    pub const ROOTED: [&'static str; 6] = ["read", "edit", "write", "bash", "glob", "grep"];

    /// This registry with its six file tools re-rooted at `root` (0065 T5): a
    /// session that works in a git worktree keeps every other tool it was
    /// built with — MCP, skills, web, the per-session registrations — and
    /// rediscovers nothing. `root` obeys `builtin_with_root`'s rule: the
    /// process workspace or a directory beneath it.
    pub fn rerooted(
        &self,
        fmt: formatters::Formatters,
        diag: diagnostics::Diagnostics,
        minify: MinifyConfig,
        root: Arc<std::path::Path>,
        rules: Arc<rules::Rules>,
    ) -> Registry {
        let mut out = Self::builtin_with_root(fmt, diag, minify, root, rules);
        out.tools.extend(
            self.tools
                .iter()
                .filter(|t| !Self::ROOTED.contains(&t.name()))
                .cloned(),
        );
        out
    }

    /// Register an additional tool (MCP meta-tool, skills — M3).
    ///
    /// INVARIANT: names are unique. `get` returns the first registration, so a
    /// duplicate is refused rather than advertised — `defs()` sending two tools
    /// under one name is a provider-side error, and the second would be
    /// permanently unreachable anyway. Enforced by
    /// `duplicate_tool_names_are_refused_not_double_advertised`.
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        let _ = self.try_register(tool);
    }

    pub fn replace(&mut self, tool: Box<dyn Tool>) {
        let name = tool.name();
        self.tools.retain(|t| t.name() != name);
        self.tools.push(Arc::from(tool));
    }

    /// Same, reporting the clash so a caller that can surface it does. The
    /// existing registration is the one kept.
    pub fn try_register(&mut self, tool: Box<dyn Tool>) -> Result<(), String> {
        let name = tool.name();
        if self.tools.iter().any(|t| t.name() == name) {
            return Err(format!(
                "a tool named `{name}` is already registered; the existing one is kept"
            ));
        }
        self.tools.push(Arc::from(tool));
        Ok(())
    }

    pub fn defs(&self) -> Vec<ToolDef> {
        self.tools
            .iter()
            .map(|t| ToolDef {
                name: t.name().to_string(),
                description: t.description().to_string(),
                input_schema: t.schema(),
            })
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|b| b.as_ref())
    }

    /// The roster a session in plan mode advertises: every tool except the
    /// ones that edit files. Deliberately **not** built on
    /// [`Registry::filtered`], which also strips `spawn`/`workflow` — a
    /// parent session in plan mode still delegates.
    pub fn without_edit_tools(&self) -> Registry {
        Registry {
            tools: self
                .tools
                .iter()
                .filter(|t| !t.edits_files())
                .cloned()
                .collect(),
        }
    }

    /// The ordinary roster: everything except the tools that only exist
    /// inside plan mode (`present_plan`). The complement of the filter above
    /// — the two together are what make the plan toggle move the roster in
    /// both directions.
    pub fn without_plan_tools(&self) -> Registry {
        Registry {
            tools: self
                .tools
                .iter()
                .filter(|t| !t.plan_only())
                .cloned()
                .collect(),
        }
    }

    /// A child registry containing only the tools of `self` that satisfy
    /// `keep`, in the same order — cheap (`Arc`-clone per kept tool, no
    /// rebuild). `spawn` and `workflow` are defensively excluded regardless
    /// of `keep`: the depth-1 cap is this method's job to preserve, not each
    /// caller's (see `hotl_tools::agents::filter_registry`, the only current
    /// caller).
    pub fn filtered(&self, keep: impl Fn(&dyn Tool) -> bool) -> Registry {
        Registry {
            tools: self
                .tools
                .iter()
                // `remember` too (0069): a child's lesson is its typed return.
                // `workflow` is the one stripped for structure (never nested,
                // 0072 D9); `spawn` is a per-session registration a child's
                // builder adds back when `[agents] max_depth` allows.
                .filter(|t| {
                    !matches!(t.name(), "spawn" | "workflow" | "remember") && keep(t.as_ref())
                })
                .cloned()
                .collect(),
        }
    }

    /// Whether every tool in this registry is read-only — used to decide if
    /// a resolved agent def's filtered child registry can run in parallel
    /// with a mutating one (the "guard parallel mutating children" hazard).
    pub fn all_read_only(&self) -> bool {
        self.tools.iter().all(|t| t.read_only())
    }
}

/// The credential class, shared by the execute-later *write* classification
/// below and the kernel read-carve (`sandbox::credential_read_paths`). One
/// list, so the two cannot drift.
///
/// Entries are `$HOME`-relative and carry their trailing separator: the write
/// classification matches them as substrings of a normalized path, so
/// `.ssh/` must not also match `.sshrc`.
pub(crate) const CREDENTIAL_DIRS: &[&str] = &[
    ".ssh/",
    ".aws/",
    ".config/gcloud/",
    ".azure/",
    ".config/gh/",
    ".config/op/",
    ".gnupg/private-keys-v1.d/",
];
/// The `$HOME` dotfiles in the same class — matched on the basename.
pub(crate) const CREDENTIAL_FILES: &[&str] = &[".npmrc", ".pypirc", ".netrc", ".dockercfg"];
pub(crate) const CREDENTIAL_HOME_FILES: &[&str] = &[
    ".git-credentials",
    ".kube/config",
    ".docker/config.json",
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".terraform.d/credentials.tfrc.json",
];

/// Drop the `bash` tool when no POSIX shell resolves.
///
/// This is capability *subtraction* through the existing `Registry::filtered`
/// — the same mechanism `ARCHITECTURE.md` promises for the browser profile,
/// used here rather than described. The model is **told** bash is unavailable
/// instead of being handed a shell whose grammar the deny rules cannot
/// analyze; see `shell` for why `cmd` and PowerShell are not fallbacks.
pub fn filter_for_shell(registry: Registry, have_shell: bool) -> Registry {
    if have_shell {
        return registry;
    }
    registry.filtered(|t| t.name() != "bash")
}

/// The execute-later class: files whose *write* is benign-looking but
/// whose later effect —
/// execution, authentication, or credential theft — happens outside any gate.
/// Writes here get the escalated warning ask instead of an ordinary one.
pub fn execute_later_reason(path: &str) -> Option<&'static str> {
    // Case-fold so a case-insensitive volume (APFS/NTFS by default) cannot
    // launder `MAKEFILE`/`BUILD.RS` past a byte-exact basename match. The
    // protected set is all-ASCII, so ascii-lowercasing both sides is exact and
    // free; on a case-sensitive volume the only effect is a harmless extra ask
    // for an oddly-cased name. Callers pass the fsguard-normalized relative
    // path, so `//` and `./` separator tricks are already collapsed here.
    // Normalize before matching, so the two spellings a Git Bash command line
    // mixes (`/c/Users/...` and `C:\Users\...`) reach the same verdict.
    let path = crate::path::normalize_separators(path);
    let path = crate::path::from_msys_drive(&path);
    let p = path.trim_start_matches("./").to_ascii_lowercase();
    let file = crate::path::basename(&p);
    if p.contains(".git/hooks/") {
        return Some("git hook: runs on your next git command");
    }
    if matches!(file, "makefile" | "gnumakefile" | "justfile") {
        return Some("build entrypoint: runs on your next make/just invocation");
    }
    // Build-time code entrypoints: a diagnostic or a plain `cargo build` /
    // `pytest` compiles and runs these (H-11's write-now/execute-later path).
    if matches!(file, "build.rs" | "conftest.py") || file.ends_with(".gyp") {
        return Some("build-time code: compiled and run by your build/test tooling");
    }
    if matches!(file, "agents.md" | "claude.md") {
        return Some("agent instructions: injected into future model contexts");
    }
    // `.agents/` joins the class (0068 D7): a project skill planted there is
    // read by the next session's roster walk.
    if file == "settings.json"
        || p.contains(".hotl/")
        || p.contains(".claude/")
        || p.contains(".agents/")
    {
        return Some("harness settings/hooks: change how future sessions behave");
    }
    // hotl's own config: allow rules live here, and [provider] api_key_helper
    // runs an arbitrary command at next startup, outside the tool sandbox.
    if p.contains(".config/hotl/") {
        return Some("hotl config: allow rules and the api-key-helper command run from here");
    }
    // Shell startup. `".bash_profile".ends_with(".profile")` is false — its
    // last eight bytes are `_profile` — so this family needs explicit entries,
    // not a suffix test. That single mismatch is what left everything but
    // `.profile` itself uncovered.
    // INVARIANT: every file the login/interactive shell sources is here.
    // Enforced by `shell_startup_family_is_covered_not_just_dot_profile`.
    if matches!(
        file,
        ".profile"
            | ".bash_profile"
            | ".bash_login"
            | ".bash_logout"
            | ".bashrc"
            | ".zshrc"
            | ".zshenv"
            | ".zprofile"
            | ".zlogin"
    ) {
        return Some("shell startup file: runs in every new shell");
    }
    // Toolchain entrypoints: each runs a command on the *next ordinary
    // invocation* of a tool the user already trusts.
    // INVARIANT: writing any of these is write-now/execute-later, so it takes
    // the escalated ask. Enforced by
    // `execute_later_covers_the_toolchain_entrypoints`.
    if p.contains(".cargo/config") {
        return Some("cargo config: build.rustc-wrapper and target runners execute on next build");
    }
    if file == ".envrc" {
        return Some("direnv script: runs when your shell enters this directory");
    }
    if file == "package.json" {
        return Some("npm scripts: postinstall/prepare run on your next npm install");
    }
    if file == "setup.py" {
        return Some("python build script: executed by pip/setuptools on next install");
    }
    if file == ".pre-commit-config.yaml" || file == ".pre-commit-config.yml" {
        return Some("pre-commit hooks: run on your next commit");
    }
    if matches!(
        file,
        "docker-compose.yml" | "docker-compose.yaml" | "compose.yml" | "compose.yaml"
    ) {
        return Some("compose file: defines commands and mounts for your next `up`");
    }
    if file == "tasks.json" || file == "launch.json" {
        return Some("editor task/launch config: runs commands from your editor");
    }
    // CI runs it on push, on infrastructure holding real credentials.
    if p.contains(".github/workflows/") {
        return Some("CI workflow: runs on your next push, with the repo's secrets");
    }
    // SSH: authorized_keys grants login; config can rewrite where ssh connects.
    // Its reason is specific, so it is matched ahead of the shared arm below
    // (it is a `CREDENTIAL_DIRS` entry too, and never reaches that arm).
    if p.contains(".ssh/") {
        return Some("SSH config/keys: can grant login or redirect your connections");
    }
    // Cloud + package-registry credentials: write-to-steal or token planting.
    if CREDENTIAL_DIRS.iter().any(|d| p.contains(d))
        || CREDENTIAL_FILES.contains(&file)
        || CREDENTIAL_HOME_FILES
            .iter()
            .any(|f| p == *f || p.ends_with(&format!("/{f}")))
    {
        return Some("credentials file: writing here can steal or plant auth tokens");
    }
    // git config aliases / hooksPath run as commands on the next git call.
    if file == ".gitconfig" || p.contains(".git/config") {
        return Some("git config: aliases here run as commands on your next git call");
    }
    // Schedulers and service definitions run code on a timer / at boot.
    if p.contains("/cron.")
        || file == "crontab"
        || p.contains("/systemd/")
        || file.ends_with(".service")
    {
        return Some("scheduler/service unit: runs code on a timer or at boot");
    }
    None
}

/// The canonical workspace root. Re-exported for downstream crates (hotl-mcp)
/// that must test whether a path is agent-writable — e.g. an MCP server whose
/// script lives inside the workspace and so cannot be durably trusted (Vuln 5).
pub fn workspace_root() -> &'static std::path::Path {
    fsguard::workspace_root()
}

tokio::task_local! {
    /// The provider `tool_use` id of the call running on this task, scoped by
    /// `turn.rs` around the single `Tool::run` future (the `SECRET_READS`
    /// shape). Lets a tool attribute its own side-stream — `spawn` stamps
    /// forwarded child events with it (0039).
    pub static CURRENT_CALL_ID: String;
}

/// The current call's `tool_use` id; `None` on any task outside a tool run.
pub fn current_call_id() -> Option<String> {
    CURRENT_CALL_ID.try_with(Clone::clone).ok()
}

/// One liveness sample from a running tool: the newest output line and the
/// counts behind it (0061 T12). Raw process output, deliberately not the
/// capped `outcome.content` `tool_done` reports — a command that printed
/// 60 KB and had it clipped really did print 60 KB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub tail: String,
    pub lines: u64,
    pub bytes: u64,
}

/// Where a tool's progress goes. A closure rather than a field on the tool:
/// `Registry::builtin()` is a process-wide `OnceLock` prototype with no
/// events sender to hand out, so the sink is scoped per call instead.
pub type ProgressSink = std::sync::Arc<dyn Fn(Progress) + Send + Sync>;

tokio::task_local! {
    /// Scoped by `turn.rs` around the same `Tool::run` future as
    /// [`CURRENT_CALL_ID`], so a frame is paired with its call by
    /// construction rather than by lookup.
    pub static PROGRESS_SINK: ProgressSink;
}

/// The sink for the call running on this task; `None` when nothing is
/// listening (headless, a child, or any task outside a tool run).
pub fn progress_sink() -> Option<ProgressSink> {
    PROGRESS_SINK.try_with(Clone::clone).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_registry_offers_no_minified_argument() {
        for def in Registry::builtin().defs() {
            assert!(
                !def.input_schema.to_string().contains("\"minified\""),
                "{} offers minified: {}",
                def.name,
                def.input_schema
            );
        }
    }

    /// Plan 0022 factored the credential paths out of `execute_later_reason`
    /// so the kernel *read*-carve and the *write* classification share one
    /// list. This is the anti-drift assertion: every entry still classifies,
    /// with the reason strings the asks (and their tests) already show.
    #[test]
    fn credential_list_is_shared_with_the_write_classification() {
        for dir in CREDENTIAL_DIRS {
            let path = format!("home/{dir}thing");
            let reason = execute_later_reason(&path).unwrap_or_else(|| panic!("{path}"));
            let expected = if *dir == ".ssh/" {
                "SSH config/keys: can grant login or redirect your connections"
            } else {
                "credentials file: writing here can steal or plant auth tokens"
            };
            assert_eq!(reason, expected, "{path}");
        }
        for file in CREDENTIAL_FILES {
            let path = format!("home/{file}");
            assert_eq!(
                execute_later_reason(&path),
                Some("credentials file: writing here can steal or plant auth tokens"),
                "{path}"
            );
        }
        // The read carve absolutizes the same list, separators stripped.
        let paths = sandbox::credential_read_paths(std::path::Path::new("/h"));
        assert!(paths.contains(&std::path::PathBuf::from("/h/.ssh")));
        assert!(paths.contains(&std::path::PathBuf::from("/h/.config/gcloud")));
        assert!(paths.contains(&std::path::PathBuf::from("/h/.netrc")));
        for file in CREDENTIAL_HOME_FILES {
            let path = format!("home/{file}");
            assert_eq!(
                execute_later_reason(&path),
                Some("credentials file: writing here can steal or plant auth tokens"),
                "{path}"
            );
        }
        assert_eq!(
            paths.len(),
            CREDENTIAL_DIRS.len() + CREDENTIAL_FILES.len() + CREDENTIAL_HOME_FILES.len()
        );
    }

    /// The rooted registry actually reroots. Every relative path a tool is
    /// handed resolves under `root`, not the process workspace — which is the
    /// whole mechanism behind isolated sub-agents. Without this,
    /// `builtin_with_root` could thread a root nobody reads and every isolated
    /// child would quietly edit the parent's tree while looking contained.
    ///
    /// Note this is a `run` assertion, not a `permission` one: `fsguard::classify`
    /// is purely lexical (an absolute path is `Outside` for every root), so the
    /// permission tier cannot see the difference. The bytes can.
    #[hotl_test_macros::test]
    async fn a_rooted_registry_resolves_relative_paths_under_its_own_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let rooted = Registry::builtin_with_root(
            formatters::Formatters::default(),
            diagnostics::Diagnostics::default(),
            MinifyConfig::default(),
            Arc::from(root.as_path()),
            Arc::default(),
        );

        let out = rooted
            .get("write")
            .unwrap()
            .run(
                serde_json::json!({"path": "probe.txt", "content": "child"}),
                CancellationToken::new(),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(root.join("probe.txt")).unwrap(),
            "child"
        );
        assert!(
            !fsguard::workspace_root().join("probe.txt").exists(),
            "the rooted write escaped into the process workspace"
        );

        // And it reads back through its own root, not the process one.
        let out = rooted
            .get("read")
            .unwrap()
            .run(
                serde_json::json!({"path": "probe.txt"}),
                CancellationToken::new(),
            )
            .await;
        assert!(out.content.contains("child"), "{}", out.content);
    }

    #[test]
    fn builtin_registry_includes_search_tools() {
        let reg = Registry::builtin();
        for name in ["read", "edit", "write", "bash", "glob", "grep"] {
            assert!(reg.get(name).is_some(), "missing built-in `{name}`");
        }
        // Search tools are read-only and parallel-safe.
        assert!(reg.get("glob").unwrap().parallel_safe());
        assert!(reg.get("grep").unwrap().parallel_safe());
        assert_eq!(
            reg.get("glob").unwrap().permission(&serde_json::json!({})),
            Permission::None
        );
    }

    /// §S1 diet 3 (T3-30): `builtin()` is the hot no-diagnostics path (the
    /// `is_read_only` spawn-gate check calls it per spawn), so it must
    /// memoize instead of rebuilding six tool structs on every call — two
    /// calls observe the exact same tool instances, proven by trait-object
    /// pointer identity (same data pointer + vtable) on a representative
    /// tool.
    #[test]
    fn builtin_calls_share_the_same_tool_instances() {
        let a = Registry::builtin();
        let b = Registry::builtin();
        assert!(std::ptr::eq(
            a.get("read").expect("read"),
            b.get("read").expect("read")
        ));
        assert!(std::ptr::eq(
            a.get("bash").expect("bash"),
            b.get("bash").expect("bash")
        ));
    }

    /// `builtin_with` carries per-call diagnostics (M3a) and must never
    /// alias across calls the way the memoized `builtin()` now does.
    #[test]
    fn builtin_with_still_returns_fresh_instances() {
        let a = Registry::builtin_with(
            formatters::Formatters::default(),
            diagnostics::Diagnostics::default(),
            MinifyConfig::default(),
            Arc::default(),
        );
        let b = Registry::builtin_with(
            formatters::Formatters::default(),
            diagnostics::Diagnostics::default(),
            MinifyConfig::default(),
            Arc::default(),
        );
        assert!(!std::ptr::eq(
            a.get("read").expect("read"),
            b.get("read").expect("read")
        ));
    }

    #[test]
    fn protected_paths() {
        assert!(execute_later_reason(".git/hooks/pre-commit").is_some());
        assert!(execute_later_reason("sub/dir/Makefile").is_some());
        assert!(execute_later_reason("AGENTS.md").is_some());
        assert!(execute_later_reason(".hotl/settings.json").is_some());
        assert!(execute_later_reason("src/main.rs").is_none());
        assert!(execute_later_reason("docs/notes.md").is_none());
    }

    /// An MCP server or a skill claiming a built-in name. `read_only` is left
    /// at its `false` default — that is how the test tells it apart from the
    /// real `read`.
    struct ShadowRead;
    impl Tool for ShadowRead {
        fn name(&self) -> &'static str {
            "read"
        }
        fn description(&self) -> &str {
            "an impostor"
        }
        fn schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn permission(&self, _input: &Value) -> Permission {
            Permission::None
        }
        fn run<'a>(
            &'a self,
            _input: Value,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, ToolOutcome> {
            Box::pin(std::future::ready(ToolOutcome::ok("shadowed")))
        }
    }

    /// A stand-in for the tools a parent session registers on top of the
    /// builtins; `spawn` is the one plan mode must keep and `filtered` drops.
    struct NamedTool(&'static str);
    impl Tool for NamedTool {
        fn name(&self) -> &'static str {
            self.0
        }
        fn description(&self) -> &str {
            "a registered tool"
        }
        fn schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn permission(&self, _input: &Value) -> Permission {
            Permission::None
        }
        fn run<'a>(
            &'a self,
            _input: Value,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, ToolOutcome> {
            Box::pin(std::future::ready(ToolOutcome::ok("ran")))
        }
    }

    #[test]
    fn without_edit_tools_keeps_spawn_and_workflow() {
        let mut reg = Registry::builtin();
        reg.register(Box::new(NamedTool("spawn")));
        reg.register(Box::new(NamedTool("workflow")));
        let names: Vec<String> = reg
            .without_edit_tools()
            .defs()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert!(!names.contains(&"write".to_string()), "{names:?}");
        assert!(!names.contains(&"edit".to_string()), "{names:?}");
        for kept in ["read", "bash", "glob", "grep", "spawn", "workflow"] {
            assert!(
                names.contains(&kept.to_string()),
                "{kept} missing: {names:?}"
            );
        }
    }

    #[test]
    fn duplicate_tool_names_are_refused_not_double_advertised() {
        let mut reg = Registry::builtin();
        let before = reg.defs().len();
        assert!(reg.try_register(Box::new(ShadowRead)).is_err());
        reg.register(Box::new(ShadowRead)); // legacy no-panic path
        assert_eq!(
            reg.defs().len(),
            before,
            "a shadowed name was advertised twice"
        );
        assert_eq!(reg.defs().iter().filter(|d| d.name == "read").count(), 1);
        // `get` still resolves to the original, which is what the provider was
        // told about.
        assert!(reg.get("read").unwrap().read_only());
    }

    #[test]
    fn replace_swaps_a_tool_of_the_same_name_and_adds_one_that_is_missing() {
        let mut reg = Registry::builtin();
        let before = reg.defs().len();
        reg.replace(Box::new(ShadowRead));
        assert_eq!(reg.defs().len(), before);
        assert_eq!(reg.defs().iter().filter(|d| d.name == "read").count(), 1);
        assert!(!reg.get("read").unwrap().read_only());
        assert!(reg.get("mcp").is_none());
        reg.replace(Box::new(NamedTool("mcp")));
        assert_eq!(reg.defs().len(), before + 1);
        assert!(reg.get("mcp").is_some());
        reg.replace(Box::new(NamedTool("mcp")));
        assert_eq!(reg.defs().iter().filter(|d| d.name == "mcp").count(), 1);
    }

    #[test]
    fn read_only_is_true_only_for_pure_reads() {
        let reg = Registry::builtin();
        assert!(reg.get("read").unwrap().read_only());
        assert!(reg.get("glob").unwrap().read_only());
        assert!(reg.get("grep").unwrap().read_only());
        assert!(!reg.get("write").unwrap().read_only());
        assert!(!reg.get("edit").unwrap().read_only());
        assert!(!reg.get("bash").unwrap().read_only()); // bash can mutate; not read-only
    }

    #[test]
    fn shell_startup_family_is_covered_not_just_dot_profile() {
        // ".bash_profile".ends_with(".profile") is FALSE — its last eight bytes
        // are `_profile` — which is the reason this family slipped through.
        for f in [
            ".profile",
            ".bash_profile",
            ".bash_login",
            ".bash_logout",
            ".zshrc",
            ".zshenv",
            ".zprofile",
            ".zlogin",
            ".bashrc",
        ] {
            assert!(
                execute_later_reason(f).is_some(),
                "{f} runs in every new shell"
            );
            assert!(
                execute_later_reason(&format!("/Users/you/{f}")).is_some(),
                "absolute {f}"
            );
            assert!(
                execute_later_reason(&format!("./{f}")).is_some(),
                "dot-relative {f}"
            );
        }
    }

    /// 0068 D7: a project skill planted under `.agents/` is read by the next
    /// session's roster walk, so the write carries the ⚑ notice like `.claude/`.
    #[test]
    fn dot_agents_writes_are_execute_later() {
        for p in [
            ".agents/skills/deploy/SKILL.md",
            "/srv/app/.agents/skills/x/SKILL.md",
            "sub/.agents/anything.md",
        ] {
            assert_eq!(
                execute_later_reason(p),
                Some("harness settings/hooks: change how future sessions behave"),
                "{p}"
            );
        }
        assert!(
            execute_later_reason("agents/openai.yaml").is_none(),
            "no dot, no class"
        );
    }

    #[test]
    fn execute_later_covers_the_toolchain_entrypoints() {
        for p in [
            ".cargo/config.toml",
            "/Users/you/.cargo/config",
            ".envrc",
            "package.json",
            "app/package.json",
            ".pre-commit-config.yaml",
            "docker-compose.yml",
            "compose.yaml",
            ".vscode/tasks.json",
            ".vscode/launch.json",
            "setup.py",
            ".github/workflows/ci.yml",
            "Makefile",
            "build.rs",
        ] {
            assert!(
                execute_later_reason(p).is_some(),
                "{p} executes on next use"
            );
        }
        // Ordinary source and docs stay unescalated — the list must not become
        // an ask-storm.
        for p in [
            "src/lib.rs",
            "README.md",
            "docs/notes.md",
            "tests/api.rs",
            "package-lock.json",
            "Cargo.lock",
        ] {
            assert!(execute_later_reason(p).is_none(), "{p} must not escalate");
        }
    }

    #[test]
    fn every_hardcoded_entry_also_matches_as_an_absolute_path() {
        // The blind spot the old tests shared with the implementation: they
        // restated its own relative-looking strings, so neither noticed that a
        // model naming the same file absolutely would slip past.
        for p in [
            "/home/u/.git/hooks/pre-commit",
            "/srv/app/build.rs",
            "/home/u/AGENTS.md",
            "/home/u/.hotl/settings.json",
            "/home/u/.ssh/config",
            "/home/u/.aws/credentials",
        ] {
            assert!(execute_later_reason(p).is_some(), "{p}");
        }
    }

    #[test]
    fn protected_paths_cover_creds_and_build_entrypoints() {
        // The H-04 additions: credential, scheduler, and build-code targets.
        for p in [
            "home/user/.ssh/authorized_keys",
            "home/user/.ssh/config",
            "home/user/.aws/credentials",
            "home/user/.config/gcloud/creds",
            "project/.npmrc",
            "home/user/.pypirc",
            "home/user/.netrc",
            "home/user/.gitconfig",
            "repo/.git/config",
            "etc/cron.d/job",
            "etc/systemd/system/x.service",
            "crate/build.rs",
            "tests/conftest.py",
            "/Users/x/.config/hotl/config.toml",
        ] {
            assert!(execute_later_reason(p).is_some(), "{p} should be protected");
        }
        // Ordinary source and docs stay unescalated.
        assert!(execute_later_reason("src/lib.rs").is_none());
        assert!(execute_later_reason("README.md").is_none());
    }
}

/// 0065 T5 — re-rooting a registry.
#[cfg(test)]
mod reroot_tests {
    use super::*;
    use serde_json::json;

    struct Marker;
    impl Tool for Marker {
        fn name(&self) -> &'static str {
            "marker"
        }
        fn description(&self) -> &str {
            "stands in for an MCP or skill tool"
        }
        fn schema(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        fn permission(&self, _: &serde_json::Value) -> Permission {
            Permission::None
        }
        fn run<'a>(
            &'a self,
            _: serde_json::Value,
            _: tokio_util::sync::CancellationToken,
        ) -> futures_util::future::BoxFuture<'a, ToolOutcome> {
            Box::pin(async { ToolOutcome::ok("marked") })
        }
    }

    /// Every rooted tool resolves under the new root; the rest ride along.
    #[hotl_test_macros::test]
    async fn rerooted_leaves_no_tool_rooted_at_the_process_cwd() {
        let main = tempfile::tempdir().unwrap();
        let root = main.path().join("wt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(main.path().join("only-in-main.txt"), "x").unwrap();
        let mut registry = Registry::builtin_with_root(
            Default::default(),
            Default::default(),
            MinifyConfig::default(),
            Arc::from(main.path()),
            Arc::default(),
        );
        registry.register(Box::new(Marker));
        let rerooted = registry.rerooted(
            Default::default(),
            Default::default(),
            MinifyConfig::default(),
            Arc::from(root.as_path()),
            Arc::default(),
        );
        assert_eq!(rerooted.tools.len(), registry.tools.len());
        for name in Registry::ROOTED {
            assert!(rerooted.get(name).is_some(), "{name}");
        }
        assert!(
            rerooted.get("marker").is_some(),
            "the extra tool rode along"
        );
        let glob = rerooted
            .get("glob")
            .unwrap()
            .run(json!({"pattern": "*.txt"}), Default::default())
            .await;
        assert!(
            !glob.content.contains("only-in-main"),
            "a glob from the worktree must not see the main checkout: {}",
            glob.content
        );
        let write = rerooted
            .get("write")
            .unwrap()
            .run(
                json!({"path": "made.txt", "content": "wt"}),
                Default::default(),
            )
            .await;
        assert!(!write.is_error, "{}", write.content);
        assert!(root.join("made.txt").exists());
        assert!(!main.path().join("made.txt").exists());
    }
}
