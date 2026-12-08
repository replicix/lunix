//! Plan 02 M8 item 11, the open with a lease: the attach driver and the
//! `Behind` fixture live in `async_common`; these are the tests that run them.

mod async_common;
#[path = "../../lunix-sync/tests/chain_common.rs"]
mod chain_common;
mod common;
#[path = "../../lunix-sync/tests/lease_common/mod.rs"]
mod lease_common;
#[path = "async_common/stack.rs"]
mod stack;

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
use stack::{Stack, MODES};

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
    assert_eq!(
        seq.0,
        b.floor.max_commit_seq.0 + 2,
        "after the attach's own EPOCH"
    );
    let (full, _) = commit_at(&r.store, seq);
    let (own, own_bytes) = commit_at(&r.store, CommitSeq(seq.0 - 1));
    assert_eq!(
        own.common().parent_hash,
        hash_of(&b.missing.last().expect("adopted").1)
    );
    assert_eq!(full.common().parent_hash, hash_of(&own_bytes));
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
    assert!(lunix_engine::is_fork(&err), "{err}");
    assert_eq!(store_tip(&r.store), b.local_tip, "nothing was written");
    let store = r.store.clone();
    let Running { engine, queues, .. } = r;
    drop(queues);
    engine.abandon(hold).expect("abandon");
    assert_eq!(store_tip(&store), b.local_tip, "and nothing after it");
}

/// Review S-5: the likelier fork, a bucket commit that does not link to the
/// local tip while the open is behind (the hash at the floor's height is only
/// the last link), gets the same typed answer as the hash mismatch, so the
/// caller can tell "set aside and retry" from a plain refusal. Not behind, the
/// same bytes are an ordinary refusal.
#[test]
fn attach_behind_with_an_unlinked_commit_is_the_same_fork() {
    let b = behind(2);
    let r = b.v.open().map_err(|e| e.0).expect("open held");
    let hold = r.engine.take_initial_hold().expect("hold");
    let slot = CommitSeq(b.local_tip.0 + 1);
    let unlinked_at = |at: CommitSeq| {
        PlainCodec::new()
            .seal_commit(&Commit::Epoch(EpochCommit {
                common: CommonHeader {
                    kind: CommitKind::Epoch,
                    commit_seq: at,
                    epoch: Epoch(P),
                    parent_hash: [0x5a; 32],
                    created_at: TimeMs(1),
                },
                claim_nonce: [0xee; 16],
                authority: None,
            }))
            .expect("seal")
            .bytes
    };
    let unlinked = unlinked_at(slot);
    let err = r
        .engine
        .adopt(&hold, slot, &unlinked)
        .expect_err("does not link");
    assert!(lunix_engine::is_fork(&err), "{err}");
    assert_eq!(store_tip(&r.store), b.local_tip, "nothing was written");
    // The hash mismatch at the floor's height is the same value.
    let err2 = r
        .engine
        .adopt(&hold, slot, &b.missing[0].1)
        .and_then(|_| {
            r.engine.adopt(
                &hold,
                CommitSeq(slot.0 + 1),
                &unlinked_at(CommitSeq(slot.0 + 1)),
            )
        })
        .expect_err("the second commit does not link either");
    assert!(lunix_engine::is_fork(&err2), "{err2}");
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
    for _ in 0..10 {
        raced_attach_once();
    }
}

fn raced_attach_once() {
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
    // No sleep (review S7): the hook counts the cuts that got past C1; the
    // scenario runs many times because the abandon order is raced against the
    // eager background coordinator.
    assert_eq!(
        lock(&v.hooks.hits)
            .get("engine.c1.waited")
            .copied()
            .unwrap_or(0),
        0,
        "no cut reached C1 around the abandon"
    );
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
        tip_before.0 + 2,
        "the first FULL follows the old chain (after the attach's own EPOCH)"
    );
    let (full, _) = commit_at(&r2.store, seq);
    let (own, own_bytes) = commit_at(&r2.store, CommitSeq(seq.0 - 1));
    assert_eq!(own.common().parent_hash, hash_of(&tip_bytes));
    assert_eq!(full.common().parent_hash, hash_of(&own_bytes));
    assert_eq!(full.common().epoch, Epoch(L + 1));
}

