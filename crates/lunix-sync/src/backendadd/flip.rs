//! Step 5b: health, the flip and the EPOCH. From the `EpochPut` intent on
//! nothing is released: a request may be in flight that the process cannot
//! prove will never land (M-3), so the hold stays, the claim's first sealed
//! bytes stay, and a drop leaks the hold (`BackendAdd`'s `Drop`).
//!
//! # Order (design 15.3 B5, B6)
//!
//! 1. **Pre-flip health** (S-1), every failure still abandons the barrier
//!    (nothing is announced): the lease is renewed once and must keep
//!    `AddConfig::min_validity` (half of its validity by default) after that;
//!    its fence must read `Claiming` (a latched authority is never armed: the
//!    next copy round re-acquires); the engine's waker is set; the hold
//!    budget is checked a last time; `EngineAdmitted::baseline` is read under
//!    the hold (M-2); then `Publisher::open` (idle, local reads only).
//! 2. The intent `EpochPut{lease_epoch}`, durable, then
//!    `backendadd.after_intent_epoch`. **The point of no return.**
//! 3. **The flip**: the wrappers are armed, the pins, the pressure and the
//!    observer first and the authority last ([`SwitchAuthority::arm_last`]
//!    refuses otherwise). The fence reads `Claiming` from here: writes park
//!    (they get `EROFS` if the lease runs out, one way until a restart,
//!    `AddStatus::outage_exposure`), reads go on, local GC and every
//!    destructive step stay inert (I12).
//! 4. `EpochClaim::claim` at the slot after the local tip with
//!    `authority: None` in the EPOCH body (S-6: the CONFIG names the
//!    authority). A lower-epoch EPOCH or CONFIG occupant is adopted first.
//!    `Claimed::raise_pins` raises the floor and `max_epoch` together, after
//!    the install. `backendadd.after_epoch`.
//!
//! The step ends **held in `Claiming`**: no `Publisher::begin`, no `confirm`
//! (they come after the CONFIG, M-1/M-3).
//!
//! # Stuck, not failed
//!
//! The outcomes of the claim that a retry can lift, or that only a restart or
//! the operator can resolve, answer [`Progress::Stuck`] with the hold kept.
//! The claim's first seal of a slot is kept across calls by [`SealMemo`], so a
//! retry puts the same bytes (a re-seal would meet our own landed EPOCH as an
//! equal-epoch rival and fence ourselves).

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use lunix_iface::sync::{
    AuthorityState, ControlCommits, ControlHold, ControlKind, FenceState, SealedControl,
};
use lunix_iface::{Error, Result as IfaceResult};

use super::config::AddEngine;
use super::error::AddError;
use super::intent::Phase;
use super::points::AddPoints;
use super::session::{BackendAdd, Progress, Stage};
use super::status::{BarrierAbort, StatusPhase, StuckReason};
use super::switch::EngineAdmitted;
use crate::chain::{ClaimError, ClaimPoints, EpochClaim, ReconciledTip, MAX_CLAIM_ROUNDS};
use crate::lease::{Authority, RenewOutcome};
use crate::publish::{PublishConfig, PublishDeps, Publisher};

/// How far the flip got; each step complete with its crash point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum FlipAt {
    /// Nothing written.
    Start,
    /// The `EpochPut` intent is durable; `after_intent_epoch` has not
    /// returned.
    Intent,
    /// `after_intent_epoch` returned.
    Pointed,
    /// The wrappers are armed.
    Armed,
    /// The claim succeeded; the pins are not raised yet.
    Claimed,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The add's hook as the claim's: M5's `epoch.*` points ride it.
struct ClaimHook<'a>(&'a dyn AddPoints);

impl ClaimPoints for ClaimHook<'_> {
    fn hit(&self, name: &'static str) -> Result<(), Error> {
        self.0.hit(name)
    }
}

/// The engine's control calls with the first seal of an EPOCH slot kept: the
/// claim of the next step gets the same bytes back.
struct SealMemo<'a> {
    inner: &'a dyn ControlCommits,
    memo: &'a Mutex<Option<SealedControl>>,
}

