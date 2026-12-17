//! M17 B: the stop's budgets.
//!
//! A table of the bounds (`pre_release_bound`, `quiesce_drain_bound`,
//! `tier_stop_share`, `DetachSettings::check_quiesce_budget`), the same check
//! at config load and at a backend attach (a backend volume needs no
//! `backend.<id>` key in the daemon's configuration), and a stop with a full
//! repair queue, which ends within its bound.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stop_budgets
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::{CryptoMode, ObjId};
use lunix_gc::remote::ports::Gen;
use lunix_gc::ObjectRef;
use lunix_iface::block::BlockEngine;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::config::{DaemonConfig, POST_JOINS, QUIESCE_COMMIT};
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
/// commit's reserve, the publish drain and every join of `post`.
#[test]
fn the_commit_reserve_is_taken_off_the_remote_stops_bound() {
    // 30 - 5 (the commit reserve) - 5 (drain) - 4 * 2 (joins).
    let s = settings(100, 30, 5, 2);
    assert_eq!(QUIESCE_COMMIT, secs(5));
    assert_eq!(pre_release_bound(DetachMode::Quiesce, &s), secs(12));
    // Without a drain the 5 s of it go to the stop.
    assert_eq!(
        pre_release_bound(DetachMode::Quiesce, &settings(100, 30, 0, 2)),
        secs(17)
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
}

/// The publish drain gets what is left after the time the quiesce already
/// used and the joins that follow it, never more than `quiesce_publish`.
#[test]
fn the_publish_drain_never_outruns_the_watchdog() {
    // 30 s watchdog, 4 joins of 2 s: 22 s left at the start.
    let s = settings(100, 30, 10, 2);
    assert_eq!(quiesce_drain_bound(&s, Duration::ZERO), secs(10));
    assert_eq!(quiesce_drain_bound(&s, secs(12)), secs(10));
    assert_eq!(quiesce_drain_bound(&s, secs(15)), secs(7));
    assert_eq!(quiesce_drain_bound(&s, secs(22)), Duration::ZERO);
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
/// stop on top of the drain, the commit reserve and the joins: refused at the
/// exact sum, accepted one millisecond above it.
#[test]
fn the_quiesce_budget_needs_one_join_of_headroom() {
    let mut s = settings(100, 0, 5, 5);
    // 5 (drain) + 5 (commit) + 4 * 5 (joins) + 5 (headroom) = 35 s.
    let need = secs(5) + QUIESCE_COMMIT + secs(5) * POST_JOINS + secs(5);
    assert_eq!(need, secs(35));
    s.quiesce_timeout = need;
    let e = s.check_quiesce_budget().expect_err("exactly the sum");
    assert!(e.contains("quiesce_timeout_ms"), "{e}");
    s.quiesce_timeout = need + Duration::from_millis(1);
    assert_eq!(s.check_quiesce_budget(), Ok(()));
    // The defaults fit (45 s against 35 s).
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
    assert!(DaemonConfig::parse(&format!("{b}quiesce_timeout_ms = 35001")).is_ok());
    let e = DaemonConfig::parse(&format!("{b}quiesce_timeout_ms = 35000"))
        .expect_err("no headroom for the remote stop");
    assert!(e.to_string().contains("quiesce_timeout_ms"), "{e}");
}

// ------------------------------------------------------ the attach, a stop

struct W {
    _scratch: Scratch,
    _bucket: TestBucket,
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
        _bucket: bucket,
        host,
        clock,
        tv,
        oracle,
    }
}

/// A backend volume whose quiesce cannot fit its watchdog is refused at the
/// attach, before any request, though the configuration names no backend.
#[test]
fn a_backend_attach_refuses_a_quiesce_that_cannot_fit() {
    let w = world("b-budget-attach");
    let mut req = attach_request(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim);
    // 20 s is below the 35 s the defaults' parts need.
    req.detach.quiesce_timeout = secs(20);
    match attach_backend(req) {
        Err(AttachBackendError::Config(why)) => {
            assert!(why.contains("quiesce_timeout_ms"), "{why}");
        }
        Err(e) => panic!("another refusal: {e}"),
        Ok(_) => panic!("the attach went through"),
    }
    // The control: the defaults attach and detach clean.
    let a = attach_tuned(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim, |_| {});
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

/// A stop with a full repair queue: due-time tasks, never sleeping workers, so
/// the queue does not hold the stop. The detach ends within its bound and
/// answers.
#[test]
fn a_stop_with_a_full_repair_queue_ends_within_its_bound() {
    let mut w = world("b-budget-repairs");
    let a = attach_tuned(&w.tv, &w.tv, &w.host, &w.clock, LeaseMode::Reclaim, |r| {
        r.detach.stop_bound = secs(5);
        r.detach.stop_join = secs(2);
    });
    write_some(&a.stack, &mut w.oracle, 6);
    let sh = a.stack.remote.as_ref().expect("a remote half").shared();
    let sink = sh.repair_sink();
    // Far more asks than the two repair workers run in a bound: one per
    // object id, none of them due for the next hour (the not-before anchor of
    // an object that was just deleted).
    let due = secs(3600);
    for n in 1..=5000u64 {
        let id = ObjId::new(1, n).expect("an id");
        let _ = sink.repair(ObjectRef::Segment(id), Gen(1), due);
    }
    sh.set_mode(DetachMode::Detach {
        publish_bound: Some(secs(30)),
        release: true,
    });
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("the detach");
    let took = t0.elapsed();
    // The stops (5 s), the cut and the publish drain, and four joins of 2 s.
    assert!(
        took < secs(5 + 30 + 4 * 2),
        "the stop took {took:?} with a full repair queue"
    );
    let body = sh.take_outcome().expect("the detach answered");
    assert!(
        matches!(
            body,
            DetachBody::Released { .. } | DetachBody::NotDurable { .. }
        ),
        "{body:?}"
    );
    sh.cancel_driver();
    drop(sh);
    let voldir = a.stack.voldir.clone();
    drop(a);
    assert!(
        wait_unlocked(&voldir) < secs(20),
        "LOCK is free after the stop"
    );
}
