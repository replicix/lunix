//! The resume driver (C12): what the process that finds an intent past the
//! flip does, following the table of design 15.4.
//!
//! The plan ([`open_plan`](super::plan::open_plan)) says what the open is:
//!
//! * **Class A** (an `EpochPut` intent, no local commit has epoch > 0): the
//!   engine opens held and `Claiming` ([`SwitchAuthority::held_open`](super::SwitchAuthority)),
//!   the session takes the engine's initial hold, wins the lease at an epoch
//!   above the dead tenure's and arms the wrappers itself.
//! * **Class B** (the local tip is an EPOCH of the dead tenure, or a CONFIG a
//!   restart adopted): the lease is won **before** the engine opens
//!   ([`acquire_for_open`]; the engine refuses a tip epoch equal to the
//!   authority's) and the stack arms `SwitchAuthority` with it at open.
//! * **Class C** (a local CONFIG names the backend): the add only finishes
//!   ([`finish_resumed`]); the volume opens through the normal attach path of
//!   M13 and M16, which claims its own EPOCH.
//!
//! A held resume goes through the flip's own steps, with the same bytes and
//! the same crash points: the intent is rewritten `EpochPut{lease_epoch}` with
//! the new tenure's epoch (the plan reads a local tip epoch above the intent's
//! as damage), the wrappers are armed (idempotent for a class B authority that
//! was armed at open), [`EpochClaim::claim`](crate::chain::EpochClaim) adopts
//! whatever the dead tenure left at the slots after the local tip (its EPOCH,
//! its CONFIG) and writes the own EPOCH at the next one, then the CONFIG
//! (`config_version` = newest + 1), `Authority::confirm`, `Publisher::begin`
//! and `confirm` follow, as in the first run (M-1, M-3). Nothing is ever
//! abandoned or released past the point of no return: a lease that is not fit
//! is a typed stop with the hold kept.

use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlHold};

use super::config::{AddConfig, Ports};
use super::error::AddError;
use super::eviction::{role_of, EvictionSwitch};
use super::flip::FlipAt;
use super::intent::{Intent, IntentStore, Mark, Phase};
use super::lease::LeaseHolder;
use super::local;
use super::plan::{open_plan, ChainFacts, HeldClass, OpenPlan};
use super::session::{AddDeps, BackendAdd, Lease, Stage};
use super::status::{BarrierAbort, StatusPhase, StuckReason};
use super::url;
use crate::chain::COMMIT_GET_CAP;
use crate::lease::{Authority, Released};

/// A resume the session refused, with what the caller handed in given back.
pub struct ResumeRefused {
    /// Why.
    pub error: AddError,
    /// The engine's initial hold.
    pub hold: ControlHold,
    /// The class B lease, if one was passed.
    pub authority: Option<Authority>,
}

impl std::fmt::Debug for ResumeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResumeRefused")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// What a resumed session knows about its open.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Resumed {
    pub(super) class: HeldClass,
    pub(super) mark: Mark,
}

/// What an open does about an add in progress, from the durable state alone:
/// the intent, the local chain and the rollback floor. The stack calls it
/// before the engine opens.
///
/// # Errors
/// `Intent` for an intent that cannot be read or that no chain fits (the open
/// stops: nothing is guessed), `Local` for a store that cannot be read.
pub fn plan_for_open(
    dir: &dyn VolumeDir,
    commits: &dyn CommitStore,
    codec: &dyn CommitCodec,
    intents: &dyn IntentStore,
) -> Result<OpenPlan, AddError> {
    let intent = intents.load()?;
    let Some(intent) = intent else {
        return Ok(OpenPlan::NoAdd);
    };
    let desc = local::descriptor(dir)?;
    // S15 on resume too: an intent written before the preflight refused lean
    // keyed volumes would otherwise be taken up (review 30 N12).
    super::preflight::refuse_lean_keyed(desc.decoded.id_len, desc.decoded.crypto_mode)?;
    let floor = dir.rollback_floor().map_err(AddError::Local)?;
    let facts = ChainFacts::scan(commits, codec, floor)?.ok_or(AddError::EmptyLocalChain)?;
    Ok(open_plan(&desc.hash, Some(&intent), &facts)?)
}

