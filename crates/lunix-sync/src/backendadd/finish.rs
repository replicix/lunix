//! Steps 5c and 5d: the CONFIG, the confirmation, the end.
//!
//! The session stays `Claiming` through the CONFIG's install (M-3): the lease
//! is confirmed only after it, so the fence keeps parking writes, nothing cuts,
//! and the first commit another host sees above our EPOCH is the CONFIG that
//! names the backend.
//!
//! # 5c, `commit_config`
//!
//! 1. The intent `ConfigPut{config_slot}` (`claimed.seq() + 1`), durable, then
//!    `backendadd.after_intent_config`.
//! 2. `seal(Config{..})` under the hold: `config_version` is the newest local
//!    CONFIG's plus 1 (N-6; `1` for a first add, S-11), one backend (the
//!    normalised URL, role authority, `InSync`, `since_seq` = the slot) and
//!    `authority` = the backend id (S-6: the EPOCH names none). The sealed
//!    bytes **stay in the session** across a stuck PUT (M-3): the retry puts
//!    the same bytes, never a second seal.
//! 3. The PUT on the bucket first (`Lane::Flush`): created, or `Exists` with
//!    our bytes, goes on; an ambiguous outcome is `Stuck`; an occupant of an
//!    equal or higher epoch calls `Authority::note_commit_lost` and stops
//!    typed (`Fenced`); a lower-epoch occupant is `adopt`ed, the flip claims
//!    again on top of it and a new CONFIG follows (`ConfigSlotOccupied`, see
//!    `resume.rs`). `backendadd.after_config_put`.
//! 4. `install`, then `backendadd.after_config`: the local chain names the
//!    backend. The fence still reads `Claiming`.
//!
//! # 5d, `complete`
//!
//! `Publisher::begin` at the parent of our own EPOCH, seeded with the baseline
//! read under the hold (M-1, M-2): its one GET of the base commit is the last
//! network step that can fail, so it runs **before** the lease is confirmed
//! (review 27 M-1, an amendment of design 15.3 B8: the order is begin, then
//! confirm, so that no fallible bucket call is left between a `Live` fence and
//! the hold's release). Then `Authority::confirm` (`backendadd.after_confirm`),
//! then `Publisher::confirm` (local only: the publisher confirms the EPOCH and
//! the CONFIG by GET, N-4: the publisher writes the head). Then the intent
//! `Finishing`, the hold and the copy's pins dropped (cuts resume: the first
//! FULL follows the CONFIG, its ids from `(epoch << 40) | 1`),
//! `backendadd.after_mode`, the eviction seam (step 6, `EvictionSwitch`), the
//! intent cleared, `backendadd.after_done`.
//!
//! [`BackendAdd::finish`] then hands the authority and the publisher to the
//! caller (S-9): the renewer belongs to the authority, so the session's drop
//! stops nothing.

use bytes::Bytes;
use lunix_format::commit::{Backend as CfgBackend, BackendRole, BackendState, Commit};
use lunix_format::{paths, CommitSeq};
use lunix_iface::sync::{AuthorityState, ConfigSpec, ControlKind, SealedControl};
use lunix_s3::{is_transient, Created, Lane};

use super::config::AddEngine;
use super::error::AddError;
use super::intent::Phase;
use super::session::{BackendAdd, Lease, Progress, Stage};
use super::status::{AddStatus, StatusPhase, StuckReason};
use crate::chain::{ReconciledTip, COMMIT_GET_CAP};
use crate::lease::Authority;
use crate::publish::{PublishState, Publisher};

/// How far 5c got; each step complete with its crash point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ConfigAt {
    /// Nothing written.
    Start,
    /// The `ConfigPut` intent is durable.
    Intent,
    /// `after_intent_config` returned.
    Pointed,
    /// The CONFIG is sealed and its bytes kept.
    Sealed,
    /// The PUT is confirmed and `after_config_put` returned.
    Put,
}

/// How far 5d got; each step complete with its crash point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum EndAt {
    /// Nothing done.
    Start,
    /// The publisher began (`Backlog`, seeded; the lease is not confirmed).
    Begun,
    /// The lease is confirmed and `after_confirm` returned.
    Confirmed,
    /// The publisher is `Live`.
    Live,
    /// The intent says `Finishing`.
    Marked,
    /// The hold and the pins are dropped.
    Released,
    /// `after_mode` returned.
    Pointed,
    /// The eviction seam was called (step 6).
    Switched,
    /// The intent is cleared.
    Cleared,
}

