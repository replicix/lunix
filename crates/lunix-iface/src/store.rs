//! Durable object storage on the local file system: segments, map packs,
//! commits, the checkpoint, pins, GC state and the volume directory (M7).
//!
//! Every method here **blocks** (file I/O) and is called from workers, the
//! coordinator or startup code, never from a queue thread, except
//! [`SegmentStore::locate`], which only resolves a hint so the engine can
//! submit the read on its own ring.
//!
//! # Durable order
//!
//! A write that creates an object (`seal`, `put`, `store`, `put_evidence`) is
//! complete when it returns: data `fdatasync`ed, renamed into place, directory
//! `fsync`ed. A delete is `unlink` then directory `fsync`. A crash leaves the
//! old state or the new one, never a mix. Create-only objects are refused with
//! `AlreadyExists` rather than replaced.
//!
//! # Extents
//!
//! The store keeps extents as opaque, already-sealed byte strings; it parses
//! only the fixed prefix it needs to index them. **Verification is the caller's
//! single step**: `read_extent` returns the stored bytes after bounds checks
//! and the caller passes them to [`ExtentCodec::open`](crate::crypto::ExtentCodec::open),
//! which checks the 16-byte tag (D11). Segment and pack *footers* are sealed
//! through the `MetaCodec` the store was built with.

use std::collections::HashSet;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;

use lunix_format::gcfile::Condemned;
use lunix_format::local::{CheckpointSlot, DeviceRecord, LocalPins, RollbackFloor, VolumeJson};
use lunix_format::node::NodeLoc;
use lunix_format::segment::{FooterBody, TRAILER_LEN};
use lunix_format::{ChunkId, CommitSeq, Hint, ObjId, PackId, SegId, TimeMs, VolumeUuid};

use crate::error::{Error, Result};
use crate::journal::WriteSeqRange;

/// Allocates object ids (segments, map packs, index runs share one counter,
/// epoch 0 in phase 1). Ids are never reused, even after a crash (D17).
pub trait IdAllocator: Send + Sync {
    /// The next id, strictly above everything issued or observed.
    ///
    /// # Errors
    /// `Refused` when the counter is exhausted.
    fn allocate(&self) -> Result<ObjId>;

    /// The raw value of the highest id issued or observed (0 if none); this is
    /// what the checkpoint records as `id_high`.
    fn high_water(&self) -> u64;

    /// The first raw id this instance could issue since its open, taken before
    /// its first allocation: every id below it was issued by an earlier
    /// instance or observed at startup, every id this instance issues is at or
    /// above it. Remote GC releases an orphan above the mark only when it is
    /// of an earlier epoch **and** below this floor, so an id this process may
    /// still be writing (a retried cut output, an index merge) stays
    /// protected (M14, R10).
    ///
    /// The default is 0, which releases nothing: an allocator that does not
    /// know its floor fails closed. An implementation latches the value no
    /// later than its first `allocate`.
    fn open_floor(&self) -> u64 {
        0
    }

    /// Raises the floor to at least `raw` (a raw `ObjId` value): startup feeds
    /// it the checkpoint `id_high`, the highest id the chain names and the
    /// highest id on disk before the orphan sweep. Never lowers it.
    fn observe(&self, raw: u64);
}

/// A sealed segment on disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SegmentInfo {
    /// The segment.
    pub seg: SegId,
    /// File size in bytes (what the ledger charges).
    pub size_bytes: u64,
}

/// A sealed map pack on disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PackInfo {
    /// The pack.
    pub pack: PackId,
    /// File size in bytes.
    pub size_bytes: u64,
}

/// A commit object on disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CommitInfo {
    /// Its `commit_seq`.
    pub seq: CommitSeq,
    /// File size in bytes.
    pub size_bytes: u64,
}

/// Where an extent lives, for a read the engine submits on its own io_uring.
#[derive(Clone, Debug)]
pub struct ExtentLocation {
    /// The open segment file; the `Arc` keeps it valid across a delete.
    pub fd: Arc<OwnedFd>,
    /// Byte offset of the extent in the file.
    pub offset: u64,
    /// Whole extent length (`OVH + clen`).
    pub len: u32,
}

/// The result of sealing a segment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SealedSegment {
    /// The segment id.
    pub seg: SegId,
    /// Final file size.
    pub size_bytes: u64,
    /// Extents in it.
    pub extents: u32,
}

