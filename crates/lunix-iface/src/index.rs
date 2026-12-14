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

use lunix_format::segment::FooterBody;
use lunix_format::{ChunkId, Hint, IdPrefix, RunId, SegId};

use crate::error::{Error, Result};
use crate::store::SegmentFooters;

/// How far an index hit can be trusted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Confirm {
    /// Built from a verified footer in this process.
    Verified,
    /// Read from a persisted run: confirm before use (D17).
    Hinted,
}

/// Whether the index covers every segment its volume names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IndexMode {
    /// Every run of the volume is installed and every segment is indexed.
    Complete,
    /// A volume imported from a bucket whose runs and segment footers are
    /// still being fetched: a miss proves nothing, and nothing that relies on
    /// the index being whole (GC, rebuild) may run.
    Lazy,
}

/// Ranged reads of one index run that lives in a bucket (or any other remote
/// place), for [`ChunkIndex::adopt_run`]. The run is checksummed block by
/// block by the reader, so the source is trusted for bytes and nothing else.
pub trait RunSource: Send {
    /// Appends exactly `len` bytes starting at `offset` to `out`.
    ///
    /// # Errors
    /// `NotFound` when the run is gone, `Corrupt` for a range past its end,
    /// and whatever the transport reports otherwise.
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> Result<()>;
}

