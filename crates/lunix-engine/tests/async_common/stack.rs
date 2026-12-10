//! The real stack of the M8 end-to-end tests: the engine of the test bench
//! (`tests/common`) with a real lease (`Authority`), a real `Publisher` and a
//! bucket on the fault store, wired in the order of section 11 of the design
//! note (what M13's attach flow will do): verify the bucket chain and raise the
//! pins, take the lease, open the publisher, open the engine **held**, bind the
//! waker, reconcile (the local chain extends the bucket's), publish the
//! backlog, claim the EPOCH through the engine's `ControlCommits`, confirm,
//! drop the hold.
//!
//! The crypto mode varies the **commit codec** (real `lunix-crypto`); extents
//! stay `PlainCodec` because publication copies sealed bytes verbatim (D5).
//! One `ManualClock` serves the engine, the lease and the publisher. The
//! root of the test binary declares `chain_common` and `lease_common` by path
//! (lunix-sync's fixtures), which this module uses.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunix_engine::Engine;
use lunix_format::commit::{Commit, Full};
use lunix_format::local::RollbackFloor;
use lunix_format::paths;
use lunix_format::segment::ContainerKind;
use lunix_format::{CommitSeq, CryptoMode, Epoch, IdLen, ObjId, WriteSeq};
use lunix_iface::clock::ManualClock;
use lunix_iface::crypto::{CommitCodec, MetaCodec};
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, CommitObserver, CommitPublished, ControlCommits};
use lunix_iface::{Error, Result};
use lunix_s3fault::PartitionMode;
use lunix_sync::chain::{
    attach_checks, discover_and_verify, raise_pins, EpochClaim, NoPoints as NoClaimPoints,
    ReconciledTip, Verified,
};
use lunix_sync::lease::{AcquireMode, Authority, LeaseConfig};
use lunix_sync::publish::{
    AdmittedBytes, Drained, Local, LocalObjects, MemSyncHint, NoPoints, ObjRef, PublishConfig,
    PublishDeps, PublishError, PublishState, Publisher,
};
use lunix_testkit::{FakeAuthority, JournalMode, MemIndex, MemStore, MemStoreConfig, PlainCodec};

use crate::chain_common::{volume_uuid, Env, Vol as Keys};
use crate::common::*;
use crate::lease_common::{floor, Host, Rig, BASE_WALL};

pub const MODES: [CryptoMode; 3] = [
    CryptoMode::Encrypted,
    CryptoMode::Integrity,
    CryptoMode::Plain,
];

/// The segment size of the bench (`Vol::create`).
const SEGMENT_TARGET: u64 = 256 << 10;

/// A lease that outlives any test (the manual clock moves by minutes at a
/// time; no renewer runs).
pub fn long_lease() -> LeaseConfig {
    LeaseConfig {
        ttl: Duration::from_secs(10_000),
        renew: Duration::from_secs(3_000),
        skew_allowance: Duration::from_secs(10),
        fence_grace: Duration::from_secs(30),
    }
}

// ------------------------------------------------- local objects

/// Sealed local files for the publisher, read from the store and the index of
/// the running engine (the index is bound after the engine opened).
pub struct MemLocalObjects {
    store: MemStore,
    index: Mutex<Option<Arc<MemIndex>>>,
    pub opens: AtomicU64,
}

impl MemLocalObjects {
    pub fn new(store: MemStore) -> Self {
        Self {
            store,
            index: Mutex::new(None),
            opens: AtomicU64::new(0),
        }
    }

    pub fn bind_index(&self, index: Arc<MemIndex>) {
        *lock(&self.index) = Some(index);
    }

    fn bytes(&self, obj: ObjRef) -> Result<Vec<u8>> {
        let missing = Error::NotFound {
            what: "local object",
        };
        match obj {
            ObjRef::Segment(id) => self.store.container_file(ContainerKind::Segment, id),
            ObjRef::MapPack(id) => self.store.container_file(ContainerKind::MapPack, id),
            ObjRef::IndexRun(id) => {
                let index = lock(&self.index).clone();
                let run = lunix_format::RunId::from_raw(id.raw()).ok();
                index.zip(run).and_then(|(i, r)| i.run_bytes(r))
            }
            ObjRef::Evidence(_) => None,
        }
        .ok_or(missing)
    }
}

