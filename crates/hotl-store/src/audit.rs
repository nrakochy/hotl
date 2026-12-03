use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use hotl_platform::Entropy as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Masker;

const AUDIT_FILE: &str = "audit.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AuditFile {
    salt: String,
    fingerprint: String,
    files: BTreeMap<String, Checked>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Checked {
    covers: u64,
    found: bool,
}

struct Target {
    name: String,
    path: PathBuf,
    len: u64,
    log: PathBuf,
}

pub fn audit_secrets(dir: &Path, masker: &Masker) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let targets = targets(dir, entries);
    let audit_path = dir.join(AUDIT_FILE);
    let stored = read_audit(&audit_path);
    let salt = match &stored {
        Some(a) => Some(a.salt.clone()),
        None => new_salt(),
    };
    let fingerprint = salt.as_deref().map(|s| fingerprint(s, masker));
    let prior = stored
        .as_ref()
        .filter(|a| Some(&a.fingerprint) == fingerprint.as_ref())
        .map(|a| a.files.clone())
        .unwrap_or_default();
    let mut files = BTreeMap::new();
    let mut hits = BTreeSet::new();
    for target in targets {
        let Some(checked) = check(&target, prior.get(&target.name).copied(), masker) else {
            continue;
        };
        if checked.found {
            hits.insert(target.log);
        }
        files.insert(target.name, checked);
    }
    if let (Some(salt), Some(fingerprint)) = (salt, fingerprint) {
        let next = AuditFile {
            salt,
            fingerprint,
            files,
        };
        if stored.as_ref() != Some(&next) {
            if let Ok(json) = serde_json::to_vec(&next) {
                crate::catalog::write_owner_only(&audit_path, &json);
            }
        }
    }
    hits.into_iter().collect()
}

fn targets(dir: &Path, entries: std::fs::ReadDir) -> Vec<Target> {
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() && name.ends_with(".jsonl") {
            out.push(Target {
                name,
                log: path.clone(),
                path,
                len: meta.len(),
            });
        } else if let Some(stem) = name.strip_suffix(".blobs").filter(|_| meta.is_dir()) {
            let log = dir.join(format!("{stem}.jsonl"));
            let Ok(blobs) = std::fs::read_dir(&path) else {
                continue;
            };
            for blob in blobs.flatten() {
                let blob_path = blob.path();
                let Some(blob_name) = blob_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !blob_name.ends_with(".txt") {
                    continue;
                }
                let Ok(blob_meta) = blob.metadata() else {
                    continue;
                };
                if blob_meta.is_file() {
                    out.push(Target {
                        name: format!("{name}/{blob_name}"),
                        path: blob_path.clone(),
                        len: blob_meta.len(),
                        log: log.clone(),
                    });
                }
            }
        }
    }
    out
}

fn check(target: &Target, prior: Option<Checked>, masker: &Masker) -> Option<Checked> {
    match prior {
        Some(p) if p.found || p.covers == target.len => return Some(p),
        _ => {}
    }
    let from = match prior {
        Some(p) if p.covers < target.len && !masker.has_multiline_secret() => p.covers,
        _ => 0,
    };
    scan(&target.path, from, masker, target.path != target.log)
}

fn scan(path: &Path, from: u64, masker: &Masker, whole: bool) -> Option<Checked> {
    let mut file = File::open(path).ok()?;
    if masker.has_multiline_secret() {
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        let covers = match whole {
            true => text.len() as u64,
            false => text.rfind('\n').map_or(0, |i| i as u64 + 1),
        };
        return Some(Checked {
            covers,
            found: masker.contains_secret(&text),
        });
    }
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut reader = BufReader::new(file);
    let mut covers = from;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).ok()?;
        if n == 0 {
            break;
        }
        if masker.contains_secret(&String::from_utf8_lossy(&line)) {
            return Some(Checked {
                covers: covers + n as u64,
                found: true,
            });
        }
        if line.last() != Some(&b'\n') {
            if whole {
                covers += n as u64;
            }
            break;
        }
        covers += n as u64;
    }
    Some(Checked {
        covers,
        found: false,
    })
}

fn read_audit(path: &Path) -> Option<AuditFile> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn new_salt() -> Option<String> {
    hotl_platform::ENTROPY
        .token_bytes::<32>()
        .ok()
        .map(|b| hex(&b))
}

