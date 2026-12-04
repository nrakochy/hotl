//! L5 — persistence: one append-only JSONL file per session, written by a
//! dedicated blocking writer thread.
//!
//! The log is permanent by design (log-first spine), which is exactly why
//! secrets are masked **at ingestion, before bytes land**: a later cleanup
//! pass can never reach what was already written.
//!
//! INVARIANT: commit means durable-ack — the writer `sync_data()`s before it
//! acks, and the actor advances its projection only after that ack
//! (`specs/design-docs/commit-protocol.md` §Durability ordering). Enforced by
//! `durable_append_fsyncs_before_it_acks` and, at the engine level, by
//! `hotl-engine/tests/durability.rs`.
//!
//! INVARIANT: a torn trailing line — which the write path can no longer
//! produce (`seal_and_truncate`) — is recovered on read as a warning with only
//! that entry lost, never a hard error. Enforced by
//! `replay_recovers_the_prefix_of_a_torn_final_line`. The same read path
//! warns on a newer `format_version` instead of refusing the log, enforced by
//! `replay_warns_when_the_log_is_from_a_newer_format`.

#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

mod audit;
pub mod capped;
pub mod catalog;
pub mod project;
pub mod retention;
pub mod worktree;

use std::borrow::Cow;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-seams"))]
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use bytes::Bytes;
use hotl_platform::PrivateFs as _;
use hotl_types::{new_ulid, EntryPayload, SessionHeader, FORMAT_VERSION, LOG_WORDS};

/// Ingestion-time sentinel masking: values of secret-named env vars are
/// replaced with `«masked:NAME»` in every serialized entry.
pub struct Masker {
    pairs: Vec<(String, String)>, // (secret value, replacement)
}

const MIN_SECRET_LEN: usize = 8;

const NOT_SECRET_NAMES: [&str; 4] = [
    "SSH_AUTH_SOCK",
    "XAUTHORITY",
    "PASSWORD_STORE_DIR",
    "GPG_AGENT_INFO",
];
const NOT_SECRET_PREFIXES: [&str; 2] = ["GIT_AUTHOR_", "GIT_COMMITTER_"];
const NOT_SECRET_SUFFIXES: [&str; 3] = ["_SOCK", "_DIR", "_PATH"];

pub fn is_secret_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    if NOT_SECRET_NAMES.contains(&upper.as_str())
        || NOT_SECRET_PREFIXES.iter().any(|p| upper.starts_with(p))
        || NOT_SECRET_SUFFIXES.iter().any(|s| upper.ends_with(s))
    {
        return false;
    }
    hotl_types::sanitize::SECRET_NAME_MARKERS
        .iter()
        .any(|marker| {
            upper
                .match_indices(marker)
                .any(|(at, _)| !inside_harmless_word(&upper, marker, at))
        })
}

fn inside_harmless_word(upper: &str, marker: &str, at: usize) -> bool {
    let after = &upper[at..];
    match marker {
        "AUTH" => after.strip_prefix("AUTHOR").is_some_and(|rest| {
            rest.is_empty() || rest.starts_with('_') || rest == "S" || rest.starts_with("S_")
        }),
        "KEY" => {
            after.starts_with("KEYBOARD")
                || after.starts_with("KEYMAP")
                || (at >= 3 && upper.as_bytes()[at - 3..].starts_with(b"MONKEY"))
        }
        _ => false,
    }
}

impl Masker {
    pub fn from_env() -> Self {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut pairs: Vec<(String, String)> = Vec::new();
        for (name, value) in vars {
            if !is_secret_name(&name) {
                continue;
            }
            push_pair(&mut pairs, &name, &value);
        }
        // Longest first so a secret that contains another secret masks whole,
        // and the encoded (longer) form is tried before the raw one.
        pairs.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        Self { pairs }
    }

    pub fn empty() -> Self {
        Self { pairs: Vec::new() }
    }

    /// Register a runtime-acquired secret (e.g. an api-key-helper's output)
    /// under `name`. Same length guard and escaping rules as `from_env`.
    pub fn with_value(mut self, name: &str, value: &str) -> Self {
        push_pair(&mut self.pairs, name, value);
        self.pairs.sort_by_key(|(v, _)| std::cmp::Reverse(v.len()));
        self
    }

    pub fn apply(&self, text: &str) -> String {
        self.mask_cow(text).into_owned()
    }

