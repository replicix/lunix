//! What a set of wants becomes at the bucket: neighbours merge into one
//! ranged GET, a gap of 1 MiB or more or a run over 8 MiB splits, a segment
//! the inventory sizes and the wants cover half of is one whole GET, and an
//! inventory size that is wrong costs a HEAD and a retry, never a wrong byte.

mod miss_common;

use lunix_format::segment::ContainerKind;
use lunix_format::{CryptoMode, Hint};
use lunix_iface::store::SegmentStore;
use lunix_iface::ErrorKind;
use lunix_s3fault::OpKind;
use miss_common::real::{build, fixture, obj, Built};
use miss_common::tier::{hint, sealed, Bed, Opts};

fn hints(b: &Built, idx: &[usize]) -> Vec<Hint> {
    idx.iter().map(|i| hint(b, *i)).collect()
}

fn check(bed: &Bed, b: &Built, idx: &[usize]) {
    let got = bed.tier.read_batch(&hints(b, idx));
    bed.settle();
    for (r, i) in got.into_iter().zip(idx) {
        assert_eq!(
            r.unwrap_or_else(|e| panic!("extent {i}: {e}")),
            sealed(b, *i)
        );
    }
}

#[test]
fn adjacent_wants_are_one_get() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(1), 1, 8);
    bed.put_sync(&b);
    check(&bed, &b, &[0, 1, 2, 3]);
    let first = u64::from(b.extents[0].off);
    let last = &b.extents[3];
    assert_eq!(
        bed.ranges(),
        vec![first..u64::from(last.off) + u64::try_from(last.len).expect("len")]
    );
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 4);
    // Wants out of order and with a hole inside the 1 MiB: still one GET, and
    // the bytes of the hole are not cached.
    let bed = Bed::sync(&f, Opts::default());
    bed.put_sync(&b);
    check(&bed, &b, &[6, 0, 3]);
    assert_eq!(bed.ranges().len(), 1);
    assert_eq!(
        bed.tier.status().slab.expect("slab").entries,
        3,
        "gap bytes were cached"
    );
}

#[test]
fn merge_gap_boundary() {
    // 64 extents of 16 KiB are just over 1 MiB: wants at the two ends of a
    // 72-extent segment are further apart than the gap, wants ten apart are not.
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let b = build(&f, ContainerKind::Segment, obj(2), 2, 72);
    let bed = Bed::sync(&f, Opts::default());
    bed.put_sync(&b);
    check(&bed, &b, &[0, 11]);
    assert_eq!(bed.ranges().len(), 1, "a gap of ten extents split");
    let far = Bed::sync(&f, Opts::default());
    far.put_sync(&b);
    check(&far, &b, &[0, 71]);
    assert_eq!(far.ranges().len(), 2, "a gap of 1.1 MiB merged");
    for r in far.ranges() {
        assert!(
            r.end - r.start < 2 << 20,
            "a split request read the gap: {r:?}"
        );
    }
}

#[test]
fn merge_max_splits() {
    // 20 MiB of 64 KiB extents, all wanted, size unknown: three requests, none
    // above 8 MiB, and every extent served.
    let f = fixture(CryptoMode::Plain, 64 << 10, 3);
    let b = build(&f, ContainerKind::Segment, obj(3), 3, 300);
    let bed = Bed::sync(&f, Opts::default());
    bed.put_sync(&b);
    let all: Vec<usize> = (0..300).collect();
    check(&bed, &b, &all);
    let ranges = bed.ranges();
    assert_eq!(ranges.len(), 3, "{ranges:?}");
    assert!(
        ranges.iter().all(|r| r.end - r.start <= 8 << 20),
        "{ranges:?}"
    );
    assert_eq!(bed.count(OpKind::Get), 0, "no size, no whole object");
}