/// The lease of a class B resume, won before the engine opens. The caller arms
/// `SwitchAuthority` with it at open and hands the same authority to
/// [`BackendAdd::resume`]. Its renewer runs from here on.
///
/// # Errors
/// `Lease`, `Store`, `Local`: nothing was written, the open does not go on.
pub fn acquire_for_open(
    cfg: &AddConfig,
    ports: &Ports,
    deps: &super::lease::LeaseDeps,
) -> Result<Authority, AddError> {
    LeaseHolder::acquire(cfg, ports, deps).map(LeaseHolder::into_authority)
}

/// Class C: a local CONFIG names the backend, so the bucket is a volume and
/// only the end of the operation is left: the eviction seam (step 6) and the
/// intent. The volume then opens through the normal attach path.
///
/// # Errors
/// `ResumeMismatch` for a plan that is not [`OpenPlan::Finish`], `Intent`,
/// `Eviction` (the intent stays and the next open runs it again).
pub fn finish_resumed(
    ports: &Ports,
    plan: &OpenPlan,
    eviction: &dyn EvictionSwitch,
) -> Result<(), AddError> {
    if *plan != OpenPlan::Finish {
        return Err(AddError::ResumeMismatch {
            why: "the plan is not a class C finish",
        });
    }
    let intent = ports.intents.load()?.ok_or(AddError::ResumeMismatch {
        why: "there is no intent to finish",
    })?;
    eviction
        .enable(role_of(intent.keep_store()))
        .map_err(AddError::Eviction)?;
    ports.intents.clear()?;
    Ok(())
}

impl BackendAdd {
    /// A session for a held open (class A or B). `hold` is the engine's
    /// initial hold (`Engine::take_initial_hold`); `authority` is `Some` for
    /// class B (won before the open, armed in the engine's wrapper) and `None`
    /// for class A (the first step wins it). Step with
    /// [`step_with`](Self::step_with): the first call is the flip's.
    ///
    /// # Errors
    /// [`ResumeRefused`]: `ResumeMismatch` when the plan, the authority and
    /// the intent do not fit one resume, `Intent` for an unreadable record.
    /// The hold and the authority are **given back** in it, so a corrected
    /// request can resume with them (the engine stays parked in `Claiming`
    /// until then).
    pub fn resume(
        cfg: AddConfig,
        deps: AddDeps,
        plan: &OpenPlan,
        hold: ControlHold,
        authority: Option<Authority>,
    ) -> Result<Self, Box<ResumeRefused>> {
        match Self::resume_checked(cfg, deps, plan, authority.is_some()) {
            Ok((mut add, resumed)) => {
                add.hold = Some(hold);
                // Class B's lease is armed in the engine's wrapper since the open
                // (the engine refuses an equal tip epoch otherwise): it is the
                // volume's, never the add's to replace (review 27 N-1).
                add.lease = match authority {
                    Some(a) => Lease::Armed(a),
                    None => Lease::None,
                };
                add.resumed = Some(resumed);
                Ok(add)
            }
            Err(error) => Err(Box::new(ResumeRefused {
                error,
                hold,
                authority,
            })),
        }
    }

