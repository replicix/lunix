//! Plan 02 M8 item 11, the open with a lease: the attach driver and the
//! `Behind` fixture live in `async_common`; these are the tests that run them.

mod async_common;
mod common;

use std::sync::Arc;
use std::time::Duration;

use async_common::*;
use common::*;
use lunix_engine::{CommitOutcome, OpenError};
use lunix_format::commit::{Commit, CommitKind, CommonHeader, EpochCommit};
use lunix_format::{CommitSeq, Epoch, TimeMs};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::ControlCommits;
use lunix_iface::ErrorKind;
use lunix_sync::publish::PublishError;
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, PlainCodec};

/// M-1 end to end: the real floor sits above the local tip, the held open
/// accepts it, the attach adopts the predecessor's commits, drops the hold,
/// and the first FULL continues the bucket's chain with the journal tail in it.
#[test]
fn attach_behind_adopts_then_drops_the_hold() {
    let b = behind(2);
    // Without the lease path the same open is a rollback.
    let mut plain = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    plain.store = b.v.store.clone();
    *lock(&plain.floor.floor) = Some(b.floor);
    let err = plain.open().map_err(|e| e.0).err().expect("an unheld open");
    assert!(matches!(err, OpenError::Rollback { .. }), "{err:?}");

    let Attached::Live(mut r) = attach(&b.v, &b.auth, Step4::Adopt(&b.missing)) else {
        panic!("the attach restarted");
    };
    // The chain on disk is the bucket's, byte for byte, up to the floor.
    for (s, bytes) in &b.missing {
        assert_eq!(&CommitStore::get(&r.store, *s).expect("stored"), bytes);
    }
    assert_eq!(store_tip(&r.store), b.floor.max_commit_seq);
    // The hold is gone and the engine is at the floor: a cut goes through
    // and continues the chain.
    let seq = cut(&r);
    assert_eq!(seq.0, b.floor.max_commit_seq.0 + 1);
    let (full, _) = commit_at(&r.store, seq);
    assert_eq!(
        full.common().parent_hash,
        hash_of(&b.missing.last().expect("adopted").1)
    );
    assert_eq!(full.common().epoch, Epoch(L));
    assert_eq!(
        &r.read(1, 5 * u64::from(CS), CS).1[..],
        &b.tail[..],
        "the journal tail written before the attach is in the device"
    );
}

/// The attach that forgets the adoption stays behind: the hold's drop
/// changes nothing and no cut starts (M-1), which is what makes the
/// sequence's `adopt` step load-bearing.
#[test]
fn attach_without_the_adoption_cuts_nothing() {
    let b = behind(1);
    let Attached::Live(r) = attach(&b.v, &b.auth, Step4::InSync) else {
        panic!("the attach restarted");
    };
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        r.engine.commit_now(true).expect("cut"),
        CommitOutcome::Held,
        "behind the floor: still no cut"
    );
    assert_eq!(store_tip(&r.store), b.local_tip);
}

/// A commit at the floor's height that is not the floor's is a fork: the
/// attach cannot go on, nothing is written, and the engine is abandoned.
#[test]
fn attach_behind_with_a_fork_writes_nothing() {
    let b = behind(1);
    let r = b.v.open().map_err(|e| e.0).expect("open held");
    let hold = r.engine.take_initial_hold().expect("hold");
    let slot = CommitSeq(b.local_tip.0 + 1);
    let (c, tb) = commit_at(&r.store, b.local_tip);
    let fork = PlainCodec::new()
        .seal_commit(&Commit::Epoch(EpochCommit {
            common: CommonHeader {
                kind: CommitKind::Epoch,
                commit_seq: slot,
                epoch: Epoch(P),
                parent_hash: hash_of(&tb),
                created_at: TimeMs(c.common().created_at.0 + 1),
            },
            claim_nonce: [0xee; 16],
            authority: None,
        }))
        .expect("seal")
        .bytes;
    assert_ne!(fork, b.missing[0].1);
    let err = r.engine.adopt(&hold, slot, &fork).expect_err("a fork");
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert_eq!(store_tip(&r.store), b.local_tip, "nothing was written");
    let store = r.store.clone();
    let Running { engine, queues, .. } = r;
    drop(queues);
    engine.abandon(hold).expect("abandon");
    assert_eq!(store_tip(&store), b.local_tip, "and nothing after it");
}

// ------------------------------------------------- the Raced case

/// M-2 end to end: a journal tail and a local FULL exist when the
/// publisher reports `Raced`; the attach abandons the engine with its hold
/// alive, the write survives in the journal, and the second attach at the
/// next epoch opens clean and cuts its first FULL on the old chain. The lease
/// is already `Live` at the open (M9's open with a pending intent), so the
/// hold is the only thing between the replayed tail and a cut: an eager
/// background coordinator would cut the moment it dropped.
#[test]
fn attach_raced_abandons_and_the_second_attach_is_clean() {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    v.put_control(false, P);
    // A local FULL above the control commit (unpublished) and a write in
    // the journal after it, then a restart.
    let d2;
    {
        let mut warm = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
        warm.store = v.store.clone();
        // The predecessor's tenure: a lease above the control commit's epoch.
        warm.authority = Arc::new(FakeAuthority::new(P + 1));
        let mut r = warm.open().map_err(|e| e.0).expect("open");
        put(&mut r, 1);
        cut(&r);
        d2 = put(&mut r, 2);
        v.absorb(r.stop(), 1);
    }
    let a = Arc::new(FakeAuthority::new(L));
    v.authority = a.clone();
    v.tweak = held_eager;
    let tip_before = store_tip(&MemStore::from_image(&v.store));
    let (_, tip_bytes) = commit_at(&MemStore::from_image(&v.store), tip_before);
    let Attached::Restart(p, e) = attach(
        &v,
        &a,
        Step4::Raced(PublishError::Raced { slot: 3, epoch: 3 }),
    ) else {
        panic!("a Raced attach must restart");
    };
    std::thread::sleep(Duration::from_millis(100));
    assert!(matches!(e, PublishError::Raced { slot: 3, epoch: 3 }));
    assert_eq!(
        store_tip(&p.store),
        tip_before,
        "the Raced attach cut nothing"
    );
    v.absorb(p, 7);
    // Attach restarts at step 1: a higher epoch, held again.
    a.set_epoch(L + 1);
    let Attached::Live(mut r2) = attach(&v, &a, Step4::InSync) else {
        panic!("the second attach");
    };
    assert_eq!(
        &r2.read(0, 2 * u64::from(CS), CS).1[..],
        &d2[..],
        "the journal tail is replayed: no write lost"
    );
    let seq = cut(&r2);
    assert_eq!(
        seq.0,
        tip_before.0 + 1,
        "the first FULL follows the old chain"
    );
    let (full, _) = commit_at(&r2.store, seq);
    assert_eq!(full.common().parent_hash, hash_of(&tip_bytes));
    assert_eq!(full.common().epoch, Epoch(L + 1));
}
