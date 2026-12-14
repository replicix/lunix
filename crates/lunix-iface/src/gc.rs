//! The garbage-collection hooks (M17, DESIGN section 11).
//!
//! # Who calls what
//!
//! The engine's cut/commit coordinator is the **only** caller of
//! [`Collector::step`], and calls it only between cuts and only when the
//! in-memory map root equals the tip's `map_root` (no dirty leaves). M11
//! enforces it, M17 relies on it and asserts it through the view. A `step` is
//! budgeted and resumable; it never stalls a cut for longer than
//! [`GcBudget::max_duration`].
//!
//! The space ladder's *compact* step and the control socket's `Gc` request talk
//! to the collector through [`GcControl`], whose calls run the collector on the
//! calling thread under the coordinator's mutex (never during a cut, the map
//! at the tip), so the single-caller rule holds.

use std::time::Duration;

use lunix_format::commit::{Commit, MapRoot};
use lunix_format::{ChunkId, CommitSeq, Epoch, Hint, IdLen, SegId};
use serde::{Deserialize, Serialize};

use crate::clock::Clock;
use crate::crypto::{CommitCodec, ExtentCodec};
use crate::ctl::ScanSummary;
use crate::error::{Error, Result};
use crate::index::ChunkIndex;
use crate::map::BlockMap;
use crate::space::SpaceGate;
use crate::store::{CommitStore, GcStateStore, PackStore, PinSource, SegmentStore};

/// A compaction move: the chunk `id` now lives at `new`; the map entry that
/// still has hint `old` is to be re-hinted at the next cut (C3), via
/// `MapTxn::rehint`. The index was already told with `relocate`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Moved {
    /// The chunk.
    pub id: ChunkId,
    /// Where it was.
    pub old: Hint,
    /// Where it is.
    pub new: Hint,
}

/// The settings a pass needs, from `volume.json` and the descriptor.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct GcParams {
    /// FULL commits kept (`last:N`), default 2.
    pub retain_last: u32,
    /// Grace between condemn and delete (floor 30 s). Under pressure a
    /// condemned segment may have a shorter one
    /// ([`Collector::set_segment_grace`]); every other object keeps this.
    pub grace: Duration,
    /// Read timeout; the grace floor is 10 s plus twice this. Not enforced:
    /// it sets the floor and nothing else.
    pub read_timeout: Duration,
    /// Compaction rate cap in bytes per second.
    pub rate_bytes_per_s: u64,
    /// Compact segments whose live fraction is below this (default 0.5).
    pub live_threshold: f64,
    /// The volume chunk size.
    pub chunk_size: u32,
    /// The map id-prefix length; `Zero` refuses compaction (`Unsupported`).
    pub id_len: IdLen,
}

/// What one `step` may spend.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GcBudget {
    /// Wall-clock budget on the view's clock (default 50 ms).
    pub max_duration: Duration,
    /// Compaction read+write bytes allowed in this step.
    pub max_bytes: u64,
}

/// The tip, as the engine verified it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TipInfo {
    /// Its `commit_seq`.
    pub commit_seq: CommitSeq,
    /// Its map root.
    pub map_root: MapRoot,
    /// Its `chain_floor`.
    pub chain_floor: CommitSeq,
    /// Raw value of the highest object id any retained commit names. GC never
    /// condemns an object above it.
    pub high_water_mark: u64,
    /// The `commit_seq` of the newest CONFIG commit at or below the chain
    /// tip, `None` when the chain holds none (FZ7, G13). The collector keeps
    /// that commit even below `chain_floor`: the engine finds it, GC never
    /// opens a commit to look for one, and a restarting daemon learns its
    /// backend from it. The store's `delete` cannot tell a CONFIG from a FULL
    /// (it sees sealed bytes), so this rule is the collector's.
    pub newest_config: Option<CommitSeq>,
}

/// Everything a step reads and writes, bundled by the engine for one call.
#[derive(Clone, Copy)]
pub struct GcView<'a> {
    /// The retained commits, authenticated (FULLs and any DELTAs of the tip).
    pub retained: &'a [Commit],
    /// The tip's numbers.
    pub tip: TipInfo,
    /// Snapshot, reader and hold pins.
    pub pins: &'a dyn PinSource,
    /// The map (read-only traversal of any root, plus `rehint` via the engine).
    pub map: &'a dyn BlockMap,
    /// The chunk index.
    pub index: &'a dyn ChunkIndex,
    /// Segments.
    pub segments: &'a dyn SegmentStore,
    /// Map packs.
    pub packs: &'a dyn PackStore,
    /// Commit objects.
    pub commits: &'a dyn CommitStore,
    /// The commit codec (authentication of commits).
    pub commit_codec: &'a dyn CommitCodec,
    /// The extent codec (compaction re-seals with a fresh salt).
    pub extents: &'a dyn ExtentCodec,
    /// The condemned list and evidence objects.
    pub state: &'a dyn GcStateStore,
    /// The ledger (`release` after durable deletes, headroom for output).
    pub space: &'a dyn SpaceGate,
    /// Time.
    pub clock: &'a dyn Clock,
    /// Settings.
    pub params: GcParams,
}

