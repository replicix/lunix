//! The collector: the pass state machine behind [`Collector`].
//!
//! A pass is made of small units; [`Collector::step`] runs units until its
//! budget is spent, so a pass never stalls a cut for longer than a unit past
//! the budget. Two orders:
//!
//! * **The whole sequence** (a requested pass, or `GcConfig::pipeline` off):
//!   `Marking → Condemning → Grace → Rechecking → Deleting → Compacting`.
//!   Grace, recheck and delete are skipped when nothing is condemned.
//! * **Pipelined** (a scheduled pass with `pipeline`, the daemon's):
//!   `Marking → Condemning → Deleting → Compacting`. The one mark condemns
//!   the newly dead and is the recheck of the objects listed before it whose
//!   grace ended before it began; the others stay listed for a later pass.
//!
//! * **Recheck-only** (`GcConfig::fast_recheck`, under engine pressure, once
//!   a grace has ended): `Marking → Condemning → Deleting`, then the pass
//!   finishes without compaction. The deletes are the pipelined pass's, under
//!   the same rule (`recheck_verdict`), so the pass is only a shorter way to
//!   the point where a mark began after a grace ended. It moves
//!   `last_end` but not `last_full_end`, so regular passes (and their
//!   compaction) keep their schedule.
//!
//! Compaction is skipped on a lean volume and when nothing qualifies.
//!
//! # Safety argument (plan M17 rules 5, 6, 7 and 12)
//!
//! * Only objects listed when a mark started are candidates, and only when
//!   no root of that mark reaches them, their id is at or below the tip's
//!   high-water mark, no **currently** retained commit names them and they
//!   are not an unnamed compaction output of this process.
//! * A condemned segment is flagged in the index before its grace starts, so
//!   `get_for_dedup` never returns it; at every pass start (and load) each
//!   segment on the list is re-flagged and, if the flag was missing, its
//!   grace restarts.
//! * The recheck is a mark whose root set is pinned after the object was
//!   flagged and its grace elapsed: `grace start + grace <= mark start`, both
//!   on the view's monotonic clock, with the mark's start read in the unit
//!   that pins its roots (`recheck_verdict`; never the time of the delete
//!   unit). In the whole sequence it is a new mark after the grace; in a
//!   pipelined pass it is the pass's own mark, which began after the grace of
//!   every object it may delete; the urgent pass uses its own mark the same
//!   way with the floor grace. The length of the grace is no part of this
//!   argument: a segment's grace is the general grace, or under pressure the
//!   floor or the engine's short segment grace (`Collector::set_segment_grace`,
//!   ADR-32 amendment), because no reader of a segment depends on the time
//!   between condemn and delete (cuts, destage, compaction and the mark run
//!   under the coordinator mutex with the deletes; a guest read looks its
//!   block up again when its extent is gone; an open file survives the
//!   unlink); map packs, runs and commit objects keep the general grace or
//!   the floor. Nothing gains a reference to a flagged segment
//!   (dedup skips flagged segments and runs only inside a cut, and a step
//!   runs only with the map at the tip), so what such a mark finds dead stays
//!   dead; an object it finds referenced (or named, or above the mark) is
//!   un-condemned. A dedup hit between a mark and the flag is in the tip when
//!   the recheck mark pins its roots.
//! * A segment that stale hints point into is deleted only while the live
//!   copy of every id they resolve to is in a segment a durable FULL named
//!   (at or below the highest id the FULLs read since start name, and not an
//!   unnamed output): the delete-time index invariant; otherwise the delete
//!   is deferred.
//! * GC's retained set is every FULL from the lowest `chain_floor` any
//!   retained FULL records up to the tip (N12 (b)): all of them are roots and
//!   nothing they name is condemned.
//! * Commit objects are deleted only below that lowest `chain_floor`,
//!   below the rollback floor's `max_commit_seq` while a floor exists (an
//!   unreadable floor defers every commit delete), and never when pinned.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::Commit;
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, ObjId, SegId};
use lunix_iface::gc::{
    Collector, DeadSince, GcBudget, GcPassSummary, GcProgress, GcReclaimStats, GcState, GcStats,
    GcStatusSnapshot, GcView, MarkCondemned, MarkFinished, MarkReport, Moved, TipRefs,
};
use lunix_iface::space::{SpaceKind, ThrottleState};
use lunix_iface::{Error, ErrorKind, Result};

use crate::compact::{self, Compactor, RemoteSources};
use crate::condemned::{CondemnedEntry, CondemnedList, GraceStarts, ObjectRef, MAX_ENTRIES};
use crate::config::{self, FloorSource, GcConfig, GcHooks, NoHooks};
use crate::evidence::{Action, Deferral, Evidence};
use crate::footers::CacheBytes;
use crate::mark::{Liveness, Mark, RemoteMark};
use crate::points::{point, Points};
use crate::remote::commits::Probe;
use crate::remote::commits::{
    next_delete, CommitItem, CommitRule, CommitVerdict, ConfigAnchor, DeleteState, Next,
    RollbackState, Wait,
};
use crate::remote::epoch::{HighWaterMark, OrphanRule};
use crate::remote::gate::{self, GraceState, Hints, Inputs, Listing, Recheck, Subject, Tier};
use crate::remote::orphan::above_mark;
use crate::remote::ports::{
    Admit, CollectorCounts, Gen, Gone, KindAnswer, ObjHead, RemoteHalf, RemoteStats, RepairAnswer,
    Settle,
};
use crate::remote::vouch::{MarkStart, Vouched};
use lunix_format::commit::CommitKind;

/// Extents a compactor queues at a time.
const COMPACT_QUEUE: usize = 1 << 16;

/// Why an object must stay.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Keep {
    /// A commit at or above the lowest `chain_floor` of a retained FULL.
    ChainFloor,
    /// The newest CONFIG at or below the tip (FZ7, G13): a restarting daemon
    /// learns its backend from it, so it outlives `chain_floor`.
    NewestConfig,
    /// A commit a pin names.
    Pinned,
    /// `state/pins` could not be read: no commit is deleted.
    FloorUnreadable,
    /// A commit in the rollback-floor window.
    RollbackFloor,
    /// Above the tip's high-water mark.
    AboveMark,
    /// Named by a currently retained commit.
    Named,
    /// A run the index manifest names.
    Manifest,
    /// Reached by a root of the mark.
    Referenced,
    /// A compaction output no FULL names yet.
    Output,
    /// A commit the remote half keeps for good: an EPOCH or TRANSFER commit,
    /// the newest CONFIG, one that does not decode, or one at or above a
    /// floor of the authority window (S7, FZ-R2).
    ControlKind,
    /// A commit the remote half has no verdict for yet (no authority window,
    /// an unread kind, an incomplete listing): decided again later.
    RemoteWait,
}

impl Keep {
    fn reason(self) -> &'static str {
        match self {
            Self::ChainFloor => "at or above a retained chain_floor",
            Self::NewestConfig => "the newest CONFIG commit",
            Self::Pinned => "pinned",
            Self::FloorUnreadable => "rollback floor unreadable",
            Self::RollbackFloor => "at or above the rollback floor",
            Self::AboveMark => "above the high-water mark",
            Self::Named => "named by a retained commit",
            Self::Manifest => "named by the index manifest",
            Self::Referenced => "referenced at recheck",
            Self::Output => "unnamed compaction output",
            Self::ControlKind => "a commit the bucket keeps (kind or window floor)",
            Self::RemoteWait => "the remote commit rule has no verdict yet",
        }
    }
}

/// What a recheck decides for one condemned object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verdict {
    /// Still unreferenced: delete.
    Delete,
    /// Referenced again (or named, or above the mark): un-condemn.
    Uncondemn(Keep),
    /// Already gone: drop from the list.
    Gone,
    /// A segment the listing does not have that something may still use: it
    /// is not forgotten while that is so.
    GoneUsed,
    /// Keep condemned, decide in a later pass.
    Defer(&'static str, Deferral),
}

/// The kind of the pass in progress (`GcConfig::pipeline`, `fast_recheck`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PassKind {
    /// A request, an urgent pass, or `pipeline` off: the whole sequence.
    Whole,
    /// A scheduled pass with `pipeline`: condemn, delete, compact.
    Pipelined,
    /// Under pressure, a grace ended: condemn, delete, no compaction.
    Recheck,
}

#[derive(Debug)]
enum Phase {
    Idle,
    Marking(Box<Mark>),
    Condemning {
        todo: Vec<(ObjectRef, u64)>,
        /// The list is written.
        listed: bool,
        /// The index flags are set.
        flagged: bool,
        /// What follows the condemn.
        then: AfterCondemn,
    },
    Grace {
        until: Duration,
    },
    Rechecking(Box<Mark>),
    Deleting {
        queue: VecDeque<ObjectRef>,
        /// A pipelined pass: an object whose grace has not ended is skipped
        /// without a line.
        pipelined: bool,
        /// The list's length when the deletes began: the list is stored at
        /// the end only when an entry went (a pipelined pass).
        start_len: usize,
    },
    Compacting(Option<Box<Compactor>>),
    Finishing,
}

/// What follows the condemn units of a pass.
#[derive(Debug)]
enum AfterCondemn {
    /// The whole sequence: wait out the grace, then the recheck mark.
    Grace,
    /// A pipelined pass: the objects listed before this pass condemned
    /// anything, judged against this pass's mark (those whose grace ended
    /// before it began go), then compaction.
    Delete(VecDeque<ObjectRef>),
}

impl Phase {
    /// The profile slot of the phase (`None` between passes).
    fn index(&self) -> Option<usize> {
        Some(match self {
            Self::Idle => return None,
            Self::Marking(_) => slot::MARK,
            Self::Condemning { .. } => slot::CONDEMN,
            Self::Grace { .. } => slot::GRACE,
            Self::Rechecking(_) => slot::RECHECK,
            Self::Deleting { .. } => slot::DELETE,
            Self::Compacting(_) => slot::COMPACT,
            Self::Finishing => slot::FINISH,
        })
    }

    /// True in a mark phase: the condemn mark or the recheck (what the duty
    /// cap measures).
    fn is_mark(&self) -> bool {
        matches!(self, Self::Marking(_) | Self::Rechecking(_))
    }
}

#[derive(Debug, Default)]
struct PassCtx {
    summary: GcPassSummary,
    evidence: Evidence,
    liveness: Option<Liveness>,
}

/// Where one pass spent its time (diagnostics: the `gc pass done` log line).
/// Measured on the process's real clock, whatever clock the view carries.
#[derive(Debug, Default)]
struct PassProfile {
    /// When the pass started.
    started: Option<std::time::Instant>,
    /// Time inside units, per phase (`Phase::index`).
    active: [Duration; PHASES],
    /// Units run, per phase.
    units: [u64; PHASES],
    /// When the pass first entered each phase, from `started`.
    entered: [Option<Duration>; PHASES],
    /// `step` calls that ran a unit of this pass.
    steps: u64,
    /// The current `step` call is counted in `steps`.
    step_counted: bool,
    /// Time in mark units on the view's clock.
    mark_view: Duration,
}

/// Phases a pass profile tracks.
const PHASES: usize = 7;

/// The profile slots of the phases (`Phase::index`).
mod slot {
    pub const MARK: usize = 0;
    pub const CONDEMN: usize = 1;
    pub const GRACE: usize = 2;
    pub const RECHECK: usize = 3;
    pub const DELETE: usize = 4;
    pub const COMPACT: usize = 5;
    pub const FINISH: usize = 6;
}

/// Phase names, by `Phase::index`.
const PHASE_NAMES: [&str; PHASES] = [
    "mark", "condemn", "grace", "recheck", "delete", "compact", "finish",
];

impl PassProfile {
    fn ms(d: Duration) -> u64 {
        u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
    }

    /// `name=active_ms/units@entered_ms` per phase, space separated.
    fn phases(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for (i, name) in PHASE_NAMES.iter().enumerate() {
            if let Some(at) = self.entered[i] {
                let _ = write!(
                    out,
                    "{}{name}={}ms/{}u@{}ms",
                    if out.is_empty() { "" } else { " " },
                    Self::ms(self.active[i]),
                    self.units[i],
                    Self::ms(at)
                );
            }
        }
        out
    }
}

/// What `Collector::expedite` does with the pass in progress.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExpeditePlan {
    /// No pass: start a recheck-only pass now.
    Start,
    /// Finish the pass in progress up to the end of its delete phase.
    Keep,
    /// Abort the pass in progress and start the fresh one.
    Restart,
    /// Leave the pass (compaction or finishing: no delete is left in it); the
    /// next pass starts at once when it ends.
    Leave,
}

/// What one unit asks of the step loop.
enum Flow {
    Continue,
    Yield,
    PassDone,
}

/// Objects any FULL of GC's retained set names (rule 12 (ii), N12), and
/// that set's commit seqs.
fn named_by_retained(view: &GcView<'_>) -> Result<(BTreeSet<u64>, BTreeSet<CommitSeq>)> {
    let mut s = BTreeSet::new();
    let mut seqs = BTreeSet::new();
    for f in crate::mark::retained_fulls(view)? {
        seqs.insert(f.common.commit_seq);
        s.extend(
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(&f.index_packs)
                .chain(f.map_root.pack.iter())
                .map(|id| id.raw()),
        );
    }
    Ok((s, seqs))
}

fn object_bytes(l: &Liveness, obj: ObjectRef) -> Option<u64> {
    match obj {
        ObjectRef::Segment(s) => l.segment_size(s),
        ObjectRef::Pack(p) => l.pack_size(p),
        ObjectRef::Run(r) => l.run(r).map(|x| x.size_bytes),
        ObjectRef::Commit(c) => l.commit_size(c),
    }
}

fn space_kind(obj: ObjectRef) -> SpaceKind {
    match obj {
        ObjectRef::Segment(_) => SpaceKind::Segments,
        ObjectRef::Pack(_) => SpaceKind::Map,
        ObjectRef::Run(_) => SpaceKind::Index,
        ObjectRef::Commit(_) => SpaceKind::Commits,
    }
}

/// What condemn, recheck and delete decisions read from the view and the
/// stores: built once per step (no cut happens inside a step).
#[derive(Debug)]
struct Facts {
    named: BTreeSet<u64>,
    manifest: BTreeSet<ObjId>,
    retained: BTreeSet<CommitSeq>,
    hwm: u64,
    /// The highest id a durable FULL is known to name (see `Gc::named_high`).
    named_high: u64,
    /// The lowest `chain_floor` of any retained FULL: commit objects from it
    /// up are kept, and so is what those FULLs reach and name, so that
    /// `fsck --repair --truncate-tip` gives a complete volume (N12 (b)).
    keep_floor: CommitSeq,
    tip: CommitSeq,
    /// The newest CONFIG at or below the tip, as the engine found it
    /// (`TipInfo::newest_config`): GC opens no commit to look for one.
    newest_config: Option<CommitSeq>,
    /// Segments the tip FULL names: a cut makes their names count.
    tip_named: BTreeSet<SegId>,
    /// `None` when `state/pins` could not be read.
    floor: Option<Option<RollbackFloor>>,
    /// The above-the-mark rule of a pass with a confirmed token (K2, R10);
    /// `None`: the phase 1 rule, everything above the mark is kept.
    orphan: Option<OrphanRule>,
}

impl Facts {
    fn read(
        view: &GcView<'_>,
        floor_src: &dyn FloorSource,
        named_high: u64,
        by_retained: (BTreeSet<u64>, BTreeSet<CommitSeq>),
    ) -> Result<Self> {
        let floor = match floor_src.current_floor() {
            Ok(f) => Some(f),
            Err(e) => {
                tracing::warn!(error = %e, "gc: rollback floor unreadable; no commit object is deleted in this step");
                None
            }
        };
        let keep_floor = crate::mark::keep_floor(view);
        let (named, mut retained) = by_retained;
        retained.extend(view.retained.iter().map(|c| c.common().commit_seq));
        Ok(Self {
            named,
            manifest: view.index.runs()?.iter().map(|r| r.id).collect(),
            retained,
            hwm: view.tip.high_water_mark,
            // Only FULLs below the tip count (`observe_named`): a copy the
            // tip alone names goes with the tip at `--truncate-tip` (B-1).
            named_high,
            keep_floor,
            tip: view.tip.commit_seq,
            newest_config: view.tip.newest_config,
            tip_named: crate::compact::tip_segments(view),
            floor,
            orphan: None,
        })
    }
}

/// The reason of a delete deferred until a FULL below the tip names the live
/// copies of a segment's ids (the delete-time index invariant).
const NOT_DURABLE_YET: &str = "live copies of its ids are not durable yet";
/// The same, when no cut would help: the copies are in no unnamed output and
/// not named by the tip, so the engine is not asked for a cut (it would cut
/// an empty FULL at every pass; M17.B stack re-review M-1).
const NOT_DURABLE_NO_CUT: &str = "live copies of its ids are not durable yet; a cut does not help";
/// The same for a copy an index entry with a gone hint relies on (the
/// segment holds the id, no segment's `deps` records the copy).
const NOT_DURABLE_ORPHAN: &str =
    "an orphan copy of an id it holds is not durable yet (the hinted segment is gone)";
/// [`NOT_DURABLE_ORPHAN`], when no cut would help.
const NOT_DURABLE_ORPHAN_NO_CUT: &str =
    "an orphan copy of an id it holds is not durable yet (the hinted segment is gone); a cut does not help";

/// The reason of a delete deferred while a backend add's copy or barrier
/// executes (`PinSource::add_generation`): the segment is hinted by a root, its
/// ids now living elsewhere (`deps`), or the mark predates the add's holds. The
/// add's closure check refuses a root whose hint target is gone, so the source
/// stays whatever the durability of its copies, until the add ends.
const HELD_BY_ADD: &str =
    "a backend add is copying: a root it holds may hint it (its ids live in another segment)";

/// Does a delete deferred for `why` ask the engine for a cut?
fn asks_for_cut(why: &str) -> bool {
    why == NOT_DURABLE_YET || why == NOT_DURABLE_ORPHAN
}

/// Is `why` the orphan rule's deferral?
fn is_orphan_deferral(why: &str) -> bool {
    why == NOT_DURABLE_ORPHAN || why == NOT_DURABLE_ORPHAN_NO_CUT
}
/// A pipelined pass is followed at the earliest after this many times its
/// own work (time inside units): see [`Gc::min_gap`].
const DUTY_FACTOR: u32 = 3;

/// A segment that is neither local nor in the bucket and may still be used.
const LOST_IN_USE: &str = "a segment that may still be used is gone; it stays listed";

/// The longest pause between two retries of a commit-kind read that keeps
/// failing (RC23).
const KIND_RETRY_CAP: Duration = Duration::from_secs(300);

/// A recheck-only pass under pressure follows the last pass at the earliest
/// after this many times its mark time (the residual cap of the duty cycle;
/// the regular pass keeps [`DUTY_FACTOR`]).
const FAST_DUTY_FACTOR: u32 = 1;

/// Bytes freed by a pass that make it busy without a segment (commit objects
/// and map packs alone do not hurry the next pass).
const BUSY_FREED: u64 = 64 << 20;

/// A pass did reclaim work worth hurrying for: it condemned, deleted or
/// compacted a segment, or freed at least [`BUSY_FREED`]. Each cut leaves a
/// commit object and map packs dead, so any evidence line would make every
/// written volume busy for ever (gcrate review M-4).
fn reclaim_busy(p: &GcPassSummary) -> bool {
    p.segments_condemned + p.segments_deleted + p.segments_compacted > 0
        || p.bytes_freed >= BUSY_FREED
}

/// Evidence objects pruned per pass at most (one unlink and directory sync
/// each, under the coordinator's mutex).
const EVIDENCE_PRUNE_PER_PASS: usize = 16;

/// `gc/` objects kept locally: the newest this many; older ones are deleted
/// when a pass writes a new one (gc.md "the evidence object").
const EVIDENCE_KEEP: usize = 1024;

#[cfg(test)]
thread_local! {
    /// Per test thread: segment deletes deferred by `orphan_deps` and segment
    /// deletes the judge allowed (the oracles print them to show the rule
    /// does not stall deletes).
    pub(crate) static ORPHAN_STATS: std::cell::Cell<(u64, u64)> =
        const { std::cell::Cell::new((0, 0)) };
    /// Per test thread: the orphan hold is off (the negative control of the
    /// tests that need it).
    pub(crate) static ORPHAN_HOLD_OFF: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Per test thread: a broken short-grace rule (the negative controls of
    /// the pgrace tests).
    pub(crate) static PGRACE_MUTANT: std::cell::Cell<PgraceMutant> =
        const { std::cell::Cell::new(PgraceMutant::None) };
}

/// Test-only: the ways the short segment grace could be wrong. The pgrace
/// tests must fail under each of them.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PgraceMutant {
    /// The rule as specified.
    None,
    /// Map packs, index runs and commit objects get the short grace too.
    AllObjects,
    /// A segment's clock starts at the onset of the pressure (when the short
    /// grace came into force) instead of at its own flag.
    OnsetClock,
    /// A grace is compared with the time of the verdict instead of the start
    /// of the mark that judges (the B2 expedite tests must fail under it).
    GraceAgainstNow,
}

/// Test-only: sets a [`PgraceMutant`] on this thread while alive.
#[cfg(test)]
pub(crate) struct MutantOn;

#[cfg(test)]
impl MutantOn {
    pub(crate) fn new(m: PgraceMutant) -> Self {
        PGRACE_MUTANT.with(|c| c.set(m));
        Self
    }
}

#[cfg(test)]
impl Drop for MutantOn {
    fn drop(&mut self) {
        PGRACE_MUTANT.with(|c| c.set(PgraceMutant::None));
    }
}

/// Test-only: switches the orphan hold off on this thread while alive.
#[cfg(test)]
pub(crate) struct HoldOff;

#[cfg(test)]
impl HoldOff {
    pub(crate) fn on() -> Self {
        ORPHAN_HOLD_OFF.with(|c| c.set(true));
        Self
    }
}

#[cfg(test)]
impl Drop for HoldOff {
    fn drop(&mut self) {
        ORPHAN_HOLD_OFF.with(|c| c.set(false));
    }
}

/// Condemn, recheck and delete decisions over one mark.
struct Judge<'a> {
    f: &'a Facts,
    l: &'a Liveness,
    outputs: &'a BTreeSet<SegId>,
    /// The remote commit verdicts of the last complete mark (C5); `None`
    /// without a half: the phase 1 rule alone.
    commits: Option<&'a BTreeMap<CommitSeq, CommitVerdict>>,
    /// `PinSource::add_generation` read when this judge was built (at the
    /// judgement of each delete): a backend add executes now.
    add_now: Option<u64>,
}

