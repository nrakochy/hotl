use crate::agent::scaffold::Scaffold;
use crate::agent::session::lineage::Resumed;
use hotl_context::load_memory;
use hotl_context::project_instructions;

/// Starting context for a session. A resumed session inherits the replayed
/// projection verbatim (it already carries the original memory and
/// instructions); fresh sessions assemble anew.
#[cfg(test)]
pub(crate) fn session_context(
    scaffold: &Scaffold,
    resumed: &Option<Resumed>,
    plan: bool,
    root: Option<&std::path::Path>,
    worktree_note: Option<&str>,
    git: Option<GitLines>,
) -> (Vec<hotl_types::Item>, Vec<String>) {
    session_context_with(
        scaffold,
        resumed,
        plan,
        root,
        worktree_note,
        scaffold.plan_files.as_ref(),
        scaffold.config.memory_files.as_ref(),
        git,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn session_context_with(
    scaffold: &Scaffold,
    resumed: &Option<Resumed>,
    plan: bool,
    root: Option<&std::path::Path>,
    worktree_note: Option<&str>,
    plan_files: Option<&hotl_engine::PlanFiles>,
    memory_files: Option<&hotl_engine::MemoryFiles>,
    git: Option<GitLines>,
) -> (Vec<hotl_types::Item>, Vec<String>) {
    match resumed {
        Some(r) => (r.items.clone(), Vec::new()),
        None => fresh_context_capped(
            &scaffold.deps.config_dir,
            root.unwrap_or(&scaffold.cwd),
            &scaffold.model,
            &hotl_context::civil_date_utc(scaffold.clock.now_ms()),
            plan,
            plan_files,
            scaffold.config.instructions_max_bytes,
            memory_files,
            worktree_note,
            git,
        ),
    }
}

pub(crate) fn session_git(
    early: Option<GitReads>,
    fresh: bool,
    root: Option<&std::path::Path>,
    cwd: &std::path::Path,
) -> Option<GitLines> {
    if !fresh {
        return None;
    }
    let reads = match (root, early) {
        (None, Some(early)) if early.started.elapsed() <= EARLY_GIT_FRESH => early,
        (root, _) => GitReads::start(root.unwrap_or(cwd)),
    };
    Some(reads.finish())
}

/// [`initial_items`] plus, for a session that *starts* in plan mode
/// (`--plan`, `HOTL_PLAN`, `[permissions] plan`, ACP `session/new`), the
/// reminder that says so. The runtime toggle says it from the actor's
/// `SetPlan` arm instead; a resumed session replays whichever it already had.
#[cfg(test)]
pub(crate) fn fresh_context(
    config_dir: &std::path::Path,
    cwd: &std::path::Path,
    model: &str,
    date: &str,
    plan: bool,
    plan_files: Option<&hotl_engine::PlanFiles>,
) -> Vec<hotl_types::Item> {
    fresh_context_capped(
        config_dir,
        cwd,
        model,
        date,
        plan,
        plan_files,
        hotl_context::INSTRUCTIONS_BUDGET_BYTES,
        None,
        None,
        None,
    )
    .0
}

/// `fresh_context` with the instruction cap and the truncation notices.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fresh_context_capped(
    config_dir: &std::path::Path,
    cwd: &std::path::Path,
    model: &str,
    date: &str,
    plan: bool,
    plan_files: Option<&hotl_engine::PlanFiles>,
    instructions_max: usize,
    memory: Option<&hotl_engine::MemoryFiles>,
    worktree_note: Option<&str>,
    git: Option<GitLines>,
) -> (Vec<hotl_types::Item>, Vec<String>) {
    let (mut items, mut notices) =
        initial_items_capped(config_dir, cwd, model, date, instructions_max, memory, git);
    // The worktree line (0065): right after the orientation item (which ran
    // in the worktree, so the branch is already there), and on the human's
    // transcript as a notice.
    if let Some(note) = worktree_note {
        // The env block and the orientation both wear `Environment`; the
        // note follows the last of them.
        let at = items
            .iter()
            .rposition(|i| {
                matches!(
                    i,
                    hotl_types::Item::User {
                        synthetic: Some(hotl_types::SyntheticReason::Environment),
                        ..
                    }
                )
            })
            .map_or(items.len(), |p| p + 1)
            .min(items.len());
        items.insert(
            at,
            hotl_types::Item::User {
                text: format!(
                    "<system-reminder>You are {note}. Relative paths resolve inside the worktree; \
                     the main checkout is untouched.</system-reminder>"
                ),
                synthetic: Some(hotl_types::SyntheticReason::Environment),
                images: Vec::new(),
            },
        );
        notices.push(note.to_string());
    }
    if plan {
        items.push(hotl_types::Item::User {
            text: format!(
                "<system-reminder>{}</system-reminder>",
                hotl_context::PLAN_ON_REMINDER
            ),
            synthetic: Some(hotl_types::SyntheticReason::SystemReminder),
            images: Vec::new(),
        });
    }
    if let Some(item) = plan_files.and_then(carryover_reminder) {
        items.push(item);
    }
    (items, notices)
}

/// A plan the last session in this project left open (0056 T2). Fresh
/// sessions only — a resume already carries the list itself, and a second
/// copy would read as two plans. The reminder names the file rather than
/// inlining it: the model reads what it needs, and the context cost of a
/// stale plan stays one sentence.
fn carryover_reminder(files: &hotl_engine::PlanFiles) -> Option<hotl_types::Item> {
    let artifact = hotl_engine::plan_state::read_artifact(&files.dir)?;
    if !hotl_engine::plan_state::has_open_nodes(&artifact.nodes) {
        return None;
    }
    let (done, total) = hotl_engine::plan_state::progress(&artifact.nodes);
    let path = files.dir.join("current.md").display().to_string();
    Some(hotl_types::Item::User {
        text: format!(
            "<system-reminder>A plan from an earlier session exists at {path} \
             ({done} of {total} steps done). Read it and call todo_write to adopt or \
             replace it before starting new work.</system-reminder>"
        ),
        synthetic: Some(hotl_types::SyntheticReason::SystemReminder),
        images: Vec::new(),
    })
}

/// Session-start context: environment facts (0030), user memory (M2), then
/// project instructions.
#[cfg(test)]
pub(crate) fn initial_items(
    config_dir: &std::path::Path,
    cwd: &std::path::Path,
    model: &str,
    date: &str,
) -> Vec<hotl_types::Item> {
    initial_items_capped(
        config_dir,
        cwd,
        model,
        date,
        hotl_context::INSTRUCTIONS_BUDGET_BYTES,
        None,
        None,
    )
    .0
}

/// `initial_items` with the instruction-file cap, and the human half of any
/// truncation notice (the model half is inside the item already).
pub(crate) fn initial_items_capped(
    config_dir: &std::path::Path,
    cwd: &std::path::Path,
    model: &str,
    date: &str,
    instructions_max: usize,
    memory: Option<&hotl_engine::MemoryFiles>,
    git: Option<GitLines>,
) -> (Vec<hotl_types::Item>, Vec<String>) {
    let mut items = vec![hotl_context::environment(cwd, model, date)];
    let mut notices = Vec::new();
    let mut git = git.unwrap_or_else(|| GitReads::start(cwd).finish());
    let refused = git.refused.take();
    if let Some(orientation) = workspace_orientation_item(cwd, git) {
        items.push(orientation);
    }
    let in_a_repo = cwd.ancestors().any(|dir| dir.join(".git").exists());
    notices.extend(refused.filter(|_| in_a_repo).map(|why| {
        format!(
            "{why}. The start-up summary has no branch, status or recent commits, and the \
             project is named by its folder, not its remote."
        )
    }));
    // Two memory files, two caps (0069 decision 11): the per-user one as
    // before, then the project's. `off` loads neither.
    let memory_off = memory.is_some_and(|m| m.mode == hotl_engine::MemoryMode::Off);
    if !memory_off {
        if let Some((memory, notice)) = load_memory(config_dir) {
            items.push(memory);
            notices.extend(notice);
        }
        if let Some((item, notice)) =
            memory.and_then(|m| hotl_context::memory::load_project_memory(&m.dir, &m.project))
        {
            items.push(item);
            notices.extend(notice);
        }
    }
    let (instructions, skipped) = project_instructions(cwd, instructions_max);
    for (instructions, notice) in instructions {
        items.push(instructions);
        notices.extend(notice);
    }
    notices.extend(skipped);
    (items, notices)
}

/// The shared deadline for the orientation's git reads (0033 Task 8a): the
/// backstop that keeps a wedged repo (cold NFS, giant index) from holding
/// the first turn hostage. Expiry degrades that field to empty —
/// `workspace_orientation` already renders partial inputs.
const ORIENTATION_CAP: std::time::Duration = std::time::Duration::from_millis(1500);

pub(crate) const EARLY_GIT_FRESH: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(all(test, unix))]
fn start_capped(
    program: &str,
    args: &[&str],
    cwd: &std::path::Path,
) -> Option<hotl_store::capped::Capped> {
    crate::timing::add(crate::timing::Count::Subprocesses, 1);
    hotl_store::capped::Capped::start(program, args, cwd)
}