impl ControlCommits for SealMemo<'_> {
    fn hold(&self) -> IfaceResult<ControlHold> {
        self.inner.hold()
    }

    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> IfaceResult<SealedControl> {
        if let ControlKind::Epoch { slot, .. } = &kind {
            if let Some(kept) = lock(self.memo).as_ref() {
                if kept.seq() == *slot {
                    return Ok(kept.clone());
                }
            }
        }
        let is_epoch = matches!(kind, ControlKind::Epoch { .. });
        let sealed = self.inner.seal(hold, kind)?;
        if is_epoch {
            *lock(self.memo) = Some(sealed.clone());
        }
        Ok(sealed)
    }

    fn install(
        &self,
        hold: &ControlHold,
        sealed: &SealedControl,
    ) -> IfaceResult<lunix_format::CommitSeq> {
        let seq = self.inner.install(hold, sealed)?;
        *lock(self.memo) = None;
        Ok(seq)
    }

    fn adopt(
        &self,
        hold: &ControlHold,
        seq: lunix_format::CommitSeq,
        bytes: &[u8],
    ) -> IfaceResult<lunix_format::CommitSeq> {
        let seq = self.inner.adopt(hold, seq, bytes)?;
        *lock(self.memo) = None;
        Ok(seq)
    }
}