impl LocalObjects for MemLocalObjects {
    fn len(&self, obj: ObjRef) -> Result<u64> {
        self.bytes(obj).map(|b| b.len() as u64)
    }

    fn open(&self, obj: ObjRef) -> Result<Local> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.bytes(obj).map(|b| Local::Bytes(bytes::Bytes::from(b)))
    }
}

// ------------------------------------------------- the wiring pieces

/// The admission counter, bound to the engine after it opened.
#[derive(Default)]
pub struct Late(Mutex<Option<Arc<dyn Fn() -> u64 + Send + Sync>>>);

impl AdmittedBytes for Late {
    fn admitted(&self) -> u64 {
        lock(&self.0).as_ref().map_or(0, |f| f())
    }
}

/// The publisher's observer, recording what the engine told it: for each
/// commit, `bytes_admitted` (the figure `unsynced` is measured against) and
/// the order of the calls.
pub struct Recording {
    inner: Arc<dyn CommitObserver>,
    pub told: Mutex<Vec<(CommitSeq, u64, WriteSeq)>>,
}

impl Recording {
    /// The `cut_seq` the engine reported for commit `seq` (0 when unknown).
    pub fn cuts_covering(&self, seq: CommitSeq) -> u64 {
        lock(&self.told)
            .iter()
            .find(|(s, _, _)| *s == seq)
            .map_or(0, |(_, _, c)| c.0)
    }

    pub fn covered(&self, seq: CommitSeq) -> Option<u64> {
        lock(&self.told)
            .iter()
            .find(|(s, _, _)| *s == seq)
            .map(|(_, b, _)| *b)
    }
}

impl CommitObserver for Recording {
    fn committed(&self, info: &CommitPublished) {
        lock(&self.told).push((info.commit_seq, info.bytes_admitted, info.cut_seq));
        self.inner.committed(info);
    }
}

fn stack_cfg(c: &mut lunix_engine::EngineConfig) {
    c.start_held = true;
    // Whole cuts: a FULL covers everything acknowledged before it.
    c.cut_min_bytes = Some(u64::MAX);
}

/// A `B_max` that no test reaches.
pub const NO_CAP: u64 = 1 << 40;

// ------------------------------------------------- the stack

/// One volume with its bucket.
pub struct Stack {
    pub rig: Rig,
    pub mode: CryptoMode,
    pub cs: u32,
    pub chunks: u64,
    pub lanes: u16,
    /// The engine volume at rest.
    pub v: Vol,
    pub hint: Arc<MemSyncHint>,
    pub gen: u32,
    pub lease_cfg: LeaseConfig,
    /// `B_max`; `NO_CAP` is a cap no test reaches (the engine refuses an own
    /// EPOCH over a zero one, review S-4).
    pub unsynced_max: u64,
    /// More engine settings (applied after the stack's own).
    pub tweak: Option<Tweak>,
    /// The gate to open the engine with (`None`: the bench's in-memory one).
    pub gate: Option<Arc<dyn lunix_iface::space::SpaceGate>>,
    /// Mutation switch of the pin tests: the collector sees the local pins
    /// only, not the publisher's `Unpublished` roots.
    pub drop_unpublished_pins: bool,
}

impl Stack {
    /// A new volume whose genesis is on the bucket and local.
    pub fn new(mode: CryptoMode, cs: u32, chunks: u64, lanes: u16, jmode: JournalMode) -> Self {
        let keys = Keys::new(mode, 21);
        let codec: Arc<dyn CommitCodec> = keys.crypto.meta().clone();
        let v = Vol::create_with_commits(
            cs,
            chunks,
            lanes,
            jmode,
            PlainCodec::new(),
            IdLen::Sixteen,
            SEGMENT_TARGET,
            codec,
            volume_uuid(),
        );
        let rig = Rig {
            vol: keys,
            env: Env::new(),
            clock: v.clock.clone(),
        };
        let genesis = CommitStore::get(&MemStore::from_image(&v.store), CommitSeq(0))
            .expect("the genesis commit");
        rig.env.put(0, &genesis);
        let mut v = v;
        v.store_floor = true;
        Self {
            rig,
            mode,
            cs,
            chunks,
            lanes,
            v,
            hint: Arc::new(MemSyncHint::new()),
            gen: 0,
            lease_cfg: long_lease(),
            unsynced_max: NO_CAP,
            tweak: None,
            gate: None,
            drop_unpublished_pins: false,
        }
    }

