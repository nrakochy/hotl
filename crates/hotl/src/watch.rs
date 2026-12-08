use std::collections::VecDeque;
use std::io::{self, Stdout, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::prelude::*;

use crate::term::TerminalGuard;
use watch_listener::Listener;
use watch_tmux::TmuxSurface;
use watch_tui::{decode_key, update, AppState, Cmd, Msg};
use watch_types::{AgentObservation, HotlConfig, Status};

// Spinner advances this often, but only while an agent is working.
const ANIM_INTERVAL: Duration = Duration::from_millis(125);

/// Entry point for `hotl watch` — the dashboard, exactly as it shipped pre-merge.
pub(crate) fn watch_main() -> io::Result<()> {
    if !watch_tmux::tmux_available() {
        eprintln!("hotl watch: tmux not found on PATH");
        std::process::exit(1);
    }
    let colors = crate::term::color_env();
    if let Some(why) = crate::term::full_screen_refusal(
        "the watch dashboard",
        colors.term.as_deref(),
        colors.is_windows,
    ) {
        eprintln!("hotl watch: {why}");
        std::process::exit(2);
    }
    let color = hotl_theme::color_choice(&colors);
    if let Some(w) = &color.warning {
        eprintln!("hotl watch: {w}");
    }
    let (cfg, config_warning) = HotlConfig::load_with_warning();
    let listener = Listener::new(vec![Box::new(TmuxSurface::new(&cfg.settings.agents))]);
    let agents = cfg.settings.agents.clone();
    let scanner = Scanner::spawn(move || Listener::new(vec![Box::new(TmuxSurface::new(&agents))]));

    // `catch_unwind` below covers panics; signals skip every destructor, so
    // they get their own restore.
    crate::term::restore_on_panic();
    crate::term::trap_signals();
    let mut guard = TerminalGuard::enter(false)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(
            &mut guard.terminal,
            &listener,
            scanner,
            &cfg,
            config_warning,
            color.depth,
        )
    }));
    drop(guard);
    if let Some(panicked) =
        crate::term::take_panic().filter(|p| p.action == crate::term::PanicAction::RecordOnly)
    {
        eprintln!("hotl watch: an internal task failed: {}", panicked.text);
    }
    match result {
        Ok(r) => r,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    listener: &Listener,
    scanner: Scanner,
    cfg: &HotlConfig,
    config_warning: Option<String>,
    depth: hotl_theme::ColorDepth,
) -> io::Result<()> {
    let tick = Duration::from_millis(cfg.settings.poll_interval_ms_clamped());
    // Resolved once — the render loop reuses the converted palette per frame.
    let palette = hotl_theme::Palette::from(&cfg.settings.theme.resolve().0);
    let mut state = AppState::new(cfg.settings.ping_on_blocked, cfg.settings.vim_mode);
    if let Some(warn) = config_warning {
        state.status = warn;
    }
    let mut dash = Dashboard::new(state, tick, scanner);
    let mut read_key = next_key;
    loop {
        dash.step(listener, &mut read_key)?;
        if dash.state.should_quit {
            break;
        }
        terminal.draw(|f| {
            watch_tui::view(&dash.state, &palette, f);
            hotl_theme::downgrade(f.buffer_mut(), depth);
        })?;
    }
    Ok(())
}

const SCAN_KEY_WAIT: Duration = Duration::from_millis(50);

struct Dashboard {
    state: AppState,
    tick: Duration,
    scanner: Scanner,
    pending: Option<char>,
    last_tick: Instant,
    last_anim: Instant,
}

impl Dashboard {
    fn new(state: AppState, tick: Duration, scanner: Scanner) -> Self {
        Dashboard {
            state,
            tick,
            scanner,
            pending: None,
            last_tick: Instant::now()
                .checked_sub(tick)
                .unwrap_or_else(Instant::now),
            last_anim: Instant::now(),
        }
    }

