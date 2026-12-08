//! A local volume on the real engine, opened with the four switch wrappers,
//! plus a bucket, a virtual clock and one lease host: what the flip of the
//! add runs on. Included by path next to `mod chain_common;`,
//! `mod lease_common;`, the engine bench as `mod common;` and the engine's
//! `async_common/stack.rs` as `mod stack;`.
#![allow(dead_code)] // each test binary uses a part of the bench

use std::sync::Arc;

use crate::backendadd_common::liveset::GcLiveSet;
use crate::backendadd_common::{descriptor_bytes, keyring_bytes, TestDir, TestPoints, FAMILY_SEED};
use crate::chain_common::{volume_uuid, Env, Vol as Keys};
use crate::common::*;
use crate::lease_common::Rig;
use crate::stack::{long_lease, MemLocalObjects};
use lunix_format::commit::{Commit, Full};
use lunix_format::{paths, CommitSeq, CryptoMode, FamilyId, IdLen};
use lunix_iface::crypto::{CommitCodec, ExtentCodec};
use lunix_iface::store::{CommitStore, PinUnion};
use lunix_iface::sync::ControlKind;
use lunix_iface::sync::{ControlCommits, ControlHold, SealedControl};
use lunix_sync::backendadd::{
    AddDeps, AddEngine, EngineAdmitted, EvictionSwitch, FlipDeps, HoldPins, IntentStore, LeaseDeps,
    MemIntentStore, Ports, StoreRole, SwitchAuthority, SwitchObserver, SwitchPins, SwitchPressure,
};
use lunix_sync::chain::ReconciledTip;
use lunix_sync::lease::Owner;
use lunix_sync::publish::{MemSyncHint, NoPoints as PublishNoPoints};
use lunix_testkit::{JournalMode, MemStore, MemStoreConfig, PlainCodec};

pub const CS: u32 = 16 << 10;
const SEGMENT_TARGET: u64 = 256 << 10;

/// What the eviction seam saw when it was called.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct EvictionCall {
    /// The role it was asked for.
    pub role: StoreRole,
    /// How many times `backendadd.after_mode` had been hit.
    pub after_mode_hits: u64,
    /// The intent was still on disk.
    pub intent_present: bool,
    /// The newest local commit was a CONFIG (the backend is `InSync`).
    pub config_is_tip: bool,
}

/// The fake seam: records every call with what the world looked like.
pub struct RecordingEviction {
    points: Arc<TestPoints>,
    intents: std::sync::Mutex<Option<Arc<MemIntentStore>>>,
    store: std::sync::Mutex<Option<MemStore>>,
    codec: Arc<dyn CommitCodec>,
    calls: std::sync::Mutex<Vec<EvictionCall>>,
    /// The next calls fail (the seam is down).
    pub fail: std::sync::atomic::AtomicBool,
    /// Calls that failed.
    pub failed: std::sync::atomic::AtomicU32,
}

impl RecordingEviction {
    pub fn new(points: Arc<TestPoints>, codec: Arc<dyn CommitCodec>) -> Arc<Self> {
        Arc::new(Self {
            points,
            intents: std::sync::Mutex::new(None),
            store: std::sync::Mutex::new(None),
            codec,
            calls: std::sync::Mutex::new(Vec::new()),
            fail: std::sync::atomic::AtomicBool::new(false),
            failed: std::sync::atomic::AtomicU32::new(0),
        })
    }

    /// The record and the local store the next calls look at.
    pub fn bind(&self, intents: Arc<MemIntentStore>, store: MemStore) {
        *crate::backendadd_common::lock(&self.intents) = Some(intents);
        *crate::backendadd_common::lock(&self.store) = Some(store);
    }

    pub fn calls(&self) -> Vec<EvictionCall> {
        crate::backendadd_common::lock(&self.calls).clone()
    }
}

