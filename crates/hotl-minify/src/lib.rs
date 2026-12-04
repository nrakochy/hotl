//! Token-stream minification with a byte-exact position map.
//!
//! Pure text in → text out. This crate does no IO *by design*: `hotl-tools`
//! owns the `fsguard` containment boundary and it is `pub(crate)` there, so a
//! minifier that could open files would have to widen a security boundary for
//! a convenience (D-B2). The caller opens the file through the guard and hands
//! the bytes over.
//!
//! The mechanism: parse with the language grammar, collect leaf tokens, re-join
//! them with the smallest separators that preserve meaning, and record one
//! `Segment` per emitted token so a range of the minified text can be mapped
//! back to the range of source bytes it came from.

#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

mod join;
mod lang;
mod tokens;

pub use lang::{language_for_path, Lang};
pub use tokens::{extract, literal_ranges, parses_clean, same_shape, Extraction, Token, TokenKind};

/// A minified view plus the map back to the source it came from.
#[derive(Debug)]
pub struct Minified {
    /// The minified view. Handed to the model verbatim.
    pub text: String,
    /// One entry per emitted token, sorted by `out_start`. The gaps between
    /// entries are synthetic — separators that exist nowhere in the source.
    segments: Vec<Segment>,
    hidden: Vec<(usize, usize)>,
}

/// A run of `len` bytes at `text[out_start..]` that is a **verbatim copy** of
/// `source[src_start..]`. Mapping inside a segment is exact arithmetic; that is
/// the whole basis of the edit projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub out_start: usize,
    pub len: usize,
    pub src_start: usize,
}

impl Minified {
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// Map a byte range of `text` back to a byte range of the source.
    ///
    /// Linear inside a segment — a segment's minified bytes *are* its source
    /// bytes, so the offset carries over. A boundary landing in a synthetic gap
    /// snaps inward to the nearest real token: start forward, end backward. A
    /// range covering nothing but synthetic text is rejected — there is no source
    /// to point at, and splicing over the separators we invented would corrupt
    /// the file.
    ///
    /// The projected range is a superset of the match in source space: source
    /// formatting *between* the matched tokens rides along, which is exactly
    /// what makes the splice replace a contiguous region.
    pub fn project_span(&self, start: usize, end: usize) -> Result<(usize, usize), ProjectError> {
        if start >= end {
            return Err(ProjectError::OnlySynthetic);
        }
        let overlaps = |s: &&Segment| s.out_start < end && s.out_start + s.len > start;
        let first = self.segments.iter().find(overlaps);
        let last = self.segments.iter().rev().find(overlaps);
        let (Some(first), Some(last)) = (first, last) else {
            return Err(ProjectError::OnlySynthetic);
        };
        let src_start = first.src_start + start.saturating_sub(first.out_start);
        let src_end = last.src_start + (end.min(last.out_start + last.len) - last.out_start);
        Ok((src_start, src_end))
    }

    pub fn invented_edges(&self, start: usize, end: usize) -> (usize, usize) {
        let len = end.saturating_sub(start);
        let overlaps = |s: &&Segment| s.out_start < end && s.out_start + s.len > start;
        let first = self.segments.iter().find(overlaps);
        let last = self.segments.iter().rev().find(overlaps);
        let (Some(first), Some(last)) = (first, last) else {
            return (len, len);
        };
        let lead = first.out_start.saturating_sub(start);
        let trail = end.saturating_sub(last.out_start + last.len);
        (lead, trail)
    }

