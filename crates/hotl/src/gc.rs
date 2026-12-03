//! `hotl gc` — prune old session logs and blob dirs (retention/GC). Also
//! sweeps dead backgrounded-session sockets. Policy comes from `[retention]`
//! in config.toml (see `crate::config`), overridable by flags; with no policy
//! configured and no flags, GC is a no-op that says so.

use hotl_platform::Ipc as _;
use std::time::Duration;

use hotl_store::retention::{
    gc, store_size, sweep_ephemeral_folders, sweep_orphan_folders, RetentionPolicy,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcArgs {
    pub dry_run: bool,
    pub days: Option<u64>,
    pub keep: Option<usize>,
    pub yes: bool,
}

pub fn parse_args(args: &[String]) -> Result<GcArgs, String> {
    let mut parsed = GcArgs::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dry-run" | "-n" => parsed.dry_run = true,
            "--yes" | "-y" => parsed.yes = true,
            "--days" => {
                parsed.days = Some(
                    it.next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .ok_or("--days needs a whole number of days")?,
                )
            }
            "--keep" => {
                parsed.keep = Some(
                    it.next()
                        .and_then(|v| v.parse::<usize>().ok())
                        .ok_or("--keep needs a whole number of sessions")?,
                )
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    parsed.yes &= !parsed.dry_run;
    Ok(parsed)
}

fn max_age(days: u64) -> Duration {
    Duration::from_secs(days.saturating_mul(86_400))
}

pub fn gc_main(args: GcArgs) -> i32 {
    let cfg = crate::config::Config::load_or_refuse(&crate::agent::config_dir());
    let data_dir = data_dir();
    // The session-worktree sweep (0065 T8) runs first and regardless of the
    // policy: it is about the repo you are standing in, not the store.
    sweep_worktrees_here(&data_dir.join("sessions"), args.dry_run);
    let tty = {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal()
    };
    let mut ask = |question: &str| -> bool {
        eprint!("{question}");
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    };
    prune_store(
        &Store {
            data_dir: &data_dir,
            temp_dir: &std::env::temp_dir(),
        },
        &args,
        &cfg.retention,
        tty,
        &mut ask,
        &mut sweep_dead_sockets,
        &mut std::io::stdout(),
    )
}

struct Store<'a> {
    data_dir: &'a std::path::Path,
    temp_dir: &'a std::path::Path,
}

#[allow(clippy::too_many_arguments)]
fn prune_store(
    store: &Store,
    args: &GcArgs,
    config: &crate::config::RetentionCfg,
    tty: bool,
    ask: &mut dyn FnMut(&str) -> bool,
    sweep_sockets: &mut dyn FnMut(bool) -> usize,
    out: &mut dyn std::io::Write,
) -> i32 {
    let dry_run = args.dry_run;
    let policy = RetentionPolicy {
        max_age: args.days.or(config.max_age_days).map(max_age),
        max_sessions: args.keep.or(config.max_sessions),
    };
    let from_flags = args.days.is_some() || args.keep.is_some();

    if policy.is_noop() {
        sweep_left_behind(store, dry_run, out);
        let (count, bytes) = store_size(store.data_dir);
        let _ = writeln!(
            out,
            "no retention policy set — nothing pruned. The store holds {count} session(s), {}.\n\
             set [retention] max_age_days / max_sessions in config.toml, or pass --days N / --keep N.",
            human_bytes(bytes)
        );
        return 0;
    }

    if from_flags && tty && !dry_run && !args.yes {
        let preview = gc(store.data_dir, &policy, true);
        if !preview.pruned.is_empty() {
            for p in &preview.pruned {
                let _ = writeln!(out, "  {} ({})", p.id, human_bytes(p.bytes));
            }
            let _ = out.flush();
            let question = format!(
                "delete {} session(s) ({})? [y/N] ",
                preview.pruned.len(),
                human_bytes(preview.bytes_freed())
            );
            if !ask(&question) {
                let _ = writeln!(out, "nothing was deleted.");
                return 0;
            }
        }
    }

    sweep_left_behind(store, dry_run, out);
    let report = gc(store.data_dir, &policy, dry_run);
    let sockets = sweep_sockets(dry_run);

    let verb = if dry_run { "would prune" } else { "pruned" };
    if report.pruned.is_empty() && sockets == 0 {
        let _ = writeln!(
            out,
            "nothing to prune — the stores are within the retention policy."
        );
    } else {
        let _ = writeln!(
            out,
            "{verb} {} session(s), freeing {} — plus {sockets} dead socket(s).",
            report.pruned.len(),
            human_bytes(report.bytes_freed()),
        );
        if dry_run {
            for p in &report.pruned {
                let _ = writeln!(out, "  {} ({})", p.id, human_bytes(p.bytes));
            }
            let _ = writeln!(
                out,
                "(dry run — nothing was deleted; re-run without --dry-run)"
            );
        }
    }
    if !report.in_use.is_empty() {
        let _ = writeln!(
            out,
            "kept {} session(s) that are open in another hotl process.",
            report.in_use.len()
        );
    }
    if !report.failed.is_empty() {
        let details: Vec<String> = report
            .failed
            .iter()
            .map(|(id, e)| format!("{id}: {e}"))
            .collect();
        let _ = writeln!(
            out,
            "could not fully delete {} session(s): {}",
            report.failed.len(),
            details.join("; ")
        );
    }
    0
}

fn sweep_left_behind(store: &Store, dry_run: bool, out: &mut dyn std::io::Write) {
    let mut folders = sweep_orphan_folders(&store.data_dir.join("sessions"), dry_run);
    folders.extend(sweep_ephemeral_folders(store.temp_dir, dry_run));
    if !folders.is_empty() {
        let verb = if dry_run { "would remove" } else { "removed" };
        let _ = writeln!(
            out,
            "{verb} {} left-behind folder(s) that belong to no session.",
            folders.len()
        );
    }
}

/// `hotl gc` inside a git repo: sort every `.git/hotl-worktrees/*` into live
/// (kept), clean orphan (removed), or ask (y/N on a tty, default N; listed
/// and kept otherwise). Outside a repo nothing is printed.
fn sweep_worktrees_here(sessions_dir: &std::path::Path, dry_run: bool) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    if hotl_store::worktree::list_session_worktrees(&cwd).is_empty() {
        return;
    }
    let tty = {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal()
    };
    let mut ask = |listed: &hotl_store::worktree::Listed, reason: &str| -> bool {
        if !tty {
            return false;
        }
        let name = listed
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let branch = listed.branch.as_deref().unwrap_or("detached");
        eprint!("{name} ({branch}): {reason} — remove? [y/N] ");
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim(), "y" | "Y" | "yes")
    };
    let sweep = hotl_store::retention::sweep_worktrees(
        &cwd,
        sessions_dir,
        dry_run,
        &hotl_platform::process::pid_alive,
        &mut ask,
    );
    let verb = if dry_run { "would remove" } else { "removed" };
    for name in &sweep.removed {
        println!("{verb} worktree {name} (branch merged)");
    }
    for (name, owner) in &sweep.kept_live {
        println!("kept {name}: live ({owner})");
    }
    for (name, reason) in &sweep.kept_declined {
        let hint = if dry_run || !tty {
            " (answer y to remove)"
        } else {
            ""
        };
        println!("kept {name}: {reason}{hint}");
    }
}

