//! The whole stack with a cache smaller than the data (M12 run E1): the real
//! engine over the miss tier and the evictor, a 256 MiB volume and a 32 MiB
//! cache, through the fault store. Every read is compared with an oracle (the
//! bytes the test wrote), before, during and after the evictions, and the
//! evict invariant (design 5.4) is checked at the end.
//!
//! Three crypto modes at two chunk sizes: six cells.
//!
//! What is real: the engine (writes, cuts, destage, the cold read-modify-write
//! of a cut), the miss tier (flights, slab, sidecars, inventory), the real
//! codecs of the mode, the evictor (both passes, the evidence with its HEAD,
//! the door and its durable order), the fault store behind the real
//! `lunix_s3::AsyncBackend`.
//!
//! What approximates: the engine's segment store is the testkit store, not a
//! `LocalVolume` (the engine bench has no directory volume). `SealedLocal`
//! presents each segment as the object the bucket holds, so a local size is
//! the proven size and the door finds the raw trailer and envelope
//! (`segment_tail`). The ledger of the tier is its own `MemSpace` of 32 MiB:
//! the harness charges it the size of every sealed segment, as the engine
//! would charge a real gate (the engine here has a gate of its own). The
//! uploader and the publication are the harness: after each cut it puts the
//! sealed objects in the bucket and sets the authority tip (a fake
//! `AuthorityState`, design D16). The real publisher is a carry (C-S5).

#[path = "miss_common/engine.rs"]
mod bench;
mod evict_common;
mod miss_common;

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bench::*;
use evict_common::scratch;
use lunix_cache::evict::{
    CacheConfig, EvictConfig, EvictGuard, Evictor, Evidence, Role, SegmentConfig,
};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::TieredSegments;
use lunix_format::node::NodeLoc;
use lunix_format::segment::{split_container, ContainerKind, FooterBody, TRAILER_LEN};
use lunix_format::{Hint, ObjId, SegId};
use lunix_iface::space::{LadderStep, SpaceGate, SpaceKind};
use lunix_iface::store::{
    CommitStore, ExtentLocation, PackInfo, PackRead, SegmentInfo, SegmentStore, SegmentWriter,
};
use lunix_iface::{Error, Result};
use lunix_s3fault::OpKind;
use lunix_testkit::space::MemSpace;
use miss_common::real::{cells, noise, Fixture};
use miss_common::tier::{config_of, deps_of, Local, Opts};

const MIB: u64 = 1 << 20;
const VOLUME: u64 = 256 * MIB;
const CACHE: u64 = 32 * MIB;
const SEGMENT: u64 = 16 * MIB;
/// How long a test may take for one cell before it is a failure.
const CELL_LIMIT: Duration = Duration::from_secs(900);

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One segment as the bucket holds it: its size and the raw tail.
#[derive(Clone)]
struct Sealed {
    size: u64,
    tail: [u8; TRAILER_LEN],
    envelope: Vec<u8>,
}

/// The engine's store, with every segment presented as the sealed object the
/// bucket gets (see the header): its size, its footer tail.
struct SealedLocal {
    g: ecommon::GStore,
    f: Fixture,
    sealed: Mutex<HashMap<u64, Sealed>>,
}

impl SealedLocal {
    fn new(g: ecommon::GStore, f: Fixture) -> Arc<Self> {
        Arc::new(Self {
            g,
            f,
            sealed: Mutex::new(HashMap::new()),
        })
    }

    /// The sealed form of `seg`, made once; `None` when the store has no such
    /// segment.
    fn sealed(&self, seg: SegId) -> Option<Sealed> {
        if let Some(s) = guard(&self.sealed).get(&seg.raw()) {
            return Some(s.clone());
        }
        let file = self.g.inner.container_file(ContainerKind::Segment, seg)?;
        let bytes = reseal(&self.f, ContainerKind::Segment, seg, &file);
        let parts = split_container(&bytes).expect("a sealed container splits");
        let at = bytes.len().checked_sub(TRAILER_LEN).expect("a trailer");
        let mut tail = [0u8; TRAILER_LEN];
        tail.copy_from_slice(&bytes[at..]);
        let s = Sealed {
            size: u64::try_from(bytes.len()).expect("size"),
            tail,
            envelope: parts.footer.to_vec(),
        };
        guard(&self.sealed).insert(seg.raw(), s.clone());
        Some(s)
    }

