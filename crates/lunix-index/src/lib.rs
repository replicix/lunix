//! The chunk index: chunk id to the extent that holds it (DESIGN section 7
//! "Chunk index", ADR-14), as an LSM of checksummed runs plus a memtable.
//!
//! # Shape
//!
//! * **Memtable**: ids inserted since the last [`persist`](ChunkIndex::persist),
//!   built from sealed segments in this process, so its hits are
//!   [`Confirm::Verified`]. It also holds relocated entries until the segment
//!   they name is named by a durable commit.
//! * **Runs** `index/<run:016x>` (on-disk-formats.md section 17): immutable,
//!   sorted, checksummed and never MAC'd. Each has a RAM filter (a Bloom filter
//!   keyed by `xxh3`) and a block directory, about 2.4 bytes per entry in all.
//!   A hit from a run is [`Confirm::Hinted`] (D17).
//! * **Manifest** `index/manifest` (+ `manifest.prev`): the runs in recency
//!   order, the condemned segments and the dropped segments, replaced
//!   atomically. It is local only and not a frozen format.
//!
//! # Lazy state
//!
//! A volume imported from a bucket starts with no runs: the manifest names
//! the runs to fetch (`pending`), the segments to index (`absorb`) and says
//! `lazy` ([`ChunkIndex::mode`]). A miss proves nothing while it is set. No
//! door may turn it off by accident: every fallback of `open` keeps the state
//! of the newest manifest that decodes, `seed_pending` and `replace_pending`
//! leave no older generation behind, a damaged manifest is remembered in
//! the durable `lost` bit ([`ChunkIndex::lost_state`]) until the engine
//! re-derives the state from the chain, and `rebuild` refuses.
//!
//! # The persist rule
//!
//! `persist(upto)` writes a run with, for every id, its newest known location
//! in a segment `<= upto`. A relocated entry whose new segment is above `upto`
//! stays in memory and the run gets the **previous** location instead (kept in
//! a per-id chain beside the memtable), so a crash before the new segment is
//! named by a commit leaves the old entry current and loses nothing. The
//! caller keeps the invariant of the trait: every existing segment `<= upto`
//! is named by a durable commit.
//!
//! # Recovery
//!
//! [`LsmIndex::open`] validates every run end to end. If the newest manifest or
//! one of its runs is damaged it falls back to the previous generation (and in
//! the worst case to an empty index) and says so in [`OpenReport`]; the caller
//! then runs [`catch_up`](ChunkIndex::catch_up) with the segment ids named by
//! the retained commit chain, which restores every entry of those segments from
//! their footers. The condemned set is taken from the newest manifest that
//! decodes, but a damaged manifest can lose a flag: the GC's own condemned
//! list (`state/gc/condemned`) is authoritative and must be re-applied by M17
//! after open.
//!
//! # Limits
//!
//! `rebuild` and `iter_entries` hold the memtable (rebuild) or a sorted copy of
//! it (iter) in RAM; compaction and run writing stream. After
//! `persist`, entries live only in runs, so later hits are `Hinted` even for
//! chunks this process just wrote.

#![forbid(unsafe_code)]

mod bloom;
mod manifest;
mod merge;
mod run;

#[cfg(test)]
mod get_many_tests;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use lunix_format::index_run::IndexEntry;
use lunix_format::segment::FooterBody;
use lunix_format::{ChunkId, Hint, IdLen, IdPrefix, ObjId, RunId, SegId};
use lunix_iface::crashpoint;
use lunix_iface::index::{
    ensure_ascending, ensure_prefixes_ascending, CatchUpReport, ChunkIndex, Confirm, DedupHit,
    IndexMode, IndexReadStats, IndexedChunk, RunRef, RunSource, ABSORB_MAX_FOOTERS,
};
use lunix_iface::store::{IdAllocator, SegmentFooters};
use lunix_iface::{Error, ErrorKind, Result};

use manifest::{Manifest, RunMeta};
use merge::{Merge, Source};
use run::{prefix_bounds, run_path, stage_remote, sync_dir, Reads, Run, RunWriter};

pub use run::check_remote_trailer;

/// Tuning that tests lower; the defaults are the documented ones.
#[derive(Clone, Copy, Debug)]
pub struct IndexOptions {
    /// Runs of one size level that are tolerated before the newest ones are
    /// merged into one (size-tiered compaction); the total is bounded by this
    /// times the number of levels in use (`find_window`). Documented value: 8.
    pub max_runs_per_level: usize,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            max_runs_per_level: 8,
        }
    }
}

/// What [`LsmIndex::open`] found.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct OpenReport {
    /// A manifest file (current or previous) decoded.
    pub manifest_found: bool,
    /// The generation now in force.
    pub generation: u64,
    /// The newest manifest or one of its runs was unusable and an older
    /// generation (or nothing) was used. The caller must `catch_up`.
    pub fell_back: bool,
    /// Runs that were named but failed validation.
    pub discarded_runs: Vec<RunId>,
    /// The open could not tell whether the lazy state (`pending`, `lazy`) of
    /// the newest manifest survived: it did not decode, or none did. The
    /// state of the newest manifest that decodes is kept; the engine
    /// re-derives the rest from the chain (`ChunkIndex::lost_state`).
    pub lazy_unknown: bool,
}

/// Hashes a chunk id with `xxh3`: ids are already hashes, but a volume with a
/// weak id function must not be able to degrade the table.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0 = xxhash_rust::xxh3::xxh3_64_with_seed(bytes, self.0);
    }

    // The slice length prefix carries no information for a fixed-size id.
    fn write_usize(&mut self, _: usize) {}
}

type Mem = HashMap<ChunkId, Hint, BuildHasherDefault<IdHasher>>;

#[derive(Default)]
struct Inner {
    mem: Mem,
    /// Superseded locations of ids in `mem`, oldest first (see the persist rule).
    shadow: HashMap<ChunkId, Vec<Hint>>,
    /// Oldest first.
    runs: Vec<Arc<Run>>,
    condemned: BTreeSet<SegId>,
    dropped: BTreeSet<SegId>,
    /// The lazy state of the manifest (`manifest.rs`), mirrored so that
    /// readers need not take `committed`. Ascending.
    pending: Vec<RunId>,
    lazy: bool,
    lost: bool,
}

/// The index over a directory. See the crate docs.
pub struct LsmIndex {
    dir: PathBuf,
    ids: Arc<dyn IdAllocator>,
    id_len: IdLen,
    opts: IndexOptions,
    /// Serialises every operation that writes files or replaces the manifest,
    /// and holds the manifest as it is on disk. Lock order: this, then `inner`.
    committed: Mutex<Manifest>,
    inner: RwLock<Inner>,
    report: OpenReport,
    /// What `get_many` read (`ChunkIndex::read_stats`).
    stats: ReadCounters,
    /// The dedup scope (`ChunkIndex::set_dedup_scope`): memory only.
    scope: AtomicU64,
    /// The dedup floor (`ChunkIndex::set_dedup_floor_epoch`): memory only.
    floor: AtomicU64,
    /// The segments vouched for dedup (`ChunkIndex::vouch_for_dedup`): memory
    /// only, the set of the last mark. A leaf lock: never held while taking
    /// another.
    vouched: Mutex<BTreeSet<SegId>>,
}

/// The cumulative counters behind `ChunkIndex::read_stats`.
#[derive(Default)]
struct ReadCounters {
    batches: AtomicU64,
    ids: AtomicU64,
    blocks: AtomicU64,
    bytes: AtomicU64,
}

/// The ways a batched lookup could be wrong (tests only): every one of them
/// must make the equality tests against `get` fail (B2 review M2).
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum IndexMutant {
    None,
    /// The newest run is not searched.
    SkipNewestRun,
    /// A run in the middle is not searched.
    SkipMiddleRun,
    /// An id answered by a newer run is searched in the older ones too and
    /// the older answer wins.
    OlderAfterNewer,
    /// A hit in a dropped segment falls through to an older run.
    FallThroughDropped,
    /// The memtable is not consulted.
    IgnoreMem,
    /// The block of an id is chosen with `<` instead of `<=` (an id equal to
    /// a block's first id is looked up in the block before).
    BoundaryLt,
    /// A coalesced read stops one block early.
    ShortWindow,
    /// The runs are cloned under one guard and the memtable probed under a
    /// second one (the torn snapshot): `TEAR` runs in between.
    Torn,
    /// `get_by_prefixes` does not search the newest run.
    PrefixSkipRun,
    /// `get_by_prefixes` does not look at the memtable.
    PrefixIgnoreMem,
}

