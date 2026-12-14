//! The delete mark of M14's remote delete (Fable review of L3): `Sent` is
//! kept by the tier (S1), a ticket from before a cancelled delete stays stale
//! (S3), and `retire_pack` marks, tells the policy and clears (S4).

mod evict_common;
mod miss_common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use evict_common::{Door, EvictBed};
use lunix_cache::slab::entry::Key;
use lunix_cache::tier::evict::{EvictOutcome, Skip};
use lunix_cache::tier::CacheEvents;
use lunix_format::node::NodeLoc;
use lunix_format::segment::ContainerKind;
use lunix_format::{CryptoMode, SegId};
use lunix_iface::store::SegmentStore;
use lunix_s3fault::{Calls, Fault, Select};
use miss_common::real::{build, cells, fixture, obj};
use miss_common::tier::{hint, Bed, Opts};
use miss_common::MemDisk;

/// Runs a blocking tier call on a plain thread.
async fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(move || std::thread::spawn(f).join().expect("thread"))
        .await
        .expect("join")
}

/// After `delete_sent` the tier keeps the mark whatever the reaper's own
/// books say: a cancel is refused, the late insert of an old fetch still
/// persists nothing, and `clear` takes the mark once nothing is alive.
#[tokio::test(start_paused = true)]
async fn cancel_after_sent_keeps_the_mark() {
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
    on_thread(move || t.retire_cache(id)).await.expect("retire");
    assert!(bed.tier.delete_sent(id), "a mark stands");
    assert!(!bed.tier.cancel_delete(id), "a Sent mark was cancelled");
    assert!(bed.tier.is_condemned(id));

    bed.fault.release_all();
    read.await.expect("task").expect("the reader is answered");
    bed.settle_async().await;
    assert_eq!(
        bed.tier.status().slab.expect("slab").entries,
        0,
        "an old fetch persisted after a refused cancel"
    );
    assert!(bed.tier.is_condemned(id));
    assert!(bed.tier.clear_delete_mark(id));
    assert!(!bed.tier.is_condemned(id));
}

/// A segment that was never sent can be cancelled; one that is not marked
/// at all answers `true` too.
#[test]
fn cancel_before_sent_is_accepted() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(1), 1, 3);
    bed.put_sync(&b);
    assert!(bed.tier.cancel_delete(b.id), "nothing marked");
    bed.tier.retire_cache(b.id).expect("retire");
    assert!(bed.tier.cancel_delete(b.id));
    assert!(!bed.tier.is_condemned(b.id));
}

/// `delete_sent` only turns a standing mark into `Sent`: with no mark (never
/// retired, or cancelled since) it refuses, so the reaper does not send.
#[test]
fn delete_sent_without_a_mark_is_refused() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let b = build(&f, ContainerKind::Segment, obj(1), 1, 3);
    bed.put_sync(&b);
    assert!(!bed.tier.delete_sent(b.id), "no retire, no mark");
    assert!(!bed.tier.is_condemned(b.id), "delete_sent made a mark");
    bed.tier.retire_cache(b.id).expect("retire");
    assert!(bed.tier.cancel_delete(b.id));
    assert!(!bed.tier.delete_sent(b.id), "a cancelled mark");
    assert!(!bed.tier.is_condemned(b.id));
    bed.tier.retire_cache(b.id).expect("retire again");
    assert!(bed.tier.delete_sent(b.id));
    assert!(bed.tier.delete_sent(b.id), "Sent stays Sent");
    assert!(!bed.tier.cancel_delete(b.id));
}

/// An evict ticket taken before a retire stays stale after the cancel: the
/// door must not write the sidecar and the record, and unlink, for a segment
/// whose cache was retired in between (the sidecar `retire_cache` removed
/// would be missing at the unlink).
#[test]
fn ticket_across_retire_and_cancel_is_not_evicted() {
    let f = &cells()[0];
    let dir = evict_common::scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    b.tier.retire_cache(seg).expect("retire");
    assert!(b.tier.cancel_delete(seg), "nothing was sent");
    assert!(!b.tier.is_condemned(seg));

    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(results.len(), 1);
    match &results[0].1 {
        Ok(EvictOutcome::Skipped(Skip::Condemned)) => {}
        other => panic!("the stale ticket evicted or was skipped for another reason: {other:?}"),
    }
    assert!(b.is_local(seg), "the file was unlinked");
    // A ticket taken after the cancel works as ever.
    assert!(matches!(
        b.tier.evict_segment(seg),
        Ok(EvictOutcome::Evicted { .. })
    ));
}

