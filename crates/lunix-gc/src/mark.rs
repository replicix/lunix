//! Mark: walk every root of a pinned root set and compute which extents,
//! segments and map packs are live (plan M17 rules 1, 3 and 12).
//!
//! # Roots
//!
//! The root set `R` is pinned when the mark starts and walked exactly: the
//! map roots of GC's retained FULLs ([`retained_fulls`]: every FULL from the
//! lowest `chain_floor` any retained FULL records up to the tip, N12), plus
//! the commits that snapshot, reader and hold pins name (read even when empty, so no GC
//! version can delete a future pin's base). Objects are listed at the same
//! moment; only objects in those listings are ever candidates, so an object
//! created later is never judged by a root set that predates it.
//!
//! # Liveness by chunk id
//!
//! A leaf entry resolves to an extent through its hint when the hint's
//! segment exists and its authenticated footer holds, at exactly that
//! `(off, clen)`, a chunk id that starts with the entry's id prefix; else
//! through the index by prefix (a stale hint left by compaction). The extent
//! that is **live** for a live id is the index's current copy of that id,
//! confirmed against the footer of the copy's segment; an older duplicate is
//! dead. When the index has no usable entry, the hinted extent is live. On a
//! lean volume (`id_len = 0`) the hinted extent of every entry is live
//! (hint-only liveness: there is nothing to resolve a stale hint with).
//!
//! When a hint points into segment `S` but the live copy is in another
//! segment `T`, `S` can only be deleted while `T` is durable: the mark records
//! the highest such `T` per `S` (`deps`, the delete-time index invariant of
//! rule 5). When the hinted segment is already gone there is no `S` to hold
//! the dependency; the copy's segment goes to `orphan_deps`. A copy that a
//! durable FULL does not name yet (above `named_high`, or an unnamed output)
//! is *pending*: the mark then reads the footers of the dead segments and
//! records, per segment that holds the id of a pending copy, the copy's
//! segment (`orphan_holds`), and only those segments wait for it.
//!
//! # Shared subtrees and packs
//!
//! Pack liveness uses a **full** `walk_nodes` of every root (two roots can
//! store the same node in two packs, M5 note). The leaf walk skips every node
//! hash an earlier root already reported, and walks the remaining leaves of a
//! root `leaves_per_unit` at a time through `walk_leaves_skipping` (the other
//! leaves stay in the skip set).
//!
//! # Units and their bounds
//!
//! | unit | work |
//! |---|---|
//! | init | the root set, the pins, four listings (sorted) |
//! | nodes | one full `walk_nodes` of one root: one callback per stored node (interior nodes are resident in the map) |
//! | leaves | at most `leaves_per_unit` new leaves (`× fanout` entries) walked and buffered by segment, plus one skip-set lookup per leaf of the root during the traversal |
//! | footers (drain) | `UNIT_POINTS` of work: the footers of the next segments (read together, [`crate::footers::PREFETCH_THREADS`] at a time) and their buffered entries joined with them; a stale hint is buffered by prefix (1 point), 1 000 when it cannot be |
//! | resolve (drain) | one slice of at most `resolve_batch` ids in id order, cut to `SLICE_BYTES` of planned index reads (`plan_bytes`): one `get_many`, the decisions |
//! | stale (drain) | one slice of stale hints (at most 8 192) in prefix order: one `get_by_prefixes`; a hint with one candidate becomes a confirm record, the rest are decided at once |
//! | confirm (drain) | `UNIT_POINTS` of work: the footers of the copies' segments and the confirm records |
//! | finish | sort and deduplicate the live extents of segments until `finish_per_unit` extents are done (a segment is at most 16 MiB of extents) |
//!
//! # Resolving in id order (P2)
//!
//! The walk yields entries in chunk order, the index is sorted by id, and a
//! footer is per segment. The mark therefore buffers: **refs by segment** (56
//! bytes), a **footer pass** that reads each segment's footer once and moves
//! each ref to an **id bucket** (the first bits of the id; 56 bytes), a
//! **lookup pass** that takes `resolve_batch` entries at a time from the
//! buckets in id order (contiguous in the id space, so each run is read once
//! per pass, front to back) and a **confirm pass** for the entries whose index
//! copy is not the hint (72 bytes, by the copy's segment: the footer of the
//! copy's segment is read once, in segment order, not per entry in random id
//! order). The buffers are blocks counted against `GcConfig::mark_mem_bytes`
//! (one budget for the process, see `buffer.rs`); at the bound the mark drains
//! (footers, lookups, stale lookups, confirms) what it holds and goes on, so memory is bounded
//! and time grows by one more pass over the index per bound's worth of entries.
//! The decision per entry is the one of the per-entry path (`resolve_batch`
//! 0): only the order of the calls, and the instant each index read happens,
//! differ. Everything buffered is resolved before the segments of `Finish` are
//! listed (`begin_finish`), and `finish` fails the mark when it was not.
//!
//! # Memory
//!
//! The live-extent set is a **sorted vector per segment** of [`LiveExtent`]
//! (24 bytes per live extent: the hint and the first chunk number that
//! references it, for compaction's LBA ordering). Beyond it a mark holds the
//! node hashes of the roots (32 bytes per stored node), one unit of leaf
//! entries, the entry buffers (bounded by `mark_mem_bytes`), the per-segment
//! totals and a small footer cache.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::{Commit, Full, MapRoot};
use lunix_format::index_run::BLOCK_LEN;
use lunix_format::node::DataEntry;
use lunix_format::{ChunkId, CommitSeq, Hint, IdLen, IdPrefix, PackId, SegId};
use lunix_iface::gc::GcView;
use lunix_iface::index::{IndexedChunk, RunRef};
use lunix_iface::map::{entry_hint, NodeHash};
use lunix_iface::store::{CommitInfo, PackInfo, SegmentInfo};
use lunix_iface::{Error, ErrorKind, Result};

use crate::buffer::{self, Blocks};
use crate::config::GcConfig;
use crate::footers::{CacheBytes, FooterCache, FooterIndex, EXTENT_BYTES, SLOT_COST};

#[cfg(test)]
thread_local! {
    /// Per test thread: the mark leaves the pin roots out of its root set
    /// (the negative control of the unfiltered proposal oracle).
    pub(crate) static DROP_PIN_ROOTS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Test-only: leaves the pin roots out of the root set while alive.
#[cfg(test)]
pub(crate) struct DropPinRoots;

#[cfg(test)]
impl DropPinRoots {
    pub(crate) fn on() -> Self {
        DROP_PIN_ROOTS.with(|c| c.set(true));
        Self
    }
}

#[cfg(test)]
impl Drop for DropPinRoots {
    fn drop(&mut self) {
        DROP_PIN_ROOTS.with(|c| c.set(false));
    }
}

/// Ways the finish ordering of the mark could be wrong (tests only): the
/// checks of `begin_finish` and `finish` must turn each into an error.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FinishMutant {
    None,
    /// `Finish` starts without draining the buffered entries (the check of
    /// `begin_finish` must refuse).
    SkipFinalDrain,
    /// The segment snapshot of `Finish` is taken, then the entries are
    /// resolved (the check of `finish` must refuse).
    DrainAfterSnapshot,
    /// The last entry of every lookup slice is dropped (a slice border off by
    /// one).
    SliceBorder,
    /// The confirm pass drops its records.
    ConfirmDropped,
    /// The confirm pass keeps the live copy and forgets the dependency of the
    /// hinted segment on it.
    DepDropped,
    /// The last record of every stale-hint slice is dropped.
    StaleSliceBorder,
    /// The stale pass keeps the candidates' extents and forgets the records
    /// that found none (the fallback that keeps the hinted segment).
    StaleFallbackDropped,
    /// A lookup slice has no byte bound: it takes buckets up to the id cap.
    SliceUnbounded,
    /// A bucket cut by key range loses the ids it cut off.
    CutTailDropped,
}

#[cfg(test)]
thread_local! {
    pub(crate) static FINISH_MUTANT: std::cell::Cell<FinishMutant> =
        const { std::cell::Cell::new(FinishMutant::None) };
}

/// One root of a mark.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Root {
    /// The commit.
    pub seq: CommitSeq,
    /// Its map root.
    pub root: MapRoot,
}

/// A live extent and the lowest chunk number (in walk order) that reaches it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LiveExtent {
    /// Where it is.
    pub hint: Hint,
    /// A chunk number that references it (compaction orders by it).
    pub ci: u64,
}

/// The result of a mark.
#[derive(Clone, Debug, Default)]
pub struct Liveness {
    /// The pinned root set, in walk order.
    pub roots: Vec<Root>,
    /// Commits pins name.
    pub pinned: BTreeSet<CommitSeq>,
    /// What [`PinSource::add_generation`](lunix_iface::store::PinSource::add_generation)
    /// said before the roots were read: the backend add's holds as this mark
    /// saw them. A delete judged while the source says another value is judged
    /// by a mark that predates the holds.
    pub add_gen: Option<u64>,
    /// Live extents per segment, sorted by offset, one per hint.
    pub live: BTreeMap<SegId, Vec<LiveExtent>>,
    /// Live bytes (sum of `clen` of the live extents) per segment, only
    /// segments with a live extent.
    pub seg_live: BTreeMap<SegId, u64>,
    /// Packs holding a node of some root.
    pub live_packs: BTreeSet<PackId>,
    /// For a segment that hints point into while the live copy of the id is
    /// elsewhere: the segments holding such copies.
    pub deps: BTreeMap<SegId, BTreeSet<SegId>>,
    /// Segments holding the live copy of an entry whose hinted segment no
    /// longer exists (a re-hint lost at a restart, the source deleted). No
    /// segment's `deps` records them, so the delete rule holds every segment
    /// delete while one of them is not yet durable.
    pub orphan_deps: BTreeSet<SegId>,
    /// `orphan_deps` by the hinted segment that could not carry the
    /// dependency (gone, or without the id at the hint): the segments holding
    /// the live copies of its entries.
    pub orphan_hints: BTreeMap<SegId, BTreeSet<SegId>>,
    /// For a segment without a live extent whose footer holds the chunk id of
    /// a *pending* orphan copy (the copy's segment is above the `named_high`
    /// the mark was given, or an unnamed output): the segments holding those
    /// copies. The delete rule of `deps`, for the one segment that can still
    /// be the only durable holder of the id.
    pub orphan_holds: BTreeMap<SegId, BTreeSet<SegId>>,
    /// The mark ran the `Hold` stage (some orphan copy was pending), the
    /// footers it read, and the footers that could not be read (those
    /// segments are held for every pending copy).
    pub hold_ran: bool,
    /// See `hold_ran`.
    pub hold_footers: u64,
    /// See `hold_ran`.
    pub hold_failed: u64,
    /// Segments holding a live extent that no confirmed index entry names
    /// (compaction could not relocate it, so they are no candidates).
    pub unindexed: BTreeSet<SegId>,
    /// Entries that resolved to no extent at all (already unreadable).
    pub unresolved: u64,
    /// Segments the listing does not have that an unresolved entry may live in:
    /// the hinted segment and every index candidate no footer confirmed. The
    /// collector forgets none of them.
    pub unresolved_missing: BTreeSet<SegId>,
    /// Live extents in total.
    pub live_count: u64,
    /// Sealed segments when the mark started (ascending).
    pub segments: Vec<SegmentInfo>,
    /// Sealed map packs when the mark started (ascending).
    pub packs: Vec<PackInfo>,
    /// Index run files when the mark started (ascending).
    pub runs: Vec<RunRef>,
    /// Commit objects when the mark started (ascending).
    pub commits: Vec<CommitInfo>,
    /// When the mark started, on the view's monotonic clock.
    pub started: Duration,
    /// Map entries per segment, by hint, of the first root (the tip): what
    /// the engine's reference table is checked against. One count per
    /// segment with an entry; the other roots are not counted.
    pub tip_refs: BTreeMap<SegId, u64>,
    /// What the mark cost, where (real time; B2 measurement).
    pub costs: lunix_iface::gc::MarkCosts,
    /// The segments hinted at by the entries of the other roots (retained
    /// FULLs and pins; `GcConfig::tip_refs` only). Leaves a root shares with
    /// an earlier root are skipped by the walk, so a segment named only
    /// through shared leaves is in `tip_refs`, not here. The engine's shadow
    /// check asserts that no offered segment is in it.
    pub older_refs: BTreeSet<SegId>,
    /// The object ids (raw) the FULLs of **every pin** name: new segments, map
    /// packs, index packs and the root pack. Filled only with a remote half
    /// ([`RemoteMark::pin_names`], K3): the objects a window or `Unpublished`
    /// FULL names are kept whatever the retained set says, and they come from
    /// the same `PinSource::roots()` read as the mark's roots (R17).
    pub pin_names: BTreeSet<u64>,
    /// The segments of an earlier epoch (below [`RemoteMark::tip_hints_below`])
    /// that an entry of the **tip root** hints into, with the footer's answer
    /// for one sampled entry of each (K4, FZ-R1). Filled only with a remote
    /// half and only by a mark that ran to its end.
    pub tip_hinted: Vec<crate::remote::vouch::TipHint>,
}

/// What a mark records for the remote half (K3, K4). The default records
/// nothing, so a collector without a half marks exactly as in phase 1.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct RemoteMark {
    /// Record the names of every pinned FULL ([`Liveness::pin_names`]).
    pub pin_names: bool,
    /// Record the tip root's hints into segments of an epoch below this one
    /// ([`Liveness::tip_hinted`]); `None` records none.
    pub tip_hints_below: Option<u64>,
}

impl Liveness {
    /// Live bytes of `seg` (0 when nothing in it is live).
    pub fn live_bytes(&self, seg: SegId) -> u64 {
        self.seg_live.get(&seg).copied().unwrap_or(0)
    }

    /// The live extents of `seg`, by offset.
    pub fn live_in(&self, seg: SegId) -> &[LiveExtent] {
        self.live.get(&seg).map_or(&[], Vec::as_slice)
    }

    /// The size of a listed segment.
    pub fn segment_size(&self, seg: SegId) -> Option<u64> {
        let i = self.segments.binary_search_by_key(&seg, |x| x.seg).ok()?;
        self.segments.get(i).map(|x| x.size_bytes)
    }

    /// The size of a listed pack.
    pub fn pack_size(&self, pack: PackId) -> Option<u64> {
        let i = self.packs.binary_search_by_key(&pack, |x| x.pack).ok()?;
        self.packs.get(i).map(|x| x.size_bytes)
    }

    /// A listed run.
    pub fn run(&self, run: lunix_format::RunId) -> Option<RunRef> {
        let i = self.runs.binary_search_by_key(&run, |x| x.id).ok()?;
        self.runs.get(i).copied()
    }

    /// The size of a listed commit object.
    pub fn commit_size(&self, seq: CommitSeq) -> Option<u64> {
        let i = self.commits.binary_search_by_key(&seq, |x| x.seq).ok()?;
        self.commits.get(i).map(|x| x.size_bytes)
    }

    /// Bytes of the live-extent set.
    pub fn live_set_bytes(&self) -> usize {
        usize::try_from(self.live_count)
            .unwrap_or(usize::MAX)
            .saturating_mul(std::mem::size_of::<LiveExtent>())
    }

    /// Total live bytes.
    pub fn total_live(&self) -> u64 {
        self.seg_live.values().sum()
    }

    /// Heap beyond the live-extent set.
    pub(crate) fn heap_bytes(&self) -> usize {
        (self.live.len()
            + self.seg_live.len()
            + self.deps.len()
            + self.orphan_deps.len()
            + self.orphan_hints.len()
            + self.orphan_holds.len()
            + self.unindexed.len()
            + self.unresolved_missing.len()
            + self.tip_refs.len()
            + self.older_refs.len()
            + self.pin_names.len()
            + self.tip_hinted.len())
            * 48
            + self.live_packs.len() * 32
            + self.segments.capacity() * std::mem::size_of::<SegmentInfo>()
            + self.packs.capacity() * std::mem::size_of::<PackInfo>()
            + self.runs.capacity() * std::mem::size_of::<RunRef>()
            + self.commits.capacity() * std::mem::size_of::<CommitInfo>()
    }
}

/// The lowest `chain_floor` any retained FULL of the view records (the tip's
/// own floor when the view retains none).
pub fn keep_floor(view: &GcView<'_>) -> CommitSeq {
    view.retained
        .iter()
        .filter_map(|c| match c {
            Commit::Full(f) => Some(f.chain_floor),
            _ => None,
        })
        .chain(std::iter::once(view.tip.chain_floor))
        .min()
        .unwrap_or(view.tip.chain_floor)
}

