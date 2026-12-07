//! M6: `owner_validity_ends_before_any_takeover`.
//!
//! Two clocks with wall offsets anywhere in `[-allowance, +allowance]`, the
//! owner pausing and renewing late, renewals whose first attempt landed with
//! the reply lost: at no instant is the owner valid (its monotonic clock
//! before `valid_until`, not latched) while the acquirer's wall clock allows a
//! takeover of the lease the bucket holds.

mod chain_common;
mod lease_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lease_common::*;
use lunix_format::{CryptoMode, TimeMs};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::lease::{decide, AcquireMode, Decision, Observed, Owner};
use proptest::prelude::*;

const ALLOW_MS: i64 = 10_000;

#[derive(Clone, Debug)]
enum Ev {
    /// Time passes (a pause, a partition, a slow loop).
    Wait(u64),
    /// The owner renews.
    Renew,
    /// The owner renews and the first attempt lands but its caller sees a
    /// failure; a clean attempt follows `then` ms later.
    RenewAmbiguous { then: u64 },
}

fn ev() -> impl Strategy<Value = Ev> {
    prop_oneof![
        (0u64..120_000).prop_map(Ev::Wait),
        Just(Ev::Renew),
        (1u64..40_000).prop_map(|then| Ev::RenewAmbiguous { then }),
    ]
}

static CASES: AtomicU64 = AtomicU64::new(0);
static VALID_CHECKS: AtomicU64 = AtomicU64::new(0);

proptest! {
    #![proptest_config(ProptestConfig { cases: 10_000, ..ProptestConfig::default() })]

    #[test]
    fn owner_validity_ends_before_any_takeover(
        so in -ALLOW_MS..=ALLOW_MS,
        sa in -ALLOW_MS..=ALLOW_MS,
        events in prop::collection::vec(ev(), 1..6),
        probes in prop::collection::vec(0u64..30_000, 3..8),
    ) {
        let n = CASES.fetch_add(1, Ordering::SeqCst);
        if n.is_multiple_of(2500) {
            eprintln!(
                "owner_validity_ends_before_any_takeover: case {n}, validity checks so far {}",
                VALID_CHECKS.load(Ordering::SeqCst)
            );
        }
        let mode = MODES[usize::try_from(n % 3).expect("small")];
        let rig = rig_for(mode);
        let wall = |skew: i64| TimeMs(u64::try_from(i64::try_from(BASE_WALL).expect("fits") + skew).expect("positive"));
        let owner_clock = Arc::new(ManualClock::new(wall(so)));
        let acq_clock = ManualClock::new(wall(sa));
        let h = rig.host("o");
        let oc: Arc<dyn Clock> = owner_clock.clone();
        let acquirer = lunix_sync::lease::Acquirer::new(
            h.backend.clone(),
            rig.vol.crypto.meta().clone(),
            oc,
            chain_common::volume_uuid(),
            Owner { host: "o".into(), cluster: String::new() },
            lunix_sync::lease::LeaseConfig::default(),
        );
        let a = acquirer
            .acquire(floor(0, 0), AcquireMode::Normal, h.own.clone(), &h.audit)
            .expect("acquire");
        let challenger = Owner { host: "c".into(), cluster: String::new() };
        let valid_checks = std::cell::Cell::new(0u32);
        let both = |ms: u64| {
            owner_clock.advance(Duration::from_millis(ms));
            acq_clock.advance(Duration::from_millis(ms));
        };
        let check = |tag: &str| {
            let held = a.last_valid_until() > owner_clock.monotonic()
                && !lunix_iface::sync::AuthorityState::fence(&a).is_fenced();
            if held {
                VALID_CHECKS.fetch_add(1, Ordering::SeqCst);
                valid_checks.set(valid_checks.get() + 1);
                let (lease, _) = rig.read_lease().expect("the lease object");
                let d = decide(
                    &Observed { lease: Some(&lease), now: acq_clock.now(), mint_base: 0, reclaim_proof: false },
                    &challenger,
                    AcquireMode::Normal,
                    Duration::from_millis(10_000),
                );
                prop_assert!(
                    matches!(d, Decision::Held),
                    "{tag}: the owner is valid until {:?} (now {:?}) but the lease is takeable: {d:?} (lease {lease:?}, acquirer wall {:?})",
                    a.last_valid_until(), owner_clock.monotonic(), acq_clock.now()
                );
            }
            Ok(())
        };
        check("after acquire")?;
        prop_assert!(valid_checks.get() >= 1, "a fresh owner is valid: the check must have run");
        for e in &events {
            match e {
                Ev::Wait(ms) => both(*ms),
                Ev::Renew => { both(1); let _ = a.renew_once(); }
                Ev::RenewAmbiguous { then } => {
                    both(1);
                    // Lands, and the caller sees a refusal (not retried: fast).
                    h.handle.script(Select::Kind(OpKind::Put), "lease", Calls::Nth(1), Fault::AppliedThen(403));
                    let _ = a.renew_once();
                    h.handle.clear();
                    both(*then);
                    let _ = a.renew_once();
                }
            }
            check("after an event")?;
            // Probe instants between events: the validity ends first.
            for p in &probes {
                both(*p);
                check("probe")?;
            }
        }
    }
}

fn rig_for(mode: CryptoMode) -> Rig {
    Rig::new(mode)
}