    fn infos(&self, mut l: Vec<SegmentInfo>) -> Vec<SegmentInfo> {
        for i in &mut l {
            if let Some(s) = self.sealed(i.seg) {
                i.size_bytes = s.size;
            }
        }
        l
    }
}

impl SegmentStore for SealedLocal {
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        self.g.open_segment()
    }
    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.g.read_extent(hint, out)
    }
    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.g.read_extent_cached(hint, out)
    }
    fn reject_extent(&self, hint: &Hint) {
        self.g.reject_extent(hint);
    }
    fn locate(&self, hint: &Hint) -> Result<ExtentLocation> {
        self.g.locate(hint)
    }
    fn footer(&self, seg: SegId) -> Result<FooterBody> {
        self.g.footer(seg)
    }
    fn list(&self) -> Result<Vec<SegmentInfo>> {
        Ok(self.infos(SegmentStore::list(&self.g)?))
    }
    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        Ok(self.infos(self.g.list_local()?))
    }
    fn size(&self, seg: SegId) -> Result<Option<u64>> {
        Ok(SegmentStore::size(&self.g, seg)?.and_then(|_| self.sealed(seg).map(|s| s.size)))
    }
    fn delete(&self, seg: SegId) -> Result<u64> {
        let size = self.sealed(seg).map_or(0, |s| s.size);
        let freed = SegmentStore::delete(&self.g, seg)?;
        // The unlink frees the whole sealed file.
        Ok(if freed > 0 { size } else { 0 })
    }
    fn segment_tail(&self, seg: SegId) -> Result<([u8; TRAILER_LEN], Vec<u8>)> {
        let s = self
            .sealed(seg)
            .ok_or(Error::NotFound { what: "segment" })?;
        Ok((s.tail, s.envelope))
    }
}

impl PackRead for SealedLocal {
    fn read_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        self.g.read_node(loc, out)
    }
    fn reject_node(&self, loc: NodeLoc) {
        self.g.reject_node(loc);
    }
    fn pack_footer(&self, pack: ObjId) -> Result<FooterBody> {
        self.g.pack_footer(pack)
    }
    fn list_packs(&self) -> Result<Vec<PackInfo>> {
        self.g.list_packs()
    }
}

/// What the hook of the engine open leaves behind.
#[derive(Default)]
struct Slot {
    tier: Mutex<Option<TieredSegments>>,
    space: Mutex<Option<Arc<MemSpace>>>,
    local: Mutex<Option<Arc<SealedLocal>>>,
}

struct Allow;

impl EvictGuard for Allow {
    fn check(&self) -> Result<()> {
        Ok(())
    }
}

/// The stack of one cell.
struct Stack {
    b: Bench,
    r: Option<Running>,
    slot: Arc<Slot>,
    ev: Arc<Evictor>,
    cs: usize,
    /// Every segment the harness uploaded, in order.
    created: Vec<SegId>,
    /// The bytes the guest must read.
    oracle: Vec<u8>,
}

fn opts() -> Opts {
    Opts {
        // Small files, so the cache budget is spread over many of them and
        // the slab can give files back.
        slab_file_len: MIB,
        space_capacity: CACHE,
        ..Opts::default()
    }
}

