//! The real `lunix-space` gate over a simulated file system, for the tests
//! that must not script the throttle state: the ledger fills from what the
//! engine writes and the gate leaves `Open` by its own rules. Included by path
//! next to `mod backendadd_common;`.
#![allow(dead_code)] // each test binary uses a part of the bench

use std::sync::Arc;
use std::time::Duration;

use lunix_format::local::{FreeFloor, OnFull, SpaceSettings};
use lunix_iface::clock::ManualClock;
use lunix_iface::space::{SpaceGate, ThrottleState};
use lunix_space::{LunixSpace, SimFs, SpaceConfig};

/// The simulated file system: the limit is this less the gate's reserve, and
/// the paced band starts at half of it.
pub const TOTAL: u64 = 4 << 20;

pub struct Real {
    pub gate: Arc<LunixSpace>,
    pub fs: Arc<SimFs>,
}

impl Real {
    /// A gate that refuses at once when full (`on_full = error`).
    pub fn new(clock: Arc<ManualClock>) -> Self {
        Self::with(clock, OnFull::Error, None)
    }

    /// A gate that parks a write that does not fit for `full_timeout` of the
    /// manual clock.
    pub fn waiting(clock: Arc<ManualClock>, full_timeout: Duration) -> Self {
        let ms = u64::try_from(full_timeout.as_millis()).expect("ms");
        Self::with(clock, OnFull::Wait, Some(ms))
    }

    fn with(clock: Arc<ManualClock>, on_full: OnFull, full_timeout_ms: Option<u64>) -> Self {
        let mut cfg = SpaceConfig::new(SpaceSettings {
            free_floor: FreeFloor::Bytes(0),
            on_full,
            full_timeout_ms,
            cache_max: None,
            cache_max_percent: None,
            headroom: 0,
        });
        cfg.segment_size = 64 << 10;
        // The test moves the manual clock and refreshes the file system itself.
        cfg.background_timers = false;
        let fs = Arc::new(SimFs::new(TOTAL, 0));
        let gate = LunixSpace::new(cfg, fs.clone(), clock).expect("the real gate");
        fs.attach(&gate);
        Self { gate, fs }
    }

    pub fn state(&self) -> ThrottleState {
        self.gate.snapshot().throttle.state
    }

    pub fn used(&self) -> u64 {
        self.gate.snapshot().used()
    }
}
