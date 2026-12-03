use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

pub const CLIENT_LINE_MAX: usize = 8 * 1024 * 1024;
pub const SERVER_LINE_MAX: usize = 64 * 1024 * 1024;

const READ_BUFFER: usize = 8 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    Message(Vec<u8>),
    TooLong { bytes: u64 },
    Eof,
}

pub struct LineReader<R> {
    inner: BufReader<R>,
    partial: Vec<u8>,
    dropping: Option<u64>,
    max: usize,
    early: bool,
    reported: bool,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(inner: R, max: usize) -> Self {
        LineReader {
            inner: BufReader::with_capacity(READ_BUFFER, inner),
            partial: Vec::new(),
            dropping: None,
            max,
            early: false,
            reported: false,
        }
    }

    pub fn early(inner: R, max: usize) -> Self {
        LineReader {
            early: true,
            ..Self::new(inner, max)
        }
    }

    pub fn set_max(&mut self, max: usize) {
        self.max = max;
    }

    pub async fn next(&mut self) -> std::io::Result<Line> {
        loop {
            let buf = self.inner.fill_buf().await?;
            if buf.is_empty() {
                if let Some(bytes) = self.dropping.take() {
                    if !std::mem::take(&mut self.reported) {
                        return Ok(Line::TooLong { bytes });
                    }
                }
                let line = std::mem::take(&mut self.partial);
                return Ok(match finish(line) {
                    Some(line) => Line::Message(line),
                    None => Line::Eof,
                });
            }
            let newline = buf.iter().position(|&b| b == b'\n');
            let take = newline.unwrap_or(buf.len());
            if let Some(dropped) = self.dropping.as_mut() {
                *dropped += take as u64;
                let consumed = newline.map_or(take, |pos| pos + 1);
                self.inner.consume(consumed);
                if newline.is_some() {
                    let bytes = self.dropping.take().unwrap_or_default();
                    if !std::mem::take(&mut self.reported) {
                        return Ok(Line::TooLong { bytes });
                    }
                }
                continue;
            }
            if self.partial.len() + take > self.max {
                let bytes = (self.partial.len() + take) as u64;
                self.partial = Vec::new();
                let consumed = newline.map_or(take, |pos| pos + 1);
                self.inner.consume(consumed);
                if newline.is_some() {
                    return Ok(Line::TooLong { bytes });
                }
                self.dropping = Some(bytes);
                if self.early {
                    self.reported = true;
                    return Ok(Line::TooLong { bytes });
                }
                continue;
            }
            let need = self.partial.len() + take;
            if need > self.partial.capacity() {
                let target = (self.partial.capacity() * 2).max(need).min(self.max);
                self.partial.reserve_exact(target - self.partial.len());
            }
            self.partial.extend_from_slice(&buf[..take]);
            match newline {
                Some(pos) => {
                    self.inner.consume(pos + 1);
                    let line = std::mem::take(&mut self.partial);
                    if let Some(line) = finish(line) {
                        return Ok(Line::Message(line));
                    }
                }
                None => self.inner.consume(take),
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.partial.capacity() + self.inner.buffer().len()
    }
}

fn finish(mut line: Vec<u8>) -> Option<Vec<u8>> {
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    const LIMIT: Duration = Duration::from_secs(10);

    async fn all(input: &[u8], max: usize) -> Vec<Line> {
        let mut reader = LineReader::new(input, max);
        let mut out = Vec::new();
        loop {
            let line = tokio::time::timeout(LIMIT, reader.next())
                .await
                .expect("read finishes")
                .expect("no read error");
            if line == Line::Eof {
                return out;
            }
            out.push(line);
        }
    }

    #[tokio::test]
    async fn a_line_with_invalid_utf8_is_returned_as_bytes() {
        let lines = all(b"\xff\xfe ok\n", 64).await;
        assert_eq!(lines, vec![Line::Message(b"\xff\xfe ok".to_vec())]);
    }

    #[tokio::test]
    async fn an_over_long_line_is_skipped_and_the_next_line_still_arrives() {
        let mut input = vec![b'x'; 40_000];
        input.extend_from_slice(b"\nnext\n");
        let lines = all(&input, 16 * 1024).await;
        assert_eq!(
            lines,
            vec![
                Line::TooLong { bytes: 40_000 },
                Line::Message(b"next".to_vec())
            ]
        );
    }

    #[tokio::test]
    async fn a_line_of_exactly_the_limit_is_kept() {
        let mut input = vec![b'y'; 100];
        input.push(b'\n');
        let lines = all(&input, 100).await;
        assert_eq!(lines, vec![Line::Message(vec![b'y'; 100])]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_endless_line_never_holds_more_than_the_limit() {
        let max = 16 * 1024;
        let total = 4 * max;
        let (mut write, read) = tokio::io::duplex(4 * 1024);
        let writer = tokio::spawn(async move {
            let chunk = vec![b'z'; 1000];
            let mut sent = 0;
            while sent < total {
                let n = chunk.len().min(total - sent);
                write.write_all(&chunk[..n]).await.expect("write");
                sent += n;
            }
        });
        let mut reader = LineReader::new(read, max);
        let deadline = tokio::time::Instant::now() + LIMIT;
        let line = loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "reader never finished"
            );
            tokio::select! {
                biased;
                line = reader.next() => break line.expect("no read error"),
                _ = tokio::task::yield_now() => {}
            }
            assert!(
                reader.held() <= max + READ_BUFFER,
                "held {} bytes",
                reader.held()
            );
        };
        writer.await.expect("writer");
        assert_eq!(
            line,
            Line::TooLong {
                bytes: total as u64
            }
        );
        assert!(reader.held() <= max + READ_BUFFER);
    }

    #[tokio::test]
    async fn a_dropped_read_loses_no_bytes() {
        let (mut write, read) = tokio::io::duplex(1024);
        let mut reader = LineReader::new(read, 1024);
        write.write_all(b"hello ").await.expect("write");
        let first = tokio::time::timeout(Duration::from_millis(50), reader.next()).await;
        assert!(first.is_err(), "a half line must not come back yet");
        write.write_all(b"world\n").await.expect("write");
        let line = tokio::time::timeout(LIMIT, reader.next())
            .await
            .expect("read finishes")
            .expect("no read error");
        assert_eq!(line, Line::Message(b"hello world".to_vec()));
    }

    #[tokio::test]
    async fn a_last_line_without_a_newline_counts() {
        let lines = all(b"one\ntwo", 64).await;
        assert_eq!(
            lines,
            vec![
                Line::Message(b"one".to_vec()),
                Line::Message(b"two".to_vec())
            ]
        );
    }

    #[tokio::test]
    async fn blank_lines_and_carriage_returns_are_handled() {
        let lines = all(b"\n\r\none\r\n\n\ntwo\r\n\r", 64).await;
        assert_eq!(
            lines,
            vec![
                Line::Message(b"one".to_vec()),
                Line::Message(b"two".to_vec())
            ]
        );
    }

    #[tokio::test]
    async fn an_early_reader_reports_an_endless_line_once_it_passes_the_limit() {
        let (mut write, read) = tokio::io::duplex(4 * 1024);
        let writer = tokio::spawn(async move {
            let chunk = vec![b'z'; 1000];
            while write.write_all(&chunk).await.is_ok() {}
        });
        let mut reader = LineReader::early(read, 16 * 1024);
        let line = tokio::time::timeout(LIMIT, reader.next())
            .await
            .expect("reported before the line ends")
            .expect("no read error");
        assert!(
            matches!(line, Line::TooLong { bytes } if bytes > 16 * 1024),
            "{line:?}"
        );
        drop(reader);
        writer.await.expect("writer");
    }

    #[tokio::test]
    async fn an_early_reader_reports_a_long_line_once_and_reads_the_next() {
        let mut input = vec![b'x'; 40_000];
        input.extend_from_slice(b"\nnext\n");
        input.extend(std::iter::repeat_n(b'y', 40_000));
        let mut reader = LineReader::early(&input[..], 16 * 1024);
        let mut lines = Vec::new();
        loop {
            match reader.next().await.expect("no read error") {
                Line::Eof => break,
                Line::TooLong { .. } => lines.push(None),
                Line::Message(m) => lines.push(Some(m)),
            }
        }
        assert_eq!(lines, vec![None, Some(b"next".to_vec()), None]);
    }

    #[tokio::test]
    async fn a_raised_limit_applies_to_the_lines_after_it() {
        let mut input = b"first\n".to_vec();
        input.extend(std::iter::repeat_n(b'x', 100));
        input.push(b'\n');
        let mut reader = LineReader::new(&input[..], 16);
        assert_eq!(
            reader.next().await.unwrap(),
            Line::Message(b"first".to_vec())
        );
        reader.set_max(1000);
        assert_eq!(reader.next().await.unwrap(), Line::Message(vec![b'x'; 100]));
    }
}
