//! M16 run E over the control calls: `backend add`, `backend ls`, `mode`,
//! `volume import`, the long-call class and the audit fields, through
//! `Daemon::handle` and (for the call timeout) the real control server, over
//! the fault-store bucket as the daemon's backend factory (no device:
//! `device = none`).

#![cfg(feature = "testsupport")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::local::RegistryEntry;
use lunix_format::CryptoMode;
use lunix_iface::ctl::{
    Attach, BackendAdd, BackendRole, BackendRowState, Detach, ErrorCode, ModeApplied, ModeKind,
    ModeRequest, NameParam, Request, Response, VolumeImport, VolumeState, VolumeTier,
};
use lunixd::audit::Peer;
use lunixd::bucket::{BackendFactory, BackendKind, FactoryError};
use lunixd::config::{DaemonConfig, DeviceKind, RemoteConfig};
use lunixd::daemon::Daemon;
use lunixd::registry::Registry;
use lunixd::testsupport::{HostBucket, HostId, Scratch, TestBucket, VolumeBuilder};

const NAME: &str = "lv";

struct Fx {
    scratch: Scratch,
    voldir: std::path::PathBuf,
    uuid: String,
    bucket: TestBucket,
    host: HostBucket,
    daemon: Arc<Daemon>,
}

fn call(d: &Daemon, r: Request) -> Result<Response, lunix_iface::ctl::CtlError> {
    d.handle(Peer::default(), r).0
}

fn add_req(f: impl FnOnce(&mut BackendAdd)) -> Request {
    let mut a = BackendAdd {
        name: NAME.into(),
        url: "s3://test-bucket/vol".into(),
        id: "main".into(),
        role: BackendRole::Authority,
        keep_store: false,
        ack_plain: false,
        accept_warnings: false,
    };
    f(&mut a);
    Request::BackendAdd(a)
}

fn attach_req(f: impl FnOnce(&mut Attach)) -> Request {
    let mut a = Attach {
        name: NAME.into(),
        ..Attach::default()
    };
    f(&mut a);
    Request::Attach(a)
}

fn state_of(d: &Daemon, name: &str) -> VolumeState {
    let st = call(d, Request::VolumeStatus(NameParam { name: name.into() })).expect("status");
    let Response::VolumeStatus(s) = st else {
        panic!("{st:?}")
    };
    s.state
}

/// A local volume registered in a daemon whose bucket factory is the fault
/// store (`main` is configured).
fn fixture(name: &str, mode: CryptoMode) -> Fx {
    fixture_with(name, mode, |_| {})
}

fn fixture_with(name: &str, mode: CryptoMode, tune: impl FnOnce(&mut DaemonConfig)) -> Fx {
    fixture_full(name, mode, tune, |h| Arc::new(h))
}

