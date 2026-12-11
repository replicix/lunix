//! The seams M14's remote delete uses (design 5.3, 5.4, 13: S3, S4, S5, S7):
//! `retire_cache`, `unlink_local`, `cancel_delete`, `clear_delete_mark`,
//! `TieredPacks::retire_pack`, `rebuild_inventory_now` and `read_extents_gc`.

mod miss_common;

use std::time::Duration;

use lunix_cache::slab::entry::Key;
use lunix_format::node::NodeLoc;
use lunix_format::segment::ContainerKind;
use lunix_format::CryptoMode;
use lunix_iface::store::{PackRead, SegmentStore};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use miss_common::real::{build, cells, fixture, obj};
use miss_common::tier::{hint, sealed, wait_until, Bed, Opts};

/// Runs a blocking tier call on a plain thread (a runtime's blocking pool
/// still counts as a runtime thread to the tier).
async fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(move || std::thread::spawn(f).join().expect("thread"))
        .await
        .expect("join")
}

/// Sidecars are the files named by a bare 16-hex id.
fn sidecar_files(bed: &Bed) -> usize {
    bed.disk
        .names()
        .into_iter()
        .filter(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        .count()
}

/// The mark outlives a fetch that started before it, so that fetch's late
/// insert persists nothing even after a clear was asked for; once no fetch is
/// alive the mark goes (S5).
#[tokio::test(start_paused = true)]
async fn late_insert_after_clear_persists_nothing() {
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
    assert!(!bed.bucket.held().is_empty(), "the fetch did not start");

    let (t, id) = (bed.tier.clone(), b.id);
    on_thread(move || t.retire_cache(id))
        .await
        .expect("retire the cache");
    assert!(bed.tier.is_condemned(id), "the mark is set");
    // The object is gone from the bucket and the caller asks to clear, but a
    // fetch that began before the mark is alive: the mark stays.
    assert!(
        !bed.tier.clear_delete_mark(id),
        "the mark was cleared under a live fetch"
    );
    assert!(bed.tier.is_condemned(id));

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
    // No fetch is alive now: the mark can go, and it does.
    assert!(bed.tier.clear_delete_mark(id));
    assert!(!bed.tier.is_condemned(id));
}

/// A segment whose cache was retired and whose delete is cancelled caches
/// again: the mark is gone, nothing was sent.
#[test]
fn cancel_delete_lets_the_segment_cache_again() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(1), 1, 3);
        bed.install_local(&b);
        bed.put_sync(&b);
        bed.tier.retire_cache(b.id).expect("retire");
        assert!(bed.tier.is_condemned(b.id), "{f:?}");
        assert_eq!(
            bed.store.size(b.id).expect("size"),
            Some(u64::try_from(b.object.len()).expect("len")),
            "{f:?}: retire_cache touched the local file"
        );
        assert!(bed.tier.cancel_delete(b.id), "{f:?}");
        assert!(!bed.tier.is_condemned(b.id), "{f:?}");
        // The local file was never in the way of a bucket read: read a
        // segment that is only in the bucket to see the insert happen.
        let other = build(&f, ContainerKind::Segment, obj(2), 2, 3);
        bed.put_sync(&other);
        bed.tier.retire_cache(other.id).expect("retire");
        assert!(bed.tier.cancel_delete(other.id), "{f:?}");
        let mut out = Vec::new();
        bed.tier
            .read_extent(&hint(&other, 0), &mut out)
            .expect("read");
        bed.settle();
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 1, "{f:?}");
    }
}

