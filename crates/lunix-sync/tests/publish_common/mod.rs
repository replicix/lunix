//! Fixtures of the M7 publish tests: a world of one volume (three crypto
//! modes, both chunk sizes) with a bucket on the fault store, a local chain
//! that is a `FakeEngine`'s, sealed local objects in memory, a manual clock
//! that a pump thread moves while a publisher thread sleeps on it, the
//! `FeedEngine` that makes real sealed FULLs and calls the observer as C6
//! would, the op-log order checker, and the hook that kills the publisher at
//! a named point.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_crypto::{Root, VolumeCrypto};
use lunix_format::commit::{Commit, CommitKind, CommonHeader, Full, MapRoot};
use lunix_format::keyring::RootKind;
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{
    CommitSeq, CryptoMode, DekGen, Epoch, FamilyId, IdLen, ObjId, Profile, TimeMs, WriteSeq,
};
use lunix_iface::clock::ManualClock;
use lunix_iface::store::{CommitInfo, CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, CommitPublished, ControlCommits};
use lunix_iface::{Error, Result};
use lunix_s3fault::{Calls, Fault, Latency, OpKind, OpRecord, PartitionMode, Select};
use lunix_sync::chain::{
    ClaimError, Claimed, EpochClaim, NoPoints as NoClaimPoints, ReconciledTip,
};
use lunix_sync::lease::{AcquireMode, Authority, LeaseConfig};
use lunix_sync::publish::SyncHintStore;
use lunix_sync::publish::{
    AdmittedBytes, Drained, Local, LocalObjects, MemSyncHint, ObjRef, PublishConfig, PublishDeps,
    PublishError, PublishPoints, Publisher,
};
use lunix_testkit::{MemStore, MemStoreConfig};

use crate::chain_common::{volume_uuid, Builder, Env, FakeEngine, Vol};
use crate::lease_common::{floor, Host, Rig, BASE_WALL};

#[allow(unused_imports)]
pub use crate::chain_common::MODES;

pub const CHUNKS: [u32; 2] = [16_384, 65_536];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A volume's keys at one chunk size.
pub fn vol_with_chunk(mode: CryptoMode, seed: u8, chunk: u32) -> Vol {
    let desc = VolumeDescriptor {
        crypto_mode: mode,
        profile: Profile::Default,
        block_size: 4096,
        chunk_size: chunk,
        map_fanout: 512,
        id_len: IdLen::ThirtyTwo,
        codec_policy: CodecPolicy::Auto,
        codec_level: 1,
        volume_uuid: volume_uuid(),
        family_id: FamilyId([seed; 16]),
        kmk_fingerprint: [0; 16],
        created_at: TimeMs(1_794_441_600_000),
        lineage: Vec::new(),
        mac: [0; 32],
    };
    let mut root_bytes = [0u8; 32];
    for (i, b) in root_bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(u8::try_from(i).expect("small").wrapping_mul(13)) ^ 0xa5;
    }
    let root = match mode {
        CryptoMode::Plain => None,
        CryptoMode::Integrity => Some(Root::from_bytes(RootKind::Ik, &root_bytes)),
        CryptoMode::Encrypted => Some(Root::from_bytes(RootKind::Kmk, &root_bytes)),
    };
    Vol {
        mode,
        crypto: VolumeCrypto::new(&desc, root, DekGen(0)).expect("volume keys"),
    }
}

/// Sealed local objects in memory; shared across a restart.
#[derive(Default)]
pub struct MemObjects {
    objs: Mutex<HashMap<ObjRef, Vec<u8>>>,
    pub opens: AtomicU64,
}

impl MemObjects {
    pub fn put(&self, o: ObjRef, bytes: Vec<u8>) {
        lock(&self.objs).insert(o, bytes);
    }
    pub fn remove(&self, o: ObjRef) -> bool {
        lock(&self.objs).remove(&o).is_some()
    }
    pub fn bytes(&self, o: ObjRef) -> Option<Vec<u8>> {
        lock(&self.objs).get(&o).cloned()
    }
    pub fn contains(&self, o: ObjRef) -> bool {
        lock(&self.objs).contains_key(&o)
    }
}

impl LocalObjects for MemObjects {
    fn len(&self, obj: ObjRef) -> Result<u64> {
        lock(&self.objs)
            .get(&obj)
            .map(|b| b.len() as u64)
            .ok_or(Error::NotFound {
                what: "local object",
            })
    }
    fn open(&self, obj: ObjRef) -> Result<Local> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        lock(&self.objs)
            .get(&obj)
            .map(|b| Local::Bytes(bytes::Bytes::copy_from_slice(b)))
            .ok_or(Error::NotFound {
                what: "local object",
            })
    }
}

