//! `SwitchHalf` (M16 design 3.3, M4): unarmed it never vouches, admits or
//! deletes; a mark spanning an arm or a swap reads `Before`; the collector's
//! `adopt_ports` call adopts a stored half and makes the swap, and never joins; the
//! admit gate and the stop's drop proof.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use lunix_format::{CommitSeq, Epoch, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::{AboveMark, HighWaterMark, OrphanRule};
use lunix_gc::remote::gate::{Authority, GraceState, Hints, Inputs, Listing, Recheck, Subject};
use lunix_gc::remote::ports::{
    Admit, Asked, CollectorCounts, Drained, Gen, Gone, KindAnswer, ObjHead, RemoteHalf,
    RemoteStats, RepairAnswer, Settle, SourceAnswer, SourceReads, WindowFacts,
};
use lunix_gc::remote::vouch::MarkStart;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::index::IndexMode;
use lunix_iface::store::PinSource;
use lunix_sync::reap::switch::{ArmError, GcPorts, MarkProbe, OfferError, RemoteSet, SwitchHalf};

fn seg(n: u64) -> SegId {
    SegId::from_raw(n).expect("a segment id")
}

fn inputs() -> Inputs {
    Inputs {
        authority: Authority::Confirmed,
        listing: Listing::Condemned,
        grace: GraceState::Done,
        recheck: Recheck::BeganAfterGraceEnd,
        index: IndexMode::Complete,
        subject: Subject::Segment {
            above: AboveMark::NotAbove,
            hints: Hints::Free,
        },
    }
}

/// A half that records what reaches it and answers the open form of each
/// kind (it vouches, admits, deletes), so a method the wrapper does not
/// forward is seen as a missing record.
struct Fake {
    calls: Arc<Mutex<Vec<String>>>,
    results: Mutex<Vec<Drained>>,
    admits: AtomicUsize,
    dropped_on: Arc<Mutex<Vec<ThreadId>>>,
    /// The next `admit` signals that it is inside the half and waits for the
    /// release.
    park: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    /// Run by the next `drain`, on the caller's thread.
    on_drain: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Fake {
    fn new(dropped_on: &Arc<Mutex<Vec<ThreadId>>>) -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            results: Mutex::new(Vec::new()),
            admits: AtomicUsize::new(0),
            dropped_on: Arc::clone(dropped_on),
            park: Mutex::new(None),
            on_drain: Mutex::new(None),
        })
    }

    fn note(&self, m: &str) {
        self.calls.lock().expect("calls").push(m.to_owned());
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.dropped_on
            .lock()
            .expect("dropped")
            .push(std::thread::current().id());
    }
}

struct OpenSource;

impl SourceReads for OpenSource {
    fn request(&self, _s: SegId, _g: Vec<Vec<lunix_format::Hint>>) -> Asked {
        Asked::Taken
    }
    fn take(&self, _s: SegId) -> Option<SourceAnswer> {
        None
    }
    fn forget(&self, _s: SegId) {}
    fn progress(&self) -> u64 {
        1
    }
    fn take_dropped(&self) -> u64 {
        0
    }
}

