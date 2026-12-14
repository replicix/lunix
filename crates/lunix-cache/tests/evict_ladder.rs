//! The ladder and the trickle (M12 run D4): the watermarks drive a pass down
//! to LOW, `EvictCache` and `EvictSynced` run before `Compact` on the real
//! gate, an idle volume trickles by itself, and a volume that is not a cache
//! evicts nothing.

mod evict_common;
mod miss_common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use evict_common::*;
use lunix_cache::evict::marks::Marks;
use lunix_cache::evict::{
    CacheConfig, EvictCacheStep, EvictConfig, EvictGuard, EvictSyncedStep, Evictor, Evidence, Role,
};
use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::slab::{InsertOutcome, Origin};
use lunix_format::local::OnFull;
use lunix_format::{SegId, TimeMs};
use lunix_iface::clock::ManualClock;
use lunix_iface::space::{
    Freed, LadderStep, LadderStepKind, ReserveOutcome, SpaceGate, SpaceKind, Urgency, WaiterState,
};
use lunix_iface::store::SegmentStore;
use lunix_s3fault::OpKind;
use lunix_space::{LunixSpace, SimFs, SpaceConfig};
use lunix_testkit::space::{MemSpace, MemSpaceConfig};
use miss_common::real::{cells, Fixture};
use miss_common::tier::{wait_until, Opts};
use miss_common::{settings, MemDisk, EH, FH};

const CLEN: u32 = 100;
const PER_FILE: u64 = 6;

/// The guard of a test: allows, or not.
struct Gate(AtomicBool);

impl EvictGuard for Gate {
    fn check(&self) -> lunix_iface::Result<()> {
        if self.0.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(lunix_iface::Error::Refused { why: "test guard" })
        }
    }
}

struct Rig {
    b: EvictBed,
    c: Commits,
    _dir: tempfile::TempDir,
    e: u64,
    ovh: u32,
}

fn rig(f: &Fixture, space: Arc<dyn SpaceGate>) -> Rig {
    let ovh = f.mode.extent_ovh();
    let e = EH + u64::from(ovh) + u64::from(CLEN);
    let dir = scratch();
    let opts = Opts {
        slab_file_len: PER_FILE * e + FH,
        ..Opts::default()
    };
    let b = EvictBed::with(
        f,
        &dir.path().join("vol"),
        Arc::new(MemDisk::new()),
        opts,
        Some(space),
    );
    Rig {
        b,
        c: Commits::new(),
        _dir: dir,
        e,
        ovh,
    }
}

/// A fake gate whose limit is `files` slab files.
fn mem_gate(f: &Fixture, files: u64) -> Arc<dyn SpaceGate> {
    let e = EH + u64::from(f.mode.extent_ovh()) + u64::from(CLEN);
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    MemSpace::new(MemSpaceConfig::new(files * (PER_FILE * e + FH)), clock)
}

fn key(i: u32) -> Key {
    Key {
        kind: Kind::Data,
        seg: u64::from(1 + i / 6),
        off: (i % 6) * 4096,
        clen: CLEN,
    }
}

impl Rig {
    fn fill(&self, n: u32) {
        let slab = self.b.tier.slab().expect("slab");
        for i in 0..n {
            let k = key(i);
            let len = usize::try_from(k.payload_len(self.ovh).expect("len")).expect("len");
            assert_eq!(
                slab.insert_as(k, &vec![7u8; len], Origin::Demand),
                InsertOutcome::Stored,
                "entry {i}"
            );
        }
    }

    fn used(&self) -> u64 {
        self.b.space.snapshot().used()
    }

    fn evictor(&self, role: Role, interval: Duration) -> (Arc<Evictor>, Arc<Gate>) {
        self.evictor_over(role, interval, self.c.evidence(&self.b))
    }