/// The admission counter of one attach.
#[derive(Default)]
pub struct Admitted(pub AtomicU64);

impl AdmittedBytes for Admitted {
    fn admitted(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// The local commit store over a `FakeEngine`'s chain.
pub struct FeedCommits(pub Arc<FakeEngine<'static>>);

impl CommitStore for FeedCommits {
    fn put(&self, seq: CommitSeq, object: &[u8]) -> Result<()> {
        self.0.push_local(seq.0, object);
        Ok(())
    }
    fn get(&self, seq: CommitSeq) -> Result<Vec<u8>> {
        self.0
            .local_get(seq.0)
            .ok_or(Error::NotFound { what: "commit" })
    }
    fn list(&self) -> Result<Vec<CommitInfo>> {
        let tip = self.0.local_tip();
        Ok((0..=tip)
            .filter_map(|s| {
                self.0.local_get(s).map(|b| CommitInfo {
                    seq: CommitSeq(s),
                    size_bytes: b.len() as u64,
                })
            })
            .collect())
    }
    fn tip(&self) -> Result<Option<CommitSeq>> {
        Ok(Some(CommitSeq(self.0.local_tip())))
    }
    fn delete(&self, _seq: CommitSeq, _chain_floor: CommitSeq) -> Result<u64> {
        Err(Error::Refused {
            why: "the feed never deletes",
        })
    }
    fn set_aside(&self, _seq: CommitSeq) -> Result<()> {
        Err(Error::Unsupported { what: "set_aside" })
    }
}

pub type Probe = Arc<dyn Fn(&str) + Send + Sync>;

/// The hook: counts every point, can kill at the Nth hit of one name, and
/// runs an invariant probe at every hit.
#[derive(Default)]
pub struct Points {
    pub hits: Mutex<BTreeMap<String, u64>>,
    kill: Mutex<Option<(String, u64)>>,
    pub killed: AtomicBool,
    panic_at: Mutex<Option<String>>,
    probe: Mutex<Option<Probe>>,
}

impl Points {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    /// The thread that reaches `name` panics (the panic guard's test).
    pub fn panic_at(&self, name: &str) {
        *lock(&self.panic_at) = Some(name.to_owned());
    }
    pub fn kill_at(&self, name: &str, nth: u64) {
        *lock(&self.kill) = Some((name.to_owned(), nth));
    }
    pub fn probe(&self, f: Probe) {
        *lock(&self.probe) = Some(f);
    }
    pub fn count(&self, name: &str) -> u64 {
        lock(&self.hits).get(name).copied().unwrap_or(0)
    }
}

impl PublishPoints for Points {
    fn hit(&self, name: &'static str) -> Result<()> {
        let n = {
            let mut h = lock(&self.hits);
            let e = h.entry(name.to_owned()).or_insert(0);
            *e += 1;
            *e
        };
        if lock(&self.panic_at).as_deref() == Some(name) {
            panic!("the test makes this thread panic at {name}");
        }
        let probe = lock(&self.probe).clone();
        if let Some(p) = probe {
            p(name);
        }
        let k = lock(&self.kill).clone();
        if let Some((kn, nth)) = k {
            if kn == name && n == nth {
                self.killed.store(true, Ordering::SeqCst);
                return Err(Error::Closed);
            }
        }
        Ok(())
    }
}

/// Moves the manual clock while a thread sleeps on it (backoff, fence waits).
pub struct Pump {
    stop: Arc<AtomicBool>,
    t: Option<JoinHandle<()>>,
}

impl Pump {
    pub fn start(clock: Arc<ManualClock>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                if clock.sleepers() > 0 {
                    clock.advance(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_micros(300));
            }
        });
        Self { stop, t: Some(t) }
    }
}

impl Pump {
    /// Virtual time follows real time (1 ms per ms): for the tests that
    /// measure rates.
    pub fn realtime(clock: Arc<ManualClock>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                clock.advance(Duration::from_millis(1));
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self { stop, t: Some(t) }
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.t.take() {
            let _ = t.join();
        }
    }
}

/// The invariant probe and what it saw.
pub struct Inv {
    pub bad: Arc<Mutex<Vec<String>>>,
    pub evals: Arc<AtomicU64>,
    pub run: Probe,
}

impl Inv {
    /// Fails when a violation was recorded or the probe never evaluated.
    pub fn assert_clean(&self, what: &str) {
        let bad = lock(&self.bad).clone();
        assert!(bad.is_empty(), "{what}: {bad:?}");
        assert!(
            self.evals.load(Ordering::SeqCst) > 0,
            "{what}: the probe never evaluated"
        );
    }
}

/// What one `feed` makes.
#[derive(Clone, Copy, Debug)]
pub struct Feed {
    pub segs: usize,
    pub packs: usize,
    pub new_run: bool,
    /// Journal bytes admitted by this cut.
    pub admit: u64,
    /// Size of each segment; 0 = a few chunks.
    pub seg_bytes: usize,
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            segs: 1,
            packs: 1,
            new_run: true,
            admit: 1 << 20,
            seg_bytes: 0,
        }
    }
}

