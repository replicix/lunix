//! [`SwitchHalf`]: the remote half the collector is built with before any half
//! exists (M16 design 3.3, M4).
//!
//! The collector takes its half once (`Gc::with_remote`, which forgets its
//! queue if given a second), while the pieces of a half (the scan, the
//! warm-up, the reaper) come only after the attach returned. So the collector
//! gets this wrapper at open, and the daemon's driver arms it later.
//!
//! **Fail-closed contract.** Unarmed, every method answers the closed form of
//! its kind: it vouches for nothing, admits nothing and deletes nothing.
//! `tests/reap_switch.rs` lists the trait's methods and fails when one has no
//! unarmed row.
//!
//! **Marks spanning an arm or a swap read `Before`.** [`arm`](SwitchHalf::arm)
//! and the swap in [`drain`](RemoteHalf::drain) sample `confirmed_at` from the
//! shared clock under the wrapper's lock, so a mark that began while the half
//! was unarmed or cold never vouches (`mark_start` is `started >=
//! confirmed_at`). The instant is never earlier than the set's own `not_before`
//! (the attach's EPOCH confirm).
//!
//! **A swap is made on the collector's thread and never joins.** The driver
//! closes the old half's admits, waits for its reaper to go idle and settled,
//! builds and warms the new half and [`offer`](SwitchHalf::offer)s it. The
//! collector's next `drain` takes the old half's last results and exchanges
//! the pointer; the old half goes to [`take_retired`](SwitchHalf::take_retired)
//! and is dropped by the driver, off every mutex.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, Hint, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::{HighWaterMark, OrphanRule};
use lunix_gc::remote::gate::{Authority, Inputs};
use lunix_gc::remote::ports::{
    Admit, Asked, Drained, Gone, KindAnswer, RemoteHalf, RemoteStats, SourceAnswer, SourceReads,
    WindowFacts,
};
use lunix_gc::remote::vouch::MarkStart;
use lunix_iface::clock::Clock;
use lunix_iface::store::{CommitStore, PackStore, PinSource};
use lunix_iface::{Error, Result};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // No panic point inside the guarded sections: a poisoned lock is still
    // consistent.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The three ports a remote collector reads through instead of the engine's
/// local ones: the roots (`PublishRoots`), the commit objects of the bucket
/// and the local, and the packs the bucket lists.
#[derive(Clone)]
pub struct GcPorts {
    /// The pins, including the window of the authority.
    pub pins: Arc<dyn PinSource>,
    /// Commit objects, local and bucket.
    pub commits: Arc<dyn CommitStore>,
    /// Map packs, local and bucket.
    pub packs: Arc<dyn PackStore>,
}

impl std::fmt::Debug for GcPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcPorts").finish_non_exhaustive()
    }
}

/// A half with the ports its collector reads through; what [`SwitchHalf::arm`]
/// and [`SwitchHalf::offer`] take.
pub struct RemoteSet {
    /// The half.
    pub half: Arc<dyn RemoteHalf>,
    /// The ports of its view.
    pub ports: GcPorts,
    /// The instant the half's token was confirmed on the shared clock (the
    /// attach's). The half's own `confirmed_at` is this or later, never
    /// earlier than the real EPOCH confirm (review m16g H2).
    pub not_before: Duration,
}

impl std::fmt::Debug for RemoteSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSet")
            .field("not_before", &self.not_before)
            .finish_non_exhaustive()
    }
}

/// An armed half and the instant it was armed.
struct Armed {
    set: RemoteSet,
    confirmed_at: Duration,
    /// The driver closed its admits (a stop, or the start of a swap).
    admits_closed: AtomicBool,
}

impl std::fmt::Debug for Armed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Armed")
            .field("confirmed_at", &self.confirmed_at)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    /// A stop took the half: nothing is armed or offered any more.
    closed: bool,
    armed: Option<Arc<Armed>>,
    /// The next half, offered by the driver, taken by `drain`.
    offered: Option<RemoteSet>,
    /// Halves a swap replaced: the driver drops them.
    retired: Vec<Arc<Armed>>,
    /// Results [`settle`](SwitchHalf::settle) took from the half before the
    /// collector asked: the next `drain` returns them first.
    stash: Vec<Drained>,
}

/// Why [`SwitchHalf::arm`] refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArmError {
    /// A half is armed (a replacement is an [`offer`](SwitchHalf::offer)).
    #[error("the switch half is already armed")]
    AlreadyArmed,
    /// A stop took the half: it is never armed again.
    #[error("the switch half was shut down")]
    Closed,
}

/// Why [`SwitchHalf::offer`] refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OfferError {
    /// There is nothing to replace.
    #[error("the switch half is not armed: arm it first")]
    NotArmed,
    /// A stop took the half.
    #[error("the switch half was shut down")]
    Closed,
}

/// Halves the switch let go of: the holder drops them, off every mutex (a drop
/// joins the workers of the half).
#[derive(Debug, Default)]
#[must_use]
pub struct Retired(Vec<Arc<Armed>>, Option<RemoteSet>);