/// Appends extents to one open segment (`segments/<seg>.open`). `Send`, used
/// by one thread at a time.
pub trait SegmentWriter: Send {
    /// The id this segment will have.
    fn id(&self) -> SegId;

    /// Appends one complete sealed extent for `chunk_id` and returns its hint
    /// (`off` is the extent's offset, `clen` its payload length). `dict_id` is
    /// the zstd dictionary id of a codec-3 extent (for the footer's `dict_ids`),
    /// `None` otherwise (always in phase 1).
    ///
    /// # Errors
    /// `NoSpace`, `Io`; `Invalid` for bytes that are not an extent.
    fn append_extent(
        &mut self,
        chunk_id: &ChunkId,
        dict_id: Option<u32>,
        extent: &[u8],
    ) -> Result<Hint>;

    /// Bytes appended so far.
    fn len(&self) -> u64;

    /// True when nothing has been appended.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// True once the target size (16 MiB) is reached; the caller seals and
    /// opens the next segment.
    fn is_full(&self) -> bool;

    /// Writes the footer and trailer, makes the file durable and renames it to
    /// its sealed name. `writes` is the `write_seq` range of the data in it
    /// (`None` for compaction output). Dropping the writer without sealing
    /// abandons the segment; the file is removed now or by the open-time sweep.
    ///
    /// # Errors
    /// `NoSpace`, `Io`.
    fn seal(self: Box<Self>, writes: Option<WriteSeqRange>) -> Result<SealedSegment>;
}

/// Sealed segments. `Send + Sync`.
pub trait SegmentStore: Send + Sync {
    /// Starts a segment with a fresh id.
    fn open_segment(&self) -> Result<Box<dyn SegmentWriter>>;

    /// Appends the stored bytes of the extent at `hint` (`OVH + clen` of them)
    /// to `out`. Only sealed segments are readable; `*.open` files never are.
    ///
    /// # Errors
    /// `NotFound` for a missing segment, `Corrupt` for a hint outside the file.
    fn read_extent(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()>;

    /// [`read_extent`](Self::read_extent) that never goes to a remote
    /// backend: the extent is read from what this host holds (a local
    /// segment, or a cache of remote bytes) or it is `NotFound`. A dedup
    /// confirmation uses it, so a hit whose extent is not here is a miss and
    /// never waits on a bucket. A store with no backend reads exactly as
    /// `read_extent` does.
    ///
    /// Required, with no default body (M10 review M2): a default that fell
    /// back to `read_extent` would make a wrapper that forgot to forward it
    /// read the bucket without anything saying so (CI checks that every
    /// implementation outside the tests directories defines it).
    ///
    /// # Errors
    /// As [`read_extent`](Self::read_extent); `NotFound` also for an extent
    /// that is only remote.
    fn read_extent_cached(&self, hint: &Hint, out: &mut Vec<u8>) -> Result<()>;

    /// Tells a store that caches remote extents that the extent at `hint`
    /// failed the reader's check against its map entry (R1: a swapped,
    /// relocated or replayed extent), so it must not serve that copy again.
    /// Best effort and never an error: a store with no cache does nothing.
    /// Called only for a failed check against a map entry, never for a read
    /// that itself failed and never for a candidate named by the index.
    ///
    /// Required, with no default body, like
    /// [`read_extent_cached`](Self::read_extent_cached).
    fn reject_extent(&self, hint: &Hint);

    /// Resolves a hint to a file and range (non-blocking apart from a possible
    /// first open of the file).
    fn locate(&self, hint: &Hint) -> Result<ExtentLocation>;

    /// The decoded, authenticated footer of a sealed segment.
    ///
    /// # Errors
    /// `NotFound`, `Corrupt`, `Auth`.
    fn footer(&self, seg: SegId) -> Result<FooterBody>;

    /// All sealed segments with sizes, ascending by id.
    fn list(&self) -> Result<Vec<SegmentInfo>>;

    /// [`list`](Self::list) restricted to what this host holds: the segments
    /// whose files are on its disk. A store with no backend returns exactly
    /// `list()`. Startup accounting of the bytes on this disk uses it; the
    /// segment universe (GC's reconcile and mark) stays on `list`.
    ///
    /// Required, with no default body, like
    /// [`read_extent_cached`](Self::read_extent_cached).
    ///
    /// # Errors
    /// As [`list`](Self::list).
    fn list_local(&self) -> Result<Vec<SegmentInfo>>;

    /// Whether this store reads segments from a bucket as well as from this
    /// host. A volume with a remote tier has segments no local listing shows,
    /// so an index must not treat a segment it cannot list as gone. The
    /// default is false.
    fn has_remote_tier(&self) -> bool {
        false
    }

    /// The size of one sealed segment, `None` when it does not exist (an
    /// `.open` file is not sealed). A failed read is an error, never `None`.
    /// The default lists the whole store; a store that can look one segment up
    /// overrides it, because callers use it on paths that must not list (CI
    /// checks that every store outside the tests directories does).
    fn size(&self, seg: SegId) -> Result<Option<u64>> {
        Ok(self
            .list()?
            .into_iter()
            .find(|s| s.seg == seg)
            .map(|s| s.size_bytes))
    }

    /// Deletes a sealed segment (unlink, directory fsync) and returns the bytes
    /// freed; a missing segment frees 0 (deletes are idempotent). Callers: GC,
    /// the orphan sweep at open, and destage, which deletes the segments it
    /// sealed for a cut that failed before any durable object named them.
    /// Never delete a segment that a durable commit, the index or a pending
    /// re-hint names.
    ///
    /// A sealed segment's bytes never change: it leaves the store by unlink
    /// only (no in-place punching or zeroing), so a reader that holds the
    /// file open (an [`ExtentLocation`], a read in flight) keeps reading the
    /// bytes it opened, and a reader that opens it afterwards gets
    /// `NotFound`. The short grace of condemned segments under pressure
    /// (ADR-32 amendment) relies on this.
    fn delete(&self, seg: SegId) -> Result<u64>;

    /// The raw 64-byte trailer and the raw footer envelope of a sealed local
    /// segment, as the file holds them (checked only for length bounds; the
    /// caller authenticates them as a footer). Eviction writes them as the
    /// segment's footer sidecar before it unlinks the file.
    ///
    /// The default is `Unsupported`: a store that cannot say falls back to the
    /// caller's other way (reading through an extent's file). A store whose
    /// segment is not sealed here answers `NotFound`.
    ///
    /// # Errors
    /// `Unsupported` (the default), `NotFound`, `Corrupt`, `Io`.
    fn segment_tail(&self, seg: SegId) -> Result<([u8; TRAILER_LEN], Vec<u8>)> {
        let _ = seg;
        Err(Error::Unsupported {
            what: "segment_tail",
        })
    }
}

/// Footers by segment, as the index needs them for `catch_up` and `rebuild`.
/// Implemented for every [`SegmentStore`].
pub trait SegmentFooters {
    /// Whether the segments this reads from live in a bucket as well as on
    /// this host (see [`SegmentStore::has_remote_tier`]). The default is false.
    fn has_remote_tier(&self) -> bool {
        false
    }

