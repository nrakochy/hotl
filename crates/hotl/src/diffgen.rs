//! Unified-diff generation for the permission ask card.
//!
//! The human approving a `write`/`edit` should see what changes, not just the
//! tool's one-line summary — for a supervision-first product that was the
//! largest single gap in the UI. Generation lives here (the runtime crate)
//! because `write`'s "before" is the file on disk; `hotl-tui` stays pure and
//! only renders the `{op, text}` rows it receives over the wire.
//!
//! A plain LCS over lines, deliberately: `similar` would be nicer and is not
//! worth a workspace dependency for one card.

/// Longest side, in lines, before the O(n·m) LCS table is abandoned for a
/// whole-file replace. A minified bundle must not turn an approval prompt
/// into a multi-second stall.
const LCS_MAX_LINES: usize = 2_000;

const FULL_DIFF_LINES: usize = 2_000;

/// Unchanged lines kept either side of a change.
const CONTEXT_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Ctx,
    Add,
    Del,
    /// The `[+N more lines]` trailer; never part of the file's content.
    Trailer,
}

impl Op {
    /// The wire spelling. `hotl-tui` decodes these back into its own `Op`.
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Ctx => "ctx",
            Op::Add => "add",
            Op::Del => "del",
            Op::Trailer => "trailer",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub op: Op,
    pub text: String,
}

impl DiffLine {
    fn new(op: Op, text: impl Into<String>) -> Self {
        DiffLine {
            op,
            text: text.into(),
        }
    }

    pub fn to_row(&self) -> crate::acp_ext::DiffRow {
        crate::acp_ext::DiffRow {
            op: self.op.as_str().to_string(),
            text: hotl_types::sanitize::show_hidden(&self.text),
        }
    }
}

/// Split into lines, dropping the single empty element a trailing newline
/// produces — `"a\n"` is one line, not two.
fn lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut v: Vec<&str> = text.split('\n').collect();
    if v.last() == Some(&"") {
        v.pop();
    }
    v
}

pub fn unified(old: &str, new: &str) -> Vec<DiffLine> {
    let a = lines(old);
    let b = lines(new);
    let full = if a.len() > LCS_MAX_LINES || b.len() > LCS_MAX_LINES {
        // Too big to diff cheaply: show it as a wholesale replacement rather
        // than stalling the human the engine is already blocked on.
        a.iter()
            .map(|l| DiffLine::new(Op::Del, *l))
            .chain(b.iter().map(|l| DiffLine::new(Op::Add, *l)))
            .collect()
    } else {
        script(&a, &b)
    };
    cap(trim_context(full))
}

/// The full edit script from an LCS table, without context trimming.
fn script(a: &[&str], b: &[&str]) -> Vec<DiffLine> {
    // lcs[i][j] = length of the LCS of a[i..] and b[j..].
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push(DiffLine::new(Op::Ctx, a[i]));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            out.push(DiffLine::new(Op::Del, a[i]));
            i += 1;
        } else {
            out.push(DiffLine::new(Op::Add, b[j]));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|l| DiffLine::new(Op::Del, *l)));
    out.extend(b[j..].iter().map(|l| DiffLine::new(Op::Add, *l)));
    out
}

/// Drop runs of context more than `CONTEXT_LINES` from any change. A file
/// with no changes at all keeps nothing — there is nothing to approve.
fn trim_context(script: Vec<DiffLine>) -> Vec<DiffLine> {
    let changed: Vec<bool> = script.iter().map(|l| l.op != Op::Ctx).collect();
    if !changed.iter().any(|&c| c) {
        return Vec::new();
    }
    script
        .into_iter()
        .enumerate()
        .filter(|(i, l)| {
            l.op != Op::Ctx || {
                let lo = i.saturating_sub(CONTEXT_LINES);
                let hi = (i + CONTEXT_LINES).min(changed.len() - 1);
                changed[lo..=hi].iter().any(|&c| c)
            }
        })
        .map(|(_, l)| l)
        .collect()
}

fn cap(mut d: Vec<DiffLine>) -> Vec<DiffLine> {
    if d.len() <= FULL_DIFF_LINES {
        return d;
    }
    let hidden = d.len() - FULL_DIFF_LINES;
    d.truncate(FULL_DIFF_LINES);
    d.push(DiffLine::new(
        Op::Trailer,
        format!("[+{hidden} more lines]"),
    ));
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_marks_only_what_changed() {
        let d = unified("a\nb\nc\n", "a\nB\nc\n");
        let ops: Vec<_> = d.iter().map(|l| l.op).collect();
        assert_eq!(ops, vec![Op::Ctx, Op::Del, Op::Add, Op::Ctx]);
        assert_eq!(d[1].text, "b");
        assert_eq!(d[2].text, "B");
    }

    #[test]
    fn a_new_file_is_all_additions() {
        let d = unified("", "x\ny\n");
        assert!(d.iter().all(|l| l.op == Op::Add));
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn a_diff_under_the_full_limit_has_no_trailer() {
        let old: String = (0..500).map(|i| format!("{i}\n")).collect();
        let new: String = (0..500).map(|i| format!("x{i}\n")).collect();
        let d = unified(&old, &new);
        assert_eq!(d.len(), 1_000);
        assert!(d.iter().all(|l| l.op != Op::Trailer));
    }

    #[test]
    fn a_long_diff_is_kept_up_to_the_full_limit() {
        let old: String = (0..1_500).map(|i| format!("{i}\n")).collect();
        let new: String = (0..1_500).map(|i| format!("x{i}\n")).collect();
        let d = unified(&old, &new);
        assert_eq!(d.len(), FULL_DIFF_LINES + 1);
        assert!(d[..FULL_DIFF_LINES].iter().all(|l| l.op != Op::Trailer));
        let last = d.last().unwrap();
        assert_eq!(last.op, Op::Trailer);
        assert_eq!(last.text, "[+1000 more lines]");
    }

    #[test]
    fn far_context_is_trimmed_but_near_context_is_kept() {
        let old: String = (0..30).map(|i| format!("line{i}\n")).collect();
        let new = old.replace("line15", "CHANGED");
        let d = unified(&old, &new);
        let texts: Vec<&str> = d.iter().map(|l| l.text.as_str()).collect();
        assert!(texts.contains(&"line12"), "3 lines of context: {texts:?}");
        assert!(!texts.contains(&"line11"), "further context is cut");
        assert!(texts.contains(&"line18"));
        assert!(!texts.contains(&"line19"));
    }

    #[test]
    fn an_unchanged_file_yields_no_rows() {
        assert!(unified("a\nb\n", "a\nb\n").is_empty());
    }

    #[test]
    fn a_huge_file_falls_back_to_a_whole_file_replace() {
        let old: String = (0..LCS_MAX_LINES + 1).map(|i| format!("{i}\n")).collect();
        let d = unified(&old, "one line\n");
        assert!(!d.is_empty());
        assert_eq!(d.last().unwrap().op, Op::Trailer);
    }

    #[test]
    fn a_diff_row_shows_escapes_instead_of_sending_them() {
        let row = DiffLine::new(Op::Add, "ok\u{1b}]0;x\u{7}\trm -rf ~\u{202e}").to_row();
        assert_eq!(row.text, "ok\\x1b]0;x\\x07\trm -rf ~\\u{202e}");
    }

    #[test]
    fn the_wire_shape_is_op_and_text() {
        let j = serde_json::to_value(DiffLine::new(Op::Add, "x").to_row()).unwrap();
        assert_eq!(j["op"], "add");
        assert_eq!(j["text"], "x");
    }
}
