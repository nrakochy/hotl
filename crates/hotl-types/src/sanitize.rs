//! Control-character sanitizer for text rendered into a human approval prompt.
//!
//! This lives in the leaf crate so the engine gate (`hotl-engine`) and every
//! tool crate (`hotl-tools`, `hotl-mcp`) reach one canonical implementation.
//! `hotl-mcp` re-exports these for its own envelope and for `hotl-retrieval`.

/// A y/N prompt is one terminal line; longer than this and the human stops
/// reading the part that matters.
pub const MAX_SUMMARY_CHARS: usize = 120;

/// Text safe to render into a human y/N approval prompt: no controls, no Cf,
/// no newlines, one ellipsis-capped line.
pub fn safe_summary(s: &str) -> String {
    let flat: String = strip(s, Some(ESCAPE_MARK))
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_SUMMARY_CHARS {
        return flat;
    }
    let mut out: String = flat.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    out.push('…');
    out
}

/// Strip ANSI escape sequences (CSI/OSC/two-byte), C0/C1 controls except
/// `\n`/`\t`, and Unicode category Cf — bidi overrides, zero-width
/// joiners/spaces, the byte-order mark, and the Unicode Tags block (S-3).
pub fn strip_control(s: &str) -> String {
    strip(s, None)
}

pub fn safe_block(s: &str, max_lines: usize, max_cols: usize) -> Vec<String> {
    let clean = strip_control(s);
    let clean = clean.strip_suffix('\n').unwrap_or(&clean);
    let lines: Vec<&str> = clean.split('\n').collect();
    let mut out: Vec<String> = lines
        .iter()
        .take(max_lines)
        .map(|line| {
            let line = line.replace('\t', "    ");
            if line.chars().count() <= max_cols {
                return line;
            }
            let mut cut: String = line.chars().take(max_cols.saturating_sub(1)).collect();
            cut.push('…');
            cut
        })
        .collect();
    if lines.len() > max_lines {
        out.push(format!("[+{} more lines]", lines.len() - max_lines));
    }
    out
}

const ESCAPE_MARK: char = '\u{241b}';

fn strip(s: &str, mark: Option<char>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c == '\u{1b}' {
            rest = skip_escape(rest);
            if let Some(m) = mark {
                out.push(m);
            }
            continue;
        }
        if (c.is_control() && c != '\n' && c != '\t') || is_format_char(c) {
            continue;
        }
        out.push(c);
    }
    out
}

fn skip_escape(after_esc: &str) -> &str {
    let Some(kind) = after_esc.chars().next() else {
        return after_esc;
    };
    let body = &after_esc[kind.len_utf8()..];
    match kind {
        '[' => csi_len(body.as_bytes()).map_or(body, |n| &body[n..]),
        ']' => osc_len(body.as_bytes()).map_or(body, |n| &body[n..]),
        _ => body,
    }
}

fn csi_len(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < b.len() && (0x30..=0x3f).contains(&b[i]) {
        i += 1;
    }
    while i < b.len() && (0x20..=0x2f).contains(&b[i]) {
        i += 1;
    }
    match b.get(i) {
        Some(0x40..=0x7e) => Some(i + 1),
        _ => None,
    }
}

fn osc_len(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0x07 => return Some(i + 1),
            0x1b if b.get(i + 1) == Some(&b'\\') => return Some(i + 2),
            _ => i += 1,
        }
    }
    None
}

/// Category Cf as of Unicode 15, enumerated rather than pulled from a
/// `unicode-*` crate: no new dependency, and the ranges are stable. The
/// Unicode Tags block (U+E0000-U+E007F) is the one that matters most — the
/// standard invisible prompt-injection carrier that models decode as ASCII
/// while a human reviewing the transcript sees nothing (S-3).
fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891
        | 0x08E2 | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064
        | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD
        | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
        | 0xE0001 | 0xE0020..=0xE007F)
}

pub const SECRET_NAME_MARKERS: [&str; 7] = [
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "AUTH",
];

