//! Fixtures of the warm tests (M13, run F): an imported lazy volume whose
//! bucket holds two real index runs, footers served from memory with scripted
//! failures, a lease and a clock the test drives, and a real `LsmIndex`.
//! Included by path after `build` and `policy`.
#![allow(dead_code)] // each test binary uses a part of the fixtures

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_format::index_run::{IndexEntry, IndexRun};
use lunix_format::segment::{ContainerKind, FooterBody, FooterEntry};
use lunix_format::{paths, ChunkId, Codec, Hint, ObjId, RunId, SegId, WriteSeq};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::store::{CommitInfo, CommitStore, IdAllocator, SegmentFooters};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, Result};
use lunix_index::LsmIndex;
use lunix_store::RealFs;
use lunix_sync::import::{WarmDeps, WarmPoints, WarmStatus, Warmer};
use lunix_testkit::{MemSpace, MemSpaceConfig};

use crate::build::{
    obj, open_volume, run_ids, run_import, seed_indexed, seg_ids, MemRegistry, Quiet,
};
use crate::policy::World;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn seg(n: u64) -> SegId {
    obj(0, n)
}

pub fn run(n: u64) -> RunId {
    obj(0, n)
}

/// A well-spread chunk id from a number.
pub fn cid(n: u64) -> ChunkId {
    ChunkId(*blake3::hash(&n.to_le_bytes()).as_bytes())
}

pub fn hint(s: u64, off: u32) -> Hint {
    Hint {
        seg: seg(s),
        off,
        clen: 500,
    }
}

/// Run ids start well above the segment and run ids the fixtures use.
#[derive(Debug)]
pub struct Ids(AtomicU64);

impl Ids {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(1_000_000)))
    }
}

impl IdAllocator for Ids {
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

/// Makes the error a scripted footer read fails with.
pub type Failure = fn() -> Error;

/// Footers by segment, with failures a test scripts per segment.
#[derive(Default)]
pub struct Footers {
    map: Mutex<HashMap<SegId, FooterBody>>,
    script: Mutex<HashMap<SegId, VecDeque<Failure>>>,
    calls: AtomicUsize,
}

impl Footers {
    pub fn add(&self, seg: SegId, entries: &[(ChunkId, Hint)]) {
        let entries = entries
            .iter()
            .map(|(id, h)| FooterEntry {
                chunk_id: *id,
                off: h.off,
                clen: h.clen,
                ulen: 16384,
                codec: Codec::Raw,
            })
            .collect();
        let body = FooterBody {
            container_kind: ContainerKind::Segment,
            object_id: seg,
            extents_len: 0,
            write_seq_lo: WriteSeq(0),
            write_seq_hi: WriteSeq(0),
            seg_hash: [0; 32],
            entries,
            dict_ids: Vec::new(),
        };
        lock(&self.map).insert(seg, body);
    }

    pub fn remove(&self, seg: SegId) {
        lock(&self.map).remove(&seg);
    }

    /// The next `n` reads of `seg`'s footer fail with `make()`.
    pub fn fail_first(&self, seg: SegId, n: usize, make: Failure) {
        lock(&self.script)
            .entry(seg)
            .or_default()
            .extend(std::iter::repeat_n(make, n));
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl SegmentFooters for Footers {
    fn segment_footer(&self, seg: SegId) -> Result<FooterBody> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let scripted = lock(&self.script)
            .get_mut(&seg)
            .and_then(VecDeque::pop_front);
        if let Some(make) = scripted {
            return Err(make());
        }
        lock(&self.map)
            .get(&seg)
            .cloned()
            .ok_or(Error::not_found("segment"))
    }
}

/// A lease the test moves between its states.
pub struct Fence(AtomicU8);

impl Fence {
    pub fn new(state: FenceState) -> Arc<Self> {
        let f = Arc::new(Self(AtomicU8::new(0)));
        f.set(state);
        f
    }

