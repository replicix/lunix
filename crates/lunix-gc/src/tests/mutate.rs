//! P2 review M5: the mark reads the index tens of seconds after it walked the
//! map, so the index changes between its units. This drives the mark unit by
//! unit over a real `LsmIndex` and, between every two units, gives ids new
//! copies (in sealed and unsealed segments), flags segments condemned,
//! persists the memtable and merges runs. No order of those events may leave
//! a map entry's extent unprotected: the id has a live copy, and the hinted
//! segment is live, in `deps` or in `unindexed`.

use std::collections::BTreeSet;
use std::sync::Arc;

use lunix_format::{ChunkId, Hint, IdLen, ObjId, SegId};
use lunix_iface::index::ChunkIndex;
use lunix_iface::map::{entry_hint, ChunkNo};
use lunix_iface::store::{SegmentStore, SegmentWriter};
use lunix_index::{IndexOptions, LsmIndex};

use super::resolve_batch::volume;
use super::sim::Sim;
use crate::config::GcConfig;
use crate::mark::{FinishMutant, Mark, FINISH_MUTANT};

#[derive(Debug)]
struct RunIds(std::sync::atomic::AtomicU64);

impl lunix_iface::store::IdAllocator for RunIds {
    fn allocate(&self) -> lunix_iface::Result<ObjId> {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(ObjId::new(0, n)?)
    }
    fn high_water(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn observe(&self, raw: u64) {
        self.0.fetch_max(
            raw & ObjId::MAX_COUNTER,
            std::sync::atomic::Ordering::SeqCst,
        );
    }
}

/// A real index holding what the oracle holds, in two runs and a memtable,
/// merging at every persist (`max_runs_per_level` 1), or tolerating
/// `max_runs` runs per level.
fn lsm_of(s: &Sim, max_runs: usize) -> (tempfile::TempDir, LsmIndex) {
    let dir = tempfile::tempdir().expect("dir");
    let lsm = LsmIndex::open_with(
        dir.path(),
        Arc::new(RunIds(std::sync::atomic::AtomicU64::new(1 << 39))),
        IdLen::Sixteen,
        IndexOptions {
            max_runs_per_level: max_runs,
        },
    )
    .expect("open");
    let mut all = Vec::new();
    s.index
        .iter_entries(&mut |e| all.push(*e))
        .expect("entries");
    all.sort_unstable_by_key(|e| e.id);
    let upto = all.iter().map(|e| e.hint.seg).max().expect("entries");
    for group in 0..3usize {
        for (i, e) in all.iter().enumerate() {
            if i % 3 == group {
                lsm.insert(e.id, e.hint).expect("insert");
            }
        }
        if group < 2 {
            lsm.persist(upto).expect("persist");
        }
    }
    (dir, lsm)
}

/// 3 000 or 5 200 entries of ids nothing refers to, in the memtable.
fn pad_entries(lsm: &LsmIndex, step: usize, seg: SegId) {
    let n = if (step / 5).is_multiple_of(2) {
        3_000u64
    } else {
        5_200
    };
    for k in 0..n {
        let mut b = [0u8; 32];
        let mut x = (step as u64) << 32 | k;
        for w in b.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            w.copy_from_slice(&(z ^ (z >> 31)).to_be_bytes());
        }
        lsm.insert(
            ChunkId(b),
            Hint {
                seg,
                off: u32::try_from(k).unwrap_or(0),
                clen: 100,
            },
        )
        .expect("insert pad");
    }
}

/// (ci, id, hint) of every populated entry of the first chunks.
fn entries(s: &Sim, lsm: &LsmIndex) -> Vec<(u64, ChunkId, Hint)> {
    let mut v = Vec::new();
    for ci in 0..64u64 {
        let Some(e) = s.map.get(ChunkNo(ci)).expect("get") else {
            continue;
        };
        let h = entry_hint(&e);
        let id = lsm
            .get_by_prefix(&e.prefix)
            .expect("prefix")
            .into_iter()
            .find(|c| c.hint == h)
            .map(|c| c.id)
            .expect("indexed");
        v.push((ci, id, h));
    }
    v
}

/// The segments of the live copies of each id, read from the footers.
fn live_copies(
    s: &Sim,
    l: &crate::mark::Liveness,
) -> std::collections::BTreeMap<ChunkId, BTreeSet<SegId>> {
    let mut out: std::collections::BTreeMap<ChunkId, BTreeSet<SegId>> = Default::default();
    for (seg, ext) in &l.live {
        let f = s.store.footer(*seg).expect("footer");
        for x in ext {
            if let Some(e) = f
                .entries
                .iter()
                .find(|e| e.off == x.hint.off && e.clen == x.hint.clen)
            {
                out.entry(e.chunk_id).or_default().insert(*seg);
            }
        }
    }
    out
}

