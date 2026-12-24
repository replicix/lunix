//! The whole-segment eviction pass (M12, design sections 3, 5 and 6): which
//! local sealed segments the cache drops, in the policy's order, with the
//! evidence of [`Evidence`] and the durable door of
//! [`TieredSegments::evict_prepare`] / [`evict_commit_permitted`](TieredSegments::evict_commit_permitted).
//!
//! # One pass
//!
//! 1. Only a volume with a backend, the role `Cache` and a `Live` lease evicts (Fable S2): the
//!    pass returns `Freed(0)` and touches nothing otherwise, with no HEAD.
//! 2. The policy is diffed against `list_local()` (Fable M3): ids it does not
//!    know are inserted in id order as demand inserts, ids that are gone are
//!    removed. No event announces a new segment, so a write-mostly volume
//!    that is never read is still tracked and evicted.
//! 3. Victims are popped one at a time. One whose segment has a delete mark,
//!    or an unproven memo (memory only), gets no request. The memo holds while
//!    its time has not come **and** the authority tip is the one the pass that
//!    set it started with: a segment asked before its upload lands is asked
//!    again after the next publish. The memo only saves requests. For each
//!    other victim the door ticket is taken **first**, then the evidence runs
//!    (pins, one HEAD, pins again). The proven ones form a batch of `batch`,
//!    which the door makes durable with one inventory rewrite and unlinks.
//!    Every victim that cannot go in this pass (mark, memo, pinned, unproven,
//!    a failed step, a cap, a door skip) is **set aside**, out of the policy,
//!    and handed back to its queue when the pass ends, however it ends. Put
//!    back at once, the pinned of the small queue would be popped again and
//!    again and the main queue never reached.
//! 4. The pass ends when `want` bytes are freed, when it has seen every
//!    tracked segment once, when `head_cap` HEADs were sent or `pin_cap`
//!    pinned victims seen, when the permit refuses, or on an error.
//!    A HEAD answer that is not "200, same size" or "404", or a pin that
//!    cannot be read, **ends the pass with an error** (Fable M4): the gate
//!    counts it and goes on to `Compact`, and the next tick starts again.
//!
//! # Locks
//!
//! One mutex guards the policy and the memo. It is held for a queue
//! operation (or one pass's hand-back) and **never across a request or a file
//! operation**, so a ladder step never waits for a trickle pass that sits in a
//! HEAD, and the pass never waits for a lock the ladder holds. It is a leaf:
//! nothing is called with it held. Two passes at once pop different victims.
//!
//! The pass reports bytes net of the sidecars it wrote (they stay charged to
//! `Cache`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use lunix_format::{CommitSeq, SegId};
use lunix_iface::clock::Clock;
use lunix_iface::space::Freed;
use lunix_iface::store::SegmentStore;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, Result};

use crate::slab::Origin;
use crate::tier::evict::{EvictOutcome, EvictTicket, Skip};
use crate::tier::TieredSegments;

use super::evidence::{Evidence, Verdict};
use super::restart;
use super::Role;
use super::{Policy, S3Fifo, Victim};

/// What the caller names; there are no defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentConfig {
    /// Victims proven and made durable together (one inventory rewrite).
    pub batch: usize,
    /// HEADs one pass may send (Fable M4).
    pub head_cap: usize,
    /// Pinned victims one pass looks at before it ends (not an error): a
    /// pinned victim costs no request, so `head_cap` does not bound them.
    pub pin_cap: usize,
    /// How long at most a 404 or a wrong size is not asked again while the
    /// authority tip does not move (memory only).
    pub unproven_for: Duration,
}

