//! Fixtures of the attach driver tests (M13, run E5): a host that opens the
//! real publisher and a small engine over the real volume directory, with the
//! real lease on the fault-store bucket. Included by path after
//! `import_common/reconcile.rs` (module `fx`), `chain_common`, `lease_common`
//! and `publish_common`.
//!
//! The engine is the control-commit part of the real one (seal, install,
//! adopt, by the rules of their documentation) over `LocalVolume`'s commit
//! store; the tests that need the real engine and tier are G1's. Opening it
//! checks what `recover` checks first: the local chain must reach from its tip
//! to the `chain_floor` of its newest FULL, else the open fails: a state the
//! offline steps may leave and the decision must repair first.
#![allow(dead_code, reason = "each test binary uses a part of the fixtures")]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::commit::{Commit, CommitKind, CommonHeader, EpochCommit};
use lunix_format::{CommitSeq, Epoch, TimeMs};
use lunix_iface::clock::ManualClock;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, ControlCommits, ControlHold, ControlKind, SealedControl};
use lunix_iface::{Error, Result};
use lunix_s3::Backend;
use lunix_s3fault::FaultyStore;
use lunix_store::{LocalVolume, RealFs};
use lunix_sync::chain::{ClaimPoints, NoPoints as NoClaimPoints};
use lunix_sync::lease::{
    AcquireMode, Acquirer, AttachFloor, Authority, LeaseConfig, MemLeaseOwn, Owner, Waker,
};
use lunix_sync::publish::{
    Local, LocalObjects, MemSyncHint, NoPoints, ObjRef, PublishConfig, PublishDeps, Publisher,
};
use lunix_sync::reconcile::{
    attach, AttachDeps, AttachHost, Attached, Opened, ReconcileEngine, ReconcileError,
    ReconcilePoints,
};

use crate::build;
use crate::chain_common::{fast_config, shared_rt, PREFIX};
use crate::fx::{vol_hash, Bucket};
use crate::lease_common::{TestAudit, BASE_WALL};
use crate::publish_common::{Admitted, Pump};

/// No sealed local objects: the backlogs of these tests name none.
pub struct NoObjects;

impl LocalObjects for NoObjects {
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

/// The control commits of an engine, over the volume's commit store.
pub struct DiskEngine {
    store: LocalVolume,
    codec: Arc<dyn CommitCodec>,
    epoch: Epoch,
    now_ms: AtomicU64,
    sealed: Mutex<HashSet<[u8; 32]>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl DiskEngine {
    pub fn new(store: LocalVolume, codec: Arc<dyn CommitCodec>, epoch: Epoch) -> Self {
        Self {
            store,
            codec,
            epoch,
            now_ms: AtomicU64::new(1_000_000),
            sealed: Mutex::new(HashSet::new()),
        }
    }

    fn tip(&self) -> Result<(CommitSeq, Vec<u8>)> {
        let seq = CommitStore::tip(&self.store)?.ok_or(Error::NotFound { what: "commit" })?;
        Ok((seq, CommitStore::get(&self.store, seq)?))
    }
}

impl ControlCommits for DiskEngine {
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
            return Err(Error::invalid("the test engine seals EPOCH commits only"));
        };
        let (tip, parent_bytes) = self.tip()?;
        if slot != CommitSeq(tip.0 + 1) || epoch != self.epoch {
            return Err(Error::invalid(
                "slot is not the local tip plus 1, or wrong epoch",
            ));
        }
        let parent = self.codec.open_commit(tip, &parent_bytes)?;
        let common = CommonHeader {
            kind: CommitKind::Epoch,
            commit_seq: slot,
            epoch,
            parent_hash: self.codec.object_hash(&parent_bytes),
            created_at: TimeMs(
                self.now_ms
                    .load(Ordering::SeqCst)
                    .max(parent.common().created_at.0),
            ),
        };
        let mut claim_nonce = [0u8; 16];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut claim_nonce)?;
        let sealed = self.codec.seal_commit(&Commit::Epoch(EpochCommit {
            common,
            claim_nonce,
            authority,
        }))?;
        lock(&self.sealed).insert(sealed.hash);
        Ok(SealedControl::new(slot, sealed.bytes))
    }

    fn install(&self, _hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq> {
        let (tip, _) = self.tip()?;
        if sealed.seq() != CommitSeq(tip.0 + 1) {
            return Err(Error::invalid("install slot is not the tip plus 1"));
        }
        if !lock(&self.sealed).contains(&self.codec.object_hash(sealed.bytes())) {
            return Err(Error::Refused {
                why: "not sealed by this instance",
            });
        }
        self.codec.open_commit(sealed.seq(), sealed.bytes())?;
        CommitStore::put(&self.store, sealed.seq(), sealed.bytes())?;
        Ok(sealed.seq())
    }

    fn adopt(&self, _hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        let (tip, parent_bytes) = self.tip()?;
        if seq != CommitSeq(tip.0 + 1) {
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
        let parent = self.codec.open_commit(tip, &parent_bytes)?;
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
        CommitStore::put(&self.store, seq, bytes)?;
        Ok(seq)
    }
}

impl ReconcileEngine for DiskEngine {
    fn admitted_bytes(&self) -> u64 {
        0
    }
    fn journal_charged(&self) -> u64 {
        0
    }
    fn waker(&self) -> Waker {
        Arc::new(|| {})
    }
}

/// What `recover` checks first: the local chain from the tip down to the
/// `chain_floor` of its newest FULL is all there.
fn openable(vol: &LocalVolume, codec: &dyn CommitCodec) -> std::result::Result<(), &'static str> {
    let list = CommitStore::list(vol).map_err(|_| "the commit listing failed")?;
    let present: std::collections::BTreeSet<u64> = list.iter().map(|c| c.seq.0).collect();
    let Some(&tip) = present.iter().next_back() else {
        return Err("no local commit");
    };
    for &seq in present.iter().rev() {
        let bytes = CommitStore::get(vol, CommitSeq(seq)).map_err(|_| "a commit cannot be read")?;
        let c = codec
            .open_commit(CommitSeq(seq), &bytes)
            .map_err(|_| "a commit does not open")?;
        if let Commit::Full(f) = c {
            let broken = (f.chain_floor.0..=tip).any(|s| !present.contains(&s));
            return if broken {
                Err("the chain from the tip to the newest FULL's chain_floor has a hole")
            } else {
                Ok(())
            };
        }
    }
    Err("no FULL in the local chain")
}