impl Retired {
    /// Halves held.
    pub fn len(&self) -> usize {
        self.0.len() + usize::from(self.1.is_some())
    }

    /// True when nothing is held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The unarmed source reader: it refuses every read.
struct NoSource;

impl SourceReads for NoSource {
    fn request(&self, _seg: SegId, _groups: Vec<Vec<Hint>>) -> Asked {
        Asked::Closed
    }

    fn take(&self, _seg: SegId) -> Option<SourceAnswer> {
        None
    }

    fn forget(&self, _seg: SegId) {}

    fn progress(&self) -> u64 {
        0
    }

    fn take_dropped(&self) -> u64 {
        0
    }
}

/// See the module docs.
pub struct SwitchHalf {
    config: RemoteConfig,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    /// Marks that began after the confirm, counted once each (a mark's
    /// `started` is one instant and later marks start later).
    marks_after: AtomicU64,
    last_after: Mutex<Option<Duration>>,
}

impl std::fmt::Debug for SwitchHalf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchHalf")
            .field("armed", &self.is_armed())
            .finish_non_exhaustive()
    }
}

impl SwitchHalf {
    /// An unarmed half. `config` is the grace regime that applies from the
    /// start (`max(gc_grace, gc_remote_grace)`); `clock` is the one the
    /// collector's view and the lease share.
    pub fn new(config: RemoteConfig, clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self {
            config,
            clock,
            state: Mutex::new(State::default()),
            marks_after: AtomicU64::new(0),
            last_after: Mutex::new(None),
        })
    }

    /// Arms the half, once. `confirmed_at` is sampled here, under the lock.
    ///
    /// # Errors
    /// [`ArmError`].
    pub fn arm(&self, set: RemoteSet) -> std::result::Result<(), ArmError> {
        let mut st = lock(&self.state);
        if st.closed {
            return Err(ArmError::Closed);
        }
        if st.armed.is_some() {
            return Err(ArmError::AlreadyArmed);
        }
        st.armed = Some(self.armed(set));
        Ok(())
    }

    fn armed(&self, set: RemoteSet) -> Arc<Armed> {
        // The clock is read under the caller's lock, after the warm-up that
        // built the set: later than the token confirm, the safe direction.
        let confirmed_at = self.clock.monotonic().max(set.not_before);
        Arc::new(Armed {
            set,
            confirmed_at,
            admits_closed: AtomicBool::new(false),
        })
    }

    /// Offers the next half; the collector's next `drain` swaps it in. An
    /// earlier offer nobody took is returned (the caller drops it).
    ///
    /// # Errors
    /// [`OfferError`].
    pub fn offer(&self, set: RemoteSet) -> std::result::Result<Option<RemoteSet>, OfferError> {
        let mut st = lock(&self.state);
        if st.closed {
            return Err(OfferError::Closed);
        }
        if st.armed.is_none() {
            return Err(OfferError::NotArmed);
        }
        Ok(st.offered.replace(set))
    }

    /// Halves a swap replaced, for the caller to drop off every mutex.
    pub fn take_retired(&self) -> Retired {
        Retired(std::mem::take(&mut lock(&self.state).retired), None)
    }

    /// The stop: the armed half, an offered one and the retired ones go to the
    /// caller, and the switch is unarmed for good (it answers the closed forms
    /// again and refuses to arm). The caller drops what it got, off every
    /// mutex, which joins the half's workers.
    pub fn shutdown(&self) -> Retired {
        let mut st = lock(&self.state);
        st.closed = true;
        let mut gone = std::mem::take(&mut st.retired);
        gone.extend(st.armed.take());
        st.stash.clear();
        Retired(gone, st.offered.take())
    }

    /// True once a half is armed.
    pub fn is_armed(&self) -> bool {
        lock(&self.state).armed.is_some()
    }

    /// The instant the current half was armed or swapped in.
    pub fn confirmed_at(&self) -> Option<Duration> {
        lock(&self.state).armed.as_ref().map(|a| a.confirmed_at)
    }

    /// The ports of the armed half's view; `None` while unarmed (the collector
    /// then reads the engine's local ones).
    pub fn ports(&self) -> Option<GcPorts> {
        lock(&self.state)
            .armed
            .as_ref()
            .map(|a| a.set.ports.clone())
    }

    /// True while an offered half waits for the collector's `drain` to swap
    /// it in.
    pub fn offer_pending(&self) -> bool {
        lock(&self.state).offered.is_some()
    }

    /// Stops admitting deletes: every `admit` answers `Later` from now on.
    /// Idempotent. A stop and a swap both start here; nothing is queued for the
    /// reaper after it.
    pub fn close_admits(&self) {
        if let Some(a) = &lock(&self.state).armed {
            a.admits_closed.store(true, Ordering::SeqCst);
        }
    }

    /// Moves the armed half's settled results into the switch, for the
    /// collector's next `drain` to return: what a stop does once the reaper is
    /// idle (design 3.2 step 4), so no result depends on a collector step
    /// that may never come. A result the collector never takes is the
    /// condemned list's to settle at the next tenure (a 404 clears it).
    pub fn settle(&self) {
        let Some(a) = self.current() else {
            return;
        };
        let got = a.set.half.drain();
        lock(&self.state).stash.extend(got);
    }

    /// Marks that began after the half's confirm.
    pub fn marks_after(&self) -> u64 {
        self.marks_after.load(Ordering::SeqCst)
    }

    fn current(&self) -> Option<Arc<Armed>> {
        lock(&self.state).armed.clone()
    }
}

