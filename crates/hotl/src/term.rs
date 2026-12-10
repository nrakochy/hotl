//! Terminal restore that survives what `Drop` does not.
//!
//! Both TUIs (`hotl` and `hotl watch`) take the screen with raw mode inside
//! the alternate buffer and hand it back in a guard's `Drop`. A process killed
//! by a signal never runs `Drop`, so the shell inherits a terminal still in raw
//! mode, still on the alternate screen — no echo, no prompt, no cursor, and a
//! second Ctrl-C needed before the terminal is usable again.
//!
//! Ctrl-C normally reaches the TUI as a key, because raw mode holds `ISIG`
//! off. The wedge shows up whenever something puts sane modes back while the
//! TUI still owns the screen — a child sharing the controlling terminal, the
//! `$EDITOR` suspension, the startup window before `enter()` — because the
//! next Ctrl-C is then a real SIGINT. SIGTERM and SIGHUP (closing the window)
//! wedge it the same way with no Ctrl-C at all.
//!
//! So the restore lives here rather than only in the guard: armed when a guard
//! takes the screen, run by whichever teardown arrives first — `Drop`, the
//! panic hook, or the signal handler. Guards keep using crossterm on the
//! normal paths so its internal mode state stays honest; the handler path
//! touches only async-signal-safe calls (`tcsetattr`, `write`, `_exit`)
//! against a `termios` captured before raw mode, so it never waits on
//! crossterm's mutex.

use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, OnceLock, PoisonError};
use std::thread::ThreadId;

use hotl_platform::ConsoleControl;

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen, SetTitle,
};
use ratatui::prelude::{CrosstermBackend, Terminal};

/// Disable mouse reporting (button, any-motion, SGR encoding) and bracketed
/// paste, leave the alternate screen, then show the cursor — in that order, so
/// nothing we turned on outlives the process. A shell that inherits mouse
/// reporting emits escape sequences on every mouse move, which is strictly
/// worse than the raw-mode wedge this module exists to prevent.
/// INVARIANT: undoes every mode `TerminalGuard::enter` sets. Enforced by
/// `restore_bytes_disable_mouse_and_bracketed_paste`.
const RESTORE: &[u8] =
    b"\x1b[<u\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1049l\x1b[?25h\x1b[23;0t";

const POP_KEYBOARD_FLAGS: &[u8] = b"\x1b[<u";

const PUSH_TITLE: &[u8] = b"\x1b[22;0t";

const POP_TITLE: &[u8] = b"\x1b[23;0t";

fn push_keyboard_flags(out: &mut impl io::Write) {
    let _ = execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
}

fn pop_keyboard_flags_bytes(pushed: bool) -> &'static [u8] {
    if pushed {
        POP_KEYBOARD_FLAGS
    } else {
        b""
    }
}

