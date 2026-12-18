//! Tests of the attach with a bucket (M16 run C): the order of the flow, the
//! typed errors, the teardown rules (T1: stop the renewer, drop the lease,
//! never release) and the clock probe, over the fault-store bucket.
//!
//! `cargo test -p lunixd --features testsupport --lib stack::attach`

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use lunix_format::commit::Commit;
use lunix_format::{paths, CommitSeq, CryptoMode, TimeMs};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::ErrorCode;
use lunix_iface::sync::ControlCommits;
use lunix_iface::sync::FenceState;
use lunix_s3fault::{ClockOffset, OpKind, OpRecord};
use lunix_sync::lease::AuditEvent;

use super::*;
use crate::audit::{Audit, LeaseAudit};
use crate::testsupport::{
    payload, BackendOpts, BackendVolume, Driver, HostBucket, HostId, KeyKind, Scratch, TestBucket,
    TestVolume, VolumeBuilder,
};

fn builder(parent: &Path) -> VolumeBuilder {
    VolumeBuilder::new(parent)
        .mode(CryptoMode::Integrity)
        .chunk_size(16 << 10)
        .size_bytes(4 << 20)
        .small_journal(4)
        .manual()
}

struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _event: &AuditEvent) -> lunix_iface::Result<()> {
        Ok(())
    }
}

/// A clock whose monotonic time can be pushed forward: a host that was paused,
/// or whose lease ran out while it was away.
#[derive(Debug)]
pub(in crate::stack) struct JumpClock {
    jump_ns: AtomicU64,
}

impl JumpClock {
    pub(in crate::stack) fn new() -> Arc<Self> {
        Arc::new(Self {
            jump_ns: AtomicU64::new(0),
        })
    }

    pub(in crate::stack) fn jump(&self, by: Duration) {
        self.jump_ns.fetch_add(
            u64::try_from(by.as_nanos()).expect("a short jump"),
            Ordering::SeqCst,
        );
    }
}

impl Clock for JumpClock {
    fn now(&self) -> TimeMs {
        SystemClock.now()
    }

    fn monotonic(&self) -> Duration {
        SystemClock.monotonic() + Duration::from_nanos(self.jump_ns.load(Ordering::SeqCst))
    }

    fn sleep(&self, d: Duration) {
        SystemClock.sleep(d);
    }
}

/// The system clock that counts the threads asleep on it: a lease renewer
/// sleeps on its clock between renewals, so "nothing sleeps here" is "no
/// renewer runs", without waiting for a renewal that would not come.
struct CountingClock {
    asleep: AtomicU64,
}

impl CountingClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            asleep: AtomicU64::new(0),
        })
    }

    fn sleepers(&self) -> u64 {
        self.asleep.load(Ordering::SeqCst)
    }
}

impl Clock for CountingClock {
    fn now(&self) -> TimeMs {
        SystemClock.now()
    }

    fn monotonic(&self) -> Duration {
        SystemClock.monotonic()
    }

