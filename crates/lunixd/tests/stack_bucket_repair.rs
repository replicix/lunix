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

use lunix_format::commit::Commit;
use lunix_format::{paths, CryptoMode, SegId, TimeMs};
use lunix_gc::remote::ports::{CollectorCounts, RemoteHalf};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::DetachBody;
use lunix_iface::gc::GcControl;
use lunix_iface::store::{CommitStore, CondemnedState, GcStateStore, SegmentStore};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::bucket::{BackendFactory, BackendKind};
use lunixd::stack::{AddRequest, LeaseMode, StackLiveSet, VolumeStack};
use lunixd::testsupport::{
    close, AssumeAuthority, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
};
use wire_k::{attach, attach_tuned, Oracle, URL};

/// The detach of `wire_k`, after the driver armed the half: a detach before
/// that leaves the lease to expire (C1).
fn detach_release(a: lunixd::stack::BackendAttached) -> lunix_iface::ctl::DetachBody {
    lunixd::testsupport::wait_driver_armed(&a);
    wire_k::detach_release(a)
}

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
        DetachBody::NotDurable {
            repairs_pending,
            list_lost,
        } => {
            assert_eq!(repairs_pending, 1, "the typed answer counts the repairs");
            assert!(!list_lost, "no marker stands in this scenario");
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

// ------------------------------------------------- repair through the stack

/// The segments the newest local FULL introduced.
fn newest_new_segments(stack: &VolumeStack) -> Vec<SegId> {
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let mut fulls = Vec::new();
    for info in CommitStore::list(&stack.store).expect("commits") {
        let bytes = CommitStore::get(&stack.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            fulls.push(f);
        }
    }
    fulls.sort_by_key(|f| f.common.commit_seq);
    fulls.pop().expect("a FULL").new_segments
}

fn write_some(stack: &VolumeStack, oracle: &mut Oracle, n: usize) {
    let mut d = Driver::new(stack).expect("driver");
    for _ in 0..n {
        oracle.write(&mut d, false);
    }
    let st = d.flush(0);
    assert!(st.is_ok(), "flush: {st:?}");
}

/// The daemon's own tenure, its real collector and its real publisher: a
/// segment the chain names was DELETEd (it landed), and the list of the
/// earlier life still names it (the residue of an un-condemn after a send,
/// design 2.1 case (d)). The collector finds it referenced, heads it after the
/// not-before time, the publisher puts it back from the local copy, the
/// collector heads again and unlists. The bucket holds the object at the local
/// size, the list no longer names it, no lost-list marker stands and the
/// detach is clean.
///
/// This approximates "a real-reaper DELETE" with the DELETE made by hand on the
/// bucket (the daemon's reaper sends only objects the collector admits, and a
/// stack test cannot make the collector admit a referenced one); the repair
/// side (collector, publisher, bucket) is the real one.
#[test]
fn a_landed_delete_of_a_referenced_segment_is_repaired_through_the_stack() {
    let scratch = Scratch::new("a1b-repair");
    let bucket = TestBucket::new();
    // A short call span keeps the shared remote grace floor (call span plus
    // the skew allowance) small, so the wait is the grace below.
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
    let mut oracle = Oracle::new(SIZE, CS, 0xa1b);
    write_some(&stack, &mut oracle, 40);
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

    // First tenure: publish a FULL with new segments, list one of them.
    let a = attach(&tv, &tv, &host, &clock, LeaseMode::Reclaim);
    write_some(&a.stack, &mut oracle, 20);
    a.stack.engine.commit_now(true).expect("a cut");
    let seg = *newest_new_segments(&a.stack)
        .first()
        .expect("the FULL introduced a segment");
    let size = SegmentStore::size(&a.stack.store, seg)
        .expect("size")
        .expect("the segment is local");
    let mut list = CondemnedList::default();
    list.entries.insert(
        ObjectRef::Segment(seg),
        CondemnedEntry {
            condemned_at: TimeMs(1),
            bytes: size,
        },
    );
    a.stack
        .store
        .store_condemned(&list.to_file().expect("encode"))
        .expect("the list is stored");
    let tip = a.stack.engine.tip().0;
    let t0 = std::time::Instant::now();
    while a.stack.engine.async_status().authority_tip != Some(tip) {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the cut was not published"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");

    // The DELETE landed.
    let be = host
        .open("main", URL, BackendKind::Data, Arc::clone(&clock))
        .expect("a client")
        .for_volume(&tv.uuid);
    let key = be
        .volume_key(&paths::segment(seg))
        .expect("key")
        .full()
        .to_owned();
    assert!(
        bucket.image().objects().any(|(k, _)| k == key),
        "the segment is on the bucket before the DELETE"
    );
    let fence = lunix_iface::gc::DeleteFence {
        epoch: lunix_format::Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    be.delete(&be.volume_key(&paths::segment(seg)).expect("key"), &fence)
        .expect("the DELETE");
    assert!(
        !bucket.image().objects().any(|(k, _)| k == key),
        "the DELETE landed"
    );

    // The next tenure repairs it: the collector's passes ride on cuts.
    // The remote grace is short, so the passes reach the entry in seconds.
    let b = attach_tuned(&tv, &tv, &host, &clock, LeaseMode::Normal, |r| {
        r.gc.grace = Duration::from_secs(15);
    });
    let listed = |b: &lunixd::stack::BackendAttached| match b
        .stack
        .store
        .condemned_state()
        .expect("state")
    {
        CondemnedState::List(f) => CondemnedList::from_file(&f)
            .is_some_and(|l| l.entries.contains_key(&ObjectRef::Segment(seg))),
        _ => false,
    };
    assert!(listed(&b), "the seeded entry is on the list at the attach");
    let t0 = std::time::Instant::now();
    let on_bucket = || {
        bucket
            .image()
            .objects()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| u64::try_from(v.len()).expect("a length"))
    };
    while !(on_bucket().is_some() && !listed(&b)) {
        assert!(
            t0.elapsed() < Duration::from_secs(300),
            "the repair did not finish: on bucket {:?}, listed {}",
            on_bucket(),
            listed(&b)
        );
        // No new writes: the segment must stay referenced while the passes
        // run (an overwrite would make it dead, not repairable). A pass on
        // request runs the collector, the remote half included.
        b.stack.engine.run_pass(false).expect("a pass on request");
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(
        on_bucket(),
        Some(
            SegmentStore::size(&b.stack.store, seg)
                .expect("size")
                .expect("the local copy stays")
        ),
        "the bucket holds the object at the local size"
    );
    assert!(
        !tv.voldir.join("state/gc/lost").exists(),
        "no lost-list marker stands"
    );
    let st = lunixd::stack::backend_status(&b.stack).expect("a backend volume");
    assert!(st.remote_gc.repair.done >= 1, "{:?}", st.remote_gc);
    assert_eq!(st.remote_gc.repair.queued, 0, "{:?}", st.remote_gc);
    let body = detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}
