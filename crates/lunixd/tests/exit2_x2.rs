//! M17 X2 in process: the two-daemon fencing scenarios F1-F11 on `TwoHosts`
//! (one virtual clock, the fault store), through the daemon's own attach and
//! detach functions, each asserting the listed outcome and the global
//! invariants.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test exit2_x2
//! LUNIX_EXIT2_FULL=1 cargo test --release -p lunixd --features testsupport --test exit2_x2
//! ```
//!
//! Smoke counts by default; `LUNIX_EXIT2_FULL=1` is the gate's count (all six
//! mode x chunk-size configurations for the fixed scenarios, 100 seeds for the
//! randomised ones, 1000 rounds of the lease race). `LUNIX_EXIT2_SEED_BASE=n`
//! moves the first seed. A failing iteration prints its seed and
//! configuration; nothing is retried.
//!
//! # Audit: what the suite already covered, and what this cell adds
//!
//! Test names are `file::name`; crates are lunix-sync (`sync`), lunix-gc
//! (`gc`), lunix-cli (`cli`), lunixd. Existing tests exercise the lease, the
//! chain and the fence below the daemon; this cell adds the stack level (the
//! real attach, a real volume, the oracle, `fsck --bucket --deep`, the op log).
//!
//! ```text
//! F1  release, then attach     sync lease_acquire::acquire_released,
//!                              lease_renew::release_confirms_and_fences;
//!                              stack-level: gap, filled by exit2_x2::f1
//! F2  live lease refuses B     sync lease_acquire::acquire_held_fails_fast,
//!                              acquire_wait_*; lunixd attach_backend (LeaseHeld);
//!                              A still renewing, B mutation-free: gap,
//!                              filled by exit2_x2::f2
//! F3  killed owner, takeover   sync lease_crash, lease_acquire::
//!                              acquire_expiry_is_strictly_past_deadline_plus_allowance;
//!                              stack-level with unpublished commits and the
//!                              oracle: gap, filled by exit2_x2::f3
//! F4  partitioned owner        sync lease_trace::f4_partition_replays (model
//!                              replay), lease_renew::renew_lost_fences_immediately;
//!                              stack level (driver parks, fails, set-aside
//!                              re-attach): gap, filled by exit2_x2::f4
//! F5  paused owner resumes     (a) renewal in flight: sync lease_trace::
//!                              f5_pause_replays, lease_renew::
//!                              renew_ambiguous_applied_then_timeout;
//!                              (b) commit in flight: sync publish_fence, reap_zombie;
//!                              (c) a DELETE past the fence: gc remote_zombie::
//!                              zombie_late_delete_lands_after_takeover;
//!                              (d) a held DELETE across two takeovers: gc
//!                              remote_zombie::held_delete_across_two_takeovers_removes_nothing_named
//!                              (delegated, not repeated here);
//!                              (a)-(c) on the stack: exit2_x2::f5
//! F6  steal from a live owner  sync lease_acquire::steal_audited, publish_trace;
//!                              cli bucket::attach_steal_prints_its_consequence_and_needs_yes;
//!                              stack level: gap, filled by exit2_x2::f6
//! F7  simultaneous attach      sync lease_race::acquire_race_8_way_1000_rounds
//!                              (no AWS-like 409 shape, no stack); gap, filled by
//!                              exit2_x2::f7_lease_race and f7_stack_attach_race
//! F8  zombie commit vs EPOCH   sync chain_race::f8_zombie_commit_before_our_epoch_write,
//!                              f8_zombie_commit_after_our_epoch_write, chain_claim::
//!                              claim_epoch_zombie_*; on the stack: gap, filled
//!                              by exit2_x2::f8_*
//! F9  ambiguous CAS            sync chain_claim::claim_epoch_retried_put_landed,
//!                              claim_epoch_ambiguous_keeps_first_bytes,
//!                              lease_acquire::acquire_cas_outcomes; renewal and
//!                              release at the stack: gap, filled by exit2_x2::f9
//! F10 bucket rollback          sync chain_r4::{r4_rollback,r4_fork_at_height,
//!                              pins_max_epoch_above_chain}, lease_acquire::
//!                              stale_lease_replay_rejected; refusal on the stack,
//!                              no writes before it: gap, filled by exit2_x2::f10
//! F11 clock skew               sync lease_acquire (allowance), lunixd clock_probe;
//!                              skew at the stack, overlap check: gap, filled by
//!                              exit2_x2::f11
//! ```
//!
//! Negative controls (section 4.1): `control_*` below. A lost commit, an early
//! steal and a DELETE with no record each turn the cell red; so do a tampered
//! log (writer twice, writer missing), a zombie commit past its fence and a
//! lost-list marker. The repair-disabled control does not apply: X2 has no
//! scripted-event iterations.
//!
//! Invariants checked after every scenario: the chain verifies from the tip
//! (contiguous, authenticated, parent hashes, epochs never decrease), one
//! applied writer per slot and at most one EPOCH commit per epoch, every named
//! object exists (`fsck --bucket --deep`, allowed warnings: RC6 orphans only),
//! owner data equals the oracle, the zombie wrote no commit past its fence, and
//! no silent heal (`uncondemned_after_send`, `repair.{queued,done,lost}`,
//! `state/gc/lost`, `ReferencedObjectLost` all zero or absent).

#![cfg(feature = "testsupport")]

#[path = "exit2/x2/mod.rs"]
mod x2;

use std::collections::BTreeSet;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::clock::Clock as _;
use lunix_iface::ctl::{DetachBody, ErrorCode};
use lunix_iface::sync::{AuthorityState as _, FenceState};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use lunix_sync::lease::{AcquireError, AuditEvent, StealResult};
use lunix_sync::reconcile::ReconcileError;
use lunixd::stack::{AttachBackendError, BackendAttached, LeaseMode};
use lunixd::testsupport::{Driver, HostId};
use x2::clock::{pass, pass_until};
use x2::inv::{self, Snap};
use x2::world::{Oracle, World, A, B, C};

type Cfg = (CryptoMode, u32);

const CONFIGS: [Cfg; 6] = [
    (CryptoMode::Plain, 16 << 10),
    (CryptoMode::Integrity, 16 << 10),
    (CryptoMode::Encrypted, 16 << 10),
    (CryptoMode::Plain, 64 << 10),
    (CryptoMode::Integrity, 64 << 10),
    (CryptoMode::Encrypted, 64 << 10),
];

// ---------------------------------------------------------------- the cell

fn full() -> bool {
    std::env::var("LUNIX_EXIT2_FULL").is_ok_and(|v| v == "1")
}

fn seed_base() -> u64 {
    std::env::var("LUNIX_EXIT2_SEED_BASE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// The configurations a fixed scenario runs: the gate's all six, a smoke's one.
fn fixed_configs() -> Vec<Cfg> {
    if full() {
        CONFIGS.to_vec()
    } else {
        vec![CONFIGS[1]]
    }
}

/// The seeds of a randomised scenario: 100 (gate) or 3 (smoke), each with the
/// configuration its number picks.
fn seeds() -> Vec<(Cfg, u64)> {
    let n = if full() { 100 } else { 3 };
    let base = seed_base();
    (0..n)
        .map(|i| {
            let seed = base + i;
            let idx = usize::try_from(seed % 6).expect("small");
            (CONFIGS[idx], seed)
        })
        .collect()
}

fn tag((mode, cs): Cfg, seed: u64) -> String {
    format!("{mode:?} {}k seed {seed}", cs >> 10)
}

/// Runs the iterations of one scenario, counts them, and prints and asserts
/// the count.
struct Cell {
    name: &'static str,
    done: u64,
    t0: Instant,
}

impl Cell {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            done: 0,
            t0: Instant::now(),
        }
    }

    fn iter(&mut self, tag: &str, f: impl FnOnce()) {
        if let Err(e) = catch_unwind(AssertUnwindSafe(f)) {
            eprintln!(
                "X2 {} FAILED: iteration [{tag}]; rerun: LUNIX_EXIT2_SEED_BASE=<seed> cargo test --release -p lunixd --features testsupport --test exit2_x2 -- {}",
                self.name,
                self.name.to_lowercase()
            );
            resume_unwind(e);
        }
        self.done += 1;
    }

    fn finish(self, expected: u64) {
        println!(
            "X2 {}: iterations {} (expected {expected}), full {}, {:?}, invariant checks so far {}",
            self.name,
            self.done,
            full(),
            self.t0.elapsed(),
            inv::CHECKS.load(std::sync::atomic::Ordering::SeqCst)
        );
        assert_eq!(self.done, expected, "{}: the iteration count", self.name);
    }
}

// ------------------------------------------------------------- invariants

fn keys(w: &World) -> BTreeSet<String> {
    Snap::of(w.two.bucket()).objects.keys().cloned().collect()
}

