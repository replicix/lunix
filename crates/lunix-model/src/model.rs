//! The transition relation (plan 02, M2): actions, guards and effects.
//!
//! One [`LunixModel`] is one configuration: [`Params`] fixes the bounds and
//! optionally one [`Mutant`] that disables a single rule. `next_state` is the
//! authority on whether an action is enabled (it returns `None` when a guard
//! fails); `actions` only filters out candidates that cannot apply.

use stateright::{Model, Property};

use crate::props;
use crate::state::{
    bit, names_in, newest_full, slot, Commit, Kind, Lease, Owner, Phase, State, CASE_A, CASE_B,
    CASE_C, CASE_D, CASE_E, COV3_ACQ_LOST, COV3_ACQ_RECLAIM, COV3_CDEL_KEEPS_EPOCH, COV3_CDEL_LATE,
    COV3_EPOCH_EQUAL, COV3_EPOCH_LOST, COV3_RENEW_LOST, COV3_STALE_ATTACH, COVO_ACQ_LOST,
    COVO_AFTER_LEASE_GONE, COVO_FENCED_DETACH, COVO_READBACK, COV_CRASH_PINF_LANDED,
    COV_DEDUP_EVICTED, COV_EVICT_ABSENT, COV_LATE_LANDING, COV_TWO_DELETES, COV_TWO_PUTS,
    COV_ZOMBIE_GC_AFTER_EPOCH, COV_ZOMBIE_PUT_AFTER_EPOCH, TOOK_EXPIRED, TOOK_RELEASED,
    TOOK_STOLEN,
};

/// A rule the checker must notice missing (plan 02, M2 "Mutants").
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Mutant {
    /// A create-only PUT overwrites an occupied slot.
    SkipSlotCheck,
    /// Publication may skip ahead of the first unpublished commit.
    EpochMayDrop,
    /// A commit is published before every object it names is in the bucket.
    PublishBeforeUpload,
    /// A DELETE is sent without the `valid_until` depth rule.
    DeleteWithoutValidUntil,
    /// The collector's roots leave out the names of unpublished commits.
    DeleteUnpublishedNamed,
    /// The rollback floor rises when a commit is cut locally.
    FloorAtLocalCommit,
    /// A renewal writes the lease without `If-Match`.
    RenewWithoutIfMatch,
    /// A takeover ignores the skew allowance.
    NoSkewAllowance,
    /// A dedup hit on an earlier-epoch segment needs no mark of this tenure.
    DedupOldEpochUnmarked,
    /// The EPOCH commit goes at the bucket tip plus 1, ignoring a backlog.
    EpochAtBucketTipWithBacklog,
    /// Orphan collection runs before the own EPOCH is confirmed.
    OrphanGcBeforeEpoch,
    /// A segment is evicted before its commit is published.
    EvictBeforePublish,
    /// The `Unpublished` pin drops when the commit PUT is sent.
    PinDroppedBeforeConfirm,
    /// A claimant publishes or uploads from its pre-reconcile chain.
    UseChainBeforeReconcile,
    /// A reconciled claimant evicts or deletes before its EPOCH is confirmed.
    DestructiveWhileClaiming,
    /// A reconciled claimant marks or deletes a persisted condemned segment.
    MarkWhileClaiming,
    /// A reconciled claimant dedups (references) a segment of its window.
    DedupWhileClaiming,
    /// A reconciled claimant deletes a commit object.
    CommitDeleteWhileClaiming,
    /// The acquire's epoch is the lease's epoch plus one: the chain's epoch
    /// and the pinned epoch are left out of `max(lease, chain, pins) + 1`
    /// (S9; only a deleted lease shows it).
    EpochFromLeaseOnly,
    /// An attach does not refuse a bucket tip below the rollback floor (S10;
    /// only a stale read shows it).
    RollbackUnchecked,
    /// A remote commit delete does not keep the newest EPOCH/CONFIG (G13).
    CommitDeleteNewestConfig,
}

impl Mutant {
    /// The thirteen mutants of the plan, the ones the lead and the Opus
    /// review added, and the three of M2b.
    pub const ALL: [Mutant; 21] = [
        Mutant::SkipSlotCheck,
        Mutant::EpochMayDrop,
        Mutant::PublishBeforeUpload,
        Mutant::DeleteWithoutValidUntil,
        Mutant::DeleteUnpublishedNamed,
        Mutant::FloorAtLocalCommit,
        Mutant::RenewWithoutIfMatch,
        Mutant::NoSkewAllowance,
        Mutant::DedupOldEpochUnmarked,
        Mutant::EpochAtBucketTipWithBacklog,
        Mutant::OrphanGcBeforeEpoch,
        Mutant::EvictBeforePublish,
        Mutant::PinDroppedBeforeConfirm,
        Mutant::UseChainBeforeReconcile,
        Mutant::DestructiveWhileClaiming,
        Mutant::MarkWhileClaiming,
        Mutant::DedupWhileClaiming,
        Mutant::CommitDeleteWhileClaiming,
        Mutant::EpochFromLeaseOnly,
        Mutant::RollbackUnchecked,
        Mutant::CommitDeleteNewestConfig,
    ];

    /// The plan's name of the mutant.
    pub fn name(self) -> &'static str {
        match self {
            Mutant::SkipSlotCheck => "m_skip_slot_check",
            Mutant::EpochMayDrop => "m_epoch_may_drop",
            Mutant::PublishBeforeUpload => "m_publish_before_upload",
            Mutant::DeleteWithoutValidUntil => "m_delete_without_valid_until",
            Mutant::DeleteUnpublishedNamed => "m_delete_unpublished_named",
            Mutant::FloorAtLocalCommit => "m_floor_at_local_commit",
            Mutant::RenewWithoutIfMatch => "m_renew_without_ifmatch",
            Mutant::NoSkewAllowance => "m_no_skew_allowance",
            Mutant::DedupOldEpochUnmarked => "m_dedup_old_epoch_unmarked",
            Mutant::EpochAtBucketTipWithBacklog => "m_epoch_at_bucket_tip_with_backlog",
            Mutant::OrphanGcBeforeEpoch => "m_orphan_gc_before_epoch",
            Mutant::EvictBeforePublish => "m_evict_before_publish",
            Mutant::PinDroppedBeforeConfirm => "m_pin_dropped_before_confirm",
            Mutant::UseChainBeforeReconcile => "m_use_chain_before_reconcile",
            Mutant::DestructiveWhileClaiming => "m_destructive_while_claiming",
            Mutant::MarkWhileClaiming => "m_mark_while_claiming",
            Mutant::DedupWhileClaiming => "m_dedup_while_claiming",
            Mutant::CommitDeleteWhileClaiming => "m_commit_delete_while_claiming",
            Mutant::EpochFromLeaseOnly => "m_epoch_from_lease_only",
            Mutant::RollbackUnchecked => "m_rollback_unchecked",
            Mutant::CommitDeleteNewestConfig => "m_commit_delete_newest_config",
        }
    }

    /// The property the plan names for the mutant. For
    /// `DeleteWithoutValidUntil` this is the depth property `I7d`: the plan
    /// asserts the mutant is *not* required for `I7` itself.
    pub fn invariant(self) -> &'static str {
        match self {
            Mutant::SkipSlotCheck => props::I1,
            Mutant::EpochMayDrop | Mutant::EpochFromLeaseOnly => props::I2,
            Mutant::PublishBeforeUpload
            | Mutant::DedupOldEpochUnmarked
            | Mutant::OrphanGcBeforeEpoch => props::I3,
            Mutant::DeleteWithoutValidUntil => props::I7D,
            Mutant::DeleteUnpublishedNamed | Mutant::PinDroppedBeforeConfirm => props::I8,
            Mutant::FloorAtLocalCommit | Mutant::RollbackUnchecked => props::I9,
            Mutant::CommitDeleteNewestConfig => props::I13,
            Mutant::RenewWithoutIfMatch | Mutant::NoSkewAllowance => props::I5,
            Mutant::EpochAtBucketTipWithBacklog => props::L3,
            Mutant::EvictBeforePublish => props::I10,
            Mutant::UseChainBeforeReconcile
            | Mutant::DestructiveWhileClaiming
            | Mutant::MarkWhileClaiming
            | Mutant::DedupWhileClaiming
            | Mutant::CommitDeleteWhileClaiming => props::I12,
        }
    }
}

