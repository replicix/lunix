//! S3-FIFO and segment eviction (M12).
//!
//! This file holds the [`Policy`] trait and the [`Victim`] it hands out; the
//! one implementation is [`S3Fifo`]. The policy is memory only: nothing on
//! disk or in the bucket depends on it, so replacing it is a code change.

mod cache;
mod evidence;
pub mod marks;
pub mod restart;
mod s3fifo;
mod segment;
mod steps;
mod trickle;

pub use cache::{CacheConfig, CacheEvictor, CacheStats};
pub use evidence::{Evidence, EvidenceStats, Pin, PinReason, PinSet, Verdict};
pub use s3fifo::{S3Fifo, FREQ_MAX, PROMOTE_MIN};
pub use segment::{SegmentConfig, SegmentEvictor, SegmentStats};
pub use steps::{EvictCacheStep, EvictConfig, EvictGuard, EvictStats, EvictSyncedStep, Evictor};

use crate::slab::Origin;

/// What this volume does with its local copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The bucket is the store: clean cache and synced segments may be dropped.
    Cache,
    /// The local disk is the store: nothing is evicted.
    Store,
}

impl Role {
    /// The role a name stands for. Only `cache` is `Cache`: an unknown or
    /// missing name is `Store`, the side that evicts nothing (Fable N4).
    pub fn from_name(name: &str) -> Self {
        if name == "cache" {
            Self::Cache
        } else {
            Self::Store
        }
    }
}

/// Which queue a victim left (so `requeue` can put it back).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Small,
    Main,
}

/// An entry the policy has chosen to evict. The caller either frees it or, if
/// it cannot be freed now, hands it back with [`Policy::requeue`].
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a victim that is not freed must go back with Policy::requeue"]
pub struct Victim<K> {
    key: K,
    bytes: u64,
    freq: u8,
    lane: Lane,
}

impl<K: Copy> Victim<K> {
    /// The evicted key.
    pub fn key(&self) -> K {
        self.key
    }

    /// The size the key was inserted with.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// A cache replacement policy over keys of one granularity. ([`S3Fifo`] also
/// needs `Hash` and `Send` of its key; the order bound is the trait's.) It tracks sizes
/// and heat only; it never touches the data.
pub trait Policy<K: Copy + Ord>: Send {
    /// Start tracking `k` with `bytes` (a zero size counts as one byte).
    /// A demand insert of a key the ghost remembers goes to the main queue;
    /// a prefetch insert always goes to the small queue. A key that is
    /// already tracked is counted as a hit and its size is updated.
    fn insert(&mut self, k: K, bytes: u64, origin: Origin);

    /// Record a hit. False: the key is not tracked.
    fn touch(&mut self, k: &K) -> bool;

    /// Pop one victim, or `None` when nothing is tracked.
    fn evict(&mut self) -> Option<Victim<K>>;

    /// Forget a key without leaving a ghost record. True: it was tracked.
    fn remove(&mut self, k: &K) -> bool;

    /// A victim that cannot be evicted now: back at the tail of the queue it
    /// came from, with the frequency it had, and its ghost record dropped. A
    /// victim whose key was inserted again meanwhile is dropped.
    fn requeue(&mut self, v: Victim<K>);

    /// Forget everything, ghost included.
    fn clear(&mut self);

    /// Number of tracked (resident) keys.
    fn len(&self) -> usize;

    /// True when no key is tracked.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Sum of the sizes of the tracked keys.
    fn bytes(&self) -> u64;
}
