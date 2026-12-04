//! Per-sub-agent git worktrees (0024): an isolated child edits its own
//! checkout instead of the parent's working tree, and its diff is applied
//! back — whole, or not at all — when it finishes. Since 0065 the main
//! session can have one too ([`SessionWorktree`]): named, on a branch, not
//! seeded, locked while a session owns it.
//!
//! Owns hotl's "shell out to the git CLI, degrade to `None` if it isn't
//! there" posture via [`git_available`].
//!
//! Two things about the location are load-bearing, not incidental:
//!
//! 1. The worktree is under `<workspace>/.git/`, so it is **inside the kernel
//!    write floor** (`hotl_tools::sandbox` builds that floor from the process
//!    cwd, set once at startup — a path discovered later can never be added).
//! 2. Under `.git/` specifically, so it is already invisible to `git status`,
//!    `glob` (which skips `.git`), and `rg`. A worktree at
//!    `<workspace>/.hotl/` would need a `.git/info/exclude` write, which reads
//!    as cosmetic and is not: delete it later and the parent's `glob`/`grep`
//!    silently return one copy of the repo per live child.
//!
//! Every git invocation here passes an explicit `-C <path>` and never relies
//! on an ambient `GIT_DIR`/`GIT_WORK_TREE` — a repo convention, earned when a
//! test escaped its tempdir through an inherited `GIT_DIR`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use hotl_types::debug_log;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub add: Duration,
    pub apply: Duration,
    pub remove: Duration,
    pub quick: Duration,
}

const ADD: Duration = Duration::from_secs(120);
const APPLY: Duration = Duration::from_secs(60);
const REMOVE: Duration = Duration::from_secs(30);
const QUICK: Duration = Duration::from_secs(5);
const EXIT_GRACE: Duration = Duration::from_millis(100);

impl Default for Limits {
    fn default() -> Self {
        Self {
            add: ADD,
            apply: APPLY,
            remove: REMOVE,
            quick: QUICK,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Git {
    program: PathBuf,
    limits: Limits,
}

impl Git {
    pub fn system() -> Self {
        Self {
            program: PathBuf::from("git"),
            limits: Limits::default(),
        }
    }

    pub fn at(program: impl Into<PathBuf>, limits: Limits) -> Self {
        Self {
            program: program.into(),
            limits,
        }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn available(&self) -> bool {
        self.probe().unwrap_or(false)
    }

    pub fn probe(&self) -> Result<bool, String> {
        static SEEN: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
        let seen = || {
            SEEN.get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        if let Some(known) = seen().get(&self.program) {
            return Ok(*known);
        }
        let found = match run_logged(
            &self.program,
            Path::new("."),
            &["--version"],
            None,
            self.limits.quick,
            false,
        ) {
            Ok(out) => out.status.success(),
            Err(Failed { missing: true, .. }) => false,
            Err(Failed { message, .. }) => return Err(message),
        };
        seen().insert(self.program.clone(), found);
        Ok(found)
    }

    pub fn run(&self, dir: &Path, args: &[&str], limit: Duration) -> Result<Output, String> {
        run_git(&self.program, dir, args, None, limit)
    }

    fn ok(&self, dir: &Path, args: &[&str], limit: Duration) -> Option<Output> {
        self.run(dir, args, limit)
            .ok()
            .filter(|o| o.status.success())
    }

    fn add_worktree(&self, top: &Path, args: &[&str], path: &Path) -> Result<Output, String> {
        let mut add = vec!["worktree", "add", "--no-checkout"];
        add.extend_from_slice(args);
        let added = self.run(top, &add, self.limits.add)?;
        if !added.status.success() {
            return Ok(added);
        }
        let filled = self
            .run(path, &["reset", "--hard", "-q", "HEAD"], self.limits.add)
            .and_then(|out| {
                if out.status.success() {
                    Ok(out)
                } else {
                    Err(format!(
                        "the new worktree could not be filled: {}",
                        git_reason(&out.stderr)
                    ))
                }
            });
        if filled.is_err() {
            let path_s = path.display().to_string();
            let _ = self.run(
                top,
                &["worktree", "remove", "--force", "--force", &path_s],
                self.limits.remove,
            );
            let _ = std::fs::remove_dir_all(path);
            let _ = self.run(top, &["worktree", "prune"], self.limits.remove);
        }
        filled
    }

    fn checked(&self, dir: &Path, args: &[&str], limit: Duration) -> Result<Output, String> {
        let out = self.run(dir, args, limit)?;
        if out.status.success() {
            Ok(out)
        } else {
            Err(git_reason(&out.stderr))
        }
    }
}

pub fn git_available() -> bool {
    Git::system().available()
}

struct Failed {
    missing: bool,
    message: String,
}

fn run_git(
    program: &Path,
    dir: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    limit: Duration,
) -> Result<Output, String> {
    run_logged(program, dir, args, stdin, limit, true).map_err(|f| f.message)
}

fn run_logged(
    program: &Path,
    dir: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    limit: Duration,
    local: bool,
) -> Result<Output, Failed> {
    let started = debug_log::clock();
    let result = run_bounded(program, dir, args, stdin, limit, local);
    debug_log::waited(
        "git",
        started,
        matches!(&result, Ok(o) if o.status.success()),
        || match &result {
            Ok(o) => format!("{}, exit {}", shown(dir, args), exit_code(o)),
            Err(e) => format!("{}, {}", shown(dir, args), e.message),
        },
    );
    result
}

fn git_command(program: &Path, dir: &Path, local: bool) -> Result<Command, Failed> {
    let mut cmd = Command::new(program);
    if !local {
        cmd.arg("-C").arg(dir);
        return Ok(cmd);
    }
    let helper = hotl_platform::git::local_command(dir).map_err(|e| Failed {
        missing: false,
        message: e.to_string(),
    })?;
    cmd.args(helper.get_args());
    for (key, value) in helper.get_envs() {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    Ok(cmd)
}

fn shown(dir: &Path, args: &[&str]) -> String {
    format!("git -C {} {}", dir.display(), args.join(" "))
}

fn exit_code(out: &Output) -> String {
    out.status
        .code()
        .map_or_else(|| "none".to_string(), |c| c.to_string())
}

#[allow(clippy::disallowed_methods)]
fn run_bounded(
    program: &Path,
    dir: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    limit: Duration,
    local: bool,
) -> Result<Output, Failed> {
    let mut child = git_command(program, dir, local)?
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .stdin(match stdin {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Failed {
            missing: e.kind() == std::io::ErrorKind::NotFound,
            message: format!("could not run git: {e}"),
        })?;
    debug_log::spawned("git", Some(child.id()), || shown(dir, args));
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Failed {
                        missing: false,
                        message: timed_out(args, limit),
                    });
                }
                std::thread::sleep(pause.min(deadline - now));
                pause = (pause * 2).min(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(Failed {
                    missing: false,
                    message: format!("could not run git: {e}"),
                });
            }
        }
    };
    Ok(Output {
        status,
        stdout: stdout.finish(deadline),
        stderr: stderr.finish(deadline),
    })
}

struct Drained {
    bytes: std::sync::Arc<Mutex<Vec<u8>>>,
    thread: std::thread::JoinHandle<()>,
}

impl Drained {
    fn finish(self, deadline: Instant) -> Vec<u8> {
        self.finish_within(deadline, EXIT_GRACE)
    }

    #[allow(clippy::disallowed_methods)]
    fn finish_within(self, deadline: Instant, grace: Duration) -> Vec<u8> {
        let deadline = deadline.max(Instant::now() + grace);
        let mut pause = Duration::from_millis(1);
        while !self.thread.is_finished() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep(pause.min(deadline - now));
            pause = (pause * 2).min(Duration::from_millis(20));
        }
        std::mem::take(&mut *self.bytes.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> Drained {
    let bytes = std::sync::Arc::new(Mutex::new(Vec::new()));
    let sink = bytes.clone();
    let thread = std::thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    Drained { bytes, thread }
}

fn timed_out(args: &[&str], limit: Duration) -> String {
    let sub = match args {
        ["worktree", second, ..] => format!("worktree {second}"),
        [first, ..] => (*first).to_string(),
        [] => String::new(),
    };
    let ms = limit.as_millis();
    let limit = if ms.is_multiple_of(1000) {
        format!("{} s", ms / 1000)
    } else {
        format!("{ms} ms")
    };
    format!("git {sub} did not finish in {limit}")
}

/// Where child worktrees live, relative to the workspace root.
const WORKTREE_DIR: &str = ".git/hotl-worktrees";
/// The same, relative to the git dir.
const WORKTREE_SUBDIR: &str = "hotl-worktrees";

/// `rev-parse --show-toplevel`, canonical. `None` outside a git worktree.
fn toplevel(dir: &Path) -> Option<PathBuf> {
    toplevel_with(&Git::system(), dir).ok().flatten()
}

fn toplevel_with(git: &Git, dir: &Path) -> Result<Option<PathBuf>, String> {
    let out = git.run(dir, &["rev-parse", "--show-toplevel"], git.limits.quick)?;
    if !out.status.success() {
        return Ok(None);
    }
    let Ok(text) = String::from_utf8(out.stdout) else {
        return Ok(None);
    };
    let top = PathBuf::from(text.trim());
    Ok(Some(dunce::canonicalize(&top).unwrap_or(top)))
}

/// The repository's one `.git` directory, absolute — the main checkout's even
/// when `dir` is a linked worktree. `--git-common-dir` is relative unless
/// `--path-format=absolute` (git ≥ 2.31), so both spellings are handled.
fn git_common_dir(toplevel: &Path) -> Option<PathBuf> {
    git_common_dir_with(&Git::system(), toplevel).ok()
}

fn git_common_dir_with(git: &Git, toplevel: &Path) -> Result<PathBuf, String> {
    let quick = git.limits.quick;
    let first = git.run(
        toplevel,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        quick,
    )?;
    let out = if first.status.success() {
        first
    } else {
        git.checked(toplevel, &["rev-parse", "--git-common-dir"], quick)?
    };
    let raw = PathBuf::from(
        String::from_utf8(out.stdout)
            .map_err(|_| "git rev-parse printed a path that is not UTF-8".to_string())?
            .trim(),
    );
    let abs = if raw.is_absolute() {
        raw
    } else {
        toplevel.join(raw)
    };
    Ok(dunce::canonicalize(&abs).unwrap_or(abs))
}

pub struct Worktree {
    path: PathBuf,
    workspace: PathBuf,
    git: Git,
    /// Tree OID of the seeded state. The child's diff is taken against this,
    /// never against `HEAD` — see [`Worktree::create`] step 5.
    baseline: String,
    /// Entries the seed could not carry across, one human-readable line each.
    ///
    /// Non-empty means the child started from *less* than the parent's working
    /// tree, which is a degradation the caller has to be able to say out loud.
    skipped: Vec<String>,
    owner: String,
}

impl Worktree {
    /// Creates the worktree **and seeds it with the parent's live working
    /// tree**.
    pub fn create(
        workspace: &Path,
        id: &str,
        parent_session: &str,
    ) -> Result<Result<Self, String>, String> {
        Self::create_with(&Git::system(), workspace, id, parent_session)
    }

    pub fn create_with(
        git: &Git,
        workspace: &Path,
        id: &str,
        parent_session: &str,
    ) -> Result<Result<Self, String>, String> {
        if !git.probe()? {
            return Ok(Err("git is not on PATH".into()));
        }
        // Not inside a git worktree ⇒ nothing to isolate against.
        let Some(top) = toplevel_with(git, workspace)? else {
            return Ok(Err(format!(
                "{} is not inside a git repository",
                workspace.display()
            )));
        };
        // From below the toplevel the child would land outside the kernel
        // floor (the process cwd): degrade to shared-cwd (0065 T2).
        let here = match dunce::canonicalize(workspace) {
            Ok(here) => here,
            Err(e) => {
                return Ok(Err(format!(
                    "the working directory {} could not be read: {e}",
                    workspace.display()
                )))
            }
        };
        if here != top {
            return Ok(Err(format!(
                "hotl was started below the repository root {}",
                top.display()
            )));
        }
        let workspace = top;
        // Under the **common** git dir, not `<toplevel>/.git`: inside a linked
        // worktree (a 0065 session) `.git` is a file, and the common dir is
        // the main repo's — still under the floor (0065 T2).
        let path = git_common_dir_with(git, &workspace)
            .map_err(|e| format!("the repository's .git folder could not be found: {e}"))?
            .join(WORKTREE_SUBDIR)
            .join(id);
        let path_s = path.display().to_string();
        let wt = Self {
            path,
            workspace,
            git: git.clone(),
            baseline: String::new(),
            skipped: Vec::new(),
            owner: parent_session.to_string(),
        };
        // `--detach`: no branch is created, so the user's ref namespace stays
        // clean. The id is a fresh ULID per child — `worktree add` refuses an
        // existing path and reuse is never attempted.
        let added = git.add_worktree(&wt.workspace, &["--detach", &path_s, "HEAD"], &wt.path);
        let added = match added {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(format!(
                "git worktree add failed: {}",
                git_reason(&out.stderr)
            )),
            Err(e) => Err(e),
        };
        if let Err(e) = added {
            wt.remove();
            return Err(e);
        }
        let reason = child_lock_reason(parent_session, std::process::id());
        let locked = git.run(
            &wt.workspace,
            &["worktree", "lock", "--reason", &reason, &path_s],
            git.limits.quick,
        );
        let locked = match locked {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(git_reason(&out.stderr)),
            Err(e) => Err(e),
        };
        if let Err(e) = locked {
            wt.remove();
            return Err(format!("the new worktree could not be locked: {e}"));
        }
        match wt.seed() {
            Ok((baseline, skipped)) => Ok(Ok(Self {
                baseline,
                skipped,
                ..wt
            })),
            Err(e) => {
                wt.remove();
                Err(format!(
                    "your uncommitted changes could not be copied into the worktree: {e}"
                ))
            }
        }
    }

    /// Steps 3–5 of `create`: carry the parent's uncommitted state across, then
    /// record what the child started from.
    fn seed(&self) -> Result<(String, Vec<String>), String> {
        let limit = self.git.limits.apply;
        // 3. Tracked changes — modifications, deletions, and mode changes, all
        //    in one patch. `--binary` is not optional: without it a dirty
        //    binary file fails to seed and the child silently sees the `HEAD`
        //    version. The patch moves over **stdin**; `git -C <dir> apply
        //    p.patch` would resolve `p.patch` inside `<dir>`.
        let tracked = self.git.checked(
            &self.workspace,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                hotl_platform::git::IGNORE_SUBMODULES,
                "HEAD",
                "--binary",
            ],
            limit,
        )?;
        if !tracked.stdout.is_empty() {
            apply_patch(&self.git, &self.path, &tracked.stdout)?;
        }

        // 4. Untracked-but-not-ignored files. Ignored files are deliberately
        //    left behind — that is what makes `target/` and `node_modules/`
        //    free. The cost is real and documented: a child cannot read
        //    `.env` either.
        //    `-z` because a filename may contain a newline.
        let others = self.git.checked(
            &self.workspace,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            limit,
        )?;
        let mut skipped = Vec::new();
        for name in others.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let rel = Path::new(
                std::str::from_utf8(name)
                    .map_err(|_| "an untracked file name is not UTF-8".to_string())?,
            );
            let from = self.workspace.join(rel);
            match copy_preserving_symlinks(&from, &self.path.join(rel)) {
                Some(Seeded::Copied) => {}
                Some(Seeded::Skipped(why)) => skipped.push(why),
                None => {
                    return Err(format!(
                        "could not copy {} into the sub-agent's worktree",
                        from.display()
                    ))
                }
            }
        }
        // The worktree lives under `.git/`, which `ls-files --others` never
        // lists — so no self-copy guard is needed. Second dividend of the
        // location choice.

        // 5. Record the baseline. A **tree** object, not a commit: no
        //    `user.email` requirement, no `pre-commit`/`commit-msg` hook fired
        //    in the user's repo, no ref moved. The objects become unreachable
        //    when the worktree is removed and are collected by the next `git gc`.
        //
        //    Without this the child's diff would replay the seeded parent
        //    changes back into the parent: `diff --cached` against `HEAD`
        //    cannot tell the child's edits from the seed.
        self.git.checked(&self.path, &["add", "-A"], limit)?;
        let tree = self.git.checked(&self.path, &["write-tree"], limit)?;
        let tree = String::from_utf8(tree.stdout)
            .map_err(|_| "git write-tree printed a name that is not UTF-8".to_string())?;
        Ok((tree.trim().to_string(), skipped))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What the seed could not carry across. Empty on a clean seed.
    pub fn skipped(&self) -> &[String] {
        &self.skipped
    }

    /// The child's own work as a patch. Staged first, so files the child
    /// created appear; taken against `baseline`, so the seeded parent state
    /// does not. `None` = the child changed nothing.
    pub fn diff(&self) -> Option<String> {
        self.patch().ok().flatten()
    }

    fn patch(&self) -> Result<Option<String>, String> {
        if !self.path.join(".git").is_file() {
            return Err(format!(
                "the sub-agent's worktree {} has lost its .git file, so hotl did not read its changes; the folder is kept",
                self.path.display()
            ));
        }
        let limit = self.git.limits.apply;
        self.git.checked(&self.path, &["add", "-A"], limit)?;
        let out = self.git.checked(
            &self.path,
            &[
                "diff-index",
                "--no-ext-diff",
                "--no-textconv",
                hotl_platform::git::IGNORE_SUBMODULES,
                "-p",
                "--binary",
                "--cached",
                &self.baseline,
            ],
            limit,
        )?;
        let patch = String::from_utf8(out.stdout)
            .map_err(|_| "the sub-agent's diff is not UTF-8".to_string())?;
        Ok((!patch.trim().is_empty()).then_some(patch))
    }

    /// Applies the child's diff to the parent's working tree.
    ///
    /// INVARIANT: all-or-nothing, and the index is never touched. `--check`
    /// first for a clean diagnosis, then plain `git apply` — never `--3way`
    /// (writes conflict markers on failure, implies `--index` so every applied
    /// file is left staged on success, and refuses outright on a dirty parent,
    /// which is hotl's normal case) and never `--reject`. `Ok(n)` = n files
    /// changed; `Err(msg)` = nothing applied, parent working tree **and** index
    /// byte-for-byte untouched. Enforced by
    /// `apply_to_workspace_on_conflict_leaves_the_parent_untouched` and
    /// `apply_to_workspace_stages_nothing_on_success`.
    pub fn apply_to_workspace(&self) -> Result<usize, String> {
        let Some(patch) = self.patch()? else {
            return Ok(0);
        };
        let bytes = patch.as_bytes();
        let files = patch
            .lines()
            .filter(|l| l.starts_with("diff --git "))
            .count();

        let check = apply_patch_args(&self.git, &self.workspace, bytes, &["--check"])?;
        if !check.status.success() {
            return Err(apply_reason(&check.stderr));
        }
        let out = apply_patch_args(&self.git, &self.workspace, bytes, &[])?;
        if !out.status.success() {
            return Err(apply_reason(&out.stderr));
        }
        Ok(files)
    }

    /// `git worktree remove --force` then `prune`. Infallible from the
    /// caller's view: a leaked worktree is a wart, not a failure worth
    /// propagating into a sub-agent's result.
    pub fn remove(self) {
        let limit = self.git.limits.remove;
        let path_s = self.path.display().to_string();
        let _ = self
            .git
            .run(&self.workspace, &["worktree", "unlock", &path_s], limit);
        let _ = self.git.run(
            &self.workspace,
            &["worktree", "remove", "--force", "--force", &path_s],
            limit,
        );
        let _ = std::fs::remove_dir_all(&self.path);
        let _ = self.git.run(&self.workspace, &["worktree", "prune"], limit);
    }

    pub fn mark_kept(&self) {
        let limit = self.git.limits.remove;
        let path_s = self.path.display().to_string();
        let _ = self
            .git
            .run(&self.workspace, &["worktree", "unlock", &path_s], limit);
        let _ = self.git.run(
            &self.workspace,
            &[
                "worktree",
                "lock",
                "--reason",
                &kept_lock_reason(&self.owner),
                &path_s,
            ],
            limit,
        );
    }
}

/// Where a session worktree lives (0065): the same directory as the
/// children's, named after its branch.
pub fn session_path(toplevel: &Path, name: &str) -> PathBuf {
    match git_common_dir(toplevel) {
        Some(common) => common.join(WORKTREE_SUBDIR).join(name),
        None => toplevel.join(WORKTREE_DIR).join(name),
    }
}

/// The branch `-w` with no name uses: never collides with a human's.
pub fn derived_branch(session_id: &str) -> String {
    format!("hotl/{session_id}")
}

/// The main session's git worktree (0065): on a branch, named, not seeded,
/// locked with the session's id and pid while the session owns it. A
/// [`Worktree`] (a child's) is none of those, so the two stay two types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWorktree {
    path: PathBuf,
    workspace: PathBuf,
    branch: String,
}

/// How [`SessionWorktree::reopen`] found the worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reopened {
    Existing,
    /// The directory was gone; `worktree add <path> <branch>` brought it back.
    RecreatedFromBranch,
}

/// One row of `git worktree list --porcelain` under `.git/hotl-worktrees/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub path: PathBuf,
    pub branch: Option<String>,
    /// `Some` only for a lock hotl wrote; a foreign reason reads as `None`.
    pub lock: Option<Lock>,
    pub foreign_lock: Option<String>,
}

/// The ownership record a session leaves in `git worktree lock --reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    pub session_id: String,
    pub pid: Option<u32>,
    pub kind: LockKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    Session,
    Child,
    Kept,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Free,
    Hotl(Lock),
    Other(String),
}

