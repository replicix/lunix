//! Final review S1: an object whose DELETE landed and that the GC left on its
//! condemned list (an un-condemn after a send, design 4.9 S13) is re-PUT by the
//! next FULL of the next tenure. A restart must not turn "the chain names it"
//! into "the bucket has it".
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_bucket_distrust
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::Commit;
use lunix_format::{paths, CryptoMode, ObjId, TimeMs};
use lunix_gc::{CondemnedEntry, CondemnedList, ObjectRef};
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::DetachBody;
use lunix_iface::store::{CommitStore, CondemnedState, GcStateStore};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::bucket::{BackendFactory, BackendKind};
use lunixd::stack::{AddRequest, LeaseMode, StackLiveSet, VolumeStack};
use lunixd::testsupport::{
    close, AssumeAuthority, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
};
use wire_k::{attach, Oracle, URL};

/// The detach of `wire_k`, after the driver armed the half: a detach before
/// that leaves the lease to expire (C1).
fn detach_release(a: lunixd::stack::BackendAttached) -> lunix_iface::ctl::DetachBody {
    lunixd::testsupport::wait_driver_armed(&a);
    wire_k::detach_release(a)
}

const SIZE: u64 = 4 << 20;
const CS: u32 = 16 << 10;

/// The index runs the newest local FULL names.
fn newest_runs(stack: &VolumeStack) -> Vec<ObjId> {
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let mut fulls = Vec::new();
    for info in CommitStore::list(&stack.store).expect("commits") {
        let bytes = CommitStore::get(&stack.store, info.seq).expect("commit");
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes).expect("opens") {
            fulls.push(f);
        }
    }
    fulls.sort_by_key(|f| f.common.commit_seq);
    fulls.pop().expect("a FULL").index_packs
}

fn write_some(stack: &VolumeStack, oracle: &mut Oracle, n: usize) {
    let mut d = Driver::new(stack).expect("driver");
    for _ in 0..n {
        oracle.write(&mut d, false);
    }
    let st = d.flush(0);
    assert!(st.is_ok(), "flush: {st:?}");
}

/// `corrupt`: the list file is damaged after the first tenure instead of
/// naming the run; every object with a local file is then distrusted.
fn distrust_restart(mode: CryptoMode, corrupt: bool) {
    let scratch = Scratch::new("finc-distrust");
    let bucket = TestBucket::new();
    let host = bucket
        .host(HostId(0))
        .with_config(|c| c.call_cap = Duration::from_secs(1));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let tv = VolumeBuilder::new(scratch.path().join("a"))
        .mode(mode)
        .chunk_size(CS)
        .size_bytes(SIZE)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    let mut oracle = Oracle::new(SIZE, CS, 0xf17c);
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
    let mut cfg = AddConfig::new("main", URL, 1 << 20);
    cfg.ack_plain = mode == CryptoMode::Plain;
    let req = AddRequest::new(
        cfg,
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add");
    close(stack).expect("the local detach");

    // First tenure: a FULL that names an index run, and a condemned list that
    // names that run (the collector's S13 leaves it listed).
    let a = attach(&tv, &tv, &host, &clock, LeaseMode::Reclaim);
    write_some(&a.stack, &mut oracle, 20);
    a.stack.engine.commit_now(true).expect("a cut");
    let run = *newest_runs(&a.stack).first().expect("the FULL names a run");
    let mut list = CondemnedList::default();
    list.entries.insert(
        ObjectRef::Run(run),
        CondemnedEntry {
            condemned_at: TimeMs(1),
            bytes: 1,
        },
    );
    a.stack
        .store
        .store_condemned(&list.to_file().expect("encode"))
        .expect("the list is stored");
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    if corrupt {
        std::fs::write(tv.voldir.join("state/gc/condemned"), b"not a list").expect("damage");
    }

    // The DELETE of the run landed.
    let be = host
        .open("main", URL, BackendKind::Data, Arc::clone(&clock))
        .expect("a client")
        .for_volume(&tv.uuid);
    let key = be
        .volume_key(&paths::index_run(run))
        .expect("key")
        .full()
        .to_owned();
    assert!(
        bucket.image().objects().any(|(k, _)| k == key),
        "the run is on the bucket before the DELETE"
    );
    let fence = lunix_iface::gc::DeleteFence {
        epoch: lunix_format::Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    be.delete(&be.volume_key(&paths::index_run(run)).expect("key"), &fence)
        .expect("the DELETE");
    assert!(
        !bucket.image().objects().any(|(k, _)| k == key),
        "the DELETE landed"
    );

    // Restart: the next FULL names the run again and must PUT it first.
    let b = attach(&tv, &tv, &host, &clock, LeaseMode::Normal);
    let state = b.stack.store.condemned_state().expect("state");
    if corrupt {
        assert_eq!(state, CondemnedState::Invalid, "the file is still damaged");
    } else {
        assert!(
            matches!(state, CondemnedState::List(_)),
            "the list is still there"
        );
    }
    write_some(&b.stack, &mut oracle, 10);
    b.stack.engine.commit_now(true).expect("the next cut");
    assert!(
        newest_runs(&b.stack).contains(&run),
        "the next FULL names the run again"
    );
    let tip = b.stack.engine.tip().0;
    let t0 = std::time::Instant::now();
    while b.stack.engine.async_status().authority_tip != Some(tip) {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the cut was not published"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        bucket.image().objects().any(|(k, _)| k == key),
        "the run the FULL names is on the bucket"
    );
    let marker = tv.voldir.join("state/gc/lost");
    if corrupt {
        // The damaged list set the marker at the attach (design M6); a detach
        // before the clearing pass is NotDurable (stack_bucket_lost covers
        // that answer), so wait for the pass and then expect a clean release.
        let t0 = std::time::Instant::now();
        while marker.exists() {
            assert!(
                t0.elapsed() < Duration::from_secs(120),
                "the clearing pass did not remove state/gc/lost"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    } else {
        assert!(!marker.exists(), "a decodable list sets no marker");
    }
    let body = detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

#[test]
fn stack_bucket_distrust_plain() {
    distrust_restart(CryptoMode::Plain, false);
}

#[test]
fn stack_bucket_distrust_integrity() {
    distrust_restart(CryptoMode::Integrity, false);
}

#[test]
fn stack_bucket_distrust_corrupt_list_plain() {
    distrust_restart(CryptoMode::Plain, true);
}

#[test]
fn stack_bucket_distrust_corrupt_list_integrity() {
    distrust_restart(CryptoMode::Integrity, true);
}
