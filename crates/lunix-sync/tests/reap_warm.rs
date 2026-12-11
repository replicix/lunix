//! M14 run F2, item 4 of review 49: what the real `LsmIndex` gives a mark.
//!
//! * `two_warms_of_one_tip_derive_the_same_index`: two hosts import the same
//!   bucket one after the other (two takeovers), warm their own real
//!   `LsmIndex` from the runs and the footers of the window, and end with the
//!   same index in which every window id resolves by the prefix of its id.
//!   The fixture has no map, so no entry here has a gone segment.
//! * `a_real_mark_over_a_real_lsm_index_keeps_the_copy_an_orphan_entry_names`:
//!   a phase 1 history (the real collector deleted `S`, and `T` is referenced
//!   only through chunk 0's stale hint) marked by the real collector over a
//!   real `LsmIndex` (filled through its own API, persisted and reopened).
//!   The collector is the phase 1 one (`Gc::new`, no remote half), so this is
//!   the stale-hint resolution of the mark, not the half's mark. An orphan
//!   entry comes from the phase 1 compaction path: S is compacted into T with
//!   `retain_last` of 3 or more, the tip is rehinted to T, an older retained
//!   FULL still hints S, the tip overwrites the chunk, and the mark deletes S.
//!   The history here makes the same state with the rig's `Vol`; the join of
//!   the real compaction, the M13 import, the warm and the half's mark is the
//!   M16 gate of review 49 item 4, and this test stands in for it until then.
//! * `an_index_that_cannot_answer_a_prefix_fails_the_mark_and_loses_nothing`:
//!   the same state over an index opened with `IdLen::Zero` (a wiring fault:
//!   `Unsupported` for every prefix). The mark fails closed (review 50): `T`
//!   stays listed and is never condemned.

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "../../lunix-gc/tests/common/mod.rs"]
mod gcvol;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/warm.rs"]
mod warm;

use std::sync::Arc;

use lunix_format::{ChunkId, CryptoMode, IdPrefix};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_sync::import::{NoWarmPoints, WarmPhase, Warmer};
use policy::CHUNKS;
use warm::*;

/// One host's takeover: import, then warm to the end.
fn warmed_host(mode: CryptoMode, chunk: u32) -> (Fixture, Arc<lunix_index::LsmIndex>) {
    let fx = Fixture::new(mode, chunk);
    let ix = fx.open_index();
    assert_eq!(ix.mode(), IndexMode::Lazy, "an imported index starts lazy");
    let w = Warmer::start(fx.deps(ix.clone(), Arc::new(NoWarmPoints))).expect("start");
    settle(&w, ended);
    let s = w.wait();
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert_eq!(ix.mode(), IndexMode::Complete, "the warm finished");
    (fx, ix)
}

#[test]
fn two_warms_of_one_tip_derive_the_same_index() {
    for mode in [
        CryptoMode::Plain,
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
    ] {
        let chunk = CHUNKS[0];
        let hosts = [warmed_host(mode, chunk), warmed_host(mode, chunk)];
        let id_len = hosts[0].0.w.desc.id_len;
        let want = sorted(expected_entries());
        assert!(want.len() >= 8, "state exists before the property");
        for (n, (_fx, ix)) in hosts.iter().enumerate() {
            assert_eq!(entries(&**ix), want, "{mode:?} host {n}: the whole window");
            for (id, hint) in &want {
                // The prefix of an id finds the copy the index holds.
                let found = ix
                    .get_by_prefix(&IdPrefix::of(id, id_len))
                    .expect("prefix lookup");
                assert!(
                    found.iter().any(|c| c.id == *id && c.hint == *hint),
                    "{mode:?} host {n}: {id:?} does not resolve to {hint:?}: {found:?}"
                );
            }
        }
        assert_eq!(
            entries(&*hosts[0].1),
            entries(&*hosts[1].1),
            "{mode:?}: the two takeovers derive the same index"
        );
    }
}

