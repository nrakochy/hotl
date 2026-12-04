use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use hotl_platform::PrivateFs as _;
use hotl_types::{Entry, EntryPayload};
use serde::{Deserialize, Serialize};

use crate::LINEAGE_DEPTH_CAP;

const CATALOG_FILE: &str = "catalog.json";
const CATALOG_VERSION: &str = env!("CARGO_PKG_VERSION");
const HEAD_LINES: u64 = 32;
const MARKERS: [&str; 5] = [
    "\"rename\"",
    "\"title\"",
    "\"worktree_set\"",
    "\"cwd_set\"",
    "\"branch_move\"",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub modified: SystemTime,
    pub bytes: u64,
    pub created_at_ms: Option<u64>,
    pub model: Option<String>,
    pub parent: Option<String>,
    pub fork: bool,
    pub cwd: Option<String>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub worktree: Option<(String, String)>,
}

impl SessionSummary {
    pub fn bare(id: impl Into<String>, path: PathBuf, modified: SystemTime) -> Self {
        Self::from_scan(id.into(), path, modified, 0, Scanned::default())
    }

    fn from_scan(id: String, path: PathBuf, modified: SystemTime, bytes: u64, s: Scanned) -> Self {
        Self {
            id,
            path,
            modified,
            bytes,
            created_at_ms: s.created_at_ms,
            model: s.model,
            parent: s.parent,
            fork: s.fork,
            cwd: s.cwd,
            name: s.name,
            title: s.title,
            worktree: s.worktree,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Scanned {
    pub(crate) created_at_ms: Option<u64>,
    pub(crate) model: Option<String>,
    pub(crate) parent: Option<String>,
    pub(crate) fork: bool,
    pub(crate) cwd: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) worktree: Option<(String, String)>,
    lines: u64,
    covers: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct CatalogFile {
    version: String,
    sessions: BTreeMap<String, Scanned>,
}

#[cfg(test)]
thread_local! {
    static BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Scanned {
    fn take(&mut self, line: &[u8]) {
        let Ok(text) = std::str::from_utf8(line) else {
            return;
        };
        let first = self.lines == 0;
        if !first && !MARKERS.iter().any(|m| text.contains(m)) {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Entry>(text) else {
            return;
        };
        let in_head = self.lines < HEAD_LINES;
        match entry.payload {
            EntryPayload::Header { header } if first => {
                self.created_at_ms = Some(header.created_at_ms);
                self.model = Some(header.model);
                self.parent = header.parent_session_id;
            }
            EntryPayload::BranchMove { .. } if in_head => self.fork = true,
            EntryPayload::CwdSet { path } if in_head => self.cwd = Some(path),
            EntryPayload::Rename { name } => self.name = Some(name),
            EntryPayload::Title { title } => self.title = Some(title),
            EntryPayload::WorktreeSet { path, branch } => self.worktree = path.zip(branch),
            _ => {}
        }
    }
}

fn scan(path: &Path, mut from: Scanned, to_end: bool) -> Option<Scanned> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(from.covers)).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).ok()?;
        #[cfg(test)]
        BYTES_READ.with(|c| c.set(c.get() + n as u64));
        if n == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            if to_end {
                from.take(&line);
            }
            break;
        }
        from.take(&line[..n - 1]);
        from.lines += 1;
        from.covers += n as u64;
    }
    Some(from)
}

pub(crate) fn scan_one(path: &Path) -> Option<Scanned> {
    scan(path, Scanned::default(), true)
}

fn logs_in(dir: &Path) -> Vec<(String, PathBuf, SystemTime, u64)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf, SystemTime, u64)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension()? != "jsonl" {
                return None;
            }
            let id = path.file_stem()?.to_str()?.to_string();
            let meta = e.metadata().ok()?;
            Some((id, path, meta.modified().ok()?, meta.len()))
        })
        .collect();
    out.sort_by_key(|(_, _, modified, _)| std::cmp::Reverse(*modified));
    out
}

pub fn list_sessions(dir: &Path) -> Vec<(String, PathBuf, SystemTime)> {
    logs_in(dir)
        .into_iter()
        .map(|(id, path, modified, _)| (id, path, modified))
        .collect()
}

