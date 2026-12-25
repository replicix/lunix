//! M6: acquire (plan 02, "M6 `lease`"), in the three crypto modes.

mod chain_common;
mod lease_common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lease_common::*;
use lunix_format::lease::Lease;
use lunix_format::{Epoch, ObjectKind, TimeMs};
use lunix_iface::crypto::MetaCodec;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::lease::{AcquireError, AcquireMode, AuditEvent, Released, StealResult};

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
        assert_eq!(
            h.own.load().expect("own").max_epoch(),
            6,
            "the proof is written"
        );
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
        assert_eq!(b.own.load().expect("own").max_epoch(), 0, "b wrote nothing");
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
        assert_eq!(c.own.load().expect("own").max_epoch(), 0);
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
        assert_eq!(b.own.load().expect("own").max_epoch(), 2);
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
            .acquire(&a, floor(1, 0), AcquireMode::Normal)
            .expect("a");
        rig.delete_lease();
        let second = rig
            .acquire(&b, floor(1, 0), AcquireMode::Normal)
            .expect("b");
        assert_eq!(
            first.epoch(),
            second.epoch(),
            "{mode:?}: both computed the same epoch"
        );
        // The EPOCH slot decides: the first claim creates it, the other is Fenced at
        // its own epoch and has uploaded nothing.
        let won = rig.try_claim(&a, &first).expect("a takes the slot");
        let lost = rig.try_claim(&b, &second).expect_err("b loses it");
        assert!(
            matches!(lost, lunix_sync::chain::ClaimError::Fenced { observed_epoch } if observed_epoch == second.epoch()),
            "{mode:?}: {lost:?}"
        );
        assert!(rig.env.stored(4).is_some(), "one EPOCH commit");
        assert!(
            rig.env.stored(5).is_none(),
            "and no other: the loser wrote nothing"
        );
        // The loser's authority learns it from the claim; the winner's lease is not b's.
        second.note_commit_lost(second.epoch());
        assert_eq!(second.fence(), FenceState::Fenced);
        assert_eq!(
            first.renew_once(),
            lunix_sync::lease::RenewOutcome::Fenced,
            "the lease object is b's"
        );
        drop(won);
    }
}

/// R1: a same-named twin that recreates our epoch with a clock behind ours is a
/// twin, not a lagging read of our own body: fenced at the first renewal.
#[test]
fn lease_deleted_same_host_twin_with_a_slow_clock_fences_at_the_first_renewal() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, t) = (rig.host("a"), rig.host("a"));
        let first = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        rig.delete_lease();
        // The twin's wall clock is 5 s behind: its body has an older deadline.
        let slow: Arc<dyn lunix_iface::clock::Clock> = Arc::new(
            lunix_iface::clock::ManualClock::new(TimeMs(BASE_WALL - 5_000)),
        );
        let twin = rig
            .acquirer_on(&t, lunix_sync::lease::LeaseConfig::default(), slow)
            .acquire(floor(0, 0), AcquireMode::Normal, t.own.clone(), &t.audit)
            .expect("the twin creates the deleted lease");
        assert_eq!(first.epoch(), twin.epoch(), "{mode:?}");
        rig.clock.advance(secs(30));
        assert_eq!(
            first.renew_once(),
            lunix_sync::lease::RenewOutcome::Fenced,
            "{mode:?}: a body that is not in our record is not a lagging read"
        );
    }
}

