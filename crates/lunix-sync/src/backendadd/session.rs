//! The session: one add, owned by one value that an error never consumes.
//!
//! [`BackendAdd`] owns what must not be dropped by an early `?`: the lease
//! (a [`LeaseHolder`] until the flip, the armed [`Authority`] after it), the
//! barrier's control hold, the durable intent as the session last wrote it, and
//! the figures of [`AddStatus`]. Every step is a method that takes `&mut self`
//! and returns a typed [`AddError`], so a failed call leaves the session as it
//! was and the caller decides: retry the same step, [`abort`](Self::abort), or
//! drop it. [`step`](Self::step) runs the next step in the order of the plan.
//!
//! # The lease and the flip
//!
//! `acquire_lease` (step 3) leaves a [`LeaseHolder`], whose
//! `reacquire_if_fenced` replaces a lease latched by grace **before** the flip
//! (N-7). [`arm_authority`](Self::arm_authority) consumes the holder
//! (`LeaseHolder::into_authority`) and from then on the session only has the
//! armed authority: [`reacquire_if_fenced`](Self::reacquire_if_fenced) answers
//! [`AddError::ReacquireAfterArming`] (a latched authority after the flip is the
//! volume's state, not the add's to replace), and the same `Authority` is what
//! the finish hands to the caller (S-9: the renewer is owned by the authority,
//! not by the session, so a drop after the flip stops nothing).
//!
//! After the flip the session goes on through the CONFIG (`finish.rs`) to
//! [`Progress::Done`], and [`BackendAdd::finish`] hands the lease and the
//! publisher to the caller.
//!
//! # A drop past the point of no return
//!
//! From the `EpochPut` intent on, a request may be in flight that the process
//! cannot prove will never land (M-3): the control hold is **leaked**, never
//! released, so that no FULL cut can take a slot a late EPOCH may fill. The
//! process end is what releases it. Before `EpochPut` a drop releases the hold.

use std::sync::{Arc, Mutex};

use lunix_format::CommitSeq;
use lunix_iface::space::SpaceGate;
use lunix_iface::sync::{AuthorityState, ControlHold, FenceState, SealedControl};

use super::barrier::BarrierRun;
use super::bucket::{self, Found};
use super::closure;
use super::config::{AddConfig, AddEngine, FlipDeps, Ports};
use super::copy::{self, Copier, LiveSetSource, RoundEnd, RoundEnv, ROUNDS_MAX};
use super::error::AddError;
use super::eviction::EvictionSwitch;
use super::finish::{ConfigAt, EndAt};
use super::flip::FlipAt;
use super::holds::{self, HeldPeak, HoldPins};
use super::intent::{Intent, Phase};
use super::lease::{LeaseDeps, LeaseHolder};
use super::preflight::{self, AuthorityProbe, Preflight, PreflightDeps};
use super::resume::Resumed;
use super::status::{AddStatus, BarrierAbort, StatusPhase, StuckReason};
use super::switch::SwitchPins;
use crate::chain::Claimed;
use crate::lease::Authority;
use crate::publish::{LocalObjects, Publisher};

/// What the caller passes in; the library builds none of it.
#[derive(Clone)]
pub struct AddDeps {
    /// The local seams.
    pub ports: Ports,
    /// The doctor.
    pub probe: Arc<dyn AuthorityProbe>,
    /// The space gate (snapshots only).
    pub space: Arc<dyn SpaceGate>,
    /// The lease step: its own backend handle (a `call_cap` of 10 s or less),
    /// and the volume-scoped data lanes (`LeaseDeps::data`), which steps 1 and
    /// 2 and the copy use too.
    pub lease: LeaseDeps,
    /// The copy's holds. The stack builds them from the intent's `window_lo`
    /// **before** the engine opens (the first GC pass and index merge must see
    /// them) and installs them in `pins`; the session only moves the window.
    pub holds: Arc<HoldPins>,
    /// The volume's pin source: the session removes the holds from it when the
    /// add is over or aborted.
    pub pins: Arc<SwitchPins>,
    /// The sealed local objects the copy uploads (`FsLocalObjects`).
    pub local: Arc<dyn LocalObjects>,
    /// What is live: the stack's mark over its own handles.
    pub live: Arc<dyn LiveSetSource>,
    /// What the flip needs. `None` for a session that only runs steps 0 to 5a:
    /// the flip answers [`AddError::NotWired`].
    pub flip: Option<FlipDeps>,
    /// Step 6: the switch of the local store's role, called after the CONFIG
    /// (`NoEviction` until M12).
    pub eviction: Arc<dyn EvictionSwitch>,
}

