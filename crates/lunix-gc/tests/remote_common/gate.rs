//! The gate runner of M14 run G (design 16): seeded churn over a [`World`]
//! with faults on DELETE and LIST, the independent oracle after every pass,
//! and a count of remote delete decisions.
//!
//! A **decision** is one admitted key: a key the collector's half queued and
//! the reaper sent a DELETE for (any outcome), counted **once per owner epoch**
//! when its pass settles, with the oracle's recount of every root over the
//! bucket's object set run right after that pass. A key that is sent again
//! (a `Status` or `Timeout` is requeued; a restart forgets the queue) is a
//! **resend**, counted apart and never as a second decision (50 M1). A **live
//! deletion** is either
//!
//! * a root names a key that is present in neither the bucket nor the local
//!   store of the owner (`Report::missing`), or
//! * the bucket's own log of applied DELETEs holds a key some root names, even
//!   when a local copy survives (an `AppliedThen` or a held DELETE that
//!   landed on a named object is a failure of the gate).
//!
//! The roots are the local retained FULLs, the published authority window and
//! the FULLs cut and not yet published (a lagging publisher). A cell ends by
//! letting every held DELETE land and recounting once more (50 M3).
//!
//! A cell never panics on a live deletion: it stops and returns the seed, the
//! step and its trace, so the caller can print them.
#![allow(dead_code, reason = "each test binary uses part of the rig")]

use std::collections::{BTreeSet, VecDeque};

use lunix_format::CommitSeq;

use super::common::Shape;
use super::fault::Fault;
use super::world::World;

/// The deterministic generator of a cell (xorshift64*).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // A zero state would stay zero.
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A value below `n` (`n > 0`).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        self.below(den) < num
    }
}

/// What one cell did.
#[derive(Clone, Debug, Default)]
pub struct Cell {
    pub seed: u64,
    pub shape: Option<Shape>,
    /// Admitted keys sent (distinct per owner epoch), each with its oracle
    /// recount.
    pub decisions: u64,
    /// DELETEs sent again for a key already sent in the same epoch.
    pub resends: u64,
    /// Rounds in which the publisher did not publish.
    pub lagged: u64,
    /// Held DELETEs still outstanding when the loop ended.
    pub held_at_end: u64,
    /// Oracle recounts (one per pass).
    pub recounts: u64,
    /// Live deletions found (the gate wants 0).
    pub live_deletions: u64,
    pub passes: u64,
    pub takeovers: u64,
    pub restarts: u64,
    /// DELETEs that landed from `Hold` after release.
    pub held_landed: u64,
    /// Scripted faults met, by kind: Status, Timeout, AppliedThen, Hold.
    pub faults: [u64; 4],
    /// LISTs that failed (met by a LIST, not only scheduled).
    pub lists_failed: u64,
    /// Applied DELETEs the bucket logged.
    pub applied: u64,
    /// The diagnosis of the first live deletion, with the trace.
    pub failure: Option<String>,
}

/// The knobs of a cell.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub seed: u64,
    pub shape: Shape,
    /// Stop when this many decisions are made.
    pub decisions: u64,
    /// A cap on rounds: a cell that cannot make its decisions is a failure of
    /// the rig, not a pass.
    pub max_rounds: u64,
    /// A change of every half the world builds (the mutation check of the
    /// runner itself switches one gate off with it).
    pub half_hook: Option<super::world::HalfHook>,
    /// The publisher lags on some rounds (it does not publish), so the
    /// authority window is behind what the local store retains.
    pub lag: bool,
    /// The publisher's pins (`Unpublished`, `AuthorityWindow`) are given to
    /// the collector. Off only in the mutation check of the runner: a
    /// collector that is not told what the window names.
    pub pins: bool,
}

impl Plan {
    pub fn new(seed: u64, shape: Shape, decisions: u64) -> Self {
        Self {
            seed,
            shape,
            decisions,
            max_rounds: 20_000,
            half_hook: None,
            lag: true,
            pins: true,
        }
    }
}

const TRACE: usize = 48;

/// The oracle's roots: retained, the published window and the unpublished
/// backlog.
pub fn roots_of(w: &World) -> Vec<CommitSeq> {
    let mut roots = w.retained_seqs();
    roots.extend(w.window.iter().copied());
    roots.extend(w.backlog());
    roots.sort_unstable();
    roots.dedup();
    roots
}

/// Counts the decisions of a cell: DELETEs sent, once per `(owner epoch,
/// key)`.
#[derive(Debug, Default)]
pub struct Sent {
    seen: usize,
    keys: BTreeSet<(u64, String)>,
    /// Distinct `(epoch, key)` pairs sent.
    pub distinct: u64,
    /// DELETEs for a pair already sent.
    pub resends: u64,
}