    fn evictor_over(
        &self,
        role: Role,
        interval: Duration,
        evidence: Evidence,
    ) -> (Arc<Evictor>, Arc<Gate>) {
        let guard = Arc::new(Gate(AtomicBool::new(true)));
        let ev = Evictor::open(
            self.b.tier.clone(),
            self.b.space.clone(),
            guard.clone(),
            evidence,
            self.b.auth.clone(),
            self.b.clock.clone(),
            EvictConfig {
                role,
                trickle_interval: interval,
                cache: CacheConfig {
                    batch_bytes: PER_FILE * self.e,
                },
                segments: pass_cfg(),
            },
        )
        .expect("open the evictor");
        (ev, guard)
    }
}

/// The interval of a test that drives ticks by hand: the thread sleeps for
/// the whole test.
const SLEEPY: Duration = Duration::from_secs(3600);

#[test]
fn evict_to_low_watermark() {
    for f in cells() {
        let r = rig(&f, mem_gate(&f, 20));
        // 117 entries fill 19 files and a corner of the twentieth: above HIGH.
        r.fill(117);
        let marks = Marks::of(&r.b.space.snapshot());
        let before = r.used();
        assert!(marks.trickle_due(before), "{f:?}: {before} vs {marks:?}");
        let (ev, _g) = r.evictor(Role::Cache, SLEEPY);
        let Freed(got) = ev.trickle_tick().expect("tick");
        let after = r.used();
        assert_eq!(before - after, got, "{f:?}: the ledger agrees");
        assert!(
            after <= marks.low(),
            "{f:?}: {after} above LOW {}: {:?}",
            marks.low(),
            ev.stats()
        );
        // A pass stops at LOW, not far below it: within one file and a batch.
        let slack = 2 * (PER_FILE * r.e + FH);
        assert!(
            after + slack > marks.low(),
            "{f:?}: {after} is far below LOW"
        );
        assert!(
            ev.stats().trickle_slices > 1,
            "{f:?}: it looped while it freed"
        );
        // Hysteresis: below HIGH nothing more happens.
        assert_eq!(ev.trickle_tick().expect("tick"), Freed(0), "{f:?}");
        ev.shutdown();
    }
}

#[test]
fn the_urgent_step_frees_want_plus_one_batch_not_down_to_low() {
    let f = &cells()[0];
    let r = rig(f, mem_gate(f, 40));
    r.fill(235);
    let (ev, _g) = r.evictor(Role::Cache, SLEEPY);
    let marks = Marks::of(&r.b.space.snapshot());
    let before = r.used();
    let want = r.e;
    let mut step = EvictCacheStep::new(&ev);
    let Freed(got) = step.run(want, Urgency::Urgent).expect("step");
    assert!(got >= want, "{got}");
    // want + one batch (a file's worth), rounded up to a file: far less than
    // the way to LOW.
    let slack = PER_FILE * r.e + FH;
    assert!(
        got <= want + PER_FILE * r.e + slack,
        "{got} is too much for one write"
    );
    assert!(before - got > marks.low(), "it did not go down to LOW");
    ev.shutdown();
}

/// A step that logs its name, then runs `inner` (or frees nothing).
struct Logged {
    name: &'static str,
    log: Arc<Mutex<Vec<&'static str>>>,
    tx: mpsc::Sender<&'static str>,
    inner: Option<Box<dyn LadderStep>>,
}

impl LadderStep for Logged {
    fn run(&mut self, want: u64, urgency: Urgency) -> lunix_iface::Result<Freed> {
        self.log.lock().expect("log").push(self.name);
        let freed = match &mut self.inner {
            Some(s) => s.run(want, urgency)?,
            None => Freed(0),
        };
        self.tx.send(self.name).ok();
        Ok(freed)
    }
}

/// The real gate over a simulated file system of `limit` bytes: no band, no
/// timers, a manual clock.
fn real_gate(limit: u64) -> Arc<LunixSpace> {
    let mut c = SpaceConfig::new(settings(OnFull::Wait, None));
    c.segment_size = 0;
    c.background_timers = false;
    c.throttle.enabled = false;
    let fs = Arc::new(SimFs::new(limit, 0));
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    let g = LunixSpace::new(c, fs.clone(), clock).expect("gate");
    fs.attach(&g);
    g
}

