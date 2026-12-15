//! Index warming (M13, run F): the pending runs are fetched and checked, the
//! footers of the import's segments are absorbed in batches, and only then the
//! lazy state ends. Real index, real import, real commit window; the bucket is
//! the fault store and the footers come from memory.

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/warm.rs"]
mod warm;

use std::sync::{Arc, Mutex};

use lunix_format::index_run::ENTRIES_PER_BLOCK;
use lunix_format::segment::FooterBody;
use lunix_format::{paths, ChunkId, CryptoMode, Hint, IdPrefix, RunId, SegId};
use lunix_iface::index::{
    CatchUpReport, ChunkIndex, Confirm, DedupHit, IndexMode, IndexedChunk, RunRef, RunSource,
    ABSORB_MAX_FOOTERS,
};
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::SegmentFooters;
use lunix_iface::sync::FenceState;
use lunix_iface::{Error, Result};
use lunix_index::LsmIndex;
use lunix_s3::{LaneKind, ReqKind};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::import::{NoWarmPoints, Retry, WarmPhase, WarmStop, Warmer, WARM_POINTS};

use build::{run_ids, seg_ids};
use policy::{CHUNKS, MODES};
use warm::*;

fn plain() -> Fixture {
    Fixture::new(CryptoMode::Plain, CHUNKS[0])
}

fn warm_to_the_end(fx: &Fixture, index: Arc<dyn ChunkIndex>) -> lunix_sync::import::WarmStatus {
    let w = Warmer::start(fx.deps(index, Arc::new(NoWarmPoints))).expect("start");
    settle(&w, ended);
    w.wait()
}

fn io_error() -> Error {
    Error::Io(std::io::Error::other("injected"))
}

fn no_space() -> Error {
    Error::NoSpace
}

/// Operations of `kind` on runs, from the log entry `from` on (the import's
/// own HEADs of the runs come before it).
fn run_ops(fx: &Fixture, from: usize, kind: OpKind) -> Vec<String> {
    fx.w.bucket
        .ops()
        .into_iter()
        .skip(from)
        .filter(|o| o.kind == kind && o.key.contains("/index/"))
        .map(|o| o.key)
        .collect()
}

/// How many operations the bucket has logged so far.
fn logged(fx: &Fixture) -> usize {
    fx.w.bucket.ops().len()
}

/// A hook called before every range of a run.
type RangeHook = Arc<dyn Fn(usize) + Send + Sync>;

/// The ledger as the first read of a run saw it, around a simulated true-up.
#[derive(Clone, Copy)]
struct TrueUp {
    before: u64,
    staged: u64,
    listed: u64,
    after: u64,
}

/// The index with call records: every `absorb` and `adopt_run` of the warmer.
struct Spy {
    inner: Arc<LsmIndex>,
    absorbs: Mutex<Vec<(usize, usize)>>,
    /// Runs `adopt_run` was asked for (a staged copy), and runs installed in
    /// place.
    staged: Mutex<Vec<RunId>>,
    in_place: Mutex<Vec<RunId>>,
    /// Run first-read hook of `adopt_run`.
    on_first_read: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// Called before every range of a run with the number of ranges read so
    /// far.
    on_range: Mutex<Option<RangeHook>>,
}

impl Spy {
    fn new(inner: Arc<LsmIndex>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            absorbs: Mutex::new(Vec::new()),
            staged: Mutex::new(Vec::new()),
            in_place: Mutex::new(Vec::new()),
            on_first_read: Mutex::new(None),
            on_range: Mutex::new(None),
        })
    }
}

/// A source that runs a hook before its first read.
struct Probe<'a> {
    inner: &'a mut dyn RunSource,
    hook: Option<Box<dyn FnMut() + Send>>,
    each: Option<RangeHook>,
    reads: usize,
}

