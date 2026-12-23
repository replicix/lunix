//! M17 A1: the collector's repair of a referenced object whose DELETE may have
//! landed. The entry stays listed (with its index flag and the tier's mark)
//! until a HEAD at a pass after the not-before time says 200 with the local
//! file's size and, when the publisher was asked to put the object back, the
//! repair is `Done`.
//!
//! The real `Gc` runs over the phase 1 volume and the fakes of `remote_common`;
//! the fake publisher answers `repair` and `head_object` from its bucket.

mod remote_common;

use std::sync::Arc;
use std::time::Duration;

use lunix_gc::condemned::CondemnedList;
use lunix_gc::config::NoHooks;
use lunix_gc::remote::ports::Gen;
use lunix_gc::Gc;
use lunix_iface::clock::Clock;
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::{GcStateStore, SegmentStore};
use remote_common::repair_scene::{
    flagged, landed_after_a_lost_cancel, listed, listed_on_disk, pass, reference,
    restart_collector, until, StopAt,
};
use remote_common::{
    dead_segment, half_over, remote_vol, seg_key, urgent, Fake, Policy, RepairMode, Vol,
    REPAIR_FLOOR,
};

#[test]
fn uncondemn_after_send_keeps_the_entry_until_repaired() {
    let (mut v, fake) = remote_vol(4);
    let dead = landed_after_a_lost_cancel(&mut v, &fake);
    let key = seg_key(dead);
    assert!(flagged(&v, dead), "the index flag stands");
    let stats = v.gc.remote_stats().expect("stats");
    assert!(stats.uncondemn_after_send >= 1, "the event is counted");
    // The publisher is busy: the entry, the flag and the file stay across
    // passes, however many.
    fake.set_repair(RepairMode::Pending);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(
        listed(&v, dead) && flagged(&v, dead) && v.segments().contains(&dead),
        "nothing leaves while the repair is pending"
    );
    assert!(
        !fake.repair_asks().is_empty(),
        "the publisher was asked (the bucket copy is absent)"
    );
    assert!(
        v.gc.remote_stats().expect("stats").repairs_pending >= 1,
        "the pending repair is counted"
    );
    // The publisher puts it back; the collector's own HEAD confirms at a
    // later pass, and only then does the entry leave.
    fake.set_repair(RepairMode::PutDone);
    assert!(
        until(&mut v, 8, |v| !listed(v, dead)),
        "the entry leaves after the repair is confirmed"
    );
    assert!(fake.in_bucket(&key), "the object is on the bucket again");
    assert!(
        !flagged(&v, dead),
        "the index flag is cleared with the entry"
    );
    assert!(v.segments().contains(&dead), "the local file never left");
    let s = v.gc.remote_stats().expect("stats");
    assert_eq!(s.repairs_pending, 0, "{s:?}");
    assert!(s.repaired >= 1 && s.repair_lost == 0, "{s:?}");
    assert!(
        !fake.unlinked().contains(&dead.raw()),
        "no local unlink happened"
    );
}

#[test]
fn a_seeded_entry_is_headed_before_it_is_dropped() {
    // 404: the bucket lacks the object -> the repair path (the publisher is
    // asked), and the entry stays until it is repaired.
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    reference(&v, true);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(
        listed(&v, dead),
        "a seeded entry is not dropped while the bucket lacks the object"
    );
    assert!(
        fake.head_asks().iter().any(|(k, _)| *k == seg_key(dead)),
        "the HEAD was made"
    );
    assert!(!fake.repair_asks().is_empty(), "404 -> repair path");
    fake.set_repair(RepairMode::PutDone);
    assert!(until(&mut v, 8, |v| !listed(v, dead)));
    assert!(fake.in_bucket(&seg_key(dead)));

    // 200 with the local size: dropped as today, no repair asked.
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    let size = lunix_iface::store::SegmentStore::size(&v.store, dead)
        .expect("size")
        .expect("local");
    fake.bucket().put(&seg_key(dead), size);
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    reference(&v, true);
    assert!(until(&mut v, 8, |v| !listed(v, dead)));
    assert!(
        fake.repair_asks().is_empty(),
        "200 with the local size needs no repair"
    );
    // The flag goes with the entry, at the next flush.
    assert!(until(&mut v, 4, |v| !flagged(v, dead)));

    // 200 with another size: the repair path.
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    fake.bucket().put(&seg_key(dead), 1);
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    reference(&v, true);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(listed(&v, dead), "another size is not the object");
    assert!(!fake.repair_asks().is_empty());
}

