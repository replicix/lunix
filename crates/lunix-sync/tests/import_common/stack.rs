//! The real engine over the tier (`TieredSegments`, `TieredPacks`) as its store:
//! the seam the attach tests (E5) and the round trip (G1) open volumes through.
//!
//! It is the engine bench of the miss tests, included by path, so the tier and
//! the engine are the real ones and only the bucket is the fault store:
//!
//! ```ignore
//! #[path = "../../lunix-cache/tests/miss_common/mod.rs"]
//! mod miss_common;       // at the crate root of the test target
//! mod import_common;     // then `use import_common::stack::*;`
//! ```
//!
//! A test writes through the engine, commits, and *evicts* segments or packs:
//! they are sealed for the bucket, named in the tier's inventory and hidden from
//! the local store, so every later read of them is a miss that goes to the
//! bucket (the same state an imported volume starts in).
#![allow(dead_code, reason = "every test target uses a different part")]

#[path = "../../../lunix-cache/tests/miss_common/engine.rs"]
pub mod bench;

pub use bench::*;
