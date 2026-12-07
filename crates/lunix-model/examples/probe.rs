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
    // Switches: NARROW=1 starts with every M2b switch off; each of OWN,
    // DEDUPEV, PROCS, LOST, CDEL, FDET, GONE, STALE then sets its switch.
    if knob("NARROW", 0) != 0 {
        p = p.narrow();
    }
    p.own_record = knob("OWN", i64::from(p.own_record)) != 0;
    p.dedup_evicted = knob("DEDUPEV", i64::from(p.dedup_evicted)) != 0;
    p.procs = knob("PROCS", i64::from(p.procs)) != 0;
    p.lost_resp = knob("LOST", i64::from(p.lost_resp)) != 0;
    p.cdel_flight = knob("CDEL", i64::from(p.cdel_flight)) != 0;
    p.fenced_detach = knob("FDET", i64::from(p.fenced_detach)) != 0;
    p.lease_gone = knob("GONE", i64::from(p.lease_gone)) != 0;
    p.stale_reads = knob("STALE", i64::from(p.stale_reads)) != 0;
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
    if knob("NAMED", 0) != 0 {
        if let Some(m) = p.mutant {
            b = b.finish_when(HasDiscoveries::AllOf(std::collections::BTreeSet::from([
                m.invariant()
            ])));
        }
    } else if knob("STOP", 0) != 0 {
        b = b.finish_when(HasDiscoveries::AnyFailures);
    }
    if knob("SYM", 0) != 0 {
        b = b.symmetry_fn(lunix_model::symmetry::representative);
    }
    if cap > 0 {
        b = b.target_state_count(cap);
    }
    let started = Instant::now();
    if knob("WALK", 0) != 0 {
        walk(
            p,
            threads,
            secs,
            usize::try_from(knob("LEN", 300)).expect("positive"),
        );
        return;
    }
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

/// Random walks with fixed seeds (thread `k` uses the xorshift seeds
/// derived from `k + 1`), checking every always-property on every state.
fn walk(p: Params, threads: usize, secs: u64, len: usize) {
    use stateright::Expectation;
    use std::sync::atomic::{AtomicU64, Ordering};
    let model = LunixModel::new(p);
    let props: Vec<_> = model
        .properties()
        .into_iter()
        .filter(|q| q.expectation == Expectation::Always)
        .collect();
    let visited = AtomicU64::new(0);
    let walks = AtomicU64::new(0);
    let bad = std::sync::Mutex::new(Vec::new());
    let deadline = Instant::now() + Duration::from_secs(secs);
    std::thread::scope(|sc| {
        for k in 0..threads {
            let (model, props, visited, walks, bad) = (&model, &props, &visited, &walks, &bad);
            sc.spawn(move || {
                let mut x: u64 = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(k as u64 + 1) | 1;
                let mut next = || {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x
                };
                while Instant::now() < deadline && bad.lock().expect("lock").is_empty() {
                    let mut s = model.init_states()[0];
                    let mut trail = Vec::new();
                    for _ in 0..len {
                        let mut acts = Vec::new();
                        model.actions(&s, &mut acts);
                        let steps: Vec<_> = acts
                            .into_iter()
                            .filter_map(|a| model.next_state(&s, a).map(|n| (a, n)))
                            .collect();
                        if steps.is_empty() {
                            break;
                        }
                        let i = usize::try_from(next() % steps.len() as u64).expect("small");
                        let (a, n) = steps[i];
                        trail.push(a);
                        s = n;
                        visited.fetch_add(1, Ordering::Relaxed);
                        for q in props {
                            if !(q.condition)(model, &s) {
                                bad.lock().expect("lock").push((q.name, trail.clone()));
                            }
                        }
                    }
                    walks.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    let bad = bad.into_inner().expect("lock");
    println!(
        "done walks {} states visited {} violations {}",
        walks.load(Ordering::Relaxed),
        visited.load(Ordering::Relaxed),
        bad.len()
    );
    for (name, trail) in bad.iter().take(3) {
        println!("violation {name}: {trail:?}");
    }
}