/// One volume, its bucket and its local side.
pub struct World {
    pub rig: &'static Rig,
    pub chunk: u32,
    pub host: Host,
    pub gen: u32,
    pub objs: Arc<MemObjects>,
    pub store: MemStore,
    pub hint: Arc<MemSyncHint>,
    pub adm: Arc<Admitted>,
    pub points: Arc<Points>,
    pub eng: Arc<FakeEngine<'static>>,
    pub auth: Option<Authority>,
    pub publisher: Option<Publisher>,
    pub cur_epoch: u64,
    pub counter: AtomicU64,
    pub manifest: Mutex<Vec<ObjId>>,
    pub pump: Option<Pump>,
    pub unsynced_max: u64,
    /// No pump thread: the test moves the clock itself.
    pub manual_time: bool,
    /// Bytes of objects the workers may hold (default 32 MiB) and their number.
    pub budget: u64,
    pub workers: usize,
    /// Lease constants (default: the real ones).
    pub lease_cfg: LeaseConfig,
    /// This daemon's clock (default: the rig's, shared).
    pub clock: Arc<ManualClock>,
    /// A restart (`open` after the first) moves the clock past the old lease.
    pub restart_gap: bool,
    /// How the lease is taken (`Steal` for the F6 scenario).
    pub acquire_mode: AcquireMode,
    /// Held while a commit is in the local store but not yet reported (the
    /// window C6 leaves under the coordinator mutex); the invariant probe skips it.
    pub feeding: Arc<Mutex<()>>,
}

