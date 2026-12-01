//! B2: the mark resolves map entries against the index in sorted batches
//! (`ChunkIndex::get_many`). The batch size, where the flush happens and what
//! a cut does between filling and flushing must not change what the mark
//! finds, and the cross-check against `get` must bite in both directions (a
//! missing answer, a wrong older one). Every `Sim` mark runs the cross-check
//! against a real `LsmIndex` (see `sim::Shadowed`).

use std::collections::BTreeSet;

use lunix_format::IdLen;
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::SegmentStore;

use super::sim::{Sim, SimCfg, Tamper};
use crate::config::GcConfig;
use crate::mark::{Liveness, Mark};

const CS: u32 = 16 << 10;

/// A volume with dead, live, duplicated (deduplicated) and overwritten chunks.
fn volume() -> Sim {
    let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
    cfg.chunk_count = 64;
    let mut s = Sim::new(cfg);
    for i in 0..24 {
        s.write(i, 100 + i);
    }
    s.commit().unwrap();
    // The same content under three chunk numbers (one id, three entries).
    for ci in [30, 31, 32] {
        s.write(ci, 777);
    }
    s.commit().unwrap();
    for i in 0..12 {
        s.write(i, 500 + i);
    }
    s.commit().unwrap();
    for _ in 0..4 {
        s.commit().unwrap();
    }
    s
}

/// The fields of a `Liveness` that the delete rule reads, comparable.
fn essence(l: &Liveness) -> String {
    format!(
        "{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{} {}",
        l.live,
        l.seg_live,
        l.deps,
        l.orphan_deps,
        l.orphan_holds,
        l.unindexed,
        l.live_packs,
        l.unresolved,
        l.live_count
    )
}

fn mark_with(s: &Sim, batch: usize) -> Liveness {
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = batch;
    cfg.index_cross_check = true;
    s.with_view(|v| crate::liveness(v, cfg)).expect("mark")
}

#[test]
fn every_batch_size_finds_what_the_per_entry_path_finds() {
    let s = volume();
    let base = mark_with(&s, 0);
    assert!(base.live_count > 20, "a volume with live extents");
    for batch in [1, 2, 7, 64, 1 << 20, GcConfig::default().resolve_batch] {
        let l = mark_with(&s, batch);
        assert_eq!(essence(&l), essence(&base), "resolve_batch {batch}");
        assert_eq!(l.costs.index_mismatch, 0);
        assert!(l.costs.index_batches >= 1, "batched: {:?}", l.costs);
    }
    // A bound that is never reached: only the flush before `Finish` runs.
    let one = mark_with(&s, 1 << 20);
    assert_eq!(one.costs.index_batches, 1, "one flush at the end");
    // The deduplicated id is asked for once per batch, not once per entry.
    assert!(one.costs.index_ids < one.costs.entries);
}

/// `liveness()` (`Mark::run`), the unit-by-unit mark of the collector and the
/// dry run flush alike.
#[test]
fn run_and_stepped_marks_flush_alike() {
    let s = volume();
    let mut cfg = s.cfg.gc;
    cfg.resolve_batch = 7;
    cfg.index_cross_check = true;
    let run = s.with_view(|v| crate::liveness(v, cfg)).expect("run");
    let mut m = Mark::new(cfg, u64::MAX, BTreeSet::new());
    s.with_view(|v| while !m.unit(v).expect("unit") {});
    let stepped = m.into_liveness();
    assert_eq!(essence(&stepped), essence(&run));
    assert_eq!(stepped.costs.index_mismatch, 0);
}

