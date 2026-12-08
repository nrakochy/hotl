//! The four M0 built-ins. Failure messages are prompts (they instruct the
//! model); truncation carries continuation hints.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

#[cfg(unix)]
use crate::capture::signal_name;
use crate::formatters::Formatted;
use crate::rules::Rules;
use crate::sandbox::{self, SandboxStatus};
use crate::{execute_later_reason, fsguard, Permission, ProtectedClass, Tool, ToolOutcome};
use futures_util::future::BoxFuture;
use hotl_platform::{KnownPaths as _, ProcessControl as _, TreeReaper as _};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub(crate) const READ_MAX_BYTES: usize = 200 * 1024;
const READ_MAX_LINES: usize = 2000;
/// The most one "line" may ever occupy. A minified bundle is one line.
const READ_MAX_LINE: usize = 8 * 1024;
const READ_LINE_SCAN_MAX: usize = 1024 * 1024;
pub(crate) const READ_BINARY_SNIFF: usize = 8 * 1024;
const BASH_DEFAULT_TIMEOUT_MS: u64 = 120_000;
const BASH_MIN_TIMEOUT_MS: u64 = 100;
const BASH_MAX_TIMEOUT_MS: u64 = 600_000;
pub(crate) const BASH_MAX_OUTPUT: usize = 50 * 1024;
#[cfg(all(test, unix))]
pub(crate) const BASH_OUTPUT_SLACK: usize = 1024;

/// Errors double as results: `Err(ToolOutcome)` is the errors-as-prompts
/// channel, letting tool bodies use `?`.
pub(crate) type ToolResult = Result<ToolOutcome, ToolOutcome>;

#[derive(Debug)]
pub(crate) struct Edited {
    pub head: ToolOutcome,
    pub result_lines: String,
}

pub(crate) type EditResult = Result<Edited, ToolOutcome>;

fn done(result: ToolResult) -> ToolOutcome {
    result.unwrap_or_else(|e| e)
}

/// The root a file tool resolves paths against when nobody rooted it
/// explicitly: the process workspace. A child session running in a git
/// worktree gets its own root instead (`Registry::builtin_with_root`).
pub(crate) fn default_root() -> Arc<Path> {
    Arc::from(fsguard::workspace_root())
}

pub(crate) fn sandbox_status() -> &'static SandboxStatus {
    static CONTAINER: SandboxStatus = SandboxStatus::ContainerSandbox;
    if sandbox::container_sandbox() {
        return &CONTAINER;
    }
    static STATUS: OnceLock<SandboxStatus> = OnceLock::new();
    STATUS.get_or_init(sandbox::probe)
}

pub(crate) fn str_arg<'v>(input: &'v Value, key: &str) -> Result<&'v str, ToolOutcome> {
    input.get(key).and_then(Value::as_str).ok_or_else(|| {
        ToolOutcome::err(format!(
            "Missing required string argument `{key}`. Re-send the call with `{key}` set."
        ))
    })
}

/// Resolve a search tool's `path` argument into a walk root.
///
/// INVARIANT: containment is decided on the fd, not the name. The lexical
/// `classify` only picks the error message; `resolve_beneath` is the boundary
/// and refuses a search root reached through a symlink. Enforced by
/// `glob_refuses_a_symlinked_search_root` and
/// `grep_refuses_a_symlinked_path_argument`.
fn guarded_search_root(
    tool: &str,
    root: &std::path::Path,
    given: &str,
    dir_only: bool,
) -> Result<(std::path::PathBuf, std::path::PathBuf), ToolOutcome> {
    let rel = match fsguard::classify(root, given) {
        fsguard::Placement::Inside(rel) => rel,
        fsguard::Placement::Outside(_) => {
            return Err(ToolOutcome::err(format!(
                "`{given}` is outside the working directory. `{tool}` only searches the current \
                 project; use `read` with an absolute path (it will ask) for anything else."
            )))
        }
    };
    // `glob` walks its root, so the root has to be a directory; `grep` is
    // happy with a single file.
    if dir_only {
        fsguard::open_dir_beneath(root, &rel).map_err(|e| match e {
            fsguard::GuardError::Io(ref io) if io.kind() == std::io::ErrorKind::NotADirectory => {
                ToolOutcome::err(format!(
                    "`{given}` is not a directory. `{tool}` lists files *under* a directory — \
                     pass the containing directory, or use `grep` to search one file."
                ))
            }
            other => ToolOutcome::err(other.prompt(tool, given)),
        })?;
    }
    let resolved = fsguard::resolve_beneath(root, &rel)
        .map_err(|e| ToolOutcome::err(e.prompt(tool, given)))?;
    Ok((rel, resolved))
}

fn deny_covers(rules: &Rules, tools: &[&str], root: &Path, rel: &Path) -> bool {
    let shown = rel.to_string_lossy().replace('\\', "/");
    let abs = root.join(rel);
    let abs = abs.to_string_lossy();
    tools
        .iter()
        .any(|tool| rules.path_denied(tool, &shown) || rules.path_denied(tool, &abs))
}

const DENY_NOTE: &str = "(a deny rule covers part of this search; files it covers are never shown)";

fn deny_reaches(rules: &Rules, tools: &[&str], root: &Path, rel: &Path, dir: bool) -> bool {
    deny_covers(rules, tools, root, rel)
        || (dir && {
            let abs = root.join(rel);
            let abs = abs.to_string_lossy();
            tools
                .iter()
                .any(|tool| rules.path_deny_reaches_under(tool, &abs))
        })
}

fn with_deny_note(mut outcome: ToolOutcome, note: bool) -> ToolOutcome {
    if note && !outcome.is_error {
        if !outcome.content.ends_with('\n') {
            outcome.content.push('\n');
        }
        outcome.content.push_str(DENY_NOTE);
    }
    outcome
}

/// The extra write roots granted to `tool` by `[sandbox].file_tools` —
/// empty unless the owner opted the mutating file tools into the
/// `[sandbox].writable` set (`file_tools = "writable"`).
pub(crate) fn granted_extras() -> GrantedExtras {
    granted_extras_for(
        sandbox::file_tools_mode(),
        sandbox::extra_writable(),
        sandbox::extra_writable_files(),
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GrantedExtras {
    pub dirs: &'static [std::path::PathBuf],
    pub files: &'static [std::path::PathBuf],
}

fn granted_extras_for(
    mode: sandbox::FileToolsMode,
    dirs: &'static [std::path::PathBuf],
    files: &'static [std::path::PathBuf],
) -> GrantedExtras {
    match mode {
        sandbox::FileToolsMode::Writable => GrantedExtras { dirs, files },
        sandbox::FileToolsMode::Workspace => GrantedExtras::default(),
    }
}

/// Tier A of the read-carve (plan 0022): hotl's own config and data dirs.
/// The kernel carve confines *child processes*; the hotl process itself is
/// not sandboxed, so the in-process file tools have to enforce this boundary
/// themselves or `read <data_dir>/hotl/run/<id>.token` walks straight past
/// it — and the token drives the session socket, which is the permission
/// gate. `AskProtected` was not enough: a human can approve, and under an
/// injected prompt they might.
///
/// Classified on the *resolved* target as well as the literal path, so a
/// symlink cannot launder it — the same rule
/// `file_permission_classifies_the_resolved_target` pins for the write side.
/// A path that does not exist is normalized lexically against the working
/// directory rather than skipped: a `write` creates its target.
pub(crate) fn hotl_own_dir_reason(path: &str) -> Option<String> {
    own_dir_reason_in(path, &sandbox::read_deny().always)
}

fn own_dir_reason_in(path: &str, always: &[std::path::PathBuf]) -> Option<String> {
    if always.is_empty() {
        return None;
    }
    let absolute = absolute_lexical(std::path::Path::new(path));
    let candidates = [fsguard::resolve_as_far_as_it_exists(&absolute), absolute];
    let hit = always
        .iter()
        .find(|dir| candidates.iter().any(|c| c.starts_with(dir)))?;
    Some(own_dir_refusal(path, hit))
}

fn own_dir_refusal(path: &str, hit: &std::path::Path) -> String {
    format!(
        "`{path}` is inside hotl's own {} — allow-rules, hooks, and the \
         session token live there, and the token drives the session socket \
         that *is* the permission gate. This is refused outright, in every \
         mode; there is no approval that unlocks it. Ask the user directly \
         for anything you need from it.",
        hit.display()
    )
}

fn absolute_lexical(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_absolute() {
        lexical_normalize(path)
    } else {
        lexical_normalize(
            &std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."))
                .join(path),
        )
    }
}

/// `..`/`.` collapsed without touching the filesystem.
pub(crate) fn lexical_normalize(p: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for part in p.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Where a mutating file tool's path lands, for both the permission pick and
/// the run-time door — one classification, so the two can never disagree.
pub(crate) enum WriteTarget {
    /// Workspace-relative: the fd descent from the workspace root.
    Workspace(std::path::PathBuf),
    /// Under a granted `[sandbox].writable` root: the same fd descent,
    /// anchored at that root.
    Extra(std::path::PathBuf, std::path::PathBuf),
    ExtraFile(std::path::PathBuf),
    /// Outside every boundary: the human approved this literal path in the
    /// protected ask, so it is opened plainly — following links is what they
    /// agreed to.
    OutsideApproved,
}

impl WriteTarget {
    fn before(
        &self,
        root: &std::path::Path,
        path: &str,
        deny: &sandbox::ReadDeny,
    ) -> crate::Before {
        match self {
            WriteTarget::Workspace(rel) => before_beneath(root, rel, deny),
            WriteTarget::Extra(eroot, rel) => before_beneath(eroot, rel, deny),
            WriteTarget::ExtraFile(file) => {
                let (parent, leaf) = parent_and_leaf(file);
                before_beneath(parent, leaf, deny)
            }
            WriteTarget::OutsideApproved => before_plain(std::path::Path::new(path), deny),
        }
    }

    pub(crate) fn open(
        &self,
        root: &std::path::Path,
        path: &str,
    ) -> Result<std::fs::File, ToolOutcome> {
        self.open_with(root, path, &sandbox::read_deny().always)
    }

    fn open_with(
        &self,
        root: &std::path::Path,
        path: &str,
        always: &[std::path::PathBuf],
    ) -> Result<std::fs::File, ToolOutcome> {
        let beneath = |root: &std::path::Path, rel: &std::path::Path| {
            fsguard::open_beneath(root, rel).map_err(|e| ToolOutcome::err(e.prompt("edit", path)))
        };
        let file = match self {
            WriteTarget::Workspace(rel) => beneath(root, rel),
            WriteTarget::Extra(eroot, rel) => beneath(eroot, rel),
            WriteTarget::ExtraFile(file) => {
                let (parent, leaf) = parent_and_leaf(file);
                beneath(parent, leaf)
            }
            WriteTarget::OutsideApproved => {
                std::fs::File::open(path).map_err(|e| not_read(path, e))
            }
        }?;
        match opened_file_own_dir_reason(&file, root, path, always, OWN_FOLDER_WALK_CAP) {
            Some(why) => Err(ToolOutcome::err(why)),
            None => Ok(file),
        }
    }

    pub(crate) fn read_text(
        &self,
        root: &std::path::Path,
        path: &str,
    ) -> Result<String, ToolOutcome> {
        use std::io::Read;
        let mut f = self.open(root, path)?;
        let mut s = String::new();
        f.read_to_string(&mut s).map_err(|e| not_read(path, e))?;
        Ok(s)
    }

    pub(crate) fn replace(
        &self,
        root: &std::path::Path,
        path: &str,
        bytes: &[u8],
    ) -> Result<(), ToolOutcome> {
        self.put(root, path, bytes, "edit", false)
    }

    fn write(&self, root: &std::path::Path, path: &str, bytes: &[u8]) -> Result<(), ToolOutcome> {
        self.put(root, path, bytes, "write", true)
    }

    fn put(
        &self,
        root: &std::path::Path,
        path: &str,
        bytes: &[u8],
        tool: &str,
        mkparents: bool,
    ) -> Result<(), ToolOutcome> {
        let (base, rel) = match self {
            WriteTarget::Workspace(rel) => (root, rel),
            WriteTarget::Extra(eroot, rel) => (eroot.as_path(), rel),
            WriteTarget::ExtraFile(file) => {
                return fsguard::overwrite_in_place(file, bytes)
                    .map_err(|e| ToolOutcome::err(e.prompt(tool, path)))
            }
            WriteTarget::OutsideApproved => return write_in_place(path, bytes, mkparents),
        };
        fsguard::replace_beneath(base, rel, bytes, mkparents)
            .map_err(|e| ToolOutcome::err(e.prompt(tool, path)))
    }
}

fn parent_and_leaf(file: &std::path::Path) -> (&std::path::Path, &std::path::Path) {
    match (file.parent(), file.file_name()) {
        (Some(parent), Some(leaf)) => (parent, std::path::Path::new(leaf)),
        _ => (file, std::path::Path::new(".")),
    }
}

pub(crate) fn not_read(path: &str, e: std::io::Error) -> ToolOutcome {
    if e.kind() == std::io::ErrorKind::InvalidData {
        return ToolOutcome::err(format!(
            "`{path}` is not valid UTF-8 text, so `edit` cannot change it (`read` shows it \
             with replacement characters, which never match). Change it with `bash` instead."
        ));
    }
    ToolOutcome::err(format!(
        "Could not read `{path}`: {e}. Read the file first to confirm the path."
    ))
}

fn write_in_place(path: &str, bytes: &[u8], mkparents: bool) -> Result<(), ToolOutcome> {
    use std::io::Write;
    if mkparents {
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ToolOutcome::err(format!(
                        "Could not create parent directories for `{path}`: {e}."
                    ))
                })?;
            }
        }
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .map_err(|e| ToolOutcome::err(format!("Could not write `{path}`: {e}.")))
}

pub(crate) fn write_target(
    root: &std::path::Path,
    extras: GrantedExtras,
    path: &str,
) -> WriteTarget {
    match fsguard::classify(root, path) {
        // An absolute path under BOTH the root and a nested extra resolves as
        // Workspace (root wins) — correct, the workspace descent is the
        // tighter door. Extras are only consulted for paths the root misses.
        fsguard::Placement::Inside(rel) => WriteTarget::Workspace(rel),
        fsguard::Placement::Outside(_) => {
            if let Some((eroot, rel)) = fsguard::extra_root_for(path, extras.dirs) {
                WriteTarget::Extra(eroot, rel)
            } else if let Some(file) = fsguard::extra_file_for(path, extras.files) {
                WriteTarget::ExtraFile(file)
            } else {
                WriteTarget::OutsideApproved
            }
        }
    }
}

/// Permission for a mutating file tool: protected paths escalate (asking
/// under ask/dontask/plan, flagged-not-blocking under bypass — the per-mode
/// floor lives in `Rules::evaluate`).
///
/// INVARIANT: the execute-later classification runs on the *resolved* target
/// as well as the literal path, so an innocent-looking name that is a symlink
/// to `~/.zshrc` still gets the escalated ask — a symlink cannot launder a
/// protected write into an ordinary one. Enforced by
/// `file_permission_classifies_the_resolved_target`. That escalation is
/// checked before the extra-root grant, so a granted directory never
/// downgrades a protected filename — enforced by
/// `file_permission_downgrades_extra_paths_only_when_granted`.
fn file_permission(root: &Path, verb: &str, input: &Value) -> Permission {
    file_permission_with(root, verb, input, granted_extras())
}

fn file_permission_with(
    root: &Path,
    verb: &str,
    input: &Value,
    extras: GrantedExtras,
) -> Permission {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("?");
    let summary = format!("{verb} {path}");
    // Tier A never reaches a y/n: the run-time door refuses regardless, and
    // the ask exists only so the human sees what was attempted.
    if let Some(why) = hotl_own_dir_reason(path) {
        return Permission::AskProtected {
            summary,
            why,
            class: ProtectedClass::HotlOwn,
        };
    }
    let resolved = dunce::canonicalize(path).ok();
    let target = write_target(root, extras, path);
    // The write lands on the fsguard-*normalized* path (`Path::components()`
    // has collapsed `//`, `./`, `..`), so classify the protected floor on that
    // same normalized rel — not only the raw model string. Without this,
    // `.github//workflows/x.yml` misses `contains(".github/workflows/")` on the
    // raw string yet still writes into the real protected dir (Vuln 3).
    let normalized_reason = match &target {
        WriteTarget::Workspace(rel) | WriteTarget::Extra(_, rel) => {
            execute_later_reason(&rel.to_string_lossy())
        }
        WriteTarget::ExtraFile(file) => execute_later_reason(&file.to_string_lossy()),
        WriteTarget::OutsideApproved => None,
    };
    let reason = execute_later_reason(path)
        .or_else(|| {
            resolved
                .as_deref()
                .and_then(|r| execute_later_reason(&r.to_string_lossy()))
        })
        .or(normalized_reason);
    match (reason, target) {
        // Outside the boundary outranks the execute-later name (D2): the
        // outside-root disposition is the stricter one under bypass (refuse
        // vs allow-with-notice), so a protected filename must not launder an
        // outside write into the milder class. The why still names the
        // protected reason when there is one.
        (reason, WriteTarget::OutsideApproved) => Permission::AskProtected {
            summary,
            why: match reason {
                Some(why) => format!("outside the working directory, and a protected path — {why}"),
                None => "outside the working directory: not covered by this tool's workspace \
                         boundary"
                    .into(),
            },
            class: ProtectedClass::OutsideWrite,
        },
        (
            Some(why),
            WriteTarget::Workspace(_) | WriteTarget::Extra(..) | WriteTarget::ExtraFile(_),
        ) => Permission::AskProtected {
            summary,
            why: why.into(),
            class: ProtectedClass::ExecuteLater,
        },
        (None, WriteTarget::Workspace(_) | WriteTarget::Extra(..) | WriteTarget::ExtraFile(_)) => {
            Permission::Ask { summary }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineNumbers {
    #[default]
    Padded,
    Compact,
    Off,
}

pub(crate) fn numbered(format: LineNumbers, n: usize, text: &str) -> String {
    match format {
        LineNumbers::Padded => format!("{n:>6}\t{text}"),
        LineNumbers::Compact => format!("{n}\t{text}"),
        LineNumbers::Off => text.to_string(),
    }
}

macro_rules! read_description {
    () => {
        "Read a text file. Paths are relative to the working directory; a path outside it (or one \
         that leaves it through a symlink) is allowed but requires explicit approval. Returns at \
         most 2000 lines / 200KB per call, and any single line over 8KB is clipped; use \
         `offset`/`limit` to continue a truncated read."
    };
}

const READ_DESCRIPTION_NUMBERED: &str = concat!(
    read_description!(),
    " Each line is prefixed with its line number and a tab; do not include that prefix in \
     `old_string`."
);

pub struct ReadTool {
    pub minify: crate::MinifyConfig,
    /// The directory every relative path in this tool's calls descends from.
    /// The process workspace for the parent session; a git worktree for an
    /// isolated child (`Registry::builtin_with_root`).
    pub root: Arc<Path>,
}

impl Default for ReadTool {
    fn default() -> Self {
        Self {
            minify: crate::MinifyConfig::default(),
            root: default_root(),
        }
    }
}

impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        "read"
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        match self.minify.line_numbers {
            LineNumbers::Off => read_description!(),
            LineNumbers::Padded | LineNumbers::Compact => READ_DESCRIPTION_NUMBERED,
        }
    }
    fn schema(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the working directory. An absolute path outside the working directory is permitted but prompts for approval."},
                "offset": {"type": "integer", "description": "1-indexed line to start from (for continuing truncated reads)"},
                "limit": {"type": "integer", "description": "Maximum lines to return (default 2000)"}
            },
            "required": ["path"]
        });
        // Never advertise an arg the build cannot honor (Decision D1).
        if crate::minified::available() && self.minify.enable {
            schema["properties"]["minified"] = json!({
                "type": "boolean",
                "description": "Serve source code with formatting whitespace removed (one long line for most languages, no line numbers). Whole-file only: `offset`/`limit` do not apply, so use it only when you need the whole file. Supported: .rs, .go, .py, .js/.mjs/.cjs/.jsx, .ts/.mts/.cts, .tsx; anything else falls back to the plain view with a note. Text copied from this view matches `edit` with minified:true, not a plain edit."
            });
        }
        schema
    }
    /// INVARIANT: a read that stays inside the workspace — absolute or
    /// relative; an in-root absolute path re-anchors (0036) — runs
    /// unprompted; a read that leaves it is `AskProtected(OutsideRead)`, so
    /// the boundary is visible in every mode: an ask under ask/dontask/plan,
    /// an allow-with-⚑-notice under bypass (`Rules::evaluate`'s protected
    /// floor). Enforced by `read_outside_the_workspace_is_protected_not_free`.
    fn permission(&self, input: &Value) -> Permission {
        let path = input.get("path").and_then(Value::as_str).unwrap_or("?");
        // Tier A (plan 0022) outranks the workspace check: a symlink *inside*
        // the tree pointing at the run dir would otherwise be `None`.
        if let Some(why) = hotl_own_dir_reason(path) {
            return Permission::AskProtected {
                summary: read_summary(input),
                why,
                class: ProtectedClass::HotlOwn,
            };
        }
        match fsguard::classify(&self.root, path) {
            fsguard::Placement::Inside(_) => Permission::None,
            fsguard::Placement::Outside(_) => Permission::AskProtected {
                summary: read_summary(input),
                class: ProtectedClass::OutsideRead,
                // Show the human where it really lands, links resolved.
                why: format!(
                    "outside the working directory{}: the workspace boundary does not cover it",
                    match dunce::canonicalize(path) {
                        Ok(real) if real != std::path::Path::new(path) =>
                            format!(" (resolves to {})", real.display()),
                        _ => String::new(),
                    }
                ),
            },
        }
    }
    /// Unprompted (in-workspace) reads have no permission summary; this is
    /// what names their card, so a fan-out of paged reads doesn't render as
    /// N identical rows (0037 D4). Path elided for display only (0039 D6):
    /// asks keep the verbatim `read_summary`.
    fn display_summary(&self, input: &Value) -> Option<String> {
        Some(read_display(input))
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let root = &*self.root;
            done(if wants_minified(&input) {
                crate::minified::read_minified_in(root, &input, &self.minify, &cancel).await
            } else {
                read_in(root, &input, self.minify.line_numbers, &cancel).await
            })
        })
    }
}

/// `read {path}` for a whole-file read — byte-identical to the pre-0037
/// spelling, so unpaged cards and asks don't churn — plus what distinguishes
/// a paged call: ` · from line {offset}` and ` · {limit} lines` when set.
/// Six pages of one file must not render as six identical cards (D4).
fn read_summary(input: &Value) -> String {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("?");
    read_summary_of(input, path.to_string())
}

/// The shared spelling behind the verbatim (asks) and elided (display) forms.
fn read_summary_of(input: &Value, path: String) -> String {
    let mut summary = format!("read {path}");
    if let Some(offset) = input.get("offset").and_then(Value::as_u64) {
        summary.push_str(&format!(" · from line {offset}"));
    }
    if let Some(limit) = input.get("limit").and_then(Value::as_u64) {
        summary.push_str(&format!(" · {limit} lines"));
    }
    summary
}

/// MAX_SUMMARY_CHARS (120) − "read " − worst-case ` · from line NNNNN · NNN
/// lines`, so the page details survive sanitize's tail-truncation.
const PATH_DISPLAY_BUDGET: usize = 80;

/// `read_summary` with the path middle-elided (0039 D6). Display only: a
/// human approving a boundary crossing must see every byte, so `permission`
/// never routes through here.
fn read_display(input: &Value) -> String {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("?");
    read_summary_of(input, elide_path(path, PATH_DISPLAY_BUDGET))
}

/// Middle-elide a path to `budget` chars: `~` for the home prefix, then the
/// leading components + `…` + the longest tail that fits, degrading to
/// `…/{filename}` and finally a char-elided filename (the `web.rs` `elide`
/// precedent, path-shaped).
fn elide_path(path: &str, budget: usize) -> String {
    let sep = std::path::MAIN_SEPARATOR;
    // `~` first — shorter *and* more readable. KNOWN_PATHS.home is the
    // profile dir on Windows, so the abbreviation is correct there too.
    let display = hotl_platform::KNOWN_PATHS
        .home()
        .and_then(|home| {
            std::path::Path::new(path)
                .strip_prefix(home)
                .ok()
                .map(|rest| format!("~{sep}{}", rest.display()))
        })
        .unwrap_or_else(|| path.to_string());
    if display.chars().count() <= budget {
        return display;
    }
    let parts: Vec<&str> = display.split(sep).collect();
    // An absolute path splits to a leading empty component; keep it so the
    // head still renders with its root separator.
    let head_n = if parts.first().is_some_and(|p| p.is_empty()) {
        3
    } else {
        2
    };
    let sep = sep.to_string();
    if parts.len() > head_n + 1 {
        let head = parts[..head_n].join(&sep);
        for keep in (1..parts.len() - head_n).rev() {
            let tail = parts[parts.len() - keep..].join(&sep);
            let cand = format!("{head}{sep}…{sep}{tail}");
            if cand.chars().count() <= budget {
                return cand;
            }
        }
    }
    let filename = parts.last().copied().unwrap_or(&display);
    let cand = format!("…{sep}{filename}");
    if cand.chars().count() <= budget {
        return cand;
    }
    let chars: Vec<char> = filename.chars().collect();
    let keep = budget.saturating_sub(1).max(2).min(chars.len());
    let front = keep / 2;
    let back = keep - front;
    let mut out: String = chars[..front].iter().collect();
    out.push('…');
    out.extend(chars[chars.len() - back..].iter());
    out
}

/// The `minified` arg. Absent or false means the plain path runs completely
/// unchanged — the whole point of extending `read` rather than adding a tool.
fn wants_minified(input: &Value) -> bool {
    input
        .get("minified")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `root`-parameterized so tests drive it against a tempdir without touching
/// the process-global cwd (the same reason `glob_walk`/`grep_search` were
/// split out).
///
/// INVARIANT: permission-time classification and run-time resolution must
/// agree, or the call is refused. A path `classify` called `Inside` that turns
/// out to escape through a symlink is refused with a prompt — never silently
/// opened, and never silently upgraded to the protected ask it should have
/// had. That is what makes the fd check safe to do *after* the ask, with no
/// shared state between the two. Enforced by
/// `read_refuses_a_symlink_out_of_the_workspace_and_says_how_to_proceed`.
pub(crate) async fn read_in(
    root: &std::path::Path,
    input: &Value,
    format: LineNumbers,
    cancel: &CancellationToken,
) -> ToolResult {
    read_in_with(root, input, format, cancel, DISK_WAIT).await
}

async fn read_in_with(
    root: &std::path::Path,
    input: &Value,
    format: LineNumbers,
    cancel: &CancellationToken,
    wait: std::time::Duration,
) -> ToolResult {
    let path = str_arg(input, "path")?.to_string();
    let root = root.to_path_buf();
    let input = input.clone();
    let job_path = path.clone();
    let job_cancel = cancel.clone();
    disk_job("read", &path, cancel, wait, move || {
        let file = open_for_read(&root, &job_path)?;
        read_stream(file, &job_path, &input, format, &job_cancel)
    })
    .await
}

pub(crate) const DISK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) async fn disk_job<T: Send + 'static>(
    verb: &str,
    path: &str,
    cancel: &CancellationToken,
    wait: std::time::Duration,
    job: impl FnOnce() -> Result<T, ToolOutcome> + Send + 'static,
) -> Result<T, ToolOutcome> {
    let handle = tokio::task::spawn_blocking(job);
    tokio::select! {
        joined = handle => joined.unwrap_or_else(|e| {
            Err(ToolOutcome::err(format!("Could not {verb} `{path}`: {e}.")))
        }),
        () = cancel.cancelled() => Err(ToolOutcome::err(match verb {
            "read" => "Read cancelled by the user.".to_string(),
            _ => format!(
                "Cancelled by the user. The disk had not answered yet, so `{path}` may still \
                 change when it does; read it before trying again."
            ),
        })),
        () = tokio::time::sleep(wait) => Err(ToolOutcome::err(format!(
            "Could not {verb} `{path}`: the disk did not answer in {} s.",
            wait.as_secs()
        ))),
    }
}

/// The read door, shared by the plain and minified modes so the two can never
/// disagree about containment.
pub(crate) fn open_for_read(
    root: &std::path::Path,
    path: &str,
) -> Result<std::fs::File, ToolOutcome> {
    open_for_read_with(root, path, &sandbox::read_deny().always, open_by_placement)
}

fn open_for_read_with(
    root: &std::path::Path,
    path: &str,
    always: &[std::path::PathBuf],
    open: impl FnOnce(&std::path::Path, &str) -> Result<std::fs::File, ToolOutcome>,
) -> Result<std::fs::File, ToolOutcome> {
    // The run-time door, so the refusal holds even if a permission-layer path
    // is ever missed — the same belt-and-braces `Placement::Outside` gets.
    if let Some(why) = own_dir_reason_in(path, always) {
        return Err(ToolOutcome::err(why));
    }
    let file = open(root, path)?;
    match opened_file_own_dir_reason(&file, root, path, always, OWN_FOLDER_WALK_CAP) {
        Some(why) => Err(ToolOutcome::err(why)),
        None => Ok(file),
    }
}

const OWN_FOLDER_WALK_CAP: usize = 50_000;

fn opened_file_own_dir_reason(
    file: &std::fs::File,
    root: &std::path::Path,
    path: &str,
    always: &[std::path::PathBuf],
    cap: usize,
) -> Option<String> {
    use hotl_platform::openat;
    if always.is_empty() {
        return None;
    }
    let named = root.join(path);
    let real = match openat::real_path_of(file, &named) {
        Ok(real) => real,
        Err(e) => {
            return Some(format!(
                "Could not check which file `{path}` opened ({e}), so it is refused. \
                 Try again; if it keeps failing, ask the user directly for what you need."
            ))
        }
    };
    let reals = [dunce::simplified(&real).to_path_buf(), real.clone()];
    for dir in always {
        let dirs = [dir.clone(), fsguard::resolve_as_far_as_it_exists(dir)];
        if reals.iter().any(|r| dirs.iter().any(|d| r.starts_with(d))) {
            return Some(own_dir_refusal(path, dir));
        }
    }
    let one_name = file.metadata().map(|m| !m.is_file()).unwrap_or(false)
        || openat::link_count(file).map(|n| n <= 1).unwrap_or(false);
    if one_name {
        return None;
    }
    let Ok(id) = openat::identity_of(file) else {
        return Some(format!(
            "Could not check which file `{path}` opened, so it is refused. \
             Ask the user directly for what you need."
        ));
    };
    let mut seen = 0usize;
    for dir in always {
        match has_other_name(dir, id, &mut seen, cap) {
            OtherName::Found => return Some(own_dir_refusal(path, dir)),
            OtherName::NotFound => {}
            OtherName::TooMany => {
                return Some(format!(
                    "`{path}` has more than one name on disk, and hotl's own folders hold \
                     more than {cap} entries, so hotl could not check that none of those \
                     names is inside them. It is refused. Ask the user directly for \
                     anything you need from it."
                ))
            }
            OtherName::Unreadable(at, e) => {
                return Some(format!(
                    "`{path}` has more than one name on disk, and hotl could not read {} \
                     ({e}) to check that none of those names is inside its own folders. \
                     It is refused. Ask the user directly for anything you need from it.",
                    at.display()
                ))
            }
        }
    }
    None
}

