//! The bench of the M9 tests: a local volume (a `MemStore` behind a directory
//! on a temp dir, so the keyring path is real), a chain of three crypto modes,
//! the intent in memory, a hook that kills at the Nth hit of a named point, and
//! the fixed-verdict probe. The bucket side is `chain_common::Env`.
//!
//! The including test file declares `mod chain_common;` (and `lease_common`
//! where it needs a lease) next to `mod backendadd_common;`.
#![allow(dead_code)] // each test binary uses a part of the bench

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use lunix_format::commit::Commit;
use lunix_format::keyring::{Keyring, RootKind, Slot, SlotParams, SlotWrap};
use lunix_format::local::{DeviceRecord, LocalPins, RollbackFloor, VolumeJson};
use lunix_format::paths;
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{
    CommitSeq, CryptoMode, DekGen, FamilyId, IdLen, ObjId, Profile, TimeMs, VolumeUuid,
};
use lunix_iface::clock::ManualClock;
use lunix_iface::store::{
    FloorReset, IdAllocator, Leftover, PinUnion, SweepReport, SweepRequest, VolumeDir,
};
use lunix_iface::{Error, Result};
use lunix_s3::doctor::Verdict;
use lunix_s3::Backend;
use lunix_sync::backendadd::{
    AddConfig, AddDeps, AddPoints, AuthorityProbe, BackendAdd, HoldPins, Intent, IntentError,
    IntentStore, LeaseDeps, LiveSet, LiveSetSource, MemIntentStore, Ports, SwitchPins,
};
use lunix_sync::lease::{AuditEvent, AuditSink, LeaseConfig, MemLeaseOwn, Owner};
use lunix_sync::publish::{Local, LocalObjects, ObjRef};
use lunix_testkit::{MemSpace, MemSpaceConfig, MemStore, MemStoreConfig};

use crate::chain_common::{volume_uuid, Builder, Item, Vol, MODES};

// The steps of a session that the tests drive one by one (glob-imported by
// the test files with the rest of the bench).
#[allow(unused_imports)] // each test binary uses a part of the bench
pub use lunix_sync::backendadd::testsupport::Internals as _;

pub mod liveset;

pub const FAMILY_SEED: u8 = 21;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The descriptor `chain_common::Vol::new(mode, FAMILY_SEED)` was built from.
pub fn descriptor(mode: CryptoMode) -> VolumeDescriptor {
    VolumeDescriptor {
        crypto_mode: mode,
        profile: Profile::Default,
        block_size: 4096,
        chunk_size: 16_384,
        map_fanout: 512,
        id_len: IdLen::ThirtyTwo,
        codec_policy: CodecPolicy::Auto,
        codec_level: 1,
        volume_uuid: volume_uuid(),
        family_id: FamilyId([FAMILY_SEED; 16]),
        kmk_fingerprint: [0; 16],
        created_at: TimeMs(1_794_441_600_000),
        lineage: Vec::new(),
        mac: [0; 32],
    }
}

pub fn descriptor_bytes(mode: CryptoMode) -> Vec<u8> {
    let mut out = Vec::new();
    descriptor(mode).encode(&mut out).expect("descriptor");
    out
}

/// A keyring with the given slot kinds (a key file, a passphrase).
pub fn keyring_bytes(mode: CryptoMode, with_passphrase: bool, salt: u8) -> Vec<u8> {
    let wrap = SlotWrap::Key {
        wrap_ver: 1,
        nonce: [1; 24],
        ciphertext: [2; 32],
        tag: [3; 16],
    };
    let mut slots = vec![Slot {
        slot_id: 1,
        params: SlotParams::KeyFile,
        wrap: wrap.clone(),
    }];
    if with_passphrase {
        slots.push(Slot {
            slot_id: 2,
            params: SlotParams::Passphrase(lunix_format::keyring::Argon2Params {
                m_kib: 64,
                t: 1,
                p: 1,
                salt: [salt; 16],
            }),
            wrap,
        });
    }
    let next = u32::try_from(slots.len() + 1).expect("small");
    let ring = Keyring {
        root_kind: if mode == CryptoMode::Encrypted {
            RootKind::Kmk
        } else {
            RootKind::Ik
        },
        dek_gen: DekGen(0),
        family_id: FamilyId([FAMILY_SEED; 16]),
        keyring_seq: 1,
        next_slot_id: next,
        slots,
        mac: [4; 32],
    };
    let mut out = Vec::new();
    ring.encode(&mut out).expect("keyring");
    out
}

