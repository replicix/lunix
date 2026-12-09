//! What the tier keeps besides extents: footers and their sidecars, the
//! inventory and `list`, `size`, `delete` and `reset`, and what the lease's
//! fence changes in what a 404 means.

mod miss_common;

use std::time::Duration;

use lunix_cache::tier::footer::open_whole;
use lunix_format::segment::ContainerKind;
use lunix_format::CryptoMode;
use lunix_iface::store::SegmentStore;
use lunix_iface::sync::FenceState;
use lunix_iface::ErrorKind;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use miss_common::real::{build, cells, fixture, obj, Built, Fixture};
use miss_common::tier::{hint, sealed, Bed, Opts};

fn expected(f: &Fixture, b: &Built) -> lunix_format::segment::FooterBody {
    open_whole(&*f.meta, f.ovh, b.kind, b.id, &b.object)
        .expect("a built container opens")
        .0
        .body
}

/// Runs a blocking tier call on a plain thread (a runtime's blocking pool
/// still counts as a runtime thread to the tier).
async fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(move || std::thread::spawn(f).join().expect("thread"))
        .await
        .expect("join")
}

/// Sidecars are the files named by a bare 16-hex id.
fn sidecar_names(bed: &Bed) -> Vec<String> {
    bed.disk
        .names()
        .into_iter()
        .filter(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect()
}

fn sidecar_files(bed: &Bed) -> usize {
    sidecar_names(bed).len()
}

#[test]
fn footer_remote_authenticated() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        bed.put_sync(&b);
        let got = bed
            .tier
            .footer(b.id)
            .unwrap_or_else(|e| panic!("{f:?}: {e}"));
        assert_eq!(got, expected(&f, &b), "{f:?}");
        // One HEAD for the size (the inventory has none), the trailer, the envelope.
        assert_eq!(bed.count(OpKind::Head), 1, "{f:?}");
        let size = u64::try_from(b.object.len()).expect("size");
        let footer_off = u64::try_from(b.region_len).expect("off");
        assert_eq!(
            bed.ranges(),
            vec![size - 64..size, footer_off..size - 64],
            "{f:?}"
        );
        assert_eq!(bed.tier.stats().footer_gets, 1);
        // And it is a sidecar now: the next call asks nothing.
        let ops = bed.reads().len();
        assert_eq!(bed.tier.footer(b.id).expect("sidecar"), got);
        assert_eq!(bed.reads().len(), ops, "{f:?}: the sidecar was not used");
        assert_eq!(bed.tier.stats().footer_sidecar_hits, 1);
        assert_eq!(sidecar_files(&bed), 1);
        // The sidecar is charged: what the ledger holds is what is on disk.
        let side = bed.tier.status().sidecars.expect("sidecars");
        assert_eq!(side.files, 1);
        assert!(side.bytes > 0);
        assert_eq!(
            bed.used_cache(),
            side.bytes,
            "{f:?}: the sidecar is not charged"
        );
    }
}

#[test]
fn a_footer_that_does_not_authenticate_is_refused_and_never_written() {
    for f in cells() {
        let b = build(&f, ContainerKind::Segment, obj(2), 2, 4);
        let mut bad = b.clone();
        // A flip in the middle of the footer envelope.
        let at = bad.region_len + (bad.object.len() - 64 - bad.region_len) / 2;
        bad.object[at] ^= 0x08;
        let bed = Bed::sync(&f, Opts::default());
        bed.put_sync(&bad);
        let e = bed.tier.footer(b.id).expect_err("a tampered footer");
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        assert_eq!(
            sidecar_files(&bed),
            0,
            "{f:?}: an unauthenticated footer was written"
        );
        assert_eq!(bed.used_cache(), 0);
        assert_eq!(bed.tier.status().sidecars.expect("sidecars").files, 0);
        // The footer of another segment under this name is refused too.
        let other = build(&f, ContainerKind::Segment, obj(3), 3, 4);
        let bed = Bed::sync(&f, Opts::default());
        // Object 3's bytes served under object 2's name.
        let key = bed
            .scoped()
            .volume_key(&lunix_cache::tier::footer::object_name(b.kind, b.id))
            .expect("key");
        bed.rt
            .as_ref()
            .expect("runtime")
            .block_on(bed.scoped().put_plain(
                &key,
                bytes::Bytes::from(other.object.clone()),
                lunix_s3::Lane::Bulk,
            ))
            .expect("seed");
        let e = bed.tier.footer(b.id).expect_err("another segment's footer");
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        assert_eq!(sidecar_files(&bed), 0);
    }
}