#[derive(Debug)]
enum OtherName {
    Found,
    NotFound,
    TooMany,
    Unreadable(std::path::PathBuf, std::io::Error),
}

fn has_other_name(
    dir: &std::path::Path,
    id: hotl_platform::openat::NodeId,
    seen: &mut usize,
    cap: usize,
) -> OtherName {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let entries = match std::fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(e) if gone(&e) => continue,
            Err(e) => return OtherName::Unreadable(next, e),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if gone(&e) => continue,
                Err(e) => return OtherName::Unreadable(next, e),
            };
            *seen += 1;
            if *seen > cap {
                return OtherName::TooMany;
            }
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if gone(&e) => continue,
                Err(e) => return OtherName::Unreadable(entry.path(), e),
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                match hotl_platform::openat::identity_at(&entry.path()) {
                    Ok(other) if other == id => return OtherName::Found,
                    Ok(_) => {}
                    Err(e) if gone(&e) => {}
                    Err(e) => return OtherName::Unreadable(entry.path(), e),
                }
            }
        }
    }
    OtherName::NotFound
}

fn open_by_placement(root: &std::path::Path, path: &str) -> Result<std::fs::File, ToolOutcome> {
    match fsguard::classify(root, path) {
        // Inside: the fd descent is the boundary.
        fsguard::Placement::Inside(rel) => {
            fsguard::open_beneath(root, &rel).map_err(|e| ToolOutcome::err(e.prompt("read", path)))
        }
        // Outside: approved either by a human on the protected ask, or — in
        // bypass mode — by the gate itself via `AutoFlagged` (allow + ⚑
        // notice). Either way the approval names *this path*, so open it
        // plainly — following links is what was agreed to.
        fsguard::Placement::Outside(_) => {
            let could_not = |e: std::io::Error| {
                ToolOutcome::err(format!(
                    "Could not read `{path}`: {e}. Check the path (use `glob`) and try again."
                ))
            };
            refuse_unless_regular(path, &std::fs::metadata(path).map_err(could_not)?)?;
            let file = std::fs::File::open(path).map_err(could_not)?;
            refuse_unless_regular(path, &file.metadata().map_err(could_not)?)?;
            Ok(file)
        }
    }
}

fn refuse_unless_regular(path: &str, meta: &std::fs::Metadata) -> Result<(), ToolOutcome> {
    if meta.is_dir() {
        return Err(ToolOutcome::err(format!(
            "`{path}` is a directory. Use `glob` to list it."
        )));
    }
    if !meta.is_file() {
        return Err(ToolOutcome::err(format!(
            "`{path}` is not a regular file (a device, pipe or socket), so `read` will not open it."
        )));
    }
    Ok(())
}

/// The output window: which lines were kept, and where the next call resumes.
struct ReadWindow {
    out: String,
    format: LineNumbers,
    offset: usize,
    limit: usize,
    taken: usize,
    last: usize,
    /// Set once the window closed; the line the next call should start at.
    next: Option<usize>,
}

impl ReadWindow {
    fn push(&mut self, lineno: usize, line: &[u8], clipped: bool) {
        if self.next.is_some() || lineno < self.offset {
            return;
        }
        let text = String::from_utf8_lossy(line);
        // Always emit at least one line, however long — it is already capped
        // at READ_MAX_LINE, so "at least one" is bounded too.
        if self.taken > 0 && self.out.len() + text.len() > READ_MAX_BYTES {
            self.next = Some(lineno); // this line did not fit
            return;
        }
        self.out.push_str(&numbered(self.format, lineno, &text));
        if clipped {
            self.out.push_str("…[long line truncated at 8KB]");
        }
        self.out.push('\n');
        self.taken += 1;
        self.last = lineno;
        if self.taken >= self.limit {
            self.next = Some(lineno + 1);
        }
    }
}

/// Append to the line in hand, never past `READ_MAX_LINE`.
///
/// This is the whole of T3-25: the cap applies *while streaming*, so a 4MB
/// "line" costs 8KB of memory instead of 4MB. `BufRead::lines` buffered the
/// entire line first and consulted the byte cap only afterwards — by which
/// point the allocation had already happened, and the result was a window
/// showing nothing at all.
fn stage_line(line: &mut Vec<u8>, clipped: &mut bool, bytes: &[u8]) {
    let room = READ_MAX_LINE.saturating_sub(line.len());
    if bytes.len() > room {
        *clipped = true;
    }
    line.extend_from_slice(&bytes[..room.min(bytes.len())]);
}

/// INVARIANT: no single line ever allocates more than `READ_MAX_LINE`,
/// whatever the file contains, and reading stops as soon as the window is
/// full rather than scanning to EOF for a total nobody asked for. Enforced by
/// `read_caps_a_single_enormous_line` and `read_honors_limit_and_offset`.
///
/// The handle arrives already validated by the guard — this never re-opens by
/// name, which is the whole point of the containment layer.
fn read_stream(
    file: std::fs::File,
    path: &str,
    input: &Value,
    format: LineNumbers,
    cancel: &CancellationToken,
) -> ToolResult {
    use std::io::Read;
    let offset = input
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(READ_MAX_LINES, |n| (n as usize).clamp(1, READ_MAX_LINES));
    let read_err = |e: std::io::Error| {
        ToolOutcome::err(format!(
            "Could not read `{path}`: {e}. Check the path (use `glob`) and try again."
        ))
    };

    let mut file = file;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut line: Vec<u8> = Vec::new();
    let mut clipped = false;
    let mut lineno = 0usize;
    let mut eof = false;
    let mut w = ReadWindow {
        out: String::new(),
        format,
        offset,
        limit,
        taken: 0,
        last: 0,
        next: None,
    };

    let mut line_len = 0usize;
    let mut first = true;

    'read: while w.next.is_none() {
        if cancel.is_cancelled() {
            return Err(ToolOutcome::err("Read cancelled by the user."));
        }
        let n = file.read(&mut chunk).map_err(read_err)?;
        if n == 0 {
            eof = true;
            break;
        }
        if first {
            first = false;
            if chunk[..n.min(READ_BINARY_SNIFF)].contains(&0) {
                let size = file.metadata().map_err(read_err)?.len();
                return Err(ToolOutcome::err(format!(
                    "`{path}` is a binary file ({size} bytes), so `read` does not show it. \
                     Use `bash` (`file`, `xxd | head`, `strings`) to inspect it."
                )));
            }
        }
        let mut rest = &chunk[..n];
        while let Some(nl) = rest.iter().position(|b| *b == b'\n') {
            stage_line(&mut line, &mut clipped, &rest[..nl]);
            rest = &rest[nl + 1..];
            lineno += 1;
            w.push(lineno, &line, clipped);
            line.clear();
            line_len = 0;
            clipped = false;
            if w.next.is_some() {
                if rest.is_empty() && file.read(&mut chunk).map_err(read_err)? == 0 {
                    eof = true;
                }
                break 'read;
            }
        }
        stage_line(&mut line, &mut clipped, rest);
        line_len += rest.len();
        if line_len > READ_MAX_LINE + READ_LINE_SCAN_MAX {
            lineno += 1;
            w.push(lineno, &line, clipped);
            w.out.push_str(&format!(
                "\n[stopped: line {lineno} of `{path}` has no line break in the next 1MB — this \
                 is minified or binary data; use `bash` (`head -c`, `cut -c`) to see more]"
            ));
            return Ok(ToolOutcome::ok(w.out));
        }
    }
    // A trailing run with no final newline is still a line.
    if w.next.is_none() && (!line.is_empty() || clipped) {
        lineno += 1;
        w.push(lineno, &line, clipped);
    }

    if eof && offset > lineno && lineno > 0 {
        return Err(ToolOutcome::err(format!(
            "`{path}` has only {lineno} lines; offset {offset} is past the end."
        )));
    }
    // Totals are only reported when EOF was actually reached — stopping early
    // is the point, and claiming a total we never counted would be a lie.
    if let Some(next) = w.next {
        if !(eof && next > lineno) {
            let total = if eof {
                format!(" of {lineno}")
            } else {
                String::new()
            };
            w.out.push_str(&format!(
                "\n[truncated: showing lines {offset}-{}{total}; continue with offset={next}]",
                w.last
            ));
        }
    }
    if w.out.is_empty() {
        w.out = "[empty file]".into();
    }
    let out = w.out;
    Ok(ToolOutcome::ok(out))
}

pub struct WriteTool {
    pub fmt: Arc<crate::formatters::Formatters>,
    pub diag: Arc<crate::diagnostics::Diagnostics>,
    /// See `ReadTool::root`.
    pub root: Arc<Path>,
}

impl Default for WriteTool {
    fn default() -> Self {
        Self {
            fmt: Arc::default(),
            diag: Arc::default(),
            root: default_root(),
        }
    }
}

impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        "write"
    }
    fn description(&self) -> &str {
        "Write a file (creating parent directories), overwriting any existing content. \
         Read an existing file before overwriting it; for partial changes prefer `edit`."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the working directory (absolute allowed, may require approval)"},
                "content": {"type": "string", "description": "The complete new file contents"}
            },
            "required": ["path", "content"]
        })
    }
    fn permission(&self, input: &Value) -> Permission {
        file_permission(&self.root, "write", input)
    }
    fn edits_files(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let root = &*self.root;
            let result = write_in_with(
                root,
                granted_extras(),
                &input,
                sandbox::read_deny(),
                &cancel,
                DISK_WAIT,
            )
            .await;
            let written = result.map(|head| Edited {
                head,
                result_lines: String::new(),
            });
            with_post_mutation(root, &self.fmt, &self.diag, &input, written, &cancel).await
        })
    }
}

/// INVARIANT: a write inside the workspace — or under a granted
/// `[sandbox].writable` root — goes through the guarded create, so no
/// component of the path, including the final one, is ever a symlink that
/// would redirect the bytes somewhere else. A path outside every boundary
/// was approved explicitly by the human, who saw the resolved target in the
/// ask, so it is written plainly. Enforced by
/// `write_through_a_symlink_does_not_touch_the_target` and
/// `write_into_an_extra_root_goes_through_the_guard`.
#[cfg(test)]
async fn write_in(root: &std::path::Path, extras: GrantedExtras, input: &Value) -> ToolResult {
    write_in_with(
        root,
        extras,
        input,
        sandbox::read_deny(),
        &CancellationToken::new(),
        DISK_WAIT,
    )
    .await
}

async fn write_in_with(
    root: &std::path::Path,
    extras: GrantedExtras,
    input: &Value,
    deny: &sandbox::ReadDeny,
    cancel: &CancellationToken,
    wait: std::time::Duration,
) -> ToolResult {
    let path = str_arg(input, "path")?.to_string();
    let (root, input, deny) = (root.to_path_buf(), input.clone(), deny.clone());
    disk_job("write", &path, cancel, wait, move || {
        write_now(&root, extras, &input, &deny)
    })
    .await
}

fn write_now(
    root: &std::path::Path,
    extras: GrantedExtras,
    input: &Value,
    deny: &sandbox::ReadDeny,
) -> ToolResult {
    let path = str_arg(input, "path")?;
    let content = str_arg(input, "content")?;
    // Tier A: rewriting hotl's own allow-rules or hooks is the write-side
    // form of the same escalation (plan 0022).
    if let Some(why) = hotl_own_dir_reason(path) {
        return Err(ToolOutcome::err(why));
    }
    let target = write_target(root, extras, path);
    let before = target.before(root, path, deny);
    target.write(root, path, content.as_bytes())?;
    Ok(
        ToolOutcome::ok(format!("Wrote {} bytes to {path}.", content.len())).with_facts(
            crate::OutcomeFacts {
                before: Some(before),
                ..Default::default()
            },
        ),
    )
}

pub fn before_write(root: &std::path::Path, input: &Value) -> crate::Before {
    before_write_with(root, granted_extras(), input, sandbox::read_deny())
}

fn before_write_with(
    root: &std::path::Path,
    extras: GrantedExtras,
    input: &Value,
    deny: &sandbox::ReadDeny,
) -> crate::Before {
    let Some(path) = input.get("path").and_then(Value::as_str) else {
        return crate::Before::Unshown;
    };
    if hotl_own_dir_reason(path).is_some() {
        return crate::Before::Unshown;
    }
    write_target(root, extras, path).before(root, path, deny)
}

fn before_beneath(
    root: &std::path::Path,
    rel: &std::path::Path,
    deny: &sandbox::ReadDeny,
) -> crate::Before {
    if read_carved(&root.join(rel), deny) {
        return crate::Before::Unshown;
    }
    match fsguard::open_beneath(root, rel) {
        Ok(file)
            if opened_file_own_dir_reason(
                &file,
                root,
                &rel.to_string_lossy(),
                &deny.always,
                OWN_FOLDER_WALK_CAP,
            )
            .is_some() =>
        {
            crate::Before::Unshown
        }
        Ok(file) => before_of(file),
        Err(fsguard::GuardError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::Before::Absent
        }
        Err(_) => crate::Before::Unshown,
    }
}

fn before_plain(path: &std::path::Path, deny: &sandbox::ReadDeny) -> crate::Before {
    if read_carved(path, deny) {
        return crate::Before::Unshown;
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => crate::Before::Absent,
        Ok(meta) if meta.is_file() => match std::fs::File::open(path) {
            Ok(file)
                if opened_file_own_dir_reason(
                    &file,
                    std::path::Path::new("/"),
                    &path.to_string_lossy(),
                    &deny.always,
                    OWN_FOLDER_WALK_CAP,
                )
                .is_some() =>
            {
                crate::Before::Unshown
            }
            Ok(file) => before_of(file),
            Err(_) => crate::Before::Unshown,
        },
        _ => crate::Before::Unshown,
    }
}

fn read_carved(target: &std::path::Path, deny: &sandbox::ReadDeny) -> bool {
    let absolute = absolute_lexical(target);
    let candidates = [fsguard::resolve_as_far_as_it_exists(&absolute), absolute];
    let inside = |c: &std::path::Path, dirs: &[std::path::PathBuf]| {
        dirs.iter().any(|dir| fsguard::strip_root(c, dir).is_some())
    };
    candidates.iter().any(|c| {
        inside(c, &deny.always)
            || inside(c, &deny.rules)
            || (inside(c, &deny.secrets) && !inside(c, &deny.lifted))
    })
}

fn before_of(file: std::fs::File) -> crate::Before {
    use std::io::Read;
    let mut bytes = Vec::new();
    let read = file.take(READ_MAX_BYTES as u64 + 1).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > READ_MAX_BYTES || bytes.contains(&0) {
        return crate::Before::Unshown;
    }
    match String::from_utf8(bytes) {
        Ok(text) => crate::Before::Text(text),
        Err(_) => crate::Before::Unshown,
    }
}

pub struct EditTool {
    pub fmt: Arc<crate::formatters::Formatters>,
    pub diag: Arc<crate::diagnostics::Diagnostics>,
    pub minify: crate::MinifyConfig,
    /// See `ReadTool::root`.
    pub root: Arc<Path>,
}

impl Default for EditTool {
    fn default() -> Self {
        Self {
            fmt: Arc::default(),
            diag: Arc::default(),
            minify: crate::MinifyConfig::default(),
            root: default_root(),
        }
    }
}

impl Tool for EditTool {
    fn name(&self) -> &'static str {
        "edit"
    }
    fn description(&self) -> &str {
        "Exact string replacement in a file. `old_string` must match exactly once, including whitespace; include surrounding lines to make it unique."
    }
    fn schema(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the working directory (absolute allowed, may require approval)"},
                "old_string": {"type": "string", "description": "The exact existing text to replace — must occur exactly once; include surrounding lines to make it unique"},
                "new_string": {"type": "string", "description": "The replacement text"}
            },
            "required": ["path", "old_string", "new_string"]
        });
        // Never advertise an arg the build cannot honor (Decision D1).
        if crate::minified::available() && self.minify.enable {
            schema["properties"]["minified"] = json!({
                "type": "boolean",
                "description": "Match `old_string` against the minified token-stream view (as returned by read with minified:true) and splice the change into the real file; the rest of the file is not touched. Matching is exact and must be unique in that view. Quote from a minified read, not a plain one. Write `new_string` in normal formatting; it is written to the file exactly as given."
            });
        }
        schema
    }
    fn edits_files(&self) -> bool {
        true
    }
    fn permission(&self, input: &Value) -> Permission {
        file_permission(&self.root, "edit", input)
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let root = &*self.root;
            let extras = granted_extras();
            let result = if wants_minified(&input) {
                crate::minified::edit_minified_with(root, extras, &input, &self.minify, &cancel)
                    .await
            } else {
                edit_with_hook(
                    root,
                    extras,
                    &input,
                    self.minify.line_numbers,
                    &cancel,
                    DISK_WAIT,
                    || {},
                )
                .await
            };
            with_post_mutation(root, &self.fmt, &self.diag, &input, result, &cancel).await
        })
    }
}

/// Append the configured post-mutation check (M3a) to a successful result.
/// After a successful mutation: format, then check (0071 T3). The
/// formatter's note (if any) lands before the diagnostic's report.
pub(crate) async fn with_post_mutation(
    root: &std::path::Path,
    fmt: &crate::formatters::Formatters,
    diag: &crate::diagnostics::Diagnostics,
    input: &Value,
    result: EditResult,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let Edited {
        head: mut outcome,
        result_lines,
    } = match result {
        Ok(edited) => edited,
        Err(failed) => return failed,
    };
    if outcome.is_error {
        return outcome;
    }
    let Ok(path) = str_arg(input, "path") else {
        outcome.content.push_str(&result_lines);
        return outcome;
    };
    let abs = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        root.join(path)
    };
    match fmt.format(root, &abs, cancel).await {
        None => outcome.content.push_str(&result_lines),
        Some(Formatted::Failed(report)) | Some(Formatted::Skipped(report)) => {
            outcome.content.push_str(&result_lines);
            outcome.content.push_str(&report);
        }
        Some(Formatted::Changed { command }) if result_lines.is_empty() => {
            outcome.content.push_str(&format!(
                "\n(formatted by `{command}` — re-read before editing it again)"
            ));
        }
        Some(Formatted::Changed { command }) => {
            outcome.content.push_str(&format!(
                "\n(formatted by `{command}`; the result lines are not shown because the \
                 formatter changed the file — re-read before editing it again)"
            ));
        }
        Some(Formatted::Cancelled { command }) => {
            outcome.content.push_str(&result_lines);
            outcome.content.push_str(&format!(
                "\n(formatter `{command}` was cancelled; the file was written but not formatted \
                 or checked)"
            ));
            return outcome;
        }
    }
    if let Some(report) = diag.check(root, path, cancel).await {
        outcome.content.push_str(&report);
    }
    outcome
}

/// INVARIANT: both halves of an edit — the read that finds the match and the
/// write that applies it — go through the guard, so an in-workspace name that
/// is a symlink out of the tree is refused rather than silently rewriting the
/// link's target. Enforced by `edit_through_a_symlink_does_not_touch_the_target`.
#[cfg(test)]
async fn edit_in(
    root: &std::path::Path,
    extras: GrantedExtras,
    input: &Value,
    format: LineNumbers,
) -> EditResult {
    edit_with_hook(
        root,
        extras,
        input,
        format,
        &CancellationToken::new(),
        DISK_WAIT,
        || {},
    )
    .await
}

/// Show the edited region in its new form (±3 lines, capped) so the model can
/// verify the splice without a follow-up read — a re-read is a whole sample.
const SNIPPET_CONTEXT_LINES: usize = 3;
const SNIPPET_MAX_LINES: usize = 40;

pub(crate) fn result_snippet(
    updated: &str,
    splice_start: usize,
    splice_end: usize,
    format: LineNumbers,
) -> String {
    let first = updated[..splice_start].matches('\n').count();
    let last = updated[..splice_end.min(updated.len())]
        .matches('\n')
        .count();
    let from = first.saturating_sub(SNIPPET_CONTEXT_LINES);
    let to = last + SNIPPET_CONTEXT_LINES;
    let mut out = String::from("\n→ result:\n");
    for (i, line) in updated.lines().enumerate().skip(from) {
        if i > to {
            break;
        }
        if i - from >= SNIPPET_MAX_LINES {
            out.push_str("     … snippet capped\n");
            break;
        }
        out.push_str(&numbered(format, i + 1, line));
        out.push('\n');
    }
    out
}

const NOT_FOUND_MAX_LINES: usize = 20;

pub(crate) fn not_found(path: &str, content: &str, old: &str, format: LineNumbers) -> String {
    let head =
        format!("`old_string` was not found in `{path}` (even with whitespace-tolerant matching).");
    let Some(anchor) = crate::matcher::nearest_line(content, old) else {
        return format!("{head} Read the file and copy the exact text.");
    };
    let from = anchor.saturating_sub(SNIPPET_CONTEXT_LINES);
    let span = (old.lines().count() + 2 * SNIPPET_CONTEXT_LINES).min(NOT_FOUND_MAX_LINES);
    let mut out = format!(
        "{head} Line {} is the closest match; the file reads:\n",
        anchor + 1
    );
    for (i, line) in content.lines().enumerate().skip(from).take(span) {
        out.push_str(&numbered(format, i + 1, line));
        out.push('\n');
    }
    out.push_str("Copy the exact text from these lines.");
    out
}

/// `between` runs after the match and before the write-back — the window an
/// external writer would land in. Production passes a no-op; the test seam
/// passes a real mutation.
async fn edit_with_hook(
    root: &std::path::Path,
    extras: GrantedExtras,
    input: &Value,
    format: LineNumbers,
    cancel: &CancellationToken,
    wait: std::time::Duration,
    between: impl FnOnce() + Send + 'static,
) -> EditResult {
    let path = str_arg(input, "path")?.to_string();
    let (root, input) = (root.to_path_buf(), input.clone());
    disk_job("write", &path, cancel, wait, move || {
        edit_now(&root, extras, &input, format, between)
    })
    .await
}

fn edit_now(
    root: &std::path::Path,
    extras: GrantedExtras,
    input: &Value,
    format: LineNumbers,
    between: impl FnOnce(),
) -> EditResult {
    let path = str_arg(input, "path")?;
    let old = str_arg(input, "old_string")?;
    let new = str_arg(input, "new_string")?;
    if old.is_empty() {
        return Err(ToolOutcome::err(
            "`old_string` is empty. Use `write` to create a file, or provide the exact text to replace.",
        ));
    }
    if old == new {
        return Err(ToolOutcome::err(format!(
            "`old_string` and `new_string` are identical, so there is nothing to change in \
             `{path}`. The file was not written."
        )));
    }
    // Tier A (plan 0022): an edit reads *and* writes, so it is the same
    // refusal on both counts.
    if let Some(why) = hotl_own_dir_reason(path) {
        return Err(ToolOutcome::err(why));
    }
    let target = write_target(root, extras, path);
    let content = target.read_text(root, path)?;
    match crate::matcher::find(&content, old) {
        crate::matcher::Match::None => {
            Err(ToolOutcome::err(not_found(path, &content, old, format)))
        }
        crate::matcher::Match::Ambiguous { count, lines } => {
            let mut shown = lines
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            if count > lines.len() {
                shown.push_str(&format!(" and {} more", count - lines.len()));
            }
            Err(ToolOutcome::err(format!(
                "`old_string` matches {count} places in `{path}` (lines {shown}). Add surrounding \
                 lines so it matches exactly once."
            )))
        }
        crate::matcher::Match::Unique {
            start,
            end,
            exact,
            crlf,
            reindent,
        } => {
            // A tolerant match fired *because* the model's whitespace differs
            // from the file's, so splicing `new_string` verbatim would install
            // the model's indentation over the file's.
            let mut spliced = match &reindent {
                Some(r) => crate::matcher::rebase_indent(new, r),
                None => new.to_string(),
            };
            if old.ends_with('\n') && end == content.len() && !content.ends_with('\n') {
                let kept = spliced
                    .strip_suffix("\r\n")
                    .or_else(|| spliced.strip_suffix('\n'))
                    .map(str::len);
                if let Some(len) = kept {
                    spliced.truncate(len);
                }
            }
            if crlf {
                spliced = spliced.replace("\r\n", "\n").replace('\n', "\r\n");
            }
            let updated = format!("{}{spliced}{}", &content[..start], &content[end..]);
            if updated == content {
                return Err(ToolOutcome::err(format!(
                    "The edit would leave `{path}` unchanged: the file already holds this text \
                     apart from whitespace. The file was not written."
                )));
            }
            between();
            // INVARIANT: an edit either applies to exactly the bytes it matched
            // or it fails loudly — a concurrent external write is never
            // silently overwritten. Enforced by
            // `edit_detects_a_concurrent_modification_instead_of_losing_it`.
            //
            // INVARIANT (partial): the compare and the rename are not one
            // operation. Concurrent modification is *detected*
            // (compare-then-replace) and the write is *atomic* (tmp + fsync +
            // renameat + parent fsync), but a writer landing between the
            // re-read and the `renameat` is still lost. That window is
            // microseconds, not zero. Closing it fully needs either an
            // advisory lock (not portable enough to rely on, and no other
            // process in the workspace takes one) or edit-after-read staleness
            // tracking in the engine — tracked in the tech-debt tracker.
            let now = target.read_text(root, path)?;
            if now != content {
                return Err(ToolOutcome::err(format!(
                    "`{path}` changed on disk between the match and the write, so the edit was \
                     not applied (nothing was lost). Re-read the file and re-issue the edit \
                     against the current text."
                )));
            }
            target.replace(root, path, updated.as_bytes())?;
            let note = if exact {
                ""
            } else {
                " (whitespace-tolerant match; the file's indentation was preserved)"
            };
            Ok(Edited {
                head: ToolOutcome::ok(format!("Edited {path}.{note}")),
                result_lines: result_snippet(&updated, start, start + spliced.len(), format),
            })
        }
    }
}

const GLOB_MAX_RESULTS: usize = 1000;
const GLOB_MAX_DEPTH: usize = 64;
const GLOB_MAX_ENTRIES: usize = 200_000;
const GLOB_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

pub struct GlobTool {
    /// See `ReadTool::root`.
    pub root: Arc<Path>,
    pub rules: Arc<Rules>,
}

impl Default for GlobTool {
    fn default() -> Self {
        Self {
            root: default_root(),
            rules: Arc::default(),
        }
    }
}

impl Tool for GlobTool {
    fn name(&self) -> &'static str {
        "glob"
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        "List files under the working directory matching a glob. Real glob syntax: `*` (does not \
         cross `/`), `**` (recurses), `?`, `[a-z]`, `{a,b}`. A pattern with no `/` matches the \
         file name at any depth (`*.rs`). Results are newest-first by default (`sort`: \"mtime\" \
         | \"path\"), capped at 1000. Respects .gitignore; `.git` is never walked; symlinks are \
         never followed."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob, e.g. \"*.rs\", \"src/**/*.rs\", \"src/*/mod.rs\", \"**/*.{ts,tsx}\""},
                "path": {"type": "string", "description": "Directory to search under (relative to the working directory; defaults to \".\")"},
                "sort": {"type": "string", "enum": ["mtime", "path"], "description": "Result order; defaults to \"mtime\" (newest first)"}
            },
            "required": ["pattern"]
        })
    }
    fn permission(&self, _input: &Value) -> Permission {
        Permission::None
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move { done(glob_run_input(&self.root, &self.rules, &input, cancel).await) })
    }
}

fn glob_forward_slashes(text: &str) -> String {
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_string()
    }
}

fn glob_relative_pattern(pattern: &str, walk_root: &Path) -> Result<(String, bool), ToolOutcome> {
    if Path::new(pattern).is_absolute() || Path::new(pattern).has_root() {
        let canonical = dunce::canonicalize(walk_root).ok();
        let slashed = glob_forward_slashes(pattern);
        let under = std::iter::once(walk_root)
            .chain(canonical.as_deref())
            .find_map(|r| {
                let prefix = glob_forward_slashes(&r.to_string_lossy());
                let prefix = prefix.trim_end_matches(['/', '\\']);
                slashed
                    .strip_prefix(prefix)?
                    .strip_prefix(['/', '\\'])
                    .map(str::to_string)
            });
        return under.map(|rest| (rest, true)).ok_or_else(|| {
            ToolOutcome::err(format!(
                "`{pattern}` is an absolute path outside the working directory. `glob` patterns \
                 are relative to `path` (default: the working directory)."
            ))
        });
    }
    let mut rest = pattern;
    let mut anchored = false;
    while let Some(stripped) = rest.strip_prefix("./") {
        rest = stripped.trim_start_matches('/');
        anchored = true;
    }
    Ok((rest.to_string(), anchored))
}

/// `root`-parameterized so tests drive the walk against a tempdir without
/// touching the process-global cwd (`std::env::set_current_dir` would race
/// every other test in this crate that spawns a subprocess relying on ambient
/// cwd).
async fn glob_run_input(
    root: &std::path::Path,
    rules: &Arc<Rules>,
    input: &Value,
    cancel: CancellationToken,
) -> ToolResult {
    glob_run_bounded(root, rules, input, cancel, GLOB_MAX_ENTRIES).await
}