fn listed(v: &gcvol::Vol) -> Vec<lunix_format::SegId> {
    lunix_iface::store::SegmentStore::list(&v.store)
        .expect("list")
        .into_iter()
        .map(|x| x.seg)
        .collect()
}

/// A phase 1 history with an orphan entry: `S` is gone, `T` holds the last
/// copy of chunk 0's content and is live through the index only, and the tip
/// still hints `S` for chunk 0. Returns the volume, `S`, `T` and the id.
fn orphan_entry_history() -> (
    gcvol::Vol,
    lunix_format::SegId,
    lunix_format::SegId,
    ChunkId,
) {
    use gcvol::Vol;
    let mut v = Vol::new(4);
    v.write(0, 5);
    v.commit().expect("commit");
    let s = v.hint(0).seg;
    v.write(10, 5);
    v.commit().expect("commit");
    let t = v.hint(10).seg;
    v.write(10, 77);
    v.commit().expect("commit");
    for seed in 6..10 {
        v.write(11, seed);
        v.commit().expect("commit");
    }
    v.passes(6).expect("phase 1 passes");
    assert!(!listed(&v).contains(&s), "phase 1 deleted S");
    assert!(listed(&v).contains(&t), "state exists: T is there");
    assert_eq!(v.hint(0).seg, s, "the tip still hints the gone segment");
    let id5 = v.id_of(5);
    (v, s, t, id5)
}

/// A real `LsmIndex` of `id_len` with the volume's entries, through its own
/// API, persisted and reopened.
fn real_index(
    v: &gcvol::Vol,
    id_len: lunix_format::IdLen,
) -> (tempfile::TempDir, lunix_index::LsmIndex) {
    let dir = tempfile::tempdir().expect("dir");
    let mut entries = Vec::new();
    v.index
        .iter_entries(&mut |c| entries.push((c.id, c.hint)))
        .expect("entries");
    assert!(!entries.is_empty());
    let upto = entries.iter().map(|(_, h)| h.seg).max().expect("a segment");
    {
        let ix = lunix_index::LsmIndex::open(dir.path(), v.store.mem_ids(), id_len).expect("open");
        for (id, h) in &entries {
            ix.insert(*id, *h).expect("insert");
        }
        ix.persist(upto).expect("persist");
    }
    let ix = lunix_index::LsmIndex::open(dir.path(), v.store.mem_ids(), id_len).expect("reopen");
    (dir, ix)
}

/// The phase 1 collector's passes over `ix`: up to six rounds of steps. Returns
/// the collector and the first error, if any.
fn mark_over(
    v: &mut gcvol::Vol,
    ix: &lunix_index::LsmIndex,
) -> (lunix_gc::Gc, lunix_iface::Result<()>) {
    use gcvol::GRACE;
    use lunix_gc::Gc;
    use lunix_iface::gc::{Collector, GcBudget, GcState, GcView, TipInfo};
    let mut gc = Gc::new(std::sync::Arc::new(v.store.clone()), v.cfg);
    let budget = GcBudget {
        max_duration: std::time::Duration::from_millis(50),
        max_bytes: 4 << 20,
    };
    let high = v
        .retained
        .iter()
        .filter_map(|c| match c {
            lunix_format::commit::Commit::Full(f) => Some(f),
            _ => None,
        })
        .flat_map(|f| {
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(&f.index_packs)
                .chain(f.map_root.pack.iter())
                .map(|i| i.raw())
                .collect::<Vec<_>>()
        })
        .max()
        .unwrap_or(0);
    for _ in 0..6 {
        for _ in 0..20_000 {
            let view = GcView {
                retained: &v.retained,
                tip: TipInfo {
                    commit_seq: v.tip.common.commit_seq,
                    map_root: v.tip.map_root,
                    chain_floor: v.tip.chain_floor,
                    high_water_mark: high,
                    newest_config: None,
                },
                pins: &v.store,
                map: &*v.map,
                index: ix,
                segments: &v.store,
                packs: &v.store,
                commits: &v.store,
                commit_codec: &*v.commit_codec,
                extents: &*v.codec,
                state: &v.store,
                space: &*v.space,
                clock: &*v.clock,
                params: v.params(),
            };
            let p = match gc.step(&view, budget) {
                Ok(p) => p,
                Err(e) => return (gc, Err(e)),
            };
            if p.done || p.state == GcState::Idle {
                break;
            }
            v.clock.advance(if p.state == GcState::Grace {
                GRACE
            } else {
                std::time::Duration::from_secs(5)
            });
        }
        v.clock.advance(GRACE * 2);
    }
    (gc, Ok(()))
}