impl Judge<'_> {
    /// Why a commit object must stay, if it must.
    fn commit_kept(&self, seq: CommitSeq) -> Option<Keep> {
        let f = self.f;
        if seq >= f.keep_floor || seq >= f.tip || f.retained.contains(&seq) {
            return Some(Keep::ChainFloor);
        }
        if f.newest_config == Some(seq) {
            return Some(Keep::NewestConfig);
        }
        if self.l.pinned.contains(&seq) {
            return Some(Keep::Pinned);
        }
        match f.floor {
            None => Some(Keep::FloorUnreadable),
            Some(Some(fl)) if seq >= fl.max_commit_seq => Some(Keep::RollbackFloor),
            Some(_) => self.remote_commit_kept(seq),
        }
    }

    /// The remote half's verdict on a commit the local rules would delete
    /// (C5): only a `Deletable` verdict lets it go. A commit the half has no
    /// verdict for (never judged, or its kind could not be read) is kept.
    fn remote_commit_kept(&self, seq: CommitSeq) -> Option<Keep> {
        let verdicts = self.commits?;
        match verdicts.get(&seq) {
            Some(CommitVerdict::Deletable) => None,
            Some(CommitVerdict::Keep(_)) => Some(Keep::ControlKind),
            Some(CommitVerdict::Wait(_)) | None => Some(Keep::RemoteWait),
        }
    }

    /// True when `raw` is above the mark and stays so (K2): with the
    /// confirmed token's rule only an earlier-epoch id below this engine's
    /// open floor is released (R10); without one, everything above the mark
    /// stays (phase 1). An id that is not a valid object id stays.
    fn above_mark(&self, raw: u64) -> bool {
        match &self.f.orphan {
            None => raw > self.f.hwm,
            Some(rule) => match ObjId::from_raw(raw) {
                Ok(id) => rule.classify(id).keeps(),
                Err(_) => true,
            },
        }
    }

    /// Why a container must stay regardless of liveness, if it must. The
    /// names of every pinned FULL count (K3): an `Unpublished` or window FULL
    /// below the local retained set still names its objects.
    fn container_kept(&self, raw: u64) -> Option<Keep> {
        if self.above_mark(raw) {
            Some(Keep::AboveMark)
        } else if self.f.named.contains(&raw) || self.l.pin_names.contains(&raw) {
            Some(Keep::Named)
        } else {
            None
        }
    }

    /// The dead objects of the mark that are not on `list` yet, at most
    /// `room` of them.
    fn dead(&self, list: &CondemnedList, room: usize) -> Vec<(ObjectRef, u64)> {
        let l = self.l;
        let mut out = Vec::new();
        for s in &l.segments {
            if l.live_bytes(s.seg) == 0
                && self.container_kept(s.seg.raw()).is_none()
                && !self.outputs.contains(&s.seg)
            {
                out.push((ObjectRef::Segment(s.seg), s.size_bytes));
            }
        }
        for p in &l.packs {
            if !l.live_packs.contains(&p.pack) && self.container_kept(p.pack.raw()).is_none() {
                out.push((ObjectRef::Pack(p.pack), p.size_bytes));
            }
        }
        for r in &l.runs {
            if !self.f.manifest.contains(&r.id) && self.container_kept(r.id.raw()).is_none() {
                out.push((ObjectRef::Run(r.id), r.size_bytes));
            }
        }
        for c in &l.commits {
            if self.commit_kept(c.seq).is_none() {
                out.push((ObjectRef::Commit(c.seq), c.size_bytes));
            }
        }
        out.retain(|(o, _)| !list.entries.contains_key(o));
        out.truncate(room);
        out
    }

    /// Whether something may use an unlisted segment: a live extent, an
    /// unresolved entry that may live in it, or a FULL (retained or pinned)
    /// that names it.
    fn used(&self, s: SegId) -> bool {
        self.l.live_bytes(s) > 0
            || self.l.unresolved_missing.contains(&s)
            || self.f.named.contains(&s.raw())
            || self.l.pin_names.contains(&s.raw())
    }

    /// The recheck of one condemned object against this (newer) mark.
    fn verdict(&self, obj: ObjectRef) -> Verdict {
        let l = self.l;
        if object_bytes(l, obj).is_none() {
            return match obj {
                ObjectRef::Segment(s) if self.used(s) => Verdict::GoneUsed,
                _ => Verdict::Gone,
            };
        }
        let keep = match obj {
            ObjectRef::Segment(s) => {
                if l.live_bytes(s) > 0 {
                    Some(Keep::Referenced)
                } else if self.outputs.contains(&s) {
                    Some(Keep::Output)
                } else {
                    self.container_kept(s.raw())
                }
            }
            ObjectRef::Pack(p) => {
                if l.live_packs.contains(&p) {
                    Some(Keep::Referenced)
                } else {
                    self.container_kept(p.raw())
                }
            }
            ObjectRef::Run(r) => {
                if self.f.manifest.contains(&r) {
                    Some(Keep::Manifest)
                } else {
                    self.container_kept(r.raw())
                }
            }
            ObjectRef::Commit(c) => self.commit_kept(c),
        };
        match keep {
            None => match obj {
                ObjectRef::Segment(s) => match self.segment_deletable(s) {
                    Some((why, kind)) => Verdict::Defer(why, kind),
                    None => {
                        #[cfg(test)]
                        ORPHAN_STATS.with(|c| c.set((c.get().0, c.get().1 + 1)));
                        Verdict::Delete
                    }
                },
                _ => Verdict::Delete,
            },
            Some(Keep::FloorUnreadable) => {
                Verdict::Defer(Keep::FloorUnreadable.reason(), Deferral::Retry)
            }
            Some(Keep::RemoteWait) => Verdict::Defer(Keep::RemoteWait.reason(), Deferral::Retry),
            Some(k) => Verdict::Uncondemn(k),
        }
    }

    /// The delete-time index invariant for a segment: every copy its stale
    /// hints rely on must be in a segment a durable FULL named (at or below
    /// `named_high`) that is not an unnamed compaction output.
    ///
    /// Two sources: `deps` (the hinted segment still exists, so it carries
    /// the dependency) and `orphan_holds` (the hinted segment is gone: the
    /// mark recorded the copy against the dead segments whose footers hold
    /// the id). A segment that holds no id of a pending copy is not held.
    ///
    /// Before both: while a backend add executes (`add_now`, a live signal
    /// read at the judgement, never the pin kinds a resume rebuilds), a
    /// segment some root hints (`deps`) stays whatever the copies' durability
    /// ([`HELD_BY_ADD`], retried: the block ends with the add, no cut helps),
    /// and so does every segment when this mark read another generation than
    /// the one now (the holds were installed or moved after the mark began, so
    /// `deps` may lack the roots they pin). A held root hinting a deleted
    /// source would be refused by the add's barrier for as long as the
    /// session's own holds keep the root.
    fn segment_deletable(&self, s: SegId) -> Option<(&'static str, Deferral)> {
        if let Some(now) = self.add_now {
            if self.l.add_gen != Some(now) || self.l.deps.contains_key(&s) {
                return Some((HELD_BY_ADD, Deferral::Retry));
            }
        }
        let pending = |d: &&SegId| d.raw() > self.f.named_high || self.outputs.contains(*d);
        #[cfg(test)]
        let off = ORPHAN_HOLD_OFF.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let off = false;
        let orphans: Vec<&SegId> = self
            .l
            .orphan_holds
            .get(&s)
            .filter(|_| !off)
            .into_iter()
            .flatten()
            .filter(pending)
            .collect();
        let blocking: Vec<&SegId> = self
            .l
            .deps
            .get(&s)
            .into_iter()
            .flatten()
            .filter(pending)
            .chain(orphans.iter().copied())
            .collect();
        if blocking.is_empty() {
            return None;
        }
        // A cut helps when it names an unnamed output, or gives the tip that
        // names a copy a successor.
        let helps = blocking
            .iter()
            .any(|d| self.outputs.contains(*d) || self.f.tip_named.contains(*d));
        if orphans.is_empty() {
            let why = if helps {
                NOT_DURABLE_YET
            } else {
                NOT_DURABLE_NO_CUT
            };
            return Some((why, Deferral::ForFull));
        }
        #[cfg(test)]
        ORPHAN_STATS.with(|c| c.set((c.get().0 + 1, c.get().1)));
        let why = if helps {
            NOT_DURABLE_ORPHAN
        } else {
            NOT_DURABLE_ORPHAN_NO_CUT
        };
        Some((why, Deferral::ForFull))
    }
}

/// An object admitted to the reaper and not yet settled.
#[derive(Clone, Copy, Debug)]
struct Queued {
    /// The run's file, kept for the local delete of stage C.
    run: Option<lunix_iface::index::RunRef>,
    /// The listed size (the evidence line of a remote-only object, D12).
    bytes: u64,
    /// Why the key's cancel flag was set, if it was. Only the result of the
    /// key tells whether it was sent (M1).
    cancel: CancelWhy,
    /// The entry was listed by this tenure and no DELETE of it was possibly
    /// sent before this admit: an `Unsent` result gives it back to the
    /// allow-list of [`Gc::remote_may_uncondemn`].
    fresh: bool,
    /// When the key settled with a result that may have reached the bucket
    /// (the anchor of the not-before time of a repair).
    settled_at: Option<Duration>,
}

/// Why a queued key was cancelled (review 47 M1, S5).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CancelWhy {
    /// Not cancelled.
    No,
    /// The pass was abandoned.
    Abort,
    /// A later verdict was not `Delete`.
    Verdict,
    /// A later mark found the object referenced: a `Deleted` or `Ambiguous`
    /// result is an integrity event.
    Uncondemn,
}

/// The collector's side of the remote half: the three stages of design 5.1.
/// Memory only (R3): after a restart the condemned list re-derives it.
struct RemoteState {
    half: Arc<dyn RemoteHalf>,
    /// Stage A to stage C: admitted, result not drained.
    queued: BTreeMap<ObjectRef, Queued>,
    /// Remotely deleted, local half not finished (an error or a refusal):
    /// retried at every drain.
    finish_later: BTreeMap<ObjectRef, Queued>,
    /// Remotely and locally deleted, delete mark not cleared yet (a token is
    /// alive): asked again at every drain, never a reason to cancel (O5).
    clear_later: BTreeSet<ObjectRef>,
    /// Objects whose DELETE settled `Ambiguous` in this tenure, or whose
    /// landed DELETE was cancelled by a later verdict (S4).
    ambiguous: BTreeMap<ObjectRef, u64>,
    /// When a key whose DELETE may have been sent last settled: the anchor of
    /// its not-before time (`settled_at + F`). Keys with no entry here
    /// anchor on `started`.
    settled_at: BTreeMap<ObjectRef, Duration>,
    /// The monotonic time this collector first ran with the half: the anchor
    /// of every key nobody remembers. Re-derived at every start, so a restart
    /// mid-wait restarts the clock (never shortens it).
    started: Option<Duration>,
    /// Entries listed by this tenure whose DELETE was never possibly sent:
    /// the only ones an un-condemn drops without a HEAD (M4).
    fresh: BTreeSet<ObjectRef>,
    /// Objects whose repair has begun and is not unlisted yet. An admit of
    /// such a key waits (M2).
    repairing: BTreeSet<ObjectRef>,
    /// Objects the publisher was asked to repair (a HEAD found the bucket
    /// copy absent or of another size): asked at every pass until `Done` or
    /// `Lost`, and cleared when an admit revokes the repaired trust.
    asked: BTreeSet<ObjectRef>,
    /// The generation of the repair asks; bumped whenever an admit revokes the
    /// repaired trust of a key.
    repair_gen: Gen,
    /// Keys unlisted by a repair this tenure (their repaired trust is revoked
    /// by the next admit).
    repaired_keys: BTreeSet<ObjectRef>,
    /// Keys unlisted by a repair since the last list store: the crash point
    /// after the store.
    unlisted_by_repair: Vec<ObjectRef>,
    repaired: u64,
    /// Entries a pass unlisted after the repair rule's proof (on the bucket at
    /// the local size, with or without a repair), this tenure.
    unlisted: u64,
    repair_lost_keys: BTreeSet<ObjectRef>,
    /// `state/gc/tenure` stands (written or found by this collector): no
    /// admit comes before it.
    tenure_recorded: bool,
    /// The commit verdicts of the last complete mark (C5).
    commit_verdicts: BTreeMap<CommitSeq, CommitVerdict>,
    /// The rows of the ascending commit order; `Deleted` rows stay for the
    /// tenure (C10).
    commit_rows: BTreeMap<CommitSeq, CommitItem>,
    /// Segments with a local file at the last mark (K6).
    local: BTreeSet<SegId>,
    uncondemn_after_send: u64,
    /// Objects already counted in `uncondemn_after_send`: one count and one
    /// `error!` per object (N11).
    integrity: BTreeSet<ObjectRef>,
    /// Objects whose local half failed and was logged: logged once until it
    /// succeeds (N15).
    local_failed: BTreeSet<ObjectRef>,
    local_half_failed: u64,
    /// Objects un-condemned while the tier's mark of them stands.
    uncondemned_marked: u64,
    commit_kept_undecodable: u64,
    deferred_stale_hint: u64,
    r8_cuts: u64,
    /// The window of the mark's own roots read (S8), taken right after its
    /// first unit.
    mark_window: Option<crate::remote::ports::WindowFacts>,
    /// The `commits/` listing was complete before and after that read.
    mark_listed: bool,
    /// The listing flag at the start of the mark.
    listed_before: std::cell::Cell<bool>,
    /// Commits the bucket answered 404 for, below every floor: the local
    /// copy is deleted with no remote request (S6).
    bucket_gone: BTreeSet<CommitSeq>,
    unlisted_dropped: u64,
    /// Bytes compaction asked the bucket for, and remote sources it skipped.
    source_bytes_fetched: u64,
    sources_skipped: u64,
    source_answer_faults: u64,
    /// A commit kind was not read yet: another pass is wanted. A failed read
    /// is `kinds_failing`, not this. The only reader is the wake-up test in
    /// `regular_due`, which holds both flags behind `kinds_retry_at`: a kind
    /// that is only pending waits up to `KIND_RETRY_CAP` when another kind
    /// failed in the same mark. That costs space, never safety (a commit is
    /// condemned only by a mark that knows every kind; review m16i S12).
    kinds_pending: bool,
    /// The previous mark had a kind still being read.
    kinds_last_pending: bool,
    /// A kind read failed at the last mark and its thread is alive: another
    /// pass is wanted, once `kinds_retry_at` has passed (RC23, N17).
    kinds_failing: bool,
    /// Marks in a row that had a failed kind read.
    kinds_fail_streak: u32,
    /// Extra passes put off for a failed kind read (RC23), for the status.
    kind_read_backoffs: u64,
    /// The monotonic instant before which a failed kind read asks for no
    /// extra pass.
    kinds_retry_at: Option<Duration>,
    closed_logged: bool,
    scope_logged: bool,
    config_gone_logged: bool,
}

impl RemoteState {
    /// An object whose DELETE may have been sent was found in use: one count
    /// and one `error!` per object (N11).
    fn count_integrity(&mut self, obj: ObjectRef, reason: &'static str, what: &'static str) {
        if self.integrity.insert(obj) {
            self.uncondemn_after_send = self.uncondemn_after_send.saturating_add(1);
            self.publish_counts();
            tracing::error!(obj = ?obj, reason, "{what}");
        }
    }

    /// The bucket copy of `obj` is gone, its local half has not finished and it
    /// was found in use: the half is stopped here, so whatever the local side
    /// still holds is the last copy (S13). False when no local half waited.
    fn stop_local_half(
        &mut self,
        obj: ObjectRef,
        now: Duration,
        passes: u64,
        reason: &'static str,
    ) -> bool {
        let Some(q) = self.finish_later.remove(&obj) else {
            return false;
        };
        self.local_failed.remove(&obj);
        self.ambiguous.insert(obj, passes);
        self.settled_at
            .entry(obj)
            .or_insert(q.settled_at.unwrap_or(now));
        self.count_integrity(
            obj,
            reason,
            "gc: an object whose bucket copy is deleted was found referenced; its local half is stopped and what is left locally is the last copy",
        );
        true
    }

    /// Hands the collector's own counters to the half, which shows them in its
    /// stats (the engine owns the collector; the status reads the half).
    fn publish_counts(&self) {
        self.half.collector_counts(CollectorCounts {
            uncondemn_after_send: self.uncondemn_after_send,
            uncondemned_marked: self.uncondemned_marked,
            kind_read_backoffs: self.kind_read_backoffs,
            repairs_pending: u64::try_from(self.repairing.len()).unwrap_or(u64::MAX),
            repaired: self.repaired,
            unlisted: self.unlisted,
            repair_lost: u64::try_from(self.repair_lost_keys.len()).unwrap_or(u64::MAX),
        });
    }
}

/// The phase-1 collector (`lunix-gc`).
///
/// The collector must live as long as the engine: the unnamed compaction
/// outputs and the moves not yet handed over are memory only, and a wiring
/// that rebuilt it while moves were pending would lose that protection.
pub struct Gc {
    cfg: GcConfig,
    floor: Arc<dyn FloorSource>,
    points: Points,
    loaded: bool,
    list: CondemnedList,
    grace: GraceStarts,
    outputs: BTreeSet<SegId>,
    /// The highest id named by a FULL read by `observe_named` that has a
    /// successor FULL; the tip's own names never count. Every segment at or
    /// below it was named by a durable FULL below the tip, except compaction
    /// outputs still in `outputs` and segments no index entry points into
    /// (orphans): ids are allocated in order and a cut names everything it
    /// wrote. A copy only the tip names is not durable for this rule: after
    /// `fsck --repair --truncate-tip` it is above the new chain's mark and the
    /// mount sweep deletes it.
    named_high: u64,
    /// The newest commit `observe_named` has read.
    scanned: Option<CommitSeq>,
    /// [`named_by_retained`] for one tip: the FULLs below the tip's
    /// `chain_floor` are read from the store once per tip, not every step.
    retained_cache: Option<(CommitSeq, BTreeSet<u64>, BTreeSet<CommitSeq>)>,
    /// Facts of the current step (`None` between steps).
    facts: Option<Facts>,
    /// Objects whose delete call failed: the file may be gone without its
    /// bytes released. Released when a later recheck finds it gone.
    uncertain: BTreeMap<ObjectRef, u64>,
    /// Segments whose file is gone and whose index follow-up (drop the
    /// entries, clear the flag) is still to do: one index update for a
    /// delete phase, flushed at its end, at the end of the step that made
    /// them (so nothing is pending while the collector is not running: a
    /// clean close leaves none) and when `RETIRE_BATCH` are queued. Until
    /// then the flag stays, so dedup never reaches them; a crash or an
    /// abandoned pass loses nothing (`reconcile` and the verdict `Gone` redo
    /// it from the list and the flags).
    retired: Vec<SegId>,
    /// Segments a recheck un-condemned: their flags are cleared, and the list
    /// (already changed in memory) stored, by the same flush.
    uncondemned: Vec<SegId>,
    /// The list differs from the stored one (an un-condemn is queued).
    list_dirty: bool,
    /// Compaction sources with an extent that does not open.
    bad_sources: BTreeSet<SegId>,
    /// Without a remote half: the lost segments in use already logged.
    lost_local: BTreeSet<ObjectRef>,
    /// Listed segments whose last delete verdict was a deferral until a FULL
    /// names live copies (they wait for a commit, not for time). Rewritten by
    /// every verdict; entries no longer listed are not reported.
    held_for_full: BTreeSet<SegId>,
    outbox: Vec<Moved>,
    /// A pass was asked for (`request_pass`): the next idle step starts one
    /// whether or not it is due.
    forced: bool,
    phase: Phase,
    ctx: Option<PassCtx>,
    /// When the last pass of any kind ended (the duty cap and the
    /// recheck-only delay are measured from it).
    last_end: Option<Duration>,
    last_tip: Option<CommitSeq>,
    last_pins: Option<BTreeSet<CommitSeq>>,
    /// The last pass changed something (a line other than `defer`). A pass
    /// that changed nothing is not repeated until the tip or the pins change
    /// (M17.B stack review S-1).
    last_pass_changed: bool,
    /// A delete was deferred until a FULL below the tip names the live copies
    /// (`GcProgress::cut_wanted`).
    cut_wanted: bool,
    /// The tip a cut was last asked for: one request per tip.
    cut_asked_at: Option<CommitSeq>,
    stats: GcStats,
    last_pass: Option<GcPassSummary>,
    totals: GcPassSummary,
    last_finished_ms: Option<u64>,
    peak_heap: usize,
    unit_count: u64,
    last_compacted: Vec<compact::Candidate>,
    /// Where the current pass spends its time.
    prof: PassProfile,
    /// The kind of the current (or last) pass.
    kind: PassKind,
    /// The engine reports pressure ([`Collector::set_pressure`]).
    pressure: bool,
    /// When the last pass that was not recheck-only ended: the regular
    /// schedule is measured from it, so recheck-only passes cannot starve
    /// compaction.
    pub(crate) last_full_end: Option<Duration>,
    /// Reclaim counters ([`GcReclaimStats`]).
    reclaim: GcReclaimStats,
    /// The tip a mark pinned its roots at in this call and that has not
    /// finished, until the engine takes it ([`Collector::take_mark_report`]).
    mark_started: Option<CommitSeq>,
    /// The marks that finished in this call (their tip roots' entry counts
    /// and what they condemned), until the engine takes them.
    mark_finished: Vec<MarkFinished>,
    /// Segments condemned through [`Collector::propose_dead`] and not yet
    /// deleted, un-condemned or forgotten, with the cut they went dead in
    /// (memory only; it names a verdict a proposal got).
    proposed: BTreeMap<SegId, CommitSeq>,
    /// The condemn lines of proposals, written into the next pass's evidence
    /// object (no object per proposal: one per cut would turn the kept
    /// history over in minutes). A crash loses them: the list file still has
    /// `condemned_at`, and the delete line is written by the pass that deletes.
    carried: Evidence,
    /// The last error a proposal logged (once per distinct error).
    propose_error: Option<String>,
    /// Whether `note_dead` builds the lists the engine's shadow judgement
    /// reads (see `Collector::set_shadow_judge`); on until the engine says
    /// otherwise.
    shadow_judge: bool,
    /// The last pass did reclaim work worth hurrying for ([`reclaim_busy`]):
    /// with `pipeline`, the next is due after [`Gc::min_gap`].
    last_pass_busy: bool,
    /// Time the last finished pass spent in its marks, on the view's clock
    /// (the duty-cycle cap, [`Gc::min_gap`]). Tests set it directly.
    pub(crate) last_mark: Duration,
    /// The last pass was abandoned: the grace trigger waits `pass_interval`.
    pub(crate) last_aborted: bool,
    /// When the last mark of a scheduled pass began: a listed object whose
    /// grace ends after it waits for the next mark.
    last_mark_start: Option<Duration>,
    /// As `last_mark_start`, for marks of passes that were not recheck-only:
    /// the regular grace trigger reads it, so a recheck-only pass does not
    /// consume that trigger.
    last_full_mark_start: Option<Duration>,
    /// The grace the last mark judged with: a grace that shrank since (the
    /// engine's pressure floor) makes objects deletable that the last mark
    /// deferred, whatever the time of that mark.
    last_mark_grace: Duration,
    /// The grace of the verdict being applied (lag figures).
    used_grace: Duration,
    /// The grace `params.grace` had at the last call, and since when.
    seen_grace: Option<Duration>,
    grace_changed: Duration,
    /// The short grace of condemned segments the engine asked for
    /// ([`Collector::set_segment_grace`]); `None` outside pressure, whatever
    /// the engine said last (the collector refuses a short grace without it).
    seg_grace: Option<Duration>,
    /// The segment grace the last mark judged with (as `last_mark_grace`).
    last_mark_seg_grace: Duration,
    /// The segment grace in force at the last call (`GcStatusSnapshot`).
    seen_seg_grace: Option<Duration>,
    /// Test-only: when the short segment grace last came into force.
    #[cfg(test)]
    seg_onset: Duration,
    /// The lag figures of the pass in progress: sum, max and count of
    /// milliseconds, and the same total of the recheck-only passes.
    pass_lag: (u64, u64, u64),
    /// The space ladder asked for a pass now (`Collector::expedite`): the next
    /// idle `due` starts a recheck-only pass regardless of the duty gap, once.
    expedite: bool,
    /// The pass in progress was started by `expedite`: later calls keep it.
    expedited: bool,
    /// What the marks cost (`GcStatusSnapshot::mark`).
    mark_stats: lunix_iface::gc::GcMarkStats,
    /// The remote half's state; `None` is phase 1 byte for byte (K7).
    remote: Option<RemoteState>,
}

impl std::fmt::Debug for Gc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gc")
            .field("phase", &self.state())
            .field("condemned", &self.list.entries.len())
            .field("outputs", &self.outputs)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// Flags the segments among `todo` in the index, in one durable update.
