//! Small-bound runs that finish in seconds, so `cargo test --workspace`
//! exercises the model without the long gate runs.

mod common;

use std::time::Duration;

use common::{exhaustive, until};
use lunix_model::props::I1;
use lunix_model::{Mutant, Params};

fn small() -> Params {
    Params {
        slots: 4,
        tmax: 5,
        emax: 2,
        obj: 2,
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

#[test]
fn small_bounds_catch_skip_slot_check() {
    let p = small().with_mutant(Mutant::SkipSlotCheck);
    let run = until(p, I1, Duration::from_secs(300));
    assert!(run.found.contains(&I1));
}
