//! `TwoHosts` (M16 run G): per-host state is per host, one clock for all.
//!
//! `cargo test -p lunixd --features testsupport --lib testsupport::twohosts`

use std::time::Duration;

use lunix_iface::clock::Clock;
use lunix_s3fault::{Calls, Fault, OpKind};

use super::*;
use crate::bucket::{BackendFactory, BackendKind};

fn client(h: &HostBucket, clock: &std::sync::Arc<dyn Clock>) -> lunix_s3::Backend {
    h.open(
        "main",
        "s3://test-bucket/p",
        BackendKind::Lease,
        clock.clone(),
    )
    .expect("a client")
    .for_volume(&lunix_format::VolumeUuid([7; 16]))
}

#[test]
fn hosts_have_their_own_directory_script_and_one_shared_clock() {
    let two = TwoHosts::new("m16g-two");
    let (o, a, b) = (two.origin(), two.a(), two.b());
    assert_eq!([o.id(), a.id(), b.id()], [HostId(0), HostId(1), HostId(2)]);
    let dirs = [two.dir(&o), two.dir(&a), two.dir(&b)];
    assert!(dirs.iter().all(|d| d.is_dir()), "a directory per host");
    assert!(dirs[0] != dirs[1] && dirs[1] != dirs[2] && dirs[0] != dirs[2]);
    // One clock: an advance is seen by every reader of it.
    let c1 = two.clock();
    let c2 = two.clock();
    let t0 = c1.monotonic();
    two.advance(Duration::from_secs(7));
    assert_eq!(c2.monotonic() - t0, Duration::from_secs(7));
    // A script on one host leaves the others alone.
    let clock = two.clock();
    a.store()
        .script(OpKind::Head, "", Calls::Every, Fault::Status(503));
    let key = |h: &HostBucket| {
        let c = client(h, &clock);
        let k = c.volume_key("probe").expect("key");
        c.head(&k)
    };
    let e = key(&a).expect_err("host a's script fires");
    assert_ne!(e.kind(), lunix_iface::ErrorKind::NotFound, "{e}");
    assert_eq!(
        key(&b).expect_err("absent").kind(),
        lunix_iface::ErrorKind::NotFound,
        "host b is untouched by host a's script"
    );
    a.store().clear();
}

#[test]
fn partition_cuts_one_host_and_heals() {
    let two = TwoHosts::new("m16g-part");
    let clock = two.clock();
    let (a, b) = (two.a(), two.b());
    two.partition(&a, true);
    let probe = |h: &HostBucket| {
        let c = client(h, &clock);
        c.head(&c.volume_key("probe").expect("key"))
            .expect_err("absent")
            .kind()
    };
    assert_ne!(probe(&a), lunix_iface::ErrorKind::NotFound, "cut off");
    assert_eq!(probe(&b), lunix_iface::ErrorKind::NotFound, "reachable");
    two.partition(&a, false);
    assert_eq!(probe(&a), lunix_iface::ErrorKind::NotFound, "healed");
}

#[test]
fn takeover_moves_past_the_lease_and_steal_does_not() {
    let two = TwoHosts::new("m16g-take");
    let cfg = two.lease_config();
    let c = two.clock();
    let t0 = c.monotonic();
    assert_eq!(two.takeover(Takeover::Steal), LeaseMode::Steal);
    assert_eq!(c.monotonic(), t0, "a steal waits for nothing");
    assert_eq!(two.takeover(Takeover::Expire), LeaseMode::Normal);
    assert!(c.monotonic() - t0 > cfg.ttl + cfg.skew_allowance);
}
