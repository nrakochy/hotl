use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::builtins::{kill_tree, Reaper, BASH_MAX_OUTPUT};

const KILLED_DRAIN_GRACE: Duration = Duration::from_millis(500);

const HEAD_KEEP: usize = 10 * 1024;

const TAIL_KEEP: usize = BASH_MAX_OUTPUT - HEAD_KEEP;

#[derive(Debug, Default)]
pub(crate) struct KeptOutput {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl KeptOutput {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        let room = HEAD_KEEP.saturating_sub(self.head.len());
        let (to_head, rest) = chunk.split_at(room.min(chunk.len()));
        self.head.extend_from_slice(to_head);
        let rest = &rest[rest.len().saturating_sub(TAIL_KEEP)..];
        let overflow = (self.tail.len() + rest.len()).saturating_sub(TAIL_KEEP);
        self.tail.drain(..overflow);
        self.tail.extend(rest);
    }

    pub(crate) fn text(&self) -> String {
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        if self.total == (self.head.len() + tail.len()) as u64 {
            let mut all = self.head.clone();
            all.extend_from_slice(&tail);
            return clean_terminal_text(&String::from_utf8_lossy(&all));
        }
        let head = &self.head[..head_end(&self.head)];
        let tail = &tail[tail_start(&tail)..];
        let omitted = self.total - (head.len() + tail.len()) as u64;
        let mut out = clean_terminal_text(&String::from_utf8_lossy(head));
        out.push_str(&omission_marker(omitted));
        out.push_str(&clean_terminal_text(&String::from_utf8_lossy(tail)));
        out
    }
}

fn omission_marker(omitted: u64) -> String {
    format!(
        "\n[… {omitted} bytes omitted from the middle; the first 10KB and last 40KB are shown — pipe through grep/head/tail to see a specific part …]\n"
    )
}

fn head_end(head: &[u8]) -> usize {
    if let Some(at) = head.iter().rposition(|b| *b == b'\n') {
        return at + 1;
    }
    let mut start = head.len();
    while start > 0 && head.len() - start < 4 && is_continuation(head[start - 1]) {
        start -= 1;
    }
    if start == 0 {
        return head.len();
    }
    let lead = start - 1;
    if lead + char_width(head[lead]) > head.len() {
        lead
    } else {
        head.len()
    }
}

fn tail_start(tail: &[u8]) -> usize {
    let body = &tail[..tail.len().saturating_sub(1)];
    if let Some(at) = body.iter().position(|b| *b == b'\n') {
        return at + 1;
    }
    tail.iter()
        .take(3)
        .take_while(|b| is_continuation(**b))
        .count()
}

fn is_continuation(byte: u8) -> bool {
    byte & 0b1100_0000 == 0b1000_0000
}

fn char_width(lead: u8) -> usize {
    match lead {
        0xf0..=0xf7 => 4,
        0xe0..=0xef => 3,
        0xc0..=0xdf => 2,
        _ => 1,
    }
}

pub(crate) fn strip_escapes(raw: &str) -> String {
    let mut stripped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            stripped.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                while let Some(&n) = chars.peek() {
                    match n {
                        '\u{20}'..='\u{3f}' => {
                            chars.next();
                        }
                        '\u{40}'..='\u{7e}' => {
                            chars.next();
                            break;
                        }
                        _ => break,
                    }
                }
            }
            Some(']') => {
                while let Some(n) = chars.next() {
                    if n == '\u{7}' {
                        break;
                    }
                    if n == '\n' {
                        stripped.push('\n');
                        break;
                    }
                    if n == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some('\u{20}'..='\u{2f}') => {
                while chars
                    .next_if(|n| ('\u{20}'..='\u{2f}').contains(n))
                    .is_some()
                {}
                if chars.peek().is_some_and(|n| *n != '\n') {
                    chars.next();
                }
            }
            Some('\n') => stripped.push('\n'),
            _ => {}
        }
    }
    stripped
}

pub fn clean_terminal_text(raw: &str) -> String {
    let stripped = strip_escapes(raw);
    let mut out = String::with_capacity(stripped.len());
    for (i, line) in stripped.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        out.push_str(line.rsplit('\r').next().unwrap_or(line));
    }
    out
}

#[derive(Debug)]
pub(crate) enum RunEnd {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
    WaitFailed(String),
}

#[derive(Debug)]
pub(crate) struct MergedRun {
    pub output: KeptOutput,
    pub end: RunEnd,
}