/// Fable M-1: a lease of another node with the same epoch is not ours.
#[test]
fn reclaim_after_failed_attempt_does_not_take_a_twins_lease() {
    for mode in MODES {
        let rig = Rig::new(mode);
        // Node 1 and node 2 run the same host string, each with its own record.
        let (n1, n2) = (rig.host("a"), rig.host("a"));
        let held = rig
            .acquire(&n1, floor(0, 0), AcquireMode::Normal)
            .expect("epoch 1");
        // The restart on node 1 reclaims: the CAS never applies (a kill at before_cas
        // is the same for the record).
        n1.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Status(403),
        );
        rig.acquire(&n1, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("the CAS is refused");
        assert_eq!(
            n1.own.load().expect("own").max_epoch(),
            2,
            "{mode:?}: epoch 2 was attempted"
        );
        n1.handle.clear();
        // Epoch 1 expires; the pod on node 2 mints epoch 2 and is the owner.
        rig.clock.advance(secs(101));
        drop(held);
        let w = rig
            .acquire(&n2, floor(0, 0), AcquireMode::Normal)
            .expect("W takes epoch 2");
        assert_eq!(w.epoch(), Epoch(2));
        // Node 1 comes back with --reclaim: same host, same epoch in its record, but
        // not a body it wrote.
        let err = rig
            .acquire(&n1, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("a twin's lease is not ours");
        assert!(
            matches!(err, AcquireError::LeaseHeld { epoch, .. } if epoch == Epoch(2)),
            "{mode:?}: {err}"
        );
        assert_eq!(
            rig.read_lease().expect("object").0.epoch,
            Epoch(2),
            "W's lease untouched"
        );
    }
}

#[test]
fn reclaim_after_a_lost_race_does_not_take_the_winners_lease() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (n1, n2) = (rig.host("a"), rig.host("a"));
        let first = rig
            .acquire(&n1, floor(0, 0), AcquireMode::Normal)
            .expect("epoch 1");
        rig.clock.advance(secs(101));
        drop(first);
        // Both read the expired lease and mint epoch 2; node 1 stores the record
        // and loses the CAS (its first read is the old lease, W wrote since).
        let w = rig
            .acquire(&n2, floor(0, 0), AcquireMode::Normal)
            .expect("W");
        assert_eq!(w.epoch(), Epoch(2));
        // Not the same millisecond: in `integrity` and `plain` the bodies would be equal.
        rig.clock.advance(Duration::from_millis(1));
        n1.handle.script(
            Select::Kind(OpKind::Get),
            "lease",
            Calls::Nth(1),
            Fault::StaleGet { back: 1 },
        );
        let lost = rig
            .acquire(&n1, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("n1's swap met W's write");
        assert!(
            matches!(lost, AcquireError::LeaseHeld { epoch, .. } if epoch == Epoch(2)),
            "{mode:?}: {lost}"
        );
        assert_eq!(
            n1.own.load().expect("own").max_epoch(),
            2,
            "n1 did store epoch 2"
        );
        // A later --reclaim, with a clean read: still not ours.
        let again = rig
            .acquire(&n1, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("still W's");
        assert!(
            matches!(again, AcquireError::LeaseHeld { .. }),
            "{mode:?}: {again}"
        );
    }
}

/// M3 (a): a same-named instance on another node, minting the same epoch, is not "ours".
#[test]
fn acquire_settle_same_host_twin_is_not_ours() {
    for mode in MODES {
        for timeout in [false, true] {
            let rig = Rig::new(mode);
            let (w, t) = (rig.host("a"), rig.host("a"));
            let first = rig
                .acquire(&w, floor(0, 0), AcquireMode::Normal)
                .expect("epoch 1");
            rig.clock.advance(secs(101));
            // W renews at 101 s: the lease is live again, the old body is one version back.
            assert_eq!(first.renew_once(), lunix_sync::lease::RenewOutcome::Renewed);
            let wall: Arc<dyn lunix_iface::clock::Clock> = Arc::new(
                lunix_iface::clock::ManualClock::new(TimeMs(BASE_WALL + 101_001)),
            );
            // T reads the expired body (a stale read), mints epoch 2 and swaps.
            t.handle.script(
                Select::Kind(OpKind::Get),
                "lease",
                Calls::Nth(1),
                Fault::StaleGet { back: 1 },
            );
            if timeout {
                t.handle.script(
                    Select::Kind(OpKind::Put),
                    "lease",
                    Calls::Every,
                    Fault::Timeout,
                );
            }
            let got = rig
                .acquirer_on(&t, lunix_sync::lease::LeaseConfig::default(), wall)
                .acquire(floor(0, 0), AcquireMode::Normal, t.own.clone(), &t.audit);
            match got {
                Err(AcquireError::LeaseHeld { .. } | AcquireError::Ambiguous { .. }) => {}
                other => panic!(
                    "{mode:?} timeout={timeout}: T must not own W's lease: {:?}",
                    other.map(|a| a.epoch())
                ),
            }
            assert_eq!(
                rig.read_lease().expect("object").0.epoch,
                first.epoch(),
                "W's lease untouched"
            );
        }
    }
}

/// S5: an own CAS that may still land is `Ambiguous`, never someone else's `LeaseHeld`.
#[test]
fn acquire_held_after_an_ambiguous_attempt_is_ambiguous() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        let held = rig
            .acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("epoch 1");
        rig.clock.advance(secs(101));
        assert_eq!(held.renew_once(), lunix_sync::lease::RenewOutcome::Renewed);
        b.handle.script(
            Select::Kind(OpKind::Get),
            "lease",
            Calls::Nth(1),
            Fault::StaleGet { back: 1 },
        );
        b.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Timeout,
        );
        let err = rig
            .acquire(&b, floor(0, 0), AcquireMode::Normal)
            .expect_err("a's live lease");
        assert!(
            matches!(err, AcquireError::Ambiguous { .. }),
            "{mode:?}: {err}"
        );
    }
}

