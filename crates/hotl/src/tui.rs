//! Bare `hotl` — terminal runtime for the execute console. All decisions live
//! in `hotl-tui` (pure Elm core); this file owns the I/O: raw mode, the event
//! loop, `$EDITOR` suspension, and the in-process duplex to `acp::serve`. The
//! TUI is a pure ACP client — it never touches the engine directly.

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use hotl_theme::Palette;
use hotl_tui::app::{Cmd, Msg, State};
use hotl_tui::client::{
    exec_wire_cmd, read_server_msg, translate, AcpClient, FrameReader, ServerMsg,
};
use hotl_tui::frame::Update;
use hotl_tui::view::{view, TranscriptCache};

use crate::term::TerminalGuard;
use serde_json::{json, Value};
use tokio::io::{DuplexStream, ReadHalf};
use tokio::sync::mpsc;

type ServerReader = FrameReader<ReadHalf<DuplexStream>>;
type Client = AcpClient;

pub(crate) async fn tui_main(
    args: Vec<String>,
    loaded: Result<crate::config::Config, crate::config::ConfigError>,
) -> i32 {
    use std::io::IsTerminal;
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        eprintln!(
            "hotl: the console TUI needs a terminal — use `hotl -p \"prompt\"` for scripted runs"
        );
        return 2;
    }
    let colors = crate::term::color_env();
    if let Some(why) = crate::term::full_screen_refusal(
        "the console TUI",
        colors.term.as_deref(),
        colors.is_windows,
    ) {
        eprintln!("hotl: {why}");
        return 2;
    }
    let tui_args = match parse_tui_args(&args) {
        Ok(a) => a,
        Err(code) => return code,
    };
    let cfg = crate::config::Config::or_refuse(loaded);
    if let Some(lines) = pre_screen_refusal(
        &cfg,
        &hotl_platform::EnvSecrets,
        &crate::agent::paths::config_dir(),
    ) {
        for line in lines {
            eprintln!("{line}");
        }
        return 1;
    }
    crate::agent::scaffold::container::warm_sandbox_probe(&cfg);
    // Prompt-history tail, loaded (and startup-compacted) before the screen is
    // taken; the store is handed to the loop to append each submitted prompt.
    // Startup-only on purpose — `/reload` does not re-read `[history]`.
    let (history_store, history) =
        crate::history::History::load(&cfg.history, &crate::agent::paths::data_dir());
    // Deferred to a transcript notice: with the composer painted immediately
    // (0033 Task 8b), a stderr line would only flash under the alt screen.
    let first_run_hint = crate::setup::first_run_hint(&crate::agent::paths::config_dir());
    // The same read `/reload` repeats. Warnings print as plain lines here,
    // before the alternate screen owns stdout; on reload they become notices.
    let settings = client_settings(&cfg);
    for w in &settings.warnings {
        eprintln!("hotl: {w}");
    }
    let color = hotl_theme::color_choice(&colors);
    if let Some(w) = &color.warning {
        eprintln!("hotl: {w}");
    }
    let depth = color.depth;
    let config_path = watch_types::HotlConfig::path();
    let first_palette =
        crate::theme_switch::should_ask(config_path.as_deref(), &crate::agent::paths::data_dir());
    let mut palette_ask =
        crate::theme_switch::PaletteAsk::new(first_palette, &crate::agent::paths::data_dir());

    // Armed before the screen is taken: a signal or panic between here and
    // the guard's `Drop` must not strand the terminal in raw mode.
    crate::term::restore_on_panic();
    crate::term::trap_signals();
    let mut guard = match TerminalGuard::enter(settings.mouse) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("hotl: {e}");
            return 1;
        }
    };
    let keys_gate = Arc::new(KeyGate::default());
    let mut keys = spawn_key_reader(keys_gate.clone());

    // 0033 Task 8b: paint the composer NOW and hydrate behind it. Nothing
    // about session hydration is a render dependency — the one true
    // sequencing constraint (session-start items commit before the first
    // prompt commit) gates the first *send*, and sends only exist in the
    // post-open loop. The neutral state renders NO mode badge (never a
    // guessed one) and a quiet "starting" strip.
    let mut state = State::new(settings.vim_mode, String::new());
    state.shift_enter = guard.keyboard_flags();
    state.bell_on_ask = settings.bell_on_ask;
    state.mode = String::new();
    state.density = settings.density;
    state.measure = settings.measure;
    state.editor.load_history(history);
    state.theme_name = crate::theme_switch::active_name(&settings.theme);
    if first_palette {
        state.theme_picker = Some(hotl_tui::app::ThemePicker::open(
            crate::theme_switch::DEFAULT_PRESET,
            true,
        ));
    }
    let mut palette = settings.palette;
    let mut cache = TranscriptCache::default();
    let mut pastes = Pastes::new(PasteDir::new(std::env::temp_dir()));
    let opened = pre_open_loop(
        |state, palette, cache| {
            guard
                .terminal
                .draw(|f| paint(f, state, palette, cache, depth))
                .map(drop)
        },
        PreOpen {
            state: &mut state,
            palette: &mut palette,
            cache: &mut cache,
            keys: &mut keys,
            pastes: &mut pastes,
            palette_ask: &mut palette_ask,
            theme: &settings.theme,
            config_path: config_path.as_deref(),
            copy_on_select: settings.copy_on_select,
        },
        open_session(tui_args, cfg),
    )
    .await;
    let (mut client, mut reader, model, opened, server) = match opened {
        Ok(o) => o,
        Err(leave) => {
            drop(guard);
            print_unshown_panic();
            if let Some(e) = leave.message {
                eprintln!("hotl: {e}");
            }
            return leave.code;
        }
    };
    seed_state(&mut state, model, opened, first_run_hint);
    let initial = startup_cmds(&mut state);
    let result = run_loop(
        &mut guard,
        &mut client,
        &mut reader,
        keys,
        &keys_gate,
        state,
        palette,
        settings.theme,
        config_path,
        history_store,
        settings.copy_on_select,
        cache,
        initial,
        depth,
        &mut pastes,
        palette_ask,
    )
    .await;
    drop(guard);
    print_unshown_panic();
    drop(client);
    drop(reader);
    let _ = tokio::time::timeout(hotl_engine::hooks::NOTIFICATION_TIMEOUT, server).await;
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("hotl: {e}");
            1
        }
    }
}

struct PreOpen<'a> {
    state: &'a mut State,
    palette: &'a mut Palette,
    cache: &'a mut TranscriptCache,
    keys: &'a mut mpsc::Receiver<Event>,
    pastes: &'a mut Pastes,
    palette_ask: &'a mut crate::theme_switch::PaletteAsk,
    theme: &'a hotl_theme::ThemeConfig,
    config_path: Option<&'a std::path::Path>,
    copy_on_select: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Leave {
    code: i32,
    message: Option<String>,
}

enum EngineBuild<T> {
    Here(std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send>>),
    Worker(tokio::task::JoinHandle<Result<T, String>>),
}

impl<T: Send + 'static> EngineBuild<T> {
    fn start(build: impl std::future::Future<Output = Result<T, String>> + Send + 'static) -> Self {
        match tokio::runtime::Handle::current().runtime_flavor() {
            tokio::runtime::RuntimeFlavor::CurrentThread => Self::Here(Box::pin(build)),
            _ => Self::Worker(tokio::spawn(build)),
        }
    }
}

impl<T> std::future::Future for EngineBuild<T> {
    type Output = Result<T, String>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match self.get_mut() {
            Self::Here(build) => build.as_mut().poll(cx),
            Self::Worker(task) => std::pin::Pin::new(task).poll(cx).map(|joined| {
                joined.unwrap_or_else(|e| Err(format!("the engine stopped while starting: {e}")))
            }),
        }
    }
}

impl<T> Drop for EngineBuild<T> {
    fn drop(&mut self) {
        if let Self::Worker(task) = self {
            task.abort();
        }
    }
}

async fn pre_open_loop<T: Send + 'static>(
    mut draw: impl FnMut(&State, &Palette, &mut TranscriptCache) -> io::Result<()>,
    console: PreOpen<'_>,
    build: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, Leave> {
    let PreOpen {
        state,
        palette,
        cache,
        keys,
        pastes,
        palette_ask,
        theme,
        config_path,
        copy_on_select,
    } = console;
    let mut ticker = tokio::time::interval(Duration::from_millis(1_000 / hotl_tui::anim::TICK_HZ));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut open = EngineBuild::start(build);
    loop {
        if let Err(e) = draw(state, palette, cache) {
            return Err(Leave {
                code: 1,
                message: Some(e.to_string()),
            });
        }
        read_viewports(state, cache);
        let cmds = tokio::select! {
            o = &mut open => {
                return o.map_err(|e| Leave { code: 1, message: Some(e) });
            }
            ev = keys.recv() => match ev {
                Some(ev) => {
                    let mut cmds = Vec::new();
                    key_burst(ev, keys, |ev| {
                        if let Some(msg) = key_msg(pastes, ev, copy_on_select) {
                            cmds.extend(hotl_tui::app::pre_open_input(state, msg));
                        }
                        true
                    });
                    palette_ask.after_input(state);
                    cmds
                }
                None => return Err(Leave { code: 1, message: None }),
            },
            pasted = pastes.next() => paste_result(state, pasted)
                .map(|msg| hotl_tui::app::pre_open_input(state, msg))
                .unwrap_or_default(),
            _ = ticker.tick() => Vec::new(),
        };
        for cmd in cmds {
            match cmd {
                Cmd::PreviewTheme(name) => {
                    *palette = crate::theme_switch::apply(state, theme, config_path, &name, false);
                }
                Cmd::SetTheme(name) => {
                    *palette = crate::theme_switch::apply(state, theme, config_path, &name, true);
                }
                Cmd::Quit => {
                    return Err(Leave {
                        code: 0,
                        message: None,
                    })
                }
                _ => {}
            }
        }
    }
}

const FIRST_RUN_BYPASS_NOTICE: &str = "permission mode is bypass: tool calls run without asking, \
     inside the sandbox. /mode ask turns prompts on.";
const FIRST_RUN_START_NOTICE: &str = "type a request, or / for commands";

fn pre_screen_refusal(
    cfg: &crate::config::Config,
    secrets: &dyn hotl_platform::SecretStore,
    config_dir: &std::path::Path,
) -> Option<Vec<String>> {
    let message = crate::agent::provider_select::missing_key(cfg, secrets)?;
    let mut lines = vec![format!("hotl: {message}")];
    lines.extend(crate::setup::first_run_hint(config_dir).map(|hint| format!("hotl: {hint}")));
    Some(lines)
}

/// Point a fresh `State` at a just-opened session: server-side truth for
/// the strip and title, then the notices the open produced. Startup and
/// `/resume` both land here.
fn startup_cmds(state: &mut State) -> VecDeque<Cmd> {
    let mut cmds: VecDeque<Cmd> = hotl_tui::app::opened_cmds(state).into();
    cmds.extend(hotl_tui::app::fire_queued_submit(state));
    cmds
}

fn seed_state(state: &mut State, model: String, opened: Opened, first_run_hint: Option<String>) {
    let Opened {
        name: session_name,
        skills,
        workflows,
        mode,
        plan,
        default_effort,
        effort_schedule,
        goal,
        context_window,
        stream_idle_secs,
        context_tokens,
        todos,
        effort,
        previous_model,
        warnings,
        title,
        memory_mode,
        worktree,
        color,
        session_id,
        replay,
    } = opened;
    state.model = model;
    state.session_id = session_id;
    state.memory_mode = memory_mode;
    state.session_name = session_name;
    state.session_title = title;
    state.session_root = worktree
        .as_ref()
        .map(|(path, _)| std::path::PathBuf::from(path));
    state.session_branch = worktree.map(|(_, branch)| branch);
    state.session_color = color
        .as_deref()
        .and_then(hotl_theme::session_color)
        .map(String::from);
    // Server-side truth, seeded before the post-open loop's first draw: the
    // badge must never render a mode the session is not actually running
    // (evaluation §5.7) — pre-open it rendered none at all.
    state.mode = mode;
    state.plan = plan;
    state.default_effort = default_effort;
    state.effort_schedule = effort_schedule;
    // A resumed goal's counters start at zero (reset-on-resume, per docs).
    state.goal = goal;
    state.context_window = context_window;
    state.stream_idle_secs = stream_idle_secs;
    // The rest of at-open reality (0040), same seeded-before-first-draw
    // rule: the strip's context gauge and todo suffix, and the effort
    // `/status` reports, must be true before any turn runs.
    state.open_context = context_tokens;
    state.todos = todos;
    match effort {
        // `set_effort`'s semantics: an inherited clear also drops the
        // default seed, so `/effort` says `default`, not `x (default)`.
        Some(Some(l)) => state.effort = Some(l),
        Some(None) => {
            state.effort = None;
            state.default_effort = None;
        }
        None => {}
    }
    state.set_skills(skills);
    state.set_workflows(workflows);
    for frame in replay {
        update(state, Msg::Update(frame));
    }
    if let Some(prev) = previous_model {
        state
            .transcript
            .push(hotl_tui::app::TranscriptItem::Notice {
                text: format!(
                    "model changed since this session last ran: {prev} → {cur} — the \
                 inherited transcript was produced by {prev}",
                    cur = state.model
                )
                .into(),
            });
    }
    if let Some(hint) = first_run_hint {
        state
            .transcript
            .push(hotl_tui::app::TranscriptItem::Notice { text: hint.into() });
        if state.mode == "bypass" {
            state
                .transcript
                .push(hotl_tui::app::TranscriptItem::Notice {
                    text: FIRST_RUN_BYPASS_NOTICE.into(),
                });
        }
        state
            .transcript
            .push(hotl_tui::app::TranscriptItem::Notice {
                text: FIRST_RUN_START_NOTICE.into(),
            });
    }
    for w in warnings {
        state
            .transcript
            .push(hotl_tui::app::TranscriptItem::Notice { text: w.into() });
    }
}

/// Build the engine and open the session. Runs with the screen already
/// taken, so nothing here prints: startup warnings ride `Opened::warnings`
/// into transcript notices and a failure comes back as its message.
async fn open_session(
    tui_args: TuiArgs,
    cfg: crate::config::Config,
) -> Result<
    (
        Client,
        ServerReader,
        String,
        Opened,
        tokio::task::JoinHandle<crate::acp::ServeEnd>,
    ),
    String,
> {
    let (factory, info, startup_warnings) =
        crate::agent::session::factory::build_acp_strict(cfg).await?;
    let model = info.model.clone();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sread, swrite) = tokio::io::split(server_io);
    // `serve` with the reload hook: `/reload` asks the engine to rebuild
    // itself from `config.toml`. The TUI stays a pure ACP client — it hands
    // over the hook and never calls it.
    let server = tokio::spawn(crate::acp::serve(
        sread,
        swrite,
        factory,
        info,
        Some(crate::agent::session::factory::reload_hook()),
        None,
    ));
    let (cread, cwrite) = tokio::io::split(client_io);
    let mut reader = FrameReader::new(cread);
    let mut client = AcpClient::new(cwrite);
    let mut opened = handshake(&mut client, &mut reader, tui_args).await?;
    opened.warnings.splice(0..0, startup_warnings);
    Ok((client, reader, model, opened, server))
}

