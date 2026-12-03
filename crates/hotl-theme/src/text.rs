use std::borrow::Cow;

use unicode_width::UnicodeWidthChar;

pub const TAB_STOP: usize = 4;

pub fn width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

pub fn cut(text: &str, cols: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += c.width().unwrap_or(0);
        if used > cols {
            return &text[..at];
        }
    }
    text
}

pub fn clip(text: &str, cols: usize) -> Cow<'_, str> {
    if width(text) <= cols {
        return Cow::Borrowed(text);
    }
    if cols == 0 {
        return Cow::Borrowed("");
    }
    Cow::Owned(format!("{}…", cut(text, cols - 1)))
}

pub fn expand_tabs(line: &str, stop: usize) -> Cow<'_, str> {
    if !line.contains('\t') {
        return Cow::Borrowed(line);
    }
    expand_tabs_from(line, stop, &mut 0)
}

pub fn expand_tabs_from<'a>(line: &'a str, stop: usize, col: &mut usize) -> Cow<'a, str> {
    if !line.contains('\t') {
        *col += line.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>();
        return Cow::Borrowed(line);
    }
    let stop = stop.max(1);
    let mut out = String::with_capacity(line.len() + stop * 2);
    for c in line.chars() {
        if c == '\t' {
            let pad = stop - *col % stop;
            out.extend(std::iter::repeat_n(' ', pad));
            *col += pad;
        } else {
            out.push(c);
            *col += c.width().unwrap_or(0);
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_counts_wide_characters_as_two_columns() {
        assert_eq!(width("日本語"), 6);
        assert_eq!(clip("日本語", 5), "日本…");
        assert_eq!(clip("日本語", 4), "日…");
        assert_eq!(clip("a日本", 4), "a日…");
        assert_eq!(width(&clip("🦀🦀🦀🦀", 6)), 5);
        assert_eq!(clip("abc", 0), "");
        assert_eq!(clip("abc", 1), "…");
    }

    #[test]
    fn clip_at_the_exact_width_adds_no_ellipsis() {
        assert_eq!(clip("abcd", 4), "abcd");
        assert_eq!(clip("日本", 4), "日本");
        assert_eq!(clip("", 0), "");
        assert_eq!(clip("abcde", 4), "abc…");
    }

    #[test]
    fn cut_keeps_whole_characters_that_fit() {
        assert_eq!(cut("abcdef", 3), "abc");
        assert_eq!(cut("日本語", 3), "日");
        assert_eq!(cut("日本語", 10), "日本語");
        assert_eq!(cut("abc", 0), "");
    }

    #[test]
    fn a_tab_expands_to_the_next_stop() {
        assert_eq!(expand_tabs("\tx", 4), "    x");
        assert_eq!(expand_tabs("ab\tx", 4), "ab  x");
        assert_eq!(expand_tabs("abcd\tx", 4), "abcd    x");
        assert_eq!(expand_tabs("a\t\tb", 4), "a       b");
        assert_eq!(expand_tabs("ab\tx", 8), "ab      x");
        assert_eq!(expand_tabs("no tabs", 4), "no tabs");
    }

    #[test]
    fn a_tab_after_a_wide_character_counts_columns_not_characters() {
        assert_eq!(expand_tabs("日\tx", 4), "日  x");
        assert_eq!(expand_tabs("日本\tx", 4), "日本    x");
        assert_eq!(expand_tabs("🦀a\tx", 4), "🦀a x");
    }

    #[test]
    fn a_tab_stop_carries_across_pieces_of_one_line() {
        let mut col = 0;
        assert_eq!(expand_tabs_from("ab", 4, &mut col), "ab");
        assert_eq!(expand_tabs_from("\tc", 4, &mut col), "  c");
        assert_eq!(col, 5);
    }
}
