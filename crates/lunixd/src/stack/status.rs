//! What `status` says of a volume with a bucket, and the two small meeting
//! points between a control call and the remote driver (M16 run I, design 2.1,
//! 3.5 "Locks", 4.5 and 4.6).
//!
//! * [`StatusCell`]: the figures only the driver (or the evictor start) knows,
//!   published under one leaf lock that is never held across a call. `status`
//!   reads the cell and the lease's atomics; it never takes the slot mutex
//!   for them, never reads the tier or the publisher and never waits for the
//!   bucket (an inventory rebuild holds the tier's lock for a whole LIST).
//! * [`ScanDesk`]: where `gc --remote-scan` leaves its request for the
//!   driver, the only thread that scans (O8), and waits for the answer.
//! * [`EventSink`]: where the driver writes the audit event lines.

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use lunix_cache::tier::MissStatus;
use lunix_gc::remote::ports::RemoteStats;
use lunix_iface::block::BlockEngine;
use lunix_iface::ctl::{
    BackendStatus, EvictionStatus, IndexState, LeaseStatus, PublishStatus as PublishWire,
    RemoteGcStatus, RequestCounts, ScanSummary, WarmStatus as WarmWire,
};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::{BackendStats, ReqKind};
use lunix_sync::import::{WarmPhase, WarmStatus};
use lunix_sync::publish::{PublishState, PublishStatus};
use lunix_sync::reap::scan::ScanView;

use super::rpo::RpoTrack;
use super::VolumeStack;
use crate::lock;

// ------------------------------------------------------------------ events

/// Where the remote driver and the attach write audit event lines
/// (`kind: "event"`). A sink never fails the caller: a line that cannot be
/// written is logged by the sink.
pub trait EventSink: Send + Sync {
    /// One event line.
    fn event(&self, name: &str, fields: serde_json::Value);
}

/// No sink (a test of the library, a stack with no daemon).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoEvents;

impl EventSink for NoEvents {
    fn event(&self, _name: &str, _fields: serde_json::Value) {}
}

// -------------------------------------------------------------------- cell

/// What the driver publishes of the publisher.
#[derive(Clone, Debug, Default)]
struct PublishFigures {
    state: String,
    fatal: Option<String>,
    unsynced: u64,
    unsynced_max: u64,
}

/// What the driver reads of the tier (never the status call: a tier call may
/// wait for a lock).
#[derive(Clone, Copy, Debug, PartialEq)]
struct TierFigures {
    cache_hit_ratio: Option<f64>,
    slab_bytes: u64,
    evicted_segments: u64,
    remote_read_timeouts: u64,
    remote_trusted: bool,
}

/// What the driver reads of the index warm-up.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WarmFigures {
    index: IndexState,
    phase: String,
    left: u64,
}

#[derive(Clone, Debug, Default)]
struct Figures {
    tier: Option<TierFigures>,
    warm: Option<WarmFigures>,
    set_aside_bytes: u64,
    closed: bool,
    compaction_off: bool,
    kinds_closed: bool,
    heads_closed: bool,
    commit_reads_closed: bool,
    /// `None` until a scan of a whole index counted them.
    runs_without_local_file: Option<u64>,
    scan_age_ms: Option<u64>,
    stats: RemoteStats,
    publish: PublishFigures,
    eviction: EvictionStatus,
}

/// The cell `status` reads. One leaf lock, held for a copy only.
#[derive(Debug, Default)]
pub struct StatusCell {
    figures: Mutex<Figures>,
    /// The commits the observer told, for `rpo_age_ms`; set once at the attach.
    rpo: OnceLock<Arc<RpoTrack>>,
}

/// The driver's own view of its workers, one poll.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Workers {
    pub(super) kinds: bool,
    pub(super) heads: bool,
    pub(super) commit_reads: bool,
}

impl StatusCell {
    /// An empty cell: nothing armed, no evictor, no figures.
    pub fn new() -> Self {
        Self::default()
    }

