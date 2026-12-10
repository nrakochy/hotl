use hotl_platform::now_ms;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use hotl_store::retention::RetentionPolicy;
use hotl_store::Masker;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DAY_MS: u64 = 86_400_000;
const FULL_SCAN_EVERY_MS: u64 = 7 * DAY_MS;
const STOPPED_LOG_KEPT_MS: u64 = 7 * DAY_MS;
const STARTING_RUN_KEPT_MS: u64 = 60_000;
const STATE_FILE: &str = "housekeeping.json";

#[derive(Debug, Clone)]
pub(crate) struct Dirs {
    pub data: PathBuf,
    pub sessions: PathBuf,
    pub run: PathBuf,
}

impl Dirs {
    pub(crate) fn of_process() -> Self {
        let data = crate::agent::paths::data_dir();
        Self {
            sessions: data.join("sessions"),
            run: crate::run_status::run_dir(),
            data,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    pruned_at_ms: u64,
    audited_at_ms: u64,
    full_audit_at_ms: u64,
    secret_names_hash: String,
    audit_hits: Vec<PathBuf>,
    audit_first: Option<PathBuf>,
}

struct Inputs {
    masker: Masker,
    names_hash: String,
    retention: RetentionPolicy,
    current_log: PathBuf,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Outcome {
    pruned: bool,
    files_opened: usize,
}

pub(crate) fn start(
    dirs: Dirs,
    current_log: PathBuf,
    retention: RetentionPolicy,
    masker: Masker,
) -> Option<String> {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.set(()).ok()?;
    let warning = warning(&read_state(&dirs.data));
    std::thread::spawn(move || {
        let inputs = Inputs {
            masker,
            names_hash: names_hash(secret_names()),
            retention,
            current_log,
        };
        run(&dirs, &inputs, now_ms(), &|id| {
            use hotl_platform::Ipc as _;
            hotl_platform::IPC.liveness(id) != hotl_platform::Liveness::Dead
        });
    });
    warning
}

fn warning(state: &State) -> Option<String> {
    let first = state.audit_first.as_ref()?;
    if state.audit_hits.is_empty() {
        return None;
    }
    Some(format!(
        "WARNING — {} earlier session log(s) contain values that are now secrets \
         (written before masking could apply). Rotate those secrets. First: {}",
        state.audit_hits.len(),
        first.display()
    ))
}

fn run(dirs: &Dirs, inputs: &Inputs, now: u64, is_live: &dyn Fn(&str) -> bool) -> Outcome {
    let mut state = read_state(&dirs.data);
    let mut outcome = Outcome::default();
    if !inputs.retention.is_noop() && due(state.pruned_at_ms, now) {
        let report = hotl_store::retention::gc(&dirs.data, &inputs.retention, false);
        if report.failed.is_empty() {
            state.pruned_at_ms = now;
        }
        outcome.pruned = true;
    }
    sweep_dead_runs(&dirs.run, now, is_live);
    let names_changed = state.secret_names_hash != inputs.names_hash;
    if !names_changed && !due(state.audited_at_ms, now) {
        write_state(&dirs.data, &state);
        return outcome;
    }
    let full = names_changed || now.saturating_sub(state.full_audit_at_ms) >= FULL_SCAN_EVERY_MS;
    let since = (!full).then_some(state.audited_at_ms);
    let scan = scan_logs(&dirs.sessions, &inputs.masker, since, &inputs.current_log);
    outcome.files_opened = scan.files_opened;
    let mut hits: BTreeSet<PathBuf> = if full {
        BTreeSet::new()
    } else {
        std::mem::take(&mut state.audit_hits)
            .into_iter()
            .filter(|p| p.exists())
            .collect()
    };
    hits.extend(scan.hits);
    hits.remove(&inputs.current_log);
    state.audit_hits = hits.into_iter().collect();
    state.audit_first = state.audit_hits.first().cloned();
    state.audited_at_ms = now;
    if full {
        state.full_audit_at_ms = now;
        state.secret_names_hash = inputs.names_hash.clone();
    }
    write_state(&dirs.data, &state);
    outcome
}

fn due(last_ms: u64, now: u64) -> bool {
    last_ms == 0 || now < last_ms || now - last_ms >= DAY_MS
}

fn sweep_dead_runs(run: &Path, now: u64, is_live: &dyn Fn(&str) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(run) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((id, is_log)) = run_id(name) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let kept = match is_log {
            true => STOPPED_LOG_KEPT_MS,
            false => STARTING_RUN_KEPT_MS,
        };
        if now.saturating_sub(modified_ms(&meta)) < kept {
            continue;
        }
        if !is_live(id) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn run_id(name: &str) -> Option<(&str, bool)> {
    for suffix in [".sock", ".token", ".status.json"] {
        if let Some(id) = name.strip_suffix(suffix) {
            return Some((id, false));
        }
    }
    name.strip_suffix(".log").map(|id| (id, true))
}

struct Scan {
    hits: Vec<PathBuf>,
    files_opened: usize,
}

fn scan_logs(sessions: &Path, masker: &Masker, since: Option<u64>, current_log: &Path) -> Scan {
    let mut scan = Scan {
        hits: Vec::new(),
        files_opened: 0,
    };
    let Ok(entries) = std::fs::read_dir(sessions) else {
        return scan;
    };
    let newer = |meta: &std::fs::Metadata| since.is_none_or(|s| modified_ms(meta) >= s);
    let mut hits = BTreeSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() && name.ends_with(".jsonl") {
            if path == current_log || !newer(&meta) {
                continue;
            }
            scan.files_opened += 1;
            if log_holds_a_secret(&path, masker) {
                hits.insert(path);
            }
        } else if let Some(stem) = name.strip_suffix(".blobs").filter(|_| meta.is_dir()) {
            let log = sessions.join(format!("{stem}.jsonl"));
            if log == current_log {
                continue;
            }
            let Ok(blobs) = std::fs::read_dir(&path) else {
                continue;
            };
            for blob in blobs.flatten() {
                let blob_path = blob.path();
                let is_text = blob_path.extension().is_some_and(|x| x == "txt");
                let Ok(blob_meta) = blob.metadata() else {
                    continue;
                };
                if !is_text || !blob_meta.is_file() || !newer(&blob_meta) || hits.contains(&log) {
                    continue;
                }
                scan.files_opened += 1;
                if blob_holds_a_secret(&blob_path, masker) {
                    hits.insert(log.clone());
                }
            }
        }
    }
    scan.hits = hits.into_iter().collect();
    scan
}

fn log_holds_a_secret(path: &Path, masker: &Masker) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {
                if masker.contains_secret(&String::from_utf8_lossy(&line)) {
                    return true;
                }
            }
        }
    }
}