/// Session settings from the handshake pair. The session's own `mode` wins
/// over the server default (a resumed session inherits and coerces its own);
/// both fall back so a newer client against an older server still runs — it
/// simply shows the library default instead of guessing.
fn open_meta(result: &Value) -> Value {
    result
        .get("_meta")
        .and_then(|m| m.get("hotl.dev/open"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn open_settings(hello: &Value, result: &Value) -> (String, bool, u64, Option<u64>) {
    let mode = result
        .pointer("/modes/currentModeId")
        .or_else(|| hello.get("defaultMode"))
        .and_then(Value::as_str)
        .unwrap_or("ask")
        .to_string();
    let plan = open_meta(result)
        .get("plan")
        .or_else(|| hello.get("defaultPlan"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let window = hello
        .get("contextWindow")
        .and_then(Value::as_u64)
        .filter(|&w| w > 0)
        .unwrap_or(hotl_tui::app::DEFAULT_CONTEXT_WINDOW);
    // Absent on an older server: the strip then says `stalled Ns` alone.
    let stream_idle_secs = hello
        .get("streamIdleSecs")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0);
    (mode, plan, window, stream_idle_secs)
}

/// The 0040 additive keys off the open reply: the at-open context estimate,
/// the inherited todo list, the inherited effort tri-state, and the previous
/// model. Every key degrades on absence or a bad shape (an older server, a
/// newer one) — empty/None is today's behavior, never an error.
#[allow(clippy::type_complexity)]
fn open_extras(
    opened: &Value,
) -> (
    Option<u64>,
    Vec<hotl_tools::todo::Todo>,
    Option<Option<String>>,
    Option<String>,
) {
    let context = opened.get("contextTokens").and_then(Value::as_u64);
    let todos = opened
        .get("todos")
        .cloned()
        .and_then(|t| serde_json::from_value(t).ok())
        .unwrap_or_default();
    // Absent ≠ null: absent is "never set" (keep the `defaultEffort` seed),
    // null is "inherited-cleared" (drop it) — collapsing the two re-creates
    // the §5.7 effort lie this key exists to fix. Any other type degrades
    // to never-set.
    let effort = match opened.get("effort") {
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        _ => None,
    };
    let previous_model = opened
        .get("previousModel")
        .and_then(Value::as_str)
        .map(String::from);
    (context, todos, effort, previous_model)
}

/// The half of `config.toml` no server knows about: everything the console
/// renders or reads keys with. Read at startup and again on every `/reload`,
/// through the one function below — startup and reload cannot drift.
///
/// `[history]` is deliberately absent: the recall ring is loaded once, before
/// the screen is taken, and re-reading it mid-session would silently discard
/// prompts submitted since.
struct ClientSettings {
    palette: Palette,
    theme: hotl_theme::ThemeConfig,
    density: hotl_theme::Density,
    /// Prose wrap width (`[settings] measure`); `usize::MAX` = full width.
    measure: usize,
    vim_mode: bool,
    mouse: bool,
    copy_on_select: bool,
    bell_on_ask: bool,
    /// Theme and density parse warnings, printed at startup and shown as
    /// transcript notices on reload.
    warnings: Vec<String>,
}

fn client_settings(cfg: &crate::config::Config) -> ClientSettings {
    // Same [settings.theme] table (and warning behavior) as `hotl watch`.
    let (watch_cfg, theme_warn) = watch_types::HotlConfig::load_with_warning();
    let (density, density_warn) = watch_cfg.settings.density();
    // Mouse capture makes the wheel scroll the transcript and a drag select.
    // It costs the terminal's own drag-select, which `copy_on_select` gives
    // back from inside the app (hold Shift on most emulators for the real
    // thing, or turn capture off entirely).
    let mouse = resolve_mouse(
        std::env::var("HOTL_MOUSE").ok().as_deref(),
        cfg.behavior.mouse(),
    );
    ClientSettings {
        palette: Palette::from(&watch_cfg.settings.theme.resolve().0),
        theme: watch_cfg.settings.theme.clone(),
        density,
        measure: watch_cfg.settings.measure(),
        vim_mode: cfg.behavior.vim_mode(),
        mouse,
        // Without capture there are no drag events at all, so the copy feature
        // depends on it rather than silently doing nothing.
        copy_on_select: mouse && cfg.behavior.copy_on_select(),
        bell_on_ask: cfg.behavior.bell_on_ask(),
        warnings: theme_warn.into_iter().chain(density_warn).collect(),
    }
}

/// What the pre-TUI handshake learned: the opened session's display name
/// (server-confirmed), the skills `initialize` advertised (what makes
/// `/<skill>` resolvable), and the session's effective permission mode plus
/// context window — both server-side truth the client renders, never infers.
#[derive(Default)]
struct Opened {
    name: Option<String>,
    skills: Vec<(String, String)>,
    /// Saved workflow recipes (0044) — what makes `/<recipe>` resolvable.
    workflows: Vec<(String, String)>,
    mode: String,
    plan: bool,
    /// The session's resolved starting effort — display-only, what a bare
    /// `/effort` reports when the user has set nothing (0030 Task 8).
    default_effort: Option<String>,
    /// The per-phase effort schedule as the server rendered it (0059 T1),
    /// or `None` when one rung governs the session.
    effort_schedule: Option<String>,
    /// The active goal a resume restored (0034); a fork's or a fresh
    /// session's is `None`. Counters start at zero — reset-on-resume.
    goal: Option<String>,
    context_window: u64,
    /// The stream idle watchdog the server runs (0071 T2); `None` on an
    /// older server.
    stream_idle_secs: Option<u64>,
    /// The engine's at-open context estimate (0040) — the strip's `% ctx`
    /// before any turn completes. `None` = an older server.
    context_tokens: Option<u64>,
    /// Per-session startup notices from the server (an instruction file cut
    /// at its cap, 0070 T9).
    warnings: Vec<String>,
    /// The generated title a resume restored (0071 T4), shown when there is
    /// no name.
    title: Option<String>,
    /// The session's git worktree as `(path, branch)` (0065), when it has one.
    worktree: Option<(String, String)>,
    color: Option<String>,
    /// The inherited todo list at open (0040): the engine injects it into
    /// every request, so the client renders it or lies by omission (§5.7).
    todos: Vec<hotl_tools::todo::Todo>,
    /// Inherited effort tri-state (0040): `None` = never set (keep the
    /// `defaultEffort` seed), `Some(None)` = inherited-cleared,
    /// `Some(Some(l))` = inherited-set.
    effort: Option<Option<String>>,
    /// The lineage log's model when it differs from the running one (0040) —
    /// worth a transcript notice. The strip is untouched: `state.model`
    /// stays the config model, which IS what runs.
    previous_model: Option<String>,
    /// The memory dial (0069) as the server spelled it; `None` on an older
    /// server.
    memory_mode: Option<String>,
    session_id: Option<String>,
    replay: Vec<Update>,
}

/// initialize + session/new|load before entering raw mode, so wiring errors
/// print as plain lines instead of corrupting an alt-screen.
async fn handshake(
    client: &mut Client,
    reader: &mut ServerReader,
    args: TuiArgs,
) -> Result<Opened, String> {
    let init = client
        .request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "hotl-tui", "version": env!("CARGO_PKG_VERSION")},
                "clientCapabilities": hotl_tui::client::console_capabilities()
            }),
        )
        .map_err(|e| e.to_string())?;
    let (reply, _) = wait_response(reader, init).await?;
    let hello = reply
        .pointer("/agentCapabilities/_meta")
        .and_then(|m| m.get("hotl.dev/init"))
        .cloned()
        .unwrap_or(Value::Null);
    let skills = hotl_tui::client::parse_skills(&hello);
    let workflows = hotl_tui::client::parse_workflows(&hello);
    let TuiArgs {
        spec,
        name,
        fork_from,
        keep,
        keep_turns,
        worktree,
        no_worktree,
    } = args;
    let worktree = worktree.as_ref().map(|w| w.wire().to_string());
    let cwd = std::env::current_dir().map_err(|e| format!("no working directory: {e}"))?;
    let resumed = spec.clone();
    let open = match (spec, fork_from) {
        (_, Some(sid)) => {
            let mut params = json!({"sessionId": sid, "name": name, "cwd": cwd});
            if let Some(n) = keep {
                params["keepItems"] = json!(n);
            }
            if let Some(t) = keep_turns {
                params["keepTurns"] = json!(t);
            }
            if let Some(w) = &worktree {
                params["worktree"] = json!(w);
            }
            client.request("_hotl/session/fork", params)
        }
        (None, None) => {
            let mut extras = json!({"name": name});
            if let Some(w) = &worktree {
                extras["worktree"] = json!(w);
            }
            client.request(
                "session/new",
                json!({"cwd": cwd, "mcpServers": [], "_meta": {"hotl.dev/open": extras}}),
            )
        }
        (Some(sid), None) => {
            let mut extras = json!({"name": name, "replayTurns": REPLAY_TURNS});
            if no_worktree {
                extras["noWorktree"] = json!(true);
            }
            client.request(
                "session/resume",
                json!({"sessionId": sid, "cwd": cwd, "_meta": {"hotl.dev/open": extras}}),
            )
        }
    }
    .map_err(|e| e.to_string())?;
    let (result, frames) = wait_response(reader, open).await?;
    let session_id = result
        .get("sessionId")
        .and_then(Value::as_str)
        .map(String::from)
        .or(resumed);
    if let Some(id) = &session_id {
        client.set_session_id(id.clone());
    }
    let replay = frames.into_iter().filter(is_replay_frame).collect();
    let (mode, plan, context_window, stream_idle_secs) = open_settings(&hello, &result);
    let v = open_meta(&result);
    let (context_tokens, todos, effort, previous_model) = open_extras(&v);
    Ok(Opened {
        name: v.get("name").and_then(Value::as_str).map(String::from),
        skills,
        workflows,
        mode,
        plan,
        default_effort: v
            .get("defaultEffort")
            .and_then(Value::as_str)
            .map(String::from),
        effort_schedule: v
            .get("effortSchedule")
            .and_then(Value::as_str)
            .map(String::from),
        goal: v.get("goal").and_then(Value::as_str).map(String::from),
        context_window,
        stream_idle_secs,
        context_tokens,
        todos,
        effort,
        previous_model,
        memory_mode: v
            .get("memoryMode")
            .and_then(Value::as_str)
            .map(String::from),
        warnings: v
            .get("warnings")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        title: v.get("title").and_then(Value::as_str).map(String::from),
        worktree: parse_worktree(&v),
        color: v.get("color").and_then(Value::as_str).map(String::from),
        session_id,
        replay,
    })
}

const REPLAY_TURNS: u64 = 20;

fn is_replay_frame(frame: &Update) -> bool {
    matches!(frame, Update::Replay(_))
}

/// The open reply's `worktree: {path, branch}` (0065); absent on a
/// main-checkout session and on an older server.
fn parse_worktree(opened: &Value) -> Option<(String, String)> {
    let w = opened.get("worktree")?;
    Some((
        w.get("path")?.as_str()?.to_string(),
        w.get("branch")?.as_str()?.to_string(),
    ))
}

async fn wait_response(
    reader: &mut ServerReader,
    want: u64,
) -> Result<(Value, Vec<Update>), String> {
    let mut frames = Vec::new();
    loop {
        match read_server_msg(reader).await {
            None => return Err("server closed during handshake".into()),
            Some(ServerMsg::Response { id, result }) if id == want => {
                return result.map(|r| (r, frames))
            }
            Some(ServerMsg::Update(frame)) => frames.push(frame),
            Some(_) => {}
        }
    }
}

/// A streamed delta defers its draw to the armed tick; anything else —
/// keys, tool events, TurnDone, Tick itself — draws now. `child_tool` rides
/// the tick too (0039 D9): children arrive at up to 4× the parent's tool
/// rate, and the 30 Hz repaint caps the deferral at ≤ 33 ms.
/// `child_text` and `tool_input_progress` ride the tick too (0062 T1, T3).
fn defers_draw(msg: &Msg) -> bool {
    matches!(msg, Msg::Update(v)
        if matches!(v.kind(),
            "text_delta" | "thinking_delta" | "child_tool" | "child_text" | "tool_progress" | "tool_input_progress"))
}

fn draw_after(tick: bool, defer: bool, held: bool, state: &State) -> (bool, bool) {
    let now = if tick {
        held || state.tick_draws()
    } else {
        !defer || !state.wants_tick()
    };
    (now, !now && (held || defer))
}

trait Retake {
    fn retake(&mut self);
}

impl Retake for TerminalGuard {
    fn retake(&mut self) {
        TerminalGuard::retake(self);
    }
}

fn recover_from_panic(
    taken: Option<crate::term::Panicked>,
    screen: &mut impl Retake,
    state: &mut State,
) -> bool {
    let Some(panicked) = taken else {
        return false;
    };
    if panicked.action == crate::term::PanicAction::RestoreAndPrint {
        screen.retake();
    }
    state.transcript.push(hotl_tui::app::TranscriptItem::Error {
        text: internal_failure(&panicked.text).into(),
    });
    true
}

fn stopped(what: &str, shown_panic: Option<&str>) -> io::Error {
    let text = match shown_panic {
        Some(p) => format!("{what} after an internal task failed: {p}"),
        None => what.to_string(),
    };
    io::Error::new(io::ErrorKind::UnexpectedEof, text)
}

fn print_unshown_panic() {
    if let Some(text) = crate::term::unshown_panic() {
        eprintln!("hotl: an internal task failed: {text}");
    }
}

fn update(state: &mut State, msg: Msg) -> Vec<Cmd> {
    state.now_ms = clock_ms();
    hotl_tui::app::update(state, msg)
}

fn clock_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(std::time::Instant::now);
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn add_wake(wakes: &mut Vec<tokio::time::Instant>, at: tokio::time::Instant) {
    if !wakes.contains(&at) {
        wakes.push(at);
    }
}

fn next_wake(wakes: &[tokio::time::Instant]) -> Option<tokio::time::Instant> {
    wakes.iter().min().copied()
}

fn drop_fired_wakes(wakes: &mut Vec<tokio::time::Instant>, now: tokio::time::Instant) {
    wakes.retain(|at| *at > now);
}

fn ticker_armed(state: &State) -> bool {
    state.wants_tick()
}

fn take_theme_cmds(queue: &mut VecDeque<Cmd>) -> Vec<(String, bool)> {
    let mut taken = Vec::new();
    queue.retain(|cmd| match cmd {
        Cmd::PreviewTheme(name) => {
            taken.push((name.clone(), false));
            false
        }
        Cmd::SetTheme(name) => {
            taken.push((name.clone(), true));
            false
        }
        _ => true,
    });
    taken
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    guard: &mut TerminalGuard,
    client: &mut Client,
    reader: &mut ServerReader,
    mut keys: mpsc::Receiver<Event>,
    keys_gate: &Arc<KeyGate>,
    mut state: State,
    mut palette: Palette,
    mut theme: hotl_theme::ThemeConfig,
    config_path: Option<PathBuf>,
    mut history: crate::history::History,
    mut copy_on_select: bool,
    // Carried over from the pre-open loop (0033 Task 8b) so the transition
    // does not re-wrap what is already rendered.
    mut cache: TranscriptCache,
    // Startup commands — the queued pre-open submit — drained before the
    // first select, through the same machinery every per-msg command uses.
    mut queue: VecDeque<Cmd>,
    depth: hotl_theme::ColorDepth,
    pastes: &mut Pastes,
    mut palette_ask: crate::theme_switch::PaletteAsk,
) -> io::Result<i32> {
    let mut outbox = Outbox::new(load_outbound);
    let mut released: VecDeque<Cmd> = VecDeque::new();
    let (shell_tx, mut shell_rx) = mpsc::channel::<(u64, hotl_tools::user_shell::UserShellRun)>(1);
    let mut shell_cancel: Option<tokio_util::sync::CancellationToken> = None;
    let mut shell_gen: u64 = 0;
    let mut shell_current: Option<u64> = None;
    // What `/resume` re-seeds a switched-to session with: the process default
    // model, and the ids its last listing numbered.
    let default_model = state.model.clone();
    let mut listed: Vec<String> = Vec::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(1_000 / hotl_tui::anim::TICK_HZ));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // 0033 Task 2: deltas mark the frame dirty and ride the 30 Hz tick that
    // is armed exactly when deltas can arrive; everything else draws now.
    let mut needs_draw = true;
    let mut held_draw = false;
    let mut wakes: Vec<tokio::time::Instant> = Vec::new();
    let program_status_on = hotl_tui::program_status::enabled(
        std::env::var("HOTL_PROGRAM_STATUS").ok().as_deref(),
        std::env::var("TMUX").ok().as_deref(),
        std::env::var("STY").ok().as_deref(),
    );
    let mut program_status = hotl_tui::program_status::Dedup::default();
    let mut frame_notes = crate::debug_log::FrameNotes::new(std::time::Instant::now());
    let mut shown_panic: Option<String> = None;
    'frame: loop {
        let taken = crate::term::take_panic();
        if let Some(p) = taken
            .as_ref()
            .filter(|p| p.action == crate::term::PanicAction::RecordOnly)
        {
            shown_panic = Some(p.text.clone());
        }
        if recover_from_panic(taken, guard, &mut state) {
            needs_draw = true;
        }
        palette_ask.after_input(&state);
        for (name, save) in take_theme_cmds(&mut queue) {
            palette =
                crate::theme_switch::apply(&mut state, &theme, config_path.as_deref(), &name, save);
            needs_draw = true;
        }
        if needs_draw {
            let drawing = std::time::Instant::now();
            guard
                .terminal
                .draw(|f| paint(f, &state, &palette, &mut cache, depth))?;
            frame_notes.drawn(drawing.elapsed(), std::time::Instant::now());
            read_viewports(&mut state, &cache);
            needs_draw = false;
        }
        loop {
            palette_ask.after_input(&state);
            // The wire-bound half is shared with the e2e harness; what comes
            // back is the terminal-bound remainder this loop owns.
            // `@[file]` refs and image paths expand on the way out only.
            let cmd = if let Some(cmd) = released.pop_front() {
                cmd
            } else if let Some(cmd) = queue.pop_front() {
                match outbox.admit(cmd) {
                    Some(cmd) => cmd,
                    None => continue,
                }
            } else {
                break;
            };
            let Some(cmd) = exec_wire_cmd(cmd, client).await? else {
                continue;
            };
            match cmd {
                Cmd::SetTitle(title) => guard.set_title(title),
                Cmd::Bell => {
                    use std::io::Write as _;
                    let mut out = io::stdout();
                    let _ = out.write_all(b"\x07");
                    let _ = out.flush();
                }
                // OSC 7501 (0071 T6): written blind, deduped, and off under
                // tmux/screen unless forced — they swallow it.
                Cmd::ProgramStatus(status) => {
                    if program_status_on {
                        if let Some(seq) = program_status.next(&status) {
                            use std::io::Write as _;
                            let mut out = io::stdout();
                            let _ = out.write_all(seq.as_bytes());
                            let _ = out.flush();
                        }
                    }
                }
                Cmd::AppendHistory(text) => history.append(&text),
                Cmd::Wake { after_ms } => add_wake(
                    &mut wakes,
                    tokio::time::Instant::now() + Duration::from_millis(after_ms),
                ),
                // The three arms that feed `update` back: whatever they
                // changed has to reach the screen before the next `select!`.
                Cmd::CopySelection(sel) => {
                    let lines = copy_region(guard, &state, &palette, &mut cache, &sel, depth)?;
                    queue.extend(update(&mut state, Msg::Copied { lines }));
                    needs_draw = true;
                }
                Cmd::CopyText(text) => {
                    crate::clipboard::copy(&mut io::stdout(), &text);
                    let lines = text.lines().count();
                    queue.extend(update(&mut state, Msg::Copied { lines }));
                    needs_draw = true;
                }
                Cmd::RunShell { command, cwd } => {
                    let token = tokio_util::sync::CancellationToken::new();
                    shell_gen += 1;
                    let id = shell_gen;
                    shell_current = Some(id);
                    shell_cancel = Some(token.clone());
                    let tx = shell_tx.clone();
                    tokio::spawn(async move {
                        let run = hotl_tools::user_shell::run(
                            &command,
                            &cwd,
                            hotl_tools::user_shell::USER_SHELL_TIMEOUT,
                            token,
                        )
                        .await;
                        let _ = tx.send((id, run)).await;
                    });
                }
                Cmd::CancelShell => {
                    if let Some(token) = &shell_cancel {
                        token.cancel();
                    }
                }
                Cmd::OpenEditor(text) => {
                    let mut screen = Console {
                        guard,
                        palette: &palette,
                        cache: &mut cache,
                    };
                    let (cmds, closed) = edit_outside(
                        &mut screen,
                        keys_gate,
                        &mut state,
                        reader,
                        move || run_external_editor(&text),
                        |m| {
                            client.note_server_msg(&m);
                            let msg = translate(m, client.sent_mut());
                            if matches!(msg, Some(Msg::PromptResult { .. })) {
                                client.clear_questions();
                            }
                            msg
                        },
                    )
                    .await?;
                    if closed {
                        return Err(stopped(
                            "the session server closed the connection",
                            shown_panic.as_deref(),
                        ));
                    }
                    queue.extend(cmds);
                }
                // The client-side half of `/reload`. The engine half is a wire
                // request `exec_wire_cmd` already sent; these are the settings
                // no server knows about, so they are re-read here and applied
                // at once — the theme flips while the rebuild is still in
                // flight.
                Cmd::ReloadSettings => {
                    let Ok(cfg) = crate::config::Config::load(&crate::agent::paths::config_dir())
                    else {
                        continue;
                    };
                    let s = client_settings(&cfg);
                    palette = s.palette;
                    theme = s.theme;
                    state.theme_name = crate::theme_switch::active_name(&theme);
                    guard.set_mouse(s.mouse);
                    copy_on_select = s.copy_on_select;
                    queue.extend(update(
                        &mut state,
                        Msg::SettingsReloaded {
                            vim_mode: s.vim_mode,
                            bell_on_ask: s.bell_on_ask,
                            density: s.density,
                            measure: s.measure,
                            warnings: s.warnings,
                        },
                    ));
                    needs_draw = true;
                }
                cmd @ (Cmd::PreviewTheme(_) | Cmd::SetTheme(_)) => {
                    queue.push_front(cmd);
                    continue 'frame;
                }
                Cmd::Resume(arg) => {
                    match resume_target(&arg, &mut listed) {
                        Ok(ResumeTarget::Listing(lines)) => {
                            settle_shell_for_resume(false, &mut shell_cancel, &mut shell_current);
                            for line in lines {
                                push_notice(&mut state, line);
                            }
                        }
                        Ok(ResumeTarget::Session(sid)) => {
                            // The same open `-r` runs. A refused load leaves
                            // the current session installed and untouched.
                            match handshake(client, reader, TuiArgs::resume(sid)).await {
                                Ok(opened) => {
                                    settle_shell_for_resume(
                                        true,
                                        &mut shell_cancel,
                                        &mut shell_current,
                                    );
                                    let old = std::mem::replace(
                                        &mut state,
                                        State::new(false, String::new()),
                                    );
                                    state = state_for_resumed_session(old);
                                    seed_state(&mut state, default_model.clone(), opened, None);
                                    cache = TranscriptCache::default();
                                    // The server dropped the old session's
                                    // pending requests with it.
                                    client.forget_sent();
                                    listed.clear();
                                    queue.extend(hotl_tui::app::opened_cmds(&state));
                                }
                                Err(e) => {
                                    settle_shell_for_resume(
                                        false,
                                        &mut shell_cancel,
                                        &mut shell_current,
                                    );
                                    push_notice(&mut state, format!("/resume: {e}"))
                                }
                            }
                        }
                        Err(e) => {
                            settle_shell_for_resume(false, &mut shell_cancel, &mut shell_current);
                            push_notice(&mut state, e)
                        }
                    }
                    needs_draw = true;
                }
                Cmd::Quit => {
                    let had_shell = shell_cancel.is_some();
                    abandon_shell(&mut shell_cancel, &mut shell_current);
                    if had_shell {
                        let _ =
                            tokio::time::timeout(Duration::from_millis(500), shell_rx.recv()).await;
                    }
                    // The spec's goodbye: a `clear` so the tab stops showing
                    // the last state.
                    if program_status_on {
                        use std::io::Write as _;
                        let seq = hotl_tui::program_status::ProgramStatus::new(
                            hotl_tui::program_status::ProgramState::Clear,
                        )
                        .encode();
                        let mut out = io::stdout();
                        let _ = out.write_all(seq.as_bytes());
                        let _ = out.flush();
                    }
                    return Ok(0);
                }
                // `exec_wire_cmd` handled every other variant.
                handled => debug_assert!(false, "unhandled cmd: {handled:?}"),
            }
        }
        // Once more before parking: the drain's own `update` calls may have
        // changed the screen since the paint at the top of the iteration.
        // Every path out of `select!` reassigns `needs_draw`, so it is not
        // cleared here.
        if needs_draw {
            guard
                .terminal
                .draw(|f| paint(f, &state, &palette, &mut cache, depth))?;
            read_viewports(&mut state, &cache);
        }
        let mut first_key = None;
        let mut woke = false;
        let msg = tokio::select! {
            ev = keys.recv() => match ev {
                Some(ev) => {
                    first_key = Some(ev);
                    None
                }
                // 0061 T27: both used to return `Ok(1)` — the screen was
                // restored and the shell got a bare exit code with no word
                // about why. `tui_main` drops the guard before printing, so
                // the line lands on a live terminal.
                None => return Err(stopped("the input thread stopped", shown_panic.as_deref())),
            },
            sm = read_server_msg(reader) => match sm {
                Some(m) => {
                    client.note_server_msg(&m);
                    let msg = translate(m, client.sent_mut());
                    if matches!(msg, Some(Msg::PromptResult { .. })) {
                        client.clear_questions();
                    }
                    msg
                }
                None => return Err(stopped(
                    "the session server closed the connection",
                    shown_panic.as_deref(),
                )),
            },
            _ = ticker.tick(), if ticker_armed(&state) => Some(Msg::Tick),
            _ = tokio::time::sleep_until(next_wake(&wakes).unwrap_or_else(tokio::time::Instant::now)),
                if !wakes.is_empty() =>
            {
                drop_fired_wakes(&mut wakes, tokio::time::Instant::now());
                woke = true;
                Some(Msg::Tick)
            }
            _ = crate::term::panicked() => None,
            pasted = pastes.next() => paste_result(&mut state, pasted),
            sends = outbox.next_ready(), if !outbox.is_empty() => {
                released.extend(sends);
                None
            }
            Some((id, run)) = shell_rx.recv() => {
                if is_current_shell_run(shell_current, id) {
                    shell_cancel = None;
                    shell_current = None;
                    Some(Msg::ShellDone {
                        output: run.output,
                        end: run.end,
                    })
                } else {
                    None
                }
            }
        };
        if let Some(first) = first_key {
            key_burst(first, &mut keys, |ev| {
                apply_key(&mut state, pastes, &mut queue, ev, copy_on_select)
            });
            needs_draw = true;
            held_draw = false;
            continue;
        }
        let Some(msg) = msg else {
            needs_draw = true; // redraw-only: resize, mouse motion
            continue;
        };
        let tick = matches!(msg, Msg::Tick);
        let defer = defers_draw(&msg);
        queue = update(&mut state, stamp_finished(msg)).into();
        (needs_draw, held_draw) = draw_after(tick, defer, held_draw, &state);
        needs_draw |= woke;
    }
}

