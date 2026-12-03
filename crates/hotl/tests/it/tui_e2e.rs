//! End-to-end golden: the REAL stack minus the terminal — `acp::serve` with a
//! scripted provider ↔ in-process duplex ↔ the TUI's ACP client codec ↔ the
//! pure Elm core, rendered into a `TestBackend` after each step.

use std::collections::VecDeque;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hotl_engine::{spawn_session, EngineConfig, SessionDeps};
use hotl_platform::SystemClock;
use hotl_provider::ScriptedProvider;
use hotl_store::{Masker, SessionLog};
use hotl_theme::Palette;
use hotl_tools::{rules::Rules, Registry};
use hotl_tui::app::{update, Cmd, Msg, Phase, State};
use hotl_tui::client::{
    exec_wire_cmd, read_server_msg, translate, AcpClient, FrameReader, ServerMsg,
};
use hotl_tui::view::{view, TranscriptCache};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::{json, Value};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

use crate::acp;

type Reader = FrameReader<ReadHalf<DuplexStream>>;
type Client = AcpClient<WriteHalf<DuplexStream>>;

/// A `read-write` memory session (0069) with its project file under `mem`;
/// the script never runs — `/remember` is a slash command, not a prompt.
fn memory_factory(mem: std::path::PathBuf) -> acp::SessionFactory {
    Box::new(move |_spec| {
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0).expect("log");
        let session_id = log.session_id.clone();
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        Ok(acp::SessionOpen {
            history: Vec::new(),
            memory_mode: Some("read-write".into()),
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
                    memory_files: Some(hotl_engine::MemoryFiles {
                        project: "proj".into(),
                        dir: mem.clone(),
                        mode: hotl_engine::MemoryMode::ReadWrite,
                    }),
                    ..Default::default()
                },
            }),
            name: None,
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

/// `/remember x` → the real `WaitingAsk` modal carries the confirm summary →
/// `y` → the `memory_changed` notice, and the file has one bullet. The one
/// end-to-end proof that the console path rides the ordinary ask (0069).
#[tokio::test]
async fn remember_confirm_allow_golden() {
    let dir = tempfile::tempdir().unwrap();
    let mem = dir.path().join("memory/proj");
    let (mut client, mut reader) = start_with(memory_factory(mem.clone())).await;
    let mut state = State::new(true, "m".into());
    state.memory_mode = Some("read-write".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();

    type_prompt(
        &mut state,
        &mut client,
        &mut prompt_ids,
        &mut steer_ids,
        &mut model_ids,
        &mut remember_ids,
        &mut shell_note_ids,
        "/remember the tests need nextest",
    )
    .await;
    assert_eq!(state.phase, Phase::Idle, "a slash command starts no turn");

    let mut saw_notice = false;
    for _ in 0..12 {
        let Some(msg) = translate(
            next(&mut reader).await,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        ) else {
            continue;
        };
        let is_ask = matches!(msg, Msg::PermissionRequest { .. });
        let cmds = update(&mut state, msg);
        exec(
            cmds,
            &mut client,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        )
        .await;
        if is_ask {
            assert!(matches!(state.phase, Phase::WaitingAsk { .. }));
            let rows = draw(&state);
            assert!(
                rows.iter().any(|r| r.contains("remember → project memory")),
                "the modal shows the confirm summary: {rows:?}"
            );
            let cmds = press(&mut state, KeyCode::Char('y'));
            assert!(matches!(
                cmds[..],
                [Cmd::ReplyPermission { allow: true, .. }, ..]
            ));
            exec(
                cmds,
                &mut client,
                &mut prompt_ids,
                &mut steer_ids,
                &mut model_ids,
                &mut remember_ids,
                &mut shell_note_ids,
            )
            .await;
        }
        if draw(&state)
            .iter()
            .any(|r| r.contains("remembered — loads next session: the tests need nextest"))
        {
            saw_notice = true;
            break;
        }
    }
    assert!(
        saw_notice,
        "the memory_changed notice reached the transcript"
    );
    assert_eq!(state.phase, Phase::Idle);
    let file = std::fs::read_to_string(mem.join("MEMORY.md")).unwrap();
    assert!(file.ends_with(": the tests need nextest\n"), "{file}");
    assert_eq!(file.lines().filter(|l| l.starts_with("- ")).count(), 1);
}

/// A session whose scripted model calls bash (a gated tool → a permission
/// ask) then replies with text.
fn scripted_factory() -> acp::SessionFactory {
    provider_factory(Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::tool_call("t1", "bash", json!({"command": "echo hi"})),
        ScriptedProvider::text_reply("all done via tui"),
    ])))
}

