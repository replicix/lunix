//! Sampled paths of the model that the real side can replay.
//!
//! The real attach is one call, so the model steps it splits into are tied
//! together here: `Acquire` is followed at once by `Reconcile` (the real
//! reconcile runs inside the attach, before the EPOCH write), and a successful
//! `EpochPut` by `EpochInstall`. Between `Reconcile` and `EpochPut` any other
//! step may come (the real attach is parked at the claim's `epoch.before_put`
//! point). A path that holds back from a rule below is a path the real side
//! cannot follow, not a path the model forbids:
//!
//! * no renewal, self-fence, lost response, lease delete, stale reconcile,
//!   detach of a fenced owner, pause or collector step (lease renewal and GC
//!   timing are not scriptable on the stack; the lease and publish cells of
//!   `lunix-sync` and X2 cover them);
//! * `Tick` only while every running owner stays inside its validity (the real
//!   renewer would write a lease the model did not);
//! * `Release` only when no other owner runs and nothing is in flight (the
//!   stack's clean close cuts a final FULL the model's step has no counterpart
//!   of: a claim, a parked PUT or a live owner would meet it);
//! * `Crash` only of an owner that has nothing unpublished and no write the
//!   journal still holds, and only while no other owner runs (a kill moves
//!   the shared clock by the renewer's sleep).

use lunix_model::state::Phase;
use lunix_model::{Action, LunixModel, State};
use stateright::Model;

use lunixd::testsupport::TestRng;

/// True when the real side can take `a` in state `s`.
pub fn replayable(m: &LunixModel, s: &State, a: Action) -> bool {
    match a {
        Action::Tick => s.owners.iter().all(|w| match w.phase {
            Phase::Claiming | Phase::Live | Phase::Fencing => s.t + 1 < w.vu,
            _ => true,
        }),
        Action::Acquire(..)
        | Action::Reconcile(_)
        | Action::EpochPut(_)
        | Action::EpochInstall(_)
        | Action::Write(_)
        | Action::Full(..)
        | Action::Upload(..)
        | Action::Publish(_)
        | Action::Restart(_)
        | Action::LandOldPub(_) => true,
        // The stack's clean close cuts a final FULL the model's `Release` has
        // no step for (see `Sut::release`). It must not meet a claim, a
        // request in flight or a live owner whose chain stops short of it.
        Action::Release(o) => (0..m.p.owners).all(|x| {
            let w = s.ow(x);
            w.pinf.is_none()
                && w.zp.is_none()
                && (x == o || matches!(w.phase, Phase::Idle | Phase::Dead | Phase::Fenced))
        }),
        Action::LandPub(o, seen) => seen || !s.ow(o).runs(),
        Action::Crash(o) => {
            let w = s.ow(o);
            let others_run = (0..m.p.owners)
                .filter(|x| *x != o)
                .any(|x| s.ow(x).phase != Phase::Idle && s.ow(x).phase != Phase::Dead);
            w.ltip == w.pubtip && !w.jdirty && !others_run
        }
        Action::Pause(_)
        | Action::Resume(_)
        | Action::Renew(..)
        | Action::SelfFence(_)
        | Action::PublishAhead(_)
        | Action::LandGc(..)
        | Action::Mark(_)
        | Action::Delete(..)
        | Action::Orphan(..)
        | Action::DelCommit(_)
        | Action::Evict(..)
        | Action::Reference(..)
        | Action::LandOldGc(_)
        | Action::LandCDel(_)
        | Action::EpochPutLost(_)
        | Action::AcquireLost(..)
        | Action::RenewLost(..)
        | Action::Detach(_)
        | Action::ReconcileStale(..)
        | Action::LeaseDelete
        | Action::AcquireReadBack(_) => false,
    }
}

fn step(m: &LunixModel, s: &State, a: Action) -> Option<State> {
    m.next_state(s, a)
}

/// The step the real attach forces next, given the step `a` that led to `n`:
/// the reconcile after an acquire (or after a claim that must reconcile again),
/// the install after a created EPOCH, and the next EPOCH attempt after an
/// attempt that only adopted a lower-epoch EPOCH (the real claim walks every
/// occupant of the chain in the one attempt, so the model's attempts are
/// taken together: see `Sut::epoch_put`).
pub fn must_follow(a: Action, n: &State) -> Option<Action> {
    if let Some(f) = forced(n) {
        return Some(f);
    }
    if let Action::EpochPut(o) = a {
        let w = n.ow(o);
        if w.phase == Phase::Claiming && w.reconciled && w.ep_slot.is_none() {
            return Some(Action::EpochPut(o));
        }
    }
    None
}

/// The owner (if any) left with a reconcile still to run, or with an EPOCH to
/// install.
pub fn forced(s: &State) -> Option<Action> {
    for (o, w) in (0u8..).zip(s.owners.iter()) {
        if w.phase == Phase::Claiming && !w.reconciled {
            return Some(Action::Reconcile(o));
        }
        if w.phase == Phase::Claiming && w.ep_slot.is_some() {
            return Some(Action::EpochInstall(o));
        }
    }
    None
}

/// One path of at most `max_len` steps from the initial state.
pub fn sample(m: &LunixModel, seed: u64, max_len: usize) -> Vec<Action> {
    let mut rng = TestRng::new(seed | 1);
    let mut s = m.init_states()[0];
    let mut out: Vec<Action> = Vec::new();
    while out.len() < max_len {
        let next = if let Some(a) = out.last().and_then(|l| must_follow(*l, &s)) {
            step(m, &s, a).map(|n| (a, n))
        } else {
            let mut acts = Vec::new();
            m.actions(&s, &mut acts);
            let cands: Vec<(Action, State)> = acts
                .into_iter()
                .filter(|a| replayable(m, &s, *a))
                .filter_map(|a| step(m, &s, a).map(|n| (a, n)))
                .filter(|(a, n)| {
                    // A step that must be followed has its follower enabled.
                    must_follow(*a, n).is_none_or(|f| step(m, n, f).is_some())
                })
                .collect();
            if cands.is_empty() {
                break;
            }
            // A tick is one candidate among many; weight the others up so that
            // paths do real work between two ticks.
            let weighted: Vec<&(Action, State)> = cands
                .iter()
                .flat_map(|c| {
                    let w = if c.0 == Action::Tick { 1 } else { 3 };
                    std::iter::repeat_n(c, w)
                })
                .collect();
            let pick = usize::try_from(rng.below(u64::try_from(weighted.len()).expect("small")))
                .expect("below the candidate count");
            let (a, n) = weighted[pick];
            Some((*a, *n))
        };
        let Some((a, n)) = next else { break };
        out.push(a);
        s = n;
    }
    out
}