impl World {
    /// A bucket holding genesis and three FULLs at epoch 1, a local chain equal
    /// to it, nothing attached.
    pub fn new(mode: CryptoMode, chunk: u32) -> Self {
        let vol = vol_with_chunk(mode, 31, chunk);
        let rig: &'static Rig = Box::leak(Box::new(Rig {
            vol,
            env: Env::new(),
            clock: Arc::new(ManualClock::new(TimeMs(BASE_WALL))),
        }));
        Self::with_rig(rig, chunk)
    }

    pub fn with_rig(rig: &'static Rig, chunk: u32) -> Self {
        let mut b = Builder::new(rig.vol.codec());
        b.fulls(3, 1);
        rig.env.seed_all(&b);
        let eng = Arc::new(FakeEngine::with_local(rig.vol.codec(), &b, 3, 1));
        let store = MemStore::with_config(MemStoreConfig {
            uuid: volume_uuid(),
            ..MemStoreConfig::default()
        });
        Self::with_rig_parts(rig, chunk, eng, store, rig.host("h0"))
    }

    fn with_rig_parts(
        rig: &'static Rig,
        chunk: u32,
        eng: Arc<FakeEngine<'static>>,
        store: MemStore,
        host: Host,
    ) -> Self {
        Self {
            rig,
            chunk,
            host,
            gen: 0,
            objs: Arc::new(MemObjects::default()),
            store,
            hint: Arc::new(MemSyncHint::new()),
            adm: Arc::new(Admitted::default()),
            points: Points::new(),
            eng,
            auth: None,
            publisher: None,
            cur_epoch: 1,
            counter: AtomicU64::new(1),
            manifest: Mutex::new(Vec::new()),
            pump: None,
            unsynced_max: 0,
            manual_time: false,
            budget: 32 << 20,
            workers: 4,
            lease_cfg: LeaseConfig::default(),
            clock: rig.clock.clone(),
            restart_gap: true,
            acquire_mode: AcquireMode::Normal,
            feeding: Arc::new(Mutex::new(())),
        }
    }

    /// A bucket holding only genesis (the model's slot `i` is real slot `i + 1`),
    /// a local chain equal to it.
    pub fn genesis_only(mode: CryptoMode, chunk: u32) -> Self {
        let vol = vol_with_chunk(mode, 31, chunk);
        let rig: &'static Rig = Box::leak(Box::new(Rig {
            vol,
            env: Env::new(),
            clock: Arc::new(ManualClock::new(TimeMs(BASE_WALL))),
        }));
        let b = Builder::new(rig.vol.codec());
        rig.env.seed_all(&b);
        Self::around(rig, chunk, &b, "h0")
    }

    /// Another daemon on the same bucket: its local chain is a copy of the
    /// bucket's (as reconcile (e) leaves a stale host).
    pub fn joined(other: &World, name: &str) -> Self {
        let b = Builder::new(other.rig.vol.codec());
        let mut w = Self::around(other.rig, other.chunk, &b, name);
        for s in 0..=other.bucket_tip() {
            w.eng
                .push_local(s, &other.rig.env.stored(s).expect("bucket commit"));
        }
        w.gen = 0;
        w
    }

    fn around(rig: &'static Rig, chunk: u32, b: &Builder<'_>, host: &str) -> Self {
        let eng = Arc::new(FakeEngine::with_local(rig.vol.codec(), b, 0, 0));
        let store = MemStore::with_config(MemStoreConfig {
            uuid: volume_uuid(),
            ..MemStoreConfig::default()
        });
        let mut w = Self::with_rig_parts(rig, chunk, eng, store, rig.host(host));
        w.cur_epoch = 0;
        w
    }

    pub fn codec(&self) -> &'static dyn lunix_iface::crypto::CommitCodec {
        self.rig.vol.codec()
    }

    /// The bucket tip (probing `commits/`).
    pub fn bucket_tip(&self) -> u64 {
        let mut s = 0u64;
        while self.rig.env.stored(s).is_some() {
            s += 1;
        }
        s.saturating_sub(1)
    }

    /// Acquires the lease (a fresh host handle), makes the local engine of
    /// this attach and opens the publisher. Nothing is sent yet.
    pub fn open(&mut self) {
        if !self.manual_time {
            self.pump
                .get_or_insert_with(|| Pump::start(self.clock.clone()));
        }
        let tip_epoch = {
            let bucket_tip = self.bucket_tip();
            let b = self.rig.env.stored(bucket_tip).expect("bucket tip");
            self.codec()
                .open_commit(CommitSeq(bucket_tip), &b)
                .expect("opens")
                .common()
                .epoch
                .0
        };
        if self.gen > 0 {
            if self.restart_gap {
                self.clock.advance(Duration::from_secs(200));
            }
            self.host = self.rig.host(&format!("h{}", self.gen));
        }
        self.gen += 1;
        let auth = self
            .rig
            .acquirer_on(&self.host, self.lease_cfg, self.clock.clone())
            .acquire(
                floor(tip_epoch, 0),
                self.acquire_mode,
                self.host.own.clone(),
                &self.host.audit,
            )
            .expect("acquire");
        self.eng = Arc::new(self.eng.restart(auth.epoch().0));
        self.adm = Arc::new(Admitted::default());
        self.points = Points::new();
        self.auth = Some(auth.clone());
        let deps = PublishDeps {
            backend: self.host.backend.clone(),
            auth,
            clock: self.clock.clone(),
            commits: Arc::new(FeedCommits(self.eng.clone())),
            codec: self.rig.vol.crypto.meta().clone(),
            dir: Arc::new(self.store.clone()),
            gc: Arc::new(self.store.clone()),
            local: self.objs.clone(),
            admitted: self.adm.clone(),
            hint: self.hint.clone(),
            points: self.points.clone(),
        };
        let cfg = PublishConfig {
            unsynced_max: self.unsynced_max,
            inflight_budget: self.budget,
            workers: self.workers,
        };
        self.publisher = Some(Publisher::open(deps, cfg).expect("open the publisher"));
    }

    pub fn publisher(&self) -> &Publisher {
        self.publisher.as_ref().expect("opened")
    }

    pub fn auth(&self) -> &Authority {
        self.auth.as_ref().expect("opened")
    }

    pub fn epoch(&self) -> u64 {
        self.auth().epoch().0
    }

    /// The reconciled tip at `seq` of the local chain.
    pub fn tip_at(&self, seq: u64) -> ReconciledTip {
        let bytes = self.eng.local_get(seq).expect("local commit");
        let c = self
            .codec()
            .open_commit(CommitSeq(seq), &bytes)
            .expect("opens");
        ReconciledTip::new(
            CommitSeq(seq),
            *c.common(),
            self.codec().object_hash(&bytes),
        )
    }

    pub fn begin(&self, base: u64) -> std::result::Result<(), PublishError> {
        self.publisher().begin(&self.tip_at(base), 0)
    }

    pub fn drain(&self, target: u64) -> std::result::Result<Drained, PublishError> {
        self.publisher()
            .drain(CommitSeq(target), Duration::from_secs(3600))
    }

    /// The EPOCH claim at the local tip (after the backlog is drained).
    pub fn claim(&self) -> std::result::Result<Claimed, ClaimError> {
        let hold = self.eng.hold().expect("hold");
        let mut c = EpochClaim::new(
            self.eng.as_ref(),
            &self.host.backend,
            self.codec(),
            &NoClaimPoints,
            volume_uuid(),
            self.auth().epoch(),
        );
        c.claim(&hold, &self.eng.tip())
    }

    /// Claim, confirm the authority and the publisher: `Live`.
    pub fn go_live(&self) -> Claimed {
        let claimed = self.claim().expect("claim");
        self.auth().confirm(claimed.token()).expect("confirm");
        self.publisher()
            .confirm(claimed.token())
            .expect("publisher confirm");
        claimed
    }

    /// The whole attach for a world whose local chain equals the bucket's:
    /// open, begin at the bucket tip, drain the backlog, claim, confirm.
    pub fn attach_live(&mut self) -> Claimed {
        self.open();
        let k = self.bucket_tip();
        self.begin(k).expect("begin");
        let tip = self.eng.local_tip();
        assert_eq!(
            self.drain(tip).expect("drain"),
            Drained::Done,
            "the backlog drains"
        );
        self.go_live()
    }

    /// A real sealed FULL at the next slot with its objects, reported to the
    /// observer as C6 does (when a publisher is open).
    pub fn feed(&self, f: Feed) -> CommitSeq {
        self.feed_as(self.cur_epoch_now(), f, self.publisher.is_some())
    }

    pub fn cur_epoch_now(&self) -> u64 {
        match &self.auth {
            Some(a) => a.epoch().0,
            None => self.cur_epoch,
        }
    }

    pub fn feed_as(&self, epoch: u64, f: Feed, notify: bool) -> CommitSeq {
        let _feeding = lock(&self.feeding);
        let tip = self.eng.local_tip();
        let seq = tip + 1;
        let parent = self.eng.local_get(tip).expect("tip");
        let mut segs = Vec::new();
        let mut packs = Vec::new();
        let mut object_bytes = 0u64;
        let mut mk = |kind: u8| -> ObjId {
            let c = self.counter.fetch_add(1, Ordering::SeqCst);
            let id = ObjId::new(epoch, c).expect("object id");
            let mut len = (self.chunk as usize) * (1 + (c as usize % 3)) + 100 + kind as usize;
            if kind == 0 && f.seg_bytes > 0 {
                len = f.seg_bytes;
            }
            let mut body = vec![0u8; len];
            let mut x = c.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            for b in &mut body {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = (x & 0xff) as u8;
            }
            object_bytes += len as u64;
            let r = match kind {
                0 => ObjRef::Segment(id),
                1 => ObjRef::MapPack(id),
                _ => ObjRef::IndexRun(id),
            };
            self.objs.put(r, body);
            id
        };
        for _ in 0..f.segs {
            segs.push(mk(0));
        }
        for _ in 0..f.packs {
            packs.push(mk(1));
        }
        let index_packs: Vec<ObjId> = {
            let mut m = lock(&self.manifest).clone();
            m.sort();
            m
        };
        if f.new_run {
            let id = mk(2);
            lock(&self.manifest).push(id);
        }
        self.adm.0.fetch_add(f.admit, Ordering::SeqCst);
        let parent_c = self
            .codec()
            .open_commit(CommitSeq(tip), &parent)
            .expect("parent opens");
        let full = Full {
            common: CommonHeader {
                kind: CommitKind::Full,
                commit_seq: CommitSeq(seq),
                epoch: Epoch(epoch),
                parent_hash: self.codec().object_hash(&parent),
                created_at: TimeMs(parent_c.common().created_at.0 + 1000),
            },
            cut_seq: WriteSeq(seq * 10),
            size: 1 << 30,
            chain_floor: CommitSeq(0),
            map_root: MapRoot::empty([9; 32]),
            heat: None,
            map_packs: packs.clone(),
            new_segments: segs.clone(),
            index_packs,
        };
        let created_at = full.common.created_at;
        let sealed = self.codec().seal_commit(&Commit::Full(full)).expect("seal");
        self.eng.push_local(seq, &sealed.bytes);
        if notify {
            if let Some(p) = &self.publisher {
                p.observer().committed(&CommitPublished {
                    commit_seq: CommitSeq(seq),
                    cut_seq: WriteSeq(seq * 10),
                    epoch: Epoch(epoch),
                    created_at,
                    new_segments: segs,
                    map_packs: packs,
                    index_runs: Vec::new(),
                    commit_bytes: sealed.bytes.len() as u64,
                    object_bytes,
                    bytes_admitted: self.adm.0.load(Ordering::SeqCst),
                });
            }
        }
        CommitSeq(seq)
    }

    /// A FULL, child of the bucket's commit `parent`, made by nobody's local
    /// chain: a stolen claimant's late commit or a rival's.
    pub fn stage_foreign_full(&self, parent: u64, epoch: u64) -> Vec<u8> {
        let pb = self.rig.env.stored(parent).expect("parent on the bucket");
        let pc = self
            .codec()
            .open_commit(CommitSeq(parent), &pb)
            .expect("opens");
        let full = Full {
            common: CommonHeader {
                kind: CommitKind::Full,
                commit_seq: CommitSeq(parent + 1),
                epoch: Epoch(epoch),
                parent_hash: self.codec().object_hash(&pb),
                created_at: TimeMs(pc.common().created_at.0 + 7),
            },
            cut_seq: WriteSeq(999_999),
            size: 1 << 30,
            chain_floor: CommitSeq(0),
            map_root: MapRoot::empty([9; 32]),
            heat: None,
            map_packs: Vec::new(),
            new_segments: Vec::new(),
            index_packs: Vec::new(),
        };
        self.codec()
            .seal_commit(&Commit::Full(full))
            .expect("seal")
            .bytes
    }

    /// Creates commit `seq` on the bucket through another daemon.
    pub fn plant(&self, seq: u64, bytes: &[u8]) {
        let (_h, b) = self.rig.env.other_backend("rival");
        Env::put_with(&b, seq, bytes);
    }

    /// Reports the local commit `seq` to the observer, as C6 does.
    pub fn report(&self, seq: u64) {
        let bytes = self.eng.local_get(seq).expect("local commit");
        let c = self
            .codec()
            .open_commit(CommitSeq(seq), &bytes)
            .expect("opens");
        let Commit::Full(f) = c else {
            panic!("report: not a FULL")
        };
        self.publisher().observer().committed(&CommitPublished {
            commit_seq: CommitSeq(seq),
            cut_seq: f.cut_seq,
            epoch: f.common.epoch,
            created_at: f.common.created_at,
            new_segments: f.new_segments,
            map_packs: f.map_packs,
            index_runs: Vec::new(),
            commit_bytes: bytes.len() as u64,
            object_bytes: 0,
            bytes_admitted: self.adm.0.load(Ordering::SeqCst),
        });
    }

    /// A FULL in the local chain that the observer has not been told about.
    pub fn stage(&self, f: Feed) -> CommitSeq {
        self.feed_as(self.cur_epoch_now(), f, false)
    }

    /// The S-6c and FZ6 invariants, installed as the probe of the hook: every
    /// local FULL above `base` that is not a pin root stands byte-equal on the
    /// bucket; the rollback floor and the hint name a commit the bucket holds
    /// with that hash. `Inv::run` evaluates them once, now.
    pub fn invariant_probe(&self, base: u64) -> Inv {
        let bad: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let evals = Arc::new(AtomicU64::new(0));
        let (bad2, evals2) = (bad.clone(), evals.clone());
        let pins = self.publisher().pins();
        let eng = self.eng.clone();
        let backend = self.rig.env.other_backend("probe").1;
        let feeding = self.feeding.clone();
        let store = self.store.clone();
        let hint = self.hint.clone();
        let codec = self.codec();
        let eval = Arc::new(move |at: &str, blocking: bool| {
            // A commit between the local write and its report is not yet a
            // pin root: skip while the feeder is inside that window.
            let _g = if blocking {
                lock(&feeding)
            } else {
                match feeding.try_lock() {
                    Ok(g) => g,
                    Err(_) => return,
                }
            };
            let on_bucket = |s: u64| {
                let key = backend
                    .volume_key(&lunix_format::paths::commit(CommitSeq(s)))
                    .expect("key");
                backend.get(&key, 1 << 22).ok().map(|g| g.body.to_vec())
            };
            let roots: HashSet<u64> = pins
                .roots()
                .expect("roots")
                .iter()
                .map(|r| r.commit_seq.0)
                .collect();
            for s in base + 1..=eng.local_tip() {
                let Some(local) = eng.local_get(s) else {
                    continue;
                };
                // Only FULLs are pinned; a control commit is not a root.
                if roots.contains(&s) {
                    continue;
                }
                if on_bucket(s).as_deref() != Some(local.as_slice()) {
                    lock(&bad2).push(format!(
                        "at {at}: local commit {s} is not pinned and not on the bucket"
                    ));
                }
            }
            // FZ6: the floor is raised only for a commit the bucket holds.
            if let Some(f) = store.rollback_floor().expect("floor") {
                if f.max_commit_seq.0 > base {
                    let ok = on_bucket(f.max_commit_seq.0)
                        .is_some_and(|b| codec.object_hash(&b) == f.tip_hash);
                    if !ok {
                        lock(&bad2).push(format!(
                            "at {at}: the floor {} is not a commit the bucket holds",
                            f.max_commit_seq.0
                        ));
                    }
                }
            }
            if let Some(h) = hint.load().expect("hint") {
                if h.tip.0 > base {
                    let ok =
                        on_bucket(h.tip.0).is_some_and(|b| codec.object_hash(&b) == h.tip_hash);
                    if !ok {
                        lock(&bad2).push(format!(
                            "at {at}: the hint tip {} is not a commit the bucket holds",
                            h.tip.0
                        ));
                    }
                }
            }
            evals2.fetch_add(1, Ordering::SeqCst);
        });
        let (hook, now) = (eval.clone(), eval);
        let (hook, now): (Probe, Probe) = (
            Arc::new(move |at: &str| hook(at, false)),
            Arc::new(move |at: &str| now(at, true)),
        );
        self.points.probe(hook);
        Inv {
            bad,
            evals,
            run: now,
        }
    }

    /// Waits until the publisher's authority tip reaches `seq` (bounded).
    pub fn wait_published(&self, seq: u64) {
        let start = std::time::Instant::now();
        loop {
            if self
                .publisher()
                .status()
                .authority_tip
                .is_some_and(|t| t.0 >= seq)
            {
                return;
            }
            let st = self.publisher().state();
            assert!(
                start.elapsed() < Duration::from_secs(60)
                    && !matches!(
                        st,
                        lunix_sync::publish::PublishState::Stopped(_)
                            | lunix_sync::publish::PublishState::Fenced
                            | lunix_sync::publish::PublishState::Dead
                    ),
                "publication of {seq} stuck: {st:?}, {:?}",
                self.publisher().status()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits for a state predicate (bounded).
    pub fn wait_state(&self, what: &str, f: impl Fn(&lunix_sync::publish::PublishState) -> bool) {
        let start = std::time::Instant::now();
        loop {
            let st = self.publisher().state();
            if f(&st) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{what}: still {st:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Stops the publisher (threads joined) and forgets the lease: a process
    /// that died. The bucket, the local chain and the local objects stay.
    pub fn crash(&mut self) {
        self.publisher.take();
        self.auth = None;
        let img = self.store.crash(7);
        self.store = MemStore::from_image(&img);
    }

    /// The bucket's commit `seq` equals the local one, byte for byte.
    pub fn assert_chains_equal(&self) {
        let tip = self.eng.local_tip();
        for s in 0..=tip {
            let local = self.eng.local_get(s).expect("local");
            assert_eq!(
                self.rig.env.stored(s).as_deref(),
                Some(local.as_slice()),
                "commit {s} on the bucket differs from the local one"
            );
        }
        assert!(
            self.rig.env.stored(tip + 1).is_none(),
            "the bucket holds a commit above the local tip"
        );
    }

    /// The relative keys of every object the local commit `seq` names.
    pub fn names(&self, seq: u64) -> Vec<String> {
        let Some(b) = self.eng.local_get(seq) else {
            return Vec::new();
        };
        match self.codec().open_commit(CommitSeq(seq), &b) {
            Ok(Commit::Full(f)) => f
                .new_segments
                .iter()
                .map(|&s| lunix_format::paths::segment(s))
                .chain(
                    f.map_packs
                        .iter()
                        .map(|&p| lunix_format::paths::map_pack(p)),
                )
                .chain(
                    f.index_packs
                        .iter()
                        .map(|&r| lunix_format::paths::index_run(r)),
                )
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The order check over the whole op log (every handle, every run).
    pub fn check_order(&self, pre: &HashSet<String>) {
        self.check_order_n(pre, 1);
    }

    /// As `check_order`, and fails when it looked at fewer than `min_commits`
    /// commit PUTs or at no named object (a checker that saw nothing proves
    /// nothing).
    pub fn check_order_n(&self, pre: &HashSet<String>, min_commits: usize) {
        let ops = self.rig.env.bucket.ops();
        match check_order(&ops, &|s| self.names(s), pre) {
            Err(e) => panic!("order violated: {e}\n{}", self.rig.env.bucket.ops_text()),
            Ok((commits, objects)) => {
                assert!(
                    commits >= min_commits && objects > 0,
                    "the order check saw {commits} commit PUTs and {objects} named objects (wanted >= {min_commits} and > 0)"
                );
            }
        }
    }

    /// The keys on the bucket now (relative to the volume root).
    pub fn bucket_keys(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        for prefix in ["commits/", "segments/", "map/", "index/", "gc/"] {
            let mut cursor: Option<String> = None;
            loop {
                let page = self
                    .rig
                    .env
                    .backend
                    .list(prefix, cursor.as_deref(), 1000)
                    .expect("list");
                out.extend(page.entries.iter().map(|e| e.key.clone()));
                match page.next {
                    Some(n) => cursor = Some(n),
                    None => break,
                }
            }
        }
        out
    }
}

/// The key relative to the volume root.
pub fn rel_of(key: &str) -> Option<String> {
    let rest = key.split_once("/lunix/v1/")?.1;
    let (_, rel) = rest.split_once('/')?;
    Some(rel.to_owned())
}

/// The op-log invariants of M7: every applied `commits/<n>` PUT comes after
/// an applied PUT of every object it names (or the object stood in the bucket
/// before the run), and applied commit PUTs ascend in slot, one per slot.
pub fn check_order(
    ops: &[OpRecord],
    names: &dyn Fn(u64) -> Vec<String>,
    pre: &HashSet<String>,
) -> std::result::Result<(usize, usize), String> {
    let mut applied: HashMap<String, u64> = HashMap::new();
    let mut named = 0usize;
    let mut commits: Vec<(u64, u64, String)> = Vec::new();
    let mut puts: Vec<&OpRecord> = ops
        .iter()
        .filter(|o| o.applied && matches!(o.kind, OpKind::Put | OpKind::MultipartComplete))
        .collect();
    puts.sort_by_key(|o| o.applied_seq);
    for o in puts {
        let (Some(seq), Some(rel)) = (o.applied_seq, rel_of(&o.key)) else {
            continue;
        };
        if let Some(n) = rel.strip_prefix("commits/") {
            let n = u64::from_str_radix(n, 16).map_err(|e| format!("{rel}: {e}"))?;
            commits.push((n, seq, rel));
        } else {
            applied.entry(rel).or_insert(seq);
        }
    }
    let mut last: Option<u64> = None;
    for (n, seq, rel) in &commits {
        if let Some(l) = last {
            if *n <= l {
                return Err(format!(
                    "{rel} applied after commit {l}: slots must ascend, once each"
                ));
            }
        }
        last = Some(*n);
        for obj in names(*n) {
            named += 1;
            let ok = pre.contains(&obj) || applied.get(&obj).is_some_and(|a| a < seq);
            if !ok {
                return Err(format!(
                    "{rel} (applied {seq}) names {obj}, which was not applied before it"
                ));
            }
        }
    }
    Ok((commits.len(), named))
}

/// A seeded generator of fault scripts on one handle.
pub fn script_faults(h: &lunix_s3fault::FaultyStore, seed: u64) {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let n_rules = 2 + next() % 5;
    for _ in 0..n_rules {
        let sel: Select = match next() % 4 {
            0 => Select::Kind(OpKind::Put),
            1 => Select::Kind(OpKind::Head),
            2 => Select::AnyGet,
            _ => Select::Any,
        };
        let pat = ["", "segments", "commits", "map", "index"][(next() % 5) as usize];
        let calls = match next() % 3 {
            0 => Calls::Nth(1 + (next() % 6) as usize),
            1 => Calls::First(1 + (next() % 3) as usize),
            _ => Calls::Nth(1 + (next() % 12) as usize),
        };
        let fault = match next() % 7 {
            0 => Fault::Status(500),
            1 => Fault::Status(503),
            2 => Fault::Timeout,
            3 => Fault::AppliedThen(500),
            4 => Fault::AppliedThenTimeout,
            5 => Fault::Latency(Latency::Fixed(Duration::from_millis(3))),
            _ if matches!(sel, Select::Kind(OpKind::Put)) => Fault::Status(409),
            _ => Fault::Status(500),
        };
        h.script(sel, pat, calls, fault);
    }
    if next() % 4 == 0 {
        let n = h.now();
        h.partition(n, n + Duration::from_millis(40), PartitionMode::Before);
    }
}

/// Reads a path of the lunix-sync sources for the scans.
pub fn src_dir(rel: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}
