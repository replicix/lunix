//! R1 through the real engine read path with the miss tier as its segment
//! store: an authentic extent served at the wrong hint (swapped, relocated or
//! an older version) passes the tier's own checks, is refused by the engine's
//! comparison with the map's id prefix, and is dropped from the slab at once.
//! The engine's own `r1.rs` owns the rule over a plain store; these show it
//! holds when the bytes come from a bucket.

#[path = "miss_common/engine.rs"]
mod bench;
mod miss_common;

use bench::*;
use lunix_cache::slab::entry::Key;
use lunix_format::segment::ContainerKind;
use lunix_iface::block::BlockEngine;
use lunix_iface::map::entry_hint;
use miss_common::real::{cells, Fixture};
use miss_common::tier::Opts;

const PER_SEGMENT: u64 = 3;

fn cs(f: &Fixture) -> usize {
    usize::try_from(f.chunk_size).expect("chunk size")
}

/// A volume with chunks `0..n` written and committed, the segments in the
/// bucket only.
fn volume_of(f: &Fixture, n: u64) -> (Bench, Running) {
    let b = Bench::new(f, 16, PER_SEGMENT, Opts::default());
    let mut r = b.open();
    for c in 0..n {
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
    (b, r)
}

fn extent_bytes(b: &Bench, f: &Fixture, e: &lunix_format::node::DataEntry) -> Vec<u8> {
    let object = b.object(ContainerKind::Segment, e.seg);
    let at = usize::try_from(e.off).expect("off");
    let len = usize::try_from(f.ovh + e.clen).expect("len");
    object[at..at + len].to_vec()
}

/// Reads chunk 0 through the engine and checks what R1 promises.
fn refused(b: &Bench, r: &mut Running, f: &Fixture, ci: u64, why: &str) {
    let hint = entry_hint(&entry_of_chunk(r, f, Opts::default().id_len, ci));
    let failures = r.engine.stats().extent_auth_failures;
    let (st, data) = r.read(0, ci * u64::from(f.chunk_size), 4096);
    assert_eq!(st.errno(), Some(5), "{why}: the guest sees EIO ({f:?})");
    assert!(data.is_empty(), "{why}: no bytes reach the guest ({f:?})");
    assert!(
        r.engine.stats().extent_auth_failures > failures,
        "{why}: the refusal is counted ({f:?})"
    );
    b.parts.settle();
    let tier = b.parts.tier();
    let slab = tier.slab().expect("slab");
    assert!(
        !slab.contains(&Key::data(&hint)),
        "{why}: the slab keeps nothing for the hint ({f:?})"
    );
}

/// The slab does fill from a clean miss: what the refusals above remove.
fn control(b: &Bench, r: &mut Running, f: &Fixture, ci: u64) {
    let hint = entry_hint(&entry_of_chunk(r, f, Opts::default().id_len, ci));
    let (st, data) = r.read(0, ci * u64::from(f.chunk_size), f.chunk_size);
    assert!(st.is_ok(), "the untouched chunk reads ({f:?})");
    assert_eq!(data, pattern(100 + ci, cs(f)), "{f:?}");
    b.parts.settle();
    let tier = b.parts.tier();
    assert!(
        tier.slab().expect("slab").contains(&Key::data(&hint)),
        "a clean miss is kept ({f:?})"
    );
}

#[test]
fn r1_swapped_extent_refused() {
    for f in cells() {
        let (b, mut r) = volume_of(&f, 8);
        let e0 = entry_of_chunk(&r, &f, Opts::default().id_len, 0);
        let e1 = entry_of_chunk(&r, &f, Opts::default().id_len, 1);
        assert_eq!(e0.seg, e1.seg, "one segment holds both ({f:?})");
        b.evict(&r, Evict::Segments);
        // The bucket answers chunk 0's range with chunk 1's authentic extent.
        let other = extent_bytes(&b, &f, &e1);
        b.tamper(
            ContainerKind::Segment,
            e0.seg,
            usize::try_from(e0.off).expect("off"),
            &other,
        );
        control(&b, &mut r, &f, 2);
        refused(&b, &mut r, &f, 0, "swapped");
    }
}

#[test]
fn r1_relocated_extent_refused() {
    for f in cells() {
        let (b, mut r) = volume_of(&f, 8);
        let e0 = entry_of_chunk(&r, &f, Opts::default().id_len, 0);
        let far = entry_of_chunk(&r, &f, Opts::default().id_len, 4);
        assert_ne!(e0.seg, far.seg, "two segments ({f:?})");
        b.evict(&r, Evict::Segments);
        // Another segment's extent, served at chunk 0's place.
        let other = extent_bytes(&b, &f, &far);
        b.tamper(
            ContainerKind::Segment,
            e0.seg,
            usize::try_from(e0.off).expect("off"),
            &other,
        );
        control(&b, &mut r, &f, 2);
        refused(&b, &mut r, &f, 0, "relocated");
    }
}

#[test]
fn r1_replayed_older_extent_refused() {
    for f in cells() {
        let (b, mut r) = volume_of(&f, 3);
        let old = entry_of_chunk(&r, &f, Opts::default().id_len, 0);
        // Chunk 0 gets new content: a new extent in a new segment.
        assert!(r.write(0, 0, &pattern(900, cs(&f)), false).is_ok());
        r.engine.commit_now(false).expect("commit");
        let new = entry_of_chunk(&r, &f, Opts::default().id_len, 0);
        assert_ne!(old.seg, new.seg, "the rewrite is a new extent ({f:?})");
        b.evict(&r, Evict::Segments);
        // The bucket replays the older, authentic extent at the new hint.
        let older = extent_bytes(&b, &f, &old);
        b.tamper(
            ContainerKind::Segment,
            new.seg,
            usize::try_from(new.off).expect("off"),
            &older,
        );
        control(&b, &mut r, &f, 2);
        refused(&b, &mut r, &f, 0, "replayed");
    }
}
