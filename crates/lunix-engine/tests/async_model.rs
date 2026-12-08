//! Plan 02 M8 gate, `stack_model_async`: random sequences of {write, discard,
//! flush, cut, publish step, partition on/off, crash and restart at a higher
//! epoch} against the flat device oracle, on the real stack (the engine, a real
//! lease, a real `Publisher`, the fault store; `async_common::stack`).
//!
//! The invariant is the plan's: the chain the bucket holds, imported (verified
//! through M5's `verify`, every object downloaded, a fresh engine opened on it),
//! is the oracle as of some cut `c` with `last_published <= c <= last_cut`, after
//! every publish step, after every restart and at the end. The probes, at every
//! quiescent point:
//!
//! * the rollback floor is at or below the authority tip (S-11: scoped to after
//!   `begin`, which `Live` is);
//! * `unsynced == T - covered(published)` (the publisher's figure against the
//!   engine's admitted bytes, exactly);
//! * `T - covered(local tip) == ` the space gate's `JournalReserved`, read from
//!   its ledger (M-4);
//! * the unpublished pins are exactly the FULLs above the authority tip.
//!
//! `LUNIX_ASYNC_CASES` sets the cases per (crypto mode, chunk size) cell
//! (default 300: 1800 cases over the 3 modes x 2 chunk sizes, twice the 900 of the gate).
//! Every failure message carries the case's seed.

mod async_common;
#[path = "../../lunix-sync/tests/chain_common.rs"]
mod chain_common;
mod common;
#[path = "../../lunix-sync/tests/lease_common/mod.rs"]
mod lease_common;
#[path = "async_common/stack.rs"]
mod stack;

use std::collections::BTreeMap;

use common::*;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::block::IoOp;
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_testkit::JournalMode;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use stack::*;

const CHUNKS: u64 = 8;

/// Cases per (crypto mode, chunk size) cell: the plan's 300 x 2 chunk sizes x
/// 3 modes, 1800 in all.
const DEFAULT_CASES: usize = 300;