impl Stack {
    fn new(f: &Fixture, scratch: &tempfile::TempDir) -> Self {
        let cs = usize::try_from(f.chunk_size).expect("chunk size");
        let chunks = VOLUME / u64::from(f.chunk_size);
        let per_segment = SEGMENT / u64::from(f.chunk_size);
        let mut b = Bench::new(f, chunks, per_segment, opts());
        let slot = Arc::new(Slot::default());
        // The tier over the sealed view of the engine's store, in place of
        // the bench's own (which hides segments instead of deleting them).
        let parts = Arc::clone(&b.parts);
        let dir = scratch.path().join("vol");
        std::fs::create_dir_all(&dir).expect("the cache directory");
        let s = Arc::clone(&slot);
        let fx = f.clone();
        b.vol.tier_hook = Some(Arc::new(move |g: &ecommon::GStore| {
            let local = SealedLocal::new(g.clone(), fx.clone());
            let pair: Local = (local.clone(), local.clone());
            let space = MemSpace::new(
                lunix_testkit::space::MemSpaceConfig::new(parts.opts.space_capacity),
                parts.clock.clone(),
            );
            // The cache files are on a real disk: the in-memory disk of the
            // other tests keeps every file it ever made.
            let mut deps = deps_of(
                &fx,
                &parts.opts,
                &pair,
                &parts.be,
                &space,
                parts.auth.clone(),
                &parts.clock,
                &parts.disk,
                parts.handle.clone(),
            );
            deps.io = Arc::new(OsIo);
            deps.dir = dir.clone();
            let tier =
                TieredSegments::new(deps, config_of(&fx, &parts.opts)).expect("build the tier");
            *guard(&s.tier) = Some(tier.clone());
            *guard(&s.space) = Some(space);
            *guard(&s.local) = Some(local);
            (Arc::new(tier.clone()), Arc::new(tier.packs()))
        }));
        b.parts
            .auth
            .set_valid_until(Some(Duration::from_secs(1_000_000)));
        let r = b.open();
        let tier = Arc::new(guard(&slot.tier).clone().expect("the tier"));
        let space: Arc<dyn SpaceGate> = guard(&slot.space).clone().expect("the space");
        let evidence = Evidence::new(
            Arc::clone(&tier),
            b.parts.auth.clone(),
            Arc::new(r.store.clone()),
            Arc::new(r.store.clone()),
            Arc::clone(&r.commit_codec),
        );
        let ev = Evictor::open(
            tier,
            space,
            Arc::new(Allow),
            evidence,
            b.parts.auth.clone(),
            b.parts.clock.clone(),
            EvictConfig {
                role: Role::Cache,
                // Ticks are driven by the test.
                trickle_interval: Duration::from_secs(3600),
                cache: CacheConfig { batch_bytes: MIB },
                segments: SegmentConfig {
                    batch: 3,
                    head_cap: 100_000,
                    pin_cap: 100_000,
                    unproven_for: Duration::from_secs(10),
                },
            },
        )
        .expect("open the evictor");
        Self {
            b,
            r: Some(r),
            slot,
            ev,
            cs,
            created: Vec::new(),
            oracle: vec![0u8; usize::try_from(VOLUME).expect("volume")],
        }
    }

    fn r(&mut self) -> &mut Running {
        self.r.as_mut().expect("the engine is open")
    }

    fn tier(&self) -> TieredSegments {
        guard(&self.slot.tier).clone().expect("the tier")
    }

    fn space(&self) -> Arc<MemSpace> {
        guard(&self.slot.space).clone().expect("the space")
    }

    fn local(&self) -> Arc<SealedLocal> {
        guard(&self.slot.local).clone().expect("the local view")
    }

    /// The oracle bytes of chunk `c` at generation `gen`.
    fn chunk(&self, c: u64, gen: u64) -> Vec<u8> {
        noise(gen * 10_000_000 + c + 1, self.cs)
    }

    fn put_chunk(&mut self, c: u64, data: &[u8]) {
        let cs = self.cs;
        let at = usize::try_from(c).expect("chunk") * cs;
        self.oracle[at..at + cs].copy_from_slice(data);
        let off = c * u64::try_from(cs).expect("cs");
        assert!(
            self.r().write(0, off, data, false).is_ok(),
            "write chunk {c}"
        );
    }

