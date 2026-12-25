//! The world of an X2 scenario: a `TwoHosts` bucket on one manual clock, host
//! A's volume (the origin, with a backend added), the volumes the other hosts
//! import, the lease constants of the daemon, and an oracle of the device.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_crypto::meta::MetaSuite;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::block::BlockEngine as _;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::ctl::DetachBody;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::chain::ClaimPoints;
use lunix_sync::lease::{AuditEvent, AuditSink, LeaseConfig};
use lunix_sync::publish::FsLocalObjects;
use lunixd::stack::{
    attach_backend, probe_volume, AddRequest, AttachBackendError, BackendAttach, BackendAttached,
    DetachMode, Graveyard, LeaseMode, LeaseSetup, RemoteEngine, StackLiveSet,
};
use lunixd::testsupport::{
    payload, wait_unlocked, AssumeAuthority, Driver, HostBucket, HostId, MapRegistrar, TestRng,
    TestVolume, TwoHosts, VolumeBuilder,
};

use super::clock::{with_clock, without_clock, OnClock, SkewedClock};

pub const URL: &str = "s3://test-bucket/vol";
pub const SIZE: u64 = 4 << 20;
pub const BLOCK: u64 = 4096;
/// Host A (the origin), B and C.
pub const A: HostId = HostId(0);
pub const B: HostId = HostId(1);
pub const C: HostId = HostId(2);
/// A host that only looks: no fault is ever scripted on it.
pub const OBSERVER: HostId = HostId(9);

/// The lease constants of the daemon (90 s, renewed every 30 s, 10 s of skew,
/// 30 s of fence grace), on the virtual clock.
pub fn lease_config() -> LeaseConfig {
    LeaseConfig::default()
}

/// Records the audit lines of a host (a steal's intent and outcome).
#[derive(Default)]
pub struct RecAudit {
    pub events: Mutex<Vec<AuditEvent>>,
}

impl AuditSink for RecAudit {
    fn record(&self, event: &AuditEvent) -> lunix_iface::Result<()> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(event.clone());
        Ok(())
    }
}

/// Records the audit event lines of the attaches and drivers.
#[derive(Default)]
pub struct RecEvents {
    pub lines: Mutex<Vec<(String, serde_json::Value)>>,
}

impl lunixd::stack::EventSink for RecEvents {
    fn event(&self, name: &str, fields: serde_json::Value) {
        self.lines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((name.to_owned(), fields));
    }
}

impl RecEvents {
    pub fn names(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }
}

/// The device as the oracle knows it, with snapshots (a host whose
/// unpublished writes are lost is checked against the older state).
#[derive(Clone)]
pub struct Oracle {
    bytes: Vec<u8>,
    n: u64,
    rng_state: u64,
    chunk: u64,
}

