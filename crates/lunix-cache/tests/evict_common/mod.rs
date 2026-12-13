//! Shared parts of the evict door tests: a real `LocalVolume` as the local
//! store, a fault bucket, and a tier over both. Each test target compiles this
//! file and uses a part of it.
#![allow(dead_code, reason = "every test target uses a different part")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use lunix_cache::slab::io::SlabIo;
use lunix_cache::tier::footer::object_name;
use lunix_cache::tier::{TierDeps, TieredSegments};
use lunix_format::local::VolumeJson;
use lunix_format::segment::ContainerKind;
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{CryptoMode, ExtentKind, FamilyId, Hint, IdLen, ObjId, Profile, SegId, TimeMs};
use lunix_iface::clock::ManualClock;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::SegmentStore;
use lunix_s3::{AsyncBackend, Lane};
use lunix_s3fault::{Bucket, FaultyStore, OpKind};
use lunix_store::{LocalVolume, StoreOptions};
use lunix_testkit::authority::FakeAuthority;
use lunix_testkit::space::{MemSpace, MemSpaceConfig};
use tokio::runtime::Runtime;

use crate::miss_common::real::{noise, seal, Fixture};
use crate::miss_common::tier::{backend_config, config_of, volume, Opts, PREFIX};
use crate::miss_common::MemDisk;

/// The lease end the bed starts with (its clock starts at zero).
pub const LEASE: Duration = Duration::from_secs(1000);

/// A scratch directory next to the build output.
pub fn scratch() -> tempfile::TempDir {
    let root = std::env::current_exe()
        .expect("exe")
        .parent()
        .and_then(Path::parent)
        .expect("profile dir")
        .join("evict-tests");
    std::fs::create_dir_all(&root).expect("scratch root");
    tempfile::tempdir_in(root).expect("tempdir")
}

fn store_opts() -> StoreOptions {
    StoreOptions {
        allow_tmpfs: true,
        ..StoreOptions::default()
    }
}

/// Creates the volume under `root`.
pub fn create_volume(root: &Path, f: &Fixture) -> LocalVolume {
    let d = VolumeDescriptor {
        crypto_mode: f.mode,
        profile: Profile::Default,
        block_size: 4096,
        chunk_size: f.chunk_size,
        map_fanout: 512,
        id_len: IdLen::ThirtyTwo,
        codec_policy: CodecPolicy::Auto,
        codec_level: 1,
        volume_uuid: lunix_format::VolumeUuid([7; 16]),
        family_id: FamilyId([9; 16]),
        kmk_fingerprint: if f.mode == CryptoMode::Plain {
            [0; 16]
        } else {
            [5; 16]
        },
        created_at: TimeMs(0),
        lineage: Vec::new(),
        mac: [0; 32],
    };
    let mut bytes = Vec::new();
    d.encode(&mut bytes).expect("descriptor");
    let json = VolumeJson::new("evict", root.to_str().expect("utf-8 dir"));
    LocalVolume::create(root, &bytes, &json, f.meta.clone(), store_opts()).expect("create volume")
}

/// Opens the volume under `root` again.
pub fn open_volume(root: &Path, f: &Fixture) -> LocalVolume {
    LocalVolume::open(root, f.meta.clone(), store_opts()).expect("open volume")
}

/// Seals a segment of `extents` data extents in `vol`.
pub fn seal_segment(vol: &LocalVolume, f: &Fixture, seed: u64, extents: u64) -> SegId {
    let mut w = vol.open_segment().expect("open a segment");
    for i in 0..extents {
        let plain = noise(
            seed * 1000 + i,
            usize::try_from(f.chunk_size).expect("chunk"),
        );
        let (id, bytes) = seal(f, ExtentKind::Data, &plain);
        w.append_extent(&id, None, &bytes).expect("append");
    }
    let seg = w.id();
    let _sealed = w.seal(None).expect("seal");
    seg
}

/// The plain bytes `seal_segment` put at extent `i`.
pub fn plain_of(f: &Fixture, seed: u64, i: u64) -> Vec<u8> {
    noise(
        seed * 1000 + i,
        usize::try_from(f.chunk_size).expect("chunk"),
    )
}

