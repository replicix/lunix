//! M14 run F2: zombies, takeovers and the oracle (design 15, "Zombies and the
//! model"). Every test runs the real collector with its remote half over the
//! ports of `remote_common`, on a bucket that is a `FaultStore` shared by the
//! owners of one volume. After each scenario the independent oracle recounts
//! what the roots name over the bucket and the local store.

mod remote_common;

use lunix_format::SegId;
use lunix_iface::gc::Collector;
use lunix_iface::index::ChunkIndex;
use remote_common::fault::Fault;
use remote_common::world::World;
use remote_common::{seg_key, Policy};

/// Owner A's tenure: the extent of seed 1 (chunk 0) is overwritten out of
/// every retained FULL, the segment is dead, and its DELETE is sent and held
/// on the wire. Returns the segment and its key. Nothing else of A's runs
/// again.
fn held_delete(w: &mut World) -> (SegId, String) {
    w.write(0, 1);
    w.commit().expect("commit");
    let x = w.hint(0).seg;
    w.overwrite(2, 6);
    w.publish();
    let key = seg_key(x);
    assert!(w.bucket.has(&key), "the dead segment is in the bucket");
    w.bucket.script_delete(Some(&key), Fault::Hold);
    assert!(
        w.until_queued(&key, 12),
        "the dead segment reaches the reaper"
    );
    assert!(w.fake.pump(Policy::Store) >= 1);
    w.v.step().expect("stage C");
    assert_eq!(
        w.bucket.held(),
        vec![key.clone()],
        "the DELETE is on the wire"
    );
    assert!(w.bucket.has(&key), "and has not landed");
    (x, key)
}

/// F5(d) and P5 of the design: a DELETE that lands late, across two takeovers
/// and a returning host, removes nothing a later owner names, because a later
/// owner never names the segment: its index may still answer the old copy, and
/// the dedup gate refuses it.
#[test]
fn held_delete_across_two_takeovers_removes_nothing_named() {
    let mut w = World::new(4);
    let (x, key) = held_delete(&mut w);
    let id = w.chunk_id(1);
    // A host that comes back later has A's index of this moment.
    let stale = w.tip_index.clone();
    let mut roots = Vec::new();

    // Takeover 1.
    let zombie = w.takeover();
    assert_eq!(zombie.token_epoch(), 1);
    let copy =
        w.v.index
            .get(&id)
            .expect("get")
            .expect("the index holds the copy");
    assert_eq!(
        copy.hint.seg, x,
        "the new host's index still answers the old copy"
    );
    // The successor's own marks run first (it vouches what its tip hints) while
    // the DELETE is still in flight: the held segment is not hinted, so it is
    // not vouched (49 S1).
    for _ in 0..3 {
        w.pass();
    }
    assert!(
        w.v.index.get_for_dedup(&id).expect("dedup").is_none(),
        "and the gate refuses it, after the successor's marks too"
    );
    w.write(10, 1);
    w.commit().expect("commit");
    let b = w.hint(10).seg;
    assert_ne!(b, x, "identical content made a new copy");
    assert_eq!(b.epoch(), 2);
    roots.push(w.tip_seq());
    w.publish();

    // Takeover 2: its index answers B's copy, which its tip hints and its mark
    // vouched, so sharing it is allowed; the held segment is still refused.
    w.takeover();
    for _ in 0..3 {
        w.pass();
    }
    let hit = w.v.index.get_for_dedup(&id).expect("dedup");
    assert_eq!(
        hit.map(|h| h.hint.seg),
        Some(b),
        "the vouched copy of the tip is shared"
    );
    w.write(11, 1);
    w.commit().expect("commit");
    let c = w.hint(11).seg;
    assert_eq!(c, b, "the vouched live copy is reused");
    assert_ne!(c, x);
    roots.push(w.tip_seq());
    w.publish();

    // The returning host: A's own index of the old moment, a new epoch.
    w.takeover_with_index(&stale);
    for _ in 0..3 {
        w.pass();
    }
    assert!(
        w.v.index.get_for_dedup(&id).expect("dedup").is_none(),
        "the stale index's copy is the held segment: refused after a mark too"
    );
    w.write(12, 1);
    w.commit().expect("commit");
    let d = w.hint(12).seg;
    assert_eq!(d.epoch(), 4);
    assert_ne!(d, x);
    roots.push(w.tip_seq());
    w.publish();

    assert_eq!(
        w.bucket.held(),
        vec![key.clone()],
        "the DELETE is still on the wire"
    );
    w.recount(&roots)
        .assert_clean("before the late DELETE lands");
    assert_eq!(
        w.bucket.release_held(),
        vec![key],
        "the late DELETE removes the dead segment"
    );
    w.recount(&roots)
        .assert_clean("after the late DELETE landed");
    assert!(w.dedup_misses >= 2 && w.dedup_hits >= 1);
}

