//! M2 gate: both configurations explored exhaustively with no counterexample.
//!
//! Long: run with
//! `cargo test -p lunix-model --release --test exhaustive -- --ignored --nocapture`.

mod common;

use std::time::Duration;

use common::{assert_gate, exhaustive, report};
use lunix_model::Params;

/// The plan's cap: 30 minutes.
const CAP: Duration = Duration::from_secs(30 * 60);
/// The plan's floor on the explored states.
const MIN_STATES: usize = 1_000_000;

#[test]
#[ignore = "the M2 gate: up to 30 minutes; run with --release -- --ignored"]
fn two_owners() {
    let p = Params::gate_two();
    let run = exhaustive(p, CAP);
    report("two_owners", &run);
    assert_gate(p, &run);
    assert!(
        run.unique >= MIN_STATES,
        "bounds are vacuous: {}",
        run.unique
    );
}

#[test]
#[ignore = "the M2 gate: up to 30 minutes; run with --release -- --ignored"]
fn steal_three_owners() {
    let p = Params::gate_steal();
    let run = exhaustive(p, CAP);
    report("steal_three_owners", &run);
    assert_gate(p, &run);
    assert!(
        run.unique >= MIN_STATES,
        "bounds are vacuous: {}",
        run.unique
    );
}

/// Coverage: with the coverage bits on, every reconcile case, every way of
/// taking the lease and a remote delete are reachable (non-vacuity).
#[test]
#[ignore = "long; run with --release -- --ignored"]
fn coverage_two_owners() {
    let p = Params {
        track: true,
        ..Params::gate_two()
    };
    let run = exhaustive(p, CAP);
    report("coverage_two_owners", &run);
    assert_gate(p, &run);
}

#[test]
#[ignore = "long; run with --release -- --ignored"]
fn coverage_steal_three_owners() {
    let p = Params {
        track: true,
        ..Params::gate_steal()
    };
    let run = exhaustive(p, CAP);
    report("coverage_steal", &run);
    assert_gate(p, &run);
}
