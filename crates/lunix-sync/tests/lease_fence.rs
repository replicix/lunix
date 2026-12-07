//! M6: the fence state machine, the tokens, the renewer thread.

mod chain_common;
mod lease_common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lease_common::*;
use lunix_format::{CommitSeq, Epoch, TimeMs, WriteSeq};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::chain::TokenError;
use lunix_sync::lease::{AcquireMode, FenceDenied, RenewOutcome, STOP_SLICE};

fn live(rig: &Rig, h: &Host) -> (lunix_sync::lease::Authority, lunix_sync::chain::Claimed) {
    let a = rig
        .acquire(h, floor(1, 0), AcquireMode::Normal)
        .expect("acquire");
    let c = rig.claim_and_confirm(h, &a);
    (a, c)
}

/// Partition (no renewal can be sent): the boundaries to the second on the virtual clock.
#[test]
fn partition_exact_boundaries() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let (a, _c) = live(&rig, &h);
        assert_eq!(a.fence(), FenceState::Live);
        rig.clock.advance(Duration::from_millis(79_999));
        assert_eq!(
            a.fence(),
            FenceState::Live,
            "{mode:?}: ttl - allowance - 1 ms"
        );
        rig.clock.advance(Duration::from_millis(1));
        assert_eq!(
            a.fence(),
            FenceState::Fencing { since: secs(80) },
            "{mode:?}: at 80 s"
        );
        assert!(!a.fence().admits_writes());
        rig.clock.advance(Duration::from_millis(29_999));
        assert_eq!(
            a.fence(),
            FenceState::Fencing { since: secs(80) },
            "one ms before the grace ends"
        );
        // Heal during Fencing: Live again, validity from the send time of the renewal.
        assert_eq!(a.renew_once(), RenewOutcome::Renewed);
        assert_eq!(a.fence(), FenceState::Live);
        assert_eq!(
            a.valid_until(),
            Some(Duration::from_millis(109_999 + 80_000))
        );
        // A second partition runs out: Fenced at + fence_grace, and heal does not help.
        rig.clock.advance(secs(80));
        assert!(matches!(a.fence(), FenceState::Fencing { .. }));
        rig.clock.advance(secs(30));
        assert_eq!(a.fence(), FenceState::Fenced, "{mode:?}");
        let puts = h.handle.calls(OpKind::Put, "lease");
        assert_eq!(a.renew_once(), RenewOutcome::Fenced, "heal after Fenced");
        assert_eq!(a.fence(), FenceState::Fenced);
        assert_eq!(h.handle.calls(OpKind::Put, "lease"), puts);
    }
}

#[test]
fn claiming_is_not_live_until_confirmed() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        assert_eq!(a.fence(), FenceState::Claiming);
        assert!(!a.fence().admits_writes());
        let claimed = rig.claim(&h, &a);
        // The token exists but the authority did not hear of it: still closed.
        assert_eq!(
            claimed.token().check(&chain_common::volume_uuid(), &a),
            Err(TokenError::NotConfirmed)
        );
        assert_eq!(
            a.delete_fence(claimed.token()),
            Err(FenceDenied::Token(TokenError::NotConfirmed))
        );
        a.confirm(claimed.token()).expect("confirm");
        assert_eq!(a.fence(), FenceState::Live);
        // Fencing keeps its Claiming flag off after a renewal.
        rig.clock.advance(secs(85));
        assert!(matches!(a.fence(), FenceState::Fencing { .. }));
        assert_eq!(a.renew_once(), RenewOutcome::Renewed);
        assert_eq!(a.fence(), FenceState::Live);
    }
}

#[test]
fn a_claiming_owner_returns_to_claiming_not_live_after_fencing() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let a = rig
        .acquire(&h, floor(1, 0), AcquireMode::Normal)
        .expect("a");
    rig.clock.advance(secs(85));
    assert!(matches!(a.fence(), FenceState::Fencing { .. }));
    assert_eq!(a.renew_once(), RenewOutcome::Renewed);
    assert_eq!(
        a.fence(),
        FenceState::Claiming,
        "the model's Fencing -> Claiming"
    );
}

