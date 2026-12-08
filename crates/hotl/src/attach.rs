//! `hotl attach [id]` — connect to a detached session's unix socket and drive
//! it from your terminal (the human client of `hotl serve`). Renders the
//! session's output, forwards what you type (prompt when idle, steer mid-turn),
//! and answers parked permission asks. `Ctrl-D` detaches (the session lives on);
//! `/stop` shuts the session down. Bare `hotl attach` lists live sessions.

use hotl_tui::client::{AcpClient, ServerMsg};
use hotl_tui::frame::Update;
use hotl_types::TodoStatus;
use hotl_wire::ext::AcpOnlyUpdate;
use hotl_wire::stream::{Frame, RetryScopeTag};
use serde_json::{json, Value};
use std::io::Write as _;
use tokio::sync::mpsc;

use crate::session_server::list_live;
use hotl_platform::Ipc as _;

type ReadHalf = tokio::io::ReadHalf<<hotl_platform::ActiveIpc as hotl_platform::Ipc>::Stream>;
type Client = AcpClient;
pub(crate) type Lines = hotl_rpc::LineReader<ReadHalf>;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct AttachArgs {
    pub json: bool,
    pub id: Option<String>,
}

pub(crate) fn parse_args(args: &[String]) -> Result<AttachArgs, String> {
    let mut parsed = AttachArgs::default();
    for a in args {
        match a.as_str() {
            "--json" => parsed.json = true,
            other if other.starts_with('-') || parsed.id.is_some() => {
                return Err(format!("unknown argument `{other}`"))
            }
            other => parsed.id = Some(other.to_string()),
        }
    }
    Ok(parsed)
}

pub(crate) async fn attach_main(args: AttachArgs) -> i32 {
    if args.json {
        for line in live_json() {
            println!("{line}");
        }
        return 0;
    }
    let Some(id) = args.id.as_deref() else {
        return list_sessions();
    };
    match crate::session_server::resolve_live(id) {
        Ok(full) => connect(&full).await,
        Err(not_live) => {
            eprintln!("hotl attach: {}", not_live.message(id));
            not_live.code()
        }
    }
}

fn list_sessions() -> i32 {
    let live = list_live();
    if live.is_empty() {
        println!("no backgrounded sessions. start one with `hotl bg [prompt]`.");
    } else {
        println!("live backgrounded sessions (attach with `hotl attach <id>`):");
        for id in live {
            println!("  {id}");
        }
    }
    0
}

pub(crate) fn live_json() -> Vec<String> {
    crate::run_status::read_live()
        .iter()
        .filter_map(|status| serde_json::to_string(status).ok())
        .collect()
}

pub(crate) fn initialize_params(token: &str, client: &str, side: bool) -> Value {
    let mut caps_meta = json!({hotl_wire::ext::META_EXT: 1});
    if side {
        caps_meta[hotl_wire::ext::META_SIDE] = json!(true);
    }
    json!({
        "protocolVersion": 1,
        "clientInfo": {"name": client, "version": env!("CARGO_PKG_VERSION")},
        "clientCapabilities": {
            "session": {"notices": {}},
            "elicitation": {"form": {}},
            "_meta": caps_meta,
        },
        "_meta": {crate::session_server::META_SOCKET_TOKEN: token},
    })
}

pub(crate) enum Opened {
    Attached,
    Refused(String),
    Closed,
}

pub(crate) async fn open(client: &mut Client, lines: &mut Lines, id: &str, token: &str) -> Opened {
    let Ok(init) = client.request("initialize", initialize_params(token, "hotl-attach", false))
    else {
        return Opened::Closed;
    };
    match response(lines, init).await {
        Some(Ok(_)) => {}
        Some(Err(e)) => return Opened::Refused(e),
        None => return Opened::Closed,
    }
    client.set_session_id(id);
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let Ok(resume) = client.request("session/resume", json!({"cwd": cwd})) else {
        return Opened::Closed;
    };
    match response(lines, resume).await {
        Some(Ok(_)) => Opened::Attached,
        Some(Err(e)) => Opened::Refused(e),
        None => Opened::Closed,
    }
}

pub(crate) fn line_reader<R: tokio::io::AsyncRead + Unpin>(read: R) -> hotl_rpc::LineReader<R> {
    hotl_rpc::LineReader::new(read, hotl_rpc::SERVER_LINE_MAX)
}

pub(crate) async fn next_message<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut hotl_rpc::LineReader<R>,
) -> Option<Option<Value>> {
    match lines.next().await {
        Ok(hotl_rpc::Line::Message(line)) => Some(serde_json::from_slice(&line).ok()),
        Ok(hotl_rpc::Line::TooLong { .. }) => Some(None),
        Ok(hotl_rpc::Line::Eof) | Err(_) => None,
    }
}

async fn response(lines: &mut Lines, id: u64) -> Option<Result<Value, String>> {
    loop {
        let Some(msg) = next_message(lines).await? else {
            continue;
        };
        if let Some(ServerMsg::Response { id: got, result }) = hotl_tui::client::decode(&msg) {
            if got == id {
                return Some(result);
            }
        }
    }
}

async fn connect(id: &str) -> i32 {
    let stream = match hotl_platform::IPC.connect(id).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("hotl attach: could not connect to `{id}`: {e} (is it still running?)");
            return 1;
        }
    };
    let (read, write) = tokio::io::split(stream);
    // Authenticate with the per-session token before anything else (Vuln 1).
    let token = match std::fs::read_to_string(crate::session_server::token_path(id)) {
        Ok(token) => token,
        Err(e) => {
            eprintln!("hotl attach: no session token for `{id}` ({e}); is it still running?");
            return 1;
        }
    };
    let mut interrupt = match crate::signals::Interrupt::new() {
        Ok(interrupt) => interrupt,
        Err(e) => {
            eprintln!("hotl attach: cannot listen for Ctrl-C: {e}");
            return 1;
        }
    };
    let mut state = Attached::default();
    let mut client = AcpClient::new(write);
    let mut server = line_reader(read);
    match open(&mut client, &mut server, id, token.trim()).await {
        Opened::Attached => {}
        Opened::Refused(e) => {
            eprintln!("hotl attach: `{id}` refused the attach: {e}");
            return 1;
        }
        Opened::Closed => {
            state.say("\n(session closed)");
            return 0;
        }
    }
    state.say(&format!("attached to {id} — type to prompt · Ctrl-D or Ctrl-C detaches (Ctrl-C stops a running !) · /stop ends the session"));

    // Terminal stdin on a blocking thread → channel (same shape as the REPL).
    let (tx, mut stdin_rx) = mpsc::channel::<String>(8);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.blocking_send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let (interrupt_tx, mut interrupts) = mpsc::channel::<()>(4);
    tokio::spawn(async move {
        while interrupt.recv().await.is_some() {
            if interrupt_tx.send(()).await.is_err() {
                break;
            }
        }
    });
    drive(
        &mut client,
        &mut server,
        &mut stdin_rx,
        &mut interrupts,
        &mut state,
    )
    .await
}

