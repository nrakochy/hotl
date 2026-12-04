//! `setsid` + a process group, reaped with `kill(-pgid)`.

use super::{ProcessControl, TreeReaper};
use std::io;
use std::sync::atomic::{AtomicI32, Ordering};

#[derive(Debug, Clone, Copy, Default)]
pub struct UnixProcessControl;

impl UnixProcessControl {
    pub const fn new() -> Self {
        Self
    }
}

impl crate::sealed::Sealed for UnixProcessControl {}

impl ProcessControl for UnixProcessControl {
    type Reaper = UnixReaper;

    fn detach(&self, cmd: &mut tokio::process::Command) {
        // `setsid` alone, and deliberately **not** alongside
        // `Command::process_group(0)`: setsid already creates both a new
        // session and a new process group whose pgid equals the pid, and it
        // fails with EPERM if the caller is *already* a group leader — which
        // `process_group(0)` would have just made it. Asking for both is how
        // you get a spawn that cannot start.
        //
        // The session is what detaches the controlling terminal and closes the
        // TIOCSTI class; the pgid is what makes the reaper's negated kill reach
        // the whole tree.
        // SAFETY: `setsid` is async-signal-safe and touches no shared state; it
        // is the only work done between fork and exec here.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    fn new_reaper(&self) -> io::Result<Self::Reaper> {
        Ok(UnixReaper(AtomicI32::new(0)))
    }
}

/// The child's pgid, which `detach` arranged to equal its pid.
pub struct UnixReaper(AtomicI32);

impl UnixReaper {
    fn unreaped(&self) -> Option<i32> {
        let pid = self.0.load(Ordering::SeqCst);
        if pid == 0 {
            return None;
        }
        if leader(pid) == Leader::Reaped {
            let _ = self
                .0
                .compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst);
            return None;
        }
        Some(pid)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leader {
    Running,
    Exited,
    Reaped,
}

fn leader(pid: libc::pid_t) -> Leader {
    let Ok(id) = libc::id_t::try_from(pid) else {
        return Leader::Reaped;
    };
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        return match io::Error::last_os_error().raw_os_error() {
            Some(libc::ECHILD) => Leader::Reaped,
            _ => Leader::Running,
        };
    }
    match unsafe { info.si_pid() } {
        0 => Leader::Running,
        _ => Leader::Exited,
    }
}

pub(super) fn has_exited(pid: u32) -> bool {
    libc::pid_t::try_from(pid).is_ok_and(|pid| leader(pid) == Leader::Exited)
}

impl TreeReaper for UnixReaper {
    const ADOPTION_IS_ATOMIC: bool = true;

    fn adopt(&self, child: &tokio::process::Child) -> io::Result<()> {
        // Nothing to do at the kernel: `process_group(0)` already took effect
        // before the child ran its first instruction, which is exactly why
        // `ADOPTION_IS_ATOMIC` is true here. This only records the number.
        let Some(pid) = child.id() else {
            return Err(io::Error::other("the child has already been reaped"));
        };
        self.0.store(pid as i32, Ordering::SeqCst);
        Ok(())
    }

    /// INVARIANT: only ever called while the `Child` is still owned and
    /// un-reaped, so the pid is either live or a zombie — reserved either way,
    /// and never reusable by another process. Killing after a wait would be a
    /// pid-reuse bug: the number could by then name someone else's process, and
    /// the negation someone else's *group*.
    fn kill_tree(&self) -> io::Result<()> {
        let Some(pid) = self.unreaped() else {
            return Ok(());
        };
        // SAFETY: plain kill(2); a negative pid targets the process group.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        Ok(())
    }

    fn terminate_tree(&self) -> io::Result<()> {
        let Some(pid) = self.unreaped() else {
            return Ok(());
        };
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessControl;

    fn reaped_child_reaper() -> UnixReaper {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ctl = UnixProcessControl::new();
            let reaper = ctl.new_reaper().unwrap();
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.arg("-c").arg("exit 0");
            ctl.detach(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            reaper.adopt(&child).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
                .await
                .expect("the child exits")
                .unwrap();
            reaper
        })
    }

    #[test]
    fn a_kill_after_the_child_is_reaped_signals_nothing() {
        let reaper = reaped_child_reaper();
        assert_ne!(reaper.0.load(Ordering::SeqCst), 0);
        reaper.kill_tree().unwrap();
        assert_eq!(
            reaper.0.load(Ordering::SeqCst),
            0,
            "the reaped child's number must be forgotten, not signalled"
        );
    }

    #[test]
    fn a_terminate_after_the_child_is_reaped_signals_nothing() {
        let reaper = reaped_child_reaper();
        reaper.terminate_tree().unwrap();
        assert_eq!(reaper.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_child_that_has_exited_but_is_not_reaped_is_still_killed() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let ctl = UnixProcessControl::new();
            let reaper = ctl.new_reaper().unwrap();
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.arg("-c").arg("sleep 60 & exit 0");
            ctl.detach(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            reaper.adopt(&child).unwrap();
            let pid = reaper.0.load(Ordering::SeqCst);
            crate::testing::wait::until_blocking("the leader exits", || {
                leader(pid) == Leader::Exited
            });
            reaper.kill_tree().unwrap();
            assert_eq!(reaper.0.load(Ordering::SeqCst), pid);
            crate::testing::wait::until_blocking("the group is killed", || {
                crate::testing::wait::group_is_gone(pid)
            });
            let _ = child.wait().await;
        });
    }
}
