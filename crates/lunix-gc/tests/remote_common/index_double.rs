//! An index double for the vouch scope (M14 run G, review 47 NIT): it
//! answers `dedup_scope` with a scope of the test's choosing and takes every
//! `vouch_for_dedup` as given, whatever the scope (a real index drops a vouch
//! of another scope; this one does not, so the only thing between a mark and a
//! wrong vouch is the collector's own check). Every other method of the trait
//! goes to the inner index, the ones `MemIndex` overrides included (a
//! default of the trait would answer differently: 50 N2).
#![allow(dead_code, reason = "each test binary uses part of the rig")]

use std::sync::{Arc, Mutex};

use lunix_format::segment::FooterBody;
use lunix_format::{ChunkId, Hint, IdPrefix, RunId, SegId};
use lunix_iface::index::{
    CatchUpReport, ChunkIndex, DedupHit, IndexMode, IndexReadStats, IndexedChunk, RunRef, RunSource,
};
use lunix_iface::store::SegmentFooters;
use lunix_iface::Result;
use lunix_testkit::MemIndex;

/// `(scope given, segments given)` of each vouch the collector made.
pub type Vouches = Vec<(u64, Vec<SegId>)>;

pub struct VouchBlind {
    inner: Arc<MemIndex>,
    scope: u64,
    vouches: Mutex<Vouches>,
}

impl VouchBlind {
    /// Delegates to `inner`, but reports `scope` as its dedup scope.
    pub fn new(inner: Arc<MemIndex>, scope: u64) -> Self {
        Self {
            inner,
            scope,
            vouches: Mutex::new(Vec::new()),
        }
    }

    /// Every vouch received, in order.
    pub fn vouches(&self) -> Vouches {
        self.vouches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl ChunkIndex for VouchBlind {
    fn set_dedup_scope(&self, epoch: u64) {
        self.inner.set_dedup_scope(epoch)
    }
    fn vouch_for_dedup(&self, scope: u64, segs: &[SegId]) {
        self.vouches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((scope, segs.to_vec()));
    }
    fn dedup_scope(&self) -> u64 {
        self.scope
    }
    fn set_dedup_floor_epoch(&self, epoch: u64) -> Result<()> {
        self.inner.set_dedup_floor_epoch(epoch)
    }
    fn dedup_floor_epoch(&self) -> u64 {
        self.inner.dedup_floor_epoch()
    }
    fn get_for_dedup(&self, id: &ChunkId) -> Result<Option<DedupHit>> {
        self.inner.get_for_dedup(id)
    }
    fn get(&self, id: &ChunkId) -> Result<Option<IndexedChunk>> {
        self.inner.get(id)
    }
    fn get_many(&self, ids: &[ChunkId]) -> Result<Vec<Option<IndexedChunk>>> {
        self.inner.get_many(ids)
    }
    fn read_stats(&self) -> IndexReadStats {
        self.inner.read_stats()
    }
    fn get_by_prefix(&self, prefix: &IdPrefix) -> Result<Vec<IndexedChunk>> {
        self.inner.get_by_prefix(prefix)
    }
    fn get_by_prefixes(&self, prefixes: &[IdPrefix]) -> Result<Vec<Vec<IndexedChunk>>> {
        self.inner.get_by_prefixes(prefixes)
    }
    fn insert(&self, id: ChunkId, hint: Hint) -> Result<()> {
        self.inner.insert(id, hint)
    }
    fn relocate(&self, id: &ChunkId, old: &Hint, new: &Hint) -> Result<bool> {
        self.inner.relocate(id, old, new)
    }
    fn mark_condemned(&self, seg: SegId) -> Result<()> {
        self.inner.mark_condemned(seg)
    }
    fn mark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        self.inner.mark_condemned_all(segs)
    }
    fn unmark_condemned(&self, seg: SegId) -> Result<()> {
        self.inner.unmark_condemned(seg)
    }
    fn unmark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        self.inner.unmark_condemned_all(segs)
    }
    fn retire_segments(&self, segs: &[SegId]) -> Result<()> {
        self.inner.retire_segments(segs)
    }
    fn condemned(&self) -> Result<Vec<SegId>> {
        self.inner.condemned()
    }
    fn drop_segment(&self, seg: SegId) -> Result<()> {
        self.inner.drop_segment(seg)
    }
    fn persist(&self, upto_seg: SegId) -> Result<Vec<RunRef>> {
        self.inner.persist(upto_seg)
    }
    fn runs(&self) -> Result<Vec<RunRef>> {
        self.inner.runs()
    }
    fn all_runs(&self) -> Result<Vec<RunRef>> {
        self.inner.all_runs()
    }
    fn catch_up(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<CatchUpReport> {
        self.inner.catch_up(segments, footers)
    }
    fn rebuild(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<()> {
        self.inner.rebuild(segments, footers)
    }
    fn delete_run(&self, run: RunRef) -> Result<u64> {
        self.inner.delete_run(run)
    }
    fn iter_entries(&self, f: &mut dyn FnMut(&IndexedChunk)) -> Result<()> {
        self.inner.iter_entries(f)
    }
    fn mode(&self) -> IndexMode {
        self.inner.mode()
    }
    fn lost_state(&self) -> bool {
        self.inner.lost_state()
    }
    fn pending_runs(&self) -> Result<Vec<RunId>> {
        self.inner.pending_runs()
    }
    fn adopt_run(&self, id: RunId, len: u64, src: &mut dyn RunSource) -> Result<RunRef> {
        self.inner.adopt_run(id, len, src)
    }
    fn adopt_local_run(&self, id: RunId) -> Result<RunRef> {
        self.inner.adopt_local_run(id)
    }
    fn absorb(&self, footers: &[(SegId, FooterBody)]) -> Result<u64> {
        self.inner.absorb(footers)
    }
    fn absorb_todo(&self, window: &[SegId]) -> Result<Vec<SegId>> {
        self.inner.absorb_todo(window)
    }
    fn replace_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        self.inner.replace_pending(pending, absorb)
    }
    fn ensure_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        self.inner.ensure_pending(pending, absorb)
    }
    fn finish_lazy(&self) -> Result<()> {
        self.inner.finish_lazy()
    }
    fn catch_up_local(
        &self,
        segments: &[SegId],
        footers: &dyn SegmentFooters,
    ) -> Result<CatchUpReport> {
        self.inner.catch_up_local(segments, footers)
    }
    fn staged_bytes(&self) -> Result<u64> {
        self.inner.staged_bytes()
    }
}
