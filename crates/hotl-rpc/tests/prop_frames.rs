#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::{pin, Pin};
use std::task::{Context, Poll, Waker};

use hotl_rpc::{Line, LineReader};
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::FileFailurePersistence;
use tokio::io::{AsyncRead, ReadBuf};

struct Chunks {
    pieces: VecDeque<Vec<u8>>,
    stall: bool,
    stalled: bool,
    fail_at_end: bool,
}

impl AsyncRead for Chunks {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.stall && !this.stalled {
            this.stalled = true;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        this.stalled = false;
        let Some(piece) = this.pieces.front_mut() else {
            if this.fail_at_end {
                return Poll::Ready(Err(io::Error::other("connection cut")));
            }
            return Poll::Ready(Ok(()));
        };
        let n = piece.len().min(buf.remaining());
        buf.put_slice(&piece[..n]);
        piece.drain(..n);
        if piece.is_empty() {
            this.pieces.pop_front();
        }
        Poll::Ready(Ok(()))
    }
}

#[derive(Debug, Clone, Copy)]
struct Feed {
    stall: bool,
    fail_at_end: bool,
    max: usize,
}

fn pieces(bytes: &[u8], cuts: &[Index]) -> Vec<Vec<u8>> {
    let mut at: Vec<usize> = cuts.iter().map(|c| c.index(bytes.len() + 1)).collect();
    at.push(0);
    at.push(bytes.len());
    at.sort_unstable();
    at.dedup();
    at.windows(2).map(|w| bytes[w[0]..w[1]].to_vec()).collect()
}

fn frames_of(pieces: Vec<Vec<u8>>, feed: Feed) -> Vec<Line> {
    let total: usize = pieces.iter().map(Vec::len).sum();
    let limit = 4 * (total + pieces.len()) + 16;
    let mut reader = LineReader::new(
        Chunks {
            pieces: pieces.into(),
            stall: feed.stall,
            stalled: false,
            fail_at_end: feed.fail_at_end,
        },
        feed.max,
    );
    let mut cx = Context::from_waker(Waker::noop());
    let mut out = Vec::new();
    let mut polls = 0;
    loop {
        let line = loop {
            polls += 1;
            assert!(polls <= limit, "the reader stopped making progress");
            let mut next = pin!(reader.next());
            if let Poll::Ready(line) = next.as_mut().poll(&mut cx) {
                break line;
            }
        };
        match line {
            Ok(Line::Eof) | Err(_) => return out,
            Ok(line) => out.push(line),
        }
    }
}

fn one_line(part: &[u8], max: usize) -> Option<Line> {
    if part.len() > max {
        return Some(Line::TooLong {
            bytes: part.len() as u64,
        });
    }
    let text = part.strip_suffix(b"\r").unwrap_or(part);
    (!text.is_empty()).then(|| Line::Message(text.to_vec()))
}

fn expected(bytes: &[u8], feed: Feed) -> Vec<Line> {
    let mut parts: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    let tail = parts.pop().unwrap_or_default();
    let mut out: Vec<Line> = parts
        .iter()
        .filter_map(|part| one_line(part, feed.max))
        .collect();
    if !feed.fail_at_end {
        out.extend(one_line(tail, feed.max));
    }
    out
}

fn frame() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[a-z{}\":, 0-9é漢🦀\r]{0,40}",
        2 => Just(r#"{"jsonrpc":"2.0","method":"session/update","params":{"text":"hi"}}"#.to_string()),
        1 => Just(String::new()),
        1 => (prop::sample::select(vec!['x', 'é', '🦀']), 4096usize..12_000)
            .prop_map(|(c, n)| c.to_string().repeat(n / c.len_utf8())),
    ]
}

fn stream() -> impl Strategy<Value = Vec<u8>> {
    (prop::collection::vec(frame(), 0..24), any::<bool>()).prop_map(|(frames, open_end)| {
        let mut out = frames.join("\n");
        if !open_end && !frames.is_empty() {
            out.push('\n');
        }
        out.into_bytes()
    })
}

fn any_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        prop::collection::vec(any::<u8>(), 0..4096),
        prop::collection::vec(
            prop::sample::select(b"{}\":\n\r\xff\xfe\xc3\xa9\xf0\x9f\xa6\x80".to_vec()),
            0..4096,
        ),
        (prop::collection::vec(any::<u8>(), 1..64), 8192usize..24_000).prop_map(|(seed, n)| {
            seed.iter()
                .copied()
                .filter(|&b| b != b'\n')
                .cycle()
                .take(n)
                .collect()
        }),
    ]
}

fn cuts() -> impl Strategy<Value = Vec<Index>> {
    prop::collection::vec(any::<Index>(), 0..24)
}

fn feed() -> impl Strategy<Value = Feed> {
    (
        any::<bool>(),
        any::<bool>(),
        prop_oneof![
            1usize..64,
            4096usize..16_384,
            Just(hotl_rpc::SERVER_LINE_MAX)
        ],
    )
        .prop_map(|(stall, fail_at_end, max)| Feed {
            stall,
            fail_at_end,
            max,
        })
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/prop_frames.txt"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn frames_do_not_depend_on_chunking(bytes in stream(), cuts in cuts(), feed in feed()) {
        let whole = frames_of(vec![bytes.clone()], Feed { stall: false, ..feed });
        let split = frames_of(pieces(&bytes, &cuts), feed);
        prop_assert_eq!(&split, &whole);
        prop_assert_eq!(whole, expected(&bytes, feed));
    }

    #[test]
    fn reader_never_panics_on_any_bytes(bytes in any_bytes(), cuts in cuts(), feed in feed()) {
        let frames = frames_of(pieces(&bytes, &cuts), feed);
        prop_assert_eq!(frames, expected(&bytes, feed));
    }
}
