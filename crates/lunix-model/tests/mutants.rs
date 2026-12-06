//! M2 gate: every mutant is caught by the invariant the plan names, within
//! the same bounds as the exhaustive runs.
//!
//! Run with `cargo test -p lunix-model --release --test mutants -- --ignored
//! --nocapture`.

mod common;

use std::time::Duration;

use common::{exhaustive, report, until};
use lunix_model::props::{I7, I7D};
use lunix_model::{Mutant, Params};

const CAP: Duration = Duration::from_secs(30 * 60);

#[test]
#[ignore = "the M2 gate; run with --release -- --ignored"]
fn all_mutants() {
    for m in Mutant::ALL {
        let named = m.invariant();
        let run = until(Params::gate_two().with_mutant(m), named, CAP);
        report(m.name(), &run);
        assert!(
            run.found.contains(&named),
            "{} is not caught by {named} (found {:?})",
            m.name(),
            run.found
        );
    }
}

/// `m_delete_without_valid_until` breaks the depth rule only: I7 itself (the
/// clock-free safety) still holds in the whole space.
#[test]
#[ignore = "the M2 gate; a full run; run with --release -- --ignored"]
fn depth_mutant_is_not_required_for_i7() {
    let p = Params::gate_two().with_mutant(Mutant::DeleteWithoutValidUntil);
    let run = exhaustive(p, CAP);
    report("m_delete_without_valid_until (full)", &run);
    assert!(run.done, "the run did not finish");
    assert!(run.found.contains(&I7D), "the depth mutant is not caught");
    assert!(!run.found.contains(&I7), "I7 needs the depth rule");
}
