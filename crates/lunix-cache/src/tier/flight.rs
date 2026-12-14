//! Single flight and the collector (M10, C2).
//!
//! # Single flight
//!
//! One bucket request is made for one extent however many reads want it. The
//! flight is keyed by the slab key `(kind, seg, off, clen)`: the whole of the
//! hint, so two hints of one offset with different lengths are two extents and
//! never share bytes. The first reader creates the flight; the others join it
//! (they subscribe to the same `watch` value) and the request carries the
//! result to all of them.
//!
//! * **Creation** is under the map lock, and the slab is looked at again
//!   there ([`FlightMap::join_or_create`]): a flight that finished between a
//!   reader's slab miss and its lock is found in the slab, not fetched again.
//! * **Completion** is: the waiters are woken with the verified bytes, the
//!   slab insert is done, then the key is removed under the map lock
//!   ([`RequestGuard::release`]). A reader that arrives in between finds the
//!   flight already completed or the entry already in the slab.
//! * **Every exit frees the key**: [`RequestGuard`]'s `Drop` runs when the
//!   task finishes, panics or is aborted, completes what is not completed with
//!   an error and removes the key, so no waiter hangs on a dead flight (S3a).
//! * **Close** (`shutdown`): [`FlightMap::close`] completes every flight with
//!   `Closed` at once and refuses new ones (S3c).
//! * **A demand joiner of a lower-class flight** starts one `Demand` request
//!   of its own that races the flight's request (S2): at most two requests per
//!   key. The first result wins; the other is dropped.
//!
//! A waiter that gives up (its deadline) leaves the flight running: the
//! request may still fill the slab.
//!
//! # Generations (N11, S8a)
//!
//! A flight carries a [`SegToken`] and the tier's reset generation. The
//! persist steps of a flight check both under the persist gate; a segment that
//! was deleted or a tier that was reset meanwhile gets no late insert. A
//! segment `delete` has been called on stays marked, so a fetch that starts
//! after the delete persists nothing either (review 30 S7).
//!
//! # The collector
//!
//! Reads send their new flights to one bounded queue (`pending_max` messages;
//! a read waits for room inside its own deadline, N10). The collector task
//! takes a message, drains whatever else is queued at that moment, and hands
//! the batch to the dispatcher, which plans it and starts the requests in the
//! collector's own `JoinSet`. There is no timer: a batch is what was queued
//! when the collector looked. Dropping the collector aborts every request
//! task, and each task's guard frees its keys.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use lunix_iface::Error;
use lunix_s3::ReadClass;
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::{JoinError, JoinSet};

use crate::slab::entry::{Key, Kind};