/// The F5(d) scenario in both orders: the late DELETE lands before the new
/// owner writes the identical content, or after its commit. The new owner
/// makes a new copy either way, the chain walks clean from its tip, and the
/// bucket still holds that copy.
#[test]
fn zombie_late_delete_lands_after_takeover() {
    for release_first in [false, true] {
        let mut w = World::new(4);
        let (x, key) = held_delete(&mut w);
        let a_tip = w.tip_seq();
        w.takeover();
        if release_first {
            assert_eq!(w.bucket.release_held(), vec![key.clone()]);
        }
        // The successor's marks run between the takeover and its write.
        for _ in 0..3 {
            w.pass();
        }
        assert!(
            w.v.index
                .get_for_dedup(&w.chunk_id(1))
                .expect("dedup")
                .is_none(),
            "release_first={release_first}: not vouched"
        );
        w.write(10, 1);
        w.commit().expect("commit");
        let b = w.hint(10).seg;
        assert_ne!(b, x, "release_first={release_first}: a new copy");
        assert_eq!(b.epoch(), 2);
        w.publish();
        if !release_first {
            assert_eq!(w.bucket.release_held(), vec![key.clone()]);
        }
        let tip = w.tip_seq();
        let walked = remote_common::oracle::chain_walk(&w.v.store, &*w.v.commit_codec, tip, a_tip);
        assert_eq!(
            walked.len() as u64,
            tip.0 - a_tip.0 + 1,
            "the chain is whole"
        );
        // The stand-in for `fsck --bucket` (M15): every commit of the walk is
        // in the bucket, not only in the local store (49 S4).
        for seq in &walked {
            assert!(
                w.bucket.has(&remote_common::oracle::commit_key(*seq)),
                "release_first={release_first}: commit {seq:?} is not in the bucket"
            );
        }
        w.recount(&walked)
            .assert_clean(&format!("release_first={release_first}"));
        assert!(w.bucket.has(&seg_key(b)), "the new copy is in the bucket");
        assert!(!w.bucket.has(&key), "the late DELETE landed");
    }
}

/// Review 40 M2: two hosts can disagree on which copy of an id is live, and
/// only a **hint** is shared. The successor's index answers the old, unhinted
/// copy X (held DELETE in flight) although its tip hints a live copy Y of the
/// same id: the gate tests the copy it was given, so the write makes a new
/// copy and never names X.
#[test]
fn divergent_index_successor_never_references_held_delete() {
    let mut w = World::new(4);
    // Owner A: the content of seed 9 (X), and a chunk that stays live (seed
    // 55).
    w.write(0, 9);
    w.commit().expect("commit");
    let x = w.hint(0).seg;
    w.write(6, 55);
    w.commit().expect("commit");
    let live_a = w.hint(6).seg;
    assert_ne!(live_a, x);
    let divergent = w.tip_index.clone();
    w.publish();
    let id9 = w.chunk_id(9);
    // Owner B: the same content again, in Y (the tip hints it), and then X
    // dies; B's DELETE of X is held.
    w.takeover();
    w.write(3, 9);
    w.commit().expect("commit");
    let y = w.hint(3).seg;
    assert_ne!(y, x);
    w.overwrite(20, 6);
    w.publish();
    let key = seg_key(x);
    w.bucket.script_delete(Some(&key), Fault::Hold);
    assert!(w.until_queued(&key, 12));
    w.fake.pump(Policy::Store);
    w.v.step().expect("stage C");
    assert_eq!(w.bucket.held(), vec![key.clone()]);

    // Owner C: its index prefers the unhinted copy.
    w.takeover_with_index(&divergent);
    let copy = w.v.index.get(&id9).expect("get").expect("an entry");
    assert_eq!(copy.hint.seg, x, "the successor's index answers X");
    w.pass();
    // The first mark of C vouched what the tip hints (A's live segment), and
    // the id of seed 9 is still a miss: its answered copy is not vouched.
    assert!(
        w.v.index
            .get_for_dedup(&w.chunk_id(55))
            .expect("dedup")
            .is_some_and(|h| h.hint.seg == live_a),
        "the mark of this tenure vouched the segment the tip hints"
    );
    assert!(w.v.index.get_for_dedup(&id9).expect("dedup").is_none());
    w.write(5, 9);
    w.commit().expect("commit");
    let z = w.hint(5).seg;
    assert!(z != x && z != y, "a new copy: {z:?}");
    assert_eq!(z.epoch(), 3);
    w.publish();
    let roots = [w.tip_seq()];
    w.recount(&roots)
        .assert_clean("before the held DELETE lands");
    assert_eq!(w.bucket.release_held(), vec![key]);
    w.recount(&roots)
        .assert_clean("after the held DELETE landed");
}

