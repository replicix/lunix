//! Fable 54 S1: when the tier is shut down and dropped, nothing of it is left
//! running that still owns the local store. The local volume's flock (`LOCK`)
//! is held by every clone of the store, and a request task parked at the
//! bucket owns the tier's core; an abort that the runtime has not yet carried
//! out would free `LOCK` only later, and the next `open` of the volume would
//! find it taken.

mod miss_common;

use std::sync::Arc;
use std::time::Duration;

use lunix_format::segment::ContainerKind;
use lunix_format::CryptoMode;
use lunix_iface::store::SegmentStore;
use lunix_s3fault::{Calls, Fault, Select};
use miss_common::real::{build, fixture, obj};
use miss_common::tier::{hint, wait_until, Bed, Opts};

/// The store, the bed's `local` pair: what is left when no tier holds it.
const BED_HOLDS: usize = 3;

#[test]
fn the_tier_holds_no_local_store_once_it_is_shut_down_and_dropped() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    // Many rounds: an abort that is only requested leaves the request task
    // alive for a few microseconds, which one round can miss.
    for round in 0..30u32 {
        let opts = Opts {
            read_timeout: Duration::from_secs(120),
            ..Opts::patient()
        };
        let bed = Bed::sync(&f, opts);
        let b = Arc::new(build(&f, ContainerKind::Segment, obj(2), 8, 2));
        bed.put_sync(&b);
        bed.fault
            .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
        let reader = {
            let (tier, b) = (bed.tier.clone(), Arc::clone(&b));
            std::thread::spawn(move || {
                let mut out = Vec::new();
                tier.read_extent(&hint(&b, 0), &mut out)
            })
        };
        wait_until("the request is parked at the bucket", || {
            bed.bucket.held().len() == 1
        });
        assert!(
            Arc::strong_count(&bed.store) > BED_HOLDS,
            "round {round}: the tier holds the store while it runs"
        );
        bed.tier.shutdown().expect("shutdown");
        reader
            .join()
            .expect("reader thread")
            .expect_err("the parked read ends with the shutdown");
        let Bed { tier, store, .. } = bed;
        drop(tier);
        assert_eq!(
            Arc::strong_count(&store),
            BED_HOLDS,
            "round {round}: a task of the dropped tier still holds the local store"
        );
    }
}

/// Parks the blocking closure that stores a fetched extent (the `inserted`
/// event runs on it) until the test releases it.
#[derive(Debug)]
struct Park {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl lunix_cache::tier::CacheEvents for Park {
    fn inserted(&self, _: &lunix_cache::slab::entry::Key, _: u64, _: lunix_cache::slab::Origin) {
        self.entered.send(()).expect("entered");
        // Bounded: a test that never releases still ends.
        let _ = self
            .release
            .lock()
            .expect("release")
            .recv_timeout(Duration::from_secs(30));
    }
    fn slab_hit(&self, _: &lunix_cache::slab::entry::Key) {}
    fn local_hit(&self, _: lunix_format::SegId) {}
    fn removed(&self, _: &lunix_cache::slab::entry::Key) {}
    fn removed_segment(&self, _: lunix_format::SegId) {}
    fn reset(&self) {}
}

/// Review S3: an aborted request task that already handed work to the
/// blocking pool leaves a closure holding the core (and `LOCK`); the stop
/// waits for it, so the store is free when `shutdown` returns.
#[test]
fn shutdown_waits_for_a_blocking_closure_of_an_aborted_request() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::patient());
    let b = Arc::new(build(&f, ContainerKind::Segment, obj(2), 8, 2));
    bed.put_sync(&b);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    bed.tier
        .set_events(Arc::new(Park {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        }))
        .expect("events");
    let reader = {
        let (tier, b) = (bed.tier.clone(), Arc::clone(&b));
        std::thread::spawn(move || {
            let mut out = Vec::new();
            tier.read_extent(&hint(&b, 0), &mut out)
        })
    };
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the insert closure is parked in the pool");
    assert!(
        Arc::strong_count(&bed.store) > BED_HOLDS,
        "state exists: the tier holds the store"
    );
    // The closure ends a moment after the stop began to wait.
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        release_tx.send(()).expect("release");
    });
    bed.tier.shutdown().expect("shutdown");
    let Bed { tier, store, .. } = bed;
    drop(tier);
    let held = Arc::strong_count(&store);
    releaser.join().expect("releaser");
    let _ = reader.join().expect("reader thread");
    assert_eq!(
        held, BED_HOLDS,
        "a blocking closure of the stopped tier still holds the local store"
    );
}

/// Review S5: a stop with a zero bound does not wait for a closure that is
/// still running; it reports it.
#[test]
fn a_stop_with_no_time_reports_a_closure_it_did_not_wait_for() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::patient());
    let b = Arc::new(build(&f, ContainerKind::Segment, obj(2), 8, 2));
    bed.put_sync(&b);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    bed.tier
        .set_events(Arc::new(Park {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        }))
        .expect("events");
    let reader = {
        let (tier, b) = (bed.tier.clone(), Arc::clone(&b));
        std::thread::spawn(move || {
            let mut out = Vec::new();
            tier.read_extent(&hint(&b, 0), &mut out)
        })
    };
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the insert closure is parked in the pool");
    let started = std::time::Instant::now();
    bed.tier
        .shutdown_within(Duration::ZERO)
        .expect("shutdown");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "a zero bound waited for the closure"
    );
    release_tx.send(()).expect("release");
    let _ = reader.join().expect("reader thread");
}
