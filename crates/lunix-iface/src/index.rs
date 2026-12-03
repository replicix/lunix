//! The chunk index: chunk id to the extent that currently holds it (DESIGN
//! section 7 "Chunk index", ADR-14), an LSM of checksummed runs plus a memtable.
//!
//! # Threads and blocking
//!
//! Every method is **blocking-capable** (it may read a run) and thread-safe;
//! none is called from a queue thread. Lookups come from destage workers, the
//! read helper pool and GC; updates from the destage caller and the commit
//! coordinator.
//!
//! # Trust
//!
//! Index runs are checksummed, not authenticated (D17). A hit from a persisted
//! run is [`Confirm::Hinted`]: the caller must read the extent at the hint,
//! compare all 32 bytes of the chunk id and verify the tag or AEAD before using
//! it; an unconfirmed hit is a miss. A hit from the in-process table built from
//! verified footers is [`Confirm::Verified`].

use lunix_format::{ChunkId, Hint, IdPrefix, RunId, SegId};

use crate::error::Result;
use crate::store::SegmentFooters;

/// How far an index hit can be trusted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Confirm {
    /// Built from a verified footer in this process.
    Verified,
    /// Read from a persisted run: confirm before use (D17).
    Hinted,
}

/// A dedup candidate.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DedupHit {
    /// Where the extent is.
    pub hint: Hint,
    /// Whether the caller must confirm it.
    pub confirm: Confirm,
}

/// An index entry with its full id (prefix lookups return candidates; the
/// caller confirms against the extent header).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IndexedChunk {
    /// The full chunk id.
    pub id: ChunkId,
    /// The current copy.
    pub hint: Hint,
    /// True when the copy's segment is condemned.
    pub condemned: bool,
}

/// A persisted run, as a FULL commit's `index_packs[]` names it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RunRef {
    /// The run id (`index/<run:016x>`).
    pub id: RunId,
    /// File size (what the ledger charges to `Index`).
    pub size_bytes: u64,
    /// Entries in it.
    pub entries: u64,
}

/// What `catch_up` did.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CatchUpReport {
    /// Entries inserted from footers the manifest did not cover.
    pub inserted: u64,
    /// Entries dropped because their segment is gone.
    pub dropped: u64,
}

/// What the batched lookups of an index did (cumulative).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct IndexReadStats {
    /// `get_many` calls.
    pub batches: u64,
    /// Ids asked for.
    pub ids: u64,
    /// Run blocks searched.
    pub blocks: u64,
    /// Bytes read from run files (coalesced windows included).
    pub bytes: u64,
}

/// `Invalid` unless `ids` is strictly ascending (the `get_many` contract).
///
/// # Errors
/// `Invalid`.
pub fn ensure_ascending(ids: &[ChunkId]) -> Result<()> {
    if ids.windows(2).all(|w| w[0] < w[1]) {
        Ok(())
    } else {
        Err(crate::Error::invalid(
            "get_many: ids must be strictly ascending",
        ))
    }
}

/// Checks the input of `get_by_prefixes`: prefixes of one length, strictly
/// ascending by their bytes.
///
/// # Errors
/// `Invalid` for a list that is not.
pub fn ensure_prefixes_ascending(prefixes: &[IdPrefix]) -> Result<()> {
    let ok = prefixes
        .windows(2)
        .all(|w| w[0].id_len() == w[1].id_len() && w[0].as_bytes() < w[1].as_bytes());
    if ok {
        Ok(())
    } else {
        Err(crate::Error::invalid(
            "get_by_prefixes: prefixes must be of one length and strictly ascending",
        ))
    }
}

/// The chunk index. `Send + Sync`.
pub trait ChunkIndex: Send + Sync {
    /// The dedup lookup. **Never** returns an entry of a condemned segment, from
    /// the moment of `mark_condemned` (also after a reopen).
    fn get_for_dedup(&self, id: &ChunkId) -> Result<Option<DedupHit>>;

    /// The current copy of `id`, condemned or not (read fallback, GC liveness).
    fn get(&self, id: &ChunkId) -> Result<Option<IndexedChunk>>;

    /// The current copies of `ids` in one call (the mark's batched lookup,
    /// B2): `ids` must be **strictly ascending** (`Invalid` otherwise), and the
    /// answer for `ids[i]` must equal `get(&ids[i])` **exactly**, answered
    /// from one instant of the index for each id: a wrong older `Some` where
    /// `get` says another copy or `None` is the dangerous error (the mark
    /// would not mark the extent a map entry hints as live). The default is
    /// the per-id loop (the oracle of the tests); an index that overrides it
    /// answers from a single snapshot.
    ///
    /// # Errors
    /// `Invalid` for an input that is not strictly ascending; whatever `get`
    /// would return for the first id that fails.
    fn get_many(&self, ids: &[ChunkId]) -> Result<Vec<Option<IndexedChunk>>> {
        ensure_ascending(ids)?;
        ids.iter().map(|id| self.get(id)).collect()
    }

    /// What `get_many` read since the index was opened (the mark's cost
    /// counters); zero for an index that keeps none.
    fn read_stats(&self) -> IndexReadStats {
        IndexReadStats::default()
    }

    /// Candidates whose id starts with `prefix`, condemned or not (stale-hint
    /// fallback, DESIGN section 7). The caller confirms each against the full
    /// id. Volumes with `id_len = 0` have no prefix: `Unsupported`.
    fn get_by_prefix(&self, prefix: &IdPrefix) -> Result<Vec<IndexedChunk>>;

