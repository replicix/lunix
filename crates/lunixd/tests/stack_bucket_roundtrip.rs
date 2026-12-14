//! M16 run K, `stack_bucket_roundtrip` (design section 9): a local volume gets
//! a backend under write load, takes more writes, is detached and attached
//! again so that the final detach publishes and releases, is imported on a
//! second host from the bucket alone, attached there, and read back equal to
//! an oracle of every write. Three crypto modes x two chunk sizes, over the
//! fault-store bucket, through the daemon's own attach and detach functions.
//!
//! The first detach of a volume that got its backend by a live add keeps the
//! lease (the add's publisher is not drained by a detach, review E M1), so the
//! release comes from the second attach's detach, as in the daemon.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_bucket_roundtrip
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::CryptoMode;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::{DetachBody, IndexState};
use lunix_s3fault::{Calls, Fault, Latency, Select};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::stack::{AddRequest, LeaseMode, StackLiveSet};
use lunixd::testsupport::{
    close, AssumeAuthority, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
};
use wire_k::{attach, detach_release, import, wait_index_complete, Oracle, URL};

const SIZE: u64 = 4 << 20;

fn roundtrip(mode: CryptoMode, cs: u32) {
    roundtrip_with(mode, cs, false);
}

/// `lazy`: the second host's GETs are slow, and its first full cut and the
/// detach with `--release` come while the index warm-up still runs (run K P1:
/// the publisher kept its present set across the claim EPOCH).
fn roundtrip_with(mode: CryptoMode, cs: u32, lazy: bool) {
    let scratch = Scratch::new("k-roundtrip");
    let bucket = TestBucket::new();
    // The lease's calls are capped so that a renewal fits the short lease.
    let capped = |h: HostId| {
        bucket
            .host(h)
            .with_config(|c| c.call_cap = Duration::from_secs(1))
    };
    let (host_a, host_b) = (capped(HostId(0)), capped(HostId(1)));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let tv = VolumeBuilder::new(scratch.path().join("a"))
        .mode(mode)
        .chunk_size(cs)
        .size_bytes(SIZE)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    let mut oracle = Oracle::new(SIZE, cs, 0x5eed ^ u64::from(cs));

    // History the add must copy: sealed segments and a commit.
    {
        let mut d = Driver::new(&stack).expect("driver");
        for _ in 0..60 {
            oracle.write(&mut d, false);
        }
    }
    stack.engine.commit_now(true).expect("a cut before the add");

    // `backend add` under write load. The bucket's PUTs are slow enough that
    // the add outlasts a few writes of the load.
    host_a.store().script(
        Select::AnyPut,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(5))),
    );
    let lease = host_a
        .lease_deps(
            "main",
            URL,
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    let mut cfg = AddConfig::new("main", URL, 1 << 20);
    cfg.ack_plain = mode == CryptoMode::Plain;
    let req = AddRequest::new(
        cfg,
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    let stop = AtomicBool::new(false);
    let writes = AtomicU64::new(0);
    let (mut oracle, during) = std::thread::scope(|sc| {
        let st = &stack;
        let (stop, writes) = (&stop, &writes);
        let load = sc.spawn(move || {
            let mut d = Driver::new(st).expect("driver");
            while !stop.load(Ordering::SeqCst) {
                oracle.write(&mut d, false);
                writes.fetch_add(1, Ordering::SeqCst);
            }
            oracle
        });
        // The load is running before the add starts.
        while writes.load(Ordering::SeqCst) < 10 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let before = writes.load(Ordering::SeqCst);
        stack.run_add(req).expect("the add under load");
        let during = writes.load(Ordering::SeqCst) - before;
        stop.store(true, Ordering::SeqCst);
        (load.join().expect("the load thread"), during)
    });
    host_a.store().clear();
    assert!(during > 0, "no write completed while the add ran");

    // More writes after the add (the live add's publisher takes them), then
    // the local detach: the final cut, the lease left to expire.
    {
        let mut d = Driver::new(&stack).expect("driver");
        for i in 0..30 {
            oracle.write(&mut d, i % 7 == 0);
        }
        oracle.discard(&mut d);
        let st = d.flush(0);
        assert!(st.is_ok(), "flush: {st:?}");
        oracle.assert_device(&mut d, "after the add");
    }
    close(stack).expect("the local detach");

    // The attach to the bucket takes the volume's own lease back and
    // publishes what the add's publisher had not; the detach with `--release`
    // drains and releases.
    let a = attach(&tv, &tv, &host_a, &clock, LeaseMode::Reclaim);
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        oracle.assert_device(&mut d, "after the attach");
        for _ in 0..20 {
            oracle.write(&mut d, false);
        }
        let st = d.flush(0);
        assert!(st.is_ok(), "flush: {st:?}");
    }
    let body = detach_release(a);
    assert!(
        matches!(body, DetachBody::Released { .. }),
        "the detach published everything and released: {body:?}"
    );

    // Another host: the import reads the bucket alone, the lease is free (no
    // steal), and every read of the attached volume is a remote one.
    let imported = import(&tv, &host_b, &scratch.path().join("b"));
    if lazy {
        host_b.store().script(
            Select::AnyGet,
            "",
            Calls::Every,
            Fault::Latency(Latency::Fixed(Duration::from_millis(400))),
        );
    }
    let b = attach(&tv, &imported, &host_b, &clock, LeaseMode::Normal);
    if lazy {
        let st = lunixd::stack::backend_status(&b.stack).expect("a backend volume");
        assert!(
            matches!(st.index_state, IndexState::Lazy { .. }),
            "the warm-up has not finished: {:?}",
            st.index_state
        );
        // No read before the cut: a read would fetch runs and shorten the
        // warm-up.
        {
            let mut d = Driver::new(&b.stack).expect("driver");
            for _ in 0..10 {
                oracle.write(&mut d, false);
            }
            let st = d.flush(0);
            assert!(st.is_ok(), "flush: {st:?}");
        }
        let lazy_at_cut = lunixd::stack::backend_status(&b.stack)
            .expect("a backend volume")
            .index_state;
        b.stack.engine.commit_now(true).expect("a cut while lazy");
        assert!(
            matches!(lazy_at_cut, IndexState::Lazy { .. }),
            "the cut did not come before the warm-up ended: {lazy_at_cut:?}"
        );
        // The cut is published while the index is still lazy: a warm-up that
        // ended in between would pass without exercising the present set.
        let t0 = std::time::Instant::now();
        let tip = b.stack.engine.tip().0;
        while b.stack.engine.async_status().authority_tip != Some(tip) {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the cut made while lazy was not published"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let lazy_at_publish = lunixd::stack::backend_status(&b.stack)
            .expect("a backend volume")
            .index_state;
        assert!(
            matches!(lazy_at_publish, IndexState::Lazy { .. }),
            "the warm-up ended before the cut was published: {lazy_at_publish:?}"
        );
        {
            let mut d = Driver::new(&b.stack).expect("driver");
            oracle.assert_device(&mut d, "on the second host, after the cut");
        }
        let body = detach_release(b);
        assert!(
            matches!(body, DetachBody::Released { .. }),
            "the detach during the warm-up published and released: {body:?}"
        );
        host_b.store().clear();
        // A third host imports what the lazy host published: the end-to-end
        // proof that no object its FULL named was skipped (run K P1, the
        // present set), by an oracle read of every write.
        let host_c = capped(HostId(2));
        let imported = import(&tv, &host_c, &scratch.path().join("c"));
        let c = attach(&tv, &imported, &host_c, &clock, LeaseMode::Normal);
        {
            let mut d = Driver::new(&c.stack).expect("driver");
            oracle.assert_device(&mut d, "on the third host");
        }
        wait_index_complete(&c);
        let body = detach_release(c);
        assert!(
            matches!(body, DetachBody::Released { .. }),
            "the third host released: {body:?}"
        );
        return;
    }
    {
        let mut d = Driver::new(&b.stack).expect("driver");
        oracle.assert_device(&mut d, "on the second host");
    }
    wait_index_complete(&b);
    let body = detach_release(b);
    assert!(
        matches!(body, DetachBody::Released { .. }),
        "the second host released again: {body:?}"
    );
}

#[test]
fn stack_bucket_roundtrip_plain_16k() {
    roundtrip(CryptoMode::Plain, 16 << 10);
}

#[test]
fn stack_bucket_roundtrip_plain_64k() {
    roundtrip(CryptoMode::Plain, 64 << 10);
}

#[test]
fn stack_bucket_roundtrip_integrity_16k() {
    roundtrip(CryptoMode::Integrity, 16 << 10);
}

#[test]
fn stack_bucket_roundtrip_integrity_64k() {
    roundtrip(CryptoMode::Integrity, 64 << 10);
}

#[test]
fn stack_bucket_roundtrip_encrypted_16k() {
    roundtrip(CryptoMode::Encrypted, 16 << 10);
}

#[test]
fn stack_bucket_roundtrip_encrypted_64k() {
    roundtrip(CryptoMode::Encrypted, 64 << 10);
}

#[test]
fn stack_bucket_roundtrip_lazy_detach_plain_16k() {
    roundtrip_with(CryptoMode::Plain, 16 << 10, true);
}

#[test]
fn stack_bucket_roundtrip_lazy_detach_integrity_64k() {
    roundtrip_with(CryptoMode::Integrity, 64 << 10, true);
}
