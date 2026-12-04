/// Whether ordinary (unprotected) tool calls prompt. `Ask` is the library
/// default; the binary resolves the product default from config.
///
/// One axis of two: this decides *how* a call is handled, and plan mode (the
/// separate `plan` flag) decides *what posture* the session is in. They
/// compose — see [`Rules::evaluate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionMode {
    #[default]
    Ask,
    /// Bypass the gate: ordinary calls run without prompting. Named for what
    /// it does to the gate, not for convenience — it is a trust decision.
    Bypass,
    /// Never wait for input: run only pre-approved (allow-rule/read-only)
    /// calls, deny everything else. The CI posture.
    DontAsk,
}

impl PermissionMode {
    // Deliberately not `impl FromStr`: this returns `Option`, not `Result`
    // (there is no error type worth threading — an unrecognized mode string
    // is always handled by falling back to `Ask`, one call site at a time).
    //
    // `"auto"` is a permanent alias, not a deprecation: every session log
    // written before the rename carries it, and so does every config.toml in
    // the wild. `"plan"` deliberately does NOT parse — it is no longer a mode,
    // and a legacy log carrying it says nothing about which mode to pair the
    // overlay with. The callers that read persisted mode words handle it.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "bypass" | "auto" => Some(Self::Bypass),
            "dontask" | "dont_ask" | "dont-ask" => Some(Self::DontAsk),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Bypass => "bypass",
            Self::DontAsk => "dontask",
        }
    }
}

/// Was this mode word the pre-overlay `"plan"`? It parsed as a fourth mode
/// before plan became its own axis, so a config key or session log carrying it
/// means "turn the overlay on" and says nothing about which mode to pair it
/// with — the caller keeps its own default. Shared by config resolution and
/// log replay so the two can never disagree.
pub fn is_legacy_plan_word(s: &str) -> bool {
    s.trim().eq_ignore_ascii_case("plan")
}

pub fn secret_read_grant_applies(summary: &str) -> bool {
    summary.starts_with("bash [") && !summary.contains("reads:open")
}
