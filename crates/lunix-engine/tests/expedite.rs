//! Milestone b2park: the space ladder's urgent pass is stepped (ADR-33 W8):
//! `GcControl::run_urgent` calls the collector in slices and releases the
//! coordinator between them, so a tick (and with it a cut, a forced FULL, a
//! discard, FLUSH or a detach) is not held for a whole mark.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use common::*;
use lunix_iface::gc::{
    Collector, GcBudget, GcControl, GcParams, GcPassSummary, GcProgress, GcState, GcStats,
    GcStatusSnapshot, GcView,
};
use lunix_iface::Result;
use lunix_testkit::JournalMode;

const CS: u32 = 16 << 10;

/// A collector whose `expedite` is never over until `finish` is set, and whose
/// every other call does nothing.
struct Stepper {
    calls: Arc<AtomicU64>,
    finish: Arc<AtomicBool>,
}

fn progress(done: bool) -> GcProgress {
    GcProgress {
        moved: Vec::new(),
        freed: 0,
        state: if done {
            GcState::Idle
        } else {
            GcState::Marking
        },
        done,
        cut_wanted: false,
    }
}

impl Collector for Stepper {
    fn step(&mut self, _v: &GcView<'_>, _b: GcBudget) -> Result<GcProgress> {
        Ok(progress(true))
    }
    fn urgent(&mut self, _v: &GcView<'_>, _w: u64) -> Result<GcProgress> {
        Ok(progress(true))
    }
    fn expedite(&mut self, _v: &GcView<'_>, _w: u64, _b: GcBudget) -> Result<GcProgress> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(progress(self.finish.load(Ordering::SeqCst)))
    }
    fn dry_run(&mut self, _v: &GcView<'_>) -> Result<GcPassSummary> {
        Ok(GcPassSummary::default())
    }
    fn stats(&self) -> GcStats {
        GcStats::default()
    }
    fn status(&self) -> GcStatusSnapshot {
        GcStatusSnapshot {
            state: (!self.finish.load(Ordering::SeqCst)).then_some(GcState::Marking),
            ..GcStatusSnapshot::default()
        }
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

/// While the collector's expedited pass is mid-way (it answers "not over" until
/// told), a tick of the engine completes: the coordinator is released between
/// the slices. A synchronous mark held it for the whole call.
#[test]
fn the_ladders_urgent_pass_releases_the_coordinator_between_slices() {
    let mut v = Vol::create(CS, 64, 1, JournalMode::Mixed(13));
    v.tweak = gc_on;
    let calls = Arc::new(AtomicU64::new(0));
    let finish = Arc::new(AtomicBool::new(false));
    *lock(&v.collector) = Some(Box::new(Stepper {
        calls: Arc::clone(&calls),
        finish: Arc::clone(&finish),
    }));
    let r = v.open().map_err(|e| e.0).expect("open");
    std::thread::scope(|sc| {
        let urgent = sc.spawn(|| GcControl::run_urgent(&r.engine, 1 << 20));
        let t0 = Instant::now();
        while calls.load(Ordering::SeqCst) < 3 {
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "the urgent pass made no slices"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let (tx, rx) = mpsc::channel();
        let engine = &r.engine;
        let tick = sc.spawn(move || {
            let ok = engine.tick().is_ok();
            let _ = tx.send(ok);
        });
        let ok = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the tick waited for the whole urgent pass");
        assert!(ok);
        assert!(
            calls.load(Ordering::SeqCst) >= 3,
            "the pass was still mid-way when the tick completed"
        );
        finish.store(true, Ordering::SeqCst);
        let freed = urgent.join().expect("thread").expect("urgent");
        assert_eq!(freed, 0);
        tick.join().expect("thread");
    });
}