#[cfg(test)]
thread_local! {
    pub(crate) static MUTANT: std::cell::Cell<IndexMutant> =
        const { std::cell::Cell::new(IndexMutant::None) };
    /// Called between the two guards of the `Torn` mutant.
    pub(crate) static TEAR: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
    /// Called by `absorb` at `"keep"` (inside the keep pass, before the first
    /// lookup) and `"after_keep"` (between the pass and the allocation of the
    /// run's id), with `committed` held.
    pub(crate) static ABSORB_HOOK: std::cell::RefCell<Option<AbsorbHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
type AbsorbHook = Box<dyn Fn(&'static str)>;

#[cfg(test)]
fn absorb_hook(at: &'static str) {
    ABSORB_HOOK.with(|h| {
        if let Some(f) = h.borrow().as_ref() {
            f(at);
        }
    });
}

/// A consistent copy of what a batched lookup needs besides the memtable.
struct Snap {
    runs: Vec<Arc<Run>>,
    dropped: BTreeSet<SegId>,
    condemned: BTreeSet<SegId>,
}

/// Appends `(i, id)` for every memtable id that starts with `prefixes[i]`
/// (`prefixes` ascend and have one length). One pass over the table: a bit
/// filter on the id's first 24 bits (about 1 id in 1 000 passes with 16 K
/// prefixes) saves the binary search for the rest.
fn probe_mem_prefixes(mem: &Mem, prefixes: &[IdPrefix], found: &mut Vec<(usize, ChunkId, Hint)>) {
    const FILTER_BITS: usize = 24;
    let key = |b: &[u8]| {
        (usize::from(b[0]) << 16 | usize::from(b[1]) << 8 | usize::from(b[2]))
            & ((1 << FILTER_BITS) - 1)
    };
    let mut filter = vec![0u64; (1 << FILTER_BITS) / 64];
    for p in prefixes {
        let k = key(p.as_bytes());
        filter[k / 64] |= 1 << (k % 64);
    }
    for (id, hint) in mem {
        let k = key(&id.0);
        if filter[k / 64] & (1 << (k % 64)) == 0 {
            continue;
        }
        if let Ok(i) = prefixes.binary_search_by(|p| p.as_bytes().cmp(&id.0[..p.as_bytes().len()]))
        {
            found.push((i, *id, *hint));
        }
    }
}

fn probe_mem(g: &Inner, ids: &[ChunkId]) -> Vec<Option<Hint>> {
    #[cfg(test)]
    if MUTANT.with(std::cell::Cell::get) == IndexMutant::IgnoreMem {
        return vec![None; ids.len()];
    }
    ids.iter().map(|id| g.mem.get(id).copied()).collect()
}

fn snapshot(g: &Inner) -> Snap {
    Snap {
        runs: g.runs.clone(),
        dropped: g.dropped.clone(),
        condemned: g.condemned.clone(),
    }
}

impl std::fmt::Debug for LsmIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LsmIndex")
            .field("dir", &self.dir)
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}

// What the durable steps did, in order (tests only): the power-loss model of
// `seed_pending_is_durable_before_it_returns` reads it.
#[cfg(test)]
thread_local! {
    pub(crate) static IO_LOG: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Records one durable step (compiled out of a release or non-test build).
pub(crate) fn note(_event: impl FnOnce() -> String) {
    #[cfg(test)]
    IO_LOG.with(|l| l.borrow_mut().push(_event()));
}

fn base_name(p: &Path) -> String {
    p.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    note(|| format!("fsync file {}", base_name(path)));
    Ok(())
}

/// What happens to the generation a swap replaces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Prev {
    /// It becomes `manifest.prev`, one generation to fall back to.
    Keep,
    /// No older generation is left to fall back to (M3.1): `manifest.prev` is
    /// removed before the new manifest is renamed into place, so a crash never
    /// brings the old timeline back after the new manifest is in place. Used
    /// where the old generation belongs to another timeline or predates the
    /// lazy state. A crash after the removal leaves the old manifest alone (a
    /// state the caller's next attempt replaces again), a crash before it
    /// leaves both.
    Drop,
}

/// Replaces the manifest durably, keeping the generation it replaces as
/// `manifest.prev`.
fn swap_manifest(dir: &Path, committed: &mut Manifest, new: Manifest) -> Result<()> {
    swap_manifest_with(dir, committed, new, Prev::Keep)
}

/// [`swap_manifest`] that leaves no older generation (`Prev::Drop`).
fn swap_manifest_fresh(dir: &Path, committed: &mut Manifest, new: Manifest) -> Result<()> {
    swap_manifest_with(dir, committed, new, Prev::Drop)
}

fn swap_manifest_with(
    dir: &Path,
    committed: &mut Manifest,
    mut new: Manifest,
    prev: Prev,
) -> Result<()> {
    new.generation = committed.generation.checked_add(1).ok_or(Error::Refused {
        why: "manifest generation exhausted",
    })?;
    let tmp = dir.join("manifest.tmp");
    write_synced(&tmp, &new.encode())?;
    crashpoint!("index.before_manifest_swap");
    match prev {
        Prev::Keep => {
            let prev_tmp = dir.join("manifest.prev.tmp");
            write_synced(&prev_tmp, &committed.encode())?;
            fs::rename(&prev_tmp, dir.join("manifest.prev"))?;
        }
        Prev::Drop => {
            match fs::remove_file(dir.join("manifest.prev")) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            sync_dir(dir)?;
        }
    }
    fs::rename(&tmp, dir.join("manifest"))?;
    note(|| "rename manifest.tmp -> manifest".to_owned());
    sync_dir(dir)?;
    crashpoint!("index.after_manifest_swap");
    *committed = new;
    Ok(())
}

/// The lists of the lazy state must be strictly ascending.
fn check_lazy_lists(pending: &[RunId], absorb: &[SegId]) -> Result<()> {
    if pending.windows(2).any(|w| w[0] >= w[1]) {
        return Err(Error::invalid("pending runs must strictly ascend"));
    }
    if absorb.windows(2).any(|w| w[0] >= w[1]) {
        return Err(Error::invalid("absorb segments must strictly ascend"));
    }
    Ok(())
}

fn meta_of(r: &Run) -> RunMeta {
    RunMeta {
        id: r.id,
        size: r.size,
        entries: r.entries,
    }
}

/// Inserts `item` at the place its run id belongs. Runs and their manifest
/// entries are kept in `RunId` order: a fetched run is older than the runs
/// written here, and the commit format refuses an `index_packs` list that does
/// not ascend (`commit.rs`), so nothing may be pushed at the end by habit.
fn insert_by_id<T>(v: &mut Vec<T>, item: T, id_of: impl Fn(&T) -> RunId) {
    let id = id_of(&item);
    let at = v.partition_point(|x| id_of(x) < id);
    v.insert(at, item);
}

fn run_ref(r: &Run) -> RunRef {
    RunRef {
        id: r.id,
        size_bytes: r.size,
        entries: r.entries,
    }
}

fn hint_of(e: &IndexEntry) -> Hint {
    Hint {
        seg: e.seg,
        off: e.off,
        clen: e.clen,
    }
}

fn entry_of(id: ChunkId, h: Hint) -> IndexEntry {
    IndexEntry {
        chunk_id: id,
        seg: h.seg,
        off: h.off,
        clen: h.clen,
    }
}

/// The newest location of `id` across the memtable and the runs.
fn resolve(inner: &Inner, id: &ChunkId) -> Result<Option<(Hint, Confirm)>> {
    if let Some(h) = inner.mem.get(id) {
        return Ok(Some((*h, Confirm::Verified)));
    }
    for run in inner.runs.iter().rev() {
        if let Some(e) = run.lookup(id)? {
            if inner.dropped.contains(&e.seg) {
                return Ok(None);
            }
            return Ok(Some((hint_of(&e), Confirm::Hinted)));
        }
    }
    Ok(None)
}

/// The newest location of `id` in the **runs** alone, the memtable not looked
/// at: what `absorb` compares against. A memtable entry may name a segment no
/// durable FULL names yet (a crash drops it and the orphan sweep deletes the
/// segment), so it is no reason to leave an older, durable location out of a
/// run. The memtable still wins at lookup.
fn resolve_runs(snap: &Snap, id: &ChunkId) -> Result<Option<Hint>> {
    for run in snap.runs.iter().rev() {
        if let Some(e) = run.lookup(id)? {
            if snap.dropped.contains(&e.seg) {
                return Ok(None);
            }
            return Ok(Some(hint_of(&e)));
        }
    }
    Ok(None)
}

/// Records `id` at `hint`; a different previous memtable location becomes a
/// persist fallback.
fn put(inner: &mut Inner, id: ChunkId, hint: Hint) {
    if let Some(old) = inner.mem.insert(id, hint) {
        if old != hint {
            inner.shadow.entry(id).or_default().push(old);
        }
    }
}

fn apply_drop(inner: &mut Inner, seg: SegId) {
    inner.dropped.insert(seg);
    let hit: Vec<ChunkId> = inner
        .mem
        .iter()
        .filter(|(id, h)| {
            h.seg == seg
                || inner
                    .shadow
                    .get(id)
                    .is_some_and(|c| c.iter().any(|x| x.seg == seg))
        })
        .map(|(id, _)| *id)
        .collect();
    for id in hit {
        let mut chain = inner.shadow.remove(&id).unwrap_or_default();
        chain.retain(|h| h.seg != seg);
        if inner.mem.get(&id).is_some_and(|h| h.seg == seg) {
            match chain.pop() {
                Some(h) => {
                    inner.mem.insert(id, h);
                }
                None => {
                    inner.mem.remove(&id);
                }
            }
        }
        if !chain.is_empty() {
            inner.shadow.insert(id, chain);
        }
    }
}

fn level(entries: u64) -> u32 {
    const BASE: u64 = 4096;
    match entries / BASE {
        0 => 0,
        n => n.ilog(8) + 1,
    }
}

/// The window of runs the next merge takes, if one is due: **always a newest
/// suffix** `(i, runs.len())`. The merged run has the newest id, and the FULL
/// commit lists the ids of the runs, oldest first, strictly ascending
/// (`index_packs`): a window in the middle would put a larger id before the
/// newer runs after it, and every cut would then fail at C6, durably (the
/// order is in the manifest).
///
/// 1. The ids of `runs` do not ascend (an index an earlier build left so): the
///    whole list, which puts them right.
/// 2. More than `max` adjacent runs of one level: the oldest such run and
///    everything after it (a window followed by newer runs of another level is
///    what a kill between a persist's swap and its merge leaves).
/// 3. Runs whose sizes straddle a level border (a persist of 3 000 entries,
///    then one of 5 000, and so on) never make such a window, and the number
///    of runs was unbounded (2 256 in the B2 cell: every lookup unit reads a
///    block of every run). When the runs outnumber `max` per level over the
///    levels in use, the window is the newest suffix of more than `max` runs
///    of level at most `l`, for the lowest `l` that has one. Below that count
///    nothing is merged here: a window that takes the larger runs in rewrites
///    them at every persist (the index build of the 70 M bench took 478 s
///    instead of 109 s).
fn find_window(runs: &[Arc<Run>], max: usize) -> Option<(usize, usize)> {
    let max = max.max(1);
    let n = runs.len();
    if runs.windows(2).any(|w| w[0].id >= w[1].id) {
        return Some((0, n));
    }
    let levels: Vec<u32> = runs.iter().map(|r| level(r.entries)).collect();
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && levels[j] == levels[i] {
            j += 1;
        }
        if j - i > max {
            return Some((i, n));
        }
        i = j;
    }
    let top = levels.iter().copied().max()?;
    let mut distinct = levels.clone();
    distinct.sort_unstable();
    distinct.dedup();
    if n <= max.saturating_mul(distinct.len()) {
        return None;
    }
    for l in 0..=top {
        let start = levels.iter().rposition(|&v| v > l).map_or(0, |p| p + 1);
        if n - start > max {
            return Some((start, n));
        }
    }
    None
}

fn open_runs(dir: &Path, m: &Manifest) -> (Vec<Arc<Run>>, Vec<RunId>) {
    let mut good = Vec::new();
    let mut bad = Vec::new();
    for meta in &m.runs {
        match Run::open(dir, meta.id) {
            Ok(r) if r.entries == meta.entries && r.size == meta.size => good.push(Arc::new(r)),
            _ => bad.push(meta.id),
        }
    }
    (good, bad)
}

