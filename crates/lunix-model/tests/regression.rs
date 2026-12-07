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
        ..Params::normal().narrow()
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

// ---------------------------------------------------------------------------
// M2b: the scenarios the widening opens, replayed on the correct model.

fn always_hold(m: &LunixModel, states: &[lunix_model::State]) {
    for p in m
        .properties()
        .into_iter()
        .filter(|p| p.expectation == stateright::Expectation::Always)
    {
        for (i, s) in states.iter().enumerate() {
            assert!((p.condition)(m, s), "{} fails at state {i}", p.name);
        }
    }
}

/// S3: a dead process's PUT lands after its restarted successor's own EPOCH.
#[test]
fn zombie_put_lands_after_the_successors_epoch() {
    use lunix_model::state::COV_ZOMBIE_PUT_AFTER_EPOCH;
    let m = LunixModel::new(Params {
        track: true,
        ..Params::family(lunix_model::Family::Procs)
    });
    let actions = [
        A::Acquire(0, false, 1),
        A::Reconcile(0),
        A::EpochPut(0),
        A::EpochInstall(0),
        A::Full(0, 0, true),
        A::Upload(0, 0),
        A::Publish(0), // the PUT of slot 1 is in flight ...
        A::Crash(0),   // ... and its process dies
        A::Restart(0),
        A::Acquire(0, false, 1), // the same host reclaims (local proof)
        A::Reconcile(0),         // case (b): the backlog is ahead of the bucket
        A::Publish(0),           // the new process sends its own PUT of slot 1
        A::LandPub(0, true),
        A::EpochPut(0),
        A::EpochInstall(0),
    ];
    let mut states = replay(&m, &actions);
    let before = *states.last().expect("states");
    assert!(before.ow(0).zp.is_some(), "the old PUT is still in flight");
    assert_eq!(before.ghost.cov2 & COV_ZOMBIE_PUT_AFTER_EPOCH, 0);
    // The old process's PUT lands now: the slot holds the same commit, so
    // nothing changes on the bucket, and nobody sees the response.
    let after = m
        .next_state(&before, A::LandOldPub(0))
        .expect("the zombie PUT lands");
    states.push(after);
    assert_ne!(after.ghost.cov2 & COV_ZOMBIE_PUT_AFTER_EPOCH, 0);
    assert_eq!(after.bucket.commits, before.bucket.commits);
    assert_eq!(after.ow(0).pubtip, before.ow(0).pubtip);
    always_hold(&m, &states);
    // Without per-process slots the request stays the restarted process's
    // own: nothing is a request of a past process.
    let narrow = LunixModel::new(Params {
        procs: false,
        ..m.p
    });
    let restarted = *replay(&narrow, &actions[..9]).last().expect("states");
    assert!(restarted.ow(0).pinf.is_some() && restarted.ow(0).zp.is_none());
}

/// S4: the EPOCH is created but the response is lost; the retry gets a 412
/// whose occupant is byte-equal and takes it as success.
#[test]
fn lost_epoch_response_then_byte_equal_412_is_success() {
    use lunix_model::state::{COV3_EPOCH_EQUAL, COV3_EPOCH_LOST};
    let m = LunixModel::new(Params {
        track: true,
        ..Params::family(lunix_model::Family::LostResponses)
    });
    let actions = [
        A::Acquire(0, false, 1),
        A::Reconcile(0),
        A::EpochPutLost(0),
    ];
    let mut states = replay(&m, &actions);
    let lost = *states.last().expect("states");
    assert_ne!(lost.ghost.cov3 & COV3_EPOCH_LOST, 0);
    assert!(lost.bucket.commits[0].is_some(), "the EPOCH is on the bucket");
    assert!(lost.ow(0).ep_slot.is_none(), "the owner does not know");
    let retry = m.next_state(&lost, A::EpochPut(0)).expect("the retry");
    assert_ne!(retry.ghost.cov3 & COV3_EPOCH_EQUAL, 0);
    assert_ne!(retry.ow(0).phase, lunix_model::state::Phase::Fenced);
    states.push(retry);
    let live = m.next_state(&retry, A::EpochInstall(0)).expect("install");
    assert_eq!(live.ow(0).phase, lunix_model::state::Phase::Live);
    states.push(live);
    always_hold(&m, &states);
}

/// S6: a `Fenced` owner detaches and acquires again without a crash.
#[test]
fn fenced_owner_detaches_and_reacquires() {
    use lunix_model::state::Phase;
    let m = LunixModel::new(Params {
        track: true,
        tmax: 4,
        ..Params::family(lunix_model::Family::FencedDetach)
    });
    let actions = [
        A::Acquire(0, false, 1),
        A::Reconcile(0),
        A::EpochPut(0),
        A::EpochInstall(0),
        A::Tick,
        A::Tick,
        A::Tick,
        A::SelfFence(0), // Live to Fencing: no renewal by valid_until
        A::Tick,
        A::SelfFence(0), // Fencing to Fenced after the grace
    ];
    let mut states = replay(&m, &actions);
    let fenced = *states.last().expect("states");
    assert_eq!(fenced.ow(0).phase, Phase::Fenced);
    let more = [
        A::Detach(0),
        A::Acquire(0, false, 1),
        A::Reconcile(0),
        A::EpochPut(0),
        A::EpochInstall(0),
    ];
    let mut s = fenced;
    for (i, a) in more.iter().enumerate() {
        s = m
            .next_state(&s, *a)
            .unwrap_or_else(|| panic!("step {i} {a:?} is not enabled"));
        states.push(s);
    }
    assert_eq!(s.ow(0).phase, Phase::Live);
    assert_eq!(s.ow(0).epoch, 2);
    assert_eq!(s.ghost.crashes, 0, "no crash was spent");
    always_hold(&m, &states);
    // The detach is only for a Fenced owner and only with the switch on.
    let live = states[4];
    assert!(m.next_state(&live, A::Detach(0)).is_none());
    assert!(LunixModel::new(Params {
        fenced_detach: false,
        ..m.p
    })
    .next_state(&fenced, A::Detach(0))
    .is_none());
}
