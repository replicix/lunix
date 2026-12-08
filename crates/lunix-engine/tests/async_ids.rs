//! Plan 02 M8 item 1 (G27): the epoch is written into every id, and the ids of
//! a later attach are all above every id of every earlier attach, whatever
//! step the earlier one was killed at.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use common::*;
use lunix_engine::{CommitOutcome, CRASH_POINTS};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{PackRead, SegmentStore};
use lunix_testkit::{FakeAuthority, JournalMode, MemIndex, MemStore};

const CS: [u32; 2] = [16 << 10, 64 << 10];

/// Every object id durable in the image: segments, map packs, index runs.
fn durable_ids(v: &Vol) -> BTreeSet<u64> {
    let store = MemStore::from_image(&v.store);
    let index = MemIndex::from_image(store.mem_ids(), &v.index);
    let mut ids = BTreeSet::new();
    ids.extend(
        SegmentStore::list(&store)
            .expect("list segments")
            .iter()
            .map(|s| s.seg.raw()),
    );
    ids.extend(
        store
            .list_packs()
            .expect("list packs")
            .iter()
            .map(|p| p.pack.raw()),
    );
    ids.extend(
        index
            .all_runs()
            .expect("list index runs")
            .iter()
            .map(|r| r.id.raw()),
    );
    ids
}

/// `rounds` of: write a few chunks, then force a cut. A cut stopped by a
/// crash point returns an error, which ends the workload.
fn workload(r: &mut Running, cs: u32, rounds: u64, seed: u64) {
    let csz = u64::from(cs);
    for round in 0..rounds {
        for c in 0..4u64 {
            let data = pattern(seed + round * 8 + c, cs as usize);
            if !r.write((c % 2) as usize, c * csz, &data, false).is_ok() {
                return;
            }
        }
        match r.engine.commit_now(true) {
            Ok(CommitOutcome::Committed { .. }) => {}
            Ok(_) | Err(_) => return,
        }
    }
}

fn hits(v: &Vol, point: &str) -> u64 {
    lock(&v.hooks.hits).get(point).copied().unwrap_or(0)
}

fn fresh(cs: u32, epoch: u64) -> (Vol, Arc<FakeAuthority>) {
    let mut v = Vol::create(cs, 16, 2, JournalMode::Mixed(7));
    let a = Arc::new(FakeAuthority::new(epoch));
    v.authority = a.clone();
    (v, a)
}

/// How often the workload's second part passes `point` (a dry run).
fn hit_count(cs: u32, point: &str) -> u64 {
    let (mut v, _) = fresh(cs, 1);
    let mut r = v.open().map_err(|e| e.0).expect("dry open");
    workload(&mut r, cs, 1, 100);
    let before = hits(&v, point);
    workload(&mut r, cs, 3, 200);
    let n = hits(&v, point) - before;
    v.absorb(r.stop(), 1);
    n
}

fn run_case(cs: u32, point: &'static str, nth: u64) {
    let in_recovery = point.starts_with("engine.recover");
    let (mut v, authority) = fresh(cs, 1);
    let mut r = v.open().map_err(|e| e.0).expect("open at epoch 1");
    workload(&mut r, cs, 1, 100);
    if !in_recovery {
        v.hooks.arm(point, nth);
    }
    workload(&mut r, cs, 3, 200);
    if !in_recovery {
        assert_eq!(
            v.hooks.crashed(),
            Some(point),
            "the workload did not stop at {point} (hit {nth})"
        );
        v.hooks.disarm();
    }
    v.absorb(r.stop(), 7);

    // The next attach holds the lease at epoch 2.
    authority.set_epoch(2);
    if in_recovery {
        v.hooks.arm(point, 1);
        let (_, pieces) = match v.open() {
            Ok(_) => panic!("open did not stop at {point}"),
            Err(e) => e,
        };
        assert_eq!(v.hooks.crashed(), Some(point));
        v.hooks.disarm();
        v.absorb(pieces, 9);
    }
    let old = durable_ids(&v);
    assert!(!old.is_empty(), "{point}: the first attach left no object");
    assert!(
        old.iter().all(|id| id >> 40 == 1),
        "{point}: an id of the first attach does not carry epoch 1: {old:x?}"
    );

    let mut r = v.open().map_err(|e| e.0).expect("open at epoch 2");
    workload(&mut r, cs, 2, 300);
    v.absorb(r.stop(), 11);
    let all = durable_ids(&v);
    let new: BTreeSet<u64> = all.difference(&old).copied().collect();
    assert!(!new.is_empty(), "{point}: the second attach made no object");
    assert!(
        new.iter().all(|id| id >> 40 == 2),
        "{point}: an id of the second attach does not carry epoch 2: {new:x?}"
    );
    let top_old = old.iter().next_back().copied().expect("old ids exist");
    let low_new = new.iter().next().copied().expect("new ids exist");
    assert!(
        low_new > top_old,
        "{point}: new id {low_new:x} is not above old id {top_old:x}"
    );
    assert!(v.violations().is_empty(), "{:?}", v.violations());
}