fn write_bytes(out: &mut impl io::Write, bytes: &[u8]) {
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

pub(crate) fn full_screen_refusal(
    what: &str,
    term: Option<&str>,
    is_windows: bool,
) -> Option<String> {
    let term = term.map(str::trim).unwrap_or("");
    let why = if term.eq_ignore_ascii_case("dumb") {
        "TERM is dumb"
    } else if term.is_empty() && !is_windows {
        "TERM is not set"
    } else {
        return None;
    };
    Some(format!(
        "{what} needs a terminal that can draw a full screen, and {why} — use `hotl -p \"prompt\"` for scripted runs"
    ))
}

pub(crate) fn color_env() -> hotl_theme::ColorEnv {
    let var = |name: &str| std::env::var(name).ok();
    hotl_theme::ColorEnv {
        hotl_color: var("HOTL_COLOR"),
        no_color: var("NO_COLOR"),
        colorterm: var("COLORTERM"),
        term: var("TERM"),
        term_program: var("TERM_PROGRAM"),
        is_windows: cfg!(windows),
    }
}

/// Owns raw mode, the alternate screen, and — when asked — mouse reporting and
/// bracketed paste, restoring all of it on drop. An early error during setup,
/// a normal exit, or a panic inside a run loop all leave the shell usable.
///
/// One guard for both TUIs (`hotl` and `hotl watch`). They had separate,
/// already-drifted copies (§7); this lives here because [`RESTORE`] — the
/// async-signal-safe byte string the signal handler writes — must disable
/// exactly the set `enter` enables.
pub(crate) struct TerminalGuard {
    pub(crate) terminal: Terminal<CrosstermBackend<Stdout>>,
    /// Mouse capture is on. Recorded so `suspend`/`resume`/`Drop` stay
    /// symmetric with whatever `enter` decided.
    mouse: bool,
    keyboard_flags: bool,
    title: Option<String>,
}

impl TerminalGuard {
    /// Take the screen. `mouse` requests wheel and drag reporting — it costs
    /// the terminal's own drag-select, which the console gives back as
    /// `[behavior] copy_on_select`. Gated on `[behavior] mouse` / `HOTL_MOUSE`
    /// there; the watch dashboard (nothing to scroll) passes `false`.
    pub(crate) fn enter(mouse: bool) -> io::Result<Self> {
        capture();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        // If entering the alt screen fails, undo raw mode before propagating.
        if let Err(e) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        write_bytes(&mut stdout, PUSH_TITLE);
        let keyboard_flags = supports_keyboard_enhancement().unwrap_or(false);
        if keyboard_flags {
            push_keyboard_flags(&mut stdout);
        }
        if mouse {
            let _ = execute!(stdout, EnableMouseCapture);
        }
        let _ = execute!(stdout, EnableBracketedPaste);
        match Terminal::new(CrosstermBackend::new(stdout)) {
            Ok(terminal) => {
                arm();
                Ok(TerminalGuard {
                    terminal,
                    mouse,
                    keyboard_flags,
                    title: None,
                })
            }
            Err(e) => {
                let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture);
                write_bytes(&mut io::stdout(), pop_keyboard_flags_bytes(keyboard_flags));
                let _ = execute!(io::stdout(), LeaveAlternateScreen);
                write_bytes(&mut io::stdout(), POP_TITLE);
                let _ = disable_raw_mode();
                Err(e)
            }
        }
    }

    pub(crate) fn keyboard_flags(&self) -> bool {
        self.keyboard_flags
    }

    /// Turn mouse reporting on or off while the screen is held (`/reload`
    /// picking up a changed `[behavior] mouse`). The field moves with it, so
    /// `suspend`/`resume`/`Drop` stay symmetric with the *current* setting
    /// rather than whatever `enter` was told at startup.
    pub(crate) fn set_mouse(&mut self, on: bool) {
        if on == self.mouse {
            return;
        }
        self.mouse = on;
        let _ = if on {
            execute!(self.terminal.backend_mut(), EnableMouseCapture)
        } else {
            execute!(self.terminal.backend_mut(), DisableMouseCapture)
        };
    }

    /// Hand the real screen to `$EDITOR` — every mode we set goes with it.
    pub(crate) fn suspend(&mut self) {
        self.release();
        disarm();
    }

    /// …and take it back.
    pub(crate) fn resume(&mut self) {
        let _ = enable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), EnterAlternateScreen);
        write_bytes(self.terminal.backend_mut(), PUSH_TITLE);
        if self.keyboard_flags {
            push_keyboard_flags(self.terminal.backend_mut());
        }
        if self.mouse {
            let _ = execute!(self.terminal.backend_mut(), EnableMouseCapture);
        }
        let _ = execute!(self.terminal.backend_mut(), EnableBracketedPaste);
        if let Some(title) = &self.title {
            let _ = execute!(self.terminal.backend_mut(), SetTitle(title));
        }
        let _ = self.terminal.clear();
        arm();
    }

    pub(crate) fn retake(&mut self) {
        let _ = disable_raw_mode();
        self.resume();
    }

    pub(crate) fn set_title(&mut self, title: String) {
        let _ = execute!(self.terminal.backend_mut(), SetTitle(&title));
        self.title = Some(title);
    }

    /// Undo every mode `enter` set, in `RESTORE`'s order. Best-effort:
    /// nothing is actionable if these fail on the way out.
    fn release(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), DisableBracketedPaste);
        if self.mouse {
            let _ = execute!(self.terminal.backend_mut(), DisableMouseCapture);
        }
        write_bytes(
            self.terminal.backend_mut(),
            pop_keyboard_flags_bytes(self.keyboard_flags),
        );
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        write_bytes(self.terminal.backend_mut(), POP_TITLE);
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if ARMED.load(Ordering::SeqCst) {
            self.release();
            let _ = self.terminal.show_cursor();
            disarm();
        } else {
            let _ = disable_raw_mode();
        }
    }
}

