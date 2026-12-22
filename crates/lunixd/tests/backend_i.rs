//! M16 run I over the control calls: the status of a volume with a bucket,
//! `gc --remote-scan`, the refusal of `gc --dry-run`, the audit lines of every
//! mutating call and the redaction of a planted secret, through
//! `Daemon::handle` over the fault-store bucket as the daemon's backend
//! factory (no device: `device = none`).

#![cfg(feature = "testsupport")]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use lunix_format::local::RegistryEntry;
use lunix_format::{CryptoMode, VolumeUuid};
use lunix_iface::ctl::{
    unsupported, Attach, BackendAdd, BackendRole, BackendStatus, Detach, ErrorCode, EvictionStatus,
    GcRequest, ModeKind, ModeRequest, NameParam, Request, Resize, Response, VolumeImport,
};
use lunixd::audit::Peer;
use lunixd::bucket::{BackendFactory, BackendKind};
use lunixd::config::{DaemonConfig, DeviceKind, RemoteConfig};
use lunixd::daemon::Daemon;
use lunixd::registry::Registry;
use lunixd::testsupport::{HostBucket, HostId, Scratch, TestBucket, VolumeBuilder};

const NAME: &str = "iv";
const URL: &str = "s3://test-bucket/vol";

/// The bucket client's call cap in the held-listing tests: well above the
/// 1.5 s bound they assert, so a call that ends within it did not wait for the
/// cap (kfix2 SHOULD 6).
const LONG_CAP: Duration = Duration::from_secs(10);
const _: () = assert!(LONG_CAP.as_secs() >= 6);

/// Releases every hold of the bucket when dropped, so a failed assert cannot
/// leave a parked request that hangs the fixture's teardown.
struct ReleaseOnDrop<'a>(&'a Fx);

impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.host.store().clear();
        self.0.bucket.bucket().release_all();
    }
}

struct Fx {
    scratch: Scratch,
    uuid: VolumeUuid,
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
        url: URL.into(),
        id: "main".into(),
        role: BackendRole::Authority,
        keep_store: false,
        ack_plain: false,
        accept_warnings: false,
    })
}

fn attach_req(f: impl FnOnce(&mut Attach)) -> Request {
    let mut a = Attach {
        name: NAME.into(),
        ..Attach::default()
    };
    f(&mut a);
    Request::Attach(a)
}

fn detach_req() -> Request {
    Request::Detach(Detach {
        name: NAME.into(),
        release: false,
        no_wait: false,
    })
}

fn gc_req(dry_run: bool, remote_scan: bool) -> Request {
    Request::Gc(GcRequest {
        name: NAME.into(),
        dry_run,
        remote_scan,
    })
}

/// A local volume registered in a daemon whose bucket factory is `wrap`.
fn fixture_with(
    name: &str,
    wrap: impl FnOnce(HostBucket) -> Arc<dyn BackendFactory>,
    tune: impl FnOnce(&mut DaemonConfig),
) -> Fx {
    let scratch = Scratch::new(name);
    let bucket = TestBucket::new();
    let tv = VolumeBuilder::new(scratch.path().join("vols"))
        .mode(CryptoMode::Integrity)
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
        uuid: tv.uuid,
        bucket,
        host,
        daemon,
    }
}

fn fixture(name: &str) -> Fx {
    fixture_with(name, |h| Arc::new(h), |_| {})
}

fn status_of(d: &Daemon) -> lunix_iface::ctl::VolumeStatusBody {
    let st = call(d, Request::VolumeStatus(NameParam { name: NAME.into() })).expect("status");
    let Response::VolumeStatus(s) = st else {
        panic!("{st:?}")
    };
    *s
}

fn backend_status_of(d: &Daemon) -> BackendStatus {
    status_of(d)
        .backend
        .expect("a volume with a backend has a backend status")
}

/// The volume with a backend attached to its bucket: attached local, a live
/// add, a detach that leaves the lease to expire, an attach that reclaims it.
fn backend_volume(fx: &Fx) {
    call(&fx.daemon, attach_req(|_| {})).expect("attach the local volume");
    call(&fx.daemon, add_req()).expect("the add");
    call(&fx.daemon, detach_req()).expect("detach");
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach with reclaim");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
}