impl EvictionSwitch for RecordingEviction {
    fn enable(&self, role: StoreRole) -> lunix_iface::Result<()> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            self.failed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(lunix_iface::Error::Closed);
        }
        let intent_present = crate::backendadd_common::lock(&self.intents)
            .as_ref()
            .is_some_and(|i| i.load().ok().flatten().is_some());
        let config_is_tip = crate::backendadd_common::lock(&self.store)
            .as_ref()
            .and_then(|st| {
                let tip = CommitStore::tip(st).ok().flatten()?;
                let bytes = CommitStore::get(st, tip).ok()?;
                let c = self.codec.open_commit(tip, &bytes).ok()?;
                Some(matches!(c, Commit::Config(_)))
            })
            .unwrap_or(false);
        crate::backendadd_common::lock(&self.calls).push(EvictionCall {
            role,
            after_mode_hits: self.points.count("backendadd.after_mode"),
            intent_present,
            config_is_tip,
        });
        Ok(())
    }
}

/// The wrappers one process opens its volume with.
pub struct Wrappers {
    pub authority: Arc<SwitchAuthority>,
    pub observer: Arc<SwitchObserver>,
    pub pressure: Arc<SwitchPressure>,
    pub pins: Arc<SwitchPins>,
    pub admitted: Arc<EngineAdmitted>,
}

impl Wrappers {
    /// Fresh, unarmed wrappers; `held` for the open of a resume.
    pub fn new(held: bool) -> Self {
        Self {
            authority: Arc::new(if held {
                SwitchAuthority::held_open()
            } else {
                SwitchAuthority::new()
            }),
            observer: Arc::new(SwitchObserver::new()),
            pressure: Arc::new(SwitchPressure::new()),
            pins: Arc::new(SwitchPins::new(Arc::new(PinUnion::default()))),
            admitted: Arc::new(EngineAdmitted::new()),
        }
    }
}

/// A local volume of one crypto mode and its bucket.
pub struct Local {
    pub rig: Rig,
    pub mode: CryptoMode,
    pub v: Vol,
    pub w: Wrappers,
    /// Where the copy window starts at the next open (the intent's value;
    /// inert for none).
    pub window_lo: u64,
    /// The holds of the last open, over the engine's own commit store.
    pub holds: std::sync::Mutex<Option<Arc<HoldPins>>>,
    /// The data directory: the keyring of the family lives under it, as the
    /// session's step 2 reads it.
    pub tmp: tempfile::TempDir,
    /// FULL commits the engine's collector retains.
    pub retain: usize,
    /// The crash hook of the add (as `Rig::points`).
    pub points: Arc<TestPoints>,
    /// Admission figures read while no control hold lived (the baseline must
    /// be read under the hold).
    pub unheld_reads: Arc<std::sync::atomic::AtomicU32>,
    /// Admission figures read at all.
    pub figure_reads: Arc<std::sync::atomic::AtomicU32>,
    /// The eviction seam of every session of this bench.
    pub eviction: Arc<RecordingEviction>,
}

