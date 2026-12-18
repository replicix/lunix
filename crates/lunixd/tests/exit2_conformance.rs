//! M17 conformance: traces of the Stateright model replayed on the real stack.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test exit2_conformance
//! LUNIX_EXIT2_FULL=1 cargo test --release -p lunixd --features testsupport --test exit2_conformance
//! ```
//!
//! Each model owner is a host of `TwoHosts` running the daemon's own attach,
//! publisher and detach on one virtual clock (a model tick is a minute). A
//! path of the model is written as a `Trace` (the format of
//! `lunix-model/tests/replay.rs`), read back, and replayed step by step; after
//! every step the real bucket's lease (epoch, owner, released) and commit
//! objects (slot, kind, epoch, owner) must equal the trace's. The first
//! difference is the cell's failure and names the step; nothing is retried.
//!
//! What is replayed, and what is not (the real side cannot be driven to it
//! step for step): the lease takeover rules (released, expired at the
//! allowance, steal, reclaim), the attach reconcile and EPOCH claim (including
//! a rival, a lower-epoch EPOCH adopted, a FULL in the way), local FULLs,
//! commit publication in slot order with the PUT parked between `Publish` and
//! `LandPub`, a zombie's PUT meeting its successor's EPOCH (412, fenced), a
//! dead process's PUT landing later, graceful release, crash and restart.
//! Not replayed: renewals and self-fencing (the renewer is the stack's own and
//! time-driven: the lease cells of `lunix-sync` and X2 F4/F5 cover them), lost
//! responses, stale reads, the lease delete, pauses and the collector steps
//! (`Mark`, `Delete`, `Orphan`, `DelCommit`, `Evict`, `Reference`: the GC's
//! timing is the grace and the lease, not a step): see `exit2/conf/sample.rs`.
//! The cell prints, per configuration, the number of paths, steps and compared
//! buckets, and per mutant whether its counterexample replayed.
//!
//! Smoke counts by default; `LUNIX_EXIT2_FULL=1` is the gate's: 200 sampled
//! paths and the counterexample of every one of the 21 mutants (the model
//! checker, 30 minutes each at most). `LUNIX_EXIT2_SEED_BASE=n` moves the
//! first seed.
//!
//! Negative controls: `control_*` below. A model with a rule removed (no skew
//! allowance), a lost commit and a lease overwritten behind the cell's back
//! each turn the replay red.

#![cfg(feature = "testsupport")]

#[path = "exit2/x2/mod.rs"]
#[allow(
    dead_code,
    reason = "the cell uses the world, the clock and the invariants of X2, not every helper"
)]
mod x2;

#[path = "exit2/conf/mod.rs"]
mod conf;

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_model::trace::action_parts;
use lunix_model::{Action, Family, LunixModel, Mutant, Params, Trace};
use stateright::{Checker, HasDiscoveries, Model};

use conf::sample::{must_follow, replayable, sample};
use conf::sut::{Counts, Disagree, Sut};

type Cfg = (CryptoMode, u32);

const CONFIGS: [Cfg; 6] = [
    (CryptoMode::Plain, 16 << 10),
    (CryptoMode::Integrity, 16 << 10),
    (CryptoMode::Encrypted, 16 << 10),
    (CryptoMode::Plain, 64 << 10),
    (CryptoMode::Integrity, 64 << 10),
    (CryptoMode::Encrypted, 64 << 10),
];

fn full() -> bool {
    std::env::var("LUNIX_EXIT2_FULL").is_ok_and(|v| v == "1")
}

/// `LUNIX_EXIT2_ONLY=n`: run the one sampled path of seed `n` (a rerun).
fn only_seed() -> Option<u64> {
    std::env::var("LUNIX_EXIT2_ONLY")
        .ok()
        .and_then(|v| v.parse().ok())
}

fn trace_on() -> bool {
    std::env::var("LUNIX_EXIT2_TRACE").is_ok_and(|v| v == "1")
}

