use hotl_types::permission::{is_legacy_plan_word, secret_read_grant_applies, PermissionMode};

#[test]
fn the_shell_end_moved_to_hotl_types_and_keeps_its_old_path() {
    let end: hotl_tools::user_shell::ShellEnd = hotl_types::ShellEnd::Exited(7);
    assert_eq!(end.label().as_deref(), Some("[exit 7]"));
    assert_eq!(
        hotl_types::ShellEnd::TimedOut.label().as_deref(),
        Some("[timed out after 120s]")
    );
    assert_eq!(
        hotl_tools::user_shell::USER_SHELL_TIMEOUT,
        hotl_types::USER_SHELL_TIMEOUT
    );
}

#[cfg(unix)]
#[test]
fn a_signal_death_names_its_signal_from_hotl_types() {
    assert_eq!(
        hotl_types::ShellEnd::Signaled(15).label().as_deref(),
        Some("[killed by SIGTERM]")
    );
    assert_eq!(hotl_types::signal_name(9), "SIGKILL");
    assert_eq!(hotl_types::signal_name(99), "signal 99");
}

#[test]
fn the_permission_words_moved_to_hotl_types_and_keep_their_old_paths() {
    let mode: hotl_tools::rules::PermissionMode = PermissionMode::from_str("auto").unwrap();
    assert_eq!(mode, PermissionMode::Bypass);
    assert_eq!(PermissionMode::DontAsk.as_str(), "dontask");
    assert!(PermissionMode::from_str("plan").is_none());
    assert!(is_legacy_plan_word(" PLAN "));
    assert!(hotl_tools::rules::is_legacy_plan_word("plan"));
    assert!(secret_read_grant_applies("bash [x]"));
    assert!(!hotl_tools::sandbox::secret_read_grant_applies(
        "bash [reads:open]"
    ));
}

#[test]
fn effort_and_tool_def_moved_to_hotl_types_and_keep_their_old_paths() {
    let e: hotl_tools::agents::Effort = "x-high".parse::<hotl_types::effort::Effort>().unwrap();
    assert_eq!(e, hotl_types::effort::Effort::XHigh);
    assert_eq!(
        hotl_types::effort::EFFORT_LEVELS,
        "low | medium | high | xhigh | max"
    );
    let def: hotl_types::ToolDef = hotl_types::ToolDef {
        name: "n".into(),
        description: "d".into(),
        input_schema: serde_json::json!({}),
    };
    assert_eq!(def.name, "n");
}

#[test]
fn the_text_estimator_moved_to_hotl_types_and_keeps_its_old_path() {
    let profile: hotl_context::tokens::TokenProfile =
        hotl_types::tokens::TokenProfile::CONSERVATIVE;
    assert_eq!(
        hotl_context::tokens::estimate_text_with("hello world", &profile),
        hotl_types::tokens::estimate_text_with("hello world", &profile)
    );
    assert_eq!(hotl_types::tokens::estimate_text("abcdef"), 2);
}