/// A scenario family of the M2b widening (see [`Params::family`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Family {
    /// S1 and S2: guards by the owner's own record, dedup on evicted segments.
    OwnRecord,
    /// S3: per-owner, per-process requests in flight.
    Procs,
    /// S4: lost responses and the commit delete in flight.
    LostResponses,
    /// S6: a `Fenced` owner detaches and attaches again.
    FencedDetach,
    /// S9 and S10: a deleted lease and a stale bucket tip.
    LeaseAndTip,
    /// Every switch at once (smaller slot bound than the single families).
    Wide,
}

impl Family {
    /// Every family.
    pub const ALL: [Family; 6] = [
        Family::OwnRecord,
        Family::Procs,
        Family::LostResponses,
        Family::FencedDetach,
        Family::LeaseAndTip,
        Family::Wide,
    ];
}

/// The bounds of one run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    /// Owners in play (at most 3).
    pub owners: u8,
    /// Commit slots (at most 6).
    pub slots: u8,
    /// Last tick.
    pub tmax: i8,
    /// Lease time to live, in ticks.
    pub ttl: i8,
    /// The skew allowance and the largest clock offset when the lease is
    /// honoured.
    pub skew: i8,
    /// Ticks between `valid_until` and the terminal fence.
    pub grace: i8,
    /// Highest epoch.
    pub emax: u8,
    /// Segment ids per epoch.
    pub obj: u8,
    /// Most local commits an owner keeps unpublished.
    pub backlog: u8,
    /// Most lease renewals in one tenure.
    pub renew_max: u8,
    /// Most local FULLs in one tenure.
    pub cut_max: u8,
    /// Most crashes in a run.
    pub crash_max: u8,
    /// A DELETE is sent only this many ticks before `valid_until` at the
    /// latest.
    pub del_margin: i8,
    /// Explore `Pause` and `Resume` (a flag that only differs from a delayed
    /// step in that requests land unseen, which `LandPub`/`LandGc` also
    /// cover).
    pub pause: bool,
    /// Configuration 2: `Steal` is always enabled and clock offsets are not
    /// explored (a steal covers every takeover time any offset allows).
    pub advisory: bool,
    /// Record coverage bits (adds states; used by the coverage test only).
    pub track: bool,
    /// M2b S1: the guards of evict and publish read the owner's own record
    /// (the commits it published, its tip's own set) and not the true bucket.
    pub own_record: bool,
    /// M2b S2: a dedup hit may target a known, evicted segment (cross-epoch
    /// rule unchanged).
    pub dedup_evicted: bool,
    /// M2b S3: per-owner, per-process requests in flight. A request of a dead
    /// process or a past attach lands unseen, also after its successor's
    /// EPOCH; there is no system-wide limit of one PUT and one DELETE.
    pub procs: bool,
    /// M2b S4: lost responses of the EPOCH PUT, the lease acquire and the
    /// lease renewal (the 412 byte-equal outcome is then reached).
    pub lost_resp: bool,
    /// M2b S4: a commit-object DELETE is sent under the depth fence, lands
    /// later, and keeps the newest EPOCH/CONFIG (G13).
    pub cdel_flight: bool,
    /// M2b S6: a `Fenced` owner may detach (and acquire again) without a
    /// crash.
    pub fenced_detach: bool,
    /// M2b S9: the lease object may be deleted while no tenure is valid
    /// (`Missing`), so the epoch rule's chain and pin terms matter.
    pub lease_gone: bool,
    /// M2b S10: an attach reconcile may read a stale (shorter) bucket tip.
    pub stale_reads: bool,
    /// The rule to disable, if any.
    pub mutant: Option<Mutant>,
}

impl Params {
    /// Configuration 1: the lease is honoured, skew within the allowance.
    pub fn normal() -> Self {
        Self {
            owners: 2,
            slots: 6,
            tmax: 8,
            ttl: 3,
            skew: 1,
            grace: 1,
            emax: 3,
            obj: 3,
            backlog: 2,
            renew_max: 2,
            cut_max: 2,
            crash_max: 2,
            del_margin: 1,
            advisory: false,
            pause: false,
            track: false,
            own_record: true,
            dedup_evicted: true,
            procs: true,
            lost_resp: true,
            cdel_flight: true,
            fenced_detach: true,
            lease_gone: true,
            stale_reads: true,
            mutant: None,
        }
    }

    /// The same bounds with every M2b widening switched off: the model of
    /// the M2 gate.
    pub fn narrow(self) -> Self {
        Self {
            own_record: false,
            dedup_evicted: false,
            procs: false,
            lost_resp: false,
            cdel_flight: false,
            fenced_detach: false,
            lease_gone: false,
            stale_reads: false,
            ..self
        }
    }

    /// Configuration 2: three owners, five slots, the lease advisory.
    pub fn steal() -> Self {
        Self {
            owners: 3,
            slots: 5,
            advisory: true,
            ..Self::normal()
        }
    }

    /// Bound A (lead decision 2026-12-06): two owners, three epochs, two
    /// segments per epoch, budgets per tenure, tick 3. Complete under
    /// owner symmetry within the gate's time and memory. The M2b switches are
    /// off here (the M2 model); the families widen it.
    pub fn gate_two() -> Self {
        Self {
            owners: 2,
            slots: 5,
            tmax: 2,
            emax: 3,
            obj: 2,
            backlog: 2,
            renew_max: 1,
            cut_max: 2,
            crash_max: 1,
            ..Self::normal().narrow()
        }
    }

    /// Bound C: three owners, the smallest bounds in which the third owner
    /// takes the lease after two other tenures.
    pub fn gate_steal() -> Self {
        Self {
            owners: 3,
            slots: 4,
            tmax: 2,
            emax: 3,
            obj: 2,
            backlog: 1,
            renew_max: 1,
            cut_max: 1,
            crash_max: 1,
            advisory: true,
            ..Self::normal().narrow()
        }
    }

    /// A family of M2b (scenario family): small exhaustive bounds with only
    /// the switches the family widens on, each complete within the gate's 30
    /// minutes and 8 GiB (the bounds and the sizes are in the report).
    pub fn family(f: Family) -> Self {
        let a = Self::gate_two();
        match f {
            Family::OwnRecord => Self {
                own_record: true,
                dedup_evicted: true,
                ..a
            },
            Family::Procs => Self {
                procs: true,
                slots: 4,
                crash_max: 2,
                ..a
            },
            Family::LostResponses => Self {
                lost_resp: true,
                cdel_flight: true,
                slots: 4,
                renew_max: 2,
                ..a
            },
            Family::FencedDetach => Self {
                fenced_detach: true,
                ..a
            },
            Family::LeaseAndTip => Self {
                lease_gone: true,
                stale_reads: true,
                slots: 4,
                obj: 1,
                ..a
            },
            Family::Wide => Self {
                own_record: true,
                dedup_evicted: true,
                procs: true,
                lost_resp: true,
                cdel_flight: true,
                fenced_detach: true,
                lease_gone: true,
                stale_reads: true,
                slots: 4,
                obj: 1,
                cut_max: 1,
                ..a
            },
        }
    }

    /// The same bounds with one mutant.
    pub fn with_mutant(self, m: Mutant) -> Self {
        Self {
            mutant: Some(m),
            ..self
        }
    }

    fn total_ids(&self) -> u8 {
        self.emax * self.obj
    }
}

