use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::peer::RpcError;

const NOT_READING: &str = "the other side is not reading";

const INPUT_CLOSED: &str = "the other side closed its input";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closed {
    WriteTimedOut(Duration),
    InputClosed(Option<String>),
    NotReading,
    ByCaller,
}

impl Closed {
    fn text(&self) -> String {
        match self {
            Closed::WriteTimedOut(after) => write_timeout_text(*after),
            Closed::InputClosed(None) => INPUT_CLOSED.to_string(),
            Closed::InputClosed(Some(e)) => format!("{INPUT_CLOSED}: {e}"),
            Closed::NotReading => NOT_READING.to_string(),
            Closed::ByCaller => String::new(),
        }
    }
}

pub struct OutboxConfig {
    pub stream_queue: usize,
    pub reply_queue_bytes: usize,
    pub write_timeout: Option<Duration>,
}

type Keep = Box<dyn Fn() -> bool + Send>;

enum Item {
    Line {
        bytes: Vec<u8>,
        keep: Option<Keep>,
        reply_bytes: usize,
        permit: Option<OwnedSemaphorePermit>,
    },
    Change(Box<dyn FnOnce() + Send>, oneshot::Sender<()>),
    Flush(oneshot::Sender<()>),
}

struct State {
    reason: Mutex<Option<(Closed, String)>>,
    closed: CancellationToken,
    reply_bytes: AtomicUsize,
    reply_limit: usize,
    stream_room: Arc<Semaphore>,
}

impl State {
    fn dead(&self) -> Option<String> {
        self.reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(_, text)| text.clone())
    }

    fn closed(&self) -> Option<Closed> {
        self.reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(why, _)| why.clone())
    }

    fn close_for(&self, why: Closed) {
        let text = why.text();
        self.close(why, text);
    }

    fn close(&self, why: Closed, reason: String) {
        self.reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert((why, reason));
        self.stream_room.close();
        self.closed.cancel();
    }

    fn gone(&self) -> RpcError {
        RpcError::Dead(
            self.dead()
                .unwrap_or_else(|| "the connection is closed".to_string()),
        )
    }
}

#[derive(Clone)]
pub struct Outbox {
    queue: mpsc::UnboundedSender<Item>,
    state: Arc<State>,
}

impl Outbox {
    pub fn start(write: impl AsyncWrite + Send + Unpin + 'static, cfg: OutboxConfig) -> Self {
        let (queue, items) = mpsc::unbounded_channel();
        let state = Arc::new(State {
            reason: Mutex::new(None),
            closed: CancellationToken::new(),
            reply_bytes: AtomicUsize::new(0),
            reply_limit: cfg.reply_queue_bytes,
            stream_room: Arc::new(Semaphore::new(cfg.stream_queue.max(1))),
        });
        tokio::spawn(writer_task(write, items, state.clone(), cfg.write_timeout));
        Outbox { queue, state }
    }

    pub fn send(&self, line: Vec<u8>) -> Result<(), RpcError> {
        self.queue_reply(line, None)
    }

    pub fn send_if(
        &self,
        line: Vec<u8>,
        keep: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), RpcError> {
        self.queue_reply(line, Some(Box::new(keep)))
    }

    pub async fn stream(&self, line: Vec<u8>) -> Result<(), RpcError> {
        self.queue_stream(line, None).await
    }

    pub async fn stream_if(
        &self,
        line: Vec<u8>,
        keep: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), RpcError> {
        self.queue_stream(line, Some(Box::new(keep))).await
    }

    pub async fn between_lines(&self, change: impl FnOnce() + Send + 'static) {
        let (done, ran) = oneshot::channel();
        match self.queue.send(Item::Change(Box::new(change), done)) {
            Ok(()) => {
                let _ = ran.await;
            }
            Err(mpsc::error::SendError(Item::Change(change, _))) => change(),
            Err(_) => {}
        }
    }

