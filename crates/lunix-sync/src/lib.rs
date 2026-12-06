//! Everything that talks to the authority and implements the `lunix-iface`
//! seams for the engine (plan 02, M5-M9, M13, M14).
//!
//! This crate is a skeleton created by M0 so that parallel milestones never
//! both create `lib.rs`; each milestone fills its own module directory.
//! Nobody owns this file, the crate's `Cargo.toml` or a shared
//! `tests/common/`: a milestone that needs a crate dependency or a shared
//! type asks the lead. `reconcile` (attach reconcile, M13) is not in the
//! plan's list of skeleton modules.

#![forbid(unsafe_code)]

pub mod backendadd;
pub mod chain;
pub mod import;
pub mod lease;
pub mod publish;
pub mod reap;
pub mod reconcile;
