//! M16 run D over the fault-store bucket, without a device: the tests play the
//! queue threads (a `Driver` that is dropped when the queues end) and call the
//! engine's `quiesce`, the one entry the ublk layer has.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::detach`

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lunix_engine::ExpireReason;
use lunix_format::{paths, CommitSeq};
use lunix_iface::block::{BlockEngine, IoOp};
use lunix_iface::ctl::DetachBody;
use lunix_s3fault::OpKind;

use super::super::attach::tests::{
    attach_ok as attach_unarmed, request, wait_armed, world, world_on, world_with, JumpClock, World,
};
use super::super::*;
use super::*;
use crate::testsupport::{payload, Driver, KeyKind};

const CHUNK: u64 = 16 << 10;

/// Acknowledged (FUA) writes through the engine's own queue handlers, which
/// end with the driver: the ublk layer's "queues have ended".
fn write_chunks(stack: &VolumeStack, n: u64) {
    let mut d = Driver::new(stack).expect("driver");
    for c in 0..n {
        let st = d.write(0, c * CHUNK, &payload(70 + c, CHUNK as usize), true);
        assert!(st.is_ok(), "write {c}: {st:?}");
    }
}

fn read_chunks(stack: &VolumeStack, n: u64) {
    let mut d = Driver::new(stack).expect("driver");
    for c in 0..n {
        let got = d.read(0, c * CHUNK, CHUNK as u32).expect("read");
        assert_eq!(got, payload(70 + c, CHUNK as usize), "chunk {c}");
    }
}

fn shared(stack: &VolumeStack) -> Arc<RemoteShared> {
    stack.remote.as_ref().expect("a remote half").shared()
}

fn detach_mode(bound: Duration, release: bool) -> DetachMode {
    DetachMode::Detach {
        publish_bound: Some(bound),
        release,
    }
}

/// What the ublk layer does at a detach: the engine's quiesce, in `mode`.
fn quiesce_in(stack: &VolumeStack, mode: DetachMode) -> lunix_iface::Result<()> {
    let sh = shared(stack);
    sh.set_mode(mode);
    RemoteEngine::new(Arc::clone(&stack.engine), sh).quiesce()
}

/// The attach, once the driver armed the half: a detach before that releases
/// nothing (C1), which only the tests that say so want.
fn attach_ok(w: &World) -> crate::stack::BackendAttached {
    let a = attach_unarmed(w);
    let _ = wait_armed(&a);
    a
}

/// A host whose quiesce is `attach_ok` plus settings.
fn attach_with(w: &World, f: impl FnOnce(&mut BackendAttach)) -> crate::stack::BackendAttached {
    let mut a = request(w, LeaseMode::Reclaim);
    f(&mut a);
    let a = attach_backend(a).expect("the attach");
    let _ = wait_armed(&a);
    a
}

/// The lease object as the bucket holds it (the volume's `LOCK` is held by
/// the open stack, so the stack's own backend reads it).
fn lease_of(stack: &VolumeStack) -> lunix_format::lease::Lease {
    let data = stack.remote.as_ref().expect("a remote half").data();
    let key = data.volume_key(&paths::lease()).expect("the lease key");
    let got = data.get(&key, 1024).expect("the lease object");
    stack
        .crypto
        .meta()
        .open_lease(&got.body)
        .expect("the lease opens")
}

fn commit_put_of(w: &World, seq: CommitSeq) -> bool {
    w.bucket
        .ops_of(KeyKind::Commits)
        .iter()
        .any(|r| r.kind == OpKind::Put && r.applied && r.key.ends_with(&paths::commit(seq)))
}

fn refuse_commits_transient(w: &World) {
    w.host.store().script(
        OpKind::Put,
        "commits/",
        lunix_s3fault::Calls::Every,
        lunix_s3fault::Fault::Status(503),
    );
}

// ---------------------------------------------------------------- release

/// The whole flow: acknowledged writes, a final cut and FULL, a publish drain
/// and, only then, the release. The data is back after a plain (non-reclaim)
/// attach, which the released lease allows at once.
#[test]
fn detach_publishes_the_final_cut_then_releases() {
    let w = world("d-release", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 3);
    let sh = shared(&a.stack);
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true)).expect("quiesce");
    let body = sh.take_outcome().expect("the detach answered");
    let DetachBody::Released { final_seq } = body else {
        panic!("{body:?}")
    };
    assert!(
        commit_put_of(&w, CommitSeq(final_seq)),
        "the final FULL is in the bucket before the release"
    );
    assert_eq!(final_seq, a.stack.engine.tip().0 .0, "and it is the tip");
    assert!(lease_of(&a.stack).released, "the lease is released");
    drop(a);
    // `post` dropped the tier, so nothing but the stack held `LOCK`.
    let freed = crate::testsupport::wait_unlocked(&w.tv.voldir);
    assert!(freed < Duration::from_secs(2), "LOCK freed after {freed:?}");
    let b = attach_backend(request(&w, LeaseMode::Normal)).expect("a normal attach after release");
    read_chunks(&b.stack, 3);
}

/// Review E S6: the quiesce after the detach answered (the answer already
/// read) is a no-op: the detach does not run twice, so it neither overwrites
/// the answer nor touches the bucket again.
#[test]
fn a_quiesce_after_the_answer_never_runs_the_detach_again() {
    let w = world("d-requiesce", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 2);
    let sh = shared(&a.stack);
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true)).expect("quiesce");
    let body = sh.take_outcome().expect("the detach answered");
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let ops = w.bucket.ops().len();
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true))
        .expect("the second quiesce is a no-op");
    assert!(
        sh.take_outcome().is_none() && sh.peek_outcome().is_none(),
        "no second answer"
    );
    assert_eq!(w.bucket.ops().len(), ops, "no bucket op of a second run");
}

/// `release=false` publishes and leaves the lease to expire.
#[test]
fn detach_without_release_never_releases() {
    let w = world("d-norelease", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 2);
    let sh = shared(&a.stack);
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), false)).expect("quiesce");
    let body = sh.take_outcome().expect("the detach answered");
    let DetachBody::LeftToExpire { reason, .. } = body else {
        panic!("{body:?}")
    };
    assert!(reason.contains("release not requested"), "{reason}");
    assert!(!lease_of(&a.stack).released, "the lease was not released");
}