fn fixture_full(
    name: &str,
    mode: CryptoMode,
    tune: impl FnOnce(&mut DaemonConfig),
    wrap: impl FnOnce(HostBucket) -> Arc<dyn BackendFactory>,
) -> Fx {
    let scratch = Scratch::new(name);
    let bucket = TestBucket::new();
    let tv = VolumeBuilder::new(scratch.path().join("vols"))
        .mode(mode)
        .chunk_size(16 << 10)
        .size_bytes(4 << 20)
        .small_journal(4)
        .create()
        .expect("the volume");
    let mut cfg = DaemonConfig {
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
    tune(&mut cfg);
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
            .with_backend_factory(wrap(host.clone())),
    );
    Fx {
        scratch,
        voldir: tv.voldir.clone(),
        uuid: tv.uuid.to_string(),
        bucket,
        host,
        daemon,
    }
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

/// The `tier` key of `volume.json`, read from the file.
fn tier_on_disk(fx: &Fx) -> String {
    let text = std::fs::read_to_string(fx.voldir.join("volume.json")).expect("volume.json");
    let v: serde_json::Value = serde_json::from_str(&text).expect("volume.json parses");
    v["tier"].as_str().expect("a tier key").to_owned()
}

fn backend_rows(fx: &Fx) -> Vec<lunix_iface::ctl::BackendRow> {
    let r = call(
        &fx.daemon,
        Request::BackendList(NameParam { name: NAME.into() }),
    )
    .expect("backend ls");
    let Response::BackendList { backends } = r else {
        panic!("{r:?}")
    };
    backends
}

// ------------------------------------------------------------ the socket

fn connect(sock: &std::path::Path) -> std::os::unix::net::UnixStream {
    let t0 = Instant::now();
    loop {
        match std::os::unix::net::UnixStream::connect(sock) {
            Ok(s) => return s,
            Err(e) => {
                assert!(
                    t0.elapsed() < Duration::from_secs(20),
                    "the server never listened: {e}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn send(s: &mut std::os::unix::net::UnixStream, id: u64, req: Request) {
    let payload = lunix_iface::ctl::to_payload(&lunix_iface::ctl::RequestFrame::new(id, req))
        .expect("encode");
    lunix_iface::ctl::write_frame(s, &payload, lunix_iface::ctl::MAX_FRAME).expect("send");
}

fn receive(
    s: &mut std::os::unix::net::UnixStream,
    within: Duration,
) -> Result<Response, lunix_iface::ctl::CtlError> {
    s.set_read_timeout(Some(within)).expect("timeout");
    let bytes = lunix_iface::ctl::read_frame(s, lunix_iface::ctl::MAX_FRAME).expect("a reply");
    let frame: lunix_iface::ctl::ResponseFrame = serde_json::from_slice(&bytes).expect("frame");
    match frame.result {
        lunix_iface::ctl::Outcome::Ok(r) => Ok(r),
        lunix_iface::ctl::Outcome::Err(e) => Err(e),
    }
}

// ------------------------------------------------------------ backend add

/// The live add on an attached local volume: the answer, the CONFIG in
/// `backend ls`, and a detach followed by an attach that takes the lease
/// back with the proof the add wrote.
#[test]
fn backend_add_on_an_attached_volume_then_detach_and_reclaim() {
    let fx = fixture("e-add-live", CryptoMode::Integrity);
    call(&fx.daemon, attach_req(|_| {})).expect("attach the local volume");
    assert!(backend_rows(&fx).is_empty(), "no backend yet");
    let r = call(&fx.daemon, add_req(|_| {})).expect("the add");
    let Response::BackendAdded(b) = r else {
        panic!("{r:?}")
    };
    assert_eq!(b.id, "main");
    assert_eq!(b.tier, VolumeTier::Cache);
    // Review E S4: what the answer says is what the next attach reads.
    assert_eq!(tier_on_disk(&fx), "cache", "the role is durable");
    assert!(b.epoch >= 1, "an epoch was claimed: {b:?}");
    // Review runF deviation 1: a live add persists the role but starts no
    // evictor (no stop registry exists for it); it evicts from the next attach.
    assert!(!b.evicting, "a live add started an evictor");
    let rows = backend_rows(&fx);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].id, "main");
    assert_eq!(rows[0].url, "s3://test-bucket/vol");
    assert_eq!(rows[0].role, BackendRole::Authority);
    assert_eq!(rows[0].state, BackendRowState::InSync);
    assert!(rows[0].authority);
    // A second add on the same volume is refused: it has a backend now.
    let e = call(&fx.daemon, add_req(|_| {})).expect_err("a second add");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    // The volume goes back to detached and attaches to its bucket, taking
    // its own lease back.
    let r = call(
        &fx.daemon,
        Request::Detach(Detach {
            name: NAME.into(),
            release: false,
            no_wait: false,
        }),
    )
    .expect("detach");
    assert!(matches!(r, Response::Detached { .. }), "{r:?}");
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach with reclaim");
    let Response::Attached(a) = r else {
        panic!("{r:?}")
    };
    assert!(a.lease_epoch.is_some(), "it attached to its bucket: {a:?}");
}

/// The add on a detached volume (the volume is opened without a device, the
/// way an interrupted add is resumed): the same answer, and the attach that
/// follows finds the bucket.
#[test]
fn backend_add_on_a_detached_volume() {
    let fx = fixture("e-add-detached", CryptoMode::Integrity);
    let r = call(&fx.daemon, add_req(|a| a.keep_store = true)).expect("the add");
    let Response::BackendAdded(b) = r else {
        panic!("{r:?}")
    };
    assert_eq!(b.tier, VolumeTier::Store, "--keep-store keeps a full store");
    assert_eq!(tier_on_disk(&fx), "store", "the role is durable");
    assert_eq!(state_of(&fx.daemon, NAME), VolumeState::Detached);
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach with reclaim");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
}

/// Review carry 27: a plain volume's add needs the acknowledgement of the
/// plain-backend warning; nothing is written to the bucket without it.
#[test]
fn backend_add_plain_needs_the_acknowledgement() {
    let fx = fixture("e-add-plain", CryptoMode::Plain);
    let e = call(&fx.daemon, add_req(|_| {})).expect_err("no ack");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    assert!(e.message.contains("plain"), "{}", e.message);
    assert!(
        fx.bucket.ops().iter().all(|o| !o.kind.is_mutation()),
        "nothing was written to the bucket"
    );
    let r = call(&fx.daemon, add_req(|a| a.ack_plain = true)).expect("acknowledged");
    assert!(matches!(r, Response::BackendAdded(_)), "{r:?}");
}

/// Typed refusals before any bucket call: a mirror, an id the daemon does not
/// configure, a URL that carries credentials.
#[test]
fn backend_add_refusals_come_before_any_io() {
    let fx = fixture("e-add-refuse", CryptoMode::Integrity);
    let e = call(&fx.daemon, add_req(|a| a.role = BackendRole::Mirror)).expect_err("mirror");
    assert_eq!(e.code, ErrorCode::Unsupported, "{e:?}");
    assert_eq!(
        e.message,
        lunix_iface::ctl::unsupported::BACKEND_ROLE_MIRROR
    );
    let e = call(&fx.daemon, add_req(|a| a.id = "other".into())).expect_err("not configured");
    assert_eq!(e.code, ErrorCode::BackendNotConfigured, "{e:?}");
    let e = call(
        &fx.daemon,
        add_req(|a| a.url = "s3://user:secret@test-bucket/vol".into()),
    )
    .expect_err("userinfo");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    assert!(!e.message.contains("secret"), "{}", e.message);
    let e = call(
        &fx.daemon,
        Request::BackendAdd(BackendAdd {
            name: "nope".into(),
            url: "s3://test-bucket/vol".into(),
            id: "main".into(),
            role: BackendRole::Authority,
            keep_store: false,
            ack_plain: false,
            accept_warnings: false,
        }),
    )
    .expect_err("no such volume");
    assert_eq!(e.code, ErrorCode::NotFound, "{e:?}");
    assert!(fx.bucket.ops().is_empty(), "no bucket call was made");
}

/// `status` answers `Adding{step}` while the add holds the slot.
#[test]
fn status_shows_adding_while_the_add_runs() {
    let fx = fixture("e-add-status", CryptoMode::Integrity);
    // The add stops at its first bucket write: the lease's CAS is parked.
    fx.host.hold_all(true);
    let d = Arc::clone(&fx.daemon);
    let adding = std::thread::spawn(move || call(&d, add_req(|_| {})));
    let t0 = Instant::now();
    let step = loop {
        let d = Arc::clone(&fx.daemon);
        let s = answers_within(Duration::from_secs(10), "status", move || {
            state_of(&d, NAME)
        });
        if let VolumeState::Adding { step } = s {
            break step;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "never Adding: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!step.is_empty());
    fx.host.hold_all(false);
    fx.host.store().release_all();
    // A quiesce ends the add at its next step; the answer is typed.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    fx.daemon.set_exit_sender(tx);
    let d = Arc::clone(&fx.daemon);
    let q = std::thread::spawn(move || d.quiesce_all().0);
    let r = answers_within(Duration::from_secs(30), "the add", move || {
        adding.join().expect("add thread")
    });
    q.join().expect("quiesce thread").expect("quiesce");
    // Either it was cancelled (Busy) or it finished before the flag was read.
    if let Err(e) = r {
        assert!(
            matches!(e.code, ErrorCode::Busy | ErrorCode::BucketUnreachable),
            "{e:?}"
        );
    }
}

// ------------------------------------------------------------ mode

#[test]
fn mode_answers_and_changes_the_cadence() {
    use lunix_iface::ctl::unsupported;
    let fx = fixture("e-mode", CryptoMode::Integrity);
    let mode = |m: ModeKind, interval: Option<u64>, max: Option<u64>| {
        call(
            &fx.daemon,
            Request::Mode(ModeRequest {
                name: NAME.into(),
                mode: m,
                interval_ms: interval,
                max_unsynced: max,
            }),
        )
    };
    let e = mode(ModeKind::Sync, None, None).expect_err("sync");
    assert_eq!(
        (e.code, e.message.as_str()),
        (ErrorCode::Unsupported, unsupported::MODE_SYNC)
    );
    let e = mode(ModeKind::WriteThrough, None, None).expect_err("write-through");
    assert_eq!(
        (e.code, e.message.as_str()),
        (ErrorCode::Unsupported, unsupported::MODE_WRITE_THROUGH)
    );
    // A local volume: `local` is what it is; `async` needs a backend.
    let r = mode(ModeKind::Local, None, None).expect("local on a local volume");
    assert_eq!(
        r,
        Response::Mode {
            mode: ModeKind::Local,
            applied: ModeApplied::Now
        }
    );
    let e = mode(ModeKind::Async, Some(5_000), None).expect_err("async without a backend");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    assert!(e.message.contains("backend add"), "{}", e.message);
    call(&fx.daemon, add_req(|_| {})).expect("the add");
    let e = mode(ModeKind::Local, None, None).expect_err("local on a backend volume");
    assert_eq!(
        (e.code, e.message.as_str()),
        (ErrorCode::Unsupported, unsupported::MODE_LOCAL_WITH_BACKEND)
    );
    // The cadence is written to volume.json and read at the next attach.
    let r = mode(ModeKind::Async, Some(7_000), Some(1 << 30)).expect("async");
    assert_eq!(
        r,
        Response::Mode {
            mode: ModeKind::Async,
            applied: ModeApplied::NextAttach
        }
    );
    let json = std::fs::read_to_string(fx.voldir.join("volume.json")).expect("volume.json");
    assert!(json.contains("\"interval_ms\": 7000"), "{json}");
    assert!(json.contains("\"unsynced_max\": 1073741824"), "{json}");
    // Nothing changed: applied now.
    let r = mode(ModeKind::Async, Some(7_000), None).expect("async, same");
    assert!(
        matches!(
            r,
            Response::Mode {
                applied: ModeApplied::Now,
                ..
            }
        ),
        "{r:?}"
    );
    // A value the volume refuses is typed.
    let e = mode(ModeKind::Async, Some(10), None).expect_err("interval below the floor");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
}

// ------------------------------------------------------------ volume import

/// Add a backend, detach with a release, import into another daemon's
/// directory, and attach the import: the volume is back.
#[test]
fn import_into_a_second_daemon_and_attach() {
    let fx = fixture("e-import-a", CryptoMode::Integrity);
    call(&fx.daemon, add_req(|_| {})).expect("the add");
    // The key the second host needs: the volume's key file.
    let key = fx.voldir.join("integrity.key");
    assert!(key.exists());
    let fx2 = fixture_on(&fx, "e-import-b");
    let url = format!("s3://test-bucket/vol/{}", fx.uuid);
    let dir = fx2.scratch.path().join("imports");
    std::fs::create_dir_all(&dir).expect("import dir");
    // The first host's lease is its own and unexpired: the import holds no
    // lease, so it works anyway (offline, no lease).
    let r = call(
        &fx2.daemon,
        Request::VolumeImport(VolumeImport {
            name: "imp".into(),
            url,
            dir: dir.to_string_lossy().into_owned(),
            backend: None,
            credential: Some(lunix_iface::ctl::Credential {
                key_file: Some(key.to_string_lossy().into_owned()),
                mode: Some(lunix_iface::ctl::VolumeMode::Integrity),
                ..lunix_iface::ctl::Credential::default()
            }),
            force: false,
        }),
    )
    .expect("the import");
    let Response::VolumeImported(i) = r else {
        panic!("{r:?}")
    };
    assert_eq!(i.uuid, fx.uuid);
    assert_eq!(i.tier, VolumeTier::Cache);
    assert_eq!(i.mode, lunix_iface::ctl::VolumeMode::Integrity);
    // It is registered and detached.
    assert_eq!(state_of(&fx2.daemon, "imp"), VolumeState::Detached);
    // The first host stopped without a release, so its lease is still live:
    // the second host takes it (--steal) and the volume attaches to its
    // bucket, whose CONFIG the import copied.
    let r = call(
        &fx2.daemon,
        Request::Attach(Attach {
            name: "imp".into(),
            credential: Some(lunix_iface::ctl::Credential {
                key_file: Some(key.to_string_lossy().into_owned()),
                mode: Some(lunix_iface::ctl::VolumeMode::Integrity),
                ..lunix_iface::ctl::Credential::default()
            }),
            steal: true,
            ..Attach::default()
        }),
    )
    .expect("the imported volume attaches");
    let Response::Attached(a) = r else {
        panic!("{r:?}")
    };
    assert!(a.lease_epoch.is_some(), "{a:?}");
    let r = call(
        &fx2.daemon,
        Request::BackendList(NameParam { name: "imp".into() }),
    )
    .expect("backend ls");
    let Response::BackendList { backends } = r else {
        panic!("{r:?}")
    };
    assert_eq!(backends.len(), 1, "{backends:?}");
    // The same name again is refused.
    let e = call(
        &fx2.daemon,
        Request::VolumeImport(VolumeImport {
            name: "imp".into(),
            url: format!("s3://test-bucket/vol/{}", fx.uuid),
            dir: dir.to_string_lossy().into_owned(),
            backend: None,
            credential: None,
            force: false,
        }),
    )
    .expect_err("the name is taken");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
}

/// `status` of a volume that is being imported (it has no registry entry
/// yet) answers `Importing{step}` from the call's progress cell.
#[test]
fn status_shows_importing_while_the_import_runs() {
    let fx = fixture("e-import-status", CryptoMode::Integrity);
    std::fs::create_dir_all(fx.scratch.path().join("d")).expect("import dir");
    // The import's first bucket read is parked until the status was seen.
    fx.host.hold_all(true);
    let d = Arc::clone(&fx.daemon);
    let dir = fx.scratch.path().join("d").to_string_lossy().into_owned();
    let importing = std::thread::spawn(move || {
        call(
            &d,
            Request::VolumeImport(VolumeImport {
                name: "imp".into(),
                url: "s3://test-bucket/vol/00000000-0000-4000-8000-000000000002".into(),
                dir,
                backend: None,
                credential: None,
                force: false,
            }),
        )
    });
    let t0 = Instant::now();
    loop {
        let d = Arc::clone(&fx.daemon);
        let st = answers_within(Duration::from_secs(10), "status", move || {
            call(&d, Request::VolumeStatus(NameParam { name: "imp".into() }))
        });
        if let Ok(Response::VolumeStatus(s)) = st {
            if let VolumeState::Importing { step } = s.state {
                assert_eq!(step, "import");
                break;
            }
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "never Importing");
        std::thread::sleep(Duration::from_millis(30));
    }
    fx.host.hold_all(false);
    fx.host.store().release_all();
    let r = importing.join().expect("import thread");
    assert!(r.is_err(), "there is no such volume: {r:?}");
    // The cell is gone with the call: the name is unknown again.
    let e = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: "imp".into() }),
    )
    .expect_err("no such volume");
    assert_eq!(e.code, ErrorCode::NotFound, "{e:?}");
}

/// A second daemon (another host of the same bucket).
fn fixture_on(first: &Fx, name: &str) -> Fx {
    let scratch = Scratch::new(name);
    let cfg = DaemonConfig {
        state_dir: scratch.path().join("state"),
        socket: scratch.path().join("ctl.sock"),
        dev_dir: scratch.path().join("dev"),
        device: DeviceKind::None,
        harden: false,
        queues: Some(1),
        ..DaemonConfig::default()
    };
    let host = first
        .bucket
        .host(HostId(1))
        .with_config(|c| c.call_cap = Duration::from_secs(2));
    let daemon = Arc::new(
        Daemon::new(cfg)
            .expect("daemon")
            .with_backend_factory(Arc::new(host.clone())),
    );
    Fx {
        scratch,
        voldir: std::path::PathBuf::new(),
        uuid: first.uuid.clone(),
        bucket: TestBucket::new(),
        host,
        daemon,
    }
}

/// Typed refusals of an import before any bucket call.
#[test]
fn volume_import_refusals_come_before_any_io() {
    let fx = fixture("e-import-refuse", CryptoMode::Integrity);
    std::fs::create_dir_all(fx.scratch.path().join("d")).expect("import dir");
    let imp = |url: &str, backend: Option<&str>| {
        call(
            &fx.daemon,
            Request::VolumeImport(VolumeImport {
                name: "imp".into(),
                url: url.into(),
                dir: fx.scratch.path().join("d").to_string_lossy().into_owned(),
                backend: backend.map(str::to_owned),
                credential: None,
                force: false,
            }),
        )
    };
    let e = imp("s3://test-bucket/vol", None).expect_err("no uuid in the url");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    let e = imp(&format!("s3://test-bucket/vol/{}", fx.uuid), Some("other"))
        .expect_err("backend not configured");
    assert_eq!(e.code, ErrorCode::BackendNotConfigured, "{e:?}");
    let e = imp(&format!("s3://u:p@test-bucket/vol/{}", fx.uuid), None).expect_err("userinfo");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    let e = imp(
        "s3://test-bucket/vol/00000000-0000-4000-8000-000000000001",
        None,
    )
    .expect_err("the volume is not in the bucket");
    assert_eq!(e.code, ErrorCode::NotFound, "{e:?}");
}

// ------------------------------------------------------------ audit

/// The audit line of every new mutating call: the backend id, the normalised
/// URL, the directory of an import, the overrides; an intent line before the
/// call for each override; `unsupported` as the outcome of a refused call.
#[test]
fn audit_lines_for_the_backend_calls() {
    let fx = fixture("e-audit", CryptoMode::Integrity);
    let _ = call(&fx.daemon, add_req(|a| a.keep_store = true));
    let _ = call(
        &fx.daemon,
        Request::VolumeImport(VolumeImport {
            name: "imp".into(),
            url: format!("s3://test-bucket/vol/{}?x=1", fx.uuid),
            dir: "/nonexistent-dir".into(),
            backend: Some("main".into()),
            credential: None,
            force: true,
        }),
    );
    let _ = call(
        &fx.daemon,
        attach_req(|a| {
            a.floor_override = true;
        }),
    );
    let _ = call(&fx.daemon, attach_req(|a| a.steal = true));
    let log =
        std::fs::read_to_string(fx.scratch.path().join("state").join("audit.log")).expect("log");
    let lines: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).expect("a json line"))
        .collect();
    let of = |method: &str| -> Vec<&serde_json::Value> {
        lines.iter().filter(|l| l["method"] == method).collect()
    };
    let add = of("backend_add");
    assert_eq!(
        add.len(),
        2,
        "an intent for keep_store, then the outcome: {add:?}"
    );
    assert_eq!(add[0]["outcome"], "intent");
    assert_eq!(add[0]["backend"], "main");
    assert_eq!(add[0]["url"], "s3://test-bucket/vol");
    assert_eq!(add[0]["overrides"], serde_json::json!(["keep_store"]));
    assert_eq!(add[1]["outcome"], "ok");
    // The refused URL (a query) is never written; the directory is.
    let imp = of("volume_import");
    assert!(!imp.is_empty());
    for l in &imp {
        assert!(l.get("url").is_none(), "a refused URL is not logged: {l}");
        assert_eq!(l["dir"], "/nonexistent-dir");
        assert_eq!(l["overrides"], serde_json::json!(["force"]));
    }
    assert_eq!(imp[0]["outcome"], "intent", "the intent comes first");
    let att = of("attach");
    assert_eq!(att[0]["outcome"], "intent");
    assert_eq!(att[0]["overrides"], serde_json::json!(["floor_override"]));
    assert_eq!(att[1]["outcome"], "unsupported");
    assert_eq!(att[1]["code"], "unsupported");
    assert_eq!(att[2]["overrides"], serde_json::json!(["steal"]));
    assert!(!log.contains("secret"), "no secret in the log");
}