/// The Elm core has no clock, so a finished turn is stamped here — once, on
/// the way in — with the local wall time its summary shows.
fn stamp_finished(msg: Msg) -> Msg {
    match msg {
        Msg::PromptResult {
            outcome_kind,
            outcome_text,
            usage,
            finished_at: _,
        } => Msg::PromptResult {
            outcome_kind,
            outcome_text,
            usage,
            finished_at: local_hhmm(),
        },
        other => other,
    }
}

/// Local `HH:MM`. `localtime_r` is the only portable way to reach the
/// platform's own zone rules without a date crate; Windows has no twin, so it
/// gets no clock rather than a wrong one.
#[cfg(unix)]
fn local_hhmm() -> Option<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as libc::time_t;
    // SAFETY: `localtime_r` writes into our own zeroed `tm`; no shared state.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return None;
        }
        tm
    };
    Some(format!("{:02}:{:02}", tm.tm_hour, tm.tm_min))
}

#[cfg(not(unix))]
fn local_hhmm() -> Option<String> {
    None
}

/// What actually leaves for the model: `@[path]` references expanded to file
/// contents, dropped image paths read and base64-encoded. Both happen here,
/// not in `hotl-tui`, because they touch the filesystem and the core crate
/// must stay pure. The consequence is the right one: the transcript shows
/// what the human typed, the model receives the expansion — matching how
/// `-p` already behaves.
///
/// A failed or over-cap read degrades exactly like `expand_file_refs`: the
/// `[Image #N]` token is annotated in place in the text and the entry
/// dropped — never a hard error. The caps are the server's own
/// (`crate::images`) — count (`MAX_IMAGES_PER_PROMPT`), per-image
/// (`MAX_IMAGE_DECODED_BYTES`), and per-prompt total
/// (`MAX_PROMPT_DECODED_BYTES`) — so a well-behaved client never sends what
/// the server would reject.
async fn outbound(p: hotl_tui::paste::PromptPayload) -> hotl_tui::paste::PromptPayload {
    outbound_with(
        p,
        crate::setup::expand_typed_file_refs,
        load_image,
        crate::setup::FILE_REF_WAIT,
    )
    .await
}

type LoadImage = fn(&str, u64) -> Result<(String, usize), String>;

async fn outbound_with(
    p: hotl_tui::paste::PromptPayload,
    expand: fn(&str) -> String,
    load: LoadImage,
    wait: std::time::Duration,
) -> hotl_tui::paste::PromptPayload {
    let mut text =
        crate::setup::expand_file_refs_within(&p.text, crate::setup::FILE_REF_WAIT, expand).await;
    let mut images = Vec::new();
    let mut total = 0usize;
    let deadline = tokio::time::Instant::now() + wait;
    for img in p.images {
        if images.len() >= crate::images::MAX_IMAGES_PER_PROMPT {
            let note = format!(
                "{} (image {} not attached: at most {} images per prompt)",
                img.marker,
                img.path,
                crate::images::MAX_IMAGES_PER_PROMPT
            );
            text = text.replace(&img.marker, &note);
            continue;
        }
        // Cannot underflow: `total` grows only by `decoded`, which is bounded
        // by `cap = min(MAX_IMAGE_DECODED_BYTES, remaining) <= remaining`, so
        // `total` never exceeds `MAX_PROMPT_DECODED_BYTES`.
        let remaining = crate::images::MAX_PROMPT_DECODED_BYTES - total;
        let cap = (crate::images::MAX_IMAGE_DECODED_BYTES).min(remaining);
        let path = img.path.clone();
        let job = tokio::task::spawn_blocking(move || load(&path, cap as u64));
        let loaded = match tokio::time::timeout_at(deadline, job).await {
            Ok(done) => done.unwrap_or_else(|e| Err(e.to_string())),
            Err(_) => Err(format!(
                "the disk did not answer in {} s",
                wait.as_secs_f64()
            )),
        };
        match loaded {
            Ok((data, decoded)) => {
                total += decoded;
                images.push(hotl_tui::paste::ImageAttachment {
                    data: Some(data),
                    ..img
                });
            }
            Err(why) => {
                let note = format!(
                    "{} (image {} could not be attached: {why})",
                    img.marker, img.path
                );
                text = text.replace(&img.marker, &note);
            }
        }
    }
    hotl_tui::paste::PromptPayload { text, images }
}

/// Read + base64-encode one dropped image. Metadata first, so an over-cap
/// file is refused without reading it. `~` expands to `$HOME` — terminals
/// hand us the path exactly as dropped.
fn load_image(path: &str, cap: u64) -> Result<(String, usize), String> {
    let expanded = hotl_platform::paths::expand_home(path);
    let meta = std::fs::metadata(&expanded).map_err(|e| e.to_string())?;
    if meta.len() > cap {
        return Err(if cap < crate::images::MAX_IMAGE_DECODED_BYTES as u64 {
            if cap == 0 {
                "no room left in the per-prompt image budget".into()
            } else {
                format!(
                    "only {:.1}MB of the per-prompt image budget is left",
                    cap as f64 / (1024.0 * 1024.0)
                )
            }
        } else {
            format!(
                "{:.1}MB exceeds the {}MB per-image cap",
                meta.len() as f64 / (1024.0 * 1024.0),
                cap / (1024 * 1024)
            )
        });
    }
    if meta.len() == 0 {
        // The server's `decoded_len` rejects "" and takes the whole prompt
        // with it; refusing here degrades one attachment instead.
        return Err("is empty".into());
    }
    let encoded = {
        let bytes = std::fs::read(&expanded).map_err(|e| e.to_string())?;
        hotl_tools::b64::encode(&bytes)
    };
    Ok((encoded, meta.len() as usize))
}

/// Put a screen region on the clipboard; returns the lines actually copied.
///
/// The region is resolved against a freshly rendered frame rather than the
/// loop's own: `Terminal::draw` swaps buffers on the way out, so the drawn
/// frame is reachable only through the `CompletedFrame` it returns, and that
/// borrow cannot be held across the loop's `select!`. Re-drawing costs one
/// frame per button release and yields exactly what the user is looking at,
/// highlight included.
///
/// Delivery is `clipboard::copy`, which fans out to every transport that
/// applies — the OSC 52 escape for SSH and OSC-52-capable terminals, a tmux
/// route that survives the `set-clipboard`/`allow-passthrough` defaults that
/// drop a bare escape, and a native program for terminals that never spoke
/// OSC 52. A screen-bounded region is far under every sink's payload cap.
fn copy_region(
    guard: &mut TerminalGuard,
    state: &State,
    palette: &Palette,
    cache: &mut TranscriptCache,
    sel: &hotl_tui::select::Selection,
    depth: hotl_theme::ColorDepth,
) -> io::Result<usize> {
    let frame = guard
        .terminal
        .draw(|f| paint(f, state, palette, cache, depth))?;
    let text = hotl_tui::view::selection_text(state, cache, frame.buffer, sel);
    if text.is_empty() {
        return Ok(0);
    }
    crate::clipboard::copy(&mut io::stdout(), &text);
    Ok(text.lines().count())
}

fn paint(
    f: &mut ratatui::Frame,
    state: &State,
    palette: &Palette,
    cache: &mut TranscriptCache,
    depth: hotl_theme::ColorDepth,
) {
    view(state, palette, cache, f);
    hotl_theme::downgrade(f.buffer_mut(), depth);
}

const WHEEL_ROWS: usize = 3;

fn read_viewports(state: &mut State, cache: &TranscriptCache) {
    state.viewport = cache.viewport();
    state.agent_viewport = cache.agent_viewport();
    state.modal_rows = cache.modal_rows();
    state.changed_from = usize::MAX;
}

/// One terminal event → an Elm message, or `None` for events the loop only
/// needs as a redraw trigger (resize, focus, mouse motion, key release). Pure,
/// so the select arm's mapping is unit-testable.
///
/// The `None` for the remaining mouse kinds is load-bearing rather than
/// defensive: it drops motion and click noise before any `Msg` exists, so the
/// mouse cannot drive a redraw storm through the loop. Left drags are the one
/// exception, and only when `select` is on. They are safe to admit because
/// button-less motion (mode 1003) is still dropped here, and mode 1002 reports
/// at most one `Drag` per *cell crossed* — so the redraw rate is bounded by
/// the width of the terminal, not by how fast the pointer is sampled.
fn terminal_msg(ev: Event, select: bool) -> Option<Msg> {
    use crossterm::event::{MouseButton, MouseEventKind};
    match ev {
        Event::Key(k) if k.kind == KeyEventKind::Press => Some(Msg::Key(k)),
        // Bracketed paste: the terminal hands us the whole payload as one
        // event instead of one `Enter` per line.
        Event::Paste(text) => Some(Msg::Paste(text)),
        Event::Mouse(m) => match m.kind {
            MouseEventKind::ScrollUp => Some(Msg::Scroll(hotl_tui::scroll::Intent::Up(WHEEL_ROWS))),
            MouseEventKind::ScrollDown => {
                Some(Msg::Scroll(hotl_tui::scroll::Intent::Down(WHEEL_ROWS)))
            }
            MouseEventKind::Down(MouseButton::Left) if select => Some(Msg::SelectStart {
                col: m.column,
                row: m.row,
            }),
            MouseEventKind::Drag(MouseButton::Left) if select => Some(Msg::SelectExtend {
                col: m.column,
                row: m.row,
            }),
            MouseEventKind::Up(MouseButton::Left) if select => Some(Msg::SelectEnd),
            _ => None,
        },
        _ => None,
    }
}

/// Clipboard access behind a seam so tests never touch a real clipboard.
trait ClipboardSource {
    /// The clipboard's image as PNG bytes, when it holds one.
    fn image_png(&mut self) -> Option<Vec<u8>>;
    /// The clipboard's text, when it holds a non-empty string.
    fn text(&mut self) -> Option<String>;
}

/// The OS clipboard via `arboard`. Every failure — no clipboard, no image,
/// an unsupported display — reads as "nothing there"; the console never
/// errors on a paste.
struct SystemClipboard;

impl ClipboardSource for SystemClipboard {
    fn image_png(&mut self) -> Option<Vec<u8>> {
        let img = arboard::Clipboard::new().ok()?.get_image().ok()?;
        encode_png(img.width, img.height, &img.bytes)
    }
    fn text(&mut self) -> Option<String> {
        arboard::Clipboard::new()
            .ok()?
            .get_text()
            .ok()
            .filter(|t| !t.is_empty())
    }
}

/// RGBA8 rows → a PNG file's bytes. `None` when the dimensions and the
/// buffer disagree (a clipboard handing back a truncated bitmap).
fn encode_png(width: usize, height: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    if rgba.len() != width.checked_mul(height)?.checked_mul(4)? {
        return None;
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(
        &mut out,
        u32::try_from(width).ok()?,
        u32::try_from(height).ok()?,
    );
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().ok()?;
    w.write_image_data(rgba).ok()?;
    w.finish().ok()?;
    Some(out)
}

/// The paste chord: a plain `Ctrl-V` press. Terminals that own the chord
/// (Windows Terminal) never deliver it, and their bracketed paste still
/// carries text; `Ctrl-Shift-V` is left to the emulator on purpose.
fn is_paste_key(ev: &Event) -> bool {
    matches!(
        ev,
        Event::Key(k)
            if k.kind == KeyEventKind::Press
                && k.code == KeyCode::Char('v')
                && k.modifiers == KeyModifiers::CONTROL
    )
}

fn key_msg(pastes: &mut Pastes, ev: Event, copy_on_select: bool) -> Option<Msg> {
    if is_paste_key(&ev) {
        pastes.start(Box::new(SystemClipboard));
        None
    } else {
        terminal_msg(ev, copy_on_select)
    }
}

fn apply_key(
    state: &mut State,
    pastes: &mut Pastes,
    queue: &mut VecDeque<Cmd>,
    ev: Event,
    copy_on_select: bool,
) -> bool {
    let Some(msg) = key_msg(pastes, ev, copy_on_select) else {
        return true;
    };
    let cmds = update(state, msg);
    let opens_editor = cmds.iter().any(|c| matches!(c, Cmd::OpenEditor(_)));
    queue.extend(cmds);
    !opens_editor
}

const KEY_BURST: usize = 256;

fn key_burst(first: Event, keys: &mut mpsc::Receiver<Event>, mut apply: impl FnMut(Event) -> bool) {
    if !apply(first) {
        return;
    }
    for _ in 0..KEY_BURST {
        match keys.try_recv() {
            Ok(ev) => {
                if !apply(ev) {
                    return;
                }
            }
            Err(_) => break,
        }
    }
}

/// What `Ctrl-V` injects (tracker #39). An image is written to a temp file
/// and rides the same `Msg::Paste` a dropped file takes, so it compacts to
/// `[Image #N]` and is read at submit like any other attachment; text is an
/// ordinary paste; nothing pastable is the `Err` notice.
fn clipboard_paste(src: &mut dyn ClipboardSource, dir: &PasteDir) -> Result<Msg, String> {
    if let Some(png) = src.image_png() {
        return match dir.save(&png) {
            Ok(path) => Ok(Msg::Paste(path.display().to_string())),
            Err(e) => Err(format!("clipboard: could not save the image: {e}")),
        };
    }
    if let Some(text) = src.text() {
        return Ok(Msg::Paste(text));
    }
    Err("clipboard: nothing pastable".into())
}

#[derive(Clone)]
struct PasteDir {
    base: PathBuf,
    made: Arc<Mutex<Option<tempfile::TempDir>>>,
}

impl PasteDir {
    fn new(base: PathBuf) -> Self {
        Self {
            base,
            made: Arc::new(Mutex::new(None)),
        }
    }

    fn save(&self, png: &[u8]) -> io::Result<PathBuf> {
        let mut made = self.made.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = match made.take() {
            Some(dir) => dir,
            None => tempfile::Builder::new()
                .prefix("hotl-paste-")
                .tempdir_in(&self.base)?,
        };
        let path = dir
            .path()
            .join(format!("hotl-paste-{}.png", ulid::Ulid::new()));
        *made = Some(dir);
        drop(made);
        std::fs::write(&path, png)?;
        Ok(path)
    }
}

struct Pastes {
    dir: PasteDir,
    tx: mpsc::UnboundedSender<Result<Msg, String>>,
    rx: mpsc::UnboundedReceiver<Result<Msg, String>>,
}

impl Pastes {
    fn new(dir: PasteDir) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { dir, tx, rx }
    }

    fn start(&self, mut src: Box<dyn ClipboardSource + Send>) {
        let dir = self.dir.clone();
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(clipboard_paste(&mut *src, &dir));
        });
    }

    async fn next(&mut self) -> Result<Msg, String> {
        match self.rx.recv().await {
            Some(pasted) => pasted,
            None => std::future::pending().await,
        }
    }
}

fn paste_result(state: &mut State, pasted: Result<Msg, String>) -> Option<Msg> {
    match pasted {
        Ok(msg) => Some(msg),
        Err(text) => {
            state
                .transcript
                .push(hotl_tui::app::TranscriptItem::Notice { text: text.into() });
            None
        }
    }
}

