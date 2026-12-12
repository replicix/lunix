//! Run D stop item 2 (review 54): the sliced publish drain of attach and
//! detach checks a cancel flag between slices and ends `Cancelled`.

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::sync::ControlCommits;
use lunix_sync::chain::discover_and_verify;
use lunix_sync::lease::Waker;
use lunix_sync::reconcile::{
    apply_online_ctl, decide, drain_sliced, Case, DrainCtl, Online, ReconcileEngine,
    ReconcileError, ReconcilePoints, SlicedDrain,
};

use chain_common::VOLUME_HASH;
use publish_common::*;

/// Moves the world's manual clock one second per real millisecond while it
/// lives, so a drain slice (a wait on that clock) ends.
struct Ticker {
    stop: Arc<AtomicBool>,
    t: Option<std::thread::JoinHandle<()>>,
}

impl Ticker {
    fn start(w: &World) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (s, clock) = (stop.clone(), w.clock.clone());
        let t = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                clock.advance(Duration::from_secs(1));
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self { stop, t: Some(t) }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.t.take() {
            t.join().expect("the ticker thread ends");
        }
    }
}

/// A world whose publisher is begun at the common tip with nothing local
/// above it: a drain to commit 99 never completes.
fn stuck_world() -> World {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.manual_time = true;
    w.open();
    w.begin(3).expect("begin at the common tip");
    w
}

#[test]
fn drain_slices_check_cancel_between_slices() {
    let w = stuck_world();
    let _tick = Ticker::start(&w);
    let calls = AtomicU64::new(0);
    let cancel = || calls.fetch_add(1, Ordering::SeqCst) + 1 >= 3;
    let ctl = DrainCtl {
        slice: Some(Duration::from_secs(2)),
        cancel: &cancel,
    };
    let out = drain_sliced(
        w.publisher(),
        CommitSeq(99),
        Duration::from_secs(3600),
        &ctl,
    )
    .expect("the drain answers");
    assert_eq!(out, SlicedDrain::Cancelled);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "asked before every slice, two slices ran"
    );
}

#[test]
fn drain_slices_use_up_the_bound_and_report_the_tip() {
    let w = stuck_world();
    let _tick = Ticker::start(&w);
    let calls = AtomicU64::new(0);
    let cancel = || {
        calls.fetch_add(1, Ordering::SeqCst);
        false
    };
    let ctl = DrainCtl {
        slice: Some(Duration::from_secs(2)),
        cancel: &cancel,
    };
    let out = drain_sliced(w.publisher(), CommitSeq(99), Duration::from_secs(5), &ctl)
        .expect("the drain answers");
    assert_eq!(out, SlicedDrain::TimedOut { tip: CommitSeq(3) });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "slices of 2 s, 2 s and 1 s"
    );
}

#[test]
fn drain_without_slices_is_one_plain_drain() {
    let w = stuck_world();
    let _tick = Ticker::start(&w);
    let calls = AtomicU64::new(0);
    let cancel = || {
        calls.fetch_add(1, Ordering::SeqCst);
        false
    };
    // A zero slice must not spin: it is one slice of the whole bound.
    for slice in [None, Some(Duration::ZERO)] {
        calls.store(0, Ordering::SeqCst);
        let ctl = DrainCtl {
            slice,
            cancel: &cancel,
        };
        let out = drain_sliced(w.publisher(), CommitSeq(99), Duration::from_secs(5), &ctl)
            .expect("the drain answers");
        assert_eq!(out, SlicedDrain::TimedOut { tip: CommitSeq(3) });
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{slice:?}");
    }
}

struct NoPts;

impl ReconcilePoints for NoPts {
    fn hit(&self, _name: &'static str) -> lunix_iface::Result<()> {
        Ok(())
    }
}

struct Eng(Arc<chain_common::FakeEngine<'static>>);

impl ControlCommits for Eng {
    fn hold(&self) -> lunix_iface::Result<lunix_iface::sync::ControlHold> {
        self.0.hold()
    }
    fn seal(
        &self,
        hold: &lunix_iface::sync::ControlHold,
        kind: lunix_iface::sync::ControlKind,
    ) -> lunix_iface::Result<lunix_iface::sync::SealedControl> {
        self.0.seal(hold, kind)
    }
    fn install(
        &self,
        hold: &lunix_iface::sync::ControlHold,
        sealed: &lunix_iface::sync::SealedControl,
    ) -> lunix_iface::Result<CommitSeq> {
        self.0.install(hold, sealed)
    }
    fn adopt(
        &self,
        hold: &lunix_iface::sync::ControlHold,
        seq: CommitSeq,
        bytes: &[u8],
    ) -> lunix_iface::Result<CommitSeq> {
        self.0.adopt(hold, seq, bytes)
    }
}

impl ReconcileEngine for Eng {
    fn admitted_bytes(&self) -> u64 {
        0
    }
    fn journal_charged(&self) -> u64 {
        0
    }
    fn waker(&self) -> Waker {
        Arc::new(|| {})
    }
}

/// The backlog of case (b) is drained through the same slices: a cancel
/// ends the attach's online path `Cancelled`, and without a cancel the same
/// backlog is published (the control for the mutation "cancel never asked").
#[test]
fn backlog_drain_is_cancellable() {
    for cancelled in [true, false] {
        let mut w = World::new(CryptoMode::Integrity, 16_384);
        w.feed_as(1, Feed::default(), false);
        w.open();
        let (_, v) = discover_and_verify(&w.rig.env.fresh_store(), w.codec(), &VOLUME_HASH)
            .expect("the bucket chain verifies");
        let local = FeedCommits(w.eng.clone());
        let d = decide(&local, &v, w.codec(), None, None).expect("decides");
        assert_eq!(d.case(), Case::Backlog);
        let eng = Eng(w.eng.clone());
        let hold = eng.hold().expect("hold");
        let cancel = move || cancelled;
        let ctl = DrainCtl {
            slice: Some(Duration::from_secs(2)),
            cancel: &cancel,
        };
        let on = Online {
            engine: &eng,
            hold: &hold,
            publisher: w.publisher(),
            local: &local,
            codec: w.codec(),
            auth: w.auth(),
            lease: w.auth(),
            points: &NoPts,
            drain_bound: Duration::from_secs(3600),
        };
        let out = apply_online_ctl(&d, &v, &on, &ctl);
        if cancelled {
            assert!(matches!(out, Err(ReconcileError::Cancelled)), "{out:?}");
        } else {
            assert_eq!(out.expect("published").link().seq, CommitSeq(4));
        }
    }
}
