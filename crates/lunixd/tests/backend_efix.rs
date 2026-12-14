//! M16 run E fix round over the live `backend add`: what a detach, a SIGTERM
//! and an add on a detached volume leave of the lease. The lease's renewer is a
//! thread of this process, so these tests count the process's threads: every
//! test takes `SERIAL`, and this file is its own test binary.

#![cfg(target_os = "linux")]
#![cfg(feature = "testsupport")]

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lunix_format::local::RegistryEntry;
use lunix_format::CryptoMode;
use lunix_iface::ctl::{
    Attach, BackendAdd, BackendRole, Detach, DetachBody, ErrorCode, Request, Response,
};
use lunixd::audit::Peer;
use lunixd::bucket::{BackendFactory, BackendKind};
use lunixd::config::{DaemonConfig, DeviceKind, RemoteConfig};
use lunixd::daemon::Daemon;
use lunixd::registry::Registry;
use lunixd::testsupport::{HostBucket, HostId, KeyKind, Scratch, TestBucket, VolumeBuilder};

const NAME: &str = "lv";

/// One test at a time: the thread census below is process-wide.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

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

fn add_req() -> Request {
    Request::BackendAdd(BackendAdd {
        name: NAME.into(),
        url: "s3://test-bucket/vol".into(),
        id: "main".into(),
        role: BackendRole::Authority,
        keep_store: false,
        ack_plain: false,
        accept_warnings: false,
    })
}

fn attach_req(reclaim: bool) -> Request {
    Request::Attach(Attach {
        name: NAME.into(),
        reclaim,
        ..Attach::default()
    })
}

fn detach_req(release: bool) -> Request {
    Request::Detach(Detach {
        name: NAME.into(),
        release,
        no_wait: false,
    })
}

/// A local volume in a daemon whose bucket factory is the fault store.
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
    let cfg = DaemonConfig {
        state_dir: scratch.path().join("state"),
        socket: scratch.path().join("ctl.sock"),
        dev_dir: scratch.path().join("dev"),
        device: DeviceKind::None,
        harden: false,
        queues: Some(1),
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
    let host = bucket
        .host(HostId(0))
        .with_config(|c| c.call_cap = Duration::from_secs(2));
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

/// Lease renewer threads of this process (`comm` is cut to 15 bytes).
fn renewers() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("the task list")
        .filter_map(Result::ok)
        .filter(|t| {
            std::fs::read_to_string(t.path().join("comm"))
                .is_ok_and(|c| c.trim_end() == "lunix-lease-ren")
        })
        .count()
}

/// Waits (bounded) until no renewer is left.
fn renewers_gone(what: &str) {
    let t0 = Instant::now();
    while renewers() != 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "{what}: a lease renewer is still running"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The lease object as the bucket holds it, read without the volume's `LOCK`.
fn lease_released(fx: &Fx) -> bool {
    use lunix_format::paths;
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

fn lease_mutations(fx: &Fx) -> usize {
    fx.bucket
        .ops_of(KeyKind::Lease)
        .iter()
        .filter(|o| o.kind.is_mutation())
        .count()
}

/// Review E M1: the detach of a volume that got a live `backend add` is not a
/// local volume's. It answers that the lease is left to expire (exit 10 with
/// `--release`), releases nothing, and the renewer stops with the stack.
#[test]
fn detach_of_a_live_added_volume_is_left_to_expire_and_never_releases() {
    let _s = serial();
    let fx = fixture("efix-live-detach");
    call(&fx.daemon, attach_req(false)).expect("attach the local volume");
    call(&fx.daemon, add_req()).expect("the live add");
    assert_eq!(renewers(), 1, "the add's lease renews while attached");
    let writes = lease_mutations(&fx);
    let r = call(&fx.daemon, detach_req(true)).expect("detach --release");
    let Response::Detached { outcome } = r else {
        panic!("{r:?}")
    };
    let Some(DetachBody::LeftToExpire { reason, .. }) = outcome else {
        panic!("a live add answers as a volume with a bucket: {outcome:?}")
    };
    assert!(reason.contains("live add"), "{reason}");
    assert_eq!(
        lease_mutations(&fx),
        writes,
        "the detach wrote no lease object: no release CAS"
    );
    assert!(!lease_released(&fx), "the lease was not released");
    renewers_gone("after the detach");
}

/// Review E M1: a SIGTERM on a live-added stack is not a handoff either.
#[test]
fn sigterm_on_a_live_added_volume_never_releases() {
    let _s = serial();
    let fx = fixture("efix-live-term");
    call(&fx.daemon, attach_req(false)).expect("attach the local volume");
    call(&fx.daemon, add_req()).expect("the live add");
    let writes = lease_mutations(&fx);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    fx.daemon.set_exit_sender(tx);
    let (q, _) = fx.daemon.quiesce_all();
    q.expect("quiesce");
    assert_eq!(lease_mutations(&fx), writes, "no lease write at SIGTERM");
    assert!(!lease_released(&fx), "a SIGTERM is not a handoff");
}

/// Review E S5: an add on a detached volume closes its stack explicitly: the
/// renewer is gone when the call returns and nothing was released. The lease
/// is left to expire, so a plain attach is refused as held and `--reclaim`
/// (the proof in `state/lease-own`) takes it back.
#[test]
fn an_add_on_a_detached_volume_stops_its_renewer_and_releases_nothing() {
    let _s = serial();
    let fx = fixture("efix-detached-add");
    call(&fx.daemon, add_req()).expect("the add on the detached volume");
    renewers_gone("after the add");
    assert!(!lease_released(&fx), "no release at the end of the add");
    let e = call(&fx.daemon, attach_req(false)).expect_err("a plain attach meets the lease");
    assert_eq!(e.code, ErrorCode::LeaseHeld, "{e:?}");
    let r = call(&fx.daemon, attach_req(true)).expect("attach with --reclaim");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
}