    pub fn codec(&self) -> Arc<dyn CommitCodec> {
        self.rig.vol.crypto.meta().clone()
    }

    /// The bucket's tip (probing `commits/`).
    pub fn bucket_tip(&self) -> u64 {
        let mut s = 0u64;
        while self.rig.env.stored(s).is_some() {
            s += 1;
        }
        s.saturating_sub(1)
    }

    /// The hash of `volume.json`, the genesis commit's parent.
    pub fn volume_hash(&self) -> [u8; 32] {
        let store = MemStore::from_image(&self.v.store);
        self.codec()
            .object_hash(&VolumeDir::volume_bytes(&store).expect("volume bytes"))
    }

    /// Steps 1 to 3 of the attach on `self.v`: the bucket chain verifies, R4
    /// passes and the pins are raised, the lease is taken, the publisher is
    /// opened and the engine is opened held, with the waker bound.
    pub fn prepare(&mut self) -> Prepared {
        let codec = self.codec();
        let store = MemStore::from_image(&self.v.store);
        // 1. The bucket chain verifies, R4 passes, the pins are raised.
        let vh = self.volume_hash();
        let (_, verified) = discover_and_verify(&self.rig.env.fresh_store(), codec.as_ref(), &vh)
            .expect("the bucket chain verifies");
        let pin_epoch = store.local_pins().expect("pins").map_or(0, |p| p.max_epoch);
        let floor_now = VolumeDir::rollback_floor(&store).expect("floor");
        let checks = attach_checks(
            &store,
            codec.as_ref(),
            &vh,
            &verified,
            floor_now.as_ref(),
            pin_epoch,
        )
        .expect("R4 and the epoch pin");
        raise_pins(&store, &checks.raise).expect("raise the pins");
        // 2. The lease. A crashed owner's lease is still on the bucket: the
        // manual clock moves past it.
        if self.gen > 0 {
            self.rig.clock.advance(self.lease_cfg.ttl * 2);
        }
        let host = self.rig.host(&format!("h{}", self.gen));
        self.gen += 1;
        let auth = self
            .rig
            .acquirer_on(&host, self.lease_cfg, self.rig.clock.clone())
            .acquire(
                floor(verified.tip_epoch().0, pin_epoch),
                AcquireMode::Normal,
                host.own.clone(),
                &host.audit,
            )
            .expect("acquire the lease");
        // 3. The publisher, then the engine, held.
        let late = Arc::new(Late::default());
        let local = Arc::new(MemLocalObjects::new(store.clone()));
        let publisher = Publisher::open(
            PublishDeps {
                backend: host.backend.clone(),
                auth: auth.clone(),
                clock: self.rig.clock.clone(),
                commits: Arc::new(store.clone()),
                codec: Arc::clone(&codec),
                dir: Arc::new(store.clone()),
                gc: Arc::new(store.clone()),
                local: local.clone(),
                admitted: late.clone(),
                hint: self.hint.clone(),
                points: Arc::new(NoPoints),
            },
            PublishConfig {
                unsynced_max: self.unsynced_max,
                inflight_budget: 32 << 20,
                workers: 4,
            },
        )
        .expect("open the publisher");
        let told = Arc::new(Recording {
            inner: publisher.observer(),
            told: Mutex::new(Vec::new()),
        });
        self.v.authority = Arc::new(auth.clone());
        self.v.observer = told.clone();
        self.v.pressure = Some(publisher.pressure());
        self.v.extra_pins = (!self.drop_unpublished_pins).then(|| publisher.pins());
        self.v.gate = self.gate.clone();
        self.v.tweak = stack_cfg;
        self.v.tweak_more = self.tweak.clone();
        let r = self
            .v
            .open_with(store.clone())
            .map_err(|e| e.0)
            .expect("open the engine held");
        local.bind_index(r.index.clone());
        *lock(&late.0) = Some(r.engine.admitted_view());
        assert!(auth.set_waker(r.engine.waker()), "one waker");
        let hold = r.engine.take_initial_hold().expect("the open took a hold");
        Prepared {
            live: Live {
                kick: Kick {
                    clock: self.rig.clock.clone(),
                },
                r,
                auth,
                publisher,
                host,
                told,
                local,
                claimed_epoch: CommitSeq(0),
            },
            hold,
            verified,
            store,
        }
    }

