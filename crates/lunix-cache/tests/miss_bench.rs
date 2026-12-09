//! The engine bench itself: a volume written by the real engine, its
//! segments and map packs moved to the bucket, then read back by a restarted
//! engine whose store is the tier. Every other engine-level miss test stands
//! on this.

#[path = "miss_common/engine.rs"]
mod bench;
mod miss_common;

use bench::*;
use lunix_iface::block::BlockEngine;
use miss_common::real::cells;
use miss_common::tier::Opts;

#[test]
fn evicted_segments_and_packs_are_read_through_the_tier() {
    for f in cells() {
        let cs = usize::try_from(f.chunk_size).expect("chunk size");
        let mut b = Bench::new(&f, 16, 3, Opts::default());
        let mut r = b.open();
        for c in 0..8u64 {
            assert!(r
                .write(0, c * u64::from(f.chunk_size), &pattern(100 + c, cs), false)
                .is_ok());
        }
        r.engine.commit_now(false).expect("commit");
        let moved = b.evict(&r, Evict::All);
        assert!(
            moved
                .iter()
                .any(|m| m.0 == lunix_format::segment::ContainerKind::Segment)
                && moved
                    .iter()
                    .any(|m| m.0 == lunix_format::segment::ContainerKind::MapPack),
            "the volume has segments and packs ({f:?})"
        );
        b.stop(r, 1);
        let mut r = b.open();
        for c in 0..8u64 {
            let (st, data) = r.read(0, c * u64::from(f.chunk_size), f.chunk_size);
            assert!(st.is_ok(), "chunk {c} ({f:?})");
            assert_eq!(data, pattern(100 + c, cs), "chunk {c} ({f:?})");
        }
        b.parts.settle();
        let reads = b.parts.reads();
        assert!(!reads.is_empty(), "the reads went to the bucket ({f:?})");
        let keys: Vec<String> = reads.iter().map(|o| o.key.clone()).collect();
        assert!(
            keys.iter().any(|k| k.contains("/segments/")),
            "segments were fetched ({f:?})"
        );
        assert!(
            keys.iter().any(|k| k.contains("/map/")),
            "map packs were fetched ({f:?})"
        );
        assert_eq!(
            r.engine.stats().extent_auth_failures,
            0,
            "nothing was refused ({f:?})"
        );
    }
}
