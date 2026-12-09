//! The engine bench of the miss tests: the real engine over the testkit fakes
//! (the engine's own bench, `lunix-engine/tests/common`), with the miss tier
//! between the engine and its store.
//!
//! The engine writes segments and map packs to the store as always. A test
//! then *evicts* them: the container is sealed for the bucket (its footer
//! sealed by the volume's real `MetaCodec`), put in the fault bucket, the
//! segment is named in the tier's inventory and hidden from the tier's local
//! store, so every later read of it is a miss that goes to the bucket.
//!
//! A test file includes this with
//! `#[path = "miss_common/engine.rs"] mod bench;` next to `mod miss_common;`.
#![allow(dead_code, reason = "every test target uses a different part")]

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use lunix_cache::tier::footer::object_name;
use lunix_cache::tier::TieredSegments;
use lunix_engine::EngineConfig;
use lunix_format::envelope::EnvelopeBody;
use lunix_format::node::DataEntry;
use lunix_format::node::NodeLoc;
use lunix_format::segment::{
    assemble_container, decode_footer_envelope, split_container, ContainerKind, FooterBody,
};
use lunix_format::{Form, Hint, ObjId, ObjectKind};
use lunix_iface::store::{
    ExtentLocation, PackInfo, PackRead, SegmentInfo, SegmentStore, SegmentWriter,
};
use lunix_iface::{Error, Result};
use lunix_s3::{AsyncBackend, Lane};
use lunix_s3fault::{Bucket, FaultyStore, OpKind, OpRecord};
use lunix_testkit::authority::FakeAuthority;
use lunix_testkit::space::{MemSpace, MemSpaceConfig};
use lunix_testkit::{JournalMode, PlainCodec};
use tokio::runtime::Runtime;

use crate::miss_common::real::Fixture;
use crate::miss_common::tier::{backend_config, config_of, deps_of, volume, Local, Opts, PREFIX};
use crate::miss_common::MemDisk;

#[path = "../../../lunix-engine/tests/common/mod.rs"]
pub mod ecommon;

#[allow(unused_imports, reason = "each test target uses a part")]
pub use ecommon::{pattern, Running, Vol};

pub trait Both: SegmentStore + PackRead {}
impl<T: SegmentStore + PackRead> Both for T {}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The engine's store as the tier's local store, with some containers hidden:
/// they are in the bucket only. Bound to the store of each engine open.
pub struct HideLocal {
    inner: Mutex<Option<Arc<dyn Both>>>,
    segs: Mutex<HashSet<u64>>,
    packs: Mutex<HashSet<u64>>,
}

impl HideLocal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
            segs: Mutex::new(HashSet::new()),
            packs: Mutex::new(HashSet::new()),
        })
    }

    pub fn bind(&self, inner: Arc<dyn Both>) {
        *guard(&self.inner) = Some(inner);
    }

    pub fn hide_seg(&self, id: ObjId) {
        guard(&self.segs).insert(id.raw());
    }

    pub fn hide_pack(&self, id: ObjId) {
        guard(&self.packs).insert(id.raw());
    }

    pub fn unhide_all(&self) {
        guard(&self.segs).clear();
        guard(&self.packs).clear();
    }

    fn inner(&self) -> Result<Arc<dyn Both>> {
        guard(&self.inner).clone().ok_or(Error::Closed)
    }

    fn seg_hidden(&self, seg: ObjId) -> bool {
        guard(&self.segs).contains(&seg.raw())
    }

    fn pack_hidden(&self, pack: ObjId) -> bool {
        guard(&self.packs).contains(&pack.raw())
    }
}