/// `--no-wait`: cut, publish nothing, release nothing.
#[test]
fn detach_no_wait_publishes_and_releases_nothing() {
    let w = world("d-nowait", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 2);
    let sh = shared(&a.stack);
    quiesce_in(
        &a.stack,
        DetachMode::Detach {
            publish_bound: None,
            release: true,
        },
    )
    .expect("quiesce");
    let body = sh.take_outcome().expect("the detach answered");
    let DetachBody::LeftToExpire {
        reason,
        unpublished_bytes,
    } = body
    else {
        panic!("{body:?}")
    };
    assert!(reason.contains("--no-wait"), "{reason}");
    assert!(
        unpublished_bytes > 0 || commit_put_of(&w, a.stack.engine.tip().0),
        "an unpublished final FULL is never reported as zero bytes"
    );
    assert!(!lease_of(&a.stack).released);
    drop(a);
    // The tail is local: a reclaim reads the data back.
    let b = attach_ok(&w);
    read_chunks(&b.stack, 2);
}

/// Review 52 M3: a release is refused until every stop of `pre_release`
/// proved its part idle, and a refusal leaves the lease to expire.
#[test]
fn release_refused_until_reaper_idle_and_evictor_joined() {
    for idle in [false, true] {
        let w = world("d-notidle", 0);
        let a = attach_ok(&w);
        write_chunks(&a.stack, 1);
        let sh = shared(&a.stack);
        let ran = Arc::new(AtomicU64::new(0));
        let r = Arc::clone(&ran);
        sh.add_pre_release_step(
            StopStage::Reaper,
            Box::new(move |_left| {
                r.fetch_add(1, Ordering::SeqCst);
                if idle {
                    StepEnd::Idle
                } else {
                    StepEnd::NotIdle
                }
            }),
        )
        .expect("the registry is open");
        quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true)).expect("quiesce");
        assert_eq!(ran.load(Ordering::SeqCst), 1, "the step ran once");
        let body = sh.take_outcome().expect("answer");
        if idle {
            assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
            assert!(lease_of(&a.stack).released);
        } else {
            let DetachBody::LeftToExpire { reason, .. } = body else {
                panic!("{body:?}")
            };
            assert!(reason.contains("did not stop idle"), "{reason}");
            assert!(
                !lease_of(&a.stack).released,
                "a half that is not idle must not release"
            );
        }
    }
}

/// Review 55 S6: the registry closes once the stops ran. A stop added late is
/// refused, and the half reads not idle from then on (no release).
#[test]
fn a_pre_release_step_added_after_the_stops_ran_is_refused() {
    let w = world("f-late-step", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    assert!(sh.pre_release(Duration::from_secs(5)), "no steps: idle");
    assert!(sh.pre_release_idle());
    let ran = Arc::new(AtomicU64::new(0));
    let r = Arc::clone(&ran);
    let refused = sh.add_pre_release_step(
        StopStage::Reaper,
        Box::new(move |_| {
            r.fetch_add(1, Ordering::SeqCst);
            StepEnd::Idle
        }),
    );
    assert_eq!(refused, Err(RegistryClosed), "a late stop was accepted");
    assert!(
        !sh.pre_release_idle(),
        "a half with a stop that cannot be proven reads idle"
    );
    sh.pre_release(Duration::from_secs(5));
    assert_eq!(ran.load(Ordering::SeqCst), 0, "the late stop ran");
}

/// Review runF S3: a stop added while the stops run is refused and the half
/// reads not idle; the end of the run must not turn that into idle (only
/// `Running` becomes the answer), so no release follows.
#[test]
fn a_stop_added_while_the_stops_run_keeps_the_half_not_idle() {
    let w = world("f-sticky-notidle", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    let inner = Arc::clone(&sh);
    let refused = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&refused);
    sh.add_pre_release_step(
        StopStage::Driver,
        Box::new(move |_| {
            let r = inner.add_pre_release_step(StopStage::Reaper, Box::new(|_| StepEnd::Idle));
            if r == Err(RegistryClosed) {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            StepEnd::Idle
        }),
    )
    .expect("the registry is open");
    assert!(!sh.pre_release(Duration::from_secs(5)), "not idle");
    assert_eq!(refused.load(Ordering::SeqCst), 1, "state exists: refused");
    assert!(!sh.pre_release_idle());
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true)).expect("quiesce");
    let body = sh.take_outcome().expect("answer");
    assert!(matches!(body, DetachBody::LeftToExpire { .. }), "{body:?}");
    assert!(
        !lease_of(&a.stack).released,
        "a half that is not idle released"
    );
}

/// Review 55 S6: a half that ends with no quiesce (a failed device start, a
/// dropped stack) runs its stops in `post`, before the publisher stops.
#[test]
fn post_runs_the_unrun_stops_before_the_publisher_stops() {
    let w = world("f-post-steps", 0);
    let a = attach_ok(&w);
    let sh = shared(&a.stack);
    let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
    let (s2, seen2) = (Arc::clone(&sh), Arc::clone(&seen));
    sh.add_pre_release_step(
        StopStage::Evictor,
        Box::new(move |_| {
            lock(&seen2).push(s2.publish_status().is_some());
            StepEnd::Idle
        }),
    )
    .expect("the registry is open");
    sh.post();
    assert_eq!(
        *lock(&seen),
        vec![true],
        "the stop ran once, with the publisher still up"
    );
    assert!(sh.pre_release_idle(), "the stops ran and were idle");
    sh.post();
    assert_eq!(lock(&seen).len(), 1, "post is idempotent");
}

/// A quiesce that was given up by a watchdog never releases, whatever its
/// helper thread still does.
#[test]
fn an_abandoned_quiesce_never_releases() {
    let w = world("d-abandoned", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    assert_eq!(sh.abandon(), Abandon::Abandoned);
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true)).expect("quiesce");
    let body = sh.take_outcome().expect("answer");
    let DetachBody::LeftToExpire { reason, .. } = body else {
        panic!("{body:?}")
    };
    assert!(reason.contains("never releases"), "{reason}");
    assert!(!lease_of(&a.stack).released);
}

/// Review 55 S3: a watchdog that comes after the release started finds it in
/// flight (nothing is given up) and the release lands as the helper's answer.
#[test]
fn a_watchdog_that_loses_to_the_release_finds_it_in_flight() {
    let w = world("d-release-race", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    // The renewer writes the lease too: stop it, so the one parked write is
    // the release.
    sh.authority().stop_renewer();
    w.host.store().script(
        OpKind::Put,
        "lease",
        lunix_s3fault::Calls::Every,
        lunix_s3fault::Fault::Hold,
    );
    let result = std::thread::scope(|sc| {
        let h = sc.spawn(|| quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true)));
        let t0 = Instant::now();
        while w.bucket.bucket().held().is_empty() {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the release never reached the bucket"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sh.abandon(), Abandon::ReleaseInFlight);
        assert!(!sh.wait_finished(Duration::from_millis(50)), "still parked");
        w.bucket.bucket().release_all();
        assert!(
            sh.wait_finished(Duration::from_secs(60)),
            "the helper ended"
        );
        h.join().expect("helper")
    });
    result.expect("quiesce");
    let body = sh.take_outcome().expect("answer");
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    assert!(lease_of(&a.stack).released);
}

