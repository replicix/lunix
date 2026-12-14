//! Cases (a), (b) and (c): the engine is open and held, nothing is discarded.
//!
//! - (a): the reconciled tip is the common tip.
//! - (c): [`ControlCommits::adopt`] takes each bucket commit above `k`,
//!   ascending, with the journal kept: they are EPOCH and CONFIG commits
//!   another tenure wrote, which add no object this host lacks. A crash after
//!   any adopt leaves a shorter `S` and the same case.
//! - (b): the publisher starts at `k` (it proves the base itself, byte for
//!   byte, against the bucket) and drains the local commits above it. The EPOCH
//!   of this attach is claimed at `local_tip + 1` after that (FZ11), by the
//!   driver. A rival at a slot of the backlog is
//!   [`ReconcileError::Raced`]: the driver goes back to P3, which refreshes
//!   the chain, and decides again.
//!
//! None of these rebuilds the index or wipes `cache/`. Before every step that
//! changes anything the fence is read: anything but `Live` or `Claiming`
//! stops the run (I12).

use std::time::Duration;

use lunix_format::{CommitSeq, Epoch};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, ControlHold, FenceState};
use lunix_iface::ErrorKind;

use super::drain::{drain_sliced, DrainCtl, SlicedDrain};
use super::engine::ReconcileEngine;
use super::plan::{Case, Decision};
use super::{point, require_held, ReconcileError, ReconcilePoints};
use crate::chain::{ReconciledTip, Verified};
use crate::lease::Authority;
use crate::publish::{PublishError, Publisher};

/// The lease's ear for a rival: an occupant of an epoch at or above ours
/// fences this owner at once (`Authority::note_commit_lost`), as the EPOCH
/// claim does, so the renewer does not go on until its next CAS fails.
pub trait CommitLost: Send + Sync {
    /// A commit of `epoch` was met where this owner's commits go.
    fn note_commit_lost(&self, epoch: Epoch);
}

impl CommitLost for Authority {
    fn note_commit_lost(&self, epoch: Epoch) {
        Authority::note_commit_lost(self, epoch);
    }
}

/// What the online path works with.
pub struct Online<'a> {
    /// The engine, open and held.
    pub engine: &'a dyn ReconcileEngine,
    /// The hold the engine gave at open.
    pub hold: &'a ControlHold,
    /// The publisher, `Idle`.
    pub publisher: &'a Publisher,
    /// The local commit store the engine writes.
    pub local: &'a dyn CommitStore,
    /// Opens and hashes commits.
    pub codec: &'a dyn CommitCodec,
    /// The lease state: the fence is read before each step.
    pub auth: &'a dyn AuthorityState,
    /// Told when `adopt` meets a rival.
    pub lease: &'a dyn CommitLost,
    /// The crash hook.
    pub points: &'a dyn ReconcilePoints,
    /// How long the backlog may take to reach the bucket.
    pub drain_bound: Duration,
}

/// The reconciled tip at local commit `seq`.
fn local_tip_link(
    local: &dyn CommitStore,
    codec: &dyn CommitCodec,
    seq: CommitSeq,
) -> Result<ReconciledTip, ReconcileError> {
    let bytes = local
        .get(seq)
        .map_err(ReconcileError::local("read a local commit"))?;
    let commit = codec
        .open_commit(seq, &bytes)
        .map_err(|source| ReconcileError::Open { seq, source })?;
    Ok(ReconciledTip::new(
        seq,
        *commit.common(),
        codec.object_hash(&bytes),
    ))
}

/// Runs the online path of `decision` and returns the tip both sides now
/// share: the tip the publisher is at and the EPOCH follows.
///
/// # Errors
/// [`ReconcileError::Fenced`], [`ReconcileError::Adopt`],
/// [`ReconcileError::Raced`] (go back to P3), [`ReconcileError::Publish`],
/// [`ReconcileError::DrainTimeout`], [`ReconcileError::Precondition`] for an
/// offline decision, [`ReconcileError::Local`], [`ReconcileError::Point`].
pub fn apply_online(
    decision: &Decision,
    remote: &Verified,
    on: &Online<'_>,
) -> Result<ReconciledTip, ReconcileError> {
    apply_online_ctl(decision, remote, on, &DrainCtl::none())
}

