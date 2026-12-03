use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hotl_theme::Palette;
use hotl_tools::user_shell::ShellEnd;
use hotl_tui::app::{update, Msg, State};
use hotl_tui::view::{view, TranscriptCache};
use hotl_tui::wrap;
use ratatui::backend::TestBackend;
use ratatui::text::Line;
use ratatui::Terminal;
use serde_json::{json, Value};

const WARM_FRAMES: usize = 200;
const SIZES: [(u16, u16); 2] = [(80, 24), (200, 60)];

fn main() {
    println!("case, items, width×height, cold draw ms, warm frame µs (median of 200), resident MB");
    for items in [100, 1_000, 10_000] {
        let mut state = session(items);
        for (w, h) in SIZES {
            let (cold, warm) = cold_and_warm(&mut state, w, h);
            row("transcript", state.transcript.len(), w, h, cold, Some(warm));
        }
    }
    streaming();
    for kb in [20, 200] {
        one_wrap(kb);
    }
    composer();
    agent_stream();
    for burst in [1, 257] {
        key_events(5_000, burst);
    }
}

fn row(case: &str, items: usize, w: u16, h: u16, cold: Duration, warm: Option<Duration>) {
    let warm = warm.map_or("-".to_string(), |d| format!("{:.1}", micros(d)));
    println!(
        "{case}, {items}, {w}×{h}, {:.2}, {warm}, {}",
        millis(cold),
        resident_mb()
    );
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

fn micros(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000_000.0
}

#[allow(clippy::disallowed_methods)]
fn resident_mb() -> String {
    let pid = std::process::id().to_string();
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map_or("?".to_string(), |kb| format!("{:.1}", kb / 1024.0))
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn terminal(w: u16, h: u16) -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(w, h)).expect("test backend")
}

fn draw(
    term: &mut Terminal<TestBackend>,
    state: &mut State,
    cache: &mut TranscriptCache,
) -> Duration {
    let palette = Palette::default();
    let start = Instant::now();
    term.draw(|f| view(state, &palette, cache, f))
        .expect("draw");
    let took = start.elapsed();
    state.changed_from = usize::MAX;
    took
}

fn cold_and_warm(state: &mut State, w: u16, h: u16) -> (Duration, Duration) {
    let mut term = terminal(w, h);
    let mut cache = TranscriptCache::default();
    let cold = draw(&mut term, state, &mut cache);
    let warm = (0..WARM_FRAMES)
        .map(|_| draw(&mut term, state, &mut cache))
        .collect();
    (cold, median(warm))
}

fn frame(state: &mut State, v: Value) {
    update(state, Msg::Update(v));
}

