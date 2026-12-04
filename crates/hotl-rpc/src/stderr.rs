use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::io::AsyncRead;

use crate::line::{Line, LineReader};

const TAIL_LINES: usize = 32;
const TAIL_BYTES: usize = 8 * 1024;
const STDERR_LINE_MAX: usize = 16 * 1024;

#[derive(Default)]
struct Ring {
    lines: VecDeque<String>,
    bytes: usize,
}

#[derive(Clone, Default)]
pub struct StderrTail {
    ring: Arc<Mutex<Ring>>,
}

impl StderrTail {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, line: &str) {
        let mut ring = self.ring.lock().unwrap_or_else(PoisonError::into_inner);
        ring.bytes += line.len();
        ring.lines.push_back(line.to_owned());
        while ring.lines.len() > TAIL_LINES || ring.bytes > TAIL_BYTES {
            match ring.lines.pop_front() {
                Some(dropped) => ring.bytes -= dropped.len(),
                None => break,
            }
        }
    }

    pub fn text(&self) -> String {
        let ring = self.ring.lock().unwrap_or_else(PoisonError::into_inner);
        ring.lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.ring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lines
            .is_empty()
    }
}

pub async fn drain_stderr(read: impl AsyncRead + Unpin, tail: StderrTail) {
    let mut reader = LineReader::new(read, STDERR_LINE_MAX);
    loop {
        match reader.next().await {
            Ok(Line::Message(bytes)) => {
                let line = hotl_types::sanitize::safe_summary(&String::from_utf8_lossy(&bytes));
                if !line.is_empty() {
                    tail.push(&line);
                }
            }
            Ok(Line::TooLong { bytes }) => tail.push(&format!("[line of {bytes} bytes dropped]")),
            Ok(Line::Eof) | Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const LIMIT: Duration = Duration::from_secs(10);

    async fn drained(input: &[u8]) -> StderrTail {
        let tail = StderrTail::new();
        tokio::time::timeout(LIMIT, drain_stderr(input, tail.clone()))
            .await
            .expect("drain reaches the end");
        tail
    }

    #[tokio::test]
    async fn the_stderr_drain_survives_invalid_bytes_and_reads_to_the_end() {
        let tail = drained(b"bad \xff\xfe bytes\n\x1b[31mred\x1b[0m\n\n   \nlast line").await;
        assert_eq!(
            tail.text(),
            "bad \u{fffd}\u{fffd} bytes\n\\x1b[31mred\\x1b[0m\nlast line"
        );
    }

    #[tokio::test]
    async fn the_stderr_drain_bounds_a_line_with_no_newline() {
        let mut input = b"before\n".to_vec();
        input.extend(std::iter::repeat_n(b'x', 100_000));
        let tail = drained(&input).await;
        assert_eq!(tail.text(), "before\n[line of 100000 bytes dropped]");
    }

    #[test]
    fn the_tail_keeps_the_last_lines_within_both_limits() {
        let tail = StderrTail::new();
        assert!(tail.is_empty());
        for n in 0..40 {
            tail.push(&format!("line {n}"));
        }
        let text = tail.text();
        assert_eq!(text.lines().count(), TAIL_LINES);
        assert!(text.starts_with("line 8\n"));
        assert!(text.ends_with("line 39"));

        let tail = StderrTail::new();
        let wide = "w".repeat(1000);
        for n in 0..20 {
            tail.push(&format!("{n:02}{wide}"));
        }
        let text = tail.text();
        let kept: Vec<&str> = text.lines().collect();
        assert!(kept.iter().map(|l| l.len()).sum::<usize>() <= TAIL_BYTES);
        assert_eq!(kept.len(), 8);
        assert!(kept[0].starts_with("12"));
        assert!(kept[7].starts_with("19"));
        assert!(!tail.is_empty());
    }
}
