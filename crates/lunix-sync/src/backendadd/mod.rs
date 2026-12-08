//! Initial sync of a local-only volume to a new backend and the CONFIG commit (M9).
//!
//! | module | what |
//! |---|---|
//! | [`intent`] | `state/backend-add`: the operation's durable record |
//! | [`plan`] | `open_plan`: what an open does with the record it finds |
//! | [`error`] | [`AddError`] |
//! | [`status`] | [`AddStatus`] |
//! | [`points`] | [`POINTS`], [`AddPoints`] |

/// A crash point: the process-level `crashpoint!` (compiled out unless the
/// `crashpoints` feature is on), then the test hook, whose `Err` is the
/// process death.
// The first site is step 0 (the next commit); the walk test reads the sites.
#[allow(unused_macros)]
macro_rules! point {
    ($pts:expr, $name:literal) => {{
        lunix_iface::crashpoint!($name);
        $pts.hit($name).map_err($crate::backendadd::AddError::Point)
    }};
}

pub mod error;
pub mod intent;
pub mod plan;
pub mod points;
pub mod status;

pub use error::{AddError, UrlRefused};
pub use intent::{FsIntentStore, Intent, IntentError, IntentStore, Mark, MemIntentStore, Phase};
pub use plan::{open_plan, ChainFacts, HeldClass, Marker, OpenPlan};
pub use points::{AddPoints, NoPoints, POINTS};
pub use status::{AddStatus, StatusPhase};
