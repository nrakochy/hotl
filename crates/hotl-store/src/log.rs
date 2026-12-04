use std::fs::File;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-seams"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use bytes::Bytes;
use hotl_platform::PrivateFs as _;
use hotl_types::{new_ulid, EntryPayload, SessionHeader, FORMAT_VERSION};

use crate::payload::{mask_json, serialize_payload, splice_onto, PreparedPayload};
use crate::writer::{
    create_owner_lock, sealed_message, sync_folder, writer_loop, AckSink, WriterCmd, WriterCtx,
};
#[cfg(any(test, feature = "test-seams"))]
use crate::writer::{fault_to_u8, Seams, WriteFault};
use crate::Masker;

/// How durable an append must be before the writer acks it
/// (commit-protocol.md §Durability ordering, step 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckTier {
    /// `sync_data()` completes before the ack. The only tier canon may use.
    Durable,
    /// The bytes reached the kernel; ack without fsync. Survives a process
    /// crash, not a power loss.
    FlushAndAck,
    /// Ack on enqueue, before the bytes are written. UI telemetry ONLY —
    /// never canon.
    ///
    /// INVARIANT: reaching this tier takes naming it; both canon entry points
    /// (`append`, `append_acked`) are `Durable`. Enforced by
    /// `buffered_tier_does_not_fsync_and_is_never_the_canon_default`.
    Buffered,
}

/// What the writer acks with: the log byte offset just past the entry
/// ("Writer fsyncs, acks with the byte offset").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack {
    pub offset: u64,
}

/// An entry minted, spliced and handed to the writer, whose durability is
/// still outstanding (commit-protocol.md §Pipelined commits). `id` is known
/// eagerly — the mint happens before the write — so a proposer knows its own
/// identity without waiting for durability; `ack` is the one place that
/// entry's fate is ever reported.
///
/// INVARIANT: nothing derived from this entry may advance a projection until
/// `ack` resolves `Ok`. Enforced at the engine level by
/// `a_writer_death_before_fsync_never_leaves_the_projection_ahead_of_the_log`
/// and its pipelined twin.
pub struct Forwarded {
    pub id: String,
    pub ack: tokio::sync::oneshot::Receiver<std::io::Result<Ack>>,
}

/// Handle in front of the session's writer thread. The handle mints ids,
/// chains `parent_id`, serializes and masks; the writer owns the `File` and
/// is the only thing that touches it.
///
/// INVARIANT: an ack means the bytes are on disk past `sync_data()`.
/// Enforced by `durable_append_fsyncs_before_it_acks`.
pub struct SessionLog {
    tx: mpsc::Sender<WriterCmd>,
    writer: Option<std::thread::JoinHandle<()>>,
    path: PathBuf,
    /// `Arc`-wrapped so the actor's `SharedDeps` (hotl-engine) can hold a
    /// cheap clone of the same masker the log itself uses for the inline
    /// path — one masking policy, two callers (commit-protocol.md §Proposal
    /// payloads). See [`SessionLog::masker_handle`].
    masker: Arc<Masker>,
    last_id: Option<String>,
    /// `Some(reason)` = log-sealed: read-only, every further append is a
    /// terminal error (commit-protocol.md §Durability ordering).
    sealed: Arc<Mutex<Option<String>>>,
    fsyncs: Arc<AtomicU64>,
    #[cfg(any(test, feature = "test-seams"))]
    seams: Seams,
    pub session_id: String,
    _lock: Option<File>,
    /// Set by `create_ephemeral`: the log's own temp dir, removed after the
    /// writer joins (`Drop` joins first; this field drops last).
    _dir: Option<tempfile::TempDir>,
}

#[derive(Debug)]
pub enum AppendError {
    Sealed { reason: String },
    WriterGone,
    Serialize { detail: String },
}

const WRITER_GONE: &str = "the log writer stopped before the entry was committed";

impl std::fmt::Display for AppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppendError::Sealed { reason } => f.write_str(&sealed_message(reason)),
            AppendError::WriterGone => f.write_str(&sealed_message(WRITER_GONE)),
            AppendError::Serialize { detail } => f.write_str(detail),
        }
    }
}

impl std::error::Error for AppendError {}

impl From<AppendError> for std::io::Error {
    fn from(error: AppendError) -> Self {
        std::io::Error::other(error)
    }
}

/// Who a new session descends from, and *how far*. The pair is one value
/// because the two halves are never independently correct: an id without a
/// tip means "replay whatever the parent contains whenever you next read it",
/// which is only sound for a parent that is already dead.
///
/// `tip_entry_id: None` = uncapped ancestor replay (the pre-pin behavior);
/// pass it only for a parent no live session is still appending to.
pub struct ParentRef {
    pub session_id: String,
    /// The parent's newest entry at fork time. Ancestor replay stops after it.
    pub tip_entry_id: Option<String>,
    pub inherited_items: Option<u64>,
}

impl ParentRef {
    /// Lineage with no horizon — what every log written before the pin existed
    /// carries. Test-only: production callers know their parent's tip and must
    /// pass it, because a parent whose session is still live will otherwise
    /// rewrite this session's history out from under it.
    #[cfg(test)]
    pub(crate) fn unpinned(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            tip_entry_id: None,
            inherited_items: None,
        }
    }
}

/// Blob ceiling. A tool result already over this is unreadable to a model;
/// the blob is an escape hatch for the log, not an archive.
const BLOB_MAX_BYTES: usize = 8 * 1024 * 1024;

/// FNV-1a over the *raw* id. Not cryptographic — it only has to make two ids
/// that sanitize alike land on different files (T3-17).
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Blob filename for a provider-generated tool-use id.
///
/// INVARIANT: distinct ids always map to distinct filenames, and the same id
/// always maps to the same one. Enforced by
/// `blob_names_never_collide_after_sanitization`.
fn blob_file_name(tool_use_id: &str) -> String {
    let safe: String = tool_use_id
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .take(96) // keep well inside every filesystem's NAME_MAX
        .collect();
    if !safe.is_empty() && safe.len() == tool_use_id.len() {
        // Nothing was stripped and nothing was clamped: the name is already
        // one-to-one, so keep it plain and greppable.
        return format!("{safe}.txt");
    }
    let stem = if safe.is_empty() { "blob" } else { &safe };
    format!("{stem}-{:016x}.txt", fnv1a64(tool_use_id.as_bytes()))
}