impl BackendAdd {
    /// Step 5b (module docs). Idempotent per sub-step: a retry continues where
    /// the session stands. Before the `EpochPut` intent a failure abandons the
    /// barrier first; from the intent on the hold is kept whatever happens.
    ///
    /// # Errors
    /// `NotWired`, `NotLeased`, `NotClaiming`, `Publish`, `Intent`, `Arm`,
    /// `Claim` (an outcome that is no typed stop), `Point`.
    pub fn flip(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError> {
        let out = self.flip_inner(engine);
        self.pre_flip_exit(&out);
        out
    }

    fn flip_inner(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError> {
        self.live()?;
        match self.stage {
            Stage::Committed | Stage::Flip => {}
            Stage::Claiming
            | Stage::Config
            | Stage::ConfigInstalled
            | Stage::Ending
            | Stage::Done => return Ok(self.epoch_claimed()),
            Stage::Preflight
            | Stage::Bucket
            | Stage::Lease
            | Stage::Leased
            | Stage::Copy
            | Stage::CopyDone
            | Stage::Barrier => {
                return Err(AddError::OutOfOrder {
                    wanted: "5a to be over",
                })
            }
        }
        if self.deps.flip.is_none() {
            return Err(AddError::NotWired {
                what: "the flip's wrappers and stores",
            });
        }
        if self.flip_at == FlipAt::Start && self.resumed.is_some() {
            // A resume is past the point of no return: nothing is abandoned
            // and the hold is never released, whatever the lease says.
            if let Some(reason) = self.prepare_resume(engine)? {
                self.status.stop_reason = Some(reason);
                return Ok(Progress::Stuck { reason });
            }
            self.status.stop_reason = None;
            self.stage = Stage::Flip;
            self.flip_at = FlipAt::Intent;
        }
        if self.flip_at == FlipAt::Start {
            match self.prepare_flip(engine) {
                Ok(None) => {}
                Ok(Some(cause)) => return self.abandon_barrier(cause),
                Err(e) => {
                    self.release_barrier()?;
                    self.count_abort()?;
                    return Err(e);
                }
            }
            self.stage = Stage::Flip;
            self.flip_at = FlipAt::Intent;
        }
        if self.flip_at == FlipAt::Intent {
            point!(self.deps.ports.points, "backendadd.after_intent_epoch")?;
            self.flip_at = FlipAt::Pointed;
        }
        if self.flip_at == FlipAt::Pointed {
            self.arm_flip()?;
            self.flip_at = FlipAt::Armed;
        }
        if self.flip_at == FlipAt::Armed {
            if let Some(reason) = self.claim_epoch(engine)? {
                self.status.stop_reason = Some(reason);
                return Ok(Progress::Stuck { reason });
            }
            self.status.stop_reason = None;
            self.flip_at = FlipAt::Claimed;
        }
        // `FlipAt::Claimed`: the floor and `max_epoch` rise together, after the
        // install.
        {
            let claimed = self.claimed.as_ref().ok_or(AddError::OutOfOrder {
                wanted: "the EPOCH claim",
            })?;
            let hook = ClaimHook(&*self.deps.ports.points);
            claimed
                .raise_pins(&*self.deps.ports.dir, &hook)
                .map_err(claim_error)?;
        }
        point!(self.deps.ports.points, "backendadd.after_epoch")?;
        self.stage = Stage::Claiming;
        Ok(self.epoch_claimed())
    }

    /// The publisher's state, once the flip built it (it stays `Idle` until the
    /// CONFIG: no `begin` before it).
    pub fn publisher_state(&self) -> Option<crate::publish::PublishState> {
        self.publisher.as_ref().map(Publisher::state)
    }

    pub(super) fn epoch_claimed(&self) -> Progress {
        Progress::EpochClaimed {
            seq: self.claimed.as_ref().map_or(0, |c| c.seq().0),
        }
    }

    /// S-1: one renewal, the validity it leaves, the fence reading `Claiming`
    /// and the engine's waker. `Some(cause)` is a lease that cannot carry the
    /// flip.
    ///
    /// # Errors
    /// [`AddError::NotClaiming`] for a lease that reads `Live`.
    pub(super) fn lease_health(
        &self,
        engine: &dyn AddEngine,
        authority: &Authority,
    ) -> Result<Option<BarrierAbort>, AddError> {
        // One renewal now; what is left must carry the whole flip.
        if authority.renew_once() == RenewOutcome::Fenced {
            return Ok(Some(BarrierAbort::Fenced));
        }
        let clock = self.deps.lease.clock.clone();
        // A lease that reports no deadline carries nothing: fail closed.
        let remaining = authority
            .valid_until()
            .unwrap_or(Duration::ZERO)
            .saturating_sub(clock.monotonic());
        let min = self
            .cfg
            .min_validity
            .unwrap_or_else(|| self.deps.lease.config.validity() / 2);
        if remaining < min {
            return Ok(Some(BarrierAbort::Validity));
        }
        match authority.fence() {
            FenceState::Claiming => {}
            FenceState::Fenced => return Ok(Some(BarrierAbort::Fenced)),
            FenceState::Fencing { .. } => return Ok(Some(BarrierAbort::Validity)),
            state @ FenceState::Live => return Err(AddError::NotClaiming { state }),
        }
        // Set once; a second call (a retried step) is ignored.
        let _already_set = !authority.set_waker(engine.waker());
        Ok(None)
    }

    /// The baseline read under the hold (M-2) and the idle publisher.
    pub(super) fn open_publisher(
        &mut self,
        engine: &dyn AddEngine,
        authority: &Authority,
    ) -> Result<(), AddError> {
        let flip = self.deps.flip.clone().ok_or(AddError::NotWired {
            what: "the flip's wrappers and stores",
        })?;
        // Under the hold: no cut moves bytes between the two figures.
        if self.baseline.is_none() {
            self.baseline = Some(EngineAdmitted::baseline(
                || engine.admitted_bytes(),
                || engine.journal_charged(),
            ));
        }
        if self.publisher.is_none() {
            let d = &self.deps;
            let publisher = Publisher::open(
                PublishDeps {
                    backend: d.lease.data.clone(),
                    auth: authority.clone(),
                    clock: d.lease.clock.clone(),
                    commits: d.ports.commits.clone(),
                    codec: d.ports.codec.clone(),
                    dir: d.ports.dir.clone(),
                    gc: flip.gc.clone(),
                    local: d.local.clone(),
                    admitted: flip.admitted.clone(),
                    hint: flip.hint.clone(),
                    points: flip.publish_points.clone(),
                },
                PublishConfig::for_backend(self.cfg.unsynced_max, &d.lease.data),
            )?;
            self.publisher = Some(publisher);
        }
        Ok(())
    }

    /// S-1, the baseline, the publisher and the `EpochPut` intent. `Some(cause)`
    /// abandons the barrier.
    fn prepare_flip(&mut self, engine: &dyn AddEngine) -> Result<Option<BarrierAbort>, AddError> {
        let since = self.since()?;
        let authority = self.authority().cloned().ok_or(AddError::NotLeased)?;
        if let Some(cause) = self.lease_health(engine, &authority)? {
            return Ok(Some(cause));
        }
        if self.over_budget(since) {
            return Ok(Some(BarrierAbort::Budget));
        }
        self.open_publisher(engine, &authority)?;
        let mark = self
            .barrier
            .as_ref()
            .and_then(|b| b.mark())
            .ok_or(AddError::OutOfOrder {
                wanted: "the barrier's mark",
            })?;
        let intent = self.intent.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "preflight",
        })?;
        let next = intent.with_phase(Phase::EpochPut {
            mark,
            lease_epoch: authority.epoch().0,
        })?;
        // A store that fails may still have renamed the record into place (the
        // directory `fsync` is what failed): until a store answers, the disk
        // may say `EpochPut` while memory says `Barrier` (review 27 S-3).
        self.intent_unsure = true;
        self.deps.ports.intents.store(&next)?;
        self.intent_unsure = false;
        self.intent = Some(next);
        Ok(None)
    }