/// A locked [`SessionWorktree`]: the lock is released when this drops (a
/// clean exit). A crash keeps it, and `hotl gc` reads the dead pid.
#[derive(Debug)]
pub struct Leased {
    wt: SessionWorktree,
    session_id: String,
}

impl Leased {
    pub fn worktree(&self) -> &SessionWorktree {
        &self.wt
    }
    pub fn path(&self) -> &Path {
        self.wt.path()
    }
    pub fn branch(&self) -> &str {
        self.wt.branch()
    }
}

impl Drop for Leased {
    fn drop(&mut self) {
        self.wt.unlock(&self.session_id);
    }
}

impl SessionWorktree {
    /// The checks `open` would fail on that need no session yet (0065 T5):
    /// git present, `workspace` the repo toplevel, and the branch name (when
    /// known) well-formed. Run before a log is minted so a refusal leaves
    /// nothing behind.
    pub fn precheck(workspace: &Path, branch: Option<&str>) -> Result<(), String> {
        if !git_available() {
            return Err("git is not on PATH, so a worktree cannot be made".into());
        }
        let top = toplevel(workspace)
            .ok_or_else(|| format!("{} is not inside a git repository", workspace.display()))?;
        let here = dunce::canonicalize(workspace).map_err(|e| e.to_string())?;
        if here != top {
            return Err(format!(
                "run hotl -w from the repository root: {}",
                top.display()
            ));
        }
        if let Some(branch) = branch {
            if git_ok(&top, &["check-ref-format", "--branch", branch], QUICK).is_none() {
                return Err(format!("`{branch}` is not a valid git branch name"));
            }
        }
        Ok(())
    }

    /// Lock it for `session_id` and hand back the guard that unlocks on drop.
    pub fn lease(self, session_id: &str) -> Result<Leased, String> {
        self.lock(session_id)?;
        Ok(Leased {
            wt: self,
            session_id: session_id.to_string(),
        })
    }

    pub fn lease_after(self, session_id: &str, previous: &str) -> Result<Leased, String> {
        self.lock_after(session_id, Some(previous))?;
        Ok(Leased {
            wt: self,
            session_id: session_id.to_string(),
        })
    }

    /// `git -C <workspace> worktree add -b <branch> <path> HEAD` — the local
    /// `HEAD`, never a remote ref. A branch that already exists and is free is
    /// reused (`worktree add <path> <branch>`), which is what resume relies on.
    /// `Err` is one plain sentence: git missing, `workspace` not the repo
    /// toplevel, a bad branch name, the path taken, or the branch checked out
    /// elsewhere.
    pub fn open(workspace: &Path, branch: &str) -> Result<Self, String> {
        Self::open_with(&Git::system(), workspace, branch)
    }