impl std::fmt::Debug for AddDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddDeps")
            .field("ports", &self.ports)
            .finish_non_exhaustive()
    }
}

/// What one successful step did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Progress {
    /// Step 0 passed; the intent is durable.
    Preflighted {
        /// An intent of this operation was found (a resume).
        resumed: bool,
    },
    /// Steps 1 and 2: `volume` and the keyring are on the bucket.
    BucketReady,
    /// Step 3: the lease is won and renewed.
    Leased,
    /// A copy round ended and the copy goes on.
    Copied {
        /// Rounds completed so far.
        round: u32,
        /// Bytes this round uploaded.
        uploaded: u64,
    },
    /// The copy is over: a round uploaded less than `barrier_bytes`, or the
    /// eighth round ended (the barrier then carries a larger delta). The next
    /// call runs the barrier.
    CopyDone {
        /// Rounds completed.
        rounds: u32,
        /// Bytes the last round uploaded.
        uploaded: u64,
        /// True when it ended at the round limit rather than by converging.
        at_limit: bool,
    },
    /// The barrier ran to the end of 5a: the hold is held, the intent says
    /// `Barrier`, and the local commits `[floor ..= tip_n]` (two-level) are on the
    /// bucket, each confirmed.
    CommitsPut {
        /// The tip under the hold.
        tip_n: u64,
        /// Commits the bucket now holds of the chain (floor to tip).
        commits: u32,
    },
    /// The CONFIG is on the bucket and installed locally; the fence still
    /// reads `Claiming` (the lease is confirmed after it).
    ConfigInstalled {
        /// The CONFIG's slot.
        slot: u64,
    },
    /// The add is over: the lease is confirmed, the publisher is live, the
    /// hold and the copy's pins are dropped, the intent is cleared.
    /// [`BackendAdd::finish`] hands the lease and the publisher on.
    Done {
        /// The CONFIG's slot.
        config_slot: u64,
    },
    /// The flip is done: the own EPOCH is on the bucket and installed locally,
    /// the pins and the floor are raised. The session is held in `Claiming`:
    /// writes park, nothing cuts, no `begin` and no `confirm` yet.
    EpochClaimed {
        /// The EPOCH's slot (the first one is `tip_n + 1`; later when the claim
        /// adopted lower-epoch occupants first).
        seq: u64,
    },
    /// The flip stopped with the hold kept (past the `EpochPut` intent
    /// nothing is released). The next step retries with the same bytes where
    /// a retry can help.
    Stuck {
        /// Why.
        reason: StuckReason,
    },
    /// The barrier was abandoned before the point of no return: the intent is
    /// `Copying` again, the hold is dropped and the copy rounds go on.
    BarrierAborted {
        /// Why.
        cause: BarrierAbort,
    },
}

/// The next step [`BackendAdd::step`] runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Stage {
    Preflight,
    Bucket,
    Lease,
    /// The lease is won; `backendadd.after_lease` has not returned yet.
    Leased,
    Copy,
    CopyDone,
    /// The barrier runs (the hold is taken).
    Barrier,
    /// 5a is over: the commits are on the bucket, the hold is held.
    Committed,
    /// The flip runs (the intent `EpochPut` may be written).
    Flip,
    /// The own EPOCH is installed and the pins are raised: `Claiming`, held.
    Claiming,
    /// The CONFIG runs (the intent `ConfigPut` may be written).
    Config,
    /// The CONFIG is installed; the lease is not confirmed yet.
    ConfigInstalled,
    /// The end runs (confirm, begin, drop the hold).
    Ending,
    /// Over.
    Done,
}

