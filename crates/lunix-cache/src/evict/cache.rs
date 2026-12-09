//! Slab-entry eviction (M12, design section 4): the `EvictCache` pass.
//!
//! Accounting is by file, not by entry. `Slab::remove` drops the index entry
//! and writes a tombstone but releases nothing; bytes come back only when
//! `maintain_step` deletes a file with no live entry or rewrites one below
//! 25 % live, so the pass reports **released** bytes (the drop of the slab's
//! file bytes and of the sidecar bytes), never the bytes of the victims.
//!
//! # One pass, `evict(need)`
//!
//! 1. A volume whose bucket is not trusted (`remote_trusted` false, Q12), or
//!    that has no slab, frees nothing: a slab entry is the only copy of its
//!    extent while the bucket cannot be relied on.
//! 2. Victims leave the policy in its order and are removed from the slab
//!    until the **removed** bytes reach `need` (Fable S6) or the policy is
//!    empty. The plain `maintain_step` runs once per `batch_bytes` removed,
//!    not after every victim (Fable N3).
//! 3. A plain step runs until `need` is released or the slab is idle.
//! 4. Only when the removed bytes reached `need` and the released bytes did
//!    not, the **forced** step copies the sparsest files until they do (the
//!    only way to get bytes back from files that hold 25 % hot entries). With
//!    the policy empty nothing is forced: the bytes are live and not ours.
//! 5. Still short: drop the sidecars of evicted segments (Fable M2), lowest
//!    id first, never one that a retained local commit names (`catch_up`
//!    reads those at open). The inventory record stays; a later footer read
//!    is an authenticated ranged GET.
//!
//! Released bytes are measured as the drop of the file figures, so an insert
//! that races the pass makes them smaller, never larger: the pass then does
//! more work, not less.
//!
//! # Locks
//!
//! The policy mutex guards one queue operation and is a leaf: it is never
//! held across a slab, inventory or sidecar call, nor around the space gate.
//! `touch` only tries it, because it runs on read threads.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use lunix_format::SegId;
use lunix_iface::space::Freed;
use lunix_iface::{Error, Result};

use crate::inventory::State;
use crate::slab::entry::Key;
use crate::slab::{Maintained, Origin, Slab};
use crate::tier::TieredSegments;

use super::{restart, Policy, S3Fifo};

/// What the caller names; there are no defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    /// Entry bytes removed between two plain `maintain_step` calls, and the
    /// bytes an urgent pass frees beyond what was asked (the "one batch" of
    /// Fable S5). Above zero.
    pub batch_bytes: u64,
}

/// The pass's counters at one moment: one per distinct cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Passes started.
    pub passes: u64,
    /// Passes that did nothing: the bucket is not trusted.
    pub refused_untrusted: u64,
    /// Passes that did nothing: no slab.
    pub refused_no_slab: u64,
    /// Entries removed from the slab.
    pub evicted: u64,
    /// Victims the slab no longer held.
    pub victim_gone: u64,
    /// Plain maintain steps that reclaimed a file.
    pub plain_steps: u64,
    /// Forced maintain steps that reclaimed a file.
    pub forced_steps: u64,
    /// Sidecars dropped.
    pub sidecars_dropped: u64,
    /// Sidecar reclaims that ended early on an error after some bytes were
    /// released.
    pub sidecar_failures: u64,
}

#[derive(Debug, Default)]
struct Counters {
    passes: AtomicU64,
    refused_untrusted: AtomicU64,
    refused_no_slab: AtomicU64,
    evicted: AtomicU64,
    victim_gone: AtomicU64,
    plain_steps: AtomicU64,
    forced_steps: AtomicU64,
    sidecars_dropped: AtomicU64,
    sidecar_failures: AtomicU64,
}

fn bump(c: &AtomicU64) {
    // Relaxed: a statistic, ordering nothing.
    c.fetch_add(1, Ordering::Relaxed);
}