fn flag_segments(view: &GcView<'_>, todo: &[(ObjectRef, u64)]) -> Result<()> {
    let segs: Vec<SegId> = todo
        .iter()
        .filter_map(|&(obj, _)| match obj {
            ObjectRef::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    if segs.is_empty() {
        return Ok(());
    }
    view.index.mark_condemned_all(&segs)
}

/// Segments whose index follow-up one update covers at most (a delete phase
/// and a step flush theirs at their end too).
pub const RETIRE_BATCH: usize = 256;

impl Gc {
    /// A collector. `floor` is where the rollback floor is read (the volume
    /// directory in production).
    pub fn new(floor: Arc<dyn FloorSource>, cfg: GcConfig) -> Self {
        Self::with_hooks(floor, cfg, Arc::new(NoHooks))
    }

    /// Gives the collector its remote half (K7): objects that may be in the
    /// bucket are then deleted in three stages (admit, send, finish) and
    /// every grace is `max(gc_grace, gc_remote_grace)`. Call before the first
    /// step.
    #[must_use]
    pub fn with_remote(mut self, half: Arc<dyn RemoteHalf>) -> Self {
        self.remote = Some(RemoteState {
            half,
            queued: BTreeMap::new(),
            finish_later: BTreeMap::new(),
            clear_later: BTreeSet::new(),
            ambiguous: BTreeMap::new(),
            settled_at: BTreeMap::new(),
            started: None,
            fresh: BTreeSet::new(),
            repairing: BTreeSet::new(),
            asked: BTreeSet::new(),
            repair_gen: Gen::default(),
            repaired_keys: BTreeSet::new(),
            unlisted_by_repair: Vec::new(),
            repaired: 0,
            unlisted: 0,
            repair_lost_keys: BTreeSet::new(),
            tenure_recorded: false,
            commit_verdicts: BTreeMap::new(),
            commit_rows: BTreeMap::new(),
            local: BTreeSet::new(),
            uncondemn_after_send: 0,
            integrity: BTreeSet::new(),
            local_failed: BTreeSet::new(),
            local_half_failed: 0,
            uncondemned_marked: 0,
            commit_kept_undecodable: 0,
            deferred_stale_hint: 0,
            r8_cuts: 0,
            mark_window: None,
            mark_listed: false,
            listed_before: std::cell::Cell::new(false),
            bucket_gone: BTreeSet::new(),
            unlisted_dropped: 0,
            source_bytes_fetched: 0,
            sources_skipped: 0,
            source_answer_faults: 0,
            kinds_pending: false,
            kinds_last_pending: false,
            kinds_failing: false,
            kinds_fail_streak: 0,
            kind_read_backoffs: 0,
            kinds_retry_at: None,
            closed_logged: false,
            scope_logged: false,
            config_gone_logged: false,
        });
        self
    }

    /// The counters of the remote half, with the collector's own; `None`
    /// without a half.
    pub fn remote_stats(&self) -> Option<RemoteStats> {
        let st = self.remote.as_ref()?;
        let mut s = st.half.stats();
        s.uncondemn_after_send = st.uncondemn_after_send;
        s.local_half_failed = st.local_half_failed;
        s.uncondemned_marked = st.uncondemned_marked;
        s.commit_kept_undecodable = st.commit_kept_undecodable;
        s.deferred_stale_hint = st.deferred_stale_hint;
        s.r8_cuts = st.r8_cuts;
        s.unlisted_dropped = st.unlisted_dropped;
        s.source_bytes_fetched = st.source_bytes_fetched;
        s.sources_skipped = st.sources_skipped;
        s.source_answer_faults = st.source_answer_faults;
        s.repairs_pending = u64::try_from(st.repairing.len()).unwrap_or(u64::MAX);
        s.repaired = st.repaired;
        s.unlisted = st.unlisted;
        s.repair_lost = u64::try_from(st.repair_lost_keys.len()).unwrap_or(u64::MAX);
        Some(s)
    }

    /// A collector with test hooks.
    pub fn with_hooks(floor: Arc<dyn FloorSource>, cfg: GcConfig, hooks: Arc<dyn GcHooks>) -> Self {
        Self {
            cfg,
            floor,
            points: Points::new(hooks),
            loaded: false,
            list: CondemnedList::default(),
            grace: GraceStarts::new(),
            outputs: BTreeSet::new(),
            named_high: 0,
            scanned: None,
            retained_cache: None,
            facts: None,
            uncertain: BTreeMap::new(),
            retired: Vec::new(),
            uncondemned: Vec::new(),
            list_dirty: false,
            bad_sources: BTreeSet::new(),
            lost_local: BTreeSet::new(),
            held_for_full: BTreeSet::new(),
            outbox: Vec::new(),
            forced: false,
            phase: Phase::Idle,
            ctx: None,
            last_end: None,
            last_tip: None,
            last_pins: None,
            last_pass_changed: true,
            cut_wanted: false,
            cut_asked_at: None,
            stats: GcStats::default(),
            last_pass: None,
            totals: GcPassSummary::default(),
            last_finished_ms: None,
            peak_heap: 0,
            unit_count: 0,
            last_compacted: Vec::new(),
            prof: PassProfile::default(),
            kind: PassKind::Whole,
            pressure: false,
            last_full_end: None,
            reclaim: GcReclaimStats::default(),
            mark_started: None,
            mark_finished: Vec::new(),
            proposed: BTreeMap::new(),
            carried: Evidence::default(),
            propose_error: None,
            shadow_judge: true,
            last_pass_busy: false,
            last_mark: Duration::ZERO,
            last_aborted: false,
            last_mark_start: None,
            last_full_mark_start: None,
            last_mark_grace: Duration::ZERO,
            used_grace: Duration::ZERO,
            seen_grace: None,
            grace_changed: Duration::ZERO,
            seg_grace: None,
            last_mark_seg_grace: Duration::ZERO,
            seen_seg_grace: None,
            #[cfg(test)]
            seg_onset: Duration::ZERO,
            pass_lag: (0, 0, 0),
            expedite: false,
            expedited: false,
            mark_stats: lunix_iface::gc::GcMarkStats::default(),
            remote: None,
        }
    }

    /// The state for `GcStatus` (M12's `GcControl::status`).
    pub fn status(&self) -> GcStatusSnapshot {
        GcStatusSnapshot {
            state: match self.state() {
                GcState::Idle => None,
                s => Some(s),
            },
            condemned_pending: self.list.entries.len() as u64,
            condemned_segments: self
                .list
                .entries
                .keys()
                .filter(|o| matches!(o, ObjectRef::Segment(_)))
                .count() as u64,
            condemned_segments_held: self
                .held_for_full
                .iter()
                .filter(|s| self.list.entries.contains_key(&ObjectRef::Segment(**s)))
                .count() as u64,
            moved_pending: self.outputs.len() as u64,
            last_pass: self.last_pass.clone(),
            stats: self.stats,
            last_finished_ms: self.last_finished_ms,
            requests: 0,
            // 0 unless a short grace is in force (then it differs from the
            // general grace), so the status is as before with the key off.
            segment_grace_ms: self
                .seen_seg_grace
                .filter(|g| Some(*g) != self.seen_grace)
                .map_or(0, |g| u64::try_from(g.as_millis()).unwrap_or(u64::MAX)),
            reclaim: Box::new(self.reclaim),
            refs: None,
            mark: Box::new(self.mark_stats),
        }
    }

    /// The sums of every pass summary of this process (`pass` is the count
    /// of passes that wrote an evidence object).
    pub fn totals(&self) -> GcPassSummary {
        self.totals.clone()
    }

    /// The condemned objects, as the list holds them.
    pub fn condemned(&self) -> Vec<ObjectRef> {
        self.list.entries.keys().copied().collect()
    }

    /// Compaction outputs this process sealed that no FULL names yet (never
    /// condemned).
    pub fn unnamed_outputs(&self) -> Vec<SegId> {
        self.outputs.iter().copied().collect()
    }

    /// Compaction sources skipped because an extent did not open.
    pub fn skipped_sources(&self) -> Vec<SegId> {
        self.bad_sources.iter().copied().collect()
    }

    /// The largest heap the collector held beyond the live-extent set,
    /// estimated from its own structures (the plan's 64 MiB gate).
    pub fn peak_heap_beyond_live(&self) -> usize {
        self.peak_heap
    }

    /// The segments the last compaction read from, with their liveness then.
    pub fn last_compacted(&self) -> &[compact::Candidate] {
        &self.last_compacted
    }

    /// The condemn lines of proposals no pass has written yet (tests).
    #[cfg(test)]
    pub(crate) fn carried_text(&self) -> String {
        self.carried.text()
    }

    /// Segments condemned by a proposal and not yet decided (tests).
    #[cfg(test)]
    pub(crate) fn proposed(&self) -> Vec<SegId> {
        self.proposed.keys().copied().collect()
    }

    /// Units of work done so far (tests).
    pub fn units(&self) -> u64 {
        self.unit_count
    }

    /// The kind of the pass in progress, or of the last one (tests).
    #[cfg(test)]
    pub(crate) fn pass_kind(&self) -> &'static str {
        match self.kind {
            PassKind::Whole => "whole",
            PassKind::Pipelined => "pipelined",
            PassKind::Recheck => "recheck",
        }
    }

    /// Where the pass is (the evidence write at the end reports as
    /// `Compacting`).
    pub fn state(&self) -> GcState {
        match &self.phase {
            Phase::Idle => GcState::Idle,
            Phase::Marking(_) => GcState::Marking,
            Phase::Condemning { .. } => GcState::Condemning,
            Phase::Grace { .. } => GcState::Grace,
            Phase::Rechecking(_) => GcState::Rechecking,
            Phase::Deleting { .. } => GcState::Deleting,
            Phase::Compacting(_) | Phase::Finishing => GcState::Compacting,
        }
    }

    fn precheck(&self, view: &GcView<'_>) -> Result<()> {
        self.points.alive()?;
        config::validate(&view.params)?;
        // The hook's preconditions (M11 guarantees them): between cuts, the
        // in-memory map equals the tip's root.
        if view.map.root() != view.tip.map_root || view.map.dirty_leaf_count() != 0 {
            return Err(Error::invalid(
                "gc step outside its preconditions: the map is not the tip's",
            ));
        }
        let tip_retained = view.retained.iter().any(|c| match c {
            Commit::Full(f) => {
                f.common.commit_seq == view.tip.commit_seq && f.map_root == view.tip.map_root
            }
            _ => false,
        });
        if !tip_retained {
            return Err(Error::invalid("the view's retained commits miss the tip"));
        }
        Ok(())
    }

    /// Loads the condemned list once (read-only).
    fn load(&mut self, view: &GcView<'_>) -> Result<()> {
        if self.loaded {
            return Ok(());
        }
        let now = view.clock.monotonic();
        self.list = view
            .state
            .load_condemned()?
            .as_ref()
            .and_then(CondemnedList::from_file)
            .unwrap_or_default();
        self.grace = self.list.entries.keys().map(|o| (*o, now)).collect();
        if let Some(st) = &mut self.remote {
            // The anchor of every key nobody remembers (M1): this start.
            st.started.get_or_insert(now);
        }
        self.loaded = true;
        Ok(())
    }

    /// The facts of this step.
    /// The objects and commit seqs of GC's retained set, cached per tip.
    fn retained_names(
        &mut self,
        view: &GcView<'_>,
    ) -> Result<(BTreeSet<u64>, BTreeSet<CommitSeq>)> {
        if let Some((tip, named, seqs)) = &self.retained_cache {
            if *tip == view.tip.commit_seq {
                return Ok((named.clone(), seqs.clone()));
            }
        }
        let (named, seqs) = named_by_retained(view)?;
        self.retained_cache = Some((view.tip.commit_seq, named.clone(), seqs.clone()));
        Ok((named, seqs))
    }

    fn facts(&mut self, view: &GcView<'_>) -> Result<&Facts> {
        if self.facts.is_none() {
            let by = self.retained_names(view)?;
            let mut f = Facts::read(view, &*self.floor, self.named_high, by)?;
            if let Some(st) = &self.remote {
                f.orphan = st.half.orphan_rule(HighWaterMark::from(f.hwm));
            }
            self.facts = Some(f);
        }
        self.facts
            .as_ref()
            .ok_or(Error::invalid("gc facts missing"))
    }

    /// Makes the index flags and the list agree: a listed segment without a
    /// flag is flagged and its grace restarts; a flagged segment that is not
    /// listed is adopted (fresh grace) when it exists; one that is gone has
    /// its index entries dropped before its flag is cleared.
    fn reconcile(&mut self, view: &GcView<'_>) -> Result<()> {
        let now = view.clock.monotonic();
        let wall = view.clock.now();
        let flagged: BTreeSet<SegId> = view.index.condemned()?.into_iter().collect();
        let existing: BTreeMap<SegId, u64> = view
            .segments
            .list()?
            .into_iter()
            .map(|s| (s.seg, s.size_bytes))
            .collect();
        let mut changed = false;
        let mut unflagged = Vec::new();
        for obj in self.list.entries.keys().copied().collect::<Vec<_>>() {
            if let ObjectRef::Segment(s) = obj {
                if !flagged.contains(&s) && existing.contains_key(&s) {
                    unflagged.push(s);
                    self.grace.insert(obj, now);
                }
            }
            // An entry whose condemn was interrupted before its grace began.
            let g = self.grace.entry(obj).or_insert(now);
            if *g == Duration::MAX {
                *g = now;
            }
        }
        if !unflagged.is_empty() {
            view.index.mark_condemned_all(&unflagged)?;
        }
        let mut gone = Vec::new();
        for s in flagged {
            let obj = ObjectRef::Segment(s);
            if self.list.entries.contains_key(&obj) {
                continue;
            }
            match existing.get(&s) {
                Some(&bytes) => {
                    self.list.entries.insert(
                        obj,
                        CondemnedEntry {
                            condemned_at: wall,
                            bytes,
                        },
                    );
                    self.grace.insert(obj, now);
                    changed = true;
                }
                None => {
                    gone.push(s);
                }
            }
        }
        // Never clear a flag while entries may still point in: the update
        // drops the entries and clears the flags together.
        // With a remote tier the file's absence proves nothing about the
        // bucket (N2, K5): the entries are dropped only for a segment the
        // half confirmed gone with an authenticated 404; the others keep
        // their flag and are asked again at the next pass. A key the reaper
        // still holds is not asked about at all (S2).
        let mut clear_later = Vec::new();
        if let Some(st) = &self.remote {
            let half = Arc::clone(&st.half);
            let mut absent = Vec::new();
            for s in std::mem::take(&mut gone) {
                let obj = ObjectRef::Segment(s);
                if st.queued.contains_key(&obj) || st.finish_later.contains_key(&obj) {
                    continue;
                }
                if half.confirm_gone(s) == Gone::Absent {
                    half.settled_elsewhere(obj);
                    if !half.clear_mark(obj) {
                        clear_later.push(obj);
                    }
                    absent.push(s);
                }
            }
            gone = absent;
        }
        if let Some(st) = &mut self.remote {
            st.clear_later.extend(clear_later);
        }
        if !gone.is_empty() {
            view.index.retire_segments(&gone)?;
        }
        if changed {
            self.store_list(view)?;
        }
        Ok(())
    }

    /// Stores the list; what a queued un-condemn still had to store is
    /// stored with it.
    fn store_list(&mut self, view: &GcView<'_>) -> Result<()> {
        view.state.store_condemned(&self.list.to_file()?)?;
        self.list_dirty = false;
        if self
            .remote
            .as_ref()
            .is_some_and(|st| !st.unlisted_by_repair.is_empty())
        {
            // The list is stored without the repaired entries (and their
            // flags were cleared before it): a restart finds no entry, no
            // flag, and the object on the bucket.
            if let Some(st) = &mut self.remote {
                st.unlisted_by_repair.clear();
            }
            point!(self.points, "gc.remote.repair.after_unlist");
        }
        Ok(())
    }

    /// Reads the FULLs committed since the last call that have a successor
    /// (the tip is read once the next FULL exists): every id they name
    /// raises `named_high`. Requiring a successor keeps a copy that only the
    /// tip names from counting as durable: `--truncate-tip` may drop the tip,
    /// and the mount sweep then deletes everything above the new chain's mark
    /// (M17.B review B-1); it also covers an engine that has not persisted a
    /// FULL's index entries at its own C8 (N13). A
    /// compaction output a retained or read FULL names is no longer pending.
    /// Commit objects are durable when they exist, and GC deletes none it
    /// has not seen here first (a commit is condemned only in a pass, after
    /// this ran), so no FULL is missed.
    fn observe_named(&mut self, view: &GcView<'_>) -> Result<()> {
        let (named, _) = self.retained_names(view)?;
        self.outputs.retain(|o| !named.contains(&o.raw()));
        let Some(last) = view.tip.commit_seq.0.checked_sub(1).map(CommitSeq) else {
            return Ok(());
        };
        if self.scanned.is_some_and(|s| s >= last) {
            return Ok(());
        }
        // A commit not read yet (`Busy`) does not stop the others from being
        // asked for: the pass fails at the end, and the memo is full by the
        // next one (S15).
        let mut unread: Option<Error> = None;
        for c in view.commits.list()? {
            if c.seq > last || self.scanned.is_some_and(|s| c.seq <= s) {
                continue;
            }
            let bytes = match view.commits.get(c.seq) {
                Ok(b) => b,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) if e.kind() == ErrorKind::Busy => {
                    unread.get_or_insert(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Commit::Full(f) = view.commit_codec.open_commit(c.seq, &bytes)? {
                for id in f
                    .new_segments
                    .iter()
                    .chain(&f.map_packs)
                    .chain(&f.index_packs)
                    .chain(f.map_root.pack.iter())
                {
                    self.named_high = self.named_high.max(id.raw());
                }
                for s in &f.new_segments {
                    self.outputs.remove(s);
                }
            }
        }
        if let Some(e) = unread {
            return Err(e);
        }
        self.scanned = Some(last);
        Ok(())
    }

    /// A listed object's grace ended at or before `now` and after the last
    /// mark began: the next mark can delete it.
    ///
    /// Measured against the last mark of a pass that was not recheck-only
    /// (a recheck-only pass does not consume this trigger). A grace that
    /// shrank since that mark judged (pressure) counts every object whose
    /// shorter grace ended.
    fn grace_ended_since_mark(&self, view: &GcView<'_>, now: Duration) -> bool {
        self.grace
            .iter()
            .filter(|&(_, &t)| t != Duration::MAX)
            .any(|(&obj, &t)| {
                let (grace, last) = (self.grace_of(view, obj), self.last_mark_grace_of(obj));
                let end = t.saturating_add(grace);
                end <= now && (grace < last || self.last_full_mark_start.is_none_or(|m| m < end))
            })
    }

    /// The segment grace in force: the short grace under pressure when the
    /// engine asked for one (never longer than the general grace in force),
    /// else the general grace.
    fn segment_grace(&self, view: &GcView<'_>) -> Duration {
        if let Some(g) = self.remote_grace(view) {
            return g;
        }
        self.seg_grace
            .map_or(view.params.grace, |g| g.min(view.params.grace))
    }

    /// The grace of one listed object: the segment grace for a segment, the
    /// general grace for a map pack, an index run or a commit object (ADR-32
    /// amendment: the short grace is for segments only).
    fn grace_of(&self, view: &GcView<'_>, obj: ObjectRef) -> Duration {
        if let Some(g) = self.remote_grace(view) {
            return g.max(self.upload_floor_of(obj));
        }
        #[cfg(test)]
        if PGRACE_MUTANT.with(std::cell::Cell::get) == PgraceMutant::AllObjects {
            return self.segment_grace(view);
        }
        match obj {
            ObjectRef::Segment(_) => self.segment_grace(view),
            ObjectRef::Pack(_) | ObjectRef::Run(_) | ObjectRef::Commit(_) => view.params.grace,
        }
    }

    /// The segment grace of the urgent pass, whose base is the grace floor.
    fn urgent_segment_grace(&self, view: &GcView<'_>) -> Duration {
        if let Some(g) = self.remote_grace(view) {
            return g;
        }
        let floor = config::grace_floor(&view.params);
        self.seg_grace.map_or(floor, |g| g.min(floor))
    }

    /// As [`Gc::grace_of`] for the urgent pass.
    fn urgent_grace_of(&self, view: &GcView<'_>, obj: ObjectRef) -> Duration {
        if let Some(g) = self.remote_grace(view) {
            return g.max(self.upload_floor_of(obj));
        }
        match obj {
            ObjectRef::Segment(_) => self.urgent_segment_grace(view),
            ObjectRef::Pack(_) | ObjectRef::Run(_) | ObjectRef::Commit(_) => {
                config::grace_floor(&view.params)
            }
        }
    }

    /// The grace the last mark judged `obj` with.
    fn last_mark_grace_of(&self, obj: ObjectRef) -> Duration {
        match obj {
            ObjectRef::Segment(_) => self.last_mark_seg_grace,
            ObjectRef::Pack(_) | ObjectRef::Run(_) | ObjectRef::Commit(_) => self.last_mark_grace,
        }
    }

    /// The least grace the size of `obj` asks for: an index run or a map pack
    /// may be uploaded in one long multipart upload, and no DELETE is sent
    /// while that can still land. Zero for a segment or a commit (bounded by
    /// the size the remote grace floor is built on) and without a half. The
    /// size is the condemned entry's; a run or pack with no entry, or one of
    /// zero bytes, has no known size and waits for ever.
    fn upload_floor_of(&self, obj: ObjectRef) -> Duration {
        let Some(st) = &self.remote else {
            return Duration::ZERO;
        };
        match obj {
            ObjectRef::Segment(_) | ObjectRef::Commit(_) => Duration::ZERO,
            ObjectRef::Pack(_) | ObjectRef::Run(_) => self
                .list
                .entries
                .get(&obj)
                .filter(|e| e.bytes != 0)
                .map_or(Duration::MAX, |e| st.half.upload_floor(e.bytes)),
        }
    }

    /// Records the graces a mark judged with.
    fn note_mark_graces(&mut self, view: &GcView<'_>) {
        self.last_mark_grace = self.remote_grace(view).unwrap_or(view.params.grace);
        self.last_mark_seg_grace = self.segment_grace(view);
    }

    /// The kind of pass to start now, if one is due.
    fn due(&mut self, view: &GcView<'_>) -> Result<Option<PassKind>> {
        // The space ladder asked for a pass now (`Collector::expedite`): a
        // recheck-only pass (mark, condemn, delete, end; no compaction),
        // whatever the duty gap.
        if self.expedite {
            return Ok(Some(PassKind::Recheck));
        }
        if self.forced {
            return Ok(Some(PassKind::Whole));
        }
        let now = view.clock.monotonic();
        // The regular pass wins when both are due: it contains the recheck.
        if self.regular_due(view, now)? {
            return Ok(Some(if self.cfg.pipeline {
                PassKind::Pipelined
            } else {
                PassKind::Whole
            }));
        }
        Ok(self.fast_due(view, now).then_some(PassKind::Recheck))
    }

    /// A regular pass (with compaction) is due. Measured from the end of the
    /// last regular pass (a recheck-only pass or a ladder restart does not
    /// move it), at least the duty cap after it.
    fn regular_due(&mut self, view: &GcView<'_>, now: Duration) -> Result<bool> {
        let waited = |d: Duration| {
            self.last_full_end
                .is_none_or(|end| now >= end.saturating_add(d))
        };
        let gap = self.min_gap();
        // The duty gap of the regular pass counts from the end of the last
        // **regular** pass: recheck-only passes under pressure follow each
        // other at one times their mark, and counting from their end would
        // keep the regular pass (and its compaction) from ever being due (B2
        // run of 2026-11-29: from pass 57 on only recheck-only passes ran, no
        // compaction, ENOSPC at 29 GB live of 48 GiB).
        if !self
            .last_full_end
            .is_none_or(|e| now >= e.saturating_add(self.last_mark.saturating_mul(DUTY_FACTOR)))
        {
            return Ok(false);
        }
        // Pipelined: a grace that ended since the last mark began makes its
        // object deletable by the next mark; it does not wait for
        // `pass_interval` (after an abandoned pass it does).
        if self.cfg.pipeline
            && waited(if self.last_aborted {
                self.cfg.pass_interval.max(gap)
            } else {
                gap
            })
            && self.grace_ended_since_mark(view, now)
        {
            return Ok(true);
        }
        let interval = if self.cfg.pipeline && self.last_pass_busy {
            gap
        } else {
            self.cfg.pass_interval.max(gap)
        };
        if !waited(interval) {
            return Ok(false);
        }
        if self.last_tip != Some(view.tip.commit_seq)
            || (!self.list.entries.is_empty() && self.last_pass_changed)
            || !self.uncertain.is_empty()
            // A commit kind still being read is decided by a later pass,
            // with no trigger of its own (level-triggered, M2).
            // A read that failed is asked for again after a growing pause
            // (RC23): a bucket that cannot read a kind for the whole tenure
            // costs a full mark per pause, not per interval. The pause
            // holds the ask and the pass after it that takes the answer
            // alike; both wait for the instant the failure set.
            || self.remote.as_ref().is_some_and(|st| {
                (st.kinds_pending || st.kinds_failing)
                    && st.kinds_retry_at.is_none_or(|t| now >= t)
            })
        {
            return Ok(true);
        }
        let pins: BTreeSet<CommitSeq> = view.pins.roots()?.iter().map(|p| p.commit_seq).collect();
        if self.last_pins.as_ref() != Some(&pins) {
            return Ok(true);
        }
        // Nothing changed: look again (the pins too) one interval from now,
        // not at every idle tick; the volume is idle now.
        self.last_full_end = Some(now);
        self.last_pass_busy = false;
        Ok(false)
    }

    /// A recheck-only pass is due: under pressure (or `fast_recheck_always`),
    /// at least `FAST_DUTY_FACTOR` times the last mark (the duty cap) has passed since the
    /// end of the last pass, and a listed object's grace ended at least the
    /// delay ago, after the last mark began (so its delete is waiting for a
    /// mark; a grace that shrank at the onset of pressure counts at once).
    /// The delay is counted from the end of the grace, not from the end of
    /// the last pass.
    fn fast_due(&self, view: &GcView<'_>, now: Duration) -> bool {
        let Some(delay) = self.cfg.fast_recheck else {
            return false;
        };
        if !self.cfg.pipeline
            || !(self.pressure || self.cfg.fast_recheck_always)
            || self.last_aborted
        {
            return false;
        }
        // The duty cap counts from the end of the last pass; the delay only
        // from the end of the grace (it batches grace ends, which a pass in
        // progress has done already). This departs from the design text and
        // the simulator, which count the delay from the end of the pass too.
        // Residual cap (B2, S1): one mark's time, not three. With a mark of 50 s
        // three times it left condemned segments past their 2 s grace idle for
        // 169 s at the limit; one times still caps the marking at about half
        // of the coordinator while writes are paced.
        let duty = self.last_mark.saturating_mul(FAST_DUTY_FACTOR);
        if !self.last_end.is_none_or(|e| now >= e.saturating_add(duty)) {
            return false;
        }
        self.grace
            .iter()
            .filter(|&(_, &t)| t != Duration::MAX)
            .any(|(&obj, &t)| {
                let (grace, last) = (self.grace_of(view, obj), self.last_mark_grace_of(obj));
                let end = t.saturating_add(grace);
                end.saturating_add(delay) <= now
                    && (grace < last || self.last_mark_start.is_none_or(|m| m < end))
            })
    }

    /// The shortest time between two pipelined passes: `busy_interval`, and
    /// at least [`DUTY_FACTOR`] times the last pass's mark time, so that
    /// marking takes at most about a quarter of the coordinator however large
    /// the map is. Only the mark counts: deletes and compaction are the
    /// reclaim itself, and capping them too held the collector to about an
    /// eighth of the coordinator (gcrate re-review m-1).
    pub(crate) fn min_gap(&self) -> Duration {
        self.cfg
            .busy_interval
            .min(self.cfg.pass_interval)
            .max(self.last_mark.saturating_mul(DUTY_FACTOR))
    }

    /// Writes the pass's evidence object when it has lines; returns its
    /// number (0 when nothing was written).
    fn write_evidence(&self, view: &GcView<'_>, ctx: &PassCtx) -> Result<u64> {
        if ctx.evidence.is_empty() || ctx.evidence.only_defers() {
            return Ok(0);
        }
        let passes = view.state.evidence_passes()?;
        let pass = view.state.next_pass()?;
        view.state
            .put_evidence(pass, &ctx.evidence.finish(view.clock.now()))?;
        // The local bound: the newest EVIDENCE_KEEP objects stay; at most
        // EVIDENCE_PRUNE_PER_PASS older ones go per pass.
        let keep = EVIDENCE_KEEP.saturating_sub(1);
        if passes.len() > keep {
            let excess = &passes[..passes.len() - keep];
            for &old in excess.iter().take(EVIDENCE_PRUNE_PER_PASS) {
                if let Err(e) = view.state.delete_evidence(old) {
                    tracing::warn!(error = %e, pass = old, "gc: an old evidence object was not pruned");
                    break;
                }
            }
        }
        Ok(pass)
    }

    /// Drops the pass in progress (an error, or an urgent pass). The list,
    /// the index flags and the unnamed outputs stay; the evidence of what the
    /// pass already did is written, best effort.
    fn abort_pass(&mut self, view: &GcView<'_>) {
        self.remote_cancel_all();
        if let Phase::Compacting(Some(c)) = &mut self.phase {
            c.abandon(view);
        }
        if let Some(ctx) = self.ctx.take() {
            match self.write_evidence(view, &ctx) {
                Ok(_) => self.add_totals(&ctx.summary),
                Err(e) => {
                    tracing::warn!(error = %e, "gc: the evidence of an abandoned pass was not written");
                }
            }
        }
        // The queued index follow-up gets one try, so an error in a delete
        // step does not leave the segments it already unlinked flagged until
        // the next pass; what still fails is found by `reconcile` (flagged,
        // no file).
        if self.points.alive().is_ok() {
            if let Err(e) = self.flush_index(view) {
                tracing::warn!(error = %e, "gc: the index follow-up of deleted segments is left to the next pass");
            }
        }
        self.retired.clear();
        self.uncondemned.clear();
        self.phase = Phase::Idle;
        self.expedited = false;
        let now = view.clock.monotonic();
        self.last_end = Some(now);
        self.last_full_end = Some(now);
        // An abandoned pass may have done part of its work (a delete whose
        // call failed) or none (an error in its first mark): the next one
        // runs even if nothing else changed (re-review M-2).
        self.last_pass_changed = true;
        self.last_tip = None;
        // Retried one interval later, not at the busy pace (review m-2).
        self.last_pass_busy = false;
        self.last_aborted = true;
    }

    /// The context of a pass that starts now: the condemn lines of the
    /// proposals made since the last pass are the first lines of its evidence.
    fn new_ctx(&mut self) -> PassCtx {
        PassCtx {
            evidence: std::mem::take(&mut self.carried),
            ..PassCtx::default()
        }
    }

    fn note_heap(&mut self) {
        let mut h = self.list.entries.len() * 64
            + self.carried.heap_bytes()
            + self.proposed.len() * 48
            + self.grace.len() * 48
            + self.outputs.len() * 32
            + self.uncertain.len() * 48;
        h += match &self.phase {
            Phase::Marking(m) | Phase::Rechecking(m) => m.heap_bytes(),
            Phase::Condemning { todo, .. } => todo.capacity() * 24,
            Phase::Deleting { queue, .. } => queue.capacity() * 16,
            Phase::Compacting(Some(c)) => c.heap_bytes(),
            _ => 0,
        };
        if let Some(ctx) = &self.ctx {
            h += ctx.evidence.heap_bytes();
            if let Some(l) = &ctx.liveness {
                h += l.heap_bytes();
            }
        }
        // The live-extent set is accounted for separately (the gate bounds
        // what comes on top of it); two exist only while a recheck is built
        // next to the condemn mark, and then the older one counts here.
        if let (
            Phase::Marking(_) | Phase::Rechecking(_),
            Some(PassCtx {
                liveness: Some(l), ..
            }),
        ) = (&self.phase, &self.ctx)
        {
            h += l.live_set_bytes();
        }
        self.peak_heap = self.peak_heap.max(h);
    }

    fn defer(&mut self, view: &GcView<'_>, obj: ObjectRef, why: &'static str, kind: Deferral) {
        if let Some(ctx) = &mut self.ctx {
            ctx.evidence.defer(view.clock.now(), obj, why, kind);
        }
    }

    fn evidence(
        &mut self,
        view: &GcView<'_>,
        action: Action,
        obj: ObjectRef,
        bytes: u64,
        why: &'static str,
    ) {
        if let Some(ctx) = &mut self.ctx {
            ctx.evidence.add(view.clock.now(), action, obj, bytes, why);
        }
    }

    // ------------------------------------------------------------ units

    /// One unit, timed into the pass profile; logs the profile when the
    /// pass ends.
    fn unit(
        &mut self,
        view: &GcView<'_>,
        budget: &GcBudget,
        freed: &mut u64,
        step_bytes: &mut u64,
    ) -> Result<Flow> {
        let before = self.phase.index();
        // By variant, before the unit moves the phase on.
        let marking = self.phase.is_mark();
        let t = std::time::Instant::now();
        let v0 = view.clock.monotonic();
        let res = self.unit_inner(view, budget, freed, step_bytes);
        if marking {
            // A mark unit (the condemn mark or the recheck), on the view's
            // clock: the duty cap's measure.
            self.prof.mark_view += view.clock.monotonic().saturating_sub(v0);
        }
        if before.is_none() && self.phase.index().is_some() {
            self.prof = PassProfile {
                started: Some(t),
                ..PassProfile::default()
            };
        }
        if let Some(i) = before {
            self.prof.active[i] += t.elapsed();
            self.prof.units[i] += 1;
        }
        if (before.is_some() || self.phase.index().is_some()) && !self.prof.step_counted {
            self.prof.steps += 1;
            self.prof.step_counted = true;
        }
        if let (Some(j), Some(st)) = (self.phase.index(), self.prof.started) {
            self.prof.entered[j].get_or_insert_with(|| st.elapsed());
        }
        if matches!(res, Ok(Flow::PassDone)) {
            self.last_mark = self.prof.mark_view;
            self.log_pass("step");
        }
        res
    }

    /// The `gc pass done` line: where the pass spent its time.
    fn log_pass(&self, how: &'static str) {
        let Some(p) = &self.last_pass else {
            return;
        };
        let wall = self.prof.started.map_or(Duration::ZERO, |s| s.elapsed());
        // INFO for a pass that wrote evidence; on a busy volume passes that
        // changed nothing come every few seconds.
        macro_rules! pass_line {
            ($level:ident) => {
                tracing::$level!(
                    how,
                    kind = ?self.kind,
                    pass = p.pass,
                    mark_ms = PassProfile::ms(self.prof.mark_view),
                    lag_count = self.pass_lag.2,
                    lag_mean_ms = self.pass_lag.0.checked_div(self.pass_lag.2).unwrap_or(0),
                    lag_max_ms = self.pass_lag.1,
                    wall_ms = PassProfile::ms(wall),
                    steps = self.prof.steps,
                    phases = %self.prof.phases(),
                    condemned = p.segments_condemned,
                    segments_deleted = p.segments_deleted,
                    packs_deleted = p.packs_deleted,
                    runs_deleted = p.runs_deleted,
                    commits_deleted = p.commits_deleted,
                    compacted = p.segments_compacted,
                    bytes_freed = p.bytes_freed,
                    bytes_moved = p.bytes_moved,
                    pending = self.list.entries.len(),
                    "gc pass done"
                )
            };
        }
        if p.pass != 0 {
            pass_line!(info);
        } else {
            pass_line!(debug);
        }
    }

    fn unit_inner(
        &mut self,
        view: &GcView<'_>,
        budget: &GcBudget,
        freed: &mut u64,
        step_bytes: &mut u64,
    ) -> Result<Flow> {
        self.unit_count += 1;
        let flow = match std::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Idle => {
                let Some(kind) = self.due(view)? else {
                    return Ok(Flow::Yield);
                };
                self.kind = kind;
                self.pass_lag = (0, 0, 0);
                self.forced = false;
                self.expedited = std::mem::take(&mut self.expedite);
                self.reconcile(view)?;
                self.ctx = Some(self.new_ctx());
                self.last_compacted.clear();
                // A recheck-only pass leaves the regular triggers alone: the
                // new-tip trigger must still fire for the regular pass.
                if kind != PassKind::Recheck {
                    self.last_tip = Some(view.tip.commit_seq);
                }
                self.phase = Phase::Marking(Box::new(
                    Mark::new(self.cfg, self.named_high, self.outputs.clone())
                        .with_remote(self.remote_mark()),
                ));
                Flow::Continue
            }
            Phase::Marking(mut m) => {
                let done = self.mark_unit(&mut m, view)?;
                let t = m.take_init_tip();
                self.note_started(t);
                if t.is_some() {
                    self.remote_capture();
                }
                if done {
                    point!(self.points, "gc.mark.end");
                    let l = m.into_liveness();
                    self.note_mark(&l);
                    self.after_mark(&l);
                    self.remote_mark_done(view, &l)?;
                    let room = (MAX_ENTRIES as usize).saturating_sub(self.list.entries.len());
                    self.facts(view)?;
                    let todo = match &self.facts {
                        Some(f) => Judge {
                            f,
                            l: &l,
                            outputs: &self.outputs,
                            commits: self.remote.as_ref().map(|r| &r.commit_verdicts),
                            add_now: view.pins.add_generation(),
                        }
                        .dead(&self.list, room),
                        None => Vec::new(),
                    };
                    self.note_dead(&l, &todo);
                    let started = l.started;
                    if let Some(ctx) = &mut self.ctx {
                        ctx.liveness = Some(l);
                    }
                    self.phase = if self.kind == PassKind::Whole {
                        if todo.is_empty() && self.list.entries.is_empty() {
                            Phase::Compacting(None)
                        } else {
                            Phase::Condemning {
                                todo,
                                listed: false,
                                flagged: false,
                                then: AfterCondemn::Grace,
                            }
                        }
                    } else {
                        // Pipelined: the newly dead are condemned first (the
                        // flags follow the mark as closely as they can), then
                        // this mark is the recheck of the objects listed
                        // before it whose grace ended before it began.
                        self.last_mark_start = Some(started);
                        self.note_mark_graces(view);
                        if self.kind != PassKind::Recheck {
                            self.last_full_mark_start = Some(started);
                        }
                        let queue: VecDeque<ObjectRef> =
                            self.list.entries.keys().copied().collect();
                        if !todo.is_empty() {
                            Phase::Condemning {
                                todo,
                                listed: false,
                                flagged: false,
                                then: AfterCondemn::Delete(queue),
                            }
                        } else {
                            self.start_deletes(queue)?
                        }
                    };
                } else {
                    self.phase = Phase::Marking(m);
                }
                Flow::Continue
            }
            Phase::Condemning {
                todo,
                listed,
                flagged,
                then,
            } => {
                if !listed {
                    self.list_condemned(view, &todo)?;
                    self.phase = Phase::Condemning {
                        todo,
                        listed: true,
                        flagged: false,
                        then,
                    };
                } else if !flagged {
                    // One durable index update flags every segment of the
                    // pass; the list written first is authoritative.
                    flag_segments(view, &todo)?;
                    self.phase = Phase::Condemning {
                        todo,
                        listed: true,
                        flagged: true,
                        then,
                    };
                } else {
                    let until = self.start_graces(view, &todo);
                    self.phase = match then {
                        AfterCondemn::Grace => {
                            // The condemn mark is not needed again: the
                            // recheck makes its own.
                            if let Some(ctx) = &mut self.ctx {
                                ctx.liveness = None;
                            }
                            Phase::Grace { until }
                        }
                        // Pipelined: the new graces run into the next
                        // passes; the deletes and compaction use this mark.
                        AfterCondemn::Delete(queue) => self.start_deletes(queue)?,
                    };
                }
                Flow::Continue
            }
            Phase::Grace { until } => {
                if view.clock.monotonic() >= until {
                    self.phase = Phase::Rechecking(Box::new(
                        Mark::new(self.cfg, self.named_high, self.outputs.clone())
                            .with_remote(self.remote_mark()),
                    ));
                    Flow::Continue
                } else {
                    self.phase = Phase::Grace { until };
                    Flow::Yield
                }
            }
            Phase::Rechecking(mut m) => {
                let done = self.mark_unit(&mut m, view)?;
                let t = m.take_init_tip();
                self.note_started(t);
                if t.is_some() {
                    self.remote_capture();
                }
                if done {
                    let l = m.into_liveness();
                    self.note_mark(&l);
                    self.after_mark(&l);
                    self.remote_mark_done(view, &l)?;
                    self.last_mark_start = Some(l.started);
                    self.last_full_mark_start = Some(l.started);
                    self.note_mark_graces(view);
                    if let Some(ctx) = &mut self.ctx {
                        ctx.liveness = Some(l);
                    }
                    let queue = self.list.entries.keys().copied().collect();
                    self.phase = Phase::Deleting {
                        start_len: self.list.entries.len(),
                        queue,
                        pipelined: false,
                    };
                } else {
                    self.phase = Phase::Rechecking(m);
                }
                Flow::Continue
            }
            Phase::Deleting {
                mut queue,
                pipelined,
                start_len,
            } => {
                match queue.pop_front() {
                    Some(obj) => {
                        let grace = self.grace_of(view, obj);
                        let v = self.recheck_verdict(view, obj, grace)?;
                        // Pipelined: a grace still running is no news; a
                        // later pass decides (`due` starts it when the grace
                        // ends).
                        let skip = pipelined && matches!(v, Verdict::Defer(_, Deferral::Grace));
                        if !skip {
                            *freed += self.apply_verdict(view, obj, v)?;
                        }
                        self.phase = Phase::Deleting {
                            queue,
                            pipelined,
                            start_len,
                        };
                    }
                    None => {
                        // A queued un-condemn makes the flush store the list
                        // (it holds every delete of the phase too).
                        let stored_by_flush = self.list_dirty;
                        self.flush_index(view)?;
                        // Deletes only remove entries: an unchanged length
                        // is an unchanged list.
                        if !stored_by_flush && (!pipelined || self.list.entries.len() != start_len)
                        {
                            self.store_list(view)?;
                        }
                        self.phase = self.after_deletes();
                    }
                }
                Flow::Continue
            }
            Phase::Compacting(c) => self.compact_unit(view, budget, c, step_bytes),
            Phase::Finishing => {
                // Nothing is queued unless an earlier abort left the list
                // unstored: no-op then.
                self.flush_index(view)?;
                self.finish_pass(view)?;
                Flow::PassDone
            }
        };
        self.note_heap();
        Ok(flow)
    }

    /// What follows the deletes: compaction, except in a recheck-only pass.
    fn after_deletes(&self) -> Phase {
        if self.kind == PassKind::Recheck {
            Phase::Finishing
        } else {
            Phase::Compacting(None)
        }
    }

    /// A pipelined or recheck-only pass's deletes over `queue`, or what
    /// follows them when it is empty.
    fn start_deletes(&self, queue: VecDeque<ObjectRef>) -> Result<Phase> {
        if self.kind == PassKind::Recheck {
            point!(self.points, "gc.recheck.before_delete");
        }
        Ok(self.deleting_or_after(queue))
    }

    fn deleting_or_after(&self, queue: VecDeque<ObjectRef>) -> Phase {
        if queue.is_empty() {
            self.after_deletes()
        } else {
            Phase::Deleting {
                queue,
                pipelined: true,
                start_len: self.list.entries.len(),
            }
        }
    }

    /// Keeps the tip root's entry counts of a finished mark for the engine
    /// (`GcConfig::tip_refs`).
    fn note_mark(&mut self, l: &Liveness) {
        if !self.cfg.tip_refs {
            return;
        }
        // Only one mark runs at a time: the one that began in this call (its
        // start not taken yet) is this one.
        let began_in_call = self.mark_started.take().is_some();
        if let Some(r) = l.roots.first() {
            self.mark_finished.push(MarkFinished {
                refs: TipRefs {
                    tip: r.seq,
                    refs: l.tip_refs.iter().map(|(&s, &n)| (s, n)).collect(),
                },
                began_in_call,
                condemned: None,
            });
        }
    }

    /// Notes the tip a mark pinned its roots at, for the engine's table.
    fn note_started(&mut self, tip: Option<CommitSeq>) {
        if self.cfg.tip_refs {
            self.mark_started = tip.or(self.mark_started);
        }
    }

    /// Keeps what a mark decided about segments for the engine's shadow check
    /// (`GcConfig::tip_refs`): the newly dead ones it condemns (with their
    /// sizes), the ones live by id that no entry of the tip hints at, the
    /// dead ones already listed, and the ones an older retained root names.
    pub(crate) fn note_dead(&mut self, l: &Liveness, todo: &[(ObjectRef, u64)]) {
        for (o, bytes) in todo {
            if matches!(o, ObjectRef::Segment(_)) {
                self.reclaim.mark_condemned_segments += 1;
                self.reclaim.mark_condemned_bytes =
                    self.reclaim.mark_condemned_bytes.saturating_add(*bytes);
            }
        }
        if !self.cfg.tip_refs {
            return;
        }
        let segs = todo
            .iter()
            .filter_map(|(o, bytes)| match o {
                ObjectRef::Segment(s) => Some((*s, *bytes)),
                _ => None,
            })
            .collect();
        // A proposed segment that a retained root other than the tip names
        // (and the tip does not): the lag rule broken, the witness of mode
        // `on`. Counted from the small side: the proposed segments.
        self.reclaim.proposal_named += self
            .proposed
            .keys()
            .filter(|s| l.older_refs.contains(*s) && !l.tip_refs.contains_key(*s))
            .count() as u64;
        // The three lists are for the engine's shadow judgement only: each
        // is a walk over all live, retained or listed segments.
        let (named, live, listed): (Vec<SegId>, Vec<SegId>, Vec<SegId>) = if self.shadow_judge {
            // Named by a retained root other than the tip (and not by the tip).
            let named = l
                .older_refs
                .iter()
                .filter(|s| !l.tip_refs.contains_key(*s))
                .copied()
                .collect();
            let live = l
                .seg_live
                .keys()
                .filter(|s| !l.tip_refs.contains_key(*s))
                .copied()
                .collect();
            let listed = self
                .list
                .entries
                .keys()
                .filter_map(|o| match o {
                    ObjectRef::Segment(s) if l.live_bytes(*s) == 0 => Some(*s),
                    _ => None,
                })
                .collect();
            (named, live, listed)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        let condemned = l.roots.first().map(|r| MarkCondemned {
            tip: r.seq,
            segs,
            live,
            listed,
            named,
        });
        if let Some(f) = self.mark_finished.last_mut() {
            f.condemned = condemned;
        }
    }

    /// One mark unit. A failed mark is dropped with its costs, so what the
    /// cross-check counted before it failed is added to the totals here.
    fn mark_unit(&mut self, m: &mut Mark, view: &GcView<'_>) -> Result<bool> {
        match m.unit(view) {
            Ok(done) => {
                // Between two units of the buffered resolve (P2 review S7): a
                // kill here loses only memory.
                if m.drain_active() {
                    point!(self.points, "gc.mark.drain");
                }
                Ok(done)
            }
            Err(e) => {
                self.mark_stats.total.index_mismatch = self
                    .mark_stats
                    .total
                    .index_mismatch
                    .saturating_add(m.index_mismatch());
                Err(e)
            }
        }
    }

    fn after_mark(&mut self, l: &Liveness) {
        {
            let (t, c) = (&mut self.mark_stats.total, &l.costs);
            t.units += c.units;
            t.unit_us += c.unit_us;
            t.init_us += c.init_us;
            t.nodes_us += c.nodes_us;
            t.leaves_us += c.leaves_us;
            t.finish_us += c.finish_us;
            t.hold_us += c.hold_us;
            t.footer_loads += c.footer_loads;
            t.footer_hits += c.footer_hits;
            t.footer_load_us += c.footer_load_us;
            t.index_gets += c.index_gets;
            t.index_get_us += c.index_get_us;
            t.index_batches += c.index_batches;
            t.index_ids += c.index_ids;
            t.index_blocks += c.index_blocks;
            t.index_bytes += c.index_bytes;
            t.index_mismatch += c.index_mismatch;
            t.prefix_lookups += c.prefix_lookups;
            t.prefix_us += c.prefix_us;
            t.entries += c.entries;
            t.segments += c.segments;
            t.footer_cap_bytes = t.footer_cap_bytes.max(c.footer_cap_bytes);
            t.footer_peak_bytes = t.footer_peak_bytes.max(c.footer_peak_bytes);
            t.footers_us += c.footers_us;
            t.resolve_us += c.resolve_us;
            t.confirm_us += c.confirm_us;
            t.drain_passes += c.drain_passes;
            t.confirm_records += c.confirm_records;
            if c.max_unit_us > t.max_unit_us {
                t.max_unit_us = c.max_unit_us;
                t.max_unit_stage = c.max_unit_stage;
            }
            t.buffer_peak_bytes = t.buffer_peak_bytes.max(c.buffer_peak_bytes);
            self.mark_stats.last = *c;
            self.mark_stats.marks += 1;
            tracing::info!(
                units = c.units,
                segments = c.segments,
                entries = c.entries,
                unit_ms = c.unit_us / 1000,
                nodes_ms = c.nodes_us / 1000,
                leaves_ms = c.leaves_us / 1000,
                finish_ms = c.finish_us / 1000,
                hold_ms = c.hold_us / 1000,
                footers_ms = c.footers_us / 1000,
                resolve_ms = c.resolve_us / 1000,
                confirm_ms = c.confirm_us / 1000,
                drain_passes = c.drain_passes,
                confirm_records = c.confirm_records,
                max_unit_ms = c.max_unit_us / 1000,
                max_unit_stage = c.max_unit_stage,
                buffer_peak_mib = c.buffer_peak_bytes >> 20,
                footer_loads = c.footer_loads,
                footer_hits = c.footer_hits,
                footer_load_ms = c.footer_load_us / 1000,
                footer_cap_mib = c.footer_cap_bytes >> 20,
                footer_peak_mib = c.footer_peak_bytes >> 20,
                index_gets = c.index_gets,
                index_get_ms = c.index_get_us / 1000,
                index_batches = c.index_batches,
                index_ids = c.index_ids,
                index_blocks = c.index_blocks,
                index_mib = c.index_bytes >> 20,
                index_mismatch = c.index_mismatch,
                prefix_lookups = c.prefix_lookups,
                prefix_ms = c.prefix_us / 1000,
                "gc mark cost"
            );
        }
        if l.hold_ran {
            self.reclaim.hold_marks += 1;
            self.reclaim.hold_footers += l.hold_footers;
            self.reclaim.hold_footer_errors += l.hold_failed;
        }
        self.stats.live_bytes = l.total_live();
        self.stats.dead_bytes = l
            .segments
            .iter()
            .map(|s| s.size_bytes.saturating_sub(l.live_bytes(s.seg)))
            .sum();
        if self.kind != PassKind::Recheck {
            self.last_pins = Some(l.pinned.clone());
        }
    }

    /// Adds `todo` to the list (grace not started: the flags come next) and
    /// stores it.
    fn list_condemned(&mut self, view: &GcView<'_>, todo: &[(ObjectRef, u64)]) -> Result<()> {
        if todo.is_empty() {
            return Ok(());
        }
        let wall = view.clock.now();
        for &(obj, bytes) in todo {
            self.list.entries.insert(
                obj,
                CondemnedEntry {
                    condemned_at: wall,
                    bytes,
                },
            );
            self.grace.insert(obj, Duration::MAX);
            if let Some(st) = &mut self.remote {
                // Listed by this tenure and never possibly sent: the only
                // kind of entry an un-condemn drops without a HEAD (M4).
                if !st.ambiguous.contains_key(&obj)
                    && !st.settled_at.contains_key(&obj)
                    && !st.repaired_keys.contains(&obj)
                    && !st.asked.contains(&obj)
                {
                    st.fresh.insert(obj);
                }
            }
        }
        self.store_list(view)?;
        point!(self.points, "gc.condemn.after_list_write");
        if self.remote.is_some() {
            point!(self.points, "gc.remote.after_condemn");
        }
        Ok(())
    }

    /// Everything in `todo` is flagged: the graces start now. Returns when the
    /// latest grace of the list ends.
    fn start_graces(&mut self, view: &GcView<'_>, todo: &[(ObjectRef, u64)]) -> Duration {
        let now = view.clock.monotonic();
        for &(obj, bytes) in todo {
            self.grace.insert(obj, now);
            self.evidence(view, Action::Condemn, obj, bytes, "unreferenced");
            if let Some(ctx) = &mut self.ctx {
                if matches!(obj, ObjectRef::Segment(_)) {
                    ctx.summary.segments_condemned += 1;
                }
            }
        }
        let latest = self
            .grace
            .values()
            .copied()
            .filter(|&t| t != Duration::MAX)
            .max()
            .unwrap_or(now);
        latest.saturating_add(self.remote_grace(view).unwrap_or(view.params.grace))
    }

    /// The verdict for one listed object against the pass's recheck mark: a
    /// grace of `grace` must have ended before that mark started.
    fn recheck_verdict(
        &mut self,
        view: &GcView<'_>,
        obj: ObjectRef,
        grace: Duration,
    ) -> Result<Verdict> {
        self.facts(view)?;
        self.used_grace = grace;
        let (Some(f), Some(l)) = (
            self.facts.as_ref(),
            self.ctx.as_ref().and_then(|c| c.liveness.as_ref()),
        ) else {
            return Err(Error::invalid("recheck without a mark"));
        };
        #[cfg(test)]
        let onset = if PGRACE_MUTANT.with(std::cell::Cell::get) == PgraceMutant::OnsetClock
            && matches!(obj, ObjectRef::Segment(_))
        {
            self.seg_onset
        } else {
            Duration::ZERO
        };
        #[cfg(not(test))]
        let onset = Duration::ZERO;
        #[cfg(test)]
        let started = if PGRACE_MUTANT.with(std::cell::Cell::get) == PgraceMutant::GraceAgainstNow {
            view.clock.monotonic()
        } else {
            l.started
        };
        #[cfg(not(test))]
        let started = l.started;
        let elapsed = self
            .grace
            .get(&obj)
            .is_some_and(|&t| t != Duration::MAX && t.max(onset).saturating_add(grace) <= started);
        if !elapsed {
            return Ok(Verdict::Defer("grace not over", Deferral::Grace));
        }
        Ok(Judge {
            f,
            l,
            outputs: &self.outputs,
            commits: self.remote.as_ref().map(|r| &r.commit_verdicts),
            add_now: view.pins.add_generation(),
        }
        .verdict(obj))
    }

    /// Applies one verdict; returns the bytes freed.
    fn apply_verdict(&mut self, view: &GcView<'_>, obj: ObjectRef, v: Verdict) -> Result<u64> {
        if let ObjectRef::Segment(s) = obj {
            // Each verdict replaces the last one; a deferral for a FULL sets
            // it again below.
            self.held_for_full.remove(&s);
        }
        if matches!(obj, ObjectRef::Segment(_))
            && match &v {
                Verdict::Delete => true,
                Verdict::Defer(why, _) => {
                    asks_for_cut(why)
                        || is_orphan_deferral(why)
                        || *why == NOT_DURABLE_NO_CUT
                        || *why == HELD_BY_ADD
                }
                _ => false,
            }
        {
            self.reclaim.segment_delete_verdicts += 1;
        }
        match v {
            Verdict::Gone => self.remote_gone_or_forget(view, obj, false),
            Verdict::GoneUsed => self.remote_gone_or_forget(view, obj, true),
            Verdict::Defer(why, kind) => {
                self.remote_cancel_for_verdict(obj);
                if is_orphan_deferral(why) {
                    self.reclaim.orphan_deferrals += 1;
                }
                if asks_for_cut(why) && self.cut_asked_at != Some(view.tip.commit_seq) {
                    self.cut_wanted = true;
                    self.cut_asked_at = Some(view.tip.commit_seq);
                    self.reclaim.cuts_requested += 1;
                }
                if let (ObjectRef::Segment(s), Deferral::ForFull) = (obj, kind) {
                    self.held_for_full.insert(s);
                }
                self.defer(view, obj, why, kind);
                Ok(0)
            }
            Verdict::Uncondemn(keep) => {
                if !self.remote_may_uncondemn(view, obj, keep)? {
                    return Ok(0);
                }
                self.remote_count_marked(obj);
                if self.short_wait(view, obj).is_some() {
                    self.reclaim.pgrace_uncondemned += 1;
                }
                // The flag and the list change together at the end of the
                // step (`flush_index`): the flag first, then the list, so a
                // crash in between re-flags a segment the next recheck
                // un-condemns again, never deletes it.
                if let ObjectRef::Segment(s) = obj {
                    self.uncondemned.push(s);
                    if self.proposed.remove(&s).is_some() {
                        // A wrong proposal (a chunk id in the segment is live
                        // elsewhere than the entries hint, or a root the
                        // table did not see): it cost a list write and a
                        // grace, nothing else.
                        self.reclaim.proposal_uncondemned += 1;
                        tracing::info!(
                            seg = s.raw(),
                            reason = keep.reason(),
                            "gc: a proposed segment was un-condemned by the recheck"
                        );
                    }
                }
                if let ObjectRef::Segment(s) = obj {
                    self.held_for_full.remove(&s);
                }
                self.list.entries.remove(&obj);
                self.grace.remove(&obj);
                self.list_dirty = true;
                if self.uncondemned.len() >= RETIRE_BATCH {
                    self.flush_index(view)?;
                }
                self.evidence(view, Action::Uncondemn, obj, 0, keep.reason());
                Ok(0)
            }
            Verdict::Delete if self.remote.is_some() => self.remote_admit(view, obj),
            Verdict::Delete => self.delete(view, obj),
        }
    }

    /// Queues the index follow-up of a deleted segment; a full batch is
    /// flushed at once so the window of unlinked-but-unrecorded segments
    /// stays bounded.
    fn retire(&mut self, view: &GcView<'_>, seg: SegId) -> Result<()> {
        self.retired.push(seg);
        if self.retired.len() >= RETIRE_BATCH {
            self.flush_index(view)?;
        }
        Ok(())
    }

    /// The queued index work, in one durable update each: the follow-up of
    /// every segment deleted since the last call (entries dropped and flags
    /// cleared together), then the flags of the segments un-condemned, then
    /// the list when an un-condemn changed it. On an error what was not done
    /// stays queued.
    fn flush_index(&mut self, view: &GcView<'_>) -> Result<()> {
        if !self.retired.is_empty() {
            view.index.retire_segments(&self.retired)?;
            self.retired.clear();
        }
        if !self.uncondemned.is_empty() {
            view.index.unmark_condemned_all(&self.uncondemned)?;
            self.uncondemned.clear();
        }
        if self.list_dirty {
            self.store_list(view)?;
        }
        Ok(())
    }

    /// Removes a listed object that no longer exists. A segment's index
    /// entries are dropped before its flag is cleared, and an error leaves
    /// both for the next pass. Bytes of an earlier failed delete call are
    /// released now.
    fn forget(&mut self, view: &GcView<'_>, obj: ObjectRef) -> Result<u64> {
        if let ObjectRef::Segment(s) = obj {
            self.retire(view, s)?;
            self.proposed.remove(&s);
        }
        if let ObjectRef::Segment(s) = obj {
            self.held_for_full.remove(&s);
        }
        self.list.entries.remove(&obj);
        self.grace.remove(&obj);
        let freed = self.uncertain.remove(&obj).unwrap_or(0);
        if freed > 0 {
            view.space.release(space_kind(obj), freed);
            self.count_delete(obj, freed);
        }
        self.evidence(view, Action::Delete, obj, freed, "already gone");
        Ok(freed)
    }

    /// Records how long `obj` waited after its grace ended until its delete:
    /// from the end of the grace the verdict used, but not before the grace
    /// last changed (a shrunk grace makes the backlog deletable at once; that
    /// wait is not recheck lag).
    fn note_lag(&mut self, view: &GcView<'_>, obj: ObjectRef) {
        let Some(&start) = self.grace.get(&obj).filter(|&&t| t != Duration::MAX) else {
            return;
        };
        let from = start
            .saturating_add(self.used_grace)
            .max(self.grace_changed);
        let lag = view.clock.monotonic().saturating_sub(from);
        let ms = u64::try_from(lag.as_millis()).unwrap_or(u64::MAX);
        let r = &mut self.reclaim;
        r.recheck_lag_ms_sum = r.recheck_lag_ms_sum.saturating_add(ms);
        r.recheck_lag_ms_max = r.recheck_lag_ms_max.max(ms);
        r.recheck_lag_count += 1;
        if self.kind == PassKind::Recheck {
            r.fast_lag_ms_sum = r.fast_lag_ms_sum.saturating_add(ms);
            r.fast_lag_ms_max = r.fast_lag_ms_max.max(ms);
            r.fast_lag_count += 1;
        }
        let p = &mut self.pass_lag;
        p.0 = p.0.saturating_add(ms);
        p.1 = p.1.max(ms);
        p.2 += 1;
    }

    /// The lag of a delete in milliseconds, as [`Gc::note_lag`] measures it
    /// (for the per-event line of a proposed segment).
    fn delete_lag_ms(&self, view: &GcView<'_>, obj: ObjectRef) -> u64 {
        let Some(&start) = self.grace.get(&obj).filter(|&&t| t != Duration::MAX) else {
            return 0;
        };
        let from = start
            .saturating_add(self.used_grace)
            .max(self.grace_changed);
        u64::try_from(view.clock.monotonic().saturating_sub(from).as_millis()).unwrap_or(u64::MAX)
    }

    /// Notes when `params.grace` changed (the lag figures start there).
    fn note_grace(&mut self, view: &GcView<'_>) {
        let seg = self.segment_grace(view);
        if self.seen_grace != Some(view.params.grace) || self.seen_seg_grace != Some(seg) {
            if let (Some(old), Some(old_seg)) = (self.seen_grace, self.seen_seg_grace) {
                self.grace_changed = view.clock.monotonic();
                let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
                // Not coalesced: the pressure onset the gate's timings read
                // from comes with the grace the engine switches to.
                tracing::info!(
                    from_ms = ms(old),
                    to_ms = ms(view.params.grace),
                    segment_from_ms = ms(old_seg),
                    segment_to_ms = ms(seg),
                    "gc: the grace in force changed"
                );
            }
            #[cfg(test)]
            if seg < view.params.grace
                && self
                    .seen_seg_grace
                    .is_none_or(|old| old >= view.params.grace)
            {
                self.seg_onset = view.clock.monotonic();
            }
            self.seen_grace = Some(view.params.grace);
            self.seen_seg_grace = Some(seg);
        }
    }

    /// For a segment whose flag is younger than the grace floor at the start
    /// of the mark that judges it (so only the short grace under pressure let
    /// it be judged): that age. The `pgrace_*` figures count these.
    fn short_wait(&self, view: &GcView<'_>, obj: ObjectRef) -> Option<Duration> {
        if !matches!(obj, ObjectRef::Segment(_)) {
            return None;
        }
        let flagged = self
            .grace
            .get(&obj)
            .copied()
            .filter(|&t| t != Duration::MAX)?;
        let started = self
            .ctx
            .as_ref()
            .and_then(|c| c.liveness.as_ref())
            .map(|l| l.started)?;
        let wait = started.saturating_sub(flagged);
        (wait < config::grace_floor(&view.params)).then_some(wait)
    }

    fn count_delete(&mut self, obj: ObjectRef, freed: u64) {
        self.stats.bytes_freed += freed;
        if let Some(ctx) = &mut self.ctx {
            let s = &mut ctx.summary;
            s.bytes_freed += freed;
            match obj {
                ObjectRef::Segment(_) => s.segments_deleted += 1,
                ObjectRef::Pack(_) => s.packs_deleted += 1,
                ObjectRef::Run(_) => s.runs_deleted += 1,
                ObjectRef::Commit(_) => s.commits_deleted += 1,
            }
        }
    }

    /// Deletes one object (unlink, directory fsync inside the store) and
    /// releases its bytes, then the index follow-up for a segment. A failed
    /// call leaves the object in `uncertain` with its listed size.
    fn delete(&mut self, view: &GcView<'_>, obj: ObjectRef) -> Result<u64> {
        let listed = self
            .ctx
            .as_ref()
            .and_then(|c| c.liveness.as_ref())
            .and_then(|l| object_bytes(l, obj))
            .unwrap_or(0);
        let run = match obj {
            ObjectRef::Run(r) => self
                .ctx
                .as_ref()
                .and_then(|c| c.liveness.as_ref())
                .and_then(|l| l.run(r)),
            _ => None,
        };
        // A delete this process makes: a mark that judged this segment live
        // would have un-condemned it (the oracle's check for a wrongly deleted
        // live extent that another copy hides from the reads).
        #[cfg(test)]
        if let (ObjectRef::Segment(s), Some(l)) =
            (obj, self.ctx.as_ref().and_then(|c| c.liveness.as_ref()))
        {
            assert!(
                l.live_bytes(s) == 0,
                "gc: the delete of segment {s:?}, which the pass's mark found live"
            );
        }
        let short = self.short_wait(view, obj);
        if matches!(obj, ObjectRef::Commit(_)) {
            point!(self.points, "gc.commit_delete.before_unlink");
        } else {
            point!(self.points, "gc.delete.before_unlink");
        }
        self.uncertain.insert(obj, listed);
        let res = match obj {
            ObjectRef::Segment(s) => view.segments.delete(s),
            ObjectRef::Pack(p) => view.packs.delete_pack(p),
            ObjectRef::Run(_) => match run {
                Some(run) => view.index.delete_run(run),
                None => Ok(0),
            },
            ObjectRef::Commit(c) => view.commits.delete(c, view.tip.chain_floor),
        };
        let n = match res {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Refused => {
                // Nothing changed (the commit store's own floor check).
                self.uncertain.remove(&obj);
                self.defer(view, obj, "refused by the store", Deferral::Retry);
                return Ok(0);
            }
            Err(e) => return Err(e),
        };
        self.uncertain.remove(&obj);
        if n > 0 {
            view.space.release(space_kind(obj), n);
        }
        if let Some(wait) = short {
            let ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
            let r = &mut self.reclaim;
            r.pgrace_min_wait_ms = if r.pgrace_deletes == 0 {
                ms
            } else {
                r.pgrace_min_wait_ms.min(ms)
            };
            r.pgrace_deletes += 1;
            r.pgrace_bytes = r.pgrace_bytes.saturating_add(n);
        }
        self.note_lag(view, obj);
        if !matches!(obj, ObjectRef::Commit(_)) {
            point!(self.points, "gc.delete.after_unlink");
        }
        if let ObjectRef::Segment(s) = obj {
            // The flag stays until the entries are gone (B1): both follow in
            // one update when the phase ends.
            self.retire(view, s)?;
            if self.proposed.remove(&s).is_some() {
                tracing::info!(
                    seg = s.raw(),
                    bytes = n,
                    lag_ms = self.delete_lag_ms(view, obj),
                    "gc: a proposed segment was deleted"
                );
                self.reclaim.proposal_deleted += 1;
                self.reclaim.proposal_deleted_bytes =
                    self.reclaim.proposal_deleted_bytes.saturating_add(n);
            }
        }
        if !matches!(obj, ObjectRef::Commit(_)) {
            point!(self.points, "gc.delete.after_dirsync");
        }
        if let ObjectRef::Segment(s) = obj {
            self.held_for_full.remove(&s);
        }
        self.list.entries.remove(&obj);
        self.grace.remove(&obj);
        self.evidence(
            view,
            Action::Delete,
            obj,
            n,
            "unreferenced after grace and recheck",
        );
        self.count_delete(obj, n);
        Ok(n)
    }

    /// The candidates one compaction takes: ranked, within `budget` live
    /// bytes and, with `headroom_capped`, within the headroom cap of
    /// [`compact::headroom_cap`]. The urgent pass (`urgent_inner`) is not
    /// capped: it runs only when a write or a commit is already stuck for
    /// space, its output comes from the reserved region by design, and a store
    /// at its limit whose garbage is in partly-live segments can free space
    /// in no other way.
    fn compaction_sources(
        &self,
        view: &GcView<'_>,
        l: &Liveness,
        budget: u64,
        headroom_capped: bool,
    ) -> Vec<compact::Candidate> {
        // No compaction without an id prefix, nor at a rate of 0 (it would
        // read one step's bytes and wait for ever; M17.B stack review M-1).
        if config::compaction_refused(&view.params) || view.params.rate_bytes_per_s == 0 {
            return Vec::new();
        }
        let young = compact::tip_segments(view);
        // The urgent pass is the call with no headroom cap. With a half it
        // compacts only what it can read at once: not a source that is only
        // in the bucket, whose ranged fetch is not waited for there (design
        // 10; the regular pass fetches it, a step at a time).
        let urgent_remote = !headroom_capped && self.remote.is_some();
        let exclude = |s: SegId| {
            young.contains(&s)
                || self.outputs.contains(&s)
                || self.bad_sources.contains(&s)
                || self.list.entries.contains_key(&ObjectRef::Segment(s))
                || (urgent_remote
                    && self
                        .remote
                        .as_ref()
                        .is_some_and(|st| !st.local.contains(&s)))
        };
        let cands = compact::candidates(
            l,
            view.params.live_threshold,
            view.tip.high_water_mark,
            &exclude,
        );
        let seg = l.segments.iter().map(|s| s.size_bytes).max().unwrap_or(0);
        let mut hard = u64::MAX;
        let snap = view.space.snapshot();
        // A gate that knows no limit (the offline dry run) caps nothing.
        #[cfg(test)]
        let capped = headroom_capped && snap.limit != 0 && !self.cfg.compact_headroom_cap_off;
        #[cfg(not(test))]
        let capped = headroom_capped && snap.limit != 0;
        if capped {
            let headroom = snap.limit.saturating_sub(snap.used());
            let mark = self.last_mark.max(self.prof.mark_view);
            match compact::headroom_cap(
                headroom,
                seg,
                snap.throttle.ingest_rate,
                mark,
                snap.throttle.soft,
            ) {
                Some(cap) => hard = cap,
                None => {
                    // A store whose writes are parked or latched full has
                    // nothing left to protect: only compaction can free what
                    // partly-live segments hold (B2 review M1, liveness).
                    // It is bounded by what is free in the reserved region,
                    // as the urgent pass's output is.
                    let stuck = snap.full
                        || snap.throttle.space_waiters > 0
                        || matches!(
                            snap.throttle.state,
                            ThrottleState::Stop | ThrottleState::Full
                        );
                    let region = snap
                        .limit
                        .saturating_add(snap.headroom_total)
                        .saturating_sub(snap.used())
                        .saturating_sub(seg);
                    if !stuck || region < seg {
                        tracing::info!(
                            headroom,
                            segment = seg,
                            stuck,
                            candidates = cands.len(),
                            "gc: compaction skipped, the headroom is under one segment beyond the reserve"
                        );
                        return Vec::new();
                    }
                    tracing::info!(
                        headroom,
                        region,
                        candidates = cands.len(),
                        "gc: compaction of a stopped store, from the reserved region"
                    );
                    hard = region;
                }
            }
            if hard < budget && !cands.is_empty() {
                tracing::info!(
                    headroom,
                    cap = hard,
                    budget,
                    "gc: compaction limited by the headroom"
                );
            }
        }
        compact::pick(&cands, budget.min(hard), hard)
    }

    /// The sources of a compaction that are only in the bucket (design 10):
    /// those with no local file at the last mark. `None` without a half or
    /// without such a source.
    fn remote_sources(
        &self,
        view: &GcView<'_>,
        sources: &[compact::Candidate],
    ) -> Option<RemoteSources> {
        let st = self.remote.as_ref()?;
        let segs: BTreeSet<SegId> = sources
            .iter()
            .map(|c| c.seg)
            .filter(|s| !st.local.contains(s))
            .collect();
        if segs.is_empty() {
            return None;
        }
        let get_rate = st.half.config().remote_get_rate();
        let rate = get_rate.resolve(view.params.rate_bytes_per_s);
        Some(RemoteSources {
            get_rate,
            segs,
            fetcher: crate::remote::source::Fetcher::new(
                st.half.source_reads(),
                rate,
                view.clock.monotonic(),
                u64::from(view.extents.mode().extent_ovh()),
            ),
            verify_id: st.half.verify_source_ids(),
        })
    }

    /// Moves the compactor's skipped sources into `bad_sources`, and reports a
    /// remote source skipped for this pass.
    fn note_bad(&mut self, view: &GcView<'_>, c: &mut Compactor) {
        for seg in std::mem::take(&mut c.skipped) {
            self.evidence(
                view,
                Action::Skip,
                ObjectRef::Segment(seg),
                0,
                "remote source not read; skipped for this pass",
            );
        }
        for seg in std::mem::take(&mut c.bad) {
            if self.bad_sources.insert(seg) {
                self.evidence(
                    view,
                    Action::Skip,
                    ObjectRef::Segment(seg),
                    0,
                    "an extent does not open",
                );
            }
        }
    }

    /// One compaction unit. An error ends compaction (the pass still writes
    /// its evidence and finishes); it never fails the step.
    fn compact_unit(
        &mut self,
        view: &GcView<'_>,
        budget: &GcBudget,
        c: Option<Box<Compactor>>,
        step_bytes: &mut u64,
    ) -> Flow {
        let mut c = match c {
            Some(c) => c,
            None => {
                let sources = match self.ctx.as_ref().and_then(|x| x.liveness.as_ref()) {
                    Some(l) => {
                        let s = self.compaction_sources(view, l, self.cfg.compact_per_pass, true);
                        let remote = self.remote_sources(view, &s);
                        (!s.is_empty()).then(|| {
                            let c = Compactor::new(
                                s,
                                view.clock.monotonic(),
                                COMPACT_QUEUE,
                                CacheBytes::new(self.cfg.footer_cache_bytes),
                            );
                            match remote {
                                Some(r) => c.with_remote(r),
                                None => c,
                            }
                        })
                    }
                    None => None,
                };
                match sources {
                    Some(c) => Box::new(c),
                    None => {
                        self.phase = Phase::Finishing;
                        return Flow::Continue;
                    }
                }
            }
        };
        if c.is_done() {
            self.compaction_done(view, &c);
            self.phase = Phase::Finishing;
            return Flow::Continue;
        }
        // Rate cap: bytes read so far may not run ahead of `gc_rate` by more
        // than one step's worth; a step moves at most `max_bytes`.
        let (window, over) = compact::rate_cap(
            c.window,
            view.params.rate_bytes_per_s,
            view.clock.monotonic(),
            c.started,
            c.bytes_read,
            budget.max_bytes,
        );
        c.window = Some(window);
        if over || *step_bytes >= budget.max_bytes {
            self.phase = Phase::Compacting(Some(c));
            return Flow::Yield;
        }
        let before = c.bytes_read;
        let res = {
            let Gc {
                ctx,
                points,
                outbox,
                outputs,
                ..
            } = self;
            match ctx.as_ref().and_then(|x| x.liveness.as_ref()) {
                Some(l) => c.unit(view, l, points, outbox, outputs),
                None => Err(Error::invalid("compaction without a mark")),
            }
        };
        *step_bytes += c.bytes_read - before;
        self.note_bad(view, &mut c);
        if c.waiting() {
            // A fetch or its rate is pending: nothing was done, the pass
            // yields and the next step looks again (RC10).
            self.phase = Phase::Compacting(Some(c));
            return Flow::Yield;
        }
        match res {
            Ok(Some((seg, bytes))) => {
                self.evidence(
                    view,
                    Action::Output,
                    ObjectRef::Segment(seg),
                    bytes,
                    "compaction output",
                );
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, "gc compaction stopped for this pass");
                c.abandon(view);
                self.compaction_done(view, &c);
                self.phase = Phase::Finishing;
                return Flow::Continue;
            }
        }
        self.phase = Phase::Compacting(Some(c));
        Flow::Continue
    }

    fn compaction_done(&mut self, view: &GcView<'_>, c: &Compactor) {
        // Only the sources this compaction finished are recorded (S3): one
        // that was skipped or did not open moved nothing.
        let finished = c.finished();
        for src in &finished {
            self.evidence(
                view,
                Action::Compact,
                ObjectRef::Segment(src.seg),
                src.live,
                "live fraction below the threshold",
            );
        }
        self.stats.segments_compacted += finished.len() as u64;
        self.last_compacted.clone_from(&finished);
        self.stats.compaction_read += c.bytes_read;
        self.stats.compaction_written += c.bytes_written;
        if let Some(st) = &mut self.remote {
            st.source_bytes_fetched = st.source_bytes_fetched.saturating_add(c.fetched());
            st.sources_skipped = st.sources_skipped.saturating_add(c.skipped_remote);
            st.source_answer_faults = st.source_answer_faults.saturating_add(c.answer_faults);
        }
        if let Some(ctx) = &mut self.ctx {
            ctx.summary.segments_compacted += finished.len() as u64;
            ctx.summary.bytes_moved += finished.iter().map(|x| x.live).sum::<u64>();
        }
    }

    fn add_totals(&mut self, p: &GcPassSummary) {
        let t = &mut self.totals;
        t.pass += u64::from(p.pass != 0);
        t.segments_condemned += p.segments_condemned;
        t.segments_deleted += p.segments_deleted;
        t.packs_deleted += p.packs_deleted;
        t.runs_deleted += p.runs_deleted;
        t.commits_deleted += p.commits_deleted;
        t.segments_compacted += p.segments_compacted;
        t.bytes_freed += p.bytes_freed;
        t.bytes_moved += p.bytes_moved;
    }

    /// Writes the evidence object (when the pass did anything) and closes the
    /// pass.
    fn finish_pass(&mut self, view: &GcView<'_>) -> Result<()> {
        let mut ctx = self.ctx.take().unwrap_or_default();
        let written = self.write_evidence(view, &ctx);
        let pass = match written {
            Ok(p) => p,
            Err(e) => {
                // Keep the lines for `abort_pass` to retry.
                self.ctx = Some(ctx);
                return Err(e);
            }
        };
        if pass != 0 {
            point!(self.points, "gc.evidence.after_put");
            if self.remote.is_some() {
                point!(self.points, "gc.remote.after_evidence_put");
            }
        }
        // Nothing is queued when a pass ends: the delete phase (or the urgent
        // pass) flushed, and a recheck-only pass ends right after its deletes.
        debug_assert!(
            self.retired.is_empty() && self.uncondemned.is_empty() && !self.list_dirty,
            "index work is still queued at the end of a pass"
        );
        let now = view.clock.monotonic();
        ctx.summary.pass = pass;
        if self.kind == PassKind::Recheck {
            // The regular triggers (a new tip, changes, the pins, the full
            // end) are left to the regular pass; only a busy pass hurries it.
            self.last_pass_busy |= reclaim_busy(&ctx.summary);
            let r = &mut self.reclaim;
            r.fast_passes += 1;
            r.fast_segments_deleted += ctx.summary.segments_deleted;
            r.fast_bytes_freed += ctx.summary.bytes_freed;
        } else {
            self.last_pass_changed = ctx.evidence.wants_retry();
            self.last_pass_busy = reclaim_busy(&ctx.summary);
            self.last_full_end = Some(now);
            self.reclaim.regular_passes += 1;
        }
        self.last_aborted = false;
        self.expedited = false;
        self.stats.passes += 1;
        self.add_totals(&ctx.summary);
        self.last_pass = Some(ctx.summary);
        self.last_finished_ms = Some(view.clock.now().0);
        self.last_end = Some(now);
        self.phase = Phase::Idle;
        Ok(())
    }

    fn take_progress(&mut self, freed: u64, done: bool) -> GcProgress {
        GcProgress {
            moved: std::mem::take(&mut self.outbox),
            freed,
            state: self.state(),
            done,
            cut_wanted: std::mem::take(&mut self.cut_wanted),
        }
    }

    fn run_units(&mut self, view: &GcView<'_>, budget: &GcBudget, freed: &mut u64) -> Result<bool> {
        let deadline = view.clock.monotonic().saturating_add(budget.max_duration);
        let mut step_bytes = 0u64;
        self.load(view)?;
        self.observe_named(view)?;
        self.note_grace(view);
        self.prof.step_counted = false;
        loop {
            match self.unit(view, budget, freed, &mut step_bytes)? {
                Flow::Continue => {}
                Flow::Yield => return self.end_step(view, false),
                Flow::PassDone => return Ok(true),
            }
            if view.clock.monotonic() >= deadline {
                return self.end_step(view, false);
            }
        }
    }

    /// Ends a step that leaves the pass in progress: nothing stays queued
    /// between steps (a clean close then leaves none). Not after a stop at a
    /// crash point (a killed process does no more). A finished pass has
    /// flushed already (the delete phase does), and an error ends the pass
    /// (`abort_pass` tries once more).
    fn end_step(&mut self, view: &GcView<'_>, done: bool) -> Result<bool> {
        if self.points.alive().is_ok() {
            self.flush_index(view)?;
        }
        Ok(done)
    }

    // ---------------------------------------------------------- proposals

    /// The work of [`Collector::propose_dead`]: filters the offer by the
    /// collector's own rules, then lists, flags and starts the grace of what
    /// is left, in that order, through the functions a pass uses
    /// (`list_condemned`, `flag_segments`). The condemn lines are carried to
    /// the next pass's evidence object.
    ///
    /// Safety: an offer is a hint. Nothing here deletes; the segment is
    /// listed and flagged like one a mark found dead, and only a later mark
    /// that began after its grace ended (`recheck_verdict`, unchanged) can
    /// delete it, whatever the offer was.
    fn propose_inner(&mut self, view: &GcView<'_>, dead: &[DeadSince]) -> Result<()> {
        self.precheck(view)?;
        let offered: BTreeMap<SegId, CommitSeq> = dead.iter().map(|d| (d.seg, d.since)).collect();
        self.reclaim.proposals_offered += offered.len() as u64;
        // A pin names a root the engine's table does not know: no proposal
        // is taken while one exists.
        // What the rules below read: not the whole of `Facts` (the rollback
        // floor and the index manifest are for deletes, and a proposal does
        // not delete).
        let (named, _) = self.retained_names(view)?;
        let (hwm, keep_floor) = (view.tip.high_water_mark, crate::mark::keep_floor(view));
        #[cfg(test)]
        let unfiltered = self.cfg.propose_unfiltered;
        #[cfg(not(test))]
        let unfiltered = false;
        if !unfiltered && !view.pins.roots()?.is_empty() {
            self.reclaim.proposal_rejected_pins += offered.len() as u64;
            return Ok(());
        }
        let room = (MAX_ENTRIES as usize)
            .saturating_sub(self.list.entries.len())
            .min(self.cfg.propose_max);
        let (mut early, mut kept, mut full) = (0u64, 0u64, 0u64);
        let mut todo: Vec<(ObjectRef, u64)> = Vec::new();
        let mut since: Vec<(SegId, CommitSeq)> = Vec::new();
        for (&seg, &k) in &offered {
            let obj = ObjectRef::Segment(seg);
            // Every root of a mark is a FULL at or above `keep_floor`: one
            // of them can still name a segment whose count reached zero in a
            // later cut only if `k` is above it.
            if k > keep_floor && !unfiltered {
                early += 1;
                continue;
            }
            // The mark's own keeps (`Judge::container_kept`): above the
            // high-water mark, named by a retained commit; and an unnamed
            // compaction output, an object already listed.
            if seg.raw() > hwm
                || named.contains(&seg.raw())
                || self.outputs.contains(&seg)
                || self.list.entries.contains_key(&obj)
            {
                kept += 1;
                continue;
            }
            // One lookup by id, after the cheap rejects: at most
            // `propose_max` per call, and no listing of the directory under
            // the coordinator mutex. A failed lookup fails the call.
            let Some(bytes) = view.segments.size(seg)? else {
                kept += 1;
                continue;
            };
            if todo.len() >= room {
                full += 1;
                continue;
            }
            todo.push((obj, bytes));
            since.push((seg, k));
        }
        let r = &mut self.reclaim;
        r.proposal_rejected_early += early;
        r.proposal_rejected_kept += kept;
        r.proposal_rejected_room += full;
        if todo.is_empty() {
            return Ok(());
        }
        point!(self.points, "gc.propose.before_list_write");
        self.list_condemned(view, &todo)?;
        // The state between the list and the flags, as a proposal's own
        // (`gc.condemn.after_list_write` is a mark's too).
        point!(self.points, "gc.propose.after_list_write");
        flag_segments(view, &todo)?;
        point!(self.points, "gc.propose.after_flags");
        let now = view.clock.monotonic();
        let wall = view.clock.now();
        let mut bytes_sum = 0u64;
        for &(obj, bytes) in &todo {
            self.grace.insert(obj, now);
            self.carried
                .add(wall, Action::Condemn, obj, bytes, "unreferenced");
            bytes_sum = bytes_sum.saturating_add(bytes);
        }
        self.proposed.extend(since);
        // Without `pipeline` nothing else starts a pass for a volume that
        // then idles: the next pass must look at the list.
        self.last_pass_changed = true;
        self.reclaim.proposal_condemned += todo.len() as u64;
        self.reclaim.proposal_condemned_bytes = self
            .reclaim
            .proposal_condemned_bytes
            .saturating_add(bytes_sum);
        Ok(())
    }

    // ------------------------------------------------------------ expedite

    /// Bytes of the listed objects whose grace ended before a mark that began
    /// at `started` (the ones its recheck can delete); from memory only.
    fn eligible_by(&self, view: &GcView<'_>, started: Duration) -> u64 {
        self.list
            .entries
            .iter()
            .filter(|(obj, _)| {
                self.grace.get(*obj).is_some_and(|&t| {
                    t != Duration::MAX && t.saturating_add(self.grace_of(view, **obj)) <= started
                })
            })
            .fold(0u64, |a, (obj, e)| {
                a.saturating_add(self.local_weight(*obj, e.bytes))
            })
    }

    /// What `expedite` does with the pass in progress (the table of
    /// `docs/reference/gc.md`, "The space ladder").
    fn expedite_plan(&self, view: &GcView<'_>, want: u64) -> ExpeditePlan {
        // A pass the ladder started is kept: re-deciding it at every call
        // would restart it for ever when `want` is out of reach.
        if self.expedited {
            return ExpeditePlan::Keep;
        }
        let whole = self.kind == PassKind::Whole;
        // A mark in progress is kept when what its recheck can delete covers
        // `want`; else a fresh mark (one mark) beats finishing this one and
        // then marking again (two). Before its first unit the mark has no
        // start: it is as good as fresh.
        let by_mark = |m: &Mark| match m.started() {
            None => ExpeditePlan::Keep,
            Some(st) if self.eligible_by(view, st) >= want => ExpeditePlan::Keep,
            Some(_) => ExpeditePlan::Restart,
        };
        match &self.phase {
            Phase::Idle => ExpeditePlan::Start,
            // The condemn mark of a whole pass is followed by a grace: it
            // frees nothing for up to the grace.
            Phase::Marking(_) | Phase::Condemning { .. } | Phase::Grace { .. } if whole => {
                ExpeditePlan::Restart
            }
            Phase::Marking(m) | Phase::Rechecking(m) => by_mark(m),
            Phase::Condemning { .. } | Phase::Deleting { .. } => ExpeditePlan::Keep,
            Phase::Grace { .. } => ExpeditePlan::Restart,
            // No delete is left in this pass.
            Phase::Compacting(_) | Phase::Finishing => ExpeditePlan::Leave,
        }
    }

    /// The units of an expedite call: as `run_units`, but it stops where the
    /// pass leaves its delete phase (compaction is the background steps' work,
    /// never the ladder's) and when the pass ends. Returns `true` then.
    fn expedite_run(
        &mut self,
        view: &GcView<'_>,
        budget: &GcBudget,
        freed: &mut u64,
    ) -> Result<bool> {
        let deadline = view.clock.monotonic().saturating_add(budget.max_duration);
        let mut step_bytes = 0u64;
        self.load(view)?;
        self.observe_named(view)?;
        self.note_grace(view);
        self.prof.step_counted = false;
        loop {
            match self.unit(view, budget, freed, &mut step_bytes)? {
                Flow::Continue => {}
                Flow::Yield => return self.end_step(view, false),
                Flow::PassDone => return Ok(true),
            }
            if matches!(self.phase, Phase::Compacting(_)) {
                return self.end_step(view, true);
            }
            if view.clock.monotonic() >= deadline {
                return self.end_step(view, false);
            }
        }
    }

    // ------------------------------------------------------------ urgent

    fn urgent_inner(&mut self, view: &GcView<'_>, want: u64, freed: &mut u64) -> Result<()> {
        self.prof = PassProfile {
            started: Some(std::time::Instant::now()),
            steps: 1,
            ..PassProfile::default()
        };
        self.kind = PassKind::Whole;
        self.pass_lag = (0, 0, 0);
        self.load(view)?;
        self.note_grace(view);
        self.observe_named(view)?;
        self.reconcile(view)?;
        self.ctx = Some(self.new_ctx());
        self.last_compacted.clear();
        let mut m = Mark::new(self.cfg, self.named_high, self.outputs.clone())
            .with_remote(self.remote_mark());
        let m0 = view.clock.monotonic();
        m.run(view)?;
        let t = m.take_init_tip();
        self.note_started(t);
        self.remote_capture();
        let mark_time = view.clock.monotonic().saturating_sub(m0);
        self.prof.mark_view = mark_time;
        point!(self.points, "gc.urgent.after_mark");
        let l = m.into_liveness();
        self.note_mark(&l);
        self.after_mark(&l);
        self.remote_mark_done(view, &l)?;
        self.last_mark_start = Some(l.started);
        self.last_full_mark_start = Some(l.started);
        self.last_mark_grace = self
            .remote_grace(view)
            .unwrap_or_else(|| config::grace_floor(&view.params));
        self.last_mark_seg_grace = self.urgent_segment_grace(view);
        let room = (MAX_ENTRIES as usize).saturating_sub(self.list.entries.len());
        self.facts(view)?;
        let todo = match &self.facts {
            Some(f) => Judge {
                f,
                l: &l,
                outputs: &self.outputs,
                commits: self.remote.as_ref().map(|r| &r.commit_verdicts),
                add_now: view.pins.add_generation(),
            }
            .dead(&self.list, room),
            None => Vec::new(),
        };
        self.note_dead(&l, &todo);
        if let Some(ctx) = &mut self.ctx {
            ctx.liveness = Some(l);
        }
        // Old entries whose grace (the floor, or a segment's short grace)
        // ended before this mark began: this
        // mark is their recheck.
        for obj in self.list.entries.keys().copied().collect::<Vec<_>>() {
            let grace = self.urgent_grace_of(view, obj);
            let v = self.recheck_verdict(view, obj, grace)?;
            // Everything eligible goes, whatever `want` was: the mark has been
            // paid for (B2 S2: a mark of 50 s deleted 31 of 46 ready segments
            // and no pack, run or commit because `want` was met).
            *freed += self.apply_verdict(view, obj, v)?;
        }
        self.flush_index(view)?;
        // New dead objects start their grace now.
        if !todo.is_empty() {
            self.list_condemned(view, &todo)?;
            flag_segments(view, &todo)?;
            self.start_graces(view, &todo);
        }
        self.store_list(view)?;
        if *freed < want && !self.remote_cannot_free() {
            let sources = {
                let l = self
                    .ctx
                    .as_ref()
                    .and_then(|c| c.liveness.as_ref())
                    .ok_or(Error::invalid("urgent pass without a mark"))?;
                let s = self.compaction_sources(view, l, want - *freed, false);
                (!s.is_empty()).then(|| {
                    Compactor::new(
                        s,
                        view.clock.monotonic(),
                        COMPACT_QUEUE,
                        CacheBytes::new(self.cfg.footer_cache_bytes),
                    )
                })
            };
            if let Some(mut c) = sources {
                while !c.is_done() {
                    let r = {
                        let Gc {
                            ctx,
                            points,
                            outbox,
                            outputs,
                            ..
                        } = &mut *self;
                        match ctx.as_ref().and_then(|x| x.liveness.as_ref()) {
                            Some(l) => c.unit(view, l, points, outbox, outputs),
                            None => Err(Error::invalid("compaction without a mark")),
                        }
                    };
                    self.note_bad(view, &mut c);
                    match r {
                        Ok(Some((seg, bytes))) => self.evidence(
                            view,
                            Action::Output,
                            ObjectRef::Segment(seg),
                            bytes,
                            "compaction output",
                        ),
                        Ok(None) => {}
                        Err(e) => {
                            self.points.alive()?;
                            tracing::warn!(error = %e, "gc urgent compaction stopped");
                            c.abandon(view);
                        }
                    }
                }
                self.compaction_done(view, &c);
            }
        }
        self.finish_pass(view)?;
        self.last_mark = mark_time;
        self.log_pass("urgent");
        Ok(())
    }
}

// ---------------------------------------------------------------- remote half

/// Why `admit` deferred: a fixed text per condition (evidence lines carry it).
fn condition_reason(c: gate::Condition) -> &'static str {
    use gate::Condition as C;
    match c {
        C::EpochToken => "remote delete: the own EPOCH is not confirmed",
        C::LeaseLive => "remote delete: the lease is not live",
        C::Condemned => "remote delete: not on the condemned list",
        C::RemoteGrace => "remote delete: the remote grace has not ended",
        C::Recheck => "remote delete: no recheck mark began after the grace and the token",
        C::AboveMark => "remote delete: above the high-water mark",
        C::IndexComplete => "remote delete: the index is not complete",
        C::CommitRule => "remote delete: the commit rule holds the commit",
        C::StaleHint => "remote delete: a root of the mark still hints into the segment",
        C::HintsUnknown => "remote delete: the hints into the segment are unknown",
    }
}

impl Gc {
    /// The grace of every object kind with a half (K1, R13): `max(gc_grace,
    /// gc_remote_grace)`, whatever the pressure.
    fn remote_grace(&self, view: &GcView<'_>) -> Option<Duration> {
        let st = self.remote.as_ref()?;
        Some(gate::grace_in_force(
            view.params.grace,
            st.half.config().remote_grace(),
            None,
            Tier::Remote,
        ))
    }

    /// What the next mark records for the half (K3, K4).
    fn remote_mark(&self) -> RemoteMark {
        match &self.remote {
            None => RemoteMark::default(),
            Some(st) => {
                st.listed_before.set(st.half.commits_listed());
                RemoteMark {
                    pin_names: true,
                    tip_hints_below: Some(st.half.token_epoch().0),
                }
            }
        }
    }

    /// Takes the window and the listing flag of the mark that just read its
    /// roots (S8, RC8): called in the step of the mark's first unit, with the
    /// mutex held, so no other reader of `roots()` ran in between.
    fn remote_capture(&mut self) {
        if let Some(st) = &mut self.remote {
            st.mark_window = st.half.window();
            st.mark_listed = st.listed_before.get() && st.half.commits_listed();
        }
    }

    /// Ledger bytes of a listed object (K6): a segment with no local file
    /// weighs 0; its bucket size is not a local byte.
    fn local_weight(&self, obj: ObjectRef, bytes: u64) -> u64 {
        match (&self.remote, obj) {
            (Some(st), ObjectRef::Segment(s)) if !st.local.contains(&s) => 0,
            _ => bytes,
        }
    }

    /// With a half, compaction only uses space until a delete can land: not
    /// while the lease is not live or the authority window is unknown (S6,
    /// design 10a). A window is known only after a confirmed authority tip,
    /// so a publisher that never confirmed one is this case. The two other
    /// causes 10a names have no fact to read here: a source with a live
    /// extent has no `deps` (the mark drops them), so "every source held by
    /// R8" is decided after the compaction, at the delete.
    fn remote_cannot_free(&self) -> bool {
        match &self.remote {
            None => false,
            Some(st) => {
                st.half.authority() != gate::Authority::Confirmed || st.mark_window.is_none()
            }
        }
    }

    /// An evidence line outside a pass goes to the lines carried to the next.
    fn remote_evidence(
        &mut self,
        view: &GcView<'_>,
        action: Action,
        obj: ObjectRef,
        bytes: u64,
        why: &'static str,
    ) {
        match &mut self.ctx {
            Some(ctx) => ctx.evidence.add(view.clock.now(), action, obj, bytes, why),
            None => self.carried.add(view.clock.now(), action, obj, bytes, why),
        }
    }

    /// After a complete mark: the local-file set (K6), the commit verdicts
    /// (C5 to C10) and the vouch of the tip's hints (K4, E-b). No bucket read
    /// runs here (M2): a commit kind not read yet is `Pending`, asked for on
    /// the half's own thread, and the commit waits.
    fn remote_mark_done(&mut self, view: &GcView<'_>, l: &Liveness) -> Result<()> {
        let Some(st) = &self.remote else {
            return Ok(());
        };
        let half = Arc::clone(&st.half);
        let (window, listed) = (st.mark_window, st.mark_listed);
        let now = view.clock.monotonic();
        let interval = self.cfg.pass_interval.max(self.min_gap());
        let local: BTreeSet<SegId> = view
            .segments
            .list_local()?
            .into_iter()
            .map(|s| s.seg)
            .collect();
        // The vouch: the whole set of this complete mark, only when it began
        // after the token was confirmed and the index scope is the token's.
        let start = half.mark_start(l.started);
        let scope = half.token_epoch();
        if start == MarkStart::AfterEpochConfirmed {
            if view.index.dedup_scope() == scope.0 {
                let v = Vouched::from_tip(scope, start, l.tip_hinted.iter().copied());
                let segs: Vec<SegId> = v.iter().collect();
                view.index.vouch_for_dedup(scope.0, &segs);
            } else {
                tracing::warn!(
                    scope = view.index.dedup_scope(),
                    token = scope.0,
                    "gc: the index scope is not the token's; no vouch"
                );
            }
        }
        // Commit verdicts.
        self.facts(view)?;
        let (keep_floor, floor, newest_config) = {
            let f = self
                .facts
                .as_ref()
                .ok_or(Error::invalid("gc facts missing"))?;
            (f.keep_floor, f.floor, f.newest_config)
        };
        let rollback = match floor {
            None => RollbackState::Unreadable,
            Some(None) => RollbackState::NoFloor,
            Some(Some(fl)) => RollbackState::Floor(fl.max_commit_seq),
        };
        let mut config_gone = false;
        let mut kinds_pending = false;
        let mut kinds_failed = false;
        let anchor_probe = match (newest_config, window) {
            (Some(nc), Some(w)) if nc <= w.authority_tip => match half.commit_kind(nc) {
                KindAnswer::Known(p) => Some((nc, p)),
                KindAnswer::Gone => {
                    config_gone = true;
                    None
                }
                // The anchor is read like any kind: another mark decides
                // once it is known (N12).
                KindAnswer::Pending => {
                    kinds_pending = true;
                    None
                }
                KindAnswer::Failed => {
                    kinds_failed = true;
                    None
                }
            },
            _ => None,
        };
        let anchor =
            ConfigAnchor::from_tip(newest_config, window.map(|w| w.authority_tip), anchor_probe);
        let rule = CommitRule::new(window.map(|w| w.floor), keep_floor, rollback, anchor);
        let mut verdicts = BTreeMap::new();
        let mut gone = BTreeSet::new();
        let mut undecodable = 0u64;
        // An incomplete `commits/` listing allows no commit delete (C10): no
        // verdicts at all, so every commit is kept for this mark.
        if listed {
            // After the first failed read no further kind is asked for: every
            // higher commit waits behind it anyway (`next_delete` holds on
            // any `Wait`).
            let mut stop = false;
            for c in &l.commits {
                let probe = if rule.needs_probe(c.seq) && !stop {
                    match half.commit_kind(c.seq) {
                        KindAnswer::Known(p) => Some(p),
                        // The bucket has no such commit: the local copy goes
                        // with no remote request (S6).
                        KindAnswer::Gone => {
                            gone.insert(c.seq);
                            Some(Probe::Kind(CommitKind::Full))
                        }
                        KindAnswer::Pending => {
                            kinds_pending = true;
                            None
                        }
                        KindAnswer::Failed => {
                            kinds_failed = true;
                            tracing::warn!(
                                seq = c.seq.0,
                                "gc: a commit's kind did not read; it and every higher commit wait"
                            );
                            stop = true;
                            None
                        }
                    }
                } else {
                    None
                };
                let v = rule.judge(c.seq, probe);
                if v == CommitVerdict::Keep(crate::remote::commits::CommitKeep::Control(
                    crate::remote::commits::ControlKind::Undecodable,
                )) {
                    undecodable += 1;
                }
                verdicts.insert(c.seq, v);
            }
        } else {
            tracing::warn!(
                "gc: the commits/ listing is incomplete; no commit is deleted in this pass"
            );
        }
        let passes = self.stats.passes;
        let Some(st) = &mut self.remote else {
            return Ok(());
        };
        if config_gone && !st.config_gone_logged {
            st.config_gone_logged = true;
            tracing::error!("gc: the bucket has no newest CONFIG commit; no commit is deleted until it is explained");
        }
        st.local = local;
        // One more pass after the last read: only a mark after the kinds are
        // known condemns the commits.
        // The extra pass is for a kind still being read, and for a read that
        // failed (it may work at the next interval). A thread that is gone
        // never answers: no pass is asked for it (S14).
        let thread_gone = st.half.kinds_closed();
        st.kinds_pending = kinds_pending || st.kinds_last_pending;
        st.kinds_last_pending = kinds_pending;
        // RC23 (N17): a read that fails again and again is retried at 1, 2,
        // 4 ... intervals, never more than `KIND_RETRY_CAP` apart; one log
        // line when it starts, a counter at every extension.
        st.kinds_failing = kinds_failed && !thread_gone;
        if st.kinds_failing {
            st.kinds_fail_streak = st.kinds_fail_streak.saturating_add(1);
            let step = st.kinds_fail_streak.saturating_sub(1).min(16);
            let pause = interval
                .saturating_mul(1u32.checked_shl(step).unwrap_or(u32::MAX))
                .min(KIND_RETRY_CAP);
            st.kinds_retry_at = now.checked_add(pause);
            if st.kinds_fail_streak == 1 {
                tracing::warn!(
                    pause_ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX),
                    "gc: a commit kind did not read; the extra pass is retried after a growing pause"
                );
            }
            st.kind_read_backoffs = st.kind_read_backoffs.saturating_add(1);
            st.publish_counts();
        } else if !kinds_failed && !kinds_pending {
            // Every kind is known: the streak is over. A mark that only asks
            // again (pending) keeps it.
            st.kinds_fail_streak = 0;
            st.kinds_retry_at = None;
        }
        st.bucket_gone = gone;
        st.commit_kept_undecodable = st.commit_kept_undecodable.saturating_add(undecodable);
        // Rows: a `Deleted`, `InFlight` or `Ambiguous` row stays; an
        // `Ambiguous` one goes back to `NotSent` at a later pass only.
        st.commit_rows.retain(|seq, i| {
            verdicts.contains_key(seq)
                || matches!(
                    i.state,
                    DeleteState::Deleted | DeleteState::InFlight | DeleteState::Ambiguous
                )
        });
        for (seq, v) in &verdicts {
            let ambiguous_before = st
                .ambiguous
                .get(&ObjectRef::Commit(*seq))
                .is_some_and(|&p| p < passes);
            let row = st.commit_rows.entry(*seq).or_insert(CommitItem {
                verdict: *v,
                state: DeleteState::NotSent,
            });
            row.verdict = *v;
            if row.state == DeleteState::Ambiguous && ambiguous_before {
                row.state = DeleteState::NotSent;
                st.ambiguous.remove(&ObjectRef::Commit(*seq));
            }
        }
        st.commit_verdicts = verdicts;
        Ok(())
    }

    /// Stage A: the extra conditions of rule 3 and the hand-over to the
    /// reaper. Deletes nothing (C14); the object stays on the list.
    fn remote_admit(&mut self, view: &GcView<'_>, obj: ObjectRef) -> Result<u64> {
        if self.remote.is_none() {
            return Err(Error::invalid("remote admit without a half"));
        }
        self.remote_record_tenure(view)?;
        if let Some(st) = &mut self.remote {
            if st.repairing.contains(&obj) && !st.asked.contains(&obj) {
                // Only waiting for the not-before time, or for a HEAD: nothing was
                // asked of the publisher, so no repair is pending and nothing
                // could put the object back over the DELETE. The admit goes on
                // (S1: without this a verdict that flips to Delete while the HEAD
                // is still pending would be deferred for the rest of the tenure).
                // A HEAD answer taken before this DELETE is never read after it:
                // the publisher binds an answer to the not-before time it was
                // asked under.
                st.repairing.remove(&obj);
                st.publish_counts();
            }
        }
        let Some(st) = &self.remote else {
            return Err(Error::invalid("remote admit without a half"));
        };
        if st.queued.contains_key(&obj) || st.finish_later.contains_key(&obj) {
            self.defer(view, obj, "remote delete: queued", Deferral::Retry);
            return Ok(0);
        }
        let half = Arc::clone(&st.half);
        if st.repairing.contains(&obj) {
            // A repair is pending (M2): a later mark that finds the object
            // unreferenced again cannot send a DELETE over it. Done, the
            // repair is over and the admit goes on (its repaired trust is
            // revoked when the key is handed to the reaper).
            let anchor = st
                .settled_at
                .get(&obj)
                .copied()
                .or(st.started)
                .unwrap_or_else(|| view.clock.monotonic());
            let not_before = anchor.saturating_add(half.repair_floor());
            let done = st.asked.contains(&obj)
                && half.repair(obj, st.repair_gen, not_before) == RepairAnswer::Done;
            if !done {
                self.defer(
                    view,
                    obj,
                    "remote delete: a repair is pending",
                    Deferral::Retry,
                );
                return Ok(0);
            }
            if let Some(st) = &mut self.remote {
                st.repairing.remove(&obj);
                st.publish_counts();
            }
        }
        let Some(st) = &self.remote else {
            return Ok(0);
        };
        let half = Arc::clone(&st.half);
        // Design 9, review 47 M3: the index dedups at the token's epoch, or no
        // object is sent.
        if view.index.dedup_scope() != half.token_epoch().0 {
            if let Some(st) = &mut self.remote {
                if !st.scope_logged {
                    st.scope_logged = true;
                    tracing::error!(
                        scope = view.index.dedup_scope(),
                        token = half.token_epoch().0,
                        "gc: the index dedup scope is not the token's epoch; no remote delete"
                    );
                }
            }
            self.defer(
                view,
                obj,
                "remote delete: the index dedup scope is not the token's",
                Deferral::Retry,
            );
            return Ok(0);
        }
        let (Some(f), Some(l)) = (
            self.facts.as_ref(),
            self.ctx.as_ref().and_then(|c| c.liveness.as_ref()),
        ) else {
            return Err(Error::invalid("remote admit without a mark"));
        };
        let mark = HighWaterMark::from(f.hwm);
        let rule = f.orphan.as_ref();
        let recheck = match half.mark_start(l.started) {
            MarkStart::AfterEpochConfirmed => Recheck::BeganAfterGraceEnd,
            MarkStart::Before => Recheck::None,
        };
        let bytes = object_bytes(l, obj).unwrap_or(0);
        let subject = match obj {
            ObjectRef::Segment(s) => Subject::Segment {
                above: above_mark(rule, mark, s),
                hints: if l.segment_size(s).is_none() {
                    Hints::Unknown
                } else if l.deps.get(&s).is_none_or(BTreeSet::is_empty) {
                    Hints::Free
                } else {
                    Hints::HintedByRoot
                },
            },
            ObjectRef::Pack(p) => Subject::Pack {
                above: above_mark(rule, mark, p),
            },
            ObjectRef::Run(r) => Subject::Run {
                above: above_mark(rule, mark, r),
            },
            ObjectRef::Commit(c) => {
                match next_delete(&st.commit_rows) {
                    Next::Queue(q) if q == c => {}
                    Next::Queue(_)
                    | Next::InFlight(_)
                    | Next::Ambiguous(_)
                    | Next::Hold(_)
                    | Next::OrderViolated(_)
                    | Next::Done => {
                        self.defer(view, obj, "remote delete: commit order", Deferral::Retry);
                        return Ok(0);
                    }
                }
                Subject::Commit(
                    st.commit_verdicts
                        .get(&c)
                        .copied()
                        .unwrap_or(CommitVerdict::Wait(Wait::KindUnread)),
                )
            }
        };
        let run = match obj {
            ObjectRef::Run(r) => l.run(r),
            _ => None,
        };
        let inputs = Inputs {
            authority: half.authority(),
            listing: if self.list.entries.contains_key(&obj) {
                Listing::Condemned
            } else {
                Listing::NotListed
            },
            // `recheck_verdict` returned Delete: the grace of this object
            // ended before the mark began.
            grace: GraceState::Done,
            recheck,
            index: view.index.mode(),
            subject,
        };
        // A commit the bucket does not have: every condition of rule 3 still
        // holds, but there is nothing to send (S6).
        if let ObjectRef::Commit(c) = obj {
            if st.bucket_gone.contains(&c) {
                return match gate::decide(&inputs) {
                    gate::Decision::Delete => self.remote_finish_kept(
                        view,
                        obj,
                        Queued {
                            run,
                            bytes,
                            cancel: CancelWhy::No,
                            fresh: false,
                            settled_at: None,
                        },
                    ),
                    gate::Decision::Defer(cond) => {
                        self.defer(view, obj, condition_reason(cond), Deferral::Retry);
                        Ok(0)
                    }
                };
            }
        }
        point!(self.points, "gc.remote.before_delete_batch");
        match half.admit(obj, &inputs) {
            Admit::Queued => {
                if let Some(st) = &mut self.remote {
                    let fresh = st.fresh.remove(&obj);
                    // Handing the key to the reaper revokes whatever the
                    // repair established for it: a later repair of this key
                    // is a new generation (M2).
                    let revoked = st.repaired_keys.remove(&obj) | st.asked.remove(&obj);
                    if revoked {
                        st.repair_gen = st.repair_gen.next();
                    }
                    st.queued.insert(
                        obj,
                        Queued {
                            run,
                            bytes,
                            cancel: CancelWhy::No,
                            fresh,
                            settled_at: None,
                        },
                    );
                    if let ObjectRef::Commit(c) = obj {
                        if let Some(row) = st.commit_rows.get_mut(&c) {
                            row.state = DeleteState::InFlight;
                        }
                    }
                }
                Ok(0)
            }
            Admit::Deferred(c) => {
                if c == gate::Condition::StaleHint {
                    if let Some(st) = &mut self.remote {
                        st.deferred_stale_hint = st.deferred_stale_hint.saturating_add(1);
                    }
                }
                if c.asks_for_cut() && self.cut_asked_at != Some(view.tip.commit_seq) {
                    self.cut_wanted = true;
                    self.cut_asked_at = Some(view.tip.commit_seq);
                    self.reclaim.cuts_requested += 1;
                    if let Some(st) = &mut self.remote {
                        st.r8_cuts = st.r8_cuts.saturating_add(1);
                    }
                }
                self.defer(view, obj, condition_reason(c), Deferral::Retry);
                Ok(0)
            }
            Admit::QueueFull => {
                self.defer(
                    view,
                    obj,
                    "remote delete: the reaper queue is full",
                    Deferral::Retry,
                );
                Ok(0)
            }
            Admit::Later => {
                self.defer(
                    view,
                    obj,
                    "remote delete: the reaper cannot take the key now",
                    Deferral::Retry,
                );
                Ok(0)
            }
            Admit::Closed => {
                if let Some(st) = &mut self.remote {
                    if !st.closed_logged {
                        st.closed_logged = true;
                        tracing::error!("gc: the reaper's worker is gone; no remote delete until the wiring builds a new one");
                    }
                }
                self.defer(
                    view,
                    obj,
                    "remote delete: the reaper is closed",
                    Deferral::Retry,
                );
                Ok(0)
            }
        }
    }

    /// A verdict that is not `Delete` binds a queued key (S5, design 5.1):
    /// its cancel flag is set. The answer is the key's result, drained later.
    fn remote_cancel_for_verdict(&mut self, obj: ObjectRef) {
        let Some(st) = &mut self.remote else {
            return;
        };
        if let Some(q) = st.queued.get_mut(&obj) {
            if q.cancel == CancelWhy::No {
                q.cancel = CancelWhy::Verdict;
            }
            st.half.cancel(obj);
        }
    }

    /// An un-condemn leaves the tier's delete mark of the object standing (a
    /// seeded or sent mark is never cancelled, and the cancel of a plain one
    /// is the reaper's): counted, so the degraded tenure shows. Nothing is
    /// cleared here: the DELETE of an earlier life may have landed.
    fn remote_count_marked(&mut self, obj: ObjectRef) {
        let Some(st) = &mut self.remote else {
            return;
        };
        if st.half.mark_stands(obj) {
            st.uncondemned_marked = st.uncondemned_marked.saturating_add(1);
            st.publish_counts();
            tracing::warn!(
                obj = ?obj,
                "gc: an un-condemned object keeps the tier's delete mark; it stays out of the cache and the evictor until a restart"
            );
        }
    }

    /// The persisted "condemned list was lost" marker (`state/gc/lost`).
    ///
    /// While it stands every entry goes through the HEAD of
    /// [`remote_may_uncondemn`](Self::remote_may_uncondemn), none drops on the
    /// allow-list. A marker that cannot be read is read as standing: the HEAD
    /// costs one request, a dropped entry may cost the last copy.
    fn remote_list_lost(&self, view: &GcView<'_>) -> bool {
        match view.state.list_lost() {
            Ok(lost) => lost,
            Err(e) => {
                tracing::warn!(error = %e, "gc: the lost-list marker cannot be read; read as standing");
                true
            }
        }
    }

    /// Records, once per tenure and before the first DELETE can be admitted,
    /// that this volume has had a backend tenure (`state/gc/tenure`): from
    /// then on an absent condemned list is a lost one. The list is written
    /// first, so the record never stands without a file the record's reader
    /// would miss; both are durable before the first object is handed to the
    /// reaper. An error stops the admit (fail closed: no DELETE without the
    /// record).
    fn remote_record_tenure(&mut self, view: &GcView<'_>) -> Result<()> {
        let Some(st) = &self.remote else {
            return Ok(());
        };
        if st.tenure_recorded {
            return Ok(());
        }
        if !view.state.backend_tenure()? {
            // An absent file is written (empty or not) so that the record has
            // a list to say was lost; a file that is there (or unusable: the
            // store's own rule writes the marker) is left to its own writer.
            if matches!(
                view.state.condemned_state()?,
                lunix_iface::store::CondemnedState::Absent
            ) {
                self.store_list(view)?;
            }
            view.state.mark_backend_tenure()?;
        }
        if let Some(st) = &mut self.remote {
            st.tenure_recorded = true;
        }
        Ok(())
    }

    /// An un-condemn of a segment or pack whose bucket copy may be gone.
    ///
    /// * A queued key gets its cancel flag and the un-condemn waits for the
    ///   key's result (M1); never decided from a cancel answer.
    /// * Only an entry listed by this tenure whose DELETE was never possibly
    ///   sent (the allow-list, `fresh`) leaves the list at once (M4).
    /// * Every other entry (a result of `Deleted`, `AlreadyGone` or
    ///   `Ambiguous`, a landed key whose local half was stopped, a seeded or
    ///   flag-rebuilt entry, any entry while the lost marker stands) stays
    ///   listed, with its index flag and the tier's mark, until a HEAD of the
    ///   bucket at a pass **after** its not-before time (`settled_at + F`, or
    ///   the start of this collector for a key nobody remembers) says 200 with
    ///   the local file's size, and, when the publisher was asked to repair
    ///   it, the repair is `Done` (M2). A 404 or another size asks the
    ///   publisher; an error or a pending answer defers. Runs and commits are
    ///   re-PUT by the FULL that names them and keep today's rule.
    fn remote_may_uncondemn(
        &mut self,
        view: &GcView<'_>,
        obj: ObjectRef,
        keep: Keep,
    ) -> Result<bool> {
        let now = view.clock.monotonic();
        let passes = self.stats.passes;
        let list_lost = self.remote_list_lost(view);
        let local_bytes = self
            .ctx
            .as_ref()
            .and_then(|c| c.liveness.as_ref())
            .and_then(|l| object_bytes(l, obj))
            .or_else(|| self.list.entries.get(&obj).map(|e| e.bytes));
        let repairable = matches!(obj, ObjectRef::Segment(_) | ObjectRef::Pack(_));
        let Some(st) = &mut self.remote else {
            return Ok(true);
        };
        let half = Arc::clone(&st.half);
        if let Some(q) = st.queued.get_mut(&obj) {
            q.cancel = CancelWhy::Uncondemn;
            st.half.cancel(obj);
            self.defer(
                view,
                obj,
                "remote delete: cancelling, the result is pending",
                Deferral::Retry,
            );
            return Ok(false);
        }
        let mut known_sent = false;
        if st.stop_local_half(obj, now, passes, keep.reason()) {
            known_sent = true;
        } else if st.ambiguous.contains_key(&obj) {
            st.settled_at.entry(obj).or_insert(now);
            st.count_integrity(
                obj,
                keep.reason(),
                "gc: an object whose remote DELETE may have landed (ambiguous, or held after a cancelled verdict) was found referenced; it stays listed",
            );
            known_sent = true;
        }
        if !repairable {
            // Runs and commits: today's rule. A key that may have been sent
            // stays; the others drop (the FULL that names a run re-PUTs it).
            if known_sent {
                self.defer(
                    view,
                    obj,
                    "remote delete: un-condemn after a send",
                    Deferral::Retry,
                );
                return Ok(false);
            }
            return Ok(true);
        }
        if !known_sent && !st.repairing.contains(&obj) && st.fresh.contains(&obj) && !list_lost {
            st.fresh.remove(&obj);
            return Ok(true);
        }
        // The repair path. The entry, the flag and the tier's mark stay.
        let anchor = st
            .settled_at
            .get(&obj)
            .copied()
            .or(st.started)
            .unwrap_or(now);
        let not_before = anchor.saturating_add(half.repair_floor());
        if st.repairing.insert(obj) {
            st.publish_counts();
        }
        let why: Option<&'static str> = if now < not_before {
            Some("remote repair: waiting for the not-before time")
        } else if let Some(local) = local_bytes {
            match half.head_object(obj, not_before) {
                ObjHead::Pending => Some("remote repair: the HEAD is pending"),
                ObjHead::Failed => Some("remote repair: the HEAD failed"),
                head @ (ObjHead::Present(_) | ObjHead::Absent) => {
                    let equal = head == ObjHead::Present(local);
                    if !equal || st.asked.contains(&obj) {
                        st.asked.insert(obj);
                        match half.repair(obj, st.repair_gen, not_before) {
                            RepairAnswer::Pending => Some("remote repair: asked, pending"),
                            RepairAnswer::Lost => {
                                if st.repair_lost_keys.insert(obj) {
                                    st.publish_counts();
                                    tracing::error!(
                                        obj = ?obj,
                                        "gc: a referenced object is gone from the bucket and cannot be repaired; it stays listed"
                                    );
                                }
                                Some("remote repair: lost")
                            }
                            RepairAnswer::Done if equal => None,
                            // The publisher is done; this pass's HEAD was
                            // taken before its result: the next pass looks
                            // again (M2).
                            RepairAnswer::Done => Some("remote repair: done, confirming by HEAD"),
                        }
                    } else {
                        None
                    }
                }
            }
        } else {
            Some("remote repair: no local size to compare")
        };
        if let Some(why) = why {
            self.defer(view, obj, why, Deferral::Retry);
            return Ok(false);
        }
        // Unlist: the flag is cleared and the list stored by the flush that
        // follows; the order of the memory is documented there.
        point!(self.points, "gc.remote.repair.before_unlist");
        let Some(st) = &mut self.remote else {
            return Ok(true);
        };
        if st.asked.remove(&obj) {
            st.repaired = st.repaired.saturating_add(1);
            st.repaired_keys.insert(obj);
        }
        st.ambiguous.remove(&obj);
        st.settled_at.remove(&obj);
        st.integrity.remove(&obj);
        st.local_failed.remove(&obj);
        st.fresh.remove(&obj);
        st.repairing.remove(&obj);
        st.unlisted_by_repair.push(obj);
        st.unlisted = st.unlisted.saturating_add(1);
        st.publish_counts();
        Ok(true)
    }

    /// An abort of the pass binds every queued key to its verdict (S2): every
    /// cancel flag is set first, with no wait (S4); the results are drained
    /// like any other.
    fn remote_cancel_all(&mut self) {
        let Some(st) = &mut self.remote else {
            return;
        };
        for (obj, q) in &mut st.queued {
            if q.cancel == CancelWhy::No {
                q.cancel = CancelWhy::Abort;
            }
            st.half.cancel(*obj);
        }
    }

    /// An entry that leaves the list for a reason other than a delete or an
    /// un-condemn forgets what the repair kept for it.
    fn remote_forget_state(&mut self, obj: ObjectRef) {
        if let Some(st) = &mut self.remote {
            st.fresh.remove(&obj);
            st.repairing.remove(&obj);
            st.asked.remove(&obj);
            st.settled_at.remove(&obj);
            st.publish_counts();
        }
    }

    /// K5: an unlisted condemned segment is dropped only after the half
    /// confirmed, with an authenticated 404, that it left the bucket. A key
    /// the reaper still holds is never asked about (S2). A pack, run or
    /// commit with no listing is not known to be gone (S7): it is dropped
    /// from the list for the next scan to find, and no delete is recorded.
    ///
    /// `used` (segments only, [`Judge::used`]): something may still use it. A
    /// DELETE of it is stopped where it still can be, and one that is gone for
    /// good is not forgotten: the entry, the flag and the list entry stay, so
    /// the loss shows and dedup never offers its chunks.
    fn remote_gone_or_forget(
        &mut self,
        view: &GcView<'_>,
        obj: ObjectRef,
        used: bool,
    ) -> Result<u64> {
        let now = view.clock.monotonic();
        let passes = self.stats.passes;
        let Some(st) = &mut self.remote else {
            if !used {
                return self.forget(view, obj);
            }
            if self.lost_local.insert(obj) {
                tracing::error!(obj = ?obj, "gc: {LOST_IN_USE}");
            }
            self.defer(view, obj, LOST_IN_USE, Deferral::Retry);
            return Ok(0);
        };
        if used {
            // The bucket may lack it: a pending repair, so that a detach says
            // `not_durable` and no un-condemn takes the allow-list (M2, M4).
            if st.repairing.insert(obj) {
                st.publish_counts();
            }
            if let Some(q) = st.queued.get_mut(&obj) {
                q.cancel = CancelWhy::Uncondemn;
                st.half.cancel(obj);
            } else if st.stop_local_half(obj, now, passes, "not listed and still used") {
                self.defer(
                    view,
                    obj,
                    "remote delete: the local half is stopped",
                    Deferral::Retry,
                );
                return Ok(0);
            }
        }
        if st.queued.contains_key(&obj) || st.finish_later.contains_key(&obj) {
            self.defer(view, obj, "remote delete: queued", Deferral::Retry);
            return Ok(0);
        }
        let half = Arc::clone(&st.half);
        let ObjectRef::Segment(seg) = obj else {
            self.remote_forget_state(obj);
            if let Some(st) = &mut self.remote {
                st.unlisted_dropped = st.unlisted_dropped.saturating_add(1);
            }
            self.list.entries.remove(&obj);
            self.grace.remove(&obj);
            self.list_dirty = true;
            self.evidence(
                view,
                Action::Uncondemn,
                obj,
                0,
                "not listed; left to the next scan",
            );
            return Ok(0);
        };
        match half.confirm_gone(seg) {
            Gone::Absent if used => {
                if let Some(st) = &mut self.remote {
                    if st.repair_lost_keys.insert(obj) {
                        st.publish_counts();
                        tracing::error!(obj = ?obj, "gc: {LOST_IN_USE}");
                    }
                }
                self.defer(view, obj, LOST_IN_USE, Deferral::Retry);
                Ok(0)
            }
            Gone::Absent => {
                self.remote_forget_state(obj);
                half.settled_elsewhere(obj);
                half.forget_scanned(obj);
                if !half.clear_mark(obj) {
                    if let Some(st) = &mut self.remote {
                        st.clear_later.insert(obj);
                    }
                }
                self.forget(view, obj)
            }
            Gone::Pending => {
                self.defer(
                    view,
                    obj,
                    "remote delete: confirming the segment is gone",
                    Deferral::Retry,
                );
                Ok(0)
            }
            Gone::Present => {
                self.defer(
                    view,
                    obj,
                    "remote delete: still in the bucket, judged again",
                    Deferral::Retry,
                );
                Ok(0)
            }
            Gone::Failed => {
                self.defer(
                    view,
                    obj,
                    "remote delete: the confirmation failed",
                    Deferral::Retry,
                );
                Ok(0)
            }
        }
    }

    /// Stage C: the results of the reaper. The state of every drained result
    /// is applied first (S1); then the local halves run one by one, and a
    /// failing one stays in `finish_later` while the others go on; it is
    /// logged and counted, never returned (N15). Only
    /// `Deleted` and `AlreadyGone` finish an object, and not one whose key was
    /// cancelled because a mark found it referenced: its local copy stays
    /// (M1).
    fn remote_drain(&mut self, view: &GcView<'_>, freed: &mut u64) -> Result<()> {
        let Some(st) = &mut self.remote else {
            return Ok(());
        };
        let half = Arc::clone(&st.half);
        let clears: Vec<ObjectRef> = st.clear_later.iter().copied().collect();
        for obj in clears {
            if half.clear_mark(obj) {
                st.clear_later.remove(&obj);
            }
        }
        let drained = half.drain();
        let passes = self.stats.passes;
        for d in drained {
            let Some(st) = &mut self.remote else {
                break;
            };
            let Some(q) = st.queued.remove(&d.obj) else {
                tracing::warn!(obj = ?d.obj, "gc: a result for an object nobody queued");
                continue;
            };
            // Whatever the answer, the object is decided again: a pass runs
            // even when nothing else changed (level-triggered retry).
            self.last_pass_changed = true;
            match d.settle {
                Settle::Deleted | Settle::AlreadyGone | Settle::Ambiguous => {
                    let deleted = d.settle != Settle::Ambiguous;
                    // The request may have reached the bucket: the anchor of
                    // any repair's not-before time (a retried attempt moves
                    // it later, never earlier).
                    let at = st
                        .settled_at
                        .get(&d.obj)
                        .copied()
                        .map_or(d.settled_at, |t| t.max(d.settled_at));
                    st.settled_at.insert(d.obj, at);
                    if q.cancel == CancelWhy::Uncondemn {
                        st.ambiguous.insert(d.obj, passes);
                        if st.integrity.insert(d.obj) {
                            st.uncondemn_after_send = st.uncondemn_after_send.saturating_add(1);
                            st.publish_counts();
                            tracing::error!(
                                obj = ?d.obj,
                                "gc: the DELETE of an object found referenced was already sent; the local copy and the entry stay"
                            );
                        }
                    } else if deleted
                        && q.cancel != CancelWhy::No
                        && matches!(d.obj, ObjectRef::Segment(_) | ObjectRef::Pack(_))
                    {
                        // S4: the DELETE landed but a later verdict (or an
                        // abandoned pass) bound the key: the local file is
                        // the last copy and stays. The key is held like an
                        // ambiguous one (the not-before and HEAD rules
                        // apply); a fresh `Delete` verdict sends it again, a
                        // 404 settles `AlreadyGone`, and then the local half
                        // finishes.
                        st.ambiguous.insert(d.obj, passes);
                    } else if deleted {
                        st.finish_later.insert(
                            d.obj,
                            Queued {
                                settled_at: Some(at),
                                ..q
                            },
                        );
                    } else {
                        st.ambiguous.insert(d.obj, passes);
                    }
                    if let ObjectRef::Commit(c) = d.obj {
                        if let Some(row) = st.commit_rows.get_mut(&c) {
                            row.state = if deleted {
                                DeleteState::Deleted
                            } else {
                                DeleteState::Ambiguous
                            };
                        }
                    }
                }
                Settle::Unsent(_) => {
                    // Nothing was sent: the entry is again one no DELETE
                    // ever left for.
                    if q.fresh && self.list.entries.contains_key(&d.obj) {
                        st.fresh.insert(d.obj);
                    }
                    if let ObjectRef::Commit(c) = d.obj {
                        if let Some(row) = st.commit_rows.get_mut(&c) {
                            row.state = DeleteState::NotSent;
                        }
                    }
                }
            }
        }
        let Some(st) = &self.remote else {
            return Ok(());
        };
        let pending: Vec<(ObjectRef, Queued)> =
            st.finish_later.iter().map(|(o, q)| (*o, *q)).collect();
        let mut changed = false;
        for (obj, q) in pending {
            let n = self.remote_finish_kept(view, obj, q)?;
            *freed = freed.saturating_add(n);
            // An object that stays in `finish_later` (a failing or refused
            // local half) changed nothing to store (N20).
            if self
                .remote
                .as_ref()
                .is_some_and(|st| !st.finish_later.contains_key(&obj))
            {
                changed = true;
            }
        }
        if changed {
            self.flush_index(view)?;
            self.store_list(view)?;
        }
        Ok(())
    }

    /// [`remote_finish`](Self::remote_finish) with a failing local half left
    /// to the drain: it stays in `finish_later`, is logged once and counted,
    /// and never stops the pass, the urgent pass or the ladder (N15, N21). The
    /// stop of a crash hook is not a failure and is returned.
    fn remote_finish_kept(&mut self, view: &GcView<'_>, obj: ObjectRef, q: Queued) -> Result<u64> {
        match self.remote_finish(view, obj, q) {
            Ok(n) => {
                if let Some(st) = &mut self.remote {
                    st.local_failed.remove(&obj);
                }
                Ok(n)
            }
            Err(e) => {
                self.points.alive()?;
                if let Some(st) = &mut self.remote {
                    st.local_half_failed = st.local_half_failed.saturating_add(1);
                    if st.local_failed.insert(obj) {
                        tracing::warn!(
                            obj = ?obj,
                            error = %e,
                            "gc: the local half of a confirmed remote delete failed; it is retried at every step"
                        );
                    }
                }
                Ok(0)
            }
        }
    }

    /// The local half of a confirmed remote delete (the tail of `delete`).
    fn remote_finish(&mut self, view: &GcView<'_>, obj: ObjectRef, q: Queued) -> Result<u64> {
        let Some(st) = &self.remote else {
            return Ok(0);
        };
        let half = Arc::clone(&st.half);
        if let Some(st) = &mut self.remote {
            st.finish_later.insert(obj, q);
        }
        point!(self.points, "gc.remote.after_delete_batch");
        let n = match obj {
            ObjectRef::Segment(s) => half.finish_segment(s)?,
            ObjectRef::Pack(p) => view.packs.delete_pack(p)?,
            ObjectRef::Run(_) => match q.run {
                Some(run) => view.index.delete_run(run)?,
                None => 0,
            },
            ObjectRef::Commit(c) => {
                point!(self.points, "gc.remote.commit_delete.after");
                match view.commits.delete(c, view.tip.chain_floor) {
                    Ok(n) => n,
                    // The bucket's copy is gone; the local one stays until the
                    // store allows its delete (retried at each drain).
                    Err(e) if e.kind() == ErrorKind::Refused => return Ok(0),
                    Err(e) => return Err(e),
                }
            }
        };
        if n > 0 {
            view.space.release(space_kind(obj), n);
        }
        if let ObjectRef::Segment(s) = obj {
            self.retire(view, s)?;
            self.proposed.remove(&s);
            self.held_for_full.remove(&s);
        }
        self.list.entries.remove(&obj);
        self.grace.remove(&obj);
        self.uncertain.remove(&obj);
        half.forget_scanned(obj);
        // A remote-only object frees no local byte; the evidence line carries
        // its listed size (D12).
        let shown = if n == 0 { q.bytes } else { n };
        self.remote_evidence(
            view,
            Action::Delete,
            obj,
            shown,
            "unreferenced after grace and recheck",
        );
        self.count_delete(obj, n);
        let cleared = half.clear_mark(obj);
        if let Some(st) = &mut self.remote {
            st.finish_later.remove(&obj);
            st.ambiguous.remove(&obj);
            st.settled_at.remove(&obj);
            st.integrity.remove(&obj);
            st.fresh.remove(&obj);
            st.repairing.remove(&obj);
            st.asked.remove(&obj);
            if !cleared {
                st.clear_later.insert(obj);
            }
            if let ObjectRef::Commit(c) = obj {
                if let Some(row) = st.commit_rows.get_mut(&c) {
                    row.state = DeleteState::Deleted;
                }
                half.forget_commit(c);
            }
        }
        Ok(n)
    }
}

