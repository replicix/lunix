//! Plan 02 M8 item 4 (FZ6, G3, G5): with a backend the engine never raises the
//! rollback floor (the publisher does, at P5), so a restart after a long
//! partition is not a `Rollback`; without one the floor follows the local tip
//! as in phase 1. A volume whose newest CONFIG names a backend does not open
//! without a lease.

mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use common::*;
use lunix_engine::{CommitOutcome, OpenError, RollbackFloorStore};
use lunix_format::commit::Commit;
use lunix_format::local::RollbackFloor;
use lunix_format::CommitSeq;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, PlainCodec};

const CS: u32 = 16 << 10;

fn fresh(epoch: u64) -> (Vol, Arc<FakeAuthority>) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let a = Arc::new(FakeAuthority::new(epoch));
    v.authority = a.clone();
    (v, a)
}

fn cut(r: &mut Running, n: u64) -> CommitSeq {
    let d = pattern(n, CS as usize);
    assert!(r
        .write((n % 2) as usize, (n % 8) * u64::from(CS), &d, false)
        .is_ok());
    match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { commit_seq, .. } => commit_seq,
        other => panic!("not committed: {other:?}"),
    }
}

/// What the publisher's P5 records: the commit `seq` and the hash of its bytes.
fn floor_of(store: &MemStore, seq: CommitSeq) -> RollbackFloor {
    let bytes = CommitStore::get(store, seq).expect("commit bytes");
    RollbackFloor {
        max_commit_seq: seq,
        tip_hash: PlainCodec::new().object_hash(&bytes),
    }
}

fn floor_now(v: &Vol) -> Option<RollbackFloor> {
    v.floor.load().expect("floor")
}

#[test]
fn floor_at_commit_unchanged_without_backend() {
    let v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let mut last = 0;
    for n in 1..=5 {
        let seq = cut(&mut r, n);
        let f = floor_now(&v).expect("a floor after a cut");
        assert_eq!(f.max_commit_seq, seq, "cut {n}: the floor is the new tip");
        assert_eq!(f, floor_of(&r.store, seq), "cut {n}");
        assert!(
            v.floor.raises.load(Ordering::SeqCst) > last,
            "cut {n} raised"
        );
        last = v.floor.raises.load(Ordering::SeqCst);
    }
    drop(r.stop());
    assert!(v.violations().is_empty(), "{:?}", v.violations());
}

#[test]
fn floor_at_publication_with_backend() {
    let (v, _) = fresh(1);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert_eq!(
        floor_now(&v),
        None,
        "the open raises nothing with a backend"
    );
    let mut published = None;
    for n in 1..=4 {
        let seq = cut(&mut r, n);
        assert_eq!(
            floor_now(&v),
            published.map(|s| floor_of(&r.store, s)),
            "cut {n}: the floor is the last published commit, not the new tip"
        );
        if n == 2 {
            // P5: the publisher confirms the commit and raises the floor.
            v.floor.raise(&floor_of(&r.store, seq)).expect("P5 raise");
            published = Some(seq);
        }
        assert!(
            lock(&v.hooks.hits)
                .get("engine.c7.floor")
                .copied()
                .unwrap_or(0)
                >= n,
            "the protocol still passes the C7 floor point"
        );
    }
    assert_eq!(v.floor.raises.load(Ordering::SeqCst), 1, "only P5 raised");
    drop(r.stop());
    assert!(v.violations().is_empty(), "{:?}", v.violations());
}

