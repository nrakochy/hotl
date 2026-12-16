//! Cross-platform primitives the containment tests need.
//!
//! Symlinks are the whole point: the guard's job is refusing them, so a suite
//! that could only *create* them on Unix would leave the Windows reparse-point
//! refusals — the ones with the junction trap in them — untested. This makes
//! the same test body run on both.

use std::path::Path;

/// Create a symlink, or return `false` if this platform will not let us.
///
/// Windows needs Developer Mode or `SeCreateSymbolicLinkPrivilege`, so a stock
/// developer machine may refuse. A test that gets `false` must **skip**, not
/// fail: the refusal says nothing about the code under test. Callers use
/// [`symlink_or_skip`], which makes that explicit at the call site.
pub(crate) fn try_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        // Windows takes the link kind up front and gets it wrong in a way that
        // matters: a file symlink pointing at a directory does not resolve.
        let is_dir = std::fs::metadata(target).is_ok_and(|m| m.is_dir());
        if is_dir {
            std::os::windows::fs::symlink_dir(target, link).is_ok()
        } else {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
    }
}

/// `try_symlink`, with the skip spelled out.
///
/// Returns `false` when the test should return early. The macro form would hide
/// which tests can silently do nothing; this way `grep` finds them.
macro_rules! symlink_or_skip {
    ($target:expr, $link:expr) => {
        if !crate::testsupport::try_symlink($target.as_ref(), $link.as_ref()) {
            // No symlink privilege (stock Windows without Developer Mode).
            // The guard's refusal is what is under test, and we cannot build
            // the thing to refuse.
            return;
        }
    };
}

pub(crate) use symlink_or_skip;

pub(crate) fn runs_in_its_own_process(module: &str, test: &str) -> bool {
    own_process_output(module, test).is_none()
}

#[allow(clippy::disallowed_methods)]
pub(crate) fn own_process_output(module: &str, test: &str) -> Option<std::process::Output> {
    hotl_testkit::own_process_output_with(module, test, |command| {
        command
            .env("HOTL_MODEL", hotl_provider_anthropic::DEFAULT_MODEL)
            .env("ANTHROPIC_API_KEY", "test-key")
            .env("HOTL_PROVIDER_BASE_URL", "http://127.0.0.1:9")
            .env("HOTL_SANDBOX", "off")
            .env_remove("HOTL_ANTHROPIC_BASE_URL")
            .env_remove("HOTL_PROVIDER_AUTH")
            .env_remove("HOTL_PERMISSIONS")
            .env_remove("HOTL_PLAN");
    })
}

/// The guard is the child store: keep it alive for the whole test, or the
/// session log outlives its directory (absolute-path tempdir, 0030 lesson).
pub(crate) fn test_child_builder() -> (
    crate::agent::session::child_builder::HotlChildBuilder,
    tempfile::TempDir,
) {
    let store = tempfile::tempdir().unwrap();
    let cb = crate::agent::session::child_builder::HotlChildBuilder {
        hooks: None,
        parent_scope: hotl_tools::agents::ToolScope::All,
        provider: std::sync::Arc::new(hotl_provider::ScriptedProvider::new(vec![])),
        clock: std::sync::Arc::new(hotl_platform::SystemClock),
        config: hotl_engine::EngineConfig::default(),
        cwd: store.path().to_path_buf(),
        system: "parent system prompt".into(),
        model: "parent-model".into(),
        sandbox_enforced: false,
        initial_helper_key: None,
        default_isolation: hotl_tools::agents::Isolation::None,
        review_model: None,
        depth: 1,
        max_depth: 1,
        actor: hotl_engine::hooks::ACTOR_MAIN.to_string(),
        parent_session: String::new(),
        nested: false,
        deps: std::sync::Arc::new(crate::agent::scaffold::ProcessDeps {
            rules: std::sync::Arc::new(hotl_tools::rules::Rules::default()),
            sessions_dir: store.path().to_path_buf(),
            concurrency: Default::default(),
            prefix_stagger: std::time::Duration::ZERO,
            child_deadlines: (0, 0),
            include_claude: false,
            config_dir: tempfile::tempdir().unwrap().keep(),
            data_dir: tempfile::tempdir().unwrap().keep(),
            hook_settings: crate::agent::session::wiring::HookSettings::default(),
            line_numbers: hotl_tools::LineNumbers::default(),
        }),
        network_session: None,
    };
    (cb, store)
}