/// Steps the collector until it adopted the remote half, which is what
/// `gc --remote-scan` needs (the test volume has no background ticks).
fn adopt(fx: &Fx) {
    let shared = fx.daemon.remote_of(NAME).expect("a remote half");
    let engine = fx.daemon.engine_of(NAME).expect("an engine");
    let t0 = Instant::now();
    while !shared.half().is_adopted() {
        assert!(t0.elapsed() < Duration::from_secs(60), "never adopted");
        // The driver arms the half first; a cut steps the collector after.
        if shared.half().is_armed() {
            engine.commit_now(true).expect("a cut steps the collector");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_status(fx: &Fx, what: &str, f: impl Fn(&BackendStatus) -> bool) -> BackendStatus {
    let t0 = Instant::now();
    loop {
        let s = backend_status_of(&fx.daemon);
        if f(&s) {
            return s;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "never: {what}: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ------------------------------------------------------------------ status

/// A backend gained by a live add runs no remote half and no evictor until its
/// next attach, and the status says so (design 3.3, runF deviation 1); the add's
/// own answer says it does not evict.
#[test]
fn live_add_status_says_gc_and_eviction_start_at_next_attach() {
    let fx = fixture("i-live-status");
    call(&fx.daemon, attach_req(|_| {})).expect("attach the local volume");
    assert_eq!(
        status_of(&fx.daemon).backend,
        None,
        "state exists: no backend yet"
    );
    let r = call(&fx.daemon, add_req()).expect("the add");
    let Response::BackendAdded(b) = r else {
        panic!("{r:?}")
    };
    assert!(!b.evicting, "a live add started an evictor");
    let s = backend_status_of(&fx.daemon);
    assert_eq!(s.eviction, EvictionStatus::StartsAtNextAttach);
    assert_eq!(s.eviction.text(), "eviction starts at next attach");
    assert!(s.remote_gc.starts_at_next_attach, "{s:?}");
    assert!(!s.remote_gc.armed, "{s:?}");
    assert!(s.authority_epoch >= 1, "the add's lease: {s:?}");
    assert_eq!(s.attach_note, None);
    // Kfix X6: the live add reaches no grace setting, so it must run no remote
    // collector or reaper before its next attach (which checks the grace): no
    // scan has run, no delete was sent, and nothing lists the bucket's
    // commits meanwhile.
    assert_eq!(s.remote_gc.scan_age_ms, None, "a scan ran: {s:?}");
    assert_eq!(s.remote_gc.sent, 0, "a delete was sent: {s:?}");
    let lists = || {
        fx.host
            .store()
            .calls(lunix_s3fault::OpKind::List, "/commits")
    };
    let before = lists();
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(
        lists(),
        before,
        "something scanned the bucket after the add"
    );
    assert_eq!(
        fx.host.store().calls(lunix_s3fault::OpKind::Delete, ""),
        0,
        "a reaper deleted after the add"
    );
    assert_eq!(
        fx.host
            .store()
            .calls(lunix_s3fault::OpKind::DeleteBatch, ""),
        0,
        "a reaper deleted after the add"
    );
    // The control: the same counter does rise once the next attach runs (it
    // reads the bucket's commits), so the flat count above was not a counter
    // that never moves.
    call(&fx.daemon, detach_req()).expect("detach");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach with reclaim");
    assert!(
        lists() > before,
        "state exists: the attach lists the commits ({} after {before})",
        lists()
    );
}

/// After the next attach the evictor runs and the half is no longer "at next
/// attach".
#[test]
fn an_attached_backend_volume_reports_its_evictor_and_its_half() {
    let fx = fixture("i-attached-status");
    backend_volume(&fx);
    let s = backend_status_of(&fx.daemon);
    assert_eq!(s.eviction, EvictionStatus::Running, "{s:?}");
    assert!(!s.remote_gc.starts_at_next_attach, "{s:?}");
    assert_eq!(s.lease.state, "held");
    assert!(s.lease.valid_for_ms.is_some_and(|v| v > 0), "{s:?}");
    assert!(s.authority_epoch >= 2, "{s:?}");
    adopt(&fx);
    assert!(
        wait_status(&fx, "armed", |s| s.remote_gc.armed)
            .remote_gc
            .armed
    );
}

// ---------------------------------------------------------------------- gc

/// `gc --dry-run` judges commits by the local rule only: on a volume with a
/// backend it is `unsupported` before any I/O, whether the backend was added
/// live or the volume attached with it.
#[test]
fn gc_dry_run_on_a_backend_volume_is_unsupported_before_any_io() {
    let fx = fixture("i-dry-run");
    call(&fx.daemon, attach_req(|_| {})).expect("attach the local volume");
    // A local volume still dry-runs.
    let r = call(&fx.daemon, gc_req(true, false)).expect("a local dry run");
    assert!(matches!(r, Response::Gc(_)), "{r:?}");
    call(&fx.daemon, add_req()).expect("the add");
    let ops = fx.bucket.ops().len();
    let e = call(&fx.daemon, gc_req(true, false)).expect_err("a live add");
    assert_eq!(e.code, ErrorCode::Unsupported, "{e:?}");
    assert_eq!(e.message, unsupported::GC_DRY_RUN_WITH_BACKEND);
    call(&fx.daemon, detach_req()).expect("detach");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach with reclaim");
    let ops_now = fx.bucket.ops().len();
    let e = call(&fx.daemon, gc_req(true, false)).expect_err("an attached backend");
    assert_eq!(e.code, ErrorCode::Unsupported, "{e:?}");
    assert_eq!(e.message, unsupported::GC_DRY_RUN_WITH_BACKEND);
    assert!(ops_now >= ops, "state exists");
    assert_eq!(
        fx.bucket.ops().len(),
        ops_now,
        "the refusal made no bucket call"
    );
}

/// `gc --remote-scan` needs a volume with a backend whose half the collector
/// adopted; each refusal is typed and answered before any scan.
#[test]
fn gc_remote_scan_refusals() {
    let fx = fixture("i-scan-refuse");
    // Detached.
    let e = call(&fx.daemon, gc_req(false, true)).expect_err("detached");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    call(&fx.daemon, attach_req(|_| {})).expect("attach the local volume");
    // No backend.
    let e = call(&fx.daemon, gc_req(false, true)).expect_err("no backend");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    assert!(e.message.contains("needs a volume with a backend"), "{e:?}");
    // A backend added live: its half starts at the next attach.
    call(&fx.daemon, add_req()).expect("the add");
    let e = call(&fx.daemon, gc_req(false, true)).expect_err("live add");
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    assert!(e.message.contains("next attach"), "{e:?}");
    call(&fx.daemon, detach_req()).expect("detach");
    call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach with reclaim");
    // Attached with a backend, the collector has not adopted the half yet.
    let shared = fx.daemon.remote_of(NAME).expect("remote");
    assert!(
        !shared.half().is_adopted(),
        "state exists: no step ran, so nothing is adopted"
    );
    let e = call(&fx.daemon, gc_req(false, true)).expect_err("not adopted");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(e.message.contains("not adopted"), "{e:?}");
}

/// The request makes the driver scan the bucket now, and the answer says what
/// the scan found. A detach that comes while the call waits ends it typed.
#[test]
fn gc_remote_scan_scans_and_a_detach_ends_the_call() {
    let fx = fixture("i-scan");
    backend_volume(&fx);
    adopt(&fx);
    // A run in the bucket this host never had: only a scan finds it.
    let be = fx
        .host
        .open(
            "main",
            URL,
            BackendKind::Data,
            Arc::new(lunix_iface::clock::SystemClock),
        )
        .expect("a client")
        .for_volume(&fx.uuid);
    let before = wait_status(&fx, "the first scan", |s| s.remote_gc.scan_age_ms.is_some());
    let key = be
        .volume_key(&lunix_format::paths::index_run(
            lunix_format::ObjId::new(1, 888_001).expect("an id"),
        ))
        .expect("key");
    be.put_plain(&key, vec![3u8; 64].into(), lunix_s3::Lane::Bulk)
        .expect("a stray run");
    let d = Arc::clone(&fx.daemon);
    let call_thread = std::thread::spawn(move || call(&d, gc_req(false, true)));
    let base = before
        .remote_gc
        .runs_without_local_file
        .expect("a scan of a whole index counted the runs");
    let after = wait_status(&fx, "the stray run is counted", |s| {
        s.remote_gc.runs_without_local_file > Some(base)
    });
    assert_eq!(
        after.remote_gc.runs_without_local_file,
        Some(base + 1),
        "{after:?}"
    );
    // The pass that follows the scan waits out its grace: the detach ends it
    // typed; a pass that was quick enough answers with the scan (both arms
    // run in practice, so both are checked).
    let r = call(&fx.daemon, detach_req());
    assert!(r.is_ok(), "{r:?}");
    let ended = call_thread.join().expect("the gc call");
    match ended {
        Ok(Response::Gc(s)) => {
            let scan = s.scan.expect("the answer carries the scan");
            assert!(scan.complete, "{scan:?}");
            assert!(scan.runs >= 1, "{scan:?}");
        }
        Err(e) => assert_eq!(e.code, ErrorCode::Busy, "{e:?}"),
        other => panic!("{other:?}"),
    }
}

/// Item 2: the config's `gc_remote_scan_ms` is what the driver rescans by.
/// With a one-second interval the scan's age never gets far past a second
/// while we watch for five; the default week would let it grow with the time.
#[test]
fn the_configured_scan_interval_reaches_the_driver() {
    let fx = fixture_with(
        "i-scan-cfg",
        |h| Arc::new(h),
        |c| c.remote.gc.scan = Duration::from_secs(1),
    );
    backend_volume(&fx);
    adopt(&fx);
    wait_status(&fx, "the first scan", |s| s.remote_gc.scan_age_ms.is_some());
    let t0 = Instant::now();
    let mut oldest = 0u64;
    let mut samples = 0u32;
    while t0.elapsed() < Duration::from_secs(5) {
        if let Some(a) = backend_status_of(&fx.daemon).remote_gc.scan_age_ms {
            oldest = oldest.max(a);
            samples += 1;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        samples > 20,
        "state exists: the age was read {samples} times"
    );
    assert!(
        oldest < 2_500,
        "no periodic scan: the age reached {oldest} ms"
    );
}

/// RC16: the bucket keeps the newest 1024 `gc/` objects. The driver deletes the
/// oldest beyond that after a scan, 16 a call, through the reaper; the newest
/// stay. (Evidence objects are put by hand: the scan only reads their names.)
#[test]
fn the_driver_prunes_old_evidence_beyond_the_keep() {
    use lunix_sync::reap::evidence::KEEP;
    let fx = fixture("i-evidence");
    call(&fx.daemon, attach_req(|_| {})).expect("attach the local volume");
    call(&fx.daemon, add_req()).expect("the add");
    call(&fx.daemon, detach_req()).expect("detach");
    let be = fx
        .host
        .open(
            "main",
            URL,
            BackendKind::Data,
            Arc::new(lunix_iface::clock::SystemClock),
        )
        .expect("a client")
        .for_volume(&fx.uuid);
    // 40 above the keep; the newest 1024 are passes 41..=1064.
    let total = u64::try_from(KEEP).expect("fits") + 40;
    for pass in 1..=total {
        let key = be
            .volume_key(&lunix_format::paths::gc_pass(pass).expect("a pass name"))
            .expect("key");
        be.put_plain(&key, vec![1u8; 16].into(), lunix_s3::Lane::Bulk)
            .expect("an evidence object");
    }
    let r = call(&fx.daemon, attach_req(|a| a.reclaim = true)).expect("attach with reclaim");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
    // The whole op log, not a view of it (review m16i M1): every DELETE the
    // bucket ever saw must be one of the 40 oldest `gc/` keys.
    let all_deletes = |fx: &Fx| -> Vec<String> { fx.bucket.deletes() };
    let t0 = Instant::now();
    while all_deletes(&fx).len() < 40 {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "pruned {} of 40",
            all_deletes(&fx).len()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let a further poll run: nothing more goes.
    std::thread::sleep(Duration::from_millis(2_500));
    let gone = all_deletes(&fx);
    assert_eq!(gone.len(), 40, "exactly the excess: {gone:?}");
    let oldest: Vec<String> = (1..=40u64)
        .map(|p| lunix_format::paths::gc_pass(p).expect("name"))
        .collect();
    for k in &gone {
        assert!(
            oldest.iter().any(|name| k.ends_with(&format!("/{name}"))),
            "a DELETE of a key that is not one of the 40 oldest gc/ objects: {k}"
        );
    }
    for name in &oldest {
        assert!(
            gone.iter().any(|k| k.ends_with(name.as_str())),
            "the oldest {name} went"
        );
    }
    let newest = lunix_format::paths::gc_pass(total).expect("name");
    assert!(
        gone.iter().all(|k| !k.ends_with(newest.as_str())),
        "the newest stays"
    );
}

// ------------------------------------------------------------------- audit

fn audit_lines(fx: &Fx) -> Vec<serde_json::Value> {
    let log = std::fs::read_to_string(fx.scratch.path().join("state").join("audit.log"))
        .unwrap_or_default();
    log.lines()
        .map(|l| serde_json::from_str(l).expect("a json line"))
        .collect()
}

/// The outcome word the audit gives a result.
fn outcome_of(r: &Result<Response, lunix_iface::ctl::CtlError>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) if e.code == ErrorCode::Unsupported => "unsupported",
        Err(_) => "error",
    }
}

/// Every mutating call leaves one line with its outcome, an override leaves an
/// intent line before it, and a call that changes nothing (status, list, a
/// local dry run) leaves none (design 2.4).
#[test]
fn audit_log_lines_for_mutating_calls() {
    let fx = fixture("i-audit");
    let mut expected: Vec<(&'static str, &'static str)> = Vec::new();
    let mut run = |req: Request, method: &'static str, intents: usize| {
        let r = call(&fx.daemon, req);
        for _ in 0..intents {
            expected.push((method, "intent"));
        }
        expected.push((method, outcome_of(&r)));
        r
    };
    let none = |fx: &Fx| audit_lines(fx).len();
    // Calls that change nothing leave no line.
    call(&fx.daemon, Request::Ping).expect("ping");
    call(&fx.daemon, Request::VolumeList).expect("list");
    call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    )
    .expect("status");
    call(
        &fx.daemon,
        Request::BackendList(NameParam { name: NAME.into() }),
    )
    .expect("backend ls");
    call(
        &fx.daemon,
        Request::GcStatus(NameParam { name: NAME.into() }),
    )
    .expect("gc status");
    assert_eq!(none(&fx), 0, "queries are not audited");
    // The mutating ones, each with its outcome.
    assert!(run(attach_req(|_| {}), "attach", 0).is_ok());
    assert!(run(add_req(), "backend_add", 0).is_ok());
    let _ = run(
        Request::Mode(ModeRequest {
            name: NAME.into(),
            mode: ModeKind::Async,
            interval_ms: None,
            max_unsynced: None,
        }),
        "mode",
        0,
    );
    let _ = run(
        Request::Resize(Resize {
            name: NAME.into(),
            size_bytes: 8 << 20,
        }),
        "resize",
        0,
    );
    // A dry run is not mutating; a real pass with an override leaves its intent.
    let r = call(&fx.daemon, gc_req(true, false));
    assert_eq!(outcome_of(&r), "unsupported", "{r:?}");
    assert!(run(gc_req(false, true), "gc", 1).is_err());
    assert!(run(detach_req(), "detach", 0).is_ok());
    let _ = run(attach_req(|a| a.steal = true), "attach", 1);
    let _ = run(
        Request::VolumeImport(VolumeImport {
            name: "imp".into(),
            url: URL.into(),
            dir: "/nonexistent-dir".into(),
            backend: Some("main".into()),
            credential: None,
            force: true,
        }),
        "volume_import",
        1,
    );
    let _ = run(attach_req(|a| a.floor_override = true), "attach", 1);
    let lines = audit_lines(&fx);
    let got: Vec<(String, String)> = lines
        .iter()
        .filter(|l| l.get("kind").is_none())
        .map(|l| {
            (
                l["method"].as_str().expect("a method").to_owned(),
                l["outcome"].as_str().expect("an outcome").to_owned(),
            )
        })
        .collect();
    let want: Vec<(String, String)> = expected
        .iter()
        .map(|(m, o)| ((*m).to_owned(), (*o).to_owned()))
        .collect();
    assert_eq!(got, want, "one line per mutating call, intent first");
    assert!(
        got.iter().filter(|(_, o)| o == "intent").count() >= 4,
        "state exists: overrides were exercised"
    );
    // The refused floor override is audited as `unsupported`.
    // Event lines (`kind`) come from background tasks and may follow it.
    let last = lines
        .iter()
        .rfind(|l| l.get("kind").is_none())
        .expect("a last call line");
    assert_eq!(last["outcome"], "unsupported");
    assert_eq!(last["overrides"], serde_json::json!(["floor_override"]));
}

// -------------------------------------------------------------- redaction

/// Collects every tracing event of the process (the daemon's calls run on
/// their own threads, so the subscriber is global).
#[derive(Default)]
struct Capture(Mutex<Vec<String>>);

struct Text<'a>(&'a mut String);

impl tracing::field::Visit for Text<'_> {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, " {}={v:?}", f.name());
    }
}

impl tracing::Subscriber for &'static Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        let mut line = e.metadata().target().to_owned();
        e.record(&mut Text(&mut line));
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(line);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn capture() -> &'static Capture {
    static C: OnceLock<&'static Capture> = OnceLock::new();
    C.get_or_init(|| {
        let c: &'static Capture = Box::leak(Box::default());
        tracing::subscriber::set_global_default(c).expect("one global subscriber");
        c
    })
}

