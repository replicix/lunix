//! The read path end to end over a fault bucket: the tiers in order (local,
//! slab, bucket), what the views insert, what a cached read never does, and the
//! constructor's refusals. The extent matrix: three modes, 16 and 64 KiB.

mod miss_common;

use lunix_cache::tier::TierError;
use lunix_format::segment::ContainerKind;
use lunix_format::{CryptoMode, IdLen};
use lunix_iface::store::SegmentStore;
use lunix_iface::ErrorKind;
use lunix_s3fault::OpKind;
use miss_common::real::{build, cells, fixture, obj};
use miss_common::tier::{hint, sealed, Bed, Opts};

fn read(bed: &Bed, h: &lunix_format::Hint) -> lunix_iface::Result<Vec<u8>> {
    let mut out = Vec::new();
    let r = bed.tier.read_extent(h, &mut out).map(|()| out);
    bed.settle();
    r
}

#[test]
fn miss_roundtrip() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(5), 1, 6);
        bed.put_sync(&b);
        for i in 0..6 {
            let got = read(&bed, &hint(&b, i)).unwrap_or_else(|e| panic!("{f:?} extent {i}: {e}"));
            assert_eq!(got, sealed(&b, i), "{f:?} extent {i}");
        }
        assert_eq!(bed.count(OpKind::GetRange), 6, "{f:?}: one GET per extent");
        let st = bed.tier.status();
        assert_eq!(st.slab.expect("slab").entries, 6, "{f:?}");
        assert_eq!(st.miss.remote_reads, 6);
        // The second pass is the slab's.
        for i in 0..6 {
            assert_eq!(read(&bed, &hint(&b, i)).expect("cached"), sealed(&b, i));
        }
        assert_eq!(
            bed.count(OpKind::GetRange),
            6,
            "{f:?}: the slab was skipped"
        );
        assert_eq!(bed.tier.stats().slab_hits, 6);
        // The bucket saw reads only.
        assert!(
            bed.bucket
                .ops()
                .iter()
                .all(|o| !o.kind.is_mutation() || o.kind == OpKind::Put),
            "{f:?}: the tier changed the bucket"
        );
    }
}

#[test]
fn tier_order_local_then_slab_then_remote() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let local = build(&f, ContainerKind::Segment, obj(1), 2, 3);
        let remote = build(&f, ContainerKind::Segment, obj(2), 3, 3);
        bed.install_local(&local);
        bed.put_sync(&local);
        bed.put_sync(&remote);
        // Local first: the bucket holds the same object and is not asked.
        assert_eq!(
            read(&bed, &hint(&local, 1)).expect("local"),
            sealed(&local, 1)
        );
        assert_eq!(
            bed.count(OpKind::GetRange),
            0,
            "{f:?}: the bucket came first"
        );
        assert_eq!(bed.tier.stats().local_hits, 1);
        // Not local: the bucket, once; then the slab.
        assert_eq!(
            read(&bed, &hint(&remote, 1)).expect("remote"),
            sealed(&remote, 1)
        );
        assert_eq!(bed.count(OpKind::GetRange), 1);
        assert_eq!(
            read(&bed, &hint(&remote, 1)).expect("slab"),
            sealed(&remote, 1)
        );
        assert_eq!(
            bed.count(OpKind::GetRange),
            1,
            "{f:?}: the slab was skipped"
        );
        // A restart keeps the slab: still no second GET.
        let mut bed = bed;
        bed.restart(&f);
        assert_eq!(
            read(&bed, &hint(&remote, 1)).expect("warm"),
            sealed(&remote, 1)
        );
        assert_eq!(
            bed.count(OpKind::GetRange),
            1,
            "{f:?}: the slab did not survive"
        );
    }
}

#[test]
fn a_cached_read_never_reaches_the_bucket() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(3), 4, 3);
        bed.put_sync(&b);
        let h = hint(&b, 0);
        let mut out = vec![0xEE];
        let e = bed
            .tier
            .read_extent_cached(&h, &mut out)
            .expect_err("not cached");
        assert_eq!(e.kind(), ErrorKind::NotFound, "{f:?}");
        assert_eq!(out, vec![0xEE], "a miss appended bytes");
        assert!(
            bed.reads().is_empty(),
            "{f:?}: a cached read made a request"
        );
        // Once the extent is in the slab it is a hit, and still no request.
        assert_eq!(read(&bed, &h).expect("read"), sealed(&b, 0));
        let before = bed.reads().len();
        let mut out = Vec::new();
        bed.tier.read_extent_cached(&h, &mut out).expect("a hit");
        assert_eq!(out, sealed(&b, 0));
        assert_eq!(bed.reads().len(), before);
        // A local extent is a hit too.
        bed.install_local(&b);
        let mut out = Vec::new();
        bed.tier
            .read_extent_cached(&hint(&b, 2), &mut out)
            .expect("local");
        assert_eq!(out, sealed(&b, 2));
    }
}

