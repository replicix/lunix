//! M9 C10, step 5b on the real engine, publisher, lease and bucket: the
//! pre-flip health checks, the arm (the authority last), the own EPOCH
//! (`authority: None`), and the session held in `Claiming` with no `begin` and
//! no `confirm`. From the `EpochPut` intent on, nothing releases the hold: a
//! drop leaks it (M-3) and the first sealed bytes survive a stuck PUT.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use flip::*;
use lease_common::floor;
use lunix_engine::CommitOutcome;
use lunix_format::commit::Commit;
use lunix_format::{paths, CommitSeq, CryptoMode};
use lunix_iface::block::IoOp;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_s3::Backend;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{
    AddError, BarrierAbort, HeldClass, IntentStore, MemIntentStore, OpenPlan, Phase, Progress,
    StuckReason,
};
use lunix_sync::lease::AcquireMode;
use lunix_sync::publish::PublishState;

fn bucket_commit(backend: &Backend, seq: u64) -> Option<Vec<u8>> {
    let key = backend
        .volume_key(&paths::commit(CommitSeq(seq)))
        .expect("key");
    backend.get(&key, 1 << 24).ok().map(|g| g.body.to_vec())
}

fn is_busy(ctl: &dyn ControlCommits) -> bool {
    matches!(ctl.hold(), Err(e) if e.kind() == ErrorKind::Busy)
}

fn phase(intents: &MemIntentStore) -> Phase {
    intents.load().expect("load").expect("an intent").phase()
}

/// Steps until the progress matches `want`.
fn until(
    add: &mut lunix_sync::backendadd::BackendAdd,
    l: &Local,
    r: &common::Running,
    want: impl Fn(&Progress) -> bool,
) -> Progress {
    for _ in 0..256 {
        let p = add.step_with(&l.eng(&r.engine)).expect("step");
        if want(&p) {
            return p;
        }
    }
    panic!("the add did not get there in 256 steps");
}

fn to_commits(add: &mut lunix_sync::backendadd::BackendAdd, l: &Local, r: &common::Running) {
    until(add, l, r, |p| matches!(p, Progress::CommitsPut { .. }));
}

/// The flip ends held in `Claiming` with the own EPOCH on the bucket and
/// installed, `authority: None` in its body, the pins and the floor raised,
/// every wrapper armed (the authority last), the publisher idle, the baseline
/// read under the hold.
#[test]
fn add_flip_claims_the_epoch_held_in_claiming_in_every_mode() {
    for mode in all_modes() {
        let (l, r) = Local::with_data(mode);
        let host = l.rig.host("a");
        let (mut add, intents) = session(&l, &r, &host);
        to_commits(&mut add, &l, &r);
        let Phase::Barrier(mark) = phase(&intents) else {
            panic!("{mode:?}: Barrier");
        };
        let p = add.step_with(&l.eng(&r.engine)).expect("the flip");
        assert_eq!(
            p,
            Progress::EpochClaimed {
                seq: mark.epoch_slot
            },
            "{mode:?}"
        );
        let epoch = add.authority().expect("lease").epoch();
        // The intent is the point of no return.
        assert_eq!(
            phase(&intents),
            Phase::EpochPut {
                mark,
                lease_epoch: epoch.0
            },
            "{mode:?}"
        );
        // The EPOCH: bucket first, then local, the same bytes, our epoch, and
        // no authority named (S-6).
        let slot = mark.epoch_slot;
        let local = CommitStore::get(&r.store, CommitSeq(slot)).expect("installed");
        assert_eq!(
            bucket_commit(&host.backend, slot).as_deref(),
            Some(&local[..])
        );
        let Commit::Epoch(e) = l
            .codec()
            .open_commit(CommitSeq(slot), &local)
            .expect("opens")
        else {
            panic!("{mode:?}: an EPOCH");
        };
        assert_eq!(e.common.epoch, epoch);
        assert_eq!(e.authority, None, "{mode:?}: the CONFIG names it");
        // The floor and max_epoch rose together, after the install.
        let fl = r.store.rollback_floor().expect("floor").expect("a floor");
        assert_eq!(fl.max_commit_seq, CommitSeq(slot), "{mode:?}");
        assert_eq!(
            r.store.local_pins().expect("pins").expect("some").max_epoch,
            epoch.0,
            "{mode:?}"
        );
        // The wrappers: armed, the authority among them, reading Claiming.
        assert!(l.w.pins.is_armed() && l.w.pressure.is_armed(), "{mode:?}");
        assert!(
            l.w.observer.is_armed() && l.w.authority.is_armed(),
            "{mode:?}"
        );
        assert_eq!(l.w.authority.fence(), FenceState::Claiming, "{mode:?}");
        assert_eq!(l.w.authority.epoch(), epoch, "{mode:?}");
        // Pins, pressure, observer, then the authority last.
        let order = [
            l.w.pins.armed_at(),
            l.w.pressure.armed_at(),
            l.w.observer.armed_at(),
            l.w.authority.armed_at(),
        ];
        assert!(order.iter().all(Option::is_some), "{mode:?}: {order:?}");
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{mode:?}: {order:?}");
        // Held: no hold, no cut; writes park (the fence says so).
        assert!(is_busy(&l.eng(&r.engine)), "{mode:?}");
        assert_eq!(
            r.engine.commit_now(true).expect("held"),
            CommitOutcome::Held,
            "{mode:?}"
        );
        // No `begin`, no `confirm`: the publisher exists and is idle.
        assert_eq!(add.publisher_state(), Some(PublishState::Idle), "{mode:?}");
        let st = add.status();
        assert!(st.held && st.outage_exposure, "{mode:?}: {st:?}");
        // The baseline was read under the hold (never outside it).
        assert!(l.figure_reads.load(Ordering::SeqCst) >= 2, "{mode:?}");
        assert_eq!(l.unheld_reads.load(Ordering::SeqCst), 0, "{mode:?}");
        // The points of the flip ran once each, M5's among them.
        for p in [
            "backendadd.after_intent_epoch",
            "epoch.before_put",
            "epoch.after_put",
            "epoch.after_local_write",
            "epoch.after_floor",
            "backendadd.after_epoch",
        ] {
            assert_eq!(l.points.count(p), 1, "{mode:?} {p}");
        }
        // The next step is the CONFIG's (it stays `Claiming` through it).
        assert_eq!(
            add.step_with(&l.eng(&r.engine)).expect("the CONFIG"),
            Progress::ConfigInstalled { slot: slot + 1 },
            "{mode:?}"
        );
        assert_eq!(l.w.authority.fence(), FenceState::Claiming, "{mode:?}");
    }
}

