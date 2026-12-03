//! Display-width wrapping, done up front instead of inside a widget.
//!
//! Ratatui's `Wrap` re-flows while it renders, so the caller never learns how
//! many rows a line became — and both the transcript's follow-scroll and the
//! input's cursor need exactly that number. Wrapping here keeps those in
//! lock-step with what actually lands on screen. Widths are display columns
//! (the same measure the backend uses), so a wide glyph can't overrun the edge.

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

#[cfg(test)]
thread_local! {
    static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn visit(n: usize) {
    VISITED.with(|v| v.set(v.get() + n));
}

#[cfg(not(test))]
fn visit(_: usize) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub chars: (usize, usize),
    pub bytes: (usize, usize),
}

/// Char ranges covering `text`, each at most `width` display columns wide.
/// Breaks after the last space that fits; a word longer than the row is cut.
/// Ranges are contiguous and cover every char — that total coverage is what
/// lets a cursor's char index map back to exactly one row.
///
/// Walks `char_indices` with a byte cursor instead of collecting a
/// `Vec<char>` — zero allocation beyond the output, and each row re-scans at
/// most its own chars (a space break resumes from the break's byte offset).
/// Differential-tested against the old implementation
/// (`rows_matches_the_reference_implementation`).
pub fn rows(text: &str, width: usize) -> Vec<Row> {
    if text.is_empty() || width == 0 {
        return vec![Row {
            chars: (0, text.chars().count()),
            bytes: (0, text.len()),
        }];
    }
    let mut out = Vec::new();
    let mut row_char = 0usize; // char index where the current row starts
    let mut row_byte = 0usize; // its byte offset
    loop {
        let mut used = 0usize;
        // Char/byte position AFTER the last space seen in this row.
        let mut space: Option<(usize, usize)> = None;
        let mut i = row_char;
        // (char, byte) of the first char that does NOT fit, if any.
        let mut overflow = None;
        for (b, c) in text[row_byte..].char_indices() {
            visit(1);
            let w = cell_width(c);
            if used + w > width {
                overflow = Some((i, row_byte + b));
                break;
            }
            used += w;
            if c == ' ' {
                space = Some((i + 1, row_byte + b + 1));
            }
            i += 1;
        }
        let Some((fits_char, fits_byte)) = overflow else {
            // Everything left fits: the trailing row.
            out.push(Row {
                chars: (row_char, i),
                bytes: (row_byte, text.len()),
            });
            return out;
        };
        // Break after the last space that fits, else cut at the overflow;
        // `max(start + 1)` guarantees progress when even one char overflows.
        let (brk_char, brk_byte) = match space {
            Some(sp) => sp,
            None if fits_char == row_char => {
                let first = text[row_byte..].chars().next().expect("non-empty row");
                (row_char + 1, row_byte + first.len_utf8())
            }
            None => (fits_char, fits_byte),
        };
        out.push(Row {
            chars: (row_char, brk_char),
            bytes: (row_byte, brk_byte),
        });
        (row_char, row_byte) = (brk_char, brk_byte);
        // A break that consumed the final char ends the text with no empty
        // trailing row — the reference's `while start < len` exit.
        if row_byte == text.len() {
            return out;
        }
    }
}

pub fn columns(text: &str, bytes: (usize, usize)) -> usize {
    slice(text, bytes).chars().map(cell_width).sum()
}

pub fn cell_width(c: char) -> usize {
    if c == '\t' {
        hotl_theme::text::TAB_STOP
    } else {
        c.width().unwrap_or(0)
    }
}

pub fn slice(text: &str, bytes: (usize, usize)) -> &str {
    &text[bytes.0..bytes.1]
}

/// Split one styled line into as many rows as it needs, preserving each span's
/// style across the break. A line that already fits is handed back untouched.
pub fn line<'a>(line: &Line<'a>, width: usize) -> Vec<Line<'a>> {
    joined(line, width).into_iter().map(|(l, _)| l).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Join {
    #[default]
    Newline,
    Space,
    None,
}