fn provider_factory(provider: Arc<ScriptedProvider>) -> acp::SessionFactory {
    Box::new(move |_spec| {
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0).expect("log");
        let session_id = log.session_id.clone();
        let provider = provider.clone();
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
            name: None,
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

/// A session whose scripted model asks a structured question (`ask_user`)
/// then replies with text — the tier-1 gap #4 golden.
fn scripted_ask_user_factory() -> acp::SessionFactory {
    Box::new(|_spec| {
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0).expect("log");
        let session_id = log.session_id.clone();
        let (cmd_tx, cmd_rx) = hotl_engine::session_channel();
        let (event_tx, event_rx) = hotl_engine::event_channel();
        let mut registry = Registry::builtin();
        let notifications = hotl_engine::hooks::NotificationDrain::new();
        registry.register(Box::new(hotl_tools::AskUserTool::new(
            hotl_engine::question_sink(
                cmd_tx.downgrade(),
                event_tx.downgrade(),
                None,
                notifications.clone(),
            ),
        )));
        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::tool_call(
                "t1",
                "ask_user",
                json!({
                    "header": "Scope", "prompt": "How far?",
                    "options": [{"label": "MVP"}, {"label": "Full"}]
                }),
            ),
            ScriptedProvider::text_reply("all done via tui"),
        ]));
        Ok(acp::SessionOpen {
            history: Vec::new(),
            memory_mode: None,
            worktree: None,
            lease: None,
            color: None,
            handle: hotl_engine::spawn_session_with_channels(
                SessionDeps {
                    concurrency: Default::default(),
                    provider,
                    registry: Arc::new(registry),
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
                },
                cmd_tx,
                cmd_rx,
                event_tx,
                event_rx,
                notifications,
            ),
            name: None,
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

/// Spin up serve + client and complete the pre-TUI handshake.
async fn start() -> (Client, Reader) {
    start_with(scripted_factory()).await
}

async fn start_with(factory: acp::SessionFactory) -> (Client, Reader) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sread, swrite) = tokio::io::split(server_io);
    tokio::spawn(acp::serve(
        sread,
        swrite,
        factory,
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
        },
        None,
        None,
    ));
    let (cread, cwrite) = tokio::io::split(client_io);
    let mut client = AcpClient::new(cwrite);
    let mut reader = FrameReader::new(cread);
    let init = client
        .request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"elicitation": {"form": {}}, "_meta": {"hotl.dev/extensions": 1}}
            }),
        )
        .await
        .expect("write");
    wait_response(&mut reader, init).await.expect("initialize");
    let open = client
        .request(
            "session/new",
            json!({"cwd": std::env::temp_dir(), "mcpServers": []}),
        )
        .await
        .expect("write");
    wait_response(&mut reader, open).await.expect("session/new");
    (client, reader)
}

async fn wait_response(reader: &mut Reader, want: u64) -> Result<Value, String> {
    loop {
        match next(reader).await {
            ServerMsg::Response { id, result } if id == want => return result,
            _ => {}
        }
    }
}

async fn next(reader: &mut Reader) -> ServerMsg {
    tokio::time::timeout(std::time::Duration::from_secs(5), read_server_msg(reader))
        .await
        .expect("server msg timeout")
        .expect("server hung up")
}