/// The pass's counters at one moment: one per distinct cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentStats {
    /// Passes started.
    pub passes: u64,
    /// Passes that did nothing: no backend.
    pub refused_no_backend: u64,
    /// Passes that did nothing: the role is `Store`.
    pub refused_role: u64,
    /// Passes that did nothing: the lease was not `Live`.
    pub refused_not_live: u64,
    /// Passes that ended early: the guard refused just before an unlink. A
    /// detail of this pass; operators read [`EvictStats::refused_guard`]
    /// (every guard refusal of the evictor, at a step's start or before an
    /// unlink), and the tier counts the skipped segments (`evict_skipped_guard`).
    ///
    /// [`EvictStats::refused_guard`]: super::EvictStats::refused_guard
    pub refused_guard: u64,
    /// Segments the diff added to the policy.
    pub tracked: u64,
    /// Segments the diff dropped from the policy (gone from the disk).
    pub untracked: u64,
    /// Victims set aside with no request: still inside their unproven time and
    /// no publish since.
    pub memo_skips: u64,
    /// Victims whose file was gone or whose segment was deleted.
    pub victim_gone: u64,
    /// Victims set aside with no request: their segment has a delete mark.
    pub condemned_skips: u64,
    /// Victims set aside after the door skipped them.
    pub door_skips: u64,
    /// Passes ended by the HEAD cap.
    pub head_cap_hits: u64,
    /// Passes ended by the pin cap.
    pub pin_cap_hits: u64,
    /// Passes ended by an error (a HEAD, a pin, the door).
    pub failed_passes: u64,
    /// Segments evicted.
    pub evicted: u64,
}

#[derive(Debug, Default)]
struct Counters {
    passes: AtomicU64,
    refused_no_backend: AtomicU64,
    refused_role: AtomicU64,
    refused_not_live: AtomicU64,
    refused_guard: AtomicU64,
    tracked: AtomicU64,
    untracked: AtomicU64,
    memo_skips: AtomicU64,
    victim_gone: AtomicU64,
    condemned_skips: AtomicU64,
    door_skips: AtomicU64,
    head_cap_hits: AtomicU64,
    pin_cap_hits: AtomicU64,
    failed_passes: AtomicU64,
    evicted: AtomicU64,
}

fn bump(c: &AtomicU64) {
    // Relaxed: a statistic, ordering nothing.
    c.fetch_add(1, Ordering::Relaxed);
}

fn get(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

/// Why a victim is not asked: it was unproven in a pass that started at `tip`.
#[derive(Clone, Copy, Debug)]
struct Memo {
    tip: Option<CommitSeq>,
    until: Duration,
}

/// The mutex's content: the policy, what it tracks (including victims in
/// flight, which the policy has popped) and the unproven memo.
struct State {
    policy: S3Fifo<SegId>,
    tracked: BTreeSet<SegId>,
    unproven: BTreeMap<SegId, Memo>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A victim the policy has popped, and its place in the pass's pop order.
struct Popped {
    nth: usize,
    victim: Victim<SegId>,
}

/// The victims a pass cannot evict. They stay out of the policy while the pass
/// runs, so it pops each segment once. Dropping this hands them back in the
/// order they were popped, so no way out of the pass can forget one.
struct SetAside<'a> {
    state: &'a Mutex<State>,
    held: BTreeMap<usize, Victim<SegId>>,
}

impl SetAside<'_> {
    fn keep(&mut self, p: Popped) {
        self.held.insert(p.nth, p.victim);
    }
}

impl Drop for SetAside<'_> {
    fn drop(&mut self) {
        let mut st = lock(self.state);
        for v in std::mem::take(&mut self.held).into_values() {
            let seg = v.key();
            // `removed_segment` or `reset` may have run since the pop: such a
            // segment is not tracked any more and must not come back, nor keep
            // the memo this pass may have set after its removal.
            if st.tracked.contains(&seg) {
                st.policy.requeue(v);
            } else {
                st.unproven.remove(&seg);
            }
        }
    }
}

/// The whole-segment pass.
pub struct SegmentEvictor {
    tier: Arc<TieredSegments>,
    evidence: Evidence,
    authority: Arc<dyn AuthorityState>,
    clock: Arc<dyn Clock>,
    cfg: SegmentConfig,
    /// True while the role is `Cache`.
    armed: AtomicBool,
    state: Mutex<State>,
    counters: Counters,
}