type Load = fn(
    hotl_tui::paste::PromptPayload,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = hotl_tui::paste::PromptPayload> + Send>,
>;

fn load_outbound(
    p: hotl_tui::paste::PromptPayload,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = hotl_tui::paste::PromptPayload> + Send>> {
    Box::pin(outbound(p))
}

enum Outgoing {
    Loading {
        steer: bool,
        typed: hotl_tui::paste::PromptPayload,
        task: tokio::task::JoinHandle<hotl_tui::paste::PromptPayload>,
    },
    Ready(Cmd),
}

struct Outbox {
    load: Load,
    items: VecDeque<Outgoing>,
}

impl Outbox {
    fn new(load: Load) -> Self {
        Self {
            load,
            items: VecDeque::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn admit(&mut self, cmd: Cmd) -> Option<Cmd> {
        let (steer, p) = match cmd {
            Cmd::SendPrompt(p) if needs_load(&p) => (false, p),
            Cmd::SendSteer(p) if needs_load(&p) => (true, p),
            cmd if self.items.is_empty() || !waits_for_earlier_sends(&cmd) => return Some(cmd),
            cmd => {
                self.items.push_back(Outgoing::Ready(cmd));
                return None;
            }
        };
        let task = tokio::spawn((self.load)(p.clone()));
        self.items.push_back(Outgoing::Loading {
            steer,
            typed: p,
            task,
        });
        None
    }

    async fn next_ready(&mut self) -> Vec<Cmd> {
        if let Some(Outgoing::Loading { steer, typed, task }) = self.items.front_mut() {
            let p = match task.await {
                Ok(p) => p,
                Err(_) => std::mem::take(typed),
            };
            self.items[0] = Outgoing::Ready(if *steer {
                Cmd::SendSteer(p)
            } else {
                Cmd::SendPrompt(p)
            });
        }
        let mut out = Vec::new();
        while matches!(self.items.front(), Some(Outgoing::Ready(_))) {
            if let Some(Outgoing::Ready(cmd)) = self.items.pop_front() {
                out.push(cmd);
            }
        }
        out
    }
}

fn needs_load(p: &hotl_tui::paste::PromptPayload) -> bool {
    !p.images.is_empty() || p.text.contains("@[")
}

fn waits_for_earlier_sends(cmd: &Cmd) -> bool {
    !matches!(
        cmd,
        Cmd::Quit
            | Cmd::ReplyPermission { .. }
            | Cmd::ReplyPermissionForSession { .. }
            | Cmd::SetTitle(_)
            | Cmd::ProgramStatus(_)
            | Cmd::AppendHistory(_)
            | Cmd::CopySelection(_)
            | Cmd::PreviewTheme(_)
            | Cmd::SetTheme(_)
            | Cmd::RunShell { .. }
            | Cmd::CancelShell
            | Cmd::OpenEditor(_)
            | Cmd::ReloadSettings
            | Cmd::Wake { .. }
    )
}

/// Mouse capture: `HOTL_MOUSE` beats `[behavior] mouse`, per the
/// env > config.toml > default precedence in `config.rs`. Split out from the
/// startup path so it is testable without touching the process environment.
fn resolve_mouse(env: Option<&str>, cfg: bool) -> bool {
    if env == Some("0") {
        false
    } else {
        cfg
    }
}

fn is_current_shell_run(current: Option<u64>, id: u64) -> bool {
    current == Some(id)
}

fn state_for_resumed_session(old: State) -> State {
    let mut state = State::new(old.vim_mode, String::new());
    state.shift_enter = old.shift_enter;
    state.bell_on_ask = old.bell_on_ask;
    state.editor = old.editor;
    state.density = old.density;
    state.measure = old.measure;
    state.theme_name = old.theme_name;
    if let Some((text, payload)) = old.held_prompt {
        let dropped = match payload.images.len() {
            0 => String::new(),
            n => format!(" (its {n} image(s) were not kept)"),
        };
        if state.editor.is_empty() {
            state.editor.set_text(&text);
            push_notice(
                &mut state,
                format!("held message not sent — it is back in the editor{dropped}"),
            );
        } else {
            let preview: String = text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(40)
                .collect();
            push_notice(
                &mut state,
                format!("held message not sent: \"{preview}\"{dropped}"),
            );
        }
    }
    state
}

fn settle_shell_for_resume(
    switched: bool,
    cancel: &mut Option<tokio_util::sync::CancellationToken>,
    current: &mut Option<u64>,
) {
    if switched {
        abandon_shell(cancel, current);
    }
}

fn abandon_shell(
    cancel: &mut Option<tokio_util::sync::CancellationToken>,
    current: &mut Option<u64>,
) {
    if let Some(token) = cancel.take() {
        token.cancel();
    }
    *current = None;
}

const KEY_READER_STOP: Duration = Duration::from_secs(1);

#[derive(Default)]
struct KeyGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    hold: bool,
    held: bool,
    gone: bool,
}

impl KeyGate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self, limit: Duration) -> bool {
        let mut s = self.lock();
        s.hold = true;
        let (s, _) = self
            .changed
            .wait_timeout_while(s, limit, |s| !s.held && !s.gone)
            .unwrap_or_else(PoisonError::into_inner);
        s.held || s.gone
    }

    fn start(&self) {
        self.lock().hold = false;
        self.changed.notify_all();
    }

    fn wait_while_held(&self) {
        let mut s = self.lock();
        if !s.hold {
            return;
        }
        s.held = true;
        self.changed.notify_all();
        let mut s = self
            .changed
            .wait_while(s, |s| s.hold)
            .unwrap_or_else(PoisonError::into_inner);
        s.held = false;
    }

    fn leave(&self) {
        self.lock().gone = true;
        self.changed.notify_all();
    }
}

fn spawn_key_reader(gate: Arc<KeyGate>) -> mpsc::Receiver<Event> {
    read_keys(gate, crossterm::event::poll, crossterm::event::read)
}

fn read_keys(
    gate: Arc<KeyGate>,
    mut poll: impl FnMut(Duration) -> io::Result<bool> + Send + 'static,
    mut read: impl FnMut() -> io::Result<Event> + Send + 'static,
) -> mpsc::Receiver<Event> {
    let (tx, rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        loop {
            gate.wait_while_held();
            match poll(Duration::from_millis(100)) {
                Ok(true) => match read() {
                    Ok(ev) => {
                        if tx.blocking_send(ev).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
        gate.leave();
    });
    rx
}

trait Screen {
    fn suspend(&mut self);
    fn resume(&mut self);
    fn draw(&mut self, state: &State) -> io::Result<()>;
}

struct Console<'a> {
    guard: &'a mut TerminalGuard,
    palette: &'a Palette,
    cache: &'a mut TranscriptCache,
}

impl Screen for Console<'_> {
    fn suspend(&mut self) {
        self.guard.suspend();
    }

    fn resume(&mut self) {
        self.guard.resume();
    }

    fn draw(&mut self, state: &State) -> io::Result<()> {
        let (palette, cache) = (self.palette, &mut *self.cache);
        self.guard
            .terminal
            .draw(|f| view(state, palette, cache, f))
            .map(|_| ())
    }
}

async fn edit_outside<R: tokio::io::AsyncRead + Unpin>(
    screen: &mut impl Screen,
    keys: &Arc<KeyGate>,
    state: &mut State,
    reader: &mut FrameReader<R>,
    editor: impl FnOnce() -> Result<Option<String>, String> + Send + 'static,
    mut to_msg: impl FnMut(ServerMsg) -> Option<Msg>,
) -> io::Result<(VecDeque<Cmd>, bool)> {
    let gate = keys.clone();
    let stopped = tokio::task::spawn_blocking(move || gate.stop(KEY_READER_STOP))
        .await
        .unwrap_or(false);
    if !stopped {
        hotl_types::debug_log::note("editor.keys", || {
            format!(
                "the key reader did not stop within {} s",
                KEY_READER_STOP.as_secs()
            )
        });
    }
    screen.suspend();
    let mut run = tokio::task::spawn_blocking(editor);
    let mut queue = VecDeque::new();
    let mut closed = false;
    let content = loop {
        tokio::select! {
            out = &mut run => {
                break out.unwrap_or_else(|e| Err(format!("the editor stopped: {e}")));
            }
            m = read_server_msg(reader), if !closed => match m {
                Some(m) => {
                    if let Some(msg) = to_msg(m) {
                        queue.extend(update(state, stamp_finished(msg)));
                    }
                }
                None => closed = true,
            },
        }
    };
    screen.resume();
    keys.start();
    queue.extend(update(state, Msg::EditorDone(content)));
    screen.draw(state)?;
    Ok((queue, closed))
}

/// `Ok(None)` is "nothing changed": the file came back identical, or the editor
/// was aborted. `Err` is "the editor never ran", and the two used to be
/// indistinguishable — both collapsed to `None`, so on a box with no POSIX
/// shell the key did nothing at all, silently, forever. A user cannot tell a
/// no-op from a missing shell, so the failure has to say so.
#[allow(clippy::disallowed_methods)]
fn run_external_editor(text: &str) -> Result<Option<String>, String> {
    // The resolved shell, not the literal name `sh`.
    let shell = hotl_tools::shell::resolve_shell()
        .map_err(|why| format!("cannot open $EDITOR: no POSIX shell resolved — {why}"))?;
    let path = std::env::temp_dir().join(format!("hotl-tui-{}.md", std::process::id()));
    std::fs::write(&path, text)
        .map_err(|e| format!("cannot stage the draft at {}: {e}", path.display()))?;
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".into());
    let status = std::process::Command::new(&shell.path)
        .arg("-c")
        .arg(format!("{editor} '{}'", path.display()))
        .status();
    let content = match status {
        Ok(s) if s.success() => Ok(std::fs::read_to_string(&path)
            .inspect_err(|e| {
                hotl_types::debug_log::ignored_error(
                    "editor.draft",
                    format_args!("{}: {e}", path.display()),
                )
            })
            .ok()),
        // A non-zero exit is how `vi`'s `:cq` says "discard this" — an abort,
        // not a failure. Only a spawn failure means the editor never ran.
        Ok(_) => Ok(None),
        Err(e) => Err(format!("could not start `{editor}`: {e}")),
    };
    let _ = std::fs::remove_file(&path);
    content.map(|c| c.filter(|c| c.trim_end() != text.trim_end()))
}

#[derive(Debug)]
pub(crate) struct TuiArgs {
    pub spec: Option<String>,
    pub name: Option<String>,
    /// A resolved session id to **fork** from, mutually exclusive with `spec`.
    pub fork_from: Option<String>,
    pub keep: Option<usize>,
    pub keep_turns: Option<usize>,
    /// `-w [name]` (0065): work in a git worktree on that branch.
    pub worktree: Option<WorktreeArg>,
    /// `--no-worktree`: resume in the main checkout and write the tombstone.
    pub no_worktree: bool,
}

impl TuiArgs {
    /// A plain resume of `sid` — what `/resume` opens.
    fn resume(sid: String) -> Self {
        TuiArgs {
            spec: Some(sid),
            name: None,
            fork_from: None,
            keep: None,
            keep_turns: None,
            worktree: None,
            no_worktree: false,
        }
    }
}

pub(crate) use crate::acp::WorktreeArg;

impl WorktreeArg {
    /// `-w` takes an optional value: the next token, unless it is a flag or
    /// absent (the `-r` peek pattern).
    fn take(it: &mut std::iter::Peekable<std::slice::Iter<String>>) -> Self {
        match it.peek() {
            Some(v) if !v.starts_with('-') => Self::Named(it.next().cloned().unwrap_or_default()),
            _ => Self::Derived,
        }
    }
}

/// The console's flags as typed, before any of them touch the store. Split out
/// so the rules about which combinations mean anything are a pure function
/// with real messages, rather than something only reachable through a live
/// sessions directory.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RawTuiArgs {
    pub spec: Option<String>,
    /// True when `spec` came from a bare positional rather than `-r`. The two
    /// resolve differently and always have: a positional is an id-prefix only,
    /// while `-r` also accepts a picker list number and a session name.
    pub spec_is_positional: bool,
    pub resume_bare: bool,
    pub name: Option<String>,
    pub fork_from: Option<String>,
    pub keep: Option<usize>,
    pub keep_turns: Option<usize>,
    /// `--search <text>`: show only sessions whose transcript mentions it.
    pub search: Option<String>,
    pub worktree: Option<WorktreeArg>,
    pub no_worktree: bool,
    pub plan: bool,
    pub sandbox: Option<String>,
}

/// The console's argument surface: `[id-prefix]`, `-r/--resume [arg]`,
/// `-n/--name <name>`, `--fork-from <arg>` with `--keep`/`--keep-turns`,
/// `-w/--worktree [name]`, `--no-worktree`.
/// `hotl resume [arg]` arrives here rewritten to `--resume` by main.rs.
pub(crate) fn parse_tui_flags(args: &[String]) -> Result<RawTuiArgs, String> {
    let mut out = RawTuiArgs::default();
    let mut it = args.iter().peekable();
    let value = |it: &mut std::iter::Peekable<std::slice::Iter<String>>, flag: &str| {
        it.next()
            .cloned()
            .ok_or_else(|| format!("{flag} needs a value"))
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            // The one-time migration hint: `tui` was a subcommand before the
            // default flip, and would otherwise read as a session-id prefix.
            "tui" => {
                return Err(
                    "the TUI is now just `hotl` (the `tui` subcommand was removed)".to_string(),
                )
            }
            "-r" | "--resume" => match it.peek() {
                Some(v) if !v.starts_with('-') => out.spec = it.next().cloned(),
                _ => out.resume_bare = true,
            },
            "--fork-from" => out.fork_from = Some(value(&mut it, "--fork-from")?),
            "-w" | "--worktree" => out.worktree = Some(WorktreeArg::take(&mut it)),
            "--no-worktree" => out.no_worktree = true,
            "--search" => out.search = Some(value(&mut it, "--search")?),
            "--keep" => out.keep = Some(count(&value(&mut it, "--keep")?, "--keep")?),
            "--keep-turns" => {
                out.keep_turns = Some(count(&value(&mut it, "--keep-turns")?, "--keep-turns")?)
            }
            "-n" | "--name" => {
                match it
                    .next()
                    .map(String::as_str)
                    .and_then(hotl_types::normalize_session_name)
                {
                    Some(n) => out.name = Some(n),
                    None => return Err("-n/--name needs a value of 1–64 chars".to_string()),
                }
            }
            "--plan" => out.plan = true,
            "--sandbox" => match it.next() {
                Some(v) if v == hotl_tools::sandbox::CONTAINER_SANDBOX_VALUE => {
                    out.sandbox = Some(v.clone())
                }
                _ => return Err(crate::agent::headless::args::SANDBOX_FLAG_ERROR.to_string()),
            },
            flag if flag.starts_with('-') => {
                return Err(format!("unknown argument `{flag}` (try --help)"))
            }
            extra if out.spec.is_some() => return Err(format!("unknown argument `{extra}`")),
            prefix => {
                out.spec = Some(prefix.to_string());
                out.spec_is_positional = true;
            }
        }
    }
    check_lineage_flags(
        out.spec.is_some() || out.resume_bare,
        out.fork_from.is_some(),
        out.keep,
        out.keep_turns,
    )?;
    check_worktree_flags(
        out.worktree.is_some(),
        out.spec.is_some() || out.resume_bare,
        out.no_worktree,
    )?;
    if out.search.is_some() && !out.resume_bare {
        return Err(
            "--search only works with -r and no session named: hotl -r --search <text>".to_string(),
        );
    }
    // `-w name` names the session too, so the title and `hotl -r name` work
    // with one flag (0065, owner-confirmed). A derived worktree names nothing.
    if out.name.is_none() {
        out.name = implied_name(out.worktree.as_ref());
    }
    Ok(out)
}

/// The session name `-w <name>` implies when `-n` is absent — the branch
/// name, when it also passes the session-name grammar.
pub(crate) fn implied_name(worktree: Option<&WorktreeArg>) -> Option<String> {
    worktree
        .and_then(WorktreeArg::name)
        .and_then(hotl_types::normalize_session_name)
}

/// The worktree flags' rules (0065), shared with the headless parser so both
/// refuse the same nonsense in the same words. A resumed session already has a
/// worktree, or had none; a tombstone needs a session to write it into.
pub(crate) fn check_worktree_flags(
    worktree: bool,
    resuming: bool,
    no_worktree: bool,
) -> Result<(), String> {
    if worktree && resuming {
        return Err(
            "-w/--worktree cannot be combined with resume — a resumed session already has a \
             worktree, or had none; fork it (--fork-from <s> -w <name>) to start a new one"
                .to_string(),
        );
    }
    if no_worktree && !resuming {
        return Err(
            "--no-worktree only means something with a resume: it reopens the session in the \
             main checkout instead of its worktree"
                .to_string(),
        );
    }
    if no_worktree && worktree {
        return Err("pass one of -w or --no-worktree, not both".to_string());
    }
    Ok(())
}

fn count(raw: &str, flag: &str) -> Result<usize, String> {
    raw.parse()
        .map_err(|_| format!("{flag} needs a non-negative whole number, got `{raw}`"))
}

/// Resume and fork are two different things to do with one session, and the
/// keep flags are two coordinate systems onto one cut. Shared with the
/// headless parser so `hotl -p` and the console reject the same nonsense in
/// the same words.
pub(crate) fn check_lineage_flags(
    resuming: bool,
    forking: bool,
    keep: Option<usize>,
    keep_turns: Option<usize>,
) -> Result<(), String> {
    if resuming && forking {
        return Err(
            "either resume or fork a session, not both — a fork always starts a new \
                    session, so -r has nothing left to mean"
                .to_string(),
        );
    }
    if keep.is_some() && keep_turns.is_some() {
        return Err("pass one of --keep or --keep-turns, not both".to_string());
    }
    if !forking && (keep.is_some() || keep_turns.is_some()) {
        return Err(
            "--keep/--keep-turns requires --fork-from — there is nothing to cut back \
                    without a session to fork"
                .to_string(),
        );
    }
    Ok(())
}

fn parse_tui_args(args: &[String]) -> Result<TuiArgs, i32> {
    let raw = parse_tui_flags(args).map_err(|e| {
        eprintln!("hotl: {e}");
        2
    })?;
    let RawTuiArgs {
        spec,
        spec_is_positional,
        resume_bare,
        name,
        fork_from,
        keep,
        keep_turns,
        search,
        worktree,
        no_worktree,
        plan,
        sandbox,
    } = raw;
    crate::agent::headless::args::set_launch_flags(crate::agent::headless::args::LaunchFlags {
        plan,
        sandbox,
    });
    let sessions = newest_first();
    let spec = match spec {
        Some(arg) if spec_is_positional => Some(by_prefix(&arg)?),
        Some(arg) => Some(resolve_session_arg(&arg, &sessions)?),
        None if resume_bare => Some(pick_session(search.as_deref())?),
        None => None,
    };
    let fork_from = match fork_from {
        Some(arg) => {
            let id = resolve_session_arg(&arg, &sessions)?;
            // Library code never prints; this is the CLI, and the honest
            // framing of the feature's economics belongs where the user can
            // still change their mind about running the phases back-to-back.
            if let Some(note) = crate::agent::session::lineage::cold_cache_note(
                &crate::agent::paths::sessions_dir(),
                &id,
                hotl_provider::CacheTtl::OneHour,
            ) {
                eprintln!("hotl: {note}");
            }
            Some(id)
        }
        None => None,
    };
    Ok(TuiArgs {
        spec,
        name,
        fork_from,
        keep,
        keep_turns,
        worktree,
        no_worktree,
    })
}

/// `-r <arg>` resolution: picker list number → unique id-prefix → unique
/// exact name. Ambiguity errors; it never falls through past a hit.
fn resolve_session_arg(arg: &str, sessions: &[hotl_store::SessionSummary]) -> Result<String, i32> {
    session_arg(arg, &[], sessions).map_err(|e| {
        eprintln!("hotl: {e}");
        2
    })
}

/// The quiet half, shared with `/resume`. `listed` is the ids a `/resume`
/// listing numbered; empty means the number counts newest-first, as `-r N`.
fn session_arg(
    arg: &str,
    listed: &[String],
    sessions: &[hotl_store::SessionSummary],
) -> Result<String, String> {
    // The picker list number is the console's own coordinate — it means
    // nothing headless, so it lives here rather than in the shared resolver.
    if let Ok(n) = arg.parse::<usize>() {
        if let Some(id) = n.checked_sub(1).and_then(|i| listed.get(i)) {
            return Ok(id.clone());
        }
        if listed.is_empty() && (1..=sessions.len().min(PICKER_ROWS)).contains(&n) {
            return Ok(sessions[n - 1].id.clone());
        }
    }
    crate::agent::session::lineage::resolve_session_ref(arg, sessions)
}

/// What `/resume <arg>` asks for.
#[derive(Debug, PartialEq, Eq)]
enum ResumeAsk {
    /// Show the sessions, optionally only those mentioning the text.
    List(Option<String>),
    /// Switch to the one this names.
    Pick(String),
}

fn parse_resume_arg(arg: &str) -> Result<ResumeAsk, String> {
    let arg = arg.trim();
    if let Some(rest) = arg.strip_prefix("--search") {
        let needle = rest.trim();
        if !needle.is_empty() && rest.starts_with(char::is_whitespace) {
            return Ok(ResumeAsk::List(Some(needle.to_string())));
        }
    }
    match arg {
        "" => Ok(ResumeAsk::List(None)),
        a if a.starts_with('-') => {
            Err("usage: /resume [number | id-prefix | name | --search <text>]".to_string())
        }
        a => Ok(ResumeAsk::Pick(a.to_string())),
    }
}

/// What a `/resume` came to: a listing to show, or a session id to open.
enum ResumeTarget {
    Listing(Vec<String>),
    Session(String),
}

fn resume_target(arg: &str, listed: &mut Vec<String>) -> Result<ResumeTarget, String> {
    match parse_resume_arg(arg)? {
        ResumeAsk::List(search) => {
            let rows = picker_rows(newest_first(), search.as_deref())?;
            // One notice per line: a notice reflows its text as prose.
            let mut lines = vec!["saved sessions — /resume <number> switches:".to_string()];
            for (_, row) in &rows {
                lines.extend(row.lines().map(String::from));
            }
            *listed = rows.into_iter().map(|(id, _)| id).collect();
            Ok(ResumeTarget::Listing(lines))
        }
        ResumeAsk::Pick(arg) => {
            session_arg(&arg, listed, &newest_first()).map(ResumeTarget::Session)
        }
    }
}

fn internal_failure(text: &str) -> String {
    format!("an internal task failed: {text} — this session may not respond; quit and resume it")
}

