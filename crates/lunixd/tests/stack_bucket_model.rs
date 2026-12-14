//! M16 run K, `stack_bucket_model` (design section 9): the lunixd stack
//! variant of the M8 async model test (`lunix-engine/tests/async_model.rs`).
//! The same op mix (writes of whole chunks and of blocks, FUA writes, discards,
//! flushes, cuts, publish steps, bucket partitions on and off, crashes with a
//! restart) is driven through the volume that `stack::attach_backend`
//! attached, over the fault-store bucket with latency injected into the PUTs,
//! against a flat device oracle.
//!
//! * After every restart (a flush, a crash that damages the journal and the
//!   unsynced files, the daemon's attach with `--reclaim`) the device is the
//!   oracle.
//! * At the end of a case, with everything cut: `detach --release` publishes
//!   and releases, the volume attaches again on its host and is the oracle,
//!   and a second host imports it from the bucket alone, attaches and reads the
//!   oracle.
//!
//! `LUNIX_BUCKET_MODEL_CASES` sets the cases per (crypto mode, chunk size) cell
//! (default 4). Every failure message carries the case's seed.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test stack_bucket_model
//! ```

#![cfg(feature = "testsupport")]

mod wire_k;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::DetachBody;
use lunix_iface::store::CommitStore;
use lunix_s3fault::{Calls, Fault, Latency, Outcome, Select};
use lunixd::stack::{backend_status, BackendAttached, LeaseMode};
use lunixd::testsupport::{
    BackendOpts, Driver, HostBucket, HostId, Scratch, TestBucket, TestRng, TestVolume,
    VolumeBuilder,
};
use wire_k::{attach_tuned, detach_release, import, wait_index_complete, Oracle};

const SIZE: u64 = 4 << 20;
const DEFAULT_CASES: u64 = 4;

/// Every family of keys the volume keeps in the bucket (`lunix_format::paths`
/// remote names), the lease apart. A partition faults them all; `finish`
/// checks that the run touched no key outside this list and the lease, so a
/// new family cannot slip out of the partition unnoticed (Fable kfix SHOULD 7).
const FAMILIES: [&str; 14] = [
    "/volume",
    "/head",
    "/commits",
    "/segments",
    "/map",
    "/index",
    "/heat",
    "/dicts",
    "/snapshots",
    "/readers",
    "/holds",
    "/gc",
    "/families",
    "/sync",
];

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// One tenure of the volume on its host: the driver is declared first, so it
/// drops before the stack.
struct Live {
    d: Driver,
    a: BackendAttached,
}

struct Model {
    tag: String,
    tv: TestVolume,
    host: HostBucket,
    other: HostBucket,
    clock: Arc<dyn Clock>,
    scratch: Scratch,
    live: Option<Live>,
    oracle: Oracle,
    rng: TestRng,
    partitioned: bool,
    restarts: u64,
    partitions: u64,
    /// Calls the partitions answered with a 503, all partitions added.
    faulted: u64,
    /// Where the log of the bucket stood when the open partition began.
    partition_mark: usize,
    bucket: TestBucket,
}

impl Model {
    fn new(mode: CryptoMode, cs: u32, seed: u64) -> Self {
        let scratch = Scratch::new("k-model");
        let bucket = TestBucket::new();
        let capped = |h: HostId| {
            bucket
                .host(h)
                .with_config(|c| c.call_cap = Duration::from_secs(1))
        };
        let (host, other) = (capped(HostId(0)), capped(HostId(1)));
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let origin = VolumeBuilder::new(scratch.path().join("a"))
            .mode(mode)
            .chunk_size(cs)
            .size_bytes(SIZE)
            .queues(2)
            .small_journal(4)
            .with_backend(
                &bucket,
                HostId(0),
                BackendOpts {
                    ack_plain: mode == CryptoMode::Plain,
                    ..BackendOpts::default()
                },
            )
            .expect("the volume with its backend");
        let tv = origin.tv;
        lunixd::testsupport::close(origin.stack).expect("the local detach");
        let mut m = Self {
            tag: format!("{mode:?} chunk {cs} seed {seed:#x}"),
            tv,
            host,
            other,
            clock,
            scratch,
            live: None,
            oracle: Oracle::new(SIZE, cs, seed),
            rng: TestRng::new(seed ^ 0x9e37_79b9),
            partitioned: false,
            restarts: 0,
            partitions: 0,
            faulted: 0,
            partition_mark: 0,
            bucket,
        };
        m.inject_delay();
        m.live = Some(m.attach(LeaseMode::Reclaim));
        m
    }