/// Every violation of the bucket-level invariants: the chain from the tip, the
/// published tip, the removals the log accounts for, and `fsck --bucket
/// --deep` (whose `expected` codes must all be reported). `published` is the
/// highest tip a host confirmed.
fn violations(
    w: &World,
    what: &str,
    before: &BTreeSet<String>,
    published: u64,
    expected: &[&str],
) -> Vec<String> {
    let snap = Snap::of(w.two.bucket());
    let mut out = Vec::new();
    for (name, v) in [
        ("chain", inv::chain(&snap, &w.meta)),
        ("tip", inv::tip_not_lost(&snap, published)),
        ("removals", inv::removals_accounted(before, &snap)),
        ("fsck", inv::fsck_expect(w, w.two.bucket(), expected)),
    ] {
        out.extend(v.into_iter().map(|m| format!("{what}: {name}: {m}")));
    }
    out
}

/// The invariants every scenario ends with.
fn finish(w: &World, what: &str, before: &BTreeSet<String>, published: u64) {
    finish_expect(w, what, before, published, &[]);
}

/// As [`finish`], for a bucket damaged on purpose: `fsck` must report the
/// `expected` codes.
fn finish_expect(
    w: &World,
    what: &str,
    before: &BTreeSet<String>,
    published: u64,
    expected: &[&str],
) {
    inv::require(what, violations(w, what, before, published, expected));
}

/// The writer of slot `slot` stood at log position `inv::applied_at`: the
/// zombie `z` wrote no commit and applied nothing after the successor's EPOCH.
fn fenced_silent(w: &World, what: &str, zombie: HostId, successor_epoch_slot: u64) {
    let ops = w.two.bucket().ops();
    let at = inv::applied_at(&ops, successor_epoch_slot)
        .unwrap_or_else(|| panic!("{what}: no applied PUT of slot {successor_epoch_slot}"));
    inv::require(
        &format!("{what}: zombie commits"),
        inv::zombie_silent(&ops, zombie, at),
    );
    inv::require(
        &format!("{what}: zombie mutations"),
        inv::zombie_mutation_free(&ops, zombie, at),
    );
}

fn heal(a: &BackendAttached, what: &str) {
    inv::require(what, inv::no_silent_heal(a, what));
}

fn lease_held(e: &AttachBackendError) -> Option<(String, u64, u64)> {
    match e {
        AttachBackendError::Reconcile(ReconcileError::Lease(AcquireError::LeaseHeld {
            host,
            epoch,
            deadline,
            ..
        })) if e.ctl().code == ErrorCode::LeaseHeld => Some((host.clone(), epoch.0, deadline.0)),
        _ => None,
    }
}

fn fence_of(a: &BackendAttached) -> FenceState {
    a.stack.remote.as_ref().expect("remote").authority().fence()
}

fn valid_until(a: &BackendAttached) -> Duration {
    a.stack
        .remote
        .as_ref()
        .expect("remote")
        .authority()
        .last_valid_until()
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).expect("ms")
}

// ------------------------------------------------------------------- F1

/// F1: A detaches with release; B attaches. B acquires without waiting; B's
/// epoch is A's + 1; B sees A's last published state; no `LeaseHeld`.
fn f1(cfg: Cfg, seed: u64) {
    let mut w = World::new(&format!("x2-f1-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 8 + usize::try_from(seed % 8).expect("small"));
    w.wait_published(&a);
    let want = w.oracle.bytes().to_vec();
    heal(&a, "F1 A");
    let body = w.detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let lease = w.lease_object().expect("a lease after the release");
    assert!(lease.released, "the lease is marked released");
    assert_eq!(lease.epoch.0, e_a);
    let published = w.bucket_tip();
    // `attach` fails if the attach waited, and unwraps any error (LeaseHeld).
    let b = w.attach(B, LeaseMode::Normal);
    assert_eq!(b.lease_epoch, e_a + 1, "B's epoch is A's + 1");
    assert_eq!(
        b.epoch_slot.0,
        published + 1,
        "B's EPOCH follows A's last slot"
    );
    World::assert_device(&b, &want, "B sees A's last published state");
    heal(&b, "F1 B");
    finish(&w, "F1", &before, published);
}

#[test]
fn f1_release_then_attach() {
    let mut cell = Cell::new("F1");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f1(*cfg, i as u64));
    }
    cell.finish(cfgs.len() as u64);
}

// ------------------------------------------------------------------- F2

/// F2: B attaches while A holds a live lease and keeps renewing (3 x TTL). B
/// fails `LeaseHeld{owner, deadline}` or waits and never acquires; A is
/// undisturbed.
fn f2(cfg: Cfg, seed: u64) {
    let mut w = World::new(&format!("x2-f2-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 6);
    w.wait_published(&a);
    let first_deadline = w.lease_object().expect("A's lease").deadline.0;
    let published = w.bucket_tip();
    let (r, waited) = w.attach_now(B, LeaseMode::Normal);
    assert!(!waited, "the default attach does not wait");
    let e = r.err().expect("B is refused");
    let (host, epoch, deadline) = lease_held(&e).unwrap_or_else(|| panic!("not LeaseHeld: {e:?}"));
    assert_eq!(host, A.name(), "the holder is named");
    assert_eq!(epoch, e_a);
    assert!(deadline >= w.clock.now().0, "the deadline is in the future");
    let t0 = w.clock.monotonic();
    let e = w
        .attach_wait(B, LeaseMode::Normal, Some(w.cfg.ttl * 3))
        .err()
        .expect("B never acquires");
    assert!(lease_held(&e).is_some(), "{e:?}");
    assert!(
        w.clock.monotonic() - t0 >= w.cfg.ttl * 3,
        "B waited the whole bound"
    );
    // A is undisturbed: same epoch, still Live, lease renewed meanwhile, still
    // the holder, and still writing and publishing.
    assert!(
        matches!(fence_of(&a), FenceState::Live),
        "{:?}",
        fence_of(&a)
    );
    let lease = w.lease_object().expect("A's lease");
    assert_eq!(lease.host, A.name());
    assert_eq!(lease.epoch.0, e_a);
    assert!(lease.deadline.0 > first_deadline, "A kept renewing");
    w.write(&a, 4);
    w.wait_published(&a);
    World::assert_device(&a, w.oracle.bytes(), "A's data");
    assert_eq!(w.mutations_by(B), 0, "B wrote nothing");
    heal(&a, "F2 A");
    let published = published.max(w.bucket_tip());
    finish(&w, "F2", &before, published);
}

#[test]
fn f2_live_lease_refuses_b() {
    let mut cell = Cell::new("F2");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f2(*cfg, i as u64));
    }
    cell.finish(cfgs.len() as u64);
}

// ------------------------------------------------------------------- F3

/// F3: A is killed; B attaches after TTL + skew allowance. B acquires; A's
/// unpublished commits are absent; B's EPOCH commit is at the published tip +
/// 1; no earlier than deadline + skew allowance on B's clock.
fn f3(cfg: Cfg, seed: u64, early: bool) {
    let mut w = World::new(&format!("x2-f3-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 6 + usize::try_from(seed % 5).expect("small"));
    w.wait_published(&a);
    let kept = w.oracle.clone();
    let published = w.bucket_tip();
    // A's later commits cannot reach the bucket: they stay unpublished.
    w.two.partition(&w.host(A), true);
    w.write(&a, 1 + usize::try_from(seed % 4).expect("small"));
    assert!(
        World::local_tip(&a).0 > published,
        "A holds a commit the bucket does not"
    );
    let vu = valid_until(&a);
    a.kill();
    w.two.partition(&w.host(A), false);
    let lease = w.lease_object().expect("A's lease stays");
    let b = if early {
        // The negative control: B does not wait for the lease to run out.
        w.attach(B, LeaseMode::Steal)
    } else {
        w.past_validity(B);
        w.attach_wait(B, LeaseMode::Steal, None)
            .unwrap_or_else(|e| panic!("B: {e}"))
    };
    let wall = w.clock.now().0;
    inv::require(
        "F3: timing",
        inv::takeover_not_early(lease.deadline.0, w.cfg.skew_allowance, wall),
    );
    let late = lease.deadline.0 + ms(w.cfg.skew_allowance) + ms(w.cfg.ttl / 10) * 2 + 1000;
    assert!(
        wall <= late,
        "B took the lease long after it could: {wall} > {late}"
    );
    assert!(w.clock.monotonic() >= vu, "no overlap of A's validity");
    assert_eq!(b.lease_epoch, e_a + 1);
    assert_eq!(
        b.epoch_slot.0,
        published + 1,
        "B's EPOCH is at the published tip + 1"
    );
    w.oracle = kept;
    World::assert_device(&b, w.oracle.bytes(), "A's unpublished commits are absent");
    heal(&b, "F3 B");
    fenced_silent(&w, "F3", A, b.epoch_slot.0);
    finish(&w, "F3", &before, published);
}

#[test]
fn f3_killed_owner_is_taken_over() {
    let mut cell = Cell::new("F3");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f3(*cfg, i as u64, false));
    }
    cell.finish(cfgs.len() as u64);
}