/// A tier over a real volume, a fault bucket and the cache files on `io`.
pub struct EvictBed {
    pub rt: Runtime,
    pub f: Fixture,
    pub root: PathBuf,
    pub vol: LocalVolume,
    pub bucket: Arc<Bucket>,
    pub fault: Arc<FaultyStore>,
    pub be: AsyncBackend,
    pub space: Arc<dyn SpaceGate>,
    pub auth: Arc<FakeAuthority>,
    pub clock: Arc<ManualClock>,
    pub tier: Arc<TieredSegments>,
}

impl EvictBed {
    /// A fresh volume under `root`, a fresh bucket.
    pub fn new(f: &Fixture, root: &Path, io: Arc<dyn SlabIo>) -> Self {
        Self::over(f, create_volume(root, f), root, Bucket::new(), io)
    }

    /// A tier over `vol` and `bucket`.
    pub fn over(
        f: &Fixture,
        vol: LocalVolume,
        root: &Path,
        bucket: Arc<Bucket>,
        io: Arc<dyn SlabIo>,
    ) -> Self {
        let local: Arc<dyn SegmentStore> = Arc::new(vol.clone());
        Self::over_store(f, vol, local, root, bucket, io)
    }

    /// Like [`over`](Self::over), with `local` (a wrapper of `vol`) as the
    /// store the tier holds.
    pub fn over_store(
        f: &Fixture,
        vol: LocalVolume,
        local: Arc<dyn SegmentStore>,
        root: &Path,
        bucket: Arc<Bucket>,
        io: Arc<dyn SlabIo>,
    ) -> Self {
        Self::build(f, vol, local, root, bucket, io, Opts::default(), None)
    }

    /// A fresh volume under `root` with `opts` (a small slab file, say) and,
    /// when given, `space` as the gate the tier charges (else a roomy fake).
    pub fn with(
        f: &Fixture,
        root: &Path,
        io: Arc<dyn SlabIo>,
        opts: Opts,
        space: Option<Arc<dyn SpaceGate>>,
    ) -> Self {
        let vol = create_volume(root, f);
        let local: Arc<dyn SegmentStore> = Arc::new(vol.clone());
        Self::build(f, vol, local, root, Bucket::new(), io, opts, space)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one private constructor for the bed"
    )]
    fn build(
        f: &Fixture,
        vol: LocalVolume,
        local: Arc<dyn SegmentStore>,
        root: &Path,
        bucket: Arc<Bucket>,
        io: Arc<dyn SlabIo>,
        opts: Opts,
        space: Option<Arc<dyn SpaceGate>>,
    ) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let fault = bucket.handle("daemon");
        let be = AsyncBackend::from_store(
            "tier",
            PREFIX,
            fault.clone(),
            rt.handle().clone(),
            backend_config(0.0, Duration::from_millis(400)),
        )
        .expect("backend");
        let clock = Arc::new(ManualClock::new(TimeMs(0)));
        let space: Arc<dyn SpaceGate> =
            space.unwrap_or_else(|| MemSpace::new(MemSpaceConfig::new(1 << 40), clock.clone()));
        let auth = Arc::new(FakeAuthority::new(1));
        auth.set_valid_until(Some(LEASE));
        let packs: Arc<dyn lunix_iface::store::PackRead> = Arc::new(vol.clone());
        let tier = TieredSegments::new(
            TierDeps {
                local,
                local_packs: packs,
                backend: Some(be.clone()),
                volume: volume(),
                runtime: rt.handle().clone(),
                codec: Arc::clone(&f.extents),
                meta: Arc::clone(&f.meta),
                space: space.clone(),
                authority: auth.clone(),
                clock: clock.clone(),
                io,
                dir: root.to_path_buf(),
            },
            config_of(f, &opts),
        )
        .map(Arc::new)
        .expect("build the tier");
        Self {
            rt,
            f: f.clone(),
            root: root.to_path_buf(),
            vol,
            bucket,
            fault,
            be,
            space,
            auth,
            clock,
            tier,
        }
    }

    fn scoped(&self) -> AsyncBackend {
        self.be.for_volume(&volume())
    }

    /// Seals a segment and charges the ledger as the engine would.
    pub fn seal(&self, f: &Fixture, seed: u64, extents: u64) -> SegId {
        let seg = seal_segment(&self.vol, f, seed, extents);
        self.charge_segment(seg);
        seg
    }

    /// The bytes of the local sealed file of `seg`.
    pub fn object_of(&self, seg: SegId) -> Vec<u8> {
        std::fs::read(
            self.root
                .join(lunix_format::paths::local::segment_sealed(seg)),
        )
        .expect("the sealed file")
    }

    /// Puts the local file of `seg` in the bucket (around the faults).
    pub fn upload(&self, seg: SegId) -> u64 {
        let bytes = self.object_of(seg);
        let size = u64::try_from(bytes.len()).expect("len");
        let key = self
            .scoped()
            .volume_key(&object_name(ContainerKind::Segment, seg))
            .expect("key");
        self.rt
            .block_on(
                self.scoped()
                    .put_plain(&key, Bytes::from(bytes), Lane::Bulk),
            )
            .expect("seed the bucket");
        size
    }

    /// Puts `bytes` in the bucket as the object of `seg`.
    pub fn upload_bytes(&self, seg: SegId, bytes: Vec<u8>) {
        let key = self
            .scoped()
            .volume_key(&object_name(ContainerKind::Segment, seg))
            .expect("key");
        self.rt
            .block_on(
                self.scoped()
                    .put_plain(&key, Bytes::from(bytes), Lane::Bulk),
            )
            .expect("seed the bucket");
    }

    /// Charges the ledger what the engine would for the sealed file.
    pub fn charge_segment(&self, seg: SegId) -> u64 {
        let n = u64::try_from(self.object_of(seg).len()).expect("len");
        self.space
            .charge(SpaceKind::Segments, n)
            .expect("charge the segment");
        n
    }

    pub fn segments_charged(&self) -> u64 {
        self.space.snapshot().by_kind[SpaceKind::Segments.index()]
    }

    /// The hint of extent `i` of a segment built by `seal_segment`.
    pub fn hint(&self, seg: SegId, i: usize) -> Hint {
        let body = self.vol.footer(seg).expect("footer");
        let mut entries = body.entries;
        entries.sort_by_key(|e| e.off);
        let e = entries[i];
        Hint {
            seg,
            off: e.off,
            clen: e.clen,
        }
    }

    pub fn count(&self, kind: OpKind) -> u64 {
        self.bucket.counters().count(kind)
    }

    /// Whether the local sealed file of `seg` exists.
    pub fn is_local(&self, seg: SegId) -> bool {
        self.vol.size(seg).expect("size").is_some()
    }
}