    /// Borrow-preserving `apply`: a substring-scan gate over every pair
    /// (`contains_secret`) decides up front whether anything matches, so
    /// clean input — the overwhelmingly common case — returns
    /// `Cow::Borrowed` with zero allocation; only text that actually needs a
    /// replacement pays for the copy. Same replacement loop as `apply`
    /// (commit-protocol.md §Proposal payloads: "the clean-input fast path
    /// stays sanctioned ... recast from RegexSet to the shipped exact-substring
    /// masker"). This is provably equivalent to the old always-allocate
    /// `apply`: if `contains_secret` is false, every pair's secret is absent
    /// from `text`, so the replacement loop below would touch nothing anyway.
    pub fn mask_cow<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !self.contains_secret(text) {
            return Cow::Borrowed(text);
        }
        let mut out = text.to_string();
        for (secret, replacement) in &self.pairs {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), replacement);
            }
        }
        Cow::Owned(out)
    }

    pub fn contains_secret(&self, text: &str) -> bool {
        self.pairs
            .iter()
            .any(|(secret, _)| text.contains(secret.as_str()))
    }

    /// Whether any registered secret spans lines (e.g. a raw PEM key) — the
    /// only case a line-by-line scan could miss.
    fn has_multiline_secret(&self) -> bool {
        self.pairs.iter().any(|(secret, _)| secret.contains('\n'))
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .pairs
            .iter()
            .filter_map(|(_, replacement)| {
                replacement
                    .strip_prefix("«masked:")
                    .and_then(|r| r.strip_suffix('»'))
                    .map(str::to_string)
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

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

/// Serialize `payload` alone (not the entry envelope) — the cheap half of
/// proposal build. A single linear serde pass, no per-pair scan, so unlike
/// masking it stays inline regardless of payload size (T3-16 names masking,
/// not serialization, as the O(pairs × len) cost).
/// Blank common credential shapes to `«masked:<shape>»` (0075 D6): a prefix
/// list (`sk-ant-`, `sk-`, GitHub `gh?_`, AWS `AKIA`, Slack `xox?-`) each
/// followed by a run of at least 16 token characters, plus JWTs (`eyJ….….…`),
/// `Bearer <run>` and PEM private-key blocks. Scanned by hand — no regex crate
/// in the tree — and idempotent: the marker is not a shape. Honest about its
/// limit: an unprefixed secret is not a shape this knows.
pub fn mask_token_shapes(text: &str) -> Cow<'_, str> {
    const PREFIXES: [(&str, &str); 13] = [
        ("sk-ant-", "sk-ant"),
        ("sk-", "sk"),
        ("ghp_", "github"),
        ("gho_", "github"),
        ("ghu_", "github"),
        ("ghs_", "github"),
        ("ghr_", "github"),
        ("AKIA", "aws"),
        ("xoxb-", "slack"),
        ("xoxa-", "slack"),
        ("xoxp-", "slack"),
        ("xoxr-", "slack"),
        ("xoxs-", "slack"),
    ];
    const RUN_MIN: usize = 16;
    let bytes = text.as_bytes();
    let is_run = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-';
    // A token never ends in punctuation: `ghp_…nop.` keeps its period.
    let run_end = |from: usize| {
        let mut j = from;
        while j < bytes.len() && is_run(bytes[j]) {
            j += 1;
        }
        while j > from && matches!(bytes[j - 1], b'.' | b'-' | b'_') {
            j -= 1;
        }
        j
    };
    let seg_end = |from: usize| {
        let mut j = from;
        while j < bytes.len()
            && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
        {
            j += 1;
        }
        j
    };
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary {
            if rest.starts_with("-----BEGIN") {
                let end = rest
                    .find("-----END")
                    .and_then(|e| rest[e + 8..].find("-----").map(|k| e + 8 + k + 5))
                    .or_else(|| has_base64_run(&rest[10..], 64).then_some(rest.len()));
                if let Some(end) = end {
                    out.push_str("«masked:pem»");
                    i += end;
                    changed = true;
                    continue;
                }
            }
            if rest.starts_with("Bearer ") {
                let j = run_end(i + 7);
                if j - (i + 7) >= RUN_MIN {
                    out.push_str("Bearer «masked:bearer»");
                    i = j;
                    changed = true;
                    continue;
                }
            }
            if rest.starts_with("eyJ") {
                // Three base64url segments; a real header is 20+ chars and
                // the payload and signature are never a word long.
                let a = seg_end(i);
                if a >= i + 10 && a < bytes.len() && bytes[a] == b'.' {
                    let b = seg_end(a + 1);
                    if b >= a + 1 + 8 && b < bytes.len() && bytes[b] == b'.' {
                        let c = seg_end(b + 1);
                        if c >= b + 1 + 8 {
                            out.push_str("«masked:jwt»");
                            i = c;
                            changed = true;
                            continue;
                        }
                    }
                }
            }
            if let Some((prefix, shape)) = PREFIXES.iter().find(|(p, _)| rest.starts_with(p)) {
                let j = run_end(i + prefix.len());
                if j - (i + prefix.len()) >= RUN_MIN {
                    out.push_str("«masked:");
                    out.push_str(shape);
                    out.push('»');
                    i = j;
                    changed = true;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().expect("in bounds");
        out.push(ch);
        i += ch.len_utf8();
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

fn has_base64_run(text: &str, min: usize) -> bool {
    let mut run = 0;
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=') {
            run += 1;
            if run >= min {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

#[cfg(test)]
mod token_shape_tests {
    use super::mask_token_shapes;

    #[test]
    fn token_shapes_mask_known_prefixes_and_jwt_and_pem() {
        let cases = [
            (
                concat!("key sk-", "ant-api03-ABCDEFGHIJKLMNOPQRSTUV end"),
                "key «masked:sk-ant» end",
            ),
            (concat!("sk-", "proj-ABCDEFGHIJKLMNOPQRSTUV"), "«masked:sk»"),
            (
                concat!("token gh", "p_0123456789abcdefghijklmnop."),
                "token «masked:github».",
            ),
            (concat!("AK", "IAIOSFODNN7EXAMPLE1234"), "«masked:aws»"),
            (
                concat!("xo", "xb-1234567890-abcdefghijklmnop"),
                "«masked:slack»",
            ),
            (
                concat!("jwt ey", "JhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc_def-ghi!"),
                "jwt «masked:jwt»!",
            ),
            (
                "Authorization: Bearer abcdefghijklmnopqrstuvwxyz\n",
                "Authorization: Bearer «masked:bearer»\n",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(mask_token_shapes(input), want, "{input}");
        }
        let pem = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow...\n-----END RSA PRIVATE KEY-----\nafter";
        let out = mask_token_shapes(pem);
        assert_eq!(out, "before\n«masked:pem»\nafter");
        // Unterminated: masked to the end rather than leaked.
        assert_eq!(
            mask_token_shapes(&format!("x -----BEGIN KEY-----\n{}", "Ab+/".repeat(20))),
            "x «masked:pem»"
        );
    }

    #[test]
    fn token_shapes_leave_short_runs_and_prose_alone() {
        for s in [
            "sk-short",
            "the task-manager restarted",
            "ghp_abc",
            "the AKIA budget line",
            "Bearer token",
            "eyJ.only.two",
            "plain prose with no secrets at all",
            "«masked:github» already",
        ] {
            assert!(
                matches!(mask_token_shapes(s), std::borrow::Cow::Borrowed(_)),
                "{s}"
            );
        }
        // A prefix inside a word is not a token (`task-...` is not `sk-...`).
        assert_eq!(
            mask_token_shapes("tasks-abcdefghijklmnopqrstuv"),
            "tasks-abcdefghijklmnopqrstuv"
        );
    }

    #[test]
    fn a_begin_marker_in_prose_does_not_blank_the_rest() {
        let prose = "grep for -----BEGIN in the docs and continue";
        assert!(matches!(
            mask_token_shapes(prose),
            std::borrow::Cow::Borrowed(_)
        ));
        let cut_key = format!("x -----BEGIN KEY-----\n{}", "A".repeat(64));
        assert_eq!(mask_token_shapes(&cut_key), "x «masked:pem»");
    }

    #[test]
    fn token_shapes_are_idempotent() {
        let once = mask_token_shapes(concat!(
            "gh",
            "p_0123456789abcdefghijklmnop and Bearer abcdefghijklmnopqrstuvwxyz"
        ))
        .into_owned();
        let twice = mask_token_shapes(&once).into_owned();
        assert_eq!(once, twice);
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

/// Register `value` under `name` in `pairs` (raw + JSON-encoded forms),
/// skipping values too short to mask safely. Shared by `from_env` (which
/// filters by name marker before calling this) and `with_value` (which
/// registers a specific known secret regardless of its name).
fn push_pair(pairs: &mut Vec<(String, String)>, name: &str, value: &str) {
    if value.len() < MIN_SECRET_LEN || LOG_WORDS.iter().any(|word| word.contains(value)) {
        return;
    }
    let replacement = format!("«masked:{name}»");
    pairs.push((value.to_string(), replacement.clone()));
    let encoded = json_body(value);
    if encoded != value {
        pairs.push((encoded, replacement));
    }
}

/// The inner text of a value's JSON string encoding (the escaped body without
/// the surrounding quotes) — what the raw value looks like inside a
/// serialized log line.
fn json_body(value: &str) -> String {
    let encoded = serde_json::Value::String(value.to_string()).to_string();
    // serde wraps in exactly one quote each side; strip those two, not any
    // quotes that belong to the value itself.
    encoded
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&encoded)
        .to_string()
}

/// How durable an append must be before the writer acks it
/// (commit-protocol.md §Durability ordering, step 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckTier {
    /// `sync_data()` completes before the ack. The only tier canon may use.
    Durable,
    /// The bytes reached the kernel; ack without fsync. Survives a process
    /// crash, not a power loss.
    FlushAndAck,
    /// Ack on enqueue, before the bytes are written. UI telemetry ONLY —
    /// never canon.
    ///
    /// INVARIANT: reaching this tier takes naming it; both canon entry points
    /// (`append`, `append_acked`) are `Durable`. Enforced by
    /// `buffered_tier_does_not_fsync_and_is_never_the_canon_default`.
    Buffered,
}

/// What the writer acks with: the log byte offset just past the entry
/// ("Writer fsyncs, acks with the byte offset").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack {
    pub offset: u64,
}

/// An entry minted, spliced and handed to the writer, whose durability is
/// still outstanding (commit-protocol.md §Pipelined commits). `id` is known
/// eagerly — the mint happens before the write — so a proposer knows its own
/// identity without waiting for durability; `ack` is the one place that
/// entry's fate is ever reported.
///
/// INVARIANT: nothing derived from this entry may advance a projection until
/// `ack` resolves `Ok`. Enforced at the engine level by
/// `a_writer_death_before_fsync_never_leaves_the_projection_ahead_of_the_log`
/// and its pipelined twin.
pub struct Forwarded {
    pub id: String,
    pub ack: tokio::sync::oneshot::Receiver<std::io::Result<Ack>>,
}

/// One-shot fault injection at the writer, so the crash cases in
/// commit-protocol.md's test matrix are deterministic instead of aspirational.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteFault {
    None,
    FailBeforeWrite,
    TearThenFail,
    DropAckBeforeFsync,
}

/// Handle in front of the session's writer thread. The handle mints ids,
/// chains `parent_id`, serializes and masks; the writer owns the `File` and
/// is the only thing that touches it.
///
/// INVARIANT: an ack means the bytes are on disk past `sync_data()`.
/// Enforced by `durable_append_fsyncs_before_it_acks`.
pub struct SessionLog {
    tx: mpsc::Sender<WriterCmd>,
    writer: Option<std::thread::JoinHandle<()>>,
    path: PathBuf,
    /// `Arc`-wrapped so the actor's `SharedDeps` (hotl-engine) can hold a
    /// cheap clone of the same masker the log itself uses for the inline
    /// path — one masking policy, two callers (commit-protocol.md §Proposal
    /// payloads). See [`SessionLog::masker_handle`].
    masker: Arc<Masker>,
    last_id: Option<String>,
    /// `Some(reason)` = log-sealed: read-only, every further append is a
    /// terminal error (commit-protocol.md §Durability ordering).
    sealed: Arc<Mutex<Option<String>>>,
    fsyncs: Arc<AtomicU64>,
    #[cfg(any(test, feature = "test-seams"))]
    seams: Seams,
    pub session_id: String,
    _lock: Option<File>,
    /// Set by `create_ephemeral`: the log's own temp dir, removed after the
    /// writer joins (`Drop` joins first; this field drops last).
    _dir: Option<tempfile::TempDir>,
}

/// Who a new session descends from, and *how far*. The pair is one value
/// because the two halves are never independently correct: an id without a
/// tip means "replay whatever the parent contains whenever you next read it",
/// which is only sound for a parent that is already dead.
///
/// `tip_entry_id: None` = uncapped ancestor replay (the pre-pin behavior);
/// pass it only for a parent no live session is still appending to.
pub struct ParentRef {
    pub session_id: String,
    /// The parent's newest entry at fork time. Ancestor replay stops after it.
    pub tip_entry_id: Option<String>,
    pub inherited_items: Option<u64>,
}

impl ParentRef {
    /// Lineage with no horizon — what every log written before the pin existed
    /// carries. Test-only: production callers know their parent's tip and must
    /// pass it, because a parent whose session is still live will otherwise
    /// rewrite this session's history out from under it.
    #[cfg(test)]
    pub(crate) fn unpinned(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            tip_entry_id: None,
            inherited_items: None,
        }
    }
}

/// Blob ceiling. A tool result already over this is unreadable to a model;
/// the blob is an escape hatch for the log, not an archive.
const BLOB_MAX_BYTES: usize = 8 * 1024 * 1024;

/// FNV-1a over the *raw* id. Not cryptographic — it only has to make two ids
/// that sanitize alike land on different files (T3-17).
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Blob filename for a provider-generated tool-use id.
///
/// INVARIANT: distinct ids always map to distinct filenames, and the same id
/// always maps to the same one. Enforced by
/// `blob_names_never_collide_after_sanitization`.
fn blob_file_name(tool_use_id: &str) -> String {
    let safe: String = tool_use_id
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .take(96) // keep well inside every filesystem's NAME_MAX
        .collect();
    if !safe.is_empty() && safe.len() == tool_use_id.len() {
        // Nothing was stripped and nothing was clamped: the name is already
        // one-to-one, so keep it plain and greppable.
        return format!("{safe}.txt");
    }
    let stem = if safe.is_empty() { "blob" } else { &safe };
    format!("{stem}-{:016x}.txt", fnv1a64(tool_use_id.as_bytes()))
}

impl SessionLog {
    /// Create `<dir>/<ulid>.jsonl` and write the header entry.
    pub fn create(
        dir: &Path,
        model: &str,
        parent: Option<ParentRef>,
        masker: Masker,
        now_ms: u64,
    ) -> std::io::Result<Self> {
        // INVARIANT: the session log, its blobs, and both containing directories
        // are owner-only — the transcript is the most sensitive artifact hotl
        // writes (the whole conversation, every tool result, every file read).
        // Enforced by `log_and_dirs_are_owner_only`.
        // Note: `mode` applies to directories this call *creates*; a pre-existing
        // `sessions/` keeps whatever mode it already had.
        hotl_platform::PRIVATE_FS.create_dir_all(dir)?;
        let session_id = new_ulid();
        let path = dir.join(format!("{session_id}.jsonl"));
        // FromStart, not Append: a fresh, single-writer, never-reopened log
        // written strictly sequentially — append semantics add nothing here. And
        // on Windows an append handle lacks FILE_WRITE_DATA, so the seal path's
        // set_len() truncation of a torn line fails silently; FromStart can
        // truncate on both platforms. (See seal_and_truncate.)
        let file =
            hotl_platform::PRIVATE_FS.create_file_new(&path, hotl_platform::Writes::FromStart)?;
        if let Err(e) = sync_folder(dir) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        let lock = create_owner_lock(&file);
        let offset = file.metadata()?.len();
        let (tx, rx) = mpsc::channel::<WriterCmd>();
        let sealed = Arc::new(Mutex::new(None));
        let fsyncs = Arc::new(AtomicU64::new(0));
        #[cfg(any(test, feature = "test-seams"))]
        let seams = Seams::default();
        let ctx = WriterCtx {
            sealed: Arc::clone(&sealed),
            fsyncs: Arc::clone(&fsyncs),
            #[cfg(any(test, feature = "test-seams"))]
            seams: seams.clone(),
        };
        let writer = std::thread::Builder::new()
            .name(format!("hotl-log-{session_id}"))
            .spawn(move || writer_loop(file, offset, rx, ctx))?;
        let mut log = Self {
            tx,
            writer: Some(writer),
            path,
            masker: Arc::new(masker),
            last_id: None,
            sealed,
            fsyncs,
            #[cfg(any(test, feature = "test-seams"))]
            seams,
            session_id: session_id.clone(),
            _lock: lock,
            _dir: None,
        };
        let (parent_session_id, parent_tip_entry_id, inherited_items) = match parent {
            Some(ParentRef {
                session_id,
                tip_entry_id,
                inherited_items,
            }) => (Some(session_id), tip_entry_id, inherited_items),
            None => (None, None, None),
        };
        log.append(
            &EntryPayload::Header {
                header: SessionHeader {
                    format_version: FORMAT_VERSION,
                    session_id,
                    parent_session_id,
                    parent_tip_entry_id,
                    inherited_items,
                    model: model.to_string(),
                    created_at_ms: now_ms,
                },
            },
            now_ms,
        )?;
        Ok(log)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A log that keeps no session: it lives in its own owner-only temp dir
    /// and takes the dir, its blobs and any sibling logs with it on drop.
    /// Everything that reads the file during the run (recall, eviction, a
    /// child's seed, replay) works unchanged until then.
    pub fn create_ephemeral(
        model: &str,
        parent: Option<ParentRef>,
        masker: Masker,
        now_ms: u64,
    ) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("hotl-ephemeral-")
            .tempdir()?;
        // tempdir() follows the umask; `create` makes this one owner-only.
        let mut log = Self::create(&dir.path().join("sessions"), model, parent, masker, now_ms)?;

        log._dir = Some(dir);
        Ok(log)
    }

    /// The directory the log lives in — what `replay_chain` and a child
    /// builder take.
    pub fn dir(&self) -> &Path {
        self.path
            .parent()
            .expect("a session log always lives in a directory")
    }

    /// A cheap clone of the log's own masker — the handle turn-side proposal
    /// build (hotl-engine's `SharedDeps`) uses to call [`prepare_payload`]
    /// with the exact same rules the inline path masks with
    /// (commit-protocol.md §Proposal payloads: "there is no second masking
    /// policy — only a second, cheap, caller").
    pub fn masker_handle(&self) -> Arc<Masker> {
        Arc::clone(&self.masker)
    }

    /// The dir, path and masked-and-capped bytes for one blob write. Shared by
    /// both entry points so they can never produce different files.
    fn blob_request(&self, tool_use_id: &str, content: &str) -> (PathBuf, PathBuf, Vec<u8>) {
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session");
        let dir = self.path.with_file_name(format!("{stem}.blobs"));
        let path = dir.join(blob_file_name(tool_use_id));
        let mut masked = self.masker.apply(content);
        if masked.len() > BLOB_MAX_BYTES {
            let cut = (0..=BLOB_MAX_BYTES)
                .rev()
                .find(|i| masked.is_char_boundary(*i))
                .unwrap_or(0);
            masked.truncate(cut);
            masked.push_str(
                "\n[truncated: the tool result exceeded the 8MiB blob cap; \
                 re-run the tool with a narrower query to see the rest]\n",
            );
        } else if !masked.ends_with('\n') {
            masked.push('\n');
        }
        (dir, path, masked.into_bytes())
    }

    /// Write an oversized tool result to a masked blob beside the log.
    /// Path: `<log stem>.blobs/<sanitized id>[-<hash>].txt`, 0600 in a 0700
    /// dir, created on first use. Blocking, for callers outside the actor; the
    /// write itself still runs on the writer thread. Returns the blob path.
    ///
    /// INVARIANT: the store owns masking, so a secret in the result never
    /// lands unmasked even in the blob. Enforced by
    /// `blob_is_masked_and_beside_the_log`.
    #[cfg(test)]
    pub fn write_blob(&self, tool_use_id: &str, content: &str) -> std::io::Result<PathBuf> {
        let (dir, path, bytes) = self.blob_request(tool_use_id, content);
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(WriterCmd::Blob {
                dir,
                path,
                bytes,
                ack: AckSink::Blocking(tx),
            })
            .map_err(|_| self.writer_gone())?;
        rx.recv().map_err(|_| self.writer_gone())?
    }

    /// The actor's path: same blob, awaited rather than blocked on. The write
    /// runs on the log's writer thread — a megabyte blob must not stall the
    /// actor task (T1-3).
    pub async fn write_blob_acked(
        &self,
        tool_use_id: &str,
        content: &str,
    ) -> std::io::Result<PathBuf> {
        let (dir, path, bytes) = self.blob_request(tool_use_id, content);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(WriterCmd::Blob {
                dir,
                path,
                bytes,
                ack: AckSink::Async(tx),
            })
            .map_err(|_| self.writer_gone())?;
        rx.await.map_err(|_| self.writer_gone())?
    }

    /// Build the masked, newline-terminated line for `payload` and mint its id.
    /// The chain lives here (single sender, FIFO channel), so the writer never
    /// needs to know about ids.
    fn build_line(
        &mut self,
        payload: &EntryPayload,
        now_ms: u64,
    ) -> std::io::Result<(String, Vec<u8>)> {
        let json = serialize_payload(payload)
            .map_err(|e| std::io::Error::other(format!("serialize entry: {e}")))?;
        let masked = mask_json(&self.masker, json);
        splice_onto(self.last_id.as_deref(), masked.as_bytes(), now_ms)
    }

    /// Append one entry (chained via parent_id), masked, durable. Blocking,
    /// for the bootstrap callers that run before the actor exists
    /// (`hotl/src/agent.rs`). Same `Durable` tier as the actor's path; it
    /// blocks this thread on the writer's ack instead of awaiting it. Takes
    /// the payload by reference — the entry only ever needs a serialized view.
    pub fn append(&mut self, payload: &EntryPayload, now_ms: u64) -> std::io::Result<String> {
        if let Some(reason) = self.seal_reason() {
            return Err(sealed_error(&reason));
        }
        let (id, bytes) = self.build_line(payload, now_ms)?;
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(WriterCmd::Append {
                line: bytes,
                tier: AckTier::Durable,
                ack: AckSink::Blocking(tx),
            })
            .map_err(|_| self.writer_gone())?;
        rx.recv().map_err(|_| self.writer_gone())??;
        self.last_id = Some(id.clone());
        Ok(id)
    }

    pub fn append_all(
        &mut self,
        payloads: &[EntryPayload],
        now_ms: u64,
    ) -> std::io::Result<Vec<String>> {
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(reason) = self.seal_reason() {
            return Err(sealed_error(&reason));
        }
        let previous = self.last_id.clone();
        let mut ids = Vec::with_capacity(payloads.len());
        let mut bytes = Vec::new();
        for payload in payloads {
            match self.build_line(payload, now_ms) {
                Ok((id, line)) => {
                    bytes.extend_from_slice(&line);
                    self.last_id = Some(id.clone());
                    ids.push(id);
                }
                Err(e) => {
                    self.last_id = previous;
                    return Err(e);
                }
            }
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let committed = self
            .tx
            .send(WriterCmd::Append {
                line: bytes,
                tier: AckTier::Durable,
                ack: AckSink::Blocking(tx),
            })
            .map_err(|_| self.writer_gone())
            .and_then(|()| rx.recv().map_err(|_| self.writer_gone())?);
        if let Err(e) = committed {
            self.last_id = previous;
            return Err(e);
        }
        Ok(ids)
    }

    /// The actor's path: "Actor forwards to the writer at an acking tier …
    /// Writer fsyncs, acks with the byte offset" (commit-protocol.md).
    /// The caller advances its projection only after this resolves `Ok`.
    pub async fn append_acked(
        &mut self,
        payload: &EntryPayload,
        now_ms: u64,
    ) -> std::io::Result<Ack> {
        self.append_tiered(payload, now_ms, AckTier::Durable).await
    }

    pub async fn append_tiered(
        &mut self,
        payload: &EntryPayload,
        now_ms: u64,
        tier: AckTier,
    ) -> std::io::Result<Ack> {
        if let Some(reason) = self.seal_reason() {
            return Err(sealed_error(&reason));
        }
        let (id, bytes) = self.build_line(payload, now_ms)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(WriterCmd::Append {
                line: bytes,
                tier,
                ack: AckSink::Async(tx),
            })
            .map_err(|_| self.writer_gone())?;
        let ack = rx.await.map_err(|_| self.writer_gone())??;
        // Only a committed entry advances the chain: a sealed log must not
        // leave `last_id` pointing at a line that was truncated away.
        self.last_id = Some(id);
        Ok(ack)
    }

    fn splice_prepared(
        &mut self,
        payload_bytes: &Bytes,
        now_ms: u64,
    ) -> std::io::Result<(String, Vec<u8>)> {
        splice_onto(self.last_id.as_deref(), payload_bytes, now_ms)
    }

    /// The actor's path for a proposal already serialized and masked by its
    /// proposer (commit-protocol.md §Proposal payloads): mint the id, splice
    /// the envelope, forward to the writer at the `Durable` tier — no
    /// serialization, no masking here. `rules_epoch` staleness is the
    /// caller's business (hotl-engine's `SharedDeps` owns the epoch); this
    /// method trusts it was already checked.
    pub async fn append_prepared(
        &mut self,
        prepared: PreparedPayload,
        now_ms: u64,
    ) -> std::io::Result<Ack> {
        let previous = self.last_id.clone();
        let forwarded = self.forward_prepared(prepared, now_ms)?;
        let acked = match forwarded.ack.await {
            Ok(result) => result,
            Err(_) => Err(self.writer_gone()),
        };
        if acked.is_err() {
            // The `Sync` caller's chain must not advance past a line the
            // writer rolled back (T1-2b) — `forward_prepared` advanced it
            // eagerly for the pipelined caller, who has no such choice.
            self.last_id = previous;
        }
        acked
    }

    /// Mint, splice and forward WITHOUT awaiting the ack — the `Pipelined`
    /// half of commit-protocol.md §Pipelined commits. The queued leaf
    /// (`last_id`) advances at mint, not at ack: "the queued leaf is the id
    /// of the last entry the actor has minted … and it is what the next mint
    /// parents onto" (§Ordering authority). The caller owns the returned ack
    /// channel and MUST NOT advance any projection before it resolves `Ok`.
    pub fn forward_prepared(
        &mut self,
        prepared: PreparedPayload,
        now_ms: u64,
    ) -> std::io::Result<Forwarded> {
        if let Some(reason) = self.seal_reason() {
            return Err(sealed_error(&reason));
        }
        let (id, bytes) = self.splice_prepared(prepared.bytes(), now_ms)?;
        self.forward_line(id, bytes)
    }

    /// Forward a **causal group** — several entries that are one causal event
    /// (commit-protocol.md §Causal groups): the ids are minted and chained
    /// parent→child *inside* the group, their lines are concatenated into
    /// **one** writer message (so: one `write_all`, one `sync_data`, one
    /// ack), and the returned [`Forwarded`] bears the group's **last** entry
    /// id — the ticket a proposer holds. The projection applies the whole
    /// group or none of it, which is exactly what one ack for one message
    /// gives: a torn write rolls the whole run back (see
    /// `a_failed_group_write_leaves_no_entry_of_it_on_disk`).
    ///
    /// An empty group is a caller bug, not a no-op commit: it would have to
    /// return an ack for bytes that do not exist.
    pub fn forward_group(
        &mut self,
        group: Vec<PreparedPayload>,
        now_ms: u64,
    ) -> std::io::Result<Forwarded> {
        if group.is_empty() {
            return Err(std::io::Error::other("an entry group cannot be empty"));
        }
        if let Some(reason) = self.seal_reason() {
            return Err(sealed_error(&reason));
        }
        // The chain is built against a local parent and only committed to
        // `last_id` by `forward_line` below, so a mid-group splice failure
        // leaves the queued leaf exactly where it was.
        let mut parent = self.last_id.clone();
        let mut bytes = Vec::new();
        for prepared in &group {
            let (id, line) = splice_onto(parent.as_deref(), prepared.bytes(), now_ms)?;
            bytes.extend_from_slice(&line);
            parent = Some(id);
        }
        let last = parent.expect("a non-empty group always mints a last id");
        self.forward_line(last, bytes)
    }

    fn forward_line(&mut self, id: String, bytes: Vec<u8>) -> std::io::Result<Forwarded> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(WriterCmd::Append {
                line: bytes,
                tier: AckTier::Durable,
                ack: AckSink::Async(tx),
            })
            .map_err(|_| self.writer_gone())?;
        self.last_id = Some(id.clone());
        Ok(Forwarded { id, ack: rx })
    }

    /// The writer thread is gone (it panicked, or it died mid-commit). Same
    /// terminal shape as any other seal, so callers have one failure mode.
    fn writer_gone(&self) -> std::io::Error {
        let reason = "the log writer stopped before the entry was committed";
        *self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason.to_string());
        sealed_error(reason)
    }

    /// The **queued leaf**: the id of the last entry this handle minted
    /// (commit-protocol.md §Ordering authority). For a `Sync` caller — the
    /// only one that reads this — it is also the durable leaf, since the
    /// chain only advances on a committed entry.
    pub fn last_id(&self) -> Option<&str> {
        self.last_id.as_deref()
    }

    #[cfg(test)]
    pub fn is_sealed(&self) -> bool {
        self.seal_reason().is_some()
    }

    pub fn seal_reason(&self) -> Option<String> {
        self.sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// How many `sync_data()` calls the writer has completed. Test
    /// observability: T1-1 existed partly because nothing could assert an
    /// fsync had happened.
    ///
    /// One per **group commit**, not per entry: under pipelining a queue
    /// depth > 1 collapses into a single sync covering every line in it
    /// (§Pipelined commits). A depth-1 queue — every `Sync` caller — still
    /// counts exactly one per Durable append, which is what every existing
    /// assertion here relies on.
    pub fn fsync_count(&self) -> u64 {
        self.fsyncs.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn inject_fault(&self, fault: WriteFault) {
        self.seams.fault.store(fault_to_u8(fault), Ordering::SeqCst);
    }

    /// Test-only: a detachable arm for [`SessionLog::inject_fault`]. The
    /// crash cases that matter under pipelining land *mid-session*, after
    /// the log has moved into a `SessionDeps`, so the arm has to be taken
    /// while the handle is still in hand.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn fault_injector(&self) -> impl Fn(WriteFault) + Send + Sync + 'static {
        let fault = Arc::clone(&self.seams.fault);
        move |f| fault.store(fault_to_u8(f), Ordering::SeqCst)
    }

    /// Test-only: the live `sync_data()` counter, detachable for the same
    /// reason [`SessionLog::fault_injector`] is — a golden scenario asserts
    /// on it after the log has moved into a session.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn fsync_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.fsyncs)
    }

    /// Test-only: skip the writer's `sync_data()` syscall (both the durable
    /// append path and the blob path) while leaving everything else — the
    /// write itself, the ack, and production control flow — byte-for-byte
    /// unchanged. Isolates the §S1 loop-overhead gate from real disk sync
    /// latency without making the gate meaningless: `fsync_count()` still
    /// increments once per sync *point* even when it's a no-op, so
    /// fsync-count assertions stay valid whether or not this is enabled.
    /// Defaults off; production code never calls this.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn set_sync_noop(&self, enabled: bool) {
        self.seams.sync_noop.store(enabled, Ordering::SeqCst);
    }

    /// Test-only (0033 Task 10): a gate the writer holds *after* a durable
    /// group's write+sync but *before* sending its acks — never on the
    /// `Buffered` arm, whose acks precede the write by design. While closed,
    /// forwarded entries are durable on disk but nobody has been told;
    /// exactly the window a speculative admission dispatch must overlap.
    /// Detachable for the same reason [`SessionLog::fsync_counter`] is.
    /// Defaults open; production code never calls this.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn pause_ack_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.seams.pause_acks)
    }

    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn sync_delay_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.seams.sync_delay_us)
    }
}

/// Mint one entry id and splice already-serialized-and-masked payload bytes
/// into the entry envelope verbatim, parented onto `parent`. Free-standing
/// (not `&mut self`) because a causal group chains several entries onto a
/// parent the log has not adopted yet — see [`SessionLog::forward_group`].
fn splice_onto(
    parent: Option<&str>,
    payload_bytes: &Bytes,
    now_ms: u64,
) -> std::io::Result<(String, Vec<u8>)> {
    if !(payload_bytes.starts_with(b"{") && payload_bytes.ends_with(b"}")) {
        return Err(std::io::Error::other(
            "prepared payload is not a json object",
        ));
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

impl Drop for SessionLog {
    fn drop(&mut self) {
        // Close the channel first, then join: the writer's `recv` returns and
        // the loop exits, so this never blocks on an idle writer.
        let (tx, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.tx, tx));
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// Where an ack goes back to. Two shapes because the log has two callers:
/// the async actor (`append_acked`) and the synchronous bootstrap path in
/// `hotl/src/agent.rs` (`append`), which runs before any actor exists.
enum AckSink<T> {
    Async(tokio::sync::oneshot::Sender<std::io::Result<T>>),
    Blocking(mpsc::SyncSender<std::io::Result<T>>),
}

impl<T> AckSink<T> {
    fn send(self, value: std::io::Result<T>) {
        match self {
            AckSink::Async(tx) => {
                let _ = tx.send(value);
            }
            AckSink::Blocking(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

enum WriterCmd {
    Append {
        line: Vec<u8>,
        tier: AckTier,
        ack: AckSink<Ack>,
    },
    Blob {
        dir: PathBuf,
        path: PathBuf,
        bytes: Vec<u8>,
        ack: AckSink<PathBuf>,
    },
}

/// An append the writer has taken but not yet committed — one member of a
/// group commit's batch.
struct QueuedAppend {
    line: Vec<u8>,
    tier: AckTier,
    ack: AckSink<Ack>,
}

/// The writer thread's shared cells, bundled so [`commit_batch`] can be
/// driven directly in tests (the batching itself is a race against a real
/// thread; the group-commit *property* must not be).
struct WriterCtx {
    sealed: Arc<Mutex<Option<String>>>,
    fsyncs: Arc<AtomicU64>,
    #[cfg(any(test, feature = "test-seams"))]
    seams: Seams,
}

#[cfg(any(test, feature = "test-seams"))]
#[derive(Clone, Default)]
struct Seams {
    fault: Arc<AtomicU8>,
    sync_noop: Arc<AtomicBool>,
    pause_acks: Arc<AtomicBool>,
    sync_delay_us: Arc<AtomicU64>,
}

impl WriterCtx {
    #[cfg(any(test, feature = "test-seams"))]
    fn skip_sync(&self) -> bool {
        self.seams.sync_noop.load(Ordering::SeqCst)
    }

    #[cfg(not(any(test, feature = "test-seams")))]
    fn skip_sync(&self) -> bool {
        false
    }

    fn seal_now(&self, reason: String) {
        *self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason);
    }

    fn seal_reason(&self) -> Option<String> {
        self.sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(any(test, feature = "test-seams"))]
fn fault_to_u8(f: WriteFault) -> u8 {
    match f {
        WriteFault::None => 0,
        WriteFault::FailBeforeWrite => 1,
        WriteFault::TearThenFail => 2,
        WriteFault::DropAckBeforeFsync => 3,
    }
}

/// One-shot: reading a fault clears it, so a test can seal a log and then keep
/// asserting on the sealed state without re-arming.
#[cfg(any(test, feature = "test-seams"))]
fn take_fault(fault: &AtomicU8) -> WriteFault {
    match fault.swap(0, Ordering::SeqCst) {
        1 => WriteFault::FailBeforeWrite,
        2 => WriteFault::TearThenFail,
        3 => WriteFault::DropAckBeforeFsync,
        _ => WriteFault::None,
    }
}

#[cfg(all(test, unix))]
thread_local! {
    static DIR_SYNCS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(unix)]
fn sync_folder(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    DIR_SYNCS.with(|s| s.borrow_mut().push(dir.to_path_buf()));
    folder_sync_result(File::open(dir)?.sync_all())
}

#[cfg(not(unix))]
fn sync_folder(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

fn create_owner_lock(file: &File) -> Option<File> {
    take_owner_lock(file, 20, std::time::Duration::from_millis(5))
}

#[allow(clippy::disallowed_methods)]
fn take_owner_lock(file: &File, tries: u32, gap: std::time::Duration) -> Option<File> {
    let handle = file.try_clone().ok()?;
    for attempt in 0..tries {
        if attempt > 0 {
            std::thread::sleep(gap);
        }
        match hotl_platform::try_lock_exclusive(&handle) {
            Ok(true) => return Some(handle),
            Ok(false) => {}
            Err(_) => return None,
        }
    }
    None
}

#[cfg(unix)]
fn folder_sync_result(synced: std::io::Result<()>) -> std::io::Result<()> {
    match synced {
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

fn sealed_error(reason: &str) -> std::io::Error {
    std::io::Error::other(format!(
        "session log is sealed: {reason}. Everything committed before the failure is \
         intact on disk and replays normally; this session accepts no further writes. \
         Free space (or fix the disk) and start a new session with `hotl -r <id>` to \
         continue from this log."
    ))
}

/// The one thread that touches the log file — a dedicated OS thread, not a
/// tokio task, so the `sync_data` stall never lands on an executor worker
/// (T1-3). That much is a property of how `create` spawns it rather than one a
/// test asserts; for what an ack *means*, see `SessionLog`'s INVARIANT.
fn writer_loop(mut file: File, mut offset: u64, rx: mpsc::Receiver<WriterCmd>, ctx: WriterCtx) {
    let mut batch: Vec<QueuedAppend> = Vec::new();
    while let Ok(cmd) = rx.recv() {
        // Windowless group commit (commit-protocol.md §Pipelined commits):
        // after blocking on the first command, take everything that already
        // arrived. No timer and no waiting for a batch to fill — an empty
        // queue commits immediately, so this adds no loss window.
        let mut queued = vec![cmd];
        while let Ok(more) = rx.try_recv() {
            queued.push(more);
        }
        for cmd in queued {
            match cmd {
                WriterCmd::Append { line, tier, ack } => {
                    batch.push(QueuedAppend { line, tier, ack })
                }
                // Blobs ride the same thread as the log: a blob is durable
                // before the entry that points at it can be, and the actor
                // never pays a megabyte write on its own task. A blob is a
                // different file, so it cannot join the group — the appends
                // ahead of it commit first, keeping arrival order intact.
                WriterCmd::Blob {
                    dir,
                    path,
                    bytes,
                    ack,
                } => {
                    if !commit_batch(&mut file, &mut offset, std::mem::take(&mut batch), &ctx) {
                        return;
                    }
                    ack.send(write_blob_file(&dir, &path, &bytes, ctx.skip_sync()));
                }
            }
        }
        if !commit_batch(&mut file, &mut offset, std::mem::take(&mut batch), &ctx) {
            return;
        }
    }
}

/// Commit one group: `write_all` every line, `sync_data` **once**, then ack
/// each entry with its own byte offset. One `sync_data` on the fd covers all
/// previously written bytes, so every ack still strictly follows a sync
/// covering its bytes (commit-protocol.md §Durability ordering) — the batch
/// is whatever already arrived, never a window the writer waited out.
///
/// INVARIANT: nothing in a batch is acked unless the whole batch is on disk
/// past one `sync_data`; a failure anywhere rolls the file back to the last
/// *acked* offset and fails every entry in the batch. Enforced by
/// `a_failed_write_in_a_batch_seals_and_fails_every_entry_in_it` and
/// `a_writer_death_before_the_group_sync_acks_nothing_in_the_batch`.
///
/// Returns `false` when the writer must stop (the SIGKILL-equivalent fault).
#[allow(clippy::disallowed_methods)]
fn commit_batch(
    file: &mut File,
    offset: &mut u64,
    batch: Vec<QueuedAppend>,
    ctx: &WriterCtx,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    if let Some(reason) = ctx.seal_reason() {
        for entry in batch {
            entry.ack.send(Err(sealed_error(&reason)));
        }
        return true;
    }
    // One-shot, and read once per group: with a queue depth of 1 (every
    // `Sync` caller) this is exactly the per-command check it replaces.
    #[cfg(any(test, feature = "test-seams"))]
    let fault = take_fault(&ctx.seams.fault);
    let mut durable = false;
    let mut written = *offset;
    // (ack sink, this entry's own end-of-line offset), filled as the lines go
    // down — nothing is sent until the sync below succeeds.
    let mut acks: Vec<(AckSink<Ack>, u64)> = Vec::with_capacity(batch.len());
    let mut rest = batch.into_iter();
    while let Some(QueuedAppend { line, tier, ack }) = rest.next() {
        if tier == AckTier::Buffered {
            // Telemetry: ack on enqueue, write on a best-effort basis.
            // NEVER canon — nothing in the engine reaches this arm. It never
            // moves the rollback point: only a synced group does, which also
            // means a later failure in the same group can roll these bytes
            // away *after* they were acked. That is exactly what this tier
            // trades for its ack ("ack on enqueue, before the bytes are
            // written"), and it is why canon may never use it.
            ack.send(Ok(Ack {
                offset: written + line.len() as u64,
            }));
            if file.write_all(&line).is_ok() {
                written += line.len() as u64;
            }
            continue;
        }
        #[cfg(not(any(test, feature = "test-seams")))]
        let failure = file.write_all(&line).err().map(|e| e.to_string());
        #[cfg(any(test, feature = "test-seams"))]
        let failure = match fault {
            WriteFault::FailBeforeWrite => Some("no space left on device".to_string()),
            WriteFault::TearThenFail => {
                let half = line.len() / 2;
                let _ = file.write_all(&line[..half]); // the torn line
                Some("no space left on device".to_string())
            }
            WriteFault::DropAckBeforeFsync => {
                // "Kill -9 between writer receive and fsync": the bytes may or
                // may not have reached the platter, and no ack ever comes —
                // for this entry OR for the ones already written into the same
                // unsynced group. Dropping every sink here is the whole point.
                let _ = file.write_all(&line);
                return false; // the writer is gone, exactly as after SIGKILL
            }
            WriteFault::None => file.write_all(&line).err().map(|e| e.to_string()),
        };
        if let Some(reason) = failure {
            seal_and_truncate(file, *offset, &|r| ctx.seal_now(r), &reason);
            fail_all(
                acks,
                std::iter::once(ack).chain(rest.map(|q| q.ack)),
                &reason,
            );
            return true;
        }
        durable |= tier == AckTier::Durable;
        written += line.len() as u64;
        acks.push((ack, written));
    }
    if durable {
        if !ctx.skip_sync() {
            if let Err(e) = file.sync_data() {
                // T1-1: the sync is the commit. A group that cannot be synced
                // is not durable, so nothing in it may ack.
                let reason = e.to_string();
                seal_and_truncate(file, *offset, &|r| ctx.seal_now(r), &reason);
                fail_all(acks, std::iter::empty(), &reason);
                return true;
            }
        }
        // A no-op'd sync is still a sync *point*: fsync_count() counts points,
        // not syscalls, so counter-based assertions stay meaningful under the
        // seam (see `set_sync_noop`).
        ctx.fsyncs.fetch_add(1, Ordering::SeqCst);
        #[cfg(any(test, feature = "test-seams"))]
        let delay_us = ctx.seams.sync_delay_us.load(Ordering::SeqCst);
        #[cfg(any(test, feature = "test-seams"))]
        if delay_us > 0 {
            std::thread::sleep(std::time::Duration::from_micros(delay_us));
        }
        // Test-only gate (0033 Task 10): the group is durable on disk, but
        // the acks are withheld until the gate opens. Never reached by the
        // `Buffered` arm — its acks went out before the write, by design.
        #[cfg(any(test, feature = "test-seams"))]
        while ctx.seams.pause_acks.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    *offset = written;
    for (ack, end) in acks {
        ack.send(Ok(Ack { offset: end }));
    }
    true
}

/// Fail every entry of a group: the ones already written into it (never
/// acked, so never committed) plus the ones that never got their turn.
fn fail_all(
    written: Vec<(AckSink<Ack>, u64)>,
    unwritten: impl Iterator<Item = AckSink<Ack>>,
    reason: &str,
) {
    for (ack, _) in written {
        ack.send(Err(sealed_error(reason)));
    }
    for ack in unwritten {
        ack.send(Err(sealed_error(reason)));
    }
}

/// The writer thread's half: all blob filesystem work in one place.
fn write_blob_file(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    skip_sync: bool,
) -> std::io::Result<PathBuf> {
    hotl_platform::PRIVATE_FS.create_dir_all(dir)?;
    let mut f = hotl_platform::PRIVATE_FS.create_file_truncate(path)?;
    f.write_all(bytes)?;
    if !skip_sync {
        f.sync_data()?;
    }
    Ok(path.to_path_buf())
}

/// Roll the file back to the last acked offset and seal.
///
/// INVARIANT: a failed write is never observable as a torn trailing line — the
/// file is rolled back to the last acked offset before the error is returned,
/// so the half-written bytes are gone before the next reader can ever see them
/// (T1-2b). Enforced by `disk_full_seals_the_log_and_leaves_no_torn_entry` and
/// `a_sealed_log_never_advances_the_parent_chain`.
fn seal_and_truncate(file: &mut File, good_offset: u64, seal_now: &impl Fn(String), reason: &str) {
    let _ = file.set_len(good_offset);
    let _ = file.sync_data();
    seal_now(reason.to_string());
}

mod replay;
pub use audit::audit_secrets;
pub use catalog::{list_sessions, summaries, SessionSummary};
pub use replay::{ancestor_ids, replay, replay_chain, session_parent, Replayed, LINEAGE_DEPTH_CAP};

pub fn session_name(path: &Path) -> Option<String> {
    catalog::scan_one(path)?.name
}

pub fn session_title(path: &Path) -> Option<String> {
    catalog::scan_one(path)?.title
}

pub fn session_worktree(path: &Path) -> Option<(String, String)> {
    catalog::scan_one(path)?.worktree
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogHead {
    pub parent: Option<String>,
    pub fork: bool,
    pub cwd: Option<String>,
    pub label: Option<String>,
}

pub fn log_head(path: &Path) -> Option<LogHead> {
    let scanned = catalog::scan_one(path)?;
    Some(LogHead {
        parent: scanned.parent,
        fork: scanned.fork,
        cwd: scanned.cwd,
        label: scanned.name.or(scanned.title),
    })
}

pub fn session_label_from_tail(path: &Path) -> Option<String> {
    let scanned = catalog::scan_one(path)?;
    scanned.name.or(scanned.title)
}

pub fn newest_continuation(dir: &Path, session_id: &str) -> String {
    let mut continuations: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for summary in catalog::summaries(dir) {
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
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_new_log_takes_its_lock_once_a_brief_look_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let file = File::create(&path).unwrap();
        let looker = File::open(&path).unwrap();
        assert!(matches!(
            hotl_platform::try_lock_exclusive(&looker),
            Ok(true)
        ));
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(looker);
        });
        let lock = create_owner_lock(&file);
        release.join().unwrap();
        assert!(lock.is_some());
        let other = File::open(&path).unwrap();
        assert!(matches!(
            hotl_platform::try_lock_exclusive(&other),
            Ok(false)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_synced_does_not_stop_a_new_log() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::Unsupported, ErrorKind::InvalidInput] {
            assert!(
                folder_sync_result(Err(Error::from(kind))).is_ok(),
                "{kind:?}"
            );
        }
        assert_eq!(
            folder_sync_result(Err(Error::from(ErrorKind::Other)))
                .unwrap_err()
                .kind(),
            ErrorKind::Other
        );
        assert!(folder_sync_result(Ok(())).is_ok());
    }

    use super::*;
    use hotl_types::{Entry, Item, Todo, ToolResultItem};

    #[test]
    fn fnv1a64_matches_the_published_test_values() {
        for (input, want) in [
            (&b""[..], 0xcbf2_9ce4_8422_2325_u64),
            (b"a", 0xaf63_dc4c_8601_ec8c),
            (b"foobar", 0x8594_4171_f739_67e8),
        ] {
            assert_eq!(fnv1a64(input), want, "{input:?}");
        }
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
    fn log_appends_chain_and_masks_secrets() {
        // A "secret" that will appear in a tool result.
        let masker =
            Masker::from_vars([("HOTL_TEST_API_KEY".into(), "sk-super-secret-12345".into())]);
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "test-model", None, masker, 1000).unwrap();

        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: "here is the key: sk-super-secret-12345".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            1001,
        )
        .unwrap();

        let content = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            !content.contains("sk-super-secret-12345"),
            "secret leaked into the log"
        );
        assert!(content.contains("«masked:HOTL_TEST_API_KEY»"));

        // Entries chain: line 2's parent is line 1's id.
        let lines: Vec<Entry> = content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(matches!(lines[0].payload, EntryPayload::Header { .. }));
        assert_eq!(lines[1].parent_id.as_ref(), Some(&lines[0].id));
    }

    #[test]
    fn with_value_masks_runtime_secret() {
        let m = Masker::empty().with_value("HOTL_API_KEY_HELPER", "vk-live-12345678");
        assert_eq!(
            m.apply("key is vk-live-12345678."),
            "key is «masked:HOTL_API_KEY_HELPER»."
        );
    }

    #[test]
    fn with_value_ignores_short_values() {
        // below MIN_SECRET_LEN — masking "ok" would shred ordinary text
        let m = Masker::empty().with_value("X", "short");
        assert_eq!(m.apply("short stays"), "short stays");
    }

    #[test]
    fn masks_secrets_with_json_special_chars() {
        // A secret with a quote and a backslash: it serializes escaped in the
        // log line, so raw-substring masking used to miss it (H-05).
        let masker = Masker::from_vars([("HOTL_TEST_TOKEN".into(), r#"p@ss"w0rd\x"#.into())]);
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: r#"key is p@ss"w0rd\x"#.into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2,
        )
        .unwrap();
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            !content.contains(r#"p@ss\"w0rd\\x"#),
            "escaped secret leaked"
        );
        assert!(!content.contains("w0rd"), "secret body leaked in any form");
        assert!(content.contains("«masked:HOTL_TEST_TOKEN»"));
    }

    /// The whole point of the cheap rung: the projection shrinks, the log
    /// does not. `recall` reads the log, so the bytes have to still be there.
    #[test]
    fn cleared_entry_replaces_result_content_in_the_projection_and_keeps_the_log_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: "find it".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2,
        )
        .unwrap();
        log.append(
            &EntryPayload::Item {
                item: Item::ToolResults {
                    results: vec![
                        ToolResultItem {
                            tool_use_id: "t1".into(),
                            content: "SEVEN-THOUSAND-LINE-HAYSTACK".into(),
                            is_error: false,
                        },
                        ToolResultItem {
                            tool_use_id: "t2".into(),
                            content: "kept verbatim".into(),
                            is_error: false,
                        },
                    ],
                },
            },
            3,
        )
        .unwrap();
        log.append(
            &EntryPayload::Cleared {
                ids: vec!["t1".into()],
            },
            4,
        )
        .unwrap();

        let replayed = replay(log.path()).expect("replay");
        let Item::ToolResults { results } = &replayed.items[1] else {
            panic!("expected the results item, got {:?}", replayed.items[1]);
        };
        assert!(
            results[0]
                .content
                .starts_with("<cleared tool_use_id=\"t1\""),
            "t1 is a stub: {}",
            results[0].content
        );
        assert!(results[0].content.contains("bytes=28"), "size is named");
        assert!(results[0].content.contains("turn=1"), "turn is named");
        assert!(
            !results[0].content.contains("HAYSTACK"),
            "the projection no longer carries the body"
        );
        assert_eq!(results[1].content, "kept verbatim", "t2 is untouched");
        assert!(replayed.warnings.is_empty());

        let on_disk = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            on_disk.contains("SEVEN-THOUSAND-LINE-HAYSTACK"),
            "the log keeps everything — that is what recall reads"
        );
    }

    #[test]
    fn blob_is_masked_and_beside_the_log() {
        let masker = Masker::from_vars([("HOTL_BLOB_SECRET".into(), "sk-topsecret-value".into())]);
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        let p = log
            .write_blob("toolu_1", "before sk-topsecret-value after")
            .unwrap();
        let on_disk = std::fs::read_to_string(&p).unwrap();
        assert!(
            !on_disk.contains("sk-topsecret-value"),
            "secret leaked into the blob"
        );
        assert!(on_disk.contains("«masked:HOTL_BLOB_SECRET»"));
        assert!(p.parent().unwrap().to_string_lossy().ends_with(".blobs"));
    }

    #[test]
    fn audit_finds_pre_masking_leaks() {
        let dir = tempfile::tempdir().unwrap();
        // A log written before `leaked-value-9` became a secret.
        std::fs::write(
            dir.path().join("old.jsonl"),
            r#"{"text":"key is leaked-value-9"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("clean.jsonl"), r#"{"text":"nothing here"}"#).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "leaked-value-9").unwrap();

        let masker = Masker {
            pairs: vec![("leaked-value-9".into(), "«masked:X»".into())],
        };
        let hits = audit_secrets(dir.path(), &masker);
        assert_eq!(hits.len(), 1, "only the jsonl with the live secret");
        assert!(hits[0].ends_with("old.jsonl"));
        assert!(audit_secrets(dir.path(), &Masker::empty()).is_empty());
    }

    #[test]
    fn the_masker_names_its_secrets_and_never_their_values() {
        let masker = Masker::empty()
            .with_value("B_TOKEN", "value-b-123")
            .with_value("A_KEY", "value-\"a\"-123")
            .with_value("SHORT_KEY", "tiny");
        assert_eq!(masker.names(), vec!["A_KEY", "B_TOKEN"]);
        assert!(Masker::empty().names().is_empty());
    }

    #[test]
    fn rename_replays_last_one_wins_and_names_the_listing() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let path = log.path().to_path_buf();
        log.append(
            &EntryPayload::Rename {
                name: "first".into(),
            },
            2,
        )
        .unwrap();
        log.append(
            &EntryPayload::Rename {
                name: "second".into(),
            },
            3,
        )
        .unwrap();

        let replayed = replay(&path).unwrap();
        assert_eq!(replayed.name.as_deref(), Some("second"));
        assert!(replayed.items.is_empty(), "rename is not a projection item");
        assert_eq!(session_name(&path).as_deref(), Some("second"));
    }

    /// 0065 T3: the worktree rides the log like a name — last one wins,
    /// never a projection item, the two-null tombstone clears it, and the
    /// cheap reader agrees with replay.
    #[test]
    fn worktree_set_replays_last_one_wins_and_never_enters_the_projection() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let path = log.path().to_path_buf();
        assert_eq!(session_worktree(&path), None);
        log.append(
            &EntryPayload::WorktreeSet {
                path: Some("/r/.git/hotl-worktrees/a".into()),
                branch: Some("a".into()),
            },
            2,
        )
        .unwrap();
        log.append(
            &EntryPayload::WorktreeSet {
                path: Some("/r/.git/hotl-worktrees/b".into()),
                branch: Some("b".into()),
            },
            3,
        )
        .unwrap();
        let replayed = replay(&path).unwrap();
        assert_eq!(
            replayed.worktree,
            Some(("/r/.git/hotl-worktrees/b".into(), "b".into()))
        );
        assert!(
            replayed.items.is_empty(),
            "worktree_set is not a projection item"
        );
        assert_eq!(session_worktree(&path), replayed.worktree);
        // A child inherits it, and a child's tombstone wins over the parent.
        let mut child = SessionLog::create(
            dir.path(),
            "m",
            Some(ParentRef {
                session_id: log.session_id.clone(),
                tip_entry_id: None,
                inherited_items: None,
            }),
            Masker::empty(),
            4,
        )
        .unwrap();
        let child_path = child.path().to_path_buf();
        assert_eq!(
            replay_chain(dir.path(), &child.session_id)
                .unwrap()
                .worktree,
            Some(("/r/.git/hotl-worktrees/b".into(), "b".into()))
        );
        child
            .append(
                &EntryPayload::WorktreeSet {
                    path: None,
                    branch: None,
                },
                5,
            )
            .unwrap();
        assert_eq!(
            replay_chain(dir.path(), &child.session_id)
                .unwrap()
                .worktree,
            None
        );
        assert_eq!(
            session_worktree(&child_path),
            None,
            "the tombstone folds to none"
        );
        // A big log: the scan still finds the last one.
        let filler = "y".repeat(4096);
        for _ in 0..64 {
            log.append(
                &EntryPayload::Item {
                    item: Item::User {
                        text: filler.clone(),
                        synthetic: None,
                        images: Vec::new(),
                    },
                },
                6,
            )
            .unwrap();
        }
        assert_eq!(session_worktree(&path).map(|w| w.1), Some("b".into()));
    }

    #[test]
    fn unset_session_has_no_todos() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        assert_eq!(replay(log.path()).unwrap().todos, Vec::<Todo>::new());
    }

    #[test]
    fn unset_session_has_no_mode() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        assert_eq!(replay(log.path()).unwrap().mode, None);
    }

    #[test]
    fn unnamed_session_has_no_name() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        assert_eq!(session_name(log.path()), None);
        assert_eq!(replay(log.path()).unwrap().name, None);
    }

    #[tokio::test]
    async fn durable_append_fsyncs_before_it_acks() {
        let dir = tempfile::tempdir().unwrap();
        // `create` writes the header through the same path: 1 fsync already.
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        assert_eq!(
            log.fsync_count(),
            1,
            "the header must be durable before create returns"
        );

        let ack = log
            .append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .expect("append");
        assert_eq!(
            log.fsync_count(),
            2,
            "every Durable append fsyncs exactly once"
        );

        // "acks with the byte offset": the ack names the end of the file on disk.
        let on_disk = std::fs::metadata(log.path()).unwrap().len();
        assert_eq!(
            ack.offset, on_disk,
            "ack offset must be the post-write file length"
        );
        // ...and the bytes are already readable, i.e. the ack came after the write.
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(content.lines().count(), 2);
    }

    fn seed_payloads() -> Vec<EntryPayload> {
        vec![
            EntryPayload::Rename {
                name: "first".into(),
            },
            EntryPayload::Item {
                item: Item::User {
                    text: "second \"quoted\" line".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            EntryPayload::Rename {
                name: "third".into(),
            },
        ]
    }

    #[test]
    fn append_all_costs_one_fsync_and_keeps_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let header_id = log.last_id().unwrap().to_string();
        let before = log.fsync_count();

        let ids = log.append_all(&seed_payloads(), 2).expect("append_all");

        assert_eq!(log.fsync_count(), before + 1);
        assert_eq!(ids.len(), 3);
        assert_eq!(log.last_id(), Some(ids[2].as_str()));
        let entries: Vec<Entry> = std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .skip(1)
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let on_disk: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(on_disk, ids.iter().map(String::as_str).collect::<Vec<_>>());
        let parents: Vec<Option<&str>> = entries.iter().map(|e| e.parent_id.as_deref()).collect();
        assert_eq!(
            parents,
            vec![
                Some(header_id.as_str()),
                Some(ids[0].as_str()),
                Some(ids[1].as_str())
            ]
        );
        let payloads: Vec<EntryPayload> = entries.into_iter().map(|e| e.payload).collect();
        assert_eq!(payloads, seed_payloads());

        assert!(log.append_all(&[], 3).unwrap().is_empty());
        assert_eq!(log.fsync_count(), before + 1);
    }

    fn with_ids_numbered(content: &str) -> String {
        let mut out = content.to_string();
        for (n, line) in content.lines().enumerate() {
            let entry: Entry = serde_json::from_str(line).unwrap();
            out = out.replace(&entry.id, &format!("#{n}"));
            if let EntryPayload::Header { header } = &entry.payload {
                out = out.replace(&header.session_id, "#session");
            }
        }
        out
    }

    #[test]
    fn append_all_bytes_equal_the_same_appends_one_by_one() {
        let masker = || Masker::empty().with_value("APPEND_ALL_TOKEN", "tok-append-all-1234");
        let mut payloads = seed_payloads();
        payloads.push(EntryPayload::Rename {
            name: "has tok-append-all-1234 inside".into(),
        });

        let one_dir = tempfile::tempdir().unwrap();
        let mut one = SessionLog::create(one_dir.path(), "m", None, masker(), 1).unwrap();
        for payload in &payloads {
            one.append(payload, 2).unwrap();
        }
        let all_dir = tempfile::tempdir().unwrap();
        let mut all = SessionLog::create(all_dir.path(), "m", None, masker(), 1).unwrap();
        all.append_all(&payloads, 2).unwrap();

        let one_bytes = std::fs::read_to_string(one.path()).unwrap();
        let all_bytes = std::fs::read_to_string(all.path()).unwrap();
        assert!(!all_bytes.contains("tok-append-all-1234"));
        assert_eq!(with_ids_numbered(&all_bytes), with_ids_numbered(&one_bytes));
    }

    #[tokio::test]
    async fn buffered_tier_does_not_fsync_and_is_never_the_canon_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();

        log.append_tiered(
            &EntryPayload::Rename {
                name: "tele".into(),
            },
            2,
            AckTier::Buffered,
        )
        .await
        .expect("buffered append");
        assert_eq!(
            log.fsync_count(),
            before,
            "Buffered must not fsync — it is telemetry"
        );

        // The canon entry points are Durable, so a caller cannot reach Buffered by
        // accident: it takes naming the tier.
        log.append_acked(
            &EntryPayload::Rename {
                name: "canon".into(),
            },
            3,
        )
        .await
        .expect("append");
        assert_eq!(log.fsync_count(), before + 1, "append_acked is Durable");
        let mut sync_log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 4).unwrap();
        let before = sync_log.fsync_count();
        sync_log
            .append(
                &EntryPayload::Rename {
                    name: "canon".into(),
                },
                5,
            )
            .unwrap();
        assert_eq!(
            before + 1,
            sync_log.fsync_count(),
            "the blocking append is Durable too"
        );
    }

    /// 0033 Task 10 seam: a paused writer holds a durable group's acks —
    /// the bytes are written and synced, but nobody is told — and releases
    /// them the moment the gate opens. The admission-overlap scenarios in
    /// hotl-testkit stand on exactly this window.
    #[test]
    fn a_paused_writer_withholds_acks_and_releases_them_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 0).unwrap();
        let gate = log.pause_ack_handle();
        gate.store(true, Ordering::SeqCst);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = log.append(
                &EntryPayload::Rename {
                    name: "held".into(),
                },
                0,
            );
            let _ = done_tx.send(result.is_ok());
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "a closed gate must withhold the ack"
        );
        gate.store(false, Ordering::SeqCst);
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the ack must release once the gate opens"),
            "the released append must have succeeded"
        );
    }

    /// §S1 loop-overhead gate seam: with the sync no-op'd, `fsync_count()`
    /// must still increment once per Durable append — the counter tracks
    /// sync *points*, not completed syscalls, so a benchmark that disables
    /// the real `sync_data()` call doesn't also quietly break every
    /// fsync-count assertion (`buffered_tier_does_not_fsync_and_is_never_the_canon_default`
    /// and friends).
    #[tokio::test]
    async fn sync_noop_still_increments_fsync_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.set_sync_noop(true);
        let before = log.fsync_count();

        let ack = log
            .append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .expect("append");
        assert_eq!(
            log.fsync_count(),
            before + 1,
            "a no-op'd sync must still count as one sync point"
        );
        // The write itself is unaffected — only the fsync syscall is skipped.
        let on_disk = std::fs::metadata(log.path()).unwrap().len();
        assert_eq!(ack.offset, on_disk);
        assert!(std::fs::read_to_string(log.path())
            .unwrap()
            .contains("\"one\""));
    }

    /// The seam defaults off: a log that never calls `set_sync_noop` behaves
    /// exactly as before (belt on top of every other fsync test, which all
    /// construct logs without touching the seam).
    #[tokio::test]
    async fn sync_noop_defaults_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();
        log.append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .expect("append");
        assert_eq!(
            log.fsync_count(),
            before + 1,
            "an untouched log still fsyncs for real"
        );
    }

    /// The seam also covers the blob path (brief: "blob sync at ~714") —
    /// no-op'd or not, a blob write must still land the right masked bytes
    /// at the right path.
    #[tokio::test]
    async fn sync_noop_applies_to_blob_writes_without_changing_their_content() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.set_sync_noop(true);
        let path = log
            .write_blob_acked("toolu_1", "blob body")
            .await
            .expect("blob write");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "blob body\n");
    }

    /// WriteFault behavior must be unaffected by the sync-noop seam: a
    /// disk-full fault still seals the log the same way whether or not
    /// `set_sync_noop` is enabled (the fault check in `writer_loop` runs
    /// before the sync-noop branch, so the two must never interact).
    #[tokio::test]
    async fn write_fault_still_seals_the_log_with_sync_noop_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.set_sync_noop(true);
        log.inject_fault(WriteFault::FailBeforeWrite);
        let err = log
            .append_acked(&EntryPayload::Rename { name: "x".into() }, 2)
            .await
            .expect_err("the fault must still fail the append");
        assert!(err.to_string().contains("session log is sealed"));
        assert!(log.is_sealed());
    }

    #[tokio::test]
    async fn appends_keep_channel_order_under_interleaving() {
        // The writer is one thread behind one FIFO channel, so N appends land in
        // send order with no external sequencing — the property that lets the
        // actor stay the sole committer without a lock.
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        for i in 0..64u32 {
            log.append_acked(
                &EntryPayload::Rename {
                    name: format!("n{i}"),
                },
                i as u64,
            )
            .await
            .unwrap();
        }
        let names: Vec<String> = std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
            .filter_map(|e| match e.payload {
                EntryPayload::Rename { name } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(names, (0..64).map(|i| format!("n{i}")).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn disk_full_seals_the_log_and_leaves_no_torn_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append_acked(
            &EntryPayload::Rename {
                name: "good".into(),
            },
            2,
        )
        .await
        .unwrap();
        let good_len = std::fs::metadata(log.path()).unwrap().len();

        // ENOSPC halfway through the line: the classic torn-write (T1-2b).
        log.inject_fault(WriteFault::TearThenFail);
        let err = log
            .append_acked(
                &EntryPayload::Rename {
                    name: "doomed".into(),
                },
                3,
            )
            .await
            .expect_err("a failed write must not report success");

        // Clean error surface: it says what happened and what to do next.
        let msg = err.to_string();
        assert!(msg.contains("session log is sealed"), "{msg}");
        assert!(
            msg.contains("intact on disk"),
            "the error must be a prompt: {msg}"
        );

        // No torn entries: the file is byte-identical to its last acked state.
        assert_eq!(std::fs::metadata(log.path()).unwrap().len(), good_len);
        let content = std::fs::read_to_string(log.path()).unwrap();
        for line in content.lines() {
            serde_json::from_str::<Entry>(line).expect("every surviving line parses whole");
        }
        // And what survived still replays — the prior work is not lost.
        let replayed = replay(log.path()).expect("a sealed log still replays");
        assert!(replayed.warnings.is_empty(), "{:?}", replayed.warnings);

        // Log-sealed is terminal and read-only: every subsequent append is rejected.
        assert!(log.is_sealed());
        assert!(log
            .append_acked(
                &EntryPayload::Rename {
                    name: "after".into()
                },
                4
            )
            .await
            .is_err());
        assert!(log
            .append(
                &EntryPayload::Rename {
                    name: "after".into()
                },
                5
            )
            .is_err());
        assert_eq!(std::fs::metadata(log.path()).unwrap().len(), good_len);
    }

    #[tokio::test]
    async fn a_failure_before_any_byte_lands_also_seals() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = std::fs::read_to_string(log.path()).unwrap();
        log.inject_fault(WriteFault::FailBeforeWrite);
        assert!(log
            .append_acked(&EntryPayload::Rename { name: "x".into() }, 2)
            .await
            .is_err());
        assert!(log.is_sealed());
        assert_eq!(std::fs::read_to_string(log.path()).unwrap(), before);
    }

    #[tokio::test]
    async fn a_sealed_log_never_advances_the_parent_chain() {
        // The T1-2b corruption path: a failed append that still advanced `last_id`
        // would chain the *next* entry onto a line that no longer exists.
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .unwrap();
        log.inject_fault(WriteFault::TearThenFail);
        let _ = log
            .append_acked(&EntryPayload::Rename { name: "two".into() }, 3)
            .await;
        // Nothing more can be written, so the chain on disk is whole by construction.
        let replayed = replay(log.path()).expect("replay");
        assert!(
            replayed.warnings.is_empty(),
            "a sealed log must not leave a broken chain: {:?}",
            replayed.warnings
        );
    }

    #[test]
    fn the_header_pins_the_wire_format_version() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 7).unwrap();
        let first = std::fs::read_to_string(log.path()).unwrap();
        let first = first.lines().next().expect("a header line");

        // Read side (R8) will key off this field, so pin the *wire* shape, not
        // just the struct: a rename or a type change must break this test.
        let raw: serde_json::Value = serde_json::from_str(first).unwrap();
        assert_eq!(raw["payload"]["kind"], "header");
        assert_eq!(raw["payload"]["header"]["format_version"], FORMAT_VERSION);
        assert!(raw["payload"]["header"]["format_version"].is_u64());

        // And it is the first entry, so a reader can decide compatibility from one
        // line without parsing the log.
        let entry: Entry = serde_json::from_str(first).unwrap();
        assert!(entry.parent_id.is_none());
        let EntryPayload::Header { header } = entry.payload else {
            panic!("not a header")
        };
        assert_eq!(header.format_version, FORMAT_VERSION);
        assert_eq!(header.created_at_ms, 7);
    }

    #[test]
    fn blob_names_never_collide_after_sanitization() {
        // Two ids that sanitize identically must not share a file (T3-17).
        assert_ne!(blob_file_name("toolu/a"), blob_file_name("toolu:a"));
        // An id that needs no sanitizing keeps its plain, greppable name.
        assert_eq!(blob_file_name("toolu_01ABC"), "toolu_01ABC.txt");
        // An id with nothing usable left still yields a distinct, stable name.
        assert_ne!(blob_file_name("///"), blob_file_name("..."));
        assert!(blob_file_name("///").ends_with(".txt"));
        // Stable across calls — the same id must resolve to the same blob.
        assert_eq!(blob_file_name("toolu/a"), blob_file_name("toolu/a"));
    }

    #[tokio::test]
    async fn two_ids_that_sanitize_alike_keep_separate_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let a = log.write_blob_acked("toolu/a", "result A").await.unwrap();
        let b = log.write_blob_acked("toolu:a", "result B").await.unwrap();
        assert_ne!(a, b, "the second blob overwrote the first");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "result A\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "result B\n");
    }

    #[tokio::test]
    async fn oversized_blobs_are_capped_with_a_visible_marker() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let huge = "x".repeat(BLOB_MAX_BYTES + 4096);
        let p = log.write_blob_acked("toolu_big", &huge).await.unwrap();
        let on_disk = std::fs::read_to_string(&p).unwrap();
        assert!(
            on_disk.len() <= BLOB_MAX_BYTES + 256,
            "cap not applied: {}",
            on_disk.len()
        );
        assert!(on_disk.ends_with('\n'));
        assert!(
            on_disk.contains("[truncated"),
            "the cap must be visible, not silent"
        );
    }

    /// Asserts on the rights the OS *reports*, not on a mode number.
    ///
    /// A mode comparison only ever worked on one platform, and it also only
    /// ever checked what we asked for. `effective_access` reads back what the
    /// object actually grants, which is the same rule the sandbox probe
    /// follows for mechanisms: never certify one you did not observe working.
    #[cfg(unix)]
    #[test]
    fn creating_a_log_syncs_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        DIR_SYNCS.with(|s| s.borrow_mut().clear());
        let log = SessionLog::create(&sessions, "m", None, Masker::empty(), 1).unwrap();
        let synced = DIR_SYNCS.with(|s| s.borrow().clone());
        assert_eq!(synced, vec![sessions.clone()]);
        assert_eq!(log.path().parent(), Some(sessions.as_path()));
    }

    #[test]
    fn log_and_dirs_are_owner_only() {
        use hotl_platform::PrivateFs as _;
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let log = SessionLog::create(&sessions, "m", None, Masker::empty(), 1).unwrap();
        let blob = log.write_blob("toolu_1", "body").unwrap();

        for (path, what) in [
            (log.path(), "the transcript"),
            (sessions.as_path(), "the sessions dir"),
            (blob.as_path(), "a blob"),
            (blob.parent().unwrap(), "the .blobs dir"),
        ] {
            let access = hotl_platform::PRIVATE_FS.effective_access(path).unwrap();
            assert!(
                access.owner_only,
                "{what} is readable by {:?}",
                access.other_readers
            );
        }
    }

    #[test]
    fn an_ephemeral_log_is_owner_only_and_vanishes_on_drop() {
        use hotl_platform::PrivateFs as _;
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 1).unwrap();
        let dir = log.dir().to_path_buf();
        assert!(log.path().is_file());
        for path in [log.path(), dir.as_path()] {
            let access = hotl_platform::PRIVATE_FS.effective_access(path).unwrap();
            assert!(
                access.owner_only,
                "{} is readable by {:?}",
                path.display(),
                access.other_readers
            );
        }
        drop(log);
        assert!(!dir.exists(), "the ephemeral dir outlived its log");
    }

    #[test]
    fn an_ephemeral_log_replays_while_alive() {
        let mut log = SessionLog::create_ephemeral("m", None, Masker::empty(), 1).unwrap();
        for text in ["one", "two"] {
            log.append(
                &EntryPayload::Item {
                    item: Item::User {
                        text: text.into(),
                        synthetic: None,
                        images: Vec::new(),
                    },
                },
                2,
            )
            .unwrap();
        }
        let replayed = replay(log.path()).unwrap();
        assert_eq!(replayed.items.len(), 2);
        let texts: Vec<_> = replayed
            .items
            .iter()
            .map(|i| match i {
                Item::User { text, .. } => text.clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(texts, ["one", "two"]);
    }

    #[test]
    fn an_ephemeral_logs_blobs_vanish_with_it() {
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 1).unwrap();
        let blob = log.write_blob("toolu_1", "body").unwrap();
        let blobs = blob.parent().unwrap().to_path_buf();
        assert!(blobs.is_dir());
        drop(log);
        assert!(!blobs.exists(), ".blobs outlived the ephemeral log");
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

    /// 0071 T4: a `Title` is log-only like `Rename`, the last one wins, and
    /// it never touches the projection or the name.
    #[test]
    fn a_title_entry_is_log_only_and_the_last_one_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: "hi".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2,
        )
        .unwrap();
        for t in ["First draft", "Second draft"] {
            log.append(&EntryPayload::Title { title: t.into() }, 3)
                .unwrap();
        }
        let r = replay(log.path()).unwrap();
        assert_eq!(r.items.len(), 1, "a title is not a projection item");
        assert_eq!(r.title.as_deref(), Some("Second draft"));
        assert_eq!(r.name, None, "a title is not a name");
        assert_eq!(session_title(log.path()).as_deref(), Some("Second draft"));
        assert_eq!(session_name(log.path()), None);
        assert_eq!(
            EntryKind::from(&EntryPayload::Title { title: "x".into() }),
            EntryKind::Title
        );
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

    // --- Task 8 (S2a PreparedPayload) --------------------------------

    #[test]
    fn mask_cow_borrows_when_nothing_matches() {
        let masker = Masker::empty().with_value("HOTL_T8_A", "not-a-real-secret-aaaa");
        match masker.mask_cow("nothing sensitive here") {
            Cow::Borrowed(s) => assert_eq!(s, "nothing sensitive here"),
            Cow::Owned(_) => panic!("clean input must borrow, not allocate"),
        }
    }

    #[test]
    fn mask_cow_matches_apply_when_something_matches() {
        let masker = Masker::empty().with_value("HOTL_T8_B", "not-a-real-secret-bbbb");
        let text = r#"key is "not-a-real-secret-bbbb" twice: not-a-real-secret-bbbb"#;
        match masker.mask_cow(text) {
            Cow::Owned(masked) => assert_eq!(masked, masker.apply(text)),
            Cow::Borrowed(_) => panic!("dirty input must not borrow"),
        }
    }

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

    fn user_says(text: &str) -> EntryPayload {
        EntryPayload::Item {
            item: Item::User {
                text: text.into(),
                synthetic: None,
                images: Vec::new(),
            },
        }
    }

    fn entries_of(path: &Path) -> Vec<Entry> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn assert_chain_is_whole(path: &Path) {
        let entries = entries_of(path);
        for pair in entries.windows(2) {
            assert_eq!(pair[1].parent_id.as_deref(), Some(pair[0].id.as_str()));
        }
        let replayed = replay(path).expect("the log replays");
        assert!(replayed.warnings.is_empty(), "{:?}", replayed.warnings);
    }

    #[tokio::test]
    async fn a_secret_equal_to_a_json_key_does_not_break_the_entry() {
        let masker = Masker::empty().with_value("X", "parent_id");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(&user_says("the parent_id field"), 2).unwrap();
        let prepared = prepare_payload(&user_says("again parent_id"), &log.masker_handle(), 0)
            .expect("prepare");
        log.append_prepared(prepared, 3).await.unwrap();
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(content.matches("\"parent_id\":").count(), 3, "{content}");
        assert_chain_is_whole(log.path());
        let replayed = replay(log.path()).unwrap();
        assert_eq!(replayed.items.len(), 2);
    }

    #[test]
    fn a_secret_made_of_digits_does_not_touch_the_timestamp() {
        let masker = Masker::empty().with_value("X", "17000000");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1_700_000_000_000).unwrap();
        log.append(&user_says("code 17000000 here"), 1_700_000_000_000)
            .unwrap();
        let entries = entries_of(log.path());
        assert!(entries.iter().all(|e| e.ts_ms == 1_700_000_000_000));
        let EntryPayload::Header { header } = &entries[0].payload else {
            panic!("first line is the header");
        };
        assert_eq!(header.created_at_ms, 1_700_000_000_000);
        let EntryPayload::Item {
            item: Item::User { text, .. },
        } = &entries[1].payload
        else {
            panic!("second line is the user item");
        };
        assert_eq!(text, "code «masked:X» here");
    }

    #[test]
    fn a_secret_inside_a_log_word_is_not_registered() {
        let masker = Masker::empty().with_value("X", "tool_use");
        assert!(!masker.contains_secret("a tool_use block"));
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(
            &EntryPayload::Item {
                item: Item::Assistant {
                    blocks: vec![serde_json::json!({"type": "tool_use", "id": "t", "name": "n", "input": {}})],
                    model: None,
                },
            },
            2,
        )
        .unwrap();
        assert!(!std::fs::read_to_string(log.path())
            .unwrap()
            .contains("masked"));
    }

    #[test]
    fn a_masked_entry_replays_to_the_same_payload_with_the_secret_replaced_inline() {
        let masker = Masker::empty().with_value("TOKEN", "hunter2hunter2");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(
            &user_says("say \"hunter2hunter2\" twice: hunter2hunter2"),
            2,
        )
        .unwrap();
        assert_chain_is_whole(log.path());
        assert_eq!(
            entries_of(log.path())[1].payload,
            user_says("say \"«masked:TOKEN»\" twice: «masked:TOKEN»")
        );
    }

    #[tokio::test]
    async fn a_masked_entry_replays_to_the_same_payload_with_the_secret_replaced_prepared() {
        let masker = Masker::empty().with_value("TOKEN", "hunter2hunter2");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        let prepared = prepare_payload(
            &user_says("say \"hunter2hunter2\" twice: hunter2hunter2"),
            &log.masker_handle(),
            0,
        )
        .unwrap();
        log.append_prepared(prepared, 2).await.unwrap();
        assert_chain_is_whole(log.path());
        assert_eq!(
            entries_of(log.path())[1].payload,
            user_says("say \"«masked:TOKEN»\" twice: «masked:TOKEN»")
        );
    }

    #[test]
    fn a_secret_name_with_a_quote_cannot_break_the_line() {
        let masker = Masker::empty().with_value("A\"B", "hunter2hunter2");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(&user_says("the key is hunter2hunter2"), 2)
            .unwrap();
        assert_chain_is_whole(log.path());
        assert_eq!(
            entries_of(log.path())[1].payload,
            user_says("the key is «masked:A\"B»")
        );
    }

    #[test]
    fn git_author_name_and_ssh_auth_sock_are_not_secrets() {
        for name in [
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_NAME",
            "SSH_AUTH_SOCK",
            "XAUTHORITY",
            "PASSWORD_STORE_DIR",
            "GPG_AGENT_INFO",
            "BOOK_AUTHOR",
            "KEYBOARD_LAYOUT",
            "XKB_KEYMAP",
            "MONKEY_MODE",
            "API_KEY_PATH",
            "AGENT_SOCK",
            "SECRETS_DIR",
            "",
            "PATH",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn api_key_and_auth_token_still_are() {
        for name in [
            "API_KEY",
            "OPENAI_APIKEY",
            "AUTH_TOKEN",
            "MYSECRETVALUE",
            "DB_PASSWORD",
            "AWS_CREDENTIALS",
            "HTTP_AUTHORIZATION",
            "AUTHOR_KEY",
            "KEYBOARD_API_KEY",
            "github_token",
            "PASSWD",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn masked_bytes_only_comes_from_mask_json() {
        let masker = Masker::empty();
        let masked = mask_json(&masker, "clean".to_string());
        assert_eq!(masked.as_bytes().as_ref(), b"clean");
    }

    // --- Task 9 (S2b windowless group commit) ------------------------

    /// A writer scratch file plus fresh counters, so `commit_batch` can be
    /// driven directly — the batching itself is a race against a real thread
    /// when driven through the channel, and this is the property that must
    /// be deterministic.
    fn batch_fixture(dir: &Path) -> (File, WriterCtx) {
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            // write, not append: mirror SessionLog's FromStart so the seal
            // path's set_len() can truncate a torn line on Windows too.
            .write(true)
            .open(dir.join("batch.jsonl"))
            .unwrap();
        (
            file,
            WriterCtx {
                sealed: Arc::new(Mutex::new(None)),
                fsyncs: Arc::new(AtomicU64::new(0)),
                seams: Seams::default(),
            },
        )
    }

    type Acked = std::io::Result<Ack>;

    fn durable_batch(lines: &[&str]) -> (Vec<QueuedAppend>, Vec<mpsc::Receiver<Acked>>) {
        let mut batch = Vec::new();
        let mut acks = Vec::new();
        for line in lines {
            let (tx, rx) = mpsc::sync_channel(1);
            batch.push(QueuedAppend {
                line: line.as_bytes().to_vec(),
                tier: AckTier::Durable,
                ack: AckSink::Blocking(tx),
            });
            acks.push(rx);
        }
        (batch, acks)
    }

    /// commit-protocol.md §Pipelined commits, "Writer side: windowless group
    /// commit": every queued line is written, `sync_data` runs ONCE, and each
    /// entry still acks with its own exact byte offset.
    #[test]
    fn a_queued_batch_syncs_once_and_acks_every_entry_with_its_own_offset() {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, ctx) = batch_fixture(dir.path());
        let (batch, acks) = durable_batch(&["a\n", "bb\n", "ccc\n"]);
        let mut offset = 0;

        assert!(commit_batch(&mut file, &mut offset, batch, &ctx));

        assert_eq!(
            ctx.fsyncs.load(Ordering::SeqCst),
            1,
            "one sync_data must cover the whole batch — three entries, one sync"
        );
        let offsets: Vec<u64> = acks
            .into_iter()
            .map(|rx| rx.recv().unwrap().unwrap().offset)
            .collect();
        assert_eq!(
            offsets,
            vec![2, 5, 9],
            "per-entry offsets stay exact under grouping"
        );
        assert_eq!(offset, 9);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("batch.jsonl")).unwrap(),
            "a\nbb\nccc\n"
        );
    }

    /// "Kill -9 between enqueue and sync" with several entries queued: the
    /// bytes may or may not be on the platter, so NOTHING in the batch is
    /// acked and the writer is gone (commit-protocol.md test matrix case 8).
    #[test]
    fn a_writer_death_before_the_group_sync_acks_nothing_in_the_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, ctx) = batch_fixture(dir.path());
        ctx.seams.fault.store(
            fault_to_u8(WriteFault::DropAckBeforeFsync),
            Ordering::SeqCst,
        );
        let (batch, acks) = durable_batch(&["a\n", "bb\n", "ccc\n"]);
        let mut offset = 0;

        assert!(
            !commit_batch(&mut file, &mut offset, batch, &ctx),
            "the writer stops, exactly as after SIGKILL"
        );
        assert_eq!(ctx.fsyncs.load(Ordering::SeqCst), 0, "it died before fsync");
        for rx in acks {
            assert!(
                rx.recv().is_err(),
                "no ack may outlive the writer for bytes that were never synced"
            );
        }
        assert_eq!(offset, 0, "the acked offset never advanced");
    }

    /// A failure anywhere in the batch rolls the file back to the last
    /// *acked* offset and fails every entry in the batch: none of them was
    /// acked, so none of them is committed (fsync-before-ack).
    #[test]
    fn a_failed_write_in_a_batch_seals_and_fails_every_entry_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, ctx) = batch_fixture(dir.path());
        ctx.seams
            .fault
            .store(fault_to_u8(WriteFault::TearThenFail), Ordering::SeqCst);
        let (batch, acks) = durable_batch(&["a\n", "bb\n", "ccc\n"]);
        let mut offset = 0;

        assert!(commit_batch(&mut file, &mut offset, batch, &ctx));

        for rx in acks {
            let err = rx.recv().unwrap().expect_err("nothing in the batch acked");
            assert!(err.to_string().contains("sealed"), "{err}");
        }
        assert_eq!(offset, 0);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("batch.jsonl")).unwrap(),
            "",
            "the torn bytes are rolled back before any reader can see them"
        );
    }

    /// The end-to-end shape: entries forwarded without awaiting their acks
    /// pile up in the writer's queue and ride one sync. The first entry is
    /// deliberately large so the writer is still inside its write+sync while
    /// the rest are enqueued — the grouping itself is a real-thread race, and
    /// this makes the margin milliseconds against microseconds.
    #[tokio::test]
    async fn forwarded_appends_share_syncs_and_stay_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();
        let mut pending = Vec::new();

        let forward = |log: &mut SessionLog, name: String, ts: u64| {
            let prepared = prepare_payload(&EntryPayload::Rename { name }, &Masker::empty(), 0)
                .expect("prepare");
            log.forward_prepared(prepared, ts).expect("forward")
        };
        pending.push(forward(&mut log, "x".repeat(4 * 1024 * 1024), 2));
        for i in 0..8 {
            pending.push(forward(&mut log, format!("n{i}"), 3 + i));
        }
        let n = pending.len() as u64;
        let mut last = 0;
        for forwarded in pending {
            last = forwarded
                .ack
                .await
                .expect("writer alive")
                .expect("ack")
                .offset;
        }

        assert!(
            log.fsync_count() - before < n,
            "group commit must spend fewer syncs than entries: {} syncs for {n} entries",
            log.fsync_count() - before
        );
        assert_eq!(
            last,
            std::fs::metadata(log.path()).unwrap().len(),
            "the last ack still names the exact end of the file"
        );
        let replayed = replay(log.path()).expect("replay");
        assert!(replayed.warnings.is_empty(), "{:?}", replayed.warnings);
    }

    // --- Task 10 (S2c causal groups) ---------------------------------

    /// commit-protocol.md §Causal groups (a): "the actor chains them
    /// parent→child inside the group, sends **one** writer message, which
    /// does one `write_all`, one `sync_data`, and resolves **one** ticket —
    /// issued bearing the group's last entry id and seq". Deterministic
    /// because it is one message: no race with the writer thread decides it.
    #[tokio::test]
    async fn a_forwarded_group_is_one_message_one_sync_and_a_parent_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();
        let prepared = |name: &str| {
            prepare_payload(
                &EntryPayload::Rename { name: name.into() },
                &Masker::empty(),
                0,
            )
            .expect("prepare")
        };

        let forwarded = log
            .forward_group(vec![prepared("first"), prepared("second")], 7)
            .expect("forward");
        let ack = forwarded.ack.await.expect("writer alive").expect("ack");

        assert_eq!(
            log.fsync_count() - before,
            1,
            "two entries in one causal group spend exactly one sync_data"
        );
        let entries: Vec<hotl_types::Entry> = std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("entry"))
            .collect();
        assert_eq!(entries.len(), 3, "header + the group's two entries");
        assert_eq!(
            entries[1].parent_id.as_deref(),
            Some(entries[0].id.as_str()),
            "the group chains onto the leaf it was minted against"
        );
        assert_eq!(
            entries[2].parent_id.as_deref(),
            Some(entries[1].id.as_str()),
            "…and parent→child INSIDE the group"
        );
        assert_eq!(
            forwarded.id, entries[2].id,
            "one ticket, bearing the group's LAST entry id"
        );
        assert_eq!(
            ack.offset,
            std::fs::metadata(log.path()).unwrap().len(),
            "the single ack names the end of the whole group"
        );
    }

    /// All-or-nothing on failure: the group is one queued append, so a torn
    /// write rolls the whole run back and acks none of it.
    #[tokio::test]
    async fn a_failed_group_write_leaves_no_entry_of_it_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = std::fs::read_to_string(log.path()).unwrap();
        log.inject_fault(WriteFault::TearThenFail);
        let prepared = |name: &str| {
            prepare_payload(
                &EntryPayload::Rename { name: name.into() },
                &Masker::empty(),
                0,
            )
            .expect("prepare")
        };

        let forwarded = log
            .forward_group(vec![prepared("first"), prepared("second")], 7)
            .expect("forward");
        let err = forwarded
            .ack
            .await
            .expect("writer alive")
            .expect_err("a torn group acks nothing");
        assert!(err.to_string().contains("sealed"), "{err}");
        assert_eq!(
            std::fs::read_to_string(log.path()).unwrap(),
            before,
            "no half-group survives the rollback"
        );
    }
}