    /// Steps 4 and 5: reconcile (the local chain extends the bucket's, or is
    /// a few control commits short of it: those are adopted), publish the
    /// backlog, claim the EPOCH through the engine's `ControlCommits`,
    /// confirm, drop the hold.
    pub fn finish(&self, p: Prepared) -> Live {
        let codec = self.codec();
        let Prepared {
            mut live,
            hold,
            verified,
            store,
        } = p;
        let remote = self.rig.env.fresh_store();
        // (c): the control commits the bucket has and this host lacks.
        let mut local_tip = CommitStore::tip(&store).expect("tip").expect("a commit");
        while local_tip < verified.tip.seq {
            let seq = CommitSeq(local_tip.0 + 1);
            let bytes = match verified.window.get(&seq) {
                Some(b) => b.clone(),
                None => remote.fetch(seq).expect("the bucket commit"),
            };
            live.r
                .engine
                .adopt(&hold, seq, &bytes)
                .expect("adopt the predecessor's control commit");
            local_tip = seq;
        }
        // 4. The bucket tip is the base; the backlog is what the local chain
        // has above it.
        let base = self.tip_link(&store, verified.tip.seq);
        live.publisher
            .begin(&base, 0)
            .expect("begin at the bucket tip");
        match live.publisher.drain(local_tip, Duration::from_secs(3600)) {
            Ok(Drained::Done) => {}
            other => panic!("the backlog did not drain: {other:?}"),
        }
        // The claim: the EPOCH at the slot above the local tip.
        let tip = self.tip_link(&store, local_tip);
        let mut claim = EpochClaim::new(
            &live.r.engine,
            &live.host.backend,
            codec.as_ref(),
            &NoClaimPoints,
            volume_uuid(),
            live.auth.epoch(),
        );
        let claimed = claim.claim(&hold, &tip).expect("the EPOCH claim");
        live.auth
            .confirm(claimed.token())
            .expect("confirm the lease");
        live.publisher
            .confirm(claimed.token())
            .expect("confirm the publisher");
        live.claimed_epoch = claimed.seq();
        drop(hold);
        live
    }

    /// The whole attach.
    pub fn attach(&mut self) -> Live {
        let p = self.prepare();
        self.finish(p)
    }

    fn tip_link(&self, store: &MemStore, seq: CommitSeq) -> ReconciledTip {
        let codec = self.codec();
        let bytes = CommitStore::get(store, seq).expect("a commit of the chain");
        let c = codec.open_commit(seq, &bytes).expect("opens");
        ReconciledTip::new(seq, *c.common(), codec.object_hash(&bytes))
    }

    /// Ends a run without a release: the process is gone, the images are what
    /// a crash leaves (`seed` picks the journal's survivors).
    pub fn crash(&mut self, live: Live, seed: u64) {
        let Live {
            r, publisher, auth, ..
        } = live;
        with_clock_kick(&self.rig.clock, || publisher.shutdown());
        auth.stop_renewer();
        drop(auth);
        self.v.absorb(r.stop(), seed);
    }

    /// The published chain, imported as M13 will: discovered and verified
    /// through M5's `verify` (S-9), every object of every FULL downloaded, into
    /// a fresh local store; the engine then opens on it at the next epoch.
    pub fn import(&self) -> Imported {
        let codec = self.codec();
        let remote = self.rig.env.fresh_store();
        let (_, verified) = discover_and_verify(&remote, codec.as_ref(), &self.volume_hash())
            .expect("the published chain verifies");
        let ms = MemStore::with_config(MemStoreConfig {
            mode: PlainCodec::new().mode(),
            segment_target: SEGMENT_TARGET,
            uuid: volume_uuid(),
            ..MemStoreConfig::default()
        });
        let mut want_segs: BTreeSet<ObjId> = BTreeSet::new();
        let mut want_packs: BTreeSet<ObjId> = BTreeSet::new();
        let mut newest: Option<Full> = None;
        for s in 0..=verified.tip.seq.0 {
            let seq = CommitSeq(s);
            let bytes = match verified.window.get(&seq) {
                Some(b) => b.clone(),
                None => remote
                    .fetch(seq)
                    .unwrap_or_else(|e| panic!("commit {s} of the bucket: {e}")),
            };
            CommitStore::put(&ms, seq, &bytes).expect("put the commit");
            if let Commit::Full(f) = codec.open_commit(seq, &bytes).expect("opens") {
                want_segs.extend(f.new_segments.iter().copied());
                want_packs.extend(f.map_packs.iter().copied());
                want_packs.extend(f.map_root.pack);
                newest = Some(f);
            }
        }
        let backend = &self.rig.env.backend;
        for (set, rel) in [
            (&want_segs, paths::segment as fn(ObjId) -> String),
            (&want_packs, paths::map_pack as fn(ObjId) -> String),
        ] {
            for id in set {
                let key = backend.volume_key(&rel(*id)).expect("key");
                let got = backend
                    .get(&key, 1 << 30)
                    .unwrap_or_else(|e| panic!("object {id}: {e}"));
                ms.install_container_file(&got.body).expect("installs");
            }
        }
        let mut v = Vol::create_with_commits(
            self.cs,
            self.chunks,
            self.lanes,
            JournalMode::Immediate,
            PlainCodec::new(),
            IdLen::Sixteen,
            SEGMENT_TARGET,
            codec,
            volume_uuid(),
        );
        v.store = ms.close();
        v.authority = Arc::new(FakeAuthority::new(verified.tip_epoch().0 + 1));
        Imported {
            v,
            newest_full: newest.expect("the chain has a FULL"),
            verified,
        }
    }
}