    /// Cuts, uploads every new segment (the sealed object, around the faults)
    /// and publishes: the tip becomes the new commit. Returns the new ones.
    fn cut_and_publish(&mut self, publish: bool) -> Vec<SegId> {
        self.r().engine.commit_now(false).expect("cut");
        let mut fresh = Vec::new();
        let listed = SegmentStore::list(&self.r().store).expect("list");
        for s in listed {
            if self.created.contains(&s.seg) {
                continue;
            }
            let bytes = self.b.bucket_object(
                self.r.as_ref().expect("open"),
                ContainerKind::Segment,
                s.seg,
            );
            let size = u64::try_from(bytes.len()).expect("size");
            self.b.put_object(ContainerKind::Segment, s.seg, bytes);
            self.space()
                .charge(SpaceKind::Segments, size)
                .expect("charge the segment");
            self.created.push(s.seg);
            fresh.push(s.seg);
        }
        if publish {
            self.publish();
        }
        fresh
    }

    /// The authority tip becomes the newest local commit.
    fn publish(&mut self) {
        let tip = CommitStore::tip(&self.r().store)
            .expect("tip")
            .expect("a commit");
        self.b.parts.auth.set_published(Some(tip), None);
    }

    fn tick(&self) {
        self.ev.trickle_tick().expect("a trickle tick");
    }

    fn read(&mut self, c: u64, n: u64) {
        let cs = self.cs;
        let off = c * u64::try_from(cs).expect("cs");
        let len = u32::try_from(n * u64::try_from(cs).expect("cs")).expect("len");
        let (st, data) = self.r().read(0, off, len);
        assert!(st.is_ok(), "read chunks {c}+{n}: {st:?}");
        let at = usize::try_from(c).expect("c") * cs;
        assert!(
            data == self.oracle[at..at + data.len()],
            "chunks {c}+{n} differ from the oracle"
        );
        assert_eq!(data.len(), usize::try_from(n).expect("n") * cs);
    }

    fn settle(&self) {
        let t0 = std::time::Instant::now();
        let tier = self.tier();
        while tier.in_flight() > 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "flights never ended"
            );
            std::thread::yield_now();
        }
    }

    fn local_segments(&self) -> BTreeSet<SegId> {
        self.created
            .iter()
            .copied()
            .filter(|s| {
                SegmentStore::size(&*self.local(), *s)
                    .expect("size")
                    .is_some()
            })
            .collect()
    }

    /// The invariant of design 5.4 over every segment the harness created:
    /// one that is not local has a record, and the bucket holds it at the
    /// recorded size. Returns how many were not local.
    fn invariant(&self) -> usize {
        let tier = self.tier();
        let inv = tier.inventory().expect("inventory");
        let mut absent = 0;
        let local = self.local_segments();
        for s in &self.created {
            if local.contains(s) {
                continue;
            }
            absent += 1;
            let rec = inv
                .get(*s)
                .unwrap_or_else(|| panic!("{s}: not local, no record"));
            assert!(
                tier.remote_has(*s, rec.size).expect("HEAD"),
                "{s}: the bucket does not hold {} bytes",
                rec.size
            );
        }
        absent
    }
}

/// A deterministic walk over `n` values below `m`: 80 % of them in the first
/// fifth (a hot set), the rest anywhere.
fn skewed(seed: u64, n: usize, m: u64) -> Vec<u64> {
    let mut x = seed | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    (0..n)
        .map(|_| {
            let hot = next() % 10 < 8;
            let span = if hot { m / 5 } else { m };
            next() % span.max(1)
        })
        .collect()
}