impl Local {
    /// A local volume of `chunks` chunks of [`CS`]: genesis only, epoch 0.
    pub fn new(mode: CryptoMode, chunks: u64, lanes: u16) -> Self {
        let keys = Keys::new(mode, 21);
        let codec: Arc<dyn CommitCodec> = keys.crypto.meta().clone();
        let mut v = Vol::create_with_commits(
            CS,
            chunks,
            lanes,
            JournalMode::Immediate,
            PlainCodec::new(),
            IdLen::Sixteen,
            SEGMENT_TARGET,
            codec,
            volume_uuid(),
        );
        // The volume descriptor is the real one (the session reads it), so the
        // store is rebuilt with those bytes and a genesis that names them.
        let old = MemStore::from_image(&v.store);
        let g0 = CommitStore::get(&old, CommitSeq(0)).expect("genesis");
        let Commit::Full(g) = keys
            .crypto
            .meta()
            .open_commit(CommitSeq(0), &g0)
            .expect("opens")
        else {
            panic!("genesis is a FULL");
        };
        let desc = descriptor_bytes(mode);
        let store = MemStore::with_config(MemStoreConfig {
            mode: PlainCodec::new().mode(),
            segment_target: SEGMENT_TARGET,
            uuid: volume_uuid(),
            volume_bytes: desc.clone(),
            ..MemStoreConfig::default()
        });
        let genesis = Full::genesis(
            keys.crypto.meta().object_hash(&desc),
            g.size,
            g.map_root.hash,
            g.common.created_at,
        );
        let sealed = keys
            .crypto
            .meta()
            .seal_commit(&Commit::Full(genesis))
            .expect("seal genesis");
        CommitStore::put(&store, CommitSeq(0), &sealed.bytes).expect("put genesis");
        v.store = store.close();
        v.store_floor = true;
        v.no_auto_epoch = true;
        let tmp = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(tmp.path().join(volume_uuid().to_string())).expect("volume dir");
        if mode != CryptoMode::Plain {
            let kr = tmp
                .path()
                .join(paths::keyring(&FamilyId([FAMILY_SEED; 16])));
            std::fs::create_dir_all(kr.parent().expect("parent")).expect("families dir");
            std::fs::write(&kr, keyring_bytes(mode, true, 9)).expect("keyring");
        }
        let rig = Rig {
            vol: keys,
            env: Env::new(),
            clock: v.clock.clone(),
        };
        let points = TestPoints::new();
        let codec_for_eviction: Arc<dyn CommitCodec> = rig.vol.crypto.meta().clone();
        let mut l = Self {
            rig,
            mode,
            v,
            w: Wrappers::new(false),
            window_lo: u64::MAX,
            holds: std::sync::Mutex::new(None),
            tmp,
            retain: 2,
            points: points.clone(),
            unheld_reads: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            figure_reads: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            eviction: RecordingEviction::new(points, codec_for_eviction),
        };
        l.rewire(false);
        l
    }

    /// New wrappers on the volume (a new process), `held` for a resume.
    pub fn rewire(&mut self, held: bool) {
        self.w = Wrappers::new(held);
        self.v.authority = self.w.authority.clone();
        self.v.observer = self.w.observer.clone();
        self.v.pressure = Some(self.w.pressure.clone());
        self.v.extra_pins = Some(self.w.pins.clone());
        self.v.tweak = if held { held_tweak } else { default_tweak };
    }

    /// Opens the engine over the volume's images and binds the admission view.
    pub fn open(&self) -> Running {
        // As the stack does: the holds exist before the engine opens, over the
        // engine's own store handle, and sit in the pin source from then on.
        let store = MemStore::from_image(&self.v.store);
        let holds = Arc::new(HoldPins::new(
            Arc::new(store.clone()),
            self.codec(),
            self.window_lo,
        ));
        self.w.pins.set_holds(holds.clone());
        *self.holds.lock().expect("lock") = Some(holds);
        let r = self
            .v
            .open_with(store)
            .map_err(|e| e.0)
            .expect("open the local volume");
        self.w
            .admitted
            .bind(r.engine.admitted_view())
            .expect("bind the admission view");
        r
    }

    /// The holds of the last open.
    pub fn holds(&self) -> Arc<HoldPins> {
        self.holds
            .lock()
            .expect("lock")
            .clone()
            .expect("the volume was opened")
    }

    pub fn codec(&self) -> Arc<dyn CommitCodec> {
        self.rig.vol.crypto.meta().clone()
    }

    /// The link of local commit `seq` as the claim and the publisher want it.
    pub fn tip_link(&self, store: &MemStore, seq: CommitSeq) -> ReconciledTip {
        let codec = self.codec();
        let bytes = CommitStore::get(store, seq).expect("a commit of the chain");
        let c = codec.open_commit(seq, &bytes).expect("opens");
        ReconciledTip::new(seq, *c.common(), codec.object_hash(&bytes))
    }

    /// Puts local commits `0..=tip` on the bucket (the barrier's 5a).
    pub fn put_commits(&self, store: &MemStore, tip: CommitSeq) {
        for s in 0..=tip.0 {
            let bytes = CommitStore::get(store, CommitSeq(s)).expect("local commit");
            self.rig.env.put(s, &bytes);
        }
    }