fn seed_base() -> u64 {
    std::env::var("LUNIX_EXIT2_SEED_BASE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Where a replay stops being the model's: what the cell reports on top of the
/// counts of the real side.
#[derive(Default, Debug)]
struct Tally {
    paths: u64,
    steps: u64,
    compares: u64,
    attaches: u64,
    refused: u64,
    landed: u64,
    fenced: u64,
    final_cuts: u64,
    kinds: BTreeMap<&'static str, u64>,
}

impl Tally {
    fn add(&mut self, c: Counts, actions: &[Action]) {
        self.paths += 1;
        self.steps += c.steps;
        self.compares += c.compares;
        self.attaches += c.attaches;
        self.refused += c.refused_attaches;
        self.landed += c.commits_landed;
        self.fenced += c.fenced;
        self.final_cuts += c.final_cuts;
        for a in actions {
            let (_, name, args) = action_parts(a);
            let name = if name == "Acquire" && args.first() == Some(&1) {
                "AcquireSteal"
            } else {
                name
            };
            *self.kinds.entry(name).or_default() += 1;
        }
    }
}

/// Replays `actions` of `model` on a fresh real world: through a trace, read
/// back from its JSON, comparing the real bucket with the trace's after every
/// step. `hook(step, sut)` runs after the step's real effect and before the
/// comparison (the negative controls tamper there).
fn replay(
    model: &LunixModel,
    actions: &[Action],
    tag: &str,
    cfg: Cfg,
    seed: u64,
    hook: &dyn Fn(usize, &Sut),
) -> Result<Counts, Disagree> {
    let bad = |step: usize, what: String| Disagree {
        step,
        action: String::new(),
        what,
    };
    let trace = Trace::from_actions(model, actions).map_err(|e| bad(0, format!("trace: {e}")))?;
    let trace =
        Trace::from_json(&trace.to_json()).map_err(|e| bad(0, format!("trace json: {e}")))?;
    trace
        .verify(model)
        .map_err(|e| bad(0, format!("trace verify: {e}")))?;
    let acts = trace
        .actions()
        .map_err(|e| bad(0, format!("trace actions: {e}")))?;
    let t_start = Instant::now();
    let mut sut = Sut::new(tag, cfg.0, cfg.1, seed);
    let mut s = model.init_states()[0];
    for (i, a) in acts.iter().enumerate() {
        let Some(after) = model.next_state(&s, *a) else {
            sut.teardown();
            return Err(Disagree {
                step: i,
                action: format!("{a:?}"),
                what: "the model refuses the step of its own trace".to_owned(),
            });
        };
        let step = &trace.steps[i];
        if trace_on() {
            eprintln!("[{tag}] +{:?} step {i} {a:?}", t_start.elapsed());
        }
        let r = sut
            .apply(*a, &s, &after)
            .map(|()| hook(i, &sut))
            .and_then(|()| sut.compare(&step.bucket));
        if let Err(what) = r {
            if trace_on() {
                eprintln!("[{tag}] step {i} {a:?} disagrees: {what}");
            }
            sut.teardown();
            return Err(Disagree {
                step: i,
                action: format!("{a:?}"),
                what,
            });
        }
        s = after;
    }
    let counts = sut.counts;
    sut.finish(tag);
    Ok(counts)
}

/// One iteration: a failure prints the seed and how to rerun it, then unwinds.
fn iteration<T>(cell: &str, tag: &str, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(e) => {
            eprintln!(
                "X2 conformance {cell} FAILED: iteration [{tag}]; rerun: LUNIX_EXIT2_SEED_BASE=<seed> cargo test --release -p lunixd --features testsupport --test exit2_conformance -- {cell}"
            );
            resume_unwind(e);
        }
    }
}

// ------------------------------------------------------------ sampled paths

fn configs() -> Vec<(&'static str, Params)> {
    vec![
        ("normal", Params::normal()),
        ("steal", Params::steal()),
        ("procs", Params::family(Family::Procs)),
    ]
}

#[test]
fn conformance_sampled_paths() {
    let t0 = Instant::now();
    let per_config: u64 = if full() { 67 } else { 3 };
    let want = per_config * 3;
    let mut tally = Tally::default();
    let mut n = 0u64;
    for (name, p) in configs() {
        let model = LunixModel::new(p);
        for k in 0..per_config {
            let seed = seed_base() + n + 1;
            if only_seed().is_some_and(|o| o != seed) {
                n += 1;
                continue;
            }
            let cfg = CONFIGS[usize::try_from(n % 6).expect("small")];
            let actions = sample(&model, seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 60);
            let tag = format!("conf-{name}-{k}-s{seed}");
            let counts = iteration("sampled_paths", &tag, || {
                replay(&model, &actions, &tag, cfg, seed, &|_, _| {})
                    .unwrap_or_else(|d| panic!("{tag} {cfg:?}: {d}\npath: {actions:?}"))
            });
            assert!(!actions.is_empty(), "{tag}: an empty path replays nothing");
            tally.add(counts, &actions);
            n += 1;
        }
    }
    println!(
        "X2 conformance sampled paths: {} paths (expected {want}), {} steps, {} buckets compared, {} attaches ({} refused by a rival), {} commit PUTs landed, {} owners fenced, {} final FULLs cut by a clean close, full {}, {:?}\n  steps by kind: {:?}",
        tally.paths,
        tally.steps,
        tally.compares,
        tally.attaches,
        tally.refused,
        tally.landed,
        tally.fenced,
        tally.final_cuts,
        full(),
        t0.elapsed(),
        tally.kinds
    );
    if only_seed().is_some() {
        return;
    }
    assert_eq!(tally.paths, want, "the iteration count");
    assert!(
        tally.steps >= want * 4 && tally.compares == tally.steps,
        "every step is compared"
    );
    for kind in [
        "Acquire", "EpochPut", "Write", "Full", "Publish", "LandPub", "Tick",
    ] {
        assert!(
            tally.kinds.get(kind).copied().unwrap_or(0) > 0,
            "the sampled paths never took a {kind} step: {:?}",
            tally.kinds
        );
    }
    if full() {
        for kind in ["AcquireSteal", "Release", "Crash", "Restart"] {
            assert!(
                tally.kinds.get(kind).copied().unwrap_or(0) > 0,
                "the full run's paths never took a {kind} step: {:?}",
                tally.kinds
            );
        }
        assert!(tally.fenced > 0, "no owner was fenced in the whole run");
    }
}

// ----------------------------------------------------------- counterexamples

/// The bounds a mutant is checked at (those of `lunix-model/tests/common`).
fn mutant_bounds(m: Mutant) -> Params {
    let a = Params::gate_two();
    match m {
        Mutant::DedupOldEpochUnmarked => Params {
            slots: 6,
            renew_max: 0,
            crash_max: 0,
            ..a
        },
        Mutant::OrphanGcBeforeEpoch => Params {
            slots: 4,
            renew_max: 0,
            crash_max: 0,
            cut_max: 1,
            backlog: 1,
            ..a
        },
        Mutant::EpochFromLeaseOnly => Params {
            emax: 4,
            ..Params::family(Family::LeaseAndTip)
        },
        Mutant::RollbackUnchecked => Params::family(Family::LeaseAndTip),
        Mutant::CommitDeleteNewestConfig => Params::family(Family::LostResponses),
        _ => a,
    }
    .with_mutant(m)
}

/// The counterexample of `m`: the checker's path to the property the mutant
/// is named for.
fn counterexample(m: Mutant, cap: Duration) -> Option<Vec<Action>> {
    let name = m.invariant();
    let c = LunixModel::new(mutant_bounds(m))
        .checker()
        .threads(4)
        .finish_when(HasDiscoveries::AllOf(BTreeSet::from([name])))
        .timeout(cap)
        .spawn_bfs()
        .join();
    c.discoveries().get(name).map(|p| p.clone().into_actions())
}

/// How a counterexample went on the real side.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The correct model's prefix replayed, and the step the mutant needed was
    /// refused by the real code as by the correct model.
    ReplayedAndRefused(usize),
    /// Every step is enabled in the correct model (the mutant changes an
    /// effect, not a guard) and the whole path replayed.
    ReplayedWhole(usize),
    /// A step of the prefix is outside what the real side replays.
    Unsupported(String),
    /// The correct model refuses a step the real side cannot be asked to
    /// attempt; the prefix before it replayed.
    PrefixOnly(usize, String),
}

