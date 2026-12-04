//! The per-project memory file (0069): `<data>/memory/<project>/MEMORY.md`,
//! loaded under its own cap and the untrusted envelope like the per-user
//! file, and appended to one dated line at a time after the owner's yes.
//! Pure over a `&Path`: the project id and the data dir are passed in.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hotl_platform::{PrivateFs as _, Writes};
use hotl_types::{Item, SyntheticReason};

pub const MEMORY_FILE: &str = "MEMORY.md";

/// Hard cap on what a memory file may contribute to the context. Two files
/// (per user, per project) each get their own.
pub const MEMORY_BUDGET_BYTES: usize = 16 * 1024;

const NOTES_HEADING: &str = "## Notes";

/// The project file as a context item, or `None` when absent or blank. Same
/// clip and envelope as `load_memory`, with the project in the source.
pub fn load_project_memory(dir: &Path, project: &str) -> Option<(Item, Option<String>)> {
    let content = std::fs::read_to_string(dir.join(MEMORY_FILE)).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    let source = format!("memory/{project}/{MEMORY_FILE}");
    let (text, notice) = crate::envelope_capped(&source, &content, MEMORY_BUDGET_BYTES);
    Some((
        Item::User {
            text,
            synthetic: Some(SyntheticReason::Memory),
            images: Vec::new(),
        },
        notice,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntry {
    pub date: String,
    pub note: String,
}

/// The `- YYYY-MM-DD: note` bullets, in file order. Anything else — the
/// header, a hand-written paragraph, a bullet without a date — is skipped,
/// never an error: the owner may edit the file by hand.
pub fn entries(dir: &Path) -> Vec<MemoryEntry> {
    let Ok(text) = std::fs::read_to_string(dir.join(MEMORY_FILE)) else {
        return Vec::new();
    };
    text.lines().filter_map(parse_bullet).collect()
}

fn parse_bullet(line: &str) -> Option<MemoryEntry> {
    let rest = line.strip_prefix("- ")?;
    let (date, note) = rest.split_once(": ")?;
    let is_date = date.len() == 10
        && date.chars().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                c == '-'
            } else {
                c.is_ascii_digit()
            }
        });
    is_date.then(|| MemoryEntry {
        date: date.to_string(),
        note: note.to_string(),
    })
}

/// The last `n` entries.
pub fn tail(entries: &[MemoryEntry], n: usize) -> &[MemoryEntry] {
    &entries[entries.len().saturating_sub(n)..]
}

#[derive(Debug)]
pub struct Appended {
    pub path: PathBuf,
    /// The file's size after the write.
    pub bytes: usize,
}

#[derive(Debug)]
pub enum AppendError {
    /// The file plus the new line would pass the cap; nothing was written.
    OverBudget {
        have: usize,
        cap: usize,
    },
    Busy,
    Io(std::io::Error),
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OverBudget { have, cap } => write!(
                f,
                "the memory file is {have} bytes against a {cap}-byte cap; prune it by hand \
                 or move old lines to another file"
            ),
            Self::Busy => write!(
                f,
                "another hotl session is writing the memory file; try again in a moment"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<std::io::Error> for AppendError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Append `- <date>: <note>` under `## Notes`. A missing file is created with
/// its header; a hand-edited file that lost the heading gets it back. The cap
/// refuses rather than rolls: a clipped file would lose its newest lines
/// (0069 decision 3). Whole-file temp-then-rename, owner-only.
pub fn append(dir: &Path, project: &str, note: &str, date: &str) -> Result<Appended, AppendError> {
    append_waiting(dir, project, note, date, LOCK_WAIT)
}

const LOCK_FILE: &str = "MEMORY.md.lock";
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_RETRY: Duration = Duration::from_millis(10);

fn append_waiting(
    dir: &Path,
    project: &str,
    note: &str,
    date: &str,
    wait: Duration,
) -> Result<Appended, AppendError> {
    std::fs::create_dir_all(dir)?;
    let _lock = take_lock(&dir.join(LOCK_FILE), wait)?;
    let path = dir.join(MEMORY_FILE);
    let mut text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("# Memory — {project}\n\n{NOTES_HEADING}\n")
        }
        Err(e) => return Err(e.into()),
    };
    if !text.lines().any(|l| l.trim_end() == NOTES_HEADING) {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("\n{NOTES_HEADING}\n"));
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let line = format!("- {date}: {note}\n");
    if text.len() + line.len() > MEMORY_BUDGET_BYTES {
        return Err(AppendError::OverBudget {
            have: text.len(),
            cap: MEMORY_BUDGET_BYTES,
        });
    }
    text.push_str(&line);
    replace_file(dir, &path, text.as_bytes())?;
    Ok(Appended {
        path,
        bytes: text.len(),
    })
}

fn take_lock(path: &Path, wait: Duration) -> Result<std::fs::File, AppendError> {
    take_lock_with(path, wait, hotl_platform::try_lock_exclusive)
}