    /// The local seams over `store` (a directory that holds the keyring).
    pub fn ports(&self, store: &MemStore, intents: Arc<MemIntentStore>) -> Ports {
        let dir = TestDir {
            inner: store.clone(),
            path: self.tmp.path().join(volume_uuid().to_string()),
        };
        Ports {
            dir: Arc::new(dir),
            commits: Arc::new(store.clone()),
            codec: self.codec(),
            intents,
            points: self.points.clone(),
        }
    }

    /// The lease step's seams on `host`.
    pub fn lease_deps(&self, host: &crate::lease_common::Host) -> LeaseDeps {
        LeaseDeps {
            lease: host.backend.clone(),
            data: host.backend.clone(),
            codec: self.rig.vol.crypto.meta().clone(),
            clock: self.rig.clock.clone(),
            owner: Owner {
                host: host.name.clone(),
                cluster: String::new(),
            },
            config: self.lease_config(),
            own: host.own.clone(),
            audit: Arc::new(crate::backendadd_common::NullAudit),
        }
    }

    /// The deps of a session over the running engine: its own store (behind a
    /// directory that holds the keyring), the sealed objects, the collector's
    /// mark, the volume's pin source. `intents` is the durable record, `host`
    /// the lease host of the rig.
    pub fn add_deps(
        &self,
        r: &Running,
        intents: Arc<MemIntentStore>,
        host: &crate::lease_common::Host,
        space: Arc<dyn lunix_iface::space::SpaceGate>,
    ) -> AddDeps {
        let store = r.store.clone();
        let local = Arc::new(MemLocalObjects::new(store.clone()));
        local.bind_index(r.index.clone());
        self.eviction.bind(intents.clone(), store.clone());
        AddDeps {
            ports: self.ports(&store, intents),
            probe: Arc::new(crate::backendadd_common::FixedProbe(Ok(
                lunix_s3::doctor::Verdict::Authority,
            ))),
            space,
            lease: self.lease_deps(host),
            holds: self.holds(),
            pins: self.w.pins.clone(),
            local,
            live: Arc::new(GcLiveSet {
                store: store.clone(),
                index: r.index.clone(),
                space: r.space.clone(),
                clock: self.v.clock.clone(),
                codec: self.codec(),
                cs: CS,
                id_len: IdLen::Sixteen,
                retain: self.retain,
                pins: Arc::new(PinUnion::new(vec![
                    Arc::new(store.clone()),
                    self.w.pins.clone(),
                ])),
            }),
            flip: Some(FlipDeps {
                authority: self.w.authority.clone(),
                observer: self.w.observer.clone(),
                pressure: self.w.pressure.clone(),
                admitted: self.w.admitted.clone(),
                gc: Arc::new(store),
                hint: Arc::new(MemSyncHint::new()),
                publish_points: Arc::new(PublishNoPoints),
            }),
            eviction: self.eviction.clone(),
        }
    }

    /// The engine as the add drives it (see [`Eng`]).
    pub fn eng<'a>(&self, engine: &'a lunix_engine::Engine) -> Eng<'a> {
        Eng {
            engine,
            unheld_reads: self.unheld_reads.clone(),
            figure_reads: self.figure_reads.clone(),
        }
    }

    pub fn lease_config(&self) -> lunix_sync::lease::LeaseConfig {
        long_lease()
    }
}

/// The engine as the add drives it: its control calls, and the two admission
/// figures, which it checks are read under a control hold (it counts the reads
/// that were not).
pub struct Eng<'a> {
    pub engine: &'a lunix_engine::Engine,
    pub unheld_reads: Arc<std::sync::atomic::AtomicU32>,
    pub figure_reads: Arc<std::sync::atomic::AtomicU32>,
}