impl RemoteHalf for Fake {
    fn config(&self) -> RemoteConfig {
        self.note("config");
        RemoteConfig::default()
    }
    fn source_reads(&self) -> Arc<dyn SourceReads> {
        self.note("source_reads");
        Arc::new(OpenSource)
    }
    fn verify_source_ids(&self) -> bool {
        self.note("verify_source_ids");
        true
    }
    fn authority(&self) -> Authority {
        self.note("authority");
        Authority::Confirmed
    }
    fn orphan_rule(&self, mark: HighWaterMark) -> Option<OrphanRule> {
        self.note("orphan_rule");
        let floor =
            lunix_gc::remote::epoch::OpenFloor::new(lunix_format::ObjId::new(1, 1).expect("an id"));
        Some(OrphanRule::new(Epoch(1), floor, mark))
    }
    fn admit(&self, _obj: ObjectRef, _i: &Inputs) -> Admit {
        self.note("admit");
        self.admits.fetch_add(1, Ordering::SeqCst);
        let parked = self.park.lock().expect("park").take();
        if let Some((entered, release)) = parked {
            entered.send(()).expect("the test listens");
            release.recv().expect("the test releases");
        }
        Admit::Queued
    }
    fn token_epoch(&self) -> Epoch {
        self.note("token_epoch");
        Epoch(7)
    }
    fn mark_start(&self, _s: Duration) -> MarkStart {
        self.note("mark_start");
        MarkStart::AfterEpochConfirmed
    }
    fn window(&self) -> Option<WindowFacts> {
        self.note("window");
        Some(WindowFacts {
            authority_tip: CommitSeq(5),
            floor: CommitSeq(1),
        })
    }
    fn commits_listed(&self) -> bool {
        self.note("commits_listed");
        true
    }
    fn kinds_closed(&self) -> bool {
        self.note("kinds_closed");
        true
    }
    fn commit_kind(&self, _s: CommitSeq) -> KindAnswer {
        self.note("commit_kind");
        KindAnswer::Gone
    }
    fn forget_commit(&self, _s: CommitSeq) {
        self.note("forget_commit");
    }
    fn cancel(&self, _o: ObjectRef) {
        self.note("cancel");
    }
    fn settled_elsewhere(&self, _o: ObjectRef) {
        self.note("settled_elsewhere");
    }
    fn drain(&self) -> Vec<Drained> {
        self.note("drain");
        let hook = self.on_drain.lock().expect("hook").take();
        if let Some(h) = hook {
            h();
        }
        std::mem::take(&mut *self.results.lock().expect("results"))
    }
    fn finish_segment(&self, _s: SegId) -> lunix_iface::Result<u64> {
        self.note("finish_segment");
        Ok(9)
    }
    fn clear_mark(&self, _o: ObjectRef) -> bool {
        self.note("clear_mark");
        true
    }
    fn confirm_gone(&self, _s: SegId) -> Gone {
        self.note("confirm_gone");
        Gone::Absent
    }
    fn forget_scanned(&self, _o: ObjectRef) {
        self.note("forget_scanned");
    }
    fn repair(
        &self,
        _obj: lunix_gc::ObjectRef,
        _gen: lunix_gc::remote::ports::Gen,
        _not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        self.note("repair");
        lunix_gc::remote::ports::RepairAnswer::Pending
    }
    fn head_object(
        &self,
        _obj: lunix_gc::ObjectRef,
        _not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        self.note("head_object");
        lunix_gc::remote::ports::ObjHead::Pending
    }
    fn repair_floor(&self) -> std::time::Duration {
        self.note("repair_floor");
        std::time::Duration::ZERO
    }
    fn upload_floor(&self, bytes: u64) -> std::time::Duration {
        self.note("upload_floor");
        std::time::Duration::from_secs(bytes)
    }
    fn stats(&self) -> RemoteStats {
        self.note("stats");
        RemoteStats {
            deleted: 3,
            ..RemoteStats::default()
        }
    }
}

struct NoPins;
impl PinSource for NoPins {
    fn roots(&self) -> lunix_iface::Result<Vec<lunix_iface::store::PinRoot>> {
        Ok(Vec::new())
    }
}

fn ports() -> GcPorts {
    // The ports are only carried: nothing here reads a commit or a pack.
    let store = lunix_testkit::MemStore::new();
    GcPorts {
        pins: Arc::new(NoPins),
        commits: Arc::new(store.clone()),
        packs: Arc::new(store),
    }
}

fn set(half: &Arc<Fake>, not_before: Duration) -> RemoteSet {
    RemoteSet {
        half: half.clone(),
        ports: ports(),
        not_before,
        marks: Arc::new(lunix_sync::reap::switch::NoMarks),
    }
}

fn rig() -> (Arc<ManualClock>, Arc<SwitchHalf>, Arc<Mutex<Vec<ThreadId>>>) {
    let clock = Arc::new(ManualClock::new(lunix_format::TimeMs(0)));
    let sw = SwitchHalf::new(RemoteConfig::default(), clock.clone());
    (clock, sw, Arc::new(Mutex::new(Vec::new())))
}

