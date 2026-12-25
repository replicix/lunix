//! [`TwoHosts`] (M16 run G): hosts over one [`TestBucket`], each with its own
//! scratch directory, [`HostBucket`] (fault script, clock offset, hold gate)
//! and one manual clock they share.
//!
//! The hosts are the **origin** (host 0, where a volume is made and gets its
//! backend) and the two importing hosts `a` (host 1) and `b` (host 2), which
//! take the volume over in turn. The clock is the one of every engine, lease
//! and client a test builds from [`TwoHosts::clock`]; [`TwoHosts::advance`]
//! moves it for all of them at once.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::TimeMs;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_s3fault::PartitionMode;
use lunix_sync::lease::LeaseConfig;

use super::{HostBucket, HostId, Scratch, TestBucket};
use crate::stack::LeaseMode;

/// The wall time the shared clock starts at (milliseconds).
pub const START_WALL_MS: u64 = 1_700_000_000_000;

/// How a host takes the lease from the previous holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Takeover {
    /// The previous holder is gone without releasing: the clock moves past
    /// the lease's validity and the next attach steals it (another host never
    /// holds the proof that would let a plain attach take it).
    Expire,
    /// The audited `--steal`: no waiting.
    Steal,
}

/// The origin host and two importing hosts over one bucket.
pub struct TwoHosts {
    bucket: TestBucket,
    clock: Arc<ManualClock>,
    scratch: Scratch,
    lease: LeaseConfig,
}

impl std::fmt::Debug for TwoHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TwoHosts").finish_non_exhaustive()
    }
}

impl TwoHosts {
    /// An empty bucket, a clock at [`START_WALL_MS`], and a scratch directory
    /// per host. The lease constants are long (a day) so that a test that
    /// moves the clock by minutes never lets a lease run out by accident;
    /// [`takeover`](Self::takeover) moves past them on purpose.
    ///
    /// # Panics
    /// When the scratch directories cannot be made.
    pub fn new(name: &str) -> Self {
        let this = Self {
            bucket: TestBucket::new(),
            clock: Arc::new(ManualClock::new(TimeMs(START_WALL_MS))),
            scratch: Scratch::new(name),
            lease: LeaseConfig {
                ttl: Duration::from_secs(86_400),
                renew: Duration::from_secs(3_600),
                skew_allowance: Duration::from_secs(10),
                fence_grace: Duration::from_secs(30),
            },
        };
        for h in 0..3u8 {
            std::fs::create_dir_all(this.dir_of(HostId(h))).expect("a host directory");
        }
        this
    }

    /// The shared bucket.
    pub fn bucket(&self) -> &TestBucket {
        &self.bucket
    }

    /// The origin host (host 0).
    pub fn origin(&self) -> HostBucket {
        self.bucket.host(HostId(0))
    }

    /// The first importing host (host 1).
    pub fn a(&self) -> HostBucket {
        self.bucket.host(HostId(1))
    }

    /// The second importing host (host 2).
    pub fn b(&self) -> HostBucket {
        self.bucket.host(HostId(2))
    }

    /// The scratch directory of `host`: its volumes and imports live here.
    pub fn dir(&self, host: &HostBucket) -> PathBuf {
        self.dir_of(host.id())
    }

    fn dir_of(&self, id: HostId) -> PathBuf {
        self.scratch.path().join(id.name())
    }

    /// The scratch root.
    pub fn root(&self) -> &Path {
        self.scratch.path()
    }

    /// The clock every host runs on.
    pub fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    /// The manual clock itself.
    pub fn manual(&self) -> &Arc<ManualClock> {
        &self.clock
    }

    /// Moves the shared clock.
    pub fn advance(&self, by: Duration) {
        self.clock.advance(by);
    }

    /// The lease constants the hosts run with.
    pub fn lease_config(&self) -> LeaseConfig {
        self.lease
    }

    /// Prepares the next holder and returns its attach mode: with
    /// [`Takeover::Expire`] the clock first moves past the validity of a lease
    /// nobody renews (a host that stopped).
    pub fn takeover(&self, mode: Takeover) -> LeaseMode {
        match mode {
            Takeover::Expire => {
                self.advance(self.lease.ttl + self.lease.skew_allowance + Duration::from_secs(1));
                LeaseMode::Steal
            }
            Takeover::Steal => LeaseMode::Steal,
        }
    }

    /// The `--steal` attach mode (no clock movement).
    pub fn steal(&self) -> LeaseMode {
        self.takeover(Takeover::Steal)
    }

    /// Cuts `host` off from the bucket (or heals it): every request that
    /// starts times out and has no effect. The other hosts are not touched.
    pub fn partition(&self, host: &HostBucket, on: bool) {
        if on {
            host.store().partition(
                Duration::ZERO,
                Duration::from_secs(u64::MAX / 4),
                PartitionMode::Before,
            );
        } else {
            host.store().heal();
        }
    }
}

#[cfg(test)]
#[path = "twohosts_tests.rs"]
mod tests;
