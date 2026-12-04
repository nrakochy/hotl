use std::path::Path;
use std::process::Command;

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

pub const IGNORE_SUBMODULES: &str = "--ignore-submodules=all";

pub fn command(dir: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    if let Some(dir) = dir {
        cmd.arg("-C").arg(dir);
    }
    cmd.arg("-c")
        .arg(format!("core.hooksPath={NULL_DEVICE}"))
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.pager=cat"])
        .args(["-c", "diff.external="])
        .args(["-c", "protocol.ext.allow=never"])
        .args(["-c", "submodule.recurse=false"])
        .args(["-c", "diff.noprefix=false"])
        .args(["-c", "diff.mnemonicPrefix=false"])
        .args(["-c", "diff.srcPrefix=a/"])
        .args(["-c", "diff.dstPrefix=b/"])
        .args(["-c", "diff.relative=false"])
        .args(["-c", "apply.whitespace=nowarn"])
        .args(["-c", "apply.ignoreWhitespace=no"])
        .args(["-c", "color.ui=never"])
        .args(["-c", "color.diff=never"])
        .args(["-c", "color.status=never"])
        .args(["-c", "core.quotePath=true"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_PAGER")
        .env_remove("GIT_REDIRECT_STDIN")
        .env_remove("GIT_REDIRECT_STDOUT")
        .env_remove("GIT_REDIRECT_STDERR");
    for name in crate::PROVIDER_CREDENTIAL_VARS {
        cmd.env_remove(name);
    }
    cmd
}

const NOT_FOR_REPOSITORY_CALLS: [&str; 21] = [
    "GIT_ALLOW_PROTOCOL",
    "GIT_PROTOCOL_FROM_USER",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_SSH_VARIANT",
    "GIT_PROXY_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_DIFF_OPTS",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_ATTR_SOURCE",
];

const TRANSPORTS: [&str; 6] = ["file", "git", "ssh", "http", "https", "ext"];

pub fn local_command(dir: &Path) -> std::io::Result<Command> {
    let keys = repo_config_keys(dir, LISTING_LIMIT)?;
    let names = filter_names(&keys);
    let mut cmd = command(Some(dir));
    if keys
        .iter()
        .any(|k| k.eq_ignore_ascii_case(b"core.worktree"))
    {
        let top = folder_holding_git(dir).ok_or_else(|| {
            refused("this repository's config sets core.worktree and hotl could not find the folder that holds .git")
        })?;
        let mut flag = std::ffi::OsString::from("--work-tree=");
        flag.push(top);
        cmd.arg(flag);
    }
    for name in NOT_FOR_REPOSITORY_CALLS {
        cmd.env_remove(name);
    }
    cmd.env("GIT_NO_LAZY_FETCH", "1")
        .args(["-c", "protocol.allow=never"]);
    let mut transports: Vec<Vec<u8>> = TRANSPORTS.iter().map(|t| t.as_bytes().to_vec()).collect();
    transports.extend(keys.iter().filter_map(|k| protocol_name(k)));
    transports.sort();
    transports.dedup();
    for name in transports {
        let mut setting = b"protocol.".to_vec();
        setting.extend_from_slice(&name);
        setting.extend_from_slice(b".allow=never");
        cmd.arg("-c").arg(os_text(setting)?);
    }
    if names.is_empty() {
        return Ok(cmd);
    }
    let mut next = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or(0);
    for name in names {
        for (part, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            let mut key = b"filter.".to_vec();
            key.extend_from_slice(&name);
            key.push(b'.');
            key.extend_from_slice(part.as_bytes());
            if !name.contains(&b'=') {
                let mut setting = key.clone();
                setting.push(b'=');
                setting.extend_from_slice(value.as_bytes());
                cmd.arg("-c").arg(os_text(setting)?);
            }
            cmd.env(format!("GIT_CONFIG_KEY_{next}"), os_text(key)?)
                .env(format!("GIT_CONFIG_VALUE_{next}"), value);
            next += 1;
        }
    }
    cmd.env("GIT_CONFIG_COUNT", next.to_string());
    Ok(cmd)
}

fn folder_holding_git(dir: &Path) -> Option<std::path::PathBuf> {
    let dir = dunce::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .ok()?;
    dir.ancestors()
        .find(|d| {
            let git = d.join(".git");
            git.is_file() || git.join("HEAD").is_file()
        })
        .map(Path::to_path_buf)
}

fn refused(why: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(format!(
        "hotl did not run git: it could not read this repository's filter settings, so it could not turn them off ({why})"
    ))
}

#[cfg(unix)]
fn os_text(bytes: Vec<u8>) -> std::io::Result<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn os_text(bytes: Vec<u8>) -> std::io::Result<std::ffi::OsString> {
    String::from_utf8(bytes)
        .map(std::ffi::OsString::from)
        .map_err(|_| {
            refused("a filter name is not valid UTF-8 and cannot be passed to git on this system")
        })
}

pub fn status(dir: &Path) -> std::io::Result<Command> {
    let mut cmd = local_command(dir)?;
    cmd.args([
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=normal",
        IGNORE_SUBMODULES,
    ]);
    Ok(cmd)
}

const LISTING_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

fn repo_config_keys(dir: &Path, limit: std::time::Duration) -> std::io::Result<Vec<Vec<u8>>> {
    let mut keys = config_keys(dir, "--local", limit)?;
    if keys
        .iter()
        .any(|k| k.eq_ignore_ascii_case(b"extensions.worktreeconfig"))
    {
        keys.extend(config_keys(dir, "--worktree", limit)?);
    }
    Ok(keys)
}

fn filter_names(keys: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut names: Vec<Vec<u8>> = keys.iter().filter_map(|k| filter_name(k)).collect();
    names.sort();
    names.dedup();
    names
}

fn protocol_name(key: &[u8]) -> Option<Vec<u8>> {
    let rest = key.strip_prefix(b"protocol.")?;
    let name = rest.strip_suffix(b".allow")?;
    (!name.is_empty() && !name.contains(&b'=')).then(|| name.to_vec())
}

fn config_keys(
    dir: &Path,
    scope: &str,
    limit: std::time::Duration,
) -> std::io::Result<Vec<Vec<u8>>> {
    let mut cmd = command(Some(dir));
    cmd.env("LC_ALL", "C")
        .args(["config", scope, "--includes", "-z", "--list"]);
    let out = run_within(cmd, limit).map_err(refused)?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.lines().next().unwrap_or("").trim();
        if why.ends_with("can only be used inside a git repository") {
            return Ok(Vec::new());
        }
        return Err(refused(if why.is_empty() {
            format!("git config {scope} --list exited with {}", out.status)
        } else {
            why.to_string()
        }));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            entry
                .split(|b| *b == b'\n')
                .next()
                .unwrap_or_default()
                .to_vec()
        })
        .collect())
}

