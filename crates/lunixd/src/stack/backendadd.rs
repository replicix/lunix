//! The stack's side of a backend add (plan M9, commit 12b): how a volume is
//! opened so that an add can switch it to a backend without reopening, and the
//! driver that runs the add on the open volume.
//!
//! # At open
//!
//! `open_volume` opens **every** local volume with the four switch wrappers of
//! `lunix_sync::backendadd` (authority, commit observer, pressure view, pin
//! source) in `EngineDeps`: they are inert, the local volume's own behaviour,
//! until an add arms them. Before the engine opens it reads the intent and
//! asks [`plan_for_open`](lunix_sync::backendadd::plan_for_open) what the open is:
//!
//! | plan | the open |
//! |---|---|
//! | no add, or before the flip | normal; the copy's [`HoldPins`] are built **inert** before `Engine::open` (a restarted add re-marks from the current chain floor, so the dead process's window protects nothing the new rounds use) |
//! | class A | `start_held`; the authority wrapper reads `Claiming` at epoch 0 until the resume arms it; the engine's initial hold is kept for the session |
//! | class B | the lease is won first ([`acquire_for_open`](lunix_sync::backendadd::acquire_for_open): the engine refuses a tip epoch equal to the authority's), armed in the wrapper at open, `start_held`, mode `Async` |
//! | class C | the add is finished (the intent goes); the volume opens with a lease the attach path of M13 and M16 claims on, or not at all |
//!
//! The pins' bound `tip_n` (S-8) applies from `Barrier` on; classes A and B
//! keep the mark's window, bounded at the mark's tip. Class C builds no holds.
//!
//! # The driver
//!
//! [`VolumeStack::run_add`] runs one add (a fresh start, or the resume of a
//! held open) with `step_with` to the end, then hands the lease and the
//! publisher to [`AddState`], which keeps them alive: dropping the session
//! without `finish()` would stop the publisher, and the lease's renewer
//! belongs to the authority, not to the session.
//!
//! A session that is past the `EpochPut` intent when a call ends in an error
//! or a [`Progress::Stuck`] is **kept** in [`AddState`] (dropping it would
//! leak the control hold and lose the sealed EPOCH and CONFIG bytes, so a
//! transient stop would park the volume until a restart): the next `run_add`
//! continues it. A session that is not past the flip is dropped; its drop
//! releases the hold and the copy's pins, and the next call starts again from
//! the intent.

use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use lunix_engine::Engine;
use lunix_format::CommitSeq;
use lunix_iface::clock::Clock;
use lunix_iface::store::PinSource;
use lunix_iface::sync::{ControlCommits, ControlHold, ControlKind, SealedControl};
use lunix_iface::Result as IfaceResult;
use lunix_sync::backendadd::{
    AddConfig, AddDeps, AddEngine, AddError, AddPoints, AuthorityProbe, BackendAdd, EngineAdmitted,
    EvictionSwitch, Finished, FlipDeps, FsIntentStore, HoldPins, LeaseDeps, LiveSetSource,
    NoEviction, NoPoints, OpenPlan, Ports, Progress, ResumeRefused, StuckReason, SwitchAuthority,
    SwitchObserver, SwitchPins, SwitchPressure,
};
use lunix_sync::lease::{Authority, Waker};
use lunix_sync::publish::{FsSyncHint, LocalObjects, NoPoints as PublishNoPoints};

use super::{PersistRole, VolumeStack};

/// What a resume of class B (or the attach after class C) needs **before** the
/// engine opens: the request (for the lease's mode) and the lease step's seams.
/// The volume that has no add in progress ignores it.
#[derive(Clone)]
pub struct AddOpen {
    /// The operator's request (the id, the URL, the lease mode).
    pub cfg: AddConfig,
    /// The lease step: the backends, the clock the engine runs on, the owner.
    pub lease: LeaseDeps,
}

impl std::fmt::Debug for AddOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddOpen")
            .field("backend", &self.cfg.backend_id)
            .finish_non_exhaustive()
    }
}

/// The wrappers a volume is opened with, the admission view and the copy's
/// holds. One set per open.
#[derive(Clone)]
pub struct Switches {
    /// The authority wrapper (`EngineDeps::authority`).
    pub authority: Arc<SwitchAuthority>,
    /// The commit observer wrapper.
    pub observer: Arc<SwitchObserver>,
    /// The unsynced-bytes wrapper.
    pub pressure: Arc<SwitchPressure>,
    /// The pin source: the local pins, the copy's holds, the publisher's.
    pub pins: Arc<SwitchPins>,
    /// The publisher's admission counter, bound to the engine after the open.
    pub admitted: Arc<EngineAdmitted>,
    /// The copy's holds, built from the intent before the engine opened.
    pub holds: Arc<HoldPins>,
}