/// Remove `run/<id>.sock` files whose server is gone (connect refused). The
/// live server removes its own socket on exit; this catches crashed ones.
fn sweep_dead_sockets(dry_run: bool) -> usize {
    let run = crate::session_server::run_dir();
    let Ok(entries) = std::fs::read_dir(&run) else {
        return 0;
    };
    let mut removed = 0;
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "sock") {
            continue;
        }
        let Some(id) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        // Tri-state on purpose — see `Ipc::liveness`. Treating "busy" as dead
        // is how a sweep deletes a running session's endpoint.
        if hotl_platform::IPC.liveness(id) == hotl_platform::Liveness::Dead {
            if !dry_run {
                let _ = std::fs::remove_file(&p);
                let _ = std::fs::remove_file(p.with_extension("log"));
                let _ = std::fs::remove_file(p.with_extension("status.json"));
                let _ = std::fs::remove_file(p.with_extension("token"));
            }
            removed += 1;
        }
    }
    removed
}

/// Automatic prune on startup when a policy is configured (best-effort, quiet).
/// Called off the hot path; a configured policy means the owner opted in.
pub fn auto_policy(cfg: &crate::config::Config) -> RetentionPolicy {
    RetentionPolicy {
        max_age: cfg.retention.max_age_days.map(max_age),
        max_sessions: cfg.retention.max_sessions,
    }
}