    /// The footer of `seg`.
    ///
    /// # Errors
    /// `NotFound` when the segment does not exist.
    fn segment_footer(&self, seg: SegId) -> Result<FooterBody>;
}

impl<T: SegmentStore + ?Sized> SegmentFooters for T {
    fn has_remote_tier(&self) -> bool {
        SegmentStore::has_remote_tier(self)
    }

    fn segment_footer(&self, seg: SegId) -> Result<FooterBody> {
        self.footer(seg)
    }
}

/// The result of sealing a map pack.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SealedPack {
    /// The pack id.
    pub pack: PackId,
    /// Final file size.
    pub size_bytes: u64,
    /// Nodes in it.
    pub nodes: u32,
}

/// Appends map nodes to one open pack (`map/<pack>.open`).
pub trait PackWrite: Send {
    /// The id this pack will have.
    fn id(&self) -> PackId;

    /// Appends one sealed node extent whose node hash is `hash` and returns its
    /// location (`len` is the whole extent length).
    ///
    /// # Errors
    /// `NoSpace`, `Io`; `Invalid` for bytes that are not a node extent.
    fn append_node(&mut self, hash: &[u8; 32], extent: &[u8]) -> Result<NodeLoc>;

    /// Bytes appended so far.
    fn len(&self) -> u64;

    /// True when nothing has been appended.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Footer, trailer, durability and rename, as for a segment.
    ///
    /// # Errors
    /// `NoSpace`, `Io`.
    fn seal(self: Box<Self>) -> Result<SealedPack>;
}

/// Reading map packs. `Send + Sync`.
pub trait PackRead: Send + Sync {
    /// Appends the stored bytes of the node extent at `loc` to `out`.
    ///
    /// # Errors
    /// `NotFound` (pack missing), `Corrupt` (range outside the pack).
    fn read_node(&self, loc: NodeLoc, out: &mut Vec<u8>) -> Result<()>;