    pub async fn flushed(&self) {
        let (done, flushed) = oneshot::channel();
        if self.queue.send(Item::Flush(done)).is_ok() {
            let _ = flushed.await;
        }
    }

    pub fn dead(&self) -> Option<String> {
        self.state.dead()
    }

    pub fn closed(&self) -> Option<Closed> {
        self.state.closed()
    }

    pub fn close(&self, reason: String) {
        self.state.close(Closed::ByCaller, reason);
    }

    pub fn closing(&self) -> WaitForCancellationFutureOwned {
        self.state.closed.clone().cancelled_owned()
    }

    fn queue_reply(&self, bytes: Vec<u8>, keep: Option<Keep>) -> Result<(), RpcError> {
        if self.state.closed.is_cancelled() {
            return Err(self.state.gone());
        }
        let reply_bytes = bytes.len();
        let before = self
            .state
            .reply_bytes
            .fetch_add(reply_bytes, Ordering::SeqCst);
        if before > 0 && before + reply_bytes > self.state.reply_limit {
            self.state
                .reply_bytes
                .fetch_sub(reply_bytes, Ordering::SeqCst);
            self.state.close_for(Closed::NotReading);
            return Err(self.state.gone());
        }
        let item = Item::Line {
            bytes,
            keep,
            reply_bytes,
            permit: None,
        };
        self.queue.send(item).map_err(|_| self.state.gone())
    }

    async fn queue_stream(&self, bytes: Vec<u8>, keep: Option<Keep>) -> Result<(), RpcError> {
        if self.state.closed.is_cancelled() {
            return Err(self.state.gone());
        }
        let permit = self
            .state
            .stream_room
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| self.state.gone())?;
        if self.state.closed.is_cancelled() {
            return Err(self.state.gone());
        }
        let item = Item::Line {
            bytes,
            keep,
            reply_bytes: 0,
            permit: Some(permit),
        };
        self.queue.send(item).map_err(|_| self.state.gone())
    }
}

pub(crate) fn write_timeout_text(after: Duration) -> String {
    let after = if after.subsec_nanos() == 0 {
        format!("{}s", after.as_secs())
    } else {
        format!("{}ms", after.as_millis())
    };
    format!("the other side stopped reading (write timed out after {after})")
}