/// Set while a guard owns the screen. The teardown that clears it does the
/// restore; every other one is a no-op.
static ARMED: AtomicBool = AtomicBool::new(false);

/// The terminal's modes from before raw mode.
///
/// A `OnceLock` rather than the leaked `AtomicPtr` this used to be: the modes
/// are now an opaque `Copy` type owned by the caller, so there is nothing to
/// leak and the handler can still read them without allocating or locking.
static ORIGINAL: OnceLock<<hotl_platform::ActiveConsoleControl as ConsoleControl>::Saved> =
    OnceLock::new();

/// Remember the cooked modes. Call before the first `enable_raw_mode`; later
/// calls are ignored so an `$EDITOR` round-trip can't save raw modes as the
/// thing to restore to.
pub(crate) fn capture() {
    if ORIGINAL.get().is_some() {
        return;
    }
    if let Ok(modes) = hotl_platform::CONSOLE.capture() {
        let _ = ORIGINAL.set(modes);
    }
}

/// The guard now owns the screen — signals and panics must clean up after it.
pub(crate) fn arm() {
    *CONSOLE_THREAD
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(std::thread::current().id());
    ARMED.store(true, Ordering::SeqCst);
}

static CONSOLE_THREAD: Mutex<Option<ThreadId>> = Mutex::new(None);

fn on_console_thread() -> bool {
    *CONSOLE_THREAD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        == Some(std::thread::current().id())
}

/// The guard has restored the screen itself (normal `Drop`, or the suspend
/// that hands the terminal to `$EDITOR`).
pub(crate) fn disarm() {
    ARMED.store(false, Ordering::SeqCst);
}

/// Put the terminal back if nobody else has. `false` means it was already
/// restored, which is the common case on the normal exit path.
pub(crate) fn restore() -> bool {
    if !ARMED.swap(false, Ordering::SeqCst) {
        return false;
    }
    reset();
    true
}

/// The whole restore, in calls the handler is allowed to make.
///
/// On Unix that means async-signal-safe and nothing else — no allocation, no
/// locks, which is why this reaches for `ConsoleControl` rather than crossterm.
/// Windows runs the handler on its own thread and would tolerate more, but one
/// body for both is what keeps the two from drifting.
fn reset() {
    if let Some(original) = ORIGINAL.get() {
        let _ = hotl_platform::CONSOLE.restore(original);
    }
    hotl_platform::CONSOLE.write_raw(RESTORE);
}