    /// Tells a store that caches remote nodes that the node at `loc` failed
    /// the map's check against its parent (R2: wrong hash or id), so it must
    /// not serve that copy again. Best effort and never an error: a store
    /// with no cache does nothing. Required, with no default body, like
    /// [`SegmentStore::read_extent_cached`].
    fn reject_node(&self, loc: NodeLoc);

    /// The footer of a sealed pack.
    fn pack_footer(&self, pack: PackId) -> Result<FooterBody>;

    /// All sealed packs with sizes, ascending.
    fn list_packs(&self) -> Result<Vec<PackInfo>>;
}

/// Map packs, readable and writable.
pub trait PackStore: PackRead {
    /// Starts a pack with a fresh id.
    fn open_pack(&self) -> Result<Box<dyn PackWrite>>;

    /// Deletes a whole pack (map packs are never rewritten in phase 1) and
    /// returns the bytes freed; missing frees 0.
    fn delete_pack(&self, pack: PackId) -> Result<u64>;
}

/// Commit objects (`state/commits/<commit_seq:016x>`), stored as the sealed or
/// MAC'd bytes the `CommitCodec` produced. The store never interprets them.
pub trait CommitStore: Send + Sync {
    /// Creates commit `seq` durably. Create-only.
    ///
    /// # Errors
    /// `AlreadyExists`, `NoSpace`, `Io`.
    fn put(&self, seq: CommitSeq, object: &[u8]) -> Result<()>;

    /// The stored bytes of commit `seq`.
    ///
    /// # Errors
    /// `NotFound`.
    fn get(&self, seq: CommitSeq) -> Result<Vec<u8>>;

    /// All commit objects, ascending by `seq`.
    fn list(&self) -> Result<Vec<CommitInfo>>;

    /// The highest `seq` present, if any.
    fn tip(&self) -> Result<Option<CommitSeq>>;

    /// Deletes commit `seq`; returns the bytes freed (missing frees 0).
    /// `chain_floor` is the `chain_floor` of the **authenticated tip**, which
    /// the store cannot read itself (commits may be sealed). Refused
    /// (`Refused`, nothing changes) when `seq >= chain_floor` or `seq` is the
    /// current tip. The kind rule is the caller's: the store sees sealed
    /// bytes and cannot tell the newest CONFIG (which is never deleted, FZ7)
    /// from a FULL; the collector keeps it (`TipInfo::newest_config`).
    fn delete(&self, seq: CommitSeq, chain_floor: CommitSeq) -> Result<u64>;

    /// `fsck --repair --truncate-tip`: renames the current tip aside as
    /// `<seq>.aside` (durable, never deleted; `<seq>.aside.<n>` when that name
    /// is taken) so that the previous commit becomes the tip.
    ///
    /// # Errors
    /// `Refused` when `seq` is not the tip; `NotFound`.
    fn set_aside(&self, seq: CommitSeq) -> Result<()>;
}

/// The checkpoint hint (`state/checkpoint`): two checksummed slots.
pub trait CheckpointStore: Send + Sync {
    /// The newest valid slot. A missing, torn or stale file is `Ok(None)` (with
    /// a warning from the implementation): the checkpoint is only a hint.
    fn load(&self) -> Result<Option<CheckpointSlot>>;

    /// Writes the older slot durably. The store assigns `slot_seq` = newest + 1
    /// and ignores the value in `slot`.
    fn store(&self, slot: &CheckpointSlot) -> Result<()>;

    /// Zeroes both slots (`--truncate-tip`, D17).
    fn zero(&self) -> Result<()>;
}

/// What kind of pin a root comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PinKind {
    /// `snapshots/<name>`.
    Snapshot,
    /// `readers/<host>-<id>`.
    Reader,
    /// `holds/<child-uuid>`.
    Hold,
    /// A local **FULL** commit above the authority tip that is not yet
    /// confirmed published (phase 2). Not a directory: `lunix-sync::publish`
    /// derives one root per such FULL commit; `name` is the commit's
    /// `commit_seq` as `CommitSeq`'s `Display` form, `commit_seq` the same
    /// commit and `deadline` is `None`. GC keeps everything the commit names,
    /// and the commit object itself, alive. A pin on a commit that is not a
    /// FULL is refused by GC (`Unsupported`), so EPOCH and CONFIG commits get
    /// no root: they name no objects, and their objects stay because
    /// `CommitStore::delete` only removes commits below `chain_floor`
    /// (and never the newest CONFIG).
    Unpublished,
    /// A FULL commit at or below the authority tip that the bucket keeps but
    /// the local retention no longer does (phase 2, M14): the window the
    /// remote delete rules protect. In memory only, not a directory; `name`
    /// is the commit's `commit_seq` as `CommitSeq`'s `Display` form,
    /// `commit_seq` the same commit and `deadline` is `None`. GC keeps
    /// everything the commit names alive, as for
    /// [`Unpublished`](Self::Unpublished).
    AuthorityWindow,
}