fn env_or(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn fail(msg: String) -> TestCaseError {
    TestCaseError::fail(msg)
}

type Raw = (u8, u8, u8, u8);

struct Model {
    tag: String,
    st: Stack,
    live: Option<Live>,
    cs: u32,
    oracle: Vec<u8>,
    /// The oracle at every FULL's cut, by slot (genesis: zeros).
    snaps: BTreeMap<u64, Vec<u8>>,
    partitioned: bool,
    last_cut: u64,
    last_published: u64,
    n: u64,
    restarts: u64,
    /// Restarts that found unpublished local FULLs (a backlog to publish).
    backlogs: u64,
    /// Partitions that really began (review S9: `partition(false)` while
    /// connected is a no-op and does not count).
    partitions: u64,
}

impl Model {
    fn new(mode: CryptoMode, cs: u32, seed: u64) -> Self {
        let mut st = Stack::new(mode, cs, CHUNKS, 2, JournalMode::Mixed(seed));
        let live = st.attach();
        let size = (CHUNKS * u64::from(cs)) as usize;
        let mut m = Self {
            tag: format!("{mode:?} chunk {cs} seed {seed}"),
            st,
            live: Some(live),
            cs,
            oracle: vec![0; size],
            snaps: BTreeMap::new(),
            partitioned: false,
            last_cut: 0,
            last_published: 0,
            n: 0,
            restarts: 0,
            backlogs: 0,
            partitions: 0,
        };
        m.snaps.insert(0, m.oracle.clone());
        let epoch = m.live().claimed_epoch;
        let clock = m.st.v.clock.clone();
        m.live().wait_published(&clock, epoch);
        m
    }

    fn live(&mut self) -> &mut Live {
        self.live.as_mut().expect("a running attach")
    }

    fn clock(&self) -> std::sync::Arc<lunix_iface::clock::ManualClock> {
        self.st.v.clock.clone()
    }

    fn put(&mut self, chunk: u64, whole: bool, fua: bool) {
        self.n += 1;
        let cs = u64::from(self.cs);
        let (off, len) = if whole {
            (chunk * cs, cs as usize)
        } else {
            (chunk * cs + 4096, 4096)
        };
        let data = pattern(self.n, len);
        let q = (chunk % 2) as usize;
        let st = self.live().r.write(q, off, &data, fua);
        assert!(st.is_ok(), "{}: write failed: {st:?}", self.tag);
        self.oracle[off as usize..off as usize + len].copy_from_slice(&data);
    }

    fn discard(&mut self, chunk: u64) {
        let cs = u64::from(self.cs);
        let len = self.cs;
        let st = self.live().r.hole(0, IoOp::Discard, chunk * cs, len);
        assert!(st.is_ok(), "{}: discard failed: {st:?}", self.tag);
        let at = (chunk * cs) as usize;
        self.oracle[at..at + self.cs as usize].fill(0);
    }

    fn cut(&mut self) {
        let seq = self.live().cut();
        self.last_cut = seq.0;
        self.snaps.insert(seq.0, self.oracle.clone());
    }

    /// The publish step: with the bucket reachable, wait until the newest cut
    /// is published; then the probes and the chain check.
    fn pump(&mut self) -> Result<(), TestCaseError> {
        if self.partitioned {
            return Ok(());
        }
        let clock = self.clock();
        let last = CommitSeq(self.last_cut);
        if self.last_cut > 0 {
            self.live().wait_published(&clock, last);
            self.last_published = self.last_cut;
        }
        self.probes()?;
        self.check_chain()
    }

    fn partition(&mut self, on: bool) {
        if on && !self.partitioned {
            self.partitions += 1;
            self.live().partition();
        } else if !on && self.partitioned {
            self.live().heal();
        }
        self.partitioned = on;
    }

    /// Flush, crash, restart at a higher epoch: the backlog is published at
    /// the attach; the device is the oracle again.
    fn crash(&mut self, seed: u64) -> Result<(), TestCaseError> {
        self.partition(false);
        let backlog = self.last_cut > self.last_published;
        let st = self.live().r.flush(0);
        assert!(st.is_ok(), "{}: flush failed", self.tag);
        let live = self.live.take().expect("live");
        self.st.crash(live, seed);
        self.live = Some(self.st.attach());
        self.restarts += 1;
        self.backlogs += u64::from(backlog);
        let clock = self.clock();
        let epoch = self.live().claimed_epoch;
        self.live().wait_published(&clock, epoch);
        // The backlog is on the bucket.
        self.last_published = self.last_cut;
        let dev = self.live().r.read_all();
        if dev != self.oracle {
            return Err(fail(format!(
                "{}: the device after a restart differs from the oracle",
                self.tag
            )));
        }
        self.probes()?;
        self.check_chain()
    }

    fn probes(&mut self) -> Result<(), TestCaseError> {
        let tag = self.tag.clone();
        let live = self.live();
        let tip = live.published();
        // S-11: after `begin` the authority has a tip; the floor never above it.
        let auth_tip = lunix_iface::sync::AuthorityState::authority_tip(&live.auth);
        if let Some(f) = live.floor() {
            if Some(f.max_commit_seq) > auth_tip {
                return Err(fail(format!(
                    "{tag}: the floor {} is above the authority tip {auth_tip:?}",
                    f.max_commit_seq.0
                )));
            }
        }
        let told: Vec<(CommitSeq, u64)> = lock(&live.told.told)
            .iter()
            .map(|(s, b, _)| (*s, *b))
            .collect();
        let covered_at = |tip: Option<CommitSeq>| {
            told.iter()
                .filter(|(s, _)| Some(*s) <= tip)
                .max_by_key(|(s, _)| *s)
                .map_or(0, |(_, b)| *b)
        };
        let admitted = live.r.engine.admitted_bytes();
        let unsynced = live.publisher.status().unsynced;
        // The figure is exactly `T - covered(published)`: P5 takes the edge of
        // the commit it confirmed at P5 time (review S-7), so a scan that read
        // a FULL before the observer was told of it cannot leave it high.
        let exact = admitted - covered_at(tip);
        if unsynced != exact {
            return Err(fail(format!(
                "{tag}: unsynced {unsynced} is not T {admitted} - covered(published) {}",
                covered_at(tip)
            )));
        }
        let local_tip = told.iter().map(|(s, _)| *s).max();
        let held = admitted - covered_at(local_tip);
        // The gate's ledger, read inside its own mutex (review M3): what the
        // space gate holds for the journal, not the engine's own counter.
        let ledger = live.r.space.snapshot().by_kind[SpaceKind::JournalReserved.index()];
        if held != ledger {
            return Err(fail(format!(
                "{tag}: T - covered(local tip) = {held} != ledger JournalReserved {ledger}"
            )));
        }
        let want: std::collections::BTreeSet<CommitSeq> = told
            .iter()
            .map(|(s, _)| *s)
            .filter(|s| Some(*s) > tip)
            .collect();
        if live.unpublished_pins() != want {
            return Err(fail(format!(
                "{tag}: pins {:?} != the unpublished FULLs {want:?}",
                live.unpublished_pins()
            )));
        }
        Ok(())
    }

    /// The plan's invariant on what the bucket holds now.
    fn check_chain(&mut self) -> Result<(), TestCaseError> {
        let imp = self.st.import();
        let full = imp.newest_full.common.commit_seq.0;
        let Some(snap) = self.snaps.get(&full) else {
            return Err(fail(format!(
                "{}: the bucket's newest FULL {full} is not a cut of this run",
                self.tag
            )));
        };
        if full < self.last_published || full > self.last_cut.max(self.last_published) {
            return Err(fail(format!(
                "{}: the bucket's newest FULL {full} is outside [{}, {}]",
                self.tag, self.last_published, self.last_cut
            )));
        }
        let mut r = imp
            .v
            .open()
            .map_err(|e| fail(format!("{}: the import does not open: {}", self.tag, e.0)))?;
        if r.read_all() != *snap {
            return Err(fail(format!(
                "{}: the imported chain (FULL {full}) differs from the oracle at that cut",
                self.tag
            )));
        }
        Ok(())
    }

    fn step(&mut self, (k, a, b, seed): Raw) -> Result<(), TestCaseError> {
        let chunk = u64::from(a) % CHUNKS;
        match k % 20 {
            0..=7 => self.put(chunk, b % 2 == 0, b % 7 == 0),
            8 => self.discard(chunk),
            9 | 10 => {
                let st = self.live().r.flush((chunk % 2) as usize);
                assert!(st.is_ok(), "{}: flush", self.tag);
            }
            11..=13 => self.cut(),
            14..=16 => self.pump()?,
            17 | 18 => self.partition(b % 2 == 0),
            _ => self.crash(u64::from(seed))?,
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), TestCaseError> {
        self.partition(false);
        // Everything acknowledged is in a published cut.
        self.cut();
        self.pump()?;
        let imp = self.st.import();
        let mut r = imp.v.open().map_err(|e| {
            fail(format!(
                "{}: the final import does not open: {}",
                self.tag, e.0
            ))
        })?;
        if r.read_all() != self.oracle {
            return Err(fail(format!(
                "{}: the final bucket chain differs from the oracle",
                self.tag
            )));
        }
        let live = self.live.take().expect("live");
        self.st.crash(live, 9);
        Ok(())
    }
}

fn run_model(mode: CryptoMode, cs: u32) {
    let cases = env_or("LUNIX_ASYNC_CASES", DEFAULT_CASES);
    let mut runner = TestRunner::new(Config {
        cases: u32::try_from(cases).expect("cases"),
        failure_persistence: None,
        max_shrink_iters: 32,
        ..Config::default()
    });
    let strat = (
        any::<u64>(),
        proptest::collection::vec((any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()), 8..28),
    );
    let restarts = std::sync::atomic::AtomicU64::new(0);
    let backlogs = std::sync::atomic::AtomicU64::new(0);
    let partitions = std::sync::atomic::AtomicU64::new(0);
    runner
        .run(&strat, |(seed, raws)| {
            let mut m = Model::new(mode, cs, seed);
            for raw in &raws {
                m.step(*raw)?;
            }
            m.finish()?;
            restarts.fetch_add(m.restarts, std::sync::atomic::Ordering::Relaxed);
            backlogs.fetch_add(m.backlogs, std::sync::atomic::Ordering::Relaxed);
            partitions.fetch_add(m.partitions, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{mode:?} chunk {cs}: {e}"));
    assert!(
        restarts.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "{mode:?} chunk {cs}: no case restarted: the model does not reach the restart arm"
    );
    assert!(
        backlogs.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "{mode:?} chunk {cs}: no restart found a backlog: the attach never published one"
    );
    assert!(
        partitions.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "{mode:?} chunk {cs}: no case partitioned"
    );
}

#[test]
fn stack_model_async_encrypted_16k() {
    run_model(CryptoMode::Encrypted, 16 << 10);
}

#[test]
fn stack_model_async_encrypted_64k() {
    run_model(CryptoMode::Encrypted, 64 << 10);
}

#[test]
fn stack_model_async_integrity_16k() {
    run_model(CryptoMode::Integrity, 16 << 10);
}

#[test]
fn stack_model_async_integrity_64k() {
    run_model(CryptoMode::Integrity, 64 << 10);
}

#[test]
fn stack_model_async_plain_16k() {
    run_model(CryptoMode::Plain, 16 << 10);
}

#[test]
fn stack_model_async_plain_64k() {
    run_model(CryptoMode::Plain, 64 << 10);
}
