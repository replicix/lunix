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
//! # A drop past the point of no return
//!
//! From the `EpochPut` intent on, a request may be in flight that the process
//! cannot prove will never land (M-3): the control hold is **leaked**, never
//! released, so that no FULL cut can take a slot a late EPOCH may fill. The
//! process end is what releases it. Before `EpochPut` a drop releases the hold.

use std::sync::Arc;

use lunix_iface::space::SpaceGate;
use lunix_iface::sync::ControlHold;

use super::bucket::{self, Found};
use super::config::{AddConfig, Ports};
use super::error::AddError;
use super::intent::{Intent, Phase};
use super::lease::{LeaseDeps, LeaseHolder};
use super::preflight::{self, AuthorityProbe, Preflight, PreflightDeps};
use super::status::{AddStatus, StatusPhase};
use crate::lease::Authority;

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
}

/// The next step [`BackendAdd::step`] runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Preflight,
    Bucket,
    Lease,
    Leased,
}

/// The lease as the session holds it.
enum Lease {
    /// Not acquired.
    None,
    /// Won, renewer running, replaceable before the flip.
    Held(LeaseHolder),
    /// Handed to the flip: never replaced again.
    Armed(Authority),
}

/// One backend add.
pub struct BackendAdd {
    cfg: AddConfig,
    deps: AddDeps,
    stage: Stage,
    intent: Option<Intent>,
    pf: Option<Preflight>,
    found: Option<Found>,
    lease: Lease,
    hold: Option<ControlHold>,
    status: AddStatus,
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
        Ok(Self {
            cfg,
            deps,
            stage: Stage::Preflight,
            intent,
            pf: None,
            found: None,
            lease: Lease::None,
            hold: None,
            status: AddStatus::default(),
        })
    }

    /// The request.
    pub fn config(&self) -> &AddConfig {
        &self.cfg
    }

    /// The figures for the daemon status.
    pub fn status(&self) -> AddStatus {
        AddStatus {
            held: self.hold.is_some(),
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
        match self.stage {
            Stage::Preflight => {
                let resumed = self.preflight()?.resumed;
                Ok(Progress::Preflighted { resumed })
            }
            Stage::Bucket => {
                self.bucket_objects()?;
                Ok(Progress::BucketReady)
            }
            Stage::Lease | Stage::Leased => {
                self.acquire_lease()?;
                Ok(Progress::Leased)
            }
        }
    }

    /// Step 0. Idempotent: a second call returns the first result.
    ///
    /// # Errors
    /// Every refusal of the preflight, typed.
    pub fn preflight(&mut self) -> Result<&Preflight, AddError> {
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
    pub fn bucket_objects(&mut self) -> Result<&Found, AddError> {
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
    pub fn acquire_lease(&mut self) -> Result<(), AddError> {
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
    pub fn reacquire_if_fenced(&mut self) -> Result<bool, AddError> {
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
    pub fn arm_authority(&mut self) -> Result<Authority, AddError> {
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

    /// Takes over the barrier's control hold: the session now keeps it across
    /// errors and leaks it on a drop past the point of no return.
    pub fn adopt_hold(&mut self, hold: ControlHold) {
        self.hold = Some(hold);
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
        if self.past_the_point_of_no_return() {
            if let Some(hold) = self.hold.take() {
                // M-3: never released from here; the process end does it.
                std::mem::forget(hold);
            }
        }
    }
}