/// Where a pass is.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcState {
    /// No pass in progress.
    Idle,
    /// Walking the roots.
    Marking,
    /// Choosing and condemning dead objects.
    Condemning,
    /// Waiting out the grace period.
    Grace,
    /// Re-marking before deleting.
    Rechecking,
    /// Deleting condemned objects.
    Deleting,
    /// Compacting low-live segments.
    Compacting,
}

/// The outcome of one budgeted step.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GcProgress {
    /// Moves for the next cut to apply with `MapTxn::rehint`. Non-empty means a
    /// cut is wanted even on an idle volume (the output segment is named only
    /// by that cut).
    pub moved: Vec<Moved>,
    /// Bytes deleted in this step.
    pub freed: u64,
    /// Where the pass is now.
    pub state: GcState,
    /// True when the pass is finished (the evidence object was written).
    pub done: bool,
    /// The collector deferred a delete until a FULL **below the tip** names
    /// the live copies (a compaction output only the tip names): the engine
    /// cuts one FULL even on an idle volume, so the delete goes in the next
    /// pass instead of being deferred at every pass.
    pub cut_wanted: bool,
}

/// Counters across passes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct GcStats {
    /// Passes completed.
    pub passes: u64,
    /// Bytes in live extents at the last mark.
    pub live_bytes: u64,
    /// Bytes in dead extents of surviving segments at the last mark.
    pub dead_bytes: u64,
    /// Bytes deleted in total.
    pub bytes_freed: u64,
    /// Segments compacted in total.
    pub segments_compacted: u64,
    /// Compaction bytes read.
    pub compaction_read: u64,
    /// Compaction bytes written (write amplification = written / freed).
    pub compaction_written: u64,
}

/// What a pass did or, for a dry run, would do. Also the `Gc` response body.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct GcPassSummary {
    /// The pass number (`gc/<pass:016x>`); 0 for a dry run.
    pub pass: u64,
    /// True when nothing was changed.
    pub dry_run: bool,
    /// Segments condemned.
    pub segments_condemned: u64,
    /// Segments deleted.
    pub segments_deleted: u64,
    /// Map packs deleted.
    pub packs_deleted: u64,
    /// Index runs deleted.
    pub runs_deleted: u64,
    /// Commit objects below `chain_floor` deleted.
    pub commits_deleted: u64,
    /// Segments compacted.
    pub segments_compacted: u64,
    /// Bytes freed (dry run: bytes that would be).
    pub bytes_freed: u64,
    /// Bytes compaction rewrote (dry run: would rewrite).
    pub bytes_moved: u64,
    /// `gc --remote-scan`: what the bucket listing found; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanSummary>,
}