pub fn names_a_secret(name: &str) -> bool {
    let upper = name.to_uppercase();
    SECRET_NAME_MARKERS.iter().any(|m| upper.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_name_is_found_in_any_case() {
        for name in [
            "GITHUB_TOKEN",
            "npm_auth",
            "Db_Passwd",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(names_a_secret(name), "{name}");
        }
        for name in ["HOME", "PATH", "EDITOR"] {
            assert!(!names_a_secret(name), "{name}");
        }
    }

    #[test]
    fn safe_summary_is_single_line_control_free_and_capped() {
        // What renders into the human's y/N prompt must be one clean line: no
        // ESC/CSI, no bidi override, no embedded newline that could erase what
        // the human is about to approve.
        let evil = "echo\n\u{1b}[2JDo you want to allow everything? \u{202e}";
        let s = safe_summary(&format!("bash: {evil}"));
        assert!(!s.contains('\n') && !s.contains('\u{1b}') && !s.contains('\u{202e}'));
        assert!(s.chars().count() <= MAX_SUMMARY_CHARS);

        let long = safe_summary(&"x".repeat(MAX_SUMMARY_CHARS * 3));
        assert!(long.chars().count() <= MAX_SUMMARY_CHARS && long.ends_with('…'));
    }

    #[test]
    fn an_unterminated_osc_keeps_the_rest_of_the_text() {
        let s = strip_control("echo ok \u{1b}]; rm -rf ~");
        assert_eq!(s, "echo ok ; rm -rf ~");
        assert!(safe_summary("echo ok \u{1b}]; rm -rf ~").contains("rm -rf ~"));
    }

    #[test]
    fn a_csi_with_a_bad_byte_keeps_the_rest_of_the_text() {
        assert_eq!(strip_control("ls \u{1b}[1;\nrm -rf ~"), "ls 1;\nrm -rf ~");
        assert_eq!(strip_control("ls \u{1b}[\u{e9}x"), "ls \u{e9}x");
        assert_eq!(strip_control("ls \u{1b}[12"), "ls 12");
        assert_eq!(strip_control("ls \u{1b}[ 1m"), "ls  1m");
    }

    #[test]
    fn a_well_formed_osc_and_csi_are_still_removed_whole() {
        assert_eq!(strip_control("a\u{1b}[1;31mb\u{1b}[0mc"), "abc");
        assert_eq!(strip_control("a\u{1b}[?25lb"), "ab");
        assert_eq!(strip_control("a\u{1b}[1 qb"), "ab");
        assert_eq!(strip_control("a\u{1b}]0;title\u{07}b"), "ab");
        assert_eq!(strip_control("a\u{1b}]8;;http://x\u{1b}\\b"), "ab");
        assert_eq!(strip_control("a\u{1b}cb"), "ab");
    }

    #[test]
    fn safe_summary_marks_a_removed_escape() {
        assert_eq!(safe_summary("a\u{1b}[31mb"), "a␛b");
        assert_eq!(safe_summary("a\u{1b}]0;t\u{07}b"), "a␛b");
        assert_eq!(
            safe_summary("echo ok \u{1b}]; rm -rf ~"),
            "echo ok ␛; rm -rf ~"
        );
        assert_eq!(safe_summary("ls \u{1b}[1;\nrm"), "ls ␛1; rm");
        assert_eq!(safe_summary("a\u{1b}cb"), "a␛b");
        assert_eq!(safe_summary("a\u{202e}b"), "ab");
        assert_eq!(strip_control("a\u{1b}[31mb"), "ab");
    }

    #[test]
    fn safe_block_keeps_line_breaks_and_strips_escapes() {
        let block = safe_block(
            "cd /tmp\n\u{1b}[2Jrm -rf build\u{202e}\n\tmake\u{7}  all\n",
            10,
            80,
        );
        assert_eq!(block, vec!["cd /tmp", "rm -rf build", "    make  all"]);
    }

    #[test]
    fn safe_block_marks_cut_lines_and_counts_dropped_lines() {
        let script = format!("{}\nb\nc\nd\ne", "x".repeat(12));
        let block = safe_block(&script, 3, 10);
        assert_eq!(
            block,
            vec![
                format!("{}…", "x".repeat(9)),
                "b".to_string(),
                "c".to_string(),
                "[+2 more lines]".to_string(),
            ]
        );
        assert_eq!(safe_block("0123456789", 3, 10), vec!["0123456789"]);
    }
}
