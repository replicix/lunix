//! The stale pass: map entries whose hint points at a deleted segment are
//! resolved by prefix, `get_by_prefixes` once per slice instead of one
//! `get_by_prefix` per entry. The decisions must be those of the per-entry
//! path (`resolve_batch` 0), over relocated copies, duplicate copies, ids that
//! share a prefix and hints that resolve to nothing; every mark here runs the
//! cross-check of `get_by_prefixes` against `get_by_prefix`.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use lunix_format::{ChunkId, Hint, SegId};
use lunix_iface::index::ChunkIndex;
use lunix_iface::map::{entry_hint, ChunkNo};
use lunix_iface::store::SegmentStore;

use super::resolve_batch::volume;
use super::sim::Sim;
use crate::config::GcConfig;
use crate::mark::{FinishMutant, Liveness, Mark, FINISH_MUTANT};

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

fn mark(s: &Sim, batch: usize, mem: usize) -> Result<Liveness, lunix_iface::Error> {
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = batch;
    cfg.mark_mem_bytes = mem;
    cfg.index_cross_check = true;
    s.with_view(|v| crate::liveness(v, cfg))
}

fn sealed_copy(s: &Sim, id: &ChunkId, bytes: &[u8]) -> Hint {
    let mut w = s.store.open_segment().expect("segment");
    let h = w.append_extent(id, None, bytes).expect("append");
    w.seal(None).expect("seal");
    h
}

/// What `stale_volume` made.
struct Stale {
    /// Map entries whose hinted segment is deleted.
    entries: usize,
    /// Of them, relocated by the index to a sealed segment.
    relocated: usize,
    /// Ids with two copies (the older one is dead).
    duplicates: usize,
    /// Ids that share a 16-byte prefix with another id.
    collisions: usize,
}

/// `volume()` where the segments of half of its chunks are relocated by the
/// index and deleted (stale hints with a live copy elsewhere), some ids moved
/// twice (a dead duplicate copy), some with a second id of the same prefix in
/// the index, and one more segment deleted without a copy (a hint that
/// resolves to nothing).
fn stale_volume() -> (Sim, Stale) {
    let s = volume();
    let mut by_seg: std::collections::BTreeMap<SegId, Vec<(u64, ChunkId, Hint)>> =
        Default::default();
    for ci in (0..24u64).chain(30..33) {
        let Some(e) = s.map.get(ChunkNo(ci)).expect("get") else {
            continue;
        };
        let hint = entry_hint(&e);
        let Some(c) = s
            .index
            .get_by_prefix(&e.prefix)
            .expect("prefix")
            .into_iter()
            .find(|c| c.hint == hint)
        else {
            continue;
        };
        by_seg.entry(hint.seg).or_default().push((ci, c.id, hint));
    }
    let segs: Vec<SegId> = by_seg.keys().copied().collect();
    assert!(segs.len() >= 4, "{} segments", segs.len());
    let mut st = Stale {
        entries: 0,
        relocated: 0,
        duplicates: 0,
        collisions: 0,
    };
    let (mut done, mut nothing) = (BTreeSet::new(), None);
    for (i, seg) in segs.iter().enumerate() {
        if i == segs.len() - 1 {
            nothing = Some(*seg);
            continue;
        }
        if i % 2 == 1 {
            continue;
        }
        done.insert(*seg);
        for (ci, id, old) in &by_seg[seg] {
            let mut bytes = Vec::new();
            s.store.read_extent(old, &mut bytes).expect("read");
            let mut new = sealed_copy(&s, id, &bytes);
            assert!(s.index.relocate(id, old, &new).expect("relocate"));
            if ci % 4 == 0 {
                let again = sealed_copy(&s, id, &bytes);
                assert!(s.index.relocate(id, &new, &again).expect("relocate"));
                new = again;
                st.duplicates += 1;
            }
            if ci % 5 == 0 {
                // Another id with the same prefix, current in the index.
                // Its extent is the other id's, so the footer does not
                // confirm it: a candidate that is not a copy.
                let mut other = *id;
                other.0[31] ^= 0xff;
                s.index.insert(other, new).expect("insert");
                st.collisions += 1;
            }
            assert_ne!(new.seg, old.seg);
            st.relocated += 1;
        }
    }
    for seg in done.iter().copied().chain(nothing) {
        st.entries += by_seg[&seg].len();
        SegmentStore::delete(&s.store, seg).expect("delete");
    }
    (s, st)
}

