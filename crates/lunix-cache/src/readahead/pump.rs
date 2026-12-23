//! The issuer task: takes observations, runs the detector, and keeps the
//! prefetch requests within their bounds.
//!
//! One task owns the detector and the bounds, so nothing here is shared with
//! the threads that call [`Readahead::observe`](super::Readahead::observe)
//! except the queue they send into.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use lunix_format::Hint;
use lunix_iface::store::SegmentStore;
use tokio::sync::mpsc;
use tokio::task::{Id, JoinError, JoinSet};

use super::detect::{Delta, Detector, Issue, WINDOW_MAX};
use super::{Event, ReadaheadConfig, ReadaheadStatus, Resolver, Shared};
use crate::slab::entry::Key;
use crate::tier::stats::add;
use crate::tier::TieredSegments;

/// What one request found out.
struct Fetched {
    /// The chunks that came from the bucket, ascending.
    chunks: Vec<u64>,
    present: u64,
    failed: u64,
}

/// The tier and the resolver as one task holds them, counted in
/// [`Shared::holders`] until they are let go of. Fields drop in order, so the
/// count falls only after both are gone; move it as a whole.
pub(super) struct Held {
    tier: TieredSegments,
    resolver: Arc<dyn Resolver>,
    count: HolderCount,
}

impl Held {
    pub(super) fn new(
        tier: TieredSegments,
        resolver: Arc<dyn Resolver>,
        shared: &Arc<Shared>,
    ) -> Self {
        Self {
            tier,
            resolver,
            count: HolderCount::enter(shared),
        }
    }

    /// A second holder, counted on its own.
    fn share(&self) -> Self {
        Self::new(self.tier.clone(), Arc::clone(&self.resolver), &self.count.0)
    }
}

struct HolderCount(Arc<Shared>);

impl HolderCount {
    fn enter(shared: &Arc<Shared>) -> Self {
        shared.holders.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(shared))
    }
}

