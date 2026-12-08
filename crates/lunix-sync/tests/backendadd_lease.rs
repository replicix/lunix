//! M9 step 3: the lease. The floor is the local chain plus a non-authoritative
//! probe of the bucket (never R4), the mode follows `state/lease-own`, the
//! renewer runs, `backendadd.after_lease` restarts with `Reclaim`, and a fence
//! before the flip re-acquires a bounded number of times (N-7).

mod backendadd_common;
mod chain_common;
mod lease_common;
#[path = "backendadd_common/world.rs"]
mod world;

use std::sync::atomic::Ordering;
use std::time::Duration;

use backendadd_common::*;
use lease_common::floor;
use lunix_format::local::{LocalPins, RollbackFloor};
use lunix_format::{CommitSeq, CryptoMode, FamilyId};
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_sync::backendadd::{AddError, LeaseHolder};
use lunix_sync::lease::{AcquireError, AcquireMode, LeaseOwn};
use world::W;

#[test]
fn the_lease_is_epoch_one_on_an_empty_bucket_and_the_renewer_runs() {
    for mode in all_modes() {
        let w = W::new(mode);
        let h = w.acquire().expect("acquire");
        let a = h.authority();
        assert_eq!(a.epoch().0, 1, "{mode:?}");
        assert_eq!(a.fence(), FenceState::Claiming);
        assert!(a.start_renewer().is_err(), "a renewer already runs");
        let (lease, _) = w.lr.read_lease().expect("the lease object");
        assert_eq!(lease.epoch.0, 1);
        assert_eq!(lease.host, "a");
        assert!(!w.host.own.load().expect("own").entries().is_empty());
        w.stop(&h);
    }
}

#[test]
fn the_floor_is_the_local_tip_the_pins_and_the_bucket_probe() {
    let mode = CryptoMode::Encrypted;
    // Local chain 0..=3 at epoch 0; the bucket holds 4 (EPOCH, epoch 5) and
    // 5 (CONFIG, epoch 7), left by a dead tenure.
    let local = Rig::with_chain_local(mode, 3, |b| {
        b.fulls(3, 0);
        b.epoch(5);
        b.config(7);
    });
    let w = W::of(local, mode);
    assert_eq!(w.local.items.len(), 6);
    for seq in [4usize, 5] {
        w.lr.env.put(seq as u64, &w.local.items[seq].bytes);
    }
    let h = w.acquire().expect("acquire");
    assert_eq!(
        h.authority().epoch().0,
        8,
        "above the bucket's newest epoch 7"
    );
    w.stop(&h);

    // pins.max_epoch alone.
    let w = W::new(mode);
    w.local
        .dir
        .store_local_pins(&LocalPins {
            volume_uuid: w.local.dir.uuid(),
            family_id: FamilyId([FAMILY_SEED; 16]),
            max_keyring_seq: 0,
            max_epoch: 7,
            pin: None,
        })
        .expect("pins");
    let h = w.acquire().expect("acquire");
    assert_eq!(h.authority().epoch().0, 8, "above pins.max_epoch");
    w.stop(&h);
}

/// The probe is not R4: a local rollback floor above the bucket's (empty) tip
/// is the normal state of an incomplete sync and must not stop the acquire.
#[test]
fn the_acquire_never_runs_r4_against_the_bucket() {
    let w = W::new(CryptoMode::Integrity);
    let tip = w.local.dir.inner.tip().expect("tip").expect("a tip");
    let bytes = w.local.dir.inner.get(tip).expect("commit");
    w.local
        .dir
        .raise_rollback_floor(&RollbackFloor {
            max_commit_seq: tip,
            tip_hash: *blake3::hash(&bytes).as_bytes(),
        })
        .expect("floor");
    assert!(w.lr.env.stored(0).is_none(), "the bucket holds no commit");
    let h = w
        .acquire()
        .expect("a floor above the bucket's tip is not Rollback");
    w.stop(&h);
}

#[test]
fn a_live_lease_of_another_host_is_held_not_stolen() {
    let w = W::new(CryptoMode::Encrypted);
    let other = w.lr.host("b");
    let theirs =
        w.lr.acquire(&other, floor(0, 0), AcquireMode::Normal)
            .expect("theirs");
    let err = w.acquire().expect_err("held");
    assert!(
        matches!(err, AddError::Lease(AcquireError::LeaseHeld { .. })),
        "{err:?}"
    );
    theirs.stop_renewer();
}

