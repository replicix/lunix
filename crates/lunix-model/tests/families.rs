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
    // The hit on an evicted segment of an earlier tenure needs five slots; at
    // the full bound A the depth-first search does not reach it within 1.5e9
    // generated states (it is a deep corner), and the four-slot families
    // cannot hold it. It is asserted at the two bounds below.
    coverage(Params::family(f), label, true, &[DEDUP]);
}

/// The same hit at the smallest bound that holds it: one object per epoch and
/// no renewal (bound A's other budgets), so the depth-first search reaches it.
#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn dedup_on_evicted_earlier_epoch_coverage() {
    let p = Params {
        obj: 1,
        renew_max: 0,
        crash_max: 0,
        ..Params::family(Family::OwnRecord)
    };
    coverage(
        p,
        "dedup_earlier_epoch",
        true,
        &["C_evict_of_absent_segment"],
    );
}

/// The F5(d) shape at that bound: a crash and a DELETE of a past process may
/// still land (`procs`), beside the dedup hit.
#[test]
#[ignore = "the M2b gate; run with --release -- --ignored"]
fn dedup_on_evicted_earlier_epoch_with_zombie_coverage() {
    let p = Params {
        obj: 1,
        renew_max: 0,
        crash_max: 1,
        procs: true,
        ..Params::family(Family::OwnRecord)
    };
    coverage(
        p,
        "dedup_earlier_epoch+procs",
        true,
        &[
            "C_evict_of_absent_segment",
            "C_two_puts_in_flight",
            "C_two_deletes_in_flight",
        ],
    );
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
    // At the Wide bound (one segment per epoch, one cut per tenure) the dedup
    // hit, two DELETEs at once and the kept newest EPOCH cannot occur: they
    // are proved in their own families above.
    let skip = [
        DEDUP,
        "C_two_deletes_in_flight",
        "C_commit_delete_keeps_newest_epoch",
    ];
    coverage(Params::family(Family::Wide), "wide", true, &skip);
}
