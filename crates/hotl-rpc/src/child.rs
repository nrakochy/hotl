use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hotl_platform::process::ActiveReaper;
use hotl_platform::{ProcessControl as _, TreeReaper as _};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::stderr::{drain_stderr, StderrTail};

const REAP_LIMIT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const EXIT_POLL: Duration = Duration::from_millis(10);

pub struct ChildPipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

pub struct ChildStdio {
    child: Mutex<Option<Child>>,
    reaper: Option<Arc<ActiveReaper>>,
    reaper_error: Option<String>,
    stderr: StderrTail,
    pid: Option<u32>,
    grace: Duration,
}

impl ChildStdio {
    pub fn spawn(cmd: Command, grace: Duration) -> Result<(ChildStdio, ChildPipes), String> {
        let program = cmd.as_std().get_program().to_string_lossy().into_owned();
        Self::spawn_as(cmd, &program, grace)
    }

    pub fn spawn_as(
        mut cmd: Command,
        shown: &str,
        grace: Duration,
    ) -> Result<(ChildStdio, ChildPipes), String> {
        let started = cmd.as_std().get_program().to_string_lossy().into_owned();
        let program = if started == shown {
            format!("`{shown}`")
        } else {
            format!("`{shown}` (through `{started}`)")
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        hotl_platform::PROCESS_CONTROL.detach(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start {program}: {e}"))?;
        let (reaper, reaper_error) = match hotl_platform::PROCESS_CONTROL
            .new_reaper()
            .and_then(|r| r.adopt(&child).map(|()| r))
        {
            Ok(r) => (Some(Arc::new(r)), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let stderr = StderrTail::new();
        if let Some(err) = child.stderr.take() {
            tokio::spawn(drain_stderr(err, stderr.clone()));
        }
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.start_kill();
            return Err(format!(
                "could not start {program}: it has no stdin or stdout"
            ));
        };
        let pid = child.id();
        Ok((
            ChildStdio {
                child: Mutex::new(Some(child)),
                reaper,
                reaper_error,
                stderr,
                pid,
                grace,
            },
            ChildPipes { stdin, stdout },
        ))
    }

    pub fn stderr(&self) -> StderrTail {
        self.stderr.clone()
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn reaper_error(&self) -> Option<&str> {
        self.reaper_error.as_deref()
    }

    pub fn kill_tree(&self) {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        kill(self.reaper.as_deref(), child.as_mut());
    }

    pub async fn stop(mut self, grace: Duration) {
        let child = self
            .child
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(child) = child {
            wind_down(TreeGuard::armed(self.reaper.clone(), child), grace).await;
        }
    }
}

impl Drop for ChildStdio {
    fn drop(&mut self) {
        let Some(mut child) = self
            .child
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(wind_down(
                    TreeGuard::armed(self.reaper.clone(), child),
                    self.grace,
                ));
            }
            Err(_) => kill(self.reaper.as_deref(), Some(&mut child)),
        }
    }
}

struct TreeGuard {
    reaper: Option<Arc<ActiveReaper>>,
    child: Child,
    armed: bool,
}

impl TreeGuard {
    fn armed(reaper: Option<Arc<ActiveReaper>>, child: Child) -> Self {
        TreeGuard {
            reaper,
            child,
            armed: true,
        }
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if self.armed {
            kill(self.reaper.as_deref(), Some(&mut self.child));
        }
    }
}

async fn wind_down(mut guard: TreeGuard, grace: Duration) {
    let reaper = guard.reaper.clone();
    if !exits_within(&mut guard.child, grace).await {
        if let Some(r) = reaper.as_deref() {
            let _ = r.terminate_tree();
        }
        let _ = exits_within(&mut guard.child, grace).await;
    }
    kill(reaper.as_deref(), Some(&mut guard.child));
    let _ = tokio::time::timeout(REAP_LIMIT, guard.child.wait()).await;
    guard.armed = false;
}

#[cfg(unix)]
async fn exits_within(child: &mut Child, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if hotl_platform::process::has_exited(child) {
            return true;
        }
        if child.id().is_none() || tokio::time::Instant::now() >= deadline {
            return child.id().is_none();
        }
        tokio::time::sleep(EXIT_POLL).await;
    }
}

#[cfg(windows)]
async fn exits_within(child: &mut Child, limit: Duration) -> bool {
    tokio::time::timeout(limit, child.wait()).await.is_ok()
}

fn kill(reaper: Option<&ActiveReaper>, child: Option<&mut Child>) {
    match (reaper, child) {
        (Some(r), _) => {
            let _ = r.kill_tree();
        }
        (None, Some(c)) => {
            let _ = c.start_kill();
        }
        (None, None) => {}
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Instant;

    #[cfg(unix)]
    fn running(pid: u32) -> bool {
        if Path::new("/proc/self/stat").exists() {
            return std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit(')').next().map(|r| r.trim().to_string()))
                .is_some_and(|r| !r.starts_with('Z'));
        }
        let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        else {
            return hotl_platform::process::pid_alive(pid);
        };
        let stat = String::from_utf8_lossy(&out.stdout);
        let stat = stat.trim();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    #[cfg(windows)]
    fn running(pid: u32) -> bool {
        hotl_platform::process::pid_alive(pid)
    }

    async fn gone_within(pid: u32, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while running(pid) {
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    async fn appears_within(path: &Path, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while !path.exists() {
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(script);
        c
    }

    #[cfg(windows)]
    fn shell(script: &str) -> Command {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").raw_arg(script);
        c
    }

    #[tokio::test]
    async fn a_child_that_exits_on_stdin_close_is_not_killed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        #[cfg(unix)]
        let script = format!(
            "trap 'echo ok > \"{}\"' EXIT; read line; sleep 0.3",
            marker.display()
        );
        #[cfg(windows)]
        let script = format!(
            "set /p line= & ping -n 2 127.0.0.1 >nul & echo ok> \"{}\"",
            marker.display()
        );
        let (child, pipes) = ChildStdio::spawn(shell(&script), Duration::from_secs(5)).unwrap();
        drop(pipes);
        drop(child);
        assert!(
            appears_within(&marker, Duration::from_secs(10)).await,
            "the child was killed before it could finish on its own"
        );
    }

    #[tokio::test]
    async fn a_child_that_ignores_stdin_close_is_killed_after_the_grace() {
        #[cfg(unix)]
        let script = "exec sleep 600";
        #[cfg(windows)]
        let script = "ping -n 600 127.0.0.1 >nul";
        let grace = Duration::from_secs(3);
        let (child, pipes) = ChildStdio::spawn(shell(script), grace).unwrap();
        let pid = child.pid().unwrap();
        drop(pipes);
        drop(child);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            running(pid),
            "the child was killed before the grace ran out"
        );
        assert!(
            gone_within(pid, Duration::from_secs(20)).await,
            "the child outlived the grace"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_grandchild_is_killed_with_the_child_unix() {
        use tokio::io::AsyncBufReadExt;
        let (child, pipes) = ChildStdio::spawn(
            shell("sleep 600 & echo $!; wait"),
            Duration::from_millis(300),
        )
        .unwrap();
        let mut lines = tokio::io::BufReader::new(pipes.stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("the child names its grandchild")
            .unwrap()
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        assert!(running(grandchild));
        drop(pipes.stdin);
        drop(child);
        assert!(
            gone_within(grandchild, Duration::from_secs(10)).await,
            "the grandchild outlived the child"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_grandchild_left_by_a_child_that_exits_on_its_own_is_killed_unix() {
        use tokio::io::AsyncBufReadExt;
        let (child, pipes) = ChildStdio::spawn(
            shell("sleep 600 & echo $!; read line"),
            Duration::from_secs(5),
        )
        .unwrap();
        let mut lines = tokio::io::BufReader::new(pipes.stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("the child names its grandchild")
            .unwrap()
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        assert!(running(grandchild));
        drop(pipes.stdin);
        drop(child);
        assert!(
            gone_within(grandchild, Duration::from_secs(10)).await,
            "the grandchild outlived a child that exited on its own"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_zombie_is_left_after_stop_unix() {
        let (child, pipes) =
            ChildStdio::spawn(shell("exec sleep 600"), Duration::from_millis(200)).unwrap();
        let pid = child.pid().unwrap();
        drop(pipes);
        tokio::time::timeout(
            Duration::from_secs(10),
            child.stop(Duration::from_millis(200)),
        )
        .await
        .expect("stop returns");
        assert!(
            !hotl_platform::process::pid_alive(pid),
            "the stopped child is still in the process table"
        );
    }

    #[tokio::test]
    async fn a_start_failure_names_the_program() {
        let err = match ChildStdio::spawn(
            Command::new("hotl-no-such-program-anywhere"),
            Duration::from_secs(1),
        ) {
            Ok(_) => panic!("a missing program must not start"),
            Err(e) => e,
        };
        assert!(
            err.starts_with("could not start `hotl-no-such-program-anywhere`: "),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_start_failure_names_what_the_caller_started_and_its_wrapper() {
        let err = match ChildStdio::spawn_as(
            Command::new("hotl-no-such-wrapper-anywhere"),
            "my-agent",
            Duration::from_secs(1),
        ) {
            Ok(_) => panic!("a missing program must not start"),
            Err(e) => e,
        };
        assert!(
            err.starts_with(
                "could not start `my-agent` (through `hotl-no-such-wrapper-anywhere`): "
            ),
            "{err}"
        );
    }

    #[test]
    fn without_a_runtime_the_tree_is_killed_at_once() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        #[cfg(unix)]
        let script = "exec sleep 600";
        #[cfg(windows)]
        let script = "ping -n 600 127.0.0.1 >nul";
        let (child, pipes) = rt
            .block_on(async { ChildStdio::spawn(shell(script), Duration::from_secs(60)) })
            .unwrap();
        let pid = child.pid().unwrap();
        drop(pipes);
        drop(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while running(pid) {
            assert!(Instant::now() < deadline, "the child outlived its handle");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(rt);
    }

    #[cfg(unix)]
    #[test]
    fn a_handle_dropped_as_the_runtime_shuts_down_kills_the_tree_unix() {
        use tokio::io::AsyncBufReadExt;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (child, grandchild) = rt.block_on(async {
            let (child, pipes) =
                ChildStdio::spawn(shell("sleep 600 & echo $!; wait"), Duration::from_secs(60))
                    .unwrap();
            let mut lines = tokio::io::BufReader::new(pipes.stdout).lines();
            let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .expect("the child names its grandchild")
                .unwrap()
                .unwrap();
            let grandchild: u32 = line.trim().parse().unwrap();
            drop(pipes.stdin);
            drop(lines);
            (child, grandchild)
        });
        let pid = child.pid().unwrap();
        assert!(running(pid) && running(grandchild));
        rt.block_on(async move { drop(child) });
        rt.shutdown_timeout(Duration::from_millis(500));
        let deadline = Instant::now() + Duration::from_secs(10);
        while running(pid) || running(grandchild) {
            assert!(
                Instant::now() < deadline,
                "the child or its grandchild outlived the runtime"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_wind_down_dropped_before_it_ran_kills_the_tree_after_the_child_already_exited() {
        use tokio::io::AsyncBufReadExt;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (child, grandchild) = rt.block_on(async {
            let (child, pipes) =
                ChildStdio::spawn(shell("sleep 600 & echo $!"), Duration::from_secs(60)).unwrap();
            let mut lines = tokio::io::BufReader::new(pipes.stdout).lines();
            let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .expect("the child names its grandchild")
                .unwrap()
                .unwrap();
            let grandchild: u32 = line.trim().parse().unwrap();
            (child, grandchild)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !child
            .child
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(hotl_platform::process::has_exited)
        {
            assert!(Instant::now() < deadline, "the child never exited");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(running(grandchild));
        rt.block_on(async move { drop(child) });
        drop(rt);
        let deadline = Instant::now() + Duration::from_secs(10);
        while running(grandchild) {
            assert!(
                Instant::now() < deadline,
                "the grandchild outlived a wind-down that never ran"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