/// Catch the interrupt-class events that would otherwise skip every
/// destructor. Unix handlers are reset across `exec`, so spawned tools still
/// get the default disposition.
pub(crate) fn trap_signals() {
    let _ = hotl_platform::CONSOLE.trap(|| {
        if ARMED.swap(false, Ordering::SeqCst) {
            reset();
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanicAction {
    RestoreAndPrint,
    RecordOnly,
    PrintOnly,
}

pub(crate) fn panic_action(armed: bool, on_console_thread: bool) -> PanicAction {
    match (armed, on_console_thread) {
        (true, true) => PanicAction::RestoreAndPrint,
        (true, false) => PanicAction::RecordOnly,
        (false, _) => PanicAction::PrintOnly,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Panicked {
    pub(crate) text: String,
    pub(crate) action: PanicAction,
}

static PANIC_TEXT: Mutex<Option<Panicked>> = Mutex::new(None);

static PANIC_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

static PANIC_HOOK: Once = Once::new();

/// Restore before the panic message prints, so it lands on a live screen
/// instead of the alternate buffer that is about to be thrown away.
pub(crate) fn restore_on_panic() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            match panic_action(ARMED.load(Ordering::SeqCst), on_console_thread()) {
                PanicAction::RestoreAndPrint => {
                    if restore() {
                        record_panic(Panicked {
                            text: panic_text(info.payload()).to_string(),
                            action: PanicAction::RestoreAndPrint,
                        });
                    }
                    previous(info);
                }
                PanicAction::RecordOnly => {
                    let text = with_place(panic_text(info.payload()), info.location());
                    hotl_types::debug_log::note("panic", || text.clone());
                    record_panic(Panicked {
                        text,
                        action: PanicAction::RecordOnly,
                    });
                }
                PanicAction::PrintOnly => previous(info),
            }
        }));
    });
}