impl SegmentStore for HideLocal {
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
        self.inner()?.open_segment()
    }

    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        ecommon::not_on_queue("the tier");
        if self.seg_hidden(hint.seg) {
            return Err(Error::NotFound { what: "segment" });
        }
        self.inner()?.read_extent(hint, out)
    }

    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
        ecommon::not_on_queue("the tier");
        if self.seg_hidden(hint.seg) {
            return Err(Error::NotFound { what: "segment" });
        }
        self.inner()?.read_extent_cached(hint, out)
    }

    fn reject_extent(&self, hint: &Hint) {
        if let Ok(i) = self.inner() {
            i.reject_extent(hint);
        }
    }

    fn locate(&self, hint: &Hint) -> Result<ExtentLocation> {
        if self.seg_hidden(hint.seg) {
            return Err(Error::NotFound { what: "segment" });
        }
        self.inner()?.locate(hint)
    }

    fn footer(&self, seg: ObjId) -> Result<FooterBody> {
        ecommon::not_on_queue("the tier");
        if self.seg_hidden(seg) {
            return Err(Error::NotFound { what: "segment" });
        }
        self.inner()?.footer(seg)
    }

    fn list(&self) -> Result<Vec<SegmentInfo>> {
        self.list_local()
    }

    fn list_local(&self) -> Result<Vec<SegmentInfo>> {
        let mut l = SegmentStore::list_local(&*self.inner()?)?;
        let hidden = guard(&self.segs);
        l.retain(|s| !hidden.contains(&s.seg.raw()));
        Ok(l)
    }

    fn size(&self, seg: ObjId) -> Result<Option<u64>> {
        if self.seg_hidden(seg) {
            return Ok(None);
        }
        SegmentStore::size(&*self.inner()?, seg)
    }

    fn delete(&self, seg: ObjId) -> Result<u64> {
        SegmentStore::delete(&*self.inner()?, seg)
    }
}

impl PackRead for HideLocal {
    fn read_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> Result<()> {
        ecommon::not_on_queue("the tier");
        if self.pack_hidden(loc.pack) {
            return Err(Error::NotFound { what: "map pack" });
        }
        self.inner()?.read_node(loc, out)
    }

    fn reject_node(&self, loc: NodeLoc) {
        if let Ok(i) = self.inner() {
            i.reject_node(loc);
        }
    }

    fn pack_footer(&self, pack: ObjId) -> Result<FooterBody> {
        if self.pack_hidden(pack) {
            return Err(Error::NotFound { what: "map pack" });
        }
        self.inner()?.pack_footer(pack)
    }

    fn list_packs(&self) -> Result<Vec<PackInfo>> {
        let mut l = self.inner()?.list_packs()?;
        let hidden = guard(&self.packs);
        l.retain(|p| !hidden.contains(&p.pack.raw()));
        Ok(l)
    }
}

/// A container file of the testkit store sealed for the bucket: the same
/// extents and footer body, the footer envelope sealed by the volume's own
/// `MetaCodec` under the object's name (the testkit's carries a zero MAC).
pub fn reseal(f: &Fixture, kind: ContainerKind, id: ObjId, file: &[u8]) -> Vec<u8> {
    let parts = split_container(file).expect("a testkit container splits");
    let env = decode_footer_envelope(parts.footer, Form::Mac).expect("a form 0 footer");
    let EnvelopeBody::Mac { body, .. } = env.body else {
        panic!("the testkit footer is a form 0 envelope");
    };
    let sealed = f
        .meta
        .seal(ObjectKind::Footer, &object_name(kind, id), body)
        .expect("seal the footer");
    assemble_container(parts.extents, &sealed, id, kind, parts.trailer.extent_count)
        .expect("assemble")
}

/// What the tier of the bench is made of; shared with the hook that builds the
/// tier at each engine open.
pub struct Parts {
    pub f: Fixture,
    pub opts: Opts,
    pub handle: tokio::runtime::Handle,
    pub bucket: Arc<Bucket>,
    pub fault: Arc<FaultyStore>,
    pub be: AsyncBackend,
    pub disk: MemDisk,
    pub auth: Arc<FakeAuthority>,
    pub clock: Arc<lunix_iface::clock::ManualClock>,
    pub hide: Arc<HideLocal>,
    tier: Mutex<Option<TieredSegments>>,
    space: Mutex<Option<Arc<MemSpace>>>,
}

impl Parts {
    /// The tier of the engine that is open now.
    pub fn tier(&self) -> TieredSegments {
        guard(&self.tier).clone().expect("an engine was opened")
    }

    /// The tier's space ledger.
    pub fn space(&self) -> Arc<MemSpace> {
        guard(&self.space).clone().expect("an engine was opened")
    }