#[test]
fn a_head_error_defers() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    let size = lunix_iface::store::SegmentStore::size(&v.store, dead)
        .expect("size")
        .expect("local");
    fake.bucket().put(&seg_key(dead), size);
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    fake.fail_repair_heads(true);
    reference(&v, true);
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(!fake.head_asks().is_empty(), "the HEAD was made");
    assert!(listed(&v, dead), "a failed HEAD concludes nothing");
    assert!(fake.repair_asks().is_empty(), "and asks for no repair");
    fake.fail_repair_heads(false);
    assert!(
        until(&mut v, 8, |v| !listed(v, dead)),
        "the next HEAD decides"
    );
}

#[test]
fn repair_waits_for_the_drained_result_of_a_queued_key() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    reference(&v, true);
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(fake.cancels() >= 1);
    assert!(
        fake.repair_asks().is_empty() && fake.head_asks().is_empty(),
        "a key the reaper holds is never repaired or headed"
    );
    assert!(listed(&v, dead));
}

/// Passes until the collector asks the bucket anything, at most `max`; every
/// pass before it, that ends before `anchor + F`, asked nothing. Returns the
/// passes that waited.
fn waits_until_due(v: &mut Vol, fake: &Arc<Fake>, anchor: Duration, max: usize) -> usize {
    let mut waited = 0;
    for _ in 0..max {
        if !fake.head_asks().is_empty() || !fake.repair_asks().is_empty() {
            break;
        }
        pass(v);
        let asked = !fake.head_asks().is_empty() || !fake.repair_asks().is_empty();
        if !asked {
            waited += 1;
        } else {
            // The ask came in this pass: the clock it saw was at or after the
            // not-before time.
            assert!(
                fake.head_asks()
                    .iter()
                    .all(|(_, at)| *at >= anchor + REPAIR_FLOOR),
                "a HEAD before the not-before time: {:?} (anchor {anchor:?})",
                fake.head_asks()
            );
        }
    }
    assert!(
        !fake.head_asks().is_empty(),
        "the HEAD was made once the time came"
    );
    waited
}

#[test]
fn restart_mid_wait_does_not_head_early() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    reference(&v, true);
    // The restart is the anchor of every key nobody remembers: nothing is
    // asked before it plus the floor, however many passes run.
    let started = v.clock.monotonic();
    let waited = waits_until_due(&mut v, &fake, started, 12);
    assert!(waited >= 1, "a pass saw the entry and waited: {waited}");
    assert!(listed(&v, dead));
    // A second restart in the middle of a wait restarts the clock: it never
    // shortens it.
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    reference(&v, true);
    pass(&mut v);
    assert!(fake.head_asks().is_empty(), "inside the first wait");
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    let second = v.clock.monotonic();
    let waited = waits_until_due(&mut v, &fake, second, 12);
    assert!(
        waited >= 1,
        "the second start waited a full floor: {waited}"
    );
}

#[test]
fn a_deleted_result_waits_from_its_settle_time_and_a_retry_moves_it_later() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.put_on_wire();
    // First attempt: ambiguous, at T1.
    fake.pump(Policy::Ambiguous);
    v.step().expect("stage C");
    let t1 = v.clock.monotonic();
    // Second attempt after a fresh verdict, with a pin that loses the cancel
    // race: deleted, at T2.
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.put_on_wire();
    reference(&v, true);
    pass(&mut v);
    assert!(fake.cancels() >= 1);
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    let t2 = v.clock.monotonic();
    assert!(t2 > t1, "the attempts are apart");
    assert!(listed(&v, dead));
    // T1 + F is long past; T2 + F is not: the retried attempt anchors the wait.
    let waited = waits_until_due(&mut v, &fake, t2, 12);
    assert!(waited >= 1, "the entry waited for T2 + F: {waited}");
    assert!(listed(&v, dead));
}

