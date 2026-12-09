//! A tier over a fault bucket: what the tier tests run against.
//!
//! The local store is a `MemStore` of the fixture's mode (empty unless a test
//! installs a container), the bucket is `lunix-s3fault` over `InMemory`
//! reached through the real S3 client of M3, the cache files live on a
//! `MemDisk`, and the space gate is `MemSpace`. A test either owns a
//! multi-thread runtime (`Bed::sync`: the trait methods are called from the
//! test's own threads, as the engine's helpers do) or runs on the runtime it
//! is already in (`Bed::here`: the `*_async` reads, paused time).
#![allow(dead_code, reason = "every test target uses a different part")]

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use lunix_cache::tier::footer::{object_name, open_whole};
use lunix_cache::tier::{TierConfig, TierDeps, TierError, TieredSegments};
use lunix_format::node::NodeLoc;
use lunix_format::segment::{ContainerKind, FooterBody};
use lunix_format::{CryptoMode, Hint, IdLen, ObjId, TimeMs, VolumeUuid};
use lunix_iface::clock::ManualClock;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::{
    ExtentLocation, PackInfo, PackRead, SegmentInfo, SegmentStore, SegmentWriter,
};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, Result};
use lunix_s3::{AsyncBackend, BackendConfig, Lane};
use lunix_s3fault::{Bucket, FaultyStore, OpKind, OpRecord};
use lunix_testkit::authority::FakeAuthority;
use lunix_testkit::space::{MemSpace, MemSpaceConfig};
use tokio::runtime::{Handle, Runtime};

use super::real::{Built, Fixture};
use super::MemDisk;

pub const VOL_DIR: &str = "vol";
pub const PREFIX: &str = "tier";

pub fn volume() -> VolumeUuid {
    VolumeUuid([9; 16])
}

/// What a bed is built with.
#[derive(Clone, Copy, Debug)]
pub struct Opts {
    pub backend: bool,
    pub read_timeout: Duration,
    pub pending_max: usize,
    pub hedge_budget: f64,
    pub call_cap: Duration,
    pub id_len: IdLen,
    pub grace: Duration,
    pub slab_file_len: u64,
    /// Bytes the space gate holds.
    pub space_capacity: u64,
    /// The lease is fenced before the tier is built.
    pub fenced: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            backend: true,
            read_timeout: Duration::from_secs(10),
            pending_max: 64,
            hedge_budget: 0.0,
            call_cap: Duration::from_secs(5),
            id_len: IdLen::ThirtyTwo,
            grace: Duration::from_secs(240),
            slab_file_len: 8 << 20,
            space_capacity: 1 << 40,
            fenced: false,
        }
    }
}

pub fn backend_config(hedge_budget: f64, call_cap: Duration) -> BackendConfig {
    BackendConfig {
        call_cap,
        backoff_base: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        request_timeout: call_cap / 2,
        hedge_budget,
        ..BackendConfig::default()
    }
}

/// What the tier reads before it goes to the bucket: its local segments and
/// packs.
pub type Local = (Arc<dyn SegmentStore>, Arc<dyn PackRead>);

pub struct Bed {
    pub rt: Option<Runtime>,
    pub mode: CryptoMode,
    /// The fake local store; unused by a bed made with `over`.
    pub store: Arc<LocalFake>,
    pub local: Local,
    pub bucket: Arc<Bucket>,
    pub fault: Arc<FaultyStore>,
    pub be: AsyncBackend,
    pub disk: MemDisk,
    pub space: Arc<MemSpace>,
    pub auth: Arc<FakeAuthority>,
    pub bomb: Arc<Bomb>,
    pub clock: Arc<ManualClock>,
    pub opts: Opts,
    pub tier: TieredSegments,
}

