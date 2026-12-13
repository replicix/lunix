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

use super::super::attach::tests::{request, world, World};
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

fn wait_armed(a: &BackendAttached) -> Arc<lunix_sync::reap::switch::SwitchHalf> {
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    let t0 = Instant::now();
    while !half.is_armed() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the half was never armed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    half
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
        // (C10), whose first act is `ports`, where the swap is made.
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
