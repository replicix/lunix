//! M6 gate: the model's F4 (partition) and F5 (pause) traces replay on the real
//! code, with the model's owner phase, the owner's `valid_until` and the lease
//! object compared after **every** step.
//!
//! One model tick is 10 s on the owners' clocks (ttl 3 ticks = 30 s, allowance
//! 1 tick = 10 s, grace 1 tick = 10 s). The model takes a lease when
//! `wall >= deadline + allowance`, the code when `wall > deadline +
//! allowance`: an acquirer that takes another owner's lease gets a clock 1 ms
//! ahead, which makes the two agree on every whole tick. The model changes a
//! phase only when a step says so (`SelfFence`, `Renew`), the code derives it
//! from the clock on every read, so between steps the code may be **ahead**
//! of the model (never behind) and after the acting step they are equal.

mod chain_common;
mod lease_common;

use std::sync::Arc;
use std::time::Duration;

use lease_common::*;
use lunix_format::{CryptoMode, TimeMs};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_model::state::Phase;
use lunix_model::{Action as A, LunixModel, Params, State};
use lunix_sync::chain::Claimed;
use lunix_sync::lease::{AcquireMode, Authority, LeaseConfig, Owner};
use stateright::Model;

const TICK_MS: u64 = 10_000;

struct Real {
    rig: Rig,
    hosts: Vec<Host>,
    clocks: Vec<Arc<ManualClock>>,
    auth: Vec<Option<Authority>>,
    claimed: Vec<Option<Claimed>>,
}

impl Real {
    fn new(mode: CryptoMode, owners: usize) -> Self {
        let rig = Rig::new(mode);
        let hosts = (0..owners).map(|i| rig.host(&format!("h{i}"))).collect();
        Self {
            rig,
            hosts,
            clocks: (0..owners)
                .map(|_| Arc::new(ManualClock::new(TimeMs(BASE_WALL))))
                .collect(),
            auth: (0..owners).map(|_| None).collect(),
            claimed: (0..owners).map(|_| None).collect(),
        }
    }

    fn cfg() -> LeaseConfig {
        LeaseConfig {
            ttl: secs(30),
            renew: secs(1),
            skew_allowance: secs(10),
            fence_grace: secs(10),
        }
    }

    fn set_wall(&self, o: usize, ticks: i64, bias_ms: u64) {
        let ms =
            i64::try_from(BASE_WALL).expect("fits") + ticks * i64::try_from(TICK_MS).expect("fits");
        self.clocks[o].set_wall(TimeMs(u64::try_from(ms).expect("positive") + bias_ms));
    }

    fn step(&mut self, before: &State, a: A) {
        let t = i64::from(before.t);
        match a {
            A::Tick => self
                .clocks
                .iter()
                .for_each(|c| c.advance(Duration::from_millis(TICK_MS))),
            A::Acquire(o, steal, off) => {
                let o = usize::from(o);
                let takeover = before
                    .bucket
                    .lease
                    .is_some_and(|l| usize::from(l.owner) != o);
                self.set_wall(o, t + i64::from(off), u64::from(takeover));
                let clock: Arc<dyn Clock> = self.clocks[o].clone();
                let acq = lunix_sync::lease::Acquirer::new(
                    self.hosts[o].backend.clone(),
                    self.rig.vol.crypto.meta().clone(),
                    clock,
                    chain_common::volume_uuid(),
                    Owner {
                        host: format!("h{o}"),
                        cluster: String::new(),
                    },
                    Self::cfg(),
                );
                let w = before.ow(u8::try_from(o).expect("small"));
                let mode = if steal {
                    AcquireMode::Steal
                } else {
                    AcquireMode::Normal
                };
                let got = acq
                    .acquire(
                        floor(u64::from(before.chain_epoch()), u64::from(w.pin_epoch)),
                        mode,
                        self.hosts[o].own.clone(),
                        &self.hosts[o].audit,
                    )
                    .unwrap_or_else(|e| {
                        panic!("step {a:?}: the model takes the lease, the code does not: {e}")
                    });
                self.auth[o] = Some(got);
            }
            A::Renew(o, off) => {
                let o = usize::from(o);
                self.set_wall(o, t + i64::from(off), 0);
                let r = self.auth[o]
                    .as_ref()
                    .expect("an attached owner")
                    .renew_once();
                eprintln!("renew by {o}: {r:?}");
            }
            A::EpochPut(o) => {
                let o = usize::from(o);
                let a = self.auth[o].as_ref().expect("attached");
                self.claimed[o] = Some(self.rig.claim(&self.hosts[o], a));
            }
            A::EpochInstall(o) => {
                let o = usize::from(o);
                let a = self.auth[o].as_ref().expect("attached");
                a.confirm(self.claimed[o].as_ref().expect("claimed").token())
                    .expect("confirm");
            }
            // The code has no step for these: reconcile is the caller's, the fence
            // is derived, a pause is time passing with no calls.
            A::Reconcile(_) | A::SelfFence(_) | A::Pause(_) | A::Resume(_) => {}
            other => panic!("the replay has no mapping for {other:?}"),
        }
    }

