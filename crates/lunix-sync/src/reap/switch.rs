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
//! **Marks spanning an arm or a swap read `Before`; the collector adopts.**
//! [`arm`](SwitchHalf::arm) and [`offer`](SwitchHalf::offer) only store the
//! set. The first [`adopt_ports`](SwitchHalf::adopt_ports) call on the collector's thread
//! (every collector call starts with it) adopts it and samples `confirmed_at`
//! from the shared clock right there, under the wrapper's lock. A step that
//! built its view before the adoption has the engine's local roots (or the
//! old half's ports) and a mark that begins in it starts before the sampled
//! instant, so it reads `Before` and never vouches (a mark is `Before` unless
//! `started > confirmed_at`); a step that begins after it has the half's own
//! roots and ports. A view therefore never pairs one half with another's
//! ports. The instant is never earlier than the set's own `not_before` (the
//! attach's EPOCH confirm). Until the adoption every method answers the closed
//! form.
//!
//! **Admits are gated.** An `admit` holds the half's gate for reading across
//! the inner call; [`close_admits`](SwitchHalf::close_admits) takes it for
//! writing, so when it returns no admit is inside the half and none will get
//! in. A stop proves the half really went with [`Retired::drop_proven`].
//!
//! **A swap is made on the collector's thread and never joins.** The driver
//! closes the old half's admits, waits for its reaper to go idle, builds and
//! warms the new half and [`offer`](SwitchHalf::offer)s it. The collector's
//! next `adopt_ports` call takes the old half's last results, exchanges the pointer
//! and only then retires the old half; the driver drops it through
//! [`take_retired`](SwitchHalf::take_retired), off every mutex.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::time::{Duration, Instant};

