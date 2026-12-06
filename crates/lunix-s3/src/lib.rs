//! The S3 client: lanes, AIMD, hedged ranged GET, a blocking facade and the
//! doctor (plan 02, M3 and M4).
//!
//! This crate is a skeleton created by M0 so that parallel milestones never
//! both create `lib.rs`; M3 fills it and M4 owns `doctor`.

#![forbid(unsafe_code)]

pub mod doctor;
