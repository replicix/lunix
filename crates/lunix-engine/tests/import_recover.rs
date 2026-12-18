//! Recovery and GC of a volume whose index is lazy or whose segments live in a
//! bucket as well (M13 run B): the lazy catch-up, the lost-state check, no
//! existence pass over a remote tier, the staged bytes in the ledger and the
//! GC gate.
//!
//! The volume is first written by an ordinary engine (several commits, so the
//! chain names segments and index runs); the engine under test then opens the
//! same images over a tier that says "segments live in a bucket as well" and an
//! index that can be lazy, and counts what recovery asks of both.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use lunix_engine::{Engine, EngineDeps, OpenError, SimpleDestager};
use lunix_format::commit::{Commit, Full};
use lunix_format::segment::FooterBody;
use lunix_format::{ChunkId, Hint, IdPrefix, RunId, SegId};
use lunix_iface::block::{BlockEngine, IoOp, IoStatus, QueueConfig, QueueHandler, QueueId, Tag};
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::gc::{
    Collector, GcBudget, GcControl, GcParams, GcPassSummary, GcProgress, GcState, GcStats, GcView,
};
use lunix_iface::index::{
    CatchUpReport, ChunkIndex, DedupHit, IndexMode, IndexedChunk, RunRef, RunSource,
};
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::{
    CommitStore, ExtentLocation, PackRead, SegmentFooters, SegmentInfo, SegmentStore, SegmentWriter,
};
use lunix_iface::{Error, ErrorKind, Result};
use lunix_testkit::{MemIndex, MemJournal, MemSpace, MemSpaceConfig, MemStore, TestCompleter};

const CS: u32 = 16 << 10;

// ---------------------------------------------------------------- the seams

/// What recovery asked of the index.
#[derive(Default)]
struct Counts {
    catch_up: AtomicU64,
    catch_up_local: AtomicU64,
    ensure_pending: AtomicU64,
    retire: AtomicU64,
    drop_segment: AtomicU64,
    /// The segments each `catch_up_local` call was given.
    local_args: Mutex<Vec<Vec<SegId>>>,
}

/// The testkit index with call counts, and a settable "bytes being staged"
/// (what the warmer's reservation looks like to the ledger).
struct Fwd {
    inner: Arc<MemIndex>,
    counts: Arc<Counts>,
    staged: Arc<AtomicU64>,
}

