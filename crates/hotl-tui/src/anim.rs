//! Activity animation: a braille snake travelling a wave, gradient-lit from
//! the theme.
//!
//! Pure arithmetic — every frame is a function of the tick count alone (no
//! wall-clock, no RNG, no floats, so tests pin exact strings on every
//! platform).
//!
//! A braille cell is 2 dots wide and 4 tall, so `WIDTH` cells give `2 * WIDTH`
//! sub-columns to draw in. The path is a fixed triangular wave across those
//! sub-columns; the snake is a finite body that travels along it, head first,
//! thinning to a single dot at the tail. The path itself never moves — a snake
//! swimming a still wave reads as one creature, where scrolling both reads as
//! noise. Phase is carried by *color*, not by shape: one motion language
//! across the whole strip, with a per-phase gradient whose two endpoints are
//! theme slots, so a preset or a single-slot override recolors the animation
//! with it. Salience is visual only — no bell, ever.

use crate::app::{Phase, State};
use crate::modal::Modal;
use hotl_theme::Palette;
use ratatui::style::Color;

/// Animation ticks per second. The runtime's ticker interval is derived from
/// this (`hotl::tui`), as is every tick→seconds display, so the rate is
/// changed here and nowhere else.
pub const TICK_HZ: u64 = 30;

/// Braille cells the animation occupies. Wide enough to read as motion, short
/// enough to leave the strip's one line for the text that follows it.
pub const WIDTH: usize = 12;

/// Drawable sub-columns: a braille cell is two dots wide.
const COLUMNS: usize = WIDTH * 2;

/// The snake's length in sub-columns. Long enough to show the wave it is
/// travelling and most of the phase gradient, short enough to keep a visible
/// head and tail rather than ringing the whole strip.
const BODY: usize = 14;

/// Sub-columns per wave crest. Long against `BODY` on purpose: the snake
/// undulates gently instead of buzzing.
const WAVELENGTH: usize = 16;

// The activity cycle, driven by the whole-turn clock (`State::work_ticks`), in
// order: swim one way for `TRAVEL`; rear the head up in the middle and glance
// both ways (`RISE` up, two `LOOK` holds, `FALL` back); swim back the other way
// for `TRAVEL`; glance again with the look order inverted. Durations are cut
// from `TICK_HZ`, not hard-coded frame counts, so they track the tick rate.

/// Ticks spent swimming across the strip in one direction (10s).
const TRAVEL: u64 = 10 * TICK_HZ;
/// Ticks the head holds a single glance (1s), once each way.
const LOOK: u64 = TICK_HZ;
/// Ticks for the head to spring up out of the middle (~0.33s).
const RISE: u64 = 10;
/// Ticks for the head to drop back down and resume swimming (~0.27s).
const FALL: u64 = 8;
/// One head-up interlude: rise, two glances, fall.
const INTERLUDE: u64 = RISE + 2 * LOOK + FALL;
/// The full loop: travel, glance, travel the other way, glance inverted.
const CYCLE: u64 = 2 * (TRAVEL + INTERLUDE);

/// A frame under construction: dot on/off at `[row][sub-column]`, `row` 0 (top)
/// to 3 (bottom), sub-column 0 (left) to `COLUMNS-1` (right). Built here, then
/// packed into braille cells by `cells_of`. Working in dots rather than cells
/// keeps the pose helpers readable and makes `mirror` a one-liner.
type Grid = [[bool; COLUMNS]; 4];

/// Braille dot bits by row, for the left and right sub-column of a cell.
/// Rows 0-2 are the historic 6-dot block; row 3 is the 8-dot extension, which
/// is why the fourth entry is not adjacent to the others.
const LEFT: [u8; 4] = [0x01, 0x02, 0x04, 0x40];
const RIGHT: [u8; 4] = [0x08, 0x10, 0x20, 0x80];

/// The wave's height at one sub-column, as a dot row in `0..4`.
///
/// A triangle rather than a sine: quantized to four rows the two are
/// indistinguishable, and integer-only keeps every frame bit-identical across
/// platforms — which is what lets the tests pin exact strings.
fn path_row(x: usize) -> usize {
    let half = WAVELENGTH / 2;
    let pos = x % WAVELENGTH;
    let climb = if pos < half {
        pos
    } else {
        WAVELENGTH - 1 - pos
    };
    (climb * 3 / (half - 1)).min(3)
}

/// Turn lit dot-bits into the `WIDTH` braille chars they spell.
fn render(cells: [u8; WIDTH]) -> String {
    cells
        .iter()
        .map(|bits| char::from_u32(0x2800 + *bits as u32).expect("braille block"))
        .collect()
}

/// The snake at rest: stretched flat along the middle of the strip.
///
/// Its own shape rather than an arbitrary frame of the animation. A snake
/// stopped mid-slither reads as one that is about to keep going; lying flat
/// reads as settled, which is exactly the difference between "working" and
/// "waiting on you". It is also the old resting motif — a straight line — in
/// the new alphabet.
pub fn at_rest() -> String {
    let mut cells = [0u8; WIDTH];
    // Ends left dark so the line reads as drawn *between* margins, not as
    // running off both edges.
    for x in 1..COLUMNS - 1 {
        let (col, row) = (if x.is_multiple_of(2) { LEFT } else { RIGHT }, 1);
        cells[x / 2] |= col[row];
    }
    render(cells)
}

/// Light the dot at (`row`, `col`); out-of-range dots are dropped, which lets a
/// pose reach a snout one column past the head without bounds-checking itself.
fn dot(g: &mut Grid, row: usize, col: usize) {
    if row < 4 && col < COLUMNS {
        g[row][col] = true;
    }
}

/// Light a vertical run in one sub-column, rows `r0..=r1` — a neck.
fn vrun(g: &mut Grid, col: usize, r0: usize, r1: usize) {
    for r in r0..=r1 {
        dot(g, r, col);
    }
}

/// The frame reflected left↔right about the strip's center. "Look left" is
/// exactly "look right" mirrored, so the two glances are guaranteed symmetric.
fn mirror(g: &Grid) -> Grid {
    let mut m = [[false; COLUMNS]; 4];
    for (r, row) in g.iter().enumerate() {
        for (c, &lit) in row.iter().enumerate() {
            if lit {
                m[r][COLUMNS - 1 - c] = true;
            }
        }
    }
    m
}

/// Pack a dot grid into the `WIDTH` braille cells it spells.
fn cells_of(g: &Grid) -> [u8; WIDTH] {
    let mut cells = [0u8; WIDTH];
    for (r, row) in g.iter().enumerate() {
        for (c, &lit) in row.iter().enumerate() {
            if lit {
                let bits = if c.is_multiple_of(2) { LEFT } else { RIGHT };
                cells[c / 2] |= bits[r];
            }
        }
    }
    cells
}