/// Replays the counterexample `path` of a mutant on the **correct** model: the
/// steps it enables are replayed with the real bucket compared after each, and
/// the first step it refuses is attempted on the real side when that is an
/// acquire (which must be refused too).
fn replay_counterexample(m: Mutant, path: &[Action], cfg: Cfg, seed: u64) -> Verdict {
    let correct = LunixModel::new(Params {
        mutant: None,
        ..mutant_bounds(m)
    });
    let mut s = correct.init_states()[0];
    let mut prefix: Vec<Action> = Vec::new();
    let mut refused = None;
    // The real attach does its acquire and reconcile (and the EPOCH PUT and its
    // install) as one: the step the model needs next is brought up to follow
    // its trigger when the path has it later (and the correct model enables it
    // there).
    let mut path: Vec<Action> = path.to_vec();
    let mut at = 0;
    while at < path.len() {
        let a = path[at];
        if let Some(n) = correct.next_state(&s, a) {
            if let Some(f) = must_follow(a, &n) {
                if path.get(at + 1) != Some(&f) {
                    if let Some(k) = path[at + 1..].iter().position(|x| *x == f) {
                        let moved = path.remove(at + 1 + k);
                        path.insert(at + 1, moved);
                    }
                }
            }
            s = n;
        } else {
            break;
        }
        at += 1;
    }
    let path = &path[..];
    let mut s = correct.init_states()[0];
    for a in path {
        if !replayable(&correct, &s, *a) {
            return Verdict::Unsupported(format!("{a:?} (step {})", prefix.len()));
        }
        match correct.next_state(&s, *a) {
            Some(n) => {
                if let Some(f) = must_follow(*a, &n) {
                    if path.get(prefix.len() + 1) != Some(&f) {
                        return Verdict::Unsupported(format!(
                            "{a:?} not followed by {f:?} (step {})",
                            prefix.len()
                        ));
                    }
                }
                prefix.push(*a);
                s = n;
            }
            None => {
                refused = Some(*a);
                break;
            }
        }
    }
    let tag = format!("conf-cx-{}", m.name());
    let model = &correct;
    let counts = iteration("counterexamples", &tag, || {
        replay(model, &prefix, &tag, cfg, seed, &|_, _| {})
            .unwrap_or_else(|d| panic!("{tag}: {d}\nprefix: {prefix:?}"))
    });
    let _ = counts;
    match refused {
        None => Verdict::ReplayedWhole(prefix.len()),
        Some(a @ Action::Acquire(..)) => {
            // The real attach must be refused as well: replay the prefix with
            // the acquire, which the correct model refuses, taken as a no-op
            // of the bucket (the replay's comparison then demands that the
            // real bucket did not change).
            let r = probe_refused_acquire(model, &prefix, a, &tag, cfg, seed);
            match r {
                Ok(()) => Verdict::ReplayedAndRefused(prefix.len()),
                Err(e) => panic!("{tag}: the real side took {a:?} the correct model refuses: {e}"),
            }
        }
        Some(a) => Verdict::PrefixOnly(prefix.len(), format!("{a:?}")),
    }
}