/// A cut that gives an id a new copy between the filling and the flush (a
/// compaction relocation): the entries filled before it get the answer of the
/// flush instant, the same `Liveness` a per-entry mark run at that instant
/// finds.
#[test]
fn a_relocation_between_fill_and_flush_gives_the_flush_instant_answer() {
    let s = volume();
    let mut cfg = s.cfg.gc;
    cfg.resolve_batch = 1 << 20;
    cfg.index_cross_check = true;
    let mut m = Mark::new(cfg, u64::MAX, BTreeSet::new());
    // Units until entries are pending and the mark has not flushed.
    let mut guard = 0;
    while m.pending_len() == 0 {
        assert!(
            !s.with_view(|v| m.unit(v)).expect("unit"),
            "mark ended early"
        );
        guard += 1;
        assert!(guard < 10_000);
    }
    // Relocate the only extent of the segment of chunks 30 to 32 (one id):
    // a new copy in a new segment, so `deps` records the old segment's
    // dependency on it (a segment with another live extent needs none).
    let e = s
        .map
        .get(lunix_iface::map::ChunkNo(30))
        .unwrap()
        .expect("populated");
    let old = lunix_iface::map::entry_hint(&e);
    let id = s
        .index
        .get_by_prefix(&e.prefix)
        .unwrap()
        .into_iter()
        .find(|c| c.hint == old)
        .expect("indexed")
        .id;
    let mut bytes = Vec::new();
    s.store.read_extent(&old, &mut bytes).unwrap();
    let mut w = s.store.open_segment().unwrap();
    let new = w.append_extent(&id, None, &bytes).unwrap();
    w.seal(None).unwrap();
    assert!(s.index.relocate(&id, &old, &new).unwrap());
    // The rest of the mark, then the per-entry mark at the same instant.
    s.with_view(|v| while !m.unit(v).expect("unit") {});
    let batched = m.into_liveness();
    let per_entry = mark_with(&s, 0);
    assert_eq!(essence(&batched), essence(&per_entry));
    assert!(
        per_entry.deps.values().any(|d| d.contains(&new.seg)),
        "the relocation is visible in `deps`: the scenario means something"
    );
}

/// The cross-check bites: a missing answer and a wrong older one fail the mark
/// and are counted; an untampered mark does not.
#[test]
fn the_cross_check_fails_the_mark_on_a_missing_or_a_wrong_answer() {
    let s = volume();
    let mut cfg = s.cfg.gc;
    cfg.resolve_batch = 7;
    cfg.index_cross_check = true;
    for t in [Tamper::Missing, Tamper::Older] {
        s.tamper.set(t);
        let r = s.with_view(|v| crate::liveness(v, cfg));
        assert!(r.is_err(), "{t:?} passed the cross-check");
    }
    s.tamper.set(Tamper::None);
    assert!(s.with_view(|v| crate::liveness(v, cfg)).is_ok());
    // Without the cross-check the same tampering goes unseen: the check is
    // what finds it.
    cfg.index_cross_check = false;
    s.tamper.set(Tamper::Missing);
    let l = s.with_view(|v| crate::liveness(v, cfg)).expect("unchecked");
    s.tamper.set(Tamper::None);
    let clean = s.with_view(|v| crate::liveness(v, cfg)).expect("clean");
    assert_ne!(
        essence(&l),
        essence(&clean),
        "a missing answer changes the liveness (`unindexed`): why the check exists"
    );
}

/// The mismatches of a mark that fails on them reach `gc --status`: the mark
/// is dropped with its costs, so the totals are fed where it fails (B2 review
/// M1: the counter could never be non-zero).
#[test]
fn a_failed_cross_check_reaches_the_status_totals() {
    let mut s = volume();
    assert_eq!(s.gc.status().mark.total.index_mismatch, 0);
    s.tamper.set(Tamper::Missing);
    let mut failed = false;
    for _ in 0..100_000 {
        match s.step() {
            Err(_) => {
                failed = true;
                break;
            }
            Ok(p) if p.done => break,
            Ok(_) => {}
        }
    }
    assert!(failed, "the tampered mark failed");
    assert!(
        s.gc.status().mark.total.index_mismatch > 0,
        "the failed mark's mismatches are in the status: {:?}",
        s.gc.status().mark.total
    );
}