impl ChunkIndex for Fwd {
    fn set_dedup_scope(&self, epoch: u64) {
        self.inner.set_dedup_scope(epoch)
    }
    fn vouch_for_dedup(&self, scope: u64, segs: &[lunix_format::SegId]) {
        self.inner.vouch_for_dedup(scope, segs)
    }
    fn dedup_scope(&self) -> u64 {
        self.inner.dedup_scope()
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
    fn get_by_prefix(&self, prefix: &IdPrefix) -> Result<Vec<IndexedChunk>> {
        self.inner.get_by_prefix(prefix)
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
        self.counts.retire.fetch_add(1, Ordering::SeqCst);
        self.inner.retire_segments(segs)
    }
    fn condemned(&self) -> Result<Vec<SegId>> {
        self.inner.condemned()
    }
    fn drop_segment(&self, seg: SegId) -> Result<()> {
        self.counts.drop_segment.fetch_add(1, Ordering::SeqCst);
        self.inner.drop_segment(seg)
    }
    fn persist(&self, upto: SegId) -> Result<Vec<RunRef>> {
        self.inner.persist(upto)
    }
    fn runs(&self) -> Result<Vec<RunRef>> {
        self.inner.runs()
    }
    fn all_runs(&self) -> Result<Vec<RunRef>> {
        self.inner.all_runs()
    }
    fn catch_up(&self, segs: &[SegId], footers: &dyn SegmentFooters) -> Result<CatchUpReport> {
        self.counts.catch_up.fetch_add(1, Ordering::SeqCst);
        self.inner.catch_up(segs, footers)
    }
    fn rebuild(&self, segs: &[SegId], footers: &dyn SegmentFooters) -> Result<()> {
        self.inner.rebuild(segs, footers)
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
    fn pending_runs(&self) -> Result<Vec<RunId>> {
        self.inner.pending_runs()
    }
    fn lost_state(&self) -> bool {
        self.inner.lost_state()
    }
    fn adopt_run(&self, id: RunId, len: u64, src: &mut dyn RunSource) -> Result<RunRef> {
        self.inner.adopt_run(id, len, src)
    }
    fn absorb(&self, footers: &[(SegId, FooterBody)]) -> Result<u64> {
        self.inner.absorb(footers)
    }
    fn replace_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        self.inner.replace_pending(pending, absorb)
    }
    fn ensure_pending(&self, pending: &[RunId], absorb: &[SegId]) -> Result<()> {
        self.counts.ensure_pending.fetch_add(1, Ordering::SeqCst);
        self.inner.ensure_pending(pending, absorb)
    }
    fn finish_lazy(&self) -> Result<()> {
        self.inner.finish_lazy()
    }
    fn catch_up_local(
        &self,
        segs: &[SegId],
        footers: &dyn SegmentFooters,
    ) -> Result<CatchUpReport> {
        self.counts.catch_up_local.fetch_add(1, Ordering::SeqCst);
        self.counts
            .local_args
            .lock()
            .expect("lock")
            .push(segs.to_vec());
        self.inner.catch_up_local(segs, footers)
    }
    fn staged_bytes(&self) -> Result<u64> {
        Ok(self.staged.load(Ordering::SeqCst))
    }
}

/// Segments as a store with a remote tier sees them: `list` shows every
/// segment, `list_local` only the ones on this disk (the bench's
/// `not_local`), `footer` is counted and can be made `NotFound` (a bucket
/// that does not answer for the segment).
struct Tier {
    inner: GStore,
    remote: bool,
    footers: Arc<Mutex<Vec<SegId>>>,
    no_footer: Arc<Mutex<HashSet<SegId>>>,
}

impl SegmentStore for Tier {
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        self.inner.open_segment()
    }
    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.inner.read_extent(hint, out)
    }
    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.inner.read_extent_cached(hint, out)
    }
    fn reject_extent(&self, hint: &Hint) {
        self.inner.reject_extent(hint);
    }
    fn locate(&self, hint: &Hint) -> Result<ExtentLocation> {
        self.inner.locate(hint)
    }
    fn footer(&self, seg: SegId) -> Result<FooterBody> {
        self.footers.lock().expect("lock").push(seg);
        if self.no_footer.lock().expect("lock").contains(&seg) {
            return Err(Error::not_found("segment"));
        }
        self.inner.footer(seg)
    }
    fn list(&self) -> Result<Vec<SegmentInfo>> {
        SegmentStore::list(&self.inner)
    }
    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        self.inner.list_local()
    }
    fn has_remote_tier(&self) -> bool {
        self.remote
    }
    fn size(&self, seg: SegId) -> Result<Option<u64>> {
        SegmentStore::size(&self.inner, seg)
    }
    fn delete(&self, seg: SegId) -> Result<u64> {
        SegmentStore::delete(&self.inner, seg)
    }
}

/// A collector that counts what the engine asks of it.
#[derive(Default)]
struct Asked {
    steps: AtomicU64,
    dry_runs: AtomicU64,
    urgents: AtomicU64,
    requests: AtomicU64,
}

struct Counting(Arc<Asked>);

impl Collector for Counting {
    fn step(&mut self, _v: &GcView<'_>, _b: GcBudget) -> Result<GcProgress> {
        self.0.steps.fetch_add(1, Ordering::SeqCst);
        Ok(GcProgress {
            moved: Vec::new(),
            freed: 0,
            state: GcState::Idle,
            done: true,
            cut_wanted: false,
        })
    }
    fn urgent(&mut self, _v: &GcView<'_>, _w: u64) -> Result<GcProgress> {
        self.0.urgents.fetch_add(1, Ordering::SeqCst);
        Ok(GcProgress {
            moved: Vec::new(),
            freed: 0,
            state: GcState::Idle,
            done: true,
            cut_wanted: false,
        })
    }
    fn dry_run(&mut self, _v: &GcView<'_>) -> Result<GcPassSummary> {
        self.0.dry_runs.fetch_add(1, Ordering::SeqCst);
        Ok(GcPassSummary::default())
    }
    fn request_pass(&mut self) -> bool {
        self.0.requests.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn stats(&self) -> GcStats {
        GcStats::default()
    }
}

fn gc_on(cfg: &mut lunix_engine::EngineConfig) {
    cfg.gc_budget = Some(GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 1 << 20,
    });
    cfg.gc_params = Some(GcParams {
        retain_last: 2,
        grace: Duration::from_secs(60),
        read_timeout: Duration::from_secs(10),
        rate_bytes_per_s: 64 << 20,
        live_threshold: 0.5,
        chunk_size: CS,
        id_len: lunix_format::IdLen::Sixteen,
    });
}