use lunix_format::{CommitSeq, Epoch, Hint, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::{HighWaterMark, OrphanRule};
use lunix_gc::remote::gate::{Authority, Inputs};
use lunix_gc::remote::ports::{
    Admit, Asked, CollectorCounts, Drained, Gen, Gone, KindAnswer, ObjHead, RemoteHalf,
    RemoteStats, RepairAnswer, SourceAnswer, SourceReads, WindowFacts,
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

/// Whether the tier's delete mark of an object stands (read only).
///
/// Deferred on purpose (M17, decision Q8): this probe stays until E3, which
/// would give the collector's own counters a path of their own. They already
/// reach the status through `collector_counts`, so M17 changes nothing here.
pub trait MarkProbe: Send + Sync {
    /// True while the mark of `obj` stands.
    fn stands(&self, obj: ObjectRef) -> bool;
}

/// A tier with no marks: nothing stands.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoMarks;

impl MarkProbe for NoMarks {
    fn stands(&self, _obj: ObjectRef) -> bool {
        false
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
    /// The tier's delete marks, for the counter of un-condemned objects whose
    /// mark stays ([`RemoteHalf::mark_stands`]).
    pub marks: Arc<dyn MarkProbe>,
}

impl std::fmt::Debug for RemoteSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSet")
            .field("not_before", &self.not_before)
            .finish_non_exhaustive()
    }
}

/// An adopted half and the instant it was adopted.
struct Armed {
    set: RemoteSet,
    confirmed_at: Duration,
    /// The admit gate: `true` once the driver closed the admits (a stop, or the
    /// start of a swap). Held for reading across every inner `admit`.
    admits_closed: RwLock<bool>,
    /// Set before the gate is asked for: an admit that has not entered the
    /// half yet answers `Later`, so a bounded close that gives up on an admit
    /// inside the half still lets no further one in.
    closing: AtomicBool,
}

/// A set stored by `arm` or `offer`, not yet adopted by the collector.
struct Waiting {
    set: RemoteSet,
    /// The admits were closed while it waited: it is born closed.
    closed: bool,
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
    /// The first half, stored by `arm`, adopted by the collector's `adopt_ports`.
    pending: Option<Waiting>,
    armed: Option<Arc<Armed>>,
    /// The next half, offered by the driver, adopted by the collector's `adopt_ports`.
    offered: Option<Waiting>,
    /// Halves a swap replaced: the driver drops them.
    retired: Vec<Arc<Armed>>,
    /// The last results of a half a swap replaced: the next `drain` returns
    /// them first.
    stash: Vec<Drained>,
    /// The counters of the half a stop took, for the status after it (an
    /// unarmed switch otherwise reports none).
    last_stats: RemoteStats,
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
pub struct Retired(Vec<Arc<Armed>>, Vec<RemoteSet>);

impl Retired {
    /// Halves held.
    pub fn len(&self) -> usize {
        self.0.len() + self.1.len()
    }

    /// True when nothing is held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops every half on this thread (joining its workers) and proves it:
    /// `false` when another thread still held one after `within`. The half is
    /// then handed to a helper thread that drops it once the holder let go, so
    /// the holder (the collector, under the coordinator's mutex) never drops
    /// the last reference and never joins the half's workers, which may be
    /// waiting out a DELETE (design S3). A stop answers "not idle" for `false`.
    /// A collector call that began before the stop may hold a half for the
    /// length of that call, so the proof waits for it in short slices.
    pub fn drop_proven(self, within: Duration) -> bool {
        let started = Instant::now();
        let Retired(armed, sets) = self;
        drop(sets);
        let mut proven = true;
        for mut a in armed {
            loop {
                match Arc::try_unwrap(a) {
                    Ok(only) => {
                        drop(only);
                        break;
                    }
                    Err(back) if started.elapsed() >= within => {
                        proven = false;
                        drop_when_alone(back);
                        break;
                    }
                    Err(back) => {
                        a = back;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        proven
    }
}

/// Drops `armed` on a helper thread as soon as it is the only holder. The
/// holder it waits for is a collector call, which ends within the bucket
/// calls' own caps; the thread ends with it. If no thread can be made the
/// handle is dropped here: the old behaviour, a drop by whoever lets go last.
fn drop_when_alone(armed: Arc<Armed>) {
    let slot = Arc::new(Mutex::new(Some(armed)));
    let mine = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("lunix-half-drop".to_owned())
        .spawn(move || loop {
            let Some(a) = lock(&mine).take() else {
                return;
            };
            match Arc::try_unwrap(a) {
                Ok(only) => {
                    drop(only);
                    return;
                }
                Err(back) => {
                    *lock(&mine) = Some(back);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        });
    if spawned.is_err() {
        drop(lock(&slot).take());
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
    /// `state.armed.is_some()`, mirrored for a reader that must not take the
    /// state lock (`status`: cells and atomics only). Written under the state
    /// lock, so it never disagrees with the state for longer than that
    /// critical section.
    adopted_now: AtomicBool,
    /// The collector's own counters, as it last published them: kept here
    /// because the half is what the daemon's status reads, and across swaps
    /// because the collector is one for the life of the engine.
    counts: Mutex<CollectorCounts>,
}

impl std::fmt::Debug for SwitchHalf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchHalf")
            .field("armed", &self.is_armed())
            .field("adopted", &self.is_adopted())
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
            adopted_now: AtomicBool::new(false),
            counts: Mutex::new(CollectorCounts::default()),
        })
    }

    /// Stores the first half, once. It is adopted by the first
    /// [`adopt_ports`](Self::adopt_ports) call on the collector's thread, which samples
    /// `confirmed_at` there (module docs); until then the switch answers the
    /// closed forms.
    ///
    /// # Errors
    /// [`ArmError`].
    pub fn arm(&self, set: RemoteSet) -> std::result::Result<(), ArmError> {
        let mut st = lock(&self.state);
        if st.closed {
            return Err(ArmError::Closed);
        }
        if st.armed.is_some() || st.pending.is_some() {
            return Err(ArmError::AlreadyArmed);
        }
        st.pending = Some(Waiting { set, closed: false });
        Ok(())
    }

    fn adopted(&self, w: Waiting) -> Arc<Armed> {
        // Read under the state lock, on the collector's thread, after the
        // warm-up that built the set: later than the token confirm, the safe
        // direction.
        let confirmed_at = self.clock.monotonic().max(w.set.not_before);
        Arc::new(Armed {
            set: w.set,
            confirmed_at,
            admits_closed: RwLock::new(w.closed),
            closing: AtomicBool::new(w.closed),
        })
    }

    /// Adopts the stored first half, or swaps in the offered one. The old half
    /// of a swap gives its last results to the stash first and only then goes
    /// to the retired list: while the collector holds it, nobody else can
    /// take it, so the collector never drops the last reference (a drop joins
    /// the half's workers, and this runs under the coordinator mutex).
    fn adopt(&self) {
        let old = {
            let mut st = lock(&self.state);
            if st.closed {
                return;
            }
            if st.armed.is_none() {
                if let Some(w) = st.pending.take() {
                    st.armed = Some(self.adopted(w));
                    self.adopted_now.store(true, Ordering::SeqCst);
                }
                return;
            }
            let Some(w) = st.offered.take() else {
                return;
            };
            let next = self.adopted(w);
            st.armed.replace(next)
        };
        if let Some(old) = old {
            let got = old.set.half.drain();
            let mut st = lock(&self.state);
            st.stash.extend(got);
            st.retired.push(old);
        }
    }

    /// Offers the next half; the collector's next [`adopt_ports`](Self::adopt_ports) call
    /// swaps it in. An earlier offer nobody took is returned (the caller drops
    /// it).
    ///
    /// # Errors
    /// [`OfferError`].
    pub fn offer(&self, set: RemoteSet) -> std::result::Result<Option<RemoteSet>, OfferError> {
        let mut st = lock(&self.state);
        if st.closed {
            return Err(OfferError::Closed);
        }
        if st.armed.is_none() && st.pending.is_none() {
            return Err(OfferError::NotArmed);
        }
        Ok(st
            .offered
            .replace(Waiting { set, closed: false })
            .map(|w| w.set))
    }

    /// Halves a swap replaced, for the caller to drop off every mutex.
    pub fn take_retired(&self) -> Retired {
        Retired(std::mem::take(&mut lock(&self.state).retired), Vec::new())
    }

    /// The stop: the adopted half, a stored or offered one and the retired
    /// ones go to the caller, and the switch is unarmed for good (it answers
    /// the closed forms again and refuses to arm). The caller drops what it
    /// got, off every mutex, which joins the half's workers
    /// ([`Retired::drop_proven`]). Results nobody drained are lost with the
    /// switch: the condemned list still names those objects and the next
    /// tenure settles them (a 404 clears the entry).
    pub fn shutdown(&self) -> Retired {
        let (mut gone, sets, taken) = {
            let mut st = lock(&self.state);
            st.closed = true;
            let gone = std::mem::take(&mut st.retired);
            let taken = st.armed.take();
            self.adopted_now.store(false, Ordering::SeqCst);
            st.stash.clear();
            let sets: Vec<RemoteSet> = [st.pending.take(), st.offered.take()]
                .into_iter()
                .flatten()
                .map(|w| w.set)
                .collect();
            (gone, sets, taken)
        };
        // Read outside the state lock (a half's `stats` takes locks of its
        // own). A status reader may see the empty counters of the closed
        // switch for the moment between the two locks.
        if let Some(t) = &taken {
            let last = t.set.half.stats();
            lock(&self.state).last_stats = last;
        }
        gone.extend(taken);
        Retired(gone, sets)
    }

    /// True once a half is stored or adopted.
    pub fn is_armed(&self) -> bool {
        let st = lock(&self.state);
        st.armed.is_some() || st.pending.is_some()
    }

    /// True once the collector adopted a half (the closed forms end there).
    pub fn is_adopted(&self) -> bool {
        self.adopted_now.load(Ordering::SeqCst)
    }

    /// The instant the current half was adopted; `None` before.
    pub fn confirmed_at(&self) -> Option<Duration> {
        lock(&self.state).armed.as_ref().map(|a| a.confirmed_at)
    }

    /// Adopts a stored or offered half and returns the ports of the adopted
    /// half's view; `None` while unarmed (the collector then reads the
    /// engine's local ones). It changes the switch (the name says so).
    /// **The collector's thread only, once at the start of every call:** it adopts a stored or
    /// offered half first (`confirmed_at` is sampled here), so the view and
    /// the half it is paired with agree for the whole call.
    pub fn adopt_ports(&self) -> Option<GcPorts> {
        self.adopt();
        lock(&self.state)
            .armed
            .as_ref()
            .map(|a| a.set.ports.clone())
    }

    /// True while an offered half waits for the collector to swap it in.
    pub fn offer_pending(&self) -> bool {
        lock(&self.state).offered.is_some()
    }

    /// Stops admitting deletes: every `admit` answers `Later` from now on, and
    /// when this returns no admit is inside the half (the gate is taken for
    /// writing, so an admit that began is waited for). Idempotent. A stop and
    /// a swap both start here; nothing is queued for the reaper after it. A
    /// half stored or offered and not yet adopted is born closed.
    pub fn close_admits(&self) {
        if let Some(a) = self.mark_closed() {
            *a.admits_closed.write().unwrap_or_else(|p| p.into_inner()) = true;
        }
    }

    /// As [`close_admits`](Self::close_admits), but gives up after `bound` when
    /// an admit is still inside the half (a hung bucket call): false then, and
    /// the half admits nothing more but is not proven idle. A stop answers
    /// "not idle" for it, so nothing is released.
    #[must_use]
    pub fn close_admits_within(&self, bound: Duration) -> bool {
        let Some(a) = self.mark_closed() else {
            return true;
        };
        let started = Instant::now();
        loop {
            match a.admits_closed.try_write() {
                Ok(mut gate) => {
                    *gate = true;
                    return true;
                }
                Err(TryLockError::Poisoned(p)) => {
                    *p.into_inner() = true;
                    return true;
                }
                Err(TryLockError::WouldBlock) => {
                    if started.elapsed() >= bound {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// Flags every stored half closed and stops the armed one from letting a
    /// new admit in; returns the armed half.
    fn mark_closed(&self) -> Option<Arc<Armed>> {
        let armed = {
            let mut guard = lock(&self.state);
            let st = &mut *guard;
            for w in [st.pending.as_mut(), st.offered.as_mut()]
                .into_iter()
                .flatten()
            {
                w.closed = true;
            }
            st.armed.clone()
        };
        if let Some(a) = &armed {
            // Before the gate is asked for: no new admit enters from here on.
            a.closing.store(true, Ordering::SeqCst);
        }
        armed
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
        let Some(a) = self.current() else {
            return Admit::Later;
        };
        if a.closing.load(Ordering::SeqCst) {
            return Admit::Later;
        }
        // Held for reading across the inner call: `close_admits` waits for it.
        let gate = a.admits_closed.read().unwrap_or_else(|p| p.into_inner());
        if *gate {
            Admit::Later
        } else {
            a.set.half.admit(obj, inputs)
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
        // A mark that began at the very instant of the confirm is `Before`:
        // that is the safe side, it vouches for and admits nothing.
        if started <= a.confirmed_at {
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

    /// The results of the adopted half, after those a swap left in the stash.
    /// It never swaps: the pointer only changes in [`adopt_ports`](SwitchHalf::adopt_ports),
    /// at the start of a collector call, so a call's view, half and drain
    /// agree.
    fn drain(&self) -> Vec<Drained> {
        let mut out = std::mem::take(&mut lock(&self.state).stash);
        if let Some(a) = self.current() {
            out.extend(a.set.half.drain());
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

    fn mark_stands(&self, obj: ObjectRef) -> bool {
        self.current().is_some_and(|a| a.set.marks.stands(obj))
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

    /// Unarmed: `Pending` (fail closed, the entry stays listed).
    fn repair(&self, obj: ObjectRef, gen: Gen, not_before: Duration) -> RepairAnswer {
        match self.current() {
            Some(a) => a.set.half.repair(obj, gen, not_before),
            None => RepairAnswer::Pending,
        }
    }

    fn head_object(&self, obj: ObjectRef, not_before: Duration) -> ObjHead {
        match self.current() {
            Some(a) => a.set.half.head_object(obj, not_before),
            None => ObjHead::Pending,
        }
    }

    /// Unarmed: no floor is known, nothing is ever due.
    fn repair_floor(&self) -> Duration {
        match self.current() {
            Some(a) => a.set.half.repair_floor(),
            None => Duration::MAX,
        }
    }

    /// Unarmed: no figure is known, no run or pack is past its grace.
    fn upload_floor(&self, bytes: u64) -> Duration {
        match self.current() {
            Some(a) => a.set.half.upload_floor(bytes),
            None => Duration::MAX,
        }
    }

    fn stats(&self) -> RemoteStats {
        let mut s = match self.current() {
            Some(a) => a.set.half.stats(),
            None => lock(&self.state).last_stats,
        };
        // Across halves: these belong to the collector, not to a half. A half
        // that counts one itself shows its own when it is higher.
        let c = *lock(&self.counts);
        s.uncondemn_after_send = s.uncondemn_after_send.max(c.uncondemn_after_send);
        s.uncondemned_marked = s.uncondemned_marked.max(c.uncondemned_marked);
        // The repair gauges and counts are the collector's alone.
        s.repairs_pending = c.repairs_pending;
        s.repaired = s.repaired.max(c.repaired);
        s.unlisted = s.unlisted.max(c.unlisted);
        s.repair_lost = s.repair_lost.max(c.repair_lost);
        s.kind_read_backoffs = s.kind_read_backoffs.max(c.kind_read_backoffs);
        s
    }

    fn collector_counts(&self, counts: CollectorCounts) {
        *lock(&self.counts) = counts;
    }
}
