//! What the checks learn and hand to later checks.

use std::collections::{BTreeMap, HashSet};

use lunix_format::commit::{Commit, Full};
use lunix_format::gcfile::Condemned;
use lunix_format::local::{RollbackFloor, VolumeJson};
use lunix_format::{CommitSeq, IdPrefix, ObjId};
use lunix_iface::store::Leftover;

use crate::containers::Container;
use crate::mapwalk::WalkOut;
use crate::report::{Ratios, Stats};

/// The authenticated tip.
#[derive(Clone, Debug)]
pub(crate) struct Tip {
    /// The newest commit of any kind: an EPOCH or CONFIG commit may sit above
    /// the newest FULL (the rollback floor and the checkpoint hint are about
    /// this one).
    pub(crate) seq: CommitSeq,
    /// BLAKE3-256 of the stored bytes of `seq`.
    pub(crate) hash: [u8; 32],
    /// The newest FULL at or below `seq` (`seq` itself when it is a FULL).
    pub(crate) full_seq: CommitSeq,
    pub(crate) full: Full,
}

/// A commit of the verified chain from the floor to the tip.
#[derive(Clone, Debug)]
pub(crate) struct Retained {
    pub(crate) seq: CommitSeq,
    pub(crate) commit: Commit,
    pub(crate) hash: [u8; 32],
}

#[derive(Default)]
pub(crate) struct Facts {
    pub(crate) json: Option<VolumeJson>,
    pub(crate) floor: Option<RollbackFloor>,
    pub(crate) tip: Option<Tip>,
    /// The verified chain, ascending; may be partial when a link failed.
    pub(crate) retained: Vec<Retained>,
    /// GC's retained set below `chain_floor` (N24): the FULLs from the lowest
    /// `chain_floor` a retained FULL records, ascending, authenticated and
    /// linked down from the floor commit. Roots like the retained ones.
    pub(crate) gc_extra: Vec<Retained>,
    /// The lowest `chain_floor` a retained FULL records.
    pub(crate) gc_floor: CommitSeq,
    /// Whether the chain from the tip down to `chain_floor` verified.
    pub(crate) chain_ok: bool,
    /// The error codes of the check pass that made these facts (sorted).
    pub(crate) error_codes: Vec<&'static str>,
    pub(crate) condemned: Option<Condemned>,
    pub(crate) condemned_ids: HashSet<ObjId>,
    pub(crate) leftovers: Vec<Leftover>,
    pub(crate) closed_cleanly: bool,
    pub(crate) segments: BTreeMap<ObjId, Container>,
    /// Cache role: the segments a retained map names that are not on disk.
    /// Those with a sidecar have a footer stand-in in `segments`; the stand-in
    /// stays out of every figure that is compared with `lunix-gc`'s mark,
    /// which reads the disk's footers only.
    pub(crate) absent_segments: HashSet<ObjId>,
    pub(crate) packs: BTreeMap<ObjId, Container>,
    pub(crate) walk: Option<WalkOut>,
    pub(crate) ratios: Option<Ratios>,
    /// The GC hook's dry run, when it ran.
    pub(crate) gc_dry_run: Option<lunix_iface::gc::GcPassSummary>,
    pub(crate) stats: Stats,
    /// Segments and packs some retained commit names.
    pub(crate) named_segments: HashSet<ObjId>,
    pub(crate) named_packs: HashSet<ObjId>,
    /// Segments the retained maps reference (after hint or index resolution).
    pub(crate) referenced_segments: HashSet<ObjId>,
    /// Hinted segment and id prefix of the resolved entries whose hint no
    /// container confirmed.
    pub(crate) unhinted: Vec<(ObjId, IdPrefix)>,
    /// Lanes seen in `journal/` (highest lane + 1).
    pub(crate) journal_lanes: usize,
    /// Sum of `journal/` file sizes.
    pub(crate) journal_bytes: u64,
    pub(crate) uncovered: Vec<String>,
    /// The highest object id any retained commit names (DESIGN 4.4 step 4).
    pub(crate) high_water: u64,
    /// The scratch copy of the index could be opened.
    pub(crate) index_ok: bool,
    /// `state/pins` exists and was rejected.
    pub(crate) pins_rejected: bool,
    /// `PinSource::roots()` failed or returned something.
    pub(crate) pins_busy: bool,
}
