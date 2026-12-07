//! M7: restart with a backlog (backlog before EPOCH), the raced backlog and a
//! second `begin`, pins against a lagging publication.

mod chain_common;
mod lease_common;
mod publish_common;

use std::collections::HashSet;
use std::time::Duration;

use lunix_format::commit::{Commit, CommitKind};
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::store::VolumeDir;
use lunix_s3fault::PartitionMode;
use lunix_sync::publish::{Drained, ObjRef, PublishError, PublishState};
use publish_common::*;

#[test]
fn restart_with_backlog_publishes_then_epoch() {
    for mode in MODES {
        for chunk in CHUNKS {
            let mut w = World::new(mode, chunk);
            let pre = w.bucket_keys();
            // An earlier tenure (epoch 1) left three FULLs that never left the host.
            for _ in 0..3 {
                w.feed_as(1, Feed::default(), false);
            }
            w.open();
            assert_eq!(w.epoch(), 2);
            let pins: Vec<u64> = w
                .publisher()
                .pins()
                .roots()
                .expect("roots")
                .iter()
                .map(|r| r.commit_seq.0)
                .collect();
            assert!(
                pins.contains(&4) && pins.contains(&5) && pins.contains(&6),
                "{pins:?}"
            );
            let puts_before = w
                .rig
                .env
                .bucket
                .counters()
                .count(lunix_s3fault::OpKind::Put);
            w.begin(3).expect("begin");
            assert_eq!(
                w.drain(6).expect("drain"),
                Drained::Done,
                "{mode:?}/{chunk}"
            );
            assert_eq!(w.publisher().state(), PublishState::Backlog);
            // Backlog first: 4, 5, 6 are on the bucket, the EPOCH is not.
            assert!(w.rig.env.stored(6).is_some() && w.rig.env.stored(7).is_none());
            assert_eq!(w.publisher().status().counters.commits_put, 3);
            let claimed = w.go_live();
            assert_eq!(claimed.seq(), CommitSeq(7), "the EPOCH follows the backlog");
            // The backlog keeps its epoch; the EPOCH carries the new one.
            let e7 = w
                .codec()
                .open_commit(CommitSeq(7), &w.rig.env.stored(7).expect("7"))
                .expect("o");
            assert_eq!(
                (e7.common().kind, e7.common().epoch.0),
                (CommitKind::Epoch, 2)
            );
            let e5 = w
                .codec()
                .open_commit(CommitSeq(5), &w.rig.env.stored(5).expect("5"))
                .expect("o");
            assert_eq!(e5.common().epoch.0, 1);
            w.assert_chains_equal();
            w.check_order(&pre);
            assert_eq!(w.publisher().status().pinned, 0);
            assert!(
                w.rig
                    .env
                    .bucket
                    .counters()
                    .count(lunix_s3fault::OpKind::Put)
                    > puts_before
            );
            // The floor follows publication, and the next FULL goes to slot 8.
            assert_eq!(
                w.store
                    .rollback_floor()
                    .expect("floor")
                    .map(|f| f.max_commit_seq),
                Some(CommitSeq(7))
            );
            assert_eq!(w.feed(Feed::default()), CommitSeq(8));
            w.wait_published(8);
            w.assert_chains_equal();
        }
    }
}

#[test]
fn backlog_raced_then_begin_again() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let pre = w.bucket_keys();
    w.feed_as(1, Feed::default(), false); // local 4 (epoch 1), never published
    w.open();
    let pins = w.publisher().pins();
    let obs = w.publisher().observer();
    // A stolen claimant's late commit of an earlier tenure took slot 4 first.
    let rival = w.stage_foreign_full(3, 1);
    w.plant(4, &rival);
    w.begin(3).expect("begin");
    let err = w.drain(4).expect_err("the backlog meets the occupant");
    assert!(
        matches!(err, PublishError::Raced { slot: 4, epoch: 1 }),
        "{err}"
    );
    assert_eq!(w.publisher().state(), PublishState::Idle);
    assert!(
        w.rig.env.stored(4).as_deref() == Some(rival.as_slice()),
        "the rival's commit is intact"
    );
    // Reconcile (e): the local chain takes the bucket's commit; begin again on
    // the same publisher, the same Arcs.
    w.eng.push_local(4, &rival);
    w.begin(4).expect("begin again");
    assert!(
        pins.roots().expect("roots").is_empty(),
        "roots match the store"
    );
    assert_eq!(w.drain(4).expect("drain"), Drained::Done);
    let claimed = w.go_live();
    assert_eq!(claimed.seq(), CommitSeq(5));
    let s = w.feed(Feed::default());
    assert_eq!(s, CommitSeq(6));
    w.wait_published(6);
    drop(obs);
    w.assert_chains_equal();
    w.check_order(&pre);
}