/// Final review NIT: a URL with userinfo is refused without echoing it in the
/// reply or in the audit log, for an add and for an import.
#[test]
fn a_url_with_userinfo_is_never_echoed_or_logged() {
    let fx = fixture("e-redact", CryptoMode::Integrity);
    let e =
        call(&fx.daemon, add_req(|a| a.url = "s3://AK:SECRET@b/p".into())).expect_err("userinfo");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    assert!(!e.message.contains("SECRET"), "{}", e.message);
    assert!(!e.message.contains("AK:"), "{}", e.message);
    let e = call(
        &fx.daemon,
        Request::VolumeImport(VolumeImport {
            name: "imp".into(),
            url: format!("s3://AK:SECRET@b/p/{}", fx.uuid),
            dir: "/nonexistent-dir".into(),
            backend: Some("main".into()),
            credential: None,
            force: false,
        }),
    )
    .expect_err("userinfo");
    assert!(!e.message.contains("SECRET"), "{}", e.message);
    let log =
        std::fs::read_to_string(fx.scratch.path().join("state").join("audit.log")).expect("log");
    assert!(!log.is_empty(), "the refused calls were audited");
    assert!(!log.contains("SECRET"), "no secret in the log: {log}");
}

// ------------------------------------------------------------ long calls

/// A long call outlives `call_timeout_ms` and its progress is answered by
/// `status`: an attach that waits for a lease keeps waiting past a 1 s call
/// timeout, `status` shows `Attaching`, and the quiesce ends it with a typed
/// answer, not the call timeout's.
#[test]
fn long_calls_outlive_call_timeout_and_report_progress() {
    // The volume has a backend and a lease its own host cannot reclaim.
    let fx = fixture_with("e-long", CryptoMode::Integrity, |c| {
        c.call_timeout = Duration::from_secs(1);
    });
    call(&fx.daemon, add_req(|_| {})).expect("the add");
    std::fs::remove_file(fx.voldir.join("state").join("lease-own")).expect("drop the proof");
    let sock = fx.scratch.path().join("ctl.sock");
    let (listener, lock) = lunixd::server::bind(&sock, None)
        .expect("bind")
        .into_parts();
    let d = Arc::clone(&fx.daemon);
    let server = std::thread::spawn(move || {
        let _lock = lock;
        lunixd::server::run(d, listener, |_| {})
    });
    let mut waiting = connect(&sock);
    send(
        &mut waiting,
        1,
        attach_req(|a| {
            a.reclaim = true;
            a.wait_ms = Some(120_000);
        }),
    );
    // More than the call timeout later the call is still running.
    std::thread::sleep(Duration::from_millis(2_500));
    let mut other = connect(&sock);
    send(
        &mut other,
        2,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    );
    let st = receive(&mut other, Duration::from_secs(10));
    let Ok(Response::VolumeStatus(s)) = st else {
        panic!("{st:?}")
    };
    assert!(
        matches!(s.state, VolumeState::Attaching { .. }),
        "the long call is still attaching: {:?}",
        s.state
    );
    let d = Arc::clone(&fx.daemon);
    let quiesce = std::thread::spawn(move || d.quiesce_all().0);
    let reply = receive(&mut waiting, Duration::from_secs(30));
    let e = reply.expect_err("cancelled by the quiesce");
    assert_eq!(
        e.code,
        ErrorCode::Busy,
        "{e:?}: the call timeout did not cut it off"
    );
    assert!(
        !e.message.contains("did not finish within"),
        "{}",
        e.message
    );
    // A short call is still bounded by the call timeout: nothing to assert
    // here but the classification (`is_long_call`'s own test).
    quiesce.join().expect("quiesce thread").expect("quiesce");
    let code = server.join().expect("server thread").expect("server");
    assert_eq!(code, 0);
}

