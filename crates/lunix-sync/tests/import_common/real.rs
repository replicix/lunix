//! The real stack of run G: an origin host that writes with the real engine
//! (the engine bench, real codecs of the mode, the real `LsmIndex`) and
//! publishes its chain and objects to the fault bucket, and a second host that
//! imports the bucket, attaches through the real driver and opens the real
//! engine over the tier (`TieredSegments`) and the imported lazy `LsmIndex`.
//!
//! What is real: the engine, the codecs, the index, the tier, the import, the
//! driver, the lease, the publisher, the warmer, the fault store.
//! What approximates: the engine's local store is the testkit `MemStore`
//! (the engine bench has no directory volume); the second host copies the
//! imported directory's commits into it at the open. The origin's publication
//! is the harness (sealed objects and commits put after each step), not the
//! publisher. The journal is the testkit's.
//!
//! Included by path after `build`, `fx`, `host`, `policy`, `chain_common`,
//! `lease_common`, `publish_common` and the engine bench as `common`.
#![allow(dead_code, reason = "each test binary uses a part of the fixtures")]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::footer::object_name;
use lunix_cache::tier::{TierConfig, TierDeps, TieredSegments};
use lunix_format::commit::{
    Backend as ConfigBackend, BackendRole, BackendState, Commit, CommitKind, CommonHeader,
    ConfigCommit, Full,
};
use lunix_format::envelope::EnvelopeBody;
use lunix_format::segment::{
    assemble_container, decode_footer_envelope, split_container, ContainerKind,
};
use lunix_format::{paths, CommitSeq, CryptoMode, Form, ObjId, ObjectKind, TimeMs};
use lunix_iface::block::IoOp;
use lunix_iface::clock::SystemClock;
use lunix_iface::crypto::{CommitCodec, ExtentCodec, MetaCodec};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{CommitStore, IdAllocator, PackRead, SegmentStore, VolumeDir};
use lunix_iface::sync::{ControlCommits, ControlHold, ControlKind, SealedControl};
use lunix_iface::{Error, Result};
use lunix_index::LsmIndex;
use lunix_store::{LocalVolume, RealFs};
use lunix_sync::chain::NoPoints as NoClaimPoints;
use lunix_sync::import::{NoWarmPoints, WarmDeps, WarmStatus, Warmer};
use lunix_sync::lease::{Authority, Waker};
use lunix_sync::publish::{MemSyncHint, NoPoints, PublishConfig, PublishDeps, Publisher};
use lunix_sync::reconcile::{
    attach, AttachDeps, AttachHost, Attached, Opened, ReconcileEngine, ReconcileError,
    ReconcilePoints,
};
use lunix_testkit::authority::FakeAuthority;
use lunix_testkit::{JournalMode, MemSpace, MemSpaceConfig, MemStore, MemStoreConfig, PlainCodec};

use crate::build;
use crate::chain_common::shared_rt;
use crate::common::{pattern, Running, Vol};
use crate::fx::{vol_hash, Bucket};
use crate::host::{DiskHost, NoObjects};
use crate::policy::{CHUNKS, MODES};
use crate::publish_common::Admitted;

const SEGMENT: u64 = 256 << 10;