fn cell(f: &Fixture) {
    let t0 = std::time::Instant::now();
    let dir = scratch();
    let mut s = Stack::new(f, &dir);
    let chunks = VOLUME / u64::from(f.chunk_size);
    let per_cut = SEGMENT / u64::from(f.chunk_size);
    let step = 16u64.min(per_cut); // chunks per guest read of the scans

    // (1) Write the whole volume, a segment's worth per cut. Each cut is
    // published at once, so the oldest segments are evictable while the next
    // ones are still being written: the cache never holds the volume.
    for c in 0..chunks {
        let d = s.chunk(c, 0);
        s.put_chunk(c, &d);
        if (c + 1) % per_cut == 0 {
            s.cut_and_publish(true);
            s.tick();
        }
    }
    assert!(
        s.created.len() >= 16,
        "at least 16 segments: {}",
        s.created.len()
    );
    let after_writes = s.ev.stats();
    assert!(
        after_writes.segments.evicted > 0,
        "{f:?}: whole segments were evicted during the writes: {after_writes:?}"
    );
    let limit = s.space().snapshot().limit;
    assert_eq!(limit, CACHE);
    assert!(
        s.space().snapshot().used() <= CACHE,
        "{f:?}: the ledger is within the cache"
    );
    let local = s.local_segments();
    assert!(
        u64::try_from(local.len()).expect("n") * SEGMENT < CACHE + SEGMENT,
        "{f:?}: {} local segments are more than the cache holds",
        local.len()
    );
    assert!(
        s.invariant() >= s.created.len() - 2,
        "{f:?}: most segments are away"
    );

    // (2) A scan of the whole volume: nearly all of it is a miss that goes to
    // the bucket. Ticks run as the slab fills the cache.
    let gets0 = s.b.parts.count(OpKind::GetRange) + s.b.parts.count(OpKind::Get);
    let mut c = 0;
    while c < chunks {
        s.read(c, step);
        if (c / step) % 8 == 7 {
            s.settle();
            s.tick();
        }
        c += step;
    }
    s.settle();
    let gets1 = s.b.parts.count(OpKind::GetRange) + s.b.parts.count(OpKind::Get);
    assert!(
        gets1 - gets0 >= chunks / 2,
        "{f:?}: the scan read from the bucket ({} GETs)",
        gets1 - gets0
    );

    // (3) A skewed mix: a hot fifth takes most of the reads, so its entries
    // are hit, promoted and kept, while the cold tail churns the cache.
    for (i, c) in skewed(7, 6000, chunks).into_iter().enumerate() {
        s.read(c, 1);
        if i % 64 == 63 {
            s.settle();
            s.tick();
        }
    }
    s.settle();

    // (4) Partial overwrites of data that is in the bucket only: the cut reads
    // its base from there. The new segment is not published, so it is
    // pinned: no tick may evict it.
    let marks: Vec<u64> = (0..24).map(|i| (i * 977 + 13) % chunks).collect();
    let mut seen = BTreeSet::new();
    for &c in &marks {
        if !seen.insert(c) {
            continue;
        }
        let mut d = s.oracle[usize::try_from(c).expect("c") * s.cs..][..s.cs].to_vec();
        d[4096..8192].copy_from_slice(&noise(c + 77, 4096));
        s.put_chunk(c, &d);
    }
    let fresh = s.cut_and_publish(false);
    assert!(!fresh.is_empty(), "{f:?}: the overwrites made a segment");
    // A pass that asks for everything it can get: it reaches the new segment
    // as a victim and must be refused by the pin.
    lunix_cache::evict::EvictSyncedStep::new(&s.ev)
        .run(u64::MAX, lunix_iface::space::Urgency::Urgent)
        .expect("a pass over every victim");
    for seg in &fresh {
        assert!(
            SegmentStore::size(&*s.local(), *seg)
                .expect("size")
                .is_some(),
            "{f:?}: an unpublished segment was evicted"
        );
    }
    assert!(
        s.ev.evidence_stats().pinned_above_tip > 0,
        "{f:?}: the pin was what kept it"
    );
    for &c in &seen {
        s.read(c, 1);
    }
    s.publish();
    for _ in 0..3 {
        s.tick();
    }

    // (5) A last full scan against the oracle, ticks as before.
    let mut c = 0;
    while c < chunks {
        s.read(c, step);
        if (c / step) % 8 == 7 {
            s.settle();
            s.tick();
        }
        c += step;
    }
    s.settle();

    // The counters say that both kinds of eviction happened.
    let st = s.ev.stats();
    assert!(
        st.cache.evicted > 0,
        "{f:?}: slab entries were evicted: {st:?}"
    );
    assert!(
        st.segments.evicted >= 14,
        "{f:?}: segments were evicted: {st:?}"
    );
    assert_eq!(st.segments.failed_passes, 0, "{f:?}: {st:?}");
    assert!(
        s.space().snapshot().used() <= CACHE,
        "{f:?}: within the cache at the end"
    );
    let absent = s.invariant();
    assert_eq!(
        u64::try_from(absent).expect("n"),
        st.segments.evicted,
        "{f:?}: every segment that is away was evicted by the pass"
    );
    let miss = s.tier().stats();
    assert!(miss.slab_hits > 0, "{f:?}: the slab served hits");
    assert_eq!(
        miss.prefetch_issued, 0,
        "{f:?}: no read ahead in this stack"
    );
    assert!(
        t0.elapsed() < CELL_LIMIT,
        "{f:?}: a cell took {:?}",
        t0.elapsed()
    );
    eprintln!(
        "{f:?}: {} segments, evicted {} segments and {} slab entries, {} slab hits, {} GETs, {:?}",
        s.created.len(),
        st.segments.evicted,
        st.cache.evicted,
        miss.slab_hits,
        s.b.parts.count(OpKind::GetRange) + s.b.parts.count(OpKind::Get),
        t0.elapsed()
    );
    s.ev.shutdown();
}

