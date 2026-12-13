//! The skip-set seed (M16 run F, design 4.9, Q12 (a)): the persisted condemned
//! list of a restarted process is put into the tier's delete marks, so the
//! evictor never takes a segment the collector already condemned.

mod evict_common;
mod miss_common;

use std::sync::Arc;

use evict_common::{Door, EvictBed};
use lunix_cache::tier::evict::{EvictOutcome, Skip};
use miss_common::real::cells;
use miss_common::MemDisk;

/// A seeded segment is condemned and the evictor skips it, ticket or not; its
/// file stays; a segment that was not seeded still evicts; a repeat seed adds
/// no new mark.
#[test]
fn seeded_segment_is_condemned_and_never_evicted() {
    let f = &cells()[0];
    let dir = evict_common::scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let doomed = b.seal(f, 1, 2);
    let kept = b.seal(f, 2, 2);
    b.upload(doomed);
    b.upload(kept);
    assert!(!b.tier.is_condemned(doomed), "no mark before the seed");

    assert_eq!(b.tier.seed_delete_marks([doomed]), 1);
    assert!(b.tier.is_condemned(doomed), "the seed set no mark");
    assert!(
        !b.tier.is_condemned(kept),
        "the seed marked another segment"
    );
    assert_eq!(b.tier.seed_delete_marks([doomed]), 0, "a mark stands");

    match b.tier.evict_segment(doomed) {
        Ok(EvictOutcome::Skipped(Skip::Condemned)) => {}
        other => panic!("a seeded segment was not skipped as condemned: {other:?}"),
    }
    assert!(
        b.is_local(doomed),
        "the file of a seeded segment was unlinked"
    );
    assert!(
        matches!(b.tier.evict_segment(kept), Ok(EvictOutcome::Evicted { .. })),
        "an unseeded segment must still evict"
    );
}

/// A ticket taken before the seed is stale after it (the evictor may hold one
/// across the seed call).
#[test]
fn ticket_taken_before_the_seed_is_stale() {
    let f = &cells()[0];
    let dir = evict_common::scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    let ticket = b.tier.proven_ticket(seg);
    assert_eq!(b.tier.seed_delete_marks([seg]), 1);
    let batch = b.tier.evict_prepare(vec![ticket]).expect("prepare");
    let results = b.tier.evict_commit_permitted(batch, &|| true);
    assert_eq!(results.len(), 1);
    assert!(
        matches!(&results[0].1, Ok(EvictOutcome::Skipped(Skip::Condemned))),
        "a stale ticket evicted: {:?}",
        results[0].1
    );
    assert!(b.is_local(seg), "the file was unlinked");
}

/// A seed over a mark that is already `Sent` leaves it `Sent` (Fable runF S4):
/// the reaper's DELETE may have landed, so the mark can no longer be
/// cancelled, and the seed counts no new mark.
#[test]
fn a_seed_over_a_sent_mark_keeps_it_sent() {
    let f = &cells()[0];
    let dir = evict_common::scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    assert_eq!(b.tier.seed_delete_marks([seg]), 1);
    assert!(b.tier.delete_sent(seg), "state exists: a mark stands");
    assert_eq!(b.tier.seed_delete_marks([seg]), 0, "the mark is not new");
    assert!(
        !b.tier.cancel_delete(seg),
        "the seed turned a `Sent` mark back into a cancellable one"
    );
    assert!(b.tier.is_condemned(seg));
}

/// Fable m16h STOP (b): the persisted list may name a segment whose DELETE the
/// previous process sent and never saw answered. This process's reaper does
/// not know that, so its cancel of an unsent key (`cancel_delete`, the path
/// `Deleter::cancel_unsent` takes) must not remove a seeded mark: the evictor
/// would otherwise take the local copy while the old DELETE may still land.
/// Only a 404 (`clear_delete_mark`) removes it.
#[test]
fn a_seeded_mark_cannot_be_cancelled_only_cleared() {
    let f = &cells()[0];
    let dir = evict_common::scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let seg = b.seal(f, 1, 2);
    b.upload(seg);
    assert_eq!(b.tier.seed_delete_marks([seg]), 1);
    assert!(b.tier.is_condemned(seg), "state exists: a mark stands");
    assert!(
        !b.tier.cancel_delete(seg),
        "a cancel removed a seeded mark: the old DELETE may still land"
    );
    assert!(b.tier.is_condemned(seg), "the mark stands");
    match b.tier.evict_segment(seg) {
        Ok(EvictOutcome::Skipped(Skip::Condemned)) => {}
        other => panic!("evicted after a refused cancel: {other:?}"),
    }
    assert!(b.tier.clear_delete_mark(seg), "a 404 clears it");
    assert!(!b.tier.is_condemned(seg), "and the mark is gone");
}

/// Fable m16hfix SHOULD 5: the seed takes one lock for the mark and its `Sent`
/// state, so a cancel that runs while the seed is in flight (the reaper's
/// undo of an unsent key) never finds a plain mark to remove. Stress, bounded:
/// a canceller sweeps the ids the seeder is marking; every seeded mark must
/// stand afterwards.
#[test]
fn a_cancel_racing_the_seed_never_removes_a_mark() {
    use lunix_format::SegId;
    let f = &cells()[0];
    let dir = evict_common::scratch();
    let b = EvictBed::new(f, &dir.path().join("vol"), Arc::new(MemDisk::new()));
    let ids: Vec<SegId> = (1..=20_000u64)
        .map(|n| SegId::from_raw(n).expect("a valid id"))
        .collect();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                for id in &ids {
                    let _ = b.tier.cancel_delete(*id);
                }
            }
        });
        assert_eq!(b.tier.seed_delete_marks(ids.iter().copied()), ids.len());
        done.store(true, std::sync::atomic::Ordering::Release);
    });
    let missing = ids.iter().filter(|id| !b.tier.is_condemned(**id)).count();
    assert_eq!(missing, 0, "a cancel removed a seeded mark");
}