// ------------------------------------------------------------ cancel

/// A doctor that stops the add inside its preflight until the test lets it go.
#[derive(Debug)]
struct Gate {
    entered: std::sync::mpsc::Sender<()>,
    go: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl lunix_sync::backendadd::AuthorityProbe for Gate {
    fn verdict(&self) -> lunix_iface::Result<lunix_s3::doctor::Verdict> {
        let _ = self.entered.send(());
        let _ = self
            .go
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv_timeout(Duration::from_secs(60));
        Ok(lunix_s3::doctor::Verdict::Authority)
    }
}

/// The host's factory with the gated doctor.
#[derive(Debug)]
struct Gated {
    inner: HostBucket,
    gate: Arc<Gate>,
}

impl BackendFactory for Gated {
    fn configured(&self, id: &str) -> bool {
        self.inner.configured(id)
    }
    fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn lunix_iface::clock::Clock>,
    ) -> Result<lunix_s3::Backend, FactoryError> {
        self.inner.open(id, url, kind, clock)
    }
    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
        self.inner.runtime()
    }
    fn authority_probe(
        &self,
        _id: &str,
        _url: &str,
    ) -> Result<Arc<dyn lunix_sync::backendadd::AuthorityProbe>, FactoryError> {
        Ok(self.gate.clone())
    }
    fn server_time_ms(
        &self,
        id: &str,
        backend: &lunix_s3::Backend,
        clock: Arc<dyn lunix_iface::clock::Clock>,
    ) -> Result<i64, FactoryError> {
        self.inner.server_time_ms(id, backend, clock)
    }
}