/// The collector, driven by the coordinator.
pub trait Collector: Send {
    /// Does one budgeted slice of work of the current pass, starting a pass when
    /// idle and one is due. Coordinator thread only; blocking within `budget`.
    ///
    /// # Errors
    /// `Io`/`Corrupt`/`Auth` from the stores; a failed step leaves the pass
    /// resumable (every state between crash points is recoverable).
    fn step(&mut self, view: &GcView<'_>, budget: GcBudget) -> Result<GcProgress>;

    /// An urgent pass for the space ladder: floor grace, recheck unchanged,
    /// then compaction if still short. Runs to completion within `want_bytes`
    /// or exhaustion; coordinator thread only.
    fn urgent(&mut self, view: &GcView<'_>, want_bytes: u64) -> Result<GcProgress>;

    /// The space ladder's stepped urgent pass (ADR-33 W8): one budgeted slice
    /// of the work that frees the space a stop waits for. The caller calls it
    /// again, releasing the coordinator between calls, until the returned
    /// `GcProgress::done` is true (here `done` means: the expedite is over, not
    /// that a pass ended). A collector that cannot step answers with its
    /// `urgent` pass (the default), which is over in one call.
    fn expedite(
        &mut self,
        view: &GcView<'_>,
        want_bytes: u64,
        budget: GcBudget,
    ) -> Result<GcProgress> {
        let _ = budget;
        self.urgent(view, want_bytes)
    }

    /// One remote-drain step: takes the results the remote half's reaper has
    /// settled into the collector (a delete that was applied is finished
    /// locally and leaves the condemned list). It never starts a pass or a
    /// mark and never sends a DELETE. The daemon calls it at a stop, after
    /// the reaper is idle and before the collector closes. Coordinator
    /// thread only. The default does nothing (a collector without a remote
    /// half).
    ///
    /// # Errors
    /// `Io`/`Corrupt`/`Auth` from the stores; what was not drained stays
    /// for the next tenure.
    fn drain_remote(&mut self, view: &GcView<'_>) -> Result<()> {
        let _ = view;
        Ok(())
    }

    /// What a pass would condemn and compact, changing nothing
    /// (`lunix gc --dry-run`).
    fn dry_run(&mut self, view: &GcView<'_>) -> Result<GcPassSummary>;

    /// Counters.
    fn stats(&self) -> GcStats;

    /// Makes the next `step` start a pass even when none is due (the control
    /// socket's `Gc`: a pass now, not after the pass interval). A pass in
    /// progress is not affected; an urgent pass clears the request (it is a
    /// whole pass). Returns false when the collector does not take requests
    /// (the default): `GcControl::run_pass` then fails `Unsupported`.
    fn request_pass(&mut self) -> bool {
        false
    }

    /// The collector's state for `GcStatus`. The default carries the counters
    /// only.
    fn status(&self) -> GcStatusSnapshot {
        GcStatusSnapshot {
            stats: self.stats(),
            ..GcStatusSnapshot::default()
        }
    }

    /// Moves a failed `step` or `urgent` sealed before it failed (the step's
    /// error carries none): the engine applies them at the next cut like any
    /// other, so the output is named by that cut.
    fn take_moved(&mut self) -> Vec<Moved> {
        Vec::new()
    }

    /// The engine's pressure level is `Raised` or `Urgent` (ADR-32; the
    /// space gate paces or holds writes): the collector may run recheck-only
    /// passes. Called before every call into the collector (steps, requested
    /// and urgent passes, dry runs), with the level of the last tick. The
    /// default ignores it.
    fn set_pressure(&mut self, raised: bool) {
        let _ = raised;
    }

    /// The grace of condemned **segments** for the calls that follow, when it
    /// differs from [`GcParams::grace`] (ADR-32 amendment, rule change F3: a
    /// short grace under pressure). `None`: `GcParams::grace` applies to
    /// every object. Map packs, index runs and commit objects always use
    /// `GcParams::grace`. The grace of a segment counts from its own flag.
    /// Called after `set_pressure` and before every call into the collector;
    /// the engine passes `Some` only while the pressure is `Raised` or
    /// `Urgent`. The default ignores it. Not a [`GcParams`] field: the
    /// settings validation refuses a grace below the floor.
    fn set_segment_grace(&mut self, grace: Option<Duration>) {
        let _ = grace;
    }

    /// The engine keeps a reference table (`gc_condemn_on_cut`): count the
    /// entries of the tip root per segment in every mark and report what the
    /// marks pin and condemn (`take_mark_report`). Called once when the
    /// engine opens. The default ignores it.
    fn set_tip_refs(&mut self, on: bool) {
        let _ = on;
    }

    /// Whether the engine judges offers against what the marks report as
    /// live, listed or named (mode `shadow`): only then are those lists built
    /// for every mark. In mode `on` the engine uses the condemned segments
    /// only, and the collector counts the lag-rule witness itself. Called
    /// once when the engine opens, after `set_tip_refs`. The default ignores
    /// it; a collector that does not know the call builds the lists.
    fn set_shadow_judge(&mut self, on: bool) {
        let _ = on;
    }

    /// What the marks did in the last call, once: the mark that began in it
    /// and is still running, and the mark that finished in it. The engine's
    /// reference table snapshots its counts at a mark's start, compares them
    /// with the counts of the finished mark and judges what it condemned. The
    /// default reports nothing.
    fn take_mark_report(&mut self) -> Option<MarkReport> {
        None
    }

    /// Offers segments the engine's reference table found dead (no tip entry
    /// has named them since the cut `since`, and the lag rule holds) for
    /// condemnation without a mark (`gc_condemn_on_cut = on`). An offer is a
    /// hint with no authority: the collector checks it against its own rules
    /// (no pin, nothing a retained FULL names, nothing above the high-water
    /// mark, no compaction output), lists, flags and starts the grace of what
    /// it accepts, and the recheck of a later mark is the only judge of a
    /// delete, exactly as for a segment its own mark condemned. Called under
    /// the coordinator mutex with the map at the tip, right before a step.
    ///
    /// Returns true when the offer was consumed (every segment condemned or
    /// rejected for good: the engine forgets it), false when the collector
    /// cannot take it now (a pass is running, nothing is loaded yet, or the
    /// crash hook stopped it): the engine offers again later. The default
    /// takes nothing and consumes everything.
    fn propose_dead(&mut self, view: &GcView<'_>, dead: &[DeadSince]) -> bool {
        let _ = (view, dead);
        true
    }
}

/// A segment no tip map entry has pointed into since the cut that committed
/// as `since` (the engine's reference table).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DeadSince {
    /// The segment.
    pub seg: SegId,
    /// The commit sequence of the cut in which its entry count reached zero.
    pub since: CommitSeq,
}

/// What the marks of one collector call did, for the engine's reference table
/// ([`Collector::take_mark_report`]).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MarkReport {
    /// The tip a mark pinned its roots at in this call, when that mark is
    /// still running at the end of the call.
    pub started: Option<CommitSeq>,
    /// The marks that finished in this call, in the order they finished
    /// (several when the pass schedule starts one right after another inside
    /// a call).
    pub finished: Vec<MarkFinished>,
}

/// A mark that finished.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MarkFinished {
    /// The entry counts of its tip root.
    pub refs: TipRefs,
    /// The mark pinned its roots in the same call (the engine takes its
    /// snapshot of the counts now: the map cannot change inside a call).
    /// Otherwise the snapshot of its start is already taken.
    pub began_in_call: bool,
    /// What it chose to condemn (`None` for a recheck mark that condemns
    /// nothing).
    pub condemned: Option<MarkCondemned>,
}

/// Map entries per segment of one tip root, counted by hint (the segment a
/// map entry names, not where the chunk's id currently lives).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TipRefs {
    /// The commit sequence of the root that was counted (the mark's first
    /// root, the tip).
    pub tip: CommitSeq,
    /// Segments with at least one entry and their counts, ascending by
    /// segment.
    pub refs: Vec<(SegId, u64)>,
}

