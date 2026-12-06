//! `FaultyStore`: a fault-injecting wrapper over any `ObjectStore`, with an op
//! log, a hold gate and bucket snapshots (plan 02, M1).
//!
//! This crate is a skeleton created by M0 so that parallel milestones never
//! both create `lib.rs`; M1 fills it.

#![forbid(unsafe_code)]
