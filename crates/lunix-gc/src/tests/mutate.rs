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
use crate::mark::Mark;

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
/// merging at every persist (`max_runs_per_level` 1).
fn lsm_of(s: &Sim) -> (tempfile::TempDir, LsmIndex) {
    let dir = tempfile::tempdir().expect("dir");
    let lsm = LsmIndex::open_with(
        dir.path(),
        Arc::new(RunIds(std::sync::atomic::AtomicU64::new(1 << 39))),
        IdLen::Sixteen,
        IndexOptions {
            max_runs_per_level: 1,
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

/// The ids that have a live extent in `l`, read from the footers.
fn live_ids(s: &Sim, l: &crate::mark::Liveness) -> BTreeSet<ChunkId> {
    let mut out = BTreeSet::new();
    for (seg, ext) in &l.live {
        let f = s.store.footer(*seg).expect("footer");
        for x in ext {
            if let Some(e) = f
                .entries
                .iter()
                .find(|e| e.off == x.hint.off && e.clen == x.hint.clen)
            {
                out.insert(e.chunk_id);
            }
        }
    }
    out
}

fn run(batch: usize, mem: usize) {
    let s = volume();
    let (_dir, lsm) = lsm_of(&s);
    let ents = entries(&s, &lsm);
    assert!(ents.len() > 20, "{} entries", ents.len());
    let mut cfg: GcConfig = s.cfg.gc;
    cfg.resolve_batch = batch;
    cfg.mark_mem_bytes = mem;
    cfg.leaves_per_unit = 1;
    let mut m = Mark::new(cfg, u64::MAX, BTreeSet::new());
    let mut unsealed: Vec<Box<dyn SegmentWriter>> = Vec::new();
    let mut step = 0usize;
    let mut units = 0u64;
    loop {
        let done = s.with_view(|v| {
            let v = lunix_iface::gc::GcView { index: &lsm, ..*v };
            m.unit(&v)
        });
        units += 1;
        if done.expect("unit") {
            break;
        }
        // One event between every two units, rotating through the kinds and
        // the ids.
        let (_, id, old) = ents[(step * 7) % ents.len()];
        match step % 5 {
            0 | 1 => {
                // A new copy in a new segment: sealed or left open.
                let mut bytes = Vec::new();
                s.store.read_extent(&old, &mut bytes).expect("read");
                let mut w = s.store.open_segment().expect("segment");
                let new = w.append_extent(&id, None, &bytes).expect("append");
                if step.is_multiple_of(5) {
                    w.seal(None).expect("seal");
                } else {
                    unsealed.push(w);
                }
                lsm.insert(id, new).expect("insert");
            }
            2 => {
                let _ = lsm.mark_condemned(old.seg);
            }
            3 => {
                let upto = ents.iter().map(|e| e.2.seg).max().expect("seg");
                lsm.persist(upto).expect("persist");
            }
            _ => {
                let _ = lsm.unmark_condemned(old.seg);
                let upto = ents.iter().map(|e| e.2.seg).max().expect("seg");
                lsm.persist(upto).expect("persist");
            }
        }
        step += 1;
    }
    assert!(units > 3 && step > 0, "{units} units, {step} events");
    let l = m.into_liveness();
    let ids = live_ids(&s, &l);
    for (ci, id, h) in &ents {
        assert!(
            ids.contains(id),
            "ci {ci}: no live copy of its id (batch {batch}, mem {mem})"
        );
        let live_here = l.live_in(h.seg).iter().any(|x| x.hint == *h);
        let protected = live_here
            || l.seg_live.contains_key(&h.seg)
            || l.deps.contains_key(&h.seg)
            || l.unindexed.contains(&h.seg);
        assert!(protected, "ci {ci}: segment {:?} unprotected", h.seg);
    }
    let _: Option<SegId> = None;
}

#[test]
fn index_changes_between_units_never_leave_an_entry_unprotected() {
    for batch in [1usize, 7, 64, 1 << 16] {
        for mem in [1usize, 1 << 20, usize::MAX] {
            run(batch, mem);
        }
    }
}