/// The most footers one [`ChunkIndex::absorb`] call takes: the memory one call
/// holds is bounded by it (the same 32 footers the GC's mark reads together,
/// gc.md). A caller collects footers until their entries fill at least one run
/// block (one run is written per call) or the work is done, never one run per
/// footer.
pub const ABSORB_MAX_FOOTERS: usize = 32;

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

    /// Raises the dedup scope to `epoch`: the lease epoch of the tenure. A
    /// dedup hit in a segment of an earlier epoch is only safe when the
    /// segment is vouched for ([`vouch_for_dedup`](Self::vouch_for_dedup)),
    /// because the objects of earlier tenures may be deleted from the bucket
    /// by a collector that never saw this index (FZ9). The scope only rises:
    /// a lower or equal `epoch` changes nothing. Memory only; a reopen starts
    /// again from the epoch the open was given, or 0.
    ///
    /// There is **no default body**: an index that ignores the scope would
    /// dedup into data nobody vouches for, so every implementation answers
    /// (the contract tests run against each).
    fn set_dedup_scope(&self, epoch: u64);

    /// Vouches for `segs`: a dedup hit in one of them is allowed whatever its
    /// epoch. The caller passes **the whole set of one complete mark**, never
    /// a delta: the segments the tip root's entries hint into, with the id
    /// confirmed in the footer, from a mark that began after its own EPOCH
    /// was confirmed. Each call **replaces** the set of the last mark, so a
    /// segment the later tip no longer hints into stops being vouched (a
    /// segment that dies is also condemned, which `get_for_dedup` filters on
    /// its own). A real raise of the scope ([`set_dedup_scope`](Self::set_dedup_scope))
    /// clears the set.
    ///
    /// `scope` is the scope the mark was computed under. When it is not the
    /// scope in force ([`dedup_scope`](Self::dedup_scope)) the call is
    /// dropped: a vouch of an earlier tenure, delivered after a raise, must
    /// not pass as one of the new tenure. Memory only. No default body, as
    /// for `set_dedup_scope`.
    fn vouch_for_dedup(&self, scope: u64, segs: &[SegId]);

    /// The dedup scope in force: 0 until raised.
    fn dedup_scope(&self) -> u64;

    /// Raises the dedup **floor** to `epoch`: a dedup hit in a segment whose
    /// id carries an epoch below `epoch` is refused, **vouched or not**, from
    /// this call on (M17 A2). It is what stands while the lost-list marker
    /// does: the objects of earlier tenures may have had their DELETE landed
    /// with no record left, and the mark that vouches reads that same record.
    /// The condemned flags cannot stand in for it (an un-condemn clears one
    /// within the tenure, and a lazy index has none). It only rises; memory
    /// only; the engine sets it at open, under the same rule on the complete
    /// and the lazy path. The caller guarantees `epoch` is strictly above the
    /// epoch of every id its directory ever wrote, so a segment of this
    /// tenure is never below it (`Engine::open` asserts that, else refuses).
    ///
    /// The default does nothing: an index that keeps no dedup gate has no hit
    /// to refuse. Every index that answers `get_for_dedup` overrides it
    /// (`LsmIndex`, the testkit's `MemIndex`); the contract is pinned by their
    /// tests. (Not required, because test doubles in crates this change does
    /// not own implement the trait.)
    ///
    /// # Errors
    /// An index that cannot honour the floor refuses; the open then fails.
    fn set_dedup_floor_epoch(&self, _epoch: u64) -> Result<()> {
        Ok(())
    }

    /// The dedup floor in force: 0 until raised.
    fn dedup_floor_epoch(&self) -> u64 {
        0
    }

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
    /// id. Volumes with `id_len = 0` have no prefix: `Unsupported`. A caller on a
    /// volume that has prefixes must not read `Unsupported` as "no
    /// candidates" (the last copy of a chunk would look unreferenced): it
    /// fails closed.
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

    /// Whether the index is [`IndexMode::Complete`]. The default is `Complete`:
    /// an index with no lazy state is always whole.
    fn mode(&self) -> IndexMode {
        IndexMode::Complete
    }

    /// Whether the index may have lost its lazy state: an open found the
    /// manifest damaged or a run gone (so `pending` may be short). A manifest
    /// that does not exist at all is not reported: a new volume has none. The caller
    /// with a remote tier re-derives the state from the chain
    /// ([`ensure_pending`](Self::ensure_pending), which clears the flag). The
    /// default is false.
    fn lost_state(&self) -> bool {
        false
    }

    /// The runs the volume names that are not installed yet, ascending. The
    /// default is none.
    ///
    /// # Errors
    /// Whatever reading the lazy state reports.
    fn pending_runs(&self) -> Result<Vec<RunId>> {
        Ok(Vec::new())
    }

    /// Installs run `id` of `len` bytes read through `src`: staged, verified
    /// (every block checksum, the run id, the entry count, the run hash),
    /// renamed, then one manifest swap that also removes `id` from the pending
    /// list. A run that fails a check is refused and nothing is installed.
    /// The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default; `Corrupt` for a run that fails a check.
    fn adopt_run(&self, id: RunId, len: u64, src: &mut dyn RunSource) -> Result<RunRef> {
        let _ = (id, len, src);
        Err(Error::Unsupported {
            what: "adopt_run: this index is never lazy",
        })
    }

    /// Installs the run file `index/<id>` that is already on this host (an
    /// earlier pass renamed it and died before the manifest swap), verified in
    /// place: every block checksum, the run id, the entry count and the run
    /// hash, with no second copy staged. Then one manifest swap that also
    /// removes `id` from the pending list. A run already installed is
    /// returned as it is. The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default; `NotFound` when there is no such file;
    /// `Corrupt` for a file that fails a check (it is left as it is);
    /// `Refused` when `id` is not pending.
    fn adopt_local_run(&self, id: RunId) -> Result<RunRef> {
        let _ = id;
        Err(Error::Unsupported {
            what: "adopt_local_run: this index is never lazy",
        })
    }

    /// Writes one run from the entries of `footers` (each pair a segment and
    /// its verified footer, at most [`ABSORB_MAX_FOOTERS`]) and installs it in
    /// one manifest swap, then compacts like `persist`, so the run count stays
    /// inside the level policy. The run `covers` every segment of the batch.
    /// The entries are [`Confirm::Hinted`], never `Verified`: an entry of a
    /// footer nobody read the extent of must be confirmed at the extent before
    /// use. In a batch the newest segment wins, and an id already resolved to
    /// the same or a newer segment is skipped. When nothing is left to write
    /// the segments leave the `absorb` list in one swap instead. Returns the
    /// entries written. The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default; `Invalid` for more than [`ABSORB_MAX_FOOTERS`]
    /// footers or one segment twice; `Corrupt` for a footer whose object id is
    /// not its segment.
    fn absorb(&self, footers: &[(SegId, FooterBody)]) -> Result<u64> {
        let _ = footers;
        Err(Error::Unsupported {
            what: "absorb: this index is never lazy",
        })
    }

    /// The segments whose footers the lazy index still has to absorb:
    /// those of `window` (the segments the volume's local commits name) and of
    /// the `absorb` list that no installed run covers, ascending. A segment an
    /// [`absorb`](Self::absorb) call found fully superseded leaves the list
    /// without being covered; a caller that passes `window` remembers what it
    /// absorbed itself. The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default.
    fn absorb_todo(&self, window: &[SegId]) -> Result<Vec<SegId>> {
        let _ = window;
        Err(Error::Unsupported {
            what: "absorb_todo: this index is never lazy",
        })
    }

    /// Replaces the whole index by the lazy state: `pending` (strictly
    /// ascending) are the runs to fetch and `absorb` (strictly ascending) the
    /// segments whose footers must be indexed. The mode becomes
    /// [`IndexMode::Lazy`]. The old timeline goes: installed runs (their files
    /// are removed), the memtable, and the condemned and dropped flags. No
    /// older manifest generation is left to fall back to. The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default; `Invalid` for lists out of order.
    fn replace_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        let _ = (pending, absorb);
        Err(Error::Unsupported {
            what: "replace_pending: this index is never lazy",
        })
    }

    /// Adds to the lazy state what is missing from it: every run of `pending`
    /// that is neither installed nor pending, and every segment of `absorb`
    /// not already listed, then sets the mode to [`IndexMode::Lazy`]. A
    /// superset is safe. The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default; `Invalid` for lists out of order.
    fn ensure_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        let _ = (pending, absorb);
        Err(Error::Unsupported {
            what: "ensure_pending: this index is never lazy",
        })
    }

    /// Ends the lazy state in one manifest swap. Allowed only when no run is
    /// pending and every segment of the `absorb` list is covered by an
    /// installed run; otherwise `Refused`. The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default; `Refused` while work is outstanding.
    fn finish_lazy(&self) -> Result<()> {
        Err(Error::Unsupported {
            what: "finish_lazy: this index is never lazy",
        })
    }

    /// [`catch_up`](Self::catch_up) for a volume whose segments may live in a
    /// bucket: it inserts the entries of the footers of `segments` that the
    /// manifest does not cover and nothing else. It never drops an entry and
    /// never retires a segment, and a `NotFound` footer is an error to the
    /// caller. The default refuses.
    ///
    /// # Errors
    /// `Unsupported` by default; `NotFound` from `footers`.
    fn catch_up_local(
        &self,
        segments: &[SegId],
        footers: &dyn SegmentFooters,
    ) -> Result<CatchUpReport> {
        let _ = (segments, footers);
        Err(Error::Unsupported {
            what: "catch_up_local: this index has no remote tier",
        })
    }

    /// Bytes of run files being staged (`index/<id>.tmp`) that `all_runs` does
    /// not list, so the space ledger can count them: the whole length a run
    /// will have, from the first byte. The default is 0.
    ///
    /// # Errors
    /// Whatever listing the directory reports; the caller then leaves the
    /// ledger alone.
    fn staged_bytes(&self) -> Result<u64> {
        Ok(0)
    }
}