/// Every `RemoteHalf` method, one row each. The unarmed answer is the closed
/// form of the method's kind (design 3.3 table).
#[test]
fn switch_half_unarmed_answers_every_method() {
    let (_c, sw, _d) = rig();
    let obj = ObjectRef::Segment(seg(1));
    assert_eq!(sw.config(), RemoteConfig::default());
    let src = sw.source_reads();
    assert_eq!(
        src.request(seg(1), Vec::new()),
        Asked::Closed,
        "refuses reads"
    );
    assert!(src.take(seg(1)).is_none());
    assert!(sw.verify_source_ids());
    assert_eq!(sw.authority(), Authority::NoToken);
    assert!(sw.orphan_rule(HighWaterMark::from(0)).is_none());
    assert_eq!(sw.admit(obj, &inputs()), Admit::Later);
    assert_eq!(sw.token_epoch(), Epoch(0));
    assert_eq!(sw.mark_start(Duration::from_secs(1_000)), MarkStart::Before);
    assert!(sw.window().is_none());
    assert!(!sw.commits_listed());
    assert!(!sw.kinds_closed());
    assert_eq!(sw.commit_kind(CommitSeq(1)), KindAnswer::Pending);
    sw.forget_commit(CommitSeq(1));
    sw.cancel(obj);
    sw.settled_elsewhere(obj);
    assert!(sw.drain().is_empty());
    assert!(sw.finish_segment(seg(1)).is_err());
    assert!(!sw.mark_stands(obj), "no tier, no mark");
    sw.collector_counts(CollectorCounts {
        kind_read_backoffs: 1,
        ..CollectorCounts::default()
    });
    assert_eq!(
        sw.stats().kind_read_backoffs,
        1,
        "kept by the switch itself"
    );
    assert!(!sw.clear_mark(obj));
    assert_eq!(sw.confirm_gone(seg(1)), Gone::Pending);
    sw.forget_scanned(obj);
    // Fail closed: nothing is repaired, no HEAD is made, nothing is ever due.
    assert_eq!(
        sw.repair(obj, Gen(1), Duration::ZERO),
        RepairAnswer::Pending,
        "an unarmed half repairs nothing"
    );
    assert_eq!(sw.head_object(obj, Duration::ZERO), ObjHead::Pending);
    assert_eq!(sw.repair_floor(), Duration::MAX);
    assert_eq!(sw.upload_floor(1), Duration::MAX);
    assert_eq!(
        sw.stats(),
        RemoteStats {
            kind_read_backoffs: 1,
            ..RemoteStats::default()
        }
    );
    assert!(sw.adopt_ports().is_none());
}

/// The rows above and the forwarding below are the trait's: read from the
/// trait's own source, so a method added there without a row fails here.
const ROWS: [&str; 27] = [
    "config",
    "source_reads",
    "verify_source_ids",
    "authority",
    "orphan_rule",
    "admit",
    "token_epoch",
    "mark_start",
    "window",
    "commits_listed",
    "kinds_closed",
    "commit_kind",
    "forget_commit",
    "cancel",
    "settled_elsewhere",
    "drain",
    "finish_segment",
    "mark_stands",
    "collector_counts",
    "clear_mark",
    "confirm_gone",
    "forget_scanned",
    "repair",
    "head_object",
    "repair_floor",
    "upload_floor",
    "stats",
];

#[test]
fn the_method_list_is_the_trait() {
    let src = include_str!("../../lunix-gc/src/remote/ports.rs");
    let start = src
        .find("pub trait RemoteHalf: Send + Sync {")
        .expect("the trait is in lunix-gc");
    let body = &src[start..];
    let end = body.find("\n}\n").expect("the trait ends");
    let mut found: Vec<&str> = body[..end]
        .lines()
        .filter_map(|l| l.strip_prefix("    fn "))
        .filter_map(|l| l.split(['(', '<']).next())
        .collect();
    found.sort_unstable();
    let mut want = ROWS.to_vec();
    want.sort_unstable();
    assert_eq!(found, want, "the trait and the SwitchHalf rows disagree");
}

