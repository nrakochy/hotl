use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Entropy as _, PrivateFs as _, Writes};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AtomicOptions {}

pub fn atomic_write(path: &Path, bytes: &[u8], options: AtomicOptions) -> io::Result<()> {
    write_with(path, bytes, options, &REAL)
}

pub fn temp_owner(target: &Path, candidate: &str) -> Option<u32> {
    let name = target.file_name()?.to_str()?;
    let middle = candidate
        .strip_prefix('.')?
        .strip_prefix(name)?
        .strip_prefix('.')?
        .strip_suffix(".tmp")?;
    let (pid, tag) = middle.split_once('.')?;
    if tag.is_empty() || !tag.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    pid.parse().ok()
}

pub fn remove_stale_temps(target: &Path, alive: impl Fn(u32) -> bool) {
    let Some(dir) = target.parent() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| temp_owner(target, n)) else {
            continue;
        };
        if pid != std::process::id() && !alive(pid) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

struct Hooks {
    alive: fn(u32) -> bool,
    sync_file: fn(&std::fs::File) -> io::Result<()>,
    before_rename: fn(&Path) -> io::Result<()>,
    sync_dir: fn(&Path) -> io::Result<()>,
    rename: fn(&Path, &Path) -> io::Result<()>,
    busy: fn(&io::Error) -> bool,
    pause: fn(Duration),
}

const REAL: Hooks = Hooks {
    alive: crate::process::pid_alive,
    sync_file: std::fs::File::sync_all,
    before_rename: |_| Ok(()),
    sync_dir,
    rename: |from, to| std::fs::rename(from, to),
    busy: held_open_elsewhere,
    pause: wait_for_the_other_reader,
};

const RENAME_TRIES: u32 = 10;
const RENAME_PAUSE: Duration = Duration::from_millis(20);

fn held_open_elsewhere(e: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    cfg!(windows)
        && matches!(
            e.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        )
}

#[allow(clippy::disallowed_methods)]
fn wait_for_the_other_reader(pause: Duration) {
    std::thread::sleep(pause);
}

fn rename_retrying(from: &Path, to: &Path, hooks: &Hooks) -> io::Result<()> {
    let mut tries = 1;
    loop {
        match (hooks.rename)(from, to) {
            Err(e) if tries < RENAME_TRIES && (hooks.busy)(&e) => {
                (hooks.pause)(RENAME_PAUSE);
                tries += 1;
            }
            done => return done,
        }
    }
}

fn folder(path: &Path) -> PathBuf {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn temp_path(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} does not name a file", path.display()),
        )
    })?;
    let tag: [u8; 8] = crate::ENTROPY.token_bytes()?;
    let tag: String = tag.iter().map(|b| format!("{b:02x}")).collect();
    Ok(folder(path).join(format!(
        ".{}.{}.{tag}.tmp",
        name.to_string_lossy(),
        std::process::id()
    )))
}