    pub fn set(&self, state: FenceState) {
        let v = match state {
            FenceState::Claiming => 0,
            FenceState::Live => 1,
            FenceState::Fencing { .. } => 2,
            FenceState::Fenced => 3,
        };
        self.0.store(v, Ordering::SeqCst);
    }
}

impl AuthorityState for Fence {
    fn epoch(&self) -> lunix_format::Epoch {
        lunix_format::Epoch(1)
    }
    fn fence(&self) -> FenceState {
        match self.0.load(Ordering::SeqCst) {
            0 => FenceState::Claiming,
            1 => FenceState::Live,
            2 => FenceState::Fencing {
                since: Duration::ZERO,
            },
            _ => FenceState::Fenced,
        }
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<lunix_format::CommitSeq> {
        None
    }
    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}

/// A clock whose sleep only yields: the warmer's pacing takes no wall time,
/// and counts how often it waited.
#[derive(Default)]
pub struct SpinClock {
    sleeps: AtomicU64,
}

impl SpinClock {
    pub fn sleeps(&self) -> u64 {
        self.sleeps.load(Ordering::SeqCst)
    }
}

impl Clock for SpinClock {
    fn now(&self) -> lunix_format::TimeMs {
        SystemClock.now()
    }
    fn monotonic(&self) -> Duration {
        Duration::from_millis(self.sleeps.load(Ordering::SeqCst))
    }
    fn sleep(&self, _d: Duration) {
        self.sleeps.fetch_add(1, Ordering::SeqCst);
        std::thread::yield_now();
    }
}

/// A window that names nothing: the warm works from the manifest's list only
/// (the import window has slid away).
pub struct NoCommits;

impl CommitStore for NoCommits {
    fn put(&self, _: lunix_format::CommitSeq, _: &[u8]) -> Result<()> {
        Err(Error::Unsupported { what: "test store" })
    }
    fn get(&self, _: lunix_format::CommitSeq) -> Result<Vec<u8>> {
        Err(Error::not_found("commit"))
    }
    fn list(&self) -> Result<Vec<CommitInfo>> {
        Ok(Vec::new())
    }
    fn tip(&self) -> Result<Option<lunix_format::CommitSeq>> {
        Ok(None)
    }
    fn delete(&self, _: lunix_format::CommitSeq, _: lunix_format::CommitSeq) -> Result<u64> {
        Ok(0)
    }
    fn set_aside(&self, _: lunix_format::CommitSeq) -> Result<()> {
        Ok(())
    }
}

/// A warm hook that runs `f` at every point; its `Err` is the process death.
pub struct WarmHook<F>(pub F);

impl<F: Fn(&'static str) -> Result<()> + Send + Sync> WarmPoints for WarmHook<F> {
    fn hit(&self, name: &'static str) -> Result<()> {
        (self.0)(name)
    }
}

/// Dies at the first hit of `point`.
pub fn warm_crash_at(point: &'static str) -> Arc<dyn WarmPoints> {
    Arc::new(WarmHook(move |name| {
        if name == point {
            Err(crate::build::died())
        } else {
            Ok(())
        }
    }))
}

/// Bytes of a run holding `entries` and covering `covered`.
pub fn run_bytes(id: RunId, entries: &[(ChunkId, Hint)], covered: &[SegId]) -> Vec<u8> {
    let mut es: Vec<IndexEntry> = entries
        .iter()
        .map(|(c, h)| IndexEntry {
            chunk_id: *c,
            seg: h.seg,
            off: h.off,
            clen: h.clen,
        })
        .collect();
    es.sort_by_key(|e| e.chunk_id);
    let run = IndexRun::seal(id, es, covered.to_vec(), |b| *blake3::hash(b).as_bytes())
        .expect("seal a run");
    let mut out = Vec::new();
    run.encode(&mut out).expect("encode a run");
    out
}

/// A run of the bucket: its id, its entries and the segments it covers.
pub type BucketRun = (RunId, Vec<(ChunkId, Hint)>, Vec<SegId>);

/// What the two runs of the bucket hold: run 7 covers segment 1, run 9
/// covers segment 3 and names a chunk of segment 4 (so that dropping segment 4
/// would be seen).
pub fn runs_in_bucket() -> Vec<BucketRun> {
    vec![
        (
            run_ids()[0],
            vec![
                (cid(1), hint(1, 0)),
                (cid(2), hint(1, 600)),
                (cid(3), hint(1, 1200)),
            ],
            vec![seg(1)],
        ),
        (
            run_ids()[1],
            vec![
                (cid(4), hint(3, 0)),
                (cid(5), hint(3, 600)),
                (cid(6), hint(4, 0)),
            ],
            vec![seg(3)],
        ),
    ]
}

/// The footers of the two segments the import window names (2 and 4).
pub fn add_window_footers(f: &Footers) {
    f.add(
        seg_ids()[0],
        &[(cid(10), hint(2, 0)), (cid(11), hint(2, 600))],
    );
    f.add(seg_ids()[1], &[(cid(20), hint(4, 0)), (cid(6), hint(4, 0))]);
}

/// Every entry a complete warm leaves visible, by chunk id.
pub fn expected_entries() -> Vec<(ChunkId, Hint)> {
    vec![
        (cid(1), hint(1, 0)),
        (cid(2), hint(1, 600)),
        (cid(3), hint(1, 1200)),
        (cid(4), hint(3, 0)),
        (cid(5), hint(3, 600)),
        (cid(6), hint(4, 0)),
        (cid(10), hint(2, 0)),
        (cid(11), hint(2, 600)),
        (cid(20), hint(4, 0)),
    ]
}

/// A bucket with an indexed volume, imported into a directory: the index is
/// lazy and the runs are in the bucket.
pub struct Fixture {
    pub w: World,
    pub dir: PathBuf,
    pub footers: Arc<Footers>,
    pub space: Arc<MemSpace>,
    pub fence: Arc<Fence>,
    pub clock: Arc<SpinClock>,
    pub ids: Arc<Ids>,
    /// What the import returned; `None` for a fixture over a directory some
    /// other process imported.
    pub imported: Option<lunix_sync::import::Imported>,
}

impl Fixture {
    /// The bucket of an indexed volume, with its two runs.
    fn bucket(mode: lunix_format::CryptoMode, chunk: u32, seed: fn(&World)) -> World {
        let w = World::new(mode, chunk);
        seed(&w);
        for (id, entries, covered) in runs_in_bucket() {
            w.put_object(&paths::index_run(id), &run_bytes(id, &entries, &covered));
        }
        w
    }