impl std::fmt::Debug for Switches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Switches")
            .field("authority", &self.authority)
            .field("holds", &self.holds)
            .finish_non_exhaustive()
    }
}

impl Switches {
    pub(super) fn new(
        authority: SwitchAuthority,
        local_pins: Arc<dyn PinSource>,
        holds: Arc<HoldPins>,
    ) -> Self {
        let pins = Arc::new(SwitchPins::new(local_pins));
        pins.set_holds(holds.clone());
        Self {
            authority: Arc::new(authority),
            observer: Arc::new(SwitchObserver::new()),
            pressure: Arc::new(SwitchPressure::new()),
            pins,
            admitted: Arc::new(EngineAdmitted::new()),
            holds,
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the open found and did about an add, and what a finished add leaves.
pub struct AddState {
    /// What the open was.
    pub plan: OpenPlan,
    /// The wrappers of this open.
    pub switches: Switches,
    /// `state/backend-add`.
    pub intents: Arc<FsIntentStore>,
    hold: Mutex<Option<ControlHold>>,
    authority: Mutex<Option<Authority>>,
    finished: Mutex<Option<Finished>>,
    /// The session of a call that ended past the flip (continued by the next
    /// `run_add`). Held for the length of a call, so a second concurrent call
    /// is refused instead of opening a second session on one intent.
    session: Mutex<Option<BackendAdd>>,
}

impl std::fmt::Debug for AddState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddState")
            .field("plan", &self.plan)
            .field("finished", &lock(&self.finished).is_some())
            .finish_non_exhaustive()
    }
}

impl AddState {
    pub(super) fn new(
        plan: OpenPlan,
        switches: Switches,
        intents: Arc<FsIntentStore>,
        authority: Option<Authority>,
    ) -> Self {
        Self {
            plan,
            switches,
            intents,
            hold: Mutex::new(None),
            authority: Mutex::new(authority),
            finished: Mutex::new(None),
            session: Mutex::new(None),
        }
    }

    pub(super) fn keep_hold(&self, hold: Option<ControlHold>) {
        *lock(&self.hold) = hold;
    }

    /// The initial hold of a held open, once (the attach path takes it).
    pub(super) fn take_hold(&self) -> Option<ControlHold> {
        lock(&self.hold).take()
    }

    /// True once an add ran to its end on this open.
    pub fn is_finished(&self) -> bool {
        lock(&self.finished).is_some()
    }

    /// The lease of a finished add: reads of its state only.
    pub fn with_finished<T>(&self, f: impl FnOnce(&Finished) -> T) -> Option<T> {
        lock(&self.finished).as_ref().map(f)
    }

    /// Stops what a finished add keeps alive: the publisher's threads and the
    /// lease's renewer (the daemon's detach does this before it closes the
    /// volume). A no-op when no add finished.
    pub fn shutdown(&self) {
        if let Some(Finished {
            authority,
            publisher,
            ..
        }) = lock(&self.finished).take()
        {
            publisher.shutdown();
            authority.stop_renewer();
        }
        if let Some(a) = lock(&self.authority).take() {
            a.stop_renewer();
        }
        // A kept session: its drop leaks the control hold when it is past the
        // flip, which is what a process end does anyway.
        drop(lock(&self.session).take());
    }
}

impl Drop for AddState {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The engine as an add drives it: its control calls, the two admission
/// figures the publisher is seeded from, and the waker the lease calls when
/// the fence changes.
pub struct EngineAdd(pub Arc<Engine>);

impl ControlCommits for EngineAdd {
    fn hold(&self) -> IfaceResult<ControlHold> {
        self.0.hold()
    }

    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> IfaceResult<SealedControl> {
        self.0.seal(hold, kind)
    }

    fn install(&self, hold: &ControlHold, sealed: &SealedControl) -> IfaceResult<CommitSeq> {
        self.0.install(hold, sealed)
    }

    fn adopt(&self, hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> IfaceResult<CommitSeq> {
        self.0.adopt(hold, seq, bytes)
    }
}

impl AddEngine for EngineAdd {
    fn admitted_bytes(&self) -> u64 {
        self.0.admitted_bytes()
    }

    fn journal_charged(&self) -> u64 {
        self.0.journal_charged()
    }

