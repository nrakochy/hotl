use crate::matcher::{find, nearest_line, rebase_indent, Match};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

const MARK: char = '§';
const OTHER_MARK: char = '¶';

fn any_text() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            4 => prop::sample::select(vec![
                'a', 'b', 'x', '{', '}', '(', ')', ';', ' ', ' ', '\t', '\n', '\n', '\r', 'é', '漢',
            ]),
            1 => any::<char>(),
        ],
        0..80,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

fn plain_text() -> impl Strategy<Value = String> {
    "[ab{}();\t xé漢\n]{0,60}"
}

fn with_line_endings(text: &str, crlf: bool) -> String {
    if crlf {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

fn marked(before: &str, mark: char, after: &str) -> String {
    format!("{before}{mark}{after}")
}

fn apply(content: &str, old: &str, new: &str) -> Option<String> {
    match find(content, old) {
        Match::Unique {
            start,
            end,
            exact: true,
            crlf: false,
            reindent: None,
        } => Some(format!("{}{new}{}", &content[..start], &content[end..])),
        _ => None,
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/prop_matcher.txt"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn find_never_panics(content in any_text(), old in any_text(), new in any_text()) {
        match find(&content, &old) {
            Match::Unique { start, end, exact, reindent, .. } => {
                prop_assert!(start <= end && end <= content.len());
                prop_assert!(content.is_char_boundary(start) && content.is_char_boundary(end));
                if exact {
                    prop_assert_eq!(&content[start..end], old.as_str());
                }
                if let Some(r) = reindent {
                    let _ = rebase_indent(&new, &r);
                }
            }
            Match::Ambiguous { count, lines } => {
                prop_assert!(count > 1);
                prop_assert!(!lines.is_empty());
            }
            Match::None => {}
        }
        if let Some(line) = nearest_line(&content, &old) {
            prop_assert!(line < content.lines().count());
        }
    }

    #[test]
    fn an_exact_unique_match_is_found_at_its_span(
        prefix in plain_text(),
        suffix in plain_text(),
        before in plain_text(),
        after in plain_text(),
        crlf in any::<bool>(),
    ) {
        let prefix = with_line_endings(&prefix, crlf);
        let suffix = with_line_endings(&suffix, crlf);
        let old = with_line_endings(&marked(&before, MARK, &after), crlf);
        let content = format!("{prefix}{old}{suffix}");
        match find(&content, &old) {
            Match::Unique { start, end, exact, crlf, reindent } => {
                prop_assert_eq!(start, prefix.len());
                prop_assert_eq!(end, prefix.len() + old.len());
                prop_assert!(exact);
                prop_assert!(!crlf);
                prop_assert!(reindent.is_none());
            }
            Match::None => prop_assert!(false, "no match for {:?} in {:?}", old, content),
            Match::Ambiguous { count, .. } => prop_assert!(false, "{} matches for {:?} in {:?}", count, old, content),
        }
    }

    #[test]
    fn an_exact_edit_and_its_inverse_restore_the_file(
        prefix in plain_text(),
        suffix in plain_text(),
        old_parts in (plain_text(), plain_text()),
        new_parts in (plain_text(), plain_text()),
        crlf in any::<bool>(),
    ) {
        let prefix = with_line_endings(&prefix, crlf);
        let suffix = with_line_endings(&suffix, crlf);
        let old = with_line_endings(&marked(&old_parts.0, MARK, &old_parts.1), crlf);
        let new = with_line_endings(&marked(&new_parts.0, OTHER_MARK, &new_parts.1), crlf);
        let content = format!("{prefix}{old}{suffix}");
        let edited = apply(&content, &old, &new);
        prop_assert!(edited.is_some(), "the edit did not apply to {:?}", content);
        let edited = edited.unwrap();
        prop_assert_eq!(&edited, &format!("{prefix}{new}{suffix}"));
        let restored = apply(&edited, &new, &old);
        prop_assert!(restored.is_some(), "the inverse edit did not apply to {:?}", edited);
        let restored = restored.unwrap();
        prop_assert_eq!(restored.as_bytes(), content.as_bytes());
    }
}
