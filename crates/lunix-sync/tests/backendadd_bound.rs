//! M9 C14: `add_barrier_bounded`. The barrier's time is judged on virtual
//! time with a fixed round trip per request of the barrier's chain: every
//! request is held at the bucket until the batch the code issues at that moment
//! has arrived (the window's commits `min(flush_conns, left)` at a time, then
//! one request per step), and the pump then moves the clock by one round trip
//! and lets the batch go. Parallel PUTs cost one round trip together and
//! sequential ones one each, whatever the machine does; no batch is guessed
//! from timing.
//!
//! The chain of the barrier for a window of `k` commits is the window
//! (`ceil(k / flush_conns)` round trips), the flip's lease renewal (one PUT,
//! S-1), the EPOCH (one PUT), the CONFIG (one PUT) and the publisher's GET of
//! its base commit (`begin`): `ceil(k / flush_conns) + 2` commit-PUT round trips
//! (3 for `k <= flush_conns`, the plan's figure) and two more for the lease and
//! the base read. What the publisher does after it is `Live` (confirming the
//! EPOCH and the CONFIG by GET, the head) runs on its own thread and is not in
//! the barrier's time, so it is not held. The bound is that count plus 1 s.
//! (A delta of objects is not in this volume: the copy uploaded all of them.)

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use backendadd_common::*;
use flip::*;
use lunix_format::{paths, CommitSeq};
use lunix_iface::store::CommitStore;
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::{MemIntentStore, Progress};

/// One request's round trip on the virtual clock.
const RTT: Duration = Duration::from_secs(1);

/// Sets `done` and lets the pump finish when the test unwinds.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// What the pump saw: the kind and the key tail of each request, per batch.
type Batches = Mutex<Vec<Vec<(OpKind, String)>>>;

/// Moves the clock one round trip each time the batch the code issues has
/// arrived at the bucket, and lets it go. The window's commits come
/// `min(conns, left)` at a time (the flush lane's connections); every request
/// after the window is a step of its own. A run that stops making progress for
/// a minute is released and fails by the counts.
fn pump(l: &Local, done: &AtomicBool, conns: usize, window: usize, batches: &Batches) {
    let bucket = &l.rig.env.bucket;
    let mut left = window;
    let mut quiet = std::time::Instant::now();
    while !done.load(Ordering::SeqCst) {
        let held = bucket.held();
        let want = if left > 0 { conns.min(left) } else { 1 };
        if held.len() >= want {
            l.rig.clock.advance(RTT);
            let seen: Vec<(OpKind, String)> = held
                .iter()
                .map(|op| {
                    let tail = op.key.rsplit('/').next().unwrap_or_default().to_owned();
                    (op.kind, tail)
                })
                .collect();
            left = left.saturating_sub(held.len());
            lock(batches).push(seen);
            for op in held {
                bucket.release(op.id);
            }
            quiet = std::time::Instant::now();
        } else if quiet.elapsed() > Duration::from_secs(60) {
            break;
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

        let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
        assert_eq!(tip.0, fulls, "{mode:?}: genesis and the FULLs");
        let (_, floor) = lunix_sync::backendadd::testsupport::local_window(&r.store, &*l.codec())
            .expect("the window");
        assert_eq!(
            floor,
            CommitSeq(0),
            "{mode:?}: the window is the whole chain"
        );
        let conns_n = host.backend.asynch().config().flush_conns;
        let conns = u32::try_from(conns_n).expect("small");
        let commits = u32::try_from(tip.0 + 1).expect("small");
        let window_rtts = commits.div_ceil(conns);
        // The window, the lease's renewal, the EPOCH, the CONFIG, the base read.
        let chain = window_rtts + 4;
        let bound = chain * RTT + Duration::from_secs(1);
        let sequential = (commits + 4) * RTT;
        assert!(
            sequential > bound,
            "{mode:?}: the bound can tell sequential PUTs apart"
        );
        // Held at the bucket until the pump pays the round trip: every commit
        // PUT (the window, the EPOCH, the CONFIG), the lease's renewal and the
        // GET of the publisher's base commit.
        for s in 0..=tip.0 + 2 {
            host.handle.script(
                Select::Kind(OpKind::Put),
                &paths::commit(CommitSeq(s)),
                Calls::Every,
                Fault::Hold,
            );
        }
        host.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Hold,
        );
        host.handle.script(
            Select::Kind(OpKind::Get),
            &paths::commit(tip),
            Calls::Every,
            Fault::Hold,
        );
        let done = AtomicBool::new(false);
        let batches: Batches = Mutex::new(Vec::new());
        let result = std::thread::scope(|s| {
            let _stop = Stop(&done);
            s.spawn(|| pump(&l, &done, conns_n, commits as usize, &batches));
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
            // The publisher's own requests after `Live` are not held.
            host.handle.clear();
            out
        });
        assert_eq!(
            result,
            Some(tip.0 + 2),
            "{mode:?}: the EPOCH and the CONFIG"
        );
        let f = add.finish().expect("done");
        let took = f.status.barrier_time.expect("the barrier's time");
        stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
        l.pumped(|| f.authority.stop_renewer());

        // The batches the pump paid: the window, then one request per step, in
        // the order of the chain.
        let seen = lock(&batches).clone();
        let paid = u32::try_from(seen.len()).expect("small");
        let window: usize = seen.iter().take(window_rtts as usize).map(Vec::len).sum();
        assert_eq!(
            window, commits as usize,
            "{mode:?}: the window's commits, in {window_rtts} batches of at most {conns}: {seen:?}"
        );
        let tail: Vec<(OpKind, String)> = seen[window_rtts as usize..]
            .iter()
            .map(|b| {
                assert_eq!(b.len(), 1, "{mode:?}: one request per step: {b:?}");
                b[0].clone()
            })
            .collect();
        let name = |seq: u64| format!("{:016x}", seq);
        assert_eq!(
            tail,
            vec![
                (OpKind::Put, "lease".to_owned()),
                (OpKind::Put, name(tip.0 + 1)),
                (OpKind::Put, name(tip.0 + 2)),
                (OpKind::Get, name(tip.0)),
            ],
            "{mode:?}: the lease, the EPOCH, the CONFIG, the base read"
        );
        assert_eq!(paid, chain, "{mode:?}: every round trip was paid");
        assert!(
            took >= chain * RTT,
            "{mode:?}: the pump's time is in it: {took:?}"
        );
        assert!(
            took <= bound,
            "{mode:?}: the barrier took {took:?} over {paid} round trips, bound {bound:?}"
        );
    }
}
