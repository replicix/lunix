//! M9 C6a (finding F-1, Fable M-2): the publisher starts at a live flip with
//! the engine's admission figure of the whole open behind it. `begin` is
//! seeded with the figure the add computes under the hold, so `unsynced`
//! never reads above `B_max` for bytes that sit in FULLs already.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::Arc;
use std::time::Duration;

use flip::*;
use lunix_format::commit::{Backend, BackendRole, BackendState};
use lunix_format::CryptoMode;
use lunix_iface::space::PressureLevel;
use lunix_iface::sync::{AuthorityState, ConfigSpec, ControlCommits, ControlKind, FenceState};
use lunix_s3::Lane;
use lunix_sync::backendadd::EngineAdmitted;
use lunix_sync::chain::{EpochClaim, NoPoints as NoClaimPoints};
use lunix_sync::lease::AcquireMode;
use lunix_sync::publish::{
    Drained, MemSyncHint, NoPoints, PublishConfig, PublishDeps, PublishState, Publisher,
};
use lunix_testkit::MemStore;
use stack::MemLocalObjects;

const B_MAX: u64 = 1 << 20;

/// Four MiB admitted and cut in FULLs, a 16 KiB tail in the journal, then the
/// flip on the real engine, publisher and lease: the EPOCH and the CONFIG are
/// the publisher's backlog and it confirms both by GET. `begin` is seeded with
/// the baseline the add reads under the hold.
fn flip(mode: CryptoMode) {
    let l = Local::new(mode, 256, 2);
    let mut r = l.open();
    for k in 0..4 {
        write_and_cut(&mut r, k * 64, 64, 100 * (k + 1));
    }
    write_tail(&mut r, 3, 900);
    let store: MemStore = r.store.clone();
    let n = lunix_iface::store::CommitStore::tip(&store)
        .expect("tip")
        .expect("a commit");
    l.put_commits(&store, n);

    // Lease, publisher (idle), hold, arm.
    let host = l.rig.host("a");
    let auth = l
        .rig
        .acquirer_on(&host, l.lease_config(), l.rig.clock.clone())
        .acquire(
            lease_common::floor(0, 0),
            AcquireMode::Normal,
            host.own.clone(),
            &host.audit,
        )
        .expect("acquire");
    assert_eq!(auth.fence(), FenceState::Claiming);
    let local = Arc::new(MemLocalObjects::new(store.clone()));
    local.bind_index(r.index.clone());
    let codec = l.codec();
    let publisher = Publisher::open(
        PublishDeps {
            backend: host.backend.clone(),
            auth: auth.clone(),
            clock: l.rig.clock.clone(),
            commits: Arc::new(store.clone()),
            codec: Arc::clone(&codec),
            dir: Arc::new(store.clone()),
            gc: Arc::new(store.clone()),
            local,
            admitted: l.w.admitted.clone(),
            hint: Arc::new(MemSyncHint::new()),
            points: Arc::new(NoPoints),
        },
        PublishConfig {
            unsynced_max: B_MAX,
            inflight_budget: 32 << 20,
            workers: 2,
        },
    )
    .expect("open the publisher");
    let hold = r.engine.hold().expect("the control hold");
    l.w.pins.arm(publisher.pins()).expect("pins");
    l.w.pressure.arm(publisher.pressure()).expect("pressure");
    l.w.observer.arm(publisher.observer()).expect("observer");
    l.w.authority.arm(&auth).expect("authority");

    // The own EPOCH, then the CONFIG, both bucket first.
    let tip = l.tip_link(&store, n);
    let claimed = EpochClaim::new(
        &r.engine,
        &host.backend,
        codec.as_ref(),
        &NoClaimPoints,
        chain_common::volume_uuid(),
        auth.epoch(),
    )
    .claim(&hold, &tip)
    .expect("the EPOCH claim");
    claimed
        .raise_pins(&store, &NoClaimPoints)
        .expect("raise the pins");
    let slot = claimed.seq().next().expect("next slot");
    let sealed = r
        .engine
        .seal(
            &hold,
            ControlKind::Config {
                slot,
                epoch: auth.epoch(),
                config: ConfigSpec {
                    config_version: 1,
                    detached: false,
                    authority: "s3-main".to_owned(),
                    policy_ver: 0,
                    backends: vec![Backend {
                        id: "s3-main".to_owned(),
                        url: "s3://bucket/vol".to_owned(),
                        role: BackendRole::Authority,
                        state: BackendState::InSync,
                        since_seq: slot,
                    }],
                    policy: Vec::new(),
                },
            },
        )
        .expect("seal the CONFIG");
    let key = host
        .backend
        .volume_key(&lunix_format::paths::commit(slot))
        .expect("key");
    host.backend
        .put_create(
            &key,
            bytes::Bytes::copy_from_slice(sealed.bytes()),
            Lane::Flush,
        )
        .expect("PUT the CONFIG");
    r.engine
        .install(&hold, &sealed)
        .expect("install the CONFIG");
    auth.confirm(claimed.token()).expect("confirm the lease");

    // `begin` at the parent of the own EPOCH, seeded under the hold.
    let baseline =
        EngineAdmitted::baseline(|| r.engine.admitted_bytes(), || r.engine.journal_charged());
    assert!(baseline >= 4 << 20, "four MiB sit in FULLs: {baseline}");
    let base = l.tip_link(&store, n);
    publisher.begin(&base, baseline).expect("begin");
    let pressure = publisher.pressure();
    assert_eq!(pressure.unsynced_max(), B_MAX);
    assert_ne!(
        pressure.level(),
        PressureLevel::Stalled,
        "unsynced {} right after begin",
        pressure.unsynced_bytes()
    );
    publisher.confirm(claimed.token()).expect("confirm");
    assert_eq!(publisher.state(), PublishState::Live);

    // The backlog is the EPOCH and the CONFIG: both are confirmed by GET.
    let clock = l.rig.clock.clone();
    let done = stack::with_clock_kick(&clock, || publisher.drain(slot, Duration::from_secs(60)));
    assert!(matches!(done, Ok(Drained::Done)), "{done:?}");
    assert_eq!(publisher.status().authority_tip, Some(slot));
    let after = publisher.pressure();
    assert!(
        after.unsynced_bytes() < B_MAX,
        "unsynced {} after the P5 of the EPOCH and the CONFIG",
        after.unsynced_bytes()
    );
    assert_eq!(after.level(), PressureLevel::Clear);
    drop(hold);
    stack::with_clock_kick(&clock, || publisher.shutdown());
    auth.stop_renewer();
}

#[test]
fn add_publisher_confirms_config_entry() {
    for mode in [
        CryptoMode::Encrypted,
        CryptoMode::Integrity,
        CryptoMode::Plain,
    ] {
        flip(mode);
    }
}
