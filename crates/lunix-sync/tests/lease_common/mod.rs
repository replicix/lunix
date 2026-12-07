//! Fixtures of the M6 lease tests: a bucket on the fault store, hosts that
//! share one virtual clock, an audit sink, and a helper that runs the real
//! EPOCH claim to obtain the confirmation token.
#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use lunix_format::lease::Lease;
use lunix_format::{CryptoMode, Epoch, TimeMs};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::sync::ControlCommits;
use lunix_iface::Error;
use lunix_s3::Backend;
use lunix_s3fault::FaultyStore;
use lunix_sync::chain::{Claimed, EpochClaim, NoPoints as NoClaimPoints};
pub use lunix_sync::lease::LeaseOwn;
use lunix_sync::lease::{
    AcquireError, AcquireMode, Acquirer, AttachFloor, AuditEvent, AuditSink, Authority,
    LeaseConfig, MemLeaseOwn, Owner,
};

use crate::chain_common::{volume_uuid, Builder, Env, FakeEngine, Vol};

pub const BASE_WALL: u64 = 1_800_000_000_000;

pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

pub fn floor(chain: u64, pins: u64) -> AttachFloor {
    AttachFloor {
        chain_epoch: Epoch(chain),
        pins_max_epoch: pins,
    }
}

/// Records audit events; refuses them when `fail` is set.
#[derive(Default)]
pub struct TestAudit {
    pub events: Mutex<Vec<AuditEvent>>,
    pub fail: AtomicBool,
}

impl AuditSink for TestAudit {
    fn record(&self, event: &AuditEvent) -> Result<(), Error> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(Error::Refused { why: "audit down" });
        }
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(event.clone());
        Ok(())
    }
}

/// One daemon: its own backend handle (own fault script) and own `lease-own`.
pub struct Host {
    pub name: String,
    pub backend: Backend,
    pub handle: Arc<FaultyStore>,
    pub own: Arc<MemLeaseOwn>,
    pub audit: TestAudit,
}

/// A bucket, a volume of one crypto mode, and the virtual clock every host shares.
pub struct Rig {
    pub vol: Vol,
    pub env: Env,
    pub clock: Arc<ManualClock>,
}

impl Rig {
    pub fn new(mode: CryptoMode) -> Self {
        Self {
            vol: Vol::new(mode, 21),
            env: Env::new(),
            clock: Arc::new(ManualClock::new(TimeMs(BASE_WALL))),
        }
    }

    pub fn host(&self, name: &str) -> Host {
        let (handle, backend) = self.env.other_backend(name);
        Host {
            name: name.to_owned(),
            backend,
            handle,
            own: Arc::new(MemLeaseOwn::new()),
            audit: TestAudit::default(),
        }
    }

    pub fn acquirer(&self, h: &Host) -> Acquirer {
        self.acquirer_with(h, LeaseConfig::default())
    }

    pub fn acquirer_with(&self, h: &Host, cfg: LeaseConfig) -> Acquirer {
        self.acquirer_on(h, cfg, self.clock.clone())
    }

    /// An acquirer whose clock is `clock` (another node's wall clock).
    pub fn acquirer_on(&self, h: &Host, cfg: LeaseConfig, clock: Arc<dyn Clock>) -> Acquirer {
        Acquirer::new(
            h.backend.clone(),
            self.vol.crypto.meta().clone(),
            clock,
            volume_uuid(),
            Owner {
                host: h.name.clone(),
                cluster: String::new(),
            },
            cfg,
        )
    }

    pub fn acquire(
        &self,
        h: &Host,
        floor: AttachFloor,
        mode: AcquireMode,
    ) -> Result<Authority, AcquireError> {
        self.acquirer(h)
            .acquire(floor, mode, h.own.clone(), &h.audit)
    }

    /// The lease object as the bucket holds it.
    pub fn read_lease(&self) -> Option<(Lease, Bytes)> {
        let key = self.env.backend.volume_key("lease").expect("key");
        match self.env.backend.get(&key, 1024) {
            Ok(g) => Some((
                self.vol.crypto.meta().open_lease(&g.body).expect("opens"),
                g.body,
            )),
            Err(Error::NotFound { .. }) => None,
            Err(e) => panic!("reading the lease: {e}"),
        }
    }