    fn build_tier(&self) -> TieredSegments {
        let space = MemSpace::new(
            MemSpaceConfig::new(self.opts.space_capacity),
            self.clock.clone(),
        );
        let local: Local = (self.hide.clone(), self.hide.clone());
        let tier = TieredSegments::new(
            deps_of(
                &self.f,
                &self.opts,
                &local,
                &self.be,
                &space,
                self.auth.clone(),
                &self.clock,
                &self.disk,
                self.handle.clone(),
            ),
            config_of(&self.f, &self.opts),
        )
        .expect("build the tier");
        *guard(&self.tier) = Some(tier.clone());
        *guard(&self.space) = Some(space);
        tier
    }

    fn scoped(&self) -> AsyncBackend {
        self.be.for_volume(&volume())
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

    /// Every mutating request the bucket saw after the seeding (`since` is
    /// the number of mutations the seeding made).
    pub fn mutations(&self) -> Vec<OpRecord> {
        self.bucket
            .ops()
            .into_iter()
            .filter(|o| o.kind.is_mutation())
            .collect()
    }

    /// Waits until every flight is released (the slab inserts are done).
    pub fn settle(&self) {
        let t0 = std::time::Instant::now();
        let tier = self.tier();
        while tier.in_flight() > 0 {
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(60),
                "flights never finished"
            );
            std::thread::yield_now();
        }
    }
}

/// Which containers [`Bench::evict`] moves to the bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evict {
    Segments,
    Packs,
    All,
}

/// One volume of one cell: an engine volume with the tier behind its store.
pub struct Bench {
    pub parts: Arc<Parts>,
    pub vol: Vol,
    pub rt: Runtime,
    /// What was put in the bucket, by name: the base of a tamper.
    objects: Mutex<std::collections::BTreeMap<(u8, u64), Vec<u8>>>,
}

