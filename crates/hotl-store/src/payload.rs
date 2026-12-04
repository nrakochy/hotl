use std::borrow::Cow;

use bytes::Bytes;
use hotl_types::{new_ulid, EntryPayload};

use crate::{AppendError, Masker};

/// Discriminant mirroring [`EntryPayload`]'s `#[serde(tag = "kind")]`
/// variants — small enough for validation/telemetry, carries no payload data
/// of its own (commit-protocol.md §Proposal payloads:
/// `PreparedPayload { bytes, kind, rules_epoch }`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Header,
    Item,
    Usage,
    Cancelled,
    Compaction,
    BranchMove,
    Supersede,
    PendingAsk,
    AskResolved,
    Rename,
    Title,
    ModeSet,
    PlanSet,
    EffortSet,
    ModelSet,
    PendingQuestion,
    QuestionResolved,
    Todos,
    GoalSet,
    Cleared,
    /// 0069: a confirmed memory write. Audit only; replay folds nothing.
    MemoryAppended,
    /// 0065: the session's worktree. Log-only, last one wins.
    WorktreeSet,
    ColorSet,
    CwdSet,
    Unknown,
}

impl From<&EntryPayload> for EntryKind {
    fn from(payload: &EntryPayload) -> Self {
        match payload {
            EntryPayload::Header { .. } => EntryKind::Header,
            EntryPayload::Item { .. } => EntryKind::Item,
            EntryPayload::Usage { .. } => EntryKind::Usage,
            EntryPayload::Cancelled { .. } => EntryKind::Cancelled,
            EntryPayload::Compaction { .. } => EntryKind::Compaction,
            EntryPayload::BranchMove { .. } => EntryKind::BranchMove,
            EntryPayload::Supersede { .. } => EntryKind::Supersede,
            EntryPayload::PendingAsk { .. } => EntryKind::PendingAsk,
            EntryPayload::AskResolved { .. } => EntryKind::AskResolved,
            EntryPayload::Rename { .. } => EntryKind::Rename,
            EntryPayload::Title { .. } => EntryKind::Title,
            EntryPayload::ModeSet { .. } => EntryKind::ModeSet,
            EntryPayload::PlanSet { .. } => EntryKind::PlanSet,
            EntryPayload::EffortSet { .. } => EntryKind::EffortSet,
            EntryPayload::ModelSet { .. } => EntryKind::ModelSet,
            EntryPayload::PendingQuestion { .. } => EntryKind::PendingQuestion,
            EntryPayload::QuestionResolved { .. } => EntryKind::QuestionResolved,
            EntryPayload::Todos { .. } => EntryKind::Todos,
            EntryPayload::GoalSet { .. } => EntryKind::GoalSet,
            EntryPayload::Cleared { .. } => EntryKind::Cleared,
            EntryPayload::MemoryAppended { .. } => EntryKind::MemoryAppended,
            EntryPayload::WorktreeSet { .. } => EntryKind::WorktreeSet,
            EntryPayload::ColorSet { .. } => EntryKind::ColorSet,
            EntryPayload::CwdSet { .. } => EntryKind::CwdSet,
            EntryPayload::Unknown => EntryKind::Unknown,
        }
    }
}

/// Bytes that came out of [`mask_json`] — either genuinely masked, or
/// provably clean (the `Cow::Borrowed` fast path, which needs no masking by
/// construction — see `Masker::mask_cow`). The inner `Bytes` is private and
/// this type has no public constructor, so the only way to obtain one is to
/// call `mask_json` (or `prepare_payload`, which calls it). This is what
/// makes "masked before disk" (commit-protocol.md §Proposal payloads) a
/// type-checked invariant rather than a doc comment: a `PreparedPayload`
/// cannot be built from arbitrary, unmasked bytes.
#[derive(Clone, Debug)]
pub struct MaskedBytes(Bytes);

impl MaskedBytes {
    pub fn as_bytes(&self) -> &Bytes {
        &self.0
    }
}

/// An entry payload already serialized and masked, exactly once, upstream of
/// the actor (commit-protocol.md §Proposal payloads). `bytes()` is canon: the
/// actor splices it into the entry envelope verbatim
/// ([`SessionLog::append_prepared`]) and never re-derives it. Fields are
/// private — [`PreparedPayload::new`] is the only constructor, and it can
/// only accept a [`MaskedBytes`], so a caller can't hand-assemble one from
/// raw bytes that skipped masking.
#[derive(Clone, Debug)]
pub struct PreparedPayload {
    bytes: MaskedBytes,
    kind: EntryKind,
    rules_epoch: u32,
}

