//! Map nodes through the tier: local pack, slab, bucket (`map/<pack>`), the
//! checks a node passes before it is cached, `reject_node`, and pack footers.

mod miss_common;

use lunix_cache::tier::footer::open_whole;
use lunix_format::node::{NodeLoc, MAX_NODE_EXTENT_LEN};
use lunix_format::segment::ContainerKind;
use lunix_format::CryptoMode;
use lunix_iface::store::PackRead;
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use miss_common::real::{build, cells, fixture, obj, Built};
use miss_common::tier::{sealed, Bed, Opts};

fn loc(b: &Built, i: usize) -> NodeLoc {
    let e = &b.extents[i];
    NodeLoc {
        pack: b.id,
        off: e.off,
        len: u32::try_from(e.len).expect("len"),
    }
}

fn read(bed: &Bed, l: NodeLoc) -> lunix_iface::Result<Vec<u8>> {
    let mut out = Vec::new();
    let r = bed.tier.packs().read_node(l, &mut out).map(|()| out);
    bed.settle();
    r
}

#[test]
fn node_roundtrip() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::MapPack, obj(1), 1, 4);
        bed.put_sync(&b);
        for i in 0..4 {
            assert_eq!(
                read(&bed, loc(&b, i)).unwrap_or_else(|e| panic!("{f:?} {i}: {e}")),
                sealed(&b, i)
            );
        }
        assert_eq!(bed.count(OpKind::GetRange), 4);
        // The flights of nodes are counted apart from the data's (review 31 S6).
        let st = bed.tier.stats();
        assert_eq!(
            (st.node_flights_started, st.flights_started),
            (4, 0),
            "{f:?}"
        );
        // Keyed on map/<pack>, never on segments/.
        assert!(bed.reads().iter().all(|o| o.key.contains("/map/")), "{f:?}");
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 4);
        for i in 0..4 {
            assert_eq!(read(&bed, loc(&b, i)).expect("slab"), sealed(&b, i));
        }
        assert_eq!(
            bed.count(OpKind::GetRange),
            4,
            "{f:?}: the slab was skipped"
        );
    }
}

#[test]
fn a_local_pack_is_read_first_and_the_listing_is_local() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::MapPack, obj(2), 2, 3);
        bed.install_local(&b);
        bed.put_sync(&b);
        assert_eq!(read(&bed, loc(&b, 1)).expect("local"), sealed(&b, 1));
        assert!(bed.reads().is_empty(), "{f:?}");
        let remote = build(&f, ContainerKind::MapPack, obj(3), 3, 3);
        bed.put_sync(&remote);
        let packs = bed.tier.packs().list_packs().expect("list");
        assert_eq!(packs.len(), 1, "{f:?}: a remote pack was listed");
        assert_eq!(packs[0].pack, b.id);
    }
}

#[test]
fn reject_node_drops_the_copy() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::MapPack, obj(4), 4, 3);
    bed.put_sync(&b);
    let l = loc(&b, 2);
    read(&bed, l).expect("read");
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 1);
    bed.tier.packs().reject_node(l);
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 0);
    read(&bed, l).expect("again");
    assert_eq!(bed.count(OpKind::GetRange), 2);
}

#[test]
fn a_flipped_node_is_refused_and_not_cached() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::MapPack, obj(5), 5, 3);
        bed.put_sync(&b);
        bed.fault.script(
            Select::AnyGet,
            "",
            Calls::Every,
            Fault::Corrupt {
                offset: 70,
                mask: 0x02,
            },
        );
        let e = read(&bed, loc(&b, 0)).expect_err("a flipped node");
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 0);
        assert_eq!(bed.count(OpKind::GetRange), 2, "one refetch");
    }
}

#[test]
fn a_location_that_cannot_be_a_node_asks_nothing() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::MapPack, obj(6), 6, 2);
    bed.put_sync(&b);
    for len in [0, MAX_NODE_EXTENT_LEN + 1] {
        let mut l = loc(&b, 0);
        l.len = len;
        let e = read(&bed, l).expect_err("bad length");
        assert_eq!(e.kind(), ErrorKind::Corrupt, "len {len}");
    }
    assert!(bed.reads().is_empty());
}

#[test]
fn a_missing_pack_is_not_found() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::MapPack, obj(7), 7, 2);
    let e = read(&bed, loc(&b, 0)).expect_err("absent");
    assert_eq!(e.kind(), ErrorKind::NotFound);
    assert_eq!(bed.count(OpKind::GetRange), 1);
}

#[test]
fn pack_footer_is_fetched_authenticated_and_kept() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::MapPack, obj(8), 8, 3);
        bed.put_sync(&b);
        let want = open_whole(&*f.meta, f.ovh, b.kind, b.id, &b.object)
            .expect("opens")
            .0
            .body;
        assert_eq!(
            bed.tier.packs().pack_footer(b.id).expect("footer"),
            want,
            "{f:?}"
        );
        let ops = bed.reads().len();
        assert_eq!(bed.tier.packs().pack_footer(b.id).expect("sidecar"), want);
        assert_eq!(bed.reads().len(), ops);
        // A pack and a segment share one id counter: the sidecar is by id.
        assert_eq!(bed.tier.status().sidecars.expect("s").files, 1);
        // A local pack's footer is the local one.
        let local = build(&f, ContainerKind::MapPack, obj(9), 9, 2);
        bed.install_local(&local);
        bed.tier
            .packs()
            .pack_footer(local.id)
            .expect("local footer");
        assert_eq!(bed.reads().len(), ops);
    }
}

/// The `gc()` view of the packs looks the slab up and never inserts a node,
/// and reads its nodes and footers in class `Gc` (never hedged, no demand
/// pool), as the segments' `gc()` view does (review 31 S2). The class itself is
/// the backend's business: this shows the view's class and what only a `Gc`
/// flight does, which is to skip the insert.
#[test]
fn the_gc_view_of_the_packs_never_inserts_a_node() {
    use lunix_s3::ReadClass;
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::MapPack, obj(1), 1, 4);
        bed.put_sync(&b);
        let gc = bed.tier.packs().gc();
        assert_eq!(gc.class(), ReadClass::Gc);
        assert_eq!(bed.tier.gc().packs().class(), ReadClass::Gc);
        assert_eq!(bed.tier.packs().class(), ReadClass::Demand);
        for round in 1..=2u64 {
            let mut out = Vec::new();
            gc.read_node(loc(&b, 1), &mut out).expect("gc read");
            bed.settle();
            assert_eq!(out, sealed(&b, 1));
            assert_eq!(
                bed.count(OpKind::GetRange),
                round,
                "{f:?}: the gc view cached"
            );
            let slab = bed.tier.status().slab.expect("slab");
            assert_eq!((slab.entries, slab.inserts), (0, 0), "{f:?}");
        }
        assert_eq!(bed.tier.stats().inserts_skipped_gc, 2, "{f:?}");
        gc.pack_footer(b.id).expect("footer");
        // The demand view fills the slab, and the gc view then finds it.
        assert_eq!(read(&bed, loc(&b, 1)).expect("demand"), sealed(&b, 1));
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 1);
        let before = bed.count(OpKind::GetRange);
        let mut out = Vec::new();
        gc.read_node(loc(&b, 1), &mut out).expect("gc hit");
        assert_eq!(
            bed.count(OpKind::GetRange),
            before,
            "{f:?}: the slab was skipped"
        );
    }
}
