use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use hotl_platform::{PrivateFs as _, Writes};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Setting {
    Off,
    InDir(PathBuf),
    At(PathBuf),
}

const KEEP_FOR: Duration = Duration::from_secs(14 * 24 * 60 * 60);

static START_WARNING: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn take_start_warning() -> Option<String> {
    START_WARNING.lock().ok().and_then(|mut w| w.take())
}

pub(crate) fn describe(setting: &Setting) -> String {
    match setting {
        Setting::Off => "debug log: off".to_string(),
        Setting::InDir(dir) => format!(
            "debug log: on \u{2192} {}",
            dir.join("hotl-<time>-<pid>.jsonl").display()
        ),
        Setting::At(path) => format!("debug log: on \u{2192} {}", path.display()),
    }
}

pub(crate) fn file_name(now: SystemTime, pid: u32) -> String {
    let secs = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil_date(days as i64);
    format!(
        "hotl-{year:04}{month:02}{day:02}-{:02}{:02}{:02}-{pid}.jsonl",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

fn civil_date(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn remove_old_logs(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("hotl-") && name.ends_with(".jsonl")) {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|m| m.modified().ok())
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > KEEP_FOR);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn open_named(path: &Path) -> std::io::Result<File> {
    match hotl_platform::PRIVATE_FS.create_file_new(path, Writes::Append) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let file = std::fs::OpenOptions::new().append(true).open(path)?;
            if file.metadata()?.is_file() {
                hotl_platform::PRIVATE_FS.harden_existing(path)?;
            }
            Ok(file)
        }
        other => other,
    }
}