fn register_logged(
    gate: &LunixSpace,
    ev: &Arc<Evictor>,
) -> (Arc<Mutex<Vec<&'static str>>>, mpsc::Receiver<&'static str>) {
    use lunix_iface::space::Ladder;
    let log = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let mk = |name, inner: Option<Box<dyn LadderStep>>| {
        Box::new(Logged {
            name,
            log: log.clone(),
            tx: tx.clone(),
            inner,
        })
    };
    gate.register(
        LadderStepKind::EvictCache,
        mk("evict_cache", Some(Box::new(EvictCacheStep::new(ev)))),
    );
    gate.register(
        LadderStepKind::EvictSynced,
        mk("evict_synced", Some(Box::new(EvictSyncedStep::new(ev)))),
    );
    gate.register(LadderStepKind::Compact, mk("compact", None));
    (log, rx)
}

#[test]
fn ladder_order_evict_before_compact() {
    let f = &cells()[0];
    let e = EH + u64::from(f.mode.extent_ovh()) + u64::from(CLEN);
    let file = PER_FILE * e + FH;

    // (1) Clean cache covers the write: EvictCache runs, nothing after it.
    let gate = real_gate(20 * file);
    let r = rig(f, gate.clone());
    r.fill(117);
    let (ev, _g) = r.evictor(Role::Cache, SLEEPY);
    let (log, rx) = register_logged(&gate, &ev);
    let w = match gate
        .reserve(SpaceKind::Segments, 2 * file, None)
        .expect("reserve")
    {
        ReserveOutcome::Parked(w) => w,
        other => panic!("the volume is full, the write parks: {other:?}"),
    };
    wait_until("the write is granted", || w.state() == WaiterState::Granted);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(30)).ok(),
        Some("evict_cache")
    );
    assert_eq!(
        *log.lock().expect("log"),
        ["evict_cache"],
        "Compact did not run"
    );
    ev.shutdown();
    gate.shutdown();

    // (2) Nothing to evict anywhere: both evict rungs run, in order, then
    // Compact.
    let gate = real_gate(20 * file);
    let r = rig(f, gate.clone());
    gate.charge(SpaceKind::Segments, 20 * file).expect("fill");
    let (ev, _g) = r.evictor(Role::Cache, SLEEPY);
    let (log, rx) = register_logged(&gate, &ev);
    let _parked = gate
        .reserve(SpaceKind::Segments, file, None)
        .expect("reserve");
    for want in ["evict_cache", "evict_synced", "compact"] {
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).ok(), Some(want));
    }
    assert_eq!(
        log.lock().expect("log")[..3],
        ["evict_cache", "evict_synced", "compact"]
    );
    ev.shutdown();
    gate.shutdown();
}

#[test]
fn evict_trickle_idle() {
    // No write is parked and no ladder step runs: the evictor's own thread
    // brings an over-full cache down to LOW.
    let f = &cells()[0];
    let r = rig(f, mem_gate(f, 20));
    r.fill(117);
    let marks = Marks::of(&r.b.space.snapshot());
    assert!(marks.trickle_due(r.used()));
    let (ev, _g) = r.evictor(Role::Cache, Duration::from_millis(5));
    wait_until("the trickle brings the cache to LOW", || {
        r.used() <= marks.low()
    });
    let st = ev.stats();
    assert!(st.trickle_freed > 0, "{st:?}");
    assert_eq!(st.cache_steps + st.synced_steps, 0, "no ladder step ran");
    // It is owned and cancellable: shutdown joins it, and a wake after it
    // (arming the role wakes the trickle) produces no tick.
    ev.shutdown();
    let ticks = ev.stats().trickle_ticks;
    ev.set_role(Role::Store);
    ev.set_role(Role::Cache);
    for _ in 0..1000 {
        std::thread::yield_now();
    }
    assert_eq!(ev.stats().trickle_ticks, ticks, "the thread is gone");
}