/// The runtime's own dispatch, not a copy of it: `translate` and
/// `exec_wire_cmd` are the same functions `hotl`'s run loop calls. The copies
/// this file used to carry had already drifted (§7) — the `translate` mirror
/// read only `/outcome/text`, so it could not have caught a bug in the real
/// one.
/// INVARIANT: this harness drives the real dispatch. Enforced by
/// `the_e2e_harness_uses_the_real_dispatch`.
async fn exec(
    cmds: Vec<Cmd>,
    client: &mut Client,
    prompt_ids: &mut VecDeque<u64>,
    steer_ids: &mut VecDeque<u64>,
    model_ids: &mut VecDeque<u64>,
    remember_ids: &mut VecDeque<u64>,
    shell_note_ids: &mut VecDeque<u64>,
) {
    for cmd in cmds {
        // The terminal-bound remainder (title, editor, history, quit) has no
        // meaning in a headless test; the runtime handles those.
        let _ = exec_wire_cmd(
            cmd,
            client,
            prompt_ids,
            steer_ids,
            model_ids,
            remember_ids,
            shell_note_ids,
        )
        .await
        .expect("the duplex write succeeded");
    }
}

#[test]
fn the_e2e_harness_uses_the_real_dispatch() {
    let src = include_str!("tui_e2e.rs");
    assert!(
        !src.contains(concat!("Mirror of the ", "runtime")),
        "copies drift — call it"
    );
}

fn draw_buffer(state: &State) -> ratatui::buffer::Buffer {
    draw_buffer_in(state, &Palette::default())
}

fn draw_buffer_in(state: &State, palette: &Palette) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| view(state, palette, &mut TranscriptCache::default(), f))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn draw(state: &State) -> Vec<String> {
    let buffer = draw_buffer(state);
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer.cell((x, y)).unwrap().symbol())
                .collect()
        })
        .collect()
}

const STRIP: usize = 19;

/// The snake at rest — what every phase that is *not* running a turn shows.
/// `anim` owns the shape; this test only cares that a halted loop looks
/// halted.
fn frozen_wave() -> String {
    hotl_tui::anim::at_rest()
}

