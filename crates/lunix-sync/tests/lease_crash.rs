//! M6: the four crash points, each as a restart of the same host.

mod chain_common;
mod lease_common;

use lease_common::*;
use lunix_format::Epoch;
use lunix_iface::sync::AuthorityState;
use lunix_sync::lease::{AcquireError, AcquireMode, Released};

fn acquire_with(
    rig: &Rig,
    h: &Host,
    pts: &std::sync::Arc<FailAt>,
    mode: AcquireMode,
) -> Result<lunix_sync::lease::Authority, AcquireError> {
    rig.acquirer_points(h, pts.clone())
        .acquire(floor(0, 0), mode, h.own.clone(), &h.audit)
}

#[test]
fn lease_acquire_before_cas() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (z, h) = (rig.host("z"), rig.host("a"));
        // An expired lease of another host is in the bucket: the dead attempt must not
        // make it look stale to the restart.
        rig.acquire(&z, floor(0, 0), AcquireMode::Normal)
            .expect("z");
        rig.clock.advance(secs(101));
        let pts = FailAt::new("lease.acquire.before_cas");
        let err = acquire_with(&rig, &h, &pts, AcquireMode::Normal).expect_err("dies");
        assert!(matches!(err, AcquireError::Store(_)), "{err}");
        assert_eq!(
            rig.read_lease().expect("object").0.epoch,
            Epoch(1),
            "{mode:?}: nothing was written"
        );
        assert_eq!(
            h.own.load().expect("own").max_epoch(),
            2,
            "the proof is already down"
        );
        // The restart mints above the record and the old lease is not stale to it.
        let a = rig
            .acquire(&h, floor(0, 0), AcquireMode::Normal)
            .expect("restart");
        assert_eq!(a.epoch(), Epoch(3));
    }
}

#[test]
fn lease_acquire_after_cas() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let pts = FailAt::new("lease.acquire.after_cas");
        acquire_with(&rig, &h, &pts, AcquireMode::Normal).expect_err("dies after the CAS");
        let (l, _) = rig.read_lease().expect("the lease is ours and unexpired");
        assert_eq!((l.epoch, l.host.as_str()), (Epoch(1), "a"));
        // Without the flag the restart waits for the deadline.
        let err = rig
            .acquire(&h, floor(0, 0), AcquireMode::Normal)
            .expect_err("held");
        assert!(matches!(err, AcquireError::LeaseHeld { .. }), "{mode:?}");
        // Without the proof it waits as well, flag or not.
        let moved = rig.host("a");
        let err = rig
            .acquire(&moved, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("no proof");
        assert!(matches!(err, AcquireError::LeaseHeld { .. }));
        // With the proof and the flag it takes the lease back at once.
        let back = rig
            .acquire(&h, floor(0, 0), AcquireMode::Reclaim)
            .expect("reclaim");
        assert_eq!(back.epoch(), Epoch(2));
        // A reclaim whose CAS fails keeps the proof: the record still holds the digest
        // of the body that is in the bucket, so the next restart reclaims at once.
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let first = FailAt::new("lease.acquire.after_cas");
        acquire_with(&rig, &h, &first, AcquireMode::Normal).expect_err("dies");
        h.handle.script(
            lunix_s3fault::Select::Kind(lunix_s3fault::OpKind::Put),
            "lease",
            lunix_s3fault::Calls::Nth(1),
            lunix_s3fault::Fault::Status(403),
        );
        rig.acquire(&h, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("the CAS is refused");
        let again = rig
            .acquire(&h, floor(0, 0), AcquireMode::Reclaim)
            .expect("the proof is still there");
        assert_eq!(
            again.epoch(),
            Epoch(3),
            "{mode:?}: above the failed attempt's epoch"
        );
        // And a deleted record is no proof: the wait for the deadline.
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let first = FailAt::new("lease.acquire.after_cas");
        acquire_with(&rig, &h, &first, AcquireMode::Normal).expect_err("dies");
        let wiped = rig.host("a");
        let err = rig
            .acquire(&wiped, floor(0, 0), AcquireMode::Reclaim)
            .expect_err("no record");
        assert!(matches!(err, AcquireError::LeaseHeld { .. }), "{mode:?}");
        rig.clock.advance(secs(101));
        rig.acquire(&wiped, floor(0, 0), AcquireMode::Normal)
            .expect("after the deadline");
    }
}

#[test]
fn lease_renew_after_cas() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = rig.host("a");
        let pts = FailAt::new("lease.renew.after_cas");
        let a = rig
            .acquirer_points(&h, pts.clone())
            .acquire(floor(1, 0), AcquireMode::Normal, h.own.clone(), &h.audit)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        rig.clock.advance(secs(30));
        // The renewal lands, the process "dies" before it hears: the survivor
        // thread's next attempt reads our own bytes back and keeps the first send time.
        assert_eq!(a.renew_once(), lunix_sync::lease::RenewOutcome::Retry);
        assert_eq!(
            rig.read_lease().expect("object").0.deadline.0,
            BASE_WALL + 120_000
        );
        rig.clock.advance(secs(5));
        assert_eq!(
            a.renew_once(),
            lunix_sync::lease::RenewOutcome::Renewed,
            "{mode:?}"
        );
        assert_eq!(a.valid_until(), Some(secs(110)));
    }
}

#[test]
fn lease_release_after_cas() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let (h, b) = (rig.host("a"), rig.host("b"));
        let pts = FailAt::new("lease.release.after_cas");
        let a = rig
            .acquirer_points(&h, pts.clone())
            .acquire(floor(1, 0), AcquireMode::Normal, h.own.clone(), &h.audit)
            .expect("a");
        let _ = rig.claim_and_confirm(&h, &a);
        assert_eq!(
            a.release(),
            Released::NotConfirmed,
            "the process died before it knew"
        );
        assert!(
            rig.read_lease().expect("object").0.released,
            "{mode:?}: but it landed"
        );
        let got = rig
            .acquire(&b, floor(2, 0), AcquireMode::Normal)
            .expect("b at once");
        assert_eq!(got.epoch(), Epoch(3));
    }
}