/// An id that no segment of a volume has.
pub fn unknown_id() -> ObjId {
    ObjId::new(1, 987_654).expect("id")
}

/// The door's calls with the proof a production caller makes first: the
/// ticket is taken, then one HEAD with the local size proves it. `evict_segment`
/// is the whole of the door for one segment, test-only (no production path
/// unlinks without evidence, Fable S5).
pub trait Door {
    /// A ticket, proven when the bucket holds the local size.
    fn proven_ticket(&self, seg: SegId) -> lunix_cache::tier::evict::EvictTicket;
    /// Ticket, proof, prepare, commit for one segment.
    fn evict_segment(
        &self,
        seg: SegId,
    ) -> lunix_iface::Result<lunix_cache::tier::evict::EvictOutcome>;
}

impl Door for TieredSegments {
    fn proven_ticket(&self, seg: SegId) -> lunix_cache::tier::evict::EvictTicket {
        let mut t = self.evict_ticket(seg).expect("ticket");
        if let Some(n) = self.size(seg).expect("local size") {
            self.prove(&mut t, n).expect("the HEAD");
        }
        t
    }

    fn evict_segment(
        &self,
        seg: SegId,
    ) -> lunix_iface::Result<lunix_cache::tier::evict::EvictOutcome> {
        let batch = self.evict_prepare(vec![self.proven_ticket(seg)])?;
        self.evict_commit_permitted(batch, &|| true)
            .into_iter()
            .next()
            .map_or_else(
                || {
                    Err(lunix_iface::Error::Invalid {
                        why: "eviction of one segment gave no result",
                    })
                },
                |(_, r)| r,
            )
    }
}

/// An ordered log of the durable steps of a run, shared by the faulty disk
/// and the faulty store: `rename:<name>`, `sync_dir:<dir>`, `unlink`.
pub type Log = Arc<std::sync::Mutex<Vec<String>>>;

/// Which call of the cache disk a rule fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoOp {
    /// `rename` to the file name of the rule.
    Rename,
    /// `sync_dir` of the directory name of the rule (`foot`, `cache`).
    SyncDir,
}

