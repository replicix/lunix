//! Hedging is the backend's and belongs to `Demand` reads only: a guest read
//! whose first GET is slow gets a second request; the `gc()` and `prefetch()`
//! views never do. The tier's part is the class it asks with.

mod miss_common;

use std::time::Duration;

use lunix_format::segment::ContainerKind;
use lunix_format::CryptoMode;
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Select};
use miss_common::real::{build, fixture, obj};
use miss_common::tier::{hint, sealed, Bed, Opts};

const SLOW: Duration = Duration::from_secs(2);

#[tokio::test(start_paused = true)]
async fn hedge_on_demand_only() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let opts = Opts {
        hedge_budget: 1.0,
        ..Opts::patient()
    };
    let bed = Bed::here(&f, opts);
    let b = build(&f, ContainerKind::Segment, obj(1), 1, 24);
    bed.put(&b).await;
    // Hedges are paid for by earlier demand GETs: twenty of them first.
    for i in 0..20 {
        bed.tier
            .read_extent_async(&hint(&b, i))
            .await
            .expect("warm up");
    }
    assert_eq!(bed.count(OpKind::GetRange), 20);
    let slow_first = |bed: &Bed| {
        bed.fault.clear();
        bed.fault.script(
            Select::AnyGet,
            "",
            Calls::Nth(1),
            Fault::Latency(Latency::Fixed(SLOW)),
        );
    };

    // Demand: the slow first GET is raced by a second.
    slow_first(&bed);
    let before = bed.count(OpKind::GetRange);
    let t0 = tokio::time::Instant::now();
    let got = bed
        .tier
        .demand()
        .read_extent_async(&hint(&b, 20))
        .await
        .expect("demand");
    assert_eq!(got.as_ref(), sealed(&b, 20).as_slice());
    assert_eq!(
        bed.count(OpKind::GetRange) - before,
        2,
        "the demand read was not hedged"
    );
    assert!(
        t0.elapsed() < SLOW,
        "the hedge did not win: {:?}",
        t0.elapsed()
    );

    // Gc and prefetch: one request, and the read waits for it.
    for (i, view) in [(21, bed.tier.gc()), (22, bed.tier.prefetch())] {
        slow_first(&bed);
        let before = bed.count(OpKind::GetRange);
        let t0 = tokio::time::Instant::now();
        let got = view
            .read_extent_async(&hint(&b, i))
            .await
            .expect("view read");
        assert_eq!(got.as_ref(), sealed(&b, i).as_slice());
        assert_eq!(
            bed.count(OpKind::GetRange) - before,
            1,
            "the {:?} view was hedged",
            view.class()
        );
        assert!(t0.elapsed() >= SLOW, "{:?}", t0.elapsed());
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_after_shutdown_makes_no_request() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(2), 2, 3);
    bed.put(&b).await;
    bed.tier
        .read_extent_async(&hint(&b, 0))
        .await
        .expect("before");
    let t = bed.tier.clone();
    tokio::task::spawn_blocking(move || t.shutdown())
        .await
        .expect("join")
        .expect("shutdown");
    let before = bed.reads().len();
    let e = bed
        .tier
        .read_extent_async(&hint(&b, 1))
        .await
        .expect_err("closed");
    assert_eq!(e.kind(), ErrorKind::Closed);
    assert_eq!(bed.reads().len(), before);
}