    fn step(
        &mut self,
        listener: &Listener,
        read_key: &mut impl FnMut(Duration) -> io::Result<Option<(KeyCode, KeyModifiers)>>,
    ) -> io::Result<()> {
        if let Some(scanned) = self.scanner.finished() {
            self.handle(scanned, listener);
        }

        // Advance the spinner only while something is working (redraw-only; no Msg).
        let working = any_working(&self.state.agents);
        if working && self.last_anim.elapsed() >= ANIM_INTERVAL {
            self.state.spinner_tick = self.state.spinner_tick.wrapping_add(1);
            self.last_anim = Instant::now();
        }

        let msg = if self.last_tick.elapsed() >= self.tick {
            self.last_tick = Instant::now();
            if self.scanner.running() {
                None
            } else {
                Some(Msg::Tick)
            }
        } else {
            let mut timeout = wait_for(
                self.tick,
                self.last_tick.elapsed(),
                working,
                self.last_anim.elapsed(),
            );
            if self.scanner.running() {
                timeout = timeout.min(SCAN_KEY_WAIT);
            }
            read_key(timeout)?
                .map(|(code, mods)| decode_key(code, mods, self.state.vim_mode, &mut self.pending))
        };

        if let Some(msg) = msg {
            self.handle(msg, listener);
        }
        Ok(())
    }

    fn handle(&mut self, msg: Msg, listener: &Listener) {
        // FIFO: commands run in the order update() produced them, and
        // follow-ups queue behind the current batch.
        let mut queue: VecDeque<Cmd> = update(&mut self.state, msg).into();
        while let Some(cmd) = queue.pop_front() {
            if let Some(followup) = execute(cmd, listener, &mut self.scanner) {
                queue.extend(update(&mut self.state, followup));
            }
        }
    }
}

struct Scanner {
    requests: mpsc::Sender<()>,
    results: mpsc::Receiver<Msg>,
    running: bool,
}

impl Scanner {
    fn spawn(make_listener: impl FnOnce() -> Listener + Send + 'static) -> Self {
        let (requests, request_rx) = mpsc::channel::<()>();
        let (result_tx, results) = mpsc::channel();
        std::thread::spawn(move || {
            let listener = make_listener();
            while request_rx.recv().is_ok() {
                if result_tx.send(scan(&listener)).is_err() {
                    break;
                }
            }
        });
        Scanner {
            requests,
            results,
            running: false,
        }
    }

    fn running(&self) -> bool {
        self.running
    }

    fn start(&mut self) -> Option<Msg> {
        if self.running {
            return None;
        }
        if self.requests.send(()).is_err() {
            return Some(Msg::Scanned(Err(SCANNER_STOPPED.into())));
        }
        self.running = true;
        None
    }

    fn finished(&mut self) -> Option<Msg> {
        if !self.running {
            return None;
        }
        match self.results.try_recv() {
            Ok(msg) => {
                self.running = false;
                Some(msg)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.running = false;
                Some(Msg::Scanned(Err(SCANNER_STOPPED.into())))
            }
        }
    }
}

const SCANNER_STOPPED: &str = "the scan thread stopped";

fn scan(listener: &Listener) -> Msg {
    Msg::Scanned(
        listener
            .snapshot()
            .map(|snap| (snap.observations, snap.warnings))
            .map_err(|e| e.to_string()),
    )
}

/// How long to block on a key: never past the next scan, and — while
/// something is working — never past the next animation frame either. Pure,
/// so the saturating arithmetic that keeps an overdue deadline from
/// underflowing is testable without a clock.
fn wait_for(tick: Duration, since_tick: Duration, working: bool, since_anim: Duration) -> Duration {
    let scan_left = tick.saturating_sub(since_tick);
    if working {
        scan_left.min(ANIM_INTERVAL.saturating_sub(since_anim))
    } else {
        scan_left
    }
}

fn next_key(timeout: Duration) -> io::Result<Option<(KeyCode, KeyModifiers)>> {
    if event::poll(timeout)? {
        if let Event::Key(key) = event::read()? {
            if key.kind == KeyEventKind::Press {
                return Ok(Some((key.code, key.modifiers)));
            }
        }
    }
    Ok(None)
}

fn any_working(agents: &[AgentObservation]) -> bool {
    agents.iter().any(|o| o.status == Status::Working)
}

fn execute(cmd: Cmd, listener: &Listener, scanner: &mut Scanner) -> Option<Msg> {
    match cmd {
        Cmd::Scan => scanner.start(),
        Cmd::Jump(obs) => {
            let id = match &obs.location.handle {
                watch_types::LocationHandle::Tmux { pane_id, .. } => pane_id.clone(),
            };
            Some(Msg::Jumped(
                listener.focus(&obs).map(|_| id).map_err(|e| e.to_string()),
            ))
        }
        Cmd::SelectPane(dir) => match watch_tmux::select_pane(dir) {
            Ok(None) => None,
            Ok(Some(msg)) => Some(Msg::PaneSelectFailed(msg)),
            Err(e) => Some(Msg::PaneSelectFailed(e.to_string())),
        },
        Cmd::Ping => {
            ping();
            None
        }
        Cmd::Quit => None,
    }
}

