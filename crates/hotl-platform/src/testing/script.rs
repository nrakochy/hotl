use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub fn write_runnable(path: &Path, body: &str) {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("sh starts");
    let mut stdin = writer.stdin.take().expect("stdin is piped");
    stdin
        .write_all(body.as_bytes())
        .expect("the script is sent");
    drop(stdin);
    let status = super::wait::value_blocking("the script writer to exit", || {
        writer.try_wait().expect("the script writer is waited on")
    });
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}
