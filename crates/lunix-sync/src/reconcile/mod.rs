//! Attach reconcile: local state against the bucket's chain, cases (a) to (e) (M13).
//!
//! | module | what |
//! |---|---|
//! | [`plan`] | [`decide`]: the case table, a pure function of the two commit stores |
//! | `engine` | [`ReconcileEngine`]: what the online path needs of the engine |
//! | `online` | [`apply_online`]: (a), (b), (c) with the engine open and held |
//! | `offline` | [`apply_offline`]: (d), (e), the six destructive steps |
//! | `attach` | [`attach`]: the driver, P1 to P6 |
//! | `audit` | [`Audit`]: what an offline run discarded, and the lines about it |
//!
//! # The decision comes before the engine opens
//!
//! [`decide`] reads the local and the bucket's commit stores and nothing else:
//! no journal, no engine state, no floor in `k`. `k` is the highest height
//! where the **bytes** of the local commit hash equal the bucket's. A host
//! that is behind, diverged or empty then goes offline and runs all six steps
//! of the offline path without ever opening an engine on a state that may not
//! open. Every step is repeatable, so an interrupted run is decided again from
//! the commit stores and converges.
//!
//! | case | condition | path |
//! |---|---|---|
//! | (a) [`Case::Same`] | no bucket commit above `k`, no local commit above `k` | online |
//! | (b) [`Case::Backlog`] | nothing above `k` in the bucket, local commits above it | online: publish, then claim |
//! | (c) [`Case::Adopt`] | control commits only above `k` in the bucket, nothing local above it | online: adopt, journal kept |
//! | (d) [`Case::Diverged`] | a FULL above `k` in the bucket, or commits above `k` on both sides, or no common commit with something local to set aside | offline |
//! | (e) [`Case::Stale`] | as (d) with nothing local to set aside | offline |

pub mod plan;

mod attach;
mod audit;
mod drain;
mod engine;
mod offline;
mod online;

use lunix_format::CommitSeq;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::Error;

use crate::chain::{ChainError, ClaimError};
use crate::import::ImportError;
use crate::lease::AcquireError;
use crate::publish::PublishError;

pub use attach::{
    attach, AttachDeps, AttachHost, Attached, Opened, LEASE_CALL_CAP_MAX, MAX_ROUNDS,
};
pub use audit::{AsideCommit, Audit, JournalScan};
pub use drain::{drain_sliced, DrainCtl, SlicedDrain};
pub use engine::ReconcileEngine;
pub use offline::{apply_offline, Offline, OfflineOutcome};
pub use online::{apply_online, apply_online_ctl, CommitLost, Online};
pub use plan::{decide, repair_local_chain, BelowConfig, Case, Decision, LocalChain};

/// Every crash point of a reconcile, in protocol order. The six offline points
/// are those of design 8.4; `reconcile.after_adopt` is the adopt loop of (c).
pub const POINTS: &[&str] = &[
    "reconcile.after_adopt",
    "reconcile.after_journal",
    "reconcile.after_cache_wipe",
    "reconcile.after_index",
    "reconcile.after_segments",
    "reconcile.after_aside",
    "reconcile.after_window",
];

/// A crash point: the process-level `crashpoint!` (compiled out unless the
/// `crashpoints` feature is on), then the test hook, whose `Err` is the
/// process death.
macro_rules! point {
    ($pts:expr, $name:literal) => {{
        lunix_iface::crashpoint!($name);
        $pts.hit($name)
            .map_err($crate::reconcile::ReconcileError::Point)
    }};
}
pub(crate) use point;