/// Armed, every method reaches the half (a method the wrapper answers itself
/// would show as a missing record).
#[test]
fn an_armed_half_gets_every_call() {
    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some(), "the collector adopts the half");
    let obj = ObjectRef::Segment(seg(1));
    sw.config();
    sw.source_reads();
    sw.verify_source_ids();
    sw.authority();
    sw.orphan_rule(HighWaterMark::from(0));
    sw.admit(obj, &inputs());
    sw.token_epoch();
    sw.mark_start(Duration::from_secs(1_000));
    sw.window();
    sw.commits_listed();
    sw.kinds_closed();
    sw.commit_kind(CommitSeq(1));
    sw.forget_commit(CommitSeq(1));
    sw.cancel(obj);
    sw.settled_elsewhere(obj);
    sw.drain();
    sw.finish_segment(seg(1)).expect("finishes");
    assert!(sw.clear_mark(obj));
    sw.confirm_gone(seg(1));
    sw.forget_scanned(obj);
    sw.repair(obj, Gen(1), Duration::ZERO);
    sw.head_object(obj, Duration::ZERO);
    sw.repair_floor();
    assert_eq!(
        sw.upload_floor(9),
        Duration::from_secs(9),
        "the half's figure for the size asked"
    );
    sw.stats();
    let seen = f.calls.lock().expect("calls").clone();
    // The marks are the set's probe, and the backoff count is the switch's own.
    for m in ROWS
        .iter()
        .filter(|m| !["mark_stands", "collector_counts"].contains(m))
    {
        assert!(
            seen.iter().any(|s| s == m),
            "{m} never reached the half: {seen:?}"
        );
    }
    assert_eq!(sw.admit(obj, &inputs()), Admit::Queued);
    assert_eq!(sw.token_epoch(), Epoch(7));
    assert!(sw.adopt_ports().is_some());
}

/// The collector's own counters live in the switch, so they survive a swap of
/// the half and reach the stats the daemon reads (RC23, and the un-condemn
/// counters the status shows).
#[test]
fn the_collectors_counts_are_kept_by_the_switch_across_halves() {
    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    assert_eq!(sw.stats().kind_read_backoffs, 0);
    let counts = CollectorCounts {
        uncondemn_after_send: 3,
        uncondemned_marked: 5,
        kind_read_backoffs: 7,
        ..CollectorCounts::default()
    };
    sw.collector_counts(counts);
    let s = sw.stats();
    assert_eq!(
        (
            s.uncondemn_after_send,
            s.uncondemned_marked,
            s.kind_read_backoffs
        ),
        (3, 5, 7)
    );
    let g = Fake::new(&d);
    sw.offer(set(&g, Duration::ZERO)).expect("offers");
    assert!(sw.adopt_ports().is_some(), "the swap happens");
    assert_eq!(
        sw.stats().kind_read_backoffs,
        7,
        "the count is not the half's"
    );
    sw.collector_counts(CollectorCounts {
        kind_read_backoffs: 8,
        ..counts
    });
    assert_eq!(sw.stats().kind_read_backoffs, 8);
}

/// A probe that answers for one segment.
struct Stands(ObjectRef);

impl MarkProbe for Stands {
    fn stands(&self, obj: ObjectRef) -> bool {
        obj == self.0
    }
}

/// STOP (a): the set's probe answers `mark_stands`, once the collector adopted
/// the set (the half's own answers are not asked).
#[test]
fn mark_stands_reads_the_sets_probe() {
    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    let marked = ObjectRef::Segment(seg(1));
    let mut s = set(&f, Duration::ZERO);
    s.marks = Arc::new(Stands(marked));
    sw.arm(s).expect("arms");
    assert!(
        !sw.mark_stands(marked),
        "stored, not adopted: nothing stands"
    );
    assert!(sw.adopt_ports().is_some(), "the collector adopts it");
    assert!(sw.mark_stands(marked));
    assert!(!sw.mark_stands(ObjectRef::Segment(seg(2))));
    assert!(
        f.calls
            .lock()
            .expect("calls")
            .iter()
            .all(|c| c != "mark_stands"),
        "the half is not asked"
    );
}