/// What one mark decided about segments, for the engine's shadow check.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MarkCondemned {
    /// The tip the mark walked (as [`TipRefs::tip`]).
    pub tip: CommitSeq,
    /// The newly dead segments the mark condemns (at most what the list has
    /// room for), ascending, with the size of each in bytes.
    pub segs: Vec<(SegId, u64)>,
    /// Segments with no map entry hinting at them in the tip root that the
    /// mark nevertheless found live by chunk id (the index's copy of an id
    /// is there): what hint counts cannot see. Includes the ones in
    /// `named`.
    pub live: Vec<SegId>,
    /// Segments the mark found dead that are on the condemned list already.
    pub listed: Vec<SegId>,
    /// Segments a retained root other than the tip names by hint (a retained
    /// FULL or a pin), and the tip does not. An offered segment in it broke
    /// the lag rule.
    pub named: Vec<SegId>,
}

/// The state of the engine's reference table (`gc_condemn_on_cut`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefsState {
    /// The mode is `off`: no table.
    #[default]
    Off,
    /// Recording deltas; no mark has given it a base yet.
    Rebuilding,
    /// Rebased on a mark and consistent with it.
    Ready,
    /// A map transaction did not do what the table predicted (or could not
    /// be predicted); it offers nothing until a mark that began after the
    /// failure repairs it.
    Drifted,
}

/// The engine's reference table and its shadow check (since the process
/// started). Memory only; nothing here is persisted.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct RefsStats {
    /// Where the table is.
    pub state: RefsState,
    /// Segments with at least one map entry.
    pub segments: u64,
    /// Segments with no entry since a cut that have not been offered yet:
    /// the lag (`2 x (retain_last - 1)` cuts) is not over, or they were left
    /// by the 64-per-step cap, a pending re-hint, or a table that is not
    /// `Ready`.
    pub zero_waiting: u64,
    /// Cuts in the table's queue of waiting segments (bounded by twice
    /// `zero_waiting` plus a constant: a pin that holds the offers back
    /// cannot make it grow with its duration).
    pub queue_len: u64,
    /// Segments offered at the last collector step (at most 64; shadow:
    /// counted, never condemned).
    pub ready: u64,
    /// Segments that differed between the table and a mark, summed over the
    /// marks (0 when the table is right).
    pub drift_segments: u64,
    /// Marks that rebased the table.
    pub rebases: u64,
    /// Map transactions whose report differed from the prediction.
    pub report_mismatches: u64,
    /// Segments the shadow check would have offered for condemnation (an
    /// upper bound of what the active stage proposes: it only takes offers
    /// that meet an idle collector).
    pub shadow_would_propose: u64,
    /// Offers made while the collector was between passes.
    pub shadow_offered_idle: u64,
    /// Offers made while a pass was running.
    pub shadow_offered_busy: u64,
    /// Offered segments a later mark (that began at or after the offer)
    /// found dead as well.
    pub shadow_confirmed: u64,
    /// Of those, the ones whose offer met an idle collector before the mark:
    /// the offer would have started the grace earlier (`shadow_lead_ms_*`).
    pub shadow_confirmed_lead: u64,
    /// Sum, over those, of the time between the offer meeting an idle
    /// collector and the mark's condemn, milliseconds: how much earlier the
    /// grace would have started.
    pub shadow_lead_ms_sum: u64,
    /// The largest such lead.
    pub shadow_lead_ms_max: u64,
    /// Confirmed offers that never met an idle collector before the mark
    /// condemned the segment itself: no gain.
    pub shadow_confirmed_no_lead: u64,
    /// Offers such a mark did not condemn because a chunk id in the segment
    /// is live elsewhere than the entries hint: the only class that becomes a
    /// wrong proposal (the recheck stops it). Not counted here when a
    /// retained root names the segment (`shadow_unconfirmed_named`).
    pub shadow_unconfirmed_live: u64,
    /// Offers such a mark did not condemn that fit no other class: the
    /// segment is above the high-water mark, named by a pending re-hint, an
    /// unnamed compaction output, or gone from the listing. A segment a
    /// retained root names is never here (it is counted as named), and
    /// neither is one live by chunk id (`shadow_unconfirmed_live`).
    pub shadow_unconfirmed_kept: u64,
    /// Offers such a mark found still named by a retained root other than
    /// the tip (an older FULL or a pin): the lag rule was broken. Always 0 on a
    /// volume without pins and with a pin that is more than a second old (the
    /// engine withholds offers while a pin exists, from a cache of one second:
    /// in `shadow` an offer in the second after a pin appeared is recorded and
    /// can raise it); anything else is a bug in the table and blocks the active
    /// stage.
    pub shadow_unconfirmed_named: u64,
    /// Offers such a mark did not condemn because the segment was on the
    /// list already.
    pub shadow_unconfirmed_listed: u64,
    /// Offered segments a new map entry pointed into again before a mark
    /// judged them (condemn-on-cut would have flagged them first).
    pub shadow_revived: u64,
    /// Segments a mark condemned while the table knew them as zero but had
    /// not offered them yet (the lag was not over, the 64-per-step cap, a
    /// pending re-hint, or the mark ran in a call without an offer).
    pub shadow_early_by_mark: u64,
    /// Segments the marks condemned that the table did not know (never had
    /// an entry, died by compaction with stale hints, ...).
    pub shadow_missed: u64,
    /// The sizes in bytes of the segments `shadow_confirmed` counts.
    pub shadow_confirmed_bytes: u64,
    /// The sizes in bytes of the segments `shadow_early_by_mark` counts.
    pub shadow_early_bytes: u64,
    /// The sizes in bytes of the segments `shadow_missed` counts.
    pub shadow_missed_bytes: u64,
    /// Over the confirmed offers that had a lead: the segment's size in bytes
    /// times its lead in milliseconds, summed (saturating): the space-time
    /// the grace would have started earlier for.
    pub shadow_lead_byte_ms: u64,
    /// Milliseconds from the table's creation to the first mark that
    /// condemned a segment, if one has.
    pub first_mark_condemn_ms: Option<u64>,
    /// Sum of the time between a segment's count reaching zero and its offer,
    /// milliseconds.
    pub condemn_lag_ms_sum: u64,
    /// The largest such time.
    pub condemn_lag_ms_max: u64,
    /// Offers the lag figures cover.
    pub condemn_lag_count: u64,
    /// For each segment offered while a pass was running, the time between
    /// its offer and the first moment the collector was idle (a proposal is
    /// only taken then): the sum, milliseconds.
    pub idle_wait_ms_sum: u64,
    /// The largest such wait.
    pub idle_wait_ms_max: u64,
    /// Offers that waited and met an idle collector (the figures' count).
    pub idle_wait_count: u64,
    /// Offers made while a pass ran that no idle collector has met yet (and
    /// no mark has judged, no new entry revived).
    pub idle_waiting: u64,
    /// Milliseconds from the table's creation (attach) to the first call
    /// that found a segment ready, if one has.
    pub first_ready_ms: Option<u64>,
    /// Milliseconds from the table's creation to the first segment a
    /// proposal condemned (mode `on`), if one has.
    pub first_proposal_ms: Option<u64>,
    /// Milliseconds from the table's creation to the first delete of a
    /// segment a proposal condemned, if there has been one.
    pub first_proposal_delete_ms: Option<u64>,
    /// Offers the collector consumed (mode `on`): each segment was condemned
    /// or rejected (`GcReclaimStats::proposal_*` say which).
    pub proposals_taken: u64,
    /// Segments left unoffered because a pin exists (the table knows the tip
    /// only): counted once per call that had segments ready.
    pub pin_blocked: u64,
}