fn fingerprint(salt: &str, masker: &Masker) -> String {
    let values: BTreeSet<&str> = masker.pairs.iter().map(|(v, _)| v.as_str()).collect();
    let mut hash = Sha256::new();
    hash.update(salt.as_bytes());
    for value in values {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    }
    hex(&hash.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn masker(values: &[&str]) -> Masker {
        values
            .iter()
            .fold(Masker::empty(), |m, v| m.with_value("SECRET", v))
    }

    fn append(path: &Path, text: &str) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_second_audit_with_the_same_secrets_opens_no_log() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let leaky = dir.path().join("a.jsonl");
        let clean = dir.path().join("b.jsonl");
        append(&leaky, "{\"text\":\"key is leaked-value-9\"}\n");
        append(&clean, "{\"text\":\"nothing here\"}\n");
        let m = masker(&["leaked-value-9"]);
        assert_eq!(audit_secrets(dir.path(), &m), vec![leaky.clone()]);

        for p in [&leaky, &clean] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        if File::open(&clean).is_ok() {
            return;
        }
        let second = audit_secrets(dir.path(), &m);
        for p in [&leaky, &clean] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(second, vec![leaky]);
    }

    #[test]
    fn a_new_secret_forces_a_full_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.jsonl");
        append(&log, "{\"text\":\"later-secret-77 was typed here\"}\n");
        assert!(audit_secrets(dir.path(), &masker(&["first-secret-11"])).is_empty());
        assert!(audit_secrets(dir.path(), &masker(&["first-secret-11"])).is_empty());
        assert_eq!(
            audit_secrets(dir.path(), &masker(&["first-secret-11", "later-secret-77"])),
            vec![log]
        );
    }

    #[test]
    fn a_log_that_grew_is_checked_from_where_the_last_audit_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.jsonl");
        let first = "{\"text\":\"xxxxxxxxxxxxxxxxxxxx\"}\n";
        append(&log, first);
        let m = masker(&["leaked-value-9"]);
        assert!(audit_secrets(dir.path(), &m).is_empty());

        let mut f = std::fs::OpenOptions::new().write(true).open(&log).unwrap();
        f.seek(SeekFrom::Start(10)).unwrap();
        f.write_all(b"leaked-value-9").unwrap();
        drop(f);
        append(&log, "{\"text\":\"still clean\"}\n");
        assert!(
            audit_secrets(dir.path(), &m).is_empty(),
            "the part checked last time is not read again"
        );

        append(&log, "{\"text\":\"key is leaked-value-9\"}\n");
        assert_eq!(audit_secrets(dir.path(), &m), vec![log]);
    }

    #[test]
    fn a_secret_in_a_blob_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("s1.jsonl");
        append(&log, "{\"text\":\"nothing here\"}\n");
        append(&dir.path().join("s2.jsonl"), "{\"text\":\"nothing\"}\n");
        let blobs = dir.path().join("s1.blobs");
        std::fs::create_dir(&blobs).unwrap();
        append(
            &blobs.join("tool-1.txt"),
            "output with leaked-value-9 in it\n",
        );
        let m = masker(&["leaked-value-9"]);
        assert_eq!(audit_secrets(dir.path(), &m), vec![log.clone()]);
        assert_eq!(audit_secrets(dir.path(), &m), vec![log]);
    }

    #[test]
    fn a_blob_without_a_last_newline_is_checked_once() {
        let dir = tempfile::tempdir().unwrap();
        append(
            &dir.path().join("s1.jsonl"),
            "{\"text\":\"nothing here\"}\n",
        );
        let blobs = dir.path().join("s1.blobs");
        std::fs::create_dir(&blobs).unwrap();
        let blob = blobs.join("tool-1.txt");
        append(&blob, "line one\nline two with no end");
        let m = masker(&["leaked-value-9"]);
        assert!(audit_secrets(dir.path(), &m).is_empty());
        let stored = read_audit(&dir.path().join(AUDIT_FILE)).unwrap();
        assert_eq!(
            stored.files["s1.blobs/tool-1.txt"].covers,
            std::fs::metadata(&blob).unwrap().len()
        );
    }

    #[test]
    fn the_audit_file_does_not_contain_a_secret_value() {
        let dir = tempfile::tempdir().unwrap();
        append(
            &dir.path().join("a.jsonl"),
            "{\"text\":\"key is leaked-value-9\"}\n",
        );
        let m = masker(&["leaked-value-9"]);
        assert_eq!(audit_secrets(dir.path(), &m).len(), 1);
        let written = std::fs::read_to_string(dir.path().join(AUDIT_FILE)).unwrap();
        assert!(!written.contains("leaked-value-9"), "{written}");
        assert!(written.contains("a.jsonl"), "{written}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(AUDIT_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
    }

    #[test]
    fn a_multiline_secret_is_found_in_a_changed_log_only_by_a_whole_read() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.jsonl");
        append(&log, "{\"text\":\"clean\"}\n");
        let m = masker(&["line-one-abc\nline-two-def"]);
        assert!(audit_secrets(dir.path(), &m).is_empty());
        append(&log, "line-one-abc\nline-two-def\n");
        assert_eq!(audit_secrets(dir.path(), &m), vec![log]);
    }
}
