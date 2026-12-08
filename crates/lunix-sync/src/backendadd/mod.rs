//! Initial sync of a local-only volume to a new backend and the CONFIG commit (M9).
//!
//! | module | what |
//! |---|---|
//! | [`intent`] | `state/backend-add`: the operation's durable record |
//! | [`plan`] | `open_plan`: what an open does with the record it finds |
//! | [`config`] | [`AddConfig`], [`Ports`] |
//! | [`url`] | the normalised backend URL |
//! | [`preflight`] | step 0 |
//! | [`lease`] | step 3: the lease, the floor, the re-acquire after a fence |
//! | [`bucket`] | steps 1 and 2: `volume`, the keyring, the prefix rule |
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

pub mod bucket;
pub mod config;
pub mod error;
pub mod intent;
pub mod lease;
mod local;
pub mod plan;
pub mod points;
pub mod preflight;
pub mod status;
pub mod url;

pub use config::{AddConfig, Ports};
pub use error::{AddError, UrlRefused};
pub use intent::{FsIntentStore, Intent, IntentError, IntentStore, Mark, MemIntentStore, Phase};
pub use lease::{attach_floor, LeaseDeps, LeaseHolder};
pub use plan::{open_plan, ChainFacts, HeldClass, Marker, OpenPlan};
pub use points::{AddPoints, NoPoints, POINTS};
pub use preflight::{AuthorityProbe, DoctorProbe, Notice, Preflight, PreflightDeps};
pub use status::{AddStatus, StatusPhase};
