//! M2b: the scenario families. Each family widens the M2 model by one group of
//! switches and has its own small exhaustive bound (complete within 30
//! minutes and 8 GiB), a coverage run that proves the new states are reached,
//! and its mutants (in `mutants.rs`).
//!
//! Run with `cargo test -p lunix-model --release --test families -- --ignored
//! --nocapture`.

mod common;

use common::{assert_gate, coverage, exhaustive, report, CAP};
use lunix_model::{Family, Params};

fn exhaustive_family(f: Family, label: &str) {
    let p = Params::family(f);
    let run = exhaustive(p, CAP);
    report(label, &run);
    assert_gate(p, &run);
}

const DEDUP: &str = "C_dedup_on_evicted_segment";

fn coverage_family(f: Family, label: &str) {
    // The dedup hit on an evicted segment needs three cuts in one tenure (add,
    // drop, reference after the evict): it has its own bound below.
    coverage(Params::family(f), label, true, &[DEDUP]);
}

/// A dedup hit on an evicted segment: one tenure, three cuts, no crash or
/// renewal, so the depth-first search reaches it.
#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn own_record_dedup_on_evicted_coverage() {
    let p = Params {
        slots: 4,
        obj: 1,
        cut_max: 3,
        renew_max: 0,
        crash_max: 0,
        ..Params::family(Family::OwnRecord)
    };
    coverage_only(p, DEDUP);
}

fn coverage_only(p: Params, name: &'static str) {
    use stateright::{Checker, HasDiscoveries, Model};
    let p = Params { track: true, ..p };
    let c = lunix_model::LunixModel::new(p)
        .checker()
        .threads(common::threads())
        .finish_when(HasDiscoveries::AllOf(std::collections::BTreeSet::from([
            name,
        ])))
        .timeout(CAP)
        .spawn_dfs()
        .join();
    let found = c.discoveries();
    eprintln!(
        "dedup_on_evicted: generated {} unique {}",
        c.state_count(),
        c.unique_state_count()
    );
    let path = found
        .get(name)
        .unwrap_or_else(|| panic!("{name} is not reached"));
    let model = lunix_model::LunixModel::new(p);
    let trace = lunix_model::Trace::from_path(&model, path).expect("replays");
    trace.verify(&model).expect("verifies");
    eprintln!("{name}: witness of {} steps replays", trace.steps.len());
}

#[test]
#[ignore = "the M2b gate: up to 30 minutes; run with --release -- --ignored"]
fn own_record_exhaustive() {
    exhaustive_family(Family::OwnRecord, "own_record");
}

#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn own_record_coverage() {
    coverage_family(Family::OwnRecord, "own_record");
}

#[test]
#[ignore = "the M2b gate: up to 30 minutes; run with --release -- --ignored"]
fn procs_exhaustive() {
    exhaustive_family(Family::Procs, "procs");
}

#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn procs_coverage() {
    coverage_family(Family::Procs, "procs");
}

#[test]
#[ignore = "the M2b gate: up to 30 minutes; run with --release -- --ignored"]
fn lost_responses_exhaustive() {
    exhaustive_family(Family::LostResponses, "lost_responses");
}

#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn lost_responses_coverage() {
    coverage_family(Family::LostResponses, "lost_responses");
}

#[test]
#[ignore = "the M2b gate: up to 30 minutes; run with --release -- --ignored"]
fn fenced_detach_exhaustive() {
    exhaustive_family(Family::FencedDetach, "fenced_detach");
}

#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn fenced_detach_coverage() {
    coverage_family(Family::FencedDetach, "fenced_detach");
}

#[test]
#[ignore = "the M2b gate: up to 30 minutes; run with --release -- --ignored"]
fn lease_and_tip_exhaustive() {
    exhaustive_family(Family::LeaseAndTip, "lease_and_tip");
}

#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn lease_and_tip_coverage() {
    coverage_family(Family::LeaseAndTip, "lease_and_tip");
}

#[test]
#[ignore = "the M2b gate: up to 30 minutes; run with --release -- --ignored"]
fn wide_exhaustive() {
    exhaustive_family(Family::Wide, "wide");
}

#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn wide_coverage() {
    coverage_family(Family::Wide, "wide");
}
