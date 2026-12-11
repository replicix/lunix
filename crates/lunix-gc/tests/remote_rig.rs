//! M14 run F1: the rig's own tests: the fault store, the independent oracle
//! (it must see a missing object and must exempt condemned ids only, O11) and
//! the builder (no lock is left behind).

mod remote_common;

use std::collections::BTreeSet;

use lunix_format::ObjId;
use remote_common::fault::{Deleted, Fault, FaultStore};
use remote_common::oracle::{self, segment_key};
use remote_common::volume;
use remote_common::world::World;

#[test]
fn each_fault_leaves_the_object_where_its_name_says() {
    let s = FaultStore::new();
    for k in ["a", "b", "c", "d"] {
        s.put(k, 1);
    }
    s.script_delete(Some("a"), Fault::Status);
    s.script_delete(Some("b"), Fault::AppliedThen);
    s.script_delete(Some("c"), Fault::Hold);
    assert_eq!(s.delete("a"), Deleted::Ambiguous);
    assert_eq!(s.delete("b"), Deleted::Ambiguous);
    assert_eq!(s.delete("c"), Deleted::Ambiguous);
    assert!(s.has("a"), "a status error applied nothing");
    assert!(!s.has("b"), "applied-then-error applied it");
    assert!(s.has("c"), "a held request has not landed");
    assert_eq!(s.held(), vec!["c".to_owned()]);
    assert_eq!(s.release_held(), vec!["c".to_owned()]);
    assert!(!s.has("c"));
    assert_eq!(s.delete("d"), Deleted::Applied);
    assert_eq!(s.delete("d"), Deleted::Missing);
    s.fail_lists(1);
    assert!(s.list("").is_none() && s.list("").is_some());
}

/// The oracle sees what the collector must never cause: an object a root
/// names that is gone from the local store **and** the bucket. Gone from one
/// side is not a violation.
#[test]
fn the_oracle_flags_a_named_object_missing_from_both_sides_only() {
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.write(1, 2);
    w.commit().expect("commit");
    w.publish();
    let roots = [w.tip_seq()];
    w.recount(&roots).assert_clean("a whole volume");
    let x = w.hint(0).seg;
    let key = segment_key(x);
    // Gone from the bucket only: still clean (the local copy is there).
    assert!(w.bucket.remove(&key));
    w.recount(&roots).assert_clean("one side");
    // Gone from both: the oracle names it.
    lunix_iface::store::SegmentStore::delete(&w.v.store, x).expect("delete");
    let r = w.recount(&roots);
    assert_eq!(r.missing, vec![key], "{r:?}");
}

/// O11: the tier invariant (a segment of the bucket is local, or recorded, or
/// condemned) exempts condemned ids and nothing else.
#[test]
fn the_tier_invariant_exempts_condemned_ids_only() {
    let id = |n: u64| ObjId::new(1, n).expect("id");
    let bucket: BTreeSet<ObjId> = (1..=4).map(id).collect();
    let local: BTreeSet<ObjId> = [id(1)].into();
    let recorded: BTreeSet<ObjId> = [id(2)].into();
    let condemned: BTreeSet<ObjId> = [id(3)].into();
    // 4 is in the bucket only, unrecorded and not condemned.
    assert_eq!(
        oracle::tier_invariant(&bucket, &local, &recorded, &condemned),
        vec![id(4)]
    );
    // Condemning it is the only thing that exempts it.
    let all: BTreeSet<ObjId> = [id(3), id(4)].into();
    assert!(oracle::tier_invariant(&bucket, &local, &recorded, &all).is_empty());
    // A condemned id is not exempt from anything else: recorded or local ids
    // are never reported either, and an id absent from the bucket is none of
    // its business.
    assert!(
        oracle::tier_invariant(&BTreeSet::new(), &local, &recorded, &BTreeSet::new()).is_empty()
    );
}

