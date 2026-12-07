//! A settable [`AuthorityState`] for the engine's async tests (plan 02 M8).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, WriteSeq};
use lunix_iface::sync::{AuthorityState, FenceState};

/// An authority whose figures a test sets. It starts `Live` at the epoch it
/// is built with, with no lease end (until `set_valid_until`) and nothing
/// published.
#[derive(Debug)]
pub struct FakeAuthority {
    epoch: AtomicU64,
    fence: Mutex<FenceState>,
    valid_until: Mutex<Option<Duration>>,
}

impl FakeAuthority {
    /// An authority at `epoch`, `Live`.
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch: AtomicU64::new(epoch),
            fence: Mutex::new(FenceState::Live),
            valid_until: Mutex::new(None),
        }
    }

    /// Sets the owner epoch.
    pub fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Release);
    }

    /// Sets the end of the lease on the engine's monotonic clock (`None`: no
    /// end, as without a backend).
    pub fn set_valid_until(&self, end: Option<Duration>) {
        *self.valid_until.lock().unwrap_or_else(|p| p.into_inner()) = end;
    }

    /// Sets the lease state.
    pub fn set_fence(&self, state: FenceState) {
        *self.fence.lock().unwrap_or_else(|p| p.into_inner()) = state;
    }
}

impl AuthorityState for FakeAuthority {
    fn epoch(&self) -> Epoch {
        Epoch(self.epoch.load(Ordering::Acquire))
    }

    fn fence(&self) -> FenceState {
        *self.fence.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn valid_until(&self) -> Option<Duration> {
        *self.valid_until.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }

    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}