/// Review 40 S1 (G30): the successor adopts the **bucket's** tip, and the
/// predecessor's collector ran for a long time with six unpublished FULLs
/// above it, so that its own retained set no longer names anything the
/// published window names. Only the window pins and the `Unpublished` pins
/// keep those objects; after its work the successor's first mark must run
/// over the window and find every object it names.
#[test]
fn successor_first_mark_runs_after_predecessor_gc_with_unpublished_backlog() {
    let mut w = World::new(4);
    // Old history: a chunk that only the window will still hint (its
    // segment is named by a FULL below the window), then the FULLs of the
    // published window.
    w.write(2, 33);
    w.commit().expect("commit");
    let old_only = w.hint(2).seg;
    w.overwrite(2 + 100, 6);
    w.write(1, 40);
    w.commit().expect("commit");
    w.write(0, 41);
    w.commit().expect("commit");
    w.publish();
    let t = w.tip_seq();
    // The two-level window: it reaches below the local retained set's floor.
    let window = w.window.clone();
    assert!(window.len() >= 3 && window.contains(&t), "{window:?}");
    // Six FULLs that were never published: each overwrites what the window
    // holds, so the local retained set (the last two) names none of it.
    let mut backlog = Vec::new();
    for k in 0..6 {
        w.write(0, 100 + k);
        w.write(1, 200 + k);
        w.write(2, 300 + k);
        w.commit().expect("commit");
        backlog.push(w.tip_seq());
    }
    assert!(w.retained_seqs().iter().all(|s| !window.contains(s)));
    assert!(
        w.bucket.has(&seg_key(old_only)),
        "the segment only the window hints is in the bucket"
    );
    w.set_pins(&backlog, &window);
    // The predecessor's collector runs; the bucket's DELETEs land.
    for _ in 0..14 {
        w.pass();
    }
    let sent = w.fake.sent();
    assert!(!sent.is_empty(), "the predecessor deleted dead objects");
    w.recount(&window)
        .assert_clean("the published window, after the predecessor's passes");
    w.recount(&backlog)
        .assert_clean("the unpublished backlog, after the passes");
    assert!(
        !sent.contains(&seg_key(old_only)),
        "the segment only the window hints was not deleted"
    );
    for s in &sent {
        for root in &window {
            let named = remote_common::oracle::named_by(
                &w.v,
                &remote_common::oracle::full_of(&w.v.store, &*w.v.commit_codec, *root),
            );
            assert!(
                !named.keys.contains(s) && !named.entries.iter().any(|(k, _)| k == s),
                "{s} was deleted and the window names it"
            );
        }
    }
    // The successor adopts the published tip; its first mark runs to the end.
    let zombie = w.takeover_adopting(t);
    assert_eq!(zombie.token_epoch(), 1);
    assert_eq!(w.tip_seq(), t);
    for _ in 0..3 {
        w.pass();
    }
    assert!(w.v.gc.stats().passes >= 1, "the successor completed a mark");
    w.recount(&window)
        .assert_clean("the window, after the successor's passes");
}

