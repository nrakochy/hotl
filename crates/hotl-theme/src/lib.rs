//! The hotl theme: config model, named presets, and (feature "ratatui") the
//! resolved terminal palette. One crate owns the pipeline from config string
//! to Color; both the watch dashboard and the execute TUI consume it.

#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use serde::Deserialize;

pub mod text;

pub const WORKING_FRAMES: [&str; 16] = [
    "⠑", "⠔", "⣄", "⣠", "⡠", "⠢", "⠚", "⠜", "⠔", "⠤", "⣠", "⣄", "⢄", "⠆", "⠃", "⠑",
];

mod depth;
#[cfg(feature = "ratatui")]
pub use depth::downgrade;
pub use depth::{color_choice, color_depth, ColorChoice, ColorDepth, ColorEnv};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Theme {
    pub active: String,
    pub blocked: String,
    pub idle: String,
    pub ink: String,
    pub muted: String,
    pub faint: String,
    pub accent: String,
    pub band: String,
    /// Emphasis in prose (0061 T10): `**bold**` takes this rather than
    /// borrowing `active`, which means "a tool is working".
    pub strong: String,
}

impl Default for Theme {
    fn default() -> Self {
        // The out-of-the-box palette is tokyo-night; `preset("default")` is
        // its alias. One source of values — the preset table below.
        preset("tokyo-night").expect("built-in preset")
    }
}

/// Theme selection: an optional `preset` base palette plus optional per-slot
/// color overrides. Absent fields fall back to the preset (or default).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub preset: Option<String>,
    pub active: Option<String>,
    pub blocked: Option<String>,
    pub idle: Option<String>,
    pub ink: Option<String>,
    pub muted: Option<String>,
    pub faint: Option<String>,
    pub accent: Option<String>,
    pub band: Option<String>,
    pub strong: Option<String>,
}

/// Transcript spacing. A terminal can't change point size, so "roomier" is
/// expressed as vertical space between turns plus a left gutter the role
/// spine lives in. `Comfortable` is the default; `Compact` is the pre-0.5
/// edge-to-edge look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Density {
    Compact,
    #[default]
    Comfortable,
    Spacious,
}

impl Density {
    /// Parse a config value. `None` for anything unrecognized, so the caller
    /// can warn and fall back — the same contract as an unknown theme preset.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Density::Compact),
            "comfortable" => Some(Density::Comfortable),
            "spacious" => Some(Density::Spacious),
            _ => None,
        }
    }

    /// Blank lines the console inserts: Spacious's 1 between every item,
    /// Comfortable's 1 only between *speakers* (you, the model, the harness)
    /// and before every prompt.
    pub fn blank_lines(self) -> usize {
        match self {
            Density::Compact => 0,
            Density::Comfortable | Density::Spacious => 1,
        }
    }

    /// Left-gutter width in columns — where the role spine is drawn.
    pub fn gutter(self) -> usize {
        match self {
            Density::Compact => 0,
            Density::Comfortable => 2,
            Density::Spacious => 4,
        }
    }
}

/// Parse a `#rrggbb` (or `rrggbb`) hex color into its RGB bytes. Returns `None`
/// for any string that isn't exactly six hex digits — the single source of
/// truth for what counts as a valid color, shared by config validation and the
/// TUI renderer.
pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let s = s.strip_prefix('#').unwrap_or(s);
    // Guard on the hex-digit charset first: this also guarantees ASCII, so the
    // byte slices below always land on char boundaries (no panic on multi-byte
    // input like "aéaé", which is 6 bytes but not 6 hex digits).
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some([
        u8::from_str_radix(&s[0..2], 16).ok()?,
        u8::from_str_radix(&s[2..4], 16).ok()?,
        u8::from_str_radix(&s[4..6], 16).ok()?,
    ])
}

pub const SESSION_COLORS: [(&str, &str); 8] = [
    ("red", "#e06c75"),
    ("blue", "#61afef"),
    ("green", "#98c379"),
    ("yellow", "#e5c07b"),
    ("purple", "#b48ead"),
    ("orange", "#e09956"),
    ("pink", "#f087bd"),
    ("cyan", "#56b6c2"),
];

pub fn session_color(name: &str) -> Option<&'static str> {
    SESSION_COLORS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(n, _)| *n)
}