#[test]
fn the_inventory_size_saves_the_head() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(4), 4, 4);
    bed.put_sync(&b);
    let size = u64::try_from(b.object.len()).expect("size");
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_remote(b.id, size)
        .expect("size");
    assert_eq!(bed.tier.footer(b.id).expect("footer"), expected(&f, &b));
    assert_eq!(bed.count(OpKind::Head), 0);
    assert_eq!(bed.ranges().len(), 2);
}

#[test]
fn a_wrong_inventory_size_costs_one_head() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let b = build(&f, ContainerKind::Segment, obj(5), 5, 4);
    let size = u64::try_from(b.object.len()).expect("size");
    for hinted in [size - 500, size + 500] {
        let bed = Bed::sync(&f, Opts::default());
        bed.put_sync(&b);
        let inv = bed.tier.inventory().expect("inventory");
        inv.mark_remote(b.id, hinted).expect("size");
        assert_eq!(bed.tier.footer(b.id).expect("footer"), expected(&f, &b));
        assert_eq!(bed.count(OpKind::Head), 1, "hinted {hinted}");
        assert_eq!(inv.size(b.id), Some(size), "the size was not corrected");
    }
}

#[test]
fn bad_sidecar_is_refetched() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(6), 6, 3);
        bed.put_sync(&b);
        assert_eq!(bed.tier.footer(b.id).expect("first"), expected(&f, &b));
        let gets = bed.count(OpKind::GetRange);
        let name = sidecar_names(&bed).pop().expect("a sidecar");
        // A flipped byte of the envelope inside the sidecar.
        bed.disk.damage(&name, |bytes| {
            let at = bytes.len() / 2;
            bytes[at] ^= 0x01;
        });
        assert_eq!(bed.tier.footer(b.id).expect("refetched"), expected(&f, &b));
        assert_eq!(
            bed.count(OpKind::GetRange),
            gets + 2,
            "{f:?}: a bad sidecar was trusted or an error"
        );
        // Replaced by a good one: used again, and the charge is whole.
        let ops = bed.reads().len();
        assert_eq!(bed.tier.footer(b.id).expect("sidecar"), expected(&f, &b));
        assert_eq!(bed.reads().len(), ops);
        assert_eq!(
            bed.used_cache(),
            bed.tier.status().sidecars.expect("s").bytes
        );
    }
}

#[test]
fn a_sidecar_the_gate_does_not_take_is_skipped_and_counted() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let opts = Opts {
        space_capacity: 100,
        ..Opts::default()
    };
    let bed = Bed::sync(&f, opts);
    let b = build(&f, ContainerKind::Segment, obj(7), 7, 3);
    bed.put_sync(&b);
    assert_eq!(bed.tier.footer(b.id).expect("footer"), expected(&f, &b));
    assert_eq!(sidecar_files(&bed), 0);
    assert_eq!(bed.tier.status().sidecars.expect("s").skipped_space, 1);
    assert_eq!(bed.used_cache(), 0);
}

#[test]
fn an_unknown_segment_has_no_footer() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(8), 8, 2);
    let e = bed.tier.footer(b.id).expect_err("absent everywhere");
    assert_eq!(e.kind(), ErrorKind::NotFound);
    assert_eq!(bed.count(OpKind::Head), 1);
    assert_eq!(bed.count(OpKind::GetRange), 0);
    // A bucket that cannot be reached is not "absent": the mark must stop.
    bed.fault
        .script(Select::Any, "", Calls::Every, Fault::Status(403));
    let e = bed.tier.footer(b.id).expect_err("unreachable");
    assert_ne!(e.kind(), ErrorKind::NotFound, "{e}");
}

/// A segment the inventory names has a footer in the bucket or the footer
/// cannot be had: never "this segment does not exist", in any fence state.
#[test]
fn fenced_footer_404_is_not_absent() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let b = build(&f, ContainerKind::Segment, obj(9), 9, 2);
    for fence in [FenceState::Live, FenceState::Fenced] {
        let bed = Bed::sync(&f, Opts::default());
        bed.tier
            .inventory()
            .expect("inventory")
            .mark_evicted(b.id, 1 << 20)
            .expect("named");
        bed.auth.set_fence(fence);
        // Far past any grace.
        bed.clock.advance(Duration::from_secs(10_000));
        let e = bed.tier.footer(b.id).expect_err("the object is missing");
        assert_eq!(e.kind(), ErrorKind::Corrupt, "{fence:?}: {e}");
    }
}

