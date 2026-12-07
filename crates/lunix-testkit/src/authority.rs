//! A settable [`AuthorityState`] for the engine's async tests (plan 02 M8).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, WriteSeq};
use lunix_iface::sync::{AuthorityState, FenceState};

/// An authority whose figures a test sets. It starts `Live` at the epoch it
/// is built with, with no lease end and nothing published.
#[derive(Debug)]
pub struct FakeAuthority {
    epoch: AtomicU64,
    fence: Mutex<FenceState>,
}

impl FakeAuthority {
    /// An authority at `epoch`, `Live`.
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch: AtomicU64::new(epoch),
            fence: Mutex::new(FenceState::Live),
        }
    }

    /// Sets the owner epoch.
    pub fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Release);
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
        None
    }

    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }

    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}