#[test]
fn stale_hints_resolve_as_the_per_entry_path_does() {
    let (s, st) = stale_volume();
    assert!(
        st.relocated >= 6 && st.duplicates >= 1 && st.collisions >= 1 && st.entries > st.relocated,
        "{} entries, {} relocated, {} duplicates, {} collisions",
        st.entries,
        st.relocated,
        st.duplicates,
        st.collisions
    );
    let base = mark(&s, 0, GcConfig::default().mark_mem_bytes).expect("per-entry mark");
    assert!(base.costs.prefix_lookups as usize >= st.entries);
    assert!(base.unresolved >= 1, "a hint that resolves to nothing");
    assert!(!base.orphan_deps.is_empty(), "copies of relocated ids");
    assert!(base.live_count > 20);
    for mem in [1usize, 1 << 16, 1 << 20, usize::MAX] {
        for batch in [1usize, 2, 7, 64, 1 << 16] {
            let l = mark(&s, batch, mem).unwrap_or_else(|e| panic!("mem {mem} batch {batch}: {e}"));
            assert_eq!(essence(&l), essence(&base), "mem {mem} batch {batch}");
            assert_eq!(l.costs.index_mismatch, 0);
            assert!(
                l.costs.prefix_lookups >= 1 && l.costs.prefix_lookups <= base.costs.prefix_lookups,
                "{} prefixes of {} hints",
                l.costs.prefix_lookups,
                base.costs.prefix_lookups
            );
        }
    }
}

/// A slice border off by one in the stale pass changes what the mark finds.
#[test]
fn a_stale_slice_border_off_by_one_is_seen() {
    let (s, _) = stale_volume();
    let base = mark(&s, 0, usize::MAX).expect("per-entry mark");
    FINISH_MUTANT.with(|c| c.set(FinishMutant::StaleSliceBorder));
    let r = mark(&s, 7, usize::MAX);
    FINISH_MUTANT.with(|c| c.set(FinishMutant::None));
    assert!(
        r.is_err() || essence(&r.unwrap()) != essence(&base),
        "StaleSliceBorder went unseen"
    );
}

/// `finish` refuses while a stale hint is still buffered: the snapshot of
/// `Finish` comes after the last stale lookup.
#[test]
fn a_finish_with_stale_hints_buffered_fails_the_mark() {
    let (s, _) = stale_volume();
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = 7;
    for m in [
        FinishMutant::SkipFinalDrain,
        FinishMutant::DrainAfterSnapshot,
    ] {
        FINISH_MUTANT.with(|c| c.set(m));
        let r = s.with_view(|v| crate::liveness(v, cfg));
        FINISH_MUTANT.with(|c| c.set(FinishMutant::None));
        assert!(r.is_err(), "{m:?} passed with stale hints buffered");
    }
    assert!(s.with_view(|v| crate::liveness(v, cfg)).is_ok());
}

/// The stale pass holds its records in the counted buffers, and it drains
/// them before the mark ends: at a bound of one byte the footer pass hands
/// over after every unit, and the answer is the same.
#[test]
fn stale_hints_are_buffered_in_counted_blocks_and_drained() {
    let (s, _) = stale_volume();
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = 7;
    cfg.mark_mem_bytes = usize::MAX;
    cfg.index_cross_check = true;
    cfg.leaves_per_unit = 1;
    let mut m = Mark::new(cfg, u64::MAX, BTreeSet::new());
    let mut peak = 0usize;
    s.with_view(|v| {
        while !m.unit(v).expect("unit") {
            peak = peak.max(m.buffer_bytes());
        }
    });
    assert!(peak > 0, "records were buffered");
    assert_eq!(m.buffer_bytes(), 0, "everything drained");
    assert_eq!(crate::buffer::held_bytes(), 0);
    let base = mark(&s, 0, usize::MAX).expect("per-entry mark");
    assert_eq!(essence(&m.into_liveness()), essence(&base));
}

/// The stale hints go through `get_by_prefixes`, one call per slice: the
/// batched mark asks the index by prefix **no** time (the cross-check, which
/// does, is off), the per-entry mark once per hint. A mark that silently fell
/// back to the per-entry lookup would keep every other test green.
#[test]
fn the_batched_mark_asks_the_index_by_slice_not_by_hint() {
    let (s, st) = stale_volume();
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.index_cross_check = false;
    cfg.resolve_batch = 0;
    s.by_prefix_calls.store(0, Ordering::Relaxed);
    s.with_view(|v| crate::liveness(v, cfg))
        .expect("per-entry mark");
    let per_entry = s.by_prefix_calls.load(Ordering::Relaxed);
    assert!(per_entry as usize >= st.entries, "{per_entry} calls");
    for batch in [7usize, 1 << 16] {
        cfg.resolve_batch = batch;
        s.by_prefix_calls.store(0, Ordering::Relaxed);
        let l = s
            .with_view(|v| crate::liveness(v, cfg))
            .expect("batched mark");
        assert_eq!(
            s.by_prefix_calls.load(Ordering::Relaxed),
            0,
            "batch {batch}: per-hint calls"
        );
        assert!(
            l.costs.prefix_lookups as usize >= st.entries,
            "batch {batch}"
        );
    }
}