/// An attach between its steps 3 and 4: everything is open, the engine is held.
pub struct Prepared {
    pub live: Live,
    pub hold: lunix_iface::sync::ControlHold,
    pub verified: Verified,
    pub store: MemStore,
}

/// What `Stack::import` made.
pub struct Imported {
    /// The volume at rest, opened by the caller.
    pub v: Vol,
    /// The newest FULL of the published chain.
    pub newest_full: Full,
    pub verified: Verified,
}

// ------------------------------------------------- a running attach

/// Moves the manual clock while its owner is torn down: the publisher's
/// threads sleep on virtual time in slices and notice a stop only when it
/// advances, so a test that failed (or crashed) with the publisher in a
/// backoff would hang in the join. Dropped first, it starts a helper that
/// advances the clock for as long as someone sleeps on it (bounded).
pub struct Kick {
    clock: Arc<ManualClock>,
}

impl Drop for Kick {
    fn drop(&mut self) {
        let clock = self.clock.clone();
        std::thread::spawn(move || kick(&clock));
    }
}

fn kick(clock: &ManualClock) {
    let start = Instant::now();
    let mut idle = 0u32;
    while start.elapsed() < Duration::from_secs(30) && idle < 200_000 {
        if clock.sleepers() > 0 {
            clock.advance(Duration::from_secs(2));
            idle = 0;
        } else {
            idle += 1;
        }
        std::thread::yield_now();
    }
}

/// Runs `f` (a publisher shutdown or a drain) while a helper moves the clock
/// for the sleepers of the threads it joins, only while they are idle.
pub fn with_clock_kick<T>(clock: &Arc<ManualClock>, f: impl FnOnce() -> T) -> T {
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            // Virtual time moves only when the sleepers have been asleep for a
            // stretch of *real* time (everyone else is idle), not once per
            // scheduler turn: a loop of turns burned a 60 s drain bound in 30
            // of them and raced the publisher's real work (stat, PUTs).
            let mut asleep_since: Option<Instant> = None;
            while !done.load(Ordering::SeqCst) {
                if clock.sleepers() > 0 {
                    let since = *asleep_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_millis(5) {
                        clock.advance(Duration::from_secs(2));
                        asleep_since = None;
                    }
                } else {
                    asleep_since = None;
                }
                std::thread::yield_now();
            }
        });
        let out = f();
        done.store(true, Ordering::SeqCst);
        out
    })
}

/// One attach, live.
pub struct Live {
    /// First, so it drops first: see [`Kick`].
    pub kick: Kick,
    pub r: Running,
    pub auth: Authority,
    pub publisher: Publisher,
    pub host: Host,
    pub told: Arc<Recording>,
    pub local: Arc<MemLocalObjects>,
    /// The slot of the EPOCH this attach claimed.
    pub claimed_epoch: CommitSeq,
}

impl Live {
    /// A FULL now (forced), its slot.
    pub fn cut(&self) -> CommitSeq {
        match self.r.engine.commit_now(true).expect("cut") {
            lunix_engine::CommitOutcome::Committed { commit_seq, .. } => commit_seq,
            other => panic!("not committed: {other:?}"),
        }
    }

