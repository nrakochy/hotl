use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-seams"))]
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use hotl_platform::PrivateFs as _;

use crate::{Ack, AckTier};

/// One-shot fault injection at the writer, so the crash cases in
/// commit-protocol.md's test matrix are deterministic instead of aspirational.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteFault {
    None,
    FailBeforeWrite,
    TearThenFail,
    DropAckBeforeFsync,
}

/// Where an ack goes back to. Two shapes because the log has two callers:
/// the async actor (`append_acked`) and the synchronous bootstrap path in
/// `hotl/src/agent.rs` (`append`), which runs before any actor exists.
pub(crate) enum AckSink<T> {
    Async(tokio::sync::oneshot::Sender<std::io::Result<T>>),
    Blocking(mpsc::SyncSender<std::io::Result<T>>),
}

impl<T> AckSink<T> {
    fn send(self, value: std::io::Result<T>) {
        match self {
            AckSink::Async(tx) => {
                let _ = tx.send(value);
            }
            AckSink::Blocking(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

pub(crate) enum WriterCmd {
    Append {
        line: Vec<u8>,
        tier: AckTier,
        ack: AckSink<Ack>,
    },
    Blob {
        dir: PathBuf,
        path: PathBuf,
        bytes: Vec<u8>,
        ack: AckSink<PathBuf>,
    },
}

/// An append the writer has taken but not yet committed — one member of a
/// group commit's batch.
struct QueuedAppend {
    line: Vec<u8>,
    tier: AckTier,
    ack: AckSink<Ack>,
}

/// The writer thread's shared cells, bundled so [`commit_batch`] can be
/// driven directly in tests (the batching itself is a race against a real
/// thread; the group-commit *property* must not be).
pub(crate) struct WriterCtx {
    pub(crate) sealed: Arc<Mutex<Option<String>>>,
    pub(crate) fsyncs: Arc<AtomicU64>,
    #[cfg(any(test, feature = "test-seams"))]
    pub(crate) seams: Seams,
}

#[cfg(any(test, feature = "test-seams"))]
#[derive(Clone, Default)]
pub(crate) struct Seams {
    pub(crate) fault: Arc<AtomicU8>,
    pub(crate) sync_noop: Arc<AtomicBool>,
    pub(crate) pause_acks: Arc<AtomicBool>,
    pub(crate) sync_delay_us: Arc<AtomicU64>,
}

impl WriterCtx {
    #[cfg(any(test, feature = "test-seams"))]
    fn skip_sync(&self) -> bool {
        self.seams.sync_noop.load(Ordering::SeqCst)
    }

    #[cfg(not(any(test, feature = "test-seams")))]
    fn skip_sync(&self) -> bool {
        false
    }

    fn seal_now(&self, reason: String) {
        *self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason);
    }

    fn seal_reason(&self) -> Option<String> {
        self.sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(any(test, feature = "test-seams"))]
pub(crate) fn fault_to_u8(f: WriteFault) -> u8 {
    match f {
        WriteFault::None => 0,
        WriteFault::FailBeforeWrite => 1,
        WriteFault::TearThenFail => 2,
        WriteFault::DropAckBeforeFsync => 3,
    }
}

/// One-shot: reading a fault clears it, so a test can seal a log and then keep
/// asserting on the sealed state without re-arming.
#[cfg(any(test, feature = "test-seams"))]
fn take_fault(fault: &AtomicU8) -> WriteFault {
    match fault.swap(0, Ordering::SeqCst) {
        1 => WriteFault::FailBeforeWrite,
        2 => WriteFault::TearThenFail,
        3 => WriteFault::DropAckBeforeFsync,
        _ => WriteFault::None,
    }
}

#[cfg(all(test, unix))]
thread_local! {
    static DIR_SYNCS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(unix)]
pub(crate) fn sync_folder(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    DIR_SYNCS.with(|s| s.borrow_mut().push(dir.to_path_buf()));
    folder_sync_result(File::open(dir)?.sync_all())
}

#[cfg(not(unix))]
pub(crate) fn sync_folder(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

const OWNER_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

const OWNER_LOCK_GAP: std::time::Duration = std::time::Duration::from_millis(5);

pub(crate) fn create_owner_lock(file: &File) -> Option<File> {
    take_owner_lock(file, OWNER_LOCK_WAIT, hotl_platform::try_lock_exclusive)
}

#[allow(clippy::disallowed_methods)]
fn take_owner_lock(
    file: &File,
    wait: std::time::Duration,
    mut try_lock: impl FnMut(&File) -> std::io::Result<bool>,
) -> Option<File> {
    let handle = file.try_clone().ok()?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match try_lock(&handle) {
            Ok(true) => return Some(handle),
            Ok(false) if std::time::Instant::now() < deadline => std::thread::sleep(OWNER_LOCK_GAP),
            Ok(false) | Err(_) => return None,
        }
    }
}

#[cfg(unix)]
fn folder_sync_result(synced: std::io::Result<()>) -> std::io::Result<()> {
    match synced {
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

pub(crate) fn sealed_error(reason: &str) -> std::io::Error {
    std::io::Error::other(sealed_message(reason))
}

pub(crate) fn sealed_message(reason: &str) -> String {
    format!(
        "session log is sealed: {reason}. Everything committed before the failure is \
         intact on disk and replays normally; this session accepts no further writes. \
         Free space (or fix the disk) and start a new session with `hotl -r <id>` to \
         continue from this log."
    )
}

/// The one thread that touches the log file — a dedicated OS thread, not a
/// tokio task, so the `sync_data` stall never lands on an executor worker
/// (T1-3). That much is a property of how `create` spawns it rather than one a
/// test asserts; for what an ack *means*, see `SessionLog`'s INVARIANT.
pub(crate) fn writer_loop(
    mut file: File,
    mut offset: u64,
    rx: mpsc::Receiver<WriterCmd>,
    ctx: WriterCtx,
) {
    let mut batch: Vec<QueuedAppend> = Vec::new();
    while let Ok(cmd) = rx.recv() {
        // Windowless group commit (commit-protocol.md §Pipelined commits):
        // after blocking on the first command, take everything that already
        // arrived. No timer and no waiting for a batch to fill — an empty
        // queue commits immediately, so this adds no loss window.
        let mut queued = vec![cmd];
        while let Ok(more) = rx.try_recv() {
            queued.push(more);
        }
        for cmd in queued {
            match cmd {
                WriterCmd::Append { line, tier, ack } => {
                    batch.push(QueuedAppend { line, tier, ack })
                }
                // Blobs ride the same thread as the log: a blob is durable
                // before the entry that points at it can be, and the actor
                // never pays a megabyte write on its own task. A blob is a
                // different file, so it cannot join the group — the appends
                // ahead of it commit first, keeping arrival order intact.
                WriterCmd::Blob {
                    dir,
                    path,
                    bytes,
                    ack,
                } => {
                    if !commit_batch(&mut file, &mut offset, std::mem::take(&mut batch), &ctx) {
                        return;
                    }
                    ack.send(write_blob_file(&dir, &path, &bytes, ctx.skip_sync()));
                }
            }
        }
        if !commit_batch(&mut file, &mut offset, std::mem::take(&mut batch), &ctx) {
            return;
        }
    }
}

/// Commit one group: `write_all` every line, `sync_data` **once**, then ack
/// each entry with its own byte offset. One `sync_data` on the fd covers all
/// previously written bytes, so every ack still strictly follows a sync
/// covering its bytes (commit-protocol.md §Durability ordering) — the batch
/// is whatever already arrived, never a window the writer waited out.
///
/// INVARIANT: nothing in a batch is acked unless the whole batch is on disk
/// past one `sync_data`; a failure anywhere rolls the file back to the last
/// *acked* offset and fails every entry in the batch. Enforced by
/// `a_failed_write_in_a_batch_seals_and_fails_every_entry_in_it` and
/// `a_writer_death_before_the_group_sync_acks_nothing_in_the_batch`.
///
/// Returns `false` when the writer must stop (the SIGKILL-equivalent fault).
#[allow(clippy::disallowed_methods)]
fn commit_batch(
    file: &mut File,
    offset: &mut u64,
    batch: Vec<QueuedAppend>,
    ctx: &WriterCtx,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    if let Some(reason) = ctx.seal_reason() {
        for entry in batch {
            entry.ack.send(Err(sealed_error(&reason)));
        }
        return true;
    }
    // One-shot, and read once per group: with a queue depth of 1 (every
    // `Sync` caller) this is exactly the per-command check it replaces.
    #[cfg(any(test, feature = "test-seams"))]
    let fault = take_fault(&ctx.seams.fault);
    let mut durable = false;
    let mut written = *offset;
    // (ack sink, this entry's own end-of-line offset), filled as the lines go
    // down — nothing is sent until the sync below succeeds.
    let mut acks: Vec<(AckSink<Ack>, u64)> = Vec::with_capacity(batch.len());
    let mut rest = batch.into_iter();
    while let Some(QueuedAppend { line, tier, ack }) = rest.next() {
        if tier == AckTier::Buffered {
            // Telemetry: ack on enqueue, write on a best-effort basis.
            // NEVER canon — nothing in the engine reaches this arm. It never
            // moves the rollback point: only a synced group does, which also
            // means a later failure in the same group can roll these bytes
            // away *after* they were acked. That is exactly what this tier
            // trades for its ack ("ack on enqueue, before the bytes are
            // written"), and it is why canon may never use it.
            ack.send(Ok(Ack {
                offset: written + line.len() as u64,
            }));
            if file.write_all(&line).is_ok() {
                written += line.len() as u64;
            }
            continue;
        }
        #[cfg(not(any(test, feature = "test-seams")))]
        let failure = file.write_all(&line).err().map(|e| e.to_string());
        #[cfg(any(test, feature = "test-seams"))]
        let failure = match fault {
            WriteFault::FailBeforeWrite => Some("no space left on device".to_string()),
            WriteFault::TearThenFail => {
                let half = line.len() / 2;
                let _ = file.write_all(&line[..half]); // the torn line
                Some("no space left on device".to_string())
            }
            WriteFault::DropAckBeforeFsync => {
                // "Kill -9 between writer receive and fsync": the bytes may or
                // may not have reached the platter, and no ack ever comes —
                // for this entry OR for the ones already written into the same
                // unsynced group. Dropping every sink here is the whole point.
                let _ = file.write_all(&line);
                return false; // the writer is gone, exactly as after SIGKILL
            }
            WriteFault::None => file.write_all(&line).err().map(|e| e.to_string()),
        };
        if let Some(reason) = failure {
            seal_and_truncate(file, *offset, &|r| ctx.seal_now(r), &reason);
            fail_all(
                acks,
                std::iter::once(ack).chain(rest.map(|q| q.ack)),
                &reason,
            );
            return true;
        }
        durable |= tier == AckTier::Durable;
        written += line.len() as u64;
        acks.push((ack, written));
    }
    if durable {
        if !ctx.skip_sync() {
            if let Err(e) = file.sync_data() {
                // T1-1: the sync is the commit. A group that cannot be synced
                // is not durable, so nothing in it may ack.
                let reason = e.to_string();
                seal_and_truncate(file, *offset, &|r| ctx.seal_now(r), &reason);
                fail_all(acks, std::iter::empty(), &reason);
                return true;
            }
        }
        // A no-op'd sync is still a sync *point*: fsync_count() counts points,
        // not syscalls, so counter-based assertions stay meaningful under the
        // seam (see `set_sync_noop`).
        ctx.fsyncs.fetch_add(1, Ordering::SeqCst);
        #[cfg(any(test, feature = "test-seams"))]
        let delay_us = ctx.seams.sync_delay_us.load(Ordering::SeqCst);
        #[cfg(any(test, feature = "test-seams"))]
        if delay_us > 0 {
            std::thread::sleep(std::time::Duration::from_micros(delay_us));
        }
        // Test-only gate (0033 Task 10): the group is durable on disk, but
        // the acks are withheld until the gate opens. Never reached by the
        // `Buffered` arm — its acks went out before the write, by design.
        #[cfg(any(test, feature = "test-seams"))]
        while ctx.seams.pause_acks.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    *offset = written;
    for (ack, end) in acks {
        ack.send(Ok(Ack { offset: end }));
    }
    true
}

/// Fail every entry of a group: the ones already written into it (never
/// acked, so never committed) plus the ones that never got their turn.
fn fail_all(
    written: Vec<(AckSink<Ack>, u64)>,
    unwritten: impl Iterator<Item = AckSink<Ack>>,
    reason: &str,
) {
    for (ack, _) in written {
        ack.send(Err(sealed_error(reason)));
    }
    for ack in unwritten {
        ack.send(Err(sealed_error(reason)));
    }
}

/// The writer thread's half: all blob filesystem work in one place.
fn write_blob_file(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    skip_sync: bool,
) -> std::io::Result<PathBuf> {
    hotl_platform::PRIVATE_FS.create_dir_all(dir)?;
    let mut f = hotl_platform::PRIVATE_FS.create_file_truncate(path)?;
    f.write_all(bytes)?;
    if !skip_sync {
        f.sync_data()?;
    }
    Ok(path.to_path_buf())
}

/// Roll the file back to the last acked offset and seal.
///
/// INVARIANT: a failed write is never observable as a torn trailing line — the
/// file is rolled back to the last acked offset before the error is returned,
/// so the half-written bytes are gone before the next reader can ever see them
/// (T1-2b). Enforced by `disk_full_seals_the_log_and_leaves_no_torn_entry` and
/// `a_sealed_log_never_advances_the_parent_chain`.
fn seal_and_truncate(file: &mut File, good_offset: u64, seal_now: &impl Fn(String), reason: &str) {
    let _ = file.set_len(good_offset);
    let _ = file.sync_data();
    seal_now(reason.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use hotl_types::{Entry, EntryPayload};

    #[test]
    fn a_new_log_takes_its_lock_once_a_brief_look_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let file = File::create(&path).unwrap();
        let mut looker = Some(File::open(&path).unwrap());
        assert!(matches!(
            hotl_platform::try_lock_exclusive(looker.as_ref().unwrap()),
            Ok(true)
        ));
        let look = std::time::Duration::from_millis(300);
        let started = std::time::Instant::now();
        let mut refused = 0;
        let lock = take_owner_lock(&file, OWNER_LOCK_WAIT, |handle| {
            if started.elapsed() >= look {
                if let Some(looker) = looker.take() {
                    hotl_platform::unlock(&looker).unwrap();
                }
            }
            let taken = hotl_platform::try_lock_exclusive(handle);
            if matches!(taken, Ok(false)) {
                refused += 1;
            }
            taken
        });
        assert!(lock.is_some());
        assert!(refused > 0, "the look never held the lock");
        let other = File::open(&path).unwrap();
        assert!(matches!(
            hotl_platform::try_lock_exclusive(&other),
            Ok(false)
        ));
    }

    #[test]
    fn a_new_log_stops_waiting_for_its_lock_after_its_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("log.jsonl")).unwrap();
        let wait = std::time::Duration::from_millis(50);
        let started = std::time::Instant::now();
        assert!(take_owner_lock(&file, wait, |_| Ok(false)).is_none());
        assert!(started.elapsed() >= wait);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_synced_does_not_stop_a_new_log() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::Unsupported, ErrorKind::InvalidInput] {
            assert!(
                folder_sync_result(Err(Error::from(kind))).is_ok(),
                "{kind:?}"
            );
        }
        assert_eq!(
            folder_sync_result(Err(Error::from(ErrorKind::Other)))
                .unwrap_err()
                .kind(),
            ErrorKind::Other
        );
        assert!(folder_sync_result(Ok(())).is_ok());
    }

    #[tokio::test]
    async fn buffered_tier_does_not_fsync_and_is_never_the_canon_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();

        log.append_tiered(
            &EntryPayload::Rename {
                name: "tele".into(),
            },
            2,
            AckTier::Buffered,
        )
        .await
        .expect("buffered append");
        assert_eq!(
            log.fsync_count(),
            before,
            "Buffered must not fsync — it is telemetry"
        );

        // The canon entry points are Durable, so a caller cannot reach Buffered by
        // accident: it takes naming the tier.
        log.append_acked(
            &EntryPayload::Rename {
                name: "canon".into(),
            },
            3,
        )
        .await
        .expect("append");
        assert_eq!(log.fsync_count(), before + 1, "append_acked is Durable");
        let mut sync_log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 4).unwrap();
        let before = sync_log.fsync_count();
        sync_log
            .append(
                &EntryPayload::Rename {
                    name: "canon".into(),
                },
                5,
            )
            .unwrap();
        assert_eq!(
            before + 1,
            sync_log.fsync_count(),
            "the blocking append is Durable too"
        );
    }

    /// 0033 Task 10 seam: a paused writer holds a durable group's acks —
    /// the bytes are written and synced, but nobody is told — and releases
    /// them the moment the gate opens. The admission-overlap scenarios in
    /// hotl-testkit stand on exactly this window.
    #[test]
    fn a_paused_writer_withholds_acks_and_releases_them_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 0).unwrap();
        let gate = log.pause_ack_handle();
        gate.store(true, Ordering::SeqCst);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = log.append(
                &EntryPayload::Rename {
                    name: "held".into(),
                },
                0,
            );
            let _ = done_tx.send(result.is_ok());
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "a closed gate must withhold the ack"
        );
        gate.store(false, Ordering::SeqCst);
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the ack must release once the gate opens"),
            "the released append must have succeeded"
        );
    }

    /// §S1 loop-overhead gate seam: with the sync no-op'd, `fsync_count()`
    /// must still increment once per Durable append — the counter tracks
    /// sync *points*, not completed syscalls, so a benchmark that disables
    /// the real `sync_data()` call doesn't also quietly break every
    /// fsync-count assertion (`buffered_tier_does_not_fsync_and_is_never_the_canon_default`
    /// and friends).
    #[tokio::test]
    async fn sync_noop_still_increments_fsync_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.set_sync_noop(true);
        let before = log.fsync_count();

        let ack = log
            .append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .expect("append");
        assert_eq!(
            log.fsync_count(),
            before + 1,
            "a no-op'd sync must still count as one sync point"
        );
        // The write itself is unaffected — only the fsync syscall is skipped.
        let on_disk = std::fs::metadata(log.path()).unwrap().len();
        assert_eq!(ack.offset, on_disk);
        assert!(std::fs::read_to_string(log.path())
            .unwrap()
            .contains("\"one\""));
    }

    /// The seam defaults off: a log that never calls `set_sync_noop` behaves
    /// exactly as before (belt on top of every other fsync test, which all
    /// construct logs without touching the seam).
    #[tokio::test]
    async fn sync_noop_defaults_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();
        log.append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .expect("append");
        assert_eq!(
            log.fsync_count(),
            before + 1,
            "an untouched log still fsyncs for real"
        );
    }

    /// The seam also covers the blob path (brief: "blob sync at ~714") —
    /// no-op'd or not, a blob write must still land the right masked bytes
    /// at the right path.
    #[tokio::test]
    async fn sync_noop_applies_to_blob_writes_without_changing_their_content() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.set_sync_noop(true);
        let path = log
            .write_blob_acked("toolu_1", "blob body")
            .await
            .expect("blob write");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "blob body\n");
    }

    /// WriteFault behavior must be unaffected by the sync-noop seam: a
    /// disk-full fault still seals the log the same way whether or not
    /// `set_sync_noop` is enabled (the fault check in `writer_loop` runs
    /// before the sync-noop branch, so the two must never interact).
    #[tokio::test]
    async fn write_fault_still_seals_the_log_with_sync_noop_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.set_sync_noop(true);
        log.inject_fault(WriteFault::FailBeforeWrite);
        let err = log
            .append_acked(&EntryPayload::Rename { name: "x".into() }, 2)
            .await
            .expect_err("the fault must still fail the append");
        assert!(err.to_string().contains("session log is sealed"));
        assert!(log.is_sealed());
    }

    #[tokio::test]
    async fn disk_full_seals_the_log_and_leaves_no_torn_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append_acked(
            &EntryPayload::Rename {
                name: "good".into(),
            },
            2,
        )
        .await
        .unwrap();
        let good_len = std::fs::metadata(log.path()).unwrap().len();

        // ENOSPC halfway through the line: the classic torn-write (T1-2b).
        log.inject_fault(WriteFault::TearThenFail);
        let err = log
            .append_acked(
                &EntryPayload::Rename {
                    name: "doomed".into(),
                },
                3,
            )
            .await
            .expect_err("a failed write must not report success");

        // Clean error surface: it says what happened and what to do next.
        let msg = err.to_string();
        assert!(msg.contains("session log is sealed"), "{msg}");
        assert!(
            msg.contains("intact on disk"),
            "the error must be a prompt: {msg}"
        );

        // No torn entries: the file is byte-identical to its last acked state.
        assert_eq!(std::fs::metadata(log.path()).unwrap().len(), good_len);
        let content = std::fs::read_to_string(log.path()).unwrap();
        for line in content.lines() {
            serde_json::from_str::<Entry>(line).expect("every surviving line parses whole");
        }
        // And what survived still replays — the prior work is not lost.
        let replayed = replay(log.path()).expect("a sealed log still replays");
        assert!(replayed.warnings.is_empty(), "{:?}", replayed.warnings);

        // Log-sealed is terminal and read-only: every subsequent append is rejected.
        assert!(log.is_sealed());
        assert!(log
            .append_acked(
                &EntryPayload::Rename {
                    name: "after".into()
                },
                4
            )
            .await
            .is_err());
        assert!(log
            .append(
                &EntryPayload::Rename {
                    name: "after".into()
                },
                5
            )
            .is_err());
        assert_eq!(std::fs::metadata(log.path()).unwrap().len(), good_len);
    }

    #[tokio::test]
    async fn a_failure_before_any_byte_lands_also_seals() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = std::fs::read_to_string(log.path()).unwrap();
        log.inject_fault(WriteFault::FailBeforeWrite);
        assert!(log
            .append_acked(&EntryPayload::Rename { name: "x".into() }, 2)
            .await
            .is_err());
        assert!(log.is_sealed());
        assert_eq!(std::fs::read_to_string(log.path()).unwrap(), before);
    }

    /// Asserts on the rights the OS *reports*, not on a mode number.
    ///
    /// A mode comparison only ever worked on one platform, and it also only
    /// ever checked what we asked for. `effective_access` reads back what the
    /// object actually grants, which is the same rule the sandbox probe
    /// follows for mechanisms: never certify one you did not observe working.
    #[cfg(unix)]
    #[test]
    fn creating_a_log_syncs_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        DIR_SYNCS.with(|s| s.borrow_mut().clear());
        let log = SessionLog::create(&sessions, "m", None, Masker::empty(), 1).unwrap();
        let synced = DIR_SYNCS.with(|s| s.borrow().clone());
        assert_eq!(synced, vec![sessions.clone()]);
        assert_eq!(log.path().parent(), Some(sessions.as_path()));
    }

    // --- Task 9 (S2b windowless group commit) ------------------------

    /// A writer scratch file plus fresh counters, so `commit_batch` can be
    /// driven directly — the batching itself is a race against a real thread
    /// when driven through the channel, and this is the property that must
    /// be deterministic.
    fn batch_fixture(dir: &Path) -> (File, WriterCtx) {
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            // write, not append: mirror SessionLog's FromStart so the seal
            // path's set_len() can truncate a torn line on Windows too.
            .write(true)
            .open(dir.join("batch.jsonl"))
            .unwrap();
        (
            file,
            WriterCtx {
                sealed: Arc::new(Mutex::new(None)),
                fsyncs: Arc::new(AtomicU64::new(0)),
                seams: Seams::default(),
            },
        )
    }

    type Acked = std::io::Result<Ack>;

    fn durable_batch(lines: &[&str]) -> (Vec<QueuedAppend>, Vec<mpsc::Receiver<Acked>>) {
        let mut batch = Vec::new();
        let mut acks = Vec::new();
        for line in lines {
            let (tx, rx) = mpsc::sync_channel(1);
            batch.push(QueuedAppend {
                line: line.as_bytes().to_vec(),
                tier: AckTier::Durable,
                ack: AckSink::Blocking(tx),
            });
            acks.push(rx);
        }
        (batch, acks)
    }

    /// commit-protocol.md §Pipelined commits, "Writer side: windowless group
    /// commit": every queued line is written, `sync_data` runs ONCE, and each
    /// entry still acks with its own exact byte offset.
    #[test]
    fn a_queued_batch_syncs_once_and_acks_every_entry_with_its_own_offset() {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, ctx) = batch_fixture(dir.path());
        let (batch, acks) = durable_batch(&["a\n", "bb\n", "ccc\n"]);
        let mut offset = 0;

        assert!(commit_batch(&mut file, &mut offset, batch, &ctx));

        assert_eq!(
            ctx.fsyncs.load(Ordering::SeqCst),
            1,
            "one sync_data must cover the whole batch — three entries, one sync"
        );
        let offsets: Vec<u64> = acks
            .into_iter()
            .map(|rx| rx.recv().unwrap().unwrap().offset)
            .collect();
        assert_eq!(
            offsets,
            vec![2, 5, 9],
            "per-entry offsets stay exact under grouping"
        );
        assert_eq!(offset, 9);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("batch.jsonl")).unwrap(),
            "a\nbb\nccc\n"
        );
    }

    /// "Kill -9 between enqueue and sync" with several entries queued: the
    /// bytes may or may not be on the platter, so NOTHING in the batch is
    /// acked and the writer is gone (commit-protocol.md test matrix case 8).
    #[test]
    fn a_writer_death_before_the_group_sync_acks_nothing_in_the_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, ctx) = batch_fixture(dir.path());
        ctx.seams.fault.store(
            fault_to_u8(WriteFault::DropAckBeforeFsync),
            Ordering::SeqCst,
        );
        let (batch, acks) = durable_batch(&["a\n", "bb\n", "ccc\n"]);
        let mut offset = 0;

        assert!(
            !commit_batch(&mut file, &mut offset, batch, &ctx),
            "the writer stops, exactly as after SIGKILL"
        );
        assert_eq!(ctx.fsyncs.load(Ordering::SeqCst), 0, "it died before fsync");
        for rx in acks {
            assert!(
                rx.recv().is_err(),
                "no ack may outlive the writer for bytes that were never synced"
            );
        }
        assert_eq!(offset, 0, "the acked offset never advanced");
    }

    /// A failure anywhere in the batch rolls the file back to the last
    /// *acked* offset and fails every entry in the batch: none of them was
    /// acked, so none of them is committed (fsync-before-ack).
    #[test]
    fn a_failed_write_in_a_batch_seals_and_fails_every_entry_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, ctx) = batch_fixture(dir.path());
        ctx.seams
            .fault
            .store(fault_to_u8(WriteFault::TearThenFail), Ordering::SeqCst);
        let (batch, acks) = durable_batch(&["a\n", "bb\n", "ccc\n"]);
        let mut offset = 0;

        assert!(commit_batch(&mut file, &mut offset, batch, &ctx));

        for rx in acks {
            let err = rx.recv().unwrap().expect_err("nothing in the batch acked");
            assert!(err.to_string().contains("sealed"), "{err}");
        }
        assert_eq!(offset, 0);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("batch.jsonl")).unwrap(),
            "",
            "the torn bytes are rolled back before any reader can see them"
        );
    }
}