#[test]
fn confirm_and_delete_fence_check_the_token() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (h, b) = (rig.host("a"), rig.host("b"));
        let (a, claimed) = live(&rig, &h);
        // A token of another epoch confirms nothing.
        rig.clock.advance(secs(101));
        let second = rig
            .acquire(&b, floor(2, 0), AcquireMode::Normal)
            .expect("b takes over");
        assert_eq!(
            second.confirm(claimed.token()),
            Err(FenceDenied::Token(TokenError::EpochMismatch {
                token: a.epoch().0,
                live: second.epoch().0
            })),
            "{mode:?}"
        );
        // The fence: epoch and validity, only for Live.
        let (rig, h) = {
            let rig = Rig::new(mode);
            let h = rig.host("a");
            (rig, h)
        };
        let (a, claimed) = live(&rig, &h);
        let fence = a.delete_fence(claimed.token()).expect("live");
        assert_eq!((fence.epoch, fence.valid_until), (a.epoch(), secs(80)));
        rig.clock.advance(secs(85));
        assert_eq!(
            a.delete_fence(claimed.token()),
            Err(FenceDenied::NotLive),
            "Fencing: no new delete fence"
        );
        rig.clock.advance(secs(30));
        assert_eq!(
            a.delete_fence(claimed.token()),
            Err(FenceDenied::Token(TokenError::NotLive))
        );
        // Fenced cannot be confirmed.
        assert_eq!(a.confirm(claimed.token()), Err(FenceDenied::NotLive));
    }
}

#[test]
fn note_commit_lost_fences_on_equal_or_higher_only() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let (a, _c) = live(&rig, &h);
    let own = a.epoch();
    a.note_commit_lost(Epoch(own.0 - 1));
    assert_eq!(
        a.fence(),
        FenceState::Live,
        "a lower-epoch occupant is not fencing"
    );
    a.note_commit_lost(own);
    assert_eq!(a.fence(), FenceState::Fenced, "a same-epoch rival");
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let (a, _c) = live(&rig, &h);
    a.note_commit_lost(Epoch(a.epoch().0 + 5));
    assert_eq!(a.fence(), FenceState::Fenced, "a successor");
    assert_eq!(a.stats().fenced_commit_lost, 1);
}

#[test]
fn tip_and_published_setters_only_rise() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let (a, _c) = live(&rig, &h);
    assert_eq!((a.authority_tip(), a.published_cut_seq()), (None, None));
    a.note_tip(CommitSeq(7));
    a.note_tip(CommitSeq(3));
    a.note_published(WriteSeq(0));
    assert_eq!(a.authority_tip(), Some(CommitSeq(7)));
    assert_eq!(a.published_cut_seq(), Some(WriteSeq(0)));
}

/// The state read takes no lock: it works while the writer mutex is held.
#[test]
fn fence_state_is_lock_free_read() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let (a, c) = live(&rig, &h);
    let done = Arc::new(AtomicBool::new(false));
    a.__hold_writer(|| {
        std::thread::scope(|s| {
            let t = s.spawn(|| {
                let seen = (
                    a.fence(),
                    a.valid_until(),
                    a.epoch(),
                    a.authority_tip(),
                    a.published_cut_seq(),
                    a.delete_fence(c.token()).is_ok(),
                    a.last_valid_until(),
                );
                done.store(true, Ordering::SeqCst);
                seen
            });
            // If a reader took the writer lock this join would never return.
            let seen = t.join().expect("reader");
            assert_eq!(seen.0, FenceState::Live);
            assert!(seen.5);
        });
    });
    assert!(done.load(Ordering::SeqCst));
}

