//! The request tasks (M10, C3): what the collector's batches turn into.
//!
//! The dispatcher plans a batch ([`super::plan`]) and starts one task per
//! request. A task fetches its bytes, checks each wanted extent before
//! anything is cached or served, wakes the flights' waiters with the verified
//! bytes, inserts them in the slab (unless the flight is a `gc()` one) and
//! only then frees the keys. Whatever happens to the task, its
//! [`RequestGuard`] frees the keys.
//!
//! # Checks and refetch (S12)
//!
//! An extent that fails its check is fetched once more by itself; if the
//! second copy fails too, the waiters get the error (`Auth` for a tag or id
//! mismatch, `Corrupt` for structure) and nothing is cached. The engine, not
//! the tier, decides what an `Auth` means for the volume.
//!
//! # Whole objects (S13, S6b)
//!
//! A request the planner made whole is verified by the footer in the object's
//! own tail, and that footer is persisted as a sidecar once the region matches
//! its `seg_hash`. A region whose `seg_hash` differs from the footer's serves
//! the wanted extents that verify on their own (counted `seg_hash_failures`;
//! no sidecar is written from it). A size the inventory had wrong makes the GET
//! fail or the object differ in length: one HEAD, one retry, and the corrected
//! size is stored.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use lunix_format::segment::{split_container, Trailer};
use lunix_format::ObjId;
use lunix_iface::Error;
use lunix_s3::ObjectKey;
use tokio::task::{JoinError, JoinSet};

use crate::slab::entry::{Key, Kind};

use super::core::{container_kind, Core};
use super::flight::{Dispatch, Flight, FlightError, Item, RequestGuard, SegToken};
use super::footer::{check_seg_hash, open_whole};
use super::plan::{highest, plan, Fetch, PlanConfig, Request, Want};
use super::stats::bump;
use super::verify::VerifyError;

/// Plans the collector's batches and starts their requests.
pub(crate) struct Dispatcher {
    pub(crate) core: Arc<Core>,
}

fn fail_items(core: &Core, items: Vec<Item>, err: &Error) {
    let fe = FlightError::from(err);
    let n = items.len();
    let mut guard = RequestGuard::new(
        Arc::clone(&core.flights),
        items.into_iter().map(|i| i.flight).collect(),
    );
    for i in 0..n {
        guard.fail(i, fe);
    }
}

impl Dispatch for Dispatcher {
    fn dispatch(&self, batch: Vec<Item>, tasks: &mut JoinSet<()>) {
        let core = &self.core;
        let Some(remote) = &core.remote else {
            fail_items(core, batch, &Error::Closed);
            return;
        };
        // The same flight twice in one batch (a racing request of S2 queued
        // beside its own flight's) is one want of the higher class; a flight
        // that is already done needs no request.
        let mut items: Vec<Item> = Vec::with_capacity(batch.len());
        let mut first: HashMap<Key, usize> = HashMap::new();
        for it in batch {
            let key = *it.flight.key();
            let same = first
                .get(&key)
                .and_then(|&i| items.get_mut(i))
                .filter(|p| Arc::ptr_eq(&p.flight, &it.flight));
            if let Some(prev) = same {
                prev.class = highest(prev.class, it.class);
                it.flight.drop_attempt();
            } else if it.flight.is_complete() {
                it.flight.drop_attempt();
            } else {
                first.entry(key).or_insert(items.len());
                items.push(it);
            }
        }
        let wants: Vec<Want> = items
            .iter()
            .map(|i| Want {
                key: *i.flight.key(),
                class: i.class,
            })
            .collect();
        let cfg = PlanConfig {
            ovh: core.ovh,
            range_max: remote.fetch.range_max(),
        };
        let size_of = |kind: Kind, seg: u64| {
            if kind != Kind::Data {
                return None;
            }
            ObjId::from_raw(seg)
                .ok()
                .and_then(|id| remote.inventory.size(id))
        };
        let requests = match plan(&cfg, &wants, &size_of) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "tier: a batch cannot be planned");
                fail_items(
                    core,
                    items,
                    &Error::Corrupt {
                        what: "extent",
                        detail: "hint does not fit its container",
                    },
                );
                return;
            }
        };
        let mut slots: Vec<Option<Item>> = items.into_iter().map(Some).collect();
        for req in requests {
            let flights: Vec<Arc<Flight>> = req
                .placed
                .iter()
                .filter_map(|p| slots.get_mut(p.want).and_then(Option::take))
                .map(|i| i.flight)
                .collect();
            let guard = RequestGuard::new(Arc::clone(&core.flights), flights);
            if guard.len() != req.placed.len() {
                // The planner places every want exactly once; a request that
                // lost one is dropped here and its guard frees the keys.
                tracing::error!("tier: the planner placed a want twice");
                continue;
            }
            tasks.spawn(run_request(Arc::clone(core), req, guard));
        }
        // Anything the plan did not place is freed the same way.
        let rest: Vec<Item> = slots.into_iter().flatten().collect();
        if !rest.is_empty() {
            tracing::error!("tier: the planner left a want out");
            fail_items(core, rest, &Error::Closed);
        }
    }

    fn task_failed(&self, err: &JoinError) {
        if err.is_panic() {
            bump(&self.core.counters.flight_tasks_panicked);
            tracing::error!(error = %err, "tier: a request task panicked; its flights were freed");
        }
    }
}