/// A bucket that does not take the final commit: the drain times out, nothing
/// is released and the data is back from the local journal after a reclaim.
#[test]
fn detach_with_unpublished_data_never_releases() {
    let w = world("d-unpublished", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 2);
    refuse_commits_transient(&w);
    let sh = shared(&a.stack);
    let t0 = Instant::now();
    quiesce_in(&a.stack, detach_mode(Duration::from_millis(1500), true)).expect("quiesce");
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "bounded: {:?}",
        t0.elapsed()
    );
    let body = sh.take_outcome().expect("answer");
    let DetachBody::LeftToExpire {
        reason,
        unpublished_bytes,
    } = body
    else {
        panic!("{body:?}")
    };
    assert!(reason.contains("did not reach the bucket"), "{reason}");
    assert!(unpublished_bytes > 0);
    assert!(!lease_of(&a.stack).released);
    drop(a);
    crate::testsupport::wait_unlocked(&w.tv.voldir);
    w.host.store().clear();
    let b = attach_ok(&w);
    read_chunks(&b.stack, 2);
}

/// A SIGTERM (the daemon's cancel flag) during a detach's publish drain ends
/// it at the next slice, long before its bound, and releases nothing.
#[test]
fn sigterm_during_detach_publish_ends_at_a_slice() {
    let w = world("d-sigterm-drain", 0);
    let stop = Arc::new(AtomicBool::new(false));
    let s = Arc::clone(&stop);
    let a = attach_with(&w, |a| {
        a.poll = Duration::from_millis(100);
        a.detach.poll = Duration::from_millis(100);
        a.cancel = Arc::new(move || s.load(Ordering::SeqCst));
    });
    write_chunks(&a.stack, 2);
    refuse_commits_transient(&w);
    let canceller = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            stop.store(true, Ordering::SeqCst);
        })
    };
    let sh = shared(&a.stack);
    let t0 = Instant::now();
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(120), true)).expect("quiesce");
    canceller.join().expect("canceller");
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "the cancel ended the drain: {:?}",
        t0.elapsed()
    );
    let body = sh.take_outcome().expect("answer");
    assert!(matches!(body, DetachBody::LeftToExpire { .. }), "{body:?}");
    assert!(!lease_of(&a.stack).released);
}

// ---------------------------------------------------------------- quiesce

/// SIGTERM: the local final commit, a best-effort publish drain, no release.
#[test]
fn sigterm_drains_publish_within_bound_and_keeps_lease() {
    // A bucket that answers: the final commit is published.
    let w = world("d-quiesce-pub", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 3);
    let sh = shared(&a.stack);
    assert_eq!(sh.mode(), DetachMode::Quiesce, "the default is Quiesce");
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("quiesce");
    let tip = a.stack.engine.tip().0;
    assert!(commit_put_of(&w, tip), "the final commit was published");
    assert!(!lease_of(&a.stack).released, "a quiesce never releases");
    assert!(
        sh.take_outcome().is_none(),
        "a quiesce has no detach answer"
    );

    // A bucket that does not: the drain gives up at its bound.
    let w = world("d-quiesce-stuck", 0);
    let a = attach_with(&w, |a| {
        a.detach.quiesce_publish = Duration::from_millis(800);
        a.detach.poll = Duration::from_millis(100);
    });
    write_chunks(&a.stack, 3);
    refuse_commits_transient(&w);
    let sh = shared(&a.stack);
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), sh)
        .quiesce()
        .expect("quiesce");
    assert!(
        t0.elapsed() < Duration::from_secs(20),
        "the quiesce drain is bounded: {:?}",
        t0.elapsed()
    );
    assert!(!lease_of(&a.stack).released);
    drop(a);
    w.host.store().clear();
    let b = attach_ok(&w);
    read_chunks(&b.stack, 3);
}

/// Review 55 S5: `pre_release` in a quiesce has what is left of
/// `quiesce_timeout` after the best-effort publish drain and the joins of
/// `post`, never the whole `remote_stop_bound`.
#[test]
fn pre_release_bound_is_the_quiesce_budget_less_publish_and_joins() {
    let s = |stop: u64, quiesce: u64, publish: u64, join: u64| DetachSettings {
        stop_bound: Duration::from_secs(stop),
        quiesce_timeout: Duration::from_secs(quiesce),
        quiesce_publish: Duration::from_secs(publish),
        stop_join: Duration::from_secs(join),
        ..DetachSettings::default()
    };
    let secs = |d: Duration| d.as_secs();
    // 30 - 5 (final commit) - 5 - 4 joins of 2 s - 2 (slack).
    let a = s(40, 30, 5, 2);
    assert_eq!(secs(pre_release_bound(DetachMode::Quiesce, &a)), 10);
    // The sum of the parts fits the quiesce with the slack to spare.
    let sum = pre_release_bound(DetachMode::Quiesce, &a)
        + crate::config::QUIESCE_COMMIT
        + a.quiesce_publish
        + a.stop_join * crate::config::POST_JOINS;
    assert!(
        sum + crate::config::QUIESCE_SLACK <= a.quiesce_timeout,
        "{sum:?}"
    );
    // A smaller stop bound wins; a budget that is used up leaves nothing.
    assert_eq!(
        secs(pre_release_bound(DetachMode::Quiesce, &s(4, 30, 5, 2))),
        4
    );
    assert_eq!(
        secs(pre_release_bound(DetachMode::Quiesce, &s(40, 10, 5, 2))),
        0
    );
    // A detach has its own bounds (the engine watchdog sums them).
    assert_eq!(
        secs(pre_release_bound(
            detach_mode(Duration::from_secs(1), true),
            &a
        )),
        40
    );
}