async fn drive<R>(
    client: &mut AcpClient,
    server: &mut hotl_rpc::LineReader<R>,
    stdin_rx: &mut mpsc::Receiver<String>,
    interrupts: &mut mpsc::Receiver<()>,
    state: &mut Attached,
) -> i32
where
    R: tokio::io::AsyncRead + Unpin,
{
    let (shell_tx, mut shell_rx) = mpsc::unbounded_channel::<ShellDone>();
    let mut stdin_open = true;
    let mut interrupted = false;
    loop {
        tokio::select! {
            Some(()) = interrupts.recv() => {
                if interrupted {
                    return 130;
                }
                interrupted = true;
                stdin_open = false;
                if let Some(command) = state.shell_running.clone() {
                    state.fresh_line();
                    state.say(&format!("[Ctrl-C — stopping !{command}]"));
                    if let Some(cancel) = &state.shell_cancel {
                        cancel.cancel();
                    }
                    continue;
                }
                state.fresh_line();
                if let Some(note) = held_not_sent(state) {
                    state.say(&note);
                }
                detach(client, state).await;
                return 130;
            }
            msg = next_message(server) => match msg {
                Some(Some(msg)) => {
                    if let Some(decoded) = hotl_tui::client::decode(&msg) {
                        client.note_server_msg(&decoded);
                    }
                    state.on_server(&msg);
                }
                Some(None) => {}
                None => {
                    let closed = closed_message(state);
                    state.say(&closed);
                    return 0;
                }
            },
            line = stdin_rx.recv(), if stdin_open => {
                let Some(line) = line else {
                    let Some(command) = state.shell_running.clone() else {
                        return detach(client, state).await;
                    };
                    state.fresh_line();
                    state.say(&format!("[input closed — detaching once !{command} finishes]"));
                    stdin_open = false;
                    continue;
                };
                state.mid_line = false;
                if on_input(line.trim(), client, state, &shell_tx).await {
                    return 0;
                }
            }
            done = shell_rx.recv() => {
                if interrupted {
                    if let Some(note) = held_not_sent(state) {
                        state.say(&note);
                    }
                }
                if let Some(done) = done {
                    on_shell_done(done, client, state).await;
                }
                if interrupted {
                    detach(client, state).await;
                    return 130;
                }
                if !stdin_open {
                    return detach(client, state).await;
                }
            }
        }
    }
}

fn held_not_sent(state: &mut Attached) -> Option<String> {
    let text = state.held.take()?;
    let preview: String = text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(40)
        .collect();
    Some(format!("held message not sent: \"{preview}\""))
}

fn closed_message(state: &Attached) -> String {
    match &state.held {
        Some(text) => {
            let preview: String = text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(40)
                .collect();
            format!("\n(session closed)\nheld message not sent: \"{preview}\"")
        }
        None => "\n(session closed)".to_string(),
    }
}

type Sink = Box<dyn std::io::Write + Send>;

struct Attached {
    pending_ask: Option<Parked>,
    turn_running: bool,
    prompts: Vec<u64>,
    shell_running: Option<String>,
    shell_cancel: Option<tokio_util::sync::CancellationToken>,
    held: Option<String>,
    mid_line: bool,
    mid_line_on_err: bool,
    out: Sink,
    err: Sink,
}

impl Default for Attached {
    fn default() -> Self {
        Attached {
            pending_ask: None,
            turn_running: false,
            prompts: Vec::new(),
            shell_running: None,
            shell_cancel: None,
            held: None,
            mid_line: false,
            mid_line_on_err: false,
            out: Box::new(std::io::stdout()),
            err: Box::new(std::io::stderr()),
        }
    }
}

type ShellDone = (String, String, Value);

impl Attached {
    fn say(&mut self, line: &str) {
        let _ = writeln!(self.err, "{line}");
        let _ = self.err.flush();
    }

    fn ask(&mut self, prompt: &str) {
        let _ = write!(self.err, "{prompt}");
        let _ = self.err.flush();
        self.mid_line = true;
        self.mid_line_on_err = true;
    }

    fn fresh_line(&mut self) {
        if self.close_line() {
            let _ = writeln!(self.out);
            let _ = self.out.flush();
        }
    }

    fn close_line(&mut self) -> bool {
        if !std::mem::take(&mut self.mid_line) {
            return false;
        }
        if self.mid_line_on_err {
            let _ = writeln!(self.err);
            let _ = self.err.flush();
            return false;
        }
        true
    }

    fn show_prompt(&mut self) {
        let _ = write!(self.err, "\n❯ ");
        let _ = self.err.flush();
        self.mid_line = true;
        self.mid_line_on_err = true;
    }
}

fn shell_text(command: &str, shown: &str, mid_line: bool) -> String {
    let mut out = String::new();
    if mid_line {
        out.push('\n');
    }
    out.push_str(&format!("$ {command}\n"));
    if !shown.is_empty() {
        out.push_str(shown);
        out.push('\n');
    }
    out
}

fn spawn_bang(
    command: String,
    cwd: std::path::PathBuf,
    cancel: tokio_util::sync::CancellationToken,
    tx: mpsc::UnboundedSender<ShellDone>,
) {
    tokio::spawn(async move {
        let (shown, params) = bang(&command, &cwd, cancel).await;
        let _ = tx.send((command, shown, params));
    });
}

impl Attached {
    fn on_server(&mut self, msg: &Value) {
        if msg
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("usage_update")
        {
            if self.prompts.is_empty() && self.turn_running {
                self.turn_running = false;
                self.show_prompt();
            }
            return;
        }
        let closes_parked = msg
            .pointer("/params/update/_meta")
            .and_then(|meta| meta.get(hotl_wire::ext::META_CLOSED))
            .and_then(Value::as_array)
            .zip(self.pending_ask.as_ref())
            .is_some_and(|(ids, parked)| ids.iter().any(|id| id.as_u64() == Some(parked.id)));
        if closes_parked {
            self.pending_ask = None;
            self.fresh_line();
        }
        let Some(msg) = hotl_tui::client::decode(msg) else {
            return;
        };
        if let Some(running) = self.render(msg) {
            self.turn_running = running;
        }
    }
}

/// What a typed line means: answer a pending ask, steer a running turn, start
/// a new turn, or `/stop`. Pure, so the decision is testable apart from the
/// socket write it implies.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Stop,
    Nothing,
    AnswerAsk { parked: Parked, allow: bool },
    AnswerQuestion { id: u64, reply: QuestionReply },
    AskAgain,
    Steer(String),
    Prompt(String),
    Shell(String),
    ShellUsage,
}

/// A prompt parked on the human, and which reply method answers it. Tool asks
/// and egress asks (plan 0026) draw from one id counter but carry different
/// reply types, so the kind has to travel with the id — answering one through
/// the other's method would silently mis-route.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Parked {
    id: u64,
    kind: ParkedKind,
    prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParkedKind {
    ToolAsk,
    NetworkAsk { host: String },
    Question { options: Vec<String>, multi: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QuestionReply {
    Picked(Vec<String>),
    Own(String),
}

fn question_reply(text: &str, options: &[String], multi: bool) -> QuestionReply {
    let picks: Option<Vec<usize>> = text
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=options.len()).contains(n))
        })
        .collect();
    match picks {
        Some(picks) if multi || picks.len() == 1 => {
            let mut labels: Vec<String> = Vec::new();
            for n in picks {
                let label = &options[n - 1];
                if !labels.contains(label) {
                    labels.push(label.clone());
                }
            }
            QuestionReply::Picked(labels)
        }
        _ => QuestionReply::Own(text.to_string()),
    }
}

fn question_text(id: u64, question: &hotl_types::Question) -> String {
    let mut text = format!("\nquestion #{id}: ");
    if !question.header.is_empty() {
        text.push_str(&format!("{}: ", question.header));
    }
    text.push_str(&question.prompt);
    text.push('\n');
    for (n, option) in question.options.iter().enumerate() {
        text.push_str(&format!("  {}. {}\n", n + 1, option.label));
    }
    text.push_str("answer with a number, or type your own answer: ");
    text
}

/// Classify a typed line. A parked ask consumes the next line as its answer —
/// anything that is not an affirmative denies, which is the safe default.
fn route(text: &str, turn_running: bool, pending_ask: Option<&Parked>) -> Action {
    if text == "/stop" {
        return Action::Stop;
    }
    let question = pending_ask.and_then(|parked| match &parked.kind {
        ParkedKind::Question { options, multi } => Some((parked.id, options, *multi)),
        _ => None,
    });
    if text.is_empty() {
        return match question {
            Some(_) => Action::AskAgain,
            None => Action::Nothing,
        };
    }
    if let Some(rest) = text.trim_start().strip_prefix('!') {
        let command = rest.trim();
        if command.is_empty() {
            return Action::ShellUsage;
        }
        return Action::Shell(command.to_string());
    }
    if let Some((id, options, multi)) = question {
        return Action::AnswerQuestion {
            id,
            reply: question_reply(text, options, multi),
        };
    }
    if let Some(parked) = pending_ask {
        return Action::AnswerAsk {
            parked: parked.clone(),
            allow: matches!(text, "y" | "Y" | "yes"),
        };
    }
    if turn_running {
        Action::Steer(text.to_string())
    } else {
        Action::Prompt(text.to_string())
    }
}