#[test]
fn an_extent_404_means_corrupt_before_the_grace_and_notfound_after_it() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let opts = Opts {
        grace: Duration::from_secs(240),
        ..Opts::default()
    };
    let bed = Bed::sync(&f, opts);
    let b = build(&f, ContainerKind::Segment, obj(10), 10, 2);
    let named = hint(&b, 0);
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_evicted(b.id, 1 << 20)
        .expect("named");
    // The lease ran until t=100 s; the tier saw that while it was live.
    bed.auth.set_valid_until(Some(Duration::from_secs(100)));
    let read = |bed: &Bed| {
        let mut out = Vec::new();
        bed.tier.read_extent(&named, &mut out)
    };
    assert_eq!(read(&bed).expect_err("live").kind(), ErrorKind::Corrupt);
    assert!(bed.tier.status().remote_trusted);
    bed.auth.set_fence(FenceState::Fenced);
    // Inside the grace (valid_until + 240 s = 340 s): still a named object.
    bed.clock.advance(Duration::from_secs(300));
    assert_eq!(read(&bed).expect_err("grace").kind(), ErrorKind::Corrupt);
    assert!(bed.tier.status().remote_trusted);
    // Past it: not corruption, and the bucket is no longer trusted.
    bed.clock.advance(Duration::from_secs(100));
    assert_eq!(read(&bed).expect_err("past").kind(), ErrorKind::NotFound);
    assert_eq!(bed.tier.stats().remote_gone_after_fence, 1);
    assert!(!bed.tier.status().remote_trusted);
    // Sticky: nothing the tier sees later makes it trusted again, a lease that
    // reads as live included (only `reset` does).
    bed.auth.set_fence(FenceState::Live);
    bed.put_sync(&b);
    let mut out = Vec::new();
    bed.tier
        .read_extent(&hint(&b, 1), &mut out)
        .expect("a read that works");
    assert!(
        !bed.tier.status().remote_trusted,
        "trust came back by itself"
    );
    bed.tier.reset().expect("reset");
    assert!(bed.tier.status().remote_trusted);
}

#[test]
fn a_tier_built_while_fenced_counts_as_past_the_grace() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let opts = Opts {
        fenced: true,
        ..Opts::default()
    };
    let bed = Bed::sync(&f, opts);
    let b = build(&f, ContainerKind::Segment, obj(11), 11, 2);
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_evicted(b.id, 1 << 20)
        .expect("named");
    let mut out = Vec::new();
    let e = bed
        .tier
        .read_extent(&hint(&b, 0), &mut out)
        .expect_err("404");
    assert_eq!(e.kind(), ErrorKind::NotFound);
    assert!(!bed.tier.status().remote_trusted);
}

#[test]
fn fenced_slab_reads_continue() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(12), 12, 2);
    bed.put_sync(&b);
    let mut out = Vec::new();
    bed.tier.read_extent(&hint(&b, 0), &mut out).expect("read");
    bed.settle();
    bed.auth.set_fence(FenceState::Fenced);
    bed.clock.advance(Duration::from_secs(10_000));
    let mut out = Vec::new();
    bed.tier
        .read_extent(&hint(&b, 0), &mut out)
        .expect("the slab still serves");
    assert_eq!(out, sealed(&b, 0));
    // And a bucket read that still works is served and cached.
    let mut out = Vec::new();
    bed.tier
        .read_extent(&hint(&b, 1), &mut out)
        .expect("a fenced miss");
    assert_eq!(out, sealed(&b, 1));
}

