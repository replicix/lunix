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

/// Coverage at the gate bounds (lead decision, Opus M2): with the coverage
/// ghosts on, depth-first search stops once every coverage property that the
/// configuration can reach has an example.
fn coverage(p: Params, label: &str) {
    use lunix_model::props::coverage_names;
    use stateright::{Checker, HasDiscoveries, Model};
    use std::collections::BTreeSet;
    let p = Params { track: true, ..p };
    let want = coverage_names(p.owners, p.advisory);
    let c = lunix_model::LunixModel::new(p)
        .checker()
        .threads(common::threads())
        .finish_when(HasDiscoveries::AllOf(BTreeSet::from_iter(
            want.iter().copied(),
        )))
        .target_state_count(1_500_000_000)
        .timeout(CAP)
        .spawn_dfs()
        .join();
    let found = c.discoveries();
    for n in &want {
        eprintln!(
            "{label} {n}: {}",
            if found.contains_key(n) {
                "reached"
            } else {
                "NOT REACHED"
            }
        );
    }
    for n in &want {
        assert!(found.contains_key(n), "{label}: {n} is not reached");
    }
}

#[test]
#[ignore = "the M2 gate; run with --release -- --ignored"]
fn coverage_two_owners() {
    coverage(Params::gate_two(), "A");
}

#[test]
#[ignore = "the M2 gate; run with --release -- --ignored"]
fn coverage_steal_three_owners() {
    // The coverage ghosts multiply the states, so the steal run uses three slots
    // (three tenures, a steal by the third owner) instead of gate C's four.
    coverage(
        Params {
            slots: 3,
            ..Params::gate_steal()
        },
        "C3",
    );
}