pub fn joined<'a>(line: &Line<'a>, width: usize) -> Vec<(Line<'a>, Join)> {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let rows = rows(&text, width);
    if rows.len() <= 1 {
        return vec![(line.clone(), Join::Newline)];
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut spans = line.spans.iter().peekable();
    let mut span_start = 0usize;
    for (i, row) in rows.iter().enumerate() {
        let (lo, hi) = row.bytes;
        let mut pieces = Vec::new();
        while let Some(span) = spans.peek() {
            visit(1);
            let span_end = span_start + span.content.len();
            let (from, to) = (lo.max(span_start), hi.min(span_end));
            if from < to {
                visit(to - from);
                pieces.push(Span::styled(
                    span.content[from - span_start..to - span_start].to_string(),
                    span.style,
                ));
            }
            if span_end > hi {
                break;
            }
            span_start = span_end;
            spans.next();
        }
        let join = match i {
            0 => Join::Newline,
            _ if text[..lo].ends_with(' ') => Join::Space,
            _ => Join::None,
        };
        out.push((
            Line {
                spans: pieces,
                style: line.style,
                alignment: line.alignment,
            },
            join,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Style};

    /// The pre-0033 implementation, verbatim — the oracle the zero-alloc
    /// rewrite is differential-tested against.
    fn rows_reference(text: &str, width: usize) -> Vec<(usize, usize)> {
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() || width == 0 {
            return vec![(0, chars.len())];
        }
        let mut out = Vec::new();
        let mut start = 0;
        while start < chars.len() {
            let fits = start + fit(&chars[start..], width);
            if fits >= chars.len() {
                out.push((start, chars.len()));
                break;
            }
            let brk = chars[start..fits]
                .iter()
                .rposition(|c| *c == ' ')
                .map_or(fits, |i| start + i + 1)
                .max(start + 1);
            out.push((start, brk));
            start = brk;
        }
        out
    }

    /// `fit` as it was when `rows_reference` was live code.
    fn fit(chars: &[char], width: usize) -> usize {
        let mut used = 0;
        for (i, c) in chars.iter().enumerate() {
            used += c.width().unwrap_or(0);
            if used > width {
                return i;
            }
        }
        chars.len()
    }

    #[test]
    fn byte_ranges_match_character_ranges_for_mixed_width_text() {
        let corpus = [
            "",
            "mixed 日本語 and ascii wrapping テスト here",
            "e\u{301}e\u{301}e\u{301} combining marks e\u{301} everywhere",
            "🦀🦀🦀 emoji 🎉 row 🚀🚀 with spaces",
            "🦀日本a b日本🦀ascii mixed hard",
            "tab\there and\tthere ü ö ß",
        ];
        for text in corpus {
            let byte_of = |c: usize| text.char_indices().nth(c).map_or(text.len(), |(b, _)| b);
            for width in 0..=40 {
                for row in rows(text, width) {
                    assert_eq!(
                        row.bytes,
                        (byte_of(row.chars.0), byte_of(row.chars.1)),
                        "text={text:?} width={width}"
                    );
                    let by_chars: String = text
                        .chars()
                        .skip(row.chars.0)
                        .take(row.chars.1 - row.chars.0)
                        .collect();
                    assert_eq!(slice(text, row.bytes), by_chars);
                    assert_eq!(
                        columns(text, row.bytes),
                        by_chars.chars().map(cell_width).sum::<usize>()
                    );
                }
            }
        }
    }

    #[test]
    fn wrapping_a_long_line_visits_each_character_a_bounded_number_of_times() {
        let text = "word ".repeat(40_000);
        let styled = Line::from(vec![
            Span::styled(text[..100_000].to_string(), Style::new().fg(Color::Red)),
            Span::styled(text[100_000..].to_string(), Style::new().fg(Color::Blue)),
        ]);
        VISITED.with(|v| v.set(0));
        let out = line(&styled, 80);
        let visited = VISITED.with(|v| v.get());
        assert_eq!(out.len(), 2_500);
        assert!(
            visited <= 4 * text.len(),
            "visited {visited} for {} bytes",
            text.len()
        );
    }

    #[test]
    fn rows_matches_the_reference_implementation() {
        let corpus = [
            "",
            " ",
            "   leading and trailing   ",
            "the quick brown fox jumps over the lazy dog",
            "averyveryverylongwordwithnospacesatallinit then short",
            "日本語のテキストです これは折り返しのテスト",
            "mixed 日本語 and ascii wrapping テスト here",
            "e\u{301}e\u{301}e\u{301} combining marks e\u{301} everywhere",
            "🦀🦀🦀 emoji 🎉 row 🚀🚀 with spaces",
            "🦀日本a b日本🦀ascii mixed hard",
            "word  double  spaces   triple",
            "\n \n",
        ];
        for text in corpus {
            for width in 1..=120 {
                assert_eq!(
                    char_rows(text, width),
                    rows_reference(text, width),
                    "text={text:?} width={width}"
                );
            }
            assert_eq!(
                char_rows(text, 0),
                rows_reference(text, 0),
                "width=0 {text:?}"
            );
        }
    }

    fn char_rows(text: &str, width: usize) -> Vec<(usize, usize)> {
        rows(text, width).iter().map(|r| r.chars).collect()
    }

    fn texts(text: &str, width: usize) -> Vec<String> {
        rows(text, width)
            .iter()
            .map(|r| slice(text, r.bytes).to_string())
            .collect()
    }

    #[test]
    fn short_text_is_one_row_and_ranges_cover_every_char() {
        assert_eq!(char_rows("hello", 10), vec![(0, 5)]);
        assert_eq!(char_rows("", 10), vec![(0, 0)]);
        assert_eq!(
            char_rows("exactly!!", 9),
            vec![(0, 9)],
            "an exact fit never wraps"
        );
    }

    #[test]
    fn wrapping_prefers_the_last_space_that_fits() {
        assert_eq!(texts("one two three", 8), vec!["one two ", "three"]);
    }

    #[test]
    fn a_word_longer_than_the_row_is_cut_hard() {
        assert_eq!(texts("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn ranges_are_contiguous_and_total() {
        let text = "the quick brown fox jumps over the lazy dog";
        for width in 1..12 {
            let r = char_rows(text, width);
            assert_eq!(r[0].0, 0, "width {width}");
            assert_eq!(r.last().unwrap().1, text.chars().count(), "width {width}");
            for pair in r.windows(2) {
                assert_eq!(pair[0].1, pair[1].0, "gap at width {width}");
            }
        }
    }

    #[test]
    fn wide_glyphs_are_measured_in_columns_not_chars() {
        // Each of these is two columns wide, so only two fit in a 5-col row.
        assert_eq!(texts("日本語", 5), vec!["日本", "語"]);
        assert_eq!(columns("日本", (0, 6)), 4);
    }

    #[test]
    fn splitting_a_line_keeps_each_spans_style() {
        let src = Line::from(vec![
            Span::styled("aaaa", Style::new().fg(Color::Red)),
            Span::styled("bbbb", Style::new().fg(Color::Blue)),
        ]);
        let out = line(&src, 3);
        let flat: Vec<(String, Option<Color>)> = out
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| (s.content.to_string(), s.style.fg))
            .collect();
        assert_eq!(
            flat,
            vec![
                ("aaa".into(), Some(Color::Red)),
                ("a".into(), Some(Color::Red)),
                ("bb".into(), Some(Color::Blue)),
                ("bb".into(), Some(Color::Blue)),
            ]
        );
    }

    #[test]
    fn each_row_says_how_it_joins_the_row_above() {
        let joins: Vec<Join> = joined(&Line::raw("one two abcdefghij"), 8)
            .into_iter()
            .map(|(_, j)| j)
            .collect();
        assert_eq!(joins, vec![Join::Newline, Join::Space, Join::None]);
        assert_eq!(
            joined(&Line::raw("short"), 8)[0].1,
            Join::Newline,
            "a line that fits starts a new line"
        );
    }

    #[test]
    fn splitting_carries_the_line_level_style() {
        let src = Line::styled("one two three", Style::new().fg(Color::Green));
        let out = line(&src, 8);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|l| l.style.fg == Some(Color::Green)));
    }
}