    /// The flip itself: pins, pressure, observer, then the authority.
    fn arm_flip(&mut self) -> Result<(), AddError> {
        let flip = self.deps.flip.clone().ok_or(AddError::NotWired {
            what: "the flip's wrappers and stores",
        })?;
        let (pins, pressure, observer) = {
            let p = self.publisher.as_ref().ok_or(AddError::OutOfOrder {
                wanted: "the publisher",
            })?;
            (p.pins(), p.pressure(), p.observer())
        };
        self.deps.pins.arm(pins)?;
        flip.pressure.arm(pressure)?;
        flip.observer.arm(observer)?;
        let authority = self.arm_authority()?;
        flip.authority
            .arm_last(&authority, &self.deps.pins, &flip.pressure, &flip.observer)?;
        self.status.phase = StatusPhase::Claiming;
        self.status.outage_exposure = true;
        Ok(())
    }

    /// B6: the claim. `Some(reason)` is a typed stop with the hold kept.
    fn claim_epoch(&mut self, engine: &dyn AddEngine) -> Result<Option<StuckReason>, AddError> {
        if self.claim_rounds >= MAX_CLAIM_ROUNDS {
            return Ok(Some(StuckReason::ClaimStarved));
        }
        let tip = self.local_tip_link()?;
        let authority = self.authority().cloned().ok_or(AddError::NotLeased)?;
        let hook = ClaimHook(&*self.deps.ports.points);
        let memo = SealMemo {
            inner: engine,
            memo: &self.seal_memo,
        };
        let hold = self.hold.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the control hold",
        })?;
        let mut claim = EpochClaim::new(
            &memo,
            &self.deps.lease.data,
            &*self.deps.ports.codec,
            &hook,
            self.deps.ports.dir.uuid(),
            authority.epoch(),
        );
        let result = claim.claim(hold, &tip);
        let rounds = claim.rounds();
        self.claim_rounds = self.claim_rounds.saturating_add(rounds);
        match result {
            Ok(claimed) => {
                self.claimed = Some(claimed);
                Ok(None)
            }
            Err(ClaimError::Ambiguous { source }) => {
                tracing::warn!(error = %source, "the EPOCH PUT is ambiguous; the hold is kept");
                Ok(Some(StuckReason::Ambiguous))
            }
            Err(ClaimError::ClaimStarved { .. }) => Ok(Some(StuckReason::ClaimStarved)),
            Err(ClaimError::NeedsReconcile { .. }) => Ok(Some(StuckReason::NeedsReconcile)),
            Err(ClaimError::Fenced { observed_epoch }) => {
                authority.note_commit_lost(observed_epoch);
                Ok(Some(StuckReason::Fenced))
            }
            Err(ClaimError::AuthorityMoved { .. }) => Ok(Some(StuckReason::AuthorityMoved)),
            Err(ClaimError::OccupantNotChild { .. }) => Ok(Some(StuckReason::OccupantNotChild)),
            Err(e) => Err(claim_error(e)),
        }
    }

    /// The local tip as the claim's reconciled tip: under the hold the local
    /// chain is the tip of the claim (the barrier's `tip_n`, or the last
    /// occupant an earlier call adopted).
    fn local_tip_link(&self) -> Result<ReconciledTip, AddError> {
        let ports = &self.deps.ports;
        let seq = ports
            .commits
            .tip()
            .map_err(AddError::Local)?
            .ok_or(AddError::EmptyLocalChain)?;
        let bytes = ports.commits.get(seq).map_err(AddError::Local)?;
        let commit = ports
            .codec
            .open_commit(seq, &bytes)
            .map_err(AddError::Local)?;
        Ok(ReconciledTip::new(
            seq,
            *commit.common(),
            ports.codec.object_hash(&bytes),
        ))
    }
}

/// A claim error that is no typed stop. A hook's `Err` is the process death.
fn claim_error(e: ClaimError) -> AddError {
    match e {
        ClaimError::Injected(source) => AddError::Point(source),
        other => AddError::Claim(other),
    }
}
