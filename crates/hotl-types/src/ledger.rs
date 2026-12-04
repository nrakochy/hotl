/// The ten boundary events a turn's sample passes through. Declaration order
/// is the critical-path order the design doc's per-phase deltas price
/// (`SnapshotReady−BoundaryStart` prices the snapshot transport, etc.) — see
/// [`DELTA_PAIRS`]. A doom-loop abort or a failed sample can legitimately
/// skip phases past the point of failure; see [`LoopLedger::stamp`].
///
/// `BatchProposed`/`WatermarkDurable` are the one place the critical path
/// forks: a sample proposes once (the model's own assistant+usage entry) or
/// twice (that entry, then — only when a tool phase runs — the tool-results
/// entry). These two phases use [`LoopLedger::restamp`] (last-wins, not
/// `stamp`'s first-wins), so their recorded position always tracks the
/// sample's REAL final commit — after `ToolsJoined` when a tool phase ran,
/// otherwise right after `LastBlockEnd`. Every other phase is written
/// exactly once by construction, so `stamp`'s first-wins rule is what
/// applies to them.
///
/// **Declaration order is stamp order, not wall order** — and since S2c's
/// optimistic dispatch those two genuinely diverge. A sample whose request
/// was dispatched at the *previous* boundary already had bytes on the wire
/// before this sample's `BoundaryStart`: its true first byte can precede the
/// previous sample's `WatermarkDurable`, which is the overlap the mechanism
/// exists for, not a measurement error. Every stamp is taken when the turn
/// **observes** the event, so the recorded sequence stays monotone and the
/// summary needs no special case; what a reader must not do is treat
/// `RequestBuilt→FirstByte` on an adopted sample as a round-trip
/// measurement. It is the time to *notice* a byte that was already there,
/// and it is legitimately near zero. ([`width`] saturates either way, so an
/// out-of-order pair reports `0` rather than wrapping.)
#[repr(u8)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub enum Phase {
    BoundaryStart,
    SnapshotReady,
    RequestBuilt,
    FirstByte,
    LastBlockEnd,
    ToolsSpawned,
    ToolsJoined,
    BatchProposed,
    WatermarkDurable,
    BoundaryEnd,
}

/// One attributable stage's timing across every sample in a flush.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct PhaseDeltaSummary {
    pub from: Phase,
    pub to: Phase,
    pub p50_ns: u64,
    pub p99_ns: u64,
}