    fn around(w: World, dir: PathBuf, imported: Option<lunix_sync::import::Imported>) -> Self {
        let footers = Arc::new(Footers::default());
        add_window_footers(&footers);
        Self {
            dir,
            w,
            footers,
            space: MemSpace::new(MemSpaceConfig::new(1 << 30), Arc::new(SystemClock)),
            fence: Fence::new(FenceState::Live),
            clock: Arc::new(SpinClock::default()),
            ids: Ids::new(),
            imported,
        }
    }

    /// The bucket, imported into the world's own directory.
    pub fn new(mode: lunix_format::CryptoMode, chunk: u32) -> Self {
        Self::seeded(mode, chunk, |w| {
            seed_indexed(w);
        })
    }

    /// As [`new`](Self::new) over a chain `seed` builds.
    pub fn seeded(mode: lunix_format::CryptoMode, chunk: u32, seed: fn(&World)) -> Self {
        let w = Self::bucket(mode, chunk, seed);
        let reg = MemRegistry::new();
        let imported =
            run_import(&w, &Quiet, Arc::new(RealFs), &reg).expect("import the indexed volume");
        Self::around(w, imported.dir.clone(), Some(imported))
    }

    /// The same bucket (a pure function of the mode in plain volumes) over the
    /// volume directory `dir`, which an import of it made.
    pub fn at(mode: lunix_format::CryptoMode, chunk: u32, dir: &Path) -> Self {
        Self::around(
            Self::bucket(mode, chunk, |w| {
                seed_indexed(w);
            }),
            dir.to_path_buf(),
            None,
        )
    }

