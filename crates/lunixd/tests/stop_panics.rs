//! M17 B: the panic path of every stop step.
//!
//! A panic in any step of a detach or a quiesce (the engine's final cut, the
//! driver, the readahead, the warmer, the reaper, the evictor, the
//! publisher's stop, the tier's stop) must end with the call returned, the
//! answer delivered (a detach), nothing released over a stop that did not
//! prove itself idle, and the volume's `LOCK` free once the stack is dropped:
//! never a call that does not come back, never a slot left `Detaching`.
//!
//! The real attach starts the real driver; a panic is injected at one point
//! (`RemoteShared::inject_stop_panic`), and a stop of a stage the stack did
//! not register gets a stand-in so every stage is exercised.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stop_panics
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::block::BlockEngine;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::stack::{
    AddRequest, DetachMode, LeaseMode, RemoteEngine, StackLiveSet, StepEnd, StopPoint, StopStage,
    VolumeStack,
};
use lunixd::testsupport::{
    close, wait_unlocked, AssumeAuthority, Driver, HostBucket, HostId, Scratch, TestBucket,
    TestVolume, VolumeBuilder,
};
use wire_k::{attach_tuned, Oracle, URL};

/// The detach of `wire_k`, after the driver armed the half: a detach before
/// that leaves the lease to expire (C1).
fn detach_release(a: lunixd::stack::BackendAttached) -> lunix_iface::ctl::DetachBody {
    lunixd::testsupport::wait_driver_armed(&a);
    wire_k::detach_release(a)
}

const SIZE: u64 = 4 << 20;
const CS: u32 = 16 << 10;
/// What a stop with an injected panic may take: far above the real figure
/// (milliseconds), far below a hang.
const RETURNS_WITHIN: Duration = Duration::from_secs(60);

struct W {
    _scratch: Scratch,
    _bucket: TestBucket,
    host: HostBucket,
    clock: Arc<dyn Clock>,
    tv: TestVolume,
    oracle: Oracle,
}

fn write_some(stack: &VolumeStack, oracle: &mut Oracle, n: usize) {
    let mut d = Driver::new(stack).expect("driver");
    for _ in 0..n {
        oracle.write(&mut d, true);
    }
    let st = d.flush(0);
    assert!(st.is_ok(), "flush: {st:?}");
}

/// A volume with a backend whose first tenure ended clean.
fn world(tag: &str, seed: u64) -> W {
    let scratch = Scratch::new(tag);
    let bucket = TestBucket::new();
    let host = bucket.host(HostId(0)).with_config(|c| {
        c.call_cap = Duration::from_secs(1);
        c.min_rate = 1 << 40;
    });
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let tv = VolumeBuilder::new(scratch.path().join("a"))
        .mode(CryptoMode::Integrity)
        .chunk_size(CS)
        .size_bytes(SIZE)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    let mut oracle = Oracle::new(SIZE, CS, seed);
    write_some(&stack, &mut oracle, 20);
    stack.engine.commit_now(true).expect("a cut before the add");
    let lease = host
        .lease_deps(
            "main",
            URL,
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    let req = AddRequest::new(
        AddConfig::new("main", URL, 1 << 20),
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add");
    close(stack).expect("the local detach");
    let a = attach_tuned(&tv, &tv, &host, &clock, LeaseMode::Reclaim, |_| {});
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    W {
        _scratch: scratch,
        _bucket: bucket,
        host,
        clock,
        tv,
        oracle,
    }
}

const STAGES: [StopStage; 5] = [
    StopStage::Driver,
    StopStage::Readahead,
    StopStage::Warmer,
    StopStage::Reaper,
    StopStage::Evictor,
];

/// One tenure, one injected panic, one stop in `mode`.
fn run(tag: &str, point: StopPoint, quiesce: bool) -> (Option<DetachBody>, W) {
    let mut w = world(tag, 0x5707);
    let a = attach_tuned(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim, |r| {
        r.gc.grace = Duration::from_secs(15);
    });
    write_some(&a.stack, &mut w.oracle, 6);
    let sh = a.stack.remote.as_ref().expect("a remote half").shared();
    // The detach comes after the arm: before it nothing is released (C1).
    lunixd::testsupport::wait_driver_armed(&a);
    // Every stage has a stop: what the stack did not register gets a stand-in.
    let have = sh.pre_release_stages();
    for stage in STAGES {
        if !have.contains(&stage) {
            sh.add_pre_release_step(stage, Box::new(|_| StepEnd::Idle))
                .expect("the registry is open");
        }
    }
    sh.inject_stop_panic(point);
    sh.set_mode(if quiesce {
        DetachMode::Quiesce
    } else {
        DetachMode::Detach {
            publish_bound: Some(Duration::from_secs(30)),
            release: true,
        }
    });
    let engine = RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh));
    let (tx, rx) = mpsc::channel();
    let t0 = Instant::now();
    let helper = std::thread::spawn(move || {
        let r = engine.quiesce();
        let _ = tx.send(r.is_ok());
    });
    let returned = rx.recv_timeout(RETURNS_WITHIN);
    assert!(
        returned.is_ok(),
        "{point:?}: the stop did not come back within {RETURNS_WITHIN:?}"
    );
    helper
        .join()
        .unwrap_or_else(|_| panic!("{point:?}: the panic left the stop's thread"));
    assert!(
        t0.elapsed() < RETURNS_WITHIN,
        "{point:?}: {:?}",
        t0.elapsed()
    );
    assert_eq!(
        sh.stop_panics_left(),
        0,
        "{point:?}: the injected panic never fired"
    );
    let body = if quiesce { None } else { sh.take_outcome() };
    // A driver whose stop panicked is still running: it ends when asked, and
    // only then does the stack's `LOCK` go.
    sh.cancel_driver();
    drop(sh);
    let voldir = a.stack.voldir.clone();
    drop(a);
    let freed = wait_unlocked(&voldir);
    assert!(
        freed < Duration::from_secs(20),
        "{point:?}: LOCK was free only after {freed:?}"
    );
    (body, w)
}