/// S-1: a lease that cannot carry the flip abandons the barrier: nothing is
/// armed, no intent past `Copying`, the hold is dropped.
#[test]
fn add_flip_refuses_a_lease_without_the_validity_it_needs() {
    let (l, r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    let mut cfg = l.add_config();
    // More than any lease can have left after its own renewal.
    cfg.min_validity = Some(Duration::from_secs(1 << 30));
    let mut add = open_run(&l, cfg, deps);
    to_commits(&mut add, &l, &r);
    let p = add.step_with(&l.eng(&r.engine)).expect("declines");
    assert_eq!(
        p,
        Progress::BarrierAborted {
            cause: BarrierAbort::Validity
        }
    );
    assert!(matches!(phase(&intents), Phase::Copying { .. }));
    assert!(!add.status().held);
    assert!(!l.w.authority.is_armed() && !l.w.pins.is_armed());
    assert!(add.publisher_state().is_none());
    drop(r.engine.hold().expect("the hold is free"));
}

/// S-1: the default is half of the lease's validity, and a healthy lease has
/// more (the first test flips with it); a latched lease is never armed.
#[test]
fn add_flip_never_arms_a_latched_lease() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    to_commits(&mut add, &l, &r);
    let a = add.authority().expect("lease").clone();
    l.pumped(|| a.stop_renewer());
    let thief = l.rig.host("b");
    let theirs = l
        .rig
        .acquirer(&thief)
        .acquire(
            floor(0, 0),
            AcquireMode::Steal,
            thief.own.clone(),
            &thief.audit,
        )
        .expect("steal");
    let p = add.step_with(&l.eng(&r.engine)).expect("declines");
    assert_eq!(
        p,
        Progress::BarrierAborted {
            cause: BarrierAbort::Fenced
        }
    );
    assert_eq!(a.fence(), FenceState::Fenced);
    assert!(!l.w.authority.is_armed(), "a latched lease is never armed");
    assert!(matches!(phase(&intents), Phase::Copying { .. }));
    assert!(bucket_commit(&host.backend, 4).is_none(), "no EPOCH sent");
    drop(r.engine.hold().expect("free"));
    l.pumped(|| theirs.stop_renewer());
}