fn press(state: &mut State, code: KeyCode) -> Vec<Cmd> {
    update(state, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

#[allow(clippy::too_many_arguments)]
async fn type_prompt(
    state: &mut State,
    client: &mut Client,
    prompt_ids: &mut VecDeque<u64>,
    steer_ids: &mut VecDeque<u64>,
    model_ids: &mut VecDeque<u64>,
    remember_ids: &mut VecDeque<u64>,
    shell_note_ids: &mut VecDeque<u64>,
    text: &str,
) {
    for c in text.chars() {
        press(state, KeyCode::Char(c));
    }
    let cmds = press(state, KeyCode::Enter);
    exec(
        cmds,
        client,
        prompt_ids,
        steer_ids,
        model_ids,
        remember_ids,
        shell_note_ids,
    )
    .await;
}

#[tokio::test]
async fn prompt_stream_ask_allow_done_golden() {
    let (mut client, mut reader) = start().await;
    let mut state = State::new(true, "m".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();

    type_prompt(
        &mut state,
        &mut client,
        &mut prompt_ids,
        &mut steer_ids,
        &mut model_ids,
        &mut remember_ids,
        &mut shell_note_ids,
        "go",
    )
    .await;
    assert!(
        draw(&state).iter().any(|r| r.contains("❯ go")),
        "prompt echoes immediately"
    );
    assert!(matches!(state.phase, Phase::Sampling { .. }));

    let mut saw_streaming_strip = false;
    loop {
        let Some(msg) = translate(
            next(&mut reader).await,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        ) else {
            continue;
        };
        let is_ask = matches!(msg, Msg::PermissionRequest { .. });
        let is_result = matches!(msg, Msg::PromptResult { .. });
        let cmds = update(&mut state, msg);
        exec(
            cmds,
            &mut client,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        )
        .await;
        if is_ask {
            let rows = draw(&state);
            assert!(
                rows.iter().any(|r| r.contains("bash")),
                "modal names the tool"
            );
            assert!(
                rows[STRIP].contains(&format!("{} waiting on you", frozen_wave())),
                "halted wave: {}",
                rows[STRIP]
            );
            // Allow it — the real server maps this to AskReply::Allow and the
            // turn continues: tool_done then turn_done arrive below.
            let cmds = press(&mut state, KeyCode::Char('y'));
            assert!(matches!(
                cmds[..],
                [Cmd::ReplyPermission { allow: true, .. }, ..]
            ));
            exec(
                cmds,
                &mut client,
                &mut prompt_ids,
                &mut steer_ids,
                &mut model_ids,
                &mut remember_ids,
                &mut shell_note_ids,
            )
            .await;
        }
        if matches!(state.phase, Phase::Streaming { chars, .. } if chars > 0)
            && !saw_streaming_strip
        {
            saw_streaming_strip = true;
            let rows = draw(&state);
            assert!(
                rows[STRIP].contains("writing · ~"),
                "streaming strip approximates tokens: {}",
                rows[STRIP]
            );
        }
        if is_result {
            break;
        }
    }

    assert_eq!(state.phase, Phase::Idle);
    assert!(
        saw_streaming_strip,
        "text deltas streamed before the result"
    );
    let rows = draw(&state);
    assert!(
        rows.iter().any(|r| r.contains("→ Bash")),
        "tool card resolved"
    );
    assert!(
        rows.iter().any(|r| r.contains("all done via tui")),
        "assistant text rendered"
    );
    assert!(state.usage_line.is_some(), "real usage on the result");
    assert!(
        rows[STRIP].starts_with(&frozen_wave()),
        "back to resting — the wave stops moving: {}",
        rows[STRIP]
    );
}

/// A dropped image path compacts to `[Image #1]` in the composer and echoes
/// as the same token in the transcript after submit — the display/wire fork
/// through the REAL dispatch (the harness runs without the runtime seam, so
/// the wire frame is text-only, exactly as it already skips `@[file]`
/// expansion; the JSON image shape is pinned in client.rs unit tests).
#[tokio::test]
async fn dropped_image_paste_compacts_and_echoes_golden() {
    let (mut client, _reader) = start().await;
    let mut state = State::new(true, "m".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();

    update(&mut state, Msg::Paste("/tmp/shot.png ".into()));
    for c in " what is this?".chars() {
        press(&mut state, KeyCode::Char(c));
    }
    let rows = draw(&state);
    assert!(
        rows.iter().any(|r| r.contains("[Image #1] what is this?")),
        "composer shows the token"
    );

    let cmds = press(&mut state, KeyCode::Enter);
    exec(
        cmds,
        &mut client,
        &mut prompt_ids,
        &mut steer_ids,
        &mut model_ids,
        &mut remember_ids,
        &mut shell_note_ids,
    )
    .await;
    let rows = draw(&state);
    assert!(
        rows.iter()
            .any(|r| r.contains("❯ [Image #1] what is this?")),
        "transcript echoes the token, not the path"
    );
    assert!(matches!(state.phase, Phase::Sampling { .. }));
}

/// `ask_user` end to end through the real TUI stack: the modal shows the
/// numbered options, a digit picks one, and the model's next turn (fed the
/// selected label as the tool result) completes normally. Also proves the
/// SECURITY invariant at the TUI layer: a question never freezes into
/// `session/request_permission` — only `elicitation/create`.
#[tokio::test]
async fn ask_user_option_pick_golden() {
    let (mut client, mut reader) = start_with(scripted_ask_user_factory()).await;
    let mut state = State::new(true, "m".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();

    type_prompt(
        &mut state,
        &mut client,
        &mut prompt_ids,
        &mut steer_ids,
        &mut model_ids,
        &mut remember_ids,
        &mut shell_note_ids,
        "go",
    )
    .await;

    loop {
        let Some(msg) = translate(
            next(&mut reader).await,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        ) else {
            continue;
        };
        assert!(
            !matches!(msg, Msg::PermissionRequest { .. }),
            "ask_user must never freeze into a permission ask"
        );
        let is_question = matches!(msg, Msg::QuestionRequest { .. });
        let is_result = matches!(msg, Msg::PromptResult { .. });
        let cmds = update(&mut state, msg);
        exec(
            cmds,
            &mut client,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        )
        .await;
        if is_question {
            let rows = draw(&state);
            let all = rows.join("\n");
            assert!(all.contains("Scope"), "header in modal: {all}");
            // The cursor rests on option 1 (0049 T6).
            assert!(all.contains("› 1  MVP"), "numbered option: {all}");
            assert!(
                rows[STRIP].contains("waiting on you"),
                "halted strip: {}",
                rows[STRIP]
            );
            let cmds = press(&mut state, KeyCode::Char('1'));
            assert!(matches!(
                &cmds[..],
                [Cmd::ReplyQuestion { selected, free_text: None, .. }, ..]
                if selected == &vec!["MVP".to_string()]
            ));
            exec(
                cmds,
                &mut client,
                &mut prompt_ids,
                &mut steer_ids,
                &mut model_ids,
                &mut remember_ids,
                &mut shell_note_ids,
            )
            .await;
        }
        if is_result {
            break;
        }
    }

    assert_eq!(state.phase, Phase::Idle);
    let rows = draw(&state);
    assert!(
        rows.iter().any(|r| r.contains("all done via tui")),
        "assistant text rendered after the question resolved"
    );
}

#[tokio::test]
async fn deny_with_reason_reaches_engine() {
    let (mut client, mut reader) = start().await;
    let mut state = State::new(true, "m".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();

    type_prompt(
        &mut state,
        &mut client,
        &mut prompt_ids,
        &mut steer_ids,
        &mut model_ids,
        &mut remember_ids,
        &mut shell_note_ids,
        "go",
    )
    .await;
    loop {
        let Some(msg) = translate(
            next(&mut reader).await,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        ) else {
            continue;
        };
        let is_ask = matches!(msg, Msg::PermissionRequest { .. });
        let is_result = matches!(msg, Msg::PromptResult { .. });
        let cmds = update(&mut state, msg);
        exec(
            cmds,
            &mut client,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        )
        .await;
        if is_ask {
            press(&mut state, KeyCode::Char('n'));
            for c in "wrong dir".chars() {
                press(&mut state, KeyCode::Char(c));
            }
            let cmds = press(&mut state, KeyCode::Enter);
            assert!(matches!(&cmds[..],
                [Cmd::ReplyPermission { allow: false, message: Some(m), .. }, ..] if m == "wrong dir"));
            exec(
                cmds,
                &mut client,
                &mut prompt_ids,
                &mut steer_ids,
                &mut model_ids,
                &mut remember_ids,
                &mut shell_note_ids,
            )
            .await;
        }
        if is_result {
            break;
        }
    }

    assert_eq!(state.phase, Phase::Idle, "the turn ends after the deny");
    let rows = draw(&state);
    // The denied card is spine-marked: a one-cell ⊘ glyph in the gutter
    // (0049 T8), the name no longer bracketed.
    assert!(
        rows.iter().any(|r| r.contains("⊘ Bash")),
        "denied tool card renders: {:#?}",
        state.transcript
    );
}

/// The whole copy path with the real stack: a scripted turn puts prose in the
/// transcript, a drag over that row produces the same `Cmd::CopySelection` the
/// runtime sees, and the runtime's own `selection_text` resolves it against a
/// real rendered frame. The crossterm event → `Msg` half is covered by
/// `tui::tests::a_left_drag_becomes_selection_messages` in the binary.
#[tokio::test]
async fn drag_select_copies_transcript_prose_without_the_spine_golden() {
    let (mut client, mut reader) = start().await;
    let mut state = State::new(true, "m".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();

    type_prompt(
        &mut state,
        &mut client,
        &mut prompt_ids,
        &mut steer_ids,
        &mut model_ids,
        &mut remember_ids,
        &mut shell_note_ids,
        "go",
    )
    .await;
    loop {
        let Some(msg) = translate(
            next(&mut reader).await,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        ) else {
            continue;
        };
        let is_ask = matches!(msg, Msg::PermissionRequest { .. });
        let is_result = matches!(msg, Msg::PromptResult { .. });
        let cmds = update(&mut state, msg);
        exec(
            cmds,
            &mut client,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        )
        .await;
        if is_ask {
            let cmds = press(&mut state, KeyCode::Char('y'));
            exec(
                cmds,
                &mut client,
                &mut prompt_ids,
                &mut steer_ids,
                &mut model_ids,
                &mut remember_ids,
                &mut shell_note_ids,
            )
            .await;
        }
        if is_result {
            break;
        }
    }

    const REPLY: &str = "all done via tui";
    let row = draw(&state)
        .iter()
        .position(|r| r.contains(REPLY))
        .expect("the scripted reply reached the transcript") as u16;

    // Drag the whole row, starting left of the spine.
    update(&mut state, Msg::SelectStart { col: 0, row });
    update(&mut state, Msg::SelectExtend { col: 79, row });
    let cmds = update(&mut state, Msg::SelectEnd);
    let [Cmd::CopySelection(sel)] = &cmds[..] else {
        panic!("a finished drag must ask for a copy, got {cmds:?}");
    };

    let copied = hotl_tui::view::selection_text(&state, &draw_buffer(&state), sel);
    assert_eq!(
        copied, REPLY,
        "the gutter pad and role glyph must not reach the clipboard"
    );
}

#[tokio::test]
async fn slash_plan_with_a_task_reaches_the_model_in_plan_mode() {
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_reply(
        "planned",
    )]));
    let (mut client, mut reader) = start_with(provider_factory(provider.clone())).await;
    let mut state = State::new(true, "m".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();
    type_prompt(
        &mut state,
        &mut client,
        &mut prompt_ids,
        &mut steer_ids,
        &mut model_ids,
        &mut remember_ids,
        &mut shell_note_ids,
        "/plan draft the migration",
    )
    .await;
    loop {
        let Some(msg) = translate(
            next(&mut reader).await,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        ) else {
            continue;
        };
        let done = matches!(msg, Msg::PromptResult { .. });
        update(&mut state, msg);
        if done {
            break;
        }
    }
    let first = provider.requests().into_iter().next().expect("one request");
    let carried = first.items.iter().any(|i| {
        matches!(i.as_ref(), hotl_types::Item::User { text, .. } if text.contains("draft the migration"))
    });
    assert!(carried, "the task reached the model");
    let names: Vec<&str> = first.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(
        !names.contains(&"write") && !names.contains(&"edit"),
        "plan mode was not on for the first request: {names:?}"
    );
}

fn history_factory(history: Vec<hotl_types::Item>) -> acp::SessionFactory {
    Box::new(move |_spec| {
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0).expect("log");
        let session_id = log.session_id.clone();
        Ok(acp::SessionOpen {
            history: history.clone(),
            memory_mode: None,
            worktree: None,
            lease: None,
            color: None,
            handle: spawn_session(SessionDeps {
                concurrency: Default::default(),
                provider: Arc::new(ScriptedProvider::new(vec![])),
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
                config: EngineConfig::default(),
            }),
            name: None,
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

#[tokio::test]
async fn a_loaded_session_replays_its_shell_note_as_a_shell_card() {
    let note = hotl_types::Item::User {
        text: hotl_engine::shell_note_text("git status", "clean", Some(0), Some("exited")),
        synthetic: Some(hotl_types::SyntheticReason::ShellCommand),
        images: Vec::new(),
    };
    let (mut client, mut reader) = start_with(history_factory(vec![note])).await;
    let mut state = State::new(true, "m".into());
    let mut prompt_ids = VecDeque::new();
    let mut steer_ids = VecDeque::new();
    let mut model_ids = VecDeque::new();
    let mut remember_ids = VecDeque::new();
    let mut shell_note_ids: VecDeque<u64> = VecDeque::new();
    let load = client
        .request(
            "session/load",
            json!({"sessionId": "S1", "cwd": std::env::temp_dir(), "mcpServers": []}),
        )
        .await
        .expect("write");
    loop {
        let msg = next(&mut reader).await;
        if matches!(&msg, ServerMsg::Response { id, .. } if *id == load) {
            break;
        }
        if let Some(msg) = translate(
            msg,
            &mut prompt_ids,
            &mut steer_ids,
            &mut model_ids,
            &mut remember_ids,
            &mut shell_note_ids,
        ) {
            update(&mut state, msg);
        }
    }
    assert!(
        state.transcript.iter().any(|i| matches!(
            i,
            hotl_tui::app::TranscriptItem::Shell { command, output, running: false, .. }
                if command == "git status" && output == "clean"
        )),
        "{:?}",
        state.transcript
    );
    let rows = draw(&state);
    assert!(rows.iter().any(|r| r.contains("! git status")), "{rows:?}");
}

async fn run_theme_cmds(
    cmds: Vec<Cmd>,
    client: &mut Client,
    state: &mut State,
    theme: &hotl_theme::ThemeConfig,
    config_path: &std::path::Path,
    palette: &mut Palette,
) {
    for cmd in cmds {
        let rest = exec_wire_cmd(
            cmd,
            client,
            &mut VecDeque::new(),
            &mut VecDeque::new(),
            &mut VecDeque::new(),
            &mut VecDeque::new(),
            &mut VecDeque::new(),
        )
        .await
        .expect("the duplex write succeeded");
        match rest {
            Some(Cmd::PreviewTheme(name)) => {
                *palette =
                    crate::theme_switch::apply(state, theme, Some(config_path), &name, false);
            }
            Some(Cmd::SetTheme(name)) => {
                *palette = crate::theme_switch::apply(state, theme, Some(config_path), &name, true);
            }
            other => panic!("not a theme cmd: {other:?}"),
        }
    }
}

fn type_line(state: &mut State, text: &str) -> Vec<Cmd> {
    for c in text.chars() {
        press(state, KeyCode::Char(c));
    }
    press(state, KeyCode::Enter)
}

fn foregrounds(buffer: &ratatui::buffer::Buffer) -> Vec<ratatui::style::Color> {
    let area = buffer.area;
    (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|p| buffer.cell(p).unwrap().fg)
        .collect()
}

#[tokio::test]
async fn slash_theme_picks_saves_and_repaints() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(&config_path, "# keep me\n[settings]\nmeasure = 100\n").unwrap();
    let theme = hotl_theme::ThemeConfig::default();
    let (mut client, _reader) = start().await;
    let mut state = State::new(false, "m".into());
    let mut palette = Palette::default();
    let before = draw_buffer_in(&state, &palette);

    assert!(type_line(&mut state, "/theme").is_empty());
    let rows = draw(&state);
    assert!(rows.iter().any(|r| r.contains("gruvbox")), "{rows:?}");

    for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter] {
        let cmds = press(&mut state, code);
        run_theme_cmds(
            cmds,
            &mut client,
            &mut state,
            &theme,
            &config_path,
            &mut palette,
        )
        .await;
    }
    assert!(state.theme_picker.is_none());
    assert_eq!(state.theme_name, "gruvbox");
    let gruvbox = Palette::from(&hotl_theme::preset("gruvbox").unwrap());
    assert_eq!(palette, gruvbox);
    let text = std::fs::read_to_string(&config_path).unwrap();
    assert!(text.contains("preset = \"gruvbox\""), "{text}");
    assert!(
        text.contains("# keep me") && text.contains("measure = 100"),
        "{text}"
    );

    let after = draw_buffer_in(&state, &palette);
    assert_ne!(before, after, "the frame repaints in the new palette");
    let old = foregrounds(&before);
    let new = foregrounds(&after);
    assert!(new.contains(&gruvbox.muted), "a cell wears gruvbox");
    assert!(
        !new.contains(&Palette::default().muted),
        "no cell keeps the old palette's muted"
    );
    assert!(old.contains(&Palette::default().muted));
}

#[tokio::test]
async fn slash_theme_with_an_unknown_name_lists_the_names_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(&config_path, "# keep me\n").unwrap();
    let (_client, _reader) = start().await;
    let mut state = State::new(false, "m".into());

    let cmds = type_line(&mut state, "/theme bogus");
    assert!(cmds.is_empty(), "{cmds:?}");
    assert!(state.theme_picker.is_none());
    assert_eq!(state.theme_name, "tokyo-night");
    let rows = draw(&state).join("\n");
    for name in hotl_theme::PRESETS {
        assert!(rows.contains(name), "{name} listed: {rows}");
    }
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        "# keep me\n"
    );
}
