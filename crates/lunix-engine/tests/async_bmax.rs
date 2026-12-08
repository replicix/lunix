//! Plan 02 M8 item 7, the engine half (G2; Fable review M-4, M-5, M-6, S-6,
//! S-7): `B_max` through the real `lunix-space` gate, the status, the
//! registration of the pressure source and the refusal of a backend without
//! one.
//!
//! The publisher of most tests here is a stand-in (`Pub`): it implements the
//! two traits the real one does for the engine, `CommitObserver` and
//! `SpacePressure`, with the real one's arithmetic (`unsynced = admitted -
//! admitted at the newest published commit`), and a partition is a flag that
//! stops it publishing. `bmax_throttle_with_the_real_publisher` runs the same
//! scenario with the real `Publisher` and lease on the fault store
//! (`async_common::stack`), a partition of the bucket and the import of what
//! the bucket holds at the end; everything else here is the real engine,
//! queues, cuts and gate.

mod async_common;
#[path = "../../lunix-sync/tests/chain_common.rs"]
mod chain_common;
mod common;
#[path = "../../lunix-sync/tests/lease_common/mod.rs"]
mod lease_common;
#[path = "async_common/stack.rs"]
mod stack;

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use lunix_engine::{
    DetachLink, DetachOptions, DetachOutcome, Drained, ExpireReason, OpenError, STALL_REASON,
};
use lunix_format::journal::RecordKind;
use lunix_format::local::{FreeFloor, OnFull, SpaceSettings};
use lunix_format::CommitSeq;
use lunix_iface::block::{IoOp, Tag};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::journal::record_bytes;
use lunix_iface::space::{
    Ladder, LadderStep, LadderStepKind, PressureLevel, ReserveClass, ReserveOutcome, SpaceEvents,
    SpaceGate, SpaceKind, SpacePressure, SpaceSnapshot,
};
use lunix_iface::sync::{CommitObserver, CommitPublished, FenceState};
use lunix_iface::wake::WakeFd;
use lunix_space::{LunixSpace, ManualFs, SpaceConfig};
use lunix_testkit::{FakeAuthority, JournalMode, MemJournalConfig};
use stack::{with_clock_kick, PubLink, Stack};

const CS: u32 = 16 << 10;
const CHUNKS: u64 = 512;
const VOL: u64 = CS as u64 * CHUNKS;
const EROFS: i32 = 30;
const K: SpaceKind = SpaceKind::JournalReserved;
/// A 256 KiB write.
const WRITE_BLOCKS: u32 = 64;
const WRITE_BYTES: usize = WRITE_BLOCKS as usize * 4096;
const FULL_TIMEOUT: Duration = Duration::from_secs(60);

/// The charge of one 256 KiB write record.
fn rec() -> u64 {
    record_bytes(RecordKind::Write, WRITE_BLOCKS)
}

// ------------------------------------------------------------- the stand-in

/// The publisher's side of the engine's wiring, with the real arithmetic.
struct Pub {
    max: AtomicU64,
    /// `Engine::admitted_view`, bound after the engine opened.
    admitted: Mutex<Option<Arc<dyn Fn() -> u64 + Send + Sync>>>,
    /// `bytes_admitted` of the newest commit confirmed on the bucket.
    published: AtomicU64,
    /// `bytes_admitted` of the newest commit told of.
    last: AtomicU64,
    partitioned: AtomicBool,
    drain: AtomicU64,
    /// Overrides the unsynced figure (a test that holds the level).
    fixed: Mutex<Option<u64>>,
}

impl Pub {
    fn new(max: u64) -> Arc<Self> {
        Arc::new(Self {
            max: AtomicU64::new(max),
            admitted: Mutex::new(None),
            published: AtomicU64::new(0),
            last: AtomicU64::new(0),
            partitioned: AtomicBool::new(false),
            drain: AtomicU64::new(0),
            fixed: Mutex::new(None),
        })
    }

    fn hold(&self, unsynced: Option<u64>) {
        *lock(&self.fixed) = unsynced;
    }

    fn partition(&self) {
        self.partitioned.store(true, Ordering::SeqCst);
    }

    /// The bucket is reachable again: everything cut so far is confirmed.
    fn heal(&self) {
        self.partitioned.store(false, Ordering::SeqCst);
        self.published
            .store(self.last.load(Ordering::SeqCst), Ordering::SeqCst);
    }
}

impl SpacePressure for Pub {
    fn unsynced_bytes(&self) -> u64 {
        if let Some(f) = *lock(&self.fixed) {
            return f;
        }
        let admitted = lock(&self.admitted).as_ref().map_or(0, |f| f());
        admitted.saturating_sub(self.published.load(Ordering::SeqCst))
    }

    fn unsynced_max(&self) -> u64 {
        self.max.load(Ordering::SeqCst)
    }

    fn drain_rate(&self) -> Option<u64> {
        match self.drain.load(Ordering::SeqCst) {
            0 => None,
            r => Some(r),
        }
    }
}

impl CommitObserver for Pub {
    fn committed(&self, info: &CommitPublished) {
        self.last.store(info.bytes_admitted, Ordering::SeqCst);
        if !self.partitioned.load(Ordering::SeqCst) {
            self.published.store(info.bytes_admitted, Ordering::SeqCst);
        }
    }
}

// ------------------------------------------------------------ a counting gate

/// The real gate behind counters, to see how often the engine reserves and
/// releases and which sources it registers.
struct CountGate {
    g: Arc<LunixSpace>,
    reserves: AtomicU64,
    holes: AtomicU64,
    journal_releases: AtomicU64,
    sources: AtomicU64,
    charges: AtomicU64,
}

impl CountGate {
    fn new(g: Arc<LunixSpace>) -> Arc<Self> {
        Arc::new(Self {
            g,
            reserves: AtomicU64::new(0),
            holes: AtomicU64::new(0),
            journal_releases: AtomicU64::new(0),
            sources: AtomicU64::new(0),
            charges: AtomicU64::new(0),
        })
    }
}

impl Ladder for CountGate {
    fn register(&self, kind: LadderStepKind, step: Box<dyn LadderStep>) {
        self.g.register(kind, step);
    }
}