    pub fn open_with(git: &Git, workspace: &Path, branch: &str) -> Result<Self, String> {
        if !git.probe()? {
            return Err("git is not on PATH, so a worktree cannot be made".into());
        }
        let top = toplevel_with(git, workspace)?
            .ok_or_else(|| format!("{} is not inside a git repository", workspace.display()))?;
        let here = dunce::canonicalize(workspace).map_err(|e| e.to_string())?;
        if here != top {
            return Err(format!(
                "run hotl -w from the repository root: {}",
                top.display()
            ));
        }
        if git
            .ok(
                &top,
                &["check-ref-format", "--branch", branch],
                git.limits.quick,
            )
            .is_none()
        {
            return Err(format!("`{branch}` is not a valid git branch name"));
        }
        let path = session_path(&top, branch);
        if path.exists() {
            return Err(format!(
                "{} already exists; `hotl -r` reopens a session's worktree, `hotl gc` removes a stale one",
                path.display()
            ));
        }
        let path_s = path.display().to_string();
        // A fresh branch first; an existing one is reused if nothing has it
        // checked out. git's own stderr becomes the sentence either way.
        let had_branch = git
            .run(
                &top,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ],
                git.limits.quick,
            )
            .map_or(true, |o| o.status.success());
        let abandon = |made_branch: bool| {
            let limit = git.limits.remove;
            let _ = git.run(
                &top,
                &["worktree", "remove", "--force", "--force", &path_s],
                limit,
            );
            let _ = std::fs::remove_dir_all(&path);
            let _ = git.run(&top, &["worktree", "prune"], limit);
            if made_branch {
                let _ = git.run(&top, &["branch", "-D", branch], limit);
            }
        };
        let fresh = git
            .add_worktree(&top, &["-b", branch, &path_s, "HEAD"], &path)
            .inspect_err(|_| abandon(!had_branch))?;
        if !fresh.status.success() {
            let reuse = git
                .add_worktree(&top, &[&path_s, branch], &path)
                .inspect_err(|_| abandon(false))?;
            if !reuse.status.success() {
                let why = first_line(&reuse.stderr)
                    .or_else(|| first_line(&fresh.stderr))
                    .unwrap_or_else(|| NO_REASON.to_string());
                return Err(format!("could not open a worktree on `{branch}`: {why}"));
            }
        }
        Ok(Self {
            path,
            workspace: top,
            branch: branch.to_string(),
        })
    }

    /// Reopen a known pair. A directory that is gone is recreated from its
    /// branch (the work is on the branch; the directory is disposable); a
    /// branch that is gone is an `Err`.
    pub fn reopen(workspace: &Path, path: &Path, branch: &str) -> Result<(Self, Reopened), String> {
        if !git_available() {
            return Err("git is not on PATH, so a worktree cannot be reopened".into());
        }
        let top = toplevel(workspace)
            .ok_or_else(|| format!("{} is not inside a git repository", workspace.display()))?;
        let registered = list_session_worktrees(&top)
            .into_iter()
            .any(|l| l.path == path && path.is_dir());
        if registered {
            return Ok((
                Self {
                    path: path.to_path_buf(),
                    workspace: top,
                    branch: branch.to_string(),
                },
                Reopened::Existing,
            ));
        }
        if git_ok(
            &top,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
            QUICK,
        )
        .is_none()
        {
            return Err(format!("branch `{branch}` no longer exists"));
        }
        // The lock reason outlives the directory; `prune` clears the stale
        // registration or `worktree add` reports the path as taken.
        let _ = git_ok(&top, &["worktree", "prune"], REMOVE);
        let out = Git::system().add_worktree(&top, &[&path.display().to_string(), branch], path)?;
        if !out.status.success() {
            return Err(format!(
                "could not recreate the worktree on `{branch}`: {}",
                git_reason(&out.stderr)
            ));
        }
        Ok((
            Self {
                path: path.to_path_buf(),
                workspace: top,
                branch: branch.to_string(),
            },
            Reopened::RecreatedFromBranch,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn branch(&self) -> &str {
        &self.branch
    }
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn lock(&self, session_id: &str) -> Result<(), String> {
        self.lock_after(session_id, None)
    }

    fn lock_after(&self, session_id: &str, previous: Option<&str>) -> Result<(), String> {
        let me = std::process::id();
        let path_s = self.path.display().to_string();
        match self.held() {
            Held::Free => {}
            Held::Hotl(lock) if self.is_mine(&lock, session_id) => return Ok(()),
            Held::Hotl(lock)
                if (lock.kind != LockKind::Kept && !lock_is_live(&lock))
                    || previous.is_some_and(|p| self.is_mine(&lock, p)) =>
            {
                let _ = git_ok(&self.workspace, &["worktree", "unlock", &path_s], REMOVE);
            }
            other => return Err(self.refusal(other)),
        }
        let out = git(
            &self.workspace,
            &[
                "worktree",
                "lock",
                "--reason",
                &lock_reason(session_id, me),
                &path_s,
            ],
            REMOVE,
        )?;
        if out.status.success() {
            return Ok(());
        }
        match self.held() {
            Held::Hotl(lock) if self.is_mine(&lock, session_id) => Ok(()),
            Held::Free => Err(format!(
                "worktree {} could not be locked: {}",
                self.path.display(),
                git_reason(&out.stderr)
            )),
            other => Err(self.refusal(other)),
        }
    }

    pub fn unlock(&self, session_id: &str) {
        if let Held::Hotl(lock) = self.held() {
            if self.is_mine(&lock, session_id) {
                let _ = git_ok(
                    &self.workspace,
                    &["worktree", "unlock", &self.path.display().to_string()],
                    REMOVE,
                );
            }
        }
    }

    fn is_mine(&self, lock: &Lock, session_id: &str) -> bool {
        lock.kind == LockKind::Session
            && lock.session_id == session_id
            && lock.pid == Some(std::process::id())
    }

    fn held(&self) -> Held {
        let Some(out) = git_ok(&self.workspace, &["worktree", "list", "--porcelain"], QUICK) else {
            return Held::Free;
        };
        let canon = dunce::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        for (path, _, locked) in worktree_blocks(&String::from_utf8_lossy(&out.stdout)) {
            let here = dunce::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if here == canon || path == self.path {
                return match locked {
                    None => Held::Free,
                    Some(reason) => match parse_lock_reason(&reason) {
                        Some(lock) => Held::Hotl(lock),
                        None => Held::Other(reason),
                    },
                };
            }
        }
        Held::Free
    }

    fn refusal(&self, held: Held) -> String {
        let path = self.path.display();
        match held {
            Held::Hotl(Lock {
                session_id,
                pid: Some(pid),
                ..
            }) => format!("worktree {path} is in use by session {session_id} (pid {pid})"),
            Held::Hotl(lock) => format!(
                "worktree {path} was kept after a merge conflict in session {}; remove it with hotl gc",
                lock.session_id
            ),
            Held::Other(reason) => {
                let reason = if reason.is_empty() {
                    "no reason given".to_string()
                } else {
                    reason
                };
                format!(
                    "worktree {path} is locked by something other than hotl ({reason}); unlock it with git worktree unlock"
                )
            }
            Held::Free => format!("worktree {path} could not be locked"),
        }
    }
}

fn lock_is_live(lock: &Lock) -> bool {
    lock.pid.is_some_and(hotl_platform::process::pid_alive)
}

fn lock_reason(session_id: &str, pid: u32) -> String {
    format!("hotl {session_id} pid {pid}")
}

fn child_lock_reason(parent_session: &str, pid: u32) -> String {
    format!("hotl-child {parent_session} pid {pid}")
}

fn kept_lock_reason(parent_session: &str) -> String {
    format!("hotl-kept {parent_session}")
}

fn parse_lock_reason(reason: &str) -> Option<Lock> {
    let mut words = reason.split_whitespace();
    let kind = match words.next()? {
        "hotl" => LockKind::Session,
        "hotl-child" => LockKind::Child,
        "hotl-kept" => LockKind::Kept,
        _ => return None,
    };
    let session_id = words.next()?.to_string();
    let pid = match kind {
        LockKind::Kept => None,
        _ => {
            (words.next()? == "pid").then_some(())?;
            Some(words.next()?.parse().ok()?)
        }
    };
    words.next().is_none().then_some(Lock {
        session_id,
        pid,
        kind,
    })
}

/// The session worktrees of the repository `workspace` is in: every entry of
/// `git worktree list --porcelain` under `.git/hotl-worktrees/`.
pub fn list_session_worktrees(workspace: &Path) -> Vec<Listed> {
    let Some(top) = toplevel(workspace) else {
        return Vec::new();
    };
    let Some(common) = git_common_dir(&top) else {
        return Vec::new();
    };
    let under = common.join(WORKTREE_SUBDIR);
    let Some(out) = git_ok(&top, &["worktree", "list", "--porcelain"], QUICK) else {
        return Vec::new();
    };
    parse_worktree_list(&String::from_utf8_lossy(&out.stdout), &under)
}

/// The porcelain format: blocks separated by a blank line; `worktree <path>`,
/// `HEAD <sha>`, `branch refs/heads/<b>` or `detached`, `locked` alone or
/// `locked <reason>`.
fn parse_worktree_list(text: &str, under: &Path) -> Vec<Listed> {
    let mut out = Vec::new();
    for (path, branch, locked) in worktree_blocks(text) {
        let canon = dunce::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if canon.starts_with(under) || path.starts_with(under) {
            let lock = locked.as_deref().and_then(parse_lock_reason);
            out.push(Listed {
                path: canon,
                branch,
                foreign_lock: locked.filter(|_| lock.is_none()),
                lock,
            });
        }
    }
    out
}

fn worktree_blocks(text: &str) -> Vec<(PathBuf, Option<String>, Option<String>)> {
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let mut path: Option<PathBuf> = None;
        let mut branch = None;
        let mut locked = None;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                branch = Some(b.to_string());
            } else if let Some(rest) = line.strip_prefix("locked") {
                locked = Some(rest.trim().to_string());
            }
        }
        if let Some(path) = path {
            out.push((path, branch, locked));
        }
    }
    out
}

fn git(dir: &Path, args: &[&str], limit: Duration) -> Result<Output, String> {
    Git::system().run(dir, args, limit)
}

/// `git`, but a non-zero exit is a failure too. `git` alone only reports
/// whether the process spawned — the distinction that made T2-15b silent.
fn git_ok(dir: &Path, args: &[&str], limit: Duration) -> Option<Output> {
    Git::system().ok(dir, args, limit)
}

fn apply_patch(git: &Git, dir: &Path, patch: &[u8]) -> Result<(), String> {
    let out = apply_patch_args(git, dir, patch, &[])?;
    if out.status.success() {
        Ok(())
    } else {
        Err(apply_reason(&out.stderr))
    }
}

/// The one place a patch reaches git. Always over **stdin**: `git -C <dir>
/// apply p.patch` resolves `p.patch` relative to `<dir>`, which reads the
/// wrong file (or none) — loudly in a test, silently in a repo that happens
/// to contain a matching name.
fn apply_patch_args(git: &Git, dir: &Path, patch: &[u8], extra: &[&str]) -> Result<Output, String> {
    let mut args = vec!["apply", "--binary"];
    args.extend_from_slice(extra);
    args.push("-");
    run_git(&git.program, dir, &args, Some(patch), git.limits.apply)
}

/// What became of one seeded entry, when the outcome is survivable.
enum Seeded {
    Copied,
    /// The entry was left out of the child and the caller must say so.
    ///
    /// There is deliberately **no** variant that falls back to copying a
    /// symlink's contents: materializing the target's bytes inside the child is
    /// exactly the out-of-repo smuggling `copy_preserving_symlinks` exists to
    /// prevent, and doing it quietly would turn a visible degradation into an
    /// invisible one.
    Skipped(String),
}