pub(crate) async fn run_merged(
    child: tokio::process::Child,
    pipe: std::io::PipeReader,
    reaper: &Reaper,
    limit: Duration,
    cancel: &CancellationToken,
    progress: Option<(crate::ProgressSink, Arc<AtomicBool>)>,
) -> MergedRun {
    let buf = Arc::new(Mutex::new(KeptOutput::default()));
    let wait = wait_while_draining(child, pipe, progress, buf.clone());
    tokio::pin!(wait);
    let end = tokio::select! {
        result = &mut wait => {
            let end = match result {
                Ok(status) => RunEnd::Exited(status),
                Err(e) => RunEnd::WaitFailed(e.to_string()),
            };
            return MergedRun { output: take(&buf), end };
        }
        _ = tokio::time::sleep(limit) => RunEnd::TimedOut,
        _ = cancel.cancelled() => RunEnd::Cancelled,
    };
    kill_tree(reaper);
    let _ = tokio::time::timeout(KILLED_DRAIN_GRACE, &mut wait).await;
    MergedRun {
        output: take(&buf),
        end,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    CapReached,
    Deadline,
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CaptureLimits {
    pub cap: usize,
    pub stop_at_cap: bool,
    pub deadline: Duration,
}

#[derive(Debug, Default)]
pub(crate) struct Captured {
    pub status: Option<std::process::ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stop: Option<Stop>,
}

pub(crate) async fn run_captured(
    child: tokio::process::Child,
    reaper: &Reaper,
    limits: CaptureLimits,
    cancel: &CancellationToken,
) -> Captured {
    run_captured_until(child, reaper, limits, None, cancel).await
}

pub(crate) async fn run_captured_until(
    mut child: tokio::process::Child,
    reaper: &Reaper,
    limits: CaptureLimits,
    enough: Option<&Enough<'_>>,
    cancel: &CancellationToken,
) -> Captured {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let (stop, status) = {
        let work = async {
            let out = read_pipe(
                out_pipe,
                &mut stdout,
                limits.cap,
                limits.stop_at_cap,
                enough,
            );
            let err = read_pipe(err_pipe, &mut stderr, limits.cap, false, None);
            tokio::pin!(out, err);
            let cap_reached = tokio::select! {
                hit = &mut out => {
                    if !hit {
                        (&mut err).await;
                    }
                    hit
                }
                _ = &mut err => (&mut out).await,
            };
            if cap_reached {
                return (Some(Stop::CapReached), None);
            }
            (None, child.wait().await.ok())
        };
        tokio::select! {
            ended = work => ended,
            _ = tokio::time::sleep(limits.deadline) => (Some(Stop::Deadline), None),
            _ = cancel.cancelled() => (Some(Stop::Cancelled), None),
        }
    };
    if stop.is_none() {
        return Captured {
            status,
            stdout,
            stderr,
            stop,
        };
    }
    kill_tree(reaper);
    let _ = child.start_kill();
    let status = match tokio::time::timeout(KILLED_DRAIN_GRACE, child.wait()).await {
        Ok(Ok(status)) => Some(status),
        _ => None,
    };
    Captured {
        status,
        stdout,
        stderr,
        stop,
    }
}

pub(crate) const CHECK_DEADLINE_SECS: u64 = 30;

pub(crate) const CHECK_REPORT_LINES: usize = 30;

const CHECK_CAPTURE_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) enum CheckOutcome {
    Ran { text: String, success: bool },
    TimedOut,
    Cancelled,
    Failed(String),
}

pub(crate) async fn run_check(
    command: &str,
    root: &std::path::Path,
    reason: crate::sandbox::ShellReason,
    approval: crate::sandbox::Approval,
    cancel: &CancellationToken,
) -> CheckOutcome {
    if cancel.is_cancelled() {
        return CheckOutcome::Cancelled;
    }
    let reaper = crate::builtins::new_reaper();
    let started = crate::sandbox::run_shell(command, reason, approval, |cmd| {
        cmd.current_dir(root)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
    })
    .await;
    let child = match started {
        Ok(c) => c,
        Err(e) => return CheckOutcome::Failed(e.to_string()),
    };
    crate::builtins::adopt(&reaper, &child);
    let captured = run_captured(
        child,
        &reaper,
        CaptureLimits {
            cap: CHECK_CAPTURE_BYTES,
            stop_at_cap: false,
            deadline: Duration::from_secs(CHECK_DEADLINE_SECS),
        },
        cancel,
    )
    .await;
    match captured.stop {
        Some(Stop::Cancelled) => return CheckOutcome::Cancelled,
        Some(_) => return CheckOutcome::TimedOut,
        None => {}
    }
    let Some(status) = captured.status else {
        return CheckOutcome::Failed("could not read its exit status".to_string());
    };
    let mut text = String::from_utf8_lossy(&captured.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&captured.stderr));
    CheckOutcome::Ran {
        text,
        success: status.success(),
    }
}