/// The first seal of the EPOCH survives a stuck PUT: the PUT that landed late
/// is the one that is installed (a re-seal would meet it as an equal-epoch
/// rival and fence itself), and the hold, the fence and the local chain say
/// "claiming" meanwhile.
#[test]
fn add_flip_ambiguous_epoch_put_keeps_hold_and_bytes() {
    for mode in all_modes() {
        let (l, mut r) = Local::with_data(mode);
        let host = l.rig.host("a");
        let (mut add, intents) = session(&l, &r, &host);
        to_commits(&mut add, &l, &r);
        let Phase::Barrier(mark) = phase(&intents) else {
            panic!("{mode:?}: Barrier");
        };
        let slot = mark.epoch_slot;
        // The PUT's caller gives up; the request is still in flight.
        host.handle.script(
            Select::Kind(OpKind::Put),
            &paths::commit(CommitSeq(slot)),
            Calls::Every,
            Fault::LandsLater,
        );
        let p = add.step_with(&l.eng(&r.engine)).expect("stuck, not failed");
        assert_eq!(
            p,
            Progress::Stuck {
                reason: StuckReason::Ambiguous
            },
            "{mode:?}"
        );
        assert_eq!(add.status().stop_reason, Some(StuckReason::Ambiguous));
        // Held, claiming, nothing local at the slot, the intent unchanged.
        assert!(is_busy(&l.eng(&r.engine)), "{mode:?}");
        assert_eq!(
            r.engine.commit_now(true).expect("held"),
            CommitOutcome::Held
        );
        assert_eq!(l.w.authority.fence(), FenceState::Claiming, "{mode:?}");
        assert!(
            CommitStore::get(&r.store, CommitSeq(slot)).is_err(),
            "{mode:?}"
        );
        assert!(
            matches!(phase(&intents), Phase::EpochPut { .. }),
            "{mode:?}"
        );
        // A write parks: neither completed nor failed (never `ENOSPC`).
        let t = r.submit(
            1,
            IoOp::Write,
            true,
            u64::from(CS),
            CS,
            &common::pattern(2, CS as usize),
        );
        for _ in 0..50 {
            r.pump();
            std::thread::yield_now();
        }
        assert!(!r.is_done(t), "{mode:?}: a write under Claiming parks");
        // The late request lands; the store heals; the retry installs the very
        // bytes that landed.
        assert!(
            host.handle.release_all() >= 1,
            "{mode:?}: a request was parked"
        );
        host.handle.clear();
        // The released request lands on the bucket's runtime: wait for it by
        // yielding, bounded.
        let mut landed = None;
        for _ in 0..1_000_000 {
            landed = bucket_commit(&host.backend, slot);
            if landed.is_some() {
                break;
            }
            std::thread::yield_now();
        }
        let landed = landed.expect("the PUT landed");
        let p = add.step_with(&l.eng(&r.engine)).expect("the retry");
        assert_eq!(p, Progress::EpochClaimed { seq: slot }, "{mode:?}");
        assert_eq!(
            CommitStore::get(&r.store, CommitSeq(slot)).expect("installed"),
            landed,
            "{mode:?}: the first seal, never a second"
        );
        assert_eq!(add.status().stop_reason, None, "{mode:?}");
    }
}

/// M-3: from the `EpochPut` intent on a drop leaks the hold: no cut follows,
/// whatever the state of the PUT, and the fence still reads `Claiming`.
#[test]
fn add_session_dropped_after_epoch_put_cuts_nothing() {
    let (l, r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    to_commits(&mut add, &l, &r);
    let Phase::Barrier(mark) = phase(&intents) else {
        panic!("Barrier");
    };
    // A real EpochClaim over a store that never answers: stuck, then dropped.
    host.handle.script(
        Select::Kind(OpKind::Put),
        &paths::commit(CommitSeq(mark.epoch_slot)),
        Calls::Every,
        Fault::Status(503),
    );
    let p = add.step_with(&l.eng(&r.engine)).expect("stuck");
    assert!(
        matches!(
            p,
            Progress::Stuck {
                reason: StuckReason::Ambiguous
            }
        ),
        "{p:?}"
    );
    drop(add);
    assert!(
        is_busy(&l.eng(&r.engine)),
        "the hold is leaked, not released"
    );
    assert_eq!(
        r.engine.commit_now(true).expect("held"),
        CommitOutcome::Held,
        "no FULL may take the slot a late EPOCH may fill"
    );
    assert_eq!(l.w.authority.fence(), FenceState::Claiming);
    assert!(CommitStore::get(&r.store, mark.epoch_slot.into_seq()).is_err());
    assert!(matches!(
        intents.load().expect("load").expect("intent").phase(),
        Phase::EpochPut { .. }
    ));
}

trait IntoSeq {
    fn into_seq(self) -> CommitSeq;
}

impl IntoSeq for u64 {
    fn into_seq(self) -> CommitSeq {
        CommitSeq(self)
    }
}

/// A crash at `epoch.after_put` leaves the EPOCH on the bucket and nothing at
/// that slot locally; the volume stays held (leaked) and an open reads it as
/// class A with the bucket's EPOCH to adopt.
#[test]
fn add_crash_after_epoch_put_no_local_commit_at_that_slot() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    to_commits(&mut add, &l, &r);
    let Phase::Barrier(mark) = phase(&intents) else {
        panic!("Barrier");
    };
    l.points.kill_at("epoch.after_put", 1);
    let err = add.step_with(&l.eng(&r.engine)).expect_err("killed");
    assert!(matches!(err, AddError::Point(_)), "{err:?}");
    drop(add);
    assert!(bucket_commit(&host.backend, mark.epoch_slot).is_some());
    assert!(CommitStore::get(&r.store, CommitSeq(mark.epoch_slot)).is_err());
    assert_eq!(
        CommitStore::tip(&r.store).expect("tip"),
        Some(CommitSeq(mark.tip_n))
    );
    assert!(is_busy(&l.eng(&r.engine)), "the volume is held");
}