fn probe_refused_acquire(
    model: &LunixModel,
    prefix: &[Action],
    a: Action,
    tag: &str,
    cfg: Cfg,
    seed: u64,
) -> Result<(), String> {
    let trace = Trace::from_actions(model, prefix).map_err(|e| e.to_string())?;
    let mut sut = Sut::new(&format!("{tag}-probe"), cfg.0, cfg.1, seed);
    let mut s = model.init_states()[0];
    for (i, p) in prefix.iter().enumerate() {
        let after = model.next_state(&s, *p).ok_or("prefix")?;
        sut.apply(*p, &s, &after)?;
        sut.compare(&trace.steps[i].bucket)?;
        s = after;
    }
    let want = lunix_model::trace::bucket_view(&s);
    let r = sut
        .apply(a, &s, &s)
        .and_then(|()| sut.compare(&want))
        .and_then(|()| {
            sut.attach_refused(a)
                .then_some(())
                .ok_or_else(|| "the attach was not refused".to_owned())
        });
    sut.teardown();
    r
}

#[test]
fn conformance_counterexamples() {
    let t0 = Instant::now();
    let all: Vec<Mutant> = if full() {
        Mutant::ALL.to_vec()
    } else {
        vec![Mutant::NoSkewAllowance]
    };
    let cap = if full() {
        Duration::from_secs(30 * 60)
    } else {
        Duration::from_secs(300)
    };
    let mut table: Vec<(&'static str, String)> = Vec::new();
    let (mut replayed, mut refused_ok) = (0usize, 0usize);
    for (i, m) in all.iter().enumerate() {
        let path = counterexample(*m, cap)
            .unwrap_or_else(|| panic!("the checker found no counterexample for {}", m.name()));
        let cfg = CONFIGS[i % 6];
        let v = replay_counterexample(
            *m,
            &path,
            cfg,
            seed_base() + 1000 + u64::try_from(i).expect("small"),
        );
        match &v {
            Verdict::ReplayedWhole(_) | Verdict::ReplayedAndRefused(_) => replayed += 1,
            _ => {}
        }
        if matches!(v, Verdict::ReplayedAndRefused(_)) {
            refused_ok += 1;
        }
        table.push((m.name(), format!("{v:?}, {} steps", path.len())));
    }
    println!(
        "X2 conformance counterexamples: {} mutants (expected {}), {} replayed to the end or to a refusal, {} of them refused by the real attach, full {}, {:?}",
        table.len(),
        all.len(),
        replayed,
        refused_ok,
        full(),
        t0.elapsed()
    );
    for (n, v) in &table {
        println!("  {n}: {v}");
    }
    assert_eq!(table.len(), all.len(), "the iteration count");
    assert!(
        replayed > 0,
        "no counterexample replayed: the cell proves nothing"
    );
}

// ---------------------------------------------------------- negative controls

fn directed_no_skew() -> (LunixModel, Vec<Action>) {
    // The mutant takes the lease at the deadline, the allowance left out; the
    // real attach waits for the allowance as well.
    let model = LunixModel::new(Params::normal().with_mutant(Mutant::NoSkewAllowance));
    let mut v = vec![
        Action::Acquire(0, false, 0),
        Action::Reconcile(0),
        Action::EpochPut(0),
        Action::EpochInstall(0),
        Action::Crash(0),
    ];
    v.extend([Action::Tick; 3]);
    v.extend([Action::Acquire(1, false, 0), Action::Reconcile(1)]);
    (model, v)
}

/// A model with a rule removed (the skew allowance) takes the lease a tick
/// early: the real attach refuses, and the replay is red at that step.
#[test]
fn control_a_rule_removed_from_the_model_turns_the_replay_red() {
    let (model, v) = directed_no_skew();
    let r = replay(&model, &v, "conf-ctl-skew", CONFIGS[1], 7, &|_, _| {});
    let d = r.expect_err("the mutant model's early takeover must disagree");
    assert_eq!(d.step, 8, "{d}");
    assert!(d.what.contains("lease"), "{d}");
    // The same path on the correct model with the extra tick agrees.
    let ok = LunixModel::new(Params::normal());
    let mut v = v;
    v.insert(8, Action::Tick);
    replay(&ok, &v, "conf-ctl-skew-ok", CONFIGS[1], 7, &|_, _| {})
        .unwrap_or_else(|d| panic!("the control's twin on the correct model: {d}"));
}

fn short_path() -> (LunixModel, Vec<Action>) {
    (
        LunixModel::new(Params::normal()),
        vec![
            Action::Acquire(0, false, 0),
            Action::Reconcile(0),
            Action::EpochPut(0),
            Action::EpochInstall(0),
            Action::Write(0),
            Action::Full(0, 0, true),
            Action::Upload(0, 0),
            Action::Publish(0),
            Action::LandPub(0, true),
        ],
    )
}

/// A commit lost behind the cell's back (the newest one removed) is red.
#[test]
fn control_a_lost_commit_turns_the_replay_red() {
    let (model, v) = short_path();
    let r = replay(&model, &v, "conf-ctl-lost", CONFIGS[0], 8, &|i, sut| {
        if i == 8 {
            let key = sut
                .w
                .two
                .bucket()
                .image()
                .objects()
                .map(|(k, _)| k.to_owned())
                .filter(|k| {
                    lunixd::testsupport::KeyKind::of(k) == lunixd::testsupport::KeyKind::Commits
                })
                .max()
                .expect("a commit");
            sut.w.raw_delete(&key);
        }
    });
    let d = r.expect_err("a lost commit must disagree");
    assert_eq!(d.step, 8, "{d}");
    assert!(d.what.contains("commits"), "{d}");
}

/// A lease overwritten behind the cell's back (the add's, older) is red.
#[test]
fn control_a_replaced_lease_turns_the_replay_red() {
    let (model, v) = short_path();
    let r = replay(&model, &v, "conf-ctl-lease", CONFIGS[2], 9, &|i, sut| {
        if i == 3 {
            // The lease released in place: the model's lease is not.
            let mut l = sut.w.lease_object().expect("a lease");
            l.released = true;
            let out = sut.w.meta.seal_lease(&l).expect("sealed");
            sut.w.operator_put_lease(out);
        }
    });
    let d = r.expect_err("a changed lease must disagree");
    assert_eq!(d.step, 3, "{d}");
    assert!(d.what.contains("lease"), "{d}");
}

/// The replay itself agrees on the directed path the controls tamper with.
#[test]
fn conformance_directed_publish_path() {
    let (model, v) = short_path();
    let counts = replay(&model, &v, "conf-directed", CONFIGS[1], 5, &|_, _| {})
        .unwrap_or_else(|d| panic!("{d}"));
    assert_eq!(counts.steps, 9);
    assert_eq!(counts.compares, 9);
    assert_eq!(counts.commits_landed, 1);
}
