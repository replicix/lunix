//! M7 P3: the 412 occupant decisions, the base proof, the EPOCH handoff.

mod chain_common;
mod lease_common;
mod publish_common;

use std::time::Duration;

use bytes::Bytes;
use lunix_format::commit::{Commit, CommitKind, CommonHeader, Full, MapRoot};
use lunix_format::{CommitSeq, CryptoMode, Epoch, TimeMs, WriteSeq};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::Lane;
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::publish::{PublishError, PublishState, StopReason};
use publish_common::*;

/// A FULL child of the bucket's commit `parent` with `epoch`, different from
/// anything the feed makes (`cut_seq` salt).
fn foreign_full(w: &World, parent: u64, epoch: u64) -> Vec<u8> {
    let pb = w.rig.env.stored(parent).expect("parent on the bucket");
    let pc = w
        .codec()
        .open_commit(CommitSeq(parent), &pb)
        .expect("opens");
    let full = Full {
        common: CommonHeader {
            kind: CommitKind::Full,
            commit_seq: CommitSeq(parent + 1),
            epoch: Epoch(epoch),
            parent_hash: w.codec().object_hash(&pb),
            created_at: TimeMs(pc.common().created_at.0 + 7),
        },
        cut_seq: WriteSeq(999_999),
        size: 1 << 30,
        chain_floor: CommitSeq(0),
        map_root: MapRoot::empty([9; 32]),
        heat: None,
        map_packs: Vec::new(),
        new_segments: Vec::new(),
        index_packs: Vec::new(),
    };
    w.codec()
        .seal_commit(&Commit::Full(full))
        .expect("seal")
        .bytes
}

fn plant(w: &World, seq: u64, bytes: &[u8]) {
    let (_h, b) = w.rig.env.other_backend("rival");
    chain_common::Env::put_with(&b, seq, bytes);
}

#[test]
fn commit_412_equal_bytes_is_success() {
    for mode in MODES {
        let mut w = World::new(mode, 16_384);
        let pre = w.bucket_keys();
        let _ = w.attach_live();
        // The first PUT of commit 5 lands but its caller sees a 500; the
        // client's retry meets our own bytes.
        w.host.handle.script(
            OpKind::Put,
            "commits/0000000000000005",
            Calls::First(1),
            Fault::AppliedThen(500),
        );
        let s = w.feed(Feed::default());
        w.wait_published(s.0);
        w.assert_chains_equal();
        w.check_order(&pre);
        assert_eq!(w.publisher().state(), PublishState::Live, "{mode:?}");
        assert_eq!(
            w.publisher().status().counters.commits_put
                + w.publisher().status().counters.commit_412_equal,
            1,
            "{mode:?}: exactly one of created or byte-equal"
        );
    }
}

#[test]
fn commit_412_higher_and_equal_epoch_fence() {
    for (mode, delta) in [(CryptoMode::Integrity, 1u64), (CryptoMode::Plain, 0)] {
        let mut w = World::new(mode, 16_384);
        let _ = w.attach_live();
        let e = w.epoch();
        // A rival's commit takes slot 5 first: higher epoch (a successor) or
        // the same epoch (a rival of this lease epoch).
        plant(&w, 5, &foreign_full(&w, 4, e + delta));
        let ops_before = w.rig.env.bucket.ops().len();
        let s = w.feed(Feed::default());
        w.wait_state("fenced", |st| *st == PublishState::Fenced);
        assert_eq!(w.auth().fence(), FenceState::Fenced, "{mode:?} +{delta}");
        assert!(
            w.publisher()
                .pins()
                .roots()
                .expect("roots")
                .iter()
                .any(|r| r.commit_seq == s),
            "the pin stays: the commit is unpublished for good"
        );
        // Everything it did after the latch: nothing new leaves.
        let n = w.rig.env.bucket.ops().len();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            w.rig.env.bucket.ops().len(),
            n,
            "no request after the latch"
        );
        assert!(n > ops_before);
        // The rival's commit is untouched.
        assert_ne!(w.rig.env.stored(5), w.eng.local_get(5));
    }
}

#[test]
fn commit_412_lower_epoch_is_diverged() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let _ = w.attach_live();
    let e = w.epoch();
    assert!(e >= 2);
    plant(&w, 5, &foreign_full(&w, 4, e - 1));
    w.feed(Feed::default());
    w.wait_state("diverged", |st| {
        matches!(st, PublishState::Stopped(StopReason::ChainDiverged { .. }))
    });
    assert_ne!(
        w.auth().fence(),
        FenceState::Fenced,
        "a divergence is not a fence"
    );
}

