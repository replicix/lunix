//! Initial sync of a local-only volume to a new backend and the CONFIG commit (M9).
//!
//! | module | what |
//! |---|---|
//! | [`intent`] | `state/backend-add`: the operation's durable record |
//! | [`plan`] | `open_plan`: what an open does with the record it finds |

pub mod intent;
pub mod plan;

pub use intent::{FsIntentStore, Intent, IntentError, IntentStore, Mark, MemIntentStore, Phase};
pub use plan::{open_plan, ChainFacts, HeldClass, Marker, OpenPlan};
