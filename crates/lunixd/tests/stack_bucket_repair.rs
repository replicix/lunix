//! M17 A1: the repair of a referenced object whose DELETE may have landed, as
//! the daemon's stack lives it.
//!
//! A detach that finds a repair pending does not release the lease and does
//! not answer clean (M6): the volume is not durable, the object the repair is
//! about may have its last copy on this disk, and "destroy local, import" must
//! wait for a clean detach.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_bucket_repair
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::Duration;

use lunix_format::CryptoMode;
use lunix_gc::remote::ports::{CollectorCounts, RemoteHalf};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::stack::{AddRequest, LeaseMode, StackLiveSet};
use lunixd::testsupport::{
    close, AssumeAuthority, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
};
use wire_k::{attach, detach_release, Oracle, URL};

const SIZE: u64 = 4 << 20;
const CS: u32 = 16 << 10;

/// One attached tenure of a volume with a backend, its collector counts set
/// to `pending` repairs, then a detach with release: the answer.
fn detach_with(pending: u64) -> DetachBody {
    let scratch = Scratch::new("a1-detach");
    let bucket = TestBucket::new();
    let host = bucket
        .host(HostId(0))
        .with_config(|c| c.call_cap = Duration::from_secs(1));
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
    let mut oracle = Oracle::new(SIZE, CS, 0xa1);
    {
        let mut d = Driver::new(&stack).expect("driver");
        for _ in 0..30 {
            oracle.write(&mut d, false);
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
    let cfg = AddConfig::new("main", URL, 1 << 20);
    let req = AddRequest::new(
        cfg,
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add");
    close(stack).expect("the local detach");

    let a = attach(&tv, &tv, &host, &clock, LeaseMode::Reclaim);
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        for _ in 0..10 {
            oracle.write(&mut d, false);
        }
        assert!(d.flush(0).is_ok());
    }
    // The collector's own counts reach the half as a pass publishes them.
    let half = a
        .stack
        .remote
        .as_ref()
        .expect("a remote part")
        .shared()
        .half();
    half.collector_counts(CollectorCounts {
        repairs_pending: pending,
        ..CollectorCounts::default()
    });
    detach_release(a)
}

#[test]
fn detach_with_a_pending_repair_is_not_clean() {
    match detach_with(1) {
        DetachBody::LeftToExpire { reason, .. } => {
            assert!(
                reason.contains("not durable") && reason.contains("repair"),
                "the reason names the pending repair: {reason}"
            );
        }
        other => panic!("a pending repair must not detach clean: {other:?}"),
    }
}

#[test]
fn detach_without_a_pending_repair_is_clean() {
    // The control: the same stack with nothing pending releases.
    let body = detach_with(0);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}