#[test]
fn inventory_rebuild_from_list() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let mut bed = Bed::sync(&f, Opts::default());
    let local = build(&f, ContainerKind::Segment, obj(1), 1, 2);
    bed.install_local(&local);
    bed.put_sync(&local);
    // 2500 remote segments over three pages, and names that are not segments.
    let rt = bed.rt.as_ref().expect("runtime");
    let be = bed.scoped();
    rt.block_on(async {
        for n in 2..2502u64 {
            let id = obj(n);
            let key = be
                .volume_key(&lunix_format::paths::segment(id))
                .expect("key");
            be.put_plain(&key, bytes::Bytes::from_static(b"x"), lunix_s3::Lane::Bulk)
                .await
                .expect("seed");
        }
        for junk in ["segments/zz", "segments/0000010000000001.seg", "segments/"] {
            if let Ok(key) = be.volume_key(junk) {
                be.put_plain(&key, bytes::Bytes::from_static(b"j"), lunix_s3::Lane::Bulk)
                    .await
                    .expect("seed junk");
            }
        }
    });
    let all = bed.tier.list().expect("list");
    assert_eq!(all.len(), 2501, "the local one and 2500 remote ones");
    assert!(all.windows(2).all(|w| w[0].seg < w[1].seg), "not ascending");
    let mine = all.iter().find(|s| s.seg == local.id).expect("local");
    assert_eq!(
        mine.size_bytes,
        u64::try_from(local.object.len()).expect("len")
    );
    let pages = bed.count(OpKind::List);
    assert!(pages >= 3, "{pages} pages");
    let inv = bed.tier.inventory().expect("inventory");
    assert!(inv.listed());
    assert_eq!(inv.entries().len(), 2500, "a local segment got a record");
    // A second list asks nothing, and a restart keeps the inventory.
    assert_eq!(bed.tier.list().expect("again").len(), 2501);
    assert_eq!(bed.count(OpKind::List), pages);
    bed.restart(&f);
    assert_eq!(bed.tier.list().expect("after restart").len(), 2501);
    assert_eq!(bed.count(OpKind::List), pages, "the restart listed again");
    // list_local never shows a remote name.
    assert_eq!(bed.tier.list_local().expect("local").len(), 1);
}

#[test]
fn list_rebuild_failure_is_error() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let local = build(&f, ContainerKind::Segment, obj(1), 1, 2);
    bed.install_local(&local);
    bed.fault
        .script(OpKind::List, "", Calls::Every, Fault::Status(403));
    let e = bed.tier.list().expect_err("the LIST failed");
    assert_ne!(e.kind(), ErrorKind::NotFound);
    let inv = bed.tier.inventory().expect("inventory");
    assert!(!inv.listed(), "a failed LIST marked the inventory complete");
    assert_eq!(inv.stats().writes, 0, "a failed LIST persisted something");
    // Never a local-only answer, however many times it is asked.
    assert!(bed.tier.list().is_err());
    // A good bucket: the same call works.
    bed.fault.clear();
    assert_eq!(bed.tier.list().expect("list").len(), 1);
    assert!(inv.listed());
}

#[test]
fn size_is_local_then_inventory_and_asks_nothing() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let local = build(&f, ContainerKind::Segment, obj(1), 1, 2);
    let evicted = build(&f, ContainerKind::Segment, obj(2), 2, 2);
    bed.install_local(&local);
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_evicted(evicted.id, 4321)
        .expect("evicted");
    assert_eq!(
        bed.tier.size(local.id).expect("local"),
        Some(u64::try_from(local.object.len()).expect("len"))
    );
    assert_eq!(bed.tier.size(evicted.id).expect("evicted"), Some(4321));
    assert_eq!(bed.tier.size(obj(3)).expect("unknown"), None);
    assert!(bed.bucket.ops().is_empty());
}

