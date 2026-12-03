use std::path::Path;
use std::process::Command;

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

pub const IGNORE_SUBMODULES: &str = "--ignore-submodules=all";

const FILTER_KEYS: &str = r"^filter\..*\.(clean|smudge|process)$";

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
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    cmd
}

pub fn local_command(dir: &Path) -> Command {
    let mut cmd = command(Some(dir));
    let names = repo_filter_names(dir);
    if names.is_empty() {
        return cmd;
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
            if !name.contains('=') {
                cmd.arg("-c").arg(format!("filter.{name}.{part}={value}"));
            }
            cmd.env(
                format!("GIT_CONFIG_KEY_{next}"),
                format!("filter.{name}.{part}"),
            )
            .env(format!("GIT_CONFIG_VALUE_{next}"), value);
            next += 1;
        }
    }
    cmd.env("GIT_CONFIG_COUNT", next.to_string());
    cmd
}

pub fn status(dir: &Path) -> Command {
    let mut cmd = local_command(dir);
    cmd.args([
        "--no-optional-locks",
        "status",
        "--porcelain",
        IGNORE_SUBMODULES,
    ]);
    cmd
}

fn repo_filter_names(dir: &Path) -> Vec<String> {
    let scoped = command(Some(dir))
        .args([
            "config",
            "--show-scope",
            "--includes",
            "--name-only",
            "--get-regexp",
            FILTER_KEYS,
        ])
        .output();
    let lines: Vec<String> = match scoped {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter(|(scope, _)| matches!(*scope, "local" | "worktree"))
            .map(|(_, key)| key.to_string())
            .collect(),
        Ok(o) if o.status.code() == Some(1) => Vec::new(),
        _ => command(Some(dir))
            .args([
                "config",
                "--local",
                "--includes",
                "--name-only",
                "--get-regexp",
                FILTER_KEYS,
            ])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    };
    let mut names: Vec<String> = lines.iter().filter_map(|k| filter_name(k)).collect();
    names.sort();
    names.dedup();
    names
}

fn filter_name(key: &str) -> Option<String> {
    let rest = key.trim().strip_prefix("filter.")?;
    let (name, part) = rest.rsplit_once('.')?;
    (matches!(part, "clean" | "smudge" | "process") && !name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Repo {
        _tmp: tempfile::TempDir,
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
        fn new() -> Repo {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let root = base.join("repo");
            let markers = base.join("markers");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&markers).unwrap();
            let global = base.join("gitconfig");
            std::fs::write(&global, "").unwrap();
            let repo = Repo {
                _tmp: tmp,
                root,
                global,
                markers,
            };
            repo.plain(&["init", "-q", "-b", "main"]);
            repo.plain(&["config", "user.email", "t@example.com"]);
            repo.plain(&["config", "user.name", "t"]);
            repo.plain(&["config", "core.autocrlf", "false"]);
            std::fs::write(repo.root.join(".gitattributes"), "*.txt filter=x\n").unwrap();
            std::fs::write(repo.root.join("a.txt"), "aaa\n").unwrap();
            repo.plain(&["add", "-A"]);
            repo.plain(&["commit", "-qm", "init"]);
            repo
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
            isolated(local_command(&self.root), &self.global)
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
            std::fs::write(self.root.join("a.txt"), "bbb\n").unwrap();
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
    fn a_filter_name_is_read_from_its_key() {
        assert_eq!(filter_name("filter.lfs.clean"), Some("lfs".into()));
        assert_eq!(filter_name("filter.a.b.process"), Some("a.b".into()));
        assert_eq!(filter_name("filter.x.required"), None);
        assert_eq!(filter_name("core.fsmonitor"), None);
    }

    #[test]
    fn a_repo_local_filter_does_not_run_under_local_command() {
        let repo = Repo::new();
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

    #[test]
    fn a_repo_local_filter_does_not_run_on_a_git_that_ignores_the_environment_entries() {
        let repo = Repo::new();
        repo.plain(&["config", "filter.x.clean", &repo.touch_command("clean")]);
        repo.plain(&["config", "filter.x.required", "true"]);
        repo.dirty_the_tracked_file();
        let mut cmd = isolated(local_command(&repo.root), &repo.global);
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
        let repo = Repo::new();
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

    #[test]
    fn a_filter_in_a_submodule_does_not_run() {
        let repo = Repo::new();
        let inner = Repo::new();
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
        std::fs::write(sub.join("a.txt"), "bbb\n").unwrap();
        let out = isolated(status(&repo.root), &repo.global).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!repo.marker("sub-clean").exists());
        let out = isolated(local_command(&repo.root), &repo.global)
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
        let out = isolated(local_command(&repo.root), &repo.global)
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
        let repo = Repo::new();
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
        let repo = Repo::new();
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
        let repo = Repo::new();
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
        assert!(String::from_utf8_lossy(&out.stdout).contains("+bbb"));
        assert!(!repo.marker("external-diff").exists());
    }
}