fn held_tweak_cfg(c: &mut lunix_engine::EngineConfig) {
    c.start_held = true;
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The six cells: three modes at two chunk sizes.
pub fn cells() -> Vec<(CryptoMode, u32)> {
    CHUNKS
        .iter()
        .flat_map(|&c| MODES.iter().map(move |&m| (m, c)))
        .collect()
}

/// A small deterministic generator.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// The footer of a testkit container sealed by the volume's own codec, under
/// the object's name.
pub fn reseal(meta: &dyn MetaCodec, kind: ContainerKind, id: ObjId, file: &[u8]) -> Vec<u8> {
    let parts = split_container(file).expect("a testkit container splits");
    let env = decode_footer_envelope(parts.footer, Form::Mac).expect("a form 0 footer");
    let EnvelopeBody::Mac { body, .. } = env.body else {
        panic!("the testkit footer is a form 0 envelope");
    };
    let sealed = meta
        .seal(ObjectKind::Footer, &object_name(kind, id), body)
        .expect("seal the footer");
    assemble_container(parts.extents, &sealed, id, kind, parts.trailer.extent_count)
        .expect("assemble")
}

/// A CONFIG naming `url` as the one authority, on top of the stopped volume.
pub fn install_config(vol: &mut Vol, url: &str) -> CommitSeq {
    let store = MemStore::from_image(&vol.store);
    let tip = CommitStore::tip(&store).expect("tip").expect("a commit");
    let bytes = CommitStore::get(&store, tip).expect("tip bytes");
    let parent = vol.commit_codec.open_commit(tip, &bytes).expect("open tip");
    let seq = tip.next().expect("next seq");
    let common = CommonHeader {
        kind: CommitKind::Config,
        commit_seq: seq,
        epoch: parent.common().epoch,
        parent_hash: vol.commit_codec.object_hash(&bytes),
        created_at: TimeMs(
            lunix_iface::clock::Clock::now(&*vol.clock)
                .0
                .max(parent.common().created_at.0),
        ),
    };
    let commit = Commit::Config(ConfigCommit {
        common,
        config_version: 1,
        detached: false,
        authority: "b1".into(),
        policy_ver: 0,
        backends: vec![ConfigBackend {
            id: "b1".into(),
            url: url.to_owned(),
            role: BackendRole::Authority,
            state: BackendState::InSync,
            since_seq: seq,
        }],
        policy: Vec::new(),
    });
    let sealed = vol.commit_codec.seal_commit(&commit).expect("seal CONFIG");
    CommitStore::put(&store, seq, &sealed.bytes).expect("put CONFIG");
    vol.store = store.close();
    seq
}

/// The volume's engine bench over the world's real codecs.
pub fn engine_vol(w: &Bucket, chunks: u64) -> Vol {
    let ext: Arc<dyn ExtentCodec> = w.crypto.extents().clone();
    let codec: Arc<dyn CommitCodec> = w.crypto.meta().clone();
    let mut v = Vol::create_with_ext(
        w.chunk,
        chunks,
        2,
        JournalMode::Immediate,
        PlainCodec::new(),
        ext.clone(),
        w.desc.id_len,
        SEGMENT,
        codec.clone(),
        w.uuid(),
    );
    // The descriptor is the world's: the store is rebuilt with its bytes and a
    // genesis that names them.
    let old = MemStore::from_image(&v.store);
    let g0 = CommitStore::get(&old, CommitSeq(0)).expect("genesis");
    let Commit::Full(g) = codec.open_commit(CommitSeq(0), &g0).expect("opens") else {
        panic!("genesis is a FULL");
    };
    let store = MemStore::with_config(MemStoreConfig {
        mode: ext.mode(),
        segment_target: SEGMENT,
        uuid: w.uuid(),
        volume_bytes: w.volume_bytes.clone(),
        ..MemStoreConfig::default()
    });
    let genesis = Full::genesis(
        codec.object_hash(&w.volume_bytes),
        g.size,
        g.map_root.hash,
        g.common.created_at,
    );
    let sealed = codec.seal_commit(&Commit::Full(genesis)).expect("seal");
    CommitStore::put(&store, CommitSeq(0), &sealed.bytes).expect("genesis");
    v.store = store.close();
    v
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Session {
    Mixed,
    All,
    Control,
}

/// The host that wrote the volume.
pub struct Origin {
    pub w: Bucket,
    pub vol: Vol,
    pub chunks: u64,
    /// The device as the guest wrote it.
    pub oracle: Vec<u8>,
    /// The lease epoch of the last session.
    epoch: u64,
    idx: tempfile::TempDir,
    put: HashSet<String>,
    /// The highest object id the bucket holds (segments, packs, runs).
    high: u64,
}

impl Origin {
    /// A volume of `chunks` chunks with its EPOCH and a CONFIG naming the
    /// bucket, published.
    pub fn new(mode: CryptoMode, chunk: u32, chunks: u64) -> Self {
        Self::on(Bucket::new(mode, chunk), chunks)
    }

    /// As `new`, on a world made elsewhere (a real bucket). A device of more
    /// than 1 GiB has no whole-device oracle (`oracle` is empty): its sessions
    /// are `write_session`s.
    pub fn on(w: Bucket, chunks: u64) -> Self {
        let chunk = w.chunk;
        let mut vol = engine_vol(&w, chunks);
        vol.authority = Arc::new(FakeAuthority::new(1));
        let idx = tempfile::tempdir().expect("index dir");
        let (dir, id_len) = (idx.path().to_path_buf(), w.desc.id_len);
        vol.index_override = Some(Arc::new(move |s: &MemStore| {
            Arc::new(LsmIndex::open(&dir, s.mem_ids(), id_len).expect("open the origin index"))
                as Arc<dyn ChunkIndex>
        }));
        let size = chunks * u64::from(chunk);
        let oracle = if size < 1 << 30 {
            vec![0u8; usize::try_from(size).expect("size")]
        } else {
            Vec::new()
        };
        let mut o = Self {
            w,
            vol,
            chunks,
            oracle,
            epoch: 1,
            idx,
            put: HashSet::new(),
            high: 0,
        };
        // The first open installs the lease's EPOCH.
        let r = o.vol.open().map_err(|e| e.0).expect("first open");
        let p = r.stop();
        o.vol.absorb(p, 1);
        let url = o.w.url.clone();
        install_config(&mut o.vol, &url);
        o.publish();
        o
    }

    /// One session of the guest: some writes (new data, copies of old data,
    /// zeros, a part of a chunk), cut into one or two FULLs, then published.
    pub fn step(&mut self, seed: u64) {
        self.session(seed, Session::Mixed);
    }

    /// A session of the caller's own: `f` writes through the engine, which is
    /// then cut, stopped and published.
    pub fn write_session(&mut self, seed: u64, f: impl FnOnce(&mut Running)) {
        self.epoch += 1;
        self.vol.authority = Arc::new(FakeAuthority::new(self.epoch));
        let mut r = self.vol.open().map_err(|e| e.0).expect("open the origin");
        f(&mut r);
        r.engine.commit_now(false).expect("the last cut");
        let p = r.stop();
        self.vol.absorb(p, seed);
        self.publish();
    }

    /// A session that rewrites every chunk, so that the map of the older
    /// FULLs is out of use.
    pub fn rewrite_all(&mut self, seed: u64) {
        self.session(seed, Session::All);
    }

    /// A session that writes nothing: a new tenure whose only commit is its
    /// EPOCH.
    pub fn tenure(&mut self, seed: u64) {
        self.session(seed, Session::Control);
    }

    fn session(&mut self, seed: u64, kind: Session) {
        let cs = u64::from(self.w.chunk);
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        // Every session is a new tenure: its lease epoch is above the chain's.
        self.epoch += 1;
        self.vol.authority = Arc::new(FakeAuthority::new(self.epoch));
        let mut r = self.vol.open().map_err(|e| e.0).expect("open the origin");
        let n = match kind {
            Session::Mixed => 3 + rng.below(6),
            Session::All => self.chunks,
            Session::Control => 0,
        };
        for i in 0..n {
            let c = if kind == Session::All {
                i
            } else {
                rng.below(self.chunks)
            };
            let off = c * cs;
            let data = match if kind == Session::All {
                0
            } else {
                rng.below(4)
            } {
                0 | 1 => pattern(seed * 1000 + i, usize::try_from(cs).expect("cs")),
                2 => {
                    let from = rng.below(self.chunks) * cs;
                    let a = usize::try_from(from).expect("off");
                    self.oracle[a..a + usize::try_from(cs).expect("cs")].to_vec()
                }
                _ => vec![0u8; usize::try_from(cs).expect("cs")],
            };
            let q = usize::try_from(i % 2).expect("queue");
            assert!(r.write(q, off, &data, false).is_ok(), "write {i}");
            let a = usize::try_from(off).expect("off");
            self.oracle[a..a + data.len()].copy_from_slice(&data);
            if rng.below(5) == 0 {
                // A part of a chunk: a read-modify-write of the cut.
                let part = pattern(seed * 7 + i, 4096);
                let at = off + 4096 * rng.below(cs / 4096);
                assert!(r.write(q, at, &part, false).is_ok(), "part {i}");
                let a = usize::try_from(at).expect("off");
                self.oracle[a..a + 4096].copy_from_slice(&part);
            }
            if i == n / 2 && rng.below(2) == 0 {
                r.engine.commit_now(false).expect("a cut");
            }
        }
        if kind == Session::Mixed {
            let z = rng.below(self.chunks) * cs;
            assert!(r
                .hole(0, IoOp::Discard, z, u32::try_from(cs).expect("cs"))
                .is_ok());
            let a = usize::try_from(z).expect("off");
            self.oracle[a..a + usize::try_from(cs).expect("cs")].fill(0);
        }
        if kind != Session::Control {
            r.engine.commit_now(false).expect("the last cut");
        }
        let p = r.stop();
        self.vol.absorb(p, seed);
        self.publish();
    }

    /// Bucket keys this origin put under `prefix`.
    pub fn keys(&self, prefix: &str) -> Vec<String> {
        let mut k: Vec<String> = self
            .put
            .iter()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        k.sort();
        k
    }

    /// Removes an object behind every host's back (another tenure's GC).
    pub fn delete_object(&self, rel: &str) {
        let key = self.w.vol.volume_key(rel).expect("key");
        let fence = lunix_iface::gc::DeleteFence {
            epoch: lunix_format::Epoch(0),
            valid_until: Duration::from_secs(1 << 40),
        };
        self.w.vol.delete(&key, &fence).expect("delete");
    }

    fn upload(&mut self, key: String, bytes: &[u8]) {
        if !self.put.insert(key.clone()) {
            return;
        }
        let len = u64::try_from(bytes.len()).expect("fits");
        if len <= lunix_s3::MAX_PUT_BYTES {
            self.w.put_object(&key, bytes);
        } else {
            // As the publisher sends a large run or pack (M17 c19).
            let k = self.w.vol.volume_key(&key).expect("key");
            let body = lunix_s3::LargeBody::Bytes(bytes::Bytes::copy_from_slice(bytes));
            self.w
                .vol
                .put_large(&k, body, len, lunix_s3::UploadBound::Multipart, &|| false)
                .expect("put large");
        }
    }

    /// The root of the origin's index (runs are under `index/`).
    pub fn index_root(&self) -> &std::path::Path {
        self.idx.path()
    }

    /// Puts what the stopped volume made and the bucket lacks: commits,
    /// sealed segments and packs, index runs.
    pub fn publish(&mut self) {
        let store = MemStore::from_image(&self.vol.store);
        let runs = self.idx.path().join("index");
        self.publish_from(&store, &runs);
    }

    /// The highest object id in the bucket: a host that writes next must
    /// allocate above it (the real allocator reads it from the directory).
    pub fn id_high(&self) -> u64 {
        self.high
    }

    /// As `publish`, for the commits, sealed segments and packs of `store`
    /// and the run files of `runs_dir`: what a host that attached the volume
    /// made. This is the harness's publication, not the publisher's.
    pub fn publish_from(&mut self, store: &MemStore, runs_dir: &std::path::Path) {
        let meta = self.w.crypto.meta().clone();
        for info in CommitStore::list(store).expect("list commits") {
            let bytes = CommitStore::get(store, info.seq).expect("a commit");
            self.upload(paths::commit(info.seq), &bytes);
        }
        for s in SegmentStore::list(store).expect("list segments") {
            self.high = self.high.max(s.seg.raw());
            let file = store
                .container_file(ContainerKind::Segment, s.seg)
                .expect("the segment file");
            let bytes = reseal(meta.as_ref(), ContainerKind::Segment, s.seg, &file);
            self.upload(object_name(ContainerKind::Segment, s.seg), &bytes);
        }
        for p in PackRead::list_packs(store).expect("list packs") {
            self.high = self.high.max(p.pack.raw());
            let file = store
                .container_file(ContainerKind::MapPack, p.pack)
                .expect("the pack file");
            let bytes = reseal(meta.as_ref(), ContainerKind::MapPack, p.pack, &file);
            self.upload(object_name(ContainerKind::MapPack, p.pack), &bytes);
        }
        if let Ok(rd) = std::fs::read_dir(runs_dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(raw) = (name.len() == 16)
                    .then(|| u64::from_str_radix(&name, 16).ok())
                    .flatten()
                else {
                    continue;
                };
                let id = ObjId::from_raw(raw).expect("a run id");
                self.high = self.high.max(raw);
                let bytes = std::fs::read(e.path()).expect("a run file");
                self.upload(paths::index_run(id), &bytes);
            }
        }
    }

    /// Imports the bucket into the world's data directory; returns the
    /// volume directory.
    pub fn import(&self) -> PathBuf {
        build::run_import(
            &self.w,
            &build::Quiet,
            Arc::new(RealFs),
            &build::MemRegistry::default(),
        )
        .expect("import");
        build::final_dir(&self.w)
    }
}

/// The engine as the attach driver holds it: a second handle to the running
/// bench engine (the queues stay with the host).
pub struct RealEng {
    pub engine: Arc<lunix_engine::Engine>,
}

impl ControlCommits for RealEng {
    fn hold(&self) -> Result<ControlHold> {
        self.engine.hold()
    }
    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> Result<SealedControl> {
        self.engine.seal(hold, kind)
    }
    fn install(&self, hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq> {
        self.engine.install(hold, sealed)
    }
    fn adopt(&self, hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        self.engine.adopt(hold, seq, bytes)
    }
}

impl ReconcileEngine for RealEng {
    fn admitted_bytes(&self) -> u64 {
        self.engine.admitted_bytes()
    }
    fn journal_charged(&self) -> u64 {
        self.engine.journal_charged()
    }
    fn waker(&self) -> Waker {
        self.engine.waker()
    }
}

/// The second host: the lease and the clock of a `DiskHost`, and a real
/// engine over the tier at the open.
pub struct RealHost<'w> {
    pub inner: DiskHost<'w>,
    pub run: Mutex<Option<Running>>,
    pub tier: Arc<Mutex<Option<TieredSegments>>>,
    pub index: Arc<Mutex<Option<Arc<dyn ChunkIndex>>>>,
    pub store: Arc<Mutex<Option<MemStore>>>,
    pub auth: Option<Authority>,
    /// The lease as soon as it is taken (a hook inside the attach reads it).
    pub auth_slot: Arc<Mutex<Option<Authority>>>,
    chunks: u64,
    hint: Arc<MemSyncHint>,
    /// The engine's id allocator starts above this (the bucket's highest id).
    pub ids_high: u64,
}

impl<'w> RealHost<'w> {
    pub fn new(inner: DiskHost<'w>, chunks: u64) -> Self {
        Self {
            inner,
            run: Mutex::new(None),
            tier: Arc::new(Mutex::new(None)),
            index: Arc::new(Mutex::new(None)),
            store: Arc::new(Mutex::new(None)),
            auth: None,
            auth_slot: Arc::new(Mutex::new(None)),
            chunks,
            hint: Arc::new(MemSyncHint::new()),
            ids_high: 0,
        }
    }

    /// What the attach driver needs on an `Err` (the trait's contract):
    /// the renewer stops and the lease is released.
    pub fn give_up_lease(&mut self) {
        if let Some(a) = self.auth.take() {
            a.stop_renewer();
            let _ = a.release();
        }
    }

    /// Reads the whole device through the open engine.
    pub fn read_all(&self) -> Vec<u8> {
        let mut g = lock(&self.run);
        g.as_mut().expect("an engine is open").read_all()
    }

    /// One read of `len` bytes at `off` through the open engine.
    pub fn read(&self, off: u64, len: u32) -> (lunix_iface::block::IoStatus, Vec<u8>) {
        let mut g = lock(&self.run);
        g.as_mut().expect("an engine is open").read(0, off, len)
    }

    pub fn engine_index(&self) -> Arc<dyn ChunkIndex> {
        lock(&self.index).clone().expect("an engine was opened")
    }

    /// Starts the warmer on the open engine's index, footers through the tier.
    pub fn warm(&self, auth: &Authority) -> Warmer {
        let store = lock(&self.store).clone().expect("an engine was opened");
        let tier = lock(&self.tier).clone().expect("a tier was built");
        let w = self.inner.w;
        let space = MemSpace::new(MemSpaceConfig::new(1 << 40), self.inner.clock.clone());
        Warmer::start(WarmDeps {
            index: self.engine_index(),
            backend: w.root.clone(),
            volume: w.uuid(),
            footers: Arc::new(tier),
            space,
            authority: Arc::new(auth.clone()),
            commits: Arc::new(store),
            codec: w.crypto.meta().clone(),
            clock: Arc::new(SystemClock),
            points: Arc::new(NoWarmPoints),
        })
        .expect("start the warmer")
    }

    /// Starts the warmer and waits for it to end (done, or stopped for good),
    /// at most `limit`: `Warmer::wait` never returns while the warmer retries,
    /// which would hang a test until its job timeout. Panics with the status
    /// when the limit passes.
    pub fn warm_to_end(&self, auth: &Authority, limit: Duration) -> WarmStatus {
        let w = self.warm(auth);
        let end = std::time::Instant::now() + limit;
        loop {
            let s = w.status();
            if matches!(
                s.phase,
                lunix_sync::import::WarmPhase::Done | lunix_sync::import::WarmPhase::Stopped(_)
            ) {
                return s;
            }
            assert!(
                std::time::Instant::now() < end,
                "the warmer did not end within {limit:?}: {s:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Stops the engine and the tier (the end of a test).
    pub fn close(&mut self) {
        let r = lock(&self.run).take();
        drop(r);
        if let Some(t) = lock(&self.tier).take() {
            let _ = t.shutdown();
        }
    }
}

impl RealHost<'_> {
    /// Opens the real engine over the directory's commits, the tier and the
    /// directory's `LsmIndex`.
    pub fn engine_open(
        &self,
        auth: Arc<dyn lunix_iface::sync::AuthorityState>,
        held: bool,
    ) -> std::result::Result<Running, ReconcileError> {
        let w = self.inner.w;
        let local_err = |op: &'static str| move |source| ReconcileError::Local { op, source };
        let local = LocalVolume::open(
            &self.inner.dir,
            w.crypto.meta().clone(),
            build::store_options(Arc::new(RealFs)),
        )
        .map_err(local_err("open the volume"))?;
        let ext: Arc<dyn ExtentCodec> = w.crypto.extents().clone();
        let seed = MemStore::with_config(MemStoreConfig {
            mode: ext.mode(),
            segment_target: SEGMENT,
            uuid: w.uuid(),
            volume_bytes: w.volume_bytes.clone(),
            ..MemStoreConfig::default()
        });
        for info in CommitStore::list(&local).map_err(local_err("list the commits"))? {
            let bytes = CommitStore::get(&local, info.seq).map_err(local_err("read a commit"))?;
            CommitStore::put(&seed, info.seq, &bytes).map_err(local_err("copy a commit"))?;
        }
        drop(local);

        let mut v = engine_vol(w, self.chunks);
        v.store = seed.close();
        v.authority = auth.clone();
        v.no_auto_epoch = true;
        if held {
            v.tweak = held_tweak_cfg;
        }
        let (dir, id_len) = (self.inner.dir.clone(), w.desc.id_len);
        let index_slot = self.index.clone();
        v.index_override = Some(Arc::new(move |s: &MemStore| {
            let ix: Arc<dyn ChunkIndex> = Arc::new(
                LsmIndex::open(&dir, s.mem_ids(), id_len).expect("open the imported index"),
            );
            *lock(&index_slot) = Some(ix.clone());
            ix
        }));
        let (be, rt) = (w.root.asynch().clone(), shared_rt().handle().clone());
        let tier_slot = self.tier.clone();
        let tier_dir = self.inner.dir.clone();
        let (clock, uuid, chunk) = (self.inner.clock.clone(), w.uuid(), w.chunk);
        let meta = w.crypto.meta().clone();
        let tier_auth = auth.clone();
        let ext2 = ext.clone();
        v.tier_hook = Some(Arc::new(move |g| {
            let space = MemSpace::new(MemSpaceConfig::new(1 << 40), clock.clone());
            let tier = TieredSegments::new(
                TierDeps {
                    local: Arc::new(g.clone()),
                    local_packs: Arc::new(g.clone()),
                    backend: Some(be.clone()),
                    volume: uuid,
                    runtime: rt.clone(),
                    codec: ext2.clone(),
                    meta: meta.clone(),
                    space,
                    authority: tier_auth.clone(),
                    clock: clock.clone(),
                    io: Arc::new(OsIo),
                    dir: tier_dir.clone(),
                },
                TierConfig {
                    chunk_size: chunk,
                    id_len,
                    read_timeout: Duration::from_secs(10),
                    remote_grace: Duration::from_secs(240),
                    pending_max: 64,
                    slab_file_len: 8 << 20,
                },
            )
            .expect("build the tier");
            *lock(&tier_slot) = Some(tier.clone());
            (Arc::new(tier.clone()), Arc::new(tier.packs()))
        }));
        let image_store = MemStore::from_image(&v.store);
        let r = v
            .open_with(image_store)
            .map_err(|e| ReconcileError::Local {
                op: "the engine cannot open this state",
                source: Error::Corrupt {
                    what: "engine open",
                    detail: Box::leak(e.0.to_string().into_boxed_str()),
                },
            })?;
        r.store.mem_ids().observe(self.ids_high);
        Ok(r)
    }

    /// Whether the engine opens on the directory as it is (no lease, no
    /// hold), and why not.
    pub fn try_open(&self) -> std::result::Result<(), String> {
        let auth: Arc<dyn lunix_iface::sync::AuthorityState> =
            Arc::new(FakeAuthority::new(1 << 20));
        let r = self.engine_open(auth, false).map_err(|e| e.to_string());
        if let Some(t) = lock(&self.tier).take() {
            let _ = t.shutdown();
        }
        r.map(drop)
    }
}

impl AttachHost for RealHost<'_> {
    fn unsynced_max(&self) -> u64 {
        self.inner.unsynced_max()
    }
    fn shares_one_clock(&self) -> bool {
        self.inner.shares_one_clock()
    }
    fn lease_call_cap(&self) -> Duration {
        self.inner.lease_call_cap()
    }
    fn acquire(
        &mut self,
        floor: lunix_sync::lease::AttachFloor,
    ) -> std::result::Result<Authority, ReconcileError> {
        let a = self.inner.acquire(floor)?;
        self.auth = Some(a.clone());
        *lock(&self.auth_slot) = Some(a.clone());
        Ok(a)
    }
    fn quiesce(&mut self) -> std::result::Result<(), ReconcileError> {
        self.inner.quiesce()
    }

    fn open(&mut self, auth: &Authority) -> std::result::Result<Opened, ReconcileError> {
        lock(&self.inner.events).push("open");
        if let Some(f) = self.inner.on_open.as_mut() {
            f();
        }
        let w = self.inner.w;
        let r = self.engine_open(Arc::new(auth.clone()), true)?;
        let store = r.store.clone();
        let shared = r.engine.shared();
        let hold = r
            .engine
            .take_initial_hold()
            .ok_or(ReconcileError::Precondition {
                why: "the held open took no hold",
            })?;
        let codec: Arc<dyn CommitCodec> = w.crypto.meta().clone();
        let publisher = Publisher::open(
            PublishDeps {
                backend: self.inner.backend.clone(),
                auth: auth.clone(),
                clock: self.inner.clock.clone(),
                commits: Arc::new(store.clone()),
                codec,
                dir: Arc::new(store.clone()),
                gc: Arc::new(store.clone()),
                local: Arc::new(NoObjects),
                admitted: Arc::new(Admitted::default()),
                hint: self.hint.clone(),
                points: Arc::new(NoPoints),
            },
            PublishConfig {
                unsynced_max: self.inner.unsynced_max,
                inflight_budget: 32 << 20,
                workers: 2,
            },
        )
        .map_err(ReconcileError::Publish)?;
        *lock(&self.store) = Some(store.clone());
        *lock(&self.run) = Some(r);
        let engine = Arc::new(RealEng { engine: shared });
        let _ = auth.set_waker(engine.waker());
        let dir: Arc<dyn VolumeDir> = Arc::new(store.clone());
        Ok(Opened {
            engine,
            hold,
            publisher,
            local: Arc::new(store),
            dir,
        })
    }

    fn offline_failed(&mut self, discarded: &lunix_sync::reconcile::Audit) {
        self.inner.offline_failed(discarded);
    }
    fn abandon(&mut self, opened: Opened) {
        lock(&self.inner.events).push("abandon");
        let Opened {
            hold,
            publisher,
            engine,
            ..
        } = opened;
        publisher.shutdown();
        // The driver's handle goes first: the engine can then be given up.
        drop(engine);
        if let Some(r) = lock(&self.run).take() {
            let Running { engine, queues, .. } = r;
            drop(queues);
            let _ = engine.abandon(hold);
        }
        if let Some(t) = lock(&self.tier).take() {
            let _ = t.shutdown();
        }
    }
}

/// Runs the driver for `host` on its directory.
pub fn attach_real(
    host: &mut RealHost<'_>,
    points: &dyn ReconcilePoints,
) -> std::result::Result<Attached, ReconcileError> {
    attach_real_with(host, points, &NoClaimPoints)
}

/// As `attach_real`, with the points of the EPOCH claim.
pub fn attach_real_with(
    host: &mut RealHost<'_>,
    points: &dyn ReconcilePoints,
    claim_points: &dyn lunix_sync::chain::ClaimPoints,
) -> std::result::Result<Attached, ReconcileError> {
    let w = host.inner.w;
    let (_, normal) = lunix_sync::backendadd::url::normalise(&w.url).expect("the bucket url");
    let backend = host.inner.backend.clone();
    let dir = host.inner.dir.clone();
    let out = attach(
        &AttachDeps {
            dir: &dir,
            meta: w.crypto.meta().clone(),
            store: build::store_options(Arc::new(RealFs)),
            codec: w.codec(),
            backend: &backend,
            volume: w.uuid(),
            volume_hash: vol_hash(w),
            normal_url: &normal,
            force: false,
            points,
            claim_points,
            drain_bound: Duration::from_secs(3600),
        },
        host,
    );
    if out.is_err() {
        // The trait's contract: on an Err the host stops the renewer and
        // releases the lease.
        host.give_up_lease();
    }
    out
}

/// The standard way a cell runs: a host B on a fresh directory.
pub fn host_for<'w>(o: &'w Origin, dir: &std::path::Path, name: &str) -> RealHost<'w> {
    let clock = crate::host::new_clock();
    let mut h = RealHost::new(DiskHost::new(&o.w, dir, name, clock), o.chunks);
    h.ids_high = o.id_high();
    h
}