    fn sleep(&self, d: Duration) {
        self.asleep.fetch_add(1, Ordering::SeqCst);
        SystemClock.sleep(d);
        self.asleep.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A short lease so that a renewer's life shows in a test: a renewal every
/// 500 ms, a validity of 15 s.
pub(in crate::stack) fn lease_constants() -> LeaseConfig {
    LeaseConfig {
        ttl: Duration::from_secs(20),
        renew: Duration::from_millis(500),
        skew_allowance: Duration::from_secs(5),
        fence_grace: Duration::from_secs(2),
    }
}

/// A volume whose backend add ran on host 0 and whose stack was dropped: the
/// lease is still in the bucket (nothing released it) and host 0's own record
/// proves it is the host's.
pub(in crate::stack) struct World {
    pub(in crate::stack) _scratch: Scratch,
    pub(in crate::stack) bucket: TestBucket,
    pub(in crate::stack) tv: TestVolume,
    pub(in crate::stack) host: HostBucket,
    pub(in crate::stack) clock: Arc<dyn Clock>,
    /// The CONFIG's slot.
    pub(in crate::stack) slot: CommitSeq,
}

/// `unpublished_chunks` acknowledged writes are left in the journal.
pub(in crate::stack) fn world(name: &str, unpublished_chunks: u64) -> World {
    world_with(name, unpublished_chunks, false)
}

/// As [`world`]; with `backlog` the writes are cut into a commit that the
/// bucket refused (a publisher that could not reach it), so the volume has a
/// local commit above the bucket's tip (reconcile case (b)).
pub(in crate::stack) fn world_with(name: &str, unpublished_chunks: u64, backlog: bool) -> World {
    world_on(name, unpublished_chunks, backlog, None)
}

/// As [`world_with`] on the given clock (`None`: the system's).
pub(in crate::stack) fn world_on(
    name: &str,
    unpublished_chunks: u64,
    backlog: bool,
    clock: Option<Arc<dyn Clock>>,
) -> World {
    world_build(name, unpublished_chunks, backlog, clock, None)
}

/// A world whose volume held `cuts` cuts of 4 chunks when the add ran: the
/// segments, the map packs and the runs are in the bucket and still local.
pub(in crate::stack) fn world_data(name: &str) -> World {
    world_data_on(name, None)
}

/// As [`world_data`] on the given clock.
pub(in crate::stack) fn world_data_on(name: &str, clock: Option<Arc<dyn Clock>>) -> World {
    let fill = |stack: &VolumeStack| {
        let mut d = Driver::new(stack).expect("driver");
        for k in 0..2u64 {
            for c in 0..4u64 {
                let at = (k * 4 + c) * (16 << 10);
                let st = d.write(0, at, &payload(7 + k * 4 + c, 16 << 10), false);
                assert!(st.is_ok(), "write {c}: {st:?}");
            }
            stack.engine.commit_now(true).expect("cut");
        }
    };
    world_build(name, 0, false, clock, Some(Arc::new(fill)))
}

fn world_build(
    name: &str,
    unpublished_chunks: u64,
    backlog: bool,
    clock: Option<Arc<dyn Clock>>,
    prefill: Option<crate::testsupport::Prefill>,
) -> World {
    let scratch = Scratch::new(name);
    let bucket = TestBucket::new();
    let vol = builder(scratch.path())
        .with_backend(
            &bucket,
            HostId(0),
            BackendOpts {
                clock,
                prefill,
                ..BackendOpts::default()
            },
        )
        .expect("the add");
    let BackendVolume {
        tv,
        stack,
        host,
        clock,
        slot,
    } = vol;
    if backlog {
        refuse_commits(&host);
    }
    if unpublished_chunks > 0 {
        let mut d = Driver::new(&stack).expect("driver");
        for c in 0..unpublished_chunks {
            let st = d.write(0, c * (16 << 10), &payload(40 + c, 16 << 10), true);
            assert!(st.is_ok(), "write {c}: {st:?}");
        }
    }
    if backlog {
        stack.engine.commit_now(true).expect("the cut");
    }
    drop(stack);
    if backlog {
        host.store().clear();
    }
    let host = host.with_config(|c| c.call_cap = Duration::from_secs(1));
    World {
        _scratch: scratch,
        bucket,
        tv,
        host,
        clock,
        slot,
    }
}

/// The host's commit PUTs are refused (403, not transient).
pub(in crate::stack) fn refuse_commits(host: &HostBucket) {
    host.store().script(
        OpKind::Put,
        "commits/",
        lunix_s3fault::Calls::Every,
        lunix_s3fault::Fault::Status(403),
    );
}

pub(in crate::stack) fn request(w: &World, mode: LeaseMode) -> BackendAttach {
    let probe = probe_volume(&w.tv.voldir, &w.tv.credential()).expect("probe");
    let mut op = w.tv.params();
    op.clock = Some(Arc::clone(&w.clock));
    let lease = LeaseSetup {
        owner: w.host.owner(),
        config: lease_constants(),
        own: w.host.own().clone(),
        audit: Arc::new(NullAudit),
    };
    let mut a = BackendAttach::with_graveyard(
        op,
        probe,
        Arc::new(w.host.clone()),
        lease,
        Graveyard::new(Arc::new(|| false)),
    );
    a.mode = mode;
    a.poll = Duration::from_millis(100);
    a
}

pub(in crate::stack) fn attach_ok(w: &World) -> BackendAttached {
    attach_backend(request(w, LeaseMode::Reclaim)).expect("the attach")
}

/// Waits until the attach's remote driver armed the half (a detach before it
/// releases nothing, C1). Panics after a minute.
pub(in crate::stack) fn wait_armed(
    a: &BackendAttached,
) -> Arc<lunix_sync::reap::switch::SwitchHalf> {
    let half = a.stack.remote.as_ref().expect("remote").shared().half();
    let t0 = Instant::now();
    while !half.is_armed() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "the half was never armed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    half
}

pub(in crate::stack) fn lease_puts(w: &World) -> usize {
    w.bucket
        .ops_of(KeyKind::Lease)
        .iter()
        .filter(|r| r.kind == OpKind::Put && r.applied)
        .count()
}

/// The lease object as the bucket holds it, decoded.
pub(in crate::stack) fn lease_now(w: &World) -> lunix_format::lease::Lease {
    let meta = probe_volume(&w.tv.voldir, &w.tv.credential())
        .expect("probe")
        .unlocked
        .crypto()
        .meta()
        .clone();
    let backend = w
        .host
        .open(
            "main",
            "s3://test-bucket/vol",
            BackendKind::Data,
            Arc::clone(&w.clock),
        )
        .expect("backend")
        .for_volume(&w.tv.uuid);
    let key = backend.volume_key(&paths::lease()).expect("key");
    let got = backend.get(&key, 1024).expect("the lease object");
    meta.open_lease(&got.body).expect("the lease opens")
}

pub(in crate::stack) fn code_of(e: &AttachBackendError) -> ErrorCode {
    e.ctl().code
}

pub(in crate::stack) fn expect_err(
    r: Result<BackendAttached, AttachBackendError>,
    what: &str,
) -> AttachBackendError {
    match r {
        Ok(_) => panic!("{what}: the attach succeeded"),
        Err(e) => e,
    }
}

fn is_applied_put(r: &OpRecord, k: KeyKind) -> bool {
    r.kind == OpKind::Put && r.applied && KeyKind::of(&r.key) == k
}

#[test]
fn attach_with_backend_order() {
    let w = world("c-order", 0);
    let before = w.bucket.ops().len();
    let a = attach_ok(&w);
    let ops: Vec<_> = w.bucket.ops().into_iter().skip(before).collect();
    let lease_cas = ops
        .iter()
        .position(|r| is_applied_put(r, KeyKind::Lease))
        .expect("the lease CAS");
    let epoch_put = ops
        .iter()
        .position(|r| is_applied_put(r, KeyKind::Commits))
        .expect("the EPOCH PUT");
    // P1 reads only: nothing is written before the lease.
    assert!(
        ops[..lease_cas].iter().all(|r| !r.kind.is_mutation()),
        "a write before the lease CAS: {:?}",
        &ops[..lease_cas]
    );
    assert!(
        ops[..lease_cas]
            .iter()
            .any(|r| matches!(r.kind, OpKind::List | OpKind::Head | OpKind::Get)),
        "the tip was looked up before the lease"
    );
    assert!(lease_cas < epoch_put, "the lease comes before the EPOCH");
    // Between the lease and the EPOCH: backlog objects, commits and renewals
    // only, and no delete anywhere in an attach (I12).
    assert!(
        ops.iter()
            .all(|r| !matches!(r.kind, OpKind::Delete | OpKind::DeleteBatch)),
        "an attach deletes nothing"
    );
    assert!(
        ops[lease_cas + 1..epoch_put]
            .iter()
            .filter(|r| r.kind.is_mutation())
            .all(|r| matches!(
                KeyKind::of(&r.key),
                KeyKind::Commits
                    | KeyKind::Segments
                    | KeyKind::Packs
                    | KeyKind::Runs
                    | KeyKind::Lease
            )),
        "only backlog objects, commits and renewals between the lease and the EPOCH"
    );
    // No local cut before the confirm: the local tip is this attach's EPOCH,
    // one slot above the CONFIG (nothing was unpublished).
    assert_eq!(a.epoch_slot, w.slot.next().expect("next slot"));
    assert_eq!(a.stack.store.tip().expect("tip"), Some(a.epoch_slot));
    let bytes = lunix_iface::store::CommitStore::get(&a.stack.store, a.epoch_slot)
        .expect("the epoch commit");
    let codec: Arc<dyn CommitCodec> = a.stack.crypto.meta().clone();
    assert!(matches!(
        codec.open_commit(a.epoch_slot, &bytes).expect("opens"),
        Commit::Epoch(_)
    ));
    let remote = a.stack.remote.as_ref().expect("a remote part");
    assert_eq!(AuthorityState::epoch(remote.authority()).0, a.lease_epoch);
    assert_eq!(AuthorityState::fence(remote.authority()), FenceState::Live);
    assert_eq!(a.stack.index.dedup_scope(), a.lease_epoch);
}

/// The wrappers the engine opened over are armed, the authority last (the
/// fence reads `Claiming` from that moment on), and the tier is the segment
/// store.
#[test]
fn the_open_arms_the_wrappers_in_order() {
    let w = world("c-arm", 0);
    let a = attach_ok(&w);
    let sw = &a.stack.add.switches;
    let (pins, pressure, observer, authority) = (
        sw.pins.armed_at().expect("pins armed"),
        sw.pressure.armed_at().expect("pressure armed"),
        sw.observer.armed_at().expect("observer armed"),
        sw.authority.armed_at().expect("authority armed"),
    );
    assert!(
        authority > pins && authority > pressure && authority > observer,
        "the authority is armed last"
    );
    // E-a: the dedup scope is the lease's epoch. `BackendHost::open` checks it
    // with the hold still in force (a scope that is not raised fails the
    // attach there); this is the end state.
    assert_eq!(
        a.stack.index.dedup_scope(),
        a.lease_epoch,
        "the dedup scope is the lease's epoch"
    );
    let remote = a.stack.remote.as_ref().expect("remote");
    assert!(remote
        .tier()
        .is_some_and(|t| lunix_iface::store::SegmentStore::has_remote_tier(&t)));
    assert!(
        remote.tier_is_armed(),
        "the engine's segment and pack readers forward to the tier"
    );
}

#[test]
fn one_clock_is_enforced() {
    let w = world("c-clock", 0);
    let a = attach_ok(&w);
    let auth = a.stack.remote.as_ref().expect("remote").authority();
    assert!(
        std::ptr::addr_eq(Arc::as_ptr(auth.clock()), Arc::as_ptr(&a.stack.clock)),
        "the lease runs on the engine's clock"
    );
    assert!(
        std::ptr::addr_eq(Arc::as_ptr(&a.stack.clock), Arc::as_ptr(&w.clock)),
        "and that is the clock the attach was given"
    );
    let built = w.host.built();
    let caps: Vec<_> = built.iter().rev().take(2).collect();
    assert!(
        caps.iter()
            .any(|(k, c)| *k == BackendKind::Lease && *c <= Duration::from_secs(10)),
        "a lease client with a call cap of 10 s or less: {built:?}"
    );
}

#[test]
fn an_unconfigured_backend_is_refused_before_any_request() {
    let w = world("c-notconf", 0);
    let before = w.bucket.ops().len();
    let mut a = request(&w, LeaseMode::Reclaim);
    a.probe.backend.as_mut().expect("backend").id = "nowhere".into();
    let e = expect_err(attach_backend(a), "unconfigured backend");
    assert_eq!(code_of(&e), ErrorCode::BackendNotConfigured, "{e}");
    assert_eq!(w.bucket.ops().len(), before, "no request left");
}

#[test]
fn attach_refuses_zero_unsynced_max() {
    let w = world("c-zero", 0);
    let before = w.bucket.ops().len();
    let mut a = request(&w, LeaseMode::Reclaim);
    a.probe.json.commit.unsynced_max = 0;
    let e = expect_err(attach_backend(a), "zero unsynced_max");
    assert_eq!(code_of(&e), ErrorCode::Invalid, "{e}");
    assert_eq!(w.bucket.ops().len(), before, "no request left");
}

// ------------------------------------------------------------ clock probe

#[test]
fn attach_refuses_clock_skew() {
    let w = world("c-skew", 0);
    let before = w.bucket.ops().len();
    // A host an hour ahead of the bucket.
    w.host
        .set_clock_offset(Some(ClockOffset::Ahead(Duration::from_secs(3600))));
    let e = expect_err(attach_backend(request(&w, LeaseMode::Reclaim)), "skew");
    assert_eq!(code_of(&e), ErrorCode::ClockSkew, "{e}");
    assert!(
        matches!(e, AttachBackendError::ClockSkew { .. }),
        "the typed skew error: {e:?}"
    );
    assert_eq!(
        w.bucket.ops().len(),
        before,
        "the probe runs before the first bucket request of the attach"
    );
    // Within the allowance the same host attaches.
    w.host
        .set_clock_offset(Some(ClockOffset::Ahead(Duration::from_secs(1))));
    attach_ok(&w);
}

/// A clock that cannot be read is a refusal, never "assume fine".
#[derive(Debug)]
struct NoClock(HostBucket);

impl BackendFactory for NoClock {
    fn configured(&self, id: &str) -> bool {
        self.0.configured(id)
    }

    fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn Clock>,
    ) -> Result<Backend, FactoryError> {
        self.0.open(id, url, kind, clock)
    }

    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
        self.0.runtime()
    }

    fn server_time_ms(
        &self,
        id: &str,
        _backend: &Backend,
        _clock: Arc<dyn Clock>,
    ) -> Result<i64, FactoryError> {
        Err(FactoryError::ClockUnreadable {
            id: id.to_owned(),
            why: "the answer has no readable Date header",
        })
    }
}

#[test]
fn an_unreadable_bucket_clock_refuses_the_attach() {
    let w = world("c-noclock", 0);
    let before = w.bucket.ops().len();
    let mut a = request(&w, LeaseMode::Reclaim);
    a.factory = Arc::new(NoClock(w.host.clone()));
    let e = expect_err(attach_backend(a), "unreadable clock");
    assert_eq!(code_of(&e), ErrorCode::ClockSkew, "{e}");
    assert!(
        matches!(e, AttachBackendError::ClockUnreadable { .. }),
        "{e:?}"
    );
    assert_eq!(w.bucket.ops().len(), before, "no request left");
}

