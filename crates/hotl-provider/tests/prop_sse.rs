#![allow(clippy::unwrap_used)]

use hotl_provider::repair::{parse_args, ParsedArgs};
use hotl_provider::SseParser;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::FileFailurePersistence;
use serde_json::{Map, Number, Value};

#[derive(Debug, Clone)]
enum Line {
    Data { value: String, space: bool },
    Comment(String),
    Field { name: &'static str, value: String },
    Blank,
}

impl Line {
    fn text(&self) -> String {
        match self {
            Line::Data { value, space } => {
                format!("data:{}{value}", if *space { " " } else { "" })
            }
            Line::Comment(text) => format!(":{text}"),
            Line::Field { name, value } => format!("{name}: {value}"),
            Line::Blank => String::new(),
        }
    }
}

fn field_text() -> impl Strategy<Value = String> {
    prop_oneof![
        "[^\r\n]{0,40}",
        Just("[DONE]".to_string()),
        Just("{\"type\":\"ping\"}".to_string()),
        "[a-z{}\":, 0-9é漢🦀]{0,20}",
    ]
}

fn line() -> impl Strategy<Value = Line> {
    prop_oneof![
        4 => (field_text(), any::<bool>()).prop_map(|(value, space)| Line::Data { value, space }),
        1 => field_text().prop_map(Line::Comment),
        1 => (
            prop::sample::select(vec!["event", "id", "retry", "other"]),
            field_text(),
        )
            .prop_map(|(name, value)| Line::Field { name, value }),
        3 => Just(Line::Blank),
    ]
}

fn stream() -> impl Strategy<Value = Vec<u8>> {
    (
        prop::collection::vec((line(), any::<bool>()), 0..40),
        any::<bool>(),
    )
        .prop_map(|(lines, open_end)| {
            let mut out = String::new();
            let count = lines.len();
            for (at, (line, crlf)) in lines.into_iter().enumerate() {
                out.push_str(&line.text());
                if open_end && at + 1 == count {
                    break;
                }
                out.push_str(if crlf { "\r\n" } else { "\n" });
            }
            out.into_bytes()
        })
}

fn cuts() -> impl Strategy<Value = Vec<Index>> {
    prop::collection::vec(any::<Index>(), 0..24)
}

fn pieces<'a>(bytes: &'a [u8], cuts: &[Index]) -> Vec<&'a [u8]> {
    let mut at: Vec<usize> = cuts.iter().map(|c| c.index(bytes.len() + 1)).collect();
    at.push(0);
    at.push(bytes.len());
    at.sort_unstable();
    at.dedup();
    at.windows(2).map(|w| &bytes[w[0]..w[1]]).collect()
}

fn events_of(pieces: &[&[u8]]) -> Result<Vec<String>, String> {
    let mut parser = SseParser::default();
    let mut out = Vec::new();
    for piece in pieces {
        out.extend(parser.feed(piece).map_err(|e| e.to_string())?);
    }
    out.extend(parser.finish().map_err(|e| e.to_string())?);
    Ok(out)
}

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| Value::Number(n.into())),
        any::<u64>().prop_map(|n| Value::Number(n.into())),
        any::<f64>()
            .prop_filter_map("finite", Number::from_f64)
            .prop_map(Value::Number),
        "\\PC{0,12}".prop_map(Value::String),
        "[\"\\\\,{}\\[\\] ]{0,8}".prop_map(Value::String),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::vec(("\\PC{0,8}", inner), 0..6)
                .prop_map(|pairs| Value::Object(pairs.into_iter().collect::<Map<_, _>>())),
        ]
    })
}

fn damaged_json() -> impl Strategy<Value = String> {
    (
        json_value(),
        any::<bool>(),
        any::<Index>(),
        any::<Index>(),
        0u8..4,
    )
        .prop_map(|(value, pretty, cut, spot, damage)| {
            let text = if pretty {
                serde_json::to_string_pretty(&value).unwrap()
            } else {
                serde_json::to_string(&value).unwrap()
            };
            let bounds: Vec<usize> = (0..=text.len())
                .filter(|&i| text.is_char_boundary(i))
                .collect();
            let at = bounds[cut.index(bounds.len())];
            let other = bounds[spot.index(bounds.len())];
            match damage {
                0 => text[..at].to_string(),
                1 => format!("{}{}", &text[..at], ","),
                2 => format!("{},{}", &text[..at], &text[at..]),
                _ => format!("{}{}", &text[..at.min(other)], &text[at.max(other)..]),
            }
        })
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/prop_sse.txt"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn sse_events_do_not_depend_on_chunking(bytes in stream(), cuts in cuts()) {
        let whole = events_of(&[&bytes[..]]);
        let split = events_of(&pieces(&bytes, &cuts));
        prop_assert_eq!(split, whole);
    }

    #[test]
    fn sse_never_panics_on_any_bytes(
        bytes in prop_oneof![
            prop::collection::vec(any::<u8>(), 0..2048),
            prop::collection::vec(
                prop::sample::select(b"data: \r\n:{}\xff\xc3\xa9[DONE]".to_vec()),
                0..2048,
            ),
        ],
        cuts in cuts(),
    ) {
        let mut parser = SseParser::default();
        for piece in pieces(&bytes, &cuts) {
            if parser.feed(piece).is_err() {
                break;
            }
        }
        let _ = parser.finish();
    }

    #[test]
    fn repair_returns_valid_json_or_nothing(
        raw in prop_oneof![
            "\\PC{0,64}",
            "[\"\\\\,:{}\\[\\] a1]{0,32}",
            damaged_json(),
        ],
    ) {
        if let Some(parsed) = parse_args(&raw) {
            let text = serde_json::to_string(&parsed.value).unwrap();
            prop_assert!(serde_json::from_str::<Value>(&text).is_ok(), "{}", text);
        }
    }

    #[test]
    fn repair_leaves_valid_json_unchanged(value in json_value(), pretty in any::<bool>()) {
        let text = if pretty {
            serde_json::to_string_pretty(&value).unwrap()
        } else {
            serde_json::to_string(&value).unwrap()
        };
        let strict: Value = serde_json::from_str(&text).unwrap();
        prop_assert_eq!(
            parse_args(&text),
            Some(ParsedArgs {
                value: strict,
                cut_off: false,
            })
        );
    }
}
