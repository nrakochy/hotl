#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    TrueColor,
    Colors256,
    Colors16,
    NoColor,
}

impl ColorDepth {
    pub fn label(self) -> &'static str {
        match self {
            ColorDepth::TrueColor => "24-bit colour",
            ColorDepth::Colors256 => "256 colours",
            ColorDepth::Colors16 => "16 colours",
            ColorDepth::NoColor => "no colour",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColorEnv {
    pub hotl_color: Option<String>,
    pub no_color: Option<String>,
    pub colorterm: Option<String>,
    pub term: Option<String>,
    pub term_program: Option<String>,
    pub is_windows: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorChoice {
    pub depth: ColorDepth,
    pub rule: &'static str,
    pub warning: Option<String>,
}

pub fn color_depth(env: &ColorEnv) -> ColorDepth {
    color_choice(env).depth
}

fn set(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

pub fn color_choice(env: &ColorEnv) -> ColorChoice {
    let mut warning = None;
    if let Some(value) = set(&env.hotl_color) {
        let depth = match value.to_ascii_lowercase().as_str() {
            "truecolor" => Some(ColorDepth::TrueColor),
            "256" => Some(ColorDepth::Colors256),
            "16" => Some(ColorDepth::Colors16),
            "none" => Some(ColorDepth::NoColor),
            _ => None,
        };
        match depth {
            Some(depth) => {
                return ColorChoice {
                    depth,
                    rule: "HOTL_COLOR asks for it",
                    warning: None,
                }
            }
            None => {
                warning = Some(format!(
                    "HOTL_COLOR={value:?} is not one of truecolor, 256, 16 or none; it is ignored"
                ))
            }
        }
    }
    let term = set(&env.term).unwrap_or("");
    let colorterm = set(&env.colorterm).unwrap_or("");
    let (depth, rule) = if set(&env.no_color).is_some() {
        (ColorDepth::NoColor, "NO_COLOR is set")
    } else if colorterm.eq_ignore_ascii_case("truecolor") || colorterm.eq_ignore_ascii_case("24bit")
    {
        (
            ColorDepth::TrueColor,
            "COLORTERM says the terminal shows 24-bit colour",
        )
    } else if env.is_windows {
        (
            ColorDepth::TrueColor,
            "Windows terminals show 24-bit colour",
        )
    } else if term.contains("direct") {
        (
            ColorDepth::TrueColor,
            "TERM names a terminal that shows 24-bit colour",
        )
    } else if term.contains("256color") {
        (
            ColorDepth::Colors256,
            "TERM names a 256-colour terminal and COLORTERM does not say 24-bit",
        )
    } else {
        (
            ColorDepth::Colors16,
            "neither COLORTERM nor TERM says the terminal shows more than 16 colours",
        )
    };
    ColorChoice {
        depth,
        rule,
        warning,
    }
}

#[cfg(feature = "ratatui")]
mod lower {
    use super::ColorDepth;
    use ratatui::buffer::Buffer;
    use ratatui::style::{Color, Modifier};

    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

    const NAMED: [(Color, [u8; 3]); 16] = [
        (Color::Black, [0, 0, 0]),
        (Color::Red, [205, 0, 0]),
        (Color::Green, [0, 205, 0]),
        (Color::Yellow, [205, 205, 0]),
        (Color::Blue, [0, 0, 238]),
        (Color::Magenta, [205, 0, 205]),
        (Color::Cyan, [0, 205, 205]),
        (Color::Gray, [229, 229, 229]),
        (Color::DarkGray, [127, 127, 127]),
        (Color::LightRed, [255, 0, 0]),
        (Color::LightGreen, [0, 255, 0]),
        (Color::LightYellow, [255, 255, 0]),
        (Color::LightBlue, [92, 92, 255]),
        (Color::LightMagenta, [255, 0, 255]),
        (Color::LightCyan, [0, 255, 255]),
        (Color::White, [255, 255, 255]),
    ];

    fn distance(a: [u8; 3], b: [u8; 3]) -> u32 {
        a.iter()
            .zip(b)
            .map(|(&x, y)| (x as i32 - y as i32).pow(2) as u32)
            .sum()
    }

    fn cube_step(v: u8) -> usize {
        (0..CUBE.len())
            .min_by_key(|&i| (CUBE[i] as i32 - v as i32).abs())
            .unwrap_or(0)
    }

    pub(crate) fn to_256(color: Color) -> Color {
        let Color::Rgb(r, g, b) = color else {
            return color;
        };
        let (ri, gi, bi) = (cube_step(r), cube_step(g), cube_step(b));
        let cube = [CUBE[ri], CUBE[gi], CUBE[bi]];
        let cube_index = 16 + 36 * ri + 6 * gi + bi;
        let mean = (r as i32 + g as i32 + b as i32) / 3;
        let step = ((mean - 8 + 5) / 10).clamp(0, 23);
        let v = (8 + 10 * step) as u8;
        let grey_index = 232 + step as usize;
        let index = if distance([r, g, b], [v, v, v]) < distance([r, g, b], cube) {
            grey_index
        } else {
            cube_index
        };
        Color::Indexed(index as u8)
    }

    pub(crate) fn to_16(color: Color) -> Color {
        let Color::Rgb(r, g, b) = color else {
            return color;
        };
        NAMED
            .iter()
            .min_by_key(|(_, rgb)| distance([r, g, b], *rgb))
            .map(|(c, _)| *c)
            .unwrap_or(color)
    }

    pub fn downgrade(buf: &mut Buffer, depth: ColorDepth) {
        let lower: fn(Color) -> Color = match depth {
            ColorDepth::TrueColor => return,
            ColorDepth::Colors256 => to_256,
            ColorDepth::Colors16 => to_16,
            ColorDepth::NoColor => {
                for cell in &mut buf.content {
                    if cell.bg != Color::Reset {
                        cell.modifier.toggle(Modifier::REVERSED);
                    }
                    cell.fg = Color::Reset;
                    cell.bg = Color::Reset;
                }
                return;
            }
        };
        for cell in &mut buf.content {
            cell.fg = lower(cell.fg);
            cell.bg = lower(cell.bg);
        }
    }
}

#[cfg(feature = "ratatui")]
pub use lower::downgrade;
#[cfg(all(test, feature = "ratatui"))]
use lower::{to_16, to_256};

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> ColorEnv {
        ColorEnv {
            term: Some("xterm".into()),
            ..ColorEnv::default()
        }
    }

    #[test]
    fn the_environment_picks_the_colour_level() {
        let rows: Vec<(&str, ColorEnv, ColorDepth)> = vec![
            (
                "HOTL_COLOR truecolor",
                ColorEnv {
                    hotl_color: Some("truecolor".into()),
                    ..env()
                },
                ColorDepth::TrueColor,
            ),
            (
                "HOTL_COLOR 256",
                ColorEnv {
                    hotl_color: Some("256".into()),
                    colorterm: Some("truecolor".into()),
                    ..env()
                },
                ColorDepth::Colors256,
            ),
            (
                "HOTL_COLOR 16",
                ColorEnv {
                    hotl_color: Some("16".into()),
                    ..env()
                },
                ColorDepth::Colors16,
            ),
            (
                "HOTL_COLOR none",
                ColorEnv {
                    hotl_color: Some("none".into()),
                    ..env()
                },
                ColorDepth::NoColor,
            ),
            (
                "HOTL_COLOR unknown is ignored",
                ColorEnv {
                    hotl_color: Some("lots".into()),
                    colorterm: Some("truecolor".into()),
                    ..env()
                },
                ColorDepth::TrueColor,
            ),
            (
                "NO_COLOR",
                ColorEnv {
                    no_color: Some("1".into()),
                    colorterm: Some("truecolor".into()),
                    ..env()
                },
                ColorDepth::NoColor,
            ),
            (
                "COLORTERM truecolor",
                ColorEnv {
                    colorterm: Some("truecolor".into()),
                    ..env()
                },
                ColorDepth::TrueColor,
            ),
            (
                "COLORTERM 24bit",
                ColorEnv {
                    colorterm: Some("24bit".into()),
                    ..env()
                },
                ColorDepth::TrueColor,
            ),
            (
                "Windows",
                ColorEnv {
                    is_windows: true,
                    term: None,
                    ..env()
                },
                ColorDepth::TrueColor,
            ),
            (
                "TERM direct",
                ColorEnv {
                    term: Some("xterm-direct".into()),
                    ..env()
                },
                ColorDepth::TrueColor,
            ),
            (
                "TERM 256color",
                ColorEnv {
                    term: Some("xterm-256color".into()),
                    ..env()
                },
                ColorDepth::Colors256,
            ),
            ("anything else", env(), ColorDepth::Colors16),
        ];
        for (name, e, want) in rows {
            assert_eq!(color_depth(&e), want, "{name}");
        }
    }

    #[test]
    fn an_unknown_hotl_color_warns_once_and_names_the_choices() {
        let choice = color_choice(&ColorEnv {
            hotl_color: Some("lots".into()),
            ..env()
        });
        let warning = choice.warning.expect("a warning");
        assert!(warning.contains("lots"), "{warning}");
        assert!(warning.contains("truecolor, 256, 16 or none"), "{warning}");
        assert!(color_choice(&env()).warning.is_none());
    }

    #[test]
    fn an_empty_no_color_is_ignored() {
        let e = ColorEnv {
            no_color: Some(String::new()),
            colorterm: Some("truecolor".into()),
            ..env()
        };
        assert_eq!(color_depth(&e), ColorDepth::TrueColor);
    }

    #[test]
    fn hotl_color_outranks_no_color() {
        let e = ColorEnv {
            hotl_color: Some("256".into()),
            no_color: Some("1".into()),
            ..env()
        };
        assert_eq!(color_depth(&e), ColorDepth::Colors256);
    }

    #[test]
    fn tmux_256color_without_colorterm_is_256() {
        let e = ColorEnv {
            term: Some("tmux-256color".into()),
            term_program: Some("tmux".into()),
            ..ColorEnv::default()
        };
        let choice = color_choice(&e);
        assert_eq!(choice.depth, ColorDepth::Colors256);
        assert!(choice.rule.contains("TERM"), "{}", choice.rule);
    }
}

#[cfg(all(test, feature = "ratatui"))]
mod downgrade_tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier, Style};

    fn xterm_256(i: u8) -> [u8; 3] {
        match i {
            16..=231 => {
                let n = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
                [level(n / 36), level((n / 6) % 6), level(n % 6)]
            }
            232..=255 => {
                let v = 8 + 10 * (i - 232);
                [v, v, v]
            }
            _ => panic!("index {i} is one of the first sixteen"),
        }
    }

    #[test]
    fn the_nearest_256_index_never_uses_the_first_sixteen() {
        for r in (0..=255u16).step_by(17) {
            for g in (0..=255u16).step_by(17) {
                for b in (0..=255u16).step_by(17) {
                    let Color::Indexed(i) = to_256(Color::Rgb(r as u8, g as u8, b as u8)) else {
                        panic!("not an index");
                    };
                    assert!(i >= 16, "({r},{g},{b}) -> {i}");
                    let _ = xterm_256(i);
                }
            }
        }
        assert_eq!(to_256(Color::Rgb(255, 0, 0)), Color::Indexed(196));
        assert_eq!(to_256(Color::Rgb(0, 0, 0)), Color::Indexed(16));
        assert_eq!(to_256(Color::Rgb(255, 255, 255)), Color::Indexed(231));
    }

    #[test]
    fn pure_grey_maps_to_the_grey_ramp() {
        assert_eq!(to_256(Color::Rgb(128, 128, 128)), Color::Indexed(244));
        assert_eq!(to_256(Color::Rgb(0x30, 0x30, 0x30)), Color::Indexed(236));
    }

    #[test]
    fn the_nearest_16_colour_is_a_named_colour() {
        assert_eq!(to_16(Color::Rgb(0x29, 0x2e, 0x42)), Color::Black);
        assert_eq!(to_16(Color::Rgb(250, 10, 10)), Color::LightRed);
        assert_eq!(to_16(Color::Rgb(250, 250, 250)), Color::White);
        assert_eq!(to_16(Color::Rgb(0x7a, 0xa2, 0xf7)), Color::LightBlue);
    }

    fn sample() -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
        buf[(0, 0)]
            .set_symbol("a")
            .set_style(Style::new().fg(Color::Rgb(200, 100, 50)).bold());
        buf[(1, 0)].set_symbol("b").set_style(
            Style::new()
                .fg(Color::Rgb(1, 2, 3))
                .bg(Color::Rgb(250, 200, 100))
                .italic(),
        );
        buf[(2, 0)]
            .set_symbol("c")
            .set_style(Style::new().fg(Color::Indexed(3)).dim().reversed());
        buf
    }