fn with_place(text: &str, place: Option<&std::panic::Location<'_>>) -> String {
    match place {
        Some(place) => format!("{text} (at {}:{})", place.file(), place.line()),
        None => text.to_string(),
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a task panicked")
}

fn record_panic(panicked: Panicked) {
    let mut slot = PANIC_TEXT.lock().unwrap_or_else(PoisonError::into_inner);
    match slot.as_mut() {
        None => *slot = Some(panicked),
        Some(first) if panicked.action == PanicAction::RestoreAndPrint => {
            first.action = PanicAction::RestoreAndPrint;
        }
        Some(_) => {}
    }
    drop(slot);
    PANIC_WAKE.notify_one();
}

pub(crate) fn take_panic() -> Option<Panicked> {
    PANIC_TEXT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

pub(crate) fn unshown_panic() -> Option<String> {
    take_panic()
        .filter(|p| p.action == PanicAction::RecordOnly)
        .map(|p| p.text)
}

pub(crate) async fn panicked() {
    PANIC_WAKE.notified().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn term_dumb_is_refused_with_the_p_pointer() {
        for term in [Some("dumb"), Some(" DUMB "), None, Some("")] {
            let why = full_screen_refusal("the console TUI", term, false)
                .unwrap_or_else(|| panic!("{term:?} refused"));
            assert!(why.contains("hotl -p \"prompt\""), "{why}");
            assert!(why.starts_with("the console TUI needs"), "{why}");
        }
        assert!(full_screen_refusal("the console TUI", None, true).is_none());
        assert!(full_screen_refusal("the console TUI", Some("dumb"), true).is_some());
        for term in ["xterm-256color", "tmux-256color", "screen", "linux"] {
            assert!(full_screen_refusal("the console TUI", Some(term), false).is_none());
        }
    }

    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// These share process-global state, so they run as one test.
    #[test]
    fn only_the_first_teardown_restores() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        disarm();
        assert!(!restore(), "a disarmed terminal needs no restoring");

        arm();
        assert!(restore(), "the first teardown after arming does the work");
        assert!(!restore(), "the second finds nothing left to do");

        arm();
        disarm();
        assert!(
            !restore(),
            "a guard that restored itself leaves nothing behind"
        );
    }

    #[test]
    fn a_panic_in_a_spawned_task_leaves_the_loop_drawing_on_a_restored_terminal() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        restore_on_panic();
        arm();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let _ = take_panic();
        let carried_on = rt.block_on(async {
            let task = tokio::spawn(async { panic!("the reader lost its pipe") });
            let joined = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .expect("the task ends");
            assert!(joined.unwrap_err().is_panic());
            tokio::time::timeout(std::time::Duration::from_secs(5), panicked())
                .await
                .expect("the loop is woken");
            true
        });
        assert!(carried_on, "the caller is still running");
        assert!(
            !ARMED.load(Ordering::SeqCst),
            "the hook gave the screen back under the running caller"
        );
        assert_eq!(
            take_panic(),
            Some(Panicked {
                text: "the reader lost its pipe".into(),
                action: PanicAction::RestoreAndPrint,
            })
        );
    }

    #[test]
    fn the_hook_records_the_panic_text_once() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        restore_on_panic();
        restore_on_panic();
        let _ = take_panic();
        arm();
        let first = std::thread::spawn(|| panic!("first")).join();
        let second = std::thread::spawn(|| panic!("second")).join();
        assert!(first.is_err() && second.is_err());
        let taken = take_panic().expect("the first is recorded");
        assert!(taken.text.starts_with("first (at "), "{}", taken.text);
        assert_eq!(take_panic(), None, "taken once");

        disarm();
        let _ = std::thread::spawn(|| panic!("while the editor has the screen")).join();
        assert_eq!(take_panic(), None, "nothing to take back");
    }

    #[test]
    fn panic_action_restores_only_on_the_console_thread() {
        assert_eq!(panic_action(true, true), PanicAction::RestoreAndPrint);
        assert_eq!(panic_action(true, false), PanicAction::RecordOnly);
        assert_eq!(panic_action(false, true), PanicAction::PrintOnly);
        assert_eq!(panic_action(false, false), PanicAction::PrintOnly);
    }

    #[test]
    fn a_panic_off_the_console_thread_leaves_the_screen_armed_and_is_recorded_with_its_place() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(hotl_types::debug_log::capture());
        restore_on_panic();
        let _ = take_panic();
        arm();
        let line = line!() + 1;
        let worker = std::thread::spawn(|| panic!("a worker lost its pipe")).join();
        assert!(worker.is_err());
        assert!(
            ARMED.load(Ordering::SeqCst),
            "a worker's panic leaves the screen to the console"
        );
        let taken = take_panic().expect("the worker's panic is recorded");
        assert_eq!(taken.action, PanicAction::RecordOnly);
        assert_eq!(
            taken.text,
            format!("a worker lost its pipe (at {}:{line})", file!())
        );
        let notes = hotl_types::debug_log::captured(hotl_types::debug_log::Kind::Note, "panic");
        assert!(
            notes.iter().any(|n| n["detail"] == taken.text.as_str()),
            "{notes:?}"
        );

        let main = std::panic::catch_unwind(|| panic!("the console itself"));
        assert!(main.is_err());
        assert!(
            !ARMED.load(Ordering::SeqCst),
            "a panic on the console's own thread still gives the screen back"
        );
        assert_eq!(
            take_panic().map(|p| p.action),
            Some(PanicAction::RestoreAndPrint)
        );
        disarm();
    }

    #[test]
    fn a_worker_panic_nobody_showed_is_handed_over_once_for_printing() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        restore_on_panic();
        let _ = take_panic();
        arm();
        let line = line!() + 1;
        let worker = std::thread::spawn(|| panic!("the key reader died")).join();
        assert!(worker.is_err());
        disarm();
        assert_eq!(
            unshown_panic(),
            Some(format!("the key reader died (at {}:{line})", file!()))
        );
        assert_eq!(unshown_panic(), None, "handed over once");

        arm();
        let main = std::panic::catch_unwind(|| panic!("printed by the default hook"));
        assert!(main.is_err());
        disarm();
        assert_eq!(unshown_panic(), None, "already printed");
    }

    /// The signal-path restore must undo everything a guard turns on, not just
    /// the alternate screen — a killed TUI that leaves mouse reporting or
    /// bracketed paste enabled poisons the user's shell worse than raw mode
    /// does.
    #[test]
    fn restore_bytes_disable_mouse_and_bracketed_paste() {
        let s = std::str::from_utf8(RESTORE).unwrap();
        assert!(s.contains("\x1b[?1049l"), "leave alternate screen");
        assert!(s.contains("\x1b[?25h"), "show cursor");
        assert!(s.contains("\x1b[?1006l"), "disable SGR mouse encoding");
        assert!(
            s.contains("\x1b[?1003l"),
            "disable any-motion mouse tracking"
        );
        assert!(
            s.contains("\x1b[?1000l"),
            "disable button-event mouse tracking"
        );
        assert!(s.contains("\x1b[?2004l"), "disable bracketed paste");
        assert_eq!(PUSH_TITLE, b"\x1b[22;0t");
        assert_eq!(POP_TITLE, b"\x1b[23;0t");
        assert!(
            RESTORE.windows(POP_TITLE.len()).any(|w| w == POP_TITLE),
            "put back the title the shell had"
        );
        let leave = s.find("\x1b[?1049l").unwrap();
        let pop = s.find("\x1b[23;0t").unwrap();
        assert!(
            pop > leave,
            "the title comes back after the main screen does"
        );
    }

    #[test]
    fn the_keyboard_flags_are_popped_only_when_they_were_pushed() {
        assert_eq!(pop_keyboard_flags_bytes(true), POP_KEYBOARD_FLAGS);
        assert!(pop_keyboard_flags_bytes(false).is_empty());
    }

    #[test]
    fn restore_bytes_pop_the_keyboard_flags() {
        let s = std::str::from_utf8(RESTORE).unwrap();
        assert_eq!(POP_KEYBOARD_FLAGS, b"\x1b[<u");
        assert!(
            RESTORE
                .windows(POP_KEYBOARD_FLAGS.len())
                .any(|w| w == POP_KEYBOARD_FLAGS),
            "pop the keyboard flags"
        );
        let pop_keys = s.find("\x1b[<u").unwrap();
        assert!(
            pop_keys < s.find("\x1b[?1049l").unwrap(),
            "the flags are popped on the screen they were pushed on"
        );
    }

    /// §7: two near-identical guards, already drifted — `tui.rs`'s grew
    /// `suspend`/`resume` and mouse + bracketed paste, `watch.rs`'s did not,
    /// so `hotl watch` would not have restored modes a future feature turns
    /// on. One guard, in the module that already owns the signal-path restore
    /// those modes must match.
    #[test]
    fn one_guard_serves_both_tuis() {
        let src = concat!(include_str!("tui.rs"), include_str!("watch.rs"));
        assert!(
            !src.contains(concat!("struct Terminal", "Guard")),
            "the guard lives in term.rs"
        );
    }

    #[test]
    fn signals_report_the_shell_convention() {
        // 130 = 128 + SIGINT. Asserted on every platform: it is a POSIX *shell*
        // convention with no Windows meaning, kept there anyway because scripts
        // and CI check for it, and a test is what stops that from looking like
        // an accident later.
        assert_eq!(hotl_platform::CONSOLE.interrupt_exit_code(), 130);
        #[cfg(unix)]
        {
            assert_eq!(128 + libc::SIGTERM, 143);
            assert_eq!(128 + libc::SIGHUP, 129);
        }
    }

    /// The regression: a trapped signal must leave through the handler (an
    /// ordinary exit) instead of killing the process with every destructor,
    /// terminal restore included, unrun. Forked so the assertion survives it.
    ///
    /// Unix-only because `fork` is. The Windows twin — re-exec `current_exe()`
    /// with a marker env var under `CREATE_NEW_PROCESS_GROUP`, then
    /// `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT)` at it — is owed and is
    /// tracked in plan 0027; it needs a console, which no CI-safe fake
    /// provides, so it has to be written against a real one rather than
    /// guessed at here.
    #[test]
    #[cfg(unix)]
    fn a_trapped_signal_exits_instead_of_killing_us() {
        const TRAPPED: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
        let exit_code = |signal: libc::c_int| 128 + signal;
        for signal in TRAPPED {
            let child = unsafe { libc::fork() };
            assert!(child >= 0, "fork failed");
            if child == 0 {
                trap_signals();
                arm();
                unsafe { libc::raise(signal) };
                // Only reached if the handler never ran.
                unsafe { libc::_exit(1) };
            }
            let mut status = 0;
            assert!(unsafe { libc::waitpid(child, &mut status, 0) } > 0);
            assert!(
                libc::WIFEXITED(status),
                "signal {signal} killed the process instead of being handled"
            );
            assert_eq!(libc::WEXITSTATUS(status), exit_code(signal));
        }
    }
}