/// The swimming snake at `step`, heading `leftward` (head toward the low edge)
/// or rightward. The wave is fixed; the body slides along it head-first,
/// thinning to a single dot at the tail. `leftward` is the mirror traversal of
/// the rightward one, so both directions ride the same crest.
fn travel(step: u64, leftward: bool) -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    let s = (step % COLUMNS as u64) as usize;
    let head = if leftward { COLUMNS - 1 - s } else { s };
    for segment in 0..BODY {
        // Walking back from the head wraps the body around the strip's end, so
        // the snake leaves one edge as it enters the other.
        let x = if leftward {
            (head + segment) % COLUMNS
        } else {
            (head + COLUMNS - segment) % COLUMNS
        };
        let row = path_row(x);
        // The front half is two dots thick and the tail one, which is what
        // gives the body a direction to travel in.
        let thickness = if segment < BODY / 2 { 2 } else { 1 };
        for d in 0..thickness {
            dot(&mut g, row + d, x);
        }
    }
    g
}

// The head, reared up in the middle: a periscope that springs straight up out
// of the strip (`pose_nub`→`pose_center`) and swivels to glance (`look`). No
// flat resting body — it rises from the center and drops back to swimming.

fn pose_nub() -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    dot(&mut g, 3, 11);
    dot(&mut g, 3, 12);
    g
}
fn pose_rise1() -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    vrun(&mut g, 11, 2, 3);
    vrun(&mut g, 12, 2, 3);
    g
}
fn pose_rise2() -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    vrun(&mut g, 11, 1, 3);
    vrun(&mut g, 12, 2, 3);
    dot(&mut g, 0, 11);
    dot(&mut g, 0, 12);
    g
}
fn pose_rise3() -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    vrun(&mut g, 11, 1, 3);
    dot(&mut g, 0, 11);
    dot(&mut g, 0, 12);
    dot(&mut g, 1, 11);
    g
}
/// The peak of the spring — a touch of overshoot before it settles.
fn pose_peak() -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    vrun(&mut g, 11, 2, 3);
    dot(&mut g, 0, 11);
    dot(&mut g, 0, 12);
    g
}
/// Head up, facing forward — the settle between the spring and the first glance.
fn pose_center() -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    vrun(&mut g, 11, 2, 3);
    dot(&mut g, 0, 11);
    dot(&mut g, 0, 12);
    dot(&mut g, 1, 11);
    dot(&mut g, 1, 12);
    g
}
/// The head cocked to glance right; `look(false)` mirrors it to glance left.
fn look(right: bool) -> Grid {
    let mut g = [[false; COLUMNS]; 4];
    vrun(&mut g, 11, 2, 3);
    dot(&mut g, 1, 12);
    dot(&mut g, 0, 13);
    dot(&mut g, 0, 14);
    dot(&mut g, 1, 13);
    dot(&mut g, 1, 14);
    if right {
        g
    } else {
        mirror(&g)
    }
}

/// The spring-up, frame by frame (`0..RISE`): nub breaks the surface, the neck
/// climbs, the head overshoots and settles.
fn rise(i: u64) -> Grid {
    match i {
        0 | 1 => pose_nub(),
        2 | 3 => pose_rise1(),
        4 | 5 => pose_rise2(),
        6 | 7 => pose_rise3(),
        8 => pose_peak(),
        _ => pose_center(),
    }
}

/// The drop back down (`0..FALL`): the spring-up run in reverse, to the nub.
fn fall(j: u64) -> Grid {
    match j {
        0 | 1 => pose_rise3(),
        2 | 3 => pose_rise2(),
        4 | 5 => pose_rise1(),
        _ => pose_nub(),
    }
}

/// One head-up interlude at local tick `i` (`0..INTERLUDE`): spring up, hold the
/// first glance a second, hold the second glance a second, drop back down.
/// `right_first` chooses which way it looks first — right after the leftward
/// swim, left after the rightward one (the inverse the second time round).
fn interlude(i: u64, right_first: bool) -> Grid {
    if i < RISE {
        rise(i)
    } else if i < RISE + LOOK {
        look(right_first)
    } else if i < RISE + 2 * LOOK {
        look(!right_first)
    } else {
        fall(i - (RISE + 2 * LOOK))
    }
}

/// The frame for the whole-turn clock `work`: where we are in the `CYCLE`.
fn frame(work: u64) -> Grid {
    let c = work % CYCLE;
    if c < TRAVEL {
        travel(c, true) // swim right → left
    } else if c < TRAVEL + INTERLUDE {
        interlude(c - TRAVEL, true) // glance right, then left
    } else if c < 2 * TRAVEL + INTERLUDE {
        travel(c - (TRAVEL + INTERLUDE), false) // swim left → right
    } else {
        interlude(c - (2 * TRAVEL + INTERLUDE), false) // glance left, then right
    }
}

/// The animation's current frame: `WIDTH` braille chars.
///
/// Phases that are *not* running a turn show `at_rest` rather than animating.
/// Idle deliberately schedules no wakeups (see `hotl::tui`), and a blocked
/// prompt that kept moving would read as progress when the whole point is that
/// nothing is happening until you answer. `work` is the whole-turn clock
/// (`State::work_ticks`), which advances across every running sub-phase, so the
/// cycle is unbroken by the thinking→writing→tool churn and restarts each turn.
pub fn snake(phase: &Phase, work: u64) -> String {
    let running = matches!(
        phase,
        Phase::Sampling { .. } | Phase::Streaming { .. } | Phase::Tool { .. }
    );
    if !running {
        return at_rest();
    }
    render(cells_of(&frame(work)))
}

/// The phase's gradient, as the two theme slots it sweeps between.
///
/// Both ends are palette slots on purpose: this is the whole reason the
/// animation tracks the theme. The choices read as what they mean — idle
/// rests on `idle`, a blocked prompt lands on `blocked`, a tool warms toward
/// `active`, and thinking climbs out of `faint` toward `accent`.
pub fn ramp_ends(phase: &Phase, p: &Palette) -> (Color, Color) {
    match phase {
        Phase::Idle => (p.faint, p.idle),
        Phase::Sampling { .. } => (p.faint, p.accent),
        Phase::Streaming { .. } => (p.accent, p.ink),
        Phase::Tool { .. } => (p.accent, p.active),
    }
}

/// The wave the strip actually shows. At rest during a backoff (0061 T22):
/// nothing is computing, and a moving wave would claim otherwise. An
/// interrupt keeps moving — the engine really is tearing down.
pub fn snake_for(state: &State) -> String {
    if state.retry.is_some() || state.waiting() {
        return at_rest();
    }
    snake(&state.phase, state.work_ticks)
}

