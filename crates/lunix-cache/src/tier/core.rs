//! The state the tier's read paths and its request tasks share (M10, C3).
//!
//! # Locks and threads
//!
//! Every slab, inventory and sidecar call blocks on file I/O. The sync trait
//! methods run on the engine's helper threads and call them in place; the
//! request tasks run on the runtime and send each such call through
//! `spawn_blocking`, never on a worker and never while holding a lock across
//! an `.await`.
//!
//! Lock order: the persist gate, then the flight map, then a slab / inventory
//! / sidecar lock (the slab `state`, the `SegGens` mutex), then the space
//! gate's mutex, which is a leaf. The inserts call `try_charge` with
//! the persist gate held for reading (never with a slab lock held), and the
//! sidecar put of an eviction calls `charge` the same way; that is
//! safe because the gate's `try_charge`, `charge` and `release` take its state
//! mutex for a ledger edit only and call nothing while they hold it, and its
//! ladder steps run with that mutex dropped. So a step that takes the persist
//! gate (M12's evict door holds it for reading across its writes and the
//! unlink; `delete` and `reset` take it for writing) cannot close a cycle with
//! an insert. The inventory's write lock comes before the `SegGens` mutex
//! (the rebuild's skip takes the mutex under it), and a forced rebuild holds
//! that write lock for its whole LIST. The door releases space after it dropped the gate. That property of `lunix-space` must stay: a step is
//! never called from inside `reserve`, `charge`, `try_charge` or `release`.
//! `reject_key` takes the flight map under the persist gate held for writing,
//! and `join_or_create` takes the slab `state` lock and the `SegGens` mutex
//! under the flight map. Nothing takes the gate under the flight map, so there
//! is no cycle.
//!
//! # The persist gate
//!
//! Everything a request writes after the bucket answered (a slab insert, a
//! sidecar, an inventory size) is done holding the gate for reading and after
//! checking that the tier was not reset and the segment not deleted since the
//! flight started. `reset` and `delete` take it for writing for the bump
//! itself, so no persist step that passed its check is still running when they
//! go on to clear (S8a, N11). `reject_key` (a reader refused the bytes) does
//! the same, so a refusal that comes while the insert is still to be made
//! stops it instead of finding nothing to remove.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::Duration;

use bytes::Bytes;
use lunix_format::segment::ContainerKind;
use lunix_format::{Hint, ObjId};
use lunix_iface::clock::Clock;
use lunix_iface::crypto::{ExtentCodec, MetaCodec};
use lunix_iface::space::SpaceGate;
use lunix_iface::store::{PackRead, SegmentStore};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, Result};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::inventory::sidecar::Sidecars;
use crate::inventory::Inventory;
use crate::slab::entry::{Key, Kind};
use crate::slab::Slab;

use super::fetch::{timeout_error, Fetcher};
use super::flight::{FlightMap, Item, Join, SegGens, SegToken};
use super::stats::{bump, Counters};
use super::verify::{check_data, check_node, VerifyError};
use super::{CacheEvents, TierConfig};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(PoisonError::into_inner)
}

/// The container kind a slab key kind lives in.
pub(crate) fn container_kind(kind: Kind) -> ContainerKind {
    match kind {
        Kind::Data => ContainerKind::Segment,
        Kind::Node => ContainerKind::MapPack,
    }
}

/// Everything that exists only when there is a backend: with none the tier is
/// a pure pass-through, creates no `cache/` and charges no `Cache` (Q9).
pub(crate) struct Remote {
    pub(crate) fetch: Fetcher,
    pub(crate) slab: Slab,
    pub(crate) inventory: Inventory,
    pub(crate) sidecars: Sidecars,
}

/// The slab key kind of a container kind.
pub(crate) fn kind_of(ck: ContainerKind) -> Kind {
    match ck {
        ContainerKind::Segment => Kind::Data,
        ContainerKind::MapPack => Kind::Node,
    }
}