struct Writer<W> {
    write: W,
    state: Arc<State>,
    timeout: Option<Duration>,
    dirty: bool,
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    async fn line(&mut self, bytes: &[u8]) -> Result<(), Closed> {
        let mut at = 0;
        while at < bytes.len() {
            let n = guarded(&self.state, self.timeout, self.write.write(&bytes[at..])).await?;
            if n == 0 {
                return Err(Closed::InputClosed(None));
            }
            at += n;
            self.dirty = true;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), Closed> {
        if !self.dirty {
            return Ok(());
        }
        guarded(&self.state, self.timeout, self.write.flush()).await?;
        self.dirty = false;
        Ok(())
    }
}

async fn guarded<T>(
    state: &State,
    timeout: Option<Duration>,
    step: impl std::future::Future<Output = std::io::Result<T>>,
) -> Result<T, Closed> {
    let step = async {
        let done = match timeout {
            Some(after) => tokio::time::timeout(after, step)
                .await
                .map_err(|_| Closed::WriteTimedOut(after))?,
            None => step.await,
        };
        done.map_err(|e| Closed::InputClosed(Some(e.to_string())))
    };
    tokio::select! {
        biased;
        _ = state.closed.cancelled() => Err(Closed::ByCaller),
        r = step => r,
    }
}

async fn writer_task(
    write: impl AsyncWrite + Unpin,
    mut items: mpsc::UnboundedReceiver<Item>,
    state: Arc<State>,
    timeout: Option<Duration>,
) {
    let mut writer = Writer {
        write,
        state: state.clone(),
        timeout,
        dirty: false,
    };
    loop {
        let item = match items.try_recv() {
            Ok(item) => item,
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {
                if let Err(e) = writer.flush().await {
                    state.close_for(e);
                    break;
                }
                tokio::select! {
                    biased;
                    _ = state.closed.cancelled() => break,
                    item = items.recv() => match item {
                        Some(item) => item,
                        None => break,
                    },
                }
            }
        };
        if state.closed.is_cancelled() {
            settle(item);
            break;
        }
        let done = match item {
            Item::Line {
                bytes,
                keep,
                reply_bytes,
                permit,
            } => {
                drop(permit);
                state.reply_bytes.fetch_sub(reply_bytes, Ordering::SeqCst);
                if keep.is_some_and(|keep| !keep()) {
                    Ok(())
                } else {
                    let r = writer.line(&bytes).await;
                    tokio::task::yield_now().await;
                    r
                }
            }
            Item::Change(change, ran) => {
                change();
                let _ = ran.send(());
                Ok(())
            }
            Item::Flush(flushed) => {
                let done = writer.flush().await;
                let _ = flushed.send(());
                done
            }
        };
        if let Err(e) = done {
            state.close_for(e);
            break;
        }
    }
    if !state.closed.is_cancelled() {
        let _ = writer.flush().await;
    }
    items.close();
    while let Ok(item) = items.try_recv() {
        settle(item);
    }
}

fn settle(item: Item) {
    if let Item::Change(change, ran) = item {
        change();
        let _ = ran.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::sync::atomic::AtomicBool;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, DuplexStream};

    const LIMIT: Duration = Duration::from_secs(10);

    #[derive(Clone, Default)]
    struct Recorder {
        out: Arc<Mutex<Vec<u8>>>,
        flushes: Arc<AtomicUsize>,
        chunk: usize,
        ready: bool,
    }

    impl Recorder {
        fn chunked(chunk: usize) -> Self {
            Recorder {
                chunk,
                ..Self::default()
            }
        }

        fn text(&self) -> String {
            String::from_utf8(self.out.lock().unwrap().clone()).unwrap()
        }
    }

    impl AsyncWrite for Recorder {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.chunk > 0 && !self.ready {
                self.ready = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.ready = false;
            let n = if self.chunk == 0 {
                buf.len()
            } else {
                buf.len().min(self.chunk)
            };
            self.out.lock().unwrap().extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn config(stream_queue: usize, reply_queue_bytes: usize) -> OutboxConfig {
        OutboxConfig {
            stream_queue,
            reply_queue_bytes,
            write_timeout: None,
        }
    }

    fn line(text: &str) -> Vec<u8> {
        format!("{text}\n").into_bytes()
    }

    async fn read_all(mut read: DuplexStream) -> String {
        let mut out = String::new();
        tokio::time::timeout(LIMIT, read.read_to_string(&mut out))
            .await
            .expect("the writer closes its side")
            .expect("read");
        out
    }

    #[tokio::test]
    async fn a_reply_is_queued_while_the_stream_is_blocked() {
        let (write, read) = tokio::io::duplex(16);
        let outbox = Outbox::start(write, config(2, 1 << 20));
        let big = "s".repeat(1000);
        for n in 0..3 {
            tokio::time::timeout(LIMIT, outbox.stream(line(&format!("{n}{big}"))))
                .await
                .expect("room in the stream queue")
                .expect("alive");
        }
        let blocked =
            tokio::time::timeout(Duration::from_millis(200), outbox.stream(line("late"))).await;
        assert!(
            blocked.is_err(),
            "a full stream queue makes the stream wait"
        );
        outbox.send(line("reply")).expect("a reply never waits");
        drop(outbox);
        let text = read_all(read).await;
        let firsts: Vec<&str> = text.lines().map(|l| &l[..1]).collect();
        assert_eq!(firsts, vec!["0", "1", "2", "r"]);
        assert!(text.ends_with("reply\n"));
    }

    #[tokio::test]
    async fn lines_are_written_in_the_order_queued() {
        let (write, read) = tokio::io::duplex(64);
        let outbox = Outbox::start(write, config(4, 1 << 20));
        let reader = tokio::spawn(read_all(read));
        let mut expected = String::new();
        for n in 0..200 {
            let text = format!("line {n}");
            if n % 3 == 0 {
                outbox.send(line(&text)).unwrap();
            } else {
                outbox.stream(line(&text)).await.unwrap();
            }
            expected.push_str(&text);
            expected.push('\n');
        }
        drop(outbox);
        assert_eq!(reader.await.unwrap(), expected);
    }

    #[tokio::test]
    async fn a_write_that_stalls_closes_the_connection() {
        let (write, _read) = tokio::io::duplex(16);
        let outbox = Outbox::start(
            write,
            OutboxConfig {
                write_timeout: Some(Duration::from_millis(100)),
                ..config(4, 1 << 20)
            },
        );
        outbox.send(line(&"x".repeat(1000))).unwrap();
        tokio::time::timeout(LIMIT, outbox.closing())
            .await
            .expect("a stalled write closes the connection");
        let reason = outbox.dead().expect("dead");
        assert_eq!(
            reason,
            "the other side stopped reading (write timed out after 100ms)"
        );
        assert_eq!(
            outbox.closed(),
            Some(Closed::WriteTimedOut(Duration::from_millis(100)))
        );
        assert_eq!(
            outbox.send(line("more")),
            Err(RpcError::Dead(reason.clone()))
        );
        assert_eq!(
            outbox.stream(line("more")).await,
            Err(RpcError::Dead(reason))
        );
        assert_eq!(
            write_timeout_text(Duration::from_secs(120)),
            "the other side stopped reading (write timed out after 120s)"
        );
    }

    #[tokio::test]
    async fn a_line_whose_check_fails_is_dropped() {
        let (write, read) = tokio::io::duplex(1024);
        let outbox = Outbox::start(write, config(4, 1 << 20));
        let open = Arc::new(AtomicBool::new(true));
        let seen = open.clone();
        outbox
            .send_if(line("kept"), move || seen.load(Ordering::SeqCst))
            .unwrap();
        let seen = open.clone();
        outbox
            .stream_if(line("also kept"), move || seen.load(Ordering::SeqCst))
            .await
            .unwrap();
        let shut = open.clone();
        outbox
            .between_lines(move || shut.store(false, Ordering::SeqCst))
            .await;
        let seen = open.clone();
        outbox
            .send_if(line("dropped"), move || seen.load(Ordering::SeqCst))
            .unwrap();
        let seen = open.clone();
        outbox
            .stream_if(line("dropped too"), move || seen.load(Ordering::SeqCst))
            .await
            .unwrap();
        outbox.send(line("last")).unwrap();
        drop(outbox);
        assert_eq!(read_all(read).await, "kept\nalso kept\nlast\n");
    }

    #[tokio::test]
    async fn a_change_between_lines_never_splits_a_line() {
        let recorder = Recorder::chunked(7);
        let outbox = Outbox::start(recorder.clone(), config(4, 1 << 20));
        let first = "a".repeat(500);
        let second = "b".repeat(500);
        outbox.stream(line(&first)).await.unwrap();
        let out = recorder.out.clone();
        let change = tokio::spawn({
            let outbox = outbox.clone();
            async move {
                outbox
                    .between_lines(move || out.lock().unwrap().extend_from_slice(b"|"))
                    .await
            }
        });
        outbox.stream(line(&second)).await.unwrap();
        tokio::time::timeout(LIMIT, change).await.unwrap().unwrap();
        tokio::time::timeout(LIMIT, outbox.flushed()).await.unwrap();
        let text = recorder.text();
        let marker = text.find('|').expect("the change ran");
        assert!(
            marker == first.len() + 1 || marker == text.len() - 1,
            "the change ran inside a line at byte {marker}"
        );
        assert_eq!(text.replace('|', ""), format!("{first}\n{second}\n"));
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        outbox.close("closed".into());
        outbox
            .between_lines(move || flag.store(true, Ordering::SeqCst))
            .await;
        assert!(
            ran.load(Ordering::SeqCst),
            "a change still runs after close"
        );
    }

    #[tokio::test]
    async fn too_many_unread_replies_close_the_connection() {
        let (write, _read) = tokio::io::duplex(16);
        let outbox = Outbox::start(write, config(4, 100));
        let mut failed = None;
        for n in 0..1000 {
            if let Err(e) = outbox.send(line(&format!("reply {n:03}"))) {
                failed = Some((n, e));
                break;
            }
        }
        let (n, error) = failed.expect("the queue limit closes the connection");
        assert!(n < 20, "closed only after {n} replies");
        assert_eq!(
            error,
            RpcError::Dead("the other side is not reading".into())
        );
        assert_eq!(
            outbox.dead().as_deref(),
            Some("the other side is not reading")
        );
        assert_eq!(outbox.closed(), Some(Closed::NotReading));
    }

    #[tokio::test]
    async fn a_reader_that_hangs_up_closes_the_connection_as_input_closed() {
        let (write, read) = tokio::io::duplex(16);
        drop(read);
        let outbox = Outbox::start(write, config(4, 1 << 20));
        assert_eq!(outbox.closed(), None);
        outbox.send(line("hello")).unwrap();
        tokio::time::timeout(LIMIT, outbox.closing())
            .await
            .expect("a failed write closes the connection");
        assert!(
            matches!(outbox.closed(), Some(Closed::InputClosed(_))),
            "{:?}",
            outbox.closed()
        );
        assert!(
            outbox
                .dead()
                .unwrap()
                .starts_with("the other side closed its input"),
            "{:?}",
            outbox.dead()
        );
    }

    #[tokio::test]
    async fn one_reply_larger_than_the_limit_is_still_sent() {
        let (write, read) = tokio::io::duplex(1 << 16);
        let outbox = Outbox::start(write, config(4, 100));
        let big = "z".repeat(1000);
        outbox
            .send(line(&big))
            .expect("an empty queue takes one large reply");
        drop(outbox);
        assert_eq!(read_all(read).await, format!("{big}\n"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_burst_is_flushed_once() {
        let recorder = Recorder::default();
        let outbox = Outbox::start(recorder.clone(), config(64, 1 << 20));
        for n in 0..50 {
            outbox.send(line(&format!("r{n}"))).unwrap();
        }
        for n in 0..10 {
            outbox.stream(line(&format!("s{n}"))).await.unwrap();
        }
        tokio::time::timeout(LIMIT, outbox.flushed()).await.unwrap();
        assert_eq!(recorder.text().lines().count(), 60);
        assert_eq!(recorder.flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn close_drops_what_is_queued_and_fails_every_later_call() {
        let (write, read) = tokio::io::duplex(16);
        let outbox = Outbox::start(write, config(4, 1 << 20));
        outbox.send(line(&"q".repeat(100))).unwrap();
        outbox.send(line("never")).unwrap();
        outbox.close("stopped".into());
        outbox.close("second reason".into());
        assert_eq!(outbox.closed(), Some(Closed::ByCaller));
        let gone = Err(RpcError::Dead("stopped".into()));
        assert_eq!(outbox.send(line("x")), gone);
        assert_eq!(outbox.send_if(line("x"), || true), gone);
        assert_eq!(outbox.stream(line("x")).await, gone);
        assert_eq!(outbox.stream_if(line("x"), || true).await, gone);
        tokio::time::timeout(LIMIT, outbox.flushed()).await.unwrap();
        drop(outbox);
        assert!(!read_all(read).await.contains("never"));
    }
}