/// The strip's colors, cell by cell: the phase gradient sampled across
/// `WIDTH`.
pub fn snake_ramp(state: &State, p: &Palette) -> Vec<Color> {
    let (a, b) = if state.waiting() {
        (p.faint, p.blocked)
    } else {
        ramp_ends(&state.phase, p)
    };
    hotl_theme::ramp(a, b, WIDTH)
}

/// How a segment reads. `Blocked` is the loud one: nothing is moving, and
/// the human should know (0061 T19). Everything else is the strip's own ink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    #[default]
    Plain,
    Blocked,
}

/// One strip segment and its drop rank: rank 0 goes first when width runs
/// out, `KEEP` never goes. `short` is the fold form (`2/4 running the
/// suite` → `2/4`), tried before the segment is dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub short: Option<String>,
    pub rank: u8,
    pub tone: Tone,
}

/// The rank that never folds and never drops.
pub const KEEP: u8 = u8::MAX;

// Drop order, lowest first (0049 T1). Rank 4 is the view's session-name chip.
const RANK_TODO: u8 = 1;
/// A running tool's output line count — the slot 0049 T1 reserved (0061 T25).
const RANK_LINES: u8 = 2;
const RANK_USAGE: u8 = 3;
const RANK_MODEL: u8 = 5;
const RANK_GOAL: u8 = 6;

/// Ten seconds of nothing at all. Short enough to catch a stalled connect,
/// long enough that a normal think never trips it.
pub const QUIET_AFTER: u64 = 10 * TICK_HZ;

/// Ticks of silence after which `quiet` becomes `stalled` (0071 T2): where
/// "slow model" stops being a plausible reading.
pub const STALL_WARN_AFTER: u64 = 60 * TICK_HZ;

impl Segment {
    fn keep(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            short: None,
            rank: KEEP,
            tone: Tone::Plain,
        }
    }

    /// A `KEEP` segment that reads as blocked: it never folds, never drops,
    /// and is painted loud.
    pub(crate) fn blocked(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            short: None,
            rank: KEEP,
            tone: Tone::Blocked,
        }
    }

    pub(crate) fn rank(text: impl Into<String>, rank: u8) -> Self {
        Self {
            text: text.into(),
            short: None,
            rank,
            tone: Tone::Plain,
        }
    }
}

/// The quiet segment's text: `quiet Ns` until a minute, then `stalled Ns`
/// naming the retry the engine will take, when the server advertised it.
pub fn stall_text(secs: u64, stream_idle_secs: Option<u64>) -> String {
    if secs * TICK_HZ < STALL_WARN_AFTER {
        return format!("quiet {secs}s");
    }
    match stream_idle_secs {
        Some(idle) => format!("stalled {secs}s · retry at {idle}s"),
        None => format!("stalled {secs}s"),
    }
}

pub fn waiting_text(secs: u64) -> String {
    if secs * TICK_HZ < STALL_WARN_AFTER {
        return format!("quiet {secs}s");
    }
    format!("waiting on the model {secs}s")
}

/// Whole seconds of silence, once past [`QUIET_AFTER`]; `None` while the gap
/// is still ordinary.
pub fn quiet_secs(since_frame: u64) -> Option<u64> {
    (since_frame >= QUIET_AFTER).then_some(since_frame / TICK_HZ)
}