#[test]
fn delete_drops_slab_sidecar_inventory() {
    for f in cells() {
        let mut bed = Bed::sync(&f, Opts::default());
        let (a, b) = (
            build(&f, ContainerKind::Segment, obj(1), 1, 4),
            build(&f, ContainerKind::Segment, obj(2), 2, 4),
        );
        bed.put_sync(&a);
        bed.put_sync(&b);
        for s in [&a, &b] {
            for i in 0..3 {
                let mut out = Vec::new();
                bed.tier.read_extent(&hint(s, i), &mut out).expect("read");
            }
            bed.settle();
            bed.tier.footer(s.id).expect("footer");
            bed.tier
                .inventory()
                .expect("inventory")
                .mark_remote(s.id, u64::try_from(s.object.len()).expect("len"))
                .expect("mark");
        }
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 6);
        assert_eq!(sidecar_files(&bed), 2);
        bed.install_local(&a);
        let freed = bed.tier.delete(a.id).expect("delete");
        assert_eq!(freed, u64::try_from(a.object.len()).expect("len"), "{f:?}");
        let check = |bed: &Bed, when: &str| {
            let slab = bed.tier.slab().expect("slab");
            assert_eq!(
                slab.stats().entries,
                3,
                "{f:?} {when}: the slab kept the segment"
            );
            for i in 0..3 {
                assert!(
                    !slab.contains(&lunix_cache::slab::entry::Key::data(&hint(&a, i))),
                    "{f:?} {when}: an entry of the deleted segment stayed"
                );
                assert!(slab.contains(&lunix_cache::slab::entry::Key::data(&hint(&b, i))));
            }
            let side = bed.tier.sidecars().expect("sidecars");
            assert_eq!(side.ids(), vec![b.id], "{f:?} {when}: the sidecar stayed");
            let inv = bed.tier.inventory().expect("inventory");
            assert!(
                inv.get(a.id).is_none(),
                "{f:?} {when}: the inventory kept it"
            );
            assert!(inv.get(b.id).is_some());
            assert_eq!(
                bed.used_cache(),
                slab.stats().file_bytes + side.stats().bytes,
                "{f:?} {when}"
            );
        };
        check(&bed, "after");
        // The deletion is idempotent, and survives a restart.
        assert_eq!(bed.tier.delete(a.id).expect("again"), 0);
        bed.restart(&f);
        check(&bed, "after a restart");
    }
}

/// A fetch that started before the delete must not put the deleted segment
/// back in the cache when it finishes (N11).
#[tokio::test(start_paused = true)]
async fn a_delete_during_a_fetch_drops_its_insert() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(3), 3, 3);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
    let t = bed.tier.clone();
    let h = hint(&b, 1);
    let read = tokio::spawn(async move { t.read_extent_async(&h).await });
    for _ in 0..100 {
        if !bed.bucket.held().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let t = bed.tier.clone();
    let id = b.id;
    on_thread(move || t.delete(id)).await.expect("delete");
    bed.fault.release_all();
    let got = read
        .await
        .expect("task")
        .expect("the reader still gets its bytes");
    assert_eq!(got.as_ref(), sealed(&b, 1).as_slice());
    bed.settle_async().await;
    assert_eq!(
        bed.tier.status().slab.expect("slab").entries,
        0,
        "a late insert put the deleted segment back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn reset_clears_everything_and_late_work_persists_nothing() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let a = build(&f, ContainerKind::Segment, obj(1), 1, 3);
    let b = build(&f, ContainerKind::Segment, obj(2), 2, 3);
    bed.put(&a).await;
    bed.put(&b).await;
    // State to clear: slab entries, a sidecar, an inventory record.
    for i in 0..3 {
        bed.tier
            .read_extent_async(&hint(&a, i))
            .await
            .expect("read");
    }
    bed.settle_async().await;
    let t = bed.tier.clone();
    let aid = a.id;
    on_thread(move || t.footer(aid)).await.expect("footer");
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_remote(a.id, 99)
        .expect("mark");
    assert!(bed.used_cache() > 0);
    // Two fetches in flight when the reset comes: an extent and a footer.
    bed.fault
        .script(Select::AnyGet, "", Calls::First(2), Fault::Hold);
    let (t1, t2) = (bed.tier.clone(), bed.tier.clone());
    let h = hint(&b, 0);
    let bid = b.id;
    let extent = tokio::spawn(async move { t1.read_extent_async(&h).await });
    let footer = tokio::spawn(on_thread(move || t2.footer(bid)));
    for _ in 0..200 {
        if bed.bucket.held().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(bed.bucket.held().len() >= 2, "the fetches did not start");
    let t = bed.tier.clone();
    on_thread(move || t.reset()).await.expect("reset");
    let slab = bed.tier.status().slab.expect("slab");
    assert_eq!((slab.entries, slab.files), (0, 0));
    assert_eq!(bed.tier.status().sidecars.expect("s").files, 0);
    assert_eq!(bed.tier.inventory().expect("inventory").entries().len(), 0);
    assert!(bed.tier.inventory().expect("inventory").needs_rebuild());
    assert_eq!(bed.used_cache(), 0, "reset left a Cache charge");
    // The fetches finish and answer their readers, and persist nothing.
    bed.fault.release_all();
    let got = extent
        .await
        .expect("task")
        .unwrap_or_else(|e| panic!("the extent reader: {e}"));
    assert_eq!(got.as_ref(), sealed(&b, 0).as_slice());
    footer.await.expect("task").expect("the footer reader");
    bed.settle_async().await;
    assert_eq!(
        bed.tier.status().slab.expect("slab").entries,
        0,
        "a late insert survived the reset"
    );
    assert_eq!(
        bed.tier.status().sidecars.expect("s").files,
        0,
        "a late sidecar survived the reset"
    );
    assert_eq!(bed.used_cache(), 0);
    // And the tier works again.
    bed.fault.clear();
    bed.tier
        .read_extent_async(&hint(&b, 1))
        .await
        .expect("after reset");
    bed.settle_async().await;
    assert_eq!(bed.tier.status().slab.expect("slab").entries, 1);
}

#[test]
fn footer_shows() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        let other = build(&f, ContainerKind::Segment, obj(2), 2, 4);
        bed.put_sync(&b);
        // The footer cannot be had: an error, never "no".
        bed.fault
            .script(Select::Any, "", Calls::Every, Fault::Status(403));
        let e = bed
            .tier
            .footer_shows(b.id, &b.extents[0].id)
            .expect_err("unobtainable");
        assert_ne!(e.kind(), ErrorKind::NotFound, "{f:?}");
        bed.fault.clear();
        assert!(
            bed.tier.footer_shows(b.id, &b.extents[2].id).expect("in"),
            "{f:?}"
        );
        // An id the footer does not carry (another segment's chunk): false.
        assert!(
            !bed.tier
                .footer_shows(b.id, &other.extents[0].id)
                .expect("out"),
            "{f:?}"
        );
    }
}