// ------------------------------------------------------------------- F4

/// F4: A is partitioned from the bucket (local I/O continues) for 2 x TTL; B
/// steals after the deadline; the partition heals. A self-fences at
/// `ttl - skew`, parks writes, goes read-only after `fence_grace`; B's chain is
/// clean; after the heal A writes nothing B's chain names, A's reads work, and
/// A's re-attach succeeds with its unpublished state set aside.
fn f4(cfg: Cfg, seed: u64) {
    let mut w = World::new(&format!("x2-f4-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 8);
    w.wait_published(&a);
    let mut published = w.bucket_tip();
    let ttl = w.cfg.ttl;
    let t0 = w.clock.monotonic();
    w.two.partition(&w.host(A), true);
    // Local I/O continues while the bucket is out of reach.
    let mut oa = w.oracle.clone();
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        for _ in 0..3 {
            oa.write(&mut d);
        }
        assert!(d.flush(0).is_ok());
    }
    a.stack.engine.commit_now(true).expect("a local cut");
    assert!(World::local_tip(&a).0 > published);
    let vu = valid_until(&a);
    assert!(matches!(fence_of(&a), FenceState::Live));
    pass_until(&w.clock, ttl * 2, "A fencing", || w.clock.monotonic() >= vu);
    assert!(
        matches!(fence_of(&a), FenceState::Fencing { .. }),
        "no renewal by valid_until (ttl - skew): {:?}",
        fence_of(&a)
    );
    // A write now parks until the fence is final, then fails read-only.
    let grace = w.cfg.fence_grace;
    let parked = std::thread::scope(|s| {
        let h = s.spawn(|| {
            let mut d = Driver::new(&a.stack).expect("driver");
            let st = d.write(0, 0, &[9u8; 4096], false);
            (st, Instant::now())
        });
        std::thread::sleep(Duration::from_millis(100));
        let still = !h.is_finished();
        pass_until(&w.clock, grace * 2, "A fenced", || {
            matches!(fence_of(&a), FenceState::Fenced)
        });
        let (st, _) = h.join().expect("the writer");
        (still, st)
    });
    assert!(parked.0, "a write parks while the lease is fencing");
    assert!(
        !parked.1.is_ok(),
        "and fails once the fence is final: {:?}",
        parked.1
    );
    assert!(w.clock.monotonic() >= vu + grace);
    // B steals once the deadline and the allowance are past.
    w.past_validity(B);
    let b = w
        .attach_wait(B, LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("B: {e}"));
    assert!(b.lease_epoch > e_a);
    w.write(&b, 4);
    w.wait_published(&b);
    published = published.max(w.bucket_tip());
    pass_until(&w.clock, ttl * 4, "2 x TTL of partition", || {
        w.clock.monotonic() - t0 >= ttl * 2
    });
    // The partition heals: A is fenced for good; its reads still work.
    w.two.partition(&w.host(A), false);
    pass(&w.clock, w.cfg.renew * 2);
    assert!(matches!(fence_of(&a), FenceState::Fenced));
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        assert_eq!(
            Oracle::first_difference(&mut d, oa.bytes()).expect("A reads"),
            None,
            "A's reads work and show its local state"
        );
    }
    w.wait_published(&b);
    fenced_silent(&w, "F4", A, b.epoch_slot.0);
    heal(&b, "F4 B");
    finish(&w, "F4", &before, published);
    // A's re-attach: the unpublished state is set aside and audited, the
    // volume adopts B's chain.
    a.kill();
    let slot_b = b.epoch_slot.0;
    let epoch_b = b.lease_epoch;
    let body = w.detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let a2 = w.attach(A, LeaseMode::Normal);
    assert!(a2.lease_epoch > epoch_b);
    assert!(
        a2.set_aside_bytes > 0,
        "A's unpublished state was set aside"
    );
    assert!(
        w.events.names().iter().any(|n| n == "reconcile_set_aside"),
        "and audited: {:?}",
        w.events.names()
    );
    World::assert_device(&a2, w.oracle.bytes(), "A adopts B's chain");
    assert!(w.bucket_tip() > slot_b);
    heal(&a2, "F4 A again");
    finish(&w, "F4 after the re-attach", &before, published);
}

#[test]
fn f4_partitioned_owner_is_stolen_from() {
    let mut cell = Cell::new("F4");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f4(*cfg, i as u64));
    }
    cell.finish(cfgs.len() as u64);
}

// ------------------------------------------------------------------- F5

/// `(applied, outcome)` of every op of `host` of `kind` on keys containing
/// `part`, in start order.
fn op_outcomes(w: &World, host: HostId, kind: OpKind, part: &str) -> Vec<(bool, String)> {
    w.two
        .bucket()
        .ops()
        .iter()
        .filter(|r| *r.handle == *host.name() && r.kind == kind && r.key.contains(part))
        .map(|r| (r.applied, format!("{}", r.outcome)))
        .collect()
}

/// F5: A is paused for 3 x TTL (the hold gate: its requests are sent and land
/// when it resumes) with (a) a renewal and (b) a commit PUT in flight, and (c)
/// a DELETE it decides to send after its validity. On resume: (a) the renewal
/// is refused and A is fenced; (b) the commit PUT lands as 412; (c) no DELETE
/// request is sent past the delete fence. (d), a held DELETE that lands late
/// across takeovers, is the GC rig's (see the audit table).
fn f5(cfg: Cfg, seed: u64) {
    let mut w = World::new(&format!("x2-f5-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 6);
    w.wait_published(&a);
    let mut published = w.bucket_tip();
    // The object a GC pass of A would delete, and its delete fence.
    let dead = {
        let id = lunix_format::ObjId::from_raw(0x00ff_0000_0000_0000 | (seed + 1)).expect("an id");
        let be = a.stack.remote.as_ref().expect("remote").data().clone();
        let key = be
            .volume_key(&lunix_format::paths::segment(id))
            .expect("a key");
        be.put_create(&key, b"dead".to_vec().into(), lunix_s3::Lane::Bulk)
            .expect("the dead object");
        key
    };
    let fence = lunix_iface::gc::DeleteFence {
        epoch: lunix_format::Epoch(e_a),
        valid_until: valid_until(&a),
    };
    // (a) a renewal in flight: the next renewal and the next commit PUT are
    // sent, A's caller gives up on them, and they land when A resumes.
    let n0 = op_outcomes(&w, A, OpKind::Put, "lease").len();
    w.host(A)
        .store()
        .script(OpKind::Put, "lease", Calls::Every, Fault::LandsLater);
    w.host(A)
        .store()
        .script(OpKind::Put, "commits/", Calls::Every, Fault::LandsLater);
    pass_until(&w.clock, w.cfg.ttl, "A renews", || {
        w.held()
            .iter()
            .any(|h| h.kind == OpKind::Put && h.key.ends_with("lease"))
    });
    // (b) a commit PUT too.
    let kept = w.oracle.clone();
    {
        let mut d = Driver::new(&a.stack).expect("driver");
        for _ in 0..3 {
            w.oracle.write(&mut d);
        }
        assert!(d.flush(0).is_ok());
    }
    a.stack.engine.commit_now(true).expect("a cut");
    w.wait_held("A's commit PUT", |h| {
        h.kind == OpKind::Put && h.key.contains("commits/")
    });
    // The pause: A sees no answer, B steals once the validity is past, and
    // 3 x TTL pass.
    w.past_validity(B);
    let b = w
        .attach_wait(B, LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("B: {e}"));
    pass(&w.clock, w.cfg.ttl * 3);
    assert!(b.lease_epoch > e_a);
    // B's lineage: the published state only (A's cut never reached the bucket).
    w.oracle = kept;
    World::assert_device(&b, w.oracle.bytes(), "B sees the published state");
    published = published.max(w.bucket_tip());
    let b_slot = b.epoch_slot.0;
    // (c) A resumes and would delete: the fence refuses before any request.
    let out = a
        .stack
        .remote
        .as_ref()
        .expect("remote")
        .data()
        .delete(&dead, &fence)
        .expect("a delete answer");
    assert!(
        matches!(out, lunix_s3::DeleteOutcome::Fenced),
        "no DELETE is sent past the fence: {out:?}"
    );
    assert!(
        op_outcomes(&w, A, OpKind::Delete, "segments").is_empty(),
        "A sent no DELETE"
    );
    // The resume: the parked requests land.
    w.host(A).store().clear();
    let released = w.host(A).store().release_all();
    assert!(
        released >= 2,
        "the renewal and the commit were parked: {released}"
    );
    pass(&w.clock, w.cfg.renew * 2);
    let renews = op_outcomes(&w, A, OpKind::Put, "lease");
    assert!(renews.len() > n0, "A's renewal was sent");
    assert!(
        renews.iter().skip(n0).all(|(applied, _)| !applied),
        "(a) the renewal lands as a refusal: {renews:?}"
    );
    assert!(
        matches!(fence_of(&a), FenceState::Fenced),
        "{:?}",
        fence_of(&a)
    );
    let commits = op_outcomes(&w, A, OpKind::Put, "commits/");
    assert!(
        commits
            .iter()
            .any(|(applied, out)| !*applied && out.contains("AlreadyExists")),
        "(b) the commit PUT lands refused (the slot is B's): {commits:?}"
    );
    fenced_silent(&w, "F5", A, b_slot);
    assert!(
        w.two
            .bucket()
            .image()
            .objects()
            .any(|(k, _)| k == dead.full()),
        "the dead object is still there"
    );
    heal(&b, "F5 B");
    finish(&w, "F5", &before, published);
}

#[test]
fn f5_paused_owner_resumes_fenced() {
    let mut cell = Cell::new("F5");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f5(*cfg, i as u64));
    }
    cell.finish(cfgs.len() as u64);
}

