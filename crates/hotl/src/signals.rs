//! One interrupt stream for a surface's lifetime.
//!
//! Deliberately **not** `tokio::signal::ctrl_c()`: that is a one-shot future,
//! and re-arming it on every `select!` iteration is the thing this type exists
//! to avoid. A surface holds one `Interrupt` as a field and polls it, so no
//! interrupt is lost between iterations and no registration is repeated.

/// A stream of interrupts — SIGINT on Unix, Ctrl-C on Windows.
pub(crate) struct Interrupt {
    #[cfg(unix)]
    inner: tokio::signal::unix::Signal,
    #[cfg(windows)]
    inner: tokio::signal::windows::CtrlC,
}

impl Interrupt {
    /// Registers the handler. Fails only if the OS refuses, which on both
    /// platforms means the process cannot be interrupted at all — a surface
    /// treats that as fatal rather than running deaf.
    pub(crate) fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                inner: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                inner: tokio::signal::windows::ctrl_c()?,
            })
        }
    }

    /// Resolves on the next interrupt. `None` means the stream ended, which
    /// only happens at shutdown.
    pub(crate) async fn recv(&mut self) -> Option<()> {
        self.inner.recv().await
    }
}

pub(crate) struct Shutdown {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hup: Option<tokio::signal::unix::Signal>,
}

impl Shutdown {
    pub(crate) fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                term: signal(SignalKind::terminate())?,
                hup: if hangup_was_ignored() {
                    None
                } else {
                    Some(signal(SignalKind::hangup())?)
                },
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {})
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<()> {
        #[cfg(unix)]
        {
            tokio::select! {
                got = self.term.recv() => got,
                got = async {
                    match self.hup.as_mut() {
                        Some(hup) => hup.recv().await,
                        None => std::future::pending().await,
                    }
                } => got,
            }
        }
        #[cfg(windows)]
        {
            std::future::pending().await
        }
    }
}

#[cfg(unix)]
fn hangup_was_ignored() -> bool {
    static IGNORED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IGNORED.get_or_init(|| {
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        let read = unsafe { libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) };
        read == 0 && old.sa_sigaction == libc::SIG_IGN
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_ignored_hangup_stays_ignored() {
        if !crate::testsupport::runs_in_its_own_process(
            module_path!(),
            "an_ignored_hangup_stays_ignored",
        ) {
            return;
        }
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut shutdown = Shutdown::new().unwrap();
            unsafe {
                libc::kill(libc::getpid(), libc::SIGHUP);
            }
            let got =
                tokio::time::timeout(std::time::Duration::from_millis(300), shutdown.recv()).await;
            assert!(got.is_err(), "a hangup the caller ignored stopped the run");
        });
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut now);
        }
        assert_eq!(now.sa_sigaction, libc::SIG_IGN, "SIGHUP is still ignored");
    }

    #[test]
    fn a_hangup_stops_the_run_when_nobody_ignored_it() {
        if !crate::testsupport::runs_in_its_own_process(
            module_path!(),
            "a_hangup_stops_the_run_when_nobody_ignored_it",
        ) {
            return;
        }
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut shutdown = Shutdown::new().unwrap();
            unsafe {
                libc::kill(libc::getpid(), libc::SIGHUP);
            }
            let got =
                tokio::time::timeout(std::time::Duration::from_secs(10), shutdown.recv()).await;
            assert_eq!(got, Ok(Some(())));
        });
    }
}
