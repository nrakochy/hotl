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