// ---------------------------------------------------------------- the bench

/// What a test chooses about the engine under test.
struct Setup {
    /// The index, built from the volume's image.
    index: Arc<MemIndex>,
    remote: bool,
    collector: Option<Arc<Asked>>,
    /// Segments whose footer the bucket does not answer for (`NotFound`).
    no_footer: Vec<SegId>,
}

/// An engine opened over the lazy seams.
struct Opened {
    engine: Engine,
    space: Arc<MemSpace>,
    queues: Vec<Box<dyn QueueHandler>>,
    done: TestCompleter,
    counts: Arc<Counts>,
    staged: Arc<AtomicU64>,
    footers: Arc<Mutex<Vec<SegId>>>,
    next_tag: u16,
    completed: HashMap<Tag, IoStatus>,
}

impl Opened {
    fn index_charge(&self) -> u64 {
        self.space.snapshot().by_kind[SpaceKind::Index.index()]
    }

    /// One chunk of data, then a commit.
    fn commit_with_data(&mut self, seed: u64) {
        let off = (seed % 32) * u64::from(CS);
        let data = pattern(seed, CS as usize);
        let tag = self.next_tag();
        let mut buf = data;
        let req = lunix_iface::block::IoRequest {
            tag,
            op: IoOp::Write,
            fua: false,
            offset_bytes: off,
            len: CS,
        };
        self.queues[0].on_request(req, &mut buf, &mut self.done);
        self.collect();
        while !self.completed.contains_key(&tag) {
            self.queues[0].poll(&mut self.done);
            self.collect();
        }
        assert!(self.completed.remove(&tag).expect("done").is_ok());
        self.engine.commit_now(false).expect("commit");
    }

    fn next_tag(&mut self) -> Tag {
        self.next_tag += 1;
        Tag(self.next_tag)
    }

    fn collect(&mut self) {
        for (t, s) in self.done.take_completed() {
            self.completed.insert(t, s);
        }
    }
}

/// Opens `v`'s images over the lazy seams.
fn open_over(v: &Vol, store: MemStore, setup: &Setup) -> std::result::Result<Opened, OpenError> {
    let journal = Arc::new(MemJournal::from_image(&v.journal));
    journal.set_completion_mode(v.jcfg.mode);
    journal.set_marks(v.marks);
    *lock(&v.checks.store) = Some(store.clone());
    *lock(&v.checks.index) = Some(Arc::clone(&setup.index));
    let space = MemSpace::new(
        v.space_cfg
            .unwrap_or_else(|| MemSpaceConfig::new(v.space_capacity).headroom(256 << 20)),
        v.clock.clone(),
    );
    let g = GStore {
        inner: store.clone(),
        checks: Arc::clone(&v.checks),
        faults: Arc::clone(&v.read_faults),
    };
    let counts = Arc::new(Counts::default());
    let staged = Arc::new(AtomicU64::new(0));
    let footers = Arc::new(Mutex::new(Vec::new()));
    let no_footer = Arc::new(Mutex::new(
        setup.no_footer.iter().copied().collect::<HashSet<_>>(),
    ));
    let segments: Arc<dyn SegmentStore> = Arc::new(Tier {
        inner: g.clone(),
        remote: setup.remote,
        footers: Arc::clone(&footers),
        no_footer: Arc::clone(&no_footer),
    });
    let map_packs: Arc<dyn PackRead> = Arc::new(g.clone());
    let ext: Arc<dyn ExtentCodec> = Arc::clone(&v.ext);
    let mut cfg = v.config();
    if setup.collector.is_some() {
        gc_on(&mut cfg);
    }
    let deps = EngineDeps {
        dir: Arc::new(store.clone()),
        segments,
        packs: Arc::new(g.clone()),
        commits: Arc::new(g.clone()),
        checkpoint: Arc::new(store.clone()),
        pins: Arc::new(store.clone()),
        gc_state: Arc::new(store.clone()),
        floor: v.floor.clone(),
        journal: Arc::new(GJournal {
            inner: Arc::clone(&journal),
            checks: Arc::clone(&v.checks),
        }),
        overlay: Arc::new(lunix_testkit::FlatOverlay::new(u64::from(v.cs) / BLOCK)),
        index: Arc::new(Fwd {
            inner: Arc::clone(&setup.index),
            counts: Arc::clone(&counts),
            staged: Arc::clone(&staged),
        }),
        extents: Arc::clone(&ext),
        commit_codec: Arc::clone(&v.commit_codec),
        space: space.clone(),
        clock: v.clock.clone(),
        maps: Arc::new(FlatOpener {
            codec: ext,
            packs: map_packs,
            id_len: v.id_len,
            dirty_cap: v.dirty_cap,
            walk_faults: Arc::clone(&v.walk_faults),
        }),
        destager: Arc::new(SimpleDestager),
        collector: setup
            .collector
            .as_ref()
            .map(|a| Box::new(Counting(Arc::clone(a))) as Box<dyn Collector>),
        authority: Arc::clone(&v.authority),
        observer: Arc::clone(&v.observer),
        pressure: v.pressure.clone(),
        hooks: v.hooks.clone(),
    };
    let engine = Engine::open(cfg, deps)?;
    let mut queues = Vec::new();
    for q in 0..v.lanes {
        queues.push(
            engine
                .queue_handler(&QueueConfig {
                    queue: QueueId(q),
                    nr_queues: v.lanes,
                    depth: 128,
                    max_io_buf_bytes: 4 << 20,
                })
                .expect("queue handler"),
        );
    }
    Ok(Opened {
        engine,
        space,
        queues,
        done: TestCompleter::new(4 << 20),
        counts,
        staged,
        footers,
        next_tag: 0,
        completed: HashMap::new(),
    })
}