fn left_to_expire(point: StopPoint) {
    let (body, _w) = run("b-stop-panic-detach", point, false);
    match body.unwrap_or_else(|| panic!("{point:?}: the detach delivered no answer")) {
        DetachBody::LeftToExpire { .. } => {}
        other => panic!("{point:?}: a panicking stop must not release: {other:?}"),
    }
}

fn released_anyway(point: StopPoint) {
    // The cut and the release came before the stop that panicked: the answer
    // is the cut's, and it is delivered.
    let (body, _w) = run("b-stop-panic-post", point, false);
    match body.unwrap_or_else(|| panic!("{point:?}: the detach delivered no answer")) {
        DetachBody::Released { .. } => {}
        other => panic!("{point:?}: {other:?}"),
    }
}

#[test]
fn a_panic_in_the_engines_final_cut_is_left_to_expire() {
    left_to_expire(StopPoint::Engine);
}

#[test]
fn a_panic_in_the_driver_stop_is_left_to_expire() {
    left_to_expire(StopPoint::Stage(StopStage::Driver));
}

#[test]
fn a_panic_in_the_readahead_stop_is_left_to_expire() {
    left_to_expire(StopPoint::Stage(StopStage::Readahead));
}

#[test]
fn a_panic_in_the_warmer_stop_is_left_to_expire() {
    left_to_expire(StopPoint::Stage(StopStage::Warmer));
}

#[test]
fn a_panic_in_the_reaper_stop_is_left_to_expire() {
    left_to_expire(StopPoint::Stage(StopStage::Reaper));
}

#[test]
fn a_panic_in_the_evictor_stop_is_left_to_expire() {
    left_to_expire(StopPoint::Stage(StopStage::Evictor));
}

#[test]
fn a_panic_in_the_publishers_stop_still_answers_released() {
    released_anyway(StopPoint::Publisher);
}

#[test]
fn a_panic_in_the_tiers_stop_still_answers_released() {
    released_anyway(StopPoint::Tier);
}

/// The SIGTERM path: the quiesce comes back whatever panics, and the volume's
/// `LOCK` is free afterwards.
fn quiesce_returns(point: StopPoint) {
    let (body, _w) = run("b-stop-panic-quiesce", point, true);
    assert!(body.is_none(), "a quiesce answers nothing");
}

#[test]
fn a_quiesce_comes_back_after_a_panic_in_the_engine() {
    quiesce_returns(StopPoint::Engine);
}

#[test]
fn a_quiesce_comes_back_after_a_panic_in_a_stage() {
    for stage in STAGES {
        quiesce_returns(StopPoint::Stage(stage));
    }
}

#[test]
fn a_quiesce_comes_back_after_a_panic_in_the_publisher_or_the_tier() {
    quiesce_returns(StopPoint::Publisher);
    quiesce_returns(StopPoint::Tier);
}
