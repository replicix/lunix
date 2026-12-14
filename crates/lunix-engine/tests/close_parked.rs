//! Run K P2 (design 3.5): `begin_close` fails the writes parked for the
//! fence that have not started, once the close bound has run out; a write
//! with any part in the journal stays parked.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use lunix_iface::block::{IoOp, Tag};
use lunix_iface::journal::LaneId;
use lunix_iface::sync::FenceState;
use lunix_testkit::{FakeAuthority, JournalMode, MemJournalConfig};

const CS: u32 = 16 << 10;
const EIO: i32 = 5;
const BLOCK: usize = 4096;

fn setup(
    chunks: u64,
    max_files: u32,
    mode: JournalMode,
    pool_depth: u32,
) -> (Vol, Arc<FakeAuthority>) {
    let mut v = Vol::create(CS, chunks, 1, mode);
    v.set_journal(MemJournalConfig {
        lanes: 1,
        file_bytes: lunix_testkit::journal::MIN_FILE_BYTES,
        max_files,
        pool_depth,
        mode,
    });
    v.tweak = |c| c.max_io_buf_bytes = 4 << 20;
    let a = Arc::new(FakeAuthority::new(1));
    v.authority = a.clone();
    (v, a)
}

fn pump(r: &mut Running) {
    for _ in 0..20 {
        r.pump();
        r.engine.ring_timer_tick();
    }
}

fn fencing() -> FenceState {
    FenceState::Fencing {
        since: Duration::from_secs(1),
    }
}

/// An unstarted write parked for the fence, beside the request under test: the
/// control that the close ran and had something to fail (a test of "the close
/// leaves this one alone" is vacuous when the close does nothing at all).
fn parked_control(r: &mut Running) -> Tag {
    let t = r.submit(0, IoOp::Write, false, 3 << 20, 4096, &pattern(99, BLOCK));
    pump(r);
    assert!(!r.is_done(t), "state exists: the control write is parked");
    t
}

fn assert_control_failed(r: &mut Running, t: Tag, what: &str) {
    assert!(r.is_done(t), "{what}: the close failed the control write");
    let done = r.wait(&[t]);
    assert_eq!(done[0].0.errno(), Some(EIO), "{what}: {done:?}");
}

#[test]
fn a_nonzero_bound_keeps_an_unstarted_write_parked_until_it_elapsed() {
    let (v, a) = setup(16, 64, JournalMode::Immediate, 64);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    a.set_fence(fencing());
    let t1 = r.submit(0, IoOp::Write, false, 0, 4096, &pattern(1, BLOCK));
    let t2 = r.submit(0, IoOp::Discard, false, 4096, 4096, &[]);
    pump(&mut r);
    assert!(!r.is_done(t1) && !r.is_done(t2), "parked for the fence");
    assert!(v.hooks.take_seqs().is_empty(), "no part in the journal");
    r.engine.begin_close(Duration::from_secs(10));
    v.clock.advance(Duration::from_secs(9));
    pump(&mut r);
    assert!(
        !r.is_done(t1) && !r.is_done(t2),
        "the bound has not elapsed"
    );
    v.clock.advance(Duration::from_secs(1));
    pump(&mut r);
    assert!(r.is_done(t1) && r.is_done(t2), "the bound elapsed");
    let done = r.wait(&[t1, t2]);
    assert!(
        done.iter().all(|(s, _)| s.errno() == Some(EIO)),
        "failed with EIO: {done:?}"
    );
    assert!(v.hooks.take_seqs().is_empty(), "still nothing journalled");
    drop(r.stop());
}

