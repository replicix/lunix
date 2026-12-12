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
