//! [`MemIndex`]: the chunk index in memory, with persisted runs.
//!
//! It models the parts of the LSM the callers can observe:
//!
//! * a **live table** (id to hint) plus a set of **dirty** entries that are in
//!   the memtable only: new inserts, relocations and entries ingested by
//!   `catch_up` or `rebuild`;
//! * `persist(upto_seg)` writes the dirty entries whose segment is
//!   `<= upto_seg` as one **run** (an id from the shared allocator, named in the
//!   manifest at once); relocated entries to a higher segment stay in memory;
//! * the **manifest** names runs and holds the condemned set and the dropped
//!   segments, all durable the moment they are written;
//! * [`MemIndex::image`] and [`MemIndex::from_image`] model a crash and
//!   reopen: the memtable is lost, the live table is rebuilt from the runs the
//!   manifest names (newest run wins), and every hit from it is
//!   [`Confirm::Hinted`]. Hits from entries inserted in this process are
//!   [`Confirm::Verified`].
//!
//! Fault points (see [`Faults`]): `index.persist.before_run`,
//! `index.persist.before_manifest` (the run file exists but the manifest does
//! not name it, so `all_runs` lists it and `runs` does not),
//! `index.persist.after`, `index.condemn.before`, `index.drop.before`,
//! `index.delete_run.before`.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use lunix_format::segment::FooterBody;
use lunix_format::{ChunkId, Hint, IdPrefix, RunId, SegId};
use lunix_iface::index::{
    CatchUpReport, ChunkIndex, Confirm, DedupHit, IndexMode, IndexedChunk, RunRef, RunSource,
    ABSORB_MAX_FOOTERS,
};
use lunix_iface::store::{IdAllocator, SegmentFooters};
use lunix_iface::{Error, ErrorKind, Result};

use crate::faults::Faults;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

const RUN_FIXED: u64 = 64;
const RUN_ENTRY: u64 = 48;

#[derive(Clone, Copy, Debug)]
struct Live {
    hint: Hint,
    confirm: Confirm,
    dirty: bool,
}

#[derive(Clone, Debug)]
struct RunFile {
    entries: Vec<(ChunkId, Hint)>,
    /// Segments the run accounts for: what its entries name, plus the
    /// segments of an absorb batch (also those whose entries were superseded).
    covered: BTreeSet<u64>,
}

impl RunFile {
    fn size(&self) -> u64 {
        RUN_FIXED + RUN_ENTRY * self.entries.len() as u64
    }
}

impl IndexImage {
    /// The raw ids of the run files, ascending.
    pub fn run_ids(&self) -> Vec<u64> {
        self.manifest.clone()
    }

    /// The image a new host derives from the runs a tip names (`runs`, raw run
    /// ids): only those run files, in the old order, with none of the old
    /// host's `dropped`, condemned or lazy state. A hint into a segment that is
    /// gone stays an entry, as it does in a real run (49 S8).
    pub fn of_runs(&self, runs: &[u64]) -> IndexImage {
        let keep: BTreeSet<u64> = runs.iter().copied().collect();
        IndexImage {
            files: self
                .files
                .iter()
                .filter(|(id, _)| keep.contains(id))
                .map(|(id, f)| (*id, f.clone()))
                .collect(),
            manifest: self
                .manifest
                .iter()
                .copied()
                .filter(|id| keep.contains(id))
                .collect(),
            ..IndexImage::default()
        }
    }
}

/// What survives a crash of a [`MemIndex`].
#[derive(Clone, Debug, Default)]
pub struct IndexImage {
    files: BTreeMap<u64, RunFile>,
    /// Ascending by id.
    manifest: Vec<u64>,
    condemned: BTreeSet<u64>,
    dropped: BTreeSet<u64>,
    /// The lazy state of an imported volume, as the real manifest keeps it.
    pending: BTreeSet<u64>,
    absorb: BTreeSet<u64>,
    lazy: bool,
    lost: bool,
}

#[derive(Default)]
struct State {
    live: HashMap<ChunkId, Live>,
    image: IndexImage,
}

/// The in-memory chunk index.
pub struct MemIndex {
    ids: Arc<dyn IdAllocator>,
    state: Mutex<State>,
    faults: Faults,
    /// Calls of the batch updates, for tests that count them.
    batches: BatchCalls,
    /// The dedup scope (`ChunkIndex::set_dedup_scope`); a reopen loses it.
    scope: AtomicU64,
    /// The dedup floor (`ChunkIndex::set_dedup_floor_epoch`); a reopen loses it.
    floor: AtomicU64,
    /// The segments vouched for dedup; a reopen loses them.
    vouched: Mutex<BTreeSet<SegId>>,
}

