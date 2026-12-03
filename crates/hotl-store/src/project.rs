//! Project identity — the key a plan artifact is filed under (0056 T2).
//!
//! The origin remote, when there is one: two worktrees of the same repo, a
//! clone on another machine, and a `cd` into a subdirectory all name the same
//! project, which is the whole point of filing a plan by project rather than
//! by path. Without a remote (or without git) the canonical cwd is the
//! fallback, and two unrelated checkouts stay unrelated.

use std::path::Path;

/// The git read's deadline. A wedged repo (cold NFS, giant index) must not
/// hold session start hostage; expiry falls back to the cwd, which is a
/// correct-if-narrower answer, never a wrong one.
const GIT_CAP: std::time::Duration = std::time::Duration::from_millis(1500);

/// Stable hex id for the project rooted at `cwd`.
pub fn id(cwd: &Path) -> String {
    ids(cwd).current
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ids {
    pub current: String,
    pub previous: Option<String>,
}

pub fn ids(cwd: &Path) -> Ids {
    match origin_url(cwd) {
        Some(url) => {
            let key = origin_key(&url);
            Ids {
                current: hex_id(&key),
                previous: (key != url).then(|| hex_id(&url)),
            }
        }
        None => {
            let path = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
            Ids {
                current: hex_id(&path.to_string_lossy()),
                previous: None,
            }
        }
    }
}

fn hex_id(key: &str) -> String {
    format!("{:016x}", fnv1a64(key.as_bytes()))
}

fn origin_key(url: &str) -> String {
    let with_scheme = url.split_once("://").filter(|(scheme, _)| {
        !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let (authority, path) = match with_scheme {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("file") => return url.to_string(),
        Some((_, rest)) => rest.split_once('/').unwrap_or((rest, "")),
        None => match url.split_once(':') {
            Some((host, path)) if host.len() > 1 && !host.contains('/') && !host.contains('\\') => {
                (host, path)
            }
            _ => return url.to_string(),
        },
    };
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.rsplit_once(':') {
        Some((h, port)) if with_scheme.is_some() && port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    };
    if host.is_empty() {
        return url.to_string();
    }
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/');
    format!("{}/{path}", host.to_ascii_lowercase())
}

/// `git remote get-url origin`, trimmed. `None` on any failure — not a repo,
/// no origin, git missing, or the cap expiring.
#[allow(clippy::disallowed_methods)]
fn origin_url(cwd: &Path) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut cmd = std::process::Command::new("git");
    cmd.args(["--no-optional-locks", "remote", "get-url", "origin"])
        .current_dir(cwd)
        // An inherited GIT_DIR would name some other repo entirely — the
        // same trap `agent::run_capped` guards, and it has corrupted one.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    // The output is read on a thread, never by polling a piped child: a
    // `try_wait` loop deadlocks once the child outgrows the pipe buffer. On
    // timeout the child is disowned, not killed.
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });
    match rx.recv_timeout(GIT_CAP) {
        Ok(Ok(o)) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            (!s.is_empty()).then_some(s)
        }
        _ => None,
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::disallowed_methods)]
    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join(".no-global-config"))
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?} failed");
    }

    #[test]
    fn project_id_is_stable_for_remote_and_falls_back_to_cwd() {
        // No git at all: the id is the canonical cwd's, and it is stable.
        let plain = tempfile::tempdir().expect("tempdir");
        let a = id(plain.path());
        assert_eq!(a, id(plain.path()));
        assert_eq!(a.len(), 16, "fnv1a64 hex: {a}");

        // Two different directories are two different projects.
        let other = tempfile::tempdir().expect("tempdir");
        assert_ne!(a, id(other.path()));

        // Two checkouts sharing an origin are ONE project — the property the
        // cwd fallback cannot express, and the reason this reads git at all.
        let one = tempfile::tempdir().expect("tempdir");
        let two = tempfile::tempdir().expect("tempdir");
        for d in [one.path(), two.path()] {
            git(d, &["init", "-q"]);
            git(
                d,
                &["remote", "add", "origin", "https://example.invalid/x.git"],
            );
        }
        assert_eq!(id(one.path()), id(two.path()));
        assert_ne!(id(one.path()), a, "the remote id is not the cwd id");
    }

    #[test]
    fn ssh_and_https_urls_of_one_repository_share_an_id() {
        let urls = [
            "git@github.com:o/r.git",
            "https://github.com/o/r",
            "https://github.com/o/r/",
            "https://user@GitHub.com:443/o/r.git",
            "ssh://git@github.com:22/o/r.git",
            "github.com:o/r",
        ];
        for url in urls {
            assert_eq!(origin_key(url), "github.com/o/r", "{url}");
        }
        let a = tempfile::tempdir().expect("tempdir");
        let b = tempfile::tempdir().expect("tempdir");
        git(a.path(), &["init", "-q"]);
        git(
            a.path(),
            &["remote", "add", "origin", "git@host.invalid:o/r.git"],
        );
        git(b.path(), &["init", "-q"]);
        git(
            b.path(),
            &["remote", "add", "origin", "https://host.invalid/o/r"],
        );
        let (ia, ib) = (ids(a.path()), ids(b.path()));
        assert_eq!(ia.current, ib.current);
        assert_eq!(ia.current, id(a.path()));
        assert!(ia.previous.is_some());
        assert!(ib.previous.is_some());
        assert_ne!(ia.previous, ib.previous);
        assert_ne!(ia.previous.as_deref(), Some(ia.current.as_str()));
    }

    #[test]
    fn a_path_only_project_keeps_its_id() {
        let plain = tempfile::tempdir().expect("tempdir");
        let canon = dunce::canonicalize(plain.path()).expect("canonical");
        let before = format!("{:016x}", fnv1a64(canon.to_string_lossy().as_bytes()));
        let got = ids(plain.path());
        assert_eq!(got.current, before);
        assert_eq!(got.previous, None);
        for url in [
            "/srv/git/r.git",
            "./r",
            "file:///srv/git/r.git",
            r"C:\repos\r.git",
        ] {
            assert_eq!(origin_key(url), url, "{url}");
        }
        let local = tempfile::tempdir().expect("tempdir");
        git(local.path(), &["init", "-q"]);
        git(local.path(), &["remote", "add", "origin", "/srv/git/r.git"]);
        assert_eq!(ids(local.path()).previous, None);
    }
}