// ------------------------------------------------- the Raced case, real

/// M-2 with the real publisher on the fault store. A first attach leaves a
/// local FULL the bucket never got (a partition) and a journal tail; the
/// predecessor's late control commit then lands in that FULL's slot, after
/// the second attach verified the chain and before it published its backlog.
/// The real `Publisher` answers `Raced` from the 412, the engine is abandoned
/// with its hold alive (nothing was cut), the local FULL is set aside and the
/// journal discarded (reconcile (d), M13's), and the attach restarts: it adopts
/// the commit that took the slot, claims its EPOCH above it and publishes.
#[test]
fn a_raced_attach_with_the_real_publisher_reopens_clean() {
    use lunix_format::commit::ConfigCommit;
    use lunix_iface::sync::AuthorityState;
    use lunix_sync::chain::ReconciledTip;
    for mode in MODES {
        let mut st = Stack::new(mode, CS, 16, 2, JournalMode::Mixed(7));
        let codec = st.codec();
        // The first tenure: its EPOCH is on the bucket; then a partition, a
        // write and a cut that stay local, and a journal tail.
        let mut a1 = st.attach();
        let clock1 = st.v.clock.clone();
        a1.wait_published(&clock1, a1.claimed_epoch);
        a1.partition();
        put(&mut a1.r, 1);
        let unpublished = cut(&a1.r);
        put(&mut a1.r, 2);
        let epoch1 = a1.auth.epoch();
        assert_eq!(
            a1.published(),
            Some(CommitSeq(1)),
            "{mode:?}: only the EPOCH"
        );
        assert_eq!(unpublished, CommitSeq(2));
        st.crash(a1, 3);
        // The second tenure verifies the bucket (tip 1) ...
        let p = st.prepare();
        // ... and then the late commit of the first tenure lands in slot 2: a
        // CONFIG of epoch 1 whose parent is commit 1.
        let parent = st.rig.env.stored(1).expect("the EPOCH");
        let parent_c = codec.open_commit(CommitSeq(1), &parent).expect("opens");
        let late = Commit::Config(ConfigCommit {
            common: CommonHeader {
                kind: CommitKind::Config,
                commit_seq: CommitSeq(2),
                epoch: epoch1,
                parent_hash: codec.object_hash(&parent),
                created_at: TimeMs(parent_c.common().created_at.0 + 1),
            },
            config_version: 1,
            detached: true,
            authority: String::new(),
            policy_ver: 0,
            backends: Vec::new(),
            policy: Vec::new(),
        });
        let late_bytes = codec.seal_commit(&late).expect("seal").bytes;
        st.rig.env.put(2, &late_bytes);
        // The publisher begins at the verified tip and meets the occupant.
        let base = ReconciledTip::new(CommitSeq(1), *parent_c.common(), codec.object_hash(&parent));
        p.live.publisher.begin(&base, 0).expect("begin");
        match p
            .live
            .publisher
            .drain(CommitSeq(2), Duration::from_secs(600))
        {
            Err(PublishError::Raced { slot, epoch }) => {
                assert_eq!((slot, epoch), (2, epoch1.0), "{mode:?}");
            }
            other => panic!("{mode:?}: expected Raced, got {other:?}"),
        }
        // Abandon: the hold is alive, nothing is cut, the engine is gone.
        let stack::Prepared {
            live, hold, store, ..
        } = p;
        let tip_before = CommitStore::tip(&store).expect("tip").expect("commit");
        let stack::Live {
            r, auth, publisher, ..
        } = live;
        let Running {
            engine,
            journal,
            index,
            queues,
            ..
        } = r;
        drop(queues);
        engine.abandon(hold).expect("abandon");
        stack::with_clock_kick(&st.v.clock, || publisher.shutdown());
        drop(auth);
        assert_eq!(
            CommitStore::tip(&store).expect("tip"),
            Some(tip_before),
            "{mode:?}: the Raced attach cut nothing"
        );
        // Reconcile (d), by hand: the local FULL is set aside, the journal
        // discarded. The restart adopts the late commit.
        store
            .set_aside(CommitSeq(2))
            .expect("set aside the local FULL");
        st.v.absorb(
            Pieces {
                store,
                index,
                journal,
            },
            4,
        );
        st.v.set_journal(st.v.jcfg);
        let mut a2 = st.attach();
        let clock = st.v.clock.clone();
        assert_eq!(
            a2.claimed_epoch,
            CommitSeq(3),
            "{mode:?}: the EPOCH above the adopted commit"
        );
        let d3 = put(&mut a2.r, 3);
        let seq = cut(&a2.r);
        a2.wait_published(&clock, seq);
        assert_eq!(
            st.rig.env.stored(2).as_deref(),
            Some(&late_bytes[..]),
            "{mode:?}: the bucket keeps the commit that took the slot"
        );
        st.crash(a2, 6);
        let imp = st.import();
        assert_eq!(imp.verified.tip.seq, seq, "{mode:?}");
        let mut r = imp.v.open().map_err(|e| e.0).expect("open the import");
        assert_eq!(&r.read(1, 3 * u64::from(CS), CS).1[..], &d3[..], "{mode:?}");
        assert!(
            r.read(0, u64::from(CS), 2 * CS).1.iter().all(|&b| b == 0),
            "{mode:?}: the set-aside writes are gone"
        );
    }
}