#[test]
fn a_restart_charges_what_is_on_disk() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let mut bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(1), 1, 4);
    bed.put_sync(&b);
    for i in 0..4 {
        let mut out = Vec::new();
        bed.tier.read_extent(&hint(&b, i), &mut out).expect("read");
    }
    bed.settle();
    bed.tier.footer(b.id).expect("footer");
    let before = bed.used_cache();
    assert!(before > 0);
    bed.restart(&f);
    assert_eq!(
        bed.used_cache(),
        before,
        "a restart did not charge what exists"
    );
}

/// Claiming and Fencing park writes, not reads: misses are served, a 404 on a
/// named object is still corruption (the lease may come back), and the bucket
/// stays trusted however late the clock is.
#[test]
fn claiming_reads_continue() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    for fence in [
        FenceState::Claiming,
        FenceState::Fencing {
            since: Duration::from_secs(1),
        },
    ] {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(13), 13, 3);
        let gone = build(&f, ContainerKind::Segment, obj(14), 14, 1);
        bed.put_sync(&b);
        bed.tier
            .inventory()
            .expect("inventory")
            .mark_evicted(gone.id, 1 << 20)
            .expect("named");
        bed.auth.set_valid_until(Some(Duration::from_secs(100)));
        bed.auth.set_fence(fence);
        bed.clock.advance(Duration::from_secs(10_000));
        let mut out = Vec::new();
        bed.tier
            .read_extent(&hint(&b, 1), &mut out)
            .expect("a miss is served");
        assert_eq!(out, sealed(&b, 1), "{fence:?}");
        let mut out = Vec::new();
        let e = bed
            .tier
            .read_extent(&hint(&gone, 0), &mut out)
            .expect_err("missing");
        assert_eq!(e.kind(), ErrorKind::Corrupt, "{fence:?}: {e}");
        assert!(bed.tier.status().remote_trusted, "{fence:?}");
        assert_eq!(bed.tier.stats().remote_gone_after_fence, 0);
    }
}

/// The status reads the fence itself: a tier that was built fenced and has
/// served nothing yet is already not trusted.
#[test]
fn status_of_an_idle_fenced_tier_is_untrusted() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(
        &f,
        Opts {
            fenced: true,
            ..Opts::default()
        },
    );
    assert!(!bed.tier.status().remote_trusted);
    // A live tier whose lease later fences, past the grace, with no read in
    // between.
    let live = Bed::sync(&f, Opts::default());
    live.auth.set_valid_until(Some(Duration::from_secs(100)));
    assert!(live.tier.status().remote_trusted);
    live.auth.set_fence(FenceState::Fenced);
    live.clock.advance(Duration::from_secs(300));
    assert!(live.tier.status().remote_trusted, "inside the grace");
    live.clock.advance(Duration::from_secs(100));
    assert!(!live.tier.status().remote_trusted, "past the grace");
}