type Hook<'a> = Box<dyn FnMut() + 'a>;

/// One daemon on the bucket: its own handle, its own `lease-own`, a shared
/// virtual clock a pump thread moves while a publisher sleeps on it.
pub struct DiskHost<'w> {
    pub w: &'w Bucket,
    pub dir: PathBuf,
    pub clock: Arc<ManualClock>,
    pub name: String,
    pub backend: Backend,
    pub handle: Arc<FaultyStore>,
    pub own: Arc<MemLeaseOwn>,
    pub audit: TestAudit,
    pub unsynced_max: u64,
    pub one_clock: bool,
    pub call_cap: Duration,
    /// What the driver asked of the host, in order.
    pub events: Arc<Mutex<Vec<&'static str>>>,
    /// Runs at P4, before the engine opens (a rival writes the bucket).
    pub on_open: Option<Hook<'w>>,
    /// Runs at the start of each `quiesce` (the bucket moves on).
    pub on_quiesce: Option<Hook<'w>>,
    pub gen: u32,
    hint: Arc<MemSyncHint>,
    pump: Option<Pump>,
}

impl<'w> DiskHost<'w> {
    pub fn new(w: &'w Bucket, dir: &Path, name: &str, clock: Arc<ManualClock>) -> Self {
        let handle = w.bucket.handle(name);
        let backend = match &w.external {
            Some(real) => real.clone(),
            None => Backend::from_store(
                "import",
                PREFIX,
                handle.clone(),
                shared_rt().handle().clone(),
                fast_config(),
            )
            .expect("backend"),
        }
        .for_volume(&w.uuid());
        Self {
            w,
            dir: dir.to_path_buf(),
            clock,
            name: name.to_owned(),
            backend,
            handle,
            own: Arc::new(MemLeaseOwn::new()),
            audit: TestAudit::default(),
            unsynced_max: 1 << 30,
            one_clock: true,
            call_cap: Duration::from_secs(5),
            events: Arc::new(Mutex::new(Vec::new())),
            on_open: None,
            on_quiesce: None,
            gen: 0,
            hint: Arc::new(MemSyncHint::new()),
            pump: None,
        }
    }

    pub fn events(&self) -> Vec<&'static str> {
        lock(&self.events).clone()
    }

    fn note(&self, what: &'static str) {
        lock(&self.events).push(what);
    }
}

/// A virtual clock at the lease fixtures' wall time.
pub fn new_clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(TimeMs(BASE_WALL)))
}