async fn bang(
    command: &str,
    cwd: &std::path::Path,
    cancel: tokio_util::sync::CancellationToken,
) -> (String, Value) {
    let run = hotl_tools::user_shell::run(
        command,
        cwd,
        hotl_tools::user_shell::USER_SHELL_TIMEOUT,
        cancel,
    )
    .await;
    let append = |text: &str, label: &str| {
        let mut out = text.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(label);
        out
    };
    let shown = match run.end.label() {
        Some(label) => append(&run.output, &label),
        None => run.output.clone(),
    };
    let output = match run.end.shared_label() {
        Some(label) => append(&run.output, &label),
        None => run.output,
    };
    let params = json!({
        "command": command,
        "output": output,
        "exitCode": run.end.exit_code(),
        "end": run.end.wire(),
    });
    (shown, params)
}

async fn on_input(
    text: &str,
    client: &mut AcpClient,
    state: &mut Attached,
    shell_tx: &mpsc::UnboundedSender<ShellDone>,
) -> bool {
    match route(text, state.turn_running, state.pending_ask.as_ref()) {
        Action::Stop => {
            let _ = client.request("_hotl/session/stop", json!({}));
            let _ = client.flushed().await;
            true
        }
        Action::Nothing => false,
        Action::ShellUsage => {
            state.say("usage: !<command> — runs it here and shares the output with the model");
            false
        }
        Action::Shell(command) => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            if state.shell_running.is_some() {
                state.say("a ! command is already running");
                return false;
            }
            state.shell_running = Some(command.clone());
            state.fresh_line();
            state.say(&format!("[running !{command}…]"));
            let cancel = tokio_util::sync::CancellationToken::new();
            state.shell_cancel = Some(cancel.clone());
            spawn_bang(command, cwd, cancel, shell_tx.clone());
            false
        }
        Action::AnswerAsk { parked, allow } => {
            state.pending_ask = None;
            state.mid_line = false;
            let _ = match &parked.kind {
                ParkedKind::NetworkAsk { .. } => client.reply_egress(parked.id, allow),
                _ => client.reply_permission(parked.id, allow, false, None),
            };
            if let (ParkedKind::NetworkAsk { host }, true) = (&parked.kind, allow) {
                state.say(&crate::session_server::paste_hint(host));
            }
            false
        }
        Action::AnswerQuestion { id, reply } => {
            state.pending_ask = None;
            state.mid_line = false;
            let _ = match reply {
                QuestionReply::Picked(labels) => client.reply_question(id, labels, None),
                QuestionReply::Own(text) => client.reply_question(id, Vec::new(), Some(text)),
            };
            false
        }
        Action::AskAgain => {
            if let Some(prompt) = state.pending_ask.as_ref().map(|p| p.prompt.clone()) {
                state.ask(&prompt);
            }
            false
        }
        Action::Steer(text) | Action::Prompt(text) if state.shell_running.is_some() => {
            let note = hold(state, text);
            state.say(&note);
            false
        }
        // Expansion happens here, not in `route`: reading files is I/O, and
        // the transcript should show what the human typed.
        Action::Steer(text) | Action::Prompt(text) => {
            send_typed(text, client, state).await;
            false
        }
    }
}

fn hold(state: &mut Attached, text: String) -> String {
    let command = state.shell_running.clone().unwrap_or_default();
    let preview: String = text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(40)
        .collect();
    let replacing = state.held.replace(text).is_some();
    if replacing {
        format!(
            "[waiting for !{command} — \"{preview}\" goes next (replaced the earlier held message)]"
        )
    } else {
        format!("[waiting for !{command} — \"{preview}\" goes next]")
    }
}

async fn send_typed(text: String, client: &mut AcpClient, state: &mut Attached) {
    let text = crate::setup::expand_file_refs_off_thread(&text).await;
    if state.turn_running {
        let _ = client.request("_hotl/session/steer", json!({"text": text}));
        return;
    }
    if let Ok(id) = client.request(
        "session/prompt",
        json!({"prompt": [{"type": "text", "text": text}]}),
    ) {
        state.prompts.push(id);
        state.turn_running = true;
    }
}

async fn on_shell_done(done: ShellDone, client: &mut AcpClient, state: &mut Attached) {
    let (command, shown, params) = done;
    let mid = state.close_line();
    let _ = write!(state.out, "{}", shell_text(&command, &shown, mid));
    let _ = state.out.flush();
    if params.get("end").and_then(Value::as_str) != Some("cancelled") {
        let _ = client.request("_hotl/session/shell_note", params);
    }
    state.shell_running = None;
    state.shell_cancel = None;
    if let Some(text) = state.held.take() {
        send_typed(text, client, state).await;
    }
    if let Some(prompt) = state.pending_ask.as_ref().map(|p| p.prompt.clone()) {
        state.ask(&prompt);
    } else if !state.turn_running {
        state.show_prompt();
    }
}

fn turn_end_kind(result: &Result<Value, String>) -> &str {
    let Ok(v) = result else {
        return "error";
    };
    if let Some(kind) = v
        .pointer("/_meta/hotl.dev~1turn/outcome/kind")
        .and_then(Value::as_str)
    {
        return kind;
    }
    match v.get("stopReason").and_then(Value::as_str) {
        Some("end_turn") => "done",
        Some("cancelled") => "cancelled",
        Some("max_turn_requests") => "turn_limit",
        Some("refusal") => "refused",
        _ => "error",
    }
}

/// Render a server message; returns whether it says a turn is running, or
/// `None` when it says nothing either way.
impl Attached {
    fn render(&mut self, msg: ServerMsg) -> Option<bool> {
        match msg {
            ServerMsg::PermissionRequest {
                req_id,
                summary,
                protected_why,
                ..
            } => {
                if let Some(why) = protected_why {
                    self.say(&format!("⚠ PROTECTED PATH — {why}"));
                }
                let prompt = format!("allow {summary}? [y/N] ");
                self.ask(&prompt);
                self.pending_ask = Some(Parked {
                    id: req_id,
                    kind: ParkedKind::ToolAsk,
                    prompt,
                });
                Some(true)
            }
            ServerMsg::EgressRequest { req_id, host } => {
                self.say(&format!(
                    "\nnetwork: reaching \"{host}\" was not in the approved command"
                ));
                self.say("this host is not in [network].allow");
                let prompt = "allow for this session? [y/N] ".to_string();
                self.ask(&prompt);
                self.pending_ask = Some(Parked {
                    id: req_id,
                    kind: ParkedKind::NetworkAsk { host },
                    prompt,
                });
                Some(true)
            }
            ServerMsg::QuestionRequest { req_id, question } => {
                let prompt = question_text(req_id, &question);
                self.ask(&prompt);
                self.pending_ask = Some(Parked {
                    id: req_id,
                    kind: ParkedKind::Question {
                        options: question.options.into_iter().map(|o| o.label).collect(),
                        multi: question.multi,
                    },
                    prompt,
                });
                Some(true)
            }
            ServerMsg::Update(update) => {
                self.render_update(&update);
                Some(true)
            }
            ServerMsg::Response { id, result } => {
                let Some(pos) = self.prompts.iter().position(|p| *p == id) else {
                    if let Err(e) = result {
                        self.say(&format!("\n[{e}]"));
                    }
                    return None;
                };
                self.prompts.remove(pos);
                let kind = turn_end_kind(&result);
                if kind != "done" {
                    self.say(&format!("\n[turn ended: {kind}]"));
                }
                self.show_prompt();
                Some(!self.prompts.is_empty())
            }
        }
    }