    #[test]
    fn downgrade_at_24_bit_changes_nothing() {
        let mut buf = sample();
        downgrade(&mut buf, ColorDepth::TrueColor);
        assert_eq!(buf, sample());
    }

    #[test]
    fn downgrade_to_none_keeps_bold_and_reverses_filled_cells() {
        let mut buf = sample();
        downgrade(&mut buf, ColorDepth::NoColor);
        for cell in &buf.content {
            assert_eq!(cell.fg, Color::Reset);
            assert_eq!(cell.bg, Color::Reset);
        }
        assert_eq!(buf[(0, 0)].modifier, Modifier::BOLD);
        assert_eq!(buf[(1, 0)].modifier, Modifier::ITALIC | Modifier::REVERSED);
        assert_eq!(buf[(2, 0)].modifier, Modifier::DIM | Modifier::REVERSED);
        assert_eq!(buf[(1, 0)].symbol(), "b");
    }

    #[test]
    fn a_reversed_cell_over_a_fill_still_stands_out_with_no_colour() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));
        let fill = Style::new().bg(Color::Rgb(40, 40, 60));
        buf[(0, 0)].set_symbol("a").set_style(fill);
        buf[(1, 0)].set_symbol("b").set_style(fill.reversed());
        downgrade(&mut buf, ColorDepth::NoColor);
        assert_ne!(buf[(0, 0)].modifier, buf[(1, 0)].modifier);
        assert!(buf[(0, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn downgrade_to_256_and_16_touches_only_rgb() {
        let mut buf = sample();
        downgrade(&mut buf, ColorDepth::Colors256);
        assert!(matches!(buf[(0, 0)].fg, Color::Indexed(i) if i >= 16));
        assert!(matches!(buf[(1, 0)].bg, Color::Indexed(i) if i >= 16));
        assert_eq!(buf[(0, 0)].bg, Color::Reset);
        assert_eq!(buf[(2, 0)].fg, Color::Indexed(3));
        let mut buf = sample();
        downgrade(&mut buf, ColorDepth::Colors16);
        assert!(!matches!(
            buf[(0, 0)].fg,
            Color::Rgb(..) | Color::Indexed(_)
        ));
        assert!(!matches!(
            buf[(1, 0)].bg,
            Color::Rgb(..) | Color::Indexed(_)
        ));
        assert_eq!(buf[(2, 0)].fg, Color::Indexed(3));
    }
}