/// The same through a real quiesce: the first stop is handed the budget.
#[test]
fn quiesce_fits_quiesce_timeout() {
    let w = world("d-quiesce-fits", 0);
    let a = attach_with(&w, |a| {
        a.detach.stop_bound = Duration::from_secs(300);
        a.detach.quiesce_timeout = Duration::from_secs(60);
        a.detach.quiesce_publish = Duration::from_secs(10);
        a.detach.stop_join = Duration::from_secs(5);
    });
    let sh = shared(&a.stack);
    let given = Arc::new(Mutex::new(None));
    let g = Arc::clone(&given);
    sh.add_pre_release_step(
        StopStage::Reaper,
        Box::new(move |left| {
            *lock(&g) = Some(left);
            StepEnd::Idle
        }),
    )
    .expect("the registry is open");
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("quiesce");
    let left = lock(&given).expect("the stop ran");
    // 60 - 5 (final commit) - 10 - 4 * 5 - 2 (slack) = 23 s, less what the clock
    // already used.
    assert!(
        left <= Duration::from_secs(23) && left > Duration::from_secs(18),
        "{left:?}"
    );
}

/// What a quiesce takes when every stage uses what it is given: the remote
/// stop sleeps `overrun` when given (else what it is left), the publish drain
/// never finishes (the bucket refuses the commit), and four joins of `post`
/// hang. The time it took, with the watchdog.
fn timed_quiesce(tag: &str, overrun: Option<Duration>) -> (Duration, Duration) {
    let w = world(tag, 0);
    let a = attach_with(&w, |a| {
        a.detach.stop_bound = Duration::from_secs(300);
        a.detach.quiesce_timeout = Duration::from_secs(12);
        a.detach.quiesce_publish = Duration::from_secs(3);
        a.detach.stop_join = Duration::from_millis(250);
        a.detach.poll = Duration::from_millis(100);
    });
    let watchdog = Duration::from_secs(12);
    write_chunks(&a.stack, 3);
    refuse_commits_transient(&w);
    let sh = shared(&a.stack);
    sh.add_pre_release_step(
        StopStage::Reaper,
        Box::new(move |left| {
            std::thread::sleep(overrun.unwrap_or(left));
            StepEnd::NotIdle
        }),
    )
    .expect("the registry is open");
    // The joins of `post` run to their bound: four hung ones stand for the
    // retired half, the publisher, the renewer and the tier.
    let mut holds = Vec::new();
    for _ in 0..crate::config::POST_JOINS {
        let (hold, held) = mpsc::channel::<()>();
        holds.push(hold);
        lock(&sh.test_joins).push(Box::new(move || {
            let _ = held.recv_timeout(Duration::from_secs(60));
        }));
    }
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("quiesce");
    let took = t0.elapsed();
    assert!(!lease_of(&a.stack).released, "a quiesce released the lease");
    drop(holds);
    (took, watchdog)
}

/// S1: a quiesce whose every stage runs to its bound ends before the watchdog
/// with the final commit's reserve and the slack to spare: the remote stop
/// sleeps what it is left, the drain times out at its bound and four joins
/// hang to theirs (the final commit itself takes no time here, its 5 s reserve
/// is added to the sum).
#[test]
fn a_quiesce_with_every_stage_at_its_bound_ends_before_the_watchdog() {
    let (took, watchdog) = timed_quiesce("d-quiesce-all-bounds", None);
    // 1 s of remote stop (12 - 5 - 3 - 4 * 0.25 - 2), 3 s of drain, 1 s of joins.
    assert!(
        took >= Duration::from_secs(5),
        "state exists: every stage ran to its bound ({took:?})"
    );
    assert!(
        took + crate::config::QUIESCE_COMMIT < watchdog,
        "the stages and the commit reserve reached the watchdog: {took:?}"
    );
}

/// S2, at the call site: a remote stop that overran its bound (it sleeps 8.5 s
/// of a 12 s watchdog) leaves the publish drain only what the watchdog has
/// left after the joins and the slack, not the whole `quiesce_publish`: the
/// quiesce ends before the watchdog. With the elapsed time left out of the
/// drain's bound the same quiesce takes 12.5 s.
#[test]
fn a_slow_remote_stop_cuts_the_publish_drain_short_of_the_watchdog() {
    let (took, watchdog) = timed_quiesce("d-quiesce-overrun", Some(Duration::from_millis(8500)));
    assert!(
        took >= Duration::from_millis(8500),
        "state exists: the stop ran its time ({took:?})"
    );
    // 8.5 s + 0.5 s of drain (12 - 8.5 - 1 - 2) + 1 s of joins: 10 s.
    assert!(
        took < watchdog - Duration::from_secs(1),
        "the drain outran what the watchdog had left: {took:?}"
    );
}

/// S2, at the call site: the tier's stop waits for its collector a share of
/// the join, not the join itself, which would leave the checkpoint no time.
#[test]
fn the_tier_is_stopped_with_a_share_of_the_join() {
    let w = world("d-tier-share", 0);
    let a = attach_with(&w, |a| {
        a.detach.stop_join = Duration::from_secs(2);
    });
    let sh = shared(&a.stack);
    assert_eq!(
        *lock(&sh.test_tier_bound),
        None,
        "state exists: not stopped"
    );
    sh.post();
    let seen = lock(&sh.test_tier_bound).expect("the tier's stop ran");
    assert_eq!(seen, tier_stop_share(Duration::from_secs(2)));
    assert!(seen < Duration::from_secs(2), "the whole join: {seen:?}");
}

/// D3: a tier whose stop did not end its collector (and the closures it
/// started) within its share leaves a handle that holds the local store, so
/// `LOCK` stays held until that handle ends and a reopen meanwhile answers
/// `Busy`; the detach never frees `LOCK` by other means. A clone of the tier
/// stands for the running collector (the one handle the stop cannot end).
#[test]
fn a_tier_that_outlives_its_stop_keeps_lock_until_it_ends() {
    let w = world("d-tier-lock", 0);
    let a = attach_with(&w, |a| {
        a.detach.stop_join = Duration::from_secs(2);
    });
    let sh = shared(&a.stack);
    let straggler = a
        .stack
        .remote
        .as_ref()
        .expect("a remote half")
        .tier()
        .expect("the tier");
    sh.post();
    assert!(
        lock(&sh.test_tier_bound).is_some(),
        "state exists: the tier's stop ran"
    );
    drop(sh);
    drop(a);
    let busy = match probe_volume(&w.tv.voldir, &w.tv.credential()) {
        Ok(_) => panic!("a reopen while the tier still runs succeeded"),
        Err(e) => e,
    };
    assert!(
        matches!(&busy, StackError::Store(e) if format!("{e:?}").contains("Busy")),
        "{busy:?}"
    );
    drop(straggler);
    let freed = crate::testsupport::wait_unlocked(&w.tv.voldir);
    assert!(
        freed < Duration::from_secs(10),
        "LOCK freed after {freed:?}"
    );
    drop(attach_ok(&w));
}