/// The credentials in the daemon's environment and the secrets in a request's
/// URL appear nowhere a client or an operator reads: not in a response, in
/// `status`, in `backend ls`, in the audit log or in a log line. The bucket is
/// a closed loopback port, so the add fails after the credentials were read.
#[test]
fn redaction_no_secret_in_responses_status_audit_or_logs() {
    use lunixd::bucket::redact::{assert_clean, lookup, sentinel_env, SENTINELS};
    let cap = capture();
    let cfg_text = "backend.main.endpoint = \"http://127.0.0.1:1\"\nbackend.main.allow_http = true\nbackend.main.path_style = true\nbackend.main.region = \"us-east-1\"\nbackend.main.env_prefix = \"SMOKE\"";
    let parsed = DaemonConfig::parse(cfg_text).expect("config parses");
    let fx = fixture_with(
        "i-redact",
        |_| {
            Arc::new(lunixd::bucket::ConfigBackends::with_sources(
                &parsed,
                Arc::new(lunixd::bucket::runtime::BucketRuntime::new(1)),
                Box::new(lookup(&sentinel_env("SMOKE"))),
                Box::new(|| None),
            ))
        },
        |c| c.backends = parsed.backends.clone(),
    );
    let mut seen = String::new();
    let mut take = |what: &str, r: &Result<Response, lunix_iface::ctl::CtlError>| {
        seen.push_str(&format!("{what}: {r:?}\n"));
    };
    call(&fx.daemon, attach_req(|_| {})).expect("attach the local volume");
    // The add reads the credentials and fails at the bucket.
    let r = call(&fx.daemon, add_req());
    take("add", &r);
    assert!(r.is_err(), "nothing listens: {r:?}");
    // URLs that carry secrets: refused, and never echoed.
    for url in [
        "s3://AKIDSECRETUSER:URLSECRETPASSWORD@test-bucket/vol",
        "s3://test-bucket/vol?X-Amz-Signature=URLSECRETSIGNATURE",
        "s3://test-bucket/vol#URLSECRETFRAGMENT",
    ] {
        let r = call(
            &fx.daemon,
            Request::BackendAdd(BackendAdd {
                name: NAME.into(),
                url: url.into(),
                id: "main".into(),
                role: BackendRole::Authority,
                keep_store: false,
                ack_plain: false,
                accept_warnings: false,
            }),
        );
        take("add with a secret url", &r);
        assert!(r.is_err(), "{r:?}");
        let r = call(
            &fx.daemon,
            Request::VolumeImport(VolumeImport {
                name: "imp".into(),
                url: url.into(),
                dir: "/nonexistent-dir".into(),
                backend: Some("main".into()),
                credential: None,
                force: false,
            }),
        );
        take("import with a secret url", &r);
        assert!(r.is_err(), "{r:?}");
    }
    let r = call(
        &fx.daemon,
        Request::VolumeStatus(NameParam { name: NAME.into() }),
    );
    take("status", &r);
    let r = call(
        &fx.daemon,
        Request::BackendList(NameParam { name: NAME.into() }),
    );
    take("backend ls", &r);
    let r = call(&fx.daemon, Request::VolumeList);
    take("list", &r);
    let audit = std::fs::read_to_string(fx.scratch.path().join("state").join("audit.log"))
        .expect("the audit log");
    assert!(audit.contains("\"backend_add\""), "state exists: {audit}");
    let logs = cap.0.lock().unwrap_or_else(|p| p.into_inner()).join("\n");
    assert!(!logs.is_empty(), "state exists: the daemon logged");
    for (what, text) in [
        ("responses", &seen),
        ("audit log", &audit),
        ("log lines", &logs),
    ] {
        assert_eq!(assert_clean(text), Ok(()), "a credential in the {what}");
        for needle in [
            "URLSECRETPASSWORD",
            "URLSECRETSIGNATURE",
            "URLSECRETFRAGMENT",
            "AKIDSECRETUSER",
        ] {
            assert!(!text.contains(needle), "{needle} in the {what}");
        }
    }
    assert_eq!(SENTINELS.len(), 3, "state exists: the sentinels");
}

