//! `Readahead::shutdown_join`: the pump, its fetch tasks and the lookups on
//! blocking threads are over when it answers `true` (Fable runF M1), so no
//! clone of the tier (and with it the volume's `LOCK`) outlives the stop.

#[path = "miss_common/mod.rs"]
mod miss_common;
mod readahead_common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use lunix_cache::readahead::{Readahead, ReadaheadConfig, Resolver};
use lunix_format::segment::ContainerKind;
use lunix_format::{CryptoMode, Hint};
use lunix_iface::Result;
use lunix_s3fault::{Calls, Fault, Latency, Select};
use miss_common::real::{build, fixture, obj};
use miss_common::tier::{hint, wait_until, Bed, Opts};
use readahead_common::Table;

/// Answers like a [`Table`], but parks every lookup while `closed`.
struct Gated {
    table: Table,
    closed: Mutex<bool>,
    open: Condvar,
    entered: AtomicBool,
}

impl Gated {
    fn set(&self, closed: bool) {
        *self.closed.lock().expect("gate") = closed;
        self.open.notify_all();
    }
}

impl Resolver for Gated {
    fn resolve(&self, chunk: u64) -> Result<Option<Hint>> {
        self.entered.store(true, Ordering::SeqCst);
        let g = self.closed.lock().expect("gate");
        let _g = self
            .open
            .wait_while(g, |closed| *closed)
            .expect("gate wait");
        self.table.resolve(chunk)
    }
}

fn bed_and_table(chunks: usize) -> (Bed, Table, u32) {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let bed = Bed::sync(
        &f,
        Opts {
            read_timeout: Duration::from_secs(30),
            ..Opts::patient()
        },
    );
    let b = build(&f, ContainerKind::Segment, obj(1), 5, chunks);
    bed.put_sync(&b);
    let table = Table((0..chunks).map(|i| hint(&b, i)).collect());
    (bed, table, f.chunk_size)
}

fn alive(bed: &Bed) -> usize {
    bed.handle().metrics().num_alive_tasks()
}

/// A prefetch held at the bucket: the join answers `true` and the tasks the
/// readahead spawned are gone at that moment (no wait loop).
#[test]
fn the_join_ends_the_pump_and_its_held_fetches() {
    let (bed, table, chunk_size) = bed_and_table(64);
    let before = alive(&bed);
    let table = Arc::new(table);
    let ra = Readahead::new(
        &bed.tier,
        table.clone(),
        &bed.handle(),
        ReadaheadConfig::plan(chunk_size),
    )
    .expect("readahead");
    bed.fault.script(
        Select::AnyGet,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_secs(3_600))),
    );
    for c in 0..32 {
        ra.observe(c);
    }
    wait_until("a prefetch request is in flight", || {
        ra.status().inflight_requests > 0
    });
    assert!(
        alive(&bed) > before + 1,
        "state exists: the pump and a held fetch are alive"
    );
    assert!(ra.shutdown_join(&bed.handle(), Duration::from_secs(10)));
    assert_eq!(
        alive(&bed),
        before,
        "a task of the readahead outlived the join"
    );
    assert_eq!(
        Arc::strong_count(&table),
        1,
        "the pump or a fetch still holds the resolver (and with it the tier)"
    );
    // Again is a no-op that still answers true.
    assert!(ra.shutdown_join(&bed.handle(), Duration::from_secs(10)));
}

/// A lookup parked on a blocking thread cannot be cancelled: the join does
/// not claim the stop until it returned and let go of the resolver.
#[test]
fn the_join_waits_for_a_lookup_on_a_blocking_thread() {
    let (bed, table, chunk_size) = bed_and_table(64);
    let gated = Arc::new(Gated {
        table,
        closed: Mutex::new(true),
        open: Condvar::new(),
        entered: AtomicBool::new(false),
    });
    let ra = Readahead::new(
        &bed.tier,
        gated.clone(),
        &bed.handle(),
        ReadaheadConfig::plan(chunk_size),
    )
    .expect("readahead");
    for c in 0..8 {
        ra.observe(c);
    }
    wait_until("a lookup is parked", || {
        gated.entered.load(Ordering::SeqCst)
    });
    assert!(
        Arc::strong_count(&gated) > 1,
        "state exists: the readahead holds the resolver"
    );
    assert!(
        !ra.shutdown_join(&bed.handle(), Duration::from_millis(300)),
        "the join claimed a stop with a lookup still running"
    );
    gated.set(false);
    assert!(ra.shutdown_join(&bed.handle(), Duration::from_secs(10)));
    assert_eq!(
        Arc::strong_count(&gated),
        1,
        "the readahead let go of the resolver"
    );
}

/// A resolver that is slow to go away, and says when it has.
struct SlowDrop {
    gated: Arc<Gated>,
    gone: Arc<AtomicBool>,
}

impl Resolver for SlowDrop {
    fn resolve(&self, chunk: u64) -> Result<Option<Hint>> {
        self.gated.resolve(chunk)
    }
}

impl Drop for SlowDrop {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(200));
        self.gone.store(true, Ordering::SeqCst);
    }
}

/// The lookup counts as running until its clones are gone, not only until it
/// returned: here the parked lookup holds the last clone of a resolver whose
/// drop takes a while.
#[test]
fn the_join_waits_until_a_lookup_has_let_go_of_its_clones() {
    let (bed, table, chunk_size) = bed_and_table(64);
    let gated = Arc::new(Gated {
        table,
        closed: Mutex::new(true),
        open: Condvar::new(),
        entered: AtomicBool::new(false),
    });
    let gone = Arc::new(AtomicBool::new(false));
    let ra = Readahead::new(
        &bed.tier,
        Arc::new(SlowDrop {
            gated: Arc::clone(&gated),
            gone: Arc::clone(&gone),
        }),
        &bed.handle(),
        ReadaheadConfig::plan(chunk_size),
    )
    .expect("readahead");
    for c in 0..8 {
        ra.observe(c);
    }
    wait_until("a lookup is parked", || {
        gated.entered.load(Ordering::SeqCst)
    });
    assert!(!ra.shutdown_join(&bed.handle(), Duration::from_millis(300)));
    assert!(
        !gone.load(Ordering::SeqCst),
        "the lookup holds the resolver"
    );
    gated.set(false);
    assert!(ra.shutdown_join(&bed.handle(), Duration::from_secs(10)));
    assert!(
        gone.load(Ordering::SeqCst),
        "the join answered while a lookup still held the resolver"
    );
}

/// The join returns only after the pump's task is dropped, so right after it
/// the resolver the pump held is the test's alone. Repeated, because a stop
/// that merely aborted would win the race against the runtime's worker now and
/// then, not always.
#[test]
fn the_pump_has_let_go_of_its_resolver_when_the_join_answers() {
    let (bed, table, chunk_size) = bed_and_table(8);
    let table = Arc::new(table);
    for round in 0..300 {
        let ra = Readahead::new(
            &bed.tier,
            table.clone(),
            &bed.handle(),
            ReadaheadConfig::plan(chunk_size),
        )
        .expect("readahead");
        assert!(
            Arc::strong_count(&table) > 1,
            "state exists: the pump holds the resolver (round {round})"
        );
        assert!(ra.shutdown_join(&bed.handle(), Duration::from_secs(10)));
        assert_eq!(
            Arc::strong_count(&table),
            1,
            "the pump still held the resolver after the join (round {round})"
        );
    }
}