/// M17 c3 S4: an unreadable clock is a hard refusal even when the attach may
/// wait: it is not retried inside `--wait` (only an unanswered probe is).
#[test]
fn an_unreadable_bucket_clock_is_not_retried_within_the_wait() {
    let w = world("c-noclock-wait", 0);
    let mut a = request(&w, LeaseMode::Reclaim);
    a.factory = Arc::new(NoClock(w.host.clone()));
    a.wait = Some(Duration::from_secs(600));
    let t0 = Instant::now();
    let e = expect_err(attach_backend(a), "unreadable clock");
    assert!(
        matches!(e, AttachBackendError::ClockUnreadable { .. }),
        "{e:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "the refusal came at once, not after the wait: {:?}",
        t0.elapsed()
    );
}

// ------------------------------------------------- lease and bucket waits

#[test]
fn a_held_lease_is_typed_and_waiting_checks_cancel() {
    let w = world("c-held", 0);
    // Normal mode: this host's own live lease is held without the reclaim.
    let e = expect_err(attach_backend(request(&w, LeaseMode::Normal)), "held");
    assert_eq!(code_of(&e), ErrorCode::LeaseHeld, "{e}");

    // With a wait the attach polls in slices and a cancel ends it at the next
    // slice boundary, long before the wait bound.
    let mut a = request(&w, LeaseMode::Normal);
    a.wait = Some(Duration::from_secs(60));
    let progress = Arc::clone(&a.progress);
    let t0 = Instant::now();
    let canceller = {
        let progress = Arc::clone(&progress);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            progress.cancel();
        })
    };
    let e = expect_err(attach_backend(a), "cancelled wait");
    canceller.join().expect("canceller");
    assert!(matches!(e, AttachBackendError::Cancelled), "{e:?}");
    assert_eq!(code_of(&e), ErrorCode::Busy);
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "the cancel ended the wait in slices: {:?}",
        t0.elapsed()
    );
    let (step, waited) = progress.snapshot();
    assert_eq!(step, AttachStep::Lease);
    assert!(
        waited >= Duration::from_millis(200),
        "it waited: {waited:?}"
    );
    // A cancel before the lease CAS holds nothing (T0): the lease is as it was.
    assert!(!lease_now(&w).released);
}

#[test]
fn attach_bucket_unreachable_waits_and_fails_typed() {
    let w = world("c-unreach", 0);
    // Every request of this host fails with a transient status.
    w.host.store().script(
        lunix_s3fault::Select::Any,
        "",
        lunix_s3fault::Calls::Every,
        lunix_s3fault::Fault::Status(503),
    );
    let before = lease_puts(&w);
    let mut a = request(&w, LeaseMode::Reclaim);
    a.wait = Some(Duration::from_millis(1500));
    let progress = Arc::clone(&a.progress);
    let t0 = Instant::now();
    let e = expect_err(attach_backend(a), "unreachable");
    let took = t0.elapsed();
    assert_eq!(code_of(&e), ErrorCode::BucketUnreachable, "{e}");
    assert!(
        took >= Duration::from_millis(1400),
        "the wait bound is honoured: {took:?}"
    );
    assert!(
        took < Duration::from_secs(30),
        "and not exceeded by much: {took:?}"
    );
    // The cell ends with the whole wait (it used to keep the start of the last
    // slice, which a retried request made up to a second short: the flake of
    // this test).
    let waited = progress.snapshot().1;
    assert!(
        waited >= Duration::from_millis(1400) && waited <= took,
        "the waited figure covers the wait: {waited:?} of {took:?}"
    );
    assert_eq!(lease_puts(&w), before, "no lease was taken");
    // Without a wait it answers at once.
    let t1 = Instant::now();
    let e = expect_err(attach_backend(request(&w, LeaseMode::Reclaim)), "no wait");
    assert_eq!(code_of(&e), ErrorCode::BucketUnreachable, "{e}");
    assert!(t1.elapsed() < Duration::from_secs(20), "{:?}", t1.elapsed());
    // The slot is free: the bucket comes back and the attach goes through.
    w.host.store().clear();
    attach_ok(&w);
}

// ------------------------------------------------------------ the lease

/// A lease below the chain's newest epoch (a restored backup) is typed and
/// names the by-hand recovery.
#[test]
fn lease_stale_names_recovery() {
    let w = world("c-stale", 0);
    let backend = w
        .host
        .open(
            "main",
            "s3://test-bucket/vol",
            BackendKind::Data,
            Arc::clone(&w.clock),
        )
        .expect("backend")
        .for_volume(&w.tv.uuid);
    let key = backend.volume_key(&paths::lease()).expect("key");
    let old = backend.get(&key, 1024).expect("the old lease").body;
    // A tenure that raises the chain's epoch.
    drop(attach_ok(&w));
    // The bucket is restored from before it: the lease object goes back.
    backend
        .put_plain(&key, old, lunix_s3::Lane::Flush)
        .expect("restore the old lease");
    let e = expect_err(attach_backend(request(&w, LeaseMode::Reclaim)), "stale");
    assert_eq!(code_of(&e), ErrorCode::LeaseStale, "{e}");
    let msg = e.ctl().message;
    assert!(
        msg.contains("delete the stale `lease` object"),
        "the recovery is named: {msg}"
    );
}

// --------------------------------------------------------- teardown (T1)

/// Where an attach is made to fail, after the lease was taken.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// P3: the authority check on the newest CONFIG.
    AuthorityCheck,
    /// P4: the tier cannot be built (its cache directory is a file).
    TierOpen,
    /// P4: the engine's open.
    EngineOpen,
    /// P5: the backlog cannot reach the bucket.
    PublishBacklog,
    /// P6: before the EPOCH PUT.
    ClaimBeforePut,
    /// P6: after the EPOCH PUT (the epoch is consumed).
    ClaimAfterPut,
    /// P6: after the confirm and the floor (the lease is `Live`).
    AfterConfirm,
}

struct Fail(&'static str);

impl ClaimPoints for Fail {
    fn hit(&self, name: &'static str) -> Result<(), Error> {
        if name == self.0 {
            Err(Error::Io(std::io::Error::other("injected")))
        } else {
            Ok(())
        }
    }
}

/// Makes the attach fail at `step`; the returned closure undoes what outlives
/// the attach (the next attach must be able to succeed).
fn inject(w: &World, a: &mut BackendAttach, step: Step) -> Box<dyn FnOnce()> {
    match step {
        Step::TierOpen => {
            let cache = w.tv.voldir.join("cache");
            let _ = std::fs::remove_dir_all(&cache);
            std::fs::write(&cache, b"not a directory").expect("a file in the way");
            return Box::new(move || std::fs::remove_file(&cache).expect("remove the file"));
        }
        Step::PublishBacklog => {
            refuse_commits(&w.host);
            a.drain_bound = Duration::from_millis(500);
            let store = Arc::clone(w.host.store());
            return Box::new(move || store.clear());
        }
        _ => {}
    }
    match step {
        Step::TierOpen | Step::PublishBacklog => {}
        Step::AuthorityCheck => {
            a.probe.backend.as_mut().expect("backend").normal_url =
                "s3://another-bucket/vol".into();
        }
        Step::EngineOpen => {
            // More queues than the journal's ring holds: the open refuses
            // before the engine exists, after the lease was taken.
            a.open.queues = 15;
        }
        Step::ClaimBeforePut => a.claim_points = Arc::new(Fail("epoch.before_put")),
        Step::ClaimAfterPut => a.claim_points = Arc::new(Fail("epoch.after_put")),
        Step::AfterConfirm => a.claim_points = Arc::new(Fail("epoch.after_floor")),
    }
    Box::new(|| {})
}

/// An attach that fails after P2 stops the renewer, drops the lease and never
/// releases it; nothing holds `LOCK` afterwards; the acknowledged writes of
/// the journal survive and come back with the next attach.
fn t1_case(step: Step) {
    let counting = CountingClock::new();
    let w = world_on(
        "c-t1",
        3,
        matches!(step, Step::PublishBacklog),
        Some(Arc::clone(&counting) as Arc<dyn Clock>),
    );
    let tip_before = local_tip(&w);
    let mut a = request(&w, LeaseMode::Reclaim);
    let undo = inject(&w, &mut a, step);
    let e = expect_err(attach_backend(a), &format!("{step:?}"));
    assert!(
        !matches!(
            e,
            AttachBackendError::Cancelled | AttachBackendError::ClockSkew { .. }
        ),
        "{step:?}: {e:?}"
    );
    // The lease is the bucket's, not released: it expires on its own.
    let lease = lease_now(&w);
    assert!(
        !lease.released,
        "{step:?}: the failed attach released the lease"
    );
    // The renewer is stopped: no thread sleeps on the attach's clock, and
    // nothing renews.
    let puts = lease_puts(&w);
    assert_eq!(
        counting.sleepers(),
        0,
        "{step:?}: a renewer still sleeps on the clock"
    );
    assert_eq!(
        lease_puts(&w),
        puts,
        "{step:?}: the lease was renewed after the attach failed"
    );
    // Nothing cut before the claim: the held engine writes no commit, and the
    // abandon does not either. After the EPOCH PUT the claim's own commit is
    // the local tip.
    let before_claim = !matches!(step, Step::ClaimAfterPut | Step::AfterConfirm);
    if before_claim {
        assert_eq!(
            local_tip(&w),
            tip_before,
            "{step:?}: the attach wrote a local commit before the EPOCH"
        );
    } else if matches!(step, Step::AfterConfirm) {
        // The control: the same read sees the claim's own commit, so an
        // unchanged tip above is a fact and not a blind reader.
        assert_ne!(
            local_tip(&w),
            tip_before,
            "{step:?}: the EPOCH commit is the local tip"
        );
    }
    // Nothing holds LOCK: a read of the volume works at once.
    probe_volume(&w.tv.voldir, &w.tv.credential())
        .unwrap_or_else(|e| panic!("{step:?}: LOCK is still held: {e}"));
    // The data is still there: the next attach takes the lease back with the
    // proof and serves the journal's writes.
    undo();
    let a = attach_ok(&w);
    let mut d = Driver::new(&a.stack).expect("driver");
    for c in 0..3 {
        let got = d.read(0, c * (16 << 10), 16 << 10).expect("read");
        assert_eq!(got, payload(40 + c, 16 << 10), "{step:?}: chunk {c}");
    }
    // The positive control of the sleeper count: a live attach has a renewer.
    let t0 = Instant::now();
    while counting.sleepers() == 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "{step:?}: the renewer of a live attach never slept on the clock"
        );
        std::thread::yield_now();
    }
}