/// Review m16i S7 and m16ifix S1: the free-text paths of a volume that has a
/// bucket carry no credential: the answer of a scan that failed ("the scan
/// failed: {why}", from the bucket's own error), the status of the volume, the
/// audit lines the driver wrote and the log lines (the capture reads the
/// fields of every event). The listing fails with a provider-style 403 body
/// that echoes the three sentinels (the access key id of a real S3 body), so
/// the needle loop can fail: it fails when the client's error text lets the
/// body through. A fatal publisher stop is not forced here (it needs a lost
/// local object).
#[test]
fn redaction_covers_the_driver_text_of_a_backend_volume() {
    use lunixd::bucket::redact::{assert_clean, SENTINELS};
    let cap = capture();
    let body = format!(
        "<Error><Code>InvalidAccessKeyId</Code><AWSAccessKeyId>{}</AWSAccessKeyId>\
         <Message>{} {}</Message></Error>",
        SENTINELS[0].1, SENTINELS[1].1, SENTINELS[2].1
    );
    let leak = Mutex::new(None);
    let fx = fixture_with(
        "i-redact-driver",
        |h| {
            let (h, l) = h.with_list_leak(&body);
            *leak.lock().expect("leak slot") = Some(l);
            Arc::new(h)
        },
        |_| {},
    );
    let leak = leak
        .lock()
        .expect("leak slot")
        .take()
        .expect("the factory was wrapped");
    backend_volume(&fx);
    adopt(&fx);
    leak.set(true);
    let e = call(&fx.daemon, gc_req(false, true)).expect_err("the scan fails");
    leak.set(false);
    assert!(
        e.message.contains("the scan failed"),
        "state exists: the scan's own text was reached: {e:?}"
    );
    let status = format!("{:?}", backend_status_of(&fx.daemon));
    let r = call(&fx.daemon, detach_req());
    assert!(r.is_ok(), "{r:?}");
    let audit = std::fs::read_to_string(fx.scratch.path().join("state").join("audit.log"))
        .expect("the audit log");
    assert!(
        audit.contains("remote_half_armed"),
        "state exists: the driver's event lines are in the log: {audit}"
    );
    let logs = cap.0.lock().unwrap_or_else(|p| p.into_inner()).join("\n");
    for (what, text) in [
        ("the scan's answer", format!("{e:?}")),
        ("status", status),
        ("audit log", audit),
        ("log lines", logs),
    ] {
        assert_eq!(assert_clean(&text), Ok(()), "a credential in the {what}");
        for (var, needle) in SENTINELS {
            assert!(!text.contains(needle), "{var} in the {what}");
        }
    }
}