#[test]
fn a_recondemn_during_repair_is_not_admitted() {
    let (mut v, fake) = remote_vol(4);
    let dead = landed_after_a_lost_cancel(&mut v, &fake);
    let key = seg_key(dead);
    fake.set_repair(RepairMode::Pending);
    for _ in 0..3 {
        pass(&mut v);
    }
    assert!(!fake.repair_asks().is_empty());
    // A later mark finds the object unreferenced again: the repair is
    // pending, so no DELETE goes out over it.
    reference(&v, false);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(
        !fake.queued().contains(&key),
        "no admit while the repair is pending"
    );
    assert!(listed(&v, dead));
    // The repair is done: the object is dead again and is admitted.
    fake.set_repair(RepairMode::Done);
    assert!(
        until(&mut v, 8, |_| fake.queued().contains(&key)),
        "after Done the object is judged and sent again"
    );
}

#[test]
fn a_second_delete_after_repair_is_repaired_again() {
    let (mut v, fake) = remote_vol(4);
    let dead = landed_after_a_lost_cancel(&mut v, &fake);
    let key = seg_key(dead);
    fake.set_repair(RepairMode::PutDone);
    assert!(until(&mut v, 8, |v| !listed(v, dead)), "repaired");
    let first: Vec<Gen> = fake.repair_asks().iter().map(|a| a.1).collect();
    assert!(!first.is_empty());
    // Dead again, condemned again, sent again, referenced again.
    reference(&v, false);
    assert!(
        until(&mut v, 12, |_| fake.queued().contains(&key)),
        "condemned and queued again"
    );
    fake.put_on_wire();
    reference(&v, true);
    for _ in 0..3 {
        pass(&mut v);
    }
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    assert!(!fake.in_bucket(&key), "the second DELETE landed");
    fake.set_repair(RepairMode::PutDone);
    assert!(until(&mut v, 10, |v| !listed(v, dead)));
    assert!(fake.in_bucket(&key), "repaired again");
    let gens: Vec<Gen> = fake.repair_asks().iter().map(|a| a.1).collect();
    assert!(
        gens.iter().any(|g| !first.contains(g)),
        "the second repair is a new generation: {gens:?} vs {first:?}"
    );
    assert!(
        v.gc.remote_stats().expect("stats").repaired >= 2,
        "two repairs of the same key"
    );
}

#[test]
fn a_flag_rebuilt_entry_is_headed() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    // The list is lost but the index flag stands: reconciliation adopts the
    // flagged segment as an entry nobody remembers.
    v.store
        .store_condemned(&CondemnedList::default().to_file().expect("empty list"))
        .expect("stored");
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    reference(&v, true);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(listed(&v, dead), "the adopted entry is not dropped blind");
    assert!(
        fake.head_asks().iter().any(|(k, _)| *k == seg_key(dead)),
        "it is headed first"
    );
}

#[test]
fn a_lost_repair_stays_listed_and_is_counted() {
    let (mut v, fake) = remote_vol(4);
    let dead = landed_after_a_lost_cancel(&mut v, &fake);
    fake.set_repair(RepairMode::Lost);
    for _ in 0..5 {
        pass(&mut v);
    }
    assert!(listed(&v, dead) && flagged(&v, dead) && v.segments().contains(&dead));
    let s = v.gc.remote_stats().expect("stats");
    assert!(s.repair_lost >= 1 && s.repaired == 0, "{s:?}");
    assert!(
        s.repairs_pending >= 1,
        "still pending for the detach answer"
    );
}

#[test]
fn unlist_clears_flag_and_ambiguous() {
    // A kill at `after_unlist`: the entry and the flag are gone, the object is
    // on the bucket, and no pass lists it again.
    let (mut v, fake) = remote_vol(4);
    let dead = landed_after_a_lost_cancel(&mut v, &fake);
    fake.set_repair(RepairMode::PutDone);
    v.gc = {
        // The same collector state cannot move into a hooked one: restart.
        fake.forget_inflight();
        Gc::with_hooks(
            Arc::new(v.store.clone()),
            v.cfg,
            Arc::new(StopAt("gc.remote.repair.after_unlist")),
        )
        .with_remote(Arc::new(half_over(&fake, Duration::ZERO)))
    };
    let mut crashed = false;
    for _ in 0..40 {
        v.clock.advance(Duration::from_secs(300));
        if v.step().is_err() {
            crashed = true;
            break;
        }
    }
    assert!(crashed, "the collector reached after_unlist");
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    for _ in 0..6 {
        pass(&mut v);
    }
    assert!(!listed(&v, dead), "no entry after the restart");
    assert!(!flagged(&v, dead), "no flag after the restart");
    assert!(fake.in_bucket(&seg_key(dead)));
    assert!(v.segments().contains(&dead));
}

