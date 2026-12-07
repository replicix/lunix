//! M6: acquire (plan 02, "M6 `lease`"), in the three crypto modes.

mod chain_common;
mod lease_common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lease_common::*;
use lunix_format::{Epoch, TimeMs};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::lease::{AcquireError, AcquireMode, AuditEvent, Released};

#[test]
fn acquire_fresh() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let a = rig
            .acquire(&h, floor(3, 5), AcquireMode::Normal)
            .expect("acquire");
        assert_eq!(a.epoch(), Epoch(6), "{mode:?}: max(chain, pins) + 1");
        assert_eq!(a.fence(), FenceState::Claiming, "{mode:?}");
        assert_eq!(
            a.valid_until(),
            Some(secs(80)),
            "{mode:?}: sent + ttl - allowance"
        );
        let (lease, _) = rig.read_lease().expect("object");
        assert_eq!(lease.epoch, Epoch(6));
        assert_eq!(lease.host, "a");
        assert!(!lease.released);
        assert_eq!(lease.deadline, TimeMs(BASE_WALL + 90_000));
        assert_eq!(h.own.load().expect("own"), Some(6), "the proof is written");
    }
}

#[test]
fn acquire_held_fails_fast() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        let err = rig
            .acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect_err("held");
        assert!(
            matches!(&err, AcquireError::LeaseHeld { host, epoch, .. } if host == "a" && *epoch == Epoch(1)),
            "{mode:?}: {err}"
        );
        assert_eq!(rig.clock.sleepers(), 0, "fails fast: no sleep");
        assert_eq!(b.own.load().expect("own"), None, "b wrote nothing");
        assert_eq!(b.handle.calls(OpKind::Put, "lease"), 0);
    }
}

#[test]
fn acquire_released() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        let first = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        assert_eq!(first.release(), Released::Confirmed);
        assert!(rig.read_lease().expect("object").0.released);
        let second = rig
            .acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect("b at once");
        assert_eq!(second.epoch(), Epoch(2), "{mode:?}");
        assert_eq!(rig.clock.sleepers(), 0);
    }
}

#[test]
fn acquire_expiry_is_strictly_past_deadline_plus_allowance() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        rig.clock.advance(Duration::from_millis(100_000));
        let held = rig.acquire(&b, floor(0, 0), AcquireMode::Normal);
        assert!(
            matches!(held, Err(AcquireError::LeaseHeld { .. })),
            "{mode:?}: at deadline + allowance"
        );
        rig.clock.advance(Duration::from_millis(1));
        let got = rig
            .acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect("one ms later");
        assert_eq!(got.epoch(), Epoch(2));
    }
}

#[test]
fn acquire_wait_until_deadline_plus_allowance() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        let done = Arc::new(AtomicBool::new(false));
        let handle = b.handle.clone();
        let spent = std::thread::scope(|s| {
            let t = s.spawn(|| {
                let r = rig.acquire(&b, floor(0, 0), AcquireMode::Wait { max: secs(300) });
                done.store(true, Ordering::SeqCst);
                r
            });
            let spent = drive(&rig.clock, &handle, secs(5), &done, 100);
            let got = t.join().expect("waiter").expect("acquired");
            assert_eq!(got.epoch(), Epoch(2));
            spent
        });
        // The poll is 5 s; the lease is takeable strictly after 100 s.
        assert_eq!(
            spent, 105,
            "{mode:?}: waited to the first poll past deadline + allowance"
        );
    }
}

#[test]
fn acquire_wait_gives_up_at_max() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let (a, b) = (rig.host("a"), rig.host("b"));
    rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
        .expect("a");
    let done = Arc::new(AtomicBool::new(false));
    let handle = b.handle.clone();
    std::thread::scope(|s| {
        let t = s.spawn(|| {
            let r = rig.acquire(&b, floor(0, 0), AcquireMode::Wait { max: secs(20) });
            done.store(true, Ordering::SeqCst);
            r
        });
        let spent = drive(&rig.clock, &handle, secs(5), &done, 100);
        let err = t.join().expect("waiter").expect_err("held");
        assert!(matches!(err, AcquireError::LeaseHeld { .. }), "{err}");
        assert_eq!(spent, 20);
    });
}

