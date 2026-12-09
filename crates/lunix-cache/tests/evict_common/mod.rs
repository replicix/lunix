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
    pub space: Arc<MemSpace>,
    pub auth: Arc<FakeAuthority>,
    pub clock: Arc<ManualClock>,
    pub tier: TieredSegments,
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
        let space = MemSpace::new(MemSpaceConfig::new(1 << 40), clock.clone());
        let auth = Arc::new(FakeAuthority::new(1));
        auth.set_valid_until(Some(LEASE));
        let opts = Opts::default();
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
