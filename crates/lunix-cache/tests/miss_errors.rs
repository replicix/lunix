//! What goes wrong at the bucket and what the reader sees: the exact range, a
//! timeout that is not a host error, a 404 on a named object, bytes that fail
//! their checks (one refetch, then the error), and nothing wrong ever cached.

mod miss_common;

use std::time::Duration;

use lunix_format::segment::ContainerKind;
use lunix_format::{CryptoMode, ObjId};
use lunix_iface::store::SegmentStore;
use lunix_iface::{Error, ErrorKind};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use miss_common::real::{build, cells, fixture, obj};
use miss_common::tier::{hint, sealed, Bed, Opts};

fn read(bed: &Bed, h: &lunix_format::Hint) -> lunix_iface::Result<Vec<u8>> {
    let mut out = Vec::new();
    let r = bed.tier.read_extent(h, &mut out).map(|()| out);
    bed.settle();
    r
}

#[test]
fn range_is_ovh_plus_clen() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        bed.put_sync(&b);
        let mut want = Vec::new();
        for i in [2usize, 0, 3, 1] {
            read(&bed, &hint(&b, i)).expect("read");
            let e = &b.extents[i];
            let start = u64::from(e.off);
            want.push(start..start + u64::from(f.ovh) + u64::from(e.clen));
        }
        assert_eq!(bed.ranges(), want, "{f:?}: the requested ranges");
        for r in &want {
            assert_eq!(
                r.end - r.start,
                u64::try_from(b.extents[0].len).expect("len")
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn read_timeout_gives_eio() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(2), 2, 2);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
    let h = hint(&b, 0);
    let t0 = tokio::time::Instant::now();
    let e = bed.tier.read_extent_async(&h).await.expect_err("held");
    let waited = t0.elapsed();
    assert!(
        waited >= Duration::from_secs(10) && waited < Duration::from_secs(11),
        "{waited:?}"
    );
    // The guest sees EIO for it, and the volume does not: the error is a
    // timeout of the bucket with no OS code, never the host disk's EIO or
    // EROFS (M3).
    assert_eq!(e.errno(), 5);
    let Error::Io(io) = &e else {
        panic!("not an Io error: {e}");
    };
    assert_eq!(io.raw_os_error(), None, "a timeout carries an OS code");
    assert_eq!(io.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(bed.tier.stats().remote_read_timeouts, 1);
    // Let the request finish; a later read works.
    assert_eq!(bed.fault.release_all(), 1);
    for _ in 0..200 {
        if bed.tier.status().slab.expect("slab").entries == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let got = bed
        .tier
        .read_extent_async(&h)
        .await
        .expect("after the release");
    assert_eq!(got.as_ref(), sealed(&b, 0).as_slice());
}

#[tokio::test(start_paused = true)]
async fn a_failing_bucket_is_an_error_without_an_os_code() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(3), 3, 2);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Status(500));
    let e = bed
        .tier
        .read_extent_async(&hint(&b, 0))
        .await
        .expect_err("a 500");
    assert_eq!(e.kind(), ErrorKind::Io);
    let Error::Io(io) = &e else {
        panic!("not an Io error: {e}");
    };
    assert_eq!(
        io.raw_os_error(),
        None,
        "a remote failure carries an OS code"
    );
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 0);
}

#[test]
fn notfound_on_named_object_is_corrupt() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(4), 4, 2);
        // The inventory names the segment, the bucket does not have it.
        bed.tier
            .inventory()
            .expect("inventory")
            .mark_evicted(b.id, 1 << 20)
            .expect("mark");
        let e = read(&bed, &hint(&b, 0)).expect_err("a named object is missing");
        assert_eq!(e.kind(), ErrorKind::Corrupt, "{f:?}: {e}");
        assert_eq!(bed.count(OpKind::GetRange), 1, "{f:?}: a 404 was retried");
        assert_eq!(bed.tier.stats().named_object_missing, 1);
        // An unknown segment is a stale hint (GC and compaction): NotFound.
        let other = build(&f, ContainerKind::Segment, obj(5), 5, 2);
        let e = read(&bed, &hint(&other, 0)).expect_err("unknown");
        assert_eq!(e.kind(), ErrorKind::NotFound, "{f:?}: {e}");
        assert_eq!(bed.count(OpKind::GetRange), 2);
        assert_eq!(bed.tier.stats().named_object_missing, 1);
    }
}

/// Bytes that fail their checks are refetched once and then reported; nothing
/// that failed is served or cached, and a clean copy later is.
#[test]
fn a_corrupt_response_is_refetched_once_then_refused() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(6), 6, 3);
        bed.put_sync(&b);
        bed.fault.script(
            Select::AnyGet,
            "",
            Calls::Every,
            Fault::Corrupt {
                offset: 50,
                mask: 0x10,
            },
        );
        let h = hint(&b, 1);
        let e = read(&bed, &h).expect_err("corrupt");
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        assert_eq!(bed.count(OpKind::GetRange), 2, "{f:?}: one refetch");
        let st = bed.tier.stats();
        assert_eq!(st.remote_verify_refetch, 1);
        assert_eq!(st.remote_verify_failures, 1);
        assert_eq!(
            bed.tier.status().slab.expect("slab").entries,
            0,
            "{f:?}: cached bad bytes"
        );
        // A clean bucket again: served and cached.
        bed.fault.clear();
        assert_eq!(read(&bed, &h).expect("clean"), sealed(&b, 1));
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 1);
    }
}

#[test]
fn a_transient_flip_is_cured_by_the_refetch() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(7), 7, 3);
        bed.put_sync(&b);
        bed.fault.script(
            Select::AnyGet,
            "",
            Calls::First(1),
            Fault::Corrupt {
                offset: 80,
                mask: 0x01,
            },
        );
        assert_eq!(read(&bed, &hint(&b, 2)).expect("refetched"), sealed(&b, 2));
        assert_eq!(bed.count(OpKind::GetRange), 2);
        let st = bed.tier.stats();
        assert_eq!(
            (st.remote_verify_refetch, st.remote_verify_failures),
            (1, 0)
        );
    }
}

/// Another valid extent of the volume under this name's hint (an extent that
/// is authentic but not this one) passes the tag; the id recomputed from its
/// plaintext does not match the header id the hint's neighbour carried, so the
/// tier's own checks cannot tell it from a legal extent: R1 is the engine's.
/// What the tier does refuse is an extent whose tag or id is wrong.
#[test]
fn an_extent_of_the_wrong_length_is_refused() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(8), 8, 3);
    bed.put_sync(&b);
    let mut h = hint(&b, 0);
    h.clen += 16;
    let e = read(&bed, &h).expect_err("the header says another length");
    assert!(
        matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
        "{e}"
    );
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 0);
    let _ = ObjId::from_raw(0);
}
