//! The ledger of a cut in flight (ADR-32 walk-through, `lunix_iface::space`):
//! the cut's bytes are not charged twice for longer than they must be. The
//! segment bound is replaced by the sealed sizes as soon as the destager
//! returns (C4), and the journal records of the cut stop counting once the
//! commit is durable (C6), not at the reclaim (C9).

mod common;

use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use common::*;
use lunix_engine::CommitOutcome;
use lunix_iface::block::IoOp;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::SegmentStore;
use lunix_testkit::{JournalMode, MemJournalConfig};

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

/// What a restart would charge for the journal right now: the durable images
/// of a live volume (a kill here), opened again; its ledger's
/// `JournalReserved`. The volume's images are replaced, the live engine is
/// untouched.
fn recovery_charge(v: &mut Vol, r: &Running) -> u64 {
    let p = Pieces {
        store: r.store.clone(),
        index: std::sync::Arc::clone(&r.index),
        journal: std::sync::Arc::clone(&r.journal),
    };
    v.absorb(p, 5);
    let again = v.open().map_err(|e| e.0).expect("open the killed image");
    let charge = held(&again, SpaceKind::JournalReserved);
    drop(again.stop());
    charge
}

#[cfg(feature = "testsupport")]
fn legacy_tweak(c: &mut lunix_engine::EngineConfig) {
    c.legacy_journal_release_at_c9 = true;
}

/// Runs a cut parked at the checkpoint (C7, after C6 is durable and before
/// the reclaim at C9) and returns the live journal charge and the recovery
/// charge of a kill at that point.
fn charges_between_c6_and_c9(legacy: bool) -> (u64, u64) {
    let mut v = Vol::create(16 << 10, 16, 2, JournalMode::Mixed(7));
    #[cfg(feature = "testsupport")]
    if legacy {
        v.tweak = legacy_tweak;
    }
    #[cfg(not(feature = "testsupport"))]
    assert!(!legacy, "the old order needs the testsupport feature");
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for i in 0..4u64 {
        assert!(r.write(0, i * 16384, &pattern(i + 1, 16384), true).is_ok());
    }
    v.clock.advance(Duration::from_secs(1));
    let hold = v.hooks.park_at("engine.c7.checkpoint");
    let engine = &r.engine;
    let mut out = (0, 0);
    std::thread::scope(|s| {
        let commit = s.spawn(move || engine.commit_now(false));
        hold.reached.recv_timeout(WAIT).expect("parked at C7");
        let live = held(&r, SpaceKind::JournalReserved);
        let rec = recovery_charge(&mut v, &r);
        out = (live, rec);
        hold.release.send(()).expect("release");
        commit.join().expect("commit thread").expect("commit");
    });
    out
}

#[test]
fn the_live_journal_charge_equals_the_recovery_charge_between_c6_and_c9() {
    let (live, recovered) = charges_between_c6_and_c9(false);
    assert_eq!(live, recovered, "the ledger equals what a restart charges");
    assert_eq!(live, 0, "the cut covered every record");
}

#[cfg(feature = "testsupport")]
#[test]
fn control_the_old_release_at_c9_breaks_the_invariant_between_c6_and_c9() {
    let (live, recovered) = charges_between_c6_and_c9(true);
    assert_eq!(recovered, 0, "a kill after C6 charges nothing");
    assert!(live > 0, "the old order still holds the records: {live}");
}

#[test]
fn after_every_cut_the_ledger_equals_the_recovery_charge() {
    let mut v = Vol::create(16 << 10, 16, 2, JournalMode::Mixed(7));
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for round in 0..4u64 {
        for i in 0..3u64 {
            let off = (round * 3 + i) % 12 * 16384;
            assert!(r
                .write(0, off, &pattern(round * 10 + i + 1, 16384), true)
                .is_ok());
        }
        v.clock.advance(Duration::from_secs(1));
        r.engine.commit_now(false).expect("commit");
        // Records after the cut stay charged, and a restart charges them.
        assert!(r
            .write(1, 3 * 16384, &pattern(900 + round, 4096), true)
            .is_ok());
        let live = held(&r, SpaceKind::JournalReserved);
        assert!(live > 0, "the uncut write is charged");
        assert_eq!(live, r.engine.journal_charged(), "round {round}");
        assert_eq!(live, recovery_charge(&mut v, &r), "round {round}");
        // Continue on a restarted engine, as after a kill.
        let p = r.stop();
        v.absorb(p, round);
        r = v.open().map_err(|e| e.0).expect("reopen");
        assert_eq!(held(&r, SpaceKind::JournalReserved), live, "round {round}");
    }
}

/// A writer parked for the ring (it found no room, so `journal_full` is set)
/// is re-judged once the cut ends: C9 clears the flag after the reclaim and
/// signals every queue, even though the C6 release already woke the writers
/// parked on the ledger. The test approximates the full ring with the fake
/// journal's no-space switch (cleared when the ring has room again) and runs
/// the queues by hand; it shows the write completes and no waiter is left.
#[test]
fn a_write_parked_for_a_full_ring_runs_once_the_cut_ends() {
    let mut v = Vol::create(16 << 10, 64, 4, JournalMode::Immediate);
    v.set_journal(MemJournalConfig {
        lanes: 4,
        file_bytes: lunix_testkit::journal::MIN_FILE_BYTES,
        max_files: 64,
        pool_depth: 64,
        mode: JournalMode::Immediate,
    });
    let mut r = v.open().map_err(|e| e.0).expect("open");
    for i in 0..8u64 {
        assert!(r
            .write((i % 4) as usize, i * 4096, &pattern(i + 1, 4096), false)
            .is_ok());
    }
    r.engine.commit_now(false).expect("seed");
    // Dirty blocks for the next cut.
    for i in 8..16u64 {
        assert!(r
            .write((i % 4) as usize, i * 4096, &pattern(i + 1, 4096), false)
            .is_ok());
    }
    r.journal.set_nospace(true);
    let data = pattern(7, 4096);
    let t = r.submit(0, IoOp::Write, false, 4096, 4096, &data);
    for _ in 0..20 {
        r.pump();
    }
    assert!(!r.is_done(t), "the write waits for the ring");
    assert_eq!(r.engine.cut_stats().ring_waiters, 1);
    // The ring has room again when the cut reclaims; the cut ends.
    r.journal.set_nospace(false);
    let out = r.engine.commit_now(false).expect("cut");
    assert!(matches!(out, CommitOutcome::Committed { .. }), "{out:?}");
    for _ in 0..50 {
        r.pump();
        if r.is_done(t) {
            break;
        }
    }
    assert!(r.is_done(t), "the C9 wake-up re-judged the parked write");
    assert_eq!(r.engine.cut_stats().ring_waiters, 0);
}