/// Design 4 P5 and the residue it names: an entry whose hinted segment is
/// already gone (phase 1 history: the collector deleted `S` because the
/// index's live copy `T` was durable) is read **through the index** on every
/// host. A volume with such an entry in its tip goes through two takeovers;
/// each new host's index is derived from the tip's runs, and its marks and
/// the oracle must resolve the entry to the copy that is still there.
///
/// This drives the index a new host derives from `MemIndex::from_image` (the
/// runs the tip names); the M13 import and warm path that builds it for a
/// real host is driven in `lunix-sync` (`tests/reap_zombie.rs`).
#[test]
fn phase1_history_two_takeovers_orphan_entries_resolve() {
    use lunix_iface::store::SegmentStore;
    let mut w = World::new(4);
    // Phase 1: no remote half yet. Chunk 0's extent is in S; the same content
    // is written again in T (a second copy: the index names T).
    w.v.gc = lunix_gc::Gc::new(std::sync::Arc::new(w.v.store.clone()), w.v.cfg);
    w.v.write(0, 5);
    w.v.commit().expect("commit");
    let s = w.v.hint(0).seg;
    w.v.write(10, 5);
    w.v.commit().expect("commit");
    let t = w.v.hint(10).seg;
    assert_ne!(s, t);
    // Chunk 10 moves on: from now on T's extent is referenced only through
    // chunk 0's stale hint, resolved by the index.
    w.v.write(10, 77);
    w.v.commit().expect("commit");
    // Enough FULLs that the one naming S is no root under any retention rule.
    for seed in 6..10 {
        w.v.write(11, seed);
        w.v.commit().expect("commit");
    }
    let id5 = w.chunk_id(5);
    assert_eq!(
        w.v.index.get(&id5).expect("get").map(|c| c.hint.seg),
        Some(t),
        "the index names the later copy"
    );
    w.v.passes(6).expect("phase 1 passes");
    assert!(
        !SegmentStore::list(&w.v.store)
            .expect("list")
            .iter()
            .any(|x| x.seg == s),
        "phase 1 deleted S"
    );
    assert_eq!(w.hint(0).seg, s, "the tip still hints the gone segment");
    // The volume gets a backend: a half is built, and the first cut of the
    // engine that has one names every run of the manifest (D3), where the
    // phase 1 FULLs of this history named only what each cut added (the
    // rig's phase 1 volume lags the engine: the engine's FULL always names
    // the whole manifest, pinned by lunix-sync reap_zombie.rs,
    // `every_full_names_the_whole_index_manifest`); the tip is published.
    w.restart_gc(std::sync::Arc::new(lunix_gc::config::NoHooks));
    w.write(11, 1_000);
    w.commit().expect("the first cut with a backend");
    w.publish();
    let mut roots = vec![w.tip_seq()];
    let r = w.recount(&roots);
    assert!(
        r.resolved_by_index >= 1,
        "state exists: an orphan entry: {r:?}"
    );
    r.assert_clean("the first owner");
    for pass in 0..3 {
        w.pass();
        assert!(w.v.gc.stats().passes >= 1, "pass {pass} ran");
    }
    // Two takeovers: each new host's index comes from the tip's runs.
    for owner in 2..=3 {
        w.takeover();
        assert_eq!(w.epoch, owner);
        for _ in 0..3 {
            w.pass();
        }
        w.publish();
        roots.push(w.tip_seq());
        let r = w.recount(&roots);
        assert!(r.resolved_by_index >= 1, "owner {owner}: {r:?}");
        r.assert_clean(&format!("owner {owner}"));
        assert!(
            !w.fake.sent().contains(&seg_key(t)),
            "owner {owner}: the copy the orphan entry resolves to was not sent"
        );
        assert!(
            w.bucket.has(&seg_key(t)),
            "owner {owner}: it is in the bucket"
        );
    }
    // An index derived from a run set that lacks T's entry does not resolve:
    // the check has teeth.
    let empty = lunix_testkit::MemIndex::new(w.v.store.mem_ids());
    let bad = oracle_with_index(&w, &roots, &empty);
    assert!(
        !bad.missing.is_empty(),
        "without the entry the orphan entry is named missing"
    );
}