/// A test hook at each durable step, as `ImportPoints` is for an import: the
/// process-level `crashpoint!` of the same name is compiled out unless the
/// `crashpoints` feature is on. `Err` ends the reconcile at once, as if the
/// process had been killed there.
pub trait ReconcilePoints: Send + Sync {
    /// Called at the named point.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<(), Error>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoReconcilePoints;

impl ReconcilePoints for NoReconcilePoints {
    fn hit(&self, _name: &'static str) -> Result<(), Error> {
        Ok(())
    }
}

/// Fails unless the lease is held (`Live`, or `Claiming` while the attach is
/// still reconciling): no destructive step runs under any other state (I12).
pub(crate) fn require_held(auth: &dyn AuthorityState) -> Result<(), ReconcileError> {
    match auth.fence() {
        FenceState::Live | FenceState::Claiming => Ok(()),
        other => Err(ReconcileError::Fenced(other)),
    }
}

/// Why a reconcile stopped. Every refusal leaves the local volume as it was
/// or in a state the next attach decides again.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    /// A read or write of the local side failed.
    #[error("{op}: {source}")]
    Local {
        /// What was attempted.
        op: &'static str,
        /// The store's error.
        #[source]
        source: Error,
    },
    /// A local or bucket commit that the decision needs does not open.
    #[error("commit {} does not open: {source}", seq.0)]
    Open {
        /// The commit.
        seq: CommitSeq,
        /// The codec's error.
        #[source]
        source: Error,
    },
    /// The local chain is damaged in a way the bucket cannot repair, or the
    /// local copy of the published tip is gone. Nothing was changed: the
    /// journal, the backlog and the cache are as they were.
    #[error("the local chain is damaged at commit {}: {why}; nothing was changed", seq.0)]
    LocalChainDamaged {
        /// The first commit that cannot be repaired.
        seq: CommitSeq,
        /// What is wrong.
        why: &'static str,
    },
    /// The window the decision was given has a hole: a caller bug, never a
    /// state to repair.
    #[error("the verified window has no commit {}", seq.0)]
    WindowHole {
        /// The missing height.
        seq: CommitSeq,
    },
    /// A local commit at the height of a bucket commit differs in bytes where
    /// a step may only create or find an equal one.
    #[error("fork: local commit {} differs from the bucket's", seq.0)]
    Fork {
        /// The height.
        seq: CommitSeq,
    },
    /// The volume's local store is `store` tier: the bucket is a copy there,
    /// and a local store that needs offline work is stale beyond repair
    /// here. Nothing was changed.
    #[error(
        "the local store is the primary copy (tier store) and is stale: refused, nothing changed"
    )]
    KeepStoreStale,
    /// `adopt` refused or failed on a control commit of the bucket.
    #[error("adopt commit {}: {source}", seq.0)]
    Adopt {
        /// The commit.
        seq: CommitSeq,
        /// The engine's error.
        #[source]
        source: Error,
    },
    /// A rival holds a slot of the backlog (`PublishError::Raced`): the
    /// driver goes back to P3, which refreshes the chain and decides again.
    #[error("the bucket moved: slot {slot} holds an occupant of epoch {epoch}")]
    Raced {
        /// The slot.
        slot: u64,
        /// The occupant's epoch.
        epoch: u64,
    },
    /// The backlog did not reach the bucket in time.
    #[error("the backlog stopped at {} of {}", tip.0, target.0)]
    DrainTimeout {
        /// Where publication stands.
        tip: CommitSeq,
        /// The commit it was asked to reach.
        target: CommitSeq,
    },
    /// The host's cancel check answered `true` at a drain slice. Nothing was
    /// written for the cancel itself; the attach is given up like any other
    /// refusal (no release).
    #[error("the attach was cancelled")]
    Cancelled,
    /// The publisher refused or failed.
    #[error("the publisher refused or failed")]
    Publish(#[source] PublishError),
    /// The lease is not held: no destructive step runs (I12).
    #[error("the lease is not held ({0:?}): no destructive step runs")]
    Fenced(FenceState),
    /// The lease refused the confirmation of the EPOCH (a token of another
    /// volume or epoch), without being fenced.
    #[error("the lease refused to confirm the EPOCH")]
    Confirm(#[source] crate::lease::FenceDenied),
    /// Another user of the local volume holds its `LOCK`: a user of the tier
    /// was not joined first (a driver bug, never a normal result).
    #[error("the volume is in use")]
    Busy(#[source] Error),
    /// P3 to P3.6 ran more rounds than the bound.
    #[error("attach reconcile did not converge in {rounds} rounds")]
    NotConverging {
        /// The bound.
        rounds: u32,
    },
    /// A precondition of the attach driver does not hold.
    #[error("attach precondition: {why}")]
    Precondition {
        /// Which one.
        why: &'static str,
    },
    /// The lease could not be taken (P2).
    #[error("the lease could not be taken")]
    Lease(#[source] AcquireError),
    /// The EPOCH claim failed.
    #[error("the EPOCH claim failed")]
    Claim(#[source] ClaimError),
    /// The newest CONFIG could not be read, or its authority check refused
    /// (detached, or another authority URL): the error is the import's own.
    #[error(transparent)]
    Config(#[from] ImportError),
    /// A chain operation of the driver failed.
    #[error(transparent)]
    Chain(#[from] ChainError),
    /// The crash hook ended the run.
    #[error("the crash hook ended the run")]
    Point(#[source] Error),
}

impl ReconcileError {
    /// A failed local read or write.
    pub(crate) fn local(op: &'static str) -> impl FnOnce(Error) -> Self {
        move |source| Self::Local { op, source }
    }
}