// ------------------------------------------------- a steal

/// A fenced host's floor is the last commit it saw the bucket confirm, never
/// its own unpublished commits, so an attach after the thief's EPOCH landed in
/// the slot of the host's unpublished FULL is no `Rollback` (and no `Fork`):
/// R4 passes at the published tip. The set-aside and the adoption that follow
/// are M13's (`fenced_host_reattach_sets_aside_and_adopts`). Real lease and
/// publisher: the 412 on the host's PUT is what fences it.
#[test]
fn fenced_host_reattach_after_steal_is_not_rollback() {
    use lunix_format::commit::EpochCommit;
    use lunix_iface::sync::{AuthorityState, FenceState};
    use lunix_sync::chain::{attach_checks, discover_and_verify, FloorOutcome};
    for mode in MODES {
        let mut st = Stack::new(mode, CS, 16, 2, JournalMode::Mixed(7));
        let codec = st.codec();
        let mut a = st.attach();
        let clock = st.v.clock.clone();
        put(&mut a.r, 1);
        let published = cut(&a.r);
        a.wait_published(&clock, published);
        // One FULL the bucket never gets: the thief's EPOCH takes its slot.
        a.partition();
        put(&mut a.r, 2);
        let local = cut(&a.r);
        assert_eq!(local.0, published.0 + 1, "{mode:?}");
        let parent = st.rig.env.stored(published.0).expect("the published FULL");
        let parent_c = codec.open_commit(published, &parent).expect("opens");
        let thief = Epoch(a.auth.epoch().0 + 1);
        let theirs = codec
            .seal_commit(&Commit::Epoch(EpochCommit {
                common: CommonHeader {
                    kind: CommitKind::Epoch,
                    commit_seq: local,
                    epoch: thief,
                    parent_hash: codec.object_hash(&parent),
                    created_at: TimeMs(parent_c.common().created_at.0 + 1),
                },
                claim_nonce: [9; 16],
                authority: None,
            }))
            .expect("seal")
            .bytes;
        st.rig.env.put(local.0, &theirs);
        // The bucket is reachable again: the publisher's PUT meets the thief's
        // epoch and the host is fenced.
        a.heal();
        let start = std::time::Instant::now();
        while !matches!(a.auth.fence(), FenceState::Fenced) {
            if clock.sleepers() > 0 {
                clock.advance(Duration::from_secs(1));
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{mode:?}: never fenced: {:?}",
                a.publisher.status()
            );
            std::thread::yield_now();
        }
        assert_eq!(
            a.floor().map(|f| f.max_commit_seq),
            Some(published),
            "{mode:?}: the floor is the last published tip"
        );
        assert!(
            CommitStore::get(&a.r.store, local).is_ok(),
            "{mode:?}: the unpublished FULL is still local"
        );
        st.crash(a, 2);
        // The next attach: the chain verifies and R4 passes at the floor.
        let store = MemStore::from_image(&st.v.store);
        let (_, verified) =
            discover_and_verify(&st.rig.env.fresh_store(), codec.as_ref(), &st.volume_hash())
                .expect("the bucket chain verifies");
        assert_eq!(
            verified.tip.seq, local,
            "{mode:?}: the thief's EPOCH is the tip"
        );
        let floor = lunix_iface::store::VolumeDir::rollback_floor(&store).expect("floor");
        let pin_epoch = lunix_iface::store::VolumeDir::local_pins(&store)
            .expect("pins")
            .map_or(0, |p| p.max_epoch);
        let checks = attach_checks(
            &store,
            codec.as_ref(),
            &st.volume_hash(),
            &verified,
            floor.as_ref(),
            pin_epoch,
        )
        .unwrap_or_else(|e| panic!("{mode:?}: R4 refused the reattach: {e}"));
        assert_eq!(checks.outcome, FloorOutcome::Passed, "{mode:?}");
    }
}

