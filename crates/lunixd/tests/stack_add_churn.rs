//! M16 run K, `add_with_churn_gc_holds_objects` (M9 S-10, F-E1; carry 24): the
//! M9 test of `lunix-sync/tests/backendadd_churn.rs` again, with the live set
//! of the daemon's production `LiveSetSource` (`StackLiveSet`) over the real
//! stack, run through `VolumeStack::run_add`.
//!
//! A volume with a history (one FULL that writes every chunk, then FULLs that
//! rewrite the first four chunks) gets a backend while the real collector runs
//! on it: between the copy rounds the volume rewrites the same chunks, cuts and
//! lets the grace pass, so the retained roots move on and the collector would
//! free what the copy has not uploaded yet were it not for the copy's holds.
//! The add must end without a missing object; the figure of the bytes the
//! holds kept (`AddStatus::peak_held_bytes`) is printed (`--nocapture`) and
//! must be above zero; once the holds are gone the collector frees what the
//! window kept. The volume is then released and a second host reads every byte
//! from the bucket: the chunks that only the old FULL names (live through the
//! tip's map, outside the retained roots' own segments) are there only if the
//! production live set named them.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_add_churn -- --nocapture
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_engine::EngineConfig;
use lunix_format::CryptoMode;
use lunix_gc::GcConfig;
use lunix_iface::clock::{Clock, ManualClock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_iface::store::SegmentStore;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::stack::{AddCtl, AddRequest, AddStep, LeaseMode, StackLiveSet, VolumeStack};
use lunixd::testsupport::{
    close, payload, AssumeAuthority, Driver, HostId, Scratch, TestBucket, VolumeBuilder,
};
use wire_k::{attach, detach_release, import, wait_index_complete, URL};

const CS: u32 = 16 << 10;
const CS64: u64 = CS as u64;
const SIZE: u64 = 4 << 20;
const GRACE: Duration = Duration::from_secs(10);
/// Chunks the first FULL writes: only it names their segments once the
/// retained roots have moved on.
const BASE_CHUNKS: u64 = 64;
/// The chunks every later FULL rewrites.
const CHURNED: u64 = 4;

/// Runs `f` on this thread while a scoped thread moves `clock` every few
/// milliseconds until `f` returned (bounded): the renewer and the publisher of
/// a lease on a manual clock sleep on it. (The volume's driver never leaves the
/// thread that built it.)
fn with_clock<R>(clock: &ManualClock, what: &str, f: impl FnOnce() -> R) -> R {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let t0 = Instant::now();
            while !done.load(Ordering::SeqCst) {
                clock.advance(Duration::from_millis(500));
                std::thread::sleep(Duration::from_millis(2));
                assert!(
                    t0.elapsed() < Duration::from_secs(180),
                    "{what} did not finish"
                );
            }
        });
        let r = f();
        done.store(true, Ordering::SeqCst);
        r
    })
}

/// The device as the oracle knows it, and the volume's writer.
struct Vol<'a> {
    stack: &'a VolumeStack,
    clock: &'a ManualClock,
    d: RefCell<Driver>,
    oracle: RefCell<Vec<u8>>,
    n: Cell<u64>,
    /// A thread moves the clock (inside `with_clock`): the grace is waited
    /// for. Otherwise the churn moves it itself.
    pumped: Cell<bool>,
}

impl Vol<'_> {
    fn write(&self, chunk: u64, tag: u64) {
        let data = payload(tag, CS as usize);
        let st = self.d.borrow_mut().write(0, chunk * CS64, &data, false);
        assert!(st.is_ok(), "write {chunk}: {st:?}");
        let at = usize::try_from(chunk * CS64).expect("offset");
        self.oracle.borrow_mut()[at..at + data.len()].copy_from_slice(&data);
    }

    /// The base history: every chunk once, then a FULL.
    fn base(&self) {
        for c in 0..BASE_CHUNKS {
            self.write(c, 100 + c);
        }
        self.stack.engine.commit_now(true).expect("the base cut");
    }

    /// One churn: the first chunks rewritten, a FULL, a grace later one
    /// collector step.
    fn churn(&self) {
        let n = self.n.get() + 1;
        self.n.set(n);
        for c in 0..CHURNED {
            self.write(c, 10_000 * n + c);
        }
        self.stack.engine.commit_now(true).expect("a cut");
        if self.pumped.get() {
            let t0 = self.clock.monotonic();
            while self.clock.monotonic() < t0 + GRACE + Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(1));
            }
        } else {
            self.clock.advance(GRACE + Duration::from_secs(1));
        }
        self.stack.engine.tick().expect("tick");
    }
}

fn segments(stack: &VolumeStack) -> BTreeSet<u64> {
    SegmentStore::list(&stack.store)
        .expect("list")
        .iter()
        .map(|s| s.seg.raw())
        .collect()
}

