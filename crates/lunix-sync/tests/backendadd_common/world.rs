//! A local volume plus a bucket, a virtual clock and one lease host: what the
//! steps 0 to 3 run on. Included by the tests that need a lease, next to
//! `mod chain_common;`, `mod lease_common;` and `mod backendadd_common;`.
#![allow(dead_code)] // each test binary uses a part of the bench

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::backendadd_common::{open_space, FixedProbe, NoLive, NoLocal, Rig};
use crate::lease_common::{self, Host, TestAudit};
use lunix_format::CryptoMode;
use lunix_iface::store::PinUnion;
use lunix_s3::doctor::Verdict;
use lunix_sync::backendadd::testsupport::Internals as _;
use lunix_sync::backendadd::{AddConfig, AddDeps, AddError, BackendAdd, LeaseDeps, SwitchPins};
use lunix_sync::lease::{Authority, LeaseConfig, Owner};

pub struct W {
    pub local: Rig,
    pub lr: lease_common::Rig,
    pub host: Host,
}

impl W {
    pub fn new(mode: CryptoMode) -> Self {
        Self::of(Rig::new(mode, 3), mode)
    }

    pub fn of(local: Rig, mode: CryptoMode) -> Self {
        let lr = lease_common::Rig::new(mode);
        let host = lr.host("a");
        Self { local, lr, host }
    }

    pub fn deps(&self) -> LeaseDeps {
        LeaseDeps {
            lease: self.host.backend.clone(),
            data: self.lr.env.backend.clone(),
            codec: self.local.vol.crypto.meta().clone(),
            clock: self.lr.clock.clone(),
            owner: Owner {
                host: "a".to_owned(),
                cluster: String::new(),
            },
            config: LeaseConfig::default(),
            own: self.host.own.clone(),
            audit: Arc::new(TestAudit::default()),
        }
    }

    pub fn add_deps(&self) -> AddDeps {
        AddDeps {
            ports: self.local.ports(),
            probe: Arc::new(FixedProbe(Ok(Verdict::Authority))),
            space: open_space(),
            lease: self.deps(),
            holds: self.local.holds(),
            pins: Arc::new(SwitchPins::new(Arc::new(PinUnion::default()))),
            local: Arc::new(NoLocal),
            live: Arc::new(NoLive),
            flip: None,
            eviction: Arc::new(lunix_sync::backendadd::NoEviction),
        }
    }

    /// Runs `f` while the virtual clock is moved, for the calls that join a
    /// renewer sleeping on it (`release`, `abort`).
    pub fn pumped<T>(&self, f: impl FnOnce() -> T) -> T {
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut spins = 0u64;
                while !done.load(Ordering::SeqCst) {
                    self.lr.clock.advance(Duration::from_millis(50));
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

    /// A session for the rig's default request.
    pub fn session(&self) -> BackendAdd {
        self.session_with(self.local.config())
    }

    /// A session for `cfg`.
    pub fn session_with(&self, cfg: AddConfig) -> BackendAdd {
        BackendAdd::open(cfg, self.add_deps()).expect("open the session")
    }

    /// A session that has taken the lease (step 3).
    pub fn acquire(&self) -> Result<Leased, AddError> {
        self.acquire_with(self.local.config())
    }

    pub fn acquire_with(&self, cfg: AddConfig) -> Result<Leased, AddError> {
        let mut add = self.session_with(cfg);
        add.acquire_lease()?;
        Ok(Leased { add })
    }

    /// Stops a renewer whose sleeps are on virtual time.
    pub fn stop(&self, h: &Leased) {
        let finished = AtomicBool::new(false);
        let authority = h.authority().clone();
        std::thread::scope(|s| {
            s.spawn(|| {
                authority.stop_renewer();
                finished.store(true, Ordering::SeqCst);
            });
            let mut spins = 0u64;
            while !finished.load(Ordering::SeqCst) {
                self.lr.clock.advance(Duration::from_millis(50));
                std::thread::yield_now();
                spins += 1;
                assert!(spins < 10_000_000, "the renewer did not stop");
            }
        });
    }
}

/// A session whose lease is won.
#[derive(Debug)]
pub struct Leased {
    pub add: BackendAdd,
}

impl Leased {
    pub fn authority(&self) -> &Authority {
        self.add.authority().expect("the lease is held")
    }
}
