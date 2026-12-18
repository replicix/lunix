//! Shared fixtures of the M5 chain tests: three crypto modes, a chain builder,
//! a bucket environment on the fault store, and a fake engine that implements
//! `ControlCommits` by the rules of its documentation.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::Bytes;
use lunix_crypto::{Root, VolumeCrypto};
use lunix_format::commit::{
    decode_object, Commit, CommitKind, CommonHeader, EpochCommit, Full, MapRoot, TransferCommit,
    TransferReason,
};
use lunix_format::keyring::RootKind;
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{
    CommitSeq, CryptoMode, DekGen, Epoch, FamilyId, IdLen, Profile, TimeMs, VolumeUuid,
};
use lunix_iface::chain::Link;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::sync::{ControlCommits, ControlHold, ControlKind, SealedControl};
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3::{Backend, BackendConfig, Created, Lane};
use lunix_s3fault::{Bucket, FaultyStore};
use lunix_sync::chain::{ClaimPoints, ReconciledTip, RemoteCommitStore};

pub const MODES: [CryptoMode; 3] = [
    CryptoMode::Encrypted,
    CryptoMode::Integrity,
    CryptoMode::Plain,
];

pub const VOLUME_HASH: [u8; 32] = [3; 32];
pub const PREFIX: &str = "chain-test";

pub fn volume_uuid() -> VolumeUuid {
    VolumeUuid([0x55; 16])
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A volume's keys in one crypto mode.
pub struct Vol {
    pub mode: CryptoMode,
    pub crypto: VolumeCrypto,
}

impl Vol {
    pub fn new(mode: CryptoMode, seed: u8) -> Self {
        let desc = VolumeDescriptor {
            crypto_mode: mode,
            profile: Profile::Default,
            block_size: 4096,
            chunk_size: 16_384,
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
        let crypto = VolumeCrypto::new(&desc, root, DekGen(0)).expect("volume keys");
        Self { mode, crypto }
    }

    pub fn codec(&self) -> &dyn CommitCodec {
        self.crypto.meta().as_ref()
    }
}

/// One built commit.
#[derive(Clone, Debug)]
pub struct Item {
    pub commit: Commit,
    pub bytes: Vec<u8>,
    pub hash: [u8; 32],
}

impl Item {
    pub fn seq(&self) -> CommitSeq {
        self.commit.common().commit_seq
    }

    pub fn link(&self) -> Link {
        Link {
            seq: self.seq(),
            common: *self.commit.common(),
            hash: self.hash,
        }
    }
}

/// Builds a valid chain, genesis first.
#[derive(Clone)]
pub struct Builder<'a> {
    pub codec: &'a dyn CommitCodec,
    pub items: Vec<Item>,
}

impl<'a> Builder<'a> {
    pub fn new(codec: &'a dyn CommitCodec) -> Self {
        let g = Commit::Full(Full::genesis(VOLUME_HASH, 1 << 30, [9; 32], TimeMs(1000)));
        let mut b = Self {
            codec,
            items: Vec::new(),
        };
        b.add(g);
        b
    }

    fn add(&mut self, commit: Commit) -> usize {
        let sealed = self.codec.seal_commit(&commit).expect("seal");
        self.items.push(Item {
            commit,
            bytes: sealed.bytes,
            hash: sealed.hash,
        });
        self.items.len() - 1
    }

    pub fn header(&self, kind: CommitKind, epoch: u64) -> CommonHeader {
        let parent = self.items.last().expect("genesis");
        let seq = u64::try_from(self.items.len()).expect("small");
        CommonHeader {
            kind,
            commit_seq: CommitSeq(seq),
            epoch: Epoch(epoch),
            parent_hash: parent.hash,
            created_at: TimeMs(1000 + seq),
        }
    }

    pub fn tip(&self) -> &Item {
        self.items.last().expect("genesis")
    }

    pub fn get(&self, seq: u64) -> &Item {
        &self.items[usize::try_from(seq).expect("small")]
    }

    pub fn full(&mut self, epoch: u64, chain_floor: u64) -> usize {
        let common = self.header(CommitKind::Full, epoch);
        let seq = common.commit_seq.0;
        self.add(Commit::Full(Full {
            common,
            cut_seq: lunix_format::WriteSeq(seq),
            size: 1 << 30,
            chain_floor: CommitSeq(chain_floor),
            map_root: MapRoot::empty([9; 32]),
            heat: None,
            map_packs: Vec::new(),
            new_segments: Vec::new(),
            index_packs: Vec::new(),
        }))
    }

    /// A FULL whose `cut_seq` differs by `salt`: a different commit at the same
    /// height and parent.
    pub fn full_salted(&mut self, epoch: u64, chain_floor: u64, salt: u64) -> usize {
        let common = self.header(CommitKind::Full, epoch);
        let seq = common.commit_seq.0;
        self.add(Commit::Full(Full {
            common,
            cut_seq: lunix_format::WriteSeq(seq + salt),
            size: 1 << 30,
            chain_floor: CommitSeq(chain_floor),
            map_root: MapRoot::empty([9; 32]),
            heat: None,
            map_packs: Vec::new(),
            new_segments: Vec::new(),
            index_packs: Vec::new(),
        }))
    }

    pub fn epoch(&mut self, epoch: u64) -> usize {
        let common = self.header(CommitKind::Epoch, epoch);
        self.add(Commit::Epoch(EpochCommit {
            common,
            claim_nonce: [0x5a; 16],
            authority: None,
        }))
    }

    pub fn transfer(&mut self, epoch: u64, to: &str) -> usize {
        let common = self.header(CommitKind::Transfer, epoch);
        self.add(Commit::Transfer(TransferCommit {
            common,
            config_version: 2,
            reason: TransferReason::Planned,
            to: to.to_owned(),
        }))
    }

    pub fn delta(&mut self, epoch: u64) -> usize {
        let common = self.header(CommitKind::Delta, epoch);
        let golden = decode_object(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../lunix-format/tests/golden/06-commit-delta.bin"
        )))
        .expect("golden delta")
        .commit;
        let Commit::Delta(mut d) = golden else {
            panic!("golden is a delta")
        };
        d.common = common;
        self.add(Commit::Delta(d))
    }

    pub fn config(&mut self, epoch: u64) -> usize {
        let common = self.header(CommitKind::Config, epoch);
        let golden = decode_object(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../lunix-format/tests/golden/06-commit-config.bin"
        )))
        .expect("golden config")
        .commit;
        let Commit::Config(mut c) = golden else {
            panic!("golden is a config")
        };
        c.common = common;
        self.add(Commit::Config(c))
    }

    /// Replaces nothing: a chain of `n` more FULL commits at `epoch`, floor 0.
    pub fn fulls(&mut self, n: u64, epoch: u64) {
        for _ in 0..n {
            self.full(epoch, 0);
        }
    }
}