    /// The model's phase against the code's state, and the lease object.
    fn compare(&self, i: usize, a: A, s: &State) {
        let acting = a.actor().map(usize::from);
        for (o, auth) in self.auth.iter().enumerate() {
            let Some(auth) = auth else { continue };
            let w = s.ow(u8::try_from(o).expect("small"));
            let real = auth.fence();
            let ok_ahead = match w.phase {
                Phase::Claiming => matches!(
                    real,
                    FenceState::Claiming | FenceState::Fencing { .. } | FenceState::Fenced
                ),
                Phase::Live => matches!(
                    real,
                    FenceState::Live | FenceState::Fencing { .. } | FenceState::Fenced
                ),
                Phase::Fencing => matches!(real, FenceState::Fencing { .. } | FenceState::Fenced),
                Phase::Fenced => matches!(real, FenceState::Fenced),
                Phase::Idle | Phase::Dead => true,
            };
            assert!(
                ok_ahead,
                "step {i} {a:?}: owner {o} model {:?}, code {real:?}",
                w.phase
            );
            let exact = acting == Some(o)
                && matches!(
                    a,
                    A::Acquire(..) | A::Renew(..) | A::SelfFence(_) | A::EpochInstall(_)
                );
            if exact {
                let same = matches!(
                    (w.phase, real),
                    (Phase::Claiming, FenceState::Claiming)
                        | (Phase::Live, FenceState::Live)
                        | (Phase::Fencing, FenceState::Fencing { .. })
                        | (Phase::Fenced, FenceState::Fenced)
                );
                assert!(
                    same,
                    "step {i} {a:?}: owner {o} model {:?}, code {real:?}",
                    w.phase
                );
                if matches!(a, A::Acquire(..) | A::Renew(..)) && w.phase != Phase::Fenced {
                    assert_eq!(
                        auth.last_valid_until(),
                        Duration::from_millis(u64::try_from(w.vu).expect("positive") * TICK_MS),
                        "step {i} {a:?}: valid_until"
                    );
                }
            }
            if w.phase != Phase::Fenced && w.phase != Phase::Idle && w.phase != Phase::Dead {
                assert_eq!(
                    auth.epoch().0,
                    u64::from(w.epoch),
                    "step {i} {a:?}: epoch of owner {o}"
                );
            }
        }
        match (s.bucket.lease, self.rig.read_lease()) {
            (None, None) => {}
            (Some(m), Some((l, _))) => {
                assert_eq!(l.epoch.0, u64::from(m.epoch), "step {i} {a:?}: lease epoch");
                assert_eq!(
                    l.host,
                    format!("h{}", m.owner),
                    "step {i} {a:?}: lease owner"
                );
                assert_eq!(l.released, m.released, "step {i} {a:?}: released");
                let ticks = (l.deadline.0 - BASE_WALL) / TICK_MS;
                assert_eq!(
                    i64::try_from(ticks).expect("fits"),
                    i64::from(m.deadline),
                    "step {i} {a:?}: deadline"
                );
            }
            (m, r) => panic!(
                "step {i} {a:?}: model lease {m:?}, bucket {:?}",
                r.map(|x| x.0)
            ),
        }
    }
}