/// The joined full forms of a segment list — one place, so the styled strip
/// and every text consumer cannot disagree about separators.
pub fn join(segs: &[Segment]) -> String {
    segs.iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The strip's left zone, in display order. `strip_text` joins the full
/// forms; `view::render_strip` folds and drops by rank to fit.
///
/// Empty only at idle before the first turn with no model known — the view
/// drops the separator rather than leaving a dangling space. The context
/// share and the flag count are chips in the view's right zone, not here.
pub fn strip_segments(state: &State) -> Vec<Segment> {
    let secs = |ticks: u64| ticks / TICK_HZ;
    let mut segs = Vec::new();
    // 0061 T20: Esc was invisible — `interrupt_sent` was set and nothing read
    // it, so the strip kept saying `bash · 41s` while the engine tore down.
    // Replaces the phase segment on the phase's own clock; the card list goes
    // with it (the cards still show what is running).
    // 0061 T23 (tracker #35): the actor is blocked for a hook and a model
    // call. Progress, not a block, so the wave keeps moving on the phase's
    // own ramp — but there is nothing else true to say meanwhile.
    if state.compacting {
        segs.push(Segment::keep("folding history…"));
        return segs;
    }
    // 0061 T22: a backoff is dead air — the phase used to keep animating its
    // old text through it. The countdown is the liveness.
    if let Some(retry) = &state.retry {
        let of = match retry.max {
            Some(max) => format!("{}/{max}", retry.attempt),
            None => format!("#{}", retry.attempt),
        };
        let mut text = format!("retrying {of} · {}", retry.status);
        if let Some(delay) = retry.delay_ticks {
            let left = delay.saturating_sub(retry.ticks);
            text.push_str(&if left == 0 {
                " · now".to_string()
            } else {
                format!(" · {}s left", left.div_ceil(TICK_HZ))
            });
        }
        segs.push(Segment::blocked(text));
        return segs;
    }
    if state.interrupt_sent && state.phase != Phase::Idle {
        let ticks = match &state.phase {
            Phase::Sampling { ticks } | Phase::Streaming { ticks, .. } => *ticks,
            Phase::Tool { ticks, .. } => crate::app::running_cards(state)
                .iter()
                .map(|(_, _, t)| *t)
                .max()
                .unwrap_or(*ticks),
            _ => 0,
        };
        segs.push(Segment::blocked(format!("interrupting · {}s", secs(ticks))));
        if let Some(mins) = goal_minutes(state) {
            segs.push(goal_segment(state, mins));
        }
        return segs;
    }
    match &state.phase {
        _ if state.waiting() => segs.push(Segment::keep(waiting_segment(state))),
        // Idle is the only phase with room to spare, and the only one where
        // "which model is this?" is still an open question — every other arm
        // is already reporting on a turn that model is running.
        Phase::Idle => {
            // Pre-open (0033 Task 8b): no session behind the composer yet —
            // the strip says so quietly. `mode` is never empty once open.
            if state.mode.is_empty() {
                return vec![Segment::keep("starting…")];
            }
            let model = hotl_types::bare_model(&state.model);
            if !model.is_empty() {
                segs.push(Segment::rank(model, RANK_MODEL));
            }
            if let Some(usage) = &state.usage_line {
                segs.push(Segment::rank(usage.clone(), RANK_USAGE));
            }
        }
        Phase::Sampling { ticks } => {
            // 0062 T3: writing a tool call is neither thinking nor quiet.
            if let Some(ti) = state.tool_input {
                let calls = if ti.calls == 1 {
                    "1 call".to_string()
                } else {
                    format!("{} calls", ti.calls)
                };
                segs.push(Segment::keep(format!(
                    "preparing {calls} · {} · {}s",
                    hotl_types::text::human_bytes(ti.bytes),
                    secs(*ticks)
                )));
            } else {
                // The reasoning tokens, when there are any (0061 T21): `writing`
                // counts what was written, and this counts what was thought.
                let tok = crate::app::thinking_chars(&state.transcript) / 4;
                segs.push(Segment::keep(if tok > 0 {
                    format!("thinking · ~{tok} tok · {}s", secs(*ticks))
                } else {
                    format!("thinking · {}s", secs(*ticks))
                }));
            }
        }
        Phase::Streaming { ticks, chars } => segs.push(Segment::keep(format!(
            "writing · ~{} tok · {}s",
            chars / 4,
            secs(*ticks)
        ))),
        // Every running card, not just the phase's name: `spawn ×2 · grep ·
        // 41s` on the oldest card's clock (0049 T1b).
        Phase::Tool { name, ticks } => {
            let running = crate::app::running_cards(state);
            let (list, secs_of) = if running.is_empty() {
                // A phase set by hand (tests) or a start whose card has not
                // landed yet.
                (name.clone(), *ticks)
            } else {
                let names: Vec<String> = running
                    .iter()
                    .map(|(n, c, _)| {
                        if *c > 1 {
                            format!("{n} ×{c}")
                        } else {
                            n.clone()
                        }
                    })
                    .collect();
                let oldest = running.iter().map(|(_, _, t)| *t).max().unwrap_or(*ticks);
                (names.join(" · "), oldest)
            };
            segs.push(Segment::keep(format!("{list} · {}s", secs(secs_of))));
            // The reserved rank-2 slot (0061 T25): drops after the todo label
            // folds and before the usage detail goes.
            if let Some(lines) = crate::app::running_lines(state) {
                segs.push(Segment::rank(format!("{lines} lines"), RANK_LINES));
            }
        }
    }
    // Nothing has arrived for ten seconds (0061 T19). Its own segment rather
    // than a suffix: it is a different claim from the phase's, and it must
    // survive the fit. Suppressed where a later task explains the silence
    // itself.
    if !state.waiting()
        && matches!(
            state.phase,
            Phase::Sampling { .. } | Phase::Streaming { .. } | Phase::Tool { .. }
        )
    {
        if let Some(secs) = quiet_secs(state.since_frame) {
            let text = match state.phase {
                Phase::Streaming { .. } => stall_text(secs, state.stream_idle_secs),
                Phase::Sampling { .. } => waiting_text(secs),
                _ => stall_text(secs, None),
            };
            segs.push(Segment::blocked(text));
        }
    }
    // A `/btw` in flight (0071 T5): faint, beside the phase — the phase is
    // whatever the turn is doing.
    if let Some((_, ticks)) = &state.aside_pending {
        segs.push(Segment {
            text: format!("aside · {}s", secs(*ticks)),
            short: None,
            rank: RANK_TODO,
            tone: Tone::Plain,
        });
    }
    if let Some(count) = todos_count(&state.todos) {
        segs.push(Segment {
            text: format!("{count} {}", todos_label(&state.todos)),
            short: Some(count),
            rank: RANK_TODO,
            tone: Tone::Plain,
        });
    }
    if let Some(mins) = goal_minutes(state) {
        segs.push(goal_segment(state, mins));
    }
    segs
}

fn waiting_segment(state: &State) -> &'static str {
    match state.modals.front() {
        Some(Modal::Egress(_)) => "waiting on you · network",
        _ => "waiting on you",
    }
}

/// The goal's own segment (0061 T26). Precedence is evaluating > paused >
/// active: an evaluation in flight is what the human is waiting on, and a
/// paused loop is not running whatever the last verdict said.
fn goal_segment(state: &State, mins: u64) -> Segment {
    let (text, short) = if state.goal_evaluating {
        (format!("◎ evaluating · {mins}m"), "◎ eval…".to_string())
    } else if state.goal_stalled {
        (format!("◎ /goal paused · {mins}m"), "◎ paused".to_string())
    } else {
        (format!("◎ /goal active · {mins}m"), format!("◎ {mins}m"))
    };
    Segment {
        text,
        short: Some(short),
        rank: RANK_GOAL,
        tone: Tone::Plain,
    }
}

/// Everything on the strip after the snake, every segment in full — the
/// form tests pin and any non-styled consumer wants.
pub fn strip_text(state: &State) -> String {
    join(&strip_segments(state))
}

/// Minutes on the goal's own tick clock, which advances only while a turn
/// runs — exactly the time the loop is spending. `None` with no goal set.
fn goal_minutes(state: &State) -> Option<u64> {
    state
        .goal
        .as_ref()
        .map(|_| state.goal_ticks / (60 * TICK_HZ))
}

/// Snake and text as one plain string — what the strip reads as, minus color.
/// The view renders the two parts separately (only the snake is gradient-lit);
/// this is the form tests pin and the form any non-styled consumer wants.
pub fn strip_line(state: &State) -> String {
    let snake = snake_for(state);
    match strip_text(state) {
        t if t.is_empty() => snake,
        t => format!("{snake} {t}"),
    }
}

/// The todo checklist's progress count, `"2/5"` — the segment's fold form.
/// `None` when the list is empty: nothing rides the strip until there's
/// something to show progress on. A failed step is a third number (`3/7 ·1!`)
/// rather than a share of `done`: it is neither done nor still ahead of you,
/// and folding it into either would hide the one number worth acting on.
fn todos_count(todos: &[hotl_tools::todo::Todo]) -> Option<String> {
    if todos.is_empty() {
        return None;
    }
    let count = |s| todos.iter().filter(|t| t.status == s).count();
    let done = count(hotl_tools::todo::TodoStatus::Completed);
    let failed = count(hotl_tools::todo::TodoStatus::Failed);
    let base = format!("{done}/{}", todos.len());
    Some(if failed > 0 {
        format!("{base} ·{failed}!")
    } else {
        base
    })
}