impl Drop for HolderCount {
    fn drop(&mut self) {
        self.0.holders.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct Pump {
    det: Detector,
    held: Held,
    cfg: ReadaheadConfig,
    shared: Arc<Shared>,
    set: JoinSet<Fetched>,
    /// The issue and the bytes counted for each running request.
    jobs: HashMap<Id, (Issue, u64)>,
    inflight_bytes: u64,
    status: ReadaheadStatus,
}

impl Pump {
    pub(super) fn new(held: Held, cfg: ReadaheadConfig, shared: Arc<Shared>) -> Self {
        Self {
            det: Detector::new(),
            held,
            cfg,
            shared,
            set: JoinSet::new(),
            jobs: HashMap::new(),
            inflight_bytes: 0,
            status: ReadaheadStatus::default(),
        }
    }

    pub(super) async fn run(mut self, mut rx: mpsc::Receiver<Event>) {
        loop {
            self.dispatch();
            self.publish();
            tokio::select! {
                biased;
                Some(r) = self.set.join_next_with_id(), if !self.set.is_empty() => self.joined(r),
                ev = rx.recv() => match ev {
                    None => break,
                    Some(Event::Observe { first, count }) => self.observe(first, count),
                    Some(Event::Flush(ack)) => {
                        self.dispatch();
                        self.publish();
                        let _gone = ack.send(());
                    }
                    Some(Event::Drain(ack)) => {
                        let d = self.det.end_all();
                        self.count(d);
                        while let Some(r) = self.set.join_next_with_id().await {
                            self.joined(r);
                        }
                        self.publish();
                        let _gone = ack.send(());
                    }
                    Some(Event::Finish(ack)) => {
                        let d = self.det.end_all();
                        self.count(d);
                        // Prefetch is only speed: nothing waits for it. The
                        // requests are dropped; their flights go on in the
                        // tier and fill the slab.
                        self.set.abort_all();
                        while let Some(r) = self.set.join_next_with_id().await {
                            self.joined(r);
                        }
                        self.det.forget_unsettled();
                        self.publish();
                        let _gone = ack.send(());
                    }
                },
            }
        }
        self.set.abort_all();
    }

    fn observe(&mut self, first: u64, count: u32) {
        let seen = self.det.observe_range(first, count);
        self.count(seen.delta);
    }

    /// Adds a delta to the tier's counters (and the cancelled chunks to ours).
    fn count(&mut self, d: Delta) {
        let c = self.held.tier.counters();
        let bytes = |n: u64| n.saturating_mul(u64::from(self.cfg.chunk_size));
        add(&c.prefetch_issued, d.issued);
        add(&c.prefetch_used, d.used);
        add(&c.prefetch_wasted, d.wasted);
        add(&c.prefetch_issued_bytes, bytes(d.issued));
        add(&c.prefetch_used_bytes, bytes(d.used));
        add(&c.prefetch_wasted_bytes, bytes(d.wasted));
        self.status.cancelled_chunks = self.status.cancelled_chunks.saturating_add(d.cancelled);
    }

    /// Starts requests while the bounds allow.
    fn dispatch(&mut self) {
        let chunk = u64::from(self.cfg.chunk_size);
        while self.set.len() < self.cfg.inflight_max_requests {
            let room = self
                .cfg
                .inflight_max_bytes
                .saturating_sub(self.inflight_bytes)
                / chunk;
            let fit = u32::try_from(room.min(u64::from(WINDOW_MAX))).unwrap_or(WINDOW_MAX);
            let Some(issue) = self.det.next_issue(fit) else {
                break;
            };
            let n = issue.chunks.end.saturating_sub(issue.chunks.start);
            let bytes = n.saturating_mul(chunk);
            self.inflight_bytes = self.inflight_bytes.saturating_add(bytes);
            self.status.requests = self.status.requests.saturating_add(1);
            self.status.peak_requests = self.status.peak_requests.max(self.set.len() + 1);
            self.status.peak_bytes = self.status.peak_bytes.max(self.inflight_bytes);
            let h = self
                .set
                .spawn(fetch(self.held.share(), issue.chunks.clone()));
            self.jobs.insert(h.id(), (issue, bytes));
        }
    }

    fn joined(&mut self, r: std::result::Result<(Id, Fetched), JoinError>) {
        let (id, got) = match r {
            Ok((id, got)) => (id, Some(got)),
            Err(e) if e.is_cancelled() => {
                // Aborted at `finish`: nothing was fetched that counts.
                if let Some((_, bytes)) = self.jobs.remove(&e.id()) {
                    self.inflight_bytes = self.inflight_bytes.saturating_sub(bytes);
                }
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "readahead: a prefetch task did not finish");
                if e.is_panic() {
                    self.status.tasks_panicked = self.status.tasks_panicked.saturating_add(1);
                }
                (e.id(), None)
            }
        };
        let Some((issue, bytes)) = self.jobs.remove(&id) else {
            return;
        };
        self.inflight_bytes = self.inflight_bytes.saturating_sub(bytes);
        let got = got.unwrap_or(Fetched {
            chunks: Vec::new(),
            present: 0,
            failed: issue.chunks.end.saturating_sub(issue.chunks.start),
        });
        self.status.present_chunks = self.status.present_chunks.saturating_add(got.present);
        self.status.failed_chunks = self.status.failed_chunks.saturating_add(got.failed);
        let d = self.det.settled(&issue, &got.chunks);
        self.count(d);
    }

    fn publish(&mut self) {
        self.status.streams = self.det.views();
        self.status.inflight_requests = self.set.len();
        self.status.inflight_bytes = self.inflight_bytes;
        self.status.queued_chunks = self.det.queued_chunks();
        let mut s = self
            .shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *s = self.status.clone();
        s.events_dropped = self.shared.events_dropped.load(Ordering::Relaxed);
    }
}

/// One request: resolves the chunks, leaves out what is here already, and
/// reads the rest as one batch of the prefetch view (the planner merges the
/// neighbours into ranged GETs).
async fn fetch(held: Held, chunks: Range<u64>) -> Fetched {
    let span = chunks.end.saturating_sub(chunks.start);
    // A cancelled request cannot stop the lookup, so it holds its own share:
    // `shutdown_join` waits for it.
    let lookup = held.share();
    let resolved = tokio::task::spawn_blocking(move || resolve(&lookup, chunks)).await;
    let Ok(resolved) = resolved else {
        tracing::warn!("readahead: the lookup of a request panicked");
        return Fetched {
            chunks: Vec::new(),
            present: 0,
            failed: span,
        };
    };
    let hints: Vec<Hint> = resolved.wanted.iter().map(|(_, h)| *h).collect();
    let mut out = Fetched {
        chunks: Vec::with_capacity(hints.len()),
        present: resolved.present,
        failed: resolved.failed,
    };
    if hints.is_empty() {
        return out;
    }
    let results = held.tier.read_batch_flags_async(&hints).await;
    for ((chunk, _), (r, started)) in resolved.wanted.iter().zip(results) {
        match r {
            // Only a chunk this request fetched is prefetch; one that was in
            // the slab by now, or already on its way for another read, is not.
            Ok(_) => {
                if started {
                    out.chunks.push(*chunk);
                } else {
                    out.present = out.present.saturating_add(1);
                }
            }
            Err(e) => {
                tracing::debug!(chunk, error = %e, "readahead: a prefetched chunk failed");
                out.failed = out.failed.saturating_add(1);
            }
        }
    }
    out
}

struct Resolved {
    wanted: Vec<(u64, Hint)>,
    present: u64,
    failed: u64,
}

/// Blocking: map lookups and the local store's `locate`.
fn resolve(held: &Held, chunks: Range<u64>) -> Resolved {
    let tier = &held.tier;
    let mut r = Resolved {
        wanted: Vec::new(),
        present: 0,
        failed: 0,
    };
    for chunk in chunks {
        match held.resolver.resolve(chunk) {
            Ok(Some(hint)) => {
                let here = tier.locate(&hint).is_ok()
                    || tier.slab().is_some_and(|s| s.contains(&Key::data(&hint)));
                if here {
                    r.present = r.present.saturating_add(1);
                } else {
                    r.wanted.push((chunk, hint));
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(chunk, error = %e, "readahead: a chunk could not be resolved");
                r.failed = r.failed.saturating_add(1);
            }
        }
    }
    r
}