/// Review m16ifix S3 (m16i S5 at the call site): `gc --remote-scan` waits for
/// the driver's scan, and the driver is stuck in a held LIST. A detach starts:
/// the gc call gives up with a typed `Busy` within about a second, not after the
/// bucket client's call cap, and the detach itself is bounded. What ends the
/// wait is the driver's stop closing the scan desk (kfix SHOULD 6: the call has
/// no give-up predicate of its own: the borrow gate closes only after the
/// device and the driver are gone, so a borrow watch never woke it first).
#[test]
fn a_held_listing_does_not_pin_a_detach_behind_a_remote_scan() {
    use lunix_iface::ctl::ErrorCode;
    use lunix_s3fault::{Calls, Fault, OpKind};
    let fx = fixture_with(
        "i-held-list",
        |h| Arc::new(h.with_config(|c| c.call_cap = LONG_CAP)),
        |_| {},
    );
    backend_volume(&fx);
    adopt(&fx);
    fx.host
        .store()
        .script(OpKind::List, "", Calls::Every, Fault::Hold);
    let d = Arc::clone(&fx.daemon);
    let gc = std::thread::spawn(move || call(&d, gc_req(false, true)));
    let t0 = Instant::now();
    while !fx
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::List)
    {
        assert!(t0.elapsed() < Duration::from_secs(30), "no listing parked");
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    let d = Arc::clone(&fx.daemon);
    let detach = std::thread::spawn(move || {
        let r = call(&d, detach_req());
        let _ = tx.send(());
        r
    });
    let r = gc.join().expect("gc thread");
    let took = started.elapsed();
    let e = r.expect_err("the scan call ends with the detach");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(
        took < Duration::from_millis(1_500),
        "the gc call gave up with the detach, not with the call cap: {took:?}"
    );
    let ended = rx.recv_timeout(Duration::from_secs(30));
    fx.host.store().clear();
    fx.bucket.bucket().release_all();
    ended.expect("the detach is bounded");
    let r = detach.join().expect("detach thread");
    assert!(r.is_ok(), "{r:?}");
}