/// A snapshot of the collector for `GcStatus`.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct GcStatusSnapshot {
    /// Where the current pass is (`None` is idle).
    pub state: Option<GcState>,
    /// Objects waiting out the grace period.
    pub condemned_pending: u64,
    /// Of those, the segments (a segment may use the short grace under
    /// pressure; packs, runs and commit objects may not).
    pub condemned_segments: u64,
    /// Of those, the segments whose delete waits for a FULL that names the
    /// live copies of their ids (a commit, not time): they cannot be deleted
    /// by waiting out a grace.
    pub condemned_segments_held: u64,
    /// Segments with pending `moved` records.
    pub moved_pending: u64,
    /// The last completed pass.
    pub last_pass: Option<GcPassSummary>,
    /// Counters.
    pub stats: GcStats,
    /// When the last pass finished, milliseconds since the epoch.
    pub last_finished_ms: Option<u64>,
    /// Control calls waiting for a pass on request (`GcControl::run_pass`);
    /// set by the engine wiring, 0 from a collector.
    pub requests: u64,
    /// The short grace of condemned segments in force at the last call, in
    /// milliseconds (`gc_pressure_grace_ms` under pressure); 0 when none is,
    /// the key off included.
    pub segment_grace_ms: u64,
    /// Reclaim latency and pass-kind counters of this process.
    pub reclaim: Box<GcReclaimStats>,
    /// The engine's reference table (set by the engine wiring; `None` from a
    /// collector and when the mode is off).
    pub refs: Option<Box<RefsStats>>,
    /// What the marks cost and where (B2 measurement, `docs/reference/gc.md`).
    pub mark: Box<GcMarkStats>,
}