/// A segment that is local and also named by the inventory (the state M12
/// leaves if it crashes between `mark_evicted` and the unlink) whose inventory
/// rewrite fails: `delete` fails before the local file goes, so the bytes it
/// frees are still there for the retry to report. The collector releases the
/// `Segments` charge by that figure (review 30 S3).
#[test]
fn a_delete_that_fails_on_the_inventory_frees_nothing_and_the_retry_does() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let a = build(&f, ContainerKind::Segment, obj(1), 1, 3);
        let n = u64::try_from(a.object.len()).expect("len");
        bed.install_local(&a);
        bed.inventory_name(a.id, n);
        assert_eq!(bed.tier.size(a.id).expect("size"), Some(n));

        bed.disk.fail_writes(true);
        let e = bed.tier.delete(a.id).expect_err("the rewrite fails");
        assert_eq!(e.kind(), ErrorKind::Io, "{f:?}");
        assert_eq!(
            bed.store.size(a.id).expect("local size"),
            Some(n),
            "{f:?}: the local file went before the failure"
        );
        assert!(bed.tier.inventory().expect("inv").get(a.id).is_some());

        bed.disk.fail_writes(false);
        assert_eq!(
            bed.tier.delete(a.id).expect("retry"),
            n,
            "{f:?}: the retry lost the freed bytes"
        );
        assert_eq!(bed.store.size(a.id).expect("local size"), None);
        assert!(bed.tier.inventory().expect("inv").get(a.id).is_none());
    }
}

/// The `Cache` charge has an owner: a tier whose build fails part-way, once
/// the slab has charged its files, and a tier that is dropped both give it
/// back, so a retry or a second tier on the same gate does not charge twice
/// (review 30 S5).
#[test]
fn a_tier_that_fails_to_build_or_is_dropped_gives_its_cache_charge_back() {
    use lunix_cache::tier::TieredSegments;
    use lunix_iface::space::{SpaceGate, SpaceKind};
    use lunix_testkit::space::{MemSpace, MemSpaceConfig};
    use miss_common::tier::{config_of, deps_of};

    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(1), 1, 3);
    bed.put_sync(&b);
    for i in 0..3 {
        let mut out = Vec::new();
        bed.tier.read_extent(&hint(&b, i), &mut out).expect("read");
    }
    bed.settle();
    bed.tier.footer(b.id).expect("footer");
    bed.tier.shutdown().expect("shutdown");
    let held = bed.used_cache();
    assert!(held > 0, "nothing was cached");

    // A new process's gate, and builds whose power goes at the k-th file
    // operation from the start of the build.
    let gate = MemSpace::new(MemSpaceConfig::new(1 << 40), bed.clock.clone());
    let charged = || gate.snapshot().by_kind[SpaceKind::Cache.index()];
    let build_tier = || {
        TieredSegments::new(
            deps_of(
                &f,
                &bed.opts,
                &bed.local,
                &bed.be,
                &gate,
                bed.bomb.clone(),
                &bed.clock,
                &bed.disk,
                bed.handle(),
            ),
            config_of(&f, &bed.opts),
        )
    };
    let mut failed = 0u64;
    let mut built = None;
    for k in 1..=64 {
        bed.disk.die_after(bed.disk.ops() + k);
        let r = build_tier();
        bed.disk.revive();
        match r {
            Err(_) => {
                failed += 1;
                assert_eq!(
                    charged(),
                    0,
                    "a build that failed at call {k} kept its charge"
                );
            }
            Ok(t) => {
                built = Some(t);
                break;
            }
        }
    }
    assert!(failed >= 2, "no build failed part-way ({failed})");
    let tier = built.expect("a build that no power loss reached");
    assert_eq!(charged(), held, "the files are charged once");

    // A second tier on the same gate (the old one still alive) charges the
    // files again, and gives them back when it goes.
    let second = build_tier().expect("second tier");
    assert_eq!(charged(), held * 2);
    second.shutdown().expect("shutdown");
    drop(second);
    let wait = |want: u64| {
        let t0 = std::time::Instant::now();
        while charged() != want {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the charge stayed at {} (wanted {want})",
                charged()
            );
            std::thread::yield_now();
        }
    };
    wait(held);
    tier.shutdown().expect("shutdown");
    drop(tier);
    wait(0);
}