/// A volume written by an ordinary engine: `commits` commits of one chunk
/// each, so the chain names segments and index runs.
fn written(commits: u64) -> Vol {
    let mut v = Vol::create(CS, 64, 2, lunix_testkit::JournalMode::Mixed(13));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for seed in 1..=commits {
        assert!(r
            .write(
                0,
                (seed % 32) * u64::from(CS),
                &pattern(seed, CS as usize),
                false
            )
            .is_ok());
        r.engine.commit_now(false).expect("commit");
    }
    let p = r.stop();
    v.absorb(p, 1);
    v
}

fn store_of(v: &Vol) -> MemStore {
    MemStore::from_image(&v.store)
}

fn index_of(v: &Vol, store: &MemStore) -> Arc<MemIndex> {
    Arc::new(MemIndex::from_image(store.mem_ids(), &v.index))
}

/// The segments the retained window's FULLs name, ascending: what recovery
/// catches up (the tip FULL's `chain_floor` up to the tip).
fn named(v: &Vol, store: &MemStore) -> Vec<SegId> {
    let floor = tip_full(v, store).chain_floor;
    let tip = CommitStore::tip(store).expect("tip").expect("a commit");
    let mut out = Vec::new();
    for s in floor.0..=tip.0 {
        let seq = lunix_format::CommitSeq(s);
        let bytes = CommitStore::get(store, seq).expect("commit");
        if let Commit::Full(f) = v.codec.open_commit(seq, &bytes).expect("open") {
            out.extend(f.new_segments.iter().copied());
        }
    }
    out.sort_unstable();
    out
}

fn tip_full(v: &Vol, store: &MemStore) -> Full {
    let tip = CommitStore::tip(store).expect("tip").expect("a commit");
    let bytes = CommitStore::get(store, tip).expect("tip bytes");
    match v.codec.open_commit(tip, &bytes).expect("open") {
        Commit::Full(f) => f,
        other => panic!("a FULL expected: {other:?}"),
    }
}

fn entries(ix: &MemIndex) -> Vec<(ChunkId, Hint)> {
    let mut out = Vec::new();
    ix.iter_entries(&mut |e| out.push((e.id, e.hint)))
        .expect("iter");
    out
}

// ------------------------------------------------------------------- B1