pub fn summaries(dir: &Path) -> Vec<SessionSummary> {
    let logs = logs_in(dir);
    let catalog_path = dir.join(CATALOG_FILE);
    let stored = read_catalog(&catalog_path);
    let mut next: BTreeMap<String, Scanned> = BTreeMap::new();
    let mut out = Vec::with_capacity(logs.len());
    for (id, path, modified, bytes) in logs {
        let prior = stored.as_ref().and_then(|s| s.get(&id));
        let scanned = match prior {
            Some(p) if p.covers == bytes => Some(p.clone()),
            Some(p) if p.covers < bytes => scan(&path, p.clone(), false),
            _ => scan(&path, Scanned::default(), false),
        };
        let summary = match scanned {
            Some(s) => {
                next.insert(id.clone(), s.clone());
                SessionSummary::from_scan(id, path, modified, bytes, s)
            }
            None => SessionSummary::from_scan(id, path, modified, bytes, Scanned::default()),
        };
        out.push(summary);
    }
    if stored.as_ref() != Some(&next) && dir.is_dir() {
        write_catalog(
            &catalog_path,
            &CatalogFile {
                version: CATALOG_VERSION.to_string(),
                sessions: next,
            },
        );
    }
    out
}

fn read_catalog(path: &Path) -> Option<BTreeMap<String, Scanned>> {
    let bytes = std::fs::read(path).ok()?;
    let file: CatalogFile = serde_json::from_slice(&bytes).ok()?;
    (file.version == CATALOG_VERSION).then_some(file.sessions)
}

fn write_catalog(path: &Path, catalog: &CatalogFile) {
    if let Ok(json) = serde_json::to_vec(catalog) {
        write_owner_only(path, &json);
    }
}