pub fn done(status: &WarmStatus) -> bool {
    status.phase == lunix_sync::import::WarmPhase::Done
}

/// A `DiskHost` that keeps the lease it took and gives it up when the driver
/// fails (the contract of `AttachHost`: stop the renewer, release).
pub struct Guarded<'w> {
    pub inner: DiskHost<'w>,
    pub auth: Option<Authority>,
}

impl<'w> Guarded<'w> {
    pub fn new(inner: DiskHost<'w>) -> Self {
        Self { inner, auth: None }
    }

    pub fn give_up_lease(&mut self) {
        if let Some(a) = self.auth.take() {
            a.stop_renewer();
            let _ = a.release();
        }
    }
}

impl AttachHost for Guarded<'_> {
    fn unsynced_max(&self) -> u64 {
        self.inner.unsynced_max()
    }
    fn shares_one_clock(&self) -> bool {
        self.inner.shares_one_clock()
    }
    fn lease_call_cap(&self) -> Duration {
        self.inner.lease_call_cap()
    }
    fn acquire(
        &mut self,
        floor: lunix_sync::lease::AttachFloor,
    ) -> std::result::Result<Authority, ReconcileError> {
        let a = self.inner.acquire(floor)?;
        self.auth = Some(a.clone());
        Ok(a)
    }
    fn quiesce(&mut self) -> std::result::Result<(), ReconcileError> {
        self.inner.quiesce()
    }
    fn open(&mut self, auth: &Authority) -> std::result::Result<Opened, ReconcileError> {
        self.inner.open(auth)
    }
    fn offline_failed(&mut self, discarded: &lunix_sync::reconcile::Audit) {
        self.inner.offline_failed(discarded);
    }
    fn abandon(&mut self, opened: Opened) {
        self.inner.abandon(opened);
    }
}

/// The driver on a `Guarded` host; `give_up` false leaves the lease as a
/// host that ignores the contract would.
pub fn attach_guarded(
    host: &mut Guarded<'_>,
    points: &dyn ReconcilePoints,
    give_up: bool,
) -> std::result::Result<Attached, ReconcileError> {
    let w = host.inner.w;
    let (_, normal) = lunix_sync::backendadd::url::normalise(&w.url).expect("the bucket url");
    let backend = host.inner.backend.clone();
    let dir = host.inner.dir.clone();
    let out = attach(
        &AttachDeps {
            dir: &dir,
            meta: w.crypto.meta().clone(),
            store: build::store_options(Arc::new(RealFs)),
            codec: w.codec(),
            backend: &backend,
            volume: w.uuid(),
            volume_hash: vol_hash(w),
            normal_url: &normal,
            force: false,
            points,
            claim_points: &NoClaimPoints,
            drain_bound: Duration::from_secs(3600),
        },
        host,
    );
    if out.is_err() && give_up {
        host.give_up_lease();
    }
    out
}