#[test]
fn stale_lease_replay_rejected() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b, c) = (rig.host("a"), rig.host("b"), rig.host("c"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("epoch 1");
        rig.clock.advance(secs(101));
        rig.acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect("epoch 2");
        // The bucket serves the sealed epoch-1 lease again, after epoch 2 exists.
        c.handle.script(
            Select::Kind(OpKind::Get),
            "lease",
            Calls::Nth(1),
            Fault::StaleGet { back: 1 },
        );
        let err = rig
            .acquire(&c, floor(2, 0), AcquireMode::Normal)
            .expect_err("rollback evidence");
        assert!(
            matches!(&err, AcquireError::LeaseStale { lease_epoch, floor } if *lease_epoch == Epoch(1) && *floor == Epoch(2)),
            "{mode:?}: {err}"
        );
        // The current lease is below pins.max_epoch: stale as well.
        let err = rig
            .acquire(&c, floor(0, 7), AcquireMode::Normal)
            .expect_err("below the pin");
        assert!(
            matches!(err, AcquireError::LeaseStale { .. }),
            "{mode:?}: {err}"
        );
        // A steal does not override rollback evidence, and nothing is audited.
        let err = rig
            .acquire(&c, floor(0, 7), AcquireMode::Steal)
            .expect_err("steal does not override");
        assert!(matches!(err, AcquireError::LeaseStale { .. }), "{err}");
        assert!(c.audit.events.lock().expect("lock").is_empty());
        assert_eq!(c.own.load().expect("own"), None);
    }
}

#[test]
fn acquire_failed_cas_then_retry_is_not_stale() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("epoch 1");
        rig.clock.advance(secs(101));
        // b's CAS is refused (a 403): lease-own says 2 but the lease is still 1.
        b.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Nth(1),
            Fault::Status(403),
        );
        let err = rig
            .acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect_err("refused");
        assert!(matches!(err, AcquireError::Store(_)), "{mode:?}: {err}");
        assert_eq!(b.own.load().expect("own"), Some(2));
        // The retry must not call the lease it just failed to replace stale.
        let got = rig
            .acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect("the retry is not LeaseStale");
        assert_eq!(
            got.epoch(),
            Epoch(3),
            "lease-own raises the minted epoch only"
        );
    }
}

#[test]
fn lease_deleted_epoch_not_reused() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        let first = rig
            .acquire(&a, floor(1, 0), AcquireMode::Normal)
            .expect("epoch 2");
        let claimed = rig.claim(&a, &first);
        drop(claimed);
        rig.delete_lease();
        // Same host: its own record raises the epoch even with no chain news.
        let again = rig
            .acquire(&a, floor(1, 0), AcquireMode::Normal)
            .expect("a again");
        assert_eq!(again.epoch(), Epoch(3), "{mode:?}: lease-own");
        rig.delete_lease();
        // Another host learns the epoch from the chain's EPOCH commit (floor 2).
        let other = rig
            .acquire(&b, floor(2, 0), AcquireMode::Normal)
            .expect("b");
        assert_eq!(other.epoch(), Epoch(3), "{mode:?}: chain epoch");
    }
}

#[test]
fn lease_deleted_two_claimants_same_epoch() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        let first = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        rig.delete_lease();
        let second = rig
            .acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect("b");
        assert_eq!(
            first.epoch(),
            second.epoch(),
            "{mode:?}: both computed the same epoch"
        );
        // The loser uploaded nothing but the lease; its first renewal is fenced.
        assert_eq!(
            lunix_sync::lease::RenewOutcome::Fenced,
            first.renew_once(),
            "{mode:?}"
        );
        assert_eq!(first.fence(), FenceState::Fenced);
        assert_eq!(
            second.renew_once(),
            lunix_sync::lease::RenewOutcome::Renewed
        );
        assert!(rig.env.stored(0).is_none(), "no commit was uploaded");
    }
}

#[test]
fn reclaim_needs_local_proof() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let a = rig.host("a");
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("epoch 1");
        // The same host string on another node: no proof, so no reclaim.
        let moved = rig.host("a");
        let err = rig
            .acquire(&moved, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("no proof");
        assert!(
            matches!(err, AcquireError::LeaseHeld { .. }),
            "{mode:?}: {err}"
        );
        // The restart of the same host has the record; without the flag it still waits.
        let err = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect_err("no flag");
        assert!(matches!(err, AcquireError::LeaseHeld { .. }), "{err}");
        let got = rig
            .acquire(&a, floor(0, 0), AcquireMode::Reclaim)
            .expect("proof and flag");
        assert_eq!(got.epoch(), Epoch(2));
        assert_eq!(rig.clock.sleepers(), 0);
    }
}