async fn run_request(core: Arc<Core>, mut req: Request, mut guard: RequestGuard) {
    // From here a slot is the position in `placed`.
    for (i, p) in req.placed.iter_mut().enumerate() {
        p.want = i;
    }
    core.run_request(&req, &mut guard).await;
}

/// The footer of an authenticated whole object, to be written as a sidecar.
struct WholeFooter {
    token: Arc<SegToken>,
    reset_gen: u64,
    id: ObjId,
    trailer: Trailer,
    object: Bytes,
}

/// One extent of a fetched region.
struct Part {
    slot: usize,
    /// Offset of the extent in the object.
    at: u64,
    len: u64,
    bytes: Option<Bytes>,
}

fn slice(region: &Bytes, at: u64, len: u64) -> Option<Bytes> {
    let start = usize::try_from(at).ok()?;
    let end = start.checked_add(usize::try_from(len).ok()?)?;
    (end <= region.len()).then(|| region.slice(start..end))
}

impl Core {
    fn fail_slots(&self, guard: &mut RequestGuard, req: &Request, err: &Error) {
        let fe = FlightError::from(err);
        for p in &req.placed {
            guard.fail(p.want, fe);
        }
    }

    pub(crate) async fn run_request(self: &Arc<Self>, req: &Request, guard: &mut RequestGuard) {
        let Some(remote) = &self.remote else {
            self.fail_slots(guard, req, &Error::Closed);
            return;
        };
        let Ok(id) = ObjId::from_raw(req.seg) else {
            self.fail_slots(
                guard,
                req,
                &Error::Corrupt {
                    what: "extent",
                    detail: "hint names an invalid object",
                },
            );
            return;
        };
        let key = match remote.fetch.key(container_kind(req.kind), id) {
            Ok(k) => k,
            Err(e) => {
                self.fail_slots(guard, req, &e);
                return;
            }
        };
        // Seeing the grace over clears `remote_trusted`, once and for all.
        let _past = self.grace.past_grace();
        match &req.fetch {
            Fetch::Range(r) => self.run_range(&key, req, r.clone(), guard).await,
            Fetch::Whole { size } => self.run_whole(&key, id, req, *size, guard).await,
        }
    }

    async fn run_range(
        self: &Arc<Self>,
        key: &ObjectKey,
        req: &Request,
        range: Range<u64>,
        guard: &mut RequestGuard,
    ) {
        let Some(remote) = &self.remote else {
            self.fail_slots(guard, req, &Error::Closed);
            return;
        };
        let start = range.start;
        let bytes = match remote.fetch.range(key, range, req.class).await {
            Ok(b) => b,
            Err(e) => {
                let e = self.classify(e, req.kind, req.seg);
                self.fail_slots(guard, req, &e);
                return;
            }
        };
        let parts = req
            .placed
            .iter()
            .map(|p| Part {
                slot: p.want,
                at: start.saturating_add(p.at),
                len: p.len,
                bytes: slice(&bytes, p.at, p.len),
            })
            .collect();
        self.deliver_checked(key, req, guard, parts, None).await;
    }

