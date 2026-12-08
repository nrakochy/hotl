use crate::acp::KeepSpec;
use crate::agent::engine_config::model_resolver;
use crate::agent::paths::config_dir;
use crate::agent::paths::sessions_dir;
use crate::agent::provider_select::select_provider_typed;
use crate::agent::provider_select::PlaceholderKeys;
use crate::agent::provider_select::SelectError;
use crate::agent::scaffold::container::warm_sandbox_probe;
use crate::agent::scaffold::print_warnings;
use crate::agent::scaffold::scaffold;
use crate::agent::scaffold::Scaffold;
use crate::agent::session::lineage::load_lineage;
use crate::agent::session::lineage::LogHome;
use crate::agent::session_open;
use hotl_platform::EnvSecrets;
use hotl_platform::SecretStore;
use std::sync::Arc;

/// `hotl acp`: serve the ACP JSON-RPC protocol over stdio (M4). Wires the
/// real engine deps into a session factory and hands the streams to the
/// protocol loop. One connection, one process (process-per-session).
pub(crate) async fn acp_main(
    loaded: Result<crate::config::Config, crate::config::ConfigError>,
) -> i32 {
    let cfg = crate::config::Config::or_refuse(loaded);
    warm_sandbox_probe(&cfg);
    let (factory, _model, info) = match acp_factory(cfg).await {
        Ok(triple) => triple,
        Err(code) => return code,
    };
    // With the reload hook, same as `hotl tui`: an editor or orchestrator
    // driving hotl over stdio can pick up a `config.toml` edit with
    // `_hotl/session/reload_config` instead of restarting the process.
    let end = crate::acp::serve(
        tokio::io::stdin(),
        tokio::io::stdout(),
        factory,
        info,
        Some(reload_hook()),
        Some(crate::acp::ACP_WRITE_TIMEOUT),
    )
    .await;
    match acp_stop_message(end) {
        None => 0,
        Some(message) => {
            eprintln!("{message}");
            1
        }
    }
}

fn acp_stop_message(end: crate::acp::ServeEnd) -> Option<String> {
    match end {
        crate::acp::ServeEnd::InputClosed => None,
        crate::acp::ServeEnd::ClientNotReading => Some(format!(
            "hotl acp: the client has not read hotl's output for {} s; stopping.",
            crate::acp::ACP_WRITE_TIMEOUT.as_secs()
        )),
        crate::acp::ServeEnd::RepliesNotRead => Some(format!(
            "hotl acp: the client left more than {} MiB of hotl's replies unread; stopping.",
            crate::acp::REPLY_QUEUE_BYTES / (1024 * 1024)
        )),
    }
}

#[cfg(test)]
mod acp_stop_tests {
    use super::*;

    #[test]
    fn each_way_hotl_acp_stops_has_its_own_sentence() {
        assert_eq!(acp_stop_message(crate::acp::ServeEnd::InputClosed), None);
        assert_eq!(
            acp_stop_message(crate::acp::ServeEnd::ClientNotReading).as_deref(),
            Some("hotl acp: the client has not read hotl's output for 120 s; stopping.")
        );
        assert_eq!(
            acp_stop_message(crate::acp::ServeEnd::RepliesNotRead).as_deref(),
            Some("hotl acp: the client left more than 128 MiB of hotl's replies unread; stopping.")
        );
    }
}

pub(crate) async fn build_acp_strict(
    cfg: crate::config::Config,
) -> Result<
    (
        crate::acp::SessionFactory,
        crate::acp::ServerInfo,
        Vec<String>,
    ),
    String,
> {
    let cfg = Arc::new(cfg);
    let (factory, info, warnings) = build_acp_shared(cfg.clone(), &EnvSecrets).await?;
    if !info.key_available {
        return Err(missing_key_message(&cfg));
    }
    Ok((factory, info, warnings))
}

fn missing_key_message(cfg: &crate::config::Config) -> String {
    match select_provider_typed(cfg, &EnvSecrets) {
        Err(e) => e.into(),
        Ok(_) => crate::acp::NO_KEY_MESSAGE.to_string(),
    }
}