/// A cache disk over a [`MemDisk`] that logs its renames and directory syncs
/// and fails named ones a set number of times.
pub struct FailIo {
    pub disk: MemDisk,
    pub log: Log,
    rules: std::sync::Mutex<Vec<(IoOp, String, usize)>>,
}

impl std::fmt::Debug for FailIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FailIo")
    }
}

impl FailIo {
    pub fn new(disk: MemDisk, log: Log) -> Arc<Self> {
        Arc::new(Self {
            disk,
            log,
            rules: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Fails the next `times` calls of `op` on `name`.
    pub fn fail(&self, op: IoOp, name: &str, times: usize) {
        self.rules
            .lock()
            .expect("rules")
            .push((op, name.to_owned(), times));
    }

    fn hit(&self, op: IoOp, name: &str) -> bool {
        let mut rules = self.rules.lock().expect("rules");
        for r in rules.iter_mut() {
            if r.0 == op && r.1 == name && r.2 > 0 {
                r.2 -= 1;
                return true;
            }
        }
        false
    }

    /// The log entries that start with `prefix`, in order.
    pub fn logged(&self, prefix: &str) -> Vec<String> {
        self.log
            .lock()
            .expect("log")
            .iter()
            .filter(|l| l.starts_with(prefix))
            .cloned()
            .collect()
    }
}

fn leaf(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("?")
        .to_owned()
}

impl lunix_cache::slab::io::SlabIo for FailIo {
    fn create_dir_all(&self, dir: &Path) -> std::io::Result<()> {
        self.disk.create_dir_all(dir)
    }
    fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        self.disk.list(dir)
    }
    fn open(
        &self,
        path: &Path,
        mode: lunix_cache::slab::io::OpenMode,
    ) -> std::io::Result<Arc<dyn lunix_cache::slab::io::SlabFile>> {
        self.disk.open(path, mode)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let name = leaf(to);
        if self.hit(IoOp::Rename, &name) {
            return Err(std::io::Error::other("injected rename failure"));
        }
        self.disk.rename(from, to)?;
        self.log.lock().expect("log").push(format!("rename:{name}"));
        Ok(())
    }
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.disk.remove(path)
    }
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        let name = leaf(dir);
        // A failed sync still syncs nothing: the names stay unsynced.
        if self.hit(IoOp::SyncDir, &name) {
            self.log
                .lock()
                .expect("log")
                .push(format!("sync_dir_failed:{name}"));
            return Err(std::io::Error::other("injected directory sync failure"));
        }
        self.disk.sync_dir(dir)?;
        self.log
            .lock()
            .expect("log")
            .push(format!("sync_dir:{name}"));
        Ok(())
    }
}

/// What the faulty store's `delete` does next.
#[derive(Clone)]
pub enum DeleteMode {
    Normal,
    /// Fails without unlinking.
    FailBefore,
    /// Unlinks, then reports the directory sync as failed.
    FailAfter,
    /// Tells `entered`, waits for `release`, then unlinks.
    Block {
        entered: std::sync::mpsc::Sender<()>,
        release: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    },
}

/// A hook and the number of `list_local` calls to wait for before it runs.
type ListHook = (usize, Box<dyn FnOnce() + Send>);

/// A store that forwards to a real volume, logs its unlinks and fails or
/// blocks `delete` on demand.
pub struct FlakyStore {
    pub vol: LocalVolume,
    pub log: Log,
    mode: std::sync::Mutex<DeleteMode>,
    after_list: std::sync::Mutex<Option<ListHook>>,
}

impl FlakyStore {
    pub fn new(vol: LocalVolume, log: Log) -> Arc<Self> {
        Arc::new(Self {
            vol,
            log,
            mode: std::sync::Mutex::new(DeleteMode::Normal),
            after_list: std::sync::Mutex::new(None),
        })
    }

    /// Runs `hook` once, right after the `n`-th next `list_local` returned its
    /// answer (a segment sealed between two listings).
    pub fn after_nth_list(&self, n: usize, hook: impl FnOnce() + Send + 'static) {
        *self.after_list.lock().expect("hook") = Some((n, Box::new(hook)));
    }

    pub fn set(&self, mode: DeleteMode) {
        *self.mode.lock().expect("mode") = mode;
    }
}