    async fn run_whole(
        self: &Arc<Self>,
        key: &ObjectKey,
        id: ObjId,
        req: &Request,
        hinted: u64,
        guard: &mut RequestGuard,
    ) {
        let Some(remote) = &self.remote else {
            self.fail_slots(guard, req, &Error::Closed);
            return;
        };
        let ck = container_kind(req.kind);
        let mut size = hinted;
        let mut size_checked = false;
        let mut refetched = false;
        loop {
            let object = match remote.fetch.whole(key, req.class, size).await {
                Ok(o) => o,
                Err(e @ Error::NotFound { .. }) => {
                    let e = self.classify(e, req.kind, req.seg);
                    self.fail_slots(guard, req, &e);
                    return;
                }
                Err(e) => {
                    // An inventory size below the object's makes the GET fail
                    // (the cap): ask once, then retry or fall back to ranges.
                    if !size_checked {
                        size_checked = true;
                        if let Ok(real) = remote.fetch.head(key).await {
                            if real != size {
                                self.correct_size(guard, id, real).await;
                                if real <= remote.fetch.range_max() {
                                    size = real;
                                    continue;
                                }
                                self.run_as_ranges(key, req, guard).await;
                                return;
                            }
                        }
                    }
                    self.fail_slots(guard, req, &e);
                    return;
                }
            };
            let opened = open_whole(&*self.meta, self.ovh, ck, id, &object);
            let (footer, region) = match opened {
                Ok(v) => v,
                Err(_) if !refetched => {
                    refetched = true;
                    bump(&self.counters.remote_verify_refetch);
                    continue;
                }
                Err(e) => {
                    bump(&self.counters.remote_verify_failures);
                    tracing::warn!(seg = req.seg, error = %e, "tier: a whole object failed its footer checks");
                    self.fail_slots(guard, req, &e.into());
                    return;
                }
            };
            let hash_ok = check_seg_hash(&footer, region).is_ok();
            if !hash_ok {
                // The wanted extents are still checked one by one below, and
                // nothing from this object is kept as a footer.
                bump(&self.counters.seg_hash_failures);
                tracing::warn!(
                    seg = req.seg,
                    "tier: a whole region does not match the footer hash; serving the extents that verify"
                );
            }
            let region_len = region.len();
            let actual = u64::try_from(object.len()).unwrap_or(u64::MAX);
            if actual != size {
                self.correct_size(guard, id, actual).await;
            }
            let region = object.slice(..region_len);
            let parts = req
                .placed
                .iter()
                .map(|p| Part {
                    slot: p.want,
                    at: p.at,
                    len: p.len,
                    bytes: slice(&region, p.at, p.len),
                })
                .collect();
            // The sidecar the footer of an authenticated whole object becomes
            // (review 31 S1): not when the region failed its hash (S13). It
            // is written after the waiters were answered and before the keys
            // are released, so `in_flight() == 0` covers it.
            let sidecar = guard.flight(0).filter(|_| hash_ok).map(|f| WholeFooter {
                token: Arc::clone(f.token()),
                reset_gen: f.reset_gen(),
                id,
                trailer: footer.trailer,
                object: object.clone(),
            });
            self.deliver_checked(key, req, guard, parts, sidecar).await;
            return;
        }
    }

    /// Writes the sidecar of the footer of an authenticated whole object.
    async fn persist_whole_footer(self: &Arc<Self>, w: WholeFooter) {
        let put = self
            .blocking(move |c| match split_container(&w.object) {
                Ok(parts) => {
                    c.persist_sidecar(&w.token, w.reset_gen, w.id, &w.trailer, parts.footer);
                }
                Err(e) => tracing::warn!(error = %e, "tier: a whole object does not split"),
            })
            .await;
        if let Err(e) = put {
            tracing::warn!(error = %e, "tier: the sidecar step failed");
        }
    }