/// The fence state and the grace after it (Q5, S7).
///
/// After the lease is fenced the bucket may be reached for reads only until
/// the last `valid_until` this tier saw plus `remote_grace`, because the new
/// owner's GC may delete what this volume names. `AuthorityState::valid_until`
/// is empty once fenced, so the last value is remembered; a tier built while
/// fenced has none and counts as past the grace. Past it a 404 on an extent or
/// a node is `NotFound` (not corruption) and `remote_trusted` goes false and
/// stays false until `reset`.
pub(crate) struct Grace {
    state: Arc<dyn AuthorityState>,
    clock: Arc<dyn Clock>,
    grace: Duration,
    last_valid: Mutex<Option<Duration>>,
    trusted: AtomicBool,
}

impl Grace {
    pub(crate) fn new(
        state: Arc<dyn AuthorityState>,
        clock: Arc<dyn Clock>,
        grace: Duration,
    ) -> Self {
        let g = Self {
            state,
            clock,
            grace,
            last_valid: Mutex::new(None),
            trusted: AtomicBool::new(true),
        };
        g.observe();
        g
    }

    /// The configured fence grace (`gc_remote_grace`).
    pub(crate) fn configured(&self) -> Duration {
        self.grace
    }

    /// Remembers the newest `valid_until` while the lease is not fenced.
    fn observe(&self) {
        if self.state.fence().is_fenced() {
            return;
        }
        if let Some(v) = self.state.valid_until().filter(|v| !v.is_zero()) {
            let mut last = lock(&self.last_valid);
            if last.is_none_or(|l| v > l) {
                *last = Some(v);
            }
        }
    }

    /// True when the fence grace is over. Clears `remote_trusted` the first
    /// time it is seen.
    pub(crate) fn past_grace(&self) -> bool {
        self.observe();
        if !self.state.fence().is_fenced() {
            return false;
        }
        let past = match *lock(&self.last_valid) {
            None => true,
            Some(v) => self.clock.monotonic() > v.saturating_add(self.grace),
        };
        if past {
            self.trusted.store(false, Ordering::Release);
        }
        past
    }

    /// True while this owner's lease is `Live` and its own clock is before
    /// `valid_until`. The clock is compared here and not left to the fence
    /// state, which another thread sets only after it wakes (the write path
    /// does the same). A missing `valid_until` is not live: eviction fails
    /// closed. The door calls it with the persist gate held, so an
    /// `AuthorityState` implementation must never wait on a tier lock.
    pub(crate) fn lease_live(&self) -> bool {
        matches!(self.state.fence(), FenceState::Live)
            && self
                .state
                .valid_until()
                .is_some_and(|v| self.clock.monotonic() < v)
    }

    pub(crate) fn remote_trusted(&self) -> bool {
        self.trusted.load(Ordering::Acquire)
    }

    /// `reset` only.
    pub(crate) fn trust_again(&self) {
        self.trusted.store(true, Ordering::Release);
    }
}

pub(crate) struct Core {
    pub(crate) local: Arc<dyn SegmentStore>,
    pub(crate) local_packs: Arc<dyn PackRead>,
    pub(crate) remote: Option<Remote>,
    pub(crate) codec: Arc<dyn ExtentCodec>,
    pub(crate) meta: Arc<dyn MetaCodec>,
    pub(crate) cfg: TierConfig,
    pub(crate) ovh: u32,
    pub(crate) counters: Arc<Counters>,
    pub(crate) flights: Arc<FlightMap>,
    pub(crate) gens: Arc<SegGens>,
    pub(crate) footer_flights: super::footers::FooterFlights,
    pub(crate) rebuild: Mutex<()>,
    pub(crate) gate: RwLock<()>,
    pub(crate) reset_gen: AtomicU64,
    pub(crate) events: OnceLock<Arc<dyn CacheEvents>>,
    pub(crate) space: Arc<dyn SpaceGate>,
    pub(crate) grace: Grace,
    pub(crate) rt: Handle,
    /// Closures of [`Core::blocking`] that have not returned. An aborted
    /// request task drops its future but not the closure it already handed to
    /// the blocking pool, which keeps an `Arc<Core>` (the local volume and its
    /// `LOCK`) until it returns: the tier's stop waits for this to reach zero.
    pub(crate) in_blocking: Arc<AtomicUsize>,
}

/// One closure of [`Core::blocking`] in flight; dropped after the closure's
/// own `Arc<Core>`.
struct InBlocking(Arc<AtomicUsize>);