pub fn fast_config() -> BackendConfig {
    BackendConfig {
        call_cap: Duration::from_millis(600),
        backoff_base: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        request_timeout: Duration::from_millis(500),
        ..BackendConfig::default()
    }
}

/// One multi-thread runtime for every test of a binary: the blocking façade
/// enters it from the test's own threads.
pub fn shared_rt() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("runtime")
    })
}

/// A fault-store bucket on the shared runtime.
pub struct Env {
    pub rt: &'static tokio::runtime::Runtime,
    pub bucket: Arc<Bucket>,
    pub handle: Arc<FaultyStore>,
    pub backend: Backend,
    pub store: RemoteCommitStore,
}

impl Default for Env {
    fn default() -> Self {
        Self::new()
    }
}

impl Env {
    pub fn new() -> Self {
        Self::with_bucket(Bucket::new())
    }

    pub fn with_bucket(bucket: Arc<Bucket>) -> Self {
        let rt = shared_rt();
        let handle = bucket.handle("owner");
        let backend = Backend::from_store(
            "chain",
            PREFIX,
            handle.clone(),
            rt.handle().clone(),
            fast_config(),
        )
        .expect("backend")
        .for_volume(&volume_uuid());
        let store = RemoteCommitStore::new(backend.clone());
        Self {
            rt,
            bucket,
            handle,
            backend,
            store,
        }
    }