/// Kfix SHOULD 4: the same held listing under `QuiesceAll` (a shutdown): the
/// gc call ends with a typed `Busy` within about a second, not at the bucket
/// client's call cap, and the quiesce itself is bounded. The call has no
/// give-up predicate of its own (the borrow watch never fired first, kfix
/// SHOULD 6): a quiesce cancels the remote driver, whose end closes the scan
/// desk. This test is what pins that: a quiesce that stopped cancelling the
/// driver leaves the call at the cap, over the bound asserted here.
#[test]
fn a_held_listing_does_not_pin_a_quiesce_behind_a_remote_scan() {
    use lunix_iface::ctl::ErrorCode;
    use lunix_s3fault::{Calls, Fault, OpKind};
    let fx = fixture_with(
        "i-held-quiesce",
        |h| Arc::new(h.with_config(|c| c.call_cap = LONG_CAP)),
        |_| {},
    );
    backend_volume(&fx);
    adopt(&fx);
    // A quiesce asks the server to exit: this test has none, so the request
    // goes nowhere instead of ending the test process.
    let (exit_tx, _exit_rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    fx.daemon.set_exit_sender(exit_tx);
    let _release = ReleaseOnDrop(&fx);
    fx.host
        .store()
        .script(OpKind::List, "", Calls::Every, Fault::Hold);
    let d = Arc::clone(&fx.daemon);
    // The wait for the call is bounded: a desk close that does not wake it
    // fails this test instead of hanging it.
    let (gtx, grx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = gtx.send(call(&d, gc_req(false, true)));
    });
    let t0 = Instant::now();
    while !fx
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::List)
    {
        assert!(t0.elapsed() < Duration::from_secs(30), "no listing parked");
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    let d = Arc::clone(&fx.daemon);
    let quiesce = std::thread::spawn(move || {
        let r = d.handle(Peer::default(), Request::QuiesceAll).0;
        let _ = tx.send(());
        r
    });
    let r = grx
        .recv_timeout(Duration::from_secs(8))
        .expect("the scan call ended with the quiesce");
    let took = started.elapsed();
    let e = r.expect_err("the scan call ends with the quiesce");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    assert!(
        took < Duration::from_millis(1_500),
        "the gc call gave up with the quiesce, not with the call cap: {took:?}"
    );
    let ended = rx.recv_timeout(Duration::from_secs(30));
    fx.host.store().clear();
    fx.bucket.bucket().release_all();
    ended.expect("the quiesce is bounded");
    let r = quiesce.join().expect("quiesce thread");
    assert!(matches!(r, Ok(Response::Quiesced { .. })), "{r:?}");
}

