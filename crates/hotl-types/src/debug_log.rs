use serde::Serialize;
use std::fs::File;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

pub type Mask = Box<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Wait,
    Retry,
    Spawn,
    Hook,
    Stall,
    IgnoredError,
    Note,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Wait => "wait",
            Kind::Retry => "retry",
            Kind::Spawn => "spawn",
            Kind::Hook => "hook",
            Kind::Stall => "stall",
            Kind::IgnoredError => "ignored_error",
            Kind::Note => "note",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Fields {
    pub ms: Option<u64>,
    pub ok: Option<bool>,
    pub session: Option<String>,
    pub detail: Option<String>,
}

struct Writer {
    file: File,
    mask: Mask,
}

pub struct Log {
    on: AtomicBool,
    writer: OnceLock<Writer>,
}

impl Default for Log {
    fn default() -> Self {
        Self::new()
    }
}

impl Log {
    pub const fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            writer: OnceLock::new(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    pub fn install(&self, file: File, mask: Mask) -> bool {
        if self.writer.set(Writer { file, mask }).is_err() {
            return false;
        }
        self.on.store(true, Ordering::Relaxed);
        true
    }

    pub fn record(&self, kind: Kind, name: &str, fields: impl FnOnce() -> Fields) {
        if !self.enabled() {
            return;
        }
        let Some(writer) = self.writer.get() else {
            return;
        };
        let line = line(now_ms(), kind, name, fields(), &writer.mask);
        let _ = (&writer.file).write_all(&line);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Serialize)]
struct Line {
    t: u64,
    pid: u32,
    kind: &'static str,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

fn line(t: u64, kind: Kind, name: &str, fields: Fields, mask: &Mask) -> Vec<u8> {
    let record = Line {
        t,
        pid: std::process::id(),
        kind: kind.as_str(),
        name: mask(name),
        ms: fields.ms,
        ok: fields.ok,
        session: fields.session.as_deref().map(mask),
        detail: fields.detail.as_deref().map(mask),
    };
    let mut bytes = serde_json::to_vec(&record).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

static GLOBAL: Log = Log::new();

pub fn enabled() -> bool {
    GLOBAL.enabled()
}

pub fn install(file: File, mask: Mask) -> bool {
    GLOBAL.install(file, mask)
}

pub fn record(kind: Kind, name: &str, fields: impl FnOnce() -> Fields) {
    GLOBAL.record(kind, name, fields)
}

pub fn note(name: &str, detail: impl FnOnce() -> String) {
    GLOBAL.record(Kind::Note, name, || Fields {
        detail: Some(detail()),
        ..Fields::default()
    })
}

pub fn shell_command(command: &str) -> String {
    let first = command.split_whitespace().next().unwrap_or("");
    format!("{first} ({} chars)", command.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn scratch(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        (dir, path)
    }

    fn appending(path: &std::path::Path) -> File {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
    }

    #[test]
    fn off_writes_nothing_and_builds_no_text() {
        let log = Log::new();
        let built = AtomicUsize::new(0);
        log.record(Kind::Note, "x", || {
            built.fetch_add(1, Ordering::SeqCst);
            Fields::default()
        });
        assert!(!log.enabled());
        assert_eq!(built.load(Ordering::SeqCst), 0);

        let (_dir, path) = scratch("log.jsonl");
        let log = Log::new();
        let file = appending(&path);
        assert!(log.install(file, Box::new(|s| s.to_string())));
        log.on.store(false, Ordering::Relaxed);
        log.record(Kind::Wait, "y", || {
            built.fetch_add(1, Ordering::SeqCst);
            Fields::default()
        });
        assert_eq!(built.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn a_record_is_one_json_line_with_the_named_fields() {
        let (_dir, path) = scratch("log.jsonl");
        let log = Log::new();
        assert!(log.install(appending(&path), Box::new(|s| s.to_string())));
        assert!(log.enabled());
        log.record(Kind::IgnoredError, "store.append", || Fields {
            ms: Some(12),
            ok: Some(false),
            session: Some("01J".into()),
            detail: Some("disk full".into()),
        });
        log.record(Kind::Stall, "runtime", Fields::default);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let keys: Vec<&str> = first
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["detail", "kind", "ms", "name", "ok", "pid", "session", "t"]
        );
        assert!(lines[0].starts_with("{\"t\":"), "{}", lines[0]);
        assert!(first["t"].as_u64().unwrap() > 1_700_000_000_000);
        assert_eq!(first["pid"], std::process::id());
        assert_eq!(first["kind"], "ignored_error");
        assert_eq!(first["name"], "store.append");
        assert_eq!(first["ms"], 12);
        assert_eq!(first["ok"], false);
        assert_eq!(first["session"], "01J");
        assert_eq!(first["detail"], "disk full");
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        let keys: Vec<&str> = second
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["kind", "name", "pid", "t"]);
        assert_eq!(second["kind"], "stall");
    }

    #[test]
    fn string_fields_pass_through_the_mask() {
        let (_dir, path) = scratch("log.jsonl");
        let log = Log::new();
        let secret = "sk-live-abcdefghijklmnop";
        assert!(log.install(
            appending(&path),
            Box::new(move |s| s.replace(secret, "«masked:API_KEY»")),
        ));
        log.record(Kind::Note, &format!("name {secret}"), || Fields {
            session: Some(format!("s-{secret}")),
            detail: Some(format!("detail {secret}")),
            ..Fields::default()
        });
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(secret), "{text}");
        assert_eq!(text.matches("«masked:API_KEY»").count(), 3, "{text}");
    }

    #[test]
    fn a_second_install_is_refused() {
        let (_dir, path) = scratch("log.jsonl");
        let log = Log::new();
        assert!(log.install(appending(&path), Box::new(|s| s.to_string())));
        assert!(!log.install(appending(&path), Box::new(|s| s.to_string())));
    }

    #[test]
    fn a_shell_command_is_its_first_word_and_its_length() {
        assert_eq!(
            shell_command("  curl -H 'Authorization: x' host"),
            "curl (33 chars)"
        );
        assert_eq!(shell_command(""), " (0 chars)");
    }
}
