//! M6: renewal, loss, release (plan 02, "M6 `lease`").

mod chain_common;
mod lease_common;

use std::time::Duration;

use lease_common::*;
use lunix_format::Epoch;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::lease::{AcquireMode, Released, RenewOutcome};

fn put() -> Select {
    Select::Kind(OpKind::Put)
}

fn get() -> Select {
    Select::Kind(OpKind::Get)
}

#[test]
fn renew_extends_the_validity_from_the_send_time() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let claimed = rig.claim_and_confirm(&h, &a);
        let _ = claimed;
        assert_eq!(a.fence(), FenceState::Live);
        rig.clock.advance(secs(30));
        assert_eq!(a.renew_once(), RenewOutcome::Renewed);
        assert_eq!(
            a.valid_until(),
            Some(secs(110)),
            "{mode:?}: 30 + ttl - allowance"
        );
        let (lease, _) = rig.read_lease().expect("object");
        assert_eq!(lease.deadline.0, BASE_WALL + 30_000 + 90_000);
        assert_eq!(a.stats().renewals, 1);
    }
}

#[test]
fn renew_ambiguous_applied_then_timeout() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.clock.advance(secs(30));
        // The write lands, every retry times out: the read-back settles by bytes.
        h.handle
            .script(put(), "lease", Calls::Nth(1), Fault::AppliedThenTimeout);
        h.handle
            .script(put(), "lease", Calls::Every, Fault::Timeout);
        assert_eq!(a.renew_once(), RenewOutcome::Renewed, "{mode:?}");
        assert_eq!(a.valid_until(), Some(secs(110)));
        // The next renewal swaps from the adopted version.
        h.handle.clear();
        rig.clock.advance(secs(30));
        assert_eq!(a.renew_once(), RenewOutcome::Renewed);
        assert_eq!(a.valid_until(), Some(secs(140)));
    }
}

/// M2: a retry's validity comes from the first send of the bytes that landed.
#[test]
fn renew_retry_validity_is_from_the_first_send() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.clock.advance(secs(30));
        // Attempt 1 (sent at 30 s) lands; its replies and the read-back are lost.
        h.handle
            .script(put(), "lease", Calls::Nth(1), Fault::AppliedThenTimeout);
        h.handle
            .script(put(), "lease", Calls::Every, Fault::Timeout);
        h.handle
            .script(get(), "lease", Calls::Every, Fault::Timeout);
        assert_eq!(a.renew_once(), RenewOutcome::Retry, "{mode:?}: no evidence");
        assert_eq!(a.valid_until(), Some(secs(80)), "nothing extended");
        h.handle.clear();
        rig.clock.advance(secs(5));
        // Attempt 2 (sent at 35 s) meets a 412; the object holds attempt 1's bytes.
        assert_eq!(a.renew_once(), RenewOutcome::Renewed);
        assert_eq!(
            a.valid_until(),
            Some(secs(110)),
            "{mode:?}: 30 + 80, never 35 + 80: the object promises attempt 1's deadline"
        );
    }
}

#[test]
fn renew_lost_fences_immediately() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (h, b) = (rig.host("a"), rig.host("b"));
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        let stolen = rig
            .acquire(&b, floor(1, 0), AcquireMode::Steal)
            .expect("steal");
        assert_eq!(stolen.epoch(), Epoch(3));
        assert_eq!(a.renew_once(), RenewOutcome::Fenced, "{mode:?}");
        assert_eq!(a.fence(), FenceState::Fenced);
        assert_eq!(a.valid_until(), Some(Duration::ZERO));
        assert_eq!(a.stats().fenced_lost, 1);
        // Terminal: nothing more is sent.
        let puts = h.handle.calls(OpKind::Put, "lease");
        assert_eq!(a.renew_once(), RenewOutcome::Fenced);
        assert_eq!(h.handle.calls(OpKind::Put, "lease"), puts);
    }
}

#[test]
fn renew_missing_fences_with_alarm() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.delete_lease();
        assert_eq!(a.renew_once(), RenewOutcome::Fenced, "{mode:?}");
        let st = a.stats();
        assert_eq!(
            (st.fenced_missing, st.fenced_lost),
            (1, 0),
            "the alarm counter"
        );
        assert_eq!(a.fence(), FenceState::Fenced);
    }
}

/// M3: a stale read of our own previous body is not "ours": no adoption.
#[test]
fn renew_412_stale_read_does_not_adopt() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (h, b) = (rig.host("a"), rig.host("b"));
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.acquire(&b, floor(1, 0), AcquireMode::Steal)
            .expect("steal");
        // Not the same millisecond as the acquire: in `integrity` and `plain` the body
        // would be byte-equal to the one a stale read serves.
        rig.clock.advance(secs(30));
        // The bucket serves a's previous lease body to every read.
        h.handle
            .script(get(), "lease", Calls::Every, Fault::StaleGet { back: 1 });
        let r = a.renew_once();
        assert_eq!(
            r,
            RenewOutcome::Retry,
            "{mode:?}: a stale read is no evidence"
        );
        assert_ne!(a.fence(), FenceState::Fenced);
        h.handle.clear();
        assert_eq!(a.renew_once(), RenewOutcome::Fenced, "the truth fences");
    }
}