    /// A second daemon on the same bucket (a zombie, a rival).
    pub fn other_backend(&self, name: &str) -> (Arc<FaultyStore>, Backend) {
        let handle = self.bucket.handle(name);
        let backend = Backend::from_store(
            "chain",
            PREFIX,
            handle.clone(),
            self.rt.handle().clone(),
            fast_config(),
        )
        .expect("backend")
        .for_volume(&volume_uuid());
        (handle, backend)
    }

    /// Creates commit `seq` with `bytes` through `backend`.
    pub fn put_with(backend: &Backend, seq: u64, bytes: &[u8]) {
        let key = backend
            .volume_key(&lunix_format::paths::commit(CommitSeq(seq)))
            .expect("key");
        let out = backend
            .put_create(&key, Bytes::copy_from_slice(bytes), Lane::Bulk)
            .expect("put");
        assert_eq!(out, Created::Created, "seeding commit {seq}");
    }

    pub fn put(&self, seq: u64, bytes: &[u8]) {
        Self::put_with(&self.backend, seq, bytes);
    }

    /// Writes every commit of `b` in `range` (inclusive, by seq).
    pub fn seed(&self, b: &Builder<'_>, from: u64, to: u64) {
        for s in from..=to {
            self.put(s, &b.get(s).bytes);
        }
    }

    pub fn seed_all(&self, b: &Builder<'_>) {
        let tip = u64::try_from(b.items.len() - 1).expect("small");
        self.seed(b, 0, tip);
    }

    pub fn write_head(&self, body: &[u8]) {
        let key = self.backend.volume_key("head").expect("key");
        self.backend
            .put_plain(&key, Bytes::copy_from_slice(body), Lane::Bulk)
            .expect("head");
    }

    pub fn stored(&self, seq: u64) -> Option<Vec<u8>> {
        let key = self
            .backend
            .volume_key(&lunix_format::paths::commit(CommitSeq(seq)))
            .expect("key");
        match self.backend.get(&key, 1 << 22) {
            Ok(g) => Some(g.body.to_vec()),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => panic!("stored({seq}): {e}"),
        }
    }

    /// A fresh `RemoteCommitStore` (empty cache) over the owner's backend.
    pub fn fresh_store(&self) -> RemoteCommitStore {
        RemoteCommitStore::new(self.backend.clone())
    }
}

/// A fake engine: `ControlCommits` by the rules of its documentation.
pub struct FakeEngine<'a> {
    codec: &'a dyn CommitCodec,
    epoch: Epoch,
    now_ms: AtomicU64,
    local: Mutex<BTreeMap<u64, Vec<u8>>>,
    sealed: Mutex<HashSet<[u8; 32]>>,
    pub fail_install: AtomicBool,
    pub seals: AtomicU64,
}

impl<'a> FakeEngine<'a> {
    /// An engine whose local chain is `b`'s items `0..=upto`.
    pub fn with_local(codec: &'a dyn CommitCodec, b: &Builder<'_>, upto: u64, epoch: u64) -> Self {
        let local = (0..=upto).map(|s| (s, b.get(s).bytes.clone())).collect();
        Self {
            codec,
            epoch: Epoch(epoch),
            now_ms: AtomicU64::new(1_000_000),
            local: Mutex::new(local),
            sealed: Mutex::new(HashSet::new()),
            fail_install: AtomicBool::new(false),
            seals: AtomicU64::new(0),
        }
    }

    pub fn set_now(&self, ms: u64) {
        self.now_ms.store(ms, Ordering::SeqCst);
    }