impl Collector for Gc {
    fn step(&mut self, view: &GcView<'_>, budget: GcBudget) -> Result<GcProgress> {
        self.precheck(view)?;
        self.facts = None;
        let mut freed = 0u64;
        let res = match self.remote_drain(view, &mut freed) {
            Ok(()) => self.run_units(view, &budget, &mut freed),
            Err(e) => Err(e),
        };
        self.facts = None;
        match res {
            Ok(done) => Ok(self.take_progress(freed, done)),
            Err(e) => {
                if self.points.alive().is_ok() {
                    tracing::warn!(error = %e, "gc pass abandoned; the next pass starts over");
                    self.abort_pass(view);
                }
                Err(e)
            }
        }
    }

    fn urgent(&mut self, view: &GcView<'_>, want_bytes: u64) -> Result<GcProgress> {
        self.precheck(view)?;
        self.abort_pass(view);
        // An urgent pass is a whole pass: it answers a pending request too.
        self.forced = false;
        self.facts = None;
        let mut freed = 0u64;
        let res = match self.remote_drain(view, &mut freed) {
            Ok(()) => self.urgent_inner(view, want_bytes, &mut freed),
            Err(e) => Err(e),
        };
        self.facts = None;
        match res {
            Ok(()) => Ok(self.take_progress(freed, true)),
            Err(e) => {
                if self.points.alive().is_err() {
                    return Err(e);
                }
                tracing::warn!(error = %e, freed, "gc urgent pass stopped early");
                self.abort_pass(view);
                if freed > 0 {
                    // The ladder needs to know what was freed.
                    Ok(self.take_progress(freed, true))
                } else {
                    Err(e)
                }
            }
        }
    }

