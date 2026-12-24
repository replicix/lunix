//! The main thread: the commit-ordered queue, P2 dispatch and P3.
//!
//! One thread owns the queue and is the only sender of commit PUTs. The
//! queue is level-triggered: what to publish is whatever the local commit
//! store holds above the authority tip; `committed()` only supplies the
//! accounting figure (`bytes_admitted`) and a wake-up.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::{Commit, CommitKind, Full};
use lunix_format::{CommitSeq, Epoch, ObjId, TimeMs, WriteSeq};
use lunix_iface::sync::AuthorityState;
use lunix_iface::{Error, ErrorKind};
use lunix_s3::{is_transient, Created};

use super::commit::{decide_occupant, Occupant};
use super::deps::ObjRef;
use super::{lock, Class, Halt, Shared, StopReason, Task, BELL_TIMEOUT, S_BACKLOG, S_IDLE, S_LIVE};

/// Every object a FULL names: segments, map packs, index runs.
pub(crate) fn full_lists(f: &Full) -> Vec<ObjRef> {
    let mut v = Vec::with_capacity(f.new_segments.len() + f.map_packs.len() + f.index_packs.len());
    v.extend(f.new_segments.iter().map(|&s| ObjRef::Segment(s)));
    v.extend(f.map_packs.iter().map(|&p| ObjRef::MapPack(p)));
    v.extend(f.index_packs.iter().map(|&r| ObjRef::IndexRun(r)));
    v
}

/// One local commit above the authority tip.
pub(crate) struct Entry {
    pub(crate) seq: CommitSeq,
    pub(crate) kind: CommitKind,
    pub(crate) epoch: Epoch,
    pub(crate) parent_hash: [u8; 32],
    /// Hash of the commit bytes `fill` read; P3 sends only bytes with this hash.
    pub(crate) hash: [u8; 32],
    pub(crate) cut_seq: WriteSeq,
    pub(crate) created_at: TimeMs,
    pub(crate) admitted: u64,
    /// Every object the commit names (FULL only).
    pub(crate) lists: Vec<ObjRef>,
    /// The part of `lists` that was not known present at dispatch.
    pub(crate) missing: Vec<ObjRef>,
    pub(crate) dispatched: bool,
    pub(crate) from_edge: bool,
}

pub(crate) struct Main {
    pub(crate) sh: Arc<Shared>,
    pub(crate) gen: u64,
    pub(crate) active: bool,
    pub(crate) scanned_to: u64,
    pub(crate) entries: VecDeque<Entry>,
    pub(crate) tip: CommitSeq,
    pub(crate) tip_hash: [u8; 32],
    pub(crate) tip_epoch: Epoch,
    pub(crate) prev_admitted: u64,
    pub(crate) prev_runs: HashSet<ObjId>,
    pub(crate) last_sample: Option<(Duration, u64)>,
    pub(crate) ring: VecDeque<(u64, Duration)>,
}

pub(crate) fn run(sh: Arc<Shared>) {
    let mut m = Main {
        sh: sh.clone(),
        gen: 0,
        active: false,
        scanned_to: 0,
        entries: VecDeque::new(),
        tip: CommitSeq(0),
        tip_hash: [0; 32],
        tip_epoch: Epoch(0),
        prev_admitted: 0,
        prev_runs: HashSet::new(),
        last_sample: None,
        ring: VecDeque::new(),
    };
    loop {
        if sh.stop.load(Ordering::SeqCst) || sh.dead.load(Ordering::SeqCst) {
            break;
        }
        match m.step() {
            Ok(true) => {}
            Ok(false) => m.wait(),
            Err(Halt::Idle) => {
                m.active = false;
                m.entries.clear();
            }
            Err(Halt::Stopped | Halt::Fenced) => m.wait(),
            Err(Halt::Shutdown | Halt::Dead) => break,
        }
    }
}

impl Main {
    fn wait(&self) {
        let core = lock(&self.sh.core);
        let _ = self
            .sh
            .bell
            .wait_timeout(core, BELL_TIMEOUT)
            .unwrap_or_else(|p| p.into_inner());
    }

