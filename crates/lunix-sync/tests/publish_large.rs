//! M17 c19: index runs and map packs above 32 MiB publish. A size-tiered
//! index merge and a commit's one map pack have no size bound; the client's
//! `Standard` upload bound (segments, commits, evidence) stays at 32 MiB.

mod chain_common;
mod lease_common;
mod publish_common;

use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_s3fault::OpKind;
use lunix_sync::publish::{Drained, ObjRef, PublishError, StopReason};
use publish_common::*;

const BIG: usize = 40 << 20;

fn big_body(tag: u8) -> Vec<u8> {
    (0..BIG)
        .map(|i| tag ^ u8::try_from((i / 4093) % 251).expect("fits"))
        .collect()
}

/// The first map pack and segment the local FULL 4 names, and the run it made.
fn fed(w: &mut World) -> (ObjRef, ObjRef, ObjRef) {
    w.feed_as(1, Feed::default(), false);
    // FULL 5 names the run FULL 4 made.
    w.feed_as(1, Feed::default(), false);
    let bytes = w.eng.local_get(4).expect("FULL 4");
    let Commit::Full(f) = w.codec().open_commit(CommitSeq(4), &bytes).expect("opens") else {
        panic!("seq 4 is a FULL");
    };
    let run = w.manifest.lock().expect("manifest")[0];
    (
        ObjRef::MapPack(f.map_packs[0]),
        ObjRef::IndexRun(run),
        ObjRef::Segment(f.new_segments[0]),
    )
}

#[test]
fn a_run_and_a_pack_above_32_mib_are_published() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let (pack, run, _) = fed(&mut w);
    let pack_body = big_body(0x11);
    let run_body = big_body(0x22);
    w.objs.put(pack, pack_body.clone());
    w.objs.put(run, run_body.clone());
    w.open();
    w.begin(3).expect("begin");
    assert_eq!(w.drain(5).expect("both publish"), Drained::Done);
    w.wait_published(5);
    w.assert_chains_equal();
    for (obj, body) in [(pack, pack_body), (run, run_body)] {
        let be = &w.rig.env.backend;
        let key = be.volume_key(&obj.key().expect("key")).expect("key");
        let n = u64::try_from(body.len()).expect("fits");
        assert_eq!(be.head(&key).expect("head").size, n, "{obj:?}");
        let got = be.get(&key, n).expect("get");
        assert!(got.body.as_ref() == body.as_slice(), "{obj:?} differs");
    }
}

/// The bound of everything else is unchanged: a segment above it is refused
/// by the client before any request for it, and publication stops.
#[test]
fn a_segment_above_32_mib_is_refused_before_any_request() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let (_, _, seg) = fed(&mut w);
    w.objs.put(seg, vec![3u8; (32 << 20) + 1]);
    w.open();
    w.begin(3).expect("begin");
    let err = w.drain(5).expect_err("the segment is refused");
    let PublishError::Stopped(StopReason::Local(why)) = &err else {
        panic!("{err:?}");
    };
    assert!(why.contains("body above the largest upload"), "{why}");
    let key = seg.key().expect("key");
    let sent: Vec<_> = w
        .rig
        .env
        .bucket
        .ops()
        .into_iter()
        .filter(|o| o.key.ends_with(&key) && o.kind != OpKind::Head)
        .collect();
    assert!(sent.is_empty(), "{sent:?}");
}
