use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::{Entropy as _, PrivateFs as _, Writes};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtomicOptions {
    pub keep_permissions: bool,
}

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

struct Hooks {
    sync_file: fn(&std::fs::File) -> io::Result<()>,
    before_rename: fn(&Path) -> io::Result<()>,
    sync_dir: fn(&Path) -> io::Result<()>,
}

const REAL: Hooks = Hooks {
    sync_file: std::fs::File::sync_all,
    before_rename: |_| Ok(()),
    sync_dir,
};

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

fn write_with(path: &Path, bytes: &[u8], options: AtomicOptions, hooks: &Hooks) -> io::Result<()> {
    let tmp = temp_path(path)?;
    let kept = if options.keep_permissions {
        std::fs::metadata(path).ok().map(|m| m.permissions())
    } else {
        None
    };
    let written = (|| {
        let mut f = crate::PRIVATE_FS.create_file_new(&tmp, Writes::FromStart)?;
        f.write_all(bytes)?;
        (hooks.sync_file)(&f)?;
        drop(f);
        if let Some(permissions) = kept {
            std::fs::set_permissions(&tmp, permissions)?;
        }
        (hooks.before_rename)(&tmp)?;
        std::fs::rename(&tmp, path)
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
            sync_file: std::fs::File::sync_all,
            before_rename: |_| Err(io::Error::other("disk went away")),
            sync_dir,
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
            sync_file: std::fs::File::sync_all,
            before_rename: |_| Ok(()),
            sync_dir: |_| Err(io::Error::other("no folder sync here")),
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

    #[cfg(unix)]
    #[test]
    fn the_targets_permissions_are_kept_when_asked() {
        use std::os::unix::fs::PermissionsExt as _;
        let keep = AtomicOptions {
            keep_permissions: true,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        atomic_write(&path, b"a", keep).unwrap();
        assert_eq!(mode(&path), 0o600, "a new file starts owner-only");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        atomic_write(&path, b"b", keep).unwrap();
        assert_eq!(mode(&path), 0o640);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b");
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
