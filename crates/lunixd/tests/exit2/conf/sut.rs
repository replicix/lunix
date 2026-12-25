//! The real side of the replay: three hosts over one bucket, each model owner a
//! host whose stack is attached through the daemon's own `attach_backend`, cut
//! and published by its own publisher, detached through the stack's own
//! detach. The model's tick is [`TICK`] of the shared manual clock.
//!
//! What the real side controls, and how:
//!
//! * the attach is parked at the claim's `epoch.before_put` point, after the
//!   lease CAS and the reconcile: `Acquire` and `Reconcile` run it up to the
//!   point, `EpochPut` lets it make one EPOCH PUT attempt (one more hit of the
//!   point means the claim went round again), `EpochInstall` finds it done;
//! * each commit PUT of an attached host is parked in the fault store's hold
//!   gate: `Publish` waits for it, `LandPub` releases that one request;
//! * a crash drops the stack with the clock moving and leaves the parked
//!   request where it is (it lands on `LandOldPub`).
//!
//! The bucket is compared after every step by [`Sut::compare`]: the lease
//! (epoch, owner, released) and the commit objects above the volume's history
//! (slot, kind, epoch, owner). Segment names, `cut` and the lease deadline are
//! not compared (the model's ids and ticks have no counterpart in the bytes).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunix_format::commit::Commit;
use lunix_format::{CommitSeq, CryptoMode};
use lunix_iface::crypto::CommitCodec as _;
use lunix_iface::sync::{AuthorityState as _, FenceState};
use lunix_model::state::Phase;
use lunix_model::trace::{bucket_view, BucketView};
use lunix_model::{Action, State};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::chain::ClaimPoints;
use lunix_sync::lease::LeaseConfig;
use lunixd::stack::{attach_backend, AttachBackendError, BackendAttached, LeaseMode};
use lunixd::testsupport::{Driver, HostId, KeyKind};

use crate::x2::clock::{with_clock, OnClock};
use crate::x2::world::{World, A, B, C};

/// One model tick of virtual time.
pub const TICK: Duration = Duration::from_secs(60);
const HOSTS: [HostId; 3] = [A, B, C];
/// Real-time bound of any wait on the real side.
const BOUND: Duration = Duration::from_secs(60);
/// How long a bucket call may take (real time): a parked PUT waits for the
/// replay's `LandPub`. The lease constants leave room for twice this.
const CALL_CAP: Duration = Duration::from_secs(6);

/// The lease constants, in ticks: ttl 3, skew 1, grace 1; the renewal is later
/// than any tenure the sampler lets run (a tick), so no renewal is ever sent.
pub fn lease_config() -> LeaseConfig {
    LeaseConfig {
        ttl: TICK * 3,
        renew: Duration::from_secs(100),
        skew_allowance: TICK,
        fence_grace: TICK,
    }
}

/// Parks the claim at `epoch.before_put` until a permit is given.
pub struct Gate {
    hits: AtomicU64,
    permits: AtomicU64,
    abort: AtomicBool,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            hits: AtomicU64::new(0),
            permits: AtomicU64::new(0),
            abort: AtomicBool::new(false),
        })
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::SeqCst)
    }

    pub fn permit(&self) {
        self.permits.fetch_add(1, Ordering::SeqCst);
    }

    pub fn abort(&self) {
        self.abort.store(true, Ordering::SeqCst);
    }
}