/// What follows the count in full: the in-progress item's `active_form`
/// (falling back to `content`), or `todos` when nothing is in progress.
fn todos_label(todos: &[hotl_tools::todo::Todo]) -> String {
    todos
        .iter()
        .find(|t| t.status == hotl_tools::todo::TodoStatus::InProgress)
        .map(|t| t.active_form.as_deref().unwrap_or(&t.content).to_string())
        .unwrap_or_else(|| "todos".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modal::{AskModal, QuestionModal};
    use hotl_tools::todo::{Todo, TodoStatus};

    fn todo(content: &str, status: TodoStatus, active_form: Option<&str>) -> Todo {
        Todo {
            content: content.into(),
            status,
            active_form: active_form.map(str::to_string),
            ..Default::default()
        }
    }

    /// The resting shape every non-running phase shows. Pinned exactly by
    /// `the_snake_rests_flat_and_travels_when_a_turn_runs`; spelled once here
    /// so the composition tests below assert composition, not braille.
    fn still() -> String {
        at_rest()
    }

    /// The idle strip for `State::test_default`, whose model is `test-model` —
    /// the baseline every idle assertion below builds on.
    fn resting(suffix: &str) -> String {
        match suffix {
            "" => format!("{} test-model", still()),
            s => format!("{} test-model · {s}", still()),
        }
    }

    #[test]
    fn strip_line_carries_progress_and_the_active_items_text() {
        let mut s = State::test_default();
        assert_eq!(strip_line(&s), resting(""), "no todos: unchanged strip");

        s.todos = vec![
            todo("done thing", TodoStatus::Completed, None),
            todo(
                "wire the gate",
                TodoStatus::InProgress,
                Some("wiring the gate"),
            ),
            todo("write docs", TodoStatus::Pending, None),
        ];
        let line = strip_line(&s);
        assert!(line.contains("1/3"), "progress count: {line}");
        assert!(line.contains("wiring the gate"), "active item text: {line}");

        // No item in progress: falls back to a bare count, no item text.
        s.todos = vec![
            todo("done thing", TodoStatus::Completed, None),
            todo("write docs", TodoStatus::Pending, None),
        ];
        assert_eq!(strip_line(&s), resting("1/2 todos"));

        // Cleared list: strip goes back to exactly the no-todos baseline.
        s.todos.clear();
        assert_eq!(strip_line(&s), resting(""));
    }

    /// 0056 T1: a failed step gets its own number, and only when there is one.
    #[test]
    fn the_strip_count_carries_failed_steps_as_a_third_number() {
        let mut s = State::test_default();
        s.todos = vec![
            todo("a", TodoStatus::Completed, None),
            todo("b", TodoStatus::Failed, None),
            todo("c", TodoStatus::Pending, None),
        ];
        assert_eq!(strip_line(&s), resting("1/3 ·1! todos"));
        s.todos[1].status = TodoStatus::Pending;
        assert_eq!(strip_line(&s), resting("1/3 todos"));
    }

    #[test]
    fn the_idle_strip_names_the_model_without_its_provider_prefix() {
        let mut s = State::new(true, "anthropic/claude-opus-5".into());
        assert_eq!(strip_line(&s), format!("{} claude-opus-5", still()));

        // A mid-session fallback re-seeds `state.model`; the strip follows it,
        // so the name on screen is the model that will run the next turn.
        s.model = "anthropic/claude-haiku-4-5-20251001".into();
        assert!(
            strip_line(&s).contains("claude-haiku-4-5-20251001"),
            "the strip must track the live model: {}",
            strip_line(&s)
        );

        // No handshake yet: no name, and no orphan separator either.
        s.model = String::new();
        assert_eq!(strip_line(&s), still());
    }

    #[test]
    fn the_snake_rests_and_runs_the_travel_look_cycle() {
        // The whole-turn clock drives one cycle; its landmarks pinned once.
        // `Sampling`'s own `ticks` no longer feed the animation — the second
        // argument (the work clock) does — so it stays 0 here throughout.
        let run = Phase::Sampling { ticks: 0 };

        // Rest is unchanged: a flat body along one dot row, ends dark.
        assert_eq!(at_rest(), "⠐⠒⠒⠒⠒⠒⠒⠒⠒⠒⠒⠂");

        // Swim right → left …
        assert_eq!(snake(&run, 0), "⠛⠳⢦⢄⡠⠔⠂⠀⠀⠀⠀⢀");
        assert_eq!(snake(&run, 1), "⠛⠳⠦⢄⡠⠔⠀⠀⠀⠀⠀⣄");
        // … then the head springs up in the middle and glances right, then left …
        assert_eq!(snake(&run, TRAVEL), "⠀⠀⠀⠀⠀⢀⡀⠀⠀⠀⠀⠀");
        assert_eq!(snake(&run, TRAVEL + RISE), "⠀⠀⠀⠀⠀⢠⠚⠃⠀⠀⠀⠀");
        assert_eq!(snake(&run, TRAVEL + RISE + LOOK), "⠀⠀⠀⠀⠘⠓⡄⠀⠀⠀⠀⠀");
        // … then swims back left → right …
        assert_eq!(snake(&run, TRAVEL + INTERLUDE), "⠃⠀⠀⠀⠀⠐⠊⠉⠉⠳⢦⣄");
        // … and glances in the inverse order the second time: left, then right.
        let second = 2 * TRAVEL + INTERLUDE;
        assert_eq!(snake(&run, second + RISE), "⠀⠀⠀⠀⠘⠓⡄⠀⠀⠀⠀⠀");
        assert_eq!(snake(&run, second + RISE + LOOK), "⠀⠀⠀⠀⠀⢠⠚⠃⠀⠀⠀⠀");

        // Every frame is exactly WIDTH cells — the strip's text never shifts
        // left or right, at any point in the cycle.
        for work in [0u64, 1, TRAVEL - 1, TRAVEL, TRAVEL + 5, CYCLE - 1, 10_000] {
            let f = snake(&run, work);
            assert_eq!(f.chars().count(), WIDTH, "width at {work}: {f}");
        }

        // The cycle is exactly CYCLE ticks: a full loop lands on itself.
        assert_eq!(snake(&run, CYCLE), snake(&run, 0));
        assert_eq!(
            snake(&run, CYCLE + TRAVEL + RISE),
            snake(&run, TRAVEL + RISE)
        );
    }

    #[test]
    fn only_a_running_turn_animates() {
        // Idle and every blocked prompt lie flat no matter the clock, so motion
        // on the strip always means the turn is moving.
        let mut asked = State::new(true, "m".into());
        asked.phase = Phase::Sampling { ticks: 0 };
        asked.modals.push_back(Modal::Ask(AskModal {
            shell: None,
            session_grant: None,
            req_id: 1,
            summary: "s".into(),
            protected_why: None,
            input: String::new(),
            denying: false,
            diff_open: false,
            diff: Vec::new(),
            turn_bound: true,
            shown_ms: 0,
        }));
        for work in [0u64, 3, TRAVEL, 99_999] {
            asked.work_ticks = work;
            assert_eq!(snake_for(&asked), still(), "a halted loop never moves");
            assert_eq!(snake(&Phase::Idle, work), still());
        }
        assert_ne!(
            still(),
            snake(&Phase::Sampling { ticks: 0 }, 0),
            "resting must not be mistakable for the first frame of working"
        );

        // …and a running turn does move: consecutive travel ticks differ.
        assert_ne!(
            snake(&Phase::Sampling { ticks: 0 }, 4),
            snake(&Phase::Sampling { ticks: 0 }, 5)
        );
    }

    #[test]
    fn every_frame_reads_as_a_creature_not_a_full_or_empty_strip() {
        // A snake, not a ripple and not a blank: across the whole cycle every
        // frame lights some cells and leaves some dark — a body with a gap, or a
        // head with room around it — never the full strip and never nothing.
        let run = Phase::Sampling { ticks: 0 };
        for work in 0..CYCLE {
            let f = snake(&run, work);
            let dark = f.chars().filter(|c| *c == '\u{2800}').count();
            assert!(dark > 0, "frame {work} fills the whole strip: {f}");
            assert!(dark < WIDTH, "frame {work} is entirely blank");
        }
    }

    #[test]
    fn each_phase_lights_the_snake_from_its_own_theme_slots() {
        let p = Palette::default();
        // Every end is a palette slot, so a preset or a single-slot override
        // recolors the animation with it. INVARIANT: no hardcoded RGB here.
        assert_eq!(ramp_ends(&Phase::Idle, &p), (p.faint, p.idle));
        assert_eq!(
            ramp_ends(&Phase::Sampling { ticks: 0 }, &p),
            (p.faint, p.accent)
        );
        assert_eq!(
            ramp_ends(&Phase::Streaming { ticks: 0, chars: 0 }, &p),
            (p.accent, p.ink)
        );
        assert_eq!(
            ramp_ends(
                &Phase::Tool {
                    name: "bash".into(),
                    ticks: 0
                },
                &p
            ),
            (p.accent, p.active)
        );
        let mut asked = State::new(true, "m".into());
        asked.phase = Phase::Sampling { ticks: 0 };
        asked.modals.push_back(Modal::Question(QuestionModal {
            req_id: 1,
            header: "h".into(),
            prompt: "p".into(),
            options: Vec::new(),
            input: String::new(),
            selected: 0,
            turn_bound: true,
            shown_ms: 0,
        }));
        let blocked = snake_ramp(&asked, &p);
        assert_eq!(blocked.first(), Some(&p.faint));
        assert_eq!(blocked.last(), Some(&p.blocked));

        // One color per column, endpoints exact — the sweep starts and ends
        // on the slots themselves, never near them.
        let mut sampling = State::new(true, "m".into());
        sampling.phase = Phase::Sampling { ticks: 0 };
        let ramp = snake_ramp(&sampling, &p);
        assert_eq!(ramp.len(), WIDTH);
        assert_eq!(ramp.first(), Some(&p.faint));
        assert_eq!(ramp.last(), Some(&p.accent));
    }

    #[test]
    fn strip_formats_pin_exact_strings() {
        let mut s = State::new(true, "m".into());
        let w = still();
        assert_eq!(strip_line(&s), format!("{w} m"));
        s.usage_line = Some("120 in · 45 out tok".into());
        assert_eq!(strip_line(&s), format!("{w} m · 120 in · 45 out tok"));

        // The per-phase `ticks` still drive the "· 1s ·" elapsed readout (off
        // TICK_HZ), while the animation rides the separate work clock.
        s.phase = Phase::Sampling { ticks: TICK_HZ };
        assert_eq!(
            strip_line(&s),
            format!("{} thinking · 1s", snake(&s.phase, s.work_ticks))
        );
        s.phase = Phase::Streaming {
            ticks: 2 * TICK_HZ,
            chars: 200,
        };
        assert_eq!(
            strip_text(&s),
            "writing · ~50 tok · 2s",
            "chars are shown as ~tokens, seconds as whole seconds"
        );
        s.phase = Phase::Tool {
            name: "bash".into(),
            ticks: 4,
        };
        // `esc to interrupt` lives in the hint row, never here (0049 T1).
        assert_eq!(strip_text(&s), "bash · 0s");
        s.modals.push_back(Modal::Ask(AskModal {
            shell: None,
            session_grant: None,
            req_id: 1,
            summary: "s".into(),
            protected_why: None,
            input: String::new(),
            denying: false,
            diff_open: false,
            diff: Vec::new(),
            turn_bound: true,
            shown_ms: 0,
        }));
        assert_eq!(strip_line(&s), format!("{w} waiting on you"));
    }

    /// 0040 §5.7 at open: the at-open context estimate is the view's ctx
    /// chip (0049 T1), never a left-zone segment — the text stays the model
    /// alone until a usage line exists.
    #[test]
    fn the_at_open_context_is_a_chip_not_a_segment() {
        let mut s = State::test_default();
        s.open_context = Some(24_000);
        s.context_window = 200_000;
        assert_eq!(strip_line(&s), resting(""));

        s.usage_line = Some("120 in · 45 out".into());
        assert_eq!(strip_line(&s), resting("120 in · 45 out"));
    }

    fn parked(attempt: u64, max: Option<u64>, delay_ms: Option<u64>) -> crate::app::Retry {
        crate::app::Retry {
            attempt,
            max,
            status: "HTTP 429".into(),
            delay_ticks: delay_ms.map(|ms| ms * TICK_HZ / 1000),
            ticks: 0,
        }
    }

    /// 0061 T25: the line count is the rank-2 segment 0049 T1 reserved — it
    /// drops after the todo label folds and before the usage detail goes.
    #[test]
    fn the_line_count_is_the_rank_two_segment() {
        let mut s = State::test_default();
        s.phase = Phase::Tool {
            name: "bash".into(),
            ticks: 3 * TICK_HZ,
        };
        let mut card = crate::app::TranscriptItem::Tool {
            id: "t1".into(),
            name: "bash".into(),
            summary: "bash: cargo build".into(),
            status: crate::app::ToolStatus::Running,
            ticks: 3 * TICK_HZ,
            calls: vec![crate::app::ToolCall {
                id: "t1".into(),
                ok: None,
                lines: None,
                bytes: None,
            }],
            children: Vec::new(),
            child_text: String::new(),
            progress: None,
        };
        s.transcript.push(card.clone());
        assert_eq!(strip_text(&s), "bash · 3s", "no progress, no segment");

        if let crate::app::TranscriptItem::Tool { progress, .. } = &mut card {
            *progress = Some(crate::app::ToolProgress {
                tail: "Compiling".into(),
                lines: 1204,
                bytes: 48_000,
                at_ticks: 3 * TICK_HZ,
            });
        }
        s.transcript = vec![card];
        assert_eq!(strip_text(&s), "bash · 3s · 1204 lines");
        let seg = strip_segments(&s)
            .into_iter()
            .find(|g| g.text.ends_with("lines"))
            .expect("the line-count segment");
        assert_eq!(seg.rank, RANK_LINES);
        assert!(RANK_TODO < seg.rank && seg.rank < RANK_USAGE);
    }

    /// 0061 T23: the fold is the one thing worth saying while it runs — and
    /// it is progress, not a block, so it takes the plain tone.
    #[test]
    fn the_strip_reads_folding_history_while_compacting() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        s.compacting = true;
        assert_eq!(strip_text(&s), "folding history…");
        let seg = &strip_segments(&s)[0];
        assert_eq!(seg.tone, Tone::Plain);
        assert_eq!(seg.rank, KEEP);
        // A silence the fold explains must not also read as unexplained.
        s.since_frame = 30 * TICK_HZ;
        assert_eq!(strip_text(&s), "folding history…");
        s.compacting = false;
        assert_eq!(strip_text(&s), "thinking · 0s · quiet 30s");
    }

    /// 0061 T22: nothing is computing during a backoff, so the countdown is
    /// the only liveness there is — and it is in whole seconds, rounded up,
    /// so it never shows `0s left` while still waiting.
    #[test]
    fn the_retry_readout_counts_down_in_whole_seconds() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        s.retry = Some(parked(2, Some(5), Some(4000)));
        assert_eq!(strip_text(&s), "retrying 2/5 · HTTP 429 · 4s left");
        s.retry.as_mut().unwrap().ticks = TICK_HZ;
        assert_eq!(strip_text(&s), "retrying 2/5 · HTTP 429 · 3s left");
        s.retry.as_mut().unwrap().ticks = 4 * TICK_HZ;
        assert_eq!(strip_text(&s), "retrying 2/5 · HTTP 429 · now");
    }

    #[test]
    fn a_retry_without_a_max_reads_as_a_hash_attempt() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        s.retry = Some(parked(2, None, Some(1000)));
        assert_eq!(strip_text(&s), "retrying #2 · HTTP 429 · 1s left");
    }

    /// An older peer sends no `delay_ms`: no countdown rather than a made-up
    /// one.
    #[test]
    fn a_retry_from_an_older_peer_has_no_countdown() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        s.retry = Some(parked(2, Some(5), None));
        assert_eq!(strip_text(&s), "retrying 2/5 · HTTP 429");
    }

    /// The wave rests: motion means something is computing, and during a
    /// backoff nothing is.
    #[test]
    fn the_wave_rests_during_a_backoff() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        s.work_ticks = 7;
        assert_ne!(snake_for(&s), at_rest(), "a running turn animates");
        s.retry = Some(parked(1, Some(5), Some(1000)));
        assert_eq!(snake_for(&s), at_rest());
    }

    /// 0061 T21: the readout counts what was *thought*. `writing · ~N tok`
    /// counts what was written, and one must never stand in for the other.
    #[test]
    fn the_thinking_readout_counts_thinking_tokens_not_written_ones() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: TICK_HZ };
        assert_eq!(strip_text(&s), "thinking · 1s", "no reasoning yet");
        s.transcript.push(crate::app::TranscriptItem::Thinking {
            text: "x".repeat(400).into(),
        });
        assert_eq!(strip_text(&s), "thinking · ~100 tok · 1s");
        // Written text is the other counter's business.
        s.transcript.push(crate::app::TranscriptItem::Assistant {
            text: "y".repeat(400).into(),
        });
        assert_eq!(strip_text(&s), "thinking · ~100 tok · 1s");
    }

    /// 0061 T20: Esc used to be invisible — `interrupt_sent` was set and
    /// nothing read it, so the strip kept reporting the work being torn down.
    #[test]
    fn an_interrupt_in_flight_reads_interrupting_on_the_phase_clock() {
        let mut s = State::test_default();
        s.interrupt_sent = true;
        s.phase = Phase::Streaming {
            ticks: 3 * TICK_HZ,
            chars: 400,
        };
        assert_eq!(strip_text(&s), "interrupting · 3s");
        s.phase = Phase::Sampling { ticks: 3 * TICK_HZ };
        assert_eq!(strip_text(&s), "interrupting · 3s");
        s.phase = Phase::Tool {
            name: "bash".into(),
            ticks: 3 * TICK_HZ,
        };
        assert_eq!(strip_text(&s), "interrupting · 3s", "the card list goes");

        // Idle is not an interrupt in flight.
        s.phase = Phase::Idle;
        assert_eq!(strip_text(&s), "test-model");
    }

    /// The wave keeps moving: `Cmd::Cancel` is fire-and-forget and the engine
    /// really is tearing down. A frozen wave under `interrupting` would read
    /// as hung, which is the opposite of the truth.
    #[test]
    fn the_wave_keeps_moving_while_an_interrupt_is_in_flight() {
        let mut s = State::test_default();
        s.interrupt_sent = true;
        s.phase = Phase::Streaming { ticks: 0, chars: 0 };
        let a = snake(&s.phase, 0);
        let b = snake(&s.phase, TICK_HZ / 2);
        assert_ne!(a, b, "the wave froze under an interrupt");
    }

    #[test]
    fn a_tool_call_past_a_gigabyte_is_counted_in_gigabytes() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 3 * TICK_HZ };
        s.tool_input = Some(crate::app::ToolInputProgress {
            calls: 1,
            bytes: 3 * 1024 * 1024 * 1024,
        });
        assert_eq!(strip_text(&s), "preparing 1 call · 3.0 GB · 3s");
    }

    /// 0061 T19: the only honest thing a surface can say when nothing has
    /// arrived. Ten seconds is short enough to catch a stalled connect and
    /// long enough that an ordinary think never trips it.
    /// 0062 T3: a streaming tool call is not thinking, and it is not quiet.
    #[test]
    fn the_phase_text_says_preparing_while_a_tool_call_streams() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 3 * TICK_HZ };
        s.tool_input = Some(crate::app::ToolInputProgress {
            calls: 1,
            bytes: 4_300,
        });
        assert_eq!(strip_text(&s), "preparing 1 call · 4.2 KB · 3s");
        s.tool_input = Some(crate::app::ToolInputProgress {
            calls: 2,
            bytes: 512,
        });
        assert_eq!(strip_text(&s), "preparing 2 calls · 512 B · 3s");
    }

    #[test]
    fn the_phase_text_says_quiet_after_ten_silent_seconds() {
        let mut s = State::test_default();
        s.since_frame = 12 * TICK_HZ;
        s.phase = Phase::Sampling {
            ticks: 12 * TICK_HZ,
        };
        assert_eq!(strip_text(&s), "thinking · 12s · quiet 12s");
        s.phase = Phase::Streaming {
            ticks: 12 * TICK_HZ,
            chars: 200,
        };
        assert_eq!(strip_text(&s), "writing · ~50 tok · 12s · quiet 12s");
        s.phase = Phase::Tool {
            name: "bash".into(),
            ticks: 12 * TICK_HZ,
        };
        assert_eq!(strip_text(&s), "bash · 12s · quiet 12s");

        // Nine seconds is not a stall.
        s.since_frame = 9 * TICK_HZ;
        assert_eq!(strip_text(&s), "bash · 12s");

        // Waiting on you is not the engine being quiet.
        s.since_frame = 12 * TICK_HZ;
        s.modals.push_back(Modal::Question(QuestionModal {
            req_id: 1,
            header: String::new(),
            prompt: String::new(),
            options: Vec::new(),
            input: String::new(),
            selected: 0,
            turn_bound: true,
            shown_ms: 0,
        }));
        assert_eq!(strip_text(&s), "waiting on you");
    }

    /// 0071 T2: a minute of silence is a stall, named with the retry the
    /// engine will take when the server said what it is.
    #[test]
    fn the_strip_escalates_quiet_to_stalled_at_sixty_seconds() {
        let mut s = State::test_default();
        s.phase = Phase::Streaming {
            ticks: 60 * TICK_HZ,
            chars: 0,
        };
        s.since_frame = 59 * TICK_HZ;
        assert!(strip_text(&s).ends_with("quiet 59s"), "{}", strip_text(&s));
        s.since_frame = 60 * TICK_HZ;
        assert!(
            strip_text(&s).ends_with("stalled 60s"),
            "{}",
            strip_text(&s)
        );
        s.stream_idle_secs = Some(90);
        assert!(
            strip_text(&s).ends_with("stalled 60s · retry at 90s"),
            "{}",
            strip_text(&s)
        );
        let seg = strip_segments(&s)
            .into_iter()
            .find(|g| g.text.starts_with("stalled"))
            .expect("the stalled segment");
        assert_eq!(seg.tone, Tone::Blocked);
        assert_eq!(seg.rank, KEEP, "it never drops");
    }

    #[test]
    fn a_reply_that_has_not_started_promises_no_retry() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling {
            ticks: 300 * TICK_HZ,
        };
        s.stream_idle_secs = Some(90);
        s.since_frame = 300 * TICK_HZ;
        assert_eq!(
            strip_text(&s),
            "thinking · 300s · waiting on the model 300s"
        );
        s.phase = Phase::Tool {
            ticks: 300 * TICK_HZ,
            name: "bash".into(),
        };
        assert!(!strip_text(&s).contains("retry at"), "{}", strip_text(&s));
    }

    /// It is a claim about the engine, not a decoration on the phase — so it
    /// keeps its own segment, never folds, and never drops.
    #[test]
    fn quiet_is_a_blocked_segment_that_never_drops() {
        let mut s = State::test_default();
        s.phase = Phase::Sampling { ticks: 0 };
        s.since_frame = QUIET_AFTER;
        let seg = strip_segments(&s)
            .into_iter()
            .find(|g| g.text.starts_with("quiet"))
            .expect("the quiet segment");
        assert_eq!(seg.tone, Tone::Blocked);
        assert_eq!(seg.rank, KEEP);
        assert_eq!(seg.short, None);
    }

    /// Ranks are the drop order the view folds and drops by: the todo label
    /// folds to its count first, usage detail goes before the model name,
    /// and the phase text never goes.
    #[test]
    fn segments_carry_their_fold_forms_and_ranks() {
        let mut s = State::test_default();
        s.usage_line = Some("1 in · 2 out".into());
        s.todos = vec![todo("wire", TodoStatus::InProgress, Some("wiring"))];
        s.goal = Some("done".into());
        let segs = strip_segments(&s);
        let ranks: Vec<(&str, Option<&str>, u8, Tone)> = segs
            .iter()
            .map(|g| (g.text.as_str(), g.short.as_deref(), g.rank, g.tone))
            .collect();
        assert_eq!(
            ranks,
            vec![
                ("test-model", None, RANK_MODEL, Tone::Plain),
                ("1 in · 2 out", None, RANK_USAGE, Tone::Plain),
                ("0/1 wiring", Some("0/1"), RANK_TODO, Tone::Plain),
                ("◎ /goal active · 0m", Some("◎ 0m"), RANK_GOAL, Tone::Plain),
            ]
        );
        s.phase = Phase::Tool {
            name: "bash".into(),
            ticks: 0,
        };
        assert_eq!(strip_segments(&s)[0].rank, KEEP, "the phase never drops");
    }

    /// 0061 T26: `goal_stalled` was stored and never drawn — the strip said
    /// `/goal active` for a loop that had stopped advancing.
    #[test]
    fn a_stalled_goal_reads_paused_on_the_strip() {
        let mut s = State::new(true, "m".into());
        s.goal = Some("all tests pass".into());
        s.goal_ticks = 3 * 60 * TICK_HZ;
        s.goal_stalled = true;
        assert_eq!(strip_text(&s), "m · ◎ /goal paused · 3m");
        let seg = strip_segments(&s).pop().expect("the goal segment");
        assert_eq!(seg.short.as_deref(), Some("◎ paused"));
    }

    /// An evaluation in flight is what the human is waiting on, so it outranks
    /// both of the other two.
    #[test]
    fn an_evaluating_goal_outranks_paused() {
        let mut s = State::new(true, "m".into());
        s.goal = Some("all tests pass".into());
        s.goal_ticks = 3 * 60 * TICK_HZ;
        s.goal_stalled = true;
        s.goal_evaluating = true;
        assert_eq!(strip_text(&s), "m · ◎ evaluating · 3m");
        let seg = strip_segments(&s).pop().expect("the goal segment");
        assert_eq!(seg.short.as_deref(), Some("◎ eval…"));
    }

    /// 0034: an active goal rides the strip as its own suffix — after the
    /// todo summary when both are present — with minutes off its own clock.
    #[test]
    fn the_goal_suffix_rides_the_strip_with_minutes() {
        let mut s = State::new(true, "m".into());
        s.goal = Some("all tests pass".into());
        assert_eq!(strip_text(&s), "m · ◎ /goal active · 0m");
        s.goal_ticks = 3 * 60 * TICK_HZ;
        assert_eq!(strip_text(&s), "m · ◎ /goal active · 3m");
        s.todos = vec![todo("wire the gate", TodoStatus::Pending, None)];
        assert_eq!(strip_text(&s), "m · 0/1 todos · ◎ /goal active · 3m");
        s.goal = None;
        assert_eq!(strip_text(&s), "m · 0/1 todos", "no goal, no suffix");
    }
}
