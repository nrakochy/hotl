//! `HelperKey`: the api-key-helper `KeySource`. Runs a user-configured
//! command via `sh -c`; trimmed stdout is the key. Caches the key; a lapsed
//! TTL makes the next `get()` re-run the command (passive — no timers);
//! `refresh()` re-runs unconditionally (the 401/403 path).
//!
//! The command comes only from config.toml / env — editor-written planes —
//! and runs as harness infrastructure (never model-initiated), outside the
//! tool sandbox. Stderr goes to the error string shown to the human, never
//! into model context.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use hotl_provider::key::{KeyError, KeySource};

const HELPER_TIMEOUT: Duration = Duration::from_secs(5);
const HELPER_STDOUT_CAP: usize = 64 * 1024;

pub(crate) struct HelperKey {
    command: String,
    ttl: Option<Duration>,
    timeout: Duration,
    cache: Mutex<Option<(String, Instant)>>,
    running: tokio::sync::Mutex<()>,
}

impl HelperKey {
    pub(crate) fn new(command: String, ttl: Option<Duration>) -> Self {
        Self {
            command,
            ttl,
            timeout: HELPER_TIMEOUT,
            cache: Mutex::new(None),
            running: tokio::sync::Mutex::new(()),
        }
    }

    #[cfg(test)]
    fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    async fn run_helper(&self) -> Result<String, KeyError> {
        // The resolved POSIX shell, not the literal name `sh`: on Windows there
        // is usually no `sh` on PATH, and spawning one by name would fail with
        // "program not found" — which reads as a broken helper rather than a
        // missing shell.
        let shell = hotl_tools::shell::resolve_shell().map_err(|why| {
            KeyError(format!(
                "api_key_helper `{}` needs a POSIX shell to run in, and none resolved: {why}",
                self.command
            ))
        })?;
        let clock = hotl_types::debug_log::clock();
        let out = self.run_and_wait(&shell.path).await;
        hotl_types::debug_log::waited(
            "key_helper",
            clock,
            matches!(&out, Ok(Ok(o)) if o.status.success()),
            || match &out {
                Err(_) => "timed out".into(),
                Ok(Err(_)) => "could not start".into(),
                Ok(Ok(o)) => o
                    .status
                    .code()
                    .map_or_else(|| "stopped by a signal".into(), |c| format!("exit {c}")),
            },
        );
        let out = out
            .map_err(|_| {
                KeyError(format!(
                    "api_key_helper `{}` timed out after {}s — it must print the key and exit quickly",
                    self.command,
                    self.timeout.as_secs()
                ))
            })?
            .map_err(|e| KeyError(format!("api_key_helper `{}` failed to start: {e}", self.command)))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let excerpt: String = stderr.trim().chars().take(200).collect();
            return Err(KeyError(format!(
                "api_key_helper `{}` exited with {}: {excerpt}",
                self.command, out.status
            )));
        }
        if out.stdout.len() > HELPER_STDOUT_CAP {
            return Err(KeyError(format!(
                "api_key_helper `{}` printed more than {HELPER_STDOUT_CAP} bytes — that is not a key",
                self.command
            )));
        }
        let key = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if key.is_empty() {
            return Err(KeyError(format!(
                "api_key_helper `{}` printed nothing on stdout — it must print the API key",
                self.command
            )));
        }
        Ok(key)
    }

    async fn run_and_wait(
        &self,
        shell: &std::path::Path,
    ) -> Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed> {
        let child = tokio::process::Command::new(shell)
            .arg("-c")
            .arg(&self.command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let child = match child {
            Ok(child) => child,
            Err(e) => return Ok(Err(e)),
        };
        hotl_types::debug_log::spawned("key_helper", child.id(), || "api_key_helper".into());
        tokio::time::timeout(self.timeout, child.wait_with_output()).await
    }

    fn cached_fresh(&self) -> Option<String> {
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let (key, at) = cache.as_ref()?;
        match self.ttl {
            Some(ttl) if at.elapsed() >= ttl => None,
            _ => Some(key.clone()),
        }
    }
}