    fn render_update(&mut self, update: &Update) {
        if let Update::Stream(Frame::TextDelta { text }) = update {
            let _ = write!(self.out, "{text}");
            let _ = self.out.flush();
            if !text.is_empty() {
                self.mid_line = !text.ends_with('\n');
                self.mid_line_on_err = false;
            }
            return;
        }
        if let Some(line) = update_line(update) {
            self.say(&line);
            self.mid_line = false;
        }
    }
}

/// One human-readable line for a `session/update` frame, or `None` for the
/// frames that are not lines: `text_delta` streams to stdout unadorned (the
/// answer itself), and `tool_done` says nothing when the tool succeeded.
///
/// Every `type` `wire::update_frame` can produce is handled here. `_ => None`
/// is reserved for deliberate omissions, each named — attach used to cover 4
/// of 13 variants and silently dropped the rest (§7).
/// INVARIANT: no streamable variant is dropped. Enforced by
/// `attach_renders_every_update_variant`.
fn update_line(update: &Update) -> Option<String> {
    Some(match update {
        // Streamed to stdout by the caller, not as a labelled line.
        Update::Stream(Frame::TextDelta { .. }) => return None,
        Update::Stream(Frame::ThinkingDelta { text }) => format!("· thinking: {text}"),
        Update::Stream(Frame::ToolStart { summary, .. }) => format!("\n· {summary}"),
        Update::Stream(Frame::ToolDone { ok, .. }) => {
            if !ok {
                "  (tool error — fed back to the model)".to_string()
            } else {
                // A tool that worked needs no line; the output speaks.
                return None;
            }
        }
        // 0061 decision 15: plain `attach` is a line printer, so a frame
        // every 250 ms would be one line per output line — spam, not
        // liveness. The console renders these on the card instead.
        Update::Stream(Frame::ToolProgress { .. } | Frame::ToolInputProgress { .. }) => {
            return None
        }
        Update::Stream(Frame::Compacting { items }) => {
            format!("(folding history — {items} items)")
        }
        Update::Stream(Frame::GoalEvaluating { turn }) => {
            format!("· evaluating goal (turn {turn})")
        }
        // 0061 T26: the same text the console shows.
        // 0061 T26: `-p --json` only today — the session server turns an
        // `Ask` into its own `ask` frame — but the text is the console's,
        // so a future broadcast reads the same on both surfaces.
        Update::Stream(Frame::AskDenied { summary }) => {
            format!("· ask skipped — no human was attached to answer: {summary}")
        }
        Update::Stream(Frame::QuestionNoHuman { header, .. }) => {
            format!("· question skipped — no human was attached to answer: {header}")
        }
        Update::Stream(Frame::ToolQueued { summary, ahead, .. }) => {
            format!("· queued: {summary} (behind {ahead})")
        }
        // Mirrors `tool_done`'s success exemption: a child that worked
        // needs no line (0039).
        Update::Stream(Frame::ChildTool { summary, ok, .. }) => match ok {
            None => format!("  ↳ {summary}"),
            Some(false) => "  ↳ (sub-agent tool error)".to_string(),
            Some(true) => return None,
        },
        Update::Stream(Frame::ToolDenied { name, .. }) => format!("· denied: {name}"),
        Update::Stream(Frame::ToolAutoAllowed { name, rule, .. }) => {
            format!("· auto-allowed {name} (rule: {rule})")
        }
        Update::Stream(Frame::ToolFlagged {
            summary,
            why,
            denied,
            ..
        }) => {
            if *denied {
                format!("⚑ refused: {summary} — {why}")
            } else {
                format!("⚑ allowed with notice: {summary} — {why}")
            }
        }
        Update::Stream(Frame::Retrying {
            attempt,
            max,
            reason,
            delay_ms,
            scope,
            ..
        }) => {
            // 0061 T15: the countdown is the liveness — nothing is
            // computing during a backoff. A scope off `sample` says whose
            // ladder it is; the sample one stays as it read before.
            let mut line = match max {
                Some(max) => format!("· retrying ({attempt}/{max})"),
                None => format!("· retrying (attempt {attempt})"),
            };
            if let Some(scope) = scope {
                if *scope != RetryScopeTag::Sample {
                    line.push_str(&format!(" [{}]", scope.as_str()));
                }
            }
            line.push_str(&format!(" — {reason}"));
            if let Some(ms) = delay_ms {
                if *ms > 0 {
                    line.push_str(&format!(" · in {}s", ms.div_ceil(1000)));
                }
            }
            line
        }
        Update::Stream(Frame::FallbackModel { model }) => format!("· model fallback → {model}"),
        Update::Stream(Frame::PromptQueued) => "· queued".to_string(),
        Update::Stream(Frame::FoldSkipped { reason }) => format!("(fold skipped: {reason})"),
        Update::Stream(Frame::ModelChanged {
            model, previous, ..
        }) => format!("· model → {model} (was {previous})"),
        Update::Stream(Frame::ModelSwitchSkipped { reason }) => {
            format!("· model not switched: {reason}")
        }
        Update::Stream(Frame::Notice { message }) => format!("· {message}"),
        Update::Stream(Frame::Compacted {
            degraded, focus, ..
        }) => {
            let focus = focus
                .as_ref()
                .map(|f| format!(" — focus: {f}"))
                .unwrap_or_default();
            if *degraded {
                format!("(context compacted — summary failed, earlier history dropped{focus})")
            } else {
                format!("(context compacted — earlier history summarized{focus})")
            }
        }
        Update::Stream(Frame::Cleared { count }) => format!("(cleared {count} old tool results)"),
        Update::Stream(Frame::TodosChanged { items }) => {
            let done = items
                .iter()
                .filter(|t| t.status == TodoStatus::Completed)
                .count();
            format!("· todos: {done}/{} done", items.len())
        }
        Update::Stream(Frame::GoalChanged { goal }) => match goal {
            Some(goal) => format!("· goal set: {goal}"),
            None => "· goal cleared".to_string(),
        },
        Update::Stream(Frame::MemoryChanged { note, bytes, .. }) => {
            format!("· remembered ({bytes} B): {note}")
        }
        Update::Stream(Frame::JobStarted {
            job, pid, command, ..
        }) => format!("· job {job} started (pid {pid}): {command}"),
        Update::Stream(Frame::JobDone { job, rc, secs, .. }) => {
            format!("· job {job} ended · rc {rc} · {secs}s")
        }
        Update::Report(AcpOnlyUpdate::MemoryReport {
            mode,
            path,
            bytes,
            cap,
            entries,
        }) => format!(
            "· memory ({mode}): {} note(s), {bytes} of {cap} B — {path}",
            entries.len()
        ),
        Update::Stream(Frame::GoalVerdict {
            verdict,
            reason,
            turns,
            usage,
            ..
        }) => {
            let mut line = format!(
                "· goal check (turn {turns}): {} — {reason}",
                verdict.as_str()
            );
            // Present since 0051; an older server omits it.
            if let Some(usage) = usage {
                line.push_str(&format!(
                    " · {} in / {} out",
                    usage.input_tokens, usage.output_tokens
                ));
            }
            line
        }
        Update::ModeChanged { mode } => format!("· permission mode → {mode}"),
        Update::ServerNotice { text } => format!("· {text}"),
        Update::Stream(Frame::CacheWarm { usage, cost_usd }) => {
            let read = usage.map(|u| u.cache_read_input_tokens).unwrap_or(0);
            match cost_usd {
                Some(c) => format!("· cache kept warm ({read} read, ${c:.2})"),
                None => format!("· cache kept warm ({read} read)"),
            }
        }
        Update::Unreadable { kind } => {
            format!("· could not read the {kind} update the engine sent")
        }
        _ => return None,
    })
}

async fn detach(client: &mut AcpClient, state: &mut Attached) -> i32 {
    let _ = client.request("session/close", json!({}));
    let _ = client.flushed().await;
    state.say("\n(detached — session still running; `hotl attach` to return)");
    0
}