    /// `get_by_prefix` for many prefixes in one call (the mark's batched
    /// stale-hint lookup): `prefixes` must be of one length and **strictly
    /// ascending** by their bytes (`Invalid` otherwise), and the answer for
    /// `prefixes[i]` must equal `get_by_prefix(&prefixes[i])` **exactly** (the
    /// same candidates in the same order). An override answers from one
    /// instant of the index; the default is the per-prefix loop (the oracle of
    /// the tests), one instant per prefix. An index that overrides it reads each memtable entry and each run
    /// block once for the whole list.
    ///
    /// # Errors
    /// `Invalid` for an input that is not strictly ascending; an error
    /// `get_by_prefix` would return (an override may report a different one).
    fn get_by_prefixes(&self, prefixes: &[IdPrefix]) -> Result<Vec<Vec<IndexedChunk>>> {
        ensure_prefixes_ascending(prefixes)?;
        prefixes.iter().map(|p| self.get_by_prefix(p)).collect()
    }

    /// Records `id` at `hint`. The caller guarantees the segment is **sealed**;
    /// the entry stays in the memtable until `persist` covers its segment.
    fn insert(&self, id: ChunkId, hint: Hint) -> Result<()>;

    /// Compaction moved `id` from `old` to `new` (newest wins). Returns whether
    /// `old` was the current copy. The entry follows the persist rule: it stays
    /// in the memtable and is not written to a run until `persist` is told the
    /// segment of `new` is named by a durable commit.
    fn relocate(&self, id: &ChunkId, old: &Hint, new: &Hint) -> Result<bool>;

    /// Flags a segment as condemned (persisted in the manifest).
    fn mark_condemned(&self, seg: SegId) -> Result<()>;

    /// Clears the flag (a recheck found a new reference).
    fn unmark_condemned(&self, seg: SegId) -> Result<()>;

    /// Flags every segment of `segs` as condemned, durably. Equivalent to
    /// `mark_condemned` on each. An implementation with a durable manifest
    /// should make it **one** update (none or all of the flags after a crash);
    /// the default flags them one by one and is not atomic.
    fn mark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        segs.iter().try_for_each(|&s| self.mark_condemned(s))
    }

    /// Clears the flags of `segs` (rechecks found new references), as
    /// `unmark_condemned` on each. One update where the implementation can;
    /// the default is one by one and not atomic.
    fn unmark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        segs.iter().try_for_each(|&s| self.unmark_condemned(s))
    }

    /// Removes every segment of `segs` from lookups and clears its condemned
    /// flag, as one durable update (the GC's delete follow-up: the entries
    /// are dropped in the same step that clears the flag, so a flag is never
    /// cleared while entries point in). Equivalent to `drop_segment` then
    /// `unmark_condemned` on each; the default does exactly that.
    fn retire_segments(&self, segs: &[SegId]) -> Result<()> {
        for &s in segs {
            self.drop_segment(s)?;
            self.unmark_condemned(s)?;
        }
        Ok(())
    }

    /// The condemned segments.
    fn condemned(&self) -> Result<Vec<SegId>>;

    /// Removes the segment's entries from lookups at once and from runs at the
    /// next run compaction.
    fn drop_segment(&self, seg: SegId) -> Result<()>;

    /// Writes a run holding the memtable entries whose segment id is
    /// `<= upto_seg`, the highest segment named by a durable commit. Entries of
    /// higher segments, relocated ones included, stay in memory. Invariant the
    /// caller keeps (M11's C-step order guarantees it): every existing segment
    /// with an id `<= upto_seg` is named by a durable commit. Returns the
    /// runs created (possibly none). The run is named by the **next** FULL
    /// (D3).
    fn persist(&self, upto_seg: SegId) -> Result<Vec<RunRef>>;

    /// The runs the current manifest names.
    fn runs(&self) -> Result<Vec<RunRef>>;

    /// Every `index/<run>` file present, named by the manifest or not (GC finds
    /// dead runs here). Blocking.
    fn all_runs(&self) -> Result<Vec<RunRef>>;

    /// After an unclean stop: inserts the entries of the footers of `segments`
    /// (the ids named by the retained commit chain, never "newer than the
    /// manifest") that the manifest does not cover, and drops manifest entries
    /// whose segment `footers` reports `NotFound`.
    fn catch_up(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<CatchUpReport>;

    /// Rebuilds the whole index from the footers of `segments` (the
    /// `fsck --rebuild-index` engine), atomically and durably: the entries
    /// are written as new runs first, then one manifest swap replaces every
    /// old run (the old run files stay for GC). A crash leaves the old index
    /// or the new one, never an empty manifest. The caller passes only
    /// segments a durable commit covers (ids at or below the highest one the
    /// retained chain names), since the entries are persisted at once.
    fn rebuild(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<()>;

    /// Deletes a run file; returns the bytes freed (missing frees 0). The
    /// **caller** checks that neither the manifest (`runs()`) nor any retained
    /// FULL's `index_packs[]` still names it.
    fn delete_run(&self, run: RunRef) -> Result<u64>;

    /// Calls `f` for every entry (fsck equality checks, tests). Blocking.
    fn iter_entries(&self, f: &mut dyn FnMut(&IndexedChunk)) -> Result<()>;
}