    fn expedite(
        &mut self,
        view: &GcView<'_>,
        want_bytes: u64,
        budget: GcBudget,
    ) -> Result<GcProgress> {
        // Without `pipeline` a pass waits out its grace in the middle: the
        // synchronous urgent pass is the only one that frees at once.
        if !self.cfg.pipeline {
            return self.urgent(view, want_bytes);
        }
        self.precheck(view)?;
        self.facts = None;
        let plan = self.expedite_plan(view, want_bytes);
        match plan {
            ExpeditePlan::Start | ExpeditePlan::Restart => {
                if plan == ExpeditePlan::Restart {
                    // The ladder's restart is not an error abort: the regular
                    // pass's duty gap counts from the last regular pass that
                    // completed, so repeated ladder runs cannot keep the only
                    // pass that compacts from becoming due (B2 review M2).
                    let kept = (self.last_full_end, self.last_aborted);
                    self.abort_pass(view);
                    (self.last_full_end, self.last_aborted) = kept;
                }
                self.expedite = true;
            }
            // The pass in progress is not answered for a request that
            // predates its mark: `forced` stays (a requested pass runs whole).
            ExpeditePlan::Keep => {}
            ExpeditePlan::Leave => {
                self.expedite = true;
                return Ok(self.take_progress(0, true));
            }
        }
        let mut freed = 0u64;
        let res = match self.remote_drain(view, &mut freed) {
            Ok(()) => self.expedite_run(view, &budget, &mut freed),
            Err(e) => Err(e),
        };
        self.facts = None;
        match res {
            Ok(done) => Ok(self.take_progress(freed, done)),
            Err(e) => {
                if self.points.alive().is_ok() {
                    tracing::warn!(error = %e, freed, "gc: the ladder's expedited pass was abandoned; the next pass starts over");
                    self.abort_pass(view);
                    self.expedite = false;
                }
                if freed > 0 {
                    // The ladder needs to know what was freed.
                    Ok(self.take_progress(freed, true))
                } else {
                    Err(e)
                }
            }
        }
    }