    fn waker(&self) -> Waker {
        self.0.waker()
    }
}

/// What one add needs besides what the stack holds.
pub struct AddRequest {
    /// The operator's request.
    pub cfg: AddConfig,
    /// The lease step: its own backend handle (`call_cap` of 10 s or less), the
    /// data lanes, the clock the engine runs on.
    pub lease: LeaseDeps,
    /// The doctor.
    pub probe: Arc<dyn AuthorityProbe>,
    /// What is live (the production mark over the stack's handles is M16's).
    pub live: Arc<dyn LiveSetSource>,
    /// The sealed local objects (`FsLocalObjects` over the volume directory).
    pub local: Arc<dyn LocalObjects>,
    /// The crash hook of the add (`NoPoints` outside tests).
    pub points: Arc<dyn AddPoints>,
    /// Step 6: the switch of the local store's role, called once the CONFIG is
    /// durable (`NoEviction` until M12).
    pub eviction: Arc<dyn EvictionSwitch>,
}

impl AddRequest {
    /// A request with no crash hook.
    pub fn new(
        cfg: AddConfig,
        lease: LeaseDeps,
        probe: Arc<dyn AuthorityProbe>,
        live: Arc<dyn LiveSetSource>,
        local: Arc<dyn LocalObjects>,
    ) -> Self {
        Self {
            cfg,
            lease,
            probe,
            live,
            local,
            points: Arc::new(NoPoints),
            eviction: Arc::new(NoEviction),
        }
    }
}

/// Steps one add may take before the driver gives up (a progress of every
/// kind counts; a healthy add ends far below it).
const STEPS_MAX: u32 = 1 << 16;

/// Why [`VolumeStack::run_add`] did not finish the add.
#[derive(Debug, thiserror::Error)]
pub enum AddRunError {
    /// The add stopped (a typed refusal, a crash point). Past the `EpochPut`
    /// intent its hold is kept until the process ends.
    #[error(transparent)]
    Add(#[from] AddError),
    /// The add stopped with its hold kept and its session kept in
    /// [`AddState`]: the next `run_add`, after the cause is lifted, continues
    /// it (an `Ambiguous` PUT is the usual one). The volume stays parked in
    /// `Claiming` meanwhile, and detach answers `Held`: only a finished add or
    /// a process end ends that.
    #[error("the add is stuck: {0:?}")]
    Stuck(StuckReason),
    /// The add did not end in the step bound.
    #[error("the add did not end in {STEPS_MAX} steps")]
    NoProgress,
    /// This open has nothing to run: the add already ran, or it is class C
    /// (finished; the attach path takes over), or another call is running.
    #[error("nothing to run: {0}")]
    NotRunnable(&'static str),
    /// The lease runs on another clock than the engine (the add's budget, the
    /// lease's validity and the publisher's figures are all read on one).
    #[error("the lease's clock is not the clock the engine runs on")]
    ClockMismatch,
    /// The caller's cancel check fired between two steps (a quiesce, an
    /// exit). Past the flip the session is kept like after any other stop.
    #[error("the add was cancelled")]
    Cancelled,
}

/// What the caller watches while an add runs: a cancel check read before each
/// step and a report of the step that comes next.
pub struct AddCtl<'a> {
    /// True when the add must stop at the next step boundary.
    pub cancel: &'a dyn Fn() -> bool,
    /// The step the add enters (a short name for `status`).
    pub step: &'a dyn Fn(AddStep),
}

/// The steps `status` shows while an add runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddStep {
    /// Step 0: the preflight and the doctor.
    Preflight,
    /// The bucket's own checks.
    Bucket,
    /// The lease.
    Lease,
    /// The copy rounds.
    Copy,
    /// The barrier, the commits and the CONFIG.
    Barrier,
    /// The EPOCH claim.
    Epoch,
    /// The flip's last steps.
    Finish,
}

impl VolumeStack {
    /// Runs one add on this open to its end: a fresh start for a volume with
    /// no add in progress (or one before the flip), the resume for a held
    /// open. The lease and the publisher stay alive in [`AddState`]. Returns
    /// the CONFIG's slot.
    ///
    /// A call after one that ended past the `EpochPut` intent continues that
    /// session (the request is not read again). It blocks on S3 for up to
    /// 65 536 steps: M16 calls it from `spawn_blocking`.
    ///
    /// # Errors
    /// [`AddRunError`]. After a typed stop past the `EpochPut` intent the
    /// volume stays parked in `Claiming` until a call goes through or the
    /// process ends.
    pub fn run_add(&self, req: AddRequest) -> Result<CommitSeq, AddRunError> {
        self.run_add_with(
            req,
            &AddCtl {
                cancel: &|| false,
                step: &|_| {},
            },
        )
    }