/// Review m16h S10 (the asserts the budget split dropped): a stop that uses
/// the whole budget it is given ends the quiesce within it, the half is not
/// idle for it, and nothing releases the lease.
#[test]
fn a_slow_stop_at_a_quiesce_is_not_idle_and_releases_nothing() {
    let w = world("d-quiesce-slow", 0);
    let a = attach_with(&w, |a| {
        a.detach.stop_bound = Duration::from_secs(30);
        a.detach.quiesce_timeout = Duration::from_secs(8);
        a.detach.quiesce_publish = Duration::ZERO;
        a.detach.stop_join = Duration::from_millis(100);
    });
    let sh = shared(&a.stack);
    sh.add_pre_release_step(
        StopStage::Reaper,
        Box::new(|left| {
            std::thread::sleep(left);
            StepEnd::NotIdle
        }),
    )
    .expect("the registry is open");
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("quiesce");
    // The step has 8 s - 5 s (final commit) - 4 * 100 ms of joins = 2.6 s and
    // sleeps what it is left: the quiesce ends with it, not much after.
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "the stop used more than the quiesce budget: {:?}",
        t0.elapsed()
    );
    assert!(!sh.pre_release_idle(), "idle after a stop that was not");
    assert!(!lease_of(&a.stack).released, "a quiesce released the lease");
}

/// The same for a detach that asks for the release (a quiesce never releases,
/// so only this mode gives the last assert teeth): the stop is bounded by the
/// stop bound, it answers not idle, and the lease is left to expire.
#[test]
fn a_slow_stop_at_a_detach_is_not_idle_and_the_lease_is_left_to_expire() {
    let w = world("d-detach-slow", 0);
    let a = attach_with(&w, |a| {
        a.detach.stop_bound = Duration::from_secs(2);
        a.detach.stop_join = Duration::from_millis(100);
    });
    let sh = shared(&a.stack);
    sh.add_pre_release_step(
        StopStage::Reaper,
        Box::new(|left| {
            // Inside the bound: only its own answer keeps the lease.
            std::thread::sleep(left.saturating_sub(Duration::from_millis(500)));
            StepEnd::NotIdle
        }),
    )
    .expect("the registry is open");
    sh.set_mode(detach_mode(Duration::from_secs(1), true));
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), Arc::clone(&sh))
        .quiesce()
        .expect("detach");
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "the stop used more than its bound: {:?}",
        t0.elapsed()
    );
    assert!(!sh.pre_release_idle(), "idle after a stop that was not");
    let body = sh.take_outcome().expect("the detach answered");
    assert!(
        matches!(body, DetachBody::LeftToExpire { .. }),
        "the detach released over a stop that was not idle: {body:?}"
    );
    assert!(!lease_of(&a.stack).released, "the lease was released");
}

/// Review 55 S5: a join of `post` that hangs is logged and skipped at
/// `remote_stop_join_ms`; it does not hold the quiesce.
#[test]
fn a_hung_join_is_skipped_at_its_bound() {
    let w = world("d-join-bound", 0);
    let a = attach_with(&w, |a| {
        a.detach.stop_join = Duration::from_millis(200);
    });
    let sh = shared(&a.stack);
    let (release, held) = mpsc::channel::<()>();
    lock(&sh.test_joins).push(Box::new(move || {
        let _ = held.recv_timeout(Duration::from_secs(20));
    }));
    let t0 = Instant::now();
    sh.post();
    let took = t0.elapsed();
    assert!(
        took < Duration::from_secs(10),
        "post waited for a hung join: {took:?}"
    );
    assert!(
        took >= Duration::from_millis(200),
        "the join was not run: {took:?}"
    );
    drop(release);
}

/// Review runF/55: the stops run in the order driver, readahead, warmer,
/// reaper, evictor whatever the order they registered in, within one bound.
#[test]
fn stops_run_in_stage_order_not_registration_order() {
    let w = world("d-stage-order", 0);
    let a = attach_ok(&w);
    let sh = shared(&a.stack);
    let seen = Arc::new(Mutex::new(Vec::<(StopStage, Duration)>::new()));
    for stage in [
        StopStage::Evictor,
        StopStage::Reaper,
        StopStage::Warmer,
        StopStage::Readahead,
        StopStage::Driver,
    ] {
        let seen = Arc::clone(&seen);
        sh.add_pre_release_step(
            stage,
            Box::new(move |left| {
                lock(&seen).push((stage, left));
                StepEnd::Idle
            }),
        )
        .expect("the registry is open");
    }
    let bound = Duration::from_secs(50);
    assert!(sh.pre_release(bound), "idle");
    let got = lock(&seen).clone();
    assert_eq!(
        got.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        vec![
            StopStage::Driver,
            StopStage::Readahead,
            StopStage::Warmer,
            StopStage::Reaper,
            StopStage::Evictor
        ],
        "registration order was kept"
    );
    // One bound for all of them: what is left never grows.
    assert!(got.iter().all(|(_, left)| *left <= bound));
    assert!(got.windows(2).all(|p| p[1].1 <= p[0].1), "{got:?}");
}

/// A second quiesce after the helper of a given-up one ended answers at once.
#[test]
fn a_finished_detach_quiesces_again_at_once() {
    let w = world("d-twice", 0);
    let a = attach_ok(&w);
    let sh = shared(&a.stack);
    quiesce_in(&a.stack, detach_mode(Duration::from_secs(30), true)).expect("quiesce");
    assert!(sh.detach_finished());
    let t0 = Instant::now();
    RemoteEngine::new(Arc::clone(&a.stack.engine), sh)
        .quiesce()
        .expect("the second quiesce");
    assert!(t0.elapsed() < Duration::from_secs(2));
}

// ----------------------------------------------------------------- answers