/// Copy `from` to `to`, creating parent directories. A symlink is recreated as
/// a symlink: a naive copy would dereference it and materialize the target's
/// bytes inside the child, which is both wrong and a way to smuggle a file
/// from outside the repo into the diff.
fn copy_preserving_symlinks(from: &Path, to: &Path) -> Option<Seeded> {
    let meta = std::fs::symlink_metadata(from).ok()?;
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(from).ok()?;
        let _ = std::fs::remove_file(to);
        if let Err(e) = create_symlink(&target, to, from) {
            if is_privilege_not_held(&e) {
                return Some(Seeded::Skipped(format!(
                    "{}: not seeded — creating a symlink on Windows needs Developer Mode or \
                     SeCreateSymbolicLinkPrivilege",
                    from.display()
                )));
            }
            return None;
        }
    } else if meta.is_dir() {
        return Some(Seeded::Skipped(format!(
            "{}: nested repository not copied",
            from.display()
        )));
    } else if meta.is_file() {
        std::fs::copy(from, to).ok()?;
    }
    Some(Seeded::Copied)
}

#[cfg(unix)]
fn create_symlink(target: &Path, to: &Path, _from: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, to)
}

/// Windows wants the link kind up front, and gets it wrong in a way that
/// matters: a file symlink pointing at a directory does not resolve. Decide
/// from what the *source* link resolves to, which is `target` interpreted
/// relative to the original link's parent.
#[cfg(windows)]
fn create_symlink(target: &Path, to: &Path, from: &Path) -> std::io::Result<()> {
    let resolved = from.parent().map(|p| p.join(target));
    let is_dir = resolved
        .and_then(|p| std::fs::metadata(p).ok())
        .is_some_and(|m| m.is_dir());
    if is_dir {
        std::os::windows::fs::symlink_dir(target, to)
    } else {
        std::os::windows::fs::symlink_file(target, to)
    }
}

/// `ERROR_PRIVILEGE_NOT_HELD`. On a stock Windows install this is the *default*
/// outcome rather than an exotic one — symlink creation is an administrator
/// privilege unless Developer Mode is on — which is why it degrades to a
/// reported skip instead of failing the whole worktree build.
fn is_privilege_not_held(e: &std::io::Error) -> bool {
    cfg!(windows) && e.raw_os_error() == Some(1314)
}

const NO_REASON: &str = "git gave no reason";