/// A mark that began while the half was unarmed never vouches, although the
/// half itself would call it `AfterEpochConfirmed`; so does one that began
/// after `arm` stored the set but before the collector adopted it (M2).
#[test]
fn mark_spanning_arm_never_vouches_or_admits() {
    let (clock, sw, d) = rig();
    clock.advance(Duration::from_secs(10));
    let began = clock.monotonic();
    assert_eq!(sw.mark_start(began), MarkStart::Before, "unarmed");
    clock.advance(Duration::from_secs(50));
    let f = Fake::new(&d);
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    clock.advance(Duration::from_secs(1));
    let stored = clock.monotonic();
    assert_eq!(
        sw.mark_start(stored),
        MarkStart::Before,
        "stored, not adopted: the closed form"
    );
    assert_eq!(
        sw.admit(ObjectRef::Segment(seg(1)), &inputs()),
        Admit::Later
    );
    assert_eq!(f.admits.load(Ordering::SeqCst), 0);
    clock.advance(Duration::from_secs(1));
    assert!(sw.adopt_ports().is_some(), "the collector adopts it");
    let at = sw.confirmed_at().expect("adopted");
    assert!(
        at >= clock.monotonic(),
        "sampled at the adoption, not earlier"
    );
    assert_eq!(
        sw.mark_start(began),
        MarkStart::Before,
        "a mark that began before the arm"
    );
    assert_eq!(
        sw.mark_start(stored),
        MarkStart::Before,
        "a mark that began after the arm and before the adoption"
    );
    assert_eq!(sw.marks_after(), 0);
    clock.advance(Duration::from_secs(1));
    assert_eq!(
        sw.mark_start(clock.monotonic()),
        MarkStart::AfterEpochConfirmed,
        "a mark that began after"
    );
    assert_eq!(sw.marks_after(), 1);
    // The same mark asked again is one mark.
    assert_eq!(
        sw.mark_start(clock.monotonic()),
        MarkStart::AfterEpochConfirmed
    );
    assert_eq!(sw.marks_after(), 1, "one mark counts once");
}

/// The half's `confirmed_at` is never earlier than the real EPOCH confirm
/// (review m16g H2): a set whose confirm lies in the future holds the instant
/// there.
#[test]
fn the_confirm_instant_is_never_earlier_than_the_sets() {
    let (clock, sw, d) = rig();
    clock.advance(Duration::from_secs(10));
    let f = Fake::new(&d);
    let later = clock.monotonic() + Duration::from_secs(500);
    sw.arm(set(&f, later)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    assert_eq!(sw.confirmed_at(), Some(later));
    assert_eq!(sw.mark_start(clock.monotonic()), MarkStart::Before);
    clock.advance(Duration::from_secs(500));
    assert_eq!(
        sw.mark_start(clock.monotonic()),
        MarkStart::Before,
        "a mark that began at the confirm instant"
    );
    clock.advance(Duration::from_millis(1));
    assert_eq!(
        sw.mark_start(clock.monotonic()),
        MarkStart::AfterEpochConfirmed
    );
}

/// A mark that began exactly at the half's confirm instant is `Before` (lead
/// ruling: the safe side); one tick later it is after.
#[test]
fn a_mark_at_the_confirm_instant_is_before() {
    let (clock, sw, d) = rig();
    clock.advance(Duration::from_secs(10));
    let f = Fake::new(&d);
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some(), "the collector adopts it");
    let at = sw.confirmed_at().expect("adopted");
    assert_eq!(sw.mark_start(at), MarkStart::Before, "equal to the confirm");
    assert_eq!(
        f.calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|c| *c == "mark_start")
            .count(),
        0,
        "the half is not asked"
    );
    assert_eq!(
        sw.mark_start(at + Duration::from_nanos(1)),
        MarkStart::AfterEpochConfirmed,
        "one tick after the confirm"
    );
    assert_eq!(sw.marks_after(), 1);
}

#[test]
fn mark_spanning_swap_is_before() {
    let (clock, sw, d) = rig();
    let a = Fake::new(&d);
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    clock.advance(Duration::from_secs(5));
    let began = clock.monotonic();
    assert_eq!(sw.mark_start(began), MarkStart::AfterEpochConfirmed);
    clock.advance(Duration::from_secs(5));
    let b = Fake::new(&d);
    assert!(sw.offer(set(&b, Duration::ZERO)).expect("offers").is_none());
    // Nothing changes until the collector's next call, and a drain in
    // between does not swap (the view of the running call keeps its half).
    sw.drain();
    assert_eq!(sw.mark_start(began), MarkStart::AfterEpochConfirmed);
    assert!(sw.adopt_ports().is_some());
    assert_eq!(
        sw.mark_start(began),
        MarkStart::Before,
        "a mark that began before the swap"
    );
    clock.advance(Duration::from_secs(1));
    assert_eq!(
        sw.mark_start(clock.monotonic()),
        MarkStart::AfterEpochConfirmed
    );
}

#[test]
fn an_arm_twice_and_an_offer_unarmed_are_refused() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    assert_eq!(
        sw.offer(set(&a, Duration::ZERO)).err(),
        Some(OfferError::NotArmed)
    );
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    assert_eq!(
        sw.arm(set(&a, Duration::ZERO)).err(),
        Some(ArmError::AlreadyArmed)
    );
}

