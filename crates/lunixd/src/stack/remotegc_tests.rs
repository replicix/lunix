//! M16 run H over the fault-store bucket: the order of the tenure, the stops
//! the driver and the reaper register, a DELETE held at the release, a failing
//! step, the scope check and the crash-point forwarding.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::remotegc`

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunix_format::ObjId;
use lunix_iface::ctl::DetachBody;
use lunix_iface::gc::RemoteKey;
use lunix_s3fault::{Calls, Fault, OpKind};

use super::super::attach::tests::{request, wait_armed, world, World};
use super::super::status::NoEvents;
use super::super::*;
use super::*;

type Trace = Arc<Mutex<Vec<(&'static str, bool)>>>;

const STEPS: [&str; 7] = [
    "passfloor",
    "warm",
    "inventory",
    "scan",
    "warmup",
    "half",
    "arm",
];

fn traced(w: &World) -> (BackendAttach, Trace) {
    let trace: Trace = Arc::default();
    let t = trace.clone();
    let mut req = request(w, LeaseMode::Reclaim);
    req.half_hooks.trace = Some(Arc::new(move |step, armed| {
        t.lock().expect("trace").push((step, armed));
    }));
    (req, trace)
}

/// The collector's first call adopts a stored half (the test volume has no
/// background ticks: a cut steps the collector).
fn wait_adopted(a: &BackendAttached, half: &lunix_sync::reap::switch::SwitchHalf) {
    let t0 = Instant::now();
    while !half.is_adopted() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the collector never adopted the half"
        );
        a.stack
            .engine
            .commit_now(true)
            .expect("a cut steps the collector");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What the ublk layer does at a detach: the engine's quiesce, with a release.
fn quiesce_release(stack: &VolumeStack) {
    let sh = stack.remote.as_ref().expect("remote").shared();
    sh.set_mode(DetachMode::Detach {
        publish_bound: Some(Duration::from_secs(30)),
        release: true,
    });
    RemoteEngine::new(Arc::clone(&stack.engine), sh)
        .quiesce()
        .expect("quiesce");
}

fn lease_released(stack: &VolumeStack) -> bool {
    let data = stack.remote.as_ref().expect("a remote half").data();
    let key = data
        .volume_key(&lunix_format::paths::lease())
        .expect("the lease key");
    let got = data.get(&key, 1024).expect("the lease object");
    stack
        .crypto
        .meta()
        .open_lease(&got.body)
        .expect("the lease opens")
        .released
}

/// The tenure runs in the by-hand order, the half is unarmed at every step
/// before the last, the driver and the reaper registered their stops in the
/// calls that started them, and the stop takes the half away.
#[test]
fn the_driver_arms_in_order_and_registers_its_stops() {
    let w = world("h-order", 0);
    let (req, trace) = traced(&w);
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    let steps = trace.lock().expect("trace").clone();
    assert_eq!(
        steps.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        STEPS.to_vec(),
        "the order of the tenure"
    );
    assert!(
        steps.iter().all(|(_, armed)| !armed),
        "armed before the tenure completed: {steps:?}"
    );
    assert_eq!(
        a.stack.index.dedup_scope(),
        a.lease_epoch,
        "the scope is the lease's before the half is armed"
    );
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let stages = sh.pre_release_stages();
    let at = |s: StopStage| stages.iter().position(|x| *x == s);
    assert!(
        at(StopStage::Driver).is_some() && at(StopStage::Reaper).is_some(),
        "the stops registered with the starts: {stages:?}"
    );
    assert!(at(StopStage::Driver) < at(StopStage::Reaper), "{stages:?}");
    assert_eq!(sh.reapers().len(), 1);
    wait_adopted(&a, &half);
    assert!(
        half.confirmed_at().expect("adopted") >= a.confirmed_at,
        "the half's confirm is never earlier than the EPOCH confirm"
    );
    assert!(sh.pre_release(Duration::from_secs(20)), "the stop is idle");
    assert!(!half.is_armed(), "the stop took the half");
    assert!(sh.reapers().is_empty(), "and the reaper");
}

/// A step that fails leaves the half unarmed (every admit `Later`); the tenure
/// is tried again and arms once the bucket answers.
#[test]
fn a_failed_step_leaves_the_half_unarmed_and_the_tenure_retries() {
    let w = world("h-retry", 0);
    let (mut req, trace) = traced(&w);
    req.detach.poll = Duration::from_millis(50);
    w.host
        .store()
        .script(OpKind::List, "/gc", Calls::Every, Fault::Status(403));
    let a = attach_backend(req).expect("the attach");
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    // The seed was tried more than once: the tenure retries.
    let t0 = Instant::now();
    while w.host.store().calls(OpKind::List, "/gc") < 2 {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the seed was never retried"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(!half.is_armed(), "armed over a failed pass-floor seed");
    assert!(
        trace.lock().expect("trace").is_empty(),
        "a step ran past the failed one"
    );
    w.host.store().clear();
    let half = wait_armed(&a);
    assert!(half.is_armed());
    assert_eq!(trace.lock().expect("trace").len(), STEPS.len());
}

/// A DELETE held at the bucket when the detach releases: the reaper is not
/// idle, so the half does not stop idle, the lease is left to expire and no
/// release goes out (design 3.2 `no_delete_in_flight_at_release`; the reaper is
/// the real one, the DELETE the real client's).
#[test]
fn a_held_delete_leaves_the_lease_to_expire() {
    let w = world("h-held-delete", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.detach.stop_bound = Duration::from_millis(300);
    let a = attach_backend(req).expect("the attach");
    let _half = wait_armed(&a);
    w.host
        .store()
        .script(OpKind::Delete, "index/", Calls::Every, Fault::Hold);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let reaper = sh.reapers().pop().expect("the real reaper");
    let key = RemoteKey::new(lunix_format::paths::index_run(
        ObjId::new(1, 4242).expect("an id"),
    ))
    .expect("a key");
    reaper.submit(key).expect("queued");
    let t0 = Instant::now();
    while !w
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::Delete)
    {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no DELETE was parked"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    quiesce_release(&a.stack);
    let body = sh.take_outcome().expect("the detach answered");
    let DetachBody::LeftToExpire { reason, .. } = body else {
        panic!("{body:?}")
    };
    assert!(reason.contains("did not stop idle"), "{reason}");
    assert!(!sh.pre_release_idle(), "idle with a DELETE on the wire");
    assert!(
        !lease_released(&a.stack),
        "a release went out with a DELETE in flight"
    );
    w.host.store().release_all();
}

/// The scope is the lease's epoch or no driver starts (review 55 S7, runF S9).
#[test]
fn the_driver_refuses_a_foreign_dedup_scope() {
    let w = world("h-scope", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let _half = wait_armed(&a);
    a.stack.index.set_dedup_scope(a.lease_epoch + 5);
    let remote = a.stack.remote.as_ref().expect("remote");
    let err = start_remote_gc(
        &a.stack,
        Start {
            claimed: a.claimed.clone(),
            confirmed_at: a.confirmed_at,
            raw: remote.data().clone(),
            settings: RemoteGcSettings::default(),
            poll: Duration::from_millis(50),
            hooks: HalfHooks::default(),
            events: Arc::new(NoEvents),
        },
    )
    .expect_err("a foreign scope");
    assert!(format!("{err}").contains("dedup scope"), "{err}");
}

/// The tier and the half run one grace: the half's config is the settings'.
#[test]
fn one_grace_serves_the_tier_and_the_half() {
    let w = world("h-grace", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.gc.grace = Duration::from_secs(777);
    let a = attach_backend(req).expect("the attach");
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    assert_eq!(
        lunix_gc::remote::ports::RemoteHalf::config(&*half).remote_grace(),
        Duration::from_secs(777)
    );
    let tier = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .tier()
        .expect("tier");
    assert_eq!(
        tier.remote_grace(),
        Duration::from_secs(777),
        "and the tier"
    );
}

/// `lunixd`'s `crashpoints` forwards to the cache's (design 4.10): the points
/// of the tier's delete steps exist only in a build that has them.
#[test]
fn crashpoints_forward_to_the_cache_and_mutate_is_never_on() {
    const TOML: &str = include_str!("../../Cargo.toml");
    let start = TOML.find("crashpoints = [").expect("the feature");
    let block = &TOML[start..start + TOML[start..].find(']').expect("its end")];
    assert!(block.contains("\"lunix-cache/crashpoints\""), "{block}");
    assert!(block.contains("\"lunix-sync/crashpoints\""), "{block}");
    assert!(
        !TOML.contains("lunix-gc/mutate"),
        "`mutate` must never be enabled for lunixd"
    );
}

/// A worker gone (RC15): the driver builds a new half behind the old one and
/// offers it; the collector's next call swaps it in, the old half is dropped
/// by the driver, and one reaper is left. A mark that began before the swap
/// never vouches (`SwitchHalf` tests); here the pieces work together.
#[test]
fn a_dead_worker_rebuilds_the_half_and_the_collector_swaps_it_in() {
    let w = world("h-rebuild", 0);
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.rebuild = Some(Arc::clone(&flag));
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    wait_adopted(&a, &half);
    let first = half.confirmed_at().expect("adopted");
    assert_eq!(sh.reapers().len(), 1, "state exists: one reaper");
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    while half.confirmed_at() == Some(first) {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the half was never swapped (offer pending: {}, reapers: {})",
            half.offer_pending(),
            sh.reapers().len()
        );
        // The test volume has no background ticks: a cut steps the collector
        // (C10), whose first act is `adopt_ports`, where the swap is made.
        if half.offer_pending() {
            a.stack
                .engine
                .commit_now(true)
                .expect("a cut steps the collector");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(half.is_armed());
    while sh.reapers().len() != 1 {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the old reaper was never dropped: {}",
            sh.reapers().len()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        sh.pre_release(Duration::from_secs(20)),
        "and the stop is idle"
    );
}

// ------------------------------------------------------------ M1: the gate

use lunix_format::{CommitSeq, Epoch, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::config::RemoteConfig;
use lunix_gc::remote::epoch::{HighWaterMark, OrphanRule};
use lunix_gc::remote::gate::{Authority as GateAuth, Inputs};
use lunix_gc::remote::ports::{
    Admit, Drained, Gone, KindAnswer, RemoteStats, SourceReads, WindowFacts,
};
use lunix_gc::remote::vouch::MarkStart;

/// The real half with an `admit` that stops inside it once, until released.
struct ParkHalf {
    inner: Arc<dyn RemoteHalf>,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// What `stats` reports as the HEAD thread's closed count (a dead thread
    /// of this half, as a `ConfirmGone` would have counted it).
    heads_closed: u64,
}

impl RemoteHalf for ParkHalf {
    fn config(&self) -> RemoteConfig {
        self.inner.config()
    }
    fn source_reads(&self) -> Arc<dyn SourceReads> {
        self.inner.source_reads()
    }
    fn verify_source_ids(&self) -> bool {
        self.inner.verify_source_ids()
    }
    fn authority(&self) -> GateAuth {
        self.inner.authority()
    }
    fn orphan_rule(&self, m: HighWaterMark) -> Option<OrphanRule> {
        self.inner.orphan_rule(m)
    }
    fn admit(&self, o: ObjectRef, i: &Inputs) -> Admit {
        let entered = lock(&self.entered).take();
        let release = lock(&self.release).take();
        if let (Some(tx), Some(rx)) = (entered, release) {
            tx.send(()).expect("the test listens");
            rx.recv().expect("the test releases");
        }
        self.inner.admit(o, i)
    }
    fn token_epoch(&self) -> Epoch {
        self.inner.token_epoch()
    }
    fn mark_start(&self, s: Duration) -> MarkStart {
        self.inner.mark_start(s)
    }
    fn window(&self) -> Option<WindowFacts> {
        self.inner.window()
    }
    fn commits_listed(&self) -> bool {
        self.inner.commits_listed()
    }
    fn kinds_closed(&self) -> bool {
        self.inner.kinds_closed()
    }
    fn commit_kind(&self, s: CommitSeq) -> KindAnswer {
        self.inner.commit_kind(s)
    }
    fn forget_commit(&self, s: CommitSeq) {
        self.inner.forget_commit(s);
    }
    fn cancel(&self, o: ObjectRef) {
        self.inner.cancel(o);
    }
    fn settled_elsewhere(&self, o: ObjectRef) {
        self.inner.settled_elsewhere(o);
    }
    fn drain(&self) -> Vec<Drained> {
        self.inner.drain()
    }
    fn finish_segment(&self, s: SegId) -> lunix_iface::Result<u64> {
        self.inner.finish_segment(s)
    }
    fn clear_mark(&self, o: ObjectRef) -> bool {
        self.inner.clear_mark(o)
    }
    fn confirm_gone(&self, s: SegId) -> Gone {
        self.inner.confirm_gone(s)
    }
    fn forget_scanned(&self, o: ObjectRef) {
        self.inner.forget_scanned(o);
    }
    fn repair(
        &self,
        obj: lunix_gc::ObjectRef,
        gen: lunix_gc::remote::ports::Gen,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        self.inner.repair(obj, gen, not_before)
    }
    fn head_object(
        &self,
        obj: lunix_gc::ObjectRef,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        self.inner.head_object(obj, not_before)
    }
    fn repair_floor(&self) -> std::time::Duration {
        self.inner.repair_floor()
    }
    fn upload_floor(&self, bytes: u64) -> std::time::Duration {
        self.inner.upload_floor(bytes)
    }
    fn stats(&self) -> RemoteStats {
        let mut s = self.inner.stats();
        s.heads_closed = s.heads_closed.saturating_add(self.heads_closed);
        s
    }
}

fn open_inputs() -> Inputs {
    use lunix_gc::remote::epoch::AboveMark;
    use lunix_gc::remote::gate::{GraceState, Hints, Listing, Recheck, Subject};
    Inputs {
        authority: GateAuth::Confirmed,
        listing: Listing::Condemned,
        grace: GraceState::Done,
        recheck: Recheck::BeganAfterGraceEnd,
        index: lunix_iface::index::IndexMode::Complete,
        subject: Subject::Segment {
            above: AboveMark::NotAbove,
            hints: Hints::Free,
        },
    }
}

/// Releases a parked admit when dropped, so a failed assertion in the middle of
/// the scope does not leave the scope joining a thread that waits for it.
struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);

impl ReleaseOnDrop {
    fn release(&mut self) {
        if let Some(tx) = self.0.take() {
            tx.send(()).expect("releases");
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// M1 over the real half: an admit the collector has begun (inside the half)
/// when the detach stops the reaper. The stop waits for it (no release goes
/// out while it is inside); the admit then queues its DELETE, the stop waits
/// that out, and nothing is sent after the stop answered. With a bare flag
/// the stop answers idle and releases first, and the key lands behind it.
#[test]
fn an_admit_inside_the_half_at_the_stop_is_waited_for_not_raced() {
    let w = world("h-parked-admit", 0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let park = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.wrap = Some(Arc::new(move |inner| {
        let (tx, rx) = lock(&park).take().expect("one half is wrapped");
        Arc::new(ParkHalf {
            inner,
            entered: Mutex::new(Some(tx)),
            release: Mutex::new(Some(rx)),
            heads_closed: 0,
        })
    }));
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let obj = ObjectRef::Segment(SegId::from_raw(4242).expect("an id"));
    let deletes = |w: &World| {
        w.bucket
            .ops()
            .iter()
            .filter(|r| r.kind == OpKind::Delete || r.kind == OpKind::DeleteBatch)
            .count()
    };
    let before = deletes(&w);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        let mut gate = ReleaseOnDrop(Some(release_tx));
        let admitter = sc.spawn(|| RemoteHalf::admit(&*half, obj, &open_inputs()));
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the admit is inside the half");
        let stop = sc.spawn(|| {
            quiesce_release(&a.stack);
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // The stop reaches the reaper's step well inside this window; blocked
        // at the gate it leaves the half in place the whole time.
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(4) {
            assert!(
                half.is_armed(),
                "the stop took the half while an admit was inside it"
            );
            assert!(
                !done.load(std::sync::atomic::Ordering::SeqCst),
                "the stop answered with an admit inside the half"
            );
            assert!(
                !lease_released(&a.stack),
                "the lease was released with an admit inside the half"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        gate.release();
        // It began before the stop closed the admits, so it queued its key.
        assert_eq!(
            admitter.join().expect("the admit ended"),
            Admit::Queued,
            "the admit inside the half at the stop was not carried out"
        );
        stop.join().expect("the stop ended");
    });
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    assert!(sh.pre_release_idle(), "the stop was idle");
    let after_stop = deletes(&w);
    assert_eq!(
        RemoteHalf::admit(&*half, obj, &open_inputs()),
        Admit::Later,
        "nothing is admitted after the stop"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        deletes(&w),
        after_stop,
        "a DELETE went out after the stop answered"
    );
    assert!(
        after_stop > before,
        "state exists: the admitted key's DELETE went out before the release"
    );
}

/// m16hfix NIT: an admit that hangs inside the half (a bucket call that never
/// returns) holds the stop no longer than its bound: the stop answers "not
/// idle" in time, nothing is released, and the lease is left to expire.
#[test]
fn a_hung_admit_does_not_hold_the_stop_past_its_bound() {
    let w = world("h-hung-admit", 0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let park = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
    let mut req = request(&w, LeaseMode::Reclaim);
    req.detach.stop_bound = Duration::from_millis(300);
    req.half_hooks.wrap = Some(Arc::new(move |inner| {
        let (tx, rx) = lock(&park).take().expect("one half is wrapped");
        Arc::new(ParkHalf {
            inner,
            entered: Mutex::new(Some(tx)),
            release: Mutex::new(Some(rx)),
            heads_closed: 0,
        })
    }));
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let obj = ObjectRef::Segment(SegId::from_raw(4243).expect("an id"));
    let deletes_before = delete_ops(&w);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        let mut gate = ReleaseOnDrop(Some(release_tx));
        let admitter = sc.spawn(|| RemoteHalf::admit(&*half, obj, &open_inputs()));
        entered_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the admit is inside the half");
        let stop = sc.spawn(|| {
            quiesce_release(&a.stack);
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // The admit stays parked the whole time: only the bound ends the stop.
        let t0 = Instant::now();
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                t0.elapsed() < Duration::from_secs(20),
                "the stop is held by an admit that hangs"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !lease_released(&a.stack),
            "the lease was released with an admit inside the half"
        );
        gate.release();
        // Review m16ifix S6, the positive control: the late admit did try to
        // submit, and the closed queue refused it (so the no-DELETE assertion
        // below is not vacuous).
        assert_eq!(
            admitter.join().expect("the admit ended"),
            Admit::Closed,
            "the late admit was not refused at the submit"
        );
        stop.join().expect("the stop ended");
    });
    // Review m16i S4: the admit came back after the stop gave up and tried to
    // queue its key; the reaper's queue was closed at the give-up, so no
    // DELETE goes out behind the stop (design 4.7: the reaper does not outlive
    // the stop).
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        delete_ops(&w),
        deletes_before,
        "a late admit's DELETE went out after the stop answered"
    );
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    assert!(!sh.pre_release_idle(), "idle with an admit inside the half");
    let body = sh.take_outcome().expect("the detach answered");
    let DetachBody::LeftToExpire { reason, .. } = body else {
        panic!("{body:?}")
    };
    assert!(reason.contains("did not stop idle"), "{reason}");
}

/// M16 Ib item 7: the lease's holder name and the bucket calls the attach made
/// are in the status of an attached volume, and a volume whose index is whole
/// says so.
#[test]
fn status_names_the_holder_and_counts_the_bucket_calls() {
    let w = world("h-status-calls", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let _half = wait_armed(&a);
    let s = backend_status(&a.stack).expect("a backend volume has a status");
    let owner = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .shared()
        .authority()
        .owner()
        .host
        .clone();
    assert!(!owner.is_empty(), "state exists: the lease has an owner");
    assert_eq!(s.lease.holder, Some(owner));
    let r = s.requests;
    // The attach read the chain, put the EPOCH commit and listed the bucket.
    assert!(r.get > 0 && r.put > 0 && r.list > 0, "{r:?}");
    let ops = w.bucket.ops();
    let of = |k: OpKind| u64::try_from(ops.iter().filter(|o| o.kind == k).count()).expect("fits");
    assert!(r.put <= of(OpKind::Put), "{r:?} against the op log");
    assert!(r.list <= of(OpKind::List), "{r:?} against the op log");
    assert_eq!(s.index_state, lunix_iface::ctl::IndexState::Complete);
    // The driver reads the warm-up once a second after it armed.
    let t0 = Instant::now();
    let mut s = s;
    while s.warm.phase.is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(30), "no warm figures");
        std::thread::sleep(Duration::from_millis(50));
        s = backend_status(&a.stack).expect("status");
    }
    assert_eq!(s.warm.phase, "complete");
    assert_eq!(s.warm.left, 0);
    // What the attach's reconcile set aside shows until the operator deletes it.
    a.stack
        .remote
        .as_ref()
        .expect("remote")
        .shared()
        .status()
        .set_set_aside(123);
    assert_eq!(
        backend_status(&a.stack).expect("status").set_aside_bytes,
        123
    );
}

/// M16 Ib item 7: with no driver running, what the cell holds is what the
/// status shows: each tier and warm-up figure reaches its own field.
#[test]
fn status_maps_what_the_driver_publishes() {
    use lunix_cache::tier::{MissStats, MissStatus};
    use lunix_iface::ctl::IndexState;
    use lunix_sync::import::{WarmPhase, WarmStatus};
    let w = world("h-status-map", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.disabled = true;
    let a = attach_backend(req).expect("the attach");
    let cell = Arc::clone(a.stack.remote.as_ref().expect("remote").shared().status());
    cell.set_tier(&MissStatus {
        remote_trusted: false,
        miss: MissStats {
            local_hits: 1,
            slab_hits: 1,
            remote_reads: 2,
            evicted_segments: 6,
            remote_read_timeouts: 8,
            ..MissStats::default()
        },
        ..MissStatus::default()
    });
    cell.set_warm(
        true,
        Some(&WarmStatus {
            phase: WarmPhase::Segments,
            runs_done: 4,
            runs_total: 9,
            segs_done: 0,
            segs_total: 3,
            retrying: None,
        }),
    );
    let s = backend_status(&a.stack).expect("status");
    assert_eq!(s.cache_hit_ratio, Some(0.5));
    assert_eq!(s.evicted_segments, 6);
    assert_eq!(s.remote_read_timeouts, 8);
    assert!(!s.remote_trusted);
    assert_eq!(s.index_state, IndexState::Lazy { runs_left: Some(5) });
    assert_eq!((s.warm.phase.as_str(), s.warm.left), ("segments", 8));
}

/// m16hfix SHOULD 3: the HEAD thread's closed count is of the half standing
/// now, so one bump is one rebuild. The first half the driver builds reports a
/// closed HEAD thread; the second (fresh) one reports none. The driver builds
/// exactly two halves, however long it runs afterwards: a counter that stayed
/// non-zero on a fresh half would rebuild it every second.
#[test]
fn one_closed_heads_thread_is_one_rebuild_not_a_loop() {
    let w = world("h-heads-once", 0);
    let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&built);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.wrap = Some(Arc::new(move |inner| {
        let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // No admit is parked: only `stats` is changed.
        Arc::new(ParkHalf {
            inner,
            entered: Mutex::new(None),
            release: Mutex::new(None),
            heads_closed: u64::from(n == 0),
        })
    }));
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let first = half.confirmed_at().expect("adopted");
    // The driver sees the closed thread at its next poll and offers a second
    // half; the collector's next call swaps it in.
    let t0 = Instant::now();
    while half.confirmed_at() == Some(first) {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the half was never rebuilt (built {})",
            built.load(std::sync::atomic::Ordering::SeqCst)
        );
        if half.offer_pending() {
            a.stack
                .engine
                .commit_now(true)
                .expect("a cut steps the collector");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 2);
    // Several polls of the driver (one a second) later, with the collector
    // stepped, no third half was built.
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_secs(6) {
        a.stack
            .engine
            .commit_now(true)
            .expect("a cut steps the collector");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(!half.offer_pending(), "a third half is offered");
    assert_eq!(
        built.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the half was rebuilt again: a counter outlived its half"
    );
}

/// Fable m16h STOP (a): the half answers whether the tier's delete mark of an
/// object stands, from the tier itself, without touching the mark (the counter
/// of un-condemned objects reads it).
#[test]
fn the_half_reads_the_tiers_delete_marks_without_touching_them() {
    let w = world("h-marks", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let tier = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .tier()
        .expect("tier");
    let (marked, other) = (
        SegId::from_raw(4242).expect("an id"),
        SegId::from_raw(4243).expect("an id"),
    );
    let stands = |s: SegId| RemoteHalf::mark_stands(&*half, ObjectRef::Segment(s));
    assert!(!stands(marked), "no mark yet");
    assert_eq!(
        tier.seed_delete_marks([marked]),
        1,
        "state exists: one mark"
    );
    assert!(tier.delete_marked(marked));
    assert!(stands(marked), "the half reads the tier's mark");
    assert!(!stands(other), "only the marked segment");
    // Reading changed nothing: the seeded mark is still `Sent` (a cancel is
    // refused) and still there.
    assert!(!tier.cancel_delete(marked), "the mark is Sent");
    assert!(stands(marked));
    assert!(tier.clear_delete_mark(marked));
    assert!(!stands(marked), "cleared");
}

// ------------------------------------------- hfix2: the retrying tenure

/// Review m16h S3: a step that finished is not run again when a later one
/// fails. The warm-up of the roots fails (the commits' GETs are refused) three
/// times; the inventory's LIST, the scan and the warm-up's earlier steps are
/// each traced once, and the tenure arms once the bucket answers.
#[test]
fn a_failing_later_step_does_not_repeat_the_earlier_ones() {
    let w = world("h-keep", 0);
    let trace: Trace = Arc::default();
    let (t, host) = (trace.clone(), w.host.clone());
    let mut req = request(&w, LeaseMode::Reclaim);
    req.detach.poll = Duration::from_millis(20);
    req.half_hooks.trace = Some(Arc::new(move |step, armed| {
        t.lock().expect("trace").push((step, armed));
        if step == "scan" {
            // From here on the warm-up of the roots cannot read a commit.
            host.store()
                .script(OpKind::Get, "commits/", Calls::Every, Fault::Status(403));
        }
    }));
    let a = attach_backend(req).expect("the attach");
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    let t0 = Instant::now();
    while !trace
        .lock()
        .expect("trace")
        .iter()
        .any(|(s, _)| *s == "scan")
    {
        assert!(t0.elapsed() < Duration::from_secs(30), "the scan never ran");
        std::thread::sleep(Duration::from_millis(5));
    }
    let base = w.host.store().calls(OpKind::Get, "commits/");
    while w.host.store().calls(OpKind::Get, "commits/") < base + 3 {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the warm-up was never retried"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!half.is_armed(), "armed over a failing warm-up");
    w.host.store().clear();
    let _ = wait_armed(&a);
    let names: Vec<&str> = trace
        .lock()
        .expect("trace")
        .iter()
        .map(|(n, _)| *n)
        .collect();
    assert_eq!(
        names,
        STEPS.to_vec(),
        "every step once: a finished step is not run again"
    );
}

/// m16hfix NIT: the scan witness a retrying tenure keeps is scanned again at
/// the arm when it is older than the scan interval. The warm-up of the roots
/// fails while the interval passes; the next try scans once more, then arms.
#[test]
fn a_scan_older_than_the_interval_is_repeated_before_the_arm() {
    let w = world("h-old-scan", 0);
    let trace: Trace = Arc::default();
    let (t, host) = (trace.clone(), w.host.clone());
    let mut req = request(&w, LeaseMode::Reclaim);
    req.detach.poll = Duration::from_millis(20);
    req.gc.scan = Duration::from_millis(1500);
    req.half_hooks.trace = Some(Arc::new(move |step, armed| {
        t.lock().expect("trace").push((step, armed));
        if step == "scan" {
            host.store()
                .script(OpKind::Get, "commits/", Calls::Every, Fault::Status(403));
        }
    }));
    let a = attach_backend(req).expect("the attach");
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    let t0 = Instant::now();
    while w.host.store().calls(OpKind::Get, "commits/") < 2 {
        assert!(t0.elapsed() < Duration::from_secs(30), "no warm-up try");
        std::thread::sleep(Duration::from_millis(5));
    }
    // The scan passes its interval while the roots cannot be read.
    std::thread::sleep(Duration::from_millis(1_800));
    assert!(!half.is_armed(), "armed over a failing warm-up");
    w.host.store().clear();
    let _ = wait_armed(&a);
    let names: Vec<&str> = trace
        .lock()
        .expect("trace")
        .iter()
        .map(|(n, _)| *n)
        .collect();
    let at = |n: &str| names.iter().position(|x| *x == n);
    assert_eq!(
        names.iter().filter(|n| **n == "scan").count(),
        1,
        "the inventory and the first scan were not repeated: {names:?}"
    );
    assert_eq!(
        names.iter().filter(|n| **n == "rescan").count(),
        1,
        "one scan more at the arm: {names:?}"
    );
    assert!(
        at("scan") < at("rescan") && at("rescan") < at("warmup"),
        "{names:?}"
    );
    assert!(at("rescan") < at("arm"), "{names:?}");
}

/// The pause between tries doubles and stops at the cap, with no overflow.
#[test]
fn the_retry_pause_doubles_and_is_capped() {
    let base = Duration::from_millis(100);
    assert_eq!(backoff(base, 0), base);
    assert_eq!(backoff(base, 1), base * 2);
    assert_eq!(backoff(base, 3), base * 8);
    assert_eq!(backoff(base, 40), MAX_BACKOFF, "capped, no overflow");
    assert_eq!(backoff(Duration::from_secs(1), 8), Duration::from_secs(256));
    assert_eq!(backoff(Duration::from_secs(1), 9), MAX_BACKOFF);
    assert_eq!(backoff(Duration::ZERO, 5), Duration::ZERO);
}

/// m16hfix NIT: a try that gained a witness starts the pause over; one that
/// gained none keeps counting.
#[test]
fn a_try_that_got_further_starts_the_pause_over() {
    assert_eq!(tries_after(5, true), 0);
    assert_eq!(tries_after(5, false), 5);
    let mut p = Progress::default();
    assert_eq!(p.witnesses(), 0);
    p.floor = Some(PassFloor(()));
    assert_eq!(p.witnesses(), 1);
}

/// m16hfix SHOULD 4: a detach while the inventory's LIST is held. The helper
/// thread for the call is abandoned at the stop (the stop joins it only within
/// what is left of its bound, final review S1, and a call that does not end
/// does not hold the release back), and it keeps a tier clone, so the volume's
/// LOCK stays held: the detach is bounded, a re-attach is refused with a typed
/// error while the call is held, and succeeds once it is released. (`warm_up` and `roots.read()`
/// are not sliced like the LIST and the scan: they are only checked between
/// calls, which the backend's 10 s call cap bounds.)
#[test]
fn a_detach_during_a_held_inventory_list_is_bounded_and_the_reattach_waits() {
    let w = world("h-held-inventory", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.detach.stop_bound = Duration::from_millis(400);
    w.host
        .store()
        .script(OpKind::List, "segments", Calls::Every, Fault::Hold);
    let a = attach_backend(req).expect("the attach");
    let t0 = Instant::now();
    while !w
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::List && h.key.contains("segments"))
    {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the inventory's LIST was never held"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    assert!(
        !half.is_armed(),
        "state exists: the driver is inside the call"
    );
    let t1 = Instant::now();
    quiesce_release(&a.stack);
    assert!(
        t1.elapsed() < Duration::from_secs(10),
        "the detach waited for the held LIST: {:?}",
        t1.elapsed()
    );
    // The driver left the call at its first slice, so the stop was idle (what
    // holds the volume is the abandoned helper alone); the half was never
    // armed, so the lease is left to expire.
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let body = sh.take_outcome().expect("the detach answered");
    assert_stopped_idle_but_unarmed(&sh, &body, "held LIST");
    assert!(!lease_released(&a.stack), "an unarmed half released");
    drop(a);
    // The abandoned call still holds a tier clone, so the volume's LOCK is
    // still held: a new attach is refused with the typed `Busy`.
    let refused = probe_volume(&w.tv.voldir, &w.tv.credential());
    assert!(
        matches!(
            refused,
            Err(StackError::Store(lunix_iface::Error::Busy { .. }))
        ),
        "the volume is free while the abandoned call holds it: {:?}",
        refused.err()
    );
    // Released: the call ends, the tier clone goes, and the volume is free
    // again (bounded wait), so the attach goes through.
    w.host.store().release_all();
    w.host.store().clear();
    let t2 = Instant::now();
    while let Err(e) = probe_volume(&w.tv.voldir, &w.tv.credential()) {
        assert!(
            t2.elapsed() < Duration::from_secs(30),
            "the volume stays held after the call was released: {e}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let again = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach after");
    drop(again);
}

/// Review m16h S4: the half is rebuilt for a dead worker of any of its kinds:
/// the kind reader, a reaper, the HEAD thread, the commit reader.
#[test]
fn every_dead_worker_of_the_half_counts() {
    let w = |kinds, heads, commit_reads| Workers {
        kinds,
        heads,
        commit_reads,
    };
    assert_eq!(
        gone_why(w(false, false, false), false),
        None,
        "state exists: nothing gone"
    );
    assert_eq!(gone_why(w(true, false, false), false), Some("kinds"));
    assert_eq!(gone_why(w(false, false, false), true), Some("reaper"));
    assert_eq!(gone_why(w(false, true, false), false), Some("heads"));
    assert_eq!(gone_why(w(false, false, true), false), Some("commit_reads"));
}

/// Review m16h S4: after a periodic scan the commits the window and the
/// listing name are read into the memo again.
#[test]
fn a_periodic_scan_warms_the_commits_again() {
    let w = world("h-rewarm", 0);
    let (mut req, trace) = traced(&w);
    // Due at once: the first poll of the loop scans.
    req.gc.scan = Duration::from_millis(1);
    let a = attach_backend(req).expect("the attach");
    let _ = wait_armed(&a);
    let t0 = Instant::now();
    while !trace
        .lock()
        .expect("trace")
        .iter()
        .any(|(s, _)| *s == "rewarm")
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "no warm-up after a periodic scan: {:?}",
            trace.lock().expect("trace")
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Review m16h S5: the open floor is the allocator's, latched before its first
/// id, not read from the FULLs once the engine ran: a cut that names new ids
/// leaves it where it was (a floor above ids allocated and not yet named would
/// release the engine's own in-flight output as an orphan).
#[test]
fn the_open_floor_is_the_allocators_and_a_cut_does_not_move_it() {
    let w = world("h-floor", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let first = open_floor(&a.stack).expect("the floor");
    let latched = lunix_iface::store::VolumeDir::ids(&a.stack.store).open_floor();
    assert_eq!(first.id().raw(), latched, "the allocator's latched floor");
    let mut d = crate::testsupport::Driver::new(&a.stack).expect("driver");
    for c in 0..4u64 {
        let st = d.write(
            0,
            c * (16 << 10),
            &crate::testsupport::payload(90 + c, 16 << 10),
            false,
        );
        assert!(st.is_ok(), "write {c}: {st:?}");
    }
    assert!(d.flush(0).is_ok());
    drop(d);
    a.stack
        .engine
        .commit_now(true)
        .expect("a cut that names new ids");
    let high = {
        let codec: Arc<dyn lunix_iface::crypto::CommitCodec> = a.stack.crypto.meta().clone();
        let mut high = 0u64;
        for info in lunix_iface::store::CommitStore::list(&a.stack.store).expect("commits") {
            let bytes =
                lunix_iface::store::CommitStore::get(&a.stack.store, info.seq).expect("a commit");
            if let lunix_format::commit::Commit::Full(f) =
                codec.open_commit(info.seq, &bytes).expect("opens")
            {
                for s in &f.new_segments {
                    high = high.max(s.raw());
                }
            }
        }
        high
    };
    assert!(
        high >= first.id().raw(),
        "state exists: a FULL names an id at or above the floor ({high})"
    );
    assert_eq!(
        open_floor(&a.stack).expect("the floor").id(),
        first.id(),
        "the cut did not move the floor"
    );
}

/// The answer of a detach that came while the driver was still inside a held
/// bucket call, before it armed the half (C1): the stop itself was idle (it
/// did not wait the call out, which would read "did not stop idle"), and the
/// lease is left to expire because the half was never armed.
fn assert_stopped_idle_but_unarmed(sh: &RemoteShared, body: &DetachBody, what: &str) {
    assert!(sh.pre_release_idle(), "the stop waited out the {what}");
    assert!(
        matches!(body, DetachBody::LeftToExpire { reason, .. } if reason.contains("not armed")),
        "an unarmed half must not release: {body:?}"
    );
}

/// Review m16h S7: a stop of the driver is seen inside a bucket call. The
/// pass-floor seed is held at the bucket; the detach stops the driver within
/// its bound (a driver that waits out the call answers "did not stop idle").
/// The half was never armed, so the lease is left to expire (C1) and says so.
#[test]
fn a_detach_during_a_held_bucket_call_still_releases() {
    let w = world("h-cancel", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    // Under the backend's own call cap: a driver that waits out the call
    // cannot stop in time.
    req.detach.stop_bound = Duration::from_millis(400);
    w.host
        .store()
        .script(OpKind::List, "/gc", Calls::Every, Fault::Hold);
    let a = attach_backend(req).expect("the attach");
    let t0 = Instant::now();
    while !w
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::List)
    {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the seed's LIST was never held"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    assert!(
        !half.is_armed(),
        "state exists: the driver is inside the call"
    );
    quiesce_release(&a.stack);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let body = sh.take_outcome().expect("the detach answered");
    assert_stopped_idle_but_unarmed(&sh, &body, "held call");
    assert!(!lease_released(&a.stack), "an unarmed half released");
    w.host.store().release_all();
}

/// A system clock whose monotonic time can be pushed forward.
#[derive(Debug, Default)]
struct Skewed(std::sync::atomic::AtomicU64);

impl lunix_iface::clock::Clock for Skewed {
    fn now(&self) -> lunix_format::TimeMs {
        lunix_iface::clock::SystemClock.now()
    }
    fn monotonic(&self) -> Duration {
        lunix_iface::clock::SystemClock.monotonic()
            + Duration::from_nanos(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
    fn sleep(&self, d: Duration) {
        lunix_iface::clock::SystemClock.sleep(d);
    }
}

/// Review m16h D6 (RC17): the half samples its `confirmed_at` on the clock the
/// engine and the collector's views run on (the open's one clock), not on a
/// clock of its own. The clock jumps by 10 s (under the lease's 20 s) before
/// the collector's first call; the adopted instant is that much later than the
/// attach's confirm.
#[test]
fn the_half_samples_the_engines_clock() {
    let clock = Arc::new(Skewed::default());
    let w = super::super::attach::tests::world_on("h-clock", 0, false, Some(clock.clone()));
    let mut req = request(&w, LeaseMode::Reclaim);
    // Nothing steps the collector before the jump (no cut, no pass).
    req.half_hooks.trace = None;
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    assert!(!half.is_adopted(), "state exists: nothing adopted it yet");
    clock
        .0
        .store(10_000_000_000, std::sync::atomic::Ordering::SeqCst);
    wait_adopted(&a, &half);
    let at = half.confirmed_at().expect("adopted");
    assert!(
        at >= a.confirmed_at + Duration::from_secs(9),
        "the half's clock is not the engine's: adopted at {at:?}, attach confirmed at {:?}",
        a.confirmed_at
    );
}

// ------------------------------------------------------- M16 run I: status

/// The status of the attached volume as `status` builds it.
fn remote_gc_of(a: &BackendAttached) -> lunix_iface::ctl::RemoteGcStatus {
    backend_status(&a.stack)
        .expect("a backend volume has a backend status")
        .remote_gc
}

/// Polls `f` over the status until it holds, or fails after a minute.
fn status_until(
    a: &BackendAttached,
    what: &str,
    f: impl Fn(&lunix_iface::ctl::BackendStatus) -> bool,
) -> lunix_iface::ctl::BackendStatus {
    let t0 = Instant::now();
    loop {
        let s = backend_status(&a.stack).expect("a backend volume has a backend status");
        if f(&s) {
            return s;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "never: {what}: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `armed` is `is_adopted`, not `is_armed` (review m16hfix): a half that is
/// stored but not yet adopted by the collector cannot be reached by any admit.
#[test]
fn status_armed_follows_adoption_not_storage() {
    let w = world("i-armed", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let half = wait_armed(&a);
    // The test volume has no background ticks: the collector has not stepped.
    assert!(
        half.is_armed() && !half.is_adopted(),
        "state exists: stored only"
    );
    assert!(!remote_gc_of(&a).armed, "stored is not armed");
    wait_adopted(&a, &half);
    assert!(remote_gc_of(&a).armed, "adopted is armed");
}

/// A half that never came up shows `armed: false` and nothing else set.
#[test]
fn status_of_a_half_that_never_started_says_so() {
    let w = world("i-unarmed", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.disabled = true;
    let a = attach_backend(req).expect("the attach");
    let s = backend_status(&a.stack).expect("status");
    assert_eq!(s.remote_gc, lunix_iface::ctl::RemoteGcStatus::default());
    assert_eq!(s.attach_note, None);
    assert!(s.authority_epoch > 0, "the lease's epoch: {s:?}");
    assert_eq!(s.lease.state, "held");
    assert_eq!(s.fence, "live");
}

/// The half wrapped with chosen counters and, for its first build only, a
/// closed kind reader.
struct StatsHalf {
    inner: Arc<dyn RemoteHalf>,
    kinds_closed: bool,
    stats: RemoteStats,
}

macro_rules! forward_half {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> $ret { self.inner.$name($($arg),*) })*
    };
}

impl RemoteHalf for StatsHalf {
    forward_half! {
        config() -> RemoteConfig;
        source_reads() -> Arc<dyn SourceReads>;
        verify_source_ids() -> bool;
        authority() -> GateAuth;
        orphan_rule(m: HighWaterMark) -> Option<OrphanRule>;
        admit(o: ObjectRef, i: &Inputs) -> Admit;
        token_epoch() -> Epoch;
        mark_start(s: Duration) -> MarkStart;
        window() -> Option<WindowFacts>;
        commits_listed() -> bool;
        commit_kind(s: CommitSeq) -> KindAnswer;
        forget_commit(s: CommitSeq) -> ();
        cancel(o: ObjectRef) -> ();
        settled_elsewhere(o: ObjectRef) -> ();
        drain() -> Vec<Drained>;
        finish_segment(s: SegId) -> lunix_iface::Result<u64>;
        clear_mark(o: ObjectRef) -> bool;
        confirm_gone(s: SegId) -> Gone;
        forget_scanned(o: ObjectRef) -> ();
    }
    fn kinds_closed(&self) -> bool {
        self.kinds_closed
    }
    fn repair(
        &self,
        obj: lunix_gc::ObjectRef,
        gen: lunix_gc::remote::ports::Gen,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::RepairAnswer {
        self.inner.repair(obj, gen, not_before)
    }
    fn head_object(
        &self,
        obj: lunix_gc::ObjectRef,
        not_before: std::time::Duration,
    ) -> lunix_gc::remote::ports::ObjHead {
        self.inner.head_object(obj, not_before)
    }
    fn repair_floor(&self) -> std::time::Duration {
        self.inner.repair_floor()
    }
    fn upload_floor(&self, bytes: u64) -> std::time::Duration {
        self.inner.upload_floor(bytes)
    }
    fn stats(&self) -> RemoteStats {
        self.stats
    }
}

/// The counters of the half reach the status, one field each: what was sent,
/// what is ambiguous, what was un-condemned after a send, and what was
/// un-condemned while the tier's mark stands.
#[test]
fn status_carries_the_half_counters() {
    let w = world("i-counters", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.wrap = Some(Arc::new(|inner| {
        Arc::new(StatsHalf {
            inner,
            kinds_closed: false,
            stats: RemoteStats {
                ambiguous: 3,
                deleted: 5,
                uncondemn_after_send: 7,
                uncondemned_marked: 11,
                ..RemoteStats::default()
            },
        })
    }));
    let a = attach_backend(req).expect("the attach");
    // The counters are the adopted half's.
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let s = status_until(&a, "the counters", |s| s.remote_gc.uncondemned_marked == 11);
    let g = s.remote_gc;
    assert_eq!(g.ambiguous, 3);
    assert_eq!(g.sent, 8);
    assert_eq!(g.uncondemned_after_send, 7);
    assert!(!g.closed && !g.compaction_off_until_reattach, "{g:?}");
}

/// A closed worker shows as closed; a rebuild that fails twice leaves the half
/// closed until the next attach and says compaction is off (design 4.6); the
/// closing is one `remote_half_closed` audit event, not one per try.
#[test]
fn status_says_closed_then_compaction_off_after_two_failed_rebuilds() {
    let w = world("i-closed", 0);
    let events = Arc::new(Recorder::default());
    let fails = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let made = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let m = Arc::clone(&made);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.events = events.clone();
    req.half_hooks.rebuild_fails = Some(Arc::clone(&fails));
    req.half_hooks.wrap = Some(Arc::new(move |inner| {
        let first = m.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        Arc::new(StatsHalf {
            inner,
            kinds_closed: first,
            stats: RemoteStats::default(),
        })
    }));
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let s = status_until(&a, "compaction off", |s| {
        s.remote_gc.compaction_off_until_reattach
    });
    let g = s.remote_gc;
    assert!(g.closed && g.kinds_closed, "{g:?}");
    assert!(!g.heads_closed && !g.commit_reads_closed, "{g:?}");
    let closed: Vec<_> = events
        .lines()
        .into_iter()
        .filter(|(n, _)| n == "remote_half_closed")
        .collect();
    assert_eq!(closed.len(), 1, "one event per closing: {closed:?}");
    assert_eq!(closed[0].1["why"], "kinds");
    // The half stays closed: no third try.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        made.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no rebuild built a half"
    );
    // Review m16ifix NIT: the second failure wrote its own event, once. There
    // is no "on again" line: the half stays off until the next attach.
    let off: Vec<_> = events
        .lines()
        .into_iter()
        .filter(|(n, _)| n == "remote_compaction_off")
        .collect();
    assert_eq!(off.len(), 1, "one event for the second failure: {off:?}");
    assert_eq!(off[0].1["until"], "the next attach");
}

/// Fable kfix SHOULD 10 (m16ifix S5 at the driver): the half the driver offers
/// has a worker that is already gone when it is adopted (its kind reader is
/// closed). The adoption retires the old half, but `closed` is not cleared
/// for a half that is not whole: only the rebuild after it, whose half is
/// whole, clears it, once.
#[test]
fn closed_is_not_cleared_by_the_adoption_of_a_half_with_a_gone_worker() {
    let w = world("i-gone-offered", 0);
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let made = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let steps: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let (m, rec) = (Arc::clone(&made), Arc::clone(&steps));
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.rebuild = Some(Arc::clone(&flag));
    req.half_hooks.trace = Some(Arc::new(move |step, _| lock(&rec).push(step)));
    req.half_hooks.wrap = Some(Arc::new(move |inner| {
        // The second half built (the first rebuild's) is dead on arrival.
        let dead = m.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1;
        Arc::new(StatsHalf {
            inner,
            kinds_closed: dead,
            stats: RemoteStats::default(),
        })
    }));
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    let cleared = || {
        lock(&steps)
            .iter()
            .filter(|s| **s == "closed_cleared")
            .count()
    };
    // How often the dead-half window was seen: the assert in it must have run.
    let mut seen_dead = 0u32;
    while cleared() == 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(120),
            "closed was never cleared"
        );
        // While the dead half stands (built, not yet replaced) the figure
        // says closed: the adoption cleared nothing.
        if made.load(std::sync::atomic::Ordering::SeqCst) == 2 && cleared() == 0 {
            seen_dead += 1;
            assert!(
                remote_gc_of(&a).closed,
                "closed was cleared by the adoption of the half with a gone worker"
            );
        }
        if half.offer_pending() {
            a.stack
                .engine
                .commit_now(true)
                .expect("a cut steps the collector");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        seen_dead > 0,
        "the window of the dead half standing was never seen: the closed assert did not run"
    );
    assert_eq!(
        made.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "the dead half was replaced by a third one before closed cleared"
    );
    assert_eq!(cleared(), 1, "closed cleared once, at the whole half");
    let s = status_until(&a, "the half is open again", |s| !s.remote_gc.closed);
    assert!(!s.remote_gc.kinds_closed, "{s:?}");
}

/// A rebuild that works clears `closed` and writes no second event.
#[test]
fn status_closed_clears_after_a_good_rebuild() {
    let w = world("i-reopen", 0);
    let events = Arc::new(Recorder::default());
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut req = request(&w, LeaseMode::Reclaim);
    req.events = events.clone();
    req.half_hooks.rebuild = Some(Arc::clone(&flag));
    let a = attach_backend(req).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let first = half.confirmed_at().expect("adopted");
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    // Offered and not yet adopted: the closed flag stands until the swap (the
    // workers `status` reports are still the old half's).
    while !half.offer_pending() {
        assert!(t0.elapsed() < Duration::from_secs(60), "never offered");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        remote_gc_of(&a).closed,
        "closed was cleared at the offer, not at the adoption"
    );
    while half.confirmed_at() == Some(first) {
        assert!(t0.elapsed() < Duration::from_secs(60), "never swapped");
        if half.offer_pending() {
            a.stack
                .engine
                .commit_now(true)
                .expect("a cut steps the collector");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Cleared by the driver's next poll after the swap, not at the offer.
    let s = status_until(&a, "the half is open again", |s| !s.remote_gc.closed);
    assert!(!s.remote_gc.compaction_off_until_reattach, "{s:?}");
    // Review m16i S9 (comment corrected, m16ifix S7): the closure here came
    // from the forced-rebuild flag, so the real commit memo's counter was never
    // non-zero and this does not show it starts at zero. It shows only that
    // several polls later, with the collector stepped, the new half is still
    // the standing one and nothing closed it again.
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_secs(4) {
        a.stack
            .engine
            .commit_now(true)
            .expect("a cut steps the collector");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(!half.offer_pending(), "a counter outlived its half");
    let g = remote_gc_of(&a);
    assert!(
        !g.closed && !g.heads_closed && !g.commit_reads_closed && !g.kinds_closed,
        "{g:?}"
    );
    let names: Vec<String> = events.lines().into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        names.iter().filter(|n| *n == "remote_half_closed").count(),
        1,
        "{names:?}"
    );
    assert_eq!(
        names.iter().filter(|n| *n == "remote_half_armed").count(),
        1,
        "armed once per tenure: {names:?}"
    );
}

/// Review m16ifix S5: the adoption of an offered half clears `closed` only when
/// no failed rebuild stands and no worker of the standing half is gone. (The
/// sequence is not reachable end to end: a rebuild runs only with no offer
/// pending and its success resets the count, so the rule is pinned at the
/// predicate the driver's retirement branch asks.)
#[test]
fn an_adoption_clears_closed_only_over_a_whole_half() {
    assert!(may_clear_closed(0, None), "whole: cleared");
    assert!(!may_clear_closed(1, None), "a failed rebuild stands");
    assert!(!may_clear_closed(2, None), "compaction is off");
    for why in ["kinds", "reaper", "heads", "commit_reads"] {
        assert!(!may_clear_closed(0, Some(why)), "{why} is gone");
    }
}

/// Collects the event lines the driver writes.
#[derive(Default)]
struct Recorder(Mutex<Vec<(String, serde_json::Value)>>);

impl Recorder {
    fn lines(&self) -> Vec<(String, serde_json::Value)> {
        lock(&self.0).clone()
    }
}

impl EventSink for Recorder {
    fn event(&self, name: &str, fields: serde_json::Value) {
        lock(&self.0).push((name.to_owned(), fields));
    }
}

/// `lease_acquired{mode, epoch}` once the attach holds the lease and
/// `remote_half_armed{epoch}` once the driver armed the half.
#[test]
fn arming_writes_an_audit_event_with_the_epoch() {
    let w = world("i-armed-event", 0);
    let events = Arc::new(Recorder::default());
    let mut req = request(&w, LeaseMode::Reclaim);
    req.events = events.clone();
    let a = attach_backend(req).expect("the attach");
    let _half = wait_armed(&a);
    let armed: Vec<_> = events
        .lines()
        .into_iter()
        .filter(|(n, _)| n == "remote_half_armed")
        .collect();
    assert_eq!(armed.len(), 1, "{armed:?}");
    assert_eq!(armed[0].1["epoch"], a.lease_epoch);
    let acquired: Vec<_> = events
        .lines()
        .into_iter()
        .filter(|(n, _)| n == "lease_acquired")
        .collect();
    assert_eq!(acquired.len(), 1, "{acquired:?}");
    assert_eq!(acquired[0].1["epoch"], a.lease_epoch);
    assert_eq!(acquired[0].1["mode"], "reclaim");
    // Review m16ifix NIT: and the end of the attach is in the log, once.
    let done: Vec<_> = events
        .lines()
        .into_iter()
        .filter(|(n, _)| n == "attach_completed")
        .collect();
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].1["epoch"], a.lease_epoch);
}

/// M17 c19: the armed half's figure for a run or pack is the call span of the
/// data client this attach built, for that size, plus the lease's allowance.
#[test]
fn the_half_waits_the_upload_span_of_the_built_client() {
    let w = world("c19-span", 0);
    // Read before the attach takes the volume lock.
    let skew = request(&w, LeaseMode::Reclaim).lease.config.skew_allowance;
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let cfg = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .data()
        .asynch()
        .config()
        .clone();
    let big = 1u64 << 30;
    let want = lunix_s3::call_span(&cfg, big) + skew;
    assert!(
        want > crate::config::GC_REMOTE_GRACE_FLOOR * 4,
        "state exists: {want:?}"
    );
    use lunix_gc::remote::ports::RemoteHalf as _;
    assert_eq!(half.upload_floor(big), want);
}

/// A scan on request, failing the test instead of hanging it when the driver
/// never answers.
fn scan_on_request(sh: &Arc<RemoteShared>) -> Result<lunix_iface::ctl::ScanSummary, ScanAsk> {
    let (tx, rx) = std::sync::mpsc::channel();
    let desk = Arc::clone(sh.scan_desk());
    std::thread::spawn(move || {
        let _ = tx.send(desk.ask());
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("the driver answered the request for a scan")
}

/// Fable E4: the listed index runs with no local file are counted after each
/// scan, and a requested scan answers what it found.
#[test]
fn status_counts_listed_runs_with_no_local_file() {
    let w = world("i-runs", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let before = scan_on_request(&sh).expect("a scan on request");
    assert!(before.complete, "{before:?}");
    let base = remote_gc_of(&a)
        .runs_without_local_file
        .expect("a scan of a whole index counted the runs");
    // A run in the bucket that this host never had.
    let data = a.stack.remote.as_ref().expect("remote").data().clone();
    let key = data
        .volume_key(&lunix_format::paths::index_run(
            ObjId::new(1, 777_001).expect("an id"),
        ))
        .expect("the key");
    data.put_plain(&key, vec![7u8; 64].into(), lunix_s3::Lane::Bulk)
        .expect("a stray run");
    let after = scan_on_request(&sh).expect("a second scan");
    assert_eq!(after.runs, before.runs + 1, "the scan lists the stray run");
    assert_eq!(
        remote_gc_of(&a).runs_without_local_file,
        Some(base + 1),
        "the stray run has no local file"
    );
    assert!(sh.pre_release(Duration::from_secs(20)), "the stop is idle");
    assert_eq!(
        scan_on_request(&sh),
        Err(ScanAsk::Closed),
        "no scan after the driver ended"
    );
}

/// The evictor's state is in the status.
#[test]
fn status_says_whether_the_evictor_runs() {
    let w = world("i-evictor", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let s = backend_status(&a.stack).expect("status");
    assert_eq!(
        s.eviction,
        lunix_iface::ctl::EvictionStatus::Running,
        "{s:?}"
    );
    assert!(a.stack.remote.as_ref().expect("remote").evictor().is_some());
}

// ------------------------------------------------ ifix: the review m16i

use crate::bucket::BackendFactory;
use lunix_iface::gc::{DeleteFence, DeleteReport, RemoteDeleter};
use lunix_iface::sync::FenceState;
use lunix_sync::reap::evidence::KEEP;

/// `count` evidence objects of the volume's bucket (names only: the scan
/// lists them), put before the attach.
fn put_evidence(w: &World, count: usize) {
    let be = w
        .host
        .open(
            "main",
            "s3://test-bucket/vol",
            crate::bucket::BackendKind::Data,
            Arc::clone(&w.clock),
        )
        .expect("a client")
        .for_volume(&w.tv.uuid);
    for pass in 1..=u64::try_from(count).expect("fits") {
        let key = be
            .volume_key(&lunix_format::paths::gc_pass(pass).expect("a pass name"))
            .expect("key");
        be.put_plain(&key, vec![1u8; 16].into(), lunix_s3::Lane::Bulk)
            .expect("an evidence object");
    }
}

/// Every DELETE the bucket's op log holds (a single or a batch), not a view
/// of it.
fn delete_ops(w: &World) -> usize {
    w.bucket
        .ops()
        .iter()
        .filter(|r| matches!(r.kind, OpKind::Delete | OpKind::DeleteBatch))
        .count()
}

/// Waits until the driver traced `step`.
fn wait_traced(seen: &Mutex<Vec<&'static str>>, step: &str) {
    let t0 = Instant::now();
    while !lock(seen).contains(&step) {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the driver never reached {step}: {:?}",
            lock(seen)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A trace hook that records every step and parks the driver at `arm` until
/// the returned sender is used.
fn park_at_arm(
    req: &mut BackendAttach,
) -> (Arc<Mutex<Vec<&'static str>>>, std::sync::mpsc::Sender<()>) {
    let seen: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (rec, rx) = (Arc::clone(&seen), Mutex::new(Some(rx)));
    req.half_hooks.trace = Some(Arc::new(move |step, _| {
        lock(&rec).push(step);
        if step == "arm" {
            let parked = lock(&rx).take();
            if let Some(rx) = parked {
                // A bounded park: a test that fails must not hang the driver.
                let _ = rx.recv_timeout(Duration::from_secs(60));
            }
        }
    }));
    (seen, tx)
}

/// M1 scenario 1 (keys): the evidence prune reaches the reaper only with
/// `gc/<pass:016x>` names. Any other key (another directory, `gc/space/`, a
/// name that is not 16 lower-case hex digits) is refused with the whole batch,
/// before the reaper sees it.
#[test]
fn the_evidence_prune_deletes_only_gc_evidence_names() {
    struct Rec(Mutex<Vec<String>>);
    impl RemoteDeleter for Rec {
        fn delete_batch(
            &self,
            _fence: &DeleteFence,
            keys: &[RemoteKey],
        ) -> lunix_iface::Result<DeleteReport> {
            lock(&self.0).extend(keys.iter().map(|k| k.as_str().to_owned()));
            Ok(DeleteReport::default())
        }
    }
    let inner = Rec(Mutex::default());
    let guard = EvidenceOnly(&inner);
    let fence = DeleteFence {
        epoch: Epoch(1),
        valid_until: Duration::from_secs(3600),
    };
    let key = |s: &str| RemoteKey::new(s).expect("a key");
    let good = [key("gc/0000000000000001"), key("gc/00000000000000ff")];
    guard
        .delete_batch(&fence, &good)
        .expect("evidence names pass");
    assert_eq!(lock(&inner.0).len(), 2, "state exists: the names went on");
    for bad in [
        "segments/0000000000000001",
        "commits/0000000000000001",
        "index/0000000000000001",
        "gc/space/0000000000000001",
        "gc/00000000000000FF",
        "gc/000000000000000g",
        "gc/1",
        "gc/0000000000000001/x",
        "lease",
    ] {
        let before = lock(&inner.0).len();
        let e = guard
            .delete_batch(&fence, &[good[0].clone(), key(bad)])
            .expect_err(bad);
        assert!(matches!(e, Error::Refused { .. }), "{bad}: {e:?}");
        assert_eq!(
            lock(&inner.0).len(),
            before,
            "{bad}: a batch with a foreign key reached the reaper"
        );
    }
}

/// M1 scenario 2 (fence): with the lease latched off `Live` before the prune
/// asks for its fence (a rival's commit seen at the slot), the prune sends no
/// DELETE. The driver parks at `arm`, so the first prune after the arm is the
/// one that runs under the latch; every DELETE of the op log is counted.
#[test]
fn a_fenced_owner_prunes_nothing() {
    let w = world("i-prune-fence", 0);
    put_evidence(&w, KEEP + 8);
    let mut req = request(&w, LeaseMode::Reclaim);
    let (seen, go) = park_at_arm(&mut req);
    let a = attach_backend(req).expect("the attach");
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    wait_traced(&seen, "arm");
    let before = delete_ops(&w);
    sh.authority().note_commit_lost(Epoch(u64::MAX));
    assert_ne!(
        AuthorityState::fence(sh.authority()),
        FenceState::Live,
        "state exists: the lease is fenced"
    );
    go.send(()).expect("the driver is parked");
    wait_traced(&seen, "prune");
    // Several polls of the driver later.
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(
        delete_ops(&w),
        before,
        "a fenced owner sent a DELETE (the op log counts every kind)"
    );
    let listed = w
        .bucket
        .image()
        .objects()
        .filter(|(k, _)| k.contains("/gc/"))
        .count();
    assert!(listed > KEEP, "the evidence is all still there: {listed}");
}

/// M1 (closed): a reaper whose queue is closed (a dead worker, or the stop)
/// is not asked to prune at all: the prune is not even attempted.
#[test]
fn a_closed_reaper_is_not_asked_to_prune() {
    let w = world("i-prune-closed", 0);
    put_evidence(&w, KEEP + 8);
    let mut req = request(&w, LeaseMode::Reclaim);
    let (seen, go) = park_at_arm(&mut req);
    let a = attach_backend(req).expect("the attach");
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    wait_traced(&seen, "arm");
    let before = delete_ops(&w);
    sh.reapers().pop().expect("the real reaper").close_queue();
    go.send(()).expect("the driver is parked");
    let _half = wait_armed(&a);
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(
        !lock(&seen).contains(&"prune"),
        "the prune was attempted over a closed reaper: {:?}",
        lock(&seen)
    );
    assert_eq!(delete_ops(&w), before, "a DELETE went out");
}

/// M1 scenario 3 (stop): the driver is inside the prune's DELETE (held at the
/// bucket) when the detach releases. The stop is not idle, nothing is
/// released and the answer is `left_to_expire`.
#[test]
fn a_held_evidence_delete_leaves_the_lease_to_expire() {
    let w = world("i-prune-held", 0);
    put_evidence(&w, KEEP + 8);
    w.host
        .store()
        .script(OpKind::Delete, "gc/", Calls::Every, Fault::Hold);
    w.host
        .store()
        .script(OpKind::DeleteBatch, "", Calls::Every, Fault::Hold);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.detach.stop_bound = Duration::from_millis(300);
    let a = attach_backend(req).expect("the attach");
    let t0 = Instant::now();
    while !w
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| matches!(h.kind, OpKind::Delete | OpKind::DeleteBatch))
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the prune's DELETE was never parked"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    quiesce_release(&a.stack);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let body = sh.take_outcome().expect("the detach answered");
    let DetachBody::LeftToExpire { reason, .. } = body else {
        panic!("{body:?}")
    };
    assert!(reason.contains("did not stop idle"), "{reason}");
    assert!(
        !lease_released(&a.stack),
        "a release went out with the prune's DELETE on the wire"
    );
    w.host.store().release_all();
}

/// Review m16ifix D2: a coordinator held across the whole stop (a long commit or
/// compaction) costs the drain its capped wait, not the stop's bound: the stop
/// still answers idle, with time left for the joins and the drop proof. With
/// the drain waiting for `rest()` it would use the whole bound and answer
/// `NotIdle` (nothing released).
#[test]
fn a_held_coordinator_costs_the_stop_only_the_drain_cap() {
    let w = world("h-held-coordinator", 0);
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let half = wait_armed(&a);
    wait_adopted(&a, &half);
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let bound = Duration::from_secs(8);
    let hold = a.stack.engine.hold_coordinator();
    let t0 = Instant::now();
    let idle = sh.pre_release(bound);
    let took = t0.elapsed();
    drop(hold);
    assert!(
        took >= DRAIN_CAP,
        "state exists: the drain waited for the held coordinator: {took:?}"
    );
    assert!(idle, "the stop was not idle after {took:?}");
    assert!(took < bound, "the stop used its whole bound: {took:?}");
}

/// Review m16i S1: the stop's drain waits for the coordinator a quarter of
/// what is left of the bound, never more than 2 s.
#[test]
fn the_stop_drain_wait_is_a_quarter_of_the_rest_and_capped() {
    assert_eq!(drain_wait(Duration::ZERO), Duration::ZERO);
    assert_eq!(drain_wait(Duration::from_secs(4)), Duration::from_secs(1));
    assert_eq!(drain_wait(Duration::from_secs(8)), Duration::from_secs(2));
    assert_eq!(drain_wait(Duration::from_secs(3_600)), DRAIN_CAP);
}

/// M2: what the daemon has no source for is absent, not zero: the request
/// error count (the RPO age has one, run K: an idle
/// volume has nothing unpublished); and the figures of a
/// volume whose driver never ran are not ones that read healthy. The index is
/// reported from the attach on (here a whole one), with no driver.
#[test]
fn status_has_no_figure_for_what_it_cannot_know() {
    let w = world("i-unknown", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.half_hooks.disabled = true;
    let a = attach_backend(req).expect("the attach");
    let s = backend_status(&a.stack).expect("status");
    assert_eq!(s.rpo_age_ms, Some(0), "{s:?}");
    assert_eq!(s.requests.errors, None, "{s:?}");
    assert_eq!(
        s.remote_gc.runs_without_local_file, None,
        "no scan counted them yet"
    );
    assert_eq!(
        s.index_state,
        lunix_iface::ctl::IndexState::Complete,
        "the attach published the index's mode (no driver ran)"
    );
    assert_eq!(s.lease.state, "held");
}

/// `lease_acquired` is written at P2, not at the end of the attach: an attach
/// that took the lease (and consumed an epoch) and then failed is in the log.
/// The attach is cancelled the moment the line is written.
#[test]
fn a_failed_attach_still_logs_the_lease_it_took() {
    struct CancelOnLease {
        lines: Mutex<Vec<String>>,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    }
    impl EventSink for CancelOnLease {
        fn event(&self, name: &str, _fields: serde_json::Value) {
            lock(&self.lines).push(name.to_owned());
            if name == "lease_acquired" {
                self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
    let w = world("i-lease-line", 0);
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sink = Arc::new(CancelOnLease {
        lines: Mutex::default(),
        cancel: Arc::clone(&cancel),
    });
    let mut req = request(&w, LeaseMode::Reclaim);
    req.events = sink.clone();
    req.half_hooks.disabled = true;
    let flag = Arc::clone(&cancel);
    req.cancel = Arc::new(move || flag.load(std::sync::atomic::Ordering::SeqCst));
    attach_backend(req).expect_err("the attach is cancelled after the lease was taken");
    let lines = lock(&sink.lines).clone();
    assert_eq!(
        lines.iter().filter(|n| *n == "lease_acquired").count(),
        1,
        "the lease and its epoch are in the log: {lines:?}"
    );
    // Review m16ifix NIT: the failure after it is too, and no completion.
    assert_eq!(
        lines.iter().filter(|n| *n == "attach_failed").count(),
        1,
        "the end of the failed attach is in the log: {lines:?}"
    );
    assert!(!lines.iter().any(|n| n == "attach_completed"), "{lines:?}");
    // Kfix SHOULD 9: the end follows the lease line (attach reads `auth` for
    // the end line; `lease_acquired` is written where `auth` is set, and the
    // sink cannot fail, so the order below is the order of those two sites).
    let at = |name: &str| {
        lines
            .iter()
            .position(|n| n == name)
            .expect("the line exists")
    };
    assert!(at("lease_acquired") < at("attach_failed"), "{lines:?}");
}

/// Kfix3 SHOULD 1: a renewer that fails to start (a second start is `Busy`)
/// after the lease was taken ends the attach with the lease line, then the
/// failure line; the teardown stops the renewer and releases nothing (a failed
/// attach never releases: the lease expires).
#[test]
fn a_failing_renewer_start_logs_the_lease_then_the_failure_and_releases_nothing() {
    struct Lines(Mutex<Vec<String>>);
    impl EventSink for Lines {
        fn event(&self, name: &str, _fields: serde_json::Value) {
            lock(&self.0).push(name.to_owned());
        }
    }
    let w = world("i-renewer-fails", 0);
    let sink = Arc::new(Lines(Mutex::default()));
    let mut req = request(&w, LeaseMode::Reclaim);
    req.events = sink.clone();
    req.half_hooks.disabled = true;
    req.half_hooks.renewer_taken = true;
    attach_backend(req).expect_err("the second renewer start fails");
    let lines = lock(&sink.0).clone();
    let pos = |name: &str| lines.iter().position(|n| n == name);
    let (acquired, failed) = (pos("lease_acquired"), pos("attach_failed"));
    assert!(
        acquired.is_some() && failed.is_some() && acquired < failed,
        "{lines:?}"
    );
    assert!(!lines.iter().any(|n| n == "attach_completed"), "{lines:?}");
    assert!(
        !super::super::attach::tests::lease_now(&w).released,
        "a failed attach released the lease"
    );
}

/// Kfix NIT (the carry of m16ifix S8): `attach_failed.why` is free text in the
/// audit log. The reads fail with a provider-style 403 body that echoes the
/// three sentinels the moment the lease line is written, so the attach fails
/// after `lease_acquired`; the line that ends it, and the error the caller
/// gets, carry none of them.
#[test]
fn attach_failed_why_carries_no_credential_from_a_failing_read() {
    use crate::bucket::redact::{assert_clean, SENTINELS};
    struct FailReads {
        lines: Mutex<Vec<(String, serde_json::Value)>>,
        leak: Arc<crate::testsupport::ListLeak>,
    }
    impl EventSink for FailReads {
        fn event(&self, name: &str, fields: serde_json::Value) {
            lock(&self.lines).push((name.to_owned(), fields));
            if name == "lease_acquired" {
                self.leak.set_gets(true);
            }
        }
    }
    let body = format!(
        "<Error><Code>InvalidAccessKeyId</Code><AWSAccessKeyId>{}</AWSAccessKeyId>\
         <Message>{} {}</Message></Error>",
        SENTINELS[0].1, SENTINELS[1].1, SENTINELS[2].1
    );
    let w = world("i-failed-why", 0);
    let (host, leak) = w.host.clone().with_list_leak(&body);
    let sink = Arc::new(FailReads {
        lines: Mutex::default(),
        leak: Arc::clone(&leak),
    });
    let mut req = request(&w, LeaseMode::Reclaim);
    req.factory = Arc::new(host);
    req.events = sink.clone();
    req.half_hooks.disabled = true;
    let e = attach_backend(req).expect_err("a read fails after the lease was taken");
    leak.set_gets(false);
    assert!(
        leak.hits() > 0,
        "state exists: the leaking read was reached"
    );
    let lines = lock(&sink.lines).clone();
    let failed = lines
        .iter()
        .find(|(n, _)| n == "attach_failed")
        .expect("the failed attach has its end line");
    let why = failed.1["why"].as_str().expect("a why");
    assert!(!why.is_empty(), "{failed:?}");
    for (what, text) in [
        ("attach_failed.why", why.to_owned()),
        ("the error", format!("{e:?}")),
    ] {
        assert_eq!(assert_clean(&text), Ok(()), "a credential in {what}");
        for (var, needle) in SENTINELS {
            assert!(!text.contains(needle), "{var} in {what}");
        }
    }
}

/// Review m16i NIT: a scan stamp that cannot be written does not make every
/// poll scan again: the instant is kept in memory for the tenure.
#[test]
fn an_unwritable_scan_stamp_does_not_scan_at_every_poll() {
    let w = world("i-stamp", 0);
    // `store` creates `remote-scan.tmp`: a directory there makes it fail.
    std::fs::create_dir_all(w.tv.voldir.join("state/gc/remote-scan.tmp")).expect("a blocker");
    let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
    let _half = wait_armed(&a);
    let lists = || w.host.store().calls(OpKind::List, "/commits");
    let base = lists();
    assert!(base > 0, "state exists: the tenure scanned");
    std::thread::sleep(Duration::from_millis(3_500));
    assert_eq!(
        lists(),
        base,
        "a scan every poll: the stamp that could not be written is forgotten"
    );
    // Review m16ifix NIT: the scan is known in memory, so the status has its
    // age, not "no scan yet".
    let t0 = Instant::now();
    while remote_gc_of(&a).scan_age_ms.is_none() {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no scan age with an unwritable stamp"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Counts the warnings that say the `commits/` listing was incomplete.
struct IncompleteWarns(Arc<std::sync::atomic::AtomicUsize>);

struct MessageHas(bool);

impl tracing::field::Visit for MessageHas {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        if f.name() == "message" && format!("{v:?}").contains("commits/ listing is incomplete") {
            self.0 = true;
        }
    }
}

impl tracing::Subscriber for IncompleteWarns {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        let mut seen = MessageHas(false);
        e.record(&mut seen);
        if seen.0 {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Every applied DELETE of a key of `kind` on the bucket (a single or a batch).
fn applied_deletes(w: &World, kind: crate::testsupport::KeyKind) -> usize {
    w.bucket
        .ops()
        .iter()
        .filter(|r| r.applied)
        .map(|r| match r.kind {
            OpKind::Delete => usize::from(crate::testsupport::KeyKind::of(&r.key) == kind),
            OpKind::DeleteBatch => r
                .applied_keys
                .iter()
                .filter(|k| crate::testsupport::KeyKind::of(k) == kind)
                .count(),
            _ => 0,
        })
        .sum()
}

/// Liveness of the commit GC in a tenure (run gcdel): a backend volume whose
/// older commits fall below the window and floors has them deleted from the
/// bucket by the passes of the tenure, next to the segments the overwrites
/// left dead. The "commits/ listing is incomplete" warning is allowed only for
/// marks that began before the half was adopted (the first scan runs at arm).
#[test]
fn commit_gc_deletes_commits_in_a_tenure() {
    use lunix_iface::gc::GcControl;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::testsupport::KeyKind;

    const CHUNK: u64 = 16 << 10;
    let pumped = |clock: &lunix_iface::clock::ManualClock, f: &mut dyn FnMut()| {
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    clock.advance(Duration::from_millis(500));
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
            // Released on a panic too, so the scope can end.
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _guard = Stop(&stop);
            f();
        });
    };
    let clock = Arc::new(lunix_iface::clock::ManualClock::new(lunix_format::TimeMs(
        1_000_000,
    )));
    let mut world_slot = None;
    pumped(&clock, &mut || {
        world_slot = Some(super::super::attach::tests::world_data_on(
            "gcdel-commits",
            Some(clock.clone()),
        ));
    });
    let w = world_slot.expect("the world");
    // One retained FULL: every older commit is below the floors.
    let probe = probe_volume(&w.tv.voldir, &w.tv.credential()).expect("probe");
    let meta = probe.unlocked.crypto().meta().clone();
    let store =
        lunix_store::LocalVolume::open(&w.tv.voldir, meta, lunix_store::StoreOptions::default())
            .expect("the volume opens");
    let mut json = store.volume_json().expect("volume.json");
    json.retain_last = 1;
    store
        .store_volume_json(&json)
        .expect("volume.json is stored");
    drop(store);

    // (adopted before the pass, warnings of the pass)
    let mut passes: Vec<(bool, usize)> = Vec::new();
    let (mut commits, mut segments) = (0, 0);
    pumped(&clock, &mut || {
        let a = attach_backend(request(&w, LeaseMode::Reclaim)).expect("the attach");
        let half = wait_armed(&a);
        for round in 0..6u64 {
            let mut d = crate::testsupport::Driver::new(&a.stack).expect("driver");
            for c in 0..7u64 {
                let st = d.write(
                    0,
                    c * CHUNK,
                    &crate::testsupport::payload(100 + round * 10 + c, CHUNK as usize),
                    true,
                );
                assert!(st.is_ok(), "write {c}: {st:?}");
            }
            drop(d);
            a.stack.engine.commit_now(true).expect("cut");
        }
        let want = a.stack.engine.tip_view().commit_seq;
        let t0 = Instant::now();
        while a
            .stack
            .remote
            .as_ref()
            .expect("remote")
            .publish_status()
            .and_then(|s| s.authority_tip)
            .is_none_or(|t| t < want)
        {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the cuts did not reach the bucket"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let t0 = Instant::now();
        loop {
            let adopted = half.is_adopted();
            let n = Arc::new(AtomicUsize::new(0));
            tracing::subscriber::with_default(IncompleteWarns(Arc::clone(&n)), || {
                GcControl::run_pass(&*a.stack.engine, false).expect("a pass");
            });
            passes.push((adopted, n.load(Ordering::SeqCst)));
            commits = applied_deletes(&w, KeyKind::Commits);
            segments = applied_deletes(&w, KeyKind::Segments);
            if commits > 0 && segments > 0 {
                // Passes after the deletes: the listing stays complete.
                for _ in 0..4 {
                    let n = Arc::new(AtomicUsize::new(0));
                    tracing::subscriber::with_default(IncompleteWarns(Arc::clone(&n)), || {
                        GcControl::run_pass(&*a.stack.engine, false).expect("a pass");
                    });
                    passes.push((half.is_adopted(), n.load(Ordering::SeqCst)));
                }
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(120),
                "no commit delete in the tenure (commits {commits}, segments {segments}): {passes:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    assert!(commits > 0, "state exists: a commits/ DELETE");
    assert!(segments > 0, "state exists: a segments/ DELETE");
    let adopted: Vec<_> = passes.iter().filter(|(a, _)| *a).collect();
    assert!(
        adopted.len() > 1,
        "state exists: passes after the adoption: {passes:?}"
    );
    // The mark of the first pass after the adoption may have started before
    // it; every later one began after.
    for (_, warns) in adopted.iter().skip(1) {
        assert_eq!(
            *warns, 0,
            "an incomplete listing after the adoption: {passes:?}"
        );
    }
}

/// Final review S1: the stop joins the step helper of the driver, so the
/// volume's `LOCK` is free as soon as `Detached` is answered (carry 52). The
/// LIST is held at the stop and ends a moment later, inside the stop's bound.
#[test]
fn a_detach_joins_the_step_helper_so_the_lock_is_free_at_once() {
    let w = world("h-join-helper", 0);
    let mut req = request(&w, LeaseMode::Reclaim);
    req.detach.stop_bound = Duration::from_secs(20);
    w.host
        .store()
        .script(OpKind::List, "segments", Calls::Every, Fault::Hold);
    let a = attach_backend(req).expect("the attach");
    let t0 = Instant::now();
    while !w
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::List && h.key.contains("segments"))
    {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the inventory's LIST was never held"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let host = w.host.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        host.store().release_all();
        host.store().clear();
    });
    let t1 = Instant::now();
    quiesce_release(&a.stack);
    let waited = t1.elapsed();
    releaser.join().expect("the releaser");
    assert!(
        waited >= Duration::from_millis(1000),
        "the stop waited for the helper: {waited:?}"
    );
    let sh = a.stack.remote.as_ref().expect("remote").shared();
    let body = sh.take_outcome().expect("the detach answered");
    assert_stopped_idle_but_unarmed(&sh, &body, "step helper");
    drop(a);
    probe_volume(&w.tv.voldir, &w.tv.credential())
        .unwrap_or_else(|e| panic!("LOCK is held after the detach answered: {e}"));
}

/// The file system of a volume, with a look at the bucket's op log at the one
/// moment `mark_backend_tenure` makes the record durable (the rename onto
/// `state/gc/tenure`): the count of DELETE requests the bucket had seen then.
#[derive(Debug)]
struct TenureFs {
    bucket: Arc<lunix_s3fault::Bucket>,
    /// The DELETE requests in the log at each rename onto the record.
    at_record: Mutex<Vec<usize>>,
}

impl TenureFs {
    fn deletes(&self) -> usize {
        self.bucket
            .ops()
            .iter()
            .filter(|r| matches!(r.kind, OpKind::Delete | OpKind::DeleteBatch))
            .count()
    }
}

impl lunix_store::FsOps for TenureFs {
    fn fdatasync(&self, file: &std::fs::File) -> std::io::Result<()> {
        lunix_store::RealFs.fdatasync(file)
    }

    fn rename(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
        noreplace: bool,
    ) -> std::io::Result<()> {
        if to.ends_with("state/gc/tenure") {
            let n = self.deletes();
            self.at_record.lock().expect("at_record").push(n);
        }
        lunix_store::RealFs.rename(from, to, noreplace)
    }

    fn fsync_dir(&self, dir: &std::path::Path) -> std::io::Result<()> {
        lunix_store::RealFs.fsync_dir(dir)
    }

    fn unlink(&self, path: &std::path::Path) -> std::io::Result<()> {
        lunix_store::RealFs.unlink(path)
    }
}

/// R1: the backend tenure is recorded before the bucket sees the first DELETE
/// of the tenure. The store's file system samples the bucket's op log at the
/// moment the record becomes durable (inside `mark_backend_tenure`); the count
/// of DELETEs then is the count before the attach, and the passes that follow
/// do delete. Mutation: `remote_record_tenure` does nothing (no record: the
/// sample is never taken).
#[test]
fn the_tenure_is_recorded_before_the_first_bucket_delete() {
    use lunix_iface::gc::GcControl;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::testsupport::KeyKind;

    const CHUNK: u64 = 16 << 10;
    let clock = Arc::new(lunix_iface::clock::ManualClock::new(lunix_format::TimeMs(
        1_000_000,
    )));
    let stop = AtomicBool::new(false);
    let mut seen: Option<(usize, usize, usize)> = None;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                clock.advance(Duration::from_millis(500));
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        // Released on a panic too, so the scope can end.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _guard = Stop(&stop);
        let w = super::super::attach::tests::world_data_on("r1-tenure", Some(clock.clone()));
        let fs = Arc::new(TenureFs {
            bucket: Arc::clone(w.bucket.bucket()),
            at_record: Mutex::new(Vec::new()),
        });
        let before = fs.deletes();
        let mut req = request(&w, LeaseMode::Reclaim);
        req.open.store_fs = Some(fs.clone());
        let a = attach_backend(req).expect("the attach");
        let _half = wait_armed(&a);
        let t0 = Instant::now();
        let mut round = 0u64;
        while applied_deletes(&w, KeyKind::Segments) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(120),
                "no segment DELETE in the tenure"
            );
            let mut d = crate::testsupport::Driver::new(&a.stack).expect("driver");
            for c in 0..7u64 {
                let st = d.write(
                    0,
                    c * CHUNK,
                    &crate::testsupport::payload(200 + round * 10 + c, CHUNK as usize),
                    true,
                );
                assert!(st.is_ok(), "write {c}: {st:?}");
            }
            drop(d);
            round += 1;
            a.stack.engine.commit_now(true).expect("cut");
            GcControl::run_pass(&*a.stack.engine, false).expect("a pass");
        }
        let samples = fs.at_record.lock().expect("at_record").clone();
        assert_eq!(samples.len(), 1, "the record was made once: {samples:?}");
        seen = Some((before, samples[0], fs.deletes()));
    });
    let (before, at_record, after) = seen.expect("the tenure ran");
    assert_eq!(
        at_record, before,
        "no DELETE reached the bucket before the tenure record"
    );
    assert!(after > at_record, "DELETEs followed the record");
}