/// The lease as the session holds it.
pub(super) enum Lease {
    /// Not acquired.
    None,
    /// Won, renewer running, replaceable before the flip.
    Held(LeaseHolder),
    /// Handed to the flip: never replaced again.
    Armed(Authority),
}

/// One backend add.
pub struct BackendAdd {
    pub(super) cfg: AddConfig,
    pub(super) deps: AddDeps,
    pub(super) stage: Stage,
    pub(super) intent: Option<Intent>,
    pf: Option<Preflight>,
    found: Option<Found>,
    pub(super) lease: Lease,
    pub(super) hold: Option<ControlHold>,
    peak: HeldPeak,
    pub(super) copier: Copier,
    aborted: bool,
    pub(super) status: AddStatus,
    pub(super) barrier: Option<BarrierRun>,
    pub(super) flip_at: FlipAt,
    /// Built at the flip, kept until `finish`.
    pub(super) publisher: Option<Publisher>,
    /// The own EPOCH's proof, once the claim succeeded.
    pub(super) claimed: Option<Claimed>,
    /// `EngineAdmitted::baseline` read under the hold (M-2), passed to
    /// `Publisher::begin`.
    pub(super) baseline: Option<u64>,
    /// The first seal of the EPOCH slot, kept across `Stuck` (never re-sealed).
    pub(super) seal_memo: Mutex<Option<SealedControl>>,
    /// PUT attempts the claims of this session spent (the bound is per attach).
    pub(super) claim_rounds: u32,
    pub(super) config_at: ConfigAt,
    pub(super) end_at: EndAt,
    /// The CONFIG's sealed bytes, kept across `Stuck` until installed.
    pub(super) config_sealed: Option<SealedControl>,
    /// The CONFIG's slot, once the intent names it.
    pub(super) config_slot: Option<CommitSeq>,
    /// Set by `resume`: the session runs a held open's flip.
    pub(super) resumed: Option<Resumed>,
    /// A store of the `EpochPut` intent failed: the record may be durable
    /// (the rename happened and the directory `fsync` failed) while memory
    /// still says `Barrier`. Until a store of either value succeeds the
    /// session is treated as past the point of no return (review 27 S-3): the
    /// hold is kept, a drop leaks it.
    pub(super) intent_unsure: bool,
}

impl std::fmt::Debug for BackendAdd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendAdd")
            .field("backend", &self.cfg.backend_id)
            .field("stage", &self.stage)
            .field("phase", &self.intent.as_ref().map(Intent::phase))
            .finish_non_exhaustive()
    }
}

impl BackendAdd {
    /// A session for `cfg`. Reads the intent of an earlier attempt (a read
    /// only: step 0 judges it).
    ///
    /// # Errors
    /// `Intent` for an intent that cannot be read (damaged, or another
    /// volume's): an unreadable intent is never "no add in progress".
    pub fn open(cfg: AddConfig, deps: AddDeps) -> Result<Self, AddError> {
        let intent = deps.ports.intents.load()?;
        // Idempotent: the stack installed them before the engine opened.
        deps.pins.set_holds(deps.holds.clone());
        let peak = HeldPeak::resume(intent.as_ref().map_or(0, Intent::peak_held));
        Ok(Self {
            cfg,
            deps,
            stage: Stage::Preflight,
            intent,
            pf: None,
            found: None,
            lease: Lease::None,
            hold: None,
            peak,
            copier: Copier::default(),
            aborted: false,
            status: AddStatus {
                peak_held_bytes: peak.bytes(),
                ..AddStatus::default()
            },
            barrier: None,
            flip_at: FlipAt::Start,
            publisher: None,
            claimed: None,
            baseline: None,
            seal_memo: Mutex::new(None),
            claim_rounds: 0,
            config_at: ConfigAt::Start,
            end_at: EndAt::Start,
            config_sealed: None,
            config_slot: None,
            resumed: None,
            intent_unsure: false,
        })
    }

