//! The cache tier: slab, tiered segment and pack reads, readahead and
//! eviction (plan 02, M10-M12).
//!
//! This crate is a skeleton created by M0 so that parallel milestones never
//! both create `lib.rs`; each milestone fills its own module directory.
//! `inventory` is not in the plan's list of skeleton modules: M10 owns its
//! directory and no milestone owns this file.

#![forbid(unsafe_code)]

pub mod evict;
pub mod inventory;
pub mod readahead;
pub mod slab;
pub mod tier;
