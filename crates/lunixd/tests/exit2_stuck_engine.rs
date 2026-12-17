//! M17 bfix S4 and D1: the daemon's own graveyard answers a volume a stuck
//! engine keeps locked, as the typed `Busy` reason, before any bucket request;
//! a quiesce does not make the graveyard forget the engine.
//!
//! The stuck engine is the real mechanism (`drop_when_alone` over a handle a
//! test keeps) entombed in the daemon's graveyard, with no volume `LOCK` held:
//! the daemon's own probe of the volume therefore cannot be what refuses, and
//! an answer with a typed reason can only come from the graveyard. (A real
//! stuck engine also holds `LOCK`, so the probe would refuse first with a
//! plain `Busy`.)
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test exit2_stuck_engine
//! ```

#![cfg(feature = "testsupport")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::local::RegistryEntry;
use lunix_format::{CryptoMode, VolumeUuid};
use lunix_iface::ctl::{Attach, BusyWhy, ErrorCode, Request, Response};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::lease::{FsLeaseOwn, LeaseOwn};
use lunix_sync::publish::FsLocalObjects;
use lunixd::audit::Peer;
use lunixd::config::{DaemonConfig, DeviceKind, RemoteConfig};
use lunixd::daemon::Daemon;
use lunixd::registry::Registry;
use lunixd::stack::{drop_when_alone, AddRequest, Alone, StackLiveSet};
use lunixd::testsupport::{AssumeAuthority, HostId, Scratch, TestBucket, VolumeBuilder};

const NAME: &str = "bv";

struct Fx {
    _scratch: Scratch,
    bucket: TestBucket,
    uuid: VolumeUuid,
    daemon: Arc<Daemon>,
}

/// A volume with a backend registered in a daemon on the same host (as the
/// attach tests do), whose bucket client is the fault store.
fn fixture(name: &str) -> Fx {
    let scratch = Scratch::new(name);
    let bucket = TestBucket::new();
    let tv = VolumeBuilder::new(scratch.path().join("vols"))
        .mode(CryptoMode::Integrity)
        .chunk_size(16 << 10)
        .size_bytes(4 << 20)
        .small_journal(4)
        .create()
        .expect("the volume");
    let clock: Arc<dyn lunix_iface::clock::Clock> = Arc::new(lunix_iface::clock::SystemClock);
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    let host = bucket.host(HostId(0));
    let mut lease = host
        .lease_deps(
            "main",
            "s3://test-bucket/vol",
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    lease.owner.host = lunixd::daemon::lease_host().expect("host name");
    let req = AddRequest::new(
        AddConfig::new("main", "s3://test-bucket/vol", 1 << 20),
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add");
    drop(stack);
    let record = host.own().load().expect("the add's lease-own record");
    FsLeaseOwn::new(&tv.voldir)
        .store(&record)
        .expect("copy the proof to disk (the restart)");
    let cfg = DaemonConfig {
        state_dir: scratch.path().join("state"),
        socket: scratch.path().join("ctl.sock"),
        dev_dir: scratch.path().join("dev"),
        device: DeviceKind::None,
        harden: false,
        remote: RemoteConfig {
            attach_poll: Duration::from_millis(200),
            startup_attach_wait: Duration::ZERO,
            ..RemoteConfig::default()
        },
        ..DaemonConfig::default()
    };
    let mut reg = Registry::load(&cfg.registry()).expect("registry");
    reg.insert(RegistryEntry {
        name: NAME.into(),
        uuid: tv.uuid.to_string(),
        directory: tv.voldir.to_string_lossy().into_owned(),
    })
    .expect("insert");
    reg.save().expect("save");
    let host = host.with_config(|c| c.call_cap = Duration::from_secs(1));
    let daemon = Arc::new(
        Daemon::new(cfg)
            .expect("daemon")
            .with_backend_factory(Arc::new(host)),
    );
    Fx {
        _scratch: scratch,
        bucket,
        uuid: tv.uuid,
        daemon,
    }
}

fn attach(d: &Daemon) -> Result<Response, lunix_iface::ctl::CtlError> {
    d.handle(
        Peer::default(),
        Request::Attach(Attach {
            name: NAME.into(),
            reclaim: true,
            ..Attach::default()
        }),
    )
    .0
}

#[test]
fn a_stuck_engine_in_the_daemons_graveyard_refuses_the_next_attach_typed() {
    let fx = fixture("exit2-stuck-attach");
    let stuck = Arc::new(7u32);
    let other = Arc::clone(&stuck);
    let ending = fx.daemon.graveyard().ending();
    let run: Box<dyn FnOnce() -> Alone + Send> = Box::new(move || {
        drop_when_alone(stuck, (), |_, ()| (), &*ending, Duration::from_millis(20))
    });
    let thread = fx
        .daemon
        .graveyard()
        .entomb(
            fx.uuid,
            "an engine is in use: ask again shortly".to_owned(),
            run,
        )
        .expect("the thread");
    let ops = fx.bucket.ops().len();
    assert!(ops > 0, "state exists: the add used the bucket");

    // The second attach: refused with the typed reason, before any request.
    let e = attach(&fx.daemon).expect_err("a locked volume");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert_eq!(
        e.busy,
        Some(BusyWhy::StuckEngine {
            why: "an engine is in use: ask again shortly".to_owned()
        }),
        "the daemon's own graveyard answered: {e:?}"
    );
    assert_eq!(fx.bucket.ops().len(), ops, "the refusal made a request");

    // A quiesce is not the end of the daemon: it may be called off, so the
    // graveyard keeps waiting for the engine instead of forgetting it.
    let q = fx
        .daemon
        .handle(Peer::default(), Request::QuiesceAll)
        .0
        .expect("quiesce");
    assert!(matches!(q, Response::Quiesced { .. }), "{q:?}");
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        fx.daemon.graveyard().why(&fx.uuid).is_some(),
        "state exists: still locked while the engine is shared"
    );
    drop(other);
    assert_eq!(thread.join().expect("the thread"), Alone::Dropped);
    let t0 = Instant::now();
    while fx.daemon.graveyard().why(&fx.uuid).is_some() {
        assert!(t0.elapsed() < Duration::from_secs(30), "never dropped");
        std::thread::sleep(Duration::from_millis(10));
    }
}