/// M1 with a steal: the steal's CAS meets the holder's renewal (412).
#[test]
fn steal_against_a_renewal_is_not_stale() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        b.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Nth(1),
            Fault::Status(412),
        );
        let got = rig
            .acquire(&b, floor(0, 0), AcquireMode::Steal)
            .expect("the retry is not LeaseStale");
        assert_eq!(got.epoch(), Epoch(3), "{mode:?}");
        assert_eq!(
            steal_results(&b),
            [StealResult::Lost, StealResult::Won],
            "{mode:?}: a refused CAS is lost"
        );
    }
}

fn steal_results(h: &Host) -> Vec<StealResult> {
    let events = h.audit.events.lock().expect("lock");
    events
        .iter()
        .filter_map(|e| match e {
            AuditEvent::StealDone { result, .. } => Some(*result),
            AuditEvent::StealIntent { .. } => None,
        })
        .collect()
}

/// A CAS whose answer is lost and whose body is not there yet may still land:
/// the log says unknown, never lost.
#[test]
fn ambiguous_steal_is_logged_unknown() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (a, b) = (rig.host("a"), rig.host("b"));
        rig.acquire(&a, floor(0, 0), AcquireMode::Normal)
            .expect("a");
        b.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Nth(1),
            Fault::LandsLater,
        );
        b.handle.script(
            Select::Kind(OpKind::Put),
            "lease",
            Calls::Every,
            Fault::Timeout,
        );
        let err = rig
            .acquire(&b, floor(0, 0), AcquireMode::Steal)
            .expect_err("no attempt is confirmed");
        assert!(
            matches!(err, AcquireError::Ambiguous { .. }),
            "{mode:?}: {err}"
        );
        let results = steal_results(&b);
        assert!(!results.is_empty(), "{mode:?}");
        assert!(
            results.iter().all(|r| *r == StealResult::Unknown),
            "{mode:?}: {results:?}"
        );
        assert_eq!(rig.read_lease().expect("object").0.host, "a");
        assert_eq!(b.handle.release_all(), 1, "{mode:?}: the parked CAS");
        // The released request runs on its own task: wait for it to land.
        rig.env.rt.block_on(rig.env.bucket.settle());
        assert_eq!(
            rig.read_lease().expect("object").0.host,
            "b",
            "{mode:?}: it landed after the log line"
        );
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
        assert_eq!(a.own.load().expect("own").max_epoch(), 0);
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
        assert_eq!(b.own.load().expect("own").max_epoch(), 0);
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
                    volume: chain_common::volume_uuid(),
                    from_host: "a".to_owned(),
                    from_cluster: String::new(),
                    from_epoch: Epoch(1),
                    new_epoch: Epoch(2)
                },
                AuditEvent::StealDone {
                    new_epoch: Epoch(2),
                    result: StealResult::Won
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
        .acquire(floor(0, 0), AcquireMode::Normal, a.own.clone(), &a.audit)
        .expect_err("renew is too slow");
    assert!(matches!(err, AcquireError::Config(_)), "{err}");
}

/// An authentic version 1 body (sealed with the volume's own key) is refused by
/// every mode, and nothing is written over it.
#[test]
fn version_1_body_is_refused_in_every_mode() {
    for crypto in MODES {
        let rig = Rig::new(crypto);
        let old = Lease {
            released: true,
            epoch: Epoch(1),
            deadline: TimeMs(BASE_WALL),
            host: "a".to_owned(),
            cluster: String::new(),
            transferred_to: None,
        };
        let mut body = Vec::new();
        old.encode(&mut body).expect("encode");
        body[0] = 1;
        let sealed = rig
            .vol
            .crypto
            .meta()
            .seal(ObjectKind::Lease, "lease", &body)
            .expect("seal");
        let key = rig.env.backend.volume_key("lease").expect("key");
        rig.env
            .backend
            .put_cas(&key, sealed.clone().into(), lunix_s3::Expect::Absent)
            .expect("plant");
        let b = rig.host("b");
        for mode in [
            AcquireMode::Normal,
            AcquireMode::Wait { max: secs(1) },
            AcquireMode::Reclaim,
            AcquireMode::Steal,
        ] {
            let err = rig
                .acquire(&b, floor(0, 0), mode)
                .expect_err("version 1 is refused");
            assert!(
                matches!(err, AcquireError::Unauthenticated(_)),
                "{crypto:?} {mode:?}: {err}"
            );
        }
        assert_eq!(b.handle.calls(OpKind::Put, "lease"), 0, "{crypto:?}");
        assert_eq!(b.own.load().expect("own").max_epoch(), 0);
        assert!(b.audit.events.lock().expect("lock").is_empty());
        let now = rig.env.backend.get(&key, 1024).expect("object");
        assert_eq!(&now.body[..], &sealed[..], "{crypto:?}: untouched");
    }
}