impl ThemeConfig {
    /// Resolve to a concrete palette. Unknown preset name -> default base + a
    /// warning; set color fields override the base slot-by-slot. Any override
    /// that isn't a valid `#rrggbb` color is ignored (base kept) and reported
    /// in the warning rather than silently swallowed downstream.
    pub fn resolve(&self) -> (Theme, Option<String>) {
        let (mut base, preset_warn) = match &self.preset {
            None => (Theme::default(), None),
            Some(n) => match preset(n) {
                Some(t) => (t, None),
                None => (
                    Theme::default(),
                    Some(format!("unknown theme '{n}' — using default")),
                ),
            },
        };

        let mut bad: Vec<&'static str> = Vec::new();
        let mut apply = |slot: &mut String, name: &'static str, value: &Option<String>| {
            if let Some(c) = value {
                if parse_hex(c).is_some() {
                    *slot = c.clone();
                } else {
                    bad.push(name);
                }
            }
        };
        apply(&mut base.active, "active", &self.active);
        apply(&mut base.blocked, "blocked", &self.blocked);
        apply(&mut base.idle, "idle", &self.idle);
        apply(&mut base.ink, "ink", &self.ink);
        apply(&mut base.muted, "muted", &self.muted);
        apply(&mut base.faint, "faint", &self.faint);
        apply(&mut base.accent, "accent", &self.accent);
        apply(&mut base.band, "band", &self.band);
        apply(&mut base.strong, "strong", &self.strong);

        let color_warn = (!bad.is_empty())
            .then(|| format!("ignoring invalid theme color(s): {}", bad.join(", ")));

        // Surface both problems if present; neither is silently dropped.
        let warn = match (preset_warn, color_warn) {
            (Some(p), Some(c)) => Some(format!("{p}; {c}")),
            (Some(w), None) | (None, Some(w)) => Some(w),
            (None, None) => None,
        };
        (base, warn)
    }
}

pub const PRESETS: &[&str] = &[
    "tokyo-night",
    "catppuccin",
    "gruvbox",
    "nord",
    "dracula",
    "warm",
];

/// Look up a built-in palette by name. `None` if the name is unknown.
pub fn preset(name: &str) -> Option<Theme> {
    Some(match name {
        "default" => Theme::default(),
        "tokyo-night" => Theme {
            active: "#e0af68".into(),
            blocked: "#f7768e".into(),
            idle: "#9ece6a".into(),
            ink: "#c0caf5".into(),
            muted: "#787c99".into(),
            faint: "#565f89".into(),
            accent: "#7aa2f7".into(),
            band: "#292e42".into(),
            strong: "#ff9e64".into(),
        },
        "catppuccin" => Theme {
            active: "#f9e2af".into(),
            blocked: "#f38ba8".into(),
            idle: "#a6e3a1".into(),
            ink: "#cdd6f4".into(),
            muted: "#a6adc8".into(),
            faint: "#6c7086".into(),
            accent: "#89b4fa".into(),
            band: "#313244".into(),
            strong: "#fab387".into(),
        },
        "gruvbox" => Theme {
            active: "#d79921".into(),
            blocked: "#cc241d".into(),
            idle: "#98971a".into(),
            ink: "#ebdbb2".into(),
            muted: "#a89984".into(),
            faint: "#665c54".into(),
            accent: "#458588".into(),
            band: "#3c3836".into(),
            strong: "#fe8019".into(),
        },
        "nord" => Theme {
            active: "#ebcb8b".into(),
            blocked: "#bf616a".into(),
            idle: "#a3be8c".into(),
            ink: "#eceff4".into(),
            muted: "#d8dee9".into(),
            faint: "#4c566a".into(),
            accent: "#88c0d0".into(),
            band: "#3b4252".into(),
            strong: "#d08770".into(),
        },
        "dracula" => Theme {
            active: "#f1fa8c".into(),
            blocked: "#ff5555".into(),
            idle: "#50fa7b".into(),
            ink: "#f8f8f2".into(),
            muted: "#b8b8c0".into(),
            faint: "#6272a4".into(),
            accent: "#bd93f9".into(),
            band: "#44475a".into(),
            strong: "#ffb86c".into(),
        },
        // Warm, low-blue palette — paper-white ink on a soft brown band,
        // amber accent, terracotta "active". Deliberately the antidote to
        // the cool blue-grey default; opt in with `preset = "warm"`.
        "warm" => Theme {
            active: "#c4643c".into(),  // terracotta — a tool working
            blocked: "#c14a4a".into(), // brick red — blocked/failed
            idle: "#8a9a5b".into(),    // olive — done/idle
            ink: "#ece0cc".into(),     // warm paper white — body text
            muted: "#b39a7d".into(),   // tan — details, notices
            faint: "#8a7355".into(),   // soft brown — continuation bar
            accent: "#e0a458".into(),  // amber — the assistant marker, bullets
            band: "#3a2f28".into(),    // warm dark — strip/code background
            strong: "#f2b880".into(),  // brighter amber — emphasis
        },
        _ => return None,
    })
}