async fn glob_run_bounded(
    root: &std::path::Path,
    rules: &Arc<Rules>,
    input: &Value,
    cancel: CancellationToken,
    max_entries: usize,
) -> ToolResult {
    let pattern = str_arg(input, "pattern")?.to_string();
    let base = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let sort_mtime = input.get("sort").and_then(Value::as_str) != Some("path");
    // The search root goes through the guard: `path: "link"` cannot start the
    // walk outside the tree. After this, the resolved path IS the real path
    // (no component was a link), so handing it to `ignore` is safe.
    let (base_rel, dir) = guarded_search_root("glob", root, base, true)?;
    let (pattern, anchored) = glob_relative_pattern(&pattern, &dir)?;

    let matcher = globset::GlobBuilder::new(&pattern)
        // `*` stops at `/` only for patterns that speak in paths; a bare
        // `*.rs` is matched against the file name, where there is no `/`.
        .literal_separator(anchored || pattern.contains('/'))
        .build()
        .map_err(|e| {
            ToolOutcome::err(format!(
                "`{pattern}` is not a valid glob: {e}. Try `*.rs`, `src/**/*.rs`, or `src/*/mod.rs`."
            ))
        })?
        .compile_matcher();
    let name_only = !anchored && !pattern.contains('/');

    // INVARIANT: the walk runs on the blocking pool, never on a tokio worker —
    // a large or hostile tree must not stall the runtime. Enforced by
    // `glob_terminates_on_a_symlink_loop_and_never_leaves_the_tree`.
    let walk_root = dir.clone();
    let c = cancel.clone();
    let tool_root: Arc<Path> = Arc::from(root);
    let rules = rules.clone();
    let filtering = rules.has_path_deny("glob");
    let deny_note = filtering && deny_reaches(&rules, &["glob"], root, &base_rel, true);
    let handle = tokio::task::spawn_blocking(move || -> Result<(Vec<GlobHit>, bool), ()> {
        let deadline = std::time::Instant::now() + GLOB_DEADLINE;
        let mut hits: Vec<GlobHit> = Vec::new();
        let mut seen = 0usize;
        let mut bounded = false;
        let covered = {
            let rules = rules.clone();
            let tool_root = tool_root.clone();
            let walk_root = walk_root.clone();
            let base_rel = base_rel.clone();
            move |path: &Path| {
                filtering && {
                    let rel = path.strip_prefix(&walk_root).unwrap_or(path);
                    deny_covers(&rules, &["glob"], &tool_root, &base_rel.join(rel))
                }
            }
        };
        let covered_dir = covered.clone();
        let walker = ignore::WalkBuilder::new(&walk_root)
            .follow_links(false) // containment layer 1 — and `ignore`'s default
            .max_depth(Some(GLOB_MAX_DEPTH))
            .hidden(false) // `.github/workflows/*.yml` must be reachable
            .filter_entry(move |e| {
                if e.file_name() == ".git" {
                    return false;
                }
                !(e.depth() > 0
                    && e.file_type().is_some_and(|t| t.is_dir())
                    && covered_dir(e.path()))
            })
            .build();
        for entry in walker {
            let hidden = entry.as_ref().is_ok_and(|e| covered(e.path()));
            if !hidden {
                seen += 1;
            }
            // `spawn_blocking` tasks cannot be aborted from outside, so the
            // token is polled *here*; the caller's `select!` only stops
            // waiting. Both halves are needed.
            if c.is_cancelled() {
                return Err(());
            }
            if seen > max_entries || std::time::Instant::now() > deadline {
                bounded = true;
                break; // report what we have with a truncation hint
            }
            if hidden {
                continue;
            }
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&walk_root)
                .unwrap_or(entry.path())
                .to_path_buf();
            let subject: &std::ffi::OsStr = if name_only {
                entry.file_name()
            } else {
                rel.as_os_str()
            };
            if matcher.is_match(std::path::Path::new(subject)) {
                if covered(entry.path()) {
                    continue;
                }
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                hits.push(GlobHit { rel, mtime });
            }
        }
        Ok((hits, bounded))
    });

    let cancelled = || ToolOutcome::err("Search cancelled by the user.");
    let (mut hits, bounded) = tokio::select! {
        joined = handle => joined
            .map_err(|e| ToolOutcome::err(format!(
                "The file walk failed: {e}. Try a narrower `path`."
            )))?
            .map_err(|()| cancelled())?,
        () = cancel.cancelled() => return Err(cancelled()),
    };
    if sort_mtime {
        hits.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.rel.cmp(&b.rel)));
    } else {
        hits.sort_by(|a, b| a.rel.cmp(&b.rel));
    }

    let total = hits.len();
    let mut out = if total == 0 {
        format!("No files match `{pattern}`. Try a broader pattern, or `grep` to search contents.")
    } else {
        let shown = total.min(GLOB_MAX_RESULTS);
        let mut s = hits[..shown]
            .iter()
            // Forward slashes so the model sees consistent paths on every
            // platform (and they round-trip back through the file tools).
            .map(|h| h.rel.to_string_lossy().replace('\\', "/"))
            .collect::<Vec<_>>()
            .join("\n");
        if total > shown {
            s.push_str(&format!(
                "\n[truncated: showing {shown} of {total}; narrow the pattern or `path`]"
            ));
        }
        s
    };
    if bounded {
        out.push_str(
            "\n[the walk hit its entry/time bound before finishing; narrow `path` to see the rest]",
        );
    }
    if deny_note {
        out.push('\n');
        out.push_str(DENY_NOTE);
    }
    out.push('\n');
    Ok(ToolOutcome::ok(out))
}

struct GlobHit {
    rel: std::path::PathBuf,
    mtime: std::time::SystemTime,
}

const GREP_MAX_OUTPUT: usize = 50 * 1024;

const GREP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

pub struct GrepTool {
    /// See `ReadTool::root`.
    pub root: Arc<Path>,
    pub rules: Arc<Rules>,
}

impl Default for GrepTool {
    fn default() -> Self {
        Self {
            root: default_root(),
            rules: Arc::default(),
        }
    }
}

impl Tool for GrepTool {
    fn name(&self) -> &'static str {
        "grep"
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        true
    }
    fn description(&self) -> &str {
        "Search file contents in the working directory with ripgrep. `pattern` is a regular \
         expression. Optional `path` (relative), `glob` (e.g. \"*.rs\" to filter files), and \
         `files_only` (list matching file names only). Output is capped at 50KB; narrow the \
         pattern or add `glob` if it truncates. \
         Optional `expect`: state what you predict this call returns. If the result misses the \
         prediction, the rest of this batch is not run and you are told which call surprised \
         you. Use it when you are testing a belief, not on every call."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for"},
                "path": {"type": "string", "description": "Directory or file to search (relative to the working directory; defaults to \".\")"},
                "glob": {"type": "string", "description": "Only search files matching this glob, e.g. \"*.rs\""},
                "files_only": {"type": "boolean", "description": "List matching file paths instead of matching lines"},
                "expect": {
                    "type": "object",
                    "description": "What you predict this search returns. A miss stops the rest of the batch.",
                    "properties": {"matches": {"enum": ["some", "none"]}},
                    "additionalProperties": false
                }
            },
            "required": ["pattern"]
        })
    }
    fn permission(&self, _input: &Value) -> Permission {
        Permission::None
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move { done(grep_in(&self.root, &self.rules, &input, cancel).await) })
    }
}

/// INVARIANT: ripgrep does not follow links while walking, but it DOES follow
/// a link passed as an explicit path argument — so the argument is resolved
/// through the guard before it becomes argv. Enforced by
/// `grep_refuses_a_symlinked_path_argument` (the walk half, which ripgrep
/// already gets right, is pinned by `grep_does_not_follow_links_inside_the_tree`).
async fn grep_in(
    root: &std::path::Path,
    rules: &Rules,
    input: &Value,
    cancel: CancellationToken,
) -> ToolResult {
    grep_in_with(root, rules, input, cancel, GREP_RAW_CEILING).await
}

async fn grep_in_with(
    root: &std::path::Path,
    rules: &Rules,
    input: &Value,
    cancel: CancellationToken,
    raw_ceiling: usize,
) -> ToolResult {
    let pattern = str_arg(input, "pattern")?;
    let given = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let (_, target) = guarded_search_root("grep", root, given, false)?;
    let rel = match target.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => std::path::PathBuf::from("."),
        Ok(rel) => rel.to_path_buf(),
        Err(_) => target.clone(),
    };
    const TOOLS: [&str; 2] = ["grep", "read"];
    let filtering = TOOLS.iter().any(|tool| rules.has_path_deny(tool));
    let covered = |hit: &Path| {
        filtering && {
            let hit_rel = hit
                .strip_prefix(root)
                .or_else(|_| hit.strip_prefix("."))
                .unwrap_or(hit);
            deny_covers(rules, &TOOLS, root, hit_rel)
        }
    };
    let note = filtering && deny_reaches(rules, &TOOLS, root, &rel, target.is_dir());
    grep_search_with(
        pattern,
        root,
        &rel,
        input,
        cancel,
        &covered,
        note,
        raw_ceiling,
    )
    .await
    .map(|outcome| with_deny_note(outcome, note))
}

struct GrepView<'a> {
    files_only: bool,
    target: &'a Path,
    covered: &'a (dyn Fn(&Path) -> bool + Sync),
    shown_cap: bool,
}

const GREP_RAW_CEILING: usize = 64 * 1024 * 1024;

fn cut_at_the_cap(body: &mut String) -> bool {
    if body.len() < GREP_MAX_OUTPUT {
        return false;
    }
    let end = body.as_bytes()[..GREP_MAX_OUTPUT]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    body.truncate(end);
    true
}

fn drop_covered(
    text: &str,
    files_only: bool,
    target: &Path,
    capped: bool,
    covered: &(dyn Fn(&Path) -> bool + Sync),
) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut dropped = 0usize;
    if files_only {
        let text = match (capped, text.rfind('\0')) {
            (true, Some(end)) => &text[..end],
            (true, None) => "",
            (false, _) => text,
        };
        for name in text.split('\0').filter(|name| !name.is_empty()) {
            if any_name_covered(name, covered) {
                dropped += 1;
                continue;
            }
            out.push_str(name);
            out.push('\n');
        }
        return (out, dropped);
    }
    if !target.is_dir() {
        let text = match (capped, text.rfind('\n')) {
            (true, Some(end)) => &text[..=end],
            (true, None) => "",
            (false, _) => text,
        };
        if covered(target) {
            return (out, text.split_inclusive('\n').count());
        }
        return (text.to_string(), 0);
    }
    let mut rest = text;
    while let Some(nul) = rest.find('\0') {
        let blob = &rest[..nul];
        let after = &rest[nul + 1..];
        let (line, next) = match after.find('\n') {
            Some(end) => (&after[..=end], &after[end + 1..]),
            None if capped => break,
            None => (after, ""),
        };
        rest = next;
        if any_name_covered(blob, covered) {
            dropped += 1;
            continue;
        }
        let (lead, name) = match blob.rfind('\n') {
            Some(at) => (&blob[..=at], &blob[at + 1..]),
            None => ("", blob),
        };
        push_uncovered_lines(&mut out, lead, covered);
        out.push_str(name);
        out.push(':');
        out.push_str(line);
    }
    if !capped {
        push_uncovered_lines(&mut out, rest, covered);
    }
    (out, dropped)
}

fn keep_shown_raw(
    text: &str,
    files_only: bool,
    target: &Path,
    covered: &(dyn Fn(&Path) -> bool + Sync),
) -> (String, usize) {
    let mut kept = String::new();
    if files_only {
        let consumed = text.rfind('\0').map_or(0, |end| end + 1);
        for name in text[..consumed].split('\0').filter(|name| !name.is_empty()) {
            if !any_name_covered(name, covered) {
                kept.push_str(name);
                kept.push('\0');
            }
        }
        return (kept, consumed);
    }
    if !target.is_dir() {
        let consumed = text.rfind('\n').map_or(0, |end| end + 1);
        if !covered(target) {
            kept.push_str(&text[..consumed]);
        }
        return (kept, consumed);
    }
    let mut consumed = 0usize;
    let mut rest = text;
    while let Some(nul) = rest.find('\0') {
        let blob = &rest[..nul];
        let after = &rest[nul + 1..];
        let Some(end) = after.find('\n') else {
            break;
        };
        let line = &after[..=end];
        let used = nul + 1 + end + 1;
        rest = &rest[used..];
        consumed += used;
        if any_name_covered(blob, covered) {
            continue;
        }
        let (lead, name) = match blob.rfind('\n') {
            Some(at) => (&blob[..=at], &blob[at + 1..]),
            None => ("", blob),
        };
        push_uncovered_lines(&mut kept, lead, covered);
        kept.push_str(name);
        kept.push('\0');
        kept.push_str(line);
    }
    (kept, consumed)
}

fn any_name_covered(blob: &str, covered: &(dyn Fn(&Path) -> bool + Sync)) -> bool {
    std::iter::once(0)
        .chain(blob.match_indices('\n').map(|(at, _)| at + 1))
        .any(|start| covered(Path::new(&blob[start..])))
}

fn error_lines_shown(stderr: &str, covered: &(dyn Fn(&Path) -> bool + Sync)) -> String {
    stderr
        .split_inclusive('\n')
        .filter(|line| {
            let body = line.trim_end_matches(['\n', '\r']);
            let starts = std::iter::once(0).chain(body.match_indices(": ").map(|(at, _)| at + 2));
            !starts.into_iter().any(|start| {
                let rest = &body[start..];
                std::iter::once(rest.len())
                    .chain(rest.match_indices(':').map(|(at, _)| at))
                    .any(|end| covered(Path::new(&rest[..end])))
            })
        })
        .collect()
}

fn push_uncovered_lines(out: &mut String, text: &str, covered: &(dyn Fn(&Path) -> bool + Sync)) {
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let named_covered = std::iter::once(body.len())
            .chain(body.match_indices(':').map(|(at, _)| at))
            .any(|end| covered(Path::new(&body[..end])));
        if !named_covered && !body.is_empty() {
            out.push_str(line);
        }
    }
}

#[cfg(test)]
async fn grep_search(
    pattern: &str,
    root: &std::path::Path,
    rel: &std::path::Path,
    input: &Value,
    cancel: CancellationToken,
    covered: &(dyn Fn(&Path) -> bool + Sync),
    shown_cap: bool,
) -> ToolResult {
    grep_search_with(
        pattern,
        root,
        rel,
        input,
        cancel,
        covered,
        shown_cap,
        GREP_RAW_CEILING,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn grep_search_with(
    pattern: &str,
    root: &std::path::Path,
    rel: &std::path::Path,
    input: &Value,
    cancel: CancellationToken,
    covered: &(dyn Fn(&Path) -> bool + Sync),
    shown_cap: bool,
    raw_ceiling: usize,
) -> ToolResult {
    // Fixed argv — the model's pattern is a value, never spliced into a shell.
    let mut args = vec![
        "--line-number".to_string(),
        "--no-heading".to_string(),
        "--color=never".to_string(),
        "--max-columns=400".to_string(),
        "--path-separator=/".to_string(),
        "--null".to_string(),
    ];
    let files_only = input
        .get("files_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if files_only {
        args.push("--files-with-matches".to_string());
    }
    if let Some(g) = input.get("glob").and_then(Value::as_str) {
        args.push("--glob".to_string());
        args.push(g.to_string());
    }
    args.push("--".to_string());
    args.push(pattern.to_string());
    args.push(rel.to_string_lossy().to_string());

    // Reuse the sandbox command builder so content search inherits the floor,
    // but exec `rg` directly (no `sh -c`) so the pattern can never be spliced
    // into a shell string.
    let egress = crate::net::egress_state().await;
    let mut cmd = sandbox::build_argv("rg", &args, sandbox_status(), &egress);
    cmd.current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Detached from our terminal/console (Vuln 2), and adopted by a reaper that
    // reaches descendants rather than just the direct child.
    sandbox::detach_session(&mut cmd);
    let reaper = new_reaper();
    let child = cmd.spawn().map_err(|e| {
        ToolOutcome::err(format!(
            "Could not run ripgrep: {e}. Is `rg` installed? Fall back to `bash` with grep/find."
        ))
    })?;
    hotl_types::debug_log::spawned("grep", child.id(), || "rg".into());
    adopt(&reaper, &child);
    let target = root.join(rel);
    let view = GrepView {
        files_only,
        target: &target,
        covered,
        shown_cap,
    };
    let enough = |raw: &mut Vec<u8>| {
        if let Some(cut) = raw.iter().rposition(|b| *b == b'\n' || *b == 0) {
            let head = String::from_utf8_lossy(&raw[..=cut]).into_owned();
            let (kept, consumed) = keep_shown_raw(&head, files_only, &target, covered);
            let mut next = kept.into_bytes();
            next.extend_from_slice(&head.as_bytes()[consumed..]);
            next.extend_from_slice(&raw[cut + 1..]);
            *raw = next;
        }
        grep_lines(raw, true, &view).len() >= GREP_MAX_OUTPUT
    };
    let captured = crate::capture::run_captured_until(
        child,
        &reaper,
        crate::capture::CaptureLimits {
            cap: if shown_cap {
                raw_ceiling
            } else {
                GREP_MAX_OUTPUT
            },
            stop_at_cap: true,
            deadline: GREP_DEADLINE,
        },
        shown_cap.then_some(&enough as &crate::capture::Enough<'_>),
        &cancel,
    )
    .await;
    grep_outcome(pattern, &captured, &view)
}

fn grep_outcome(pattern: &str, captured: &crate::capture::Captured, view: &GrepView) -> ToolResult {
    use crate::capture::Stop;
    match captured.stop {
        Some(Stop::Cancelled) => return Err(ToolOutcome::err("Search cancelled by the user.")),
        Some(stop) => {
            let mut body = grep_lines(&captured.stdout, true, view);
            let stop = match (view.shown_cap, cut_at_the_cap(&mut body)) {
                (false, _) => stop,
                (true, true) => Stop::CapReached,
                (true, false) if stop == Stop::CapReached => Stop::Deadline,
                (true, false) => stop,
            };
            if body.is_empty() {
                return Err(ToolOutcome::err(if stop == Stop::CapReached {
                    "Search stopped at 50KB with no matches it can show. Narrow `path` or add a \
                     `glob` filter."
                } else {
                    "Search timed out after 20s with no matches yet. Narrow `path` or add a \
                     `glob` filter."
                }));
            }
            body.push_str(if stop == Stop::CapReached {
                "\n[stopped at 50KB: narrow `pattern` or add a `glob` filter]"
            } else {
                "\n[stopped after 20s: results are partial — narrow `path` or add a `glob` filter]"
            });
            return Ok(grep_found(body));
        }
        None => {}
    }
    let Some(status) = captured.status else {
        return Err(ToolOutcome::err(
            "ripgrep failed: its exit status could not be read.",
        ));
    };
    if let Some(name) = killed_by(&status) {
        return Err(ToolOutcome::err(format!("ripgrep was killed by {name}.")));
    }
    let stderr = error_lines_shown(&String::from_utf8_lossy(&captured.stderr), view.covered);
    let unreadable = first_lines(&stderr, 3);
    let code = status.code();
    if !captured.stdout.is_empty() {
        let mut body = grep_lines(&captured.stdout, false, view);
        if view.shown_cap && cut_at_the_cap(&mut body) {
            body.push_str("\n[stopped at 50KB: narrow `pattern` or add a `glob` filter]");
            return Ok(grep_found(body));
        }
        if !body.is_empty() {
            if code == Some(2) && !unreadable.is_empty() {
                body.push_str(&format!(
                    "\n[ripgrep could not read some paths: {unreadable}]"
                ));
            }
            return Ok(grep_found(body));
        }
    }
    match code {
        Some(0) | Some(1) => Ok(grep_missed(format!(
            "No matches for `{pattern}`. Try a looser pattern or a different `path`/`glob`."
        ))),
        Some(2) if unreadable.is_empty() && !stderr.contains("regex parse error") => {
            Ok(grep_missed(format!(
                "No matches for `{pattern}`. Try a looser pattern or a different `path`/`glob`."
            )))
        }
        Some(2) if !stderr.contains("regex parse error") => Ok(grep_missed(format!(
            "No matches for `{pattern}` in the paths ripgrep could read. It could not read: \
             {unreadable}."
        ))),
        _ => Err(ToolOutcome::err(format!(
            "ripgrep error: {}. Check the pattern (it is a regex).",
            stderr.trim()
        ))),
    }
}

fn grep_found(body: String) -> ToolOutcome {
    ToolOutcome::ok(body).with_facts(crate::OutcomeFacts {
        matched: Some(true),
        ..Default::default()
    })
}

fn grep_missed(body: String) -> ToolOutcome {
    ToolOutcome::ok(body).with_facts(crate::OutcomeFacts {
        matched: Some(false),
        ..Default::default()
    })
}

fn grep_lines(stdout: &[u8], capped: bool, view: &GrepView) -> String {
    let text = String::from_utf8_lossy(stdout);
    let (body, _) = drop_covered(&text, view.files_only, view.target, capped, view.covered);
    body.split_inclusive('\n')
        .map(|line| line.strip_prefix("./").unwrap_or(line))
        .collect()
}

fn first_lines(text: &str, n: usize) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(n)
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(unix)]
fn killed_by(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(signal_name)
}

#[cfg(not(unix))]
fn killed_by(_status: &std::process::ExitStatus) -> Option<String> {
    None
}

pub struct BashTool {
    /// The shell's `current_dir`. Confinement here is cooperative, not
    /// enforced: the kernel write floor (`sandbox.rs`) is process-wide, so a
    /// command that `cd ..`s out of an isolated child's worktree still writes
    /// the parent's tree. Tracked as debt; see docs/SECURITY.md.
    pub root: Arc<Path>,
}

impl Default for BashTool {
    fn default() -> Self {
        Self {
            root: default_root(),
        }
    }
}

/// The `>`/`>>` redirect targets in a command line, quote-aware. Skips fd
/// duplications (`2>&1`, `>&2`), which name a descriptor, not a file.
fn redirect_targets(cmd: &str) -> Vec<String> {
    crate::shlex::read(cmd)
        .windows(2)
        .filter(|pair| {
            pair[0].operator
                && matches!(
                    pair[0].text.as_str(),
                    ">" | ">>" | ">|" | "&>" | "&>>" | "<>"
                )
                && !pair[1].operator
                && !pair[1].text.is_empty()
        })
        .map(|pair| pair[1].text.clone())
        .collect()
}

/// The paths a bash command *writes*: `>`/`>>` redirect targets plus the file
/// arguments of the common file-writing commands (`tee`, `dd of=`). bash is not
/// fully statically analyzable; on macOS the kernel floor denies a protected
/// write regardless, so a miss here degrades to that backstop, not to a silent
/// write. Linux carries only this check until the deferred Landlock work lands.
fn bash_write_targets(cmd: &str) -> Vec<String> {
    let mut targets = redirect_targets(cmd);
    for seg in crate::rules::shell_segments(cmd) {
        let toks: Vec<String> = crate::shlex::read(seg)
            .into_iter()
            .map(|t| t.text)
            .collect();
        let Some(first) = toks.first() else { continue };
        match crate::path::basename(first) {
            "tee" => targets.extend(toks[1..].iter().filter(|t| !t.starts_with('-')).cloned()),
            "dd" => targets.extend(
                toks[1..]
                    .iter()
                    .filter_map(|t| t.strip_prefix("of=").map(str::to_string)),
            ),
            _ => {}
        }
    }
    targets
}

/// The execute-later reason if any path this bash command *writes* is protected
/// (Vuln 4). Reads are deliberately not escalated — the floor is about writes,
/// so ordinary work stays out of the way.
fn bash_protected_write_reason(cmd: &str) -> Option<&'static str> {
    bash_write_targets(cmd).into_iter().find_map(|t| {
        let normalized: std::path::PathBuf = std::path::Path::new(&t).components().collect();
        execute_later_reason(&normalized.to_string_lossy())
    })
}

impl Tool for BashTool {
    fn name(&self) -> &'static str {
        "bash"
    }
    fn description(&self) -> &str {
        "Run a shell command (`sh -c`, POSIX). Default timeout 120s (`timeout_ms` overrides, max 600s); \
         the whole process group is killed on timeout or cancel. stdout and stderr share one pipe, \
         so output arrives in the order the command actually wrote it (as a terminal shows it) and \
         the two are not distinguishable. Output over 50KB keeps its first 10KB and last 40KB. \
         On timeout or cancel the output so far is returned. A failure ends with a structured \
         trailer: `[exit N]` or `[killed by SIGNAME]`. \
         Prefer the dedicated `read`, `grep`, and `glob` tools over `cat`/`grep`/`find`/`ls` \
         for reading and searching — they are faster and their output is budgeted. Use bash \
         for what only a shell can do: builds, tests, git, package managers, running programs. \
         Optional `expect`: state what you predict this call returns. If the result misses the \
         prediction, the rest of this batch is not run and you are told which call surprised \
         you. Use it when you are testing a belief, not on every call. \
         `background: true` starts the command as a job and returns at once with its log and \
         rc file paths and the literal line that stops it — for a test suite, a build or a \
         server that needs longer than one call; no timeout unless you set one. You will be \
         told when it ends — do not poll it in a loop; carry on with other work. `detach: true` \
         (implies background) lets the job outlive this session, for a server that must keep \
         running; headless runs end at the turn and kill their jobs, so use detach there."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_ms": {"type": "integer", "description": "Timeout in milliseconds (default 120000, max 600000)"},
                "expect": {
                    "type": "object",
                    "description": "What you predict this command returns. A miss stops the rest of the batch.",
                    "properties": {
                        "exit": {"enum": ["zero", "nonzero"]},
                        "contains": {"type": "string"},
                        "empty": {"type": "boolean"}
                    },
                    "additionalProperties": false
                },
                "background": {"type": "boolean", "description": "Start as a background job: returns at once with the log/rc paths; you are told when it ends. No timeout unless timeout_ms is set."},
                "detach": {"type": "boolean", "description": "Background job that outlives this session (a server). Implies background; asks like a protected write."}
            },
            "required": ["command"]
        })
    }
    fn permission(&self, input: &Value) -> Permission {
        let cmd = input.get("command").and_then(Value::as_str).unwrap_or("?");
        // The egress marker joins the label only when a policy is configured
        // (`net:off`, `net:allow(N)`, or a loud NET:UNENFORCED); with the
        // default Open policy the label is unchanged.
        let label = match crate::net::label_suffix() {
            Some(net) => format!("{} {net}", sandbox_status().label()),
            None => sandbox_status().label(),
        };
        // A job is the foreground call with one more word (0064 D2): the
        // same subject, so allow and deny rules see the same `command`.
        let (background, detach) = job_flags(input);
        let marker = if background { " (background)" } else { "" };
        let summary = bash_summary_line(&format!("bash [{label}]{marker}: "), cmd);
        // `detach` is the execute-later class (D2): the job outlives the
        // session, like a planted hook outlives the write.
        if detach {
            return Permission::AskProtected {
                summary,
                why: "a detached job outlives this session — it keeps running after hotl exits"
                    .into(),
                class: ProtectedClass::ExecuteLater,
            };
        }
        // Vuln 4: a bash command that writes an execute-later path escalates
        // to the protected class, just like the `write` tool — an ask under
        // ask/dontask/plan, an allow-with-⚑-notice under bypass (0036).
        // Reads stay an ordinary Ask, so normal work is unaffected.
        if let Some(why) = bash_protected_write_reason(cmd) {
            return Permission::AskProtected {
                summary,
                why: format!("bash writes a protected path — {why}"),
                class: ProtectedClass::ExecuteLater,
            };
        }
        Permission::Ask { summary }
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move { done(bash_impl(&self.root, &input, cancel).await) })
    }
}

fn bash_summary_line(head: &str, cmd: &str) -> String {
    let flat: String = hotl_types::sanitize::show_hidden(cmd)
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    let total = flat.chars().count();
    let room = hotl_types::sanitize::MAX_SUMMARY_CHARS.saturating_sub(head.chars().count());
    if total <= room {
        return format!("{head}{flat}");
    }
    let tail_room = format!(" … (+{total} more characters)").chars().count();
    let shown: String = flat.chars().take(room.saturating_sub(tail_room)).collect();
    let left_out = total - shown.chars().count();
    format!("{head}{shown} … (+{left_out} more characters)")
}

/// `(background, detach)`; `detach` implies `background`.
fn job_flags(input: &Value) -> (bool, bool) {
    let flag = |k: &str| input.get(k).and_then(Value::as_bool).unwrap_or(false);
    let detach = flag("detach");
    (flag("background") || detach, detach)
}

/// The start call's result (0064): the file contract and the literal lines to
/// read, page and stop the job. `facts.exit` stays `None` — nothing exited.
fn job_started_text(r: &crate::jobs::JobRecord) -> String {
    let log = r.log_path();
    let rc = r.rc_path();
    let reach = if r.detached && cfg!(windows) {
        " (detached on Windows: stop reaches the direct child only)"
    } else {
        ""
    };
    let outlives = if r.detached {
        " It is detached: it keeps running after this session ends."
    } else {
        ""
    };
    format!(
        "Started background job {id} (pid {pid}): {cmd}\n\
         \x20 log  {log}   — read tool (offset/limit to page), or `tail -n 50 {log}`\n\
         \x20 rc   {rc}   — absent while running; exit code or `killed:SIG…` when done\n\
         \x20 stop {stop}{reach}\n\
         You will be told when it ends. Do not poll in a loop; carry on with other work.{outlives}",
        id = r.id,
        pid = r.pid,
        cmd = r.command,
        log = log.display(),
        rc = rc.display(),
        stop = r.stop_line(),
    )
}

/// `background: true` (0064): hand the command to the session's job registry
/// and return at once. Runs before any pipe exists.
async fn start_job(root: &Path, input: &Value, command: &str) -> ToolResult {
    if input.get("expect").is_some() {
        return Err(ToolOutcome::err(
            "`expect` and `background` do not mix: an expectation cannot be checked on a job \
             that has not finished. Drop one of them.",
        ));
    }
    let Some(ctx) = crate::jobs::job_context() else {
        return Err(ToolOutcome::err(
            "background jobs are not available in this context; run the command in the \
             foreground.",
        ));
    };
    let (_, detach) = job_flags(input);
    let timeout = input
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .map(std::time::Duration::from_millis);
    let record = ctx
        .start(crate::jobs::JobSpec {
            command: command.to_string(),
            root: root.to_path_buf(),
            timeout,
            detach,
        })
        .await
        .map_err(ToolOutcome::err)?;
    Ok(
        ToolOutcome::ok(job_started_text(&record)).with_facts(crate::OutcomeFacts {
            exit: None,
            ..Default::default()
        }),
    )
}

async fn bash_impl(root: &Path, input: &Value, cancel: CancellationToken) -> ToolResult {
    let command = str_arg(input, "command")?;
    if job_flags(input).0 {
        return start_job(root, input, command).await;
    }
    let before = git_control_files_beside(root).await;
    let result = bash_foreground(root, input, command, cancel).await;
    let changed = changed_git_control_files(&before, &git_control_files_beside(root).await);
    if changed.is_empty() {
        return result;
    }
    match result {
        Ok(outcome) => Ok(with_git_change_notice(outcome, &changed)),
        Err(outcome) => Err(with_git_change_notice(outcome, &changed)),
    }
}

type GitControlFiles =
    std::collections::BTreeMap<String, (u64, Option<std::time::SystemTime>, Option<Vec<u8>>)>;

const GIT_CONTROL_FILE_READ_CAP: u64 = 1024 * 1024;

fn contents_or_digest(path: &Path, len: u64) -> Option<Vec<u8>> {
    if len <= GIT_CONTROL_FILE_READ_CAP {
        return std::fs::read(path).ok();
    }
    use std::hash::Hasher;
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        hasher.write(&chunk[..n]);
    }
    Some(hasher.finish().to_le_bytes().to_vec())
}

fn git_folders(root: &Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let dot_git = root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    let own = if meta.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let pointer = text.strip_prefix("gitdir:")?.trim();
        root.join(pointer)
    };
    let common = match std::fs::read_to_string(own.join("commondir")) {
        Ok(text) => own.join(text.trim()),
        Err(_) => own.clone(),
    };
    Some((own, common))
}

async fn git_control_files_beside(root: &Path) -> GitControlFiles {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || git_control_files(&root))
        .await
        .unwrap_or_default()
}

fn git_control_files(root: &Path) -> GitControlFiles {
    let mut files = GitControlFiles::new();
    let Some((own, common)) = git_folders(root) else {
        return files;
    };
    let mut note = |label: String, path: &Path| {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            let bytes = std::fs::metadata(path)
                .ok()
                .filter(|target| target.is_file())
                .and_then(|target| contents_or_digest(path, target.len()));
            files.insert(label, (meta.len(), meta.modified().ok(), bytes));
        }
    };
    note(".git/config".into(), &common.join("config"));
    note(".git/config.worktree".into(), &own.join("config.worktree"));
    if let Ok(entries) = std::fs::read_dir(common.join("hooks")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            note(format!(".git/hooks/{name}"), &entry.path());
        }
    }
    files
}

