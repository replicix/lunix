//! The queue-thread gate: the readahead decision never blocks the thread that
//! asks for it. `observe` is what the engine calls from a read path that must
//! not wait, so it must return whether or not the issuer, the map, the tier
//! or the bucket can make progress.

#[path = "miss_common/mod.rs"]
mod miss_common;
mod readahead_common;

use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use lunix_cache::readahead::{Readahead, ReadaheadConfig};
use lunix_format::segment::ContainerKind;
use lunix_format::CryptoMode;
use lunix_s3fault::{Calls, Fault, Latency, Select};
use miss_common::real::{build, fixture, obj};
use miss_common::tier::{hint, wait_until, Bed, Opts};
use readahead_common::{Rig, Table};

#[tokio::test(start_paused = true)]
async fn observe_never_waits_for_the_issuer() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let cfg = ReadaheadConfig {
        event_queue: 64,
        ..ReadaheadConfig::plan(f.chunk_size)
    };
    let rig = Rig::new(&f, Opts::patient(), 128, cfg).await;
    // This loop never awaits, so on this single-threaded runtime the issuer
    // cannot run at all while it goes: a call that waited for the issuer (or
    // did its work itself) would never come back, or would have made requests
    // by now.
    for c in 0..10_000u64 {
        rig.ra.observe(c % 100);
    }
    let s = rig.ra.status();
    assert_eq!(s.requests, 0, "the issuer ran inside observe");
    assert!(
        rig.bed.reads().is_empty(),
        "a request was made inside observe"
    );
    // The queue's bound is the only thing that gave: the rest were dropped
    // and counted.
    assert_eq!(s.events_dropped, 10_000 - 64);
    // The issuer is alive and works once the thread lets it.
    rig.ra.flush().await;
    assert!(rig.ra.status().requests > 0, "nothing was prefetched");
    rig.settle().await;
}

/// A bucket that never answers, a runtime of its own, and the caller a plain
/// thread (the engine's queue thread is one). The wait is bounded only so that
/// a failure is a failure and not a hang; a pass never waits.
#[test]
fn observe_returns_while_the_bucket_hangs() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(
        &f,
        Opts {
            read_timeout: Duration::from_secs(30),
            ..Opts::patient()
        },
    );
    let b = build(&f, ContainerKind::Segment, obj(1), 5, 64);
    bed.put_sync(&b);
    let table = Table((0..64).map(|i| hint(&b, i)).collect());
    let ra = Arc::new(
        Readahead::new(
            &bed.tier,
            Arc::new(table),
            &bed.handle(),
            ReadaheadConfig::plan(f.chunk_size),
        )
        .expect("readahead"),
    );
    bed.fault.script(
        Select::AnyGet,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_secs(3_600))),
    );
    let (tx, rx) = mpsc::channel();
    let caller = {
        let ra = Arc::clone(&ra);
        std::thread::spawn(move || {
            for c in 0..32 {
                ra.observe(c);
            }
            let _gone = tx.send(());
        })
    };
    rx.recv_timeout(Duration::from_secs(10))
        .expect("observe did not return while the bucket hung");
    caller.join().expect("the caller thread");
    // Not vacuous: prefetch really was under way, stuck on the bucket, while
    // the calls returned.
    wait_until("a prefetch request is in flight", || {
        ra.status().inflight_requests > 0
    });
    assert_eq!(
        bed.tier.stats().prefetch_issued,
        0,
        "nothing can have arrived"
    );
    ra.shutdown();
}
