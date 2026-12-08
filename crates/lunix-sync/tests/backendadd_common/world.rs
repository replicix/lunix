//! A local volume plus a bucket, a virtual clock and one lease host: what the
//! steps 0 to 3 run on. Included by the tests that need a lease, next to
//! `mod chain_common;`, `mod lease_common;` and `mod backendadd_common;`.
#![allow(dead_code)] // each test binary uses a part of the bench

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::backendadd_common::Rig;
use crate::lease_common::{self, Host, TestAudit};
use lunix_format::CryptoMode;
use lunix_sync::backendadd::{AddError, LeaseDeps, LeaseHolder};
use lunix_sync::lease::{LeaseConfig, Owner};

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

    pub fn acquire(&self) -> Result<LeaseHolder, AddError> {
        LeaseHolder::acquire(&self.local.config(), &self.local.ports(), &self.deps())
    }

    /// Stops a renewer whose sleeps are on virtual time.
    pub fn stop(&self, h: &LeaseHolder) {
        let finished = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                h.authority().stop_renewer();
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
