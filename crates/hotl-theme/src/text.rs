use std::borrow::Cow;

use unicode_width::UnicodeWidthChar;

pub const TAB_STOP: usize = 4;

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
