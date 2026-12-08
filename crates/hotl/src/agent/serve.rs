use crate::acp::KeepSpec;
use crate::agent::paths::sessions_dir;
use crate::agent::provider_select::select_provider;
use crate::agent::scaffold::container::warm_sandbox_probe;
use crate::agent::scaffold::print_warnings;
use crate::agent::scaffold::scaffold;
use crate::agent::session::factory::acp_server_info;
use crate::agent::session::lineage::load_lineage;
use crate::agent::session::lineage::Resumed;
use crate::agent::session_open;
use hotl_platform::EnvSecrets;
use std::path::PathBuf;
use std::sync::Arc;

/// `hotl serve --id <id> [--prompt <p>]`: build a session and host it on a
/// unix socket for `hotl attach` (the detached-session server behind `hotl bg`).
pub(crate) async fn serve_main(
    id: String,
    prompt: Option<String>,
    name: Option<String>,
    worktree: Option<crate::tui::WorktreeArg>,
    resume: Option<String>,
    loaded: Result<crate::config::Config, crate::config::ConfigError>,
) -> i32 {
    let cfg = crate::config::Config::or_refuse(loaded);
    warm_sandbox_probe(&cfg);
    let run = hotl_platform::Ipc::liveness(&hotl_platform::IPC, &id);
    let (mut served, _lease) =
        match serve_start(&id, name, worktree, resume.as_deref(), run, cfg).await {
            Ok(opened) => opened,
            Err((code, msg)) => {
                eprintln!("hotl serve: {msg}");
                return code;
            }
        };
    if resume.is_some() {
        served.handle.continue_turn().await;
    }
    served.prompt = prompt;
    crate::session_server::serve(served).await
}

async fn serve_start(
    id: &str,
    name: Option<String>,
    worktree: Option<crate::tui::WorktreeArg>,
    resume: Option<&str>,
    run: hotl_platform::Liveness,
    cfg: crate::config::Config,
) -> Result<
    (
        crate::session_server::Served,
        Option<hotl_store::worktree::Leased>,
    ),
    (i32, String),
> {
    if let Some(refused) = crate::session_server::refuse_live_run(id, run) {
        return Err(refused);
    }
    let live = match resume {
        Some(_) => crate::run_status::read_live(),
        None => Vec::new(),
    };
    serve_open(id, name, worktree, resume, &live, cfg).await
}

pub(crate) fn running_as(
    session_id: &str,
    live: &[crate::run_status::RunStatus],
) -> Option<String> {
    live.iter()
        .find(|status| status.session_id == session_id)
        .map(|status| status.run_id.clone())
}

async fn serve_open(
    id: &str,
    name: Option<String>,
    worktree: Option<crate::tui::WorktreeArg>,
    resume: Option<&str>,
    live: &[crate::run_status::RunStatus],
    cfg: crate::config::Config,
) -> Result<
    (
        crate::session_server::Served,
        Option<hotl_store::worktree::Leased>,
    ),
    (i32, String),
> {
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (lineage, worktree) = match resume {
        Some(asked) => (Some(serve_lineage(asked, live)?), None),
        None => (None, worktree),
    };
    if let Some(arg) = &worktree {
        if let Err(e) = hotl_store::worktree::SessionWorktree::precheck(&here, arg.name()) {
            return Err((2, e.to_string()));
        }
    }
    let resumed = lineage.is_some();
    let secrets = EnvSecrets;
    let cfg = Arc::new(cfg);
    let (provider, model, key_source, provider_warnings) =
        select_provider(&cfg, &secrets).map_err(|msg| (1, msg))?;
    provider.arm().detach();
    let mut scaffold = scaffold(
        provider,
        model,
        &secrets,
        &cfg,
        key_source,
        provider_warnings,
    )
    .await
    .map_err(|msg| (1, msg))?;
    let mut warnings = std::mem::take(&mut scaffold.warnings);
    let info = acp_server_info(&scaffold, &cfg, true, &mut warnings);
    print_warnings(&warnings);
    let (scaffold, opened) = session_open::open_off_thread(scaffold, cfg, move |store| {
        session_open::serve_spec(name, worktree, lineage, here, store)
    })
    .await;
    let opened = opened.map_err(|e| (e.exit_code(), String::from(e)))?;
    print_warnings(&opened.session.warnings);
    print_warnings(&opened.session.mcp_warnings);
    let effort = Some(crate::acp_map::effort_wire(&opened.session));
    let cwd = opened.root.unwrap_or_else(|| scaffold.cwd.clone());
    let crate::acp::SessionOpen {
        handle,
        lease,
        name,
        mode,
        plan,
        model,
        session_id,
        ..
    } = opened.session;
    let (open, lease) = if resumed {
        let open = crate::acp::HostedOpen {
            mode,
            plan,
            model,
            store_id: session_id.clone(),
            lease,
        };
        (Some(open), None)
    } else {
        (None, lease)
    };
    Ok((
        crate::session_server::Served {
            session_id: id.to_string(),
            stored_session_id: session_id,
            name,
            info,
            cwd,
            effort,
            handle,
            prompt: None,
            ask_expiry: scaffold.config.ask_expiry,
            client_write_timeout: crate::session_server::CLIENT_WRITE_TIMEOUT,
            open,
        },
        lease,
    ))
}