#[test]
fn a_kill_before_the_unlist_repeats_the_decision() {
    let (mut v, fake) = remote_vol(4);
    let dead = landed_after_a_lost_cancel(&mut v, &fake);
    fake.set_repair(RepairMode::PutDone);
    fake.forget_inflight();
    v.gc = Gc::with_hooks(
        Arc::new(v.store.clone()),
        v.cfg,
        Arc::new(StopAt("gc.remote.repair.before_unlist")),
    )
    .with_remote(Arc::new(half_over(&fake, Duration::ZERO)));
    let mut crashed = false;
    for _ in 0..40 {
        v.clock.advance(Duration::from_secs(300));
        if v.step().is_err() {
            crashed = true;
            break;
        }
    }
    assert!(crashed, "the collector reached before_unlist");
    assert!(listed_on_disk(&v, dead), "the entry is still stored");
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    assert!(until(&mut v, 10, |v| !listed(v, dead)));
    assert!(fake.in_bucket(&seg_key(dead)));
}

#[test]
fn a_fresh_entry_is_dropped_without_a_head() {
    // The allow-list: listed by this tenure, never admitted. Nothing asks the
    // bucket anything.
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    let key = seg_key(dead);
    // The key is queued; the pin cancels it before it is sent.
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    reference(&v, true);
    pass(&mut v);
    assert!(fake.cancels() >= 1);
    fake.pump(Policy::Deleted); // the flag came first: `Unsent(Cancelled)`
    assert!(until(&mut v, 8, |v| !listed(v, dead)));
    assert!(fake.head_asks().is_empty() && fake.repair_asks().is_empty());
    assert!(!fake.sent().contains(&key), "nothing was sent");
}

/// S4: the DELETE landed, but an abandoned pass had bound the key to its
/// verdict. The local file is the last copy: it stays, the entry stays, and
/// only a fresh `Delete` verdict, answered 404, finishes the local half.
#[test]
fn a_cancelled_key_that_landed_keeps_its_local_copy() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.put_on_wire();
    urgent(&mut v, 1).expect("an abandoned pass cancels every queued key");
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    assert!(
        v.segments().contains(&dead) && listed(&v, dead),
        "the file and the entry stay"
    );
    assert!(
        !fake.unlinked().contains(&dead.raw()),
        "no local unlink of a landed but cancelled key"
    );
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.pump(Policy::AlreadyGone);
    v.step().expect("stage C");
    assert!(fake.unlinked().contains(&dead.raw()), "now it finishes");
}

// ------------------------------------------------------------------ M17 A2

/// While the lost-list marker stands, **every** entry goes through the HEAD:
/// the allow-list's fresh entry (listed by this tenure, never admitted) would
/// be dropped without one otherwise (M-A2-5... M4).
#[test]
fn every_entry_is_headed_while_the_marker_stands() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    let key = seg_key(dead);
    // The marker stands (an earlier life's list was lost).
    v.store.mark_list_lost().expect("the marker");
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    reference(&v, true);
    pass(&mut v);
    assert!(fake.cancels() >= 1);
    fake.pump(Policy::Deleted); // the flag came first: `Unsent(Cancelled)`
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(
        fake.head_asks().iter().any(|(k, _)| *k == key),
        "a fresh entry is headed while the marker stands"
    );
    assert!(
        listed(&v, dead),
        "and it is not dropped while the bucket lacks the object"
    );
}

/// The control: with no marker the same fresh entry is dropped with no HEAD
/// (`a_fresh_entry_is_dropped_without_a_head`), and once the marker is cleared
/// an entry that was seeded or rebuilt under it is still headed (the allow-list
/// is for this tenure's own proposals only): a late reference after the clearing
/// pass is not a free pass (M4).
#[test]
fn late_reference_after_the_compare_is_headed() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    // A lost tenure: the entry is rebuilt from the flag.
    v.store
        .store_condemned(&CondemnedList::default().to_file().expect("empty list"))
        .expect("stored");
    v.store.mark_list_lost().expect("the marker");
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    // The clearing pass cleared the marker; the entry is still not this
    // tenure's proposal.
    v.store.clear_list_lost().expect("the marker is cleared");
    reference(&v, true);
    for _ in 0..4 {
        pass(&mut v);
    }
    assert!(
        fake.head_asks().iter().any(|(k, _)| *k == seg_key(dead)),
        "a late reference is headed after the marker is cleared"
    );
    assert!(listed(&v, dead), "and the entry is not dropped blind");
}

