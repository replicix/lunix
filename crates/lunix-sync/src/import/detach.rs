//! Detach with release (plan 02 M8 item 9).
//!
//! The engine cannot call the publisher or the lease, so the caller gives it a
//! [`DetachLink`]: `drain` waits until the authority has a given commit, and
//! `release` gives the lease up. [`Engine::detach_async`] cuts the final FULL
//! and decides, from what the lease and the link answer, between five
//! outcomes. Only [`DetachOutcome::Released`] says the bucket holds everything
//! and the lease is gone; every other one leaves the journal tail or the FULLs
//! on the local disk, to be published by the next attach (S-2).

use std::time::Duration;

use lunix_format::CommitSeq;
use lunix_iface::sync::FenceState;
use lunix_iface::{Error, Result};

use crate::engine::{CommitOutcome, Engine};

/// What [`DetachLink::drain`] found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Drained {
    /// The authority has the target commit.
    Done,
    /// The bound ran out first.
    TimedOut,
}

/// The publisher and the lease, as a detach needs them. The production link
/// is two lines in the wiring (`Publisher::drain` and the lease release); the
/// engine never names those crates.
pub trait DetachLink {
    /// Waits until the authority holds commit `target`, or `bound` passes.
    ///
    /// # Errors
    /// Anything that stops publication (a fence, a race, a shutdown): the
    /// lease is then left to expire.
    fn drain(&self, target: CommitSeq, bound: Duration) -> Result<Drained>;

    /// Gives the lease up. Called only after `drain` returned `Done` for the
    /// final commit.
    ///
    /// # Errors
    /// The lease could not be released: it expires on its own.
    fn release(&self) -> Result<()>;
}

/// What a detach may wait for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DetachOptions {
    /// How long the final commit may take to reach the authority
    /// (`detach_publish_timeout`); `None` is `--no-wait`: publish nothing,
    /// release nothing.
    pub publish_bound: Option<Duration>,
}

/// Why a detach left the lease to expire.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExpireReason {
    /// `--no-wait`.
    NoWait,
    /// The bound passed before the authority had the final commit.
    TimedOut,
    /// Publication stopped (`drain` failed).
    DrainFailed,
    /// The authority has everything, the release failed.
    ReleaseFailed,
}

/// How a detach ended. Never `Released` unless the final FULL is on the
/// authority and the release succeeded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use]
pub enum DetachOutcome {
    /// The final FULL is on the authority and the lease is released.
    Released {
        /// The final FULL's `commit_seq`.
        final_seq: CommitSeq,
    },
    /// The final FULL is durable locally; the lease expires on its own. The
    /// status and the CLI say so.
    LeftToExpire {
        /// The final FULL's `commit_seq`.
        final_seq: CommitSeq,
        /// Journal bytes the authority does not yet have, as the pressure
        /// view reports them after the final cut.
        unpublished_bytes: u64,
        /// Why nothing was released.
        why: ExpireReason,
    },
    /// The lease is `Fenced`: no final FULL, nothing sent. The journal tail
    /// stays local.
    Fenced,
    /// The attach is still `Claiming`: no final FULL, nothing sent.
    Claiming,
    /// A control hold lives (or the open is behind the rollback floor): no
    /// final FULL, nothing sent.
    Held,
}

impl Engine {
    /// Detaches a volume with a backend: ends GC, bounds ring waits, cuts the
    /// final FULL (forced, whole journal), then publishes it and releases the
    /// lease through `link` within `opts.publish_bound`.
    ///
    /// Nothing is sent when no final FULL was cut ([`DetachOutcome::Fenced`],
    /// `Claiming`, `Held`) or with `--no-wait`. A failed or late publication
    /// and a failed release leave the lease to expire; the local data is
    /// intact in each case.
    ///
    /// # Errors
    /// The cut's own failure (nothing is published then).
    pub fn detach_async(
        &self,
        link: &dyn DetachLink,
        opts: DetachOptions,
    ) -> Result<DetachOutcome> {
        // As `quiesce`: before the coordinator mutex, so no GC call starts
        // after the final cut.
        self.begin_gc_close();
        self.begin_close(opts.publish_bound.unwrap_or(Duration::ZERO));
        let final_seq = {
            let mut co = self.inner.lock_coord();
            match self.inner.commit(&mut co, true, None, false)? {
                CommitOutcome::Committed { commit_seq, .. } => commit_seq,
                CommitOutcome::Fenced => return Ok(DetachOutcome::Fenced),
                CommitOutcome::Claiming => return Ok(DetachOutcome::Claiming),
                CommitOutcome::Held => return Ok(DetachOutcome::Held),
                CommitOutcome::Idle => {
                    return Err(Error::invalid("a forced final cut answered Idle"));
                }
            }
        };
        let left = |why| DetachOutcome::LeftToExpire {
            final_seq,
            unpublished_bytes: self.async_status().unsynced_bytes,
            why,
        };
        let Some(bound) = opts.publish_bound else {
            return Ok(left(ExpireReason::NoWait));
        };
        match link.drain(final_seq, bound) {
            Ok(Drained::Done) => {}
            Ok(Drained::TimedOut) => return Ok(left(ExpireReason::TimedOut)),
            Err(e) => {
                if matches!(self.inner.authority.fence(), FenceState::Fenced) {
                    // Another epoch took the lease meanwhile: there is
                    // nothing of ours to release.
                    return Ok(DetachOutcome::Fenced);
                }
                tracing::warn!(error = %e, final_seq = final_seq.0, "detach: publication stopped, the lease is left to expire");
                return Ok(left(ExpireReason::DrainFailed));
            }
        }
        match link.release() {
            Ok(()) => Ok(DetachOutcome::Released { final_seq }),
            Err(e) => {
                tracing::warn!(error = %e, final_seq = final_seq.0, "detach: release failed, the lease is left to expire");
                Ok(left(ExpireReason::ReleaseFailed))
            }
        }
    }
}