// ------------------------------------------------------------------- F6

const STEAL_WARNING: &str = include_str!("../../lunix-cli/src/warn.rs");
const CLI_CMD: &str = include_str!("../../lunix-cli/src/cmd.rs");

/// F6: B runs `attach --steal` while A is alive and healthy. B acquires at
/// once with an audit line; A's next renewal or commit fences A; A's in-flight
/// commit gets a 412; B's data is intact; A's unpublished commits are lost;
/// the CLI prints the delete warning before it sends anything.
fn f6(cfg: Cfg, seed: u64) {
    assert!(
        STEAL_WARNING.contains("pub const STEAL_CONSEQUENCE")
            && STEAL_WARNING.contains("unpublished\ncommits are lost")
            && STEAL_WARNING.contains("voids the delete fence")
            && CLI_CMD.contains(r#"require_yes("--steal", crate::warn::STEAL_CONSEQUENCE"#),
        "the CLI's steal warning (printed by attach --steal before the request)"
    );
    let mut w = World::new(&format!("x2-f6-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 8);
    w.wait_published(&a);
    let kept = w.oracle.clone();
    let published = w.bucket_tip();
    // A's next commit PUT is in flight when B steals.
    w.host(A)
        .store()
        .script(OpKind::Put, "commits/", Calls::Every, Fault::LandsLater);
    w.write(&a, 3);
    w.wait_held("A's commit PUT", |h| {
        h.kind == OpKind::Put && h.key.contains("commits/")
    });
    let b = w.attach(B, LeaseMode::Steal);
    let ev = w.audit(B).events.lock().expect("audit").clone();
    assert!(
        matches!(ev.first(), Some(AuditEvent::StealIntent { from_host, from_epoch, .. })
            if *from_host == A.name() && from_epoch.0 == e_a),
        "the steal's intent is audited first: {ev:?}"
    );
    assert!(
        ev.iter().any(|e| matches!(
            e,
            AuditEvent::StealDone {
                result: StealResult::Won,
                ..
            }
        )),
        "and its outcome: {ev:?}"
    );
    assert_eq!(b.lease_epoch, e_a + 1);
    assert_eq!(b.epoch_slot.0, published + 1);
    // A's next renewal fences it, and its late commit PUT is refused.
    pass_until(&w.clock, w.cfg.ttl * 2, "A fenced", || {
        matches!(fence_of(&a), FenceState::Fenced)
    });
    w.host(A).store().clear();
    assert!(w.host(A).store().release_all() >= 1);
    pass(&w.clock, Duration::from_secs(2));
    let commits = op_outcomes(&w, A, OpKind::Put, "commits/");
    assert!(
        commits
            .iter()
            .any(|(applied, out)| !*applied && out.contains("AlreadyExists")),
        "A's in-flight commit PUT is refused: {commits:?}"
    );
    // B's data is intact and A's unpublished commits are lost.
    w.oracle = kept;
    World::assert_device(&b, w.oracle.bytes(), "B's data");
    w.write(&b, 4);
    w.wait_published(&b);
    World::assert_device(&b, w.oracle.bytes(), "B's data after more writes");
    fenced_silent(&w, "F6", A, b.epoch_slot.0);
    heal(&b, "F6 B");
    finish(&w, "F6", &before, w.bucket_tip());
}

#[test]
fn f6_steal_from_a_live_owner() {
    let mut cell = Cell::new("F6");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f6(*cfg, i as u64));
    }
    cell.finish(cfgs.len() as u64);
}

// ------------------------------------------------------------------- F7

/// F7, the lease race: two hosts take a free lease together, `rounds` times,
/// on a bucket that answers lost conditional writes as AWS does (409 when the
/// swap overlapped a landed write) with random delays; exactly one acquires per
/// round, the loser gets `LeaseHeld` naming the winner, epochs rise by one.
fn f7_lease(cfg: Cfg, seed: u64, rounds: u64) -> (u64, u64) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    use lunix_sync::lease::{AcquireMode, Acquirer, AttachFloor, MemLeaseOwn, Owner, Released};
    use lunixd::bucket::{backend_config, BackendKind};

    let w = World::new(&format!("x2-f7a-{seed}"), cfg.0, cfg.1, seed);
    let bucket = lunix_s3fault::Bucket::builder()
        .preset(lunix_s3fault::Preset::AwsLike)
        .seed(seed)
        .build();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime");
    let max_delay = Duration::from_micros(500 + 500 * (seed % 5));
    let hosts: Vec<_> = (0..2)
        .map(|i| {
            let name = format!("race{i}");
            let h = bucket.handle(&name);
            h.script(
                Select::Any,
                "lease",
                Calls::Every,
                Fault::Latency(lunix_s3fault::Latency::Uniform {
                    min: Duration::ZERO,
                    max: max_delay,
                }),
            );
            let be = lunix_s3::Backend::from_store(
                "main",
                "vol",
                h.clone(),
                rt.handle().clone(),
                backend_config(BackendKind::Lease, w.two.clock()),
            )
            .expect("a backend")
            .for_volume(&w.tv.uuid);
            (
                name,
                h,
                be,
                Arc::new(MemLeaseOwn::new()),
                x2::world::RecAudit::default(),
            )
        })
        .collect();
    let acquirer = |i: usize| {
        Acquirer::new(
            hosts[i].2.clone(),
            w.meta.clone(),
            w.two.clock(),
            w.tv.uuid,
            Owner {
                host: hosts[i].0.clone(),
                cluster: String::new(),
            },
            w.cfg,
        )
    };
    let floor = AttachFloor {
        chain_epoch: lunix_format::Epoch(0),
        pins_max_epoch: 0,
    };
    let lost_cas = AtomicU64::new(0);
    let immediate = AtomicU64::new(0);
    let mut last = 0u64;
    for round in 0..rounds {
        // Free (absent, then released by the last winner): both read the same
        // lease and try to take it.
        let puts_before: Vec<usize> = hosts
            .iter()
            .map(|h| h.1.calls(OpKind::Put, "lease"))
            .collect();
        let barrier = Barrier::new(2);
        let results: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..2)
                .map(|i| {
                    let (barrier, hosts, acquirer) = (&barrier, &hosts, &acquirer);
                    s.spawn(move || {
                        let acq = acquirer(i);
                        barrier.wait();
                        acq.acquire(floor, AcquireMode::Normal, hosts[i].3.clone(), &hosts[i].4)
                    })
                })
                .collect();
            hs.into_iter().map(|t| t.join().expect("a host")).collect()
        });
        let winners: Vec<usize> = (0..2).filter(|i| results[*i].is_ok()).collect();
        assert_eq!(winners.len(), 1, "round {round}: exactly one winner");
        let win = winners[0];
        let epoch = lunix_iface::sync::AuthorityState::epoch(results[win].as_ref().expect("won")).0;
        assert_eq!(epoch, last + 1, "round {round}: epochs rise by one");
        last = epoch;
        let loser = 1 - win;
        match &results[loser] {
            Err(AcquireError::LeaseHeld { host, epoch: e, .. }) => {
                assert_eq!(host, &hosts[win].0, "round {round}: the winner is named");
                assert_eq!(e.0, last, "round {round}");
                if hosts[loser].1.calls(OpKind::Put, "lease") > puts_before[loser] {
                    lost_cas.fetch_add(1, Ordering::SeqCst);
                } else {
                    immediate.fetch_add(1, Ordering::SeqCst);
                }
            }
            other => panic!("round {round}: the loser: {:?}", other.as_ref().err()),
        }
        let released = results[win].as_ref().expect("won").release();
        assert_eq!(released, Released::Confirmed, "round {round}: the release");
    }
    let (lost, imm) = (
        lost_cas.load(Ordering::SeqCst),
        immediate.load(Ordering::SeqCst),
    );
    assert_eq!(lost + imm, rounds, "every round had one loser");
    println!("X2 F7 lease race {cfg:?} seed {seed}: {rounds} rounds, losers that lost the CAS {lost}, that read the winner {imm}");
    (lost, imm)
}