    pub fn hidden_in(&self, src_start: usize, src_end: usize) -> Option<(usize, usize)> {
        self.hidden
            .iter()
            .copied()
            .find(|&(a, b)| a < src_end && b > src_start)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProjectError {
    /// The range covered only separators the minifier invented, nothing real.
    OnlySynthetic,
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the range covers only synthesized formatting")
    }
}

/// Re-serialize `source` as a token stream, then prove the result.
///
/// INVARIANT: `minify(minify(x).text) == minify(x).text`. An `old_string` the
/// model quoted from one minified read must still match after the file is edited
/// and re-minified, so the second pass has to be a fixed point. Enforced by
/// `minification_is_idempotent`.
///
/// INVARIANT: the output's named-node structure equals the source's. Enforced by
/// `minified_output_has_the_same_named_node_structure_as_the_source`.
pub fn minify(lang: Lang, source: &str, keep_comments: bool) -> Result<Minified, MinifyError> {
    let ex = tokens::extract(lang, source)?;
    let m = join::join(lang, source, &ex, keep_comments);
    tokens::verify(lang, source, &m.text)?;
    Ok(m)
}

#[derive(Debug, PartialEq, Eq)]
pub enum MinifyError {
    /// The input didn't parse clean. Don't touch it — a minified view of code
    /// we can't parse is a guess.
    SourceHasErrors,
    /// Our own output failed re-parse or changed shape. A bug guard, not a
    /// statement about the input.
    ProducedInvalid { near: String },
    /// The leaf walk didn't account for every non-whitespace source byte, so
    /// minifying would delete code. Fires when a grammar gives a node children
    /// that stop short of the node itself.
    UncoveredSource { near: String },
}

impl std::fmt::Display for MinifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceHasErrors => write!(f, "the file does not parse cleanly"),
            Self::ProducedInvalid { near } => {
                write!(
                    f,
                    "the minifier produced output it could not verify near `{near}`"
                )
            }
            Self::UncoveredSource { near } => {
                write!(
                    f,
                    "the grammar left source bytes unaccounted for near `{near}`"
                )
            }
        }
    }
}

/// Property tests over committed fixtures.
///
/// A new convention for this workspace, and deliberately *properties* rather
/// than golden outputs (D-B9): byte-equality of segments, idempotency,
/// re-parse and AST-shape equivalence all survive separator changes that a
/// snapshot would churn on. `include_str!`, so the fixtures are data — nothing
/// here is compiled as Rust except `sample.rs`, which is not part of the crate.
#[cfg(test)]
mod fixture_tests {
    use super::*;

    fn fixtures() -> Vec<(Lang, &'static str)> {
        vec![
            (Lang::Rust, include_str!("../fixtures/sample.rs")),
            (Lang::Go, include_str!("../fixtures/sample.go")),
            (Lang::Python, include_str!("../fixtures/sample.py")),
            (Lang::JavaScript, include_str!("../fixtures/sample.js")),
            (Lang::TypeScript, include_str!("../fixtures/sample.ts")),
            (Lang::Tsx, include_str!("../fixtures/sample.tsx")),
        ]
    }