/// S-1: after its own renewal the lease must keep half of its validity by
/// default. The bucket refuses the renewal, so what is left is what the clock
/// has not taken: 3,990 s of 9,990 aborts (below half), 5,990 s flips.
#[test]
fn add_flip_requires_half_of_the_lease_validity_by_default() {
    for (advance, flips) in [(6_000u64, false), (4_000, true)] {
        let (l, r) = Local::with_data(CryptoMode::Integrity);
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents.clone(), &host, open_space());
        let mut cfg = l.add_config();
        // The clock moves by hours here; the hold budget is not the subject.
        cfg.hold_budget = Duration::from_secs(1 << 30);
        let mut add = open_run(&l, cfg, deps);
        to_commits(&mut add, &l, &r);
        // The validity is the lease's, read from its config, not a constant of
        // the add.
        let validity = l.lease_config().validity();
        assert_eq!(validity, Duration::from_secs(9_990));
        let a = add.authority().expect("lease").clone();
        l.pumped(|| a.stop_renewer());
        host.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Timeout,
        );
        l.rig.clock.advance(Duration::from_secs(advance));
        assert_eq!(a.fence(), FenceState::Claiming, "inside the validity");
        let p = add.step_with(&l.eng(&r.engine)).expect("the flip step");
        if flips {
            assert!(matches!(p, Progress::EpochClaimed { .. }), "{p:?}");
            assert!(matches!(phase(&intents), Phase::EpochPut { .. }));
        } else {
            assert_eq!(
                p,
                Progress::BarrierAborted {
                    cause: BarrierAbort::Validity
                },
                "{advance} s passed"
            );
            assert!(matches!(phase(&intents), Phase::Copying { .. }));
            assert!(!l.w.authority.is_armed());
        }
        host.handle.clear();
    }
}

/// The own EPOCH installs only against a capped pressure source: with the
/// wrapper unarmed the claim fails `Local` and keeps its first bytes, and the
/// retry after the arm succeeds. (The session arms the pressure before it
/// claims, and the preflight refuses `unsynced_max = 0`; this pins the order
/// they protect.)
#[test]
fn epoch_install_refused_without_a_capped_pressure_source() {
    use lunix_sync::chain::{ClaimError, EpochClaim, NoPoints as NoClaimPoints};
    use lunix_sync::publish::{MemSyncHint, NoPoints, PublishConfig, PublishDeps, Publisher};
    let l = Local::new(CryptoMode::Encrypted, 256, 2);
    let mut r = l.open();
    for k in 0..2 {
        write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
    }
    let store = r.store.clone();
    let n = CommitStore::tip(&store).expect("tip").expect("a commit");
    l.put_commits(&store, n);
    let host = l.rig.host("a");
    let auth = l
        .rig
        .acquirer_on(&host, l.lease_config(), l.rig.clock.clone())
        .acquire(
            lease_common::floor(0, 0),
            AcquireMode::Normal,
            host.own.clone(),
            &host.audit,
        )
        .expect("acquire");
    let local = Arc::new(stack::MemLocalObjects::new(store.clone()));
    local.bind_index(r.index.clone());
    let codec = l.codec();
    let publisher = Publisher::open(
        PublishDeps {
            backend: host.backend.clone(),
            auth: auth.clone(),
            clock: l.rig.clock.clone(),
            commits: Arc::new(store.clone()),
            codec: Arc::clone(&codec),
            dir: Arc::new(store.clone()),
            gc: Arc::new(store.clone()),
            local,
            admitted: l.w.admitted.clone(),
            hint: Arc::new(MemSyncHint::new()),
            points: Arc::new(NoPoints),
        },
        PublishConfig {
            unsynced_max: 1 << 20,
            inflight_budget: 32 << 20,
            workers: 2,
        },
    )
    .expect("open the publisher");
    let hold = r.engine.hold().expect("hold");
    l.w.pins.arm(publisher.pins()).expect("pins");
    l.w.observer.arm(publisher.observer()).expect("observer");
    // The pressure is deliberately not armed.
    l.w.authority.arm(&auth).expect("authority");
    let tip = l.tip_link(&store, n);
    let mut claim = EpochClaim::new(
        &r.engine,
        &host.backend,
        codec.as_ref(),
        &NoClaimPoints,
        chain_common::volume_uuid(),
        auth.epoch(),
    );
    let err = claim.claim(&hold, &tip).expect_err("no capped pressure");
    assert!(matches!(err, ClaimError::Local { .. }), "{err:?}");
    assert!(is_busy(&r.engine), "the hold stays");
    assert!(CommitStore::get(&store, CommitSeq(n.0 + 1)).is_err());
    // The arm, then the same claim goes through.
    l.w.pressure.arm(publisher.pressure()).expect("pressure");
    let claimed = claim.claim(&hold, &tip).expect("claims");
    assert_eq!(claimed.seq(), CommitSeq(n.0 + 1));
    drop(hold);
    stack::with_clock_kick(&l.rig.clock, || publisher.shutdown());
    l.pumped(|| auth.stop_renewer());
}