impl Eng<'_> {
    fn note_read(&self) {
        self.figure_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // `hold` answers `Busy` while the add's hold lives; a free one is
        // taken and dropped at once.
        if self.engine.hold().is_ok() {
            self.unheld_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl ControlCommits for Eng<'_> {
    fn hold(&self) -> lunix_iface::Result<ControlHold> {
        self.engine.hold()
    }
    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> lunix_iface::Result<SealedControl> {
        self.engine.seal(hold, kind)
    }
    fn install(
        &self,
        hold: &ControlHold,
        sealed: &SealedControl,
    ) -> lunix_iface::Result<CommitSeq> {
        self.engine.install(hold, sealed)
    }
    fn adopt(
        &self,
        hold: &ControlHold,
        seq: CommitSeq,
        bytes: &[u8],
    ) -> lunix_iface::Result<CommitSeq> {
        self.engine.adopt(hold, seq, bytes)
    }
}

impl AddEngine for Eng<'_> {
    fn admitted_bytes(&self) -> u64 {
        self.note_read();
        self.engine.admitted_bytes()
    }
    fn journal_charged(&self) -> u64 {
        self.note_read();
        self.engine.journal_charged()
    }
    fn waker(&self) -> lunix_sync::lease::Waker {
        self.engine.waker()
    }
}

pub fn held_tweak(c: &mut lunix_engine::EngineConfig) {
    c.start_held = true;
}

/// `ControlKind` of a first EPOCH, as the claim seals it.
pub fn epoch_kind(slot: CommitSeq, epoch: lunix_format::Epoch) -> ControlKind {
    ControlKind::Epoch {
        slot,
        epoch,
        authority: None,
    }
}

/// Writes `chunks` chunks of [`CS`] at `base` (fresh patterns) and cuts a
/// FULL: a local commit of epoch 0.
pub fn write_and_cut(r: &mut Running, base: u64, chunks: u64, seed: u64) {
    for c in 0..chunks {
        let d = pattern(seed + c, CS as usize);
        assert!(
            r.write((c % 2) as usize, (base + c) * u64::from(CS), &d, false)
                .is_ok(),
            "write chunk {}",
            base + c
        );
    }
    match r.engine.commit_now(true).expect("a local cut") {
        lunix_engine::CommitOutcome::Committed { .. } => {}
        other => panic!("not committed: {other:?}"),
    }
}

/// Leaves a journal tail: written, acknowledged, not in a FULL.
pub fn write_tail(r: &mut Running, chunk: u64, seed: u64) {
    let d = pattern(seed, CS as usize);
    assert!(r.write(0, chunk * u64::from(CS), &d, true).is_ok());
}

// ------------------------------------------------- the copy on the real engine

use std::collections::BTreeMap;

use lunix_s3::Backend as S3Backend;
use lunix_sync::backendadd::{AddConfig, AddError, BackendAdd, Progress};
use lunix_sync::publish::ObjRef;

impl Local {
    /// A volume with three FULLs of eight chunks each (segments, map packs and,
    /// once the index persists, runs) and the engine open on it.
    pub fn with_data(mode: CryptoMode) -> (Self, Running) {
        let l = Self::new(mode, 64, 2);
        let mut r = l.open();
        for k in 0..3 {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        (l, r)
    }

    /// The request for this volume's mode.
    pub fn add_config(&self) -> AddConfig {
        let mut cfg = AddConfig::new("s3-main", "s3://bucket/vol", 1 << 20);
        cfg.ack_plain = self.mode == CryptoMode::Plain;
        cfg
    }

    /// Runs `f` while the virtual clock moves, for the calls that join a
    /// renewer sleeping on it.
    pub fn pumped<T>(&self, f: impl FnOnce() -> T) -> T {
        use std::sync::atomic::{AtomicBool, Ordering};
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut spins = 0u64;
                while !done.load(Ordering::SeqCst) {
                    self.rig.clock.advance(std::time::Duration::from_millis(50));
                    std::thread::yield_now();
                    spins += 1;
                    assert!(spins < 50_000_000, "the call never returned");
                }
            });
            let out = f();
            done.store(true, Ordering::SeqCst);
            out
        })
    }

    /// Ends the process of a session: the renewer stops, the session goes.
    pub fn end(&self, add: BackendAdd) {
        if let Some(a) = add.authority().cloned() {
            self.pumped(|| a.stop_renewer());
        }
        drop(add);
    }
}