#[test]
fn gc_view_never_inserts() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(4), 5, 3);
        bed.put_sync(&b);
        let gc = bed.tier.gc();
        for round in 1..=2u64 {
            let mut out = Vec::new();
            gc.read_extent(&hint(&b, 0), &mut out).expect("gc read");
            bed.settle();
            assert_eq!(out, sealed(&b, 0));
            assert_eq!(
                bed.count(OpKind::GetRange),
                round,
                "{f:?}: the gc view cached"
            );
            let slab = bed.tier.status().slab.expect("slab");
            assert_eq!(slab.entries, 0, "{f:?}: the gc view filled the slab");
            assert_eq!(slab.inserts, 0);
        }
        assert_eq!(bed.tier.stats().inserts_skipped_gc, 2);
        // A demand read fills it, and the gc view then looks it up.
        assert_eq!(read(&bed, &hint(&b, 0)).expect("demand"), sealed(&b, 0));
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 1);
        let before = bed.count(OpKind::GetRange);
        let mut out = Vec::new();
        gc.read_extent(&hint(&b, 0), &mut out).expect("gc hit");
        assert_eq!(
            bed.count(OpKind::GetRange),
            before,
            "{f:?}: the gc view skipped the slab"
        );
    }
}

#[test]
fn with_no_backend_the_tier_is_a_pass_through() {
    for f in cells() {
        let opts = Opts {
            backend: false,
            ..Opts::default()
        };
        let bed = Bed::sync(&f, opts);
        let b = build(&f, ContainerKind::Segment, obj(6), 6, 2);
        bed.install_local(&b);
        assert_eq!(read(&bed, &hint(&b, 1)).expect("local"), sealed(&b, 1));
        let other = build(&f, ContainerKind::Segment, obj(7), 7, 2);
        let e = read(&bed, &hint(&other, 0)).expect_err("absent");
        assert_eq!(
            e.kind(),
            ErrorKind::NotFound,
            "{f:?}: the local error changed"
        );
        let mut out = Vec::new();
        let e = bed
            .tier
            .read_extent_cached(&hint(&other, 0), &mut out)
            .expect_err("absent");
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert!(
            bed.no_cache_dir(),
            "{f:?}: a pass-through created cache files"
        );
        assert_eq!(bed.used_cache(), 0, "{f:?}: a pass-through charged Cache");
        let st = bed.tier.status();
        assert!(st.slab.is_none() && st.inventory.is_none());
        assert_eq!(bed.count(OpKind::GetRange), 0);
    }
}

#[test]
fn reject_extent_drops_the_slab_entry() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(8), 8, 3);
        bed.put_sync(&b);
        let h = hint(&b, 1);
        assert_eq!(read(&bed, &h).expect("read"), sealed(&b, 1));
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 1);
        bed.tier.reject_extent(&h);
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 0, "{f:?}");
        // Another extent's entry is not touched, and the next read asks again.
        assert_eq!(read(&bed, &h).expect("again"), sealed(&b, 1));
        assert_eq!(bed.count(OpKind::GetRange), 2);
    }
}

#[test]
fn a_hint_that_cannot_be_an_extent_is_corrupt_and_asks_nothing() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(9), 9, 2);
    bed.put_sync(&b);
    for clen in [0, f.chunk_size + 1, u32::MAX] {
        let mut h = hint(&b, 0);
        h.clen = clen;
        let e = read(&bed, &h).expect_err("a bad hint");
        assert_eq!(e.kind(), ErrorKind::Corrupt, "clen {clen}");
    }
    assert!(bed.reads().is_empty());
}

#[test]
fn the_sync_methods_refuse_a_runtime_thread() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(9), 9, 2);
    bed.put_sync(&b);
    let rt = bed.rt.as_ref().expect("runtime");
    let e = rt
        .block_on(async { read(&bed, &hint(&b, 0)) })
        .expect_err("on a runtime thread");
    assert_eq!(e.kind(), ErrorKind::Refused);
}

#[test]
fn tier_new_refuses_lean_with_backend() {
    for mode in [CryptoMode::Integrity, CryptoMode::Encrypted] {
        let f = fixture(mode, 16 << 10, 3);
        let opts = Opts {
            id_len: IdLen::Zero,
            ..Opts::default()
        };
        let e = Bed::try_sync(&f, opts).expect_err("a lean keyed volume with a backend");
        let TierError::LeanKeyed { mode: named } = &e else {
            panic!("{mode:?}: wrong error {e}");
        };
        let want = if mode == CryptoMode::Integrity {
            "integrity"
        } else {
            "encrypted"
        };
        assert_eq!(*named, want);
        let text = e.to_string();
        assert!(
            text.contains(want),
            "the message does not name the mode: {text}"
        );
        // At the trait edge it is `Invalid`, and names the mode too.
        let edge: lunix_iface::Error = e.into();
        assert_eq!(edge.kind(), ErrorKind::Invalid);
        assert!(edge.to_string().contains(want), "{edge}");
        // A lean volume with no backend is fine (nothing is cached).
        let opts = Opts {
            id_len: IdLen::Zero,
            backend: false,
            ..Opts::default()
        };
        Bed::sync(&f, opts);
        // Lean with 16- and 32-byte prefixes is not lean.
        for id_len in [IdLen::Sixteen, IdLen::ThirtyTwo] {
            let opts = Opts {
                id_len,
                ..Opts::default()
            };
            Bed::sync(&f, opts);
        }
    }
}

#[test]
fn lean_plain_with_backend_allowed() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let opts = Opts {
        id_len: IdLen::Zero,
        ..Opts::default()
    };
    let bed = Bed::sync(&f, opts);
    let b = build(&f, ContainerKind::Segment, obj(3), 4, 2);
    bed.put_sync(&b);
    assert_eq!(
        read(&bed, &hint(&b, 0)).expect("a plain lean volume reads"),
        sealed(&b, 0)
    );
}