impl SpaceEvents for CountGate {
    fn fatal_io(&self, what: &str) {
        self.g.fatal_io(what);
    }

    fn is_read_only(&self) -> bool {
        self.g.is_read_only()
    }
}

impl SpaceGate for CountGate {
    fn reserve(
        &self,
        kind: SpaceKind,
        bytes: u64,
        wake: Option<&WakeFd>,
    ) -> lunix_iface::Result<ReserveOutcome> {
        self.g.reserve(kind, bytes, wake)
    }

    fn reserve_since(
        &self,
        kind: SpaceKind,
        bytes: u64,
        wake: Option<&WakeFd>,
        arrived: Duration,
        class: ReserveClass,
    ) -> lunix_iface::Result<ReserveOutcome> {
        if kind == K {
            let n = if class == ReserveClass::Hole {
                &self.holes
            } else {
                &self.reserves
            };
            n.fetch_add(1, Ordering::SeqCst);
        }
        self.g.reserve_since(kind, bytes, wake, arrived, class)
    }

    fn try_charge(&self, kind: SpaceKind, bytes: u64) -> lunix_iface::Result<bool> {
        self.g.try_charge(kind, bytes)
    }

    fn reserve_headroom(&self, kind: SpaceKind, bytes: u64) -> lunix_iface::Result<()> {
        self.g.reserve_headroom(kind, bytes)
    }

    fn release(&self, kind: SpaceKind, bytes: u64) {
        if kind == K {
            self.journal_releases.fetch_add(1, Ordering::SeqCst);
        }
        self.g.release(kind, bytes);
    }

    fn charge(&self, kind: SpaceKind, bytes: u64) -> lunix_iface::Result<()> {
        if kind == K && bytes > 0 {
            self.charges.fetch_add(1, Ordering::SeqCst);
        }
        self.g.charge(kind, bytes)
    }

    fn transfer(
        &self,
        from_kind: SpaceKind,
        to_kind: SpaceKind,
        from_bytes: u64,
        to_bytes: u64,
    ) -> lunix_iface::Result<()> {
        self.g.transfer(from_kind, to_kind, from_bytes, to_bytes)
    }

    fn tick(&self) -> usize {
        self.g.tick()
    }

    fn snapshot(&self) -> SpaceSnapshot {
        self.g.snapshot()
    }

    fn reconfigure(&self, settings: &SpaceSettings) -> lunix_iface::Result<()> {
        self.g.reconfigure(settings)
    }

    fn set_pressure(&self, p: Arc<dyn SpacePressure>) {
        self.sources.fetch_add(1, Ordering::SeqCst);
        self.g.set_pressure(p);
    }

    fn set_ring_pace(&self, rate: Option<u64>) {
        self.g.set_ring_pace(rate);
    }

    fn set_store_pace(&self, factor_milli: u64, in_flight: u64) {
        self.g.set_store_pace(factor_milli, in_flight);
    }

    fn store_pace_enabled(&self) -> bool {
        self.g.store_pace_enabled()
    }
}

// ----------------------------------------------------------------- the rig

struct Rig {
    v: Vol,
    r: Running,
    p: Arc<Pub>,
    gate: Arc<CountGate>,
    a: Arc<FakeAuthority>,
}

fn space_config() -> SpaceConfig {
    let mut c = SpaceConfig::new(SpaceSettings {
        free_floor: FreeFloor::Bytes(0),
        on_full: OnFull::Wait,
        full_timeout_ms: Some(u64::try_from(FULL_TIMEOUT.as_millis()).expect("ms")),
        cache_max: None,
        cache_max_percent: None,
        headroom: 0,
    });
    // The test moves the manual clock and calls `tick` itself.
    c.background_timers = false;
    c
}

/// A volume with a backend (epoch 1), the real gate over a roomy file system,
/// `lanes` queues and the stand-in publisher at `bmax`.
fn rig(bmax: u64, lanes: u16) -> Rig {
    let mut v = Vol::create(CS, CHUNKS, lanes, JournalMode::Immediate);
    v.set_journal(MemJournalConfig {
        lanes,
        file_bytes: lunix_testkit::journal::MIN_FILE_BYTES,
        max_files: 64,
        pool_depth: 64,
        mode: JournalMode::Immediate,
    });
    let a = Arc::new(FakeAuthority::new(1));
    v.authority = a.clone();
    let p = Pub::new(bmax);
    v.observer = p.clone();
    v.pressure = Some(p.clone());
    let fs = Arc::new(ManualFs::new(1 << 40, 1 << 40));
    let gate = CountGate::new(LunixSpace::new(space_config(), fs, v.clock.clone()).expect("gate"));
    v.gate = Some(gate.clone());
    let r = v.open().map_err(|e| e.0).expect("open");
    *lock(&p.admitted) = Some(r.engine.admitted_view());
    Rig { v, r, p, gate, a }
}

impl Rig {
    /// One turn of the host's loops: the gate's timer, the ring timer, the
    /// queues.
    fn turn(&mut self) {
        self.gate.tick();
        self.r.engine.ring_timer_tick();
        self.r.pump();
    }

    fn turns(&mut self, n: usize) {
        for _ in 0..n {
            self.turn();
        }
    }

    fn status(&self) -> lunix_engine::AsyncStatus {
        self.r.engine.async_status()
    }

    fn throttle(&self) -> lunix_iface::space::ThrottleFigures {
        self.gate.snapshot().throttle
    }

    fn held(&self) -> u64 {
        self.gate.snapshot().by_kind[K.index()]
    }

    fn end(self) {
        let Rig { r, gate, .. } = self;
        drop(r.stop());
        gate.g.shutdown();
    }
}

/// One write in flight on a queue, and what the device must hold after it.
struct Flight {
    tag: Tag,
    off: u64,
    data: Vec<u8>,
}

/// Four writers (one write in flight each) over a device of `VOL` bytes, with
/// an oracle.
struct Writers {
    flights: Vec<Option<Flight>>,
    oracle: Vec<u8>,
    next: u64,
    acked: u64,
    failed: Vec<String>,
    /// No new write is submitted: the flights in the air finish.
    stopped: bool,
}

