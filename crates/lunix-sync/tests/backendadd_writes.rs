//! M9 C14: the add under writes. `add_under_writes` drives the volume with
//! seeded I/O of 4 KiB to 1 MiB on four queues between the steps of the add, 50
//! seeds in each of the three crypto modes, and checks what the bucket holds
//! against an oracle. `add_write_parks_not_errors_during_flip` holds the flip
//! open past the gate's `full_timeout` on a full disk and checks that a write
//! waits (on the fence, not in the gate's full wait) and then completes.
//!
//! The driver is the test thread itself, interleaved with the session's steps:
//! the engine's test bench (`Running`) is single-threaded by construction, so
//! this approximates the threaded driver of the design note; what it keeps is
//! the order that matters (writes land in the journal during the copy, the
//! barrier and the flip, and park under `Claiming`).

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
#[path = "backendadd_common/import.rs"]
mod import;
mod lease_common;
#[path = "backendadd_common/realgate.rs"]
mod realgate;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::Arc;
use std::time::Duration;

use backendadd_common::*;
use common::{pattern, Running};
use flip::*;
use import::import_device;
use lunix_engine::CommitOutcome;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::block::{IoOp, Tag};
use lunix_iface::space::SpaceGate;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_sync::backendadd::{AddConfig, Finished, MemIntentStore, Progress};
use realgate::Real;

const CHUNKS: u64 = 256;
const LANES: u16 = 4;
const VOL: usize = CHUNKS as usize * CS as usize;
/// The top megabyte: the writes that park under `Claiming` land in disjoint
/// slots of it, so their order does not matter.
const PARK_BASE: usize = VOL - (1 << 20);
const SLOT: usize = 64 << 10;

/// A seeded generator (xorshift64*): the same seed, the same I/O.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// What the volume must read back: every acknowledged write, in order.
struct Oracle(Vec<u8>);

impl Oracle {
    fn apply(&mut self, off: usize, data: &[u8]) {
        self.0[off..off + data.len()].copy_from_slice(data);
    }
}

/// Seeded writes between the steps of the add, and the ones that park.
struct Driver {
    rng: Rng,
    oracle: Oracle,
    counter: u64,
    errors: u32,
    acked: u64,
    parked: Vec<(Tag, usize, Vec<u8>)>,
}

impl Driver {
    fn new(seed: u64) -> Self {
        Self {
            rng: Rng(0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0x1000_0000_01b3).max(1)),
            oracle: Oracle(vec![0; VOL]),
            counter: 0,
            errors: 0,
            acked: 0,
            parked: Vec::new(),
        }
    }

    /// Acknowledged writes before the add: `fulls` cuts of 16 chunks.
    fn base(&mut self, r: &mut Running, fulls: u64) {
        for k in 0..fulls {
            for c in 0..16 {
                let d = pattern(500 * (k + 1) + c, CS as usize);
                let off = usize::try_from((k * 16 + c) * u64::from(CS)).expect("small");
                assert!(r.write((c % 4) as usize, off as u64, &d, false).is_ok());
                self.oracle.apply(off, &d);
            }
            assert!(matches!(
                r.engine.commit_now(true).expect("cut"),
                CommitOutcome::Committed { .. }
            ));
        }
    }

    /// One write of 4 KiB to 1 MiB (mostly under 256 KiB) on a queue of the
    /// seed's choosing, acknowledged before it returns.
    fn write_one(&mut self, r: &mut Running) {
        let big = self.rng.below(16) == 0;
        let blocks = 1 + self.rng.below(if big { 256 } else { 64 });
        let len = usize::try_from(blocks).expect("small") * 4096;
        let max_off = (VOL - len) / 4096;
        let off = usize::try_from(self.rng.below(max_off as u64 + 1)).expect("small") * 4096;
        let q = usize::try_from(self.rng.below(u64::from(LANES))).expect("small");
        let fua = self.rng.below(8) == 0;
        self.counter += 1;
        let d = pattern(10_000 + self.counter, len);
        if r.write(q, off as u64, &d, fua).is_ok() {
            self.acked += 1;
            self.oracle.apply(off, &d);
        } else {
            self.errors += 1;
        }
    }

    /// Between two steps: a few writes, sometimes a forced cut while `may_cut`
    /// (the barrier takes the newest cut as its tip, so the oracle at that tip
    /// is known only while no cut follows the last one the test made).
    fn between_steps(&mut self, r: &mut Running, may_cut: bool) {
        for _ in 0..self.rng.below(4) {
            self.write_one(r);
        }
        if may_cut && self.rng.below(3) == 0 {
            r.engine.commit_now(true).expect("a cut or a hold");
        }
    }

    /// Under `Claiming` a write parks: submit it without waiting, into a slot
    /// of its own.
    fn park_one(&mut self, r: &mut Running) {
        let n = self.parked.len();
        if n >= (1 << 20) / SLOT {
            return;
        }
        let off = PARK_BASE + n * SLOT;
        self.counter += 1;
        let d = pattern(20_000 + self.counter, SLOT);
        let q = n % usize::from(LANES);
        let tag = r.submit(q, IoOp::Write, false, off as u64, SLOT as u32, &d);
        self.parked.push((tag, off, d));
    }
}