#[allow(clippy::disallowed_methods)]
fn ping() {
    let _ = io::stdout().write_all(b"\x07");
    let _ = io::stdout().flush();
    #[cfg(target_os = "macos")]
    {
        if let Ok(mut child) = std::process::Command::new("afplay")
            .arg("/System/Library/Sounds/Ping.aiff")
            .spawn()
        {
            // Reap on a detached thread so the child never lingers as a zombie
            // and the UI loop isn't blocked waiting for the sound to finish.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use watch_types::{Source, Surface, SurfaceError};

    struct SlowSurface {
        scans: Arc<AtomicUsize>,
    }

    impl Surface for SlowSurface {
        #[allow(clippy::disallowed_methods)]
        fn observe(&self) -> Result<Vec<AgentObservation>, SurfaceError> {
            self.scans.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(1));
            Ok(vec![])
        }
        fn focus(&self, _: &AgentObservation) -> Result<(), SurfaceError> {
            Ok(())
        }
        fn source(&self) -> Source {
            Source::Tmux
        }
    }

    fn slow_listener(scans: &Arc<AtomicUsize>) -> Listener {
        Listener::new(vec![Box::new(SlowSurface {
            scans: Arc::clone(scans),
        })])
    }

    fn dashboard(tick: Duration, scans: &Arc<AtomicUsize>) -> Dashboard {
        let worker_scans = Arc::clone(scans);
        Dashboard::new(
            AppState::new(false, false),
            tick,
            Scanner::spawn(move || slow_listener(&worker_scans)),
        )
    }

    #[allow(clippy::disallowed_methods)]
    fn no_key(timeout: Duration) -> io::Result<Option<(KeyCode, KeyModifiers)>> {
        std::thread::sleep(timeout);
        Ok(None)
    }

    #[test]
    fn a_key_is_handled_while_a_scan_is_running() {
        let scans = Arc::new(AtomicUsize::new(0));
        let focus = slow_listener(&scans);
        let mut dash = dashboard(Duration::from_secs(5), &scans);

        let started = Instant::now();
        dash.step(&focus, &mut no_key).unwrap();
        assert!(dash.scanner.running(), "the first tick starts a scan");
        assert!(started.elapsed() < Duration::from_millis(100));

        let mut waits = Vec::new();
        let mut ctrl_c = |timeout: Duration| {
            waits.push(timeout);
            Ok(Some((KeyCode::Char('c'), KeyModifiers::CONTROL)))
        };
        let pressed = Instant::now();
        dash.step(&focus, &mut ctrl_c).unwrap();
        assert!(dash.state.should_quit, "the key was handled");
        assert!(pressed.elapsed() < Duration::from_millis(100));
        assert!(waits.iter().all(|w| *w <= SCAN_KEY_WAIT), "{waits:?}");
    }

    #[test]
    fn a_tick_during_a_scan_starts_no_second_scan() {
        let scans = Arc::new(AtomicUsize::new(0));
        let focus = slow_listener(&scans);
        let mut dash = dashboard(Duration::from_millis(10), &scans);

        let started = Instant::now();
        for _ in 0..10 {
            dash.step(&focus, &mut no_key).unwrap();
        }
        assert!(started.elapsed() < Duration::from_millis(900));
        assert!(dash.scanner.running());
        assert_eq!(scans.load(Ordering::SeqCst), 1);

        let deadline = Instant::now() + Duration::from_secs(5);
        while dash.state.status != "0 agents" && Instant::now() < deadline {
            dash.step(&focus, &mut no_key).unwrap();
        }
        assert_eq!(dash.state.status, "0 agents", "the scan result came back");
    }

    #[test]
    fn the_poll_timeout_never_outruns_the_animation() {
        let tick = Duration::from_millis(1000);
        // Idle: wait out the whole scan interval.
        assert_eq!(wait_for(tick, Duration::ZERO, false, Duration::ZERO), tick);
        // Working: never sleep past the next animation frame.
        assert_eq!(
            wait_for(tick, Duration::ZERO, true, Duration::ZERO),
            ANIM_INTERVAL
        );
        // Overdue on both: zero, not an underflow.
        assert_eq!(
            wait_for(tick, tick * 2, true, ANIM_INTERVAL * 2),
            Duration::ZERO
        );
    }
}