impl Writers {
    fn new(lanes: usize) -> Self {
        Self {
            flights: (0..lanes).map(|_| None).collect(),
            oracle: vec![0; usize::try_from(VOL).expect("size")],
            next: 0,
            acked: 0,
            failed: Vec::new(),
            stopped: false,
        }
    }

    /// Tops every idle queue up with a write, then collects the completions.
    fn step(&mut self, rig: &mut Rig) {
        let gate = rig.gate.clone();
        self.step_on(&mut rig.r, &mut |r| {
            gate.tick();
            r.engine.ring_timer_tick();
            r.pump();
        });
    }

    /// As `step` on any engine, with the host's turn as `turn`.
    fn step_on(&mut self, r: &mut Running, turn: &mut dyn FnMut(&mut Running)) {
        for q in 0..self.flights.len() {
            if self.flights[q].is_none() && !self.stopped {
                let off = (self.next * WRITE_BYTES as u64) % VOL;
                let data = pattern(self.next, WRITE_BYTES);
                self.next += 1;
                let tag = r.submit(
                    q,
                    IoOp::Write,
                    false,
                    off,
                    u32::try_from(WRITE_BYTES).expect("len"),
                    &data,
                );
                self.flights[q] = Some(Flight { tag, off, data });
            }
        }
        turn(r);
        for slot in &mut self.flights {
            let Some(f) = slot.take() else { continue };
            if !r.is_done(f.tag) {
                *slot = Some(f);
                continue;
            }
            let (st, _) = r.wait(&[f.tag]).remove(0);
            if st.is_ok() {
                let at = usize::try_from(f.off).expect("off");
                self.oracle[at..at + WRITE_BYTES].copy_from_slice(&f.data);
                self.acked += 1;
            } else {
                self.failed.push(format!("{st:?} at {}", f.off));
            }
        }
    }

    fn waiting(&self) -> usize {
        self.flights.iter().flatten().count()
    }
}

// ------------------------------------------------------------------- tests

/// G2: with the bucket partitioned the writers stall at `B_max`, none fails,
/// nothing times out however long it lasts, the status says why, and a heal
/// lets them go on in order to a device that equals the oracle.
#[test]
fn bmax_throttle_end_to_end() {
    const BMAX: u64 = 4 << 20;
    let mut rig = rig(BMAX, 4);
    rig.p.partition();
    let mut w = Writers::new(4);
    let mut max_unsynced = 0;
    // A long partition: three times `full_timeout` of virtual time, local cuts
    // all the while (they do not publish).
    for round in 0..200u64 {
        w.step(&mut rig);
        rig.v.clock.advance(Duration::from_secs(1));
        if round % 8 == 7 {
            rig.r.engine.commit_now(false).expect("local cut");
        }
        max_unsynced = max_unsynced.max(rig.status().unsynced_bytes);
    }
    println!("max unsynced {max_unsynced} for B_max {BMAX}");
    assert!(
        w.failed.is_empty(),
        "writers parked, not failed: {:?}",
        w.failed
    );
    assert!(
        w.acked > 0 && w.acked * rec() >= BMAX,
        "the writers got to the cap"
    );
    assert_eq!(w.waiting(), 4, "every queue is stalled at the cap");
    // The gate judges the figure the engine keeps, which lags the ledger by
    // the records granted and not yet appended: at most one per queue.
    assert!(
        max_unsynced >= BMAX && max_unsynced < BMAX + 4 * rec(),
        "the bound is B_max plus one record per queue: {max_unsynced}"
    );
    let st = rig.status();
    assert_eq!(st.level, PressureLevel::Stalled);
    assert_eq!(st.stall, Some(STALL_REASON));
    assert_eq!(st.unsynced_max, BMAX);
    let t = rig.throttle();
    assert_eq!(
        (t.stalled_waiters, t.enospc, t.fulls, t.space_waiters),
        (4, 0, 0, 0),
        "a stall is not a full volume: {t:?}"
    );
    // The heal: a cut, the bucket confirms it, the next turn of the gate's
    // timer lets the writers go.
    rig.r.engine.commit_now(true).expect("cut");
    rig.p.heal();
    let acked = w.acked;
    for _ in 0..40 {
        w.step(&mut rig);
    }
    assert!(w.acked > acked, "the writers resumed after the heal");
    assert!(w.failed.is_empty(), "{:?}", w.failed);
    // Lift the cap and let everything finish.
    rig.p.max.store(0, Ordering::SeqCst);
    for _ in 0..20 {
        w.step(&mut rig);
    }
    while w.waiting() > 0 {
        let tags: Vec<Tag> = w.flights.iter().flatten().map(|f| f.tag).collect();
        for st in rig.r.wait(&tags) {
            assert!(st.0.is_ok());
        }
        w.flights.iter_mut().for_each(|s| {
            if let Some(f) = s.take() {
                let at = usize::try_from(f.off).expect("off");
                w.oracle[at..at + WRITE_BYTES].copy_from_slice(&f.data);
            }
        });
    }
    let dev = rig.r.read_all();
    assert!(dev == w.oracle, "the device equals the oracle");
    rig.end();
}

/// G2, the paced band: from 3/4 of `B_max` the writers are admitted at the
/// rate the last publications drained, within 20 %.
#[test]
fn bmax_paced_band_engine() {
    let mut rig = rig(100 << 20, 4);
    rig.p.drain.store(8 << 20, Ordering::SeqCst);
    rig.p.hold(Some(80 << 20));
    let mut w = Writers::new(4);
    let window = Duration::from_secs(4);
    let steps = u64::try_from(window.as_millis()).expect("ms");
    let mut written = 0u64;
    for step in 0..steps {
        w.step(&mut rig);
        rig.v.clock.advance(Duration::from_millis(1));
        if step % 100 == 99 {
            rig.r.engine.commit_now(false).expect("cut");
        }
        written = w.acked * WRITE_BYTES as u64;
    }
    // Collect what is still in flight so the engine ends clean.
    let want = (8 << 20) * window.as_secs();
    println!("paced: {written} bytes in {window:?}, drain rate gives {want}");
    assert!(w.failed.is_empty(), "{:?}", w.failed);
    assert!(
        written >= want * 8 / 10 && written <= want * 12 / 10,
        "{written} bytes against {want}"
    );
    assert_eq!(rig.status().level, PressureLevel::Paced);
    rig.p.hold(Some(0));
    rig.end();
}