/// Drives a mark over a changing index and judges it; `Err` says what is
/// unprotected.
///
/// With `pad` every persist is preceded by 3 000 or 5 200 entries of ids no
/// map entry uses (level 0 and level 1 in turn) and the index tolerates two
/// runs per level: the merges are cross-level newest suffixes, with older
/// runs, and the entries of the real ids in them, below the window.
fn run(batch: usize, mem: usize, stale: bool, pad: bool) -> Result<(), String> {
    let s = volume();
    let (_dir, lsm) = lsm_of(&s, if pad { 2 } else { 1 });
    let ents = entries(&s, &lsm);
    assert!(ents.len() > 20, "{} entries", ents.len());
    // Every id of the segment that holds chunk 30 gets a new copy before the
    // mark starts: that segment ends with no live extent, so only a recorded
    // dependency (`deps`) keeps it from being deleted before the copies are
    // durable.
    let victim = ents.iter().find(|e| e.0 == 30).expect("chunk 30").2.seg;
    for (_, id, old) in ents.iter().filter(|e| e.2.seg == victim) {
        let mut bytes = Vec::new();
        s.store.read_extent(old, &mut bytes).expect("read");
        let mut w = s.store.open_segment().expect("segment");
        let new = w.append_extent(id, None, &bytes).expect("append");
        w.seal(None).expect("seal");
        lsm.insert(*id, new).expect("insert");
    }
    // The extents of every entry, read while their segments exist: the events
    // below copy from these.
    let mut payload: Vec<Vec<u8>> = Vec::new();
    for (_, _, h) in &ents {
        let mut b = Vec::new();
        s.store.read_extent(h, &mut b).expect("read");
        payload.push(b);
    }
    // Stale hints: every id of two more segments gets a new, sealed copy and
    // the segments are deleted, so the map entries that hint them resolve by
    // prefix (the stale pass), and the mutations below land between its units.
    let mut doomed: BTreeSet<SegId> = BTreeSet::new();
    if stale {
        let pick: BTreeSet<SegId> = ents
            .iter()
            .filter(|e| e.0 == 3 || e.0 == 17)
            .map(|e| e.2.seg)
            .collect();
        for (i, (_, id, old)) in ents.iter().enumerate() {
            if pick.contains(&old.seg) {
                let mut w = s.store.open_segment().expect("segment");
                let new = w.append_extent(id, None, &payload[i]).expect("append");
                w.seal(None).expect("seal");
                lsm.insert(*id, new).expect("insert");
            }
        }
        for seg in &pick {
            lunix_iface::store::SegmentStore::delete(&s.store, *seg).expect("delete");
        }
        doomed = pick;
        assert!(!doomed.is_empty());
    }
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = batch;
    cfg.mark_mem_bytes = mem;
    cfg.leaves_per_unit = 1;
    let mut m = Mark::new(cfg, u64::MAX, BTreeSet::new());
    let mut unsealed: Vec<Box<dyn SegmentWriter>> = Vec::new();
    let mut step = 0usize;
    let mut units = 0u64;
    let mut flags = 0usize;
    loop {
        let done = s.with_view(|v| {
            let v = lunix_iface::gc::GcView { index: &lsm, ..*v };
            m.unit(&v)
        });
        units += 1;
        if done.map_err(|e| format!("unit: {e}"))? {
            break;
        }
        // One event between every two units, rotating through the kinds and
        // the ids.
        let which = (step * 7) % ents.len();
        let (_, id, old) = ents[which];
        let upto = ents.iter().map(|e| e.2.seg).max().expect("seg");
        match step % 5 {
            0 | 1 => {
                // A new copy in a new segment: sealed or left open.
                let mut w = s.store.open_segment().expect("segment");
                let new = w.append_extent(&id, None, &payload[which]).expect("append");
                // The index only holds sealed segments' copies (`insert`'s
                // contract): an id whose hinted segment is gone has no
                // other copy to fall back on, so its new copies are sealed.
                if step.is_multiple_of(5) || doomed.contains(&old.seg) {
                    w.seal(None).expect("seal");
                } else {
                    unsealed.push(w);
                }
                lsm.insert(id, new).expect("insert");
            }
            2 => {
                lsm.mark_condemned(old.seg).expect("condemn");
                flags += 1;
            }
            3 => {
                if pad {
                    pad_entries(&lsm, step, upto);
                }
                lsm.persist(upto).expect("persist");
            }
            _ => {
                lsm.unmark_condemned(old.seg).expect("uncondemn");
                if pad {
                    pad_entries(&lsm, step, upto);
                }
                lsm.persist(upto).expect("persist");
                flags += 1;
            }
        }
        step += 1;
    }
    assert!(
        units > 3 && step > 0 && flags > 0,
        "{units} units, {step} events, {flags} flags"
    );
    if pad {
        let runs = lsm.runs().expect("runs");
        assert!(
            runs.windows(2).all(|w| w[0].id < w[1].id),
            "the run ids do not ascend"
        );
        assert!(
            lsm.all_runs().expect("all").len() > runs.len(),
            "merges happened ({} runs)",
            runs.len()
        );
    }
    let l = m.into_liveness();
    if stale {
        assert!(
            l.costs.prefix_lookups >= 1 && l.costs.index_mismatch == 0,
            "the stale pass ran and its answers equal `get_by_prefix`: {:?}",
            l.costs
        );
    }
    let copies = live_copies(&s, &l);
    for (ci, id, h) in &ents {
        let segs = copies.get(id).ok_or(format!(
            "ci {ci}: no live copy of its id (batch {batch}, mem {mem})"
        ))?;
        if doomed.contains(&h.seg) {
            // A stale hint: the hinted segment is gone, so the copy's segment
            // must be an orphan dependency (and live).
            if !segs.iter().any(|x| l.orphan_deps.contains(x)) {
                return Err(format!("ci {ci}: stale hint without an orphan dependency"));
            }
            continue;
        }
        let live_here = l.live_in(h.seg).iter().any(|x| x.hint == *h);
        // A hinted segment with no live extent at all is a delete candidate:
        // it must wait for the copy (`deps`) or be left alone (`unindexed`).
        let protected = live_here
            || l.seg_live.contains_key(&h.seg)
            || l.unindexed.contains(&h.seg)
            || l.deps
                .get(&h.seg)
                .is_some_and(|d| d.iter().any(|x| segs.contains(x)));
        if !protected {
            return Err(format!("ci {ci}: segment {:?} unprotected", h.seg));
        }
    }
    Ok(())
}