    /// The commit track `rpo_age_ms` reads, once set.
    pub(super) fn rpo(&self) -> Option<&Arc<RpoTrack>> {
        self.rpo.get()
    }

    /// The commit track `rpo_age_ms` reads (once; a second one is ignored).
    pub(super) fn set_rpo(&self, track: Arc<RpoTrack>) {
        // A cell is built for one attach and given one track.
        let _ = self.rpo.set(track);
    }

    /// Bytes the reconcile of the attach set aside (until the operator deletes
    /// the aside).
    pub(super) fn set_set_aside(&self, bytes: u64) {
        lock(&self.figures).set_aside_bytes = bytes;
    }

    /// The tier's figures, as the driver read them.
    pub(super) fn set_tier(&self, m: &MissStatus) {
        let served = m.miss.local_hits.saturating_add(m.miss.slab_hits);
        let total = served.saturating_add(m.miss.remote_reads);
        // A ratio of two counters: the cast cannot matter at this precision.
        #[allow(clippy::cast_precision_loss, reason = "a ratio shown to a person")]
        let ratio = (total > 0).then(|| served as f64 / total as f64);
        lock(&self.figures).tier = Some(TierFigures {
            cache_hit_ratio: ratio,
            slab_bytes: m.slab.map_or(0, |s| s.file_bytes),
            evicted_segments: m.miss.evicted_segments,
            remote_read_timeouts: m.miss.remote_read_timeouts,
            remote_trusted: m.remote_trusted,
        });
    }

    /// The index's state and the warm-up's, as the driver read them: `warm`
    /// is `None` when no warmer exists (the index was whole at the start, or
    /// the warmer has not started yet). Published at the attach and at every
    /// tick, so a volume that never arms still says what its index is.
    pub(super) fn set_warm(&self, lazy: bool, warm: Option<&WarmStatus>) {
        let (left, phase) = match warm {
            Some(w) => (
                u64::try_from(
                    w.runs_total
                        .saturating_sub(w.runs_done)
                        .saturating_add(w.segs_total.saturating_sub(w.segs_done)),
                )
                .unwrap_or(u64::MAX),
                warm_word(&w.phase),
            ),
            // A lazy index with no warmer is not complete: its warm-up has not
            // started (and nothing says how much is left).
            None if lazy => (0, "not started"),
            None => (0, "complete"),
        };
        let runs_left = warm
            .map(|w| u64::try_from(w.runs_total.saturating_sub(w.runs_done)).unwrap_or(u64::MAX));
        lock(&self.figures).warm = Some(WarmFigures {
            index: if lazy {
                IndexState::Lazy { runs_left }
            } else {
                IndexState::Complete
            },
            phase: phase.to_owned(),
            left,
        });
    }

    /// The evictor's state (set where the evictor starts, or does not).
    pub(super) fn set_eviction(&self, e: EvictionStatus) {
        lock(&self.figures).eviction = e;
    }

    /// The half is closed (a worker of it is gone); `compaction_off` once the
    /// rebuild failed twice and the half stays closed until the next attach.
    pub(super) fn set_closed(&self, closed: bool, compaction_off: bool) {
        let mut f = lock(&self.figures);
        f.closed = closed;
        f.compaction_off = compaction_off;
    }

    /// The workers' closed flags of the half standing now.
    pub(super) fn set_workers(&self, w: Workers) {
        let mut f = lock(&self.figures);
        f.kinds_closed = w.kinds;
        f.heads_closed = w.heads;
        f.commit_reads_closed = w.commit_reads;
    }

    /// Listed index runs with no local file, as of the last scan; `None`
    /// while the index is lazy (every run not yet fetched would count) or
    /// before a scan counted them.
    pub(super) fn set_runs_without_local_file(&self, n: Option<u64>) {
        lock(&self.figures).runs_without_local_file = n;
    }