/// A `MemStore` whose `dir()` is a real directory: the keyring lives at
/// `<tmp>/families/<family>/keyring`, the parent of the volume directory.
pub struct TestDir {
    pub inner: MemStore,
    pub path: PathBuf,
}

impl VolumeDir for TestDir {
    fn uuid(&self) -> VolumeUuid {
        self.inner.uuid()
    }
    fn dir(&self) -> &Path {
        &self.path
    }
    fn volume_bytes(&self) -> Result<Vec<u8>> {
        self.inner.volume_bytes()
    }
    fn volume_json(&self) -> Result<VolumeJson> {
        self.inner.volume_json()
    }
    fn store_volume_json(&self, json: &VolumeJson) -> Result<()> {
        self.inner.store_volume_json(json)
    }
    fn device_record(&self) -> Result<Option<DeviceRecord>> {
        self.inner.device_record()
    }
    fn store_device_record(&self, rec: &DeviceRecord) -> Result<()> {
        self.inner.store_device_record(rec)
    }
    fn clear_device_record(&self) -> Result<()> {
        self.inner.clear_device_record()
    }
    fn local_pins(&self) -> Result<Option<LocalPins>> {
        self.inner.local_pins()
    }
    fn store_local_pins(&self, pins: &LocalPins) -> Result<()> {
        self.inner.store_local_pins(pins)
    }
    fn rollback_floor(&self) -> Result<Option<RollbackFloor>> {
        self.inner.rollback_floor()
    }
    fn raise_rollback_floor(&self, floor: &RollbackFloor) -> Result<()> {
        self.inner.raise_rollback_floor(floor)
    }
    fn raise_floor_and_epoch(&self, floor: &RollbackFloor, max_epoch: u64) -> Result<()> {
        self.inner.raise_floor_and_epoch(floor, max_epoch)
    }
    fn reset_rollback_floor(
        &self,
        floor: &RollbackFloor,
        why: FloorReset,
    ) -> Result<Option<RollbackFloor>> {
        self.inner.reset_rollback_floor(floor, why)
    }
    fn ids(&self) -> Arc<dyn IdAllocator> {
        self.inner.ids()
    }
    fn leftovers(&self) -> Result<Vec<Leftover>> {
        self.inner.leftovers()
    }
    fn remove_leftovers(&self) -> Result<u32> {
        self.inner.remove_leftovers()
    }
    fn sweep_orphans(&self, req: &SweepRequest<'_>) -> Result<SweepReport> {
        self.inner.sweep_orphans(req)
    }
}

/// A callback run at every point (name, hit number).
pub type PointHook = Arc<dyn Fn(&str, u64) + Send + Sync>;

/// The hook of the tests: counts every point, and can kill (return `Err`) at
/// the Nth hit of one name.
#[derive(Default)]
pub struct TestPoints {
    pub hits: Mutex<BTreeMap<String, u64>>,
    kill: Mutex<Option<(String, u64)>>,
    /// Called with the name and the hit number before the kill is judged (a
    /// test moves a clock or changes the volume at a point).
    hook: Mutex<Option<PointHook>>,
    pub killed: AtomicBool,
}