#[test]
fn recover_lazy_reads_no_footer() {
    let v = written(5);
    let store = store_of(&v);
    let segs = named(&v, &store);
    assert!(segs.len() >= 2, "the window names segments: {segs:?}");
    // Every segment lives in the bucket only; the index is a fresh lazy one.
    lock(&v.read_faults.not_local).extend(segs.iter().copied());
    let index = index_of(&v, &store);
    index.replace_pending(&[], &segs).expect("lazy");
    let o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert!(
        o.footers.lock().expect("lock").is_empty(),
        "no footer is read to open a lazy volume: {:?}",
        o.footers.lock().expect("lock")
    );
    assert_eq!(o.counts.catch_up.load(Ordering::SeqCst), 0);
    assert_eq!(
        *o.counts.local_args.lock().expect("lock"),
        vec![Vec::<SegId>::new()],
        "the local catch-up is asked about no segment"
    );
    assert_eq!(index.mode(), IndexMode::Lazy);
    assert_eq!(o.engine.recovery_report().catch_up.inserted, 0);
    assert!(entries(&index).is_empty(), "nothing was indexed");
}

#[test]
fn recover_lazy_catches_up_local_segments_and_persists() {
    let v = written(3);
    let store = store_of(&v);
    let segs = named(&v, &store);
    let (&local, remote) = segs.split_last().expect("segments");
    lock(&v.read_faults.not_local).extend(remote.iter().copied());
    let index = index_of(&v, &store);
    index.replace_pending(&[], &segs).expect("lazy");
    assert!(index.all_runs().expect("runs").is_empty());
    let tip_before = CommitStore::tip(&store).expect("tip");
    let o = open_over(
        &v,
        store.clone(),
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert_eq!(
        *o.footers.lock().expect("lock"),
        vec![local],
        "only the segment on this disk had its footer read"
    );
    let got = entries(&index);
    assert!(!got.is_empty(), "the local segment is indexed");
    assert!(got.iter().all(|(_, h)| h.seg == local), "and only it");
    // Persisted at open, before any cut (N13): no memtable entry is left and
    // a run holds them, while the chain did not move.
    assert_eq!(index.dirty_entries(), 0, "persisted");
    assert_eq!(index.all_runs().expect("runs").len(), 1);
    assert_eq!(CommitStore::tip(&store).expect("tip"), tip_before);
    assert_eq!(index.mode(), IndexMode::Lazy);
}

#[test]
fn recover_reinstates_pending_from_tip_full() {
    let v = written(3);
    let store = store_of(&v);
    let full = tip_full(&v, &store);
    assert!(!full.index_packs.is_empty(), "the FULL names runs");
    // The manifest is gone: no runs, and the index says it lost its state.
    let index = Arc::new(MemIndex::new(store.mem_ids()));
    index.mark_lost();
    let o = open_over(
        &v,
        store.clone(),
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert_eq!(o.counts.ensure_pending.load(Ordering::SeqCst), 1);
    assert_eq!(index.mode(), IndexMode::Lazy, "lazy again, never Complete");
    assert!(!index.lost_state(), "re-derived");
    assert_eq!(
        index.pending_runs().expect("pending"),
        full.index_packs,
        "the runs the newest FULL at or below the floor names"
    );
    assert_eq!(
        index.absorb_list(),
        named(&v, &store),
        "the segments of the local window"
    );
    // And a FULL cut now keeps naming the runs: `runs()` lists pending ids.
    let listed: Vec<RunId> = index.runs().expect("runs").iter().map(|r| r.id).collect();
    for id in &full.index_packs {
        assert!(listed.contains(id), "{id:?} is still named");
    }
}

#[test]
fn recover_after_merge_stays_complete() {
    let v = written(3);
    let store = store_of(&v);
    let full = tip_full(&v, &store);
    let segs = named(&v, &store);
    // What the engine's own `persist` leaves: the runs the tip FULL names are
    // merged into one the FULL does not name. That is no loss.
    let index = index_of(&v, &store);
    index
        .rebuild(&segs, &store)
        .expect("merge into one new run");
    let installed: Vec<RunId> = index.runs().expect("runs").iter().map(|r| r.id).collect();
    assert_eq!(installed.len(), 1);
    assert!(
        full.index_packs.iter().all(|r| !installed.contains(r)),
        "the FULL names runs that are no longer installed"
    );
    let o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert_eq!(o.counts.ensure_pending.load(Ordering::SeqCst), 0);
    assert_eq!(index.mode(), IndexMode::Complete, "an ordinary restart");
    assert!(index.pending_runs().expect("pending").is_empty());
}

#[test]
fn recover_remote_tier_has_no_existence_pass() {
    let v = written(3);
    let store = store_of(&v);
    let segs = named(&v, &store);
    let index = index_of(&v, &store);
    index.rebuild(&segs, &store).expect("one run covers all");
    // Every segment lives in the bucket only.
    lock(&v.read_faults.not_local).extend(segs.iter().copied());
    let o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert_eq!(
        o.counts.catch_up.load(Ordering::SeqCst),
        0,
        "the existence pass of `catch_up` never runs over a tier"
    );
    assert_eq!(o.counts.catch_up_local.load(Ordering::SeqCst), 1);
    assert!(
        o.footers.lock().expect("lock").is_empty(),
        "a covered segment has no footer fetched: {:?}",
        o.footers.lock().expect("lock")
    );
    assert_eq!(index.mode(), IndexMode::Complete);
}

#[test]
fn catch_up_local_never_retires() {
    let v = written(3);
    let store = store_of(&v);
    let segs = named(&v, &store);
    let (&last, rest) = segs.split_last().expect("segments");
    // The index covers all but the newest segment, and the bucket does not
    // answer for that one's footer (a lagging listing, a transient fault): not
    // found is not gone.
    let index = index_of(&v, &store);
    index.rebuild(rest, &store).expect("covers all but one");
    let before = entries(&index);
    assert!(!before.is_empty());
    lock(&v.read_faults.not_local).extend(segs.iter().copied());
    let r = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: vec![last],
        },
    );
    let e = match r {
        Ok(_) => panic!("a footer that is not found must fail the open, not retire"),
        Err(e) => e,
    };
    assert!(e.to_string().to_lowercase().contains("not found"), "{e}");
    assert_eq!(entries(&index), before, "no entry was dropped");
    assert!(index.condemned().expect("condemned").is_empty());
}