    /// [`run_add`](Self::run_add) with a cancel check and a step report: the
    /// daemon's `backend add` stops at the next step boundary on a quiesce.
    ///
    /// # Errors
    /// As [`run_add`](Self::run_add), and [`AddRunError::Cancelled`].
    pub fn run_add_with(
        &self,
        req: AddRequest,
        ctl: &AddCtl<'_>,
    ) -> Result<CommitSeq, AddRunError> {
        let st = &self.add;
        if st.is_finished() {
            return Err(AddRunError::NotRunnable("the add already ran on this open"));
        }
        let mut kept = match st.session.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(AddRunError::NotRunnable(
                    "another run_add is running on this open",
                ))
            }
        };
        let mut add = match kept.take() {
            Some(session) => session,
            None => self.new_session(req)?,
        };
        // The copy and the barrier execute only for a session that has not
        // passed the point of no return: a parked or resumed one (a held open
        // is always past it, its intent says `EpochPut` or later) runs the
        // flip's end, nothing of the copy. The collector keeps what a held root
        // hints for the length of this guard alone (`HoldPins::exec_guard`).
        // It ends on every way out of the call, a panic included.
        let _executing = (!add.is_past_the_flip()).then(|| st.switches.holds.exec_guard());
        match self.drive(&mut add, ctl) {
            Ok(()) => {
                let finished = add.finish().map_err(|_| {
                    AddRunError::NotRunnable("the session is done but has nothing to hand over")
                })?;
                let slot = finished.config_slot;
                *lock(&st.finished) = Some(finished);
                Ok(slot)
            }
            Err(e) => {
                if add.is_past_the_flip() {
                    *kept = Some(add);
                }
                Err(e)
            }
        }
    }

    /// The session of a first call: a fresh start, or the resume of a held
    /// open.
    fn new_session(&self, req: AddRequest) -> Result<BackendAdd, AddRunError> {
        let st = &self.add;
        if !same_clock(&req.lease.clock, &self.clock) {
            return Err(AddRunError::ClockMismatch);
        }
        let ports = Ports {
            dir: Arc::new(self.store.clone()),
            commits: Arc::new(self.store.clone()),
            codec: self.crypto.meta().clone(),
            intents: st.intents.clone(),
            points: req.points,
        };
        let deps = AddDeps {
            ports,
            probe: req.probe,
            space: self.space.clone(),
            lease: req.lease,
            holds: st.switches.holds.clone(),
            pins: st.switches.pins.clone(),
            local: req.local,
            live: req.live,
            flip: Some(FlipDeps {
                authority: st.switches.authority.clone(),
                observer: st.switches.observer.clone(),
                pressure: st.switches.pressure.clone(),
                admitted: st.switches.admitted.clone(),
                gc: Arc::new(self.store.clone()),
                hint: Arc::new(FsSyncHint::new(&self.voldir)),
                publish_points: Arc::new(PublishNoPoints),
            }),
            eviction: Arc::new(PersistRole::new(self.store.clone(), req.eviction)),
        };
        match &st.plan {
            OpenPlan::NoAdd | OpenPlan::Unheld { .. } => Ok(BackendAdd::open(req.cfg, deps)?),
            OpenPlan::Held { .. } => {
                let hold = lock(&st.hold)
                    .take()
                    .ok_or(AddRunError::NotRunnable("the held open's hold was taken"))?;
                let authority = lock(&st.authority).take();
                BackendAdd::resume(req.cfg, deps, &st.plan, hold, authority).map_err(|refused| {
                    // Given back: a corrected request resumes with them.
                    let ResumeRefused {
                        error,
                        hold,
                        authority,
                    } = *refused;
                    st.keep_hold(Some(hold));
                    *lock(&st.authority) = authority;
                    AddRunError::Add(error)
                })
            }
            OpenPlan::Finish => Err(AddRunError::NotRunnable(
                "the add is finished; the attach path takes over",
            )),
        }
    }

    /// Steps `add` to its end.
    fn drive(&self, add: &mut BackendAdd, ctl: &AddCtl<'_>) -> Result<(), AddRunError> {
        let engine = EngineAdd(self.engine.clone());
        (ctl.step)(AddStep::Preflight);
        for _ in 0..STEPS_MAX {
            if (ctl.cancel)() {
                return Err(AddRunError::Cancelled);
            }
            let next = match add.step_with(&engine)? {
                Progress::Done { .. } => return Ok(()),
                Progress::Stuck { reason } => return Err(AddRunError::Stuck(reason)),
                Progress::Preflighted { .. } => AddStep::Bucket,
                Progress::BucketReady => AddStep::Lease,
                Progress::Leased | Progress::Copied { .. } | Progress::BarrierAborted { .. } => {
                    AddStep::Copy
                }
                Progress::CopyDone { .. } | Progress::CommitsPut { .. } => AddStep::Barrier,
                Progress::ConfigInstalled { .. } => AddStep::Epoch,
                Progress::EpochClaimed { .. } => AddStep::Finish,
            };
            (ctl.step)(next);
        }
        Err(AddRunError::NoProgress)
    }
}

/// True when both are the same clock object.
fn same_clock(a: &Arc<dyn Clock>, b: &Arc<dyn Clock>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "backendadd_tests.rs"]
mod tests;