#[test]
fn renew_refused_is_not_evidence() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let a = rig
        .acquire(&h, floor(1, 0), AcquireMode::Normal)
        .expect("a");
    let _ = rig.claim_and_confirm(&h, &a);
    h.handle
        .script(put(), "lease", Calls::Every, Fault::Status(403));
    assert_eq!(a.renew_once(), RenewOutcome::Retry);
    assert_ne!(a.fence(), FenceState::Fenced);
    assert_eq!(a.stats().renewal_failures, 1);
}

#[test]
fn a_late_success_does_not_revive() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.clock.advance(secs(110));
        assert_eq!(a.fence(), FenceState::Fenced, "{mode:?}: vu 80 + grace 30");
        let puts = h.handle.calls(OpKind::Put, "lease");
        assert_eq!(a.renew_once(), RenewOutcome::Fenced);
        assert_eq!(
            h.handle.calls(OpKind::Put, "lease"),
            puts,
            "nothing is sent"
        );
        assert_eq!(a.fence(), FenceState::Fenced);
    }
}

#[test]
fn a_renewal_in_fencing_returns_to_live() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let h = rig.host("a");
    let a = rig
        .acquire(&h, floor(1, 0), AcquireMode::Normal)
        .expect("a");
    let _ = rig.claim_and_confirm(&h, &a);
    rig.clock.advance(secs(109));
    assert!(
        matches!(a.fence(), FenceState::Fencing { .. }),
        "109 s is Fencing, not Fenced"
    );
    assert_eq!(a.renew_once(), RenewOutcome::Renewed);
    assert_eq!(
        a.fence(),
        FenceState::Live,
        "a successful CAS proves nobody took the lease"
    );
}

#[test]
fn release_confirms_and_fences() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        assert_eq!(a.release(), Released::Confirmed, "{mode:?}");
        let (l, _) = rig.read_lease().expect("object");
        assert!(l.released);
        assert_eq!(l.epoch, a.epoch());
        assert_eq!(a.fence(), FenceState::Fenced, "no write after a release");
        assert_eq!(
            a.release(),
            Released::NotConfirmed,
            "a second release sends nothing"
        );
    }
}

#[test]
fn release_failure_tolerated() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        h.handle
            .script(put(), "lease", Calls::Every, Fault::Status(500));
        assert_eq!(a.release(), Released::NotConfirmed, "{mode:?}");
        assert!(
            !rig.read_lease().expect("object").0.released,
            "the lease just expires"
        );
        // Superseded: a release after a steal is tolerated too.
        let rig = Rig::new(mode);
        let (h, b) = (rig.host("a"), rig.host("b"));
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.acquire(&b, floor(1, 0), AcquireMode::Steal)
            .expect("steal");
        assert_eq!(a.release(), Released::NotConfirmed);
        assert!(
            !rig.read_lease().expect("object").0.released,
            "b's lease untouched"
        );
    }
}

/// Opus MUST, Fable S4: two callers of `renew_once` do not judge each other's attempt.
#[test]
fn renew_once_with_two_overlapping_callers() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        h.handle.script(
            put(),
            "lease",
            Calls::Every,
            Fault::Latency(lunix_s3fault::Latency::Fixed(Duration::from_millis(3))),
        );
        for round in 0..30 {
            rig.clock.advance(secs(30));
            let barrier = std::sync::Barrier::new(2);
            let (x, y) = std::thread::scope(|s| {
                let t1 = s.spawn(|| {
                    barrier.wait();
                    a.renew_once()
                });
                let t2 = s.spawn(|| {
                    barrier.wait();
                    a.renew_once()
                });
                (t1.join().expect("first"), t2.join().expect("second"))
            });
            assert_eq!(
                (x, y),
                (RenewOutcome::Renewed, RenewOutcome::Renewed),
                "{mode:?} round {round}"
            );
            assert_eq!(
                a.fence(),
                FenceState::Live,
                "{mode:?} round {round}: no false fence"
            );
        }
    }
}

/// Opus S7: a read that lags two versions behind is a stale read, not a loss.
#[test]
fn renew_a_read_two_versions_back_is_no_evidence() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (h, b) = (rig.host("a"), rig.host("b"));
        let a = rig
            .acquire(&h, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.clock.advance(secs(30));
        assert_eq!(a.renew_once(), RenewOutcome::Renewed);
        rig.acquire(&b, floor(1, 0), AcquireMode::Steal)
            .expect("steal");
        rig.clock.advance(secs(30));
        // Every read serves a's acquire body: two versions behind the stolen lease.
        h.handle
            .script(get(), "lease", Calls::Every, Fault::StaleGet { back: 2 });
        assert_eq!(a.renew_once(), RenewOutcome::Retry, "{mode:?}");
        assert_ne!(a.fence(), FenceState::Fenced);
        h.handle.clear();
        assert_eq!(a.renew_once(), RenewOutcome::Fenced);
    }
}
