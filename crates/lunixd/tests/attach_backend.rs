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
    Attach, AttachCase, Detach, DetachBody, ErrorCode, NameParam, Request, Response, VolumeState,
};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::backendadd::AddConfig;
use lunix_sync::lease::{FsLeaseOwn, LeaseOwn};
use lunix_sync::publish::FsLocalObjects;
use lunixd::audit::Peer;
use lunixd::config::{DaemonConfig, DeviceKind, RemoteConfig};
use lunixd::daemon::Daemon;
use lunixd::registry::Registry;
use lunixd::stack::{AddRequest, StackLiveSet};
use lunixd::testsupport::{
    AssumeAuthority, HostBucket, HostId, KeyKind, Scratch, TestBucket, VolumeBuilder,
};

const NAME: &str = "bv";

struct Fx {
    _scratch: Scratch,
    voldir: std::path::PathBuf,
    bucket: TestBucket,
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
    fixture_with(name, Duration::ZERO)
}

fn fixture_with(name: &str, startup_attach_wait: Duration) -> Fx {
    fixture_cfg(name, |r| r.startup_attach_wait = startup_attach_wait)
}

fn fixture_cfg(name: &str, tune: impl FnOnce(&mut RemoteConfig)) -> Fx {
    fixture_cap(name, Duration::from_secs(1), tune)
}