impl SessionLog {
    /// Create `<dir>/<ulid>.jsonl` and write the header entry.
    pub fn create(
        dir: &Path,
        model: &str,
        parent: Option<ParentRef>,
        masker: Masker,
        now_ms: u64,
    ) -> std::io::Result<Self> {
        // INVARIANT: the session log, its blobs, and both containing directories
        // are owner-only — the transcript is the most sensitive artifact hotl
        // writes (the whole conversation, every tool result, every file read).
        // Enforced by `log_and_dirs_are_owner_only`.
        // Note: `mode` applies to directories this call *creates*; a pre-existing
        // `sessions/` keeps whatever mode it already had.
        hotl_platform::PRIVATE_FS.create_dir_all(dir)?;
        let session_id = new_ulid();
        let path = dir.join(format!("{session_id}.jsonl"));
        // FromStart, not Append: a fresh, single-writer, never-reopened log
        // written strictly sequentially — append semantics add nothing here. And
        // on Windows an append handle lacks FILE_WRITE_DATA, so the seal path's
        // set_len() truncation of a torn line fails silently; FromStart can
        // truncate on both platforms. (See seal_and_truncate.)
        let file =
            hotl_platform::PRIVATE_FS.create_file_new(&path, hotl_platform::Writes::FromStart)?;
        if let Err(e) = sync_folder(dir) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        let lock = create_owner_lock(&file);
        let offset = file.metadata()?.len();
        let (tx, rx) = mpsc::channel::<WriterCmd>();
        let sealed = Arc::new(Mutex::new(None));
        let fsyncs = Arc::new(AtomicU64::new(0));
        #[cfg(any(test, feature = "test-seams"))]
        let seams = Seams::default();
        let ctx = WriterCtx {
            sealed: Arc::clone(&sealed),
            fsyncs: Arc::clone(&fsyncs),
            #[cfg(any(test, feature = "test-seams"))]
            seams: seams.clone(),
        };
        let writer = std::thread::Builder::new()
            .name(format!("hotl-log-{session_id}"))
            .spawn(move || writer_loop(file, offset, rx, ctx))?;
        let mut log = Self {
            tx,
            writer: Some(writer),
            path,
            masker: Arc::new(masker),
            last_id: None,
            sealed,
            fsyncs,
            #[cfg(any(test, feature = "test-seams"))]
            seams,
            session_id: session_id.clone(),
            _lock: lock,
            _dir: None,
        };
        let (parent_session_id, parent_tip_entry_id, inherited_items) = match parent {
            Some(ParentRef {
                session_id,
                tip_entry_id,
                inherited_items,
            }) => (Some(session_id), tip_entry_id, inherited_items),
            None => (None, None, None),
        };
        log.append(
            &EntryPayload::Header {
                header: SessionHeader {
                    format_version: FORMAT_VERSION,
                    session_id,
                    parent_session_id,
                    parent_tip_entry_id,
                    inherited_items,
                    model: model.to_string(),
                    created_at_ms: now_ms,
                },
            },
            now_ms,
        )?;
        Ok(log)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A log that keeps no session: it lives in its own owner-only temp dir
    /// and takes the dir, its blobs and any sibling logs with it on drop.
    /// Everything that reads the file during the run (recall, eviction, a
    /// child's seed, replay) works unchanged until then.
    pub fn create_ephemeral(
        model: &str,
        parent: Option<ParentRef>,
        masker: Masker,
        now_ms: u64,
    ) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("hotl-ephemeral-")
            .tempdir()?;
        // tempdir() follows the umask; `create` makes this one owner-only.
        let mut log = Self::create(&dir.path().join("sessions"), model, parent, masker, now_ms)?;

        log._dir = Some(dir);
        Ok(log)
    }

    /// The directory the log lives in — what `replay_chain` and a child
    /// builder take.
    pub fn dir(&self) -> &Path {
        self.path
            .parent()
            .expect("a session log always lives in a directory")
    }

    /// A cheap clone of the log's own masker — the handle turn-side proposal
    /// build (hotl-engine's `SharedDeps`) uses to call [`prepare_payload`]
    /// with the exact same rules the inline path masks with
    /// (commit-protocol.md §Proposal payloads: "there is no second masking
    /// policy — only a second, cheap, caller").
    pub fn masker_handle(&self) -> Arc<Masker> {
        Arc::clone(&self.masker)
    }

    /// The dir, path and masked-and-capped bytes for one blob write. Shared by
    /// both entry points so they can never produce different files.
    fn blob_request(&self, tool_use_id: &str, content: &str) -> (PathBuf, PathBuf, Vec<u8>) {
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session");
        let dir = self.path.with_file_name(format!("{stem}.blobs"));
        let path = dir.join(blob_file_name(tool_use_id));
        let mut masked = self.masker.apply(content);
        if masked.len() > BLOB_MAX_BYTES {
            let cut = hotl_types::text::clip_bytes(&masked, BLOB_MAX_BYTES).len();
            masked.truncate(cut);
            masked.push_str(
                "\n[truncated: the tool result exceeded the 8MiB blob cap; \
                 re-run the tool with a narrower query to see the rest]\n",
            );
        } else if !masked.ends_with('\n') {
            masked.push('\n');
        }
        (dir, path, masked.into_bytes())
    }