/// What the add hands the caller: the lease (its renewer runs on) and the
/// publisher (live, with the EPOCH and the CONFIG as its first entries).
#[derive(Debug)]
pub struct Finished {
    /// The confirmed authority; the volume's wrappers hold a clone.
    pub authority: Authority,
    /// The live publisher.
    pub publisher: Publisher,
    /// The CONFIG's slot.
    pub config_slot: CommitSeq,
    /// The figures at the end.
    pub status: AddStatus,
}

impl BackendAdd {
    /// Step 5c (module docs). Idempotent per sub-step. The hold is kept
    /// whatever happens: past the `EpochPut` intent nothing releases it.
    ///
    /// # Errors
    /// `OutOfOrder`, `NotLeased`, `Intent`, `Control` (seal, install), `Store`,
    /// `Local`, `Point`.
    pub(crate) fn commit_config(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError> {
        self.live()?;
        match self.stage {
            Stage::Claiming | Stage::Config => {}
            Stage::ConfigInstalled | Stage::Ending | Stage::Done => {
                return Ok(self.config_installed());
            }
            Stage::Preflight
            | Stage::Bucket
            | Stage::Lease
            | Stage::Leased
            | Stage::Copy
            | Stage::CopyDone
            | Stage::Barrier
            | Stage::Committed
            | Stage::Flip => {
                return Err(AddError::OutOfOrder {
                    wanted: "the EPOCH to be claimed",
                })
            }
        }
        self.stage = Stage::Config;
        self.status.phase = StatusPhase::Claiming;
        if self.config_at == ConfigAt::Start {
            self.write_config_intent()?;
            self.config_at = ConfigAt::Intent;
        }
        if self.config_at == ConfigAt::Intent {
            point!(self.deps.ports.points, "backendadd.after_intent_config")?;
            self.config_at = ConfigAt::Pointed;
        }
        if self.config_at == ConfigAt::Pointed {
            self.seal_config(engine)?;
            self.config_at = ConfigAt::Sealed;
        }
        if self.config_at == ConfigAt::Sealed {
            if let Some(reason) = self.put_config()? {
                if reason == StuckReason::ConfigSlotOccupied {
                    // The resume driver's row: adopt, claim again, new CONFIG.
                    if let Some(stop) = self.adopt_config_occupant(engine)? {
                        self.status.stop_reason = Some(stop);
                        return Ok(Progress::Stuck { reason: stop });
                    }
                    self.status.stop_reason = None;
                    return self.flip(engine);
                }
                self.status.stop_reason = Some(reason);
                return Ok(Progress::Stuck { reason });
            }
            self.status.stop_reason = None;
            point!(self.deps.ports.points, "backendadd.after_config_put")?;
            self.config_at = ConfigAt::Put;
        }
        // `ConfigAt::Put`: the bytes are on the bucket; the local install.
        self.install_config(engine)?;
        point!(self.deps.ports.points, "backendadd.after_config")?;
        self.stage = Stage::ConfigInstalled;
        Ok(self.config_installed())
    }

    pub(super) fn config_installed(&self) -> Progress {
        Progress::ConfigInstalled {
            slot: self.config_slot.map_or(0, |s| s.0),
        }
    }

    /// Step 5d (module docs). Idempotent per sub-step.
    ///
    /// # Errors
    /// `OutOfOrder`, `Confirm`, `Publish`, `Intent`, `Local`, `Point`.
    pub(crate) fn complete(&mut self, _engine: &dyn AddEngine) -> Result<Progress, AddError> {
        self.live()?;
        match self.stage {
            Stage::ConfigInstalled | Stage::Ending => {}
            Stage::Done => return Ok(self.done()),
            Stage::Preflight
            | Stage::Bucket
            | Stage::Lease
            | Stage::Leased
            | Stage::Copy
            | Stage::CopyDone
            | Stage::Barrier
            | Stage::Committed
            | Stage::Flip
            | Stage::Claiming
            | Stage::Config => {
                return Err(AddError::OutOfOrder {
                    wanted: "the CONFIG to be installed",
                })
            }
        }
        self.stage = Stage::Ending;
        self.status.phase = StatusPhase::Finishing;
        if self.end_at == EndAt::Start {
            // The only bucket call left (the base GET) runs while the fence
            // still reads `Claiming`: a failure leaves the volume parked, not
            // `Live` with the hold in force (review 27 M-1).
            self.begin_publisher()?;
            self.end_at = EndAt::Begun;
        }
        if self.end_at == EndAt::Begun {
            let claimed = self.claimed.as_ref().ok_or(AddError::OutOfOrder {
                wanted: "the EPOCH claim",
            })?;
            let authority = self.authority().ok_or(AddError::NotLeased)?;
            authority.confirm(claimed.token())?;
            point!(self.deps.ports.points, "backendadd.after_confirm")?;
            self.end_at = EndAt::Confirmed;
        }
        if self.end_at == EndAt::Confirmed {
            self.confirm_publisher()?;
            self.end_at = EndAt::Live;
        }
        if self.end_at == EndAt::Live {
            self.write_finishing()?;
            self.end_at = EndAt::Marked;
        }
        if self.end_at == EndAt::Marked {
            // Cuts resume from here, and the copy's pins are no longer needed:
            // the publisher's own cover the chain.
            let since = self.barrier.as_ref().map(|b| b.since_sample());
            self.hold = None;
            self.deps.pins.drop_holds();
            if let Some(since) = since {
                let took = self.deps.lease.clock.monotonic().saturating_sub(since);
                self.status.barrier_time = Some(took);
            }
            self.end_at = EndAt::Released;
        }
        if self.end_at == EndAt::Released {
            point!(self.deps.ports.points, "backendadd.after_mode")?;
            self.end_at = EndAt::Pointed;
        }
        if self.end_at == EndAt::Pointed {
            // Step 6: the backend is `InSync` by definition (G18). The intent
            // is still there: a failed switch is run again by the restart.
            let keep = self
                .intent
                .as_ref()
                .map(super::intent::Intent::keep_store)
                .ok_or(AddError::OutOfOrder {
                    wanted: "the intent",
                })?;
            self.deps
                .eviction
                .enable(super::eviction::role_of(keep))
                .map_err(AddError::Eviction)?;
            self.end_at = EndAt::Switched;
        }
        if self.end_at == EndAt::Switched {
            self.deps.ports.intents.clear()?;
            self.end_at = EndAt::Cleared;
        }
        point!(self.deps.ports.points, "backendadd.after_done")?;
        self.stage = Stage::Done;
        self.status.phase = StatusPhase::Done;
        Ok(self.done())
    }

    pub(super) fn done(&self) -> Progress {
        Progress::Done {
            config_slot: self.config_slot.map_or(0, |s| s.0),
        }
    }

    /// Hands the lease and the publisher to the caller (S-9). Call it after
    /// [`Progress::Done`]; before that the session is given back unchanged.
    ///
    /// # Errors
    /// The session itself, when the add is not done.
    pub fn finish(mut self) -> Result<Finished, Box<BackendAdd>> {
        if self.stage != Stage::Done {
            return Err(Box::new(self));
        }
        let Some(config_slot) = self.config_slot else {
            return Err(Box::new(self));
        };
        let lease = std::mem::replace(&mut self.lease, Lease::None);
        let publisher = self.publisher.take();
        match (lease, publisher) {
            (Lease::Armed(authority), Some(publisher)) => Ok(Finished {
                authority,
                publisher,
                config_slot,
                status: self.status(),
            }),
            (lease, publisher) => {
                self.lease = lease;
                self.publisher = publisher;
                Err(Box::new(self))
            }
        }
    }

    fn write_config_intent(&mut self) -> Result<(), AddError> {
        let claimed = self.claimed.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the EPOCH claim",
        })?;
        let slot = claimed
            .seq()
            .next()
            .map_err(|e| AddError::Local(e.into()))?;
        let (mark, lease_epoch) = match self.intent.as_ref().map(|i| i.phase()) {
            Some(Phase::EpochPut { mark, lease_epoch })
            | Some(Phase::ConfigPut {
                mark, lease_epoch, ..
            }) => (mark, lease_epoch),
            _ => {
                return Err(AddError::OutOfOrder {
                    wanted: "the EpochPut intent",
                })
            }
        };
        let intent = self.intent.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "preflight",
        })?;
        let next = intent.with_phase(Phase::ConfigPut {
            mark,
            lease_epoch,
            config_slot: slot.0,
        })?;
        self.deps.ports.intents.store(&next)?;
        self.intent = Some(next);
        self.config_slot = Some(slot);
        Ok(())
    }

    fn write_finishing(&mut self) -> Result<(), AddError> {
        let intent = self.intent.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "preflight",
        })?;
        let Phase::ConfigPut {
            mark,
            lease_epoch,
            config_slot,
        } = intent.phase()
        else {
            // A retry after the record was written.
            return match intent.phase() {
                Phase::Finishing { .. } => Ok(()),
                _ => Err(AddError::OutOfOrder {
                    wanted: "the ConfigPut intent",
                }),
            };
        };
        let next = intent.with_phase(Phase::Finishing {
            mark,
            lease_epoch,
            config_slot,
        })?;
        self.deps.ports.intents.store(&next)?;
        self.intent = Some(next);
        Ok(())
    }

    /// The CONFIG's `config_version`: the newest CONFIG or TRANSFER of the
    /// local chain plus 1; 1 when there is none (N-6).
    fn next_config_version(&self) -> Result<u64, AddError> {
        let ports = &self.deps.ports;
        let mut seqs: Vec<CommitSeq> = ports
            .commits
            .list()
            .map_err(AddError::Local)?
            .into_iter()
            .map(|c| c.seq)
            .collect();
        seqs.sort_unstable();
        for &seq in seqs.iter().rev() {
            let bytes = ports.commits.get(seq).map_err(AddError::Local)?;
            let version = match ports
                .codec
                .open_commit(seq, &bytes)
                .map_err(AddError::Local)?
            {
                Commit::Config(c) => c.config_version,
                Commit::Transfer(t) => t.config_version,
                Commit::Full(_) | Commit::Delta(_) | Commit::Epoch(_) => continue,
            };
            return version.checked_add(1).ok_or(AddError::Invariant {
                what: "config_version cannot rise",
            });
        }
        Ok(1)
    }

    fn seal_config(&mut self, engine: &dyn AddEngine) -> Result<(), AddError> {
        if self.config_sealed.is_some() {
            return Ok(());
        }
        let slot = self.config_slot.ok_or(AddError::OutOfOrder {
            wanted: "the CONFIG slot",
        })?;
        let authority = self.authority().cloned().ok_or(AddError::NotLeased)?;
        let intent = self.intent.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "preflight",
        })?;
        let config = ConfigSpec {
            config_version: self.next_config_version()?,
            detached: false,
            authority: intent.backend_id().to_owned(),
            policy_ver: 0,
            backends: vec![CfgBackend {
                id: intent.backend_id().to_owned(),
                url: intent.url().to_owned(),
                role: BackendRole::Authority,
                state: BackendState::InSync,
                since_seq: slot,
            }],
            policy: Vec::new(),
        };
        let hold = self.hold.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the control hold",
        })?;
        let sealed = engine
            .seal(
                hold,
                ControlKind::Config {
                    slot,
                    epoch: authority.epoch(),
                    config,
                },
            )
            .map_err(|source| AddError::Control {
                op: "seal the CONFIG",
                source,
            })?;
        self.config_sealed = Some(sealed);
        Ok(())
    }

    /// The PUT. `Some(reason)` is a typed stop with the hold and the sealed
    /// bytes kept.
    fn put_config(&mut self) -> Result<Option<StuckReason>, AddError> {
        let sealed = self.config_sealed.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the sealed CONFIG",
        })?;
        let data = &self.deps.lease.data;
        let key = data
            .volume_key(&paths::commit(sealed.seq()))
            .map_err(AddError::Store)?;
        match data.put_create(&key, Bytes::copy_from_slice(sealed.bytes()), Lane::Flush) {
            Ok(Created::Created) => Ok(None),
            Ok(Created::Exists { .. }) => self.judge_occupant(sealed, &key),
            Err(source) if is_transient(&source) => {
                tracing::warn!(error = %source, "the CONFIG PUT is ambiguous; the hold is kept");
                Ok(Some(StuckReason::Ambiguous))
            }
            Err(source) => Err(AddError::Store(source)),
        }
    }

    /// 412 on the CONFIG slot: ours (a retried or late PUT that landed), a
    /// rival of an equal or higher epoch (this tenure lost), or an earlier
    /// tenure's.
    fn judge_occupant(
        &self,
        sealed: &SealedControl,
        key: &lunix_s3::ObjectKey,
    ) -> Result<Option<StuckReason>, AddError> {
        let got = match self.deps.lease.data.get(key, COMMIT_GET_CAP) {
            Ok(g) => g,
            Err(source) if is_transient(&source) => return Ok(Some(StuckReason::Ambiguous)),
            // A vanished occupant: the next PUT decides.
            Err(lunix_iface::Error::NotFound { .. }) => return Ok(Some(StuckReason::Ambiguous)),
            Err(source) => return Err(AddError::Store(source)),
        };
        if got.body.as_ref() == sealed.bytes() {
            return Ok(None);
        }
        // A body that does not authenticate or decode is a foreign occupant,
        // not a failed bucket call: a typed stop with the hold kept.
        let Ok(occupant) = self.deps.ports.codec.open_commit(sealed.seq(), &got.body) else {
            return Ok(Some(StuckReason::OccupantNotChild));
        };
        let theirs = occupant.common().epoch;
        let authority = self.authority().ok_or(AddError::NotLeased)?;
        if theirs >= authority.epoch() {
            authority.note_commit_lost(theirs);
            Ok(Some(StuckReason::Fenced))
        } else {
            Ok(Some(StuckReason::ConfigSlotOccupied))
        }
    }

    fn install_config(&mut self, engine: &dyn AddEngine) -> Result<(), AddError> {
        let Some(sealed) = self.config_sealed.as_ref() else {
            // Installed by an earlier call.
            return Ok(());
        };
        let hold = self.hold.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the control hold",
        })?;
        engine
            .install(hold, sealed)
            .map_err(|source| AddError::Control {
                op: "install the CONFIG",
                source,
            })?;
        self.config_sealed = None;
        Ok(())
    }

    /// `Publisher::begin` at the parent of our own EPOCH, seeded with the
    /// baseline read under the hold (M-1). The EPOCH's parent is on the bucket
    /// by construction (5a put it, or the claim adopted it). Needs no `Live`
    /// fence.
    fn begin_publisher(&mut self) -> Result<(), AddError> {
        let claimed = self.claimed.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the EPOCH claim",
        })?;
        let publisher = self.publisher.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the publisher",
        })?;
        match publisher.state() {
            PublishState::Idle => {
                let parent =
                    CommitSeq(claimed.seq().0.checked_sub(1).ok_or(AddError::Invariant {
                        what: "an EPOCH at slot 0",
                    })?);
                let ports = &self.deps.ports;
                let bytes = ports.commits.get(parent).map_err(AddError::Local)?;
                let common = *ports
                    .codec
                    .open_commit(parent, &bytes)
                    .map_err(AddError::Local)?
                    .common();
                let base = ReconciledTip::new(parent, common, ports.codec.object_hash(&bytes));
                let baseline = self.baseline.ok_or(AddError::OutOfOrder {
                    wanted: "the baseline read under the hold",
                })?;
                publisher.begin(&base, baseline)?;
                Ok(())
            }
            PublishState::Backlog | PublishState::Live => Ok(()),
            state @ (PublishState::Stopped(_) | PublishState::Fenced | PublishState::Dead) => {
                Err(AddError::PublisherStopped { state })
            }
        }
    }

    /// `Publisher::confirm` (the lease is confirmed; no bucket call).
    fn confirm_publisher(&mut self) -> Result<(), AddError> {
        let claimed = self.claimed.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the EPOCH claim",
        })?;
        let publisher = self.publisher.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the publisher",
        })?;
        match publisher.state() {
            PublishState::Backlog => publisher.confirm(claimed.token())?,
            PublishState::Live => {}
            PublishState::Idle => {
                return Err(AddError::OutOfOrder {
                    wanted: "a publisher that began",
                })
            }
            state @ (PublishState::Stopped(_) | PublishState::Fenced | PublishState::Dead) => {
                return Err(AddError::PublisherStopped { state })
            }
        }
        Ok(())
    }
}
