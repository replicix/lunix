//! The tier-as-store seam of the import tests opens the real engine over the
//! tier: a volume whose segments are in the bucket only reads back.

mod import_common;
#[path = "../../lunix-cache/tests/miss_common/mod.rs"]
mod miss_common;

use import_common::stack::{pattern, Bench, Evict};
use lunix_iface::store::SegmentStore;
use miss_common::real::cells;
use miss_common::tier::Opts;

#[test]
fn the_engine_reads_evicted_segments_through_the_tier() {
    for f in cells() {
        let cs = usize::try_from(f.chunk_size).expect("chunk size");
        let b = Bench::new(&f, 16, 3, Opts::default());
        let mut r = b.open();
        assert!(
            SegmentStore::has_remote_tier(&b.parts.tier()),
            "the real tier says its segments live in a bucket too ({f:?})"
        );
        for c in 0..4u64 {
            assert!(r
                .write(0, c * u64::from(f.chunk_size), &pattern(100 + c, cs), false)
                .is_ok());
        }
        r.engine.commit_now(false).expect("commit");
        b.evict(&r, Evict::Segments);
        for c in 0..4u64 {
            let (st, data) = r.read(0, c * u64::from(f.chunk_size), f.chunk_size);
            assert!(st.is_ok(), "chunk {c} ({f:?})");
            assert_eq!(data, pattern(100 + c, cs), "chunk {c} ({f:?})");
        }
    }
}
