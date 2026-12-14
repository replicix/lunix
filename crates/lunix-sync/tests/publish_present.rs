//! Run K finding P1: the publisher's present set (objects the bucket holds
//! through the published chain) survives a non-FULL publication.

mod chain_common;
mod lease_common;
mod publish_common;

use lunix_format::CryptoMode;
use lunix_sync::publish::{Drained, ObjRef, PublishState};
use publish_common::*;

/// An imported lazy volume: the base FULL names an index run that is still
/// pending (absent locally). The attach publishes an EPOCH, then the next FULL
/// names the pending run again; it must publish, not stop on the missing file.
#[test]
fn a_full_after_an_epoch_may_name_a_run_the_base_full_names() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    // F4 creates run R4; F5 names R4 (and creates R5).
    w.feed_as(1, Feed::default(), false);
    w.feed_as(1, Feed::default(), false);
    w.open();
    w.begin(3).expect("begin");
    assert_eq!(w.drain(5).expect("drain"), Drained::Done);
    w.wait_published(5);
    w.crash();

    // The pending run: named by the base FULL, not on this host.
    let pending: Vec<ObjRef> = w
        .manifest
        .lock()
        .expect("manifest")
        .iter()
        .take(1)
        .map(|&r| ObjRef::IndexRun(r))
        .collect();
    assert_eq!(pending.len(), 1, "the base FULL's run exists");
    assert!(w.objs.remove(pending[0]), "the run was local before");

    w.open();
    let k = w.bucket_tip();
    assert_eq!(k, 5);
    w.begin(k).expect("begin on the base FULL");
    assert_eq!(w.drain(k).expect("drain"), Drained::Done);
    let claimed = w.go_live();
    assert_eq!(claimed.seq().0, 6, "the EPOCH is the non-FULL publication");
    w.wait_published(6);

    // The next FULL names R4 (still in the manifest) and the new objects.
    let full = w.feed(Feed {
        new_run: false,
        ..Feed::default()
    });
    assert_eq!(full.0, 7);
    w.wait_published(7);
    assert!(
        !matches!(w.publisher().state(), PublishState::Stopped(_)),
        "{:?}",
        w.publisher().state()
    );
    w.assert_chains_equal();
}
