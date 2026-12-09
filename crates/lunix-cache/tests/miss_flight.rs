//! Single flight: one GET for any number of racers, errors shared, a waiter's
//! timeout leaving the flight, a task that dies freeing its key, a demand
//! reader joining a lower-class flight, shutdown waking everyone, and the key
//! being the whole hint.

mod miss_common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use lunix_format::segment::ContainerKind;
use lunix_format::CryptoMode;
use lunix_iface::store::SegmentStore;
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Select};
use miss_common::real::{build, fixture, obj};
use miss_common::tier::{hint, sealed, wait_until, Bed, Opts};

const RACERS: usize = 64;
const ROUNDS: usize = 200;

/// `ROUNDS` rounds of `RACERS` threads reading one extent each at once. A
/// round's extent is its own; exactly one GET per round when `exact`.
fn race(view: fn(&Bed) -> lunix_cache::tier::TieredSegments, exact: bool) {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Arc::new(Bed::sync(&f, Opts::default()));
    let b = Arc::new(build(&f, ContainerKind::Segment, obj(1), 7, ROUNDS));
    bed.put_sync(&b);
    // The latency keeps the first request in flight while the others arrive.
    bed.fault.script(
        Select::AnyGet,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(15))),
    );
    let tier = view(&bed);
    let start = Arc::new(Barrier::new(RACERS + 1));
    let end = Arc::new(Barrier::new(RACERS + 1));
    let threads: Vec<_> = (0..RACERS)
        .map(|_| {
            let (tier, b, start, end) = (
                tier.clone(),
                Arc::clone(&b),
                Arc::clone(&start),
                Arc::clone(&end),
            );
            std::thread::spawn(move || {
                let mut bad = 0usize;
                for r in 0..ROUNDS {
                    start.wait();
                    let mut out = Vec::new();
                    match tier.read_extent(&hint(&b, r), &mut out) {
                        Ok(()) if out == sealed(&b, r) => {}
                        _ => bad += 1,
                    }
                    end.wait();
                }
                bad
            })
        })
        .collect();
    let mut exact_rounds = 0usize;
    for r in 0..ROUNDS {
        start.wait();
        end.wait();
        let gets = usize::try_from(bed.count(OpKind::GetRange)).expect("count");
        if gets == r + 1 {
            exact_rounds += 1;
        }
        assert!(gets > r, "round {r}: no GET at all");
    }
    let bad: usize = threads.into_iter().map(|t| t.join().expect("racer")).sum();
    assert_eq!(bad, 0, "a racer got an error or other bytes");
    if exact {
        assert_eq!(exact_rounds, ROUNDS, "a round made more than one GET");
    }
}

#[test]
fn single_flight_64_racers_one_get() {
    race(|b| b.tier.clone(), true);
}

/// With no insert (the `gc()` view) a reader that arrives after the flight is
/// done cannot find the extent in the slab and starts another flight: every
/// racer still gets its bytes, and at least one GET was made per round.
#[test]
fn single_flight_without_an_insert_still_serves_every_racer() {
    race(|b| b.tier.gc(), false);
}

/// Sixteen readers of one extent whose request fails: one request, one error
/// for all of them. The request is held at the bucket until every reader is
/// attached to the flight, so no reader can arrive after the flight failed and
/// start another (review 31 S8).
#[test]
fn flight_error_shared_to_all() {
    const READERS: u64 = 16;
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let opts = Opts {
        read_timeout: Duration::from_secs(120),
        ..Opts::patient()
    };
    let bed = Arc::new(Bed::sync(&f, opts));
    let b = Arc::new(build(&f, ContainerKind::Segment, obj(2), 8, 2));
    bed.put_sync(&b);
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Status(403));
    let start = Arc::new(Barrier::new(usize::try_from(READERS).expect("readers") + 1));
    let threads: Vec<_> = (0..READERS)
        .map(|_| {
            let (bed, b, start) = (Arc::clone(&bed), Arc::clone(&b), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                let mut out = Vec::new();
                bed.tier.read_extent(&hint(&b, 0), &mut out)
            })
        })
        .collect();
    start.wait();
    // One flight, every reader on it, its request parked.
    wait_until("every reader joined the one flight", || {
        let st = bed.tier.stats();
        st.flights_started + st.flights_joined == READERS
    });
    wait_until("the request is parked at the bucket", || {
        bed.bucket.held().len() == 1
    });
    assert_eq!(bed.tier.stats().flights_started, 1);
    assert_eq!(bed.fault.release_all(), 1);
    let kinds: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().expect("racer").expect_err("a 403").kind())
        .collect();
    assert_eq!(kinds.len(), 16);
    assert!(kinds.iter().all(|k| *k == kinds[0]), "{kinds:?}");
    assert_eq!(
        bed.count(OpKind::GetRange),
        1,
        "the failing request was repeated"
    );
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 0);
}