/// `delete` is `retire_cache` then `unlink_local`: the figure it returns and
/// the mark it leaves are those of the two calls.
#[test]
fn delete_is_retire_then_unlink() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let (a, b) = (
            build(&f, ContainerKind::Segment, obj(1), 1, 3),
            build(&f, ContainerKind::Segment, obj(2), 2, 3),
        );
        for s in [&a, &b] {
            bed.install_local(s);
            bed.put_sync(s);
        }
        bed.inventory_name(a.id, u64::try_from(a.object.len()).expect("len"));
        bed.inventory_name(b.id, u64::try_from(b.object.len()).expect("len"));
        let n = u64::try_from(a.object.len()).expect("len");

        assert_eq!(bed.tier.delete(a.id).expect("delete"), n, "{f:?}");
        bed.tier.retire_cache(b.id).expect("retire");
        assert_eq!(bed.store.size(b.id).expect("size"), Some(n), "{f:?}");
        assert_eq!(bed.tier.unlink_local(b.id).expect("unlink"), n, "{f:?}");

        for id in [a.id, b.id] {
            assert!(bed.tier.is_condemned(id), "{f:?}: delete keeps the mark");
            assert!(bed.tier.inventory().expect("inv").get(id).is_none());
            assert_eq!(bed.store.size(id).expect("size"), None);
        }
        assert_eq!(bed.tier.unlink_local(a.id).expect("again"), 0, "{f:?}");
    }
}

/// A map pack's cache is dropped: its nodes in the slab and its sidecar, and
/// nothing of another pack.
#[test]
fn retire_pack_drops_nodes_and_sidecar() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let (a, b) = (
            build(&f, ContainerKind::MapPack, obj(1), 1, 3),
            build(&f, ContainerKind::MapPack, obj(2), 2, 3),
        );
        bed.put_sync(&a);
        bed.put_sync(&b);
        for p in [&a, &b] {
            for e in &p.extents {
                let l = NodeLoc {
                    pack: p.id,
                    off: e.off,
                    len: u32::try_from(e.len).expect("len"),
                };
                let mut out = Vec::new();
                bed.tier.packs().read_node(l, &mut out).expect("node");
            }
            bed.tier.packs().pack_footer(p.id).expect("footer");
        }
        bed.settle();
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 6, "{f:?}");
        assert_eq!(sidecar_files(&bed), 2, "{f:?}");

        bed.tier.packs().retire_pack(a.id).expect("retire");
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 3, "{f:?}");
        assert_eq!(bed.tier.sidecars().expect("sidecars").ids(), vec![b.id]);
        assert_eq!(sidecar_files(&bed), 1, "{f:?}");
        // Idempotent, and the bytes charged are the bytes on disk.
        bed.tier.packs().retire_pack(a.id).expect("again");
        let slab = bed.tier.slab().expect("slab");
        let side = bed.tier.sidecars().expect("sidecars");
        assert_eq!(
            bed.used_cache(),
            slab.stats().file_bytes + side.stats().bytes,
            "{f:?}"
        );
    }
}

/// A segment whose cache was retired (record forgotten, mark set) while its
/// object is still in the bucket is not recorded again by a forced rebuild.
#[test]
fn rebuild_after_retire_does_not_rerecord() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let (gone, kept) = (
            build(&f, ContainerKind::Segment, obj(1), 1, 3),
            build(&f, ContainerKind::Segment, obj(2), 2, 3),
        );
        bed.put_sync(&gone);
        bed.put_sync(&kept);
        bed.tier.rebuild_inventory_now().expect("first rebuild");
        let inv = bed.tier.inventory().expect("inventory");
        assert!(inv.get(gone.id).is_some() && inv.get(kept.id).is_some());

        bed.tier.retire_cache(gone.id).expect("retire");
        assert!(inv.get(gone.id).is_none());
        // The DELETE has not been sent: the LIST still shows the object.
        bed.tier.rebuild_inventory_now().expect("forced rebuild");
        assert!(
            inv.get(gone.id).is_none(),
            "{f:?}: the rebuild recorded a segment that is being deleted"
        );
        assert!(inv.get(kept.id).is_some(), "{f:?}");
        assert!(inv.listed());
    }
}

