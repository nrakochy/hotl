use crate::agent::session::lineage::log_or_stop;
use hotl_store::SessionLog;

/// A session's worktree, open and locked, with the one line both the human
/// and the model read about it (0065).
#[derive(Debug)]
pub(crate) struct OpenedWorktree {
    pub(crate) lease: hotl_store::worktree::Leased,
    pub(crate) note: String,
}

/// `-w [name]`: open the worktree on its branch (derived from the session id
/// when unnamed), lock it for this session and record it in the log.
pub(crate) fn open_worktree(
    cwd: &std::path::Path,
    now_ms: u64,
    log: &mut SessionLog,
    arg: &crate::tui::WorktreeArg,
) -> Result<OpenedWorktree, String> {
    let branch = arg
        .name()
        .map(str::to_string)
        .unwrap_or_else(|| hotl_store::worktree::derived_branch(&log.session_id));
    let wt = hotl_store::worktree::SessionWorktree::open(cwd, &branch)?;
    if let Err(e) = log.append(
        &hotl_types::EntryPayload::WorktreeSet {
            path: Some(wt.path().display().to_string()),
            branch: Some(branch.clone()),
        },
        now_ms,
    ) {
        return Err(format!(
            "the worktree at {} on branch {branch} was made but could not be recorded in the \
             session log ({e}); remove it with hotl gc",
            wt.path().display()
        ));
    }
    let note = worktree_note(cwd, wt.path(), &branch, None);
    Ok(OpenedWorktree {
        lease: wt.lease(&log.session_id)?,
        note,
    })
}

/// Resume or fork: reopen the chain's worktree (recreating a gone directory
/// from its branch), or write the `--no-worktree` tombstone. A live lock held
/// by another process, or a gone branch, refuses with the way out.
pub(crate) fn reopen_worktree(
    cwd: &std::path::Path,
    now_ms: u64,
    log: &mut SessionLog,
    inherited: &(String, String),
    previous: &str,
    no_worktree: bool,
) -> Result<Option<OpenedWorktree>, String> {
    use hotl_store::worktree::{list_session_worktrees, Reopened, SessionWorktree};
    let (path, branch) = inherited;
    if no_worktree {
        log_or_stop(
            log,
            &hotl_types::EntryPayload::WorktreeSet {
                path: None,
                branch: None,
            },
            now_ms,
            "the --no-worktree choice",
        )?;
        return Ok(None);
    }
    let path = std::path::Path::new(path);
    let me = std::process::id();
    if let Some(lock) = list_session_worktrees(cwd)
        .into_iter()
        .find(|l| l.path == path)
        .and_then(|l| l.lock)
    {
        if let Some(pid) = lock
            .pid
            .filter(|p| *p != me && hotl_platform::process::pid_alive(*p))
        {
            return Err(format!(
                "session {} is already open (pid {pid}) in {}",
                lock.session_id,
                path.display()
            ));
        }
    }
    let (wt, how) = SessionWorktree::reopen(cwd, path, branch).map_err(|e| {
        format!(
            "this session worked on branch `{branch}`, which cannot be reopened ({e}); resume in \
             the main checkout with --no-worktree"
        )
    })?;
    // Copy-forward, like the name: this log is self-contained.
    log_or_stop(
        log,
        &hotl_types::EntryPayload::WorktreeSet {
            path: Some(wt.path().display().to_string()),
            branch: Some(branch.clone()),
        },
        now_ms,
        "the worktree",
    )?;
    let note = worktree_note(
        cwd,
        wt.path(),
        branch,
        (how == Reopened::RecreatedFromBranch).then_some(branch.as_str()),
    );
    Ok(Some(OpenedWorktree {
        lease: wt.lease_after(&log.session_id, previous)?,
        note,
    }))
}

/// `working in worktree .git/hotl-worktrees/fix-auth on branch fix-auth`.
pub(crate) fn worktree_note(
    cwd: &std::path::Path,
    path: &std::path::Path,
    branch: &str,
    recreated_from: Option<&str>,
) -> String {
    let canon = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let rel = path
        .strip_prefix(&canon)
        .or_else(|_| path.strip_prefix(cwd))
        .unwrap_or(path);
    let rel = rel.display().to_string();
    let rel = if cfg!(windows) {
        rel.replace('\\', "/")
    } else {
        rel
    };
    let mut note = format!("working in worktree {rel} on branch {branch}");
    if let Some(b) = recreated_from {
        note.push_str(&format!(" (recreated from branch {b})"));
    }
    note
}

