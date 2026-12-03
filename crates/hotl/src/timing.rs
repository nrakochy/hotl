use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub(crate) enum Count {
    ConfigLoads,
    Subprocesses,
    Fsyncs,
}

struct Timing {
    on: AtomicBool,
    start: OnceLock<Instant>,
    marks: Mutex<Vec<(&'static str, Duration)>>,
    counts: [AtomicU64; 3],
}

impl Timing {
    const fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            start: OnceLock::new(),
            marks: Mutex::new(Vec::new()),
            counts: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
        }
    }

    fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    fn switch_on(&self, start: Instant) {
        let _ = self.start.set(start);
        self.on.store(true, Ordering::SeqCst);
    }

    fn mark_at(&self, name: &'static str, at: Instant) {
        if !self.on() {
            return;
        }
        let Some(start) = self.start.get() else {
            return;
        };
        let mut marks = self.marks.lock().unwrap_or_else(|e| e.into_inner());
        if marks.iter().all(|(n, _)| *n != name) {
            marks.push((name, at.saturating_duration_since(*start)));
        }
    }

    fn add(&self, count: Count, n: u64) {
        if self.on() {
            self.counts[count as usize].fetch_add(n, Ordering::SeqCst);
        }
    }

    fn text(&self) -> Option<String> {
        if !self.on() {
            return None;
        }
        let mut marks = self.marks.lock().unwrap_or_else(|e| e.into_inner()).clone();
        marks.sort_by_key(|(_, at)| *at);
        let mut out = String::from("hotl: start-up timing (ms since process start)\n");
        let mut previous = Duration::ZERO;
        for (name, at) in marks {
            out.push_str(&format!(
                "  {name}  {}  (+{})\n",
                ms(at),
                ms(at.saturating_sub(previous))
            ));
            previous = at;
        }
        let count = |c: Count| self.counts[c as usize].load(Ordering::SeqCst);
        out.push_str(&format!(
            "  counts: config loads {}, subprocesses {}, fsyncs {}\n",
            count(Count::ConfigLoads),
            count(Count::Subprocesses),
            count(Count::Fsyncs)
        ));
        Some(out)
    }
}

fn ms(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64() * 1000.0)
}

static TIMING: Timing = Timing::new();

pub(crate) fn start_from_env() {
    if std::env::var("HOTL_TIMING").as_deref() == Ok("1") {
        switch_on();
    }
}

pub(crate) fn switch_on() {
    TIMING.switch_on(Instant::now());
}

pub(crate) fn mark(name: &'static str) {
    if TIMING.on() {
        TIMING.mark_at(name, Instant::now());
    }
}

pub(crate) fn add(count: Count, n: u64) {
    TIMING.add(count, n);
}

pub(crate) fn text() -> Option<String> {
    TIMING.text()
}

pub(crate) fn report() {
    if let Some(text) = text() {
        eprint!("{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_print_in_order_with_deltas() {
        let t = Timing::new();
        let start = Instant::now();
        t.switch_on(start);
        t.mark_at("config", start + Duration::from_micros(5_500));
        t.mark_at("args", start + Duration::from_millis(2));
        t.mark_at("runtime", start + Duration::from_micros(12_300));
        t.mark_at("config", start + Duration::from_millis(30));
        t.add(Count::ConfigLoads, 3);
        t.add(Count::Subprocesses, 1);
        t.add(Count::Subprocesses, 4);
        t.add(Count::Fsyncs, 9);
        assert_eq!(
            t.text().unwrap(),
            "hotl: start-up timing (ms since process start)\n\
             \x20 args  2.0  (+2.0)\n\
             \x20 config  5.5  (+3.5)\n\
             \x20 runtime  12.3  (+6.8)\n\
             \x20 counts: config loads 3, subprocesses 5, fsyncs 9\n"
        );
    }

    #[test]
    fn nothing_is_printed_when_the_switch_is_off() {
        let t = Timing::new();
        let start = Instant::now();
        t.mark_at("args", start + Duration::from_millis(1));
        t.add(Count::ConfigLoads, 1);
        assert_eq!(t.text(), None);
        assert!(t.marks.lock().unwrap().is_empty());
        assert_eq!(
            t.counts[Count::ConfigLoads as usize].load(Ordering::SeqCst),
            0
        );
    }
}