/// The test runs in a child process with one malloc arena and a fixed mmap
/// threshold of 256 KiB. With glibc's defaults the 16 MiB containers that the
/// engine, the tier and the harness allocate and free on different threads
/// stay in the arenas, and the process grew to 30 GiB for a 256 MiB volume.
/// Measured on the first cell (Plain, 16 KiB), peak RSS: 7.2 GiB with the
/// defaults, 2.3 GiB with one arena, 1.5 GiB with the fixed threshold (the
/// live set of the harness itself is about 1 GiB: the oracle, the engine's
/// store and the bucket each hold the volume). So the growth is the
/// allocator's retention of large buffers, not the evictor's own allocations,
/// which are small; whether the daemon has the same pattern is a carry for
/// M16 (see the report). The same binary is run again for the one test, and
/// its status is the test's.
const CHILD: &str = "LUNIX_EVICT_STACK_CHILD";

#[test]
fn stack_cache_smaller_than_data() {
    if std::env::var_os(CHILD).is_none() {
        let exe = std::env::current_exe().expect("the test binary");
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["stack_cache_smaller_than_data", "--exact", "--nocapture"])
            .env(CHILD, "1");
        // One arena and a fixed threshold, unless the probe asks for the
        // allocator's own choice.
        if std::env::var_os("LUNIX_EVICT_STACK_DEFAULT_ARENAS").is_none() {
            cmd.env("MALLOC_ARENA_MAX", "1")
                .env("MALLOC_MMAP_THRESHOLD_", "262144");
        }
        let st = cmd
            .status()
            .expect("run the test in a child process");
        assert!(st.success(), "the stack test failed in its child: {st:?}");
        return;
    }
    // Memory probe (Opus S6): `LUNIX_EVICT_STACK_CELLS=n` runs the first n
    // cells, `LUNIX_EVICT_STACK_RSS=1` prints the process's peak after each.
    let only = std::env::var("LUNIX_EVICT_STACK_CELLS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(usize::MAX);
    for f in cells().into_iter().take(only) {
        cell(&f);
        if std::env::var_os("LUNIX_EVICT_STACK_RSS").is_some() {
            let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let peak = status
                .lines()
                .find(|l| l.starts_with("VmHWM"))
                .unwrap_or("VmHWM: ?");
            eprintln!("rss-probe {f:?}: {peak}");
        }
    }
}