/// The swap takes the old half's last results first, and the old half is
/// retired for the driver to drop: the collector's thread never drops it
/// (a drop joins the half's workers, and `drain` runs under the coordinator's
/// mutex).
#[test]
fn swap_never_joins_under_the_coordinator_mutex() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    a.results.lock().expect("results").push(Drained {
        obj: ObjectRef::Segment(seg(4)),
        settle: Settle::Deleted,
        settled_at: Duration::ZERO,
    });
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    let b = Fake::new(&d);
    drop(a);
    // `a` lives on in the switch only.
    assert!(
        d.lock().expect("dropped").is_empty(),
        "state exists: a is held"
    );
    sw.offer(set(&b, Duration::ZERO)).expect("offers");
    let collector = std::thread::current().id();
    assert!(sw.adopt_ports().is_some(), "the collector's call swaps");
    let got = sw.drain();
    assert_eq!(
        got.len(),
        1,
        "the old half's last result reaches the collector"
    );
    assert!(
        d.lock().expect("dropped").is_empty(),
        "the old half was dropped by the swap itself"
    );
    let retired = sw.take_retired();
    assert_eq!(retired.len(), 1);
    // The driver's thread drops it, not the collector's.
    let driver = std::thread::spawn(move || {
        drop(retired);
        std::thread::current().id()
    })
    .join()
    .expect("the driver thread");
    let dropped = d.lock().expect("dropped").clone();
    assert_eq!(
        dropped,
        vec![driver],
        "dropped by the caller of take_retired"
    );
    assert_ne!(driver, collector);
    assert!(sw.take_retired().is_empty());
    assert_eq!(sw.token_epoch(), Epoch(7));
}

/// Closed admits: the half sees no admit, the answer is `Later`.
#[test]
fn closed_admits_queue_nothing() {
    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    let obj = ObjectRef::Segment(seg(1));
    assert_eq!(sw.admit(obj, &inputs()), Admit::Queued);
    sw.close_admits();
    assert_eq!(sw.admit(obj, &inputs()), Admit::Later);
    assert_eq!(
        f.admits.load(Ordering::SeqCst),
        1,
        "no admit after the close"
    );
    // The new half after a swap admits again.
    let b = Fake::new(&d);
    sw.offer(set(&b, Duration::ZERO)).expect("offers");
    assert!(sw.adopt_ports().is_some());
    assert_eq!(sw.admit(obj, &inputs()), Admit::Queued);
}

/// A stop takes the armed half for good: the switch answers the closed forms
/// again, refuses to arm, and the caller drops the half (off every mutex).
#[test]
fn shutdown_unarms_for_good() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    let obj = ObjectRef::Segment(seg(1));
    assert_eq!(
        sw.admit(obj, &inputs()),
        Admit::Queued,
        "state exists: armed"
    );
    drop(a);
    let gone = sw.shutdown();
    assert_eq!(gone.len(), 1);
    assert!(d.lock().expect("dropped").is_empty(), "the caller drops it");
    assert!(!sw.is_armed());
    assert_eq!(sw.admit(obj, &inputs()), Admit::Later);
    assert_eq!(sw.authority(), Authority::NoToken);
    assert!(sw.adopt_ports().is_none());
    let b = Fake::new(&d);
    assert_eq!(
        sw.arm(set(&b, Duration::ZERO)).err(),
        Some(ArmError::Closed)
    );
    assert_eq!(
        sw.offer(set(&b, Duration::ZERO)).err(),
        Some(OfferError::Closed)
    );
    drop(gone);
    assert_eq!(d.lock().expect("dropped").len(), 1);
}

/// M1: `close_admits` does not return while an admit is inside the half, and
/// no admit reaches the half after it returned.
#[test]
fn close_admits_waits_for_an_admit_inside_the_half() {
    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    *f.park.lock().expect("park") = Some((entered_tx, release_rx));
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    let obj = ObjectRef::Segment(seg(1));
    let admitter = {
        let sw = Arc::clone(&sw);
        std::thread::spawn(move || sw.admit(obj, &inputs()))
    };
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the admit is inside the half");
    let (done_tx, done_rx) = channel();
    let closer = {
        let sw = Arc::clone(&sw);
        std::thread::spawn(move || {
            sw.close_admits();
            done_tx.send(()).expect("the test listens");
        })
    };
    assert!(
        done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "close_admits returned while an admit was inside the half"
    );
    release_tx.send(()).expect("releases");
    done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the close returns once the admit left");
    assert_eq!(admitter.join().expect("admitter"), Admit::Queued);
    closer.join().expect("closer");
    assert_eq!(sw.admit(obj, &inputs()), Admit::Later);
    assert_eq!(
        f.admits.load(Ordering::SeqCst),
        1,
        "no admit reached the half after the close"
    );
}