fn first_line(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn git_reason(stderr: &[u8]) -> String {
    first_line(stderr).unwrap_or_else(|| NO_REASON.to_string())
}

fn apply_reason(stderr: &[u8]) -> String {
    first_line(stderr).unwrap_or_else(|| "git apply failed".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) -> Option<Output> {
        super::git_ok(dir, args, APPLY)
    }

    fn repo() -> Option<tempfile::TempDir> {
        let tmp = hotl_platform::testing::git::scratch_repo()?;
        let dir = tmp.path();
        std::fs::write(dir.join("b.txt"), "b1\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        hotl_platform::testing::git::commit_all(dir, "seed");
        Some(tmp)
    }

    macro_rules! repo_or_skip {
        () => {
            match repo() {
                Some(r) => r,
                None => return,
            }
        };
    }

    fn worktree_count(dir: &Path) -> usize {
        let out = git_ok(dir, &["worktree", "list"]).unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    fn staged(dir: &Path) -> String {
        let out = git_ok(dir, &["diff", "--cached", "--name-only"]).unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn create_then_remove_leaves_no_registration() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        assert_eq!(worktree_count(root), 1);
        let wt = Worktree::create(root, "01JTESTA", "01JPARENT")
            .unwrap()
            .unwrap();
        assert!(wt.path().is_dir());
        assert_eq!(worktree_count(root), 2);
        let path = wt.path().to_path_buf();
        wt.remove();
        assert_eq!(worktree_count(root), 1);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn adding_a_child_worktree_runs_no_repo_hook() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let markers = tempfile::tempdir().unwrap();
        let hooks = root.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        for name in [
            "post-checkout",
            "post-index-change",
            "reference-transaction",
        ] {
            let hook = hooks.join(name);
            std::fs::write(
                &hook,
                format!(
                    "#!/bin/sh\ntouch '{}'\n",
                    markers.path().join(name).display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(root.join("a.txt"), "a1\nPARENT EDIT\na3\n").unwrap();
        let wt = Worktree::create(root, "01JTESTHOOK", "01JPARENT")
            .unwrap()
            .unwrap();
        assert!(wt.path().join("a.txt").exists());
        wt.remove();
        let ran: Vec<String> = std::fs::read_dir(markers.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(ran.is_empty(), "repo hooks ran: {ran:?}");
    }

    /// The regression test for the constraint the whole design turns on: a
    /// hotl session's tree is dirty by construction, so a child checked out at
    /// `HEAD` reads pre-edit files and diffs against a base the parent
    /// abandoned turns ago. Without this the feature is wrong in the only
    /// environment it ships into, and every other check here still passes.
    #[test]
    fn create_seeds_the_parents_uncommitted_modifications() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        std::fs::write(root.join("a.txt"), "a1\nPARENT EDIT\na3\n").unwrap();

        let wt = Worktree::create(root, "01JTESTB", "01JPARENT")
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path().join("a.txt")).unwrap(),
            "a1\nPARENT EDIT\na3\n",
            "the child was handed the HEAD version, not the parent's live tree"
        );
        wt.remove();
    }

    #[test]
    fn create_seeds_deletions_binaries_and_untracked_files() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        // A binary file, committed clean and then made dirty — the case that
        // needs `--binary` on the seeding diff.
        std::fs::write(root.join("blob.bin"), [0u8, 159, 146, 150]).unwrap();
        git_ok(root, &["add", "-A"]).unwrap();
        git_ok(root, &["commit", "-qm", "blob"]).unwrap();
        std::fs::write(root.join("blob.bin"), [0u8, 1, 2, 3, 255]).unwrap();

        std::fs::remove_file(root.join("b.txt")).unwrap();
        std::fs::write(root.join("new.txt"), "fresh\n").unwrap();

        let wt = Worktree::create(root, "01JTESTC", "01JPARENT")
            .unwrap()
            .unwrap();
        assert!(!wt.path().join("b.txt").exists(), "deletion did not seed");
        assert_eq!(
            std::fs::read(wt.path().join("blob.bin")).unwrap(),
            vec![0u8, 1, 2, 3, 255],
            "dirty binary did not seed"
        );
        assert_eq!(
            std::fs::read_to_string(wt.path().join("new.txt")).unwrap(),
            "fresh\n",
            "untracked file did not seed"
        );
        wt.remove();
    }

    #[test]
    fn create_does_not_seed_gitignored_files() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        std::fs::write(root.join("ignored.txt"), "secret\n").unwrap();

        let wt = Worktree::create(root, "01JTESTD", "01JPARENT")
            .unwrap()
            .unwrap();
        assert!(
            !wt.path().join("ignored.txt").exists(),
            "an ignored file was copied into the child"
        );
        wt.remove();
    }

    /// Pins the baseline tree. Without it `diff` replays the seeded parent
    /// state back into the parent, which `git apply` then rejects as already
    /// applied — an isolation feature that only ever reports conflicts.
    #[test]
    fn diff_excludes_the_seeded_parent_state() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        std::fs::write(root.join("a.txt"), "a1\nPARENT\na3\n").unwrap();

        let wt = Worktree::create(root, "01JTESTE", "01JPARENT")
            .unwrap()
            .unwrap();
        std::fs::write(wt.path().join("b.txt"), "b1\nCHILD\n").unwrap();

        let patch = wt.diff().expect("the child changed b.txt");
        assert!(patch.contains("b.txt"), "{patch}");
        assert!(
            !patch.contains("a.txt"),
            "the seed leaked into the diff:\n{patch}"
        );
        wt.remove();
    }

    #[test]
    fn a_child_diff_git_refused_keeps_the_work_and_says_why() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = Worktree::create(root, "01JTESTREFUSED", "01JPARENT")
            .unwrap()
            .unwrap();
        std::fs::write(wt.path().join("made.txt"), "child work\n").unwrap();
        hotl_platform::testing::git::git(root, &["config", "include.path", "config"]);
        let err = wt.apply_to_workspace().unwrap_err();
        assert!(err.contains("did not run git"), "{err}");
        assert!(wt.path().join("made.txt").exists());
        assert!(!root.join("made.txt").exists());
        std::fs::write(
            root.join(".git/config"),
            std::fs::read_to_string(root.join(".git/config"))
                .unwrap()
                .replace("\tpath = config\n", ""),
        )
        .unwrap();
        wt.remove();
    }

    #[test]
    fn a_child_that_lost_its_git_file_is_not_read_and_the_parent_index_is_left_alone() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = Worktree::create(root, "01JTESTLOSTGIT", "01JPARENT")
            .unwrap()
            .unwrap();
        std::fs::write(wt.path().join("made.txt"), "child work\n").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        hotl_platform::testing::git::git(
            root,
            &[
                "config",
                "core.worktree",
                &elsewhere.path().to_string_lossy().replace('\\', "/"),
            ],
        );
        std::fs::write(root.join("parent-edit.txt"), "parent\n").unwrap();
        std::fs::remove_file(wt.path().join(".git")).unwrap();
        let err = wt.apply_to_workspace().unwrap_err();
        assert!(err.contains(".git"), "{err}");
        hotl_platform::testing::git::git(root, &["config", "--unset", "core.worktree"]);
        let staged = hotl_platform::testing::git::git(root, &["diff", "--cached", "--name-only"]);
        assert_eq!(String::from_utf8_lossy(&staged.stdout), "");
        assert!(!root.join("made.txt").exists());
        let _ = std::fs::remove_dir_all(wt.path());
    }

    #[test]
    fn diff_includes_new_and_modified_files() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = Worktree::create(root, "01JTESTF", "01JPARENT")
            .unwrap()
            .unwrap();
        assert!(wt.diff().is_none(), "an untouched child has no diff");

        std::fs::write(wt.path().join("a.txt"), "a1\nCHILD\na3\n").unwrap();
        std::fs::write(wt.path().join("made.txt"), "new\n").unwrap();
        let patch = wt.diff().unwrap();
        assert!(
            patch.contains("a.txt") && patch.contains("made.txt"),
            "{patch}"
        );
        wt.remove();
    }

    /// The case `--3way` refuses outright (`does not match index`), and the
    /// normal one for hotl: the parent has uncommitted work of its own while a
    /// child runs.
    #[test]
    fn apply_to_workspace_lands_the_childs_edit_in_a_dirty_parent() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = Worktree::create(root, "01JTESTG", "01JPARENT")
            .unwrap()
            .unwrap();
        std::fs::write(wt.path().join("b.txt"), "b1\nCHILD\n").unwrap();
        // The parent edits an unrelated file after the child was seeded.
        std::fs::write(root.join("a.txt"), "a1\nPARENT LATER\na3\n").unwrap();

        assert_eq!(wt.apply_to_workspace(), Ok(1));
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "b1\nCHILD\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "a1\nPARENT LATER\na3\n",
            "the parent's own edit was clobbered"
        );
        wt.remove();
    }

    #[test]
    fn apply_to_workspace_on_conflict_leaves_the_parent_untouched() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = Worktree::create(root, "01JTESTH", "01JPARENT")
            .unwrap()
            .unwrap();
        std::fs::write(wt.path().join("a.txt"), "a1\nCHILD\na3\n").unwrap();
        // The parent moves the same line out from under the child.
        std::fs::write(root.join("a.txt"), "a1\nPARENT\na3\n").unwrap();
        let before = std::fs::read_to_string(root.join("a.txt")).unwrap();

        let err = wt.apply_to_workspace().unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            before,
            "a refused apply wrote to the parent anyway"
        );
        assert_eq!(staged(root), "", "a refused apply staged something");
        // The child's work survives, in its own worktree, for the human.
        assert!(wt.path().join("a.txt").exists());
        wt.remove();
    }

    /// Pins the no-`--index` property, which a working-tree-only assertion
    /// cannot see: a staging area silently mutated by a sub-agent is what the
    /// parent's own `git checkout` would not reverse.
    #[test]
    fn apply_to_workspace_stages_nothing_on_success() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = Worktree::create(root, "01JTESTI", "01JPARENT")
            .unwrap()
            .unwrap();
        std::fs::write(wt.path().join("b.txt"), "b1\nCHILD\n").unwrap();

        assert_eq!(wt.apply_to_workspace(), Ok(1));
        assert_eq!(staged(root), "");
        wt.remove();
    }

    #[test]
    fn create_returns_none_outside_a_git_repo() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        assert!(Worktree::create(tmp.path(), "01JTESTJ", "01JPARENT")
            .unwrap()
            .is_err());
    }

    /// A half-seeded worktree must never be handed to a child: its files look
    /// authoritative and are a mix of two trees. The failure is forced with an
    /// unreadable untracked file, which is the one seeding step that touches
    /// the filesystem directly rather than through git.
    #[test]
    fn create_removes_the_worktree_when_seeding_fails() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let locked = root.join("locked.txt");
        std::fs::write(&locked, "no\n").unwrap();
        let Some(guard) = make_uncopyable(&locked) else {
            return; // running as root, or the platform will not refuse the read
        };

        assert!(Worktree::create(root, "01JTESTK", "01JPARENT").is_err());
        assert_eq!(worktree_count(root), 1, "a half-seeded worktree leaked");
        assert!(!root.join(WORKTREE_DIR).join("01JTESTK").exists());

        drop(guard);
    }

    /// Make `path` unreadable to the seeding copy, or return `None` if this
    /// environment will not cooperate. Dropping the returned value undoes it.
    ///
    /// Two mechanisms because the platforms refuse for different reasons:
    /// `0o000` denies by permission, which root ignores, while a Windows share
    /// mode of 0 denies by *sharing*, which nothing overrides — so the Windows
    /// twin is actually the more reliable of the two.
    #[cfg(unix)]
    fn make_uncopyable(path: &Path) -> Option<impl Sized> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).ok()?;
        if std::fs::read(path).is_ok() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
            return None;
        }
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            }
        }
        Some(Restore(path.to_path_buf()))
    }

    #[cfg(windows)]
    fn make_uncopyable(path: &Path) -> Option<impl Sized> {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .ok()
    }

    #[cfg(unix)]
    pub(super) const FAKE_GIT_HELPERS: &str = "sub1() { while [ $# -gt 0 ]; do case \"$1\" in -C|-c) shift 2;; *) echo \"$1\"; return;; esac; done; }\nsub2() { while [ $# -gt 0 ]; do case \"$1\" in -C|-c) shift 2;; *) echo \"$1 ${2:-}\"; return;; esac; done; }\n";

    #[cfg(unix)]
    fn fake_git(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-git");
        std::fs::write(&path, format!("#!/bin/sh\n{}{body}\n", FAKE_GIT_HELPERS)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn output_still_being_copied_when_git_exits_at_its_limit_is_kept_whole() {
        struct Late(bool);
        impl Read for Late {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0 {
                    return Ok(0);
                }
                std::thread::sleep(Duration::from_millis(30));
                self.0 = true;
                buf[..4].copy_from_slice(b"tail");
                Ok(4)
            }
        }
        let drained = drain(Some(Late(false)));
        let at_the_limit = Instant::now();
        assert_eq!(
            drained.finish_within(at_the_limit, Duration::from_secs(10)),
            b"tail"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_program_git_left_holding_its_output_does_not_hold_the_call() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = fake_git(tmp.path(), "sleep 6 &\necho out\nexit 0");
        let git = Git::at(&fake, Limits::default());
        let started = Instant::now();
        let out = git
            .run(tmp.path(), &["status"], Duration::from_secs(1))
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_git_call_past_its_limit_is_killed_and_reported() {
        hotl_types::debug_log::capture();
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pid");
        let fake = fake_git(
            tmp.path(),
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );
        let git = Git::at(&fake, Limits::default());
        let started = Instant::now();
        let err = git
            .run(
                tmp.path(),
                &["worktree", "add", "slow-one"],
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(err, "git worktree add did not finish in 1 s");
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            let alive = Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(!alive.success(), "the slow git is still running");
        }
        let waits = hotl_types::debug_log::captured(hotl_types::debug_log::Kind::Wait, "git");
        let ours: Vec<_> = waits
            .iter()
            .filter(|r| r["detail"].as_str().is_some_and(|d| d.contains("slow-one")))
            .collect();
        assert_eq!(ours.len(), 1, "{waits:?}");
        assert_eq!(ours[0]["ok"], false);
        assert!(ours[0]["detail"]
            .as_str()
            .unwrap()
            .ends_with("did not finish in 1 s"));
    }

    #[cfg(unix)]
    #[test]
    fn git_available_is_asked_once() {
        let tmp = tempfile::tempdir().unwrap();
        let count = tmp.path().join("count");
        let fake = fake_git(tmp.path(), &format!("echo x >> '{}'", count.display()));
        let git = Git::at(&fake, Limits::default());
        assert!(git.available());
        assert!(git.available());
        assert!(Git::at(&fake, Limits::default()).available());
        let asked = std::fs::read_to_string(&count).unwrap();
        assert_eq!(asked.lines().count(), 1, "{asked:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_git_version_fails_the_spawn_and_is_asked_again() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let bin = tempfile::tempdir().unwrap();
        let slow = bin.path().join("slow");
        std::fs::write(&slow, "").unwrap();
        let fake = fake_git(
            bin.path(),
            &format!(
                "if [ \"$(sub1 \"$@\")\" = \"--version\" ] && [ -e '{}' ]; then exec sleep 30; fi\nexec git \"$@\"",
                slow.display()
            ),
        );
        let git = Git::at(
            &fake,
            Limits {
                quick: Duration::from_millis(500),
                ..Limits::default()
            },
        );
        let err = Worktree::create_with(&git, root, "01JVSLOW", "01JPARENT")
            .err()
            .unwrap();
        assert_eq!(err, "git --version did not finish in 500 ms");
        assert_eq!(worktree_count(root), 1);
        std::fs::remove_file(&slow).unwrap();
        let wt = Worktree::create_with(&git, root, "01JVFAST", "01JPARENT").unwrap();
        assert!(
            wt.is_ok(),
            "a git that answered late was remembered as missing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_git_that_runs_and_fails_is_remembered_as_missing() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let bin = tempfile::tempdir().unwrap();
        let count = bin.path().join("count");
        let fake = fake_git(
            bin.path(),
            &format!("echo x >> '{}'\nexit 1", count.display()),
        );
        let git = Git::at(&fake, Limits::default());
        assert!(Worktree::create_with(&git, root, "01JVFAIL", "01JPARENT")
            .unwrap()
            .is_err());
        assert!(Worktree::create_with(&git, root, "01JVFAIL2", "01JPARENT")
            .unwrap()
            .is_err());
        let asked = std::fs::read_to_string(&count).unwrap();
        assert_eq!(asked.lines().count(), 1, "{asked:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_create_leaves_no_worktree_behind() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let bin = tempfile::tempdir().unwrap();
        let fake = fake_git(
            bin.path(),
            "if [ \"$(sub2 \"$@\")\" = \"worktree add\" ]; then git \"$@\"; exec sleep 30; fi\nexec git \"$@\"",
        );
        let git = Git::at(
            &fake,
            Limits {
                add: Duration::from_secs(1),
                ..Limits::default()
            },
        );
        let err = Worktree::create_with(&git, root, "01JSLOW", "01JPARENT")
            .err()
            .unwrap();
        assert_eq!(err, "git worktree add did not finish in 1 s");
        assert_eq!(worktree_count(root), 1, "a timed-out worktree leaked");
        assert!(!root.join(WORKTREE_DIR).join("01JSLOW").exists());
    }
}

/// 0065 T1/T2 — the session worktree and the common-dir child path.
#[cfg(test)]
mod session_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> Option<Output> {
        super::git(dir, args, APPLY).ok()
    }

    fn git_ok(dir: &Path, args: &[&str]) -> Option<Output> {
        super::git_ok(dir, args, APPLY)
    }

    fn repo() -> Option<tempfile::TempDir> {
        let tmp = hotl_platform::testing::git::scratch_repo()?;
        std::fs::write(tmp.path().join("a.txt"), "a1\n").unwrap();
        hotl_platform::testing::git::commit_all(tmp.path(), "seed");
        Some(tmp)
    }

    macro_rules! repo_or_skip {
        () => {
            match repo() {
                Some(r) => r,
                None => return,
            }
        };
    }

    fn commit(dir: &Path, file: &str, text: &str, msg: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        git_ok(dir, &["add", "-A"]).unwrap();
        git_ok(dir, &["commit", "-qm", msg]).unwrap();
    }

    fn head(dir: &Path) -> String {
        let out = git_ok(dir, &["rev-parse", "HEAD"]).unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn open_branches_from_local_head_not_origin() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        git_ok(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        commit(root, "two.txt", "two\n", "two");
        let wt = SessionWorktree::open(root, "fix-auth").unwrap();
        assert!(
            wt.path().join("two.txt").exists(),
            "branched from the local tip"
        );
        assert_eq!(head(wt.path()), head(root));
        assert_eq!(wt.branch(), "fix-auth");
        assert_eq!(wt.path(), session_path(wt.workspace(), "fix-auth"));
    }

    #[cfg(unix)]
    fn slow_add_git() -> (tempfile::TempDir, Git) {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let fake = bin.path().join("fake-git");
        std::fs::write(
            &fake,
            "#!/bin/sh\nsub1() { while [ $# -gt 0 ]; do case \"$1\" in -C|-c) shift 2;; *) echo \"$1\"; return;; esac; done; }\nsub2() { while [ $# -gt 0 ]; do case \"$1\" in -C|-c) shift 2;; *) echo \"$1 ${2:-}\"; return;; esac; done; }\nif [ \"$(sub2 \"$@\")\" = \"worktree add\" ]; then git \"$@\" || exit $?; exec sleep 30; fi\nexec git \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let git = Git::at(
            &fake,
            Limits {
                add: Duration::from_secs(1),
                ..Limits::default()
            },
        );
        (bin, git)
    }

    #[cfg(unix)]
    fn has_branch(dir: &Path, branch: &str) -> bool {
        git_ok(
            dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .is_some()
    }

    #[cfg(unix)]
    fn worktree_lines(dir: &Path) -> usize {
        let out = git_ok(dir, &["worktree", "list"]).unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_open_leaves_no_worktree_or_new_branch_behind() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let (_bin, git) = slow_add_git();
        let err = SessionWorktree::open_with(&git, root, "slow-new").unwrap_err();
        assert_eq!(err, "git worktree add did not finish in 1 s");
        let top = dunce::canonicalize(root).unwrap();
        assert!(!session_path(&top, "slow-new").exists());
        assert!(
            !has_branch(root, "slow-new"),
            "the new branch was left behind"
        );
        assert_eq!(worktree_lines(root), 1);
    }

    #[cfg(unix)]
    fn failing_fill_git() -> (tempfile::TempDir, Git) {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let fake = bin.path().join("fake-git");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\n{}if [ \"$(sub1 \"$@\")\" = \"reset\" ]; then echo 'fill refused' >&2; exit 1; fi\nexec git \"$@\"\n",
                tests::FAKE_GIT_HELPERS
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        (bin, Git::at(&fake, Limits::default()))
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_fill_leaves_no_worktree_folder_or_new_branch_behind() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let (_bin, git) = failing_fill_git();
        let err = SessionWorktree::open_with(&git, root, "half-made").unwrap_err();
        assert!(err.contains("fill refused"), "{err}");
        let top = dunce::canonicalize(root).unwrap();
        assert!(!session_path(&top, "half-made").exists());
        assert!(
            !has_branch(root, "half-made"),
            "the new branch was left behind"
        );
        assert_eq!(worktree_lines(root), 1);
        let created = Worktree::create_with(&git, root, "01JHALF", "01JPARENT");
        assert!(
            !matches!(created, Ok(Ok(_))),
            "an unfilled worktree was handed out"
        );
        assert_eq!(worktree_lines(root), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_open_of_an_existing_branch_keeps_the_branch() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        git_ok(root, &["branch", "slow-old"]).unwrap();
        let (_bin, git) = slow_add_git();
        let err = SessionWorktree::open_with(&git, root, "slow-old").unwrap_err();
        assert_eq!(err, "git worktree add did not finish in 1 s");
        let top = dunce::canonicalize(root).unwrap();
        assert!(!session_path(&top, "slow-old").exists());
        assert!(has_branch(root, "slow-old"));
        assert_eq!(worktree_lines(root), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_open_keeps_a_branch_whose_check_did_not_finish() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = repo_or_skip!();
        let root = tmp.path();
        git_ok(root, &["branch", "slow-check"]).unwrap();
        let bin = tempfile::tempdir().unwrap();
        let fake = bin.path().join("fake-git");
        std::fs::write(
            &fake,
            "#!/bin/sh\nsub1() { while [ $# -gt 0 ]; do case \"$1\" in -C|-c) shift 2;; *) echo \"$1\"; return;; esac; done; }\nsub2() { while [ $# -gt 0 ]; do case \"$1\" in -C|-c) shift 2;; *) echo \"$1 ${2:-}\"; return;; esac; done; }\nif [ \"$(sub2 \"$@\")\" = \"rev-parse --verify\" ]; then exec sleep 30; fi\nif [ \"$(sub2 \"$@\")\" = \"worktree add\" ]; then exec sleep 30; fi\nexec git \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let git = Git::at(
            &fake,
            Limits {
                add: Duration::from_secs(1),
                quick: Duration::from_secs(1),
                ..Limits::default()
            },
        );
        let err = SessionWorktree::open_with(&git, root, "slow-check").unwrap_err();
        assert_eq!(err, "git worktree add did not finish in 1 s");
        assert!(
            has_branch(root, "slow-check"),
            "the user's branch was deleted"
        );
    }

    #[test]
    fn open_reuses_an_existing_free_branch_and_refuses_one_checked_out_elsewhere() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        git_ok(root, &["branch", "free"]).unwrap();
        let wt = SessionWorktree::open(root, "free").expect("a free branch is reused");
        assert_eq!(wt.branch(), "free");
        // The same branch twice: the second is checked out elsewhere.
        std::fs::remove_dir_all(wt.path()).unwrap();
        git_ok(root, &["worktree", "prune"]).unwrap();
        git_ok(
            root,
            &[
                "worktree",
                "add",
                &root.join("elsewhere").display().to_string(),
                "free",
            ],
        )
        .unwrap();
        let err = SessionWorktree::open(root, "free").unwrap_err();
        assert!(err.contains("free"), "{err}");
    }

    #[test]
    fn open_refuses_a_bad_branch_name_and_below_the_toplevel() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        for bad in ["a..b", "-x", "a b"] {
            let err = SessionWorktree::open(root, bad).unwrap_err();
            assert!(err.contains("branch name"), "{bad}: {err}");
        }
        let sub = root.join("crates");
        std::fs::create_dir_all(&sub).unwrap();
        let err = SessionWorktree::open(&sub, "ok").unwrap_err();
        assert!(err.contains("repository root"), "{err}");
        assert!(root
            .join(".git/hotl-worktrees")
            .read_dir()
            .map_or(true, |mut d| d.next().is_none()));
    }

    /// Phase 1's contract: uncommitted changes stay in the main checkout.
    #[test]
    fn open_does_not_seed_uncommitted_changes() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        std::fs::write(root.join("a.txt"), "dirty\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        let wt = SessionWorktree::open(root, "clean").unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.path().join("a.txt")).unwrap(),
            "a1\n"
        );
        assert!(!wt.path().join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "dirty\n"
        );
    }

    #[test]
    fn lock_reason_names_the_session_and_pid_and_list_ignores_foreign_locks() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = SessionWorktree::open(root, "fix-auth").unwrap();
        wt.lock("01JSESSION").unwrap();
        let listed = list_session_worktrees(root);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].branch.as_deref(), Some("fix-auth"));
        assert_eq!(
            listed[0].lock,
            Some(Lock {
                session_id: "01JSESSION".into(),
                pid: Some(std::process::id()),
                kind: LockKind::Session,
            })
        );
        wt.lock("01JSESSION").unwrap();
        wt.unlock("01JOTHER");
        assert!(list_session_worktrees(root)[0].lock.is_some());
        wt.unlock("01JSESSION");
        assert_eq!(list_session_worktrees(root)[0].lock, None);
        // A foreign lock (a human's reason, or none) is not ours.
        git_ok(
            root,
            &[
                "worktree",
                "lock",
                "--reason",
                "mine",
                &wt.path().display().to_string(),
            ],
        )
        .unwrap();
        assert_eq!(list_session_worktrees(root)[0].lock, None);
        git_ok(
            root,
            &["worktree", "unlock", &wt.path().display().to_string()],
        )
        .unwrap();
        git_ok(
            root,
            &["worktree", "lock", &wt.path().display().to_string()],
        )
        .unwrap();
        assert_eq!(list_session_worktrees(root)[0].lock, None);
        // A worktree outside `.git/hotl-worktrees/` is not listed.
        git_ok(
            root,
            &[
                "worktree",
                "add",
                &root.join("../other-wt").display().to_string(),
                "-b",
                "x",
            ],
        )
        .unwrap();
        assert_eq!(list_session_worktrees(root).len(), 1);
        git_ok(
            root,
            &[
                "worktree",
                "remove",
                "--force",
                &root.join("../other-wt").display().to_string(),
            ],
        )
        .unwrap();
    }

    #[test]
    fn parse_worktree_list_handles_bare_and_reasoned_locks() {
        let text = "worktree /r\nHEAD abc\nbranch refs/heads/main\n\nworktree /r/.git/hotl-worktrees/a\nHEAD abc\nbranch refs/heads/a\nlocked hotl 01J pid 42\n\nworktree /r/.git/hotl-worktrees/b\nHEAD abc\ndetached\nlocked\n\nworktree /r/.git/hotl-worktrees/c\nHEAD abc\nbranch refs/heads/c\nlocked hotl 01J pid notanumber\n";
        let rows = parse_worktree_list(text, Path::new("/r/.git/hotl-worktrees"));
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0].lock,
            Some(Lock {
                session_id: "01J".into(),
                pid: Some(42),
                kind: LockKind::Session,
            })
        );
        assert_eq!(
            rows[1],
            Listed {
                path: "/r/.git/hotl-worktrees/b".into(),
                branch: None,
                lock: None,
                foreign_lock: Some(String::new()),
            }
        );
        assert_eq!(rows[2].lock, None);
    }

    #[test]
    fn reopen_recreates_a_missing_directory_from_its_branch_and_fails_when_it_is_gone() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let wt = SessionWorktree::open(root, "fix-auth").unwrap();
        commit(wt.path(), "wt.txt", "in the worktree\n", "wt");
        let (same, how) = SessionWorktree::reopen(root, wt.path(), "fix-auth").unwrap();
        assert_eq!((how, &same), (Reopened::Existing, &wt));
        std::fs::remove_dir_all(wt.path()).unwrap();
        let (again, how) = SessionWorktree::reopen(root, wt.path(), "fix-auth").unwrap();
        assert_eq!(how, Reopened::RecreatedFromBranch);
        assert_eq!(again.path(), wt.path());
        assert!(
            wt.path().join("wt.txt").exists(),
            "the branch's commit is checked out"
        );
        std::fs::remove_dir_all(wt.path()).unwrap();
        git_ok(root, &["worktree", "prune"]).unwrap();
        git_ok(root, &["branch", "-D", "fix-auth"]).unwrap();
        let err = SessionWorktree::reopen(root, wt.path(), "fix-auth").unwrap_err();
        assert!(err.contains("no longer exists"), "{err}");
    }

    fn plant_conditional_filter(root: &Path, condition: &str) -> (tempfile::TempDir, PathBuf) {
        let outside = tempfile::tempdir().unwrap();
        let marker = outside.path().join("smudged");
        let included = outside.path().join("filters.config");
        std::fs::write(
            &included,
            format!(
                "[filter \"y\"]\n\tsmudge = touch '{}' && cat\n\tclean = cat\n",
                marker.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        hotl_platform::testing::git::git(
            root,
            &[
                "config",
                &format!("includeIf.{condition}.path"),
                &included.to_string_lossy().replace('\\', "/"),
            ],
        );
        commit(root, ".gitattributes", "*.txt filter=y\n", "attributes");
        (outside, marker)
    }

    #[test]
    fn a_filter_included_only_inside_linked_worktrees_does_not_run_when_one_is_made() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let (_outside, marker) = plant_conditional_filter(root, "gitdir:**/worktrees/**");
        let child = Worktree::create(root, "01JFILTER", "01JPARENT")
            .unwrap()
            .unwrap();
        assert!(
            !marker.exists(),
            "the smudge command ran for a sub-agent worktree"
        );
        assert_eq!(
            std::fs::read_to_string(child.path().join("a.txt")).unwrap(),
            "a1\n"
        );
        child.remove();
        let wt = SessionWorktree::open(root, "kid").unwrap();
        assert!(!marker.exists(), "the smudge command ran for hotl -w");
        assert!(wt.path().join("a.txt").exists());
        std::fs::remove_dir_all(wt.path()).unwrap();
        let (_, how) = SessionWorktree::reopen(root, wt.path(), "kid").unwrap();
        assert_eq!(how, Reopened::RecreatedFromBranch);
        assert!(!marker.exists(), "the smudge command ran on reopen");
        assert!(wt.path().join("a.txt").exists());
    }

    #[test]
    fn a_filter_included_only_on_the_new_branch_does_not_run_when_its_worktree_is_made() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let (_outside, marker) = plant_conditional_filter(root, "onbranch:kid");
        let wt = SessionWorktree::open(root, "kid").unwrap();
        assert!(!marker.exists(), "the smudge command ran for hotl -w");
        assert!(wt.path().join("a.txt").exists());
        std::fs::remove_dir_all(wt.path()).unwrap();
        let (_, how) = SessionWorktree::reopen(root, wt.path(), "kid").unwrap();
        assert_eq!(how, Reopened::RecreatedFromBranch);
        assert!(!marker.exists(), "the smudge command ran on reopen");
        assert!(wt.path().join("a.txt").exists());
    }

    #[test]
    fn derived_branch_is_the_session_id_under_hotl() {
        assert_eq!(derived_branch("01JABC"), "hotl/01JABC");
        assert_eq!(lock_reason("01J", 7), "hotl 01J pid 7");
    }

    /// T2: a child of a session worktree nests under the main repo's `.git`
    /// (the floor), and its diff lands in the session worktree.
    #[test]
    fn create_inside_a_linked_worktree_nests_under_the_common_git_dir() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let session = SessionWorktree::open(root, "fix-auth").unwrap();
        let child = Worktree::create(session.path(), "01JCHILD", "01JPARENT")
            .unwrap()
            .expect("a child inside a session");
        let main_dir = dunce::canonicalize(root.join(".git/hotl-worktrees")).unwrap();
        assert!(
            child.path().starts_with(&main_dir),
            "{} is not under {}",
            child.path().display(),
            main_dir.display()
        );
        std::fs::write(child.path().join("c.txt"), "child\n").unwrap();
        assert_eq!(child.apply_to_workspace().unwrap(), 1);
        assert!(
            session.path().join("c.txt").exists(),
            "merged into the session worktree"
        );
        assert!(!root.join("c.txt").exists(), "never into the main checkout");
        child.remove();
    }

    #[test]
    fn create_degrades_when_the_cwd_is_below_the_toplevel() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let sub = root.join("crates/hotl");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(Worktree::create(&sub, "01JSUB", "01JPARENT")
            .unwrap()
            .is_err());
        assert!(Worktree::create(root, "01JTOP", "01JPARENT")
            .unwrap()
            .is_ok());
    }

    #[test]
    fn an_untracked_nested_repository_is_reported_not_dropped() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let inner = root.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        git_ok(&inner, &["init", "-q", "-b", "main"]).unwrap();
        std::fs::write(inner.join("x.txt"), "x\n").unwrap();

        let wt = Worktree::create(root, "01JNESTED", "01JPARENT")
            .unwrap()
            .unwrap();
        let skipped = wt.skipped().to_vec();
        wt.remove();
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(
            skipped[0].contains("inner") && skipped[0].ends_with(": nested repository not copied"),
            "{skipped:?}"
        );
    }

    #[test]
    fn a_dirty_submodule_does_not_turn_isolation_off() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let upstream = tempfile::tempdir().unwrap();
        let up = upstream.path();
        hotl_platform::testing::git::git(up, &["init", "-q", "-b", "main"]);
        git_ok(up, &["config", "user.email", "t@example.com"]).unwrap();
        git_ok(up, &["config", "user.name", "t"]).unwrap();
        std::fs::write(up.join("s.txt"), "s1\n").unwrap();
        git_ok(up, &["add", "-A"]).unwrap();
        git_ok(up, &["commit", "-qm", "sub"]).unwrap();
        let up_s = up.display().to_string();
        let added = git(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &up_s,
                "sub",
            ],
        )
        .unwrap();
        assert!(
            added.status.success(),
            "{}",
            first_line(&added.stderr).unwrap_or_default()
        );
        git_ok(root, &["commit", "-qm", "add sub"]).unwrap();
        std::fs::write(root.join("sub/s.txt"), "changed\n").unwrap();

        let wt = Worktree::create(root, "01JSUBMOD", "01JPARENT").unwrap();
        assert!(wt.is_ok(), "{:?}", wt.as_ref().err());
        wt.unwrap().remove();
    }

    #[test]
    fn a_session_worktree_opens_from_inside_a_linked_worktree() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let elsewhere = tempfile::tempdir().unwrap();
        let linked = elsewhere.path().join("linked");
        let linked_s = linked.display().to_string();
        git_ok(
            root,
            &["worktree", "add", "-q", "-b", "side", &linked_s, "HEAD"],
        )
        .unwrap();

        let wt = SessionWorktree::open(&linked, "fix-auth").expect("opens from a linked worktree");
        let common = dunce::canonicalize(root.join(".git/hotl-worktrees")).unwrap();
        assert!(
            wt.path().starts_with(&common),
            "{} is not under {}",
            wt.path().display(),
            common.display()
        );
        assert!(wt.path().join("a.txt").exists());
    }

    #[test]
    fn a_session_path_in_a_main_checkout_is_unchanged() {
        let tmp = repo_or_skip!();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        assert_eq!(
            session_path(&root, "fix-auth"),
            root.join(".git/hotl-worktrees/fix-auth")
        );
    }

    #[test]
    fn a_failed_worktree_open_reports_gits_own_first_line() {
        let tmp = repo_or_skip!();
        let root = tmp.path();
        let err = SessionWorktree::open(root, "main").unwrap_err();
        assert!(
            err.starts_with("could not open a worktree on `main`: "),
            "{err}"
        );
        assert!(err.contains("main"), "{err}");
        assert!(!err.contains("git apply failed"), "{err}");
        assert!(
            err.trim_end().len() > "could not open a worktree on `main`:".len(),
            "{err}"
        );
    }

    #[test]
    fn first_line_is_none_for_empty_or_blank_stderr() {
        assert_eq!(first_line(b""), None);
        assert_eq!(first_line(b"\n  \n"), None);
        assert_eq!(
            first_line(b"\nfatal: no\nmore\n"),
            Some("fatal: no".to_string())
        );
    }

    #[test]
    fn git_available_gives_the_same_answer_twice() {
        assert_eq!(git_available(), git_available());
    }
}

