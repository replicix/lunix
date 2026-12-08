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
pub mod config;
pub mod copy;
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
pub use copy::{LiveSet, LiveSetSource};
pub use error::{AddError, UrlRefused};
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