    pub fn index_dir(&self) -> PathBuf {
        self.dir.join("index")
    }

    /// Opens the volume's index as a restart would.
    pub fn open_index(&self) -> Arc<LsmIndex> {
        Arc::new(
            LsmIndex::open(&self.dir, self.ids.clone(), self.w.desc.id_len)
                .expect("open the lazy index"),
        )
    }

    /// The deps of a warm of `index`, over the volume's own commits.
    pub fn deps(
        &self,
        index: Arc<dyn lunix_iface::index::ChunkIndex>,
        points: Arc<dyn WarmPoints>,
    ) -> WarmDeps {
        self.deps_over(index, points, Arc::new(open_volume(&self.w, &self.dir)))
    }

    pub fn deps_over(
        &self,
        index: Arc<dyn lunix_iface::index::ChunkIndex>,
        points: Arc<dyn WarmPoints>,
        commits: Arc<dyn CommitStore>,
    ) -> WarmDeps {
        WarmDeps {
            index,
            backend: self.w.root.clone(),
            volume: self.w.uuid(),
            footers: self.footers.clone(),
            space: self.space.clone(),
            authority: self.fence.clone(),
            commits,
            codec: self.w.crypto.meta().clone(),
            clock: self.clock.clone(),
            points,
        }
    }
}

/// Waits (bounded by iterations, never by wall time) until `done` holds.
pub fn settle(warmer: &Warmer, done: impl Fn(&WarmStatus) -> bool) -> WarmStatus {
    for _ in 0..200_000_000u64 {
        let s = warmer.status();
        if done(&s) {
            return s;
        }
        std::thread::yield_now();
    }
    panic!(
        "the warmer did not reach the state in time: {:?}",
        warmer.status()
    );
}

pub fn ended(s: &WarmStatus) -> bool {
    matches!(
        s.phase,
        lunix_sync::import::WarmPhase::Done | lunix_sync::import::WarmPhase::Stopped(_)
    )
}

/// Every entry of `index`, by chunk id, with its hint.
pub fn entries(index: &dyn lunix_iface::index::ChunkIndex) -> Vec<(ChunkId, Hint)> {
    let mut out = Vec::new();
    index
        .iter_entries(&mut |e| out.push((e.id, e.hint)))
        .expect("iterate");
    out.sort_by_key(|(c, _)| *c);
    out
}

pub fn sorted(mut v: Vec<(ChunkId, Hint)>) -> Vec<(ChunkId, Hint)> {
    v.sort_by_key(|(c, _)| *c);
    v
}

/// Copies the directory tree `from` into the new directory `to`.
pub fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create dir");
    for e in std::fs::read_dir(from).expect("read dir") {
        let e = e.expect("entry");
        let dest = to.join(e.file_name());
        if e.file_type().expect("type").is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).expect("copy");
        }
    }
}

/// A chain whose newest FULL (commit 4, `chain_floor` 4) names the import's
/// segments, and whose older FULL (commit 3) names segment 9, which no footer
/// serves any more.
pub fn seed_with_old_full(w: &World) {
    let mut b = w.builder();
    b.epoch(1);
    crate::policy::config(&mut b, 1, false, Some(&w.url));
    crate::build::full_naming(&mut b, 1, 0, &[seg(9)], &[]);
    crate::build::full_naming(&mut b, 1, 4, &seg_ids(), &run_ids());
    w.put_commits(&b, 0..=4);
}

/// A run of `n` entries of segment 1 (several windows of 256 blocks when `n`
/// is large).
pub fn big_run_bytes(id: RunId, n: u64) -> Vec<u8> {
    let entries: Vec<(ChunkId, Hint)> = (0..n).map(|i| (cid(100_000 + i), hint(1, 0))).collect();
    run_bytes(id, &entries, &[seg(1)])
}