/// Review 27 S-3: the store of the `EpochPut` intent fails after the record was
/// renamed into place (the directory `fsync` failed): the disk may say
/// `EpochPut` while the session says `Barrier`. When the rewrite to `Copying`
/// fails as well the hold is kept, and a drop leaks it like any session past
/// the point of no return: nothing cuts, and the next open reads an intent and
/// a chain that agree (before the fix the drop released the hold, the engine
/// cut, and the open stopped with `Inconsistent`).
#[test]
fn add_epoch_put_store_failure_with_a_failed_rewrite_keeps_the_hold() {
    let (mut l, mut r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let flaky = FlakyIntents::new(intents.clone());
    {
        let l: &Local = &l;
        let mut deps = l.add_deps(&r, intents.clone(), &host, open_space());
        deps.ports.intents = flaky.clone();
        let mut add = open_run(l, l.add_config(), deps);
        to_commits(&mut add, l, &r);
        flaky.script(&[StoreFate::FailAfter, StoreFate::FailBefore]);
        let err = add
            .step_with(&l.eng(&r.engine))
            .expect_err("both stores fail");
        assert!(matches!(err, AddError::Intent(_)), "{err:?}");
        assert!(
            add.status().held,
            "the hold stays: the disk may say EpochPut"
        );
        assert!(matches!(phase(&intents), Phase::EpochPut { .. }));
        drop(add);
        assert!(is_busy(&l.eng(&r.engine)), "a drop leaks the hold");
        assert_eq!(
            r.engine.commit_now(true).expect("held"),
            CommitOutcome::Held,
            "nothing cuts"
        );
        write_tail(&mut r, 5, 4_321);
    }
    let re = reopen(&mut l, r, &host, &intents);
    assert!(
        matches!(
            re.plan,
            OpenPlan::Held {
                class: HeldClass::A,
                ..
            }
        ),
        "{:?}",
        re.plan
    );
    let _ = re.r.stop();
}

/// Review 27 S-3: when the rewrite to `Copying` goes through after the failed
/// store, memory and disk agree again, the hold is released and the add goes
/// on to its end.
#[test]
fn add_epoch_put_store_failure_with_a_good_rewrite_goes_on() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let flaky = FlakyIntents::new(intents.clone());
    let mut deps = l.add_deps(&r, intents.clone(), &host, open_space());
    deps.ports.intents = flaky.clone();
    let mut add = open_run(&l, l.add_config(), deps);
    to_commits(&mut add, &l, &r);
    flaky.script(&[StoreFate::FailAfter]);
    let err = add
        .step_with(&l.eng(&r.engine))
        .expect_err("the store fails");
    assert!(matches!(err, AddError::Intent(_)), "{err:?}");
    assert!(!add.status().held, "released after the rewrite");
    assert!(matches!(phase(&intents), Phase::Copying { .. }));
    drop(r.engine.hold().expect("the hold is free"));
    until(&mut add, &l, &r, |p| matches!(p, Progress::Done { .. }));
    let f = add.finish().expect("done");
    stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
    l.pumped(|| f.authority.stop_renewer());
}