/// A live evict ticket holds a token: the mark is not cleared under it.
#[test]
fn clear_waits_for_an_evict_ticket() {
    let f = &cells()[0];
    let dir = evict_common::scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.evict_ticket(seg).expect("ticket");
    b.tier.retire_cache(seg).expect("retire");
    assert!(
        !b.tier.clear_delete_mark(seg),
        "cleared under a live ticket"
    );
    assert!(b.tier.is_condemned(seg));
    drop(ticket);
    assert!(b.tier.clear_delete_mark(seg));
    assert!(!b.tier.is_condemned(seg));
}

/// A footer fetch that started before the retire persists no sidecar after
/// the clear was asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn late_sidecar_after_clear_persists_nothing() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let b = build(&f, ContainerKind::Segment, obj(4), 4, 3);
    bed.put(&b).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::First(1), Fault::Hold);
    let (t, id) = (bed.tier.clone(), b.id);
    let footer = tokio::spawn(on_thread(move || t.footer(id)));
    for _ in 0..200 {
        if !bed.bucket.held().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        !bed.bucket.held().is_empty(),
        "the footer fetch did not start"
    );
    let t = bed.tier.clone();
    on_thread(move || t.retire_cache(id)).await.expect("retire");
    assert!(
        !bed.tier.clear_delete_mark(id),
        "cleared under a live footer fetch"
    );
    bed.fault.release_all();
    footer.await.expect("task").expect("the reader is answered");
    bed.settle_async().await;
    assert!(
        bed.tier.sidecars().expect("sidecars").ids().is_empty(),
        "a late footer fetch persisted a sidecar of a retired segment"
    );
    assert_eq!(bed.used_cache(), 0);
    assert!(bed.tier.clear_delete_mark(id));
}

/// A node fetch that started before `retire_pack` persists nothing, and the
/// pack's mark is cleared only when no fetch is alive.
#[tokio::test(start_paused = true)]
async fn late_node_insert_after_retire_pack_persists_nothing() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::here(&f, Opts::patient());
    let p = build(&f, ContainerKind::MapPack, obj(5), 5, 3);
    bed.put(&p).await;
    bed.fault
        .script(Select::AnyGet, "", Calls::Every, Fault::Hold);
    let e = &p.extents[1];
    let loc = NodeLoc {
        pack: p.id,
        off: e.off,
        len: u32::try_from(e.len).expect("len"),
    };
    let t = bed.tier.clone();
    let read = tokio::spawn(async move { t.packs().read_node_async(loc).await });
    for _ in 0..100 {
        if !bed.bucket.held().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!bed.bucket.held().is_empty(), "the fetch did not start");
    let (t, id) = (bed.tier.clone(), p.id);
    on_thread(move || t.packs().retire_pack(id))
        .await
        .expect("retire the pack");
    assert!(
        !bed.tier.packs().clear_pack_mark(id),
        "cleared under a fetch"
    );
    bed.fault.release_all();
    read.await.expect("task").expect("the reader is answered");
    bed.settle_async().await;
    assert_eq!(
        bed.tier.status().slab.expect("slab").entries,
        0,
        "a late node insert put the retired pack back"
    );
    assert!(bed.tier.packs().clear_pack_mark(id));
}

#[derive(Debug, Default)]
struct Gone(Mutex<Vec<SegId>>);

impl CacheEvents for Gone {
    fn inserted(&self, _: &Key, _: u64, _: lunix_cache::slab::Origin) {}
    fn slab_hit(&self, _: &Key) {}
    fn local_hit(&self, _: SegId) {}
    fn removed(&self, _: &Key) {}
    fn removed_segment(&self, seg: SegId) {
        self.0.lock().expect("events").push(seg);
    }
    fn reset(&self) {}
}

/// `retire_pack` tells the policy, as `retire_cache` does.
#[test]
fn retire_pack_tells_the_policy() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(&f, Opts::default());
    let rec = Arc::new(Gone::default());
    bed.tier.set_events(rec.clone()).expect("events");
    let p = build(&f, ContainerKind::MapPack, obj(1), 1, 2);
    bed.put_sync(&p);
    bed.tier.packs().retire_pack(p.id).expect("retire");
    assert_eq!(*rec.0.lock().expect("events"), vec![p.id]);
    let s = build(&f, ContainerKind::Segment, obj(2), 2, 2);
    bed.put_sync(&s);
    bed.tier.retire_cache(s.id).expect("retire");
    assert_eq!(*rec.0.lock().expect("events"), vec![p.id, s.id]);
}