impl RunSource for Probe<'_> {
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> Result<()> {
        if let Some(mut h) = self.hook.take() {
            h();
        }
        if let Some(f) = &self.each {
            f(self.reads);
        }
        self.reads += 1;
        self.inner.read_range(offset, len, out)
    }
}

impl ChunkIndex for Spy {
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
    fn get_by_prefix(&self, p: &IdPrefix) -> Result<Vec<IndexedChunk>> {
        self.inner.get_by_prefix(p)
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
    fn unmark_condemned(&self, seg: SegId) -> Result<()> {
        self.inner.unmark_condemned(seg)
    }
    fn condemned(&self) -> Result<Vec<SegId>> {
        self.inner.condemned()
    }
    fn drop_segment(&self, seg: SegId) -> Result<()> {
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
    fn catch_up(&self, s: &[SegId], f: &dyn SegmentFooters) -> Result<CatchUpReport> {
        self.inner.catch_up(s, f)
    }
    fn rebuild(&self, s: &[SegId], f: &dyn SegmentFooters) -> Result<()> {
        self.inner.rebuild(s, f)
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
    fn adopt_run(&self, id: RunId, len: u64, src: &mut dyn RunSource) -> Result<RunRef> {
        self.staged.lock().expect("staged").push(id);
        let hook = self.on_first_read.lock().expect("hook").take();
        let each = self.on_range.lock().expect("hook").clone();
        self.inner.adopt_run(
            id,
            len,
            &mut Probe {
                inner: src,
                hook,
                each,
                reads: 0,
            },
        )
    }
    fn adopt_local_run(&self, id: RunId) -> Result<RunRef> {
        let r = self.inner.adopt_local_run(id);
        if r.is_ok() {
            self.in_place.lock().expect("in place").push(id);
        }
        r
    }
    fn absorb(&self, footers: &[(SegId, FooterBody)]) -> Result<u64> {
        let entries = footers.iter().map(|(_, f)| f.entries.len()).sum();
        self.absorbs
            .lock()
            .expect("absorbs")
            .push((footers.len(), entries));
        self.inner.absorb(footers)
    }
    fn absorb_todo(&self, window: &[SegId]) -> Result<Vec<SegId>> {
        self.inner.absorb_todo(window)
    }
    fn replace_pending(&self, p: &[RunId], a: &[SegId]) -> Result<()> {
        self.inner.replace_pending(p, a)
    }
    fn ensure_pending(&self, p: &[RunId], a: &[SegId]) -> Result<()> {
        self.inner.ensure_pending(p, a)
    }
    fn finish_lazy(&self) -> Result<()> {
        self.inner.finish_lazy()
    }
    fn staged_bytes(&self) -> Result<u64> {
        self.inner.staged_bytes()
    }
}

// ---- the lazy state an import leaves

#[test]
fn import_index_lazy() {
    for mode in MODES {
        for chunk in CHUNKS {
            let fx = Fixture::new(mode, chunk);
            let tag = fx.w.label();
            let want: u64 = runs_in_bucket()
                .iter()
                .map(|(id, e, c)| run_bytes(*id, e, c).len() as u64)
                .sum();
            assert!(want > 0, "{tag}: the runs have a size");
            let hint = fx.imported.as_ref().expect("imported").index;
            assert_eq!(hint.bytes, want, "{tag}: the HEAD total");
            assert_eq!(hint.unsized_runs, 0, "{tag}");
            let ix = fx.open_index();
            assert_eq!(ix.mode(), IndexMode::Lazy, "{tag}");
            assert_eq!(ix.pending_runs().expect("pending"), run_ids(), "{tag}");
            assert_eq!(
                ix.absorb_todo(&[]).expect("todo"),
                seg_ids(),
                "{tag}: the window's segments wait for their footers"
            );
            assert!(
                ix.get(&cid(1)).expect("get").is_none(),
                "{tag}: a lazy index proves nothing by a miss"
            );
        }
    }
}

#[test]
fn lazy_full_names_pending_runs() {
    let fx = plain();
    let ix = fx.open_index();
    let runs = ix.runs().expect("runs");
    assert_eq!(
        runs.iter().map(|r| r.id).collect::<Vec<_>>(),
        run_ids(),
        "a FULL cut now would still name both, ascending"
    );
    assert!(runs.iter().all(|r| r.size_bytes == 0 && r.entries == 0));
}

// ---- the warm

#[test]
fn warm_completes_and_the_index_is_whole() {
    for mode in MODES {
        for chunk in CHUNKS {
            let fx = Fixture::new(mode, chunk);
            let tag = fx.w.label();
            let ix = fx.open_index();
            let s = warm_to_the_end(&fx, ix.clone());
            assert_eq!(s.phase, WarmPhase::Done, "{tag}: {s}");
            assert_eq!((s.runs_done, s.segs_done), (2, 2), "{tag}");
            assert_eq!(ix.mode(), IndexMode::Complete, "{tag}");
            assert!(ix.pending_runs().expect("pending").is_empty(), "{tag}");
            assert!(ix.absorb_todo(&[]).expect("todo").is_empty(), "{tag}");
            assert_eq!(entries(&*ix), sorted(expected_entries()), "{tag}");
            // Fetched runs and absorbed footers alike are hints: an entry the
            // process did not write is confirmed at the extent before use.
            for (id, _) in expected_entries() {
                let hit = ix.get_for_dedup(&id).expect("dedup").expect("hit");
                assert_eq!(hit.confirm, Confirm::Hinted, "{tag}");
            }
            drop(ix);
            assert_eq!(
                fx.open_index().mode(),
                IndexMode::Complete,
                "{tag}: durable"
            );
        }
    }
}

#[test]
fn warm_resumes_after_crash() {
    for point in WARM_POINTS {
        let fx = plain();
        let ix = fx.open_index();
        let w = Warmer::start(fx.deps(ix.clone(), warm_crash_at(point))).expect("start");
        let s = settle(&w, ended);
        assert_eq!(
            s.phase,
            WarmPhase::Stopped(WarmStop::Point(point)),
            "{point}"
        );
        drop(w);
        drop(ix);

        let ix = fx.open_index();
        let from = logged(&fx);
        let left = ix.pending_runs().expect("pending");
        let s = warm_to_the_end(&fx, ix.clone());
        assert_eq!(s.phase, WarmPhase::Done, "{point}: {s}");
        assert_eq!(ix.mode(), IndexMode::Complete, "{point}");
        assert_eq!(entries(&*ix), sorted(expected_entries()), "{point}");
        // Resume is per run: a run installed before the crash is not fetched
        // again.
        assert_eq!(
            run_ops(&fx, from, OpKind::Head).len(),
            left.len(),
            "{point}: one HEAD per run still pending ({left:?})"
        );
    }
}

#[test]
fn warm_installs_a_leftover_run_in_place() {
    let fx = plain();
    // The state a death between the rename and the manifest swap leaves; the
    // startup accounting has charged the file.
    let (id, e, c) = runs_in_bucket().remove(0);
    let bytes = run_bytes(id, &e, &c);
    let name = paths::index_run(id);
    let file = name.rsplit('/').next().expect("file name");
    std::fs::write(fx.index_dir().join(file), &bytes).expect("leftover run");
    fx.space
        .charge(SpaceKind::Index, bytes.len() as u64)
        .expect("startup accounting");
    let spy = Spy::new(fx.open_index());
    assert_eq!(spy.pending_runs().expect("pending"), run_ids());
    let from = logged(&fx);
    let s = warm_to_the_end(&fx, spy.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert_eq!(entries(&*spy), sorted(expected_entries()));
    assert_eq!(
        *spy.in_place.lock().expect("in place"),
        [id],
        "verified where it lies"
    );
    assert_eq!(
        *spy.staged.lock().expect("staged"),
        [run_ids()[1]],
        "no second copy of the leftover was staged"
    );
    let touched: Vec<_> = run_ops(&fx, from, OpKind::Head)
        .into_iter()
        .chain(run_ops(&fx, from, OpKind::Get))
        .filter(|k| k.ends_with(file))
        .collect();
    assert!(
        touched.is_empty(),
        "run {file} was read from the disk: {touched:?}"
    );
    // The ledger matches the disk: the file the accounting counted, plus the
    // one run the warmer fetched and reserved.
    let (id9, e9, c9) = runs_in_bucket().remove(1);
    assert_eq!(
        fx.space.snapshot().by_kind[SpaceKind::Index.index()],
        (bytes.len() + run_bytes(id9, &e9, &c9).len()) as u64
    );
}

#[test]
fn warm_refetches_a_leftover_run_that_fails_its_checks() {
    let fx = plain();
    let (id, e, c) = runs_in_bucket().remove(0);
    let mut bad = run_bytes(id, &e, &c);
    bad[100] ^= 1;
    let name = paths::index_run(id);
    let file = name.rsplit('/').next().expect("file name");
    std::fs::write(fx.index_dir().join(file), &bad).expect("damaged leftover");
    let ix = fx.open_index();
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert_eq!(entries(&*ix), sorted(expected_entries()));
}

#[test]
fn warm_window_is_the_retained_chain() {
    // An older FULL below the newest FULL's chain_floor names segment 9; the
    // bucket's footer for it is gone. It is not part of the window.
    let fx = Fixture::seeded(CryptoMode::Plain, CHUNKS[0], warm::seed_with_old_full);
    let key =
        fx.w.vol
            .volume_key(&paths::commit(lunix_format::CommitSeq(3)))
            .expect("key");
    let old = fx.w.vol.get(&key, 1 << 20).expect("commit 3").body;
    {
        let vol = build::open_volume(&fx.w, &fx.dir);
        lunix_iface::store::CommitStore::put(&vol, lunix_format::CommitSeq(3), &old)
            .expect("an old commit left in the local store");
    }
    let ix = fx.open_index();
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert_eq!(ix.mode(), IndexMode::Complete);
    assert_eq!(entries(&*ix), sorted(expected_entries()));
}

#[test]
fn warm_stop_or_fence_ends_a_run_fetch_within_one_range() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for fence in [false, true] {
        let fx = plain();
        // Run 7 is large: several windows of 256 blocks.
        let big = big_run_bytes(run_ids()[0], 70_000);
        fx.w.put_object(&paths::index_run(run_ids()[0]), &big);
        let spy = Spy::new(fx.open_index());
        let blocked = Arc::new(AtomicBool::new(false));
        let go = Arc::new(AtomicBool::new(false));
        {
            // The hook holds the warmer in front of the second range until
            // the test has asked it to stop (bounded by iterations).
            let (blocked, go) = (blocked.clone(), go.clone());
            *spy.on_range.lock().expect("hook") = Some(Arc::new(move |n| {
                if n == 1 {
                    blocked.store(true, Ordering::SeqCst);
                    for _ in 0..200_000_000u64 {
                        if go.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::yield_now();
                    }
                }
            }));
        }
        let gc = |fx: &Fixture| fx.w.root.stats().requests(LaneKind::Gc, ReqKind::GetRange);
        let before = gc(&fx);
        let w = Warmer::start(fx.deps(spy.clone(), Arc::new(NoWarmPoints))).expect("start");
        for _ in 0..200_000_000u64 {
            if blocked.load(Ordering::SeqCst) {
                break;
            }
            std::thread::yield_now();
        }
        assert!(
            blocked.load(Ordering::SeqCst),
            "the fetch reached its second range"
        );
        if fence {
            fx.fence.set(FenceState::Fenced);
        } else {
            w.signal_stop();
        }
        go.store(true, Ordering::SeqCst);
        let s = settle(&w, ended);
        let want = if fence {
            WarmStop::Fenced
        } else {
            WarmStop::Closed
        };
        assert_eq!(s.phase, WarmPhase::Stopped(want), "fence={fence}: {s}");
        assert_eq!(
            gc(&fx) - before,
            2,
            "fence={fence}: the trailer and one range, no more"
        );
        assert_eq!(spy.staged_bytes().expect("staged"), 0, "fence={fence}");
        assert_eq!(
            fx.space.snapshot().by_kind[SpaceKind::Index.index()],
            0,
            "fence={fence}: the reservation went back"
        );
        assert_eq!(
            spy.pending_runs().expect("pending"),
            run_ids(),
            "fence={fence}"
        );
        assert_eq!(spy.mode(), IndexMode::Lazy);
    }
}

#[test]
fn warm_restart_after_window_slid_absorbs_import_window() {
    let fx = plain();
    // The window names nothing any more: the manifest's own list is what is
    // left of the import's segments.
    let ix = fx.open_index();
    let deps = fx.deps_over(ix.clone(), Arc::new(NoWarmPoints), Arc::new(NoCommits));
    let w = Warmer::start(deps).expect("start");
    let s = settle(&w, ended);
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert_eq!(entries(&*ix), sorted(expected_entries()));
    drop(w);

    // And the other way: a window segment the list does not hold is absorbed.
    let fx = plain();
    let ix = fx.open_index();
    ix.replace_pending(&[], &[]).expect("an empty lazy state");
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    let have = entries(&*ix);
    assert!(
        have.iter().any(|(c, _)| *c == cid(10)) && have.iter().any(|(c, _)| *c == cid(20)),
        "the window's segments were absorbed: {have:?}"
    );
    assert!(
        !have.iter().any(|(c, _)| *c == cid(1)),
        "no run was fetched"
    );
}

#[test]
fn lazy_restart_keeps_own_segments_indexed() {
    let fx = plain();
    let ix = fx.open_index();
    // A segment of this host's own tenure, indexed and persisted while lazy
    // (the catch-up of a lazy restart does exactly that).
    ix.insert(cid(50), hint(50, 0)).expect("insert");
    ix.persist(seg(50)).expect("persist");
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    let mut want = expected_entries();
    want.push((cid(50), hint(50, 0)));
    assert_eq!(entries(&*ix), sorted(want));
    drop(ix);
    let ix = fx.open_index();
    let hit = ix.get_for_dedup(&cid(50)).expect("dedup").expect("durable");
    assert_eq!(hit.hint, hint(50, 0));
}

// ---- hostile and missing runs

fn upload_run7(fx: &Fixture, bytes: &[u8]) {
    fx.w.put_object(&paths::index_run(run_ids()[0]), bytes);
}

fn good_run7() -> Vec<u8> {
    let (id, e, c) = runs_in_bucket().remove(0);
    run_bytes(id, &e, &c)
}

#[test]
fn warm_hostile_run_refused() {
    let good = good_run7();
    let n = good.len();
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    let mut flipped = good.clone();
    flipped[100] ^= 0x01;
    cases.push(("a flipped byte in a block (its CRC)", flipped));
    let mut hash = good.clone();
    hash[n - 64 + 30] ^= 0x01;
    cases.push(("a flipped byte of the run hash", hash));
    let (_, e, c) = runs_in_bucket().remove(0);
    cases.push(("another run's id", run_bytes(run(8), &e, &c)));
    let mut cut = good[..n / 2].to_vec();
    cut.extend_from_slice(&good[n / 2 + 100..]);
    cases.push(("a length the trailer does not state", cut));
    for (what, bytes) in cases {
        let fx = plain();
        upload_run7(&fx, &bytes);
        let ix = fx.open_index();
        let s = warm_to_the_end(&fx, ix.clone());
        assert_eq!(
            s.phase,
            WarmPhase::Stopped(WarmStop::RunCorrupt(run_ids()[0])),
            "{what}: {s}"
        );
        assert_eq!(ix.mode(), IndexMode::Lazy, "{what}: stays lazy");
        assert_eq!(ix.pending_runs().expect("pending"), run_ids(), "{what}");
        assert!(ix.runs().expect("runs").iter().all(|r| r.size_bytes == 0));
        let left: Vec<_> = std::fs::read_dir(fx.index_dir())
            .expect("index dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n != "manifest")
            .collect();
        assert!(
            left.is_empty(),
            "{what}: nothing staged or installed: {left:?}"
        );
        assert_eq!(
            fx.space.snapshot().by_kind[SpaceKind::Index.index()],
            0,
            "{what}: the reservation went back"
        );
    }
}

#[test]
fn warm_run_gone_from_the_bucket_stays_lazy() {
    let fx = plain();
    // The listed run is gone: a 404 of an object the verified chain names.
    let key = paths::index_run(run_ids()[0]);
    fx.w.handle
        .script(OpKind::Head, &key, Calls::Every, Fault::Status(404));
    let ix = fx.open_index();
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(
        s.phase,
        WarmPhase::Stopped(WarmStop::RunCorrupt(run_ids()[0])),
        "{s}"
    );
    assert_eq!(ix.mode(), IndexMode::Lazy);
}

// ---- the lease

#[test]
fn warm_stops_when_fenced() {
    let fx = plain();
    fx.fence.set(FenceState::Fenced);
    let ix = fx.open_index();
    let from = logged(&fx);
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(s.phase, WarmPhase::Stopped(WarmStop::Fenced), "{s}");
    assert_eq!(ix.mode(), IndexMode::Lazy);
    assert_eq!(logged(&fx), from, "a fenced owner sends nothing");
}

#[test]
fn warm_pauses_while_fencing_and_resumes() {
    for paused in [
        FenceState::Claiming,
        FenceState::Fencing {
            since: std::time::Duration::ZERO,
        },
    ] {
        let fx = plain();
        fx.fence.set(paused);
        let ix = fx.open_index();
        let from = logged(&fx);
        let w = Warmer::start(fx.deps(ix.clone(), Arc::new(NoWarmPoints))).expect("start");
        settle(&w, |s| s.phase == WarmPhase::Paused);
        let slept = fx.clock.sleeps();
        settle(&w, |_| fx.clock.sleeps() > slept + 3);
        assert_eq!(
            logged(&fx),
            from,
            "{paused:?}: nothing is sent while the lease is not live"
        );
        assert_eq!(ix.mode(), IndexMode::Lazy);
        fx.fence.set(FenceState::Live);
        let s = settle(&w, ended);
        assert_eq!(s.phase, WarmPhase::Done, "{paused:?}: {s}");
    }
}

// ---- transient failures never end the warm

#[test]
fn warm_retries_transient_footer_error() {
    let fx = plain();
    fx.footers.fail_first(seg_ids()[0], 3, io_error);
    fx.footers.fail_first(seg_ids()[1], 2, no_space);
    let ix = fx.open_index();
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert!(fx.clock.sleeps() >= 5, "it waited between tries");
    assert!(s.retrying.is_none());
    assert_eq!(entries(&*ix), sorted(expected_entries()));
}

#[test]
fn warm_gives_way_to_space_pressure_and_resumes() {
    let fx = plain();
    // The gate has no room for a run: the warmer waits, it does not stop.
    let limit = 1u64 << 30;
    fx.space.charge(SpaceKind::Cache, limit - 10).expect("fill");
    let ix = fx.open_index();
    let w = Warmer::start(fx.deps(ix.clone(), Arc::new(NoWarmPoints))).expect("start");
    settle(&w, |s| s.retrying == Some(Retry::Space));
    let slept = fx.clock.sleeps();
    settle(&w, |_| fx.clock.sleeps() > slept + 3);
    assert!(
        !ended(&w.status()),
        "NoSpace never ends the warmer: {}",
        w.status()
    );
    assert_eq!(ix.mode(), IndexMode::Lazy);
    fx.space.release(SpaceKind::Cache, limit - 10);
    let s = settle(&w, ended);
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
}

// ---- the reservation

/// The true-up arithmetic is done here, not by the engine: this test would
/// pass if `coord.rs` `true_up_index` lost its `staged_bytes` term. The engine
/// side is `true_up_counts_staged_run_bytes` (`lunix-engine`).
#[test]
fn warm_reservation_survives_true_up() {
    let fx = plain();
    let spy = Spy::new(fx.open_index());
    let len7 = good_run7().len() as u64;
    let seen: Arc<Mutex<Option<TrueUp>>> = Arc::new(Mutex::new(None));
    {
        let (space, spy2, seen) = (fx.space.clone(), spy.clone(), seen.clone());
        *spy.on_first_read.lock().expect("hook") = Some(Box::new(move || {
            let idx = SpaceKind::Index.index();
            let before = space.snapshot().by_kind[idx];
            // What the engine's `true_up_index` does at a cut in the middle of
            // the fetch: the charge becomes the listed runs plus the staged
            // bytes.
            let listed: u64 = spy2
                .all_runs()
                .expect("runs")
                .iter()
                .map(|r| r.size_bytes)
                .sum();
            let staged = spy2.staged_bytes().expect("staged");
            space
                .transfer(SpaceKind::Index, SpaceKind::Index, before, listed + staged)
                .expect("true-up");
            *seen.lock().expect("seen") = Some(TrueUp {
                before,
                staged,
                listed,
                after: space.snapshot().by_kind[idx],
            });
        }));
    }
    let s = warm_to_the_end(&fx, spy.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    let TrueUp {
        before,
        staged,
        listed,
        after,
    } = seen.lock().expect("seen").expect("the fetch started");
    assert_eq!(before, len7, "the run is reserved before its first window");
    assert_eq!(
        (staged, listed),
        (len7, 0),
        "the index counts the staged file"
    );
    assert_eq!(after, len7, "a true-up keeps the reservation");
    let len9 = {
        let (id, e, c) = runs_in_bucket().remove(1);
        run_bytes(id, &e, &c).len() as u64
    };
    assert_eq!(
        fx.space.snapshot().by_kind[SpaceKind::Index.index()],
        len7 + len9,
        "each charge became its run's own"
    );
}

// ---- footers

#[test]
fn warm_footer_404_stays_lazy_with_event() {
    let fx = plain();
    fx.footers.remove(seg_ids()[1]);
    let ix = fx.open_index();
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(
        s.phase,
        WarmPhase::Stopped(WarmStop::FooterCorrupt(seg_ids()[1])),
        "{s}"
    );
    assert!(
        s.to_string().contains("stopped"),
        "the status says why: {s}"
    );
    assert_eq!(ix.mode(), IndexMode::Lazy, "the volume stays lazy");
    assert_eq!(
        ix.absorb_todo(&[]).expect("todo"),
        [seg_ids()[1]],
        "the segment is still to absorb, not dropped"
    );
    assert!(ix.condemned().expect("condemned").is_empty());
    // Nothing of segment 4 left the index: run 9 names a chunk in it.
    let hit = ix.get(&cid(6)).expect("get").expect("not dropped");
    assert_eq!(hit.hint.seg, seg(4));
    // The segment before it was absorbed and stays.
    assert!(ix.get(&cid(10)).expect("get").is_some());
}

#[test]
fn warm_run_reads_use_the_gc_class() {
    let fx = plain();
    let ix = fx.open_index();
    let lanes = [LaneKind::Gc, LaneKind::Demand, LaneKind::Prefetch];
    let count = |lane| {
        let st = fx.w.root.stats();
        [ReqKind::Get, ReqKind::GetRange]
            .map(|kind| st.requests(lane, kind))
            .iter()
            .sum::<u64>()
    };
    let before = lanes.map(count);
    let s = warm_to_the_end(&fx, ix);
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    let after = lanes.map(count);
    assert!(
        after[0] > before[0],
        "the runs were read through the GC lane"
    );
    assert_eq!(
        after[1], before[1],
        "no GET of the warm went through the demand lane"
    );
    assert_eq!(after[2], before[2], "none through the prefetch lane");
}

#[test]
fn warm_batches_footers_into_few_runs() {
    let fx = plain();
    let ix = fx.open_index();
    // A hundred small segments, a single entry each, named by the list.
    let segs: Vec<SegId> = (100..200).map(seg).collect();
    for (n, s) in (100u64..).zip(&segs) {
        fx.footers.add(*s, &[(cid(1000 + n), hint(n, 0))]);
    }
    ix.replace_pending(&[], &segs).expect("lazy state");
    let spy = Spy::new(ix.clone());
    let w = Warmer::start(fx.deps_over(spy.clone(), Arc::new(NoWarmPoints), Arc::new(NoCommits)))
        .expect("start");
    let s = settle(&w, ended);
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    let calls = spy.absorbs.lock().expect("absorbs").clone();
    assert_eq!(
        calls.iter().map(|c| c.0).sum::<usize>(),
        100,
        "every footer once"
    );
    let (last, full) = calls.split_last().expect("calls");
    assert!(!full.is_empty(), "more than one batch");
    for (footers, entries) in full {
        assert!(
            *footers == ABSORB_MAX_FOOTERS || *entries >= ENTRIES_PER_BLOCK,
            "a batch is cut only at the footer cap or one run block: {footers} footers, {entries} entries"
        );
    }
    assert!(last.0 >= 1);
    assert!(
        calls.len() <= 100usize.div_ceil(ABSORB_MAX_FOOTERS),
        "{calls:?}"
    );
    let runs = ix.runs().expect("runs").len();
    assert!(runs <= 4, "{runs} runs for a hundred footers");
    assert_eq!(ix.mode(), IndexMode::Complete);
}

#[test]
fn warm_counts_what_it_did() {
    let fx = plain();
    let ix = fx.open_index();
    let before = fx.footers.calls();
    let s = warm_to_the_end(&fx, ix);
    assert_eq!(s.to_string(), "index: complete");
    assert_eq!(
        fx.footers.calls() - before,
        2,
        "one footer read per segment"
    );
}

/// A window segment whose entries a run already holds in the same or a newer
/// segment is absorbed without writing a run, so no run covers it and a new
/// warmer names it again: it reads that footer once more, no more, and ends
/// `Done` (the thread's `done` list ends the loop, and nothing is retried
/// without end).
#[test]
fn warm_restart_reads_superseded_footers_once() {
    let fx = plain();
    // Both footers hold only entries that run 9 already has at segment 4 or
    // newer: nothing is kept, so no run covers either segment.
    fx.footers.add(seg_ids()[0], &[(cid(6), hint(2, 0))]);
    fx.footers.add(seg_ids()[1], &[(cid(6), hint(4, 0))]);
    let ix = fx.open_index();
    let w = Warmer::start(fx.deps(ix.clone(), warm_crash_at("warm.after_absorb"))).expect("start");
    let s = settle(&w, ended);
    assert_eq!(
        s.phase,
        WarmPhase::Stopped(WarmStop::Point("warm.after_absorb")),
        "{s}"
    );
    drop(w);
    let first = fx.footers.calls();
    assert_eq!(first, 2, "each footer was read once by the first warmer");
    assert_eq!(
        ix.absorb_todo(&seg_ids()).expect("todo"),
        seg_ids(),
        "nothing covers the superseded segments: the window still names them"
    );
    let s = warm_to_the_end(&fx, ix.clone());
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert_eq!(ix.mode(), IndexMode::Complete);
    assert_eq!(
        fx.footers.calls() - first,
        2,
        "the second warmer read each footer exactly once"
    );
}