#[test]
fn unknown_bytes_are_the_largest_figure_never_zero() {
    use lunix_engine::DetachOutcome;
    for o in [DetachOutcome::Claiming, DetachOutcome::Held] {
        let DetachBody::LeftToExpire {
            unpublished_bytes, ..
        } = body_of(o, true, None, None)
        else {
            panic!("{o:?}")
        };
        assert_eq!(unpublished_bytes, u64::MAX, "{o:?}");
    }
    let o = DetachOutcome::LeftToExpire {
        final_seq: CommitSeq(9),
        unpublished_bytes: 4096,
        why: ExpireReason::ReleaseFailed,
    };
    let DetachBody::LeftToExpire {
        reason,
        unpublished_bytes,
    } = body_of(o, true, Some("a refusal"), Some(CommitSeq(9)))
    else {
        panic!()
    };
    assert_eq!((reason.as_str(), unpublished_bytes), ("a refusal", 4096));
    // Nothing at risk is reported only when the authority has the final FULL.
    let behind = DetachOutcome::LeftToExpire {
        final_seq: CommitSeq(9),
        unpublished_bytes: 0,
        why: ExpireReason::NoWait,
    };
    for (tip, want) in [
        (None, u64::MAX),
        (Some(CommitSeq(8)), u64::MAX),
        (Some(CommitSeq(9)), 0),
    ] {
        let DetachBody::LeftToExpire {
            unpublished_bytes, ..
        } = body_of(behind, true, None, tip)
        else {
            panic!()
        };
        assert_eq!(unpublished_bytes, want, "{tip:?}");
    }
    assert!(matches!(
        body_of(
            DetachOutcome::Released {
                final_seq: CommitSeq(3)
            },
            true,
            None,
            None
        ),
        DetachBody::Released { final_seq: 3 }
    ));
}

// ----------------------------------------------------------------- stalls

/// The watchdog calls `close` once the writes are stalled, and stops with
/// the detach.
#[test]
fn the_stall_watchdog_closes_once_when_stalled_and_stops() {
    let stalled = Arc::new(AtomicBool::new(false));
    let closes = Arc::new(AtomicU64::new(0));
    let (s, c) = (Arc::clone(&stalled), Arc::clone(&closes));
    let (tx, rx) = mpsc::channel();
    let dog = StallWatchdog::start(
        Duration::from_millis(5),
        move || s.load(Ordering::SeqCst),
        move || {
            c.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        },
    )
    .expect("the watchdog");
    // Not stalled: nothing is closed.
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    assert_eq!(closes.load(Ordering::SeqCst), 0);
    stalled.store(true, Ordering::SeqCst);
    rx.recv_timeout(Duration::from_secs(10))
        .expect("the watchdog closed the stalled writes");
    // One-way: it does not call again.
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    dog.stop();
    assert_eq!(closes.load(Ordering::SeqCst), 1);
}

