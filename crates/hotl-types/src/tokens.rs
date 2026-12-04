/// How a model's tokenizer trades characters for tokens, by script class.
///
/// Three classes rather than one ratio because the classes behave nothing
/// alike: a byte-based estimate happens to land near the truth for CJK and
/// wildly over for ASCII, while a naive chars/3 undercounts CJK by ~3x. The
/// only unacceptable direction is undercounting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenProfile {
    /// ASCII (`< U+0080`) characters per token.
    pub ascii_chars_per_token: f32,
    /// Tokens per non-ASCII BMP character (CJK, Cyrillic, Greek, accented
    /// Latin) — roughly 1 token each.
    pub bmp_weight: f32,
    /// Tokens per astral character (`>= U+10000`: emoji, rare CJK extensions)
    /// — typically 2-4 each.
    pub astral_weight: f32,
}

impl TokenProfile {
    /// The default. `3.0` ASCII chars/token is below the ~4 typical, which is
    /// what preserves the overcount bias the whole design leans on.
    pub const CONSERVATIVE: TokenProfile = TokenProfile {
        ascii_chars_per_token: 3.0,
        bmp_weight: 1.0,
        astral_weight: 3.0,
    };

    /// Build a profile from a catalog row's `ascii_chars_per_token`
    /// (`hotl_provider::catalog::ModelInfo`). Clamped to `>= 1.0`: a bad or
    /// zero ratio must degrade to "one token per character", never to a
    /// division by zero or a zero estimate.
    pub fn from_chars_per_token(ratio: f32) -> Self {
        TokenProfile {
            ascii_chars_per_token: if ratio.is_finite() {
                ratio.clamp(1.0, 3.5)
            } else {
                1.0
            },
            ..Self::CONSERVATIVE
        }
    }
}

impl Default for TokenProfile {
    fn default() -> Self {
        Self::CONSERVATIVE
    }
}

pub fn estimate_text(text: &str) -> u64 {
    estimate_text_with(text, &TokenProfile::CONSERVATIVE)
}

/// Script-aware character count. Counts **characters**, by class — the M2
/// version counted `text.len()`, i.e. bytes, under a constant named
/// `CHARS_PER_TOKEN`.
pub fn estimate_text_with(text: &str, profile: &TokenProfile) -> u64 {
    let (mut ascii, mut bmp, mut astral) = (0u64, 0u64, 0u64);
    for c in text.chars() {
        match c as u32 {
            0..=0x7F => ascii += 1,
            0x80..=0xFFFF => bmp += 1,
            _ => astral += 1,
        }
    }
    let total = (ascii as f64 / profile.ascii_chars_per_token.max(1.0) as f64)
        + (bmp as f64 * profile.bmp_weight as f64)
        + (astral as f64 * profile.astral_weight as f64);
    total.ceil() as u64
}