impl TestPoints {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn kill_at(&self, name: &str, nth: u64) {
        *lock(&self.kill) = Some((name.to_owned(), nth));
        self.killed.store(false, Ordering::SeqCst);
    }
    pub fn disarm(&self) {
        *lock(&self.kill) = None;
    }
    /// Runs `f(name, nth)` at every point from now on (`None` removes it).
    pub fn set_hook(&self, f: Option<PointHook>) {
        *lock(&self.hook) = f;
    }
    pub fn count(&self, name: &str) -> u64 {
        lock(&self.hits).get(name).copied().unwrap_or(0)
    }
}

impl AddPoints for TestPoints {
    fn hit(&self, name: &'static str) -> Result<()> {
        let n = {
            let mut h = lock(&self.hits);
            let e = h.entry(name.to_owned()).or_insert(0);
            *e += 1;
            *e
        };
        let hook = lock(&self.hook).clone();
        if let Some(f) = hook {
            f(name, n);
        }
        if let Some((kn, nth)) = lock(&self.kill).clone() {
            if kn == name && n == nth {
                self.killed.store(true, Ordering::SeqCst);
                return Err(Error::Closed);
            }
        }
        Ok(())
    }
}

/// What the next `store` of a [`FlakyIntents`] does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StoreFate {
    /// Succeeds (lets one store through in a script).
    Pass,
    /// Fails and writes nothing.
    FailBefore,
    /// Writes (the rename happened) and then fails (the directory `fsync`).
    FailAfter,
}

/// An intent store over the in-memory one that fails on a script: each
/// `store` takes the next fate (`Ok` once the script is empty), `load` fails
/// while `fail_loads` is set.
pub struct FlakyIntents {
    pub inner: Arc<MemIntentStore>,
    script: Mutex<std::collections::VecDeque<StoreFate>>,
    pub fail_loads: AtomicBool,
    /// Stores that were attempted.
    pub stores: std::sync::atomic::AtomicU32,
}

impl FlakyIntents {
    pub fn new(inner: Arc<MemIntentStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            script: Mutex::new(std::collections::VecDeque::new()),
            fail_loads: AtomicBool::new(false),
            stores: std::sync::atomic::AtomicU32::new(0),
        })
    }

    /// The next stores fail in this order.
    pub fn script(&self, fates: &[StoreFate]) {
        lock(&self.script).extend(fates.iter().copied());
    }
}

impl IntentStore for FlakyIntents {
    fn load(&self) -> std::result::Result<Option<Intent>, IntentError> {
        if self.fail_loads.load(Ordering::SeqCst) {
            return Err(IntentError::Io(std::io::Error::other(
                "a scripted read failure",
            )));
        }
        self.inner.load()
    }

    fn store(&self, intent: &Intent) -> std::result::Result<(), IntentError> {
        self.stores.fetch_add(1, Ordering::SeqCst);
        let fate = lock(&self.script).pop_front();
        match fate {
            None | Some(StoreFate::Pass) => self.inner.store(intent),
            Some(StoreFate::FailBefore) => Err(IntentError::Io(std::io::Error::other(
                "a scripted write failure",
            ))),
            Some(StoreFate::FailAfter) => {
                self.inner.store(intent)?;
                Err(IntentError::Io(std::io::Error::other(
                    "a scripted failure after the rename",
                )))
            }
        }
    }

    fn clear(&self) -> std::result::Result<(), IntentError> {
        self.inner.clear()
    }
}