#[test]
fn whole_segment_over_half() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let b = build(&f, ContainerKind::Segment, obj(4), 4, 10);
    let size = u64::try_from(b.object.len()).expect("size");
    // Six of ten extents (and the footer is small): at least half the object.
    let bed = Bed::sync(&f, Opts::default());
    bed.put_sync(&b);
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_remote(b.id, size)
        .expect("size");
    check(&bed, &b, &[0, 1, 2, 3, 4, 5]);
    assert_eq!(bed.count(OpKind::Get), 1, "one whole GET");
    assert_eq!(bed.count(OpKind::GetRange), 0);
    // Only the wanted extents are cached.
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 6);
    // The footer in the object's own tail was persisted: a mark that wants it
    // next makes no request (review 31 S1).
    assert_eq!(bed.tier.sidecars().expect("sidecars").stats().files, 1);
    let before = bed.reads().len();
    let body = bed.tier.footer(b.id).expect("footer from the sidecar");
    assert_eq!(body.entries.len(), b.extents.len());
    assert_eq!(bed.reads().len(), before, "footer() asked the bucket");
    assert_eq!(bed.tier.stats().footer_sidecar_hits, 1);
    // Five of ten is below half: ranged.
    let bed = Bed::sync(&f, Opts::default());
    bed.put_sync(&b);
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_remote(b.id, size)
        .expect("size");
    check(&bed, &b, &[0, 1, 2, 3, 4]);
    assert_eq!(
        (bed.count(OpKind::Get), bed.count(OpKind::GetRange)),
        (0, 1)
    );
    // The same six with no known size: ranged.
    let bed = Bed::sync(&f, Opts::default());
    bed.put_sync(&b);
    check(&bed, &b, &[0, 1, 2, 3, 4, 5]);
    assert_eq!(
        (bed.count(OpKind::Get), bed.count(OpKind::GetRange)),
        (0, 1)
    );
}

/// A whole region that does not match the footer's hash serves the wanted
/// extents that verify on their own and counts the failure; a damaged wanted
/// extent is an error for that extent only.
#[test]
fn whole_segment_seg_hash_checked() {
    for mode in [
        CryptoMode::Plain,
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
    ] {
        let f = fixture(mode, 16 << 10, 3);
        let b = build(&f, ContainerKind::Segment, obj(5), 5, 10);
        let size = u64::try_from(b.object.len()).expect("size");
        let damage = |extent: usize, bed: &Bed| {
            let mut broken = b.clone();
            let at = usize::try_from(broken.extents[extent].off).expect("off") + 100;
            broken.object[at] ^= 0x40;
            bed.put_sync(&broken);
            bed.tier
                .inventory()
                .expect("inventory")
                .mark_remote(b.id, size)
                .expect("size");
        };
        // A flip in an extent nobody wants: the hash fails, the wanted ones are served.
        let bed = Bed::sync(&f, Opts::default());
        damage(9, &bed);
        check(&bed, &b, &[0, 1, 2, 3, 4, 5]);
        assert_eq!(bed.tier.stats().seg_hash_failures, 1, "{mode:?}");
        assert_eq!(bed.count(OpKind::Get), 1);
        assert_eq!(
            bed.tier.sidecars().expect("sidecars").stats().files,
            0,
            "{mode:?}: a footer was kept from a region that failed its hash"
        );
        // A flip in a wanted extent: that extent is refused, the rest served.
        let bed = Bed::sync(&f, Opts::default());
        damage(2, &bed);
        let got = bed.tier.read_batch(&hints(&b, &[0, 1, 2, 3, 4, 5]));
        bed.settle();
        for (i, r) in got.into_iter().enumerate() {
            if i == 2 {
                let e = r.expect_err("the damaged extent");
                assert!(
                    matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
                    "{mode:?}: {e}"
                );
            } else {
                assert_eq!(r.expect("a clean extent"), sealed(&b, i), "{mode:?}");
            }
        }
        assert_eq!(bed.tier.stats().seg_hash_failures, 1);
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 5, "{mode:?}");
    }
}

#[test]
fn a_wrong_inventory_size_is_corrected() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let b = build(&f, ContainerKind::Segment, obj(6), 6, 10);
    let size = u64::try_from(b.object.len()).expect("size");
    for (hinted, name) in [(size - 4000, "too small"), (size + 4000, "too large")] {
        let bed = Bed::sync(&f, Opts::default());
        bed.put_sync(&b);
        let inv = bed.tier.inventory().expect("inventory");
        inv.mark_remote(b.id, hinted).expect("size");
        check(&bed, &b, &[0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(
            inv.size(b.id),
            Some(size),
            "{name}: the size was not corrected"
        );
        assert_eq!(bed.tier.stats().sizes_corrected, 1, "{name}");
        assert!(bed.count(OpKind::Head) <= 1, "{name}: more than one HEAD");
    }
}