use super::fetch::remote_failed;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An error shared by the waiters of one flight. `lunix_iface::Error` is not
/// `Clone` and holds only static strings, so what is kept is the class and the
/// strings; each waiter gets an equal error built from them. An OS code is
/// never kept (M3), and a remote `Io` keeps its kind only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlightError {
    Io(io::ErrorKind),
    NotFound(&'static str),
    Corrupt {
        what: &'static str,
        detail: &'static str,
    },
    Auth(&'static str),
    Refused(&'static str),
    Invalid(&'static str),
    Unsupported(&'static str),
    Closed,
    /// The task that held the flight ended without a result.
    Aborted,
}

impl From<&Error> for FlightError {
    fn from(e: &Error) -> Self {
        match e {
            Error::Io(io) => Self::Io(io.kind()),
            Error::NotFound { what } => Self::NotFound(what),
            Error::Corrupt { what, detail } => Self::Corrupt { what, detail },
            Error::Format(_) => Self::Corrupt {
                what: "object",
                detail: "stored format is invalid",
            },
            Error::Auth { what } => Self::Auth(what),
            Error::Refused { why } => Self::Refused(why),
            Error::Invalid { why } => Self::Invalid(why),
            Error::Unsupported { what } => Self::Unsupported(what),
            Error::Closed => Self::Closed,
            // Nothing else is a result of a read of the bucket; a new class
            // is reported as a failed remote read, never as success.
            _ => Self::Io(io::ErrorKind::Other),
        }
    }
}

impl From<FlightError> for Error {
    fn from(e: FlightError) -> Self {
        match e {
            FlightError::Io(kind) => Error::Io(io::Error::new(kind, "remote read failed")),
            FlightError::NotFound(what) => Error::NotFound { what },
            FlightError::Corrupt { what, detail } => Error::Corrupt { what, detail },
            FlightError::Auth(what) => Error::Auth { what },
            FlightError::Refused(why) => Error::Refused { why },
            FlightError::Invalid(why) => Error::Invalid { why },
            FlightError::Unsupported(what) => Error::Unsupported { what },
            FlightError::Closed => Error::Closed,
            FlightError::Aborted => remote_failed(),
        }
    }
}

/// What a flight delivers: the verified sealed extent.
pub(crate) type Payload = Result<Bytes, FlightError>;

/// Which container a flight's segment generation is of.
type SegKey = (Kind, u64);

/// How far a delete of a segment got (see [`SegGens::mark_sent`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mark {
    /// The cache was retired; no DELETE of the object was sent. The mark can
    /// be cancelled.
    Marked,
    /// A DELETE of the object may have reached the bucket. The mark can only
    /// be cleared, and only once the object is known to be gone.
    Sent,
}

#[derive(Debug, Default)]
struct GenState {
    /// Tokens alive per segment.
    refs: HashMap<SegKey, usize>,
    /// Segments whose cache was retired (`delete`, `retire_cache`). The
    /// tokens taken before the mark are stale, and so are the ones taken
    /// after it, because a fetch that starts after the retire but before the
    /// object is gone from the bucket would otherwise persist a sidecar or
    /// slab entries nobody ever drops (review 30 S7). `delete` leaves the
    /// mark for the tier's life (nothing there removes the object); the
    /// remote delete clears it after the object is gone
    /// ([`clear`](SegGens::clear)) or cancels it before anything was sent
    /// ([`cancel`](SegGens::cancel)). Ids are not reused, so a mark never
    /// blocks a live segment.
    marks: HashMap<SegKey, Mark>,
    /// Marks put on a key since its last clear, kept while a token of the key
    /// may be alive: a token carries the value it saw, and is stale when the
    /// key has moved on. So a token taken before a bump stays stale after a
    /// cancel (an evict ticket that wrote its sidecar before the retire must
    /// not commit after the cancel). An entry is dropped when its key has no
    /// mark and no live token.
    gens: HashMap<SegKey, u64>,
    /// Marks cleared since the running inventory rebuild began (`Some` only
    /// while one runs). A LIST page read before the object's DELETE landed
    /// must not give the rebuild a record of it, and by the time the rebuild
    /// persists, the mark may be gone.
    cleared_in_rebuild: Option<HashSet<SegKey>>,
}

/// Per-segment delete marks, and the claims of the flights that hold a
/// segment. A flight's late insert checks its token under the persist gate
/// (N11).
///
/// Lock order: this mutex is a leaf. The inventory's write lock may be held
/// when it is taken (the rebuild's skip), never the other way round.
#[derive(Debug, Default)]
pub(crate) struct SegGens {
    m: Mutex<GenState>,
}

impl SegGens {
    /// A token for `key`, current until the segment is marked, and never
    /// current again once it was ([`bump`](Self::bump)ed since the token was
    /// taken); stale from the start when it is marked. A token taken while a
    /// mark stands is current again after a [`cancel`](Self::cancel): it did
    /// no work under the mark (every persist step checks it first), and the
    /// segment stays. A token taken before the mark is not.
    pub(crate) fn token(self: &Arc<Self>, key: SegKey) -> SegToken {
        let gen = {
            let mut m = lock(&self.m);
            let n = m.refs.entry(key).or_insert(0);
            *n = n.saturating_add(1);
            m.gens.get(&key).copied().unwrap_or(0)
        };
        SegToken {
            gens: Arc::clone(self),
            key,
            gen,
        }
    }

    /// Marks `key`: every token of it taken before, and every token taken
    /// while the mark stands, is stale. A mark that already stands (also a
    /// `Sent` one) is kept as it is.
    /// Returns whether the mark is new.
    pub(crate) fn bump(&self, key: SegKey) -> bool {
        let mut guard = lock(&self.m);
        let st = &mut *guard;
        if let std::collections::hash_map::Entry::Vacant(e) = st.marks.entry(key) {
            e.insert(Mark::Marked);
            let g = st.gens.entry(key).or_insert(0);
            *g = g.saturating_add(1);
            true
        } else {
            false
        }
    }

    /// [`bump`](Self::bump) and [`mark_sent`](Self::mark_sent) under one lock:
    /// the mark of `key` stands as `Sent` when this returns, so a concurrent
    /// [`cancel`](Self::cancel) or [`clear`](Self::clear) never sees a plain
    /// mark between the two. A mark that already stands (plain or `Sent`)
    /// becomes `Sent`. Returns whether the mark is new.
    pub(crate) fn bump_sent(&self, key: SegKey) -> bool {
        let mut guard = lock(&self.m);
        let st = &mut *guard;
        let fresh = !st.marks.contains_key(&key);
        if fresh {
            let g = st.gens.entry(key).or_insert(0);
            *g = g.saturating_add(1);
        }
        st.marks.insert(key, Mark::Sent);
        fresh
    }

    /// Records that a DELETE of the object of `key` is about to be sent: the
    /// mark becomes `Sent` and [`cancel`](Self::cancel) refuses it from now
    /// on. Written before the send, so a crash or an ambiguous answer after
    /// it leaves the fact in place for the life of the process. Only a
    /// standing mark can become `Sent` (one lock for the test and the
    /// change): with none it changes nothing and answers `false`, because a
    /// first mark made here would skip the removals of `retire_cache`.
    #[must_use]
    pub(crate) fn mark_sent(&self, key: SegKey) -> bool {
        match lock(&self.m).marks.get_mut(&key) {
            Some(mark) => {
                *mark = Mark::Sent;
                true
            }
            None => false,
        }
    }

    /// True while `key` is marked: its tokens are stale.
    pub(crate) fn is_deleted(&self, key: SegKey) -> bool {
        lock(&self.m).marks.contains_key(&key)
    }

    /// Removes the mark of `key` after its object is gone from the bucket,
    /// and only when no token of `key` is alive. A token is current when its
    /// key is not marked and has not moved on, so removing the mark under a
    /// live token taken before the bump could make that flight current again
    /// and let its late insert persist. Returns whether no mark of `key`
    /// remains; `false` leaves it for a later call.
    #[must_use]
    pub(crate) fn clear(&self, key: SegKey) -> bool {
        let mut m = lock(&self.m);
        if m.refs.contains_key(&key) {
            return false;
        }
        m.gens.remove(&key);
        if m.marks.remove(&key).is_some() {
            if let Some(c) = m.cleared_in_rebuild.as_mut() {
                c.insert(key);
            }
        }
        true
    }

    /// Removes the mark of `key` for a segment that stays: nothing was sent
    /// to the bucket, so new tokens are current again. Refused (`false`, the
    /// mark stays) once [`mark_sent`](Self::mark_sent) was called for `key`.
    /// Tokens taken before the mark stay stale.
    #[must_use]
    pub(crate) fn cancel(&self, key: SegKey) -> bool {
        let mut m = lock(&self.m);
        if m.marks.get(&key) == Some(&Mark::Sent) {
            return false;
        }
        m.marks.remove(&key);
        // The generation is only needed while a token of the key lives.
        if !m.refs.contains_key(&key) {
            m.gens.remove(&key);
        }
        true
    }

    /// Starts the record of marks cleared during one inventory rebuild; the
    /// record ends when the scope drops. Rebuilds are serialised by the caller.
    pub(crate) fn begin_rebuild(self: &Arc<Self>) -> RebuildScope {
        lock(&self.m).cleared_in_rebuild = Some(HashSet::new());
        RebuildScope {
            gens: Arc::clone(self),
        }
    }

    /// True when a rebuild that read its LIST before now must not record
    /// `key`: the segment is marked, or its mark was cleared since the
    /// rebuild began.
    pub(crate) fn skip_in_rebuild(&self, key: SegKey) -> bool {
        let m = lock(&self.m);
        m.marks.contains_key(&key)
            || m.cleared_in_rebuild
                .as_ref()
                .is_some_and(|c| c.contains(&key))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        lock(&self.m).refs.len()
    }
}

/// The span of one inventory rebuild in [`SegGens`] (see
/// [`SegGens::begin_rebuild`]).
#[must_use = "the record of cleared marks ends when the scope drops"]
#[derive(Debug)]
pub(crate) struct RebuildScope {
    gens: Arc<SegGens>,
}

impl Drop for RebuildScope {
    fn drop(&mut self) {
        lock(&self.gens.m).cleared_in_rebuild = None;
    }
}

/// A flight's claim on a segment. Dropping it releases the claim.
#[derive(Debug)]
pub(crate) struct SegToken {
    gens: Arc<SegGens>,
    key: SegKey,
    /// The generation of `key` when the token was taken.
    gen: u64,
}

impl SegToken {
    /// True while the segment is not marked and was not marked since the
    /// token was taken.
    pub(crate) fn is_current(&self) -> bool {
        let m = lock(&self.gens.m);
        !m.marks.contains_key(&self.key) && m.gens.get(&self.key).copied().unwrap_or(0) == self.gen
    }
}

impl Drop for SegToken {
    fn drop(&mut self) {
        let mut m = lock(&self.gens.m);
        if let Some(n) = m.refs.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.refs.remove(&self.key);
                // Nobody can compare against the generation any more.
                if !m.marks.contains_key(&self.key) {
                    m.gens.remove(&self.key);
                }
            }
        }
    }
}

/// One extent being fetched.
#[derive(Debug)]
pub(crate) struct Flight {
    key: Key,
    class: ReadClass,
    token: Arc<SegToken>,
    reset_gen: u64,
    tx: watch::Sender<Option<Payload>>,
    /// Requests that carry this flight and have not ended.
    attempts: AtomicUsize,
    raced: AtomicBool,
    /// The verified bytes go in the slab. False for a `Gc` flight until a
    /// reader of another class joins it (S1).
    insert: AtomicBool,
    /// The engine refused the bytes at this key (`reject_extent`) while the
    /// flight was still to insert them: they are never inserted.
    rejected: AtomicBool,
    /// A `Demand` read joined the flight: the guest wants these bytes, so the
    /// entry is not a prefetch entry (M11, M12's small queue).
    demanded: AtomicBool,
}

impl Flight {
    fn new(key: Key, class: ReadClass, token: SegToken, reset_gen: u64) -> Self {
        let (tx, _rx) = watch::channel(None);
        Self {
            key,
            class,
            token: Arc::new(token),
            reset_gen,
            tx,
            attempts: AtomicUsize::new(1),
            raced: AtomicBool::new(false),
            insert: AtomicBool::new(class != ReadClass::Gc),
            rejected: AtomicBool::new(false),
            demanded: AtomicBool::new(class == ReadClass::Demand),
        }
    }

    /// Whether the flight's entry is a prefetch entry (and is tagged): a
    /// prefetch created it and no `Demand` read has joined it, so nothing the
    /// guest asked for is under the tag.
    pub(crate) fn is_prefetch(&self) -> bool {
        self.class == ReadClass::Prefetch && !self.demanded.load(Ordering::Acquire)
    }

    /// The extent's key.
    pub(crate) fn key(&self) -> &Key {
        &self.key
    }

    /// The reset generation the flight was created in.
    pub(crate) fn reset_gen(&self) -> u64 {
        self.reset_gen
    }

    /// The segment token (for the persist checks).
    pub(crate) fn token(&self) -> &Arc<SegToken> {
        &self.token
    }

    /// Whether the verified bytes are to be inserted in the slab.
    pub(crate) fn wants_insert(&self) -> bool {
        self.insert.load(Ordering::Acquire)
    }

    /// Whether the bytes were refused by their reader after they were handed
    /// over (they must not be inserted behind that refusal's back).
    pub(crate) fn is_rejected(&self) -> bool {
        self.rejected.load(Ordering::Acquire)
    }

    /// A request that carried this flight ended without a result of its own
    /// (it was merged into another request of the same batch, or the flight
    /// was already done).
    pub(crate) fn drop_attempt(&self) {
        self.attempts.fetch_sub(1, Ordering::AcqRel);
    }

    /// True once a result is set.
    pub(crate) fn is_complete(&self) -> bool {
        self.tx.borrow().is_some()
    }

    /// Sets the result unless one is set; true when this call set it.
    fn complete(&self, v: Payload) -> bool {
        self.tx.send_if_modified(|cur| {
            if cur.is_none() {
                *cur = Some(v);
                true
            } else {
                false
            }
        })
    }

    /// Waits for the result. Cancel safe: dropping the future leaves the
    /// flight as it is.
    pub(crate) async fn wait(&self) -> Payload {
        let mut rx = self.tx.subscribe();
        let got = rx.wait_for(Option::is_some).await;
        // The sender is ours and outlives this call, so an error is a bug.
        let payload = match got {
            Ok(v) => v.clone(),
            Err(_) => None,
        };
        payload.unwrap_or(Err(FlightError::Aborted))
    }
}

/// One flight handed to the collector, with the class of the request it asks
/// for (a racing `Demand` request of a lower-class flight carries `Demand`).
#[derive(Debug)]
pub(crate) struct Item {
    pub(crate) flight: Arc<Flight>,
    pub(crate) class: ReadClass,
}

/// What [`FlightMap::join_or_create`] did.
#[derive(Debug)]
pub(crate) enum Join {
    /// The flight of another read; `race` when the caller must also queue a
    /// `Demand` request for it (S2: it asked for more urgency than the flight
    /// has). The race is granted once per flight.
    Joined { flight: Arc<Flight>, race: bool },
    /// A new flight: the caller queues it.
    Created(Arc<Flight>),
    /// No flight, and the slab has the extent now: read the slab.
    InSlab,
    /// The tier is shut down.
    Closed,
}

#[derive(Debug, Default)]
struct MapState {
    flights: HashMap<Key, Arc<Flight>>,
    closed: bool,
}

/// The flights in progress.
#[derive(Debug, Default)]
pub(crate) struct FlightMap {
    st: Mutex<MapState>,
}

impl FlightMap {
    /// Marks the flight of `key`, if there is one, as refused: the waiters
    /// have the bytes and the reader found them wrong, so the insert that is
    /// still to come is skipped.
    pub(crate) fn reject(&self, key: &Key) -> bool {
        match lock(&self.st).flights.get(key) {
            Some(f) => {
                f.rejected.store(true, Ordering::Release);
                true
            }
            None => false,
        }
    }

    /// Joins the flight of `key` or creates it. `in_slab` is asked under the
    /// lock when there is none (it must not block: the slab's index lookup).
    pub(crate) fn join_or_create(
        &self,
        key: Key,
        class: ReadClass,
        gens: &Arc<SegGens>,
        reset_gen: u64,
        in_slab: &dyn Fn(&Key) -> bool,
    ) -> Join {
        let mut st = lock(&self.st);
        if st.closed {
            return Join::Closed;
        }
        if let Some(f) = st.flights.get(&key) {
            let flight = Arc::clone(f);
            if class != ReadClass::Gc {
                flight.insert.store(true, Ordering::Release);
            }
            if class == ReadClass::Demand {
                flight.demanded.store(true, Ordering::Release);
            }
            let race = class == ReadClass::Demand
                && flight.class != ReadClass::Demand
                && !flight.is_complete()
                && flight
                    .raced
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
            if race {
                flight.attempts.fetch_add(1, Ordering::AcqRel);
            }
            return Join::Joined { flight, race };
        }
        if in_slab(&key) {
            return Join::InSlab;
        }
        let kind_key = (key.kind, key.seg);
        let flight = Arc::new(Flight::new(key, class, gens.token(kind_key), reset_gen));
        st.flights.insert(key, Arc::clone(&flight));
        Join::Created(flight)
    }

    /// Removes the key of `flight` (and only that flight's: a newer flight of
    /// the same key stays).
    fn remove(&self, flight: &Arc<Flight>) {
        let mut st = lock(&self.st);
        if st
            .flights
            .get(&flight.key)
            .is_some_and(|f| Arc::ptr_eq(f, flight))
        {
            st.flights.remove(&flight.key);
        }
    }

    /// Completes every flight with `Closed` and refuses new ones.
    pub(crate) fn close(&self) {
        let all: Vec<Arc<Flight>> = {
            let mut st = lock(&self.st);
            st.closed = true;
            st.flights.drain().map(|(_, f)| f).collect()
        };
        for f in all {
            f.complete(Err(FlightError::Closed));
        }
    }

    /// True after [`close`](Self::close): the tier is shut down.
    pub(crate) fn is_closed(&self) -> bool {
        lock(&self.st).closed
    }

    /// Flights in progress.
    pub(crate) fn len(&self) -> usize {
        lock(&self.st).flights.len()
    }
}

#[derive(Debug)]
enum Slot {
    /// Not finished: ends as a failure if the task ends.
    Open(Arc<Flight>),
    /// Completed with bytes; the key is removed by `release` or the drop.
    Delivered(Arc<Flight>),
    Done,
}

/// The flights a request task carries. Whatever way the task ends, the drop
/// completes what is open with an error and removes every key it holds.
#[derive(Debug)]
#[must_use]
pub(crate) struct RequestGuard {
    map: Arc<FlightMap>,
    slots: Vec<Slot>,
}

impl RequestGuard {
    pub(crate) fn new(map: Arc<FlightMap>, flights: Vec<Arc<Flight>>) -> Self {
        Self {
            map,
            slots: flights.into_iter().map(Slot::Open).collect(),
        }
    }

    /// Slots the guard was made with.
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    /// The flight of slot `i`, while it is held.
    pub(crate) fn flight(&self, i: usize) -> Option<&Arc<Flight>> {
        match self.slots.get(i)? {
            Slot::Open(f) | Slot::Delivered(f) => Some(f),
            Slot::Done => None,
        }
    }

    /// Takes the flight of slot `i` out when it is open.
    fn take_open(&mut self, i: usize) -> Option<Arc<Flight>> {
        let slot = self.slots.get_mut(i)?;
        if !matches!(slot, Slot::Open(_)) {
            return None;
        }
        match std::mem::replace(slot, Slot::Done) {
            Slot::Open(f) => Some(f),
            Slot::Delivered(_) | Slot::Done => None,
        }
    }

    /// Wakes the waiters of slot `i` with verified `bytes`. The key stays
    /// until [`release`](Self::release): the slab insert comes between.
    ///
    /// True when this call set the flight's result: only that request's bytes
    /// are the ones the waiters have, so only it may insert them. A twin
    /// (S2) whose `complete` lost leaves its slot `Done` and does not touch
    /// the key: the winner's `release` (or its guard's drop) removes it, and
    /// until then a refusal still finds the flight, so it stops the winner's
    /// insert (review 30 S1, R1). Its bytes must not reach the slab behind a
    /// refusal of the winner's.
    pub(crate) fn deliver(&mut self, i: usize, bytes: Bytes) -> bool {
        let Some(f) = self.take_open(i) else {
            return false;
        };
        let won = f.complete(Ok(bytes));
        if won {
            if let Some(slot) = self.slots.get_mut(i) {
                *slot = Slot::Delivered(f);
            }
        }
        won
    }

    /// Removes the key of a delivered slot (after the insert). A slot whose
    /// `deliver` lost is `Done` and does nothing.
    pub(crate) fn release(&mut self, i: usize) {
        let Some(slot) = self.slots.get_mut(i) else {
            return;
        };
        if !matches!(slot, Slot::Delivered(_)) {
            return;
        }
        if let Slot::Delivered(f) = std::mem::replace(slot, Slot::Done) {
            self.map.remove(&f);
        }
    }

    /// This request cannot deliver slot `i`. The waiters get `err` unless
    /// another request still carries the flight (the racing twin of S2).
    pub(crate) fn fail(&mut self, i: usize, err: FlightError) {
        if let Some(f) = self.take_open(i) {
            Self::end(&self.map, &f, err);
        }
    }

    fn end(map: &FlightMap, f: &Arc<Flight>, err: FlightError) {
        if f.attempts.fetch_sub(1, Ordering::AcqRel) <= 1 {
            // The key goes first: a waiter that wakes with the error and asks
            // again at once must start a new flight, not join this finished one
            // and get the same error back (found as a 1-in-20 flake of
            // `an_extent_404_means_corrupt_before_the_grace_and_notfound_after_it`).
            // `complete` may lose to a twin's success; the key goes either way.
            map.remove(f);
            f.complete(Err(err));
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let err = if self.map.is_closed() {
            FlightError::Closed
        } else {
            FlightError::Aborted
        };
        for slot in std::mem::take(&mut self.slots) {
            match slot {
                Slot::Open(f) => Self::end(&self.map, &f, err),
                Slot::Delivered(f) => self.map.remove(&f),
                Slot::Done => {}
            }
        }
    }
}

/// What the collector hands its batches to.
pub(crate) trait Dispatch: Send + Sync + 'static {
    /// Plans `batch` and starts its requests in `tasks`.
    fn dispatch(&self, batch: Vec<Item>, tasks: &mut JoinSet<()>);

    /// A request task ended in a panic or was cancelled otherwise than by the
    /// collector going away.
    fn task_failed(&self, err: &JoinError);
}

/// The collector: runs until every sender is gone or `stop` is notified, then
/// aborts the tasks it started **and waits until they ended**: a request task
/// owns an `Arc<Core>` (and with it the local volume and its `LOCK`), so the
/// end of this future is the point from which the tier holds nothing.
pub(crate) async fn collect(
    mut rx: mpsc::Receiver<Vec<Item>>,
    d: Arc<dyn Dispatch>,
    stop: Arc<Notify>,
) {
    let mut tasks: JoinSet<()> = JoinSet::new();
    loop {
        tokio::select! {
            // `notify_one` stores a permit, so a stop sent before this future
            // first ran is not lost.
            () = stop.notified() => break,
            Some(done) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(e) = done {
                    d.task_failed(&e);
                }
            }
            msg = rx.recv() => {
                let Some(mut batch) = msg else { break };
                while let Ok(more) = rx.try_recv() {
                    batch.extend(more);
                }
                d.dispatch(batch, &mut tasks);
            }
        }
    }
    tasks.shutdown().await;
}