/// The volume's newest local commit, read without opening the engine.
fn local_tip(w: &World) -> Option<CommitSeq> {
    let probe = probe_volume(&w.tv.voldir, &w.tv.credential()).expect("probe");
    let meta: Arc<dyn MetaCodec> = probe.unlocked.crypto.meta().clone();
    let store = LocalVolume::open(&w.tv.voldir, meta, StoreOptions::default()).expect("store");
    CommitStore::tip(&store).expect("tip")
}

#[test]
fn attach_error_stops_renewer_and_never_releases_with_local_data() {
    for step in [
        Step::AuthorityCheck,
        Step::TierOpen,
        Step::EngineOpen,
        Step::PublishBacklog,
        Step::ClaimBeforePut,
        Step::ClaimAfterPut,
        Step::AfterConfirm,
    ] {
        t1_case(step);
    }
}

#[test]
fn attach_never_starts_device_on_unrenewable_lease() {
    let scratch = Scratch::new("c-unrenew");
    let bucket = TestBucket::new();
    let jump = JumpClock::new();
    let clock: Arc<dyn Clock> = jump.clone();
    let vol = builder(scratch.path())
        .with_backend(
            &bucket,
            HostId(0),
            BackendOpts {
                clock: Some(clock.clone()),
                ..BackendOpts::default()
            },
        )
        .expect("the add");
    let BackendVolume {
        tv, stack, host, ..
    } = vol;
    drop(stack);
    let w = World {
        _scratch: scratch,
        bucket,
        tv,
        host: host.with_config(|c| c.call_cap = Duration::from_secs(1)),
        clock,
        slot: CommitSeq(0),
    };
    let mut a = request(&w, LeaseMode::Reclaim);
    // Right after the confirm the host's monotonic clock is past the lease's
    // validity and grace: the lease cannot be live.
    struct Jump(Arc<JumpClock>);
    impl ClaimPoints for Jump {
        fn hit(&self, name: &'static str) -> Result<(), Error> {
            if name == "epoch.after_floor" {
                self.0.jump(Duration::from_secs(3600));
            }
            Ok(())
        }
    }
    a.claim_points = Arc::new(Jump(jump));
    let e = expect_err(attach_backend(a), "unrenewable");
    assert!(
        matches!(e, AttachBackendError::Unrenewable(f) if f != FenceState::Live),
        "{e:?}"
    );
    assert_eq!(code_of(&e), ErrorCode::BucketUnreachable);
    assert!(
        !lease_now(&w).released,
        "an unrenewable lease is not released"
    );
    probe_volume(&w.tv.voldir, &w.tv.credential()).expect("LOCK is free");
}

#[test]
fn slab_open_failure_fails_attach_typed() {
    let w = world("c-slab", 0);
    let cache = w.tv.voldir.join("cache");
    let _ = std::fs::remove_dir_all(&cache);
    std::fs::write(&cache, b"not a directory").expect("a file in the way");
    let e = expect_err(attach_backend(request(&w, LeaseMode::Reclaim)), "slab");
    assert_eq!(code_of(&e), ErrorCode::Io, "{e}");
    let msg = e.ctl().message;
    assert!(msg.contains("cache"), "the cache is named: {msg}");
    assert!(msg.contains(&w.tv.voldir.display().to_string()), "{msg}");
    std::fs::remove_file(&cache).expect("remove");
    attach_ok(&w);
}

/// Reconcile case (b): a commit the bucket lacks is published before the
/// EPOCH, inside the attach, and the data comes back.
#[test]
fn attach_publishes_a_backlog_before_it_claims() {
    let w = world_with("c-backlog", 2, true);
    let before = w.bucket.ops().len();
    let a = attach_ok(&w);
    assert_eq!(a.case, lunix_sync::reconcile::Case::Backlog);
    let ops: Vec<_> = w.bucket.ops().into_iter().skip(before).collect();
    let commit_puts: Vec<_> = ops
        .iter()
        .filter(|r| is_applied_put(r, KeyKind::Commits))
        .collect();
    assert!(
        commit_puts.len() >= 2,
        "the backlog commit and the EPOCH: {commit_puts:?}"
    );
    assert!(
        commit_puts
            .last()
            .is_some_and(|r| r.key.ends_with(&paths::commit(a.epoch_slot))),
        "the EPOCH is the last commit PUT"
    );
    let mut d = Driver::new(&a.stack).expect("driver");
    for c in 0..2 {
        let got = d.read(0, c * (16 << 10), 16 << 10).expect("read");
        assert_eq!(got, payload(40 + c, 16 << 10), "chunk {c}");
    }
}

/// Review 54 stop item 2 (carry 93): the backlog drain of the attach is
/// sliced, so a cancel ends it at the next slice and not after the whole
/// drain bound; no attach path releases the lease.
#[test]
fn wait_slices_check_cancel() {
    let w = world_with("d-drain-cancel", 2, true);
    // The bucket answers every commit PUT with a transient error: the backlog
    // never drains.
    w.host.store().script(
        OpKind::Put,
        "commits/",
        lunix_s3fault::Calls::Every,
        lunix_s3fault::Fault::Status(503),
    );
    let mut a = request(&w, LeaseMode::Reclaim);
    a.drain_bound = Duration::from_secs(120);
    let progress = Arc::clone(&a.progress);
    let t0 = Instant::now();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        progress.cancel();
    });
    let e = expect_err(attach_backend(a), "a cancelled drain");
    canceller.join().expect("canceller");
    assert!(matches!(e, AttachBackendError::Cancelled), "{e:?}");
    assert_eq!(code_of(&e), ErrorCode::Busy);
    assert!(
        t0.elapsed() < Duration::from_secs(20),
        "the cancel ended the drain at a slice: {:?}",
        t0.elapsed()
    );
    // T1: the lease is not released, and nothing wrote a commit.
    assert!(!lease_now(&w).released, "an attach path released the lease");
}

