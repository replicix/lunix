//! The evidence a whole segment needs before the cache may drop its local
//! file (M12, plan rules 1 and 2, signed off 2026-12-09).
//!
//! The proof is by **ordered** checks, because the publisher uploads a
//! segment before the commit that names it is published, so "the bucket
//! holds it" alone says nothing about publication:
//!
//! 1. **Pins, no request.** Read the authority tip. Every local commit above
//!    it pins the segments it names (a FULL's `new_segments`, a DELTA's
//!    segment refs), whether or not `roots()` lists it. Every commit a
//!    `roots()` entry names pins its segments too.
//! 2. **One HEAD** with the local size, for every victim. Anything but "200
//!    and the same size" is [`Verdict::Unproven`]; a failed HEAD is an error
//!    (the caller ends its pass).
//! 3. **The pins again**, after the HEAD returned: the tip, the local commits
//!    above it and `roots()` are read afresh.
//!
//! Why it holds: the publisher uploads an object only after the commit that
//! names it is in the local store and pinned. A commit that names an uploaded
//! segment is therefore seen by step 3, unless it is at or below the tip
//! (published) or was discarded (garbage). The proof does not depend on any
//! commit naming the segment: a FULL names only its new segments and GC drops
//! old commits, so most segments are named by none.
//!
//! The caller takes its door ticket ([`TieredSegments::evict_ticket`]) before
//! calling [`Evidence::classify`], so a reset or a delete after the checks is
//! seen by the door. The HEAD is made with that ticket
//! ([`TieredSegments::prove`]), which keeps the proven size in it: the door
//! unlinks only a ticket that was proven, for the size it was proven for.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lunix_format::commit::{Commit, RefKind};
use lunix_format::{CommitSeq, SegId};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, PinSource};
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, Result};

use crate::tier::evict::EvictTicket;
use crate::tier::TieredSegments;

/// What pins a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinReason {
    /// A local commit above the authority tip names it: not published.
    AboveTip,
    /// A `roots()` entry (an unpublished FULL, a snapshot, a reader or a hold)
    /// names it.
    Root,
}

/// A pin, and whether it was found before or after the HEAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    /// What pins it.
    pub reason: PinReason,
    /// True when only the check after the HEAD found it.
    pub after_head: bool,
}

/// What the evidence says about one segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not pinned, and the bucket holds it at this size. The pins were read
    /// again after the HEAD.
    Evictable {
        /// The size the bucket reported (equal to the local size).
        size: u64,
    },
    /// A pin names it.
    Pinned(Pin),
    /// The bucket does not hold it at the local size (404 or another size).
    Unproven,
}

/// The evidence counters at one moment: one per distinct cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvidenceStats {
    /// Pinned by a commit above the tip, before the HEAD.
    pub pinned_above_tip: u64,
    /// Pinned by a `roots()` entry, before the HEAD.
    pub pinned_root: u64,
    /// Pinned only by the check after the HEAD.
    pub pinned_after_head: u64,
    /// HEADs sent.
    pub heads: u64,
    /// Segments the bucket does not hold at the local size.
    pub unproven: u64,
    /// Segments that passed every check.
    pub evictable: u64,
}

#[derive(Debug, Default)]
struct Counters {
    pinned_above_tip: AtomicU64,
    pinned_root: AtomicU64,
    pinned_after_head: AtomicU64,
    heads: AtomicU64,
    unproven: AtomicU64,
    evictable: AtomicU64,
}

fn bump(c: &AtomicU64) {
    // Relaxed: a statistic read by tests and status, ordering nothing.
    c.fetch_add(1, Ordering::Relaxed);
}

