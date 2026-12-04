use std::time::Duration;

pub const USER_SHELL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellEnd {
    Exited(i32),
    #[cfg(unix)]
    Signaled(i32),
    TimedOut,
    Cancelled,
    Failed,
}

impl ShellEnd {
    pub fn label(self) -> Option<String> {
        match self {
            ShellEnd::Exited(0) => None,
            ShellEnd::Exited(n) => crash_label(n).or_else(|| Some(format!("[exit {n}]"))),
            #[cfg(unix)]
            ShellEnd::Signaled(sig) => Some(format!("[killed by {}]", signal_name(sig))),
            ShellEnd::TimedOut => Some(format!(
                "[timed out after {}s]",
                USER_SHELL_TIMEOUT.as_secs()
            )),
            ShellEnd::Cancelled => Some("[cancelled]".to_string()),
            ShellEnd::Failed => Some("[could not start]".to_string()),
        }
    }

    pub fn shared_label(self) -> Option<String> {
        match self {
            ShellEnd::Exited(n) => crash_label(n),
            ShellEnd::Cancelled | ShellEnd::Failed => None,
            _ => self.label(),
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            ShellEnd::Exited(_) => "exited",
            #[cfg(unix)]
            ShellEnd::Signaled(_) => "signaled",
            ShellEnd::TimedOut => "timed_out",
            ShellEnd::Cancelled => "cancelled",
            ShellEnd::Failed => "failed",
        }
    }

    pub fn exit_code(self) -> Option<i32> {
        match self {
            ShellEnd::Exited(n) => Some(n),
            _ => None,
        }
    }
}

#[cfg(windows)]
fn crash_label(code: i32) -> Option<String> {
    windows_crash_name(code).map(|name| format!("[killed by {name}]"))
}

#[cfg(not(windows))]
fn crash_label(_code: i32) -> Option<String> {
    None
}

#[cfg(unix)]
pub fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".to_string(),
        libc::SIGINT => "SIGINT".to_string(),
        libc::SIGQUIT => "SIGQUIT".to_string(),
        libc::SIGILL => "SIGILL".to_string(),
        libc::SIGABRT => "SIGABRT".to_string(),
        libc::SIGFPE => "SIGFPE".to_string(),
        libc::SIGKILL => "SIGKILL".to_string(),
        libc::SIGSEGV => "SIGSEGV".to_string(),
        libc::SIGPIPE => "SIGPIPE".to_string(),
        libc::SIGALRM => "SIGALRM".to_string(),
        libc::SIGTERM => "SIGTERM".to_string(),
        other => format!("signal {other}"),
    }
}

#[cfg(windows)]
pub fn windows_crash_name(code: i32) -> Option<&'static str> {
    match code as u32 {
        0xC000_0005 => Some("ACCESS_VIOLATION"),
        0xC000_013A => Some("CONTROL_C_EXIT"),
        0xC000_00FD => Some("STACK_OVERFLOW"),
        0xC000_0374 => Some("HEAP_CORRUPTION"),
        0x4001_0004 => Some("DBG_TERMINATE_PROCESS"),
        _ => None,
    }
}