impl std::fmt::Debug for SegmentEvictor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentEvictor")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl SegmentEvictor {
    /// Starts the pass: the restart reconcile first (it undoes a kill between
    /// the inventory record and the unlink), then the policy from the local
    /// segments, oldest id first ([`restart`]). Call it before the steps are
    /// registered.
    ///
    /// # Errors
    /// `Invalid` for a zero `batch` or `head_cap`; the reconcile's and the
    /// listing's errors.
    pub fn open(
        tier: Arc<TieredSegments>,
        evidence: Evidence,
        authority: Arc<dyn AuthorityState>,
        clock: Arc<dyn Clock>,
        cfg: SegmentConfig,
        role: Role,
    ) -> Result<Self> {
        if cfg.batch == 0 || cfg.head_cap == 0 || cfg.pin_cap == 0 {
            return Err(Error::Invalid {
                why: "the batch, the HEAD cap and the pin cap must be above zero",
            });
        }
        restart::reconcile(&tier)?;
        // One listing for both: a segment sealed between two listings would be
        // tracked and never inserted (Fable C-N1).
        let local = tier.list_local()?;
        let policy = restart::segment_policy_of(&local);
        let tracked = local.iter().map(|s| s.seg).collect();
        Ok(Self {
            tier,
            evidence,
            authority,
            clock,
            cfg,
            armed: AtomicBool::new(role == Role::Cache),
            state: Mutex::new(State {
                policy,
                tracked,
                unproven: BTreeMap::new(),
            }),
            counters: Counters::default(),
        })
    }

    /// Sets the role. Idempotent. A pass under [`Role::Store`] frees nothing
    /// (an unknown role is `Store`, [`Role::from_name`]).
    pub fn set_role(&self, role: Role) {
        // Release pairs with the Acquire in `evict`.
        self.armed.store(role == Role::Cache, Ordering::Release);
    }

    /// The role now.
    pub fn role(&self) -> Role {
        if self.armed.load(Ordering::Acquire) {
            Role::Cache
        } else {
            Role::Store
        }
    }

    /// The counters.
    pub fn stats(&self) -> SegmentStats {
        let c = &self.counters;
        SegmentStats {
            passes: get(&c.passes),
            refused_no_backend: get(&c.refused_no_backend),
            refused_role: get(&c.refused_role),
            refused_not_live: get(&c.refused_not_live),
            refused_guard: get(&c.refused_guard),
            tracked: get(&c.tracked),
            untracked: get(&c.untracked),
            memo_skips: get(&c.memo_skips),
            victim_gone: get(&c.victim_gone),
            condemned_skips: get(&c.condemned_skips),
            door_skips: get(&c.door_skips),
            head_cap_hits: get(&c.head_cap_hits),
            pin_cap_hits: get(&c.pin_cap_hits),
            failed_passes: get(&c.failed_passes),
            evicted: get(&c.evicted),
        }
    }

    /// The evidence's counters.
    pub fn evidence(&self) -> &Evidence {
        &self.evidence
    }

    /// Segments the policy tracks (resident, not in flight).
    pub fn tracked(&self) -> usize {
        lock(&self.state).policy.len()
    }

    /// A read was served from the local segment `seg`: one more hit. The lock
    /// is only tried: a hit lost to contention costs one frequency step, and
    /// a read helper never waits on the pass.
    pub fn local_hit(&self, seg: SegId) {
        let mut st = match self.state.try_lock() {
            Ok(st) => st,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        let _tracked = st.policy.touch(&seg);
    }

    /// The segment was deleted: forget it.
    pub fn removed_segment(&self, seg: SegId) {
        let mut st = lock(&self.state);
        st.policy.remove(&seg);
        st.tracked.remove(&seg);
        st.unproven.remove(&seg);
    }

    /// The cache was reset: no segment is known.
    pub fn reset(&self) {
        let mut st = lock(&self.state);
        st.policy.clear();
        st.tracked.clear();
        st.unproven.clear();
    }

    fn sync_policy(&self, sizes: &BTreeMap<SegId, u64>) {
        let mut st = lock(&self.state);
        // `sizes` is ascending: older ids first.
        for (&seg, &size) in sizes {
            if st.tracked.insert(seg) {
                st.policy.insert(seg, size, Origin::Demand);
                bump(&self.counters.tracked);
            }
        }
        let gone: Vec<SegId> = st
            .tracked
            .iter()
            .filter(|s| !sizes.contains_key(s))
            .copied()
            .collect();
        for seg in gone {
            st.policy.remove(&seg);
            st.tracked.remove(&seg);
            st.unproven.remove(&seg);
            bump(&self.counters.untracked);
        }
    }

    fn pop(&self) -> Option<Victim<SegId>> {
        lock(&self.state).policy.evict()
    }

    /// A victim that leaves the policy for good (evicted, or gone).
    fn forget(&self, seg: SegId) {
        let mut st = lock(&self.state);
        st.tracked.remove(&seg);
        st.unproven.remove(&seg);
    }

    fn memo_active(&self, seg: SegId, tip: Option<CommitSeq>, now: Duration) -> bool {
        lock(&self.state)
            .unproven
            .get(&seg)
            .is_some_and(|m| m.tip == tip && now < m.until)
    }

    fn set_memo(&self, seg: SegId, tip: Option<CommitSeq>, now: Duration) {
        let until = now.saturating_add(self.cfg.unproven_for);
        lock(&self.state).unproven.insert(seg, Memo { tip, until });
    }

    /// Frees about `want_bytes` by evicting cold, published segments. Returns
    /// the bytes freed net of the sidecars written.
    ///
    /// `permit` is the evictor's guard, asked immediately before every unlink
    /// (the start-of-pass checks are old by then: up to `head_cap` HEADs lie
    /// between). A refusal unlinks nothing more and ends the pass with what
    /// was freed so far; it is not an error.
    ///
    /// # Errors
    /// The local listing, or the first error that ended the pass: a HEAD
    /// that failed, a pin that could not be read, the door's host errors.
    /// Segments evicted before it stay evicted.
    pub fn evict(&self, want_bytes: u64, permit: &dyn Fn() -> bool) -> Result<Freed> {
        bump(&self.counters.passes);
        if !self.armed.load(Ordering::Acquire) {
            bump(&self.counters.refused_role);
            return Ok(Freed(0));
        }
        if self.tier.inventory().is_none() {
            bump(&self.counters.refused_no_backend);
            return Ok(Freed(0));
        }
        if !matches!(self.authority.fence(), FenceState::Live) {
            bump(&self.counters.refused_not_live);
            return Ok(Freed(0));
        }
        let sizes: BTreeMap<SegId, u64> = self
            .tier
            .list_local()?
            .into_iter()
            .map(|s| (s.seg, s.size_bytes))
            .collect();
        self.sync_policy(&sizes);
        let now = self.clock.monotonic();
        // Read before any HEAD, for the memo: a tip read after a 404 would
        // hide a publish that landed between the two.
        let tip = self.authority.authority_tip();
        // The pin set is read once here and once after each batch's last HEAD
        // (Fable C-S1), not per victim.
        let pins = match self.evidence.pin_set() {
            Ok(p) => p,
            Err(e) => {
                bump(&self.counters.failed_passes);
                return Err(e);
            }
        };
        let mut freed = 0u64;
        let mut budget = lock(&self.state).policy.len();
        let mut heads_left = self.cfg.head_cap;
        let mut pins_left = self.cfg.pin_cap;
        let mut failure: Option<Error> = None;
        let mut aside = SetAside {
            state: &self.state,
            held: BTreeMap::new(),
        };
        let mut popped = 0usize;
        while freed < want_bytes && budget > 0 && failure.is_none() {
            let mut batch: Vec<(Popped, EvictTicket)> = Vec::new();
            while batch.len() < self.cfg.batch && budget > 0 {
                let Some(v) = self.pop() else {
                    budget = 0;
                    break;
                };
                budget -= 1;
                popped += 1;
                let seg = v.key();
                let Some(&size) = sizes.get(&seg) else {
                    bump(&self.counters.victim_gone);
                    self.forget(seg);
                    continue;
                };
                let v = Popped {
                    nth: popped,
                    victim: v,
                };
                // A condemned segment would cost a HEAD (and use up the cap)
                // only for the door to refuse it.
                if self.tier.delete_marked(seg) {
                    bump(&self.counters.condemned_skips);
                    aside.keep(v);
                    continue;
                }
                if self.memo_active(seg, tip, now) {
                    bump(&self.counters.memo_skips);
                    aside.keep(v);
                    continue;
                }
                if heads_left == 0 {
                    bump(&self.counters.head_cap_hits);
                    aside.keep(v);
                    budget = 0;
                    break;
                }
                // The ticket first: a reset or a delete after the pin checks
                // and the HEAD is then seen by the door.
                let mut ticket = match self.tier.evict_ticket(seg) {
                    Ok(t) => t,
                    Err(e) => {
                        aside.keep(v);
                        failure = Some(e);
                        break;
                    }
                };
                match self.evidence.classify_with(&mut ticket, size, &pins) {
                    Ok(Verdict::Evictable { .. }) => {
                        heads_left -= 1;
                        batch.push((v, ticket));
                    }
                    Ok(Verdict::Pinned(_)) => {
                        // No request was sent. The pinned looks are bounded
                        // so a publisher that is behind cannot hold the pass.
                        aside.keep(v);
                        pins_left = pins_left.saturating_sub(1);
                        if pins_left == 0 {
                            bump(&self.counters.pin_cap_hits);
                            budget = 0;
                        }
                    }
                    Ok(Verdict::Unproven) => {
                        heads_left -= 1;
                        self.set_memo(seg, tip, now);
                        aside.keep(v);
                    }
                    Err(e) => {
                        tracing::warn!(seg = seg.raw(), error = %e, "evict: the evidence failed; the pass ends");
                        aside.keep(v);
                        failure = Some(e);
                        break;
                    }
                }
            }
            let batch = match self.confirm(batch, &mut aside) {
                Ok(b) => b,
                Err(e) => {
                    failure.get_or_insert(e);
                    Vec::new()
                }
            };
            if !batch.is_empty() {
                let (net, err, refused) = self.door(batch, permit, &mut aside);
                freed = freed.saturating_add(net);
                if failure.is_none() {
                    failure = err;
                }
                if refused {
                    bump(&self.counters.refused_guard);
                    break;
                }
            }
        }
        match failure {
            Some(e) => {
                bump(&self.counters.failed_passes);
                Err(e)
            }
            None => Ok(Freed(freed)),
        }
    }

    /// The pins again after the batch's last HEAD: a member a commit names now
    /// gives up its proof and is set aside. When the pins cannot be read the
    /// whole batch is set aside and the error is returned.
    fn confirm(
        &self,
        mut batch: Vec<(Popped, EvictTicket)>,
        aside: &mut SetAside<'_>,
    ) -> std::result::Result<Vec<(Popped, EvictTicket)>, Error> {
        if batch.is_empty() {
            return Ok(batch);
        }
        match self.evidence.confirm(batch.iter_mut().map(|(_, t)| t)) {
            Ok(pinned) => {
                let (keep, put_back): (Vec<_>, Vec<_>) = batch
                    .into_iter()
                    .partition(|(p, _)| !pinned.contains_key(&p.victim.key()));
                for (p, _) in put_back {
                    aside.keep(p);
                }
                Ok(keep)
            }
            Err(e) => {
                for (p, _) in batch {
                    aside.keep(p);
                }
                Err(e)
            }
        }
    }

    /// Makes a proven batch durable and unlinks it. Returns the net bytes, the
    /// first error and whether the permit refused.
    fn door(
        &self,
        batch: Vec<(Popped, EvictTicket)>,
        permit: &dyn Fn() -> bool,
        aside: &mut SetAside<'_>,
    ) -> (u64, Option<Error>, bool) {
        let mut victims: BTreeMap<SegId, Popped> = BTreeMap::new();
        let mut tickets = Vec::with_capacity(batch.len());
        for (p, t) in batch {
            victims.insert(p.victim.key(), p);
            tickets.push(t);
        }
        let prepared = match self.tier.evict_prepare(tickets) {
            Ok(p) => p,
            Err(e) => {
                for (_, v) in victims {
                    aside.keep(v);
                }
                return (0, Some(e), false);
            }
        };
        let mut net = 0u64;
        let mut failure = None;
        let mut refused = false;
        for (seg, result) in self.tier.evict_commit_permitted(prepared, permit) {
            let victim = victims.remove(&seg);
            match result {
                Ok(EvictOutcome::Evicted { freed, sidecar }) => {
                    net = net.saturating_add(freed.saturating_sub(sidecar));
                    bump(&self.counters.evicted);
                    self.forget(seg);
                }
                Ok(EvictOutcome::Skipped(Skip::Condemned | Skip::NotLocal)) => {
                    bump(&self.counters.victim_gone);
                    self.forget(seg);
                }
                Ok(EvictOutcome::Skipped(Skip::Guard)) => {
                    refused = true;
                    if let Some(v) = victim {
                        aside.keep(v);
                    }
                }
                Ok(EvictOutcome::Skipped(_)) => {
                    bump(&self.counters.door_skips);
                    if let Some(v) = victim {
                        aside.keep(v);
                    }
                }
                Err(e) => {
                    if let Some(v) = victim {
                        aside.keep(v);
                    }
                    failure.get_or_insert(e);
                }
            }
        }
        // A victim the door did not report stays tracked.
        for (_, v) in victims {
            aside.keep(v);
        }
        (net, failure, refused)
    }
}