#[cfg(feature = "ratatui")]
mod palette {
    use super::{parse_hex, Theme};
    use ratatui::style::Color;

    /// The resolved theme as terminal colors — what views consume.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Palette {
        pub active: Color,
        pub blocked: Color,
        pub idle: Color,
        pub ink: Color,
        pub muted: Color,
        pub faint: Color,
        pub accent: Color,
        pub band: Color,
        pub strong: Color,
    }

    impl From<&Theme> for Palette {
        fn from(t: &Theme) -> Self {
            // Fallback per slot is the default theme's color, so there is no
            // second hand-written RGB table to drift out of sync.
            let d = Theme::default();
            let slot = |value: &str, fallback: &str| {
                let [r, g, b] = parse_hex(value)
                    .or_else(|| parse_hex(fallback))
                    .expect("default theme slots are valid hex");
                Color::Rgb(r, g, b)
            };
            Palette {
                active: slot(&t.active, &d.active),
                blocked: slot(&t.blocked, &d.blocked),
                idle: slot(&t.idle, &d.idle),
                ink: slot(&t.ink, &d.ink),
                muted: slot(&t.muted, &d.muted),
                faint: slot(&t.faint, &d.faint),
                accent: slot(&t.accent, &d.accent),
                band: slot(&t.band, &d.band),
                strong: slot(&t.strong, &d.strong),
            }
        }
    }

    impl Default for Palette {
        fn default() -> Self {
            Palette::from(&Theme::default())
        }
    }

    pub fn session_color_rgb(name: &str) -> Option<Color> {
        let canon = super::session_color(name)?;
        let (_, hex) = super::SESSION_COLORS.iter().find(|(n, _)| *n == canon)?;
        let [r, g, b] = parse_hex(hex)?;
        Some(Color::Rgb(r, g, b))
    }

    /// sRGB → linear light. Blending in gamma-encoded bytes darkens the middle
    /// of a ramp (the classic muddy midpoint); decoding first is what keeps a
    /// faint→accent sweep reading as one hue moving, not as a dip.
    fn to_linear(c: u8) -> f64 {
        let c = c as f64 / 255.0;
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn to_srgb(c: f64) -> u8 {
        let c = c.clamp(0.0, 1.0);
        let v = if c <= 0.003_130_8 {
            c * 12.92
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        };
        (v * 255.0).round() as u8
    }

    /// Blend two colors in linear light, `t` clamped to `0.0..=1.0`.
    ///
    /// Only `Color::Rgb` can be interpolated. Every `Palette` slot is `Rgb` by
    /// construction, but `Color` is a wider enum than the palette can produce,
    /// so a non-`Rgb` input degrades to a hard switch at the midpoint rather
    /// than to a panic or a wrong color.
    pub fn blend(a: Color, b: Color, t: f64) -> Color {
        let t = t.clamp(0.0, 1.0);
        let (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) = (a, b) else {
            return if t < 0.5 { a } else { b };
        };
        let mix = |x: u8, y: u8| to_srgb(to_linear(x) * (1.0 - t) + to_linear(y) * t);
        Color::Rgb(mix(ar, br), mix(ag, bg), mix(ab, bb))
    }

    /// `n` colors stepping evenly from `a` to `b`, both endpoints included.
    /// `n == 1` yields `a` alone (no midpoint to speak of); `n == 0` yields
    /// nothing.
    pub fn ramp(a: Color, b: Color, n: usize) -> Vec<Color> {
        if n <= 1 {
            return Vec::from_iter((n == 1).then_some(a));
        }
        (0..n)
            .map(|i| blend(a, b, i as f64 / (n - 1) as f64))
            .collect()
    }
}
#[cfg(feature = "ratatui")]
pub use palette::{blend, ramp, session_color_rgb, Palette};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_working_frames_keep_their_order_and_count() {
        assert_eq!(WORKING_FRAMES.len(), 16);
        assert_eq!(WORKING_FRAMES[0], "⠑");
        assert_eq!(WORKING_FRAMES[8], "⠔");
        assert_eq!(WORKING_FRAMES[15], "⠑");
    }

    #[test]
    fn session_colors_are_the_eight_names_and_all_parse() {
        let names: Vec<_> = SESSION_COLORS.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            ["red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan"]
        );
        for (n, hex) in SESSION_COLORS {
            assert!(parse_hex(hex).is_some(), "{n}: {hex}");
        }
    }

    #[test]
    fn session_color_ignores_case_and_refuses_default_and_unknowns() {
        assert_eq!(session_color("Pink"), Some("pink"));
        assert_eq!(session_color("CYAN"), Some("cyan"));
        for bad in ["default", "", "magenta", "#ff0000", " red"] {
            assert_eq!(session_color(bad), None, "{bad}");
        }
    }

    /// 0061 T10: `**bold**` needs a role of its own — borrowing `active`
    /// would mean "a tool is working" in the middle of a sentence.
    #[test]
    fn every_preset_defines_strong() {
        for name in [
            "default",
            "tokyo-night",
            "catppuccin",
            "gruvbox",
            "nord",
            "dracula",
            "warm",
        ] {
            let t = preset(name).unwrap_or_else(|| panic!("preset {name}"));
            assert!(
                parse_hex(&t.strong).is_some(),
                "{name} has no valid strong: {}",
                t.strong
            );
            assert_ne!(t.strong, t.ink, "{name}: strong must read as emphasis");
        }
    }

    #[test]
    fn preset_default_equals_theme_default() {
        assert_eq!(preset("default"), Some(Theme::default()));
    }
    #[test]
    fn default_is_tokyo_night() {
        assert_eq!(Theme::default(), preset("tokyo-night").unwrap());
    }
    #[test]
    fn preset_known_returns_palette() {
        let t = preset("tokyo-night").expect("exists");
        assert_eq!(t.blocked, "#f7768e");
        assert_eq!(t.accent, "#7aa2f7");
    }
    #[test]
    fn presets_list_the_six_in_display_order() {
        assert_eq!(
            PRESETS,
            &[
                "tokyo-night",
                "catppuccin",
                "gruvbox",
                "nord",
                "dracula",
                "warm"
            ]
        );
    }
    #[test]
    fn every_listed_preset_resolves() {
        for name in PRESETS {
            assert!(preset(name).is_some(), "{name}");
        }
    }
    #[test]
    fn preset_accepts_only_listed_names_and_default() {
        for name in [
            "Tokyo-Night",
            "TOKYO-NIGHT",
            "tokyonight",
            "tokyo_night",
            " nord",
            "nord ",
            "Nord",
            "solarized",
            "catppuccin-mocha",
            "Default",
            "",
        ] {
            assert_eq!(preset(name), None, "{name:?}");
        }
        assert!(preset("default").is_some());
    }
    #[test]
    fn default_preset_equals_first_listed() {
        assert_eq!(preset("default"), preset(PRESETS[0]));
    }
    #[test]
    fn preset_unknown_is_none() {
        assert_eq!(preset("nope"), None);
    }
    #[test]
    fn density_parses_and_maps_to_spacing() {
        assert_eq!(Density::parse("compact"), Some(Density::Compact));
        assert_eq!(Density::parse(" Comfortable "), Some(Density::Comfortable));
        assert_eq!(Density::parse("SPACIOUS"), Some(Density::Spacious));
        assert_eq!(Density::parse("cozy"), None);
        assert_eq!(Density::default(), Density::Comfortable);
        // Compact reproduces today's edge-to-edge, no-blank look.
        assert_eq!(
            (Density::Compact.blank_lines(), Density::Compact.gutter()),
            (0, 0)
        );
        assert_eq!(Density::Comfortable.gutter(), 2);
        assert_eq!(Density::Spacious.gutter(), 4);
    }
    #[test]
    fn all_named_presets_exist() {
        for name in [
            "default",
            "tokyo-night",
            "catppuccin",
            "gruvbox",
            "nord",
            "dracula",
            "warm",
        ] {
            assert!(preset(name).is_some(), "missing {name}");
        }
    }
    #[test]
    fn warm_preset_is_low_blue() {
        // The whole point of "warm" is that its ink and accent are not the
        // cool blue-grey of the default — guard against a copy-paste that
        // reintroduces a blue.
        let w = preset("warm").expect("warm exists");
        assert_ne!(w.ink, Theme::default().ink);
        assert_eq!(w.accent, "#e0a458");
    }
    #[test]
    fn resolve_no_preset_is_default() {
        let (theme, warn) = ThemeConfig::default().resolve();
        assert_eq!(theme, Theme::default());
        assert!(warn.is_none());
    }
    #[test]
    fn resolve_known_preset() {
        let tc = ThemeConfig {
            preset: Some("gruvbox".into()),
            ..Default::default()
        };
        let (theme, warn) = tc.resolve();
        assert_eq!(theme, preset("gruvbox").unwrap());
        assert!(warn.is_none());
    }
    #[test]
    fn resolve_unknown_preset_defaults_with_warning() {
        let tc = ThemeConfig {
            preset: Some("typo".into()),
            ..Default::default()
        };
        let (theme, warn) = tc.resolve();
        assert_eq!(theme, Theme::default());
        assert!(warn.as_deref().unwrap().contains("typo"));
    }
    #[test]
    fn resolve_preset_with_override() {
        let tc = ThemeConfig {
            preset: Some("gruvbox".into()),
            blocked: Some("#ff0000".into()),
            ..Default::default()
        };
        let (theme, _) = tc.resolve();
        assert_eq!(theme.blocked, "#ff0000");
        assert_eq!(theme.idle, preset("gruvbox").unwrap().idle);
    }

    #[test]
    fn parse_hex_accepts_valid_with_and_without_hash() {
        assert_eq!(parse_hex("#7ee07e"), Some([0x7e, 0xe0, 0x7e]));
        assert_eq!(parse_hex("7ee07e"), Some([0x7e, 0xe0, 0x7e]));
    }

    #[test]
    fn parse_hex_rejects_non_hex_and_wrong_length() {
        assert_eq!(parse_hex("nonsense"), None);
        assert_eq!(parse_hex("#fff"), None);
        assert_eq!(parse_hex("#gggggg"), None);
    }

    #[test]
    fn parse_hex_rejects_six_byte_multibyte_without_panicking() {
        // "aéaé" is 6 bytes but not char-aligned at 2/4; must reject, not panic.
        assert_eq!(parse_hex("aéaé"), None);
    }

    #[test]
    fn resolve_ignores_invalid_color_and_warns() {
        let tc = ThemeConfig {
            active: Some("notacolor".into()),
            ..Default::default()
        };
        let (theme, warn) = tc.resolve();
        assert_eq!(
            theme.active,
            Theme::default().active,
            "bad color keeps base"
        );
        let w = warn.expect("invalid color should warn");
        assert!(
            w.contains("active"),
            "warning names the offending slot: {w}"
        );
    }

    #[test]
    fn resolve_reports_both_unknown_preset_and_bad_color() {
        let tc = ThemeConfig {
            preset: Some("typo".into()),
            blocked: Some("xyz".into()),
            ..Default::default()
        };
        let w = tc.resolve().1.expect("should warn");
        assert!(w.contains("typo"), "mentions preset: {w}");
        assert!(w.contains("blocked"), "mentions color: {w}");
    }
}