#[test]
fn f7_lease_race() {
    let mut cell = Cell::new("F7");
    let (rounds, configs): (u64, Vec<Cfg>) = if full() {
        (1000, CONFIGS.to_vec())
    } else {
        (100, vec![CONFIGS[1]])
    };
    let mut lost_total = 0;
    for (i, cfg) in configs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || {
            let (lost, _) = f7_lease(*cfg, i as u64, rounds);
            lost_total += lost;
        });
    }
    assert!(lost_total > 0, "the lost-CAS path was never raced");
    println!("X2 F7: {} rounds in all", rounds * configs.len() as u64);
    cell.finish(configs.len() as u64);
}

/// F7 on the stack: A and B attach to a free volume together, `rounds` times,
/// with random delays on the lease requests; exactly one attaches per round,
/// the other is told `LeaseHeld`; one EPOCH commit per epoch, the chain
/// verifies.
fn f7_stack(cfg: Cfg, seed: u64, rounds: u64) -> [u64; 2] {
    use std::sync::Barrier;

    let mut w = World::new(&format!("x2-f7b-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let mut last = a.lease_epoch;
    w.write(&a, 6);
    w.wait_published(&a);
    let body = w.detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let max_delay = Duration::from_micros(500 + 500 * (seed % 5));
    for h in [A, B] {
        w.host(h).store().script(
            Select::Any,
            "lease",
            Calls::Every,
            Fault::Latency(lunix_s3fault::Latency::Uniform {
                min: Duration::ZERO,
                max: max_delay,
            }),
        );
    }
    // B's volume is imported before the race, from the bucket.
    let _ = w.volume_of(B);
    let mut won = [0u64; 2];
    for round in 0..rounds {
        let reqs = [
            w.request(A, LeaseMode::Normal),
            w.request(B, LeaseMode::Normal),
        ];
        let barrier = Barrier::new(2);
        // Random head starts, so that either host can be first at the lease.
        let mut rng =
            lunixd::testsupport::TestRng::new(seed.wrapping_mul(1000).wrapping_add(round));
        let jitter = [rng.below(60), rng.below(60)];
        let results: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = reqs
                .into_iter()
                .zip(jitter)
                .map(|(r, j)| {
                    let barrier = &barrier;
                    s.spawn(move || {
                        barrier.wait();
                        std::thread::sleep(Duration::from_millis(j));
                        lunixd::stack::attach_backend(r)
                    })
                })
                .collect();
            hs.into_iter()
                .map(|t| t.join().expect("an attach"))
                .collect()
        });
        let mut results: Vec<_> = results.into_iter().map(Some).collect();
        let oks: Vec<usize> = (0..2)
            .filter(|i| results[*i].as_ref().is_some_and(Result::is_ok))
            .collect();
        assert_eq!(oks.len(), 1, "round {round}: exactly one attaches");
        let win = oks[0];
        let loser = 1 - win;
        let Err(e) = results[loser].take().expect("a result") else {
            panic!("round {round}: the loser attached too");
        };
        assert!(lease_held(&e).is_some(), "round {round}: the loser: {e:?}");
        let got = results[win].take().expect("a result").expect("won");
        let got = x2::clock::OnClock::new(got, &w.clock);
        assert_eq!(
            got.lease_epoch,
            last + 1,
            "round {round}: one epoch per round"
        );
        last = got.lease_epoch;
        won[win] += 1;
        w.write(&got, 2);
        w.wait_published(&got);
        heal(&got, "F7 winner");
        let body = w.detach_release(got);
        assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    }
    println!(
        "X2 F7 stack {cfg:?} seed {seed}: {rounds} rounds, wins A {} B {}",
        won[0], won[1]
    );
    let published = w.bucket_tip();
    finish(&w, "F7 stack", &before, published);
    won
}

#[test]
fn f7_stack_attach_race() {
    let mut cell = Cell::new("F7s");
    let rounds = if full() { 6 } else { 3 };
    let seeds = seeds();
    let mut won = [0u64; 2];
    for (cfg, seed) in &seeds {
        cell.iter(&tag(*cfg, *seed), || {
            let r = f7_stack(*cfg, *seed, rounds);
            won[0] += r[0];
            won[1] += r[1];
        });
    }
    println!("X2 F7s: wins A {} B {}", won[0], won[1]);
    if full() {
        assert!(won[0] > 0 && won[1] > 0, "both hosts won a round: {won:?}");
    }
    cell.finish(seeds.len() as u64);
}

// ------------------------------------------------------------------- F8

/// The epoch of the commit stored at `slot`.
fn epoch_at(w: &World, slot: u64) -> u64 {
    let snap = Snap::of(w.two.bucket());
    let bytes = *snap
        .commits()
        .get(&slot)
        .unwrap_or_else(|| panic!("slot {slot} is not in the bucket"));
    use lunix_iface::crypto::CommitCodec as _;
    w.meta
        .open_commit(lunix_format::CommitSeq(slot), bytes)
        .expect("the commit opens")
        .common()
        .epoch
        .0
}