// ----------------------------------------------- two volumes at a quiesce

/// Two local volumes `va` and `vb`, each with its own bucket prefix, in one
/// daemon.
fn two_volumes(name: &str) -> Fx {
    let scratch = Scratch::new(name);
    let bucket = TestBucket::new();
    let mut cfg = DaemonConfig {
        state_dir: scratch.path().join("state"),
        socket: scratch.path().join("ctl.sock"),
        dev_dir: scratch.path().join("dev"),
        device: DeviceKind::None,
        harden: false,
        queues: Some(1),
        remote: RemoteConfig {
            attach_poll: Duration::from_millis(200),
            quiesce_publish: Duration::from_secs(3),
            ..RemoteConfig::default()
        },
        ..DaemonConfig::default()
    };
    cfg.quiesce_timeout = Duration::from_secs(45);
    let mut reg = Registry::load(&cfg.registry()).expect("registry");
    let mut first = None;
    for n in ["va", "vb"] {
        let tv = VolumeBuilder::new(scratch.path().join("vols").join(n))
            .mode(CryptoMode::Integrity)
            .chunk_size(16 << 10)
            .size_bytes(4 << 20)
            .small_journal(4)
            .create()
            .expect("the volume");
        reg.insert(RegistryEntry {
            name: n.into(),
            uuid: tv.uuid.to_string(),
            directory: tv.voldir.to_string_lossy().into_owned(),
        })
        .expect("insert");
        first.get_or_insert(tv.uuid);
    }
    reg.save().expect("save");
    let host = bucket
        .host(HostId(0))
        .with_config(|c| c.call_cap = LONG_CAP);
    let daemon = Arc::new(
        Daemon::new(cfg)
            .expect("daemon")
            .with_backend_factory(Arc::new(host.clone())),
    );
    Fx {
        scratch,
        uuid: first.expect("a volume"),
        bucket,
        host,
        daemon,
    }
}

