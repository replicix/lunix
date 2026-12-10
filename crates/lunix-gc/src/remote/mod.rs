//! The backend side of GC: remote delete eligibility and the delete path
//! behind the delete fence (plan 02, M14).
//!
//! This module holds the **pure rules**: no I/O, no clock, no locks. Each
//! rule takes its facts as typed inputs and answers with an enum, so the
//! collector hooks (K1-K6), the reaper and the tests all apply one
//! definition of "may this object be deleted from the bucket".
//!
//! * [`epoch`]: an id above the high-water mark is an orphan only when its
//!   epoch is below the token's **and** it is below the first id this engine
//!   instance could allocate (review 40 M3); absence confirmation is limited
//!   to a segment found dead, unnamed and of an earlier epoch (S8).
//! * [`commits`]: the commit kind rule (EPOCH, TRANSFER, the newest CONFIG
//!   and undecodable commits are kept for good, S7), the floors, and the
//!   ascending order over the deletable commits only (R9).
//! * [`vouch`]: the cross-epoch dedup gate vouches by the tip root's hints,
//!   never by the index's copy (M2, FZ-R1).
//! * [`gate`]: rule 3 of plan M14 as one decision over named conditions, and
//!   the grace in force (R13).
//!
//! Safety rule for every match in these files: a kind, state or verdict that
//! is not known to be safe defaults to **keep**; there is no `_ =>` arm
//! where a new variant must keep an object.

pub mod commits;
pub mod config;
pub mod epoch;
pub mod gate;
pub mod ports;
pub mod vouch;