/// Review P7: the timer thread's signal reaches a queue that holds a write
/// parked for the fence, so the close bound is judged with no other event.
/// (The harness polls the queues by hand: this proves the timer addresses the
/// queue; the failing itself is the first test.)
#[test]
fn the_ring_timer_reaches_a_queue_with_a_write_parked_for_the_fence() {
    let (v, a) = setup(16, 64, JournalMode::Immediate, 64);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert_eq!(r.engine.ring_timer_tick(), 0, "nothing parked: no wake");
    a.set_fence(fencing());
    let t = r.submit(0, IoOp::Write, false, 0, 4096, &pattern(1, BLOCK));
    pump(&mut r);
    assert!(!r.is_done(t), "state exists: parked for the fence");
    assert_eq!(r.engine.ring_timer_tick(), 1, "the timer woke the queue");
    drop(r.stop());
}

#[test]
fn a_partially_appended_write_is_not_failed_by_the_close() {
    // Appends complete by hand and the lane holds one: the first 256-block
    // part is appended, the second finds the pool full and waits.
    let (v, a) = setup(256, 64, JournalMode::Manual, 1);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let blocks = 512usize;
    let t = r.submit(
        0,
        IoOp::Write,
        false,
        0,
        u32::try_from(blocks * BLOCK).expect("len"),
        &pattern(7, blocks * BLOCK),
    );
    pump(&mut r);
    if r.is_done(t) {
        panic!("done early: {:?}", r.wait(&[t]).remove(0).0);
    }
    assert_eq!(v.hooks.take_seqs().len(), 1, "one part is in the journal");
    // The first part completes (nothing outstanding any more) while the ring
    // refuses the second: only the part count tells it from an unstarted write.
    r.journal.set_nospace(true);
    assert_eq!(r.journal.complete_appends(LaneId(0), 1), 1);
    pump(&mut r);
    assert!(!r.is_done(t), "the second part still waits for the ring");
    a.set_fence(fencing());
    let control = parked_control(&mut r);
    r.engine.begin_close(Duration::ZERO);
    pump(&mut r);
    assert_control_failed(&mut r, control, "partial write");
    assert!(!r.is_done(t), "a write with a part in the journal stays");
    drop(r.stop());
}

/// A part appended but not yet completed (outstanding): the close must not
/// fail the write, whatever the order of the completion and the close.
#[test]
fn a_write_with_a_part_still_outstanding_is_not_failed_by_the_close() {
    let (v, a) = setup(256, 64, JournalMode::Manual, 1);
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let blocks = 512usize;
    let t = r.submit(
        0,
        IoOp::Write,
        false,
        0,
        u32::try_from(blocks * BLOCK).expect("len"),
        &pattern(8, blocks * BLOCK),
    );
    pump(&mut r);
    assert_eq!(v.hooks.take_seqs().len(), 1, "one part is in the journal");
    // The fence arrives and the close runs before the append completes.
    a.set_fence(fencing());
    let control = parked_control(&mut r);
    r.engine.begin_close(Duration::ZERO);
    pump(&mut r);
    assert_control_failed(&mut r, control, "outstanding part");
    assert!(!r.is_done(t), "an outstanding part keeps the write");
    drop(r.stop());
}

/// A multi-record discard with its first hole record appended and completed:
/// the later records wait, and the close leaves the discard alone.
#[test]
fn a_discard_with_a_hole_record_appended_is_not_failed_by_the_close() {
    let (mut v, a) = setup(64, 64, JournalMode::Manual, 1);
    v.tweak = |c| {
        c.map_fanout = 4;
        c.max_leaves_per_cut = 2;
    };
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let t = r.submit(0, IoOp::Discard, false, 0, 64 * CS, &[]);
    pump(&mut r);
    assert!(!r.is_done(t), "the discard is several records");
    assert_eq!(v.hooks.take_seqs().len(), 1, "one hole record is appended");
    r.journal.set_nospace(true);
    assert_eq!(r.journal.complete_appends(LaneId(0), 1), 1);
    pump(&mut r);
    assert!(!r.is_done(t), "the next record waits for the ring");
    a.set_fence(fencing());
    r.engine.begin_close(Duration::ZERO);
    pump(&mut r);
    assert!(
        !r.is_done(t),
        "a discard with a record in the journal stays"
    );
    drop(r.stop());
}