#[cfg(test)]
mod tests {
    fn line_of(v: &Value) -> Option<String> {
        update_line(&Update::read(v.clone()))
    }

    #[test]
    fn attach_takes_json_and_one_id() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_args(&a(&["--json"])),
            Ok(AttachArgs {
                json: true,
                id: None
            })
        );
        assert_eq!(
            parse_args(&a(&["01ABC"])),
            Ok(AttachArgs {
                json: false,
                id: Some("01ABC".into())
            })
        );
        assert_eq!(
            parse_args(&a(&["01ABC", "01DEF"])),
            Err("unknown argument `01DEF`".to_string())
        );
        assert_eq!(
            parse_args(&a(&["--jsn"])),
            Err("unknown argument `--jsn`".to_string())
        );
    }

    #[test]
    fn a_session_closing_with_a_held_line_says_it_was_not_sent() {
        let mut state = Attached::default();
        assert_eq!(closed_message(&state), "\n(session closed)");
        state.held = Some("why did it fail?".into());
        let msg = closed_message(&state);
        assert!(
            msg.contains("held message not sent: \"why did it fail?\""),
            "{msg}"
        );
    }

    #[test]
    fn a_frame_that_does_not_read_gets_a_line_naming_its_kind() {
        assert_eq!(
            line_of(&json!({"type": "tool_done", "id": "t1", "ok": "no"})).as_deref(),
            Some("· could not read the tool_done update the engine sent")
        );
        assert_eq!(
            line_of(&json!({"type": "a_newer_kind"})).as_deref(),
            Some("· could not read the a_newer_kind update the engine sent")
        );
    }

    use super::*;
    use hotl_engine::EngineEvent;

    /// Every streamable engine event, for coverage assertions.
    fn every_streamable_event() -> Vec<EngineEvent> {
        vec![
            EngineEvent::TextDelta("hi".into()),
            EngineEvent::ThinkingDelta("mm".into()),
            EngineEvent::ToolStart {
                id: "t1".into(),
                name: "read".into(),
                summary: "read ./x".into(),
                input: serde_json::Value::Null,
            },
            EngineEvent::ToolDone {
                id: "t1".into(),
                name: "read".into(),
                ok: true,
                lines: 3,
                bytes: 5,
                output: String::new(),
                before: None,
            },
            EngineEvent::ToolProgress {
                id: "t1".into(),
                name: "bash".into(),
                tail: "Compiling hotl-engine".into(),
                lines: 12,
                bytes: 480,
            },
            EngineEvent::ToolInputProgress {
                calls: 1,
                bytes: 4096,
            },
            EngineEvent::ToolQueued {
                id: "t1".into(),
                name: "bash".into(),
                summary: "bash: cargo test".into(),
                ahead: 2,
            },
            EngineEvent::GoalEvaluating { turn: 3 },
            EngineEvent::Compacting { items: 42 },
            EngineEvent::ToolDenied {
                id: "t2".into(),
                name: "write".into(),
            },
            EngineEvent::ToolAutoAllowed {
                id: "t3".into(),
                name: "bash".into(),
                rule: "ls*".into(),
            },
            EngineEvent::ToolFlagged {
                id: "t4".into(),
                name: "write".into(),
                summary: "write Makefile".into(),
                why: "protected write".into(),
                denied: false,
            },
            EngineEvent::ToolFlagged {
                id: "t5".into(),
                name: "write".into(),
                summary: "write /outside".into(),
                why: "outside-session write".into(),
                denied: true,
            },
            // Both `child_tool` phases; the done phase uses `ok: false`
            // because done-ok is a deliberate `None` (asserted below).
            EngineEvent::ChildTool {
                parent_id: "t1".into(),
                id: "c1".into(),
                name: "read".into(),
                summary: "read ./x".into(),
                ok: None,
                tokens: None,
            },
            EngineEvent::ChildTool {
                parent_id: "t1".into(),
                id: "c1".into(),
                name: "read".into(),
                summary: String::new(),
                ok: Some(false),
                tokens: None,
            },
            EngineEvent::Retrying {
                attempt: 1,
                max: 5,
                reason: "429".into(),
                delay_ms: 1_500,
                status: Some(429),
                request_id: None,
                scope: hotl_engine::RetryScope::Sample,
                discarded_partial: false,
            },
            EngineEvent::FallbackModel { model: "m2".into() },
            EngineEvent::PromptQueued,
            EngineEvent::CacheWarmed {
                usage: hotl_types::TokenUsage::default(),
                cost_usd: Some(0.03),
            },
            EngineEvent::Compacted {
                degraded: false,
                focus: None,
                usage: hotl_types::TokenUsage::default(),
                estimate: 0,
            },
            EngineEvent::FoldSkipped {
                reason: "nothing".into(),
            },
            EngineEvent::ModelChanged {
                model: "openai/gpt-5".into(),
                previous: "m".into(),
                context_tokens: 12,
                context_window: 200_000,
            },
            EngineEvent::ModelSwitchSkipped {
                reason: "too big".into(),
            },
            EngineEvent::Notice {
                message: "heads up".into(),
            },
            EngineEvent::TodosChanged { items: Vec::new() },
            EngineEvent::GoalChanged {
                condition: Some("tests pass".into()),
            },
            EngineEvent::GoalChanged { condition: None },
            EngineEvent::GoalVerdict {
                verdict: hotl_engine::GoalVerdictKind::NotYet,
                reason: "no commit yet".into(),
                turns: 1,
                usage: hotl_types::TokenUsage::default(),
                evidence: Vec::new(),
            },
        ]
    }

    /// §7: attach rendered 4 of 13 variants, so an attached human silently
    /// missed denials, auto-allow rules, retries, fallbacks, queued prompts,
    /// todos, and thinking. Rendering *from* the shared frame means a new
    /// variant can never be dropped on this surface alone again.
    #[test]
    fn attach_renders_every_update_variant() {
        // The two deliberate `None`s, each for a stated reason: `text_delta`
        // is the answer itself (streamed to stdout unadorned), and a tool that
        // *succeeded* needs no line — its output already spoke.
        // `tool_progress` is exempt by decision 15: a tail row is a console
        // affordance, and a line printer cannot show one without spamming;
        // `tool_input_progress` (0062 T3) likewise is a moving byte count.
        let exempt = [
            "text_delta",
            "tool_done",
            "tool_progress",
            "tool_input_progress",
        ];
        for e in every_streamable_event() {
            let Some(frame) = crate::wire::update_frame(&e) else {
                continue;
            };
            if exempt.contains(&frame["type"].as_str().unwrap_or("")) {
                continue;
            }
            assert!(
                line_of(&frame).is_some(),
                "attach drops `{}`",
                frame["type"]
            );
        }
        // A tool that failed does get a line — the exemption is about success.
        let failed = crate::wire::update_frame(&EngineEvent::ToolDone {
            id: "t1".into(),
            name: "read".into(),
            ok: false,
            lines: 1,
            bytes: 4,
            output: String::new(),
            before: None,
        })
        .unwrap();
        assert!(line_of(&failed).is_some(), "a tool error must be shown");
    }

    /// 0039: `child_tool` mirrors `tool_done`'s success exemption per phase —
    /// something the blanket exempt list above cannot express.
    #[test]
    fn child_tool_lines_follow_the_tool_done_success_exemption() {
        let frame = |summary: &str, ok: Option<bool>| {
            crate::wire::update_frame(&EngineEvent::ChildTool {
                parent_id: "t1".into(),
                id: "c1".into(),
                name: "read".into(),
                summary: summary.into(),
                ok,
                tokens: None,
            })
            .unwrap()
        };
        assert_eq!(
            line_of(&frame("read ./x", None)).as_deref(),
            Some("  ↳ read ./x")
        );
        assert!(
            line_of(&frame("", Some(true))).is_none(),
            "a child that worked needs no line"
        );
        assert_eq!(
            line_of(&frame("", Some(false))).as_deref(),
            Some("  ↳ (sub-agent tool error)")
        );
    }

    #[test]
    fn only_a_whole_yes_line_allows_an_attached_ask() {
        let ask = Parked {
            id: 4,
            kind: ParkedKind::ToolAsk,
            prompt: String::new(),
        };
        for line in [
            "a",
            "A",
            "allow",
            "always",
            "yes please",
            "yy",
            "ok",
            "try y",
        ] {
            assert_eq!(
                route(line, true, Some(&ask)),
                Action::AnswerAsk {
                    parked: ask.clone(),
                    allow: false
                },
                "{line:?}"
            );
        }
    }

    #[test]
    fn typed_lines_route_correctly() {
        let ask = Parked {
            id: 4,
            kind: ParkedKind::ToolAsk,
            prompt: String::new(),
        };
        assert_eq!(route("/stop", false, None), Action::Stop);
        assert_eq!(
            route("y", false, Some(&ask)),
            Action::AnswerAsk {
                parked: ask.clone(),
                allow: true
            }
        );
        assert_eq!(
            route("no", false, Some(&ask)),
            Action::AnswerAsk {
                parked: ask.clone(),
                allow: false
            }
        );
        // An egress ask routes the same way but answers a different method —
        // the kind travels with the id so it can never be mis-routed.
        let egress = Parked {
            id: 5,
            kind: ParkedKind::NetworkAsk {
                host: "registry.npmjs.org".into(),
            },
            prompt: String::new(),
        };
        assert_eq!(
            route("y", false, Some(&egress)),
            Action::AnswerAsk {
                parked: egress,
                allow: true
            }
        );
        assert_eq!(route("", false, None), Action::Nothing);
        assert_eq!(route("hi", true, None), Action::Steer("hi".into()));
        assert_eq!(route("hi", false, None), Action::Prompt("hi".into()));
    }

    #[test]
    fn a_bang_line_runs_locally_and_is_never_a_prompt() {
        assert_eq!(
            route("!git status", false, None),
            Action::Shell("git status".into())
        );
        assert_eq!(
            route("! ls -la ", true, None),
            Action::Shell("ls -la".into())
        );
        assert_eq!(route("!", false, None), Action::ShellUsage);
        assert_eq!(route("!   ", true, None), Action::ShellUsage);
    }

    #[test]
    fn a_bang_line_with_an_ask_parked_leaves_the_ask_parked() {
        let ask = Parked {
            id: 4,
            kind: ParkedKind::ToolAsk,
            prompt: "allow x? [y/N] ".into(),
        };
        assert_eq!(route("!ls", false, Some(&ask)), Action::Shell("ls".into()));
        assert_eq!(route("!", true, Some(&ask)), Action::ShellUsage);
        assert!(matches!(
            route("y", false, Some(&ask)),
            Action::AnswerAsk { allow: true, .. }
        ));
    }

    async fn drive_lines(lines: &[&str]) -> Vec<Value> {
        drive_lines_into(lines, &mut Attached::default()).await
    }

    async fn drive_lines_into(lines: &[&str], state: &mut Attached) -> Vec<Value> {
        use tokio::io::AsyncReadExt;
        let (client_w, mut observe) = tokio::io::duplex(1 << 20);
        let (_server_far, server_near) = tokio::io::duplex(1 << 16);
        let mut client = AcpClient::new(client_w);
        client.set_session_id("s");
        let mut server = line_reader(server_near);
        let (tx, mut rx) = mpsc::channel::<String>(8);
        for line in lines {
            tx.send(format!("{line}\n")).await.unwrap();
        }
        drop(tx);
        let (_itx, mut irx) = mpsc::channel::<()>(1);
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            drive(&mut client, &mut server, &mut rx, &mut irx, state),
        )
        .await
        .expect("attach never detached");
        assert_eq!(code, 0);
        drop(client);
        let mut sent = String::new();
        observe.read_to_string(&mut sent).await.unwrap();
        sent.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn methods(sent: &[Value]) -> Vec<&str> {
        sent.iter()
            .filter_map(|m| m.get("method").and_then(Value::as_str))
            .collect()
    }

    async fn drive_until_interrupt(
        lines: &[&str],
        ready: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> (i32, Vec<Value>) {
        use tokio::io::AsyncReadExt;
        let (client_w, mut observe) = tokio::io::duplex(1 << 20);
        let (_server_far, server_near) = tokio::io::duplex(1 << 16);
        let mut client = AcpClient::new(client_w);
        client.set_session_id("s");
        let mut server = line_reader(server_near);
        let (tx, mut rx) = mpsc::channel::<String>(8);
        for line in lines {
            tx.send(format!("{line}\n")).await.unwrap();
        }
        let (itx, mut irx) = mpsc::channel::<()>(4);
        tokio::spawn(async move {
            ready.await;
            let _ = itx.send(()).await;
            std::future::pending::<()>().await;
        });
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drive(
                &mut client,
                &mut server,
                &mut rx,
                &mut irx,
                &mut Attached::default(),
            ),
        )
        .await
        .expect("Ctrl-C did not end attach");
        drop(tx);
        drop(client);
        let mut sent = String::new();
        observe.read_to_string(&mut sent).await.unwrap();
        let sent = sent
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (code, sent)
    }

    #[hotl_test_macros::test]
    async fn ctrl_c_with_nothing_running_detaches() {
        let (code, sent) = drive_until_interrupt(&[], async {}).await;
        assert_eq!(code, 130);
        assert!(methods(&sent).contains(&"session/close"), "{sent:?}");
    }

    #[cfg(unix)]
    #[hotl_test_macros::test]
    async fn ctrl_c_while_a_bang_runs_kills_it_and_shares_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let pid_file = dir.path().join("pid");
        let line = format!(
            "!echo $$ > '{p}.tmp' && mv '{p}.tmp' '{p}'; sleep 2; touch '{m}'",
            p = pid_file.display(),
            m = marker.display()
        );
        let started = std::time::Instant::now();
        let ready = {
            let pid_file = pid_file.clone();
            async move {
                hotl_platform::testing::wait::value("the ! command to start", || {
                    hotl_platform::testing::wait::pid_in(&pid_file)
                })
                .await;
            }
        };
        let (code, sent) = drive_until_interrupt(&[&line], ready).await;
        assert_eq!(code, 130);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(
            !methods(&sent).contains(&"_hotl/session/shell_note"),
            "{sent:?}"
        );
        let pgid = hotl_platform::testing::wait::pid_in(&pid_file).unwrap();
        hotl_platform::testing::wait::until("the ! command's process group to end", || {
            hotl_platform::testing::wait::group_is_gone(pgid)
        })
        .await;
        assert!(!marker.exists(), "the ! command outlived Ctrl-C");
    }

    #[hotl_test_macros::test]
    async fn stdin_closing_while_a_bang_runs_still_shares_its_output_before_detaching() {
        let sent = drive_lines(&["!sleep 0.3; echo late-0085"]).await;
        assert_eq!(
            methods(&sent),
            vec!["_hotl/session/shell_note", "session/close"],
            "{sent:?}"
        );
        assert!(
            sent[0]["params"]["output"]
                .as_str()
                .unwrap()
                .contains("late-0085"),
            "{sent:?}"
        );
    }

    #[hotl_test_macros::test]
    async fn a_prompt_typed_during_a_bang_goes_after_its_note() {
        let sent = drive_lines(&["!sleep 0.3; echo first-0085", "what did it say"]).await;
        assert_eq!(
            methods(&sent),
            vec![
                "_hotl/session/shell_note",
                "session/prompt",
                "session/close"
            ],
            "{sent:?}"
        );
        assert_eq!(sent[1]["params"]["prompt"][0]["text"], "what did it say");
    }

    #[hotl_test_macros::test]
    async fn a_second_line_during_a_bang_replaces_the_held_one() {
        let sent = drive_lines(&["!sleep 0.3", "first try", "second try"]).await;
        assert_eq!(
            methods(&sent),
            vec![
                "_hotl/session/shell_note",
                "session/prompt",
                "session/close"
            ],
            "{sent:?}"
        );
        assert_eq!(sent[1]["params"]["prompt"][0]["text"], "second try");
    }

    #[test]
    fn a_shell_result_after_the_prompt_marker_starts_on_a_fresh_line() {
        let (mut state, out, err) = captured();
        state.show_prompt();
        assert_eq!(err.text(), "\n❯ ");
        let mid = state.close_line();
        assert_eq!(err.text(), "\n❯ \n");
        assert_eq!(shell_text("ls", "a", mid), "$ ls\na\n");
        assert_eq!(out.text(), "");
    }

    #[test]
    fn a_line_left_open_on_stderr_is_closed_on_stderr_and_stdout_keeps_only_the_answer() {
        let (mut state, out, err) = captured();
        state.ask("allow bash: ls? [y/N] ");
        state.fresh_line();
        assert_eq!(out.text(), "");
        assert_eq!(err.text(), "allow bash: ls? [y/N] \n");
        state.render_update(&Update::read(
            json!({"type": "text_delta", "text": "the answer"}),
        ));
        state.fresh_line();
        assert_eq!(out.text(), "the answer\n");
        assert_eq!(err.text(), "allow bash: ls? [y/N] \n");
    }

    #[hotl_test_macros::test]
    async fn a_held_line_released_mid_turn_is_a_steer_after_the_note() {
        use tokio::io::AsyncReadExt;
        let (client_w, mut observe) = tokio::io::duplex(1 << 16);
        let mut client = AcpClient::new(client_w);
        let mut state = Attached {
            shell_running: Some("ls".into()),
            held: Some("also check tests".into()),
            turn_running: true,
            ..Attached::default()
        };
        on_shell_done(
            ("ls".into(), String::new(), json!({"command": "ls"})),
            &mut client,
            &mut state,
        )
        .await;
        drop(client);
        let mut sent = String::new();
        observe.read_to_string(&mut sent).await.unwrap();
        let sent: Vec<Value> = sent
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            methods(&sent),
            vec!["_hotl/session/shell_note", "_hotl/session/steer"]
        );
        assert_eq!(sent[1]["params"]["text"], "also check tests");
        assert!(state.held.is_none() && state.shell_running.is_none());
    }

    #[test]
    fn a_held_line_names_the_command_and_says_when_it_replaces() {
        let mut state = Attached {
            shell_running: Some("make".into()),
            ..Attached::default()
        };
        assert_eq!(
            hold(&mut state, "first".into()),
            "[waiting for !make — \"first\" goes next]"
        );
        assert_eq!(
            hold(&mut state, "second".into()),
            "[waiting for !make — \"second\" goes next (replaced the earlier held message)]"
        );
        assert_eq!(state.held.as_deref(), Some("second"));
    }

    #[test]
    fn a_shell_result_starts_on_a_fresh_line() {
        assert_eq!(shell_text("ls", "a\nb", false), "$ ls\na\nb\n");
        assert_eq!(shell_text("true", "", true), "\n$ true\n");
    }

    #[hotl_test_macros::test]
    async fn session_output_prints_while_a_bang_runs() {
        let (shell_tx, mut shell_rx) = mpsc::unbounded_channel::<ShellDone>();
        let (server_tx, mut server_rx) = mpsc::unbounded_channel::<Value>();
        spawn_bang(
            "sleep 1; echo late".into(),
            std::path::PathBuf::from("."),
            tokio_util::sync::CancellationToken::new(),
            shell_tx,
        );
        server_tx
            .send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "usage_update"}}}))
            .unwrap();
        let mut order = Vec::new();
        for _ in 0..2 {
            tokio::select! {
                Some(_) = server_rx.recv() => order.push("server"),
                Some(done) = shell_rx.recv() => {
                    assert!(done.1.contains("late"), "{}", done.1);
                    order.push("shell");
                }
            }
        }
        assert_eq!(order, vec!["server", "shell"]);
    }

    #[test]
    fn a_bang_run_prints_its_output_and_builds_the_note() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker-0084-attach"), "").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (shown, params) = rt.block_on(bang(
            "ls; exit 3",
            dir.path(),
            tokio_util::sync::CancellationToken::new(),
        ));
        rt.shutdown_background();
        assert!(shown.contains("marker-0084-attach"), "{shown}");
        assert!(shown.ends_with("[exit 3]"), "{shown}");
        assert_eq!(params["command"], "ls; exit 3");
        assert_eq!(params["exitCode"], 3);
        assert_eq!(params["end"], "exited");
        assert!(
            params["output"]
                .as_str()
                .unwrap()
                .contains("marker-0084-attach"),
            "{params}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_killed_bang_run_shares_the_signal() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (shown, params) = rt.block_on(bang(
            "echo hi; kill -TERM $$",
            std::path::Path::new("."),
            tokio_util::sync::CancellationToken::new(),
        ));
        rt.shutdown_background();
        assert!(shown.ends_with("[killed by SIGTERM]"), "{shown}");
        assert!(
            params["output"]
                .as_str()
                .unwrap()
                .ends_with("[killed by SIGTERM]"),
            "{params}"
        );
        assert!(params["exitCode"].is_null(), "{params}");
        assert_eq!(params["end"], "signaled");
    }

    fn usage_update() -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s",
            "update": {"sessionUpdate": "usage_update", "used": 1, "size": 2}}})
    }

    #[test]
    fn a_turn_someone_else_started_ends_on_its_usage_update() {
        let mut state = Attached::default();
        state.on_server(&json!({"jsonrpc": "2.0", "method": "_hotl/session/update",
            "params": {"sessionId": "s", "update": {"type": "prompt_queued"}}}));
        assert!(state.turn_running);
        state.on_server(&usage_update());
        assert!(
            !state.turn_running,
            "a typed line is a prompt again, not a steer"
        );
    }

    #[test]
    fn our_prompt_ends_on_its_reply_and_a_steer_ack_changes_nothing() {
        let mut state = Attached {
            prompts: vec![3],
            turn_running: true,
            ..Attached::default()
        };
        state.on_server(&usage_update());
        assert!(
            state.turn_running,
            "the reply, not the usage, ends our turn"
        );
        state.on_server(&json!({"jsonrpc": "2.0", "id": 4, "result": {"queued": true}}));
        assert!(state.turn_running);
        state.on_server(&json!({"jsonrpc": "2.0", "id": 3, "result": {"stopReason": "end_turn"}}));
        assert!(!state.turn_running);
        assert!(state.prompts.is_empty());
    }

    #[test]
    fn the_turn_end_kind_prefers_the_hotl_outcome() {
        assert_eq!(
            turn_end_kind(&Ok(json!({"stopReason": "end_turn",
                "_meta": {"hotl.dev/turn": {"outcome": {"kind": "doom_loop"}}}}))),
            "doom_loop"
        );
        assert_eq!(
            turn_end_kind(&Ok(json!({"stopReason": "cancelled"}))),
            "cancelled"
        );
        assert_eq!(turn_end_kind(&Err("boom".into())), "error");
    }

    #[test]
    fn a_server_notice_gets_a_line() {
        assert_eq!(
            line_of(&json!({"type": "server_notice", "text": "1 parked ask(s) expired"}))
                .as_deref(),
            Some("· 1 parked ask(s) expired")
        );
    }

    #[hotl_test_macros::test]
    async fn attach_json_prints_one_object_per_live_session() {
        use crate::run_status::{RunState, RunStatus};
        let ids: Vec<String> = ["a", "b"]
            .iter()
            .map(|tag| format!("aj-{tag}-{}", std::process::id()))
            .collect();
        let statuses: Vec<RunStatus> = ids
            .iter()
            .zip([RunState::Idle, RunState::Waiting])
            .map(|(id, state)| RunStatus {
                run_id: id.clone(),
                session_id: format!("stored-{id}"),
                pid: 7,
                cwd: std::env::temp_dir(),
                name: Some(format!("name of {id}")),
                version: "1.2.3".into(),
                started_at_ms: 99,
                state,
            })
            .collect();
        let listeners: Vec<_> = ids
            .iter()
            .map(|id| hotl_platform::IPC.bind_private(id).unwrap())
            .collect();
        for status in &statuses {
            crate::run_status::write(status).unwrap();
        }
        let lines = live_json();
        for id in &ids {
            crate::run_status::remove(id);
            if let Some(p) = hotl_platform::IPC.artifact_path(id) {
                let _ = std::fs::remove_file(p);
            }
        }
        drop(listeners);
        let ours: Vec<RunStatus> = lines
            .iter()
            .filter_map(|line| serde_json::from_str::<RunStatus>(line).ok())
            .filter(|s| ids.contains(&s.run_id))
            .collect();
        assert_eq!(ours, statuses, "{lines:?}");
        assert!(lines.iter().all(|line| !line.contains('\n')), "{lines:?}");
    }

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn captured() -> (Attached, Captured, Captured) {
        let out = Captured::default();
        let err = Captured::default();
        let state = Attached {
            out: Box::new(out.clone()),
            err: Box::new(err.clone()),
            ..Attached::default()
        };
        (state, out, err)
    }

    fn question_frame(id: u64, multi: bool) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": {
            "sessionId": "s", "mode": "form", "message": "Scope: How far?",
            "requestedSchema": {"type": "object", "properties": {}},
            "_meta": {"hotl.dev/question": {"header": "Scope", "prompt": "How far?",
                "options": [{"label": "MVP"}, {"label": "Full"}, {"label": "Docs only"}],
                "multi": multi}}}})
    }

    async fn answer(lines: &[&str], multi: bool) -> (Vec<Value>, String) {
        use tokio::io::AsyncReadExt;
        let (client_w, mut observe) = tokio::io::duplex(1 << 16);
        let mut client = AcpClient::new(client_w);
        let (mut state, _out, err) = captured();
        let frame = question_frame(7, multi);
        if let Some(msg) = hotl_tui::client::decode(&frame) {
            client.note_server_msg(&msg);
        }
        state.on_server(&frame);
        let (shell_tx, _shell_rx) = mpsc::unbounded_channel::<ShellDone>();
        for line in lines {
            assert!(!on_input(line, &mut client, &mut state, &shell_tx).await);
        }
        drop(client);
        let mut sent = String::new();
        observe.read_to_string(&mut sent).await.unwrap();
        let sent = sent
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (sent, err.text())
    }

    const QUESTION_TEXT: &str = "\nquestion #7: Scope: How far?\n  1. MVP\n  2. Full\n  3. Docs only\nanswer with a number, or type your own answer: ";

    fn closing_notice(ids: &[u64]) -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s",
            "update": {"sessionUpdate": "notice", "severity": "warning",
                "title": "question #7 was answered from another terminal",
                "_meta": {"hotl.dev/closed": ids}}}})
    }

    #[test]
    fn a_parked_item_answered_elsewhere_is_dropped_and_the_next_line_is_a_prompt() {
        let (mut other, _, _) = captured();
        other.on_server(&question_frame(7, false));
        other.on_server(&closing_notice(&[3]));
        assert!(
            other.pending_ask.is_some(),
            "another item's notice keeps it"
        );
        let (mut state, _out, err) = captured();
        state.on_server(&question_frame(7, false));
        state.on_server(&closing_notice(&[7]));
        assert_eq!(state.pending_ask, None);
        assert!(!state.mid_line);
        assert!(
            err.text()
                .ends_with("answer with a number, or type your own answer: \n· question #7 was answered from another terminal\n"),
            "{:?}",
            err.text()
        );
        assert_eq!(
            route("now run the linter", false, state.pending_ask.as_ref()),
            Action::Prompt("now run the linter".into())
        );
    }

    #[test]
    fn a_question_is_printed_with_numbered_options_and_parked() {
        let (mut state, out, err) = captured();
        state.on_server(&question_frame(7, false));
        assert_eq!(err.text(), QUESTION_TEXT);
        assert_eq!(out.text(), "");
        assert_eq!(
            state.pending_ask,
            Some(Parked {
                id: 7,
                kind: ParkedKind::Question {
                    options: vec!["MVP".into(), "Full".into(), "Docs only".into()],
                    multi: false,
                },
                prompt: QUESTION_TEXT.into(),
            })
        );
        assert!(state.turn_running);
        assert!(state.mid_line);
    }

    #[hotl_test_macros::test]
    async fn a_number_answers_a_parked_question_with_that_option() {
        let (sent, _) = answer(&["2"], false).await;
        assert_eq!(
            sent,
            vec![
                json!({"jsonrpc": "2.0", "id": 7, "result": {"action": "accept", "content": {"answer": "Full"}}})
            ]
        );
        let (sent, _) = answer(&["3, 1,3"], true).await;
        assert_eq!(
            sent[0]["result"],
            json!({"action": "accept", "content": {"answer": ["Docs only", "MVP"]}})
        );
        let (sent, _) = answer(&["1,2"], false).await;
        assert_eq!(
            sent[0]["result"],
            json!({"action": "accept", "content": {"other": "1,2"}})
        );
    }

    #[hotl_test_macros::test]
    async fn free_text_answers_a_parked_question() {
        let (sent, err) = answer(&["", "only the parser"], false).await;
        assert_eq!(err, format!("{QUESTION_TEXT}{QUESTION_TEXT}"));
        assert_eq!(
            sent,
            vec![
                json!({"jsonrpc": "2.0", "id": 7, "result": {"action": "accept", "content": {"other": "only the parser"}}})
            ]
        );
        let (sent, _) = answer(&["9"], false).await;
        assert_eq!(
            sent[0]["result"],
            json!({"action": "accept", "content": {"other": "9"}})
        );
        let (sent, _) = answer(&["only the parser", "y"], false).await;
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1]["method"], "_hotl/session/steer");
    }

    #[hotl_test_macros::test]
    async fn status_lines_go_to_stderr() {
        let (mut state, out, err) = captured();
        drive_lines_into(&["!echo shown-0100"], &mut state).await;
        let err = err.text();
        let out = out.text();
        assert!(err.contains("[running !echo shown-0100…]"), "{err}");
        assert!(
            err.contains("(detached — session still running; `hotl attach` to return)"),
            "{err}"
        );
        assert!(out.contains("$ echo shown-0100\nshown-0100\n"), "{out}");
        assert!(
            !out.contains("running") && !out.contains("detached"),
            "{out}"
        );

        let (mut state, out, err) = captured();
        let (client_w, _observe) = tokio::io::duplex(1 << 16);
        let mut client = AcpClient::new(client_w);
        let (server_far, server_near) = tokio::io::duplex(1 << 16);
        drop(server_far);
        let mut server = line_reader(server_near);
        let (_tx, mut rx) = mpsc::channel::<String>(1);
        let (_itx, mut irx) = mpsc::channel::<()>(1);
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drive(&mut client, &mut server, &mut rx, &mut irx, &mut state),
        )
        .await
        .expect("a closed server ends attach");
        assert_eq!(code, 0);
        assert_eq!(err.text(), "\n(session closed)\n");
        assert_eq!(out.text(), "");
    }

    #[test]
    fn the_compacted_and_todos_lines_read_as_headless_does() {
        assert_eq!(
            line_of(&json!({"type": "compacted"})).as_deref(),
            Some("(context compacted — earlier history summarized)")
        );
        assert_eq!(
            line_of(&json!({"type": "compacted", "degraded": true, "focus": "tests"})).as_deref(),
            Some("(context compacted — summary failed, earlier history dropped — focus: tests)")
        );
        assert_eq!(
            line_of(&json!({"type": "todos_changed", "items": [
                {"content": "a", "status": "completed"},
                {"content": "b", "status": "in_progress"},
                {"content": "c", "status": "pending"}
            ]}))
            .as_deref(),
            Some("· todos: 1/3 done")
        );
    }
}