/// What one mark cost, in real time (not the view's clock) and in calls. All
/// microseconds are wall time of the calls, the `*_us` figures of the stages
/// partition the mark's unit time.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct MarkCosts {
    /// Mark units run.
    pub units: u64,
    /// Microseconds in the units (all stages).
    pub unit_us: u64,
    /// Microseconds in the root set and listings (the first unit).
    pub init_us: u64,
    /// Microseconds walking the nodes of the roots.
    pub nodes_us: u64,
    /// Microseconds in the leaf units (walk and resolve).
    pub leaves_us: u64,
    /// Microseconds sorting the live extents.
    pub finish_us: u64,
    /// Microseconds in the `Hold` stage.
    pub hold_us: u64,
    /// Segment footers read from the store (cache misses).
    pub footer_loads: u64,
    /// Footer lookups answered by the cache.
    pub footer_hits: u64,
    /// Microseconds in the footer loads.
    pub footer_load_us: u64,
    /// `index.get` calls (the per-entry path: 0 with batched lookups).
    pub index_gets: u64,
    /// Microseconds in them and in the batched lookups.
    pub index_get_us: u64,
    /// `index.get_many` calls (one per flush of the mark's pending entries).
    pub index_batches: u64,
    /// Ids asked of them.
    pub index_ids: u64,
    /// Run blocks the batched lookups searched.
    pub index_blocks: u64,
    /// Bytes they read from run files.
    pub index_bytes: u64,
    /// Answers of `get_many` that differed from `get` in the cross-check
    /// mode (`GcConfig::index_cross_check`); any is a bug and fails the mark.
    pub index_mismatch: u64,
    /// `index.get_by_prefix` calls (stale hints).
    pub prefix_lookups: u64,
    /// Microseconds in them.
    pub prefix_us: u64,
    /// Map entries resolved.
    pub entries: u64,
    /// Sealed segments the mark listed.
    pub segments: u64,
    /// The footer cache's bound for this mark, bytes (the largest, in the cumulative figure).
    pub footer_cap_bytes: u64,
    /// The most bytes the footer cache held (the largest, in the cumulative figure).
    pub footer_peak_bytes: u64,
    /// Microseconds in the segment-ordered footer pass (a drain stage).
    pub footers_us: u64,
    /// Microseconds in the id-ordered lookup pass.
    pub resolve_us: u64,
    /// Microseconds in the segment-ordered confirm pass.
    pub confirm_us: u64,
    /// Times the buffers were drained before the walk ended (the memory
    /// bound was reached) plus the final one.
    pub drain_passes: u64,
    /// Entries whose index copy was elsewhere than the hint (confirmed against
    /// the footer of the copy's segment, in segment order).
    pub confirm_records: u64,
    /// The longest unit, microseconds (the largest, in the cumulative figure):
    /// the longest time the coordinator was held.
    pub max_unit_us: u64,
    /// The stage of that unit (0 init, 1 nodes, 2 leaves, 3 finish, 4 hold,
    /// 6 footer pass, 7 lookup pass, 8 confirm pass).
    pub max_unit_stage: u64,
    /// The most bytes the processes' mark buffers held at the end of a unit
    /// (the largest, in the cumulative figure).
    pub buffer_peak_bytes: u64,
}

/// The marks since the process started and the last one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct GcMarkStats {
    /// Marks completed.
    pub marks: u64,
    /// The sums over every mark.
    pub total: MarkCosts,
    /// The last completed mark.
    pub last: MarkCosts,
}