pub(crate) fn open(
    setting: &Setting,
    data_dir: &Path,
    now: SystemTime,
) -> Result<Option<(PathBuf, File)>, String> {
    let path = match setting {
        Setting::Off => return Ok(None),
        Setting::InDir(dir) => {
            hotl_platform::PRIVATE_FS
                .create_dir_all(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
            dir.join(file_name(now, std::process::id()))
        }
        Setting::At(path) => path.clone(),
    };
    remove_old_logs(&data_dir.join("logs"), now);
    let file = open_named(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some((path, file)))
}

pub(crate) fn start(
    env: Option<&str>,
    cfg: &crate::config::Config,
    data_dir: &Path,
) -> Option<PathBuf> {
    let setting = cfg.debug.log_setting(env, data_dir);
    match open(&setting, data_dir, SystemTime::now()) {
        Ok(None) => None,
        Ok(Some((path, file))) => {
            let masker = hotl_store::Masker::from_env();
            hotl_types::debug_log::install(file, Box::new(move |s| masker.apply(s)));
            Some(path)
        }
        Err(why) => {
            if let Ok(mut slot) = START_WARNING.lock() {
                *slot = Some(format!("debug log not started: {why}"));
            }
            None
        }
    }
}

const STALL_TICK: Duration = Duration::from_millis(20);
const STALL_LATE: Duration = Duration::from_millis(50);

pub(crate) async fn watch_stalls(name: &'static str) -> std::convert::Infallible {
    loop {
        let asleep = std::time::Instant::now();
        tokio::time::sleep(STALL_TICK).await;
        let late = asleep.elapsed().saturating_sub(STALL_TICK);
        if late > STALL_LATE {
            hotl_types::debug_log::record(hotl_types::debug_log::Kind::Stall, name, || {
                hotl_types::debug_log::Fields {
                    ms: Some(late.as_millis() as u64),
                    ..Default::default()
                }
            });
        }
    }
}

pub(crate) async fn run_watched<F: std::future::Future>(name: &'static str, work: F) -> F::Output {
    tokio::select! {
        biased;
        out = work => out,
        never = watch_stalls(name) => match never {},
    }
}

const WORKER_TICK: Duration = Duration::from_millis(10);

#[derive(Debug, Default)]
struct BusyClock {
    seen: Vec<Option<(u64, Instant, Instant)>>,
}

impl BusyClock {
    fn observe(&mut self, worker: usize, count: u64, now: Instant) -> Option<Duration> {
        if self.seen.len() <= worker {
            self.seen.resize(worker + 1, None);
        }
        let slot = &mut self.seen[worker];
        match slot {
            Some((last, _, latest)) if *last == count => {
                *latest = now;
                None
            }
            _ => {
                let (last, first, latest) = slot.replace((count, now, now))?;
                let busy = latest.saturating_duration_since(first);
                (last % 2 == 0 && busy > STALL_LATE).then_some(busy)
            }
        }
    }
}

pub(crate) struct WorkerWatch {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WorkerWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

pub(crate) fn watch_workers(
    metrics: tokio::runtime::RuntimeMetrics,
    prefix: &'static str,
) -> Option<WorkerWatch> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let names: Vec<String> = (0..metrics.num_workers())
        .map(|i| format!("{prefix}.{i}"))
        .collect();
    let thread = std::thread::Builder::new()
        .name("hotl-worker-watch".to_string())
        .spawn(move || {
            let mut clock = BusyClock::default();
            while !stopped.load(Ordering::Relaxed) {
                let now = Instant::now();
                for (i, name) in names.iter().enumerate() {
                    let count = metrics.worker_park_unpark_count(i);
                    if let Some(busy) = clock.observe(i, count, now) {
                        hotl_types::debug_log::record(
                            hotl_types::debug_log::Kind::Stall,
                            name,
                            || hotl_types::debug_log::Fields {
                                ms: Some(busy.as_millis() as u64),
                                ..Default::default()
                            },
                        );
                    }
                }
                std::thread::park_timeout(WORKER_TICK);
            }
        })
        .ok()?;
    Some(WorkerWatch {
        stop,
        thread: Some(thread),
    })
}

const FRAME_NOTE_EVERY: Duration = Duration::from_secs(10);
const FRAME_SLOW: Duration = Duration::from_millis(16);
const FRAME_VERY_SLOW: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub(crate) struct FrameTally {
    frames: u64,
    slowest: Duration,
    slow: u64,
    very_slow: u64,
}

impl FrameTally {
    pub(crate) fn add(&mut self, took: Duration) {
        self.frames += 1;
        self.slowest = self.slowest.max(took);
        self.slow += u64::from(took > FRAME_SLOW);
        self.very_slow += u64::from(took > FRAME_VERY_SLOW);
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "{} frames, slowest {} ms, {} over {} ms, {} over {} ms",
            self.frames,
            self.slowest.as_millis(),
            self.slow,
            FRAME_SLOW.as_millis(),
            self.very_slow,
            FRAME_VERY_SLOW.as_millis()
        )
    }
}

#[derive(Debug)]
pub(crate) struct FrameNotes {
    tally: FrameTally,
    since: Instant,
}