#[allow(clippy::disallowed_methods)]
fn take_lock_with(
    path: &Path,
    wait: Duration,
    try_lock: impl Fn(&std::fs::File) -> std::io::Result<bool>,
) -> Result<std::fs::File, AppendError> {
    let deadline = Instant::now() + wait;
    let file = loop {
        match open_lock_file(path) {
            Ok(file) => break file,
            Err(e) if opened_by_another_writer(&e) => {
                if Instant::now() >= deadline {
                    return Err(AppendError::Busy);
                }
                std::thread::sleep(LOCK_RETRY);
            }
            Err(e) => return Err(e.into()),
        }
    };
    loop {
        match try_lock(&file) {
            Ok(false) => {}
            Ok(true) | Err(_) => return Ok(file),
        }
        if Instant::now() >= deadline {
            return Err(AppendError::Busy);
        }
        std::thread::sleep(LOCK_RETRY);
    }
}

fn opened_by_another_writer(e: &std::io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    cfg!(windows) && e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
}

fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    let open = || {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
    };
    match open() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match hotl_platform::PRIVATE_FS.create_file_new(path, Writes::FromStart) {
                Ok(created) => {
                    drop(created);
                    open()
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => open(),
                Err(e) => Err(e),
            }
        }
        other => other,
    }
}

fn replace_file(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_file_then(dir, path, bytes, sync_dir)
}