    /// The request.
    pub fn config(&self) -> &AddConfig {
        &self.cfg
    }

    /// The figures for the daemon status.
    pub fn status(&self) -> AddStatus {
        let hold_age_ms = self.hold.as_ref().and(self.barrier.as_ref()).map(|b| {
            let age = self
                .deps
                .lease
                .clock
                .monotonic()
                .saturating_sub(b.since_sample());
            u64::try_from(age.as_millis()).unwrap_or(u64::MAX)
        });
        AddStatus {
            held: self.hold.is_some(),
            hold_age_ms,
            ..self.status
        }
    }

    /// The intent as the session last wrote or read it.
    pub fn intent(&self) -> Option<&Intent> {
        self.intent.as_ref()
    }

    /// What step 0 returned, once it ran.
    pub fn preflight_result(&self) -> Option<&Preflight> {
        self.pf.as_ref()
    }

    /// What the prefix rule found for a resume, once steps 1 and 2 ran.
    pub fn found(&self) -> Option<&Found> {
        self.found.as_ref()
    }

    /// The authority, from the moment the lease is won.
    pub fn authority(&self) -> Option<&Authority> {
        match &self.lease {
            Lease::None => None,
            Lease::Held(h) => Some(h.authority()),
            Lease::Armed(a) => Some(a),
        }
    }

    /// True once the authority was handed to the flip.
    pub fn is_armed(&self) -> bool {
        matches!(self.lease, Lease::Armed(_))
    }

    /// How many times the lease was re-acquired after a fence.
    pub fn reacquires(&self) -> u32 {
        match &self.lease {
            Lease::Held(h) => h.reacquires(),
            Lease::None | Lease::Armed(_) => 0,
        }
    }

    /// Runs the next step.
    ///
    /// # Errors
    /// Whatever the step answers; the session is unchanged by an error (a
    /// retry runs the same step again).
    pub fn step(&mut self) -> Result<Progress, AddError> {
        self.live()?;
        match self.stage {
            Stage::Preflight => {
                let resumed = self.preflight()?.resumed;
                Ok(Progress::Preflighted { resumed })
            }
            Stage::Bucket => {
                self.bucket_objects()?;
                Ok(Progress::BucketReady)
            }
            Stage::Lease => {
                self.acquire_lease()?;
                self.stage = Stage::Copy;
                Ok(Progress::Leased)
            }
            Stage::Leased => {
                // `backendadd.after_lease` returned an error once; the lease is
                // won and is not acquired again.
                self.stage = Stage::Copy;
                Ok(Progress::Leased)
            }
            Stage::Copy => self.copy_round(),
            Stage::CopyDone
            | Stage::Barrier
            | Stage::Committed
            | Stage::Flip
            | Stage::Claiming
            | Stage::Config
            | Stage::ConfigInstalled
            | Stage::Ending
            | Stage::Done => Err(AddError::NotWired {
                what: "the engine's control calls (use `step_with`)",
            }),
        }
    }

