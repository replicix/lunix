//! The Stateright model of cut, commit and lease, its mutants and the trace
//! conformance check (plan 02, M2).
//!
//! The model is the contract the code is checked against: before coding, its
//! exhaustive run and its mutants validate the protocol rules M5-M9 and M14
//! implement; afterwards M17 replays its traces ([`Trace`]) against the real
//! `lunix-sync` on the fault store.
//!
//! What is modelled, in the plan's terms: a bucket with a lease (ETag
//! counter), create-only commit slots, objects and deletes; owners with a
//! phase, clock offset, pause flag, local chain, unpublished backlog, persisted
//! condemned flags and one publisher request and one collector DELETE in
//! flight that may land after the owner is gone. The actions and invariants
//! are in [`Action`] and [`props`]; the bounds and the mutants in [`Params`]
//! and [`Mutant`].
//!
//! M2b widening (each behind a [`Params`] switch, on in `Params::normal()`, off
//! in the gate bounds A and C; the families of [`Family`] switch groups on):
//! guards read the owner's own record (S1), dedup may hit an evicted segment
//! (S2), requests in flight are per owner and per process and a dead process's
//! request lands unseen (S3), responses of the EPOCH PUT and of lease acquire
//! and renewal may be lost and a commit-object DELETE is in flight under the
//! depth fence and keeps the newest EPOCH (S4), a `Fenced` owner may detach
//! (S6), the lease object may be deleted (S9) and an attach may read a stale
//! tip (S10).
//!
//! Abstractions (each stated where it is used): the map is a set of segment
//! ids named by a FULL; `retain_last` is 1 (the retained window of a FULL is
//! the FULL itself and what follows), which only narrows the roots without
//! changing the argument; CONFIG commits are folded into EPOCH commits (both
//! are control commits taken by `adopt`); a late PUT of a commit below the
//! retained floor is not modelled (no reader looks there).

#![forbid(unsafe_code)]

pub mod json;
pub mod model;
pub mod props;
pub mod state;
pub mod symmetry;
pub mod trace;

pub use model::{Action, Family, LunixModel, Mutant, Params};
pub use state::State;
pub use trace::{Trace, TraceError};
