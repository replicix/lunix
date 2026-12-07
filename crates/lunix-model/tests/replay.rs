//! M2 gate: counterexamples and sampled paths serialise to a `Trace` JSON that
//! reads back identically and replays to the same bucket states.

mod common;

use std::time::Duration;

use common::{mutant_bounds, until, Rng};
use lunix_model::{Action, Family, LunixModel, Mutant, Params, Trace};
use stateright::Model;

fn roundtrip(model: &LunixModel, actions: &[Action]) {
    let trace = Trace::from_actions(model, actions).expect("the actions are enabled in order");
    let text = trace.to_json();
    let back = Trace::from_json(&text).expect("a written trace reads back");
    assert_eq!(trace, back, "round trip");
    back.verify(model)
        .expect("a read trace replays to the same buckets");
}

fn sample(model: &LunixModel, seed: u64, len: usize) -> Vec<Action> {
    let mut rng = Rng(seed | 1);
    let mut state = model.init_states()[0];
    let mut out = Vec::new();
    for _ in 0..len {
        let mut acts = Vec::new();
        model.actions(&state, &mut acts);
        let steps: Vec<_> = acts
            .into_iter()
            .filter_map(|a| model.next_state(&state, a).map(|n| (a, n)))
            .collect();
        if steps.is_empty() {
            break;
        }
        let pick = usize::try_from(rng.next() % u64::try_from(steps.len()).expect("small"))
            .expect("below the step count");
        let (a, n) = steps[pick];
        out.push(a);
        state = n;
    }
    out
}

#[test]
fn trace_roundtrip_sampled_paths() {
    let mut configs = vec![Params::gate_two(), Params::steal(), Params::normal()];
    configs.extend(Family::ALL.iter().map(|f| Params::family(*f)));
    for p in configs {
        let model = LunixModel::new(p);
        let mut longest = 0;
        for seed in 1..=200u64 {
            let actions = sample(&model, seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 120);
            longest = longest.max(actions.len());
            roundtrip(&model, &actions);
        }
        assert!(
            longest > 10,
            "the sampled paths are too short to mean anything"
        );
    }
}

#[test]
#[ignore = "runs every mutant to its counterexample; run with --release -- --ignored"]
fn trace_roundtrip_counterexamples() {
    for m in Mutant::ALL {
        let p = mutant_bounds(m);
        let run = until(p, m.invariant(), Duration::from_secs(30 * 60));
        let (_, path) = run
            .paths
            .iter()
            .find(|(n, _)| *n == m.invariant())
            .unwrap_or_else(|| panic!("no counterexample for {}", m.name()));
        let model = LunixModel::new(p);
        let trace = Trace::from_path(&model, path).expect("a checker path replays");
        assert!(!trace.steps.is_empty());
        roundtrip(&model, &path.clone().into_actions());
    }
}