async fn read_pipe<R: tokio::io::AsyncRead + Unpin>(
    reader: Option<R>,
    buf: &mut Vec<u8>,
    cap: usize,
    stop_at_cap: bool,
    enough: Option<&Enough<'_>>,
) -> bool {
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = reader else {
        return false;
    };
    let mut chunk = [0u8; 8192];
    let mut next_check = ENOUGH_FIRST_CHECK;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                let take = n.min(cap.saturating_sub(buf.len()));
                buf.extend_from_slice(&chunk[..take]);
                if stop_at_cap && buf.len() >= cap {
                    return true;
                }
                if let Some(enough) = enough {
                    if buf.len() >= next_check {
                        if enough(buf) {
                            return true;
                        }
                        next_check = buf.len().saturating_mul(2);
                    }
                }
            }
        }
    }
}

const ENOUGH_FIRST_CHECK: usize = 64 * 1024;

pub(crate) type Enough<'a> = dyn Fn(&[u8]) -> bool + Sync + 'a;

fn take(buf: &Mutex<KeptOutput>) -> KeptOutput {
    std::mem::take(&mut *buf.lock().unwrap_or_else(PoisonError::into_inner))
}

#[cfg(unix)]
pub(crate) fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".to_string(),
        libc::SIGINT => "SIGINT".to_string(),
        libc::SIGQUIT => "SIGQUIT".to_string(),
        libc::SIGILL => "SIGILL".to_string(),
        libc::SIGABRT => "SIGABRT".to_string(),
        libc::SIGFPE => "SIGFPE".to_string(),
        libc::SIGKILL => "SIGKILL".to_string(),
        libc::SIGSEGV => "SIGSEGV".to_string(),
        libc::SIGPIPE => "SIGPIPE".to_string(),
        libc::SIGALRM => "SIGALRM".to_string(),
        libc::SIGTERM => "SIGTERM".to_string(),
        other => format!("signal {other}"),
    }
}

async fn wait_while_draining(
    mut child: tokio::process::Child,
    pipe: std::io::PipeReader,
    progress: Option<(crate::ProgressSink, Arc<AtomicBool>)>,
    buf: Arc<std::sync::Mutex<KeptOutput>>,
) -> std::io::Result<std::process::ExitStatus> {
    // TRADE, stated because it is a real one: a dropped future used to close
    // the read end outright. A blocking read cannot be interrupted, so the
    // thread now lives until every writer is gone. `kill_group` reaps the whole
    // process group on the timeout and cancel paths, which is what closes them;
    // a descendant that escaped the group would strand one blocking-pool
    // thread. That is the same descendant that already escapes the reaper.
    let drain = tokio::task::spawn_blocking({
        let buf = buf.clone();
        move || drain_blocking(pipe, progress, &buf)
    });
    tokio::pin!(drain);
    let exited = tokio::select! {
        biased;
        _ = &mut drain => None,
        status = child.wait() => Some(status),
    };
    let status = match exited {
        Some(status) => {
            let _ = tokio::time::timeout(ORPHAN_PIPE_GRACE, &mut drain).await;
            status?
        }
        None => child.wait().await?,
    };
    Ok(status)
}

const ORPHAN_PIPE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