impl SegmentStore for FlakyStore {
    fn open_segment(&self) -> lunix_iface::Result<Box<dyn lunix_iface::store::SegmentWriter>> {
        self.vol.open_segment()
    }
    fn read_extent(&self, h: &Hint, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        self.vol.read_extent(h, out)
    }
    fn read_extent_cached(&self, h: &Hint, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        self.vol.read_extent_cached(h, out)
    }
    fn reject_extent(&self, h: &Hint) {
        self.vol.reject_extent(h);
    }
    fn locate(&self, h: &Hint) -> lunix_iface::Result<lunix_iface::store::ExtentLocation> {
        self.vol.locate(h)
    }
    fn footer(&self, seg: SegId) -> lunix_iface::Result<lunix_format::segment::FooterBody> {
        self.vol.footer(seg)
    }
    fn list(&self) -> lunix_iface::Result<Vec<lunix_iface::store::SegmentInfo>> {
        self.vol.list()
    }
    fn list_local(&self) -> lunix_iface::Result<Vec<lunix_iface::store::SegmentInfo>> {
        let out = self.vol.list_local();
        let due = {
            let mut slot = self.after_list.lock().expect("hook");
            match slot.as_mut() {
                Some((n, _)) if *n > 1 => {
                    *n -= 1;
                    None
                }
                Some(_) => slot.take().map(|(_, h)| h),
                None => None,
            }
        };
        if let Some(h) = due {
            h();
        }
        out
    }
    fn size(&self, seg: SegId) -> lunix_iface::Result<Option<u64>> {
        self.vol.size(seg)
    }
    fn segment_tail(
        &self,
        seg: SegId,
    ) -> lunix_iface::Result<([u8; lunix_format::segment::TRAILER_LEN], Vec<u8>)> {
        self.vol.segment_tail(seg)
    }
    fn delete(&self, seg: SegId) -> lunix_iface::Result<u64> {
        let mode = self.mode.lock().expect("mode").clone();
        let unlink = || {
            self.log.lock().expect("log").push("unlink".to_owned());
            self.vol.delete(seg)
        };
        match mode {
            DeleteMode::Normal => unlink(),
            DeleteMode::FailBefore => Err(lunix_iface::Error::Io(std::io::Error::other(
                "injected unlink failure",
            ))),
            DeleteMode::FailAfter => {
                unlink()?;
                Err(lunix_iface::Error::Io(std::io::Error::other(
                    "injected directory sync failure",
                )))
            }
            DeleteMode::Block { entered, release } => {
                entered.send(()).expect("the test listens");
                release
                    .lock()
                    .expect("release")
                    .recv_timeout(Duration::from_secs(20))
                    .expect("the test releases the unlink");
                unlink()
            }
        }
    }
}

/// A bed whose store and cache disk fail on demand and share one log.
pub struct FlakyBed {
    pub bed: EvictBed,
    pub store: Arc<FlakyStore>,
    pub io: Arc<FailIo>,
    pub disk: MemDisk,
    pub dir: tempfile::TempDir,
}

pub fn flaky_bed(f: &Fixture) -> FlakyBed {
    let dir = scratch();
    let root = dir.path().join("vol");
    let vol = create_volume(&root, f);
    let log: Log = Arc::default();
    let disk = MemDisk::new();
    let io = FailIo::new(disk.clone(), log.clone());
    let store = FlakyStore::new(vol.clone(), log);
    let local: Arc<dyn SegmentStore> = store.clone();
    let bed = EvictBed::over_store(f, vol, local, &root, Bucket::new(), io.clone());
    FlakyBed {
        bed,
        store,
        io,
        disk,
        dir,
    }
}

/// Commits for the evidence and the pass: a plain codec over a memory store
/// that is both the commit store and the pin source.
pub struct Commits {
    pub store: lunix_testkit::MemStore,
    pub codec: lunix_testkit::plain::PlainCodec,
}

impl Commits {
    pub fn new() -> Self {
        Self {
            store: lunix_testkit::MemStore::new(),
            codec: lunix_testkit::plain::PlainCodec::new(),
        }
    }

