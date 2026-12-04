//! End-to-end proof of the `[sandbox].writable` widening through the real
//! process-global path: `init_extras` → `probe()` → `build_command`. Its own
//! test binary because `EXTRAS` and the probe verdict are process-wide
//! (set-once / memoized), so no other test may share the process — and a
//! single test fn, so nothing races the init-before-probe ordering the
//! production wiring promises.

use hotl_tools::net::EgressState;
use hotl_tools::sandbox::{self, FileToolsMode, SandboxExtras, SandboxStatus};

#[tokio::test]
async fn configured_extras_widen_the_floor_and_keep_the_probe_sound() {
    // An extra outside the default floor (a tempdir would sit under TMPDIR,
    // which is already writable — vacuous). $HOME is the documented probe
    // candidate, so a subdir of it is guaranteed outside cwd/TMPDIR here.
    // `HOME` is unset on Windows; the seam knows to try `USERPROFILE`.
    let home = {
        use hotl_platform::KnownPaths as _;
        hotl_platform::KNOWN_PATHS.home().expect("a home directory")
    };
    let extra = home.join(format!(".hotl-extras-itest-{}", std::process::id()));
    std::fs::create_dir_all(&extra).unwrap();
    let file = home.join(format!(".hotl-extras-file-itest-{}", std::process::id()));
    let file_sibling = home.join(format!(".hotl-extras-file-sibling-{}", std::process::id()));
    std::fs::write(&file, "old\n").unwrap();
    std::fs::write(&file_sibling, "old\n").unwrap();
    let file = std::fs::canonicalize(&file).unwrap();
    let files_on = cfg!(unix);

    sandbox::init_extras(SandboxExtras {
        writable: vec![extra.clone()],
        writable_files: if files_on {
            vec![file.clone()]
        } else {
            Vec::new()
        },
        file_tools: FileToolsMode::Workspace,
        // The read-carve has its own integration binary (`sandbox_read_carve`);
        // an empty set here keeps this test about the write widening alone.
        read_deny: sandbox::ReadDeny::default(),
        pass_env: Vec::new(),
    });

    let status = sandbox::probe();
    let SandboxStatus::Enforced(_) = &status else {
        // No floor on this host: the widening has nothing to widen. The
        // verdict/host agreement is sandbox_probe.rs's job; here only assert
        // the probe still fails loudly rather than certifying nonsense.
        std::fs::remove_dir_all(&extra).ok();
        std::fs::remove_file(&file).ok();
        std::fs::remove_file(&file_sibling).ok();
        if std::env::var("HOTL_SANDBOX_TESTS").as_deref() == Ok("required") {
            panic!("HOTL_SANDBOX_TESTS=required but the sandbox is {status:?}");
        }
        assert!(!matches!(status, SandboxStatus::Enforced(_)));
        return;
    };

    // The probe's positive control must have avoided the configured extra —
    // a target inside it would "prove" confinement that was never tested.
    let probe_dir = sandbox::probe_dir().expect("a probe dir outside the widened floor");
    assert!(
        !probe_dir.starts_with(&extra),
        "probe target {} sits inside the configured extra {}",
        probe_dir.display(),
        extra.display()
    );
    assert_ne!(probe_dir, file, "the probe target is the listed file");

    // A write under the extra is allowed, through the real spawn path.
    let inside = extra.join("cache-file");
    let ok = sandbox::build_command(
        &format!("echo x > {}", inside.display()),
        &status,
        &EgressState::Open,
    )
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .output()
    .await
    .expect("spawn");
    let landed = std::fs::read_to_string(&inside).unwrap_or_default();

    // A write beside the extra (outside every root) still fails, and leaves
    // nothing on disk.
    let outside = home.join(format!(".hotl-extras-denied-{}", std::process::id()));
    let denied = sandbox::build_command(
        &format!("echo x > {}", outside.display()),
        &status,
        &EgressState::Open,
    )
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .output()
    .await
    .expect("spawn");
    let leaked = outside.exists();
    let appended = sandbox::build_command(
        &format!("echo x >> {}", file.display()),
        &status,
        &EgressState::Open,
    )
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .output()
    .await
    .expect("spawn");
    let file_after = std::fs::read_to_string(&file).unwrap_or_default();
    let beside = sandbox::build_command(
        &format!("echo x >> {}", file_sibling.display()),
        &status,
        &EgressState::Open,
    )
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .output()
    .await
    .expect("spawn");
    let sibling_after = std::fs::read_to_string(&file_sibling).unwrap_or_default();
    std::fs::remove_file(&file).ok();
    std::fs::remove_file(&file_sibling).ok();
    if leaked {
        std::fs::remove_file(&outside).ok();
    }
    std::fs::remove_dir_all(&extra).ok();

    assert!(
        ok.status.success(),
        "write under the configured extra must be allowed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(landed.trim(), "x");
    assert!(
        !denied.status.success(),
        "write outside the widened floor must still be denied"
    );
    assert!(!leaked, "no file may land outside the widened floor");
    if files_on {
        assert!(
            appended.status.success(),
            "append to the listed file must be allowed: {}",
            String::from_utf8_lossy(&appended.stderr)
        );
        assert_eq!(file_after, "old\nx\n");
    }
    assert!(
        !beside.status.success(),
        "append to a file beside the listed file must be denied"
    );
    assert_eq!(sibling_after, "old\n");
}