    /// Runs the next step, with the engine's control calls for the steps from
    /// the barrier on (they are borrowed for the call: the session keeps no
    /// reference to the engine between calls, so a bench or a stack that owns
    /// its engine by value can drive it).
    ///
    /// # Errors
    /// As [`step`](Self::step), [`barrier`](Self::barrier),
    /// [`flip`](Self::flip), [`commit_config`](Self::commit_config) and
    /// [`complete`](Self::complete).
    pub fn step_with(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError> {
        self.live()?;
        match self.stage {
            Stage::CopyDone | Stage::Barrier => self.barrier(engine),
            Stage::Committed | Stage::Flip => self.flip(engine),
            Stage::Claiming | Stage::Config => self.commit_config(engine),
            Stage::ConfigInstalled | Stage::Ending => self.complete(engine),
            Stage::Done => Ok(self.done()),
            Stage::Preflight | Stage::Bucket | Stage::Lease | Stage::Leased | Stage::Copy => {
                self.step()
            }
        }
    }

    fn copy_done(&self) -> Progress {
        Progress::CopyDone {
            rounds: self.status.copy_rounds,
            uploaded: self.status.last_round_bytes,
            at_limit: self.status.copy_rounds >= ROUNDS_MAX
                && self.status.last_round_bytes >= self.cfg.barrier_bytes,
        }
    }

    /// Step 4, one round: the space rule, a replaced lease if the old one
    /// latched, the window moved to the chain floor, two marks (with and
    /// without the pins), the objects of the first uploaded or proved, and
    /// `copy.after_round`. A round the fence cut short re-acquires and goes on
    /// in the same call.
    ///
    /// # Errors
    /// `SpaceNotOpen` (after the abort), `Lease`, `ReacquireExhausted`,
    /// `ForeignObject`, `SizeMismatch`, `LocalObjectMissing`, `Store`, `Local`,
    /// `Point`; every one leaves the session able to run the round again.
    pub(crate) fn copy_round(&mut self) -> Result<Progress, AddError> {
        let out = self.copy_round_inner();
        self.pre_flip_exit(&out);
        out
    }

    /// Review 27 M-2 (b): an error before the flip lets go of the copy's pins.
    /// They protect the window only while a session runs rounds; one that
    /// stopped must not keep the local collector from reclaiming (the next
    /// call installs them again, and its first slide of the window moves them
    /// to the chain floor of the day). A crash point's `Err` is the process
    /// death: nothing runs after it.
    pub(super) fn pre_flip_exit<T>(&self, out: &Result<T, AddError>) {
        if let Err(e) = out {
            if !matches!(e, AddError::Point(_))
                && !self.past_the_point_of_no_return()
                && !self.intent_unsure
            {
                self.deps.pins.drop_holds();
            }
        }
    }

    fn copy_round_inner(&mut self) -> Result<Progress, AddError> {
        loop {
            self.live()?;
            if self.barrier.is_some() {
                return Err(AddError::OutOfOrder {
                    wanted: "the barrier to end",
                });
            }
            match self.lease {
                Lease::None => return Err(AddError::NotLeased),
                Lease::Armed(_) => {
                    return Err(AddError::OutOfOrder {
                        wanted: "a lease the flip has not taken",
                    })
                }
                Lease::Held(_) => {}
            }
            // Installed again after an error exit dropped them (idempotent).
            self.deps.pins.set_holds(self.deps.holds.clone());
            self.check_space()?;
            self.reacquire_if_fenced()?;
            let (_, floor) =
                copy::local_window(&*self.deps.ports.commits, &*self.deps.ports.codec)?;
            // What the holds keep alive is the difference of two marks (review
            // 27 S-5): the first, with the window as the last round left it,
            // before the slide; the copy's own mark after it (at that instant
            // it equals the unpinned set), so the copy never uploads what the
            // slide unpinned. The first round reads 0 (the holds are inert
            // until its slide) and the barrier's B2 interval is not sampled.
            let before_slide = self.deps.live.live_set(true).map_err(AddError::Local)?;
            self.slide_window(floor.0)?;
            // Read after the slide (review 27 N-3): a cut and a collector pass
            // between a read before it and the pins could delete an object of
            // the window that the round then names.
            let (tip, floor) =
                copy::local_window(&*self.deps.ports.commits, &*self.deps.ports.codec)?;
            let with = self.deps.live.live_set(true).map_err(AddError::Local)?;
            self.record_held(before_slide.total(), with.total())?;
            let named = copy::named_by_window(
                &*self.deps.ports.commits,
                &*self.deps.ports.codec,
                floor.min(with.chain_floor),
                tip.max(with.tip),
            )?;
            let authority = self.authority().cloned().ok_or(AddError::NotLeased)?;
            // Review 27 M-2 (a): the space rule is judged before every object,
            // not only at the start of a round (the first round uploads the
            // whole volume while the holds keep what churn frees).
            let space = self.deps.space.clone();
            let stop = move || {
                authority.fence() == FenceState::Fenced || holds::check_space(&*space).is_err()
            };
            let report = {
                let env = RoundEnv {
                    data: &self.deps.lease.data,
                    local: &*self.deps.local,
                    points: &*self.deps.ports.points,
                    fenced: &stop,
                };
                self.copier.round(&env, &with, &named)?
            };
            let remark = match report.end {
                // A latched lease or a gate that left `Open`: the top of the
                // loop judges both (the abort, or the re-acquire).
                RoundEnd::Fenced => continue,
                RoundEnd::Complete { remark } => remark,
            };
            let rounds = self.copier.rounds();
            self.status.copy_rounds = rounds;
            self.status.last_round_bytes = report.uploaded;
            point!(self.deps.ports.points, "copy.after_round")?;
            // Entries the mark could not resolve are marked again, never
            // published.
            let converged =
                !remark && with.unresolved == 0 && report.uploaded < self.cfg.barrier_bytes;
            if converged || rounds >= ROUNDS_MAX {
                // A root the barrier would refuse for good does not get the
                // writes paused to find out.
                closure::no_orphans(&with)?;
                self.stage = Stage::CopyDone;
                return Ok(self.copy_done());
            }
            return Ok(Progress::Copied {
                round: rounds,
                uploaded: report.uploaded,
            });
        }
    }

    /// Step 0. Idempotent: a second call returns the first result.
    ///
    /// # Errors
    /// Every refusal of the preflight, typed.
    pub(crate) fn preflight(&mut self) -> Result<&Preflight, AddError> {
        self.live()?;
        if self.pf.is_none() {
            self.status.phase = StatusPhase::Preflight;
            let pf = preflight::run(
                &self.cfg,
                &PreflightDeps {
                    ports: &self.deps.ports,
                    probe: &*self.deps.probe,
                    space: &*self.deps.space,
                },
            )?;
            self.intent = Some(pf.intent.clone());
            self.pf = Some(pf);
            self.stage = Stage::Bucket;
        }
        self.pf.as_ref().ok_or(AddError::OutOfOrder {
            wanted: "preflight",
        })
    }

    /// Steps 1 and 2: the prefix rule, `volume`, the keyring. Idempotent.
    ///
    /// # Errors
    /// As [`bucket::run_steps_1_2`](super::bucket), and step 0's.
    pub(crate) fn bucket_objects(&mut self) -> Result<&Found, AddError> {
        self.live()?;
        self.preflight()?;
        if self.found.is_none() {
            self.status.phase = StatusPhase::Volume;
            let pf = self.pf.as_ref().ok_or(AddError::OutOfOrder {
                wanted: "preflight",
            })?;
            let found = bucket::run_steps_1_2(&self.deps.lease.data, &self.deps.ports, pf)?;
            self.found = Some(found);
            self.stage = Stage::Lease;
        }
        self.found
            .as_ref()
            .ok_or(AddError::OutOfOrder { wanted: "bucket" })
    }

    /// Step 3: acquires the lease, starts the renewer, hits
    /// `backendadd.after_lease`. Idempotent once won (a retry after the point
    /// returned an error does not acquire again).
    ///
    /// # Errors
    /// `Lease`, `Store`, `Local`, `Point`.
    pub(crate) fn acquire_lease(&mut self) -> Result<(), AddError> {
        self.live()?;
        if matches!(self.lease, Lease::None) {
            self.status.phase = StatusPhase::Lease;
            let holder = LeaseHolder::acquire(&self.cfg, &self.deps.ports, &self.deps.lease)?;
            self.lease = Lease::Held(holder);
            self.stage = Stage::Leased;
            if let Lease::Held(h) = &self.lease {
                h.checkpoint(&*self.deps.ports.points)?;
            }
        }
        Ok(())
    }

    /// If the lease latched `Fenced` by grace, takes a new one (`Reclaim`, a
    /// higher epoch), at most `AddConfig::reacquire_max` times. `Ok(true)` when
    /// it did. **Before the flip only.**
    ///
    /// # Errors
    /// [`AddError::ReacquireAfterArming`] once the authority was handed to the
    /// flip; [`AddError::NotLeased`] before step 3;
    /// [`AddError::ReacquireExhausted`] past the bound; the acquire's own
    /// answer otherwise (`Lease(LeaseHeld)` when another host took the lease).
    pub(crate) fn reacquire_if_fenced(&mut self) -> Result<bool, AddError> {
        match &mut self.lease {
            Lease::None => Err(AddError::NotLeased),
            Lease::Armed(_) => Err(AddError::ReacquireAfterArming),
            Lease::Held(h) => h.reacquire_if_fenced(&self.cfg, &self.deps.ports, &self.deps.lease),
        }
    }

    /// Hands the authority to the flip: the caller arms its `SwitchAuthority`
    /// with it. The holder is consumed; from here on the lease is never
    /// replaced. Idempotent (a retried flip step gets the same authority).
    ///
    /// # Errors
    /// [`AddError::NotLeased`] before step 3.
    pub(crate) fn arm_authority(&mut self) -> Result<Authority, AddError> {
        match std::mem::replace(&mut self.lease, Lease::None) {
            Lease::None => Err(AddError::NotLeased),
            Lease::Held(h) => {
                let a = h.into_authority();
                self.lease = Lease::Armed(a.clone());
                Ok(a)
            }
            Lease::Armed(a) => {
                self.lease = Lease::Armed(a.clone());
                Ok(a)
            }
        }
    }

    /// Moves the copy window to start at `to` (the chain floor of the local
    /// tip at the start of a round): the intent `Copying{window_lo}` is
    /// written first, then the holds change. The first call lowers the window
    /// from inert, later ones only raise it; a smaller value is a no-op.
    /// Returns whether the window moved.
    ///
    /// # Errors
    /// `Intent` when the record cannot be written (the window is unchanged),
    /// [`AddError::OutOfOrder`] from a phase that is not a copy phase.
    pub(crate) fn slide_window(&mut self, to: u64) -> Result<bool, AddError> {
        self.live()?;
        let intent = self.intent.clone().ok_or(AddError::OutOfOrder {
            wanted: "preflight",
        })?;
        // A restart in `Barrier` runs as `Copying` (S-3): the next barrier
        // writes its own mark.
        if !matches!(
            intent.phase(),
            Phase::Begun | Phase::Copying { .. } | Phase::Barrier(_) | Phase::Aborted
        ) {
            return Err(AddError::OutOfOrder {
                wanted: "a copy phase",
            });
        }
        let ports = &self.deps.ports;
        let mut written = None;
        let moved = self.deps.holds.slide(to, |lo| {
            let next = intent.with_phase(Phase::Copying { window_lo: lo })?;
            ports.intents.store(&next)?;
            written = Some(next);
            Ok(())
        })?;
        if let Some(next) = written {
            self.intent = Some(next);
        }
        self.status.phase = StatusPhase::Copying;
        Ok(moved)
    }

    /// One round's measure of the bytes the holds keep alive beyond what the
    /// window needs: the live set marked with the window as the last round
    /// left it (`before_slide`) minus the set marked after the window slid to
    /// the chain floor (`after_slide`). The peak is written to the intent when
    /// it rises and is in the status.
    ///
    /// # Errors
    /// `Intent` when the record cannot be written.
    pub(crate) fn record_held(
        &mut self,
        before_slide: u64,
        after_slide: u64,
    ) -> Result<u64, AddError> {
        self.live()?;
        let before = self.peak.bytes();
        let peak = self.peak.record(before_slide, after_slide);
        if peak > before {
            if let Some(i) = &self.intent {
                let next = i.with_peak_held(peak);
                self.deps.ports.intents.store(&next)?;
                self.intent = Some(next);
            }
        }
        self.status.peak_held_bytes = peak;
        Ok(peak)
    }

    /// The space rule (S-10): the holds must not drive the ladder. When the
    /// gate is not `Open` the add is aborted (the holds and the lease are
    /// released, the intent says `Aborted`) and the typed refusal returned.
    ///
    /// # Errors
    /// [`AddError::SpaceNotOpen`], or the abort's own error.
    pub(crate) fn check_space(&mut self) -> Result<(), AddError> {
        self.live()?;
        match holds::check_space(&*self.deps.space) {
            Ok(()) => Ok(()),
            Err(refusal) => {
                self.abort()?;
                Err(refusal)
            }
        }
    }

    /// Ends the add before the point of no return: the intent becomes
    /// `Aborted` (its uploads may be reused, content-proved), the control
    /// hold and the copy's pins are released and the lease is given back.
    /// Nothing is deleted from the bucket. The session does nothing more.
    ///
    /// # Errors
    /// [`AddError::AbortRefused`] from `EpochPut` on (a request may still
    /// land), `Intent` when the record cannot be written (nothing released).
    pub fn abort(&mut self) -> Result<(), AddError> {
        if self.aborted {
            return Ok(());
        }
        if self.past_the_point_of_no_return()
            || matches!(
                self.intent.as_ref().map(Intent::phase),
                Some(Phase::Finishing { .. })
            )
        {
            return Err(AddError::AbortRefused);
        }
        if let Some(i) = &self.intent {
            let next = i.with_phase(Phase::Aborted)?;
            self.deps.ports.intents.store(&next)?;
            self.intent = Some(next);
            self.intent_unsure = false;
        }
        self.end_unfinished();
        Ok(())
    }

    pub(super) fn is_aborted(&self) -> bool {
        self.aborted
    }

    pub(super) fn mark_aborted(&mut self) {
        self.aborted = true;
    }

    pub(super) fn live(&self) -> Result<(), AddError> {
        if self.aborted {
            Err(AddError::Aborted)
        } else {
            Ok(())
        }
    }

    /// Takes over the barrier's control hold: the session now keeps it across
    /// errors and leaks it on a drop past the point of no return. The tests
    /// that drive a hold of their own use it; the session takes its own at the
    /// barrier.
    #[cfg(feature = "testsupport")]
    pub(crate) fn adopt_hold(&mut self, hold: ControlHold) {
        self.hold = Some(hold);
    }

    /// True from the `EpochPut` intent on, and while a failed `EpochPut` store
    /// leaves the disk's word unknown (`intent_unsure`; the drop leaks the hold
    /// then, as past the flip): a request may be in flight, the control hold is
    /// never released by this session, and a caller that gets an error back
    /// keeps the session and calls it again instead of dropping it (the
    /// stack's `run_add` does).
    pub fn is_past_the_flip(&self) -> bool {
        self.past_the_point_of_no_return() || self.intent_unsure
    }

    fn past_the_point_of_no_return(&self) -> bool {
        matches!(
            self.intent.as_ref().map(Intent::phase),
            Some(Phase::EpochPut { .. } | Phase::ConfigPut { .. })
        )
    }
}

impl Drop for BackendAdd {
    fn drop(&mut self) {
        if self.past_the_point_of_no_return() || self.intent_unsure {
            if let Some(hold) = self.hold.take() {
                // M-3: never released from here; the process end does it. The
                // same when the disk may already say `EpochPut` (S-3).
                std::mem::forget(hold);
            }
        } else if matches!(
            self.intent.as_ref().map(Intent::phase),
            Some(Phase::Begun | Phase::Copying { .. } | Phase::Barrier(_) | Phase::Aborted)
        ) {
            // Review 27 M-2 (b): a session that goes before the flip takes the
            // copy's pins with it (the hold goes with its own drop).
            self.deps.pins.drop_holds();
        }
    }
}