/// S8: readers across the grace boundary while renewals fail and then heal: `Fenced`
/// is never followed by another state, `Live` never shows before `confirm`, and a
/// renewal after `Fenced` does not revive.
#[test]
fn fence_readers_never_see_fenced_revive_or_live_before_confirm() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let stop = AtomicBool::new(false);
        let saw_fenced = AtomicBool::new(false);
        let reads = AtomicU64::new(0);
        // Renewals are refused (a 403: fast, not evidence) across the whole window.
        h.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Status(403),
        );
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let mut fenced = false;
                    while !stop.load(Ordering::SeqCst) {
                        let st = a.fence();
                        assert_ne!(st, FenceState::Live, "{mode:?}: never confirmed");
                        if fenced {
                            assert_eq!(st, FenceState::Fenced, "{mode:?}: Fenced is terminal");
                        }
                        if st == FenceState::Fenced {
                            fenced = true;
                            saw_fenced.store(true, Ordering::SeqCst);
                        }
                        reads.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
            rig.clock.advance(Duration::from_millis(108_000));
            for _ in 0..40 {
                rig.clock.advance(Duration::from_millis(100));
                let _ = a.renew_once();
            }
            // Healed, after the grace: a success must not revive the owner.
            h.handle.clear();
            assert_eq!(a.renew_once(), RenewOutcome::Fenced, "{mode:?}");
            // Give the readers a few more looks at the terminal state.
            let seen = reads.load(Ordering::SeqCst);
            while reads.load(Ordering::SeqCst) < seen + 1000 {
                std::thread::yield_now();
            }
            stop.store(true, Ordering::SeqCst);
        });
        assert!(
            saw_fenced.load(Ordering::SeqCst),
            "{mode:?}: the boundary was crossed"
        );
        assert_eq!(a.fence(), FenceState::Fenced);
    }
}

#[test]
fn the_waker_hears_confirm_and_fenced() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let a = rig
        .acquire(&h, floor(1, 0), AcquireMode::Normal)
        .expect("a");
    let n = Arc::new(AtomicU64::new(0));
    let n2 = n.clone();
    assert!(a.set_waker(Arc::new(move || {
        n2.fetch_add(1, Ordering::SeqCst);
    })));
    assert!(!a.set_waker(Arc::new(|| {})), "set once");
    let c = rig.claim(&h, &a);
    a.confirm(c.token()).expect("confirm");
    assert_eq!(n.load(Ordering::SeqCst), 1);
    a.note_commit_lost(a.epoch());
    assert_eq!(n.load(Ordering::SeqCst), 2);
}

fn wait_asleep(rig: &Rig, renewals: &lunix_sync::lease::Authority, want: u64) {
    for _ in 0..200_000_000u64 {
        if renewals.stats().renewals >= want && rig.clock.sleepers() == 1 {
            return;
        }
        std::thread::yield_now();
    }
    panic!("the renewer did not reach {want} renewals and sleep");
}

/// Stops the renewer; its sleeps are on virtual time, so the clock is advanced meanwhile.
fn stop_renewer(rig: &Rig, a: &lunix_sync::lease::Authority) {
    let finished = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            a.stop_renewer();
            finished.store(true, Ordering::SeqCst);
        });
        let mut spins = 0u64;
        while !finished.load(Ordering::SeqCst) {
            rig.clock.advance(Duration::from_millis(50));
            std::thread::yield_now();
            spins += 1;
            assert!(spins < 10_000_000, "the renewer did not stop");
        }
    });
}

/// Waits until the renewer thread has seen the last `advance` and sleeps again.
fn settle_renewer(rig: &Rig, wakes_before: usize) {
    for _ in 0..200_000_000u64 {
        if rig.clock.sleeps_ended() > wakes_before && rig.clock.sleepers() == 1 {
            return;
        }
        std::thread::yield_now();
    }
    panic!("the renewer did not wake and sleep again");
}