fn push_notice(state: &mut State, text: String) {
    state
        .transcript
        .push(hotl_tui::app::TranscriptItem::Notice { text: text.into() });
}

fn by_prefix(prefix: &str) -> Result<String, i32> {
    positional_session(prefix, &newest_first()).map_err(|e| {
        eprintln!("hotl: {e}");
        2
    })
}

fn positional_session(
    word: &str,
    sessions: &[hotl_store::SessionSummary],
) -> Result<String, String> {
    let matches: Vec<_> = sessions.iter().filter(|s| s.id.starts_with(word)).collect();
    match matches.len() {
        1 => return Ok(matches[0].id.clone()),
        0 => {}
        _ => {
            return Err(crate::agent::session::lineage::ambiguous_sessions(
                word, &matches,
            ))
        }
    }
    if word.contains(char::is_whitespace) {
        let first: String = word.chars().take(60).collect();
        return Err(format!(
            "\"{first}\" looks like a prompt, not a session id.\n  \
             one-shot:    hotl -p \"{first}\"\n  \
             interactive: run hotl, then type it"
        ));
    }
    if word
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Err(format!(
            "no session id starts with `{word}` (hotl sessions lists them)"
        ));
    }
    match crate::nearest_subcommand(word) {
        Some(cmd) => Err(format!(
            "unknown command `{word}` — did you mean `hotl {cmd}`? (hotl --help lists commands)"
        )),
        None => Err(format!(
            "unknown command `{word}` (hotl --help lists commands; hotl sessions lists sessions)"
        )),
    }
}

fn newest_first() -> Vec<hotl_store::SessionSummary> {
    crate::agent::session::lineage::sessions_newest_first(&crate::agent::paths::sessions_dir())
}

/// The sessions whose log mentions `needle`, newest first, each with one
/// excerpt — the same scan `recall` runs, so the two agree on what a hit is.
pub(crate) fn filter_sessions(
    sessions: Vec<hotl_store::SessionSummary>,
    needle: &str,
) -> Vec<(hotl_store::SessionSummary, String)> {
    let needle = needle.to_lowercase();
    sessions
        .into_iter()
        .filter_map(|summary| {
            let hit = hotl_retrieval::session_log::scan_log(&summary.path, &needle, 1, None)
                .ok()?
                .pop()?;
            Some((summary, hit.2))
        })
        .collect()
}

/// One line of excerpt for the picker, clipped to the terminal width.
fn excerpt_line(excerpt: &str) -> String {
    let width = crossterm::terminal::size()
        .map(|(w, _)| usize::from(w))
        .unwrap_or(120)
        .clamp(40, 120)
        .saturating_sub(8);
    let flat: String = excerpt.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cut: String = flat.chars().take(width).collect();
    if cut.len() < flat.len() {
        cut.push('…');
    }
    cut
}

/// How many sessions a picker shows and numbers.
const PICKER_ROWS: usize = 20;

/// The picker's rows, newest first: each session id with its numbered line
/// (and, under a `search` filter, the excerpt that matched below it).
fn picker_rows(
    sessions: Vec<hotl_store::SessionSummary>,
    search: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    if sessions.is_empty() {
        return Err("no sessions to resume".to_string());
    }
    let sessions: Vec<(hotl_store::SessionSummary, Option<String>)> = match search {
        Some(needle) => {
            let found = filter_sessions(sessions, needle);
            if found.is_empty() {
                return Err(format!("no session mentions `{needle}`"));
            }
            found.into_iter().map(|(s, e)| (s, Some(e))).collect()
        }
        None => sessions.into_iter().map(|s| (s, None)).collect(),
    };
    Ok(sessions
        .into_iter()
        .take(PICKER_ROWS)
        .enumerate()
        .map(|(i, (summary, excerpt))| {
            let from = summary
                .parent
                .as_deref()
                .map(|p| format!("  ↳ from {}", &p[..p.len().min(8)]))
                .unwrap_or_default();
            let mut row = picker_row(
                i + 1,
                &summary.id,
                picker_label(summary.name, summary.title),
                summary.worktree.map(|(_, b)| b),
                &age(summary.modified),
                &from,
            );
            if let Some(e) = excerpt {
                row.push_str(&format!("\n      ↪ {}", excerpt_line(&e)));
            }
            (summary.id, row)
        })
        .collect())
}

/// Plain pre-TUI list prompt. With a `search` filter, only matching sessions
/// are listed, each with an excerpt. `/resume` shows the same rows in-session.
fn pick_session(search: Option<&str>) -> Result<String, i32> {
    let rows = picker_rows(newest_first(), search).map_err(|e| {
        eprintln!("hotl: {e}");
        2
    })?;
    eprintln!("pick a session:");
    for (_, row) in &rows {
        eprintln!("{row}");
    }
    choose_row(&rows, &mut io::stdin().lock(), &mut io::stderr())
}

fn choose_row(
    rows: &[(String, String)],
    input: &mut impl io::BufRead,
    out: &mut impl io::Write,
) -> Result<String, i32> {
    for attempt in 1..=PICKER_TRIES {
        let _ = write!(out, "> ");
        let _ = out.flush();
        let mut line = String::new();
        match input.read_line(&mut line) {
            Ok(0) => {
                let _ = writeln!(out, "hotl: not a valid choice");
                return Err(2);
            }
            Ok(_) => {}
            Err(_) => return Err(2),
        }
        let entry = line.trim();
        if entry.is_empty() {
            let _ = writeln!(out, "hotl: no session picked");
            return Err(0);
        }
        if let Ok(n) = entry.parse::<usize>() {
            if (1..=rows.len()).contains(&n) {
                return Ok(rows[n - 1].0.clone());
            }
        }
        if attempt < PICKER_TRIES {
            let _ = writeln!(
                out,
                "type a number from 1 to {}, or press enter to cancel",
                rows.len()
            );
        }
    }
    let _ = writeln!(out, "hotl: not a valid choice");
    Err(2)
}

const PICKER_TRIES: usize = 3;

/// What the picker prints after the id: the name, else the generated title
/// marked as such (§5.7 — never claim a title is a name). `None` for neither.
pub(crate) fn picker_label(name: Option<String>, title: Option<String>) -> Option<String> {
    name.or_else(|| title.map(|t| format!("{t} (auto)")))
}

/// One picker line: `  3) 01JC…  fix-auth  ⎇ fix-auth  2h ago  ↳ from 01JB…`.
/// The branch (0065) follows the label; a derived worktree's session has no
/// label, so its row reads `id  ⎇ hotl/id`.
fn picker_row(
    n: usize,
    id: &str,
    label: Option<String>,
    branch: Option<String>,
    age: &str,
    from: &str,
) -> String {
    let mut row = format!("  {n}) {id}");
    if let Some(label) = label {
        row.push_str(&format!("  {label}"));
    }
    if let Some(b) = branch {
        row.push_str(&format!("  ⎇ {b}"));
    }
    row.push_str(&format!("  {age}{from}"));
    row
}