fn start_git(
    args: &'static [&'static str],
    cwd: &std::path::Path,
    deadline: std::time::Instant,
) -> hotl_store::capped::Later {
    crate::timing::add(crate::timing::Count::Subprocesses, 1);
    let cwd = cwd.to_path_buf();
    hotl_store::capped::Later::start(
        move || {
            let mut cmd = hotl_platform::git::local_command(&cwd)?;
            cmd.args(args);
            Ok(cmd)
        },
        deadline,
    )
}

fn later_lines(
    run: hotl_store::capped::Later,
    deadline: std::time::Instant,
    refused: &mut Option<String>,
) -> Vec<String> {
    later_lines_if_read(run, deadline, refused).unwrap_or_default()
}

pub(crate) fn later_lines_if_read(
    run: hotl_store::capped::Later,
    deadline: std::time::Instant,
    refused: &mut Option<String>,
) -> Option<Vec<String>> {
    match run.finish(deadline) {
        Ok(out) => out.map(|out| {
            String::from_utf8_lossy(&out)
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        }),
        Err(why) => {
            refused.get_or_insert(why);
            None
        }
    }
}

#[cfg(all(test, unix))]
fn capped_lines(
    run: Option<hotl_store::capped::Capped>,
    deadline: std::time::Instant,
) -> Vec<String> {
    run.and_then(|r| r.finish(deadline))
        .map(|out| {
            String::from_utf8_lossy(&out)
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(all(test, unix))]
pub(crate) fn run_capped(
    program: &str,
    args: &[&str],
    cwd: &std::path::Path,
    timeout: std::time::Duration,
) -> Vec<String> {
    capped_lines(
        start_capped(program, args, cwd),
        std::time::Instant::now() + timeout,
    )
}

pub(crate) struct GitReads {
    pub(crate) started: std::time::Instant,
    pub(crate) deadline: std::time::Instant,
    pub(crate) branch: hotl_store::capped::Later,
    pub(crate) status: hotl_store::capped::Later,
    pub(crate) commits: hotl_store::capped::Later,
}

#[derive(Debug, Default)]
pub(crate) struct GitLines {
    pub(crate) branch: Option<String>,
    pub(crate) status: Option<Vec<String>>,
    pub(crate) commits: Vec<String>,
    pub(crate) refused: Option<String>,
}

impl GitReads {
    pub(crate) fn start(cwd: &std::path::Path) -> Self {
        let started = std::time::Instant::now();
        let deadline = started + ORIENTATION_CAP;
        let git = |args: &'static [&'static str]| start_git(args, cwd, deadline);
        Self {
            started,
            deadline,
            branch: git(&["--no-optional-locks", "rev-parse", "--abbrev-ref", "HEAD"]),
            status: git(&[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=normal",
                hotl_platform::git::IGNORE_SUBMODULES,
            ]),
            commits: git(&[
                "--no-optional-locks",
                "log",
                "--no-show-signature",
                "-5",
                "--format=%s",
            ]),
        }
    }

    pub(crate) fn finish(self) -> GitLines {
        let mut refused = None;
        GitLines {
            branch: later_lines(self.branch, self.deadline, &mut refused)
                .into_iter()
                .next(),
            status: later_lines_if_read(self.status, self.deadline, &mut refused),
            commits: later_lines(self.commits, self.deadline, &mut refused),
            refused,
        }
    }
}

/// Gather branch/status/commits/top-level for the orientation item (0032);
/// hotl-context stays pure, so the git runs live here. Any failure is an
/// empty input. The three git reads run concurrently against one shared
/// [`ORIENTATION_CAP`] deadline (0033 Task 8a), so the wall cost is
/// `min(slowest command, cap)` instead of the serial sum.
pub(crate) fn workspace_orientation_item(
    cwd: &std::path::Path,
    git: GitLines,
) -> Option<hotl_types::Item> {
    let mut top: Vec<String> = std::fs::read_dir(cwd)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| {
                    let mut name = e.file_name().to_string_lossy().into_owned();
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        name.push('/');
                    }
                    name
                })
                .collect()
        })
        .unwrap_or_default();
    top.sort();
    hotl_context::workspace_orientation(
        git.branch.as_deref(),
        git.status.as_deref(),
        &git.commits,
        &top,
    )
}