impl FrameNotes {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            tally: FrameTally::default(),
            since: now,
        }
    }

    pub(crate) fn drawn(&mut self, took: Duration, now: Instant) {
        if !hotl_types::debug_log::enabled() {
            return;
        }
        self.tally.add(took);
        if now.saturating_duration_since(self.since) >= FRAME_NOTE_EVERY {
            let tally = std::mem::take(&mut self.tally);
            hotl_types::debug_log::note("tui.frames", || tally.summary());
            self.since = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_held_runtime_thread_is_logged_as_a_stall() {
        use hotl_types::debug_log::{capture, captured, Kind};
        assert!(capture());
        let name = "runtime.for-the-stall-test";
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let watcher = tokio::spawn(watch_stalls(name));
            tokio::time::sleep(Duration::from_millis(60)).await;
            std::thread::sleep(Duration::from_millis(200));
            tokio::time::sleep(Duration::from_millis(60)).await;
            watcher.abort();
        });
        let stalls: Vec<u64> = captured(Kind::Stall, name)
            .iter()
            .filter_map(|r| r["ms"].as_u64())
            .collect();
        assert_eq!(
            stalls.iter().filter(|ms| **ms >= 150).count(),
            1,
            "{stalls:?}"
        );
    }

    fn stalls_named(name: &str) -> Vec<u64> {
        hotl_types::debug_log::captured(hotl_types::debug_log::Kind::Stall, name)
            .iter()
            .filter_map(|r| r["ms"].as_u64())
            .collect()
    }

    fn worker_stalls(prefix: &str, workers: usize) -> Vec<u64> {
        (0..workers)
            .flat_map(|i| stalls_named(&format!("{prefix}.{i}")))
            .collect()
    }

    async fn until_within(limit: Duration, mut seen: impl FnMut() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if seen() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        seen()
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_held_main_thread_is_logged_as_a_main_stall() {
        assert!(hotl_types::debug_log::capture());
        let name = "main.for-the-main-stall-test";
        let runtime = crate::build_runtime(crate::RuntimeShape::Workers(2), None).unwrap();
        let seen = runtime.block_on(run_watched(name, async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            std::thread::sleep(Duration::from_millis(200));
            until_within(Duration::from_secs(2), || {
                stalls_named(name).iter().any(|ms| *ms >= 150)
            })
            .await
        }));
        assert!(seen, "{:?}", stalls_named(name));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_held_worker_is_logged_as_a_worker_stall() {
        assert!(hotl_types::debug_log::capture());
        let prefix = "worker-for-the-held-worker-test";
        let runtime = crate::build_runtime(crate::RuntimeShape::Workers(2), None).unwrap();
        let watch = watch_workers(runtime.metrics(), prefix).expect("the watcher thread");
        let seen = runtime.block_on(async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            tokio::spawn(async { std::thread::sleep(Duration::from_millis(200)) })
                .await
                .unwrap();
            until_within(Duration::from_secs(2), || {
                worker_stalls(prefix, 2).iter().any(|ms| *ms >= 150)
            })
            .await
        });
        drop(watch);
        assert!(seen, "{:?}", worker_stalls(prefix, 2));
    }

    #[test]
    fn a_late_look_by_the_watcher_is_not_counted_as_a_busy_worker() {
        let start = Instant::now();
        let mut clock = BusyClock::default();
        assert_eq!(clock.observe(0, 2, start), None);
        assert_eq!(clock.observe(0, 3, start + Duration::from_millis(86)), None);
    }

    #[test]
    fn a_worker_seen_busy_across_looks_is_a_stall_for_the_time_it_was_seen() {
        let start = Instant::now();
        let mut clock = BusyClock::default();
        assert_eq!(clock.observe(0, 2, start), None);
        assert_eq!(clock.observe(0, 2, start + Duration::from_millis(40)), None);
        assert_eq!(
            clock.observe(0, 2, start + Duration::from_millis(100)),
            None
        );
        assert_eq!(
            clock.observe(0, 3, start + Duration::from_millis(110)),
            Some(Duration::from_millis(100))
        );
    }

    #[test]
    fn a_quiet_runtime_logs_no_stalls() {
        assert!(hotl_types::debug_log::capture());
        let prefix = "worker-for-the-quiet-test";
        let runtime = crate::build_runtime(crate::RuntimeShape::Workers(2), None).unwrap();
        let watch = watch_workers(runtime.metrics(), prefix).expect("the watcher thread");
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(500)).await });
        drop(watch);
        assert_eq!(worker_stalls(prefix, 2), Vec::<u64>::new());
    }

    #[test]
    fn the_frame_summary_counts_slow_frames() {
        let mut tally = FrameTally::default();
        for ms in [5, 20, 60] {
            tally.add(Duration::from_millis(ms));
        }
        assert_eq!(
            tally.summary(),
            "3 frames, slowest 60 ms, 2 over 16 ms, 1 over 50 ms"
        );
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn the_file_name_is_the_utc_time_and_the_pid() {
        assert_eq!(
            file_name(at(1_764_772_496), 4242),
            "hotl-20251203-143456-4242.jsonl"
        );
        assert_eq!(file_name(at(0), 1), "hotl-19700101-000000-1.jsonl");
        assert_eq!(
            file_name(at(951_782_400), 7),
            "hotl-20000229-000000-7.jsonl"
        );
    }

    #[test]
    fn off_opens_nothing() {
        let data = tempfile::tempdir().unwrap();
        assert!(open(&Setting::Off, data.path(), SystemTime::now())
            .unwrap()
            .is_none());
        assert!(!data.path().join("logs").exists());
    }

    #[test]
    fn old_logs_are_removed_when_a_log_is_opened() {
        let data = tempfile::tempdir().unwrap();
        let logs = data.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let now = SystemTime::now();
        let old = logs.join("hotl-20200101-000000-1.jsonl");
        let fresh = logs.join("hotl-20200101-000000-2.jsonl");
        let other = logs.join("notes.txt");
        for p in [&old, &fresh, &other] {
            std::fs::write(p, "x").unwrap();
            let f = std::fs::File::options().write(true).open(p).unwrap();
            let age = if p == &fresh { 13 } else { 15 };
            f.set_modified(now - Duration::from_secs(age * 24 * 60 * 60))
                .unwrap();
        }
        let (path, _file) = open(&Setting::InDir(logs.clone()), data.path(), now)
            .unwrap()
            .unwrap();
        assert!(path.starts_with(&logs));
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(other.exists());
    }

    #[test]
    fn a_named_path_that_exists_is_appended_to() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("shared.jsonl");
        std::fs::write(&path, "first\n").unwrap();
        let (got, file) = open(&Setting::At(path.clone()), data.path(), SystemTime::now())
            .unwrap()
            .unwrap();
        assert_eq!(got, path);
        use std::io::Write as _;
        (&file).write_all(b"second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
    }

    #[test]
    fn a_path_that_cannot_be_opened_is_an_error_naming_it() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("missing").join("x.jsonl");
        let err = open(&Setting::At(path.clone()), data.path(), SystemTime::now()).unwrap_err();
        assert!(err.starts_with(&format!("{}: ", path.display())), "{err}");
    }

    #[test]
    fn hotl_log_env_creates_a_private_file_under_the_data_dir() {
        if !crate::testsupport::runs_in_its_own_process(
            module_path!(),
            "hotl_log_env_creates_a_private_file_under_the_data_dir",
        ) {
            return;
        }
        let data = crate::agent::paths::data_dir();
        let cfg = crate::config::Config::default();
        assert!(!hotl_types::debug_log::enabled());
        let path = start(Some("1"), &cfg, &data).expect("a log file");
        assert!(take_start_warning().is_none());
        assert_eq!(path.parent().unwrap(), data.join("logs"));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("hotl-") && name.ends_with(&format!("-{}.jsonl", std::process::id())),
            "{name}"
        );
        assert!(hotl_types::debug_log::enabled());
        let access = hotl_platform::PRIVATE_FS.effective_access(&path).unwrap();
        assert!(access.owner_only, "{:?}", access.other_readers);
        hotl_types::debug_log::note("test.note", || "hello".to_string());
        let text = std::fs::read_to_string(&path).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.trim_end()).unwrap();
        assert_eq!(line["kind"], "note");
        assert_eq!(line["detail"], "hello");
    }

    #[test]
    fn a_log_that_cannot_open_leaves_a_start_up_warning() {
        if !crate::testsupport::runs_in_its_own_process(
            module_path!(),
            "a_log_that_cannot_open_leaves_a_start_up_warning",
        ) {
            return;
        }
        let data = crate::agent::paths::data_dir();
        let path = data.join("missing").join("x.jsonl");
        let cfg = crate::config::Config::default();
        assert!(start(Some(path.to_str().unwrap()), &cfg, &data).is_none());
        assert!(!hotl_types::debug_log::enabled());
        let warning = take_start_warning().unwrap();
        assert!(
            warning.starts_with(&format!("debug log not started: {}: ", path.display())),
            "{warning}"
        );
        assert!(take_start_warning().is_none());
    }
}