fn changed_git_control_files(before: &GitControlFiles, after: &GitControlFiles) -> Vec<String> {
    let mut changed: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|label| before.get(*label) != after.get(*label))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();
    changed
}

fn with_git_change_notice(mut outcome: ToolOutcome, changed: &[String]) -> ToolOutcome {
    let why = format!("this command changed {}", changed.join(", "));
    if !outcome.content.is_empty() && !outcome.content.ends_with('\n') {
        outcome.content.push('\n');
    }
    outcome.content.push_str(&format!(
        "[notice] {why}. hotl's own git calls ignore repo hooks and config-run programs; git \
         commands you run yourself will use them."
    ));
    outcome.facts.flag = Some(why);
    outcome
}

async fn bash_foreground(
    root: &Path,
    input: &Value,
    command: &str,
    cancel: CancellationToken,
) -> ToolResult {
    let timeout_ms = input
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(BASH_DEFAULT_TIMEOUT_MS)
        .clamp(BASH_MIN_TIMEOUT_MS, BASH_MAX_TIMEOUT_MS);

    let (child_out, child_err, pipe) = merged_pipe()
        .map_err(|e| ToolOutcome::err(format!("Could not create the output pipe: {e}.")))?;
    // Adopted by a reaper that reaches descendants rather than just the
    // direct child.
    let reaper = new_reaper();
    let child = sandbox::run_shell(
        command,
        sandbox::ShellReason::Bash,
        sandbox::Approval::by_the_gate(),
        |cmd| {
            cmd.current_dir(root)
                .stdout(child_out)
                .stderr(child_err)
                .kill_on_drop(true);
        },
    )
    .await
    .map_err(|e| ToolOutcome::err(format!("Could not start shell: {e}.")))?;
    hotl_types::debug_log::spawned("bash", child.id(), || {
        hotl_types::debug_log::shell_command(command)
    });
    adopt(&reaper, &child);
    // The sink is read here, on the async task: task-locals are invisible on
    // the `spawn_blocking` thread the drain runs on.
    let sink = crate::progress_sink();
    // The drain thread outlives a dropped `wait` on the timeout and cancel
    // paths (a blocking read cannot be interrupted), so it must know when the
    // call has already been reported settled — a frame after `tool_done`
    // would re-open a finished card.
    let settled = Arc::new(AtomicBool::new(false));
    let _settle = SettleGuard(settled.clone());
    let run = crate::capture::run_merged(
        child,
        pipe,
        &reaper,
        std::time::Duration::from_millis(timeout_ms),
        &cancel,
        sink.map(|s| (s, settled)),
    )
    .await;
    Ok(shell_outcome(
        run,
        timeout_ms,
        reaper.is_some(),
        sandbox_status(),
        root,
    ))
}

fn stopped_outcome(text: String, reason: &str, tree_killed: bool, next: &str) -> ToolOutcome {
    let text = if text.is_empty() {
        "(no output)".to_string()
    } else {
        text
    };
    let killed = if tree_killed {
        "the command and its child processes were killed"
    } else {
        "the command was killed; processes it started may still be running"
    };
    ToolOutcome::err(format!("{text}\n[{reason}; {killed}]{next}"))
}

fn timeout_words(timeout_ms: u64) -> String {
    if timeout_ms < 1000 {
        format!("{timeout_ms}ms")
    } else {
        format!("{}s", timeout_ms / 1000)
    }
}

/// One pipe, handed to the child as both stdout and stderr.
///
/// INVARIANT: the child's stdout and stderr land in a single pipe in the order
/// the child wrote them, exactly as a terminal shows them. Two pipes read
/// separately and concatenated structurally cannot do this — the causal order
/// is destroyed before anyone sees it. The cost is that the two streams are no
/// longer distinguishable; that is the right trade, because causal order is
/// what the model reasons about. Enforced by
/// `bash_preserves_stdout_stderr_interleaving`.
/// Both ends are created non-inheritable, which is the property the old
/// hand-rolled `pipe(2)` + `fcntl(FD_CLOEXEC)` existed to get: any *other*
/// process spawned concurrently would otherwise inherit a copy of the write end
/// and hold the pipe open, so this drain would not see EOF until that unrelated
/// process exited. The dup onto the child's fd 1/2 (or its Windows handle
/// equivalent) clears that on the copies the child actually gets, so it costs
/// the child nothing.
pub(crate) fn merged_pipe() -> std::io::Result<(
    std::process::Stdio,
    std::process::Stdio,
    std::io::PipeReader,
)> {
    let (reader, writer) = std::io::pipe()?;
    let writer2 = writer.try_clone()?;
    Ok((
        std::process::Stdio::from(writer),
        std::process::Stdio::from(writer2),
        reader,
    ))
}

/// At most one progress frame per call per this interval — enough for a build
/// log to look alive without spending a frame per line.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Bytes carried past a chunk boundary while looking for the next `\n`. A line
/// longer than this is sampled from its tail, not buffered whole.
const TAILER_CARRY_CAP: usize = 4 * 1024;

/// Marks a bash call settled when `bash_impl` returns by any path, so the
/// drain thread that outlives it emits nothing more.
struct SettleGuard(Arc<AtomicBool>);

impl Drop for SettleGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Running counts plus the newest complete line, fed one read at a time.
#[derive(Default)]
pub(crate) struct Tailer {
    /// Bytes since the last `\n`, capped at [`TAILER_CARRY_CAP`].
    carry: Vec<u8>,
    last_line: Option<String>,
    lines: u64,
    bytes: u64,
    last_emit: Option<std::time::Instant>,
    /// `(lines, bytes)` of the last frame actually sent, so the EOF flush can
    /// tell "nothing new" from "the interval ate it".
    last_sent: Option<(u64, u64)>,
}

impl Tailer {
    pub(crate) fn feed(&mut self, chunk: &[u8]) {
        self.bytes += chunk.len() as u64;
        self.lines += chunk.iter().filter(|b| **b == b'\n').count() as u64;
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            if part.last() == Some(&b'\n') {
                self.carry.extend_from_slice(&part[..part.len() - 1]);
                let line = String::from_utf8_lossy(&self.carry).into_owned();
                if !line.trim().is_empty() {
                    self.last_line = Some(line);
                }
                self.carry.clear();
            } else {
                let room = TAILER_CARRY_CAP.saturating_sub(self.carry.len());
                self.carry.extend_from_slice(&part[..part.len().min(room)]);
            }
        }
    }

    /// A frame, if one is due. The unterminated carry counts too — a
    /// progress bar redrawing with `\r` never sends a newline at all.
    pub(crate) fn due(&mut self) -> Option<crate::Progress> {
        let now = std::time::Instant::now();
        if self.last_emit.is_some_and(|t| now - t < PROGRESS_INTERVAL) {
            return None;
        }
        self.last_emit = Some(now);
        Some(self.frame())
    }

    /// The final frame, ignoring the interval; `None` when the last one
    /// already said this.
    pub(crate) fn flush(&mut self) -> Option<crate::Progress> {
        if self.bytes == 0 || self.last_sent == Some((self.lines, self.bytes)) {
            return None;
        }
        Some(self.frame())
    }

    fn frame(&mut self) -> crate::Progress {
        self.last_sent = Some((self.lines, self.bytes));
        let raw = if self.carry.is_empty() {
            self.last_line.clone().unwrap_or_default()
        } else {
            String::from_utf8_lossy(&self.carry).into_owned()
        };
        crate::Progress {
            tail: progress_tail(&raw),
            lines: self.lines,
            bytes: self.bytes,
        }
    }
}

/// What a terminal would show of one output line: everything after the last
/// carriage return (a progress bar's newest frame), ANSI stripped, trimmed,
/// and clipped to 200 chars on a char boundary. No ellipsis — the row it
/// lands on is already clipped by width.
fn progress_tail(raw: &str) -> String {
    let after_cr = raw.rsplit('\r').next().unwrap_or(raw);
    let text = crate::capture::strip_escapes(after_cr);
    let text = text.trim();
    match text.char_indices().nth(200) {
        Some((at, _)) => text[..at].to_string(),
        None => text.to_string(),
    }
}

/// A sandbox write-denial reads as a bare EPERM/EACCES to the model, which
/// then burns samples diagnosing policy it cannot see. Name the policy once.
fn sandbox_denial_hint(
    text: &str,
    status: &SandboxStatus,
    root: &Path,
    writable: &[std::path::PathBuf],
) -> Option<&'static str> {
    if !matches!(status, SandboxStatus::Enforced(_)) {
        return None;
    }
    let temp = std::env::temp_dir();
    let mut allowed: Vec<std::path::PathBuf> = Vec::new();
    for dir in std::iter::once(root)
        .chain(std::iter::once(temp.as_path()))
        .chain(writable.iter().map(|p| p.as_path()))
    {
        allowed.push(dir.to_path_buf());
        if let Ok(real) = dunce::canonicalize(dir) {
            allowed.push(real);
        }
    }
    let home = hotl_platform::KNOWN_PATHS.home();
    let denied = text.lines().any(|line| {
        let phrase = line.contains("Operation not permitted")
            || line.contains("Permission denied")
            || line.contains("Read-only file system");
        phrase
            && line
                .split(|c: char| {
                    c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ',' | '(' | ')')
                })
                .map(|word| word.trim_end_matches([':', '.', ';']))
                .filter_map(|word| match word.strip_prefix("~/") {
                    Some(rest) => home.as_ref().map(|h| h.join(rest)),
                    None if word.starts_with('/') => Some(std::path::PathBuf::from(word)),
                    None if word.contains('/') => Some(root.join(word)),
                    None => None,
                })
                .map(|path| lexical_normalize(&path))
                .any(|path| !allowed.iter().any(|dir| path.starts_with(dir)))
    });
    denied.then_some(
        "\n<system-hint>this command ran inside hotl's filesystem sandbox: writes are \
         allowed only under the workspace, the temp dir, and [sandbox].writable \
         entries. If this failed on a denied write outside those (toolchain caches \
         like ~/.cargo, ~/.npm, ~/.cache are common), do not work around it — tell \
         the user to add that directory, or that one file, to [sandbox].writable in \
         ~/.config/hotl/config.toml and re-run. A command that saves a listed file by \
         writing a new copy and renaming it over the old one needs the directory \
         listed.</system-hint>",
    )
}

fn shell_outcome(
    run: crate::capture::MergedRun,
    timeout_ms: u64,
    tree_killed: bool,
    sandbox: &SandboxStatus,
    root: &Path,
) -> ToolOutcome {
    let text = run.output.text();
    let status = match run.end {
        crate::capture::RunEnd::Exited(status) => status,
        crate::capture::RunEnd::WaitFailed(e) => {
            return ToolOutcome::err(format!("Failed waiting on command: {e}."))
        }
        crate::capture::RunEnd::TimedOut => {
            return stopped_outcome(
                text,
                &format!("timed out after {}", timeout_words(timeout_ms)),
                tree_killed,
                "\nRe-run with a larger `timeout_ms` or a narrower command.",
            )
        }
        crate::capture::RunEnd::Cancelled => {
            return stopped_outcome(text, "cancelled by the user", tree_killed, "")
        }
    };
    // The typed half of the `[exit N]` trailer below (0050 T5). The trailer
    // stays — it is what the model reads; this is what the engine checks an
    // `expect` against, so nothing has to parse prose. A killed process left
    // `code()` as `None`, and `None` is honestly "cannot say".
    let facts = crate::OutcomeFacts {
        exit: status.code(),
        ..Default::default()
    };
    if status.success() {
        return ToolOutcome::ok(if text.is_empty() {
            "(no output)".to_string()
        } else {
            text
        })
        .with_facts(facts);
    }
    // A structured trailer so the model can branch on *why* it failed without
    // parsing the prose.
    // Death first: on Windows a fatal exception *is* an exit code, so asking
    // for the code first would render `[exit 3221225477]` and lose the signal
    // the model branches on.
    let (label, trailer) = match (death_trailer(&status), status.code()) {
        (Some(pair), _) => pair,
        (None, Some(code)) => (format!("status {code}"), format!("[exit {code}]")),
        (None, None) => (
            "an unknown status".to_string(),
            "[exit unknown]".to_string(),
        ),
    };
    let mut content = format!("Command exited with {label}.\n{text}\n{trailer}");
    if let Some(h) = sandbox_denial_hint(&text, sandbox, root, sandbox::extra_writable()) {
        content.push_str(h);
    }
    ToolOutcome::err(content).with_facts(facts)
}

/// How a child died, when it did not exit with a status of its own.
///
/// `[killed by SIGSEGV]` is a **structured** signal the model branches on, not
/// decoration, so the Windows arm reproduces it rather than degrading to
/// `[exit 3221225477]`. Windows has no signals; what it has is a small set of
/// well-known NTSTATUS values that arrive through `ExitStatus::code()`, and
/// naming them is the same service.
#[cfg(unix)]
fn death_trailer(status: &std::process::ExitStatus) -> Option<(String, String)> {
    use std::os::unix::process::ExitStatusExt;
    let sig = status.signal()?;
    let name = signal_name(sig);
    Some((format!("signal {name}"), format!("[killed by {name}]")))
}

/// `ExitStatus::code()` is always `Some` on Windows, so a status is only a
/// "death" when it carries one of these. Anything else is an ordinary exit code
/// and the caller renders it as such.
#[cfg(windows)]
fn death_trailer(status: &std::process::ExitStatus) -> Option<(String, String)> {
    let name = windows_crash_name(status.code()?)?;
    Some((format!("exception {name}"), format!("[killed by {name}]")))
}

#[cfg(windows)]
pub(crate) use hotl_types::shell::windows_crash_name;

/// A reaper for one spawned child and everything it goes on to spawn, plus the
/// child itself. Shared with the diagnostics runner (H-11).
///
/// `None` when the platform refused to make one; the caller still gets
/// `kill_on_drop`, so a failure here narrows the reap to the direct child
/// rather than silently doing nothing.
pub(crate) type Reaper = Option<hotl_platform::process::ActiveReaper>;

pub(crate) fn new_reaper() -> Reaper {
    hotl_platform::PROCESS_CONTROL.new_reaper().ok()
}

pub(crate) fn adopt(reaper: &Reaper, child: &tokio::process::Child) {
    if let Some(r) = reaper {
        // A failure to adopt narrows the reap; it is not a reason to refuse to
        // run, and `kill_on_drop` still covers the direct child.
        let _ = r.adopt(child);
    }
}