fn backend_volume_named(fx: &Fx, n: &str) {
    let req = |r: fn(String) -> Request| call(&fx.daemon, r(n.to_owned()));
    req(|name| {
        Request::Attach(Attach {
            name,
            ..Attach::default()
        })
    })
    .expect("attach the local volume");
    call(
        &fx.daemon,
        Request::BackendAdd(BackendAdd {
            name: n.into(),
            url: format!("s3://test-bucket/{n}"),
            id: "main".into(),
            role: BackendRole::Authority,
            keep_store: false,
            ack_plain: false,
            accept_warnings: false,
        }),
    )
    .expect("the add");
    req(|name| {
        Request::Detach(Detach {
            name,
            release: false,
            no_wait: false,
        })
    })
    .expect("detach");
    let r = req(|name| {
        Request::Attach(Attach {
            name,
            reclaim: true,
            ..Attach::default()
        })
    })
    .expect("attach with reclaim");
    assert!(matches!(r, Response::Attached(_)), "{r:?}");
    let shared = fx.daemon.remote_of(n).expect("a remote half");
    let engine = fx.daemon.engine_of(n).expect("an engine");
    let t0 = Instant::now();
    while !shared.half().is_adopted() {
        assert!(t0.elapsed() < Duration::from_secs(60), "never adopted");
        if shared.half().is_armed() {
            engine.commit_now(true).expect("a cut steps the collector");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Kfix2 SHOULD 6: with two volumes, a scan call on the second one ends with
/// the quiesce's start, not after the first volume's quiesce. The first
/// volume's quiesce is made slow (its publication is held, the drain waits its
/// bound of 3 s), so a driver that is cancelled only in its own volume's turn
/// leaves the call parked for those seconds. The mutants of this test: a
/// quiesce that does not cancel the driver (the call ends at the cap), a
/// cancel that waits for the volume's turn (the call ends after 3 s), and a
/// desk close that does not notify (the call never ends: the wait for it is
/// bounded here).
#[test]
fn a_scan_on_a_later_volume_does_not_wait_for_an_earlier_volumes_quiesce() {
    use lunix_s3fault::{Calls, Fault, OpKind};
    let fx = two_volumes("i-two-quiesce");
    backend_volume_named(&fx, "va");
    backend_volume_named(&fx, "vb");
    let (exit_tx, _exit_rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    fx.daemon.set_exit_sender(exit_tx);
    let _release = ReleaseOnDrop(&fx);
    // The first volume's publication, and the second volume's listing.
    fx.host
        .store()
        .script(OpKind::Put, "va/", Calls::Every, Fault::Hold);
    // A cut whose commit cannot be published: the quiesce's drain waits.
    fx.daemon
        .engine_of("va")
        .expect("an engine")
        .commit_now(true)
        .expect("a cut");
    fx.host
        .store()
        .script(OpKind::List, "vb/", Calls::Every, Fault::Hold);
    let (gtx, grx) = std::sync::mpsc::channel();
    let d = Arc::clone(&fx.daemon);
    std::thread::spawn(move || {
        let r = call(
            &d,
            Request::Gc(GcRequest {
                name: "vb".into(),
                dry_run: false,
                remote_scan: true,
            }),
        );
        let _ = gtx.send((Instant::now(), r));
    });
    let t0 = Instant::now();
    while !fx
        .bucket
        .bucket()
        .held()
        .iter()
        .any(|h| h.kind == OpKind::List)
    {
        assert!(t0.elapsed() < Duration::from_secs(30), "no listing parked");
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let (qtx, qrx) = std::sync::mpsc::channel();
    let d = Arc::clone(&fx.daemon);
    std::thread::spawn(move || {
        let r = d.handle(Peer::default(), Request::QuiesceAll).0;
        let _ = qtx.send((Instant::now(), r));
    });
    let (gc_end, r) = grx
        .recv_timeout(Duration::from_secs(8))
        .expect("the scan call ended with the quiesce's start");
    let e = r.expect_err("the scan call ends with the quiesce");
    assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
    let gc_took = gc_end.duration_since(started);
    assert!(
        gc_took < Duration::from_millis(1_500),
        "the scan call waited for an earlier volume's quiesce: {gc_took:?}"
    );
    let (q_end, r) = qrx
        .recv_timeout(Duration::from_secs(60))
        .expect("the quiesce is bounded");
    assert!(matches!(r, Ok(Response::Quiesced { .. })), "{r:?}");
    let q_took = q_end.duration_since(started);
    assert!(
        q_took >= Duration::from_millis(2_500),
        "state exists: the first volume's quiesce really was slow, so the scan call ended before it: {q_took:?}"
    );
}
