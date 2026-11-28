//! The ledger of a cut in flight (ADR-32 walk-through, `lunix_iface::space`):
//! the cut's bytes are not charged twice for longer than they must be. The
//! segment bound is replaced by the sealed sizes as soon as the destager
//! returns (C4), and the journal records of the cut stop counting once the
//! commit is durable (C6), not at the reclaim (C9).

mod common;

use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use common::*;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::SegmentStore;
use lunix_testkit::JournalMode;

const WAIT: Duration = Duration::from_secs(30);

fn held(r: &Running, k: SpaceKind) -> u64 {
    r.space.snapshot().by_kind[k.index()]
}

fn sealed_bytes(r: &Running) -> u64 {
    SegmentStore::list(&r.store)
        .expect("list segments")
        .iter()
        .map(|s| s.size_bytes)
        .sum()
}

/// Runs one commit of a fresh write, parked at `point`; `check` runs while
/// the commit is parked there.
fn at_point(point: &'static str, check: impl FnOnce(&Running)) {
    let v = Vol::create(16 << 10, 16, 2, JournalMode::Mixed(7));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for i in 0..4u64 {
        assert!(r.write(0, i * 16384, &pattern(i + 1, 16384), false).is_ok());
    }
    v.clock.advance(Duration::from_secs(1));
    let hold = v.hooks.park_at(point);
    let engine = &r.engine;
    std::thread::scope(|s| {
        let commit = s.spawn(move || engine.commit_now(false));
        match hold.reached.recv_timeout(WAIT) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                panic!("the commit never reached {point}")
            }
        }
        // A failed check must still let the commit go, or the scope hangs.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(&r)));
        hold.release.send(()).expect("release");
        commit.join().expect("commit thread").expect("commit");
        if let Err(p) = res {
            std::panic::resume_unwind(p);
        }
    });
}

#[test]
fn the_bound_is_charged_at_c2_and_replaced_by_the_sealed_sizes_after_the_destage() {
    // Control: at C2 the bound is held and nothing is sealed yet, so the
    // check below is not satisfied by an empty ledger.
    at_point("engine.c2.cut", |r| {
        assert_eq!(sealed_bytes(r), 0, "nothing sealed at C2");
        assert!(held(r, SpaceKind::Segments) > 0, "the bound is held");
    });
    // At the first point after the destage (the re-hints are done) the
    // segments are charged at their sealed size, not at the bound.
    at_point("engine.c3.destaged", |r| {
        let sealed = sealed_bytes(r);
        assert!(sealed > 0, "the cut sealed segments");
        assert_eq!(held(r, SpaceKind::Segments), sealed);
    });
}

#[test]
fn the_journal_records_of_a_cut_stop_counting_once_its_commit_is_durable() {
    // Control: before C6 the records are still charged.
    at_point("engine.c5.map_sealed", |r| {
        assert!(held(r, SpaceKind::JournalReserved) > 0, "records charged");
    });
    // After C6 (parked at the checkpoint, C7) they are not, whatever the
    // reclaim at C9 has not done yet; the cut's store bytes are.
    at_point("engine.c7.checkpoint", |r| {
        assert_eq!(held(r, SpaceKind::JournalReserved), 0);
        assert!(
            held(r, SpaceKind::Segments) > 0,
            "its segments stay charged"
        );
    });
}