/// A commit that a pin keeps alive.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PinRoot {
    /// The kind of pin.
    pub kind: PinKind,
    /// The pin's object name (without the directory).
    pub name: String,
    /// The `commit_seq` it pins.
    pub commit_seq: CommitSeq,
    /// When a reader pin lapses; `None` for the others.
    pub deadline: Option<TimeMs>,
}

/// The local `snapshots/`, `readers/` and `holds/` directories (all empty in
/// phase 1, but GC reads them so no version can delete a future pin's base),
/// plus, with a backend, the [`PinKind::Unpublished`] roots.
pub trait PinSource: Send + Sync {
    /// Every pin, authenticated. An undecodable pin is an error, not a skip:
    /// GC must not run past a pin it cannot read.
    fn roots(&self) -> Result<Vec<PinRoot>>;

    /// `Some(g)` while a backend add's copy or barrier executes in this
    /// process (a live signal, not derived from the pins: a parked or resumed
    /// session has none). `g` changes whenever the roots that add holds change,
    /// so a mark that read another value predates the holds. While it is
    /// `Some`, GC keeps every segment a root hints (`deps`) and judges no
    /// segment by a mark that predates the holds: the add's closure check
    /// refuses a root whose hint target is gone.
    fn add_generation(&self) -> Option<u64> {
        None
    }
}

/// The union of several [`PinSource`]s: a commit pinned by any source is
/// pinned. GC takes one source, so a volume with a backend wires the local
/// pins and the `Unpublished` roots of `lunix-sync::publish` through this
/// (M8 does the wiring).
#[derive(Clone, Default)]
pub struct PinUnion {
    sources: Vec<Arc<dyn PinSource>>,
}

impl PinUnion {
    /// A union of `sources`; empty means no pins.
    pub fn new(sources: Vec<Arc<dyn PinSource>>) -> Self {
        Self { sources }
    }
}

impl std::fmt::Debug for PinUnion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinUnion")
            .field("sources", &self.sources.len())
            .finish()
    }
}

impl PinSource for PinUnion {
    /// Every root of every source, in source order. One source failing fails
    /// the union: GC must not run past a pin it cannot read.
    fn roots(&self) -> Result<Vec<PinRoot>> {
        let mut all = Vec::new();
        for s in &self.sources {
            all.extend(s.roots()?);
        }
        Ok(all)
    }

    /// The sum of the generations of the sources that report one: it changes
    /// whenever any of them does.
    fn add_generation(&self) -> Option<u64> {
        self.sources
            .iter()
            .filter_map(|s| s.add_generation())
            .reduce(u64::wrapping_add)
    }
}

/// What [`GcStateStore::condemned_state`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CondemnedState {
    /// No list file: nothing was ever condemned here, or a rebuild removed it.
    Absent,
    /// A file that is not a usable list (corrupt, over the cap, undecodable).
    Invalid,
    /// The list.
    List(Condemned),
}

impl CondemnedState {
    /// The one rule for "the record of an earlier DELETE may be gone": the
    /// marker stands, or the file is unusable, or it is absent on a volume that
    /// had a backend tenure (a drained list is an empty file the daemon keeps,
    /// never an absent one). The writer that sets the marker, the engine open
    /// and `fsck --bucket --local-dir` all ask this. Only the shape of the file
    /// counts: a listed entry does not.
    #[must_use]
    pub fn list_lost(&self, marker: bool, tenure: bool) -> bool {
        marker
            || match self {
                Self::Invalid => true,
                Self::Absent => tenure,
                Self::List(_) => false,
            }
    }
}

/// Local GC state (`state/gc/`, `gc/`).
pub trait GcStateStore: Send + Sync {
    /// The condemned list; `Ok(None)` when absent or undecodable (it is a hint:
    /// the caller re-marks).
    fn load_condemned(&self) -> Result<Option<Condemned>>;