/// The finished add, ended on virtual time when it goes (a failed assertion with
/// a live publisher would hang in its join).
struct Over<'a> {
    l: &'a Local,
    f: Option<Finished>,
}

impl Over<'_> {
    fn get(&self) -> &Finished {
        self.f.as_ref().expect("not ended")
    }
}

impl Drop for Over<'_> {
    fn drop(&mut self) {
        if let Some(Finished {
            authority,
            publisher,
            ..
        }) = self.f.take()
        {
            stack::with_clock_kick(&self.l.rig.clock, || publisher.shutdown());
            self.l.pumped(|| authority.stop_renewer());
        }
    }
}

fn one_run(mode: CryptoMode, seed: u64) {
    let l = Local::new(mode, CHUNKS, LANES);
    let mut r = l.open();
    let mut d = Driver::new(seed);
    d.base(&mut r, 4);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents, &host, open_space());
    let mut add = open_run(&l, l.add_config(), deps);

    let mut at_cut: Option<Vec<u8>> = None;
    let mut claiming = false;
    let mut may_cut = true;
    let mut config_slot = None;
    for _ in 0..512 {
        let p = add
            .step_with(&l.eng(&r.engine))
            .unwrap_or_else(|e| panic!("{mode:?} seed {seed}: {e}"));
        match p {
            Progress::CopyDone { .. } => {
                // The barrier takes the tip as it finds it: the oracle at that
                // cut is what the bucket must hold at the CONFIG. Nothing
                // lands in a FULL between here and the end of the add.
                let c = r.engine.commit_now(true).expect("the last cut");
                assert!(matches!(c, CommitOutcome::Committed { .. }), "{c:?}");
                at_cut = Some(d.oracle.0.clone());
                may_cut = false;
            }
            Progress::EpochClaimed { .. } => claiming = true,
            Progress::Done { config_slot: s } => {
                config_slot = Some(s);
                break;
            }
            Progress::Stuck { reason } => panic!("{mode:?} seed {seed}: stuck {reason:?}"),
            _ => {}
        }
        if claiming {
            d.park_one(&mut r);
        } else {
            d.between_steps(&mut r, may_cut);
        }
    }
    let config_slot = config_slot.unwrap_or_else(|| panic!("{mode:?} seed {seed}: no end"));
    let over = Over {
        l: &l,
        f: Some(add.finish().unwrap_or_else(|_| panic!("done"))),
    };
    assert_eq!(over.get().config_slot, CommitSeq(config_slot));
    assert_eq!(
        d.errors, 0,
        "{mode:?} seed {seed}: I/O errors during the add"
    );
    assert!(d.acked > 0, "{mode:?} seed {seed}: the driver wrote");
    assert!(!d.parked.is_empty(), "{mode:?} seed {seed}: writes parked");

    // Right after the add the bucket is the oracle at the last cut.
    wait_tip(&l, &over.get().publisher, CommitSeq(config_slot))
        .unwrap_or_else(|t| panic!("{mode:?} seed {seed}: publisher at {t:?}"));
    let at_n = import_device(&l, CHUNKS, LANES);
    let at_cut = at_cut.expect("the cut before the barrier");
    assert!(
        at_n == at_cut,
        "{mode:?} seed {seed}: the imported state differs from the oracle at the cut"
    );

    // The parked writes complete, none with an error, and one more cut puts
    // every acknowledged write on the bucket.
    let tags: Vec<Tag> = d.parked.iter().map(|(t, _, _)| *t).collect();
    for (st, _) in r.wait(&tags) {
        assert!(
            st.is_ok(),
            "{mode:?} seed {seed}: a parked write failed: {st:?}"
        );
    }
    for (_, off, data) in std::mem::take(&mut d.parked) {
        d.oracle.apply(off, &data);
    }
    assert!(
        at_cut != d.oracle.0,
        "{mode:?} seed {seed}: the writes after the cut are not in the first import"
    );
    let CommitOutcome::Committed { commit_seq, .. } = r.engine.commit_now(true).expect("cut")
    else {
        panic!("{mode:?} seed {seed}: no cut after the add");
    };
    wait_tip(&l, &over.get().publisher, commit_seq)
        .unwrap_or_else(|t| panic!("{mode:?} seed {seed}: publisher at {t:?}"));
    assert!(
        r.read_all() == d.oracle.0,
        "{mode:?} seed {seed}: the local volume differs from the oracle"
    );
    let after = import_device(&l, CHUNKS, LANES);
    assert!(
        after == d.oracle.0,
        "{mode:?} seed {seed}: the imported state differs from the oracle after one more cut"
    );
}

