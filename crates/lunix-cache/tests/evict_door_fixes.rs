//! The evict door after the Fable durability review (S1 to S6, S8, and the
//! nits that have a test): the persist gate across the unlink, per-segment
//! errors, a synced equal sidecar, the ledger after a failed unlink, the
//! proof in the ticket, the record at the unlink, and the failures of the
//! durable steps with both ledgers asserted.

mod evict_common;
mod miss_common;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use evict_common::*;
use lunix_cache::tier::evict::{EvictOutcome, Skip};
use lunix_format::SegId;
use lunix_iface::space::SpaceKind;
use lunix_iface::sync::FenceState;
use miss_common::real::cells;

fn evicted(o: EvictOutcome) -> u64 {
    match o {
        EvictOutcome::Evicted { freed, .. } => freed,
        other => panic!("not evicted: {other:?}"),
    }
}

fn cache_charged(b: &EvictBed) -> u64 {
    b.space.snapshot().by_kind[SpaceKind::Cache.index()]
}

fn sealed(b: &EvictBed, f: &miss_common::real::Fixture, n: u64) -> Vec<SegId> {
    (1..=n)
        .map(|i| {
            let s = b.seal(f, i, 2);
            b.upload(s);
            s
        })
        .collect()
}

#[test]
fn the_unlink_does_not_stop_the_persist_steps_of_readers() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    // Another segment's preparation (its sidecar and record are persist
    // steps under the gate for reading, like a reader's slab insert).
    let other = b.seal(f, 2, 2);
    b.upload(other);
    let other_ticket = b.tier.proven_ticket(other);
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(seg)])
        .expect("prepare");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    fb.store.set(DeleteMode::Block {
        entered: entered_tx,
        release: Arc::new(Mutex::new(release_rx)),
    });
    std::thread::scope(|s| {
        let commit = s.spawn(|| b.tier.evict_commit_permitted(batch, &|| true));
        entered_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the unlink started");
        let (done_tx, done_rx) = mpsc::channel();
        s.spawn(move || {
            let batch = b
                .tier
                .evict_prepare(vec![other_ticket])
                .expect("a persist step while the unlink is in progress");
            done_tx.send(batch.ready()).ok();
        });
        let finished = done_rx.recv_timeout(Duration::from_secs(5)).ok();
        release_tx.send(()).expect("release the unlink");
        assert_eq!(
            finished,
            Some(vec![other]),
            "a persist step waited for the unlink"
        );
        let results = commit.join().expect("commit thread");
        assert!(matches!(results[0].1, Ok(EvictOutcome::Evicted { .. })));
    });
}

#[test]
fn one_bad_segment_does_not_fail_the_batch() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let segs = sealed(b, f, 3);
    fb.io.fail(IoOp::Rename, &segs[1].to_string(), 1);
    let segments = b.segments_charged();
    let tickets = segs.iter().map(|s| b.tier.proven_ticket(*s)).collect();
    let batch = b.tier.evict_prepare(tickets).expect("the batch goes on");
    assert_eq!(batch.ready(), [segs[0], segs[2]]);
    assert_eq!(batch.skipped(), [(segs[1], Skip::Io)]);
    let st = b.tier.stats();
    assert_eq!((st.evict_skipped_io, st.evict_write_failures), (1, 1));
    // The failed put's charge came back; the two sidecars' stay.
    let sc = b.tier.sidecars().expect("sidecars").stats();
    assert_eq!(sc.files, 2);
    assert_eq!(cache_charged(b), sc.bytes, "Cache ledger");
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    let evicted_n = results
        .iter()
        .filter(|(_, r)| matches!(r, Ok(EvictOutcome::Evicted { .. })))
        .count();
    assert_eq!(evicted_n, 2);
    assert!(b.is_local(segs[1]));
    assert!(!b.is_local(segs[0]) && !b.is_local(segs[2]));
    assert!(b.segments_charged() < segments, "Segments ledger");
}

