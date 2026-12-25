//! The restart proof (`state/lease-own`) outlives an outage: whatever body of
//! ours stands in the bucket is in the record.

mod chain_common;
mod lease_common;

use std::time::Duration;

use bytes::Bytes;
use chain_common::{fast_config, volume_uuid, PREFIX};
use lease_common::*;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::lease::{
    AcquireError, AcquireMode, Authority, LeaseConfig, MemLeaseOwn, Released, RenewOutcome,
    MAX_ENTRIES,
};

/// A long ttl: more attempts fit before the grace than the record holds.
fn long() -> LeaseConfig {
    LeaseConfig {
        ttl: secs(600),
        renew: secs(200),
        ..LeaseConfig::default()
    }
}

/// A failing call retries until its cap, and these tests fail hundreds.
fn host(rig: &Rig) -> Host {
    let handle = rig.env.bucket.handle("a");
    let backend = Backend::from_store(
        "chain",
        PREFIX,
        handle.clone(),
        rig.env.rt.handle().clone(),
        BackendConfig {
            call_cap: Duration::from_millis(100),
            ..fast_config()
        },
    )
    .expect("backend")
    .for_volume(&volume_uuid());
    Host {
        name: "a".to_owned(),
        backend,
        handle,
        own: std::sync::Arc::new(MemLeaseOwn::new()),
        audit: TestAudit::default(),
    }
}

fn put() -> Select {
    Select::Kind(OpKind::Put)
}

fn get() -> Select {
    Select::Kind(OpKind::Get)
}

fn owner(rig: &Rig, h: &Host) -> Authority {
    let a = rig
        .acquirer_with(h, long())
        .acquire(floor(1, 0), AcquireMode::Normal, h.own.clone(), &h.audit)
        .expect("acquire");
    let _ = rig.claim_and_confirm(h, &a);
    rig.clock.advance(secs(200));
    a
}

fn reclaim(rig: &Rig, h: &Host) -> Result<Authority, AcquireError> {
    rig.acquirer_with(h, long())
        .acquire(floor(1, 0), AcquireMode::Reclaim, h.own.clone(), &h.audit)
}

/// The bucket is unreachable; with `first_lands` the first write applies.
fn outage(h: &Host, first_lands: bool) {
    if first_lands {
        h.handle
            .script(put(), "lease", Calls::Nth(1), Fault::AppliedThenTimeout);
    }
    h.handle
        .script(put(), "lease", Calls::Every, Fault::Timeout);
    h.handle
        .script(get(), "lease", Calls::Every, Fault::Timeout);
}

fn failed_renewals(rig: &Rig, a: &Authority, n: usize) {
    for i in 0..n {
        assert_eq!(a.renew_once(), RenewOutcome::Retry, "attempt {i}");
        rig.clock.advance(secs(5));
    }
}

fn standing(rig: &Rig) -> Bytes {
    rig.read_lease().expect("lease").1
}

fn held(h: &Host, body: &[u8]) -> bool {
    h.own.load().expect("record").holds(body)
}

fn puts(h: &Host) -> usize {
    h.handle.calls(OpKind::Put, "lease")
}

#[test]
fn seventy_failed_renewals_keep_the_confirmed_body() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = host(&rig);
        let a = owner(&rig, &h);
        let confirmed = standing(&rig);
        outage(&h, false);
        failed_renewals(&rig, &a, 70);
        assert_eq!(standing(&rig), confirmed, "{mode:?}");
        assert!(held(&h, &confirmed), "{mode:?}");
    }
}

#[test]
fn an_attempt_that_landed_unseen_stays_in_the_record() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = host(&rig);
        let a = owner(&rig, &h);
        let before = standing(&rig);
        outage(&h, true);
        failed_renewals(&rig, &a, MAX_ENTRIES + 6);
        let landed = standing(&rig);
        assert_ne!(landed, before, "{mode:?}: the first attempt landed");
        assert!(held(&h, &landed), "{mode:?}");
        drop(a);
        h.handle.clear();
        reclaim(&rig, &h).expect("the own host takes its lease back");
    }
}

