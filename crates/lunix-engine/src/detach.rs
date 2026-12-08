//! Detach with release (plan 02 M8 item 9).
//!
//! The engine cannot call the publisher or the lease, so the caller gives it a
//! [`DetachLink`]: `drain` waits until the authority has a given commit, and
//! `release` gives the lease up. [`Engine::detach_async`] cuts the final FULL
//! and decides, from what the lease and the link answer, between five
//! outcomes. Only [`DetachOutcome::Released`] says the bucket holds everything
//! and the lease is gone; every other one leaves the journal tail or the FULLs
//! on the local disk, to be published by the next attach (S-2).
//!
//! **No acknowledged write is left behind a `Released` (Fable M-1).** The
//! detach latches the write path before the cut (`Inner::latch_writes`: no
//! write takes a `write_seq` after it, new writes and writes the gate grants
//! later park and are failed or left by the caller with the engine), cuts in a
//! loop until a FULL covers `Journal::last_issued`, waits for the authority to
//! have that FULL, and re-checks under the coordinator mutex, which it keeps
//! across the release, that the chain tip is that FULL and nothing is still
//! charged to the journal.

use std::sync::atomic::Ordering;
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
    /// Called with no engine lock held.
    ///
    /// # Errors
    /// Anything that stops publication (a fence, a race, a shutdown): the
    /// lease is then left to expire.
    fn drain(&self, target: CommitSeq, bound: Duration) -> Result<Drained>;

    /// Gives the lease up. Called only after `drain` returned `Done` for the
    /// final commit, **under the coordinator mutex**: the tick, GC and every
    /// control call wait for it. The link must bound the call itself (a
    /// timeout on the lease store); the engine has no bound to give it. After
    /// it returned `Ok` the caller stops the coordinator, or the authority
    /// stops reading `Live` (see [`Engine::detach_async`]).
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
    /// The final cuts did not reach the end of the journal: a write failed
    /// (the journal is poisoned below it), the bound passed, or a cut made no
    /// progress. Acknowledged writes exist only in the local journal.
    JournalNotCovered,
    /// After the drain the chain tip was no longer the final FULL, or journal
    /// bytes were charged again: what the authority holds is not the whole
    /// volume.
    TipMoved,
}

/// How a detach ended. Never `Released` unless the final FULL covers every
/// write the journal ever issued, is on the authority, and the release
/// succeeded.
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
    /// The lease is `Fenced`: another epoch owns it. `final_seq` is the last
    /// FULL this detach cut (it is local, possibly part published), `None`
    /// when the fence was found before any cut. The journal tail stays local.
    Fenced {
        /// The newest final FULL cut by this detach, if any.
        final_seq: Option<CommitSeq>,
    },
    /// The attach is still `Claiming`: no final FULL, nothing sent, nothing
    /// closed.
    Claiming,
    /// A control hold lives (or the open is behind the rollback floor): no
    /// final FULL, nothing sent, nothing closed.
    Held,
}

