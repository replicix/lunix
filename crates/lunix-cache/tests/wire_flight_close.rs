//! N13 (M16 run F, Q12 (b)): the flight map is closed whenever the collector
//! ends, not only by the tier's own stop. A collector that dies (here: its
//! runtime goes away under it) must leave no map that still hands out flights.

mod miss_common;

use std::time::Duration;

use lunix_format::CryptoMode;
use lunix_iface::ErrorKind;
use miss_common::real::fixture;
use miss_common::tier::{Bed, Opts};

/// While the collector runs the whole-prefix rebuild works; once its task is
/// gone (the runtime is dropped, the tier is not shut down) the rebuild refuses
/// with `Closed` before any bucket call, which only a closed map does.
#[test]
fn the_flight_map_closes_when_the_collector_ends() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let mut bed = Bed::sync(&f, Opts::default());
    bed.tier
        .rebuild_inventory_now()
        .expect("the rebuild works while the collector runs");

    let rt = bed.rt.take().expect("the bed's own runtime");
    // Waits (bounded) for the workers, so the collector task is dropped on return.
    rt.shutdown_timeout(Duration::from_secs(10));

    let e = bed
        .tier
        .rebuild_inventory_now()
        .expect_err("a tier whose collector ended answered a rebuild");
    assert_eq!(
        e.kind(),
        ErrorKind::Closed,
        "refused for another reason: {e}"
    );
}