impl std::fmt::Debug for Bed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bed")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl Bed {
    /// A bed with its own multi-thread runtime; drive it from plain threads.
    pub fn sync(f: &Fixture, opts: Opts) -> Self {
        Self::try_sync(f, opts).expect("build the tier")
    }

    pub fn try_sync(f: &Fixture, opts: Opts) -> Result<Self, TierError> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .expect("runtime");
        let handle = rt.handle().clone();
        Self::build(f, opts, handle, Some(rt), None)
    }

    /// A bed on the runtime the caller is in.
    pub fn here(f: &Fixture, opts: Opts) -> Self {
        Self::build(f, opts, Handle::current(), None, None).expect("build the tier")
    }

    pub fn try_here(f: &Fixture, opts: Opts) -> Result<Self, TierError> {
        Self::build(f, opts, Handle::current(), None, None)
    }

    /// A bed with its own runtime over a local store of its own.
    pub fn sync_over(f: &Fixture, opts: Opts, local: Local) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .expect("runtime");
        let handle = rt.handle().clone();
        Self::build(f, opts, handle, Some(rt), Some(local)).expect("build the tier")
    }

    /// A bed on the runtime the caller is in, over a local store of its own.
    pub fn over(f: &Fixture, opts: Opts, local: Local) -> Result<Self, TierError> {
        Self::build(f, opts, Handle::current(), None, Some(local))
    }

    fn build(
        f: &Fixture,
        opts: Opts,
        handle: Handle,
        rt: Option<Runtime>,
        local: Option<Local>,
    ) -> Result<Self, TierError> {
        let store = Arc::new(LocalFake::new(f));
        let local: Local = local.unwrap_or_else(|| (store.clone(), store.clone()));
        let bucket = Bucket::new();
        let fault = bucket.handle("daemon");
        let be = AsyncBackend::from_store(
            "tier",
            PREFIX,
            fault.clone(),
            handle.clone(),
            backend_config(opts.hedge_budget, opts.call_cap),
        )
        .expect("backend");
        let clock = Arc::new(ManualClock::new(TimeMs(0)));
        let space = MemSpace::new(MemSpaceConfig::new(opts.space_capacity), clock.clone());
        let auth = Arc::new(FakeAuthority::new(1));
        if opts.fenced {
            auth.set_fence(FenceState::Fenced);
        }
        let bomb = Arc::new(Bomb {
            inner: auth.clone(),
            armed: AtomicBool::new(false),
        });
        let disk = MemDisk::new();
        let tier = TieredSegments::new(
            deps_of(
                f,
                &opts,
                &local,
                &be,
                &space,
                bomb.clone(),
                &clock,
                &disk,
                handle,
            ),
            config_of(f, &opts),
        )?;
        Ok(Self {
            rt,
            mode: f.mode,
            store,
            local,
            bucket,
            fault,
            be,
            disk,
            space,
            auth,
            bomb,
            clock,
            opts,
            tier,
        })
    }

    /// A new tier over the same local store, bucket and cache files (a
    /// restart). The old one is shut down first.
    pub fn restart(&mut self, f: &Fixture) {
        self.tier.shutdown().expect("shutdown");
        // A new process: a new ledger, which the tier charges what exists to.
        self.space = MemSpace::new(
            MemSpaceConfig::new(self.opts.space_capacity),
            self.clock.clone(),
        );
        self.tier = self.try_rebuild(f).expect("rebuild the tier");
    }

    /// Builds another tier over this bed's parts (no shutdown of the old).
    pub fn try_rebuild(&self, f: &Fixture) -> Result<TieredSegments, TierError> {
        TieredSegments::new(
            deps_of(
                f,
                &self.opts,
                &self.local,
                &self.be,
                &self.space,
                self.bomb.clone(),
                &self.clock,
                &self.disk,
                self.handle(),
            ),
            config_of(f, &self.opts),
        )
    }

    pub fn handle(&self) -> Handle {
        match &self.rt {
            Some(rt) => rt.handle().clone(),
            None => Handle::current(),
        }
    }

    /// The scoped client the tier reads through.
    pub fn scoped(&self) -> AsyncBackend {
        self.be.for_volume(&volume())
    }

    /// Puts a container in the bucket (around the faults).
    pub async fn put(&self, b: &Built) {
        let key = self
            .scoped()
            .volume_key(&object_name(b.kind, b.id))
            .expect("key");
        self.scoped()
            .put_plain(&key, Bytes::from(b.object.clone()), Lane::Bulk)
            .await
            .expect("seed the bucket");
    }

    /// [`put`](Self::put) from a plain thread.
    pub fn put_sync(&self, b: &Built) {
        let rt = self.rt.as_ref().expect("a bed with its own runtime");
        rt.block_on(self.put(b));
    }

    /// Installs a container as a local sealed file.
    pub fn install_local(&self, b: &Built) {
        self.store.install(b);
    }

    /// Names a segment in the inventory as evicted, with its object size.
    pub fn inventory_name(&self, seg: ObjId, size: u64) {
        self.tier
            .inventory()
            .expect("inventory")
            .mark_evicted(seg, size)
            .expect("name the segment");
    }

    /// Puts an object of `kind` in the bucket from a plain thread.
    pub fn put_raw(&self, kind: ContainerKind, id: ObjId, bytes: Vec<u8>) {
        let key = self
            .scoped()
            .volume_key(&object_name(kind, id))
            .expect("key");
        let rt = self.rt.as_ref().expect("a bed with its own runtime");
        rt.block_on(
            self.scoped()
                .put_plain(&key, Bytes::from(bytes), Lane::Bulk),
        )
        .expect("seed the bucket");
    }

    pub fn used_cache(&self) -> u64 {
        self.space.snapshot().by_kind[SpaceKind::Cache.index()]
    }

    /// Bucket requests of `kind` so far.
    pub fn count(&self, kind: OpKind) -> u64 {
        self.bucket.counters().count(kind)
    }

    /// The op log without the seeding PUTs.
    pub fn reads(&self) -> Vec<OpRecord> {
        self.bucket
            .ops()
            .into_iter()
            .filter(|o| !o.kind.is_mutation())
            .collect()
    }

    /// The ranges of the ranged GETs, in order.
    pub fn ranges(&self) -> Vec<Range<u64>> {
        self.reads()
            .iter()
            .filter(|o| o.kind == OpKind::GetRange)
            .filter_map(|o| parse_range(&format!("{:?}", o.range)))
            .collect()
    }

    /// Waits until every flight is released (the slab inserts are done).
    pub fn settle(&self) {
        let t0 = std::time::Instant::now();
        while self.tier.in_flight() > 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "flights never finished"
            );
            std::thread::yield_now();
        }
    }

    /// [`settle`](Self::settle) on a runtime, without blocking it.
    pub async fn settle_async(&self) {
        for _ in 0..10_000 {
            if self.tier.in_flight() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("flights never finished");
    }

    /// A MemSpace charged for what exists: nothing on a fresh bed.
    pub fn no_cache_dir(&self) -> bool {
        !self.disk.names().iter().any(|n| n.contains("cache"))
    }
}