/// G2: a FUA write is not stalled's exception (the stall is a promise), but
/// inside the paced band it goes through at once.
#[test]
fn stalled_fua_write_waits() {
    let mut rig = rig(100 << 20, 1);
    rig.p.drain.store(4 << 20, Ordering::SeqCst);
    // Paced: bulk writes use the bucket up and queue; the FUA one is admitted
    // at once.
    rig.p.hold(Some(80 << 20));
    let bulk: Vec<Tag> = (0..8u64)
        .map(|i| {
            rig.r.submit(
                0,
                IoOp::Write,
                false,
                i * WRITE_BYTES as u64,
                u32::try_from(WRITE_BYTES).expect("len"),
                &pattern(i, WRITE_BYTES),
            )
        })
        .collect();
    rig.turns(5);
    assert!(
        bulk.iter().any(|t| !rig.r.is_done(*t)),
        "the pace holds some bulk writes"
    );
    let fua = rig
        .r
        .submit(0, IoOp::Write, true, 4 << 20, 4096, &pattern(99, 4096));
    // Its flush group completes on a helper thread: `wait` is bounded, and the
    // clock has not moved, so the bulk writes still hold no tokens.
    let done = rig.r.wait(&[fua]);
    assert!(done[0].0.is_ok(), "paced: the FUA write goes through");
    assert!(
        bulk.iter().any(|t| !rig.r.is_done(*t)),
        "while the bulk writes wait"
    );
    // Stalled: it waits like any write.
    rig.p.hold(Some(100 << 20));
    rig.turns(3);
    let fua2 = rig
        .r
        .submit(0, IoOp::Write, true, 5 << 20, 4096, &pattern(98, 4096));
    rig.turns(10);
    assert!(!rig.r.is_done(fua2), "stalled: the FUA write waits");
    assert_eq!(rig.status().stall, Some(STALL_REASON));
    rig.p.hold(None);
    rig.p.max.store(0, Ordering::SeqCst);
    rig.turns(3);
    let mut all = bulk;
    all.push(fua2);
    let done = rig.r.wait(&all);
    assert!(done.iter().all(|(s, _)| s.is_ok()), "{done:?}");
    rig.end();
}

/// M-4: a journal ring that refuses thousands of times gives its reservations
/// back each time and nothing leaks into the admitted figure: the level never
/// moves, `B_max` is never reached and nothing hangs.
#[test]
fn ring_full_give_back_under_a_partition_leaks_nothing() {
    let bmax = 40 * rec();
    let mut rig = rig(bmax, 4);
    rig.p.partition();
    let before = rig.gate.journal_releases.load(Ordering::SeqCst);
    // Eight acknowledged writes first, so the figure is not zero.
    for i in 0..8u64 {
        let st = rig.r.write(
            usize::try_from(i % 4).expect("q"),
            i * WRITE_BYTES as u64,
            &pattern(i, WRITE_BYTES),
            false,
        );
        assert!(st.is_ok());
    }
    let admitted = 8 * rec();
    assert_eq!(rig.r.engine.admitted_bytes(), admitted);
    // Now the ring refuses: every queue parks a write and retries at each turn.
    rig.r.journal.set_nospace(true);
    let tags: Vec<Tag> = (0..4usize)
        .map(|q| {
            rig.r.submit(
                q,
                IoOp::Write,
                false,
                (8 + q as u64) * WRITE_BYTES as u64,
                u32::try_from(WRITE_BYTES).expect("len"),
                &pattern(100 + q as u64, WRITE_BYTES),
            )
        })
        .collect();
    for _ in 0..2000 {
        rig.turn();
        // Between turns nothing is held for a write the ring refused.
        assert_eq!(
            rig.r.engine.admitted_bytes(),
            admitted,
            "a give-back leaked"
        );
        assert_eq!(rig.status().unsynced_bytes, admitted);
        assert_eq!(rig.held(), rig.r.engine.journal_charged());
    }
    let gave_back = rig.gate.journal_releases.load(Ordering::SeqCst) - before;
    assert!(
        gave_back >= 4 * 1000,
        "the ring refused thousands of times: {gave_back}"
    );
    assert_eq!(rig.status().level, PressureLevel::Clear);
    assert!(tags.iter().all(|t| !rig.r.is_done(*t)), "still waiting");
    // The ring has room again: they finish, and the figure counts each once.
    rig.r.journal.set_nospace(false);
    rig.r.engine.commit_now(true).expect("cut");
    let done = rig.r.wait(&tags);
    assert!(done.iter().all(|(s, _)| s.is_ok()), "{done:?}");
    assert_eq!(rig.r.engine.admitted_bytes(), 12 * rec());
    assert_eq!(rig.status().unsynced_bytes, 12 * rec(), "partitioned");
    rig.end();
}