    /// The condemned list, telling an absent file from one that is there and
    /// cannot be used (cut short, too long, undecodable). A caller on a volume
    /// with a backend must not read the second as the first: a DELETE of an
    /// earlier life may be what the lost list recorded. No default body: an
    /// implementation that forgot it must not compile.
    ///
    /// # Errors
    /// As [`load_condemned`](Self::load_condemned).
    fn condemned_state(&self) -> Result<CondemnedState>;

    /// Replaces the condemned list atomically (tmp, fsync, rename, dir fsync).
    ///
    /// A store with a durable `state/gc/` writes the lost-list marker
    /// ([`mark_list_lost`](Self::mark_list_lost)) first when the file it
    /// replaces is [`CondemnedState::Invalid`], so no caller can overwrite an
    /// unusable list and lose the knowledge that it was one (M17 A2, S7).
    fn store_condemned(&self, list: &Condemned) -> Result<()>;

    /// True while the lost-list marker (`state/gc/lost`) stands: the
    /// condemned list of an earlier life may have lost the record of a DELETE
    /// that landed. Existence is the whole state.
    ///
    /// The five marker and tenure methods have **no default body**: a store
    /// that forgot them must not compile, because a default that answers
    /// "not lost" would fail open. A double that must never see the call
    /// panics with a message naming it.
    ///
    /// # Errors
    /// An I/O error other than the marker being absent: the caller fails
    /// closed (reads it as lost) and never as "not lost".
    fn list_lost(&self) -> Result<bool>;

    /// Writes the lost-list marker durably (an empty file: tmp, fsync, rename,
    /// dir fsync). Idempotent.
    ///
    /// # Errors
    /// The write or a sync failed: the marker is not known to stand.
    fn mark_list_lost(&self) -> Result<()>;

    /// Removes the lost-list marker durably (unlink, dir fsync). Only the
    /// clearing pass calls it. Idempotent.
    ///
    /// # Errors
    /// The unlink or the sync failed: the marker may still stand.
    fn clear_list_lost(&self) -> Result<()>;

    /// True when the volume has had a backend tenure (`state/gc/tenure`): an
    /// absent condemned list is then a list that was lost, not one nothing was
    /// ever written to. The record is explicit and persistent; nothing is
    /// inferred from side effects (M17 A2, Q16).
    ///
    /// # Errors
    /// As [`list_lost`](Self::list_lost).
    fn backend_tenure(&self) -> Result<bool>;

    /// Records the backend tenure durably, **before** the first remote GC
    /// pass of a tenure can admit a DELETE. Idempotent.
    ///
    /// # Errors
    /// The write or a sync failed: no remote GC pass may run.
    fn mark_backend_tenure(&self) -> Result<()>;

    /// Writes `gc/<pass:016x>`: the pass's JSON `lines` wrapped as the frozen
    /// `{ver: 1, bytes}` body and sealed through the `MetaCodec`. Create-only
    /// and atomic.
    ///
    /// # Errors
    /// `AlreadyExists` for a second call with the same `pass`.
    fn put_evidence(&self, pass: u64, lines: &[u8]) -> Result<()>;

    /// The pass numbers that have an evidence object, ascending (the next pass
    /// is one above the last).
    fn evidence_passes(&self) -> Result<Vec<u64>>;

    /// Deletes `gc/<pass:016x>` durably (unlink, directory sync); `false`
    /// when there was no such object. The collector prunes the oldest objects
    /// beyond its local bound (gc.md).
    fn delete_evidence(&self, pass: u64) -> Result<bool>;

    /// Tells the store the highest `gc/<pass>` object the **bucket** already
    /// holds (phase 2, G12 and FZ5): a new owner or an import has an empty
    /// local directory while an earlier owner's `gc/` objects exist, and a
    /// create-only upload of a colliding number would be lost. In memory, per
    /// attach, never lowers; the caller (the attach) seeds it before the first
    /// pass. No default body: an implementation that forgot it must not
    /// compile.
    fn seed_pass_floor(&self, high: u64);

    /// The number the next evidence object takes: one above the highest of the
    /// local objects and the seeded floor. After `seed_pass_floor(h)` it is
    /// greater than `h`.
    ///
    /// # Errors
    /// `Io` from listing the local objects.
    fn next_pass(&self) -> Result<u64>;
}