pub(crate) fn write_owner_only(path: &Path, json: &[u8]) {
    let Some(dir) = path.parent() else {
        return;
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.{stamp}.tmp", std::process::id()));
    let written = (|| {
        let mut f =
            hotl_platform::PRIVATE_FS.create_file_new(&tmp, hotl_platform::Writes::FromStart)?;
        f.write_all(json)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok::<(), std::io::Error>(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub fn session_name(path: &Path) -> Option<String> {
    scan_one(path)?.name
}

pub fn session_title(path: &Path) -> Option<String> {
    scan_one(path)?.title
}

pub fn session_worktree(path: &Path) -> Option<(String, String)> {
    scan_one(path)?.worktree
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogHead {
    pub parent: Option<String>,
    pub fork: bool,
    pub cwd: Option<String>,
    pub label: Option<String>,
}

pub fn log_head(path: &Path) -> Option<LogHead> {
    let scanned = scan_one(path)?;
    Some(LogHead {
        parent: scanned.parent,
        fork: scanned.fork,
        cwd: scanned.cwd,
        label: scanned.name.or(scanned.title),
    })
}

pub fn session_label_from_tail(path: &Path) -> Option<String> {
    let scanned = scan_one(path)?;
    scanned.name.or(scanned.title)
}

pub fn newest_continuation(dir: &Path, session_id: &str) -> String {
    let mut continuations: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for summary in summaries(dir) {
        if let (Some(parent), false) = (summary.parent, summary.fork) {
            continuations.entry(parent).or_default().push(summary.id);
        }
    }
    let mut visited = std::collections::HashSet::from([session_id.to_string()]);
    let mut current = session_id.to_string();
    for _ in 0..LINEAGE_DEPTH_CAP {
        let Some(next) = continuations.get(&current).and_then(|c| c.first()) else {
            break;
        };
        if !visited.insert(next.clone()) {
            break;
        }
        current = next.clone();
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{replay, Masker, ParentRef, SessionLog};
    use hotl_types::Item;

    fn bytes_read() -> u64 {
        BYTES_READ.with(|c| c.get())
    }

    fn reset_bytes_read() {
        BYTES_READ.with(|c| c.set(0));
    }

    fn user(text: &str) -> EntryPayload {
        EntryPayload::Item {
            item: Item::User {
                text: text.into(),
                synthetic: None,
                images: Vec::new(),
            },
        }
    }

    fn new_log(dir: &Path, parent: Option<&str>) -> SessionLog {
        SessionLog::create(
            dir,
            "m",
            parent.map(|p| ParentRef {
                session_id: p.to_string(),
                tip_entry_id: None,
                inherited_items: None,
            }),
            Masker::empty(),
            1,
        )
        .unwrap()
    }

    fn append_line(path: &Path, payload: &EntryPayload) {
        let entry = Entry {
            id: hotl_types::new_ulid(),
            parent_id: None,
            ts_ms: 5,
            payload: payload.clone(),
        };
        let mut f = File::options().append(true).open(path).unwrap();
        writeln!(f, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_second_listing_opens_no_log() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..10 {
            let mut log = new_log(dir.path(), None);
            log.append(&EntryPayload::CwdSet { path: "/w".into() }, 2)
                .unwrap();
            log.append(
                &EntryPayload::Rename {
                    name: format!("s{i}"),
                },
                3,
            )
            .unwrap();
            paths.push(log.path().to_path_buf());
        }
        let first = summaries(dir.path());
        assert_eq!(first.len(), 10);
        for p in &paths {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let second = summaries(dir.path());
        for p in &paths {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(first, second);
        assert!(second.iter().all(|s| s.name.is_some()));
    }

    #[test]
    fn a_grown_log_is_read_from_where_the_last_listing_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = new_log(dir.path(), None);
        log.append(&user(&"x".repeat(4096)), 2).unwrap();
        log.append(&EntryPayload::Rename { name: "old".into() }, 3)
            .unwrap();
        let path = log.path().to_path_buf();
        drop(log);
        assert_eq!(summaries(dir.path())[0].name.as_deref(), Some("old"));
        let before = std::fs::metadata(&path).unwrap().len();
        append_line(&path, &EntryPayload::Rename { name: "new".into() });
        let after = std::fs::metadata(&path).unwrap().len();
        reset_bytes_read();
        assert_eq!(summaries(dir.path())[0].name.as_deref(), Some("new"));
        assert_eq!(bytes_read(), after - before);
    }

    #[test]
    fn a_shortened_log_is_read_again_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = new_log(dir.path(), None);
        log.append(
            &EntryPayload::Rename {
                name: "keep".into(),
            },
            2,
        )
        .unwrap();
        let path = log.path().to_path_buf();
        drop(log);
        let short = std::fs::metadata(&path).unwrap().len();
        append_line(
            &path,
            &EntryPayload::Rename {
                name: "gone".into(),
            },
        );
        assert_eq!(summaries(dir.path())[0].name.as_deref(), Some("gone"));
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(short)
            .unwrap();
        reset_bytes_read();
        let listed = summaries(dir.path());
        assert_eq!(listed[0].name.as_deref(), Some("keep"));
        assert_eq!(bytes_read(), short);
    }

    #[test]
    fn a_missing_or_damaged_catalog_file_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = new_log(dir.path(), None);
        log.append(&EntryPayload::Rename { name: "n".into() }, 2)
            .unwrap();
        drop(log);
        let catalog = dir.path().join(CATALOG_FILE);
        let first = summaries(dir.path());
        assert!(catalog.is_file());
        std::fs::write(&catalog, "{not json").unwrap();
        assert_eq!(summaries(dir.path()), first);
        assert!(read_catalog(&catalog).is_some());
        std::fs::remove_file(&catalog).unwrap();
        assert_eq!(summaries(dir.path()), first);
        assert!(read_catalog(&catalog).is_some());
        let stale = r#"{"version":"0.0.0","sessions":{}}"#;
        std::fs::write(&catalog, stale).unwrap();
        assert_eq!(summaries(dir.path()), first);
        assert!(read_catalog(&catalog).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn the_catalog_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        drop(new_log(dir.path(), None));
        summaries(dir.path());
        let mode = std::fs::metadata(dir.path().join(CATALOG_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }

    #[test]
    fn entries_for_logs_that_are_gone_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let a = new_log(dir.path(), None);
        let b = new_log(dir.path(), None);
        let (a_id, a_path) = (a.session_id.clone(), a.path().to_path_buf());
        drop((a, b));
        summaries(dir.path());
        std::fs::remove_file(a_path).unwrap();
        assert_eq!(summaries(dir.path()).len(), 1);
        let stored = read_catalog(&dir.path().join(CATALOG_FILE)).unwrap();
        assert_eq!(stored.len(), 1);
        assert!(!stored.contains_key(&a_id));
    }

    #[test]
    fn summaries_match_the_old_scanners_on_an_old_log() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = [
            r#"{"id":"h1","parent_id":null,"ts_ms":0,"payload":{"kind":"header","header":{"format_version":1,"session_id":"01OLDLOG","parent_session_id":"01PARENT","model":"claude-x","created_at_ms":1700000000000}}}"#,
            r#"{"id":"e1","parent_id":"h1","ts_ms":1,"payload":{"kind":"branch_move","keep_items":0}}"#,
            r#"{"id":"e2","parent_id":"e1","ts_ms":2,"payload":{"kind":"cwd_set","path":"/work/old"}}"#,
            r#"{"id":"e3","parent_id":"e2","ts_ms":3,"payload":{"kind":"worktree_set","path":"/work/old/.wt","branch":"hotl/old"}}"#,
            r#"{"id":"e4","parent_id":"e3","ts_ms":4,"payload":{"kind":"item","item":{"role":"user","text":"please rename the \"title\" field"}}}"#,
            r#"{"id":"e5","parent_id":"e4","ts_ms":5,"payload":{"kind":"title","title":"Old title"}}"#,
            r#"{"id":"e6","parent_id":"e5","ts_ms":6,"payload":{"kind":"rename","name":"first"}}"#,
            r#"{"id":"e7","parent_id":"e6","ts_ms":7,"payload":{"kind":"rename","name":"old-name"}}"#,
            r#"{"id":"e8","parent_id":"e7","ts_ms":8,"payload":{"kind":"some_future_kind","x":1}}"#,
        ];
        let path = dir.path().join("01OLDLOG.jsonl");
        std::fs::write(&path, fixture.join("\n") + "\n").unwrap();
        let listed = summaries(dir.path());
        assert_eq!(listed.len(), 1);
        let s = &listed[0];
        assert_eq!(s.id, "01OLDLOG");
        assert_eq!(s.name.as_deref(), Some("old-name"));
        assert_eq!(s.title.as_deref(), Some("Old title"));
        assert_eq!(
            s.worktree,
            Some(("/work/old/.wt".to_string(), "hotl/old".to_string()))
        );
        assert_eq!(s.cwd.as_deref(), Some("/work/old"));
        assert_eq!(s.parent.as_deref(), Some("01PARENT"));
        assert!(s.fork);
        assert_eq!(s.model.as_deref(), Some("claude-x"));
        assert_eq!(s.created_at_ms, Some(1_700_000_000_000));
        assert_eq!(crate::session_name(&path), s.name);
        assert_eq!(crate::session_title(&path), s.title);
        assert_eq!(crate::session_worktree(&path), s.worktree);
        let head = crate::log_head(&path).unwrap();
        assert_eq!(head.parent, s.parent);
        assert_eq!(head.fork, s.fork);
        assert_eq!(head.cwd, s.cwd);
        assert_eq!(head.label.as_deref(), Some("old-name"));
        assert_eq!(
            crate::session_label_from_tail(&path).as_deref(),
            Some("old-name")
        );
    }

    #[test]
    fn an_unnamed_session_costs_no_full_scan_on_the_second_listing() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = new_log(dir.path(), None);
        for _ in 0..64 {
            log.append(&user(&"y".repeat(4096)), 2).unwrap();
        }
        drop(log);
        let first = summaries(dir.path());
        assert_eq!(first[0].name, None);
        assert_eq!(first[0].title, None);
        reset_bytes_read();
        assert_eq!(summaries(dir.path()), first);
        assert_eq!(bytes_read(), 0);
    }

    #[test]
    fn a_line_still_being_written_is_not_covered() {
        let dir = tempfile::tempdir().unwrap();
        let log = new_log(dir.path(), None);
        let path = log.path().to_path_buf();
        drop(log);
        let whole = std::fs::metadata(&path).unwrap().len();
        let mut f = File::options().append(true).open(&path).unwrap();
        write!(f, "{{\"id\":\"half").unwrap();
        drop(f);
        summaries(dir.path());
        let stored = read_catalog(&dir.path().join(CATALOG_FILE)).unwrap();
        assert_eq!(stored.values().next().unwrap().covers, whole);
    }

    fn seeded(dir: &Path, parent: Option<&str>, fork: bool, cwd: &str, secs: u64) -> String {
        let path = {
            let mut log = SessionLog::create(
                dir,
                "m",
                parent.map(|p| ParentRef {
                    session_id: p.to_string(),
                    tip_entry_id: None,
                    inherited_items: None,
                }),
                Masker::empty(),
                1,
            )
            .unwrap();
            if fork {
                log.append(&EntryPayload::BranchMove { keep_items: 0 }, 2)
                    .unwrap();
            }
            log.append(&EntryPayload::CwdSet { path: cwd.into() }, 3)
                .unwrap();
            log.append(&EntryPayload::Rename { name: "n".into() }, 4)
                .unwrap();
            log.path().to_path_buf()
        };
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
        path.file_stem().unwrap().to_str().unwrap().to_string()
    }

    #[test]
    fn log_head_reads_parent_fork_cwd_and_label() {
        let dir = tempfile::tempdir().unwrap();
        let root = seeded(dir.path(), None, false, "/a", 10);
        let fork = seeded(dir.path(), Some(&root), true, "/b", 20);
        let head = log_head(&dir.path().join(format!("{fork}.jsonl"))).unwrap();
        assert_eq!(head.parent.as_deref(), Some(root.as_str()));
        assert!(head.fork);
        assert_eq!(head.cwd.as_deref(), Some("/b"));
        assert_eq!(head.label.as_deref(), Some("n"));
        let head = log_head(&dir.path().join(format!("{root}.jsonl"))).unwrap();
        assert_eq!(head.parent, None);
        assert!(!head.fork);
    }

    #[test]
    fn newest_continuation_follows_resumes_but_not_forks() {
        let dir = tempfile::tempdir().unwrap();
        let s1 = seeded(dir.path(), None, false, "/a", 10);
        let c1 = seeded(dir.path(), Some(&s1), false, "/a", 20);
        let old = seeded(dir.path(), Some(&s1), false, "/a", 15);
        let c2 = seeded(dir.path(), Some(&c1), false, "/a", 30);
        seeded(dir.path(), Some(&c2), true, "/a", 40);
        assert_eq!(newest_continuation(dir.path(), &s1), c2);
        assert_eq!(newest_continuation(dir.path(), &old), old);
        assert_eq!(newest_continuation(dir.path(), "missing"), "missing");
    }

    #[test]
    fn unnamed_session_has_no_name() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        assert_eq!(session_name(log.path()), None);
        assert_eq!(replay(log.path()).unwrap().name, None);
    }

    #[test]
    fn session_name_ignores_items_that_mention_rename() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: "please rename the file".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2,
        )
        .unwrap();
        assert_eq!(session_name(log.path()), None);
    }

    #[test]
    fn session_title_finds_the_last_title_in_a_large_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append(
            &EntryPayload::Title {
                title: "early".into(),
            },
            2,
        )
        .unwrap();
        let filler = "x".repeat(4096);
        for _ in 0..128 {
            log.append(
                &EntryPayload::Item {
                    item: Item::User {
                        text: filler.clone(),
                        synthetic: None,
                        images: Vec::new(),
                    },
                },
                3,
            )
            .unwrap();
        }
        log.append(
            &EntryPayload::Title {
                title: "late".into(),
            },
            4,
        )
        .unwrap();
        assert_eq!(session_title(log.path()).as_deref(), Some("late"));
        assert_eq!(replay(log.path()).unwrap().title.as_deref(), Some("late"));
    }

    #[test]
    fn session_title_falls_back_to_a_full_scan_when_the_tail_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append(
            &EntryPayload::Title {
                title: "only".into(),
            },
            2,
        )
        .unwrap();
        let filler = "x".repeat(4096);
        for _ in 0..128 {
            log.append(
                &EntryPayload::Item {
                    item: Item::User {
                        text: filler.clone(),
                        synthetic: None,
                        images: Vec::new(),
                    },
                },
                3,
            )
            .unwrap();
        }
        assert_eq!(session_title(log.path()).as_deref(), Some("only"));
    }

    #[test]
    fn session_name_finds_the_last_rename_in_a_large_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let path = log.path().to_path_buf();
        // A rename buried at the very start, then enough bulk to push past the
        // tail window, then the rename that must win.
        log.append(
            &EntryPayload::Rename {
                name: "early".into(),
            },
            2,
        )
        .unwrap();
        let filler = "x".repeat(4096);
        for _ in 0..128 {
            log.append(
                &EntryPayload::Item {
                    item: Item::User {
                        text: filler.clone(),
                        synthetic: None,
                        images: Vec::new(),
                    },
                },
                3,
            )
            .unwrap();
        }
        log.append(
            &EntryPayload::Rename {
                name: "late".into(),
            },
            4,
        )
        .unwrap();

        assert_eq!(session_name(&path).as_deref(), Some("late"));
        assert_eq!(replay(&path).unwrap().name.as_deref(), Some("late"));
    }

    #[test]
    fn session_name_falls_back_to_a_full_scan_when_the_tail_has_no_rename() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let path = log.path().to_path_buf();
        log.append(
            &EntryPayload::Rename {
                name: "only".into(),
            },
            2,
        )
        .unwrap();
        let filler = "y".repeat(4096);
        for _ in 0..128 {
            log.append(
                &EntryPayload::Item {
                    item: Item::User {
                        text: filler.clone(),
                        synthetic: None,
                        images: Vec::new(),
                    },
                },
                3,
            )
            .unwrap();
        }
        assert_eq!(session_name(&path).as_deref(), Some("only"));
    }
}
