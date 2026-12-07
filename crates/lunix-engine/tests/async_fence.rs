//! Plan 02 M8 item 5 (DESIGN 8.5, M-3, M-5, S-1): the lease on the write path.
//! A write parks in `Claiming`, in `Fencing` and when the lease ran out on the
//! host's own clock; it fails `EROFS` in `Fenced`; no cut starts in `Fenced`
//! or `Claiming`; reads and the local flush go on.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use lunix_engine::CommitOutcome;
use lunix_iface::block::IoOp;
use lunix_iface::gc::{
    Collector, GcBudget, GcControl, GcParams, GcPassSummary, GcProgress, GcState, GcStats, GcView,
};
use lunix_iface::space::SpaceGate;
use lunix_iface::store::CommitStore;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{ErrorKind, Result};
use lunix_testkit::{FakeAuthority, JournalMode, MemJournalConfig};

const CS: u32 = 16 << 10;
const EROFS: i32 = 30;
const EIO: i32 = 5;
const ENOSPC: i32 = 28;

fn setup() -> (Vol, Arc<FakeAuthority>) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Immediate);
    v.set_journal(MemJournalConfig {
        lanes: 2,
        file_bytes: lunix_testkit::journal::MIN_FILE_BYTES,
        max_files: 64,
        pool_depth: 64,
        mode: JournalMode::Immediate,
    });
    let a = Arc::new(FakeAuthority::new(1));
    v.authority = a.clone();
    (v, a)
}

fn pump(r: &mut Running, n: usize) {
    for _ in 0..n {
        r.pump();
        r.engine.ring_timer_tick();
    }
}

fn block(seed: u64) -> Vec<u8> {
    pattern(seed, 4096)
}

#[test]
fn fence_parks_then_readonly() {
    let (v, a) = setup();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let waker = r.engine.waker();
    let end = Duration::from_secs(10);
    a.set_valid_until(Some(end));
    // Just before the lease ends a write is admitted.
    v.clock.advance(end - Duration::from_millis(1));
    assert!(r.write(0, 0, &block(1), false).is_ok(), "at v - 1 ms");
    assert_eq!(v.hooks.take_seqs().len(), 1);
    // At `v` it parks, on the host's own clock: the fence state still says
    // `Live` because the renewer has not run.
    v.clock.advance(Duration::from_millis(1));
    assert_eq!(a.fence(), FenceState::Live);
    let t1 = r.submit(0, IoOp::Write, false, 4096, 4096, &block(2));
    let t2 = r.submit(1, IoOp::Write, false, 8192, 4096, &block(3));
    let t3 = r.submit(0, IoOp::Discard, false, 12288, 4096, &[]);
    pump(&mut r, 50);
    assert!(
        !r.is_done(t1) && !r.is_done(t2) && !r.is_done(t3),
        "parked, not failed"
    );
    assert!(
        v.hooks.take_seqs().is_empty(),
        "a park consumes no write_seq"
    );
    assert_eq!(
        r.space.snapshot().by_kind[lunix_iface::space::SpaceKind::JournalReserved.index()],
        r.engine.journal_charged(),
        "a park holds nothing in the ledger"
    );
    // A read goes on.
    let (st, data) = r.read(0, 0, 4096);
    assert!(st.is_ok());
    assert_eq!(data, block(1));
    // Renewal heals: they proceed.
    a.set_valid_until(Some(end * 100));
    waker();
    let done = r.wait(&[t1, t2, t3]);
    assert!(done.iter().all(|(s, _)| s.is_ok()), "{done:?}");
    assert_eq!(v.hooks.take_seqs().len(), 3);
    // Fenced: a parked write and new ones get EROFS, reads and a flush work.
    a.set_valid_until(Some(Duration::ZERO));
    let t4 = r.submit(0, IoOp::Write, false, 16384, 4096, &block(4));
    pump(&mut r, 10);
    assert!(!r.is_done(t4), "parked again");
    a.set_fence(FenceState::Fenced);
    waker();
    let (st, _) = r.wait(&[t4]).remove(0);
    assert_eq!(st.errno(), Some(EROFS), "the parked write is refused");
    let st = r.write(1, 20480, &block(5), false);
    assert_eq!(st.errno(), Some(EROFS), "a new write is refused");
    let st = r.hole(0, IoOp::WriteZeroes, 24576, 4096);
    assert_eq!(st.errno(), Some(EROFS), "so is write-zeroes");
    assert!(v.hooks.take_seqs().is_empty(), "no number after the fence");
    assert!(r.read(1, 8192, 4096).0.is_ok(), "reads continue");
    assert!(
        r.flush(0).is_ok(),
        "a flush of what was journalled succeeds"
    );
    drop(r.stop());
}