#[derive(Default)]
struct BatchCalls {
    condemn: AtomicU64,
    retire: AtomicU64,
    uncondemn: AtomicU64,
    /// Calls of the single-segment `mark_condemned`, `unmark_condemned` and
    /// `drop_segment`.
    singles: AtomicU64,
}

impl std::fmt::Debug for MemIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = lock(&self.state);
        f.debug_struct("MemIndex")
            .field("entries", &st.live.len())
            .field("runs", &st.image.manifest)
            .finish()
    }
}

fn insert_ascending(v: &mut Vec<u64>, raw: u64) {
    let at = v.partition_point(|x| *x < raw);
    v.insert(at, raw);
}

fn run_id(raw: u64) -> Result<RunId> {
    Ok(RunId::from_raw(raw)?)
}

/// Reads a run in the format of [`MemIndex::run_bytes`].
fn parse_run(bytes: &[u8]) -> Result<RunFile> {
    let bad = |detail: &'static str| Error::Corrupt {
        what: "testkit run",
        detail,
    };
    let magic = b"lunix-testkit-run";
    if bytes.len() < 64 || &bytes[..magic.len()] != magic {
        return Err(bad("header"));
    }
    let n = u64::from_le_bytes(bytes[56..64].try_into().map_err(|_| bad("count"))?);
    let n = usize::try_from(n).map_err(|_| bad("count"))?;
    if n.checked_mul(48).and_then(|b| b.checked_add(64)) != Some(bytes.len()) {
        return Err(bad("length differs from the count"));
    }
    let mut entries: Vec<(ChunkId, Hint)> = Vec::with_capacity(n);
    let (recs, _) = bytes[64..].as_chunks::<48>();
    for rec in recs {
        let id: [u8; 32] = rec[..32].try_into().map_err(|_| bad("id"))?;
        let hint = Hint::decode(&rec[32..]).map_err(|_| bad("hint"))?;
        if entries.last().is_some_and(|(p, _)| p.as_bytes() >= &id) {
            return Err(bad("ids must strictly ascend"));
        }
        entries.push((ChunkId(id), hint));
    }
    let covered = entries.iter().map(|(_, h)| h.seg.raw()).collect();
    Ok(RunFile { entries, covered })
}

impl MemIndex {
    /// The run file as bytes (`size_bytes` of its `RunRef` long): a 64-byte
    /// header (magic, entry count) and 48 bytes per entry (chunk id, hint),
    /// for the tests that publish it. `None` when there is no such file.
    pub fn run_bytes(&self, id: RunId) -> Option<Vec<u8>> {
        let st = lock(&self.state);
        let f = st.image.files.get(&id.raw())?;
        Some(Self::encode_run(&f.entries))
    }

    /// `entries` (ascending by id) in the format of [`run_bytes`](Self::run_bytes),
    /// for the tests that serve a run from a fake bucket.
    pub fn encode_run(entries: &[(ChunkId, Hint)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + 48 * entries.len());
        out.extend_from_slice(b"lunix-testkit-run");
        out.resize(56, 0);
        out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        for (id, hint) in entries {
            out.extend_from_slice(id.as_bytes());
            hint.encode(&mut out);
        }
        out
    }
}

impl MemIndex {
    /// An empty index; run ids come from `ids` (share the store's allocator).
    pub fn new(ids: Arc<dyn IdAllocator>) -> Self {
        Self::from_image(ids, &IndexImage::default())
    }

    /// How many times `mark_condemned_all` and `retire_segments` were called.
    pub fn batch_calls(&self) -> (u64, u64) {
        (
            self.batches.condemn.load(Ordering::Relaxed),
            self.batches.retire.load(Ordering::Relaxed),
        )
    }

    /// How many times `unmark_condemned_all` was called.
    pub fn uncondemn_calls(&self) -> u64 {
        self.batches.uncondemn.load(Ordering::Relaxed)
    }

    /// How many times the single-segment `mark_condemned`, `unmark_condemned`
    /// and `drop_segment` were called (by anyone, the batch methods of this
    /// type excluded).
    pub fn single_calls(&self) -> u64 {
        self.batches.singles.load(Ordering::Relaxed)
    }

