use std::borrow::Cow;

use hotl_types::LOG_WORDS;

/// Ingestion-time sentinel masking: values of secret-named env vars are
/// replaced with `«masked:NAME»` in every serialized entry.
pub struct Masker {
    pub(crate) pairs: Vec<(String, String)>, // (secret value, replacement)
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
    pub(crate) fn has_multiline_secret(&self) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use hotl_types::{EntryPayload, Item};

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
}