fn replace_file_then(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    sync_dir: impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        "{MEMORY_FILE}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut f = hotl_platform::PRIVATE_FS.create_file_new(&tmp, Writes::FromStart)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written?;
    let _ = sync_dir(dir);
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_that_cannot_lock_still_takes_the_note() {
        let dir = tempfile::tempdir().unwrap();
        let taken = take_lock_with(
            &dir.path().join(LOCK_FILE),
            Duration::from_millis(50),
            |_| Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        );
        assert!(taken.is_ok(), "{:?}", taken.err());
        let held = take_lock_with(
            &dir.path().join(LOCK_FILE),
            Duration::from_millis(50),
            |_| Ok(false),
        );
        assert!(matches!(held, Err(AppendError::Busy)), "{:?}", held.err());
    }

    #[test]
    fn only_a_windows_sharing_violation_counts_as_another_writer_opening_the_lock() {
        let sharing = std::io::Error::from_raw_os_error(32);
        assert_eq!(opened_by_another_writer(&sharing), cfg!(windows));
        let other = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(!opened_by_another_writer(&other));
    }

    #[test]
    fn a_folder_sync_that_fails_after_the_rename_still_reports_the_note_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MEMORY_FILE);
        replace_file_then(dir.path(), &path, b"kept\n", |_| {
            Err(std::io::Error::other("no folder sync here"))
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
    }

    #[test]
    fn append_creates_header_and_notes_section_on_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("memory/abc");
        let a = append(&mem, "abc", "tests need nextest", "2026-10-22").unwrap();
        assert_eq!(a.path, mem.join("MEMORY.md"));
        let text = std::fs::read_to_string(&a.path).unwrap();
        assert_eq!(
            text,
            "# Memory — abc\n\n## Notes\n- 2026-10-22: tests need nextest\n"
        );
        assert_eq!(a.bytes, text.len());
        assert!(!mem.join("MEMORY.tmp").exists());
    }

    #[test]
    fn append_adds_one_dated_bullet_and_keeps_earlier_lines_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path();
        let before =
            "# Memory — abc\n\nA paragraph the owner wrote.\n\n## Notes\n- 2026-10-01: first\n";
        std::fs::write(mem.join("MEMORY.md"), before).unwrap();
        append(mem, "abc", "second", "2026-10-22").unwrap();
        let after = std::fs::read_to_string(mem.join("MEMORY.md")).unwrap();
        assert_eq!(after, format!("{before}- 2026-10-22: second\n"));
        // A hand-edited file that lost the heading gets it back, once.
        std::fs::write(mem.join("MEMORY.md"), "just a line").unwrap();
        append(mem, "abc", "x", "2026-10-22").unwrap();
        append(mem, "abc", "y", "2026-10-23").unwrap();
        assert_eq!(
            std::fs::read_to_string(mem.join("MEMORY.md")).unwrap(),
            "just a line\n\n## Notes\n- 2026-10-22: x\n- 2026-10-23: y\n"
        );
    }

    #[test]
    fn append_refuses_past_the_budget_and_leaves_the_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path();
        let mut big = String::from("## Notes\n");
        while big.len() < MEMORY_BUDGET_BYTES - 10 {
            big.push_str("- 2026-01-01: filler line of some length\n");
        }
        std::fs::write(mem.join("MEMORY.md"), &big).unwrap();
        let err = append(mem, "abc", "one more", "2026-10-22").unwrap_err();
        match err {
            AppendError::OverBudget { have, cap } => {
                assert_eq!(have, big.len());
                assert_eq!(cap, MEMORY_BUDGET_BYTES);
            }
            other => panic!("{other:?}"),
        }
        assert!(err.to_string().contains("prune it by hand"));
        assert_eq!(std::fs::read_to_string(mem.join("MEMORY.md")).unwrap(), big);
        assert!(!mem.join("MEMORY.tmp").exists());
    }

    #[test]
    fn sixteen_appends_at_once_all_land() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("memory/abc");
        let start = std::sync::Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let mem = mem.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    append_waiting(
                        &mem,
                        "abc",
                        &format!("note {i}"),
                        "2026-12-03",
                        Duration::from_secs(60),
                    )
                    .map(|_| ())
                })
            })
            .collect();
        for h in handles {
            let r = h.join().unwrap();
            assert!(r.is_ok(), "{r:?}");
        }
        let text = std::fs::read_to_string(mem.join(MEMORY_FILE)).unwrap();
        for i in 0..16 {
            let line = format!("- 2026-12-03: note {i}\n");
            assert_eq!(text.matches(&line).count(), 1, "{line:?} in {text}");
        }
        assert_eq!(entries(&mem).len(), 16);
    }

    #[test]
    fn append_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path();
        append(mem, "abc", "one", "2026-12-03").unwrap();
        append(mem, "abc", "two", "2026-12-03").unwrap();
        let mut names: Vec<String> = std::fs::read_dir(mem)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["MEMORY.md".to_string(), "MEMORY.md.lock".to_string()]
        );
    }

    #[test]
    fn append_reports_busy_when_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path();
        append(mem, "abc", "one", "2026-12-03").unwrap();
        let before = std::fs::read_to_string(mem.join(MEMORY_FILE)).unwrap();
        let held = open_lock_file(&mem.join(LOCK_FILE)).unwrap();
        assert!(hotl_platform::try_lock_exclusive(&held).unwrap());
        let started = Instant::now();
        let err =
            append_waiting(mem, "abc", "two", "2026-12-03", Duration::from_millis(50)).unwrap_err();
        assert!(matches!(err, AppendError::Busy), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            err.to_string(),
            "another hotl session is writing the memory file; try again in a moment"
        );
        assert_eq!(
            std::fs::read_to_string(mem.join(MEMORY_FILE)).unwrap(),
            before
        );
        drop(held);
        append_waiting(mem, "abc", "two", "2026-12-03", Duration::from_millis(50)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn append_keeps_the_file_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path();
        append(mem, "abc", "one", "2026-12-03").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&mem.join(MEMORY_FILE)), 0o600);
        append(mem, "abc", "two", "2026-12-03").unwrap();
        assert_eq!(mode(&mem.join(MEMORY_FILE)), 0o600);
        assert_eq!(mode(&mem.join("MEMORY.md.lock")), 0o600);
    }

    #[test]
    fn entries_skip_hand_edited_lines_that_are_not_bullets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("MEMORY.md"),
            "# Memory\n\nprose\n- not dated: nope\n- 2026-10-22: kept\n- 2026-1-2: bad date\n\
             ## Notes\n- 2026-10-23: also kept: with a colon\n",
        )
        .unwrap();
        let e = entries(dir.path());
        assert_eq!(
            e,
            vec![
                MemoryEntry {
                    date: "2026-10-22".into(),
                    note: "kept".into()
                },
                MemoryEntry {
                    date: "2026-10-23".into(),
                    note: "also kept: with a colon".into()
                },
            ]
        );
        assert!(entries(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn project_memory_loads_capped_and_enveloped_with_the_project_source() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_project_memory(dir.path(), "abc").is_none());
        std::fs::write(dir.path().join("MEMORY.md"), "  \n").unwrap();
        assert!(
            load_project_memory(dir.path(), "abc").is_none(),
            "blank is absent"
        );
        std::fs::write(
            dir.path().join("MEMORY.md"),
            "x".repeat(MEMORY_BUDGET_BYTES * 2),
        )
        .unwrap();
        let (item, notice) = load_project_memory(dir.path(), "abc").unwrap();
        let Item::User {
            text, synthetic, ..
        } = item
        else {
            panic!("a user item");
        };
        assert_eq!(synthetic, Some(SyntheticReason::Memory));
        assert!(text.contains("memory/abc/MEMORY.md"), "{}", &text[..200]);
        assert!(text.contains("trust=\"untrusted\""), "{}", &text[..200]);
        assert!(text.len() < MEMORY_BUDGET_BYTES + 1024, "{}", text.len());
        assert!(notice.is_some(), "the clip is reported");
    }

    #[test]
    fn tail_is_the_last_n() {
        let e: Vec<MemoryEntry> = (0..5)
            .map(|i| MemoryEntry {
                date: format!("2026-10-0{i}"),
                note: i.to_string(),
            })
            .collect();
        assert_eq!(tail(&e, 2), &e[3..]);
        assert_eq!(tail(&e, 10), &e[..]);
        assert!(tail(&e, 0).is_empty());
    }
}