/// Closes the flight map when dropped.
struct CloseOnEnd(Arc<FlightMap>);

impl Drop for CloseOnEnd {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// [`collect`], and whichever way it ends (a stop, every sender gone, a panic
/// of the dispatcher, the runtime dropping the task) the flight map is closed
/// (N13): the flights it still holds, the batch the dispatcher died on and
/// whatever was queued get `Closed` at once instead of waiting for their
/// deadline, and no read joins a flight nobody will run. `close` is
/// idempotent, so the tier's own stop (which closes first) is unchanged.
pub(crate) async fn run_collector(
    flights: Arc<FlightMap>,
    rx: mpsc::Receiver<Vec<Item>>,
    d: Arc<dyn Dispatch>,
    stop: Arc<Notify>,
) {
    let _end = CloseOnEnd(flights);
    collect(rx, d, stop).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn key(off: u32, clen: u32) -> Key {
        Key {
            kind: Kind::Data,
            seg: 7,
            off,
            clen,
        }
    }

    fn new_flight(m: &FlightMap, g: &Arc<SegGens>, k: Key, c: ReadClass) -> Arc<Flight> {
        match m.join_or_create(k, c, g, 0, &|_| false) {
            Join::Created(f) => f,
            other => panic!("expected a new flight, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_key_includes_clen() {
        let (m, g) = (FlightMap::default(), Arc::new(SegGens::default()));
        let a = new_flight(&m, &g, key(0, 100), ReadClass::Demand);
        let b = new_flight(&m, &g, key(0, 101), ReadClass::Demand);
        assert!(
            !Arc::ptr_eq(&a, &b),
            "two lengths of one offset shared a flight"
        );
        assert_eq!(m.len(), 2);
    }

    #[tokio::test]
    async fn a_joiner_gets_the_flight_and_a_creation_checks_the_slab() {
        let (m, g) = (FlightMap::default(), Arc::new(SegGens::default()));
        let k = key(0, 100);
        assert!(matches!(
            m.join_or_create(k, ReadClass::Demand, &g, 0, &|_| true),
            Join::InSlab
        ));
        let a = new_flight(&m, &g, k, ReadClass::Demand);
        // With a flight in progress the slab is not asked.
        let j = m.join_or_create(k, ReadClass::Demand, &g, 0, &|_| panic!("asked"));
        let Join::Joined { flight, race } = j else {
            panic!("not joined")
        };
        assert!(Arc::ptr_eq(&a, &flight));
        assert!(!race, "a demand joiner of a demand flight raced");
    }

    #[tokio::test]
    async fn a_demand_joiner_of_a_lower_class_flight_races_once() {
        for low in [ReadClass::Prefetch, ReadClass::Gc] {
            let (m, g) = (FlightMap::default(), Arc::new(SegGens::default()));
            let k = key(0, 100);
            let f = new_flight(&m, &g, k, low);
            let mut races = 0;
            for _ in 0..3 {
                let Join::Joined { race, .. } =
                    m.join_or_create(k, ReadClass::Demand, &g, 0, &|_| false)
                else {
                    panic!("not joined")
                };
                races += usize::from(race);
            }
            assert_eq!(races, 1, "{low:?}: the race is granted once per flight");
            assert_eq!(f.attempts.load(Ordering::Acquire), 2);
            // A prefetch joiner of a demand flight never races.
            let k2 = key(4096, 100);
            let _d = new_flight(&m, &g, k2, ReadClass::Demand);
            let Join::Joined { race, .. } =
                m.join_or_create(k2, ReadClass::Prefetch, &g, 0, &|_| false)
            else {
                panic!("not joined")
            };
            assert!(!race);
        }
    }

    #[tokio::test]
    async fn a_joiner_of_another_class_makes_a_gc_flight_insert() {
        let (m, g) = (FlightMap::default(), Arc::new(SegGens::default()));
        let k = key(0, 100);
        let f = new_flight(&m, &g, k, ReadClass::Gc);
        assert!(!f.wants_insert());
        let _ = m.join_or_create(k, ReadClass::Gc, &g, 0, &|_| false);
        assert!(!f.wants_insert());
        let _ = m.join_or_create(k, ReadClass::Prefetch, &g, 0, &|_| false);
        assert!(f.wants_insert());
    }

    #[test]
    fn a_refused_flight_is_marked_and_a_key_without_a_flight_is_not() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let k = key(0, 100);
        assert!(!m.reject(&k), "no flight, nothing to mark");
        let f = new_flight(&m, &g, k, ReadClass::Demand);
        assert!(!f.is_rejected());
        assert!(m.reject(&k));
        assert!(f.is_rejected());
        // A later reader of another class does not undo the refusal.
        let _ = m.join_or_create(k, ReadClass::Prefetch, &g, 0, &|_| false);
        assert!(f.is_rejected());
    }

    #[tokio::test]
    async fn delivery_wakes_all_waiters_then_release_frees_the_key() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let k = key(0, 100);
        let f = new_flight(&m, &g, k, ReadClass::Demand);
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                let f = Arc::clone(&f);
                tokio::spawn(async move { f.wait().await })
            })
            .collect();
        let mut guard = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        guard.deliver(0, Bytes::from_static(b"payload"));
        for w in waiters {
            let got = w.await.expect("waiter task");
            assert_eq!(got, Ok(Bytes::from_static(b"payload")));
        }
        // Delivered, not yet released: the key is still there for a joiner.
        assert_eq!(m.len(), 1, "the key left before the insert");
        guard.release(0);
        assert_eq!(m.len(), 0);
        drop(guard);
        assert_eq!(g.len(), 1, "the flight still holds its token");
        drop(f);
        assert_eq!(g.len(), 0, "the token was not released");
    }

    #[tokio::test]
    async fn a_twin_that_lost_leaves_the_key_to_the_winner() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let k = key(0, 100);
        let f = new_flight(&m, &g, k, ReadClass::Prefetch);
        let Join::Joined { race: true, .. } =
            m.join_or_create(k, ReadClass::Demand, &g, 0, &|_| false)
        else {
            panic!("the demand joiner was not granted the race")
        };
        let mut a = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        let mut b = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        assert!(a.deliver(0, Bytes::from_static(b"a")), "the winner lost");
        assert!(!b.deliver(0, Bytes::from_static(b"b")), "the twin won too");
        b.release(0);
        drop(b);
        assert_eq!(m.len(), 1, "the twin removed the winner's key");
        assert!(m.reject(&k), "a refusal found no flight to mark");
        assert!(f.is_rejected());
        a.release(0);
        assert_eq!(m.len(), 0, "the winner's release left the key");
    }

    #[tokio::test]
    async fn a_task_that_panics_frees_its_key_and_wakes_its_waiters() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let k = key(0, 100);
        let f = new_flight(&m, &g, k, ReadClass::Demand);
        let mut guard = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        let task = tokio::spawn(async move {
            let _held = &mut guard;
            panic!("the request task failed");
        });
        let got = tokio::time::timeout(Duration::from_secs(10), f.wait())
            .await
            .expect("the waiter was never woken");
        assert!(got.is_err());
        assert!(task.await.is_err(), "the task did not panic");
        assert_eq!(m.len(), 0, "the key of a dead flight stayed");
    }

    #[tokio::test]
    async fn an_aborted_task_frees_its_key() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let f = new_flight(&m, &g, key(0, 100), ReadClass::Demand);
        let guard = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        let task = tokio::spawn(async move {
            let _held = guard;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        let got = tokio::time::timeout(Duration::from_secs(10), f.wait())
            .await
            .expect("the waiter was never woken");
        assert!(got.is_err());
        assert_eq!(m.len(), 0);
    }

    #[tokio::test]
    async fn close_wakes_blocked_waiters_at_once() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let f = new_flight(&m, &g, key(0, 100), ReadClass::Demand);
        let w = {
            let f = Arc::clone(&f);
            tokio::spawn(async move { f.wait().await })
        };
        tokio::task::yield_now().await;
        m.close();
        let got = tokio::time::timeout(Duration::from_secs(10), w)
            .await
            .expect("close did not wake the waiter")
            .expect("waiter task");
        assert_eq!(got, Err(FlightError::Closed));
        assert!(matches!(
            m.join_or_create(key(8192, 100), ReadClass::Demand, &g, 0, &|_| false),
            Join::Closed
        ));
    }

    #[tokio::test]
    async fn the_twin_that_fails_leaves_the_flight_to_the_other() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let k = key(0, 100);
        let f = new_flight(&m, &g, k, ReadClass::Prefetch);
        let Join::Joined { race: true, .. } =
            m.join_or_create(k, ReadClass::Demand, &g, 0, &|_| false)
        else {
            panic!("no race")
        };
        let mut first = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        let mut twin = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        first.fail(0, FlightError::Io(io::ErrorKind::TimedOut));
        assert!(!f.is_complete(), "one failure ended a flight with a twin");
        assert_eq!(m.len(), 1);
        twin.deliver(0, Bytes::from_static(b"x"));
        assert_eq!(f.wait().await, Ok(Bytes::from_static(b"x")));
        twin.release(0);
        assert_eq!(m.len(), 0);
    }

    /// A failed flight leaves the map before its waiters are woken: the map's
    /// lock is held while the failing request runs, so the order shows. A waiter
    /// that wakes and asks again then starts a new flight.
    #[test]
    fn a_failed_flight_leaves_the_map_before_its_waiters_wake() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let f = new_flight(&m, &g, key(0, 100), ReadClass::Demand);
        let mut guard = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        let held = lock(&m.st);
        let failing = std::thread::spawn(move || {
            guard.fail(0, FlightError::NotFound("object"));
        });
        // The request has taken its attempt and is at the map's lock.
        while f.attempts.load(Ordering::Acquire) != 0 {
            std::thread::yield_now();
        }
        for _ in 0..20_000 {
            assert!(
                !f.is_complete(),
                "the waiters were woken while the key was still in the map"
            );
            std::thread::yield_now();
        }
        drop(held);
        failing.join().expect("failing request");
        assert!(f.is_complete());
        assert_eq!(m.len(), 0);
    }

    #[tokio::test]
    async fn both_requests_failing_ends_the_flight_with_the_error() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let k = key(0, 100);
        let f = new_flight(&m, &g, k, ReadClass::Prefetch);
        let _ = m.join_or_create(k, ReadClass::Demand, &g, 0, &|_| false);
        let mut a = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        let mut b = RequestGuard::new(Arc::clone(&m), vec![Arc::clone(&f)]);
        a.fail(0, FlightError::NotFound("object"));
        b.fail(0, FlightError::NotFound("object"));
        assert_eq!(f.wait().await, Err(FlightError::NotFound("object")));
        assert_eq!(m.len(), 0);
    }

    #[test]
    fn a_mark_invalidates_the_tokens_of_a_segment_while_it_stands() {
        let g = Arc::new(SegGens::default());
        let a = g.token((Kind::Data, 7));
        let other = g.token((Kind::Data, 8));
        assert!(a.is_current());
        g.bump((Kind::Data, 7));
        assert!(!a.is_current());
        assert!(other.is_current(), "another segment was invalidated");
        // A token taken after the delete is stale from the start (S7).
        let b = g.token((Kind::Data, 7));
        assert!(!b.is_current());
        // The mark is of the container kind and the id.
        assert!(g.token((Kind::Node, 7)).is_current());
        // Claims are released with their tokens; the marks stay.
        g.bump((Kind::Data, 99));
        drop((a, b, other));
        assert_eq!(g.len(), 0);
        assert!(!g.token((Kind::Data, 99)).is_current());
    }

    #[test]
    fn a_cancelled_mark_never_revives_an_old_token() {
        let g = Arc::new(SegGens::default());
        let k = (Kind::Data, 7);
        let a = g.token(k);
        g.bump(k);
        assert!(g.cancel(k));
        assert!(!a.is_current(), "a token from before the mark revived");
        let b = g.token(k);
        assert!(b.is_current());
        drop(b);
        assert!(!a.is_current(), "dropping another token revived it");
        let c = g.token(k);
        assert!(c.is_current());
        g.bump(k);
        assert!(g.cancel(k));
        assert!(!c.is_current());
        assert!(!a.is_current());
        drop((a, c));
        assert_eq!(g.len(), 0);
        assert!(lock(&g.m).gens.is_empty(), "a generation entry leaked");
        // A cancel with no token alive leaves no entry either.
        g.bump(k);
        assert!(g.cancel(k));
        assert!(lock(&g.m).gens.is_empty(), "a cancel left its entry");
    }

    #[test]
    fn an_error_is_rebuilt_without_an_os_code() {
        let e = Error::Io(io::Error::from_raw_os_error(5));
        let Error::Io(rebuilt) = Error::from(FlightError::from(&e)) else {
            panic!("not an Io error")
        };
        assert_eq!(rebuilt.raw_os_error(), None);
        let t = Error::from(FlightError::from(&Error::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "x",
        ))));
        assert!(matches!(t, Error::Io(ref i) if i.kind() == io::ErrorKind::TimedOut));
    }

    struct Fake {
        batches: Mutex<Vec<usize>>,
    }

    impl Dispatch for Fake {
        fn dispatch(&self, batch: Vec<Item>, _tasks: &mut JoinSet<()>) {
            lock(&self.batches).push(batch.len());
        }

        fn task_failed(&self, _err: &JoinError) {}
    }

    #[tokio::test]
    async fn the_collector_drains_what_is_queued_into_one_batch() {
        let (m, g) = (FlightMap::default(), Arc::new(SegGens::default()));
        let (tx, rx) = mpsc::channel(8);
        let items: Vec<Vec<Item>> = (0..5u32)
            .map(|i| {
                vec![Item {
                    flight: new_flight(&m, &g, key(i * 4096, 100), ReadClass::Demand),
                    class: ReadClass::Demand,
                }]
            })
            .collect();
        for it in items {
            tx.send(it).await.expect("queue");
        }
        drop(tx);
        let fake = Arc::new(Fake {
            batches: Mutex::new(Vec::new()),
        });
        collect(rx, fake.clone(), Arc::new(Notify::new())).await;
        assert_eq!(*lock(&fake.batches), vec![5]);
    }

    /// A dispatcher that dies on its first batch.
    struct Dies;

    impl Dispatch for Dies {
        fn dispatch(&self, _batch: Vec<Item>, _tasks: &mut JoinSet<()>) {
            panic!("the dispatcher died");
        }

        fn task_failed(&self, _err: &JoinError) {}
    }

    /// N13: the collector's task dies on its first batch. The flights of that
    /// batch and of what was queued behind it are completed `Closed` at once
    /// and the map refuses new ones.
    #[tokio::test]
    async fn a_dead_collector_closes_the_map() {
        let (m, g) = (Arc::new(FlightMap::default()), Arc::new(SegGens::default()));
        let (tx, rx) = mpsc::channel(8);
        let a = new_flight(&m, &g, key(0, 100), ReadClass::Demand);
        let b = new_flight(&m, &g, key(4096, 100), ReadClass::Demand);
        for f in [&a, &b] {
            tx.send(vec![Item {
                flight: Arc::clone(f),
                class: ReadClass::Demand,
            }])
            .await
            .expect("queue");
        }
        let task = tokio::spawn(run_collector(
            Arc::clone(&m),
            rx,
            Arc::new(Dies),
            Arc::new(Notify::new()),
        ));
        assert!(task.await.expect_err("the task panicked").is_panic());
        assert!(
            m.is_closed(),
            "the map stayed open after the collector died"
        );
        assert_eq!(m.len(), 0);
        for f in [&a, &b] {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), f.wait()).await,
                Ok(Err(FlightError::Closed))
            ));
        }
        assert!(matches!(
            m.join_or_create(key(8192, 100), ReadClass::Demand, &g, 0, &|_| false),
            Join::Closed
        ));
    }
}
