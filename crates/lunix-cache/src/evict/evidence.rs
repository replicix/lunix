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
//! What it does not cover: a commit created **after** step 3 that names a
//! segment that is already published (a compaction output whose re-hints the
//! coordinator defers is named by every cut until its moves are applied). Such
//! a segment is not pinned, so it may be evicted; the publisher then does not
//! need to send it only because its own bookkeeping (`present`) remembers it.
//! That safety lives in the publisher, not here (lead carry before M16 arms
//! eviction).
//!
//! The pin set is built once per pass and once more after the last HEAD of
//! each batch ([`Evidence::pin_set`], [`Evidence::classify_with`],
//! [`Evidence::confirm`]), not per victim: one read after the last HEAD is
//! after every HEAD of the batch, so the order above holds for each member.
//! [`Evidence::classify`] is the one-victim form of all three.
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

/// The segments a commit names and may not be evicted, as of one reading.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PinSet(BTreeMap<SegId, PinReason>);

impl PinSet {
    /// Why `seg` is pinned, if it is.
    pub fn reason(&self, seg: SegId) -> Option<PinReason> {
        self.0.get(&seg).copied()
    }

    /// Segments pinned.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when nothing is pinned.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What the evidence says about one segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not pinned, and the bucket holds it at this size. From
    /// [`Evidence::classify_with`] this stands until [`Evidence::confirm`]
    /// has read the pins again after the batch's last HEAD.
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
    /// tip, the local commits above it and the roots. With no confirmed tip
    /// every local commit pins (stricter than design 5.1, which asks for a tip).
    ///
    /// # Errors
    /// Any commit or root that cannot be read or authenticated: the pin set is
    /// then unknown, and the caller must not evict.
    pub fn pin_set(&self) -> Result<PinSet> {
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
        Ok(PinSet(set))
    }

    /// Every segment a retained local commit names, at or below the tip as
    /// well (the cache pass keeps the sidecar of each: recover's `catch_up`
    /// reads them at open).
    ///
    /// # Errors
    /// A commit that cannot be listed, read or authenticated.
    pub fn local_commit_segments(&self) -> Result<std::collections::BTreeSet<SegId>> {
        let mut set = std::collections::BTreeSet::new();
        for info in self.commits.list()? {
            set.extend(self.segments_of(info.seq)?);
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
        Ok(self.pin_set()?.reason(seg))
    }

    /// Pins (read by the caller, once for many victims), then one HEAD with
    /// `size` (the local size) made for `ticket`. A pinned victim costs no
    /// request. [`Verdict::Evictable`] is provisional: the caller reads the
    /// pins again after the last HEAD of its batch with
    /// [`confirm`](Self::confirm) and evicts only what that leaves.
    ///
    /// # Errors
    /// The HEAD failed (anything but 200 and 404): the caller ends its pass.
    pub fn classify_with(
        &self,
        ticket: &mut EvictTicket,
        size: u64,
        pins: &PinSet,
    ) -> Result<Verdict> {
        let seg = ticket.seg();
        if let Some(reason) = pins.reason(seg) {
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
        Ok(Verdict::Evictable { size })
    }

    /// The pins again, after the last HEAD of a batch: every ticket whose
    /// segment is named now gives its proof up. Returns those segments.
    ///
    /// # Errors
    /// The pin set could not be read: nothing may be evicted, and the caller
    /// puts the whole batch back.
    pub fn confirm<'a>(
        &self,
        tickets: impl IntoIterator<Item = &'a mut EvictTicket>,
    ) -> Result<BTreeMap<SegId, PinReason>> {
        let pins = self.pin_set()?;
        let mut now = BTreeMap::new();
        for ticket in tickets {
            if let Some(reason) = pins.reason(ticket.seg()) {
                ticket.forget_proof();
                bump(&self.counters.pinned_after_head);
                now.insert(ticket.seg(), reason);
            } else {
                bump(&self.counters.evictable);
            }
        }
        Ok(now)
    }

    /// Pins, one HEAD, pins again: [`pin_set`](Self::pin_set),
    /// [`classify_with`](Self::classify_with) and [`confirm`](Self::confirm)
    /// for one victim. The ticket keeps the proof only when the verdict is
    /// [`Verdict::Evictable`].
    ///
    /// # Errors
    /// The pin set could not be read, or the HEAD failed.
    pub fn classify(&self, ticket: &mut EvictTicket, size: u64) -> Result<Verdict> {
        let pins = self.pin_set()?;
        let verdict = self.classify_with(ticket, size, &pins)?;
        if matches!(verdict, Verdict::Evictable { .. }) {
            if let Some(reason) = self.confirm([&mut *ticket])?.remove(&ticket.seg()) {
                return Ok(Verdict::Pinned(Pin {
                    reason,
                    after_head: true,
                }));
            }
        }
        Ok(verdict)
    }
}