/// The tenure is recorded, explicitly and durably, before the first object is
/// handed to the reaper, and the list file exists by then.
#[test]
fn the_tenure_is_recorded_before_the_first_admit() {
    let (mut v, fake) = remote_vol(4);
    assert!(
        !v.store.backend_tenure().expect("read"),
        "nothing is recorded before a remote admit"
    );
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    assert!(
        v.store.backend_tenure().expect("read"),
        "the first admit recorded the tenure"
    );
    assert!(
        !matches!(
            v.store.condemned_state().expect("state"),
            lunix_iface::store::CondemnedState::Absent
        ),
        "a list stands by then: an absent one is lost from here on"
    );
    assert!(!v.store.list_lost().expect("marker"), "and no marker");
}

// ------------------------------------------------------------------ M17 A2c

/// S1: a key that waits for the not-before time (nothing was asked of the
/// publisher) whose verdict flips to Delete is admitted; it is not deferred
/// for the rest of the tenure. Mutation: remove the admit-when-not-asked rule
/// (the key stays deferred by "a repair is pending", no DELETE is queued, and
/// `repairs_pending` stays at 1).
#[test]
fn a_key_waiting_for_the_not_before_time_is_admitted_when_the_reference_goes() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |v| listed(v, dead)));
    restart_collector(&mut v, &fake, Arc::new(NoHooks));
    reference(&v, true);
    pass(&mut v);
    assert!(
        fake.head_asks().is_empty() && fake.repair_asks().is_empty(),
        "one pass inside the wait asks nothing"
    );
    assert!(listed(&v, dead), "the entry stays");
    assert!(
        v.gc.remote_stats().expect("stats").repairs_pending >= 1,
        "the key is waiting, counted as pending"
    );
    // The reference goes: the verdict is Delete again.
    reference(&v, false);
    assert!(
        until(&mut v, 16, |_| fake.queued().contains(&key)),
        "the key is admitted, not deferred for ever"
    );
    assert_eq!(
        v.gc.remote_stats().expect("stats").repairs_pending,
        0,
        "nothing is pending any more"
    );
}

/// N3: a key that already has a settle time and is admitted again (S1) takes
/// its next not-before time from the NEW settle, not the old one: the HEAD of
/// the next repair is not asked before T2 + F, though T1 + F is long past.
/// Mutation: keep the older settle time (`t` instead of `t.max(d.settled_at)`
/// where the reaper's result is recorded).
#[test]
fn a_readmitted_key_waits_from_its_new_settle_time() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.put_on_wire();
    // First attempt: ambiguous, at T1 (the entry keeps that settle time).
    fake.pump(Policy::Ambiguous);
    v.step().expect("stage C");
    let t1 = v.clock.monotonic();
    // Referenced inside T1 + F: the key waits and nothing is asked.
    reference(&v, true);
    pass(&mut v);
    assert!(
        fake.head_asks().is_empty() && fake.repair_asks().is_empty(),
        "inside the wait nothing is asked"
    );
    // The reference goes: admitted again although it has a settle time.
    reference(&v, false);
    assert!(
        until(&mut v, 16, |_| fake.queued().contains(&key)),
        "the key is admitted again"
    );
    fake.put_on_wire();
    // A pin names it again with the DELETE on the wire: the cancel loses, the
    // DELETE lands, and the entry stays (settled at T2).
    reference(&v, true);
    pass(&mut v);
    assert!(fake.cancels() >= 1);
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    let t2 = v.clock.monotonic();
    assert!(
        t2 >= t1 + REPAIR_FLOOR,
        "T1 + F is past by the second settle: {t1:?} {t2:?}"
    );
    assert!(listed(&v, dead));
    // Still referenced: the wait runs from T2.
    let waited = waits_until_due(&mut v, &fake, t2, 12);
    assert!(waited >= 1, "the entry waited for T2 + F: {waited}");
}

