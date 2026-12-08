//! M8 follow-up R-1: detach on the real file journal, right after a FLUSH.
//!
//! The journal's flush coordinator writes a mark of its own (a `write_seq`
//! the engine did not issue) `mark_idle` after a flush group. A detach that
//! starts inside that time must still answer `Released`: a mark carries no
//! data, so a number above the final FULL that only a mark holds is not an
//! uncovered write. The engine tests run on `MemJournal`, which writes no
//! mark unless told.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::volume::{create, params};
use common::{pattern, scratch, Driver};
use lunix_engine::{DetachLink, DetachOptions, DetachOutcome, Drained};
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::journal::Journal;
use lunix_iface::Result;
use lunixd::stack::open_volume;

const CS: u32 = 64 << 10;
const BOUND: Duration = Duration::from_secs(10);

/// Publication and the lease as a detach finds them when the bucket already
/// holds everything; what the link was asked is recorded.
struct Link {
    drained: AtomicU64,
    released: AtomicU64,
}

impl DetachLink for Link {
    fn drain(&self, target: CommitSeq, _bound: Duration) -> Result<Drained> {
        self.drained.store(target.0, Ordering::SeqCst);
        Ok(Drained::Done)
    }
    fn release(&self) -> Result<()> {
        self.released.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Writes, FLUSHes and detaches at once, on a journal that writes its marks
/// as soon as it can (`mark_idle` of one millisecond), `rounds` times on
/// fresh volumes. Returns how many marks the journals wrote in all.
fn flush_then_detach(rounds: u32, mark_idle: Duration, pause_before_detach: bool) -> u64 {
    let mut marks = 0;
    for round in 0..rounds {
        let Some(t) = scratch("detach-real") else {
            return marks;
        };
        let mode = CryptoMode::Plain;
        let v = create(t.path(), mode, CS);
        let mut p = params(&v, mode);
        p.journal_tweak = Some(Arc::new(move |j| j.mark_idle = Some(mark_idle)));
        let s = open_volume(p).expect("open");
        let mut d = Driver::new(&s.engine, 2, 1 << 20);
        for i in 0..4u64 {
            let data = pattern(round as u64 * 16 + i, CS as usize);
            assert!(d.write_on(0, i * u64::from(CS), &data).is_ok(), "write {i}");
        }
        assert!(d.flush().is_ok(), "flush");
        if pause_before_detach {
            // Let the mark fire before the detach starts: the numbers it
            // takes sit above the tip when the first cut is chosen.
            let issued = s.journal.last_issued();
            let end = std::time::Instant::now() + Duration::from_secs(2);
            while s.journal.last_issued() == issued && std::time::Instant::now() < end {
                std::thread::yield_now();
            }
            assert!(
                s.journal.last_issued() > issued,
                "round {round}: the journal wrote no mark"
            );
        }
        let link = Link {
            drained: AtomicU64::new(0),
            released: AtomicU64::new(0),
        };
        let out = s
            .engine
            .detach_async(
                &link,
                DetachOptions {
                    publish_bound: Some(BOUND),
                },
            )
            .expect("detach");
        assert!(
            matches!(out, DetachOutcome::Released { .. }),
            "round {round}: {out:?}"
        );
        assert_eq!(link.released.load(Ordering::SeqCst), 1, "released once");
        marks += s.journal.marks_written();
    }
    marks
}

#[test]
fn detach_right_after_a_flush_is_released_with_marks_on() {
    flush_then_detach(20, Duration::from_millis(1), false);
}

#[test]
fn detach_after_the_mark_fired_is_released() {
    let marks = flush_then_detach(5, Duration::from_millis(1), true);
    assert!(
        marks > 0,
        "marks were written, so the test saw the real path"
    );
}