impl PreparedPayload {
    pub fn new(bytes: MaskedBytes, kind: EntryKind, rules_epoch: u32) -> Self {
        Self {
            bytes,
            kind,
            rules_epoch,
        }
    }

    pub fn bytes(&self) -> &Bytes {
        self.bytes.as_bytes()
    }

    pub fn kind(&self) -> EntryKind {
        self.kind
    }

    pub fn rules_epoch(&self) -> u32 {
        self.rules_epoch
    }
}

pub fn serialize_payload(payload: &EntryPayload) -> serde_json::Result<String> {
    serde_json::to_string(payload)
}

/// Mask an already-serialized payload. Uses [`Masker::mask_cow`]'s fast path:
/// clean `json` is returned without a second allocation (only the original
/// `String`'s buffer moves into `Bytes`). The only producer of
/// [`MaskedBytes`].
pub fn mask_json(masker: &Masker, json: String) -> MaskedBytes {
    if !masker.contains_secret(&json) {
        return MaskedBytes(Bytes::from(json.into_bytes()));
    }
    MaskedBytes(match mask_text_values(masker, &json) {
        Some(masked) => Bytes::from(masked.into_bytes()),
        None => Bytes::from(json.into_bytes()),
    })
}

fn mask_text_values(masker: &Masker, json: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut out = String::with_capacity(json.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && bytes[i] != b'"' {
            i += if bytes[i] == b'\\' { 2 } else { 1 };
        }
        if i >= bytes.len() {
            return Some(masker.apply(json));
        }
        i += 1;
        let end = i;
        let next = bytes[end..].iter().find(|b| !b.is_ascii_whitespace());
        if next == Some(&b':') {
            continue;
        }
        let Ok(text) = serde_json::from_str::<String>(&json[start..end]) else {
            return Some(masker.apply(json));
        };
        if let Cow::Owned(masked) = masker.mask_cow(&text) {
            out.push_str(&json[copied..start]);
            out.push_str(&serde_json::Value::String(masked).to_string());
            copied = end;
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&json[copied..]);
    Some(out)
}

/// Serialize + mask `payload` in one call — the turn-side half of
/// commit-protocol.md §Proposal payloads' split. `rules_epoch` is stamped
/// through unexamined; the caller (the actor) is the one that knows what
/// "current" means.
pub fn prepare_payload(
    payload: &EntryPayload,
    masker: &Masker,
    rules_epoch: u32,
) -> serde_json::Result<PreparedPayload> {
    let json = serialize_payload(payload)?;
    Ok(PreparedPayload::new(
        mask_json(masker, json),
        EntryKind::from(payload),
        rules_epoch,
    ))
}

/// Mint one entry id and splice already-serialized-and-masked payload bytes
/// into the entry envelope verbatim, parented onto `parent`. Free-standing
/// (not `&mut self`) because a causal group chains several entries onto a
/// parent the log has not adopted yet — see [`SessionLog::forward_group`].
pub(crate) fn splice_onto(
    parent: Option<&str>,
    payload_bytes: &Bytes,
    now_ms: u64,
) -> Result<(String, Vec<u8>), AppendError> {
    if !(payload_bytes.starts_with(b"{") && payload_bytes.ends_with(b"}")) {
        return Err(AppendError::Serialize {
            detail: "prepared payload is not a json object".to_string(),
        });
    }
    let id = new_ulid();
    let quoted = |text: &str| serde_json::Value::String(text.to_string()).to_string();
    let parent = parent.map_or_else(|| "null".to_string(), quoted);
    let mut bytes = Vec::with_capacity(payload_bytes.len() + 96);
    bytes.extend_from_slice(b"{\"id\":");
    bytes.extend_from_slice(quoted(&id).as_bytes());
    bytes.extend_from_slice(b",\"parent_id\":");
    bytes.extend_from_slice(parent.as_bytes());
    bytes.extend_from_slice(format!(",\"ts_ms\":{now_ms},\"payload\":").as_bytes());
    bytes.extend_from_slice(payload_bytes);
    bytes.extend_from_slice(b"}\n");
    Ok((id, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use hotl_types::{Item, ToolResultItem};

    /// `payload` is always the last declared field on both `EntryRef` and
    /// `PreparedEntryRef`, so its JSON text runs from right after
    /// `"payload":` to the entry envelope's own closing brace — extracting
    /// that substring (instead of parsing into `serde_json::Value`, which
    /// would normalize away exactly the key-order/escaping/number-formatting
    /// drift this test exists to catch) gives a true byte-for-byte compare.
    fn payload_json_slice(line: &str) -> &str {
        let key = "\"payload\":";
        let start = line.find(key).expect("line has a payload field") + key.len();
        let end = line.rfind('}').expect("line is a JSON object");
        &line[start..end]
    }

    /// Byte-identity, per payload, between the legacy `build_line` path and
    /// the new `PreparedPayload` splice path — task 8's load-bearing proof.
    /// The three callers below cover plain text, escaping-heavy content
    /// (quotes, backslash, newline, unicode) and a multi-KB tool result,
    /// with and without a secret actually present.
    async fn assert_prepared_matches_legacy(payload: EntryPayload, masker: Masker) {
        // Borrow for the new path before `masker` moves into the legacy
        // log below — one masker, same rules on both sides of the comparison.
        let prepared = prepare_payload(&payload, &masker, 0).expect("prepare");

        let dir = tempfile::tempdir().unwrap();
        let mut legacy = SessionLog::create(dir.path(), "m", None, masker, 1000).unwrap();
        legacy.append(&payload, 1001).unwrap();
        let legacy_content = std::fs::read_to_string(legacy.path()).unwrap();
        let legacy_line = legacy_content.lines().nth(1).unwrap(); // skip the header line

        let dir2 = tempfile::tempdir().unwrap();
        let mut prepared_log =
            SessionLog::create(dir2.path(), "m", None, Masker::empty(), 1000).unwrap();
        prepared_log
            .append_prepared(prepared, 1001)
            .await
            .expect("append_prepared");
        let prepared_content = std::fs::read_to_string(prepared_log.path()).unwrap();
        let prepared_line = prepared_content.lines().nth(1).unwrap();

        // ids and parent_ids differ (each log mints its own from an
        // independent header) — the payload bytes, the one thing that must
        // be produced identically by construction, must match exactly.
        assert_eq!(
            payload_json_slice(legacy_line),
            payload_json_slice(prepared_line),
            "payload field must be byte-identical:\n legacy:   {legacy_line}\n prepared: {prepared_line}"
        );
    }

    #[tokio::test]
    async fn prepare_payload_matches_legacy_bytes_for_plain_text() {
        assert_prepared_matches_legacy(
            EntryPayload::Item {
                item: Item::User {
                    text: "plain text, nothing to mask".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            Masker::empty(),
        )
        .await;
    }

    #[tokio::test]
    async fn prepare_payload_matches_legacy_bytes_for_escaping_heavy_content() {
        let masker = Masker::from_vars([(
            "HOTL_T8_ESC_TOKEN".into(),
            r#"esc"ape\d-secret-9999"#.into(),
        )]);
        assert_prepared_matches_legacy(
            EntryPayload::Item {
                item: Item::User {
                    text: "quote \" backslash \\ newline\n tab\t unicode \u{1F600} secret \
                           esc\"ape\\d-secret-9999"
                        .into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            masker,
        )
        .await;
    }

    #[tokio::test]
    async fn prepare_payload_matches_legacy_bytes_for_a_multi_kb_tool_result() {
        let masker = Masker::from_vars([(
            "HOTL_T8_BIG_TOKEN".into(),
            "big-payload-secret-value-123456".into(),
        )]);
        let mut content = "big-payload-secret-value-123456 leaked here\n".repeat(500);
        content.push_str(&"z".repeat(4096));
        assert_prepared_matches_legacy(
            EntryPayload::Item {
                item: Item::ToolResults {
                    results: vec![ToolResultItem {
                        tool_use_id: "t1".into(),
                        content,
                        is_error: false,
                    }],
                },
            },
            masker,
        )
        .await;
    }

    #[test]
    fn entry_kind_mirrors_the_payload_variant() {
        assert_eq!(
            EntryKind::from(&EntryPayload::Item {
                item: Item::User {
                    text: "x".into(),
                    synthetic: None,
                    images: Vec::new()
                }
            }),
            EntryKind::Item
        );
        assert_eq!(
            EntryKind::from(&EntryPayload::Usage {
                usage: Default::default(),
                request_id: None,
            }),
            EntryKind::Usage
        );
    }

    #[tokio::test]
    async fn append_prepared_rejects_invalid_json_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        // `MaskedBytes`'s tuple field is private everywhere except this
        // module and its descendants (this test module included) — exactly
        // the boundary `MaskedBytes` exists to enforce for outside callers.
        let bogus = PreparedPayload::new(
            MaskedBytes(bytes::Bytes::from_static(b"not json")),
            EntryKind::Item,
            0,
        );
        assert!(log.append_prepared(bogus, 2).await.is_err());
    }

    #[test]
    fn masked_bytes_only_comes_from_mask_json() {
        let masker = Masker::empty();
        let masked = mask_json(&masker, "clean".to_string());
        assert_eq!(masked.as_bytes().as_ref(), b"clean");
    }
}