#[allow(clippy::too_many_arguments, reason = "the parts of a bed, named")]
pub fn deps_of(
    f: &Fixture,
    opts: &Opts,
    local: &Local,
    be: &AsyncBackend,
    space: &Arc<MemSpace>,
    auth: Arc<dyn AuthorityState>,
    clock: &Arc<ManualClock>,
    disk: &MemDisk,
    handle: Handle,
) -> TierDeps {
    TierDeps {
        local: Arc::clone(&local.0),
        local_packs: Arc::clone(&local.1),
        backend: opts.backend.then(|| be.clone()),
        volume: volume(),
        runtime: handle,
        codec: Arc::clone(&f.extents),
        meta: Arc::clone(&f.meta),
        space: space.clone(),
        authority: auth,
        clock: clock.clone(),
        io: Arc::new(disk.clone()),
        dir: VOL_DIR.into(),
    }
}

pub fn config_of(f: &Fixture, opts: &Opts) -> TierConfig {
    TierConfig {
        chunk_size: f.chunk_size,
        id_len: opts.id_len,
        read_timeout: opts.read_timeout,
        remote_grace: opts.grace,
        pending_max: opts.pending_max,
        slab_file_len: opts.slab_file_len,
    }
}

/// `Some(Bounded(a..b))` as the debug text of the op log shows it.
fn parse_range(text: &str) -> Option<Range<u64>> {
    let inner = text.split('(').next_back()?.trim_end_matches(')');
    let inner = inner.trim_end_matches(')');
    let (a, b) = inner.split_once("..")?;
    Some(a.trim().parse().ok()?..b.trim().parse().ok()?)
}

/// Waits, yielding, until `cond` holds. The bound only turns a bug into a
/// failure; a passing run never depends on it.
pub fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let t0 = std::time::Instant::now();
    while !cond() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "never happened: {what}"
        );
        std::thread::yield_now();
    }
}

/// The hint of extent `i` of `b`.
pub fn hint(b: &Built, i: usize) -> Hint {
    let e = &b.extents[i];
    Hint {
        seg: b.id,
        off: e.off,
        clen: e.clen,
    }
}

/// The sealed bytes the bucket holds for extent `i`.
pub fn sealed(b: &Built, i: usize) -> Vec<u8> {
    b.extent_bytes(i).to_vec()
}

/// An authority that panics in `fence()` while armed: the one call the request
/// task makes that a test can reach.
pub struct Bomb {
    pub inner: Arc<FakeAuthority>,
    pub armed: AtomicBool,
}

impl AuthorityState for Bomb {
    fn epoch(&self) -> lunix_format::Epoch {
        self.inner.epoch()
    }

    fn fence(&self) -> FenceState {
        assert!(!self.armed.load(Ordering::SeqCst), "the authority blew up");
        self.inner.fence()
    }

    fn valid_until(&self) -> Option<Duration> {
        self.inner.valid_until()
    }

    fn authority_tip(&self) -> Option<lunix_format::CommitSeq> {
        self.inner.authority_tip()
    }