/// F8: B's lease CAS succeeded, then A (its lease expired, unaware) publishes a
/// commit. `zombie_first`: before B's EPOCH write (B's EPOCH gets 412, B
/// replays A's valid commit, retries at the next slot, A then fences);
/// otherwise after it (A's commit gets 412 and A fences). B's attach is a
/// steal: A is paused, its commit PUT in flight, its lease still the bucket's.
fn f8(cfg: Cfg, seed: u64, zombie_first: bool) {
    let mut w = World::new(&format!("x2-f8-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 8);
    w.wait_published(&a);
    let kept = w.oracle.clone();
    let published = w.bucket_tip();
    w.host(A)
        .store()
        .script(OpKind::Put, "commits/", Calls::Every, Fault::LandsLater);
    w.write(&a, 3);
    w.wait_held("A's commit PUT", |h| {
        h.kind == OpKind::Put && h.key.contains("commits/")
    });
    let pause = x2::world::PausePoint::new("epoch.before_put");
    if zombie_first {
        w.claim_points
            .lock()
            .expect("points")
            .insert(B, pause.clone());
    }
    let req = w.request(B, LeaseMode::Steal);
    let b = std::thread::scope(|s| {
        let t = s.spawn(move || lunixd::stack::attach_backend(req));
        if zombie_first {
            // B holds the lease and is about to write its EPOCH: A's commit
            // lands first.
            pause.wait_reached();
            w.host(A).store().clear();
            assert!(w.host(A).store().release_all() >= 1);
            let t0 = Instant::now();
            while !Snap::of(w.two.bucket())
                .commits()
                .contains_key(&(published + 1))
            {
                assert!(
                    t0.elapsed() < Duration::from_secs(30),
                    "A's commit never landed"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            pause.release();
        }
        t.join().expect("B's attach")
    });
    let b = x2::clock::OnClock::new(b.unwrap_or_else(|e| panic!("B: {e}")), &w.clock);
    assert_eq!(b.lease_epoch, e_a + 1);
    if zombie_first {
        assert_eq!(
            epoch_at(&w, published + 1),
            e_a,
            "the slot holds A's commit"
        );
        assert_eq!(
            b.epoch_slot.0,
            published + 2,
            "B's EPOCH retried at the next slot"
        );
        assert_eq!(epoch_at(&w, b.epoch_slot.0), e_a + 1);
        World::assert_device(&b, w.oracle.bytes(), "B replayed A's valid commit");
    } else {
        assert_eq!(b.epoch_slot.0, published + 1);
        w.host(A).store().clear();
        assert!(w.host(A).store().release_all() >= 1);
        pass(&w.clock, Duration::from_secs(2));
        let commits = op_outcomes(&w, A, OpKind::Put, "commits/");
        assert!(
            commits
                .iter()
                .any(|(applied, out)| !*applied && out.contains("AlreadyExists")),
            "A's commit PUT is refused: {commits:?}"
        );
        w.oracle = kept;
        World::assert_device(&b, w.oracle.bytes(), "A's late commit never was");
    }
    // A fences at its next renewal or commit.
    pass_until(&w.clock, w.cfg.ttl * 2, "A fenced", || {
        matches!(fence_of(&a), FenceState::Fenced)
    });
    w.write(&b, 2);
    w.wait_published(&b);
    World::assert_device(&b, w.oracle.bytes(), "B after");
    // A's commit, if it landed, is below B's EPOCH: nothing of A's after it.
    fenced_silent(&w, "F8", A, b.epoch_slot.0);
    heal(&b, "F8 B");
    finish(&w, "F8", &before, w.bucket_tip());
}

#[test]
fn f8_zombie_commit_before_the_epoch_write() {
    let mut cell = Cell::new("F8a");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f8(*cfg, i as u64, true));
    }
    cell.finish(cfgs.len() as u64);
}

#[test]
fn f8_zombie_commit_after_the_epoch_write() {
    let mut cell = Cell::new("F8b");
    let cfgs = fixed_configs();
    for (i, cfg) in cfgs.iter().enumerate() {
        cell.iter(&tag(*cfg, i as u64), || f8(*cfg, i as u64, false));
    }
    cell.finish(cfgs.len() as u64);
}

// ------------------------------------------------------------------- F9

/// How many ops of `host` on keys containing `part` took effect and were
/// answered with a timeout (the ambiguity F9 scripts).
fn ambiguous(w: &World, host: HostId, part: &str) -> usize {
    w.two
        .bucket()
        .ops()
        .iter()
        .filter(|r| {
            *r.handle == *host.name()
                && r.kind == OpKind::Put
                && r.key.contains(part)
                && r.applied
                && r.outcome == lunix_s3fault::Outcome::Timeout
        })
        .count()
}

/// Iterations of F9 with the renewal and the release both ambiguous, by the
/// release case: `[plain renewal first, none between (stale version)]`.
static F9_RELEASE_CASES: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// F9: an ambiguous CAS (`AppliedThenTimeout`) on the lease acquire, on a
/// renewal, on the release and on the EPOCH PUT: the read-back of our own bytes
/// resolves each as a success; no duplicate EPOCH, no lost lease. Which of the
/// four are ambiguous in an iteration follows the seed (seed 0 mod 4: all).
fn f9(cfg: Cfg, seed: u64) {
    let mut w = World::new(&format!("x2-f9-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let mask: u8 = if seed.is_multiple_of(4) {
        0b1111
    } else {
        1 + u8::try_from((seed.wrapping_mul(2_654_435_761) >> 7) % 15).expect("small")
    };
    let a = w.attach(A, LeaseMode::Reclaim);
    let e_a = a.lease_epoch;
    w.write(&a, 5);
    w.wait_published(&a);
    let body = w.detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let sb = w.host(B).store().clone();
    let lease_put = |n: usize| {
        sb.script(
            OpKind::Put,
            "lease",
            Calls::Nth(n),
            Fault::AppliedThenTimeout,
        );
    };
    if mask & 0b0001 != 0 {
        lease_put(1);
    }
    if mask & 0b0010 != 0 {
        sb.script(
            OpKind::Put,
            "commits/",
            Calls::Nth(1),
            Fault::AppliedThenTimeout,
        );
    }
    let b = w.attach(B, LeaseMode::Normal);
    assert_eq!(
        b.lease_epoch,
        e_a + 1,
        "{mask:04b}: one epoch, no duplicate"
    );
    let lease = w.lease_object().expect("B's lease");
    assert_eq!(
        (lease.host.as_str(), lease.epoch.0, lease.released),
        (B.name().as_str(), e_a + 1, false)
    );
    assert!(matches!(fence_of(&b), FenceState::Live));
    assert_eq!(
        ambiguous(&w, B, "lease"),
        usize::from(mask & 0b0001 != 0),
        "{mask:04b}: the acquire was ambiguous when scripted"
    );
    assert_eq!(
        ambiguous(&w, B, "commits/"),
        usize::from(mask & 0b0010 != 0),
        "{mask:04b}: the EPOCH PUT was ambiguous when scripted"
    );
    if mask & 0b0100 != 0 {
        // The next renewal is applied and its answer lost.
        let d0 = lease.deadline.0;
        lease_put(1);
        pass_until(&w.clock, w.cfg.ttl * 2, "a renewal", || {
            w.lease_object().is_some_and(|l| l.deadline.0 > d0)
        });
        let l = w.lease_object().expect("B's lease");
        assert_eq!((l.host.as_str(), l.epoch.0), (B.name().as_str(), e_a + 1));
        assert!(
            matches!(fence_of(&b), FenceState::Live),
            "{:?}",
            fence_of(&b)
        );
        assert_eq!(
            ambiguous(&w, B, "lease"),
            usize::from(mask & 0b0001 != 0) + 1,
            "{mask:04b}: the renewal was ambiguous"
        );
    }
    w.write(&b, 3);
    w.wait_published(&b);
    World::assert_device(&b, w.oracle.bytes(), "B's data");
    heal(&b, "F9 B");
    let published = w.bucket_tip();
    // How many lease PUTs of B stand in the log before the release starts.
    let lease_puts = |w: &World| -> Vec<lunix_s3fault::OpRecord> {
        w.two
            .bucket()
            .ops()
            .into_iter()
            .filter(|r| *r.handle == *B.name() && r.kind == OpKind::Put && r.key.contains("lease"))
            .collect()
    };
    // With the renewal ambiguous (0100) and the release too (1000) there are
    // two sub-cases. The renewer holds a stale version after an unresolved
    // ambiguous renewal, so its first release CAS is refused and only
    // re-reads; the fault belongs on the first PUT whose If-Match is current.
    // (a) no plain renewal since the ambiguous one (its PUT is the last of
    // B's lease PUTs): the first release PUT is the refusal, the second is
    // the current one, so the fault is on the second. (b) a plain renewal has
    // run since (the clock moves while B writes and publishes, or it is run
    // here by seed): B holds the current version, the fault is on the first.
    let last_is_ambiguous = |w: &World| {
        lease_puts(w)
            .last()
            .is_some_and(|r| r.outcome == lunix_s3fault::Outcome::Timeout)
    };
    let mut stale_release = false;
    if mask & 0b1000 != 0 {
        if mask & 0b0100 != 0 {
            if last_is_ambiguous(&w) && (seed >> 2) & 1 == 1 {
                let d1 = w.lease_object().expect("B's lease").deadline.0;
                pass_until(&w.clock, w.cfg.ttl * 2, "a plain renewal", || {
                    w.lease_object().is_some_and(|l| l.deadline.0 > d1)
                });
            }
            stale_release = last_is_ambiguous(&w);
        }
        sb.clear();
        lease_put(if stale_release { 2 } else { 1 });
        if mask & 0b0100 != 0 {
            F9_RELEASE_CASES[usize::from(stale_release)]
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let before_release = lease_puts(&w).len();
    let body = w.detach_release(b);
    assert!(
        matches!(body, DetachBody::Released { .. }),
        "{mask:04b}: the release resolves as a success: {body:?}"
    );
    let l = w.lease_object().expect("a lease");
    assert!(l.released && l.epoch.0 == e_a + 1, "{l:?}");
    assert_eq!(
        ambiguous(&w, B, "lease"),
        usize::from(mask & 0b0001 != 0)
            + usize::from(mask & 0b0100 != 0)
            + usize::from(mask & 0b1000 != 0),
        "{mask:04b}: the release was ambiguous when scripted"
    );
    if stale_release {
        // The path the sub-case is for: the first release PUT was the stale
        // refusal (not applied), the next one applied and was answered with a
        // timeout, and the lease ended released at the epoch.
        let release: Vec<_> = lease_puts(&w).into_iter().skip(before_release).collect();
        assert!(
            release.len() >= 2
                && !release[0].applied
                && release[1].applied
                && release[1].outcome == lunix_s3fault::Outcome::Timeout,
            "{mask:04b}: the release was not a refusal then an ambiguous retry: {:?}",
            release.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }
    finish(&w, "F9", &before, published);
}

#[test]
fn f9_ambiguous_cas() {
    let mut cell = Cell::new("F9");
    let seeds = seeds();
    for (cfg, seed) in &seeds {
        cell.iter(&tag(*cfg, *seed), || f9(*cfg, *seed));
    }
    let plain = F9_RELEASE_CASES[0].load(std::sync::atomic::Ordering::SeqCst);
    let stale = F9_RELEASE_CASES[1].load(std::sync::atomic::Ordering::SeqCst);
    println!("x2 F9 renewal and release both ambiguous: {plain} with a plain renewal first, {stale} with none between");
    if full() {
        assert!(
            plain > 0 && stale > 0,
            "both sub-cases of the ambiguous release run in the gate: {plain} / {stale}"
        );
    }
    cell.finish(seeds.len() as u64);
}

// ------------------------------------------------------------------ F10

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rollback {
    /// The bucket serves an old sealed lease.
    OldLease,
    /// An older, valid chain prefix, to a host with a floor.
    OlderPrefix,
    /// A fork at the floor.
    Fork,
}

/// F10: bucket rollback. After two tenures (A, then B, whose floor is the
/// newer tip) the bucket is rolled back by hand; B's next attach is refused
/// with the typed reason and writes nothing (op log).
fn f10(cfg: Cfg, seed: u64, case: Rollback) {
    let mut w = World::new(&format!("x2-f10-{seed}"), cfg.0, cfg.1, seed);
    let mut before = keys(&w);
    let a = w.attach(A, LeaseMode::Reclaim);
    w.write(&a, 6);
    w.wait_published(&a);
    let body = w.detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let lease_old = w.lease_bytes();
    let t1 = w.bucket_tip();
    let b = w.attach(B, LeaseMode::Normal);
    w.write(&b, 4);
    w.wait_published(&b);
    let body = w.detach_release(b);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let t2 = w.bucket_tip();
    assert!(t2 > t1, "B's tenure made newer history");
    let mut published = t2;
    let cut_back = |w: &World, before: &mut BTreeSet<String>| {
        let snap = Snap::of(w.two.bucket());
        for seq in snap.commits().keys().copied().filter(|s| *s > t1) {
            w.operator_delete_commit(seq);
            before.retain(|k| {
                !k.ends_with(&lunix_format::paths::commit(lunix_format::CommitSeq(seq)))
            });
        }
    };
    let want = match case {
        Rollback::OldLease => {
            w.operator_put_lease(lease_old);
            ErrorCode::LeaseStale
        }
        Rollback::OlderPrefix => {
            cut_back(&w, &mut before);
            published = t1;
            ErrorCode::Rollback
        }
        Rollback::Fork => {
            cut_back(&w, &mut before);
            // Another host continues the older history past B's floor.
            let c = w.attach(C, LeaseMode::Normal);
            let mut rounds = 0;
            while w.bucket_tip() < t2 {
                rounds += 1;
                assert!(rounds < 20, "C never reached B's height");
                w.write(&c, 1);
                w.wait_published(&c);
            }
            published = w.bucket_tip();
            w.detach_release(c);
            ErrorCode::Fork
        }
    };
    let writes = w.mutations_by(B);
    let (r, waited) = w.attach_now(B, LeaseMode::Normal);
    assert!(!waited, "{case:?}: the refusal came at once");
    let e = r.err().unwrap_or_else(|| panic!("{case:?}: B was let in"));
    assert_eq!(e.ctl().code, want, "{case:?}: {e:?}");
    assert_eq!(
        w.mutations_by(B),
        writes,
        "{case:?}: B wrote before the refusal"
    );
    let expected: &[&str] = match case {
        Rollback::OldLease => &[lunix_fsck::code::LEASE_STALE],
        Rollback::OlderPrefix | Rollback::Fork => &[],
    };
    finish_expect(&w, &format!("F10 {case:?}"), &before, published, expected);
}

#[test]
fn f10_bucket_rollback() {
    let mut cell = Cell::new("F10");
    let cfgs = fixed_configs();
    let cases = [Rollback::OldLease, Rollback::OlderPrefix, Rollback::Fork];
    for (i, cfg) in cfgs.iter().enumerate() {
        for case in cases {
            cell.iter(&format!("{} {case:?}", tag(*cfg, i as u64)), || {
                f10(*cfg, i as u64, case)
            });
        }
    }
    cell.finish((cfgs.len() * cases.len()) as u64);
}

// ------------------------------------------------------------------ F11

/// A skew, within the allowance (10 s): no early steal, no overlap of validity.
fn f11_within(cfg: Cfg, seed: u64) {
    let mut w = World::new(&format!("x2-f11w-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    // +-5 s on the first seeds, then anything below the allowance.
    let mag = match seed % 4 {
        0 | 1 => 5_000,
        _ => 500 + (seed * 997) % 9_000,
    };
    let off = if seed.is_multiple_of(2) {
        i64::try_from(mag).expect("ms")
    } else {
        -i64::try_from(mag).expect("ms")
    };
    w.skew(B, off);
    let a = w.attach(A, LeaseMode::Reclaim);
    w.write(&a, 6);
    w.wait_published(&a);
    let kept = w.oracle.clone();
    let published = w.bucket_tip();
    let vu = valid_until(&a);
    a.kill();
    let lease = w.lease_object().expect("A's lease");
    w.past_validity(B);
    let b = w
        .attach_wait(B, LeaseMode::Steal, None)
        .unwrap_or_else(|e| panic!("B (clock {off:+} ms): {e}"));
    let b_wall = w.clock_of(B).now().0;
    inv::require(
        "F11: no early steal on B's clock",
        inv::takeover_not_early(lease.deadline.0, w.cfg.skew_allowance, b_wall),
    );
    assert!(
        w.clock.monotonic() >= vu,
        "zero overlapping validity: B took the lease at {:?}, A's validity ran to {vu:?}",
        w.clock.monotonic()
    );
    w.oracle = kept;
    World::assert_device(&b, w.oracle.bytes(), "B's data");
    heal(&b, "F11 B");
    fenced_silent(&w, "F11", A, b.epoch_slot.0);
    finish(&w, "F11 within", &before, published);
}

/// A skew beyond the allowance that the probe sees: the attach is refused as
/// `ClockSkew` before anything is written.
fn f11_detected(cfg: Cfg, seed: u64) {
    use lunix_s3fault::ClockOffset;
    let mut w = World::new(&format!("x2-f11d-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let mag = Duration::from_millis(11_000 + (seed * 1_237) % 30_000);
    let a = w.attach(A, LeaseMode::Reclaim);
    w.write(&a, 4);
    w.wait_published(&a);
    let published = w.bucket_tip();
    let _ = w.volume_of(B);
    let off = if seed.is_multiple_of(2) {
        ClockOffset::Ahead(mag)
    } else {
        ClockOffset::Behind(mag)
    };
    w.host(B).set_clock_offset(Some(off));
    let writes = w.mutations_by(B);
    let (r, waited) = w.attach_now(B, LeaseMode::Normal);
    assert!(!waited);
    let e = r.err().expect("a skewed host is refused");
    assert_eq!(e.ctl().code, ErrorCode::ClockSkew, "{off:?}: {e:?}");
    assert_eq!(w.mutations_by(B), writes, "B wrote before the refusal");
    heal(&a, "F11 A");
    World::assert_device(&a, w.oracle.bytes(), "A is undisturbed");
    finish(&w, "F11 detected", &before, published);
}

/// A skew beyond twice the allowance that nothing detects (B's own clock is
/// wrong, the probe compares it with itself): B takes the lease while A, paused
/// with a commit PUT in flight, still believes it holds it. The lease only
/// costs liveness: the commit CAS still lets one writer through per slot.
fn f11_undetected(cfg: Cfg, seed: u64) {
    let mut w = World::new(&format!("x2-f11u-{seed}"), cfg.0, cfg.1, seed);
    let before = keys(&w);
    let skew = Duration::from_millis(25_000 + (seed * 1_913) % 20_000);
    w.skew(B, i64::try_from(skew.as_millis()).expect("ms"));
    let a = w.attach(A, LeaseMode::Reclaim);
    w.write(&a, 6);
    w.wait_published(&a);
    let kept = w.oracle.clone();
    let published = w.bucket_tip();
    // A pauses: its renewal and its next commit PUT are sent and never answered.
    w.host(A)
        .store()
        .script(OpKind::Put, "lease", Calls::Every, Fault::LandsLater);
    w.host(A)
        .store()
        .script(OpKind::Put, "commits/", Calls::Every, Fault::LandsLater);
    w.write(&a, 2);
    w.wait_held("A's commit PUT", |h| {
        h.kind == OpKind::Put && h.key.contains("commits/")
    });
    let deadline = w.lease_object().expect("A's lease").deadline.0;
    let vu = valid_until(&a);
    // Time passes until B's wall clock is past deadline + allowance while A's
    // own validity has not ended.
    let b_clock = w.clock_of(B);
    let target = deadline + ms(w.cfg.skew_allowance) + 1_000;
    pass_until(
        &w.clock,
        w.cfg.ttl * 2,
        "B's clock reaches the takeover",
        || b_clock.now().0 >= target,
    );
    // B steals the lease now, with the clock still, while A's own validity has
    // not ended on the shared clock (A may learn of the takeover from a read
    // before it: its fence is then early, not wrong).
    let b = w.attach(B, LeaseMode::Steal);
    assert!(
        w.clock.monotonic() < vu,
        "the skew was beyond twice the allowance: B must take the lease inside A's validity ({:?} < {vu:?})",
        w.clock.monotonic()
    );
    // A resumes: its commit is refused (B's EPOCH holds the slot), its renewal too.
    w.host(A).store().clear();
    assert!(w.host(A).store().release_all() >= 1);
    pass(&w.clock, w.cfg.renew * 2);
    assert!(
        matches!(fence_of(&a), FenceState::Fenced),
        "{:?}",
        fence_of(&a)
    );
    w.oracle = kept;
    World::assert_device(&b, w.oracle.bytes(), "B's data");
    fenced_silent(&w, "F11 undetected", A, b.epoch_slot.0);
    heal(&b, "F11 B");
    finish(&w, "F11 undetected", &before, published);
}

#[test]
fn f11_clock_skew() {
    let mut cell = Cell::new("F11");
    let seeds = seeds();
    for (cfg, seed) in &seeds {
        cell.iter(&tag(*cfg, *seed), || match seed % 3 {
            0 => f11_within(*cfg, *seed),
            1 => f11_detected(*cfg, *seed),
            _ => f11_undetected(*cfg, *seed),
        });
    }
    cell.finish(seeds.len() as u64);
}

// ------------------------------------------------- negative controls (4.1)

/// Runs `f`, which must fail, and returns the panic text.
fn must_fail(what: &str, f: impl FnOnce()) -> String {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(()) => panic!("{what}: the cell stayed green with a defect in the bucket"),
        Err(e) => e
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default(),
    }
}

/// A world with a published history, for the controls: the keys before the
/// damage, the published tip.
fn damaged_world(tag: &str) -> (World, BTreeSet<String>, u64) {
    let mut w = World::new(tag, CryptoMode::Integrity, CS_16K, 7);
    let a = w.attach(A, LeaseMode::Reclaim);
    w.write(&a, 8);
    w.wait_published(&a);
    let body = w.detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    let before = keys(&w);
    let published = w.bucket_tip();
    // Positive control: the undamaged bucket is clean.
    inv::require(
        "an undamaged bucket",
        violations(&w, "control", &before, published, &[]),
    );
    (w, before, published)
}

const CS_16K: u32 = 16 << 10;

/// A deliberately lost commit (the published tip removed behind the log's
/// back) turns the cell red.
#[test]
fn control_a_lost_commit_turns_the_cell_red() {
    let (w, before, published) = damaged_world("x2-n1");
    let snap = Snap::of(w.two.bucket());
    let key = snap
        .objects
        .keys()
        .find(|k| {
            k.ends_with(&lunix_format::paths::commit(lunix_format::CommitSeq(
                published,
            )))
        })
        .cloned()
        .expect("the tip commit");
    w.raw_delete(&key);
    let bad = violations(&w, "lost commit", &before, published, &[]);
    assert!(
        bad.iter().any(|m| m.contains("below the published tip")),
        "{bad:?}"
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("no applied DELETE of it is in the log")),
        "{bad:?}"
    );
    let text = must_fail("lost commit", || {
        finish(&w, "lost commit", &before, published)
    });
    assert!(text.contains("lost commit"), "{text}");
}

/// A deliberately early steal turns F3 red: B takes the lease at once, not at
/// deadline + allowance on its own clock.
#[test]
fn control_an_early_steal_turns_f3_red() {
    let text = must_fail("early steal", || f3(CONFIGS[1], 0, true));
    assert!(text.contains("an early takeover"), "{text}");
}

/// A DELETE whose record is dropped from the log turns the cell red, and so
/// does the object it removed (named by the chain): the log accounts for every
/// removal, `fsck` for every named object.
#[test]
fn control_a_dropped_delete_record_turns_the_cell_red() {
    let (w, before, published) = damaged_world("x2-n3");
    let snap = Snap::of(w.two.bucket());
    let key = snap
        .objects
        .keys()
        .find(|k| lunixd::testsupport::KeyKind::of(k) == lunixd::testsupport::KeyKind::Segments)
        .cloned()
        .expect("a segment");
    let rel = key.rsplit('/').take(2).collect::<Vec<_>>();
    let rel = format!("{}/{}", rel[1], rel[0]);
    let be = w.observer();
    let fence = lunix_iface::gc::DeleteFence {
        epoch: lunix_format::Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    let out = be
        .delete(&be.volume_key(&rel).expect("a key"), &fence)
        .expect("the delete");
    assert!(matches!(out, lunix_s3::DeleteOutcome::Deleted), "{out:?}");
    // The record is in the log: accounted. Dropped: not.
    let mut now = Snap::of(w.two.bucket());
    assert!(
        inv::removals_accounted(&before, &now).is_empty(),
        "a logged DELETE is accounted"
    );
    now.ops
        .retain(|r| !(matches!(r.kind, OpKind::Delete | OpKind::DeleteBatch) && r.applied));
    let bad = inv::removals_accounted(&before, &now);
    assert!(bad.iter().any(|m| m.contains(&rel)), "{bad:?}");
    // And the chain still names the object: `fsck` reports it missing.
    let fsck = inv::fsck(&w, w.two.bucket());
    assert!(
        fsck.iter().any(|m| m.contains("bucket_missing_object")),
        "{fsck:?}"
    );
    let _ = must_fail("dropped delete", || {
        finish(&w, "dropped delete", &before, published)
    });
}

/// A tampered log: a slot written twice, a slot with no record.
#[test]
fn control_the_one_writer_per_slot_check_sees_a_tampered_log() {
    let (w, _before, _published) = damaged_world("x2-n6");
    let snap = Snap::of(w.two.bucket());
    assert!(inv::chain(&snap, &w.meta).is_empty());
    let mut twice = Snap::of(w.two.bucket());
    let dup = twice
        .ops
        .iter()
        .find(|r| r.kind == OpKind::Put && r.applied && r.key.contains("commits/"))
        .cloned()
        .expect("a commit PUT");
    twice.ops.push(lunix_s3fault::OpRecord {
        applied_seq: dup.applied_seq.map(|n| n + 1_000_000),
        ..dup.clone()
    });
    let bad = inv::chain(&twice, &w.meta);
    assert!(bad.iter().any(|m| m.contains("written 2 times")), "{bad:?}");
    let mut none = Snap::of(w.two.bucket());
    none.ops.retain(|r| r.key != dup.key);
    let bad = inv::chain(&none, &w.meta);
    assert!(
        bad.iter()
            .any(|m| m.contains("no applied PUT of it is in the log")),
        "{bad:?}"
    );
    // Two commits swapped: the chain does not verify.
    let mut swapped = Snap::of(w.two.bucket());
    let ks: Vec<String> = swapped
        .objects
        .keys()
        .filter(|k| lunixd::testsupport::KeyKind::of(k) == lunixd::testsupport::KeyKind::Commits)
        .take(2)
        .cloned()
        .collect();
    let x = swapped.objects.remove(&ks[0]).expect("first");
    let y = swapped.objects.remove(&ks[1]).expect("second");
    swapped.objects.insert(ks[0].clone(), y);
    swapped.objects.insert(ks[1].clone(), x);
    assert!(!inv::chain(&swapped, &w.meta).is_empty());
}

/// A zombie's commit after the successor's EPOCH is seen; before it, not.
#[test]
fn control_a_zombie_commit_past_its_fence_is_seen() {
    let (w, _before, _published) = damaged_world("x2-n5");
    let ops = w.two.bucket().ops();
    let last = ops
        .iter()
        .filter(|r| r.handle.as_ref() == A.name() && r.kind == OpKind::Put && r.applied)
        .filter(|r| r.key.contains("commits/"))
        .filter_map(|r| r.applied_seq)
        .max()
        .expect("a commit of A's");
    assert!(
        inv::zombie_silent(&ops, A, last).is_empty(),
        "a fence at A's last commit sees nothing past it"
    );
    let bad = inv::zombie_silent(&ops, A, 0);
    assert!(
        !bad.is_empty(),
        "A's commits are past a fence at position 0"
    );
    assert!(!inv::zombie_mutation_free(&ops, A, 0).is_empty());
}

/// A standing lost-list marker is a silent heal.
#[test]
fn control_a_lost_marker_is_a_silent_heal() {
    let w = World::new("x2-n4", CryptoMode::Integrity, CS_16K, 3);
    let a = w.attach(A, LeaseMode::Reclaim);
    heal(&a, "a clean tenure");
    let marker = a.stack.voldir.join("state/gc/lost");
    std::fs::create_dir_all(marker.parent().expect("parent")).expect("state/gc");
    std::fs::write(&marker, b"").expect("the marker");
    let bad = inv::no_silent_heal(&a, "marker");
    assert!(bad.iter().any(|m| m.contains("state/gc/lost")), "{bad:?}");
    std::fs::remove_file(&marker).expect("remove");
    assert!(inv::no_silent_heal(&a, "marker").is_empty());
}
