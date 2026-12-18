//! M17 B: a bucket call that is held when the stop comes.
//!
//! The driver's inventory LIST is parked in the bucket (a stopped process on
//! the far side). A detach stops the driver, which skips the helper that is
//! inside the held call: the detach answers (it never waits for the call), the
//! slot is `Detached`, and the volume's `LOCK` stays taken by the helper's
//! tier handle until the call returns. A reopen meanwhile answers `Busy`; once
//! the call is let go the helper ends and `LOCK` is free.
//!
//! The cancel check between the pages of the rebuild itself is tested in
//! `lunix-cache` (`inventory_cancel`).
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test inventory_cancel
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::block::BlockEngine;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::{DetachBody, ErrorCode};
use lunix_s3fault::OpKind;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::stack::{open_volume, AddRequest, DetachMode, LeaseMode, RemoteEngine, StackLiveSet};
use lunixd::testsupport::{
    close, wait_unlocked, AssumeAuthority, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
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

#[test]
fn a_held_inventory_list_keeps_lock_after_detached_and_a_reopen_answers_busy() {
    let scratch = Scratch::new("b-inventory-held");
    let bucket = TestBucket::new();
    let host = bucket.host(HostId(0)).with_config(|c| {
        // A held call outlives the stop: the client's own deadline is far
        // beyond the stop's bound below.
        c.call_cap = Duration::from_secs(5);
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
    let mut oracle = Oracle::new(SIZE, CS, 0x1c);
    {
        let mut d = Driver::new(&stack).expect("driver");
        for _ in 0..20 {
            oracle.write(&mut d, true);
        }
        assert!(d.flush(0).is_ok());
    }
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
    let first = attach_tuned(&tv, &tv, &host, &clock, LeaseMode::Reclaim, |_| {});
    assert!(matches!(detach_release(first), DetachBody::Released { .. }));

    // The tenure under test: everything after the warm-up is parked, so the
    // driver's inventory LIST is the call that is held.
    let held_host = host.clone();
    let a = attach_tuned(&tv, &tv, &host, &clock, LeaseMode::Reclaim, move |r| {
        // The remote grace must outlast the call span; the stop is short.
        r.gc.grace = Duration::from_secs(60);
        r.detach.stop_bound = Duration::from_millis(500);
        r.detach.stop_join = Duration::from_millis(100);
        r.half_hooks.trace = Some(Arc::new(move |step, _armed| {
            if step == "warm" {
                held_host.hold_all(true);
            }
        }));
    });
    let t0 = Instant::now();
    while !bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::List)
    {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the inventory LIST was never held: {:?}",
            bucket.bucket().held()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // The detach asks for nothing from the bucket (`--no-wait`): it must come
    // back although a call is parked, and answer.
    let sh = a.stack.remote.as_ref().expect("a remote half").shared();
    sh.set_mode(DetachMode::Detach {
        publish_bound: None,
        release: false,
    });
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("the detach");
    assert!(
        t0.elapsed() < Duration::from_secs(60),
        "the detach waited for the held call"
    );
    let body = sh.take_outcome().expect("the detach answered");
    assert!(matches!(body, DetachBody::LeftToExpire { .. }), "{body:?}");
    drop(sh);
    drop(a);

    // `Detached`, and still locked by the helper inside the held call.
    let reopen = open_volume(tv.params());
    match reopen {
        Err(e) => {
            let c = lunixd::daemon::stack_error(&e);
            assert_eq!(c.code, ErrorCode::Busy, "{e}");
        }
        Ok(_) => panic!("the volume reopened under a held bucket call"),
    }

    // The call is let go: the helper ends and the volume is free.
    host.hold_all(false);
    assert!(
        bucket.bucket().release_all() >= 1,
        "the held LIST was still parked"
    );
    let freed = wait_unlocked(&tv.voldir);
    assert!(freed < Duration::from_secs(30), "freed after {freed:?}");
    // A bare open now meets the volume's CONFIG (it names a backend and no
    // lease is given), not a lock: the answer is no longer `Busy`.
    match open_volume(tv.params()) {
        Err(e) => assert_ne!(lunixd::daemon::stack_error(&e).code, ErrorCode::Busy, "{e}"),
        Ok(b) => drop(b),
    }
}