#[test]
fn index_changes_between_units_never_leave_an_entry_unprotected() {
    for batch in [1usize, 7, 64, 1 << 16] {
        for mem in [1usize, 1 << 20, usize::MAX] {
            run(batch, mem, false, false).expect("protected");
        }
    }
}

/// The same with stale hints: the stale pass looks the prefixes up between
/// the same events (new copies, flags, persists and merges), and its answers
/// are compared with `get_by_prefix` at the instant of each slice.
#[test]
fn index_changes_between_units_never_leave_a_stale_hint_unprotected() {
    for batch in [1usize, 7, 64, 1 << 16] {
        for mem in [1usize, 1 << 20, usize::MAX] {
            run(batch, mem, true, false).expect("protected");
        }
    }
}

/// The predicate is not vacuous: a confirm pass that forgets the dependency
/// leaves the emptied segment unprotected.
#[test]
fn a_forgotten_dependency_is_seen() {
    FINISH_MUTANT.with(|c| c.set(FinishMutant::DepDropped));
    let r = run(7, usize::MAX, false, false);
    FINISH_MUTANT.with(|c| c.set(FinishMutant::None));
    assert!(r.is_err(), "DepDropped went unseen");
}

/// A stale pass that drops the last hint of every slice leaves an entry with
/// no live copy.
#[test]
fn a_dropped_stale_hint_is_seen() {
    FINISH_MUTANT.with(|c| c.set(FinishMutant::StaleSliceBorder));
    let r = run(7, usize::MAX, true, false);
    FINISH_MUTANT.with(|c| c.set(FinishMutant::None));
    assert!(r.is_err(), "StaleSliceBorder went unseen");
}

/// The same over an index that merges cross-level newest suffixes between the
/// units (P2 slicecap review M2): the cap 1 of the first tests merges the
/// whole list at every persist, never a window with older runs below it.
#[test]
fn cross_level_suffix_merges_between_units_never_leave_an_entry_unprotected() {
    for batch in [7usize, 64, 1 << 16] {
        for mem in [1usize, 1 << 20, usize::MAX] {
            run(batch, mem, false, true).expect("protected");
            run(batch, mem, true, true).expect("protected (stale)");
        }
    }
}
