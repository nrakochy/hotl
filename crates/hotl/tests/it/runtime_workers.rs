use std::process::Stdio;
use std::time::Duration;

use hotl_testkit::fake_anthropic::{self as fake, FakeAnthropic, Script};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_turn_runs_with_three_workers() {
    let server = FakeAnthropic::start(Script::queue(vec![
        fake::text("answered by three workers").into()
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for sub in ["home", "xdg-config/hotl", "xdg-data", "xdg-runtime", "work"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::write(
        root.join("xdg-config/hotl/config.toml"),
        format!(
            "[provider]\nmodel = \"claude-workers\"\nbase_url = \"{}\"\n\n[behavior]\nsandbox = false\n",
            server.base_url()
        ),
    )
    .unwrap();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_hotl"));
    cmd.args(["-p", "hi"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_RUNTIME_DIR", root.join("xdg-runtime"))
        .env("ANTHROPIC_API_KEY", "sk-ant-test")
        .env("HOTL_CONCURRENCY_WORKER_THREADS", "3")
        .current_dir(root.join("work"))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    for key in ["SystemRoot", "SYSTEMDRIVE"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .expect("hotl -p finishes within two minutes")
        .expect("hotl runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("answered by three workers"),
        "{stdout}\n{stderr}"
    );
    assert_eq!(server.request_count(), 1, "{stderr}");
}

const WORKERS: &str = "main thread and 3 worker threads";
const ONE_THREAD: &str = "one thread";

fn runtime_cases() -> [(
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
); 3] {
    [
        ("nothing set", "", None, WORKERS),
        (
            "worker_threads = 0",
            "\n[concurrency]\nworker_threads = 0\n",
            None,
            ONE_THREAD,
        ),
        (
            "HOTL_CONCURRENCY_WORKER_THREADS=0",
            "",
            Some("0"),
            ONE_THREAD,
        ),
    ]
}

fn logged_home(base_url: &str, extra: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for sub in ["home", "xdg-config/hotl", "xdg-data", "xdg-runtime", "work"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::write(
        root.join("xdg-config/hotl/config.toml"),
        format!(
            "[provider]\nmodel = \"claude-workers\"\nbase_url = \"{base_url}\"\n\n[behavior]\nsandbox = false\n{extra}"
        ),
    )
    .unwrap();
    dir
}

fn logged_hotl(
    root: &std::path::Path,
    args: &[&str],
    workers: Option<&str>,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_hotl"));
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_RUNTIME_DIR", root.join("xdg-runtime"))
        .env("ANTHROPIC_API_KEY", "sk-ant-test")
        .env("HOTL_LOG", "1")
        .current_dir(root.join("work"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(n) = workers {
        cmd.env("HOTL_CONCURRENCY_WORKER_THREADS", n);
    }
    #[cfg(windows)]
    for key in ["SystemRoot", "SYSTEMDRIVE"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

fn runtime_notes(root: &std::path::Path) -> Vec<serde_json::Value> {
    let mut notes = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            notes.extend(
                text.lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .filter(|v| v["kind"] == "note" && v["name"] == "runtime"),
            );
        }
    }
    notes
}

async fn runtime_note_appears(root: &std::path::Path, what: &str) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(note) = runtime_notes(root).pop() {
                return note;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}: no runtime note in the debug log"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hotl_p_runs_on_three_workers_unless_told_one_thread() {
    for (case, extra, env, want) in runtime_cases() {
        let server = FakeAnthropic::start(Script::queue(vec![fake::text("answered").into()])).await;
        let dir = logged_home(server.base_url(), extra);
        let out = tokio::time::timeout(
            Duration::from_secs(120),
            logged_hotl(dir.path(), &["-p", "hi"], env).output(),
        )
        .await
        .expect("hotl -p finishes within two minutes")
        .expect("hotl runs");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{case}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let notes = runtime_notes(dir.path());
        assert_eq!(notes.len(), 1, "{case}: {notes:?}");
        assert_eq!(notes[0]["detail"], want, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hotl_acp_runs_on_three_workers_unless_told_one_thread() {
    for (case, extra, env, want) in runtime_cases() {
        let dir = logged_home("http://127.0.0.1:9", extra);
        let out = tokio::time::timeout(
            Duration::from_secs(120),
            logged_hotl(dir.path(), &["acp"], env).output(),
        )
        .await
        .expect("hotl acp ends when its input closes")
        .expect("hotl runs");
        let notes = runtime_notes(dir.path());
        assert_eq!(
            notes.len(),
            1,
            "{case}: {notes:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(notes[0]["detail"], want, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hotl_serve_runs_on_three_workers_unless_told_one_thread() {
    for (n, (case, extra, env, want)) in runtime_cases().into_iter().enumerate() {
        let dir = logged_home("http://127.0.0.1:9", extra);
        let id = format!("rt{}-{n}", std::process::id());
        let mut child = logged_hotl(dir.path(), &["serve", "--id", &id], env)
            .spawn()
            .expect("hotl serve starts");
        let note = runtime_note_appears(dir.path(), case).await;
        let _ = child.kill().await;
        assert_eq!(note["detail"], want, "{case}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hotl_bg_runs_on_three_workers_unless_told_one_thread() {
    for (case, extra, env, want) in runtime_cases() {
        let dir = logged_home("http://127.0.0.1:9", extra);
        let out = tokio::time::timeout(
            Duration::from_secs(120),
            logged_hotl(dir.path(), &["bg"], env).output(),
        )
        .await
        .expect("hotl bg returns")
        .expect("hotl runs");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{case}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let note = runtime_note_appears(dir.path(), case).await;
        if let Some(pid) = note["pid"].as_i64() {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        assert_eq!(note["detail"], want, "{case}");
    }
}