/// The builder leaves no lock: the directory opens at once, and the lock is
/// real (a second open while the first is held is refused).
#[test]
fn the_volume_builder_leaves_no_lock() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let built = volume::build(&tmp.path().join("vol"), 3);
    assert_eq!(built.segs.len(), 3);
    let first = volume::open(&built.dir);
    let second = lunix_store::LocalVolume::open(
        &built.dir,
        std::sync::Arc::new(lunix_testkit::PlainCodec::unkeyed()),
        lunix_store::StoreOptions {
            allow_tmpfs: true,
            ..lunix_store::StoreOptions::default()
        },
    );
    assert!(second.is_err(), "the flock is held while a handle lives");
    let listed = lunix_iface::store::SegmentStore::list(&first).expect("list");
    assert_eq!(listed.len(), 3, "the segments are there");
    drop(first);
    let reopened = volume::open(&built.dir);
    drop(reopened);
}

/// 49 M1: what a successor finds in the local store is *inherited*, and a real
/// importer has no copy of it besides the bucket. After a takeover the oracle
/// names a segment the successor's tip hints when the bucket loses it, although
/// the shared local store still holds a file; a segment the successor wrote
/// itself still counts as local.
#[test]
fn the_oracle_does_not_count_an_inherited_local_copy_after_a_takeover() {
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    let inherited = w.hint(0).seg;
    w.publish();
    w.takeover();
    w.write(1, 2);
    w.commit().expect("commit");
    let own = w.hint(1).seg;
    w.publish();
    let roots = [w.tip_seq()];
    w.recount(&roots).assert_clean("a whole volume");
    assert!(
        oracle::local_keys(&w.v).contains(&segment_key(inherited)),
        "state exists: the shared store still holds the inherited file"
    );
    assert!(w.bucket.remove(&segment_key(inherited)));
    let r = w.recount(&roots);
    assert_eq!(r.missing, vec![segment_key(inherited)], "{r:?}");
    // The successor's own file is its own copy.
    assert!(w.bucket.remove(&segment_key(own)));
    let r = w.recount(&roots);
    assert_eq!(r.missing, vec![segment_key(inherited)], "{r:?}");
}

/// 49 M1 (c): a takeover does not publish what the old owner left unpublished.
#[test]
#[should_panic(expected = "a takeover with a backlog")]
fn a_takeover_with_an_unpublished_backlog_is_refused() {
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.takeover();
}

/// 49 RN1: the returning-host path (`takeover_with_index`) refuses a backlog
/// too, not only `takeover`.
#[test]
#[should_panic(expected = "a takeover with a backlog")]
fn a_takeover_with_an_index_and_an_unpublished_backlog_is_refused() {
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    let image = w.tip_index.clone();
    w.takeover_with_index(&image);
}

/// 49 S3: commit-kind probes are answered from the bucket's object set: a
/// commit the fault store has lost is `Gone`, a published commit is `Known`,
/// and a key with no recorded kind is `Failed`, never a default `Full`.
#[test]
fn kind_probes_are_answered_from_the_bucket() {
    use lunix_gc::remote::ports::{KindAnswer, KindReads};
    use remote_common::oracle::commit_key;
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.publish();
    let ask = |w: &World, seq: u64| {
        let s = lunix_format::CommitSeq(seq);
        let _ = w.fake.request(s);
        w.fake.take(s).expect("an answer after a request")
    };
    assert!(matches!(ask(&w, 1), KindAnswer::Known(_)), "published");
    assert!(w.bucket.remove(&commit_key(lunix_format::CommitSeq(1))));
    assert_eq!(ask(&w, 1), KindAnswer::Gone, "the bucket lost it");
    // A key the bucket holds and no test recorded a kind for.
    w.bucket.put(&commit_key(lunix_format::CommitSeq(99)), 1);
    assert_eq!(ask(&w, 99), KindAnswer::Failed, "no default Full");
}