/// Steps the session to the end of the copy; every `Progress` on the way.
///
/// # Errors
/// The first error of a step.
pub fn run_copy(add: &mut BackendAdd) -> Result<Vec<Progress>, AddError> {
    let mut out = Vec::new();
    for _ in 0..64 {
        let p = add.step()?;
        out.push(p);
        if matches!(p, Progress::CopyDone { .. }) {
            return Ok(out);
        }
    }
    panic!("the copy did not end in 64 steps: {out:?}");
}

/// Steps the session with the engine's control calls until the barrier ends
/// 5a (`CommitsPut`); every `Progress` on the way (an abandoned barrier shows
/// as `BarrierAborted` and the loop goes on).
///
/// # Errors
/// The first error of a step.
pub fn run_barrier(
    add: &mut BackendAdd,
    engine: &dyn AddEngine,
) -> Result<Vec<Progress>, AddError> {
    let mut out = Vec::new();
    for _ in 0..128 {
        let p = add.step_with(engine)?;
        out.push(p);
        if matches!(p, Progress::CommitsPut { .. }) {
            return Ok(out);
        }
    }
    panic!("the barrier did not end in 128 steps: {out:?}");
}

/// The segments, map packs and index runs on the bucket, with their sizes
/// (keys relative to the volume root).
pub fn data_keys(backend: &S3Backend) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for dir in ["segments", "map", "index"] {
        let mut after: Option<String> = None;
        loop {
            let page = backend
                .list(dir, after.as_deref(), 1000)
                .expect("list the bucket");
            for e in page.entries {
                out.insert(e.key, e.size);
            }
            match page.next {
                Some(n) => after = Some(n),
                None => break,
            }
        }
    }
    out
}

/// What the copy must have put on the bucket: the live set marked with the
/// pins and every object a FULL of the window names, with the local sizes.
pub fn expected(deps: &AddDeps) -> BTreeMap<ObjRef, u64> {
    let live = deps.live.live_set(true).expect("mark");
    let tip = deps.ports.commits.tip().expect("tip").expect("a commit");
    let floor = live.chain_floor;
    let named = lunix_sync::backendadd::testsupport::named_by_window(
        &*deps.ports.commits,
        &*deps.ports.codec,
        floor,
        tip,
    )
    .expect("named");
    let mut out = BTreeMap::new();
    for obj in live.objects().into_iter().chain(named) {
        let len = deps.local.len(obj).expect("a local object");
        out.insert(obj, len);
    }
    out
}

/// [`expected`] by bucket key.
pub fn expected_keys(deps: &AddDeps) -> BTreeMap<String, u64> {
    expected(deps)
        .into_iter()
        .map(|(o, n)| (o.key().expect("key"), n))
        .collect()
}

/// The sealed bytes of a local object.
pub fn local_bytes(deps: &AddDeps, obj: ObjRef) -> Vec<u8> {
    match deps.local.open(obj).expect("local object") {
        lunix_sync::publish::Local::Bytes(b) => b.to_vec(),
        lunix_sync::publish::Local::File { path, .. } => std::fs::read(path).expect("file"),
    }
}

/// A session whose renewer is stopped (on virtual time) when it goes, so that a
/// failed assertion fails the test instead of hanging it in the join.
pub struct Run<'a> {
    pub l: &'a Local,
    add: Option<BackendAdd>,
}

impl<'a> Run<'a> {
    /// A guard over a session the test got back.
    pub fn wrap(l: &'a Local, add: BackendAdd) -> Self {
        Self { l, add: Some(add) }
    }
}