#[cfg(test)]
mod lease_tests {
    use super::*;

    #[test]
    fn a_lease_unlocks_on_drop_and_precheck_refuses_before_a_log_exists() {
        let Some(tmp) = hotl_platform::testing::git::scratch_repo() else {
            return;
        };
        let root = tmp.path();
        assert!(SessionWorktree::precheck(root, Some("ok-name")).is_ok());
        assert!(SessionWorktree::precheck(root, None).is_ok());
        assert!(SessionWorktree::precheck(root, Some("a..b"))
            .unwrap_err()
            .contains("branch name"));
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(SessionWorktree::precheck(&sub, None)
            .unwrap_err()
            .contains("repository root"));
        let leased = SessionWorktree::open(root, "fix-auth")
            .unwrap()
            .lease("01JSID")
            .unwrap();
        assert_eq!(leased.branch(), "fix-auth");
        assert_eq!(
            list_session_worktrees(root)[0]
                .lock
                .as_ref()
                .unwrap()
                .session_id,
            "01JSID"
        );
        drop(leased);
        assert_eq!(list_session_worktrees(root)[0].lock, None);
    }
}

/// What `hotl gc`'s worktree sweep did (0065 T8).
#[derive(Debug, Default)]
pub struct WorktreeSweep {
    /// Worktree names removed (with their merged branch).
    pub removed: Vec<String>,
    pub kept_live: Vec<(String, String)>,
    /// `(name, reason)` kept because the ask said no — or was never put
    /// (dry run, no tty).
    pub kept_declined: Vec<(String, String)>,
    /// How many worktrees went through the ask.
    pub asked: usize,
    pub dry_run: bool,
}