#[tokio::test(start_paused = true)]
async fn flight_waiter_timeout_leaves_flight() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(3), 9, 3);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
    let h = hint(&b, 1);
    let started = tokio::time::Instant::now();
    let e = bed.tier.read_extent_async(&h).await.expect_err("held");
    assert_eq!(e.kind(), ErrorKind::Io);
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert_eq!(bed.tier.stats().remote_read_timeouts, 1);
    // The request was not cancelled: release it and it fills the slab.
    assert_eq!(bed.fault.release_all(), 1);
    for _ in 0..200 {
        if bed.tier.status().slab.expect("slab").entries == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 1);
    assert_eq!(bed.count(OpKind::GetRange), 1);
    // The next read is the slab's.
    let got = bed.tier.read_extent_async(&h).await.expect("after release");
    assert_eq!(got.as_ref(), sealed(&b, 1).as_slice());
    assert_eq!(bed.count(OpKind::GetRange), 1);
}

#[tokio::test(start_paused = true)]
async fn flight_task_panic_frees_key() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(4), 10, 2);
    bed.put(&b).await;
    let h = hint(&b, 0);
    bed.bomb.armed.store(true, Ordering::SeqCst);
    let e = bed
        .tier
        .read_extent_async(&h)
        .await
        .expect_err("the request task died");
    assert_eq!(e.kind(), ErrorKind::Io);
    for _ in 0..100 {
        if bed.tier.stats().flight_tasks_panicked == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(bed.tier.stats().flight_tasks_panicked, 1);
    // The key is free: the same extent reads again as soon as the task can run.
    bed.bomb.armed.store(false, Ordering::SeqCst);
    let got = bed
        .tier
        .read_extent_async(&h)
        .await
        .expect("a fresh flight");
    assert_eq!(got.as_ref(), sealed(&b, 0).as_slice());
}

#[tokio::test(start_paused = true)]
async fn demand_joins_prefetch_flight() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(5), 11, 3);
    bed.put(&b).await;
    // The prefetch request is parked; a demand reader that joins its flight
    // starts a request of its own and is served by it.
    bed.fault
        .script(Select::AnyGet, "", Calls::Nth(1), Fault::Hold);
    let h = hint(&b, 2);
    let prefetch = {
        let t = bed.tier.prefetch();
        tokio::spawn(async move { t.read_extent_async(&h).await })
    };
    for _ in 0..100 {
        if bed.bucket.held().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        bed.bucket.held().len(),
        1,
        "the prefetch request never started"
    );
    let demand = tokio::time::timeout(
        Duration::from_secs(5),
        bed.tier.demand().read_extent_async(&h),
    )
    .await
    .expect("a demand reader waited for a parked prefetch request")
    .expect("demand read");
    assert_eq!(demand.as_ref(), sealed(&b, 2).as_slice());
    assert_eq!(bed.count(OpKind::GetRange), 2, "one request each, no more");
    assert_eq!(bed.tier.stats().demand_races, 1);
    // A second demand reader joins without a third request.
    let again = bed
        .tier
        .demand()
        .read_extent_async(&h)
        .await
        .expect("again");
    assert_eq!(again.as_ref(), sealed(&b, 2).as_slice());
    assert_eq!(bed.count(OpKind::GetRange), 2);
    assert_eq!(bed.fault.release_all(), 1);
    let got = prefetch.await.expect("task").expect("prefetch read");
    assert_eq!(got.as_ref(), sealed(&b, 2).as_slice());
}

/// Two hints of one offset with different lengths are two extents: they never
/// share a flight and so never share bytes (the shorter one passes the hint
/// check and fails the extent's own length check).
#[tokio::test(start_paused = true)]
async fn the_flight_key_is_the_whole_hint() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(6), 12, 3);
    bed.put(&b).await;
    bed.fault.script(
        Select::AnyGet,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(50))),
    );
    let right = hint(&b, 0);
    let mut shorter = right;
    shorter.clen = right.clen - 16;
    let t = bed.tier.clone();
    let a = tokio::spawn(async move { t.read_extent_async(&right).await });
    tokio::time::sleep(Duration::from_millis(5)).await;
    let other = bed.tier.read_extent_async(&shorter).await;
    assert!(
        other.is_err(),
        "a hint of another length was served another extent's bytes"
    );
    let first = a.await.expect("task").expect("the right hint");
    assert_eq!(first.as_ref(), sealed(&b, 0).as_slice());
}