/// The collector marks a volume whose tip hints a segment the phase 1
/// collector deleted, with a real `LsmIndex` as the index: the extent of `T` is
/// live through the index only, so a mark that did not resolve the stale hint
/// would condemn it and the delete would lose chunk 0.
#[test]
fn a_real_mark_over_a_real_lsm_index_keeps_the_copy_an_orphan_entry_names() {
    use lunix_format::IdLen;
    use lunix_gc::condemned::ObjectRef;
    use lunix_iface::gc::Collector;
    use lunix_iface::map::ChunkNo;
    use lunix_iface::store::SegmentStore;
    let (mut v, _s, t, id5) = orphan_entry_history();
    let want = v.hint(0);
    let (_dir, ix) = real_index(&v, IdLen::Sixteen);
    assert_eq!(
        ix.get(&id5).expect("get").map(|c| c.hint.seg),
        Some(t),
        "the real index names the later copy"
    );
    let (gc, res) = mark_over(&mut v, &ix);
    res.expect("a mark over the real index");
    assert!(gc.stats().passes >= 1, "a pass completed");
    assert!(listed(&v).contains(&t), "T is kept");
    assert!(
        !gc.condemned().contains(&ObjectRef::Segment(t)),
        "and never condemned"
    );
    // Chunk 0 reads back: its hint is gone, the index names the copy.
    let entry = v.map.get(ChunkNo(0)).expect("get").expect("populated");
    let cands = ix.get_by_prefix(&entry.prefix).expect("prefix");
    let copy = cands.iter().find(|c| c.id == id5).expect("the copy");
    let mut out = Vec::new();
    SegmentStore::read_extent(&v.store, &copy.hint, &mut out).expect("the extent reads");
    assert_eq!(copy.hint.seg, t);
    assert_ne!(copy.hint.seg, want.seg);
}

/// The wiring fault of review 50: the index was opened with another `id_len`
/// than the volume's, so every prefix lookup is `Unsupported`. The mark must
/// fail (as `Corrupt`, which the engine does not drop) and never condemn `T`,
/// the last copy of chunk 0: before the fix the answer read as "no
/// candidates", `T` had no live extent and was deleted after its grace.
#[test]
fn an_index_that_cannot_answer_a_prefix_fails_the_mark_and_loses_nothing() {
    use lunix_format::IdLen;
    use lunix_gc::condemned::ObjectRef;
    use lunix_iface::ErrorKind;
    let (mut v, s, t, _id5) = orphan_entry_history();
    let (_dir, ix) = real_index(&v, IdLen::Zero);
    let probe = IdPrefix::of(&v.id_of(5), IdLen::Sixteen);
    assert_eq!(
        ix.get_by_prefix(&probe).expect_err("unsupported").kind(),
        ErrorKind::Unsupported,
        "state exists: the index cannot answer a prefix"
    );
    assert!(!listed(&v).contains(&s), "S is gone");
    assert!(listed(&v).contains(&t), "T is listed");
    assert_eq!(v.hint(0).seg, s, "chunk 0 hints S");
    let (gc, res) = mark_over(&mut v, &ix);
    let err = res.expect_err("the mark must not pass over an index that cannot resolve a prefix");
    assert_eq!(err.kind(), ErrorKind::Corrupt, "{err}");
    assert!(
        err.to_string().contains("prefix lookup unsupported"),
        "{err}"
    );
    assert!(listed(&v).contains(&t), "T stays listed");
    assert!(
        !gc.condemned().contains(&ObjectRef::Segment(t)),
        "and is never condemned"
    );
}