    /// The counters of the half and the publisher, and the scan's age.
    pub(super) fn set_counters(
        &self,
        stats: RemoteStats,
        publish: Option<&PublishStatus>,
        scan_age_ms: Option<u64>,
    ) {
        let mut f = lock(&self.figures);
        f.stats = stats;
        f.scan_age_ms = scan_age_ms;
        if let Some(p) = publish {
            let (state, fatal) = publish_words(&p.state);
            f.publish = PublishFigures {
                state,
                fatal,
                unsynced: p.unsynced,
                unsynced_max: p.unsynced_max,
            };
        }
    }

    fn snapshot(&self) -> Figures {
        lock(&self.figures).clone()
    }
}

/// The state word of the publisher and, when it stopped for good, why.
fn publish_words(s: &PublishState) -> (String, Option<String>) {
    match s {
        PublishState::Idle => ("idle".to_owned(), None),
        PublishState::Backlog => ("backlog".to_owned(), None),
        PublishState::Live => ("live".to_owned(), None),
        PublishState::Stopped(r) => ("stopped".to_owned(), r.is_fatal().then(|| r.to_string())),
        PublishState::Fenced => ("fenced".to_owned(), None),
        PublishState::Dead => ("dead".to_owned(), None),
    }
}

// ------------------------------------------------------------------ status

/// The word of a warm-up phase.
fn warm_word(p: &WarmPhase) -> &'static str {
    match p {
        WarmPhase::Runs => "runs",
        WarmPhase::Segments => "segments",
        WarmPhase::Finishing => "finishing",
        WarmPhase::Done => "done",
        WarmPhase::Paused => "paused",
        WarmPhase::Stopped(_) => "stopped",
    }
}

/// The bucket calls the data backend sent since the attach.
fn request_counts(s: &BackendStats) -> RequestCounts {
    RequestCounts {
        get: s
            .requests_of(ReqKind::Get)
            .saturating_add(s.requests_of(ReqKind::GetRange)),
        put: s.requests_of(ReqKind::Put),
        list: s.requests_of(ReqKind::List),
        head: s.requests_of(ReqKind::Head),
        delete: s.requests_of(ReqKind::Delete),
        // The client counts no failed call as such: no source, so no figure
        // (a zero would read as "no errors", review m16i M2).
        errors: None,
    }
}

/// The word of a fence state.
fn fence_word(f: FenceState) -> &'static str {
    match f {
        FenceState::Claiming => "claiming",
        FenceState::Live => "live",
        FenceState::Fencing { .. } => "fencing",
        FenceState::Fenced => "fenced",
    }
}

/// The lease's own word: `held` only while the lease is `Live` with time left
/// (review m16i NIT: "held" was also said while fencing and at zero time).
fn lease_word(f: FenceState, valid_for_ms: Option<u64>) -> &'static str {
    match f {
        FenceState::Claiming => "claiming",
        FenceState::Live if valid_for_ms == Some(0) => "expired",
        FenceState::Live => "held",
        FenceState::Fencing { .. } => "fencing",
        FenceState::Fenced => "fenced",
    }
}

/// The remote half's part of the answer. `armed` is whether the collector
/// adopted the half ([`SwitchHalf::is_adopted`]), not whether one is stored:
/// until the collector steps, no admit can reach it.
fn remote_gc(f: &Figures, adopted: bool) -> RemoteGcStatus {
    let s = &f.stats;
    RemoteGcStatus {
        armed: adopted,
        closed: f.closed,
        compaction_off_until_reattach: f.compaction_off,
        kinds_closed: f.kinds_closed,
        heads_closed: f.heads_closed,
        commit_reads_closed: f.commit_reads_closed,
        scan_age_ms: f.scan_age_ms,
        ambiguous: s.ambiguous,
        // A DELETE was sent when its outcome is known or unknown.
        sent: s.deleted.saturating_add(s.ambiguous),
        uncondemned_after_send: s.uncondemn_after_send,
        uncondemned_marked: s.uncondemned_marked,
        runs_without_local_file: f.runs_without_local_file,
        starts_at_next_attach: false,
        kind_read_backoffs: s.kind_read_backoffs,
    }
}

