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
fn restarted(f: &Fixture, what: Evict, opts: Opts) -> (Bench, Running) {
    let mut b = Bench::new(f, 16, 3, opts);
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

/// The roomy gate: every insert lands, so what the engine asks again is a
/// join of the running flight or a slab hit, and each chunk is one GET.
#[test]
fn integrity_no_extra_reads() {
    for f in cells() {
        run_integrity(&f, Opts::default(), true);
    }
}

/// The same reads with a gate that takes no cache byte (`try_charge` is
/// false, as at the soft mark; the testkit gate has no band, so it stands in
/// for the real one, whose refusal is the same `Ok(false)`). No insert lands,
/// so what the engine asks again after its flight is gone is a new GET: this
/// is what the roomy run cannot see (review 31 S6). It shows that "never an
/// extra GET" holds only while the insert succeeds. What still holds is that
/// every GET is exactly the range of an extent that was asked for, never a
/// read-ahead, a read-back or a HEAD, and that the engine asks at most once
/// per block of a chunk (the repeats of F-D3), so at most that many GETs per
/// chunk.
#[test]
fn integrity_at_the_soft_mark_repeats_may_become_gets() {
    for f in cells() {
        let full = Opts {
            space_capacity: 1,
            ..Opts::default()
        };
        run_integrity(&f, full, false);
    }
}

fn run_integrity(f: &Fixture, opts: Opts, roomy: bool) {
    let id_len = opts.id_len;
    let (b, mut r) = restarted(f, Evict::Segments, opts);
    // The literal expectation, from the map entries the fixture wrote:
    // one GET per chunk read, `OVH + clen` bytes at the entry's offset.
    let chunks = [1u64, 4, 7];
    let mut want: Vec<(String, std::ops::Range<u64>)> = Vec::new();
    for &c in &chunks {
        let e = entry_of_chunk(&r, f, id_len, c);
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
        assert_eq!(data, pattern(100 + c, cs(f)), "{f:?}");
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
    let tier = b.parts.tier();
    let slab = tier.slab().expect("slab");
    let served = |t: &lunix_cache::tier::TieredSegments| t.stats().slab_hits;
    if roomy {
        assert_eq!(
            seen_sorted, want_sorted,
            "{f:?}: exactly the extents asked for"
        );
        // Every pread of the slab served a hit a reader asked for: nothing
        // was read back after an append, and nothing scrubs. (The engine
        // asks for an extent once per block of its chunk; the later asks are
        // the flight's or the slab's.)
        assert_eq!(
            slab.stats().payload_reads,
            served(&tier),
            "{f:?}: a pread that served nobody"
        );
    } else {
        // Nothing was kept, so repeats may be GETs: each one of the wanted
        // ranges, every wanted range at least once, at most once per block.
        let per_chunk = usize::try_from(f.chunk_size / 4096).expect("blocks");
        assert!(
            seen.iter().all(|s| want.contains(s)),
            "{f:?}: a GET that was not a wanted extent: {seen:?}"
        );
        assert!(
            want.iter().all(|w| seen.contains(w)),
            "{f:?}: a wanted extent was never fetched"
        );
        assert!(
            seen.len() <= per_chunk * chunks.len(),
            "{f:?}: more than one GET per block: {} for {} chunks",
            seen.len(),
            chunks.len()
        );
        let st = slab.stats();
        assert_eq!(
            (st.entries, st.inserts),
            (0, 0),
            "{f:?}: something was kept"
        );
        assert!(st.insert_skipped_space > 0, "{f:?}: the gate was not asked");
        assert_eq!(st.payload_reads, 0, "{f:?}");
    }
    assert_eq!(b.parts.count(OpKind::Head), 0, "{f:?}: no HEAD");

    // A later read of one chunk: the slab's, with no request, when the gate
    // took the inserts; another GET when it did not.
    let (reads, hits, preads) = (
        b.parts.reads().len(),
        served(&tier),
        slab.stats().payload_reads,
    );
    let (st, data) = r.read(0, u64::from(f.chunk_size), f.chunk_size);
    assert!(st.is_ok());
    assert_eq!(data, pattern(101, cs(f)), "{f:?}");
    if roomy {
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
    } else {
        assert!(
            b.parts.reads().len() > reads,
            "{f:?}: a read with nothing cached asked nobody"
        );
    }
}

#[test]
fn miss_integrity_no_writes() {
    for f in cells() {
        let (b, mut r) = restarted(&f, Evict::All, Opts::default());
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