/// Carry 20: a quiesce during an add does not wait for the whole add. The add
/// is inside its preflight when the quiesce starts; once it comes back to a
/// step boundary it stops, typed, and the quiesce goes through.
#[test]
fn shutdown_during_add_does_not_hang() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let gate = Arc::new(Gate {
        entered: entered_tx,
        go: std::sync::Mutex::new(go_rx),
    });
    let g = Arc::clone(&gate);
    let fx = fixture_full(
        "e-add-cancel",
        CryptoMode::Integrity,
        |_| {},
        move |inner| Arc::new(Gated { inner, gate: g }),
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    fx.daemon.set_exit_sender(tx);
    let d = Arc::clone(&fx.daemon);
    let adding = std::thread::spawn(move || call(&d, add_req(|_| {})));
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the add reached the doctor");
    let d = Arc::clone(&fx.daemon);
    let quiesce = std::thread::spawn(move || d.quiesce_all().0);
    // The quiesce raised its flag before it waits for the volume.
    let t0 = Instant::now();
    while !fx.daemon.is_quiescing() {
        assert!(t0.elapsed() < Duration::from_secs(20), "no quiesce");
        std::thread::sleep(Duration::from_millis(10));
    }
    go_tx.send(()).expect("let the doctor answer");
    let r = answers_within(Duration::from_secs(30), "the add", move || {
        adding.join().expect("add thread")
    });
    let e = r.expect_err("the add stopped at its next step");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(e.message.contains("shutting down"), "{}", e.message);
    answers_within(Duration::from_secs(30), "the quiesce", move || {
        quiesce.join().expect("quiesce thread").expect("quiesce");
    });
    assert!(
        fx.bucket.ops().iter().all(|o| !o.kind.is_mutation()),
        "nothing was written before the stop"
    );
}