/// [`apply_online`] with a cancel check and slice size for the backlog drain.
///
/// # Errors
/// As [`apply_online`], and [`ReconcileError::Cancelled`].
pub fn apply_online_ctl(
    decision: &Decision,
    remote: &Verified,
    on: &Online<'_>,
    ctl: &DrainCtl<'_>,
) -> Result<ReconciledTip, ReconcileError> {
    if decision.is_offline() {
        return Err(ReconcileError::Precondition {
            why: "an offline decision reached the online path",
        });
    }
    let Some(k) = decision.k() else {
        return Err(ReconcileError::Precondition {
            why: "an online decision has a common commit",
        });
    };
    require_held(on.auth)?;
    match decision.case() {
        Case::Same => local_tip_link(on.local, on.codec, k),
        Case::Adopt => adopt(decision, remote, on),
        Case::Backlog => backlog(decision, k, on, ctl),
        Case::Diverged | Case::Stale => Err(ReconcileError::Precondition {
            why: "an offline case reached the online path",
        }),
    }
}

/// (c): each commit of `S`, ascending, through `adopt`.
fn adopt(
    decision: &Decision,
    remote: &Verified,
    on: &Online<'_>,
) -> Result<ReconciledTip, ReconcileError> {
    for &seq in decision.bucket_above() {
        require_held(on.auth)?;
        let bytes = remote
            .window
            .get(&seq)
            .ok_or(ReconcileError::WindowHole { seq })?;
        match on.engine.adopt(on.hold, seq, bytes) {
            Ok(_) => {}
            // A rival of an equal or higher epoch holds the slot's lineage:
            // the engine refuses an epoch that is not below this tenure's.
            Err(source) if source.kind() == ErrorKind::Refused => {
                return Err(adopt_refused(on, seq, bytes, source));
            }
            Err(source) => return Err(ReconcileError::Adopt { seq, source }),
        }
        point!(on.points, "reconcile.after_adopt")?;
    }
    Ok(ReconciledTip::new(
        remote.tip.seq,
        remote.tip.common,
        remote.tip.hash,
    ))
}

/// `Refused` from `adopt`: a commit of an epoch at or above this tenure's is
/// a rival (the caller is fenced); anything else is a refusal to report.
fn adopt_refused(
    on: &Online<'_>,
    seq: CommitSeq,
    bytes: &[u8],
    source: lunix_iface::Error,
) -> ReconcileError {
    match on.codec.open_commit(seq, bytes) {
        Ok(c) if c.common().epoch >= on.auth.epoch() => {
            on.lease.note_commit_lost(c.common().epoch);
            ReconcileError::Fenced(FenceState::Fenced)
        }
        _ => ReconcileError::Adopt { seq, source },
    }
}

/// (b): publish `k+1 ..= local tip`.
fn backlog(
    decision: &Decision,
    k: CommitSeq,
    on: &Online<'_>,
    ctl: &DrainCtl<'_>,
) -> Result<ReconciledTip, ReconcileError> {
    let Some(&target) = decision.local_above().last() else {
        return Err(ReconcileError::Precondition {
            why: "a backlog has local commits above the common one",
        });
    };
    let base = local_tip_link(on.local, on.codec, k)?;
    on.publisher.begin(&base, 0).map_err(publish_error)?;
    match drain_sliced(on.publisher, target, on.drain_bound, ctl) {
        Ok(SlicedDrain::Done) => local_tip_link(on.local, on.codec, target),
        Ok(SlicedDrain::TimedOut { tip }) => Err(ReconcileError::DrainTimeout { tip, target }),
        Ok(SlicedDrain::Cancelled) => Err(ReconcileError::Cancelled),
        Err(e) => Err(publish_error(e)),
    }
}

pub(crate) fn publish_error(e: PublishError) -> ReconcileError {
    match e {
        PublishError::Raced { slot, epoch } => ReconcileError::Raced { slot, epoch },
        PublishError::Fenced => ReconcileError::Fenced(FenceState::Fenced),
        other => ReconcileError::Publish(other),
    }
}