#[test]
fn claiming_and_fencing_park_and_live_resumes() {
    for parked in [
        FenceState::Claiming,
        FenceState::Fencing {
            since: Duration::from_secs(1),
        },
    ] {
        let (v, a) = setup();
        let mut r = v.open().map_err(|e| e.0).expect("open");
        let waker = r.engine.waker();
        a.set_fence(parked);
        let t = r.submit(0, IoOp::Write, false, 0, 4096, &block(1));
        let t2 = r.submit(0, IoOp::Write, false, 4096, 4096, &block(2));
        pump(&mut r, 20);
        assert!(!r.is_done(t) && !r.is_done(t2), "{parked:?}");
        a.set_fence(FenceState::Live);
        waker();
        assert!(
            r.wait(&[t, t2]).iter().all(|(s, _)| s.is_ok()),
            "{parked:?}"
        );
        // Arrival order is the write_seq order.
        let seqs = v.hooks.take_seqs();
        assert_eq!(seqs.len(), 2);
        assert_eq!(seqs[0].1, t, "{parked:?}: the first to arrive is first");
        assert!(seqs[0].2 < seqs[1].2);
        drop(r.stop());
    }
}

/// M-5: the time of a fence park is not counted towards the ring deadline.
/// The ring is full when the lease heals; the write, five minutes old, waits
/// for the ring on a fresh clock and is not failed `ENOSPC`.
#[test]
fn a_fence_park_is_not_counted_towards_the_ring_deadline() {
    let (v, a) = setup();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    let waker = r.engine.waker();
    for i in 0..4u64 {
        assert!(r.write(0, i * 4096, &block(i), false).is_ok());
    }
    r.engine.commit_now(false).expect("seed cut");
    a.set_fence(FenceState::Fencing {
        since: Duration::ZERO,
    });
    let t1 = r.submit(0, IoOp::Write, false, 16384, 4096, &block(10));
    let t2 = r.submit(0, IoOp::Write, false, 20480, 4096, &block(11));
    pump(&mut r, 10);
    // Five minutes: far above `full_timeout` and the ring's minimum wait.
    v.clock.advance(Duration::from_secs(300));
    pump(&mut r, 10);
    assert!(!r.is_done(t1) && !r.is_done(t2), "still parked");
    // The lease heals while the ring has no room.
    r.journal.set_nospace(true);
    a.set_fence(FenceState::Live);
    waker();
    pump(&mut r, 50);
    assert!(
        !r.is_done(t1) && !r.is_done(t2),
        "waiting for the ring on a fresh clock, not failed: {:?}",
        r.engine.cut_stats()
    );
    // The ring has room after a cut: both complete, in order.
    r.journal.set_nospace(false);
    r.engine.commit_now(true).expect("cut");
    let done = r.wait(&[t1, t2]);
    assert!(done.iter().all(|(s, _)| s.is_ok()), "{done:?}");
    // The control: a ring wait that is really long still fails ENOSPC.
    r.journal.set_nospace(true);
    let t3 = r.submit(0, IoOp::Write, false, 24576, 4096, &block(12));
    pump(&mut r, 10);
    assert!(!r.is_done(t3));
    v.clock.advance(Duration::from_secs(300));
    pump(&mut r, 10);
    let (st, _) = r.wait(&[t3]).remove(0);
    // EIO unless a failed cut said "no space": either way the write failed.
    assert!(
        matches!(st.errno(), Some(EIO | ENOSPC)),
        "the ring deadline still applies: {st:?}"
    );
    drop(r.stop());
}

#[test]
fn no_cut_in_fenced() {
    let (mut v, a) = setup();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert!(r.write(0, 0, &block(1), false).is_ok());
    let tip = || CommitStore::tip(&r.store).expect("tip").expect("a commit");
    let before = tip();
    a.set_fence(FenceState::Fenced);
    // The first tick starts the dirty clock; past the commit interval the
    // trigger fires and the tick tries a cut.
    let _ = r.engine.tick().expect("first tick");
    v.clock.advance(Duration::from_secs(3600));
    assert_eq!(
        r.engine.commit_now(true).expect("fenced"),
        CommitOutcome::Fenced
    );
    assert_eq!(r.engine.tick().expect("tick"), CommitOutcome::Fenced);
    assert_eq!(tip(), before, "no commit file in Fenced");
    a.set_fence(FenceState::Claiming);
    assert_eq!(
        r.engine.commit_now(true).expect("claiming"),
        CommitOutcome::Claiming,
        "M-3: no FULL while claiming"
    );
    assert_eq!(tip(), before, "no commit file in Claiming");
    a.set_fence(FenceState::Fencing {
        since: Duration::ZERO,
    });
    assert!(matches!(
        r.engine.commit_now(true).expect("fencing"),
        CommitOutcome::Committed { .. }
    ));
    assert!(tip() > before, "a Fencing volume still cuts");
    // The journal kept the write that no cut covered in Fenced: it is
    // replayed after a restart.
    a.set_fence(FenceState::Live);
    assert!(r.write(0, 4096, &block(2), false).is_ok());
    a.set_fence(FenceState::Fenced);
    assert!(r.flush(0).is_ok(), "a fenced flush is local");
    let p = r.stop();
    v.absorb(p, 3);
    a.set_epoch(2);
    a.set_fence(FenceState::Live);
    let mut r = v.open().map_err(|e| e.0).expect("reopen");
    assert_eq!(r.read(0, 4096, 4096).1, block(2), "the tail was kept");
    drop(r.stop());
}

