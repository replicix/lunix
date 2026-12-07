//! Small-bound runs that finish in seconds, so `cargo test --workspace`
//! exercises the model without the long gate runs.

mod common;

use std::time::Duration;

use common::{exhaustive, until};
use lunix_model::props::I1;
use lunix_model::{Mutant, Params};

fn small() -> Params {
    Params {
        slots: 3,
        tmax: 2,
        emax: 2,
        obj: 1,
        backlog: 1,
        renew_max: 0,
        cut_max: 1,
        crash_max: 0,
        ..Params::normal()
    }
}

#[test]
fn small_bounds_hold() {
    let p = small();
    let run = exhaustive(p, Duration::from_secs(300));
    eprintln!("smoke: {} unique states", run.unique);
    assert!(run.done);
    let (always, _) = common::expectations(p);
    for name in always {
        assert!(!run.found.contains(&name), "counterexample for {name}");
    }
}

/// The same bounds with every M2b switch off (the M2 model).
#[test]
fn small_bounds_hold_narrow() {
    let p = small().narrow();
    let run = exhaustive(p, Duration::from_secs(300));
    eprintln!("smoke narrow: {} unique states", run.unique);
    assert!(run.done);
    let (always, _) = common::expectations(p);
    for name in always {
        assert!(!run.found.contains(&name), "counterexample for {name}");
    }
}

#[test]
fn small_bounds_catch_skip_slot_check() {
    let p = small().with_mutant(Mutant::SkipSlotCheck);
    let run = until(p, I1, Duration::from_secs(300));
    assert!(run.found.contains(&I1));
}