impl Engine {
    /// Detaches a volume with a backend: ends GC, bounds ring waits, latches
    /// the write path, cuts final FULLs until the whole journal is covered,
    /// then publishes the last one and releases the lease through `link`
    /// within `opts.publish_bound`.
    ///
    /// **Precondition** (as `quiesce`): the ublk layer has stopped delivering
    /// requests, or the caller accepts that writes arriving meanwhile park for
    /// good: after the latch no write is admitted, and a write that waits is
    /// failed or left by the caller when it stops the engine, whatever the
    /// outcome.
    ///
    /// `Held`, `Claiming` and an already `Fenced` lease are answered before
    /// anything is closed or latched: the volume goes on as it was (review
    /// S2). Every other outcome has closed GC, bounded the ring waits and
    /// latched writes for good: the caller stops the volume.
    ///
    /// Nothing is sent with `--no-wait`. A failed or late publication, a
    /// journal that no cut could cover and a failed release leave the lease
    /// to expire; the local data is intact in each case.
    ///
    /// **After `Released` the caller must stop the coordinator, or the
    /// authority must stop reading `Live`**: the engine keeps the coordinator
    /// mutex across the release only, nothing in the engine refuses a cut after
    /// it (the write latch keeps the tick from cutting, a control or space cut
    /// is not covered by it), and a FULL cut with a released lease is a write
    /// the authority never sees (R-3).
    ///
    /// # Errors
    /// The cut's own failure (nothing is published then), or the lease
    /// refusing the cut's epoch. `Err` is terminal like every outcome that
    /// is not `Held`, `Claiming` or an already `Fenced` lease: it comes after
    /// GC was closed and the write path latched, and neither is restored. The
    /// caller stops the volume (drops the engine); it does not go on or retry
    /// (R-2).
    pub fn detach_async(
        &self,
        link: &dyn DetachLink,
        opts: DetachOptions,
    ) -> Result<DetachOutcome> {
        let started = self.inner.clock.monotonic();
        let mut final_seq: Option<CommitSeq> = None;
        let covered = {
            let mut co = self.inner.lock_coord();
            // Judged before anything is closed: a caller that gets one of
            // these retries or goes on with a volume that still works.
            if co.hold.is_some() || co.behind.is_some() {
                return Ok(DetachOutcome::Held);
            }
            match self.inner.authority.fence() {
                FenceState::Fenced => return Ok(DetachOutcome::Fenced { final_seq: None }),
                FenceState::Claiming => return Ok(DetachOutcome::Claiming),
                FenceState::Live | FenceState::Fencing { .. } => {}
            }
            // As `quiesce`: no GC call starts after the final cut (they read
            // the flag under this mutex).
            self.begin_gc_close();
            self.begin_close(opts.publish_bound.unwrap_or(Duration::ZERO));
            self.inner.latch_writes();
            // After the barrier of the latch every data number exists: the
            // cuts must reach this one, not a mark the journal takes later.
            co.latched_seq = Some(self.inner.journal.last_issued().0);
            loop {
                let before = co.tip.cut_seq;
                match self.inner.commit(&mut co, true, None, false)? {
                    CommitOutcome::Committed { commit_seq, .. } => final_seq = Some(commit_seq),
                    CommitOutcome::Fenced => return Ok(DetachOutcome::Fenced { final_seq }),
                    CommitOutcome::Claiming => return Ok(DetachOutcome::Claiming),
                    CommitOutcome::Held => return Ok(DetachOutcome::Held),
                    CommitOutcome::Idle => {
                        return Err(Error::invalid("a forced final cut answered Idle"));
                    }
                }
                if self.inner.journal_covered(&co) {
                    break true;
                }
                // Another cut only when this one moved the cut forward, and
                // within the publish bound: a poisoned write or a smaller cut
                // that cannot grow ends the loop with the journal uncovered.
                let late = opts
                    .publish_bound
                    .is_some_and(|b| self.inner.clock.monotonic().saturating_sub(started) >= b);
                if co.tip.cut_seq <= before || late {
                    break false;
                }
            }
        };
        let Some(final_seq) = final_seq else {
            return Err(Error::invalid("the final cut loop made no commit"));
        };
        let left = |why| DetachOutcome::LeftToExpire {
            final_seq,
            unpublished_bytes: self.async_status().unsynced_bytes,
            why,
        };
        if !covered {
            return Ok(left(ExpireReason::JournalNotCovered));
        }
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
                    return Ok(DetachOutcome::Fenced {
                        final_seq: Some(final_seq),
                    });
                }
                tracing::warn!(error = %e, final_seq = final_seq.0, "detach: publication stopped, the lease is left to expire");
                return Ok(left(ExpireReason::DrainFailed));
            }
        }
        // The last look, under the coordinator mutex, which is kept across
        // the release so no cut can follow it: what the authority holds is
        // the final FULL, and it is the whole journal.
        let released = {
            let co = self.inner.lock_coord();
            let whole = co.chain_tip.seq == final_seq
                && self.inner.journal_covered(&co)
                && self.inner.journal_charged.load(Ordering::Acquire) == 0;
            if whole {
                Some(link.release())
            } else {
                None
            }
        };
        match released {
            Some(Ok(())) => Ok(DetachOutcome::Released { final_seq }),
            Some(Err(e)) => {
                tracing::warn!(error = %e, final_seq = final_seq.0, "detach: release failed, the lease is left to expire");
                Ok(left(ExpireReason::ReleaseFailed))
            }
            None => {
                tracing::warn!(
                    final_seq = final_seq.0,
                    "detach: the chain moved or journal bytes are charged after the final cut, the lease is left to expire"
                );
                Ok(left(ExpireReason::TipMoved))
            }
        }
    }
}