fn serve_lineage(
    asked: &str,
    live: &[crate::run_status::RunStatus],
) -> Result<Resumed, (i32, String)> {
    let dir = sessions_dir();
    if !crate::acp::stored_session(&dir, asked) {
        return Err((1, format!("no stored session `{asked}`")));
    }
    let session_id = hotl_store::newest_continuation(&dir, asked);
    if let Some(run_id) = running_as(&session_id, live) {
        return Err((
            1,
            format!("session {asked} is already running as {run_id} — attach to it instead"),
        ));
    }
    load_lineage(&dir, &session_id, KeepSpec::All).map_err(|e| (1, e))
}

#[cfg(test)]
mod serve_open_tests {
    use super::*;
    use crate::agent::paths::config_dir;
    use crate::agent::paths::sessions_dir;
    use crate::run_status::{RunState, RunStatus};
    use crate::testsupport::runs_in_its_own_process;
    use hotl_provider_anthropic::DEFAULT_MODEL;
    use hotl_store::Masker;
    use hotl_store::SessionLog;
    use hotl_types::{EntryPayload, Item};

    fn stored_with_one_turn(extra: &[EntryPayload]) -> String {
        let dir = sessions_dir();
        let mut log = SessionLog::create(&dir, DEFAULT_MODEL, None, Masker::empty(), 1).unwrap();
        for item in [
            Item::User {
                text: "what is in the box".into(),
                synthetic: None,
                images: Vec::new(),
            },
            Item::Assistant {
                blocks: vec![serde_json::json!({"type":"text","text":"a stored answer"})],
                model: None,
            },
        ] {
            log.append(&EntryPayload::Item { item }, 2).unwrap();
        }
        for payload in extra {
            log.append(payload, 3).unwrap();
        }
        log.session_id.clone()
    }

    fn logs_in_store() -> usize {
        hotl_store::list_sessions(&sessions_dir()).len()
    }

    fn live(run_id: &str, session_id: String) -> RunStatus {
        RunStatus {
            run_id: run_id.into(),
            session_id,
            pid: std::process::id(),
            cwd: std::env::temp_dir(),
            name: None,
            version: env!("CARGO_PKG_VERSION").into(),
            started_at_ms: 1,
            state: RunState::Idle,
        }
    }

    fn hosting(served: crate::session_server::Served) -> crate::acp::Connection {
        crate::acp::Connection::hosting(
            crate::acp::Writer::new(tokio::io::sink()),
            served.info,
            crate::acp::Hosted {
                handle: served.handle,
                session_id: served.session_id,
                cwd: served.cwd,
                effort: served.effort,
                caps: crate::session_server::detached_caps(),
                signal: None,
                open: served.open,
            },
        )
    }