fn key(state: &mut State, code: KeyCode) {
    update(state, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn prompt(state: &mut State, text: &str) {
    update(state, Msg::Paste(text.to_string()));
    key(state, KeyCode::Enter);
}

fn end_turn(state: &mut State) {
    update(
        state,
        Msg::PromptResult {
            outcome_kind: "done".into(),
            outcome_text: None,
            usage: json!({}),
            finished_at: None,
        },
    );
}

fn answer(lines: usize, turn: usize) -> String {
    (0..lines)
        .map(|l| format!("Turn {turn} line {l}: the answer explains what changed and why it matters for the build.\n"))
        .collect()
}

fn bang(state: &mut State, lines: usize) {
    key(state, KeyCode::Char('!'));
    update(state, Msg::Paste(format!("seq {lines}")));
    key(state, KeyCode::Enter);
    let output: String = (1..=lines).map(|n| format!("{n}\n")).collect();
    update(
        state,
        Msg::ShellDone {
            output,
            end: ShellEnd::Exited(0),
        },
    );
}

fn turn(state: &mut State, n: usize) {
    prompt(
        state,
        &format!("question {n}: look at the build and fix what fails"),
    );
    frame(state, json!({"type": "text_delta", "text": answer(40, n)}));
    for t in 0..6 {
        let id = format!("t{n}-{t}");
        frame(
            state,
            json!({"type": "tool_start", "id": id, "name": "read", "summary": format!("read src/file_{t}.rs")}),
        );
        frame(
            state,
            json!({"type": "tool_done", "id": id, "name": "read", "ok": true, "lines": 120, "bytes": 4096}),
        );
    }
    end_turn(state);
}

fn session(items: usize) -> State {
    let mut state = State::new(false, "frame-cost".into());
    let mut n = 0;
    let mut next_bang = 50;
    while state.transcript.len() < items {
        if state.transcript.len() >= next_bang {
            bang(&mut state, 200);
            next_bang += 50;
        } else {
            turn(&mut state, n);
            n += 1;
        }
    }
    state
}

fn streaming() {
    let (w, h) = (200, 60);
    let mut state = State::new(false, "frame-cost".into());
    prompt(&mut state, "stream one long line");
    let mut term = terminal(w, h);
    let mut cache = TranscriptCache::default();
    let chunk = "abcd efgh ijkl mnop ";
    let steps = 20 * 1024 / chunk.len();
    let mut times = Vec::with_capacity(steps);
    for _ in 0..steps {
        frame(&mut state, json!({"type": "text_delta", "text": chunk}));
        times.push(draw(&mut term, &mut state, &mut cache));
    }
    let cold = times[0];
    let last = times.split_off(times.len() - WARM_FRAMES);
    row(
        "streaming line to 20 KB",
        state.transcript.len(),
        w,
        h,
        cold,
        Some(median(last)),
    );
}

fn one_wrap(kb: usize) {
    let width = 80;
    let text = "word ".repeat(kb * 1024 / 5);
    let start = Instant::now();
    let rows = wrap::rows(&text, width);
    let took = start.elapsed();
    row(
        &format!("wrap::rows {kb} KB line ({} rows)", rows.len()),
        1,
        width as u16,
        0,
        took,
        None,
    );
    let line = Line::raw(text.as_str());
    let start = Instant::now();
    let lines = wrap::line(&line, width);
    let took = start.elapsed();
    row(
        &format!("wrap::line {kb} KB line ({} rows)", lines.len()),
        1,
        width as u16,
        0,
        took,
        None,
    );
}

fn composer() {
    let (w, h) = (80, 24);
    let mut state = State::new(false, "frame-cost".into());
    state.editor.set_text(&"word ".repeat(200 * 1024 / 5));
    let mut term = terminal(w, h);
    let mut cache = TranscriptCache::default();
    let cold = draw(&mut term, &mut state, &mut cache);
    row(
        "composer 200 KB line",
        state.transcript.len(),
        w,
        h,
        cold,
        None,
    );
}

fn agent_stream() {
    let (w, h) = (200, 60);
    let mut state = State::new(false, "frame-cost".into());
    prompt(&mut state, "survey the crates");
    frame(
        &mut state,
        json!({"type": "tool_start", "id": "s1", "name": "spawn", "summary": "spawn survey"}),
    );
    for c in 0..500 {
        let id = format!("c{c}");
        frame(
            &mut state,
            json!({"type": "child_tool", "parent_id": "s1", "id": id, "name": "read", "summary": format!("read crates/c{c}/src/lib.rs")}),
        );
        frame(
            &mut state,
            json!({"type": "child_tool", "parent_id": "s1", "id": id, "name": "read", "summary": format!("read crates/c{c}/src/lib.rs"), "ok": true}),
        );
    }
    state.selected_agent = Some("s1".into());
    let mut term = terminal(w, h);
    let mut cache = TranscriptCache::default();
    let cold = draw(&mut term, &mut state, &mut cache);
    row(
        "sub-agent stream, 500 child rows",
        state.transcript.len(),
        w,
        h,
        cold,
        None,
    );
}

fn key_events(keys: usize, burst: usize) {
    let (w, h) = (200, 60);
    let mut state = session(1_000);
    let mut term = terminal(w, h);
    let mut cache = TranscriptCache::default();
    draw(&mut term, &mut state, &mut cache);
    let mut frames = 0;
    let start = Instant::now();
    for chunk in (0..keys).collect::<Vec<_>>().chunks(burst) {
        for _ in chunk {
            key(&mut state, KeyCode::Char('x'));
        }
        draw(&mut term, &mut state, &mut cache);
        frames += 1;
    }
    let took = start.elapsed();
    row(
        &format!("{keys} key events, up to {burst} per frame ({frames} frames)"),
        state.transcript.len(),
        w,
        h,
        took,
        None,
    );
}