impl Sent {
    /// Takes the DELETEs the current owner sent since the last call; returns
    /// the new decisions among them.
    pub fn settle(&mut self, w: &World) -> u64 {
        let sent = w.fake.sent();
        assert!(
            self.seen <= sent.len(),
            "the sent list shrank ({} < {}): the fake was swapped without rebase",
            sent.len(),
            self.seen
        );
        let mut new = 0;
        for k in &sent[self.seen..] {
            if self.keys.insert((w.epoch, k.clone())) {
                new += 1;
            } else {
                self.resends += 1;
            }
        }
        self.distinct += new;
        self.seen = sent.len();
        new
    }

    /// The owner's ports changed (a takeover) or its queue was reset: what
    /// is in `sent` now is counted already.
    pub fn rebase(&mut self, w: &World) {
        self.seen = w.fake.sent().len();
    }
}

/// Lets every held DELETE land, recounts every root and checks the result;
/// returns the keys that landed.
pub fn drain_held(
    cell: &mut Cell,
    w: &World,
    applied_seen: &mut usize,
    trace: &VecDeque<String>,
    round: u64,
) -> Vec<String> {
    let landed = w.bucket.release_held();
    cell.held_landed += u64::try_from(landed.len()).expect("count");
    let report = w.recount(&roots_of(w));
    cell.recounts += 1;
    check(cell, w, &report, applied_seen, trace, round);
    landed
}

/// Runs one cell.
pub fn run_cell(plan: Plan) -> Cell {
    // The shape is part of the stream: the six shapes of a seed are six
    // different histories.
    let mode = match plan.shape.mode {
        lunix_format::CryptoMode::Plain => 1,
        lunix_format::CryptoMode::Integrity => 2,
        lunix_format::CryptoMode::Encrypted => 3,
    };
    let mut rng = Rng::new(plan.seed ^ (u64::from(plan.shape.chunk) << 8) ^ (mode << 40));
    // Segment shape varies with the seed: 2..=5 extents per segment.
    let eps = 2 + plan.seed % 4;
    let mut w = World::shaped(eps, plan.shape);
    if plan.half_hook.is_some() {
        w.set_half_hook(plan.half_hook);
    }
    let mut cell = Cell {
        seed: plan.seed,
        shape: Some(plan.shape),
        ..Cell::default()
    };
    let mut trace: VecDeque<String> = VecDeque::new();
    let note = |trace: &mut VecDeque<String>, s: String| {
        if trace.len() == TRACE {
            trace.pop_front();
        }
        trace.push_back(s);
    };
    let mut fresh = 1_000u64;
    let mut sent = Sent::default();
    let mut applied_seen = 0usize;
    let mut round = 0u64;
    while cell.decisions < plan.decisions && round < plan.max_rounds && cell.failure.is_none() {
        round += 1;
        // A burst of cuts: overwrites of random chunks; contents repeat (dedup
        // hits and shared extents) or are new (garbage later).
        for _ in 0..1 + rng.below(3) {
            for _ in 0..1 + rng.below(5) {
                let ci = rng.below(64);
                if rng.chance(1, 8) {
                    w.discard(ci);
                } else if rng.chance(1, 2) {
                    w.write(ci, 1 + rng.below(40));
                } else {
                    fresh += 1;
                    w.write(ci, fresh);
                }
            }
            w.commit().expect("commit");
        }
        note(&mut trace, format!("r{round} cut tip={}", w.tip_seq().0));
        if plan.lag && rng.chance(1, 4) {
            cell.lagged += 1;
            note(&mut trace, format!("r{round} the publisher lags"));
        } else {
            w.publish();
        }
        if plan.pins {
            w.pin_publisher();
        }
        // Faults on the next DELETE and LIST.
        if rng.chance(1, 3) {
            let f = [
                Fault::Status,
                Fault::Timeout,
                Fault::AppliedThen,
                Fault::Hold,
            ][usize::try_from(rng.below(4)).expect("index")];
            w.bucket.script_delete(None, f);
            note(&mut trace, format!("r{round} fault {f:?}"));
        }
        if rng.chance(1, 6) {
            w.bucket.fail_lists(1);
            note(&mut trace, format!("r{round} fail one LIST"));
        }
        for _ in 0..1 + rng.below(2) {
            w.pass();
            cell.passes += 1;
            // Decisions: the keys first sent since the last count.
            let new = sent.settle(&w);
            let report = w.recount(&roots_of(&w));
            cell.recounts += 1;
            cell.decisions += new;
            check(&mut cell, &w, &report, &mut applied_seen, &trace, round);
        }
        if rng.chance(1, 4) {
            let landed = drain_held(&mut cell, &w, &mut applied_seen, &trace, round);
            note(&mut trace, format!("r{round} release held {landed:?}"));
        }
        if rng.chance(1, 40) {
            w.restart_gc(std::sync::Arc::new(lunix_gc::config::NoHooks));
            sent.rebase(&w);
            cell.restarts += 1;
            note(&mut trace, format!("r{round} restart collector"));
        }
        if rng.chance(1, 30) {
            // A takeover: the old owner's ports stay (a zombie); held DELETEs
            // land when released.
            w.publish();
            // Half of the successors are lazy: their segments are only in the
            // bucket (the E path of R12).
            let _zombie = if rng.chance(1, 2) {
                w.takeover_lazy()
            } else {
                w.takeover()
            };
            sent.rebase(&w);
            cell.takeovers += 1;
            note(&mut trace, format!("r{round} takeover epoch={}", w.epoch));
        }
        note(
            &mut trace,
            format!("r{round} end decisions={}", cell.decisions),
        );
    }
    // A `Hold` scripted late may still be on the wire: it lands now, and the
    // recount that follows sees whatever it destroyed.
    if cell.failure.is_none() {
        cell.held_at_end = u64::try_from(w.bucket.held().len()).expect("count");
        let last = round + 1;
        note(
            &mut trace,
            format!("r{last} the cell ends: held DELETEs land"),
        );
        drain_held(&mut cell, &w, &mut applied_seen, &trace, last);
        if cell.failure.is_none() && !w.bucket.held().is_empty() {
            cell.failure = Some(format!(
                "seed {}: held DELETEs are still on the wire at the end of the cell",
                plan.seed
            ));
        }
    }
    cell.resends = sent.resends;
    cell.lists_failed = w.bucket.lists_failed();
    cell.faults = fault_counts(&w);
    cell.applied = u64::try_from(w.bucket.applied_deletes().len()).expect("count");
    if cell.failure.is_none() && cell.decisions < plan.decisions {
        cell.failure = Some(format!(
            "seed {}: the cell made {} of {} decisions in {round} rounds (the rig, not the collector)",
            plan.seed, cell.decisions, plan.decisions
        ));
    }
    cell
}