/// Class C (the add ended past its CONFIG, before the intent went): the attach
/// path takes the volume over, finishes the add's last step and publishes.
#[test]
fn class_c_restart_attaches_and_publishes() {
    use lunix_sync::backendadd::{AddConfig, AddPoints, OpenPlan};

    struct StopAfterConfig;
    impl AddPoints for StopAfterConfig {
        fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
            if name == "backendadd.after_config" {
                Err(Error::Io(std::io::Error::other("the process ended here")))
            } else {
                Ok(())
            }
        }
    }

    let scratch = Scratch::new("c-classc");
    let bucket = TestBucket::new();
    let tv = builder(scratch.path()).create().expect("the volume");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    let host = bucket.host(HostId(0));
    let lease = host
        .lease_deps(
            "main",
            "s3://test-bucket/vol",
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    let mut req = crate::stack::AddRequest::new(
        AddConfig::new("main", "s3://test-bucket/vol", 1 << 20),
        lease,
        Arc::new(crate::testsupport::AssumeAuthority),
        Arc::new(crate::stack::StackLiveSet::new(&stack)),
        Arc::new(lunix_sync::publish::FsLocalObjects::new(&stack.voldir)),
    );
    req.points = Arc::new(StopAfterConfig);
    let died = stack.run_add(req);
    assert!(died.is_err(), "the add ended at its point: {died:?}");
    // The process ends here: what is on disk now is what the restart finds. (A
    // dropped stack would keep `LOCK`: its add session leaks its hold, as a
    // process end does.)
    let restarted = tv
        .copy_as("restarted")
        .expect("the disk as the crash left it");
    drop(stack);

    let w = World {
        _scratch: scratch,
        bucket,
        tv: restarted,
        host: host.with_config(|c| c.call_cap = Duration::from_secs(1)),
        clock,
        slot: CommitSeq(0),
    };
    let a = attach_ok(&w);
    assert_eq!(a.stack.add.plan, OpenPlan::Finish, "class C");
    assert!(
        !w.tv.voldir.join("state").join("backend-add").exists(),
        "the add's intent went at the open"
    );
    // The epoch is claimed: the authority is the lease's and the tip is the
    // EPOCH commit the add put before the crash (this is the cold attach path:
    // probe, attach_backend, open_volume).
    {
        let remote = a.stack.remote.as_ref().expect("remote");
        assert_eq!(
            AuthorityState::epoch(remote.authority()).0,
            a.lease_epoch,
            "the epoch is claimed"
        );
        assert!(a.lease_epoch > 0, "a backend epoch");
    }
    // The volume now publishes: a cut reaches the bucket.
    let mut d = Driver::new(&a.stack).expect("driver");
    let st = d.write(0, 0, &payload(9, 16 << 10), true);
    assert!(st.is_ok(), "{st:?}");
    a.stack.engine.commit_now(true).expect("a cut");
    let want = a.stack.engine.tip_view().commit_seq;
    let remote = a.stack.remote.as_ref().expect("remote");
    let t0 = Instant::now();
    loop {
        let tip = remote.publish_status().and_then(|s| s.authority_tip);
        if tip.is_some_and(|t| t >= want) {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the cut {want:?} did not reach the bucket (authority tip {tip:?})"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// E-f: a volume whose CONFIG names a backend never opens without a lease: the
/// plain open (no `RemoteOpen`) is refused by the engine.
#[test]
fn backend_volume_never_opens_without_a_lease() {
    let w = world("c-nolease", 0);
    match w.tv.open() {
        Ok(_) => panic!("a backend volume opened without a lease"),
        Err(e) => assert!(
            matches!(
                e,
                StackError::Open(lunix_engine::OpenError::BackendWithoutAuthority { .. })
            ),
            "{e:?}"
        ),
    }
}

#[test]
fn lunixd_check_refuses_a_volume_with_a_backend() {
    let w = world("c-check", 0);
    let e = crate::check::check_volume(&w.tv.voldir, &w.tv.credential())
        .map(|_| ())
        .expect_err("refused");
    assert!(e.to_string().contains("fsck"), "{e}");
}

// ------------------------------------------------- abandon (S2), probe (S8)

/// A factory whose clock probe answers `now - offset_ms` exactly (no second
/// rounding), and can move a clock during the probe, as a slow round trip.
#[derive(Debug)]
struct ProbeAt {
    inner: HostBucket,
    offset_ms: i64,
    slow: Option<(Arc<JumpClock>, Duration)>,
}

impl BackendFactory for ProbeAt {
    fn configured(&self, id: &str) -> bool {
        self.inner.configured(id)
    }

    fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn Clock>,
    ) -> Result<Backend, FactoryError> {
        self.inner.open(id, url, kind, clock)
    }

    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
        self.inner.runtime()
    }

    fn server_time_ms(
        &self,
        _id: &str,
        _backend: &Backend,
        clock: Arc<dyn Clock>,
    ) -> Result<i64, FactoryError> {
        if let Some((j, by)) = &self.slow {
            j.jump(*by);
        }
        Ok(i64::try_from(clock.now().0).expect("a clock in range") - self.offset_ms)
    }
}

fn probe_request(
    w: &World,
    offset_ms: i64,
    slow: Option<(Arc<JumpClock>, Duration)>,
) -> BackendAttach {
    let mut a = request(w, LeaseMode::Reclaim);
    if let Some((j, _)) = &slow {
        a.open.clock = Some(Arc::clone(j) as Arc<dyn Clock>);
    }
    a.factory = Arc::new(ProbeAt {
        inner: w.host.clone(),
        offset_ms,
        slow,
    });
    a
}

/// S8: the allowance (5 s here) is compared with the skew **plus** the
/// reading's uncertainty, the 1 s of the `Date` resolution.
#[test]
fn the_clock_probe_counts_the_date_resolution() {
    let w = world("c-skew-res", 0);
    // 3.5 s + 1 s is inside 5 s: attaches.
    drop(attach_backend(probe_request(&w, 3_500, None)).expect("inside the allowance"));
    // 4.5 s is below 5 s, but not with the second of resolution.
    let e = expect_err(attach_backend(probe_request(&w, 4_500, None)), "uncertain");
    assert!(matches!(e, AttachBackendError::ClockSkew { .. }), "{e:?}");
    assert_eq!(code_of(&e), ErrorCode::ClockSkew);
}

/// S8: the probe's own round trip, read on the monotonic clock, counts too.
#[test]
fn the_clock_probe_counts_its_round_trip() {
    let w = world("c-skew-rtt", 0);
    let jump = JumpClock::new();
    // 3.2 s + 1 s = 4.2 s: fits 5 s when the round trip is nothing ...
    drop(
        attach_backend(probe_request(
            &w,
            3_200,
            Some((Arc::clone(&jump), Duration::ZERO)),
        ))
        .expect("a fast probe"),
    );
    // ... and not when it took a second.
    let e = expect_err(
        attach_backend(probe_request(
            &w,
            3_200,
            Some((jump, Duration::from_secs(1))),
        )),
        "slow probe",
    );
    assert!(matches!(e, AttachBackendError::ClockSkew { .. }), "{e:?}");
}

/// A reply without a usable `Date` refuses with the skew code; an unreachable
/// bucket stays `BucketUnreachable` (the factory tests pin the mapping, this
/// pins what the attach does with each).
#[test]
fn an_unreadable_date_is_refused_and_an_unreachable_probe_is_retried_then_typed() {
    #[derive(Debug)]
    struct Down(HostBucket);
    impl BackendFactory for Down {
        fn configured(&self, id: &str) -> bool {
            self.0.configured(id)
        }
        fn open(
            &self,
            id: &str,
            url: &str,
            kind: BackendKind,
            clock: Arc<dyn Clock>,
        ) -> Result<Backend, FactoryError> {
            self.0.open(id, url, kind, clock)
        }
        fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
            self.0.runtime()
        }
        fn server_time_ms(
            &self,
            id: &str,
            _backend: &Backend,
            _clock: Arc<dyn Clock>,
        ) -> Result<i64, FactoryError> {
            Err(FactoryError::Probe { id: id.to_owned() })
        }
    }
    let w = world("c-probe-down", 0);
    let mut a = request(&w, LeaseMode::Reclaim);
    a.factory = Arc::new(Down(w.host.clone()));
    let e = expect_err(attach_backend(a), "unreachable probe");
    assert_eq!(code_of(&e), ErrorCode::BucketUnreachable, "{e}");
    let mut a = request(&w, LeaseMode::Reclaim);
    a.factory = Arc::new(NoClock(w.host.clone()));
    let e = expect_err(attach_backend(a), "unreadable date");
    assert_eq!(code_of(&e), ErrorCode::ClockSkew, "{e}");
}

/// S2: an abandoned round's engine that another holder still has is kept with
/// its hold (never forgotten: that would leak `LOCK` for the life of the
/// process), and is given up once the holder lets go.
#[test]
fn a_shared_engine_keeps_its_hold_and_is_given_up_later() {
    let w = world("c-giveup", 0);
    let a = attach_ok(&w);
    let VolumeStack {
        engine, borrows, ..
    } = a.stack;
    let hold = engine.hold().expect("a hold (the attach's was dropped)");
    let extra = Arc::clone(&engine);
    let stuck = give_up_engine(engine, hold, &borrows, Duration::from_millis(50))
        .expect_err("another holder still has the engine");
    assert!(
        matches!(extra.hold(), Err(Error::Busy { .. })),
        "the hold is still in force: no cut can start under the borrower"
    );
    assert!(
        borrows.enter().is_none(),
        "no new borrow starts on an abandoned engine"
    );
    drop(extra);
    let Stuck {
        engine,
        hold,
        borrows,
    } = stuck;
    give_up_engine(engine, hold, &borrows, Duration::from_secs(10))
        .map_err(|_| ())
        .expect("given up once alone");
}

/// S2: a borrow that runs when the round is abandoned (a `Gc` call, the
/// ladder's compact step) is waited for.
#[test]
fn a_running_borrow_is_waited_for_before_the_engine_is_given_up() {
    let w = world("c-borrow", 0);
    let a = attach_ok(&w);
    let VolumeStack {
        engine, borrows, ..
    } = a.stack;
    let hold = engine.hold().expect("a hold");
    let borrowed = Arc::clone(&engine);
    let started = Arc::new(AtomicBool::new(false));
    let t0 = Instant::now();
    std::thread::scope(|sc| {
        let (b, flag) = (&borrows, Arc::clone(&started));
        sc.spawn(move || {
            let guard = b.enter().expect("a borrow before the gate closes");
            flag.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            drop(borrowed);
            drop(guard);
        });
        while !started.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        give_up_engine(engine, hold, &borrows, Duration::from_secs(10))
            .map_err(|_| ())
            .expect("given up after the borrow ended");
    });
    assert!(
        t0.elapsed() >= Duration::from_millis(250),
        "the borrow was waited for: {:?}",
        t0.elapsed()
    );
}

