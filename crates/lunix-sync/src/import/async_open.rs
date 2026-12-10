//! Plan 02 M8 item 11, the open with a lease: section 11 of the design note
//! as one driver, `attach`, which is what M13's wiring does around
//! `Engine::open` (steps 3 to 5): open held, take the initial hold, adopt what
//! the reconcile found while the open is behind (M-1), drop the hold once the
//! claim is confirmed; or, when the publisher reports `Raced` (or reconcile
//! (d)/(e) applies), `Engine::abandon(hold)` and restart the attach at step 1
//! (M-2).
//!
//! The reconcile decision and the publisher's `Raced` are scripted here (the
//! real ones are M13's and M7's); the engine, the commit store, the journal
//! replay, the rollback floor (raised by the real `raise_pins`) and the lease
//! states are real.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use lunix_engine::{CommitOutcome, EngineConfig, OpenError};
use lunix_format::commit::{Commit, CommitKind, CommonHeader, EpochCommit};
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, Epoch, TimeMs};
use lunix_iface::chain::Link;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlCommits, FenceState};
use lunix_iface::ErrorKind;
use lunix_sync::chain::{raise_pins, PinRaise, Verified};
use lunix_sync::publish::PublishError;
use lunix_testkit::{FakeAuthority, JournalMode, MemStore, PlainCodec};

const CS: u32 = 16 << 10;
/// The epoch of the control commits the predecessor put on the bucket.
const P: u64 = 2;
/// The lease epoch of this attach.
const L: u64 = 4;

fn held_eager(c: &mut EngineConfig) {
    c.start_held = true;
    c.background = true;
    c.background_period = Duration::from_millis(1);
    c.commit_interval = Duration::ZERO;
}

fn store_tip(store: &MemStore) -> CommitSeq {
    CommitStore::tip(store).expect("tip").expect("a commit")
}

fn commit_at(store: &MemStore, seq: CommitSeq) -> (Commit, Vec<u8>) {
    let bytes = CommitStore::get(store, seq).expect("commit bytes");
    let c = PlainCodec::new()
        .open_commit(seq, &bytes)
        .expect("commit opens");
    (c, bytes)
}

fn hash_of(bytes: &[u8]) -> [u8; 32] {
    PlainCodec::new().object_hash(bytes)
}

fn put(r: &mut Running, n: u64) -> Vec<u8> {
    let d = pattern(n, CS as usize);
    assert!(r
        .write((n % 2) as usize, (n % 8) * u64::from(CS), &d, true)
        .is_ok());
    d
}

fn cut(r: &Running) -> CommitSeq {
    match r.engine.commit_now(true).expect("cut") {
        CommitOutcome::Committed { commit_seq, .. } => commit_seq,
        other => panic!("not committed: {other:?}"),
    }
}

/// What step 4 of the attach found, as the engine sees it.
enum Step4<'a> {
    /// Reconcile (a) or (b): the local chain is the bucket's.
    InSync,
    /// Reconcile (c): the predecessor's control commits above the local tip,
    /// as the bucket holds them, in slot order.
    Adopt(&'a [(CommitSeq, Vec<u8>)]),
    /// `Publisher::begin` or `drain` reported `Raced` (or (d)/(e) applies).
    Raced(PublishError),
}

/// How an attach ended.
enum Attached {
    /// The claim is confirmed, the hold is dropped, queues may admit.
    Live(Running),
    /// The engine was abandoned with its hold alive; the attach restarts at
    /// step 1 on the closed volume.
    Restart(Pieces, PublishError),
}

/// Steps 3 to 5 of section 11 on `v`. Writes park while the lease is
/// `Claiming`: the journal tail the engine holds is the previous run's,
/// replayed by the open.
fn attach(v: &Vol, auth: &FakeAuthority, step4: Step4<'_>) -> Attached {
    let r = v.open().map_err(|e| e.0).expect("step 3: open held");
    let hold = r
        .engine
        .take_initial_hold()
        .expect("step 3: the open took a hold");
    match step4 {
        Step4::InSync => {}
        Step4::Adopt(commits) => {
            for (seq, bytes) in commits {
                r.engine
                    .adopt(&hold, *seq, bytes)
                    .expect("step 4: adopt the predecessor's commit");
            }
        }
        Step4::Raced(e) => {
            let Running {
                engine,
                store,
                journal,
                index,
                queues,
                ..
            } = r;
            drop(queues);
            engine.abandon(hold).expect("step 4: abandon");
            return Attached::Restart(
                Pieces {
                    store,
                    index,
                    journal,
                },
                e,
            );
        }
    }
    // Step 4's end: the claim is confirmed and the fence is `Live`; step 5.
    auth.set_fence(FenceState::Live);
    drop(hold);
    Attached::Live(r)
}

// ------------------------------------------------- the behind case

/// A volume whose local chain tip is `k` and whose bucket chain holds `extra`
/// more control commits of epoch `P`, with the rollback floor raised to the
/// bucket's tip by the real `raise_pins`; the lease is `Claiming`.
struct Behind {
    v: Vol,
    auth: Arc<FakeAuthority>,
    missing: Vec<(CommitSeq, Vec<u8>)>,
    floor: RollbackFloor,
    local_tip: CommitSeq,
    /// A write acknowledged after the last local cut: the journal tail.
    tail: Vec<u8>,
}

fn behind(extra: usize) -> Behind {
    assert!(extra >= 1);
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    put(&mut r, 1);
    cut(&r);
    let tail = put(&mut r, 5);
    v.absorb(r.stop(), 1);
    let local = v.store.clone();
    let local_tip = store_tip(&MemStore::from_image(&local));
    v.put_control(false, P);
    for _ in 1..extra {
        v.put_control(true, P);
    }
    let bucket = MemStore::from_image(&v.store);
    let top = store_tip(&bucket);
    let missing: Vec<_> = (local_tip.0 + 1..=top.0)
        .map(|s| {
            (
                CommitSeq(s),
                CommitStore::get(&bucket, CommitSeq(s)).expect("bytes"),
            )
        })
        .collect();
    assert_eq!(missing.len(), extra);
    let (tip_commit, tip_bytes) = commit_at(&bucket, top);
    let verified = Verified {
        tip: Link {
            seq: top,
            common: *tip_commit.common(),
            hash: hash_of(&tip_bytes),
        },
        newest_full: local_tip,
        chain_floor: CommitSeq(0),
        chain_floor_common: *commit_at(&bucket, CommitSeq(0)).0.common(),
        window: BTreeMap::new(),
    };
    raise_pins(&bucket, &PinRaise::for_chain(&verified)).expect("raise_pins");
    let floor = bucket
        .rollback_floor()
        .expect("floor")
        .expect("a floor was raised");
    assert_eq!(floor.max_commit_seq, top);
    *lock(&v.floor.floor) = Some(floor);
    v.store = local;
    let auth = Arc::new(FakeAuthority::new(L));
    auth.set_fence(FenceState::Claiming);
    v.authority = auth.clone();
    v.tweak = held_eager;
    Behind {
        v,
        auth,
        missing,
        floor,
        local_tip,
        tail,
    }
}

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
