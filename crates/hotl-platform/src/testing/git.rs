use std::path::Path;
use std::process::{Command, Output};

const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

fn isolated(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE);
    cmd
}

fn git_is_required() -> bool {
    std::env::var("HOTL_GIT_TESTS").is_ok_and(|v| v == "required")
}

fn git_can_start() -> bool {
    match isolated("git").arg("--version").output() {
        Ok(out) if out.status.success() => true,
        Ok(out) => panic!(
            "git --version failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(e) if git_is_required() => {
            panic!("HOTL_GIT_TESTS=required but git could not be started: {e}")
        }
        Err(_) => false,
    }
}

pub fn git(dir: &Path, args: &[&str]) -> Output {
    let out = isolated("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {} could not be started: {e}", args.join(" ")));
    if !out.status.success() {
        panic!(
            "git {} failed in {} ({}): {}",
            args.join(" "),
            dir.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    out
}

pub fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", message]);
}

pub fn scratch_repo() -> Option<tempfile::TempDir> {
    if !git_can_start() {
        return None;
    }
    let tmp = tempfile::tempdir().expect("a temp dir for the scratch repo");
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    let hooks = dir.join(".git").join("hotl-no-hooks");
    std::fs::create_dir(&hooks).expect("an empty hooks folder");
    let hooks = hooks.to_string_lossy().replace('\\', "/");
    for (key, value) in [
        ("user.name", "t"),
        ("user.email", "t@example.com"),
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", hooks.as_str()),
    ] {
        git(dir, &["config", key, value]);
    }
    std::fs::write(dir.join("a.txt"), "a1\na2\na3\n").expect("the seed file");
    commit_all(dir, "init");
    Some(tmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_git(dir: &Path, global: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", global)
            .output()
            .unwrap()
    }

    #[test]
    fn scratch_repo_has_one_commit_on_main() {
        let Some(tmp) = scratch_repo() else { return };
        let out = git(tmp.path(), &["rev-list", "--count", "main"]);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
            "a1\na2\na3\n"
        );
    }

    #[test]
    fn a_later_commit_in_the_repo_ignores_a_global_config_that_signs_and_runs_hooks() {
        let Some(tmp) = scratch_repo() else { return };
        let outside = tempfile::tempdir().unwrap();
        let hooks = outside.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        std::fs::write(hooks.join("pre-commit"), "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                hooks.join("pre-commit"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let global = outside.path().join("gitconfig");
        std::fs::write(
            &global,
            format!(
                "[commit]\n\tgpgsign = true\n[user]\n\tsigningkey = no-such-key\n[core]\n\tautocrlf = true\n\thooksPath = {}\n",
                hooks.display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();
        std::fs::write(tmp.path().join("b.txt"), "b1\n").unwrap();
        assert!(plain_git(tmp.path(), &global, &["add", "-A"])
            .status
            .success());
        let out = plain_git(tmp.path(), &global, &["commit", "-qm", "second"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let config = std::fs::read_to_string(tmp.path().join(".git/config")).unwrap();
        for key in ["gpgsign = false", "autocrlf = false", "hooksPath = "] {
            assert!(config.contains(key), "{key} missing from {config}");
        }
    }

    #[test]
    fn commit_all_adds_a_commit_with_the_new_files() {
        let Some(tmp) = scratch_repo() else { return };
        std::fs::write(tmp.path().join("seed.txt"), "seed").unwrap();
        commit_all(tmp.path(), "seed");
        let out = git(tmp.path(), &["ls-files"]);
        assert!(String::from_utf8_lossy(&out.stdout).contains("seed.txt"));
    }

    #[test]
    #[should_panic(expected = "git no-such-subcommand failed")]
    fn a_failing_git_call_panics_with_what_git_said() {
        let Some(tmp) = scratch_repo() else {
            panic!("git no-such-subcommand failed: git is missing");
        };
        git(tmp.path(), &["no-such-subcommand"]);
    }
}