/// Fable m16hfix NIT: a close with a bound gives up on an admit that hangs
/// inside the half, lets no later admit in, and succeeds once the admit left.
#[test]
fn close_admits_within_gives_up_on_a_hung_admit() {
    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    *f.park.lock().expect("park") = Some((entered_tx, release_rx));
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    let obj = ObjectRef::Segment(seg(1));
    let admitter = {
        let sw = Arc::clone(&sw);
        std::thread::spawn(move || sw.admit(obj, &inputs()))
    };
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the admit is inside the half");
    let t0 = Instant::now();
    assert!(
        !sw.close_admits_within(Duration::from_millis(100)),
        "an admit is inside: the close gives up"
    );
    let took = t0.elapsed();
    assert!(
        took >= Duration::from_millis(100) && took < Duration::from_secs(20),
        "{took:?}"
    );
    assert_eq!(
        sw.admit(obj, &inputs()),
        Admit::Later,
        "no further admit enters after the give-up"
    );
    assert_eq!(f.admits.load(Ordering::SeqCst), 1, "only the parked one");
    release_tx.send(()).expect("releases");
    assert_eq!(admitter.join().expect("admitter"), Admit::Queued);
    assert!(
        sw.close_admits_within(Duration::from_secs(30)),
        "idle once the admit left"
    );
    assert!(
        sw.close_admits_within(Duration::ZERO),
        "idempotent, and a closed half needs no wait"
    );
}

/// M1: a half stored or offered before the close and adopted after it never
/// admits (the stop's close covers a collector that has not adopted yet).
#[test]
fn a_half_waiting_at_the_close_is_born_closed() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    let obj = ObjectRef::Segment(seg(1));
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    sw.close_admits();
    assert!(sw.adopt_ports().is_some(), "adopted");
    assert_eq!(
        sw.admit(obj, &inputs()),
        Admit::Later,
        "stored, then closed"
    );
    let b = Fake::new(&d);
    sw.offer(set(&b, Duration::ZERO)).expect("offers");
    sw.close_admits();
    assert!(sw.adopt_ports().is_some(), "swapped");
    assert_eq!(
        sw.admit(obj, &inputs()),
        Admit::Later,
        "offered, then closed"
    );
    assert_eq!(a.admits.load(Ordering::SeqCst), 0);
    assert_eq!(b.admits.load(Ordering::SeqCst), 0);
    // An offer after the close is the rebuild's new half: it admits.
    let c = Fake::new(&d);
    sw.offer(set(&c, Duration::ZERO)).expect("offers");
    assert!(sw.adopt_ports().is_some());
    assert_eq!(sw.admit(obj, &inputs()), Admit::Queued);
}

/// M1: the stop's drop proof. With nobody else holding the half it is dropped
/// on the caller's thread; with an admit still inside it the proof fails (the
/// stop then answers not idle) and the holder drops it.
#[test]
fn the_stop_proves_the_half_was_dropped() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    drop(a);
    let gone = sw.shutdown();
    assert_eq!(gone.len(), 1, "state exists: a half goes");
    assert!(gone.drop_proven(Duration::from_secs(5)));
    assert_eq!(
        d.lock().expect("dropped").clone(),
        vec![std::thread::current().id()],
        "dropped by the stop"
    );

    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    *f.park.lock().expect("park") = Some((entered_tx, release_rx));
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    drop(f);
    let admitter = {
        let sw = Arc::clone(&sw);
        std::thread::spawn(move || {
            let r = sw.admit(ObjectRef::Segment(seg(1)), &inputs());
            (r, std::thread::current().id())
        })
    };
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the admit is inside the half");
    let gone = sw.shutdown();
    assert_eq!(gone.len(), 1, "state exists: a half goes");
    assert!(
        !gone.drop_proven(Duration::from_millis(100)),
        "a half an admit still holds was proven dropped"
    );
    assert!(d.lock().expect("dropped").is_empty(), "nothing dropped yet");
    release_tx.send(()).expect("releases");
    let (_, id) = admitter.join().expect("admitter");
    // Review S7: the holder is a collector call under the coordinator's mutex;
    // it must not be the one that drops the half (that joins its workers).
    let deadline = Instant::now() + Duration::from_secs(30);
    while d.lock().expect("dropped").is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let dropped = d.lock().expect("dropped").clone();
    assert_eq!(dropped.len(), 1, "the half was dropped once: {dropped:?}");
    assert_ne!(dropped[0], id, "the holder dropped the half last");
}