/// How fast reclaim is and which passes did it (since the process started).
/// The recheck lag is the time an object waited after its grace ended until
/// it was deleted: the figure the recheck-only pass shortens.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct GcReclaimStats {
    /// Recheck-only passes completed (`GcConfig::fast_recheck`).
    pub fast_passes: u64,
    /// Passes completed that were not recheck-only (whole, pipelined,
    /// urgent): all passes minus `fast_passes`.
    pub regular_passes: u64,
    /// Segments recheck-only passes deleted.
    pub fast_segments_deleted: u64,
    /// Bytes recheck-only passes freed.
    pub fast_bytes_freed: u64,
    /// Sum, over the objects deleted by any pass kind, of the time between
    /// the end of their grace (the grace their verdict used, and not before
    /// the grace last changed) and their delete, milliseconds.
    pub recheck_lag_ms_sum: u64,
    /// The largest such time, milliseconds.
    pub recheck_lag_ms_max: u64,
    /// Objects the lag figures cover.
    pub recheck_lag_count: u64,
    /// Segments an engine proposal offered ([`Collector::propose_dead`]).
    pub proposals_offered: u64,
    /// Offered segments that were condemned (listed, flagged, grace started).
    pub proposal_condemned: u64,
    /// The sizes in bytes of those.
    pub proposal_condemned_bytes: u64,
    /// Offered segments rejected because a pin exists.
    pub proposal_rejected_pins: u64,
    /// Offered segments rejected because a retained FULL below the lag may
    /// still name them (`since` above the lowest `chain_floor`). The engine's
    /// lag and the collector's rule agree: expected 0; non-zero is a bug.
    pub proposal_rejected_early: u64,
    /// Offered segments rejected for another rule of the collector: named
    /// by a retained commit, above the high-water mark, an unnamed
    /// compaction output, already listed, or gone.
    pub proposal_rejected_kept: u64,
    /// Offered segments left for a mark because the list or the per-call cap
    /// had no room.
    pub proposal_rejected_room: u64,
    /// Calls that failed after they began (the segments were left to the
    /// marks).
    pub propose_errors: u64,
    /// Calls the collector refused because a pass was running or it was not
    /// ready: the engine offered the segments again later. A count of calls
    /// (one per step of a busy collector), not of segments.
    pub proposals_deferred: u64,
    /// Proposed segments a recheck un-condemned (a wrong proposal; it only
    /// costs a list write and a grace).
    pub proposal_uncondemned: u64,
    /// Proposed segments deleted.
    pub proposal_deleted: u64,
    /// The sizes in bytes of the deleted ones.
    pub proposal_deleted_bytes: u64,
    /// Segments the marks themselves condemned (what no proposal had
    /// condemned first).
    pub mark_condemned_segments: u64,
    /// The sizes in bytes of those (the marks' side of the share of proposals
    /// in the condemned bytes).
    pub mark_condemned_bytes: u64,
    /// Proposed segments (still in their grace) that a later mark found named
    /// by a retained root other than the tip: the lag rule broken. Always 0;
    /// the witness in mode `on`, where the `shadow_*` figures are not kept. A
    /// pin made after the proposal can raise it (the pin is such a root).
    pub proposal_named: u64,
    /// Proposal calls that did work (something was offered to a collector that
    /// was idle and the call ran), their summed and longest time in
    /// microseconds (real time, the whole call under the coordinator mutex).
    pub propose_calls: u64,
    /// See `propose_calls`.
    pub propose_us_sum: u64,
    /// See `propose_calls`.
    pub propose_us_max: u64,
    /// The same three figures for the objects recheck-only passes deleted.
    /// The difference to the figures above is every other pass kind,
    /// urgent passes included (an urgent pass in the `open` state judges
    /// with the grace floor, which can be below the grace in force, so its
    /// lag is measured from the floor).
    pub fast_lag_ms_sum: u64,
    /// See `fast_lag_ms_sum`.
    pub fast_lag_ms_max: u64,
    /// See `fast_lag_ms_sum`.
    pub fast_lag_count: u64,
    /// Segment delete verdicts the orphan rule deferred: the segment holds
    /// the id of a copy an entry with a gone hint relies on, and no FULL
    /// below the tip names that copy yet. The evidence reason is distinct from
    /// the `deps` deferral. Counted per verdict (a segment waiting over
    /// several passes counts in each).
    pub orphan_deferrals: u64,
    /// Delete verdicts of segments (the denominator of `orphan_deferrals`):
    /// those that led to a delete and those deferred for a copy that is not
    /// durable yet (`deps` or orphan rule). Counted per verdict.
    pub segment_delete_verdicts: u64,
    /// Marks that ran the `Hold` stage (some orphan copy was pending).
    pub hold_marks: u64,
    /// Footers the `Hold` stage read (one per dead segment per such mark).
    pub hold_footers: u64,
    /// Footers the `Hold` stage could not read: the segment was held for every
    /// pending copy. Expected 0; non-zero is the only sign that the
    /// conservative branch is what keeps a segment.
    pub hold_footer_errors: u64,
    /// Cuts the collector asked the engine for (`cut_wanted`: a deferral a
    /// cut ends), at most one per tip.
    pub cuts_requested: u64,
    /// Segments deleted while their flag was younger, at the start of the
    /// mark that judged them, than the grace floor: the deletes only the
    /// short grace under pressure allowed (`gc_pressure_grace_ms`).
    pub pgrace_deletes: u64,
    /// The sizes in bytes of those.
    pub pgrace_bytes: u64,
    /// The least time in milliseconds between a flag and the start of the
    /// mark that deleted its segment, over `pgrace_deletes` (0 while there
    /// is none). Never below the configured short grace.
    pub pgrace_min_wait_ms: u64,
    /// Segments a recheck un-condemned while their flag was younger than the
    /// grace floor at the mark's start (a short grace that deleted nothing
    /// wrong: the recheck is the judge).
    pub pgrace_uncondemned: u64,
}

/// How the rest of the daemon asks the coordinator for GC work. Implemented by
/// the engine wiring; `Send + Sync`. Never called on a queue thread.
pub trait GcControl: Send + Sync {
    /// Runs a pass (or a dry run) under the coordinator's mutex and returns
    /// its summary. A pass releases the mutex between its steps and waits out
    /// its grace. Blocking; used by the control socket's `Gc`.
    fn run_pass(&self, dry_run: bool) -> Result<GcPassSummary>;

    /// Runs an urgent pass wanting `want_bytes` under the coordinator's mutex;
    /// returns the bytes freed. Blocking; used by the ladder's compact step.
    fn run_urgent(&self, want_bytes: u64) -> Result<u64>;

    /// The collector's state. Non-blocking.
    fn status(&self) -> GcStatusSnapshot;
}

/// The longest S3 object key, in bytes.
const REMOTE_KEY_MAX: usize = 1024;

/// An object key in a backend bucket, such as `segments/<id>`.
///
/// A key is relative and normalised: it is non-empty, at most 1024 bytes,
/// has no leading `/`, no control character (NUL included), no backslash, and
/// no empty, `.` or `..` path segment. A
/// delete built from a key that fails these rules is refused before any
/// request exists.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RemoteKey(String);

impl RemoteKey {
    /// Validates and wraps `key`.
    ///
    /// # Errors
    /// `Invalid` when `key` breaks a rule above.
    pub fn new(key: impl Into<String>) -> Result<Self> {
        let key = key.into();
        let bad = key.is_empty()
            || key.len() > REMOTE_KEY_MAX
            || key.chars().any(|c| c.is_control() || c == '\\')
            || key.split('/').any(|seg| matches!(seg, "" | "." | ".."));
        if bad {
            return Err(Error::Invalid {
                why: "remote key is empty, too long, absolute or not normalised",
            });
        }
        Ok(Self(key))
    }