/// What the open-time orphan sweep (N2) keeps.
#[derive(Clone, Copy, Debug)]
pub struct SweepRequest<'a> {
    /// Raw value of the highest id any retained commit names.
    pub high_water_mark: u64,
    /// Segments some retained commit names.
    pub named_segments: &'a HashSet<SegId>,
    /// Map packs some retained commit names.
    pub named_packs: &'a HashSet<PackId>,
}

/// What a sweep did.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct SweepReport {
    /// Raw value of the highest id present on disk **before** anything was
    /// deleted; feed it to [`IdAllocator::observe`] (D17).
    pub highest_id_before: u64,
    /// Sealed segments above the mark that nothing names, deleted.
    pub deleted_segments: Vec<SegId>,
    /// Sealed packs above the mark that nothing names, deleted.
    pub deleted_packs: Vec<PackId>,
    /// `*.tmp` and `*.open` files deleted.
    pub deleted_temp: u32,
    /// Unreferenced sealed files at or below the mark; left for GC.
    pub kept_unreferenced: Vec<ObjId>,
}

/// A temporary or unsealed file found in the volume directory (`*.tmp`,
/// `*.open`), which no reader ever uses.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Leftover {
    /// Path relative to the volume directory.
    pub name: String,
    /// Size in bytes.
    pub size_bytes: u64,
}

/// Why the rollback floor is reset (see [`VolumeDir::reset_rollback_floor`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum FloorReset {
    /// `fsck --repair --truncate-tip`: the new tip is the previous commit.
    TruncateTip,
    /// `fsck --repair --reset-floor`: the operator's explicit reset (for
    /// example a DR steal from a lagging mirror, phase 5).
    OperatorReset,
    /// `fsck --repair --repair-pins`: replaces a rejected `state/pins`.
    /// `max_keyring_seq` is the sequence of the keyring fsck has just
    /// unlocked (0 for a plain volume): keyring rollback protection restarts
    /// at today's value, not at zero (M14 re-review P-4).
    RepairPins {
        /// Written as the new file's `max_keyring_seq`.
        max_keyring_seq: u64,
    },
}

impl FloorReset {
    /// The word written to the audit record.
    pub fn word(self) -> &'static str {
        match self {
            Self::TruncateTip => "truncate_tip",
            Self::OperatorReset => "operator_reset",
            Self::RepairPins { .. } => "repair_pins",
        }
    }
}

/// The volume directory. Opening it takes the exclusive `LOCK` (with stale-lock
/// takeover); the lock is held until the value is dropped.
pub trait VolumeDir: Send + Sync {
    /// The volume's uuid.
    fn uuid(&self) -> VolumeUuid;

    /// The volume directory (keyring and `integrity.key` paths, fsck output).
    fn dir(&self) -> &Path;

    /// The exact bytes of the `volume` descriptor.
    fn volume_bytes(&self) -> Result<Vec<u8>>;

    /// `volume.json`.
    fn volume_json(&self) -> Result<VolumeJson>;

    /// Replaces `volume.json` atomically.
    fn store_volume_json(&self, json: &VolumeJson) -> Result<()>;

    /// `state/device`; `None` when absent.
    fn device_record(&self) -> Result<Option<DeviceRecord>>;

    /// Writes `state/device` atomically.
    fn store_device_record(&self, rec: &DeviceRecord) -> Result<()>;

    /// Removes `state/device`.
    fn clear_device_record(&self) -> Result<()>;

    /// `state/pins`; `None` when absent.
    fn local_pins(&self) -> Result<Option<LocalPins>>;

    /// Writes `state/pins` atomically. The rollback floor already recorded
    /// (see [`rollback_floor`](Self::rollback_floor)) is kept: `LocalPins`
    /// does not carry it, and replacing the pins never lowers it.
    fn store_local_pins(&self, pins: &LocalPins) -> Result<()>;

    /// The rollback floor `{max_commit_seq, tip_hash}` of `state/pins`
    /// version 2 (ADR-31, rule R4); `None` when no floor was ever recorded,
    /// or when `state/pins` is absent. Required (no
    /// default): a silent `None` would make every rollback pass R4.
    ///
    /// # Errors
    /// `Io`, `Corrupt` for an unreadable `state/pins`.
    fn rollback_floor(&self) -> Result<Option<RollbackFloor>>;