#[test]
fn an_equal_sidecar_is_synced_before_the_record_and_the_unlink() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    // The put renames the file and fails at the directory sync.
    fb.io.fail(IoOp::SyncDir, "foot", 1);
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(seg)])
        .expect("prepare");
    assert_eq!(batch.skipped(), [(seg, Skip::Io)]);
    fb.io.log.lock().expect("log").clear();
    // The retry finds an equal sidecar that may not be durable.
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(seg)])
        .expect("retry");
    assert_eq!(batch.ready(), [seg]);
    let log = fb.io.log.lock().expect("log").clone();
    let sync = log.iter().position(|l| l == "sync_dir:foot");
    let record = log.iter().position(|l| l == "rename:inventory");
    assert!(
        sync.is_some() && sync < record,
        "the sidecar directory is synced before the record: {log:?}"
    );
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    evicted(results[0].1.as_ref().expect("commit").to_owned());
}

#[test]
fn a_failed_unlink_sync_releases_the_bytes_and_a_failed_unlink_does_not() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let segs = sealed(b, f, 2);
    let before = b.segments_charged();
    let size = b.object_of(segs[0]).len() as u64;

    // The file is gone, its directory sync failed.
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(segs[0])])
        .expect("prepare");
    fb.store.set(DeleteMode::FailAfter);
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(
        evicted(results[0].1.as_ref().expect("evicted").to_owned()),
        size
    );
    assert!(!b.is_local(segs[0]));
    assert_eq!(b.segments_charged(), before - size, "Segments ledger");
    let st = b.tier.stats();
    assert_eq!((st.evict_unlink_unsynced, st.evict_unlink_failures), (1, 0));

    // The unlink itself failed: the file and its charge stay.
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(segs[1])])
        .expect("prepare");
    fb.store.set(DeleteMode::FailBefore);
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    assert!(results[0].1.is_err());
    assert!(b.is_local(segs[1]));
    assert_eq!(b.segments_charged(), before - size, "Segments ledger");
    assert_eq!(b.tier.stats().evict_unlink_failures, 1);
}

#[test]
fn a_ticket_without_proof_is_not_evicted() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    let size = b.object_of(seg).len() as u64;
    let writes = b.tier.inventory().expect("inventory").stats().writes;

    // Never proven.
    let t = b.tier.evict_ticket(seg).expect("ticket");
    assert_eq!(t.proven(), None);
    let batch = b.tier.evict_prepare(vec![t]).expect("prepare");
    assert_eq!(batch.skipped(), [(seg, Skip::Unproven)]);

    // A HEAD with another size gives no proof.
    let mut t = b.tier.evict_ticket(seg).expect("ticket");
    assert!(!b.tier.prove(&mut t, size + 1).expect("head"));
    assert_eq!(t.proven(), None);
    // A proof that was given and then lost to a failed HEAD is gone.
    assert!(b.tier.prove(&mut t, size).expect("head"));
    assert_eq!(t.proven(), Some(size));
    let batch = b.tier.evict_prepare(vec![t]).expect("prepare");
    assert_eq!(batch.ready(), [seg]);
    drop(batch);

    // A segment the bucket does not hold: no proof.
    let other = b.seal(f, 9, 2);
    let t = b.tier.proven_ticket(other);
    assert_eq!(t.proven(), None);
    let batch = b.tier.evict_prepare(vec![t]).expect("prepare");
    assert_eq!(batch.skipped(), [(other, Skip::Unproven)]);
    assert!(b.is_local(other));
    assert_eq!(b.tier.stats().evict_skipped_unproven, 2);
    assert_eq!(
        b.tier.inventory().expect("inventory").stats().writes,
        writes + 1,
        "only the proven one wrote a record"
    );
}

#[test]
fn the_unlink_needs_the_record_to_still_exist() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(seg)])
        .expect("prepare");
    // A rebuild or a direct forget drops the record between the steps.
    let inv = b.tier.inventory().expect("inventory");
    assert!(inv.forget(seg).expect("forget"));
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(
        *results[0].1.as_ref().expect("commit"),
        EvictOutcome::Skipped(Skip::NoRecord)
    );
    assert!(b.is_local(seg), "the file stays");
    assert_eq!(b.tier.stats().evict_skipped_no_record, 1);
}