/// Gate: 50 runs, zero errors, in each crypto mode.
#[test]
fn add_under_writes() {
    for mode in all_modes() {
        for seed in 0..50 {
            one_run(mode, seed);
        }
    }
}

/// A write that reaches the flip waits: past the gate's `full_timeout` (a short
/// one, on a gate that parks) it has neither failed nor completed, and it
/// completes without an error when the CONFIG confirms. Four queues.
#[test]
fn add_write_parks_not_errors_during_flip() {
    const FULL_TIMEOUT: Duration = Duration::from_secs(2);
    for mode in all_modes() {
        let mut l = Local::new(mode, CHUNKS, LANES);
        let real = Real::waiting(l.v.clock.clone(), FULL_TIMEOUT);
        l.v.gate = Some(real.gate.clone());
        let mut r = l.open();
        let mut d = Driver::new(7);
        d.base(&mut r, 3);
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents, &host, real.gate.clone());
        let mut add = open_run(&l, AddConfig { ..l.add_config() }, deps);
        let mut epoch_slot = None;
        for _ in 0..256 {
            if let Progress::EpochClaimed { seq } = add.step_with(&l.eng(&r.engine)).expect("step")
            {
                epoch_slot = Some(seq);
                break;
            }
        }
        assert!(epoch_slot.is_some(), "{mode:?}: the flip ran");
        assert_eq!(l.w.authority.fence(), FenceState::Claiming, "{mode:?}");
        // The disk is full: a write that reached the gate's full wait would
        // time out into `ENOSPC` after `FULL_TIMEOUT` (review 28 S3). Under
        // `Claiming` it must park before it gets there.
        real.fs.set_external(realgate::TOTAL);
        real.gate.refresh();
        assert_ne!(
            real.state(),
            lunix_iface::space::ThrottleState::Open,
            "{mode:?}: the gate is not open"
        );

        for _ in 0..usize::from(LANES) {
            d.park_one(&mut r);
        }
        assert_eq!(d.parked.len(), usize::from(LANES), "{mode:?}");
        // Well past the gate's timeout, in steps (the gate's timer is the test's).
        for _ in 0..12 {
            l.rig.clock.advance(Duration::from_secs(5));
            real.gate.tick();
            r.pump();
            r.engine.tick().expect("tick");
        }
        for (tag, off, _) in &d.parked {
            assert!(
                !r.is_done(*tag),
                "{mode:?}: the write at {off} completed or failed under Claiming"
            );
        }

        // Room again, then the CONFIG confirms and the writes go through.
        real.fs.set_external(0);
        real.gate.refresh();
        let mut done = false;
        for _ in 0..256 {
            if matches!(
                add.step_with(&l.eng(&r.engine)).expect("step"),
                Progress::Done { .. }
            ) {
                done = true;
                break;
            }
        }
        assert!(done, "{mode:?}: the add ended");
        let over = Over {
            l: &l,
            f: Some(add.finish().unwrap_or_else(|_| panic!("done"))),
        };
        let tags: Vec<Tag> = d.parked.iter().map(|(t, _, _)| *t).collect();
        for (st, _) in r.wait(&tags) {
            assert!(st.is_ok(), "{mode:?}: a parked write failed: {st:?}");
        }
        for (_, off, data) in &d.parked {
            let (st, got) = r.read(0, *off as u64, SLOT as u32);
            assert!(
                st.is_ok() && got == *data,
                "{mode:?}: the write at {off} reads back"
            );
        }
        drop(over);
    }
}