/// P2: a key the reaper settled with a DELETE that landed under a cancelled
/// verdict (S4) is held, not finished: with no `Delete` verdict for it, however
/// many passes run, the entry, the flag and the local file stay.
#[test]
fn an_s4_key_survives_many_passes_without_a_delete_verdict() {
    let (mut v, fake) = remote_vol(4);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    fake.put_on_wire();
    urgent(&mut v, 1).expect("an abandoned pass cancels every queued key");
    fake.pump(Policy::Deleted);
    v.step().expect("stage C");
    // Referenced again: the verdict is never Delete while the pin stands.
    reference(&v, true);
    for n in 0..8 {
        pass(&mut v);
        assert!(
            v.segments().contains(&dead) && listed(&v, dead) && flagged(&v, dead),
            "pass {n}: the entry, the flag and the file stay"
        );
        assert!(
            !fake.unlinked().contains(&dead.raw()),
            "pass {n}: the local half did not finish"
        );
    }
    // The reference goes and the publisher has put the object back (the
    // repair the referenced passes asked for): a fresh Delete verdict is sent,
    // answered 404, and finishes the local half.
    reference(&v, false);
    fake.set_repair(RepairMode::PutDone);
    assert!(until(&mut v, 16, |_| fake.queued().contains(&key)));
    fake.pump(Policy::AlreadyGone);
    v.step().expect("stage C");
    assert!(fake.unlinked().contains(&dead.raw()), "now it finishes");
}

/// Chunk 0 of the first commit is still indexed in `seg`.
fn indexed_in(v: &Vol, seg: lunix_format::SegId) -> bool {
    v.index
        .get(&v.id_of(1))
        .expect("lookup")
        .is_some_and(|c| c.hint.seg == seg)
}

/// M17 c17: the DELETE landed and the local half still waits when a mark finds
/// the unlisted segment used: the half is stopped, the entry stays, the loss is
/// counted once; with the reference gone it is forgotten.
#[test]
fn a_waiting_local_half_of_a_used_unlisted_segment_is_stopped() {
    let (mut v, fake) = remote_vol(4);
    fake.answer_heads_from_bucket(true);
    let dead = dead_segment(&mut v);
    let key = seg_key(dead);
    fake.put_in_bucket(&key);
    fake.fail_unlink(dead, true);
    assert!(until(&mut v, 8, |_| fake.queued().contains(&key)));
    assert_eq!(fake.pump_where(Policy::Deleted, |k| k == key), 1);
    v.step().expect("stage C: the local half fails");
    assert!(listed(&v, dead), "waiting for its local half");
    SegmentStore::delete(&v.store, dead).expect("gone from the listing");
    reference(&v, true);
    pass(&mut v);
    fake.fail_unlink(dead, false);
    for _ in 0..6 {
        pass(&mut v);
        assert!(listed(&v, dead) && flagged(&v, dead) && indexed_in(&v, dead));
    }
    assert!(fake.unlinked().is_empty(), "the local half is stopped");
    let s = v.gc.remote_stats().expect("stats");
    assert_eq!((s.uncondemn_after_send, s.repair_lost), (1, 1), "{s:?}");
    assert_eq!(s.repairs_pending, 1, "a detach is not durable: {s:?}");
    reference(&v, false);
    assert!(until(&mut v, 8, |v| !listed(v, dead)), "forgotten");
    assert!(!flagged(&v, dead) && !indexed_in(&v, dead));
    let s = v.gc.remote_stats().expect("stats");
    assert_eq!((s.repairs_pending, s.repair_lost), (0, 1), "{s:?}");
}

/// M17 c17: without a remote half the same rule holds.
#[test]
fn without_a_half_a_used_segment_that_is_gone_stays_listed() {
    let mut v = Vol::new(4);
    let dead = dead_segment(&mut v);
    for _ in 0..30 {
        if listed(&v, dead) {
            break;
        }
        v.clock.advance(Duration::from_secs(1));
        v.step().expect("step");
    }
    assert!(listed(&v, dead), "condemned, its grace running");
    SegmentStore::delete(&v.store, dead).expect("the segment is lost");
    reference(&v, true);
    for _ in 0..4 {
        v.passes(1).expect("a pass");
        assert!(listed(&v, dead) && flagged(&v, dead) && indexed_in(&v, dead));
    }
    reference(&v, false);
    v.passes(2).expect("passes");
    assert!(!listed(&v, dead) && !flagged(&v, dead) && !indexed_in(&v, dead));
}
