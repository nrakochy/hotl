#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use hotl_store::{replay, Masker, SessionLog};
use hotl_types::{EntryPayload, Item};

fn build_log(dir: &Path, texts: &[String]) -> PathBuf {
    let mut log = SessionLog::create(dir, "test-model", None, Masker::empty(), 1).unwrap();
    for (n, text) in texts.iter().enumerate() {
        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: text.clone(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2 + n as u64,
        )
        .unwrap();
    }
    log.path().to_path_buf()
}

fn line_ends(bytes: &[u8]) -> Vec<usize> {
    bytes
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .map(|(at, _)| at)
        .collect()
}

fn whole_items_before(ends: &[usize], cut: usize) -> usize {
    ends.iter().skip(1).filter(|end| **end <= cut).count()
}

#[test]
#[ignore = "plan 0099 turns this on with its fix: a cut inside a multi-byte character on the last line makes replay fail instead of keeping the whole lines before it"]
fn a_cut_log_always_replays_its_whole_line_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let texts = vec!["é漢🦀 one".to_string(), "two 🦀漢é".to_string()];
    let path = build_log(&dir.path().join("sessions"), &texts);
    let bytes = std::fs::read(&path).unwrap();
    let ends = line_ends(&bytes);
    let cut_path = dir.path().join("cut.jsonl");
    for cut in ends[0]..=bytes.len() {
        std::fs::write(&cut_path, &bytes[..cut]).unwrap();
        let replayed = replay(&cut_path).unwrap_or_else(|e| panic!("cut at {cut}: {e}"));
        assert_eq!(
            replayed.items.len(),
            whole_items_before(&ends, cut),
            "cut at {cut}"
        );
    }
}