/// M-5: the time of a stall at `B_max` is not counted towards the ring
/// deadline: the ring is full when the bucket heals, and the writes, five
/// minutes old, wait for it on a fresh clock instead of failing `ENOSPC`.
#[test]
fn a_stall_is_not_counted_towards_the_ring_deadline() {
    let mut rig = rig(100 << 20, 1);
    rig.p.hold(Some(100 << 20));
    let t1 = rig
        .r
        .submit(0, IoOp::Write, false, 0, 4096, &pattern(1, 4096));
    let t2 = rig
        .r
        .submit(0, IoOp::Write, false, 4096, 4096, &pattern(2, 4096));
    rig.turns(5);
    assert!(!rig.r.is_done(t1) && !rig.r.is_done(t2), "stalled");
    // Five minutes: far above `full_timeout` and the ring's minimum wait.
    rig.v.clock.advance(Duration::from_secs(300));
    rig.turns(5);
    assert!(!rig.r.is_done(t1) && !rig.r.is_done(t2), "still stalled");
    // The bucket heals while the ring has no room.
    rig.r.journal.set_nospace(true);
    rig.p.hold(None);
    rig.p.max.store(0, Ordering::SeqCst);
    rig.turns(50);
    assert!(
        !rig.r.is_done(t1) && !rig.r.is_done(t2),
        "waiting for the ring on a fresh clock, not failed: {:?}",
        rig.r.engine.cut_stats()
    );
    // The ring has room after a cut: both complete.
    rig.r.journal.set_nospace(false);
    rig.r.engine.commit_now(true).expect("cut");
    let done = rig.r.wait(&[t1, t2]);
    assert!(done.iter().all(|(s, _)| s.is_ok()), "{done:?}");
    // The control: a ring wait that is really long still fails.
    rig.r.journal.set_nospace(true);
    let t3 = rig
        .r
        .submit(0, IoOp::Write, false, 8192, 4096, &pattern(3, 4096));
    rig.turns(10);
    assert!(!rig.r.is_done(t3));
    rig.v.clock.advance(Duration::from_secs(300));
    rig.turns(10);
    let (st, _) = rig.r.wait(&[t3]).remove(0);
    assert!(!st.is_ok(), "the ring deadline still applies: {st:?}");
    rig.end();
}

/// S-6: a discard parks in the stall like a write; the full volume and the
/// pace do not stop it.
#[test]
fn a_discard_waits_for_the_stall_and_for_nothing_else() {
    let mut rig = rig(100 << 20, 2);
    let w = rig.r.write(0, 0, &pattern(1, 8192), false);
    assert!(w.is_ok());
    rig.p.hold(Some(100 << 20));
    let holes_before = rig.gate.holes.load(Ordering::SeqCst);
    let t = rig.r.submit(1, IoOp::Discard, false, 0, 4096, &[]);
    let z = rig.r.submit(0, IoOp::WriteZeroes, false, 4096, 4096, &[]);
    rig.turns(10);
    assert!(
        !rig.r.is_done(t) && !rig.r.is_done(z),
        "the stall holds holes"
    );
    assert!(rig.gate.holes.load(Ordering::SeqCst) > holes_before);
    assert_eq!(rig.throttle().stalled_waiters, 2);
    rig.v.clock.advance(Duration::from_secs(300));
    rig.turns(5);
    assert!(!rig.r.is_done(t) && !rig.r.is_done(z), "no deadline");
    rig.p.hold(Some(80 << 20));
    rig.p.drain.store(4 << 20, Ordering::SeqCst);
    rig.turns(5);
    let done = rig.r.wait(&[t, z]);
    assert!(done.iter().all(|(s, _)| s.is_ok()), "{done:?}");
    assert_eq!(
        rig.gate.charges.load(Ordering::SeqCst),
        0,
        "holes go through the gate's reserve, not around it"
    );
    rig.end();
}

/// S-7: a write stalled at `B_max` when the lease is lost gets `EROFS`, its
/// waiter is cancelled and nothing stays charged: no hang.
#[test]
fn stalled_then_fenced_gets_erofs() {
    let mut rig = rig(100 << 20, 2);
    let waker = rig.r.engine.waker();
    rig.p.hold(Some(100 << 20));
    let t1 = rig
        .r
        .submit(0, IoOp::Write, false, 0, 4096, &pattern(1, 4096));
    let t2 = rig.r.submit(1, IoOp::Discard, false, 8192, 4096, &[]);
    rig.turns(5);
    assert!(!rig.r.is_done(t1) && !rig.r.is_done(t2), "stalled");
    assert_eq!(rig.throttle().stalled_waiters, 2);
    rig.a.set_fence(FenceState::Fenced);
    waker();
    let done = rig.r.wait(&[t1, t2]);
    assert!(
        done.iter().all(|(s, _)| s.errno() == Some(EROFS)),
        "{done:?}"
    );
    let snap = rig.gate.snapshot();
    assert_eq!(snap.by_kind[K.index()], 0, "nothing stays charged");
    assert_eq!(
        (snap.waiters, snap.throttle.stalled_waiters),
        (0, 0),
        "the gate holds no waiter of a request that failed"
    );
    assert_eq!(rig.r.engine.journal_charged(), 0);
    assert_eq!(rig.r.engine.admitted_bytes(), 0);
    let st = rig.r.write(0, 16384, &pattern(2, 4096), false);
    assert_eq!(st.errno(), Some(EROFS), "and new writes are refused");
    rig.end();
}

/// Review S-1: as above with no waker at all (a second engine on the same
/// authority after an abandon gets none): a queue stalled at `B_max` is on the
/// ring timer, so `Fenced` reaches it and it fails `EROFS` instead of hanging.
#[test]
fn stalled_then_fenced_gets_erofs_without_a_waker() {
    let mut rig = rig(100 << 20, 2);
    rig.p.hold(Some(100 << 20));
    let t1 = rig
        .r
        .submit(0, IoOp::Write, false, 0, 4096, &pattern(1, 4096));
    let t2 = rig.r.submit(1, IoOp::Discard, false, 8192, 4096, &[]);
    rig.turns(5);
    assert!(!rig.r.is_done(t1) && !rig.r.is_done(t2), "stalled");
    rig.a.set_fence(FenceState::Fenced);
    // No waker call: only the host's timers turn, and the ring timer must
    // have the stalled queues on its list (review S-1).
    assert_eq!(
        rig.r.engine.ring_timer_tick(),
        2,
        "both stalled queues are on the ring timer"
    );
    rig.turns(5);
    let done = rig.r.wait(&[t1, t2]);
    assert!(
        done.iter().all(|(s, _)| s.errno() == Some(EROFS)),
        "{done:?}"
    );
    rig.end();
}

