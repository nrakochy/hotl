use std::sync::{Arc, Mutex};
use std::time::Duration;

use hotl_engine::{spawn_session, AskReply, EngineConfig, EngineEvent};
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_testkit::session_deps;
use hotl_tools::net::EgressDecision;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use hotl::acp;

type Events = Arc<Mutex<Option<mpsc::Sender<EngineEvent>>>>;

fn injected_factory(events: Events) -> acp::SessionFactory {
    Box::new(move |spec| {
        let name = match spec {
            acp::SessionSpec::New { name, .. }
            | acp::SessionSpec::Load { name, .. }
            | acp::SessionSpec::Fork { name, .. } => name,
        };
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0).expect("log");
        let session_id = log.session_id.clone();
        let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
            "unused",
        )]));
        let mut deps = session_deps(provider, log);
        deps.system = "sys".into();
        deps.config = EngineConfig {
            max_turns: 2,
            ..Default::default()
        };
        let mut handle = spawn_session(deps);
        let (tx, rx) = mpsc::channel(8);
        handle.events = rx;
        *events.lock().unwrap() = Some(tx);
        Ok(acp::SessionOpen {
            history: Vec::new(),
            memory_mode: None,
            worktree: None,
            lease: None,
            color: None,
            handle,
            name,
            mode: "ask".into(),
            plan: false,
            default_effort: None,
            effort_schedule: None,
            goal: None,
            todos: Vec::new(),
            effort: None,
            previous_model: None,
            session_id,
            warnings: Vec::new(),
            mcp_warnings: Vec::new(),
            title: None,
            model: None,
        })
    })
}

fn server_info() -> acp::ServerInfo {
    acp::ServerInfo {
        skills: Vec::new(),
        workflows: Vec::new(),
        workflows_report: || json!({"runs": []}),
        default_mode: "ask".into(),
        default_plan: false,
        context_window: 200_000,
        stream_idle_secs: 90,
        model_resolver: None,
        key_available: true,
        sessions_dir: None,
        fallback_models: Vec::new(),
        model: "m".into(),
    }
}

async fn send(w: &mut (impl AsyncWriteExt + Unpin), v: Value) {
    let mut line = v.to_string();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();
}

async fn next(lines: &mut tokio::io::Lines<BufReader<impl tokio::io::AsyncRead + Unpin>>) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("acp frame timeout")
        .expect("io")
        .expect("eof");
    serde_json::from_str(&line).expect("valid json frame")
}

async fn permission_request(
    lines: &mut tokio::io::Lines<BufReader<impl tokio::io::AsyncRead + Unpin>>,
) -> Value {
    for _ in 0..12 {
        let m = next(lines).await;
        if m["method"] == "session/request_permission" {
            return m;
        }
    }
    panic!("no permission request in 12 frames");
}

#[hotl_test_macros::test]
async fn two_pending_asks_are_both_answerable() {
    let events: Events = Arc::default();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (sread, swrite) = tokio::io::split(server);
    tokio::spawn(acp::serve(
        sread,
        swrite,
        injected_factory(events.clone()),
        server_info(),
        None,
        None,
    ));
    let (cread, mut cwrite) = tokio::io::split(client);
    let mut lines = BufReader::new(cread).lines();

    send(
        &mut cwrite,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    )
    .await;
    assert_eq!(next(&mut lines).await["result"]["protocolVersion"], 1);
    send(
        &mut cwrite,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
    )
    .await;
    let opened = next(&mut lines).await;
    assert!(opened["result"]["sessionId"].is_string(), "{opened}");

    let tx = events.lock().unwrap().clone().expect("the session opened");
    let (ask_tx, ask_rx) = oneshot::channel();
    tx.send(EngineEvent::Ask {
        summary: "bash: ls".into(),
        protected_why: None,
        call_id: "c1".into(),
        tool: "bash".into(),
        input: json!({"command": "ls"}),
        origin: hotl_engine::AskOrigin::Tool,
        session_grant: None,
        reply: ask_tx,
    })
    .await
    .unwrap();
    let (egress_tx, egress_rx) = oneshot::channel();
    tx.send(EngineEvent::EgressAsk {
        host: "example.com".into(),
        reply: egress_tx,
    })
    .await
    .unwrap();

    let tool_ask = permission_request(&mut lines).await;
    let network_ask = permission_request(&mut lines).await;
    assert_ne!(tool_ask["id"], network_ask["id"]);

    for (asked, option) in [(&network_ask, "deny"), (&tool_ask, "allow")] {
        send(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":asked["id"],"result":{"outcome":{"outcome":"selected","optionId":option}}}),
        )
        .await;
    }

    let egress = tokio::time::timeout(Duration::from_secs(5), egress_rx)
        .await
        .expect("the network ask was answered in time")
        .expect("the network ask reply channel resolved");
    assert_eq!(egress, EgressDecision::Deny);
    let ask = tokio::time::timeout(Duration::from_secs(5), ask_rx)
        .await
        .expect("the tool ask was answered in time")
        .expect("the tool ask reply channel resolved");
    assert_eq!(ask, AskReply::Allow);
}