    fn drain_remote(&mut self, view: &GcView<'_>) -> Result<()> {
        if self.remote.is_none() {
            return Ok(());
        }
        self.precheck(view)?;
        // The condemned list is read before anything is drained or stored: a
        // collector that never stepped holds an empty list, and a store from it
        // would replace the persisted one (review m16i S2; `dry_run` loads the
        // same way).
        self.load(view)?;
        self.facts = None;
        // Only the results of the reaper: no admit, no mark, no pass. `facts`
        // is a per-step cache re-read on the next use; a mark in progress keeps
        // its own state in `phase`, so clearing it cannot break a resumed mark.
        let mut freed = 0u64;
        let res = self.remote_drain(view, &mut freed);
        self.facts = None;
        res
    }

    fn dry_run(&mut self, view: &GcView<'_>) -> Result<GcPassSummary> {
        self.precheck(view)?;
        self.load(view)?;
        // Without it a fresh collector (fsck) holds every orphan copy as pending.
        self.observe_named(view)?;
        let l = crate::mark::liveness_with(view, self.cfg, self.named_high, self.outputs.clone())?;
        let by = self.retained_names(view)?;
        let facts = Facts::read(view, &*self.floor, self.named_high, by)?;
        let judge = Judge {
            f: &facts,
            l: &l,
            outputs: &self.outputs,
            commits: None,
            add_now: view.pins.add_generation(),
        };
        let mut s = GcPassSummary {
            dry_run: true,
            ..GcPassSummary::default()
        };
        let mut count = |obj: ObjectRef, bytes: u64| {
            s.bytes_freed += bytes;
            match obj {
                ObjectRef::Segment(_) => s.segments_deleted += 1,
                ObjectRef::Pack(_) => s.packs_deleted += 1,
                ObjectRef::Run(_) => s.runs_deleted += 1,
                ObjectRef::Commit(_) => s.commits_deleted += 1,
            }
        };
        let dead = judge.dead(&self.list, usize::MAX);
        for &(obj, bytes) in &dead {
            count(obj, bytes);
        }
        for &obj in self.list.entries.keys() {
            if judge.verdict(obj) == Verdict::Delete {
                count(obj, object_bytes(&l, obj).unwrap_or(0));
            }
        }
        s.segments_condemned = dead
            .iter()
            .filter(|(o, _)| matches!(o, ObjectRef::Segment(_)))
            .count() as u64;
        let dead_set: BTreeSet<ObjectRef> = dead.iter().map(|(o, _)| *o).collect();
        let sources: Vec<_> = self
            .compaction_sources(view, &l, self.cfg.compact_per_pass, true)
            .into_iter()
            .filter(|c| !dead_set.contains(&ObjectRef::Segment(c.seg)))
            .collect();
        s.segments_compacted = sources.len() as u64;
        s.bytes_moved = sources.iter().map(|c| c.live).sum();
        Ok(s)
    }