#[test]
fn a_failed_inventory_write_unlinks_nothing_and_a_retry_works() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let segs = sealed(b, f, 2);
    let segments = b.segments_charged();
    fb.io.fail(IoOp::Rename, "inventory", 1);
    let tickets = segs.iter().map(|s| b.tier.proven_ticket(*s)).collect();
    b.tier
        .evict_prepare(tickets)
        .expect_err("the inventory write fails the batch");
    for s in &segs {
        assert!(b.is_local(*s));
    }
    assert_eq!(b.segments_charged(), segments, "Segments ledger");
    let sc = b.tier.sidecars().expect("sidecars").stats();
    assert_eq!(sc.files, 2, "the sidecars are cache and stay");
    assert_eq!(cache_charged(b), sc.bytes, "Cache ledger");
    assert!(b.tier.inventory().expect("inventory").disk_unknown());
    assert_eq!(b.tier.stats().evict_write_failures, 1);

    let tickets = segs.iter().map(|s| b.tier.proven_ticket(*s)).collect();
    let batch = b.tier.evict_prepare(tickets).expect("retry");
    assert_eq!(batch.ready(), segs);
    for (_, r) in b.tier.evict_commit_permitted(batch, &|| true) {
        evicted(r.expect("commit"));
    }
    assert!(!b.tier.inventory().expect("inventory").disk_unknown());
    assert_eq!(
        cache_charged(b),
        b.tier.sidecars().expect("s").stats().bytes
    );
}

#[test]
fn a_segment_named_twice_is_evicted_once() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(seg), b.tier.proven_ticket(seg)])
        .expect("prepare");
    assert_eq!(batch.ready(), [seg]);
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(results.len(), 1);
    assert_eq!(b.tier.stats().evicted_segments, 1);
}

#[test]
fn a_lease_that_is_not_live_writes_nothing_in_prepare() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    let ticket = b.tier.proven_ticket(seg);
    b.auth.set_fence(FenceState::Claiming);
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    assert_eq!(batch.skipped(), [(seg, Skip::Lease)]);
    assert!(b.tier.sidecars().expect("sidecars").ids().is_empty());
    assert!(b.tier.inventory().expect("inventory").entries().is_empty());
}

#[test]
fn the_sidecar_directory_is_synced_before_the_inventory_before_the_unlink() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    fb.io.log.lock().expect("log").clear();
    evicted(b.tier.evict_segment(seg).expect("evict"));
    let log = fb.io.log.lock().expect("log").clone();
    let at = |what: &str| {
        log.iter()
            .position(|l| l == what)
            .unwrap_or_else(|| panic!("{what} is not in {log:?}"))
    };
    let sidecar_dir = at("sync_dir:foot");
    let inv_rename = at("rename:inventory");
    let inv_sync = log
        .iter()
        .rposition(|l| l == "sync_dir:cache")
        .unwrap_or_else(|| panic!("no cache dir sync in {log:?}"));
    let unlink = at("unlink");
    assert!(
        sidecar_dir < inv_rename && inv_rename < inv_sync && inv_sync < unlink,
        "{log:?}"
    );
    // The power goes after the unlink: the sidecar and the record are there.
    fb.disk.crash();
    let sc = lunix_cache::inventory::sidecar::Sidecars::open(Arc::new(fb.disk.clone()), &b.root)
        .expect("reopen the sidecars");
    assert_eq!(sc.ids(), [seg]);
    let inv = lunix_cache::inventory::Inventory::open(Arc::new(fb.disk.clone()), &b.root)
        .expect("reopen the inventory");
    assert!(inv.get(seg).is_some());
}