/// Writes parked at `B_max` are failed by the watchdog (ENOSPC from the space
/// gate), the detach goes on and ends without a release (the journal holds
/// what was acknowledged).
#[test]
fn detach_with_stalled_writes_fails_them_and_deletes_the_device() {
    let w = world_with("d-stalled", 0, false);
    let a = attach_with(&w, |a| {
        a.poll = Duration::from_millis(100);
        a.detach.poll = Duration::from_millis(100);
        a.detach.drain_probe = Duration::from_millis(50);
        // A small `B_max`, so a few writes park.
        a.probe.json.commit.unsynced_max = 512 << 10;
    });
    refuse_commits_transient(&w);
    let stack = a.stack;
    let b_max = 512u64 << 10;
    // The queue: writes until the unsynced bytes reach `B_max` and one parks.
    let engine = Arc::clone(&stack.engine);
    let failed = std::thread::scope(|sc| {
        let (done_tx, done_rx) = mpsc::channel();
        let st = &stack;
        let writer = sc.spawn(move || {
            let mut d = Driver::new(st).expect("driver");
            let mut c = 0u64;
            loop {
                let status = d.write(0, (c % 64) * CHUNK, &payload(c, CHUNK as usize), true);
                if !status.is_ok() {
                    let _ = done_tx.send(format!("{status:?}"));
                    return;
                }
                c += 1;
                if c > 8 * b_max / CHUNK {
                    let _ = done_tx.send("never stalled".to_owned());
                    return;
                }
            }
        });
        // The writer parks: wait for the level, bounded.
        let t0 = Instant::now();
        while engine.async_status().level != lunix_iface::space::PressureLevel::Stalled {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the writes never stalled: {:?} (b_max {b_max})",
                engine.async_status()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // The detach, as the daemon runs it: the watchdog starts once the stop
        // got through, and the queue drain waits for the parked write.
        let dog = StallWatchdog::for_stack(&stack, &shared(&stack)).expect("the watchdog");
        let failed = done_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the parked write was failed by the watchdog");
        writer.join().expect("writer");
        dog.stop();
        failed
    });
    assert!(!failed.contains("never stalled"), "{failed}");
    quiesce_in(&stack, detach_mode(Duration::from_millis(500), true)).expect("quiesce");
    let body = shared(&stack).take_outcome().expect("answer");
    assert!(
        matches!(body, DetachBody::LeftToExpire { .. }),
        "an unpublished tail is left to expire: {body:?}"
    );
    assert!(!lease_of(&stack).released);
    drop(engine);
    drop(stack);
    // `LOCK` is free: the volume attaches again.
    w.host.store().clear();
    drop(attach_ok(&w));
}

/// How a write parked for the fence ends.
#[derive(Clone, Copy)]
enum FenceEnd {
    /// The grace runs out: the lease is `Fenced` (EROFS).
    Resolves,
    /// The stall watchdog of the detach (`StallWatchdog::for_stack`) sees the
    /// lease not `Live` and closes; the close bound runs out at once (EIO).
    Watchdog,
    /// As `Watchdog`, with a queue that sleeps on its wake fd and never polls:
    /// the close must wake it.
    WatchdogIdleQueue,
}

/// A write parked for the fence (Fable 55 S7): a lease that ran out on this
/// host's clock parks every write without a deadline; returns the write's
/// status and the detach answer.
fn write_parked_for_the_fence(end: FenceEnd) -> (lunix_iface::block::IoStatus, DetachBody) {
    let jump = JumpClock::new();
    let w = world_on("d-fencing", 0, false, Some(jump.clone()));
    let a = attach_with(&w, |a| {
        a.poll = Duration::from_millis(100);
        a.detach.poll = Duration::from_millis(100);
        a.detach.drain_probe = Duration::from_millis(50);
        a.lease.config.fence_grace = Duration::from_secs(3600);
    });
    // No renewal can land: the lease is not extended behind the jump.
    w.host.store().script(
        OpKind::Put,
        &paths::lease(),
        lunix_s3fault::Calls::Every,
        lunix_s3fault::Fault::Status(503),
    );
    let stack = a.stack;
    let until = AuthorityState::valid_until(shared(&stack).authority())
        .expect("a lease end after the attach");
    let grace = Duration::from_secs(3600);
    jump.jump(until.saturating_sub(stack.clock.monotonic()) + Duration::from_secs(1));
    assert!(
        matches!(
            AuthorityState::fence(shared(&stack).authority()),
            FenceState::Fencing { .. }
        ),
        "the lease must be in its grace, not live and not fenced"
    );
    let engine = Arc::clone(&stack.engine);
    let status = std::thread::scope(|sc| {
        let (done_tx, done_rx) = mpsc::channel();
        // The writer says when its quiet check is over: the watchdog is armed
        // after that, not after a wall-clock guess.
        let (armed_tx, armed_rx) = mpsc::channel::<()>();
        let st = &stack;
        let writer = sc.spawn(move || {
            let mut d = Driver::new(st).expect("driver");
            let status = if matches!(end, FenceEnd::WatchdogIdleQueue) {
                // The request is handed over and the thread sleeps on the
                // queue's wake fd, as a queue thread does.
                let mut pending = d.submit(0, IoOp::Write, 0, CHUNK as u32);
                // Before the watchdog is armed (the test thread arms it when
                // this thread says so) the queue sleeps: a wake that came by itself, at
                // a period, would let the test pass without the watchdog.
                // The submit's own wake may be pending, so the first wait
                // may return; the next one must time out.
                let quiet = (0..2).any(|_| !d.wait_wake(0, Duration::from_millis(100)));
                assert!(
                    quiet,
                    "the queue was woken again and again before the watchdog"
                );
                let _ = armed_tx.send(());
                loop {
                    if let Some((status, _)) = d.finish(&mut pending) {
                        break status;
                    }
                    assert!(
                        d.wait_wake(0, Duration::from_secs(10)),
                        "the sleeping queue was never woken"
                    );
                }
            } else {
                let _ = armed_tx.send(());
                d.write(0, 0, &payload(1, CHUNK as usize), true)
            };
            let _ = done_tx.send(status);
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the write completed while the lease was fencing"
        );
        assert_ne!(
            engine.async_status().level,
            lunix_iface::space::PressureLevel::Stalled,
            "the unsynced bytes are not at B_max: only the fence parks this write"
        );
        armed_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the writer finished its quiet check");
        let mut dog = None;
        match end {
            FenceEnd::Resolves => jump.jump(grace),
            // The detach as the daemon runs it: the watchdog probes, sees a
            // lease that is not `Live`, and closes. No `begin_close` here.
            FenceEnd::Watchdog | FenceEnd::WatchdogIdleQueue => {
                dog =
                    Some(StallWatchdog::for_stack(&stack, &shared(&stack)).expect("the watchdog"));
            }
        }
        let got = done_rx.recv_timeout(Duration::from_secs(10));
        if got.is_err() {
            // Do not hang the scope on a write that was never failed, and do
            // not leave the watchdog thread running either.
            engine.begin_close(Duration::ZERO);
            jump.jump(grace);
            if let Some(dog) = dog.take() {
                dog.stop();
            }
        }
        let got = got.expect("the parked write was failed");
        writer.join().expect("writer");
        if let Some(dog) = dog {
            dog.stop();
        }
        got
    });
    quiesce_in(&stack, detach_mode(Duration::from_millis(500), true)).expect("quiesce");
    let body = shared(&stack).take_outcome().expect("answer");
    assert!(!lease_of(&stack).released);
    (status, body)
}

/// The park ends when the fence resolves, here by the grace running out
/// (`Fenced`: EROFS), and the detach then answers `Fenced` and keeps the lease.
#[test]
fn a_write_parked_for_the_fence_ends_with_the_fence_and_the_detach_keeps_the_lease() {
    let (status, body) = write_parked_for_the_fence(FenceEnd::Resolves);
    assert_eq!(status.errno(), Some(libc::EROFS), "{status:?}");
    assert!(
        matches!(body, DetachBody::Fenced),
        "a fenced lease is never released by the detach: {body:?}"
    );
}

/// Run K P2 (design 3.5): the real watchdog (`for_stack`, no manual
/// `begin_close`) fails a write that
/// still waits for the fence once the bound has run out, with EIO; the lease
/// is still in its grace, so the detach does not answer `Fenced` and keeps the
/// lease.
#[test]
fn a_write_parked_for_the_fence_is_failed_by_the_close_and_the_detach_keeps_the_lease() {
    let (status, body) = write_parked_for_the_fence(FenceEnd::Watchdog);
    assert_eq!(status.errno(), Some(libc::EIO), "{status:?}");
    assert!(
        matches!(body, DetachBody::LeftToExpire { .. }),
        "the unpublished tail is left to expire: {body:?}"
    );
}

/// Fable-kfix SHOULD 1: the same with a queue that never polls (asleep on its
/// wake fd): the watchdog's close wakes it, the write ends with EIO.
#[test]
fn a_sleeping_queue_is_woken_by_the_watchdog_close() {
    let (status, body) = write_parked_for_the_fence(FenceEnd::WatchdogIdleQueue);
    assert_eq!(status.errno(), Some(libc::EIO), "{status:?}");
    assert!(
        matches!(body, DetachBody::LeftToExpire { .. }),
        "the unpublished tail is left to expire: {body:?}"
    );
}

/// Review m16h S8: with no thread to join on, the join runs on the caller's
/// thread (a dropped closure would skip the tier's checkpoint, the renewer's
/// stop and the publisher's drop).
#[test]
fn a_join_with_no_thread_runs_on_the_callers() {
    let ran = Arc::new(AtomicBool::new(false));
    let on = Arc::new(std::sync::Mutex::new(None));
    let (r, o) = (Arc::clone(&ran), Arc::clone(&on));
    NO_THREAD.with(|f| f.set(true));
    let ended = bounded_join("test", Duration::from_secs(5), move || {
        *o.lock().expect("thread") = Some(std::thread::current().id());
        r.store(true, Ordering::SeqCst);
    });
    assert!(ended, "the join ended");
    assert!(ran.load(Ordering::SeqCst), "the join ran");
    assert_eq!(
        *on.lock().expect("thread"),
        Some(std::thread::current().id()),
        "on the caller's thread"
    );
    // The normal path still joins on a helper.
    let ran = Arc::new(AtomicBool::new(false));
    let r = Arc::clone(&ran);
    assert!(bounded_join("test", Duration::from_secs(5), move || {
        r.store(true, Ordering::SeqCst);
    }));
    assert!(ran.load(Ordering::SeqCst));
}

/// Final review S3: a detach helper that panics before it delivers still
/// answers (left to expire), so the slot does not stay `Detaching` until a
/// restart; the lease is not released.
#[test]
fn a_panicking_detach_helper_still_delivers_left_to_expire() {
    let w = world("d-panic", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    sh.test_panic.store(true, Ordering::SeqCst);
    let st = Arc::clone(&a.stack.engine);
    let sh2 = Arc::clone(&sh);
    sh.set_mode(detach_mode(Duration::from_secs(30), true));
    let r = std::thread::spawn(move || RemoteEngine::new(st, sh2).quiesce()).join();
    assert!(r.is_err(), "the helper panicked");
    assert!(sh.detach_finished(), "an answer was delivered on unwind");
    let body = sh.take_outcome().expect("the answer");
    assert!(
        matches!(
            &body,
            DetachBody::LeftToExpire {
                unpublished_bytes: u64::MAX,
                ..
            }
        ),
        "{body:?}"
    );
    assert!(!lease_of(&a.stack).released, "nothing released");
}

/// Review S6, M17 run B: a panic in a pre-release step (before the cut) is
/// caught where it happens: the step counts as not idle, the stops behind it
/// and the cut still run, the answer is delivered (left to expire, not
/// released) and the call returns.
#[test]
fn a_panic_in_a_stop_step_still_delivers_left_to_expire() {
    let w = world("d-step-panic", 0);
    let a = attach_ok(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    sh.add_pre_release_step(
        StopStage::Reaper,
        Box::new(|_| panic!("test: a stop step panics")),
    )
    .expect("the step is registered");
    let behind = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&behind);
    sh.add_pre_release_step(
        StopStage::Evictor,
        Box::new(move |_| {
            seen.store(true, Ordering::SeqCst);
            StepEnd::Idle
        }),
    )
    .expect("the step is registered");
    let st = Arc::clone(&a.stack.engine);
    let sh2 = Arc::clone(&sh);
    sh.set_mode(detach_mode(Duration::from_secs(30), true));
    let r = std::thread::spawn(move || RemoteEngine::new(st, sh2).quiesce()).join();
    assert!(r.is_ok_and(|r| r.is_ok()), "the panic was caught");
    assert!(
        behind.load(Ordering::SeqCst),
        "the stop behind the panic ran"
    );
    assert!(!sh.pre_release_idle(), "a panicking stop is not idle");
    let body = sh.take_outcome().expect("an answer was delivered");
    assert!(
        matches!(&body, DetachBody::LeftToExpire { reason, .. } if reason.contains("did not stop idle")),
        "{body:?}"
    );
    assert!(!lease_of(&a.stack).released, "nothing released");
}

/// An attach whose real remote driver is held at the end of its first step
/// (before the warm-up), so the half is not armed: what a detach that comes
/// early finds. Returns the attach and the gate that lets the driver go on.
fn attach_held_driver(w: &World) -> (crate::stack::BackendAttached, HeldDriver) {
    let held = HeldDriver::default();
    let h = held.clone();
    let mut req = request(w, LeaseMode::Reclaim);
    req.half_hooks.trace = Some(Arc::new(move |step, _| {
        if step == "passfloor" {
            h.reached.store(true, Ordering::SeqCst);
            let t0 = Instant::now();
            while !h.open.load(Ordering::SeqCst) {
                assert!(
                    t0.elapsed() < Duration::from_secs(60),
                    "the hold was never lifted"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }));
    (attach_backend(req).expect("the attach"), held)
}

#[derive(Clone, Default)]
struct HeldDriver {
    reached: Arc<AtomicBool>,
    open: Arc<AtomicBool>,
}

impl HeldDriver {
    /// Waits until the driver stands at the hold, asks it to stop and lets it
    /// go: it ends at its next check without ever arming the half.
    fn stop_it(&self, sh: &RemoteShared) {
        let t0 = Instant::now();
        while !self.reached.load(Ordering::SeqCst) {
            assert!(
                t0.elapsed() < Duration::from_secs(60),
                "the driver never ran"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        sh.cancel_driver();
        self.open.store(true, Ordering::SeqCst);
    }
}

/// M17 B (C1): a detach that comes before the remote driver armed the half
/// releases nothing (the collector did not read what a clean answer would
/// stand on); the answer is left to expire with the reason. The driver is a
/// real one, held before its warm-up: no flag is set by hand.
#[test]
fn a_detach_before_the_half_was_armed_is_left_to_expire() {
    let w = world("d-c1-unarmed", 0);
    let (a, held) = attach_held_driver(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    assert!(!sh.half().is_armed(), "state exists: the driver is held");
    held.stop_it(&sh);
    let st = Arc::clone(&a.stack.engine);
    let sh2 = Arc::clone(&sh);
    sh.set_mode(detach_mode(Duration::from_secs(30), true));
    let r = std::thread::spawn(move || RemoteEngine::new(st, sh2).quiesce()).join();
    assert!(r.is_ok_and(|r| r.is_ok()), "the detach came back");
    let body = sh.take_outcome().expect("an answer was delivered");
    assert!(
        matches!(&body, DetachBody::LeftToExpire { reason, .. } if reason.contains("not armed")),
        "{body:?}"
    );
    assert!(!lease_of(&a.stack).released, "nothing released");
}

/// M6 beats C1: a standing lost-list marker and an unarmed half together
/// answer `NotDurable`, not the bare left-to-expire.
#[test]
fn a_standing_marker_before_the_arm_is_not_durable() {
    let w = world("d-c1-marker", 0);
    let (a, held) = attach_held_driver(&w);
    write_chunks(&a.stack, 1);
    let sh = shared(&a.stack);
    let marker = a.stack.voldir.join(paths::local::state_gc_lost());
    std::fs::create_dir_all(marker.parent().expect("a state dir")).expect("the state dir");
    std::fs::write(&marker, b"").expect("the marker");
    assert!(sh.list_lost(), "state exists: the marker stands");
    held.stop_it(&sh);
    let st = Arc::clone(&a.stack.engine);
    let sh2 = Arc::clone(&sh);
    sh.set_mode(detach_mode(Duration::from_secs(30), true));
    let r = std::thread::spawn(move || RemoteEngine::new(st, sh2).quiesce()).join();
    assert!(r.is_ok_and(|r| r.is_ok()), "the detach came back");
    let body = sh.take_outcome().expect("an answer was delivered");
    assert!(
        matches!(
            body,
            DetachBody::NotDurable {
                list_lost: true,
                ..
            }
        ),
        "{body:?}"
    );
    assert!(!lease_of(&a.stack).released, "nothing released");
}