impl InBlocking {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for InBlocking {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Core {
    /// Runs `f` on a blocking thread.
    pub(crate) async fn blocking<T, F>(self: &Arc<Self>, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Core) -> T + Send + 'static,
    {
        let me = Arc::clone(self);
        let live = InBlocking::enter(&self.in_blocking);
        tokio::task::spawn_blocking(move || {
            let out = f(&me);
            // The core goes first: when the count reads zero, this closure
            // no longer holds the local volume.
            drop(me);
            drop(live);
            out
        })
        .await
        .map_err(|_panicked| super::fetch::remote_failed())
    }

    /// The local store, then the slab, on the calling (blocking) thread.
    /// `Ok(true)`: `out` has the extent appended.
    ///
    /// # Errors
    /// The local store's, other than `NotFound`.
    pub(crate) fn lookup(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<bool> {
        match self.local.read_extent(hint, out) {
            Ok(()) => {
                bump(&self.counters.local_hits);
                if let Some(ev) = self.events.get() {
                    ev.local_hit(hint.seg);
                }
                return Ok(true);
            }
            Err(Error::NotFound { .. }) => {}
            Err(e) => return Err(e),
        }
        Ok(self.slab_get(&Key::data(hint), out))
    }

    /// The slab's copy of `key` appended to `out`.
    pub(crate) fn slab_get(&self, key: &Key, out: &mut Vec<u8>) -> bool {
        let Some(r) = &self.remote else {
            return false;
        };
        let hit = if out.is_empty() {
            r.slab.get(key, out)
        } else {
            let mut tmp = Vec::new();
            let hit = r.slab.get(key, &mut tmp);
            if hit {
                out.extend_from_slice(&tmp);
            }
            hit
        };
        if hit {
            bump(&self.counters.slab_hits);
            if let Some(ev) = self.events.get() {
                ev.slab_hit(key);
            }
        }
        hit
    }

    /// Checks the bytes of one extent before anything is cached or served.
    pub(crate) fn verify(&self, key: &Key, bytes: &[u8]) -> std::result::Result<(), VerifyError> {
        match key.kind {
            Kind::Data => check_data(&*self.codec, self.cfg.chunk_size, key.clen, bytes),
            Kind::Node => check_node(&*self.codec, key.clen, bytes),
        }
        .map(|_| ())
    }

    /// Puts verified bytes in the slab if the flight wants that and nothing
    /// invalidated it since it started. Best effort: a cache that cannot store
    /// loses only speed, and the slab counts its own refusals.
    pub(crate) fn persist_extent(&self, f: &super::flight::Flight, bytes: &[u8]) {
        let Some(r) = &self.remote else {
            return;
        };
        if !f.wants_insert() {
            bump(&self.counters.inserts_skipped_gc);
            return;
        }
        let _gate = read(&self.gate);
        if !self.persist_current(f.reset_gen(), f.token()) {
            bump(&self.counters.inserts_skipped_stale);
            return;
        }
        // Checked under the gate: `reject` sets the flag holding it for
        // writing, so a refusal is either seen here or finds the entry.
        if f.is_rejected() {
            bump(&self.counters.inserts_skipped_rejected);
            return;
        }
        // A refusal is counted by the slab and costs only a later fetch.
        let origin = if f.is_prefetch() {
            crate::slab::Origin::Prefetch
        } else {
            crate::slab::Origin::Demand
        };
        let outcome = r.slab.insert_as(*f.key(), bytes, origin);
        if outcome == crate::slab::InsertOutcome::Stored {
            if let (Some(ev), Some(len)) =
                (self.events.get(), crate::slab::entry_len(f.key(), self.ovh))
            {
                ev.inserted(f.key(), len, origin);
            }
        }
    }

    /// A reader refused the bytes of `key` (R1, R2): stops an insert of them
    /// that is still to come and drops one already made. Takes the gate for
    /// writing, as `delete` does, so no insert is half way.
    pub(crate) fn reject_key(&self, key: &Key) {
        let Some(r) = &self.remote else {
            return;
        };
        let _gate = write(&self.gate);
        self.flights.reject(key);
        // Best effort: a copy that stays is refused again by the same check
        // on its next read.
        if r.slab.remove(key) {
            if let Some(ev) = self.events.get() {
                ev.removed(key);
            }
        }
    }

    /// True while a flight that started in reset generation `reset_gen` with
    /// `token` may still persist. The caller holds the gate for reading.
    pub(crate) fn persist_current(&self, reset_gen: u64, token: &super::flight::SegToken) -> bool {
        self.reset_gen.load(Ordering::Acquire) == reset_gen && token.is_current()
    }

    /// The inventory's name for `seg`, when it is a segment it knows.
    pub(crate) fn inventory_names(&self, seg: u64) -> bool {
        let Some(r) = &self.remote else {
            return false;
        };
        ObjId::from_raw(seg)
            .ok()
            .is_some_and(|id| r.inventory.get(id).is_some())
    }

    /// What a failed read of the bucket means for an extent or node read: a
    /// 404 on a segment the inventory names is corruption, past the fence grace
    /// or on anything else it is `NotFound`; everything else passes unchanged
    /// (and carries no OS code).
    pub(crate) fn classify(&self, e: Error, kind: Kind, seg: u64) -> Error {
        let Error::NotFound { .. } = e else {
            return e;
        };
        let what = match kind {
            Kind::Data => "segment",
            Kind::Node => "map pack",
        };
        if self.grace.past_grace() {
            bump(&self.counters.remote_gone_after_fence);
            return Error::NotFound { what };
        }
        if kind == Kind::Data && self.inventory_names(seg) {
            // `Error` holds static strings only: the object goes in the event.
            tracing::warn!(
                seg,
                "tier: an object the inventory names is missing from the bucket"
            );
            bump(&self.counters.named_object_missing);
            return Error::Corrupt {
                what: "segment",
                detail: "named object missing from the bucket",
            };
        }
        Error::NotFound { what }
    }

    /// Reads `keys` from the bucket through the flights: the one door every
    /// miss goes through. One result per key, in order.
    ///
    /// The whole call, the wait for room in the collector's queue included
    /// (N10), is bounded by `read_timeout`. A timed out read leaves its flight
    /// running.
    pub(crate) async fn fetch_extents(
        self: &Arc<Self>,
        tx: &mpsc::Sender<Vec<Item>>,
        keys: &[Key],
        class: lunix_s3::ReadClass,
    ) -> Vec<Result<Bytes>> {
        self.fetch_extents_flags(tx, keys, class).await.0
    }

    /// [`fetch_extents`](Self::fetch_extents), and per key whether this call
    /// started the flight (so the request is this call's own, not another
    /// read's that this one joined).
    pub(crate) async fn fetch_extents_flags(
        self: &Arc<Self>,
        tx: &mpsc::Sender<Vec<Item>>,
        keys: &[Key],
        class: lunix_s3::ReadClass,
    ) -> (Vec<Result<Bytes>>, Vec<bool>) {
        let mut created = vec![false; keys.len()];
        let deadline = Instant::now() + self.cfg.read_timeout;
        let mut out: Vec<Option<Result<Bytes>>> = keys.iter().map(|_| None).collect();
        // A key the slab named when the flight map was asked is read from the
        // slab; one whose entry turns out bad goes round again.
        for _round in 0..3 {
            let todo: Vec<usize> = out
                .iter()
                .enumerate()
                .filter_map(|(i, o)| o.is_none().then_some(i))
                .collect();
            if todo.is_empty() {
                break;
            }
            self.fetch_round(tx, keys, class, deadline, &todo, &mut out, &mut created)
                .await;
        }
        let results = out
            .into_iter()
            .map(|o| o.unwrap_or_else(|| Err(super::fetch::remote_failed())))
            .collect();
        (results, created)
    }

    #[allow(clippy::too_many_arguments, reason = "one round's parts, named")]
    async fn fetch_round(
        self: &Arc<Self>,
        tx: &mpsc::Sender<Vec<Item>>,
        keys: &[Key],
        class: lunix_s3::ReadClass,
        deadline: Instant,
        todo: &[usize],
        out: &mut [Option<Result<Bytes>>],
        created: &mut [bool],
    ) {
        let Some(remote) = &self.remote else {
            for &i in todo {
                out[i] = Some(Err(Error::NotFound { what: "extent" }));
            }
            return;
        };
        let permit = match tokio::time::timeout_at(deadline, tx.reserve()).await {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => {
                for &i in todo {
                    out[i] = Some(Err(Error::Closed));
                }
                return;
            }
            Err(_) => {
                bump(&self.counters.remote_read_timeouts);
                for &i in todo {
                    out[i] = Some(Err(timeout_error()));
                }
                return;
            }
        };
        let reset_gen = self.reset_gen.load(Ordering::Acquire);
        let mut batch: Vec<Item> = Vec::new();
        let mut waits: Vec<(usize, Arc<super::flight::Flight>)> = Vec::new();
        let mut from_slab: Vec<usize> = Vec::new();
        // Nothing below awaits until the batch is sent, so a dropped future
        // never leaves a flight that nobody queued.
        for &i in todo {
            let join = self
                .flights
                .join_or_create(keys[i], class, &self.gens, reset_gen, &|k| {
                    remote.slab.contains(k)
                });
            match join {
                Join::Created(f) => {
                    created[i] = true;
                    bump(match keys[i].kind {
                        Kind::Data => &self.counters.flights_started,
                        Kind::Node => &self.counters.node_flights_started,
                    });
                    batch.push(Item {
                        flight: Arc::clone(&f),
                        class,
                    });
                    waits.push((i, f));
                }
                Join::Joined { flight, race } => {
                    bump(match keys[i].kind {
                        Kind::Data => &self.counters.flights_joined,
                        Kind::Node => &self.counters.node_flights_joined,
                    });
                    if race {
                        bump(&self.counters.demand_races);
                        batch.push(Item {
                            flight: Arc::clone(&flight),
                            class: lunix_s3::ReadClass::Demand,
                        });
                    }
                    waits.push((i, flight));
                }
                Join::InSlab => from_slab.push(i),
                Join::Closed => out[i] = Some(Err(Error::Closed)),
            }
        }
        if batch.is_empty() {
            drop(permit);
        } else {
            permit.send(batch);
        }
        for (i, f) in waits {
            out[i] = Some(match tokio::time::timeout_at(deadline, f.wait()).await {
                Ok(Ok(bytes)) => {
                    bump(&self.counters.remote_reads);
                    Ok(bytes)
                }
                Ok(Err(fe)) => Err(fe.into()),
                Err(_) => {
                    bump(&self.counters.remote_read_timeouts);
                    Err(timeout_error())
                }
            });
        }
        for i in from_slab {
            let key = keys[i];
            let got = self
                .blocking(move |c| {
                    let mut v = Vec::new();
                    c.slab_get(&key, &mut v).then_some(v)
                })
                .await;
            match got {
                Ok(Some(v)) => out[i] = Some(Ok(Bytes::from(v))),
                // A bad entry was dropped by the slab: ask the bucket.
                Ok(None) => {}
                Err(e) => out[i] = Some(Err(e)),
            }
        }
    }

    /// Stores the size the bucket showed for `id` when the inventory names it
    /// and neither a delete nor a reset invalidated `token`.
    pub(crate) async fn store_size(
        self: &Arc<Self>,
        token: &Arc<SegToken>,
        reset_gen: u64,
        id: ObjId,
        size: u64,
    ) {
        let token = Arc::clone(token);
        let done = self
            .blocking(move |c| c.persist_size(&token, reset_gen, id, size))
            .await;
        if matches!(done, Ok(true)) {
            bump(&self.counters.sizes_corrected);
        }
    }

    fn persist_size(&self, token: &SegToken, reset_gen: u64, id: ObjId, size: u64) -> bool {
        let Some(r) = &self.remote else {
            return false;
        };
        let _gate = read(&self.gate);
        if !self.persist_current(reset_gen, token) {
            return false;
        }
        // Update only: a record `retire_cache` forgot must stay forgotten.
        match r.inventory.update_size(id, size) {
            Ok(changed) => changed,
            Err(e) => {
                tracing::warn!(error = %e, "tier: cannot store a corrected size");
                false
            }
        }
    }
}