    /// Opens a crash image: the live table is what the named runs hold.
    pub fn from_image(ids: Arc<dyn IdAllocator>, image: &IndexImage) -> Self {
        let mut live = HashMap::new();
        for raw in &image.manifest {
            if let Some(f) = image.files.get(raw) {
                for (id, hint) in &f.entries {
                    live.insert(
                        *id,
                        Live {
                            hint: *hint,
                            confirm: Confirm::Hinted,
                            dirty: false,
                        },
                    );
                }
            }
        }
        live.retain(|_, l| !image.dropped.contains(&l.hint.seg.raw()));
        // Runs on disk raise the allocator floor, as a directory scan would.
        if let Some(&max) = image.files.keys().next_back() {
            ids.observe(max);
        }
        Self {
            ids,
            state: Mutex::new(State {
                live,
                image: image.clone(),
            }),
            faults: Faults::default(),
            batches: BatchCalls::default(),
            scope: AtomicU64::new(0),
            floor: AtomicU64::new(0),
            vouched: Mutex::new(BTreeSet::new()),
        }
    }

    /// An empty index whose dedup scope is already `epoch` (the open of a
    /// volume with a backend).
    pub fn new_scoped(ids: Arc<dyn IdAllocator>, epoch: u64) -> Self {
        let index = Self::new(ids);
        index.set_dedup_scope(epoch);
        index
    }

    /// What a crash right now leaves (the memtable is lost). The index stays
    /// usable; callers drop it and open the image.
    pub fn image(&self) -> IndexImage {
        lock(&self.state).image.clone()
    }

    /// Plants an entry as if it had been read from a persisted run: `Hinted`,
    /// not dirty, and **not** in any run (a reopen loses it). For the dedup
    /// confirmation cases, where a run entry names the wrong extent.
    pub fn insert_hinted(&self, id: ChunkId, hint: Hint) {
        lock(&self.state).live.insert(
            id,
            Live {
                hint,
                confirm: Confirm::Hinted,
                dirty: false,
            },
        );
    }

    /// Marks the lazy state as possibly lost, as an open that found a damaged
    /// manifest does (`ChunkIndex::lost_state`).
    pub fn mark_lost(&self) {
        lock(&self.state).image.lost = true;
    }

    /// The segments still to be indexed (the `absorb` list), ascending.
    pub fn absorb_list(&self) -> Vec<SegId> {
        lock(&self.state)
            .image
            .absorb
            .iter()
            .filter_map(|&r| SegId::from_raw(r).ok())
            .collect()
    }

    /// The fault points of this index.
    pub fn faults(&self) -> &Faults {
        &self.faults
    }

    /// Entries in the memtable only.
    pub fn dirty_entries(&self) -> usize {
        lock(&self.state).live.values().filter(|l| l.dirty).count()
    }

    fn view(st: &State, id: &ChunkId, l: &Live) -> IndexedChunk {
        IndexedChunk {
            id: *id,
            hint: l.hint,
            condemned: st.image.condemned.contains(&l.hint.seg.raw()),
        }
    }
}

impl ChunkIndex for MemIndex {
    fn set_dedup_scope(&self, epoch: u64) {
        // As `LsmIndex`: a real raise drops the vouch of the earlier scope.
        let mut vouched = lock(&self.vouched);
        if self.scope.fetch_max(epoch, Ordering::SeqCst) < epoch {
            vouched.clear();
        }
    }

    fn vouch_for_dedup(&self, scope: u64, segs: &[SegId]) {
        // Replace, and drop a mark of another scope (see `LsmIndex`).
        let mut vouched = lock(&self.vouched);
        if self.scope.load(Ordering::SeqCst) != scope {
            return;
        }
        *vouched = segs.iter().copied().collect();
    }

    fn dedup_scope(&self) -> u64 {
        self.scope.load(Ordering::SeqCst)
    }

    fn set_dedup_floor_epoch(&self, epoch: u64) -> Result<()> {
        let _vouched = lock(&self.vouched);
        self.floor.fetch_max(epoch, Ordering::SeqCst);
        Ok(())
    }

    fn dedup_floor_epoch(&self) -> u64 {
        self.floor.load(Ordering::SeqCst)
    }

    fn mode(&self) -> IndexMode {
        if lock(&self.state).image.lazy {
            IndexMode::Lazy
        } else {
            IndexMode::Complete
        }
    }

    fn pending_runs(&self) -> Result<Vec<RunId>> {
        lock(&self.state)
            .image
            .pending
            .iter()
            .map(|&r| run_id(r))
            .collect()
    }

    fn lost_state(&self) -> bool {
        lock(&self.state).image.lost
    }