/// Run J carry: a long call has a reply bound (its own bound plus the call
/// timeout), so an add stuck inside a hung bucket call is answered, typed and
/// with the bound named, and the call goes on in the daemon until it ends.
#[test]
fn a_long_call_past_its_bound_gets_a_reply() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let gate = Arc::new(Gate {
        entered: entered_tx,
        go: std::sync::Mutex::new(go_rx),
    });
    let g = Arc::clone(&gate);
    let fx = fixture_full(
        "e-add-bound",
        CryptoMode::Integrity,
        |c| {
            c.call_timeout = Duration::from_secs(1);
            c.full_timeout = Duration::from_secs(1);
        },
        move |inner| Arc::new(Gated { inner, gate: g }),
    );
    let sock = fx.scratch.path().join("ctl.sock");
    let (listener, lock) = lunixd::server::bind(&sock, None)
        .expect("bind")
        .into_parts();
    let d = Arc::clone(&fx.daemon);
    let server = std::thread::spawn(move || {
        let _lock = lock;
        lunixd::server::run(d, listener, |_| {})
    });
    let mut adding = connect(&sock);
    let t0 = Instant::now();
    send(&mut adding, 1, add_req(|_| {}));
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the add reached the doctor");
    // 1 s margin + 0.5 s hold budget + 1 + 2 + 4 s of retries.
    let reply = receive(&mut adding, Duration::from_secs(30));
    let e = reply.expect_err("the bound passed");
    let took = t0.elapsed();
    assert_eq!(e.code, ErrorCode::StillRunning, "{e:?}");
    assert!(
        e.message.contains("8500 ms"),
        "the bound is named: {}",
        e.message
    );
    assert!(
        took >= Duration::from_millis(8_000),
        "not before the bound: {took:?}"
    );
    // The add is still in the daemon: let it go and end the daemon.
    go_tx.send(()).expect("let the doctor answer");
    let d = Arc::clone(&fx.daemon);
    let quiesce = std::thread::spawn(move || d.quiesce_all().0);
    quiesce.join().expect("quiesce thread").expect("quiesce");
    let code = server.join().expect("server thread").expect("server");
    assert_eq!(code, 0);
}
