//! Run K finding P1: the publisher's present set (objects the bucket holds
//! through the published chain) survives a non-FULL publication.

mod chain_common;
mod lease_common;
mod publish_common;

use lunix_format::CryptoMode;
use lunix_sync::publish::{Drained, ObjRef, PublishState};
use publish_common::*;

/// Publishes F4 and F5 (F5 creates run R4), crashes, removes R4 locally (the
/// pending run of an imported lazy volume) and reopens on the base FULL 5.
/// Returns the pending run.
fn lazy_base(w: &mut World) -> ObjRef {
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
    pending[0]
}

/// An imported lazy volume: the base FULL names an index run that is still
/// pending (absent locally). The attach publishes an EPOCH, then the next FULL
/// names the pending run again; it must publish, not stop on the missing file.
/// The new objects of that FULL are PUT: the proof is on the bucket (the claim
/// EPOCH no longer empties the set, so only the set's own entries are skipped).
#[test]
fn a_full_after_an_epoch_may_name_a_run_the_base_full_names() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    lazy_base(&mut w);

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
    let named = w.names(7);
    assert!(named.len() >= 3, "the FULL names objects: {named:?}");
    let on_bucket = w.bucket_keys();
    for key in &named {
        assert!(on_bucket.contains(key), "{key} is not on the bucket");
    }
}

/// A FULL after the EPOCH that drops the pending run prunes it from the
/// present set: when a later FULL names it again, it is neither known present
/// nor local, and the publisher stops instead of skipping it.
#[test]
fn a_full_that_drops_a_run_prunes_it_from_the_present_set() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let pending = lazy_base(&mut w);
    let ObjRef::IndexRun(run) = pending else {
        panic!("the pending object is an index run");
    };

    // FULL 7 drops the run (a compaction): the manifest no longer names it.
    w.manifest
        .lock()
        .expect("manifest")
        .retain(|&r| r != run);
    let seven = w.feed(Feed::default());
    assert_eq!(seven.0, 7);
    w.wait_published(7);
    assert!(
        !w.names(7).contains(&lunix_format::paths::index_run(run)),
        "FULL 7 dropped the run"
    );

    // FULL 8 names it again while it is still not local.
    w.manifest.lock().expect("manifest").push(run);
    let eight = w.feed(Feed {
        new_run: false,
        ..Feed::default()
    });
    assert_eq!(eight.0, 8);
    w.wait_state("stopped on the missing run", |s| {
        matches!(s, PublishState::Stopped(r) if format!("{r:?}").contains("LocalObjectMissing"))
    });
}