impl ClaimPoints for Gate {
    fn hit(&self, name: &'static str) -> lunix_iface::Result<()> {
        if name != "epoch.before_put" {
            return Ok(());
        }
        self.hits.fetch_add(1, Ordering::SeqCst);
        let t0 = Instant::now();
        loop {
            if self.abort.load(Ordering::SeqCst) {
                return Err(lunix_iface::Error::Refused {
                    why: "the replay ended the claim",
                });
            }
            let p = self.permits.load(Ordering::SeqCst);
            if p > 0
                && self
                    .permits
                    .compare_exchange(p, p - 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                return Ok(());
            }
            if t0.elapsed() > BOUND {
                return Err(lunix_iface::Error::Refused {
                    why: "the replay never released the claim",
                });
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

type AttachResult = Result<BackendAttached, AttachBackendError>;

struct Pending {
    gate: Arc<Gate>,
    th: JoinHandle<AttachResult>,
}

#[derive(Default)]
struct Slot {
    att: Option<OnClock<BackendAttached>>,
    pending: Option<Pending>,
    /// Model EPOCH attempts that only adopted an occupant, not yet given to
    /// the real claim.
    owed: u32,
    /// The attach of this life failed (a rival, a refusal): the owner holds
    /// nothing.
    failed: Option<String>,
}

/// The first disagreement of a replay.
#[derive(Debug)]
pub struct Disagree {
    pub step: usize,
    pub action: String,
    pub what: String,
}

impl std::fmt::Display for Disagree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "step {} {}: {}", self.step, self.action, self.what)
    }
}

/// What a replay did, for the cell's counts.
#[derive(Default, Debug, Clone, Copy)]
pub struct Counts {
    pub steps: u64,
    pub compares: u64,
    pub attaches: u64,
    pub refused_attaches: u64,
    pub commits_landed: u64,
    pub fenced: u64,
    pub final_cuts: u64,
}

pub struct Sut {
    pub w: World,
    slots: [Slot; 3],
    base_tip: u64,
    e0: u64,
    epoch_owner: BTreeMap<u64, u8>,
    /// Real commit slots the model has no step for: the final FULL a clean
    /// close cuts (see [`Sut::release`]).
    extras: BTreeSet<u64>,
    pub counts: Counts,
}

fn wait(what: &str, mut f: impl FnMut() -> bool) -> Result<(), String> {
    let t0 = Instant::now();
    while !f() {
        if t0.elapsed() > BOUND {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

impl Sut {
    /// A world with the lease constants of the replay, the clock far past the
    /// lease the volume's own add left, and the history's tip noted.
    pub fn new(tag: &str, mode: CryptoMode, chunk: u32, seed: u64) -> Self {
        let mut w = World::with_call_cap(tag, mode, chunk, seed, CALL_CAP);
        w.cfg = lease_config();
        w.clock.advance(Duration::from_secs(3600));
        let e0 = w.lease_object().expect("the add's lease").epoch.0;
        let base_tip = w.bucket_tip();
        Self {
            w,
            slots: Default::default(),
            base_tip,
            e0,
            epoch_owner: BTreeMap::new(),
            extras: BTreeSet::new(),
            counts: Counts::default(),
        }
    }

    fn host(&self, o: u8) -> HostId {
        HOSTS[usize::from(o)]
    }

    /// The real commit sequence of a model slot: the slots the model does not
    /// know are stepped over.
    fn real_seq(&self, model_slot: u8) -> u64 {
        let mut seq = self.base_tip + 1 + u64::from(model_slot);
        for e in &self.extras {
            if *e <= seq {
                seq += 1;
            }
        }
        seq
    }

    /// The model slot of a real commit sequence (`None` for an extra).
    fn model_slot(&self, seq: u64) -> Option<u64> {
        if self.extras.contains(&seq) {
            return None;
        }
        let below = u64::try_from(self.extras.range(..seq).count()).ok()?;
        seq.checked_sub(self.base_tip + 1 + below)
    }

    fn commit_key(&self, model_slot: u8) -> String {
        format!("commits/{:016x}", self.real_seq(model_slot))
    }

    /// The parked commit PUT of owner `o`'s host for `model_slot`.
    fn held_put(&self, o: u8, model_slot: u8) -> Option<u64> {
        let name = self.host(o).name();
        let key = self.commit_key(model_slot);
        self.w
            .two
            .bucket()
            .bucket()
            .held()
            .into_iter()
            .find(|h| *h.handle == *name && h.kind == OpKind::Put && h.key.ends_with(&key))
            .map(|h| h.id)
    }

    fn att(&self, o: u8) -> Result<&OnClock<BackendAttached>, String> {
        self.slots[usize::from(o)]
            .att
            .as_ref()
            .ok_or_else(|| format!("owner {o} has no attached stack"))
    }

    /// Applies `a`, which the model took to `after` from `before`.
    pub fn apply(&mut self, a: Action, before: &State, after: &State) -> Result<(), String> {
        self.counts.steps += 1;
        match a {
            Action::Tick => {
                for _ in 0..10 {
                    self.w.clock.advance(TICK / 10);
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            }
            Action::Acquire(o, steal, off) => self.acquire(o, steal, off, before),
            Action::Reconcile(o) => self.reconciled(o, after),
            Action::EpochPut(o) => self.epoch_put(o, after),
            Action::EpochInstall(o) => {
                self.att(o)?;
                Ok(())
            }
            Action::Write(o) => self.write(o),
            Action::Full(o, ..) => {
                if !before.ow(o).jdirty {
                    self.write(o)?;
                }
                self.cut(o)
            }
            // The publisher uploads a commit's segments before its PUT; the
            // bucket's objects are not compared, the PUT is awaited below.
            Action::Upload(..) => Ok(()),
            Action::Publish(o) => self.publish(o, after),
            Action::LandPub(o, seen) => self.land(o, before, after, seen),
            Action::LandOldPub(o) => self.land_old(o, before),
            Action::Release(o) => self.release(o, after),
            Action::Crash(o) => self.crash(o),
            Action::Restart(_) => Ok(()),
            other => Err(format!("the real side has no mapping for {other:?}")),
        }
    }

    fn acquire(&mut self, o: u8, steal: bool, off: i8, before: &State) -> Result<(), String> {
        let host = self.host(o);
        // The takeover check is strict (`>`); a later acquire has a later wall.
        self.w.clock.advance(Duration::from_millis(1));
        self.w.skew(
            host,
            i64::from(off) * i64::try_from(TICK.as_millis()).expect("ms"),
        );
        let gate = Gate::new();
        self.w
            .claim_points
            .lock()
            .map_err(|_| "claim points poisoned".to_owned())?
            .insert(host, gate.clone());
        self.w.host(host).store().clear();
        let w0 = before.ow(o);
        let reclaim = before
            .bucket
            .lease
            .is_some_and(|l| l.owner == o && !l.released && w0.lease_own == l.epoch);
        let mode = if steal {
            LeaseMode::Steal
        } else if reclaim {
            LeaseMode::Reclaim
        } else {
            LeaseMode::Normal
        };
        let req = self.w.request(host, mode);
        let th = std::thread::spawn(move || attach_backend(req));
        self.slots[usize::from(o)] = Slot {
            pending: Some(Pending {
                gate: gate.clone(),
                th,
            }),
            ..Slot::default()
        };
        self.settle(o, 0)?;
        self.counts.attaches += 1;
        // The lease CAS has landed (or the attach was refused before it).
        if let Some(l) = self.w.lease_object() {
            if l.host == host.name() && !self.epoch_owner.contains_key(&l.epoch.0) {
                self.epoch_owner.insert(l.epoch.0, o);
            }
        }
        Ok(())
    }

    /// Waits until the pending attach of `o` is parked at one more hit of the
    /// point than `seen`, or has ended; an ended attach is taken in.
    fn settle(&mut self, o: u8, seen: u64) -> Result<(), String> {
        let slot = &mut self.slots[usize::from(o)];
        let Some(p) = slot.pending.as_ref() else {
            return Ok(());
        };
        let (gate, th) = (&p.gate, &p.th);
        let t0 = Instant::now();
        while !(gate.hits() > seen || th.is_finished()) {
            if t0.elapsed() > BOUND {
                return Err("timed out waiting for the attach to park or end".to_owned());
            }
            // An attach that waits on the clock (a retry, a teardown) is let on.
            if t0.elapsed() > Duration::from_secs(2) {
                self.w.clock.advance(Duration::from_millis(100));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !p.th.is_finished() {
            return Ok(());
        }
        let Some(p) = slot.pending.take() else {
            return Ok(());
        };
        match p
            .th
            .join()
            .map_err(|_| "the attach thread panicked".to_owned())?
        {
            Ok(a) => slot.att = Some(OnClock::new(a, &self.w.clock)),
            Err(e) => slot.failed = Some(e.to_string()),
        }
        Ok(())
    }

    fn reconciled(&mut self, o: u8, after: &State) -> Result<(), String> {
        let slot = &self.slots[usize::from(o)];
        let fenced = after.ow(o).phase == Phase::Fenced;
        match (&slot.failed, fenced) {
            (Some(_), true) => {
                self.counts.refused_attaches += 1;
                Ok(())
            }
            (Some(e), false) => Err(format!(
                "the real attach ended ({e}), the model's owner lives"
            )),
            (None, true) => Err(
                "the model fenced the owner at its reconcile; the real attach goes on".to_owned(),
            ),
            (None, false) => Ok(()),
        }
    }

    /// One EPOCH attempt of the model. The real claim walks the chain's
    /// occupants in the one attempt, so a model attempt that only adopts a
    /// lower-epoch EPOCH is owed (no real step, the bucket does not change)
    /// and the attempt that ends the walk lets the real claim go as often as
    /// the attempts owed, stopping when it has finished or is parked again
    /// (the claim went back to reconcile).
    fn epoch_put(&mut self, o: u8, after: &State) -> Result<(), String> {
        let w = after.ow(o);
        // (A FULL occupant sends the model back to reconcile; the real claim
        // adopts it and goes on, so that attempt is owed too.)
        if w.phase == Phase::Claiming && w.ep_slot.is_none() {
            self.slots[usize::from(o)].owed += 1;
            return Ok(());
        }
        let owed = std::mem::take(&mut self.slots[usize::from(o)].owed) + 1;
        for _ in 0..owed {
            let seen = match self.slots[usize::from(o)].pending.as_ref() {
                Some(p) => {
                    let h = p.gate.hits();
                    p.gate.permit();
                    h
                }
                None => break,
            };
            self.settle(o, seen)?;
        }
        let slot = &self.slots[usize::from(o)];
        let done = slot.pending.is_none();
        let want_done = w.phase == Phase::Fenced || w.ep_slot.is_some();
        if done != want_done {
            let took = slot
                .att
                .as_ref()
                .map(|a| (a.epoch_slot.0, a.rounds, a.case));
            return Err(format!(
                "after the EPOCH attempt the model's owner is {:?} (slot {:?}), the real claim is {} (slot, rounds, case: {took:?}; failed: {:?}; commit ops: {})",
                w.phase,
                w.ep_slot,
                if done { "finished" } else { "going round again" },
                slot.failed,
                self.commit_ops()
            ));
        }
        if w.phase == Phase::Fenced {
            if slot.failed.is_none() {
                return Err("the model fenced the owner; the real attach succeeded".to_owned());
            }
            self.counts.fenced += 1;
        } else if done {
            if let Some(e) = &slot.failed {
                return Err(format!(
                    "the real attach failed ({e}); the model installed the EPOCH"
                ));
            }
            self.gate_commits(o);
        }
        Ok(())
    }

    /// Parks every commit PUT of the host from here on.
    fn gate_commits(&self, o: u8) {
        self.w.host(self.host(o)).store().script(
            OpKind::Put,
            "commits/",
            Calls::Every,
            Fault::Hold,
        );
    }

    fn write(&mut self, o: u8) -> Result<(), String> {
        let a = self.slots[usize::from(o)]
            .att
            .as_ref()
            .ok_or_else(|| format!("owner {o} has no stack to write to"))?;
        let mut d = Driver::new(&a.stack).map_err(|e| format!("driver: {e}"))?;
        self.w.oracle.write(&mut d);
        let st = d.flush(0);
        if !st.is_ok() {
            return Err(format!("flush: {st:?}"));
        }
        Ok(())
    }

    fn cut(&mut self, o: u8) -> Result<(), String> {
        let a = self.att(o)?;
        let before = a.stack.engine.tip().0;
        a.stack
            .engine
            .commit_now(true)
            .map_err(|e| format!("the cut: {e}"))?;
        let after = a.stack.engine.tip().0;
        // The engine's tip counts the cuts and the control commits it took in;
        // the compare after the step checks the commit the bucket gets.
        if after <= before {
            return Err(format!(
                "the cut left the local tip at {before:?} (now {after:?})"
            ));
        }
        Ok(())
    }

    fn publish(&mut self, o: u8, after: &State) -> Result<(), String> {
        let Some(sl) = after.ow(o).pinf else {
            return Err("the model sent no commit PUT".to_owned());
        };
        wait("the commit PUT to be parked", || {
            self.held_put(o, sl).is_some()
        })
    }

    /// The commit requests of the log, for a failure message.
    fn commit_ops(&self) -> String {
        self.w
            .two
            .bucket()
            .ops()
            .iter()
            .filter(|r| r.key.contains("commits/") && r.kind != OpKind::List)
            .map(|r| {
                format!(
                    "{} {} {} {} applied={}",
                    r.handle,
                    r.kind.as_str(),
                    r.key.rsplit('/').next().unwrap_or(""),
                    r.outcome,
                    r.applied
                )
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn puts_of(&self, o: u8, key: &str) -> usize {
        let name = self.host(o).name();
        self.w
            .two
            .bucket()
            .ops()
            .iter()
            .filter(|r| *r.handle == *name && r.kind == OpKind::Put && r.key.ends_with(key))
            .count()
    }

    fn land(&mut self, o: u8, before: &State, after: &State, seen: bool) -> Result<(), String> {
        let Some(sl) = before.ow(o).pinf else {
            return Err("the model had no commit PUT in flight".to_owned());
        };
        let key = self.commit_key(sl);
        let n0 = self.puts_of(o, &key);
        let id = self
            .held_put(o, sl)
            .ok_or_else(|| format!("no parked commit PUT for slot {sl}"))?;
        if !self.w.two.bucket().bucket().release(id) {
            return Err("the parked PUT was not released".to_owned());
        }
        wait("the released PUT to finish", || self.puts_of(o, &key) > n0)?;
        if seen {
            let seq = CommitSeq(self.real_seq(sl));
            let want_fenced = after.ow(o).phase == Phase::Fenced;
            let a = self.att(o)?;
            let fenced = |a: &BackendAttached| {
                let st = lunixd::stack::backend_status(&a.stack);
                a.stack
                    .remote
                    .as_ref()
                    .is_some_and(|r| matches!(r.authority().fence(), FenceState::Fenced))
                    || st.is_some_and(|s| s.publish.state == "fenced")
            };
            let settled = wait("the publisher to settle", || {
                fenced(a) || a.stack.engine.async_status().authority_tip >= Some(seq)
            });
            if let Err(e) = settled {
                let st = lunixd::stack::backend_status(&a.stack);
                return Err(format!(
                    "{e} (slot {sl} = commit {}; status {:?}; commit ops: {})",
                    seq.0,
                    st.map(|s| (s.publish.state, s.fence, s.authority_tip, s.unsynced_bytes)),
                    self.commit_ops()
                ));
            }
            let is_fenced = fenced(a);
            if is_fenced != want_fenced {
                return Err(format!(
                    "after the PUT of slot {sl} the real owner is {}, the model's {:?}",
                    if is_fenced { "fenced" } else { "live" },
                    after.ow(o).phase
                ));
            }
            if is_fenced {
                self.counts.fenced += 1;
            }
        }
        self.counts.commits_landed += 1;
        Ok(())
    }

    fn land_old(&mut self, o: u8, before: &State) -> Result<(), String> {
        let Some((sl, _)) = before.ow(o).zp else {
            return Err("the model had no old commit PUT".to_owned());
        };
        let key = self.commit_key(sl);
        let n0 = self.puts_of(o, &key);
        let id = self
            .held_put(o, sl)
            .ok_or_else(|| format!("no parked commit PUT of the dead process for slot {sl}"))?;
        if !self.w.two.bucket().bucket().release(id) {
            return Err("the parked PUT was not released".to_owned());
        }
        wait("the old PUT to finish", || self.puts_of(o, &key) > n0)
    }

    /// The stack's own detach. A clean close cuts a final FULL commit even
    /// when nothing is dirty, which the model's `Release` has no step for: the
    /// commit is accepted when it is the newest, a FULL of this owner's epoch,
    /// and left out of the comparison (its slot is skipped by the later steps).
    fn release(&mut self, o: u8, after: &State) -> Result<(), String> {
        let a = self.slots[usize::from(o)]
            .att
            .take()
            .ok_or_else(|| format!("owner {o} has no stack to detach"))?;
        self.w.host(self.host(o)).store().clear();
        let _ = self.w.detach_release(a);
        let model_tip = bucket_view(after)
            .commits
            .iter()
            .map(|c| u64::from(c.slot) + 1)
            .max()
            .unwrap_or(0);
        let real_tip = self.w.bucket_tip();
        let known = self.base_tip
            + model_tip
            + u64::try_from(self.extras.len()).map_err(|e| e.to_string())?;
        match real_tip.checked_sub(known) {
            Some(0) => Ok(()),
            Some(1) => {
                let image = self.w.two.bucket().image();
                let key = format!("commits/{real_tip:016x}");
                let (_, bytes) = image
                    .objects()
                    .find(|(k, _)| k.ends_with(&key))
                    .ok_or_else(|| "the final commit is not in the bucket".to_owned())?;
                let c = self
                    .w
                    .meta
                    .open_commit(CommitSeq(real_tip), bytes)
                    .map_err(|e| format!("the final commit does not open: {e}"))?;
                let epoch = c.common().epoch.0;
                if !matches!(c, Commit::Full(_)) || self.epoch_owner.get(&epoch) != Some(&o) {
                    return Err(format!(
                        "the detach added a commit that is not a FULL of owner {o}'s epoch"
                    ));
                }
                self.extras.insert(real_tip);
                self.counts.final_cuts += 1;
                Ok(())
            }
            _ => Err(format!(
                "after the detach the bucket's tip is {real_tip}, the model's {model_tip} (+{} extras) above {}",
                self.extras.len(),
                self.base_tip
            )),
        }
    }

    fn crash(&mut self, o: u8) -> Result<(), String> {
        let slot = &mut self.slots[usize::from(o)];
        if let Some(p) = slot.pending.take() {
            p.gate.abort();
            // The attach's own teardown sleeps on the manual clock.
            let ended = with_clock(&self.w.clock, "the aborted attach", move || p.th.join());
            ended
                .map_err(|_| "the attach thread panicked".to_owned())?
                .map(|_| ())
                .err()
                .ok_or_else(|| "the claim was ended and the attach still succeeded".to_owned())?;
        }
        slot.failed = None;
        if let Some(a) = slot.att.take() {
            let voldir = a.stack.voldir.clone();
            a.kill();
            lunixd::testsupport::wait_unlocked(&voldir);
        }
        Ok(())
    }

    /// The expected view of the bucket against the real one.
    pub fn compare(&mut self, want: &BucketView) -> Result<(), String> {
        self.counts.compares += 1;
        let got = self.real_view()?;
        diff(want, &got)
    }

    /// The attach `a` (an acquire) ended in an error.
    pub fn attach_refused(&self, a: Action) -> bool {
        match a {
            Action::Acquire(o, ..) => self.slots[usize::from(o)].failed.is_some(),
            _ => false,
        }
    }

    /// Ends every owner's life and lets every parked request go (the replay
    /// stopped early, or finished).
    pub fn teardown(&mut self) {
        // What is parked goes first: a stack does not stop while its publisher
        // waits for a held PUT.
        for o in 0u8..3 {
            self.w.host(self.host(o)).store().clear();
        }
        self.w.two.bucket().bucket().release_all();
        for o in 0u8..3 {
            let _ = self.crash(o);
            self.w.two.bucket().bucket().release_all();
        }
    }

    fn real_view(&self) -> Result<RealView, String> {
        let lease = self.w.lease_object().map(|l| {
            let epoch = l.epoch.0.saturating_sub(self.e0);
            (epoch, self.epoch_owner.get(&l.epoch.0).copied(), l.released)
        });
        let mut commits = Vec::new();
        let image = self.w.two.bucket().image();
        for (k, bytes) in image.objects() {
            if KeyKind::of(k) != KeyKind::Commits {
                continue;
            }
            let Some(seq) = k
                .rsplit('/')
                .next()
                .and_then(|h| u64::from_str_radix(h, 16).ok())
            else {
                continue;
            };
            if seq <= self.base_tip || self.extras.contains(&seq) {
                continue;
            }
            let Some(slot) = self.model_slot(seq) else {
                continue;
            };
            let c = self
                .w
                .meta
                .open_commit(CommitSeq(seq), bytes)
                .map_err(|e| format!("commit {seq} does not open: {e}"))?;
            let kind = match &c {
                Commit::Full(_) => "FULL",
                Commit::Epoch(_) => "EPOCH",
                Commit::Delta(_) => "DELTA",
                Commit::Config(_) => "CONFIG",
                Commit::Transfer(_) => "TRANSFER",
            };
            let e = c.common().epoch.0;
            commits.push((
                slot,
                kind.to_owned(),
                e.saturating_sub(self.e0),
                self.epoch_owner.get(&e).copied(),
            ));
        }
        commits.sort();
        Ok(RealView { lease, commits })
    }

    /// The invariants every replayed path ends with: the chain verifies from
    /// the tip with one writer per slot, `fsck --bucket --deep` finds nothing
    /// but allowed orphans, and no attached owner healed silently.
    pub fn finish(mut self, what: &str) {
        use crate::x2::inv;
        let snap = inv::Snap::of(self.w.two.bucket());
        inv::require(what, inv::chain(&snap, &self.w.meta));
        inv::require(what, inv::fsck(&self.w, self.w.two.bucket()));
        for o in 0u8..3 {
            if let Some(a) = self.slots[usize::from(o)].att.as_ref() {
                inv::require(what, inv::no_silent_heal(a, what));
            }
        }
        self.teardown();
    }
}

/// The real bucket as the replay compares it.
#[derive(Debug)]
pub struct RealView {
    lease: Option<(u64, Option<u8>, bool)>,
    commits: Vec<(u64, String, u64, Option<u8>)>,
}

fn diff(want: &BucketView, got: &RealView) -> Result<(), String> {
    let mut bad = Vec::new();
    // The model starts with no lease; the real bucket holds the add's, which
    // the clock has left behind (an owner of no replayed epoch: skipped).
    if let Some(l) = &want.lease {
        match got.lease {
            Some((e, o, rel)) => {
                if (u64::from(l.epoch), Some(l.owner), l.released) != (e, o, rel) {
                    bad.push(format!(
                        "lease: model epoch {} owner {} released {}; real epoch {e} owner {o:?} released {rel}",
                        l.epoch, l.owner, l.released
                    ));
                }
            }
            None => bad.push("lease: the model has one, the bucket none".to_owned()),
        }
    }
    let model_commits: Vec<(u64, String, u64, Option<u8>)> = want
        .commits
        .iter()
        .map(|c| {
            (
                u64::from(c.slot),
                c.kind.clone(),
                u64::from(c.epoch),
                Some(c.owner),
            )
        })
        .collect();
    if model_commits != got.commits {
        bad.push(format!(
            "commits (slot, kind, epoch, owner): model {model_commits:?}; real {:?}",
            got.commits
        ));
    }
    if bad.is_empty() {
        Ok(())
    } else {
        Err(bad.join("; "))
    }
}
