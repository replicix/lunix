//! Shared helpers of the model tests.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use lunix_model::{Action, LunixModel, Mutant, Params, State};
use stateright::{Checker, HasDiscoveries, Model, Path};

/// Checker threads: `LUNIX_MODEL_THREADS`, default 8 (the gate's setting).
pub fn threads() -> usize {
    std::env::var("LUNIX_MODEL_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8)
}

/// What one run found.
pub struct Run {
    pub states: usize,
    pub unique: usize,
    pub depth: usize,
    pub elapsed: Duration,
    pub done: bool,
    pub found: Vec<&'static str>,
    pub paths: Vec<(&'static str, Path<State, Action>)>,
}

/// Runs the model to completion (depth-first, no early stop) within `cap`.
pub fn exhaustive(p: Params, cap: Duration) -> Run {
    let started = Instant::now();
    let c = LunixModel::new(p)
        .checker()
        .threads(threads())
        .symmetry_fn(lunix_model::symmetry::representative)
        .timeout(cap)
        .spawn_dfs()
        .join();
    summarise(&c, started)
}

/// Runs depth-first until `name` is discovered (a counterexample), within
/// `cap`.
pub fn until(p: Params, name: &'static str, cap: Duration) -> Run {
    let started = Instant::now();
    let c = LunixModel::new(p)
        .checker()
        .threads(threads())
        .finish_when(HasDiscoveries::AllOf(BTreeSet::from([name])))
        .timeout(cap)
        .spawn_dfs()
        .join();
    summarise(&c, started)
}

fn summarise(c: &impl Checker<LunixModel>, started: Instant) -> Run {
    let mut paths: Vec<_> = c.discoveries().into_iter().collect();
    paths.sort_by_key(|(n, _)| *n);
    Run {
        states: c.state_count(),
        unique: c.unique_state_count(),
        depth: c.max_depth(),
        elapsed: started.elapsed(),
        done: c.is_done(),
        found: paths.iter().map(|(n, _)| *n).collect(),
        paths,
    }
}

/// The always-properties of the model that must have no discovery and the
/// sometimes-properties that must have one.
pub fn expectations(p: Params) -> (Vec<&'static str>, Vec<&'static str>) {
    use stateright::Expectation;
    let mut always = vec![];
    let mut sometimes = vec![];
    for prop in LunixModel::new(p).properties() {
        match prop.expectation {
            Expectation::Sometimes => sometimes.push(prop.name),
            Expectation::Always | Expectation::Eventually => always.push(prop.name),
        }
    }
    (always, sometimes)
}

/// Asserts the gate for a correct model: complete, no counterexample, every
/// reachability property has an example.
pub fn assert_gate(p: Params, run: &Run) {
    let (always, sometimes) = expectations(p);
    assert!(run.done, "the run did not finish: {} states", run.states);
    for name in always {
        assert!(
            !run.found.contains(&name),
            "counterexample for {name}:\n{}",
            run.paths
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, path)| format!("{path:?}"))
                .unwrap_or_default()
        );
    }
    for name in sometimes {
        assert!(run.found.contains(&name), "no example for {name}");
    }
}

pub fn report(label: &str, run: &Run) {
    eprintln!(
        "{label}: states generated {} unique {} depth {} time {:.1}s done {}",
        run.states,
        run.unique,
        run.depth,
        run.elapsed.as_secs_f64(),
        run.done
    );
}

pub fn every_mutant() -> [Mutant; 15] {
    Mutant::ALL
}

/// A tiny deterministic generator for sampled paths.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// The bounds a mutant is checked at: bound A, except where its counterexample
/// needs more slots than bound A can complete with, or fewer budgets (lead
/// decision 2026-12-06: a smaller bound named per mutant).
pub fn mutant_bounds(m: Mutant) -> Params {
    let a = Params::gate_two();
    match m {
        // A tenure ends gracefully, then two more tenures: six slots.
        Mutant::DedupOldEpochUnmarked => Params {
            slots: 6,
            renew_max: 0,
            crash_max: 0,
            ..a
        },
        // A zombie's commit races a claimant's delete: no renewals, crashes.
        Mutant::OrphanGcBeforeEpoch => Params {
            slots: 4,
            renew_max: 0,
            crash_max: 0,
            cut_max: 1,
            backlog: 1,
            ..a
        },
        _ => a,
    }
    .with_mutant(m)
}