fn churn_case(mode: CryptoMode) {
    let scratch = Scratch::new("k-churn");
    let bucket = TestBucket::new();
    let capped = |h: HostId| {
        bucket
            .host(h)
            .with_config(|c| c.call_cap = Duration::from_secs(1))
    };
    let (host_a, host_b) = (capped(HostId(0)), capped(HostId(1)));
    let system: Arc<dyn Clock> = Arc::new(SystemClock);
    let manual = Arc::new(ManualClock::new(system.now()));
    let clock: Arc<dyn Clock> = manual.clone();

    let mut b = VolumeBuilder::new(scratch.path().join("a"))
        .manual()
        .mode(mode)
        .chunk_size(CS)
        .size_bytes(SIZE)
        .small_journal(4);
    b.json = Some(Box::new(|j| j.retain_last = 2));
    let tuned = b.engine.clone();
    b.engine = Some(Arc::new(move |c: &mut EngineConfig| {
        if let Some(t) = &tuned {
            t(c);
        }
        if let Some(p) = &mut c.gc_params {
            p.read_timeout = Duration::ZERO;
            p.grace = GRACE;
        }
    }));
    let tv = b.create().expect("the volume");
    let stack = tv
        .open_with(|p| {
            p.clock = Some(Arc::clone(&clock));
            p.gc = Some(GcConfig {
                pass_interval: Duration::from_secs(1),
                ..GcConfig::default()
            });
        })
        .expect("open");
    let vol = Vol {
        stack: &stack,
        clock: &manual,
        d: RefCell::new(Driver::new(&stack).expect("driver")),
        oracle: RefCell::new(vec![0; usize::try_from(SIZE).expect("size")]),
        n: Cell::new(0),
        pumped: Cell::new(false),
    };
    vol.base();
    for _ in 0..2 {
        vol.churn();
    }
    let seen = RefCell::new(segments(&stack));

    let lease = host_a
        .lease_deps(
            "main",
            URL,
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    let mut cfg = AddConfig::new("main", URL, 1 << 20);
    cfg.ack_plain = mode == CryptoMode::Plain;
    // Keep the rounds going: each uploads more than a byte, so the copy runs
    // its rounds with the churn between them.
    cfg.barrier_bytes = 1;
    let req = AddRequest::new(
        cfg,
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    let rounds = AtomicU32::new(0);
    let step = |s: AddStep| {
        if s == AddStep::Copy && rounds.fetch_add(1, Ordering::SeqCst) < 6 {
            for _ in 0..2 {
                vol.churn();
            }
            seen.borrow_mut().extend(segments(&stack));
        }
    };
    let ctl = AddCtl {
        cancel: &|| false,
        step: &step,
    };
    vol.pumped.set(true);
    let slot = with_clock(&manual, "the add under churn", || {
        stack.run_add_with(req, &ctl)
    })
    .unwrap_or_else(|e| panic!("{mode:?}: the add failed under churn: {e}"));
    let status = stack
        .add
        .with_finished(|f| f.status)
        .expect("the add finished");
    eprintln!(
        "{mode:?}: add under churn: config slot {slot:?}, {} copy rounds, peak held bytes {}",
        status.copy_rounds, status.peak_held_bytes
    );
    assert!(
        status.copy_rounds >= 2,
        "{mode:?}: churn between rounds: {}",
        status.copy_rounds
    );
    assert!(
        status.peak_held_bytes > 0,
        "{mode:?}: the holds kept nothing alive: the churn never moved the roots under the copy"
    );

    // The holds went with the add: the collector now frees what they kept.
    let kept = seen.borrow().clone();
    let freed = with_clock(&manual, "the collector after the add", || {
        for _ in 0..40 {
            vol.churn();
            let here = segments(&stack);
            if kept.iter().any(|s| !here.contains(s)) {
                return true;
            }
        }
        false
    });
    assert!(
        freed,
        "{mode:?}: the collector never freed what the holds kept"
    );

    // The volume is released and read on a second host from the bucket alone.
    let oracle = vol.oracle.borrow().clone();
    drop(vol);
    with_clock(&manual, "the local detach", || close(stack)).expect("the local detach");
    let a = attach(&tv, &tv, &host_a, &system, LeaseMode::Reclaim);
    let body = detach_release(a);
    assert!(
        matches!(body, DetachBody::Released { .. }),
        "{mode:?}: {body:?}"
    );
    let imported = import(&tv, &host_b, &scratch.path().join("b"));
    let bb = attach(&tv, &imported, &host_b, &system, LeaseMode::Normal);
    wait_index_complete(&bb);
    let mut d = Driver::new(&bb.stack).expect("driver");
    let got = d.read_all(SIZE).expect("the second host reads");
    drop(d);
    if let Some(i) = got.iter().zip(&oracle).position(|(x, y)| x != y) {
        panic!(
            "{mode:?}: the second host differs from the oracle at byte {i} (chunk {})",
            u64::try_from(i).expect("i") / CS64
        );
    }
    let body = detach_release(bb);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
}

#[test]
fn add_with_churn_gc_holds_objects_plain() {
    churn_case(CryptoMode::Plain);
}

#[test]
fn add_with_churn_gc_holds_objects_integrity() {
    churn_case(CryptoMode::Integrity);
}

#[test]
fn add_with_churn_gc_holds_objects_encrypted() {
    churn_case(CryptoMode::Encrypted);
}