impl RemoteHalf for SwitchHalf {
    fn config(&self) -> RemoteConfig {
        match self.current() {
            Some(a) => a.set.half.config(),
            None => self.config,
        }
    }

    fn source_reads(&self) -> Arc<dyn SourceReads> {
        match self.current() {
            Some(a) => a.set.half.source_reads(),
            None => Arc::new(NoSource),
        }
    }

    fn verify_source_ids(&self) -> bool {
        match self.current() {
            Some(a) => a.set.half.verify_source_ids(),
            None => true,
        }
    }

    fn authority(&self) -> Authority {
        match self.current() {
            Some(a) => a.set.half.authority(),
            None => Authority::NoToken,
        }
    }

    fn orphan_rule(&self, mark: HighWaterMark) -> Option<OrphanRule> {
        self.current()?.set.half.orphan_rule(mark)
    }

    fn admit(&self, obj: ObjectRef, inputs: &Inputs) -> Admit {
        match self.current() {
            Some(a) if !a.admits_closed.load(Ordering::SeqCst) => a.set.half.admit(obj, inputs),
            Some(_) | None => Admit::Later,
        }
    }

    fn token_epoch(&self) -> Epoch {
        match self.current() {
            Some(a) => a.set.half.token_epoch(),
            None => Epoch(0),
        }
    }

    fn mark_start(&self, started: Duration) -> MarkStart {
        let Some(a) = self.current() else {
            return MarkStart::Before;
        };
        if started < a.confirmed_at {
            return MarkStart::Before;
        }
        let verdict = a.set.half.mark_start(started);
        if verdict == MarkStart::AfterEpochConfirmed {
            let mut last = lock(&self.last_after);
            if last.is_none_or(|l| started > l) {
                *last = Some(started);
                self.marks_after.fetch_add(1, Ordering::SeqCst);
            }
        }
        verdict
    }

    fn window(&self) -> Option<WindowFacts> {
        self.current()?.set.half.window()
    }

    fn commits_listed(&self) -> bool {
        self.current().is_some_and(|a| a.set.half.commits_listed())
    }

    fn kinds_closed(&self) -> bool {
        self.current().is_some_and(|a| a.set.half.kinds_closed())
    }

    fn commit_kind(&self, seq: CommitSeq) -> KindAnswer {
        match self.current() {
            Some(a) => a.set.half.commit_kind(seq),
            None => KindAnswer::Pending,
        }
    }

    fn forget_commit(&self, seq: CommitSeq) {
        if let Some(a) = self.current() {
            a.set.half.forget_commit(seq);
        }
    }

    fn cancel(&self, obj: ObjectRef) {
        if let Some(a) = self.current() {
            a.set.half.cancel(obj);
        }
    }

    fn settled_elsewhere(&self, obj: ObjectRef) {
        if let Some(a) = self.current() {
            a.set.half.settled_elsewhere(obj);
        }
    }

    /// The results of the armed half, after a swap of the offered one: the old
    /// half's last results are taken first, then the pointer is exchanged
    /// (the old half is retired, never dropped here).
    fn drain(&self) -> Vec<Drained> {
        let mut out = std::mem::take(&mut lock(&self.state).stash);
        let swapped = {
            let mut st = lock(&self.state);
            match st.offered.take() {
                Some(next) => {
                    let old = st.armed.take();
                    st.armed = Some(self.armed(next));
                    if let Some(o) = &old {
                        st.retired.push(Arc::clone(o));
                    }
                    old
                }
                None => None,
            }
        };
        match swapped {
            // The old half is settled (the driver waited for its reaper); its
            // last results reach the collector in this same call.
            Some(old) => out.extend(old.set.half.drain()),
            None => {
                if let Some(a) = self.current() {
                    out.extend(a.set.half.drain());
                }
            }
        }
        out
    }

    fn finish_segment(&self, seg: SegId) -> Result<u64> {
        match self.current() {
            Some(a) => a.set.half.finish_segment(seg),
            None => Err(Error::Refused {
                why: "the remote half is not armed",
            }),
        }
    }

    fn clear_mark(&self, obj: ObjectRef) -> bool {
        self.current().is_some_and(|a| a.set.half.clear_mark(obj))
    }

    fn confirm_gone(&self, seg: SegId) -> Gone {
        match self.current() {
            Some(a) => a.set.half.confirm_gone(seg),
            None => Gone::Pending,
        }
    }

    fn forget_scanned(&self, obj: ObjectRef) {
        if let Some(a) = self.current() {
            a.set.half.forget_scanned(obj);
        }
    }

    fn stats(&self) -> RemoteStats {
        self.current()
            .map_or_else(RemoteStats::default, |a| a.set.half.stats())
    }
}