    /// Runs the wants of a whole request as ranged requests (the object is
    /// larger than any single read).
    async fn run_as_ranges(
        self: &Arc<Self>,
        key: &ObjectKey,
        req: &Request,
        guard: &mut RequestGuard,
    ) {
        let Some(remote) = &self.remote else {
            return;
        };
        let wants: Vec<Want> = req
            .placed
            .iter()
            .filter_map(|p| guard.flight(p.want))
            .map(|f| Want {
                key: *f.key(),
                class: req.class,
            })
            .collect();
        let cfg = PlanConfig {
            ovh: self.ovh,
            range_max: remote.fetch.range_max(),
        };
        let subs = match plan(&cfg, &wants, &|_, _| None) {
            Ok(s) => s,
            Err(_) => {
                self.fail_slots(
                    guard,
                    req,
                    &Error::Corrupt {
                        what: "extent",
                        detail: "hint does not fit its container",
                    },
                );
                return;
            }
        };
        for sub in subs {
            if let Fetch::Range(r) = &sub.fetch {
                Box::pin(self.run_range(key, &sub, r.clone(), guard)).await;
            }
        }
    }

    /// Stores the size the bucket showed for `id` (see `store_size`).
    async fn correct_size(self: &Arc<Self>, guard: &RequestGuard, id: ObjId, size: u64) {
        if let Some(first) = guard.flight(0) {
            self.store_size(first.token(), first.reset_gen(), id, size)
                .await;
        }
    }

    /// Checks every part, fetches a failing one once more by itself (S12),
    /// wakes the waiters with the ones that pass, inserts them, and frees the
    /// keys.
    async fn deliver_checked(
        self: &Arc<Self>,
        key: &ObjectKey,
        req: &Request,
        guard: &mut RequestGuard,
        parts: Vec<Part>,
        sidecar: Option<WholeFooter>,
    ) {
        let Some(remote) = &self.remote else {
            return;
        };
        let work: Vec<(Part, Key)> = parts
            .into_iter()
            .filter_map(|p| guard.flight(p.slot).map(|f| (*f.key(), p)))
            .map(|(k, p)| (p, k))
            .collect();
        let checked = self
            .blocking(move |c| {
                work.into_iter()
                    .map(|(part, k)| {
                        let v = match &part.bytes {
                            Some(b) => c.verify(&k, b),
                            None => Err(VerifyError::Length),
                        };
                        (part, k, v)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        let Ok(checked) = checked else {
            self.fail_slots(guard, req, &super::fetch::remote_failed());
            return;
        };
        let mut good: Vec<(usize, Bytes)> = Vec::new();
        for (part, k, verdict) in checked {
            let Err(first) = verdict else {
                if let Some(b) = part.bytes {
                    good.push((part.slot, b));
                }
                continue;
            };
            bump(&self.counters.remote_verify_refetch);
            let again = match part.at.checked_add(part.len) {
                Some(end) => remote.fetch.range(key, part.at..end, req.class).await,
                None => Err(Error::Invalid {
                    why: "extent range overflows",
                }),
            };
            let verdict = match again {
                Ok(b) => {
                    let bk = b.clone();
                    let v = self.blocking(move |c| c.verify(&k, &bk)).await;
                    match v {
                        Ok(Ok(())) => {
                            good.push((part.slot, b));
                            continue;
                        }
                        Ok(Err(e)) => Error::from(e),
                        Err(e) => e,
                    }
                }
                Err(e) => self.classify(e, req.kind, req.seg),
            };
            bump(&self.counters.remote_verify_failures);
            tracing::warn!(
                seg = k.seg,
                off = k.off,
                first = %first,
                "tier: an extent from the bucket failed its checks twice"
            );
            guard.fail(part.slot, FlightError::from(&verdict));
        }
        let mut to_insert: Vec<(Arc<Flight>, Bytes)> = Vec::new();
        for (slot, bytes) in &good {
            let flight = guard.flight(*slot).map(Arc::clone);
            let won = guard.deliver(*slot, bytes.clone());
            match flight {
                Some(f) if won => to_insert.push((f, bytes.clone())),
                // The racing twin of S2 lost: the waiters have the other
                // request's bytes, which may be refused any moment. The key
                // stays for the winner (R1).
                Some(_) => bump(&self.counters.inserts_skipped_twin),
                None => {}
            }
        }
        if !to_insert.is_empty() {
            let inserted = self
                .blocking(move |c| {
                    for (f, b) in &to_insert {
                        c.persist_extent(f, b);
                    }
                })
                .await;
            if let Err(e) = inserted {
                // The keys are freed below either way.
                tracing::warn!(error = %e, "tier: the slab insert step failed");
            }
        }
        if let Some(w) = sidecar {
            self.persist_whole_footer(w).await;
        }
        for (slot, _) in good {
            guard.release(slot);
        }
    }
}
