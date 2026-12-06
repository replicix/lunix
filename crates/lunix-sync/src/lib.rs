//! Everything that talks to the authority and implements the `lunix-iface`
//! seams for the engine (plan 02, M5-M9, M13, M14).
//!
//! This crate is a skeleton created by M0 so that parallel milestones never
//! both create `lib.rs`; each milestone fills its own module directory.

#![forbid(unsafe_code)]

pub mod backendadd;
pub mod chain;
pub mod import;
pub mod lease;
pub mod publish;
pub mod reap;