/// One named transition. The first field is the acting owner.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Action {
    /// The global tick advances.
    Tick,
    /// The process stops taking steps.
    Pause(u8),
    /// The process resumes with stale beliefs.
    Resume(u8),
    /// The process dies; its requests in flight may still land.
    Crash(u8),
    /// A dead process restarts (persisted state kept).
    Restart(u8),
    /// Lease acquire (fields: `Steal`, the acquirer's wall-clock offset).
    Acquire(u8, bool, i8),
    /// Lease renewal with `If-Match` (field: the writer's wall-clock offset).
    Renew(u8, i8),
    /// Graceful detach: release the lease.
    Release(u8),
    /// The fence machine: `Live` to `Fencing`, `Fencing` to `Fenced`.
    SelfFence(u8),
    /// Attach reconcile (cases a-e).
    Reconcile(u8),
    /// The EPOCH commit is created on the bucket.
    EpochPut(u8),
    /// The EPOCH commit is installed locally.
    EpochInstall(u8),
    /// A guest write enters the journal.
    Write(u8),
    /// A local FULL: segments to drop from the live set, and a fresh one.
    Full(u8, u16, bool),
    /// A local FULL that names an existing segment (a dedup hit).
    Reference(u8, u8),
    /// The publisher sends a PUT of a segment.
    Upload(u8, u8),
    /// The publisher sends the PUT of its next commit.
    Publish(u8),
    /// Only the `m_epoch_may_drop` mutant: the PUT of the commit after the
    /// next one, before the next one is confirmed.
    PublishAhead(u8),
    /// The publisher's request lands; the flag says whether its owner sees
    /// the response (a lost response leaves the owner's beliefs as they were).
    LandPub(u8, bool),
    /// The collector's DELETE lands (flag as for `LandPub`).
    LandGc(u8, bool),
    /// A mark: condemn what no root names.
    Mark(u8),
    /// Recheck and send a DELETE of a condemned segment.
    Delete(u8, u8),
    /// Send a DELETE of an earlier-epoch orphan.
    Orphan(u8, u8),
    /// Delete the oldest commit object below the owner's window.
    DelCommit(u8),
    /// Drop a local copy.
    Evict(u8, u8),
    /// A request of a dead process or a past attach lands: its commit PUT.
    LandOldPub(u8),
    /// A request of a dead process or a past attach lands: its DELETE.
    LandOldGc(u8),
    /// A commit-object DELETE lands.
    LandCDel(u8),
    /// The EPOCH commit is created but the response is lost.
    EpochPutLost(u8),
    /// Lease acquire that applied, response lost (fields as for `Acquire`).
    AcquireLost(u8, bool, i8),
    /// Lease renewal that applied, response lost.
    RenewLost(u8, i8),
    /// A `Fenced` owner detaches (the process goes on).
    Detach(u8),
    /// Attach reconcile against a stale bucket tip: the number of commit
    /// slots the stale read shows.
    ReconcileStale(u8, u8),
    /// The lease object is deleted.
    LeaseDelete,
    /// The lost acquire is read back (rule 11): our own body, same epoch.
    AcquireReadBack(u8),
}

impl Action {
    /// The acting owner, `None` for the environment.
    pub fn actor(&self) -> Option<u8> {
        match *self {
            Action::Tick | Action::LeaseDelete => None,
            Action::Pause(o)
            | Action::Resume(o)
            | Action::Crash(o)
            | Action::Restart(o)
            | Action::Acquire(o, _, _)
            | Action::Renew(o, _)
            | Action::Release(o)
            | Action::SelfFence(o)
            | Action::Reconcile(o)
            | Action::EpochPut(o)
            | Action::EpochInstall(o)
            | Action::Write(o)
            | Action::Full(o, _, _)
            | Action::Reference(o, _)
            | Action::Upload(o, _)
            | Action::Publish(o)
            | Action::PublishAhead(o)
            | Action::LandPub(o, _)
            | Action::LandGc(o, _)
            | Action::Mark(o)
            | Action::Delete(o, _)
            | Action::Orphan(o, _)
            | Action::DelCommit(o)
            | Action::Evict(o, _)
            | Action::LandOldPub(o)
            | Action::LandOldGc(o)
            | Action::LandCDel(o)
            | Action::EpochPutLost(o)
            | Action::AcquireLost(o, _, _)
            | Action::RenewLost(o, _)
            | Action::Detach(o)
            | Action::AcquireReadBack(o)
            | Action::ReconcileStale(o, _) => Some(o),
        }
    }
}

/// The Stateright model of one configuration.
#[derive(Clone, Copy, Debug)]
pub struct LunixModel {
    /// The bounds and the mutant.
    pub p: Params,
}

impl LunixModel {
    /// A model with the given bounds.
    pub fn new(p: Params) -> Self {
        Self { p }
    }

    /// The wall-clock offsets a lease write or a takeover check may use: the
    /// two extremes of the allowance (an offset inside them only delays a
    /// takeover), or none when the lease is advisory.
    fn offsets(&self) -> Vec<i8> {
        if self.p.advisory {
            vec![0]
        } else {
            vec![-self.p.skew, self.p.skew]
        }
    }

    /// True while the owner's chain is stale by design (I12).
    fn pre_reconcile(w: &Owner) -> bool {
        w.phase == Phase::Claiming && !w.reconciled
    }

    /// True for a reconciled claimant that a mutant lets collect.
    fn claim_gc(&self, w: &Owner) -> bool {
        w.phase == Phase::Claiming
            && w.reconciled
            && (self.is(Mutant::OrphanGcBeforeEpoch) || self.is(Mutant::DestructiveWhileClaiming))
    }

    /// True for a reconciled claimant that mutant `m` lets act.
    fn claim_open(&self, w: &Owner, m: Mutant) -> bool {
        w.phase == Phase::Claiming && w.reconciled && self.is(m)
    }

    fn is(&self, m: Mutant) -> bool {
        self.p.mutant == Some(m)
    }

    /// The segments a mark and a recheck treat as live for owner `w`: the
    /// names of the FULLs from the window of its newest confirmed FULL, plus
    /// every FULL above its pin (the `Unpublished` roots).
    pub fn roots(&self, w: &Owner) -> u16 {
        Self::roots_of(w, self.is(Mutant::DeleteUnpublishedNamed))
    }

    /// The same roots without any mutant (what the invariants judge by);
    /// `drop_unpublished` leaves the `Unpublished` roots out.
    pub fn roots_of(w: &Owner, drop_unpublished: bool) -> u16 {
        let upto = w.pubtip.min(w.ltip);
        let w0 = newest_full(&w.lchain, upto).map_or(0, |(i, _)| i);
        let confirmed = names_in(&w.lchain, w0, upto);
        if drop_unpublished {
            confirmed
        } else {
            confirmed | names_in(&w.lchain, w.pin.min(w.ltip), w.ltip)
        }
    }

    /// Names of the FULLs the owner has not confirmed on the bucket.
    pub fn unpublished_names(w: &Owner) -> u16 {
        names_in(&w.lchain, w.pubtip, w.ltip)
    }

    /// Names of the FULLs the owner has confirmed on the bucket (the
    /// commits whose publication its own record shows).
    pub fn published_names(w: &Owner) -> u16 {
        names_in(&w.lchain, 0, w.pubtip.min(w.ltip))
    }

    /// Epoch of segment `id`.
    pub fn id_epoch(&self, id: u8) -> u8 {
        id / self.p.obj + 1
    }

    fn id_of(&self, epoch: u8, n: u8) -> u8 {
        (epoch - 1) * self.p.obj + n
    }

    /// The validity end of an owner that renews at tick `t`.
    fn valid_end(&self, t: i8) -> i8 {
        t + self.p.ttl - self.p.skew
    }

    /// The ETag a write by owner `o` produces. Only equality with the ETag an
    /// owner holds is ever asked, and another owner's write always differs
    /// from it; two writes by one owner are told apart by the owner itself
    /// (it always holds its last), so one value per writer is a faithful
    /// version and keeps a counter from multiplying states.
    fn etag_of(o: u8) -> u8 {
        o + 1
    }

    /// The segments an owner's index knows: local copies and the evicted one.
    fn known(w: &Owner) -> u16 {
        w.local | if w.ev > 0 { bit(w.ev - 1) } else { 0 }
    }

    fn new_commit(w: &Owner, o: u8, names: u16) -> Commit {
        let cut = newest_full(&w.lchain, w.ltip).map_or(0, |(_, c)| c.cut) + 1;
        Commit {
            kind: Kind::Full,
            epoch: w.epoch,
            owner: o,
            names,
            cut,
        }
    }