fn write_with(path: &Path, bytes: &[u8], _options: AtomicOptions, hooks: &Hooks) -> io::Result<()> {
    let tmp = temp_path(path)?;
    remove_stale_temps(path, hooks.alive);
    let written = (|| {
        let mut f = crate::PRIVATE_FS.create_file_new(&tmp, Writes::FromStart)?;
        f.write_all(bytes)?;
        (hooks.sync_file)(&f)?;
        drop(f);
        (hooks.before_rename)(&tmp)?;
        rename_retrying(&tmp, path, hooks)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written?;
    let _ = (hooks.sync_dir)(&folder(path));
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temps_left(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect()
    }

    #[test]
    fn a_write_replaces_the_file_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "old and longer\n").unwrap();
        atomic_write(&path, b"new\n", AtomicOptions::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert!(temps_left(dir.path()).is_empty());
    }

    #[test]
    fn two_temp_names_for_one_target_differ_and_sit_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let first = temp_path(&path).unwrap();
        let second = temp_path(&path).unwrap();
        assert_ne!(first, second);
        assert_eq!(first.parent(), Some(dir.path()));
        assert_eq!(second.parent(), Some(dir.path()));
        let name = first.file_name().unwrap().to_str().unwrap();
        assert_eq!(temp_owner(&path, name), Some(std::process::id()));
    }

    #[test]
    fn two_writers_to_one_target_never_see_each_others_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.txt");
        let start = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    for n in 0..40 {
                        let body = format!("writer {i} pass {n}\n");
                        atomic_write(&path, body.as_bytes(), AtomicOptions::default())?;
                    }
                    Ok::<(), io::Error>(())
                })
            })
            .collect();
        for h in handles {
            let r = h.join().unwrap();
            assert!(r.is_ok(), "{r:?}");
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("writer ") && text.ends_with(" pass 39\n"),
            "{text:?}"
        );
        assert!(temps_left(dir.path()).is_empty());
    }

    #[test]
    fn a_failed_write_leaves_the_old_content_and_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "old\n").unwrap();
        let failing = Hooks {
            alive: |_| true,
            sync_file: std::fs::File::sync_all,
            before_rename: |_| Err(io::Error::other("disk went away")),
            sync_dir,
            ..REAL
        };
        let err = write_with(&path, b"new\n", AtomicOptions::default(), &failing).unwrap_err();
        assert_eq!(err.to_string(), "disk went away");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");
        assert!(temps_left(dir.path()).is_empty());
    }

    #[test]
    fn a_folder_sync_that_fails_after_the_rename_still_reports_the_write_done() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let no_sync = Hooks {
            alive: |_| true,
            sync_file: std::fs::File::sync_all,
            before_rename: |_| Ok(()),
            sync_dir: |_| Err(io::Error::other("no folder sync here")),
            ..REAL
        };
        write_with(&path, b"kept\n", AtomicOptions::default(), &no_sync).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
    }

    thread_local! {
        static STEPS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn step(what: String) {
        STEPS.with(|s| s.borrow_mut().push(what));
    }

    #[test]
    fn the_file_is_synced_before_the_rename_and_the_folder_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "old\n").unwrap();
        STEPS.with(|s| s.borrow_mut().clear());
        let counting = Hooks {
            alive: |_| true,
            sync_file: |f| {
                step("sync file".into());
                f.sync_all()
            },
            before_rename: |_| {
                step("rename".into());
                Ok(())
            },
            sync_dir: |d| {
                let renamed = temps_left(d).is_empty();
                step(format!("sync folder, renamed: {renamed}"));
                sync_dir(d)
            },
            ..REAL
        };
        write_with(&path, b"new\n", AtomicOptions::default(), &counting).unwrap();
        let steps = STEPS.with(|s| s.borrow().clone());
        assert_eq!(
            steps,
            ["sync file", "rename", "sync folder, renamed: true"],
            "{steps:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    }

    thread_local! {
        static BUSY_LEFT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        static PAUSES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn held_open() -> io::Error {
        io::Error::from_raw_os_error(32)
    }

    const BUSY_THEN_FREE: Hooks = Hooks {
        alive: |_| true,
        rename: |from, to| {
            if BUSY_LEFT.with(|b| b.replace(b.get().saturating_sub(1))) > 0 {
                return Err(held_open());
            }
            std::fs::rename(from, to)
        },
        busy: |e| e.raw_os_error() == Some(32),
        pause: |_| PAUSES.with(|p| p.set(p.get() + 1)),
        ..REAL
    };

    #[test]
    fn a_rename_the_target_s_other_reader_blocks_is_tried_again_until_it_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        std::fs::write(&path, "old\n").unwrap();
        BUSY_LEFT.with(|b| b.set(3));
        PAUSES.with(|p| p.set(0));
        write_with(&path, b"new\n", AtomicOptions::default(), &BUSY_THEN_FREE).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(PAUSES.with(std::cell::Cell::get), 3);
        assert!(temps_left(dir.path()).is_empty());
    }

    #[test]
    fn a_rename_that_stays_blocked_gives_up_after_a_bounded_number_of_tries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        std::fs::write(&path, "old\n").unwrap();
        BUSY_LEFT.with(|b| b.set(u32::MAX));
        PAUSES.with(|p| p.set(0));
        let err =
            write_with(&path, b"new\n", AtomicOptions::default(), &BUSY_THEN_FREE).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(32));
        assert_eq!(PAUSES.with(std::cell::Cell::get), RENAME_TRIES - 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");
        assert!(temps_left(dir.path()).is_empty());
    }

    #[test]
    fn only_a_windows_sharing_violation_or_access_denied_counts_as_the_target_held_open() {
        assert_eq!(held_open_elsewhere(&held_open()), cfg!(windows));
        assert_eq!(
            held_open_elsewhere(&io::Error::from_raw_os_error(5)),
            cfg!(windows)
        );
        assert!(!held_open_elsewhere(&io::Error::from(
            io::ErrorKind::NotFound
        )));
        assert!(!held_open_elsewhere(&io::Error::other("disk went away")));
    }

    fn left_in(dir: &Path) -> Vec<String> {
        let mut left: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        left
    }

    fn plant(dir: &Path, own: u32) -> Vec<String> {
        let names = [
            ".current.json.4001.0.tmp".to_string(),
            ".current.json.4002.7.tmp".to_string(),
            format!(".current.json.{own}.3.tmp"),
            ".current.md.4001.0.tmp".to_string(),
            "notes.tmp".to_string(),
        ];
        for name in &names {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let mut kept = vec![
            ".current.json.4002.7.tmp".to_string(),
            format!(".current.json.{own}.3.tmp"),
            ".current.md.4001.0.tmp".to_string(),
            "notes.tmp".to_string(),
        ];
        kept.sort();
        kept
    }

    #[test]
    fn remove_stale_temps_removes_only_temp_files_of_dead_processes_for_that_target() {
        let dir = tempfile::tempdir().unwrap();
        let kept = plant(dir.path(), std::process::id());
        remove_stale_temps(&dir.path().join("current.json"), |pid| pid == 4002);
        assert_eq!(left_in(dir.path()), kept);
    }

    #[test]
    fn a_write_removes_temp_files_a_dead_process_left_for_that_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.json");
        let mut kept = plant(dir.path(), std::process::id());
        let only_4002 = Hooks {
            alive: |pid| pid == 4002,
            ..REAL
        };
        write_with(&path, b"{}", AtomicOptions::default(), &only_4002).unwrap();
        kept.push("current.json".to_string());
        kept.sort();
        assert_eq!(left_in(dir.path()), kept);
    }

    #[test]
    fn a_path_that_names_no_file_is_refused() {
        let err = atomic_write(Path::new("/"), b"x", AtomicOptions::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn temp_owner_reads_only_names_this_module_makes_for_that_target() {
        let target = Path::new("/d/current.json");
        assert_eq!(temp_owner(target, ".current.json.4001.0.tmp"), Some(4001));
        assert_eq!(
            temp_owner(target, ".current.json.77.0a1b2c3d4e5f6071.tmp"),
            Some(77)
        );
        assert_eq!(temp_owner(target, ".current.md.4001.0.tmp"), None);
        assert_eq!(temp_owner(target, "current.json.4001.0.tmp"), None);
        assert_eq!(temp_owner(target, ".current.json.4001.zz.tmp"), None);
        assert_eq!(temp_owner(target, ".current.json.4001..tmp"), None);
        assert_eq!(temp_owner(target, "notes.tmp"), None);
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only_by_default_even_over_a_looser_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        atomic_write(&path, b"a", AtomicOptions::default()).unwrap();
        assert_eq!(mode(&path), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write(&path, b"b", AtomicOptions::default()).unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn the_file_is_private_on_every_platform() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        atomic_write(&path, b"a", AtomicOptions::default()).unwrap();
        let access = crate::PRIVATE_FS.effective_access(&path).unwrap();
        assert!(access.owner_only, "{:?}", access.other_readers);
    }
}