#[test]
fn the_mode_is_reclaim_only_when_lease_own_has_an_entry() {
    let w = W::new(CryptoMode::Encrypted);
    let first = w.acquire().expect("first");
    w.stop(&first);
    // A restart: our own live lease and the proof in lease-own.
    let again = w.acquire().expect("reclaimed");
    assert_eq!(
        again.authority().epoch().0,
        2,
        "every acquire raises the epoch"
    );
    w.stop(&again);
    // The same restart with the mode forced to Normal is held.
    let mut cfg = w.local.config();
    cfg.acquire_mode = Some(AcquireMode::Normal);
    let err = LeaseHolder::acquire(&cfg, &w.local.ports(), &w.deps()).expect_err("held");
    assert!(
        matches!(err, AddError::Lease(AcquireError::LeaseHeld { .. })),
        "{err:?}"
    );
}

#[test]
fn a_crash_after_the_lease_restarts_with_reclaim_and_a_higher_epoch() {
    for mode in all_modes() {
        let w = W::new(mode);
        w.local.points.kill_at("backendadd.after_lease", 1);
        let h = w.acquire().expect("acquire");
        let err = h.checkpoint(&*w.local.points).expect_err("killed");
        assert!(matches!(err, AddError::Point(_)), "{err:?}");
        assert!(w.local.points.killed.load(Ordering::SeqCst));
        // The process is dead: its renewer is gone, its lease object stays.
        w.stop(&h);
        drop(h);
        w.local.points.disarm();
        let again = w.acquire().expect("restart");
        assert_eq!(again.authority().epoch().0, 2, "{mode:?}");
        again.checkpoint(&*w.local.points).expect("no kill");
        assert_eq!(w.local.points.count("backendadd.after_lease"), 2);
        w.stop(&again);
    }
}

/// N-7: a fence by grace before the flip re-acquires, `reacquire_max` times.
#[test]
fn a_fence_before_the_flip_reacquires_up_to_the_bound_then_stops_typed() {
    let w = W::new(CryptoMode::Encrypted);
    let cfg = w.local.config();
    assert_eq!(cfg.reacquire_max, 3);
    let ports = w.local.ports();
    let deps = w.deps();
    let mut h = LeaseHolder::acquire(&cfg, &ports, &deps).expect("acquire");
    assert!(
        !h.reacquire_if_fenced(&cfg, &ports, &deps)
            .expect("not fenced"),
        "a live authority is left alone"
    );
    for n in 1..=3u32 {
        // The bucket is out of reach: no renewal, and the validity plus the grace pass.
        w.stop(&h);
        w.lr.clock.advance(Duration::from_secs(111));
        assert_eq!(h.authority().fence(), FenceState::Fenced, "round {n}");
        assert!(h
            .reacquire_if_fenced(&cfg, &ports, &deps)
            .expect("reacquired"));
        assert_eq!(h.reacquires(), n);
        assert_eq!(
            h.authority().epoch().0,
            u64::from(n) + 1,
            "a higher epoch each time"
        );
        assert_ne!(h.authority().fence(), FenceState::Fenced);
    }
    w.stop(&h);
    w.lr.clock.advance(Duration::from_secs(111));
    let err = h
        .reacquire_if_fenced(&cfg, &ports, &deps)
        .expect_err("exhausted");
    assert!(
        matches!(err, AddError::ReacquireExhausted { times: 3 }),
        "{err:?}"
    );

    // With a bound of 0 the first fence stops the add.
    let w = W::new(CryptoMode::Plain);
    let mut cfg = w.local.config();
    cfg.reacquire_max = 0;
    let (ports, deps) = (w.local.ports(), w.deps());
    let mut h = LeaseHolder::acquire(&cfg, &ports, &deps).expect("acquire");
    w.stop(&h);
    w.lr.clock.advance(Duration::from_secs(111));
    let err = h
        .reacquire_if_fenced(&cfg, &ports, &deps)
        .expect_err("no re-acquire allowed");
    assert!(
        matches!(err, AddError::ReacquireExhausted { times: 0 }),
        "{err:?}"
    );
}

/// A lease that another host took is not ours to re-acquire: typed, the old
/// authority stays.
#[test]
fn a_fence_by_a_steal_is_a_typed_stop_not_a_reacquire() {
    let w = W::new(CryptoMode::Integrity);
    let (cfg, ports, deps) = (w.local.config(), w.local.ports(), w.deps());
    let mut h = LeaseHolder::acquire(&cfg, &ports, &deps).expect("acquire");
    w.stop(&h);
    let thief = w.lr.host("b");
    let stolen =
        w.lr.acquire(&thief, floor(0, 0), AcquireMode::Steal)
            .expect("steal");
    let _ = h.authority().renew_once();
    assert_eq!(h.authority().fence(), FenceState::Fenced);
    let err = h
        .reacquire_if_fenced(&cfg, &ports, &deps)
        .expect_err("held by the thief");
    assert!(
        matches!(err, AddError::Lease(AcquireError::LeaseHeld { .. })),
        "{err:?}"
    );
    assert_eq!(h.reacquires(), 0, "nothing was re-acquired");
    stolen.stop_renewer();
    let _ = CommitSeq(0);
}