/// `status.backend` of an attached volume: `None` for a volume with no
/// backend. Reads atomics and the cell only; never the slot mutex (the caller
/// holds it by `try_lock`), the tier, the publisher or the bucket.
pub fn backend_status(stack: &VolumeStack) -> Option<BackendStatus> {
    if let Some(remote) = stack.remote.as_ref() {
        let shared = remote.shared();
        let auth = shared.authority();
        let fig = shared.status().snapshot();
        let fence = AuthorityState::fence(auth);
        let now = stack.clock.monotonic();
        let valid_for = AuthorityState::valid_until(auth)
            .map(|until| until.saturating_sub(now))
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let (tier, warm) = (fig.tier, fig.warm.clone());
        let fenced = fence.is_fenced();
        let lease_state = lease_word(fence, valid_for);
        return Some(BackendStatus {
            authority_epoch: AuthorityState::epoch(auth).0,
            lease: LeaseStatus {
                state: lease_state.to_owned(),
                valid_for_ms: valid_for,
                holder: Some(auth.owner().host.clone()),
            },
            fence: fence_word(fence).to_owned(),
            unsynced_bytes: fig.publish.unsynced,
            unsynced_max: fig.publish.unsynced_max,
            authority_tip: AuthorityState::authority_tip(auth).map_or(0, |s| s.0),
            published_cut_seq: AuthorityState::published_cut_seq(auth).map_or(0, |w| w.0),
            // From the oldest unpublished commit; absent when the track cannot
            // tell. `outage_exposure` has no source: absent, never a zero that
            // reads healthy.
            rpo_age_ms: shared.status().rpo().and_then(|t| {
                t.age_ms(
                    stack.engine.tip().0,
                    AuthorityState::authority_tip(auth),
                    stack.clock.now(),
                )
            }),
            outage_exposure: None,
            // Published at the attach and at every tick; until then the index
            // is not known to be whole.
            index_state: warm
                .as_ref()
                .map_or(IndexState::Lazy { runs_left: None }, |w| w.index),
            requests: request_counts(&remote.data().stats()),
            hedges: remote.data().stats().hedges_fired(),
            cache_hit_ratio: tier.and_then(|t| t.cache_hit_ratio),
            slab_bytes: tier.map_or(0, |t| t.slab_bytes),
            evicted_segments: tier.map_or(0, |t| t.evicted_segments),
            remote_read_timeouts: tier.map_or(0, |t| t.remote_read_timeouts),
            // Until the driver has read the tier, a fenced lease is the only
            // reason to distrust it.
            remote_trusted: tier.map_or(!fenced, |t| t.remote_trusted),
            set_aside_bytes: fig.set_aside_bytes,
            // The engine's own counter; its stats are atomics.
            cold_rmw: stack.engine.stats().cold_rmw,
            warm: warm.map_or_else(WarmWire::default, |w| WarmWire {
                phase: w.phase,
                left: w.left,
            }),
            publish: PublishWire {
                state: fig.publish.state.clone(),
                fatal: fig.publish.fatal.clone(),
            },
            remote_gc: remote_gc(&fig, shared.half().is_adopted()),
            eviction: fig.eviction,
            ..BackendStatus::default()
        });
    }
    // A volume that gained its backend by a live add keeps a collector with no
    // half and no evictor until its next attach (Q5, F).
    stack.add.with_finished(|f| {
        let auth = &f.authority;
        let fence = AuthorityState::fence(auth);
        BackendStatus {
            authority_epoch: AuthorityState::epoch(auth).0,
            lease: LeaseStatus {
                state: lease_word(fence, None).to_owned(),
                ..LeaseStatus::default()
            },
            fence: fence_word(fence).to_owned(),
            remote_gc: RemoteGcStatus {
                starts_at_next_attach: true,
                ..RemoteGcStatus::default()
            },
            eviction: EvictionStatus::StartsAtNextAttach,
            ..BackendStatus::default()
        }
    })
}

// -------------------------------------------------------------- scan desk

