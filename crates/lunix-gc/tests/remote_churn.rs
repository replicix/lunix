//! M14 run G1: the churn oracle and the gate (design 15 "Churn", 16 "Gate").
//!
//! * `churn_oracle_remote`: overwrite churn at a fixed live size, the
//!   independent recount after every pass, and the steady-state bound of the
//!   plan (bucket bytes at most `1.6 x L + 64 MiB` after 10 passes).
//! * `gate_200k_remote_decisions` (ignored; `--ignored`): the 200 000-decision
//!   gate over 20 seeds x 2 chunk sizes x 3 modes with faults on DELETE and
//!   LIST. A decision is a distinct `(owner epoch, key)` that was sent; resends
//!   are reported apart. Knobs for a bounded foreground run:
//!   `LUNIX_GATE_SEEDS=a..b` (seeds of this run, default `0..20`) and
//!   `LUNIX_GATE_PER_CELL` (decisions per cell, default 1667). Each cell
//!   prints one `GATE` line; the totals line is `GATE-TOTAL`. A split run
//!   asserts its own cell count and its own decisions floor; the full gate is
//!   the 120 cells of seeds `0..20`, and the sum of the `GATE-TOTAL` lines of
//!   the split runs is its total.
//! * `gate_runner_*`: the runner on a few cells in the normal test run, and
//!   (with `--features mutate`) a gate switched off that the runner must see.

mod remote_common;

use lunix_format::CryptoMode;
use remote_common::common::{Shape, CHUNK};
use remote_common::gate::{run_cell, Plan, Totals};

const CHUNKS: [u32; 2] = [CHUNK, 64 << 10];
const MODES: [CryptoMode; 3] = [
    CryptoMode::Plain,
    CryptoMode::Integrity,
    CryptoMode::Encrypted,
];

/// Decisions of the whole gate, over the 120 cells.
const GATE_DECISIONS: u64 = 200_000;
const GATE_SEEDS: u64 = 20;