    /// The newest commit the authority holds, as the publisher accounts it:
    /// read after the pins, the admitted figure and the tip of the lease
    /// moved (P5 order), so every figure of this attach agrees with it.
    pub fn published(&self) -> Option<CommitSeq> {
        self.publisher.status().authority_tip
    }

    pub fn partition(&self) {
        let h = &self.host.handle;
        let now = h.now();
        h.partition(now, now + Duration::from_secs(3600), PartitionMode::Before);
    }

    pub fn heal(&self) {
        self.host.handle.heal();
    }

    /// Waits (bounded, in real time) until the authority holds `seq`, moving
    /// the manual clock whenever the publisher sleeps on it (its backoff).
    pub fn wait_published(&self, clock: &ManualClock, seq: CommitSeq) {
        let start = Instant::now();
        loop {
            if self.published().is_some_and(|t| t >= seq) {
                return;
            }
            let st = self.publisher.state();
            assert!(
                start.elapsed() < Duration::from_secs(60)
                    && !matches!(
                        st,
                        PublishState::Stopped(_) | PublishState::Fenced | PublishState::Dead
                    ),
                "publication of {seq:?} stuck: {st:?}, {:?}",
                self.publisher.status()
            );
            if clock.sleepers() > 0 {
                clock.advance(Duration::from_secs(1));
            }
            std::thread::yield_now();
        }
    }

    /// The pinned commits of the publisher (the `Unpublished` roots).
    pub fn unpublished_pins(&self) -> BTreeSet<CommitSeq> {
        self.publisher
            .pins()
            .roots()
            .expect("pins")
            .into_iter()
            .map(|p| p.commit_seq)
            .collect()
    }

    /// The floor of the volume directory.
    pub fn floor(&self) -> Option<RollbackFloor> {
        VolumeDir::rollback_floor(&self.r.store).expect("floor")
    }

    pub fn engine(&self) -> &Engine {
        &self.r.engine
    }

    pub fn epoch(&self) -> Epoch {
        self.auth.epoch()
    }
}

/// The wall clock of the bucket's lease fixtures (the lease objects carry it).
pub const WALL: u64 = BASE_WALL;

/// A `Vol`'s `Running` read helper: the device bytes of the whole volume.
pub fn device(r: &mut Running) -> Vec<u8> {
    r.read_all()
}

// ------------------------------------------------- detach and the op log

/// The production `DetachLink` of the wiring (M13): `Publisher::drain`, then
/// the lease release.
pub struct PubLink<'a> {
    pub publisher: &'a Publisher,
    pub auth: &'a Authority,
}

impl lunix_engine::DetachLink for PubLink<'_> {
    fn drain(&self, target: CommitSeq, bound: Duration) -> Result<lunix_engine::Drained> {
        match self.publisher.drain(target, bound) {
            Ok(Drained::Done) => Ok(lunix_engine::Drained::Done),
            Ok(Drained::TimedOut { .. }) => Ok(lunix_engine::Drained::TimedOut),
            Err(e) => Err(Error::Refused {
                why: match e {
                    PublishError::Fenced => "fenced",
                    PublishError::Raced { .. } => "raced",
                    _ => "publication stopped",
                },
            }),
        }
    }

    fn release(&self) -> Result<()> {
        match self.auth.release() {
            lunix_sync::lease::Released::Confirmed => Ok(()),
            lunix_sync::lease::Released::NotConfirmed => Err(Error::Refused {
                why: "the release is not confirmed",
            }),
        }
    }
}

/// The order in which the bucket applied its mutations.
pub struct BucketLog<'a>(pub &'a lunix_s3fault::Bucket);

impl BucketLog<'_> {
    /// `applied_seq` of every applied mutation of the key `rel` (relative to
    /// the volume root), in the bucket's order.
    pub fn applied(&self, rel: &str) -> Vec<u64> {
        self.0
            .ops()
            .iter()
            .filter(|o| o.applied && o.key.ends_with(&format!("/{rel}")))
            .filter_map(|o| o.applied_seq)
            .collect()
    }

    pub fn commit_put(&self, seq: CommitSeq) -> Option<u64> {
        self.applied(&paths::commit(seq)).first().copied()
    }

    /// The mutations of the lease object that took effect after `after`.
    pub fn lease_writes_after(&self, after: u64) -> Vec<u64> {
        self.applied(&paths::lease())
            .into_iter()
            .filter(|&s| s > after)
            .collect()
    }
}