#[tokio::test(start_paused = true)]
async fn shutdown_wakes_every_waiter_at_once() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(7), 13, 4);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
    let waiters: Vec<_> = (0..4)
        .map(|i| {
            let (t, h) = (bed.tier.clone(), hint(&b, i));
            tokio::spawn(async move { t.read_extent_async(&h).await })
        })
        .collect();
    for _ in 0..100 {
        if !bed.bucket.held().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!bed.bucket.held().is_empty(), "no request ever started");
    let before = tokio::time::Instant::now();
    let t = bed.tier.clone();
    tokio::task::spawn_blocking(move || t.shutdown())
        .await
        .expect("join")
        .expect("shutdown");
    for w in waiters {
        let e = tokio::time::timeout(Duration::from_secs(1), w)
            .await
            .expect("shutdown did not wake a waiter")
            .expect("task")
            .expect_err("closed");
        assert_eq!(e.kind(), ErrorKind::Closed);
    }
    assert!(
        before.elapsed() < Duration::from_secs(1),
        "the waiters waited for the deadline"
    );
    // A read that needs the bucket now fails at once and asks nothing. The
    // requests of the other waiters may still be starting when the shutdown
    // returns: count after the log has been still for a while.
    let mut ops = bed.reads().len();
    let mut still = 0;
    while still < 5 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let n = bed.reads().len();
        if n == ops {
            still += 1;
        } else {
            ops = n;
            still = 0;
        }
    }
    let e = bed
        .tier
        .read_extent_async(&hint(&b, 3))
        .await
        .expect_err("after shutdown");
    assert_eq!(e.kind(), ErrorKind::Closed);
    assert_eq!(bed.reads().len(), ops);
}

/// A reader that refuses the bytes of a flight that is still running (the
/// engine's R1 or the map's R2 check, which run after the bytes are handed
/// over) stops the insert that is still to come: the waiters get their bytes,
/// the slab never holds them.
#[tokio::test(start_paused = true)]
async fn a_refusal_while_the_flight_runs_stops_its_insert() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(5), 11, 3);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
    let h = hint(&b, 1);
    let tier = bed.tier.clone();
    let reader = tokio::spawn(async move { tier.read_extent_async(&h).await });
    // The request is parked at the bucket: the flight exists.
    for _ in 0..1000 {
        if bed.tier.in_flight() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(bed.tier.in_flight(), 1);
    bed.tier.reject_extent(&h);
    for _ in 0..1000 {
        if bed.fault.release_all() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let got = reader
        .await
        .expect("join")
        .expect("the waiter has its bytes");
    assert_eq!(got.as_ref(), sealed(&b, 1).as_slice());
    bed.settle_async().await;
    assert!(
        !bed.tier
            .slab()
            .expect("slab")
            .contains(&lunix_cache::slab::entry::Key::data(&h)),
        "the refused bytes were inserted behind the refusal"
    );
    assert_eq!(bed.tier.stats().inserts_skipped_rejected, 1);
    // A later read of the same extent is a miss again, and now it is kept.
    bed.fault.clear();
    bed.tier.read_extent_async(&h).await.expect("a later read");
    bed.settle_async().await;
    assert!(bed
        .tier
        .slab()
        .expect("slab")
        .contains(&lunix_cache::slab::entry::Key::data(&h)));
}

/// The racing twin of a raced flight (S2) that lands after the winner has
/// inserted and its reader has refused the bytes does not insert its own copy:
/// the waiters hold the winner's bytes, which that refusal covers (review 30
/// S1). The held request is the twin that loses.
#[tokio::test(start_paused = true)]
async fn a_twin_that_lost_does_not_insert_after_a_refusal() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(8), 14, 3);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Nth(1), Fault::Hold);
    let h = hint(&b, 2);
    let key = lunix_cache::slab::entry::Key::data(&h);
    let prefetch = {
        let t = bed.tier.prefetch();
        tokio::spawn(async move { t.read_extent_async(&h).await })
    };
    for _ in 0..100 {
        if bed.bucket.held().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(bed.bucket.held().len(), 1, "the prefetch request is parked");
    // The demand reader's own request wins, inserts and releases the key.
    let got = bed
        .tier
        .demand()
        .read_extent_async(&h)
        .await
        .expect("demand read");
    assert_eq!(got.as_ref(), sealed(&b, 2).as_slice());
    bed.settle_async().await;
    assert!(
        bed.tier.slab().expect("slab").contains(&key),
        "the winner inserted"
    );
    // Its reader refuses the bytes (R1): the entry goes, and the flight is
    // already off the map.
    bed.tier.reject_extent(&h);
    assert!(!bed.tier.slab().expect("slab").contains(&key));
    // The parked twin lands now.
    assert_eq!(bed.fault.release_all(), 1);
    for _ in 0..1000 {
        if bed.tier.stats().inserts_skipped_twin == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        bed.tier.stats().inserts_skipped_twin,
        1,
        "the twin never finished"
    );
    bed.settle_async().await;
    let waiter = prefetch.await.expect("task").expect("prefetch read");
    assert_eq!(waiter.as_ref(), sealed(&b, 2).as_slice());
    assert!(
        !bed.tier.slab().expect("slab").contains(&key),
        "the losing twin inserted the refused bytes"
    );
}
