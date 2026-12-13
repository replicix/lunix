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

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use lunix_gc::remote::ports::RemoteStats;
use lunix_iface::ctl::{
    BackendStatus, EvictionStatus, LeaseStatus, PublishStatus as PublishWire, RemoteGcStatus,
    ScanSummary,
};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_sync::publish::{PublishState, PublishStatus};
use lunix_sync::reap::scan::ScanView;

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

#[derive(Clone, Debug, Default)]
struct Figures {
    closed: bool,
    compaction_off: bool,
    kinds_closed: bool,
    heads_closed: bool,
    commit_reads_closed: bool,
    runs_without_local_file: u64,
    scan_age_ms: Option<u64>,
    stats: RemoteStats,
    publish: PublishFigures,
    eviction: EvictionStatus,
}

/// The cell `status` reads. One leaf lock, held for a copy only.
#[derive(Debug, Default)]
pub struct StatusCell {
    figures: Mutex<Figures>,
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

    /// Listed index runs with no local file, as of the last scan.
    pub(super) fn set_runs_without_local_file(&self, n: u64) {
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

/// The word of a fence state.
fn fence_word(f: FenceState) -> &'static str {
    match f {
        FenceState::Claiming => "claiming",
        FenceState::Live => "live",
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
pub(crate) fn backend_status(stack: &VolumeStack) -> Option<BackendStatus> {
    if let Some(remote) = stack.remote.as_ref() {
        let shared = remote.shared();
        let auth = shared.authority();
        let fig = shared.status().snapshot();
        let fence = AuthorityState::fence(auth);
        let now = stack.clock.monotonic();
        let valid_for = AuthorityState::valid_until(auth)
            .map(|until| until.saturating_sub(now))
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        return Some(BackendStatus {
            authority_epoch: AuthorityState::epoch(auth).0,
            lease: LeaseStatus {
                state: if fence.is_fenced() { "fenced" } else { "held" }.to_owned(),
                valid_for_ms: valid_for,
                holder: None,
            },
            fence: fence_word(fence).to_owned(),
            unsynced_bytes: fig.publish.unsynced,
            unsynced_max: fig.publish.unsynced_max,
            authority_tip: AuthorityState::authority_tip(auth).map_or(0, |s| s.0),
            published_cut_seq: AuthorityState::published_cut_seq(auth).map_or(0, |w| w.0),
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
                state: if fence.is_fenced() { "fenced" } else { "held" }.to_owned(),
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
        cell.set_runs_without_local_file(23);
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
        assert_eq!(g.runs_without_local_file, 23);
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