#[test]
fn the_trickle_gives_way_to_a_parked_write() {
    let f = &cells()[0];
    let gate =
        real_gate(20 * (PER_FILE * (EH + u64::from(f.mode.extent_ovh()) + u64::from(CLEN)) + FH));
    let r = rig(f, gate.clone());
    r.fill(117);
    gate.charge(SpaceKind::Segments, r.e * 6).expect("fill");
    let (ev, _g) = r.evictor(Role::Cache, SLEEPY);
    // A parked reservation (no steps registered: it stays parked).
    let _w = gate
        .reserve(SpaceKind::Segments, 1 << 40, None)
        .expect("reserve");
    assert!(gate.snapshot().throttle.space_waiters > 0);
    assert_eq!(ev.trickle_tick().expect("tick"), Freed(0));
    assert_eq!(ev.stats().trickle_waiter_skips, 1);
    ev.shutdown();
    gate.shutdown();
}

#[test]
fn evict_role_store_never() {
    // The Role half of local_only_never_evicts: a backend, published
    // segments, a full cache, and no eviction under Role::Store, an unknown
    // role included. Then Cache arms it.
    for f in cells() {
        let r = rig(&f, mem_gate(&f, 20));
        r.fill(117);
        let segs: Vec<SegId> = (1..=3)
            .map(|i| {
                let s = r.b.seal(&f, i, 2);
                r.b.upload(s);
                s
            })
            .collect();
        let heads = r.b.count(OpKind::Head);
        let writes = r.b.tier.inventory().expect("inventory").stats().writes;
        let used = r.used();
        let (ev, _g) = r.evictor(Role::from_name("no-such-role"), SLEEPY);
        assert_eq!(ev.role(), Role::Store, "{f:?}: unknown is Store");
        let mut cache = EvictCacheStep::new(&ev);
        let mut synced = EvictSyncedStep::new(&ev);
        for u in [Urgency::Urgent, Urgency::Normal] {
            assert_eq!(cache.run(u64::MAX, u).expect("step"), Freed(0), "{f:?}");
            assert_eq!(synced.run(u64::MAX, u).expect("step"), Freed(0), "{f:?}");
        }
        assert_eq!(ev.trickle_tick().expect("tick"), Freed(0), "{f:?}");
        assert_eq!(r.used(), used, "{f:?}: nothing was freed");
        assert_eq!(r.b.count(OpKind::Head), heads, "{f:?}: no request");
        assert_eq!(
            r.b.tier.inventory().expect("inventory").stats().writes,
            writes,
            "{f:?}: no record"
        );
        assert!(segs.iter().all(|s| r.b.is_local(*s)), "{f:?}: no unlink");
        // The four step calls count; the idle tick of a Store volume does not
        // (it would count at 1 Hz forever).
        assert_eq!(ev.stats().refused_role, 4, "{f:?}");
        // set_role is idempotent and arms the evictor.
        ev.set_role(Role::Cache);
        ev.set_role(Role::Cache);
        // Arming also wakes the trickle, which may hold the pass at the very
        // moment the step runs (the step then frees nothing and says so), so
        // the test waits for the first of the two to free something.
        let step = std::cell::RefCell::new(cache);
        wait_until("an armed evictor evicts", || {
            let _ = step.borrow_mut().run(r.e, Urgency::Urgent).expect("step");
            r.used() < used
        });
        ev.shutdown();
    }
}