impl AttachHost for DiskHost<'_> {
    fn unsynced_max(&self) -> u64 {
        self.unsynced_max
    }

    fn shares_one_clock(&self) -> bool {
        self.one_clock
    }

    fn lease_call_cap(&self) -> Duration {
        self.call_cap
    }

    fn acquire(&mut self, floor: AttachFloor) -> std::result::Result<Authority, ReconcileError> {
        self.note("acquire");
        // The earlier owner's lease is still on the bucket: time passes.
        if self.gen > 0 {
            self.clock.advance(Duration::from_secs(200));
        }
        self.gen += 1;
        self.pump
            .get_or_insert_with(|| Pump::start(self.clock.clone()));
        Acquirer::new(
            self.backend.clone(),
            self.w.crypto.meta().clone(),
            self.clock.clone(),
            self.w.uuid(),
            Owner {
                host: self.name.clone(),
                cluster: String::new(),
            },
            LeaseConfig::default(),
        )
        .acquire(floor, AcquireMode::Normal, self.own.clone(), &self.audit)
        .map_err(ReconcileError::Lease)
    }

    fn quiesce(&mut self) -> std::result::Result<(), ReconcileError> {
        self.note("quiesce");
        if let Some(f) = self.on_quiesce.as_mut() {
            f();
        }
        Ok(())
    }

    fn open(&mut self, auth: &Authority) -> std::result::Result<Opened, ReconcileError> {
        self.note("open");
        if let Some(f) = self.on_open.as_mut() {
            f();
        }
        let vol = LocalVolume::open(
            &self.dir,
            self.w.crypto.meta().clone(),
            build::store_options(Arc::new(RealFs)),
        )
        .map_err(|source| ReconcileError::Local {
            op: "open the volume",
            source,
        })?;
        let codec: Arc<dyn CommitCodec> = self.w.crypto.meta().clone();
        openable(&vol, codec.as_ref()).map_err(|detail| ReconcileError::Local {
            op: "the engine cannot open this state",
            source: Error::Corrupt {
                what: "local chain",
                detail,
            },
        })?;
        let publisher = Publisher::open(
            PublishDeps {
                backend: self.backend.clone(),
                auth: auth.clone(),
                clock: self.clock.clone(),
                commits: Arc::new(vol.clone()),
                codec: codec.clone(),
                dir: Arc::new(vol.clone()),
                gc: Arc::new(vol.clone()),
                local: Arc::new(NoObjects),
                admitted: Arc::new(Admitted::default()),
                hint: self.hint.clone(),
                points: Arc::new(NoPoints),
            },
            PublishConfig {
                unsynced_max: self.unsynced_max,
                inflight_budget: 32 << 20,
                workers: 2,
            },
        )
        .map_err(ReconcileError::Publish)?;
        let engine = Arc::new(DiskEngine::new(
            vol.clone(),
            codec,
            AuthorityState::epoch(auth),
        ));
        let _ = auth.set_waker(engine.waker());
        Ok(Opened {
            engine,
            hold: ControlHold::new(()),
            publisher,
            local: Arc::new(vol.clone()),
            dir: Arc::new(vol),
        })
    }

    // Not noted: the event lists of the tests that use this host do not name it.
    fn offline_failed(&mut self, _discarded: &lunix_sync::reconcile::Audit) {}
    fn abandon(&mut self, opened: Opened) {
        self.note("abandon");
        opened.publisher.shutdown();
    }
}

/// A `ClaimPoints` that runs a closure at every point; its `Err` is the
/// process death.
pub struct FnClaim<F>(pub F);

impl<F: Fn(&'static str) -> std::result::Result<(), Error>> ClaimPoints for FnClaim<F> {
    fn hit(&self, name: &'static str) -> std::result::Result<(), Error> {
        (self.0)(name)
    }
}

/// Runs the driver for `host` on its directory.
pub fn attach_host(
    host: &mut DiskHost<'_>,
    points: &dyn ReconcilePoints,
) -> std::result::Result<Attached, ReconcileError> {
    attach_host_with(host, points, &NoClaimPoints)
}

/// As `attach_host`, with the points of the EPOCH claim.
pub fn attach_host_with(
    host: &mut DiskHost<'_>,
    points: &dyn ReconcilePoints,
    claim_points: &dyn ClaimPoints,
) -> std::result::Result<Attached, ReconcileError> {
    let w = host.w;
    let (_, normal) = lunix_sync::backendadd::url::normalise(&w.url).expect("the bucket url");
    let backend = host.backend.clone();
    let dir = host.dir.clone();
    attach(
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
    )
}