    fn apply_cmd(&mut self) -> bool {
        let mut core = lock(&self.sh.core);
        let Some(cmd) = core.cmd.take() else {
            return false;
        };
        drop(core);
        self.gen = cmd.gen;
        self.active = true;
        self.scanned_to = cmd.tip.0;
        self.entries.clear();
        self.tip = cmd.tip;
        self.tip_hash = cmd.tip_hash;
        self.tip_epoch = cmd.tip_epoch;
        self.prev_admitted = cmd.admitted;
        self.prev_runs = cmd.prev_runs;
        // The drain rate is measured from the seeded figure too: from 0 the
        // first sample would count every byte admitted before the base.
        self.last_sample = Some((self.sh.d.clock.monotonic(), cmd.admitted));
        self.ring.clear();
        true
    }

    /// One pass of the loop; `Ok(true)` when something moved.
    fn step(&mut self) -> Result<bool, Halt> {
        if self.apply_cmd() {
            return Ok(true);
        }
        let st = self.sh.state_u8();
        if st == S_IDLE || !self.active || !(st == S_BACKLOG || st == S_LIVE) {
            return match self.sh.halted() {
                Some(h) => Err(h),
                None => Ok(false),
            };
        }
        if let Some(h) = self.sh.halted() {
            return Err(h);
        }
        let mut moved = self.fill()?;
        moved |= self.publish_front()?;
        Ok(moved)
    }

    fn local_err(&self, e: Error, op: &'static str) -> Halt {
        self.sh.stop_with(StopReason::Local(format!("{op}: {e}")))
    }

    /// Creates the next entry (and dispatches its objects) while the byte
    /// budget allows.
    fn fill(&mut self) -> Result<bool, Halt> {
        let mut moved = false;
        loop {
            // Dispatch what was created but not yet dispatched.
            if let Some(i) = self.entries.iter().position(|e| !e.dispatched) {
                let budget_left = {
                    let core = lock(&self.sh.core);
                    core.inflight_bytes < self.sh.cfg.inflight_budget || core.inflight.is_empty()
                };
                if !budget_left {
                    return Ok(moved);
                }
                self.dispatch(i)?;
                moved = true;
                continue;
            }
            let tip = match self.sh.d.commits.tip() {
                Ok(t) => t,
                Err(e) => return Err(self.local_err(e, "read the local tip")),
            };
            let Some(tip) = tip else { return Ok(moved) };
            if self.scanned_to >= tip.0 {
                return Ok(moved);
            }
            let budget_left = {
                let core = lock(&self.sh.core);
                core.inflight_bytes < self.sh.cfg.inflight_budget || core.inflight.is_empty()
            };
            if !budget_left {
                return Ok(moved);
            }
            let seq = CommitSeq(self.scanned_to.saturating_add(1));
            let bytes = match self.sh.d.commits.get(seq) {
                Ok(b) => b,
                Err(e) => return Err(self.local_err(e, "read a local commit")),
            };
            let commit = match self.sh.d.codec.open_commit(seq, &bytes) {
                Ok(c) => c,
                Err(e) => return Err(self.local_err(e, "open a local commit")),
            };
            let edge = lock(&self.sh.core).edges.remove(&seq.0);
            let admitted = edge.unwrap_or(self.prev_admitted);
            self.prev_admitted = admitted;
            let common = *commit.common();
            let (cut_seq, lists) = match &commit {
                Commit::Full(f) => {
                    if f.heat.is_some() {
                        return Err(self.sh.stop_with(StopReason::Unsupported(
                            "a FULL with a heat object (phase 2 never uploads heat/)",
                        )));
                    }
                    // A pin for a commit whose edge was dropped.
                    lock(&self.sh.pins).insert(seq.0);
                    (f.cut_seq, full_lists(f))
                }
                _ => (WriteSeq(0), Vec::new()),
            };
            self.entries.push_back(Entry {
                seq,
                kind: common.kind,
                epoch: common.epoch,
                parent_hash: common.parent_hash,
                hash: self.sh.d.codec.object_hash(&bytes),
                cut_seq,
                created_at: common.created_at,
                admitted,
                lists,
                missing: Vec::new(),
                dispatched: false,
                from_edge: edge.is_some(),
            });
            self.scanned_to = seq.0;
            moved = true;
        }
    }

