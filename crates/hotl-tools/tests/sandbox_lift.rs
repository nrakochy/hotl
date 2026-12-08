#![cfg(unix)]

use hotl_tools::net::EgressState;
use hotl_tools::sandbox::{self, FileToolsMode, ReadDeny, SandboxExtras, SandboxStatus};

async fn output(mut cmd: tokio::process::Command) -> std::process::Output {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
        .await
        .expect("the child must exit within 30 s")
        .expect("spawn")
}

async fn run(script: &str, status: &SandboxStatus) -> std::process::Output {
    output(sandbox::build_command(script, status, &EgressState::Open)).await
}

#[hotl_test_macros::test]
async fn a_lifted_file_reads_through_the_real_spawn_path_and_its_sibling_does_not() {
    let base = sandbox::probe_dir().expect("a dir outside the floor");
    let secrets = base.join(format!("hotl-lift-secrets-{}", std::process::id()));
    std::fs::create_dir_all(&secrets).unwrap();
    let secrets = dunce::canonicalize(&secrets).unwrap();
    let lifted = secrets.join("known_hosts");
    let sibling = secrets.join("id_ed25519");
    const CANARY: &str = "hotl-lift-canary-4b7e";
    std::fs::write(&lifted, CANARY).unwrap();
    std::fs::write(&sibling, CANARY).unwrap();

    sandbox::init_extras(SandboxExtras {
        writable: Vec::new(),
        writable_files: Vec::new(),
        file_tools: FileToolsMode::Workspace,
        read_deny: ReadDeny {
            always: Vec::new(),
            secrets: vec![secrets.clone()],
            rules: Vec::new(),
            lifted: vec![lifted.clone()],
        },
        pass_env: Vec::new(),
    });

    let status = sandbox::probe();
    let SandboxStatus::Enforced(_) = &status else {
        std::fs::remove_dir_all(&secrets).ok();
        if std::env::var("HOTL_SANDBOX_TESTS").as_deref() == Ok("required") {
            panic!("HOTL_SANDBOX_TESTS=required but the sandbox is {status:?}");
        }
        assert!(!matches!(status, SandboxStatus::Enforced(_)));
        return;
    };

    let read = run(&format!("cat {}", lifted.display()), &status).await;
    let denied = run(&format!("cat {}", sibling.display()), &status).await;
    std::fs::remove_dir_all(&secrets).ok();

    assert!(
        read.status.success() && String::from_utf8_lossy(&read.stdout).contains(CANARY),
        "the lifted file must read from a sandboxed child: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert!(
        !denied.status.success(),
        "a file beside the lifted one must stay unreadable"
    );
    assert!(
        !String::from_utf8_lossy(&denied.stdout).contains(CANARY),
        "the sibling's contents leaked"
    );
}
