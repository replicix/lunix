//! Initial sync of a local-only volume to a new backend and the CONFIG commit (M9).
//!
//! | module | what |
//! |---|---|
//! | [`session`](BackendAdd) | the session: one add, owned by one value, steps 0 to 3 |
//! | [`intent`] | `state/backend-add`: the operation's durable record |
//! | [`plan`] | `open_plan`: what an open does with the record it finds |
//! | [`config`] | [`AddConfig`], [`Ports`] |
//! | [`url`] | the normalised backend URL |
//! | `preflight` | step 0 |
//! | `lease` | step 3: the lease, the floor, the re-acquire after a fence |
//! | `bucket` | steps 1 and 2: `volume`, the keyring, the prefix rule |
//! | `barrier` | step 5 up to 5a: the hold, the last delta, the mark, the commits (C9) |
//! | `flip` | step 5b: health, the arm, the EPOCH claim (C10) |
//! | `finish` | steps 5c and 5d: the CONFIG, the confirmation, the end, `finish` (C11) |
//! | [`eviction`] | step 6: the seam that gives the local store its role (C13) |
//! | `resume` | the resume driver: held opens (classes A, B), class C, `abandon` (C12) |
//! | [`switch`] | the one-way wrappers a local volume is opened with (S-3) |
//! | [`copy`] | step 4: the live set, the rounds, the upload, the content proof (C8) |
//! | [`holds`] | the copy's pins, the window, the held-bytes peak, the space rule (C7) |
//! | [`error`] | [`AddError`] |
//! | [`status`] | [`AddStatus`] |
//! | [`points`] | [`POINTS`], [`AddPoints`] |

/// A crash point: the process-level `crashpoint!` (compiled out unless the
/// `crashpoints` feature is on), then the test hook, whose `Err` is the
/// process death.
macro_rules! point {
    ($pts:expr, $name:literal) => {{
        lunix_iface::crashpoint!($name);
        $pts.hit($name).map_err($crate::backendadd::AddError::Point)
    }};
}

pub(crate) mod barrier;
pub(crate) mod bucket;
mod closure;
pub mod config;
pub(crate) mod copy;
pub mod error;
pub mod eviction;
mod finish;
mod flip;
pub mod holds;
pub mod intent;
pub(crate) mod lease;
mod local;
pub mod plan;
pub mod points;
pub(crate) mod preflight;
mod resume;
mod session;
pub mod status;
pub mod switch;
pub mod url;

pub use bucket::Found;
pub use config::{AddConfig, AddEngine, FlipDeps, Ports};
pub use copy::{LiveSet, LiveSetSource, Unsettled};
pub use error::{AddError, ClosureGap, UrlRefused};
pub use eviction::{EvictionSwitch, NoEviction, StoreRole};
pub use finish::Finished;
pub use holds::{HeldPeak, HoldPins};
pub use intent::{FsIntentStore, Intent, IntentError, IntentStore, Mark, MemIntentStore, Phase};
pub use lease::LeaseDeps;
pub use plan::{open_plan, ChainFacts, HeldClass, Marker, OpenPlan};
pub use points::{AddPoints, NoPoints, CLAIM_POINTS, POINTS};
pub use preflight::{AuthorityProbe, DoctorProbe, Notice, Preflight};
pub use resume::{acquire_for_open, finish_resumed, plan_for_open, ResumeRefused};
pub use session::{AddDeps, BackendAdd, Progress};
pub use status::{AddStatus, BarrierAbort, StatusPhase, StuckReason};
pub use switch::{
    EngineAdmitted, SwitchAuthority, SwitchError, SwitchObserver, SwitchPins, SwitchPressure,
};

/// What the integration tests of this crate drive step by step: the steps of a
/// session that the public API runs through [`BackendAdd::step`] and
/// [`BackendAdd::step_with`], and the window helpers of the copy. Compiled only
/// with the `testsupport` feature (the crate's own dev-dependency turns it
/// on); never part of the API.
#[cfg(feature = "testsupport")]
#[doc(hidden)]
pub mod testsupport {
    use lunix_iface::sync::{ControlCommits, ControlHold};

    use super::{AddEngine, AddError, BackendAdd, Found, Preflight, Progress};
    use crate::lease::Authority;

    pub use super::copy::{local_window, named_by_window, prove_existing};

    /// The steps of a [`BackendAdd`], one call each.
    pub trait Internals {
        /// Step 4, one round.
        fn copy_round(&mut self) -> Result<Progress, AddError>;
        /// Step 0.
        fn preflight(&mut self) -> Result<&Preflight, AddError>;
        /// Steps 1 and 2.
        fn bucket_objects(&mut self) -> Result<&Found, AddError>;
        /// Step 3.
        fn acquire_lease(&mut self) -> Result<(), AddError>;
        /// A lease latched by grace is replaced.
        fn reacquire_if_fenced(&mut self) -> Result<bool, AddError>;
        /// The authority for the flip's wrappers.
        fn arm_authority(&mut self) -> Result<Authority, AddError>;
        /// The copy window moves.
        fn slide_window(&mut self, to: u64) -> Result<bool, AddError>;
        /// One round's held-bytes measure.
        fn record_held(&mut self, before_slide: u64, after_slide: u64) -> Result<u64, AddError>;
        /// The space rule.
        fn check_space(&mut self) -> Result<(), AddError>;
        /// A hold of the test's own goes to the session.
        fn adopt_hold(&mut self, hold: ControlHold);
        /// Step 5 up to 5a.
        fn barrier(&mut self, ctl: &dyn ControlCommits) -> Result<Progress, AddError>;
        /// Step 5b.
        fn flip(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError>;
        /// Step 5c.
        fn commit_config(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError>;
        /// Step 5d.
        fn complete(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError>;
    }

    impl Internals for BackendAdd {
        fn copy_round(&mut self) -> Result<Progress, AddError> {
            BackendAdd::copy_round(self)
        }
        fn preflight(&mut self) -> Result<&Preflight, AddError> {
            BackendAdd::preflight(self)
        }
        fn bucket_objects(&mut self) -> Result<&Found, AddError> {
            BackendAdd::bucket_objects(self)
        }
        fn acquire_lease(&mut self) -> Result<(), AddError> {
            BackendAdd::acquire_lease(self)
        }
        fn reacquire_if_fenced(&mut self) -> Result<bool, AddError> {
            BackendAdd::reacquire_if_fenced(self)
        }
        fn arm_authority(&mut self) -> Result<Authority, AddError> {
            BackendAdd::arm_authority(self)
        }
        fn slide_window(&mut self, to: u64) -> Result<bool, AddError> {
            BackendAdd::slide_window(self, to)
        }
        fn record_held(&mut self, before_slide: u64, after_slide: u64) -> Result<u64, AddError> {
            BackendAdd::record_held(self, before_slide, after_slide)
        }
        fn check_space(&mut self) -> Result<(), AddError> {
            BackendAdd::check_space(self)
        }
        fn adopt_hold(&mut self, hold: ControlHold) {
            BackendAdd::adopt_hold(self, hold);
        }
        fn barrier(&mut self, ctl: &dyn ControlCommits) -> Result<Progress, AddError> {
            BackendAdd::barrier(self, ctl)
        }
        fn flip(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError> {
            BackendAdd::flip(self, engine)
        }
        fn commit_config(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError> {
            BackendAdd::commit_config(self, engine)
        }
        fn complete(&mut self, engine: &dyn AddEngine) -> Result<Progress, AddError> {
            BackendAdd::complete(self, engine)
        }
    }
}