    /// The same local chain after a restart: nothing remembered of the seals.
    pub fn restart(&self, epoch: u64) -> FakeEngine<'a> {
        FakeEngine {
            codec: self.codec,
            epoch: Epoch(epoch),
            now_ms: AtomicU64::new(self.now_ms.load(Ordering::SeqCst)),
            local: Mutex::new(lock(&self.local).clone()),
            sealed: Mutex::new(HashSet::new()),
            fail_install: AtomicBool::new(false),
            seals: AtomicU64::new(0),
        }
    }

    /// Stands for reconcile (d) or (e): the local chain takes the bucket's
    /// commit `seq` whatever its kind.
    pub fn push_local(&self, seq: u64, bytes: &[u8]) {
        lock(&self.local).insert(seq, bytes.to_vec());
    }

    pub fn local_tip(&self) -> u64 {
        *lock(&self.local).keys().next_back().expect("genesis")
    }

    pub fn local_get(&self, seq: u64) -> Option<Vec<u8>> {
        lock(&self.local).get(&seq).cloned()
    }

    /// The local tip as a reconciled tip (reconcile (a)/(c) done).
    pub fn tip(&self) -> ReconciledTip {
        let tip = self.local_tip();
        let bytes = self.local_get(tip).expect("tip");
        let commit = self
            .codec
            .open_commit(CommitSeq(tip), &bytes)
            .expect("open");
        ReconciledTip::new(
            CommitSeq(tip),
            *commit.common(),
            self.codec.object_hash(&bytes),
        )
    }

    /// Reconcile (c): adopts the bucket commits above the local tip up to `to`.
    pub fn adopt_from(&self, env: &Env, to: u64) {
        let hold = self.hold().expect("hold");
        for s in self.local_tip() + 1..=to {
            let bytes = env.stored(s).expect("bucket commit");
            self.adopt(&hold, CommitSeq(s), &bytes).expect("adopt");
        }
    }
}

impl ControlCommits for FakeEngine<'_> {
    fn hold(&self) -> Result<ControlHold> {
        Ok(ControlHold::new(()))
    }

    fn seal(&self, _hold: &ControlHold, kind: ControlKind) -> Result<SealedControl> {
        let ControlKind::Epoch {
            slot,
            epoch,
            authority,
        } = kind
        else {
            return Err(Error::invalid("the fake seals EPOCH commits only"));
        };
        let tip = self.local_tip();
        if slot != CommitSeq(tip + 1) || epoch != self.epoch {
            return Err(Error::invalid(
                "slot is not the local tip plus 1, or wrong epoch",
            ));
        }
        let parent_bytes = self.local_get(tip).expect("tip");
        let parent = self.codec.open_commit(CommitSeq(tip), &parent_bytes)?;
        let now = self.now_ms.load(Ordering::SeqCst);
        let common = CommonHeader {
            kind: CommitKind::Epoch,
            commit_seq: slot,
            epoch,
            parent_hash: self.codec.object_hash(&parent_bytes),
            created_at: TimeMs(now.max(parent.common().created_at.0)),
        };
        let mut claim_nonce = [0u8; 16];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut claim_nonce)?;
        let sealed = self.codec.seal_commit(&Commit::Epoch(EpochCommit {
            common,
            claim_nonce,
            authority,
        }))?;
        lock(&self.sealed).insert(sealed.hash);
        self.seals.fetch_add(1, Ordering::SeqCst);
        Ok(SealedControl::new(slot, sealed.bytes))
    }

    fn install(&self, _hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq> {
        if self.fail_install.load(Ordering::SeqCst) {
            return Err(Error::ReadOnly);
        }
        let tip = self.local_tip();
        if sealed.seq() != CommitSeq(tip + 1) {
            return Err(Error::invalid("install slot is not the tip plus 1"));
        }
        if !lock(&self.sealed).contains(&self.codec.object_hash(sealed.bytes())) {
            return Err(Error::Refused {
                why: "not sealed by this instance",
            });
        }
        self.codec.open_commit(sealed.seq(), sealed.bytes())?;
        lock(&self.local).insert(sealed.seq().0, sealed.bytes().to_vec());
        Ok(sealed.seq())
    }

    fn adopt(&self, _hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        let tip = self.local_tip();
        if seq != CommitSeq(tip + 1) {
            return Err(Error::invalid("adopt slot is not the tip plus 1"));
        }
        let c = self
            .codec
            .open_commit(seq, bytes)
            .map_err(|_| Error::Refused {
                why: "does not open",
            })?;
        if !matches!(c, Commit::Epoch(_) | Commit::Config(_)) {
            return Err(Error::Refused {
                why: "not EPOCH or CONFIG",
            });
        }
        let parent_bytes = self.local_get(tip).expect("tip");
        let parent = self.codec.open_commit(CommitSeq(tip), &parent_bytes)?;
        if c.common().parent_hash != self.codec.object_hash(&parent_bytes) {
            return Err(Error::Refused {
                why: "parent_hash is not the local tip's",
            });
        }
        let e = c.common().epoch;
        if !(parent.common().epoch <= e && e < self.epoch) {
            return Err(Error::Refused {
                why: "epoch is not below the lease epoch",
            });
        }
        lock(&self.local).insert(seq.0, bytes.to_vec());
        Ok(seq)
    }
}