#[test]
fn ids_carry_epoch_after_every_crash_point() {
    let mut cases = 0;
    for cs in CS {
        for &point in CRASH_POINTS {
            let n = if point.starts_with("engine.recover") {
                1
            } else {
                let n = hit_count(cs, point);
                assert!(n > 0, "the workload never passes {point}");
                n
            };
            let mut picks = vec![1, n.div_ceil(2), n];
            picks.dedup();
            for nth in picks {
                run_case(cs, point, nth);
                cases += 1;
            }
        }
    }
    assert!(cases >= 2 * CRASH_POINTS.len(), "only {cases} cases ran");
}

#[test]
fn a_local_volume_keeps_epoch_zero_ids() {
    for cs in CS {
        let mut v = Vol::create(cs, 16, 2, JournalMode::Mixed(7));
        let mut r = v.open().map_err(|e| e.0).expect("open");
        workload(&mut r, cs, 2, 400);
        v.absorb(r.stop(), 3);
        let ids = durable_ids(&v);
        assert!(!ids.is_empty());
        assert!(ids.iter().all(|id| id >> 40 == 0), "{ids:x?}");
    }
}

#[test]
fn an_exhausted_epoch_is_refused_at_open() {
    for epoch in [(1u64 << 24) - 1, 1 << 24, u64::MAX] {
        let (v, _) = fresh(16 << 10, epoch);
        match v.open() {
            Err((lunix_engine::OpenError::EpochExhausted { .. }, _)) => {}
            Err((e, _)) => panic!("epoch {epoch}: wrong refusal {e}"),
            Ok(_) => panic!("epoch {epoch} opened"),
        }
    }
    let (v, _) = fresh(16 << 10, (1 << 24) - 2);
    assert!(v.open().is_ok(), "the highest epoch below the limit opens");
}

#[test]
fn a_cut_under_a_lower_epoch_than_the_chain_writes_nothing() {
    let cs = 16 << 10;
    let (mut v, authority) = fresh(cs, 5);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    workload(&mut r, cs, 1, 500);
    let tip = lunix_iface::store::CommitStore::tip(&r.store)
        .expect("tip")
        .expect("a commit exists");
    // A swapped authority: its epoch is below the one the chain carries.
    authority.set_epoch(4);
    let data = pattern(9, cs as usize);
    assert!(r.write(0, 0, &data, false).is_ok());
    let err = r.engine.commit_now(true).expect_err("the cut is refused");
    assert_eq!(err.kind(), lunix_iface::ErrorKind::Refused, "{err}");
    let after = lunix_iface::store::CommitStore::tip(&r.store)
        .expect("tip")
        .expect("a commit exists");
    assert_eq!(tip, after, "no commit was written");
    v.absorb(r.stop(), 1);
}

/// Review S-3, the belt: a FULL of epoch `e` has an EPOCH of `e` below it, and
/// only an EPOCH raises the chain's epoch. An authority that reports `Live` at
/// an epoch above the chain tip's (a wiring fault: a confirm without install)
/// gets a refusal, and no FULL is written for the publisher to send.
#[test]
fn a_cut_above_the_chains_epoch_is_refused() {
    let mut v = Vol::create(CS[0], 16, 2, JournalMode::Mixed(7));
    v.authority = Arc::new(FakeAuthority::new(1));
    v.no_auto_epoch = true;
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert!(r.write(0, 0, &pattern(1, CS[0] as usize), true).is_ok());
    let tip = r.engine.tip().0;
    let err = r
        .engine
        .commit_now(true)
        .expect_err("no EPOCH of the lease epoch is below this cut");
    assert!(matches!(err, lunix_iface::Error::Refused { .. }), "{err:?}");
    assert_eq!(r.engine.tip().0, tip, "nothing was written");
}