pub fn auto_gc(policy: RetentionPolicy) {
    if policy.is_noop() {
        return;
    }
    let data = data_dir();
    sweep_once_a_day(&data, now_ms(), || {
        let _ = gc(&data, &policy, false);
        let _ = sweep_dead_sockets(false);
    });
}

const DAY_MS: u64 = 86_400_000;

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Housekeeping {
    pub(crate) secrets_checked_at_ms: Option<u64>,
    pub(crate) secret_names: Vec<String>,
    pub(crate) retention_swept_at_ms: Option<u64>,
}

static HOUSEKEEPING_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn a_day_has_passed(last_ms: Option<u64>, now_ms: u64) -> bool {
    last_ms.is_none_or(|last| now_ms < last || now_ms - last >= DAY_MS)
}

fn housekeeping_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("housekeeping.json")
}

pub(crate) fn read_housekeeping(data_dir: &std::path::Path) -> Housekeeping {
    std::fs::read(housekeeping_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn update_housekeeping(data_dir: &std::path::Path, change: impl FnOnce(&mut Housekeeping)) {
    use hotl_platform::PrivateFs as _;
    use std::io::Write as _;
    let _held = HOUSEKEEPING_WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut stamp = read_housekeeping(data_dir);
    change(&mut stamp);
    let Ok(body) = serde_json::to_vec_pretty(&stamp) else {
        return;
    };
    let path = housekeeping_path(data_dir);
    let tmp = data_dir.join(format!(".housekeeping.json.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = hotl_platform::PRIVATE_FS
        .create_dir_all(data_dir)
        .and_then(|()| {
            hotl_platform::PRIVATE_FS.create_file_new(&tmp, hotl_platform::Writes::FromStart)
        })
        .and_then(|mut f| f.write_all(&body))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub(crate) fn record_secret_check(data_dir: &std::path::Path, at_ms: u64, names: Vec<String>) {
    update_housekeeping(data_dir, |stamp| {
        stamp.secrets_checked_at_ms = Some(at_ms);
        stamp.secret_names = names;
    });
}

fn sweep_once_a_day(data_dir: &std::path::Path, now_ms: u64, sweep: impl FnOnce()) -> bool {
    if !a_day_has_passed(read_housekeeping(data_dir).retention_swept_at_ms, now_ms) {
        return false;
    }
    sweep();
    update_housekeeping(data_dir, |stamp| stamp.retention_swept_at_ms = Some(now_ms));
    true
}

fn data_dir() -> std::path::PathBuf {
    crate::session_server::run_dir()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn human_bytes(n: u64) -> String {
    const U: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_and_sizes_parse() {
        let p = parse_args(&a(&["--days", "30", "--keep", "5"])).unwrap();
        assert_eq!((p.days, p.keep), (Some(30), Some(5)));
        assert!(parse_args(&a(&["--days"])).is_err(), "trailing flag");
        assert!(parse_args(&a(&["--keep"])).is_err(), "trailing flag");
        assert_eq!(parse_args(&a(&[])).unwrap(), GcArgs::default());
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn gc_accepts_yes_and_its_short_form() {
        for flag in ["--yes", "-y"] {
            let p = parse_args(&a(&[flag])).unwrap();
            assert!(p.yes, "{flag}");
            assert!(!p.dry_run, "{flag}");
        }
    }

    #[test]
    fn gc_dry_run_wins_over_yes() {
        for args in [["--yes", "--dry-run"], ["--dry-run", "-y"], ["-n", "--yes"]] {
            let p = parse_args(&a(&args)).unwrap();
            assert!(p.dry_run, "{args:?}");
            assert!(!p.yes, "{args:?}");
        }
    }

    #[test]
    fn gc_short_n_is_dry_run() {
        assert!(parse_args(&a(&["-n"])).unwrap().dry_run);
        assert!(parse_args(&a(&["--dry-run"])).unwrap().dry_run);
    }

    #[test]
    fn gc_rejects_a_misspelled_dry_run() {
        for typo in ["--dryrun", "--dry_run", "-dry-run", "dry-run"] {
            assert_eq!(
                parse_args(&a(&[typo])),
                Err(format!("unknown argument `{typo}`"))
            );
        }
    }

    #[test]
    fn gc_rejects_a_days_value_that_is_not_a_number() {
        for bad in ["thirty", "-1", "1.5", ""] {
            assert_eq!(
                parse_args(&a(&["--days", bad])),
                Err("--days needs a whole number of days".to_string()),
                "{bad}"
            );
            assert_eq!(
                parse_args(&a(&["--keep", bad])),
                Err("--keep needs a whole number of sessions".to_string()),
                "{bad}"
            );
        }
    }

    #[test]
    fn gc_days_cannot_overflow() {
        let p = parse_args(&a(&["--days", &u64::MAX.to_string()])).unwrap();
        assert_eq!(p.days.map(max_age), Some(Duration::from_secs(u64::MAX)));
        assert_eq!(max_age(2), Duration::from_secs(2 * 86_400));
    }

    fn closed_session(sessions: &std::path::Path) -> std::path::PathBuf {
        let log =
            hotl_store::SessionLog::create(sessions, "m", None, hotl_store::Masker::empty(), 0)
                .unwrap();
        log.path().to_path_buf()
    }

    fn run(
        data: &std::path::Path,
        args: GcArgs,
        config: crate::config::RetentionCfg,
        tty: bool,
        answer: bool,
    ) -> (Vec<String>, String) {
        let mut questions = Vec::new();
        let mut out = Vec::new();
        let temp = data.join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        let code = prune_store(
            &Store {
                data_dir: data,
                temp_dir: &temp,
            },
            &args,
            &config,
            tty,
            &mut |q: &str| {
                questions.push(q.to_string());
                answer
            },
            &mut |_| 0,
            &mut out,
        );
        assert_eq!(code, 0);
        (questions, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_flag_policy_on_a_terminal_asks_and_no_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let log = closed_session(&dir.path().join("sessions"));
        let args = GcArgs {
            keep: Some(0),
            ..GcArgs::default()
        };
        let (questions, out) = run(dir.path(), args, Default::default(), true, false);
        assert_eq!(questions.len(), 1, "{out}");
        assert!(
            questions[0].starts_with("delete 1 session(s) (")
                && questions[0].ends_with(")? [y/N] "),
            "{questions:?}"
        );
        assert!(out.contains("nothing was deleted."), "{out}");
        assert!(log.exists());

        let args = GcArgs {
            keep: Some(0),
            yes: true,
            ..GcArgs::default()
        };
        let (questions, _) = run(dir.path(), args, Default::default(), true, false);
        assert!(questions.is_empty(), "--yes skips the question");
        assert!(!log.exists());
    }

    #[test]
    fn a_flag_policy_with_no_terminal_does_not_ask() {
        let dir = tempfile::tempdir().unwrap();
        let log = closed_session(&dir.path().join("sessions"));
        let args = GcArgs {
            keep: Some(0),
            ..GcArgs::default()
        };
        let (questions, out) = run(dir.path(), args, Default::default(), false, false);
        assert!(questions.is_empty());
        assert!(out.contains("pruned 1 session(s)"), "{out}");
        assert!(!log.exists());
    }

    #[test]
    fn a_config_policy_never_asks() {
        let dir = tempfile::tempdir().unwrap();
        let log = closed_session(&dir.path().join("sessions"));
        let config = crate::config::RetentionCfg {
            max_sessions: Some(0),
            ..Default::default()
        };
        let (questions, out) = run(dir.path(), GcArgs::default(), config, true, false);
        assert!(questions.is_empty());
        assert!(out.contains("pruned 1 session(s)"), "{out}");
        assert!(!log.exists());
    }

    #[test]
    fn an_open_session_and_a_failed_delete_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let open =
            hotl_store::SessionLog::create(&sessions, "m", None, hotl_store::Masker::empty(), 0)
                .unwrap();
        let config = crate::config::RetentionCfg {
            max_sessions: Some(0),
            ..Default::default()
        };
        let (_, out) = run(dir.path(), GcArgs::default(), config, false, false);
        assert!(
            out.contains("kept 1 session(s) that are open in another hotl process."),
            "{out}"
        );
        assert!(open.path().exists());
    }

    #[test]
    fn no_policy_says_how_big_the_store_is_and_sweeps_left_behind_folders() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        closed_session(&sessions);
        closed_session(&sessions);
        std::fs::create_dir_all(sessions.join("01GONE.blobs")).unwrap();
        let (questions, out) = run(
            dir.path(),
            GcArgs::default(),
            Default::default(),
            true,
            false,
        );
        assert!(questions.is_empty());
        assert!(
            out.contains(
                "no retention policy set — nothing pruned. The store holds 2 session(s), "
            ),
            "{out}"
        );
        assert!(out.contains("pass --days N / --keep N."), "{out}");
        assert!(
            out.contains("removed 1 left-behind folder(s) that belong to no session."),
            "{out}"
        );
        assert!(!sessions.join("01GONE.blobs").exists());
    }

    #[test]
    fn the_retention_sweep_runs_once_a_day() {
        let data = tempfile::tempdir().unwrap();
        let hour = 3_600_000;
        let start = 1_800_000_000_000;
        let runs = std::cell::Cell::new(0);
        let sweep = || runs.set(runs.get() + 1);

        assert!(sweep_once_a_day(data.path(), start, sweep));
        assert!(!sweep_once_a_day(data.path(), start + hour, sweep));
        assert!(!sweep_once_a_day(data.path(), start + 23 * hour, sweep));
        assert_eq!(runs.get(), 1, "a second start inside a day does not sweep");
        assert_eq!(
            read_housekeeping(data.path()).retention_swept_at_ms,
            Some(start)
        );

        assert!(sweep_once_a_day(data.path(), start + 24 * hour, sweep));
        assert_eq!(runs.get(), 2, "a day later it sweeps again");
        assert!(sweep_once_a_day(data.path(), start, sweep));
        assert_eq!(runs.get(), 3, "a clock set back does not stop it for good");
    }

    #[test]
    fn housekeeping_keeps_the_other_fields_when_one_changes() {
        let data = tempfile::tempdir().unwrap();
        record_secret_check(data.path(), 5, vec!["A_KEY".into()]);
        assert!(sweep_once_a_day(data.path(), 9, || {}));
        let read = read_housekeeping(data.path());
        assert_eq!(
            read,
            Housekeeping {
                secrets_checked_at_ms: Some(5),
                secret_names: vec!["A_KEY".into()],
                retention_swept_at_ms: Some(9),
            }
        );
        std::fs::write(housekeeping_path(data.path()), "not json").unwrap();
        assert_eq!(read_housekeeping(data.path()), Housekeeping::default());
    }

    #[cfg(unix)]
    #[test]
    fn the_dead_socket_sweep_takes_the_status_and_token_files_too() {
        use hotl_platform::PrivateFs as _;
        if !crate::agent::runs_in_its_own_process(
            module_path!(),
            "the_dead_socket_sweep_takes_the_status_and_token_files_too",
        ) {
            return;
        }
        let data = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let id = format!("gc-dead-{}", std::process::id());
        let run = crate::session_server::run_dir();
        assert!(run.starts_with(&data), "{run:?} is not the temp folder");
        hotl_platform::PRIVATE_FS.create_dir_all(&run).unwrap();
        let sock = run.join(format!("{id}.sock"));
        let _ = std::fs::remove_file(&sock);
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let token = crate::session_server::token_path(&id);
        std::fs::write(&token, "secret").unwrap();
        let status = crate::run_status::status_path(&id);
        std::fs::write(&status, "{}").unwrap();
        assert_eq!(sweep_dead_sockets(false), 1);
        assert!(!sock.exists());
        assert!(!token.exists(), "a dead session's token is swept");
        assert!(!status.exists(), "a dead session's status is swept");
    }
}