#[test]
fn a_power_loss_after_prepare_keeps_every_sidecar_and_record() {
    for f in cells() {
        let fb = flaky_bed(&f);
        let b = &fb.bed;
        let segs = sealed(b, &f, 2);
        let tickets = segs.iter().map(|s| b.tier.proven_ticket(*s)).collect();
        let batch = b.tier.evict_prepare(tickets).expect("prepare");
        assert_eq!(batch.ready(), segs);
        // Unsynced bytes and names are gone; what the steps synced is there.
        fb.disk.crash();
        let sc =
            lunix_cache::inventory::sidecar::Sidecars::open(Arc::new(fb.disk.clone()), &b.root)
                .expect("reopen the sidecars");
        assert_eq!(sc.ids(), segs, "{f:?}");
        for s in &segs {
            assert!(
                sc.open_footer(
                    &*f.meta,
                    f.ovh,
                    lunix_format::segment::ContainerKind::Segment,
                    *s
                )
                .is_some(),
                "{f:?}: the sidecar of {s} opens"
            );
        }
        let inv = lunix_cache::inventory::Inventory::open(Arc::new(fb.disk.clone()), &b.root)
            .expect("reopen the inventory");
        for s in &segs {
            assert!(inv.get(*s).is_some(), "{f:?}: the record of {s}");
            assert!(b.is_local(*s), "{f:?}: nothing was unlinked");
        }
    }
}

/// Fable m16g deviation 6: the permit runs outside the persist gate, so the
/// lease check of the door is made again under the read guard, after it. The
/// permit here says yes and, as it answers, the lease turns bad.
#[test]
fn a_lease_that_ends_after_the_permit_stops_the_unlink() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(seg)])
        .expect("prepare");
    assert_eq!(batch.ready(), [seg]);
    let results = b.tier.evict_commit_permitted(batch, &|| {
        b.auth.set_fence(FenceState::Claiming);
        true
    });
    assert_eq!(
        *results[0].1.as_ref().expect("commit"),
        EvictOutcome::Skipped(Skip::Lease)
    );
    assert!(b.is_local(seg), "the file stays");
    assert_eq!(b.tier.stats().evict_skipped_lease, 1);
}

/// The cache events of a test whose `reset` parks the resetting thread inside
/// the tier's persist gate (held for writing), until it is released.
#[derive(Debug)]
struct ParkOnReset {
    entered: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl lunix_cache::tier::CacheEvents for ParkOnReset {
    fn inserted(&self, _: &lunix_cache::slab::entry::Key, _: u64, _: lunix_cache::slab::Origin) {}
    fn slab_hit(&self, _: &lunix_cache::slab::entry::Key) {}
    fn local_hit(&self, _: SegId) {}
    fn removed(&self, _: &lunix_cache::slab::entry::Key) {}
    fn removed_segment(&self, _: SegId) {}
    fn reset(&self) {
        self.entered
            .lock()
            .expect("entered")
            .send(())
            .expect("tell the test");
        self.release
            .lock()
            .expect("release")
            .recv_timeout(Duration::from_secs(20))
            .expect("the test releases the writer");
    }
}

/// A `reset` holds the persist gate for writing while the door's permit has
/// already said yes: the unlink waits for the writer and then sees the reset
/// (and the lease that turned bad meanwhile); it unlinks nothing. The checks
/// that decide are the ones under the read guard.
#[test]
fn a_writer_that_holds_the_gate_stops_an_unlink_whose_permit_is_old() {
    let f = &cells()[0];
    let fb = flaky_bed(f);
    let b = &fb.bed;
    let seg = sealed(b, f, 1)[0];
    let batch = b
        .tier
        .evict_prepare(vec![b.tier.proven_ticket(seg)])
        .expect("prepare");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    b.tier
        .set_events(Arc::new(ParkOnReset {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        }))
        .expect("events");
    let results = std::thread::scope(|s| {
        let writer = s.spawn(|| b.tier.reset());
        entered_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the writer holds the gate");
        // The permit says yes (it runs outside the gate); the unlink then
        // waits for the writer.
        let commit = s.spawn(|| b.tier.evict_commit_permitted(batch, &|| true));
        b.auth.set_fence(FenceState::Claiming);
        release_tx.send(()).expect("release the writer");
        writer.join().expect("writer").expect("reset");
        commit.join().expect("commit thread")
    });
    assert_eq!(
        *results[0].1.as_ref().expect("commit"),
        EvictOutcome::Skipped(Skip::Reset),
        "the reset is seen under the read guard"
    );
    assert!(b.is_local(seg), "nothing was unlinked");
}