    fn plan_option(result: &serde_json::Value) -> serde_json::Value {
        result["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "plan")
            .unwrap()["currentValue"]
            .clone()
    }

    fn test_config() -> crate::config::Config {
        crate::config::Config::load(&config_dir()).unwrap()
    }

    async fn opened(resume: Option<&str>) -> crate::session_server::Served {
        match serve_open("run-1", None, None, resume, &[], test_config()).await {
            Ok((served, _lease)) => served,
            Err((code, msg)) => panic!("{code}: {msg}"),
        }
    }

    #[hotl_test_macros::test]
    async fn a_resumed_serve_continues_the_stored_session() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_resumed_serve_continues_the_stored_session",
        ) {
            return;
        }
        let old = stored_with_one_turn(&[]);
        let served = opened(Some(&old)).await;
        assert_ne!(served.stored_session_id, old);
        let head = hotl_store::log_head(
            &sessions_dir().join(format!("{}.jsonl", served.stored_session_id)),
        )
        .unwrap();
        assert_eq!(head.parent.as_deref(), Some(old.as_str()));
        let mut head = served.handle.head();
        let snapshot = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            head.wait_for(|h| !h.snapshot().durable.is_empty()),
        )
        .await
        .expect("the session publishes its starting history")
        .unwrap()
        .snapshot();
        assert!(
            snapshot.durable.iter().any(|item| matches!(
                item.as_ref(),
                Item::Assistant { blocks, .. }
                    if blocks.iter().any(|b| b["text"] == "a stored answer")
            )),
            "{:?}",
            snapshot.durable
        );
    }

    #[hotl_test_macros::test]
    async fn a_resume_of_an_unknown_id_fails_with_exit_1() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_resume_of_an_unknown_id_fails_with_exit_1",
        ) {
            return;
        }
        let before = logs_in_store();
        let err = serve_open(
            "run-1",
            None,
            None,
            Some("01NOSUCHSESSION"),
            &[],
            test_config(),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err, (1, "no stored session `01NOSUCHSESSION`".to_string()));
        assert_eq!(logs_in_store(), before);
    }

    #[hotl_test_macros::test]
    async fn a_resume_of_a_session_running_elsewhere_is_refused() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_resume_of_a_session_running_elsewhere_is_refused",
        ) {
            return;
        }
        let old = stored_with_one_turn(&[]);
        let first = opened(Some(&old)).await;
        let newest = hotl_store::newest_continuation(&sessions_dir(), &old);
        assert_eq!(newest, first.stored_session_id);
        let before = logs_in_store();
        let err = serve_open(
            "run-2",
            None,
            None,
            Some(&old),
            &[live("bg-42", newest)],
            test_config(),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(
            err,
            (
                1,
                format!("session {old} is already running as bg-42 — attach to it instead")
            )
        );
        assert_eq!(logs_in_store(), before, "a refusal writes no new log");
    }

    #[hotl_test_macros::test]
    async fn a_live_run_id_is_refused_before_anything_is_written() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_live_run_id_is_refused_before_anything_is_written",
        ) {
            return;
        }
        let old = stored_with_one_turn(&[]);
        let before = logs_in_store();
        for resume in [None, Some(old.as_str())] {
            let err = serve_start(
                "bg-live",
                None,
                None,
                resume,
                hotl_platform::Liveness::Live,
                test_config(),
            )
            .await
            .err()
            .unwrap();
            assert_eq!(
                err,
                (1, "session `bg-live` is already running".to_string()),
                "{resume:?}"
            );
            assert_eq!(
                logs_in_store(),
                before,
                "a refusal writes no log: {resume:?}"
            );
        }
    }

    #[hotl_test_macros::test]
    async fn a_resumed_serve_reports_the_mode_and_plan_it_inherited() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_resumed_serve_reports_the_mode_and_plan_it_inherited",
        ) {
            return;
        }
        let old = stored_with_one_turn(&[
            EntryPayload::ModeSet {
                mode: "dontask".into(),
            },
            EntryPayload::PlanSet { on: true },
        ]);
        let served = opened(Some(&old)).await;
        assert_ne!(served.info.default_mode, "dontask");
        assert!(!served.info.default_plan);
        let result = hosting(served).resume_result();
        assert_eq!(result["modes"]["currentModeId"], "dontask");
        assert_eq!(plan_option(&result), true);
    }

    #[hotl_test_macros::test]
    async fn a_fresh_serve_still_reports_the_defaults() {
        if !runs_in_its_own_process(module_path!(), "a_fresh_serve_still_reports_the_defaults") {
            return;
        }
        let served = opened(None).await;
        assert!(served.open.is_none());
        let default_mode = served.info.default_mode.clone();
        let default_plan = served.info.default_plan;
        let result = hosting(served).resume_result();
        assert_eq!(result["modes"]["currentModeId"], default_mode.as_str());
        assert_eq!(plan_option(&result), default_plan);
    }
}