/// A fetch that starts after `delete(S)` (the object is still in the bucket
/// until M14 deletes it) persists no sidecar and no slab entry for it, while
/// the reader is still answered (review 30 S7).
#[test]
fn a_fetch_that_starts_after_the_delete_persists_nothing() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let (gone, kept) = (
            build(&f, ContainerKind::Segment, obj(1), 1, 3),
            build(&f, ContainerKind::Segment, obj(2), 2, 3),
        );
        bed.put_sync(&gone);
        bed.put_sync(&kept);
        bed.inventory_name(gone.id, u64::try_from(gone.object.len()).expect("len"));
        bed.tier.delete(gone.id).expect("delete");
        assert_eq!(bed.tier.delete(gone.id).expect("again"), 0);

        let mut out = Vec::new();
        bed.tier
            .read_extent(&hint(&gone, 0), &mut out)
            .expect("still answered");
        assert_eq!(out, sealed(&gone, 0), "{f:?}");
        let body = bed.tier.footer(gone.id).expect("footer");
        assert_eq!(body, expected(&f, &gone), "{f:?}");
        bed.settle();
        assert_eq!(
            bed.tier.status().slab.expect("slab").entries,
            0,
            "{f:?}: a slab entry of the deleted segment"
        );
        assert_eq!(
            sidecar_files(&bed),
            0,
            "{f:?}: a sidecar of the deleted segment"
        );
        assert_eq!(bed.used_cache(), 0, "{f:?}");
        assert_eq!(bed.tier.stats().inserts_skipped_stale, 2, "{f:?}");

        // Another segment is cached as ever.
        let mut out = Vec::new();
        bed.tier
            .read_extent(&hint(&kept, 0), &mut out)
            .expect("read");
        bed.tier.footer(kept.id).expect("footer");
        bed.settle();
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 1, "{f:?}");
        assert_eq!(sidecar_files(&bed), 1, "{f:?}");
    }
}

/// The bucket is trusted again only by a reset that cleared everything: one
/// that failed part-way leaves it untrusted, and the retry that succeeds
/// trusts it (review 30 S8).
#[test]
fn a_failed_reset_does_not_trust_the_bucket_again() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let bed = Bed::sync(
        &f,
        Opts {
            fenced: true,
            ..Opts::default()
        },
    );
    assert!(!bed.tier.status().remote_trusted, "built fenced");
    // The lease reads as live again; the distrust is sticky.
    bed.auth.set_fence(FenceState::Live);
    assert!(!bed.tier.status().remote_trusted);

    bed.disk.die_after(bed.disk.ops() + 1);
    bed.tier
        .reset()
        .expect_err("the power goes during the reset");
    bed.disk.revive();
    assert!(
        !bed.tier.status().remote_trusted,
        "a reset that failed trusted the bucket"
    );
    bed.tier.reset().expect("the retry");
    assert!(bed.tier.status().remote_trusted);
}

/// After `shutdown` every read that needs the bucket fails with `Closed`: the
/// footer fetch and the inventory's rebuild LIST included, and they ask the
/// bucket for nothing. What a sidecar or the local files answer still stands
/// (review 31 N7).
#[test]
fn after_shutdown_footers_and_the_list_rebuild_fail_closed() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let (cached, other) = (
        build(&f, ContainerKind::Segment, obj(1), 1, 3),
        build(&f, ContainerKind::Segment, obj(2), 2, 3),
    );
    bed.put_sync(&cached);
    bed.put_sync(&other);
    bed.tier.footer(cached.id).expect("footer");
    assert_eq!(sidecar_files(&bed), 1);
    bed.tier.shutdown().expect("shutdown");
    let reads = bed.reads().len();

    assert_eq!(
        bed.tier.footer(other.id).expect_err("closed").kind(),
        ErrorKind::Closed
    );
    assert_eq!(
        bed.tier.list().expect_err("closed").kind(),
        ErrorKind::Closed
    );
    assert_eq!(bed.reads().len(), reads, "a closed tier asked the bucket");
    // A sidecar still answers.
    assert_eq!(
        bed.tier.footer(cached.id).expect("sidecar"),
        expected(&f, &cached)
    );
}
