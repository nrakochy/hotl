//! `hotl bg` — background a session as a **detached socket server** (the ACP
//! solution; no tmux). `hotl bg [prompt]` spawns a `hotl serve` process that
//! outlives your shell and listens on a unix socket, then prints the
//! `hotl attach` command to reach it. Detach/reattach is just connecting and
//! disconnecting the socket; permission asks park until you return.
//!
//! Not tmux, not a nested session — a real background process you attach to.

use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Detach the spawned server from this shell, so it outlives the launcher.
///
/// Unix: its own process group, so a shell's job-control signals stop at us.
/// Windows: `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`, which additionally
/// gives it no console at all — the launcher's console is about to go away and
/// a server holding a handle to it would die with the terminal window.
#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

const ID_ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
const ID_TRIES: usize = 3;
const POLL_STEP: Duration = Duration::from_millis(100);
const START_LIMIT: Duration = Duration::from_secs(10);
const STATUS_GRACE: Duration = Duration::from_secs(1);
const TAIL_LINES: usize = 20;

pub(crate) fn session_id() -> std::io::Result<String> {
    use hotl_platform::Entropy as _;
    let mut id = String::from("bg-");
    while id.len() < 9 {
        let bytes: [u8; 16] = hotl_platform::ENTROPY.token_bytes()?;
        for b in bytes.into_iter().filter(|b| *b < 252) {
            if id.len() < 9 {
                id.push(char::from(ID_ALPHABET[usize::from(b) % 36]));
            }
        }
    }
    Ok(id)
}

fn free_id(
    mut next: impl FnMut() -> std::io::Result<String>,
    is_live: impl Fn(&str) -> bool,
) -> Result<String, String> {
    for _ in 0..ID_TRIES {
        let id = next().map_err(|e| format!("cannot pick a session id: {e}"))?;
        if !is_live(&id) {
            return Ok(id);
        }
    }
    Err(format!(
        "every session id tried ({ID_TRIES}) was already in use by a live session"
    ))
}

fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

fn launch(mut cmd: Command, log: &Path) -> std::io::Result<Child> {
    let logfile = open_log(log).ok();
    cmd.stdin(Stdio::null())
        .stdout(
            logfile
                .as_ref()
                .and_then(|f| f.try_clone().ok())
                .map(Stdio::from)
                .unwrap_or_else(Stdio::null),
        )
        .stderr(logfile.map(Stdio::from).unwrap_or_else(Stdio::null));
    detach(&mut cmd);
    cmd.spawn()
}

struct Watch<'a> {
    is_live: &'a dyn Fn() -> bool,
    session: &'a dyn Fn() -> Option<String>,
    limit: Duration,
}

enum Start {
    Live,
    Exited(i32),
    Slow,
}

fn exit_code_of(code: Option<i32>) -> i32 {
    match code {
        Some(c) if (1..=125).contains(&c) => c,
        _ => 1,
    }
}

#[allow(clippy::disallowed_methods)]
fn wait_for_start(child: &mut Child, watch: &Watch) -> Start {
    let deadline = Instant::now() + watch.limit;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Start::Exited(exit_code_of(status.code()));
        }
        if (watch.is_live)() {
            return Start::Live;
        }
        if Instant::now() >= deadline {
            return Start::Slow;
        }
        std::thread::sleep(POLL_STEP);
    }
}

#[allow(clippy::disallowed_methods)]
fn stored_session(watch: &Watch) -> Option<String> {
    let deadline = Instant::now() + STATUS_GRACE;
    loop {
        if let Some(id) = (watch.session)() {
            return Some(id);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL_STEP);
    }
}

fn log_tail(log: &Path) -> String {
    let text = std::fs::read(log)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let from = lines.len().saturating_sub(TAIL_LINES);
    lines[from..].iter().map(|l| format!("{l}\n")).collect()
}