/// As [`fixture_cfg`] with the bucket clients' call cap.
fn fixture_cap(name: &str, call_cap: Duration, tune: impl FnOnce(&mut RemoteConfig)) -> Fx {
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
        remote: {
            let mut r = RemoteConfig {
                attach_poll: Duration::from_millis(200),
                ..RemoteConfig::default()
            };
            tune(&mut r);
            r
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
    let host = host.with_config(move |c| c.call_cap = call_cap);
    let daemon = Arc::new(
        Daemon::new(cfg)
            .expect("daemon")
            .with_backend_factory(Arc::new(host.clone())),
    );
    Fx {
        _scratch: scratch,
        voldir: tv.voldir.clone(),
        bucket,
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
    // `--no-wait` publishes and releases nothing: the lease is left to
    // expire, and the same host takes it back.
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
    // The holder is this very host (a detach leaves the lease to expire): the
    // text names the way back.
    assert!(e.message.contains("--reclaim"), "{}", e.message);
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

/// `--wait` with no value (ifix extra): the request carries no duration, the
/// daemon waits as long as its own default for the volume. A down bucket is
/// retried, not refused at once as it is with no wait.
#[test]
fn an_attach_with_the_default_wait_keeps_trying_a_down_bucket() {
    let fx = fixture("c-ctl-defwait");
    fx.host
        .store()
        .script(Select::Any, "", Calls::Every, Fault::Status(503));
    let d = Arc::clone(&fx.daemon);
    let waiting = std::thread::spawn(move || {
        call(
            &d,
            attach_req(|a| {
                a.reclaim = true;
                a.wait_default = true;
            }),
        )
    });
    // Several polls of the attach (200 ms each): a call that refused at once
    // would have answered long ago.
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(
        !waiting.is_finished(),
        "the attach gave up: the default wait was ignored"
    );
    fx.host.store().clear();
    let r = waiting
        .join()
        .expect("attach thread")
        .expect("the attach comes up once the bucket answers");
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

/// `--no-wait` cuts and publishes nothing, so the answer says the lease was
/// left to expire (the CLI's `detach --release` then exits 10).
#[test]
fn detach_of_a_backend_volume_is_left_to_expire() {
    let fx = fixture("c-ctl-detach-left");
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
    let before = fx.bucket.bucket().ops().len();
    let r = call(
        &fx.daemon,
        Request::Detach(Detach {
            name: NAME.into(),
            release: true,
            no_wait: true,
        }),
    )
    .expect("detach");
    let Response::Detached { outcome } = r else {
        panic!("{r:?}")
    };
    assert!(
        matches!(outcome, Some(DetachBody::LeftToExpire { .. })),
        "a detach that released nothing answered {outcome:?}"
    );
    let lease_writes = fx
        .bucket
        .bucket()
        .ops()
        .into_iter()
        .skip(before)
        .filter(|o| o.kind.is_mutation() && KeyKind::of(&o.key) == KeyKind::Lease)
        .count();
    assert_eq!(lease_writes, 0, "a detach must not write the lease");
    let again = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach again");
    assert!(matches!(again, Response::Attached(_)), "{again:?}");
}

/// This host no longer holds the proof of its lease (a lost `state/lease-own`):
/// `--reclaim` and the startup recovery answer "held" until the lease expires.
fn drop_the_proof(fx: &Fx) {
    std::fs::remove_file(fx.voldir.join("state").join("lease-own")).expect("the proof file");
}

/// Runs `f` on a thread and fails, instead of hanging, when it does not answer
/// in `within`.
fn answers_within<T: Send + 'static>(
    within: Duration,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(within)
        .unwrap_or_else(|_| panic!("{what} did not answer within {within:?}"))
}

/// S4 (Fable 54): `--reclaim --wait` without the proof reads the lease once per
/// slice, not back to back.
#[test]
fn reclaim_without_the_proof_waits_in_slices() {
    let fx = fixture("c-ctl-reclaim-slices");
    drop_the_proof(&fx);
    let before = fx.bucket.bucket().ops().len();
    let t0 = Instant::now();
    let e = call(
        &fx.daemon,
        attach_req(|a| {
            a.reclaim = true;
            a.wait_ms = Some(1000);
        }),
    )
    .expect_err("held without the proof");
    assert_eq!(e.code, ErrorCode::LeaseHeld, "{e:?}");
    assert!(
        t0.elapsed() >= Duration::from_millis(900),
        "{:?}",
        t0.elapsed()
    );
    let reads = fx
        .bucket
        .bucket()
        .ops()
        .into_iter()
        .skip(before)
        .filter(|o| o.kind == OpKind::Get && KeyKind::of(&o.key) == KeyKind::Lease)
        .count();
    // A 200 ms slice in one second: a handful of reads, never thousands.
    assert!(
        (1..=40).contains(&reads),
        "{reads} lease reads in a 1 s wait with 200 ms slices"
    );
}

/// S3 and S5 (Fable 54): the startup recovery of a backend volume is an attach
/// like any other: `status` and `list` answer from its progress cell while it
/// waits for the lease, and a quiesce ends the wait.
#[test]
fn startup_recovery_is_registered_and_cancellable_and_list_does_not_block() {
    let fx = fixture_with("c-ctl-startup", Duration::from_secs(60));
    drop_the_proof(&fx);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    fx.daemon.set_exit_sender(tx);
    let d = Arc::clone(&fx.daemon);
    let recovery = std::thread::spawn(move || d.recover_attach_for_test(NAME));
    let t0 = Instant::now();
    let mut seen = false;
    while t0.elapsed() < Duration::from_secs(20) {
        let d = Arc::clone(&fx.daemon);
        let st = answers_within(Duration::from_secs(10), "status", move || {
            call(&d, Request::VolumeStatus(NameParam { name: NAME.into() }))
        })
        .expect("status");
        let Response::VolumeStatus(s) = st else {
            panic!("{st:?}")
        };
        if matches!(s.state, VolumeState::Attaching { waited_ms, .. } if waited_ms > 0) {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(seen, "status showed the startup recovery waiting");
    let d = Arc::clone(&fx.daemon);
    let listed = answers_within(Duration::from_secs(10), "list", move || {
        call(&d, Request::VolumeList)
    })
    .expect("list");
    let Response::VolumeList { volumes } = listed else {
        panic!("{listed:?}")
    };
    assert_eq!(volumes.len(), 1, "the waiting volume is listed");
    assert_eq!(volumes[0].name, NAME);
    assert!(fx.daemon.attached().is_empty());

    let q0 = Instant::now();
    let (q, _) = fx.daemon.quiesce_all();
    q.expect("quiesce");
    recovery.join().expect("recovery thread");
    assert!(
        q0.elapsed() < Duration::from_secs(15),
        "the quiesce did not wait for startup_attach_wait: {:?}",
        q0.elapsed()
    );
}

/// S3: an attach hears of a quiesce from the flag itself, not only through its
/// registered cell.
#[test]
fn the_quiesce_flag_alone_ends_a_waiting_attach() {
    let fx = fixture("c-ctl-flag");
    drop_the_proof(&fx);
    let d = Arc::clone(&fx.daemon);
    let waiting = std::thread::spawn(move || {
        call(
            &d,
            attach_req(|a| {
                a.reclaim = true;
                a.wait_ms = Some(60_000);
            }),
        )
    });
    let t0 = Instant::now();
    loop {
        let st = call(
            &fx.daemon,
            Request::VolumeStatus(NameParam { name: NAME.into() }),
        )
        .expect("status");
        let Response::VolumeStatus(s) = st else {
            panic!("{st:?}")
        };
        if matches!(s.state, VolumeState::Attaching { waited_ms, .. } if waited_ms > 0) {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "the attach never waited"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    fx.daemon.raise_quiesce_flag_for_test();
    let r = answers_within(Duration::from_secs(15), "the waiting attach", move || {
        waiting.join().expect("attach thread")
    });
    let e = r.expect_err("cancelled by the flag");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
}

// ------------------------------------------------------------------ run D

fn detach_req(release: bool, no_wait: bool) -> Request {
    Request::Detach(Detach {
        name: NAME.into(),
        release,
        no_wait,
    })
}

/// The lease object as the bucket holds it, read without the volume's `LOCK`
/// (the volume may be attached).
fn lease_released(fx: &Fx) -> bool {
    use lunix_format::paths;
    use lunixd::bucket::{BackendFactory, BackendKind};
    let bytes = lunix_store::read_volume_file(&fx.voldir).expect("volume file");
    let desc = lunix_format::volume::VolumeDescriptor::decode(&bytes).expect("descriptor");
    let ok = lunixd::stack::unlock(
        &fx.voldir,
        &desc,
        &lunixd::stack::AttachCredential::default(),
    )
    .expect("unlock");
    let data = fx
        .host
        .open(
            "main",
            "s3://test-bucket/vol",
            BackendKind::Data,
            Arc::new(lunix_iface::clock::SystemClock),
        )
        .expect("backend")
        .for_volume(&desc.volume_uuid);
    let key = data.volume_key(&paths::lease()).expect("lease key");
    let got = data.get(&key, 1024).expect("the lease object");
    ok.crypto
        .meta()
        .open_lease(&got.body)
        .expect("the lease opens")
        .released
}

fn state_of(fx: &Fx) -> VolumeState {
    let st = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    )
    .expect("status");
    let Response::VolumeStatus(s) = st else {
        panic!("{st:?}")
    };
    s.state
}

/// Waits (bounded) until the remote driver armed the half: a detach before
/// that leaves the lease to expire (C1).
fn wait_half_armed(fx: &Fx) {
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    let t0 = Instant::now();
    while !sh.half().is_armed() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the driver never armed the half"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Carry 52: the volume's `LOCK` is free the moment `Detached` is answered
/// (no wait loop), because no handle of the tier, the publisher or the remote
/// half outlives the release; the lease is released, so a plain attach works.
#[test]
fn detach_frees_the_volume_lock_at_once() {
    let fx = fixture("d-lock");
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
    wait_half_armed(&fx);
    let r = call(&fx.daemon, detach_req(true, false)).expect("detach");
    let Response::Detached { outcome } = r else {
        panic!("{r:?}")
    };
    assert!(
        matches!(outcome, Some(DetachBody::Released { .. })),
        "{outcome:?}"
    );
    // At once: no wait, no retry.
    lunixd::stack::probe_volume(&fx.voldir, &lunixd::stack::AttachCredential::default())
        .expect("LOCK is free right after the answer");
    assert!(lease_released(&fx));
    let again = call(&fx.daemon, attach_req(|_| {})).expect("a plain attach after the release");
    assert!(matches!(again, Response::Attached(_)), "{again:?}");
}

/// `release=false` publishes and leaves the lease to expire; the answer says so.
#[test]
fn detach_without_release_answers_left_to_expire() {
    let fx = fixture("d-norel");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let r = call(&fx.daemon, detach_req(false, false)).expect("detach");
    let Response::Detached { outcome } = r else {
        panic!("{r:?}")
    };
    let Some(DetachBody::LeftToExpire { reason, .. }) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(reason.contains("release not requested"), "{reason}");
    assert!(!lease_released(&fx));
    let e = call(&fx.daemon, attach_req(|_| {})).expect_err("the lease is still held");
    assert_eq!(e.code, ErrorCode::LeaseHeld, "{e:?}");
}

/// Design S2: a `Busy` detach leaves the mode cell at `Quiesce`, so a SIGTERM
/// after it never runs the release path.
#[test]
fn busy_detach_then_sigterm_keeps_the_lease() {
    let fx = fixture("d-busy-term");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    std::fs::write(fx.voldir.join("null-device-busy"), b"").expect("marker");
    let e = call(&fx.daemon, detach_req(true, false)).expect_err("busy");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert_eq!(
        sh.mode(),
        lunixd::stack::DetachMode::Quiesce,
        "a detach that answered Busy never sets the detach mode"
    );
    std::fs::remove_file(fx.voldir.join("null-device-busy")).expect("marker");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    fx.daemon.set_exit_sender(tx);
    let (q, _) = fx.daemon.quiesce_all();
    q.expect("quiesce");
    assert!(
        !lease_released(&fx),
        "a SIGTERM is not a handoff: the lease is kept"
    );
}

/// Design M5: the engine quiesce passed its watchdog while a stop was stuck.
/// The slot goes terminal (`Detaching`: no attach, no second detach), the
/// helper thread's later work never releases, and the slot is free once the
/// helper ended.
#[test]
fn engine_quiesce_timeout_never_releases() {
    let fx = fixture_cfg("d-timeout", |r| {
        r.engine_timeout = Some(Duration::from_millis(300));
    });
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    sh.add_pre_release_step(
        lunixd::stack::StopStage::Reaper,
        Box::new(move |_| {
            let _ = rx.recv_timeout(Duration::from_secs(60));
            lunixd::stack::StepEnd::Idle
        }),
    )
    .expect("the registry is open");
    let e = call(&fx.daemon, detach_req(true, false)).expect_err("the watchdog fired");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(e.message.contains("did not stop in time"), "{}", e.message);
    assert_eq!(state_of(&fx), VolumeState::Detaching);
    let e = call(&fx.daemon, detach_req(true, false)).expect_err("still detaching");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(e.message.contains("detaching"), "{}", e.message);
    let e = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect_err("not reusable");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    // The stuck stop ends: the helper goes on, publishes and is refused the
    // release.
    tx.send(()).expect("release the stop");
    let t0 = Instant::now();
    while state_of(&fx) == VolumeState::Detaching {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the slot was never freed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(state_of(&fx), VolumeState::Detached);
    assert!(
        !lease_released(&fx),
        "a detach given up by its watchdog never releases"
    );
    let again = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach again");
    assert!(matches!(again, Response::Attached(_)), "{again:?}");
}

/// Design 3.5 (Startup): a volume with a bucket is recovered on its own
/// thread, so the call that starts it returns at once; a bucket that does not
/// answer leaves the volume detached with "attach needed", no engine started.
#[test]
fn startup_recovery_of_a_backend_volume_does_not_block_and_says_attach_needed() {
    // The recovery waits 4 s for the bucket: started in line it would hold
    // this call that long.
    let fx = fixture_with("d-startup", Duration::from_secs(4));
    fx.host.hold_all(true);
    let d = Arc::clone(&fx.daemon);
    let t0 = Instant::now();
    assert!(d.recover_start_for_test(NAME), "recovery was not stopped");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "starting the recovery returned at once: {:?}",
        t0.elapsed()
    );
    fx.daemon.join_recovery();
    fx.host.hold_all(false);
    assert!(fx.daemon.attached().is_empty(), "nothing was started");
    let st = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    )
    .expect("status");
    let Response::VolumeStatus(s) = st else {
        panic!("{st:?}")
    };
    assert_eq!(s.state, VolumeState::Detached);
    let backend = s.backend.expect("the attach-needed note");
    let note = backend.attach_note.expect("the note is its own field");
    assert!(note.contains("attach needed: bucket unreachable"), "{note}");
    assert_eq!(
        backend.lease.state, "",
        "the lease state is the lease's word, not the attach note (review 55 dev 3)"
    );
    // The operator's attach (Reclaim: this host's own lease) works.
    let again = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    assert!(matches!(again, Response::Attached(_)), "{again:?}");
    let s = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    )
    .expect("status");
    let Response::VolumeStatus(s) = s else {
        panic!("{s:?}")
    };
    assert_eq!(
        s.backend.expect("an attached backend volume").attach_note,
        None,
        "the note is gone after an attach"
    );
}

// ------------------------------------------------------------ run E, part 1

/// Review 55 S1: a detach whose first call got through the stop and failed
/// later (a drain timeout) leaves the device stopping; the retry runs with its
/// own mode (here: no release), not the first call's.
#[test]
fn a_retried_detach_runs_with_the_current_calls_mode() {
    let fx = fixture("e-retry-mode");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    std::fs::write(fx.voldir.join("null-device-drain-fails-once"), b"").expect("marker");
    call(&fx.daemon, detach_req(true, false)).expect_err("the first drain fails");
    assert_eq!(state_of(&fx), VolumeState::Attached, "the slot is kept");
    assert_eq!(
        sh.mode(),
        lunixd::stack::DetachMode::Quiesce,
        "a failed detach leaves no release armed (review E S1)"
    );
    assert_eq!(fx.daemon.watchdogs_started_for_test(), 1);
    let r = call(&fx.daemon, detach_req(false, false)).expect("the retry");
    let Response::Detached { outcome } = r else {
        panic!("{r:?}")
    };
    let Some(DetachBody::LeftToExpire { reason, .. }) = outcome else {
        panic!("the retry asked for no release: {outcome:?}")
    };
    assert!(reason.contains("release not requested"), "{reason}");
    assert!(!lease_released(&fx), "the retry did not release");
    assert_eq!(
        fx.daemon.watchdogs_started_for_test(),
        2,
        "the retry started its own stall watchdog"
    );
}

/// Review E S1: a detach --release that failed after the stop leaves the mode
/// cell at `Quiesce`, so the SIGTERM that follows never releases the lease.
#[test]
fn a_failed_detach_then_sigterm_keeps_the_lease() {
    let fx = fixture("e-failed-term");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    std::fs::write(fx.voldir.join("null-device-drain-fails-once"), b"").expect("marker");
    call(&fx.daemon, detach_req(true, false)).expect_err("the drain fails");
    assert_eq!(
        sh.mode(),
        lunixd::stack::DetachMode::Quiesce,
        "no release is armed for the SIGTERM"
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    fx.daemon.set_exit_sender(tx);
    let (q, _) = fx.daemon.quiesce_all();
    q.expect("quiesce");
    assert!(
        !lease_released(&fx),
        "a SIGTERM after a failed detach is not a handoff: the lease is kept"
    );
}

/// Review E S2 (reverse order): a detach queued behind an attach that holds
/// the slot is not `Detaching`: `status` answers from the attach's cell.
#[test]
fn a_detach_queued_behind_an_attach_does_not_read_as_detaching() {
    let fx = fixture("e-queued-detach");
    drop_the_proof(&fx);
    let d = Arc::clone(&fx.daemon);
    let waiting = std::thread::spawn(move || {
        call(
            &d,
            attach_req(|a| {
                a.reclaim = true;
                a.wait_ms = Some(2500);
            }),
        )
    });
    let t0 = Instant::now();
    while !matches!(state_of(&fx), VolumeState::Attaching { .. }) {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "the attach never showed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let d = Arc::clone(&fx.daemon);
    let queued = std::thread::spawn(move || call(&d, detach_req(true, false)));
    // The queued detach would show first if it registered before the slot.
    for _ in 0..30 {
        let st = state_of(&fx);
        assert!(
            matches!(st, VolumeState::Attaching { .. }),
            "the attach is the holder: {st:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let e = waiting
        .join()
        .expect("attach thread")
        .expect_err("the lease stays held");
    assert_eq!(e.code, ErrorCode::LeaseHeld, "{e:?}");
    let e = queued
        .join()
        .expect("detach thread")
        .expect_err("nothing was attached");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
}

/// Review E S3: `mode` is a short call: behind an attach that holds the slot
/// it answers `Busy` at once, and writes nothing later.
#[test]
fn mode_behind_a_long_call_answers_busy() {
    let fx = fixture("e-mode-busy");
    drop_the_proof(&fx);
    let d = Arc::clone(&fx.daemon);
    let waiting = std::thread::spawn(move || {
        call(
            &d,
            attach_req(|a| {
                a.reclaim = true;
                a.wait_ms = Some(2000);
            }),
        )
    });
    let t0 = Instant::now();
    while !matches!(state_of(&fx), VolumeState::Attaching { .. }) {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "the attach never showed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let before = std::fs::read(fx.voldir.join("volume.json")).expect("volume.json");
    let d = Arc::clone(&fx.daemon);
    let r = answers_within(Duration::from_millis(1000), "mode", move || {
        call(
            &d,
            Request::Mode(lunix_iface::ctl::ModeRequest {
                name: NAME.into(),
                mode: lunix_iface::ctl::ModeKind::Async,
                interval_ms: Some(5000),
                max_unsynced: None,
            }),
        )
    });
    let e = r.expect_err("busy");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    waiting
        .join()
        .expect("attach thread")
        .expect_err("the lease stays held");
    assert_eq!(
        std::fs::read(fx.voldir.join("volume.json")).expect("volume.json"),
        before,
        "the refused call changed nothing"
    );
}

/// Review 55 S2: `status`, `list` and `attached` answer during a detach, and
/// an attach queued behind it does not read as `Attaching`.
#[test]
fn status_list_and_attached_answer_during_a_detach() {
    let fx = fixture("e-detach-cells");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    wait_half_armed(&fx);
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let (in_tx, in_rx) = std::sync::mpsc::channel::<()>();
    sh.add_pre_release_step(
        lunixd::stack::StopStage::Reaper,
        Box::new(move |_| {
            let _ = in_tx.send(());
            let _ = hold_rx.recv_timeout(Duration::from_secs(60));
            lunixd::stack::StepEnd::Idle
        }),
    )
    .expect("the registry is open");
    let d = Arc::clone(&fx.daemon);
    let detach = std::thread::spawn(move || call(&d, detach_req(true, false)));
    in_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the detach reached its stop");
    let status = |d: &Arc<Daemon>| {
        let st = call(d, Request::VolumeStatus(NameParam { name: NAME.into() })).expect("status");
        let Response::VolumeStatus(s) = st else {
            panic!("{st:?}")
        };
        s.state
    };
    // First with nothing else queued: each call answers from the detach's cell.
    let d = Arc::clone(&fx.daemon);
    let (state, listed, attached) =
        answers_within(Duration::from_secs(10), "the cells", move || {
            let l = call(&d, Request::VolumeList).expect("list");
            let Response::VolumeList { volumes } = l else {
                panic!("{l:?}")
            };
            (status(&d), volumes.len(), d.attached())
        });
    assert_eq!(state, VolumeState::Detaching);
    assert_eq!(listed, 1, "the volume is listed");
    assert!(attached.is_empty(), "a detaching volume is not attached");
    // Then with an attach queued behind the detach (its own cell is registered).
    let d = Arc::clone(&fx.daemon);
    let queued = std::thread::spawn(move || call(&d, attach_req(|a| a.reclaim = true)));
    let d = Arc::clone(&fx.daemon);
    let state = answers_within(Duration::from_secs(10), "status", move || {
        std::thread::sleep(Duration::from_millis(300));
        status(&d)
    });
    assert_eq!(
        state,
        VolumeState::Detaching,
        "a queued attach does not show as Attaching"
    );
    hold_tx.send(()).expect("release the stop");
    let r = detach.join().expect("detach thread").expect("detach");
    assert!(
        matches!(
            r,
            Response::Detached {
                outcome: Some(DetachBody::Released { .. })
            }
        ),
        "{r:?}"
    );
    let r = queued
        .join()
        .expect("attach thread")
        .expect("the queued attach");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
}

/// Waits (bounded) until a lease PUT is parked in the bucket: the helper's
/// release is on its way, so the release state is past its compare-exchange.
fn wait_for_a_held_lease_put(fx: &Fx) {
    let t0 = Instant::now();
    loop {
        let parked = fx
            .bucket
            .bucket()
            .held()
            .iter()
            .any(|h| h.kind == OpKind::Put && KeyKind::of(&h.key) == KeyKind::Lease);
        if parked {
            return;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "no lease write was parked"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Review 55 S3 and review E S7: the watchdog fires while the helper's release
/// is in flight (a held lease write). The timeout does not answer "left to
/// expire": it waits the release cap and answers what the release did. The
/// watchdog is fired by the test once the write is observed parked (a hook of
/// the null device), never by wall time.
#[test]
fn a_timeout_that_loses_to_the_release_answers_the_real_outcome() {
    let fx = fixture_cap("e-release-race", Duration::from_secs(4), |r| {
        r.engine_timeout = Some(Duration::from_secs(120));
    });
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    // The renewer writes the lease too: stop it, so the parked write is the
    // release.
    sh.authority().stop_renewer();
    fx.host
        .store()
        .script(OpKind::Put, "lease", Calls::Every, Fault::Hold);
    let d = Arc::clone(&fx.daemon);
    let detach = std::thread::spawn(move || call(&d, detach_req(true, false)));
    wait_for_a_held_lease_put(&fx);
    std::fs::write(fx.voldir.join("null-device-engine-timeouts"), b"1").expect("the hook");
    let r = detach
        .join()
        .expect("detach thread")
        .expect("the real outcome is answered");
    fx.bucket.bucket().release_all();
    let Response::Detached { outcome } = r else {
        panic!("{r:?}")
    };
    let Some(DetachBody::LeftToExpire { reason, .. }) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(reason.contains("not confirmed"), "{reason}");
    assert_eq!(state_of(&fx), VolumeState::Detached, "the volume is free");
}

/// Review E S6: the device times out again after the helper had answered. The
/// answer says what the detach did (here: the release was not confirmed), not
/// the generic "left to expire", and the volume frees itself once the device
/// finishes.
#[test]
fn a_second_timeout_after_the_answer_carries_the_known_outcome() {
    let fx = fixture_cap("e-second-timeout", Duration::from_secs(4), |r| {
        r.engine_timeout = Some(Duration::from_secs(120));
    });
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach");
    let sh = fx.daemon.remote_of(NAME).expect("the remote half");
    sh.authority().stop_renewer();
    fx.host
        .store()
        .script(OpKind::Put, "lease", Calls::Every, Fault::Hold);
    let d = Arc::clone(&fx.daemon);
    let detach = std::thread::spawn(move || call(&d, detach_req(true, false)));
    wait_for_a_held_lease_put(&fx);
    // Two forced timeouts: the first starts the race, the second is the
    // device's second quiesce after the helper ended.
    std::fs::write(fx.voldir.join("null-device-engine-timeouts"), b"2").expect("the hook");
    let e = detach
        .join()
        .expect("detach thread")
        .expect_err("the device did not finish in time");
    fx.bucket.bucket().release_all();
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(
        e.message.contains("not confirmed"),
        "the known outcome is reported: {}",
        e.message
    );
    // The next call that takes the slot finishes the volume.
    assert_eq!(state_of(&fx), VolumeState::Detached, "the volume is free");
}

/// Review 55 S8: a local volume whose startup attach fails gets no
/// "attach needed" backend note.
#[test]
fn a_local_volume_that_fails_at_startup_gets_no_backend_note() {
    let fx = fixture("e-local-note");
    let dir = fx.voldir.parent().expect("vols dir").join("loc");
    let r = call(
        &fx.daemon,
        Request::VolumeCreate(lunix_iface::ctl::VolumeCreate {
            name: "loc".into(),
            dir: dir.to_string_lossy().into_owned(),
            size_bytes: 4 << 20,
            chunk_size: 16 << 10,
            mode: lunix_iface::ctl::VolumeMode::Plain,
            compress: lunix_iface::ctl::Compress::Auto,
            id_len: 16,
            map_fanout: None,
            key_file: None,
            passphrase: None,
            store_max_percent: None,
        }),
    )
    .expect("create");
    let Response::VolumeCreated(created) = r else {
        panic!("{r:?}")
    };
    let dir = std::path::PathBuf::from(created.dir);
    // The start fails: another holder has the volume's `LOCK`.
    let held = lunixd::stack::lock_volume(&dir, &lunixd::stack::AttachCredential::default())
        .expect("hold LOCK");
    assert!(fx.daemon.recover_attach_for_test("loc"), "recovery went on");
    drop(held);
    let st = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: "loc".into() }),
    )
    .expect("status");
    let Response::VolumeStatus(s) = st else {
        panic!("{st:?}")
    };
    assert_eq!(s.state, VolumeState::Detached, "it did not start");
    assert!(s.backend.is_none(), "{:?}", s.backend);
}

/// Review 55 NIT: a probe that cannot read the volume (here `LOCK` is busy)
/// never makes the startup recover it in line: it may name a bucket.
#[test]
fn a_probe_that_cannot_tell_recovers_on_a_thread() {
    let fx = fixture("e-probe-unknown");
    let held = lunixd::stack::lock_volume(&fx.voldir, &lunixd::stack::AttachCredential::default())
        .expect("hold LOCK");
    let d = Arc::clone(&fx.daemon);
    assert!(d.recover_start_for_test(NAME));
    assert_eq!(
        fx.daemon.recovery_threads_for_test(),
        1,
        "started on a thread, not in line"
    );
    fx.daemon.join_recovery();
    drop(held);
}
