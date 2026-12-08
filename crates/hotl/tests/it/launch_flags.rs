use std::process::Stdio;
use std::time::Duration;

use hotl_testkit::fake_anthropic::{self as fake, FakeAnthropic, Script};
use serde_json::json;

#[hotl_test_macros::test]
async fn plan_flag_reaches_the_rules_without_the_environment() {
    let server = FakeAnthropic::start(Script::queue(vec![
        fake::tool_use("w1", "write", json!({"path": "plan.txt", "content": "hi"})).into(),
        fake::text("stopped").into(),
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
            "[provider]\nmodel = \"claude-plan\"\nbase_url = \"{}\"\n\n[behavior]\nsandbox = false\n",
            server.base_url()
        ),
    )
    .unwrap();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_hotl"));
    cmd.args(["-p", "write plan.txt", "--plan"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_RUNTIME_DIR", root.join("xdg-runtime"))
        .env("ANTHROPIC_API_KEY", "sk-ant-test")
        .current_dir(root.join("work"))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    for key in ["SystemRoot", "SYSTEMDRIVE"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    assert!(
        !cmd.as_std().get_envs().any(|(k, _)| k == "HOTL_PLAN"),
        "the child must learn of --plan from its arguments alone"
    );
    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .expect("hotl -p finishes within two minutes")
        .expect("hotl runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("hotl: denied (headless): ") && stderr.contains("plan.txt"),
        "the write under --plan was not asked about:\n{stdout}\n{stderr}"
    );
    assert!(
        !root.join("work/plan.txt").exists(),
        "the write ran under --plan:\n{stdout}\n{stderr}"
    );
}