#[test]
fn object_exists_wrong_size_stops() {
    for mode in MODES {
        let mut w = World::new(mode, 16_384);
        let _ = w.attach_live();
        let seq = w.stage(Feed::default());
        let names = w.names(seq.0);
        let seg = names
            .iter()
            .find(|n| n.starts_with("segments/"))
            .expect("segment")
            .clone();
        let local_len = {
            let c = w
                .codec()
                .open_commit(seq, &w.eng.local_get(seq.0).expect("c"))
                .expect("o");
            let Commit::Full(f) = c else { panic!() };
            w.objs
                .bytes(lunix_sync::publish::ObjRef::Segment(f.new_segments[0]))
                .expect("obj")
                .len()
        };
        let key = w.rig.env.backend.volume_key(&seg).expect("key");
        w.rig
            .env
            .backend
            .put_create(&key, Bytes::from(vec![7u8; local_len + 1]), Lane::Bulk)
            .expect("plant");
        w.report(seq.0);
        w.wait_state("size mismatch", |st| {
            matches!(st, PublishState::Stopped(StopReason::SizeMismatch { .. }))
        });
        assert_eq!(
            w.rig
                .env
                .backend
                .get(&key, 1 << 24)
                .expect("get")
                .body
                .len(),
            local_len + 1,
            "the object is not overwritten"
        );
        assert!(w.rig.env.stored(seq.0).is_none(), "no commit PUT");
        assert!(w
            .publisher()
            .pins()
            .roots()
            .expect("r")
            .iter()
            .any(|r| r.commit_seq == seq));
    }
}

#[test]
fn begin_refuses_a_base_the_bucket_lacks() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    // Two local commits the bucket never saw, as an earlier tenure left them.
    w.feed_as(1, Feed::default(), false);
    w.feed_as(1, Feed::default(), false);
    w.open();
    let pins_before = w.publisher().pins().roots().expect("roots");
    let puts_before = w.rig.env.bucket.counters().count(OpKind::Put);
    let err = w.begin(5).expect_err("the bucket has no commit 5");
    assert!(
        matches!(err, PublishError::BaseMismatch { slot: 5, .. }),
        "{err}"
    );
    // A hash the local chain does not have is refused too.
    let good = w.tip_at(3);
    let wrong = lunix_sync::chain::ReconciledTip::new(CommitSeq(3), good.link().common, [1; 32]);
    assert!(matches!(
        w.publisher().begin(&wrong),
        Err(PublishError::BaseMismatch { slot: 3, .. })
    ));
    assert_eq!(
        w.publisher().pins().roots().expect("roots"),
        pins_before,
        "nothing dropped"
    );
    assert_eq!(
        w.rig.env.bucket.counters().count(OpKind::Put),
        puts_before,
        "nothing sent"
    );
    assert_eq!(w.publisher().state(), PublishState::Idle);
}

#[test]
fn control_commit_is_confirmed_not_put() {
    for mode in MODES {
        let mut w = World::new(mode, 16_384);
        let pre = w.bucket_keys();
        let claimed = w.attach_live();
        assert_eq!(claimed.seq(), CommitSeq(4));
        let s = w.feed(Feed::default());
        assert_eq!(
            s,
            CommitSeq(5),
            "the first FULL after the claim is at EPOCH + 1"
        );
        w.wait_published(5);
        w.assert_chains_equal();
        w.check_order(&pre);
        let h = &w.host.handle;
        // The claim's own PUT is the only PUT of commits/4 from this handle.
        assert_eq!(h.calls(OpKind::Put, "commits/0000000000000004"), 1);
        assert!(
            h.calls(OpKind::Get, "commits/0000000000000004") >= 1,
            "confirmed by a GET"
        );
        assert_eq!(w.publisher().status().authority_tip, Some(CommitSeq(5)));
    }
}

#[test]
fn confirm_refuses_an_epoch_above_an_undrained_backlog() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.feed_as(1, Feed::default(), false);
    w.open();
    w.begin(3).expect("begin");
    // Claim without draining: the EPOCH takes slot 5 above an unpublished 4.
    let claimed = w.claim().expect("claim");
    w.auth().confirm(claimed.token()).expect("confirm");
    let err = w
        .publisher()
        .confirm(claimed.token())
        .expect_err("slot mismatch");
    assert!(matches!(err, PublishError::SlotMismatch { .. }), "{err}");
}
