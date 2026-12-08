use hotl_engine::{EngineConfig, Outcome};
use hotl_provider::ScriptedProvider;
use hotl_testkit::Harness;
use serde_json::json;

use crate::engine_support::cfg;

fn bypass_rules() -> hotl_tools::rules::Rules {
    hotl_tools::rules::Rules::default().with_mode(hotl_tools::rules::PermissionMode::Bypass)
}

/// True when `hotl-tools` was compiled `security-enforced`, the build where
/// `Bypass` cannot exist at runtime — `bypass_rules()` above comes back as
/// `Ask`, so a "runs without asking" premise is **void**, not violated.
///
/// A runtime check rather than `#[cfg(not(feature = ...))]`: this crate has
/// no `security-enforced` feature of its own, so a `cfg` here is always
/// false — while `cargo test --workspace --all-features` turns hotl-tools'
/// on through feature unification.
fn bypass_unavailable() -> bool {
    hotl_tools::rules::enforced_build()
}

#[hotl_test_macros::test]
async fn bypass_mode_runs_mutating_calls_without_asking() {
    if bypass_unavailable() {
        return;
    }
    // write (not bash): the harness runs unsandboxed, and auto mode
    // deliberately excludes unsandboxed bash — covered by rules tests.
    //
    // The target must be *inside* the working directory: a write outside
    // it is a protected ask that deliberately outranks `mode=auto` (the
    // sandbox write-confinement floor does not cover it), and this test is
    // about the auto tier silencing an *ordinary* call. A scratch dir
    // created inside the process cwd is both in-tree and self-cleaning, so
    // the write still never leaves a stray file behind.
    let mut h = Harness::with_rules(Vec::new(), cfg(), bypass_rules());
    let scratch = tempfile::TempDir::new_in(".").expect("scratch dir");
    let note = format!(
        "{}/notes.txt",
        scratch.path().file_name().unwrap().to_str().unwrap()
    );
    h.provider.push_script(ScriptedProvider::tool_call(
        "t1",
        "write",
        json!({"path": note, "content": "x"}),
    ));
    h.provider
        .push_script(ScriptedProvider::text_reply("ran silently"));
    let outcome = h.prompt_and_wait("write the note").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "ran silently".into()
        }
    );
    // No ask fired; the transcript shows who silenced it.
    assert!(
        !h.seen.iter().any(|e| e.starts_with("Ask(")),
        "events: {:?}",
        h.seen
    );
    assert!(scratch.path().join("notes.txt").exists(), "write ran");
    assert!(
        h.seen.iter().any(|e| e.contains("permissions.mode=bypass")),
        "events: {:?}",
        h.seen
    );
}

#[hotl_test_macros::test]
async fn bypass_protected_write_flags_instead_of_asking() {
    if bypass_unavailable() {
        return;
    }
    // In-root execute-later write (0036): runs with a ⚑ flag, never a
    // prompt. Same in-tree scratch-dir shape as the ordinary-write test.
    let mut h = Harness::with_rules(Vec::new(), cfg(), bypass_rules());
    let scratch = tempfile::TempDir::new_in(".").expect("scratch dir");
    let makefile = format!(
        "{}/Makefile",
        scratch.path().file_name().unwrap().to_str().unwrap()
    );
    h.provider.push_script(ScriptedProvider::tool_call(
        "t1",
        "write",
        json!({"path": makefile, "content": "all:\n"}),
    ));
    h.provider.push_script(ScriptedProvider::text_reply("done"));
    h.prompt_and_wait("write the makefile").await;
    assert!(
        !h.seen.iter().any(|e| e.starts_with("Ask(")),
        "bypass must not prompt for a protected write: {:?}",
        h.seen
    );
    assert!(
        h.seen.iter().any(|e| e.contains("denied=false")),
        "the flag must replace the ask: {:?}",
        h.seen
    );
    assert!(
        scratch.path().join("Makefile").exists(),
        "the flagged write must actually run"
    );
}

#[hotl_test_macros::test]
async fn bypass_outside_write_is_flag_refused() {
    if bypass_unavailable() {
        return;
    }
    // Outside the session root (0036): refused with a ⚑ flag, never a
    // prompt — the file tools stop being looser than the kernel on
    // outside writes. The harness tempdir is outside the process cwd.
    let mut h = Harness::with_rules(Vec::new(), cfg(), bypass_rules());
    let outside = h.dir().join("outside-probe.txt");
    h.provider.push_script(ScriptedProvider::tool_call(
        "t1",
        "write",
        json!({"path": outside.to_str().unwrap(), "content": "x"}),
    ));
    h.provider.push_script(ScriptedProvider::text_reply("done"));
    h.prompt_and_wait("write outside").await;
    assert!(
        !h.seen.iter().any(|e| e.starts_with("Ask(")),
        "bypass must not prompt for an outside write: {:?}",
        h.seen
    );
    assert!(
        h.seen.iter().any(|e| e.contains("denied=true")),
        "the refusal must be flagged: {:?}",
        h.seen
    );
    assert!(!outside.exists(), "a flag-refused write must not land");
}

#[hotl_test_macros::test]
async fn auto_mode_doom_loop_stops_without_asking() {
    if bypass_unavailable() {
        return;
    }
    // A *relative* path: `read` is only unprompted inside the working
    // directory, and an absolute one is a protected ask that deliberately
    // outranks `mode=auto`. This test is about auto mode not asking for an
    // ordinary call, so the call has to be an ordinary one.
    let scripts: Vec<_> = (0..5)
        .map(|_| ScriptedProvider::tool_call("t", "read", json!({"path": "same"})))
        .collect();
    let mut h = Harness::with_rules(
        scripts,
        EngineConfig {
            max_turns: 10,
            ..Default::default()
        },
        bypass_rules(),
    );
    let outcome = h.prompt_and_wait("go").await;
    assert!(
        matches!(outcome, Outcome::DoomLoop { .. }),
        "got {outcome:?}"
    );
    assert!(
        !h.seen.iter().any(|e| e.starts_with("Ask(")),
        "no human to ask in auto: {:?}",
        h.seen
    );
}