    /// Stores a FULL commit `seq` that names `segs`.
    pub fn put_full(&self, seq: u64, segs: &[SegId]) {
        use lunix_iface::crypto::CommitCodec;
        use lunix_iface::store::CommitStore;
        let mut f = lunix_format::commit::Full::genesis([1; 32], 1 << 20, [2; 32], TimeMs(0));
        f.common.commit_seq = lunix_format::CommitSeq(seq);
        f.new_segments = segs.to_vec();
        let sealed = self
            .codec
            .seal_commit(&lunix_format::commit::Commit::Full(f))
            .expect("seal a FULL");
        self.store
            .put(lunix_format::CommitSeq(seq), &sealed.bytes)
            .expect("put a commit");
    }

    /// The evidence over this bed's tier and these commits.
    pub fn evidence(&self, b: &EvictBed) -> lunix_cache::evict::Evidence {
        lunix_cache::evict::Evidence::new(
            b.tier.clone(),
            b.auth.clone(),
            Arc::new(self.store.clone()),
            Arc::new(self.store.clone()),
            Arc::new(self.codec),
        )
    }

    /// The whole-segment pass over this bed.
    pub fn evictor(
        &self,
        b: &EvictBed,
        cfg: lunix_cache::evict::SegmentConfig,
    ) -> lunix_cache::evict::SegmentEvictor {
        lunix_cache::evict::SegmentEvictor::open(
            b.tier.clone(),
            self.evidence(b),
            b.auth.clone(),
            b.clock.clone(),
            cfg,
            lunix_cache::evict::Role::Cache,
        )
        .expect("open the pass")
    }
}

/// A config for a test: one victim at a time, a generous HEAD cap, a memo of
/// ten seconds.
pub fn pass_cfg() -> lunix_cache::evict::SegmentConfig {
    lunix_cache::evict::SegmentConfig {
        batch: 1,
        head_cap: 1000,
        pin_cap: 1000,
        unproven_for: Duration::from_secs(10),
    }
}

/// The evict invariant (design 5.4) over every segment `created`: a segment
/// file that is absent has an inventory record (or the inventory is not
/// `listed`), and the bucket holds the object at the recorded size. Returns
/// how many segments were absent, so a caller can assert that the check was
/// not empty.
pub fn assert_evict_invariant(b: &EvictBed, created: &[SegId]) -> usize {
    let inv = b.tier.inventory().expect("inventory");
    let mut absent = 0;
    for seg in created {
        if b.is_local(*seg) {
            continue;
        }
        absent += 1;
        match inv.get(*seg) {
            Some(rec) => assert!(
                b.tier.remote_has(*seg, rec.size).expect("HEAD"),
                "{seg}: the bucket does not hold the recorded size {}",
                rec.size
            ),
            None => assert!(
                !inv.listed(),
                "{seg}: not local, no record, inventory listed"
            ),
        }
    }
    absent
}

/// A tier over a real volume with **no backend** (a local-only volume).
pub struct LocalOnlyBed {
    pub rt: Runtime,
    pub vol: LocalVolume,
    pub auth: Arc<FakeAuthority>,
    pub clock: Arc<ManualClock>,
    pub tier: Arc<TieredSegments>,
}

impl LocalOnlyBed {
    pub fn new(f: &Fixture, root: &Path, io: Arc<dyn SlabIo>) -> Self {
        let vol = create_volume(root, f);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let clock = Arc::new(ManualClock::new(TimeMs(0)));
        let space = MemSpace::new(MemSpaceConfig::new(1 << 40), clock.clone());
        let auth = Arc::new(FakeAuthority::new(1));
        auth.set_valid_until(Some(LEASE));
        let opts = Opts::default();
        let local: Arc<dyn SegmentStore> = Arc::new(vol.clone());
        let packs: Arc<dyn lunix_iface::store::PackRead> = Arc::new(vol.clone());
        let tier = TieredSegments::new(
            TierDeps {
                local,
                local_packs: packs,
                backend: None,
                volume: volume(),
                runtime: rt.handle().clone(),
                codec: Arc::clone(&f.extents),
                meta: Arc::clone(&f.meta),
                space,
                authority: auth.clone(),
                clock: clock.clone(),
                io,
                dir: root.to_path_buf(),
            },
            config_of(f, &opts),
        )
        .map(Arc::new)
        .expect("build the tier");
        Self {
            rt,
            vol,
            auth,
            clock,
            tier,
        }
    }

    pub fn seal(&self, f: &Fixture, seed: u64, extents: u64) -> SegId {
        seal_segment(&self.vol, f, seed, extents)
    }
}