/// A [`ClaimPoints`] that dies at one named point.
pub struct CrashAt {
    pub at: &'static str,
    pub seen: Mutex<Vec<&'static str>>,
}

impl CrashAt {
    pub fn new(at: &'static str) -> Self {
        Self {
            at,
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl ClaimPoints for CrashAt {
    fn hit(&self, name: &'static str) -> std::result::Result<(), Error> {
        lock(&self.seen).push(name);
        if name == self.at {
            return Err(Error::Io(std::io::Error::other("injected crash")));
        }
        Ok(())
    }
}

/// How many EPOCH-kind commits of each epoch the bucket window holds.
pub fn epoch_commits_per_epoch(
    env: &Env,
    codec: &dyn CommitCodec,
    tip: u64,
) -> BTreeMap<u64, usize> {
    let mut out = BTreeMap::new();
    for s in 0..=tip {
        let Some(bytes) = env.stored(s) else { continue };
        let c = codec.open_commit(CommitSeq(s), &bytes).expect("authentic");
        if let Commit::Epoch(e) = c {
            *out.entry(e.common.epoch.0).or_insert(0) += 1;
        }
    }
    out
}

/// An `AuthorityState` for token checks.
pub struct FakeAuth {
    pub epoch: Epoch,
    pub fence: lunix_iface::sync::FenceState,
}

impl lunix_iface::sync::AuthorityState for FakeAuth {
    fn epoch(&self) -> Epoch {
        self.epoch
    }
    fn fence(&self) -> lunix_iface::sync::FenceState {
        self.fence
    }
    fn valid_until(&self) -> Option<Duration> {
        None
    }
    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }
    fn published_cut_seq(&self) -> Option<lunix_format::WriteSeq> {
        None
    }
}

/// Moves a manual clock by `step` per real millisecond while it lives, by at
/// most `budget` of virtual time in all. A wait that needs more is a wait that
/// hangs: the pump stops and its `Drop` fails the test (unless a panic is
/// already unwinding). Replaces the hand-rolled loops that advanced a fixed
/// step per millisecond with no bound at all. For waits that read a deadline
/// off the clock without sleeping on it (`ManualClock::sleepers` stays 0); a
/// wait that sleeps on the clock is pumped only while it sleeps, as
/// `lunix-engine/tests/async_common/stack.rs::with_clock_kick` does.
pub struct ClockPump {
    stop: Arc<AtomicBool>,
    spent_out: Arc<AtomicBool>,
    t: Option<std::thread::JoinHandle<()>>,
}

impl ClockPump {
    pub fn ticking(
        clock: Arc<lunix_iface::clock::ManualClock>,
        step: Duration,
        budget: Duration,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let spent_out = Arc::new(AtomicBool::new(false));
        let (s, out) = (stop.clone(), spent_out.clone());
        let t = std::thread::spawn(move || {
            let mut spent = Duration::ZERO;
            while !s.load(Ordering::SeqCst) {
                if spent >= budget {
                    out.store(true, Ordering::SeqCst);
                    return;
                }
                clock.advance(step);
                spent += step;
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            stop,
            spent_out,
            t: Some(t),
        }
    }
}

impl Drop for ClockPump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.t.take() {
            t.join().expect("the clock pump thread ends");
        }
        assert!(
            !self.spent_out.load(Ordering::SeqCst) || std::thread::panicking(),
            "the clock pump used its whole time budget: a wait on the clock never ended"
        );
    }
}
