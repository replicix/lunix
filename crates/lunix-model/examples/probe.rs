//! Runs one configuration of the model with progress output; the knobs are
//! environment variables (see `knob`). Used to size the bounds and to produce
//! the run times of the report.

use std::time::{Duration, Instant};

use lunix_model::{LunixModel, Mutant, Params};
use stateright::{Checker, HasDiscoveries, Model};

fn knob(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn small(name: &str, default: i64) -> u8 {
    u8::try_from(knob(name, default)).expect("a small number")
}

fn main() {
    let steal = knob("STEAL", 0) != 0;
    let mut p = if steal {
        Params::steal()
    } else {
        Params::normal()
    };
    p.owners = small("OWNERS", i64::from(p.owners));
    p.slots = small("SLOTS", i64::from(p.slots));
    p.tmax = i8::try_from(knob("TMAX", i64::from(p.tmax))).expect("small");
    p.emax = small("EMAX", i64::from(p.emax));
    p.obj = small("OBJ", i64::from(p.obj));
    p.backlog = small("BACKLOG", i64::from(p.backlog));
    p.renew_max = small("RENEWS", i64::from(p.renew_max));
    p.cut_max = small("CUTS", i64::from(p.cut_max));
    p.crash_max = small("CRASHES", i64::from(p.crash_max));
    p.track = knob("TRACK", 0) != 0;
    p.pause = knob("PAUSE", 0) != 0;
    let mutant = knob("MUTANT", -1);
    if let Ok(i) = usize::try_from(mutant) {
        p.mutant = Mutant::ALL.get(i).copied();
    }
    let cap = usize::try_from(knob("CAP", 0)).expect("positive");
    let secs = u64::try_from(knob("SECS", 600)).expect("positive");
    let threads = usize::try_from(knob("THREADS", 8)).expect("positive");
    let bfs = knob("BFS", 0) != 0;
    eprintln!("params {p:?} cap {cap} secs {secs} threads {threads} bfs {bfs}");
    let mut b = LunixModel::new(p)
        .checker()
        .threads(threads)
        .timeout(Duration::from_secs(secs));
    let depth = usize::try_from(knob("DEPTH", 0)).expect("positive");
    if depth > 0 {
        b = b.target_max_depth(depth);
    }
    if knob("STOP", 0) != 0 {
        b = b.finish_when(HasDiscoveries::AnyFailures);
    }
    if knob("SYM", 0) != 0 {
        b = b.symmetry_fn(lunix_model::symmetry::representative);
    }
    if cap > 0 {
        b = b.target_state_count(cap);
    }
    let started = Instant::now();
    if bfs {
        watch(b.spawn_bfs(), started);
    } else {
        watch(b.spawn_dfs(), started);
    }
}

fn watch(c: impl Checker<LunixModel>, started: Instant) {
    while !c.is_done() {
        std::thread::sleep(Duration::from_secs(10));
        eprintln!(
            "{:>6.0}s generated {} unique {} depth {} found {}",
            started.elapsed().as_secs_f64(),
            c.state_count(),
            c.unique_state_count(),
            c.max_depth(),
            c.discoveries().len()
        );
    }
    let mut names: Vec<_> = c.discoveries().into_keys().collect();
    names.sort_unstable();
    let model = c.model();
    for (name, path) in c.discoveries() {
        if name.starts_with("I") || name.starts_with("L3_") {
            println!("counterexample {name}:");
            let last = *path.last_state();
            for (i, (s, a)) in path.into_vec().into_iter().enumerate() {
                println!("  {i:>3} t={} {a:?}", s.t);
            }
            println!("  final: {last:#?}");
        }
    }
    let _ = model;
    println!(
        "done {} generated {} unique {} depth {} time {:.1}s found {names:?}",
        c.is_done(),
        c.state_count(),
        c.unique_state_count(),
        c.max_depth(),
        started.elapsed().as_secs_f64()
    );
}
