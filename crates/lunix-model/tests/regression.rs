//! The I10 finding of the first run, kept as a regression (lead decision
//! 2026-12-06): with I10 read as "after the reconcile" the trace passes, and
//! a claimant that publishes from its stale chain (the mutant) violates I12.

mod common;

use lunix_model::props::{C_STALE, I10, I12};
use lunix_model::{Action as A, LunixModel, Mutant, Params};
use stateright::{Model, Property};

fn params() -> Params {
    Params {
        slots: 6,
        tmax: 4,
        emax: 3,
        obj: 1,
        ..Params::normal()
    }
}

fn trace() -> Vec<A> {
    vec![
        A::Acquire(1, false, 1),
        A::Reconcile(1),
        A::EpochPut(1),
        A::EpochInstall(1),
        A::Full(1, 0, true),
        A::Full(1, 1, false),
        A::Write(1),
        A::Mark(1),
        A::Upload(1, 0),
        A::Publish(1),
        A::Renew(1, -1),
        A::LandPub(1, true),
        A::Evict(1, 0),
        A::DelCommit(1),
        A::Publish(1),
        A::LandPub(1, false),
        A::Publish(1),
        A::Crash(1),
        A::Restart(1),
        A::LandPub(1, false),
        A::Tick,
        A::Tick,
        A::Acquire(0, false, 1),
        A::Reconcile(0),
        A::EpochPut(0),
        A::EpochInstall(0),
        A::Orphan(0, 0),
        A::Release(0),
        A::Acquire(1, false, -1),
        A::LandGc(0, false),
    ]
}

fn replay(m: &LunixModel, actions: &[A]) -> Vec<lunix_model::State> {
    let mut s = m.init_states()[0];
    let mut out = vec![s];
    for (i, a) in actions.iter().enumerate() {
        s = m
            .next_state(&s, *a)
            .unwrap_or_else(|| panic!("step {i} {a:?} is not enabled"));
        out.push(s);
    }
    out
}

fn holds(m: &LunixModel, name: &str, s: &lunix_model::State) -> bool {
    let p: Property<LunixModel> = m
        .properties()
        .into_iter()
        .find(|p| p.name == name)
        .expect("property exists");
    (p.condition)(m, s)
}

#[test]
fn stale_claimant_trace_passes_on_the_correct_model() {
    let m = LunixModel::new(params());
    let states = replay(&m, &trace());
    assert!(states.iter().all(|s| holds(&m, I10, s)), "I10 narrowed");
    assert!(states.iter().all(|s| holds(&m, I12, s)), "I12");
    let last = states.last().expect("states");
    assert!(
        holds(&m, C_STALE, last),
        "the stale-claimant state is reached"
    );
    // The claimant may not use its chain: publishing is not enabled.
    assert!(m.next_state(last, A::Publish(1)).is_none());
}

#[test]
fn stale_claimant_trace_fails_under_the_mutant() {
    let m = LunixModel::new(params().with_mutant(Mutant::UseChainBeforeReconcile));
    let mut actions = trace();
    actions.push(A::Publish(1));
    let states = replay(&m, &actions);
    let last = states.last().expect("states");
    assert!(
        !holds(&m, I12, last),
        "the mutant publishes before the reconcile"
    );
}

/// Finding 3 of the second stop: three owners, steal. A stale tenure (o2)
/// legitimately deletes an object that a claimant's freshly adopted window
/// still names; the claimant's EPOCH slot revalidates it. Passes with I10 on
/// `Live`/`Fencing` owners; a claimant that is destructive before its EPOCH
/// (the mutant) violates I12.
fn steal_params() -> Params {
    Params {
        slots: 4,
        tmax: 2,
        ..Params::gate_steal()
    }
}

fn steal_trace() -> Vec<A> {
    vec![
        A::Acquire(2, false, 0),
        A::Reconcile(2),
        A::EpochPut(2),
        A::EpochInstall(2),
        A::Full(2, 0, true),
        A::Write(2),
        A::Mark(2),
        A::Upload(2, 0),
        A::Publish(2),
        A::LandPub(2, true),
        A::Evict(2, 0),
        A::DelCommit(2),
        A::Crash(2),
        A::Restart(2),
        A::Acquire(2, false, 0),
        A::Reconcile(2),
        A::EpochPut(2),
        A::EpochInstall(2),
        A::Full(2, 1, true),
        A::Write(2),
        A::Mark(2),
        A::Upload(2, 2),
        A::Publish(2),
        A::Acquire(0, true, 0),
        A::Reconcile(0),
        A::LandPub(2, true),
        A::Orphan(2, 0),
        A::LandGc(2, false),
    ]
}

#[test]
fn finding3_trace_passes_on_the_correct_model() {
    let m = LunixModel::new(steal_params());
    let states = replay(&m, &steal_trace());
    for name in [I10, I12, "I3_commit_names_exist", "I7_delete_fence"] {
        assert!(states.iter().all(|s| holds(&m, name, s)), "{name}");
    }
    let last = states.last().expect("states");
    // The claimant may not collect before its EPOCH: the delete the mutant
    // enables is refused.
    assert!(m.next_state(last, A::Orphan(0, 2)).is_none());
}

#[test]
fn finding3_trace_fails_under_the_mutant() {
    let m = LunixModel::new(steal_params().with_mutant(Mutant::DestructiveWhileClaiming));
    let mut actions = steal_trace();
    actions.push(A::Orphan(0, 2));
    actions.push(A::LandGc(0, true));
    let states = replay(&m, &actions);
    let last = states.last().expect("states");
    assert!(!holds(&m, I12, last));
    // The delete removed an object the newest FULL names.
    assert!(!holds(&m, "I3_commit_names_exist", last));
    // ... and I7 already fails at the send, while the DELETE is in flight.
    assert!(!holds(&m, "I7_delete_fence", &states[states.len() - 2]));
}
