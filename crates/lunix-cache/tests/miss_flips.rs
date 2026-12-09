//! Ten thousand single-byte flips in what the bucket serves: data extents,
//! map nodes and footers. A flip inside a byte string the reader asked for is
//! an error and nothing is cached; a flip in the gap bytes of a merged range
//! changes nothing, because nobody asked for them; and no flip ever gives a
//! served byte string that is not the original.

mod miss_common;

use lunix_cache::slab::entry::Key;
use lunix_format::node::NodeLoc;
use lunix_format::segment::ContainerKind;
use lunix_iface::store::{PackRead, SegmentStore};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use miss_common::real::{build, cells, obj, Built, Fixture};
use miss_common::tier::{hint, sealed, Bed, Opts};
use miss_common::Rng;

/// Flips per cell and kind: 6 cells x (900 + 400 + 300 + 150) = 10 500.
const DATA: u64 = 900;
const MERGED: u64 = 400;
const NODES: u64 = 300;
const FOOTERS: u64 = 150;

fn flip(bed: &Bed, sel: Select, calls: Calls, offset: usize, mask: u8) {
    bed.fault.clear();
    bed.fault
        .script(sel, "", calls, Fault::Corrupt { offset, mask });
}

fn mask(rng: &mut Rng) -> u8 {
    1 << rng.below(8)
}

fn at(rng: &mut Rng, len: usize) -> usize {
    usize::try_from(rng.below(u64::try_from(len).expect("len"))).expect("offset")
}

/// Every offset of the first bytes (headers) and random ones in the rest.
fn offsets(rng: &mut Rng, i: u64, len: usize) -> usize {
    match usize::try_from(i) {
        Ok(k) if k < 96.min(len) => k,
        _ => at(rng, len),
    }
}

#[test]
fn corrupt_flip_refused_never_served() {
    let mut refused = 0u64;
    let mut unasked = 0u64;
    for f in cells() {
        let seed = u64::from(f.chunk_size) ^ f.mode as u64;
        refused += data_flips(&f, &mut Rng(seed | 1));
        unasked += merged_flips(&f, &mut Rng((seed << 3) | 1));
        refused += node_flips(&f, &mut Rng((seed << 5) | 1));
        refused += footer_flips(&f, &mut Rng((seed << 7) | 1));
    }
    assert_eq!(unasked, 6 * MERGED, "every merged case ran");
    assert!(
        refused >= 6 * (DATA + NODES + FOOTERS),
        "not vacuous: {refused}"
    );
    assert!(refused + unasked >= 10_000, "{}", refused + unasked);
}

/// One wanted extent, the GET is exactly its bytes: any flip is an error and
/// the slab keeps nothing.
fn data_flips(f: &Fixture, rng: &mut Rng) -> u64 {
    let bed = Bed::sync(f, Opts::default());
    let b = build(f, ContainerKind::Segment, obj(1), 7, 4);
    bed.put_sync(&b);
    let mut refused = 0;
    for i in 0..DATA {
        let ext = usize::try_from(rng.below(4)).expect("extent");
        let len = b.extents[ext].len;
        let (off, m) = (offsets(rng, i, len), mask(rng));
        flip(&bed, Select::Kind(OpKind::GetRange), Calls::Every, off, m);
        let h = hint(&b, ext);
        let mut out = Vec::new();
        let got = bed.tier.read_extent(&h, &mut out);
        bed.settle();
        assert!(
            got.is_err(),
            "{f:?}: flip {m:#x} at {off} of extent {ext} was served"
        );
        assert!(out.is_empty(), "{f:?}: bytes came out with the error");
        assert!(
            !bed.tier.slab().expect("slab").contains(&Key::data(&h)),
            "{f:?}: a refused extent was cached"
        );
        refused += 1;
    }
    // The same reads without a fault work: the flips were what refused them.
    bed.fault.clear();
    for ext in 0..4 {
        let mut out = Vec::new();
        bed.tier
            .read_extent(&hint(&b, ext), &mut out)
            .expect("an unflipped read");
        assert_eq!(out, sealed(&b, ext), "{f:?}");
    }
    refused
}

