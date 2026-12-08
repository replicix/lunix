//! What the daemon status says about an add (the engine cannot know it).

use std::time::Duration;

/// Where the operation is, for the status line.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StatusPhase {
    /// No add runs.
    #[default]
    Idle,
    /// Step 0.
    Preflight,
    /// Step 1.
    Volume,
    /// Step 2.
    Keyring,
    /// Step 3.
    Lease,
    /// Step 4.
    Copying,
    /// Step 5 up to the flip.
    Barrier,
    /// From the flip to the CONFIG: writes park.
    Claiming,
    /// The CONFIG and the end.
    Finishing,
    /// Over.
    Done,
}

/// The add's figures.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct AddStatus {
    /// Where it is.
    pub phase: StatusPhase,
    /// The coordinator hold is taken by the add (the engine reports "held"
    /// without knowing why).
    pub held: bool,
    /// The largest figure of bytes the copy's holds keep alive beyond the
    /// retained roots.
    pub peak_held_bytes: u64,
    /// Copy rounds that completed.
    pub copy_rounds: u32,
    /// Bytes of the last completed round that this process uploaded.
    pub last_round_bytes: u64,
    /// The barrier's time, once it has ended.
    pub barrier_time: Option<Duration>,
    /// Barriers abandoned so far (over the hold budget).
    pub barrier_aborts: u32,
    /// How long the last B2 mark and delta took, in ms (S-7).
    pub barrier_mark_ms: Option<u64>,
    /// How long the control hold has been held, in ms, while it is.
    pub hold_age_ms: Option<u64>,
}

/// Why a barrier was abandoned before the point of no return.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BarrierAbort {
    /// The hold budget ran out.
    Budget,
    /// The lease latched `Fenced`: the next copy round re-acquires (N-7).
    Fenced,
}