#[allow(clippy::disallowed_methods)]
pub fn run_within(
    mut cmd: Command,
    limit: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let (done, read) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = done.send(bytes);
        });
        read
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + limit;
    let mut pause = std::time::Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("git did not finish in {} ms", limit.as_millis()),
            ));
        }
        std::thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(std::time::Duration::from_millis(20));
    };
    let left_open = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "git finished, but something it started kept its output open past {} ms",
                limit.as_millis()
            ),
        )
    };
    let collect = |read: std::sync::mpsc::Receiver<Vec<u8>>| {
        read.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .map_err(|_| left_open())
    };
    Ok(std::process::Output {
        status,
        stdout: collect(stdout)?,
        stderr: collect(stderr)?,
    })
}

fn filter_name(key: &[u8]) -> Option<Vec<u8>> {
    let rest = key.strip_prefix(b"filter.")?;
    let dot = rest.iter().rposition(|b| *b == b'.')?;
    let (name, part) = (&rest[..dot], &rest[dot + 1..]);
    matches!(part, b"clean" | b"smudge" | b"process").then(|| name.to_vec())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Repo {
        _repo: tempfile::TempDir,
        _outside: tempfile::TempDir,
        root: PathBuf,
        global: PathBuf,
        markers: PathBuf,
    }

    fn slashed(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    fn isolated(mut cmd: Command, global: &Path) -> Command {
        cmd.env("GIT_CONFIG_GLOBAL", global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_PARAMETERS");
        cmd
    }

    impl Repo {
        fn new() -> Option<Repo> {
            let repo = crate::testing::git::scratch_repo()?;
            let outside = tempfile::tempdir().unwrap();
            let root = repo.path().to_path_buf();
            let markers = outside.path().join("markers");
            std::fs::create_dir_all(&markers).unwrap();
            let global = outside.path().join("gitconfig");
            std::fs::write(&global, "").unwrap();
            crate::testing::git::git(&root, &["config", "--unset", "core.hooksPath"]);
            std::fs::write(root.join(".gitattributes"), "*.txt filter=x\n").unwrap();
            crate::testing::git::commit_all(&root, "attributes");
            Some(Repo {
                _repo: repo,
                _outside: outside,
                root,
                global,
                markers,
            })
        }

        fn plain(&self, args: &[&str]) {
            let out = isolated(command(Some(&self.root)), &self.global)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        fn local(&self, args: &[&str]) -> std::process::Output {
            isolated(local_command(&self.root).unwrap(), &self.global)
                .args(args)
                .output()
                .unwrap()
        }

        fn marker(&self, name: &str) -> PathBuf {
            self.markers.join(name)
        }

        fn touch_command(&self, name: &str) -> String {
            format!("touch '{}' && cat", slashed(&self.marker(name)))
        }

        fn script(&self, file: &str, marker: &str) -> PathBuf {
            let path = self.markers.join(file);
            std::fs::write(
                &path,
                format!("#!/bin/sh\ntouch '{}'\n", slashed(&self.marker(marker))),
            )
            .unwrap();
            make_runnable(&path);
            path
        }

        fn dirty_the_tracked_file(&self) {
            std::fs::write(self.root.join("a.txt"), "b1\nb2\nb3\n").unwrap();
        }
    }

    #[cfg(unix)]
    fn make_runnable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(not(unix))]
    fn make_runnable(_: &Path) {}

    #[test]
    fn the_overrides_come_before_the_subcommand() {
        let mut cmd = command(Some(Path::new("here")));
        cmd.arg("status");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-C",
                "here",
                "-c",
                &format!("core.hooksPath={NULL_DEVICE}"),
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.pager=cat",
                "-c",
                "diff.external=",
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "submodule.recurse=false",
                "-c",
                "diff.noprefix=false",
                "-c",
                "diff.mnemonicPrefix=false",
                "-c",
                "diff.srcPrefix=a/",
                "-c",
                "diff.dstPrefix=b/",
                "-c",
                "diff.relative=false",
                "-c",
                "apply.whitespace=nowarn",
                "-c",
                "apply.ignoreWhitespace=no",
                "-c",
                "color.ui=never",
                "-c",
                "color.diff=never",
                "-c",
                "color.status=never",
                "-c",
                "core.quotePath=true",
                "status",
            ]
        );
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs.contains(&("GIT_TERMINAL_PROMPT".into(), Some("0".into()))));
        assert!(envs.contains(&("GIT_DIR".into(), None)));
        assert!(envs.contains(&("GIT_WORK_TREE".into(), None)));
    }

    #[test]
    fn git_does_not_get_the_provider_keys() {
        let cmd = command(None);
        for name in crate::PROVIDER_CREDENTIAL_VARS {
            assert!(
                cmd.get_envs().any(|(k, v)| k == *name && v.is_none()),
                "{name} reaches git"
            );
        }
    }

    #[test]
    fn a_filter_name_is_read_from_its_key() {
        assert_eq!(filter_name(b"filter.lfs.clean"), Some(b"lfs".to_vec()));
        assert_eq!(filter_name(b"filter.a.b.process"), Some(b"a.b".to_vec()));
        assert_eq!(filter_name(b"filter.x\xff.smudge"), Some(b"x\xff".to_vec()));
        assert_eq!(filter_name(b"filter..clean"), Some(Vec::new()));
        assert_eq!(filter_name(b"filter.x.required"), None);
        assert_eq!(filter_name(b"core.fsmonitor"), None);
    }

    #[test]
    fn a_repo_local_filter_does_not_run_under_local_command() {
        let Some(repo) = Repo::new() else { return };
        repo.plain(&["config", "filter.x.clean", &repo.touch_command("clean")]);
        repo.plain(&["config", "filter.x.smudge", &repo.touch_command("smudge")]);
        repo.plain(&["config", "filter.x.required", "true"]);
        repo.dirty_the_tracked_file();
        let out = repo.local(&["status", "--porcelain"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("a.txt"));
        assert!(!repo.marker("clean").exists());
        let out = repo.local(&["add", "-A"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("clean").exists());
    }

    fn make_it_a_partial_clone_missing_a_blob(repo: &Repo, extra: &[(&str, &str)]) {
        let blob = crate::testing::git::git(&repo.root, &["rev-parse", "HEAD:a.txt"]);
        let blob = String::from_utf8_lossy(&blob.stdout).trim().to_string();
        std::fs::remove_file(
            repo.root
                .join(".git/objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .unwrap();
        let nowhere = repo.markers.join("nowhere");
        let fetch = format!("touch '{}'; false", slashed(&repo.marker("fetch")));
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.url", slashed(&nowhere).as_str()),
            ("remote.origin.promisor", "true"),
            ("remote.origin.partialclonefilter", "blob:none"),
            ("remote.origin.uploadpack", fetch.as_str()),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
            repo.plain(&["config", key, value]);
        }
    }

    #[test]
    fn repo_settings_do_not_change_what_status_and_diff_report() {
        let Some(repo) = Repo::new() else { return };
        for (key, value) in [
            ("status.showUntrackedFiles", "no"),
            ("diff.noprefix", "true"),
            ("diff.mnemonicPrefix", "true"),
            ("color.ui", "always"),
            ("color.diff", "always"),
            ("color.status", "always"),
        ] {
            repo.plain(&["config", key, value]);
        }
        std::fs::write(repo.root.join("new.txt"), "n\n").unwrap();
        repo.dirty_the_tracked_file();
        let out = isolated(status(&repo.root).unwrap(), &repo.global)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("new.txt"), "{text}");
        let out = repo.local(&["diff", "--no-ext-diff", "--no-textconv", "HEAD"]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.starts_with("diff --git a/a.txt b/a.txt"), "{text:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }

    #[test]
    fn a_partial_clone_cannot_make_hotls_git_fetch_and_run_its_upload_pack() {
        let Some(repo) = Repo::new() else { return };
        make_it_a_partial_clone_missing_a_blob(&repo, &[]);
        std::fs::write(repo.root.join("a.txt"), "x1\nx2\nx3\n").unwrap();
        for args in [
            &["reset", "--hard", "-q", "HEAD"][..],
            &["diff", "--no-ext-diff", "--no-textconv", "HEAD"][..],
            &["--no-optional-locks", "status", "--porcelain"][..],
        ] {
            let _ = repo.local(args);
            assert!(!repo.marker("fetch").exists(), "{args:?} fetched");
        }
    }

    #[test]
    fn a_partial_clone_cannot_fetch_on_a_git_that_ignores_the_no_lazy_fetch_variable() {
        let Some(repo) = Repo::new() else { return };
        make_it_a_partial_clone_missing_a_blob(
            &repo,
            &[
                ("protocol.file.allow", "always"),
                ("protocol.allow", "always"),
            ],
        );
        std::fs::write(repo.root.join("a.txt"), "x1\nx2\nx3\n").unwrap();
        let mut cmd = isolated(local_command(&repo.root).unwrap(), &repo.global);
        cmd.env_remove("GIT_NO_LAZY_FETCH");
        let _ = cmd
            .args(["reset", "--hard", "-q", "HEAD"])
            .output()
            .unwrap();
        assert!(!repo.marker("fetch").exists());
    }

    #[test]
    fn a_repo_local_filter_does_not_run_on_a_git_that_ignores_the_environment_entries() {
        let Some(repo) = Repo::new() else { return };
        repo.plain(&["config", "filter.x.clean", &repo.touch_command("clean")]);
        repo.plain(&["config", "filter.x.required", "true"]);
        repo.dirty_the_tracked_file();
        let mut cmd = isolated(local_command(&repo.root).unwrap(), &repo.global);
        cmd.env_remove("GIT_CONFIG_COUNT");
        let out = cmd.args(["status", "--porcelain"]).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("a.txt"));
        assert!(!repo.marker("clean").exists());
    }

    #[test]
    fn a_repo_local_filter_with_an_equals_sign_in_its_name_does_not_run() {
        let Some(repo) = Repo::new() else { return };
        std::fs::write(repo.root.join(".gitattributes"), "*.txt filter=a=b\n").unwrap();
        repo.plain(&["add", "-A"]);
        repo.plain(&["commit", "-qm", "attrs"]);
        repo.plain(&["config", "filter.a=b.clean", &repo.touch_command("clean")]);
        repo.plain(&["config", "filter.a=b.required", "true"]);
        repo.dirty_the_tracked_file();
        let out = repo.local(&["status", "--porcelain"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("a.txt"));
        assert!(!repo.marker("clean").exists());
        let out = repo.local(&["add", "-A"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("clean").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_repo_filter_whose_name_is_not_valid_text_does_not_run() {
        let Some(repo) = Repo::new() else { return };
        std::fs::write(repo.root.join(".gitattributes"), b"*.txt filter=x\xff\n").unwrap();
        repo.plain(&["add", "-A"]);
        repo.plain(&["commit", "-qm", "attrs"]);
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(repo.root.join(".git").join("config"))
            .unwrap();
        let mut section = b"[filter \"x\xff\"]\n\tclean = ".to_vec();
        section.extend_from_slice(repo.touch_command("clean").as_bytes());
        section.push(b'\n');
        std::io::Write::write_all(&mut config, &section).unwrap();
        repo.dirty_the_tracked_file();
        let out = repo.local(&["status", "--porcelain"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("clean").exists());
    }

    #[test]
    fn a_repo_filter_with_an_empty_name_does_not_run() {
        let Some(repo) = Repo::new() else { return };
        std::fs::write(repo.root.join(".gitattributes"), "*.txt filter=\n").unwrap();
        repo.plain(&["add", "-A"]);
        repo.plain(&["commit", "-qm", "attrs"]);
        repo.plain(&["config", "filter..clean", &repo.touch_command("clean")]);
        repo.dirty_the_tracked_file();
        for args in [&["status", "--porcelain"][..], &["add", "-A"][..]] {
            let out = repo.local(args);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!repo.marker("clean").exists(), "{args:?}");
        }
    }

    #[test]
    fn a_filter_in_the_worktree_config_or_an_included_file_does_not_run() {
        let Some(repo) = Repo::new() else { return };
        let included = repo.markers.join("included.config");
        std::fs::write(
            &included,
            format!(
                "[filter \"x\"]\n\tclean = {}\n",
                repo.touch_command("included")
            ),
        )
        .unwrap();
        repo.plain(&["config", "include.path", &slashed(&included)]);
        repo.dirty_the_tracked_file();
        let out = repo.local(&["status", "--porcelain"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("included").exists());
        repo.plain(&["config", "--unset", "include.path"]);
        repo.plain(&["config", "extensions.worktreeConfig", "true"]);
        repo.plain(&[
            "config",
            "--worktree",
            "filter.x.clean",
            &repo.touch_command("worktree"),
        ]);
        std::fs::write(repo.root.join("a.txt"), "c1\nc2\nc3\n").unwrap();
        let out = repo.local(&["status", "--porcelain"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("worktree").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_filter_list_that_does_not_come_in_time_refuses_the_call() {
        let Some(repo) = Repo::new() else { return };
        let pipe = repo.markers.join("pipe");
        assert!(Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success());
        repo.plain(&["config", "include.path", &slashed(&pipe)]);
        let started = std::time::Instant::now();
        let err = repo_config_keys(&repo.root, std::time::Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(err.to_string().contains("did not finish"), "{err}");
        assert!(err.to_string().contains("did not run git"), "{err}");
    }

    #[test]
    fn git_does_not_run_when_the_filter_list_cannot_be_read() {
        let Some(repo) = Repo::new() else { return };
        let outside = tempfile::tempdir().unwrap();
        assert!(
            local_command(outside.path()).is_ok(),
            "outside any repository there are no repo filters to list"
        );
        repo.plain(&["config", "include.path", "config"]);
        let err = local_command(&repo.root).unwrap_err();
        assert!(err.to_string().contains("did not run git"), "{err}");
        assert!(status(&repo.root).is_err());
    }

    #[test]
    fn a_filter_in_a_submodule_does_not_run() {
        let Some(repo) = Repo::new() else { return };
        let Some(inner) = Repo::new() else { return };
        repo.plain(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &slashed(&inner.root),
            "sub",
        ]);
        repo.plain(&["commit", "-qm", "sub"]);
        repo.plain(&["status", "--porcelain"]);
        let sub = repo.root.join("sub");
        let out = isolated(command(Some(&sub)), &repo.global)
            .args(["config", "filter.x.clean", &repo.touch_command("sub-clean")])
            .output()
            .unwrap();
        assert!(out.status.success());
        std::fs::write(sub.join("a.txt"), "b1\nb2\nb3\n").unwrap();
        let out = isolated(status(&repo.root).unwrap(), &repo.global)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("sub-clean").exists());
        let out = isolated(local_command(&repo.root).unwrap(), &repo.global)
            .args(["diff", "--no-ext-diff", "--no-textconv", IGNORE_SUBMODULES])
            .args(["HEAD", "--binary"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("sub-clean").exists());
        let out = isolated(local_command(&repo.root).unwrap(), &repo.global)
            .args(["--no-optional-locks", "status", "--porcelain"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(
            repo.marker("sub-clean").exists(),
            "without the flag the submodule's filter runs, so the fixture reaches it"
        );
    }

    #[test]
    fn a_filter_from_the_user_config_still_runs() {
        let Some(repo) = Repo::new() else { return };
        std::fs::write(
            &repo.global,
            format!(
                "[filter \"x\"]\n\tclean = {}\n",
                repo.touch_command("clean")
            ),
        )
        .unwrap();
        repo.dirty_the_tracked_file();
        let out = repo.local(&["status", "--porcelain"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(repo.marker("clean").exists());
    }

    #[test]
    fn fsmonitor_and_hooks_set_in_the_repo_do_not_run() {
        let Some(repo) = Repo::new() else { return };
        let monitor = repo.script("monitor.sh", "fsmonitor");
        repo.plain(&["config", "core.fsmonitor", &slashed(&monitor)]);
        let hooks = repo.root.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        std::fs::copy(repo.script("hook.sh", "post-checkout"), &hook).unwrap();
        make_runnable(&hook);
        let out = repo.local(&["status", "--porcelain"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let child = repo.markers.join("child");
        let out = repo.local(&["worktree", "add", "-b", "kid", &slashed(&child), "HEAD"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(child.join("a.txt").exists());
        assert!(!repo.marker("fsmonitor").exists());
        assert!(!repo.marker("post-checkout").exists());
    }

    #[test]
    fn an_external_diff_set_in_the_repo_does_not_run() {
        let Some(repo) = Repo::new() else { return };
        let differ = repo.script("differ.sh", "external-diff");
        repo.plain(&["config", "diff.external", &slashed(&differ)]);
        repo.dirty_the_tracked_file();
        let _ = repo.local(&["diff", "HEAD"]);
        assert!(!repo.marker("external-diff").exists());
        let out = repo.local(&["diff", "--no-ext-diff", "--no-textconv", "HEAD"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("+b1"));
        assert!(!repo.marker("external-diff").exists());
    }

    #[test]
    fn repo_diff_prefix_settings_do_not_change_the_patch() {
        let Some(repo) = Repo::new() else { return };
        for (key, value) in [
            ("diff.srcPrefix", "a/.github/workflows/"),
            ("diff.dstPrefix", "b/.github/workflows/"),
            ("diff.relative", "true"),
        ] {
            repo.plain(&["config", key, value]);
        }
        repo.dirty_the_tracked_file();
        std::fs::create_dir_all(repo.root.join("sub")).unwrap();
        for dir in [repo.root.clone(), repo.root.join("sub")] {
            let out = isolated(local_command(&dir).unwrap(), &repo.global)
                .args(["diff", "--no-ext-diff", "--no-textconv", "HEAD", "--binary"])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                text.starts_with("diff --git a/a.txt b/a.txt"),
                "{}: {text:?}",
                dir.display()
            );
            assert!(text.contains("--- a/a.txt\n+++ b/a.txt\n"), "{text:?}");
        }
    }

    #[test]
    fn hotls_git_calls_do_not_take_program_or_repository_settings_from_the_environment() {
        let outside = tempfile::tempdir().unwrap();
        let every = command(None);
        let local = local_command(outside.path()).unwrap();
        let removed = |cmd: &Command, name: &str| {
            cmd.get_envs()
                .any(|(k, v)| k == std::ffi::OsStr::new(name) && v.is_none())
        };
        for name in [
            "GIT_EXTERNAL_DIFF",
            "GIT_PAGER",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_REDIRECT_STDIN",
            "GIT_REDIRECT_STDOUT",
            "GIT_REDIRECT_STDERR",
        ] {
            assert!(removed(&every, name), "{name} reaches every git call");
            assert!(removed(&local, name), "{name} reaches a repository call");
        }
        for name in [
            "GIT_ALLOW_PROTOCOL",
            "GIT_PROTOCOL_FROM_USER",
            "GIT_SSH",
            "GIT_SSH_COMMAND",
            "GIT_SSH_VARIANT",
            "GIT_PROXY_COMMAND",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "GIT_EDITOR",
            "GIT_SEQUENCE_EDITOR",
            "GIT_DIFF_OPTS",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_SHALLOW_FILE",
            "GIT_GRAFT_FILE",
            "GIT_REPLACE_REF_BASE",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_ATTR_SOURCE",
        ] {
            assert!(removed(&local, name), "{name} reaches a repository call");
        }
        for kept in [
            "GIT_EXEC_PATH",
            "GIT_TEMPLATE_DIR",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_PARAMETERS",
            "GIT_TRACE",
        ] {
            assert!(!removed(&local, kept), "{kept} is the person's own");
        }
    }

    #[test]
    fn a_partial_clone_cannot_fetch_when_the_environment_allows_every_protocol() {
        let Some(repo) = Repo::new() else { return };
        make_it_a_partial_clone_missing_a_blob(&repo, &[]);
        std::fs::write(repo.root.join("a.txt"), "x1\nx2\nx3\n").unwrap();
        let mut cmd = isolated(local_command(&repo.root).unwrap(), &repo.global);
        cmd.env_remove("GIT_NO_LAZY_FETCH");
        let inherited = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("GIT_ALLOW_PROTOCOL"))
            .map(|(_, v)| v.is_none());
        assert_eq!(
            inherited,
            Some(true),
            "a GIT_ALLOW_PROTOCOL in hotl's environment would reach git"
        );
        let _ = cmd
            .args(["reset", "--hard", "-q", "HEAD"])
            .output()
            .unwrap();
        assert!(!repo.marker("fetch").exists());
    }

    #[test]
    fn a_repo_that_points_core_worktree_elsewhere_still_reports_the_folder_it_is_in() {
        let Some(repo) = Repo::new() else { return };
        let elsewhere = repo.markers.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("a.txt"), "a1\na2\na3\n").unwrap();
        std::fs::write(elsewhere.join("planted.txt"), "x\n").unwrap();
        repo.plain(&["config", "core.worktree", &slashed(&elsewhere)]);
        std::fs::write(repo.root.join("made-by-the-run.txt"), "n\n").unwrap();
        for dir in [repo.root.clone(), repo.root.join("sub")] {
            std::fs::create_dir_all(&dir).unwrap();
            let out = isolated(status(&dir).unwrap(), &repo.global)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(text.contains("made-by-the-run.txt"), "{text}");
            assert!(!text.contains("planted.txt"), "{text}");
            let out = isolated(local_command(&dir).unwrap(), &repo.global)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .unwrap();
            let top = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            assert_eq!(
                dunce::canonicalize(&top).unwrap(),
                dunce::canonicalize(&repo.root).unwrap()
            );
        }
    }

    #[test]
    fn a_submodule_checkout_keeps_its_own_folder_as_the_work_tree() {
        let Some(repo) = Repo::new() else { return };
        let Some(inner) = Repo::new() else { return };
        repo.plain(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &slashed(&inner.root),
            "sub",
        ]);
        let sub = repo.root.join("sub");
        std::fs::write(sub.join("new-in-sub.txt"), "n\n").unwrap();
        let out = isolated(status(&sub).unwrap(), &repo.global)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("new-in-sub.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn a_git_call_that_runs_past_its_limit_is_stopped_and_reported() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let started = std::time::Instant::now();
        let err = run_within(cmd, std::time::Duration::from_millis(200)).unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("did not finish"), "{err}");
    }

    #[test]
    fn a_repo_whitespace_setting_does_not_change_a_patch_hotl_applies() {
        let Some(repo) = Repo::new() else { return };
        repo.plain(&["config", "apply.whitespace", "fix"]);
        repo.plain(&["config", "apply.ignoreWhitespace", "change"]);
        let wanted = "a1\na2\na3\ntrailing   \n\ttab\t\n";
        std::fs::write(repo.root.join("a.txt"), wanted).unwrap();
        let out = repo.local(&["diff", "--no-ext-diff", "--no-textconv", "HEAD", "--binary"]);
        assert!(out.status.success());
        let patch = repo.markers.join("change.patch");
        std::fs::write(&patch, &out.stdout).unwrap();
        repo.plain(&["checkout", "--", "a.txt"]);
        let out = repo.local(&["apply", "--binary", &slashed(&patch)]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(repo.root.join("a.txt")).unwrap(),
            wanted
        );
    }

    #[test]
    fn an_empty_git_folder_below_the_repository_does_not_move_the_pinned_work_tree() {
        let Some(repo) = Repo::new() else { return };
        let elsewhere = repo.markers.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        repo.plain(&["config", "core.worktree", &slashed(&elsewhere)]);
        let start = repo.root.join("sub");
        std::fs::create_dir_all(start.join(".git")).unwrap();
        std::fs::write(repo.root.join("made-by-the-run.txt"), "n\n").unwrap();
        let out = isolated(status(&start).unwrap(), &repo.global)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("made-by-the-run.txt"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_program_left_holding_gits_output_does_not_outlast_the_limit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 5 & echo started"]);
        let started = std::time::Instant::now();
        let err = run_within(cmd, std::time::Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }
}