/// Review S-2: under a slow bucket the level flaps at every P5: the gate
/// grants the front, the first append stalls it again, and the queue's read of
/// the level at its next turn says `Stalled` once more. The grant is the edge:
/// the requests queued behind the front are re-based there, so they wait on a
/// fresh clock for the journal ring instead of failing `ENOSPC` with an arrival
/// that is minutes old.
#[test]
fn a_flapping_stall_still_rebases_the_waits() {
    let mut rig = rig(100 << 20, 1);
    rig.p.hold(Some(100 << 20));
    let t1 = rig
        .r
        .submit(0, IoOp::Write, false, 0, 4096, &pattern(1, 4096));
    let t2 = rig
        .r
        .submit(0, IoOp::Write, false, 4096, 4096, &pattern(2, 4096));
    rig.turns(5);
    assert!(!rig.r.is_done(t1) && !rig.r.is_done(t2), "stalled");
    rig.v.clock.advance(Duration::from_secs(300));
    rig.turns(5);
    rig.r.journal.set_nospace(true);
    // One P5: the level drops, the gate's timer grants the front, and the
    // level is up again before the queue looks.
    rig.p.hold(None);
    rig.gate.tick();
    rig.p.hold(Some(100 << 20));
    rig.r.engine.ring_timer_tick();
    rig.r.pump();
    rig.r.pump();
    assert!(
        !rig.r.is_done(t1) && !rig.r.is_done(t2),
        "waiting for the ring on a fresh clock, not failed: {:?}",
        rig.r.engine.cut_stats()
    );
    // The bucket and the ring recover: both complete.
    rig.p.hold(None);
    rig.p.max.store(0, Ordering::SeqCst);
    rig.r.journal.set_nospace(false);
    rig.r.engine.commit_now(true).expect("cut");
    rig.turns(5);
    let done = rig.r.wait(&[t1, t2]);
    assert!(done.iter().all(|(s, _)| s.is_ok()), "{done:?}");
    rig.end();
}

/// M-6: a volume with a backend and no pressure source is not opened; the
/// source of one that has it is registered with the gate; a local volume
/// needs none.
#[test]
fn open_refuses_a_backend_without_a_pressure_source() {
    let build = |epoch: u64, with: bool| {
        let mut v = Vol::create(CS, CHUNKS, 1, JournalMode::Immediate);
        v.authority = Arc::new(FakeAuthority::new(epoch));
        v.pressure = with.then(|| Pub::new(1 << 20) as Arc<dyn SpacePressure>);
        let fs = Arc::new(ManualFs::new(1 << 40, 1 << 40));
        let gate =
            CountGate::new(LunixSpace::new(space_config(), fs, v.clock.clone()).expect("gate"));
        v.gate = Some(gate.clone());
        (v, gate)
    };
    let (v, gate) = build(1, false);
    match v.open() {
        Err((OpenError::BackendWithoutPressure { epoch }, _)) => assert_eq!(epoch.0, 1),
        Err((e, _)) => panic!("wrong refusal: {e}"),
        Ok(_) => panic!("opened a backend volume without a pressure source"),
    }
    assert_eq!(gate.sources.load(Ordering::SeqCst), 0, "nothing registered");
    let (v, gate) = build(1, true);
    let r = v.open().map_err(|e| e.0).expect("open with a source");
    assert_eq!(
        gate.sources.load(Ordering::SeqCst),
        1,
        "the source is registered with the gate"
    );
    drop(r.stop());
    let (v, gate) = build(0, false);
    let r = v
        .open()
        .map_err(|e| e.0)
        .expect("a local volume needs none");
    assert_eq!(gate.sources.load(Ordering::SeqCst), 0);
    let st = r.engine.async_status();
    assert_eq!(
        (st.unsynced_bytes, st.unsynced_max, st.level, st.stall),
        (0, 0, PressureLevel::Clear, None)
    );
    assert_eq!(st.fence, FenceState::Live);
    assert_eq!(
        (st.authority_tip, st.published_cut_seq, st.rpo_age_ms),
        (None, None, 0)
    );
    drop(r.stop());
}

/// The status: figures from the pressure view, the authority and the clock.
#[test]
fn the_async_status_reports_the_figures() {
    let mut rig = rig(8 << 20, 1);
    rig.p.partition();
    rig.p.drain.store(3 << 20, Ordering::SeqCst);
    assert!(rig.r.write(0, 0, &pattern(1, WRITE_BYTES), false).is_ok());
    let st = rig.status();
    assert_eq!(st.unsynced_bytes, rec());
    assert_eq!(st.unsynced_max, 8 << 20);
    assert_eq!(st.level, PressureLevel::Clear);
    assert_eq!((st.drain_rate, st.stall), (Some(3 << 20), None));
    assert_eq!(st.rpo_age_ms, 0, "nothing confirmed yet");
    // A cut, confirmed on the authority, then seven seconds.
    let (seq, cut) = match rig.r.engine.commit_now(true).expect("cut") {
        lunix_engine::CommitOutcome::Committed {
            commit_seq,
            cut_seq,
        } => (commit_seq, cut_seq),
        other => panic!("{other:?}"),
    };
    rig.p.heal();
    rig.a.set_published(Some(seq), Some(cut));
    rig.v.clock.advance(Duration::from_secs(7));
    let st = rig.status();
    assert_eq!(st.authority_tip, Some(seq));
    assert_eq!(st.published_cut_seq, Some(cut));
    assert!(
        (6_990..=7_000).contains(&st.rpo_age_ms),
        "the age of the newest confirmed commit: {}",
        st.rpo_age_ms
    );
    assert_eq!(st.unsynced_bytes, 0, "everything admitted is confirmed");
    assert_eq!(st.fence, FenceState::Live);
    // At the cap the status says why.
    rig.p.hold(Some(8 << 20));
    let st = rig.status();
    assert_eq!(
        (st.level, st.stall),
        (PressureLevel::Stalled, Some(STALL_REASON))
    );
    rig.end();
}

/// The link of a partitioned host: the drain waits out its bound on the
/// virtual clock and finds the bucket unreachable; a release is a failure of
/// the test.
struct PartitionedLink {
    clock: Arc<ManualClock>,
    calls: Mutex<Vec<String>>,
}

impl DetachLink for PartitionedLink {
    fn drain(&self, target: CommitSeq, bound: Duration) -> lunix_iface::Result<Drained> {
        lock(&self.calls).push(format!("drain {} within {bound:?}", target.0));
        self.clock.advance(bound);
        Ok(Drained::TimedOut)
    }

    fn release(&self) -> lunix_iface::Result<()> {
        lock(&self.calls).push("release".into());
        Ok(())
    }
}