fn settle(
    child: &mut Child,
    id: &str,
    log: &Path,
    watch: &Watch,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match wait_for_start(child, watch) {
        Start::Live => {
            let mut text = format!("started background session {id}\n");
            if let Some(session) = stored_session(watch) {
                text.push_str(&format!("  session: {session}\n"));
            }
            text.push_str(&format!(
                "  attach:  hotl attach {id}\n  \
                 answer:  hotl approve {id}\n  \
                 stop:    type /stop while attached\n  \
                 log:     {}\n\
                 The session inherits this shell's provider env (HOTL_MODEL + key). \
                 Asks park until you attach and approve them.\n",
                log.display()
            ));
            let _ = out.write_all(text.as_bytes());
            0
        }
        Start::Exited(code) => {
            let _ = write!(
                err,
                "hotl bg: the background session did not start (exit {code}):\n{}log: {}\n",
                log_tail(log),
                log.display()
            );
            code
        }
        Start::Slow => {
            let _ = writeln!(
                err,
                "hotl bg: {id} is still starting — check with hotl attach, or read {}",
                log.display()
            );
            0
        }
    }
}

fn is_live(id: &str) -> bool {
    use hotl_platform::Ipc as _;
    hotl_platform::IPC.liveness(id) == hotl_platform::Liveness::Live
}

fn status_session(id: &str) -> Option<String> {
    let text = std::fs::read_to_string(crate::run_status::status_path(id)).ok()?;
    serde_json::from_str::<crate::run_status::RunStatus>(&text)
        .ok()
        .map(|s| s.session_id)
}

pub(crate) fn serve_command(
    exe: &std::path::Path,
    id: &str,
    prompt: Option<&str>,
    name: Option<&str>,
    worktree: Option<&crate::tui::WorktreeArg>,
    resume: Option<&str>,
) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("serve").arg("--id").arg(id);
    if let Some(p) = prompt {
        cmd.arg("--prompt").arg(p);
    }
    if let Some(n) = name {
        cmd.arg("--name").arg(n);
    }
    if let Some(w) = worktree {
        cmd.arg("--worktree").arg(w.wire());
    }
    if let Some(r) = resume {
        cmd.arg("--resume").arg(r);
    }
    cmd
}

