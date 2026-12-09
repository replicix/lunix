//! Ground rule 7: detect, do not read ahead. A guest read of an evicted chunk
//! issues exactly the GET of its extent (`OVH + clen` bytes at its offset) and
//! nothing else; nothing is read back after a write; the tier never writes to
//! the bucket.

#[path = "miss_common/engine.rs"]
mod bench;
mod miss_common;

use bench::*;
use lunix_iface::store::SegmentStore;
use lunix_s3fault::OpKind;
use miss_common::real::{cells, Fixture};
use miss_common::tier::Opts;

fn cs(f: &Fixture) -> usize {
    usize::try_from(f.chunk_size).expect("chunk size")
}

/// Eight chunks in segments of three; the segments in the bucket only; the
/// engine restarted so nothing it knows came from the reads below.
fn restarted(f: &Fixture, what: Evict) -> (Bench, Running) {
    let mut b = Bench::new(f, 16, 3, Opts::default());
    let mut r = b.open();
    for c in 0..8u64 {
        assert!(r
            .write(
                0,
                c * u64::from(f.chunk_size),
                &pattern(100 + c, cs(f)),
                false
            )
            .is_ok());
    }
    r.engine.commit_now(false).expect("commit");
    b.evict(&r, what);
    b.stop(r, 1);
    let r = b.open();
    (b, r)
}

#[test]
fn integrity_no_extra_reads() {
    for f in cells() {
        let (b, mut r) = restarted(&f, Evict::Segments);
        let id_len = Opts::default().id_len;
        // The literal expectation, from the map entries the fixture wrote:
        // one GET per chunk read, `OVH + clen` bytes at the entry's offset.
        let chunks = [1u64, 4, 7];
        let mut want: Vec<(String, std::ops::Range<u64>)> = Vec::new();
        for &c in &chunks {
            let e = entry_of_chunk(&r, &f, id_len, c);
            let start = u64::from(e.off);
            want.push((
                format!("segments/{:016x}", e.seg.raw()),
                start..start + u64::from(f.ovh) + u64::from(e.clen),
            ));
        }
        let before = b.parts.reads().len();
        for &c in &chunks {
            let (st, data) = r.read(0, c * u64::from(f.chunk_size), f.chunk_size);
            assert!(st.is_ok(), "{f:?}");
            assert_eq!(data, pattern(100 + c, cs(&f)), "{f:?}");
        }
        b.parts.settle();
        let ops = b.parts.reads();
        let seen: Vec<(String, std::ops::Range<u64>)> = ops[before..]
            .iter()
            .map(|o| {
                assert_eq!(o.kind, OpKind::GetRange, "{f:?}: only ranged GETs: {o:?}");
                let key = o
                    .key
                    .rsplit_once("/segments/")
                    .map(|(_, n)| format!("segments/{n}"));
                let r = format!("{:?}", o.range);
                let inner = r.trim_start_matches("Some(Bounded(").trim_end_matches("))");
                let (a, z) = inner.split_once("..").expect("a bounded range");
                (
                    key.expect("a segment key"),
                    a.trim().parse().expect("start")..z.trim().parse().expect("end"),
                )
            })
            .collect();
        let mut want_sorted = want.clone();
        want_sorted.sort_by_key(|w| (w.0.clone(), w.1.start));
        let mut seen_sorted = seen.clone();
        seen_sorted.sort_by_key(|w| (w.0.clone(), w.1.start));
        assert_eq!(
            seen_sorted, want_sorted,
            "{f:?}: exactly the extents asked for"
        );
        assert_eq!(b.parts.count(OpKind::Head), 0, "{f:?}: no HEAD");

        // Every pread of the slab served a hit a reader asked for: nothing was
        // read back after an append, and nothing scrubs. (The engine may ask
        // for an extent more than once; the later asks are the slab's.)
        let tier = b.parts.tier();
        let slab = tier.slab().expect("slab");
        let served = |t: &lunix_cache::tier::TieredSegments| t.stats().slab_hits;
        assert_eq!(
            slab.stats().payload_reads,
            served(&tier),
            "{f:?}: a pread that served nobody"
        );
        // A later read of one chunk is the slab's: no request.
        let (reads, hits, preads) = (
            b.parts.reads().len(),
            served(&tier),
            slab.stats().payload_reads,
        );
        let (st, data) = r.read(0, u64::from(f.chunk_size), f.chunk_size);
        assert!(st.is_ok());
        assert_eq!(data, pattern(101, cs(&f)), "{f:?}");
        assert_eq!(
            b.parts.reads().len(),
            reads,
            "{f:?}: a slab hit asks nobody"
        );
        assert!(served(&tier) > hits, "{f:?}: it was a slab hit");
        assert_eq!(
            slab.stats().payload_reads - preads,
            served(&tier) - hits,
            "{f:?}: a pread per hit"
        );
    }
}

#[test]
fn miss_integrity_no_writes() {
    for f in cells() {
        let (b, mut r) = restarted(&f, Evict::All);
        let puts = b.parts.mutations().len();
        for c in 0..8u64 {
            let (st, _) = r.read(0, c * u64::from(f.chunk_size), f.chunk_size);
            assert!(st.is_ok(), "{f:?}");
        }
        // Overwrite part of a chunk (a cold read-modify-write), cut, then
        // ask for footers, sizes and listings: none of it writes.
        assert!(r.write(0, 4096, &pattern(7, 4096), false).is_ok());
        r.engine.commit_now(false).expect("commit");
        let tier = b.parts.tier();
        for s in tier.list().expect("list") {
            tier.footer(s.seg).expect("footer");
            tier.size(s.seg).expect("size");
        }
        b.parts.settle();
        let after = b.parts.mutations();
        assert_eq!(
            after.len(),
            puts,
            "{f:?}: the tier wrote to the bucket: {after:?}"
        );
        assert!(
            b.parts.reads().iter().all(|o| !o.kind.is_mutation()),
            "{f:?}"
        );
        assert!(
            b.parts.count(OpKind::GetRange) > 0 && b.parts.count(OpKind::Head) <= 8,
            "{f:?}: it did read"
        );
    }
}