impl Run<'_> {
    /// Hands the lease and the publisher on, as the stack does at the end of an
    /// add: the guard then stops nothing (the renewer is the authority's, and
    /// the caller's now). The session comes back when the add is not done.
    pub fn finish(mut self) -> Result<lunix_sync::backendadd::Finished, Box<BackendAdd>> {
        match self.add.take() {
            Some(add) => add.finish(),
            None => unreachable!("a session is present until it is finished"),
        }
    }
}

impl std::ops::Deref for Run<'_> {
    type Target = BackendAdd;
    fn deref(&self) -> &BackendAdd {
        self.add.as_ref().expect("a session is present")
    }
}

impl std::ops::DerefMut for Run<'_> {
    fn deref_mut(&mut self) -> &mut BackendAdd {
        self.add.as_mut().expect("a session is present")
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        if let Some(a) = self.add.as_ref().and_then(|s| s.authority().cloned()) {
            self.l.pumped(|| a.stop_renewer());
        }
        // The publisher's threads sleep on virtual time: end the session while
        // the clock is moved, so that a failed assertion fails the test
        // instead of hanging in the join.
        if let Some(add) = self.add.take() {
            crate::stack::with_clock_kick(&self.l.rig.clock, || drop(add));
        }
    }
}

pub fn session<'a>(
    l: &'a Local,
    r: &Running,
    host: &crate::lease_common::Host,
) -> (Run<'a>, Arc<MemIntentStore>) {
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(
        r,
        intents.clone(),
        host,
        crate::backendadd_common::open_space(),
    );
    (open_run(l, l.add_config(), deps), intents)
}

pub fn open_run(l: &Local, cfg: AddConfig, deps: AddDeps) -> Run<'_> {
    Run {
        l,
        add: Some(BackendAdd::open(cfg, deps).expect("open")),
    }
}

// ------------------------------------------------- the restart, as the stack does it

use lunix_iface::store::VolumeDir;
use lunix_sync::backendadd::{
    acquire_for_open, finish_resumed, open_plan, ChainFacts, HeldClass, OpenPlan,
};
use lunix_sync::lease::Authority;

/// A volume reopened after a process death, by what the plan says.
pub struct Reopened {
    pub plan: OpenPlan,
    pub r: Running,
    /// The engine's initial hold, for a held open.
    pub hold: Option<ControlHold>,
    /// The lease won before the open (class B and class C).
    pub auth: Option<Authority>,
}

impl Local {
    /// The plan the intent and the local chain give for an open now.
    pub fn plan(&self, intents: &MemIntentStore) -> OpenPlan {
        let store = MemStore::from_image(&self.v.store);
        let floor = VolumeDir::rollback_floor(&store).expect("floor");
        let facts = ChainFacts::scan(&store, &*self.codec(), floor)
            .expect("scan")
            .expect("a chain");
        let hash = *blake3::hash(&descriptor_bytes(self.mode)).as_bytes();
        let intent = intents.load().expect("load");
        open_plan(&hash, intent.as_ref(), &facts).expect("a plan")
    }
}