fn shapes() -> Vec<Shape> {
    CHUNKS
        .iter()
        .flat_map(|&chunk| MODES.iter().map(move |&mode| Shape { chunk, mode }))
        .collect()
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn seed_range() -> std::ops::Range<u64> {
    match std::env::var("LUNIX_GATE_SEEDS") {
        Ok(v) => {
            let (a, b) = v.split_once("..").expect("LUNIX_GATE_SEEDS is a..b");
            a.parse().expect("start")..b.parse().expect("end")
        }
        Err(_) => 0..GATE_SEEDS,
    }
}

fn report(c: &remote_common::gate::Cell) {
    let shape = c.shape.expect("shape");
    println!(
        "GATE seed={} chunk={} mode={:?} decisions={} resends={} recounts={} live_deletions={} \
         applied={} faults[status,timeout,applied_then,hold]={:?} lists_failed={} \
         held_landed={} held_at_end={} lagged={} takeovers={} restarts={}",
        c.seed,
        shape.chunk,
        shape.mode,
        c.decisions,
        c.resends,
        c.recounts,
        c.live_deletions,
        c.applied,
        c.faults,
        c.lists_failed,
        c.held_landed,
        c.held_at_end,
        c.lagged,
        c.takeovers,
        c.restarts
    );
}

fn run_cells(seeds: std::ops::Range<u64>, per_cell: u64) -> Totals {
    let mut t = Totals::default();
    for seed in seeds {
        for shape in shapes() {
            let c = run_cell(Plan::new(seed, shape, per_cell));
            report(&c);
            if let Some(f) = &c.failure {
                panic!("GATE FAILURE\n{f}");
            }
            t.add(&c);
        }
    }
    t
}

/// The runner on a few cells, in the normal run: every shape, a few seeds, a
/// small target, and the faults all met.
#[test]
fn gate_runner_smoke_over_every_shape() {
    let t = run_cells(0..2, 60);
    assert_eq!(t.cells, 12, "two seeds over six shapes");
    assert!(t.decisions >= 12 * 60, "every cell reached its target");
    assert_eq!(t.live_deletions, 0);
    assert!(t.recounts >= t.cells, "the oracle ran");
    assert!(
        t.applied > 0,
        "state exists: the bucket saw applied DELETEs"
    );
    assert!(t.lagged > 0, "state exists: the publisher lagged");
    assert!(
        t.lists_failed > 0,
        "state exists: a LIST failed (met, not only scheduled)"
    );
}

/// The full gate (design 16). `cargo test -p lunix-gc --test remote_churn
/// -- --ignored --nocapture gate_200k`; bounded runs split it with
/// `LUNIX_GATE_SEEDS`.
#[test]
#[ignore = "the 200 000-decision gate; run with --ignored"]
fn gate_200k_remote_decisions() {
    let seeds = seed_range();
    let per_cell = env_u64("LUNIX_GATE_PER_CELL")
        .unwrap_or_else(|| GATE_DECISIONS.div_ceil(GATE_SEEDS * shapes().len() as u64));
    let n_seeds = seeds.end.saturating_sub(seeds.start);
    let t = run_cells(seeds, per_cell);
    println!(
        "GATE-TOTAL cells={} decisions={} resends={} recounts={} live_deletions={} applied={} \
         faults[status,timeout,applied_then,hold]={:?} lists_failed={} held_at_end={} \
         lagged={} takeovers={}",
        t.cells,
        t.decisions,
        t.resends,
        t.recounts,
        t.live_deletions,
        t.applied,
        t.faults,
        t.lists_failed,
        t.held_at_end,
        t.lagged,
        t.takeovers
    );
    assert_eq!(t.live_deletions, 0, "a live object was deleted");
    assert!(
        t.faults.iter().all(|&n| n > 0),
        "every fault kind was met: {:?}",
        t.faults
    );
    assert!(
        t.lists_failed > 0,
        "a LIST failed: the failures were met, not only scheduled"
    );
    assert!(t.lagged > 0, "the publisher lagged");
    // Split runs assert their own share (50 S1): the cells of the seeds they
    // were given, and every one of them at its floor. The full gate is the
    // 120 cells of seeds 0..20 at the default floor, whose sum is
    // `GATE_DECISIONS`.
    assert_eq!(
        t.cells,
        n_seeds * shapes().len() as u64,
        "every cell of this run's seeds ran"
    );
    assert!(
        t.decisions >= per_cell * t.cells,
        "every cell needs {per_cell} distinct decisions, the run made {} in {} cells",
        t.decisions,
        t.cells
    );
    if seeds_are_the_whole_gate() {
        assert!(
            t.decisions >= GATE_DECISIONS,
            "the gate needs {GATE_DECISIONS} decisions, made {}",
            t.decisions
        );
    }
}

fn seeds_are_the_whole_gate() -> bool {
    seed_range() == (0..GATE_SEEDS) && env_u64("LUNIX_GATE_PER_CELL").is_none()
}

/// The runner has teeth: each way of making the collector delete a live
/// object that the runner is meant to see shows a live deletion in some cell.
///
/// * the stale-hint gate switched off (a product switch of `mutate`);
/// * the publisher's pins withheld (50 S2): with a lagging publisher the FULLs
///   of the authority window and the unpublished backlog are named only by
///   `AuthorityWindow` and `Unpublished` pins, and a collector that is not
///   told them (the rig does not give them) deletes what only they name.
///
/// The other gates of rule 3 are timing and authority conditions, whose loss
/// deletes a dead object early, which the oracle (live objects) cannot see and
/// `remote_mutate.rs` pins one by one.
#[cfg(feature = "mutate")]
#[test]
fn gate_runner_sees_a_live_deletion_when_a_gate_is_off() {
    use lunix_gc::remote::gate::Gate;
    fn stale_hint_off(h: lunix_gc::remote::half::RemoteGc) -> lunix_gc::remote::half::RemoteGc {
        h.with_gate_off(Gate::StaleHint)
    }
    type Mutant = (&'static str, fn(&mut Plan));
    let mutants: [Mutant; 2] = [
        ("stale-hint gate off", |p| {
            p.half_hook = Some(stale_hint_off)
        }),
        ("publisher pins withheld", |p| p.pins = false),
    ];
    let mut seen: Vec<(&str, bool)> = Vec::new();
    for (name, apply) in mutants {
        let mut caught = false;
        'cells: for seed in 0..6 {
            for shape in shapes() {
                let mut plan = Plan::new(seed, shape, 400);
                apply(&mut plan);
                let c = run_cell(plan);
                if c.live_deletions > 0 {
                    caught = true;
                    break 'cells;
                }
            }
        }
        println!("MUTANT {name} caught={caught}");
        seen.push((name, caught));
    }
    assert!(
        seen.iter().all(|(_, caught)| *caught),
        "a gate switched off was not seen by the runner: {seen:?}"
    );
}

/// The lagging publisher is what the publisher's pins are for: with the pins
/// withheld, only the cells whose publisher lags show a live deletion (a
/// publisher that publishes every round leaves the window inside the local
/// retained set, so nothing depends on a pin).
#[test]
fn only_a_lagging_publisher_depends_on_its_pins() {
    let caught = |lag: bool| {
        (0..6).any(|seed| {
            shapes().into_iter().any(|shape| {
                let mut plan = Plan::new(seed, shape, 400);
                plan.pins = false;
                plan.lag = lag;
                run_cell(plan).live_deletions > 0
            })
        })
    };
    assert!(caught(true), "a lagging publisher without pins is seen");
    assert!(!caught(false), "a publisher that never lags needs no pins");
}

/// Live size of the churn test, in bytes (`L`): the bucket right after the
/// volume is filled and published, before any pass. At 256 MiB `1.6 L` is
/// 410 MiB against a slack of 64 MiB: the bound is not met by the slack
/// (50 S3). The steady state of this churn (three quarters of the chunks
/// rewritten per round) is `L` plus one round of garbage, 1.75 L.
const LIVE_BYTES: u64 = 256 << 20;
/// The slack of the bound: `bucket bytes <= 1.6 L + 64 MiB`.
const SLACK: u64 = 64 << 20;
const PASSES: u64 = 10;

/// What one churn run measured.
#[derive(Debug)]
struct Churn {
    live: u64,
    bound: u64,
    /// Bucket bytes after each of the passes.
    after: Vec<u64>,
    /// Bucket bytes the DELETEs of each pass removed.
    reclaimed: Vec<u64>,
    decisions: u64,
    resends: u64,
    live_deletions: u64,
}

/// Fills a volume of about `LIVE_BYTES` and runs `PASSES` rounds of overwrite
/// churn: each round overwrites three quarters of the chunks with new
/// content, cuts, publishes and (with `collect`) runs one collector pass and
/// the oracle's recount. The live size stays `L`.
fn churn(shape: Shape, collect: bool) -> Churn {
    use remote_common::gate::{named_deletes, Rng, Sent};
    use remote_common::world::World;
    let chunks = LIVE_BYTES / u64::from(shape.chunk);
    let mut w = World::with_chunks(64, chunks, shape);
    let mut seed = 10_000u64;
    for ci in 0..chunks {
        seed += 1;
        w.write(ci, seed);
        if ci % 256 == 255 {
            w.commit().expect("fill");
        }
    }
    w.commit().expect("fill");
    w.publish();
    let live = w.bucket.bytes();
    let bound = live * 16 / 10 + SLACK;
    let mut rng = Rng::new(0xc4_u64 ^ u64::from(shape.chunk));
    let mut after = Vec::new();
    let mut applied_seen = 0usize;
    let (mut decisions, mut live_deletions) = (0u64, 0u64);
    let mut sent = Sent::default();
    let mut reclaimed = Vec::new();
    for round in 0..PASSES {
        for ci in 0..chunks {
            if rng.chance(3, 4) {
                seed += 1;
                w.write(ci, seed);
            }
            if ci % 256 == 255 {
                w.commit().expect("churn cut");
            }
        }
        w.commit().expect("churn cut");
        w.publish();
        if collect {
            let before = w.bucket.bytes();
            w.pass();
            let after_pass = w.bucket.bytes();
            assert!(
                after_pass <= before,
                "round {round}: a pass grew the bucket from {before} to {after_pass}"
            );
            reclaimed.push(before - after_pass);
            decisions += sent.settle(&w);
            let r = w.recount(&remote_common::gate::roots_of(&w));
            r.assert_clean(&format!("churn round {round}"));
            let applied = w.bucket.applied_deletes();
            live_deletions +=
                u64::try_from(named_deletes(&r, applied.get(applied_seen..).unwrap_or(&[])).len())
                    .expect("count");
            applied_seen = applied.len();
        }
        after.push(w.bucket.bytes());
    }
    Churn {
        live,
        bound,
        after,
        reclaimed,
        decisions,
        resends: sent.resends,
        live_deletions,
    }
}

/// Design 15 / 16, run G: after every pass the independent recount of the
/// roots over the bucket's object set is clean, and after 10 passes of
/// overwrite churn at a fixed live size the bucket holds at most
/// `1.6 x L + 64 MiB`. The control without a collector exceeds the same bound,
/// so the bound is not met by the data volume alone.
#[test]
fn churn_oracle_remote() {
    for shape in shapes() {
        let c = churn(shape, true);
        println!("CHURN {shape:?} {c:?}");
        println!(
            "CHURN-DECISIONS {shape:?} distinct={} resends={}",
            c.decisions, c.resends
        );
        assert!(c.live >= LIVE_BYTES, "state exists: L is {}", c.live);
        assert!(c.decisions > 0, "the collector made remote decisions");
        assert_eq!(c.live_deletions, 0, "{shape:?}");
        let last = *c.after.last().expect("passes ran");
        assert!(
            last <= c.bound,
            "{shape:?}: {last} bytes after {PASSES} passes, bound {} (L {})",
            c.bound,
            c.live
        );
        // The bound is met by collecting, not by the slack (50 S3): at this L
        // `1.6 L` is most of the bound, the bucket is flat from the sixth pass
        // on, and every pass after the first (the grace has not ended yet)
        // reclaims at least half of L (a collector that reclaims half of the
        // garbage does not).
        assert_eq!(c.after.len() as u64, PASSES, "state exists: every pass ran");
        let mid = c.after[PASSES as usize / 2];
        assert!(
            last <= mid + mid / 10,
            "{shape:?}: the bucket still grows: {mid} after pass 6, {last} after pass {PASSES}"
        );
        for (i, r) in c.reclaimed.iter().enumerate().skip(1) {
            assert!(
                *r >= c.live / 2,
                "{shape:?}: pass {} reclaimed {r} bytes, under L/2 ({})",
                i + 1,
                c.live / 2
            );
        }
        assert!(
            SLACK <= c.live * 16 / 10 / 4,
            "the slack ({SLACK}) must not dominate the bound: L is {}",
            c.live
        );
        let control = churn(shape, false);
        let control_last = *control.after.last().expect("rounds ran");
        assert!(
            control_last > control.bound,
            "{shape:?}: the control without GC holds {control_last} bytes, under the bound {}",
            control.bound
        );
    }
}