/// `hotl bg [prompt]`: spawn a detached `hotl serve` and report how to attach.
/// `-w [name]` (0065) rides along as `--worktree <name|@derived>`.
pub(crate) fn bg_main(
    prompt: Option<&str>,
    name: Option<&str>,
    worktree: Option<&crate::tui::WorktreeArg>,
    resume: Option<&str>,
) -> i32 {
    let cfg = crate::config::Config::load_or_refuse(&crate::agent::paths::config_dir());
    if let Err(why) =
        crate::agent::rules_load::refuse_before_serving(&cfg, &hotl_platform::EnvSecrets)
    {
        eprintln!("hotl: {why}");
        return 1;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("hotl bg: cannot find the hotl binary: {e}");
            return 1;
        }
    };
    let id = match free_id(session_id, is_live) {
        Ok(id) => id,
        Err(why) => {
            eprintln!("hotl bg: {why}");
            return 1;
        }
    };
    let log = crate::session_server::run_dir().join(format!("{id}.log"));
    let cmd = serve_command(&exe, &id, prompt, name, worktree, resume);
    let mut child = match launch(cmd, &log) {
        Ok(child) => child,
        Err(e) => {
            eprintln!("hotl bg: could not start the background session: {e}");
            return 1;
        }
    };
    settle(
        &mut child,
        &id,
        &log,
        &Watch {
            is_live: &|| is_live(&id),
            session: &|| status_session(&id),
            limit: START_LIMIT,
        },
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_six_random_characters_and_differ() {
        let a = session_id().unwrap();
        let b = session_id().unwrap();
        for id in [&a, &b] {
            let tail = id.strip_prefix("bg-").expect("bg- prefix");
            assert_eq!(tail.len(), 6, "{id}");
            assert!(
                tail.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
                "{id}"
            );
        }
        assert_ne!(a, b);

        let tried = std::cell::Cell::new(0);
        let picked = free_id(
            || {
                tried.set(tried.get() + 1);
                session_id()
            },
            |_| tried.get() < 2,
        );
        assert!(picked.is_ok());
        assert_eq!(tried.get(), 2);
        assert!(free_id(session_id, |_| true)
            .unwrap_err()
            .contains("already in use"));
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_exits_early_is_reported_with_its_log_tail_and_code() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("bg-early1.log");
        let script = "i=1; while [ $i -le 25 ]; do echo line $i; i=$((i+1)); done; \
                      echo 'hotl: no API key' >&2; exit 1";
        let mut child = launch(shell(script), &log).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = settle(
            &mut child,
            "bg-early1",
            &log,
            &Watch {
                is_live: &|| false,
                session: &|| None,
                limit: Duration::from_secs(10),
            },
            &mut out,
            &mut err,
        );
        let err = String::from_utf8(err).unwrap();
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(
            err.starts_with("hotl bg: the background session did not start (exit 1):\n"),
            "{err}"
        );
        assert!(err.contains("hotl: no API key"), "{err}");
        assert!(err.contains("line 25"), "{err}");
        assert!(!err.contains("line 5\n"), "only the last 20 lines: {err}");
        assert!(err.ends_with(&format!("log: {}\n", log.display())), "{err}");
        assert_eq!(exit_code_of(Some(0)), 1);
        assert_eq!(exit_code_of(Some(3)), 3);
        assert_eq!(exit_code_of(Some(130)), 1);
        assert_eq!(exit_code_of(None), 1);
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_live_server_is_reported_with_both_ids() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("bg-live01.log");
        let mut child = launch(shell("sleep 5"), &log).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = settle(
            &mut child,
            "bg-live01",
            &log,
            &Watch {
                is_live: &|| true,
                session: &|| Some("01JSTORED".to_string()),
                limit: Duration::from_secs(10),
            },
            &mut out,
            &mut err,
        );
        let _ = child.kill();
        let _ = child.wait();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(
            out,
            format!(
                "started background session bg-live01\n  \
                 session: 01JSTORED\n  \
                 attach:  hotl attach bg-live01\n  \
                 answer:  hotl approve bg-live01\n  \
                 stop:    type /stop while attached\n  \
                 log:     {}\n\
                 The session inherits this shell's provider env (HOTL_MODEL + key). \
                 Asks park until you attach and approve them.\n",
                log.display()
            )
        );

        let mut child = launch(shell("sleep 5"), &log).unwrap();
        let mut out = Vec::new();
        settle(
            &mut child,
            "bg-live01",
            &log,
            &Watch {
                is_live: &|| true,
                session: &|| None,
                limit: Duration::from_secs(10),
            },
            &mut out,
            &mut Vec::new(),
        );
        let _ = child.kill();
        let _ = child.wait();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("session:"), "{out}");
        assert!(out.contains("attach:  hotl attach bg-live01"), "{out}");

        let mut child = launch(shell("sleep 5"), &log).unwrap();
        let mut err = Vec::new();
        let code = settle(
            &mut child,
            "bg-live01",
            &log,
            &Watch {
                is_live: &|| false,
                session: &|| None,
                limit: Duration::from_millis(300),
            },
            &mut Vec::new(),
            &mut err,
        );
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            format!(
                "hotl bg: bg-live01 is still starting — check with hotl attach, or read {}\n",
                log.display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_log_is_appended_not_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("run").join("bg-append.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "earlier\n").unwrap();
        let mut child = launch(shell("echo later; exit 2"), &log).unwrap();
        let code = settle(
            &mut child,
            "bg-append",
            &log,
            &Watch {
                is_live: &|| false,
                session: &|| None,
                limit: Duration::from_secs(10),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert_eq!(code, 2);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "earlier\nlater\n");
    }
}