#[test]
fn epoch_exhausted() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let a = rig.host("a");
        let top = (1u64 << 24) - 1;
        let err = rig
            .acquire(&a, floor(0, top - 1), AcquireMode::Normal)
            .expect_err("2^24 - 1 is never minted");
        assert!(
            matches!(err, AcquireError::EpochExhausted { epoch } if epoch == Epoch(top)),
            "{mode:?}: {err}"
        );
        assert_eq!(
            a.handle.calls(OpKind::Put, "lease"),
            0,
            "refused before any write"
        );
        assert_eq!(a.own.load().expect("own"), None);
        let ok = rig
            .acquire(&a, floor(0, top - 2), AcquireMode::Normal)
            .expect("2^24 - 2 is the largest");
        assert_eq!(ok.epoch(), Epoch(top - 1));
    }
}

#[test]
fn steal_audited() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        // An audit log that is down: the steal does not happen.
        b.audit.fail.store(true, Ordering::SeqCst);
        let err = rig
            .acquire(&b, floor(0, 0), AcquireMode::Steal)
            .expect_err("unaudited");
        assert!(matches!(err, AcquireError::Audit(_)), "{mode:?}: {err}");
        assert_eq!(rig.read_lease().expect("object").0.host, "a");
        assert_eq!(b.own.load().expect("own"), None);
        b.audit.fail.store(false, Ordering::SeqCst);
        let got = rig
            .acquire(&b, floor(0, 0), AcquireMode::Steal)
            .expect("steal");
        assert_eq!(got.epoch(), Epoch(2));
        let events = b.audit.events.lock().expect("lock").clone();
        assert_eq!(
            events,
            vec![
                AuditEvent::StealIntent {
                    from_host: "a".to_owned(),
                    from_epoch: Epoch(1),
                    new_epoch: Epoch(2)
                },
                AuditEvent::StealDone {
                    new_epoch: Epoch(2),
                    won: true
                }
            ],
            "{mode:?}: intent before the CAS, result after"
        );
    }
}

/// Every outcome of the acquire CAS and its read-back (the table of the module docs).
#[test]
fn acquire_cas_outcomes() {
    for mode in MODES {
        // 412 (a lost race, here injected), 404 on If-Match, and a 409: the loop reads again.
        for fault in [Fault::Status(412), Fault::Status(404), Fault::Status(409)] {
            let rig = Rig::new(mode);
            let (a, b) = (rig.host("a"), rig.host("b"));
            rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
                .expect("a");
            rig.clock.advance(secs(101));
            b.handle
                .script(Select::Kind(OpKind::Put), "lease", Calls::Nth(1), fault);
            let got = rig
                .acquire(&b, floor(0, 0), AcquireMode::Normal)
                .unwrap_or_else(|e| panic!("{mode:?} {fault:?}: {e}"));
            // A 409 is retried inside the CAS (epoch 2); after a 412 or a 404 the
            // loop reads again and mints above its own record of the failed attempt.
            let want = if fault == Fault::Status(409) { 2 } else { 3 };
            assert_eq!(got.epoch(), Epoch(want), "{mode:?} {fault:?}");
        }
        // A create whose response was lost: the backend's retry reads our own
        // bytes back (rule 11) and wins.
        let rig = Rig::new(mode);
        let a = rig.host("a");
        a.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Nth(1),
            Fault::AppliedThenTimeout,
        );
        let got = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("lost response");
        assert_eq!(got.epoch(), Epoch(1));
        // The write landed and every retry times out: the acquire settles by
        // reading the object back and comparing bytes.
        let rig = Rig::new(mode);
        let a = rig.host("a");
        a.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Nth(1),
            Fault::AppliedThenTimeout,
        );
        a.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Timeout,
        );
        let got = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("settled by the read-back");
        assert_eq!(got.epoch(), Epoch(1), "{mode:?}");
        assert_eq!(
            got.valid_until(),
            Some(secs(80)),
            "validity from the send time"
        );
        // Never applied and timing out: nothing is installed, the rounds run out.
        let rig = Rig::new(mode);
        let a = rig.host("a");
        a.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Timeout,
        );
        let err = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect_err("never applied");
        assert!(
            matches!(err, AcquireError::Ambiguous { .. }),
            "{mode:?}: {err}"
        );
        assert!(rig.read_lease().is_none());
    }
}

#[test]
fn config_must_leave_room_for_a_renewal() {
    let rig = Rig::new(lunix_format::CryptoMode::Plain);
    let a = rig.host("a");
    let cfg = lunix_sync::lease::LeaseConfig {
        renew: secs(80),
        ..Default::default()
    };
    let err = rig
        .acquirer_with(&a, cfg)
        .acquire(floor(0, 0), AcquireMode::Normal, &a.own, &a.audit)
        .expect_err("renew is too slow");
    assert!(matches!(err, AcquireError::Config(_)), "{err}");
}