/// 0065 T5–T7 — the session root: open, reopen, the log entries, the note,
/// the lock's life.
#[cfg(test)]
mod worktree_session_tests {
    use super::*;
    use crate::agent::scaffold::files_for_root;
    use crate::agent::scaffold::memory_files_at;
    use crate::agent::scaffold::plan_files_at;
    use crate::agent::session::context::fresh_context_capped;
    use crate::tui::WorktreeArg;
    use hotl_store::worktree::{list_session_worktrees, SessionWorktree};
    use hotl_store::{Masker, SessionLog};

    #[test]
    fn plan_and_memory_files_follow_the_session_root() {
        let root = tempfile::tempdir().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let here = hotl_store::project::id(&cwd);
        let plan = plan_files_at(&here, Some("docs"), &cwd);
        let memory = memory_files_at(here, hotl_engine::MemoryMode::ReadWrite);
        let id = hotl_store::project::id(root.path());
        assert_ne!(id, hotl_store::project::id(&cwd));
        let (p, m) = files_for_root(plan.as_ref(), Some("docs"), memory.as_ref(), root.path());
        let p = p.unwrap();
        assert_eq!(p.project, id);
        assert!(p.dir.ends_with(&id), "{:?}", p.dir);
        assert_eq!(
            p.repo_mirror,
            Some(root.path().join("docs").join("hotl-plan.md"))
        );
        let m = m.unwrap();
        assert_eq!(m.project, id);
        assert!(m.dir.ends_with(&id), "{:?}", m.dir);
        assert_eq!(m.mode, hotl_engine::MemoryMode::ReadWrite);
        let (p, m) = files_for_root(None, None, None, root.path());
        assert!(p.is_none() && m.is_none(), "a dial that is off stays off");
    }

    #[allow(clippy::disallowed_methods)]
    fn git(dir: &std::path::Path, args: &[&str]) -> Option<std::process::Output> {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .ok()
            .filter(|o| o.status.success())
    }

    use hotl_platform::testing::git::scratch_repo as repo;

    fn log_in(store: &std::path::Path) -> SessionLog {
        SessionLog::create(store, "m", None, Masker::empty(), 1).unwrap()
    }

    #[test]
    fn a_worktree_session_logs_the_worktree_set_locks_and_unlocks_on_drop() {
        let Some(repo) = repo() else { return };
        let store = tempfile::tempdir().unwrap();
        let mut log = log_in(store.path());
        let sid = log.session_id.clone();
        let opened = open_worktree(
            repo.path(),
            2,
            &mut log,
            &WorktreeArg::Named("fix-auth".into()),
        )
        .unwrap();
        assert_eq!(opened.lease.branch(), "fix-auth");
        assert!(opened
            .note
            .starts_with("working in worktree .git/hotl-worktrees/fix-auth on branch fix-auth"));
        let recorded = hotl_store::session_worktree(log.path()).unwrap();
        assert_eq!(recorded.1, "fix-auth");
        assert_eq!(std::path::Path::new(&recorded.0), opened.lease.path());
        let listed = list_session_worktrees(repo.path());
        assert_eq!(listed[0].lock.as_ref().unwrap().session_id, sid);
        assert_eq!(
            listed[0].lock.as_ref().unwrap().pid,
            Some(std::process::id())
        );
        drop(opened);
        assert_eq!(
            list_session_worktrees(repo.path())[0].lock,
            None,
            "a clean end unlocks (T7)"
        );
        // Derived: the branch is the session id under `hotl/`.
        let mut log2 = log_in(store.path());
        let derived = open_worktree(repo.path(), 3, &mut log2, &WorktreeArg::Derived).unwrap();
        assert_eq!(derived.lease.branch(), format!("hotl/{}", log2.session_id));
    }

    #[test]
    fn a_failed_worktree_write_stops_the_open_and_names_the_worktree() {
        let Some(repo) = repo() else { return };
        let store = tempfile::tempdir().unwrap();
        let mut log = log_in(store.path());
        log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
        let err = open_worktree(
            repo.path(),
            2,
            &mut log,
            &WorktreeArg::Named("fix-auth".into()),
        )
        .unwrap_err();
        let listed = list_session_worktrees(repo.path());
        assert_eq!(listed.len(), 1);
        let made = listed[0].path.display().to_string();
        assert!(
            err.starts_with(&format!(
                "the worktree at {made} on branch fix-auth was made but could not be recorded \
                 in the session log ("
            )),
            "{err}"
        );
        assert!(err.ends_with("); remove it with hotl gc"), "{err}");
    }