pub(crate) fn age(t: SystemTime) -> String {
    let secs = t.elapsed().map(|d| d.as_secs()).unwrap_or(0);
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_earliest_wake_fires_first_and_the_later_one_still_fires() {
        let now = tokio::time::Instant::now();
        let mut wakes = Vec::new();
        super::add_wake(&mut wakes, now + std::time::Duration::from_millis(2_000));
        super::add_wake(&mut wakes, now + std::time::Duration::from_millis(500));
        assert_eq!(
            super::next_wake(&wakes),
            Some(now + std::time::Duration::from_millis(500))
        );
        super::drop_fired_wakes(&mut wakes, now + std::time::Duration::from_millis(500));
        assert_eq!(
            super::next_wake(&wakes),
            Some(now + std::time::Duration::from_millis(2_000))
        );
        super::drop_fired_wakes(&mut wakes, now + std::time::Duration::from_millis(2_000));
        assert_eq!(super::next_wake(&wakes), None);
    }

    #[test]
    fn a_lost_task_says_what_failed_and_what_to_do() {
        assert_eq!(
            super::internal_failure("the reader lost its pipe"),
            "an internal task failed: the reader lost its pipe — this session may not respond; quit and resume it"
        );
    }

    #[test]
    fn a_resume_that_does_not_switch_leaves_the_running_shell_alone() {
        let token = tokio_util::sync::CancellationToken::new();
        let mut cancel = Some(token.clone());
        let mut current = Some(7);
        super::settle_shell_for_resume(false, &mut cancel, &mut current);
        assert!(!token.is_cancelled());
        assert!(cancel.is_some());
        assert_eq!(current, Some(7));
        super::settle_shell_for_resume(true, &mut cancel, &mut current);
        assert!(token.is_cancelled());
        assert!(cancel.is_none() && current.is_none());
    }

    #[test]
    fn a_resume_switch_puts_a_held_prompt_back_in_the_editor() {
        let mut old = hotl_tui::app::State::new(false, String::new());
        old.held_prompt = Some((
            "explain the failure".into(),
            hotl_tui::paste::PromptPayload::text_only("explain the failure".into()),
        ));
        let state = super::state_for_resumed_session(old);
        assert_eq!(state.editor.text(), "explain the failure");
        assert!(state.held_prompt.is_none());
        assert!(state.transcript.iter().any(|i| matches!(i,
            hotl_tui::app::TranscriptItem::Notice { text } if text.as_str().contains("not sent"))));
    }

    #[test]
    fn a_resume_switch_with_a_draft_keeps_the_draft_and_names_the_held_prompt() {
        let mut old = hotl_tui::app::State::new(false, String::new());
        old.editor.set_text("half typed");
        old.held_prompt = Some((
            "explain the failure".into(),
            hotl_tui::paste::PromptPayload::text_only("explain the failure".into()),
        ));
        let state = super::state_for_resumed_session(old);
        assert_eq!(state.editor.text(), "half typed");
        assert!(state.transcript.iter().any(|i| matches!(i,
            hotl_tui::app::TranscriptItem::Notice { text }
                if text.as_str() == "held message not sent: \"explain the failure\"")));
    }

    #[test]
    fn only_the_current_shell_run_may_land() {
        assert!(super::is_current_shell_run(Some(3), 3));
        assert!(!super::is_current_shell_run(Some(4), 3));
        assert!(!super::is_current_shell_run(None, 3));
    }

    #[test]
    fn abandoning_a_shell_cancels_its_token_and_forgets_the_run() {
        let token = tokio_util::sync::CancellationToken::new();
        let mut cancel = Some(token.clone());
        let mut current = Some(7);
        super::abandon_shell(&mut cancel, &mut current);
        assert!(token.is_cancelled());
        assert!(cancel.is_none() && current.is_none());
    }

    #[test]
    fn startup_titles_the_pane_with_the_resumed_color() {
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let opened = super::Opened {
            name: Some("fix-auth".into()),
            color: Some("pink".into()),
            ..Default::default()
        };
        super::seed_state(&mut state, "m".into(), opened, None);
        let cmds = super::startup_cmds(&mut state);
        assert!(
            cmds.iter().any(
                |c| matches!(c, hotl_tui::app::Cmd::SetTitle(t) if t == "hotl · fix-auth ● pink")
            ),
            "{cmds:?}"
        );
    }

    #[test]
    fn theme_commands_leave_the_queue_in_order_and_the_rest_stay() {
        let mut queue: std::collections::VecDeque<hotl_tui::app::Cmd> = [
            hotl_tui::app::Cmd::PreviewTheme("nord".into()),
            hotl_tui::app::Cmd::AppendHistory("kept".into()),
            hotl_tui::app::Cmd::SetTheme("gruvbox".into()),
        ]
        .into();
        assert_eq!(
            super::take_theme_cmds(&mut queue),
            vec![("nord".to_string(), false), ("gruvbox".to_string(), true)]
        );
        assert_eq!(queue, [hotl_tui::app::Cmd::AppendHistory("kept".into())]);
        assert!(super::take_theme_cmds(&mut queue).is_empty());
    }

    #[test]
    fn seed_state_keeps_the_first_run_picker_and_a_pre_open_notice() {
        let mut state = hotl_tui::app::State::new(false, "m".into());
        state.theme_picker = Some(hotl_tui::app::ThemePicker::open("tokyo-night", true));
        super::push_notice(&mut state, "theme: nord applied, not saved".into());
        super::seed_state(
            &mut state,
            "m".into(),
            super::Opened::default(),
            Some("hint".into()),
        );
        assert_eq!(
            state.theme_picker,
            Some(hotl_tui::app::ThemePicker::open("tokyo-night", true))
        );
        assert!(matches!(
            state.transcript.first(),
            Some(hotl_tui::app::TranscriptItem::Notice { text }) if text.contains("not saved")
        ));
        assert!(super::startup_cmds(&mut state)
            .iter()
            .all(|c| !matches!(c, hotl_tui::app::Cmd::SendPrompt(_))));
    }

    fn run_pre_open<T: Send + 'static>(
        shape: crate::RuntimeShape,
        build: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
    ) -> (Result<T, super::Leave>, Vec<std::time::Instant>) {
        let rt = crate::build_runtime(shape, None).unwrap();
        rt.block_on(async move {
            let d = tempfile::tempdir().unwrap();
            let mut state = hotl_tui::app::State::new(false, "m".into());
            let mut palette = hotl_theme::Palette::default();
            let mut cache = super::TranscriptCache::default();
            let (_key_tx, mut keys) = tokio::sync::mpsc::channel(8);
            let mut pastes = super::Pastes::new(super::PasteDir::new(d.path().to_path_buf()));
            let mut palette_ask = crate::theme_switch::PaletteAsk::new(false, d.path());
            let theme = hotl_theme::ThemeConfig::default();
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            let mut frames = Vec::new();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                super::pre_open_loop(
                    |state, palette, cache| {
                        terminal
                            .draw(|f| {
                                super::paint(
                                    f,
                                    state,
                                    palette,
                                    cache,
                                    hotl_theme::ColorDepth::TrueColor,
                                )
                            })
                            .unwrap();
                        frames.push(std::time::Instant::now());
                        Ok(())
                    },
                    super::PreOpen {
                        state: &mut state,
                        palette: &mut palette,
                        cache: &mut cache,
                        keys: &mut keys,
                        pastes: &mut pastes,
                        palette_ask: &mut palette_ask,
                        theme: &theme,
                        config_path: None,
                        copy_on_select: false,
                    },
                    build,
                ),
            )
            .await
            .expect("the engine build finished within 10 s");
            (result, frames)
        })
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_console_keeps_drawing_while_the_engine_builds() {
        let held = std::sync::Arc::new(std::sync::Mutex::new(None));
        let during = held.clone();
        let (result, frames) = run_pre_open(crate::RuntimeShape::Workers(2), async move {
            let start = std::time::Instant::now();
            std::thread::sleep(std::time::Duration::from_millis(300));
            *during.lock().unwrap() = Some((start, std::time::Instant::now()));
            Ok(())
        });
        assert_eq!(result, Ok(()));
        let (start, end) = held.lock().unwrap().expect("the build ran");
        let drawn = frames
            .iter()
            .filter(|at| **at >= start && **at <= end)
            .count();
        assert!(
            drawn >= 5,
            "{drawn} frames drawn while the engine was being built"
        );
    }

    #[test]
    fn a_failed_build_is_shown_and_hotl_exits_1() {
        for shape in [
            crate::RuntimeShape::OneThread,
            crate::RuntimeShape::Workers(3),
        ] {
            let (result, frames) =
                run_pre_open::<()>(shape, async { Err("no API key for anthropic".to_string()) });
            assert_eq!(
                result,
                Err(super::Leave {
                    code: 1,
                    message: Some("no API key for anthropic".into()),
                }),
                "{shape:?}"
            );
            assert!(!frames.is_empty(), "{shape:?}");
        }
    }

    struct NoSecrets;

    impl hotl_platform::SecretStore for NoSecrets {
        fn get(&self, _name: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn tui_main_without_a_key_prints_the_error_and_the_first_run_hint_and_never_enters_the_screen()
    {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("hotl");
        let cfg = crate::config::Config::default();
        let lines = super::pre_screen_refusal(&cfg, &NoSecrets, &missing).expect("refused");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with("hotl: no API key for anthropic/"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            format!(
                "hotl: first run — no config at {}. `hotl setup` writes a starter config; \
                 `hotl doctor` checks your setup.",
                missing.display()
            )
        );
        let lines = super::pre_screen_refusal(&cfg, &NoSecrets, d.path()).expect("refused");
        assert_eq!(lines.len(), 1, "{lines:?}");
        let src = include_str!("tui.rs").replace("\r\n", "\n");
        let start = src.find("pub async fn tui_main").expect("tui_main");
        let body = &src[start..];
        let check = body.find("pre_screen_refusal(").expect("the key check");
        for later in [
            "History::load",
            "theme_switch::should_ask",
            "TerminalGuard::enter",
            "trap_signals",
        ] {
            let at = body.find(later).expect(later);
            assert!(check < at, "the key check runs after {later}");
        }
    }

    #[test]
    fn the_key_reader_starts_after_the_terminal_query() {
        let src = include_str!("tui.rs").replace("\r\n", "\n");
        let start = src.find("pub async fn tui_main").expect("tui_main");
        let body = &src[start..];
        let enter = body.find("TerminalGuard::enter").expect("enter");
        let reader = body.find("spawn_key_reader(").expect("reader");
        assert!(
            enter < reader,
            "the key reader holds the terminal's reader during the query"
        );
    }

    #[test]
    fn first_run_notices_name_bypass_and_how_to_turn_prompts_on() {
        let notices = |state: &hotl_tui::app::State| -> Vec<String> {
            state
                .transcript
                .iter()
                .filter_map(|item| match item {
                    hotl_tui::app::TranscriptItem::Notice { text } => Some(text.to_string()),
                    _ => None,
                })
                .collect()
        };
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let opened = super::Opened {
            mode: "bypass".into(),
            ..Default::default()
        };
        super::seed_state(&mut state, "m".into(), opened, Some("hint".into()));
        assert_eq!(
            notices(&state),
            [
                "hint",
                "permission mode is bypass: tool calls run without asking, inside the sandbox. \
                 /mode ask turns prompts on.",
                "type a request, or / for commands",
            ]
        );
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let opened = super::Opened {
            mode: "ask".into(),
            ..Default::default()
        };
        super::seed_state(&mut state, "m".into(), opened, Some("hint".into()));
        assert_eq!(
            notices(&state),
            ["hint", "type a request, or / for commands"]
        );
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let opened = super::Opened {
            mode: "bypass".into(),
            ..Default::default()
        };
        super::seed_state(&mut state, "m".into(), opened, None);
        assert!(notices(&state).is_empty());
    }

    #[test]
    fn a_resumed_session_keeps_the_active_theme_name() {
        let mut old = hotl_tui::app::State::new(false, "m".into());
        old.theme_name = "dracula".into();
        assert_eq!(super::state_for_resumed_session(old).theme_name, "dracula");
    }

    #[test]
    fn a_resumed_session_keeps_the_bell_setting() {
        let mut old = hotl_tui::app::State::new(false, "m".into());
        old.bell_on_ask = true;
        assert!(super::state_for_resumed_session(old).bell_on_ask);
    }

    #[test]
    fn a_resumed_session_keeps_what_the_terminal_said_about_shift_enter() {
        let mut old = hotl_tui::app::State::new(false, "m".into());
        old.shift_enter = true;
        assert!(super::state_for_resumed_session(old).shift_enter);
    }

    #[test]
    fn seed_state_restores_a_known_color_and_drops_an_unknown_one() {
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let opened = super::Opened {
            color: Some("Pink".into()),
            ..Default::default()
        };
        super::seed_state(&mut state, "m".into(), opened, None);
        assert_eq!(state.session_color.as_deref(), Some("pink"));
        let opened = super::Opened {
            color: Some("magenta".into()),
            ..Default::default()
        };
        super::seed_state(&mut state, "m".into(), opened, None);
        assert_eq!(state.session_color, None);
    }

    use super::{
        clipboard_paste, defers_draw, draw_after, is_paste_key, parse_tui_args, parse_tui_flags,
        resolve_mouse, resolve_session_arg, stamp_finished, terminal_msg, ClipboardSource,
        WHEEL_ROWS,
    };
    use super::{translate, FrameReader, ServerMsg};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use hotl_tui::app::Phase;
    use hotl_tui::app::{update, Msg, State};
    use hotl_tui::frame::Update;
    use serde_json::json;
    use std::time::Duration;
    use std::time::SystemTime;

    use hotl_tui::paste::{ImageAttachment, PromptPayload};

    /// `open_session` runs with the screen already taken (0033 Task 8b), so
    /// the printing `acp_factory` wrapper would scribble startup warnings on it.
    #[test]
    fn open_session_never_prints_under_the_screen() {
        let src = include_str!("tui.rs").replace("\r\n", "\n");
        let start = src.find("async fn open_session").expect("open_session");
        let end = start + src[start..].find("\n}\n").expect("open_session ends");
        let body = &src[start..end];
        assert!(
            !body.contains("acp_factory") && !body.contains("eprintln!"),
            "open_session prints directly — warnings belong in `Opened::warnings`"
        );
    }

    fn plain_expand(text: &str) -> String {
        crate::setup::expand_file_refs(text, &refs())
    }

    fn refs() -> crate::setup::FileRefPolicy {
        crate::setup::FileRefPolicy::typed(
            Default::default(),
            std::path::Path::new("/nonexistent-hotl-config"),
            std::path::Path::new("/nonexistent-hotl-data"),
            None,
        )
    }

    fn payload(text: &str, images: Vec<ImageAttachment>) -> PromptPayload {
        PromptPayload {
            text: text.into(),
            images,
        }
    }

    fn attachment(marker: &str, path: &str) -> ImageAttachment {
        ImageAttachment {
            marker: marker.into(),
            path: path.into(),
            media_type: "image/png".into(),
            data: None,
        }
    }

    // ---- 0047 P0 T5: ctrl-v clipboard paste through the [Image #N] path ----

    struct FakeClipboard {
        image: Option<Vec<u8>>,
        text: Option<String>,
    }

    impl ClipboardSource for FakeClipboard {
        fn image_png(&mut self) -> Option<Vec<u8>> {
            self.image.clone()
        }
        fn text(&mut self) -> Option<String> {
            self.text.clone()
        }
    }

    #[test]
    fn a_clipboard_image_lands_as_a_temp_png_and_an_image_token() {
        let dir = tempfile::tempdir().unwrap();
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        let mut src = FakeClipboard {
            image: Some(png.clone()),
            text: Some("ignored: the image wins".into()),
        };
        let pastes = super::PasteDir::new(dir.path().to_path_buf());
        let msg = clipboard_paste(&mut src, &pastes).expect("an image pastes");
        let Msg::Paste(path) = &msg else {
            panic!("expected Msg::Paste, got {msg:?}");
        };
        assert!(path.starts_with(dir.path().to_str().unwrap()), "{path}");
        assert!(path.ends_with(".png"), "{path}");
        assert_eq!(
            std::fs::read(path).unwrap(),
            png,
            "the bytes on disk are the clipboard's"
        );
        // The same pipeline a dropped file takes: the path compacts to a token.
        let mut state = State::new(false, "m".into());
        update(&mut state, msg);
        assert_eq!(state.editor.text(), "[Image #1]");
    }

    #[test]
    fn clipboard_text_pastes_literally_and_an_empty_clipboard_is_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        let mut src = FakeClipboard {
            image: None,
            text: Some("hello".into()),
        };
        let msg = clipboard_paste(&mut src, &super::PasteDir::new(dir.path().to_path_buf()))
            .expect("text pastes");
        assert_eq!(msg, Msg::Paste("hello".into()));
        let mut state = State::new(false, "m".into());
        update(&mut state, msg);
        assert_eq!(state.editor.text(), "hello");

        let mut src = FakeClipboard {
            image: None,
            text: None,
        };
        assert_eq!(
            clipboard_paste(&mut src, &super::PasteDir::new(dir.path().to_path_buf())),
            Err("clipboard: nothing pastable".to_string())
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "no stray file"
        );
    }

    struct SlowClipboard;

    impl ClipboardSource for SlowClipboard {
        #[allow(clippy::disallowed_methods)]
        fn image_png(&mut self) -> Option<Vec<u8>> {
            std::thread::sleep(Duration::from_secs(1));
            None
        }
        fn text(&mut self) -> Option<String> {
            Some("pasted".into())
        }
    }

    #[test]
    fn a_slow_clipboard_does_not_hold_keys() {
        let dir = tempfile::tempdir().unwrap();
        let typed_while_waiting = std::sync::Mutex::new(None);
        let finished = std::sync::Mutex::new(None);
        let started = std::time::Instant::now();
        let gap = hotl_testkit::stays_live(async {
            let mut pastes = super::Pastes::new(super::PasteDir::new(dir.path().to_path_buf()));
            let (key_tx, mut key_rx) = tokio::sync::mpsc::channel(4);
            pastes.start(Box::new(SlowClipboard));
            for c in ['a', 'b'] {
                key_tx
                    .send(Event::Key(KeyEvent::new(
                        KeyCode::Char(c),
                        KeyModifiers::NONE,
                    )))
                    .await
                    .unwrap();
            }
            let mut state = State::new(false, "m".into());
            let mut keys_left = 2;
            loop {
                tokio::select! {
                    Some(ev) = key_rx.recv() => {
                        if let Some(msg) = terminal_msg(ev, false) {
                            update(&mut state, msg);
                        }
                        keys_left -= 1;
                        if keys_left == 0 {
                            *typed_while_waiting.lock().unwrap() =
                                Some((started.elapsed(), state.editor.text()));
                        }
                    }
                    pasted = tokio::time::timeout(Duration::from_secs(5), pastes.next()) => {
                        let pasted = pasted.expect("the paste arrives");
                        if let Some(msg) = super::paste_result(&mut state, pasted) {
                            update(&mut state, msg);
                        }
                        *finished.lock().unwrap() = Some(state);
                        break;
                    }
                }
            }
        });
        let (at, text) = typed_while_waiting
            .into_inner()
            .unwrap()
            .expect("the keys were handled");
        assert!(at < Duration::from_millis(500), "{at:?}");
        assert_eq!(text, "ab");
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(gap < Duration::from_millis(100), "{gap:?}");
        let state: State = finished.into_inner().unwrap().expect("the loop ended");
        assert_eq!(state.editor.text(), "abpasted");
    }

    #[test]
    fn pasted_images_are_removed_at_exit() {
        let base = tempfile::tempdir().unwrap();
        let pastes = super::PasteDir::new(base.path().to_path_buf());
        let mut paths = Vec::new();
        for _ in 0..2 {
            let mut src = FakeClipboard {
                image: Some(vec![0x89, b'P', b'N', b'G']),
                text: None,
            };
            let Ok(Msg::Paste(path)) = clipboard_paste(&mut src, &pastes) else {
                panic!("an image pastes");
            };
            paths.push(std::path::PathBuf::from(path));
        }
        let dir = paths[0].parent().unwrap().to_path_buf();
        assert_eq!(paths[1].parent(), Some(dir.as_path()));
        assert_ne!(dir, base.path());
        assert!(paths.iter().all(|p| p.exists()));
        drop(pastes);
        assert!(!dir.exists(), "{dir:?}");
        assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
    }

    fn slow_first(
        p: PromptPayload,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PromptPayload> + Send>> {
        Box::pin(async move {
            if p.text.starts_with("first") {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            PromptPayload {
                text: format!("{} loaded", p.text),
                images: p.images,
            }
        })
    }

    #[test]
    fn two_prompts_leave_in_submit_order_when_the_first_loads_slowly() {
        use hotl_tui::app::Cmd;
        let sent = std::sync::Mutex::new(Vec::new());
        let gap = hotl_testkit::stays_live(async {
            let mut outbox = super::Outbox::new(slow_first);
            let mut ready_in_order = Vec::new();
            assert_eq!(
                outbox.admit(Cmd::SendPrompt(payload("first @[a]", Vec::new()))),
                None
            );
            assert_eq!(
                outbox.admit(Cmd::SendSteer(payload(
                    "second [Image #1]",
                    vec![attachment("[Image #1]", "/x.png")]
                ))),
                None
            );
            assert_eq!(
                outbox.admit(Cmd::SendPrompt(payload("third", Vec::new()))),
                None
            );
            assert_eq!(outbox.admit(Cmd::Cancel), None);
            assert_eq!(outbox.admit(Cmd::Quit), Some(Cmd::Quit));
            while !outbox.is_empty() {
                let ready = tokio::time::timeout(Duration::from_secs(5), outbox.next_ready())
                    .await
                    .expect("the loads finish");
                ready_in_order.extend(ready);
            }
            *sent.lock().unwrap() = ready_in_order;
            assert_eq!(
                outbox.admit(Cmd::SendPrompt(payload("plain", Vec::new()))),
                Some(Cmd::SendPrompt(payload("plain", Vec::new())))
            );
        });
        assert!(gap < Duration::from_millis(100), "{gap:?}");
        assert_eq!(
            sent.into_inner().unwrap(),
            vec![
                Cmd::SendPrompt(payload("first @[a] loaded", Vec::new())),
                Cmd::SendSteer(payload(
                    "second [Image #1] loaded",
                    vec![attachment("[Image #1]", "/x.png")]
                )),
                Cmd::SendPrompt(payload("third", Vec::new())),
                Cmd::Cancel,
            ]
        );
    }

    #[test]
    fn encode_png_round_trips_rgba_and_rejects_a_short_buffer() {
        let rgba = [255, 0, 0, 255, 0, 0, 255, 128];
        let bytes = super::encode_png(2, 1, &rgba).expect("2x1 encodes");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let mut reader = png::Decoder::new(std::io::Cursor::new(&bytes))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(&buf[..info.buffer_size()], &rgba);
        assert_eq!(super::encode_png(2, 2, &rgba), None, "dimensions disagree");
    }

    fn char_key(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn run_bursts(
        state: &mut State,
        keys: &mut tokio::sync::mpsc::Receiver<Event>,
    ) -> (usize, Vec<hotl_tui::app::Cmd>) {
        let mut draws = 0;
        let mut queue = std::collections::VecDeque::new();
        let mut pastes = super::Pastes::new(super::PasteDir::new(std::env::temp_dir()));
        while let Ok(first) = keys.try_recv() {
            super::key_burst(first, keys, |ev| {
                super::apply_key(state, &mut pastes, &mut queue, ev, false)
            });
            draws += 1;
        }
        (draws, queue.into())
    }

    fn filled(events: impl IntoIterator<Item = Event>) -> tokio::sync::mpsc::Receiver<Event> {
        let events: Vec<Event> = events.into_iter().collect();
        let (tx, rx) = tokio::sync::mpsc::channel(events.len().max(1));
        for ev in events {
            tx.try_send(ev).expect("room in the channel");
        }
        rx
    }

    #[test]
    fn a_burst_of_keys_is_applied_in_order_before_one_draw() {
        let typed: String = (0..200).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        let mut keys = filled(typed.chars().map(char_key));
        let mut state = State::new(false, String::new());
        let (draws, _) = run_bursts(&mut state, &mut keys);
        assert_eq!(state.editor.text(), typed);
        assert_eq!(draws, 1);
    }

    #[test]
    fn a_burst_longer_than_the_cap_still_draws() {
        let mut keys = filled((0..300).map(|_| char_key('x')));
        let mut state = State::new(false, String::new());
        let (draws, _) = run_bursts(&mut state, &mut keys);
        assert_eq!(state.editor.text(), "x".repeat(300));
        assert_eq!(draws, 2);
    }

    #[test]
    fn commands_from_a_burst_run_in_key_order() {
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let mut keys = filled([
            char_key('a'),
            enter.clone(),
            char_key('b'),
            enter.clone(),
            char_key('c'),
            enter,
        ]);
        let mut state = State::new(false, String::new());
        let (draws, cmds) = run_bursts(&mut state, &mut keys);
        let sent: Vec<&str> = cmds
            .iter()
            .filter_map(|c| match c {
                hotl_tui::app::Cmd::SendPrompt(p) | hotl_tui::app::Cmd::SendSteer(p) => {
                    Some(p.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(sent, ["a", "b", "c"], "{cmds:?}");
        assert_eq!(draws, 1);
    }

    #[test]
    fn a_burst_stops_at_the_editor_key_and_keeps_the_keys_after_it() {
        let ctrl_g = Event::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        let mut keys = filled([char_key('a'), ctrl_g, char_key('b')]);
        let mut state = State::new(false, String::new());
        let mut queue = std::collections::VecDeque::new();
        let mut pastes = super::Pastes::new(super::PasteDir::new(std::env::temp_dir()));
        let first = keys.try_recv().unwrap();
        super::key_burst(first, &mut keys, |ev| {
            super::apply_key(&mut state, &mut pastes, &mut queue, ev, false)
        });
        let editors: Vec<_> = queue
            .iter()
            .filter_map(|c| match c {
                hotl_tui::app::Cmd::OpenEditor(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(editors, ["a"], "{queue:?}");
        let left = keys.try_recv().expect("the key after the editor key waits");
        assert!(matches!(
            left,
            Event::Key(KeyEvent {
                code: KeyCode::Char('b'),
                ..
            })
        ));
    }

    #[test]
    fn only_a_plain_ctrl_v_press_is_the_paste_chord() {
        let press = |code, mods| Event::Key(KeyEvent::new(code, mods));
        assert!(is_paste_key(&press(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL
        )));
        assert!(!is_paste_key(&press(
            KeyCode::Char('v'),
            KeyModifiers::NONE
        )));
        assert!(!is_paste_key(&press(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )));
        let mut release = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);
        release.kind = KeyEventKind::Release;
        assert!(!is_paste_key(&Event::Key(release)));
    }

    /// 0033 Task 2: only streamed deltas ride the tick; every other message
    /// draws immediately.
    #[test]
    fn deltas_defer_everything_else_draws() {
        assert!(defers_draw(&Msg::Update(Update::from(
            json!({"type": "text_delta", "text": "x"})
        ))));
        assert!(defers_draw(&Msg::Update(Update::from(
            json!({"type": "thinking_delta", "text": "x"})
        ))));
        // 0039 D9: children arrive at up to 4× the parent's tool rate.
        assert!(defers_draw(&Msg::Update(Update::from(
            json!({"type": "child_tool", "parent_id": "p", "id": "c", "name": "read", "summary": "read ./x", "phase": "start"})
        ))));
        // 0062 T1: sub-agent prose arrives at N children × their delta rate;
        // a full frame per chunk is what made three streaming agents lag.
        assert!(defers_draw(&Msg::Update(Update::from(
            json!({"type": "child_text", "parent_id": "p", "text": "x"})
        ))));
        assert!(defers_draw(&Msg::Update(Update::from(
            json!({"type": "tool_input_progress", "calls": 1, "bytes": 10})
        ))));
        assert!(!defers_draw(&Msg::Update(Update::from(
            json!({"type": "tool_start", "name": "bash", "summary": ""})
        ))));
        assert!(!defers_draw(&Msg::Tick));
    }

    #[test]
    fn a_held_child_delta_draws_on_the_next_background_tick() {
        let mut s = State::new(true, "m".into());
        for frame in [
            json!({"type":"tool_start","id":"s1","name":"spawn","summary":"spawn s1"}),
            json!({"type":"child_tool","parent_id":"s1","id":"a1","name":"agent","summary":"explore","phase":"start"}),
            json!({"type":"tool_done","id":"s1","ok":true}),
        ] {
            update(&mut s, Msg::Update(frame.into()));
        }
        update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "end_turn".into(),
                outcome_text: None,
                usage: json!({}),
                finished_at: None,
            },
        );
        assert!(s.wants_tick());
        assert_eq!(draw_after(false, true, false, &s), (false, true));
        update(&mut s, Msg::Tick);
        assert!(!s.tick_draws(), "the first tick moves no spinner frame");
        assert_eq!(draw_after(true, false, true, &s), (true, false));
        assert_eq!(draw_after(true, false, false, &s), (false, false));
        assert_eq!(draw_after(false, false, false, &s), (true, false));
    }

    #[derive(Default)]
    struct CountingScreen(usize);

    impl super::Retake for CountingScreen {
        fn retake(&mut self) {
            self.0 += 1;
        }
    }

    #[test]
    fn a_background_panic_takes_the_screen_back_and_adds_an_error_item() {
        let mut s = State::new(true, "m".into());
        let mut screen = CountingScreen::default();
        assert!(!super::recover_from_panic(None, &mut screen, &mut s));
        assert_eq!(screen.0, 0);
        assert!(s.transcript.is_empty());
        assert!(super::recover_from_panic(
            Some(crate::term::Panicked {
                text: "the reader lost its pipe".into(),
                action: crate::term::PanicAction::RestoreAndPrint,
            }),
            &mut screen,
            &mut s
        ));
        assert_eq!(screen.0, 1);
        assert!(matches!(
            s.transcript.last(),
            Some(hotl_tui::app::TranscriptItem::Error { text })
                if **text == *super::internal_failure("the reader lost its pipe")
        ));
    }

    #[test]
    fn a_stop_after_a_shown_worker_panic_names_the_panic() {
        assert_eq!(
            super::stopped("the input thread stopped", None).to_string(),
            "the input thread stopped"
        );
        assert_eq!(
            super::stopped("the input thread stopped", Some("boom (at src/x.rs:7)")).to_string(),
            "the input thread stopped after an internal task failed: boom (at src/x.rs:7)"
        );
    }

    #[test]
    fn a_worker_panic_is_shown_as_a_notice() {
        let mut s = State::new(true, "m".into());
        let mut screen = CountingScreen::default();
        assert!(super::recover_from_panic(
            Some(crate::term::Panicked {
                text: "a worker lost its pipe (at src/x.rs:7)".into(),
                action: crate::term::PanicAction::RecordOnly,
            }),
            &mut screen,
            &mut s
        ));
        assert_eq!(screen.0, 0, "the screen was never given up");
        assert_eq!(s.transcript.len(), 1);
        assert!(matches!(
            s.transcript.last(),
            Some(hotl_tui::app::TranscriptItem::Error { text })
                if **text == *super::internal_failure("a worker lost its pipe (at src/x.rs:7)")
        ));
    }

    #[test]
    fn the_ticker_is_armed_only_while_something_moves() {
        let mut s = State::new(true, "m".into());
        assert!(!super::ticker_armed(&s));
        update(
            &mut s,
            Msg::Update(Update::from(
                json!({"type":"tool_start","id":"t1","name":"bash","summary":"sleep"}),
            )),
        );
        assert!(super::ticker_armed(&s));
        update(
            &mut s,
            Msg::Update(Update::from(
                json!({"type":"tool_done","id":"t1","ok":true}),
            )),
        );
        update(
            &mut s,
            Msg::PromptResult {
                outcome_kind: "end_turn".into(),
                outcome_text: None,
                usage: json!({}),
                finished_at: None,
            },
        );
        assert!(!super::ticker_armed(&s));
    }

    #[test]
    fn a_delta_with_no_tick_armed_draws_now() {
        let s = State::new(true, "m".into());
        assert!(!s.wants_tick());
        assert_eq!(draw_after(false, true, false, &s), (true, false));
    }

    #[hotl_test_macros::test]
    async fn frames_seen_during_the_handshake_are_kept_in_order() {
        use tokio::io::AsyncWriteExt;
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let (cread, _cwrite) = tokio::io::split(client);
        let lines = [
            json!({"jsonrpc":"2.0","method":"_hotl/session/update","params":{"sessionId":"s","update":{"type":"replay_gap","turns":2}}}),
            json!({"jsonrpc":"2.0","id":3,"result":{}}),
            json!({"jsonrpc":"2.0","method":"_hotl/session/update","params":{"sessionId":"s","update":{"type":"user_replay","text":"hi","steer":false}}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"yo"},"_meta":{"hotl.dev/frame":{"type":"assistant_replay","text":"yo"}}}}}),
            json!({"jsonrpc":"2.0","id":5,"result":{"ok":true}}),
            json!({"jsonrpc":"2.0","method":"_hotl/session/update","params":{"sessionId":"s","update":{"type":"text_delta","text":"late"}}}),
        ];
        for line in lines {
            server
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut reader = super::FrameReader::new(cread);
        let (result, frames) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            super::wait_response(&mut reader, 5),
        )
        .await
        .expect("the reply arrives")
        .expect("a reply, not an error");
        assert_eq!(result, json!({"ok": true}));
        assert_eq!(
            frames,
            vec![
                Update::from(json!({"type":"replay_gap","turns":2})),
                Update::from(json!({"type":"user_replay","text":"hi","steer":false})),
                Update::from(json!({"type":"assistant_replay","text":"yo"})),
            ]
        );
    }

    #[hotl_test_macros::test]
    async fn file_refs_expand_on_the_way_out_not_in_the_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("note.txt");
        std::fs::write(&p, "CONTENTS").unwrap();
        let typed = format!("look at @[{}]", p.display());
        let send = |p| {
            super::outbound_with(
                p,
                plain_expand,
                super::load_image,
                crate::setup::FILE_REF_WAIT,
            )
        };
        assert!(send(payload(&typed, Vec::new()))
            .await
            .text
            .contains("CONTENTS"));
        assert_eq!(send(payload("plain", Vec::new())).await.text, "plain");
    }

    #[test]
    fn sending_a_prompt_with_a_file_ref_stays_live() {
        #[allow(clippy::disallowed_methods)]
        fn slow_disk(text: &str) -> String {
            std::thread::sleep(std::time::Duration::from_secs(1));
            crate::setup::expand_file_refs(text, &refs())
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("note.txt");
        std::fs::write(&p, "CONTENTS").unwrap();
        let typed = format!("look at @[{}]", p.display());
        let sent = std::sync::Mutex::new(None);
        let started = std::time::Instant::now();
        let gap = hotl_testkit::stays_live(async {
            let out = super::outbound_with(
                payload(&typed, Vec::new()),
                slow_disk,
                super::load_image,
                crate::setup::FILE_REF_WAIT,
            )
            .await;
            *sent.lock().unwrap() = Some(out.text);
        });
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
        assert!(gap < std::time::Duration::from_millis(100), "{gap:?}");
        assert!(sent.into_inner().unwrap().unwrap().contains("CONTENTS"));
    }

    #[hotl_test_macros::test]
    async fn an_image_the_disk_does_not_hand_over_in_time_is_noted_and_the_prompt_goes() {
        #[allow(clippy::disallowed_methods)]
        fn stuck(_: &str, _: u64) -> Result<(String, usize), String> {
            std::thread::sleep(std::time::Duration::from_secs(2));
            Ok(("late".into(), 4))
        }
        let att = attachment("[Image #1]", "/mnt/gone/shot.png");
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::outbound_with(
                payload("see [Image #1]", vec![att]),
                plain_expand,
                stuck,
                std::time::Duration::from_millis(200),
            ),
        )
        .await
        .expect("the prompt is not held by the image");
        assert!(out.images.is_empty());
        assert!(
            out.text.contains(
                "[Image #1] (image /mnt/gone/shot.png could not be attached: the disk did not answer in 0.2 s)"
            ),
            "{}",
            out.text
        );
    }

    #[test]
    fn a_permission_answer_is_not_held_behind_a_loading_prompt() {
        use hotl_tui::app::Cmd;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut outbox = super::Outbox::new(slow_first);
            assert_eq!(
                outbox.admit(Cmd::SendPrompt(payload("first @[a]", Vec::new()))),
                None
            );
            let answer = Cmd::ReplyPermission {
                req_id: 3,
                allow: true,
                secret_reads: false,
                message: None,
            };
            assert_eq!(outbox.admit(answer.clone()), Some(answer));
        });
    }

    #[hotl_test_macros::test]
    async fn outbound_encodes_a_readable_image_and_annotates_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("shot.png");
        std::fs::write(&img, b"fake png bytes").unwrap();
        let good = attachment("[Image #1]", &img.display().to_string());
        let gone = attachment("[Image #2]", "/definitely/not/here.png");
        let out = super::outbound_with(
            payload("see [Image #1] and [Image #2]", vec![good, gone]),
            plain_expand,
            super::load_image,
            crate::setup::FILE_REF_WAIT,
        )
        .await;
        // The readable one is encoded in place…
        assert_eq!(out.images.len(), 1);
        assert_eq!(
            out.images[0].data.as_deref(),
            Some(hotl_tools::b64::encode(b"fake png bytes").as_str())
        );
        // …and the missing one degrades to an inline note, never an error.
        assert!(out.text.contains("[Image #1]"), "{}", out.text);
        assert!(
            out.text
                .contains("[Image #2] (image /definitely/not/here.png could not be attached"),
            "{}",
            out.text
        );
    }

    #[test]
    fn load_image_refuses_an_over_budget_file_without_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("big.png");
        std::fs::write(&img, vec![0u8; 64]).unwrap();
        let err = super::load_image(&img.display().to_string(), 16).unwrap_err();
        assert!(err.contains("per-prompt image budget"), "{err}");
    }

    #[hotl_test_macros::test]
    async fn a_zero_byte_file_is_refused_before_it_reaches_the_wire() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("empty.png");
        std::fs::write(&img, b"").unwrap();
        let att = attachment("[Image #1]", &img.display().to_string());
        let out = super::outbound_with(
            payload("see [Image #1]", vec![att]),
            plain_expand,
            super::load_image,
            crate::setup::FILE_REF_WAIT,
        )
        .await;
        // The server's `decoded_len` rejects "" and takes the whole prompt with
        // it; refusing here degrades one attachment instead.
        assert!(out.images.is_empty());
        assert!(out.text.contains("[Image #1] (image"), "{}", out.text);
        assert!(out.text.contains("is empty"), "{}", out.text);
    }

    #[test]
    fn handshake_reads_the_mode_and_context_window() {
        // The 0076 stamp keys ride `initialize` too; the client reads only
        // what it renders and ignores the rest.
        let hello = json!({"defaultMode": "auto", "contextWindow": 1_000_000,
            "agentInfo": {"name": "hotl", "title": "hotl", "version": "0"},
            "agentCapabilities": {"_meta": {"hotl": {"dialect": "0.1"}}}});
        let opened = json!({"sessionId": "s", "modes": {"currentModeId": "dontask"},
            "_meta": {"hotl.dev/open": {"name": null, "plan": true}}});
        let (mode, plan, window, idle) = super::open_settings(&hello, &opened);
        assert!(plan, "plan rides the open extras");
        assert_eq!(idle, None);
        let (_, _, _, idle) = super::open_settings(&json!({"streamIdleSecs": 90}), &opened);
        assert_eq!(idle, Some(90), "open_extras_parses_stream_idle_secs");
        assert_eq!(
            mode, "dontask",
            "the session's mode beats the server default"
        );
        assert_eq!(window, 1_000_000);

        // An older server that reports neither must not brick the client.
        let (mode, _plan, window, idle) = super::open_settings(&json!({}), &json!({}));
        assert_eq!(idle, None, "an older server advertises no watchdog");
        assert_eq!(mode, "ask");
        assert_eq!(window, hotl_tui::app::DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn open_extras_parses_context_todos_effort_and_previous_model() {
        let (ctx, todos, effort, prev) = super::open_extras(&json!({
            "contextTokens": 24_000,
            "todos": [{"content": "wire the gate", "status": "pending"}],
            "effort": "max",
            "previousModel": "old-m",
        }));
        assert_eq!(ctx, Some(24_000));
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].content, "wire the gate");
        assert_eq!(effort, Some(Some("max".into())));
        assert_eq!(prev, Some("old-m".into()));

        // Null effort is "inherited-cleared", never collapsed into absent.
        let (_, _, effort, _) = super::open_extras(&json!({ "effort": null }));
        assert_eq!(effort, Some(None));

        // An older server (absent keys) and unparseable todos both degrade
        // to today's behavior; a wrongly-typed effort degrades to never-set.
        let (ctx, todos, effort, prev) =
            super::open_extras(&json!({"todos": "nonsense", "effort": 3}));
        assert_eq!(ctx, None);
        assert!(todos.is_empty());
        assert_eq!(effort, None);
        assert_eq!(prev, None);
    }

    /// A mouse event at `(col, row)`; column and row only matter for drags.
    fn mouse_at(kind: crossterm::event::MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn wheel_events_become_scroll_messages() {
        use crossterm::event::MouseEventKind;
        let ev = |kind| mouse_at(kind, 0, 0);
        assert_eq!(
            terminal_msg(ev(MouseEventKind::ScrollUp), true),
            Some(Msg::Scroll(hotl_tui::scroll::Intent::Up(WHEEL_ROWS)))
        );
        assert_eq!(
            terminal_msg(ev(MouseEventKind::ScrollDown), true),
            Some(Msg::Scroll(hotl_tui::scroll::Intent::Down(WHEEL_ROWS)))
        );
        // Button-less motion stays noise even with selection on — mode 1003
        // reports it constantly and it must not wake the update loop.
        assert_eq!(terminal_msg(ev(MouseEventKind::Moved), true), None);
        assert_eq!(terminal_msg(ev(MouseEventKind::Moved), false), None);
    }

    #[test]
    fn a_left_drag_becomes_selection_messages() {
        use crossterm::event::{MouseButton, MouseEventKind};
        assert_eq!(
            terminal_msg(
                mouse_at(MouseEventKind::Down(MouseButton::Left), 4, 2),
                true
            ),
            Some(Msg::SelectStart { col: 4, row: 2 })
        );
        assert_eq!(
            terminal_msg(
                mouse_at(MouseEventKind::Drag(MouseButton::Left), 9, 5),
                true
            ),
            Some(Msg::SelectExtend { col: 9, row: 5 })
        );
        assert_eq!(
            terminal_msg(mouse_at(MouseEventKind::Up(MouseButton::Left), 9, 5), true),
            Some(Msg::SelectEnd)
        );
    }

    #[test]
    fn a_left_drag_stays_dropped_when_copy_on_select_is_off() {
        use crossterm::event::{MouseButton, MouseEventKind};
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            assert_eq!(
                terminal_msg(mouse_at(kind, 4, 2), false),
                None,
                "{kind:?} must be dropped before any Msg exists"
            );
        }
    }

    #[test]
    fn other_mouse_buttons_are_never_selection() {
        use crossterm::event::{MouseButton, MouseEventKind};
        for button in [MouseButton::Right, MouseButton::Middle] {
            assert_eq!(
                terminal_msg(mouse_at(MouseEventKind::Down(button), 4, 2), true),
                None
            );
            assert_eq!(
                terminal_msg(mouse_at(MouseEventKind::Drag(button), 4, 2), true),
                None
            );
        }
    }

    #[test]
    fn hotl_mouse_env_overrides_the_config_key() {
        // Precedence is env > config.toml > default (config.rs module doc).
        assert!(!resolve_mouse(Some("0"), true), "env off beats config on");
        assert!(resolve_mouse(None, true));
        assert!(!resolve_mouse(None, false), "config off is honored");
        assert!(resolve_mouse(Some("1"), true));
    }

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// Synthetic newest-first session list; only the picked id matters.
    fn sessions(ids: &[&str]) -> Vec<hotl_store::SessionSummary> {
        ids.iter()
            .map(|id| {
                hotl_store::SessionSummary::bare(
                    *id,
                    std::path::PathBuf::from(format!("/nonexistent/{id}.jsonl")),
                    SystemTime::now(),
                )
            })
            .collect()
    }

    #[test]
    fn bare_args_open_a_new_unnamed_session() {
        let args = parse_tui_args(&v(&[])).unwrap();
        assert_eq!(args.spec, None);
        assert_eq!(args.name, None);
    }

    /// 0065 T4: `-w` takes an optional name, implies `-n`, and refuses the
    /// combinations that mean nothing.
    #[test]
    fn parse_tui_flags_accepts_worktree_with_and_without_a_name() {
        use super::WorktreeArg;
        let a = parse_tui_flags(&v(&["-w", "fix-auth"])).unwrap();
        assert_eq!(a.worktree, Some(WorktreeArg::Named("fix-auth".into())));
        assert_eq!(
            a.name.as_deref(),
            Some("fix-auth"),
            "-w name implies -n name"
        );
        let a = parse_tui_flags(&v(&["--worktree"])).unwrap();
        assert_eq!(a.worktree, Some(WorktreeArg::Derived));
        assert_eq!(a.name, None, "a derived worktree names nothing");
        let a = parse_tui_flags(&v(&["-w", "--plan"])).unwrap();
        assert_eq!(
            a.worktree,
            Some(WorktreeArg::Derived),
            "a flag is not a name"
        );
        let a = parse_tui_flags(&v(&["-w", "fix-auth", "-n", "other"])).unwrap();
        assert_eq!(a.name.as_deref(), Some("other"), "an explicit -n wins");
        assert_eq!(
            WorktreeArg::from_wire(WorktreeArg::Derived.wire()),
            WorktreeArg::Derived
        );
        assert_eq!(
            WorktreeArg::from_wire(WorktreeArg::Named("x".into()).wire()),
            WorktreeArg::Named("x".into())
        );
    }

    #[test]
    fn worktree_and_resume_reject_each_other_and_no_worktree_needs_a_resume() {
        use super::{check_worktree_flags, WorktreeArg};
        for args in [
            &["-r", "x", "-w", "y"][..],
            &["-r", "-w"],
            &["01J", "-w", "y"],
            &["--fork-from", "x", "--no-worktree"],
            &["--no-worktree"],
            &["-r", "x", "--no-worktree", "-w"],
        ] {
            let err = parse_tui_flags(&v(args)).unwrap_err();
            assert!(
                err.contains("worktree"),
                "{args:?} should be refused for its worktree flags: {err}"
            );
        }
        let a = parse_tui_flags(&v(&["-r", "x", "--no-worktree"])).unwrap();
        assert!(a.no_worktree);
        let a = parse_tui_flags(&v(&["--fork-from", "x", "-w", "y"])).unwrap();
        assert_eq!(
            a.worktree,
            Some(WorktreeArg::Named("y".into())),
            "a fork may open one"
        );
        assert_eq!(
            check_worktree_flags(true, true, false).unwrap_err(),
            check_worktree_flags(true, true, false).unwrap_err(),
        );
    }

    fn rows() -> Vec<(String, String)> {
        vec![
            ("01JA".into(), "  1) 01JA".into()),
            ("01JB".into(), "  2) 01JB".into()),
        ]
    }

    #[test]
    fn the_picker_asks_again_after_a_bad_entry() {
        let mut out = Vec::new();
        let got = super::choose_row(&rows(), &mut "9\nx\n2\n".as_bytes(), &mut out);
        assert_eq!(got, Ok("01JB".to_string()));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text.matches("type a number from 1 to 2, or press enter to cancel")
                .count(),
            2
        );
        let mut out = Vec::new();
        let got = super::choose_row(&rows(), &mut "a\nb\nc\n1\n".as_bytes(), &mut out);
        assert_eq!(got, Err(2));
        let mut out = Vec::new();
        let got = super::choose_row(&rows(), &mut "a\n".as_bytes(), &mut out);
        assert_eq!(got, Err(2));
    }

    #[test]
    fn an_empty_line_cancels_the_picker_with_exit_0() {
        let mut out = Vec::new();
        let got = super::choose_row(&rows(), &mut "x\n  \n".as_bytes(), &mut out);
        assert_eq!(got, Err(0));
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("hotl: no session picked"));
    }

    /// 0065 T9: the picker shows the branch after the label; a derived
    /// worktree's session has no label, so its row is `id  ⎇ hotl/id`.
    #[test]
    fn pick_session_shows_the_branch() {
        use super::picker_row;
        assert_eq!(
            picker_row(
                3,
                "01JC",
                Some("fix-auth".into()),
                Some("fix-auth".into()),
                "2h ago",
                ""
            ),
            "  3) 01JC  fix-auth  ⎇ fix-auth  2h ago"
        );
        assert_eq!(
            picker_row(
                1,
                "01JD",
                None,
                Some("hotl/01JD".into()),
                "1m ago",
                "  ↳ from 01JC"
            ),
            "  1) 01JD  ⎇ hotl/01JD  1m ago  ↳ from 01JC"
        );
        assert_eq!(
            picker_row(2, "01JE", Some("plain".into()), None, "3d ago", ""),
            "  2) 01JE  plain  3d ago"
        );
        assert_eq!(
            super::parse_worktree(
                &json!({"worktree": {"path": "/r/.git/hotl-worktrees/x", "branch": "x"}})
            ),
            Some(("/r/.git/hotl-worktrees/x".into(), "x".into()))
        );
        assert_eq!(super::parse_worktree(&json!({})), None);
        assert_eq!(super::parse_worktree(&json!({"worktree": null})), None);
    }

    #[test]
    fn tui_literal_gets_the_migration_hint() {
        // Pre-flip muscle memory: `hotl tui` must not read as an id prefix.
        assert_eq!(parse_tui_args(&v(&["tui"])).unwrap_err(), 2);
    }

    #[test]
    fn unknown_flags_are_rejected_before_session_lookup() {
        assert_eq!(parse_tui_args(&v(&["--json"])).unwrap_err(), 2);
        assert_eq!(parse_tui_args(&v(&["-x"])).unwrap_err(), 2);
    }

    #[test]
    fn name_flag_is_normalized_and_validated() {
        let args = parse_tui_args(&v(&["-n", "  fix-auth  "])).unwrap();
        assert_eq!(args.name.as_deref(), Some("fix-auth"));
        assert_eq!(parse_tui_args(&v(&["-n"])).unwrap_err(), 2);
        assert_eq!(parse_tui_args(&v(&["--name", "   "])).unwrap_err(), 2);
    }

    /// 0071 T4: the picker never claims a title is a name.
    #[test]
    fn a_name_outranks_a_title_in_the_picker_label() {
        let label = super::picker_label;
        assert_eq!(
            label(Some("fix-auth".into()), Some("Fix the auth flow".into())).as_deref(),
            Some("fix-auth")
        );
        assert_eq!(
            label(None, Some("Fix the auth flow".into())).as_deref(),
            Some("Fix the auth flow (auto)")
        );
        assert_eq!(label(None, None), None);
    }

    #[test]
    fn search_requires_resume_and_rejects_a_positional() {
        const SEARCH: &str =
            "--search only works with -r and no session named: hotl -r --search <text>";
        let err = parse_tui_flags(&v(&["--search", "x"])).unwrap_err();
        assert_eq!(err, SEARCH);
        let err = parse_tui_flags(&v(&["-r", "3", "--search", "x"])).unwrap_err();
        assert_eq!(err, SEARCH);
        let err = parse_tui_flags(&v(&["--fork-from", "a", "--search", "x"])).unwrap_err();
        assert_eq!(err, SEARCH);
        let a = parse_tui_flags(&v(&["-r", "--search", "pelican"])).unwrap();
        assert!(a.resume_bare);
        assert_eq!(a.search.as_deref(), Some("pelican"));
    }

    #[test]
    fn a_wrong_sandbox_value_names_the_one_value_and_what_it_does() {
        for args in [&["--sandbox", "off"][..], &["--sandbox"][..]] {
            assert_eq!(
                parse_tui_flags(&v(args)).unwrap_err(),
                "--sandbox takes one value, container-sandbox: run shell commands with no \
                 kernel sandbox because this machine is a disposable container (needs bypass \
                 mode)"
            );
        }
    }

    #[test]
    fn the_picker_filter_keeps_only_matching_sessions() {
        use hotl_store::{Masker, SessionLog};
        let dir = tempfile::tempdir().unwrap();
        let mut hit = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        hit.append(
            &hotl_types::EntryPayload::Item {
                item: hotl_types::Item::User {
                    text: "remember the word Pelican".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2,
        )
        .unwrap();
        let mut miss = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        miss.append(
            &hotl_types::EntryPayload::Item {
                item: hotl_types::Item::User {
                    text: "nothing here".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2,
        )
        .unwrap();
        let found = super::filter_sessions(
            crate::agent::session::lineage::sessions_newest_first(dir.path()),
            "pelican",
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.id, hit.session_id);
        assert!(found[0].1.contains("Pelican"), "{}", found[0].1);
        assert!(super::filter_sessions(
            crate::agent::session::lineage::sessions_newest_first(dir.path()),
            "heron"
        )
        .is_empty());
    }

    #[test]
    fn fork_from_and_keep_are_parsed_and_are_incompatible_with_resume() {
        let a = parse_tui_flags(&v(&[
            "--fork-from",
            "sunny-day",
            "--keep",
            "12",
            "-n",
            "plan-b",
        ]))
        .unwrap();
        assert_eq!(a.fork_from.as_deref(), Some("sunny-day"));
        assert_eq!(a.keep, Some(12));
        assert_eq!(a.name.as_deref(), Some("plan-b"));

        let a = parse_tui_flags(&v(&["--fork-from", "@last", "--keep-turns", "3"])).unwrap();
        assert_eq!(a.fork_from.as_deref(), Some("@last"));
        assert_eq!(a.keep_turns, Some(3));

        let err = parse_tui_flags(&v(&["-r", "x", "--fork-from", "y"])).unwrap_err();
        assert!(
            err.contains("either resume or fork"),
            "one lineage verb per invocation: {err}"
        );
        let err = parse_tui_flags(&v(&["--keep", "3"])).unwrap_err();
        assert!(err.contains("requires --fork-from"), "{err}");
        let err = parse_tui_flags(&v(&[
            "--fork-from",
            "x",
            "--keep",
            "3",
            "--keep-turns",
            "1",
        ]))
        .unwrap_err();
        assert!(err.contains("one of --keep or --keep-turns"), "{err}");
        let err = parse_tui_flags(&v(&["--fork-from", "x", "--keep", "half"])).unwrap_err();
        assert!(err.contains("whole number"), "{err}");
    }

    #[test]
    fn at_last_resolves_to_the_newest_session() {
        let s = sessions(&["01AAA", "01BBB"]);
        assert_eq!(resolve_session_arg("@last", &s), Ok("01AAA".to_string()));
        assert_eq!(resolve_session_arg("@last", &[]).unwrap_err(), 2);
    }

    #[test]
    fn list_number_beats_prefix() {
        // "2" would also be a valid id-prefix here; the picker number wins.
        let s = sessions(&["01AAA", "2ZZZZ", "01BBB"]);
        assert_eq!(resolve_session_arg("2", &s), Ok("2ZZZZ".to_string()));
    }

    #[test]
    fn out_of_range_number_falls_through_to_prefix() {
        let s = sessions(&["01AAA", "01BBB"]);
        assert_eq!(resolve_session_arg("01A", &s), Ok("01AAA".to_string()));
        assert_eq!(resolve_session_arg("9", &s).unwrap_err(), 2);
    }

    #[test]
    fn ambiguous_prefix_is_an_error() {
        let s = sessions(&["01AAA", "01ABB"]);
        assert_eq!(resolve_session_arg("01A", &s).unwrap_err(), 2);
    }

    #[test]
    fn unmatched_arg_reports_no_session() {
        let s = sessions(&["01AAA"]);
        assert_eq!(resolve_session_arg("zzz", &s).unwrap_err(), 2);
    }

    #[test]
    fn name_resolution_reads_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut named =
            hotl_store::SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 1)
                .unwrap();
        named
            .append(
                &hotl_types::EntryPayload::Rename {
                    name: "fix-auth".into(),
                },
                2,
            )
            .unwrap();
        let plain =
            hotl_store::SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 3)
                .unwrap();
        let named_id = named.session_id.clone();
        drop((named, plain));
        let mut s = crate::agent::session::lineage::sessions_newest_first(dir.path());
        s.sort_by_key(|x| x.id != named_id);
        assert_eq!(resolve_session_arg("fix-auth", &s), Ok(named_id.clone()));
    }

    #[test]
    fn resume_arguments_split_into_a_listing_or_a_pick() {
        use super::{parse_resume_arg, ResumeAsk};
        assert_eq!(parse_resume_arg(""), Ok(ResumeAsk::List(None)));
        assert_eq!(
            parse_resume_arg("--search  pelican brief"),
            Ok(ResumeAsk::List(Some("pelican brief".into())))
        );
        assert_eq!(
            parse_resume_arg("fix-auth"),
            Ok(ResumeAsk::Pick("fix-auth".into()))
        );
        assert_eq!(parse_resume_arg("3"), Ok(ResumeAsk::Pick("3".into())));
        for bad in ["--search", "--fork-from x", "-w"] {
            let err = parse_resume_arg(bad).unwrap_err();
            assert!(err.starts_with("usage: /resume"), "{bad}: {err}");
        }
    }

    /// The session being left is still writing its log, so newest-first can
    /// reorder between the listing and the pick: a number means the row the
    /// user was shown.
    #[test]
    fn a_resume_number_means_the_row_the_listing_showed() {
        use super::session_arg;
        let s = sessions(&["01AAA", "01BBB", "01CCC"]);
        let listed = vec!["01CCC".to_string(), "01AAA".to_string()];
        assert_eq!(session_arg("1", &listed, &s), Ok("01CCC".to_string()));
        assert_eq!(session_arg("2", &listed, &s), Ok("01AAA".to_string()));
        // Nothing listed yet: the same coordinate `-r 2` uses.
        assert_eq!(session_arg("2", &[], &s), Ok("01BBB".to_string()));
        // Past the listing it is a prefix or a name, as ever — and quiet.
        assert_eq!(session_arg("01B", &listed, &s), Ok("01BBB".to_string()));
        assert_eq!(
            session_arg("zzz", &listed, &s),
            Err("no session matches `zzz`".to_string())
        );
    }

    #[test]
    fn a_near_miss_of_a_command_suggests_it() {
        use super::positional_session;
        let s = sessions(&["01JAAA"]);
        assert_eq!(
            positional_session("docter", &s),
            Err(
                "unknown command `docter` — did you mean `hotl doctor`? (hotl --help lists commands)"
                    .to_string()
            )
        );
        assert_eq!(
            positional_session("attahc", &s),
            Err(
                "unknown command `attahc` — did you mean `hotl attach`? (hotl --help lists commands)"
                    .to_string()
            )
        );
        assert!(!positional_session("serv", &s)
            .unwrap_err()
            .contains("hotl serve"));
        assert!(!positional_session("__session", &s)
            .unwrap_err()
            .contains("did you mean"));
    }

    #[test]
    fn a_quoted_prompt_is_explained_not_looked_up() {
        use super::positional_session;
        let s = sessions(&["01JAAA"]);
        assert_eq!(
            positional_session("fix the login bug", &s),
            Err(
                "\"fix the login bug\" looks like a prompt, not a session id.\n  \
                 one-shot:    hotl -p \"fix the login bug\"\n  \
                 interactive: run hotl, then type it"
                    .to_string()
            )
        );
        let long = "x".repeat(50) + " " + &"y".repeat(50);
        let first: String = long.chars().take(60).collect();
        let err = positional_session(&long, &s).unwrap_err();
        assert!(err.starts_with(&format!("\"{first}\" looks like a prompt")));
        assert!(err.contains(&format!("hotl -p \"{first}\"\n")));
    }

    #[test]
    fn an_unknown_lowercase_word_is_an_unknown_command() {
        use super::positional_session;
        let s = sessions(&["01JAAA"]);
        assert_eq!(
            positional_session("login", &s),
            Err(
                "unknown command `login` (hotl --help lists commands; hotl sessions lists sessions)"
                    .to_string()
            )
        );
    }

    #[test]
    fn an_id_shaped_miss_says_no_session_id_starts_with_it() {
        use super::positional_session;
        let s = sessions(&["01JAAA"]);
        assert_eq!(
            positional_session("01ZZ", &s),
            Err("no session id starts with `01ZZ` (hotl sessions lists them)".to_string())
        );
        assert_eq!(
            positional_session("GC", &s),
            Err("no session id starts with `GC` (hotl sessions lists them)".to_string())
        );
    }

    #[test]
    fn an_ambiguous_prefix_lists_the_matches() {
        use super::positional_session;
        let ids: Vec<String> = (0..12).map(|i| format!("01JA{i:02}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut s = sessions(&refs);
        s[0].name = Some("auth-explore".into());
        s[1].title = Some("fix the build".into());
        let err = positional_session("01J", &s).unwrap_err();
        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines[0], "`01J` matches 12 sessions:");
        assert_eq!(lines[1], "  01JA00  auth-explore  0s ago");
        assert_eq!(lines[2], "  01JA01  fix the build (auto)  0s ago");
        assert_eq!(lines[3], "  01JA02  0s ago");
        assert_eq!(lines[10], "  01JA09  0s ago");
        assert_eq!(lines[11], "  … and 2 more");
        assert_eq!(lines[12], "type more of the id, or use the name");
        assert_eq!(lines.len(), 13);
        assert_eq!(
            crate::agent::session::lineage::resolve_session_ref("01J", &s).unwrap_err(),
            err,
            "the -r path lists them the same way"
        );
        let few = sessions(&["01JA00", "01JA01"]);
        assert_eq!(
            positional_session("01J", &few).unwrap_err(),
            "`01J` matches 2 sessions:\n  01JA00  0s ago\n  01JA01  0s ago\ntype more of the id, or use the name"
        );
    }

    #[test]
    fn a_real_id_prefix_still_resumes() {
        use super::positional_session;
        let s = sessions(&["01JAAA", "01JBBB"]);
        assert_eq!(positional_session("01JB", &s), Ok("01JBBB".to_string()));
        assert_eq!(positional_session("01JAAA", &s), Ok("01JAAA".to_string()));
    }

    #[test]
    fn picker_rows_number_the_sessions_and_keep_their_ids() {
        use super::picker_rows;
        let dir = tempfile::tempdir().unwrap();
        let mut named =
            hotl_store::SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 1)
                .unwrap();
        named
            .append(
                &hotl_types::EntryPayload::Rename {
                    name: "fix-auth".into(),
                },
                2,
            )
            .unwrap();
        let plain =
            hotl_store::SessionLog::create(dir.path(), "m", None, hotl_store::Masker::empty(), 3)
                .unwrap();
        let (named_id, plain_id) = (named.session_id.clone(), plain.session_id.clone());
        drop((named, plain));
        let mut s = crate::agent::session::lineage::sessions_newest_first(dir.path());
        s.sort_by_key(|x| x.id != named_id);
        let rows = picker_rows(s.clone(), None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, named_id);
        assert!(
            rows[0]
                .1
                .starts_with(&format!("  1) {}  fix-auth  ", named_id)),
            "{}",
            rows[0].1
        );
        assert!(rows[1].1.starts_with(&format!("  2) {}  ", plain_id)));
        assert_eq!(
            picker_rows(Vec::new(), None).unwrap_err(),
            "no sessions to resume"
        );
        assert_eq!(
            picker_rows(s, Some("pelican")).unwrap_err(),
            "no session mentions `pelican`"
        );
    }

    /// 0061 T9: the core has no clock, so the runtime stamps a finished turn
    /// on the way in. Off unix there is no `localtime_r`, and no clock beats
    /// a wrong one.
    #[test]
    fn the_runtime_stamps_prompt_results_with_a_local_clock() {
        let stamped = stamp_finished(Msg::PromptResult {
            outcome_kind: "done".into(),
            outcome_text: None,
            usage: json!({}),
            finished_at: None,
        });
        let Msg::PromptResult { finished_at, .. } = stamped else {
            panic!("stamping must not change the variant");
        };
        if cfg!(unix) {
            let at = finished_at.expect("unix has localtime_r");
            assert_eq!(at.len(), 5, "{at}");
            let (h, m) = at.split_once(':').expect("HH:MM");
            assert!(
                h.len() == 2 && h.chars().all(|c| c.is_ascii_digit()),
                "{at}"
            );
            assert!(
                m.len() == 2 && m.chars().all(|c| c.is_ascii_digit()),
                "{at}"
            );
            assert!(
                h.parse::<u32>().unwrap() < 24 && m.parse::<u32>().unwrap() < 60,
                "{at}"
            );
        } else {
            assert!(finished_at.is_none());
        }
    }

    /// 0061 T13: progress rides the animation tick like the other deltas —
    /// four frames a second must not each force a draw.
    #[test]
    fn tool_progress_defers_its_draw_to_the_tick() {
        assert!(defers_draw(&Msg::Update(Update::from(json!({
            "type": "tool_progress",
            "id": "t1",
            "name": "bash",
            "tail": "Compiling",
            "lines": 12,
            "bytes": 480
        })))));
    }

    /// 0061 T27: the server hanging up used to be `Ok(1)` — the screen came
    /// back and the shell got a bare exit code with no word about why.
    /// `tui_main` drops the terminal guard before printing, so the one line
    /// lands on a live terminal.
    #[test]
    fn the_hangup_message_names_the_server() {
        let e = std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the session server closed the connection",
        );
        assert_eq!(
            format!("hotl: {e}"),
            "hotl: the session server closed the connection"
        );
    }

    /// Every other message passes through untouched.
    #[test]
    fn stamping_leaves_other_messages_alone() {
        assert!(matches!(stamp_finished(Msg::Tick), Msg::Tick));
    }

    #[derive(Default)]
    struct FakeScreen {
        log: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        suspended: bool,
        draws_while_suspended: usize,
    }

    impl super::Screen for FakeScreen {
        fn suspend(&mut self) {
            self.suspended = true;
            self.log.lock().unwrap().push("suspend");
        }

        fn resume(&mut self) {
            self.suspended = false;
            self.log.lock().unwrap().push("resume");
        }

        fn draw(&mut self, _: &hotl_tui::app::State) -> std::io::Result<()> {
            if self.suspended {
                self.draws_while_suspended += 1;
            }
            self.log.lock().unwrap().push("draw");
            Ok(())
        }
    }

    fn scripted_turn(words: usize, prompt_id: u64) -> Vec<String> {
        let mut lines: Vec<String> = (0..words)
            .map(|i| {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "_hotl/session/update",
                    "params": {"sessionId": "s", "update": {"type": "text_delta", "text": format!("w{i} ")}},
                })
                .to_string()
            })
            .collect();
        lines.push(
            serde_json::json!({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": "end_turn"}})
                .to_string(),
        );
        lines
    }

    fn play(
        mut engine: tokio::io::DuplexStream,
        lines: Vec<String>,
        all_sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> tokio::task::JoinHandle<tokio::io::DuplexStream> {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            for line in lines {
                tokio::time::sleep(Duration::from_millis(20)).await;
                engine.write_all(line.as_bytes()).await.unwrap();
                engine.write_all(b"\n").await.unwrap();
            }
            all_sent.store(true, std::sync::atomic::Ordering::SeqCst);
            engine
        })
    }

    fn assistant_text(state: &hotl_tui::app::State) -> String {
        state
            .transcript
            .iter()
            .filter_map(|i| match i {
                hotl_tui::app::TranscriptItem::Assistant { text } => {
                    Some(text.as_str().to_string())
                }
                _ => None,
            })
            .collect()
    }

    fn to_msg(
        sent: &mut std::collections::HashMap<u64, hotl_tui::client::Sent>,
    ) -> impl FnMut(ServerMsg) -> Option<Msg> + '_ {
        move |m| translate(m, sent)
    }

    #[hotl_test_macros::test]
    #[allow(clippy::disallowed_methods)]
    async fn the_engine_keeps_streaming_while_the_editor_is_open() {
        let (engine, near) = tokio::io::duplex(64);
        let mut reader = FrameReader::new(near);
        let all_sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let words = 20;
        let player = play(engine, scripted_turn(words, 7), all_sent.clone());
        let sent_when_closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = sent_when_closed.clone();
        let sent = all_sent.clone();
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let mut prompt_ids = std::collections::HashMap::from([(7, hotl_tui::client::Sent::Prompt)]);
        let gate = std::sync::Arc::new(super::KeyGate::default());
        gate.leave();
        let (_cmds, closed) = tokio::time::timeout(
            Duration::from_secs(10),
            super::edit_outside(
                &mut FakeScreen::default(),
                &gate,
                &mut state,
                &mut reader,
                move || {
                    std::thread::sleep(Duration::from_secs(1));
                    seen.store(
                        sent.load(std::sync::atomic::Ordering::SeqCst),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    Ok(None)
                },
                to_msg(&mut prompt_ids),
            ),
        )
        .await
        .expect("the editor wait finished")
        .unwrap();
        assert!(!closed);
        assert!(
            sent_when_closed.load(std::sync::atomic::Ordering::SeqCst),
            "the turn's frames were still waiting when the editor closed"
        );
        let expected: String = (0..words).map(|i| format!("w{i} ")).collect();
        assert_eq!(assistant_text(&state), expected);
        assert_eq!(state.phase, Phase::Idle);
        assert!(prompt_ids.is_empty());
        drop(player);
    }

    #[hotl_test_macros::test]
    #[allow(clippy::disallowed_methods)]
    async fn the_key_reader_is_stopped_before_the_editor_starts() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let polls = std::sync::Arc::new(AtomicUsize::new(0));
        let in_poll = std::sync::Arc::new(AtomicBool::new(false));
        let gate = std::sync::Arc::new(super::KeyGate::default());
        let (p, busy) = (polls.clone(), in_poll.clone());
        let _keys = super::read_keys(
            gate.clone(),
            move |wait| {
                busy.store(true, Ordering::SeqCst);
                p.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(wait);
                busy.store(false, Ordering::SeqCst);
                Ok(false)
            },
            || Err(std::io::Error::other("no input in this test")),
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        let (_engine, near) = tokio::io::duplex(64);
        let mut reader = FrameReader::new(near);
        let reading_at_start = std::sync::Arc::new(AtomicBool::new(true));
        let polled_during = std::sync::Arc::new(AtomicBool::new(true));
        let (at_start, during) = (reading_at_start.clone(), polled_during.clone());
        let (p, busy) = (polls.clone(), in_poll.clone());
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let mut prompt_ids = std::collections::HashMap::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            super::edit_outside(
                &mut FakeScreen::default(),
                &gate,
                &mut state,
                &mut reader,
                move || {
                    at_start.store(busy.load(Ordering::SeqCst), Ordering::SeqCst);
                    let before = p.load(Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(400));
                    during.store(p.load(Ordering::SeqCst) != before, Ordering::SeqCst);
                    Ok(None)
                },
                to_msg(&mut prompt_ids),
            ),
        )
        .await
        .expect("the editor wait finished")
        .unwrap();
        assert!(
            !reading_at_start.load(Ordering::SeqCst),
            "the key reader was still waiting for a key when the editor started"
        );
        assert!(
            !polled_during.load(Ordering::SeqCst),
            "the key reader read the terminal while the editor had it"
        );
        let after = polls.load(Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while polls.load(Ordering::SeqCst) == after {
            assert!(
                std::time::Instant::now() < deadline,
                "the key reader did not start again"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[hotl_test_macros::test]
    #[allow(clippy::disallowed_methods)]
    async fn no_frame_is_drawn_while_the_editor_owns_the_screen() {
        let (engine, near) = tokio::io::duplex(64);
        let mut reader = FrameReader::new(near);
        let all_sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let player = play(engine, scripted_turn(10, 3), all_sent);
        let mut screen = FakeScreen::default();
        let log = screen.log.clone();
        let at_editor = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = at_editor.clone();
        let editor_log = log.clone();
        let mut state = hotl_tui::app::State::new(false, "m".into());
        let mut prompt_ids = std::collections::HashMap::from([(3, hotl_tui::client::Sent::Prompt)]);
        let gate = std::sync::Arc::new(super::KeyGate::default());
        gate.leave();
        tokio::time::timeout(
            Duration::from_secs(10),
            super::edit_outside(
                &mut screen,
                &gate,
                &mut state,
                &mut reader,
                move || {
                    std::thread::sleep(Duration::from_millis(500));
                    *seen.lock().unwrap() = editor_log.lock().unwrap().clone();
                    Ok(Some("edited".into()))
                },
                to_msg(&mut prompt_ids),
            ),
        )
        .await
        .expect("the editor wait finished")
        .unwrap();
        assert_eq!(*at_editor.lock().unwrap(), ["suspend"]);
        assert_eq!(*log.lock().unwrap(), ["suspend", "resume", "draw"]);
        assert_eq!(screen.draws_while_suspended, 0);
        assert!(!assistant_text(&state).is_empty());
        assert_eq!(state.editor.text(), "edited");
        drop(player);
    }
}