#[test]
fn the_renewer_renews_every_renew_and_stops() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let (a, _c) = live(&rig, &h);
        a.start_renewer().expect("start");
        assert!(a.start_renewer().is_err(), "one renewer");
        wait_asleep(&rig, &a, 1);
        for sec in 1..=180u64 {
            let wakes = rig.clock.sleeps_ended();
            rig.clock.advance(secs(1));
            settle_renewer(&rig, wakes);
            // One at the start, then exactly one every 30 s of the monotonic clock.
            assert_eq!(a.stats().renewals, 1 + sec / 30, "{mode:?}: at {sec} s");
            assert_eq!(a.fence(), FenceState::Live, "{mode:?}: at {sec} s");
        }
        stop_renewer(&rig, &a);
    }
}

#[test]
fn the_renewer_renews_at_once_when_the_wall_clock_runs_ahead() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let (a, _c) = live(&rig, &h);
    a.start_renewer().expect("start");
    wait_asleep(&rig, &a, 1);
    // A paused guest: the wall clock jumped 25 s while the monotonic one did not.
    let wall = rig.clock.now();
    rig.clock.set_wall(TimeMs(wall.0 + 25_000));
    rig.clock.advance(STOP_SLICE);
    wait_asleep(&rig, &a, 2);
    assert_eq!(
        a.fence(),
        FenceState::Live,
        "renewed at once, long before it was due"
    );
    assert!(a.stats().renewals >= 2);
    stop_renewer(&rig, &a);
}

/// N6: the jump cuts the validity at once; a failing renewal leaves `Fencing` visible.
#[test]
fn a_wall_clock_jump_is_fencing_until_a_renewal_wins() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let (a, _c) = live(&rig, &h);
    a.start_renewer().expect("start");
    wait_asleep(&rig, &a, 1);
    h.handle.script(
        Select::Kind(OpKind::Put),
        "lease",
        Calls::Every,
        Fault::Status(403),
    );
    let wall = rig.clock.now();
    rig.clock.set_wall(TimeMs(wall.0 + 25_000));
    let wakes = rig.clock.sleeps_ended();
    rig.clock.advance(STOP_SLICE);
    settle_renewer(&rig, wakes);
    assert!(
        matches!(a.fence(), FenceState::Fencing { .. }),
        "the jump beyond the allowance cut the validity: {:?}",
        a.fence()
    );
    h.handle.clear();
    let wakes = rig.clock.sleeps_ended();
    rig.clock.advance(secs(5));
    settle_renewer(&rig, wakes);
    assert_eq!(a.fence(), FenceState::Live, "the retry won");
    stop_renewer(&rig, &a);
}

/// S1: an attempt from before the jump must not undo the cut.
#[test]
fn a_pre_jump_attempt_does_not_undo_the_curtail() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let (a, _c) = live(&rig, &h);
        rig.clock.advance(secs(30));
        // Attempt 1 lands; its answer and the read-back are lost.
        h.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Nth(1),
            Fault::AppliedThenTimeout,
        );
        h.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Timeout,
        );
        h.handle.script(
            Select::Kind(OpKind::Get),
            "lease",
            Calls::Every,
            Fault::Timeout,
        );
        assert_eq!(a.renew_once(), RenewOutcome::Retry);
        h.handle.clear();
        // The guest was paused for 200 s: the renewer's probe saw the jump.
        a.note_wall_jump(secs(200));
        assert!(matches!(a.fence(), FenceState::Fencing { .. }), "{mode:?}");
        // The retry meets our own attempt-1 bytes: adopted, but it grants nothing.
        assert_eq!(a.renew_once(), RenewOutcome::Renewed);
        assert!(
            matches!(a.fence(), FenceState::Fencing { .. }),
            "{mode:?}: a pre-jump body does not extend: {:?}",
            a.fence()
        );
        rig.clock.advance(secs(1));
        assert_eq!(
            a.renew_once(),
            RenewOutcome::Renewed,
            "a body sealed after the jump does"
        );
        assert_eq!(a.fence(), FenceState::Live);
    }
}
use lunix_iface::clock::Clock;