    /// The multi-line literals each fixture carries. They are single leaf
    /// tokens whose *content* contains newlines, so minified output legitimately
    /// contains `\n` inside them — which is why the one-line assertions elsewhere
    /// use literal-free sources.
    fn multiline_literals(lang: Lang) -> &'static [&'static str] {
        match lang {
            Lang::Rust => &["r#\"line one\nline two; still inside // the raw string\n\"#"],
            Lang::Go => &["`line one\nline two; still inside // the raw string\n`"],
            Lang::Python => {
                &["\"\"\"line one\nline two; still inside # the triple-quoted string\n\"\"\""]
            }
            Lang::JavaScript | Lang::TypeScript | Lang::Tsx => {
                &["`line one\nline two; still inside // the template literal\n`"]
            }
        }
    }

    #[test]
    fn every_fixture_parses_clean_before_we_touch_it() {
        for (lang, src) in fixtures() {
            assert!(
                parses_clean(lang, src),
                "{lang:?} fixture must be valid source or the test proves nothing"
            );
        }
    }

    #[test]
    fn minified_output_reparses_clean_for_every_fixture() {
        for (lang, src) in fixtures() {
            for keep in [true, false] {
                let m = minify(lang, src, keep).unwrap_or_else(|e| {
                    panic!("{lang:?} keep={keep}: {e}");
                });
                assert!(parses_clean(lang, &m.text), "{lang:?} keep={keep}");
            }
        }
    }

    #[test]
    fn minification_is_idempotent() {
        for (lang, src) in fixtures() {
            for keep in [true, false] {
                let once = minify(lang, src, keep).unwrap().text;
                let twice = minify(lang, &once, keep).unwrap().text;
                assert_eq!(
                    once, twice,
                    "{lang:?} keep={keep}: second pass must be a fixed point"
                );
            }
        }
    }

    #[test]
    fn minified_output_has_the_same_named_node_structure_as_the_source() {
        // `minify` refuses on mismatch, so a successful call *is* the assertion
        // — stated explicitly here because the guard is the load-bearing one.
        for (lang, src) in fixtures() {
            for keep in [true, false] {
                assert!(
                    minify(lang, src, keep).is_ok(),
                    "{lang:?} keep={keep}: structure drifted"
                );
            }
        }
    }

    #[test]
    fn every_segment_of_every_fixture_is_a_verbatim_copy_of_its_source_bytes() {
        for (lang, src) in fixtures() {
            let m = minify(lang, src, true).unwrap();
            let mut prev_end = 0usize;
            for s in m.segments() {
                assert_eq!(
                    &m.text[s.out_start..s.out_start + s.len],
                    &src[s.src_start..s.src_start + s.len],
                    "{lang:?}: segment is not a byte copy"
                );
                assert!(s.out_start >= prev_end, "{lang:?}: segments overlap");
                prev_end = s.out_start + s.len;
            }
        }
    }

    #[test]
    fn string_literal_bytes_are_never_altered_by_minification() {
        for (lang, src) in fixtures() {
            for keep in [true, false] {
                let m = minify(lang, src, keep).unwrap();
                for lit in multiline_literals(lang) {
                    assert!(
                        src.contains(lit),
                        "{lang:?}: fixture no longer contains {lit:?} — update the test's table"
                    );
                    assert!(
                        m.text.contains(lit),
                        "{lang:?} keep={keep}: literal altered or dropped"
                    );
                }
                // The comment marker inside a string is not a comment, so it
                // survives even in strip mode.
                assert!(m.text.contains("a;b"), "{lang:?} keep={keep}");
            }
        }
    }

    fn escape_inputs() -> Vec<(Lang, &'static str, &'static [&'static str])> {
        vec![
            (
                Lang::Rust,
                "fn f() -> &'static str {\n    \"a\\nb\\tc: \\x41Z {}\\u{1F600}end\"\n}\n",
                &["\"a\\nb\\tc: \\x41Z {}\\u{1F600}end\""],
            ),
            (
                Lang::JavaScript,
                "const s = \"a\\nb\\tc\";\nconst t = `x${a}\\ny ${b}z`;\nconst r = /a b/g;\n",
                &["\"a\\nb\\tc\"", "`x${a}\\ny ${b}z`", "/a b/g"],
            ),
            (
                Lang::Python,
                "def f(x, y):\n    a = f\"{x:.2f} and {y:>10} {x!r}\"\n    b = \"tab\\there\\nnext\"\n    return a + b\n",
                &["f\"{x:.2f} and {y:>10} {x!r}\"", "\"tab\\there\\nnext\""],
            ),
            (
                Lang::Go,
                "package m\n\nfunc F() string {\n\treturn \"a\\nb\" + \"c\\td\"\n}\n",
                &["\"a\\nb\"", "\"c\\td\""],
            ),
            (
                Lang::TypeScript,
                "const s: string = \"a\\nb\";\ntype T = `pre${string}`;\n",
                &["\"a\\nb\"", "`pre${string}`"],
            ),
            (
                Lang::Go,
                "package m\n\nfunc F() (rune, string) {\n\treturn ' ', `a  b\n  c`\n}\n",
                &["' '", "`a  b\n  c`"],
            ),
            (
                Lang::Tsx,
                "type T = `pre ${string} post`;\nconst e = <div>{`a ${b}`}</div>;\n",
                &["`pre ${string} post`", "`a ${b}`"],
            ),
            (
                Lang::JavaScript,
                "const r = s.replace(/=x+ y/g, \"\");\n",
                &["/=x+ y/g"],
            ),
            (
                Lang::Rust,
                "fn msg() -> &'static str {\n    \"VERDICT: maybe\\nREASON: unsure\"\n}\n",
                &["\"VERDICT: maybe\\nREASON: unsure\""],
            ),
        ]
    }

    #[test]
    fn escapes_inside_a_string_get_no_added_space() {
        for (lang, src, literals) in escape_inputs() {
            for keep in [true, false] {
                let m = minify(lang, src, keep).unwrap_or_else(|e| panic!("{lang:?}: {e}"));
                for lit in literals {
                    assert!(src.contains(lit), "{lang:?}: input lacks {lit:?}");
                    assert!(
                        m.text.contains(lit),
                        "{lang:?} keep={keep}: {lit:?} altered in {:?}",
                        m.text
                    );
                }
                for (s, e) in literal_ranges(lang, src) {
                    assert!(
                        m.text.contains(&src[s..e]),
                        "{lang:?} keep={keep}: {:?} altered in {:?}",
                        &src[s..e],
                        m.text
                    );
                }
            }
        }
    }

    fn assert_literals_are_whole_segments(lang: Lang, src: &str, keep: bool, m: &Minified) {
        for (s, e) in literal_ranges(lang, src) {
            let touching: Vec<&Segment> = m
                .segments()
                .iter()
                .filter(|seg| seg.src_start < e && seg.src_start + seg.len > s)
                .collect();
            assert_eq!(
                touching.len(),
                1,
                "{lang:?} keep={keep}: {:?} is split into {} segments",
                &src[s..e],
                touching.len()
            );
            let seg = touching[0];
            assert_eq!(
                (seg.src_start, seg.len),
                (s, e - s),
                "{lang:?} keep={keep}: segment does not match {:?}",
                &src[s..e]
            );
            assert_eq!(&m.text[seg.out_start..seg.out_start + seg.len], &src[s..e]);
        }
    }

    #[test]
    fn every_string_like_node_is_byte_identical_in_the_view() {
        let mut inputs: Vec<(Lang, &str)> = fixtures();
        inputs.extend(escape_inputs().into_iter().map(|(l, s, _)| (l, s)));
        for (lang, src) in inputs {
            assert!(
                !literal_ranges(lang, src).is_empty(),
                "{lang:?}: input has no literal, the test proves nothing"
            );
            for keep in [true, false] {
                let m = minify(lang, src, keep).unwrap_or_else(|e| panic!("{lang:?}: {e}"));
                assert_literals_are_whole_segments(lang, src, keep, &m);
            }
        }
    }

    #[test]
    fn minification_actually_saves_bytes_on_every_fixture() {
        for (lang, src) in fixtures() {
            let kept = minify(lang, src, true).unwrap().text.len();
            let stripped = minify(lang, src, false).unwrap().text.len();
            assert!(stripped < kept, "{lang:?}: stripping comments must shrink");
            assert!(
                kept < src.len(),
                "{lang:?}: comment-preserving mode still saves bytes"
            );
        }
    }

    #[test]
    fn a_span_inside_one_token_projects_linearly() {
        let src = "fn add(a: u32) -> u32 { a }\n";
        let m = minify(Lang::Rust, src, true).unwrap();
        let pos = m.text.find("add").unwrap();
        let (s, e) = m.project_span(pos, pos + 3).unwrap();
        assert_eq!(&src[s..e], "add");
    }

    #[test]
    fn a_span_crossing_synthetic_separators_snaps_to_real_token_boundaries() {
        let src = "let a = 1;\nlet b = 2;\n";
        let m = minify(Lang::Rust, src, true).unwrap();
        // Match spanning from inside `1;` across the (removed) newline into `let`.
        let start = m.text.find("1;let").unwrap();
        let (s, e) = m.project_span(start, start + "1;let".len()).unwrap();
        assert_eq!(
            &src[s..e],
            "1;\nlet",
            "the newline between tokens rides along in source space"
        );
    }

    #[test]
    fn a_match_that_is_only_synthetic_separator_text_is_rejected() {
        let src = "def f(a):\n    return a\n";
        let m = minify(Lang::Python, src, true).unwrap();
        let nl = m.text.find('\n').unwrap();
        assert_eq!(
            m.project_span(nl, nl + 1).unwrap_err(),
            ProjectError::OnlySynthetic
        );
    }

    #[test]
    fn an_empty_range_is_rejected_rather_than_projected_to_an_insertion_point() {
        // `edit` refuses an empty `old_string` upstream, but a zero-width range
        // has no tokens to snap to and must not silently become one.
        let m = minify(Lang::Rust, "fn f() {}\n", true).unwrap();
        assert_eq!(
            m.project_span(3, 3).unwrap_err(),
            ProjectError::OnlySynthetic
        );
    }

    #[test]
    fn a_span_landing_in_a_jsx_gap_projects_because_that_gap_is_real_source() {
        // JSX gaps are copied, not invented, so they are recorded as segments —
        // a match inside one has source bytes to point at.
        let src = "const el = <p>hello <b>world</b></p>\n";
        let m = minify(Lang::Tsx, src, true).unwrap();
        let at = m.text.find("hello ").unwrap();
        let (s, e) = m.project_span(at, at + "hello ".len()).unwrap();
        assert_eq!(&src[s..e], "hello ");
    }

    #[test]
    fn projecting_any_token_of_any_fixture_recovers_that_token_verbatim() {
        for (lang, src) in fixtures() {
            let m = minify(lang, src, true).unwrap();
            for seg in m.segments() {
                let (s, e) = m
                    .project_span(seg.out_start, seg.out_start + seg.len)
                    .unwrap_or_else(|err| panic!("{lang:?}: {err}"));
                assert_eq!(
                    &src[s..e],
                    &m.text[seg.out_start..seg.out_start + seg.len],
                    "{lang:?}: projection is not the identity on a whole segment"
                );
            }
        }
    }

    #[test]
    fn leading_and_trailing_invented_text_is_counted() {
        let src = "fn f() -> u32 { let a = 1; a }\n";
        let m = minify(Lang::Rust, src, true).unwrap();
        let at = m.text.find(" a=1").unwrap();
        assert_eq!(m.invented_edges(at, at + " a=1".len()), (1, 0));
        assert_eq!(m.invented_edges(at + 1, at + " a=1".len()), (0, 0));
        assert_eq!(m.invented_edges(at - 3, at + 1), (0, 1));

        let py = "def f(a):\n    if a:\n        x = 1\n    y = 2\n    return y\n";
        let m = minify(Lang::Python, py, true).unwrap();
        let at = m.text.find("\n y=2\n").unwrap();
        assert_eq!(m.invented_edges(at, at + "\n y=2\n".len()), (2, 1));
        assert_eq!(m.invented_edges(at, at + 1), (1, 1));
    }

    #[test]
    fn a_range_over_a_dropped_comment_is_reported() {
        let src = "fn f() -> u32 {\n    let a = 1;\n    // SAFETY: a is nonzero, checked by caller\n    let b = 2;\n    a + b\n}\n";
        let comment = "// SAFETY: a is nonzero, checked by caller";
        let at = src.find(comment).unwrap();
        let stripped = minify(Lang::Rust, src, false).unwrap();
        let from = src.find("let a").unwrap();
        let to = src.find("let b = 2;").unwrap() + "let b = 2;".len();
        assert_eq!(stripped.hidden_in(from, to), Some((at, at + comment.len())));
        assert_eq!(stripped.hidden_in(src.find("let b").unwrap(), to), None);
        assert_eq!(
            stripped.hidden_in(from, src.find("let a = 1;").unwrap() + 10),
            None
        );
        let kept = minify(Lang::Rust, src, true).unwrap();
        assert_eq!(kept.hidden_in(from, to), None);
    }

    #[test]
    fn a_source_that_does_not_parse_is_refused_for_every_language() {
        for (lang, _) in fixtures() {
            assert_eq!(
                minify(lang, "!!!(((", true).unwrap_err(),
                MinifyError::SourceHasErrors,
                "{lang:?}"
            );
        }
    }
}
