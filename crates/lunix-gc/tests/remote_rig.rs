//! M14 run F1: the rig's own tests: the fault store, the independent oracle
//! (it must see a missing object and must exempt condemned ids only, O11) and
//! the builder (no lock is left behind).

mod remote_common;

use std::collections::BTreeSet;

use lunix_format::ObjId;
use lunix_iface::index::ChunkIndex;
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

/// 49 G carry: the gate counts an applied DELETE of a named key from the
/// bucket's log, not only an object missing from both sides. An `AppliedThen`
/// on a named object whose local copy survives leaves `missing` empty.
#[test]
fn an_applied_delete_of_a_named_key_with_a_local_copy_is_a_gate_failure() {
    use remote_common::gate::named_deletes;
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.publish();
    let key = remote_common::oracle::segment_key(w.hint(0).seg);
    assert!(
        w.bucket.has(&key),
        "state exists: the segment is in the bucket"
    );
    w.bucket.script_delete(Some(&key), Fault::AppliedThen);
    w.bucket.delete(&key);
    let applied = w.bucket.applied_deletes();
    assert_eq!(
        applied,
        vec![key.clone()],
        "the bucket logged the applied DELETE"
    );
    let report = w.recount(&[w.tip_seq()]);
    assert!(
        report.missing.is_empty(),
        "the local copy survives, so nothing is missing: {report:?}"
    );
    assert_eq!(
        named_deletes(&report, &applied).len(),
        1,
        "and the log check still fails the gate"
    );
}

/// 49 G carry: a lazy successor. The segments it inherits are in the bucket
/// only (the half sees them as remote-only), so deleting a dead one frees no
/// local bytes and the delete still goes through the bucket; the oracle stays
/// clean with the bucket as the only copy.
#[test]
fn a_lazy_successor_deletes_an_inherited_dead_segment_with_no_local_bytes() {
    use lunix_iface::space::{SpaceGate, SpaceKind};
    use remote_common::{seg_key, Policy};
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    let dead = w.hint(0).seg;
    w.overwrite(2, 6);
    w.publish();
    let key = seg_key(dead);
    assert!(
        w.bucket.has(&key),
        "state exists: the dead segment is in the bucket"
    );
    w.takeover_lazy();
    let seg_bytes = |w: &World| w.v.space.snapshot().by_kind[SpaceKind::Segments.index()];
    let before = seg_bytes(&w);
    assert!(before > 0, "state exists before the property");
    let q = w.until_queued(&key, 60);
    assert!(
        q,
        "the inherited dead segment is queued: {:?} {:?} sent={:?} listed={:?}",
        w.v.gc.remote_stats(),
        w.v.gc.condemned(),
        w.fake.sent(),
        key
    );
    w.fake.pump(Policy::Store);
    w.v.step().expect("stage C");
    assert!(!w.bucket.has(&key), "the bucket's copy is deleted");
    assert!(w.fake.unlinked().contains(&dead.raw()), "the unlink ran");
    assert_eq!(
        before - seg_bytes(&w),
        0,
        "a remote-only segment releases no local bytes"
    );
    let roots = [w.tip_seq()];
    w.recount(&roots).assert_clean("a lazy successor");
}

/// 49 S6: the oracle resolves an orphan entry only through a candidate whose
/// segment is present **and** whose footer lists the id at the hinted extent.
/// An index that names a present segment that does not hold the id does not
/// save the entry.
#[test]
fn the_oracle_does_not_accept_an_index_candidate_the_footer_does_not_confirm() {
    use lunix_iface::store::SegmentStore;
    use lunix_testkit::MemIndex;
    let mut w = World::new(1);
    w.write(0, 1);
    w.commit().expect("commit");
    let a = w.hint(0).seg;
    w.write(1, 2);
    w.commit().expect("commit");
    let b = w.hint(1);
    w.publish();
    let roots = [w.tip_seq()];
    let r = w.recount(&roots);
    r.assert_clean("before the loss");
    assert_eq!(r.resolved_by_index, 0, "state exists: no orphan entry yet");
    // `a` is gone from both sides: chunk 0's entry is an orphan entry.
    SegmentStore::delete(&w.v.store, a).expect("local delete");
    assert!(w.bucket.remove(&segment_key(a)), "gone from the bucket");
    let id = w.chunk_id(1);
    // A lying index: it names `b`'s extent (present) for the id of chunk 0.
    let lie = MemIndex::new(w.v.store.mem_ids());
    lie.insert(id, b).expect("insert");
    let report = oracle::recount(&w.v, &w.v.store, &roots, &w.present(), Some(&lie));
    assert!(
        report.missing.contains(&segment_key(a)),
        "the footer of `b` does not list the id of chunk 0: the entry stays unresolved: {report:?}"
    );
}

/// 49 S8: a new host derives its index from the runs of the tip only. The
/// entries the old host dropped when it retired a deleted segment are still in
/// the runs, so the successor's index answers the old copy (the P5 residue the
/// dedup gate refuses).
#[test]
fn a_successor_index_has_the_runs_and_none_of_the_old_hosts_drops() {
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    let x = w.hint(0).seg;
    let id = w.chunk_id(1);
    w.overwrite(2, 6);
    w.publish();
    let key = segment_key(x);
    assert!(
        w.until(30, |w| !w.bucket.has(&key)),
        "state exists: the dead segment was deleted"
    );
    assert!(
        w.v.index.get(&id).expect("get").is_none(),
        "the old host retired it: its index dropped the entry"
    );
    w.publish();
    w.takeover();
    let found = w.v.index.get(&id).expect("get");
    assert_eq!(
        found.map(|c| c.hint.seg),
        Some(x),
        "the successor's index, from the runs, still names the deleted segment"
    );
}

/// The bucket's log of destroyed objects holds a plain DELETE, an applied one
/// whose answer was lost, and a held one at its release, and nothing for a
/// DELETE that destroyed nothing.
#[test]
fn every_way_a_delete_destroys_an_object_is_in_the_applied_log() {
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.publish();
    let keys: Vec<String> = w.bucket.keys().into_iter().take(4).collect();
    assert_eq!(keys.len(), 4, "state exists: four objects");
    assert_eq!(w.bucket.delete(&keys[0]), Deleted::Applied);
    w.bucket.script_delete(Some(&keys[1]), Fault::AppliedThen);
    assert_eq!(w.bucket.delete(&keys[1]), Deleted::Ambiguous);
    w.bucket.script_delete(Some(&keys[2]), Fault::Hold);
    assert_eq!(w.bucket.delete(&keys[2]), Deleted::Ambiguous);
    assert_eq!(
        w.bucket.applied_deletes().len(),
        2,
        "a held one has not landed"
    );
    assert_eq!(w.bucket.release_held(), vec![keys[2].clone()]);
    w.bucket.script_delete(Some(&keys[3]), Fault::Status);
    assert_eq!(w.bucket.delete(&keys[3]), Deleted::Ambiguous);
    assert_eq!(w.bucket.delete(&keys[0]), Deleted::Missing, "already gone");
    assert_eq!(
        w.bucket.applied_deletes(),
        keys[..3].to_vec(),
        "plain, applied-then-lost and released; not the failed or the missing"
    );
}