#[test]
fn recover_complete_unchanged() {
    // No remote tier: the catch-up is today's, existence pass included. A
    // segment that is gone is retired and its entries dropped.
    let v = written(3);
    let store = store_of(&v);
    let segs = named(&v, &store);
    let index = index_of(&v, &store);
    let victim = segs[0];
    SegmentStore::delete(&store, victim).expect("delete");
    let o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: false,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert_eq!(o.counts.catch_up.load(Ordering::SeqCst), 1);
    assert_eq!(o.counts.catch_up_local.load(Ordering::SeqCst), 0);
    assert!(
        entries(&index).iter().all(|(_, h)| h.seg != victim),
        "the entries of the gone segment are dropped"
    );
    assert_eq!(index.mode(), IndexMode::Complete);
}

#[test]
fn recover_reinstates_pending_from_below_the_window() {
    // The publisher is behind by more than the window: every retained FULL is
    // above the rollback floor, so the FULL at the floor is found in the
    // commit store below the window, not in the retained chain.
    let v = written(6);
    let store = store_of(&v);
    let tip = tip_full(&v, &store);
    let below = lunix_format::CommitSeq(tip.chain_floor.0 - 1);
    let bytes = CommitStore::get(&store, below).expect("commit below the window");
    let Commit::Full(older) = v.codec.open_commit(below, &bytes).expect("open") else {
        panic!("a FULL expected below the window");
    };
    assert!(!older.index_packs.is_empty());
    *lock(&v.floor.floor) = Some(lunix_format::local::RollbackFloor {
        max_commit_seq: below,
        tip_hash: v.codec.object_hash(&bytes),
    });
    let index = Arc::new(MemIndex::new(store.mem_ids()));
    index.mark_lost();
    open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("the open finds the FULL at the floor below the window");
    assert_eq!(index.mode(), IndexMode::Lazy);
    assert_eq!(index.pending_runs().expect("pending"), older.index_packs);
}

#[test]
fn recover_complete_tier_absorbs_remote_footers_as_hinted() {
    // Complete over a remote tier: a segment that is not on this disk is
    // indexed through `absorb` (a run, Hinted), never as a memtable hit that
    // destage would adopt without confirming.
    let v = written(3);
    let store = store_of(&v);
    let segs = named(&v, &store);
    let (&last, rest) = segs.split_last().expect("segments");
    let index = index_of(&v, &store);
    index.rebuild(rest, &store).expect("covers all but one");
    let id = SegmentStore::footer(&store, last).expect("footer").entries[0].chunk_id;
    lock(&v.read_faults.not_local).insert(last);
    open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert_eq!(
        index.dirty_entries(),
        0,
        "nothing remote entered the memtable"
    );
    let hit = index.get_for_dedup(&id).expect("dedup").expect("indexed");
    assert_eq!(hit.confirm, lunix_iface::index::Confirm::Hinted);
    assert_eq!(hit.hint.seg, last);
}