impl Bench {
    /// A volume of `chunks` chunks whose segments hold `per_segment` chunks.
    pub fn new(f: &Fixture, chunks: u64, per_segment: u64, opts: Opts) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .expect("runtime");
        let handle = rt.handle().clone();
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
        let parts = Arc::new(Parts {
            f: f.clone(),
            opts,
            handle,
            bucket,
            fault,
            be,
            disk: MemDisk::new(),
            auth: Arc::new(FakeAuthority::new(1)),
            clock: Arc::new(lunix_iface::clock::ManualClock::new(lunix_format::TimeMs(
                0,
            ))),
            hide: HideLocal::new(),
            tier: Mutex::new(None),
            space: Mutex::new(None),
        });
        let mut vol = Vol::create_with_ext(
            f.chunk_size,
            chunks,
            2,
            JournalMode::Mixed(3),
            PlainCodec::new(),
            Arc::clone(&f.extents),
            opts.id_len,
            per_segment * u64::from(f.chunk_size),
            Arc::new(PlainCodec::new()),
            lunix_testkit::MemStoreConfig::default().uuid,
        );
        let p = Arc::clone(&parts);
        vol.tier_hook = Some(Arc::new(move |g: &ecommon::GStore| {
            p.hide.bind(Arc::new(g.clone()));
            let tier = p.build_tier();
            (Arc::new(tier.clone()), Arc::new(tier.packs()))
        }));
        // The engine's own read cache would answer repeated reads before they
        // reach the tier.
        vol.tweak_more = Some(Arc::new(|c: &mut EngineConfig| c.read_cache_max = 0));
        Self {
            parts,
            vol,
            rt,
            objects: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// Opens the volume; the tier is built over the engine's store.
    pub fn open(&self) -> Running {
        self.vol.open().map_err(|e| e.0).expect("open the volume")
    }

    /// Stops the engine and keeps what it made durable; the tier is shut down
    /// (its slab checkpointed) first.
    pub fn stop(&mut self, r: Running, seed: u64) {
        self.parts.tier().shutdown().expect("shutdown the tier");
        let p = r.stop();
        self.vol.absorb(p, seed);
    }

    /// Puts an object in the bucket around the faults.
    pub fn put_object(&self, kind: ContainerKind, id: ObjId, bytes: Vec<u8>) {
        guard(&self.objects).insert((kind as u8, id.raw()), bytes.clone());
        let key = self
            .parts
            .scoped()
            .volume_key(&object_name(kind, id))
            .expect("key");
        self.rt
            .block_on(
                self.parts
                    .scoped()
                    .put_plain(&key, Bytes::from(bytes), Lane::Bulk),
            )
            .expect("seed the bucket");
    }

    /// The sealed bucket object of a container the store holds.
    pub fn bucket_object(&self, r: &Running, kind: ContainerKind, id: ObjId) -> Vec<u8> {
        let file = r
            .store
            .container_file(kind, id)
            .expect("the store holds the container");
        reseal(&self.parts.f, kind, id, &file)
    }

    /// Moves containers to the bucket: the bucket gets the sealed object, a
    /// segment is named in the inventory with its size, and the local store
    /// no longer shows it. Returns the ids moved.
    pub fn evict(&self, r: &Running, what: Evict) -> Vec<(ContainerKind, ObjId)> {
        let mut moved = Vec::new();
        if what != Evict::Packs {
            for s in SegmentStore::list(&r.store).expect("list segments") {
                let bytes = self.bucket_object(r, ContainerKind::Segment, s.seg);
                let size = u64::try_from(bytes.len()).expect("size");
                self.put_object(ContainerKind::Segment, s.seg, bytes);
                self.parts
                    .tier()
                    .inventory()
                    .expect("inventory")
                    .mark_evicted(s.seg, size)
                    .expect("name the segment");
                self.parts.hide.hide_seg(s.seg);
                moved.push((ContainerKind::Segment, s.seg));
            }
        }
        if what != Evict::Segments {
            for p in PackRead::list_packs(&r.store).expect("list packs") {
                let bytes = self.bucket_object(r, ContainerKind::MapPack, p.pack);
                self.put_object(ContainerKind::MapPack, p.pack, bytes);
                self.parts.hide.hide_pack(p.pack);
                moved.push((ContainerKind::MapPack, p.pack));
            }
        }
        moved
    }

    /// Replaces the bytes of the bucket's object at `at..at + with.len()`,
    /// footer and trailer as they were: the object an attacker or a faulty
    /// bucket would serve.
    pub fn tamper(&self, kind: ContainerKind, id: ObjId, at: usize, with: &[u8]) {
        let mut bytes = guard(&self.objects)
            .get(&(kind as u8, id.raw()))
            .cloned()
            .expect("the object was put by the bench");
        bytes
            .get_mut(at..at + with.len())
            .expect("the replacement is inside the object")
            .copy_from_slice(with);
        self.put_object(kind, id, bytes);
    }

    /// The bucket object as the bench put it.
    pub fn object(&self, kind: ContainerKind, id: ObjId) -> Vec<u8> {
        guard(&self.objects)
            .get(&(kind as u8, id.raw()))
            .cloned()
            .expect("the object was put by the bench")
    }
}

/// The map entry of chunk `ci` at the tip of the open volume.
pub fn entry_of_chunk(r: &Running, f: &Fixture, id_len: lunix_format::IdLen, ci: u64) -> DataEntry {
    use lunix_iface::map::{BlockMap, ChunkNo};
    let (root, size) = tip_root(r);
    let packs: Arc<dyn PackRead> = Arc::new(r.store.clone());
    let m = lunix_testkit::FlatMap::open(
        Arc::clone(&f.extents),
        packs,
        &root,
        size / u64::from(f.chunk_size),
        id_len,
    )
    .expect("open the map at the tip");
    m.get(ChunkNo(ci))
        .expect("map get")
        .expect("a stored chunk")
}

fn tip_root(r: &Running) -> (lunix_format::commit::MapRoot, u64) {
    use lunix_format::commit::Commit;
    use lunix_iface::crypto::CommitCodec;
    use lunix_iface::store::CommitStore;
    let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
    let bytes = CommitStore::get(&r.store, tip).expect("tip bytes");
    match PlainCodec::new().open_commit(tip, &bytes).expect("open") {
        Commit::Full(f) => (f.map_root, f.size),
        _ => panic!("the tip is not a FULL"),
    }
}
