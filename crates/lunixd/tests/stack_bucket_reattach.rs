//! M17 A2c (review S2): a lost-list tenure that wrote data is attached again
//! with the marker standing, under each `LeaseMode`.
//!
//! The marker stands after a `NotDurable` detach (the lease is not released)
//! and after a kill (the stack is dropped with no detach, an approximation of
//! `SIGKILL`: the lease, the marker and the files stay as they were). The
//! engine refuses an open whose lease epoch is not strictly above every id
//! epoch the directory holds (R2 i), so a mode that reused the epoch of the
//! tenure that wrote would be a permanent attach refusal. Each mode must take
//! a higher epoch, keep the marker, and raise the dedup floor to it.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_bucket_reattach
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_iface::index::ChunkIndex;
use lunix_sync::backendadd::AddConfig;
use lunix_sync::publish::FsLocalObjects;
use lunixd::stack::{AddRequest, BackendAttached, LeaseMode, StackLiveSet, VolumeStack};
use lunixd::testsupport::{
    close, AssumeAuthority, Driver, HostBucket, HostId, Scratch, TestBucket, TestVolume,
    VolumeBuilder,
};
use wire_k::{attach_tuned, Oracle, URL};

/// The detach of `wire_k`, after the driver armed the half: a detach before
/// that leaves the lease to expire (C1).
fn detach_release(a: lunixd::stack::BackendAttached) -> lunix_iface::ctl::DetachBody {
    lunixd::testsupport::wait_driver_armed(&a);
    wire_k::detach_release(a)
}

const SIZE: u64 = 4 << 20;
const CS: u32 = 16 << 10;

struct W {
    _scratch: Scratch,
    _bucket: TestBucket,
    host: HostBucket,
    clock: Arc<dyn Clock>,
    tv: TestVolume,
    oracle: Oracle,
}

fn write_some(stack: &VolumeStack, oracle: &mut Oracle, n: usize) {
    let mut d = Driver::new(stack).expect("driver");
    for _ in 0..n {
        oracle.write(&mut d, false);
    }
    let st = d.flush(0);
    assert!(st.is_ok(), "flush: {st:?}");
}

fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !done() {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "timed out after {secs} s: {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A volume with a backend whose first tenure was clean.
fn world(tag: &str, seed: u64) -> W {
    let scratch = Scratch::new(tag);
    let bucket = TestBucket::new();
    let host = bucket.host(HostId(0)).with_config(|c| {
        c.call_cap = Duration::from_secs(1);
        c.min_rate = 1 << 40;
    });
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let tv = VolumeBuilder::new(scratch.path().join("a"))
        .mode(CryptoMode::Integrity)
        .chunk_size(CS)
        .size_bytes(SIZE)
        .small_journal(4)
        .create()
        .expect("the local volume");
    let stack = tv
        .open_with(|p| p.clock = Some(Arc::clone(&clock)))
        .expect("open");
    let mut oracle = Oracle::new(SIZE, CS, seed);
    write_some(&stack, &mut oracle, 40);
    stack.engine.commit_now(true).expect("a cut before the add");
    let lease = host
        .lease_deps(
            "main",
            URL,
            &tv.uuid,
            stack.crypto.meta().clone(),
            Arc::clone(&clock),
        )
        .expect("lease deps");
    let req = AddRequest::new(
        AddConfig::new("main", URL, 1 << 20),
        lease,
        Arc::new(AssumeAuthority),
        Arc::new(StackLiveSet::new(&stack)),
        Arc::new(FsLocalObjects::new(&stack.voldir)),
    );
    stack.run_add(req).expect("the add");
    close(stack).expect("the local detach");
    let a = attach_tuned(&tv, &tv, &host, &clock, LeaseMode::Reclaim, |_| {});
    let body = detach_release(a);
    assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
    W {
        _scratch: scratch,
        _bucket: bucket,
        host,
        clock,
        tv,
        oracle,
    }
}

impl W {
    fn marker(&self) -> bool {
        self.tv.voldir.join("state/gc/lost").exists()
    }

    /// An attach with no driver (so the clearing pass never runs and the
    /// marker keeps standing), in `mode`.
    fn attach(&self, mode: LeaseMode) -> BackendAttached {
        attach_tuned(&self.tv, &self.tv, &self.host, &self.clock, mode, |r| {
            r.gc.grace = Duration::from_secs(15);
            r.half_hooks.disabled = true;
            // A `Normal` attach waits for the lease of the tenure that was
            // not released to expire.
            r.wait = Some(Duration::from_secs(120));
        })
    }

    /// A tenure of a volume whose list is lost: data is written and cut, so
    /// the directory holds ids of its epoch. Returns the stack and the epoch.
    fn lost_tenure_that_wrote(&mut self) -> BackendAttached {
        std::fs::write(self.tv.voldir.join("state/gc/condemned"), b"not a list")
            .expect("damage the list");
        let a = self.attach(LeaseMode::Reclaim);
        assert!(self.marker(), "the marker stands at the attach");
        write_some(&a.stack, &mut self.oracle, 20);
        a.stack.engine.commit_now(true).expect("a cut");
        let tip = a.stack.engine.tip().0;
        wait_for("the cut is published", 60, || {
            a.stack.engine.async_status().authority_tip == Some(tip)
        });
        a
    }

    /// The reattach under `mode` of a tenure of epoch `epoch` that wrote.
    fn reattach_and_check(&self, mode: LeaseMode, epoch: u64) {
        let b = self.attach(mode);
        assert!(
            b.lease_epoch > epoch,
            "{mode:?}: the epoch rose from {epoch} to {}",
            b.lease_epoch
        );
        assert!(self.marker(), "{mode:?}: the marker stands");
        assert_eq!(
            b.stack.index.dedup_floor_epoch(),
            b.lease_epoch,
            "{mode:?}: the floor is this tenure's epoch"
        );
        match detach_release(b) {
            DetachBody::NotDurable {
                list_lost: true, ..
            } => {}
            other => panic!("{mode:?}: the marker stands, so not clean: {other:?}"),
        }
    }
}

fn after_not_durable(mode: LeaseMode, seed: u64) {
    let mut w = world("a2c-reattach-nd", seed);
    let a = w.lost_tenure_that_wrote();
    let epoch = a.lease_epoch;
    match detach_release(a) {
        DetachBody::NotDurable {
            list_lost: true, ..
        } => {}
        other => panic!("the marker stands: {other:?}"),
    }
    w.reattach_and_check(mode, epoch);
}

fn after_kill(mode: LeaseMode, seed: u64) {
    let mut w = world("a2c-reattach-kill", seed);
    let a = w.lost_tenure_that_wrote();
    let epoch = a.lease_epoch;
    // No detach: the stack is dropped as a kill leaves it (approximation:
    // the engine's drop runs, nothing is released).
    drop(a);
    w.reattach_and_check(mode, epoch);
}

#[test]
fn reclaim_after_a_not_durable_detach_takes_a_higher_epoch() {
    after_not_durable(LeaseMode::Reclaim, 0xc01);
}

#[test]
fn steal_after_a_not_durable_detach_takes_a_higher_epoch() {
    after_not_durable(LeaseMode::Steal, 0xc02);
}

#[test]
fn normal_after_a_not_durable_detach_takes_a_higher_epoch() {
    after_not_durable(LeaseMode::Normal, 0xc03);
}

#[test]
fn reclaim_after_a_kill_takes_a_higher_epoch() {
    after_kill(LeaseMode::Reclaim, 0xc04);
}

#[test]
fn steal_after_a_kill_takes_a_higher_epoch() {
    after_kill(LeaseMode::Steal, 0xc05);
}

#[test]
fn normal_after_a_kill_takes_a_higher_epoch() {
    after_kill(LeaseMode::Normal, 0xc06);
}