// ------------------------------------------------------------ steal audit

/// S10: a steal whose audit line cannot be written is refused before the lease
/// CAS, and the lease is as it was.
#[test]
fn steal_refused_when_audit_unwritable() {
    let w = world("c-steal-audit", 0);
    let dir = w.tv.voldir.join("no-such-dir");
    let audit = LeaseAudit(Arc::new(Audit::new(dir.join("audit.log"))));
    let mut a = request(&w, LeaseMode::Steal);
    a.lease.audit = Arc::new(audit);
    let before = lease_puts(&w);
    let e = expect_err(attach_backend(a), "steal with an unwritable audit");
    assert_eq!(code_of(&e), ErrorCode::Io, "{e}");
    assert_eq!(lease_puts(&w), before, "no lease CAS after a refused audit");
    assert!(!lease_now(&w).released);
    // The same steal with a writable log goes through and leaves its line.
    let log = w.tv.voldir.join("audit.log");
    let mut a = request(&w, LeaseMode::Steal);
    a.lease.audit = Arc::new(LeaseAudit(Arc::new(Audit::new(log.clone()))));
    drop(attach_backend(a).expect("a steal with its audit written"));
    let text = std::fs::read_to_string(&log).expect("the audit log");
    assert!(text.contains("steal_intent"), "{text}");
}

// ------------------------------------------------------- the confirmed claim

/// A system clock whose every reading is strictly later than the last, so an
/// instant sampled before another reads smaller.
#[derive(Debug, Default)]
struct TickClock {
    ticks: AtomicU64,
}

impl Clock for TickClock {
    fn now(&self) -> TimeMs {
        SystemClock.now()
    }

    fn monotonic(&self) -> Duration {
        let n = self.ticks.fetch_add(1, Ordering::SeqCst);
        SystemClock.monotonic() + Duration::from_micros(n)
    }

    fn sleep(&self, d: Duration) {
        SystemClock.sleep(d);
    }
}