impl Oracle {
    pub fn new(size: u64, chunk: u32, seed: u64) -> Self {
        Self {
            bytes: vec![0; usize::try_from(size).expect("a small device")],
            n: 0,
            rng_state: seed,
            chunk: u64::from(chunk),
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// One random write: a whole chunk or a run of blocks inside one.
    pub fn write(&mut self, d: &mut Driver) {
        let mut rng = TestRng::new(self.rng_state);
        let chunks = u64::try_from(self.bytes.len()).expect("size") / self.chunk;
        let chunk = rng.below(chunks);
        let blocks = self.chunk / BLOCK;
        let (off, len) = if rng.below(2) == 0 {
            (chunk * self.chunk, self.chunk)
        } else {
            let first = rng.below(blocks);
            let n = 1 + rng.below(blocks - first);
            (chunk * self.chunk + first * BLOCK, n * BLOCK)
        };
        self.rng_state = rng.next_u64();
        self.n += 1;
        let data = payload(self.n, usize::try_from(len).expect("len"));
        let st = d.write(0, off, &data, false);
        assert!(st.is_ok(), "write {} at {off}+{len}: {st:?}", self.n);
        let at = usize::try_from(off).expect("off");
        self.bytes[at..at + data.len()].copy_from_slice(&data);
    }

    /// Reads the whole device and returns the first byte that differs from
    /// `want` (`None`: equal).
    pub fn first_difference(d: &mut Driver, want: &[u8]) -> Result<Option<usize>, String> {
        let got = d
            .read_all(u64::try_from(want.len()).expect("size"))
            .map_err(|s| format!("the device did not read: {s:?}"))?;
        if got.len() != want.len() {
            return Err(format!("length {} against {}", got.len(), want.len()));
        }
        Ok(got.iter().zip(want).position(|(a, b)| a != b))
    }
}

/// A world of one scenario.
pub struct World {
    pub two: TwoHosts,
    pub clock: Arc<ManualClock>,
    pub tv: TestVolume,
    pub meta: Arc<MetaSuite>,
    pub mode: CryptoMode,
    pub cs: u32,
    pub oracle: Oracle,
    pub cfg: LeaseConfig,
    hosts: BTreeMap<HostId, HostBucket>,
    dirs: Mutex<BTreeMap<HostId, PathBuf>>,
    audits: Mutex<BTreeMap<HostId, Arc<RecAudit>>>,
    pub events: Arc<RecEvents>,
    clocks: Mutex<BTreeMap<HostId, Arc<dyn Clock>>>,
    /// Hooks a test puts on the next attach of a host.
    pub claim_points: Mutex<BTreeMap<HostId, Arc<dyn ClaimPoints + Send + Sync>>>,
}

impl World {
    /// A volume of `mode` and chunk size `cs` on host A with a backend
    /// added and some data written, its stack closed (the lease is A's, not
    /// released).
    pub fn new(tag: &str, mode: CryptoMode, cs: u32, seed: u64) -> Self {
        Self::with_call_cap(tag, mode, cs, seed, Duration::from_secs(2))
    }

    /// As [`World::new`], the hosts' bucket calls capped at `call_cap` of real
    /// time (a replay that parks a request for several steps wants it longer;
    /// the lease constants must leave room for twice the cap).
    pub fn with_call_cap(
        tag: &str,
        mode: CryptoMode,
        cs: u32,
        seed: u64,
        call_cap: Duration,
    ) -> Self {
        let two = TwoHosts::new(tag);
        let clock = two.manual().clone();
        let cap = move |c: &mut lunix_s3::BackendConfig| c.call_cap = call_cap;
        let hosts: BTreeMap<HostId, HostBucket> = [
            (A, two.origin().with_config(cap)),
            (B, two.a().with_config(cap)),
            (C, two.b().with_config(cap)),
        ]
        .into_iter()
        .collect();
        let ha = hosts[&A].clone();
        let b = VolumeBuilder::new(two.dir(&ha))
            .manual()
            .mode(mode)
            .chunk_size(cs)
            .size_bytes(SIZE)
            .small_journal(4);
        let tv = b.create().expect("the volume");
        let clk: Arc<dyn Clock> = two.clock();
        let stack = tv
            .open_with(|p| p.clock = Some(Arc::clone(&clk)))
            .expect("open");
        let stack = OnClock::new(stack, &clock);
        let mut oracle = Oracle::new(SIZE, cs, seed);
        {
            let mut d = Driver::new(&stack).expect("driver");
            for _ in 0..40 {
                oracle.write(&mut d);
            }
            assert!(d.flush(0).is_ok(), "flush");
        }
        stack.engine.commit_now(true).expect("a cut before the add");
        let cfg = lease_config();
        let mut lease = ha
            .lease_deps(
                "main",
                URL,
                &tv.uuid,
                stack.crypto.meta().clone(),
                Arc::clone(&clk),
            )
            .expect("lease deps");
        lease.config = cfg;
        let meta = stack.crypto.meta().clone();
        let mut acfg = AddConfig::new("main", URL, 1 << 20);
        acfg.ack_plain = mode == CryptoMode::Plain;
        let req = AddRequest::new(
            acfg,
            lease,
            Arc::new(AssumeAuthority),
            Arc::new(StackLiveSet::new(&stack)),
            Arc::new(FsLocalObjects::new(&stack.voldir)),
        );
        stack.run_add(req).expect("the add");
        let voldir = stack.voldir.clone();
        with_clock(&clock, "the quiesce before the close", || {
            stack.engine.quiesce().expect("the quiesce")
        });
        stack.kill();
        wait_unlocked(&voldir);
        let mut dirs = BTreeMap::new();
        dirs.insert(A, tv.voldir.clone());
        Self {
            two,
            clock,
            tv,
            meta,
            mode,
            cs,
            oracle,
            cfg,
            hosts,
            dirs: Mutex::new(dirs),
            audits: Mutex::new(BTreeMap::new()),
            events: Arc::default(),
            clocks: Mutex::new(BTreeMap::new()),
            claim_points: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn host(&self, id: HostId) -> HostBucket {
        self.hosts[&id].clone()
    }

    pub fn audit(&self, id: HostId) -> Arc<RecAudit> {
        self.audits
            .lock()
            .expect("audits")
            .entry(id)
            .or_default()
            .clone()
    }

    /// The wall clock of `id` (the shared clock unless it was skewed).
    pub fn clock_of(&self, id: HostId) -> Arc<dyn Clock> {
        self.clocks
            .lock()
            .expect("clocks")
            .get(&id)
            .cloned()
            .unwrap_or_else(|| self.two.clock())
    }

    /// Gives `id` a wall clock `offset_ms` away from the others (the next
    /// attach and everything it starts).
    pub fn skew(&self, id: HostId, offset_ms: i64) {
        self.clocks.lock().expect("clocks").insert(
            id,
            Arc::new(SkewedClock::new(self.clock.clone(), offset_ms)),
        );
    }

    fn credential(&self) -> lunixd::stack::AttachCredential {
        match self.mode {
            CryptoMode::Plain => lunixd::stack::AttachCredential::default(),
            CryptoMode::Integrity => lunixd::stack::AttachCredential {
                key_file: Some(self.tv.voldir.join("integrity.key")),
                mode: Some(CryptoMode::Integrity),
                ..lunixd::stack::AttachCredential::default()
            },
            CryptoMode::Encrypted => lunixd::stack::AttachCredential {
                key_file: self.tv.key_file.clone(),
                ..lunixd::stack::AttachCredential::default()
            },
        }
    }

    fn builder(&self, parent: &std::path::Path) -> VolumeBuilder {
        VolumeBuilder::new(parent)
            .manual()
            .mode(self.mode)
            .chunk_size(self.cs)
            .size_bytes(SIZE)
            .small_journal(4)
    }

    /// The volume host `id` runs: A's origin, or the real import of the
    /// bucket as `id` (made on first use, the same directory after).
    pub fn volume_of(&self, id: HostId) -> TestVolume {
        let known = self.dirs.lock().expect("dirs").get(&id).cloned();
        let dir = match known {
            Some(d) => d,
            None => {
                let host = self.host(id);
                let parent = self.two.dir(&host).join("imports");
                std::fs::create_dir_all(&parent).expect("import dir");
                let registry = MapRegistrar::default();
                let journal_max = VolumeBuilder::new(&parent).default_journal_max();
                let tweak = move |j: &mut lunix_format::local::VolumeJson| {
                    j.journal_max = journal_max;
                };
                let imported = self
                    .tv
                    .import_into_with(&host, URL, &parent, &registry, Some(&tweak))
                    .expect("the real import");
                assert_eq!(imported.volume, self.tv.uuid);
                self.dirs
                    .lock()
                    .expect("dirs")
                    .insert(id, imported.dir.clone());
                imported.dir
            }
        };
        if id == A {
            return TestVolume::at(
                dir,
                self.builder(self.tv.voldir.parent().expect("parent")),
                self.tv.key_file.clone(),
            )
            .expect("A's volume");
        }
        let parent = self.two.dir(&self.host(id));
        TestVolume::at(dir, self.builder(&parent), self.tv.key_file.clone())
            .expect("the imported volume")
    }

    /// The attach request of `id`.
    pub fn request(&self, id: HostId, mode: LeaseMode) -> BackendAttach {
        let host = self.host(id);
        let tv = self.volume_of(id);
        let cred = self.credential();
        let mut op = tv.params();
        op.credential = cred.clone();
        op.clock = Some(self.clock_of(id));
        let probe = probe_volume(&tv.voldir, &cred).expect("probe");
        let lease = LeaseSetup {
            owner: host.owner(),
            config: self.cfg,
            own: host.own().clone(),
            audit: self.audit(id),
        };
        let mut a = BackendAttach::with_graveyard(
            op,
            probe,
            Arc::new(host),
            lease,
            Graveyard::new(Arc::new(|| false)),
        );
        a.mode = mode;
        a.poll = Duration::from_secs(1);
        a.events = self.events.clone();
        if let Some(p) = self.claim_points.lock().expect("points").get(&id) {
            a.claim_points = Arc::clone(p);
        }
        a
    }

    /// Moves the clock until `id`'s wall clock is past the standing lease's
    /// validity (deadline + allowance): its holder is then gone for good and
    /// only `Steal` takes the volume from it.
    pub fn past_validity(&self, id: HostId) {
        let deadline = self.lease_object().expect("a standing lease").deadline.0;
        let allowance = u64::try_from(self.cfg.skew_allowance.as_millis()).expect("ms");
        let clock = self.clock_of(id);
        super::clock::pass_until(
            &self.clock,
            self.cfg.ttl * 3,
            "the lease's validity runs out",
            || clock.now().0 > deadline + allowance,
        );
    }

    /// An attach of `id` that waits up to `wait` of virtual time, the clock
    /// moving meanwhile.
    pub fn attach_wait(
        &self,
        id: HostId,
        mode: LeaseMode,
        wait: Option<Duration>,
    ) -> Result<OnClock<BackendAttached>, AttachBackendError> {
        let mut req = self.request(id, mode);
        req.wait = wait;
        let r = with_clock(&self.clock, "an attach", move || attach_backend(req));
        r.map(|a| OnClock::new(a, &self.clock))
    }

    /// An attach that must not wait: the clock stands still for it. Returns the
    /// answer and whether it waited anyway.
    pub fn attach_now(
        &self,
        id: HostId,
        mode: LeaseMode,
    ) -> (Result<OnClock<BackendAttached>, AttachBackendError>, bool) {
        let req = self.request(id, mode);
        let (r, waited) = without_clock(
            &self.clock,
            Duration::from_secs(20),
            "an attach",
            move || attach_backend(req),
        );
        (r.map(|a| OnClock::new(a, &self.clock)), waited)
    }

    /// An attach that works the first time.
    pub fn attach(&self, id: HostId, mode: LeaseMode) -> OnClock<BackendAttached> {
        let (r, waited) = self.attach_now(id, mode);
        assert!(!waited, "{id:?}: the attach waited");
        r.unwrap_or_else(|e| panic!("{id:?}: the attach: {e}"))
    }

    /// `n` random writes through a driver, flushed, then a cut (the publisher
    /// takes it from there).
    pub fn write(&mut self, a: &BackendAttached, n: usize) {
        let mut d = Driver::new(&a.stack).expect("driver");
        for _ in 0..n {
            self.oracle.write(&mut d);
        }
        assert!(d.flush(0).is_ok(), "flush");
        drop(d);
        a.stack.engine.commit_now(true).expect("a cut");
    }

    /// The tip the stack cut.
    pub fn local_tip(a: &BackendAttached) -> CommitSeq {
        a.stack.engine.tip().0
    }

    /// Moves the clock until the authority tip the publisher confirmed reaches
    /// the local tip.
    pub fn wait_published(&self, a: &BackendAttached) {
        let tip = Self::local_tip(a);
        super::clock::pass_until(
            &self.clock,
            Duration::from_secs(3600),
            "the publication of the cut",
            || a.stack.engine.async_status().authority_tip >= Some(tip),
        );
    }

    /// The device of `a` equals `want`.
    pub fn assert_device(a: &BackendAttached, want: &[u8], what: &str) {
        let mut d = Driver::new(&a.stack).expect("driver");
        match Oracle::first_difference(&mut d, want) {
            Ok(None) => {}
            Ok(Some(i)) => panic!("{what}: the device differs from the oracle at byte {i}"),
            Err(e) => panic!("{what}: {e}"),
        }
    }

    /// The detach `--release` of `a`: drains, publishes, releases.
    pub fn detach_release(&self, a: OnClock<BackendAttached>) -> DetachBody {
        lunixd::testsupport::wait_driver_armed(&a);
        let shared = a.stack.remote.as_ref().expect("a remote half").shared();
        shared.set_mode(DetachMode::Detach {
            publish_bound: Some(Duration::from_secs(600)),
            release: true,
        });
        let engine = Arc::clone(&a.stack.engine);
        let sh = Arc::clone(&shared);
        with_clock(&self.clock, "the detach", move || {
            RemoteEngine::new(engine, sh)
                .quiesce()
                .expect("the quiesce");
        });
        let body = shared.take_outcome().expect("the detach answered");
        drop(shared);
        let voldir = a.stack.voldir.clone();
        a.kill();
        wait_unlocked(&voldir);
        body
    }

    /// The lease object as the bucket holds it now (read by the observer).
    pub fn lease_object(&self) -> Option<lunix_format::lease::Lease> {
        use lunixd::bucket::{BackendFactory as _, BackendKind};
        let be = self
            .two
            .bucket()
            .host(OBSERVER)
            .open("main", URL, BackendKind::Data, self.two.clock())
            .expect("a client")
            .for_volume(&self.tv.uuid);
        let key = be.volume_key("lease").expect("key");
        match be.get(&key, 4096) {
            Ok(g) => Some(self.meta.open_lease(&g.body).expect("the lease opens")),
            Err(lunix_iface::Error::NotFound { .. }) => None,
            Err(e) => panic!("reading the lease: {e}"),
        }
    }

    /// The observer's volume-scoped client (it only reads, or does what an
    /// operator does by hand).
    pub fn observer(&self) -> lunix_s3::Backend {
        use lunixd::bucket::{BackendFactory as _, BackendKind};
        self.two
            .bucket()
            .host(OBSERVER)
            .open("main", URL, BackendKind::Data, self.two.clock())
            .expect("a client")
            .for_volume(&self.tv.uuid)
    }

    /// The operator removes commit `seq` by hand (a DELETE the log shows).
    pub fn operator_delete_commit(&self, seq: u64) {
        let be = self.observer();
        let key = be
            .volume_key(&lunix_format::paths::commit(CommitSeq(seq)))
            .expect("a key");
        let fence = lunix_iface::gc::DeleteFence {
            epoch: lunix_format::Epoch(0),
            valid_until: Duration::from_secs(1 << 40),
        };
        be.delete(&key, &fence).expect("the operator's delete");
    }

    /// The lease object's stored bytes.
    pub fn lease_bytes(&self) -> Vec<u8> {
        let be = self.observer();
        let key = be.volume_key("lease").expect("key");
        be.get(&key, 4096).expect("the lease").body.to_vec()
    }

    /// The operator puts `bytes` over the lease (an older, sealed copy).
    pub fn operator_put_lease(&self, body: Vec<u8>) {
        let be = self.observer();
        let key = be.volume_key("lease").expect("key");
        be.put_plain(&key, body.into(), lunix_s3::Lane::Flush)
            .expect("the operator's put");
    }

    /// The highest commit slot the bucket holds.
    pub fn bucket_tip(&self) -> u64 {
        *super::inv::Snap::of(self.two.bucket())
            .commits()
            .keys()
            .next_back()
            .expect("a commit in the bucket")
    }

    /// Applied and refused mutations `id`'s handle made so far (any kind).
    pub fn mutations_by(&self, id: HostId) -> usize {
        let name = id.name();
        self.two
            .bucket()
            .ops()
            .iter()
            .filter(|r| *r.handle == *name && r.kind.is_mutation())
            .count()
    }

    /// The ops parked in the hold gate now.
    pub fn held(&self) -> Vec<lunix_s3fault::HeldOp> {
        self.two.bucket().bucket().held()
    }

    /// Waits (real time, bounded, the clock still) until a parked op of
    /// `handle` satisfies `pred`.
    pub fn wait_held(&self, what: &str, pred: impl Fn(&lunix_s3fault::HeldOp) -> bool) {
        let t0 = std::time::Instant::now();
        while !self.held().iter().any(&pred) {
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "nothing parked for: {what}; held: {:?}",
                self.held()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Removes `key` from the bucket behind the op log's back (the fixture
    /// tampering of the negative controls, and the operator's own hand).
    pub fn raw_delete(&self, key: &str) {
        use object_store::ObjectStoreExt as _;
        let store = self.two.bucket().bucket().inner();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        rt.block_on(store.delete(&object_store::path::Path::from(key)))
            .expect("the raw delete");
    }
}

/// A claim hook that stops the EPOCH claim at one named point until the test
/// lets it go (bounded): the attach is paused between its lease CAS and its
/// EPOCH write.
pub struct PausePoint {
    name: &'static str,
    reached: AtomicBool,
    go: AtomicBool,
}

impl PausePoint {
    pub fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            reached: AtomicBool::new(false),
            go: AtomicBool::new(false),
        })
    }

    pub fn reached(&self) -> bool {
        self.reached.load(Ordering::SeqCst)
    }

    pub fn release(&self) {
        self.go.store(true, Ordering::SeqCst);
    }

    /// Waits (bounded, real time) until the claim is at the point.
    pub fn wait_reached(&self) {
        let t0 = std::time::Instant::now();
        while !self.reached() {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the claim never reached {}",
                self.name
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl ClaimPoints for PausePoint {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if name == self.name {
            self.reached.store(true, Ordering::SeqCst);
            let t0 = std::time::Instant::now();
            while !self.go.load(Ordering::SeqCst) {
                if t0.elapsed() > Duration::from_secs(60) {
                    return Err(lunix_iface::Error::Refused {
                        why: "the pause was never released",
                    });
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }
}
