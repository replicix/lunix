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
    /// The largest figure of bytes the copy's holds keep alive: per round the
    /// live set marked with the window as the last round left it, minus the one
    /// marked after the slide to the chain floor. The first round reads 0 (the
    /// holds are inert until its slide) and the barrier's last interval is not
    /// sampled.
    pub peak_held_bytes: u64,
    /// Copy rounds that completed.
    pub copy_rounds: u32,
    /// Bytes of the last completed round that this process uploaded.
    pub last_round_bytes: u64,
    /// The barrier's time, once it has ended.
    pub barrier_time: Option<Duration>,
    /// Barriers that ended before the flip so far, whatever the cause (the hold
    /// budget, the lease's validity, a latched lease, a typed error); the cap
    /// `AddConfig::barrier_aborts_max` is on this figure.
    pub barrier_aborts: u32,
    /// How long the last B2 mark and delta took, in ms (S-7).
    pub barrier_mark_ms: Option<u64>,
    /// Durable orphan copies the last barrier published a root over: the live
    /// copy of an entry whose hinted segment is gone, named by a durable FULL.
    /// Counted, not silent (M17 c4 review Q2).
    pub durable_orphans: u64,
    /// How long the control hold has been held, in ms, while it is.
    pub hold_age_ms: Option<u64>,
    /// From the flip on a bucket outage longer than the lease's validity plus
    /// its grace gives `EROFS`, one way until a restart (S-1).
    pub outage_exposure: bool,
    /// Why the last step stopped with the hold kept, until a step goes on.
    pub stop_reason: Option<StuckReason>,
}

/// Why a barrier was abandoned before the point of no return.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BarrierAbort {
    /// The hold budget ran out.
    Budget,
    /// The lease latched `Fenced`: the next copy round re-acquires (N-7).
    Fenced,
    /// The lease would not carry the flip: after the flip's own renewal the
    /// remaining validity was below `AddConfig::min_validity`, or the lease
    /// was already in its grace (S-1).
    Validity,
}

/// Why the flip stopped with the hold kept (15.4): past the `EpochPut` intent
/// nothing is released, the same sealed bytes are retried, and a stop that no
/// retry can lift is for the operator or a restart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StuckReason {
    /// The PUT's outcome is unknown; the next step retries with the same
    /// bytes.
    Ambiguous,
    /// The claim spent its PUT attempts.
    ClaimStarved,
    /// A lower-epoch FULL holds the slot: attach reconcile (M13) decides.
    NeedsReconcile,
    /// A commit of an equal or higher epoch holds a slot we need: this tenure
    /// lost (the lease is latched `Fenced`).
    Fenced,
    /// A TRANSFER commit holds the slot.
    AuthorityMoved,
    /// The occupant of the slot is not a child of our tip.
    OccupantNotChild,
    /// A commit of a lower epoch holds the CONFIG slot: the resume driver
    /// adopts it (the engine refuses when it cannot link) and claims again.
    ConfigSlotOccupied,
    /// A resumed lease is fenced or would not carry the claim: the hold is
    /// kept, and the next step tries again (a restart may be needed).
    LeaseUnfit,
}