impl KeySource for HelperKey {
    fn get(&self) -> BoxFuture<'_, Result<Option<String>, KeyError>> {
        Box::pin(async move {
            if let Some(key) = self.cached_fresh() {
                return Ok(Some(key));
            }
            let _running = self.running.lock().await;
            if let Some(key) = self.cached_fresh() {
                return Ok(Some(key));
            }
            let key = self.run_helper().await?;
            *self.cache.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((key.clone(), Instant::now()));
            Ok(Some(key))
        })
    }

    fn refresh(&self) -> BoxFuture<'_, Result<(), KeyError>> {
        Box::pin(async move {
            let key = self.run_helper().await?;
            *self.cache.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((key, Instant::now()));
            Ok(())
        })
    }

    fn refreshable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_provider::key::KeySource;

    /// Helper writing an invocation counter to a temp file, echoing key-N.
    fn counting_cmd(dir: &std::path::Path) -> String {
        let f = dir.join("count");
        format!(
            "c=$(cat {f} 2>/dev/null || echo 0); c=$((c+1)); echo $c > {f}; echo \"  key-$c \"",
            f = f.display().to_string().replace('\\', "/")
        )
    }

    #[hotl_test_macros::test]
    async fn stdout_is_trimmed_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let h = HelperKey::new(counting_cmd(dir.path()), None);
        assert_eq!(h.get().await.unwrap(), Some("key-1".into())); // trimmed
        assert_eq!(h.get().await.unwrap(), Some("key-1".into())); // cached, not re-run
    }

    #[hotl_test_macros::test]
    async fn ttl_lapse_reruns_helper() {
        let dir = tempfile::tempdir().unwrap();
        let h = HelperKey::new(counting_cmd(dir.path()), Some(std::time::Duration::ZERO));
        assert_eq!(h.get().await.unwrap(), Some("key-1".into()));
        assert_eq!(h.get().await.unwrap(), Some("key-2".into())); // ttl 0 = always stale
    }

    #[hotl_test_macros::test]
    async fn refresh_reruns_helper() {
        let dir = tempfile::tempdir().unwrap();
        let h = HelperKey::new(counting_cmd(dir.path()), None);
        assert_eq!(h.get().await.unwrap(), Some("key-1".into()));
        h.refresh().await.unwrap();
        assert_eq!(h.get().await.unwrap(), Some("key-2".into()));
        assert!(h.refreshable());
    }

    #[hotl_test_macros::test]
    async fn nonzero_exit_is_error_with_stderr_excerpt() {
        let h = HelperKey::new("echo broken-vault >&2; exit 3".into(), None);
        let e = h.get().await.unwrap_err();
        assert!(e.0.contains("exit"), "{}", e.0);
        assert!(e.0.contains("broken-vault"), "{}", e.0);
    }

    #[hotl_test_macros::test]
    async fn empty_stdout_is_error() {
        let e = HelperKey::new("true".into(), None).get().await.unwrap_err();
        assert!(e.0.contains("printed nothing"), "{}", e.0);
    }

    #[hotl_test_macros::test]
    async fn oversized_stdout_is_error() {
        let h = HelperKey::new("head -c 70000 /dev/zero | tr '\\0' 'a'".into(), None);
        let e = h.get().await.unwrap_err();
        assert!(e.0.contains("more than"), "{}", e.0);
    }

    #[hotl_test_macros::test]
    async fn concurrent_first_requests_run_the_helper_once() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = format!("sleep 0.3; {}", counting_cmd(dir.path()));
        let h = HelperKey::new(cmd, None);
        let (a, b, c) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(h.get(), h.get(), h.get())
        })
        .await
        .expect("three first requests finish within ten seconds");
        assert_eq!(a.unwrap(), Some("key-1".into()));
        assert_eq!(b.unwrap(), Some("key-1".into()));
        assert_eq!(c.unwrap(), Some("key-1".into()));
        let runs = std::fs::read_to_string(dir.path().join("count")).unwrap();
        assert_eq!(runs.trim(), "1");
    }

    #[hotl_test_macros::test]
    async fn a_key_helper_run_is_logged_without_its_command_or_key() {
        use hotl_types::debug_log::{capture, captured, Kind};
        assert!(capture());
        let h = HelperKey::new("sleep 0.1; echo key-for-the-log-test; exit 0".into(), None);
        assert_eq!(h.get().await.unwrap(), Some("key-for-the-log-test".into()));
        let waits = captured(Kind::Wait, "key_helper");
        assert!(
            waits.iter().any(|r| r["detail"] == "exit 0"
                && r["ok"] == true
                && r["ms"].as_u64().is_some_and(|ms| ms >= 80)),
            "{waits:?}"
        );
        let spawns = captured(Kind::Spawn, "key_helper");
        assert!(!spawns.is_empty(), "{spawns:?}");
        let all = format!("{waits:?}{spawns:?}");
        assert!(!all.contains("key-for-the-log-test"), "{all}");
        assert!(!all.contains("sleep"), "{all}");
    }

    #[hotl_test_macros::test]
    async fn timeout_kills_helper() {
        let h = HelperKey::new("sleep 30".into(), None)
            .with_timeout(std::time::Duration::from_millis(100));
        let e = h.get().await.unwrap_err();
        assert!(e.0.contains("timed out"), "{}", e.0);
    }

    #[hotl_test_macros::test]
    async fn a_poisoned_key_cache_still_gives_and_refreshes_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let h = HelperKey::new(counting_cmd(dir.path()), None);
        assert_eq!(h.get().await.unwrap(), Some("key-1".into()));
        std::thread::scope(|s| {
            let _ = s
                .spawn(|| {
                    let _held = h.cache.lock();
                    panic!("poison the key cache");
                })
                .join();
        });
        assert!(h.cache.is_poisoned());
        assert_eq!(h.get().await.unwrap(), Some("key-1".into()));
        h.refresh().await.unwrap();
        assert_eq!(h.get().await.unwrap(), Some("key-2".into()));
    }
}