/// S-11: "the floor is at or below the authority tip" holds after `begin`, not
/// before: between `raise_pins` and `begin` the floor sits at the bucket tip
/// and the lease has no tip yet. The `async_model` probe runs on a running
/// attach.
#[test]
fn the_floor_is_below_the_authority_tip_only_after_begin() {
    use lunix_iface::sync::AuthorityState;
    let mut st = Stack::new(
        lunix_format::CryptoMode::Integrity,
        CS,
        16,
        2,
        JournalMode::Mixed(7),
    );
    // A bucket tip above genesis, so the floor is above commit 0.
    let a = st.attach();
    st.crash(a, 1);
    let p = st.prepare();
    let floor = lunix_iface::store::VolumeDir::rollback_floor(&p.store)
        .expect("floor")
        .expect("raised by the attach");
    assert_eq!(p.live.auth.authority_tip(), None, "no tip before begin");
    assert_eq!(
        floor.max_commit_seq, p.verified.tip.seq,
        "the floor is the bucket tip"
    );
    let live = st.finish(p);
    let tip = live.auth.authority_tip().expect("a tip after begin");
    assert!(
        floor.max_commit_seq <= tip,
        "after begin: floor {floor:?} tip {tip:?}"
    );
    st.crash(live, 2);
}

/// The lease constants against the backend's call cap (M6 S6): the 30 s
/// backend of the data lanes fails `validate`, a 10 s one passes. M13's attach
/// flow builds the second one; the test fixtures here use a 600 ms backend.
#[test]
fn the_lease_constants_validate_against_a_short_call_cap() {
    use lunix_s3::BackendConfig;
    use lunix_sync::lease::LeaseConfig;
    let data_lanes = BackendConfig::default();
    assert_eq!(data_lanes.call_cap, Duration::from_secs(30));
    assert!(LeaseConfig::default().validate(&data_lanes).is_err());
    let lease_backend = BackendConfig {
        call_cap: Duration::from_secs(10),
        ..BackendConfig::default()
    };
    assert!(LeaseConfig::default().validate(&lease_backend).is_ok());
    assert!(LeaseConfig::default()
        .validate(&chain_common::fast_config())
        .is_ok());
    assert!(stack::long_lease()
        .validate(&chain_common::fast_config())
        .is_ok());
}
