use std::sync::Arc;
use std::time::Duration;

use hotl_engine::{spawn_session, EngineConfig, SessionDeps};
use hotl_platform::SystemClock;
use hotl_provider::{ProviderError, ScriptedProvider, StreamEvent};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, Registry};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::acp;

type Script = Vec<Result<StreamEvent, ProviderError>>;
type Lines = tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>;
type Write = tokio::io::WriteHalf<tokio::io::DuplexStream>;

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

fn factory(scripts: Vec<Script>) -> acp::SessionFactory {
    let scripts = std::sync::Mutex::new(Some(scripts));
    Box::new(move |spec| {
        let name = match spec {
            acp::SessionSpec::New { name, .. }
            | acp::SessionSpec::Load { name, .. }
            | acp::SessionSpec::Fork { name, .. } => name,
        };
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0).expect("log");
        let session_id = log.session_id.clone();
        let provider = Arc::new(ScriptedProvider::new(
            scripts.lock().unwrap().take().unwrap_or_default(),
        ));
        Ok(acp::SessionOpen {
            history: Vec::new(),
            memory_mode: None,
            worktree: None,
            lease: None,
            color: None,
            handle: spawn_session(SessionDeps {
                concurrency: Default::default(),
                provider,
                registry: Arc::new(Registry::builtin()),
                rules: Arc::new(Rules::default()),
                sandbox_enforced: false,
                clock: Arc::new(SystemClock),
                log,
                system: "sys".into(),
                cwd: std::env::temp_dir(),
                hooks: None,
                initial_items: Vec::new(),
                initial_todos: Vec::new(),
                initial_decisions: Vec::new(),
                plan_files: None,
                initial_goal: None,
                config: EngineConfig {
                    max_turns: 6,
                    ..Default::default()
                },
            }),
            name,
            mode: "ask".to_string(),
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

fn long_stream_that_hangs() -> Script {
    let mut events = vec![
        Ok(StreamEvent::Started { request_id: None }),
        Ok(StreamEvent::BlockStart {
            index: 0,
            kind: "text".into(),
        }),
    ];
    for _ in 0..600 {
        events.push(Ok(StreamEvent::TextDelta {
            index: 0,
            text: "x".repeat(256),
        }));
    }
    ScriptedProvider::hang_after(events)
}

async fn send(w: &mut Write, v: Value) {
    let mut line = v.to_string();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();
}

async fn next(lines: &mut Lines) -> Value {
    let line = lines
        .next_line()
        .await
        .expect("read")
        .expect("the server hung up");
    serde_json::from_str(&line).expect("a JSON line")
}

async fn until(
    lines: &mut Lines,
    limit: Duration,
    what: &str,
    hit: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(limit, async {
        loop {
            let msg = next(lines).await;
            if hit(&msg) {
                return msg;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} was not seen within {limit:?}"))
}

async fn open(scripts: Vec<Script>) -> (Write, Lines) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (sread, swrite) = tokio::io::split(server);
    tokio::spawn(acp::serve(
        sread,
        swrite,
        factory(scripts),
        server_info(),
        None,
        None,
    ));
    let (cread, mut w) = tokio::io::split(client);
    let mut lines = BufReader::new(cread).lines();
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"_meta":{"hotl.dev/extensions":1}}}}),
    )
    .await;
    until(&mut lines, Duration::from_secs(10), "initialize", |m| {
        m["id"] == 1
    })
    .await;
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
    )
    .await;
    until(&mut lines, Duration::from_secs(10), "session/new", |m| {
        m["id"] == 2
    })
    .await;
    (w, lines)
}

fn actor_backed_requests() -> Vec<(u64, Value)> {
    [
        (10, "_hotl/session/context", json!({})),
        (11, "_hotl/session/jobs", json!({})),
        (12, "_hotl/session/children", json!({})),
        (13, "session/set_mode", json!({"modeId": "ask"})),
        (14, "_hotl/session/fold", json!({})),
        (15, "_hotl/session/steer", json!({"text": "keep going"})),
    ]
    .into_iter()
    .map(|(id, method, params)| {
        (
            id,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
    })
    .collect()
}

#[tokio::test]
async fn actor_backed_requests_are_answered_while_a_permission_ask_is_parked() {
    let (mut w, mut lines) = open(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
        ScriptedProvider::text_reply("done"),
        ScriptedProvider::text_reply("spare"),
        ScriptedProvider::text_reply("spare"),
    ])
    .await;
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
    )
    .await;
    let ask = until(
        &mut lines,
        Duration::from_secs(10),
        "the permission ask",
        |m| m["method"] == "session/request_permission",
    )
    .await;

    for (id, request) in actor_backed_requests() {
        let method = request["method"].as_str().unwrap().to_string();
        send(&mut w, request).await;
        let reply = until(&mut lines, Duration::from_secs(5), &method, |m| {
            m["id"] == id && m.get("method").is_none()
        })
        .await;
        assert!(
            reply.get("result").is_some() || reply.get("error").is_some(),
            "{method}: {reply}"
        );
    }

    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":ask["id"].clone(),"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}),
    )
    .await;
    let done = until(
        &mut lines,
        Duration::from_secs(10),
        "the prompt result",
        |m| m["id"] == 3 && m.get("method").is_none(),
    )
    .await;
    assert!(done["result"]["stopReason"].is_string(), "{done}");
}

#[tokio::test]
async fn actor_backed_requests_are_answered_while_the_client_is_slow_to_read() {
    let (mut w, mut lines) = open(vec![
        long_stream_that_hangs(),
        ScriptedProvider::text_reply("spare"),
        ScriptedProvider::text_reply("spare"),
    ])
    .await;
    send(
        &mut w,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
    )
    .await;
    until(
        &mut lines,
        Duration::from_secs(10),
        "the first streamed text",
        |m| {
            m["method"] == "session/update"
                && m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        },
    )
    .await;

    let requests = actor_backed_requests();
    for (_, request) in &requests {
        tokio::time::timeout(Duration::from_secs(5), send(&mut w, request.clone()))
            .await
            .expect("a small request is written while the client is not reading");
    }
    tokio::time::timeout(
        Duration::from_secs(5),
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{}}),
        ),
    )
    .await
    .expect("the cancel is written while the client is not reading");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let mut waiting: Vec<u64> = requests.iter().map(|(id, _)| *id).collect();
    let mut prompt = None;
    let mut streamed_after_the_pause = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !waiting.is_empty() || prompt.is_none() {
            let msg = next(&mut lines).await;
            if msg.get("method").is_some() {
                streamed_after_the_pause += msg.to_string().len();
                continue;
            }
            if msg["id"] == 3 {
                prompt = Some(msg);
            } else if let Some(id) = msg["id"].as_u64() {
                waiting.retain(|w| *w != id);
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("after reading resumed, still unanswered: {waiting:?}, prompt answered: {prompt:?}")
    });
    let prompt = prompt.unwrap();
    assert_eq!(prompt["result"]["stopReason"], "cancelled", "{prompt}");
    assert!(
        streamed_after_the_pause > 64 * 1024,
        "the stream never filled the connection: {streamed_after_the_pause} bytes after the pause"
    );
}