/// Reads the clock at every point of the EPOCH claim.
struct ClaimClock {
    clock: Arc<dyn Clock>,
    seen: std::sync::Mutex<Vec<(&'static str, Duration)>>,
}

impl lunix_sync::chain::ClaimPoints for ClaimClock {
    fn hit(&self, name: &'static str) -> std::result::Result<(), lunix_iface::Error> {
        let t = self.clock.monotonic();
        crate::lock(&self.seen).push((name, t));
        Ok(())
    }
}

/// Review m16g H2: production keeps the confirmed EPOCH claim for the half,
/// and the instant it records for the confirm is never earlier than the last
/// step of the claim (the half's `confirmed_at` may be later, never earlier).
#[test]
fn the_attach_keeps_the_claim_and_a_confirm_time_not_before_it() {
    let clock: Arc<dyn Clock> = Arc::new(TickClock::default());
    let w = world_on("h-confirmed-at", 0, false, Some(Arc::clone(&clock)));
    let points = Arc::new(ClaimClock {
        clock: Arc::clone(&clock),
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let mut req = request(&w, LeaseMode::Reclaim);
    req.claim_points = points.clone();
    let a = attach_backend(req).expect("the attach");

    let seen = crate::lock(&points.seen).clone();
    assert!(
        seen.iter().any(|(n, _)| *n == "epoch.after_local_write"),
        "state exists: the claim ran its points: {seen:?}"
    );
    let last = seen.iter().map(|(_, t)| *t).max().expect("a point");
    assert!(
        a.confirmed_at > last,
        "the confirm instant {:?} is not after the claim's last step {last:?}",
        a.confirmed_at
    );
    assert_eq!(a.claimed.seq(), a.epoch_slot, "the claim is the attach's");
}

/// Review m16i S6: a round that discarded journal bytes and set no commit
/// aside writes the line too; a round that discarded nothing writes none.
#[test]
fn the_set_aside_line_is_written_for_bytes_alone_or_commits_alone() {
    use lunix_sync::reconcile::{AsideCommit, Audit as Round, JournalScan};
    #[derive(Default)]
    struct Lines(std::sync::Mutex<Vec<(String, serde_json::Value)>>);
    impl super::super::status::EventSink for Lines {
        fn event(&self, name: &str, fields: serde_json::Value) {
            self.0
                .lock()
                .expect("lines")
                .push((name.to_owned(), fields));
        }
    }
    let lines = Lines::default();
    log_set_aside(&lines, &Round::default());
    assert!(
        lines.0.lock().expect("lines").is_empty(),
        "nothing set aside"
    );
    let journal_only = Round {
        journal: JournalScan {
            files: 1,
            bytes: 4_096,
        },
        ..Round::default()
    };
    log_set_aside(&lines, &journal_only);
    let commit_only = Round {
        aside: vec![AsideCommit {
            seq: CommitSeq(9),
            bytes: 30,
        }],
        ..Round::default()
    };
    log_set_aside(&lines, &commit_only);
    let got = lines.0.lock().expect("lines").clone();
    assert_eq!(
        got,
        vec![
            (
                "reconcile_set_aside".to_owned(),
                serde_json::json!({"bytes": 4096, "commits": 0})
            ),
            (
                "reconcile_set_aside".to_owned(),
                serde_json::json!({"bytes": 30, "commits": 1})
            ),
        ]
    );
}

/// A client of the test host with a call cap of one second, and a key under
/// the volume's prefix.
fn capped_client(w: &World) -> (HostBucket, lunix_s3::Backend, lunix_s3::ObjectKey) {
    let host = w.host.clone().with_config(|c| {
        c.call_cap = Duration::from_secs(1);
        // Short backoffs: the retries last until the cap, not until a
        // doubling backoff outgrows it (a longer deadline then shows).
        c.backoff_base = Duration::from_millis(20);
        c.backoff_max = Duration::from_millis(50);
    });
    let be = host
        .open(
            "main",
            "s3://test-bucket/vol",
            BackendKind::Data,
            Arc::clone(&w.clock),
        )
        .expect("a client")
        .for_volume(&w.tv.uuid);
    let key = be
        .volume_key(&paths::lease())
        .expect("a key under the prefix");
    (host, be, key)
}

/// Kfix SHOULD 10: a PUT of a small body (a mark, a commit) against a store
/// that holds every request ends, failed, within the cap the client was built
/// with. One attempt only: a hold never retries (see the next test for retries).
#[test]
fn a_put_against_a_hung_store_ends_within_the_call_cap() {
    use lunix_s3fault::{Calls, Fault};
    let w = world("c-put-cap", 0);
    let (host, be, key) = capped_client(&w);
    host.store()
        .script(OpKind::Put, "", Calls::Every, Fault::Hold);
    let t0 = Instant::now();
    let r = be.put_plain(&key, vec![1u8; 64].into(), lunix_s3::Lane::Flush);
    let took = t0.elapsed();
    host.store().clear();
    w.bucket.bucket().release_all();
    assert!(r.is_err(), "a held PUT does not succeed: {r:?}");
    assert!(
        took >= Duration::from_millis(900),
        "state exists: the PUT really waited on the hold: {took:?}"
    );
    assert!(
        took < Duration::from_millis(1_600),
        "a small PUT outlived the call cap (1 s) by more than a margin: {took:?}"
    );
}

/// Kfix2 SHOULD 3: with retries. Every attempt takes 300 ms and answers 503,
/// so the client retries; the call still ends, failed, at the cap.
#[test]
fn a_put_answered_by_slow_503s_retries_and_ends_within_the_call_cap() {
    use lunix_s3fault::{Calls, Fault, Latency};
    let w = world("c-put-503", 0);
    let (host, be, key) = capped_client(&w);
    host.store().script(
        OpKind::Put,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(300))),
    );
    host.store()
        .script(OpKind::Put, "", Calls::Every, Fault::Status(503));
    let t0 = Instant::now();
    let r = be.put_plain(&key, vec![1u8; 64].into(), lunix_s3::Lane::Flush);
    let took = t0.elapsed();
    let attempts = host.store().calls(OpKind::Put, "");
    host.store().clear();
    assert!(r.is_err(), "503s do not succeed: {r:?}");
    assert!(
        attempts >= 2,
        "state exists: the client retried ({attempts} attempts)"
    );
    assert!(
        took >= Duration::from_millis(600),
        "the latency applied (a script that replaced the other answers at once): {took:?}"
    );
    assert!(
        took < Duration::from_millis(1_600),
        "a retried small PUT outlived the call cap (1 s) by more than a margin: {took:?}"
    );
}

/// The data client's config as the attach builds it from `host`.
fn data_cfg(w: &World, host: &HostBucket) -> lunix_s3::BackendConfig {
    host.open(
        "main",
        "s3://test-bucket/vol",
        BackendKind::Data,
        Arc::clone(&w.clock),
    )
    .expect("a client")
    .asynch()
    .config()
    .clone()
}

/// Review m16ifix S9: the configured grace is checked at the attach against the
/// volume's own lease allowance, not only the default one the config load
/// knows: the grace at the floor attaches under a small allowance and is
/// refused, typed and before the lease is taken, under a large one.
#[test]
fn the_remote_grace_is_checked_against_the_volumes_skew_allowance() {
    let w = world("c-grace-floor", 0);
    let cfg = data_cfg(&w, &w.host);
    let mut small = request(&w, LeaseMode::Reclaim);
    let small_skew = small.lease.config.skew_allowance;
    small.gc.grace = crate::config::gc_remote_grace_floor(&cfg, small_skew);
    let mut big = request(&w, LeaseMode::Reclaim);
    big.lease.config.skew_allowance = small_skew + Duration::from_secs(40);
    big.gc.grace = small.gc.grace;
    let before = lease_puts(&w);
    let e = expect_err(attach_backend(big), "a grace below the volume's floor");
    assert_eq!(code_of(&e), ErrorCode::Invalid, "{e}");
    assert!(e.ctl().message.contains("gc_remote_grace_ms"), "{e}");
    assert_eq!(lease_puts(&w), before, "the lease was not touched");
    drop(attach_backend(small).expect("a grace at the floor of a small allowance"));
}

/// Kfix2 SHOULD 2: the floor uses the config of the data client the attach
/// built, and covers the longest PUT of this host (`MAX_PUT_BYTES` at the
/// client's minimum rate), not only the call cap: a grace of cap plus
/// allowance plus a second is refused, the floor itself attaches, and a slower
/// minimum rate raises the floor.
#[test]
fn the_remote_grace_floor_covers_the_longest_put_of_the_built_client() {
    let w = world("c-grace-cap", 0);
    let short = w.host.clone().with_config(|c| {
        c.call_cap = Duration::from_secs(1);
    });
    let cfg = data_cfg(&w, &short);
    let skew = request(&w, LeaseMode::Reclaim).lease.config.skew_allowance;
    let floor = crate::config::gc_remote_grace_floor(&cfg, skew);
    let put = lunix_s3::call_span(&cfg, crate::config::MAX_PUT_BYTES);
    assert!(
        put > cfg.call_cap + Duration::from_secs(1),
        "state exists: the longest PUT outlives the call cap: {put:?}"
    );
    assert_eq!(floor, put + skew);
    let build = |factory: &HostBucket, grace: Duration| {
        let mut req = request(&w, LeaseMode::Reclaim);
        req.factory = Arc::new(factory.clone());
        req.gc.grace = grace;
        req
    };
    let e = expect_err(
        attach_backend(build(&short, cfg.call_cap + skew + Duration::from_secs(1))),
        "a grace that covers the call cap but not the longest PUT",
    );
    assert!(e.ctl().message.contains("gc_remote_grace_ms"), "{e}");
    let e = expect_err(
        attach_backend(build(&short, floor - Duration::from_millis(1))),
        "a grace just below the floor",
    );
    assert!(e.ctl().message.contains("gc_remote_grace_ms"), "{e}");
    drop(attach_backend(build(&short, floor)).expect("the floor itself attaches"));

    let slow = w.host.clone().with_config(|c| {
        c.call_cap = Duration::from_secs(1);
        c.min_rate = 1 << 19;
    });
    let slow_cfg = data_cfg(&w, &slow);
    let slow_floor = crate::config::gc_remote_grace_floor(&slow_cfg, skew);
    assert!(slow_floor > floor, "a slower minimum rate raises the floor");
    let e = expect_err(
        attach_backend(build(&slow, floor)),
        "the old floor under a slower client",
    );
    assert!(e.ctl().message.contains("gc_remote_grace_ms"), "{e}");
}

/// Review m16ifix S2: the daemon's host writes the set-aside line when the
/// driver calls `offline_done` (the trait's default ignores it, so dropping
/// the override stays green without this).
#[test]
fn the_backend_host_writes_the_set_aside_line_at_offline_done() {
    use lunix_sync::reconcile::{AttachHost, Audit as Round, JournalScan};
    #[derive(Default)]
    struct Lines(std::sync::Mutex<Vec<(String, serde_json::Value)>>);
    impl super::super::status::EventSink for Lines {
        fn event(&self, name: &str, fields: serde_json::Value) {
            self.0
                .lock()
                .expect("lines")
                .push((name.to_owned(), fields));
        }
    }
    let w = world("c-offline-done", 0);
    let lines = Arc::new(Lines::default());
    let mut p = request(&w, LeaseMode::Reclaim);
    p.events = lines.clone();
    let clock = Arc::clone(&w.clock);
    let open = |kind| {
        p.factory
            .open("main", "s3://test-bucket/vol", kind, Arc::clone(&clock))
            .expect("a client")
            .for_volume(&w.tv.uuid)
    };
    let (data, lease) = (open(BackendKind::Data), open(BackendKind::Lease));
    let runtime = p.factory.runtime().expect("a runtime");
    let mut host = BackendHost {
        p: &p,
        clock: Arc::clone(&clock),
        uuid: w.tv.uuid,
        unsynced_max: 1 << 20,
        data,
        lease,
        runtime,
        started: clock.monotonic(),
        auth: None,
        stack: None,
        open_error: None,
        cancelled: false,
        stuck: None,
        release_wait: Duration::from_secs(1),
    };
    host.offline_done(&Round {
        journal: JournalScan {
            files: 1,
            bytes: 4_096,
        },
        ..Round::default()
    });
    assert_eq!(
        lines.0.lock().expect("lines").clone(),
        vec![(
            "reconcile_set_aside".to_owned(),
            serde_json::json!({"bytes": 4096, "commits": 0})
        )]
    );
}

/// Kfix SHOULD 6: the daemon's host writes the set-aside line with `then:
/// failed` when the driver calls `offline_failed` (the trait's default ignores
/// it), and writes nothing for a run that discarded nothing. The driver's call
/// is proved in lunix-sync (`reconcile_cancel_offline_done`); this is the
/// host's half.
#[test]
fn the_backend_host_writes_the_failed_set_aside_line_at_offline_failed() {
    use lunix_sync::reconcile::{AttachHost, Audit as Round, JournalScan};
    #[derive(Default)]
    struct Lines(std::sync::Mutex<Vec<(String, serde_json::Value)>>);
    impl super::super::status::EventSink for Lines {
        fn event(&self, name: &str, fields: serde_json::Value) {
            self.0
                .lock()
                .expect("lines")
                .push((name.to_owned(), fields));
        }
    }
    let w = world("c-offline-failed", 0);
    let lines = Arc::new(Lines::default());
    let mut p = request(&w, LeaseMode::Reclaim);
    p.events = lines.clone();
    let clock = Arc::clone(&w.clock);
    let open = |kind| {
        p.factory
            .open("main", "s3://test-bucket/vol", kind, Arc::clone(&clock))
            .expect("a client")
            .for_volume(&w.tv.uuid)
    };
    let (data, lease) = (open(BackendKind::Data), open(BackendKind::Lease));
    let runtime = p.factory.runtime().expect("a runtime");
    let mut host = BackendHost {
        p: &p,
        clock: Arc::clone(&clock),
        uuid: w.tv.uuid,
        unsynced_max: 1 << 20,
        data,
        lease,
        runtime,
        started: clock.monotonic(),
        auth: None,
        stack: None,
        open_error: None,
        cancelled: false,
        stuck: None,
        release_wait: Duration::from_secs(1),
    };
    host.offline_failed(&Round::default());
    assert!(
        lines.0.lock().expect("lines").is_empty(),
        "a run that discarded nothing writes no line"
    );
    host.offline_failed(&Round {
        journal: JournalScan {
            files: 1,
            bytes: 4_096,
        },
        ..Round::default()
    });
    assert_eq!(
        lines.0.lock().expect("lines").clone(),
        vec![(
            "reconcile_set_aside".to_owned(),
            serde_json::json!({"bytes": 4096, "commits": 0, "then": "failed"})
        )]
    );
}

/// M16 Ib item 7: the set-aside figure of an attach counts the journal each
/// reconcile discarded and every commit it set aside, over all its rounds; the
/// commit count is what the `reconcile_set_aside` event carries.
#[test]
fn set_aside_totals_add_the_journal_and_the_commits_of_every_round() {
    use lunix_sync::reconcile::{AsideCommit, Audit as Round, JournalScan};
    assert_eq!(set_aside_totals(&[]), (0, 0));
    assert_eq!(
        set_aside_totals(&[Round::default()]),
        (0, 0),
        "a round that set nothing aside"
    );
    let one = Round {
        journal: JournalScan {
            files: 2,
            bytes: 1_000,
        },
        aside: vec![
            AsideCommit {
                seq: CommitSeq(9),
                bytes: 30,
            },
            AsideCommit {
                seq: CommitSeq(8),
                bytes: 4,
            },
        ],
        ..Round::default()
    };
    let two = Round {
        aside: vec![AsideCommit {
            seq: CommitSeq(7),
            bytes: 500,
        }],
        ..Round::default()
    };
    assert_eq!(set_aside_totals(std::slice::from_ref(&one)), (1_034, 2));
    assert_eq!(set_aside_totals(&[one, two]), (1_534, 3));
}

/// Final review M2: while an abandoned round's engine is still shared, the
/// next round's offline steps are refused (the engine has the journal open and
/// owns `LOCK`), and the end of the attach keeps its hold: a cut under the
/// borrower would run on a state the reconcile is about to set aside.
#[test]
fn a_stuck_engine_refuses_quiesce_and_keeps_its_hold_past_teardown() {
    use lunix_sync::reconcile::AttachHost;
    let w = world("c-stuck-quiesce", 0);
    // Before the attach: the request probes the volume, which takes `LOCK`.
    let p = request(&w, LeaseMode::Reclaim);
    let a = attach_ok(&w);
    let VolumeStack {
        engine, borrows, ..
    } = a.stack;
    let hold = engine.hold().expect("a hold (the attach's was dropped)");
    let extra = Arc::clone(&engine);
    let stuck = give_up_engine(engine, hold, &borrows, Duration::from_millis(50))
        .expect_err("another holder still has the engine");
    let clock = Arc::clone(&w.clock);
    let open = |kind| {
        p.factory
            .open("main", "s3://test-bucket/vol", kind, Arc::clone(&clock))
            .expect("a client")
            .for_volume(&w.tv.uuid)
    };
    let (data, lease) = (open(BackendKind::Data), open(BackendKind::Lease));
    let runtime = p.factory.runtime().expect("a runtime");
    let mut host = BackendHost {
        p: &p,
        clock: Arc::clone(&clock),
        uuid: w.tv.uuid,
        unsynced_max: 1 << 20,
        data,
        lease,
        runtime,
        started: clock.monotonic(),
        auth: None,
        stack: None,
        open_error: None,
        cancelled: false,
        stuck: Some(stuck),
        release_wait: Duration::from_millis(50),
    };
    assert!(
        matches!(host.quiesce(), Err(ReconcileError::Precondition { .. })),
        "no offline step under a still-shared engine"
    );
    drop(host);
    assert!(
        matches!(extra.hold(), Err(Error::Busy { .. })),
        "the hold survives the end of the attach while the engine is shared"
    );
}

/// M17 B: the end of the attach no longer leaks the stuck engine until a
/// restart. Its hold stays in force while another holder has the engine and
/// the volume answers why it is locked (`Locked`, `Busy`); once the holder lets
/// go the graveyard drops the engine, the hold goes with it, and the volume is
/// free and answers again.
#[test]
fn a_stuck_engine_is_dropped_once_alone_and_the_volume_says_why_meanwhile() {
    let w = world("c-stuck-graveyard", 0);
    let p = request(&w, LeaseMode::Reclaim);
    let voldir = p.open.voldir.clone();
    // The rest of the stack goes at the end of the block: the engine alone
    // keeps `LOCK` from there on.
    let (engine, borrows) = {
        let a = attach_ok(&w);
        let VolumeStack {
            engine, borrows, ..
        } = a.stack;
        (engine, borrows)
    };
    let hold = engine.hold().expect("a hold (the attach's was dropped)");
    let extra = Arc::clone(&engine);
    let stuck = give_up_engine(engine, hold, &borrows, Duration::from_millis(50))
        .expect_err("another holder still has the engine");
    let clock = Arc::clone(&w.clock);
    let open = |kind| {
        p.factory
            .open("main", "s3://test-bucket/vol", kind, Arc::clone(&clock))
            .expect("a client")
            .for_volume(&w.tv.uuid)
    };
    let (data, lease) = (open(BackendKind::Data), open(BackendKind::Lease));
    let runtime = p.factory.runtime().expect("a runtime");
    let host = BackendHost {
        p: &p,
        clock: Arc::clone(&clock),
        uuid: w.tv.uuid,
        unsynced_max: 1 << 20,
        data,
        lease,
        runtime,
        started: clock.monotonic(),
        auth: None,
        stack: None,
        open_error: None,
        cancelled: false,
        stuck: Some(stuck),
        release_wait: Duration::from_millis(50),
    };
    drop(host);
    drop(borrows);
    let why = p
        .graveyard
        .why(&w.tv.uuid)
        .expect("the volume says why it is locked");
    assert!(why.contains("locked"), "{why}");
    assert!(
        matches!(extra.hold(), Err(Error::Busy { .. })),
        "the hold is in force while the engine is shared"
    );
    // A later attach answers the reason, typed `Busy`, before any I/O.
    let graveyard = Arc::clone(&p.graveyard);
    let e = expect_err(attach_backend(p), "an attach of a locked volume");
    assert_eq!(code_of(&e), ErrorCode::Busy, "{e}");
    assert!(e.to_string().contains("locked"), "{e}");
    // The other holder lets go: the engine is dropped, the volume is free.
    drop(extra);
    let t0 = Instant::now();
    while graveyard.why(&w.tv.uuid).is_some() {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "the stuck engine was never dropped"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let freed = crate::testsupport::wait_unlocked(&voldir);
    assert!(
        freed < Duration::from_secs(10),
        "LOCK freed after {freed:?}"
    );
}

/// Final review S4: the probe fails closed on a local commit newer than the
/// newest CONFIG that cannot be read (a damaged CONFIG would hide a backend),
/// and names the commit, so the operator can act on it.
#[test]
fn the_probe_names_an_unreadable_local_commit() {
    let scratch = Scratch::new("c-probe-damaged");
    let tv = builder(scratch.path()).create().expect("volume");
    {
        let stack = tv.open().expect("open");
        let mut d = Driver::new(&stack).expect("driver");
        let st = d.write(0, 0, &payload(3, 16 << 10), true);
        assert!(st.is_ok(), "write: {st:?}");
        stack.engine.commit_now(true).expect("cut");
        drop(d);
        crate::testsupport::close(stack).expect("close");
    }
    probe_volume(&tv.voldir, &tv.credential()).expect("an intact volume probes");
    let seq = {
        let mut names: Vec<_> = std::fs::read_dir(tv.voldir.join("state").join("commits"))
            .expect("the commit directory")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
            .collect();
        names.sort();
        names.pop().expect("a commit")
    };
    let path = tv.voldir.join("state").join("commits").join(&seq);
    let mut bytes = std::fs::read(&path).expect("the tip commit");
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&path, &bytes).expect("damage it");
    let e = probe_volume(&tv.voldir, &tv.credential()).expect_err("fails closed");
    let n = u64::from_str_radix(&seq, 16).expect("hex name");
    assert!(
        matches!(&e, StackError::LocalCommit { seq, .. } if seq.0 == n),
        "{e}"
    );
    assert!(e.to_string().contains(&n.to_string()), "{e}");
}

/// The volume's store with a count of the condemned-state reads.
struct CountingGc {
    inner: lunix_store::LocalVolume,
    reads: AtomicU64,
}

impl lunix_iface::store::GcStateStore for CountingGc {
    fn load_condemned(&self) -> lunix_iface::Result<Option<lunix_format::gcfile::Condemned>> {
        self.inner.load_condemned()
    }
    fn condemned_state(&self) -> lunix_iface::Result<lunix_iface::store::CondemnedState> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.condemned_state()
    }
    fn store_condemned(&self, list: &lunix_format::gcfile::Condemned) -> lunix_iface::Result<()> {
        self.inner.store_condemned(list)
    }
    fn list_lost(&self) -> lunix_iface::Result<bool> {
        self.inner.list_lost()
    }
    fn mark_list_lost(&self) -> lunix_iface::Result<()> {
        self.inner.mark_list_lost()
    }
    fn clear_list_lost(&self) -> lunix_iface::Result<()> {
        self.inner.clear_list_lost()
    }
    fn backend_tenure(&self) -> lunix_iface::Result<bool> {
        self.inner.backend_tenure()
    }
    fn mark_backend_tenure(&self) -> lunix_iface::Result<()> {
        self.inner.mark_backend_tenure()
    }
    fn put_evidence(&self, pass: u64, lines: &[u8]) -> lunix_iface::Result<()> {
        self.inner.put_evidence(pass, lines)
    }
    fn evidence_passes(&self) -> lunix_iface::Result<Vec<u64>> {
        self.inner.evidence_passes()
    }
    fn delete_evidence(&self, pass: u64) -> lunix_iface::Result<bool> {
        self.inner.delete_evidence(pass)
    }
    fn seed_pass_floor(&self, high: u64) {
        self.inner.seed_pass_floor(high);
    }
    fn next_pass(&self) -> lunix_iface::Result<u64> {
        self.inner.next_pass()
    }
}

/// Review S5: the distrust probe asked about no object reads no list; one
/// asked about an object does.
#[test]
fn the_distrust_probe_reads_no_list_for_an_empty_object_list() {
    use lunix_sync::publish::{Distrusted as _, ObjRef};
    let w = world("s5-probe", 0);
    let a = attach_ok(&w);
    let probe = TierDistrust {
        store: CountingGc {
            inner: a.stack.store.clone(),
            reads: AtomicU64::new(0),
        },
        local: lunix_sync::publish::FsLocalObjects::new(&a.stack.voldir),
    };
    assert!(probe.distrusted(&[]).is_empty());
    assert_eq!(probe.store.reads.load(Ordering::SeqCst), 0, "no list read");
    let _ = probe.distrusted(&[ObjRef::Evidence(1)]);
    assert_eq!(
        probe.store.reads.load(Ordering::SeqCst),
        1,
        "a non-empty list is judged against the list"
    );
}
