//! M17 B: the stop's budgets.
//!
//! A table of the bounds (`pre_release_bound`, `quiesce_drain_bound`,
//! `tier_stop_share`, `DetachSettings::check_quiesce_budget`), the same check
//! at config load and at a backend attach (a backend volume needs no
//! `backend.<id>` key in the daemon's configuration), and a stop with a full
//! repair queue (repairs not due, and repairs due against a held bucket call),
//! which ends within its bound in both modes.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stop_budgets
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::{CryptoMode, ObjId};
use lunix_gc::remote::ports::{CollectorCounts, Gen, RemoteHalf, RepairAnswer};
use lunix_gc::ObjectRef;
use lunix_iface::block::BlockEngine;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::config::{DaemonConfig, POST_JOINS, QUIESCE_COMMIT, QUIESCE_SLACK};
use lunixd::stack::{
    attach_backend, pre_release_bound, quiesce_drain_bound, tier_stop_share, AddRequest,
    AttachBackendError, DetachMode, DetachSettings, LeaseMode, RemoteEngine, StackLiveSet,
};
use lunixd::testsupport::{
    close, wait_unlocked, AssumeAuthority, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
};
use wire_k::{attach_request, attach_tuned, detach_release, Oracle, URL};

const SIZE: u64 = 4 << 20;
const CS: u32 = 16 << 10;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn settings(stop: u64, quiesce: u64, publish: u64, join: u64) -> DetachSettings {
    DetachSettings {
        stop_bound: secs(stop),
        quiesce_timeout: secs(quiesce),
        quiesce_publish: secs(publish),
        stop_join: secs(join),
        ..DetachSettings::default()
    }
}

// ------------------------------------------------------------- the table

/// The remote stop of a quiesce has what the watchdog leaves after the final
/// commit's reserve, the publish drain, every join of `post` and the slack.
#[test]
fn the_commit_reserve_is_taken_off_the_remote_stops_bound() {
    // 30 - 5 (the commit reserve) - 5 (drain) - 4 * 2 (joins) - 2 (slack).
    let s = settings(100, 30, 5, 2);
    assert_eq!(QUIESCE_COMMIT, secs(5));
    assert_eq!(QUIESCE_SLACK, secs(2));
    assert_eq!(pre_release_bound(DetachMode::Quiesce, &s), secs(10));
    // Without a drain the 5 s of it go to the stop.
    assert_eq!(
        pre_release_bound(DetachMode::Quiesce, &settings(100, 30, 0, 2)),
        secs(15)
    );
    // Never above the stop bound; a used-up budget leaves nothing.
    assert_eq!(
        pre_release_bound(DetachMode::Quiesce, &settings(3, 30, 5, 2)),
        secs(3)
    );
    assert_eq!(
        pre_release_bound(DetachMode::Quiesce, &settings(100, 15, 5, 2)),
        Duration::ZERO
    );
    // The stages sum below the watchdog by the slack.
    let sum = pre_release_bound(DetachMode::Quiesce, &s)
        + QUIESCE_COMMIT
        + s.quiesce_publish
        + s.stop_join * POST_JOINS;
    assert_eq!(sum + QUIESCE_SLACK, s.quiesce_timeout);
}

/// The publish drain gets what is left after the time the quiesce already
/// used, the joins that follow it and the slack, never more than
/// `quiesce_publish`.
#[test]
fn the_publish_drain_never_outruns_the_watchdog() {
    // 30 s watchdog, 4 joins of 2 s, 2 s slack: 20 s left at the start.
    let s = settings(100, 30, 10, 2);
    assert_eq!(quiesce_drain_bound(&s, Duration::ZERO), secs(10));
    assert_eq!(quiesce_drain_bound(&s, secs(10)), secs(10));
    assert_eq!(quiesce_drain_bound(&s, secs(15)), secs(5));
    assert_eq!(quiesce_drain_bound(&s, secs(20)), Duration::ZERO);
    assert_eq!(quiesce_drain_bound(&s, secs(99)), Duration::ZERO);
}

/// The tier's join gives its collector half the join; the slab checkpoint
/// has the other half.
#[test]
fn the_tier_join_leaves_the_checkpoint_a_share() {
    assert_eq!(tier_stop_share(secs(5)), Duration::from_millis(2500));
    assert_eq!(tier_stop_share(Duration::ZERO), Duration::ZERO);
    assert!(tier_stop_share(secs(5)) < secs(5));
}