fn blob_holds_a_secret(path: &Path, masker: &Masker) -> bool {
    let mut bytes = Vec::new();
    match std::fs::File::open(path).and_then(|mut f| f.read_to_end(&mut bytes)) {
        Ok(_) => masker.contains_secret(&String::from_utf8_lossy(&bytes)),
        Err(_) => false,
    }
}

fn secret_names() -> Vec<String> {
    std::env::vars()
        .filter(|(name, value)| !value.is_empty() && hotl_store::is_secret_name(name))
        .map(|(name, _)| name)
        .collect()
}

fn names_hash(names: Vec<String>) -> String {
    let names: BTreeSet<String> = names.into_iter().collect();
    let mut hash = Sha256::new();
    for name in names {
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn read_state(data: &Path) -> State {
    std::fs::read(data.join(STATE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_state(data: &Path, state: &State) {
    use hotl_platform::PrivateFs as _;
    if hotl_platform::PRIVATE_FS.create_dir_all(data).is_err() {
        return;
    }
    let Ok(body) = serde_json::to_vec(state) else {
        return;
    };
    let _ = hotl_platform::atomic_write(
        &data.join(STATE_FILE),
        &body,
        hotl_platform::AtomicOptions::default(),
    );
}

fn modified_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000_000;
    const HOUR_MS: u64 = 3_600_000;

    fn dirs(root: &Path) -> Dirs {
        Dirs {
            data: root.to_path_buf(),
            sessions: root.join("sessions"),
            run: root.join("run"),
        }
    }

    fn inputs(masker: Masker, names: &[&str], retention: RetentionPolicy) -> Inputs {
        Inputs {
            masker,
            names_hash: names_hash(names.iter().map(|n| n.to_string()).collect()),
            retention,
            current_log: PathBuf::from("/nowhere/current.jsonl"),
        }
    }

    fn no_policy() -> RetentionPolicy {
        RetentionPolicy {
            max_age: None,
            max_sessions: None,
        }
    }

    fn nobody_live(_: &str) -> bool {
        false
    }

    fn write_at(path: &Path, text: &str, mtime_ms: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms))
            .unwrap();
    }

    fn closed_session(sessions: &Path) -> PathBuf {
        let log = hotl_store::SessionLog::create(sessions, "m", None, Masker::empty(), 0).unwrap();
        log.path().to_path_buf()
    }

    #[test]
    fn saving_the_state_removes_a_temp_file_a_dead_process_left_and_leaves_no_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let stale = format!(".{STATE_FILE}.4000000000.0a.tmp");
        std::fs::write(dir.path().join(&stale), "x").unwrap();
        write_state(dir.path(), &State::default());
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec![STATE_FILE.to_string()]);
    }

    #[test]
    fn the_prune_runs_at_most_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        let policy = RetentionPolicy {
            max_age: None,
            max_sessions: Some(0),
        };
        let first = closed_session(&d.sessions);
        let i = inputs(Masker::empty(), &[], policy);
        assert!(run(&d, &i, T0, &nobody_live).pruned);
        assert!(!first.exists(), "the first run prunes");

        let second = closed_session(&d.sessions);
        assert!(!run(&d, &i, T0 + HOUR_MS, &nobody_live).pruned);
        assert!(second.exists(), "an hour later nothing is pruned");

        assert!(run(&d, &i, T0 + 25 * HOUR_MS, &nobody_live).pruned);
        assert!(!second.exists(), "a day later the prune runs again");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_prune_is_tried_again_at_the_next_start() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        let policy = RetentionPolicy {
            max_age: None,
            max_sessions: Some(0),
        };
        let first = closed_session(&d.sessions);
        let i = inputs(Masker::empty(), &[], policy);
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        std::fs::set_permissions(&d.sessions, std::fs::Permissions::from_mode(0o555)).unwrap();
        let sealed = Restore(d.sessions.clone());
        run(&d, &i, T0, &nobody_live);
        drop(sealed);
        assert!(first.exists(), "the sealed folder kept the log");

        assert!(run(&d, &i, T0 + HOUR_MS, &nobody_live).pruned);
        assert!(!first.exists(), "the next start prunes again");
    }

    #[test]
    fn no_retention_policy_never_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        let kept = closed_session(&d.sessions);
        let i = inputs(Masker::empty(), &[], no_policy());
        assert!(!run(&d, &i, T0, &nobody_live).pruned);
        assert!(kept.exists());
    }

    #[test]
    fn the_secrets_check_reads_only_logs_newer_than_the_last_scan() {
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        write_at(&d.sessions.join("a.jsonl"), "{\"t\":\"one\"}\n", T0);
        write_at(&d.sessions.join("b.jsonl"), "{\"t\":\"two\"}\n", T0);
        write_at(&d.sessions.join("b.blobs").join("c1.txt"), "out", T0);
        let i = inputs(
            Masker::empty().with_value("MY_API_KEY", "value-of-the-key-1"),
            &["MY_API_KEY"],
            no_policy(),
        );
        assert_eq!(run(&d, &i, T0 + 1_000, &nobody_live).files_opened, 3);

        write_at(
            &d.sessions.join("c.jsonl"),
            "{\"t\":\"three\"}\n",
            T0 + 2_000,
        );
        assert_eq!(
            run(&d, &i, T0 + 1_000 + DAY_MS, &nobody_live).files_opened,
            1,
            "only the log written since the last scan is read"
        );
        assert_eq!(
            run(&d, &i, T0 + 1_000 + 2 * DAY_MS, &nobody_live).files_opened,
            0
        );
        assert_eq!(
            run(
                &d,
                &i,
                T0 + 1_000 + DAY_MS + FULL_SCAN_EVERY_MS,
                &nobody_live
            )
            .files_opened,
            4,
            "a week on, everything is read again"
        );
    }

    #[test]
    fn the_secrets_check_runs_at_most_once_a_day_unless_a_secret_name_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        write_at(&d.sessions.join("a.jsonl"), "{\"t\":\"one\"}\n", T0);
        let i = inputs(
            Masker::empty().with_value("MY_API_KEY", "value-of-the-key-1"),
            &["MY_API_KEY"],
            no_policy(),
        );
        assert_eq!(run(&d, &i, T0 + 1_000, &nobody_live).files_opened, 1);
        write_at(&d.sessions.join("b.jsonl"), "{\"t\":\"two\"}\n", T0 + 2_000);
        assert_eq!(
            run(&d, &i, T0 + HOUR_MS, &nobody_live).files_opened,
            0,
            "a second start inside a day does not check"
        );
        assert_eq!(
            run(&d, &i, T0 + 25 * HOUR_MS, &nobody_live).files_opened,
            1,
            "a day later the log written since the last check is read"
        );
        let more = inputs(
            Masker::empty()
                .with_value("MY_API_KEY", "value-of-the-key-1")
                .with_value("NEW_TOKEN", "value-of-the-new-1"),
            &["MY_API_KEY", "NEW_TOKEN"],
            no_policy(),
        );
        assert_eq!(
            run(&d, &more, T0 + 26 * HOUR_MS, &nobody_live).files_opened,
            2,
            "a new secret name checks at once, every log"
        );
        run(&d, &more, T0, &nobody_live);
        assert_eq!(
            read_state(&d.data).audited_at_ms,
            T0,
            "a clock set back does not stop the check for good"
        );
    }

    #[test]
    fn a_new_secret_variable_name_forces_a_full_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        let leaky = d.sessions.join("a.jsonl");
        write_at(&leaky, "{\"t\":\"typed later-secret-77 here\"}\n", T0);
        write_at(&d.sessions.join("b.jsonl"), "{\"t\":\"clean\"}\n", T0);
        let before = inputs(
            Masker::empty().with_value("FIRST_TOKEN", "first-secret-11"),
            &["FIRST_TOKEN"],
            no_policy(),
        );
        assert_eq!(run(&d, &before, T0 + 1_000, &nobody_live).files_opened, 2);
        assert_eq!(run(&d, &before, T0 + 2_000, &nobody_live).files_opened, 0);
        assert_eq!(warning(&read_state(&d.data)), None);

        let after = inputs(
            Masker::empty()
                .with_value("FIRST_TOKEN", "first-secret-11")
                .with_value("LATER_TOKEN", "later-secret-77"),
            &["FIRST_TOKEN", "LATER_TOKEN"],
            no_policy(),
        );
        assert_eq!(run(&d, &after, T0 + 3_000, &nobody_live).files_opened, 2);
        assert_eq!(
            warning(&read_state(&d.data)),
            Some(format!(
                "WARNING — 1 earlier session log(s) contain values that are now secrets \
                 (written before masking could apply). Rotate those secrets. First: {}",
                leaky.display()
            ))
        );

        assert_eq!(run(&d, &before, T0 + 4_000, &nobody_live).files_opened, 2);
        assert_eq!(
            warning(&read_state(&d.data)),
            None,
            "a scan that finds nothing clears the warning"
        );
    }

    #[test]
    fn the_state_file_holds_no_secret_value() {
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        let secret = "super-secret-value-42";
        write_at(
            &d.sessions.join("a.jsonl"),
            &format!("{{\"t\":\"{secret}\"}}\n"),
            T0,
        );
        let i = inputs(
            Masker::empty().with_value("MY_API_KEY", secret),
            &["MY_API_KEY"],
            no_policy(),
        );
        run(&d, &i, T0 + 1_000, &nobody_live);
        let text = std::fs::read_to_string(d.data.join(STATE_FILE)).unwrap();
        assert!(text.contains("a.jsonl"), "{text}");
        let value_hash: String = Sha256::digest(secret.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains(&value_hash), "{text}");
        assert!(
            text.contains(&names_hash(vec!["MY_API_KEY".into()])),
            "{text}"
        );
    }

    #[test]
    fn a_stopped_runs_week_old_log_is_swept_and_a_live_runs_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        let old = T0 - 8 * DAY_MS;
        for name in [
            "bg-dead.log",
            "bg-dead.sock",
            "bg-dead.token",
            "bg-dead.status.json",
            "bg-live.log",
            "bg-live.token",
            "bg-fresh.log",
        ] {
            let at = if name == "bg-fresh.log" {
                T0 - DAY_MS
            } else {
                old
            };
            write_at(&run_dir.join(name), "x", at);
        }
        let is_live = |id: &str| id == "bg-live";
        assert_eq!(sweep_dead_runs(&run_dir, T0, &is_live), 4);
        for gone in [
            "bg-dead.log",
            "bg-dead.sock",
            "bg-dead.token",
            "bg-dead.status.json",
        ] {
            assert!(!run_dir.join(gone).exists(), "{gone}");
        }
        for kept in ["bg-live.log", "bg-live.token", "bg-fresh.log"] {
            assert!(run_dir.join(kept).exists(), "{kept}");
        }
    }

    #[test]
    fn a_starting_session_s_fresh_files_are_not_swept() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        for name in ["bg-new.sock", "bg-new.token", "bg-new.status.json"] {
            write_at(&run_dir.join(name), "x", T0 - 1_000);
        }
        assert_eq!(sweep_dead_runs(&run_dir, T0, &nobody_live), 0);
        for kept in ["bg-new.sock", "bg-new.token", "bg-new.status.json"] {
            assert!(run_dir.join(kept).exists(), "{kept}");
        }
        assert_eq!(
            sweep_dead_runs(&run_dir, T0 + STARTING_RUN_KEPT_MS, &nobody_live),
            3
        );
    }

    #[test]
    fn the_dead_run_sweep_runs_with_no_retention_policy() {
        let dir = tempfile::tempdir().unwrap();
        let d = dirs(dir.path());
        write_at(&d.run.join("bg-gone.token"), "x", T0 - HOUR_MS);
        run(
            &d,
            &inputs(Masker::empty(), &[], no_policy()),
            T0,
            &nobody_live,
        );
        assert!(!d.run.join("bg-gone.token").exists());
    }

    #[test]
    fn run_ids_are_read_from_each_kind_of_file() {
        assert_eq!(run_id("bg-a1.sock"), Some(("bg-a1", false)));
        assert_eq!(run_id("bg-a1.token"), Some(("bg-a1", false)));
        assert_eq!(run_id("bg-a1.status.json"), Some(("bg-a1", false)));
        assert_eq!(run_id("bg-a1.log"), Some(("bg-a1", true)));
        assert_eq!(run_id("bg-a1.status.json.tmp"), None);
    }
}