/// How one session worktree sorts (0065 §gc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bin {
    /// A live pid holds the lock.
    Live { session_id: String, child: bool },
    /// Not live, its session log gone, clean, and merged or empty: removed
    /// without an ask.
    Clean,
    /// Everything else, with the reason it needs a human.
    Ask { reason: String },
}

/// Sort one worktree. `alive` answers "is this pid running" (injected so a
/// test can lie about it); `sessions_dir` is where its session's log would be.
pub fn bin_worktree(
    workspace: &Path,
    listed: &Listed,
    sessions_dir: &Path,
    alive: &dyn Fn(u32) -> bool,
) -> Bin {
    if let Some(lock) = &listed.lock {
        if lock.kind != LockKind::Kept && lock.pid.is_some_and(alive) {
            return Bin::Live {
                session_id: lock.session_id.clone(),
                child: lock.kind == LockKind::Child,
            };
        }
    }
    let mut reasons = Vec::new();
    match &listed.lock {
        None => reasons.push(match listed.foreign_lock.as_deref() {
            None => "no owner recorded".to_string(),
            Some("") => "locked by something other than hotl".to_string(),
            Some(reason) => format!("locked by something other than hotl ({reason})"),
        }),
        Some(lock) => match lock.kind {
            LockKind::Session => {
                if sessions_dir
                    .join(format!("{}.jsonl", lock.session_id))
                    .exists()
                {
                    reasons.push("session log still exists".to_string());
                }
            }
            LockKind::Child => reasons.push(format!(
                "left by a sub-agent of session {}, which is no longer running",
                lock.session_id
            )),
            LockKind::Kept => reasons.push(format!(
                "kept after a merge conflict in session {}",
                lock.session_id
            )),
        },
    }
    let dirty = git_ok(
        &listed.path,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=normal",
            hotl_platform::git::IGNORE_SUBMODULES,
        ],
        APPLY,
    )
    .is_none_or(|o| !o.stdout.is_empty());
    if dirty {
        reasons.push("dirty".to_string());
    }
    let ahead = match &listed.branch {
        None => 0,
        Some(b) => commits_not_on_head(workspace, b),
    };
    if ahead > 0 {
        let head = git_ok(workspace, &["rev-parse", "--abbrev-ref", "HEAD"], QUICK)
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "HEAD".into());
        reasons.push(format!(
            "{ahead} commit{} not on {head}",
            if ahead == 1 { "" } else { "s" }
        ));
    }
    if reasons.is_empty() {
        Bin::Clean
    } else {
        Bin::Ask {
            reason: reasons.join(", "),
        }
    }
}

/// `rev-list --count HEAD..<branch>` in the main checkout: 0 = merged or
/// empty. Unreadable counts as unmerged (fail closed).
fn commits_not_on_head(workspace: &Path, branch: &str) -> u64 {
    git_ok(
        workspace,
        &["rev-list", "--count", &format!("HEAD..{branch}")],
        APPLY,
    )
    .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
    .unwrap_or(1)
}

/// Remove one session worktree and, when its branch is fully merged, the
/// branch (`branch -d`, never `-D`). The lock is cleared first: a dead
/// session's lock would otherwise refuse the remove.
pub fn remove_session_worktree(workspace: &Path, listed: &Listed) -> Result<(), String> {
    let path = listed.path.display().to_string();
    let _ = git_ok(workspace, &["worktree", "unlock", &path], REMOVE);
    let out = git(workspace, &["worktree", "remove", "--force", &path], REMOVE)?;
    if !out.status.success() && listed.path.exists() {
        return Err(git_reason(&out.stderr));
    }
    let _ = std::fs::remove_dir_all(&listed.path);
    let _ = git_ok(workspace, &["worktree", "prune"], REMOVE);
    if let Some(b) = &listed.branch {
        if commits_not_on_head(workspace, b) == 0 {
            let _ = git_ok(workspace, &["branch", "-d", b], REMOVE);
        }
    }
    Ok(())
}

/// `hotl gc`'s sweep of `<toplevel>/.git/hotl-worktrees/*` (0065 §gc): live
/// ones are kept, clean orphans go without a word, and everything else goes
/// through `ask` — never under `dry_run`, which only lists. Pure over the
/// injected `ask` and `alive` so tests drive it.
pub fn sweep_worktrees(
    workspace: &Path,
    sessions_dir: &Path,
    dry_run: bool,
    alive: &dyn Fn(u32) -> bool,
    ask: &mut dyn FnMut(&Listed, &str) -> bool,
) -> WorktreeSweep {
    let mut sweep = WorktreeSweep {
        dry_run,
        ..Default::default()
    };
    for listed in list_session_worktrees(workspace) {
        let name = listed
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match bin_worktree(workspace, &listed, sessions_dir, alive) {
            Bin::Live { session_id, child } => {
                let owner = if child {
                    format!("a sub-agent of session {session_id}")
                } else {
                    format!("session {session_id}")
                };
                sweep.kept_live.push((name, owner))
            }
            Bin::Clean => {
                if dry_run {
                    sweep
                        .kept_declined
                        .push((name, "clean, session gone (would remove)".into()));
                } else if let Err(e) = remove_session_worktree(workspace, &listed) {
                    sweep
                        .kept_declined
                        .push((name, format!("remove failed: {e}")));
                } else {
                    sweep.removed.push(name);
                }
            }
            Bin::Ask { reason } => {
                if dry_run {
                    sweep.kept_declined.push((name, reason));
                    continue;
                }
                sweep.asked += 1;
                if ask(&listed, &reason) {
                    match remove_session_worktree(workspace, &listed) {
                        Ok(()) => sweep.removed.push(name),
                        Err(e) => sweep
                            .kept_declined
                            .push((name, format!("remove failed: {e}"))),
                    }
                } else {
                    sweep.kept_declined.push((name, reason));
                }
            }
        }
    }
    sweep
}