fn replay(mode: CryptoMode, params: Params, owners: usize, actions: &[A]) -> Real {
    let model = LunixModel::new(params);
    let mut real = Real::new(mode, owners);
    let mut s = model.init_states()[0];
    for (i, a) in actions.iter().enumerate() {
        let next = model
            .next_state(&s, *a)
            .unwrap_or_else(|| panic!("step {i} {a:?} is not enabled in the model"));
        real.step(&s, *a);
        real.compare(i, *a, &next);
        s = next;
    }
    real
}

fn params(pause: bool) -> Params {
    Params {
        owners: 2,
        slots: 6,
        tmax: 6,
        ttl: 3,
        skew: 1,
        grace: 1,
        emax: 3,
        obj: 1,
        renew_max: 3,
        pause,
        ..Params::normal()
    }
    // The M2 model: every M2b widening off. F4 and F5 use none of them (lost
    // responses, a deleted lease, stale tips, per-process slots).
    .narrow()
}

/// F4: a partition. Live, no renewal by `valid_until` -> Fencing, healed in
/// Fencing -> Live, partitioned again -> Fencing -> Fenced; healed after Fenced
/// it stays Fenced.
#[test]
fn f4_partition_replays() {
    for mode in MODES {
        let trace = [
            A::Acquire(0, false, 0),
            A::Reconcile(0),
            A::EpochPut(0),
            A::EpochInstall(0),
            A::Tick,
            A::Tick,
            A::SelfFence(0),
            A::Renew(0, 0),
            A::Tick,
            A::Tick,
            A::SelfFence(0),
            A::Tick,
            A::SelfFence(0),
        ];
        let real = replay(mode, params(false), 1, &trace);
        let a = real.auth[0].as_ref().expect("attached");
        assert_eq!(a.fence(), FenceState::Fenced, "{mode:?}");
        let puts = real.hosts[0]
            .handle
            .calls(lunix_s3fault::OpKind::Put, "lease");
        assert_eq!(
            a.renew_once(),
            lunix_sync::lease::RenewOutcome::Fenced,
            "heal after Fenced"
        );
        assert_eq!(
            real.hosts[0]
                .handle
                .calls(lunix_s3fault::OpKind::Put, "lease"),
            puts
        );
    }
}

/// F5: a pause. o0 is Live and pauses; o1 takes the lease at the earliest
/// instant the worst skew allows (o0's validity ended a tick before); o0
/// resumes, its renewal gets a 412, and it is Fenced.
#[test]
fn f5_pause_replays() {
    for mode in MODES {
        let trace = [
            A::Acquire(0, false, 0),
            A::Reconcile(0),
            A::EpochPut(0),
            A::EpochInstall(0),
            A::Pause(0),
            A::Tick,
            A::Tick,
            A::Tick,
            A::Acquire(1, false, 1),
            A::Reconcile(1),
            A::EpochPut(1),
            A::EpochInstall(1),
            A::Resume(0),
            A::Renew(0, 0),
        ];
        let real = replay(mode, params(true), 2, &trace);
        let (o0, o1) = (
            real.auth[0].as_ref().expect("o0"),
            real.auth[1].as_ref().expect("o1"),
        );
        assert_eq!(o0.fence(), FenceState::Fenced, "{mode:?}");
        assert_eq!(o1.fence(), FenceState::Live);
        assert!(o1.epoch() > o0.epoch());
    }
}