#[test]
fn the_guard_stops_the_steps_and_the_tick() {
    let f = &cells()[0];
    let r = rig(f, mem_gate(f, 20));
    r.fill(117);
    let (ev, guard) = r.evictor(Role::Cache, SLEEPY);
    guard.0.store(false, Ordering::SeqCst);
    let mut step = EvictCacheStep::new(&ev);
    assert_eq!(step.run(u64::MAX, Urgency::Urgent).expect("step"), Freed(0));
    assert_eq!(ev.trickle_tick().expect("tick"), Freed(0));
    assert_eq!(ev.stats().refused_guard, 2);
    guard.0.store(true, Ordering::SeqCst);
    assert!(step.run(r.e, Urgency::Urgent).expect("step").0 > 0);
    ev.shutdown();
}

/// A commit store whose first `list()` reports that it was entered and then
/// waits to be released: it parks a pass inside its pin read, which the pass
/// reaches with the pass mutex held.
struct Parking {
    inner: lunix_testkit::MemStore,
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl lunix_iface::store::CommitStore for Parking {
    fn put(&self, seq: lunix_format::CommitSeq, o: &[u8]) -> lunix_iface::Result<()> {
        self.inner.put(seq, o)
    }
    fn get(&self, seq: lunix_format::CommitSeq) -> lunix_iface::Result<Vec<u8>> {
        self.inner.get(seq)
    }
    fn list(&self) -> lunix_iface::Result<Vec<lunix_iface::store::CommitInfo>> {
        let first = self.entered.lock().expect("entered").take();
        if let Some(tx) = first {
            tx.send(()).ok();
            self.release.lock().expect("release").recv().ok();
        }
        lunix_iface::store::CommitStore::list(&self.inner)
    }
    fn tip(&self) -> lunix_iface::Result<Option<lunix_format::CommitSeq>> {
        self.inner.tip()
    }
    fn delete(
        &self,
        seq: lunix_format::CommitSeq,
        floor: lunix_format::CommitSeq,
    ) -> lunix_iface::Result<u64> {
        lunix_iface::store::CommitStore::delete(&self.inner, seq, floor)
    }
    fn set_aside(&self, seq: lunix_format::CommitSeq) -> lunix_iface::Result<()> {
        self.inner.set_aside(seq)
    }
}

#[test]
fn a_ladder_step_never_waits_for_a_trickle_pass() {
    // Fable M4: a trickle slice sits inside the segment pass (here: parked in
    // its pin read, the pass mutex held). Both ladder steps return Freed(0)
    // at once; they do not queue behind it.
    let f = &cells()[0];
    let tiny = MemSpace::new(
        MemSpaceConfig::new(1 << 10),
        Arc::new(ManualClock::new(TimeMs(0))),
    );
    let r = rig(f, tiny);
    for i in 1..=3 {
        let s = r.b.seal(f, i, 2);
        r.b.upload(s);
    }
    let (etx, erx) = mpsc::channel();
    let (rtx, rrx) = mpsc::channel();
    let parking = Arc::new(Parking {
        inner: r.c.store.clone(),
        entered: Mutex::new(Some(etx)),
        release: Mutex::new(rrx),
    });
    let evidence = Evidence::new(
        r.b.tier.clone(),
        r.b.auth.clone(),
        Arc::new(r.c.store.clone()),
        parking,
        Arc::new(r.c.codec),
    );
    let (ev, _g) = r.evictor_over(Role::Cache, SLEEPY, evidence);
    std::thread::scope(|sc| {
        let tick = sc.spawn(|| ev.trickle_tick());
        erx.recv_timeout(Duration::from_secs(30))
            .expect("the trickle pass is inside its pin read");
        let (tx, rx) = mpsc::channel();
        let steps = sc.spawn({
            let ev = ev.clone();
            move || {
                let a = EvictCacheStep::new(&ev).run(1, Urgency::Urgent);
                let b = EvictSyncedStep::new(&ev).run(1, Urgency::Urgent);
                tx.send((a.ok(), b.ok())).ok();
            }
        });
        let got = rx.recv_timeout(Duration::from_secs(10));
        // Release the parked pass first: a failing run must not hang the scope.
        rtx.send(()).ok();
        assert_eq!(
            got.ok(),
            Some((Some(Freed(0)), Some(Freed(0)))),
            "a ladder step waited for the trickle pass"
        );
        steps.join().expect("steps");
        assert!(tick.join().expect("tick").is_ok());
    });
    assert_eq!(ev.stats().pass_busy, 2);
    ev.shutdown();
}

/// The real gate with the paced band on: 20 % of the limit is the soft mark.
fn banded_gate(limit: u64) -> Arc<LunixSpace> {
    let mut c = SpaceConfig::new(settings(OnFull::Wait, None));
    c.segment_size = 0;
    c.background_timers = false;
    c.throttle.enabled = true;
    c.throttle.soft_percent = 20;
    c.throttle.soft_min = 0;
    // One byte a second: any write in the band waits for tokens.
    c.throttle.mid_rate = 1;
    c.throttle.min_rate = 1;
    let fs = Arc::new(SimFs::new(limit, 0));
    let clock = Arc::new(ManualClock::new(TimeMs(0)));
    let g = LunixSpace::new(c, fs.clone(), clock).expect("gate");
    fs.attach(&g);
    g
}

#[test]
fn the_trickle_works_under_paced_writes() {
    // Opus M1: between `limit - soft` and the limit a write is paced, which
    // parks it, but it needs no room and the ladder is not kicked for it. The
    // trickle is the only thing that evicts there, so it must not give way.
    let f = &cells()[0];
    // 100 MiB, soft mark 20 MiB: the band starts at 80 MiB used.
    let gate = banded_gate(100 << 20);
    let r = rig(f, gate.clone());
    r.fill(95);
    let cache = r.used();
    // 90 MiB of segments puts the volume in the band, above HIGH.
    gate.charge(SpaceKind::Segments, 90 << 20).expect("charge");
    let snap = gate.snapshot();
    let marks = Marks::of(&snap);
    assert!(snap.used() > marks.ceiling(), "the volume is in the band");
    // A write larger than the bucket's burst, at one byte a second.
    let w = match gate
        .reserve(SpaceKind::Segments, 2 << 20, None)
        .expect("reserve")
    {
        ReserveOutcome::Paced(w) => w,
        other => panic!("the write is paced: {other:?}"),
    };
    assert_eq!(w.state(), WaiterState::Pending);
    let snap = gate.snapshot();
    assert!(
        snap.waiters > 0 && snap.throttle.space_waiters == 0,
        "{snap:?}"
    );
    let (ev, _g) = r.evictor(Role::Cache, SLEEPY);
    let Freed(got) = ev.trickle_tick().expect("tick");
    assert!(got > 0, "the trickle gave way to a paced write");
    assert!(got <= cache, "{got} of {cache}");
    assert_eq!(ev.stats().trickle_waiter_skips, 0);
    ev.shutdown();
    gate.shutdown();
}

#[test]
fn the_gate_and_the_evictor_do_not_keep_each_other_alive() {
    // Opus S1: the gate owns the registered steps. If the steps held the
    // evictor strongly the evictor (which holds the gate) would never drop
    // without `LunixSpace::shutdown`, and its trickle thread would live on.
    use lunix_iface::space::Ladder;
    let f = &cells()[0];
    let gate =
        real_gate(20 * (PER_FILE * (EH + u64::from(f.mode.extent_ovh()) + u64::from(CLEN)) + FH));
    let r = rig(f, gate.clone());
    let (ev, guard) = r.evictor(Role::Cache, Duration::from_millis(5));
    ev.register(&*gate as &dyn Ladder);
    let weak = Arc::downgrade(&ev);
    drop(ev);
    drop(guard);
    // The trickle thread may hold it for the length of one tick.
    wait_until("the registered steps own the evictor", || {
        weak.strong_count() == 0
    });
    // The gate is still up and its steps are dead letters.
    let _w = gate
        .reserve(SpaceKind::Segments, 1 << 40, None)
        .expect("reserve");
    gate.shutdown();
}

#[test]
fn a_deleted_segment_leaves_the_cache_policy() {
    // Opus S2: segment ids are never reused, so the slab entries of a deleted
    // segment would sit in the policy for good, and no pass would pop them
    // while there is no pressure.
    let f = &cells()[0];
    let r = rig(f, mem_gate(f, 5000));
    let gone = r.b.seal(f, 1, 2);
    let kept = r.b.seal(f, 2, 2);
    let slab = r.b.tier.slab().expect("slab");
    for (seg, n) in [(gone, 6u32), (kept, 5)] {
        for i in 0..n {
            let k = Key {
                kind: Kind::Data,
                seg: seg.raw(),
                off: i * 4096,
                clen: CLEN,
            };
            let len = usize::try_from(k.payload_len(r.ovh).expect("len")).expect("len");
            assert_eq!(
                slab.insert_as(k, &vec![7u8; len], Origin::Demand),
                InsertOutcome::Stored
            );
        }
    }
    let (ev, _g) = r.evictor(Role::Cache, SLEEPY);
    assert_eq!(ev.cache_tracked(), 11);
    r.b.tier.delete(gone).expect("GC deletes the segment");
    assert_eq!(slab.stats().entries, 5);
    assert_eq!(ev.cache_tracked(), 5, "its keys left the policy at once");
    ev.shutdown();
}

#[test]
fn dropping_the_evictor_never_waits_for_the_trickle() {
    // Opus R-S1: a last owner can be a thread inside a feed callback that
    // holds a tier lock the trickle waits for, so `Drop` must not join. Here
    // the trickle itself is parked in its pin read (its own tick, interval
    // 5 ms) when the test drops every handle from another thread: the drop
    // returns at once, and when the pass is released the thread ends on its
    // own and the evictor is gone.
    let f = &cells()[0];
    let tiny = MemSpace::new(
        MemSpaceConfig::new(1 << 10),
        Arc::new(ManualClock::new(TimeMs(0))),
    );
    let r = rig(f, tiny);
    for i in 1..=3 {
        let s = r.b.seal(f, i, 2);
        r.b.upload(s);
    }
    let (etx, erx) = mpsc::channel();
    let (rtx, rrx) = mpsc::channel();
    let parking = Arc::new(Parking {
        inner: r.c.store.clone(),
        entered: Mutex::new(Some(etx)),
        release: Mutex::new(rrx),
    });
    let evidence = Evidence::new(
        r.b.tier.clone(),
        r.b.auth.clone(),
        Arc::new(r.c.store.clone()),
        parking,
        Arc::new(r.c.codec),
    );
    let (ev, guard) = r.evictor_over(Role::Cache, Duration::from_millis(5), evidence);
    let weak = Arc::downgrade(&ev);
    erx.recv_timeout(Duration::from_secs(30))
        .expect("the trickle's own tick is parked in its pin read");
    let (tx, rx) = mpsc::channel();
    let dropper = std::thread::spawn(move || {
        drop(ev);
        drop(guard);
        tx.send(()).ok();
    });
    let returned = rx.recv_timeout(Duration::from_secs(10));
    // Release first: a failing run must not hang the test.
    rtx.send(()).ok();
    assert!(
        returned.is_ok(),
        "dropping the evictor waited for the trickle"
    );
    dropper.join().expect("dropper");
    wait_until("the evictor is gone", || weak.strong_count() == 0);
}

/// A guard that says yes to its first `n` asks and no to every one after.
struct Allow(AtomicUsize);

impl EvictGuard for Allow {
    fn check(&self) -> lunix_iface::Result<()> {
        let yes = self
            .0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if yes {
            Ok(())
        } else {
            Err(lunix_iface::Error::Refused { why: "test guard" })
        }
    }
}

impl Rig {
    fn evictor_allowing(&self, n: usize) -> Arc<Evictor> {
        Evictor::open(
            self.b.tier.clone(),
            self.b.space.clone(),
            Arc::new(Allow(AtomicUsize::new(n))),
            self.c.evidence(&self.b),
            self.b.auth.clone(),
            self.b.clock.clone(),
            EvictConfig {
                role: Role::Cache,
                trickle_interval: SLEEPY,
                cache: CacheConfig {
                    batch_bytes: PER_FILE * self.e,
                },
                segments: pass_cfg(),
            },
        )
        .expect("open the evictor")
    }