    fn adopt_run(&self, id: RunId, len: u64, src: &mut dyn RunSource) -> Result<RunRef> {
        self.faults.alive()?;
        if !lock(&self.state).image.pending.contains(&id.raw()) {
            return Err(Error::Refused {
                why: "adopt_run: the run is not pending",
            });
        }
        let mut bytes = Vec::new();
        src.read_range(0, len, &mut bytes)?;
        if bytes.len() as u64 != len {
            return Err(Error::Corrupt {
                what: "testkit run",
                detail: "a range came back with the wrong length",
            });
        }
        let file = parse_run(&bytes)?;
        let run = RunRef {
            id,
            size_bytes: file.size(),
            entries: file.entries.len() as u64,
        };
        let mut st = lock(&self.state);
        if !st.image.pending.remove(&id.raw()) {
            return Err(Error::Refused {
                why: "adopt_run: the run is no longer pending",
            });
        }
        // An older run: it fills what no newer entry holds, never overrides.
        for (cid, hint) in &file.entries {
            if !st.image.dropped.contains(&hint.seg.raw()) {
                st.live.entry(*cid).or_insert(Live {
                    hint: *hint,
                    confirm: Confirm::Hinted,
                    dirty: false,
                });
            }
        }
        st.image.files.insert(id.raw(), file);
        insert_ascending(&mut st.image.manifest, id.raw());
        Ok(run)
    }