#[test]
fn restart_after_publication_lag_is_not_rollback() {
    let (mut v, authority) = fresh(1);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let published = cut(&mut r, 1);
    v.floor
        .raise(&floor_of(&r.store, published))
        .expect("P5 raise");
    // A partition: five more local cuts, none published.
    let mut tip = published;
    for n in 2..=6 {
        tip = cut(&mut r, n);
    }
    assert!(tip.0 > published.0 + 4);
    v.absorb(r.stop(), 3);
    authority.set_epoch(2);
    let r = v
        .open()
        .map_err(|e| e.0)
        .expect("a lagging floor is not a rollback");
    assert_eq!(r.engine.recovery_report().tip, tip);
    assert_eq!(
        floor_now(&v).expect("floor").max_commit_seq,
        published,
        "the open left the floor at the published tip"
    );
    v.absorb(r.stop(), 4);
    // The check itself is intact: a floor above the tip still refuses.
    let tip = CommitStore::tip(&MemStore::from_image(&v.store))
        .expect("tip")
        .expect("a commit");
    let bytes = CommitStore::get(&MemStore::from_image(&v.store), tip).expect("tip");
    *lock(&v.floor.floor) = Some(RollbackFloor {
        max_commit_seq: CommitSeq(tip.0 + 1),
        tip_hash: PlainCodec::new().object_hash(&bytes),
    });
    authority.set_epoch(3);
    match v.open() {
        Err((OpenError::Rollback { .. }, _)) => {}
        Err((e, _)) => panic!("wrong refusal {e}"),
        Ok(_) => panic!("a floor above the tip opened"),
    }
}

/// Appends a FULL above the chain tip, a copy of the tip FULL with
/// `chain_floor`, as a long run would have written it: nothing of the map
/// changes, so a CONFIG below it is a commit below the retained window.
fn put_full_with_floor(v: &mut Vol, floor: CommitSeq) -> CommitSeq {
    let codec = PlainCodec::new();
    let store = MemStore::from_image(&v.store);
    let tip = CommitStore::tip(&store).expect("tip").expect("a commit");
    let bytes = CommitStore::get(&store, tip).expect("tip bytes");
    let seq = tip.next().expect("next");
    let mut below = tip;
    let mut full = loop {
        let b = CommitStore::get(&store, below).expect("commit bytes");
        match codec.open_commit(below, &b).expect("open") {
            Commit::Full(f) => break f,
            _ => below = CommitSeq(below.0 - 1),
        }
    };
    full.common.commit_seq = seq;
    full.common.parent_hash = codec.object_hash(&bytes);
    full.chain_floor = floor;
    let sealed = codec.seal_commit(&Commit::Full(full)).expect("seal");
    CommitStore::put(&store, seq, &sealed.bytes).expect("put");
    v.store = store.close();
    seq
}

#[test]
fn a_backend_config_without_a_lease_is_refused() {
    // The CONFIG sits above the only FULL, in the retained window.
    let (mut v, authority) = fresh(0);
    let config = v.put_control_with(true, 0, true);
    match v.open() {
        Err((OpenError::BackendWithoutAuthority { config: c }, _)) => assert_eq!(c, config),
        Err((e, _)) => panic!("wrong refusal {e}"),
        Ok(_) => panic!("a backend volume opened as a local one"),
    }
    // With a lease it opens.
    authority.set_epoch(1);
    let r = v.open().map_err(|e| e.0).expect("open with a lease");
    drop(r.stop());

    // A detached CONFIG is a local volume.
    let (mut v, _) = fresh(0);
    v.put_control_with(true, 0, false);
    let r = v.open().map_err(|e| e.0).expect("detached opens");
    drop(r.stop());

    // The newest CONFIG decides: a detach after the backend is local again.
    let (mut v, _) = fresh(0);
    v.put_control_with(true, 0, true);
    v.put_control_with(true, 0, false);
    let r = v.open().map_err(|e| e.0).expect("detached last opens");
    drop(r.stop());
}

#[test]
fn a_backend_config_below_the_retained_window_is_found() {
    for backend in [true, false] {
        let (mut v, _) = fresh(0);
        let config = v.put_control_with(true, 0, backend);
        // FULLs above it whose window starts past the CONFIG.
        let a = put_full_with_floor(&mut v, CommitSeq(config.0 + 1));
        put_full_with_floor(&mut v, a);
        let res = v.open();
        if backend {
            match res {
                Err((OpenError::BackendWithoutAuthority { config: c }, _)) => {
                    assert_eq!(c, config);
                }
                Err((e, _)) => panic!("wrong refusal {e}"),
                Ok(_) => panic!("a CONFIG below the window was not found"),
            }
        } else {
            let r = res.map_err(|e| e.0).expect("a detached CONFIG opens");
            assert_eq!(r.engine.recovery_report().chain_floor, a);
            drop(r.stop());
        }
    }
}