    /// The key.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The right to send remote deletes, as the lease grants it (plan 02, M14).
///
/// A token, not a closure: the owner's epoch and the end of its validity on
/// its own monotonic clock. It is **depth only**: safety of a remote delete
/// never rests on it, because a process can stall between the check and the
/// send.
///
/// `valid_until` is on the lease owner's clock, and the deleter compares it
/// with the **backend's** clock (`BackendConfig::clock`): the two are the same
/// timeline only while both are `SystemClock` (one shared origin). Any other
/// pair must be built on one clock.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DeleteFence {
    /// The owner epoch that issued the fence.
    pub epoch: Epoch,
    /// `Clock::monotonic` of the owner's clock after which no delete request
    /// and no retry may be sent.
    pub valid_until: Duration,
}

impl DeleteFence {
    /// True while a request may still be sent at monotonic time `now`, with
    /// `margin` (`delete_batch_max`) kept before `valid_until`: no request and
    /// no retry is sent from `valid_until - margin` on. The deleter also
    /// checks, before each request, that `epoch` equals
    /// `AuthorityState::epoch()` and that the fence state is `Live`.
    pub fn permits(&self, now: Duration, margin: Duration) -> bool {
        now < self.valid_until.saturating_sub(margin)
    }
}

/// What a [`RemoteDeleter::delete_batch`] did with each key.
///
/// Every key of the batch is in **exactly one** list.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct DeleteReport {
    /// The backend confirmed the delete.
    pub deleted: Vec<RemoteKey>,
    /// The object was already gone (a 404): a success for GC.
    pub already_gone: Vec<RemoteKey>,
    /// No request was sent for these (the fence expired, or the lease was not
    /// `Live`); GC keeps them condemned.
    pub unsent: Vec<RemoteKey>,
    /// A request was sent and its outcome is unknown. Never resent once the
    /// fence has expired; GC treats the object as possibly deleted.
    pub ambiguous: Vec<RemoteKey>,
}

impl DeleteReport {
    /// True when every key of `keys` is in exactly one list and the report
    /// holds nothing else (the order of the lists is not compared).
    pub fn accounts_for(&self, keys: &[RemoteKey]) -> bool {
        let mut listed: Vec<&RemoteKey> = self
            .deleted
            .iter()
            .chain(&self.already_gone)
            .chain(&self.unsent)
            .chain(&self.ambiguous)
            .collect();
        let mut wanted: Vec<&RemoteKey> = keys.iter().collect();
        listed.sort();
        wanted.sort();
        listed == wanted
    }

    /// The number of keys the report accounts for.
    pub fn total(&self) -> usize {
        self.deleted.len() + self.already_gone.len() + self.unsent.len() + self.ambiguous.len()
    }
}

/// Deletes objects from a backend bucket on behalf of GC (plan 02, M14).
///
/// **Thread:** worker (the GC pass). **Blocks:** yes, network round trips,
/// bounded by the implementation's request timeouts.
pub trait RemoteDeleter: Send + Sync {
    /// Deletes `keys`. The fence is checked immediately before each request
    /// and again before each retry; keys whose request was not sent land in
    /// [`DeleteReport::unsent`].
    ///
    /// # Errors
    /// `Closed` after shutdown. A failure of one key is reported in the
    /// [`DeleteReport`], not as an error: a batch is never abandoned half
    /// accounted for.
    fn delete_batch(&self, fence: &DeleteFence, keys: &[RemoteKey]) -> Result<DeleteReport>;
}

/// The bucket directory a listing reads (the keys GC scans for orphans).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum RemoteDir {
    /// `map/`: map packs.
    Map,
    /// `index/`: index runs.
    Index,
    /// `commits/`: commit objects.
    Commits,
    /// `gc/`: evidence objects.
    Gc,
}

/// One listed object: its key and the size the bucket reports.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RemoteEntry {
    /// The object's key.
    pub key: RemoteKey,
    /// Its size in bytes.
    pub size: u64,
}

/// One page of a listing, ascending by key.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RemotePage {
    /// The objects of the page.
    pub entries: Vec<RemoteEntry>,
    /// The `after` of the next page; `None` on the last one. It must advance.
    pub next: Option<String>,
}

/// Reads the bucket on behalf of GC and the scan (plan 02, M14), so that
/// `lunix-gc` needs neither `lunix-s3` nor `lunix-sync`. `Reaper` and the scan
/// implement it.
///
/// **Thread:** worker (the GC pass). **Blocks:** yes, network round trips,
/// bounded by the implementation's request timeouts.
pub trait RemoteObjects: Send + Sync {
    /// One page of the keys under `dir`, starting after `after` (`None`: from
    /// the start). A listing is a starting point and never proof of absence:
    /// it may lag the bucket.
    ///
    /// # Errors
    /// `Closed` after shutdown; the backend's error for a failed request.
    fn list_page(&self, dir: RemoteDir, after: Option<&str>) -> Result<RemotePage>;

    /// The size of the object `key`: `Some` for a 200, `None` only for an
    /// authenticated 404. Any other answer is an error, never `None`.
    ///
    /// # Errors
    /// `Closed` after shutdown; the backend's error for any answer but 200
    /// and 404.
    fn head(&self, key: &RemoteKey) -> Result<Option<u64>>;
}
