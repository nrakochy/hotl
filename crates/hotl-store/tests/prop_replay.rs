#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use hotl_store::{replay, Masker, SessionLog};
use hotl_types::{EntryPayload, Item};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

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

fn texts() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec("[a-zé漢🦀 \"\\\\\n\t]{0,12}", 0..4).prop_map(|mut texts| {
        texts.insert(0, "漢é🦀".to_string());
        texts
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/prop_replay.txt"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_log_cut_at_any_byte_never_panics(texts in texts()) {
        let dir = tempfile::tempdir().unwrap();
        let path = build_log(&dir.path().join("sessions"), &texts);
        let bytes = std::fs::read(&path).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        prop_assert!(!text.is_ascii());
        let ends = line_ends(&bytes);
        prop_assert_eq!(ends.len(), texts.len() + 1);
        let cut_path = dir.path().join("cut.jsonl");
        for cut in 0..=bytes.len() {
            std::fs::write(&cut_path, &bytes[..cut]).unwrap();
            let replayed = replay(&cut_path);
            if let Ok(replayed) = &replayed {
                prop_assert!(replayed.items.len() <= texts.len());
            }
            if cut >= ends[0] && text.is_char_boundary(cut) {
                let replayed = replayed.map_err(|e| TestCaseError::fail(format!("cut at {cut}: {e}")))?;
                let whole = whole_items_before(&ends, cut);
                prop_assert_eq!(replayed.items.len(), whole, "cut at {}", cut);
            }
        }
    }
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