    /// Write an oversized tool result to a masked blob beside the log.
    /// Path: `<log stem>.blobs/<sanitized id>[-<hash>].txt`, 0600 in a 0700
    /// dir, created on first use. Blocking, for callers outside the actor; the
    /// write itself still runs on the writer thread. Returns the blob path.
    ///
    /// INVARIANT: the store owns masking, so a secret in the result never
    /// lands unmasked even in the blob. Enforced by
    /// `blob_is_masked_and_beside_the_log`.
    #[cfg(test)]
    pub fn write_blob(&self, tool_use_id: &str, content: &str) -> std::io::Result<PathBuf> {
        let (dir, path, bytes) = self.blob_request(tool_use_id, content);
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(WriterCmd::Blob {
                dir,
                path,
                bytes,
                ack: AckSink::Blocking(tx),
            })
            .map_err(|_| self.writer_gone())?;
        rx.recv().map_err(|_| self.writer_gone())?
    }

    /// The actor's path: same blob, awaited rather than blocked on. The write
    /// runs on the log's writer thread — a megabyte blob must not stall the
    /// actor task (T1-3).
    pub async fn write_blob_acked(
        &self,
        tool_use_id: &str,
        content: &str,
    ) -> std::io::Result<PathBuf> {
        let (dir, path, bytes) = self.blob_request(tool_use_id, content);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(WriterCmd::Blob {
                dir,
                path,
                bytes,
                ack: AckSink::Async(tx),
            })
            .map_err(|_| self.writer_gone())?;
        rx.await.map_err(|_| self.writer_gone())?
    }

    /// Build the masked, newline-terminated line for `payload` and mint its id.
    /// The chain lives here (single sender, FIFO channel), so the writer never
    /// needs to know about ids.
    fn build_line(
        &mut self,
        payload: &EntryPayload,
        now_ms: u64,
    ) -> Result<(String, Vec<u8>), AppendError> {
        let json = serialize_payload(payload).map_err(|e| AppendError::Serialize {
            detail: format!("serialize entry: {e}"),
        })?;
        let masked = mask_json(&self.masker, json);
        splice_onto(self.last_id.as_deref(), masked.as_bytes(), now_ms)
    }

    /// Append one entry (chained via parent_id), masked, durable. Blocking,
    /// for the bootstrap callers that run before the actor exists
    /// (`hotl/src/agent.rs`). Same `Durable` tier as the actor's path; it
    /// blocks this thread on the writer's ack instead of awaiting it. Takes
    /// the payload by reference — the entry only ever needs a serialized view.
    pub fn append(&mut self, payload: &EntryPayload, now_ms: u64) -> Result<String, AppendError> {
        self.ensure_open()?;
        let (id, bytes) = self.build_line(payload, now_ms)?;
        self.commit_blocking(bytes)?;
        self.last_id = Some(id.clone());
        Ok(id)
    }

    pub fn append_all(
        &mut self,
        payloads: &[EntryPayload],
        now_ms: u64,
    ) -> Result<Vec<String>, AppendError> {
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_open()?;
        let previous = self.last_id.clone();
        let mut ids = Vec::with_capacity(payloads.len());
        let mut bytes = Vec::new();
        for payload in payloads {
            match self.build_line(payload, now_ms) {
                Ok((id, line)) => {
                    bytes.extend_from_slice(&line);
                    self.last_id = Some(id.clone());
                    ids.push(id);
                }
                Err(e) => {
                    self.last_id = previous;
                    return Err(e);
                }
            }
        }
        if let Err(e) = self.commit_blocking(bytes) {
            self.last_id = previous;
            return Err(e);
        }
        Ok(ids)
    }

    /// The actor's path: "Actor forwards to the writer at an acking tier …
    /// Writer fsyncs, acks with the byte offset" (commit-protocol.md).
    /// The caller advances its projection only after this resolves `Ok`.
    pub async fn append_acked(
        &mut self,
        payload: &EntryPayload,
        now_ms: u64,
    ) -> Result<Ack, AppendError> {
        self.append_tiered(payload, now_ms, AckTier::Durable).await
    }

    pub async fn append_tiered(
        &mut self,
        payload: &EntryPayload,
        now_ms: u64,
        tier: AckTier,
    ) -> Result<Ack, AppendError> {
        self.ensure_open()?;
        let (id, bytes) = self.build_line(payload, now_ms)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send_line(bytes, tier, AckSink::Async(tx))?;
        let ack = rx
            .await
            .map_err(|_| self.writer_gone())?
            .map_err(|e| self.writer_failed(e))?;
        // Only a committed entry advances the chain: a sealed log must not
        // leave `last_id` pointing at a line that was truncated away.
        self.last_id = Some(id);
        Ok(ack)
    }

    fn splice_prepared(
        &mut self,
        payload_bytes: &Bytes,
        now_ms: u64,
    ) -> Result<(String, Vec<u8>), AppendError> {
        splice_onto(self.last_id.as_deref(), payload_bytes, now_ms)
    }

    /// The actor's path for a proposal already serialized and masked by its
    /// proposer (commit-protocol.md §Proposal payloads): mint the id, splice
    /// the envelope, forward to the writer at the `Durable` tier — no
    /// serialization, no masking here. `rules_epoch` staleness is the
    /// caller's business (hotl-engine's `SharedDeps` owns the epoch); this
    /// method trusts it was already checked.
    pub async fn append_prepared(
        &mut self,
        prepared: PreparedPayload,
        now_ms: u64,
    ) -> Result<Ack, AppendError> {
        let previous = self.last_id.clone();
        let forwarded = self.forward_prepared(prepared, now_ms)?;
        let acked = match forwarded.ack.await {
            Ok(result) => result.map_err(|e| self.writer_failed(e)),
            Err(_) => Err(self.writer_gone()),
        };
        if acked.is_err() {
            // The `Sync` caller's chain must not advance past a line the
            // writer rolled back (T1-2b) — `forward_prepared` advanced it
            // eagerly for the pipelined caller, who has no such choice.
            self.last_id = previous;
        }
        acked
    }