/// GC's retained set (N12, option (b), lead decision of 2026-11-14): every
/// FULL from [`keep_floor`] up to the tip, ascending. These are roots and
/// what they name is never condemned, so after an offline `fsck --repair
/// --truncate-tip` the predecessor's own retained window is complete (both
/// its roots readable, every object it names present).
///
/// The view carries the commits from the tip's `chain_floor` up; the ones
/// below are read from the commit store, walking down from the tip's
/// `chain_floor`. A missing commit ends that walk (after a truncation the
/// floor commit's own floor may already be gone: nothing below it can be
/// kept); a commit that exists but does not open fails the call.
///
/// # Errors
/// Store and codec errors other than `NotFound`.
pub fn retained_fulls(view: &GcView<'_>) -> Result<Vec<Full>> {
    let mut out: Vec<Full> = view
        .retained
        .iter()
        .filter_map(|c| match c {
            Commit::Full(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    let have: BTreeSet<CommitSeq> = out.iter().map(|f| f.common.commit_seq).collect();
    let low = keep_floor(view);
    let mut seq = view.tip.chain_floor;
    // A commit that was not read yet (`Busy`: the memo asked for it) does not
    // end the walk: the rest is asked for too, so a cold memo fills in one
    // pass, and the call fails at the end (S15).
    let mut unread: Option<Error> = None;
    while seq > low {
        seq = CommitSeq(seq.0 - 1);
        if have.contains(&seq) {
            continue;
        }
        let bytes = match view.commits.get(seq) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) if e.kind() == ErrorKind::Busy => {
                unread.get_or_insert(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Commit::Full(f) = view.commit_codec.open_commit(seq, &bytes)? {
            out.push(f);
        }
    }
    if let Some(e) = unread {
        return Err(e);
    }
    out.sort_by_key(|f| f.common.commit_seq);
    Ok(out)
}

/// Reads the root set: GC's retained FULLs ([`retained_fulls`]), then the
/// pinned commits.
///
/// # Errors
/// `Invalid` when the view retains no FULL; a retained FULL below the tip's
/// `chain_floor` that exists but does not open, or a pin whose commit cannot
/// be read or is not a FULL, fails the mark (GC never runs past a root it
/// cannot resolve).
pub fn root_set(view: &GcView<'_>) -> Result<(Vec<Root>, BTreeSet<CommitSeq>)> {
    let (roots, pinned, _) = root_set_named(view, false)?;
    Ok((roots, pinned))
}

/// [`root_set`], and with `names` the raw ids every **pinned** FULL names
/// (K3: also those of a pin whose FULL is retained).
pub(crate) fn root_set_named(
    view: &GcView<'_>,
    names: bool,
) -> Result<(Vec<Root>, BTreeSet<CommitSeq>, BTreeSet<u64>)> {
    if !view.retained.iter().any(|c| matches!(c, Commit::Full(_))) {
        return Err(Error::invalid("the view retains no FULL commit"));
    }
    let mut roots: Vec<Root> = retained_fulls(view)?
        .iter()
        .map(|f| Root {
            seq: f.common.commit_seq,
            root: f.map_root,
        })
        .collect();
    if roots.is_empty() {
        return Err(Error::invalid("the view retains no FULL commit"));
    }
    // The tip first: later roots mostly share its subtrees.
    roots.sort_by_key(|r| std::cmp::Reverse(r.seq));
    let mut pinned = BTreeSet::new();
    let mut pin_names = BTreeSet::new();
    // As in `retained_fulls`: an unread pinned commit does not stop the
    // others from being asked for (S15).
    let mut unread: Option<Error> = None;
    for pin in view.pins.roots()? {
        pinned.insert(pin.commit_seq);
        // Test control: the commit stays, its map is not a root.
        #[cfg(test)]
        if DROP_PIN_ROOTS.with(std::cell::Cell::get) {
            continue;
        }
        if roots.iter().any(|r| r.seq == pin.commit_seq) {
            continue;
        }
        let bytes = match view.commits.get(pin.commit_seq) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::Busy => {
                unread.get_or_insert(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        match view.commit_codec.open_commit(pin.commit_seq, &bytes)? {
            Commit::Full(f) => {
                if names {
                    pin_names.extend(
                        f.new_segments
                            .iter()
                            .chain(&f.map_packs)
                            .chain(&f.index_packs)
                            .chain(f.map_root.pack.iter())
                            .map(|id| id.raw()),
                    );
                }
                roots.push(Root {
                    seq: pin.commit_seq,
                    root: f.map_root,
                });
            }
            _ => {
                return Err(Error::Unsupported {
                    what: "a pin on a commit that is not a FULL",
                })
            }
        }
    }
    if let Some(e) = unread {
        return Err(e);
    }
    Ok((roots, pinned, pin_names))
}

#[derive(Debug)]
enum Stage {
    Init,
    Nodes,
    Leaves {
        new_leaves: Vec<NodeHash>,
        next: usize,
        root_hashes: Vec<NodeHash>,
    },
    Finish {
        segs: Vec<SegId>,
        next: usize,
    },
    /// Footers of the dead segments, read for the pending orphan ids.
    Hold {
        segs: Vec<SegId>,
        next: usize,
    },
    /// The footers of the segments the tip root hints into (K4).
    TipHints {
        segs: Vec<SegId>,
        next: usize,
    },
    Done,
}

/// A map entry whose footer id is known and whose index copy is not yet: the
/// mark resolves these in id order, slice by slice (`ChunkIndex::get_many`).
///
/// **Cross-step invariant (B2 review M4):** while a mark holds pending
/// entries no segment is deleted, no index entry is retired or relocated: the
/// deletes and the compaction are later phases of the same pass, a proposal is
/// refused during a pass, and an abort drops the `Mark` with its pending
/// entries. What may change between filling and resolving, which now spans
/// the whole walk (P2), is what a cut does (new ids, a new copy of an id, runs
/// persisted and merged): every answer is one `get` could have given at some
/// instant of the mark. All buffers are drained in the mark's own units, before
/// the `Nodes -> Finish` transition (`begin_finish`), so `Mark::run`, the
/// synchronous urgent pass, a dry run and fsck's `liveness` resolve too.
#[derive(Clone, Copy, Debug)]
struct Pending {
    id: ChunkId,
    hint: Hint,
    ci: u64,
}

/// A map entry whose segment is not yet looked up in its footer (the segment
/// is the key of the list it sits in): 56 bytes.
#[derive(Clone, Copy, Debug)]
struct RefRec {
    ci: u64,
    prefix: IdPrefix,
    off: u32,
    clen: u32,
}

/// A stale hint (the footer of its segment does not hold its id at the hint,
/// or the segment is gone): resolved by prefix in the stale pass, in prefix
/// order, by one `get_by_prefixes` per slice: 64 bytes.
#[derive(Clone, Copy, Debug)]
struct StaleRec {
    prefix: IdPrefix,
    hint: Hint,
    ci: u64,
}

/// A slice of stale hints with the candidates the index gave for each, being
/// confirmed against footers.
#[derive(Debug, Default)]
struct StaleCur {
    work: Vec<(StaleRec, Vec<IndexedChunk>)>,
    pos: usize,
}

/// An entry whose index copy differs from its hint: the copy is confirmed
/// against the footer of its segment (the key of the list it sits in), in
/// segment order (P2 review M2): 80 bytes. `stale`: the entry's hint is a
/// stale one (the footer of its segment does not hold the id, or the segment
/// is gone) and `copy` is the only candidate the prefix lookup gave; the
/// outcome is that of `stale_decide`, not of `decide`.
#[derive(Clone, Copy, Debug)]
struct ConfRec {
    id: ChunkId,
    copy: Hint,
    hint: Hint,
    ci: u64,
    stale: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DrainMode {
    /// Segment-ordered footer pass: refs -> id buckets.
    Footers,
    /// Lookups in id order: id buckets -> live, or confirm records.
    Resolve,
    /// Stale hints in prefix order: one `get_by_prefixes` per slice, then the
    /// candidates confirmed (the per-entry `stale` decision for each record).
    Stale,
    /// Segment-ordered confirm pass: confirm records -> live.
    Confirm,
}

/// The segment whose refs the footer pass is in the middle of.
#[derive(Debug)]
struct FootCur {
    seg: SegId,
    list: Blocks<RefRec>,
    footer: Option<Arc<FooterIndex>>,
    /// Records taken from `list` and not yet judged (a unit ended early).
    carry: Vec<RefRec>,
}

/// The segment whose confirms the confirm pass is in the middle of.
#[derive(Debug)]
struct ConfCur {
    list: Blocks<ConfRec>,
    footer: Option<Arc<FooterIndex>>,
}

/// The stages that empty the buffers; the last of `modes` runs.
#[derive(Debug, Default)]
struct Drain {
    modes: Vec<DrainMode>,
    foot: Option<FootCur>,
    conf: Option<ConfCur>,
    /// First id bucket not yet empty.
    bucket: usize,
    /// First stale bucket not yet empty.
    stale_bucket: usize,
    /// The slice of stale hints whose candidates are being confirmed.
    stale_cur: Option<StaleCur>,
}

/// Work points a drain unit may do: a record is 1, a footer load 400, a
/// per-entry stale lookup 1 000. 16 384 points are about 2-10 ms warm and
/// stay under 30 ms with a disk at 0.5 ms a read.
const UNIT_POINTS: u64 = 16_384;
/// A drain unit also stops after this long (a busy disk makes a point dear).
const UNIT_TIME: std::time::Duration = std::time::Duration::from_millis(30);
const LOAD_POINTS: u64 = 400;
/// A round of footer reads (up to 32 at once).
const ROUND_POINTS: u64 = 8_192;
/// Index bytes one lookup slice may plan to read (see `plan_bytes`).
const SLICE_BYTES: u64 = 4 << 20;
// A lossless widening (`From` is not const).
const BLOCK_LEN_U64: u64 = BLOCK_LEN as u64;
/// What one id may cost when it is alone in its index blocks: a read window of
/// the index bridges up to 32 blocks between two needed ones (`WINDOW_GAP`),
/// so an id can pull 33 blocks of one run.
const SPARSE_ID_BYTES: u64 = 33 * BLOCK_LEN_U64;
/// Entries of a walk one unit buffers (about 8 ms with random segments).
/// (7 in the tests, so that every test crosses chunk borders).
const DIST_CHUNK: usize = if cfg!(test) { 7 } else { 16_384 };
const STALE_POINTS: u64 = 1_000;
/// A stale hint of the stale pass: its share of the slice's index reads and of
/// the decision (a per-entry lookup, `STALE_POINTS`, is the unbatched cost).
const STALE_BATCHED_POINTS: u64 = 2;

/// A resumable mark.
#[derive(Debug)]
pub(crate) struct Mark {
    cfg: GcConfig,
    stage: Stage,
    root_idx: usize,
    /// Node hashes of the roots already walked.
    seen: HashSet<NodeHash>,
    /// `seen` plus the not-yet-walked leaves of the current root.
    skip: HashSet<NodeHash>,
    refs: Vec<(u64, DataEntry)>,
    /// Entries of `refs` already buffered.
    refs_pos: usize,
    /// Entries of the walk, by the segment their hint names, waiting for its
    /// footer (arrival order, so the lowest `ci` first).
    seg_refs: BTreeMap<SegId, Blocks<RefRec>>,
    seg_refs_n: usize,
    /// Entries with a footer id waiting for the batched index lookup, by the
    /// first bits of the id (see [`Pending`]).
    id_buckets: Vec<Blocks<Pending>>,
    id_bits: u32,
    pending_n: usize,
    /// Entries whose index copy differs from the hint, by the copy's segment.
    confs: BTreeMap<SegId, Blocks<ConfRec>>,
    confs_n: usize,
    /// Stale hints by the first bits of their prefix (as `id_buckets`).
    stale_buckets: Vec<Blocks<StaleRec>>,
    stale_n: usize,
    drain: Option<Drain>,
    /// Bytes of this mark's buffers (the sum over its lists, kept running).
    own_bytes: usize,
    /// The most index bytes one lookup slice read, and its longest `get_many`
    /// (microseconds): logged once when the mark finishes.
    slice_max_bytes: u64,
    slice_max_us: u64,
    /// An error ended the mark: it stays ended.
    failed: bool,
    footers: FooterCache,
    existing: BTreeSet<SegId>,
    out: Liveness,
    /// The tip the roots were pinned at, until the collector takes it.
    init_tip: Option<CommitSeq>,
    /// The highest id a durable FULL is known to name when the mark began
    /// (`u64::MAX`: every copy counts as durable).
    named_high: u64,
    /// The unnamed compaction outputs when the mark began.
    outputs: BTreeSet<SegId>,
    /// Chunk ids whose index copy is a pending orphan copy, with the copy's
    /// segment.
    orphan_ids: BTreeMap<ChunkId, SegId>,
    /// Copies of ids dropped because `orphan_ids` is full: every dead segment
    /// is held for them (the old global hold, bounded memory).
    orphan_overflow: BTreeSet<SegId>,
    /// `MAX_ORPHAN_IDS` (a field so a test can lower it).
    max_orphan_ids: usize,
    /// What the mark records for the remote half (default: nothing).
    remote: RemoteMark,
    /// One sampled entry of the tip root per segment of an earlier epoch
    /// (K4): the hint and the entry's id prefix.
    tip_samples: BTreeMap<SegId, (Hint, IdPrefix)>,
}

/// Pending orphan ids a mark keeps (about 100 bytes each). Beyond it the
/// copies' segments are held for every dead segment instead.
const MAX_ORPHAN_IDS: usize = 1 << 16;

/// Footers read per unit of the `Hold` stage.
const HOLD_FOOTERS_PER_UNIT: usize = 32;

impl Drop for Mark {
    fn drop(&mut self) {
        buffer::mark_registered(false);
    }
}

impl Mark {
    /// A mark. `named_high` and `outputs` are the collector's durability
    /// facts: an orphan copy in a segment above `named_high` or in `outputs`
    /// is pending and makes the segments holding its id wait. Pass
    /// `u64::MAX` and an empty set when no delete is judged.
    pub(crate) fn new(cfg: GcConfig, named_high: u64, outputs: BTreeSet<SegId>) -> Self {
        buffer::mark_registered(true);
        Self {
            named_high,
            outputs,
            orphan_ids: BTreeMap::new(),
            orphan_overflow: BTreeSet::new(),
            max_orphan_ids: MAX_ORPHAN_IDS,
            remote: RemoteMark::default(),
            tip_samples: BTreeMap::new(),
            footers: FooterCache::new(CacheBytes::new(cfg.footer_cache_bytes)),
            cfg,
            stage: Stage::Init,
            root_idx: 0,
            seen: HashSet::new(),
            skip: HashSet::new(),
            refs: Vec::new(),
            refs_pos: 0,
            seg_refs: BTreeMap::new(),
            seg_refs_n: 0,
            id_buckets: Vec::new(),
            id_bits: 0,
            pending_n: 0,
            confs: BTreeMap::new(),
            confs_n: 0,
            stale_buckets: Vec::new(),
            stale_n: 0,
            drain: None,
            own_bytes: 0,
            slice_max_bytes: 0,
            slice_max_us: 0,
            failed: false,
            existing: BTreeSet::new(),
            out: Liveness::default(),
            init_tip: None,
        }
    }

    /// Records what the remote half needs (K3, K4). Call before the first
    /// unit.
    pub(crate) fn with_remote(mut self, remote: RemoteMark) -> Self {
        self.remote = remote;
        self
    }

    /// The tip the mark pinned its roots at, once, after the unit that did it.
    pub(crate) fn take_init_tip(&mut self) -> Option<CommitSeq> {
        self.init_tip.take()
    }

    /// The result, once the mark is done.
    pub(crate) fn into_liveness(mut self) -> Liveness {
        std::mem::take(&mut self.out)
    }

    /// Cross-check mismatches counted so far: read when the mark fails, so
    /// the status still shows them (`after_mark` never runs for it).
    pub(crate) fn index_mismatch(&self) -> u64 {
        self.out.costs.index_mismatch
    }

    /// Bytes of the entry buffers (blocks held, counted against the process
    /// budget `GcConfig::mark_mem_bytes`).
    pub(crate) fn buffer_bytes(&self) -> usize {
        self.own_bytes
    }

    /// Entries held in the buffers.
    fn buffered_len(&self) -> usize {
        self.seg_refs_n + self.pending_n + self.confs_n + self.stale_n
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let batch = match &self.stage {
            Stage::Leaves {
                new_leaves,
                root_hashes,
                ..
            } => (new_leaves.capacity() + root_hashes.capacity()) * 32,
            Stage::Finish { segs, .. }
            | Stage::Hold { segs, .. }
            | Stage::TipHints { segs, .. } => segs.capacity() * 8,
            _ => 0,
        };
        (self.seen.capacity() + self.skip.capacity()) * 40
            + self.refs.capacity() * std::mem::size_of::<(u64, DataEntry)>()
            + self.buffer_bytes()
            + self
                .drain
                .as_ref()
                .and_then(|d| d.stale_cur.as_ref())
                .map_or(0, |c| {
                    c.work.capacity() * std::mem::size_of::<(StaleRec, Vec<IndexedChunk>)>()
                        + c.work
                            .iter()
                            .map(|(_, v)| v.capacity() * std::mem::size_of::<IndexedChunk>())
                            .sum::<usize>()
                })
            + self.footers.heap_bytes()
            + self.existing.len() * 24
            + (self.orphan_ids.len() + self.orphan_overflow.len()) * 100
            + batch
            + self.out.heap_bytes()
    }

    /// Adds the walked batch of the tip root to `out.tip_refs`, by hint. No
    /// root was walked before the tip, so every leaf of it is reported here.
    /// Neighbouring chunks mostly name one segment: runs are summed first.
    fn count_tip_refs(&mut self) {
        let mut run: Option<(SegId, u64)> = None;
        for (_, e) in &self.refs {
            run = match run {
                Some((seg, n)) if seg == e.seg => Some((seg, n + 1)),
                Some((seg, n)) => {
                    *self.out.tip_refs.entry(seg).or_default() += n;
                    Some((e.seg, 1))
                }
                None => Some((e.seg, 1)),
            };
        }
        if let Some((seg, n)) = run {
            *self.out.tip_refs.entry(seg).or_default() += n;
        }
    }

    /// Adds the segments the walked batch of a root after the tip names to
    /// `out.older_refs`, by hint.
    fn note_older_refs(&mut self) {
        let mut last: Option<SegId> = None;
        for (_, e) in &self.refs {
            if last != Some(e.seg) {
                self.out.older_refs.insert(e.seg);
                last = Some(e.seg);
            }
        }
    }

    /// A drain stage is running (the buffered entries are being resolved).
    pub(crate) fn drain_active(&self) -> bool {
        self.drain.is_some()
    }

    /// Segments that hold buffered refs (tests).
    #[cfg(test)]
    pub(crate) fn segments_buffered(&self) -> usize {
        self.seg_refs.len()
    }

    /// Entries held in the buffers (tests).
    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.buffered_len()
    }

    /// When the mark began on the view's clock, once its first unit ran
    /// (`None` before: the roots are not pinned yet).
    pub(crate) fn started(&self) -> Option<Duration> {
        (!matches!(self.stage, Stage::Init)).then_some(self.out.started)
    }

    /// Does one unit of work. Returns `true` when the mark is complete.
    pub(crate) fn unit(&mut self, view: &GcView<'_>) -> Result<bool> {
        if self.failed {
            return Err(Error::Corrupt {
                what: "gc mark",
                detail: "the mark already failed",
            });
        }
        let which = match (&self.drain, &self.stage) {
            (Some(d), _) => match d.modes.last() {
                Some(DrainMode::Footers) => 6,
                Some(DrainMode::Resolve | DrainMode::Stale) => 7,
                _ => 8,
            },
            (None, Stage::Init) => 0,
            (None, Stage::Nodes) => 1,
            (None, Stage::Leaves { .. }) => 2,
            (None, Stage::Finish { .. }) => 3,
            (None, Stage::Hold { .. } | Stage::TipHints { .. }) => 4,
            (None, Stage::Done) => 5,
        };
        let t0 = std::time::Instant::now();
        let r = self.unit_inner(view);
        self.failed = r.is_err();
        let us = micros(t0);
        let fs = self.footers.stats();
        let c = &mut self.out.costs;
        c.units += 1;
        c.unit_us = c.unit_us.saturating_add(us);
        let slot = match which {
            0 => &mut c.init_us,
            1 => &mut c.nodes_us,
            2 => &mut c.leaves_us,
            3 => &mut c.finish_us,
            4 | 5 => &mut c.hold_us,
            6 => &mut c.footers_us,
            7 => &mut c.resolve_us,
            _ => &mut c.confirm_us,
        };
        *slot = slot.saturating_add(us);
        if us > c.max_unit_us {
            c.max_unit_us = us;
            c.max_unit_stage = which;
        }
        c.buffer_peak_bytes = c
            .buffer_peak_bytes
            .max(u64::try_from(buffer::held_bytes()).unwrap_or(u64::MAX));
        c.footer_loads = fs.loads;
        c.footer_hits = fs.hits;
        c.footer_load_us = fs.load_us;
        c.footer_cap_bytes = u64::try_from(self.footers.cap().get()).unwrap_or(u64::MAX);
        c.footer_peak_bytes = u64::try_from(fs.peak_bytes).unwrap_or(u64::MAX);
        r
    }

    fn unit_inner(&mut self, view: &GcView<'_>) -> Result<bool> {
        if self.drain.is_some() {
            self.drain_unit(view)?;
            return Ok(false);
        }
        match std::mem::replace(&mut self.stage, Stage::Done) {
            Stage::Init => {
                self.out.started = view.clock.monotonic();
                // Before the roots: a hold installed in between makes the
                // generation differ from the one the judge reads.
                self.out.add_gen = view.pins.add_generation();
                let (roots, pinned, pin_names) = root_set_named(view, self.remote.pin_names)?;
                self.out.roots = roots;
                self.out.pinned = pinned;
                self.out.pin_names = pin_names;
                self.out.segments = view.segments.list()?;
                self.out.segments.sort_unstable_by_key(|x| x.seg);
                self.out.packs = view.packs.list_packs()?;
                self.out.packs.sort_unstable_by_key(|x| x.pack);
                self.out.runs = view.index.all_runs()?;
                self.out.runs.sort_unstable_by_key(|x| x.id);
                self.out.commits = view.commits.list()?;
                self.out.commits.sort_unstable_by_key(|x| x.seq);
                self.existing = self.out.segments.iter().map(|s| s.seg).collect();
                self.out.costs.segments = self.out.segments.len() as u64;
                // The footer cache is sized from the listing: one footer per
                // segment (an extent of at least a chunk each, 40 bytes per
                // extent) under the configured cap, so that a mark reads each
                // footer once instead of once per leaf batch.
                let chunk = u64::from(view.params.chunk_size).max(1);
                let need = self.out.segments.iter().fold(0u64, |a, s| {
                    let extents = (s.size_bytes / chunk).saturating_add(1);
                    a.saturating_add(extents.saturating_mul(EXTENT_BYTES as u64))
                        .saturating_add(SLOT_COST as u64)
                });
                let floor = self.cfg.footer_cache_bytes;
                // The batched path reads each segment's footer once, in
                // segment order: the cache serves `Hold`, stale hints and
                // nothing else, so it stays at its floor.
                let cap = if self.cfg.resolve_batch == 0 {
                    self.cfg.footer_cache_cap_bytes.max(floor)
                } else {
                    floor
                };
                self.id_bits = id_bucket_bits(self.cfg.mark_mem_bytes);
                self.id_buckets = (0..(1usize << self.id_bits))
                    .map(|_| Blocks::default())
                    .collect();
                self.stale_buckets = (0..(1usize << self.id_bits))
                    .map(|_| Blocks::default())
                    .collect();
                let sized = usize::try_from(need)
                    .unwrap_or(usize::MAX)
                    .clamp(floor, cap);
                self.footers.set_cap(CacheBytes::new(sized));
                self.init_tip = Some(view.tip.commit_seq);
                self.stage = Stage::Nodes;
            }
            Stage::Nodes => {
                let Some(root) = self.out.roots.get(self.root_idx).copied() else {
                    // Every entry of every root is resolved before the extents
                    // are finished (M4, P2 review M1): the one place that
                    // takes the snapshot of `Finish`.
                    return self.begin_finish();
                };
                let mut root_hashes = Vec::new();
                let mut new_leaves = Vec::new();
                let mut fresh = HashSet::new();
                let live_packs = &mut self.out.live_packs;
                let seen = &self.seen;
                view.map.walk_nodes(&root.root, &mut |n| {
                    live_packs.insert(n.loc.pack);
                    root_hashes.push(n.hash);
                    if n.level == 0 && !seen.contains(&n.hash) && fresh.insert(n.hash) {
                        new_leaves.push(n.hash);
                    }
                })?;
                if let Some(p) = root.root.pack {
                    self.out.live_packs.insert(p);
                }
                self.skip = self.seen.clone();
                self.skip.extend(new_leaves.iter().copied());
                self.stage = Stage::Leaves {
                    new_leaves,
                    next: 0,
                    root_hashes,
                };
            }
            Stage::Leaves {
                new_leaves,
                next,
                root_hashes,
            } => {
                let root = self
                    .out
                    .roots
                    .get(self.root_idx)
                    .copied()
                    .ok_or(Error::invalid("mark root index out of range"))?;
                let per = self.cfg.leaves_per_unit.max(1);
                // The entries of the last walk are buffered a chunk at a time.
                if !self.refs.is_empty() {
                    self.resolve(view)?;
                    self.stage = Stage::Leaves {
                        new_leaves,
                        next,
                        root_hashes,
                    };
                    return Ok(false);
                }
                // The walk of a unit adds about `per x fanout` records: when
                // the process is at its budget, drain first (a mark that holds
                // nothing walks on, so a tiny budget cannot stop it).
                // The walk stops a sixteenth short of this mark's share of the
                // bound: what the footer pass adds (half-filled id blocks, at
                // most a thirty-second) must not trigger a lookup pass over a
                // part of the entries, which would read the index for a
                // sparse slice. A unit adds its records and, on a random
                // layout, a first block for each segment it touches.
                let share = buffer::share(self.cfg.mark_mem_bytes);
                let walk_limit = share.saturating_sub(share / 16);
                let entries = per.saturating_mul(512);
                let new_lists = entries.min(usize::try_from(self.out.costs.segments).unwrap_or(0));
                let unit_bytes = entries
                    .saturating_mul(std::mem::size_of::<RefRec>())
                    .saturating_add(new_lists.saturating_mul(2 * std::mem::size_of::<RefRec>()));
                if self.buffered_len() > 0 && self.own_bytes.saturating_add(unit_bytes) > walk_limit
                {
                    self.begin_drain();
                    self.stage = Stage::Leaves {
                        new_leaves,
                        next,
                        root_hashes,
                    };
                    return Ok(false);
                }
                if let Some(batch) = new_leaves.get(next..).filter(|b| !b.is_empty()) {
                    let batch = &batch[..batch.len().min(per)];
                    for h in batch {
                        self.skip.remove(h);
                    }
                    let refs = &mut self.refs;
                    refs.clear();
                    let walked =
                        view.map
                            .walk_leaves_skipping(&root.root, &self.skip, &mut |ci, e| {
                                refs.push((ci.0, *e));
                            });
                    self.skip.extend(batch.iter().copied());
                    walked?;
                    if self.cfg.tip_refs {
                        if self.root_idx == 0 {
                            self.count_tip_refs();
                        } else {
                            self.note_older_refs();
                        }
                    }
                    if self.root_idx == 0 {
                        self.sample_tip_hints();
                    }
                    self.resolve(view)?;
                    let n = batch.len();
                    self.stage = Stage::Leaves {
                        new_leaves,
                        next: next + n,
                        root_hashes,
                    };
                } else {
                    self.seen.extend(root_hashes);
                    self.skip = HashSet::new();
                    self.root_idx += 1;
                    self.stage = Stage::Nodes;
                }
            }
            Stage::Finish { segs, mut next } => {
                let mut done = 0usize;
                while let Some(&seg) = segs.get(next) {
                    done += self.finish_segment(seg);
                    next += 1;
                    if done >= self.cfg.finish_per_unit {
                        break;
                    }
                }
                if next < segs.len() {
                    self.stage = Stage::Finish { segs, next };
                    return Ok(false);
                }
                if self.orphan_ids.is_empty() && self.orphan_overflow.is_empty() {
                    return self.end_or_tip_hints();
                }
                // The segments the judge may delete (`live_bytes == 0`); an
                // unnamed output is kept by its own rule and needs no hold.
                let out = &self.out;
                let outputs = &self.outputs;
                let segs: Vec<SegId> = out
                    .segments
                    .iter()
                    .map(|s| s.seg)
                    .filter(|&s| out.live_bytes(s) == 0 && !outputs.contains(&s))
                    .collect();
                self.out.hold_ran = true;
                self.stage = Stage::Hold { segs, next: 0 };
            }
            Stage::Hold { segs, mut next } => {
                let end = segs.len().min(next + HOLD_FOOTERS_PER_UNIT);
                while next < end {
                    let seg = segs[next];
                    next += 1;
                    self.hold_segment(view, seg);
                }
                if next < segs.len() {
                    self.stage = Stage::Hold { segs, next };
                    return Ok(false);
                }
                return self.end_or_tip_hints();
            }
            Stage::TipHints { segs, mut next } => {
                let end = segs.len().min(next + HOLD_FOOTERS_PER_UNIT);
                while next < end {
                    let seg = segs[next];
                    next += 1;
                    self.confirm_tip_hint(view, seg);
                }
                if next < segs.len() {
                    self.stage = Stage::TipHints { segs, next };
                    return Ok(false);
                }
                self.finish()?;
                self.stage = Stage::Done;
                return Ok(true);
            }
            Stage::Done => return Ok(true),
        }
        Ok(false)
    }

    /// Runs the mark to the end (dry run, urgent pass, fsck).
    pub(crate) fn run(&mut self, view: &GcView<'_>) -> Result<()> {
        while !self.unit(view)? {}
        Ok(())
    }

    fn live(&mut self, hint: Hint, ci: u64) {
        self.out
            .live
            .entry(hint.seg)
            .or_default()
            .push(LiveExtent { hint, ci });
        self.out.live_count += 1;
    }

    fn dep(&mut self, from: SegId, on: SegId, id: ChunkId) {
        if from == on {
            return;
        }
        if self.existing.contains(&from) {
            self.out.deps.entry(from).or_default().insert(on);
        } else {
            // The hinted segment is gone: nothing can carry the dependency.
            self.orphan_dep(from, on, id);
        }
    }

    /// The live copy of `id` is in `on`, and no segment can carry the
    /// dependency (the hinted one is gone, or does not hold the id).
    fn orphan_dep(&mut self, from: SegId, on: SegId, id: ChunkId) {
        self.out.orphan_deps.insert(on);
        self.out.orphan_hints.entry(from).or_default().insert(on);
        if on.raw() > self.named_high || self.outputs.contains(&on) {
            if self.orphan_ids.len() >= self.max_orphan_ids && !self.orphan_ids.contains_key(&id) {
                self.orphan_overflow.insert(on);
            } else {
                self.orphan_ids.insert(id, on);
            }
        }
    }

    /// `index.get`, counted and timed.
    fn index_get(
        &mut self,
        view: &GcView<'_>,
        id: &lunix_format::ChunkId,
    ) -> Result<Option<lunix_iface::index::IndexedChunk>> {
        let t0 = std::time::Instant::now();
        let got = view.index.get(id);
        self.out.costs.index_gets += 1;
        self.out.costs.index_get_us = self.out.costs.index_get_us.saturating_add(micros(t0));
        got
    }

    /// Confirms an index copy against the footer of its segment.
    fn confirm(&mut self, view: &GcView<'_>, id: &lunix_format::ChunkId, h: &Hint) -> Result<bool> {
        Ok(self
            .footers
            .get(view.segments, h.seg)?
            .is_some_and(|f| f.id_at(h).as_ref() == Some(id)))
    }

    /// Buffers (or, on the per-entry path, resolves) the entries of the unit's
    /// walk, at most [`DIST_CHUNK`] of them per call so that the unit stays
    /// short; `self.refs` is empty when everything is done.
    fn resolve(&mut self, view: &GcView<'_>) -> Result<()> {
        let mut refs = std::mem::take(&mut self.refs);
        let per_entry = self.cfg.resolve_batch == 0;
        if self.refs_pos == 0 {
            self.out.costs.entries = self.out.costs.entries.saturating_add(refs.len() as u64);
            if per_entry {
                // The oracle path (`resolve_batch = 0`): every entry in leaf
                // order, the footer from the cache, `get` per id.
                refs.sort_unstable_by_key(|(ci, e)| (e.seg, e.off, *ci));
            }
        }
        let end = if per_entry {
            refs.len()
        } else {
            self.refs_pos.saturating_add(DIST_CHUNK).min(refs.len())
        };
        let lean = view.params.id_len == IdLen::Zero;
        for &(ci, ref e) in refs.get(self.refs_pos..end).unwrap_or(&[]) {
            let hint = entry_hint(e);
            if lean {
                // Hint-only liveness: the hinted extent is kept whenever its
                // segment exists.
                if self.existing.contains(&hint.seg) {
                    self.live(hint, ci);
                } else {
                    self.out.unresolved += 1;
                    self.may_live_in(hint.seg);
                }
                continue;
            }
            if per_entry {
                self.resolve_now(view, e.prefix, hint, ci)?;
                continue;
            }
            // Buffered by segment; a block that cannot be allocated resolves
            // the entry now, exactly as the oracle path does.
            let rec = RefRec {
                ci,
                prefix: e.prefix,
                off: hint.off,
                clen: hint.clen,
            };
            let list = self.seg_refs.entry(hint.seg).or_default();
            match list.push(rec) {
                Ok(added) => {
                    self.own_bytes += added;
                    self.seg_refs_n += 1;
                }
                Err(_) => {
                    if list.is_empty() {
                        self.seg_refs.remove(&hint.seg);
                    }
                    self.resolve_now(view, e.prefix, hint, ci)?;
                }
            }
        }
        if end >= refs.len() {
            refs.clear();
            self.refs_pos = 0;
        } else {
            self.refs_pos = end;
        }
        self.refs = refs;
        Ok(())
    }

    /// One entry, resolved at once: the footer of its segment (cache), the
    /// index per id, the per-entry decision.
    fn resolve_now(
        &mut self,
        view: &GcView<'_>,
        prefix: IdPrefix,
        hint: Hint,
        ci: u64,
    ) -> Result<()> {
        let at_hint = match self.footers.get(view.segments, hint.seg)? {
            Some(f) => f.id_at(&hint).filter(|id| prefix.matches(id)),
            None => None,
        };
        match at_hint {
            Some(id) => {
                let got = self.index_get(view, &id)?;
                self.decide(view, &id, hint, ci, got.as_ref())
            }
            None => self.stale(view, &prefix, hint, ci),
        }
    }

    /// The per-entry decision once the index's current copy of `id` is known
    /// (`got`): the hinted extent when it is the copy; the copy (and a
    /// dependency of the hinted segment on its segment) when the footer of
    /// its segment confirms it; else the hinted extent, which compaction must
    /// leave alone (`unindexed`). `IndexedChunk::condemned` is not read: the
    /// mark does not care, the equality with `get` does.
    fn decide(
        &mut self,
        view: &GcView<'_>,
        id: &ChunkId,
        hint: Hint,
        ci: u64,
        got: Option<&lunix_iface::index::IndexedChunk>,
    ) -> Result<()> {
        match got {
            Some(c) if c.hint == hint => self.live(hint, ci),
            Some(c) if self.confirm(view, id, &c.hint)? => {
                self.live(c.hint, ci);
                self.dep(hint.seg, c.hint.seg, *id);
            }
            // No usable index entry: the hinted copy is the one, and
            // compaction could not relocate it.
            _ => {
                self.live(hint, ci);
                self.out.unindexed.insert(hint.seg);
            }
        }
        Ok(())
    }

    /// The one transition from the walk to `Finish` (P2 review M1). Every
    /// buffered entry is resolved first: a segment that got its first live
    /// extent after the snapshot would have no `seg_live` entry and be judged
    /// dead. Fails closed when entries are still buffered.
    fn begin_finish(&mut self) -> Result<bool> {
        #[cfg(test)]
        let mutant = FINISH_MUTANT.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let mutant_skip = false;
        #[cfg(test)]
        let mutant_skip = mutant == FinishMutant::SkipFinalDrain;
        #[cfg(test)]
        let after = mutant == FinishMutant::DrainAfterSnapshot;
        #[cfg(not(test))]
        let after = false;
        // The containers, not only the counters (a counter at 0 over a list
        // that holds entries would pass).
        let held = self.buffered_len() > 0
            || !self.seg_refs.is_empty()
            || !self.confs.is_empty()
            || self.id_buckets.iter().any(|b| !b.is_empty())
            || self.stale_buckets.iter().any(|b| !b.is_empty())
            || !self.refs.is_empty();
        if held && !mutant_skip && !after {
            self.begin_drain();
            self.stage = Stage::Nodes;
            return Ok(false);
        }
        if held && !after {
            return Err(Error::Corrupt {
                what: "gc mark",
                detail: "finish with buffered entries",
            });
        }
        let segs: Vec<SegId> = self.out.live.keys().copied().collect();
        self.stage = Stage::Finish { segs, next: 0 };
        if after {
            self.begin_drain();
        }
        Ok(false)
    }

    fn begin_drain(&mut self) {
        self.out.costs.drain_passes += 1;
        self.drain = Some(Drain {
            modes: vec![
                DrainMode::Confirm,
                DrainMode::Stale,
                DrainMode::Resolve,
                DrainMode::Footers,
            ],
            ..Drain::default()
        });
    }

    /// Pushes `mode` on the drain (it runs first), unless it has nothing to do.
    fn drain_push(&mut self, mode: DrainMode) {
        let has_work = match mode {
            DrainMode::Footers => self.seg_refs_n > 0,
            DrainMode::Resolve => self.pending_n > 0,
            DrainMode::Stale => self.stale_n > 0,
            DrainMode::Confirm => self.confs_n > 0,
        };
        if let (true, Some(d)) = (has_work, self.drain.as_mut()) {
            if d.modes.last() != Some(&mode) {
                if mode == DrainMode::Resolve {
                    d.bucket = 0;
                }
                if mode == DrainMode::Stale {
                    d.stale_bucket = 0;
                }
                d.modes.push(mode);
            }
        }
    }

    /// One unit of the drain: the stage on top of its stack.
    fn drain_unit(&mut self, view: &GcView<'_>) -> Result<()> {
        let mode = self.drain.as_ref().and_then(|d| d.modes.last().copied());
        let done = match mode {
            Some(DrainMode::Footers) => self.footers_unit(view)?,
            Some(DrainMode::Resolve) => self.resolve_unit(view)?,
            Some(DrainMode::Stale) => self.stale_unit(view)?,
            Some(DrainMode::Confirm) => self.confirm_unit(view)?,
            None => true,
        };
        if done {
            if let Some(d) = self.drain.as_mut() {
                d.modes.pop();
            }
        } else {
            // What this unit produced must not outgrow the budget: run the
            // stage after it first.
            let over = self.own_bytes > buffer::share(self.cfg.mark_mem_bytes);
            match mode {
                Some(DrainMode::Footers) if over => {
                    self.drain_push(DrainMode::Resolve);
                    self.drain_push(DrainMode::Stale);
                }
                Some(DrainMode::Resolve | DrainMode::Stale) if over => {
                    self.drain_push(DrainMode::Confirm);
                }
                _ => {}
            }
        }
        if self.drain.as_ref().is_some_and(|d| d.modes.is_empty()) {
            self.drain = None;
        }
        Ok(())
    }

    /// Footer pass: each segment's footer once, its refs joined with it.
    /// Returns true when no ref is left.
    fn footers_unit(&mut self, view: &GcView<'_>) -> Result<bool> {
        let started = std::time::Instant::now();
        let mut points = 0u64;
        let mut cur = self.drain.as_mut().and_then(|d| d.foot.take());
        let mut buf: Vec<RefRec> = Vec::new();
        while points < UNIT_POINTS && started.elapsed() < UNIT_TIME {
            if cur.is_none() {
                let Some((seg, list)) = self.seg_refs.pop_first() else {
                    return Ok(true);
                };
                // This segment is the first the cache lacks: read it and the
                // next ones together (a round of reads costs a unit's worth
                // of work points: on a busy disk it takes tens of ms).
                if !self.footers.contains(seg) {
                    let ahead: Vec<SegId> = std::iter::once(seg)
                        .chain(self.seg_refs.keys().copied())
                        .take(crate::footers::PREFETCH_THREADS)
                        .collect();
                    if self.footers.prefetch(view.segments, &ahead) > 0 {
                        points += ROUND_POINTS;
                    }
                }
                let cached = self.footers.contains(seg);
                let footer = self.footers.get(view.segments, seg)?;
                if !cached {
                    points += LOAD_POINTS;
                }
                cur = Some(FootCur {
                    seg,
                    list,
                    footer,
                    carry: Vec::new(),
                });
            }
            let Some(c) = cur.as_mut() else { break };
            buf.clear();
            if c.carry.is_empty() {
                let (got, freed) = c.list.take_front(256, &mut buf);
                self.own_bytes = self.own_bytes.saturating_sub(freed);
                self.seg_refs_n = self.seg_refs_n.checked_sub(got).ok_or(Error::Corrupt {
                    what: "gc mark",
                    detail: "footer pass took more refs than were buffered",
                })?;
            } else {
                std::mem::swap(&mut buf, &mut c.carry);
            }
            let seg = c.seg;
            let footer = c.footer.clone();
            for (i, rec) in buf.iter().enumerate() {
                points += 1;
                let hint = Hint {
                    seg,
                    off: rec.off,
                    clen: rec.clen,
                };
                let at_hint = footer
                    .as_ref()
                    .and_then(|f| f.id_at(&hint))
                    .filter(|id| rec.prefix.matches(id));
                match at_hint {
                    Some(id) => {
                        let idx = self.id_bucket(&id);
                        let p = Pending {
                            id,
                            hint,
                            ci: rec.ci,
                        };
                        match self.id_buckets[idx].push(p) {
                            Ok(added) => {
                                self.own_bytes += added;
                                self.pending_n += 1;
                            }
                            Err(_) => {
                                // Not buffered: resolved now, in id order of
                                // nothing; a lookup and a confirm cost like a
                                // stale hint.
                                points += STALE_POINTS;
                                let got = self.index_get(view, &id)?;
                                self.decide(view, &id, hint, rec.ci, got.as_ref())?;
                            }
                        }
                    }
                    None => {
                        // Buffered by prefix for the stale pass; a block that
                        // cannot be allocated resolves the hint now, per
                        // entry (the same decision, slower).
                        let sr = StaleRec {
                            prefix: rec.prefix,
                            hint,
                            ci: rec.ci,
                        };
                        let idx = self.prefix_bucket(&sr.prefix);
                        // A bucket that does not exist is a bug, not an
                        // allocation failure: fail rather than take the slow
                        // path unseen.
                        let pushed = match self.stale_buckets.get_mut(idx) {
                            Some(b) => b.push(sr),
                            None => {
                                return Err(Error::Corrupt {
                                    what: "gc mark",
                                    detail: "stale bucket out of range",
                                })
                            }
                        };
                        match pushed {
                            Ok(added) => {
                                self.own_bytes += added;
                                self.stale_n += 1;
                            }
                            Err(_) => {
                                points += STALE_POINTS;
                                self.stale(view, &rec.prefix, hint, rec.ci)?;
                            }
                        }
                    }
                }
                // Work is bounded by points, stale hints and fallbacks
                // included: the rest of the chunk waits for the next unit.
                if points >= UNIT_POINTS && i + 1 < buf.len() {
                    c.carry = buf.split_off(i + 1);
                    break;
                }
            }
            if c.list.is_empty() && c.carry.is_empty() {
                cur = None;
            }
        }
        if let Some(d) = self.drain.as_mut() {
            d.foot = cur;
        }
        Ok(false)
    }

    /// Lookup pass: one slice of the id buckets (contiguous in id order, at
    /// most `resolve_batch` entries, at most `SLICE_BYTES` of planned index
    /// reads), one `get_many`. Returns true when no pending entry is left.
    fn resolve_unit(&mut self, view: &GcView<'_>) -> Result<bool> {
        let index_bytes = live_index_bytes(view)?;
        let (slice, bucket) = self.take_slice(index_bytes);
        if let Some(d) = self.drain.as_mut() {
            d.bucket = bucket;
        }
        self.pending_n = self
            .pending_n
            .checked_sub(slice.len())
            .ok_or(Error::Corrupt {
                what: "gc mark",
                detail: "lookup pass took more entries than were buffered",
            })?;
        #[cfg(test)]
        let slice = {
            let mut slice = slice;
            if FINISH_MUTANT.with(std::cell::Cell::get) == FinishMutant::SliceBorder {
                slice.pop();
            }
            slice
        };
        if slice.is_empty() {
            return match (self.pending_n, bucket) {
                (0, _) => Ok(true),
                (_, b) if b > 0 => {
                    // Entries arrived behind the cursor: look again from 0.
                    if let Some(d) = self.drain.as_mut() {
                        d.bucket = 0;
                    }
                    Ok(false)
                }
                _ => Err(Error::Corrupt {
                    what: "gc mark",
                    detail: "pending entries without a bucket",
                }),
            };
        }
        self.resolve_slice(view, slice)?;
        Ok(false)
    }

    /// The next lookup slice: whole id buckets from the cursor, cut by planned
    /// index bytes (`take_bucketed`). Returns the entries and the first bucket
    /// that may still hold some.
    fn take_slice(&mut self, index_bytes: u64) -> (Vec<Pending>, usize) {
        #[cfg(test)]
        let mutant = FINISH_MUTANT.with(std::cell::Cell::get);
        #[cfg(test)]
        let (unbounded, lose) = (
            mutant == FinishMutant::SliceUnbounded,
            mutant == FinishMutant::CutTailDropped,
        );
        #[cfg(not(test))]
        let (unbounded, lose) = (false, false);
        let cursor = self.drain.as_ref().map_or(0, |d| d.bucket);
        let (slice, back, lost) = take_bucketed(
            &mut self.id_buckets,
            cursor,
            &mut self.own_bytes,
            Take {
                index_bytes,
                per_item: SPARSE_ID_BYTES,
                cap: self.cfg.resolve_batch.max(1),
                unbounded,
                lose,
            },
            |p| id_head(&p.id),
            |a, b| a.id.cmp(&b.id).then(a.ci.cmp(&b.ci)),
            |a, b| a.id == b.id,
        );
        self.pending_n = self.pending_n.saturating_sub(lost);
        (slice, back)
    }

    /// Resolves `slice` against the index in one sorted `get_many`. In the
    /// cross-check mode every answer is compared with `get` (same unit,
    /// nothing mutates the index in between): any difference fails the mark.
    fn resolve_slice(&mut self, view: &GcView<'_>, mut pend: Vec<Pending>) -> Result<()> {
        pend.sort_unstable_by(|a, b| a.id.cmp(&b.id).then(a.ci.cmp(&b.ci)));
        let mut uniq: Vec<ChunkId> = pend.iter().map(|p| p.id).collect();
        uniq.dedup();
        let before = view.index.read_stats();
        let t0 = std::time::Instant::now();
        let answers = view.index.get_many(&uniq)?;
        let us = micros(t0);
        let after = view.index.read_stats();
        let c = &mut self.out.costs;
        c.index_batches += 1;
        c.index_ids += uniq.len() as u64;
        c.index_get_us = c.index_get_us.saturating_add(us);
        c.index_blocks += after.blocks.saturating_sub(before.blocks);
        c.index_bytes += after.bytes.saturating_sub(before.bytes);
        self.slice_max_bytes = self
            .slice_max_bytes
            .max(after.bytes.saturating_sub(before.bytes));
        self.slice_max_us = self.slice_max_us.max(us);
        // Every slice at debug (the mark's maxima are logged once, by `finish`).
        tracing::debug!(
            ids = uniq.len(),
            read_bytes = after.bytes.saturating_sub(before.bytes),
            read_blocks = after.blocks.saturating_sub(before.blocks),
            get_ms = us / 1000,
            "gc mark: lookup slice"
        );
        if answers.len() != uniq.len() {
            return Err(Error::Corrupt {
                what: "index",
                detail: "get_many answered a different number of ids",
            });
        }
        if self.cfg.index_cross_check {
            let mut bad = 0u64;
            for (id, a) in uniq.iter().zip(&answers) {
                if view.index.get(id)? != *a {
                    bad += 1;
                }
            }
            if bad > 0 {
                self.out.costs.index_mismatch += bad;
                tracing::error!(bad, "gc mark: get_many differs from get");
                return Err(Error::Corrupt {
                    what: "index",
                    detail: "get_many differs from get",
                });
            }
        }
        let mut u = 0usize;
        for p in &pend {
            while uniq.get(u) != Some(&p.id) {
                u += 1;
                if u >= uniq.len() {
                    return Err(Error::Corrupt {
                        what: "index",
                        detail: "pending entry without an answer",
                    });
                }
            }
            match answers[u].as_ref() {
                Some(c) if c.hint == p.hint => self.live(p.hint, p.ci),
                // A copy elsewhere: confirmed against the footer of its
                // segment in the segment-ordered pass, not here, where the
                // ids are random over every segment (P2 review M2).
                Some(c) => {
                    let rec = ConfRec {
                        id: p.id,
                        copy: c.hint,
                        hint: p.hint,
                        ci: p.ci,
                        stale: false,
                    };
                    let list = self.confs.entry(c.hint.seg).or_default();
                    match list.push(rec) {
                        Ok(added) => {
                            self.own_bytes += added;
                            self.confs_n += 1;
                            self.out.costs.confirm_records += 1;
                        }
                        Err(_) => {
                            if list.is_empty() {
                                self.confs.remove(&c.hint.seg);
                            }
                            self.decide(view, &p.id, p.hint, p.ci, answers[u].as_ref())?;
                        }
                    }
                }
                None => self.decide(view, &p.id, p.hint, p.ci, None)?,
            }
        }
        Ok(())
    }

    /// Stale pass: the stale hints in prefix order, `want` of them per slice,
    /// one `get_by_prefixes` for the slice (each memtable entry and run block
    /// once, not once per hint), then the candidates confirmed against their
    /// segments' footers within the unit's points. Returns true when no stale
    /// hint is left.
    fn stale_unit(&mut self, view: &GcView<'_>) -> Result<bool> {
        if let Some(cur) = self.drain.as_mut().and_then(|d| d.stale_cur.take()) {
            return self.stale_confirm(view, cur);
        }
        // A slice reads the index ranges of its prefixes, as a lookup slice
        // does (whole buckets cut by planned bytes), and at most what a unit's
        // points allow. A prefix lookup cannot use the filters: every hint
        // reads a block of every live run, which is what the sparse term of the
        // plan counts.
        let (index_bytes, runs) = live_index(view)?;
        let (slice, bucket, _) = take_bucketed(
            &mut self.stale_buckets,
            self.drain.as_ref().map_or(0, |d| d.stale_bucket),
            &mut self.own_bytes,
            Take {
                index_bytes,
                per_item: runs.max(1).saturating_mul(BLOCK_LEN_U64),
                cap: self
                    .cfg
                    .resolve_batch
                    .min(usize::try_from(UNIT_POINTS / STALE_BATCHED_POINTS).unwrap_or(usize::MAX))
                    .max(1),
                unbounded: false,
                lose: false,
            },
            |r| prefix_head(&r.prefix),
            |a, b| {
                a.prefix
                    .as_bytes()
                    .cmp(b.prefix.as_bytes())
                    .then(a.ci.cmp(&b.ci))
            },
            |a, b| a.prefix == b.prefix,
        );
        if let Some(d) = self.drain.as_mut() {
            d.stale_bucket = bucket;
        }
        self.stale_n = self
            .stale_n
            .checked_sub(slice.len())
            .ok_or(Error::Corrupt {
                what: "gc mark",
                detail: "stale pass took more hints than were buffered",
            })?;
        #[cfg(test)]
        let slice = {
            let mut slice = slice;
            if FINISH_MUTANT.with(std::cell::Cell::get) == FinishMutant::StaleSliceBorder {
                slice.pop();
            }
            slice
        };
        if slice.is_empty() {
            return match (self.stale_n, bucket) {
                (0, _) => Ok(true),
                (_, b) if b > 0 => {
                    // Hints arrived behind the cursor: look again from 0.
                    if let Some(d) = self.drain.as_mut() {
                        d.stale_bucket = 0;
                    }
                    Ok(false)
                }
                _ => Err(Error::Corrupt {
                    what: "gc mark",
                    detail: "stale hints without a bucket",
                }),
            };
        }
        let looked = self.stale_lookup(view, slice)?;
        // A hint with one candidate (the id's current copy: nearly every
        // stale hint) is confirmed in the segment-ordered confirm pass, where
        // each footer is read once, not at random in prefix order (a footer
        // cache smaller than the volume would read one per hint). A hint with
        // none is decided now (no footer to read); one with several is
        // decided in this pass, within the unit's points.
        let mut rest = StaleCur::default();
        for (rec, cands) in looked.work {
            match cands.as_slice() {
                [] => self.stale_unresolved(rec.hint, rec.ci, []),
                [c] => {
                    let seg = c.hint.seg;
                    let conf = ConfRec {
                        id: c.id,
                        copy: c.hint,
                        hint: rec.hint,
                        ci: rec.ci,
                        stale: true,
                    };
                    let list = self.confs.entry(seg).or_default();
                    match list.push(conf) {
                        Ok(added) => {
                            self.own_bytes += added;
                            self.confs_n += 1;
                            self.out.costs.confirm_records += 1;
                        }
                        Err(_) => {
                            if list.is_empty() {
                                self.confs.remove(&seg);
                            }
                            // Decided in the stale pass, within its points.
                            rest.work.push((rec, cands));
                        }
                    }
                }
                _ => rest.work.push((rec, cands)),
            }
        }
        if !rest.work.is_empty() {
            self.keep_stale_cur(rest)?;
        }
        Ok(false)
    }

    /// The candidates of the slice's prefixes, from one `get_by_prefixes`
    /// (equal to `get_by_prefix` per prefix; compared with it in the
    /// cross-check mode, in the same unit, where nothing mutates the index).
    fn stale_lookup(&mut self, view: &GcView<'_>, mut slice: Vec<StaleRec>) -> Result<StaleCur> {
        debug_assert!(
            view.params.id_len != IdLen::Zero,
            "a lean volume makes no stale records"
        );
        slice.sort_unstable_by(|a, b| {
            a.prefix
                .as_bytes()
                .cmp(b.prefix.as_bytes())
                .then(a.ci.cmp(&b.ci))
        });
        let mut uniq: Vec<IdPrefix> = slice.iter().map(|r| r.prefix).collect();
        uniq.dedup();
        let before = view.index.read_stats();
        let t0 = std::time::Instant::now();
        let got = view.index.get_by_prefixes(&uniq);
        let us = micros(t0);
        let after = view.index.read_stats();
        let c = &mut self.out.costs;
        c.prefix_lookups += uniq.len() as u64;
        c.prefix_us = c.prefix_us.saturating_add(us);
        c.index_blocks += after.blocks.saturating_sub(before.blocks);
        c.index_bytes += after.bytes.saturating_sub(before.bytes);
        let answers = match got {
            Ok(a) => a,
            Err(e) if e.kind() == ErrorKind::Unsupported => return Err(prefix_unsupported()),
            Err(e) => return Err(e),
        };
        if answers.len() != uniq.len() {
            return Err(Error::Corrupt {
                what: "index",
                detail: "get_by_prefixes answered a different number of prefixes",
            });
        }
        if self.cfg.index_cross_check {
            let mut bad = 0u64;
            for (p, a) in uniq.iter().zip(&answers) {
                let want = match view.index.get_by_prefix(p) {
                    Ok(w) => w,
                    Err(e) if e.kind() == ErrorKind::Unsupported => {
                        return Err(prefix_unsupported());
                    }
                    Err(e) => return Err(e),
                };
                if want != *a {
                    bad += 1;
                }
            }
            if bad > 0 {
                self.out.costs.index_mismatch += bad;
                tracing::error!(bad, "gc mark: get_by_prefixes differs from get_by_prefix");
                return Err(Error::Corrupt {
                    what: "index",
                    detail: "get_by_prefixes differs from get_by_prefix",
                });
            }
        }
        let mut work = Vec::with_capacity(slice.len());
        let mut u = 0usize;
        for r in slice {
            while uniq.get(u) != Some(&r.prefix) {
                u += 1;
                if u >= uniq.len() {
                    return Err(Error::Corrupt {
                        what: "index",
                        detail: "stale hint without an answer",
                    });
                }
            }
            let cands = answers.get(u).cloned().ok_or(Error::Corrupt {
                what: "index",
                detail: "stale hint without an answer",
            })?;
            work.push((r, cands));
        }
        Ok(StaleCur { work, pos: 0 })
    }

    /// Decides the records of a stale slice, in order, within a unit's
    /// points: a record is [`STALE_BATCHED_POINTS`], a footer load
    /// [`LOAD_POINTS`], and the footers the next records need are read
    /// together. The rest waits in the drain for the next unit.
    fn stale_confirm(&mut self, view: &GcView<'_>, mut cur: StaleCur) -> Result<bool> {
        let started = std::time::Instant::now();
        let mut points = 0u64;
        while cur.pos < cur.work.len() && points < UNIT_POINTS && started.elapsed() < UNIT_TIME {
            let Some((rec, cands)) = cur.work.get(cur.pos) else {
                break;
            };
            if cands.iter().any(|c| !self.footers.contains(c.hint.seg)) {
                let mut ahead: Vec<SegId> = Vec::new();
                for (_, cs) in cur.work.get(cur.pos..).unwrap_or_default().iter().take(256) {
                    for c in cs {
                        if !self.footers.contains(c.hint.seg) && !ahead.contains(&c.hint.seg) {
                            ahead.push(c.hint.seg);
                        }
                    }
                    if ahead.len() >= crate::footers::PREFETCH_THREADS {
                        break;
                    }
                }
                if self.footers.prefetch(view.segments, &ahead) > 0 {
                    points += ROUND_POINTS;
                }
            }
            for c in cands {
                if !self.footers.contains(c.hint.seg) {
                    points += LOAD_POINTS;
                }
            }
            points += STALE_BATCHED_POINTS;
            self.stale_decide(view, rec.hint, rec.ci, cands)?;
            cur.pos += 1;
        }
        if cur.pos < cur.work.len() {
            self.keep_stale_cur(cur)?;
        }
        Ok(false)
    }

    /// Hands the rest of a stale slice to the drain. Fails when there is no
    /// drain: the records would be dropped and `finish` would pass.
    fn keep_stale_cur(&mut self, cur: StaleCur) -> Result<()> {
        let d = self.drain.as_mut().ok_or(Error::Corrupt {
            what: "gc mark",
            detail: "stale hints decided outside a drain",
        })?;
        d.stale_cur = Some(cur);
        Ok(())
    }

    /// Confirm pass: each copy segment's footer once; the outcome of
    /// `decide` for the entry. Returns true when no record is left.
    fn confirm_unit(&mut self, view: &GcView<'_>) -> Result<bool> {
        let mut points = 0u64;
        let mut cur = self.drain.as_mut().and_then(|d| d.conf.take());
        let mut buf: Vec<ConfRec> = Vec::new();
        let started = std::time::Instant::now();
        while points < UNIT_POINTS && started.elapsed() < UNIT_TIME {
            if cur.is_none() {
                let Some((seg, list)) = self.confs.pop_first() else {
                    return Ok(true);
                };
                if !self.footers.contains(seg) {
                    let ahead: Vec<SegId> = std::iter::once(seg)
                        .chain(self.confs.keys().copied())
                        .take(crate::footers::PREFETCH_THREADS)
                        .collect();
                    if self.footers.prefetch(view.segments, &ahead) > 0 {
                        points += ROUND_POINTS;
                    }
                }
                let cached = self.footers.contains(seg);
                let footer = self.footers.get(view.segments, seg)?;
                if !cached {
                    points += LOAD_POINTS;
                }
                cur = Some(ConfCur { list, footer });
            }
            let Some(c) = cur.as_mut() else { break };
            buf.clear();
            let (got, freed) = c.list.take_front(256, &mut buf);
            self.own_bytes = self.own_bytes.saturating_sub(freed);
            self.confs_n = self.confs_n.checked_sub(got).ok_or(Error::Corrupt {
                what: "gc mark",
                detail: "confirm pass took more records than were buffered",
            })?;
            let footer = c.footer.clone();
            #[cfg(test)]
            if FINISH_MUTANT.with(std::cell::Cell::get) == FinishMutant::ConfirmDropped {
                buf.clear();
            }
            for r in &buf {
                points += 1;
                let confirmed = footer
                    .as_ref()
                    .is_some_and(|f| f.id_at(&r.copy).as_ref() == Some(&r.id));
                if r.stale {
                    if confirmed {
                        self.stale_copy(r.hint, r.ci, &r.copy, &r.id);
                    } else {
                        self.stale_unresolved(r.hint, r.ci, [r.copy.seg]);
                    }
                } else if confirmed {
                    self.live(r.copy, r.ci);
                    #[cfg(test)]
                    if FINISH_MUTANT.with(std::cell::Cell::get) == FinishMutant::DepDropped {
                        continue;
                    }
                    self.dep(r.hint.seg, r.copy.seg, r.id);
                } else {
                    self.live(r.hint, r.ci);
                    self.out.unindexed.insert(r.hint.seg);
                }
            }
            if c.list.is_empty() {
                cur = None;
            }
        }
        if let Some(d) = self.drain.as_mut() {
            d.conf = cur;
        }
        Ok(false)
    }

    /// The id bucket of `id`: its first `id_bits` bits.
    fn id_bucket(&self, id: &ChunkId) -> usize {
        let top = (usize::from(id.0[0]) << 8) | usize::from(id.0[1]);
        top >> (16 - self.id_bits)
    }

    /// The first bits of the prefix: the stale bucket (`id_bucket` for a
    /// prefix; a prefix has at least two bytes unless the volume is lean, and
    /// a lean volume never gets here).
    fn prefix_bucket(&self, prefix: &IdPrefix) -> usize {
        let b = prefix.as_bytes();
        let hi = usize::from(b.first().copied().unwrap_or(0));
        let lo = usize::from(b.get(1).copied().unwrap_or(0));
        ((hi << 8) | lo) >> (16 - self.id_bits)
    }

    /// A hint that does not land on its id: resolve through the index, one
    /// prefix lookup (the per-entry path: `resolve_batch = 0`, a block that
    /// could not be allocated; the batched path is the stale pass).
    fn stale(&mut self, view: &GcView<'_>, prefix: &IdPrefix, hint: Hint, ci: u64) -> Result<()> {
        debug_assert!(
            view.params.id_len != IdLen::Zero,
            "a lean volume makes no stale lookups"
        );
        let t0 = std::time::Instant::now();
        let got = view.index.get_by_prefix(prefix);
        self.out.costs.prefix_lookups += 1;
        self.out.costs.prefix_us = self.out.costs.prefix_us.saturating_add(micros(t0));
        let cands = match got {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::Unsupported => return Err(prefix_unsupported()),
            Err(e) => return Err(e),
        };
        self.stale_decide(view, hint, ci, &cands)
    }

    /// The decision for a stale hint once the index's candidates for its
    /// prefix are known: every candidate the footer of its segment confirms is
    /// live (with an orphan dependency when it is not in the hinted segment);
    /// none confirmed keeps the hinted segment, when it exists.
    fn stale_decide(
        &mut self,
        view: &GcView<'_>,
        hint: Hint,
        ci: u64,
        cands: &[IndexedChunk],
    ) -> Result<()> {
        let mut found = false;
        for c in cands {
            if self.confirm(view, &c.id, &c.hint)? {
                found = true;
                self.stale_copy(hint, ci, &c.hint, &c.id);
            }
        }
        if !found {
            self.stale_unresolved(hint, ci, cands.iter().map(|c| c.hint.seg));
        }
        Ok(())
    }

    /// A stale hint's candidate the footer of its segment confirmed: live.
    fn stale_copy(&mut self, hint: Hint, ci: u64, copy: &Hint, id: &ChunkId) {
        self.live(*copy, ci);
        // The hinted segment does not hold the id at the hint (it is gone, or
        // its footer lacks it): it cannot carry a dependency, whether it
        // exists or not.
        if copy.seg != hint.seg {
            self.orphan_dep(hint.seg, copy.seg, *id);
        }
    }

    /// An unresolved entry may live in `seg`: recorded when the listing does
    /// not have it.
    fn may_live_in(&mut self, seg: SegId) {
        if !self.existing.contains(&seg) {
            self.out.unresolved_missing.insert(seg);
        }
    }

    /// A stale hint no candidate confirmed; `copies` are the candidates'
    /// segments.
    fn stale_unresolved(&mut self, hint: Hint, ci: u64, copies: impl IntoIterator<Item = SegId>) {
        #[cfg(test)]
        if FINISH_MUTANT.with(std::cell::Cell::get) == FinishMutant::StaleFallbackDropped {
            return;
        }
        self.out.unresolved += 1;
        for seg in copies {
            self.may_live_in(seg);
        }
        self.may_live_in(hint.seg);
        if self.existing.contains(&hint.seg) {
            // Unresolvable but its segment exists: keep that segment.
            self.live(hint, ci);
            self.out.unindexed.insert(hint.seg);
        }
    }

    /// Records the pending orphan copies whose ids `seg` holds. A footer that
    /// cannot be read holds the segment for every pending copy: the mark does
    /// not fail for a dead segment it could not prove clear.
    fn hold_segment(&mut self, view: &GcView<'_>, seg: SegId) {
        self.out.hold_footers += 1;
        let mut held: BTreeSet<SegId> = self.orphan_overflow.clone();
        match self.footers.get(view.segments, seg) {
            Ok(Some(f)) => held.extend(f.ids().filter_map(|id| self.orphan_ids.get(id).copied())),
            Ok(None) => return,
            Err(e) => {
                self.out.hold_failed += 1;
                tracing::warn!(
                    seg = seg.raw(),
                    error = %e,
                    "gc mark: a dead segment's footer cannot be read; it is held for every pending orphan copy"
                );
                held.extend(self.orphan_ids.values().copied());
            }
        }
        if !held.is_empty() {
            self.out.orphan_holds.insert(seg, held);
        }
    }

    /// Sorts and deduplicates one segment's live extents; returns how many
    /// there were.
    fn finish_segment(&mut self, seg: SegId) -> usize {
        let Some(v) = self.out.live.get_mut(&seg) else {
            return 0;
        };
        let n = v.len();
        v.sort_unstable_by_key(|l| (l.hint.off, l.hint.clen, l.ci));
        v.dedup_by(|b, a| a.hint == b.hint);
        v.shrink_to_fit();
        let bytes: u64 = v.iter().map(|l| u64::from(l.hint.clen)).sum();
        let kept = v.len() as u64;
        self.out.live_count = self.out.live_count.saturating_sub(n as u64) + kept;
        self.out.seg_live.insert(seg, bytes);
        n
    }

    /// Samples one entry per segment of an earlier epoch from the walked batch
    /// of the tip root (K4). The segments are few next to the entries: the
    /// map's cost is the walk, which the mark does anyway.
    fn sample_tip_hints(&mut self) {
        let Some(below) = self.remote.tip_hints_below else {
            return;
        };
        for (_, e) in &self.refs {
            let hint = entry_hint(e);
            if hint.seg.epoch() < below {
                self.tip_samples.entry(hint.seg).or_insert((hint, e.prefix));
            }
        }
    }

    /// The last unit: the tip's hints are confirmed against footers when the
    /// half asked for them (K4), else the mark ends.
    fn end_or_tip_hints(&mut self) -> Result<bool> {
        if self.tip_samples.is_empty() {
            self.finish()?;
            self.stage = Stage::Done;
            return Ok(true);
        }
        let segs: Vec<SegId> = self.tip_samples.keys().copied().collect();
        self.stage = Stage::TipHints { segs, next: 0 };
        Ok(false)
    }

    /// One sampled entry of the tip root against the footer of its segment:
    /// `Confirmed` only when the authenticated footer holds an id that starts
    /// with the entry's prefix at exactly the hinted offset. A footer that
    /// cannot be read, or is absent, is `NotConfirmed` (the segment is then
    /// not vouched: a cost, never a loss).
    fn confirm_tip_hint(&mut self, view: &GcView<'_>, seg: SegId) {
        use crate::remote::vouch::{FooterCheck, TipHint};
        let Some((hint, prefix)) = self.tip_samples.get(&seg).copied() else {
            return;
        };
        let confirmed = match self.footers.get(view.segments, seg) {
            Ok(Some(f)) => f.id_at(&hint).is_some_and(|id| prefix.matches(&id)),
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(seg = seg.raw(), error = %e, "gc mark: a tip hint's footer did not read; the segment is not vouched");
                false
            }
        };
        self.out.tip_hinted.push(TipHint {
            seg,
            footer: if confirmed {
                FooterCheck::Confirmed
            } else {
                FooterCheck::NotConfirmed
            },
        });
    }

    fn finish(&mut self) -> Result<()> {
        tracing::info!(
            slices = self.out.costs.index_batches,
            max_slice_read_bytes = self.slice_max_bytes,
            max_slice_get_ms = self.slice_max_us / 1000,
            "gc mark: lookup slices"
        );
        // Fail closed (P2 review M1): a segment that got its first live extent
        // after the snapshot of `Finish` has no `seg_live` entry and would be
        // judged dead.
        if self.buffered_len() > 0
            || !self.seg_refs.is_empty()
            || !self.confs.is_empty()
            || self.id_buckets.iter().any(|b| !b.is_empty())
            || self.stale_buckets.iter().any(|b| !b.is_empty())
            || self.drain.is_some()
            || self.out.live.len() != self.out.seg_live.len()
            || !self.out.live.keys().eq(self.out.seg_live.keys())
        {
            return Err(Error::Corrupt {
                what: "gc mark",
                detail: "live segments changed after the finish snapshot",
            });
        }
        // A segment that is live itself needs no dependency.
        let seg_live = &self.out.seg_live;
        self.out.deps.retain(|s, _| !seg_live.contains_key(s));
        self.seen = HashSet::new();
        self.skip = HashSet::new();
        self.refs = Vec::new();
        self.footers.clear();
        if self.out.unresolved > 0 {
            tracing::warn!(
                unresolved = self.out.unresolved,
                "gc mark: map entries that resolve to no extent (already unreadable)"
            );
        }
        Ok(())
    }
}

/// What the live runs of the index hold now, bytes, and how many they are: the
/// manifest's runs, not the files in the directory (runs a merge replaced stay
/// there until the delete phase removes them, so the listing of the mark's
/// `Init` can be many times the index a lookup reads).
fn live_index(view: &GcView<'_>) -> Result<(u64, u64)> {
    Ok(view.index.runs()?.iter().fold((0u64, 0u64), |(b, n), r| {
        (b.saturating_add(r.size_bytes), n.saturating_add(1))
    }))
}

fn live_index_bytes(view: &GcView<'_>) -> Result<u64> {
    live_index(view).map(|(b, _)| b)
}

/// Index bytes a lookup of `items` entries over `span / whole` of the key
/// space plans to read: the runs hold about `index_bytes * span / whole` there
/// (ids are hashes), and no entry costs more than `per_item` however far apart
/// they are.
fn plan_bytes(index_bytes: u64, span: u128, whole: u128, items: usize, per_item: u64) -> u64 {
    let dense = u128::from(index_bytes).saturating_mul(span) / whole.max(1);
    let items = u128::try_from(items).unwrap_or(u128::MAX);
    let sparse = items.saturating_mul(u128::from(per_item));
    u64::try_from(dense.min(sparse)).unwrap_or(u64::MAX)
}

/// The first eight bytes of an id as a number (its place in the key space).
fn id_head(id: &ChunkId) -> u64 {
    head8(&id.0)
}

fn prefix_head(p: &IdPrefix) -> u64 {
    head8(p.as_bytes())
}

fn head8(bytes: &[u8]) -> u64 {
    let mut h = [0u8; 8];
    for (d, s) in h.iter_mut().zip(bytes) {
        *d = *s;
    }
    u64::from_be_bytes(h)
}

/// The bounds of one slice taken from buckets.
struct Take {
    index_bytes: u64,
    /// What one entry may cost when it is alone in its blocks.
    per_item: u64,
    /// The most entries.
    cap: usize,
    /// Test mutants: no byte bound; the tail of a cut bucket is lost.
    unbounded: bool,
    lose: bool,
}

/// A slice taken from `buckets` (equal parts of the key space, by the first
/// bits of the key) from `cursor`: whole buckets, as many as keep
/// `plan_bytes` within `SLICE_BYTES` and the entries within `cap`, so the
/// reads are bounded by the slice's key range whatever the order the entries
/// arrived in or how sparse the pass is. One bucket that alone is over either
/// bound is sorted and cut by key range; the tail goes back into it (or into
/// the slice when no block can be had). Returns the entries, the first bucket
/// that may still hold some, and the entries a mutant lost.
fn take_bucketed<T>(
    buckets: &mut [Blocks<T>],
    cursor: usize,
    own_bytes: &mut usize,
    t: Take,
    head: impl Fn(&T) -> u64,
    order: impl Fn(&T, &T) -> std::cmp::Ordering,
    same_key: impl Fn(&T, &T) -> bool,
) -> (Vec<T>, usize, usize) {
    let nb = u128::try_from(buckets.len()).unwrap_or(u128::MAX);
    let mut slice: Vec<T> = Vec::new();
    let mut bucket = cursor;
    let mut first: Option<usize> = None;
    let mut taken = 0usize;
    while bucket < buckets.len() {
        let len = buckets[bucket].len();
        if len == 0 {
            bucket += 1;
            continue;
        }
        let from = *first.get_or_insert(bucket);
        if !slice.is_empty() {
            let items = slice.len() + len;
            let span = u128::try_from(bucket - from + 1).unwrap_or(u128::MAX);
            let plan = plan_bytes(t.index_bytes, span, nb, items, t.per_item);
            if (!t.unbounded && plan > SLICE_BYTES) || items > t.cap {
                break;
            }
        }
        let (_, freed) = buckets[bucket].take_front(len, &mut slice);
        *own_bytes = own_bytes.saturating_sub(freed);
        taken += 1;
        bucket += 1;
    }
    let Some(from) = first else {
        return (slice, bucket, 0);
    };
    if taken != 1 {
        return (slice, bucket, 0);
    }
    // One bucket: cut it by key range when it is over a bound.
    let alone = plan_bytes(t.index_bytes, 1, nb, slice.len(), t.per_item);
    if slice.len() <= t.cap && (alone <= SLICE_BYTES || t.unbounded) {
        return (slice, bucket, 0);
    }
    slice.sort_unstable_by(&order);
    let keep = cut_by_range(&slice, t.index_bytes, t.per_item, t.cap, &head, &same_key);
    let rest = slice.split_off(keep);
    if t.lose {
        let lost = rest.len();
        return (slice, bucket, lost);
    }
    for p in rest {
        match buckets[from].push(p) {
            Ok(added) => *own_bytes += added,
            Err(p) => slice.push(p),
        }
    }
    let back = if buckets[from].is_empty() {
        bucket
    } else {
        from
    };
    (slice, back, 0)
}

/// How many of the sorted `items` (at least one, at most `cap` and the entries
/// of the key that ends them) the next slice takes: the longest prefix whose
/// planned reads stay within `SLICE_BYTES`.
fn cut_by_range<T>(
    items: &[T],
    index_bytes: u64,
    per_item: u64,
    cap: usize,
    head: &impl Fn(&T) -> u64,
    same_key: &impl Fn(&T, &T) -> bool,
) -> usize {
    let Some(first) = items.first().map(head) else {
        return 0;
    };
    let mut keep = 1usize;
    while keep < items.len() {
        let (prev, next) = (&items[keep - 1], &items[keep]);
        if !same_key(prev, next) {
            let span = u128::from(head(next).saturating_sub(first));
            let plan = plan_bytes(index_bytes, span, 1u128 << 64, keep + 1, per_item);
            if keep >= cap || plan > SLICE_BYTES {
                break;
            }
        }
        keep += 1;
    }
    keep
}

/// Bits of the id that pick an id bucket: enough buckets that the half-filled
/// blocks stay a small part of the budget (at most 1/32 of it), at most 16.
fn id_bucket_bits(budget: usize) -> u32 {
    let block = buffer::BLOCK * std::mem::size_of::<Pending>();
    let buckets = (budget / 32 / block).clamp(1, 1 << 16);
    buckets.ilog2()
}

/// An index that cannot answer a prefix lookup on a volume that has id
/// prefixes is a wiring fault, not "no candidates": reading it as empty would
/// leave the last copy of a chunk unreferenced and delete it. `Corrupt`, not
/// `Unsupported`: the engine drops an `Unsupported` collector error silently.
fn prefix_unsupported() -> Error {
    tracing::error!(
        "gc mark: the index cannot answer a prefix lookup on a volume with id prefixes"
    );
    Error::Corrupt {
        what: "index",
        detail: "prefix lookup unsupported on a volume with id prefixes",
    }
}

/// Real microseconds since `t0` (the B2 counters).
fn micros(t0: std::time::Instant) -> u64 {
    u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// A synchronous mark of the view's current roots, changing nothing: the
/// per-segment liveness `lunix gc --dry-run` and fsck (M17.B) compare with.
///
/// # Errors
/// As a mark step: store, index and map errors; an unreadable pin.
pub fn liveness(view: &GcView<'_>, cfg: GcConfig) -> Result<Liveness> {
    liveness_with(view, cfg, u64::MAX, BTreeSet::new())
}

/// [`liveness`] with the collector's durability facts (see [`Mark::new`]): a
/// copy in a segment above `named_high`, or in `outputs`, is a pending orphan
/// copy (`orphan_holds`, `hold_ran`); [`liveness`] gives none.
///
/// # Errors
/// As [`liveness`].
pub fn liveness_with(
    view: &GcView<'_>,
    cfg: GcConfig,
    named_high: u64,
    outputs: BTreeSet<SegId>,
) -> Result<Liveness> {
    let mut m = Mark::new(cfg, named_high, outputs);
    m.run(view)?;
    Ok(m.into_liveness())
}

#[cfg(test)]
mod tests {
    use lunix_format::{ExtentKind, ObjId};
    use lunix_iface::index::ChunkIndex;
    use lunix_iface::map::ChunkNo;

    use super::*;
    use crate::tests::sim::{data_of, Sim, SimCfg};

    /// N9: a stale hint whose segment exists but does not hold the id (a
    /// damaged or foreign hint) cannot carry a dependency: the copy goes to
    /// `orphan_deps` and no `deps` entry is made for the wrong segment.
    #[test]
    fn a_hinted_segment_that_exists_but_does_not_hold_the_id_records_an_orphan_dep() {
        const CS: u32 = 16 << 10;
        let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
        cfg.segment_target = u64::from(CS) * 8;
        let mut s = Sim::new(cfg);
        for i in 0..16 {
            s.write(i, 200 + i);
        }
        s.commit().expect("commit");
        let hint_of = |ci: u64| {
            let e = s.map.get(ChunkNo(ci)).expect("get").expect("populated");
            lunix_iface::map::entry_hint(&e)
        };
        let (y, z) = (hint_of(1).seg, hint_of(12).seg);
        assert_ne!(y, z, "two segments");
        let id = s.codec.chunk_id(ExtentKind::Data, &data_of(201, CS));
        let prefix = IdPrefix::of(&id, IdLen::Sixteen);

        let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new());
        m.existing = [y, z].into_iter().collect();
        // The entry hints `z` at an offset where `z` holds nothing of the id.
        let bogus = Hint {
            seg: z,
            off: 1,
            clen: 1,
        };
        s.with_view(|v| m.stale(v, &prefix, bogus, 0))
            .expect("stale");
        assert!(m.out.deps.is_empty(), "z cannot carry the dependency");
        assert!(m.out.orphan_deps.contains(&y), "{:?}", m.out.orphan_deps);
        assert_eq!(
            m.out.orphan_hints.get(&z),
            Some(&[y].into_iter().collect()),
            "the hinted segment that could not carry it is named"
        );
        assert_eq!(m.orphan_ids.get(&id), Some(&y), "y is above named_high 0");
    }

    /// M17 c8 F3: a mark records what `PinSource::add_generation` said at its
    /// start (before the roots), so a delete judged by it can tell that the
    /// holds of a backend add came or moved afterwards. Mutation: drop the
    /// `add_gen` read in `Stage::Init` (the recorded value stays `None`).
    #[test]
    fn a_mark_records_the_generation_of_the_backend_adds_holds() {
        let mut s = Sim::new(SimCfg::new(16 << 10, IdLen::Sixteen));
        s.set_retain(1);
        for i in 0..3 {
            s.write(i, 500 + i);
            s.commit().expect("commit");
        }
        let seen = |s: &mut Sim, generation: Option<u64>| {
            s.store.set_add_generation(generation);
            let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new());
            s.with_view(|v| m.run(v)).expect("mark");
            m.into_liveness().add_gen
        };
        assert_eq!(seen(&mut s, None), None);
        assert_eq!(seen(&mut s, Some(4)), Some(4));
        assert_eq!(seen(&mut s, Some(5)), Some(5));
    }

    /// K3, K4 (run C): a mark told to record for the remote half names every
    /// pinned FULL's objects (the pin's FULL is below the retained set) and
    /// the tip root's hints into earlier-epoch segments, footer-confirmed; a
    /// mark that is not told records nothing, so phase 1 is unchanged.
    #[test]
    fn a_remote_mark_records_pin_names_and_confirmed_tip_hints() {
        use crate::remote::vouch::FooterCheck;
        use lunix_iface::crypto::CommitCodec;
        use lunix_iface::store::{CommitStore, PinKind, PinRoot};
        const CS: u32 = 16 << 10;
        let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
        cfg.segment_target = u64::from(CS) * 2;
        let mut s = Sim::new(cfg);
        s.set_retain(1);
        for i in 0..5 {
            s.write(i, 300 + i);
            s.commit().expect("commit");
        }
        let pinned = CommitSeq(1);
        s.store.set_pins(vec![PinRoot {
            kind: PinKind::Unpublished,
            name: pinned.to_string(),
            commit_seq: pinned,
            deadline: None,
        }]);
        let bytes = CommitStore::get(&s.store, pinned).expect("the pinned commit exists");
        let Commit::Full(f) = s.commit_codec.open_commit(pinned, &bytes).expect("open") else {
            panic!("the pinned commit is a FULL");
        };
        assert!(
            !s.retained.iter().any(|c| c.common().commit_seq == pinned),
            "the pin is below the retained set"
        );
        let named: BTreeSet<u64> = f
            .new_segments
            .iter()
            .chain(&f.map_packs)
            .chain(&f.index_packs)
            .chain(f.map_root.pack.iter())
            .map(|id| id.raw())
            .collect();
        assert!(!named.is_empty(), "the pinned FULL names objects");

        let mut plain = Mark::new(s.cfg.gc, 0, BTreeSet::new());
        s.with_view(|v| plain.run(v)).expect("plain mark");
        let l = plain.into_liveness();
        assert!(
            l.pin_names.is_empty() && l.tip_hinted.is_empty(),
            "phase 1 records nothing"
        );

        let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new()).with_remote(RemoteMark {
            pin_names: true,
            tip_hints_below: Some(1),
        });
        s.with_view(|v| m.run(v)).expect("remote mark");
        let l = m.into_liveness();
        assert!(
            named.is_subset(&l.pin_names),
            "{named:?} in {:?}",
            l.pin_names
        );
        let tip_segs: BTreeSet<SegId> = (0..5)
            .map(|ci| {
                let e = s.map.get(ChunkNo(ci)).expect("get").expect("populated");
                lunix_iface::map::entry_hint(&e).seg
            })
            .collect();
        let got: BTreeSet<SegId> = l.tip_hinted.iter().map(|h| h.seg).collect();
        assert_eq!(got, tip_segs, "one entry per segment the tip hints into");
        assert!(l
            .tip_hinted
            .iter()
            .all(|h| h.footer == FooterCheck::Confirmed));

        // A hint whose offset holds no such id is `NotConfirmed`, never
        // `Confirmed` (a lying footer or hint does not vouch a segment).
        let seg = *tip_segs.iter().next().expect("a tip segment");
        let e = s.map.get(ChunkNo(0)).expect("get").expect("populated");
        let prefix = e.prefix;
        let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new());
        m.tip_samples.insert(
            seg,
            (
                Hint {
                    seg,
                    off: 1,
                    clen: 1,
                },
                prefix,
            ),
        );
        s.with_view(|v| m.confirm_tip_hint(v, seg));
        assert_eq!(m.out.tip_hinted.len(), 1);
        assert_eq!(m.out.tip_hinted[0].footer, FooterCheck::NotConfirmed);

        // Epoch 0 ids are not below epoch 0: nothing is sampled.
        let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new()).with_remote(RemoteMark {
            pin_names: false,
            tip_hints_below: Some(0),
        });
        s.with_view(|v| m.run(v)).expect("remote mark");
        assert!(m.into_liveness().tip_hinted.is_empty());
    }

    /// What the delete rule reads of a mark's stale-hint decisions, sorted.
    fn decided(m: &Mark) -> String {
        let live: BTreeSet<(SegId, u32, u32, u64)> = m
            .out
            .live
            .iter()
            .flat_map(|(seg, v)| v.iter().map(|x| (*seg, x.hint.off, x.hint.clen, x.ci)))
            .collect();
        format!(
            "{live:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{} {}\n{:?}",
            m.out.deps,
            m.out.orphan_deps,
            m.out.unindexed,
            m.out.unresolved_missing,
            m.out.unresolved,
            m.out.live_count,
            m.orphan_ids
        )
    }

    /// The stale pass over `recs` (prefix, hint; the record's `ci` is its
    /// position): buffered by prefix and drained, as the footer pass does.
    fn stale_pass(s: &Sim, existing: &[SegId], recs: &[(IdPrefix, Hint)], batch: usize) -> Mark {
        let (m, res) = stale_pass_over(s, None, existing, recs, batch);
        res.expect("drain unit");
        assert_eq!(m.buffered_len(), 0, "every stale hint was decided");
        m
    }

    /// `stale_pass` over `index` (the volume's when `None`); the mark and the
    /// first error of the drain.
    fn stale_pass_over(
        s: &Sim,
        index: Option<&dyn ChunkIndex>,
        existing: &[SegId],
        recs: &[(IdPrefix, Hint)],
        batch: usize,
    ) -> (Mark, Result<()>) {
        let mut cfg = s.cfg.gc;
        cfg.resolve_batch = batch;
        cfg.index_cross_check = true;
        let mut m = Mark::new(cfg, 0, BTreeSet::new());
        m.existing = existing.iter().copied().collect();
        m.id_bits = 0;
        m.stale_buckets = vec![Blocks::default()];
        for (i, (prefix, hint)) in recs.iter().enumerate() {
            let rec = StaleRec {
                prefix: *prefix,
                hint: *hint,
                ci: i as u64,
            };
            m.own_bytes += m.stale_buckets[0].push(rec).expect("block");
            m.stale_n += 1;
        }
        let run = |v: &GcView<'_>, m: &mut Mark| -> Result<()> {
            m.out.runs = v.index.all_runs()?;
            m.begin_drain();
            while m.drain.is_some() {
                m.drain_unit(v)?;
            }
            Ok(())
        };
        let res = match index {
            Some(ix) => s.with_index_view(ix, |v| run(v, &mut m)),
            None => s.with_view(|v| run(v, &mut m)),
        };
        (m, res)
    }

    /// M17 c17: a stale hint whose index candidate is in a segment the
    /// listing lacks resolves to nothing and names both, on the per-entry path
    /// and on the stale pass with its confirm pass.
    #[test]
    fn an_unconfirmed_candidate_in_a_missing_segment_is_recorded() {
        const CS: u32 = 16 << 10;
        let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
        cfg.segment_target = u64::from(CS) * 8;
        let mut s = Sim::new(cfg);
        for i in 0..16 {
            s.write(i, 200 + i);
        }
        s.commit().expect("commit");
        let hint_of = |ci: u64| {
            let e = s.map.get(ChunkNo(ci)).expect("get").expect("populated");
            lunix_iface::map::entry_hint(&e)
        };
        let (y, z) = (hint_of(1).seg, hint_of(12).seg);
        assert_ne!(y, z, "two segments");
        SegmentStore::delete(&s.store, y).expect("the segment is lost");
        let gone = ObjId::new(0, 999_999).expect("id");
        let prefix = IdPrefix::of(
            &s.codec.chunk_id(ExtentKind::Data, &data_of(201, CS)),
            IdLen::Sixteen,
        );
        let bogus = |seg| Hint {
            seg,
            off: 1,
            clen: 1,
        };
        for (hinted, want) in [(z, vec![y]), (gone, vec![y, gone])] {
            let want: BTreeSet<SegId> = want.into_iter().collect();
            let mut oracle = Mark::new(s.cfg.gc, 0, BTreeSet::new());
            oracle.existing = [z].into_iter().collect();
            s.with_view(|v| oracle.stale(v, &prefix, bogus(hinted), 0))
                .expect("stale");
            assert_eq!(oracle.out.unresolved_missing, want, "per-entry");
            let m = stale_pass(&s, &[z], &[(prefix, bogus(hinted))], 8);
            assert_eq!(m.out.unresolved_missing, want, "batched");
        }
    }

    /// M17 c17: a whole mark over a lost segment names it, hint-only on a lean
    /// volume and through the index otherwise, on both resolve paths.
    #[test]
    fn a_mark_records_a_lost_segment_its_entries_point_into() {
        const CS: u32 = 16 << 10;
        for id_len in [IdLen::Zero, IdLen::Sixteen] {
            for resolve_batch in [0, 8] {
                let mut cfg = SimCfg::new(CS, id_len);
                cfg.segment_target = u64::from(CS) * 8;
                let mut s = Sim::new(cfg);
                for i in 0..16 {
                    s.write(i, 200 + i);
                }
                s.commit().expect("commit");
                let e = s.map.get(ChunkNo(1)).expect("get").expect("populated");
                let lost = lunix_iface::map::entry_hint(&e).seg;
                let mut gc = s.cfg.gc;
                gc.resolve_batch = resolve_batch;
                let mark = |s: &mut Sim| {
                    let mut m = Mark::new(gc, 0, BTreeSet::new());
                    s.with_view(|v| m.run(v)).expect("mark");
                    m.into_liveness()
                };
                assert!(mark(&mut s).unresolved_missing.is_empty());
                SegmentStore::delete(&s.store, lost).expect("the segment is lost");
                let l = mark(&mut s);
                assert!(l.unresolved > 0);
                assert_eq!(
                    l.unresolved_missing,
                    BTreeSet::from([lost]),
                    "{id_len:?} {resolve_batch}"
                );
            }
        }
    }

    /// The four outcomes of a stale hint (a copy confirmed whether the hinted
    /// segment exists or not; none confirmed, the segment kept or not), the
    /// same prefix twice, over every slice size: the decisions of the
    /// per-entry `stale`, and the two mutants of the stale pass change them.
    #[test]
    fn the_stale_pass_decides_each_outcome_as_the_per_entry_lookup_does() {
        const CS: u32 = 16 << 10;
        let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
        cfg.segment_target = u64::from(CS) * 8;
        let mut s = Sim::new(cfg);
        for i in 0..16 {
            s.write(i, 200 + i);
        }
        s.commit().expect("commit");
        let hint_of = |ci: u64| {
            let e = s.map.get(ChunkNo(ci)).expect("get").expect("populated");
            lunix_iface::map::entry_hint(&e)
        };
        let (y, z) = (hint_of(1).seg, hint_of(12).seg);
        assert_ne!(y, z, "two segments");
        let gone = ObjId::new(0, 999_999).expect("id");
        let known = IdPrefix::of(
            &s.codec.chunk_id(ExtentKind::Data, &data_of(201, CS)),
            IdLen::Sixteen,
        );
        let known2 = IdPrefix::of(
            &s.codec.chunk_id(ExtentKind::Data, &data_of(205, CS)),
            IdLen::Sixteen,
        );
        let unknown = IdPrefix::of(&ChunkId([0x5a; 32]), IdLen::Sixteen);
        let unknown2 = IdPrefix::of(&ChunkId([0xa5; 32]), IdLen::Sixteen);
        let bogus = |seg| Hint {
            seg,
            off: 1,
            clen: 1,
        };
        let recs = [
            (known, bogus(z)),
            (known, bogus(gone)),
            (known2, bogus(gone)),
            (unknown, bogus(z)),
            (unknown2, bogus(gone)),
            (unknown, bogus(y)),
        ];
        let mut oracle = Mark::new(s.cfg.gc, 0, BTreeSet::new());
        oracle.existing = [y, z].into_iter().collect();
        for (i, (p, h)) in recs.iter().enumerate() {
            s.with_view(|v| oracle.stale(v, p, *h, i as u64))
                .expect("stale");
        }
        assert_eq!(oracle.out.unresolved, 3, "three hints resolve to nothing");
        assert!(oracle.out.unindexed.contains(&z) && oracle.out.unindexed.contains(&y));
        assert!(!oracle.out.orphan_deps.is_empty());
        let want = decided(&oracle);
        for batch in [1usize, 2, 3, 1 << 16] {
            let m = stale_pass(&s, &[y, z], &recs, batch);
            assert_eq!(decided(&m), want, "batch {batch}");
        }
        for mutant in [
            FinishMutant::StaleSliceBorder,
            FinishMutant::StaleFallbackDropped,
        ] {
            FINISH_MUTANT.with(|c| c.set(mutant));
            let m = stale_pass(&s, &[y, z], &recs, 3);
            FINISH_MUTANT.with(|c| c.set(FinishMutant::None));
            assert_ne!(decided(&m), want, "{mutant:?} went unseen");
        }
    }

    /// An index that delegates to `inner` but cannot answer a prefix lookup
    /// (`Unsupported`, as `LsmIndex` does for another `id_len`): the per-prefix
    /// lookup when `single`, the batched one when `batched`.
    struct NoPrefix<'a> {
        inner: &'a dyn ChunkIndex,
        single: bool,
        batched: bool,
    }

    fn unsupported() -> Error {
        Error::Unsupported {
            what: "prefix lookup",
        }
    }

    impl ChunkIndex for NoPrefix<'_> {
        fn set_dedup_scope(&self, epoch: u64) {
            self.inner.set_dedup_scope(epoch)
        }
        fn vouch_for_dedup(&self, scope: u64, segs: &[SegId]) {
            self.inner.vouch_for_dedup(scope, segs)
        }
        fn dedup_scope(&self) -> u64 {
            self.inner.dedup_scope()
        }
        fn set_dedup_floor_epoch(&self, epoch: u64) -> Result<()> {
            self.inner.set_dedup_floor_epoch(epoch)
        }
        fn dedup_floor_epoch(&self) -> u64 {
            self.inner.dedup_floor_epoch()
        }
        fn get_for_dedup(&self, id: &ChunkId) -> Result<Option<lunix_iface::index::DedupHit>> {
            self.inner.get_for_dedup(id)
        }
        fn get(&self, id: &ChunkId) -> Result<Option<IndexedChunk>> {
            self.inner.get(id)
        }
        fn get_by_prefix(&self, prefix: &IdPrefix) -> Result<Vec<IndexedChunk>> {
            if self.single {
                Err(unsupported())
            } else {
                self.inner.get_by_prefix(prefix)
            }
        }
        fn get_by_prefixes(&self, prefixes: &[IdPrefix]) -> Result<Vec<Vec<IndexedChunk>>> {
            if self.batched {
                Err(unsupported())
            } else {
                self.inner.get_by_prefixes(prefixes)
            }
        }
        fn insert(&self, id: ChunkId, hint: Hint) -> Result<()> {
            self.inner.insert(id, hint)
        }
        fn relocate(&self, id: &ChunkId, old: &Hint, new: &Hint) -> Result<bool> {
            self.inner.relocate(id, old, new)
        }
        fn mark_condemned(&self, seg: SegId) -> Result<()> {
            self.inner.mark_condemned(seg)
        }
        fn unmark_condemned(&self, seg: SegId) -> Result<()> {
            self.inner.unmark_condemned(seg)
        }
        fn condemned(&self) -> Result<Vec<SegId>> {
            self.inner.condemned()
        }
        fn drop_segment(&self, seg: SegId) -> Result<()> {
            self.inner.drop_segment(seg)
        }
        fn persist(&self, upto_seg: SegId) -> Result<Vec<RunRef>> {
            self.inner.persist(upto_seg)
        }
        fn runs(&self) -> Result<Vec<RunRef>> {
            self.inner.runs()
        }
        fn all_runs(&self) -> Result<Vec<RunRef>> {
            self.inner.all_runs()
        }
        fn catch_up(
            &self,
            segments: &[SegId],
            footers: &dyn lunix_iface::store::SegmentFooters,
        ) -> Result<lunix_iface::index::CatchUpReport> {
            self.inner.catch_up(segments, footers)
        }
        fn rebuild(
            &self,
            segments: &[SegId],
            footers: &dyn lunix_iface::store::SegmentFooters,
        ) -> Result<()> {
            self.inner.rebuild(segments, footers)
        }
        fn delete_run(&self, _run: RunRef) -> Result<u64> {
            // The mark never deletes a run; only the collector may (G22).
            unreachable!("the mark does not delete index runs")
        }
        fn iter_entries(&self, f: &mut dyn FnMut(&IndexedChunk)) -> Result<()> {
            self.inner.iter_entries(f)
        }
        fn mode(&self) -> lunix_iface::index::IndexMode {
            self.inner.mode()
        }
        fn lost_state(&self) -> bool {
            self.inner.lost_state()
        }
    }

    /// Review 50: an `Unsupported` answer to a prefix lookup on a volume that
    /// has prefixes is not "no candidates". The stale pass (batched, and the
    /// cross-check against the per-prefix answer) and the per-entry `stale`
    /// fail the mark with `Corrupt` and count nothing as unresolved: read as
    /// empty, a hint whose segment is gone is "unresolved", the copy the
    /// index would have named is unreferenced and the delete takes it.
    #[test]
    fn an_index_that_cannot_answer_a_prefix_fails_the_stale_lookup_closed() {
        const CS: u32 = 16 << 10;
        let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
        cfg.segment_target = u64::from(CS) * 8;
        let mut s = Sim::new(cfg);
        for i in 0..4 {
            s.write(i, 200 + i);
        }
        s.commit().expect("commit");
        let gone = ObjId::new(0, 999_999).expect("id");
        // A prefix the index has no copy for: the batched answer is empty and
        // equals the per-prefix answer the cross-check reads as empty.
        let unknown = IdPrefix::of(&ChunkId([0x5a; 32]), IdLen::Sixteen);
        let hint = Hint {
            seg: gone,
            off: 1,
            clen: 1,
        };
        let recs = [(unknown, hint)];
        // State exists: with a working index the hint is decided and counted.
        let ok = stale_pass(&s, &[], &recs, 4);
        assert_eq!(ok.out.unresolved, 1, "the control resolves to nothing");
        for (name, single, batched) in [
            ("batched lookup", false, true),
            ("cross-check lookup", true, false),
            ("both", true, true),
        ] {
            let ix = NoPrefix {
                inner: &*s.index,
                single,
                batched,
            };
            let (m, res) = stale_pass_over(&s, Some(&ix), &[], &recs, 4);
            let err = res.expect_err(name);
            assert_eq!(err.kind(), ErrorKind::Corrupt, "{name}: {err}");
            assert!(
                err.to_string().contains("prefix lookup unsupported"),
                "{name}: {err}"
            );
            assert_eq!(m.out.unresolved, 0, "{name}: nothing counted unresolved");
        }
        // The per-entry path.
        let ix = NoPrefix {
            inner: &*s.index,
            single: true,
            batched: false,
        };
        let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new());
        let err = s
            .with_index_view(&ix, |v| m.stale(v, &unknown, hint, 0))
            .expect_err("per-entry stale");
        assert_eq!(err.kind(), ErrorKind::Corrupt, "{err}");
        assert!(
            err.to_string().contains("prefix lookup unsupported"),
            "{err}"
        );
        assert_eq!(m.out.unresolved, 0, "per-entry: nothing counted unresolved");
    }

    /// A lean volume makes no stale records, so a stale lookup there is a bug
    /// the collector stops on in debug builds.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lean volume")]
    fn a_stale_lookup_on_a_lean_volume_is_a_bug() {
        let s = Sim::new(SimCfg::new(16 << 10, IdLen::Zero));
        let prefix = IdPrefix::of(&ChunkId([1; 32]), IdLen::Zero);
        let hint = Hint {
            seg: ObjId::new(0, 1).expect("id"),
            off: 1,
            clen: 1,
        };
        let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new());
        let _ = s.with_view(|v| m.stale(v, &prefix, hint, 0));
    }

    /// The same for the batched pass.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "lean volume")]
    fn a_stale_pass_on_a_lean_volume_is_a_bug() {
        let s = Sim::new(SimCfg::new(16 << 10, IdLen::Zero));
        let prefix = IdPrefix::of(&ChunkId([1; 32]), IdLen::Zero);
        let hint = Hint {
            seg: ObjId::new(0, 1).expect("id"),
            off: 1,
            clen: 1,
        };
        let _ = stale_pass_over(&s, None, &[], &[(prefix, hint)], 4);
    }

    // ----------------------------------------------------- the Hold stage

    use lunix_format::segment::FooterBody;
    use lunix_format::{Codec, Level};
    use lunix_iface::crypto::EncodingDesc;
    use lunix_iface::store::{SegmentInfo, SegmentStore, SegmentWriter};

    const CS: u32 = 16 << 10;

    /// A segment store whose `footer` fails for one segment.
    struct Failing<'a> {
        inner: &'a dyn SegmentStore,
        bad: SegId,
    }

    impl SegmentStore for Failing<'_> {
        fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
            self.inner.read_extent_cached(hint, out)
        }
        fn reject_extent(&self, hint: &Hint) {
            self.inner.reject_extent(hint);
        }
        fn list_local(&self) -> Result<Vec<SegmentInfo>> {
            self.inner.list_local()
        }
        fn has_remote_tier(&self) -> bool {
            self.inner.has_remote_tier()
        }
        fn open_segment(&self) -> Result<Box<dyn SegmentWriter>> {
            self.inner.open_segment()
        }
        fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()> {
            self.inner.read_extent(hint, out)
        }
        fn locate(&self, hint: &Hint) -> Result<lunix_iface::store::ExtentLocation> {
            self.inner.locate(hint)
        }
        fn footer(&self, seg: SegId) -> Result<FooterBody> {
            if seg == self.bad {
                return Err(Error::invalid("torn footer"));
            }
            self.inner.footer(seg)
        }
        fn list(&self) -> Result<Vec<SegmentInfo>> {
            self.inner.list()
        }
        fn size(&self, seg: SegId) -> Result<Option<u64>> {
            self.inner.size(seg)
        }
        fn delete(&self, seg: SegId) -> Result<u64> {
            self.inner.delete(seg)
        }
    }

    /// `n` chunks, one commit each: one segment per chunk (seed `100 + i`).
    fn volume(n: u64) -> Sim {
        let mut cfg = SimCfg::new(CS, IdLen::Sixteen);
        cfg.chunk_count = n.max(8);
        cfg.segment_target = u64::from(CS) * 2;
        let mut s = Sim::new(cfg);
        for i in 0..n {
            s.write(i, 100 + i);
            s.commit().expect("commit");
        }
        s
    }

    fn seg_of(s: &Sim, ci: u64) -> SegId {
        let e = s.map.get(ChunkNo(ci)).expect("get").expect("populated");
        lunix_iface::map::entry_hint(&e).seg
    }

    fn id_of(s: &Sim, ci: u64) -> ChunkId {
        s.codec.chunk_id(ExtentKind::Data, &data_of(100 + ci, CS))
    }

    /// A mark at the start of its `Hold` stage: every listed segment is dead
    /// for it, `pending` are its pending orphan ids.
    fn at_hold(s: &Sim, pending: &[(ChunkId, SegId)]) -> Mark {
        let mut m = Mark::new(s.cfg.gc, 0, BTreeSet::new());
        let mut segs = SegmentStore::list(&s.store).expect("list");
        segs.sort_unstable_by_key(|x| x.seg);
        m.out.segments = segs;
        m.orphan_ids = pending.iter().copied().collect();
        m.stage = Stage::Finish {
            segs: Vec::new(),
            next: 0,
        };
        m
    }

    /// Runs the mark to the end; returns the number of `unit` calls.
    fn run_counting(s: &Sim, m: &mut Mark, store: Option<&dyn SegmentStore>) -> usize {
        let mut units = 0;
        s.with_view(|v| {
            let view = GcView {
                segments: store.unwrap_or(v.segments),
                ..*v
            };
            loop {
                units += 1;
                if m.unit(&view).expect("unit") {
                    break;
                }
            }
        });
        units
    }

    /// An unreadable footer holds the segment for every pending copy (and is
    /// counted), the readable ones only for the ids they hold.
    #[test]
    fn an_unreadable_footer_holds_the_segment_for_every_pending_copy() {
        let s = volume(6);
        let (c1, c2) = (seg_of(&s, 5), seg_of(&s, 4));
        let mut m = at_hold(&s, &[(id_of(&s, 0), c1), (id_of(&s, 1), c2)]);
        let bad = seg_of(&s, 3);
        let failing = Failing {
            inner: &s.store,
            bad,
        };
        run_counting(&s, &mut m, Some(&failing));
        let h = &m.out.orphan_holds;
        assert_eq!(
            h[&bad],
            [c1, c2].into_iter().collect(),
            "all pending copies"
        );
        assert_eq!(h[&seg_of(&s, 0)], [c1].into_iter().collect());
        assert_eq!(h[&seg_of(&s, 1)], [c2].into_iter().collect());
        assert!(
            !h.contains_key(&seg_of(&s, 2)),
            "a readable, unrelated segment"
        );
        assert_eq!((m.out.hold_footers, m.out.hold_failed), (6, 1));
        assert!(m.out.hold_ran);
    }

    /// A second dead segment that holds the same pending id (an older
    /// duplicate) is held as well.
    #[test]
    fn two_dead_holders_of_one_pending_id_are_both_held() {
        let s = volume(4);
        let data = data_of(100, CS);
        let id = id_of(&s, 0);
        let mut ext = Vec::new();
        s.codec
            .seal(
                ExtentKind::Data,
                &id,
                &EncodingDesc {
                    codec: Codec::Raw,
                    level: Level(0),
                    ulen: CS,
                    dict_id: None,
                },
                &data,
                &mut ext,
            )
            .expect("seal");
        let mut w = s.store.open_segment().expect("open");
        w.append_extent(&id, None, &ext).expect("append");
        let dup = w.seal(None).expect("seal segment").seg;
        let first = seg_of(&s, 0);
        assert_ne!(first, dup);
        let copy = seg_of(&s, 3);
        let mut m = at_hold(&s, &[(id, copy)]);
        run_counting(&s, &mut m, None);
        let want: BTreeSet<SegId> = [copy].into_iter().collect();
        assert_eq!(m.out.orphan_holds.get(&first), Some(&want));
        assert_eq!(m.out.orphan_holds.get(&dup), Some(&want));
        assert_eq!(m.out.orphan_holds.len(), 2);
    }

    /// More dead segments than one `Hold` unit reads: the stage spans units
    /// and a holder in the last one is still found.
    #[test]
    fn the_hold_stage_spans_units() {
        let n = 3 * HOLD_FOOTERS_PER_UNIT as u64 + 5;
        let s = volume(n);
        let copy = seg_of(&s, 1);
        let last = n - 1;
        let mut m = at_hold(
            &s,
            &[
                (id_of(&s, 0), copy),
                (id_of(&s, last), copy),
                (id_of(&s, 40), copy),
            ],
        );
        let units = run_counting(&s, &mut m, None);
        // One Finish unit, then ceil(n / 32) Hold units.
        let hold_units = (n as usize).div_ceil(HOLD_FOOTERS_PER_UNIT);
        assert!(hold_units >= 3);
        assert_eq!(units, 1 + hold_units);
        let h = &m.out.orphan_holds;
        for ci in [0, 40, last] {
            assert!(h.contains_key(&seg_of(&s, ci)), "chunk {ci}");
        }
        assert_eq!(h.len(), 3);
        assert_eq!(m.out.hold_footers, n);
    }

    /// Review N11: past the bound the ids are not kept (memory), their copies
    /// hold every dead segment instead.
    #[test]
    fn past_the_bound_the_copies_hold_every_dead_segment() {
        let s = volume(5);
        let mut m = at_hold(&s, &[]);
        m.max_orphan_ids = 1;
        let (c1, c2) = (seg_of(&s, 4), seg_of(&s, 3));
        m.orphan_dep(seg_of(&s, 0), c1, id_of(&s, 0));
        m.orphan_dep(seg_of(&s, 0), c2, id_of(&s, 1));
        assert_eq!(m.orphan_ids.len(), 1);
        assert_eq!(m.orphan_overflow, [c2].into_iter().collect());
        assert!(m.heap_bytes() >= 2 * 100);
        run_counting(&s, &mut m, None);
        let h = &m.out.orphan_holds;
        assert_eq!(h[&seg_of(&s, 0)], [c1, c2].into_iter().collect());
        assert_eq!(h[&seg_of(&s, 2)], [c2].into_iter().collect());
    }

    /// A churned index like the B2 cell's: `runs` runs of `per_run` entries
    /// drawn from `pool` ids (an id sits in several runs, the newest decides),
    /// ids uniform over the key space. Returns the newest hint of every id.
    fn churned(
        dir: &std::path::Path,
        pool: u64,
        runs: u64,
        per_run: u64,
        max_runs: usize,
    ) -> (lunix_index::LsmIndex, Vec<(ChunkId, Hint)>) {
        use lunix_index::{IndexOptions, LsmIndex};
        let mix = |mut x: u64| {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        };
        let id_of = |n: u64| {
            let mut b = [0u8; 32];
            for (i, w) in b.chunks_mut(8).enumerate() {
                w.copy_from_slice(&mix(n.wrapping_mul(4).wrapping_add(i as u64)).to_be_bytes());
            }
            ChunkId(b)
        };
        let lsm = LsmIndex::open_with(
            dir,
            Arc::new(crate::tests::sim::RunIds(
                std::sync::atomic::AtomicU64::new(1 << 39),
            )),
            IdLen::Sixteen,
            IndexOptions {
                max_runs_per_level: max_runs,
            },
        )
        .expect("open");
        let mut newest: std::collections::HashMap<ChunkId, Hint> = std::collections::HashMap::new();
        let mut rng = 1u64;
        for round in 1..=runs {
            for j in 0..per_run {
                rng = mix(rng);
                let id = id_of(rng % pool);
                let hint = Hint {
                    seg: ObjId::new(0, round).expect("seg"),
                    off: u32::try_from(j).expect("off"),
                    clen: 100,
                };
                lsm.insert(id, hint).expect("insert");
                newest.insert(id, hint);
            }
            lsm.persist(ObjId::new(0, round).expect("seg"))
                .expect("persist");
        }
        let mut all: Vec<(ChunkId, Hint)> = newest.into_iter().collect();
        all.sort_unstable_by_key(|(id, _)| *id);
        (lsm, all)
    }

    /// Drains a lookup pass of `ids` (every one of them pending with its
    /// newest hint) over `lsm` with `bits` bucket bits; returns the mark and
    /// the index bytes read by each unit.
    fn resolve_pass(
        s: &Sim,
        lsm: &lunix_index::LsmIndex,
        ids: &[(ChunkId, Hint)],
        bits: u32,
        batch: usize,
    ) -> (Mark, Vec<u64>) {
        let mut cfg = s.cfg.gc;
        cfg.resolve_batch = batch;
        cfg.index_cross_check = true;
        let mut m = Mark::new(cfg, 0, BTreeSet::new());
        m.id_bits = bits;
        m.id_buckets = (0..1usize << bits).map(|_| Blocks::default()).collect();
        // Arrival order is the segments' order: unrelated to the ids.
        let mut order: Vec<usize> = (0..ids.len()).collect();
        order.sort_unstable_by_key(|i| {
            (*i as u64)
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .rotate_left(29)
        });
        for ci in order {
            let (id, hint) = &ids[ci];
            let p = Pending {
                id: *id,
                hint: *hint,
                ci: ci as u64,
            };
            let b = m.id_bucket(id);
            m.own_bytes += m.id_buckets[b].push(p).expect("block");
            m.pending_n += 1;
        }
        let mut per_unit = Vec::new();
        s.with_index_view(lsm, |v| {
            m.out.runs = v.index.all_runs().expect("runs");
            m.begin_drain();
            while m.drain.is_some() {
                let before = v.index.read_stats().bytes;
                m.drain_unit(v).expect("drain unit");
                per_unit.push(v.index.read_stats().bytes - before);
            }
        });
        assert_eq!(m.buffered_len(), 0, "every entry was decided");
        (m, per_unit)
    }

    fn index_len(lsm: &lunix_index::LsmIndex) -> u64 {
        lsm.runs().expect("runs").iter().map(|r| r.size_bytes).sum()
    }

    fn files_len(lsm: &lunix_index::LsmIndex) -> u64 {
        lsm.all_runs()
            .expect("runs")
            .iter()
            .map(|r| r.size_bytes)
            .sum()
    }

    /// One lookup unit reads about its budget of the index, whatever the
    /// number of buckets (few buckets: a bucket is most of the key space) and
    /// however sparse the ids are, and the pass reads each byte of the index
    /// about once (P2 slicecap). Before: a slice of `resolve_batch` ids taken
    /// from one bucket in arrival order spanned the whole key space and read
    /// the whole index.
    #[test]
    fn a_lookup_unit_reads_about_its_byte_budget() {
        let s = Sim::new(SimCfg::new(16 << 10, IdLen::Sixteen));
        let dir = tempfile::tempdir().expect("dir");
        let (lsm, all) = churned(dir.path(), 100_000, 12, 30_000, 1000);
        let total = index_len(&lsm);
        assert!(total > 3 * SLICE_BYTES, "an index of many budgets: {total}");
        let sparse: Vec<(ChunkId, Hint)> = all.iter().step_by(150).copied().collect();
        for (name, ids, bits) in [
            ("one bucket", &all, 0u32),
            ("a few buckets", &all, 3),
            ("many buckets", &all, 13),
            ("sparse ids, one bucket", &sparse, 0),
            ("sparse ids, many buckets", &sparse, 13),
        ] {
            let (m, per_unit) = resolve_pass(&s, &lsm, ids, bits, 16_384);
            let worst = per_unit.iter().copied().max().unwrap_or(0);
            let read: u64 = per_unit.iter().sum();
            assert!(read > 0, "{name}: the pass read the index");
            assert_eq!(m.out.live_count, ids.len() as u64, "{name}: every id live");
            assert_eq!(m.out.costs.index_mismatch, 0, "{name}");
            assert!(
                worst <= 2 * SLICE_BYTES,
                "{name}: one unit read {worst} bytes (budget {SLICE_BYTES}, index {total})"
            );
            if ids.len() == all.len() {
                assert!(
                    read <= 2 * total,
                    "{name}: the pass read {read} bytes of an index of {total}"
                );
            } else {
                assert!(
                    read <= ids.len() as u64 * SPARSE_ID_BYTES,
                    "{name}: {read} bytes for {} sparse ids",
                    ids.len()
                );
            }
        }
    }

    /// Cutting by key range changes no decision: every id is resolved exactly
    /// once, with its newest copy, at every batch size (equal to `get`: the
    /// cross-check of each slice), and the two mutants of the byte bound are
    /// caught (no bound: a unit reads far over its budget; a lost tail: ids
    /// are never decided).
    #[test]
    fn the_byte_bound_changes_no_decision_and_its_mutants_are_seen() {
        let s = Sim::new(SimCfg::new(16 << 10, IdLen::Sixteen));
        let dir = tempfile::tempdir().expect("dir");
        let (lsm, all) = churned(dir.path(), 60_000, 8, 50_000, 1000);
        let total = index_len(&lsm);
        assert!(total > 2 * SLICE_BYTES, "{total}");
        let want = |m: &Mark| {
            let mut got: Vec<(u64, Hint)> = m
                .out
                .live
                .values()
                .flatten()
                .map(|e| (e.ci, e.hint))
                .collect();
            got.sort_unstable_by_key(|(ci, _)| *ci);
            got
        };
        let expect: Vec<(u64, Hint)> = all
            .iter()
            .enumerate()
            .map(|(ci, (_, h))| (ci as u64, *h))
            .collect();
        for (bits, batch) in [(0u32, 16_384usize), (0, 7), (2, 1), (8, 100), (13, 1 << 20)] {
            let (m, _) = resolve_pass(&s, &lsm, &all, bits, batch);
            assert_eq!(want(&m), expect, "bits {bits} batch {batch}");
            // No slice is over `resolve_batch` ids.
            assert!(
                m.out.costs.index_batches >= all.len().div_ceil(batch) as u64,
                "bits {bits} batch {batch}: {} slices",
                m.out.costs.index_batches
            );
        }
        FINISH_MUTANT.with(|c| c.set(FinishMutant::SliceUnbounded));
        let (_, per_unit) = resolve_pass(&s, &lsm, &all, 8, 1 << 20);
        FINISH_MUTANT.with(|c| c.set(FinishMutant::None));
        let worst = per_unit.iter().copied().max().unwrap_or(0);
        assert!(
            worst > 2 * SLICE_BYTES,
            "the unbounded slice reads over its budget: {worst}"
        );
        FINISH_MUTANT.with(|c| c.set(FinishMutant::CutTailDropped));
        let (m, _) = resolve_pass(&s, &lsm, &all, 0, 1_000);
        FINISH_MUTANT.with(|c| c.set(FinishMutant::None));
        assert_ne!(want(&m), expect, "a lost tail changes the decisions");
    }

    /// The slice is sized from the runs the index serves, not from the files
    /// in its directory: the runs a merge replaced stay there until the delete
    /// phase removes them, and counting them cut the slices to a tenth of
    /// their budget (found in the B2 cell once the merges ran).
    #[test]
    fn the_slice_is_sized_from_the_live_runs_not_the_files() {
        let s = Sim::new(SimCfg::new(16 << 10, IdLen::Sixteen));
        let dir = tempfile::tempdir().expect("dir");
        let (lsm, all) = churned(dir.path(), 400_000, 24, 40_000, 3);
        let (live, files) = (index_len(&lsm), files_len(&lsm));
        assert!(live > 3 * SLICE_BYTES, "{live}");
        assert!(
            files > 2 * live,
            "merged-away files stay: {files} files, {live} live"
        );
        let (m, per_unit) = resolve_pass(&s, &lsm, &all, 13, 1 << 20);
        assert_eq!(m.out.live_count, all.len() as u64);
        let worst = per_unit.iter().copied().max().unwrap_or(0);
        assert!(worst <= 2 * SLICE_BYTES, "one unit read {worst} bytes");
        // About one unit per budget of the live index (a unit is a slice of
        // the lookup pass, plus the few units of the other stages).
        let units = per_unit.iter().filter(|b| **b > 0).count() as u64;
        assert!(
            units <= 2 * (live / SLICE_BYTES + 1),
            "{units} lookup units for {live} live bytes ({files} bytes of files)"
        );
    }

    /// A stale slice is cut by planned bytes too: a prefix lookup cannot use
    /// the filters, so each hint reads a block of every live run, and a pass of
    /// a few hundred hints over an index of many runs read ten times its budget
    /// in one unit (256 hints x 12 runs x 4 KiB, with `SLICE_MIN`).
    #[test]
    fn a_stale_unit_reads_about_its_byte_budget() {
        let s = Sim::new(SimCfg::new(16 << 10, IdLen::Sixteen));
        let dir = tempfile::tempdir().expect("dir");
        let (lsm, all) = churned(dir.path(), 100_000, 12, 30_000, 1000);
        let runs = lsm.runs().expect("runs").len() as u64;
        assert!(runs >= 12);
        let recs: Vec<StaleRec> = all
            .iter()
            .step_by(170)
            .enumerate()
            .map(|(ci, (id, _))| StaleRec {
                prefix: IdPrefix::of(id, IdLen::Sixteen),
                hint: Hint {
                    seg: ObjId::new(0, 999_999).expect("seg"),
                    off: 1,
                    clen: 1,
                },
                ci: ci as u64,
            })
            .collect();
        assert!(recs.len() > 500);
        for bits in [0u32, 13] {
            let mut cfg = s.cfg.gc;
            cfg.resolve_batch = 16_384;
            cfg.index_cross_check = true;
            let mut m = Mark::new(cfg, 0, BTreeSet::new());
            m.id_bits = bits;
            m.stale_buckets = (0..1usize << bits).map(|_| Blocks::default()).collect();
            for r in &recs {
                let b = m.prefix_bucket(&r.prefix);
                m.own_bytes += m.stale_buckets[b].push(*r).expect("block");
                m.stale_n += 1;
            }
            let mut per_unit = Vec::new();
            s.with_index_view(&lsm, |v| {
                m.begin_drain();
                while m.stale_n > 0 {
                    let before = v.index.read_stats().bytes;
                    m.drain_unit(v).expect("drain unit");
                    per_unit.push(v.index.read_stats().bytes - before);
                }
            });
            let worst = per_unit.iter().copied().max().unwrap_or(0);
            assert!(
                m.out.costs.prefix_lookups >= recs.len() as u64,
                "bits {bits}"
            );
            assert!(
                worst <= 2 * SLICE_BYTES,
                "bits {bits}: one stale unit read {worst} bytes ({} hints, {runs} runs)",
                recs.len()
            );
        }
    }
}