fn get(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

fn lock(m: &Mutex<S3Fifo<Key>>) -> MutexGuard<'_, S3Fifo<Key>> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The slab-entry pass.
pub struct CacheEvictor {
    tier: std::sync::Arc<TieredSegments>,
    cfg: CacheConfig,
    policy: Mutex<S3Fifo<Key>>,
    counters: Counters,
}

impl std::fmt::Debug for CacheEvictor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheEvictor")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl CacheEvictor {
    /// The pass over `tier`, its policy rebuilt from the slab's entries
    /// ([`restart::slab_policy`]).
    ///
    /// # Errors
    /// `Invalid` for a zero `batch_bytes`.
    pub fn new(tier: std::sync::Arc<TieredSegments>, cfg: CacheConfig) -> Result<Self> {
        if cfg.batch_bytes == 0 {
            return Err(Error::Invalid {
                why: "the cache batch must be above zero bytes",
            });
        }
        let policy = restart::slab_policy(&tier);
        Ok(Self {
            tier,
            cfg,
            policy: Mutex::new(policy),
            counters: Counters::default(),
        })
    }

    /// The batch, in bytes.
    pub fn batch_bytes(&self) -> u64 {
        self.cfg.batch_bytes
    }

    /// The counters.
    pub fn stats(&self) -> CacheStats {
        let c = &self.counters;
        CacheStats {
            passes: get(&c.passes),
            refused_untrusted: get(&c.refused_untrusted),
            refused_no_slab: get(&c.refused_no_slab),
            evicted: get(&c.evicted),
            victim_gone: get(&c.victim_gone),
            plain_steps: get(&c.plain_steps),
            forced_steps: get(&c.forced_steps),
            sidecars_dropped: get(&c.sidecars_dropped),
            sidecar_failures: get(&c.sidecar_failures),
        }
    }

    /// Entries the policy tracks.
    pub fn tracked(&self) -> usize {
        lock(&self.policy).len()
    }

    /// An extent was stored in the slab.
    pub fn inserted(&self, key: Key, bytes: u64, origin: Origin) {
        lock(&self.policy).insert(key, bytes, origin);
    }

    /// A lookup was served from the slab. The lock is only tried: a hit lost to
    /// contention costs one frequency step, and a read thread never waits.
    pub fn slab_hit(&self, key: &Key) {
        if let Ok(mut p) = self.policy.try_lock() {
            let _tracked = p.touch(key);
        }
    }

    /// The entry was removed by someone else.
    pub fn removed(&self, key: &Key) {
        lock(&self.policy).remove(key);
    }

    /// The cache was reset.
    pub fn reset(&self) {
        lock(&self.policy).clear();
    }

    fn pop(&self) -> Option<super::Victim<Key>> {
        lock(&self.policy).evict()
    }

    /// Frees about `need` bytes from the slab and the sidecars. `keep` is
    /// called only when sidecars must be dropped: the segments a retained
    /// local commit names, whose sidecars stay. Returns the released bytes.
    ///
    /// # Errors
    /// The host error of a slab step, a sidecar removal or the listing, or
    /// `keep`'s error (the sidecars are then not touched). What was released
    /// before the error stays released.
    pub fn evict(&self, need: u64, keep: &dyn Fn() -> Result<BTreeSet<SegId>>) -> Result<Freed> {
        bump(&self.counters.passes);
        if need == 0 {
            return Ok(Freed(0));
        }
        if !self.tier.status().remote_trusted {
            bump(&self.counters.refused_untrusted);
            return Ok(Freed(0));
        }
        let Some(slab) = self.tier.slab() else {
            bump(&self.counters.refused_no_slab);
            return Ok(Freed(0));
        };
        let start = slab.stats().file_bytes;
        let released = |slab: &Slab| start.saturating_sub(slab.stats().file_bytes);

        let mut removed = 0u64;
        let mut since_step = 0u64;
        while removed < need {
            let Some(victim) = self.pop() else { break };
            if !slab.remove(&victim.key()) {
                bump(&self.counters.victim_gone);
                continue;
            }
            bump(&self.counters.evicted);
            removed = removed.saturating_add(victim.bytes());
            since_step = since_step.saturating_add(victim.bytes());
            if since_step >= self.cfg.batch_bytes {
                since_step = 0;
                self.plain(slab)?;
            }
        }

        // Each non-idle step reclaims a different file, so the files bound it.
        let bound = slab.stats().files.saturating_add(1);
        for _ in 0..bound {
            if released(slab) >= need || !self.plain(slab)? {
                break;
            }
        }
        if removed >= need {
            for _ in 0..bound {
                let short = need.saturating_sub(released(slab));
                if short == 0 {
                    break;
                }
                match slab.maintain_step_forced(short)? {
                    Maintained::Idle => break,
                    Maintained::Deleted { .. } | Maintained::Rewritten { .. } => {
                        bump(&self.counters.forced_steps);
                    }
                }
            }
        }
        let mut total = released(slab);
        if total < need {
            let mut dropped = 0u64;
            let r = self.drop_sidecars(need - total, keep, &mut dropped);
            total = total.saturating_add(dropped);
            if let Err(e) = r {
                // What the slab and the sidecars already released stays
                // counted, or the gate would under-count the step (Fable D-N2).
                if total == 0 {
                    return Err(e);
                }
                bump(&self.counters.sidecar_failures);
                tracing::warn!(error = %e, freed = total, "evict: the sidecar reclaim stopped early");
            }
        }
        Ok(Freed(total))
    }

    /// One plain maintain step. True when it reclaimed a file.
    fn plain(&self, slab: &Slab) -> Result<bool> {
        match slab.maintain_step()? {
            Maintained::Idle => Ok(false),
            Maintained::Deleted { .. } | Maintained::Rewritten { .. } => {
                bump(&self.counters.plain_steps);
                Ok(true)
            }
        }
    }

    /// Drops the sidecars of evicted segments, lowest id first, until `want`
    /// bytes are released or none may go. `dropped` gets the bytes released,
    /// also when an error ends the loop.
    fn drop_sidecars(
        &self,
        want: u64,
        keep: &dyn Fn() -> Result<BTreeSet<SegId>>,
        dropped: &mut u64,
    ) -> Result<()> {
        let (Some(sidecars), Some(inventory)) = (self.tier.sidecars(), self.tier.inventory())
        else {
            return Ok(());
        };
        let ids = sidecars.ids();
        if ids.is_empty() {
            return Ok(());
        }
        // Local files first: an eviction in flight (record written, file not
        // yet unlinked) is then in `local` and skipped.
        let local: BTreeSet<SegId> = {
            use lunix_iface::store::SegmentStore;
            self.tier.list_local()?.into_iter().map(|s| s.seg).collect()
        };
        let evicted: BTreeSet<SegId> = inventory
            .entries()
            .into_iter()
            .filter(|(_, e)| e.state == State::Evicted)
            .map(|(seg, _)| seg)
            .collect();
        let named = keep()?;
        for id in ids {
            if *dropped >= want {
                break;
            }
            if !evicted.contains(&id) || local.contains(&id) || named.contains(&id) {
                continue;
            }
            let before = sidecars.stats().bytes;
            if sidecars.remove(id)? {
                bump(&self.counters.sidecars_dropped);
                *dropped = (*dropped).saturating_add(before.saturating_sub(sidecars.stats().bytes));
            }
        }
        Ok(())
    }
}