fn oracle_with_index(
    w: &World,
    roots: &[lunix_format::CommitSeq],
    index: &dyn ChunkIndex,
) -> remote_common::oracle::Report {
    remote_common::oracle::recount(
        &w.v,
        &w.v.store,
        roots,
        &w.present(),
        Some(index),
        Some(&w.bucket),
    )
}

/// Design 8, G4 for a returning host (review 40 N6): a host whose rollback
/// floor lies below the commits another tenure's collector deleted must meet a
/// chain that the attach rules (R4: the notice of FZ8, or `ForkUnverifiable`,
/// both decided in `lunix-sync/src/chain/r4.rs` and `tests/chain_r4.rs`) can
/// classify: the walk from the published tip down to the **window floor**
/// reads every commit, and the first commit it cannot read is **below** it.
/// So the collector never leaves a hole at or above the floor (R9), however
/// far the local retained set has moved on, and never a commit that is
/// present and wrong.
#[test]
fn returning_host_floor_below_deleted_commits_is_notice_or_refusal() {
    use lunix_iface::chain::{hash_at_floor, FloorCause, Link};
    use lunix_iface::crypto::CommitCodec;
    use lunix_iface::store::CommitStore;
    use remote_common::oracle::commit_key;
    let mut w = World::new(4);
    w.overwrite(1, 12);
    let codec = w.v.commit_codec.clone();
    let mut bytes = std::collections::BTreeMap::new();
    for c in CommitStore::list(&w.v.store).expect("commits") {
        bytes.insert(c.seq.0, CommitStore::get(&w.v.store, c.seq).expect("bytes"));
    }
    w.publish();
    let tip = w.tip_seq();
    let window = w.window.clone();
    let floor0 = *window.first().expect("a window");
    assert!(
        floor0.0 >= 4,
        "state exists: commits below the window: {window:?}"
    );
    // The returning host's floor: commit 2.
    let host_floor = lunix_format::CommitSeq(2);
    let host_hash = codec.object_hash(&bytes[&2]);
    // The owner goes on without publishing: its local retained set moves far
    // above the published window, and its collector runs for a long time.
    let mut backlog = Vec::new();
    for k in 0..8 {
        w.write(0, 100 + k);
        w.commit().expect("commit");
        backlog.push(w.tip_seq());
    }
    assert!(
        w.v.tip.chain_floor > floor0,
        "the local floor is above the window's"
    );
    // The commit rule alone protects the window's commit objects here: the
    // window pins that keep their maps are left out on purpose.
    w.set_pins(&backlog, &[]);
    for _ in 0..24 {
        w.pass();
    }
    assert!(
        !w.bucket.has(&commit_key(lunix_format::CommitSeq(1))),
        "state exists: the old commits were deleted from the bucket"
    );
    // R9: nothing from the window floor up to the published tip is gone.
    for seq in &window {
        assert!(
            w.bucket.has(&commit_key(*seq)),
            "window commit {seq:?} is gone"
        );
    }
    // The returning host reads what the bucket still has.
    let reader = lunix_testkit::MemStore::new();
    for (seq, b) in &bytes {
        if w.bucket.has(&commit_key(lunix_format::CommitSeq(*seq))) {
            CommitStore::put(&reader, lunix_format::CommitSeq(*seq), b).expect("put");
        }
    }
    let tip_bytes = &bytes[&tip.0];
    let link = Link {
        seq: tip,
        common: *codec.open_commit(tip, tip_bytes).expect("opens").common(),
        hash: codec.object_hash(tip_bytes),
    };
    assert!(
        hash_at_floor(&reader, &*codec, &link, floor0, None).is_ok(),
        "the walk to the window floor is whole"
    );
    match hash_at_floor(&reader, &*codec, &link, host_floor, None) {
        Err(FloorCause::Missing { seq, .. }) => {
            assert!(seq < floor0, "the hole is below the window floor: {seq:?}");
        }
        Err(other) => panic!("a returning host must meet a missing commit, not {other:?}"),
        Ok(h) => panic!("deleted commits cannot be walked: {h:?} {host_hash:?}"),
    }
}