/// The quiesce must leave one `remote_stop_join_ms` of headroom for the remote
/// stop and the slack on top of the drain, the commit reserve and the joins:
/// refused at the exact sum, accepted one millisecond above it.
#[test]
fn the_quiesce_budget_needs_one_join_of_headroom_and_the_slack() {
    let mut s = settings(100, 0, 5, 5);
    // 5 (drain) + 5 (commit) + 4 * 5 (joins) + 5 (headroom) + 2 (slack) = 37 s.
    let need = secs(5) + QUIESCE_COMMIT + secs(5) * POST_JOINS + secs(5) + QUIESCE_SLACK;
    assert_eq!(need, secs(37));
    s.quiesce_timeout = need;
    let e = s.check_quiesce_budget().expect_err("exactly the sum");
    assert!(e.contains("quiesce_timeout_ms"), "{e}");
    s.quiesce_timeout = need + Duration::from_millis(1);
    assert_eq!(s.check_quiesce_budget(), Ok(()));
    // The defaults fit (45 s against 37 s).
    assert_eq!(DetachSettings::default().check_quiesce_budget(), Ok(()));
    // A sum that does not fit a duration is refused, not wrapped.
    let huge = DetachSettings {
        stop_join: Duration::MAX,
        ..DetachSettings::default()
    };
    assert!(huge.check_quiesce_budget().is_err());
}

/// The config load asks the same function.
#[test]
fn the_config_load_asks_the_same_budget() {
    let b = "backend.main.path_style = true\n";
    assert!(DaemonConfig::parse(&format!("{b}quiesce_timeout_ms = 37001")).is_ok());
    let e = DaemonConfig::parse(&format!("{b}quiesce_timeout_ms = 37000"))
        .expect_err("no headroom for the remote stop");
    assert!(e.to_string().contains("quiesce_timeout_ms"), "{e}");
}

// ------------------------------------------------------ the attach, a stop

struct W {
    _scratch: Scratch,
    bucket: TestBucket,
    host: lunixd::testsupport::HostBucket,
    clock: Arc<dyn Clock>,
    tv: lunixd::testsupport::TestVolume,
    oracle: Oracle,
}

fn write_some(stack: &lunixd::stack::VolumeStack, oracle: &mut Oracle, n: usize) {
    let mut d = Driver::new(stack).expect("driver");
    for _ in 0..n {
        oracle.write(&mut d, true);
    }
    let st = d.flush(0);
    assert!(st.is_ok(), "flush: {st:?}");
}

/// A volume with a backend whose first tenure ended clean. The daemon's
/// configuration has no `backend.<id>` key anywhere in this file.
fn world(tag: &str) -> W {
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
    let mut oracle = Oracle::new(SIZE, CS, 0xb0d6);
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
    W {
        _scratch: scratch,
        bucket,
        host,
        clock,
        tv,
        oracle,
    }
}

/// The remote driver armed the half: a detach before that releases nothing
/// (C1), so every test that wants a release waits for it first.
fn wait_armed(a: &lunixd::stack::BackendAttached) -> Arc<lunix_sync::reap::switch::SwitchHalf> {
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    let t0 = Instant::now();
    while !half.is_armed() {
        assert!(t0.elapsed() < secs(60), "the half was never armed");
        std::thread::sleep(Duration::from_millis(5));
    }
    half
}