    /// Every check of [`resume`](Self::resume), before the hold and the
    /// authority are taken.
    fn resume_checked(
        cfg: AddConfig,
        deps: AddDeps,
        plan: &OpenPlan,
        has_authority: bool,
    ) -> Result<(Self, Resumed), AddError> {
        let OpenPlan::Held { class, mark, .. } = *plan else {
            return Err(AddError::ResumeMismatch {
                why: "the plan is not a held open",
            });
        };
        match (class, has_authority) {
            (HeldClass::A, true) => {
                return Err(AddError::ResumeMismatch {
                    why: "class A wins its lease after the open",
                })
            }
            (HeldClass::B, false) => {
                return Err(AddError::ResumeMismatch {
                    why: "class B opens with its lease",
                })
            }
            (HeldClass::A, false) | (HeldClass::B, true) => {}
        }
        let (_, normal) = url::normalise(&cfg.url)?;
        let mut add = Self::open(cfg, deps)?;
        let phase = match &add.intent {
            Some(i) if i.is_same_operation(&add.cfg.backend_id, &normal) => i.phase(),
            Some(_) => {
                return Err(AddError::ResumeMismatch {
                    why: "the intent is another operation's",
                })
            }
            None => {
                return Err(AddError::ResumeMismatch {
                    why: "there is no intent",
                })
            }
        };
        if !matches!(phase, Phase::EpochPut { .. } | Phase::ConfigPut { .. }) {
            return Err(AddError::ResumeMismatch {
                why: "the intent is not in a held phase",
            });
        }
        // S-8: the pins end at the barrier's tip.
        add.deps.holds.bound_to(mark.tip_n);
        add.stage = Stage::Committed;
        add.status.phase = StatusPhase::Claiming;
        Ok((add, Resumed { class, mark }))
    }