// ------------------------------------------------------------------ B1b

#[test]
fn true_up_counts_staged_run_bytes() {
    let v = written(1);
    let store = store_of(&v);
    let index = index_of(&v, &store);
    let mut o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: false,
            collector: None,
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    let runs = |ix: &MemIndex| -> u64 {
        ix.all_runs()
            .expect("runs")
            .iter()
            .map(|r| r.size_bytes)
            .sum()
    };
    // The warmer has reserved the bytes of a run it is fetching: the file is
    // staged, `all_runs` does not list it, the index says how big it is.
    let staged = 5 << 20;
    o.staged.store(staged, Ordering::SeqCst);
    o.commit_with_data(2);
    assert_eq!(
        o.index_charge(),
        runs(&index) + staged,
        "the true-up keeps the reservation instead of erasing it"
    );
    // Once the file is renamed it is a run, and no longer staged.
    o.staged.store(0, Ordering::SeqCst);
    o.commit_with_data(3);
    assert_eq!(o.index_charge(), runs(&index), "released with the staging");
}

// ------------------------------------------------------------------- B2

#[test]
fn gc_refuses_while_lazy() {
    let v = written(2);
    let store = store_of(&v);
    let segs = named(&v, &store);
    let index = index_of(&v, &store);
    index.replace_pending(&[], &segs).expect("lazy");
    let asked = Arc::new(Asked::default());
    let o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: Some(Arc::clone(&asked)),
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    for dry in [false, true] {
        let e = GcControl::run_pass(&o.engine, dry).expect_err("refused while lazy");
        assert_eq!(e.kind(), ErrorKind::IndexLazy, "dry_run={dry}: {e}");
    }
    assert!(GcControl::run_urgent(&o.engine, 1 << 20).is_err());
    assert_eq!(
        asked.steps.load(Ordering::SeqCst)
            + asked.dry_runs.load(Ordering::SeqCst)
            + asked.urgents.load(Ordering::SeqCst)
            + asked.requests.load(Ordering::SeqCst),
        0,
        "the collector was never called"
    );
}

/// M17 c3 S3: an urgent pass on a lazy index is typed `IndexLazy` every time
/// (it does not count as a pass, so no pause answers `Ok(0)` in its place),
/// never reaches the collector, and poisons nothing: the engine still takes a
/// write and a commit, and the next urgent pass is typed the same way.
#[test]
fn an_urgent_pass_on_a_lazy_index_is_not_throttled_and_poisons_nothing() {
    let v = written(2);
    let store = store_of(&v);
    let segs = named(&v, &store);
    let index = index_of(&v, &store);
    index.replace_pending(&[], &segs).expect("lazy");
    let asked = Arc::new(Asked::default());
    let mut o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: Some(Arc::clone(&asked)),
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert_eq!(index.mode(), IndexMode::Lazy, "state exists: a lazy index");
    for round in 0..3 {
        let e = GcControl::run_urgent(&o.engine, 1 << 20).expect_err("lazy index");
        assert_eq!(e.kind(), ErrorKind::IndexLazy, "round {round}: {e}");
    }
    o.commit_with_data(5);
    assert_eq!(
        asked.urgents.load(Ordering::SeqCst) + asked.steps.load(Ordering::SeqCst),
        0,
        "the collector was never called"
    );
    let e = GcControl::run_urgent(&o.engine, 1 << 20).expect_err("still lazy after a commit");
    assert_eq!(e.kind(), ErrorKind::IndexLazy, "{e}");
}

#[test]
fn gc_runs_after_finish() {
    let v = written(2);
    let store = store_of(&v);
    let index = index_of(&v, &store);
    index.ensure_pending(&[], &[]).expect("lazy, nothing to do");
    let asked = Arc::new(Asked::default());
    let o = open_over(
        &v,
        store,
        &Setup {
            index: Arc::clone(&index),
            remote: true,
            collector: Some(Arc::clone(&asked)),
            no_footer: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())
    .expect("open");
    assert!(GcControl::run_pass(&o.engine, true).is_err(), "still lazy");
    index.finish_lazy().expect("finish");
    assert_eq!(index.mode(), IndexMode::Complete);
    GcControl::run_pass(&o.engine, true).expect("a dry run now runs");
    assert_eq!(asked.dry_runs.load(Ordering::SeqCst), 1);
}