    /// Raises the verified tip, the pin and the floor together.
    fn confirm(&self, w: &mut Owner, sl: u8, c: &Commit) {
        if sl == w.pubtip {
            w.pubtip = sl + 1;
            w.pin = w.pin.max(w.pubtip);
            w.floor = w.floor.max(w.pubtip);
            w.pin_epoch = w.pin_epoch.max(c.epoch);
        }
    }

    fn append_full(&self, w: &mut Owner, o: u8, names: u16) {
        let c = Self::new_commit(w, o, names);
        w.lchain[usize::from(w.ltip)] = Some(c);
        w.ltip += 1;
        w.jdirty = false;
        w.cuts += 1;
        if self.is(Mutant::FloorAtLocalCommit) {
            w.floor = w.ltip;
        }
    }

    /// The attach reconcile. `view` is the number of commit slots a stale read
    /// of the bucket shows (`None`: the true bucket).
    fn reconcile(&self, s: &State, o: u8, view: Option<u8>) -> Option<State> {
        let mut w = *s.ow(o);
        if w.phase != Phase::Claiming || w.reconciled || w.paused || w.pinf.is_some() {
            return None;
        }
        let mut n = *s;
        let bt_true = s.btip();
        if view.is_some_and(|v| v >= bt_true) {
            return None; // not stale: the plain reconcile covers it
        }
        let bt = view.unwrap_or(bt_true);
        let seen = |i: u8| if i < bt { s.bview(i) } else { None };
        let bf = newest_full(&s.bucket.commits, bt).map_or(0, |(i, _)| i);
        let fl = w.floor;
        let rollback = fl > bt;
        if rollback && !self.is(Mutant::RollbackUnchecked) {
            return None; // Rollback: refused
        }
        if fl > 0 && !rollback {
            // R4: walk from the tip down to the floor's height. It cannot
            // complete only when another tenure's GC deleted a link on the
            // way; then attach only if the window's commit shows another
            // owner has held the volume since (FloorBelowRetained), else
            // ForkUnverifiable. With every link present the local commit at
            // the floor must be the bucket's (else Fork).
            let walk_deleted = (fl - 1..bf).any(|i| s.bucket.cdel & (1u8 << i) != 0);
            if walk_deleted {
                let e = s.bucket.commits[usize::from(bf)].map(|c| c.epoch)?;
                if e <= w.pin_epoch {
                    return None; // ForkUnverifiable
                }
            } else if slot(&w.lchain, fl - 1) != seen(fl - 1) {
                return None; // Fork
            }
        }
        let mut k = fl;
        while k < w.ltip.min(bt) && slot(&w.lchain, k).is_some() && slot(&w.lchain, k) == seen(k) {
            k += 1;
        }
        let mut has_full = false;
        let mut other_owner = false;
        let mut rival = false;
        for i in k..bt {
            match seen(i) {
                Some(c) => {
                    rival |= c.epoch >= w.epoch;
                    has_full |= c.kind == Kind::Full;
                    other_owner |= c.owner != o;
                }
                None if i >= bf => return None, // ChainGap inside the window
                None => {}
            }
        }
        if rival {
            w.phase = Phase::Fenced;
            n.owners[usize::from(o)] = w;
            return Some(n);
        }
        let tip_epoch = |upto: u8| (0..upto).rev().find_map(seen).map_or(0, |c| c.epoch);
        let ahead = w.ltip > k;
        let case;
        if k == bt {
            case = if ahead { CASE_B } else { CASE_A };
            w.pubtip = k;
        } else if !has_full && !ahead {
            case = CASE_C;
            for i in k..bt {
                w.lchain[usize::from(i)] = seen(i);
            }
            w.ltip = bt;
            w.pubtip = bt;
        } else {
            let mut c = CASE_E;
            if ahead || w.jdirty {
                c |= CASE_D;
                if ahead && !other_owner {
                    n.ghost.honest_loss = true;
                }
                for i in k..w.ltip {
                    w.lchain[usize::from(i)] = None;
                }
                w.ltip = k;
                w.jdirty = false;
            }
            for i in 0..bt {
                w.lchain[usize::from(i)] = seen(i);
            }
            w.ltip = bt;
            w.pubtip = bt;
            let window = seen(bf).map_or(0, |c| c.names);
            w.local &= window;
            w.ev = 0;
            w.condemned = 0;
            w.marked_live = 0;
            case = c;
        }
        w.pin = w.pubtip;
        w.floor = w.pubtip;
        w.pin_epoch = w.pin_epoch.max(tip_epoch(w.pubtip));
        w.reconciled = true;
        // I11: the local chain and the bucket's are prefix-related.
        let m = w.ltip.min(bt);
        if (0..m).any(|i| !s.agrees(&w, i)) {
            n.ghost.rec_viol = true;
        }
        n.ghost.rollback_att |= rollback;
        if self.p.track {
            n.ghost.cases |= case;
            if view.is_some() {
                n.ghost.cov3 |= COV3_STALE_ATTACH;
            }
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn acquire(&self, s: &State, o: u8, steal: bool, off: i8, lost: bool) -> Option<State> {
        let w0 = s.ow(o);
        if w0.phase != Phase::Idle {
            return None;
        }
        let mut n = *s;
        let lease = s.bucket.lease;
        let lease_epoch = lease.map_or(0, |l| l.epoch);
        // The plan's epoch rule: max(lease, chain, pins.max_epoch) + 1.
        let base = if self.is(Mutant::EpochFromLeaseOnly) {
            lease_epoch
        } else {
            lease_epoch.max(s.chain_epoch()).max(w0.pin_epoch)
        };
        let epoch = base + 1;
        if epoch > self.p.emax {
            return None;
        }
        let allowance = if self.is(Mutant::NoSkewAllowance) {
            0
        } else {
            self.p.skew
        };
        let wall = s.t + off;
        let mut how = 0;
        let mut reclaim = false;
        let ok = match lease {
            None => true,
            Some(l) => {
                if steal {
                    how = TOOK_STOLEN;
                    true
                } else if l.released {
                    how = TOOK_RELEASED;
                    true
                } else if l.owner == o && w0.lease_own == l.epoch {
                    reclaim = true;
                    true
                } else if wall >= l.deadline + allowance {
                    how = TOOK_EXPIRED;
                    true
                } else {
                    false
                }
            }
        };
        if !ok {
            return None;
        }
        let etag = Self::etag_of(o);
        n.bucket.lease = Some(Lease {
            epoch,
            owner: o,
            deadline: wall + self.p.ttl,
            released: false,
            etag,
        });
        let mut w = *w0;
        if lost {
            // The CAS applied and the response is lost: the process still
            // holds the proof it wrote before the CAS (`lease_own`) and tries
            // again; the retry takes the reclaim path.
            w.lease_own = epoch;
            w.acq_lost = epoch;
            w.acq_t = s.t;
            if self.p.track {
                w.cov |= COVO_ACQ_LOST;
                n.ghost.cov3 |= COV3_ACQ_LOST;
            }
            n.owners[usize::from(o)] = w;
            return Some(n);
        }
        w.phase = Phase::Claiming;
        w.acq_lost = 0;
        w.acq_t = 0;
        w.epoch = epoch;
        w.etag = etag;
        w.vu = self.valid_end(s.t);
        w.lease_own = epoch;
        w.alloc = 0;
        w.renews = 0;
        w.cuts = 0;
        w.reconciled = false;
        w.epoch_conf = false;
        w.marked_live = 0;
        w.ep_slot = None;
        if self.p.track {
            n.ghost.cases |= how;
            if reclaim && w.cov & COVO_ACQ_LOST != 0 {
                n.ghost.cov3 |= COV3_ACQ_RECLAIM;
            }
            if lease.is_none() && s.ghost.lease_dels > 0 {
                w.cov |= COVO_AFTER_LEASE_GONE;
            }
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    /// Rule 11 after a lost acquire: the read-back finds the process's own
    /// body, so the attach goes on at the same epoch, with the validity of
    /// the first attempt's send time.
    fn acquire_readback(&self, s: &State, o: u8) -> Option<State> {
        let w0 = s.ow(o);
        let l = s.bucket.lease?;
        if !self.p.lost_resp
            || w0.phase != Phase::Idle
            || w0.acq_lost == 0
            || l.owner != o
            || l.released
            || l.epoch != w0.acq_lost
            || l.etag != Self::etag_of(o)
        {
            return None;
        }
        let mut w = *w0;
        w.phase = Phase::Claiming;
        w.epoch = l.epoch;
        w.etag = l.etag;
        w.vu = self.valid_end(w0.acq_t);
        w.acq_lost = 0;
        w.acq_t = 0;
        w.alloc = 0;
        w.renews = 0;
        w.cuts = 0;
        w.reconciled = false;
        w.epoch_conf = false;
        w.marked_live = 0;
        w.ep_slot = None;
        let mut n = *s;
        if self.p.track {
            w.cov |= COVO_READBACK;
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn renew(&self, s: &State, o: u8, off: i8, lost: bool) -> Option<State> {
        let mut w = *s.ow(o);
        if !w.runs() {
            return None;
        }
        let mut n = *s;
        let held = s.bucket.lease.filter(|l| l.etag == w.etag);
        if held.is_some() || self.is(Mutant::RenewWithoutIfMatch) {
            let etag = Self::etag_of(o);
            let renewed = Lease {
                epoch: w.epoch,
                owner: o,
                deadline: s.t + off + self.p.ttl,
                released: false,
                etag,
            };
            if (s.bucket.lease == Some(renewed) && w.vu == self.valid_end(s.t))
                || w.renews >= self.p.renew_max
            {
                return None; // nothing changes, or the tenure's renewals are spent
            }
            w.renews += 1;
            n.bucket.lease = Some(renewed);
            if lost {
                // Applied, response lost: the owner keeps its old validity (a
                // renewal is valid from its send time only once it is known).
                // The retry reads back its own body and counts as a renewal;
                // here that is the next `Renew`.
                if self.p.track {
                    n.ghost.cov3 |= COV3_RENEW_LOST;
                }
                n.owners[usize::from(o)] = w;
                return Some(n);
            }
            w.etag = etag;
            w.vu = self.valid_end(s.t);
            if w.phase == Phase::Fencing {
                w.phase = if w.epoch_conf {
                    Phase::Live
                } else {
                    Phase::Claiming
                };
            }
        } else if lost {
            return None; // a rejected CAS has no applied-then-lost variant
        } else {
            w.phase = Phase::Fenced;
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn epoch_put(&self, s: &State, o: u8, lost: bool) -> Option<State> {
        let mut w = *s.ow(o);
        if w.phase != Phase::Claiming || !w.reconciled || w.ep_slot.is_some() || w.paused {
            return None;
        }
        let bug = self.is(Mutant::EpochAtBucketTipWithBacklog);
        if !bug && w.pubtip != w.ltip {
            return None; // the backlog is published first
        }
        let sl = if bug { s.btip() } else { w.ltip };
        if sl >= self.p.slots {
            return None;
        }
        let mut n = *s;
        let new = Commit {
            kind: Kind::Epoch,
            epoch: w.epoch,
            owner: o,
            names: 0,
            cut: newest_full(&w.lchain, w.ltip).map_or(0, |(_, c)| c.cut),
        };
        let idx = usize::from(sl);
        if lost && s.bucket.commits[idx].is_some() {
            return None; // only a created PUT has a lost response
        }
        match s.bucket.commits[idx] {
            None => {
                n.bucket.commits[idx] = Some(new);
                if lost {
                    // Created, response lost: the bucket holds our EPOCH and
                    // the owner does not know; its retry gets a 412 whose
                    // occupant is byte-equal.
                    if self.p.track {
                        n.ghost.cov3 |= COV3_EPOCH_LOST;
                    }
                } else {
                    w.ep_slot = Some(sl);
                }
            }
            Some(_) if self.is(Mutant::SkipSlotCheck) => {
                n.bucket.commits[idx] = Some(new);
                n.ghost.i1_viol = true;
                w.ep_slot = Some(sl);
            }
            Some(c) if c == new => {
                // 412 whose occupant is byte-equal to ours (rule 11): success.
                w.ep_slot = Some(sl);
                if self.p.track {
                    n.ghost.cov3 |= COV3_EPOCH_EQUAL;
                }
            }
            Some(c) => {
                if c.epoch >= w.epoch {
                    w.phase = Phase::Fenced;
                } else if c.kind == Kind::Epoch {
                    // adopt the zombie's control commit and retry above it
                    w.lchain[idx] = Some(c);
                    w.ltip = sl + 1;
                    w.pubtip = w.ltip;
                    w.pin = w.ltip;
                    w.floor = w.ltip;
                    w.pin_epoch = w.pin_epoch.max(c.epoch);
                } else {
                    w.reconciled = false; // a FULL: back to reconcile (d)/(e)
                }
            }
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn epoch_install(&self, s: &State, o: u8) -> Option<State> {
        let mut w = *s.ow(o);
        let sl = w.ep_slot?;
        if w.phase != Phase::Claiming || w.paused {
            return None;
        }
        let mut n = *s;
        let c = s.bucket.commits[usize::from(sl)]?;
        if w.ltip > sl {
            // Only the mutant gets here: the slot is taken by a local FULL of
            // the backlog, which is set aside.
            let other = (sl..self.p.slots)
                .filter_map(|i| s.bview(i))
                .any(|b| b.owner != o);
            if !other {
                n.ghost.honest_loss = true;
            }
            for i in sl..w.ltip {
                w.lchain[usize::from(i)] = None;
            }
            w.ltip = sl;
            w.jdirty = false;
        }
        if w.ltip != sl {
            return None;
        }
        w.lchain[usize::from(sl)] = Some(c);
        w.ltip = sl + 1;
        w.pubtip = w.ltip;
        w.pin = w.ltip;
        w.floor = w.ltip;
        w.pin_epoch = w.pin_epoch.max(c.epoch);
        w.epoch_conf = true;
        w.phase = Phase::Live;
        w.ep_slot = None;
        if self.p.track {
            n.ghost.epoch_owners |= 1 << o;
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    /// Coverage: a request lands after a higher EPOCH is on the bucket.
    fn late_epoch(s: &State, epoch: u8) -> bool {
        s.bucket
            .commits
            .iter()
            .flatten()
            .any(|c| c.kind == Kind::Epoch && c.epoch > epoch)
    }

    fn land_pub(&self, s: &State, o: u8, seen: bool) -> Option<State> {
        let mut w = *s.ow(o);
        let sl = w.pinf?;
        w.pinf = None;
        let mut n = *s;
        if self.p.track {
            if let Some(c) = slot(&w.lchain, sl) {
                if Self::late_epoch(s, c.epoch) {
                    n.ghost.cov2 |= COV_LATE_LANDING;
                }
            }
            if w.phase == Phase::Idle {
                n.ghost.cov2 |= COV_CRASH_PINF_LANDED;
            }
        }
        if let Some(c) = slot(&w.lchain, sl) {
            let idx = usize::from(sl);
            let occupant = s.bucket.commits[idx];
            let created = occupant.is_none() || self.is(Mutant::SkipSlotCheck);
            if created {
                n.bucket.commits[idx] = Some(c);
                n.ghost.i1_viol |= occupant.is_some();
            }
            if seen && w.runs() {
                match occupant {
                    Some(oc) if !created && oc != c => {
                        if w.phase == Phase::Claiming && oc.epoch < w.epoch {
                            w.reconciled = false;
                        } else {
                            w.phase = Phase::Fenced;
                        }
                    }
                    _ => {
                        if created && w.phase == Phase::Claiming && c.epoch < w.epoch {
                            n.ghost.backlog_pub = true;
                        }
                        self.confirm(&mut w, sl, &c);
                    }
                }
            }
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    /// The commit PUT of a dead process or a past attach lands. Nobody sees
    /// its response; only the bucket changes.
    fn land_old_pub(&self, s: &State, o: u8) -> Option<State> {
        let mut w = *s.ow(o);
        let (sl, c) = w.zp?;
        w.zp = None;
        let mut n = *s;
        if self.p.track {
            let own_later_epoch = s
                .bucket
                .commits
                .iter()
                .flatten()
                .any(|b| b.kind == Kind::Epoch && b.owner == o && b.epoch > c.epoch);
            if own_later_epoch {
                n.ghost.cov2 |= COV_ZOMBIE_PUT_AFTER_EPOCH;
            }
            if Self::late_epoch(s, c.epoch) {
                n.ghost.cov2 |= COV_LATE_LANDING;
            }
            n.ghost.cov2 |= COV_CRASH_PINF_LANDED;
        }
        let idx = usize::from(sl);
        let occupant = s.bucket.commits[idx];
        if occupant.is_none() || self.is(Mutant::SkipSlotCheck) {
            n.bucket.commits[idx] = Some(c);
            n.ghost.i1_viol |= occupant.is_some();
        }
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    /// The DELETE of a dead process or a past attach lands.
    fn land_old_gc(&self, s: &State, o: u8) -> Option<State> {
        let mut w = *s.ow(o);
        let id = w.zginf?;
        w.zginf = None;
        let mut n = *s;
        if self.p.track {
            let ep = w.zginf_ep;
            let own_later_epoch = s
                .bucket
                .commits
                .iter()
                .flatten()
                .any(|b| b.kind == Kind::Epoch && b.owner == o && b.epoch > ep);
            if own_later_epoch {
                n.ghost.cov2 |= COV_ZOMBIE_GC_AFTER_EPOCH;
            }
            if Self::late_epoch(s, ep) {
                n.ghost.cov2 |= COV_LATE_LANDING;
            }
            n.ghost.del_landed = true;
        }
        w.zginf_ep = 0;
        n.bucket.objs &= !bit(id);
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    /// A commit-object DELETE lands (late or not): the slot is gone.
    fn land_cdel(&self, s: &State, o: u8) -> Option<State> {
        let mut w = *s.ow(o);
        let v = w.cinf?;
        w.cinf = None;
        let mut n = *s;
        if self.p.track && !(w.phase == Phase::Live && s.t < w.vu) {
            n.ghost.cov3 |= COV3_CDEL_LATE;
        }
        n.bucket.cdel |= 1u8 << v;
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn mark(&self, s: &State, o: u8) -> Option<State> {
        let mut w = *s.ow(o);
        let claimant = self.claim_open(&w, Mutant::MarkWhileClaiming);
        if !(w.phase == Phase::Live || claimant) || w.paused {
            return None;
        }
        let r = self.roots(&w);
        let known = Self::known(&w);
        let cond = w.condemned | (known & !r);
        let live = w.marked_live | (known & r);
        if cond == w.condemned && live == w.marked_live {
            return None;
        }
        w.condemned = cond;
        w.marked_live = live;
        let mut n = *s;
        n.ghost.i12_viol |= claimant;
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn send_delete(&self, s: &State, o: u8, id: u8, orphan: bool) -> Option<State> {
        let mut w = *s.ow(o);
        let phase_ok = w.phase == Phase::Live
            || (orphan && self.claim_gc(&w))
            || (!orphan && self.claim_open(&w, Mutant::MarkWhileClaiming));
        let busy = if self.p.procs {
            w.ginf.is_some()
        } else {
            s.owners.iter().any(|x| x.ginf.is_some())
        };
        if !phase_ok || w.paused || busy || s.bucket.objs & bit(id) == 0 {
            return None;
        }
        if orphan {
            if self.id_epoch(id) >= w.epoch || (!w.reconciled && w.phase == Phase::Claiming) {
                return None;
            }
        } else if w.condemned & bit(id) == 0 {
            return None;
        }
        if self.roots(&w) & bit(id) != 0 {
            return None;
        }
        let late = !(phase_ok && s.t + self.p.del_margin <= w.vu);
        if late && !self.is(Mutant::DeleteWithoutValidUntil) {
            return None;
        }
        let mut n = *s;
        // I8: the sender's own unpublished commits name nothing it deletes.
        let named_unpublished = (0u8..).zip(w.lchain.iter()).any(|(i, c)| match c {
            Some(c) if c.kind == Kind::Full => {
                c.names & bit(id) != 0 && s.bucket.commits[usize::from(i)] != Some(*c)
            }
            _ => false,
        });
        n.ghost.i8_viol |= named_unpublished;
        n.ghost.late_del |= late;
        n.ghost.i12_viol |= w.phase == Phase::Claiming;
        if self.p.track && s.owners.iter().any(|x| x.ginf.is_some()) {
            n.ghost.cov2 |= COV_TWO_DELETES;
        }
        w.ginf = Some(id);
        w.ginf_ep = w.epoch;
        w.condemned |= bit(id);
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn full(&self, s: &State, o: u8, drop: u16, add: bool) -> Option<State> {
        let mut w = *s.ow(o);
        if w.phase != Phase::Live
            || w.paused
            || s.t >= w.vu
            || w.ltip >= self.p.slots
            || w.ltip - w.pubtip >= self.p.backlog
            || w.cuts >= self.p.cut_max
        {
            return None;
        }
        let base = newest_full(&w.lchain, w.ltip).map_or(0, |(_, c)| c.names);
        let mut names = base & !drop;
        if add {
            if w.alloc >= self.p.obj {
                return None;
            }
            let id = self.id_of(w.epoch, w.alloc);
            w.alloc += 1;
            w.local |= bit(id);
            names |= bit(id);
        }
        if names == base {
            return None;
        }
        self.append_full(&mut w, o, names);
        let mut n = *s;
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn reference(&self, s: &State, o: u8, id: u8) -> Option<State> {
        let mut w = *s.ow(o);
        let claimant = self.claim_open(&w, Mutant::DedupWhileClaiming);
        if !(w.phase == Phase::Live || claimant)
            || w.paused
            || s.t >= w.vu
            || w.ltip >= self.p.slots
            || w.ltip - w.pubtip >= self.p.backlog
            || w.cuts >= self.p.cut_max
        {
            return None;
        }
        let base = newest_full(&w.lchain, w.ltip).map_or(0, |(_, c)| c.names);
        let b = bit(id);
        let have = if self.p.dedup_evicted {
            Self::known(&w)
        } else {
            w.local
        };
        if have & b == 0 || w.condemned & b != 0 || base & b != 0 {
            return None;
        }
        let current = self.id_epoch(id) == w.epoch;
        if !current
            && w.marked_live & b == 0
            && !self.is(Mutant::DedupOldEpochUnmarked)
            && !claimant
        {
            return None; // a miss until this tenure's mark found it live
        }
        self.append_full(&mut w, o, base | b);
        let mut n = *s;
        if self.p.track && s.ow(o).local & b == 0 && self.id_epoch(id) < w.epoch {
            // An evicted segment of an earlier tenure (the cross-epoch rule).
            n.ghost.cov2 |= COV_DEDUP_EVICTED;
        }
        n.ghost.i12_viol |= claimant;
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn publish(&self, s: &State, o: u8) -> Option<State> {
        let mut w = *s.ow(o);
        let busy = if self.p.procs {
            w.pinf.is_some()
        } else {
            s.owners.iter().any(|x| x.pinf.is_some())
        };
        if !w.runs() || busy {
            return None; // one publisher request in flight at a time
        }
        let stale = Self::pre_reconcile(&w);
        if stale && !self.is(Mutant::UseChainBeforeReconcile) {
            return None;
        }
        let sl = w.pubtip;
        let c = slot(&w.lchain, sl).filter(|c| c.kind == Kind::Full)?;
        if sl >= self.p.slots {
            return None;
        }
        // M7 P2: the authority tip's own set is known present; everything else
        // is checked (HEAD) before the commit goes out.
        let known = if self.p.own_record {
            newest_full(&w.lchain, w.pubtip.min(w.ltip)).map_or(0, |(_, f)| f.names)
        } else {
            0
        };
        if !self.is(Mutant::PublishBeforeUpload) && c.names & !known & !s.bucket.objs != 0 {
            return None;
        }
        w.pinf = Some(sl);
        if self.is(Mutant::PinDroppedBeforeConfirm) {
            w.pin = sl + 1;
        }
        let mut n = *s;
        if self.p.track && s.owners.iter().any(|x| x.pinf.is_some()) {
            n.ghost.cov2 |= COV_TWO_PUTS;
        }
        n.ghost.i12_viol |= stale;
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn publish_ahead(&self, s: &State, o: u8) -> Option<State> {
        if !self.is(Mutant::EpochMayDrop) {
            return None; // publication is strictly in slot order
        }
        let mut w = *s.ow(o);
        if !w.runs() || s.owners.iter().any(|x| x.pinf.is_some()) {
            return None;
        }
        let sl = w.pubtip + 1;
        let c = slot(&w.lchain, sl).filter(|c| c.kind == Kind::Full)?;
        if sl >= self.p.slots || c.names & !s.bucket.objs != 0 {
            return None;
        }
        w.pinf = Some(sl);
        let mut n = *s;
        n.owners[usize::from(o)] = w;
        Some(n)
    }

    fn del_commit(&self, s: &State, o: u8) -> Option<State> {
        let w = s.ow(o);
        let claimant = self.claim_open(w, Mutant::CommitDeleteWhileClaiming);
        if !((w.phase == Phase::Live && w.epoch_conf) || claimant) || w.paused {
            return None;
        }
        let flight = self.p.cdel_flight;
        if flight && w.cinf.is_some() {
            return None; // one commit DELETE in flight per owner
        }
        let upto = w.pubtip.min(w.ltip);
        let w0 = newest_full(&w.lchain, upto).map_or(0, |(i, _)| i);
        // G13: the newest EPOCH/CONFIG at or below the tip is never deleted.
        let keep = if flight && !self.is(Mutant::CommitDeleteNewestConfig) {
            s.newest_epoch()
        } else {
            None
        };
        let victim = (0..w0).find(|&i| s.bview(i).is_some() && Some(i) != keep)?;
        let mut n = *s;
        n.ghost.i12_viol |= claimant;
        if !flight {
            n.bucket.cdel |= 1u8 << victim;
            return Some(n);
        }
        // Depth only: no request after `valid_until` minus the margin.
        let late = s.t + self.p.del_margin > w.vu;
        if late && !self.is(Mutant::DeleteWithoutValidUntil) {
            return None;
        }
        n.ghost.late_del |= late;
        if self.p.track && (0..w0).find(|&i| s.bview(i).is_some()) == s.newest_epoch() {
            n.ghost.cov3 |= COV3_CDEL_KEEPS_EPOCH;
        }
        n.owners[usize::from(o)].cinf = Some(victim);
        Some(n)
    }

    fn evict(&self, s: &State, o: u8, id: u8) -> Option<State> {
        let mut w = *s.ow(o);
        if !(w.phase == Phase::Live || self.claim_gc(&w)) || w.paused || w.local & bit(id) == 0 {
            return None;
        }
        if !self.is(Mutant::EvictBeforePublish) {
            // M12 rules 1-2: the commit that names the segment is published
            // and the publisher's record shows it present (the owner's own
            // record); without S1 the model reads the true bucket instead.
            let present = if self.p.own_record {
                Self::published_names(&w) & bit(id) != 0
            } else {
                s.bucket.objs & bit(id) != 0
            };
            if !present || Self::unpublished_names(&w) & bit(id) != 0 {
                return None;
            }
        }
        if w.ev != 0 {
            return None; // at most one evicted segment is tracked
        }
        w.local &= !bit(id);
        w.ev = id + 1;
        let mut n = *s;
        if self.p.track && s.bucket.objs & bit(id) == 0 {
            n.ghost.cov2 |= COV_EVICT_ABSENT;
        }
        n.ghost.i12_viol |= w.phase == Phase::Claiming;
        n.owners[usize::from(o)] = w;
        Some(n)
    }
}

impl Model for LunixModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State::initial()]
    }

    fn actions(&self, s: &State, out: &mut Vec<Action>) {
        let p = &self.p;
        if s.t < p.tmax {
            out.push(Action::Tick);
        }
        for o in 0..p.owners {
            let w = s.ow(o);
            let live = w.phase == Phase::Live && !w.paused;
            if p.pause {
                if w.paused {
                    out.push(Action::Resume(o));
                } else if w.runs() {
                    out.push(Action::Pause(o));
                }
            }
            if matches!(
                w.phase,
                Phase::Claiming | Phase::Live | Phase::Fencing | Phase::Fenced
            ) {
                out.push(Action::Crash(o));
            }
            if w.phase == Phase::Dead {
                out.push(Action::Restart(o));
            }
            if w.phase == Phase::Fenced && p.fenced_detach {
                out.push(Action::Detach(o));
            }
            if w.phase == Phase::Idle && p.lost_resp && w.acq_lost != 0 {
                out.push(Action::AcquireReadBack(o));
            }
            if w.phase == Phase::Idle {
                for off in self.offsets() {
                    out.push(Action::Acquire(o, false, off));
                    if p.lost_resp {
                        out.push(Action::AcquireLost(o, false, off));
                    }
                    if p.advisory {
                        out.push(Action::Acquire(o, true, off));
                        if p.lost_resp {
                            out.push(Action::AcquireLost(o, true, off));
                        }
                    }
                }
            }
            if w.zp.is_some() {
                out.push(Action::LandOldPub(o));
            }
            if w.zginf.is_some() {
                out.push(Action::LandOldGc(o));
            }
            if w.cinf.is_some() {
                out.push(Action::LandCDel(o));
            }
            if w.pinf.is_some() {
                out.push(Action::LandPub(o, false));
                if w.runs() {
                    out.push(Action::LandPub(o, true));
                }
            }
            if w.ginf.is_some() {
                out.push(Action::LandGc(o, false));
                if w.runs() {
                    out.push(Action::LandGc(o, true));
                }
            }
            if !w.runs() {
                continue;
            }
            if self.claim_gc(w) {
                for id in 0..p.total_ids() {
                    if w.local & bit(id) != 0 {
                        out.push(Action::Evict(o, id));
                    }
                }
            }
            if self.claim_open(w, Mutant::MarkWhileClaiming) {
                out.push(Action::Mark(o));
                for id in 0..p.total_ids() {
                    if w.condemned & bit(id) != 0 {
                        out.push(Action::Delete(o, id));
                    }
                }
            }
            if self.claim_open(w, Mutant::CommitDeleteWhileClaiming) {
                out.push(Action::DelCommit(o));
            }
            if self.claim_open(w, Mutant::DedupWhileClaiming) {
                for id in 0..p.total_ids() {
                    if w.local & bit(id) != 0 {
                        out.push(Action::Reference(o, id));
                    }
                }
            }
            for off in self.offsets() {
                out.push(Action::Renew(o, off));
                if p.lost_resp {
                    out.push(Action::RenewLost(o, off));
                }
            }
            if matches!(w.phase, Phase::Live | Phase::Fencing) {
                out.push(Action::SelfFence(o));
            }
            out.push(Action::Reconcile(o));
            if p.stale_reads && w.phase == Phase::Claiming && !w.reconciled {
                for v in 0..s.btip() {
                    out.push(Action::ReconcileStale(o, v));
                }
            }
            out.push(Action::EpochPut(o));
            if p.lost_resp {
                out.push(Action::EpochPutLost(o));
            }
            out.push(Action::EpochInstall(o));
            if w.pinf.is_none() {
                out.push(Action::Publish(o));
                if self.is(Mutant::EpochMayDrop) {
                    out.push(Action::PublishAhead(o));
                }
            }
            let need = Self::unpublished_names(w) & w.local & !s.bucket.objs;
            for id in 0..p.total_ids() {
                if need & bit(id) != 0 {
                    out.push(Action::Upload(o, id));
                }
            }
            if !live {
                continue;
            }
            out.push(Action::Release(o));
            out.push(Action::Mark(o));
            out.push(Action::DelCommit(o));
            if !w.jdirty {
                out.push(Action::Write(o));
            }
            let base = newest_full(&w.lchain, w.ltip).map_or(0, |(_, c)| c.names);
            let lowest = base.isolate_lowest_one();
            for add in [false, true] {
                out.push(Action::Full(o, 0, add));
                if base != 0 {
                    out.push(Action::Full(o, lowest, add));
                    if lowest != base {
                        out.push(Action::Full(o, base, add));
                    }
                }
            }
            for id in 0..p.total_ids() {
                let b = bit(id);
                if w.local & b != 0 {
                    out.push(Action::Reference(o, id));
                    out.push(Action::Evict(o, id));
                } else if p.dedup_evicted && Self::known(w) & b != 0 {
                    out.push(Action::Reference(o, id));
                }
                if w.condemned & b != 0 && w.ginf.is_none() {
                    out.push(Action::Delete(o, id));
                }
            }
        }
        if p.lease_gone && s.bucket.lease.is_some() {
            out.push(Action::LeaseDelete);
        }
        for o in 0..p.owners {
            let w = s.ow(o);
            let claiming_gc = self.claim_gc(w);
            if (w.phase == Phase::Live || claiming_gc) && !w.paused && w.ginf.is_none() {
                for id in 0..p.total_ids() {
                    if s.bucket.objs & bit(id) != 0 && self.id_epoch(id) < w.epoch {
                        out.push(Action::Orphan(o, id));
                    }
                }
            }
        }
    }

    fn next_state(&self, s: &State, a: Action) -> Option<State> {
        let mut n = self.step(s, a)?;
        n.normalise(self.p.grace, self.p.skew);
        Some(n)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        props::all(self.p.track)
    }
}

impl LunixModel {
    fn step(&self, s: &State, a: Action) -> Option<State> {
        let mut n = *s;
        match a {
            Action::Tick => {
                if s.t >= self.p.tmax {
                    return None;
                }
                n.t += 1;
            }
            Action::Pause(o) => {
                let w = &mut n.owners[usize::from(o)];
                if !w.runs() {
                    return None;
                }
                w.paused = true;
            }
            Action::Resume(o) => {
                let w = &mut n.owners[usize::from(o)];
                if !w.paused {
                    return None;
                }
                w.paused = false;
            }
            Action::Crash(o) => {
                let w = &mut n.owners[usize::from(o)];
                if matches!(w.phase, Phase::Idle | Phase::Dead)
                    || s.ghost.crashes >= self.p.crash_max
                {
                    return None;
                }
                n.ghost.crashes += 1;
                w.phase = Phase::Dead;
                w.paused = false;
            }
            Action::Restart(o) => {
                let w = &mut n.owners[usize::from(o)];
                if w.phase != Phase::Dead {
                    return None;
                }
                w.reset_volatile();
                w.pin = w.pubtip;
                if self.p.procs {
                    w.retire_requests();
                }
            }
            Action::Detach(o) => {
                let w = &mut n.owners[usize::from(o)];
                if w.phase != Phase::Fenced || w.paused || !self.p.fenced_detach {
                    return None;
                }
                // The daemon closes the volume and may attach again: what a
                // restart does, without the crash.
                w.reset_volatile();
                w.pin = w.pubtip;
                if self.p.track {
                    w.cov |= COVO_FENCED_DETACH;
                }
                if self.p.procs {
                    w.retire_requests();
                }
            }
            Action::LeaseDelete => {
                let valid = |w: &Owner| {
                    matches!(w.phase, Phase::Claiming | Phase::Live | Phase::Fencing) && s.t < w.vu
                };
                if !self.p.lease_gone || s.bucket.lease.is_none() || s.ghost.lease_dels >= 1 {
                    return None;
                }
                // Missing under a valid tenure voids I5's premise (a ghost).
                n.ghost.lease_gone_live |= s.owners.iter().any(valid);
                n.bucket.lease = None;
                n.ghost.lease_dels += 1;
            }
            Action::Acquire(o, steal, off) => return self.acquire(s, o, steal, off, false),
            Action::AcquireReadBack(o) => return self.acquire_readback(s, o),
            Action::AcquireLost(o, steal, off) => {
                if !self.p.lost_resp {
                    return None;
                }
                return self.acquire(s, o, steal, off, true);
            }
            Action::Renew(o, off) => return self.renew(s, o, off, false),
            Action::RenewLost(o, off) => {
                if !self.p.lost_resp {
                    return None;
                }
                return self.renew(s, o, off, true);
            }
            Action::Release(o) => {
                let w = &mut n.owners[usize::from(o)];
                if w.phase != Phase::Live
                    || w.paused
                    || w.jdirty
                    || w.pubtip != w.ltip
                    || w.pinf.is_some()
                {
                    return None;
                }
                if let Some(l) = n.bucket.lease.as_mut() {
                    if l.etag == w.etag {
                        l.released = true;
                        l.etag = 0; // a released lease matches no owner's ETag
                    }
                }
                w.reset_volatile();
                if self.p.procs {
                    w.retire_requests();
                }
            }
            Action::SelfFence(o) => {
                let w = &mut n.owners[usize::from(o)];
                if w.paused {
                    return None;
                }
                match w.phase {
                    Phase::Live if s.t >= w.vu => w.phase = Phase::Fencing,
                    Phase::Fencing if s.t >= w.vu + self.p.grace => w.phase = Phase::Fenced,
                    _ => return None,
                }
            }
            Action::Reconcile(o) => return self.reconcile(s, o, None),
            Action::ReconcileStale(o, v) => {
                if !self.p.stale_reads {
                    return None;
                }
                return self.reconcile(s, o, Some(v));
            }
            Action::EpochPut(o) => return self.epoch_put(s, o, false),
            Action::EpochPutLost(o) => {
                if !self.p.lost_resp {
                    return None;
                }
                return self.epoch_put(s, o, true);
            }
            Action::EpochInstall(o) => return self.epoch_install(s, o),
            Action::Write(o) => {
                let w = &mut n.owners[usize::from(o)];
                if w.phase != Phase::Live || w.paused || s.t >= w.vu || w.jdirty {
                    return None;
                }
                w.jdirty = true;
            }
            Action::Full(o, drop, add) => return self.full(s, o, drop, add),
            Action::Reference(o, id) => return self.reference(s, o, id),
            Action::Upload(o, id) => {
                let w = &n.owners[usize::from(o)];
                let need = Self::unpublished_names(w) & w.local & !s.bucket.objs;
                if !w.runs() || need & bit(id) == 0 {
                    return None;
                }
                if Self::pre_reconcile(w) {
                    if !self.is(Mutant::UseChainBeforeReconcile) {
                        return None;
                    }
                    n.ghost.i12_viol = true;
                }
                n.bucket.objs |= bit(id);
            }
            Action::Publish(o) => return self.publish(s, o),
            Action::PublishAhead(o) => return self.publish_ahead(s, o),
            Action::LandPub(o, seen) => return self.land_pub(s, o, seen),
            Action::LandOldPub(o) => return self.land_old_pub(s, o),
            Action::LandOldGc(o) => return self.land_old_gc(s, o),
            Action::LandCDel(o) => return self.land_cdel(s, o),
            Action::LandGc(o, seen) => {
                let w = &mut n.owners[usize::from(o)];
                let id = w.ginf?;
                w.ginf = None;
                if self.p.track && Self::late_epoch(s, w.ginf_ep) {
                    n.ghost.cov2 |= COV_LATE_LANDING;
                }
                if seen && w.runs() {
                    w.local &= !bit(id);
                    if w.ev == id + 1 {
                        w.ev = 0;
                    }
                }
                n.ghost.del_landed = self.p.track || n.ghost.del_landed;
                n.bucket.objs &= !bit(id);
            }
            Action::Mark(o) => return self.mark(s, o),
            Action::Delete(o, id) => return self.send_delete(s, o, id, false),
            Action::Orphan(o, id) => return self.send_delete(s, o, id, true),
            Action::DelCommit(o) => return self.del_commit(s, o),
            Action::Evict(o, id) => return self.evict(s, o, id),
        }
        Some(n)
    }
}