    fn entries(&self) -> u64 {
        self.b.tier.slab().expect("slab").stats().entries
    }
}

/// Fable m16g S2: the cache step's own permit. The guard is fine at the start
/// of the step and bad from then on: no slab file is deleted and no entry
/// leaves the index. (Mutation: `&|| true` in `Evictor::cache_step`.)
#[test]
fn the_cache_step_asks_the_guard_again_before_it_frees() {
    let f = &cells()[0];
    let r = rig(f, mem_gate(f, 40));
    r.fill(235);
    let (used, entries) = (r.used(), r.entries());
    assert_eq!(entries, 235);
    let ev = r.evictor_allowing(1);
    let mut step = EvictCacheStep::new(&ev);
    assert_eq!(step.run(u64::MAX, Urgency::Urgent).expect("step"), Freed(0));
    assert_eq!(r.used(), used, "no slab file was deleted");
    assert_eq!(r.entries(), entries, "the index is whole");
    assert_eq!(ev.stats().refused_guard, 1, "one refusal, after the start");
    ev.shutdown();
    // Control: a guard that stays good frees.
    let r = rig(f, mem_gate(f, 40));
    r.fill(235);
    let ev = r.evictor_allowing(usize::MAX);
    let mut step = EvictCacheStep::new(&ev);
    assert!(step.run(r.e, Urgency::Urgent).expect("step").0 > 0);
    assert_eq!(ev.stats().refused_guard, 0);
    ev.shutdown();
}

/// Fable m16g S2: the trickle slice's two calls. The guard is good for the
/// start of the slice only: the slab pass and the segment pass both ask again
/// and find it bad; neither a slab file nor a published segment is touched.
/// (The segment pass's preparation writes sidecars before its permit refuses;
/// they are not an unlink and are not compared.) Mutations: `&|| true` at the
/// cache call, `&|| true` at the segments call of `trickle_until`.
#[test]
fn the_trickle_slice_asks_the_guard_again_in_both_passes() {
    let f = &cells()[0];
    let setup = || {
        let r = rig(f, mem_gate(f, 40));
        r.fill(235);
        let segs: Vec<SegId> = (1..=3)
            .map(|i| {
                let s = r.b.seal(f, i, 2);
                r.b.upload(s);
                s
            })
            .collect();
        assert!(
            Marks::of(&r.b.space.snapshot()).trickle_due(r.used()),
            "the fixture is above HIGH"
        );
        (r, segs)
    };
    let (r, segs) = setup();
    let files = r.b.tier.slab().expect("slab").stats().file_bytes;
    let entries = r.entries();
    let ev = r.evictor_allowing(1);
    assert_eq!(ev.trickle_tick().expect("tick"), Freed(0));
    assert_eq!(
        r.b.tier.slab().expect("slab").stats().file_bytes,
        files,
        "no slab file was deleted"
    );
    assert_eq!(r.entries(), entries, "the index is whole");
    assert!(
        segs.iter().all(|s| r.b.is_local(*s)),
        "no published segment was unlinked"
    );
    assert!(ev.stats().refused_guard >= 1);
    assert_eq!(ev.stats().trickle_slices, 1);
    ev.shutdown();
    // Control: with a good guard the same tick frees.
    let (r, _segs) = setup();
    let ev = r.evictor_allowing(usize::MAX);
    assert!(ev.trickle_tick().expect("tick").0 > 0);
    ev.shutdown();
}