fn drain_blocking<R: std::io::Read>(
    mut reader: R,
    progress: Option<(crate::ProgressSink, Arc<AtomicBool>)>,
    out: &std::sync::Mutex<KeptOutput>,
) {
    let mut chunk = [0u8; 8192];
    let mut tailer = crate::builtins::Tailer::default();
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(&chunk[..n]);
                if let Some((sink, settled)) = &progress {
                    tailer.feed(&chunk[..n]);
                    if !settled.load(Ordering::Relaxed) {
                        if let Some(p) = tailer.due() {
                            sink(p);
                        }
                    }
                }
            }
        }
    }
    // One last frame at EOF, past the rate limit: the counts the interval
    // swallowed are the ones the card would otherwise sit on until
    // `tool_done` corrects it. Suppressed when nothing changed, and when the
    // call already settled (a killed group closes the pipe *after* the
    // timeout arm returned).
    if let Some((sink, settled)) = &progress {
        if !settled.load(Ordering::Relaxed) {
            if let Some(p) = tailer.flush() {
                sink(p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_shell::sanitize;

    fn kept(raw: &[u8]) -> KeptOutput {
        let mut output = KeptOutput::default();
        for chunk in raw.chunks(8192) {
            output.push(chunk);
        }
        output
    }

    fn omitted_count(text: &str) -> u64 {
        let start = text.find("[… ").expect("a marker") + "[… ".len();
        let end = text[start..].find(' ').unwrap() + start;
        text[start..end].parse().unwrap()
    }

    #[test]
    fn output_under_the_cap_is_returned_whole() {
        let raw: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        assert_eq!(kept(raw.as_bytes()).text(), raw);
        let exact = "x".repeat(BASH_MAX_OUTPUT);
        assert_eq!(kept(exact.as_bytes()).text(), exact);
    }

    #[test]
    fn long_output_keeps_its_first_and_last_lines() {
        let raw: String = (1..=10_000).map(|i| format!("line {i}\n")).collect();
        let text = kept(raw.as_bytes()).text();
        assert!(text.starts_with("line 1\n"), "{}", &text[..40]);
        assert!(text.ends_with("line 10000\n"));
        assert_eq!(text.matches("bytes omitted from the middle").count(), 1);
        let n = omitted_count(&text);
        let marker = omission_marker(n);
        let kept_bytes = (text.len() - marker.len()) as u64;
        assert_eq!(n, raw.len() as u64 - kept_bytes);
    }

    #[test]
    fn the_cut_never_splits_a_line_or_a_multibyte_character() {
        let raw: String = (1..=3000).map(|i| format!("é{i}€ 🦀 line\n")).collect();
        let text = kept(raw.as_bytes()).text();
        assert!(!text.contains('\u{fffd}'));
        let lines: std::collections::HashSet<&str> = raw.lines().collect();
        for line in text.lines() {
            assert!(
                line.is_empty() || line.starts_with("[… ") || lines.contains(line),
                "a split line: {line:?}"
            );
        }
        let one_line = "é".repeat(40_000);
        let text = kept(one_line.as_bytes()).text();
        assert!(!text.contains('\u{fffd}'), "a split character");
        assert_eq!(text.matches("bytes omitted from the middle").count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_captured_stops_at_its_deadline() {
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("5")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        crate::sandbox::detach_session(&mut cmd);
        let reaper = crate::builtins::new_reaper();
        let child = cmd.spawn().unwrap();
        let pid = child.id().unwrap() as i32;
        crate::builtins::adopt(&reaper, &child);
        let started = std::time::Instant::now();
        let captured = tokio::time::timeout(
            Duration::from_secs(5),
            run_captured(
                child,
                &reaper,
                CaptureLimits {
                    cap: 1024,
                    stop_at_cap: false,
                    deadline: Duration::from_millis(200),
                },
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("run_captured returned");
        assert_eq!(captured.stop, Some(Stop::Deadline));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(captured.status.is_some(), "the child was reaped");
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "the child is gone");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_captured_stops_at_the_cap() {
        let mut cmd = tokio::process::Command::new("yes");
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        crate::sandbox::detach_session(&mut cmd);
        let reaper = crate::builtins::new_reaper();
        let child = cmd.spawn().unwrap();
        crate::builtins::adopt(&reaper, &child);
        let captured = tokio::time::timeout(
            Duration::from_secs(5),
            run_captured(
                child,
                &reaper,
                CaptureLimits {
                    cap: 4096,
                    stop_at_cap: true,
                    deadline: Duration::from_secs(10),
                },
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("run_captured returned");
        assert_eq!(captured.stop, Some(Stop::CapReached));
        assert_eq!(captured.stdout.len(), 4096);
    }

    #[test]
    fn redrawn_progress_lines_collapse_to_their_last_frame() {
        assert_eq!(
            clean_terminal_text("10%\r50%\r100%\ndone\n"),
            "100%\ndone\n"
        );
    }

    #[test]
    fn escape_codes_are_removed() {
        assert_eq!(sanitize("a\x1b[1;31mb\x1b[0mc"), "abc");
        assert_eq!(sanitize("a\x1b]0;title\x07b"), "ab");
        assert_eq!(
            sanitize("a\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\"),
            "alink"
        );
        assert_eq!(sanitize("x\r\ny\r\n"), "x\ny\n");
        assert_eq!(sanitize("a\rb\rc\nd"), "c\nd");
        assert_eq!(sanitize("ok\x1b[3"), "ok");
        assert_eq!(sanitize("ok\x1b"), "ok");
        assert_eq!(sanitize("ok\x1b]0;tit"), "ok");
        assert_eq!(sanitize("a\x1b[\nb"), "a\nb");
        assert_eq!(sanitize("a\x1b(Bb\x1b)0c"), "abc");
        assert_eq!(sanitize("a\x1b\nb"), "a\nb");
        assert_eq!(sanitize("a\x1b]0;stray\nb\nc"), "a\nb\nc");
    }
}
