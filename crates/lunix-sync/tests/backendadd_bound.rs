//! M9 C14: `add_barrier_bounded`. The barrier's time is judged on virtual
//! time with a fixed round trip per commit PUT: every PUT of a commit is held
//! at the bucket, and a pump that sees a settled set of parked PUTs moves the
//! clock by one round trip and lets them all go. Parallel PUTs then cost one
//! round trip together and sequential ones one each, whatever the machine does.
//! Plan bound: 3 PUT round trips (the window, the EPOCH, the CONFIG) plus the
//! last delta's transfer plus 1 s. That count holds while the window fits the
//! flush lane's connections; a longer window costs one more round trip per
//! `flush_conns` commits, which the test computes from the client's own setting
//! (the sequential cost is what it must stay under).

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use flip::*;
use lunix_format::{paths, CommitSeq};
use lunix_iface::store::CommitStore;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{MemIntentStore, Progress};

/// One PUT's round trip on the virtual clock.
const RTT: Duration = Duration::from_secs(1);

/// Polls of an unchanged parked set before the pump calls it settled (CPU
/// yields, no sleeps: the PUTs of one batch are issued together).
const SETTLE: u32 = 50_000;

/// Sets `done` and lets the pump finish when the test unwinds.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Moves the clock one round trip each time the parked PUTs settle, and lets
/// them go. `rounds` counts the round trips it paid.
fn pump(l: &Local, done: &AtomicBool, rounds: &AtomicU32) {
    let bucket = &l.rig.env.bucket;
    let (mut seen, mut stable) = (0usize, 0u32);
    while !done.load(Ordering::SeqCst) {
        let held = bucket.held();
        if held.is_empty() {
            (seen, stable) = (0, 0);
        } else if held.len() == seen {
            stable += 1;
        } else {
            (seen, stable) = (held.len(), 0);
        }
        if stable >= SETTLE {
            l.rig.clock.advance(RTT);
            for op in held {
                bucket.release(op.id);
            }
            rounds.fetch_add(1, Ordering::SeqCst);
            (seen, stable) = (0, 0);
        }
        std::thread::yield_now();
    }
    // A test that failed leaves nothing parked.
    for op in bucket.held() {
        bucket.release(op.id);
    }
}

#[test]
fn add_barrier_bounded() {
    // The chain has genesis and `fulls` FULLs: a window inside the flush
    // lane's connections (the plan's bound as written), and one past them.
    for fulls in [2u64, 7] {
        barrier_bounded(fulls);
    }
}

fn barrier_bounded(fulls: u64) {
    for mode in all_modes() {
        let mut l = Local::new(mode, 64, 2);
        // Retain them all, so the window is the whole chain.
        l.v.tweak_more = Some(Arc::new(|c| c.retain_last = 16));
        l.retain = 16;
        let mut r = l.open();
        // Sequential PUTs would cost one round trip per commit.
        for k in 0..fulls {
            write_and_cut(&mut r, k * 8, 8, 100 * (k + 1));
        }
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents, &host, open_space());
        let mut add = open_run(&l, l.add_config(), deps);
        run_copy(&mut add).expect("the copy");

        // Every commit PUT of the barrier (the window, the EPOCH, the CONFIG)
        // parks at the bucket until the pump pays its round trip.
        let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
        assert_eq!(tip.0, fulls, "{mode:?}: genesis and the FULLs");
        let (_, floor) =
            lunix_sync::backendadd::copy::local_window(&r.store, &*l.codec()).expect("the window");
        assert_eq!(
            floor,
            CommitSeq(0),
            "{mode:?}: the window is the whole chain"
        );
        let conns = u32::try_from(host.backend.asynch().config().flush_conns).expect("small");
        let commits = u32::try_from(tip.0 + 1).expect("small");
        let window_rtts = commits.div_ceil(conns);
        let bound = (window_rtts + 2) * RTT + Duration::from_secs(1);
        let sequential = (commits + 2) * RTT;
        assert!(
            sequential > bound,
            "{mode:?}: the bound can tell sequential PUTs apart"
        );
        for s in 0..=tip.0 + 2 {
            host.handle.script(
                Select::Kind(OpKind::Put),
                &paths::commit(CommitSeq(s)),
                Calls::Every,
                Fault::Hold,
            );
        }
        let (done, rounds) = (AtomicBool::new(false), AtomicU32::new(0));
        let result = std::thread::scope(|s| {
            let _stop = Stop(&done);
            s.spawn(|| pump(&l, &done, &rounds));
            let mut out = None;
            for _ in 0..256 {
                match add.step_with(&l.eng(&r.engine)).expect("step") {
                    Progress::Done { config_slot } => {
                        out = Some(config_slot);
                        break;
                    }
                    Progress::Stuck { reason } => panic!("{mode:?}: stuck {reason:?}"),
                    _ => {}
                }
            }
            out
        });
        assert_eq!(
            result,
            Some(tip.0 + 2),
            "{mode:?}: the EPOCH and the CONFIG"
        );
        let f = add.finish().expect("done");
        let took = f.status.barrier_time.expect("the barrier's time");
        let paid = rounds.load(Ordering::SeqCst);
        stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
        l.pumped(|| f.authority.stop_renewer());
        assert!(
            paid >= window_rtts + 2,
            "{mode:?}: the window, the EPOCH and the CONFIG each cost a round trip: {paid}"
        );
        assert!(
            took >= (window_rtts + 2) * RTT,
            "{mode:?}: the pump's time is in it: {took:?}"
        );
        assert!(
            took <= bound,
            "{mode:?}: the barrier took {took:?} over {paid} round trips, bound {bound:?}"
        );
    }
}