    fn absorb(&self, footers: &[(SegId, FooterBody)]) -> Result<u64> {
        self.faults.alive()?;
        if footers.is_empty() {
            return Ok(0);
        }
        if footers.len() > ABSORB_MAX_FOOTERS {
            return Err(Error::invalid(
                "absorb takes more footers than ABSORB_MAX_FOOTERS",
            ));
        }
        let mut order: Vec<&(SegId, FooterBody)> = footers.iter().collect();
        order.sort_unstable_by_key(|(s, _)| *s);
        if order.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(Error::invalid("absorb names a segment twice"));
        }
        let mut picks: BTreeMap<ChunkId, Hint> = BTreeMap::new();
        for (seg, fb) in &order {
            if fb.object_id != *seg {
                return Err(Error::Corrupt {
                    what: "segment footer",
                    detail: "object id differs from the segment",
                });
            }
            for e in &fb.entries {
                picks.insert(
                    e.chunk_id,
                    Hint {
                        seg: *seg,
                        off: e.off,
                        clen: e.clen,
                    },
                );
            }
        }
        let segs: BTreeSet<u64> = order.iter().map(|(s, _)| s.raw()).collect();
        let mut st = lock(&self.state);
        picks.retain(|id, h| st.live.get(id).is_none_or(|l| l.hint.seg < h.seg));
        if picks.is_empty() {
            for s in &segs {
                st.image.absorb.remove(s);
            }
            return Ok(0);
        }
        drop(st);
        let id = self.ids.allocate()?;
        let entries: Vec<(ChunkId, Hint)> = picks.into_iter().collect();
        let n = entries.len() as u64;
        let mut st = lock(&self.state);
        for (cid, hint) in &entries {
            st.live.insert(
                *cid,
                Live {
                    hint: *hint,
                    confirm: Confirm::Hinted,
                    dirty: false,
                },
            );
        }
        st.image.files.insert(
            id.raw(),
            RunFile {
                entries,
                covered: segs,
            },
        );
        insert_ascending(&mut st.image.manifest, id.raw());
        Ok(n)
    }

    fn absorb_todo(&self, window: &[SegId]) -> Result<Vec<SegId>> {
        self.faults.alive()?;
        let st = lock(&self.state);
        let covered: BTreeSet<u64> = st
            .image
            .manifest
            .iter()
            .filter_map(|r| st.image.files.get(r))
            .flat_map(|f| f.covered.iter().copied())
            .collect();
        Ok(window
            .iter()
            .map(|s| s.raw())
            .chain(st.image.absorb.iter().copied())
            .filter(|s| !covered.contains(s))
            .collect::<BTreeSet<u64>>()
            .into_iter()
            .filter_map(|r| SegId::from_raw(r).ok())
            .collect())
    }

    fn ensure_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        self.faults.alive()?;
        if pending.windows(2).any(|w| w[0] >= w[1]) || absorb.windows(2).any(|w| w[0] >= w[1]) {
            return Err(Error::invalid("lazy lists must strictly ascend"));
        }
        let mut st = lock(&self.state);
        let installed: BTreeSet<u64> = st.image.manifest.iter().copied().collect();
        for r in pending {
            if !installed.contains(&r.raw()) {
                st.image.pending.insert(r.raw());
            }
        }
        st.image.absorb.extend(absorb.iter().map(|s| s.raw()));
        st.image.lazy = true;
        st.image.lost = false;
        Ok(())
    }

    fn finish_lazy(&self) -> Result<()> {
        self.faults.alive()?;
        let mut st = lock(&self.state);
        if !st.image.lazy {
            return Ok(());
        }
        if st.image.lost || !st.image.pending.is_empty() {
            return Err(Error::Refused {
                why: "finish_lazy: runs are pending or the state may be lost",
            });
        }
        let covered: BTreeSet<u64> = st
            .image
            .manifest
            .iter()
            .filter_map(|r| st.image.files.get(r))
            .flat_map(|f| f.covered.iter().copied())
            .collect();
        if st.image.absorb.iter().any(|s| !covered.contains(s)) {
            return Err(Error::Refused {
                why: "finish_lazy: segments are not indexed yet",
            });
        }
        st.image.lazy = false;
        st.image.absorb.clear();
        Ok(())
    }

    fn catch_up_local(
        &self,
        segments: &[SegId],
        footers: &dyn SegmentFooters,
    ) -> Result<CatchUpReport> {
        self.faults.alive()?;
        let covered: BTreeSet<u64> = {
            let st = lock(&self.state);
            st.image
                .manifest
                .iter()
                .filter_map(|r| st.image.files.get(r))
                .flat_map(|f| f.covered.iter().copied())
                .collect()
        };
        let mut order: Vec<SegId> = segments.to_vec();
        order.sort_unstable();
        order.dedup();
        let mut report = CatchUpReport::default();
        for seg in order.into_iter().filter(|s| !covered.contains(&s.raw())) {
            // `NotFound` is the caller's error: nothing is dropped here.
            let footer = footers.segment_footer(seg)?;
            let mut st = lock(&self.state);
            for e in &footer.entries {
                if st.live.get(&e.chunk_id).is_none_or(|l| l.hint.seg < seg) {
                    st.live.insert(
                        e.chunk_id,
                        Live {
                            hint: Hint {
                                seg,
                                off: e.off,
                                clen: e.clen,
                            },
                            confirm: Confirm::Verified,
                            dirty: true,
                        },
                    );
                    report.inserted += 1;
                }
            }
        }
        Ok(report)
    }

    fn replace_pending(&self, pending: &[RunId], absorb: &[lunix_format::SegId]) -> Result<()> {
        self.faults.alive()?;
        if pending.windows(2).any(|w| w[0] >= w[1]) || absorb.windows(2).any(|w| w[0] >= w[1]) {
            return Err(Error::invalid("lazy lists must strictly ascend"));
        }
        let mut st = lock(&self.state);
        for raw in std::mem::take(&mut st.image.manifest) {
            st.image.files.remove(&raw);
        }
        st.live.clear();
        st.image.condemned.clear();
        st.image.dropped.clear();
        st.image.pending = pending.iter().map(|r| r.raw()).collect();
        st.image.absorb = absorb.iter().map(|s| s.raw()).collect();
        st.image.lazy = true;
        st.image.lost = false;
        Ok(())
    }

    fn get_for_dedup(&self, id: &ChunkId) -> Result<Option<DedupHit>> {
        self.faults.alive()?;
        let hit = {
            let st = lock(&self.state);
            st.live.get(id).and_then(|l| {
                (!st.image.condemned.contains(&l.hint.seg.raw())).then_some(DedupHit {
                    hint: l.hint,
                    confirm: l.confirm,
                })
            })
        };
        // The gate of `LsmIndex::get_for_dedup`, on the copy answered.
        Ok(hit.filter(|h| {
            let vouched = lock(&self.vouched);
            let seg = h.hint.seg;
            seg.epoch() >= self.floor.load(Ordering::SeqCst)
                && (seg.epoch() >= self.scope.load(Ordering::SeqCst) || vouched.contains(&seg))
        }))
    }

    fn get(&self, id: &ChunkId) -> Result<Option<IndexedChunk>> {
        self.faults.alive()?;
        let st = lock(&self.state);
        Ok(st.live.get(id).map(|l| Self::view(&st, id, l)))
    }

    fn get_by_prefix(&self, prefix: &IdPrefix) -> Result<Vec<IndexedChunk>> {
        self.faults.alive()?;
        if prefix.as_bytes().is_empty() {
            return Err(Error::Unsupported {
                what: "prefix lookup on an id_len 0 volume",
            });
        }
        let st = lock(&self.state);
        let mut found: Vec<_> = st
            .live
            .iter()
            .filter(|(id, _)| prefix.matches(id))
            .map(|(id, l)| Self::view(&st, id, l))
            .collect();
        found.sort_by_key(|c| c.id);
        Ok(found)
    }

    fn insert(&self, id: ChunkId, hint: Hint) -> Result<()> {
        self.faults.alive()?;
        lock(&self.state).live.insert(
            id,
            Live {
                hint,
                confirm: Confirm::Verified,
                dirty: true,
            },
        );
        Ok(())
    }

    fn relocate(&self, id: &ChunkId, old: &Hint, new: &Hint) -> Result<bool> {
        self.faults.alive()?;
        let mut st = lock(&self.state);
        match st.live.get_mut(id) {
            Some(l) if l.hint == *old => {
                *l = Live {
                    hint: *new,
                    confirm: Confirm::Verified,
                    dirty: true,
                };
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn mark_condemned(&self, seg: SegId) -> Result<()> {
        self.batches.singles.fetch_add(1, Ordering::Relaxed);
        self.faults.point("index.condemn.before")?;
        lock(&self.state).image.condemned.insert(seg.raw());
        Ok(())
    }

    fn mark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        self.batches.condemn.fetch_add(1, Ordering::Relaxed);
        if segs.is_empty() {
            return Ok(());
        }
        // One durable update: all or none.
        self.faults.point("index.condemn.before")?;
        let mut st = lock(&self.state);
        st.image.condemned.extend(segs.iter().map(|s| s.raw()));
        Ok(())
    }

    fn retire_segments(&self, segs: &[SegId]) -> Result<()> {
        self.batches.retire.fetch_add(1, Ordering::Relaxed);
        if segs.is_empty() {
            return Ok(());
        }
        // One durable update: the entries go and the flags clear together.
        self.faults.point("index.drop.before")?;
        let mut st = lock(&self.state);
        let gone: BTreeSet<SegId> = segs.iter().copied().collect();
        st.live.retain(|_, l| !gone.contains(&l.hint.seg));
        for seg in &gone {
            st.image.dropped.insert(seg.raw());
            st.image.condemned.remove(&seg.raw());
        }
        Ok(())
    }

    fn unmark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        self.batches.uncondemn.fetch_add(1, Ordering::Relaxed);
        if segs.is_empty() {
            return Ok(());
        }
        self.faults.point("index.condemn.before")?;
        let mut st = lock(&self.state);
        for s in segs {
            st.image.condemned.remove(&s.raw());
        }
        Ok(())
    }

    fn unmark_condemned(&self, seg: SegId) -> Result<()> {
        self.batches.singles.fetch_add(1, Ordering::Relaxed);
        self.faults.point("index.condemn.before")?;
        lock(&self.state).image.condemned.remove(&seg.raw());
        Ok(())
    }

    fn condemned(&self) -> Result<Vec<SegId>> {
        self.faults.alive()?;
        lock(&self.state)
            .image
            .condemned
            .iter()
            .map(|&r| Ok(SegId::from_raw(r)?))
            .collect()
    }

    fn drop_segment(&self, seg: SegId) -> Result<()> {
        self.batches.singles.fetch_add(1, Ordering::Relaxed);
        self.faults.point("index.drop.before")?;
        let mut st = lock(&self.state);
        st.live.retain(|_, l| l.hint.seg != seg);
        st.image.dropped.insert(seg.raw());
        Ok(())
    }

    fn persist(&self, upto_seg: SegId) -> Result<Vec<RunRef>> {
        self.faults.alive()?;
        let mut st = lock(&self.state);
        let mut entries: Vec<(ChunkId, Hint)> = st
            .live
            .iter()
            .filter(|(_, l)| l.dirty && l.hint.seg <= upto_seg)
            .map(|(id, l)| (*id, l.hint))
            .collect();
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        entries.sort_by_key(|e| e.0);
        drop(st);
        self.faults.point("index.persist.before_run")?;
        let id = self.ids.allocate()?;
        let covered = entries.iter().map(|(_, h)| h.seg.raw()).collect();
        let file = RunFile { entries, covered };
        let run = RunRef {
            id,
            size_bytes: file.size(),
            entries: file.entries.len() as u64,
        };
        st = lock(&self.state);
        st.image.files.insert(id.raw(), file);
        drop(st);
        self.faults.point("index.persist.before_manifest")?;
        st = lock(&self.state);
        insert_ascending(&mut st.image.manifest, id.raw());
        for (cid, hint) in st
            .image
            .files
            .get(&id.raw())
            .map(|f| f.entries.clone())
            .unwrap_or_default()
        {
            if let Some(l) = st.live.get_mut(&cid) {
                if l.hint == hint {
                    l.dirty = false;
                }
            }
        }
        drop(st);
        self.faults.point("index.persist.after")?;
        Ok(vec![run])
    }

    fn runs(&self) -> Result<Vec<RunRef>> {
        self.faults.alive()?;
        let st = lock(&self.state);
        // Installed runs and pending ids, strictly ascending (a FULL names
        // both).
        let mut all: BTreeMap<u64, (u64, u64)> = st
            .image
            .manifest
            .iter()
            .filter_map(|raw| st.image.files.get(raw).map(|f| (raw, f)))
            .map(|(&raw, f)| (raw, (f.size(), f.entries.len() as u64)))
            .collect();
        for &raw in &st.image.pending {
            all.entry(raw).or_insert((0, 0));
        }
        all.into_iter()
            .map(|(raw, (size_bytes, entries))| {
                Ok(RunRef {
                    id: run_id(raw)?,
                    size_bytes,
                    entries,
                })
            })
            .collect()
    }

    fn all_runs(&self) -> Result<Vec<RunRef>> {
        self.faults.alive()?;
        lock(&self.state)
            .image
            .files
            .iter()
            .map(|(&raw, f)| {
                Ok(RunRef {
                    id: run_id(raw)?,
                    size_bytes: f.size(),
                    entries: f.entries.len() as u64,
                })
            })
            .collect()
    }

    fn catch_up(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<CatchUpReport> {
        self.faults.alive()?;
        let mut report = CatchUpReport::default();
        // Entries of segments that no longer exist are dropped, whether or not
        // the caller names them.
        let held: BTreeSet<SegId> = lock(&self.state)
            .live
            .values()
            .map(|l| l.hint.seg)
            .collect();
        let mut gone = Vec::new();
        for seg in held {
            match footers.segment_footer(seg) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => gone.push(seg),
                Err(e) => return Err(e),
            }
        }
        {
            let mut st = lock(&self.state);
            for seg in &gone {
                let before = st.live.len();
                st.live.retain(|_, l| l.hint.seg != *seg);
                report.dropped += (before - st.live.len()) as u64;
                st.image.dropped.insert(seg.raw());
            }
        }
        let mut order: Vec<SegId> = segments.to_vec();
        order.sort_unstable();
        order.dedup();
        for seg in order {
            let footer = match footers.segment_footer(seg) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let mut st = lock(&self.state);
            for e in &footer.entries {
                if let Entry::Vacant(slot) = st.live.entry(e.chunk_id) {
                    slot.insert(Live {
                        hint: Hint {
                            seg,
                            off: e.off,
                            clen: e.clen,
                        },
                        confirm: Confirm::Verified,
                        dirty: true,
                    });
                    report.inserted += 1;
                }
            }
        }
        Ok(report)
    }

    fn rebuild(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<()> {
        self.faults.alive()?;
        if lock(&self.state).image.lazy || lock(&self.state).image.lost || footers.has_remote_tier()
        {
            return Err(Error::Unsupported {
                what: "rebuild of a lazy index or of a volume with a remote tier",
            });
        }
        let mut order: Vec<SegId> = segments.to_vec();
        order.sort_unstable();
        order.dedup();
        let mut live = HashMap::new();
        for seg in order {
            let footer = match footers.segment_footer(seg) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for e in &footer.entries {
                live.insert(
                    e.chunk_id,
                    Live {
                        hint: Hint {
                            seg,
                            off: e.off,
                            clen: e.clen,
                        },
                        confirm: Confirm::Verified,
                        dirty: false,
                    },
                );
            }
        }
        // As the real index: the new run first, then one manifest swap (an
        // interrupted rebuild never leaves an empty manifest); the old run
        // files stay for GC.
        let mut entries: Vec<(ChunkId, Hint)> = live.iter().map(|(id, l)| (*id, l.hint)).collect();
        entries.sort_by_key(|e| e.0);
        let run = if entries.is_empty() {
            None
        } else {
            let id = self.ids.allocate()?;
            let covered = entries.iter().map(|(_, h)| h.seg.raw()).collect();
            lock(&self.state)
                .image
                .files
                .insert(id.raw(), RunFile { entries, covered });
            Some(id.raw())
        };
        let mut st = lock(&self.state);
        st.live = live;
        st.image.manifest = run.into_iter().collect();
        st.image.dropped.clear();
        Ok(())
    }

    fn delete_run(&self, run: RunRef) -> Result<u64> {
        self.faults.point("index.delete_run.before")?;
        let mut st = lock(&self.state);
        st.image.manifest.retain(|&r| r != run.id.raw());
        Ok(st.image.files.remove(&run.id.raw()).map_or(0, |f| f.size()))
    }

    fn iter_entries(&self, f: &mut dyn FnMut(&IndexedChunk)) -> Result<()> {
        self.faults.alive()?;
        let st = lock(&self.state);
        let mut all: Vec<_> = st
            .live
            .iter()
            .map(|(id, l)| Self::view(&st, id, l))
            .collect();
        all.sort_by_key(|c| c.id);
        for c in &all {
            f(c);
        }
        Ok(())
    }
}

#[cfg(test)]
mod lazy_contract {
    use super::*;
    use lunix_format::segment::{ContainerKind, FooterBody, FooterEntry};
    use lunix_format::{Codec, WriteSeq};
    use lunix_iface::contract::index::{IndexFixture, LazyIndexFixture};

    use crate::MemIds;

    #[derive(Default)]
    struct Footers(HashMap<SegId, FooterBody>);

    impl SegmentFooters for Footers {
        fn segment_footer(&self, seg: SegId) -> Result<FooterBody> {
            self.0.get(&seg).cloned().ok_or(Error::not_found("segment"))
        }
    }

    struct Fix {
        ids: Arc<MemIds>,
        index: MemIndex,
        footers: Footers,
    }

    impl Fix {
        fn new() -> Self {
            let ids = Arc::new(MemIds::new());
            Self {
                index: MemIndex::new(ids.clone()),
                ids,
                footers: Footers::default(),
            }
        }
    }

    impl IndexFixture for Fix {
        fn index(&self) -> &dyn ChunkIndex {
            &self.index
        }

        fn footers(&self) -> &dyn SegmentFooters {
            &self.footers
        }

        fn add_segment(&mut self, seg: SegId, entries: &[(ChunkId, Hint)]) {
            let mut es: Vec<FooterEntry> = entries
                .iter()
                .map(|(id, h)| FooterEntry {
                    chunk_id: *id,
                    off: h.off,
                    clen: h.clen,
                    ulen: h.clen,
                    codec: Codec::Raw,
                })
                .collect();
            es.sort_by_key(|e| (e.chunk_id, e.off));
            self.footers.0.insert(
                seg,
                FooterBody {
                    container_kind: ContainerKind::Segment,
                    object_id: seg,
                    extents_len: 1 << 20,
                    write_seq_lo: WriteSeq(0),
                    write_seq_hi: WriteSeq(0),
                    seg_hash: [0; 32],
                    entries: es,
                    dict_ids: Vec::new(),
                },
            );
        }

        fn reopen(&mut self) {
            let image = self.index.image();
            self.index = MemIndex::from_image(self.ids.clone() as Arc<dyn IdAllocator>, &image);
        }
    }

    lunix_iface::contract_index_dedup_suite!(contract_dedup, Fix::new);

    /// The floor refuses an earlier epoch even when it is vouched, only
    /// rises, and an un-condemn does not lift it (as `LsmIndex`).
    #[test]
    fn the_floor_refuses_an_earlier_epoch_vouched_or_not() {
        use lunix_format::{ChunkId, Hint, ObjId};
        let ix = MemIndex::new_scoped(Arc::new(MemIds::new()), 2);
        let hint = |e, s| Hint {
            seg: ObjId::new(e, s).expect("seg"),
            off: 0,
            clen: 100,
        };
        let (old, new) = (ChunkId([1; 32]), ChunkId([2; 32]));
        ix.insert(old, hint(1, 5)).expect("insert");
        ix.insert(new, hint(2, 6)).expect("insert");
        ix.vouch_for_dedup(2, &[ObjId::new(1, 5).expect("seg")]);
        assert!(ix.get_for_dedup(&old).expect("dedup").is_some(), "control");
        ix.set_dedup_floor_epoch(2).expect("floor");
        ix.set_dedup_floor_epoch(1).expect("lower");
        assert_eq!(ix.dedup_floor_epoch(), 2);
        assert!(ix.get_for_dedup(&old).expect("dedup").is_none());
        assert!(ix.get_for_dedup(&new).expect("dedup").is_some());
        ix.mark_condemned(ObjId::new(1, 5).expect("seg"))
            .expect("flag");
        ix.unmark_condemned(ObjId::new(1, 5).expect("seg"))
            .expect("unflag");
        assert!(
            ix.get_for_dedup(&old).expect("dedup").is_none(),
            "an un-condemn does not lift the floor"
        );
    }

    #[test]
    fn new_scoped_starts_at_the_epoch() {
        let ix = MemIndex::new_scoped(Arc::new(MemIds::new()), 4);
        assert_eq!(ix.dedup_scope(), 4);
        ix.set_dedup_scope(2);
        assert_eq!(ix.dedup_scope(), 4);
    }

    impl LazyIndexFixture for Fix {
        fn run_bytes(
            &self,
            _id: RunId,
            entries: &[(ChunkId, Hint)],
            _covered: &[SegId],
        ) -> Vec<u8> {
            let mut es = entries.to_vec();
            es.sort_by_key(|e| e.0);
            MemIndex::encode_run(&es)
        }
    }

    lunix_iface::contract_index_lazy_suite!(contract_index_lazy, Fix::new);
}