/// The process dies and a new one opens the volume the way the stack does:
/// the plan decides whether the open is held, whether the lease is won first
/// (class B and C) and with which window the holds are built. A class C open
/// finishes the add (the intent goes) and opens with the lease the attach
/// path would have won.
pub fn reopen(
    l: &mut Local,
    r: Running,
    host: &crate::lease_common::Host,
    intents: &Arc<MemIntentStore>,
) -> Reopened {
    l.v.absorb(r.stop(), 1);
    let plan = l.plan(intents);
    let cfg = l.add_config();
    let pre = |l: &Local| {
        let store = MemStore::from_image(&l.v.store);
        l.ports(&store, intents.clone())
    };
    match plan.clone() {
        OpenPlan::NoAdd => {
            l.rewire(false);
            l.window_lo = u64::MAX;
            let r = l.open();
            Reopened {
                plan,
                r,
                hold: None,
                auth: None,
            }
        }
        OpenPlan::Unheld { .. } => {
            // Inert, as the stack builds them (review 27 M-2 c).
            l.rewire(false);
            l.window_lo = u64::MAX;
            let r = l.open();
            Reopened {
                plan,
                r,
                hold: None,
                auth: None,
            }
        }
        OpenPlan::Held {
            class: HeldClass::A,
            mark,
            ..
        } => {
            l.rewire(true);
            l.window_lo = mark.window_lo;
            let r = l.open();
            let hold = r.engine.take_initial_hold();
            assert!(hold.is_some(), "class A opens held");
            Reopened {
                plan,
                r,
                hold,
                auth: None,
            }
        }
        OpenPlan::Held {
            class: HeldClass::B,
            mark,
            ..
        } => {
            let auth = acquire_for_open(&cfg, &pre(l), &l.lease_deps(host)).expect("lease");
            l.rewire(false);
            l.w.authority.arm(&auth).expect("armed at open");
            l.v.tweak = held_tweak;
            l.window_lo = mark.window_lo;
            let r = l.open();
            let hold = r.engine.take_initial_hold();
            assert!(hold.is_some(), "class B opens held");
            Reopened {
                plan,
                r,
                hold,
                auth: Some(auth),
            }
        }
        OpenPlan::Finish => {
            l.eviction
                .bind(intents.clone(), MemStore::from_image(&l.v.store));
            finish_resumed(&pre(l), &plan, &*l.eviction).expect("finish the add");
            let auth = acquire_for_open(&cfg, &pre(l), &l.lease_deps(host)).expect("lease");
            l.rewire(false);
            l.w.authority.arm(&auth).expect("armed at open");
            l.window_lo = u64::MAX;
            let r = l.open();
            Reopened {
                plan,
                r,
                hold: None,
                auth: Some(auth),
            }
        }
    }
}

/// The session of a held reopen.
pub fn resumed_session<'a>(
    l: &'a Local,
    re: &mut Reopened,
    host: &crate::lease_common::Host,
    intents: &Arc<MemIntentStore>,
) -> Run<'a> {
    let deps = l.add_deps(
        &re.r,
        intents.clone(),
        host,
        crate::backendadd_common::open_space(),
    );
    let add = BackendAdd::resume(
        l.add_config(),
        deps,
        &re.plan,
        re.hold.take().expect("a held open has its hold"),
        re.auth.take(),
    )
    .expect("resume");
    Run::wrap(l, add)
}

/// The most virtual time `wait_tip` moves the clock: far below the lease's
/// `renew` (3000 s), so the renewer never wakes and nothing can age the lease
/// past its grace while the wait runs on real time.
const WAIT_TIP_VIRTUAL_BUDGET: u32 = 16;

/// Waits, on real time, until the publisher's authority tip reaches `seq` (it
/// confirms the EPOCH and the CONFIG by GET and publishes what follows).
/// `drain` is no help here: its bound is on the virtual clock. The clock is
/// moved only a second at a time, at most [`WAIT_TIP_VIRTUAL_BUDGET`] times
/// (the unbounded kick of `with_clock_kick` ran the clock past the lease's
/// grace whenever the renewer thread woke late, which fenced the publisher one
/// commit short of the cut: F-F1). `Err` carries the tip it stopped at; the
/// publisher's state goes to stderr.
pub fn wait_tip(
    l: &Local,
    publisher: &lunix_sync::publish::Publisher,
    seq: CommitSeq,
) -> Result<(), Option<CommitSeq>> {
    let started = std::time::Instant::now();
    let mut moved = 0u32;
    loop {
        let tip = publisher.status().authority_tip;
        if tip >= Some(seq) {
            return Ok(());
        }
        if started.elapsed() > std::time::Duration::from_secs(30) {
            eprintln!(
                "wait_tip: want {seq:?}, publisher {:?} at {tip:?}, {} sleepers",
                publisher.status().state,
                l.rig.clock.sleepers()
            );
            return Err(tip);
        }
        if moved < WAIT_TIP_VIRTUAL_BUDGET && l.rig.clock.sleepers() > 0 {
            l.rig.clock.advance(std::time::Duration::from_secs(1));
            moved += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
