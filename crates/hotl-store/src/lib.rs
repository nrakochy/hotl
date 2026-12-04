//! L5 — persistence: one append-only JSONL file per session, written by a
//! dedicated blocking writer thread.
//!
//! The log is permanent by design (log-first spine), which is exactly why
//! secrets are masked **at ingestion, before bytes land**: a later cleanup
//! pass can never reach what was already written.
//!
//! INVARIANT: commit means durable-ack — the writer `sync_data()`s before it
//! acks, and the actor advances its projection only after that ack
//! (`specs/design-docs/commit-protocol.md` §Durability ordering). Enforced by
//! `durable_append_fsyncs_before_it_acks` and, at the engine level, by
//! `hotl-engine/tests/durability.rs`.
//!
//! INVARIANT: a torn trailing line — which the write path can no longer
//! produce (`seal_and_truncate`) — is recovered on read as a warning with only
//! that entry lost, never a hard error. Enforced by
//! `replay_recovers_the_prefix_of_a_torn_final_line`. The same read path
//! warns on a newer `format_version` instead of refusing the log, enforced by
//! `replay_warns_when_the_log_is_from_a_newer_format`.

#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

mod audit;
pub mod capped;
pub mod catalog;
mod log;
mod mask;
mod payload;
pub mod project;
mod replay;
pub mod retention;
pub mod worktree;
mod writer;

pub use audit::audit_secrets;
pub use catalog::{
    list_sessions, log_head, newest_continuation, session_label_from_tail, session_name,
    session_title, session_worktree, summaries, LogHead, SessionSummary,
};
pub(crate) use log::fnv1a64;
pub use log::{Ack, AckTier, AppendError, Forwarded, ParentRef, SessionLog};
pub use mask::{is_secret_name, mask_token_shapes, Masker};
pub use payload::{
    mask_json, prepare_payload, serialize_payload, EntryKind, MaskedBytes, PreparedPayload,
};
pub use replay::{
    ancestor_ids, replay, replay_chain, session_parent, ReplayError, Replayed, LINEAGE_DEPTH_CAP,
};
#[cfg(any(test, feature = "test-seams"))]
pub use writer::WriteFault;