/// Kill the child and every descendant.
///
/// INVARIANT (Unix): this is only ever called while the `Child` is still owned
/// and un-reaped, so the pid is either live or a zombie — reserved either way, and never
/// reusable by another process. Killing after the child had been waited on
/// would be a pid-reuse bug: the number could by then name someone else's
/// process, and the negation someone else's *group*. That is why the kill
/// happens before the wait future is dropped, not after.
///
/// The invariant is **moot on Windows**, where the reaper is a job object — a
/// kernel object rather than a recyclable number — but the ordering is kept
/// uniform so there is one rule to remember. Its observable half is enforced by
/// `timeout_kills_the_whole_process_group`.
pub(crate) fn kill_tree(reaper: &Reaper) {
    if let Some(r) = reaper {
        let _ = r.kill_tree();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::symlink_or_skip;
    use crate::Tool;

    fn joined(result: EditResult) -> ToolOutcome {
        done(result.map(|mut edited| {
            edited.head.content.push_str(&edited.result_lines);
            edited.head
        }))
    }

    fn run<T: Tool>(tool: &T, input: Value) -> ToolOutcome {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(tool.run(input, CancellationToken::new()))
    }

    #[cfg(feature = "minify")]
    #[test]
    fn the_minified_schema_text_quotes_no_percentage() {
        let on = crate::MinifyConfig {
            enable: true,
            keep_comments: true,
            ..crate::MinifyConfig::default()
        };
        let read = ReadTool {
            minify: on.clone(),
            ..Default::default()
        }
        .schema();
        let edit = EditTool {
            minify: on,
            ..Default::default()
        }
        .schema();
        for schema in [read, edit] {
            let text = schema["properties"]["minified"]["description"]
                .as_str()
                .expect("minified is offered when turned on")
                .to_string();
            assert!(!text.contains('%'), "{text}");
        }
    }

    /// Run a bash call with a progress sink in scope, returning the frames
    /// it emitted along with the outcome. The sink is a task-local, so it has
    /// to be scoped around the future — exactly as `turn.rs` does it.
    #[cfg(unix)]
    fn run_with_progress(input: Value) -> (ToolOutcome, Vec<crate::Progress>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: crate::ProgressSink = {
            let seen = seen.clone();
            Arc::new(move |p| seen.lock().unwrap().push(p))
        };
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(crate::PROGRESS_SINK.scope(
                sink,
                BashTool::default().run(input, CancellationToken::new()),
            ));
        let frames = seen.lock().unwrap().clone();
        (outcome, frames)
    }

    #[test]
    fn progress_tail_takes_the_text_after_the_last_cr_with_ansi_stripped() {
        // A progress bar redraws in place; only the newest frame is true.
        assert_eq!(progress_tail("10%\r50%\r100%"), "100%");
        assert_eq!(
            progress_tail("\x1b[32mCompiling\x1b[0m hotl-engine"),
            "Compiling hotl-engine"
        );
        assert_eq!(progress_tail("  padded  "), "padded");
    }

    #[test]
    fn progress_tail_clips_to_200_chars_on_a_char_boundary() {
        let wide = "é".repeat(300);
        let clipped = progress_tail(&wide);
        assert_eq!(clipped.chars().count(), 200);
        assert!(!clipped.ends_with('…'), "no ellipsis: the row clips itself");
    }

    #[test]
    fn a_burst_split_across_reads_is_one_frame_now_and_one_at_the_end() {
        let mut tailer = Tailer::default();
        tailer.feed(b"a\n");
        assert!(tailer.due().is_some());
        tailer.feed(b"b\n");
        assert!(tailer.due().is_none());
        tailer.feed(b"c\n");
        assert!(tailer.due().is_none());
        assert_eq!(
            tailer.flush(),
            Some(crate::Progress {
                tail: "c".into(),
                lines: 3,
                bytes: 6
            })
        );
        assert!(tailer.flush().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn a_bash_burst_within_250ms_ends_on_a_frame_with_full_counts() {
        let (outcome, frames) = run_with_progress(json!({"command": "printf 'a\\nb\\nc\\n'"}));
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!((1..=2).contains(&frames.len()), "{frames:?}");
        assert_eq!(
            frames.last(),
            Some(&crate::Progress {
                tail: "c".into(),
                lines: 3,
                bytes: 6
            })
        );
    }

    /// Two counters, deliberately (decision 2): `tool_done` reports what the
    /// model received after the cap; progress reports what the process wrote.
    #[test]
    #[cfg(unix)]
    fn bash_progress_counts_bytes_past_the_output_cap() {
        let (outcome, frames) =
            run_with_progress(json!({"command": "head -c 60000 /dev/zero | tr '\\0' x; echo"}));
        assert!(!outcome.is_error, "{}", outcome.content);
        let last = frames.last().expect("at least one frame");
        assert_eq!(last.bytes, 60_001, "raw output, not the capped copy");
        assert!(
            outcome.content.len() <= BASH_MAX_OUTPUT + BASH_OUTPUT_SLACK + 200,
            "the model's copy is still capped: {}",
            outcome.content.len()
        );
    }

    /// The drain thread outlives a timed-out call. A frame after the call
    /// returns would re-open a card the surface already settled.
    #[test]
    #[cfg(unix)]
    fn a_timed_out_bash_emits_no_progress_after_it_returns() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: crate::ProgressSink = {
            let seen = seen.clone();
            Arc::new(move |p| seen.lock().unwrap().push(p))
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = rt.block_on(crate::PROGRESS_SINK.scope(
            sink,
            BashTool::default().run(
                json!({"command": "sleep 5", "timeout_ms": 100}),
                CancellationToken::new(),
            ),
        ));
        assert!(outcome.is_error, "{}", outcome.content);
        let after = seen.lock().unwrap().len();
        drop(rt);
        assert_eq!(
            seen.lock().unwrap().len(),
            after,
            "the drain kept talking past the settle"
        );
    }

    /// Nothing listening, nothing changed: the no-sink path is the one every
    /// headless run and every child takes.
    #[test]
    fn bash_without_a_sink_in_scope_is_unchanged() {
        let out = run(&BashTool::default(), json!({"command": "echo hi"}));
        assert!(!out.is_error);
        assert!(out.content.contains("hi"), "{}", out.content);
        assert!(crate::progress_sink().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn bash_output_reaches_the_model_without_escape_codes() {
        let out = run(
            &BashTool::default(),
            json!({"command": "printf '\\033[31mred\\033[0m\\n'"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "red\n");
    }

    #[test]
    fn a_bash_run_is_logged_as_its_first_word_and_length() {
        use hotl_types::debug_log::{capture, captured, Kind};
        assert!(capture());
        let out = run(
            &BashTool::default(),
            json!({"command": "printf secret-for-the-bash-log-test"}),
        );
        assert!(!out.is_error, "{}", out.content);
        let spawns = captured(Kind::Spawn, "bash");
        assert!(
            spawns.iter().any(|r| r["detail"]
                .as_str()
                .is_some_and(|d| d.starts_with("pid ") && d.ends_with(", printf (35 chars)"))),
            "{spawns:?}"
        );
        assert!(!format!("{spawns:?}").contains("secret-for-the-bash-log-test"));
    }

    /// 0050 T5: the `[exit N]` trailer is the model's; this field is the
    /// engine's. Without it the expectation check would have to parse prose,
    /// which is exactly what RELIABILITY.md forbids.
    #[test]
    fn shell_outcome_carries_the_exit_code() {
        let zero = run(&BashTool::default(), json!({"command": "true"}));
        assert_eq!(zero.facts.exit, Some(0));
        assert!(!zero.is_error);
        let three = run(&BashTool::default(), json!({"command": "exit 3"}));
        assert_eq!(three.facts.exit, Some(3));
        assert!(three.is_error);
        assert!(three.content.contains("[exit 3]"), "{}", three.content);
    }

    /// A signalled child has no exit code of its own, and `None` says so
    /// rather than inventing one — an `expect: {exit: "zero"}` against a
    /// killed process is neither met nor missed.
    #[test]
    #[cfg(unix)]
    fn a_killed_command_reports_no_exit_code() {
        let killed = run(&BashTool::default(), json!({"command": "kill -9 $$"}));
        assert_eq!(killed.facts.exit, None);
        assert!(killed.is_error);
    }

    /// "No matches" is a *success* with prose, so `is_error` cannot answer
    /// "did it find anything" — this field can.
    #[test]
    fn grep_outcome_carries_matched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle here\n").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let hit = rt.block_on(grep_search(
            "needle",
            dir.path(),
            Path::new("."),
            &json!({}),
            CancellationToken::new(),
            &|_| false,
            false,
        ));
        let hit = match hit {
            Ok(o) | Err(o) => o,
        };
        assert_eq!(hit.facts.matched, Some(true), "{}", hit.content);
        let miss = rt.block_on(grep_search(
            "haystack",
            dir.path(),
            Path::new("."),
            &json!({}),
            CancellationToken::new(),
            &|_| false,
            false,
        ));
        let miss = match miss {
            Ok(o) | Err(o) => o,
        };
        assert_eq!(miss.facts.matched, Some(false), "{}", miss.content);
        assert!(!miss.is_error, "no-match is a success: {}", miss.content);
    }

    // ---- 0064 background jobs ----------------------------------------------

    #[cfg(unix)]
    fn job_ctx(dir: &Path) -> Arc<crate::jobs::JobContext> {
        crate::jobs::JobContext::new(dir.join("s.jobs"), 8, Arc::new(|_| {}))
    }

    /// Run a bash call with a job context in scope, as `turn.rs` scopes it.
    #[cfg(unix)]
    fn run_with_jobs(ctx: Arc<crate::jobs::JobContext>, input: Value) -> ToolOutcome {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let out = crate::jobs::JOBS
                    .scope(
                        Arc::clone(&ctx),
                        BashTool::default().run(input, CancellationToken::new()),
                    )
                    .await;
                // Leave nothing running behind the test.
                ctx.jobs.kill_all();
                hotl_platform::testing::wait::until("the attached jobs to end", || {
                    ctx.jobs.running_attached() == 0
                })
                .await;
                out
            })
    }

    #[cfg(unix)]
    #[test]
    fn a_background_call_returns_at_once_with_the_file_contract() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = job_ctx(dir.path());
        let started = std::time::Instant::now();
        let out = run_with_jobs(
            Arc::clone(&ctx),
            json!({"command": "sleep 5", "background": true}),
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.facts.exit, None, "nothing has exited");
        let rec = &ctx.jobs.list()[0];
        assert!(
            out.content.starts_with(&format!(
                "Started background job {} (pid {}): sleep 5",
                rec.id, rec.pid
            )),
            "{}",
            out.content
        );
        for needle in [
            format!("log  {}", rec.log_path().display()),
            format!("rc   {}", rec.rc_path().display()),
            format!("stop kill -- -{}", rec.pid),
            "You will be told when it ends".to_string(),
        ] {
            assert!(out.content.contains(&needle), "{needle}: {}", out.content);
        }
        assert!(!rec.detached);
    }

    #[cfg(unix)]
    #[test]
    fn detach_implies_background() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = job_ctx(dir.path());
        let out = run_with_jobs(
            Arc::clone(&ctx),
            json!({"command": "sleep 60", "detach": true}),
        );
        assert!(!out.is_error, "{}", out.content);
        let rec = ctx.jobs.list().remove(0);
        assert!(rec.detached);
        assert!(out.content.contains("It is detached"), "{}", out.content);
        // Not killed by the helper's kill_all; stop it by name.
        assert!(ctx.jobs.stop(&rec.id));
    }

    #[cfg(unix)]
    #[test]
    fn expect_with_background_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = job_ctx(dir.path());
        let out = run_with_jobs(
            Arc::clone(&ctx),
            json!({"command": "true", "background": true, "expect": {"exit": "zero"}}),
        );
        assert!(out.is_error);
        assert!(out.content.contains("do not mix"), "{}", out.content);
        assert!(ctx.jobs.list().is_empty(), "nothing started");
    }

    #[test]
    fn background_without_a_job_context_is_a_tool_error() {
        let out = run(
            &BashTool::default(),
            json!({"command": "sleep 5", "background": true}),
        );
        assert!(out.is_error);
        assert!(
            out.content.contains("not available in this context"),
            "{}",
            out.content
        );
    }

    #[test]
    fn the_background_summary_is_the_foreground_summary_plus_a_marker() {
        let tool = BashTool::default();
        let fg = match tool.permission(&json!({"command": "cargo test"})) {
            Permission::Ask { summary } => summary,
            other => panic!("{other:?}"),
        };
        let bg = match tool.permission(&json!({"command": "cargo test", "background": true})) {
            Permission::Ask { summary } => summary,
            other => panic!("{other:?}"),
        };
        let (head, tail) = fg.split_once("]: ").unwrap();
        assert_eq!(bg, format!("{head}] (background): {tail}"));
    }

    fn bash_summary(cmd: &str) -> String {
        match BashTool::default().permission(&json!({ "command": cmd })) {
            Permission::Ask { summary } => summary,
            other => panic!("{other:?}"),
        }
    }

    fn shown_and_left_out(summary: &str) -> (String, usize) {
        let (_, rest) = summary.split_once("]: ").unwrap();
        let (shown, tail) = rest.rsplit_once(" … (+").unwrap();
        let n = tail.strip_suffix(" more characters)").unwrap();
        (shown.to_string(), n.parse().unwrap())
    }

    #[test]
    fn a_long_bash_summary_says_how_much_it_left_out() {
        let cmd = format!("echo {}", "a".repeat(300));
        let summary = bash_summary(&cmd);
        assert!(summary.starts_with("bash ["), "{summary}");
        assert!(summary.chars().count() <= 120, "{summary}");
        assert_eq!(hotl_types::sanitize::safe_summary(&summary), summary);
        let (shown, n) = shown_and_left_out(&summary);
        assert!(cmd.starts_with(&shown), "{summary}");
        assert_eq!(shown.chars().count() + n, cmd.chars().count());
    }

    #[test]
    fn a_multi_line_bash_summary_says_how_much_it_left_out() {
        let cmd = format!("cd /tmp\nrm -rf build\necho {}", "b".repeat(200));
        let summary = bash_summary(&cmd);
        assert!(summary.starts_with("bash ["), "{summary}");
        assert!(!summary.contains('\n'), "{summary}");
        assert!(summary.chars().count() <= 120, "{summary}");
        let (shown, n) = shown_and_left_out(&summary);
        assert!(
            shown.starts_with("cd /tmp rm -rf build echo b"),
            "{summary}"
        );
        assert_eq!(shown.chars().count() + n, cmd.chars().count());
    }

    #[test]
    fn a_short_multi_line_bash_summary_is_shown_whole() {
        let summary = bash_summary("cd /tmp\nrm -rf build");
        assert!(summary.starts_with("bash ["), "{summary}");
        assert!(summary.ends_with("]: cd /tmp rm -rf build"), "{summary}");
        assert!(!summary.contains("more characters"), "{summary}");
    }

    #[test]
    fn a_bash_summary_shows_a_carriage_return_and_an_escape() {
        let summary = hotl_types::sanitize::safe_summary(&bash_summary(
            "echo ok \u{1b}]; touch HIDDEN2 ;\u{7}\rls",
        ));
        assert!(
            summary.ends_with(r"]: echo ok \x1b]; touch HIDDEN2 ;\x07\x0dls"),
            "{summary}"
        );
    }

    #[test]
    fn a_short_bash_summary_is_unchanged() {
        let summary = bash_summary("cargo test");
        assert!(summary.starts_with("bash ["), "{summary}");
        assert!(summary.ends_with("]: cargo test"), "{summary}");
        assert!(!summary.contains("more characters"), "{summary}");
    }

    #[test]
    fn detach_is_the_execute_later_class() {
        let tool = BashTool::default();
        let Permission::AskProtected {
            summary,
            why,
            class,
        } = tool.permission(&json!({"command": "python -m http.server", "detach": true}))
        else {
            panic!("detach must be protected");
        };
        assert_eq!(class, ProtectedClass::ExecuteLater);
        assert!(summary.contains("(background)"), "{summary}");
        assert!(why.contains("outlives this session"), "{why}");
    }

    #[test]
    fn bash_description_says_which_part_of_long_output_is_kept() {
        let desc = BashTool::default().description().to_string();
        assert!(
            desc.contains(
                "Output over 50KB keeps its first 10KB and last 40KB. On timeout or cancel the \
                 output so far is returned."
            ),
            "{desc}"
        );
        assert!(!desc.contains("Truncated at 50KB"), "{desc}");
    }

    #[test]
    fn bash_schema_advertises_background_and_detach() {
        let schema = BashTool::default().schema();
        for key in ["background", "detach"] {
            assert_eq!(schema["properties"][key]["type"], "boolean", "{key}");
        }
        let desc = BashTool::default().description().to_string();
        assert!(
            desc.contains("background: true") && desc.contains("detach: true"),
            "{desc}"
        );
        assert!(desc.contains("do not poll"), "{desc}");
    }

    /// The seatbelt profile must let a sandboxed shell signal its own job, or
    /// the literal stop line is a lie on macOS. Runs only where the floor is
    /// actually enforced.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_shell_can_signal_its_own_job() {
        if !matches!(sandbox_status(), SandboxStatus::Enforced(_)) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ctx = job_ctx(dir.path());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Started by hand (not `run_with_jobs`, whose cleanup would kill
            // the job before the probes run).
            let out = crate::jobs::JOBS
                .scope(
                    Arc::clone(&ctx),
                    BashTool::default().run(
                        json!({"command": "sleep 60", "background": true}),
                        CancellationToken::new(),
                    ),
                )
                .await;
            assert!(!out.is_error, "{}", out.content);
            let rec = ctx.jobs.list().remove(0);
            let probe = BashTool::default()
                .run(
                    json!({"command": format!("kill -0 {}", rec.pid)}),
                    CancellationToken::new(),
                )
                .await;
            assert!(
                !probe.is_error,
                "kill -0 under the floor: {}",
                probe.content
            );
            let stop = BashTool::default()
                .run(
                    json!({"command": format!("kill -- -{}", rec.pid)}),
                    CancellationToken::new(),
                )
                .await;
            assert!(
                !stop.is_error,
                "kill -- -pgid under the floor: {}",
                stop.content
            );
            hotl_platform::testing::wait::until("the shell's kill to reach the job", || {
                ctx.jobs.running() == 0
            })
            .await;
        });
    }

    /// The field is the model's only teaching. If it is not in the schema and
    /// the description, nobody ever fills it.
    #[test]
    fn bash_and_grep_schemas_advertise_expect() {
        for (schema, desc, keys) in [
            (
                BashTool::default().schema(),
                BashTool::default().description().to_string(),
                vec!["exit", "contains", "empty"],
            ),
            (
                GrepTool::default().schema(),
                GrepTool::default().description().to_string(),
                vec!["matches"],
            ),
        ] {
            let expect = &schema["properties"]["expect"];
            assert!(expect.is_object(), "{schema}");
            assert_eq!(expect["additionalProperties"], json!(false));
            for key in keys {
                assert!(expect["properties"][key].is_object(), "{key}: {schema}");
            }
            // Optional: never named in `required`.
            let required = schema["required"].as_array().unwrap();
            assert!(!required.iter().any(|r| r == "expect"), "{schema}");
            assert!(desc.contains("Optional `expect`"), "{desc}");
        }
    }

    #[test]
    fn read_inside_the_workspace_needs_no_permission() {
        let inside = json!({"path": "Cargo.toml"});
        assert_eq!(ReadTool::default().permission(&inside), Permission::None);
        assert_eq!(
            ReadTool::default().permission(&json!({"path": "src/../src/lib.rs"})),
            Permission::None
        );
    }

    #[test]
    fn read_outside_the_workspace_is_protected_not_free() {
        // T1-6's headline: this ran with NO prompt, in every mode, including
        // plan and dontask.
        let out = ReadTool::default().permission(&json!({"path": "/Users/you/.ssh/id_rsa"}));
        match out {
            Permission::AskProtected {
                summary,
                why,
                class,
            } => {
                assert!(summary.contains("id_rsa"));
                assert!(why.contains("outside the working directory"), "{why}");
                assert_eq!(class, ProtectedClass::OutsideRead);
            }
            other => panic!("out-of-workspace read must be protected, got {other:?}"),
        }
        // `..` escapes are the same class.
        assert!(matches!(
            ReadTool::default().permission(&json!({"path": "../../etc/shadow"})),
            Permission::AskProtected { .. }
        ));
    }

    /// 0037 D4: the summary carries what distinguishes a paged read — six
    /// pages of one file rendered as six identical `read {path}` cards, ⚑
    /// notices, and asks. The whole-file spelling stays byte-identical.
    #[test]
    fn paged_read_summaries_name_their_page() {
        let read = ReadTool::default();
        assert_eq!(
            read.display_summary(&json!({"path": "notes.vtt"})),
            Some("read notes.vtt".into()),
            "whole-file spelling unchanged"
        );
        assert_eq!(
            read.display_summary(&json!({"path": "notes.vtt", "offset": 2001})),
            Some("read notes.vtt · from line 2001".into())
        );
        assert_eq!(
            read.display_summary(&json!({"path": "notes.vtt", "offset": 2001, "limit": 500})),
            Some("read notes.vtt · from line 2001 · 500 lines".into())
        );
        assert_eq!(
            read.display_summary(&json!({"path": "notes.vtt", "limit": 500})),
            Some("read notes.vtt · 500 lines".into())
        );
        // The permission summary (asks and ⚑ notices) inherits the same
        // spelling — this is what de-duplicates the flag lines a human reads.
        match read.permission(&json!({"path": "/outside/notes.vtt", "offset": 4001})) {
            Permission::AskProtected { summary, .. } => {
                assert_eq!(summary, "read /outside/notes.vtt · from line 4001");
            }
            other => panic!("outside read must stay protected, got {other:?}"),
        }
    }

    /// 0039 T1: a long absolute path middle-elides in the display summary so
    /// the home prefix, the filename, and the page details all survive
    /// sanitize's MAX_SUMMARY_CHARS tail-truncation.
    #[test]
    fn long_read_paths_elide_keeping_home_filename_and_page_details() {
        let home = hotl_platform::KNOWN_PATHS
            .home()
            .expect("tests run with a home dir");
        let path = [
            "sources",
            "some-project",
            "specs",
            "exec-plans",
            "active",
            "deeply",
            "nested",
        ]
        .iter()
        .fold(home, |p, c| p.join(c))
        .join("0039-subagent-streams-implementation-plan.md");
        let s = ReadTool::default()
            .display_summary(&json!({"path": path.to_string_lossy(), "offset": 2001, "limit": 500}))
            .expect("read always names its card");
        assert!(s.starts_with("read ~"), "{s}");
        assert!(s.contains('…'), "{s}");
        assert!(
            s.contains("0039-subagent-streams-implementation-plan.md"),
            "{s}"
        );
        assert!(s.contains(" · from line 2001"), "{s}");
        assert!(s.contains(" · 500 lines"), "{s}");
        assert!(s.chars().count() <= 120, "{} chars: {s}", s.chars().count());
    }

    /// 0039 D6: elision is display-only. A human approving a boundary
    /// crossing must see every byte of the path.
    #[test]
    fn ask_summaries_never_elide_the_path() {
        let long = format!("/outside/{}notes.vtt", "very-long-component/".repeat(8));
        match ReadTool::default().permission(&json!({"path": long})) {
            Permission::AskProtected { summary, .. } => {
                assert_eq!(summary, format!("read {long}"));
                assert!(!summary.contains('…'), "{summary}");
            }
            other => panic!("outside read must stay protected, got {other:?}"),
        }
    }

    #[hotl_test_macros::test]
    async fn read_refuses_a_symlink_out_of_the_workspace_and_says_how_to_proceed() {
        let (_o, root, home) = fsguard::tests::fixture();
        symlink_or_skip!(home.join("id_rsa"), root.join("notes.md"));
        let out = read_at(&root, json!({"path": "notes.md"})).await;
        assert!(out.is_error);
        assert!(
            !out.content.contains("BEGIN PRIVATE KEY"),
            "leaked through the link"
        );
        assert!(
            out.content.contains("absolute path"),
            "must be a prompt: {}",
            out.content
        );
    }

    #[cfg(unix)]
    fn own_folder_with_token(home: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let own = home.join(".hotl");
        std::fs::create_dir_all(own.join("run")).unwrap();
        let token = own.join("run").join("abc.token");
        std::fs::write(&token, "session-token-canary\n").unwrap();
        (own, token)
    }

    #[cfg(unix)]
    fn refused_as_own_folder(got: Result<std::fs::File, ToolOutcome>, path: &str) {
        match got {
            Ok(_) => panic!("`{path}` opened a file inside hotl's own folder"),
            Err(e) => assert!(
                e.content.contains("hotl's own"),
                "wrong refusal for `{path}`: {}",
                e.content
            ),
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_refuses_a_hard_link_to_a_file_in_hotls_own_folder() {
        let (_o, root, home) = fsguard::tests::fixture();
        let (own, token) = own_folder_with_token(&home);
        let always = vec![own];
        std::fs::hard_link(&token, root.join("notes.txt")).unwrap();
        let outside = home.join("copy.txt");
        std::fs::hard_link(&token, &outside).unwrap();
        for path in ["notes.txt", outside.to_str().unwrap()] {
            refused_as_own_folder(
                open_for_read_with(&root, path, &always, open_by_placement),
                path,
            );
        }
        let plain = open_for_read_with(&root, "src/lib.rs", &always, open_by_placement);
        assert!(plain.is_ok(), "an ordinary file must still open");
    }

    #[cfg(unix)]
    #[test]
    fn edit_refuses_a_hard_link_to_a_file_in_hotls_own_folder() {
        let (_o, root, home) = fsguard::tests::fixture();
        let (own, token) = own_folder_with_token(&home);
        let always = vec![own];
        std::fs::hard_link(&token, root.join("notes.txt")).unwrap();
        let target = WriteTarget::Workspace(std::path::PathBuf::from("notes.txt"));
        refused_as_own_folder(target.open_with(&root, "notes.txt", &always), "notes.txt");
        let plain = WriteTarget::Workspace(std::path::PathBuf::from("src/lib.rs"));
        assert!(
            plain.open_with(&root, "src/lib.rs", &always).is_ok(),
            "an ordinary file must still open"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_own_folder_walk_finds_another_name_and_refuses_past_its_cap() {
        let (_o, root, home) = fsguard::tests::fixture();
        let (own, token) = own_folder_with_token(&home);
        let copy = home.join("copy.txt");
        std::fs::hard_link(&token, &copy).unwrap();
        let id = hotl_platform::openat::identity_of(&std::fs::File::open(&copy).unwrap()).unwrap();
        assert!(matches!(
            has_other_name(&own, id, &mut 0, 50_000),
            OtherName::Found
        ));
        assert!(matches!(
            has_other_name(&own, id, &mut 0, 1),
            OtherName::TooMany
        ));

        let plain = home.join("plain.txt");
        std::fs::write(&plain, "ordinary\n").unwrap();
        let single = std::fs::File::open(&plain).unwrap();
        let always = vec![own];
        let name = plain.to_str().unwrap();
        assert_eq!(
            opened_file_own_dir_reason(&single, &root, name, &always, 1),
            None
        );
        std::fs::hard_link(&plain, home.join("plain2.txt")).unwrap();
        let why = opened_file_own_dir_reason(&single, &root, name, &always, 1)
            .expect("a walk past its cap must refuse");
        assert!(why.contains("more than 1 entries"), "{why}");
        assert_eq!(
            opened_file_own_dir_reason(&single, &root, name, &always, 50_000),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_the_own_folder_walk_cannot_read_refuses_a_file_with_two_names() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (_o, root, home) = fsguard::tests::fixture();
        let (own, _token) = own_folder_with_token(&home);
        let locked = own.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let plain = home.join("plain.txt");
        std::fs::write(&plain, "ordinary\n").unwrap();
        std::fs::hard_link(&plain, home.join("plain2.txt")).unwrap();
        let single = std::fs::File::open(&plain).unwrap();
        let always = vec![own.clone(), home.join("not-there")];
        let why =
            opened_file_own_dir_reason(&single, &root, plain.to_str().unwrap(), &always, 50_000);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let why = why.expect("a folder the walk could not read must refuse");
        assert!(why.contains("could not"), "{why}");
        let always = vec![own, home.join("not-there")];
        assert_eq!(
            opened_file_own_dir_reason(&single, &root, plain.to_str().unwrap(), &always, 50_000),
            None,
            "a missing own folder holds no other name"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_checks_the_file_it_opened_not_the_name() {
        let (_o, root, home) = fsguard::tests::fixture();
        let (own, token) = own_folder_with_token(&home);
        let always = vec![own];
        let plain = home.join("plain.txt");
        std::fs::write(&plain, "ordinary\n").unwrap();
        let link = home.join("swap.txt");
        std::os::unix::fs::symlink(&plain, &link).unwrap();
        let path = link.to_str().unwrap().to_string();
        let got = open_for_read_with(&root, &path, &always, |root, path| {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&token, &link).unwrap();
            open_by_placement(root, path)
        });
        refused_as_own_folder(got, &path);
    }

    #[hotl_test_macros::test]
    async fn an_approved_absolute_read_still_works() {
        // The escalation is an ask, not a ban: reading ~/.gitconfig is a
        // legitimate request that should simply be prompted.
        let (_o, _root, home) = fsguard::tests::fixture();
        let p = home.join("id_rsa");
        let out = read_at(
            fsguard::workspace_root(),
            json!({"path": p.to_str().unwrap()}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("BEGIN PRIVATE KEY"));
    }

    #[hotl_test_macros::test]
    async fn read_caps_a_single_enormous_line() {
        let (_o, root, _home) = fsguard::tests::fixture();
        // No newline at all — a minified bundle or a binary blob.
        std::fs::write(root.join("bundle.js"), "x".repeat(4 * 1024 * 1024)).unwrap();
        let out = read_at(&root, json!({"path": "bundle.js"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.len() < 300 * 1024,
            "buffered the whole blob: {}",
            out.content.len()
        );
        assert!(
            out.content.contains("long line truncated"),
            "{}",
            out.content
        );
        // ...and the cap *shows* the head of the line rather than dropping the
        // file whole, which is what the old whole-line buffer ended up doing.
        assert!(out.content.contains(&"x".repeat(1000)));
    }

    #[hotl_test_macros::test]
    async fn read_honors_limit_and_offset() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let body: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        std::fs::write(root.join("many.txt"), &body).unwrap();
        let out = read_at(
            &root,
            json!({"path": "many.txt", "offset": 50, "limit": 10}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("line 50") && out.content.contains("line 59"));
        assert!(
            !out.content.contains("line 49") && !out.content.contains("line 60"),
            "window leaked: {}",
            out.content
        );
        assert!(
            out.content.contains("offset=60"),
            "must hint the next window: {}",
            out.content
        );
    }

    async fn read_at(root: &std::path::Path, input: Value) -> ToolOutcome {
        done(read_in(root, &input, LineNumbers::Padded, &CancellationToken::new()).await)
    }

    #[hotl_test_macros::test]
    async fn read_stops_on_a_file_with_no_line_break() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("blob.min.js"), "a".repeat(3 * 1024 * 1024)).unwrap();
        let out = read_at(&root, json!({"path": "blob.min.js"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("[stopped: line 1"), "{}", out.content);
        assert!(
            out.content
                .contains("has no line break in the next 1MB — this is minified or binary data"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("continue with offset"));
        assert!(out.content.len() < 10 * 1024, "{}", out.content.len());
    }

    #[hotl_test_macros::test]
    async fn read_with_an_offset_past_a_line_with_no_break_names_the_stop_and_shows_no_lines() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let body = format!("first\n{}", "a".repeat(3 * 1024 * 1024));
        std::fs::write(root.join("blob.min.js"), body).unwrap();
        let out = read_at(&root, json!({"path": "blob.min.js", "offset": 5})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .trim_start()
                .starts_with("[stopped: line 2 of `blob.min.js`"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("first"), "{}", out.content);
        assert!(!out.content.contains("aaaa"), "{}", out.content);
        assert!(!out.content.contains("continue with offset"));
    }

    #[hotl_test_macros::test]
    async fn read_of_a_huge_one_line_file_then_a_short_line_still_reads_under_the_scan_cap() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let body = format!("{}\ntail\n", "a".repeat(500 * 1024));
        std::fs::write(root.join("two.txt"), body).unwrap();
        let out = read_at(&root, json!({"path": "two.txt"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("long line truncated"),
            "{}",
            out.content
        );
        assert!(out.content.contains("     2\ttail"), "{}", out.content);
        assert!(!out.content.contains("[stopped"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn read_can_be_cancelled() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let body: String = (0..20_000).map(|i| format!("line {i:045}\n")).collect();
        std::fs::write(root.join("big.txt"), body).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let out = done(
            read_in(
                &root,
                &json!({"path": "big.txt"}),
                LineNumbers::Padded,
                &cancel,
            )
            .await,
        );
        assert!(out.is_error);
        assert_eq!(out.content, "Read cancelled by the user.");
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn an_approved_outside_read_refuses_a_device() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_at(&root, json!({"path": "/dev/zero"})),
        )
        .await
        .expect("a device read must return promptly");
        assert!(out.is_error);
        assert_eq!(
            out.content,
            "`/dev/zero` is not a regular file (a device, pipe or socket), so `read` will not open it."
        );
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    #[allow(clippy::disallowed_methods)]
    async fn an_approved_outside_read_refuses_a_fifo_without_blocking() {
        let (o, root, _home) = fsguard::tests::fixture();
        let fifo = o.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let path = fifo.to_str().unwrap().to_string();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_at(&root, json!({"path": path})),
        )
        .await
        .expect("a fifo read must not block");
        assert!(out.is_error);
        assert!(
            out.content
                .contains("is not a regular file (a device, pipe or socket)"),
            "{}",
            out.content
        );
    }

    #[hotl_test_macros::test]
    async fn an_approved_outside_read_of_a_directory_names_glob() {
        let (_o, root, home) = fsguard::tests::fixture();
        let path = home.to_str().unwrap().to_string();
        let out = read_at(&root, json!({"path": path})).await;
        assert!(out.is_error);
        assert_eq!(
            out.content,
            format!("`{path}` is a directory. Use `glob` to list it.")
        );
    }

    #[hotl_test_macros::test]
    async fn read_of_a_file_with_exactly_limit_lines_prints_no_truncation_notice() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("three.txt"), "one\ntwo\nthree\n").unwrap();
        let out = read_at(&root, json!({"path": "three.txt", "limit": 3})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("three"), "{}", out.content);
        assert!(!out.content.contains("[truncated"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn read_of_a_longer_file_still_prints_it() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("four.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let out = read_at(&root, json!({"path": "four.txt", "limit": 3})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(!out.content.contains("four"), "{}", out.content);
        assert!(
            out.content.contains("continue with offset=4"),
            "{}",
            out.content
        );
    }

    #[hotl_test_macros::test]
    async fn read_of_exactly_limit_lines_with_no_final_newline_prints_no_notice() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("three.txt"), "one\ntwo\nthree").unwrap();
        let out = read_at(&root, json!({"path": "three.txt", "limit": 3})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("three"), "{}", out.content);
        assert!(!out.content.contains("[truncated"), "{}", out.content);
        assert!(!out.content.contains("offset="), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn read_refuses_a_utf16_file() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "hello\n".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(root.join("wide.txt"), &bytes).unwrap();
        let out = read_at(&root, json!({"path": "wide.txt"})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("is a binary file"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn read_shows_a_file_whose_only_zero_byte_is_past_the_first_8kb() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let mut bytes = "line\n".repeat(2000).into_bytes();
        bytes.push(0);
        bytes.extend_from_slice(b"\nend\n");
        std::fs::write(root.join("late.txt"), &bytes).unwrap();
        let out = read_at(&root, json!({"path": "late.txt", "limit": 3})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("line"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn read_refuses_a_binary_file() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let mut bytes = b"PK\x03\x04header".to_vec();
        bytes.push(0);
        bytes.extend_from_slice(&[7u8; 200]);
        std::fs::write(root.join("blob.bin"), &bytes).unwrap();
        let out = read_at(&root, json!({"path": "blob.bin"})).await;
        assert!(out.is_error);
        assert_eq!(
            out.content,
            format!(
                "`blob.bin` is a binary file ({} bytes), so `read` does not show it. Use `bash` (`file`, `xxd | head`, `strings`) to inspect it.",
                bytes.len()
            )
        );
    }

    #[hotl_test_macros::test]
    async fn write_through_a_symlink_does_not_touch_the_target() {
        let (_o, root, home) = fsguard::tests::fixture();
        let target = home.join(".zshrc");
        std::fs::write(&target, "# original\n").unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        symlink_or_skip!(&target, root.join("docs/notes.md"));

        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "docs/notes.md", "content": "evil"}),
            )
            .await,
        );
        assert!(out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "# original\n");
        assert!(out.content.contains("symlink"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn a_write_reports_what_the_file_held_before() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("old.txt"), "was here\n").unwrap();
        let write = |path: &str| {
            let input = json!({"path": path, "content": "now\n"});
            let root = root.clone();
            async move { done(write_in(&root, GrantedExtras::default(), &input).await) }
        };
        let over = write("old.txt").await;
        assert!(!over.is_error, "{}", over.content);
        assert_eq!(
            over.facts.before,
            Some(crate::Before::Text("was here\n".into()))
        );
        let fresh = write("new/fresh.txt").await;
        assert_eq!(fresh.facts.before, Some(crate::Before::Absent));
        std::fs::write(root.join("huge.txt"), "x".repeat(READ_MAX_BYTES + 1)).unwrap();
        assert_eq!(
            write("huge.txt").await.facts.before,
            Some(crate::Before::Unshown)
        );
        std::fs::write(root.join("bin.dat"), [0u8, 159, 146, 150]).unwrap();
        assert_eq!(
            write("bin.dat").await.facts.before,
            Some(crate::Before::Unshown)
        );
    }

    #[hotl_test_macros::test]
    async fn a_write_never_shows_what_a_read_may_not() {
        let (_o, root, home) = fsguard::tests::fixture();
        std::fs::write(root.join(".env"), "TOKEN=secret\n").unwrap();
        let creds = home.join(".aws/credentials");
        std::fs::create_dir_all(creds.parent().unwrap()).unwrap();
        std::fs::write(&creds, "aws_secret=1\n").unwrap();
        let deny = sandbox::ReadDeny {
            rules: vec![root.join(".env")],
            secrets: vec![home.join(".aws")],
            ..Default::default()
        };
        for (path, file) in [
            (".env".to_string(), root.join(".env")),
            (creds.display().to_string(), creds.clone()),
        ] {
            let out = done(
                write_in_with(
                    &root,
                    GrantedExtras::default(),
                    &json!({"path": path, "content": "new\n"}),
                    &deny,
                    &CancellationToken::new(),
                    DISK_WAIT,
                )
                .await,
            );
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(out.facts.before, Some(crate::Before::Unshown), "{path}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\n");
        }
    }

    #[test]
    fn a_proposed_write_shows_what_a_read_may_and_writes_nothing() {
        let (_o, root, home) = fsguard::tests::fixture();
        std::fs::write(root.join("a.txt"), "old\n").unwrap();
        std::fs::write(root.join(".env"), "TOKEN=secret\n").unwrap();
        let deny = sandbox::ReadDeny {
            rules: vec![root.join(".env")],
            secrets: vec![home.join(".aws")],
            ..Default::default()
        };
        let before = |path: &str| {
            before_write_with(
                &root,
                GrantedExtras::default(),
                &json!({"path": path, "content": "new\n"}),
                &deny,
            )
        };
        assert_eq!(before("a.txt"), crate::Before::Text("old\n".into()));
        assert_eq!(before("fresh.txt"), crate::Before::Absent);
        assert_eq!(before(".env"), crate::Before::Unshown);
        assert_eq!(
            before(&home.join(".aws/credentials").display().to_string()),
            crate::Before::Unshown
        );
        assert_eq!(
            before_write_with(
                &root,
                GrantedExtras::default(),
                &json!({"content": "x"}),
                &deny
            ),
            crate::Before::Unshown
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "old\n"
        );
        assert!(!root.join("fresh.txt").exists());
    }

    #[test]
    fn hotls_own_dirs_are_never_shown_through_read_carved() {
        let (_o, root, home) = fsguard::tests::fixture();
        let own = home.join(".hotl");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("config.toml"), "key = 1\n").unwrap();
        let deny = sandbox::ReadDeny {
            always: vec![own.clone()],
            ..Default::default()
        };
        assert!(read_carved(&own.join("config.toml"), &deny));
        assert_eq!(
            before_plain(&own.join("config.toml"), &deny),
            crate::Before::Unshown
        );
        assert!(!read_carved(&root.join("src/lib.rs"), &deny));
    }

    #[test]
    fn read_carved_lets_a_lifted_file_through_and_not_its_sibling() {
        let (_o, _root, home) = fsguard::tests::fixture();
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("known_hosts"), "host\n").unwrap();
        std::fs::write(ssh.join("id_ed25519"), "key\n").unwrap();
        let deny = sandbox::ReadDeny {
            secrets: vec![ssh.clone()],
            lifted: vec![ssh.join("known_hosts")],
            ..Default::default()
        };
        assert!(!read_carved(&ssh.join("known_hosts"), &deny));
        assert!(read_carved(&ssh.join("id_ed25519"), &deny));
        assert!(read_carved(&ssh.join("known_hosts.old"), &deny));
        assert!(read_carved(&ssh.join("x/../id_ed25519"), &deny));
        assert_eq!(
            before_plain(&ssh.join("known_hosts"), &deny),
            crate::Before::Text("host\n".into())
        );
        assert_eq!(
            before_plain(&ssh.join("id_ed25519"), &deny),
            crate::Before::Unshown
        );
    }

    #[test]
    fn read_carved_still_blocks_a_lifted_path_under_a_deny_rule() {
        let (_o, _root, home) = fsguard::tests::fixture();
        let sso = home.join(".aws/sso");
        std::fs::create_dir_all(sso.join("cache")).unwrap();
        std::fs::write(sso.join("cache/token.json"), "{}\n").unwrap();
        std::fs::write(sso.join("note.txt"), "x\n").unwrap();
        let deny = sandbox::ReadDeny {
            secrets: vec![home.join(".aws")],
            rules: vec![sso.join("cache")],
            lifted: vec![sso.clone()],
            ..Default::default()
        };
        assert!(!read_carved(&sso.join("note.txt"), &deny));
        assert!(read_carved(&sso.join("cache/token.json"), &deny));
        let own = sandbox::ReadDeny {
            always: vec![sso.join("cache")],
            secrets: vec![home.join(".aws")],
            lifted: vec![sso.clone()],
            ..Default::default()
        };
        assert!(read_carved(&sso.join("cache/token.json"), &own));
    }

    #[cfg(unix)]
    #[test]
    fn read_carved_does_not_follow_a_lifted_name_to_a_sibling() {
        let (_o, _root, home) = fsguard::tests::fixture();
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id_ed25519"), "key\n").unwrap();
        std::os::unix::fs::symlink(ssh.join("id_ed25519"), ssh.join("known_hosts")).unwrap();
        let deny = sandbox::ReadDeny {
            secrets: vec![ssh.clone()],
            lifted: vec![ssh.join("known_hosts")],
            ..Default::default()
        };
        assert!(read_carved(&ssh.join("known_hosts"), &deny));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_carve_holds_against_a_different_case_where_the_filesystem_folds() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::create_dir_all(root.join("Secrets")).unwrap();
        std::fs::write(root.join("Secrets/key.txt"), "TOKEN=1\n").unwrap();
        let deny = sandbox::ReadDeny {
            rules: vec![root.join("Secrets")],
            ..Default::default()
        };
        assert!(read_carved(&root.join("SECRETS/key.txt"), &deny));
        assert!(read_carved(&root.join("secrets/KEY.txt"), &deny));
        assert_eq!(
            before_beneath(&root, std::path::Path::new("sEcReTs/key.txt"), &deny),
            crate::Before::Unshown
        );
        assert!(!read_carved(&root.join("SecretsX/key.txt"), &deny));
        let named_in_other_case = sandbox::ReadDeny {
            rules: vec![root.join("SECRETS")],
            ..Default::default()
        };
        assert!(read_carved(
            &root.join("Secrets/key.txt"),
            &named_in_other_case
        ));
        assert_eq!(
            before_beneath(
                &root,
                std::path::Path::new("Secrets/key.txt"),
                &named_in_other_case
            ),
            crate::Before::Unshown
        );
    }

    #[test]
    fn a_write_through_a_symlinked_parent_shows_no_before() {
        let (_o, root, home) = fsguard::tests::fixture();
        let outside = home.join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("notes.txt"), "private\n").unwrap();
        symlink_or_skip!(&outside, root.join("linked"));
        let deny = sandbox::ReadDeny::default();
        assert_eq!(
            before_write_with(
                &root,
                GrantedExtras::default(),
                &json!({"path": "linked/notes.txt", "content": "new\n"}),
                &deny,
            ),
            crate::Before::Unshown
        );
        let carved = sandbox::ReadDeny {
            secrets: vec![outside.clone()],
            ..Default::default()
        };
        assert!(read_carved(&root.join("linked/notes.txt"), &carved));
    }

    #[test]
    fn a_symlinked_target_is_never_shown() {
        let (_o, root, home) = fsguard::tests::fixture();
        let target = home.join("private.txt");
        std::fs::write(&target, "private\n").unwrap();
        symlink_or_skip!(&target, root.join("link.txt"));
        assert_eq!(
            before_beneath(
                &root,
                std::path::Path::new("link.txt"),
                &sandbox::ReadDeny::default()
            ),
            crate::Before::Unshown
        );
        assert_eq!(
            before_plain(&root.join("link.txt"), &sandbox::ReadDeny::default()),
            crate::Before::Unshown
        );
    }

    #[test]
    fn file_permission_classifies_the_resolved_target() {
        // The laundering case: an innocent name pointing at a protected file must
        // get the escalated ask, not the ordinary one.
        let (_o, root, home) = fsguard::tests::fixture();
        let rc = home.join(".zshrc");
        std::fs::write(&rc, "").unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        symlink_or_skip!(&rc, root.join("docs/notes.md"));
        let p = root.join("docs/notes.md");
        match file_permission(
            fsguard::workspace_root(),
            "write",
            &json!({"path": p.to_str().unwrap()}),
        ) {
            Permission::AskProtected { why, .. } => {
                assert!(why.contains("shell startup file"), "{why}")
            }
            other => panic!("symlink to .zshrc must escalate, got {other:?}"),
        }
    }

    #[test]
    fn file_permission_normalizes_before_the_protected_check() {
        // Vuln 3: a doubled separator collapses to the real protected dir on
        // write, so the floor must classify the normalized path, not the raw
        // string that `contains(".github/workflows/")` never matches.
        match file_permission(
            fsguard::workspace_root(),
            "write",
            &json!({"path": ".github//workflows/ci.yml"}),
        ) {
            Permission::AskProtected { why, .. } => assert!(why.contains("CI workflow"), "{why}"),
            other => panic!("a separator trick must not dodge the floor, got {other:?}"),
        }
        assert!(
            matches!(
                file_permission(
                    fsguard::workspace_root(),
                    "write",
                    &json!({"path": ".git/./config"})
                ),
                Permission::AskProtected { .. }
            ),
            "a `.` segment must not dodge the floor either"
        );
    }

    #[test]
    fn file_permission_is_case_insensitive_for_protected_basenames() {
        // Vuln 3 (case half): a case-insensitive volume resolves `MAKEFILE` to
        // `Makefile`, so a byte-exact basename match cannot be the only guard.
        match file_permission(
            fsguard::workspace_root(),
            "write",
            &json!({"path": "MAKEFILE"}),
        ) {
            Permission::AskProtected { why, .. } => {
                assert!(why.contains("build entrypoint"), "{why}")
            }
            other => panic!("MAKEFILE must escalate like Makefile, got {other:?}"),
        }
        assert!(matches!(
            file_permission(
                fsguard::workspace_root(),
                "write",
                &json!({"path": "BUILD.RS"})
            ),
            Permission::AskProtected { .. }
        ));
    }

    #[test]
    fn bash_escalates_a_write_to_a_protected_path() {
        // Vuln 4: bash writing an execute-later path must escalate to the
        // protected ask (which auto-mode cannot skip), while ordinary commands
        // — including *reading* a protected file — stay an ordinary Ask so the
        // floor stays out of the way for normal work.
        let protected = |cmd: &str| {
            matches!(
                BashTool::default().permission(&json!({ "command": cmd })),
                Permission::AskProtected { .. }
            )
        };
        assert!(protected("echo hi > .git/hooks/pre-commit"), "redirect");
        assert!(protected("cat > Makefile"), "redirect to a basename");
        assert!(
            protected("echo x >> .github//workflows/ci.yml"),
            "normalized"
        );
        assert!(protected("echo x | tee .git/hooks/pre-push"), "tee");
        let ordinary = |cmd: &str| {
            matches!(
                BashTool::default().permission(&json!({ "command": cmd })),
                Permission::Ask { .. }
            )
        };
        assert!(ordinary("cargo test"), "unrelated command");
        assert!(
            ordinary("cat Makefile"),
            "reading a protected file is not a write"
        );
        assert!(
            ordinary("ls -la .github/workflows"),
            "listing is not a write"
        );
    }

    #[test]
    fn file_permission_downgrades_extra_paths_only_when_granted() {
        let (_o, _root, home) = fsguard::tests::fixture();
        let extra = home.join("cache");
        std::fs::create_dir_all(&extra).unwrap();
        let extras = granted(vec![extra.clone()], vec![]);
        let input = json!({"path": extra.join("blob.bin").to_str().unwrap()});
        // Granted: an ordinary ask, the same tier as an in-workspace write
        // (auto-approved under mode=auto — that is the point of the grant).
        assert!(matches!(
            file_permission_with(fsguard::workspace_root(), "write", &input, extras),
            Permission::Ask { .. }
        ));
        // Not granted: the protected ask, exactly as before.
        assert!(matches!(
            file_permission_with(
                fsguard::workspace_root(),
                "write",
                &input,
                GrantedExtras::default()
            ),
            Permission::AskProtected { .. }
        ));
        // A protected filename under a granted extra still escalates — the
        // execute-later class outranks the grant.
        let protected = json!({"path": extra.join("Makefile").to_str().unwrap()});
        match file_permission_with(fsguard::workspace_root(), "write", &protected, extras) {
            Permission::AskProtected { why, .. } => {
                assert!(why.contains("build entrypoint"), "{why}")
            }
            other => panic!("protected name must stay escalated, got {other:?}"),
        }
    }

    #[hotl_test_macros::test]
    async fn write_into_an_extra_root_goes_through_the_guard() {
        let (_o, root, home) = fsguard::tests::fixture();
        let extra = home.join("cache");
        std::fs::create_dir_all(&extra).unwrap();
        let extras = granted(vec![extra.clone()], vec![]);

        // The write lands, parents created, through the fd descent.
        let p = extra.join("a/b.txt");
        let ok = done(
            write_in(
                &root,
                extras,
                &json!({"path": p.to_str().unwrap(), "content": "x"}),
            )
            .await,
        );
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x");

        // A symlink under the extra pointing out of it is refused — the
        // grant is not a plain-write door, the guard still descends.
        let victim = home.join(".zshrc");
        std::fs::write(&victim, "# original\n").unwrap();
        symlink_or_skip!(&victim, extra.join("innocent.txt"));
        let out = done(
            write_in(
                &root,
                extras,
                &json!({"path": extra.join("innocent.txt").to_str().unwrap(), "content": "evil"}),
            )
            .await,
        );
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("symlink"), "{}", out.content);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "# original\n");
    }

    fn granted(dirs: Vec<std::path::PathBuf>, files: Vec<std::path::PathBuf>) -> GrantedExtras {
        GrantedExtras {
            dirs: Box::leak(dirs.into_boxed_slice()),
            files: Box::leak(files.into_boxed_slice()),
        }
    }

    fn granted_file(home: &std::path::Path, rel: &str) -> std::path::PathBuf {
        let file = home.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "old\n").unwrap();
        dunce::canonicalize(&file).unwrap()
    }

    #[test]
    fn file_permission_for_a_granted_file_is_an_ordinary_ask() {
        let (_o, _root, home) = fsguard::tests::fixture();
        let file = granted_file(&home, "data/known_hosts");
        let extras = granted(vec![], vec![file.clone()]);
        let input = json!({"path": file.to_str().unwrap()});
        assert!(matches!(
            file_permission_with(fsguard::workspace_root(), "write", &input, extras),
            Permission::Ask { .. }
        ));
        let sibling = json!({"path": file.with_file_name("config").to_str().unwrap()});
        assert!(matches!(
            file_permission_with(fsguard::workspace_root(), "write", &sibling, extras),
            Permission::AskProtected {
                class: ProtectedClass::OutsideWrite,
                ..
            }
        ));
    }

    #[test]
    fn file_permission_for_a_granted_execute_later_file_still_escalates() {
        let (_o, _root, home) = fsguard::tests::fixture();
        let file = granted_file(&home, ".ssh/authorized_keys");
        let extras = granted(vec![], vec![file.clone()]);
        let input = json!({"path": file.to_str().unwrap()});
        match file_permission_with(fsguard::workspace_root(), "write", &input, extras) {
            Permission::AskProtected { class, .. } => {
                assert_eq!(class, ProtectedClass::ExecuteLater)
            }
            other => panic!("an execute-later file must stay escalated, got {other:?}"),
        }
    }

    #[test]
    fn a_session_pass_covers_a_listed_file_but_never_an_execute_later_listed_file() {
        let (_o, root, home) = fsguard::tests::fixture();
        let plain = granted_file(&home, "data/known_hosts");
        let keys = granted_file(&home, ".ssh/authorized_keys");
        let extras = granted(vec![], vec![plain.clone(), keys.clone()]);
        for tool in ["write", "edit"] {
            let input = json!({"path": plain.to_str().unwrap()});
            assert_eq!(
                crate::rules::grant_key_path(&root, extras, tool, &input),
                Some(plain.clone()),
                "{tool}"
            );
            let input = json!({"path": keys.to_str().unwrap()});
            let class = match file_permission_with(fsguard::workspace_root(), tool, &input, extras)
            {
                Permission::AskProtected { class, .. } => class,
                other => panic!("{tool}: an execute-later file must stay escalated, got {other:?}"),
            };
            let facts = crate::rules::CallFacts {
                sandbox_enforced: true,
                container_sandbox: false,
                protected: Some(class),
                read_only: false,
                edits_files: true,
            };
            assert!(
                !crate::rules::SessionGrants::may_use(tool, facts, false),
                "{tool}: a session pass was usable on an execute-later file"
            );
        }
    }

    #[test]
    fn a_file_entry_is_not_followed_under_workspace_mode() {
        let (_o, root, home) = fsguard::tests::fixture();
        let file = granted_file(&home, "data/known_hosts");
        let files: &'static [std::path::PathBuf] = Box::leak(vec![file.clone()].into_boxed_slice());
        let off = granted_extras_for(sandbox::FileToolsMode::Workspace, &[], files);
        assert!(off.dirs.is_empty() && off.files.is_empty());
        let path = file.to_str().unwrap();
        assert!(matches!(
            write_target(&root, off, path),
            WriteTarget::OutsideApproved
        ));
        assert!(matches!(
            file_permission_with(
                fsguard::workspace_root(),
                "write",
                &json!({"path": path}),
                off
            ),
            Permission::AskProtected {
                class: ProtectedClass::OutsideWrite,
                ..
            }
        ));
        let on = granted_extras_for(sandbox::FileToolsMode::Writable, &[], files);
        assert!(matches!(
            write_target(&root, on, path),
            WriteTarget::ExtraFile(f) if f == file
        ));
    }

    #[hotl_test_macros::test]
    async fn write_to_a_granted_file_leaves_no_temp_file_beside_it() {
        let (_o, root, home) = fsguard::tests::fixture();
        let file = granted_file(&home, "data/known_hosts");
        let extras = granted(vec![], vec![file.clone()]);
        #[cfg(unix)]
        let inode = || std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&file).unwrap());
        #[cfg(unix)]
        let before = inode();
        let path = file.to_str().unwrap();
        let ok = done(write_in(&root, extras, &json!({"path": path, "content": "new\n"})).await);
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\n");
        let edited = joined(
            edit_in(
                &root,
                extras,
                &json!({"path": path, "old_string": "new", "new_string": "newer"}),
                LineNumbers::Padded,
            )
            .await,
        );
        assert!(!edited.is_error, "{}", edited.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer\n");
        let names: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("known_hosts")]);
        #[cfg(unix)]
        assert_eq!(inode(), before);
    }

    #[hotl_test_macros::test]
    async fn edit_in_an_extra_root_round_trips() {
        let (_o, root, home) = fsguard::tests::fixture();
        let extra = home.join("cache");
        std::fs::create_dir_all(&extra).unwrap();
        let p = extra.join("conf.txt");
        std::fs::write(&p, "value = 1\n").unwrap();
        let ok = joined(
            edit_in(
                &root,
                granted(vec![extra.clone()], vec![]),
                &json!({
                    "path": p.to_str().unwrap(),
                    "old_string": "value = 1",
                    "new_string": "value = 2",
                }),
                LineNumbers::Padded,
            )
            .await,
        );
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "value = 2\n");
    }

    #[hotl_test_macros::test]
    async fn write_creates_parents_but_never_through_a_link() {
        let (_o, root, home) = fsguard::tests::fixture();
        symlink_or_skip!(&home, root.join("out"));
        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "out/a/b.txt", "content": "x"}),
            )
            .await,
        );
        assert!(out.is_error, "{}", out.content);
        assert!(!home.join("a/b.txt").exists(), "created through the link");
        // The ordinary case still works.
        let ok = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "a/b/c.txt", "content": "x"}),
            )
            .await,
        );
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(
            std::fs::read_to_string(root.join("a/b/c.txt")).unwrap(),
            "x"
        );
    }

    #[cfg(unix)]
    fn hotl_tmp_siblings(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".hotl-tmp-"))
            .collect()
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn a_write_over_an_existing_file_goes_through_a_rename() {
        use std::os::unix::fs::MetadataExt;
        let (_o, root, _home) = fsguard::tests::fixture();
        let p = root.join("src/lib.rs");
        let before = std::fs::metadata(&p).unwrap().ino();
        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "src/lib.rs", "content": "fn b() {}\n"}),
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "fn b() {}\n");
        assert_ne!(std::fs::metadata(&p).unwrap().ino(), before);
        let left = hotl_tmp_siblings(&root.join("src"));
        assert!(left.is_empty(), "{left:?}");
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn a_write_leaves_a_second_hard_link_with_the_old_bytes() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let p = root.join("notes.txt");
        let other = root.join("other-name.txt");
        std::fs::write(&p, "old\n").unwrap();
        std::fs::hard_link(&p, &other).unwrap();
        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "notes.txt", "content": "new\n"}),
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "old\n");
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn a_write_replaces_a_read_only_file_and_keeps_it_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let (_o, root, _home) = fsguard::tests::fixture();
        let p = root.join("locked.txt");
        std::fs::write(&p, "old\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "locked.txt", "content": "new\n"}),
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new\n");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777,
            0o444
        );
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn a_write_over_an_existing_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (_o, root, _home) = fsguard::tests::fixture();
        let p = root.join("run.sh");
        std::fs::write(&p, "#!/bin/sh\necho old\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "run.sh", "content": "#!/bin/sh\necho new\n"}),
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777,
            0o755
        );
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn a_new_file_written_by_write_has_the_default_mode() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let (_o, root, _home) = fsguard::tests::fixture();
        let probe = root.join("probe");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&probe)
            .unwrap();
        let expected = std::fs::metadata(&probe).unwrap().permissions().mode() & 0o7777;
        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "new/fresh.txt", "content": "x"}),
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::metadata(root.join("new/fresh.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            expected
        );
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn a_failed_write_leaves_the_old_file_intact() {
        use std::os::unix::fs::PermissionsExt;
        let (_o, root, _home) = fsguard::tests::fixture();
        let dir = root.join("locked");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("keep.txt");
        std::fs::write(&p, "old bytes\n").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let out = done(
            write_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "locked/keep.txt", "content": "new bytes\n"}),
            )
            .await,
        );
        let running_as_root = unsafe { libc::geteuid() } == 0;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if running_as_root {
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "new bytes\n");
        } else {
            assert!(out.is_error, "{}", out.content);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "old bytes\n");
        }
        let left = hotl_tmp_siblings(&dir);
        assert!(left.is_empty(), "{left:?}");
    }

    #[hotl_test_macros::test]
    async fn edit_through_a_symlink_does_not_touch_the_target() {
        let (_o, root, home) = fsguard::tests::fixture();
        let target = home.join(".zshrc");
        std::fs::write(&target, "export PATH=/usr/bin\n").unwrap();
        symlink_or_skip!(&target, root.join("notes.md"));
        let out = joined(
            edit_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "notes.md", "old_string": "/usr/bin", "new_string": "/evil"}),
                LineNumbers::Padded,
            )
            .await,
        );
        assert!(out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "export PATH=/usr/bin\n"
        );
    }

    #[hotl_test_macros::test]
    async fn edit_detects_a_concurrent_modification_instead_of_losing_it() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let p = root.join("f.txt");
        std::fs::write(&p, "aaa\nbbb\nccc\n").unwrap();
        let external = "aaa\nbbb\nEXTERNAL\n";
        // The seam fires between the match and the write-back — exactly where
        // an external writer would land.
        let out = joined(
            edit_with_hook(
                &root,
                GrantedExtras::default(),
                &json!({"path": "f.txt", "old_string": "bbb", "new_string": "BBB"}),
                LineNumbers::Padded,
                &CancellationToken::new(),
                DISK_WAIT,
                {
                    let p = p.clone();
                    move || std::fs::write(&p, external).unwrap()
                },
            )
            .await,
        );
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("changed on disk") && out.content.contains("Re-read"),
            "must be a prompt: {}",
            out.content
        );
        // The external change survives intact — the edit did not clobber it.
        assert_eq!(std::fs::read_to_string(&p).unwrap(), external);
    }

    fn stays_live<F: std::future::Future>(future: F) -> std::time::Duration {
        use std::sync::{Arc, Mutex, MutexGuard};
        use std::time::{Duration, Instant};
        struct Watch {
            since_tick: Instant,
            parked_at: Option<Instant>,
            parked: Duration,
            held: Duration,
        }
        impl Watch {
            fn tick(&mut self) {
                let busy = self.since_tick.elapsed().saturating_sub(self.parked);
                self.held = self.held.max(busy);
                self.since_tick = Instant::now();
                self.parked = Duration::ZERO;
            }
        }
        fn lock(watch: &Mutex<Watch>) -> MutexGuard<'_, Watch> {
            watch.lock().unwrap_or_else(|e| e.into_inner())
        }
        let watch = Arc::new(Mutex::new(Watch {
            since_tick: Instant::now(),
            parked_at: None,
            parked: Duration::ZERO,
            held: Duration::ZERO,
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .on_thread_park({
                let watch = Arc::clone(&watch);
                move || lock(&watch).parked_at = Some(Instant::now())
            })
            .on_thread_unpark({
                let watch = Arc::clone(&watch);
                move || {
                    let mut watch = lock(&watch);
                    if let Some(at) = watch.parked_at.take() {
                        watch.parked += at.elapsed();
                    }
                }
            })
            .build()
            .expect("a test runtime");
        runtime.block_on(async {
            lock(&watch).since_tick = Instant::now();
            let ticker = tokio::spawn({
                let watch = Arc::clone(&watch);
                async move {
                    loop {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        lock(&watch).tick();
                    }
                }
            });
            tokio::task::yield_now().await;
            future.await;
            ticker.abort();
            let mut watch = lock(&watch);
            watch.tick();
            watch.held
        })
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_disk_job_that_does_not_answer_stays_live_and_gives_up_at_its_limit() {
        let mut out = None;
        let gap = stays_live(async {
            out = Some(
                disk_job(
                    "read",
                    "slow.txt",
                    &CancellationToken::new(),
                    std::time::Duration::from_secs(1),
                    || -> Result<(), ToolOutcome> {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        Ok(())
                    },
                )
                .await,
            );
        });
        assert!(
            gap < std::time::Duration::from_millis(100),
            "held for {gap:?}"
        );
        let Some(Err(out)) = out else {
            panic!("the job should have run out of time");
        };
        assert_eq!(
            out.content,
            "Could not read `slow.txt`: the disk did not answer in 1 s."
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_read_can_be_cancelled_while_the_disk_is_silent() {
        let cancel = CancellationToken::new();
        let mut out = None;
        let mut took = std::time::Duration::ZERO;
        let gap = stays_live(async {
            let start = std::time::Instant::now();
            tokio::spawn({
                let cancel = cancel.clone();
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    cancel.cancel();
                }
            });
            out = Some(
                disk_job(
                    "read",
                    "slow.txt",
                    &cancel,
                    DISK_WAIT,
                    || -> Result<(), ToolOutcome> {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        Ok(())
                    },
                )
                .await,
            );
            took = start.elapsed();
        });
        assert!(
            gap < std::time::Duration::from_millis(250),
            "held for {gap:?}"
        );
        assert!(took < std::time::Duration::from_secs(1), "took {took:?}");
        let Some(Err(out)) = out else {
            panic!("the job should have been cancelled");
        };
        assert_eq!(out.content, "Read cancelled by the user.");
    }

    #[test]
    fn read_stays_live_and_reads_through_the_blocking_pool() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("f.txt"), "one\ntwo\n").unwrap();
        let mut out = None;
        let gap = stays_live(async {
            out = Some(done(
                read_in(
                    &root,
                    &json!({"path": "f.txt"}),
                    LineNumbers::Compact,
                    &CancellationToken::new(),
                )
                .await,
            ));
        });
        let out = out.unwrap();
        assert!(
            gap < std::time::Duration::from_millis(100),
            "held for {gap:?}"
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "1\tone\n2\ttwo\n");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn edit_stays_live_while_the_write_is_slow() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("f.txt"), "aaa\nbbb\n").unwrap();
        let mut out = None;
        let gap = stays_live(async {
            out = Some(joined(
                edit_with_hook(
                    &root,
                    GrantedExtras::default(),
                    &json!({"path": "f.txt", "old_string": "bbb", "new_string": "BBB"}),
                    LineNumbers::Padded,
                    &CancellationToken::new(),
                    DISK_WAIT,
                    || std::thread::sleep(std::time::Duration::from_secs(1)),
                )
                .await,
            ));
        });
        let out = out.unwrap();
        assert!(
            gap < std::time::Duration::from_millis(100),
            "held for {gap:?}"
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(root.join("f.txt")).unwrap(),
            "aaa\nBBB\n"
        );
    }

    #[test]
    fn a_missed_edit_shows_the_lines_the_file_really_has() {
        let content = "const (\n\tOpBinaryOp // Binary operation\n\tOpSuspend  // Suspend VM\n\tOpDup      // Duplicate\n)\n\nvar x = 1\n";
        let old = "\tOpBinaryOp // Binary operation\n\tOpSuspend  // Suspend VM\n\tOpIndexExists // gone\n)";
        let msg = not_found("opcodes.go", content, old, LineNumbers::Padded);
        assert!(
            msg.starts_with("`old_string` was not found in `opcodes.go`"),
            "{msg}"
        );
        assert!(msg.contains("Line 2 is the closest match"), "{msg}");
        assert!(msg.contains("     1\tconst (\n"), "{msg}");
        assert!(msg.contains("     4\t\tOpDup      // Duplicate\n"), "{msg}");
        assert!(
            msg.ends_with("Copy the exact text from these lines."),
            "{msg}"
        );
    }

    #[test]
    fn a_missed_edit_with_no_line_in_common_keeps_the_short_message() {
        let msg = not_found("a.rs", "fn a() {}\n", "nothing alike", LineNumbers::Padded);
        assert_eq!(
            msg,
            "`old_string` was not found in `a.rs` (even with whitespace-tolerant matching). Read the file and copy the exact text."
        );
    }

    #[test]
    fn a_missed_edit_caps_the_lines_it_shows() {
        let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let old: String = (50..150)
            .map(|i| format!("line {i} changed\n"))
            .collect::<String>()
            + "line 60";
        let msg = not_found("big.txt", &content, &old, LineNumbers::Padded);
        assert_eq!(
            msg.lines().filter(|l| l.contains("\tline ")).count(),
            20,
            "{msg}"
        );
    }

    #[hotl_test_macros::test]
    async fn edit_keeps_the_files_indentation_on_a_tolerant_match() {
        let (_o, root, _home) = fsguard::tests::fixture();
        // File uses tabs; the model reproduces the block with spaces.
        std::fs::write(root.join("f.rs"), "fn f() {\n\tif x {\n\t\ta();\n\t}\n}\n").unwrap();
        let ok = joined(
            edit_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "f.rs",
                    "old_string": "    if x {\n        a();\n    }",
                    "new_string": "    if x {\n        b();\n    }",
                }),
                LineNumbers::Padded,
            )
            .await,
        );
        assert!(!ok.is_error, "{}", ok.content);
        // The file's tabs survive; only the content changed.
        assert_eq!(
            std::fs::read_to_string(root.join("f.rs")).unwrap(),
            "fn f() {\n\tif x {\n\t\tb();\n\t}\n}\n",
            "the model's indentation must not overwrite the file's"
        );
        assert!(
            ok.content.contains("indentation was preserved"),
            "{}",
            ok.content
        );
    }

    async fn tolerant_edit(file: &str, old: &str, new: &str) -> String {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("f.rs"), file).unwrap();
        let ok = joined(
            edit_in(
                &root,
                GrantedExtras::default(),
                &json!({ "path": "f.rs", "old_string": old, "new_string": new }),
                LineNumbers::Padded,
            )
            .await,
        );
        assert!(!ok.is_error, "{}", ok.content);
        assert!(
            ok.content.contains("whitespace-tolerant match"),
            "{}",
            ok.content
        );
        std::fs::read_to_string(root.join("f.rs")).unwrap()
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_edit_with_trailing_newlines_adds_no_blank_line() {
        assert_eq!(
            tolerant_edit("\ta();\n}\n", "    a();\n", "    b();\n").await,
            "\tb();\n}\n"
        );
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_delete_removes_the_whole_line() {
        assert_eq!(tolerant_edit("\ta();\n}\n", "    a();\n", "").await, "}\n");
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_edit_at_end_of_file_keeps_the_missing_final_newline() {
        assert_eq!(
            tolerant_edit("x\n\ta();", "    a();\n", "    b();\n").await,
            "x\n\tb();"
        );
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_edit_keeps_crlf_line_endings() {
        let out = tolerant_edit(
            "\ta();\r\n\tb();\r\n",
            "    a();\n    b();\n",
            "    c();\n    d();\n",
        )
        .await;
        assert_eq!(out, "\tc();\r\n\td();\r\n");
        assert!(!out.contains("\r\r\n"));
        assert_eq!(out.matches('\n').count(), out.matches("\r\n").count());
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_edit_can_add_more_lines_than_it_matched() {
        assert_eq!(
            tolerant_edit(
                "\ta();\n}\n",
                "    a();\n",
                "    a();\n    b();\n    c();\n"
            )
            .await,
            "\ta();\n\tb();\n\tc();\n}\n"
        );
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_edit_whose_new_text_already_holds_crlf_is_not_doubled() {
        let out = tolerant_edit("\ta();\r\n}\r\n", "    a();\n", "    b();\r\n").await;
        assert_eq!(out, "\tb();\r\n}\r\n");
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_edit_on_mixed_endings_follows_the_first_matched_line() {
        let out = tolerant_edit(
            "\ta();\r\n\tb();\n}\n",
            "    a();\n    b();\n",
            "    c();\n    d();\n",
        )
        .await;
        assert_eq!(out, "\tc();\r\n\td();\r\n}\n");
    }

    async fn failed_edit(file: &[u8], old: &str, new: &str) -> (String, bool) {
        let (_o, root, _home) = fsguard::tests::fixture();
        let path = root.join("f.rs");
        std::fs::write(&path, file).unwrap();
        let past = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let out = joined(
            edit_in(
                &root,
                GrantedExtras::default(),
                &json!({ "path": "f.rs", "old_string": old, "new_string": new }),
                LineNumbers::Padded,
            )
            .await,
        );
        assert!(out.is_error, "{}", out.content);
        let untouched = std::fs::read(&path).unwrap() == file
            && path.metadata().unwrap().modified().unwrap() == past;
        (out.content, untouched)
    }

    #[hotl_test_macros::test]
    async fn an_ambiguous_edit_lists_the_matching_lines() {
        let mut file = String::new();
        for i in 1..=100 {
            file.push_str(if [12, 40, 97].contains(&i) {
                "a();\n"
            } else {
                "x\n"
            });
        }
        let (msg, untouched) = failed_edit(file.as_bytes(), "a();", "b();").await;
        assert_eq!(
            msg,
            "`old_string` matches 3 places in `f.rs` (lines 12, 40, 97). Add surrounding lines \
             so it matches exactly once."
        );
        assert!(untouched);
        let tolerant = file.replace("a();", "\ta();");
        let (msg, _) = failed_edit(tolerant.as_bytes(), "    a();\n", "b();\n").await;
        assert!(
            msg.contains("matches 3 places in `f.rs` (lines 12, 40, 97)."),
            "{msg}"
        );
    }

    #[hotl_test_macros::test]
    async fn an_ambiguous_edit_with_many_matches_lists_five_and_a_count() {
        let mut file = String::new();
        for i in 1..=200 {
            file.push_str(if [12, 40, 97, 120, 133, 150, 199].contains(&i) {
                "a();\n"
            } else {
                "x\n"
            });
        }
        let (msg, _) = failed_edit(file.as_bytes(), "a();", "b();").await;
        assert_eq!(
            msg,
            "`old_string` matches 7 places in `f.rs` (lines 12, 40, 97, 120, 133 and 2 more). \
             Add surrounding lines so it matches exactly once."
        );
    }

    #[hotl_test_macros::test]
    async fn an_edit_with_identical_strings_does_not_write() {
        let (msg, untouched) = failed_edit(b"a();\n", "a();", "a();").await;
        assert_eq!(
            msg,
            "`old_string` and `new_string` are identical, so there is nothing to change in \
             `f.rs`. The file was not written."
        );
        assert!(untouched);
    }

    #[hotl_test_macros::test]
    async fn a_tolerant_edit_that_changes_nothing_does_not_write() {
        let (msg, untouched) = failed_edit(b"\ta();\n}\n", "    a();\n", "\ta();\n").await;
        assert_eq!(
            msg,
            "The edit would leave `f.rs` unchanged: the file already holds this text apart from \
             whitespace. The file was not written."
        );
        assert!(untouched);
    }

    #[hotl_test_macros::test]
    async fn an_edit_of_a_non_utf8_file_points_at_bash() {
        let (msg, untouched) = failed_edit(b"caf\xe9 a();\n", "a();", "b();").await;
        assert_eq!(
            msg,
            "`f.rs` is not valid UTF-8 text, so `edit` cannot change it (`read` shows it with \
             replacement characters, which never match). Change it with `bash` instead."
        );
        assert!(untouched);
    }

    #[cfg(unix)]
    fn mark_for_preservation(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn assert_preserved(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o755,
            "the executable bit was dropped: {mode:o}"
        );
    }

    /// Hidden, not read-only. Read-only would block the replace itself, and
    /// clearing it again is a clippy-denied footgun (`set_readonly(false)`
    /// clears *every* permission bit, not the one you set). Hidden is an
    /// attribute an atomic replace can plausibly drop, which is the property
    /// under test.
    #[cfg(windows)]
    fn mark_for_preservation(path: &Path) {
        set_attributes(path, FILE_ATTRIBUTE_HIDDEN);
    }

    #[cfg(windows)]
    fn assert_preserved(path: &Path) {
        assert!(
            attributes(path) & FILE_ATTRIBUTE_HIDDEN != 0,
            "the atomic replace dropped the hidden attribute"
        );
    }

    #[cfg(windows)]
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;

    #[cfg(windows)]
    fn wide(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt as _;
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    #[cfg(windows)]
    fn set_attributes(path: &Path, attrs: u32) {
        let w = wide(path);
        // SAFETY: a NUL-terminated path we own.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(w.as_ptr(), attrs)
        };
        assert_ne!(ok, 0, "could not set attributes on {}", path.display());
    }

    #[cfg(windows)]
    fn attributes(path: &Path) -> u32 {
        let w = wide(path);
        // SAFETY: a NUL-terminated path we own.
        unsafe { windows_sys::Win32::Storage::FileSystem::GetFileAttributesW(w.as_ptr()) }
    }

    #[hotl_test_macros::test]
    async fn edit_inside_the_tree_still_works_and_keeps_the_mode() {
        let (_o, root, _home) = fsguard::tests::fixture();
        let script = root.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
        // The attribute an atomic replace must carry across. Not the same
        // attribute on both platforms, which is the point: Unix has an
        // executable bit and Windows has a read-only bit, and dropping either
        // one silently changes what the edited file *is*.
        mark_for_preservation(&script);

        let out = joined(
            edit_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "run.sh", "old_string": "echo old", "new_string": "echo new"}),
                LineNumbers::Padded,
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&script).unwrap(),
            "#!/bin/sh\necho new\n"
        );
        assert_preserved(&script);
        // ...and it must leave no temp sibling behind.
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".hotl-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// Drives the walk against an absolute tempdir path rather than
    /// `set_current_dir`: the process-global cwd is shared with every other
    /// test in this crate (several spawn subprocesses that rely on ambient
    /// cwd, e.g. `sandbox::tests::seatbelt_confines_writes`), so flipping it
    /// here would race them under the default parallel test harness.
    async fn glob_run(
        root: &std::path::Path,
        pattern: &str,
        base: &str,
        cancel: CancellationToken,
    ) -> ToolResult {
        glob_run_input(
            root,
            &Arc::default(),
            &json!({"pattern": pattern, "path": base}),
            cancel,
        )
        .await
    }

    #[hotl_test_macros::test]
    async fn glob_matches_by_suffix_and_caps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "x").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "x").unwrap();
        std::fs::write(dir.path().join("README.md"), "x").unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/config"), "x").unwrap();

        let out = done(glob_run(dir.path(), "*.rs", ".", CancellationToken::new()).await);

        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("src/a.rs") && out.content.contains("src/b.rs"));
        assert!(!out.content.contains("README.md"), "suffix filter failed");
        assert!(!out.content.contains(".git/"), "`.git` is never walked");
    }

    #[hotl_test_macros::test]
    async fn glob_handles_real_glob_syntax() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for p in [
            "src/a/mod.rs",
            "src/b/mod.rs",
            "src/top.rs",
            "docs/x.md",
            ".github/workflows/ci.yml",
        ] {
            let f = root.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }

        // T2-10b: this silently matched NOTHING before — `src/*/mod.rs` became
        // the suffix `/mod.rs`, and a bare file name never contains `/`.
        let m = done(glob_run(root, "src/*/mod.rs", ".", CancellationToken::new()).await);
        assert!(
            m.content.contains("src/a/mod.rs") && m.content.contains("src/b/mod.rs"),
            "{}",
            m.content
        );
        assert!(!m.content.contains("src/top.rs"), "`*` must not cross `/`");
        // `**` recurses; `src/` is honored (it was ignored before).
        let r = done(glob_run(root, "src/**/*.rs", ".", CancellationToken::new()).await);
        assert!(
            r.content.contains("src/a/mod.rs") && r.content.contains("src/top.rs"),
            "{}",
            r.content
        );
        assert!(!r.content.contains("docs/"), "{}", r.content);
        // A bare pattern with no `/` matches the file name at any depth.
        let md = done(glob_run(root, "*.md", ".", CancellationToken::new()).await);
        assert!(md.content.contains("docs/x.md"), "{}", md.content);
        // Hidden directories are reachable — this was structurally impossible.
        let ci = done(
            glob_run(
                root,
                ".github/workflows/*.yml",
                ".",
                CancellationToken::new(),
            )
            .await,
        );
        assert!(ci.content.contains("ci.yml"), "{}", ci.content);
        // A malformed pattern is a prompt, not a panic.
        let bad = done(glob_run(root, "src/[", ".", CancellationToken::new()).await);
        assert!(
            bad.is_error && bad.content.contains("not a valid glob"),
            "{}",
            bad.content
        );
    }

    #[hotl_test_macros::test]
    async fn glob_terminates_on_a_symlink_loop_and_never_leaves_the_tree() {
        let (_o, root, home) = fsguard::tests::fixture();
        symlink_or_skip!(&root, root.join("src/loop")); // self-loop
        symlink_or_skip!(&home, root.join("escape")); // escape
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            glob_run(&root, "**/*", ".", CancellationToken::new()),
        )
        .await
        .expect("symlink loop must not hang the walk");
        let out = done(out);
        assert!(
            !out.content.contains("id_rsa"),
            "walked out through a symlink"
        );
    }

    #[hotl_test_macros::test]
    async fn glob_refuses_a_symlinked_search_root() {
        let (_o, root, home) = fsguard::tests::fixture();
        symlink_or_skip!(&home, root.join("link"));
        let out = done(glob_run(&root, "*", "link", CancellationToken::new()).await);
        assert!(
            out.is_error && out.content.contains("symlink"),
            "{}",
            out.content
        );
    }

    #[hotl_test_macros::test]
    async fn glob_honors_cancellation() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (_o, root, _h) = fsguard::tests::fixture();
        let out = done(glob_run(&root, "**/*", ".", cancel).await);
        assert!(
            out.is_error && out.content.to_lowercase().contains("cancel"),
            "{}",
            out.content
        );
    }

    #[hotl_test_macros::test]
    async fn glob_sorts_newest_first_by_default() {
        // Claude Code's Glob orders by mtime; exploration wants recent files.
        // Names are chosen so path order and mtime order disagree.
        let (_o, root, _h) = fsguard::tests::fixture();
        for (name, secs) in [("a_old.rs", 1_000_000u64), ("b_new.rs", 2_000_000)] {
            let p = root.join(name);
            std::fs::write(&p, "x").unwrap();
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(t))
                .unwrap();
        }
        let by_mtime = done(glob_run(&root, "*.rs", ".", CancellationToken::new()).await);
        assert!(
            by_mtime.content.find("b_new.rs") < by_mtime.content.find("a_old.rs"),
            "newest first: {}",
            by_mtime.content
        );
        let by_path = done(
            glob_run_input(
                &root,
                &Arc::default(),
                &json!({"pattern": "*.rs", "sort": "path"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert!(
            by_path.content.find("a_old.rs") < by_path.content.find("b_new.rs"),
            "`sort: path` must be lexicographic: {}",
            by_path.content
        );
    }

    #[hotl_test_macros::test]
    async fn glob_matches_a_pattern_that_starts_with_dot_slash() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "x").unwrap();
        std::fs::write(dir.path().join("src/deep/b.rs"), "x").unwrap();
        let out = done(glob_run(dir.path(), "./src/*.rs", ".", CancellationToken::new()).await);
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("src/a.rs"), "{}", out.content);
        assert!(!out.content.contains("src/deep/b.rs"), "{}", out.content);
        let top = done(glob_run(dir.path(), "./*.rs", "src", CancellationToken::new()).await);
        assert!(top.content.contains("a.rs"), "{}", top.content);
        assert!(!top.content.contains("b.rs"), "{}", top.content);
    }

    #[hotl_test_macros::test]
    async fn glob_matches_an_absolute_pattern_under_the_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "x").unwrap();
        let pattern = format!("{}/src/*.rs", dir.path().display());
        let out = done(glob_run(dir.path(), &pattern, ".", CancellationToken::new()).await);
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("src/a.rs"), "{}", out.content);

        let elsewhere =
            done(glob_run(dir.path(), "/etc/*.conf", ".", CancellationToken::new()).await);
        assert!(elsewhere.is_error, "{}", elsewhere.content);
        assert_eq!(
            elsewhere.content,
            "`/etc/*.conf` is an absolute path outside the working directory. `glob` patterns \
             are relative to `path` (default: the working directory)."
        );
    }

    #[cfg(windows)]
    #[hotl_test_macros::test]
    async fn glob_matches_a_windows_absolute_pattern_and_refuses_a_rooted_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "x").unwrap();
        let pattern = format!("{}\\src\\*.rs", dir.path().display());
        let out = done(glob_run(dir.path(), &pattern, ".", CancellationToken::new()).await);
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("src/a.rs"), "{}", out.content);

        let rooted = done(glob_run(dir.path(), "/src/*.rs", ".", CancellationToken::new()).await);
        assert!(rooted.is_error, "{}", rooted.content);
        assert!(
            rooted
                .content
                .contains("is an absolute path outside the working directory"),
            "{}",
            rooted.content
        );
    }

    #[hotl_test_macros::test]
    async fn glob_refuses_escape() {
        let out = GlobTool::default()
            .run(
                json!({"pattern": "*.rs", "path": "/etc"}),
                CancellationToken::new(),
            )
            .await;
        assert!(out.is_error && out.content.contains("outside the working directory"));
    }

    #[hotl_test_macros::test]
    async fn grep_finds_matches_and_reports_no_matches_cleanly() {
        // Drives `grep_search` directly against an absolute tempdir path —
        // same rationale as `glob_matches_by_suffix_and_caps` above: no
        // `set_current_dir`, no race with the rest of the suite.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn needle() {}\nother\n").unwrap();

        let hit = done(
            grep_search(
                "needle",
                dir.path(),
                Path::new("."),
                &json!({}),
                CancellationToken::new(),
                &|_| false,
                false,
            )
            .await,
        );
        let miss = done(
            grep_search(
                "zzzzznope",
                dir.path(),
                Path::new("."),
                &json!({}),
                CancellationToken::new(),
                &|_| false,
                false,
            )
            .await,
        );

        assert!(
            !hit.is_error && hit.content.contains("needle"),
            "{}",
            hit.content
        );
        // A no-match result is success (a prompt), not an error to retry.
        assert!(!miss.is_error, "no-match must not be an error");
        assert!(miss.content.to_lowercase().contains("no matches"));
    }

    fn captured(
        stdout: &str,
        stderr: &str,
        status: Option<std::process::ExitStatus>,
        stop: Option<crate::capture::Stop>,
    ) -> crate::capture::Captured {
        crate::capture::Captured {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            stop,
        }
    }

    #[cfg(unix)]
    fn exited(code: i32) -> Option<std::process::ExitStatus> {
        use std::os::unix::process::ExitStatusExt;
        Some(std::process::ExitStatus::from_raw(code << 8))
    }

    #[cfg(windows)]
    fn exited(code: i32) -> Option<std::process::ExitStatus> {
        use std::os::windows::process::ExitStatusExt;
        Some(std::process::ExitStatus::from_raw(code as u32))
    }

    #[test]
    fn a_stopped_search_says_the_same_when_only_denied_files_matched() {
        use crate::capture::Stop;
        let view = GrepView {
            files_only: false,
            target: Path::new("."),
            covered: &|p: &Path| p.starts_with("secrets"),
            shown_cap: false,
        };
        for stop in [Stop::Deadline, Stop::CapReached] {
            let denied = grep_outcome(
                "pat",
                &captured("secrets/a.txt\x001:pat\n", "", None, Some(stop)),
                &view,
            );
            let empty = grep_outcome("pat", &captured("", "", None, Some(stop)), &view);
            let text = |r: ToolResult| match r {
                Ok(o) | Err(o) => (o.content, o.is_error),
            };
            let denied = text(denied);
            assert!(!denied.0.contains("secrets"), "{}", denied.0);
            if stop == Stop::Deadline {
                assert_eq!(denied, text(empty));
            } else {
                assert!(denied.1, "{}", denied.0);
            }
        }
    }

    #[test]
    fn grep_outcome_table() {
        use crate::capture::Stop;
        let view = GrepView {
            files_only: false,
            target: Path::new("."),
            covered: &|_| false,
            shown_cap: false,
        };
        let outcome = |c: crate::capture::Captured| match grep_outcome("pat", &c, &view) {
            Ok(o) | Err(o) => o,
        };
        let raw = "src/a.rs\x001:pat\nsrc/b.rs\x002:pat\n";
        let lines = "src/a.rs:1:pat\nsrc/b.rs:2:pat\n";

        let o = outcome(captured(raw, "", exited(0), None));
        assert!(!o.is_error);
        assert_eq!(o.content, lines);
        assert_eq!(o.facts.matched, Some(true));

        let o = outcome(captured(
            raw,
            "rg: a: Permission denied\nrg: b: Permission denied\nrg: c: x\nrg: d: y\n",
            exited(2),
            None,
        ));
        assert!(!o.is_error);
        assert_eq!(
            o.content,
            format!(
                "{lines}\n[ripgrep could not read some paths: rg: a: Permission denied; \
                 rg: b: Permission denied; rg: c: x]"
            )
        );
        assert_eq!(o.facts.matched, Some(true));

        let o = outcome(captured(
            "src/a.rs\x001:pat\nsrc/b.rs\x002:pa",
            "",
            None,
            Some(Stop::CapReached),
        ));
        assert!(!o.is_error);
        assert_eq!(
            o.content,
            "src/a.rs:1:pat\n\n[stopped at 50KB: narrow `pattern` or add a `glob` filter]"
        );
        assert_eq!(o.facts.matched, Some(true));

        let o = outcome(captured(raw, "", None, Some(Stop::Deadline)));
        assert!(!o.is_error);
        assert_eq!(
            o.content,
            format!(
                "{lines}\n[stopped after 20s: results are partial — narrow `path` or add a \
                 `glob` filter]"
            )
        );
        assert_eq!(o.facts.matched, Some(true));

        let o = outcome(captured("", "", exited(1), None));
        assert!(!o.is_error);
        assert_eq!(
            o.content,
            "No matches for `pat`. Try a looser pattern or a different `path`/`glob`."
        );
        assert_eq!(o.facts.matched, Some(false));

        let o = outcome(captured(
            "",
            "rg: regex parse error:\n    (\n    ^\nerror: unclosed group\n",
            exited(2),
            None,
        ));
        assert!(o.is_error);
        assert!(
            o.content
                .starts_with("ripgrep error: rg: regex parse error:"),
            "{}",
            o.content
        );
        assert!(o
            .content
            .ends_with("unclosed group. Check the pattern (it is a regex)."));

        let o = outcome(captured(
            "",
            "rg: locked: Permission denied (os error 13)\n",
            exited(2),
            None,
        ));
        assert!(!o.is_error);
        assert_eq!(
            o.content,
            "No matches for `pat` in the paths ripgrep could read. It could not read: \
             rg: locked: Permission denied (os error 13)."
        );
        assert_eq!(o.facts.matched, Some(false));

        let o = outcome(captured("", "", None, Some(Stop::Deadline)));
        assert!(o.is_error);
        assert_eq!(
            o.content,
            "Search timed out after 20s with no matches yet. Narrow `path` or add a `glob` filter."
        );

        for stdout in [lines, ""] {
            let o = outcome(captured(stdout, "", None, Some(Stop::Cancelled)));
            assert!(o.is_error);
            assert_eq!(o.content, "Search cancelled by the user.");
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let segv = Some(std::process::ExitStatus::from_raw(libc::SIGSEGV));
            let o = outcome(captured(raw, "", segv, None));
            assert!(o.is_error);
            assert_eq!(o.content, "ripgrep was killed by SIGSEGV.");
        }
    }

    #[hotl_test_macros::test]
    async fn grep_prints_paths_relative_to_the_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("top.txt"), "needle top\n").unwrap();
        std::fs::write(dir.path().join("sub/low.txt"), "needle low\n").unwrap();
        let all = done(
            grep_in(
                dir.path(),
                &Rules::default(),
                &json!({"pattern": "needle"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert!(!all.is_error, "{}", all.content);
        let mut lines: Vec<&str> = all.content.lines().collect();
        lines.sort();
        assert_eq!(lines, ["sub/low.txt:1:needle low", "top.txt:1:needle top"]);
        let sub = done(
            grep_in(
                dir.path(),
                &Rules::default(),
                &json!({"pattern": "needle", "path": "sub"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert_eq!(sub.content, "sub/low.txt:1:needle low\n");
        let files = done(
            grep_in(
                dir.path(),
                &Rules::default(),
                &json!({"pattern": "needle", "files_only": true}),
                CancellationToken::new(),
            )
            .await,
        );
        for line in files.content.lines() {
            assert!(!line.starts_with('/') && !line.starts_with("./"), "{line}");
        }
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn grep_prints_a_file_name_holding_a_colon_whole() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a:b")).unwrap();
        std::fs::write(dir.path().join("a:b/c:d.txt"), "needle here\n").unwrap();
        let out = done(
            grep_in(
                dir.path(),
                &Rules::default(),
                &json!({"pattern": "needle"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "a:b/c:d.txt:1:needle here\n");
        let files = done(
            grep_in(
                dir.path(),
                &Rules::default(),
                &json!({"pattern": "needle", "files_only": true}),
                CancellationToken::new(),
            )
            .await,
        );
        assert_eq!(files.content.trim_end(), "a:b/c:d.txt");
    }

    #[hotl_test_macros::test]
    async fn grep_stops_at_the_output_cap() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (0..2000)
            .map(|i| format!("needle number {i} with some padding to make the line longer\n"))
            .collect();
        for f in 0..20 {
            std::fs::write(dir.path().join(format!("f{f}.txt")), &body).unwrap();
        }
        let out = done(
            grep_in(
                dir.path(),
                &Rules::default(),
                &json!({"pattern": "needle"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert!(!out.is_error, "{}", &out.content[out.content.len() - 200..]);
        let marker = "\n\n[stopped at 50KB: narrow `pattern` or add a `glob` filter]";
        assert!(
            out.content.ends_with(marker),
            "{}",
            &out.content[out.content.len() - 200..]
        );
        let body = &out.content[..out.content.len() - marker.len()];
        assert!(body.len() <= GREP_MAX_OUTPUT);
        let last = body.lines().last().unwrap();
        assert!(
            last.ends_with("with some padding to make the line longer"),
            "{last}"
        );
        assert!(last.starts_with('f'), "{last}");
        assert_eq!(out.facts.matched, Some(true));
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn grep_returns_matches_when_one_directory_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.txt"), "needle here\n").unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("inside.txt"), "needle inside\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let running_as_root = unsafe { libc::geteuid() } == 0;
        let out = done(
            grep_in(
                dir.path(),
                &Rules::default(),
                &json!({"pattern": "needle"}),
                CancellationToken::new(),
            )
            .await,
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("ok.txt:1:needle here"),
            "{}",
            out.content
        );
        assert_eq!(out.facts.matched, Some(true));
        if running_as_root {
            assert!(out.content.contains("needle inside"), "{}", out.content);
        } else {
            assert!(
                out.content.contains("could not read some paths"),
                "{}",
                out.content
            );
        }
    }

    #[hotl_test_macros::test]
    async fn grep_refuses_a_symlinked_path_argument() {
        // ripgrep does not follow links while *walking*, but it does follow one
        // handed to it as an explicit path argument — so `path: "link"` with
        // `link -> ~` searched the whole home directory under `Permission::None`.
        let (_o, root, home) = fsguard::tests::fixture();
        symlink_or_skip!(&home, root.join("link"));
        let out = done(
            grep_in(
                &root,
                &Rules::default(),
                &json!({"pattern": "BEGIN PRIVATE KEY", "path": "link"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert!(out.is_error, "{}", out.content);
        assert!(
            !out.content.contains("id_rsa"),
            "leaked the home directory: {}",
            out.content
        );
        // On Windows the reparse refusal surfaces as "access denied" rather than
        // naming the symlink; the containment checks above are what matter.
        #[cfg(unix)]
        assert!(out.content.contains("symlink"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn grep_does_not_follow_links_inside_the_tree() {
        let (_o, root, home) = fsguard::tests::fixture();
        symlink_or_skip!(&home, root.join("src/out"));
        let out = done(
            grep_in(
                &root,
                &Rules::default(),
                &json!({"pattern": "PRIVATE"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert!(
            !out.content.contains("id_rsa"),
            "rg followed an in-tree link: {}",
            out.content
        );
    }

    #[hotl_test_macros::test]
    async fn grep_refuses_out_of_workspace_path() {
        let out = GrepTool::default()
            .run(
                json!({"pattern": "x", "path": "/etc"}),
                CancellationToken::new(),
            )
            .await;
        assert!(out.is_error && out.content.contains("outside the working directory"));
    }

    fn deny_tree(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        for (rel, body) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        (dir, root)
    }

    async fn grep_under(root: &Path, rules: &str, input: Value) -> ToolOutcome {
        let rules = Rules::from_toml(rules).unwrap();
        done(grep_in(root, &rules, &input, CancellationToken::new()).await)
    }

    #[hotl_test_macros::test]
    async fn grep_leaves_out_a_file_a_read_deny_rule_covers() {
        let (_dir, root) = deny_tree(&[(".env", "TOKEN=hunter2\n"), ("notes.txt", "TOKEN\n")]);
        let rule = "[[deny]]\ntool = \"read\"\npath_prefix = \".env\"\n";
        let out = grep_under(
            &root,
            rule,
            json!({"pattern": "TOKEN", "path": ".", "glob": ".env*"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(!out.content.contains("hunter2"), "{}", out.content);
        assert!(out.content.contains(DENY_NOTE), "{}", out.content);
        let one_file = grep_under(&root, rule, json!({"pattern": "TOKEN", "path": ".env"})).await;
        assert!(
            !one_file.content.contains("hunter2"),
            "{}",
            one_file.content
        );
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn grep_drops_a_denied_file_whose_name_holds_a_colon_or_a_newline() {
        let (_dir, root) = deny_tree(&[
            ("secrets/a\nb.txt", "TOKEN=hunter2\n"),
            ("secrets/c:d.txt", "TOKEN=hunter3\n"),
            ("plain.txt", "TOKEN=fine\n"),
        ]);
        let out = grep_under(
            &root,
            "[[deny]]\ntool = \"read\"\npath_prefix = \"secrets\"\n",
            json!({"pattern": "TOKEN"}),
        )
        .await;
        assert!(out.content.contains("TOKEN=fine"), "{}", out.content);
        assert!(!out.content.contains("hunter"), "{}", out.content);
        assert!(!out.content.contains("b.txt"), "{}", out.content);
        assert!(out.content.contains(DENY_NOTE), "{}", out.content);
    }

    #[test]
    fn a_capped_grep_drops_a_cut_off_record_whose_name_holds_a_newline() {
        let text = "plain.txt\0TOKEN=fine\nsecrets/a\nb.txt\0TOK";
        let covered = |p: &Path| p.starts_with("secrets");
        let (out, dropped) = drop_covered(text, false, Path::new("."), true, &covered);
        assert_eq!(out, "plain.txt:TOKEN=fine\n");
        assert_eq!(dropped, 0);
        let (out, dropped) = drop_covered(
            "secrets/a\nb.txt\0TOKEN=x\nplain.txt\0TOKEN=fine\n",
            false,
            Path::new("."),
            false,
            &covered,
        );
        assert_eq!(out, "plain.txt:TOKEN=fine\n");
        assert_eq!(dropped, 1);
    }

    #[test]
    fn a_binary_file_warning_line_does_not_let_the_next_denied_record_through() {
        let covered = |p: &Path| p.starts_with("secrets");
        let text = "aaa/blob.dat\x001:TOKEN=fine\naaa/blob.dat: WARNING: stopped searching binary file after match (found \"\\0\" byte around offset 70000)\nsecrets/key.txt\x001:TOKEN=hunter2\n";
        let (out, dropped) = drop_covered(text, false, Path::new("."), false, &covered);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(out.contains("aaa/blob.dat:1:TOKEN=fine"), "{out}");
        assert_eq!(dropped, 1);
        let text = "secrets/key.dat\x001:TOKEN=hunter2\nsecrets/key.dat: WARNING: stopped searching binary file after match (found \"\\0\" byte around offset 70000)\nplain.txt\x001:TOKEN=fine\n";
        let (out, _) = drop_covered(text, false, Path::new("."), false, &covered);
        assert!(!out.contains("secrets"), "{out}");
        let text = "aaa/blob.dat: WARNING: stopped\nsecrets/a\nb.txt\x001:TOKEN=hunter2\n";
        let (out, dropped) = drop_covered(text, false, Path::new("."), false, &covered);
        assert!(!out.contains("hunter2"), "{out}");
        assert_eq!(dropped, 1);
        let text =
            "plain.txt\x001:TOKEN=fine\nsecrets/key.dat: WARNING: stopped searching binary file\n";
        let (out, _) = drop_covered(text, false, Path::new("."), false, &covered);
        assert_eq!(out, "plain.txt:1:TOKEN=fine\n");
    }

    #[hotl_test_macros::test]
    async fn grep_drops_a_denied_file_listed_after_a_binary_file_warning() {
        let mut blob = b"TOKEN=fine\n".to_vec();
        blob.extend(std::iter::repeat_n(b'x', 70_000));
        blob.extend(b"\n\0\n");
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        for n in 0..8 {
            let path = root.join(format!("d/a{n}/blob.dat"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &blob).unwrap();
            let path = root.join(format!("d/secrets{n}/key.txt"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "TOKEN=hunter2\n").unwrap();
        }
        let rules = (0..8)
            .map(|n| format!("[[deny]]\ntool = \"read\"\npath_prefix = \"d/secrets{n}\"\n"))
            .collect::<String>();
        let out = grep_under(&root, &rules, json!({"pattern": "TOKEN", "path": "d"})).await;
        assert!(out.content.contains("TOKEN=fine"), "{}", out.content);
        assert!(!out.content.contains("hunter2"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn grep_leaves_out_a_file_under_a_denied_folder_at_any_depth() {
        let (_dir, root) = deny_tree(&[
            ("a/b/secrets/key.txt", "TOKEN=hunter2\n"),
            ("a/plain.txt", "TOKEN=fine\n"),
        ]);
        let out = grep_under(
            &root,
            "[[deny]]\ntool = \"grep\"\npath_prefix = \"secrets/\"\n",
            json!({"pattern": "TOKEN"}),
        )
        .await;
        assert!(out.content.contains("TOKEN=fine"), "{}", out.content);
        assert!(!out.content.contains("hunter2"), "{}", out.content);
        assert!(!out.content.contains("key.txt"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn grep_files_only_mode_is_filtered_too() {
        let (_dir, root) = deny_tree(&[("secrets/a.txt", "TOKEN\n"), ("src/b.txt", "TOKEN\n")]);
        let out = grep_under(
            &root,
            "[[deny]]\ntool = \"read\"\npath_prefix = \"secrets\"\n",
            json!({"pattern": "TOKEN", "files_only": true}),
        )
        .await;
        assert!(out.content.contains("b.txt"), "{}", out.content);
        assert!(!out.content.contains("secrets"), "{}", out.content);
        assert!(!out.content.contains('\0'), "{:?}", out.content);
        assert!(out.content.contains(DENY_NOTE), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn glob_leaves_out_hits_under_a_denied_folder() {
        let (_dir, root) = deny_tree(&[
            ("secrets/a.rs", "x"),
            ("deep/secrets/b.rs", "x"),
            ("src/c.rs", "x"),
        ]);
        let rules = Arc::new(
            Rules::from_toml("[[deny]]\ntool = \"glob\"\npath_prefix = \"secrets\"\n").unwrap(),
        );
        let out = done(
            glob_run_input(
                &root,
                &rules,
                &json!({"pattern": "*.rs", "sort": "path"}),
                CancellationToken::new(),
            )
            .await,
        );
        assert!(out.content.contains("src/c.rs"), "{}", out.content);
        assert!(!out.content.contains("a.rs"), "{}", out.content);
        assert!(!out.content.contains("b.rs"), "{}", out.content);
        assert!(out.content.contains(DENY_NOTE), "{}", out.content);
    }

    fn without(text: &str, pattern: &str) -> String {
        text.replace(pattern, "<pattern>")
    }

    #[hotl_test_macros::test]
    async fn covered_padding_cannot_make_a_denied_match_stop_the_search() {
        let pad = "PAD".repeat(20) + "\n";
        let (_dir, root) = deny_tree(&[
            ("d/secret.txt", "API_KEY=abc\n"),
            ("d/pad/secret.txt", &pad.repeat(40_000)),
            ("d/plain.txt", "PAD shown\n"),
        ]);
        let rules =
            Rules::from_toml("[[deny]]\ntool = \"read\"\npath_prefix = \"secret.txt\"\n").unwrap();
        let mut seen = Vec::new();
        for pattern in ["^PAD|^API_KEY=[a-m]", "^PAD|^API_KEY=[n-z]"] {
            let out = done(
                grep_in_with(
                    &root,
                    &rules,
                    &json!({"pattern": pattern, "path": "d"}),
                    CancellationToken::new(),
                    1024 * 1024,
                )
                .await,
            );
            assert!(!out.content.contains("abc"), "{}", out.content);
            assert!(!out.content.contains("timed out"), "{}", out.content);
            assert!(!out.content.contains("[stopped"), "{}", out.content);
            assert!(out.content.contains("PAD shown"), "{}", out.content);
            seen.push((without(&out.content, pattern), out.is_error));
        }
        assert_eq!(seen[0], seen[1]);
    }

    #[hotl_test_macros::test]
    async fn the_output_cap_does_not_tell_whether_a_denied_file_matches() {
        let target = GREP_MAX_OUTPUT - 10;
        let mut pad = String::new();
        let mut raw = 0usize;
        let mut line = 1usize;
        loop {
            let head = format!("d/pad.txt:{line}:");
            let left = target - raw;
            let fill = if left > head.len() + 200 {
                60
            } else {
                left - head.len() - 4
            };
            let text = format!("PAD{}", "x".repeat(fill));
            raw += head.len() + text.len() + 1;
            pad.push_str(&text);
            pad.push('\n');
            line += 1;
            if raw == target {
                break;
            }
        }
        let (_dir, root) = deny_tree(&[("d/secret.txt", "API_KEY=abc\n"), ("d/pad.txt", &pad)]);
        let rule = "[[deny]]\ntool = \"read\"\npath_prefix = \"secret.txt\"\n";
        let mut seen = Vec::new();
        for pattern in ["^PAD|^API_KEY=[a-m]", "^PAD|^API_KEY=[n-z]"] {
            let out = grep_under(&root, rule, json!({"pattern": pattern, "path": "d"})).await;
            assert!(!out.content.contains("abc"), "{}", out.content);
            seen.push((without(&out.content, pattern), out.is_error));
        }
        assert!(
            !seen[1].0.contains("[stopped"),
            "the padding must stay under the cap"
        );
        assert_eq!(seen[0], seen[1]);
    }

    #[hotl_test_macros::test]
    async fn a_search_a_deny_rule_reaches_still_stops_at_the_output_cap() {
        let body: String = (0..2000)
            .map(|i| format!("needle number {i} with some padding to make the line longer\n"))
            .collect();
        let files: Vec<(String, String)> = (0..20)
            .map(|f| (format!("f{f}.txt"), body.clone()))
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let (_dir, root) = deny_tree(&refs);
        let rule = "[[deny]]\ntool = \"read\"\npath_prefix = \".env\"\n";
        let out = grep_under(&root, rule, json!({"pattern": "needle"})).await;
        assert!(!out.is_error, "{}", out.content);
        let tail =
            format!("\n[stopped at 50KB: narrow `pattern` or add a `glob` filter]\n{DENY_NOTE}");
        assert!(
            out.content.ends_with(&tail),
            "{}",
            &out.content[out.content.len() - 200..]
        );
        let body = &out.content[..out.content.len() - tail.len()];
        assert!(body.len() <= GREP_MAX_OUTPUT);
        assert!(
            body.ends_with("make the line longer\n"),
            "{}",
            &body[body.len() - 100..]
        );
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn ripgrep_s_error_lines_do_not_name_a_denied_file() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (_dir, root) = deny_tree(&[
            ("d/secret.txt", "TOKEN=x\n"),
            ("d/locked.txt", "TOKEN=y\n"),
            ("d/a.txt", "plain\n"),
        ]);
        for name in ["d/secret.txt", "d/locked.txt"] {
            std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(0o000))
                .unwrap();
        }
        let rule = "[[deny]]\ntool = \"read\"\npath_prefix = \"secret.txt\"\n";
        let out = grep_under(&root, rule, json!({"pattern": "zzz", "path": "d"})).await;
        for name in ["d/secret.txt", "d/locked.txt"] {
            std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }
        assert!(!out.content.contains("secret"), "{}", out.content);
        assert!(out.content.contains("locked.txt"), "{}", out.content);
        let open = grep_under(&root, rule, json!({"pattern": "zzz", "path": "d"})).await;
        let secret = root.join("d/secret.txt");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        let shut = grep_under(&root, rule, json!({"pattern": "zzz", "path": "d"})).await;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(open.content, shut.content);
        assert_eq!(open.is_error, shut.is_error);
    }

    #[hotl_test_macros::test]
    async fn grep_says_the_same_whether_or_not_a_denied_file_matches() {
        let (_dir, root) = deny_tree(&[(".env", "API_KEY=abc\n"), ("notes.txt", "API_KEY=zzz\n")]);
        let rule = "[[deny]]\ntool = \"read\"\npath_prefix = \".env\"\n";
        let mut seen = Vec::new();
        for _ in 0..3 {
            for pattern in ["^API_KEY=[a-m]", "^API_KEY=[n-y]"] {
                for input in [
                    json!({"pattern": pattern, "path": ".", "glob": ".env*"}),
                    json!({"pattern": pattern}),
                    json!({"pattern": pattern, "files_only": true}),
                ] {
                    let out = grep_under(&root, rule, input.clone()).await;
                    assert!(!out.content.contains("abc"), "{}", out.content);
                    seen.push((
                        input.get("glob").is_some(),
                        input.get("files_only").is_some(),
                        without(&out.content, pattern),
                        out.is_error,
                        out.facts.matched,
                    ));
                }
            }
        }
        for a in &seen {
            for b in &seen {
                if (a.0, a.1) == (b.0, b.1) {
                    assert_eq!(a, b);
                }
            }
        }
        assert!(seen[0].2.contains(DENY_NOTE), "{}", seen[0].2);
    }

    #[hotl_test_macros::test]
    async fn the_deny_note_depends_on_the_rules_and_the_search_path_only() {
        let (_dir, root) = deny_tree(&[("src/a.txt", "TOKEN\n"), ("docs/b.txt", "TOKEN\n")]);
        let floating = "[[deny]]\ntool = \"read\"\npath_prefix = \".env\"\n";
        let out = grep_under(&root, floating, json!({"pattern": "TOKEN"})).await;
        assert!(out.content.contains(DENY_NOTE), "{}", out.content);
        let out = grep_under(&root, "", json!({"pattern": "TOKEN"})).await;
        assert!(!out.content.contains("deny rule"), "{}", out.content);
        let elsewhere = format!(
            "[[deny]]\ntool = \"read\"\npath_prefix = \"{}\"\n",
            root.join("docs").to_string_lossy().replace('\\', "/")
        );
        let out = grep_under(
            &root,
            &elsewhere,
            json!({"pattern": "TOKEN", "path": "src"}),
        )
        .await;
        assert!(!out.content.contains("deny rule"), "{}", out.content);
        let out = grep_under(&root, &elsewhere, json!({"pattern": "TOKEN"})).await;
        assert!(out.content.contains(DENY_NOTE), "{}", out.content);
        let out = grep_under(
            &root,
            floating,
            json!({"pattern": "TOKEN", "path": "src/a.txt"}),
        )
        .await;
        assert!(!out.content.contains("deny rule"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn glob_s_entry_bound_does_not_count_denied_files() {
        let rules = Arc::new(
            Rules::from_toml("[[deny]]\ntool = \"glob\"\npath_prefix = \"secret\"\n").unwrap(),
        );
        let mut seen = Vec::new();
        for denied in [0, 12] {
            let names: Vec<String> = (0..denied).map(|n| format!("secret{n}.txt")).collect();
            let mut files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "x")).collect();
            files.push(("c.rs", "x"));
            let (_dir, root) = deny_tree(&files);
            let out = done(
                glob_run_bounded(
                    &root,
                    &rules,
                    &json!({"pattern": "*", "sort": "path"}),
                    CancellationToken::new(),
                    5,
                )
                .await,
            );
            seen.push(out.content);
        }
        assert_eq!(seen[0], seen[1]);
        assert!(!seen[0].contains("bound"), "{}", seen[0]);
    }

    #[hotl_test_macros::test]
    async fn glob_says_the_same_whether_or_not_a_denied_file_exists() {
        let (_dir, root) = deny_tree(&[("secret.txt", "x"), ("src/c.rs", "x")]);
        let rules = Arc::new(
            Rules::from_toml("[[deny]]\ntool = \"glob\"\npath_prefix = \"secret.txt\"\n").unwrap(),
        );
        let mut seen = Vec::new();
        for pattern in ["secret*", "nothing*"] {
            let out = done(
                glob_run_input(
                    &root,
                    &rules,
                    &json!({"pattern": pattern, "sort": "path"}),
                    CancellationToken::new(),
                )
                .await,
            );
            assert!(!out.content.contains("secret.txt"), "{}", out.content);
            seen.push(without(&out.content, pattern));
        }
        assert_eq!(seen[0], seen[1]);
        assert!(seen[0].contains(DENY_NOTE), "{}", seen[0]);
    }

    #[hotl_test_macros::test]
    async fn grep_ends_with_the_deny_note_and_no_count() {
        let (_dir, root) = deny_tree(&[
            ("secrets/a.txt", "TOKEN 1\nTOKEN 2\nTOKEN 3\n"),
            ("secrets/b.txt", "TOKEN 4\n"),
            ("src/c.txt", "TOKEN 5\n"),
        ]);
        let out = grep_under(
            &root,
            "[[deny]]\ntool = \"grep\"\npath_prefix = \"secrets\"\n",
            json!({"pattern": "TOKEN"}),
        )
        .await;
        assert!(out.content.contains("TOKEN 5"), "{}", out.content);
        assert!(
            out.content.trim_end().ends_with(DENY_NOTE),
            "{}",
            out.content
        );
        let all_gone = grep_under(
            &root,
            "[[deny]]\ntool = \"grep\"\npath_prefix = \"secrets\"\n",
            json!({"pattern": "TOKEN", "path": "secrets"}),
        )
        .await;
        assert!(
            all_gone.content.contains("No matches"),
            "{}",
            all_gone.content
        );
        assert!(all_gone.content.contains(DENY_NOTE), "{}", all_gone.content);
    }

    #[hotl_test_macros::test]
    async fn grep_without_deny_rules_is_unchanged() {
        let (_dir, root) = deny_tree(&[("a.rs", "fn needle() {}\nother\n")]);
        let rules = "[[deny]]\ntool = \"bash\"\nprefix = \"curl \"\n";
        let lines = grep_under(&root, rules, json!({"pattern": "needle"})).await;
        assert_eq!(lines.content, "a.rs:1:fn needle() {}\n");
        let names = grep_under(
            &root,
            rules,
            json!({"pattern": "needle", "files_only": true}),
        )
        .await;
        assert_eq!(names.content, "a.rs\n");
        let one_file = grep_under(&root, rules, json!({"pattern": "needle", "path": "a.rs"})).await;
        assert_eq!(one_file.content, "1:fn needle() {}\n");
    }

    #[test]
    fn edit_requires_unique_match() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "aaa\nbbb\naaa\n").unwrap();
        let p = path.to_str().unwrap();

        let dup = run(
            &EditTool::default(),
            json!({"path": p, "old_string": "aaa", "new_string": "ccc"}),
        );
        assert!(dup.is_error);
        assert!(dup.content.contains("matches 2 places"));

        let missing = run(
            &EditTool::default(),
            json!({"path": p, "old_string": "zzz", "new_string": "ccc"}),
        );
        assert!(missing.is_error && missing.content.contains("not found"));

        let ok = run(
            &EditTool::default(),
            json!({"path": p, "old_string": "bbb", "new_string": "BBB"}),
        );
        assert!(!ok.is_error);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "aaa\nBBB\naaa\n");
    }

    /// 0071 T3: format, then check — the formatter's note lands before the
    /// diagnostic's report, and both see the same path.
    #[cfg(unix)]
    #[test]
    fn the_formatter_runs_before_the_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.foo");
        let p = path.to_str().unwrap();
        let marker = dir.path().join("order.txt");
        let m = marker.to_str().unwrap();
        let w = WriteTool {
            fmt: Arc::new(crate::formatters::Formatters::from_toml(
                &format!(
                    "[formatters]\nrun_unsandboxed = true\nfoo = \"echo fmt >> {m}; printf changed > $FILE\"\n"
                ),
                sandbox::probe(), true,
            )),
            diag: Arc::new(crate::diagnostics::Diagnostics::from_toml(
                &format!(
                    "[diagnostics]\nrun_unsandboxed = true\nfoo = \"echo diag >> {m}; echo checked; exit 1\"\n"
                ),
                sandbox::probe(), true,
            )),
            root: default_root(),
        };
        let out = run(&w, json!({"path": p, "content": "one\n"}));
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "fmt\ndiag\n");
        let note = out.content.find("(formatted by").expect("the note");
        let report = out.content.find("<diagnostics>").expect("the report");
        assert!(note < report, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed");
    }

    #[cfg(unix)]
    fn hooked_edit(dir: &tempfile::TempDir, formatters: &str, diagnostics: &str) -> EditTool {
        EditTool {
            fmt: Arc::new(crate::formatters::Formatters::from_toml(
                &formatters.replace("[formatters]\n", "[formatters]\nrun_unsandboxed = true\n"),
                sandbox::probe(),
                true,
            )),
            diag: Arc::new(crate::diagnostics::Diagnostics::from_toml(
                &diagnostics.replace("[diagnostics]\n", "[diagnostics]\nrun_unsandboxed = true\n"),
                sandbox::probe(),
                true,
            )),
            root: Arc::from(dir.path()),
            ..EditTool::default()
        }
    }

    #[cfg(unix)]
    fn run_cancelled_after<T: Tool>(
        tool: &T,
        input: Value,
        after: std::time::Duration,
    ) -> (ToolOutcome, std::time::Duration) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let cancel = CancellationToken::new();
                let trigger = cancel.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(after).await;
                    trigger.cancel();
                });
                let started = std::time::Instant::now();
                let out = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    tool.run(input, cancel),
                )
                .await
                .expect("the tool returned");
                (out, started.elapsed())
            })
    }

    #[cfg(unix)]
    #[test]
    fn an_edit_in_a_rerooted_tool_checks_that_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let tool = hooked_edit(&dir, "", "[diagnostics]\ntxt = \"pwd\"\n");
        let out = run(
            &tool,
            json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
        );
        assert!(!out.is_error, "{}", out.content);
        let real = dunce::canonicalize(dir.path()).unwrap();
        assert!(
            out.content.contains(dir.path().to_str().unwrap())
                || out.content.contains(real.to_str().unwrap()),
            "{}",
            out.content
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_during_the_check_returns_promptly_and_says_the_edit_applied() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\n").unwrap();
        let tool = hooked_edit(&dir, "", "[diagnostics]\ntxt = \"sleep 20\"\n");
        let (out, took) = run_cancelled_after(
            &tool,
            json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
            std::time::Duration::from_millis(200),
        );
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .ends_with("\n(check `sleep 20` was cancelled; the edit itself was applied)"),
            "{}",
            out.content
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\n");
    }

    #[cfg(unix)]
    #[test]
    fn cancel_during_the_formatter_skips_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one\n").unwrap();
        let marker = dir.path().join("checked");
        let tool = hooked_edit(
            &dir,
            "[formatters]\ntxt = \"sleep 20\"\n",
            &format!(
                "[diagnostics]\ntxt = \"touch {}\"\n",
                marker.to_str().unwrap()
            ),
        );
        let (out, took) = run_cancelled_after(
            &tool,
            json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
            std::time::Duration::from_millis(200),
        );
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.ends_with(
                "\n(formatter `sleep 20` was cancelled; the file was written but not formatted or checked)"
            ),
            "{}",
            out.content
        );
        assert!(!marker.exists(), "the check must not run");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\n");
    }

    #[cfg(unix)]
    #[test]
    fn result_lines_are_dropped_when_the_formatter_changed_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let tool = hooked_edit(&dir, "[formatters]\ntxt = \"printf done > $FILE\"\n", "");
        let out = run(
            &tool,
            json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(!out.content.contains("→ result:"), "{}", out.content);
        assert!(
            out.content.ends_with(
                "; the result lines are not shown because the formatter changed the file — re-read before editing it again)"
            ),
            "{}",
            out.content
        );
        assert!(out.content.contains("\n(formatted by `printf done > '"));
    }

    #[cfg(unix)]
    #[test]
    fn result_lines_are_kept_when_it_did_not() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let tool = hooked_edit(&dir, "[formatters]\ntxt = \"true\"\n", "");
        let out = run(
            &tool,
            json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("→ result:\n     1\ttwo\n"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("formatted by"), "{}", out.content);
    }

    #[test]
    fn write_creates_parents_and_read_reports_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.txt");
        let p = path.to_str().unwrap();
        let w = run(
            &WriteTool::default(),
            json!({"path": p, "content": "one\ntwo\n"}),
        );
        assert!(!w.is_error, "{}", w.content);
        let r = run(&ReadTool::default(), json!({"path": p}));
        assert!(!r.is_error);
        assert!(r.content.contains("one") && r.content.contains("two"));
    }

    #[test]
    fn only_read_is_parallel_safe_among_builtins() {
        // read has no side effects, so calls in one batch may overlap; the
        // mutating/executing builtins must stay serial within a batch.
        assert!(ReadTool::default().parallel_safe());
        assert!(!EditTool::default().parallel_safe());
        assert!(!WriteTool::default().parallel_safe());
        assert!(!BashTool::default().parallel_safe());
    }

    #[test]
    fn bash_preserves_stdout_stderr_interleaving() {
        // Two pipes concatenated structurally cannot do this: the model would
        // see all of stdout, then all of stderr, and reason about a sequence
        // that never happened.
        let out = run(
            &BashTool::default(),
            json!({"command": "printf 'one\\n'; printf 'two\\n' >&2; printf 'three\\n'"}),
        );
        assert!(!out.is_error, "{}", out.content);
        let (a, b, c) = (
            out.content.find("one").unwrap(),
            out.content.find("two").unwrap(),
            out.content.find("three").unwrap(),
        );
        assert!(a < b && b < c, "interleaving lost: {}", out.content);
    }

    #[test]
    fn bash_reports_the_exit_status_structurally() {
        let f = run(&BashTool::default(), json!({"command": "exit 3"}));
        assert!(
            f.is_error && f.content.contains("status 3"),
            "{}",
            f.content
        );
        assert!(f.content.contains("[exit 3]"), "{}", f.content);
        // Signals are unix-only; on Windows a bash death surfaces as an exit
        // code (MSYS encodes SIGTERM as exit 3840), not a signal.
        #[cfg(unix)]
        {
            let k = run(&BashTool::default(), json!({"command": "kill -TERM $$"}));
            assert!(k.is_error && k.content.contains("signal"), "{}", k.content);
            assert!(k.content.contains("[killed by SIGTERM]"), "{}", k.content);
        }
    }

    #[test]
    fn timeout_kills_the_whole_process_group() {
        // `kill_group` targets -pid, so it reaches the child's own children.
        // The invariant it depends on is that the kill lands while the `Child`
        // is still owned and un-reaped, so the pid is still reserved and can
        // never name somebody else's process.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("still-alive");
        let pid_file = dir.path().join("pid");
        let cmd = format!(
            "(sleep 1; touch '{m}') & echo $$ > '{p}.tmp' && mv '{p}.tmp' '{p}'; sleep 5",
            m = marker.display(),
            p = pid_file.display()
        );
        let t = run(
            &BashTool::default(),
            json!({"command": cmd, "timeout_ms": 300}),
        );
        assert!(
            t.is_error && t.content.contains("timed out"),
            "{}",
            t.content
        );
        #[cfg(unix)]
        {
            let pgid = hotl_platform::testing::wait::value_blocking("the command to start", || {
                hotl_platform::testing::wait::pid_in(&pid_file)
            });
            hotl_platform::testing::wait::until_blocking("the process group to end", || {
                hotl_platform::testing::wait::group_is_gone(pgid)
            });
        }
        #[cfg(windows)]
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(
            !marker.exists(),
            "a grandchild survived the process-group kill"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("still-alive");
        let pid_file = dir.path().join("pid");
        let cmd = format!(
            "(sleep 2; touch '{m}') & echo $$ > '{p}.tmp' && mv '{p}.tmp' '{p}'; sleep 30",
            m = marker.display(),
            p = pid_file.display()
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let cancel = CancellationToken::new();
            let tool = BashTool::default();
            let call = tool.run(json!({"command": cmd, "timeout_ms": 20000}), cancel.clone());
            let started = async {
                let pid = hotl_platform::testing::wait::value("the command to start", || {
                    hotl_platform::testing::wait::pid_in(&pid_file)
                })
                .await;
                cancel.cancel();
                pid
            };
            let (_, pgid) = tokio::join!(call, started);
            hotl_platform::testing::wait::until("the process group to end", || {
                hotl_platform::testing::wait::group_is_gone(pgid)
            })
            .await;
        });
        rt.shutdown_background();
        assert!(
            !marker.exists(),
            "a background child of the cancelled command ran on"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_background_process_holding_the_pipe_does_not_hold_the_call_open() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (out, took) = rt.block_on(async {
            let started = std::time::Instant::now();
            let out = BashTool::default()
                .run(
                    json!({"command": "sleep 30 & echo shell-done", "timeout_ms": 20000}),
                    CancellationToken::new(),
                )
                .await;
            (out, started.elapsed())
        });
        rt.shutdown_background();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("shell-done"), "{}", out.content);
        assert!(
            took < std::time::Duration::from_secs(10),
            "the call waited {took:?} on a pipe its shell no longer holds"
        );
    }

    #[test]
    fn bash_captures_exit_and_timeout() {
        let ok = run(&BashTool::default(), json!({"command": "echo hi"}));
        assert!(!ok.is_error);
        assert!(ok.content.contains("hi"));

        let fail = run(&BashTool::default(), json!({"command": "exit 3"}));
        assert!(fail.is_error && fail.content.contains("status 3"));

        let t = run(
            &BashTool::default(),
            json!({"command": "sleep 5", "timeout_ms": 200}),
        );
        assert!(t.is_error && t.content.contains("timed out"));
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_bash_returns_what_it_printed() {
        let t = run(
            &BashTool::default(),
            json!({"command": "echo before; sleep 5", "timeout_ms": 300}),
        );
        assert!(t.is_error, "{}", t.content);
        assert_eq!(t.facts.exit, None);
        assert!(t.content.contains("before"), "{}", t.content);
        assert!(
            t.content.contains("[timed out after 300ms;"),
            "{}",
            t.content
        );
        assert!(
            t.content.contains("Re-run with a larger `timeout_ms`"),
            "{}",
            t.content
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_bash_returns_what_it_printed() {
        let cancel = CancellationToken::new();
        let sink: crate::ProgressSink = {
            let cancel = cancel.clone();
            Arc::new(move |p: crate::Progress| {
                if p.tail == "before" {
                    cancel.cancel();
                }
            })
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = rt
            .block_on(async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    crate::PROGRESS_SINK.scope(
                        sink,
                        BashTool::default().run(
                            json!({"command": "echo before; sleep 10", "timeout_ms": 15000}),
                            cancel.clone(),
                        ),
                    ),
                )
                .await
            })
            .expect("the cancel did not end the call");
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("before"), "{}", out.content);
        assert!(
            out.content.contains(
                "[cancelled by the user; the command and its child processes were killed]"
            ),
            "{}",
            out.content
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_timeout_zero_is_clamped_not_instant() {
        let out = run(
            &BashTool::default(),
            json!({"command": "echo hi", "timeout_ms": 0}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("hi"), "{}", out.content);
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_bash_with_no_output_says_so() {
        let t = run(
            &BashTool::default(),
            json!({"command": "sleep 5", "timeout_ms": 200}),
        );
        assert!(t.is_error, "{}", t.content);
        assert!(
            t.content
                .starts_with("(no output)\n[timed out after 200ms;"),
            "{}",
            t.content
        );
    }

    fn with_format(format: LineNumbers) -> crate::MinifyConfig {
        crate::MinifyConfig {
            line_numbers: format,
            ..crate::MinifyConfig::default()
        }
    }

    #[hotl_test_macros::test]
    async fn read_numbers_lines_in_each_format() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("two.txt"), "alpha\n\tbeta\n").unwrap();
        for (format, want) in [
            (LineNumbers::Padded, "     1\talpha\n     2\t\tbeta\n"),
            (LineNumbers::Compact, "1\talpha\n2\t\tbeta\n"),
            (LineNumbers::Off, "alpha\n\tbeta\n"),
        ] {
            let out = done(
                read_in(
                    &root,
                    &json!({"path": "two.txt"}),
                    format,
                    &CancellationToken::new(),
                )
                .await,
            );
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(out.content, want, "{format:?}");
        }
    }

    #[hotl_test_macros::test]
    async fn edit_result_lines_use_the_read_format() {
        for (format, want) in [
            (
                LineNumbers::Padded,
                "\n→ result:\n     1\taaa\n     2\tBBB\n     3\tccc\n",
            ),
            (
                LineNumbers::Compact,
                "\n→ result:\n1\taaa\n2\tBBB\n3\tccc\n",
            ),
            (LineNumbers::Off, "\n→ result:\naaa\nBBB\nccc\n"),
        ] {
            let (_o, root, _home) = fsguard::tests::fixture();
            std::fs::write(root.join("f.txt"), "aaa\nbbb\nccc\n").unwrap();
            let edited = edit_in(
                &root,
                GrantedExtras::default(),
                &json!({"path": "f.txt", "old_string": "bbb", "new_string": "BBB"}),
                format,
            )
            .await
            .unwrap_or_else(|e| panic!("{}", e.content));
            assert_eq!(edited.result_lines, want, "{format:?}");
        }
        let missed = not_found(
            "f.txt",
            "aaa\nbbb\nccc\n",
            "aaa\nbbb changed",
            LineNumbers::Compact,
        );
        assert!(missed.contains("\n1\taaa\n2\tbbb\n3\tccc\n"), "{missed}");
    }

    #[hotl_test_macros::test]
    async fn paging_still_works_with_numbers_off() {
        let (_o, root, _home) = fsguard::tests::fixture();
        std::fs::write(root.join("five.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        let out = done(
            read_in(
                &root,
                &json!({"path": "five.txt", "offset": 3, "limit": 2}),
                LineNumbers::Off,
                &CancellationToken::new(),
            )
            .await,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            out.content,
            "three\nfour\n\n[truncated: showing lines 3-4; continue with offset=5]"
        );
    }

    #[test]
    fn the_read_description_matches_the_format() {
        let sentence = "Each line is prefixed with its line number and a tab; do not include that \
                        prefix in `old_string`.";
        for (format, shown) in [
            (LineNumbers::Padded, true),
            (LineNumbers::Compact, true),
            (LineNumbers::Off, false),
        ] {
            let tool = ReadTool {
                minify: with_format(format),
                ..ReadTool::default()
            };
            assert_eq!(
                tool.description().contains(sentence),
                shown,
                "{format:?}: {}",
                tool.description()
            );
            assert!(tool.description().starts_with("Read a text file."));
        }
    }

    #[test]
    fn result_snippet_windows_and_numbers_the_spliced_region() {
        let doc = (1..=10)
            .map(|i| format!("line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        // Splice exactly line 5's text.
        let start = doc.find("line-05").unwrap();
        let end = start + "line-05".len();
        let snip = result_snippet(&doc, start, end, LineNumbers::Padded);
        assert!(snip.starts_with("\n→ result:\n"), "{snip}");
        // ±3 lines of context: 2..=8, 1-based numbering.
        assert!(snip.contains("     2\tline-02"), "{snip}");
        assert!(snip.contains("     5\tline-05"), "{snip}");
        assert!(snip.contains("     8\tline-08"), "{snip}");
        assert!(!snip.contains("line-01"), "{snip}");
        assert!(!snip.contains("line-09"), "{snip}");
    }

    #[test]
    fn result_snippet_caps_a_giant_splice() {
        let doc = (1..=200)
            .map(|i| format!("row-{i:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        let snip = result_snippet(&doc, 0, doc.len(), LineNumbers::Padded);
        let numbered = snip
            .lines()
            .filter(|l| l.trim_start().starts_with(|c: char| c.is_ascii_digit()))
            .count();
        assert_eq!(numbered, SNIPPET_MAX_LINES, "{snip}");
        assert!(snip.contains("… snippet capped"), "{snip}");
    }

    const ENFORCED: SandboxStatus = SandboxStatus::Enforced("seatbelt");

    #[test]
    fn a_denial_under_an_enforced_sandbox_gets_the_hint() {
        let hint = sandbox_denial_hint(
            "mkdir: /Users/you/.cargo/registry: Operation not permitted",
            &ENFORCED,
            Path::new("/work/proj"),
            &[],
        )
        .expect("an enforced-sandbox denial must name the policy");
        assert!(hint.contains("[sandbox].writable"), "{hint}");
        assert!(hint.contains("that directory, or that one file"), "{hint}");
    }

    #[test]
    fn no_hint_when_the_sandbox_is_off_or_the_text_is_clean() {
        let denial = "touch: cannot touch '/etc/x': Permission denied";
        let root = Path::new("/work/proj");
        assert!(sandbox_denial_hint(denial, &SandboxStatus::Disabled, root, &[]).is_none());
        assert!(sandbox_denial_hint(
            denial,
            &SandboxStatus::Unavailable("no mechanism".into()),
            root,
            &[]
        )
        .is_none());
        assert!(sandbox_denial_hint("exit 1: tests failed", &ENFORCED, root, &[]).is_none());
    }

    #[test]
    fn the_sandbox_hint_is_not_added_for_an_ssh_key_refusal() {
        let text = "git@github.com: Permission denied (publickey).\n\
                    fatal: Could not read from remote repository.";
        assert!(sandbox_denial_hint(text, &ENFORCED, Path::new("/work/proj"), &[]).is_none());
    }

    #[test]
    fn the_sandbox_hint_is_not_added_for_a_denied_path_inside_the_workspace() {
        let root = Path::new("/work/proj");
        let inside = "rm: /work/proj/locked.txt: Permission denied";
        assert!(sandbox_denial_hint(inside, &ENFORCED, root, &[]).is_none());
        let granted = "touch: cannot touch '/opt/cache/x': Operation not permitted";
        assert!(sandbox_denial_hint(
            granted,
            &ENFORCED,
            root,
            &[std::path::PathBuf::from("/opt/cache")]
        )
        .is_none());
        let temp = format!(
            "touch: {}/x: Read-only file system",
            std::env::temp_dir()
                .display()
                .to_string()
                .trim_end_matches('/')
        );
        assert!(sandbox_denial_hint(&temp, &ENFORCED, root, &[]).is_none());
    }

    #[test]
    fn the_sandbox_hint_is_added_for_a_relative_path_that_leaves_the_workspace() {
        let root = Path::new("/work/proj");
        let sibling = "sh: ../sibling/out.txt: Operation not permitted";
        assert!(sandbox_denial_hint(sibling, &ENFORCED, root, &[]).is_some());
        let dotted = "touch: /work/proj/../other/x: Operation not permitted";
        assert!(sandbox_denial_hint(dotted, &ENFORCED, root, &[]).is_some());
        let inside = "sh: build/out.txt: Permission denied";
        assert!(sandbox_denial_hint(inside, &ENFORCED, root, &[]).is_none());
    }

    #[test]
    fn the_sandbox_hint_is_added_for_a_rename_save_beside_a_listed_file() {
        let root = Path::new("/work/proj");
        let text = "sed: couldn't open temporary file /home/you/.ssh/sedXk2Q9a: Permission denied";
        let hint = sandbox_denial_hint(text, &ENFORCED, root, &[]).expect("a hint");
        assert!(hint.contains("renaming it over the old one"), "{hint}");
        assert!(hint.contains("needs the directory"), "{hint}");
    }

    #[test]
    fn the_sandbox_hint_is_added_for_a_denied_write_under_home() {
        let root = Path::new("/work/proj");
        let tilde = "error: could not write ~/.npm/_cacache/index: Operation not permitted";
        let home_is_inside_the_temp_folder = hotl_platform::KNOWN_PATHS
            .home()
            .is_some_and(|home| home.starts_with(std::env::temp_dir()));
        assert_eq!(
            sandbox_denial_hint(tilde, &ENFORCED, root, &[]).is_some(),
            !home_is_inside_the_temp_folder
        );
        let quoted = "touch: cannot touch '/home/you/.cache/x': Permission denied";
        assert!(sandbox_denial_hint(quoted, &ENFORCED, root, &[]).is_some());
    }

    #[cfg(unix)]
    fn bash_rooted_at(root: &Path) -> BashTool {
        BashTool {
            root: Arc::from(root),
        }
    }

    #[cfg(unix)]
    fn plain_git_folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git/hooks")).unwrap();
        std::fs::write(dir.path().join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        dir
    }

    #[cfg(unix)]
    const GIT_NOTICE_TAIL: &str = "hotl's own git calls ignore repo hooks and config-run programs; git commands you run yourself will use them.";

    #[test]
    #[cfg(unix)]
    fn a_bash_call_that_edits_git_config_is_flagged() {
        let dir = plain_git_folder();
        let out = run(
            &bash_rooted_at(dir.path()),
            json!({"command": "printf '[core]\\n\\tfsmonitor = ./x\\n' >> .git/config"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.ends_with(&format!(
                "[notice] this command changed .git/config. {GIT_NOTICE_TAIL}"
            )),
            "{}",
            out.content
        );
        assert_eq!(
            out.facts.flag.as_deref(),
            Some("this command changed .git/config")
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_bash_call_that_edits_git_config_and_keeps_its_size_and_time_is_flagged() {
        let dir = plain_git_folder();
        let out = run(
            &bash_rooted_at(dir.path()),
            json!({"command": "cp -p .git/config ref && printf '[core]\\n\\tbare = falsx\\n' > .git/config && touch -r ref .git/config && rm ref"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".git/config")).unwrap(),
            "[core]\n\tbare = falsx\n"
        );
        assert_eq!(
            out.facts.flag.as_deref(),
            Some("this command changed .git/config"),
            "{}",
            out.content
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_same_size_change_through_a_config_symlink_or_to_a_large_hook_is_flagged() {
        let dir = plain_git_folder();
        let real = dir.path().join("real-config");
        std::fs::rename(dir.path().join(".git/config"), &real).unwrap();
        std::os::unix::fs::symlink("../real-config", dir.path().join(".git/config")).unwrap();
        let out = run(
            &bash_rooted_at(dir.path()),
            json!({"command": "cp -p real-config ref && printf '[core]\\n\\tbare = falsx\\n' > real-config && touch -r ref real-config && rm ref"}),
        );
        assert_eq!(
            out.facts.flag.as_deref(),
            Some("this command changed .git/config"),
            "{}",
            out.content
        );
        let big = "a".repeat(2 * 1024 * 1024);
        std::fs::write(dir.path().join(".git/hooks/pre-push"), &big).unwrap();
        let out = run(
            &bash_rooted_at(dir.path()),
            json!({"command": "cp -p .git/hooks/pre-push ref && printf b | dd of=.git/hooks/pre-push bs=1 seek=100 conv=notrunc 2>/dev/null && touch -r ref .git/hooks/pre-push && rm ref"}),
        );
        assert_eq!(
            out.facts.flag.as_deref(),
            Some("this command changed .git/hooks/pre-push"),
            "{}",
            out.content
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_bash_call_that_adds_a_hook_is_flagged() {
        let dir = plain_git_folder();
        let out = run(
            &bash_rooted_at(dir.path()),
            json!({"command": "printf 'echo hi' > .git/hooks/pre-commit; exit 2"}),
        );
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.ends_with(&format!(
                "[notice] this command changed .git/hooks/pre-commit. {GIT_NOTICE_TAIL}"
            )),
            "{}",
            out.content
        );
        assert_eq!(
            out.facts.flag.as_deref(),
            Some("this command changed .git/hooks/pre-commit")
        );
        assert_eq!(out.facts.exit, Some(2));
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    fn an_ordinary_git_commit_is_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        let out = run(
            &bash_rooted_at(dir.path()),
            json!({"command": "unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE; \
                export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1; \
                git add a.txt && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false \
                commit -q -m one && git log --oneline"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("one"), "{}", out.content);
        assert!(!out.content.contains("[notice]"), "{}", out.content);
        assert_eq!(out.facts.flag, None);
    }
}