/// What `gc --remote-scan` waits for.
#[derive(Debug, PartialEq, Eq)]
enum Desk {
    Idle,
    Asked,
    Running,
    Done(Result<ScanSummary, String>),
    Closed,
}

/// Why a request for a scan was not answered with one.
#[derive(Debug, PartialEq, Eq)]
pub enum ScanAsk {
    /// A request is already waiting.
    Busy,
    /// The driver ended (a detach, a stop, a panic): no scan will run.
    Closed,
    /// The scan ran and failed.
    Failed(String),
}

/// A one-slot desk between the call thread and the driver.
#[derive(Debug)]
pub struct ScanDesk {
    state: Mutex<Desk>,
    cv: Condvar,
}

impl Default for ScanDesk {
    fn default() -> Self {
        Self {
            state: Mutex::new(Desk::Idle),
            cv: Condvar::new(),
        }
    }
}

impl ScanDesk {
    /// An open desk.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks the driver for a scan and waits for it. The wait ends when the
    /// driver answers or closes the desk: the scan itself is bounded by the
    /// bucket client's own timeouts, and a driver that ends answers (see
    /// [`DeskGuard`]).
    ///
    /// # Errors
    /// [`ScanAsk`].
    pub fn ask(&self) -> Result<ScanSummary, ScanAsk> {
        self.ask_until(&|| false)
    }

    /// As [`ask`](Self::ask), and the wait also ends, `Closed`, when `give_up`
    /// holds (looked at every 200 ms): a detach that is waiting for the call's
    /// borrow of the engine must not wait for a driver that is slow to end
    /// (review m16i S5). The request is withdrawn (or, when the driver took
    /// it, its answer is dropped), so the desk is free for the next call.
    ///
    /// # Errors
    /// [`ScanAsk`].
    pub fn ask_until(&self, give_up: &dyn Fn() -> bool) -> Result<ScanSummary, ScanAsk> {
        let mut st = lock(&self.state);
        match *st {
            Desk::Closed => return Err(ScanAsk::Closed),
            Desk::Idle => {}
            Desk::Asked | Desk::Running | Desk::Done(_) => return Err(ScanAsk::Busy),
        }
        *st = Desk::Asked;
        loop {
            match &*st {
                Desk::Done(_) => {
                    let Desk::Done(res) = std::mem::replace(&mut *st, Desk::Idle) else {
                        return Err(ScanAsk::Closed);
                    };
                    return res.map_err(ScanAsk::Failed);
                }
                Desk::Closed => return Err(ScanAsk::Closed),
                Desk::Idle | Desk::Asked | Desk::Running => {
                    // `give_up` is the caller's own flag: a leaf read, no lock
                    // of the desk is taken inside it.
                    if give_up() {
                        // Idle: the driver's `finish` of a request it took
                        // answers only a `Running` desk, so a late answer is
                        // dropped and cannot stick as `Done`.
                        *st = Desk::Idle;
                        return Err(ScanAsk::Closed);
                    }
                    st = self
                        .cv
                        .wait_timeout(st, Duration::from_millis(200))
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0;
                }
            }
        }
    }

    /// The driver: takes a waiting request, if any.
    pub(super) fn take(&self) -> bool {
        let mut st = lock(&self.state);
        if *st == Desk::Asked {
            *st = Desk::Running;
            true
        } else {
            false
        }
    }

    /// The driver: answers the request it took.
    pub(super) fn finish(&self, res: Result<ScanSummary, String>) {
        let mut st = lock(&self.state);
        if *st == Desk::Running {
            *st = Desk::Done(res);
            self.cv.notify_all();
        }
    }

    /// No scan will run again: waiting and later requests end.
    pub(super) fn close(&self) {
        *lock(&self.state) = Desk::Closed;
        self.cv.notify_all();
    }

    /// True once closed.
    pub fn is_closed(&self) -> bool {
        *lock(&self.state) == Desk::Closed
    }
}

/// Closes the desk when the driver's `run` ends, however it ends.
pub(super) struct DeskGuard(pub(super) Arc<ScanDesk>);

