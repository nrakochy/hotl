//! `hotl gc` — prune old session logs and blob dirs (retention/GC). Also
//! sweeps dead backgrounded-session sockets. Policy comes from `[retention]`
//! in config.toml (see `crate::config`), overridable by flags; with no policy
//! configured and no flags, GC is a no-op that says so.

use hotl_platform::Ipc as _;
use std::time::Duration;

use hotl_store::retention::{gc, RetentionPolicy};

/// `hotl gc [--dry-run] [--days N] [--keep N]`.
pub fn gc_main(args: &[String]) -> i32 {
    let dry_run = args.iter().any(|a| a == "--dry-run" || a == "-n");
    let flag_days = flag_value(args, "--days").and_then(|v| v.parse::<u64>().ok());
    let flag_keep = flag_value(args, "--keep").and_then(|v| v.parse::<usize>().ok());

    let cfg = crate::config::Config::load_or_refuse(&crate::agent::config_dir());
    let policy = RetentionPolicy {
        max_age: flag_days
            .or(cfg.retention.max_age_days)
            .map(|d| Duration::from_secs(d * 86_400)),
        max_sessions: flag_keep.or(cfg.retention.max_sessions),
    };

    // The session-worktree sweep (0065 T8) runs first and regardless of the
    // policy: it is about the repo you are standing in, not the store.
    let data_dir = data_dir();
    sweep_worktrees_here(&data_dir.join("sessions"), dry_run);

    if policy.is_noop() {
        println!(
            "no retention policy set — nothing pruned.\n\
             set [retention] max_age_days / max_sessions in config.toml, or pass --days N / --keep N."
        );
        return 0;
    }

    let report = gc(&data_dir, &policy, dry_run);
    let sockets = sweep_dead_sockets(dry_run);

    let verb = if dry_run { "would prune" } else { "pruned" };
    if report.pruned.is_empty() && sockets == 0 {
        println!("nothing to prune — the stores are within the retention policy.");
    } else {
        println!(
            "{verb} {} session(s), freeing {} — plus {sockets} dead socket(s).",
            report.pruned.len(),
            human_bytes(report.bytes_freed()),
        );
        if dry_run {
            for p in &report.pruned {
                println!("  {} ({})", p.id, human_bytes(p.bytes));
            }
            println!("(dry run — nothing was deleted; re-run without --dry-run)");
        }
    }
    0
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
    for (name, sid) in &sweep.kept_live {
        println!("kept {name}: live (session {sid})");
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
pub fn auto_gc(config_dir: &std::path::Path) {
    let Ok(cfg) = crate::config::Config::load(config_dir) else {
        return;
    };
    let policy = RetentionPolicy {
        max_age: cfg
            .retention
            .max_age_days
            .map(|d| Duration::from_secs(d * 86_400)),
        max_sessions: cfg.retention.max_sessions,
    };
    if policy.is_noop() {
        return;
    }
    let _ = gc(&data_dir(), &policy, false);
    let _ = sweep_dead_sockets(false);
}

fn data_dir() -> std::path::PathBuf {
    crate::session_server::run_dir()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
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

    #[test]
    fn flags_and_sizes_parse() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(flag_value(&a(&["--days", "30"]), "--days"), Some("30"));
        assert_eq!(flag_value(&a(&["--days"]), "--days"), None, "trailing flag");
        assert_eq!(flag_value(&a(&["--keep", "5"]), "--days"), None);
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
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