    /// P2: hands the objects of entry `i` that are not known present to the
    /// workers, in commit order.
    fn dispatch(&mut self, i: usize) -> Result<(), Halt> {
        let lease_epoch = self.sh.d.auth.epoch().0;
        let (lists, from_edge) = {
            let e = &self.entries[i];
            (e.lists.clone(), e.from_edge)
        };
        // The probe runs before the core lock is taken (it may take the tier's
        // own mutex). A distrusted object (its DELETE was or may have been
        // sent) is not present: it leaves the set here, so the entry waits for
        // the re-PUT the same way it waits for a new object, and the FULL
        // naming it is not sent before the object is back on the bucket.
        let distrusted = self.sh.distrusted_of(&lists);
        let mut need: Vec<ObjRef> = Vec::new();
        {
            let mut core = lock(&self.sh.core);
            for &obj in &lists {
                if distrusted.contains(&obj) {
                    core.present.remove(&obj);
                }
                if !core.present.contains(&obj) {
                    need.push(obj);
                }
            }
        }
        let prev_runs = std::mem::take(&mut self.prev_runs);
        let mut tasks = Vec::with_capacity(need.len());
        for obj in &need {
            let len = match self.sh.d.local.len(*obj) {
                Ok(l) => l,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.prev_runs = prev_runs;
                    return Err(self.sh.stop_with(StopReason::LocalObjectMissing {
                        key: obj.key().unwrap_or_default(),
                    }));
                }
                Err(e) => {
                    self.prev_runs = prev_runs;
                    return Err(self.local_err(e, "stat a local object"));
                }
            };
            // S-2: fresh = the id carries the lease epoch, the commit came
            // through `committed()` in this process, and a run is not named
            // by the previous commit. S-3: large objects are not create-only.
            let named_before = matches!(obj, ObjRef::IndexRun(r) if prev_runs.contains(r));
            let fresh = from_edge && obj.id_epoch() == Some(lease_epoch) && !named_before;
            let head_first = !fresh || self.sh.net.is_large(len);
            tasks.push(Task {
                gen: self.gen,
                obj: *obj,
                len,
                head_first,
            });
        }
        self.prev_runs = lists
            .iter()
            .filter_map(|o| match o {
                ObjRef::IndexRun(r) => Some(*r),
                _ => None,
            })
            .collect();
        {
            let mut core = lock(&self.sh.core);
            if core.gen != self.gen {
                return Err(Halt::Idle);
            }
            for t in tasks {
                if core.present.contains(&t.obj) || !core.inflight.insert(t.obj) {
                    continue;
                }
                core.inflight_bytes = core
                    .inflight_bytes
                    .saturating_add(super::pool::dispatch_charge(t.len));
                core.tasks.push_back(t);
            }
        }
        let e = &mut self.entries[i];
        e.missing = need;
        e.dispatched = true;
        self.sh.bell.notify_all();
        Ok(())
    }

    /// P3 for the queue head, when it is ready.
    fn publish_front(&mut self) -> Result<bool, Halt> {
        let ready = {
            let Some(e) = self.entries.front() else {
                return Ok(false);
            };
            if !e.dispatched {
                return Ok(false);
            }
            let core = lock(&self.sh.core);
            e.missing.iter().all(|o| core.present.contains(o))
        };
        if !ready {
            return Ok(false);
        }
        let seq = self.entries[0].seq;
        if seq.0 != self.tip.0.saturating_add(1) {
            return Err(self.sh.stop_with(StopReason::ChainDiverged {
                slot: seq.0,
                why: "the local chain has a gap above the authority tip",
            }));
        }
        let kind = self.entries[0].kind;
        let bytes = match self.sh.d.commits.get(seq) {
            Ok(b) => b,
            Err(e) => return Err(self.local_err(e, "read a local commit")),
        };
        if self.sh.d.codec.object_hash(&bytes) != self.entries[0].hash {
            return Err(self.sh.stop_with(StopReason::ChainDiverged {
                slot: seq.0,
                why: "the local commit changed between the scan and the PUT",
            }));
        }
        // The commit PUT is the one `fill` read: it must still link to the
        // published tip (a store that changed under us stops here).
        if self.entries[0].parent_hash != self.tip_hash {
            return Err(self.sh.stop_with(StopReason::ChainDiverged {
                slot: seq.0,
                why: "the local commit does not link to the published tip",
            }));
        }
        match kind {
            CommitKind::Full => self.put_commit(&bytes)?,
            CommitKind::Epoch | CommitKind::Config => {
                // The publisher never PUTs a control commit (M-2): the bucket
                // had it first. In `Backlog` it waits for `confirm`.
                if self.sh.state_u8() != S_LIVE {
                    return Ok(false);
                }
                self.confirm_control(&bytes)?;
            }
            CommitKind::Transfer => {
                return Err(self.moved(seq));
            }
            CommitKind::Delta => {
                return Err(self.sh.stop_with(StopReason::Unsupported("a DELTA commit")));
            }
        }
        let e = self.entries.pop_front().ok_or(Halt::Stopped)?;
        self.p5(e, &bytes)?;
        Ok(true)
    }

    fn moved(&self, seq: CommitSeq) -> Halt {
        // Unreachable in phase 2. Writes after a TRANSFER are lost by
        // definition, so admission stops like a fence.
        self.sh.d.auth.note_commit_lost(Epoch(u64::MAX));
        self.sh
            .stop_with(StopReason::AuthorityMoved { slot: seq.0 })
    }

    fn retryable(e: &Error) -> bool {
        is_transient(e)
            || matches!(
                e.kind(),
                ErrorKind::Refused | ErrorKind::Io | ErrorKind::Busy
            )
    }

    fn count_retry(&self, e: &Error) {
        if matches!(e.kind(), ErrorKind::Refused) {
            self.sh.c.retries_refused.fetch_add(1, Ordering::SeqCst);
        } else {
            self.sh.c.retries_transient.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The commit PUT and its 412 read-back; returns when `seq` is on the
    /// bucket byte for byte.
    fn put_commit(&mut self, bytes: &[u8]) -> Result<(), Halt> {
        let seq = self.entries[0].seq;
        point!(self.sh, "sync.commit.before_put")?;
        let mut attempt = 0u32;
        loop {
            let permit = self.sh.permit(Class::Commit)?;
            match self.sh.net.put_commit(permit, seq, bytes) {
                Ok(Created::Created) => {
                    self.sh.c.commits_put.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                Ok(Created::Exists { .. }) => {
                    if self.read_occupant(seq, bytes)? {
                        break;
                    }
                    // The slot was taken and is empty again: another owner's GC
                    // passed it. Do not send blind: back off, then look at the
                    // slot above (a commit there is a hole, not a free slot);
                    // the gate re-checks the lease on the next turn.
                    self.sh.backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    // The look is retried in place until it answers: a failed
                    // look must never fall through to the PUT.
                    let mut look = 0u32;
                    loop {
                        let permit = self.sh.permit(Class::Commit)?;
                        match self
                            .sh
                            .net
                            .commit_exists(permit, CommitSeq(seq.0.saturating_add(1)))
                        {
                            Ok(true) => {
                                return Err(self.sh.stop_with(StopReason::ChainDiverged {
                                    slot: seq.0,
                                    why: "the slot is empty below a later commit (deleted by another owner)",
                                }))
                            }
                            Ok(false) => break,
                            Err(e) if Self::retryable(&e) => {
                                self.count_retry(&e);
                                self.sh.backoff(look);
                                look = look.saturating_add(1);
                            }
                            Err(e) => return Err(self.local_err(e, "look above a vanished slot")),
                        }
                    }
                }
                Err(e) if Self::retryable(&e) => {
                    self.count_retry(&e);
                    tracing::warn!(commit = seq.0, error = %e, "commit PUT failed; retrying");
                    self.sh.backoff(attempt);
                    attempt = attempt.saturating_add(1);
                }
                Err(e) => return Err(self.local_err(e, "put a commit")),
            }
        }
        point!(self.sh, "sync.commit.after_put")
    }

    /// 412: reads the occupant and decides. `Ok(true)`: byte-equal, published.
    /// `Ok(false)`: the slot is empty again (retry the PUT).
    fn read_occupant(&mut self, seq: CommitSeq, ours: &[u8]) -> Result<bool, Halt> {
        let mut attempt = 0u32;
        let occ = loop {
            let permit = self.sh.permit(Class::Commit)?;
            match self.sh.net.get_commit(permit, seq) {
                Ok(Some(b)) => break b,
                Ok(None) => return Ok(false),
                Err(e) if Self::retryable(&e) => {
                    self.count_retry(&e);
                    self.sh.backoff(attempt);
                    attempt = attempt.saturating_add(1);
                }
                Err(e) => return Err(self.local_err(e, "read the occupant of a slot")),
            }
        };
        let opened = self.sh.d.codec.open_commit(seq, &occ);
        let claimed = self.sh.claimed_slot.load(Ordering::SeqCst);
        let above_own_epoch = claimed != 0 && seq.0 >= claimed;
        let verdict = decide_occupant(
            ours,
            &occ,
            opened.as_ref().map_err(|e| e.kind()),
            &self.entries[0].parent_hash,
            self.tip_epoch,
            self.sh.d.auth.epoch(),
            above_own_epoch,
        );
        match verdict {
            Occupant::Equal => {
                self.sh.c.commit_412_equal.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
            Occupant::Fenced { epoch } => {
                self.sh.d.auth.note_commit_lost(epoch);
                Err(self.sh.latch_fenced())
            }
            Occupant::Raced { epoch } => {
                tracing::warn!(
                    slot = seq.0,
                    epoch = epoch.0,
                    "backlog met a lower-epoch occupant: reconcile again"
                );
                self.sh.go_idle_raced(seq.0, epoch.0);
                Err(Halt::Idle)
            }
            Occupant::Diverged(why) => Err(self
                .sh
                .stop_with(StopReason::ChainDiverged { slot: seq.0, why })),
            Occupant::Unauthenticated => Err(self
                .sh
                .stop_with(StopReason::OccupantUnauthenticated { slot: seq.0 })),
            Occupant::Moved => Err(self.moved(seq)),
            Occupant::Unsupported => {
                Err(self.sh.stop_with(StopReason::Unsupported("a DELTA commit")))
            }
        }
    }

    /// An EPOCH or CONFIG above the tip: confirmed by GET and byte equality.
    fn confirm_control(&mut self, bytes: &[u8]) -> Result<(), Halt> {
        let seq = self.entries[0].seq;
        let mut attempt = 0u32;
        loop {
            let permit = self.sh.permit(Class::Commit)?;
            match self.sh.net.get_commit(permit, seq) {
                Ok(Some(b)) if b == bytes => return Ok(()),
                Ok(Some(_)) => {
                    return Err(self.sh.stop_with(StopReason::ChainDiverged {
                        slot: seq.0,
                        why: "the bucket holds another control commit than the local chain",
                    }))
                }
                Ok(None) => {
                    return Err(self.sh.stop_with(StopReason::ChainDiverged {
                        slot: seq.0,
                        why: "a local control commit is not on the bucket (bucket first)",
                    }))
                }
                Err(e) if Self::retryable(&e) => {
                    self.count_retry(&e);
                    self.sh.backoff(attempt);
                    attempt = attempt.saturating_add(1);
                }
                Err(e) => return Err(self.local_err(e, "read a control commit")),
            }
        }
    }
}
