//! M17 X2 on MinIO: the two-daemon fencing scenarios F1, F3, F4, F5 (a held
//! request released late), F6 and F7 with a real clock, real MinIO and two
//! hosts that are not one process: host A is a child process of this test
//! binary (its own directory, its own in-process stack, its own bucket gate),
//! host B is this process. A real `SIGSTOP`/`SIGCONT`/`SIGKILL` is sent to A by
//! PID. The gates (`tests/exit2/tcpgate.py`) partition one host's bucket
//! traffic and park a request so that it is sent late.
//!
//! ```text
//! tests/exit2/x2.sh
//! ```
//!
//! The invariants are the in-process cell's (`exit2/x2/inv.rs`): the chain
//! verifies from the tip, every named object exists and `fsck --bucket --deep`
//! is clean (`fsck_backend`), the tip is not lost, no silent heal, the current
//! owner's data equals its oracle. Without the request log of the fault store
//! (the bucket is a real one) the one-writer-per-slot check is the chain's own
//! (`ChainMode::AfterGc`), and "the zombie wrote nothing past its fence" is the
//! chain from the tip plus the fsck: no commit above B's EPOCH names A.
//!
//! Every test **fails** without MinIO (`blocked: ...`); none skips. The lease
//! constants are `wire_k::lease_config()` (20 s, renewed every 500 ms, 5 s of
//! skew, 2 s of grace) on the real clock.
//!
//! # Negative controls
//!
//! `minio_x2_control_*`: a deliberately early steal (B takes the lease at once,
//! the F3 timing check turns red), a commit removed behind the bucket (the
//! chain check turns red).

#![cfg(all(feature = "testsupport", feature = "crashpoints"))]

#[path = "exit2/minio/mod.rs"]
mod minio;
mod wire_k;
#[allow(
    dead_code,
    reason = "the cell uses the bucket handles and the plan of the X1 helpers"
)]
#[path = "exit2/x1/mod.rs"]
mod x1;
#[allow(dead_code, reason = "the cell uses the invariants of the X2 helpers")]
#[path = "exit2/x2/mod.rs"]
mod x2;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_crypto::keyring::Unlock;
use lunix_format::{CryptoMode, VolumeUuid};
use lunix_fsck::Credentials;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::{DetachBody, ErrorCode, Secret};
use lunix_iface::sync::AuthorityState as _;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::import::{import, ImportCredential, ImportPorts, ImportRequest, NoImportPoints};
use lunix_sync::lease::{AcquireError, FsLeaseOwn};
use lunix_sync::publish::FsLocalObjects;
use lunix_sync::reconcile::ReconcileError;
use lunixd::bucket::{BackendFactory as _, BackendKind};
use lunixd::stack::{
    attach_backend, probe_volume, AddRequest, AttachBackendError, AttachCredential, BackendAttach,
    BackendAttached, Graveyard, LeaseMode, LeaseSetup, StackLiveSet,
};
use lunixd::testsupport::{
    close, Driver, MapRegistrar, Scratch, TestRng, TestVolume, VolumeBuilder,
};
use x1::dirbucket::{DirBucket, DirHost};
use x1::plan::{self, Op};
use x2::inv::{self, Snap};

const URL: &str = "s3://test-bucket/vol";
const CHILD_ENV: &str = "LUNIX_X2M_SPEC";
const PASS: &str = "x2m-test-passphrase";
const CS: u32 = 64 << 10;
/// The volume of these cells (plan: 1 GiB); the workload covers `plan::SIZE`.
const VOL: u64 = 1 << 30;

fn full() -> bool {
    std::env::var("LUNIX_EXIT2_FULL").is_ok_and(|v| v == "1")
}

