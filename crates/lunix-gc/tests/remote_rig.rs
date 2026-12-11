//! M14 run F1: the rig's own tests: the fault store, the independent oracle
//! (it must see a missing object and must exempt condemned ids only, O11) and
//! the builder (no lock is left behind).

mod remote_common;

use std::collections::BTreeSet;

use lunix_format::ObjId;
use lunix_iface::index::ChunkIndex;
use lunix_testkit::MemIndex;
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

/// 50 M2: a LIST failure counts when a LIST meets it, not when it is
/// scheduled, and scheduling adds to the failures not met yet.
#[test]
fn a_list_failure_is_counted_when_a_list_meets_it() {
    let s = FaultStore::new();
    s.fail_lists(1);
    s.fail_lists(1);
    assert_eq!(s.pending_list_failures(), 2, "scheduling adds up");
    assert_eq!(s.lists_failed(), 0, "none was met yet");
    assert!(s.list("").is_none());
    assert_eq!(s.lists_failed(), 1);
    assert_eq!(s.pending_list_failures(), 1);
    assert!(s.list("").is_none());
    assert!(s.list("").is_some(), "the scheduled failures are used up");
    assert_eq!((s.lists_failed(), s.pending_list_failures()), (2, 0));
    s.fail_lists(1);
    assert_eq!(
        s.lists_failed(),
        2,
        "scheduled and never met is not counted"
    );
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
    let report = oracle::recount(
        &w.v,
        &w.v.store,
        &roots,
        &w.present(),
        Some(&lie),
        Some(&w.bucket),
    );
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

// ------------------------------------------------------------ review 50 tests

/// A volume whose chunk 0 has lost its segment on both sides: the map's entry
/// for it is an orphan entry. Chunk 1 lives in a segment that is intact.
struct Orphan {
    w: World,
    /// The lost segment.
    lost: ObjId,
    /// The id of chunk 0.
    id: lunix_format::ChunkId,
    /// Where chunk 0's extent was.
    hint: lunix_format::Hint,
    /// The footer of the lost segment (it lists `id` at `hint`).
    footer: lunix_format::segment::FooterBody,
}

fn orphan_world() -> Orphan {
    use lunix_iface::store::SegmentStore;
    let mut w = World::new(1);
    w.write(0, 1);
    w.commit().expect("commit");
    let hint = w.hint(0);
    w.write(1, 2);
    w.commit().expect("commit");
    w.publish();
    let lost = hint.seg;
    let footer = w
        .bucket
        .footer_of(&segment_key(lost))
        .expect("state exists: the bucket model has the footer");
    assert!(
        footer.entries.iter().any(|e| e.off == hint.off),
        "state exists: the footer lists the extent"
    );
    SegmentStore::delete(&w.v.store, lost).expect("local delete");
    assert!(w.bucket.remove(&segment_key(lost)), "gone from the bucket");
    let id = w.chunk_id(1);
    Orphan {
        w,
        lost,
        id,
        hint,
        footer,
    }
}

impl Orphan {
    /// A copy of the lost segment in the bucket only, under a new id, with the
    /// footer `footer`: the hint of the copy.
    fn copy_in_bucket(&self, footer: lunix_format::segment::FooterBody) -> lunix_format::Hint {
        let seg = ObjId::new(1, 9_999).expect("id");
        let mut footer = footer;
        footer.object_id = seg;
        self.w.bucket.put_segment(&segment_key(seg), 1, footer);
        lunix_format::Hint { seg, ..self.hint }
    }

    fn report_with(&self, index: &dyn ChunkIndex) -> remote_common::oracle::Report {
        let w = &self.w;
        oracle::recount(
            &w.v,
            &w.v.store,
            &[w.tip_seq()],
            &w.present(),
            Some(index),
            Some(&w.bucket),
        )
    }
}

/// 50 M1: a key sent again after a `Status` is one decision and a resend.
#[test]
fn a_resent_key_is_one_decision() {
    use remote_common::gate::Sent;
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    let dead = w.hint(0).seg;
    w.overwrite(2, 6);
    w.publish();
    let key = segment_key(dead);
    assert!(
        w.bucket.has(&key),
        "state exists: the dead segment is in the bucket"
    );
    w.bucket.script_delete(Some(&key), Fault::Status);
    let twice = |w: &World| w.fake.sent().iter().filter(|k| **k == key).count() >= 2;
    assert!(
        w.until(80, twice),
        "the key was sent again: {:?}",
        w.fake.sent()
    );
    let mut sent = Sent::default();
    let new = sent.settle(&w);
    let total = w.fake.sent().len() as u64;
    let distinct = w.fake.sent().into_iter().collect::<BTreeSet<_>>().len() as u64;
    assert_eq!(new, distinct, "one decision per distinct key");
    assert!(sent.resends >= 1, "the second send of the key is a resend");
    assert_eq!(new + sent.resends, total, "every send is one or the other");
    assert_eq!(sent.settle(&w), 0, "nothing new was sent");
}

/// 50 M3: a held DELETE that lands on a named key at the end of a cell is a
/// live deletion the cell reports, and nothing is left on the wire.
#[test]
fn a_held_delete_of_a_named_key_lands_at_the_end_and_is_seen() {
    use remote_common::gate::{drain_held, Cell};
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.publish();
    let key = segment_key(w.hint(0).seg);
    w.bucket.script_delete(Some(&key), Fault::Hold);
    assert_eq!(w.bucket.delete(&key), Deleted::Ambiguous);
    assert_eq!(
        w.bucket.held(),
        vec![key.clone()],
        "state exists: it is held"
    );
    assert!(w.bucket.has(&key), "a held DELETE has not landed");
    let mut cell = Cell::default();
    let mut applied_seen = 0usize;
    let landed = drain_held(&mut cell, &w, &mut applied_seen, &Default::default(), 1);
    assert_eq!(landed, vec![key.clone()]);
    assert!(w.bucket.held().is_empty(), "nothing is left on the wire");
    assert!(
        cell.live_deletions > 0,
        "the landed DELETE of a named key is seen"
    );
    assert!(cell.failure.is_some());
}

/// 50 S6: the applied-DELETE check runs inside `check`, which the gate calls:
/// an applied DELETE of a named key with a local copy left fails the cell.
#[test]
fn check_fails_a_cell_on_an_applied_delete_of_a_named_key() {
    use remote_common::gate::{check, roots_of, Cell};
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.publish();
    let key = segment_key(w.hint(0).seg);
    w.bucket.script_delete(Some(&key), Fault::AppliedThen);
    w.bucket.delete(&key);
    let report = w.recount(&roots_of(&w));
    assert!(
        report.missing.is_empty(),
        "the local copy survives: {report:?}"
    );
    let mut cell = Cell::default();
    let mut applied_seen = 0usize;
    check(
        &mut cell,
        &w,
        &report,
        &mut applied_seen,
        &Default::default(),
        1,
    );
    assert!(cell.live_deletions > 0, "{cell:?}");
    assert!(cell.failure.as_deref().is_some_and(|f| f.contains(&key)));
    assert_eq!(applied_seen, 1, "the log was consumed");
}

/// 50 M4: the oracle's index holds the runs the roots name, not every run the
/// collector's index persisted. A candidate that only a run no root names
/// holds does not save an orphan entry; once a FULL names the run, it does.
#[test]
fn the_oracle_index_is_built_from_the_runs_the_roots_name() {
    let mut o = orphan_world();
    let copy = o.copy_in_bucket(o.footer.clone());
    // The collector's index learns the copy and persists it after the tip's
    // FULL: no root names that run.
    o.w.v.index.insert(o.id, copy).expect("insert");
    let runs =
        o.w.v
            .index
            .persist(ObjId::new(1, 10_000).expect("id"))
            .expect("persist");
    assert_eq!(runs.len(), 1, "state exists: one new run");
    let run = runs[0];
    o.w.bucket.put(&oracle::run_key(run.id), run.size_bytes);
    let roots = [o.w.tip_seq()];
    let r = o.w.recount(&roots);
    assert_eq!(r.resolved_by_index, 0, "no root names the run: {r:?}");
    assert!(
        r.missing.contains(&segment_key(o.lost)),
        "the orphan entry is not saved by a run no root names: {r:?}"
    );
    // The next cut names the run: now the oracle's index holds it.
    o.w.write(2, 3);
    o.w.commit().expect("commit");
    assert!(o.w.v.tip.index_packs.contains(&run.id), "state exists");
    let roots = [o.w.tip_seq()];
    let r = o.w.recount(&roots);
    assert_eq!(r.resolved_by_index, 1, "the named run resolves it: {r:?}");
    assert!(r.missing.is_empty(), "{r:?}");
}

/// 50 M5: a candidate whose segment the local store does not hold is judged
/// by the footer the bucket model has for it; a footer that does not list the
/// id leaves the entry unresolved (it used to count as confirmed).
#[test]
fn a_bucket_only_candidate_is_judged_by_the_footer_of_the_bucket() {
    let o = orphan_world();
    let key = segment_key(o.lost);
    // The copy's footer lists the id at the hint: resolved.
    let good = o.copy_in_bucket(o.footer.clone());
    let lie = MemIndex::new(o.w.v.store.mem_ids());
    lie.insert(o.id, good).expect("insert");
    let r = o.report_with(&lie);
    assert_eq!(
        r.resolved_by_index, 1,
        "the bucket's footer confirms it: {r:?}"
    );
    assert!(r.errors.is_empty() && r.missing.is_empty(), "{r:?}");
    // The copy's footer lists other ids: it does not list this one.
    let mut other = o.footer.clone();
    for e in &mut other.entries {
        e.chunk_id = lunix_format::ChunkId([0xee; 32]);
    }
    let bad = o.copy_in_bucket(other);
    let r = o.report_with(&lie);
    assert!(
        r.missing.contains(&key),
        "the footer does not list the id: {r:?}"
    );
    // The bucket holds the copy but has no footer for it: not confirmed.
    assert!(o.w.bucket.remove(&segment_key(bad.seg)), "state exists");
    o.w.bucket.put(&segment_key(bad.seg), 1);
    let r = o.report_with(&lie);
    assert!(
        r.missing.contains(&key),
        "no footer, no confirmation: {r:?}"
    );
}

/// 50 M5: a footer read that fails for any reason but "not found" is a
/// failure of the oracle, never a confirmed copy.
#[test]
fn a_footer_read_error_is_an_oracle_failure_not_a_confirmation() {
    use lunix_testkit::Fault as StoreFault;
    let o = orphan_world();
    // The candidate is the local, intact segment of chunk 1, named for the id
    // of chunk 0 (so the footer decides).
    let b = o.w.hint(1);
    let lie = MemIndex::new(o.w.v.store.mem_ids());
    lie.insert(o.id, b).expect("insert");
    o.w.v
        .store
        .faults()
        .arm("segment.footer", 1, StoreFault::Io);
    let r = o.report_with(&lie);
    assert_eq!(r.errors.len(), 1, "the read error is reported: {r:?}");
    assert!(
        r.missing.contains(&segment_key(o.lost)),
        "and it confirms nothing: {r:?}"
    );
    assert_eq!(r.resolved_by_index, 0);
}

/// 50 S5: a FULL names the runs the index holds at the cut; a run the index
/// has deleted is not named.
#[test]
fn a_full_does_not_name_a_run_the_index_dropped() {
    let mut w = World::new(4);
    for seed in 1..=3 {
        w.write(seed, seed);
        w.commit().expect("commit");
    }
    let named = w.v.tip.index_packs.clone();
    assert!(!named.is_empty(), "state exists: the tip names runs");
    let victim = w.v.index.runs().expect("runs")[0];
    assert!(named.contains(&victim.id));
    w.v.index.delete_run(victim).expect("delete the run");
    w.write(9, 9);
    w.commit().expect("commit");
    assert!(
        !w.v.tip.index_packs.contains(&victim.id),
        "the tip names a deleted run: {:?}",
        w.v.tip.index_packs
    );
}

/// 50 S4: a run the world has no size for is a failure of the rig, not 0.
#[test]
#[should_panic(expected = "does not know the size of the run")]
fn an_unknown_run_size_is_not_zero() {
    let _ = World::new(4).run_size("index/00000000000000ff");
}

/// 50 N5: the Encrypted rig volume is real: the extents it stores do not hold
/// the plaintext, and those of the two other modes do.
#[test]
fn the_rig_stores_ciphertext_in_encrypted_mode_only() {
    use lunix_format::CryptoMode;
    use lunix_iface::store::SegmentStore;
    use remote_common::common::{data_of_sized, Shape, CHUNK};
    for mode in [
        CryptoMode::Plain,
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
    ] {
        let shape = Shape { chunk: CHUNK, mode };
        let mut w = World::shaped(4, shape);
        w.write(0, 7);
        w.commit().expect("commit");
        let mut stored = Vec::new();
        SegmentStore::read_extent(&w.v.store, &w.hint(0), &mut stored).expect("the extent");
        let plain = data_of_sized(7, CHUNK);
        let holds_plaintext = stored.windows(64).any(|win| win == &plain[..64]);
        assert_eq!(
            holds_plaintext,
            mode != CryptoMode::Encrypted,
            "{mode:?}: the stored extent has the plaintext: {holds_plaintext}"
        );
    }
}

/// 50 N2: the vouch double answers the whole trait as the index it wraps: a
/// lazy index is `Lazy` through it, with its pending runs (the trait's
/// defaults say `Complete` and none).
#[test]
fn the_vouch_double_answers_like_the_index_it_wraps() {
    use lunix_iface::index::IndexMode;
    use remote_common::index_double::VouchBlind;
    let w = World::new(4);
    let inner = std::sync::Arc::new(MemIndex::new(w.v.store.mem_ids()));
    let run = ObjId::new(1, 7).expect("id");
    inner.replace_pending(&[run], &[]).expect("a lazy index");
    let double = VouchBlind::new(inner.clone(), 9);
    assert_eq!(inner.mode(), IndexMode::Lazy, "state exists");
    assert_eq!(double.mode(), IndexMode::Lazy);
    assert_eq!(double.pending_runs().expect("pending"), vec![run]);
    assert_eq!(double.lost_state(), inner.lost_state());
}

/// 50 S5: a successor's index holds the runs the tip FULL names and no run
/// the old owner persisted after that FULL.
#[test]
fn a_successor_index_has_exactly_the_runs_the_tip_names() {
    let mut w = World::new(4);
    for seed in 1..=3 {
        w.write(seed, seed);
        w.commit().expect("commit");
    }
    let held: Vec<_> =
        w.v.index
            .runs()
            .expect("runs")
            .iter()
            .map(|r| r.id)
            .collect();
    let named = w.v.tip.index_packs.clone();
    assert!(
        held.len() > named.len(),
        "state exists: the last cut persisted a run its FULL does not name: {held:?} {named:?}"
    );
    w.publish();
    w.takeover();
    let successor: Vec<_> =
        w.v.index
            .runs()
            .expect("runs")
            .iter()
            .map(|r| r.id)
            .collect();
    assert_eq!(successor, named, "the runs of the tip, and no others");
}

/// 51 N2: a root commit gone from the local store but held by the bucket is
/// not reported missing (the oracle cannot walk the bucket's copy): it is an
/// oracle error. Gone from both sides, it is missing.
#[test]
fn a_root_commit_gone_locally_is_missing_only_if_the_bucket_lacks_it() {
    use lunix_iface::store::CommitStore;
    let mut w = World::new(4);
    for seed in 1..=3 {
        w.write(seed, seed);
        w.commit().expect("commit");
    }
    w.publish();
    let tip = w.tip_seq();
    let old = *w
        .retained_seqs()
        .iter()
        .find(|s| **s < tip)
        .expect("state exists: an older FULL");
    let key = oracle::commit_key(old);
    assert!(w.bucket.has(&key), "state exists: the bucket holds it");
    CommitStore::delete(&w.v.store, old, tip).expect("local delete");
    let r = w.recount(&[old]);
    assert!(r.missing.is_empty(), "the bucket holds it: {r:?}");
    assert!(
        r.errors.iter().any(|e| e.contains("held by the bucket")),
        "{r:?}"
    );
    assert!(w.bucket.remove(&key));
    let r = w.recount(&[old]);
    assert_eq!(r.missing, vec![key], "{r:?}");
}

/// 51 S2: the rig's own helpers never LIST: a scheduled failure is met by the
/// collector's port only, so `lists_failed` counts the collector's LISTs.
#[test]
fn the_rigs_helpers_do_not_list() {
    let mut w = World::new(4);
    w.bucket.fail_lists(1);
    for seed in 1..=2 {
        w.write(seed, seed);
        w.commit().expect("commit");
        w.publish();
    }
    let roots = [w.tip_seq()];
    w.recount(&roots).assert_clean("the volume");
    let _ = w.present();
    assert_eq!(w.bucket.lists(), 0, "a helper LISTed");
    assert_eq!(w.bucket.pending_list_failures(), 1);
}

/// 51 N1: a `Sent` over a fake that was swapped without `rebase` is a rig
/// failure, not a silent zero.
#[test]
#[should_panic(expected = "swapped without rebase")]
fn a_swapped_fake_without_rebase_fails_the_settle() {
    use remote_common::gate::Sent;
    let mut w = World::new(4);
    w.write(0, 1);
    w.commit().expect("commit");
    w.overwrite(2, 6);
    w.publish();
    assert!(w.until(80, |w| !w.fake.sent().is_empty()), "state exists");
    let mut sent = Sent::default();
    assert!(sent.settle(&w) >= 1);
    let _old = w.takeover();
    let _ = sent.settle(&w);
}