impl LsmIndex {
    /// Opens (creating if needed) the index under `root/index/`.
    ///
    /// `ids` is the volume's object-id allocator (runs share its counter).
    /// `id_len` is the volume's `id_len`; with `Zero` prefix lookups are
    /// `Unsupported`.
    ///
    /// # Errors
    /// `Io` for directory failures. Damaged manifests and runs are not errors:
    /// see [`OpenReport`].
    pub fn open(root: &Path, ids: Arc<dyn IdAllocator>, id_len: IdLen) -> Result<Self> {
        Self::open_with(root, ids, id_len, IndexOptions::default())
    }

    /// [`open`](Self::open) with explicit [`IndexOptions`].
    pub fn open_with(
        root: &Path,
        ids: Arc<dyn IdAllocator>,
        id_len: IdLen,
        opts: IndexOptions,
    ) -> Result<Self> {
        let dir = root.join("index");
        fs::create_dir_all(&dir)?;
        for ent in fs::read_dir(&dir)? {
            let ent = ent?;
            if ent.file_name().to_string_lossy().ends_with(".tmp") {
                fs::remove_file(ent.path())?;
            }
        }
        let mut manifest_files_bad = false;
        let mut newest_bad = false;
        let mut newest_present = false;
        let mut cands: Vec<Manifest> = Vec::new();
        for name in ["manifest", "manifest.prev"] {
            match fs::read(dir.join(name)) {
                Ok(b) => {
                    newest_present |= name == "manifest";
                    match Manifest::decode(&b) {
                        Ok(m) => cands.push(m),
                        Err(_) => {
                            manifest_files_bad = true;
                            newest_bad |= name == "manifest";
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        cands.sort_by_key(|m| std::cmp::Reverse(m.generation));
        cands.dedup_by_key(|m| m.generation);

        // `manifest` itself is damaged or missing while an older one decodes:
        // its lazy state is unknown, what follows is the older one's.
        let unknown = newest_bad || (!newest_present && !cands.is_empty());
        let mut report = OpenReport {
            manifest_found: !cands.is_empty(),
            fell_back: manifest_files_bad || unknown,
            lazy_unknown: unknown,
            ..OpenReport::default()
        };
        let (committed, runs) = match cands.first() {
            None => (Manifest::default(), Vec::new()),
            Some(newest) => {
                let (good, bad) = open_runs(&dir, newest);
                if bad.is_empty() {
                    (newest.clone(), good)
                } else {
                    report.fell_back = true;
                    report.discarded_runs.extend(&bad);
                    let (good, bad2) = match cands.get(1) {
                        Some(prev) => open_runs(&dir, prev),
                        None => (Vec::new(), Vec::new()),
                    };
                    let (good, dropped_extra) = if bad2.is_empty() {
                        (
                            good,
                            cands.get(1).map(|p| p.dropped.clone()).unwrap_or_default(),
                        )
                    } else {
                        report.discarded_runs.extend(&bad2);
                        (Vec::new(), BTreeSet::new())
                    };
                    let mut dropped = newest.dropped.clone();
                    dropped.extend(dropped_extra);
                    (
                        Manifest {
                            generation: newest.generation,
                            runs: good.iter().map(|r| meta_of(r)).collect(),
                            condemned: newest.condemned.clone(),
                            dropped,
                            // No fallback door loses the lazy state (M3.2).
                            pending: newest.pending.clone(),
                            absorb: newest.absorb.clone(),
                            lazy: newest.lazy,
                            lost: newest.lost,
                        },
                        good,
                    )
                }
            }
        };
        let mut committed = committed;
        // Runs that were named and are gone, or a manifest whose lazy state
        // is unknown: the pending list may be short. Durable, so that a crash
        // before the engine's re-derivation does not forget it (the next open
        // would see a clean manifest).
        if !report.discarded_runs.is_empty() || report.lazy_unknown {
            committed.lost = true;
        }
        if report.fell_back {
            // Put a clean manifest on disk at once so that the damaged one can
            // never become `manifest.prev` of a later swap.
            let same = committed.clone();
            swap_manifest(&dir, &mut committed, same)?;
        }
        report.lazy_unknown |= committed.lost;
        report.generation = committed.generation;
        let inner = Inner {
            condemned: committed.condemned.clone(),
            dropped: committed.dropped.clone(),
            runs,
            pending: committed.pending.clone(),
            lazy: committed.lazy,
            lost: committed.lost,
            ..Inner::default()
        };
        Ok(Self {
            dir,
            ids,
            id_len,
            opts,
            committed: Mutex::new(committed),
            inner: RwLock::new(inner),
            report,
            stats: ReadCounters::default(),
            scope: AtomicU64::new(0),
            floor: AtomicU64::new(0),
            vouched: Mutex::new(BTreeSet::new()),
        })
    }

    /// [`open`](Self::open) with the dedup scope already set to `epoch`, the
    /// lease epoch of a volume with a backend: no later call is needed for
    /// the gate to hold (FZ9). `open` itself starts at scope 0, which is only
    /// right for a volume with no authority.
    ///
    /// # Errors
    /// As [`open`](Self::open).
    pub fn open_scoped(
        root: &Path,
        ids: Arc<dyn IdAllocator>,
        id_len: IdLen,
        epoch: u64,
    ) -> Result<Self> {
        let index = Self::open(root, ids, id_len)?;
        index.set_dedup_scope(epoch);
        Ok(index)
    }

    /// Writes the first manifest of a volume imported from a bucket: no runs,
    /// the runs to fetch (`pending`, strictly ascending) and the segments to
    /// index (`absorb`, strictly ascending), mode [`IndexMode::Lazy`]. No older
    /// generation is left (`manifest.prev` is removed). Open the index after.
    ///
    /// # Errors
    /// `Refused` when `root/index/` already holds a manifest (an import starts
    /// from nothing); `Invalid` for lists out of order; `Io`.
    pub fn seed_pending(root: &Path, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        check_lazy_lists(pending, absorb)?;
        let dir = root.join("index");
        fs::create_dir_all(&dir)?;
        // The new `index/` entry must survive a power loss too.
        sync_dir(root)?;
        for name in ["manifest", "manifest.prev"] {
            if dir.join(name).exists() {
                return Err(Error::Refused {
                    why: "seed_pending: the index already has a manifest",
                });
            }
        }
        let mut committed = Manifest::default();
        let next = Manifest {
            pending: pending.to_vec(),
            absorb: absorb.to_vec(),
            lazy: true,
            ..Manifest::default()
        };
        swap_manifest_fresh(&dir, &mut committed, next)
    }

    /// What `open` found.
    pub fn open_report(&self) -> &OpenReport {
        &self.report
    }

    /// Heap bytes of the RAM filters and block directories of all runs (the
    /// quantity the 16 bytes per chunk budget is about).
    pub fn filter_ram_bytes(&self) -> usize {
        self.rd().runs.iter().map(|r| r.ram_bytes()).sum()
    }

    /// Entries in the memtable (not yet in a run).
    pub fn memtable_len(&self) -> usize {
        self.rd().mem.len()
    }

    fn rd(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|p| p.into_inner())
    }

    fn wr(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|p| p.into_inner())
    }

    fn writer(&self) -> MutexGuard<'_, Manifest> {
        self.committed.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The answers of `get_many` for `ids` (strictly ascending), given the
    /// memtable's hits and one snapshot of the rest: shared by `get_many` and
    /// `get_by_prefixes`.
    fn answer_many(
        &self,
        ids: &[ChunkId],
        mem_hits: &[Option<Hint>],
        snap: &Snap,
    ) -> Result<Vec<Option<IndexedChunk>>> {
        let n = ids.len();
        let mut hints: Vec<Option<Hint>> = vec![None; n];
        let mut unresolved: Vec<usize> = Vec::with_capacity(n);
        for (i, m) in mem_hits.iter().enumerate() {
            match m {
                Some(h) => hints[i] = Some(*h),
                None => unresolved.push(i),
            }
        }
        if let (Some(first), Some(last)) = (ids.first(), ids.last()) {
            // Start the reads of every run before the first one is waited
            // for: with cold page cache the runs are read in parallel.
            for run in &snap.runs {
                run.prefetch(first, last);
            }
        }
        let mut reads = Reads::default();
        let mut buf: Vec<u8> = Vec::new();
        let nruns = snap.runs.len();
        // Newest run first; the first run that holds an id decides, and a
        // hit in a dropped segment answers `None` without going older: the
        // order of `resolve`, exactly.
        for (ri, run) in snap.runs.iter().enumerate().rev() {
            if unresolved.is_empty() {
                break;
            }
            #[cfg(test)]
            {
                let m = MUTANT.with(std::cell::Cell::get);
                if (m == IndexMutant::SkipNewestRun && ri + 1 == nruns)
                    || (m == IndexMutant::SkipMiddleRun && nruns >= 3 && ri == nruns / 2)
                {
                    continue;
                }
            }
            let _ = (ri, nruns);
            let mut found: Vec<(usize, IndexEntry)> = Vec::new();
            run.lookup_many(ids, &unresolved, &mut found, &mut reads, &mut buf)?;
            #[cfg(test)]
            let m = MUTANT.with(std::cell::Cell::get);
            let mut settled: Vec<usize> = Vec::with_capacity(found.len());
            for (i, e) in &found {
                let dropped = snap.dropped.contains(&e.seg);
                #[cfg(test)]
                if m == IndexMutant::FallThroughDropped && dropped {
                    continue;
                }
                hints[*i] = if dropped { None } else { Some(hint_of(e)) };
                #[cfg(test)]
                if m == IndexMutant::OlderAfterNewer {
                    continue;
                }
                settled.push(*i);
            }
            if !settled.is_empty() {
                let mut s = 0;
                unresolved.retain(|u| {
                    while s < settled.len() && settled[s] < *u {
                        s += 1;
                    }
                    !(s < settled.len() && settled[s] == *u)
                });
            }
        }
        self.stats.batches.fetch_add(1, Ordering::Relaxed);
        self.stats.ids.fetch_add(n as u64, Ordering::Relaxed);
        self.stats.blocks.fetch_add(reads.blocks, Ordering::Relaxed);
        self.stats.bytes.fetch_add(reads.bytes, Ordering::Relaxed);
        Ok(hints
            .iter()
            .zip(ids)
            .map(|(h, id)| {
                h.map(|hint| IndexedChunk {
                    id: *id,
                    hint,
                    condemned: snap.condemned.contains(&hint.seg),
                })
            })
            .collect())
    }

    fn chunk(inner: &Inner, id: ChunkId, hint: Hint) -> IndexedChunk {
        IndexedChunk {
            id,
            hint,
            condemned: inner.condemned.contains(&hint.seg),
        }
    }

    /// Merges the window `find_window` names (a newest suffix), repeatedly.
    /// Returns the ids of the runs it created.
    fn compact_locked(&self, committed: &mut Manifest) -> Result<Vec<RunId>> {
        let mut made = Vec::new();
        loop {
            let (window, runs) = {
                let g = self.rd();
                (
                    find_window(&g.runs, self.opts.max_runs_per_level),
                    g.runs.clone(),
                )
            };
            let Some((mut i, j)) = window else {
                return Ok(made);
            };
            // A merged run takes the newest id, so it would shadow a pending
            // run once that arrives, though the pending run is newer than the
            // older runs it merged. While runs are pending a window starts
            // above the highest pending id; local runs always qualify.
            if let Some(&top) = committed.pending.last() {
                let lo = runs.partition_point(|r| r.id < top);
                i = i.max(lo);
                if runs.len().saturating_sub(i) < 2 {
                    return Ok(made);
                }
            }
            // Fail closed: a merge that is not a newest suffix, or whose run
            // would not carry the newest id, is a failed persist (it retries),
            // not a manifest the commit path cannot list.
            if j != runs.len() {
                return Err(Error::Refused {
                    why: "index merge window is not the newest suffix",
                });
            }
            let all = i == 0 && j == runs.len();
            // Dropped entries are purged only when no older run can hold an
            // older copy of the same id that the purge would resurrect. A run
            // still to be fetched is such a run, however old its id: no purge
            // and no clearing of `dropped` while one is pending.
            let purge = i == 0 && committed.pending.is_empty();
            let dropped = committed.dropped.clone();
            let mut covered = BTreeSet::new();
            let mut expected = 0u64;
            for r in &runs[i..j] {
                covered.extend(r.covered.iter().copied());
                expected = expected.saturating_add(r.entries);
            }
            if purge {
                covered.retain(|s| !dropped.contains(s));
            }
            let sources: Vec<Source> = runs[i..j]
                .iter()
                .map(|r| Box::new(r.iter_from(None)) as Source)
                .collect();
            let id = self.ids.allocate()?;
            if i.checked_sub(1)
                .and_then(|p| runs.get(p))
                .is_some_and(|r| r.id >= id)
            {
                return Err(Error::Refused {
                    why: "index merged run id does not ascend",
                });
            }
            let mut w = RunWriter::create(&self.dir, id, expected)?;
            for e in Merge::new(sources)? {
                let e = e?;
                if purge && dropped.contains(&e.seg) {
                    continue;
                }
                w.push(&e)?;
            }
            let covered: Vec<SegId> = covered.into_iter().collect();
            let new_run = w.finish(&covered)?.map(Arc::new);
            let mut next = committed.clone();
            next.runs.splice(i..j, new_run.iter().map(|r| meta_of(r)));
            if all && purge {
                next.dropped.clear();
            }
            swap_manifest(&self.dir, committed, next)?;
            let mut g = self.wr();
            g.runs.splice(i..j, new_run.iter().cloned());
            if all && purge {
                g.dropped.clear();
            }
            drop(g);
            if let Some(r) = &new_run {
                made.push(r.id);
            }
        }
    }

    /// The number of entries `segs` hold in the memtable and the runs: a scan
    /// of every run that covers one of them. Only `catch_up` reports it.
    fn count_entries(&self, segs: &[SegId]) -> Result<u64> {
        let g = self.rd();
        let mut removed = 0u64;
        for &seg in segs {
            removed += g.mem.values().filter(|h| h.seg == seg).count() as u64;
            for r in g
                .runs
                .iter()
                .filter(|r| r.covered.binary_search(&seg).is_ok())
            {
                for e in r.iter_from(None) {
                    if e?.seg == seg {
                        removed += 1;
                    }
                }
            }
        }
        Ok(removed)
    }

    /// Drops `segs` from lookups and, with `unflag`, clears their condemned
    /// flags, in one manifest swap (none when nothing changes).
    fn retire_locked(&self, committed: &mut Manifest, segs: &[SegId], unflag: bool) -> Result<()> {
        if segs.is_empty() {
            return Ok(());
        }
        let mut next = committed.clone();
        next.dropped.extend(segs.iter().copied());
        if unflag {
            for s in segs {
                next.condemned.remove(s);
            }
        }
        if next.dropped != committed.dropped || next.condemned != committed.condemned {
            // The files of `segs` are gone (the GC's delete follow-up, or
            // `catch_up`); the entries are still reachable until the swap.
            crashpoint!("index.retire.before_swap");
            swap_manifest(&self.dir, committed, next)?;
            crashpoint!("index.retire.after_swap");
        }
        let mut g = self.wr();
        for &seg in segs {
            apply_drop(&mut g, seg);
            if unflag {
                g.condemned.remove(&seg);
            }
        }
        Ok(())
    }
}

impl ChunkIndex for LsmIndex {
    fn set_dedup_scope(&self, epoch: u64) {
        // The vouch belongs to one scope: a mark of an earlier scope proves
        // nothing about a later tenure, so a real raise drops it. Under the
        // vouch lock, so a lookup sees the new scope with the emptied set,
        // never the new scope with the old set. `fetch_max` is the only
        // writer: the scope never falls. SeqCst, as nothing here argues for
        // less.
        let mut vouched = self.vouched.lock().unwrap_or_else(|p| p.into_inner());
        if self.scope.fetch_max(epoch, Ordering::SeqCst) < epoch {
            vouched.clear();
        }
    }

    fn vouch_for_dedup(&self, scope: u64, segs: &[SegId]) {
        // Replace, not add: the set is what one tip root hinted into at one
        // mark. A later tip that stopped hinting into a segment is no
        // evidence for it, and the mark may then judge it dead. A mark of
        // another scope is dropped: the check and the swap are under the one
        // lock `set_dedup_scope` raises under.
        let mut vouched = self.vouched.lock().unwrap_or_else(|p| p.into_inner());
        if self.scope.load(Ordering::SeqCst) != scope {
            return;
        }
        *vouched = segs.iter().copied().collect();
    }

    fn dedup_scope(&self) -> u64 {
        self.scope.load(Ordering::SeqCst)
    }

    fn set_dedup_floor_epoch(&self, epoch: u64) -> Result<()> {
        // Under the vouch lock, like the scope: a lookup sees the floor or
        // the vouch set it was decided under. `fetch_max`: it never falls.
        let _vouched = self.vouched.lock().unwrap_or_else(|p| p.into_inner());
        self.floor.fetch_max(epoch, Ordering::SeqCst);
        Ok(())
    }

    fn dedup_floor_epoch(&self) -> u64 {
        self.floor.load(Ordering::SeqCst)
    }

    fn mode(&self) -> IndexMode {
        if self.rd().lazy {
            IndexMode::Lazy
        } else {
            IndexMode::Complete
        }
    }

    fn pending_runs(&self) -> Result<Vec<RunId>> {
        Ok(self.rd().pending.clone())
    }

    fn lost_state(&self) -> bool {
        self.rd().lost
    }

    fn adopt_run(&self, id: RunId, len: u64, src: &mut dyn RunSource) -> Result<RunRef> {
        {
            let g = self.rd();
            if let Some(r) = g.runs.iter().find(|r| r.id == id) {
                return Ok(run_ref(r));
            }
            if g.pending.binary_search(&id).is_err() {
                return Err(Error::Refused {
                    why: "adopt_run: the run is not pending",
                });
            }
        }
        // Staged with no lock held: the fetch is slow and nothing else needs
        // the index meanwhile.
        let (run, tmp) = stage_remote(&self.dir, id, len, src)?;
        let mut c = self.writer();
        if c.pending.binary_search(&id).is_err() {
            // `replace_pending` ran while the run was fetched: the run
            // belongs to a timeline that is gone.
            fs::remove_file(&tmp)?;
            return Err(Error::Refused {
                why: "adopt_run: the run is no longer pending",
            });
        }
        fs::rename(&tmp, run_path(&self.dir, id))?;
        sync_dir(&self.dir)?;
        crashpoint!("index.adopt.after_rename");
        let run = Arc::new(run);
        let mut next = c.clone();
        next.pending.retain(|p| *p != id);
        insert_by_id(&mut next.runs, meta_of(&run), |m| m.id);
        swap_manifest(&self.dir, &mut c, next)?;
        crashpoint!("index.adopt.after_swap");
        let out = run_ref(&run);
        let mut g = self.wr();
        g.pending.retain(|p| *p != id);
        insert_by_id(&mut g.runs, run, |r| r.id);
        Ok(out)
    }

    fn adopt_local_run(&self, id: RunId) -> Result<RunRef> {
        {
            let g = self.rd();
            if let Some(r) = g.runs.iter().find(|r| r.id == id) {
                return Ok(run_ref(r));
            }
            if g.pending.binary_search(&id).is_err() {
                return Err(Error::Refused {
                    why: "adopt_local_run: the run is not pending",
                });
            }
        }
        let path = run_path(&self.dir, id);
        if !path.exists() {
            return Err(Error::not_found("index run"));
        }
        // Verified where it lies: the file was fsynced and renamed by the
        // pass that left it, and `open_path` checks it end to end.
        let run = Arc::new(Run::open_path(&path, id)?);
        let mut c = self.writer();
        if c.pending.binary_search(&id).is_err() {
            return Err(Error::Refused {
                why: "adopt_local_run: the run is no longer pending",
            });
        }
        let mut next = c.clone();
        next.pending.retain(|p| *p != id);
        insert_by_id(&mut next.runs, meta_of(&run), |m| m.id);
        swap_manifest(&self.dir, &mut c, next)?;
        crashpoint!("index.adopt_local.after_swap");
        let out = run_ref(&run);
        let mut g = self.wr();
        g.pending.retain(|p| *p != id);
        insert_by_id(&mut g.runs, run, |r| r.id);
        Ok(out)
    }

    fn absorb(&self, footers: &[(SegId, FooterBody)]) -> Result<u64> {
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
        // Ascending segment order: the newest copy of an id overwrites.
        let mut picks: BTreeMap<ChunkId, Hint> = BTreeMap::new();
        for (seg, fb) in &order {
            if fb.object_id != *seg {
                return Err(Error::Corrupt {
                    what: "segment footer",
                    detail: "object id differs from the segment",
                });
            }
            for e in &fb.entries {
                let hint = Hint {
                    seg: *seg,
                    off: e.off,
                    clen: e.clen,
                };
                picks.insert(e.chunk_id, hint);
            }
        }
        // `committed` is held from here to the end, merge included, and that
        // is deliberate: the keep pass compares against the run set and the
        // run takes the id allocated after it. A persist or a merge that
        // landed in between would give a run with a lower id and a newer
        // segment, or a merged run with a higher id, that the absorb run then
        // shadows or is shadowed by: the newer segment must win. A cut's
        // `persist` therefore waits for one batch plus any merge it starts.
        let mut c = self.writer();
        // Skipped: an id that a run already holds in the same or a newer
        // segment (never because of a memtable hit: it may not be durable).
        // The lookups run on a snapshot, with no `inner` guard held (a waiting
        // `insert` would stop every reader behind a cold lookup). It is exact:
        // every change of the run set needs `committed`.
        let snap = snapshot(&self.rd());
        let keep: Vec<(ChunkId, Hint)> = {
            let mut keep = Vec::with_capacity(picks.len());
            #[cfg(test)]
            absorb_hook("keep");
            for (id, hint) in picks {
                if resolve_runs(&snap, &id)?.is_none_or(|cur| cur.seg < hint.seg) {
                    keep.push((id, hint));
                }
            }
            keep
        };
        drop(snap);
        #[cfg(test)]
        absorb_hook("after_keep");
        let segs: Vec<SegId> = order.iter().map(|(s, _)| *s).collect();
        if keep.is_empty() {
            // Every entry is superseded by a run: the work is done, and the
            // list says so.
            let mut next = c.clone();
            next.absorb.retain(|s| !segs.contains(s));
            if next.absorb != c.absorb {
                swap_manifest(&self.dir, &mut c, next)?;
            }
            return Ok(0);
        }
        let id = self.ids.allocate()?;
        let mut w = RunWriter::create(&self.dir, id, keep.len() as u64)?;
        for (cid, hint) in &keep {
            w.push(&entry_of(*cid, *hint))?;
        }
        // Covered: every segment of the batch, the ones whose entries were all
        // superseded included (their work is done too).
        let run = w
            .finish(&segs)?
            .ok_or(Error::invalid("absorb produced an empty run"))?;
        let mut next = c.clone();
        insert_by_id(&mut next.runs, meta_of(&run), |m| m.id);
        swap_manifest(&self.dir, &mut c, next)?;
        crashpoint!("index.absorb.after_swap");
        insert_by_id(&mut self.wr().runs, Arc::new(run), |r| r.id);
        self.compact_locked(&mut c)?;
        Ok(keep.len() as u64)
    }

    fn absorb_todo(&self, window: &[SegId]) -> Result<Vec<SegId>> {
        let c = self.writer();
        let covered: BTreeSet<SegId> = self
            .rd()
            .runs
            .iter()
            .flat_map(|r| r.covered.iter().copied())
            .collect();
        Ok(window
            .iter()
            .chain(c.absorb.iter())
            .copied()
            .filter(|s| !covered.contains(s))
            .collect::<BTreeSet<SegId>>()
            .into_iter()
            .collect())
    }

    fn ensure_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        check_lazy_lists(pending, absorb)?;
        let mut c = self.writer();
        let mut next = c.clone();
        for &id in pending {
            if next.runs.iter().all(|r| r.id != id) && next.pending.binary_search(&id).is_err() {
                insert_by_id(&mut next.pending, id, |x| *x);
            }
        }
        for &seg in absorb {
            if next.absorb.binary_search(&seg).is_err() {
                insert_by_id(&mut next.absorb, seg, |x| *x);
            }
        }
        next.lazy = true;
        // The caller re-derived what a damaged manifest may have lost.
        next.lost = false;
        if next == *c {
            return Ok(());
        }
        // No older generation: it may be a manifest from before the state.
        swap_manifest_fresh(&self.dir, &mut c, next)?;
        let mut g = self.wr();
        g.pending = c.pending.clone();
        g.lazy = true;
        g.lost = false;
        Ok(())
    }

    fn finish_lazy(&self) -> Result<()> {
        let mut c = self.writer();
        if !c.lazy {
            return Ok(());
        }
        if c.lost {
            return Err(Error::Refused {
                why: "finish_lazy: the lazy state may have been lost",
            });
        }
        if !c.pending.is_empty() {
            return Err(Error::Refused {
                why: "finish_lazy: runs are still pending",
            });
        }
        let covered: BTreeSet<SegId> = self
            .rd()
            .runs
            .iter()
            .flat_map(|r| r.covered.iter().copied())
            .collect();
        if c.absorb.iter().any(|s| !covered.contains(s)) {
            return Err(Error::Refused {
                why: "finish_lazy: segments are not indexed yet",
            });
        }
        let mut next = c.clone();
        next.lazy = false;
        next.absorb.clear();
        crashpoint!("index.finish.before_swap");
        swap_manifest(&self.dir, &mut c, next)?;
        crashpoint!("index.finish.after_swap");
        self.wr().lazy = false;
        Ok(())
    }

    fn staged_bytes(&self) -> Result<u64> {
        let mut sum = 0u64;
        for ent in fs::read_dir(&self.dir)? {
            let ent = ent?;
            let staged = ent
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".tmp"))
                .is_some_and(|stem| stem.parse::<ObjId>().is_ok());
            if !staged {
                continue;
            }
            match ent.metadata() {
                Ok(m) => sum = sum.saturating_add(m.len()),
                // Renamed or removed since the listing: no longer staged.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(sum)
    }

    fn catch_up_local(
        &self,
        segments: &[SegId],
        footers: &dyn SegmentFooters,
    ) -> Result<CatchUpReport> {
        let covered: BTreeSet<SegId> = self
            .rd()
            .runs
            .iter()
            .flat_map(|r| r.covered.iter().copied())
            .collect();
        let named: BTreeSet<SegId> = segments.iter().copied().collect();
        let mut report = CatchUpReport::default();
        for &seg in named.iter().filter(|s| !covered.contains(s)) {
            // No lock across the footer read (it may be a bucket GET), and
            // `NotFound` is the caller's error: with a remote tier a footer
            // not found is not proof that the segment is gone, so nothing is
            // dropped or retired here.
            let fb = footers.segment_footer(seg)?;
            if fb.object_id != seg {
                return Err(Error::Corrupt {
                    what: "segment footer",
                    detail: "object id differs from the segment",
                });
            }
            let mut g = self.wr();
            for e in &fb.entries {
                let hint = Hint {
                    seg,
                    off: e.off,
                    clen: e.clen,
                };
                if resolve(&g, &e.chunk_id)?.is_none_or(|(h, _)| h.seg < seg) {
                    put(&mut g, e.chunk_id, hint);
                    report.inserted += 1;
                }
            }
        }
        Ok(report)
    }

    fn replace_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        check_lazy_lists(pending, absorb)?;
        let mut c = self.writer();
        let old: Vec<RunId> = c.runs.iter().map(|r| r.id).collect();
        // The old timeline goes: its runs, memtable, and the flags that
        // belong to it (condemned, dropped). Nothing of it may answer a
        // lookup or be named by the next FULL.
        let next = Manifest {
            generation: c.generation,
            runs: Vec::new(),
            condemned: BTreeSet::new(),
            dropped: BTreeSet::new(),
            pending: pending.to_vec(),
            absorb: absorb.to_vec(),
            lazy: true,
            lost: false,
        };
        swap_manifest_fresh(&self.dir, &mut c, next)?;
        {
            let mut g = self.wr();
            g.mem.clear();
            g.shadow.clear();
            g.runs.clear();
            g.condemned.clear();
            g.dropped.clear();
            g.pending = pending.to_vec();
            g.lazy = true;
            g.lost = false;
        }
        // Unreferenced now; a crash before the unlink leaves files no
        // manifest names.
        for id in old {
            match fs::remove_file(run_path(&self.dir, id)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        sync_dir(&self.dir)
    }

    fn get_for_dedup(&self, id: &ChunkId) -> Result<Option<DedupHit>> {
        let hit = {
            let g = self.rd();
            resolve(&g, id)?
                .filter(|(h, _)| !g.condemned.contains(&h.seg))
                .map(|(hint, confirm)| DedupHit { hint, confirm })
        };
        // The gate tests the segment of the copy this index answered, not the
        // chunk id: a hit passes only when the copy is of the scope's epoch or
        // later, or the tip itself hinted into that very segment (M2). The
        // vouch lock is taken after the read guard is gone (it is a leaf).
        Ok(hit.filter(|h| {
            let vouched = self.vouched.lock().unwrap_or_else(|p| p.into_inner());
            // The scope is read under the lock `set_dedup_scope` holds while
            // it raises it and clears the set.
            let seg = h.hint.seg;
            // The floor first: it refuses what the vouch would let through.
            seg.epoch() >= self.floor.load(Ordering::SeqCst)
                && (seg.epoch() >= self.scope.load(Ordering::SeqCst) || vouched.contains(&seg))
        }))
    }

    fn get(&self, id: &ChunkId) -> Result<Option<IndexedChunk>> {
        let g = self.rd();
        Ok(resolve(&g, id)?.map(|(h, _)| Self::chunk(&g, *id, h)))
    }

    fn get_many(&self, ids: &[ChunkId]) -> Result<Vec<Option<IndexedChunk>>> {
        ensure_ascending(ids)?;
        // One read guard for the whole snapshot (B2 review M1): the memtable
        // probes, the runs, `dropped` and `condemned` are one instant of the
        // index, so every answer is one `get` could have given then.
        #[cfg(test)]
        let torn = MUTANT.with(std::cell::Cell::get) == IndexMutant::Torn;
        #[cfg(not(test))]
        let torn = false;
        let (mem_hits, snap) = if torn {
            // The mutant: the runs first, the memtable under a second guard
            // later (a `persist` in between moves an id out of both).
            let snap = snapshot(&self.rd());
            #[cfg(test)]
            TEAR.with(|t| {
                if let Some(f) = t.borrow().as_ref() {
                    f();
                }
            });
            (probe_mem(&self.rd(), ids), snap)
        } else {
            let g = self.rd();
            (probe_mem(&g, ids), snapshot(&g))
        };
        self.answer_many(ids, &mem_hits, &snap)
    }

    fn read_stats(&self) -> IndexReadStats {
        IndexReadStats {
            batches: self.stats.batches.load(Ordering::Relaxed),
            ids: self.stats.ids.load(Ordering::Relaxed),
            blocks: self.stats.blocks.load(Ordering::Relaxed),
            bytes: self.stats.bytes.load(Ordering::Relaxed),
        }
    }

    fn get_by_prefix(&self, prefix: &IdPrefix) -> Result<Vec<IndexedChunk>> {
        if self.id_len.is_empty() || prefix.id_len().is_empty() {
            return Err(Error::Unsupported {
                what: "prefix lookup on a volume with id_len = 0",
            });
        }
        let bytes = prefix.as_bytes();
        let (mut lo, mut hi) = ([0u8; 32], [0xffu8; 32]);
        lo[..bytes.len()].copy_from_slice(bytes);
        hi[..bytes.len()].copy_from_slice(bytes);
        let (lo, hi) = (ChunkId(lo), ChunkId(hi));
        let g = self.rd();
        let mut ids: BTreeSet<ChunkId> = g
            .mem
            .keys()
            .filter(|id| **id >= lo && **id <= hi)
            .copied()
            .collect();
        for r in &g.runs {
            for e in r.iter_from(Some(&lo)) {
                let e = e?;
                if e.chunk_id > hi {
                    break;
                }
                ids.insert(e.chunk_id);
            }
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            // Only the newest copy is a candidate.
            if let Some((h, _)) = resolve(&g, &id)? {
                out.push(Self::chunk(&g, id, h));
            }
        }
        Ok(out)
    }

    fn get_by_prefixes(&self, prefixes: &[IdPrefix]) -> Result<Vec<Vec<IndexedChunk>>> {
        ensure_prefixes_ascending(prefixes)?;
        let Some(first) = prefixes.first() else {
            return Ok(Vec::new());
        };
        if self.id_len.is_empty() || first.id_len().is_empty() {
            return Err(Error::Unsupported {
                what: "prefix lookup on a volume with id_len = 0",
            });
        }
        // One instant, as `get_many`: under the guard the memtable's matching
        // entries (with their hints) and the snapshot of the runs and flags;
        // the guard is dropped before any run is read. An id a run holds that
        // is also in the memtable starts with one of the prefixes, so it is
        // already in `mem_found`: the memtable answers it, as at the instant.
        #[cfg(test)]
        let skip_mem = MUTANT.with(std::cell::Cell::get) == IndexMutant::PrefixIgnoreMem;
        #[cfg(not(test))]
        let skip_mem = false;
        let (mut mem_found, snap) = {
            let g = self.rd();
            let mut mf: Vec<(usize, ChunkId, Hint)> = Vec::new();
            if !skip_mem {
                probe_mem_prefixes(&g.mem, prefixes, &mut mf);
            }
            (mf, snapshot(&g))
        };
        mem_found.sort_unstable_by_key(|(i, id, _)| (*i, *id));
        let mut found: Vec<(usize, ChunkId)> =
            mem_found.iter().map(|(i, id, _)| (*i, *id)).collect();
        let mut reads = Reads::default();
        let nruns = snap.runs.len();
        if let (Some(a), Some(b)) = (prefixes.first(), prefixes.last()) {
            // Every run's range is asked for before the first is waited for.
            for run in &snap.runs {
                run.prefetch(&prefix_bounds(a).0, &prefix_bounds(b).1);
            }
        }
        for (ri, run) in snap.runs.iter().enumerate() {
            #[cfg(test)]
            if MUTANT.with(std::cell::Cell::get) == IndexMutant::PrefixSkipRun && ri + 1 == nruns {
                continue;
            }
            let _ = (ri, nruns);
            run.prefix_ids(prefixes, &mut found, &mut reads)?;
        }
        // Ascending by prefix, then id; the same id from the memtable and
        // from several runs counts once. Prefixes have one length, so an id
        // belongs to one of them and `found` is also ascending by id.
        found.sort_unstable();
        found.dedup();
        let ids: Vec<ChunkId> = found.iter().map(|(_, id)| *id).collect();
        let mem_hits: Vec<Option<Hint>> = ids
            .iter()
            .map(|id| {
                mem_found
                    .binary_search_by(|(_, m, _)| m.cmp(id))
                    .ok()
                    .and_then(|k| mem_found.get(k))
                    .map(|(_, _, h)| *h)
            })
            .collect();
        let answers = self.answer_many(&ids, &mem_hits, &snap)?;
        self.stats.blocks.fetch_add(reads.blocks, Ordering::Relaxed);
        self.stats.bytes.fetch_add(reads.bytes, Ordering::Relaxed);
        let mut out: Vec<Vec<IndexedChunk>> = vec![Vec::new(); prefixes.len()];
        for ((pi, _), a) in found.iter().zip(answers) {
            // The newest copy only; an id whose newest copy is gone is no
            // candidate (as in `get_by_prefix`).
            if let (Some(c), Some(slot)) = (a, out.get_mut(*pi)) {
                slot.push(c);
            }
        }
        Ok(out)
    }

    fn insert(&self, id: ChunkId, hint: Hint) -> Result<()> {
        put(&mut self.wr(), id, hint);
        Ok(())
    }

    fn relocate(&self, id: &ChunkId, old: &Hint, new: &Hint) -> Result<bool> {
        let mut g = self.wr();
        match resolve(&g, id)? {
            Some((cur, _)) if cur == *old => {
                put(&mut g, *id, *new);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn mark_condemned(&self, seg: SegId) -> Result<()> {
        self.mark_condemned_all(&[seg])
    }

    fn mark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        let mut c = self.writer();
        let fresh: Vec<SegId> = segs
            .iter()
            .copied()
            .filter(|s| !c.condemned.contains(s))
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let mut next = c.clone();
        next.condemned.extend(fresh.iter().copied());
        swap_manifest(&self.dir, &mut c, next)?;
        self.wr().condemned.extend(fresh);
        crashpoint!("index.after_condemn_flag");
        Ok(())
    }

    fn retire_segments(&self, segs: &[SegId]) -> Result<()> {
        let mut c = self.writer();
        self.retire_locked(&mut c, segs, true)
    }

    fn unmark_condemned(&self, seg: SegId) -> Result<()> {
        self.unmark_condemned_all(&[seg])
    }

    fn unmark_condemned_all(&self, segs: &[SegId]) -> Result<()> {
        let mut c = self.writer();
        let set: Vec<SegId> = segs
            .iter()
            .copied()
            .filter(|s| c.condemned.contains(s))
            .collect();
        if set.is_empty() {
            return Ok(());
        }
        let mut next = c.clone();
        for s in &set {
            next.condemned.remove(s);
        }
        swap_manifest(&self.dir, &mut c, next)?;
        let mut g = self.wr();
        for s in &set {
            g.condemned.remove(s);
        }
        Ok(())
    }

    fn condemned(&self) -> Result<Vec<SegId>> {
        Ok(self.rd().condemned.iter().copied().collect())
    }

    fn drop_segment(&self, seg: SegId) -> Result<()> {
        let mut c = self.writer();
        self.retire_locked(&mut c, &[seg], false)
    }

    fn persist(&self, upto_seg: SegId) -> Result<Vec<RunRef>> {
        struct Pick {
            id: ChunkId,
            hint: Hint,
            /// Index in the chain, or `None` when the pick is the current entry.
            chain_idx: Option<usize>,
            cur: Hint,
            chain_len: usize,
        }
        let mut committed = self.writer();
        let mut picks: Vec<Pick> = {
            let g = self.rd();
            g.mem
                .iter()
                .filter_map(|(id, cur)| {
                    let chain = g.shadow.get(id).map_or(&[][..], Vec::as_slice);
                    let (hint, chain_idx) = if cur.seg <= upto_seg {
                        (*cur, None)
                    } else {
                        let k = chain.iter().rposition(|h| h.seg <= upto_seg)?;
                        (chain[k], Some(k))
                    };
                    Some(Pick {
                        id: *id,
                        hint,
                        chain_idx,
                        cur: *cur,
                        chain_len: chain.len(),
                    })
                })
                .collect()
        };
        picks.sort_unstable_by_key(|p| p.id);
        let mut made: Vec<RunId> = Vec::new();
        if !picks.is_empty() {
            let id = self.ids.allocate()?;
            let mut w = RunWriter::create(&self.dir, id, picks.len() as u64)?;
            let mut covered = BTreeSet::new();
            for p in &picks {
                w.push(&entry_of(p.id, p.hint))?;
                covered.insert(p.hint.seg);
            }
            let covered: Vec<SegId> = covered.into_iter().collect();
            let run = w
                .finish(&covered)?
                .ok_or(Error::invalid("persist produced an empty run"))?;
            let mut next = committed.clone();
            insert_by_id(&mut next.runs, meta_of(&run), |m| m.id);
            swap_manifest(&self.dir, &mut committed, next)?;
            let mut g = self.wr();
            insert_by_id(&mut g.runs, Arc::new(run), |r| r.id);
            for p in picks {
                let unchanged = g.mem.get(&p.id) == Some(&p.cur)
                    && g.shadow.get(&p.id).map_or(0, Vec::len) == p.chain_len;
                if !unchanged {
                    continue;
                }
                match p.chain_idx {
                    None => {
                        g.mem.remove(&p.id);
                        g.shadow.remove(&p.id);
                    }
                    Some(k) => {
                        if let Some(chain) = g.shadow.get_mut(&p.id) {
                            chain.drain(..=k);
                            if chain.is_empty() {
                                g.shadow.remove(&p.id);
                            }
                        }
                    }
                }
            }
            drop(g);
            made.push(id);
        }
        made.extend(self.compact_locked(&mut committed)?);
        let g = self.rd();
        Ok(g.runs
            .iter()
            .filter(|r| made.contains(&r.id))
            .map(|r| run_ref(r))
            .collect())
    }

    fn runs(&self) -> Result<Vec<RunRef>> {
        // The ids the next FULL will name: the installed runs and the ones
        // still to be fetched (they are in the bucket and must stay named),
        // merged by id so the list is strictly ascending.
        let g = self.rd();
        let mut out: Vec<RunRef> = g.runs.iter().map(|r| run_ref(r)).collect();
        for &id in &g.pending {
            if out.iter().all(|r| r.id != id) {
                insert_by_id(
                    &mut out,
                    RunRef {
                        id,
                        size_bytes: 0,
                        entries: 0,
                    },
                    |r| r.id,
                );
            }
        }
        Ok(out)
    }

    fn all_runs(&self) -> Result<Vec<RunRef>> {
        let mut out = Vec::new();
        for ent in fs::read_dir(&self.dir)? {
            let name = ent?.file_name();
            let Some(name) = name.to_str() else { continue };
            // `ObjId` parses exactly 16 lowercase hex digits; manifests and
            // temporary files never match.
            let Ok(id) = name.parse::<ObjId>() else {
                continue;
            };
            match run::peek(&self.dir, id) {
                Ok((size_bytes, entries)) => out.push(RunRef {
                    id,
                    size_bytes,
                    entries,
                }),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        out.sort_by_key(|r| r.id);
        Ok(out)
    }

    fn catch_up(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<CatchUpReport> {
        let mut committed = self.writer();
        let mut report = CatchUpReport::default();
        let covered: BTreeSet<SegId> = self
            .rd()
            .runs
            .iter()
            .flat_map(|r| r.covered.iter().copied())
            .collect();
        let named: BTreeSet<SegId> = segments.iter().copied().collect();
        let mut present: BTreeSet<SegId> = BTreeSet::new();
        let mut missing: BTreeSet<SegId> = BTreeSet::new();
        for &seg in &named {
            if covered.contains(&seg) {
                continue;
            }
            match footers.segment_footer(seg) {
                Ok(fb) => {
                    if fb.object_id != seg {
                        return Err(Error::Corrupt {
                            what: "segment footer",
                            detail: "object id differs from the segment",
                        });
                    }
                    present.insert(seg);
                    let mut g = self.wr();
                    for e in &fb.entries {
                        let hint = Hint {
                            seg,
                            off: e.off,
                            clen: e.clen,
                        };
                        // Higher segment id is the newer copy; an existing
                        // entry in the same or a newer segment stands.
                        if resolve(&g, &e.chunk_id)?.is_none_or(|(h, _)| h.seg < seg) {
                            put(&mut g, e.chunk_id, hint);
                            report.inserted += 1;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    missing.insert(seg);
                }
                Err(e) => return Err(e),
            }
        }
        // Existence check of every other segment the index points into.
        let referenced: BTreeSet<SegId> = {
            let g = self.rd();
            let mut s: BTreeSet<SegId> = covered.clone();
            for h in g.mem.values() {
                s.insert(h.seg);
            }
            for c in g.shadow.values() {
                s.extend(c.iter().map(|h| h.seg));
            }
            s
        };
        for seg in referenced {
            if present.contains(&seg) || missing.contains(&seg) {
                continue;
            }
            match footers.segment_footer(seg) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    missing.insert(seg);
                }
                Err(e) => return Err(e),
            }
        }
        let gone: Vec<SegId> = {
            let g = self.rd();
            missing
                .into_iter()
                .filter(|s| !g.dropped.contains(s))
                .collect()
        };
        report.dropped = self.count_entries(&gone)?;
        self.retire_locked(&mut committed, &gone, false)?;
        // A whole index is re-derived from the footers named, which repairs
        // what a damaged manifest lost; a lazy one is repaired by the engine
        // from the chain (`ensure_pending`), never here.
        if committed.lost && !committed.lazy && committed.pending.is_empty() {
            let mut next = committed.clone();
            next.lost = false;
            swap_manifest(&self.dir, &mut committed, next)?;
            self.wr().lost = false;
        }
        Ok(report)
    }

    fn rebuild(&self, segments: &[SegId], footers: &dyn SegmentFooters) -> Result<()> {
        // A rebuild from the footers this host can read would call a partial
        // volume whole: refuse on a lazy index and on a volume with a remote
        // tier (the same predicate), until phase 5 defines it (M3.4).
        // The same for a lost state: a rebuild would clear it and call the
        // index whole. A whole local volume repairs it with `catch_up` first.
        if self.mode() == IndexMode::Lazy || footers.has_remote_tier() || self.lost_state() {
            return Err(Error::Unsupported {
                what: "rebuild of a lazy or lost index or of a volume with a remote tier",
            });
        }
        let mut committed = self.writer();
        let ordered: BTreeSet<SegId> = segments.iter().copied().collect();
        let mut mem: BTreeMap<ChunkId, Hint> = BTreeMap::new();
        for &seg in &ordered {
            let fb = footers.segment_footer(seg)?;
            if fb.object_id != seg {
                return Err(Error::Corrupt {
                    what: "segment footer",
                    detail: "object id differs from the segment",
                });
            }
            for e in &fb.entries {
                // Ascending segment order: the newest copy overwrites.
                mem.insert(
                    e.chunk_id,
                    Hint {
                        seg,
                        off: e.off,
                        clen: e.clen,
                    },
                );
            }
        }
        // Atomic (M14 re-review R-1): the new run is written and synced
        // first, then one manifest swap replaces every old run. A crash
        // leaves the old manifest or the new one, never an empty index that
        // mount's catch-up would only partly refill.
        let mut new_runs = Vec::new();
        if !mem.is_empty() {
            let id = self.ids.allocate()?;
            let mut w = RunWriter::create(&self.dir, id, mem.len() as u64)?;
            let mut covered = BTreeSet::new();
            for (cid, h) in &mem {
                w.push(&entry_of(*cid, *h))?;
                covered.insert(h.seg);
            }
            let covered: Vec<SegId> = covered.into_iter().collect();
            let run = w
                .finish(&covered)?
                .ok_or(Error::invalid("rebuild produced an empty run"))?;
            new_runs.push(run);
        }
        let mut next = committed.clone();
        next.runs = new_runs.iter().map(meta_of).collect();
        next.dropped.clear();
        // The whole index is now derived from footers: nothing is lost any more.
        next.lost = false;
        swap_manifest(&self.dir, &mut committed, next)?;
        let mut g = self.wr();
        g.mem.clear();
        g.shadow.clear();
        g.runs = new_runs.into_iter().map(Arc::new).collect();
        g.dropped.clear();
        g.lost = false;
        Ok(())
    }

    fn delete_run(&self, run: RunRef) -> Result<u64> {
        let mut c = self.writer();
        if c.runs.iter().any(|r| r.id == run.id) {
            let mut next = c.clone();
            next.runs.retain(|r| r.id != run.id);
            swap_manifest(&self.dir, &mut c, next)?;
            self.wr().runs.retain(|r| r.id != run.id);
        }
        let path = run_path(&self.dir, run.id);
        let size = match fs::metadata(&path) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        fs::remove_file(&path)?;
        sync_dir(&self.dir)?;
        Ok(size)
    }

    fn iter_entries(&self, f: &mut dyn FnMut(&IndexedChunk)) -> Result<()> {
        let (mem, runs, condemned, dropped) = {
            let g = self.rd();
            let mut mem: Vec<IndexEntry> = g.mem.iter().map(|(id, h)| entry_of(*id, *h)).collect();
            mem.sort_unstable_by_key(|e| e.chunk_id);
            (mem, g.runs.clone(), g.condemned.clone(), g.dropped.clone())
        };
        let mut sources: Vec<Source> = runs
            .iter()
            .map(|r| Box::new(r.iter_from(None)) as Source)
            .collect();
        sources.push(Box::new(mem.into_iter().map(Ok)));
        for e in Merge::new(sources)? {
            let e = e?;
            if dropped.contains(&e.seg) {
                continue;
            }
            f(&IndexedChunk {
                id: e.chunk_id,
                hint: hint_of(&e),
                condemned: condemned.contains(&e.seg),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod lazy_tests {
    use super::*;

    fn mk(dir: &Path, n: u64) -> Arc<Run> {
        let id = ObjId::new(0, n).expect("id");
        let mut w = RunWriter::create(dir, id, 1).expect("create");
        let seg = ObjId::new(0, 1).expect("seg");
        w.push(&IndexEntry {
            chunk_id: ChunkId([u8::try_from(n % 251).expect("small"); 32]),
            seg,
            off: 0,
            clen: 1,
        })
        .expect("push");
        Arc::new(w.finish(&[seg]).expect("finish").expect("one entry"))
    }

    /// A fetched run is older than the runs written here: it goes where its
    /// id belongs, at the front, in the middle or at the end, never pushed.
    #[test]
    fn adopt_inserts_by_id() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut v = vec![mk(dir.path(), 10), mk(dir.path(), 30)];
        insert_by_id(&mut v, mk(dir.path(), 20), |r| r.id);
        insert_by_id(&mut v, mk(dir.path(), 5), |r| r.id);
        insert_by_id(&mut v, mk(dir.path(), 40), |r| r.id);
        let ids: Vec<u64> = v.iter().map(|r| r.id.raw()).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "ascending: {ids:?}");
        assert_eq!(ids.len(), 5);
        let mut metas = vec![meta_of(&v[0]), meta_of(&v[4])];
        insert_by_id(&mut metas, meta_of(&v[2]), |m| m.id);
        assert_eq!(metas[1].id, v[2].id, "manifest entries too");
    }

    /// A power-loss model of the seed: every step the new volume's index
    /// depends on is fsynced, in the order that makes it durable, before
    /// `seed_pending` returns: the `index/` entry in its parent, the staged
    /// manifest file, and (after the rename into place) the directory that
    /// holds it. A kill cannot show a missing fsync; the log can.
    #[test]
    fn seed_pending_is_durable_before_it_returns() {
        let dir = tempfile::tempdir().expect("tmp");
        let root = base_name(dir.path());
        IO_LOG.with(|l| l.borrow_mut().clear());
        LsmIndex::seed_pending(
            dir.path(),
            &[ObjId::new(0, 3).expect("run")],
            &[ObjId::new(0, 1).expect("seg")],
        )
        .expect("seed");
        let log = IO_LOG.with(|l| l.borrow().clone());
        let at = |what: &str| {
            log.iter()
                .position(|e| e == what)
                .unwrap_or_else(|| panic!("{what:?} missing from {log:?}"))
        };
        let parent = at(&format!("fsync dir {root}"));
        let file = at("fsync file manifest.tmp");
        let rename = at("rename manifest.tmp -> manifest");
        let index = log
            .iter()
            .rposition(|e| e == "fsync dir index")
            .unwrap_or_else(|| panic!("no fsync of index/ in {log:?}"));
        assert!(
            parent < file,
            "the index/ entry is durable before the file: {log:?}"
        );
        assert!(
            file < rename,
            "the file is fsynced before it is renamed: {log:?}"
        );
        assert!(
            rename < index,
            "the rename is fsynced (dir) before seed returns: {log:?}"
        );
        assert_eq!(
            index,
            log.len() - 1,
            "nothing durable follows the last fsync: {log:?}"
        );
    }

    #[derive(Debug)]
    struct TestIds(AtomicU64);

    impl IdAllocator for TestIds {
        fn allocate(&self) -> Result<ObjId> {
            Ok(ObjId::new(0, self.0.fetch_add(1, Ordering::SeqCst) + 1)?)
        }
        fn high_water(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
        fn observe(&self, raw: u64) {
            self.0.fetch_max(raw & ObjId::MAX_COUNTER, Ordering::SeqCst);
        }
    }

    fn open_test(dir: &Path) -> Arc<LsmIndex> {
        Arc::new(
            LsmIndex::open(
                dir,
                Arc::new(TestIds(AtomicU64::new(1_000_000))),
                IdLen::Sixteen,
            )
            .expect("open"),
        )
    }

    fn cid_of(n: u64) -> ChunkId {
        ChunkId(*blake3::hash(&n.to_le_bytes()).as_bytes())
    }

    fn hint_at(s: u64) -> Hint {
        Hint {
            seg: ObjId::new(0, s).expect("seg"),
            off: 0,
            clen: 500,
        }
    }

    fn footer_of(s: u64, id: ChunkId) -> (SegId, FooterBody) {
        use lunix_format::segment::{ContainerKind, FooterEntry};
        use lunix_format::{Codec, WriteSeq};
        let seg = ObjId::new(0, s).expect("seg");
        (
            seg,
            FooterBody {
                container_kind: ContainerKind::Segment,
                object_id: seg,
                extents_len: 0,
                write_seq_lo: WriteSeq(0),
                write_seq_hi: WriteSeq(0),
                seg_hash: [0; 32],
                entries: vec![FooterEntry {
                    chunk_id: id,
                    off: 0,
                    clen: 500,
                    ulen: 16384,
                    codec: Codec::Raw,
                }],
                dict_ids: Vec::new(),
            },
        )
    }

    /// Runs `f` on a new thread and polls up to `limit` for it to finish:
    /// whether it did, and the handle to join. A bounded wait, never a hang.
    fn finishes_within(
        limit: std::time::Duration,
        f: impl FnOnce() + Send + 'static,
    ) -> (bool, std::thread::JoinHandle<()>) {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        let h = std::thread::spawn(move || {
            f();
            flag.store(true, Ordering::SeqCst);
        });
        let end = std::time::Instant::now() + limit;
        while !done.load(Ordering::SeqCst) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        (done.load(Ordering::SeqCst), h)
    }

    /// A timed negative: the persist thread is given 500 ms and must not finish
    /// in it; a correct `absorb` makes that always true, a dropped lock makes it
    /// false at once, so the test never fails by luck on correct code.
    ///
    /// `absorb` keeps `committed` from the keep pass to the swap: a `persist`
    /// that starts in between (a cut) waits for it, so its run, which holds
    /// the newer segment of the chunk, gets the higher id. Without the hold
    /// the persist run gets the lower id, and the absorb run, which names the
    /// older segment, shadows it.
    #[test]
    fn absorb_and_persist_keep_the_newer_segment() {
        let dir = tempfile::tempdir().expect("tmp");
        let ix = open_test(dir.path());
        let x = cid_of(1);
        ix.insert(x, hint_at(9)).expect("insert");
        let inside = Arc::new(Mutex::new(None));
        let (ix2, slot) = (ix.clone(), inside.clone());
        ABSORB_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |at| {
                if at != "after_keep" {
                    return;
                }
                let ix3 = ix2.clone();
                let (done, handle) =
                    finishes_within(std::time::Duration::from_millis(500), move || {
                        ix3.persist(ObjId::new(0, 9).expect("seg"))
                            .expect("persist");
                    });
                *slot.lock().expect("slot") = Some((done, handle));
            }));
        });
        let (s5, fb) = footer_of(5, x);
        let n = ix.absorb(&[(s5, fb)]).expect("absorb");
        ABSORB_HOOK.with(|h| *h.borrow_mut() = None);
        assert_eq!(n, 1, "the entry was kept: no run held X yet");
        let (done, handle) = inside.lock().expect("slot").take().expect("the hook ran");
        assert!(
            !done,
            "persist finished while absorb held `committed` between the keep pass and the swap"
        );
        handle.join().expect("persist thread");
        let got = ix.get(&x).expect("get").expect("X is indexed");
        assert_eq!(
            got.hint.seg,
            ObjId::new(0, 9).expect("seg"),
            "the newer segment wins"
        );
        assert_eq!(ix.runs().expect("runs").len(), 2, "both runs exist");
    }

    /// `absorb` looks its entries up on a snapshot, with no `inner` guard
    /// held: a writer (a cut's `insert`) and the readers behind it are not
    /// stopped by the lookups of a batch.
    #[test]
    fn absorb_lookups_do_not_hold_the_inner_guard() {
        let dir = tempfile::tempdir().expect("tmp");
        let ix = open_test(dir.path());
        let x = cid_of(1);
        let ix2 = ix.clone();
        let inside = Arc::new(Mutex::new(None));
        let slot = inside.clone();
        ABSORB_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |at| {
                if at != "keep" {
                    return;
                }
                let ix3 = ix2.clone();
                let r = finishes_within(std::time::Duration::from_secs(2), move || {
                    let y = cid_of(2);
                    ix3.insert(y, hint_at(9)).expect("insert");
                    let got = ix3.get_many(&[y]).expect("get_many");
                    assert!(got[0].is_some(), "the insert is visible");
                });
                *slot.lock().expect("slot") = Some(r);
            }));
        });
        let (s5, fb) = footer_of(5, x);
        ix.absorb(&[(s5, fb)]).expect("absorb");
        ABSORB_HOOK.with(|h| *h.borrow_mut() = None);
        let (done, handle) = inside.lock().expect("slot").take().expect("the hook ran");
        assert!(
            done,
            "an insert and a read were stopped while absorb ran its lookups"
        );
        handle.join().expect("writer thread");
    }

    // ------------------------------------------------------- the dedup floor

    fn hint_in(epoch: u64, s: u64) -> Hint {
        Hint {
            seg: ObjId::new(epoch, s).expect("seg"),
            off: 0,
            clen: 500,
        }
    }

    fn hit_seg(ix: &LsmIndex, id: ChunkId) -> Option<SegId> {
        ix.get_for_dedup(&id).expect("dedup").map(|h| h.hint.seg)
    }

    /// The floor refuses a segment of an earlier epoch whatever the vouch
    /// says; the scope alone lets a vouched one through (the control).
    #[test]
    fn the_floor_refuses_a_hit_of_an_earlier_epoch_even_when_it_is_vouched() {
        let dir = tempfile::tempdir().expect("tmp");
        let ix = open_test(dir.path());
        let (old, new) = (cid_of(1), cid_of(2));
        ix.insert(old, hint_in(1, 5)).expect("insert");
        ix.insert(new, hint_in(2, 6)).expect("insert");
        ix.set_dedup_scope(2);
        ix.vouch_for_dedup(2, &[ObjId::new(1, 5).expect("seg")]);
        assert_eq!(
            hit_seg(&ix, old),
            Some(ObjId::new(1, 5).expect("seg")),
            "control: the vouch lets the earlier epoch through"
        );
        assert_eq!(ix.dedup_floor_epoch(), 0);
        ix.set_dedup_floor_epoch(2).expect("floor");
        assert_eq!(ix.dedup_floor_epoch(), 2);
        assert_eq!(hit_seg(&ix, old), None, "the floor refuses the vouched hit");
        assert_eq!(
            hit_seg(&ix, new),
            Some(ObjId::new(2, 6).expect("seg")),
            "a segment of the floor's epoch is not below it"
        );
        // A later vouch cannot lift it either.
        ix.vouch_for_dedup(2, &[ObjId::new(1, 5).expect("seg")]);
        assert_eq!(hit_seg(&ix, old), None);
    }

    /// It only rises, and a raise of the scope does not touch it.
    #[test]
    fn the_floor_only_rises_and_the_scope_does_not_move_it() {
        let dir = tempfile::tempdir().expect("tmp");
        let ix = open_test(dir.path());
        ix.set_dedup_floor_epoch(3).expect("floor");
        ix.set_dedup_floor_epoch(1).expect("a lower floor");
        assert_eq!(ix.dedup_floor_epoch(), 3, "never lowered");
        ix.set_dedup_scope(9);
        assert_eq!(ix.dedup_floor_epoch(), 3, "the scope is another gate");
    }

    /// Every way an entry reaches the index after the floor stands leaves the
    /// floor in force (R2 iii): `insert`, `relocate`, the flag clear of an
    /// un-condemn (R2 ii: the complete-index path), the vouch, `persist` (the
    /// entry is then answered from a run) and `absorb` (footers of old
    /// segments).
    #[test]
    fn every_write_path_leaves_the_floor_in_force() {
        let dir = tempfile::tempdir().expect("tmp");
        let ix = open_test(dir.path());
        ix.set_dedup_scope(3);
        ix.set_dedup_floor_epoch(3).expect("floor");
        let old_seg = ObjId::new(1, 5).expect("seg");
        let this = hint_in(3, 9);

        // insert: an entry of an earlier epoch is refused, one of this epoch is not.
        let a = cid_of(10);
        ix.insert(a, hint_in(1, 5)).expect("insert");
        assert_eq!(hit_seg(&ix, a), None, "insert");
        let b = cid_of(11);
        ix.insert(b, this).expect("insert");
        assert_eq!(hit_seg(&ix, b), Some(this.seg), "control: this epoch hits");

        // relocate: moved onto a segment of an earlier epoch, it stays refused;
        // moved onto this tenure's, it hits.
        let c = cid_of(12);
        ix.insert(c, hint_in(3, 8)).expect("insert");
        assert!(ix
            .relocate(&c, &hint_in(3, 8), &hint_in(2, 7))
            .expect("relocate"));
        assert_eq!(hit_seg(&ix, c), None, "relocate onto an earlier epoch");
        assert!(ix
            .relocate(&c, &hint_in(2, 7), &this)
            .expect("relocate again"));
        assert_eq!(hit_seg(&ix, c), Some(this.seg), "relocate onto this epoch");

        // un-condemn: the flag goes, the floor stays.
        ix.mark_condemned_all(&[old_seg]).expect("flag");
        ix.unmark_condemned_all(&[old_seg]).expect("unflag");
        ix.mark_condemned(old_seg).expect("flag");
        ix.unmark_condemned(old_seg).expect("unflag");
        assert_eq!(hit_seg(&ix, a), None, "un-condemn");

        // vouch.
        ix.vouch_for_dedup(3, &[old_seg]);
        assert_eq!(hit_seg(&ix, a), None, "vouch");

        // persist: the entries are answered from a run now.
        ix.persist(ObjId::new(3, 9).expect("seg")).expect("persist");
        assert_eq!(hit_seg(&ix, a), None, "persist");
        assert_eq!(hit_seg(&ix, b), Some(this.seg), "persist keeps this epoch");

        // absorb: a footer of an old segment brings its entry in.
        let d = cid_of(13);
        let (s5, fb) = footer_of(5, d);
        ix.absorb(&[(s5, fb)]).expect("absorb");
        assert!(ix.get(&d).expect("get").is_some(), "the footer entry is in");
        assert_eq!(hit_seg(&ix, d), None, "absorb");
    }
}