/// A backend volume whose quiesce cannot fit its watchdog is refused at the
/// attach, before any request, though the configuration names no backend.
#[test]
fn a_backend_attach_refuses_a_quiesce_that_cannot_fit() {
    let w = world("b-budget-attach");
    let mut req = attach_request(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim);
    // 20 s is below the 37 s the defaults' parts need.
    req.detach.quiesce_timeout = secs(20);
    let before = w.bucket.ops().len();
    assert!(before > 0, "state exists: the add used the bucket");
    match attach_backend(req) {
        Err(AttachBackendError::Config(why)) => {
            assert!(why.contains("quiesce_timeout_ms"), "{why}");
        }
        Err(e) => panic!("another refusal: {e}"),
        Ok(_) => panic!("the attach went through"),
    }
    assert_eq!(
        w.bucket.ops().len(),
        before,
        "the refused attach made a bucket request"
    );
    // The control: the defaults attach and detach clean.
    let a = attach_tuned(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim, |_| {});
    let _ = wait_armed(&a);
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

/// What a test asks of the repair queue: `queued` repairs that are not due
/// for an hour of the half's own clock (the not-before anchor of an object
/// that was just deleted), and one that is due now against a bucket call that
/// is held. One of the two workers sits in the held call; the other finds
/// nothing due and the rest must stay queue entries, never a sleeping worker
/// (a worker that slept to its due time would hold the stop and the volume).
const QUEUED: u64 = 5000;
const HELD: [u64; 1] = [900_001];

fn stop_with_a_full_repair_queue(tag: &str, mode: DetachMode) {
    let mut w = world(tag);
    let a = attach_tuned(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim, |r| {
        r.detach.stop_bound = secs(3);
        r.detach.stop_join = secs(1);
    });
    let half = wait_armed(&a);
    write_some(&a.stack, &mut w.oracle, 6);
    let sh = a.stack.remote.as_ref().expect("a remote half").shared();
    let sink = sh.repair_port();
    let now = sh.half_clock().monotonic();
    // The bucket call of the due repair is held before it is asked.
    for n in HELD {
        let id = ObjId::new(1, n).expect("an id");
        w.host.store().script(
            OpKind::Head,
            &lunix_format::paths::segment(id),
            Calls::Every,
            Fault::Hold,
        );
    }
    let ask = |n: u64, due: Duration| {
        let id = ObjId::new(1, n).expect("an id");
        let answer = sink.repair(ObjectRef::Segment(id), Gen(1), due);
        assert_eq!(answer, RepairAnswer::Pending, "repair {n}");
    };
    for n in HELD {
        ask(n, now);
    }
    for n in 1..=QUEUED {
        ask(n, now + secs(3600));
    }
    // The held ask reached the bucket: a worker is in flight.
    let t0 = Instant::now();
    let heads = |n: u64| {
        let id = ObjId::new(1, n).expect("an id");
        w.host
            .store()
            .calls(OpKind::Head, &lunix_format::paths::segment(id))
    };
    while HELD.iter().any(|n| heads(*n) == 0) {
        assert!(t0.elapsed() < secs(30), "the due repairs never ran");
        std::thread::sleep(Duration::from_millis(10));
    }
    let queued = sh.publish_status().expect("the publisher").repairs_queued;
    assert_eq!(
        queued,
        usize::try_from(QUEUED).expect("fits") + HELD.len(),
        "the queue holds every ask"
    );
    // The collector's own count of them, as a pass publishes it.
    half.collector_counts(CollectorCounts {
        repairs_pending: u64::try_from(queued).expect("fits"),
        ..CollectorCounts::default()
    });
    sh.set_mode(mode);
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("the stop");
    let took = t0.elapsed();
    // The stops (3 s), four joins of 1 s, and the cut and the publish drain.
    assert!(
        took < secs(3 + 4 + 5),
        "the stop took {took:?} with a full repair queue"
    );
    if matches!(mode, DetachMode::Detach { .. }) {
        let body = sh.take_outcome().expect("the detach answered");
        assert!(
            matches!(
                body,
                DetachBody::NotDurable { repairs_pending, list_lost: false }
                    if repairs_pending == u64::try_from(queued).expect("fits")
            ),
            "{body:?}"
        );
    } else {
        assert!(sh.take_outcome().is_none(), "a quiesce has no answer");
    }
    // Nothing of the queue holds the volume after the stop: no worker sleeps
    // to its due time (a sleeping worker keeps the publisher, and with it
    // `LOCK`, for an hour).
    sh.cancel_driver();
    drop(sh);
    drop(half);
    let voldir = a.stack.voldir.clone();
    drop(a);
    w.host.store().release_all();
    assert!(
        wait_unlocked(&voldir) < secs(10),
        "LOCK is held after the stop: a repair worker outlived it"
    );
}

/// A stop with a full repair queue (repairs due against a held bucket call,
/// and thousands not due): due-time tasks, never sleeping workers, so the queue
/// does not hold the stop. The detach ends within its bound, answers
/// `NotDurable` with the queue's depth, and frees `LOCK`.
#[test]
fn a_detach_with_a_full_repair_queue_ends_within_its_bound_not_durable() {
    stop_with_a_full_repair_queue(
        "b-budget-repairs-detach",
        DetachMode::Detach {
            publish_bound: Some(secs(30)),
            release: true,
        },
    );
}

/// The same at a quiesce (the SIGTERM path), which has its own bound.
#[test]
fn a_quiesce_with_a_full_repair_queue_ends_within_its_bound() {
    stop_with_a_full_repair_queue("b-budget-repairs-quiesce", DetachMode::Quiesce);
}