    /// Raises the rollback floor, keeping the rest of `state/pins`. The new
    /// floor is durable (temporary file, `fdatasync`, rename, directory
    /// `fsync`) when this returns `Ok`. When `state/pins` is absent it is
    /// created with zero monotonic floors and no pin.
    ///
    /// The floor is raise-only. A `floor` equal to the recorded one is a
    /// no-op. A lower `max_commit_seq` is refused, and so is an **equal**
    /// `max_commit_seq` with a different `tip_hash`, so that a buggy caller
    /// cannot turn a floor into a fork. Only offline
    /// `fsck --repair --truncate-tip` and an explicit operator reset lower
    /// it, and they do not use this method.
    ///
    /// # Errors
    /// `Refused` for a lower `max_commit_seq` or an equal one with another
    /// hash (nothing changes); `Io`.
    fn raise_rollback_floor(&self, floor: &RollbackFloor) -> Result<()>;

    /// Raises the rollback floor **and** `max_epoch` in one durable write of
    /// `state/pins`, so a crash never leaves one raised without the other
    /// (M5 attach: the floor and `max_epoch` are raised together after a
    /// verified chain passes R4). The floor follows the rules of
    /// [`raise_rollback_floor`](Self::raise_rollback_floor) exactly; `max_epoch`
    /// becomes the larger of the recorded value and `max_epoch`, never lower.
    /// When `state/pins` is absent it is created with zero monotonic floors
    /// and no pin. A refused floor changes nothing, `max_epoch` included.
    ///
    /// # Errors
    /// `Refused` for a lower `max_commit_seq` or an equal one with another
    /// hash; `Io`; `Corrupt` for an unreadable `state/pins`.
    fn raise_floor_and_epoch(&self, floor: &RollbackFloor, max_epoch: u64) -> Result<()>;

    /// Sets the rollback floor to `floor`, **lowering** it when the recorded
    /// one is higher (or has another hash at that height), and returns the
    /// floor that was recorded before (`None`: none, or a rejected file for
    /// [`FloorReset::RepairPins`]). ADR-31 names exactly the offline callers:
    /// `fsck --repair --truncate-tip`, the operator's explicit reset and the
    /// repair of a rejected `state/pins`, all in `lunix-fsck`. The engine and the
    /// daemon never call it.
    ///
    /// The store checks what it can before it changes anything: the commit at
    /// `floor.max_commit_seq` must exist and its stored bytes must hash
    /// (BLAKE3-256) to `floor.tip_hash`, so a caller with stale facts cannot
    /// record a floor that makes the volume unmountable. For
    /// [`FloorReset::TruncateTip`] the new height must also be **below** the
    /// recorded one. For [`FloorReset::RepairPins`] `state/pins` must really be
    /// rejected; it is then replaced by a fresh file (`max_keyring_seq` as
    /// the reason carries it, zero `max_epoch`, no pin, the new floor), and
    /// the recorded `max_epoch` and pin are given up.
    ///
    /// Every reset appends one line (time, reason, old and new floor) to
    /// `state/floor-resets.log` and makes it durable **before** `state/pins`
    /// changes. The write of `state/pins` is durable as for
    /// [`raise_rollback_floor`](Self::raise_rollback_floor), and the rest of
    /// the file is kept.
    ///
    /// # Errors
    /// `Refused` unless the store was opened with offline repair enabled
    /// (`StoreOptions::allow_floor_reset` in `lunix-store`; only `lunix-fsck`
    /// sets it), when the commit at the new height is missing or hashes to
    /// something else, for the height rule above, or when `RepairPins` finds
    /// a readable `state/pins`; `Corrupt` for a rejected `state/pins` (not
    /// `RepairPins`); `Io`.
    fn reset_rollback_floor(
        &self,
        floor: &RollbackFloor,
        why: FloorReset,
    ) -> Result<Option<RollbackFloor>>;

    /// The shared object-id allocator.
    fn ids(&self) -> Arc<dyn IdAllocator>;

    /// Lists `*.tmp` and `*.open` files (fsck reports them as crash leftovers).
    fn leftovers(&self) -> Result<Vec<Leftover>>;

    /// Deletes every leftover (`fsck --repair`); returns how many.
    fn remove_leftovers(&self) -> Result<u32>;

    /// The open-time sweep: deletes `*.tmp`, `*.open` and every sealed segment
    /// and pack **above** `high_water_mark` that no retained commit names.
    /// Runs before `ChunkIndex::catch_up`. Idempotent.
    fn sweep_orphans(&self, req: &SweepRequest<'_>) -> Result<SweepReport>;
}