/// S-7: a detach while the writers stall at `B_max` and the bucket is
/// partitioned ends within its bound with `LeftToExpire`, never a release:
/// the final FULL is cut (the stalled writes were never acknowledged and are
/// not in it), the lease is left alone, and a reopen holds every acknowledged
/// write.
#[test]
fn detach_while_stalled() {
    const BMAX: u64 = 4 << 20;
    let bound = Duration::from_secs(2);
    let mut rig = rig(BMAX, 4);
    rig.p.partition();
    let mut w = Writers::new(4);
    for round in 0..200u64 {
        w.step(&mut rig);
        rig.v.clock.advance(Duration::from_secs(1));
        if round % 8 == 7 {
            rig.r.engine.commit_now(false).expect("local cut");
        }
    }
    assert_eq!(w.waiting(), 4, "every queue is stalled at the cap");
    assert_eq!(rig.status().stall, Some(STALL_REASON));
    assert!(w.acked > 0, "writes were acknowledged before the stall");
    let acked = w.oracle.clone();
    let tip_before = rig.r.engine.tip().0;
    let link = PartitionedLink {
        clock: rig.v.clock.clone(),
        calls: Mutex::default(),
    };
    let started = rig.v.clock.monotonic();
    let out = rig
        .r
        .engine
        .detach_async(
            &link,
            DetachOptions {
                publish_bound: Some(bound),
            },
        )
        .expect("detach");
    let final_seq = rig.r.engine.tip().0;
    assert!(final_seq > tip_before, "the final FULL was cut");
    let st = rig.status();
    assert!(st.unsynced_bytes >= BMAX, "{st:?}");
    assert_eq!(
        out,
        DetachOutcome::LeftToExpire {
            final_seq,
            unpublished_bytes: st.unsynced_bytes,
            why: ExpireReason::TimedOut
        }
    );
    assert_eq!(
        *lock(&link.calls),
        vec![format!("drain {} within {bound:?}", final_seq.0)],
        "the lease is not released"
    );
    assert_eq!(
        rig.v.clock.monotonic() - started,
        bound,
        "the detach took its bound and no more"
    );
    // The stalled writes are neither acknowledged nor failed by the detach:
    // the device's shutdown ends them.
    assert_eq!(w.waiting(), 4);
    assert!(w.failed.is_empty(), "{:?}", w.failed);
    let Rig {
        mut v, r, a, gate, ..
    } = rig;
    v.absorb(r.stop(), 1);
    gate.g.shutdown();
    v.gate = None;
    a.set_epoch(2);
    let mut r2 = v.open().map_err(|e| e.0).expect("reopen");
    assert!(r2.read_all() == acked, "every acknowledged write, no other");
}

// ------------------------------------------------- the real publisher

/// G2 with the real `Publisher`, lease and bucket: a partition of the bucket
/// stalls the writers at `B_max` (plus at most one record per queue), none
/// fails, the stall says why; the heal publishes the local cuts, the
/// publisher's own unsynced figure falls, the writers go on, and in the end
/// the chain the bucket holds, imported, equals the oracle.
#[test]
fn bmax_throttle_with_the_real_publisher() {
    const BMAX: u64 = 4 << 20;
    let mut st = Stack::new(
        lunix_format::CryptoMode::Integrity,
        CS,
        CHUNKS,
        4,
        JournalMode::Immediate,
    );
    st.v.set_journal(MemJournalConfig {
        lanes: 4,
        file_bytes: lunix_testkit::journal::MIN_FILE_BYTES,
        max_files: 64,
        pool_depth: 64,
        mode: JournalMode::Immediate,
    });
    st.unsynced_max = BMAX;
    let fs = Arc::new(ManualFs::new(1 << 40, 1 << 40));
    let gate = LunixSpace::new(space_config(), fs, st.v.clock.clone()).expect("gate");
    st.gate = Some(gate.clone());
    let mut live = st.attach();
    let clock = st.v.clock.clone();
    live.wait_published(&clock, live.claimed_epoch);
    live.partition();
    let mut w = Writers::new(4);
    let mut max_unsynced = 0;
    let mut turn = {
        let gate = gate.clone();
        move |r: &mut Running| {
            gate.tick();
            r.engine.ring_timer_tick();
            r.pump();
        }
    };
    for round in 0..200u64 {
        w.step_on(&mut live.r, &mut turn);
        clock.advance(Duration::from_secs(1));
        if round % 8 == 7 {
            live.r.engine.commit_now(false).expect("local cut");
        }
        max_unsynced = max_unsynced.max(live.r.engine.async_status().unsynced_bytes);
    }
    println!(
        "max unsynced {max_unsynced} for B_max {BMAX} (record {})",
        rec()
    );
    assert!(w.failed.is_empty(), "parked, not failed: {:?}", w.failed);
    assert!(w.acked * rec() >= BMAX, "the writers got to the cap");
    assert_eq!(w.waiting(), 4, "every queue is stalled at the cap");
    assert!(
        max_unsynced >= BMAX && max_unsynced < BMAX + 4 * rec(),
        "B_max plus one record per queue: {max_unsynced}"
    );
    let status = live.r.engine.async_status();
    assert_eq!(status.level, PressureLevel::Stalled);
    assert_eq!(status.stall, Some(STALL_REASON));
    assert_eq!(status.unsynced_max, BMAX);
    assert_eq!(
        live.publisher.status().unsynced,
        status.unsynced_bytes,
        "the publisher and the engine report one figure"
    );
    let t = gate.snapshot().throttle;
    assert_eq!(
        (t.stalled_waiters, t.enospc, t.fulls, t.space_waiters),
        (4, 0, 0, 0),
        "a stall is not a full volume: {t:?}"
    );
    // The heal: a cut, the bucket confirms it, the gate's timer lets the
    // writers go.
    live.r.engine.commit_now(true).expect("cut");
    live.heal();
    let acked = w.acked;
    let start = std::time::Instant::now();
    while w.acked < acked + 8 {
        w.step_on(&mut live.r, &mut turn);
        if clock.sleepers() > 0 {
            clock.advance(Duration::from_secs(1));
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the stall never ended"
        );
    }
    assert!(w.failed.is_empty(), "{:?}", w.failed);
    // Stop the writers, finish what is in the air, publish the last cut.
    w.stopped = true;
    let start = std::time::Instant::now();
    while w.waiting() > 0 {
        w.step_on(&mut live.r, &mut turn);
        live.r.engine.commit_now(false).expect("cut");
        if clock.sleepers() > 0 {
            clock.advance(Duration::from_secs(1));
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "flights never ended"
        );
    }
    assert!(w.failed.is_empty(), "{:?}", w.failed);
    let last = live.cut();
    live.wait_published(&clock, last);
    assert_eq!(live.r.engine.async_status().unsynced_bytes, 0);
    assert!(
        live.r.read_all() == w.oracle,
        "the device equals the oracle"
    );
    st.crash(live, 2);
    gate.shutdown();
    let imp = st.import();
    assert_eq!(imp.verified.tip.seq, last);
    let mut r = imp.v.open().map_err(|e| e.0).expect("open the import");
    assert!(r.read_all() == w.oracle, "the bucket chain is the oracle");
}