    /// The injected latency of the PUTs: mostly fast, some slow.
    fn inject_delay(&self) {
        self.host.store().script(
            Select::AnyPut,
            "",
            Calls::Every,
            Fault::Latency(Latency::Mixture {
                fast: Duration::from_millis(1),
                slow: Duration::from_millis(25),
                slow_per_mille: 100,
            }),
        );
    }

    fn attach(&self, mode: LeaseMode) -> Live {
        let a = attach_tuned(&self.tv, &self.tv, &self.host, &self.clock, mode, |r| {
            // Room for the writes of a partition.
            r.probe.json.commit.unsynced_max = 64 << 20;
        });
        let d = Driver::new(&a.stack).expect("driver");
        Live { d, a }
    }

    fn live(&mut self) -> &mut Live {
        self.live.as_mut().expect("a running attach")
    }

    /// Splits the model so that the oracle and the driver can be borrowed
    /// together.
    fn io(&mut self) -> (&mut Oracle, &mut Driver) {
        let live = self.live.as_mut().expect("a running attach");
        (&mut self.oracle, &mut live.d)
    }

    fn wait_published(&mut self) {
        let t0 = Instant::now();
        let tag = self.tag.clone();
        loop {
            let a = &self.live().a;
            let st = backend_status(&a.stack).expect("a backend volume");
            // The newest commit the local store holds (the engine's own tip is
            // the newest FULL, which a restart with only a journal tail lacks).
            let local = a
                .stack
                .store
                .tip()
                .expect("the local tip")
                .map_or(0, |s| s.0);
            if st.authority_tip >= local {
                return;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(20),
                "{tag}: the cut was not published: local tip {local}, status {st:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn partition(&mut self, on: bool) {
        if on && !self.partitioned {
            self.partitions += 1;
            self.partition_mark = self.bucket.bucket().ops().len();
            // Every family of data the volume keeps, but not the lease: a
            // slow runner would otherwise fence the model, and the seed would
            // not reproduce the run (Fable kfix NIT).
            for family in FAMILIES {
                self.host
                    .store()
                    .script(Select::Any, family, Calls::Every, Fault::Status(503));
            }
        } else if !on && self.partitioned {
            let hit = self.bucket.bucket().ops()[self.partition_mark..]
                .iter()
                .filter(|o| o.outcome == Outcome::Status(503))
                .count();
            // Summed over the run and asserted there: a partition may end
            // before any call reached it, but a pattern that matches no key
            // would leave every partition empty.
            self.faulted += u64::try_from(hit).expect("a count");
            self.host.store().clear();
            self.inject_delay();
        }
        self.partitioned = on;
    }

    /// Every key the run touched is in a known family or is the lease.
    fn assert_families_known(&self) {
        for o in self.bucket.bucket().ops() {
            if o.key.is_empty() || o.key.ends_with("/lease") {
                continue;
            }
            assert!(
                FAMILIES.iter().any(|f| o.key.contains(f)),
                "{}: key {:?} is in no known family: add it to FAMILIES so a partition faults it",
                self.tag,
                o.key
            );
        }
    }

    fn assert_device(&mut self, what: &str) {
        let tag = format!("{}: {what}", self.tag);
        let (o, d) = self.io();
        o.assert_device(d, &tag);
    }

    /// Flush, crash with damage, attach again with `--reclaim`: the device is
    /// the oracle.
    fn crash(&mut self, seed: u64) {
        self.partition(false);
        let st = self.live().d.flush(0);
        assert!(st.is_ok(), "{}: flush failed: {st:?}", self.tag);
        let Live { d, a } = self.live.take().expect("live");
        let stack = a.stack;
        // The attach's other holders (the half, the publisher) go with it.
        self.tv.crash_driven(d, stack, seed);
        self.restarts += 1;
        self.live = Some(self.attach(LeaseMode::Reclaim));
        self.assert_device("the device after a restart");
    }

    fn step(&mut self, seed: u64) {
        let k = self.rng.below(20);
        let t0 = Instant::now();
        self.op(k, seed);
        if std::env::var_os("LUNIX_BUCKET_MODEL_TRACE").is_some() {
            eprintln!("{}: op {k} took {:?}", self.tag, t0.elapsed());
        }
    }

    fn op(&mut self, k: u64, seed: u64) {
        match k {
            0..=7 => {
                let fua = self.rng.below(7) == 0;
                let (o, d) = self.io();
                o.write(d, fua);
            }
            8 => {
                let (o, d) = self.io();
                o.discard(d);
            }
            9 | 10 => {
                let st = self.live().d.flush(0);
                assert!(st.is_ok(), "{}: flush", self.tag);
            }
            11..=13 => {
                self.live().a.stack.engine.commit_now(true).expect("a cut");
            }
            14..=16 => {
                if !self.partitioned {
                    self.wait_published();
                }
            }
            17 | 18 => {
                let on = self.rng.below(2) == 0;
                self.partition(on);
            }
            _ => self.crash(seed),
        }
    }

    fn finish(&mut self) {
        self.partition(false);
        let st = self.live().d.flush(0);
        assert!(st.is_ok(), "{}: flush", self.tag);
        self.live().a.stack.engine.commit_now(true).expect("a cut");
        self.wait_published();
        self.assert_families_known();
        self.assert_device("the device before the detach");
        // `detach --release`, then the volume attaches again on its host.
        let Live { d, a } = self.live.take().expect("live");
        drop(d);
        let body = detach_release(a);
        assert!(
            matches!(body, DetachBody::Released { .. }),
            "{}: the detach published everything and released: {body:?}",
            self.tag
        );
        self.live = Some(self.attach(LeaseMode::Normal));
        self.assert_device("the device after detach and attach");
        let Live { d, a } = self.live.take().expect("live");
        drop(d);
        let body = detach_release(a);
        assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
        // A second host holds nothing and reads the oracle from the bucket.
        let imported = import(&self.tv, &self.other, &self.scratch.path().join("b"));
        let b = attach_tuned(
            &self.tv,
            &imported,
            &self.other,
            &self.clock,
            LeaseMode::Normal,
            |_| {},
        );
        wait_index_complete(&b);
        let mut d = Driver::new(&b.stack).expect("driver");
        self.oracle
            .assert_device(&mut d, &format!("{}: the second host", self.tag));
        drop(d);
        let body = detach_release(b);
        assert!(matches!(body, DetachBody::Released { .. }), "{body:?}");
        // The detach and the second attach touched keys too.
        self.assert_families_known();
    }
}

fn run_model(mode: CryptoMode, cs: u32) {
    let cases = env_or("LUNIX_BUCKET_MODEL_CASES", DEFAULT_CASES);
    let (mut restarts, mut partitions, mut faulted) = (0, 0, 0);
    for case in 0..cases {
        let seed = 0x00b0_c4e7 ^ (case << 8) ^ u64::from(cs) ^ ((mode as u64) << 40);
        let mut m = Model::new(mode, cs, seed);
        let ops = 14 + (seed % 14);
        for i in 0..ops {
            // Every case reaches the partition and the restart arm, whatever
            // the dice say.
            if i == ops / 3 {
                m.partition(true);
            } else if i == ops / 2 {
                m.crash(seed);
            }
            m.step(seed ^ i);
        }
        m.finish();
        restarts += m.restarts;
        partitions += m.partitions;
        faulted += m.faulted;
    }
    assert!(
        restarts > 0 && partitions > 0 && faulted > 0,
        "{mode:?} chunk {cs}: the cases reached no restart ({restarts}) or no partition \
         ({partitions}): the model does not exercise its arms"
    );
}

#[test]
fn stack_bucket_model_plain_16k() {
    run_model(CryptoMode::Plain, 16 << 10);
}

#[test]
fn stack_bucket_model_plain_64k() {
    run_model(CryptoMode::Plain, 64 << 10);
}

#[test]
fn stack_bucket_model_integrity_16k() {
    run_model(CryptoMode::Integrity, 16 << 10);
}

#[test]
fn stack_bucket_model_integrity_64k() {
    run_model(CryptoMode::Integrity, 64 << 10);
}

#[test]
fn stack_bucket_model_encrypted_16k() {
    run_model(CryptoMode::Encrypted, 16 << 10);
}

#[test]
fn stack_bucket_model_encrypted_64k() {
    run_model(CryptoMode::Encrypted, 64 << 10);
}