    #[test]
    fn resume_reopens_the_same_worktree_and_relocks_it() {
        let Some(repo) = repo() else { return };
        let store = tempfile::tempdir().unwrap();
        let mut log = log_in(store.path());
        let first = open_worktree(
            repo.path(),
            2,
            &mut log,
            &WorktreeArg::Named("fix-auth".into()),
        )
        .unwrap();
        let inherited = (
            first.lease.path().display().to_string(),
            "fix-auth".to_string(),
        );
        drop(first);
        let mut child = log_in(store.path());
        let again = reopen_worktree(repo.path(), 3, &mut child, &inherited, "", false)
            .unwrap()
            .expect("reopened");
        assert_eq!(again.lease.path().display().to_string(), inherited.0);
        assert!(!again.note.contains("recreated"), "{}", again.note);
        assert_eq!(
            list_session_worktrees(repo.path())[0]
                .lock
                .as_ref()
                .unwrap()
                .session_id,
            child.session_id,
            "relocked for the new log"
        );
        assert_eq!(
            hotl_store::session_worktree(child.path()).unwrap().1,
            "fix-auth",
            "copied forward"
        );
    }

    #[test]
    fn reloading_a_worktree_session_in_its_own_process_takes_the_lock_over() {
        let Some(repo) = repo() else { return };
        let store = tempfile::tempdir().unwrap();
        let mut log = log_in(store.path());
        let first = open_worktree(
            repo.path(),
            2,
            &mut log,
            &WorktreeArg::Named("reload".into()),
        )
        .unwrap();
        let inherited = (
            first.lease.path().display().to_string(),
            "reload".to_string(),
        );
        let mut stranger = log_in(store.path());
        let err = reopen_worktree(
            repo.path(),
            3,
            &mut stranger,
            &inherited,
            "01JUNRELATED",
            false,
        )
        .unwrap_err();
        assert!(err.contains("is in use by session"), "{err}");
        let mut child = log_in(store.path());
        let again = reopen_worktree(
            repo.path(),
            4,
            &mut child,
            &inherited,
            &log.session_id,
            false,
        )
        .unwrap()
        .expect("reopened");
        drop(first);
        assert_eq!(
            list_session_worktrees(repo.path())[0]
                .lock
                .as_ref()
                .unwrap()
                .session_id,
            child.session_id
        );
        drop(again);
        assert!(list_session_worktrees(repo.path())[0].lock.is_none());
    }

    #[test]
    fn resume_recreates_a_deleted_worktree_from_its_branch() {
        let Some(repo) = repo() else { return };
        let store = tempfile::tempdir().unwrap();
        let mut log = log_in(store.path());
        let first = open_worktree(
            repo.path(),
            2,
            &mut log,
            &WorktreeArg::Named("fix-auth".into()),
        )
        .unwrap();
        std::fs::write(first.lease.path().join("b.txt"), "b\n").unwrap();
        git(first.lease.path(), &["add", "-A"]).unwrap();
        git(first.lease.path(), &["commit", "-qm", "b"]).unwrap();
        let inherited = (
            first.lease.path().display().to_string(),
            "fix-auth".to_string(),
        );
        drop(first);
        std::fs::remove_dir_all(&inherited.0).unwrap();
        let mut child = log_in(store.path());
        let again = reopen_worktree(repo.path(), 3, &mut child, &inherited, "", false)
            .unwrap()
            .unwrap();
        assert!(
            again.note.contains("recreated from branch fix-auth"),
            "{}",
            again.note
        );
        assert!(again.lease.path().join("b.txt").exists());
    }