    fn published_cut_seq(&self) -> Option<lunix_format::WriteSeq> {
        self.inner.published_cut_seq()
    }
}

/// The volume's local sealed containers, from `Built`s: ids are the tests' own.
pub struct LocalFake {
    meta: Arc<dyn lunix_iface::crypto::MetaCodec>,
    ovh: u32,
    segs: Mutex<BTreeMap<u64, (Arc<Built>, FooterBody)>>,
    packs: Mutex<BTreeMap<u64, (Arc<Built>, FooterBody)>>,
}

fn guard<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl LocalFake {
    pub fn new(f: &Fixture) -> Self {
        Self {
            meta: Arc::clone(&f.meta),
            ovh: f.ovh,
            segs: Mutex::new(BTreeMap::new()),
            packs: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn install(&self, b: &Built) {
        let (footer, _) = open_whole(&*self.meta, self.ovh, b.kind, b.id, &b.object)
            .expect("a built container opens");
        let map = match b.kind {
            ContainerKind::Segment => &self.segs,
            ContainerKind::MapPack => &self.packs,
        };
        guard(map).insert(b.id.raw(), (Arc::new(b.clone()), footer.body));
    }

    fn slice(
        map: &Mutex<BTreeMap<u64, (Arc<Built>, FooterBody)>>,
        seg: ObjId,
        off: u32,
        len: u64,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let g = guard(map);
        let (b, _) = g
            .get(&seg.raw())
            .ok_or(Error::NotFound { what: "segment" })?;
        let start = usize::try_from(off).expect("off");
        let end = start + usize::try_from(len).expect("len");
        let bytes = b
            .object
            .get(start..end.min(b.region_len))
            .filter(|s| s.len() == end - start)
            .ok_or(Error::Corrupt {
                what: "extent",
                detail: "outside the file",
            })?;
        out.extend_from_slice(bytes);
        Ok(())
    }
}

impl SegmentStore for LocalFake {
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        Err(Error::Unsupported {
            what: "a writer in the fake",
        })
    }

    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        Self::slice(
            &self.segs,
            hint.seg,
            hint.off,
            u64::from(self.ovh) + u64::from(hint.clen),
            out,
        )
    }

    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        self.read_extent(hint, out)
    }

    fn reject_extent(&self, _hint: &Hint) {}

    fn locate(&self, _hint: &Hint) -> Result<ExtentLocation> {
        Err(Error::NotFound {
            what: "local segment",
        })
    }

    fn footer(&self, seg: ObjId) -> Result<FooterBody> {
        guard(&self.segs)
            .get(&seg.raw())
            .map(|(_, f)| f.clone())
            .ok_or(Error::NotFound { what: "segment" })
    }

    fn list(&self) -> Result<Vec<SegmentInfo>> {
        Ok(guard(&self.segs)
            .iter()
            .map(|(id, (b, _))| SegmentInfo {
                seg: ObjId::from_raw(*id).expect("id"),
                size_bytes: b.object.len() as u64,
            })
            .collect())
    }

    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        self.list()
    }

    fn size(&self, seg: ObjId) -> Result<Option<u64>> {
        Ok(guard(&self.segs)
            .get(&seg.raw())
            .map(|(b, _)| b.object.len() as u64))
    }

    fn delete(&self, seg: ObjId) -> Result<u64> {
        Ok(guard(&self.segs)
            .remove(&seg.raw())
            .map_or(0, |(b, _)| b.object.len() as u64))
    }
}

impl PackRead for LocalFake {
    fn read_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        Self::slice(&self.packs, loc.pack, loc.off, u64::from(loc.len), out).map_err(|e| match e {
            Error::NotFound { .. } => Error::NotFound { what: "map pack" },
            other => other,
        })
    }

    fn reject_node(&self, _loc: NodeLoc) {}

    fn pack_footer(&self, pack: ObjId) -> Result<FooterBody> {
        guard(&self.packs)
            .get(&pack.raw())
            .map(|(_, f)| f.clone())
            .ok_or(Error::NotFound { what: "map pack" })
    }

    fn list_packs(&self) -> Result<Vec<PackInfo>> {
        Ok(guard(&self.packs)
            .iter()
            .map(|(id, (b, _))| PackInfo {
                pack: ObjId::from_raw(*id).expect("id"),
                size_bytes: b.object.len() as u64,
            })
            .collect())
    }
}

impl Opts {
    /// A bucket whose calls outlast any wait of the tests: a parked request
    /// stays one attempt of one call.
    pub fn patient() -> Self {
        Self {
            call_cap: Duration::from_secs(120),
            ..Self::default()
        }
    }
}