    /// Mint, splice and forward WITHOUT awaiting the ack — the `Pipelined`
    /// half of commit-protocol.md §Pipelined commits. The queued leaf
    /// (`last_id`) advances at mint, not at ack: "the queued leaf is the id
    /// of the last entry the actor has minted … and it is what the next mint
    /// parents onto" (§Ordering authority). The caller owns the returned ack
    /// channel and MUST NOT advance any projection before it resolves `Ok`.
    pub fn forward_prepared(
        &mut self,
        prepared: PreparedPayload,
        now_ms: u64,
    ) -> Result<Forwarded, AppendError> {
        self.ensure_open()?;
        let (id, bytes) = self.splice_prepared(prepared.bytes(), now_ms)?;
        self.forward_line(id, bytes)
    }

    /// Forward a **causal group** — several entries that are one causal event
    /// (commit-protocol.md §Causal groups): the ids are minted and chained
    /// parent→child *inside* the group, their lines are concatenated into
    /// **one** writer message (so: one `write_all`, one `sync_data`, one
    /// ack), and the returned [`Forwarded`] bears the group's **last** entry
    /// id — the ticket a proposer holds. The projection applies the whole
    /// group or none of it, which is exactly what one ack for one message
    /// gives: a torn write rolls the whole run back (see
    /// `a_failed_group_write_leaves_no_entry_of_it_on_disk`).
    ///
    /// An empty group is a caller bug, not a no-op commit: it would have to
    /// return an ack for bytes that do not exist.
    pub fn forward_group(
        &mut self,
        group: Vec<PreparedPayload>,
        now_ms: u64,
    ) -> Result<Forwarded, AppendError> {
        if group.is_empty() {
            return Err(AppendError::Serialize {
                detail: "an entry group cannot be empty".to_string(),
            });
        }
        self.ensure_open()?;
        // The chain is built against a local parent and only committed to
        // `last_id` by `forward_line` below, so a mid-group splice failure
        // leaves the queued leaf exactly where it was.
        let mut parent = self.last_id.clone();
        let mut bytes = Vec::new();
        for prepared in &group {
            let (id, line) = splice_onto(parent.as_deref(), prepared.bytes(), now_ms)?;
            bytes.extend_from_slice(&line);
            parent = Some(id);
        }
        let last = parent.expect("a non-empty group always mints a last id");
        self.forward_line(last, bytes)
    }

    fn forward_line(&mut self, id: String, bytes: Vec<u8>) -> Result<Forwarded, AppendError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.send_line(bytes, AckTier::Durable, AckSink::Async(tx))?;
        self.last_id = Some(id.clone());
        Ok(Forwarded { id, ack: rx })
    }

    fn ensure_open(&self) -> Result<(), AppendError> {
        match self.seal_reason() {
            Some(reason) => Err(AppendError::Sealed { reason }),
            None => Ok(()),
        }
    }

    fn send_line(
        &self,
        line: Vec<u8>,
        tier: AckTier,
        ack: AckSink<Ack>,
    ) -> Result<(), AppendError> {
        self.tx
            .send(WriterCmd::Append { line, tier, ack })
            .map_err(|_| self.writer_gone())
    }

    fn commit_blocking(&self, line: Vec<u8>) -> Result<Ack, AppendError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_line(line, AckTier::Durable, AckSink::Blocking(tx))?;
        rx.recv()
            .map_err(|_| self.writer_gone())?
            .map_err(|e| self.writer_failed(e))
    }

    fn writer_failed(&self, error: std::io::Error) -> AppendError {
        AppendError::Sealed {
            reason: self.seal_reason().unwrap_or_else(|| error.to_string()),
        }
    }

    /// The writer thread is gone (it panicked, or it died mid-commit). Same
    /// terminal shape as any other seal, so callers have one failure mode.
    fn writer_gone(&self) -> AppendError {
        *self
            .sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(WRITER_GONE.to_string());
        AppendError::WriterGone
    }

    /// The **queued leaf**: the id of the last entry this handle minted
    /// (commit-protocol.md §Ordering authority). For a `Sync` caller — the
    /// only one that reads this — it is also the durable leaf, since the
    /// chain only advances on a committed entry.
    pub fn last_id(&self) -> Option<&str> {
        self.last_id.as_deref()
    }

    #[cfg(test)]
    pub fn is_sealed(&self) -> bool {
        self.seal_reason().is_some()
    }

    pub fn seal_reason(&self) -> Option<String> {
        self.sealed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// How many `sync_data()` calls the writer has completed. Test
    /// observability: T1-1 existed partly because nothing could assert an
    /// fsync had happened.
    ///
    /// One per **group commit**, not per entry: under pipelining a queue
    /// depth > 1 collapses into a single sync covering every line in it
    /// (§Pipelined commits). A depth-1 queue — every `Sync` caller — still
    /// counts exactly one per Durable append, which is what every existing
    /// assertion here relies on.
    pub fn fsync_count(&self) -> u64 {
        self.fsyncs.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn inject_fault(&self, fault: WriteFault) {
        self.seams.fault.store(fault_to_u8(fault), Ordering::SeqCst);
    }

    /// Test-only: a detachable arm for [`SessionLog::inject_fault`]. The
    /// crash cases that matter under pipelining land *mid-session*, after
    /// the log has moved into a `SessionDeps`, so the arm has to be taken
    /// while the handle is still in hand.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn fault_injector(&self) -> impl Fn(WriteFault) + Send + Sync + 'static {
        let fault = Arc::clone(&self.seams.fault);
        move |f| fault.store(fault_to_u8(f), Ordering::SeqCst)
    }

    /// Test-only: the live `sync_data()` counter, detachable for the same
    /// reason [`SessionLog::fault_injector`] is — a golden scenario asserts
    /// on it after the log has moved into a session.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn fsync_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.fsyncs)
    }

    /// Test-only: skip the writer's `sync_data()` syscall (both the durable
    /// append path and the blob path) while leaving everything else — the
    /// write itself, the ack, and production control flow — byte-for-byte
    /// unchanged. Isolates the §S1 loop-overhead gate from real disk sync
    /// latency without making the gate meaningless: `fsync_count()` still
    /// increments once per sync *point* even when it's a no-op, so
    /// fsync-count assertions stay valid whether or not this is enabled.
    /// Defaults off; production code never calls this.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn set_sync_noop(&self, enabled: bool) {
        self.seams.sync_noop.store(enabled, Ordering::SeqCst);
    }

    /// Test-only (0033 Task 10): a gate the writer holds *after* a durable
    /// group's write+sync but *before* sending its acks — never on the
    /// `Buffered` arm, whose acks precede the write by design. While closed,
    /// forwarded entries are durable on disk but nobody has been told;
    /// exactly the window a speculative admission dispatch must overlap.
    /// Detachable for the same reason [`SessionLog::fsync_counter`] is.
    /// Defaults open; production code never calls this.
    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn pause_ack_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.seams.pause_acks)
    }

    #[cfg(any(test, feature = "test-seams"))]
    #[doc(hidden)]
    pub fn sync_delay_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.seams.sync_delay_us)
    }
}

