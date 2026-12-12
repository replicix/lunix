//! M16 run C over the control calls: the attach of a volume with a bucket
//! through `Daemon::handle` (no device: `device = none`), over the fault-store
//! bucket as the daemon's backend factory.

#![cfg(feature = "testsupport")]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::local::RegistryEntry;
use lunix_format::CryptoMode;
use lunix_iface::ctl::{
    Attach, AttachCase, Detach, ErrorCode, NameParam, Request, Response, VolumeState,
};
use lunix_s3fault::{Calls, Fault, Select};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::lease::{FsLeaseOwn, LeaseOwn};
use lunix_sync::publish::FsLocalObjects;
use lunixd::audit::Peer;
use lunixd::config::{DaemonConfig, DeviceKind, RemoteConfig};
use lunixd::daemon::Daemon;
use lunixd::registry::Registry;
use lunixd::stack::{AddRequest, StackLiveSet};
use lunixd::testsupport::{
    AssumeAuthority, HostBucket, HostId, Scratch, TestBucket, VolumeBuilder,
};

const NAME: &str = "bv";

struct Fx {
    _scratch: Scratch,
    _bucket: TestBucket,
    host: HostBucket,
    daemon: Arc<Daemon>,
}

fn call(d: &Daemon, r: Request) -> Result<Response, lunix_iface::ctl::CtlError> {
    d.handle(Peer::default(), r).0
}

fn attach_req(f: impl FnOnce(&mut Attach)) -> Request {
    let mut a = Attach {
        name: NAME.into(),
        ..Attach::default()
    };
    f(&mut a);
    Request::Attach(a)
}

/// A volume with a backend (the add ran on host 0 under this machine's lease
/// owner name, its stack dropped, the lease still the bucket's) registered in
/// a daemon that restarted on the same host: `state/lease-own` holds the proof.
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
    // The daemon names the lease's owner after the machine.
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
            .with_backend_factory(Arc::new(host.clone())),
    );
    Fx {
        _scratch: scratch,
        _bucket: bucket,
        host,
        daemon,
    }
}

#[test]
fn a_backend_volume_attaches_over_the_control_call_and_reports_it() {
    let fx = fixture("c-ctl-attach");
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let Response::Attached(a) = r else {
        panic!("{r:?}")
    };
    assert!(a.lease_epoch.is_some_and(|e| e > 0), "{a:?}");
    assert_eq!(a.case, Some(AttachCase::Same));
    assert_eq!(a.set_aside_bytes, 0);
    assert!(a.rounds >= 1);
    let st = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    )
    .expect("status");
    let Response::VolumeStatus(s) = st else {
        panic!("{st:?}")
    };
    assert_eq!(s.state, VolumeState::Attached);
    // A detach in this run only stops the stack: the lease is left to expire
    // (the release path is run D's). The same host takes it back.
    call(
        &fx.daemon,
        Request::Detach(Detach {
            name: NAME.into(),
            release: false,
            no_wait: true,
        }),
    )
    .expect("detach");
    let again = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach again");
    assert!(matches!(again, Response::Attached(_)), "{again:?}");
}

#[test]
fn a_held_lease_answers_lease_held_at_the_control_call() {
    let fx = fixture("c-ctl-held");
    let e = call(&fx.daemon, attach_req(|_| {})).expect_err("held without --reclaim");
    assert_eq!(e.code, ErrorCode::LeaseHeld, "{e:?}");
    // The slot is free: nothing of the failed attach is left.
    let st = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    )
    .expect("status");
    let Response::VolumeStatus(s) = st else {
        panic!("{st:?}")
    };
    assert_eq!(s.state, VolumeState::Detached);
}

#[test]
fn status_answers_during_a_waiting_attach() {
    let fx = fixture("c-ctl-wait");
    // The exit request goes to a channel, not to `process::exit`.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    fx.daemon.set_exit_sender(tx);
    let d = Arc::clone(&fx.daemon);
    let waiting = std::thread::spawn(move || call(&d, attach_req(|a| a.wait_ms = Some(60_000))));
    let t0 = Instant::now();
    let mut seen = None;
    while t0.elapsed() < Duration::from_secs(20) {
        let st = call(
            &fx.daemon,
            Request::VolumeStatus(NameParam { name: NAME.into() }),
        )
        .expect("status answers while the attach holds the slot");
        let Response::VolumeStatus(s) = st else {
            panic!("{st:?}")
        };
        if let VolumeState::Attaching { step, waited_ms } = s.state {
            if waited_ms > 0 {
                seen = Some((step, waited_ms));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (step, _) = seen.expect("status showed the attach waiting");
    assert_eq!(step, "lease");

    // The daemon's exit (SIGTERM) ends the wait at the next slice, not at the
    // wait bound.
    let q0 = Instant::now();
    let (q, _) = fx.daemon.quiesce_all();
    q.expect("quiesce");
    let res = waiting.join().expect("attach thread");
    let e = res.expect_err("the attach was cancelled");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(
        q0.elapsed() < Duration::from_secs(15),
        "the quiesce did not wait for the whole --wait: {:?}",
        q0.elapsed()
    );
}

#[test]
fn an_unreachable_bucket_is_typed_and_frees_the_slot() {
    let fx = fixture("c-ctl-down");
    fx.host
        .store()
        .script(Select::Any, "", Calls::Every, Fault::Status(503));
    let t0 = Instant::now();
    let e = call(
        &fx.daemon,
        attach_req(|a| {
            a.reclaim = true;
            a.wait_ms = Some(800);
        }),
    )
    .expect_err("down");
    assert_eq!(e.code, ErrorCode::BucketUnreachable, "{e:?}");
    assert!(
        t0.elapsed() >= Duration::from_millis(700),
        "{:?}",
        t0.elapsed()
    );
    fx.host.store().clear();
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
}

#[test]
fn steal_and_reclaim_exclude_each_other() {
    let fx = fixture("c-ctl-both");
    let e = call(
        &fx.daemon,
        attach_req(|a| {
            a.steal = true;
            a.reclaim = true;
        }),
    )
    .expect_err("both");
    assert_eq!(e.code, ErrorCode::Invalid);
}