/// The race of S5: a LIST page read while the object was still in the bucket,
/// then the DELETE lands and the mark is cleared before the rebuild persists.
/// The rebuild must not record the segment from the page it already read.
#[test]
fn rebuild_racing_a_delete_does_not_rerecord() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let gone = build(&f, ContainerKind::Segment, obj(1), 1, 3);
    bed.put_sync(&gone);
    // More than one LIST page (1000 keys), and one LIST request held: the
    // rebuild is inside its LIST, holding the inventory's write lock, when the
    // DELETE lands and the mark is cleared. (The backend gives up a held
    // request after its timeout: the default call cap makes that 2.5 s.)
    let filler = build(&f, ContainerKind::Segment, obj(2), 2, 3);
    for i in 2..=1001 {
        let mut o = filler.object.clone();
        o.truncate(16);
        bed.put_raw(ContainerKind::Segment, obj(i), o);
    }
    bed.tier.retire_cache(gone.id).expect("retire");
    bed.fault
        .script(Select::Kind(OpKind::List), "", Calls::Nth(2), Fault::Hold);

    let t = bed.tier.clone();
    let rebuild = std::thread::spawn(move || t.rebuild_inventory_now());
    wait_until("a LIST request is held", || !bed.bucket.held().is_empty());
    // The DELETE lands and its caller clears the mark, mid-rebuild.
    assert!(bed.tier.clear_delete_mark(gone.id));
    assert!(!bed.tier.is_condemned(gone.id));
    bed.fault.release_all();
    rebuild.join().expect("thread").expect("rebuild");

    let inv = bed.tier.inventory().expect("inventory");
    assert!(inv.get(obj(2)).is_some(), "the rebuild recorded the rest");
    assert_eq!(inv.entries().len(), 1000, "a page-one record was dropped");
    assert!(
        inv.get(gone.id).is_none(),
        "the rebuild recorded a segment deleted while it ran"
    );
    // Outside a rebuild the cleared mark leaves no trace: a later one records it.
    bed.fault.clear();
    bed.tier.rebuild_inventory_now().expect("later rebuild");
    assert!(inv.get(gone.id).is_some());
}

/// `read_extents_gc` reads from the bucket in class `Gc`: one result per hint,
/// in order, nothing inserted in the slab, a bad hint refused alone.
#[test]
fn read_extents_gc_reads_the_bucket_and_caches_nothing() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        bed.put_sync(&b);
        let mut bad = hint(&b, 0);
        bad.clen = 0;
        let hints = [hint(&b, 3), bad, hint(&b, 1)];
        let got = bed.tier.read_extents_gc(&[hints.to_vec()]);
        assert_eq!(got.len(), 3, "{f:?}");
        assert_eq!(
            got[0].as_ref().expect("first").as_ref(),
            sealed(&b, 3).as_slice()
        );
        assert!(got[1].is_err(), "{f:?}: a zero-length hint was fetched");
        assert_eq!(
            got[2].as_ref().expect("third").as_ref(),
            sealed(&b, 1).as_slice()
        );
        bed.settle();
        assert_eq!(
            bed.tier.status().slab.expect("slab").entries,
            0,
            "{f:?}: a GC read filled the slab"
        );
        assert!(!bed
            .tier
            .slab()
            .expect("slab")
            .contains(&Key::data(&hint(&b, 3))));
        assert!(bed.count(OpKind::GetRange) >= 1, "{f:?}");
    }
}

/// A tampered extent is refused by `read_extents_gc` like by any read: an
/// error, a verify failure counted, nothing in the slab.
#[test]
fn read_extents_gc_refuses_a_tampered_extent() {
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
        let got = bed.tier.read_extents_gc(&[vec![hint(&b, 1)]]);
        assert_eq!(got.len(), 1, "{f:?}");
        assert!(got[0].is_err(), "{f:?}: a corrupt extent was served");
        assert!(bed.tier.stats().remote_verify_failures >= 1, "{f:?}");
        bed.settle();
        assert_eq!(bed.tier.status().slab.expect("slab").entries, 0, "{f:?}");
    }
}