    fn stats(&self) -> GcStats {
        self.stats
    }

    fn request_pass(&mut self) -> bool {
        self.forced = true;
        true
    }

    fn status(&self) -> GcStatusSnapshot {
        Gc::status(self)
    }

    fn take_moved(&mut self) -> Vec<Moved> {
        std::mem::take(&mut self.outbox)
    }

    fn set_pressure(&mut self, raised: bool) {
        if raised != self.pressure {
            // Not coalesced (the engine's throttle lines are): the gate's
            // onset times read from it.
            tracing::info!(raised, "gc: the engine's pressure level changed");
        }
        self.pressure = raised;
        if !raised {
            self.seg_grace = None;
        }
    }

    fn set_segment_grace(&mut self, grace: Option<Duration>) {
        // The engine passes `Some` only under pressure; the collector holds
        // that line itself (a short grace is a pressure rule) and never goes
        // below its configured minimum.
        self.seg_grace = grace
            .filter(|_| self.pressure)
            .map(|g| g.max(self.cfg.segment_grace_min));
    }

    fn set_tip_refs(&mut self, on: bool) {
        self.cfg.tip_refs = on;
    }

    fn set_shadow_judge(&mut self, on: bool) {
        self.shadow_judge = on;
    }

    fn take_mark_report(&mut self) -> Option<MarkReport> {
        if self.mark_started.is_none() && self.mark_finished.is_empty() {
            return None;
        }
        Some(MarkReport {
            started: self.mark_started.take(),
            finished: std::mem::take(&mut self.mark_finished),
        })
    }