#[cfg(all(test, feature = "ratatui"))]
mod palette_tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn session_color_rgb_goes_through_the_table() {
        assert_eq!(session_color_rgb("RED"), {
            let [r, g, b] = parse_hex(SESSION_COLORS[0].1).unwrap();
            Some(Color::Rgb(r, g, b))
        });
        assert_eq!(session_color_rgb("default"), None);
    }

    #[test]
    fn palette_from_theme_converts_hex_to_rgb() {
        let p = Palette::from(&Theme::default());
        // tokyo-night, the default palette
        assert_eq!(p.active, Color::Rgb(0xe0, 0xaf, 0x68));
        assert_eq!(p.band, Color::Rgb(0x29, 0x2e, 0x42));
    }

    #[test]
    fn invalid_slot_falls_back_to_default_theme_color() {
        let t = Theme {
            accent: "notacolor".into(),
            ..Theme::default()
        };
        let p = Palette::from(&t);
        assert_eq!(p.accent, Color::Rgb(0x7a, 0xa2, 0xf7));
    }

    #[test]
    fn every_preset_resolves_to_a_palette() {
        for name in [
            "default",
            "tokyo-night",
            "catppuccin",
            "gruvbox",
            "nord",
            "dracula",
        ] {
            let _ = Palette::from(&preset(name).expect("known preset"));
        }
    }
}