impl Drop for DeskGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// What a scan found, by kind.
pub(super) fn summarise(v: &ScanView) -> ScanSummary {
    let n = |len: usize| u64::try_from(len).unwrap_or(u64::MAX);
    ScanSummary {
        packs: n(v.packs.len()),
        runs: n(v.runs.len()),
        commits: v.commits.as_ref().map(|c| n(c.len())),
        evidence: n(v.evidence.len()),
        unknown: v.unknown,
        complete: v.complete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunix_sync::publish::StopReason;

    /// Every figure of the cell reaches its own field of the answer: no field
    /// is fixed, swapped with another or dropped (one distinct value each).
    #[test]
    fn remote_gc_fields_map_one_to_one() {
        let cell = StatusCell::new();
        cell.set_closed(true, true);
        cell.set_workers(Workers {
            kinds: true,
            heads: true,
            commit_reads: true,
        });
        cell.set_runs_without_local_file(Some(23));
        cell.set_counters(
            RemoteStats {
                ambiguous: 3,
                deleted: 5,
                uncondemn_after_send: 7,
                uncondemned_marked: 11,
                kind_read_backoffs: 13,
                ..RemoteStats::default()
            },
            None,
            Some(29),
        );
        let g = remote_gc(&cell.snapshot(), true);
        assert!(
            g.armed && g.closed && g.compaction_off_until_reattach,
            "{g:?}"
        );
        assert!(
            g.kinds_closed && g.heads_closed && g.commit_reads_closed,
            "{g:?}"
        );
        assert_eq!(g.ambiguous, 3);
        assert_eq!(g.sent, 8, "confirmed and unknown deletes were sent");
        assert_eq!(g.uncondemned_after_send, 7);
        assert_eq!(g.uncondemned_marked, 11);
        assert_eq!(g.kind_read_backoffs, 13);
        assert_eq!(g.runs_without_local_file, Some(23));
        assert_eq!(g.scan_age_ms, Some(29));
        assert!(!g.starts_at_next_attach);
        // And each flag alone reaches only its own field.
        for which in 0..3 {
            let c = StatusCell::new();
            c.set_workers(Workers {
                kinds: which == 0,
                heads: which == 1,
                commit_reads: which == 2,
            });
            let g = remote_gc(&c.snapshot(), false);
            assert_eq!(
                (g.kinds_closed, g.heads_closed, g.commit_reads_closed),
                (which == 0, which == 1, which == 2)
            );
            assert!(!g.armed && !g.closed && !g.compaction_off_until_reattach);
        }
        let c = StatusCell::new();
        c.set_closed(true, false);
        let g = remote_gc(&c.snapshot(), false);
        assert!(g.closed && !g.compaction_off_until_reattach, "{g:?}");
    }

    /// M16 Ib item 7: the warm-up's figures reach `index_state` and `warm`, and
    /// the set-aside bytes their own field.
    #[test]
    fn warm_and_set_aside_figures_map_one_to_one() {
        let c = StatusCell::new();
        assert!(
            c.snapshot().warm.is_none(),
            "state exists: nothing read yet"
        );
        c.set_set_aside(77);
        assert_eq!(c.snapshot().set_aside_bytes, 77);
        let w = WarmStatus {
            phase: WarmPhase::Runs,
            runs_done: 3,
            runs_total: 10,
            segs_done: 1,
            segs_total: 5,
            retrying: None,
        };
        c.set_warm(true, Some(&w));
        let f = c.snapshot().warm.expect("warm figures");
        assert_eq!(f.index, IndexState::Lazy { runs_left: Some(7) });
        assert_eq!(f.phase, "runs");
        assert_eq!(f.left, 7 + 4, "runs and segments left");
        for (phase, word) in [
            (WarmPhase::Segments, "segments"),
            (WarmPhase::Finishing, "finishing"),
            (WarmPhase::Done, "done"),
            (WarmPhase::Paused, "paused"),
        ] {
            assert_eq!(warm_word(&phase), word);
        }
        // No warmer yet over a lazy index: not complete, and the runs left are
        // not known (review m16i M2 and NIT).
        c.set_warm(true, None);
        let f = c.snapshot().warm.expect("warm figures");
        assert_eq!(
            (f.index, f.phase.as_str()),
            (IndexState::Lazy { runs_left: None }, "not started")
        );
        // No warmer, and a whole index: complete, nothing left.
        c.set_warm(false, None);
        let f = c.snapshot().warm.expect("warm figures");
        assert_eq!(
            (f.index, f.phase.as_str(), f.left),
            (IndexState::Complete, "complete", 0)
        );
    }

    /// The tier's counters become the hit ratio and the slab, eviction and
    /// timeout figures; a ratio exists only once something was read.
    #[test]
    fn tier_figures_map_one_to_one() {
        use lunix_cache::tier::MissStats;
        let c = StatusCell::new();
        let mut m = MissStatus {
            remote_trusted: true,
            ..MissStatus::default()
        };
        c.set_tier(&m);
        let t = c.snapshot().tier.expect("tier figures");
        assert_eq!(t.cache_hit_ratio, None, "nothing was read");
        assert!(t.remote_trusted);
        m.miss = MissStats {
            local_hits: 2,
            slab_hits: 1,
            remote_reads: 1,
            evicted_segments: 5,
            remote_read_timeouts: 6,
            ..MissStats::default()
        };
        m.remote_trusted = false;
        c.set_tier(&m);
        let t = c.snapshot().tier.expect("tier figures");
        assert_eq!(t.cache_hit_ratio, Some(0.75));
        assert_eq!((t.evicted_segments, t.remote_read_timeouts), (5, 6));
        assert!(!t.remote_trusted);
        assert_eq!(t.slab_bytes, 0, "no slab, no bytes");
    }

    #[test]
    fn publisher_words_name_the_state_and_only_a_fatal_reason() {
        assert_eq!(
            publish_words(&PublishState::Live),
            ("live".to_owned(), None)
        );
        assert_eq!(publish_words(&PublishState::Idle).0, "idle");
        assert_eq!(publish_words(&PublishState::Backlog).0, "backlog");
        assert_eq!(publish_words(&PublishState::Fenced).0, "fenced");
        assert_eq!(publish_words(&PublishState::Dead).0, "dead");
        let fatal = StopReason::LocalObjectMissing { key: "k".into() };
        assert!(fatal.is_fatal(), "state exists: this reason is fatal");
        let (state, why) = publish_words(&PublishState::Stopped(fatal));
        assert_eq!(state, "stopped");
        assert!(why.is_some_and(|w| w.contains('k')));
    }

    /// The lease says `held` only while it is `Live` with time left.
    #[test]
    fn the_lease_word_is_held_only_while_live_with_time_left() {
        let since = Duration::ZERO;
        assert_eq!(lease_word(FenceState::Live, Some(1)), "held");
        assert_eq!(lease_word(FenceState::Live, None), "held");
        assert_eq!(lease_word(FenceState::Live, Some(0)), "expired");
        assert_eq!(
            lease_word(FenceState::Fencing { since }, Some(9)),
            "fencing"
        );
        assert_eq!(lease_word(FenceState::Claiming, None), "claiming");
        assert_eq!(lease_word(FenceState::Fenced, Some(0)), "fenced");
    }

    #[test]
    fn fence_words_are_distinct() {
        let words = [
            fence_word(FenceState::Claiming),
            fence_word(FenceState::Live),
            fence_word(FenceState::Fencing {
                since: Duration::ZERO,
            }),
            fence_word(FenceState::Fenced),
        ];
        let set: std::collections::BTreeSet<_> = words.iter().collect();
        assert_eq!(set.len(), words.len(), "{words:?}");
    }

    /// The desk answers the request the driver took, one at a time, and a
    /// close ends a waiting call and every later one.
    #[test]
    fn the_scan_desk_hands_one_request_to_the_driver() {
        let desk = Arc::new(ScanDesk::new());
        assert!(!desk.take(), "state exists: nothing asked yet");
        let d = Arc::clone(&desk);
        let asker = std::thread::spawn(move || d.ask());
        let t0 = std::time::Instant::now();
        while !desk.take() {
            assert!(t0.elapsed() < Duration::from_secs(30), "never asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        // One request waits: a second asker is turned away.
        assert_eq!(desk.ask(), Err(ScanAsk::Busy));
        let found = ScanSummary {
            runs: 4,
            complete: true,
            ..ScanSummary::default()
        };
        desk.finish(Ok(found));
        assert_eq!(asker.join().expect("asker"), Ok(found));
        // A failed scan is the asker's error, and the desk is free again.
        let d = Arc::clone(&desk);
        let asker = std::thread::spawn(move || d.ask());
        let t0 = std::time::Instant::now();
        while !desk.take() {
            assert!(t0.elapsed() < Duration::from_secs(30), "never asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        desk.finish(Err("boom".into()));
        assert_eq!(
            asker.join().expect("asker"),
            Err(ScanAsk::Failed("boom".into()))
        );
        // A close ends a waiting call.
        let d = Arc::clone(&desk);
        let asker = std::thread::spawn(move || d.ask());
        let t0 = std::time::Instant::now();
        while !desk.take() {
            assert!(t0.elapsed() < Duration::from_secs(30), "never asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        {
            let _g = DeskGuard(Arc::clone(&desk));
        }
        assert_eq!(asker.join().expect("asker"), Err(ScanAsk::Closed));
        assert_eq!(desk.ask(), Err(ScanAsk::Closed));
        assert!(desk.is_closed());
    }

    /// Review m16i S5: an asker whose caller must let go (a detach waits for
    /// its borrow of the engine) ends `Closed` although the driver took the
    /// request and never answers; the desk is free again, and the late answer
    /// of the abandoned request does not stick as a result nobody takes.
    #[test]
    fn an_ask_gives_up_when_told_to_and_leaves_the_desk_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let desk = Arc::new(ScanDesk::new());
        let give_up = Arc::new(AtomicBool::new(false));
        let (d, g) = (Arc::clone(&desk), Arc::clone(&give_up));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(d.ask_until(&|| g.load(Ordering::SeqCst)));
        });
        let t0 = std::time::Instant::now();
        while !desk.take() {
            assert!(t0.elapsed() < Duration::from_secs(30), "never asked");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The driver took the request and is stuck in a bucket call.
        give_up.store(true, Ordering::SeqCst);
        let ended = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the ask ended although the driver never answered");
        assert_eq!(ended, Err(ScanAsk::Closed));
        // The driver's late answer finds no request to answer.
        desk.finish(Ok(ScanSummary::default()));
        // The desk takes the next request, which is answered normally.
        let d = Arc::clone(&desk);
        let asker = std::thread::spawn(move || d.ask());
        let t0 = std::time::Instant::now();
        while !desk.take() {
            assert!(t0.elapsed() < Duration::from_secs(30), "never asked again");
            std::thread::sleep(Duration::from_millis(5));
        }
        let found = ScanSummary {
            runs: 2,
            complete: true,
            ..ScanSummary::default()
        };
        desk.finish(Ok(found));
        assert_eq!(asker.join().expect("asker"), Ok(found));
    }

    #[test]
    fn a_scan_summary_counts_each_kind() {
        use lunix_format::ObjId;
        let id = |n| ObjId::new(1, n).expect("id");
        let mut v = ScanView::default();
        v.packs.insert(id(1), 10);
        v.runs.insert(id(2), 10);
        v.runs.insert(id(3), 10);
        v.evidence = vec![1, 2, 3];
        v.unknown = 9;
        v.complete = true;
        assert_eq!(
            summarise(&v),
            ScanSummary {
                packs: 1,
                runs: 2,
                commits: None,
                evidence: 3,
                unknown: 9,
                complete: true,
            }
        );
        v.commits = Some(std::collections::BTreeMap::new());
        assert_eq!(summarise(&v).commits, Some(0));
    }
}