    /// The first step of a resume: the lease (class A), its health, the
    /// baseline and the idle publisher under the hold, and the intent
    /// `EpochPut` with the new tenure's epoch. `Some(reason)` is a typed stop
    /// with the hold kept.
    pub(super) fn prepare_resume(
        &mut self,
        engine: &dyn super::config::AddEngine,
    ) -> Result<Option<StuckReason>, AddError> {
        let resumed = self.resumed.ok_or(AddError::OutOfOrder {
            wanted: "a resumed session",
        })?;
        if matches!(self.lease, Lease::None) {
            self.status.phase = StatusPhase::Lease;
            let holder = LeaseHolder::acquire(&self.cfg, &self.deps.ports, &self.deps.lease)?;
            self.lease = Lease::Held(holder);
        } else if resumed.class == HeldClass::A && self.reacquire_if_fenced()? {
            // Not armed yet: a lease latched by grace was replaced. What an
            // earlier call built on the old one (the publisher holds its
            // authority, the baseline was read under its hold) is built
            // again on the new one (review 27 S-2); the first call that fails
            // after `open_publisher` and before the intent is stored leaves
            // them behind.
            self.publisher = None;
            self.baseline = None;
        }
        self.status.phase = StatusPhase::Claiming;
        let authority = self.authority().cloned().ok_or(AddError::NotLeased)?;
        match self.lease_health(engine, &authority)? {
            None => {}
            Some(BarrierAbort::Fenced) => return Ok(Some(StuckReason::Fenced)),
            Some(BarrierAbort::Validity | BarrierAbort::Budget) => {
                return Ok(Some(StuckReason::LeaseUnfit))
            }
        }
        self.open_publisher(engine, &authority)?;
        let intent = self.intent.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the intent",
        })?;
        let want = Phase::EpochPut {
            mark: resumed.mark,
            lease_epoch: authority.epoch().0,
        };
        if intent.phase() != want {
            let next = intent.with_phase(want)?;
            self.deps.ports.intents.store(&next)?;
            self.intent = Some(next);
        }
        Ok(None)
    }

    /// A lower-epoch commit holds the CONFIG slot: the claim adopts it (the
    /// engine refuses when it does not link or its epoch is below the local
    /// tip's, and that refusal is the typed stop), the sealed CONFIG of the
    /// slot is void, and the flip claims again on top of it, then a new CONFIG
    /// follows (`config_version` = newest + 1). The hold is kept throughout.
    pub(super) fn adopt_config_occupant(
        &mut self,
        engine: &dyn super::config::AddEngine,
    ) -> Result<Option<StuckReason>, AddError> {
        let slot = self.config_slot.ok_or(AddError::OutOfOrder {
            wanted: "the CONFIG slot",
        })?;
        let key = self
            .deps
            .lease
            .data
            .volume_key(&lunix_format::paths::commit(slot))
            .map_err(AddError::Store)?;
        let got = match self.deps.lease.data.get(&key, COMMIT_GET_CAP) {
            Ok(g) => g,
            Err(source) if lunix_s3::is_transient(&source) => {
                return Ok(Some(StuckReason::Ambiguous))
            }
            // The occupant that made the PUT answer 412 is gone again: the
            // next PUT decides, as `judge_occupant` reads the same answer.
            Err(lunix_iface::Error::NotFound { .. }) => return Ok(Some(StuckReason::Ambiguous)),
            Err(source) => return Err(AddError::Store(source)),
        };
        let hold = self.hold.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "the control hold",
        })?;
        engine
            .adopt(hold, slot, &got.body)
            .map_err(|source| AddError::Control {
                op: "adopt the CONFIG occupant",
                source,
            })?;
        self.config_sealed = None;
        self.config_slot = None;
        self.claimed = None;
        *self.seal_memo.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.config_at = super::finish::ConfigAt::Start;
        self.flip_at = FlipAt::Armed;
        self.stage = Stage::Flip;
        Ok(None)
    }

    /// Ends the add without finishing it (S-4): the intent is removed and the
    /// hold, the copy's pins and the lease are given back. The bucket is left
    /// as it is: the next fresh start refuses a prefix that holds anything
    /// but `volume`, the keyring and `lease` until the operator empties it.
    ///
    /// Allowed before the flip (`Begun` to `Barrier`, `Copying`, `Aborted`)
    /// and in class A (an `EpochPut` intent while no local commit has
    /// epoch > 0 and the wrappers are not armed). Refused in class B (an EPOCH
    /// of the dead tenure is local), class C and from `ConfigPut` on.
    ///
    /// A held-open engine stays parked in `Claiming`: reopen the volume
    /// (without `start_held`) after this.
    ///
    /// # Errors
    /// [`AddError::AbandonRefused`], `Intent`, `Local`.
    pub fn abandon(&mut self) -> Result<(), AddError> {
        if self.is_aborted() {
            return Ok(());
        }
        match self.intent.as_ref().map(Intent::phase) {
            None => {}
            Some(Phase::Begun | Phase::Copying { .. } | Phase::Barrier(_) | Phase::Aborted) => {}
            Some(Phase::EpochPut { .. }) => {
                if self.is_armed() {
                    return Err(AddError::AbandonRefused {
                        why: "the authority is armed in the engine",
                    });
                }
                let ports = &self.deps.ports;
                let floor = ports.dir.rollback_floor().map_err(AddError::Local)?;
                let facts = ChainFacts::scan(&*ports.commits, &*ports.codec, floor)?
                    .ok_or(AddError::EmptyLocalChain)?;
                if facts.marker.is_some() || facts.tip_epoch != 0 {
                    return Err(AddError::AbandonRefused {
                        why: "a local commit has epoch > 0 (class B)",
                    });
                }
            }
            Some(Phase::ConfigPut { .. } | Phase::Finishing { .. }) => {
                return Err(AddError::AbandonRefused {
                    why: "the own EPOCH or the CONFIG is local",
                })
            }
        }
        self.deps.ports.intents.clear()?;
        self.intent = None;
        self.end_unfinished();
        Ok(())
    }

    /// Gives back everything a session holds without a finish.
    pub(super) fn end_unfinished(&mut self) {
        self.hold = None;
        self.barrier = None;
        self.deps.pins.drop_holds();
        // A later add on this open must not run its rounds under the bound of
        // a barrier that ended (review 27 N-2).
        self.deps.holds.unbound();
        if let Some(a) = self.authority() {
            // Best effort: an unconfirmed release lets the lease expire.
            if a.release() == Released::NotConfirmed {
                tracing::warn!(
                    backend = %self.cfg.backend_id,
                    "the lease release was not confirmed; it expires on its own"
                );
            }
        }
        self.lease = Lease::None;
        self.mark_aborted();
        self.status.phase = StatusPhase::Idle;
    }
}