/// A doctor that answers a fixed verdict (or fails to run).
pub struct FixedProbe(pub std::result::Result<Verdict, &'static str>);

impl AuthorityProbe for FixedProbe {
    fn verdict(&self) -> Result<Verdict> {
        self.0.map_err(|why| Error::Refused { why })
    }
}

/// The local volume of one test.
pub struct Rig {
    pub mode: CryptoMode,
    /// Every commit the builder made (the local store holds a prefix of it).
    pub items: Vec<Item>,
    pub vol: Vol,
    pub tmp: tempfile::TempDir,
    pub dir: Arc<TestDir>,
    pub intents: Arc<MemIntentStore>,
    pub points: Arc<TestPoints>,
    pub descriptor: Vec<u8>,
    pub keyring: Vec<u8>,
}

impl Rig {
    /// A local-only volume: genesis and `fulls` FULL commits at epoch 0, a
    /// keyring with a key-file slot and a passphrase slot (none for `plain`).
    pub fn new(mode: CryptoMode, fulls: u64) -> Self {
        Self::with_chain(mode, |b| b.fulls(fulls, 0))
    }

    /// A volume whose chain is genesis plus what `build` appends.
    pub fn with_chain(mode: CryptoMode, build: impl FnOnce(&mut Builder<'_>)) -> Self {
        Self::with_chain_local(mode, u64::MAX, build)
    }

    /// As [`with_chain`](Self::with_chain), but the local store holds the
    /// commits up to `local_upto` only; the rest are in `items` (for a bucket).
    pub fn with_chain_local(
        mode: CryptoMode,
        local_upto: u64,
        build: impl FnOnce(&mut Builder<'_>),
    ) -> Self {
        let vol = Vol::new(mode, FAMILY_SEED);
        let mut b = Builder::new(vol.codec());
        build(&mut b);
        let descriptor = descriptor_bytes(mode);
        let store = MemStore::with_config(MemStoreConfig {
            uuid: volume_uuid(),
            volume_bytes: descriptor.clone(),
            mode,
            ..MemStoreConfig::default()
        });
        for (seq, item) in b.items.iter().enumerate() {
            let seq = u64::try_from(seq).expect("small");
            if seq > local_upto {
                break;
            }
            lunix_iface::store::CommitStore::put(&store, CommitSeq(seq), &item.bytes)
                .expect("commit");
        }
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join(volume_uuid().to_string());
        std::fs::create_dir_all(&path).expect("volume dir");
        let keyring = keyring_bytes(mode, true, 9);
        if mode != CryptoMode::Plain {
            let kr = tmp
                .path()
                .join(paths::keyring(&FamilyId([FAMILY_SEED; 16])));
            std::fs::create_dir_all(kr.parent().expect("parent")).expect("families dir");
            std::fs::write(&kr, &keyring).expect("keyring");
        }
        Self {
            mode,
            items: b.items.clone(),
            vol,
            tmp,
            dir: Arc::new(TestDir { inner: store, path }),
            intents: Arc::new(MemIntentStore::new()),
            points: TestPoints::new(),
            descriptor,
            keyring,
        }
    }

    pub fn ports(&self) -> Ports {
        Ports {
            dir: self.dir.clone(),
            commits: Arc::new(self.dir.inner.clone()),
            codec: self.vol.crypto.meta().clone(),
            intents: self.intents.clone() as Arc<dyn IntentStore>,
            points: self.points.clone(),
        }
    }

    /// The default request: `s3-main` at `s3://bucket/vol`, a 1 GiB cap, the
    /// plain acknowledgement given when the volume is plain.
    pub fn config(&self) -> AddConfig {
        let mut c = AddConfig::new("s3-main", "s3://bucket/vol", 1 << 30);
        c.ack_plain = self.mode == CryptoMode::Plain;
        c
    }

    pub fn volume_hash(&self) -> [u8; 32] {
        *blake3::hash(&self.descriptor).as_bytes()
    }

    /// Replaces the local keyring file.
    pub fn write_keyring(&self, bytes: &[u8]) {
        let kr = self
            .tmp
            .path()
            .join(paths::keyring(&FamilyId([FAMILY_SEED; 16])));
        std::fs::create_dir_all(kr.parent().expect("parent")).expect("dir");
        std::fs::write(kr, bytes).expect("keyring");
    }
}

/// A space gate that is open (and one the test can move out of `Open`).
pub fn open_space() -> Arc<MemSpace> {
    MemSpace::new(
        MemSpaceConfig::new(1 << 30),
        Arc::new(ManualClock::new(TimeMs(0))),
    )
}

pub fn all_modes() -> [CryptoMode; 3] {
    MODES
}

/// The newest commit of the local chain as a `Commit`.
pub fn local_commit(rig: &Rig, seq: u64) -> Commit {
    let bytes =
        lunix_iface::store::CommitStore::get(&rig.dir.inner, CommitSeq(seq)).expect("commit");
    rig.vol
        .codec()
        .open_commit(CommitSeq(seq), &bytes)
        .expect("opens")
}

/// An object id for tests that need one.
pub fn obj(raw: u64) -> ObjId {
    ObjId::from_raw(raw).expect("id")
}

/// Local objects that do not exist: the tests of steps 0 to 3 copy nothing.
pub struct NoLocal;

impl LocalObjects for NoLocal {
    fn len(&self, _obj: ObjRef) -> Result<u64> {
        Err(Error::NotFound {
            what: "local object",
        })
    }
    fn open(&self, _obj: ObjRef) -> Result<Local> {
        Err(Error::NotFound {
            what: "local object",
        })
    }
}

/// A volume with nothing live.
pub struct NoLive;

impl LiveSetSource for NoLive {
    fn live_set(&self, _with_pins: bool) -> Result<LiveSet> {
        Ok(LiveSet::default())
    }
}

/// An audit log that keeps nothing.
pub struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _event: &AuditEvent) -> Result<()> {
        Ok(())
    }
}

impl Rig {
    /// The deps of a session whose bucket is `backend` (the data lanes and, as
    /// these tests never take a lease, the lease backend), with the given
    /// doctor and gate.
    pub fn deps_with(
        &self,
        backend: &Backend,
        probe: Arc<dyn AuthorityProbe>,
        space: Arc<MemSpace>,
    ) -> AddDeps {
        AddDeps {
            ports: self.ports(),
            probe,
            space,
            lease: LeaseDeps {
                lease: backend.clone(),
                data: backend.clone(),
                codec: self.vol.crypto.meta().clone(),
                clock: Arc::new(ManualClock::new(TimeMs(0))),
                owner: Owner {
                    host: "a".to_owned(),
                    cluster: String::new(),
                },
                config: LeaseConfig::default(),
                own: Arc::new(MemLeaseOwn::new()),
                audit: Arc::new(NullAudit),
            },
            holds: self.holds(),
            pins: Arc::new(SwitchPins::new(Arc::new(PinUnion::default()))),
            local: Arc::new(NoLocal),
            live: Arc::new(NoLive),
            flip: None,
            eviction: Arc::new(lunix_sync::backendadd::NoEviction),
        }
    }

    /// The copy's holds over the rig's commits, from the window the intent
    /// holds (inert for none), as the stack builds them at open.
    pub fn holds(&self) -> Arc<HoldPins> {
        // An unreadable intent is the session's to refuse (`open`); the holds of
        // a bench that has none read as inert.
        let lo = match self.intents.load() {
            Ok(Some(i)) => match i.phase() {
                lunix_sync::backendadd::Phase::Copying { window_lo } => window_lo,
                lunix_sync::backendadd::Phase::Barrier(m) => m.window_lo,
                _ => u64::MAX,
            },
            Ok(None) | Err(_) => u64::MAX,
        };
        Arc::new(HoldPins::new(
            Arc::new(self.dir.inner.clone()),
            self.vol.crypto.meta().clone(),
            lo,
        ))
    }

    /// A session with the passing doctor and an open gate.
    pub fn session(&self, backend: &Backend) -> BackendAdd {
        BackendAdd::open(
            self.config(),
            self.deps_with(
                backend,
                Arc::new(FixedProbe(Ok(Verdict::Authority))),
                open_space(),
            ),
        )
        .expect("open the session")
    }
}