impl Drop for SessionLog {
    fn drop(&mut self) {
        // Close the channel first, then join: the writer's `recv` returns and
        // the loop exits, so this never blocks on an idle writer.
        let (tx, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.tx, tx));
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::sealed_error;
    use crate::*;
    use hotl_types::{Entry, Item};

    #[test]
    fn fnv1a64_matches_the_published_test_values() {
        for (input, want) in [
            (&b""[..], 0xcbf2_9ce4_8422_2325_u64),
            (b"a", 0xaf63_dc4c_8601_ec8c),
            (b"foobar", 0x8594_4171_f739_67e8),
        ] {
            assert_eq!(fnv1a64(input), want, "{input:?}");
        }
    }

    #[test]
    fn log_appends_chain_and_masks_secrets() {
        // A "secret" that will appear in a tool result.
        let masker =
            Masker::from_vars([("HOTL_TEST_API_KEY".into(), "sk-super-secret-12345".into())]);
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "test-model", None, masker, 1000).unwrap();

        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: "here is the key: sk-super-secret-12345".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            1001,
        )
        .unwrap();

        let content = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            !content.contains("sk-super-secret-12345"),
            "secret leaked into the log"
        );
        assert!(content.contains("«masked:HOTL_TEST_API_KEY»"));

        // Entries chain: line 2's parent is line 1's id.
        let lines: Vec<Entry> = content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(matches!(lines[0].payload, EntryPayload::Header { .. }));
        assert_eq!(lines[1].parent_id.as_ref(), Some(&lines[0].id));
    }

    #[test]
    fn masks_secrets_with_json_special_chars() {
        // A secret with a quote and a backslash: it serializes escaped in the
        // log line, so raw-substring masking used to miss it (H-05).
        let masker = Masker::from_vars([("HOTL_TEST_TOKEN".into(), r#"p@ss"w0rd\x"#.into())]);
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: r#"key is p@ss"w0rd\x"#.into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            2,
        )
        .unwrap();
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            !content.contains(r#"p@ss\"w0rd\\x"#),
            "escaped secret leaked"
        );
        assert!(!content.contains("w0rd"), "secret body leaked in any form");
        assert!(content.contains("«masked:HOTL_TEST_TOKEN»"));
    }

    #[test]
    fn blob_is_masked_and_beside_the_log() {
        let masker = Masker::from_vars([("HOTL_BLOB_SECRET".into(), "sk-topsecret-value".into())]);
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        let p = log
            .write_blob("toolu_1", "before sk-topsecret-value after")
            .unwrap();
        let on_disk = std::fs::read_to_string(&p).unwrap();
        assert!(
            !on_disk.contains("sk-topsecret-value"),
            "secret leaked into the blob"
        );
        assert!(on_disk.contains("«masked:HOTL_BLOB_SECRET»"));
        assert!(p.parent().unwrap().to_string_lossy().ends_with(".blobs"));
    }

    #[tokio::test]
    async fn durable_append_fsyncs_before_it_acks() {
        let dir = tempfile::tempdir().unwrap();
        // `create` writes the header through the same path: 1 fsync already.
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        assert_eq!(
            log.fsync_count(),
            1,
            "the header must be durable before create returns"
        );

        let ack = log
            .append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .expect("append");
        assert_eq!(
            log.fsync_count(),
            2,
            "every Durable append fsyncs exactly once"
        );

        // "acks with the byte offset": the ack names the end of the file on disk.
        let on_disk = std::fs::metadata(log.path()).unwrap().len();
        assert_eq!(
            ack.offset, on_disk,
            "ack offset must be the post-write file length"
        );
        // ...and the bytes are already readable, i.e. the ack came after the write.
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(content.lines().count(), 2);
    }

    fn seed_payloads() -> Vec<EntryPayload> {
        vec![
            EntryPayload::Rename {
                name: "first".into(),
            },
            EntryPayload::Item {
                item: Item::User {
                    text: "second \"quoted\" line".into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            EntryPayload::Rename {
                name: "third".into(),
            },
        ]
    }

    #[test]
    fn append_all_costs_one_fsync_and_keeps_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let header_id = log.last_id().unwrap().to_string();
        let before = log.fsync_count();

        let ids = log.append_all(&seed_payloads(), 2).expect("append_all");

        assert_eq!(log.fsync_count(), before + 1);
        assert_eq!(ids.len(), 3);
        assert_eq!(log.last_id(), Some(ids[2].as_str()));
        let entries: Vec<Entry> = std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .skip(1)
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let on_disk: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(on_disk, ids.iter().map(String::as_str).collect::<Vec<_>>());
        let parents: Vec<Option<&str>> = entries.iter().map(|e| e.parent_id.as_deref()).collect();
        assert_eq!(
            parents,
            vec![
                Some(header_id.as_str()),
                Some(ids[0].as_str()),
                Some(ids[1].as_str())
            ]
        );
        let payloads: Vec<EntryPayload> = entries.into_iter().map(|e| e.payload).collect();
        assert_eq!(payloads, seed_payloads());

        assert!(log.append_all(&[], 3).unwrap().is_empty());
        assert_eq!(log.fsync_count(), before + 1);
    }

    fn with_ids_numbered(content: &str) -> String {
        let mut out = content.to_string();
        for (n, line) in content.lines().enumerate() {
            let entry: Entry = serde_json::from_str(line).unwrap();
            out = out.replace(&entry.id, &format!("#{n}"));
            if let EntryPayload::Header { header } = &entry.payload {
                out = out.replace(&header.session_id, "#session");
            }
        }
        out
    }

    #[test]
    fn append_all_bytes_equal_the_same_appends_one_by_one() {
        let masker = || Masker::empty().with_value("APPEND_ALL_TOKEN", "tok-append-all-1234");
        let mut payloads = seed_payloads();
        payloads.push(EntryPayload::Rename {
            name: "has tok-append-all-1234 inside".into(),
        });

        let one_dir = tempfile::tempdir().unwrap();
        let mut one = SessionLog::create(one_dir.path(), "m", None, masker(), 1).unwrap();
        for payload in &payloads {
            one.append(payload, 2).unwrap();
        }
        let all_dir = tempfile::tempdir().unwrap();
        let mut all = SessionLog::create(all_dir.path(), "m", None, masker(), 1).unwrap();
        all.append_all(&payloads, 2).unwrap();

        let one_bytes = std::fs::read_to_string(one.path()).unwrap();
        let all_bytes = std::fs::read_to_string(all.path()).unwrap();
        assert!(!all_bytes.contains("tok-append-all-1234"));
        assert_eq!(with_ids_numbered(&all_bytes), with_ids_numbered(&one_bytes));
    }

    #[tokio::test]
    async fn appends_keep_channel_order_under_interleaving() {
        // The writer is one thread behind one FIFO channel, so N appends land in
        // send order with no external sequencing — the property that lets the
        // actor stay the sole committer without a lock.
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        for i in 0..64u32 {
            log.append_acked(
                &EntryPayload::Rename {
                    name: format!("n{i}"),
                },
                i as u64,
            )
            .await
            .unwrap();
        }
        let names: Vec<String> = std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
            .filter_map(|e| match e.payload {
                EntryPayload::Rename { name } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(names, (0..64).map(|i| format!("n{i}")).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_sealed_log_never_advances_the_parent_chain() {
        // The T1-2b corruption path: a failed append that still advanced `last_id`
        // would chain the *next* entry onto a line that no longer exists.
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.append_acked(&EntryPayload::Rename { name: "one".into() }, 2)
            .await
            .unwrap();
        log.inject_fault(WriteFault::TearThenFail);
        let _ = log
            .append_acked(&EntryPayload::Rename { name: "two".into() }, 3)
            .await;
        // Nothing more can be written, so the chain on disk is whole by construction.
        let replayed = replay(log.path()).expect("replay");
        assert!(
            replayed.warnings.is_empty(),
            "a sealed log must not leave a broken chain: {:?}",
            replayed.warnings
        );
    }

    #[test]
    fn the_header_pins_the_wire_format_version() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 7).unwrap();
        let first = std::fs::read_to_string(log.path()).unwrap();
        let first = first.lines().next().expect("a header line");

        // Read side (R8) will key off this field, so pin the *wire* shape, not
        // just the struct: a rename or a type change must break this test.
        let raw: serde_json::Value = serde_json::from_str(first).unwrap();
        assert_eq!(raw["payload"]["kind"], "header");
        assert_eq!(raw["payload"]["header"]["format_version"], FORMAT_VERSION);
        assert!(raw["payload"]["header"]["format_version"].is_u64());

        // And it is the first entry, so a reader can decide compatibility from one
        // line without parsing the log.
        let entry: Entry = serde_json::from_str(first).unwrap();
        assert!(entry.parent_id.is_none());
        let EntryPayload::Header { header } = entry.payload else {
            panic!("not a header")
        };
        assert_eq!(header.format_version, FORMAT_VERSION);
        assert_eq!(header.created_at_ms, 7);
    }

    #[test]
    fn blob_names_never_collide_after_sanitization() {
        // Two ids that sanitize identically must not share a file (T3-17).
        assert_ne!(blob_file_name("toolu/a"), blob_file_name("toolu:a"));
        // An id that needs no sanitizing keeps its plain, greppable name.
        assert_eq!(blob_file_name("toolu_01ABC"), "toolu_01ABC.txt");
        // An id with nothing usable left still yields a distinct, stable name.
        assert_ne!(blob_file_name("///"), blob_file_name("..."));
        assert!(blob_file_name("///").ends_with(".txt"));
        // Stable across calls — the same id must resolve to the same blob.
        assert_eq!(blob_file_name("toolu/a"), blob_file_name("toolu/a"));
    }

    #[tokio::test]
    async fn two_ids_that_sanitize_alike_keep_separate_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let a = log.write_blob_acked("toolu/a", "result A").await.unwrap();
        let b = log.write_blob_acked("toolu:a", "result B").await.unwrap();
        assert_ne!(a, b, "the second blob overwrote the first");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "result A\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "result B\n");
    }

    #[tokio::test]
    async fn oversized_blobs_are_capped_with_a_visible_marker() {
        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let huge = "x".repeat(BLOB_MAX_BYTES + 4096);
        let p = log.write_blob_acked("toolu_big", &huge).await.unwrap();
        let on_disk = std::fs::read_to_string(&p).unwrap();
        assert!(
            on_disk.len() <= BLOB_MAX_BYTES + 256,
            "cap not applied: {}",
            on_disk.len()
        );
        assert!(on_disk.ends_with('\n'));
        assert!(
            on_disk.contains("[truncated"),
            "the cap must be visible, not silent"
        );
    }

    #[test]
    fn log_and_dirs_are_owner_only() {
        use hotl_platform::PrivateFs as _;
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let log = SessionLog::create(&sessions, "m", None, Masker::empty(), 1).unwrap();
        let blob = log.write_blob("toolu_1", "body").unwrap();

        for (path, what) in [
            (log.path(), "the transcript"),
            (sessions.as_path(), "the sessions dir"),
            (blob.as_path(), "a blob"),
            (blob.parent().unwrap(), "the .blobs dir"),
        ] {
            let access = hotl_platform::PRIVATE_FS.effective_access(path).unwrap();
            assert!(
                access.owner_only,
                "{what} is readable by {:?}",
                access.other_readers
            );
        }
    }

    #[test]
    fn an_ephemeral_log_is_owner_only_and_vanishes_on_drop() {
        use hotl_platform::PrivateFs as _;
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 1).unwrap();
        let dir = log.dir().to_path_buf();
        assert!(log.path().is_file());
        for path in [log.path(), dir.as_path()] {
            let access = hotl_platform::PRIVATE_FS.effective_access(path).unwrap();
            assert!(
                access.owner_only,
                "{} is readable by {:?}",
                path.display(),
                access.other_readers
            );
        }
        drop(log);
        assert!(!dir.exists(), "the ephemeral dir outlived its log");
    }

    #[test]
    fn an_ephemeral_log_replays_while_alive() {
        let mut log = SessionLog::create_ephemeral("m", None, Masker::empty(), 1).unwrap();
        for text in ["one", "two"] {
            log.append(
                &EntryPayload::Item {
                    item: Item::User {
                        text: text.into(),
                        synthetic: None,
                        images: Vec::new(),
                    },
                },
                2,
            )
            .unwrap();
        }
        let replayed = replay(log.path()).unwrap();
        assert_eq!(replayed.items.len(), 2);
        let texts: Vec<_> = replayed
            .items
            .iter()
            .map(|i| match i {
                Item::User { text, .. } => text.clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(texts, ["one", "two"]);
    }

    #[test]
    fn an_ephemeral_logs_blobs_vanish_with_it() {
        let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 1).unwrap();
        let blob = log.write_blob("toolu_1", "body").unwrap();
        let blobs = blob.parent().unwrap().to_path_buf();
        assert!(blobs.is_dir());
        drop(log);
        assert!(!blobs.exists(), ".blobs outlived the ephemeral log");
    }

    fn user_says(text: &str) -> EntryPayload {
        EntryPayload::Item {
            item: Item::User {
                text: text.into(),
                synthetic: None,
                images: Vec::new(),
            },
        }
    }

    fn entries_of(path: &Path) -> Vec<Entry> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn assert_chain_is_whole(path: &Path) {
        let entries = entries_of(path);
        for pair in entries.windows(2) {
            assert_eq!(pair[1].parent_id.as_deref(), Some(pair[0].id.as_str()));
        }
        let replayed = replay(path).expect("the log replays");
        assert!(replayed.warnings.is_empty(), "{:?}", replayed.warnings);
    }

    #[tokio::test]
    async fn a_secret_equal_to_a_json_key_does_not_break_the_entry() {
        let masker = Masker::empty().with_value("X", "parent_id");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(&user_says("the parent_id field"), 2).unwrap();
        let prepared = prepare_payload(&user_says("again parent_id"), &log.masker_handle(), 0)
            .expect("prepare");
        log.append_prepared(prepared, 3).await.unwrap();
        let content = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(content.matches("\"parent_id\":").count(), 3, "{content}");
        assert_chain_is_whole(log.path());
        let replayed = replay(log.path()).unwrap();
        assert_eq!(replayed.items.len(), 2);
    }

    #[test]
    fn a_secret_made_of_digits_does_not_touch_the_timestamp() {
        let masker = Masker::empty().with_value("X", "17000000");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1_700_000_000_000).unwrap();
        log.append(&user_says("code 17000000 here"), 1_700_000_000_000)
            .unwrap();
        let entries = entries_of(log.path());
        assert!(entries.iter().all(|e| e.ts_ms == 1_700_000_000_000));
        let EntryPayload::Header { header } = &entries[0].payload else {
            panic!("first line is the header");
        };
        assert_eq!(header.created_at_ms, 1_700_000_000_000);
        let EntryPayload::Item {
            item: Item::User { text, .. },
        } = &entries[1].payload
        else {
            panic!("second line is the user item");
        };
        assert_eq!(text, "code «masked:X» here");
    }

    #[test]
    fn a_masked_entry_replays_to_the_same_payload_with_the_secret_replaced_inline() {
        let masker = Masker::empty().with_value("TOKEN", "hunter2hunter2");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(
            &user_says("say \"hunter2hunter2\" twice: hunter2hunter2"),
            2,
        )
        .unwrap();
        assert_chain_is_whole(log.path());
        assert_eq!(
            entries_of(log.path())[1].payload,
            user_says("say \"«masked:TOKEN»\" twice: «masked:TOKEN»")
        );
    }

    #[tokio::test]
    async fn a_masked_entry_replays_to_the_same_payload_with_the_secret_replaced_prepared() {
        let masker = Masker::empty().with_value("TOKEN", "hunter2hunter2");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        let prepared = prepare_payload(
            &user_says("say \"hunter2hunter2\" twice: hunter2hunter2"),
            &log.masker_handle(),
            0,
        )
        .unwrap();
        log.append_prepared(prepared, 2).await.unwrap();
        assert_chain_is_whole(log.path());
        assert_eq!(
            entries_of(log.path())[1].payload,
            user_says("say \"«masked:TOKEN»\" twice: «masked:TOKEN»")
        );
    }

    #[test]
    fn a_secret_name_with_a_quote_cannot_break_the_line() {
        let masker = Masker::empty().with_value("A\"B", "hunter2hunter2");
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, masker, 1).unwrap();
        log.append(&user_says("the key is hunter2hunter2"), 2)
            .unwrap();
        assert_chain_is_whole(log.path());
        assert_eq!(
            entries_of(log.path())[1].payload,
            user_says("the key is «masked:A\"B»")
        );
    }

    /// The end-to-end shape: entries forwarded without awaiting their acks
    /// pile up in the writer's queue and ride one sync. The first entry is
    /// deliberately large so the writer is still inside its write+sync while
    /// the rest are enqueued — the grouping itself is a real-thread race, and
    /// this makes the margin milliseconds against microseconds.
    #[tokio::test]
    async fn forwarded_appends_share_syncs_and_stay_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();
        let mut pending = Vec::new();

        let forward = |log: &mut SessionLog, name: String, ts: u64| {
            let prepared = prepare_payload(&EntryPayload::Rename { name }, &Masker::empty(), 0)
                .expect("prepare");
            log.forward_prepared(prepared, ts).expect("forward")
        };
        pending.push(forward(&mut log, "x".repeat(4 * 1024 * 1024), 2));
        for i in 0..8 {
            pending.push(forward(&mut log, format!("n{i}"), 3 + i));
        }
        let n = pending.len() as u64;
        let mut last = 0;
        for forwarded in pending {
            last = forwarded
                .ack
                .await
                .expect("writer alive")
                .expect("ack")
                .offset;
        }

        assert!(
            log.fsync_count() - before < n,
            "group commit must spend fewer syncs than entries: {} syncs for {n} entries",
            log.fsync_count() - before
        );
        assert_eq!(
            last,
            std::fs::metadata(log.path()).unwrap().len(),
            "the last ack still names the exact end of the file"
        );
        let replayed = replay(log.path()).expect("replay");
        assert!(replayed.warnings.is_empty(), "{:?}", replayed.warnings);
    }

    // --- Task 10 (S2c causal groups) ---------------------------------

    /// commit-protocol.md §Causal groups (a): "the actor chains them
    /// parent→child inside the group, sends **one** writer message, which
    /// does one `write_all`, one `sync_data`, and resolves **one** ticket —
    /// issued bearing the group's last entry id and seq". Deterministic
    /// because it is one message: no race with the writer thread decides it.
    #[tokio::test]
    async fn a_forwarded_group_is_one_message_one_sync_and_a_parent_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();
        let prepared = |name: &str| {
            prepare_payload(
                &EntryPayload::Rename { name: name.into() },
                &Masker::empty(),
                0,
            )
            .expect("prepare")
        };

        let forwarded = log
            .forward_group(vec![prepared("first"), prepared("second")], 7)
            .expect("forward");
        let ack = forwarded.ack.await.expect("writer alive").expect("ack");

        assert_eq!(
            log.fsync_count() - before,
            1,
            "two entries in one causal group spend exactly one sync_data"
        );
        let entries: Vec<hotl_types::Entry> = std::fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("entry"))
            .collect();
        assert_eq!(entries.len(), 3, "header + the group's two entries");
        assert_eq!(
            entries[1].parent_id.as_deref(),
            Some(entries[0].id.as_str()),
            "the group chains onto the leaf it was minted against"
        );
        assert_eq!(
            entries[2].parent_id.as_deref(),
            Some(entries[1].id.as_str()),
            "…and parent→child INSIDE the group"
        );
        assert_eq!(
            forwarded.id, entries[2].id,
            "one ticket, bearing the group's LAST entry id"
        );
        assert_eq!(
            ack.offset,
            std::fs::metadata(log.path()).unwrap().len(),
            "the single ack names the end of the whole group"
        );
    }

    /// All-or-nothing on failure: the group is one queued append, so a torn
    /// write rolls the whole run back and acks none of it.
    #[tokio::test]
    async fn a_failed_group_write_leaves_no_entry_of_it_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = std::fs::read_to_string(log.path()).unwrap();
        log.inject_fault(WriteFault::TearThenFail);
        let prepared = |name: &str| {
            prepare_payload(
                &EntryPayload::Rename { name: name.into() },
                &Masker::empty(),
                0,
            )
            .expect("prepare")
        };

        let forwarded = log
            .forward_group(vec![prepared("first"), prepared("second")], 7)
            .expect("forward");
        let err = forwarded
            .ack
            .await
            .expect("writer alive")
            .expect_err("a torn group acks nothing");
        assert!(err.to_string().contains("sealed"), "{err}");
        assert_eq!(
            std::fs::read_to_string(log.path()).unwrap(),
            before,
            "no half-group survives the rollback"
        );
    }

    #[tokio::test]
    async fn append_errors_say_sealed_or_writer_gone_in_the_same_words_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.inject_fault(WriteFault::FailBeforeWrite);
        let rename = EntryPayload::Rename { name: "x".into() };
        let err = log.append(&rename, 2).unwrap_err();
        assert!(
            matches!(&err, AppendError::Sealed { reason } if reason == "no space left on device"),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            sealed_error("no space left on device").to_string()
        );
        let again = log.append_acked(&rename, 3).await.unwrap_err();
        assert!(matches!(again, AppendError::Sealed { .. }), "{again:?}");
        let as_io: std::io::Error = again.into();
        assert_eq!(as_io.to_string(), err.to_string());
        let Err(empty) = log.forward_group(Vec::new(), 4) else {
            panic!("an empty group is refused");
        };
        assert!(matches!(empty, AppendError::Serialize { .. }), "{empty:?}");
        assert_eq!(empty.to_string(), "an entry group cannot be empty");

        let mut gone = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        gone.inject_fault(WriteFault::DropAckBeforeFsync);
        let err = gone.append(&rename, 2).unwrap_err();
        assert!(matches!(err, AppendError::WriterGone), "{err:?}");
        assert_eq!(
            err.to_string(),
            sealed_error("the log writer stopped before the entry was committed").to_string()
        );
        assert!(matches!(
            gone.append(&rename, 3).unwrap_err(),
            AppendError::Sealed { .. }
        ));
    }
}