fn get(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

/// The pins, the HEAD and the pins again.
pub struct Evidence {
    tier: Arc<TieredSegments>,
    authority: Arc<dyn AuthorityState>,
    pins: Arc<dyn PinSource>,
    commits: Arc<dyn CommitStore>,
    codec: Arc<dyn CommitCodec>,
    counters: Counters,
}

impl std::fmt::Debug for Evidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Evidence")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl Evidence {
    /// The evidence over the tier (for the HEAD), the authority (the tip),
    /// the pin roots and the local commits.
    pub fn new(
        tier: Arc<TieredSegments>,
        authority: Arc<dyn AuthorityState>,
        pins: Arc<dyn PinSource>,
        commits: Arc<dyn CommitStore>,
        codec: Arc<dyn CommitCodec>,
    ) -> Self {
        Self {
            tier,
            authority,
            pins,
            commits,
            codec,
            counters: Counters::default(),
        }
    }

    /// The counters.
    pub fn stats(&self) -> EvidenceStats {
        let c = &self.counters;
        EvidenceStats {
            pinned_above_tip: get(&c.pinned_above_tip),
            pinned_root: get(&c.pinned_root),
            pinned_after_head: get(&c.pinned_after_head),
            heads: get(&c.heads),
            unproven: get(&c.unproven),
            evictable: get(&c.evictable),
        }
    }

    /// Every segment a commit names and may not be evicted: one read of the
    /// tip, the local commits above it and the roots.
    ///
    /// # Errors
    /// Any commit or root that cannot be read or authenticated: the pin set is
    /// then unknown, and the caller must not evict.
    fn pin_set(&self) -> Result<BTreeMap<SegId, PinReason>> {
        let mut set: BTreeMap<SegId, PinReason> = BTreeMap::new();
        let tip = self.authority.authority_tip();
        for info in self.commits.list()? {
            // No confirmed tip: every local commit is unpublished.
            if tip.is_some_and(|t| info.seq <= t) {
                continue;
            }
            for seg in self.segments_of(info.seq)? {
                set.entry(seg).or_insert(PinReason::AboveTip);
            }
        }
        for root in self.pins.roots()? {
            for seg in self.segments_of(root.commit_seq)? {
                // A segment already pinned above the tip keeps that reason.
                set.entry(seg).or_insert(PinReason::Root);
            }
        }
        Ok(set)
    }

    /// The segments commit `seq` names.
    fn segments_of(&self, seq: CommitSeq) -> Result<Vec<SegId>> {
        let bytes = self.commits.get(seq)?;
        match self.codec.open_commit(seq, &bytes)? {
            Commit::Full(f) => Ok(f.new_segments),
            Commit::Delta(d) => d
                .refs
                .iter()
                .filter(|r| r.kind == RefKind::Segment)
                .map(|r| {
                    SegId::from_raw(r.id).map_err(|_| Error::Corrupt {
                        what: "commit",
                        detail: "a delta names an invalid segment id",
                    })
                })
                .collect(),
            Commit::Epoch(_) | Commit::Config(_) | Commit::Transfer(_) => Ok(Vec::new()),
        }
    }

    /// The pin check alone (no request): the first half of
    /// [`classify`](Self::classify).
    ///
    /// # Errors
    /// As the pin set.
    pub fn pinned(&self, seg: SegId) -> Result<Option<PinReason>> {
        Ok(self.pin_set()?.get(&seg).copied())
    }

    /// Pins, one HEAD with `size` (the local size) made for `ticket`, pins
    /// again. The ticket keeps the proof only when the verdict is
    /// [`Verdict::Evictable`]: a segment pinned after the HEAD gives it up.
    ///
    /// # Errors
    /// The pin set could not be read, or the HEAD failed (anything but 200
    /// and 404): the caller ends its pass.
    pub fn classify(&self, ticket: &mut EvictTicket, size: u64) -> Result<Verdict> {
        let seg = ticket.seg();
        if let Some(reason) = self.pinned(seg)? {
            match reason {
                PinReason::AboveTip => bump(&self.counters.pinned_above_tip),
                PinReason::Root => bump(&self.counters.pinned_root),
            }
            return Ok(Verdict::Pinned(Pin {
                reason,
                after_head: false,
            }));
        }
        bump(&self.counters.heads);
        if !self.tier.prove(ticket, size)? {
            bump(&self.counters.unproven);
            return Ok(Verdict::Unproven);
        }
        if let Some(reason) = self.pinned(seg)? {
            ticket.forget_proof();
            bump(&self.counters.pinned_after_head);
            return Ok(Verdict::Pinned(Pin {
                reason,
                after_head: true,
            }));
        }
        bump(&self.counters.evictable);
        Ok(Verdict::Evictable { size })
    }
}