/// The scripted faults the bucket's DELETEs met, by kind.
fn fault_counts(w: &World) -> [u64; 4] {
    w.bucket.fault_tally()
}

/// The applied DELETEs (from the bucket's log) of a key some root names: a
/// failure even when a local copy survives and nothing is missing.
pub fn named_deletes(report: &super::oracle::Report, applied: &[String]) -> Vec<String> {
    applied
        .iter()
        .filter(|k| report.names.contains(*k))
        .map(|k| format!("applied DELETE of a named key {k}"))
        .collect()
}

pub fn check(
    cell: &mut Cell,
    w: &World,
    report: &super::oracle::Report,
    applied_seen: &mut usize,
    trace: &VecDeque<String>,
    round: u64,
) {
    let applied = w.bucket.applied_deletes();
    let mut bad: Vec<String> = named_deletes(report, applied.get(*applied_seen..).unwrap_or(&[]));
    *applied_seen = applied.len();
    for key in &report.missing {
        bad.push(format!(
            "named key {key} is in neither the bucket nor the local store"
        ));
    }
    for e in &report.errors {
        bad.push(format!("the oracle failed: {e}"));
    }
    if report.roots == 0 || report.named == 0 {
        bad.push("the oracle saw no roots or named nothing".to_owned());
    }
    if !bad.is_empty() {
        cell.live_deletions += u64::try_from(bad.len()).expect("count");
        cell.failure = Some(format!(
            "seed {} shape {:?} round {round} epoch {}: {bad:?}\nreport: {report:?}\ntrace:\n  {}",
            cell.seed,
            cell.shape,
            w.epoch,
            trace.iter().cloned().collect::<Vec<_>>().join("\n  ")
        ));
    }
}

/// Totals of many cells.
#[derive(Clone, Debug, Default)]
pub struct Totals {
    pub cells: u64,
    pub decisions: u64,
    pub resends: u64,
    pub lagged: u64,
    pub held_at_end: u64,
    pub recounts: u64,
    pub live_deletions: u64,
    pub applied: u64,
    pub faults: [u64; 4],
    pub lists_failed: u64,
    pub takeovers: u64,
}

impl Totals {
    pub fn add(&mut self, c: &Cell) {
        self.cells += 1;
        self.decisions += c.decisions;
        self.resends += c.resends;
        self.lagged += c.lagged;
        self.held_at_end += c.held_at_end;
        self.recounts += c.recounts;
        self.live_deletions += c.live_deletions;
        self.applied += c.applied;
        for (a, b) in self.faults.iter_mut().zip(c.faults) {
            *a += b;
        }
        self.lists_failed += c.lists_failed;
        self.takeovers += c.takeovers;
    }
}
