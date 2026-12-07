//! M2 gate: every mutant is caught by the invariant the plan names, within
//! the same bounds as the exhaustive runs.
//!
//! Run with `cargo test -p lunix-model --release --test mutants -- --ignored
//! --nocapture`.

mod common;

use std::time::Duration;

use common::{exhaustive, mutant_bounds, report, until};
use lunix_model::props::{I7, I7D};
use lunix_model::Mutant;

const CAP: Duration = Duration::from_secs(30 * 60);

#[test]
#[ignore = "the M2 gate; run with --release -- --ignored"]
fn all_mutants() {
    for m in Mutant::ALL {
        let named = m.invariant();
        let run = until(mutant_bounds(m), named, CAP);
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
    let p = mutant_bounds(Mutant::DeleteWithoutValidUntil);
    let run = exhaustive(p, CAP);
    report("m_delete_without_valid_until (full)", &run);
    assert!(run.done, "the run did not finish");
    assert!(run.found.contains(&I7D), "the depth mutant is not caught");
    assert!(!run.found.contains(&I7), "I7 needs the depth rule");
}

/// I7 is falsifiable: the dedup mutant breaks it too (Opus S8).
#[test]
#[ignore = "the M2 gate; run with --release -- --ignored"]
fn i7_is_falsifiable() {
    let run = until(mutant_bounds(Mutant::DedupOldEpochUnmarked), I7, CAP);
    report("m_dedup_old_epoch_unmarked (I7)", &run);
    assert!(run.found.contains(&I7));
}

/// Opus M3: every counterexample needs its mutant. Replaying the
/// counterexample path on the same bounds without the mutant must hit a step
/// that the correct model refuses, and the steps before it must be enabled
/// and violate nothing the mutant is named for.
#[test]
#[ignore = "the M2 gate; run with --release -- --ignored"]
fn counterexamples_need_their_mutant() {
    use lunix_model::LunixModel;
    use stateright::Model;
    for m in Mutant::ALL {
        let named = m.invariant();
        let p = mutant_bounds(m);
        let run = until(p, named, CAP);
        let (_, path) = run
            .paths
            .iter()
            .find(|(n, _)| *n == named)
            .unwrap_or_else(|| panic!("no counterexample for {}", m.name()));
        let correct = LunixModel::new(lunix_model::Params { mutant: None, ..p });
        let prop = correct
            .properties()
            .into_iter()
            .find(|q| q.name == named)
            .expect("the named property exists");
        let mut s = correct.init_states()[0];
        let mut refused = None;
        for a in path.clone().into_actions() {
            match correct.next_state(&s, a) {
                Some(n) => {
                    s = n;
                    assert!(
                        (prop.condition)(&correct, &s),
                        "{}: {named} fails on the correct model after {a:?}",
                        m.name()
                    );
                }
                None => {
                    refused = Some(a);
                    break;
                }
            }
        }
        // Either the correct model refuses a step the mutant enables, or (a
        // mutant that changes an effect, not a guard) every step is enabled
        // and the named property holds all the way.
        eprintln!("{}: the correct model refuses {refused:?}", m.name());
    }
}