/// Extents 0 and 2 wanted, 1 between them is the gap of one merged GET. Only
/// that first GET is flipped: a flip inside a wanted extent is caught (the
/// extent is fetched again, counted) and what is served is the original; a
/// flip in the gap is never looked at.
fn merged_flips(f: &Fixture, rng: &mut Rng) -> u64 {
    let bed = Bed::sync(f, Opts::default());
    let b = build(f, ContainerKind::Segment, obj(2), 8, 4);
    bed.put_sync(&b);
    let (e0, e2) = (&b.extents[0], &b.extents[2]);
    let (end0, start2) = (e0.len, usize::try_from(e2.off).expect("off"));
    let total = start2 + e2.len;
    let (mut ran, mut caught, mut ignored) = (0, 0, 0);
    for i in 0..MERGED {
        let (off, m) = (offsets(rng, i, total), mask(rng));
        flip(&bed, Select::Kind(OpKind::GetRange), Calls::Nth(1), off, m);
        let (gets, refetch) = (bed.ranges().len(), bed.tier.stats().remote_verify_refetch);
        let got = bed.tier.read_batch(&[hint(&b, 0), hint(&b, 2)]);
        bed.settle();
        assert_eq!(
            bed.ranges().get(gets),
            Some(&(0..total as u64)),
            "{f:?}: the first GET is the merged one"
        );
        assert_eq!(got.len(), 2);
        // Whatever is served is the original, whatever was flipped.
        assert_eq!(
            got[0].as_ref().expect("extent 0"),
            &sealed(&b, 0),
            "{f:?}: flip at {off}"
        );
        assert_eq!(
            got[1].as_ref().expect("extent 2"),
            &sealed(&b, 2),
            "{f:?}: flip at {off}"
        );
        let refetched = bed.tier.stats().remote_verify_refetch - refetch;
        if off < end0 || off >= start2 {
            assert_eq!(refetched, 1, "{f:?}: the flip at {off} was caught");
            assert_eq!(bed.ranges().len() - gets, 2, "{f:?}: one extent again");
            caught += 1;
        } else {
            assert_eq!(refetched, 0, "{f:?}: the gap at {off} is nobody's");
            assert_eq!(bed.ranges().len() - gets, 1, "{f:?}: one GET");
            ignored += 1;
        }
        for ext in [0, 2] {
            bed.tier.reject_extent(&hint(&b, ext));
        }
        ran += 1;
    }
    assert!(caught > 0 && ignored > 0, "{f:?}: both kinds of flip ran");
    ran
}

fn node_flips(f: &Fixture, rng: &mut Rng) -> u64 {
    let bed = Bed::sync(f, Opts::default());
    let b = build(f, ContainerKind::MapPack, obj(3), 9, 3);
    bed.put_sync(&b);
    let loc = |i: usize| NodeLoc {
        pack: b.id,
        off: b.extents[i].off,
        len: u32::try_from(b.extents[i].len).expect("len"),
    };
    let mut refused = 0;
    for i in 0..NODES {
        let n = usize::try_from(rng.below(3)).expect("node");
        let (off, m) = (offsets(rng, i, b.extents[n].len), mask(rng));
        flip(&bed, Select::Kind(OpKind::GetRange), Calls::Every, off, m);
        let mut out = Vec::new();
        let got = bed.tier.packs().read_node(loc(n), &mut out);
        bed.settle();
        assert!(
            got.is_err(),
            "{f:?}: flip {m:#x} at {off} of node {n} was served"
        );
        assert!(out.is_empty());
        assert!(
            !bed.tier.slab().expect("slab").contains(&Key::node(
                b.id.raw(),
                loc(n).off,
                loc(n).len
            )),
            "{f:?}: a refused node was cached"
        );
        refused += 1;
    }
    bed.fault.clear();
    let mut out = Vec::new();
    bed.tier
        .packs()
        .read_node(loc(0), &mut out)
        .expect("an unflipped read");
    assert_eq!(out, sealed(&b, 0), "{f:?}");
    refused
}

/// The footer is two GETs: the 64-byte trailer, then the envelope. A flip in
/// either is an error and no sidecar is written.
fn footer_flips(f: &Fixture, rng: &mut Rng) -> u64 {
    let bed = Bed::sync(f, Opts::default());
    let b: Built = build(f, ContainerKind::Segment, obj(4), 10, 3);
    bed.put_sync(&b);
    let envelope = b.envelope().len();
    let mut refused = 0;
    for i in 0..FOOTERS {
        let (nth, len) = if i % 4 == 0 { (1, 64) } else { (2, envelope) };
        let (off, m) = (offsets(rng, i, len), mask(rng));
        flip(
            &bed,
            Select::Kind(OpKind::GetRange),
            Calls::Nth(nth),
            off,
            m,
        );
        let got = bed.tier.footer(b.id);
        assert!(
            got.is_err(),
            "{f:?}: flip {m:#x} at {off} of GET {nth} of the footer was served"
        );
        assert_eq!(
            bed.tier.sidecars().expect("sidecars").stats().files,
            0,
            "{f:?}: a footer that failed was written down"
        );
        refused += 1;
    }
    bed.fault.clear();
    assert!(
        bed.tier.footer(b.id).is_ok(),
        "{f:?}: the unflipped footer opens"
    );
    refused
}