    /// Deletes the lease object behind every host's back (an operator).
    pub fn delete_lease(&self) {
        let key = self.env.backend.volume_key("lease").expect("key");
        let fence = lunix_iface::gc::DeleteFence {
            epoch: Epoch(0),
            valid_until: Duration::from_secs(1 << 40),
        };
        let out = self.env.backend.delete(&key, &fence).expect("delete");
        assert!(
            matches!(
                out,
                lunix_s3::DeleteOutcome::Deleted | lunix_s3::DeleteOutcome::AlreadyGone
            ),
            "{out:?}"
        );
    }

    /// Seeds a chain of three FULLs at epoch 1 on the bucket (the floor of the
    /// acquires that follow is `floor(1, 0)`), runs the real EPOCH claim for
    /// `a` (the caller confirms).
    pub fn claim(&self, h: &Host, a: &Authority) -> Claimed {
        self.try_claim(h, a).expect("the claim")
    }

    /// The EPOCH claim of `a`, whatever it answers.
    pub fn try_claim(
        &self,
        h: &Host,
        a: &Authority,
    ) -> Result<Claimed, lunix_sync::chain::ClaimError> {
        let mut b = Builder::new(self.vol.codec());
        b.fulls(3, 1);
        // Another host's chain may be there already (the seed is idempotent
        // only for the first call).
        if self.env.stored(0).is_none() {
            self.env.seed_all(&b);
        }
        let eng = FakeEngine::with_local(
            self.vol.codec(),
            &b,
            3,
            lunix_iface::sync::AuthorityState::epoch(a).0,
        );
        // The local chain is the bucket's (sealing is not deterministic in every mode).
        for seq in 0..=3 {
            eng.push_local(seq, &self.env.stored(seq).expect("seeded commit"));
        }
        let hold = eng.hold().expect("hold");
        let mut c = EpochClaim::new(
            &eng,
            &h.backend,
            self.vol.codec(),
            &NoClaimPoints,
            volume_uuid(),
            lunix_iface::sync::AuthorityState::epoch(a),
        );
        c.claim(&hold, &eng.tip())
    }

    /// The claim, then the confirmation of the authority.
    pub fn claim_and_confirm(&self, h: &Host, a: &Authority) -> Claimed {
        let claimed = self.claim(h, a);
        a.confirm(claimed.token()).expect("confirm");
        claimed
    }

    pub fn acquirer_points(
        &self,
        h: &Host,
        points: Arc<dyn lunix_sync::lease::LeasePoints>,
    ) -> Acquirer {
        self.acquirer(h).with_points(points)
    }
}

pub const MODES: [CryptoMode; 3] = [
    CryptoMode::Encrypted,
    CryptoMode::Integrity,
    CryptoMode::Plain,
];

/// Steps the shared clock `poll` at a time, each time waiting until the one
/// sleeping thread is asleep again (its `calls` of `lease` GETs reached what
/// it has to have made), until `done` is set. Returns the virtual seconds spent.
pub fn drive(
    clock: &ManualClock,
    handle: &FaultyStore,
    poll: Duration,
    done: &AtomicBool,
    max_steps: u64,
) -> u64 {
    let mut total = 0u64;
    for gets in (1usize..).take(usize::try_from(max_steps).unwrap_or(usize::MAX)) {
        // Wait until the thread has made `gets` reads and sleeps again, or is done.
        let mut spins = 0u64;
        while !done.load(Ordering::SeqCst)
            && !(handle.calls(lunix_s3fault::OpKind::Get, "lease") >= gets && clock.sleepers() == 1)
        {
            spins += 1;
            assert!(spins < 200_000_000, "the thread never slept");
            std::thread::yield_now();
        }
        if done.load(Ordering::SeqCst) {
            return total;
        }
        clock.advance(poll);
        total += poll.as_secs();
    }
    panic!("not done after {max_steps} steps");
}

/// A hook that fails at one named point, once.
pub struct FailAt {
    pub name: &'static str,
    pub fired: AtomicBool,
}

impl FailAt {
    pub fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            fired: AtomicBool::new(false),
        })
    }
}

impl lunix_sync::lease::LeasePoints for FailAt {
    fn hit(&self, name: &'static str) -> Result<(), Error> {
        if name == self.name && !self.fired.swap(true, Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        Ok(())
    }
}