    #[test]
    fn resume_refuses_when_the_branch_is_gone_unless_no_worktree() {
        let Some(repo) = repo() else { return };
        let store = tempfile::tempdir().unwrap();
        let mut log = log_in(store.path());
        let first =
            open_worktree(repo.path(), 2, &mut log, &WorktreeArg::Named("gone".into())).unwrap();
        let inherited = (first.lease.path().display().to_string(), "gone".to_string());
        drop(first);
        std::fs::remove_dir_all(&inherited.0).unwrap();
        git(repo.path(), &["worktree", "prune"]).unwrap();
        git(repo.path(), &["branch", "-D", "gone"]).unwrap();
        let mut child = log_in(store.path());
        let err = reopen_worktree(repo.path(), 3, &mut child, &inherited, "", false).unwrap_err();
        assert!(err.contains("--no-worktree"), "{err}");
        assert!(err.contains("gone"), "{err}");
        // `--no-worktree` writes the tombstone and roots nowhere.
        let none = reopen_worktree(repo.path(), 4, &mut child, &inherited, "", true).unwrap();
        assert!(none.is_none());
        assert_eq!(
            hotl_store::session_worktree(child.path()),
            None,
            "the tombstone folds"
        );
        assert_eq!(hotl_store::replay(child.path()).unwrap().worktree, None);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_second_open_of_a_live_worktree_session_is_refused() {
        let Some(repo) = repo() else { return };
        let store = tempfile::tempdir().unwrap();
        let mut log = log_in(store.path());
        let first =
            open_worktree(repo.path(), 2, &mut log, &WorktreeArg::Named("busy".into())).unwrap();
        let inherited = (first.lease.path().display().to_string(), "busy".to_string());
        // Another live process holds it: a lock whose pid is a running child.
        let mut sleeper = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        drop(first);
        git(
            repo.path(),
            &[
                "worktree",
                "lock",
                "--reason",
                &format!("hotl 01JOTHER pid {}", sleeper.id()),
                &inherited.0,
            ],
        )
        .unwrap();
        let mut child = log_in(store.path());
        let err = reopen_worktree(repo.path(), 3, &mut child, &inherited, "", false).unwrap_err();
        assert!(err.contains("already open"), "{err}");
        assert!(err.contains(&sleeper.id().to_string()), "{err}");
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        // Dead now: the stale lock is not an owner.
        let again = reopen_worktree(repo.path(), 4, &mut child, &inherited, "", false).unwrap();
        assert!(again.is_some());
        // The same branch a second time from `-w` is refused by git itself.
        let mut other = log_in(store.path());
        let err = open_worktree(
            repo.path(),
            5,
            &mut other,
            &WorktreeArg::Named("busy".into()),
        )
        .unwrap_err();
        assert!(err.contains("busy"), "{err}");
    }

    /// The orientation ran in the worktree (so the model reads its branch),
    /// and the note follows it as a system reminder; the human gets it as a
    /// notice.
    #[test]
    fn the_orientation_item_names_the_worktree_branch_and_the_note_follows_it() {
        let Some(repo) = repo() else { return };
        let wt = SessionWorktree::open(repo.path(), "fix-auth").unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let note = worktree_note(repo.path(), wt.path(), "fix-auth", None);
        let (items, notices) = fresh_context_capped(
            config_dir.path(),
            wt.path(),
            "m",
            "2026-10-23",
            false,
            None,
            hotl_context::INSTRUCTIONS_BUDGET_BYTES,
            None,
            Some(&note),
            None,
        );
        let texts: Vec<&str> = items
            .iter()
            .filter_map(|i| match i {
                hotl_types::Item::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let orientation = texts
            .iter()
            .position(|t| t.contains("branch: fix-auth") || t.contains("fix-auth"))
            .expect("the orientation names the branch");
        assert!(
            texts[orientation + 1].contains(&note),
            "the note follows the orientation: {:?}",
            texts
        );
        assert!(texts[orientation + 1].contains("<system-reminder>"));
        assert_eq!(notices, vec![note]);
        assert!(worktree_note(repo.path(), wt.path(), "x", Some("x"))
            .ends_with("(recreated from branch x)"));
    }

    #[test]
    fn the_real_seed_with_a_worktree_note_is_never_offered_for_folding() {
        let Some(repo) = repo() else { return };
        let wt = SessionWorktree::open(repo.path(), "fix-auth").unwrap();
        std::fs::write(wt.path().join("AGENTS.md"), "never push\n").unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(config_dir.path().join("memory")).unwrap();
        std::fs::write(
            config_dir.path().join("memory/MEMORY.md"),
            "prefer small commits\n",
        )
        .unwrap();
        let note = worktree_note(repo.path(), wt.path(), "fix-auth", None);
        let (seed, _) = fresh_context_capped(
            config_dir.path(),
            wt.path(),
            "m",
            "2026-12-02",
            false,
            None,
            hotl_context::INSTRUCTIONS_BUDGET_BYTES,
            None,
            Some(&note),
            None,
        );
        assert!(seed.iter().any(|i| matches!(
            i,
            hotl_types::Item::User { text, .. } if text.contains(&note)
        )));
        assert!(seed.iter().any(|i| matches!(
            i,
            hotl_types::Item::User {
                synthetic: Some(hotl_types::SyntheticReason::ProjectInstructions),
                ..
            }
        )));
        let items = crate::agent::tests::with_four_turns(&seed);
        let plan = hotl_context::compaction::plan(&items, 10, usize::MAX).expect("plan");
        assert_eq!(plan.prefix_end, seed.len());
    }
}
