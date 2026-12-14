//! Retention / GC (owed since M2/M3b): bound the growth of the append-only
//! stores by age and count. Prunes a whole session as a unit — its `.jsonl`
//! log, its `.blobs/` (evicted tool results), and, for sessions from before
//! 0054, its legacy shadow snapshot repo — so nothing is left half-deleted.
//! Never touches the workspace, never rewrites a file in place (append-only
//! stays append-only; deletion is the only GC, per the retention row in
//! SECURITY.md/RELIABILITY.md).
//!
//! **Lineage-aware** (T2-5): resume is fork, so a resumed conversation is a
//! chain whose ancestors are old by definition. GC never prunes a session that
//! a retained session descends from.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The session-worktree sweep (0065 T8) lives with the git plumbing; `hotl gc`
/// reaches it from here beside the retention report.
pub use crate::worktree::{sweep_worktrees, WorktreeSweep};

/// What to keep. A session is pruned if it exceeds *either* limit. Both `None`
/// = keep everything (the safe default; GC is opt-in).
#[derive(Debug, Clone, Default)]
pub struct RetentionPolicy {
    /// Delete sessions older than this.
    pub max_age: Option<Duration>,
    /// Keep at most this many (the newest); delete the rest.
    pub max_sessions: Option<usize>,
}

impl RetentionPolicy {
    pub fn is_noop(&self) -> bool {
        self.max_age.is_none() && self.max_sessions.is_none()
    }
}