    fn propose_dead(&mut self, view: &GcView<'_>, dead: &[DeadSince]) -> bool {
        // Between passes only: a proposal is never mixed into a running pass
        // (its deletes compare list lengths, its `dead()` was computed from
        // an older list), and the list must be loaded.
        if self.cfg.propose_max == 0 {
            return true;
        }
        if !matches!(self.phase, Phase::Idle)
            || self.ctx.is_some()
            || !self.loaded
            || self.points.alive().is_err()
        {
            self.reclaim.proposals_deferred += 1;
            return false;
        }
        let t0 = std::time::Instant::now();
        let res = self.propose_inner(view, dead);
        let us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.reclaim.propose_calls += 1;
        self.reclaim.propose_us_sum = self.reclaim.propose_us_sum.saturating_add(us);
        self.reclaim.propose_us_max = self.reclaim.propose_us_max.max(us);
        match res {
            Ok(()) => true,
            Err(e) => {
                // Stopped at a crash point: the engine offers again.
                if self.points.alive().is_err() {
                    return false;
                }
                // Whatever was listed and not flagged is flagged by the next
                // pass's `reconcile`; the marks find the rest.
                self.reclaim.propose_errors += 1;
                let msg = e.to_string();
                if self.propose_error.as_deref() != Some(msg.as_str()) {
                    tracing::warn!(
                        error = %msg,
                        segments = dead.len(),
                        "gc: a proposal failed and its segments are dropped from the table's queue; the marks find them"
                    );
                    self.propose_error = Some(msg);
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod orphan_judge {
    use super::*;
    use lunix_iface::store::SegmentInfo;

    fn seg(n: u64) -> SegId {
        SegId::from_raw(n).expect("id")
    }

    fn facts(named_high: u64) -> Facts {
        Facts {
            named: BTreeSet::new(),
            manifest: BTreeSet::new(),
            retained: BTreeSet::new(),
            hwm: 100,
            named_high,
            keep_floor: CommitSeq(0),
            newest_config: None,
            tip: CommitSeq(9),
            tip_named: BTreeSet::new(),
            floor: Some(None),
            orphan: None,
        }
    }

    /// Segments 3 (dead) and 4 (live), listed; segment 3's footer holds the
    /// id of a copy in each of `copies` (what the mark recorded).
    fn liveness(copies: &[u64]) -> Liveness {
        let mut l = Liveness {
            segments: [3, 4]
                .iter()
                .map(|&n| SegmentInfo {
                    seg: seg(n),
                    size_bytes: 10,
                })
                .collect(),
            orphan_deps: copies.iter().map(|&n| seg(n)).collect(),
            ..Liveness::default()
        };
        if !copies.is_empty() {
            l.orphan_holds
                .insert(seg(3), copies.iter().map(|&n| seg(n)).collect());
        }
        l.seg_live.insert(seg(4), 5);
        l
    }

    fn verdict_with(
        named_high: u64,
        tip_named: &[u64],
        l: &Liveness,
        outputs: &[u64],
        s: u64,
    ) -> Verdict {
        verdict_add(named_high, tip_named, l, outputs, s, None)
    }

    /// [`verdict_with`] while `add_now` says a backend add executes.
    fn verdict_add(
        named_high: u64,
        tip_named: &[u64],
        l: &Liveness,
        outputs: &[u64],
        s: u64,
        add_now: Option<u64>,
    ) -> Verdict {
        let mut f = facts(named_high);
        f.tip_named = tip_named.iter().map(|&n| seg(n)).collect();
        let outputs: BTreeSet<SegId> = outputs.iter().map(|&n| seg(n)).collect();
        Judge {
            f: &f,
            l,
            outputs: &outputs,
            commits: None,
            add_now,
        }
        .verdict(ObjectRef::Segment(seg(s)))
    }

    fn verdict(named_high: u64, orphans: &[u64], outputs: &[u64], s: u64) -> Verdict {
        verdict_with(named_high, &[], &liveness(orphans), outputs, s)
    }

    /// M17 c17: each use of an unlisted segment alone keeps it from `Gone`.
    #[test]
    fn an_unlisted_segment_that_may_be_used_is_not_gone() {
        let unlisted = |used: &str| {
            let mut f = facts(10);
            let mut l = Liveness::default();
            match used {
                "live" => drop(l.seg_live.insert(seg(9), 1)),
                "unresolved" => drop(l.unresolved_missing.insert(seg(9))),
                "named" => drop(f.named.insert(9)),
                "pinned name" => drop(l.pin_names.insert(9)),
                _ => {}
            }
            Judge {
                f: &f,
                l: &l,
                outputs: &BTreeSet::new(),
                commits: None,
                add_now: None,
            }
            .verdict(ObjectRef::Segment(seg(9)))
        };
        assert_eq!(unlisted("nothing"), Verdict::Gone);
        for used in ["live", "unresolved", "named", "pinned name"] {
            assert_eq!(unlisted(used), Verdict::GoneUsed, "{used}");
        }
    }

    fn deferred(v: &Verdict) -> bool {
        matches!(v, Verdict::Defer(w, Deferral::ForFull) if is_orphan_deferral(w))
    }

    fn reason(v: &Verdict) -> &'static str {
        match v {
            Verdict::Defer(w, _) => w,
            _ => "",
        }
    }

    #[test]
    fn a_member_above_named_high_defers_the_delete() {
        assert!(deferred(&verdict(10, &[11], &[], 3)));
        assert!(deferred(&verdict(10, &[5, 40], &[], 3)));
    }

    #[test]
    fn a_member_that_is_an_unnamed_output_defers_the_delete() {
        assert!(deferred(&verdict(10, &[7], &[7], 3)));
    }

    #[test]
    fn durable_members_and_an_empty_set_leave_the_delete_alone() {
        assert!(matches!(verdict(10, &[], &[], 3), Verdict::Delete));
        assert!(matches!(verdict(10, &[7, 10], &[], 3), Verdict::Delete));
        // An output that is not a member changes nothing.
        assert!(matches!(verdict(10, &[7], &[8], 3), Verdict::Delete));
    }

    /// The precise hold: a pending copy defers only the segment whose footer
    /// holds its id. Segment 3 is not in `orphan_holds`, so it goes although
    /// the mark found a pending orphan copy.
    #[test]
    fn an_unrelated_segment_is_not_held_by_a_pending_orphan_copy() {
        let mut l = liveness(&[11]);
        assert!(deferred(&verdict_with(10, &[], &l, &[], 3)));
        l.orphan_holds.clear();
        assert!(!l.orphan_deps.is_empty(), "the copy is still recorded");
        assert!(matches!(verdict_with(10, &[], &l, &[], 3), Verdict::Delete));
    }

    /// S9: the orphan rule asks for a cut only when one helps.
    #[test]
    fn the_orphan_rule_asks_for_a_cut_only_when_it_helps() {
        let l = liveness(&[11]);
        // Above named_high, not an output, not named by the tip: no cut helps.
        let v = verdict_with(10, &[], &l, &[], 3);
        assert_eq!(reason(&v), NOT_DURABLE_ORPHAN_NO_CUT);
        assert!(!asks_for_cut(reason(&v)));
        // The tip names it: a cut gives it a successor.
        let v = verdict_with(10, &[11], &l, &[], 3);
        assert_eq!(reason(&v), NOT_DURABLE_ORPHAN);
        assert!(asks_for_cut(reason(&v)));
        // An unnamed output: a cut names it.
        let l = liveness(&[7]);
        let v = verdict_with(10, &[], &l, &[7], 3);
        assert_eq!(reason(&v), NOT_DURABLE_ORPHAN);
        // The `deps` reasons are different strings.
        assert!(!is_orphan_deferral(NOT_DURABLE_YET));
        assert!(!is_orphan_deferral(NOT_DURABLE_NO_CUT));
    }

    /// M17 c8 F1, F3: while a backend add executes (`add_now`, the live
    /// signal), a segment some root hints (`deps`) stays whatever the
    /// durability of the copies, and when the mark read another generation
    /// than the one now (the holds came or moved after it began) every
    /// segment stays. With no add executing the same segments go.
    /// Mutations: drop the `deps` test of the block in `segment_deletable`
    /// (the first deferral assertion fails); drop the generation test (the
    /// stale-mark assertion fails); treat the signal as always on (the control
    /// assertions fail).
    #[test]
    fn a_running_add_keeps_the_segment_a_root_hints_and_any_segment_of_a_stale_mark() {
        let held =
            |v: &Verdict| matches!(v, Verdict::Defer(w, Deferral::Retry) if *w == HELD_BY_ADD);
        let mut l = liveness(&[]);
        // Segment 3 is hinted; its ids live in segment 5, named durably
        // (`named_high` 10), so the delete-time invariant lets it go.
        l.deps.insert(seg(3), [seg(5)].into_iter().collect());
        assert!(matches!(verdict_with(10, &[], &l, &[], 3), Verdict::Delete));
        // The mark saw this generation: the hinted segment is held.
        l.add_gen = Some(7);
        let v = verdict_add(10, &[], &l, &[], 3, Some(7));
        assert!(held(&v), "{:?}", reason(&v));
        assert!(!asks_for_cut(HELD_BY_ADD) && !is_orphan_deferral(HELD_BY_ADD));
        // A segment no root hints is not held by an add the mark saw.
        let mut plain = liveness(&[]);
        plain.add_gen = Some(7);
        assert!(matches!(
            verdict_add(10, &[], &plain, &[], 3, Some(7)),
            Verdict::Delete
        ));
        // The mark began before the holds (it read no add, or another
        // generation): its `deps` may lack the held roots, so nothing goes.
        for seen in [None, Some(6)] {
            plain.add_gen = seen;
            let v = verdict_add(10, &[], &plain, &[], 3, Some(7));
            assert!(held(&v), "mark saw {seen:?}: {:?}", reason(&v));
        }
        // No add now (it ended, or only a parked session is left): a mark of
        // the add's time holds nothing back.
        l.add_gen = Some(7);
        assert!(matches!(
            verdict_add(10, &[], &l, &[], 3, None),
            Verdict::Delete
        ));
    }

    #[test]
    fn the_rule_never_turns_a_keep_into_a_delete_or_a_delete_into_a_keep() {
        // A live segment is un-condemned whatever the set holds.
        assert!(matches!(verdict(10, &[11], &[], 4), Verdict::Uncondemn(_)));
        assert!(matches!(verdict(10, &[], &[], 4), Verdict::Uncondemn(_)));
        // A segment that is gone stays gone.
        assert!(matches!(verdict(10, &[11], &[], 9), Verdict::Gone));
    }
}

#[cfg(test)]
mod config_guard {
    use super::*;
    use lunix_iface::store::CommitInfo;

    /// Facts of a chain at tip 9 whose lowest retained `chain_floor` is 6, with
    /// the rollback-floor window closed (`Some(None)`): commits 0..=5 are
    /// below everything that keeps a commit.
    fn facts(newest_config: Option<u64>) -> Facts {
        Facts {
            named: BTreeSet::new(),
            manifest: BTreeSet::new(),
            retained: BTreeSet::new(),
            hwm: 100,
            named_high: 0,
            keep_floor: CommitSeq(6),
            newest_config: newest_config.map(CommitSeq),
            tip: CommitSeq(9),
            tip_named: BTreeSet::new(),
            floor: Some(None),
            orphan: None,
        }
    }

    fn listed(range: std::ops::Range<u64>) -> Liveness {
        Liveness {
            commits: range
                .map(|s| CommitInfo {
                    seq: CommitSeq(s),
                    size_bytes: 10,
                })
                .collect(),
            ..Liveness::default()
        }
    }

    /// S-5 (FZ7, G13): the newest CONFIG below the retained window is never
    /// condemned, and a recheck of it un-condemns it; its neighbours go.
    #[test]
    fn the_newest_config_below_the_window_is_never_condemned() {
        let (f, l) = (facts(Some(3)), listed(0..10));
        let outputs = BTreeSet::new();
        let judge = Judge {
            f: &f,
            l: &l,
            outputs: &outputs,
            commits: None,
            add_now: None,
        };
        assert_eq!(judge.commit_kept(CommitSeq(3)), Some(Keep::NewestConfig));
        let list = CondemnedList::default();
        let dead: Vec<u64> = judge
            .dead(&list, usize::MAX)
            .into_iter()
            .filter_map(|(o, _)| match o {
                ObjectRef::Commit(c) => Some(c.0),
                _ => None,
            })
            .collect();
        assert_eq!(dead, vec![0, 1, 2, 4, 5], "all but the CONFIG");
        assert!(matches!(
            judge.verdict(ObjectRef::Commit(CommitSeq(3))),
            Verdict::Uncondemn(Keep::NewestConfig)
        ));
        assert!(matches!(
            judge.verdict(ObjectRef::Commit(CommitSeq(2))),
            Verdict::Delete
        ));
    }

    /// With no CONFIG on the chain every commit below the window goes, as in
    /// phase 1.
    #[test]
    fn without_a_config_the_window_alone_decides() {
        let (f, l) = (facts(None), listed(0..10));
        let outputs = BTreeSet::new();
        let judge = Judge {
            f: &f,
            l: &l,
            outputs: &outputs,
            commits: None,
            add_now: None,
        };
        assert_eq!(judge.commit_kept(CommitSeq(3)), None);
        assert_eq!(judge.commit_kept(CommitSeq(6)), Some(Keep::ChainFloor));
    }
}

#[cfg(test)]
mod remote_judge {
    use lunix_format::Epoch;

    use super::*;
    use crate::remote::commits::{CommitKeep, ControlKind};
    use crate::remote::epoch::OpenFloor;

    fn id(epoch: u64, n: u64) -> ObjId {
        ObjId::new(epoch, n).expect("id")
    }

    fn facts(hwm: ObjId, orphan: Option<OrphanRule>) -> Facts {
        Facts {
            named: BTreeSet::new(),
            manifest: BTreeSet::new(),
            retained: BTreeSet::new(),
            hwm: hwm.raw(),
            named_high: 0,
            keep_floor: CommitSeq(100),
            newest_config: None,
            tip: CommitSeq(200),
            tip_named: BTreeSet::new(),
            floor: Some(None),
            orphan,
        }
    }

    fn judge<'a>(
        f: &'a Facts,
        l: &'a Liveness,
        outputs: &'a BTreeSet<SegId>,
        commits: Option<&'a BTreeMap<CommitSeq, CommitVerdict>>,
    ) -> Judge<'a> {
        Judge {
            f,
            l,
            outputs,
            commits,
            add_now: None,
        }
    }

    /// K2, R10: with the token's rule an earlier-epoch id above the mark and
    /// below this engine's open floor is released; one the engine may still
    /// be writing, one of this epoch and every id without a token stay.
    #[test]
    fn k2_above_the_mark_follows_the_orphan_rule() {
        let hwm = id(0, 10);
        let rule = OrphanRule::new(
            Epoch(2),
            OpenFloor::new(id(0, 100)),
            HighWaterMark::from(hwm.raw()),
        );
        let (l, out) = (Liveness::default(), BTreeSet::new());
        let with = facts(hwm, Some(rule));
        let without = facts(hwm, None);
        let (w, wo) = (
            judge(&with, &l, &out, None),
            judge(&without, &l, &out, None),
        );
        let orphan = id(0, 50);
        assert_eq!(w.container_kept(orphan.raw()), None, "released");
        assert_eq!(
            wo.container_kept(orphan.raw()),
            Some(Keep::AboveMark),
            "no token: kept"
        );
        for kept in [id(0, 150), id(2, 1), id(3, 1)] {
            assert_eq!(
                w.container_kept(kept.raw()),
                Some(Keep::AboveMark),
                "{kept:?}"
            );
        }
        assert_eq!(
            w.container_kept(id(0, 10).raw()),
            None,
            "at the mark is not above"
        );
        assert_eq!(
            w.container_kept(0),
            Some(Keep::AboveMark),
            "an invalid id stays"
        );
    }

    /// K3 (`never_deletes_named_by_window`, `never_deletes_unpublished_named`
    /// at the judge): what a pinned FULL names stays, whatever the retained
    /// set says.
    #[test]
    fn k3_the_names_of_a_pinned_full_keep_the_container() {
        let hwm = id(0, 100);
        let f = facts(hwm, None);
        let out = BTreeSet::new();
        let mut l = Liveness::default();
        let plain = judge(&f, &l, &out, None);
        assert_eq!(plain.container_kept(id(0, 5).raw()), None);
        l.pin_names.insert(id(0, 5).raw());
        let named = judge(&f, &l, &out, None);
        assert_eq!(named.container_kept(id(0, 5).raw()), Some(Keep::Named));
        assert_eq!(named.container_kept(id(0, 6).raw()), None);
    }

    /// C5: only a `Deletable` verdict lets a commit the local rules would
    /// delete go; a missing or waiting verdict keeps it.
    #[test]
    fn c5_only_a_deletable_verdict_releases_a_commit() {
        let f = facts(id(0, 1), None);
        let (l, out) = (Liveness::default(), BTreeSet::new());
        let map = BTreeMap::from([
            (CommitSeq(1), CommitVerdict::Deletable),
            (
                CommitSeq(2),
                CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch)),
            ),
            (CommitSeq(3), CommitVerdict::Wait(Wait::KindUnread)),
        ]);
        let j = judge(&f, &l, &out, Some(&map));
        assert_eq!(j.commit_kept(CommitSeq(1)), None);
        assert_eq!(j.commit_kept(CommitSeq(2)), Some(Keep::ControlKind));
        assert_eq!(j.commit_kept(CommitSeq(3)), Some(Keep::RemoteWait));
        assert_eq!(
            j.commit_kept(CommitSeq(4)),
            Some(Keep::RemoteWait),
            "no verdict"
        );
        // Phase 1: no map, no extra rule.
        let p = judge(&f, &l, &out, None);
        assert_eq!(p.commit_kept(CommitSeq(4)), None);
        // A local keep still wins.
        assert_eq!(j.commit_kept(CommitSeq(150)), Some(Keep::ChainFloor));
    }
}
