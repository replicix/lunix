//! `SwitchHalf` (M16 design 3.3, M4): unarmed it never vouches, admits or
//! deletes; a mark spanning an arm or a swap reads `Before`; a swap is made by
//! `drain` and never joins.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::{AboveMark, HighWaterMark, OrphanRule};
use lunix_gc::remote::gate::{Authority, GraceState, Hints, Inputs, Listing, Recheck, Subject};
use lunix_gc::remote::ports::{
    Admit, Asked, Drained, Gone, KindAnswer, RemoteHalf, RemoteStats, Settle, SourceAnswer,
    SourceReads, WindowFacts,
};
use lunix_gc::remote::vouch::MarkStart;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::index::IndexMode;
use lunix_iface::store::PinSource;
use lunix_sync::reap::switch::{ArmError, GcPorts, OfferError, RemoteSet, SwitchHalf};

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
}

impl Fake {
    fn new(dropped_on: &Arc<Mutex<Vec<ThreadId>>>) -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            results: Mutex::new(Vec::new()),
            admits: AtomicUsize::new(0),
            dropped_on: Arc::clone(dropped_on),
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
    assert!(!sw.clear_mark(obj));
    assert_eq!(sw.confirm_gone(seg(1)), Gone::Pending);
    sw.forget_scanned(obj);
    assert_eq!(sw.stats(), RemoteStats::default());
    assert!(sw.ports().is_none());
}

/// The rows above and the forwarding below are the trait's: read from the
/// trait's own source, so a method added there without a row fails here.
const ROWS: [&str; 21] = [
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
    "clear_mark",
    "confirm_gone",
    "forget_scanned",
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
    sw.stats();
    let seen = f.calls.lock().expect("calls").clone();
    for m in ROWS {
        assert!(
            seen.iter().any(|s| s == m),
            "{m} never reached the half: {seen:?}"
        );
    }
    assert_eq!(sw.admit(obj, &inputs()), Admit::Queued);
    assert_eq!(sw.token_epoch(), Epoch(7));
    assert!(sw.ports().is_some());
}

/// A mark that began while the half was unarmed never vouches, although the
/// half itself would call it `AfterEpochConfirmed`.
#[test]
fn mark_spanning_arm_never_vouches_or_admits() {
    let (clock, sw, d) = rig();
    clock.advance(Duration::from_secs(10));
    let began = clock.monotonic();
    assert_eq!(sw.mark_start(began), MarkStart::Before, "unarmed");
    clock.advance(Duration::from_secs(50));
    let f = Fake::new(&d);
    sw.arm(set(&f, Duration::ZERO)).expect("arms");
    let at = sw.confirmed_at().expect("armed");
    assert!(at >= clock.monotonic(), "sampled at the arm, not earlier");
    assert_eq!(
        sw.mark_start(began),
        MarkStart::Before,
        "a mark that began before the arm"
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
    assert_eq!(sw.confirmed_at(), Some(later));
    assert_eq!(sw.mark_start(clock.monotonic()), MarkStart::Before);
    clock.advance(Duration::from_secs(500));
    assert_eq!(
        sw.mark_start(clock.monotonic()),
        MarkStart::AfterEpochConfirmed
    );
}

#[test]
fn mark_spanning_swap_is_before() {
    let (clock, sw, d) = rig();
    let a = Fake::new(&d);
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    clock.advance(Duration::from_secs(5));
    let began = clock.monotonic();
    assert_eq!(sw.mark_start(began), MarkStart::AfterEpochConfirmed);
    clock.advance(Duration::from_secs(5));
    let b = Fake::new(&d);
    assert!(sw.offer(set(&b, Duration::ZERO)).expect("offers").is_none());
    // Nothing changes until the collector drains.
    assert_eq!(sw.mark_start(began), MarkStart::AfterEpochConfirmed);
    sw.drain();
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
    });
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    let b = Fake::new(&d);
    drop(a);
    // `a` lives on in the switch only.
    assert!(
        d.lock().expect("dropped").is_empty(),
        "state exists: a is held"
    );
    sw.offer(set(&b, Duration::ZERO)).expect("offers");
    let collector = std::thread::current().id();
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
    sw.drain();
    assert_eq!(sw.admit(obj, &inputs()), Admit::Queued);
}

/// A stop takes the armed half for good: the switch answers the closed forms
/// again, refuses to arm, and the caller drops the half (off every mutex).
#[test]
fn shutdown_unarms_for_good() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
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
    assert!(sw.ports().is_none());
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

/// A stop settles the half's results into the switch (the reaper is idle, so
/// they are all there); the collector's next `drain` returns them, once.
#[test]
fn settled_results_wait_in_the_switch_for_the_collector() {
    let (_c, sw, d) = rig();
    let a = Fake::new(&d);
    a.results.lock().expect("results").push(Drained {
        obj: ObjectRef::Segment(seg(4)),
        settle: Settle::Deleted,
    });
    sw.arm(set(&a, Duration::ZERO)).expect("arms");
    sw.settle();
    assert!(
        a.results.lock().expect("results").is_empty(),
        "the half's results were not taken"
    );
    let got = sw.drain();
    assert_eq!(got.len(), 1, "the collector gets what the stop took");
    assert!(sw.drain().is_empty(), "once");
    // A result that waits when the switch is shut down is dropped with it.
    a.results.lock().expect("results").push(Drained {
        obj: ObjectRef::Segment(seg(5)),
        settle: Settle::Deleted,
    });
    sw.settle();
    drop(sw.shutdown());
    assert!(sw.drain().is_empty());
}