/// A FLUSH in `Fenced` completes after the local journal sync of what was
/// journalled: the acknowledged write is durable here, whatever the bucket
/// says, and survives a crash (a fresh attach replays it).
#[test]
fn fenced_flush_is_local() {
    let (mut v, a) = setup();
    let mut r = v.open().map_err(|e| e.0).expect("open");
    assert!(r.write(0, 0, &block(7), false).is_ok());
    assert!(r.write(1, 4096, &block(8), false).is_ok());
    let flushed = v.checks.flush_submitted.load(Ordering::SeqCst);
    a.set_fence(FenceState::Fenced);
    assert!(r.flush(0).is_ok(), "the flush completes");
    assert!(
        v.checks.flush_submitted.load(Ordering::SeqCst) > flushed,
        "it went through the local journal's group flush"
    );
    // A write after the fence is refused and leaves nothing behind.
    let st = r.write(0, 8192, &block(9), false);
    assert_eq!(st.errno(), Some(EROFS));
    // Kill the process; the journal keeps what the flush made durable.
    v.absorb(r.stop(), 11);
    a.set_epoch(2);
    a.set_fence(FenceState::Live);
    let mut r = v.open().map_err(|e| e.0).expect("reopen at the next epoch");
    assert_eq!(r.read(0, 0, 4096).1, block(7));
    assert_eq!(r.read(0, 4096, 4096).1, block(8));
    assert_eq!(r.read(0, 8192, 4096).1, vec![0; 4096], "the refused write");
    drop(r.stop());
}

/// Counts the steps it is given.
struct Counting(Arc<AtomicU64>);

impl Collector for Counting {
    fn step(&mut self, _v: &GcView<'_>, _b: GcBudget) -> Result<GcProgress> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(GcProgress {
            moved: Vec::new(),
            freed: 0,
            state: GcState::Idle,
            done: true,
            cut_wanted: false,
        })
    }
    fn urgent(&mut self, _v: &GcView<'_>, _w: u64) -> Result<GcProgress> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(GcProgress {
            moved: Vec::new(),
            freed: 0,
            state: GcState::Idle,
            done: true,
            cut_wanted: false,
        })
    }
    fn dry_run(&mut self, _v: &GcView<'_>) -> Result<GcPassSummary> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(GcPassSummary::default())
    }
    fn stats(&self) -> GcStats {
        GcStats::default()
    }
}

fn gc_on(cfg: &mut lunix_engine::EngineConfig) {
    cfg.gc_budget = Some(GcBudget {
        max_duration: Duration::from_millis(50),
        max_bytes: 1 << 20,
    });
    cfg.gc_params = Some(GcParams {
        retain_last: 2,
        grace: Duration::from_secs(60),
        read_timeout: Duration::from_secs(10),
        rate_bytes_per_s: 64 << 20,
        live_threshold: 0.5,
        chunk_size: CS,
        id_len: lunix_format::IdLen::Sixteen,
    });
}

/// S-1: local GC is inert in `Claiming` only; eviction and compaction are
/// allowed in `Live` and `Fencing` only.
#[test]
fn local_gc_is_inert_while_claiming() {
    let (mut v, a) = setup();
    v.tweak = gc_on;
    let steps = Arc::new(AtomicU64::new(0));
    *lock(&v.collector) = Some(Box::new(Counting(Arc::clone(&steps))));
    let r = v.open().map_err(|e| e.0).expect("open");
    let table = [
        (FenceState::Claiming, false, false),
        (FenceState::Live, true, true),
        (
            FenceState::Fencing {
                since: Duration::ZERO,
            },
            true,
            true,
        ),
        (FenceState::Fenced, true, false),
    ];
    for (state, gc, evict) in table {
        a.set_fence(state);
        let before = steps.load(Ordering::SeqCst);
        let _ = r.engine.tick();
        let ran = steps.load(Ordering::SeqCst) > before;
        assert_eq!(ran, gc, "{state:?}: a GC step");
        let pass = r.engine.run_pass(true);
        match (gc, pass) {
            (true, Ok(_)) => {}
            (false, Err(e)) => assert_eq!(e.kind(), ErrorKind::Busy, "{state:?}: {e}"),
            (want, got) => panic!("{state:?}: gc {want} but the pass said {got:?}"),
        }
        assert_eq!(r.engine.evict_or_compact_ok(), evict, "{state:?}");
    }
    drop(r.stop());
}