/// 0065 T8 — the gc sweep's bins.
#[cfg(test)]
mod sweep_tests {
    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) -> Option<Output> {
        super::git_ok(dir, args, APPLY)
    }

    fn repo() -> Option<tempfile::TempDir> {
        let tmp = hotl_platform::testing::git::scratch_repo()?;
        std::fs::write(tmp.path().join("a.txt"), "a1\n").unwrap();
        hotl_platform::testing::git::commit_all(tmp.path(), "seed");
        Some(tmp)
    }

    fn lock_dead(wt: &SessionWorktree, session_id: &str) {
        let _ = git_ok(
            wt.workspace(),
            &[
                "worktree",
                "lock",
                "--reason",
                &lock_reason(session_id, 999_999),
                &wt.path().display().to_string(),
            ],
        );
    }

    fn names(v: &[(String, String)]) -> Vec<&str> {
        v.iter().map(|(n, _)| n.as_str()).collect()
    }

    #[test]
    fn gc_removes_a_clean_worktree_whose_session_is_gone_and_deletes_the_merged_branch() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        let wt = SessionWorktree::open(root, "done").unwrap();
        lock_dead(&wt, "01JGONE");
        let mut asked = 0;
        let sweep = sweep_worktrees(root, sessions.path(), false, &|_| false, &mut |_, _| {
            asked += 1;
            false
        });
        assert_eq!(sweep.removed, vec!["done"]);
        assert_eq!(asked, 0, "clean + gone + merged needs no ask");
        assert!(!wt.path().exists());
        assert!(
            git_ok(
                root,
                &["rev-parse", "--verify", "--quiet", "refs/heads/done"]
            )
            .is_none(),
            "the merged (empty) branch is gone"
        );
        assert!(list_session_worktrees(root).is_empty());
    }

    #[test]
    fn gc_keeps_an_unmerged_worktree_when_the_ask_says_no_and_removes_it_on_yes() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        let wt = SessionWorktree::open(root, "work").unwrap();
        std::fs::write(wt.path().join("b.txt"), "b\n").unwrap();
        git_ok(wt.path(), &["add", "-A"]).unwrap();
        git_ok(wt.path(), &["commit", "-qm", "b"]).unwrap();
        std::fs::write(wt.path().join("c.txt"), "dirty\n").unwrap();
        lock_dead(&wt, "01JGONE");
        let mut seen = String::new();
        let sweep = sweep_worktrees(
            root,
            sessions.path(),
            false,
            &|_| false,
            &mut |_, reason| {
                seen = reason.to_string();
                false
            },
        );
        assert_eq!(sweep.asked, 1);
        assert_eq!(names(&sweep.kept_declined), vec!["work"]);
        assert!(
            seen.contains("1 commit not on main") && seen.contains("dirty"),
            "{seen}"
        );
        assert!(wt.path().exists());
        let sweep = sweep_worktrees(root, sessions.path(), false, &|_| false, &mut |_, _| true);
        assert_eq!(sweep.removed, vec!["work"]);
        assert!(!wt.path().exists());
        assert!(
            git_ok(
                root,
                &["rev-parse", "--verify", "--quiet", "refs/heads/work"]
            )
            .is_some(),
            "an unmerged branch is never deleted (`-d`, not `-D`)"
        );
    }

    #[test]
    fn gc_never_asks_about_a_worktree_locked_by_a_live_pid_and_treats_a_dead_one_as_not_live() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        let wt = SessionWorktree::open(root, "busy").unwrap();
        wt.lock("01JLIVE").unwrap();
        let sweep = sweep_worktrees(
            root,
            sessions.path(),
            false,
            &|pid| pid == std::process::id(),
            &mut |_, _| panic!("a live worktree is never asked about"),
        );
        assert_eq!(
            sweep.kept_live,
            vec![("busy".to_string(), "session 01JLIVE".to_string())]
        );
        assert!(wt.path().exists());
        // The same lock with the pid dead: clean + gone → removed, no ask.
        let sweep = sweep_worktrees(root, sessions.path(), false, &|_| false, &mut |_, _| {
            panic!("clean and gone needs no ask")
        });
        assert_eq!(sweep.removed, vec!["busy"]);
    }

    #[test]
    fn gc_dry_run_lists_and_deletes_nothing_and_a_live_session_log_means_an_ask() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        std::fs::write(sessions.path().join("01JKEPT.jsonl"), "{}\n").unwrap();
        let kept = SessionWorktree::open(root, "kept").unwrap();
        lock_dead(&kept, "01JKEPT");
        let gone = SessionWorktree::open(root, "gone").unwrap();
        lock_dead(&gone, "01JGONE");
        let sweep = sweep_worktrees(root, sessions.path(), true, &|_| false, &mut |_, _| {
            panic!("a dry run never asks")
        });
        assert!(sweep.removed.is_empty() && sweep.dry_run);
        let mut declined = names(&sweep.kept_declined);
        declined.sort();
        assert_eq!(declined, vec!["gone", "kept"]);
        assert!(kept.path().exists() && gone.path().exists());
        // Wet: the retained session's clean worktree still asks (owner rule).
        let mut asked = Vec::new();
        let sweep = sweep_worktrees(
            root,
            sessions.path(),
            false,
            &|_| false,
            &mut |l, reason| {
                asked.push((l.branch.clone().unwrap(), reason.to_string()));
                false
            },
        );
        assert_eq!(sweep.removed, vec!["gone"]);
        assert_eq!(
            asked,
            vec![("kept".to_string(), "session log still exists".to_string())]
        );
        // An unlocked worktree has no session id to look up: an ask.
        let anon = SessionWorktree::open(root, "anon").unwrap();
        let _ = anon;
        let sweep = sweep_worktrees(
            root,
            sessions.path(),
            false,
            &|_| false,
            &mut |_, reason| {
                assert!(
                    reason.starts_with("no owner recorded")
                        || reason.contains("session log still exists"),
                    "{reason}"
                );
                false
            },
        );
        assert!(names(&sweep.kept_declined).contains(&"anon"));
    }
}

#[cfg(test)]
mod owner_tests {
    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) -> Option<Output> {
        super::git_ok(dir, args, APPLY)
    }

    fn repo() -> Option<tempfile::TempDir> {
        if !git_available() {
            return None;
        }
        let tmp = tempfile::tempdir().ok()?;
        let dir = tmp.path();
        git_ok(dir, &["init", "-q", "-b", "main"])?;
        git_ok(dir, &["config", "user.email", "t@example.com"])?;
        git_ok(dir, &["config", "user.name", "t"])?;
        git_ok(dir, &["config", "core.autocrlf", "false"])?;
        std::fs::write(dir.join("a.txt"), "a1\n").unwrap();
        git_ok(dir, &["add", "-A"])?;
        git_ok(dir, &["commit", "-qm", "init"])?;
        Some(tmp)
    }

    fn lock_by_hand(wt: &SessionWorktree, reason: &str) {
        let path = wt.path().display().to_string();
        let _ = git_ok(wt.workspace(), &["worktree", "unlock", &path]);
        git_ok(
            wt.workspace(),
            &["worktree", "lock", "--reason", reason, &path],
        )
        .unwrap();
    }

    fn raw_reason(root: &Path, path: &Path) -> Option<String> {
        let out = git_ok(root, &["worktree", "list", "--porcelain"]).unwrap();
        let canon = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        worktree_blocks(&String::from_utf8_lossy(&out.stdout))
            .into_iter()
            .find(|(p, _, _)| dunce::canonicalize(p).unwrap_or_else(|_| p.clone()) == canon)
            .and_then(|(_, _, locked)| locked)
    }

    #[allow(clippy::disallowed_methods)]
    fn dead_pid() -> u32 {
        let mut child = hotl_platform::git::command(None)
            .arg("--version")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn a_second_lease_of_a_live_worktree_is_refused() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let first = SessionWorktree::open(root, "busy").unwrap();
        let again = first.clone();
        let _held = first.lease("01JA").unwrap();
        let err = again.lease("01JB").unwrap_err();
        assert_eq!(
            err,
            format!(
                "worktree {} is in use by session 01JA (pid {})",
                _held.path().display(),
                std::process::id()
            )
        );
    }

    #[test]
    fn the_session_being_resumed_in_this_process_hands_its_lock_over() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let wt = SessionWorktree::open(root, "reload").unwrap();
        let old = wt.clone().lease("01JA").unwrap();
        let err = wt.clone().lease_after("01JC", "01JB").unwrap_err();
        assert!(err.contains("in use by session 01JA"), "{err}");
        let new = wt.clone().lease_after("01JB", "01JA").unwrap();
        assert_eq!(
            raw_reason(root, wt.path()),
            Some(lock_reason("01JB", std::process::id()))
        );
        drop(old);
        assert_eq!(
            raw_reason(root, wt.path()),
            Some(lock_reason("01JB", std::process::id()))
        );
        drop(new);
        assert_eq!(raw_reason(root, wt.path()), None);
    }

    #[test]
    fn dropping_a_lease_does_not_unlock_another_sessions_lock() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let wt = SessionWorktree::open(root, "shared").unwrap();
        let leased = wt.clone().lease("01JA").unwrap();
        let b = lock_reason("01JB", std::process::id());
        lock_by_hand(&wt, &b);
        drop(leased);
        assert_eq!(raw_reason(root, wt.path()), Some(b));
    }

    #[test]
    fn a_lock_left_by_a_dead_pid_is_taken_over() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let wt = SessionWorktree::open(root, "left").unwrap();
        lock_by_hand(&wt, &lock_reason("01JOLD", dead_pid()));
        let leased = wt.clone().lease("01JNEW").unwrap();
        assert_eq!(
            raw_reason(root, wt.path()),
            Some(lock_reason("01JNEW", std::process::id()))
        );
        drop(leased);
        assert_eq!(raw_reason(root, wt.path()), None);
    }

    #[test]
    fn a_lock_hotl_did_not_write_is_left_alone() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let wt = SessionWorktree::open(root, "theirs").unwrap();
        lock_by_hand(&wt, "on a usb stick");
        let err = wt.clone().lease("01JA").unwrap_err();
        assert_eq!(
            err,
            format!(
                "worktree {} is locked by something other than hotl (on a usb stick); unlock it with git worktree unlock",
                wt.path().display()
            )
        );
        assert_eq!(
            raw_reason(root, wt.path()),
            Some("on a usb stick".to_string())
        );
    }

    #[test]
    fn a_child_worktree_records_its_parent_session() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let child = Worktree::create(root, "01JKID", "01JPARENT")
            .unwrap()
            .unwrap();
        assert_eq!(
            raw_reason(root, child.path()),
            Some(format!("hotl-child 01JPARENT pid {}", std::process::id()))
        );
        let listed = list_session_worktrees(root);
        assert_eq!(
            listed[0].lock,
            Some(Lock {
                session_id: "01JPARENT".into(),
                pid: Some(std::process::id()),
                kind: LockKind::Child,
            })
        );
        child.mark_kept();
        assert_eq!(
            raw_reason(root, child.path()),
            Some("hotl-kept 01JPARENT".to_string())
        );
        child.remove();
    }

    #[test]
    fn a_locked_child_worktree_is_fully_removed() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let child = Worktree::create(root, "01JKID", "01JPARENT")
            .unwrap()
            .unwrap();
        let path = child.path().to_path_buf();
        child.remove();
        let out = git_ok(root, &["worktree", "list", "--porcelain"]).unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(!text.contains("01JKID"), "{text}");
        assert!(!path.exists());
    }

    #[test]
    fn the_sweep_never_offers_a_live_childs_worktree() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        let child = Worktree::create(root, "01JKID", "01JPARENT")
            .unwrap()
            .unwrap();
        let sweep = sweep_worktrees(
            root,
            sessions.path(),
            false,
            &|pid| pid == std::process::id(),
            &mut |_, _| panic!("a running sub-agent's worktree is never offered"),
        );
        assert_eq!(
            sweep.kept_live,
            vec![(
                "01JKID".to_string(),
                "a sub-agent of session 01JPARENT".to_string()
            )]
        );
        assert!(child.path().exists());
        let mut seen = Vec::new();
        sweep_worktrees(root, sessions.path(), false, &|_| false, &mut |_, r| {
            seen.push(r.to_string());
            false
        });
        assert_eq!(
            seen,
            vec!["left by a sub-agent of session 01JPARENT, which is no longer running"]
        );
        child.remove();
    }

    #[test]
    fn the_sweep_says_no_owner_recorded_for_an_unlocked_worktree() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        let _wt = SessionWorktree::open(root, "anon").unwrap();
        let mut seen = Vec::new();
        sweep_worktrees(root, sessions.path(), false, &|_| false, &mut |_, r| {
            seen.push(r.to_string());
            false
        });
        assert_eq!(seen, vec!["no owner recorded"]);
    }

    #[test]
    fn the_sweep_names_a_lock_hotl_did_not_write() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        let wt = SessionWorktree::open(root, "foreign").unwrap();
        lock_by_hand(&wt, "on a usb stick");
        let mut seen = Vec::new();
        sweep_worktrees(root, sessions.path(), false, &|_| false, &mut |_, r| {
            seen.push(r.to_string());
            false
        });
        assert_eq!(
            seen,
            vec!["locked by something other than hotl (on a usb stick)"]
        );
        assert_eq!(
            raw_reason(root, wt.path()),
            Some("on a usb stick".to_string())
        );
    }

    #[test]
    fn a_kept_conflict_worktree_is_asked_about_with_its_reason() {
        let Some(tmp) = repo() else { return };
        let root = tmp.path();
        let sessions = tempfile::tempdir().unwrap();
        let child = Worktree::create(root, "01JKID", "01JPARENT")
            .unwrap()
            .unwrap();
        child.mark_kept();
        let mut seen = Vec::new();
        let sweep = sweep_worktrees(root, sessions.path(), false, &|_| true, &mut |_, r| {
            seen.push(r.to_string());
            false
        });
        assert!(sweep.kept_live.is_empty());
        assert_eq!(
            seen,
            vec!["kept after a merge conflict in session 01JPARENT"]
        );
        assert!(child.path().exists());
        child.remove();
    }
}
