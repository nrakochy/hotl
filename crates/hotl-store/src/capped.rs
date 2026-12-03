use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};

pub struct Capped {
    child: Option<Child>,
    out: Receiver<Vec<u8>>,
}

impl Capped {
    pub fn start(program: impl AsRef<OsStr>, args: &[&str], cwd: &Path) -> Option<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(cwd);
        Self::spawn(cmd)
    }

    pub fn spawn(mut cmd: Command) -> Option<Self> {
        let mut child = cmd
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let (tx, out) = sync_channel(1);
        if let Some(mut stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
        }
        Some(Self {
            child: Some(child),
            out,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    #[allow(clippy::disallowed_methods)]
    pub fn finish(mut self, deadline: Instant) -> Option<Vec<u8>> {
        let out = self
            .out
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok();
        let mut child = self.child.take()?;
        let Some(out) = out else {
            stop(child);
            return None;
        };
        let mut pause = Duration::from_millis(1);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success().then_some(out),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(20));
                }
                _ => {
                    stop(child);
                    return None;
                }
            }
        }
    }
}

pub struct Later {
    done: Receiver<Result<Option<Vec<u8>>, String>>,
}

impl Later {
    pub fn start(
        build: impl FnOnce() -> std::io::Result<Command> + Send + 'static,
        deadline: Instant,
    ) -> Self {
        let (tx, done) = sync_channel(1);
        std::thread::spawn(move || {
            let result = match build() {
                Ok(cmd) => Ok(Capped::spawn(cmd).and_then(|run| run.finish(deadline))),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(result);
        });
        Self { done }
    }

    pub fn finish(self, deadline: Instant) -> Result<Option<Vec<u8>>, String> {
        self.done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(Ok(None))
    }
}

impl Drop for Capped {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            stop(child);
        }
    }
}

#[allow(clippy::disallowed_methods)]
fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[allow(clippy::disallowed_methods)]
    fn alive(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn output_comes_back_by_the_deadline() {
        let run = Capped::start("sh", &["-c", "printf 'a\\nb\\n'"], Path::new("/")).unwrap();
        let out = run.finish(Instant::now() + Duration::from_secs(5));
        assert_eq!(out.as_deref(), Some(&b"a\nb\n"[..]));
    }

    #[test]
    fn a_failed_program_gives_nothing() {
        let run = Capped::start("sh", &["-c", "echo x; exit 3"], Path::new("/")).unwrap();
        assert_eq!(run.finish(Instant::now() + Duration::from_secs(5)), None);
    }

    #[test]
    fn a_program_past_the_deadline_is_killed() {
        let run = Capped::start("sh", &["-c", "exec sleep 30"], Path::new("/")).unwrap();
        let pid = run.pid().unwrap();
        let t = Instant::now();
        assert_eq!(
            run.finish(Instant::now() + Duration::from_millis(200)),
            None
        );
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(!alive(pid), "pid {pid} still runs");
    }

    #[test]
    fn a_dropped_run_is_killed() {
        let run = Capped::start("sh", &["-c", "exec sleep 30"], Path::new("/")).unwrap();
        let pid = run.pid().unwrap();
        drop(run);
        assert!(!alive(pid), "pid {pid} still runs");
    }
}