/// A pruned session and the bytes it freed.
#[derive(Debug)]
pub struct PrunedSession {
    pub id: String,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct GcReport {
    pub pruned: Vec<PrunedSession>,
    /// Sessions the age/count policy selected but lineage rescued: a retained
    /// session descends from them, so deleting them would destroy a live
    /// conversation (T2-5).
    pub protected: Vec<String>,
    /// `(session id, first error)` for a session whose deletion failed in whole
    /// or in part. `pruned[].bytes` counts only bytes actually removed, so a
    /// report can never claim space it did not free (T2-5b).
    pub failed: Vec<(String, String)>,
    pub dry_run: bool,
    pub in_use: Vec<String>,
}

impl GcReport {
    pub fn bytes_freed(&self) -> u64 {
        self.pruned.iter().map(|p| p.bytes).sum()
    }
}

/// Prune sessions under `data_dir` (which holds `sessions/`, `shadow/`) per
/// `policy`. `dry_run` reports what *would* go without deleting.
///
/// INVARIANT: a session that any retained session descends from is never
/// pruned. Resume is fork, so a resumed conversation's ancestors are old by
/// definition and an age/count policy alone would delete the history the user
/// considers current. Enforced by `gc_never_prunes_an_ancestor_of_a_retained_session`.
pub fn gc(data_dir: &Path, policy: &RetentionPolicy, dry_run: bool) -> GcReport {
    let sessions_dir = data_dir.join("sessions");
    let shadow_dir = data_dir.join("shadow");
    // (id, log path, modified), newest first.
    let sessions = crate::list_sessions(&sessions_dir);
    let now = SystemTime::now();

    let mut report = GcReport {
        dry_run,
        ..Default::default()
    };

    // Pass 1 — what age/count alone would take.
    let over_policy: Vec<bool> = sessions
        .iter()
        .enumerate()
        .map(|(idx, (_, _, modified))| {
            let too_old = policy.max_age.is_some_and(|max| {
                now.duration_since(*modified)
                    .map(|age| age > max)
                    .unwrap_or(false)
            });
            let over_count = policy.max_sessions.is_some_and(|keep| idx >= keep);
            too_old || over_count
        })
        .collect();

    // Pass 2 — the ancestor closure of everything pass 1 keeps. `ancestor_ids`
    // walks the *whole* chain from each retained session, so a rescued
    // ancestor's own ancestors are already in the set; no fixpoint is needed.
    let mut protected: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut in_use: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for ((id, log_path, _), over) in sessions.iter().zip(&over_policy) {
        if !over {
            protected.extend(crate::ancestor_ids(&sessions_dir, id));
        } else if log_is_open(log_path) {
            in_use.insert(id);
            protected.extend(crate::ancestor_ids(&sessions_dir, id));
        }
    }

    for ((id, log_path, _), over) in sessions.iter().zip(&over_policy) {
        if !over {
            continue;
        }
        if in_use.contains(id.as_str()) {
            report.in_use.push(id.clone());
            continue;
        }
        if protected.contains(id) {
            report.protected.push(id.clone());
            continue;
        }
        let targets = session_paths(log_path, &shadow_dir, id);
        let mut bytes = 0u64;
        let mut failure: Option<String> = None;
        for p in &targets {
            let size = dir_or_file_size(p);
            if dry_run {
                bytes += size;
                continue;
            }
            match remove(p) {
                Ok(()) => bytes += size,
                Err(e) => {
                    failure = Some(format!("{}: {e}", p.display()));
                    break;
                }
            }
        }
        match failure {
            Some(e) => report.failed.push((id.clone(), e)),
            None => report.pruned.push(PrunedSession {
                id: id.clone(),
                bytes,
            }),
        }
    }
    report
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub sessions: Vec<String>,
    pub paths: Vec<(PathBuf, u64)>,
}

impl Deleted {
    pub fn bytes(&self) -> u64 {
        self.paths.iter().map(|(_, size)| size).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteError {
    NotFound,
    InUse,
    HasDescendants(Vec<String>),
    Failed { path: PathBuf, error: String },
}

impl std::fmt::Display for DeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no saved session has that id"),
            Self::InUse => write!(f, "the session is open in another hotl process"),
            Self::HasDescendants(ids) => write!(
                f,
                "{} later session(s) were resumed from it: {}. Delete them too, or keep it",
                ids.len(),
                ids.join(", ")
            ),
            Self::Failed { path, error } => {
                write!(f, "could not delete {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for DeleteError {}

pub fn delete_session(
    data_dir: &Path,
    id: &str,
    include_descendants: bool,
    dry_run: bool,
) -> Result<Deleted, DeleteError> {
    let sessions_dir = data_dir.join("sessions");
    let shadow_dir = data_dir.join("shadow");
    let listed = crate::catalog::summaries(&sessions_dir);
    let Some(root) = listed.iter().find(|s| s.id == id) else {
        return Err(DeleteError::NotFound);
    };
    let mut children: std::collections::HashMap<&str, Vec<&crate::SessionSummary>> =
        std::collections::HashMap::new();
    for s in &listed {
        if let Some(parent) = s.parent.as_deref() {
            children.entry(parent).or_default().push(s);
        }
    }
    let mut chain = vec![root];
    let mut seen = std::collections::HashSet::from([root.id.as_str()]);
    let mut at = 0;
    while let Some(current) = chain.get(at) {
        for child in children.get(current.id.as_str()).into_iter().flatten() {
            if seen.insert(child.id.as_str()) {
                chain.push(child);
            }
        }
        at += 1;
    }
    if chain.len() > 1 && !include_descendants {
        return Err(DeleteError::HasDescendants(
            chain[1..].iter().map(|s| s.id.clone()).collect(),
        ));
    }
    if chain.iter().any(|s| log_is_open(&s.path)) {
        return Err(DeleteError::InUse);
    }
    let mut targets: Vec<PathBuf> = Vec::new();
    for s in &chain {
        let mut paths = session_paths(&s.path, &shadow_dir, &s.id);
        paths.pop();
        targets.extend(paths);
    }
    targets.extend(chain.iter().rev().map(|s| s.path.clone()));
    let mut deleted = Deleted {
        sessions: chain.iter().map(|s| s.id.clone()).collect(),
        paths: Vec::new(),
    };
    for path in targets {
        if std::fs::symlink_metadata(&path).is_err() {
            continue;
        }
        let size = dir_or_file_size(&path);
        if !dry_run {
            remove(&path).map_err(|e| DeleteError::Failed {
                path: path.clone(),
                error: e.to_string(),
            })?;
        }
        deleted.paths.push((path, size));
    }
    Ok(deleted)
}

fn log_is_open(log_path: &Path) -> bool {
    match std::fs::File::open(log_path) {
        Ok(file) => held_by_another(&file),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

const OPEN_LOOKS: u32 = 10;
const OPEN_LOOK_GAP: std::time::Duration = std::time::Duration::from_millis(20);

fn held_by_another(file: &std::fs::File) -> bool {
    held_by_another_with(file, || {})
}

#[allow(clippy::disallowed_methods)]
fn held_by_another_with(file: &std::fs::File, after_first_look: impl FnOnce()) -> bool {
    let mut after_first_look = Some(after_first_look);
    for look in 0..OPEN_LOOKS {
        if let Ok(true) = hotl_platform::try_lock_exclusive(file) {
            let _ = hotl_platform::unlock(file);
            return false;
        }
        if let Some(hook) = after_first_look.take() {
            hook();
        }
        if look + 1 < OPEN_LOOKS {
            std::thread::sleep(OPEN_LOOK_GAP);
        }
    }
    true
}

pub fn store_size(data_dir: &Path) -> (usize, u64) {
    let sessions = crate::list_sessions(&data_dir.join("sessions"));
    let shadow_dir = data_dir.join("shadow");
    let bytes = sessions
        .iter()
        .flat_map(|(id, log_path, _)| session_paths(log_path, &shadow_dir, id))
        .map(|p| dir_or_file_size(&p))
        .sum();
    (sessions.len(), bytes)
}

pub fn sweep_orphan_folders(sessions_dir: &Path, dry_run: bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext != "blobs" && ext != "jobs" {
            continue;
        }
        if std::fs::symlink_metadata(path.with_extension("jsonl")).is_ok() {
            continue;
        }
        if dry_run || remove(&path).is_ok() {
            out.push(path);
        }
    }
    out.sort();
    out
}

pub fn sweep_ephemeral_folders(temp_dir: &Path, dry_run: bool) -> Vec<PathBuf> {
    sweep_ephemeral_folders_older_than(temp_dir, dry_run, std::time::Duration::from_secs(10))
}

fn modified_within(path: &Path, young: std::time::Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map_or(true, |t| t.elapsed().map_or(true, |age| age < young))
}

fn sweep_ephemeral_folders_older_than(
    temp_dir: &Path,
    dry_run: bool,
    young: std::time::Duration,
) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(temp_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("hotl-ephemeral-"))
        {
            continue;
        }
        let path = entry.path();
        let logs = crate::list_sessions(&path.join("sessions"));
        if logs.is_empty()
            || logs
                .iter()
                .any(|(_, log, _)| modified_within(log, young) || log_is_open(log))
        {
            continue;
        }
        if dry_run || remove(&path).is_ok() {
            out.push(path);
        }
    }
    out.sort();
    out
}

/// The on-disk artifacts of one session: log, blob dir, the background-job
/// dir (0064), and the legacy shadow repo (undo was removed in 0054; the path
/// is still swept so old installs drain).
fn session_paths(log_path: &Path, shadow_dir: &Path, id: &str) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(stem) = log_path.file_stem().and_then(|s| s.to_str()) {
        v.push(log_path.with_file_name(format!("{stem}.blobs")));
        v.push(log_path.with_file_name(format!("{stem}.jobs")));
    }
    v.push(shadow_dir.join(format!("{id}.git")));
    v.push(log_path.to_path_buf());
    v
}

fn dir_or_file_size(p: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if meta.is_dir() {
        std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| dir_or_file_size(&e.path())).sum())
            .unwrap_or(0)
    } else {
        meta.len()
    }
}

/// INVARIANT: reported bytes were actually freed. A deletion that fails lands
/// in `failed` and contributes nothing to `bytes_freed()`. Enforced by
/// `a_failed_delete_is_reported_and_not_counted_as_freed`.
fn remove(p: &Path) -> std::io::Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return Ok(()); // already gone — nothing to free, nothing to report
    };
    if meta.is_dir() {
        std::fs::remove_dir_all(p)
    } else {
        std::fs::remove_file(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Masker, ParentRef, SessionLog};

    fn make_session(sessions: &Path, shadow: &Path) -> String {
        let log = SessionLog::create(sessions, "m", None, Masker::empty(), 0).unwrap();
        let id = log.session_id.clone();
        // Give it a blob, a job dir and a shadow dir so pruning covers all four.
        log.write_blob("t1", "big result").unwrap();
        std::fs::create_dir_all(sessions.join(format!("{id}.jobs/a1b2c3"))).unwrap();
        std::fs::write(
            sessions.join(format!("{id}.jobs/a1b2c3/log")),
            "job output\n",
        )
        .unwrap();
        std::fs::create_dir_all(shadow.join(format!("{id}.git"))).unwrap();
        std::fs::write(shadow.join(format!("{id}.git/HEAD")), "ref").unwrap();
        id
    }

    /// 0064 T6: the `.jobs` dir goes with its session, and its bytes count
    /// toward what the report says was freed.
    #[test]
    fn gc_prunes_the_jobs_dir_with_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let shadow = dir.path().join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();
        let old = make_session(&sessions, &shadow);
        let new = make_session(&sessions, &shadow);
        backdate(&sessions, &old, Duration::from_secs(7200));
        backdate(&sessions, &new, Duration::from_secs(60));
        let jobs_dir = sessions.join(format!("{old}.jobs"));
        assert!(jobs_dir.join("a1b2c3/log").exists());
        let policy = RetentionPolicy {
            max_sessions: Some(1),
            max_age: None,
        };
        let report = gc(dir.path(), &policy, false);
        assert_eq!(report.pruned.len(), 1);
        assert_eq!(report.pruned[0].id, old);
        assert!(!jobs_dir.exists(), "the job dir is pruned with the session");
        assert!(sessions.join(format!("{new}.jobs/a1b2c3/log")).exists());
        assert!(
            report.pruned[0].bytes >= "job output\n".len() as u64,
            "the job log's bytes are counted"
        );
    }

    /// Backdate a session's log so age-based policy sees it as `ago` old.
    /// Replaces `thread::sleep` for mtime ordering — exact, and it works on
    /// coarse-mtime filesystems where a 10 ms sleep does not (§8 flakiness).
    fn backdate(sessions: &Path, id: &str, ago: Duration) {
        let path = sessions.join(format!("{id}.jsonl"));
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        let when = SystemTime::now() - ago;
        f.set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    /// A parent→child chain of `depth` sessions; returns the ids oldest-first.
    fn make_chain(sessions: &Path, shadow: &Path, depth: usize) -> Vec<String> {
        let mut ids = Vec::new();
        let mut parent: Option<String> = None;
        for _ in 0..depth {
            let log = SessionLog::create(
                sessions,
                "m",
                parent.clone().map(ParentRef::unpinned),
                Masker::empty(),
                0,
            )
            .unwrap();
            let id = log.session_id.clone();
            log.write_blob("t1", "big result").unwrap();
            std::fs::create_dir_all(shadow.join(format!("{id}.git"))).unwrap();
            parent = Some(id.clone());
            ids.push(id);
        }
        ids
    }

    #[test]
    fn gc_never_prunes_an_ancestor_of_a_retained_session() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let sessions = data.join("sessions");
        let shadow = data.join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();

        // One conversation, resumed twice → a 3-deep chain. Keep 1.
        let chain = make_chain(&sessions, &shadow, 3);
        let policy = RetentionPolicy {
            max_sessions: Some(1),
            max_age: None,
        };
        let report = gc(data, &policy, false);

        assert!(
            report.pruned.is_empty(),
            "every session is an ancestor of the one retained: {:?}",
            report.pruned.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
        assert_eq!(report.protected.len(), 2, "two ancestors rescued");
        for id in &chain {
            assert!(
                sessions.join(format!("{id}.jsonl")).exists(),
                "{id} must survive — a live conversation depends on it"
            );
        }
    }

    /// Forking at a prefix keeps the parent's *blobs* reachable (a kept tool
    /// result may live in one), so lineage protection has to cover the whole
    /// artifact set, not just the `.jsonl`. It does — `session_paths` prunes
    /// log + blobs + shadow together and protection is per-session-id — and
    /// this pins it so a later split of the three can't quietly break forks.
    #[test]
    fn gc_protects_a_forked_from_parents_blob_dir() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let sessions = data.join("sessions");
        let shadow = data.join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();

        let chain = make_chain(&sessions, &shadow, 2);
        let parent = chain.first().unwrap();
        let policy = RetentionPolicy {
            max_sessions: Some(1),
            max_age: None,
        };
        let report = gc(data, &policy, false);

        assert_eq!(report.protected, [parent.as_str()]);
        assert!(
            sessions.join(format!("{parent}.jsonl")).exists(),
            "the forked-from log survives"
        );
        assert!(
            sessions.join(format!("{parent}.blobs")).is_dir(),
            "so do its blobs — a fork's inherited tool results point into them"
        );
    }

    #[test]
    fn gc_still_prunes_a_session_nothing_descends_from() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let sessions = data.join("sessions");
        let shadow = data.join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();

        let orphan = make_chain(&sessions, &shadow, 1).pop().unwrap();
        let chain = make_chain(&sessions, &shadow, 2); // newer than the orphan
        let newest = chain.last().unwrap().clone();

        let policy = RetentionPolicy {
            max_sessions: Some(1),
            max_age: None,
        };
        let report = gc(data, &policy, false);

        let pruned: Vec<&str> = report.pruned.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            pruned,
            [orphan.as_str()],
            "only the standalone session goes"
        );
        assert!(sessions.join(format!("{newest}.jsonl")).exists());
        assert!(!sessions.join(format!("{orphan}.jsonl")).exists());
    }

    #[test]
    fn count_cap_prunes_oldest_and_all_three_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let sessions = data.join("sessions");
        let shadow = data.join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();

        let ids: Vec<String> = (0..3).map(|_| make_session(&sessions, &shadow)).collect();
        // Deterministic newest-first ordering without sleeping (§8 flakiness).
        for (i, id) in ids.iter().enumerate() {
            backdate(&sessions, id, Duration::from_secs(3600 * (3 - i as u64)));
        }

        // Keep the newest 1 → the two oldest are pruned.
        let policy = RetentionPolicy {
            max_sessions: Some(1),
            max_age: None,
        };
        let report = gc(data, &policy, false);
        assert_eq!(report.pruned.len(), 2, "two oldest pruned");
        // The newest survives with its blobs + shadow; the oldest are gone.
        let newest = ids.last().unwrap();
        assert!(sessions.join(format!("{newest}.jsonl")).exists());
        for pruned in &report.pruned {
            assert!(!sessions.join(format!("{}.jsonl", pruned.id)).exists());
            assert!(
                !sessions.join(format!("{}.blobs", pruned.id)).exists(),
                "blob dir pruned"
            );
            assert!(
                !shadow.join(format!("{}.git", pruned.id)).exists(),
                "shadow repo pruned"
            );
        }
    }

    #[test]
    fn max_age_prunes_only_what_is_older_than_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let sessions = data.join("sessions");
        let shadow = data.join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();

        let old = make_session(&sessions, &shadow);
        let fresh = make_session(&sessions, &shadow);
        backdate(&sessions, &old, Duration::from_secs(30 * 86_400));
        backdate(&sessions, &fresh, Duration::from_secs(60));

        let policy = RetentionPolicy {
            max_age: Some(Duration::from_secs(7 * 86_400)),
            max_sessions: None,
        };
        let report = gc(data, &policy, false);
        let pruned: Vec<&str> = report.pruned.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(pruned, [old.as_str()], "only the 30-day-old session");
        assert!(sessions.join(format!("{fresh}.jsonl")).exists());
    }

    /// Make the session log undeletable, and give the caller a value whose
    /// drop undoes it.
    ///
    /// The behavior under test — that `gc` *reports* a failed delete rather
    /// than panicking or counting the bytes as freed — is genuinely
    /// cross-platform, so this is a twin rather than a skip. The mechanism has
    /// to differ: `0o555` on the parent directory is what stops an unlink on
    /// Unix, while on Windows the directory ACL does not, and the equivalent
    /// lever is holding a handle open without `FILE_SHARE_DELETE`.
    #[cfg(unix)]
    fn seal_against_deletion(sessions: &std::path::Path, _id: &str) -> impl Sized {
        use std::os::unix::fs::PermissionsExt;
        let original = std::fs::metadata(sessions).unwrap().permissions();
        std::fs::set_permissions(sessions, std::fs::Permissions::from_mode(0o555)).unwrap();

        struct Restore(std::path::PathBuf, std::fs::Permissions);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, self.1.clone());
            }
        }
        Restore(sessions.to_path_buf(), original)
    }

    #[cfg(windows)]
    fn seal_against_deletion(sessions: &std::path::Path, id: &str) -> impl Sized {
        use std::os::windows::fs::OpenOptionsExt;
        // Share mode 0 withholds `FILE_SHARE_DELETE`, and NTFS refuses the
        // unlink while any handle lacks it. Closing the handle is the undo, so
        // the returned `File` is the guard.
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(sessions.join(format!("{id}.blobs/t1.txt")))
            .unwrap()
    }

    #[test]
    fn a_failed_delete_is_reported_and_not_counted_as_freed() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let sessions = data.join("sessions");
        let shadow = data.join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();
        let id = make_session(&sessions, &shadow);
        let log_bytes = std::fs::metadata(sessions.join(format!("{id}.jsonl")))
            .unwrap()
            .len();

        let seal = seal_against_deletion(&sessions, &id);

        let policy = RetentionPolicy {
            max_sessions: Some(0),
            max_age: None,
        };
        let report = gc(data, &policy, false);
        drop(seal);

        assert_eq!(report.failed.len(), 1, "the failure must surface");
        assert_eq!(report.failed[0].0, id);
        assert!(
            sessions.join(format!("{id}.jsonl")).exists(),
            "the log really did survive — the report must not claim otherwise"
        );
        assert!(
            report.bytes_freed() < log_bytes,
            "the surviving log's {log_bytes} bytes must not be counted as freed, got {}",
            report.bytes_freed()
        );
    }

    fn store_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let shadow = dir.path().join("shadow");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();
        (dir, sessions, shadow)
    }

    fn prune_all() -> RetentionPolicy {
        RetentionPolicy {
            max_sessions: Some(0),
            max_age: None,
        }
    }

    fn pruned_ids(report: &GcReport) -> Vec<&str> {
        report.pruned.iter().map(|p| p.id.as_str()).collect()
    }

    #[test]
    fn a_look_at_a_log_lets_go_of_its_lock_before_the_file_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let looker = std::fs::File::open(&path).unwrap();
        assert!(!held_by_another(&looker));
        let owner = std::fs::File::open(&path).unwrap();
        assert!(matches!(
            hotl_platform::try_lock_exclusive(&owner),
            Ok(true)
        ));
        assert!(held_by_another(&looker));
        drop(looker);
    }

    #[test]
    fn a_lock_let_go_a_moment_after_the_first_look_is_not_an_open_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let owner = std::fs::File::open(&path).unwrap();
        assert!(matches!(
            hotl_platform::try_lock_exclusive(&owner),
            Ok(true)
        ));
        let (looked, look) = std::sync::mpsc::channel();
        let path_for_look = path.clone();
        let looking = std::thread::spawn(move || {
            let looker = std::fs::File::open(&path_for_look).unwrap();
            held_by_another_with(&looker, || {
                let _ = looked.send(());
            })
        });
        look.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the first look");
        drop(owner);
        assert!(!looking.join().unwrap());
    }

    #[test]
    fn a_lock_kept_through_every_look_is_an_open_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let owner = std::fs::File::open(&path).unwrap();
        assert!(matches!(
            hotl_platform::try_lock_exclusive(&owner),
            Ok(true)
        ));
        let looker = std::fs::File::open(&path).unwrap();
        let started = std::time::Instant::now();
        assert!(held_by_another(&looker));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        drop(owner);
    }

    #[test]
    fn gc_keeps_a_session_whose_log_is_open() {
        let (dir, sessions, _shadow) = store_dirs();
        let log = SessionLog::create(&sessions, "m", None, Masker::empty(), 0).unwrap();
        let id = log.session_id.clone();
        let report = gc(dir.path(), &prune_all(), false);
        assert!(sessions.join(format!("{id}.jsonl")).exists());
        assert_eq!(report.in_use, [id.as_str()]);
        assert!(pruned_ids(&report).is_empty());
        drop(log);
    }

    #[test]
    fn gc_keeps_the_ancestors_of_an_open_session() {
        let (dir, sessions, shadow) = store_dirs();
        let chain = make_chain(&sessions, &shadow, 2);
        let open = SessionLog::create(
            &sessions,
            "m",
            Some(ParentRef::unpinned(chain[1].clone())),
            Masker::empty(),
            0,
        )
        .unwrap();
        let report = gc(dir.path(), &prune_all(), false);
        assert!(pruned_ids(&report).is_empty(), "{:?}", pruned_ids(&report));
        assert_eq!(report.in_use, [open.session_id.as_str()]);
        let mut protected = report.protected.clone();
        protected.sort();
        let mut expected = chain.clone();
        expected.sort();
        assert_eq!(protected, expected);
        for id in &chain {
            assert!(sessions.join(format!("{id}.jsonl")).exists());
            assert!(sessions.join(format!("{id}.blobs")).is_dir());
        }
        drop(open);
    }

    #[test]
    fn gc_prunes_the_session_once_its_log_is_closed() {
        let (dir, sessions, _shadow) = store_dirs();
        let log = SessionLog::create(&sessions, "m", None, Masker::empty(), 0).unwrap();
        let id = log.session_id.clone();
        assert_eq!(gc(dir.path(), &prune_all(), false).in_use, [id.as_str()]);
        drop(log);
        let report = gc(dir.path(), &prune_all(), false);
        assert!(report.in_use.is_empty());
        assert_eq!(pruned_ids(&report), [id.as_str()]);
        assert!(!sessions.join(format!("{id}.jsonl")).exists());
    }

    #[cfg(unix)]
    #[test]
    fn gc_removes_the_log_last_and_reports_a_partial_failure_once() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, sessions, shadow) = store_dirs();
        let id = make_session(&sessions, &shadow);
        let stuck = sessions.join(format!("{id}.blobs/stuck"));
        std::fs::create_dir_all(&stuck).unwrap();
        std::fs::write(stuck.join("f.txt"), "x").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o555)).unwrap();

        let report = gc(dir.path(), &prune_all(), false);
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            sessions.join(format!("{id}.jsonl")).exists(),
            "the log goes last"
        );
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert_eq!(report.failed[0].0, id);
        assert!(pruned_ids(&report).is_empty(), "{:?}", pruned_ids(&report));
        assert_eq!(report.bytes_freed(), 0);
    }

    #[test]
    fn gc_removes_blob_and_job_folders_that_have_no_log() {
        let (_dir, sessions, shadow) = store_dirs();
        let kept = make_session(&sessions, &shadow);
        let lost = "01LEFTBEHIND";
        std::fs::create_dir_all(sessions.join(format!("{lost}.blobs"))).unwrap();
        std::fs::write(sessions.join(format!("{lost}.blobs/t1.txt")), "blob").unwrap();
        std::fs::create_dir_all(sessions.join(format!("{lost}.jobs/j1"))).unwrap();

        let dry = sweep_orphan_folders(&sessions, true);
        assert_eq!(dry.len(), 2);
        assert!(sessions.join(format!("{lost}.blobs")).exists());

        let removed = sweep_orphan_folders(&sessions, false);
        assert_eq!(removed.len(), 2, "{removed:?}");
        assert!(!sessions.join(format!("{lost}.blobs")).exists());
        assert!(!sessions.join(format!("{lost}.jobs")).exists());
        assert!(sessions.join(format!("{kept}.blobs")).is_dir());
        assert!(sessions.join(format!("{kept}.jobs")).is_dir());
        assert!(sessions.join(format!("{kept}.jsonl")).exists());
    }

    #[test]
    fn gc_removes_a_left_behind_ephemeral_folder_but_not_a_live_one() {
        let tmp = tempfile::tempdir().unwrap();
        let live_dir = tmp.path().join("hotl-ephemeral-live");
        let live =
            SessionLog::create(&live_dir.join("sessions"), "m", None, Masker::empty(), 0).unwrap();
        let left_dir = tmp.path().join("hotl-ephemeral-left");
        drop(
            SessionLog::create(&left_dir.join("sessions"), "m", None, Masker::empty(), 0).unwrap(),
        );
        let other = tmp.path().join("not-hotl");
        std::fs::create_dir_all(&other).unwrap();

        let removed =
            sweep_ephemeral_folders_older_than(tmp.path(), false, std::time::Duration::ZERO);
        assert_eq!(removed, std::slice::from_ref(&left_dir));
        assert!(!left_dir.exists());
        assert!(live.path().exists());
        assert!(other.exists());
        drop(live);
    }

    #[test]
    fn gc_leaves_an_ephemeral_folder_that_was_just_made() {
        let tmp = tempfile::tempdir().unwrap();
        let just_made = tmp.path().join("hotl-ephemeral-new");
        drop(
            SessionLog::create(&just_made.join("sessions"), "m", None, Masker::empty(), 0).unwrap(),
        );
        assert!(sweep_ephemeral_folders(tmp.path(), false).is_empty());
        assert!(just_made.exists());
    }

    #[test]
    fn store_size_counts_every_session() {
        let (dir, sessions, shadow) = store_dirs();
        make_session(&sessions, &shadow);
        make_session(&sessions, &shadow);
        let (count, bytes) = store_size(dir.path());
        assert_eq!(count, 2);
        assert!(bytes > 0);
    }

    #[test]
    fn dry_run_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        std::fs::create_dir_all(data.join("sessions")).unwrap();
        std::fs::create_dir_all(data.join("shadow")).unwrap();
        let id = make_session(&data.join("sessions"), &data.join("shadow"));
        let policy = RetentionPolicy {
            max_sessions: Some(0),
            max_age: None,
        };
        let report = gc(data, &policy, true);
        assert_eq!(report.pruned.len(), 1);
        assert!(report.dry_run);
        assert!(
            data.join(format!("sessions/{id}.jsonl")).exists(),
            "dry-run kept the file"
        );
    }

    #[test]
    fn noop_policy_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        std::fs::create_dir_all(data.join("sessions")).unwrap();
        std::fs::create_dir_all(data.join("shadow")).unwrap();
        make_session(&data.join("sessions"), &data.join("shadow"));
        assert!(RetentionPolicy::default().is_noop());
        let report = gc(data, &RetentionPolicy::default(), false);
        assert!(report.pruned.is_empty());
    }

    fn exists(sessions: &Path, id: &str) -> bool {
        sessions.join(format!("{id}.jsonl")).exists()
    }

    #[test]
    fn delete_session_refuses_a_session_others_were_resumed_from() {
        let (dir, sessions, shadow) = store_dirs();
        let chain = make_chain(&sessions, &shadow, 3);
        let err = delete_session(dir.path(), &chain[0], false, false).unwrap_err();
        assert_eq!(
            err,
            DeleteError::HasDescendants(vec![chain[1].clone(), chain[2].clone()])
        );
        assert!(err.to_string().contains(&chain[2]), "{err}");
        for id in &chain {
            assert!(exists(&sessions, id));
            assert!(sessions.join(format!("{id}.blobs")).is_dir());
        }
        assert_eq!(
            delete_session(dir.path(), "01NOSUCHSESSION", false, false),
            Err(DeleteError::NotFound)
        );
    }

    #[test]
    fn delete_session_with_descendants_removes_the_whole_chain_downward_only() {
        let (dir, sessions, shadow) = store_dirs();
        let chain = make_chain(&sessions, &shadow, 4);
        let other = make_chain(&sessions, &shadow, 1);
        let deleted = delete_session(dir.path(), &chain[1], true, false).unwrap();
        assert_eq!(deleted.sessions, chain[1..].to_vec());
        assert!(exists(&sessions, &chain[0]));
        assert!(sessions.join(format!("{}.blobs", chain[0])).is_dir());
        assert!(shadow.join(format!("{}.git", chain[0])).is_dir());
        assert!(exists(&sessions, &other[0]));
        for id in &chain[1..] {
            assert!(!exists(&sessions, id));
            assert!(!sessions.join(format!("{id}.blobs")).exists());
            assert!(!shadow.join(format!("{id}.git")).exists());
        }
        let logs: Vec<&PathBuf> = deleted
            .paths
            .iter()
            .map(|(p, _)| p)
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        assert_eq!(logs.len(), 3);
        let first_log = deleted
            .paths
            .iter()
            .position(|(p, _)| p == logs[0])
            .unwrap();
        assert_eq!(first_log, deleted.paths.len() - 3, "logs go last");
        assert_eq!(logs[2], &sessions.join(format!("{}.jsonl", chain[1])));
        assert!(deleted.bytes() > 0);
    }

    #[test]
    fn delete_session_refuses_an_open_session() {
        let (dir, sessions, shadow) = store_dirs();
        let chain = make_chain(&sessions, &shadow, 1);
        let open = SessionLog::create(
            &sessions,
            "m",
            Some(ParentRef::unpinned(chain[0].clone())),
            Masker::empty(),
            0,
        )
        .unwrap();
        assert_eq!(
            delete_session(dir.path(), &open.session_id, false, false),
            Err(DeleteError::InUse)
        );
        assert_eq!(
            delete_session(dir.path(), &chain[0], true, false),
            Err(DeleteError::InUse)
        );
        assert!(exists(&sessions, &open.session_id));
        assert!(exists(&sessions, &chain[0]));
        drop(open);
    }

    #[test]
    fn delete_session_dry_run_deletes_nothing() {
        let (dir, sessions, shadow) = store_dirs();
        let chain = make_chain(&sessions, &shadow, 2);
        let planned = delete_session(dir.path(), &chain[0], true, true).unwrap();
        assert_eq!(planned.sessions, chain);
        assert!(planned.bytes() > 0);
        for (path, _) in &planned.paths {
            assert!(
                std::fs::symlink_metadata(path).is_ok(),
                "{}",
                path.display()
            );
        }
        let done = delete_session(dir.path(), &chain[0], true, false).unwrap();
        assert_eq!(done, planned);
    }
}