/// Stage C (`unlink_local`, `clear_delete_mark`) does not wait for a rebuild
/// that holds the inventory's write lock across its LIST (review S2, option b).
#[test]
fn stage_c_takes_no_inventory_lock() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    // A call cap that keeps the held request held for the whole test.
    let bed = Bed::sync(
        &f,
        Opts {
            call_cap: Duration::from_secs(3600),
            ..Opts::default()
        },
    );
    let gone = build(&f, ContainerKind::Segment, obj(1), 1, 3);
    bed.install_local(&gone);
    bed.put_sync(&gone);
    let filler = build(&f, ContainerKind::Segment, obj(2), 2, 3);
    for i in 2..=1001 {
        let mut o = filler.object.clone();
        o.truncate(16);
        bed.put_raw(ContainerKind::Segment, obj(i), o);
    }
    bed.tier.retire_cache(gone.id).expect("prep");
    bed.fault
        .script(Select::Kind(OpKind::List), "", Calls::Nth(2), Fault::Hold);
    let t = bed.tier.clone();
    let rebuild = std::thread::spawn(move || t.rebuild_inventory_now());
    wait_until("a LIST request is held", || !bed.bucket.held().is_empty());
    // The rebuild holds the inventory's write lock now. Stage C finishes.
    let (tx, rx) = std::sync::mpsc::channel();
    let t = bed.tier.clone();
    let id = gone.id;
    let stage_c = std::thread::spawn(move || {
        let freed = t.unlink_local(id);
        let cleared = t.clear_delete_mark(id);
        tx.send((freed, cleared)).expect("send");
    });
    // The request stays held until released below: stage C that waits for
    // the rebuild's lock gets no answer.
    let done = rx.recv_timeout(Duration::from_secs(10));
    bed.fault.release_all();
    rebuild.join().expect("thread").expect("rebuild");
    stage_c.join().expect("stage C thread");
    let (freed, cleared) = done.expect("stage C waited for the rebuild");
    assert_eq!(
        freed.expect("unlink"),
        u64::try_from(gone.object.len()).expect("len")
    );
    assert!(cleared);
}

/// M1: each group the caller hands to `read_extents_gc` is one ranged request
/// of its own. Eight live extents, each pair just under 1 MiB apart: the
/// groups of four requests that fetch at most their live bytes plus 1 MiB. A
/// planner that merged them would make one range of about 7 MiB for 128 KiB.
/// Measured from the bucket's op log and the tier's byte counter.
#[test]
fn read_extents_gc_makes_one_ranged_request_per_group() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(1), 1, 430);
    bed.put_sync(&b);
    let groups: Vec<Vec<_>> = [0usize, 120, 240, 360]
        .iter()
        .map(|s| vec![hint(&b, *s), hint(&b, *s + 60)])
        .collect();
    let live: u64 = groups
        .iter()
        .flatten()
        .map(|h| 56 + u64::from(h.clen))
        .sum();
    let before = bed.tier.stats().remote_bytes;
    let gets = bed.count(OpKind::GetRange);
    let got = bed.tier.read_extents_gc(&groups);
    assert_eq!(got.len(), 8);
    for (r, h) in got.iter().zip(groups.iter().flatten()) {
        let i = (0..430).find(|i| hint(&b, *i) == *h).expect("index");
        assert_eq!(r.as_ref().expect("read").as_ref(), sealed(&b, i).as_slice());
    }
    assert_eq!(
        bed.count(OpKind::GetRange) - gets,
        4,
        "one ranged GET per group"
    );
    let fetched = bed.tier.stats().remote_bytes - before;
    assert!(
        fetched <= live + 4 * (1 << 20),
        "at most live bytes plus 1 MiB per group: fetched {fetched}, live {live}"
    );
    assert!(fetched >= live, "state exists: something was fetched");
}

/// M1: a group that wants more than half of a segment is not turned into a
/// whole-object GET (which would fetch more than live + 1 MiB): it is read by
/// ranges only.
#[test]
fn read_extents_gc_never_turns_a_group_into_a_whole_object_read() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(2), 2, 40);
    bed.put_sync(&b);
    // The inventory knows the size, as for an evicted segment.
    bed.tier
        .inventory()
        .expect("inventory")
        .mark_remote(b.id, u64::try_from(b.object.len()).expect("len"))
        .expect("record");
    let group: Vec<_> = (0..30).map(|i| hint(&b, i)).collect();
    let got = bed.tier.read_extents_gc(&[group]);
    assert!(got.iter().all(Result::is_ok), "state exists: read");
    assert_eq!(bed.count(OpKind::Get), 0, "no whole-object GET");
    assert!(bed.count(OpKind::GetRange) >= 2, "ranges, split under half");
}