fn seed_base() -> u64 {
    std::env::var("LUNIX_EXIT2_SEED_BASE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// MinIO and the gates are there, or the cell fails.
fn require() {
    assert!(
        minio::enabled(),
        "blocked: a MinIO cell needs LUNIX_EXIT2_MINIO=1 and the LUNIX_S3_TEST_* environment of \
         tools/minio.sh (run it through tests/exit2/x2.sh); it fails, it does not skip"
    );
    let _ = minio::env();
    for v in [
        "LUNIX_EXIT2_GATE_CTL",
        "LUNIX_EXIT2_GATE_A_CTL",
        "LUNIX_EXIT2_GATE_A_ENDPOINT",
    ] {
        assert!(
            std::env::var_os(v).is_some(),
            "blocked: {v} is not set (the bucket gates of tests/exit2/tcpgate.py)"
        );
    }
}

fn gate_a() -> minio::Gate {
    minio::Gate::at(Path::new(
        &std::env::var("LUNIX_EXIT2_GATE_A_CTL").expect("gate a"),
    ))
}

fn gate_b() -> minio::Gate {
    minio::Gate::from_env(minio::env()).expect("the main gate")
}

fn builder(parent: &Path) -> VolumeBuilder {
    VolumeBuilder::new(parent)
        .mode(CryptoMode::Integrity)
        .chunk_size(CS)
        .size_bytes(VOL)
        .small_journal(4)
        .passphrase(PASS)
}

fn credential() -> AttachCredential {
    AttachCredential {
        mode: Some(CryptoMode::Integrity),
        passphrase: Some(Secret::new(PASS.as_bytes().to_vec())),
        ..AttachCredential::default()
    }
}

fn fsck_credentials() -> Credentials {
    Credentials {
        key_file: None,
        passphrase: Some(Secret::new(PASS.as_bytes().to_vec())),
    }
}

fn attach_request(voldir: &Path, host: &DirHost, mode: LeaseMode) -> BackendAttach {
    let parent = voldir.parent().expect("parent");
    let tv = TestVolume::at(voldir, builder(parent), None).expect("volume");
    let cred = credential();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let mut op = tv.params();
    op.credential = cred.clone();
    op.clock = Some(Arc::clone(&clock));
    let probe = probe_volume(voldir, &cred).expect("probe");
    let lease = LeaseSetup {
        owner: host.owner(),
        config: wire_k::lease_config(),
        own: Arc::new(FsLeaseOwn::new(voldir)),
        audit: Arc::new(wire_k::NullAudit),
    };
    let mut a = BackendAttach::with_graveyard(
        op,
        probe,
        Arc::new(host.clone()),
        lease,
        Graveyard::new(Arc::new(|| false)),
    );
    a.mode = mode;
    a.poll = Duration::from_millis(100);
    a
}

fn ops_plan(seed: u64) -> Vec<Op> {
    plan::plan(seed, CS)
}

/// Runs plan ops `from..to` through `d`.
fn run_ops(d: &mut Driver, ops: &[Op], from: usize, to: usize) {
    for (i, op) in ops.iter().enumerate().take(to).skip(from) {
        let st = match op {
            Op::Write { off, .. } => d.write(0, *off, &plan::data(op), false),
            Op::Append { k, .. } => {
                d.write(0, plan::LOG_START + k * plan::BLOCK, &plan::data(op), false)
            }
            Op::Discard { off, len } => d.discard(0, *off, u32::try_from(*len).expect("len")),
            Op::Zero { off, len } => d.write_zeroes(0, *off, u32::try_from(*len).expect("len")),
            Op::Flush => d.flush(0),
        };
        assert!(st.is_ok(), "op {i} {op:?}: {st:?}");
    }
}

// ----------------------------------------------------------- host A, a child

/// What a child of host A is told (key=value lines).
#[derive(Clone, Debug)]
struct Spec {
    name: String,
    voldir: PathBuf,
    seed: u64,
    /// `work`: add the backend, attach, run the plan; `reattach`: attach again.
    kind: String,
    ops_to: usize,
    /// Wait for a held request (the churn plan, the collector's fast settings).
    churn: bool,
    ready: PathBuf,
    go: PathBuf,
    state: PathBuf,
}

impl Spec {
    fn write(&self, path: &Path) {
        let t = format!(
            "name={}\nvoldir={}\nseed={}\nkind={}\nops_to={}\nchurn={}\nready={}\ngo={}\nstate={}\n",
            self.name,
            self.voldir.display(),
            self.seed,
            self.kind,
            self.ops_to,
            u8::from(self.churn),
            self.ready.display(),
            self.go.display(),
            self.state.display()
        );
        std::fs::write(path, t).expect("spec");
    }

    fn read(path: &Path) -> Self {
        let t = std::fs::read_to_string(path).expect("spec");
        let m: BTreeMap<&str, &str> = t.lines().filter_map(|l| l.split_once('=')).collect();
        let g = |k: &str| *m.get(k).unwrap_or_else(|| panic!("spec key {k}"));
        Self {
            name: g("name").to_owned(),
            voldir: g("voldir").into(),
            seed: g("seed").parse().expect("seed"),
            kind: g("kind").to_owned(),
            ops_to: g("ops_to").parse().expect("ops_to"),
            churn: g("churn") == "1",
            ready: g("ready").into(),
            go: g("go").into(),
            state: g("state").into(),
        }
    }
}

fn fast_gc(p: &mut lunixd::stack::OpenParams) {
    p.gc = Some(lunix_gc::GcConfig {
        pass_interval: Duration::from_secs(10),
        busy_interval: Duration::from_secs(5),
        fast_recheck: Some(Duration::from_secs(1)),
        fast_recheck_always: true,
        ..lunix_gc::GcConfig::daemon()
    });
    p.gc_condemn_on_cut = lunix_engine::CondemnOnCut::On;
    p.gc_fast_recheck = lunixd::stack::FastRecheck::On(Duration::from_secs(1));
    p.tweak = Some(Arc::new(|c: &mut lunix_engine::EngineConfig| {
        if let Some(g) = &mut c.gc_params {
            g.read_timeout = Duration::ZERO;
            g.grace = Duration::from_secs(10);
        }
    }));
}

/// The child entry: nothing unless the scenario started this process.
#[test]
fn x2m_child() {
    let Some(path) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    child_a(&Spec::read(Path::new(&path)));
}

fn child_a(s: &Spec) {
    let bucket = DirBucket::named(&s.name);
    let host = bucket.host("x2m-host-a");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ops = if s.churn {
        plan::churn_plan(s.seed, CS)
    } else {
        ops_plan(s.seed)
    };
    let parent = s.voldir.parent().expect("parent");
    if s.kind == "work" {
        let vol = TestVolume::at(&s.voldir, builder(parent), None).expect("volume");
        let stack = vol
            .open_with(|p| {
                p.clock = Some(Arc::clone(&clock));
                if s.churn {
                    fast_gc(p);
                }
            })
            .expect("open");
        {
            let mut d = Driver::new(&stack).expect("driver");
            run_ops(&mut d, &ops, 0, 8);
            assert!(d.flush(0).is_ok());
        }
        stack.engine.commit_now(true).expect("a cut before the add");
        let lease = host
            .lease_deps(
                "main",
                URL,
                &vol.uuid,
                stack.crypto.meta().clone(),
                Arc::clone(&clock),
                Arc::new(FsLeaseOwn::new(&vol.voldir)),
            )
            .expect("lease deps");
        let probe = host.authority_probe("main", URL).expect("the doctor");
        let mut cfg = AddConfig::new("main", URL, 1 << 20);
        cfg.ack_plain = false;
        let req = AddRequest::new(
            cfg,
            lease,
            probe,
            Arc::new(StackLiveSet::new(&stack)),
            Arc::new(FsLocalObjects::new(&stack.voldir)),
        );
        stack.run_add(req).expect("the add");
        close(stack).expect("the local detach after the add");
    }
    let mut req = attach_request(&s.voldir, &host, LeaseMode::Reclaim);
    if s.churn {
        req.gc.grace = Duration::from_secs(15);
        fast_gc(&mut req.open);
    }
    let a = match attach_backend(req) {
        Ok(a) => a,
        Err(e) => {
            std::fs::write(&s.ready, format!("error {e}\n")).expect("ready");
            return;
        }
    };
    let mut d = Driver::new(&a.stack).expect("driver");
    let mut k = 0;
    if s.kind == "work" {
        k = s.ops_to.max(10);
        run_ops(&mut d, &ops, 8, k);
        assert!(d.flush(0).is_ok());
        a.stack.engine.commit_now(true).expect("a cut");
        let tip = a.stack.engine.tip().0;
        let t0 = Instant::now();
        while a.stack.engine.async_status().authority_tip < Some(tip) {
            assert!(
                t0.elapsed() < Duration::from_secs(120),
                "the cut was not published"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let device = d.read_all(plan::SIZE).expect("the device reads");
    let digest = fnv(&device);
    let fence = || {
        format!(
            "{:?}",
            a.stack.remote.as_ref().expect("remote").authority().fence()
        )
    };
    std::fs::write(
        &s.ready,
        format!(
            "ok epoch={} ops={k} tip={} digest={digest:x}\n",
            a.lease_epoch,
            a.stack.engine.tip().0 .0
        ),
    )
    .expect("ready");
    // Hold: the lease renews. On the command `write` the child appends
    // commits of a plan of its own that nobody else writes (so that what is
    // left of them shows); a churn child overwrites four chunks over and over
    // (the collector's food).
    let tail: Vec<Op> = if s.churn {
        plan::churn_plan(s.seed, CS)
    } else {
        plan::plan(s.seed.wrapping_add(1000), CS)
    }
    .into_iter()
    .filter(|o| matches!(o, Op::Write { .. }))
    .collect();
    let (mut j, mut writing) = (0usize, false);
    loop {
        let _ = std::fs::write(&s.state, fence());
        if let Ok(cmd) = std::fs::read_to_string(&s.go) {
            match cmd.trim() {
                "write" => writing = true,
                "release" => {
                    drop(d);
                    let body = wire_k::detach_release(a);
                    std::fs::write(&s.state, format!("released {body:?}")).expect("state");
                    return;
                }
                "kill" => {
                    rustix::process::kill_process(
                        rustix::process::getpid(),
                        rustix::process::Signal::KILL,
                    )
                    .expect("kill self");
                }
                _ => return,
            }
        }
        if writing {
            if let Some(Op::Write { off, len, n }) = tail.get(j % tail.len()).cloned() {
                let _ = d.write(
                    0,
                    off,
                    &lunixd::testsupport::payload(
                        n.wrapping_add(u64::try_from(j).expect("j")),
                        usize::try_from(len).expect("len"),
                    ),
                    false,
                );
                let _ = d.flush(0);
                let _ = a.stack.engine.commit_now(true);
            }
            j += 1;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

// ------------------------------------------------------------ the scenario

struct World {
    name: String,
    _scratch: Scratch,
    root: PathBuf,
    bucket: DirBucket,
    host_b: DirHost,
    uuid: VolumeUuid,
    seed: u64,
    a: Option<Child>,
    spec: Spec,
    /// B's imported volume directory (set by `b_import`).
    b_vol: std::cell::RefCell<PathBuf>,
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "timed out ({secs} s) waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl World {
    fn new(tag: &str, seed: u64, churn: bool) -> Self {
        require();
        let name = format!("{tag}-{seed}");
        let scratch = Scratch::new(&format!("x2m-{tag}"));
        let root = scratch.path().to_path_buf();
        let vol = builder(&root.join("a"))
            .create()
            .expect("create the volume");
        let bucket = DirBucket::named(&name);
        let host_b = bucket.host("x2m-host-b");
        gate_a().partition(false).expect("gate a");
        gate_b().partition(false).expect("gate b");
        let spec = Spec {
            name: name.clone(),
            voldir: vol.voldir.clone(),
            seed,
            kind: "work".into(),
            ops_to: 14,
            churn,
            ready: root.join("ready"),
            go: root.join("go"),
            state: root.join("state"),
        };
        Self {
            name,
            _scratch: scratch,
            root,
            bucket,
            host_b,
            uuid: vol.uuid,
            seed,
            a: None,
            spec,
            b_vol: std::cell::RefCell::new(PathBuf::new()),
        }
    }

    /// Starts host A (its own gate) and waits until it is attached and idle.
    /// Returns what it reported.
    fn start_a(&mut self, kind: &str) -> BTreeMap<String, String> {
        let _ = std::fs::remove_file(&self.spec.ready);
        let _ = std::fs::remove_file(&self.spec.go);
        self.spec.kind = kind.to_owned();
        let sp = self.root.join(format!("spec-a-{kind}"));
        self.spec.write(&sp);
        let mut cmd = Command::new(std::env::current_exe().expect("exe"));
        cmd.args(["--exact", "x2m_child", "--nocapture", "--test-threads=1"])
            .env(CHILD_ENV, &sp)
            .env(
                "LUNIX_EXIT2_ENDPOINT",
                std::env::var("LUNIX_EXIT2_GATE_A_ENDPOINT").expect("gate a endpoint"),
            )
            .env(
                "LUNIX_EXIT2_GATE_CTL",
                std::env::var("LUNIX_EXIT2_GATE_A_CTL").expect("gate a ctl"),
            )
            .env_remove("LUNIX_CRASH_AT");
        let log = std::fs::File::create(self.root.join(format!("a-{kind}.log"))).expect("log");
        let err = log.try_clone().expect("log");
        self.a = Some(cmd.stdout(log).stderr(err).spawn().expect("spawn A"));
        let ready = self.spec.ready.clone();
        let mut dead = None;
        wait_for("host A to attach and report", 300, || {
            if ready.exists() {
                return true;
            }
            if let Some(c) = self.a.as_mut() {
                if let Ok(Some(st)) = c.try_wait() {
                    dead = Some(st);
                    return true;
                }
            }
            false
        });
        if let Some(st) = dead {
            panic!("host A died at start ({st}):\n{}", self.a_log(kind));
        }
        let text = std::fs::read_to_string(&ready).expect("ready");
        assert!(
            text.starts_with("ok "),
            "host A: {text}\n{}",
            self.a_log(kind)
        );
        text.split_whitespace()
            .filter_map(|w| w.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    fn a_log(&self, kind: &str) -> String {
        std::fs::read_to_string(self.root.join(format!("a-{kind}.log")))
            .map(|t| {
                let l: Vec<&str> = t.lines().collect();
                l[l.len().saturating_sub(30)..].join("\n")
            })
            .unwrap_or_default()
    }

    fn a_pid(&self) -> rustix::process::Pid {
        let id = self.a.as_ref().expect("A runs").id();
        rustix::process::Pid::from_raw(i32::try_from(id).expect("pid")).expect("a pid")
    }

    fn signal_a(&self, sig: rustix::process::Signal) {
        rustix::process::kill_process(self.a_pid(), sig).expect("signal A (our own child, by PID)");
    }

    fn tell_a(&self, cmd: &str) {
        std::fs::write(&self.spec.go, cmd).expect("go");
    }

    fn a_state(&self) -> String {
        std::fs::read_to_string(&self.spec.state).unwrap_or_default()
    }

    fn reap_a(&mut self, secs: u64) {
        let c = self.a.as_mut().expect("A runs");
        wait_for("host A to end", secs, || {
            c.try_wait().expect("wait").is_some()
        });
        self.a = None;
    }

    fn b_dir(&self) -> PathBuf {
        self.b_vol.borrow().clone()
    }

    /// B's copy of the volume: an import of the bucket (the imported volume
    /// attaches like any other host's).
    fn b_import(&self, force: bool) {
        let dir = self.root.join("b");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let backend = self
            .host_b
            .open("main", URL, BackendKind::Data, clock)
            .expect("B's client");
        let registry = MapRegistrar::default();
        let journal_max = VolumeBuilder::new(&dir).default_journal_max();
        let tweak = move |j: &mut lunix_format::local::VolumeJson| j.journal_max = journal_max;
        let req = ImportRequest {
            name: "b",
            dir: &dir,
            backend_url: URL,
            volume: self.uuid,
            credential: Some(ImportCredential::Integrity(Unlock::Passphrase(
                PASS.as_bytes(),
            ))),
            fingerprint: None,
            pin: None,
            keyring_seq_seen: 0,
            force,
            at_commit: None,
            json: Some(&tweak),
        };
        let ports = ImportPorts {
            backend: &backend,
            points: &NoImportPoints,
            registrar: &registry,
            store: lunix_store::StoreOptions::default(),
        };
        let imported = import(&req, &ports).unwrap_or_else(|e| panic!("B's import: {e}"));
        *self.b_vol.borrow_mut() = imported.dir;
    }

    /// Sleeps until a lease A last renewed at or before `since` is past its
    /// validity: only `Steal` then takes the volume from A.
    fn past_validity(since: Instant) {
        let cfg = wire_k::lease_config();
        let whole = cfg.ttl + cfg.skew_allowance + Duration::from_secs(1);
        std::thread::sleep(whole.saturating_sub(since.elapsed()));
    }

    fn b_attach(
        &self,
        mode: LeaseMode,
        wait: Option<Duration>,
    ) -> Result<BackendAttached, AttachBackendError> {
        let mut req = attach_request(&self.b_dir(), &self.host_b, mode);
        req.wait = wait;
        attach_backend(req)
    }

    /// The newest commit slot in the bucket.
    fn published_tip(&self) -> u64 {
        *self
            .snap()
            .commits()
            .keys()
            .next_back()
            .expect("a commit in the bucket")
    }

    fn snap(&self) -> Snap {
        Snap {
            objects: self
                .bucket
                .image()
                .objects()
                .map(|(k, v)| (k.to_owned(), v.to_vec()))
                .collect(),
            ops: Vec::new(),
        }
    }

    /// The global invariants over the bucket and B (the current owner).
    fn invariants(&self, what: &str, b: &BackendAttached, want_device: &[u8], published: u64) {
        let observer = self.bucket.host("observer");
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let backend = observer
            .open("main", URL, BackendKind::Data, Arc::clone(&clock))
            .expect("observer");
        let mut bad = inv::fsck_backend(&backend, self.uuid, fsck_credentials(), clock.now(), &[]);
        let snap = self.snap();
        bad.extend(inv::chain_with(
            &snap,
            b.stack.crypto.meta(),
            inv::ChainMode::AfterGc,
        ));
        bad.extend(inv::tip_not_lost(&snap, published));
        bad.extend(inv::no_silent_heal(b, what));
        let mut d = Driver::new(&b.stack).expect("driver");
        let got = d.read_all(plan::SIZE).expect("the device reads");
        if got != want_device {
            let at = got.iter().zip(want_device).position(|(x, y)| x != y);
            bad.push(format!(
                "the owner's device differs from its oracle (first byte {at:?})"
            ));
        }
        inv::require(what, bad);
    }

    fn oracle(&self, k: usize) -> Vec<u8> {
        plan::state_after(&ops_plan(self.seed), k)
    }

    fn finish(&mut self) {
        if let Some(mut c) = self.a.take() {
            // Our own child: a stuck one is killed by PID after a polite end.
            let _ = c.kill();
            let _ = c.wait();
        }
        gate_a().partition(false).ok();
        gate_b().partition(false).ok();
        gate_a().release().ok();
        gate_b().release().ok();
        if let Some(m) = self.bucket.minio() {
            m.empty();
        }
        let _ = &self.name;
    }
}

/// A test that fails leaves no child behind: the child handle is ours, a
/// stopped child is continued first so that the kill is delivered at once.
impl Drop for World {
    fn drop(&mut self) {
        if let Some(c) = self.a.as_mut() {
            let _ = rustix::process::kill_process(
                rustix::process::Pid::from_raw(i32::try_from(c.id()).unwrap_or(0)).expect("a pid"),
                rustix::process::Signal::CONT,
            );
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn num(r: &BTreeMap<String, String>, k: &str) -> u64 {
    r.get(k)
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("A reported no {k}: {r:?}"))
}

fn lease_held(e: &AttachBackendError) -> bool {
    matches!(
        e,
        AttachBackendError::Reconcile(ReconcileError::Lease(AcquireError::LeaseHeld { .. }))
    ) && e.ctl().code == ErrorCode::LeaseHeld
}

fn seeds(n_full: u64) -> Vec<u64> {
    let n = if full() { n_full } else { 1 };
    (0..n).map(|i| seed_base() + i).collect()
}

fn report(what: &str, n: usize, t0: Instant) {
    let c = gate_b().counts().expect("counts");
    let a = gate_a().counts().expect("counts a");
    println!(
        "x2-minio {what}: {n} iteration(s) ok in {:.0} s; requests B {c:?} A {a:?}",
        t0.elapsed().as_secs_f64()
    );
}

// ------------------------------------------------------------------- F1

/// F1: A detaches with release; B attaches at once: no `LeaseHeld`, B's epoch
/// is A's plus one, B sees A's last published state.
fn f1(seed: u64) {
    let mut w = World::new("f1", seed, false);
    let r = w.start_a("work");
    let (ea, ka, tip) = (
        num(&r, "epoch"),
        usize::try_from(num(&r, "ops")).expect("ops"),
        num(&r, "tip"),
    );
    w.tell_a("release");
    w.reap_a(120);
    assert!(
        w.a_state().starts_with("released"),
        "A's detach: {}",
        w.a_state()
    );
    w.b_import(false);
    let t0 = Instant::now();
    let b = w
        .b_attach(LeaseMode::Normal, None)
        .unwrap_or_else(|e| panic!("F1: B must not meet {e}"));
    assert!(
        t0.elapsed() < Duration::from_secs(20),
        "B waited for a released lease"
    );
    assert_eq!(b.lease_epoch, ea + 1, "B's epoch is A's plus one");
    w.invariants("F1", &b, &w.oracle(ka), tip);
    let body = wire_k::detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    w.finish();
}

#[test]
fn minio_x2_f1_release_then_attach() {
    let t0 = Instant::now();
    let s = seeds(10);
    for seed in &s {
        f1(*seed);
    }
    report("F1", s.len(), t0);
}

// ------------------------------------------------------------------- F3

/// F3: A is killed (`kill -9`) with unpublished commits; B attaches after
/// TTL + skew and not before: A's unpublished commits are absent, B's EPOCH is
/// at the published tip + 1. `early`: the negative control (B steals at once).
fn f3(seed: u64, early: bool) {
    let cfg = wire_k::lease_config();
    let mut w = World::new("f3", seed, false);
    let r = w.start_a("work");
    let (ea, ka, tip) = (
        num(&r, "epoch"),
        usize::try_from(num(&r, "ops")).expect("ops"),
        num(&r, "tip"),
    );
    // A's later commits cannot reach the bucket: they stay unpublished.
    gate_a().partition(true).expect("partition A");
    w.tell_a("write");
    std::thread::sleep(Duration::from_secs(3));
    let t_kill = Instant::now();
    w.signal_a(rustix::process::Signal::KILL);
    w.reap_a(30);
    gate_a().partition(false).expect("heal A");
    // A is dead and nothing else writes: the bucket's tip is the published one.
    let published = w.published_tip();
    w.b_import(true);
    if !early {
        World::past_validity(t_kill);
    }
    let b = w
        .b_attach(LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("F3: B: {e}"));
    let took = t_kill.elapsed();
    // A renewed at least every 500 ms before it was cut off: its deadline was
    // at most `ttl` after the partition began, B may not take it before
    // `deadline + skew` (the shortest case: the last renewal landed just
    // before the partition, 3 s before the kill).
    let earliest = cfg.ttl + cfg.skew_allowance;
    let mut bad = Vec::new();
    if took + Duration::from_secs(3) + cfg.renew < earliest {
        bad.push(format!("an early takeover: B acquired {took:?} after the kill, the lease runs {earliest:?} past its last renewal"));
    }
    inv::require("F3: timing", bad);
    assert!(
        took < earliest + cfg.ttl,
        "B took the lease long after it could: {took:?}"
    );
    assert_eq!(b.lease_epoch, ea + 1);
    assert!(published >= tip, "the published tip went back");
    assert_eq!(
        b.epoch_slot.0,
        published + 1,
        "B's EPOCH is at the published tip + 1"
    );
    w.invariants("F3", &b, &w.oracle(ka), tip);
    let body = wire_k::detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    w.finish();
}

#[test]
fn minio_x2_f3_killed_owner_is_taken_over() {
    let t0 = Instant::now();
    let s = seeds(5);
    for seed in &s {
        f3(*seed, false);
    }
    report("F3", s.len(), t0);
}

/// An early steal turns the F3 timing check red.
#[test]
fn minio_x2_control_an_early_steal_turns_f3_red() {
    let r = std::panic::catch_unwind(|| f3(seed_base() + 900, true));
    assert!(r.is_err(), "an early takeover stayed green");
    let m = r
        .err()
        .and_then(|e| e.downcast_ref::<String>().cloned())
        .unwrap_or_default();
    assert!(m.contains("early takeover") || m.contains("F3"), "{m}");
}

// ------------------------------------------------------------------- F4

/// F4: A is partitioned from the bucket (local I/O goes on) for 2 x TTL; B
/// takes the lease after the deadline; the partition heals: A fences itself,
/// writes nothing B's chain names, and a later attach of A adopts B's chain.
fn f4(seed: u64) {
    let cfg = wire_k::lease_config();
    let mut w = World::new("f4", seed, false);
    let r = w.start_a("work");
    let (ea, ka) = (
        num(&r, "epoch"),
        usize::try_from(num(&r, "ops")).expect("ops"),
    );
    gate_a().partition(true).expect("partition A");
    w.tell_a("write");
    let t_cut = Instant::now();
    w.b_import(true);
    World::past_validity(t_cut);
    let b = w
        .b_attach(LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("F4: B: {e}"));
    assert!(
        t_cut.elapsed() >= cfg.ttl,
        "B took the lease while A's was valid"
    );
    assert_eq!(b.lease_epoch, ea + 1);
    // B writes on, the partition lasts 2 x TTL in all.
    let ops = ops_plan(seed);
    let mut d = Driver::new(&b.stack).expect("driver");
    run_ops(&mut d, &ops, ka, ka + 6);
    assert!(d.flush(0).is_ok());
    drop(d);
    b.stack.engine.commit_now(true).expect("a cut");
    let btip = b.stack.engine.tip().0;
    wait_for("B's cut to publish", 120, || {
        b.stack.engine.async_status().authority_tip >= Some(btip)
    });
    let left = (cfg.ttl * 2).saturating_sub(t_cut.elapsed());
    std::thread::sleep(left);
    gate_a().partition(false).expect("heal A");
    // A's next renewal or commit finds the lease B's: it fences itself.
    wait_for("A to fence itself", 90, || {
        let s = w.a_state();
        !s.is_empty() && !s.contains("Live")
    });
    println!("x2-minio F4: A's fence after the heal: {}", w.a_state());
    w.invariants("F4", &b, &w.oracle(ka + 6), btip.0);
    let body = wire_k::detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    // A's re-attach succeeds: it adopts B's chain; its device is B's final state.
    w.signal_a(rustix::process::Signal::KILL);
    w.reap_a(30);
    let r2 = w.start_a("reattach");
    assert_eq!(
        r2.get("digest").map(String::as_str),
        Some(format!("{:x}", fnv(&w.oracle(ka + 6))).as_str()),
        "A re-attached and did not adopt B's state (A reported {r2:?})"
    );
    w.tell_a("release");
    w.reap_a(120);
    w.finish();
}

#[test]
fn minio_x2_f4_partitioned_owner_is_stolen_from() {
    let t0 = Instant::now();
    let s = seeds(3);
    for seed in &s {
        f4(*seed);
    }
    report("F4", s.len(), t0);
}

// ------------------------------------------------------------------- F5

/// F5 (b), a real `SIGSTOP`: A is paused for 3 x TTL while a commit of its is
/// in flight (held at its gate); B takes over and writes; A resumes and the
/// held commit PUT is released late. The late PUT lands as a refusal or as a
/// valid lower-epoch commit B replayed: the chain verifies and B's data is B's.
fn f5_pause(seed: u64) {
    let cfg = wire_k::lease_config();
    let mut w = World::new("f5p", seed, false);
    let r = w.start_a("work");
    let (ka, tip) = (
        usize::try_from(num(&r, "ops")).expect("ops"),
        num(&r, "tip"),
    );
    // A's next commit PUT parks at its gate; the writer produces one at once.
    gate_a().hold("PUT", 1, "commits").expect("hold");
    w.tell_a("write");
    wait_for("A's commit PUT to park", 60, || {
        gate_a().held().is_ok_and(|n| n >= 1)
    });
    w.signal_a(rustix::process::Signal::STOP);
    std::thread::sleep(cfg.ttl * 3);
    w.b_import(true);
    let b = w
        .b_attach(LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("F5: B: {e}"));
    let ops = ops_plan(seed);
    let mut d = Driver::new(&b.stack).expect("driver");
    run_ops(&mut d, &ops, ka, ka + 5);
    assert!(d.flush(0).is_ok());
    drop(d);
    b.stack.engine.commit_now(true).expect("a cut");
    let btip = b.stack.engine.tip().0;
    wait_for("B's cut to publish", 120, || {
        b.stack.engine.async_status().authority_tip >= Some(btip)
    });
    // The zombie wakes and its request is sent late.
    w.signal_a(rustix::process::Signal::CONT);
    gate_a().release().expect("release");
    std::thread::sleep(Duration::from_secs(10));
    w.invariants(
        "F5 (late commit PUT)",
        &b,
        &w.oracle(ka + 5),
        btip.0.max(tip),
    );
    println!("x2-minio F5: A's fence after the late PUT: {}", w.a_state());
    let body = wire_k::detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    w.finish();
}

#[test]
fn minio_x2_f5_paused_owner_late_commit_put() {
    let t0 = Instant::now();
    let s = seeds(3);
    for seed in &s {
        f5_pause(*seed);
    }
    report("F5 pause", s.len(), t0);
}

/// F5 (c)/(d) and the repair twin: A's collector sends a remote DELETE batch,
/// the gate parks it; B steals and rewrites; the batch is released at a later
/// time. No object any chain names may be gone afterwards (`fsck --bucket
/// --deep` clean, the chain complete). A DELETE that never comes fails the
/// cell (the provocation must reach the event).
fn f5_held_delete(seed: u64) {
    let mut w = World::new("f5d", seed, true);
    let r = w.start_a("work");
    let (ka, tip) = (
        usize::try_from(num(&r, "ops")).expect("ops"),
        num(&r, "tip"),
    );
    let _ = (ka, tip);
    gate_a().hold("POST,DELETE", 1, "delete").expect("hold");
    // The writer overwrites a few chunks; the collector's passes find dead
    // segments and, after the remote grace, send their DELETE.
    w.tell_a("write");
    wait_for(
        "the collector's remote DELETE to park at the gate",
        400,
        || gate_a().held().is_ok_and(|n| n >= 1),
    );
    println!("x2-minio F5: a remote DELETE is parked at A's gate");
    // A is paused (a real SIGSTOP, by PID) with the DELETE in flight; B steals
    // (A's lease is still valid) and works.
    w.signal_a(rustix::process::Signal::STOP);
    w.b_import(true);
    let b = w
        .b_attach(LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("F5 delete: B: {e}"));
    let churn = plan::churn_plan(seed, CS);
    let mut d = Driver::new(&b.stack).expect("driver");
    run_ops(&mut d, &churn, 0, 40);
    assert!(d.flush(0).is_ok());
    drop(d);
    b.stack.engine.commit_now(true).expect("a cut");
    let btip = b.stack.engine.tip().0;
    wait_for("B's cut to publish", 120, || {
        b.stack.engine.async_status().authority_tip >= Some(btip)
    });
    std::thread::sleep(Duration::from_secs(5));
    // The zombie wakes and its parked DELETE is sent late.
    w.signal_a(rustix::process::Signal::CONT);
    gate_a().release().expect("release the DELETE late");
    std::thread::sleep(Duration::from_secs(10));
    let want = {
        let mut d = Driver::new(&b.stack).expect("driver");
        d.read_all(plan::SIZE).expect("B reads")
    };
    w.invariants("F5 (late DELETE)", &b, &want, btip.0);
    let body = wire_k::detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    w.finish();
}

#[test]
fn minio_x2_f5_held_delete_released_late() {
    let t0 = Instant::now();
    let s = seeds(2);
    for seed in &s {
        f5_held_delete(*seed);
    }
    report("F5 held DELETE", s.len(), t0);
}

// ------------------------------------------------------------------- F6

/// F6: B steals from a live owner: B acquires at once; A fences at its next
/// renewal; B's data is intact; A's unpublished commits are lost.
fn f6(seed: u64) {
    let mut w = World::new("f6", seed, false);
    let r = w.start_a("work");
    let (ea, ka, tip) = (
        num(&r, "epoch"),
        usize::try_from(num(&r, "ops")).expect("ops"),
        num(&r, "tip"),
    );
    w.b_import(true);
    let t0 = Instant::now();
    let b = w
        .b_attach(LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("F6: B: {e}"));
    assert!(t0.elapsed() < Duration::from_secs(60), "the steal waited");
    assert_eq!(b.lease_epoch, ea + 1);
    wait_for("A to fence itself", 60, || {
        let s = w.a_state();
        !s.is_empty() && !s.contains("Live")
    });
    println!("x2-minio F6: A's fence after the steal: {}", w.a_state());
    // The published state is the owner's; A's unpublished writes are lost.
    w.invariants("F6", &b, &w.oracle(ka), tip);
    let body = wire_k::detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    w.finish();
}

#[test]
fn minio_x2_f6_steal_from_a_live_owner() {
    let t0 = Instant::now();
    let s = seeds(3);
    for seed in &s {
        f6(*seed);
    }
    report("F6", s.len(), t0);
}

// ------------------------------------------------------------------- F7

/// F7: A and B attach simultaneously to a free volume, `rounds` times (50 on
/// MinIO): exactly one acquires per round, the loser gets `LeaseHeld`, one
/// EPOCH per epoch.
fn f7(seed: u64, rounds: u64) {
    let mut w = World::new("f7", seed, false);
    let r = w.start_a("work");
    let (mut epoch, ka, tip) = (
        num(&r, "epoch"),
        usize::try_from(num(&r, "ops")).expect("ops"),
        num(&r, "tip"),
    );
    w.tell_a("release");
    w.reap_a(120);
    w.b_import(true);
    // Two local copies of the volume, A's directory and B's, one process, two
    // hosts: the race is on the lease object.
    let host_a = w.bucket.host("x2m-host-a");
    let mut rng = TestRng::new(seed ^ 0xf7);
    let (mut a_wins, mut b_wins) = (0u64, 0u64);
    for round in 0..rounds {
        let da = rng.below(40);
        let db = rng.below(40);
        let (va, vb) = (w.spec.voldir.clone(), w.b_dir());
        let (ha, hb) = (host_a.clone(), w.host_b.clone());
        let (ra, rb) = std::thread::scope(|sc| {
            let ta = sc.spawn(move || {
                std::thread::sleep(Duration::from_millis(da));
                attach_backend(attach_request(&va, &ha, LeaseMode::Normal))
            });
            let tb = sc.spawn(move || {
                std::thread::sleep(Duration::from_millis(db));
                attach_backend(attach_request(&vb, &hb, LeaseMode::Normal))
            });
            (
                ta.join().expect("A's thread"),
                tb.join().expect("B's thread"),
            )
        });
        let (winner, loser_err, won_a) = match (ra, rb) {
            (Ok(a), Err(e)) => (a, e, true),
            (Err(e), Ok(b)) => (b, e, false),
            (Ok(_), Ok(_)) => panic!("round {round}: both attached"),
            (Err(x), Err(y)) => panic!("round {round}: neither attached: {x}; {y}"),
        };
        assert!(
            lease_held(&loser_err),
            "round {round}: the loser got {loser_err}, not LeaseHeld"
        );
        epoch += 1;
        assert_eq!(
            winner.lease_epoch, epoch,
            "round {round}: one EPOCH per epoch"
        );
        if won_a {
            a_wins += 1;
        } else {
            b_wins += 1;
        }
        let body = wire_k::detach_release(winner);
        assert!(
            matches!(body, DetachBody::Released { .. }),
            "round {round}: {body:?}"
        );
    }
    println!("x2-minio F7: {rounds} rounds, A won {a_wins}, B won {b_wins}");
    assert_eq!(a_wins + b_wins, rounds, "exactly one winner per round");
    let b = w
        .b_attach(LeaseMode::Normal, None)
        .unwrap_or_else(|e| panic!("F7 final: {e}"));
    w.invariants("F7", &b, &w.oracle(ka), tip);
    let body = wire_k::detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    w.finish();
}

#[test]
fn minio_x2_f7_simultaneous_attach() {
    let t0 = Instant::now();
    let rounds = if full() { 50 } else { 4 };
    f7(seed_base(), rounds);
    report("F7", usize::try_from(rounds).expect("rounds"), t0);
}

// ---------------------------------------------------------------- controls

/// A commit removed behind the bucket (one below the tip, after B attached)
/// turns the chain check red.
#[test]
fn minio_x2_control_a_lost_commit_turns_the_cell_red() {
    let r = std::panic::catch_unwind(|| {
        let mut w = World::new("ctl", seed_base() + 800, false);
        let r = w.start_a("work");
        let (ka, tip) = (
            usize::try_from(num(&r, "ops")).expect("ops"),
            num(&r, "tip"),
        );
        w.tell_a("release");
        w.reap_a(120);
        w.b_import(true);
        let b = w
            .b_attach(LeaseMode::Normal, None)
            .unwrap_or_else(|e| panic!("the control's attach: {e}"));
        // Green first: the same invariants hold before the damage.
        w.invariants("control (undamaged)", &b, &w.oracle(ka), tip);
        let mut keys: Vec<String> = w
            .snap()
            .objects
            .keys()
            .filter(|k| k.contains("commits/"))
            .cloned()
            .collect();
        keys.sort();
        let victim = keys
            .get(keys.len().saturating_sub(2))
            .cloned()
            .expect("a commit");
        w.bucket.tamper_delete(&victim);
        w.invariants("control (damaged)", &b, &w.oracle(ka), tip);
    });
    let m = r
        .err()
        .and_then(|e| e.downcast_ref::<String>().cloned())
        .expect("a lost commit stayed green");
    assert!(
        m.contains("control (damaged)"),
        "the control was red for another reason: {m}"
    );
}

/// The gate's partition is on one host only: B's gate passes while A's does not.
#[test]
fn minio_x2_control_a_partition_is_one_hosts() {
    require();
    gate_a().partition(true).expect("a");
    assert_eq!(gate_a().mode().expect("mode"), "partition");
    assert_eq!(gate_b().mode().expect("mode"), "pass");
    gate_a().partition(false).expect("a");
    assert_eq!(gate_a().mode().expect("mode"), "pass");
}