#[test]
fn a_full_record_sends_nothing_and_renewal_resumes_after_the_outage() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = host(&rig);
        let a = owner(&rig, &h);
        outage(&h, true);
        // The confirmed body and MAX_ENTRIES - 1 attempts fill the record.
        failed_renewals(&rig, &a, MAX_ENTRIES - 1);
        assert_eq!(h.own.load().expect("record").entries().len(), MAX_ENTRIES);
        let (sent, record) = (puts(&h), h.own.load().expect("record"));
        failed_renewals(&rig, &a, 3);
        assert_eq!(puts(&h), sent, "{mode:?}: nothing is sent");
        assert_eq!(h.own.load().expect("record"), record);
        h.handle.clear();
        // The read shows the attempt that landed: adopted, without a write.
        assert_eq!(a.renew_once(), RenewOutcome::Renewed, "{mode:?}");
        assert_eq!(puts(&h), sent);
        rig.clock.advance(secs(5));
        assert_eq!(a.renew_once(), RenewOutcome::Renewed, "{mode:?}");
        assert_eq!(puts(&h), sent + 1, "fresh attempts again");
        assert!(held(&h, &standing(&rig)));
    }
}

/// Nothing landed: the read shows the confirmed body, which frees no entry
/// (every attempt could still apply). The owner fences and keeps its proof.
#[test]
fn a_full_record_with_nothing_landed_fences_by_grace_and_reclaims() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = host(&rig);
        let a = owner(&rig, &h);
        outage(&h, false);
        failed_renewals(&rig, &a, MAX_ENTRIES - 1);
        h.handle.clear();
        let sent = puts(&h);
        assert_eq!(a.renew_once(), RenewOutcome::Retry, "{mode:?}");
        assert_eq!(puts(&h), sent);
        rig.clock.advance(secs(120));
        assert_eq!(a.fence(), FenceState::Fenced, "{mode:?}");
        drop(a);
        reclaim(&rig, &h).expect("the proof still holds");
    }
}

/// A confirmation drops no entry: a read two bodies back is still ours.
#[test]
fn a_stale_read_of_an_older_own_body_is_not_foreign() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = host(&rig);
        let a = owner(&rig, &h);
        for _ in 0..2 {
            assert_eq!(a.renew_once(), RenewOutcome::Renewed);
            rig.clock.advance(secs(200));
        }
        h.handle
            .script(put(), "lease", Calls::Every, Fault::Timeout);
        h.handle
            .script(get(), "lease", Calls::Every, Fault::StaleGet { back: 2 });
        assert_eq!(a.renew_once(), RenewOutcome::Retry, "{mode:?}");
        assert_ne!(a.fence(), FenceState::Fenced, "{mode:?}");
    }
}

#[test]
fn a_failed_release_keeps_the_body_it_settled_on() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = host(&rig);
        let a = owner(&rig, &h);
        let confirmed = standing(&rig);
        outage(&h, false);
        failed_renewals(&rig, &a, MAX_ENTRIES - 1);
        h.handle.clear();
        h.handle
            .script(put(), "lease", Calls::Every, Fault::Status(500));
        let sent = puts(&h);
        assert_eq!(a.release(), Released::NotConfirmed, "{mode:?}");
        assert!(puts(&h) > sent, "the release was tried");
        assert_eq!(standing(&rig), confirmed);
        assert!(held(&h, &confirmed), "{mode:?}");
    }
}

/// A restart while the writes still fail, with the record full: the acquire
/// records its tries, keeps the body it read, and reclaims afterwards.
#[test]
fn a_restart_in_the_middle_of_an_outage_keeps_the_proof() {
    for mode in MODES {
        let rig = Rig::new(mode);
        let h = host(&rig);
        let a = owner(&rig, &h);
        let confirmed = standing(&rig);
        outage(&h, false);
        failed_renewals(&rig, &a, MAX_ENTRIES - 1);
        drop(a);
        assert!(
            matches!(reclaim(&rig, &h), Err(AcquireError::Store(_))),
            "{mode:?}: the bucket cannot be read"
        );
        h.handle.clear();
        h.handle
            .script(put(), "lease", Calls::Every, Fault::Timeout);
        for _ in 0..2 {
            let before = puts(&h);
            assert!(
                matches!(reclaim(&rig, &h), Err(AcquireError::Ambiguous { .. })),
                "{mode:?}"
            );
            assert!(puts(&h) > before, "the acquire sends");
            assert_eq!(standing(&rig), confirmed);
            assert!(held(&h, &confirmed), "{mode:?}");
            rig.clock.advance(secs(5));
        }
        h.handle.clear();
        reclaim(&rig, &h).expect("after the outage");
    }
}