// ------------------------------------------- detach with writers stalled

/// The real publisher's drain, then the host's loops run while the engine
/// waits: the gate's timer, the ring timer and the queues. After the drain the
/// unsynced figure has fallen, so the gate grants what it held at `B_max`, and
/// the queues act on the grants *before the detach decides to release*, which
/// is the window Fable M-1 (run B) describes.
struct StallLink<'a> {
    inner: PubLink<'a>,
    clock: &'a Arc<ManualClock>,
    gate: Arc<LunixSpace>,
    engine: &'a lunix_engine::Engine,
    queues: RefCell<(
        &'a mut Vec<Box<dyn lunix_iface::block::QueueHandler>>,
        &'a mut lunix_testkit::TestCompleter,
    )>,
}

impl DetachLink for StallLink<'_> {
    fn drain(&self, target: CommitSeq, bound: Duration) -> lunix_iface::Result<Drained> {
        let d = with_clock_kick(self.clock, || self.inner.drain(target, bound))?;
        for _ in 0..50 {
            self.gate.tick();
            self.engine.ring_timer_tick();
            let mut q = self.queues.borrow_mut();
            let (queues, done) = &mut *q;
            for h in queues.iter_mut() {
                h.poll(&mut **done);
            }
        }
        Ok(d)
    }

    fn release(&self) -> lunix_iface::Result<()> {
        self.inner.release()
    }
}

/// Fable M-1, run B: a detach while the writers are stalled at `B_max`, with
/// the bucket healing during the drain. The drain's own P5 drops the level and
/// the gate grants the stalled writes; they used to be journalled and
/// acknowledged after the final cut, and the detach released. Now the write
/// path is latched before the cut: the grants find it shut, the writes stay
/// unacknowledged, and the bucket chain, imported, equals what was
/// acknowledged before the detach (read back from the fault store).
#[test]
fn detach_with_stalled_writers_never_releases_a_missing_write() {
    const BMAX: u64 = 4 << 20;
    let mut st = Stack::new(
        lunix_format::CryptoMode::Integrity,
        CS,
        CHUNKS,
        4,
        JournalMode::Immediate,
    );
    st.v.set_journal(MemJournalConfig {
        lanes: 4,
        file_bytes: lunix_testkit::journal::MIN_FILE_BYTES,
        max_files: 64,
        pool_depth: 64,
        mode: JournalMode::Immediate,
    });
    st.unsynced_max = BMAX;
    let fs = Arc::new(ManualFs::new(1 << 40, 1 << 40));
    let gate = LunixSpace::new(space_config(), fs, st.v.clock.clone()).expect("gate");
    st.gate = Some(gate.clone());
    let mut live = st.attach();
    let clock = st.v.clock.clone();
    live.wait_published(&clock, live.claimed_epoch);
    live.partition();
    let mut w = Writers::new(4);
    let mut turn = {
        let gate = gate.clone();
        move |r: &mut Running| {
            gate.tick();
            r.engine.ring_timer_tick();
            r.pump();
        }
    };
    for round in 0..200u64 {
        w.step_on(&mut live.r, &mut turn);
        clock.advance(Duration::from_secs(1));
        if round % 8 == 7 {
            live.r.engine.commit_now(false).expect("local cut");
        }
    }
    assert_eq!(w.waiting(), 4, "every queue is stalled at the cap");
    let acked = w.acked;
    assert!(acked > 0, "writes were acknowledged before the stall");
    let oracle = w.oracle.clone();
    live.heal();
    let out = {
        let Running {
            engine,
            queues,
            done,
            ..
        } = &mut live.r;
        let engine: &lunix_engine::Engine = engine;
        let link = StallLink {
            inner: PubLink {
                publisher: &live.publisher,
                auth: &live.auth,
            },
            clock: &clock,
            gate: gate.clone(),
            engine,
            queues: RefCell::new((queues, done)),
        };
        engine
            .detach_async(
                &link,
                DetachOptions {
                    publish_bound: Some(Duration::from_secs(3600)),
                },
            )
            .expect("detach")
    };
    let DetachOutcome::Released { final_seq } = out else {
        panic!("not released: {out:?}");
    };
    // The writers' bookkeeping: whatever completed is collected here.
    w.stopped = true;
    for _ in 0..20 {
        w.step_on(&mut live.r, &mut turn);
    }
    assert_eq!(
        w.acked, acked,
        "no write was acknowledged after the final cut"
    );
    // None is journalled: each stalled write still waits, or (the lease is
    // released, so the host is read-only) failed; it never succeeded.
    assert_eq!(
        w.waiting() + w.failed.len(),
        4,
        "every stalled write waits or fails: {:?}",
        w.failed
    );
    st.crash(live, 2);
    gate.shutdown();
    let imp = st.import();
    assert_eq!(imp.verified.tip.seq, final_seq);
    let mut r = imp.v.open().map_err(|e| e.0).expect("open the import");
    assert!(
        r.read_all() == oracle,
        "the bucket chain holds every acknowledged write and no other"
    );
}