/// SHOULD 1: the old half of a swap is retired only after its last results
/// are drained, so a driver that takes and drops the retired halves while the
/// collector drains never leaves the collector the last holder.
#[test]
fn the_collector_never_drops_the_swapped_half() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    let driver_ids = Arc::new(Mutex::new(Vec::new()));
    {
        let (sw2, ids) = (Arc::clone(&sw), Arc::clone(&driver_ids));
        *a.on_drain.lock().expect("hook") = Some(Box::new(move || {
            // The driver takes and drops what is retired right now.
            let got = std::thread::spawn(move || {
                let r = sw2.take_retired();
                let n = r.len();
                drop(r);
                (n, std::thread::current().id())
            })
            .join()
            .expect("the driver thread");
            ids.lock().expect("ids").push(got);
        }));
    }
    drop(a);
    let b = Fake::new(&d);
    sw.offer(set(&b, Duration::ZERO)).expect("offers");
    let collector = std::thread::current().id();
    assert!(sw.adopt_ports().is_some(), "the swap");
    assert_eq!(
        driver_ids.lock().expect("ids").len(),
        1,
        "state exists: the old half drained its last results in the swap"
    );
    assert!(
        !d.lock().expect("dropped").contains(&collector),
        "the collector dropped the swapped half"
    );
    let retired = sw.take_retired();
    assert_eq!(retired.len(), 1, "the half is retired after the drain");
    let driver = std::thread::spawn(move || {
        drop(retired);
        std::thread::current().id()
    })
    .join()
    .expect("the driver thread");
    assert_eq!(d.lock().expect("dropped").clone(), vec![driver]);
}

/// SHOULD 2: a swap's last results wait for the collector's next `drain`; a
/// stop drops what the collector never took (the condemned list settles it at
/// the next tenure).
#[test]
fn a_swaps_last_results_wait_for_the_next_drain() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    a.results.lock().expect("results").push(Drained {
        obj: ObjectRef::Segment(seg(4)),
        settle: Settle::Deleted,
        settled_at: Duration::ZERO,
    });
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some());
    let b = Fake::new(&d);
    sw.offer(set(&b, Duration::ZERO)).expect("offers");
    assert!(sw.adopt_ports().is_some());
    assert_eq!(sw.drain().len(), 1, "the collector gets what the swap took");
    assert!(sw.drain().is_empty(), "once");
    a.results.lock().expect("results").clear();
    let c = Fake::new(&d);
    c.results.lock().expect("results").push(Drained {
        obj: ObjectRef::Segment(seg(5)),
        settle: Settle::Deleted,
        settled_at: Duration::ZERO,
    });
    sw.offer(set(&c, Duration::ZERO)).expect("offers");
    b.results.lock().expect("results").push(Drained {
        obj: ObjectRef::Segment(seg(6)),
        settle: Settle::Deleted,
        settled_at: Duration::ZERO,
    });
    assert!(sw.adopt_ports().is_some());
    drop(sw.shutdown());
    assert!(
        sw.drain().is_empty(),
        "the stop dropped the undrained result"
    );
}

/// Review m16h NIT: the counters of the half a stop took are still reported
/// (an unarmed switch answered the default, so the status lost them).
#[test]
fn the_counters_outlive_the_stop() {
    let (_c, sw, d) = rig();
    let f = Fake::new(&d);
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    assert!(sw.adopt_ports().is_some(), "the collector adopts it");
    assert_eq!(sw.stats().deleted, 3, "state exists: the half's counters");
    drop(sw.shutdown());
    assert!(!sw.is_armed());
    assert_eq!(sw.stats().deleted, 3, "the counters outlive the stop");
}