/// The real-engine session factory `hotl acp` and `hotl tui` share, built from
/// a freshly-read `config.toml`, plus what `initialize` advertises and the
/// startup warnings the caller decides how to surface.
///
/// Deliberately silent: `/reload` (`acp::Reload`) calls this with the
/// alternate screen up, where a stray `eprintln!` would corrupt the display.
/// The startup wrapper below is what prints.
pub(crate) async fn build_acp() -> Result<
    (
        crate::acp::SessionFactory,
        crate::acp::ServerInfo,
        Vec<String>,
    ),
    String,
> {
    let cfg = crate::config::Config::load(&config_dir()).map_err(|e| e.to_string())?;
    build_acp_with(cfg, &EnvSecrets).await
}

pub(crate) async fn build_acp_with(
    cfg: crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<
    (
        crate::acp::SessionFactory,
        crate::acp::ServerInfo,
        Vec<String>,
    ),
    String,
> {
    build_acp_shared(Arc::new(cfg), secrets).await
}

async fn build_acp_shared(
    cfg: Arc<crate::config::Config>,
    secrets: &dyn SecretStore,
) -> Result<
    (
        crate::acp::SessionFactory,
        crate::acp::ServerInfo,
        Vec<String>,
    ),
    String,
> {
    let (provider, model, key_source, provider_warnings, key_available) =
        match select_provider_typed(&cfg, secrets) {
            Ok((p, m, s, w)) => (p, m, s, w, true),
            Err(SelectError::MissingKey(_)) => {
                let (p, m, _, w) = select_provider_typed(&cfg, &PlaceholderKeys(secrets))?;
                let validated: Arc<dyn hotl_provider::key::KeySource> =
                    Arc::new(hotl_provider::key::StaticKey(None));
                (p, m, validated, w, false)
            }
            Err(e) => return Err(e.into()),
        };
    let mut scaffold = scaffold(
        provider,
        model,
        secrets,
        &cfg,
        key_source,
        provider_warnings,
    )
    .await?;
    // Taken before the closure below moves `scaffold` out of reach.
    let mut warnings = std::mem::take(&mut scaffold.warnings);
    let info = acp_server_info(&scaffold, &cfg, key_available, &mut warnings);
    let factory: crate::acp::SessionFactory = Box::new(move |spec| {
        scaffold.provider.arm().detach();
        let sessions = sessions_dir();
        let (lineage, is_fork, name, worktree, no_worktree, base, home, client_mcp, replay) =
            match spec {
                crate::acp::SessionSpec::New {
                    name,
                    worktree,
                    ephemeral,
                    cwd,
                    mcp,
                } => {
                    let home = if ephemeral {
                        LogHome::Ephemeral
                    } else {
                        LogHome::Store(&sessions)
                    };
                    (None, false, name, worktree, false, cwd, home, mcp, false)
                }
                crate::acp::SessionSpec::Load {
                    session_id: sid,
                    name,
                    no_worktree,
                    cwd,
                    replay,
                    mcp,
                } => {
                    let resumed = load_lineage(&sessions, &sid, KeepSpec::All)?;
                    let name = name.or_else(|| resumed.inherited_name.clone());
                    (
                        Some(resumed),
                        false,
                        name,
                        None,
                        no_worktree,
                        cwd,
                        LogHome::Store(&sessions),
                        mcp,
                        replay,
                    )
                }
                crate::acp::SessionSpec::Fork {
                    session_id: sid,
                    keep,
                    name,
                    worktree,
                    cwd,
                    mcp,
                } => (
                    Some(load_lineage(&sessions, &sid, keep)?),
                    true,
                    name,
                    worktree,
                    false,
                    cwd,
                    LogHome::Store(&sessions),
                    mcp,
                    false,
                ),
            };
        let opened = session_open::open_session_in(
            &mut scaffold,
            session_open::OpenSpec {
                lineage,
                is_fork,
                name,
                worktree,
                no_worktree,
                base,
                home,
                surface: session_open::Surface::Interactive,
                goal: None,
                extra_items: Vec::new(),
                client_mcp,
                replay,
            },
            &cfg,
            &EnvSecrets,
        )?;
        Ok(opened.session)
    });
    Ok((factory, info, warnings))
}

pub(crate) async fn acp_factory(
    cfg: crate::config::Config,
) -> Result<(crate::acp::SessionFactory, String, crate::acp::ServerInfo), i32> {
    match build_acp_with(cfg, &EnvSecrets).await {
        Ok((factory, info, warnings)) => {
            print_warnings(&warnings);
            let model = info.model.clone();
            Ok((factory, model, info))
        }
        Err(msg) => {
            eprintln!("hotl: {msg}");
            Err(1)
        }
    }
}

pub(crate) fn acp_server_info(
    scaffold: &Scaffold,
    cfg: &Arc<crate::config::Config>,
    key_available: bool,
    warnings: &mut Vec<String>,
) -> crate::acp::ServerInfo {
    // Saved workflow recipes (0044): an unparsable file is a warning on the
    // same channel as every other discovery failure, never printed here.
    let mut workflows = Vec::new();
    for found in hotl_workflow::discover(&scaffold.deps.config_dir) {
        match found.plan {
            Ok(plan) => workflows.push(crate::acp::WorkflowInfo {
                name: found.name,
                description: plan.description.unwrap_or_default(),
            }),
            Err(e) => warnings.push(format!("workflow recipe skipped — {e}")),
        }
    }
    let skills: Vec<crate::acp::SkillInfo> = scaffold
        .skills
        .iter()
        .map(|(name, description)| crate::acp::SkillInfo {
            name: name.clone(),
            description: description.clone(),
        })
        .collect();
    crate::acp::ServerInfo {
        skills,
        workflows,
        workflows_report: crate::workflow::report,
        default_mode: scaffold.deps.rules.mode().as_str().to_string(),
        default_plan: scaffold.deps.rules.plan(),
        context_window: scaffold.config.context_window,
        stream_idle_secs: scaffold.stream_idle_secs,
        model: scaffold.model.clone(),
        model_resolver: Some(model_resolver(Arc::clone(cfg))),
        key_available,
        sessions_dir: Some(sessions_dir()),
        fallback_models: scaffold.config.fallback_models.clone(),
    }
}

/// The hook `serve` calls on `_hotl/session/reload_config`: rebuild the factory from
/// whatever `config.toml` says *now*. Boxed because the protocol layer must not
/// know how a scaffold is built — only that one can be rebuilt.
pub(crate) fn reload_hook() -> crate::acp::Reload {
    Box::new(|| Box::pin(build_acp()))
}

#[cfg(test)]
mod ephemeral_acp_tests {
    use super::*;
    use crate::agent::paths::sessions_dir;
    use crate::testsupport::runs_in_its_own_process;
    use hotl_testkit::fake_anthropic::{text, tool_use, FakeAnthropic, Script};
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    struct Client {
        write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        next_id: u64,
    }

    struct BaseUrl(String);

    impl SecretStore for BaseUrl {
        fn get(&self, name: &str) -> Option<String> {
            if name == "HOTL_PROVIDER_BASE_URL" {
                return Some(self.0.clone());
            }
            EnvSecrets.get(name)
        }
    }

    impl Client {
        async fn start(base_url: &str) -> Client {
            let cfg = crate::config::Config::load(&config_dir()).expect("config loads");
            let (factory, info, _) = build_acp_with(cfg, &BaseUrl(base_url.to_string()))
                .await
                .expect("acp starts");
            let (client, server) = tokio::io::duplex(256 * 1024);
            let (sread, swrite) = tokio::io::split(server);
            tokio::spawn(crate::acp::serve(sread, swrite, factory, info, None, None));
            let (cread, write) = tokio::io::split(client);
            let mut client = Client {
                write,
                lines: tokio::io::BufReader::new(cread).lines(),
                next_id: 0,
            };
            let init = client
                .call(
                    "initialize",
                    json!({"protocolVersion": 1, "clientCapabilities": {"_meta": {"hotl.dev/extensions": 1}}}),
                )
                .await;
            assert!(init.get("error").is_none(), "{init}");
            client
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let id = self.next_id;
            let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            self.write
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .unwrap();
            loop {
                let line = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    self.lines.next_line(),
                )
                .await
                .expect("acp frame timeout")
                .unwrap()
                .expect("server closed");
                let v: Value = serde_json::from_str(&line).unwrap();
                if v["id"] == json!(id) && v.get("method").is_none() {
                    return v;
                }
                if v["method"] == "session/request_permission" {
                    let answer = json!({"jsonrpc": "2.0", "id": v["id"].clone(),
                        "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}});
                    self.write
                        .write_all(format!("{answer}\n").as_bytes())
                        .await
                        .unwrap();
                }
            }
        }

        async fn open(&mut self, cwd: &std::path::Path, open: Value) -> String {
            let reply = self
                .call(
                    "session/new",
                    json!({"cwd": cwd, "mcpServers": [], "_meta": {"hotl.dev/open": open}}),
                )
                .await;
            reply["result"]["sessionId"]
                .as_str()
                .unwrap_or_else(|| panic!("{reply}"))
                .to_string()
        }

        async fn prompt(&mut self, sid: &str, text: &str) -> Value {
            self.call(
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
            )
            .await
        }
    }

    fn stored() -> Vec<String> {
        hotl_store::list_sessions(&sessions_dir())
            .into_iter()
            .map(|(id, ..)| id)
            .collect()
    }

    #[hotl_test_macros::test]
    async fn an_ephemeral_session_is_never_listed_and_cannot_be_loaded() {
        if !runs_in_its_own_process(
            module_path!(),
            "an_ephemeral_session_is_never_listed_and_cannot_be_loaded",
        ) {
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let fake = FakeAnthropic::start(Script::default()).await;
        let mut client = Client::start(fake.base_url()).await;
        let sid = client.open(work.path(), json!({"ephemeral": true})).await;
        let reply = client.prompt(&sid, "hello").await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        let closed = client
            .call("session/close", json!({"sessionId": sid}))
            .await;
        assert_eq!(closed["result"], json!({}), "{closed}");
        let listed = client.call("session/list", json!({})).await;
        assert_eq!(listed["result"]["sessions"], json!([]), "{listed}");
        let loaded = client
            .call(
                "session/load",
                json!({"sessionId": sid, "cwd": work.path(), "mcpServers": []}),
            )
            .await;
        assert_eq!(loaded["error"]["code"], -32002, "{loaded}");
        assert_eq!(stored(), Vec::<String>::new());
    }

    #[hotl_test_macros::test]
    async fn a_normal_session_after_an_ephemeral_one_is_stored() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_normal_session_after_an_ephemeral_one_is_stored",
        ) {
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let fake = FakeAnthropic::start(
            Script::default()
                .route(
                    "PARENT-ASK",
                    tool_use(
                        "t1",
                        "spawn",
                        json!({"agent_type": "explore", "task": "CHILD-TASK look around"}),
                    ),
                )
                .route("CHILD-TASK", text("child result")),
        )
        .await;
        let mut client = Client::start(fake.base_url()).await;
        let throwaway = client.open(work.path(), json!({"ephemeral": true})).await;
        client.prompt(&throwaway, "hello").await;
        client
            .call("session/close", json!({"sessionId": throwaway}))
            .await;
        let kept = client.open(work.path(), json!({})).await;
        let reply = client.prompt(&kept, "PARENT-ASK").await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        let logs = stored();
        assert!(logs.contains(&kept), "{logs:?}");
        assert!(!logs.contains(&throwaway), "{logs:?}");
        assert_eq!(logs.len(), 2, "the session and its child: {logs:?}");
    }

    #[hotl_test_macros::test]
    async fn a_schema_prompt_works_in_an_ephemeral_session() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_schema_prompt_works_in_an_ephemeral_session",
        ) {
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let fake = FakeAnthropic::start(Script::queue(vec![text(r#"{"n": 3}"#).into()])).await;
        let mut client = Client::start(fake.base_url()).await;
        let sid = client.open(work.path(), json!({"ephemeral": true})).await;
        let reply = client
            .call(
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type": "text", "text": "count"}],
                       "_meta": {"hotl.dev/outputSchema": {"type": "object", "required": ["n"],
                                 "properties": {"n": {"type": "integer"}}}}}),
            )
            .await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        assert_eq!(
            reply["result"]["_meta"]["hotl.dev/output"],
            json!({"n": 3}),
            "{reply}"
        );
        assert_eq!(stored(), Vec::<String>::new());
    }
}
