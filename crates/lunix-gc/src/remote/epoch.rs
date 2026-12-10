//! Orphan and absence rules that depend on epochs (R10, S8; review 40 M3, S8).
//!
//! An object id carries the epoch of the owner that allocated it
//! ([`ObjId::epoch`]). Ids above the tip's high-water mark are in flight
//! unless they belong to an earlier owner; the epoch alone is not enough,
//! because a live backend add moves a running engine from epoch 0 to `e` and
//! its own pre-flip output (an index merge, a retried cut) still carries an
//! epoch 0 id above the mark.

use lunix_format::{Epoch, FormatError, ObjId, SegId};

/// The first object id this engine instance could allocate since its open,
/// read before any allocation (design seam S8).
///
/// Every id below it was allocated by an earlier process; no id of this
/// process is below it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OpenFloor(ObjId);

impl OpenFloor {
    /// Wraps the first allocatable id.
    pub fn new(first: ObjId) -> Self {
        Self(first)
    }

    /// The first id this engine instance could allocate.
    pub fn id(self) -> ObjId {
        self.0
    }
}

impl TryFrom<u64> for OpenFloor {
    type Error = FormatError;

    /// Parses the raw id the allocator reports; zero is refused.
    fn try_from(raw: u64) -> Result<Self, FormatError> {
        ObjId::from_raw(raw).map(Self)
    }
}

/// Raw value of the highest object id any retained commit names
/// (`TipInfo::high_water_mark`). GC never condemns an object above it unless
/// [`OrphanRule`] releases it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct HighWaterMark(u64);

impl From<u64> for HighWaterMark {
    fn from(raw: u64) -> Self {
        Self(raw)
    }
}

impl HighWaterMark {
    /// The raw value.
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// Why an id above the mark stays.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protect {
    /// Same epoch as the token: in-flight output of this tenure.
    CurrentEpoch,
    /// An epoch above the token's: not ours, never touched.
    LaterEpoch,
    /// An earlier epoch, but allocated by this engine instance (at or above
    /// its open floor): output from before a live epoch change.
    OwnOpen,
}

/// What the high-water mark says about an id.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AboveMark {
    /// At or below the mark: judged by liveness and names, not by this rule.
    NotAbove,
    /// Above the mark and protected.
    Protected(Protect),
    /// Above the mark, an earlier epoch's, and older than this engine's open:
    /// a crashed or fenced owner's upload. It goes through the normal condemn,
    /// grace, recheck and delete path.
    Orphan,
}

impl AboveMark {
    /// True when `container_kept` must answer "above the mark" for the id.
    pub fn keeps(self) -> bool {
        match self {
            Self::NotAbove | Self::Orphan => false,
            Self::Protected(Protect::CurrentEpoch | Protect::LaterEpoch | Protect::OwnOpen) => true,
        }
    }
}

/// The above-the-mark rule of one pass (rule 3c and rule 5, R10).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OrphanRule {
    token: Epoch,
    floor: OpenFloor,
    mark: HighWaterMark,
}

impl OrphanRule {
    /// The rule for a pass of the owner `token` on an engine opened at
    /// `floor`, with the tip's `mark`.
    pub fn new(token: Epoch, floor: OpenFloor, mark: HighWaterMark) -> Self {
        Self { token, floor, mark }
    }

    /// Classifies `id`.
    pub fn classify(&self, id: ObjId) -> AboveMark {
        if id.raw() <= self.mark.raw() {
            return AboveMark::NotAbove;
        }
        let epoch = id.epoch();
        let token = self.token.0;
        if epoch == token {
            AboveMark::Protected(Protect::CurrentEpoch)
        } else if epoch > token {
            AboveMark::Protected(Protect::LaterEpoch)
        } else if id < self.floor.id() {
            AboveMark::Orphan
        } else {
            AboveMark::Protected(Protect::OwnOpen)
        }
    }
}

/// What the last complete mark found out about a segment's liveness.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LiveCopy {
    /// No live extent of the segment.
    Dead,
    /// At least one live extent.
    Live,
}

/// Whether a retained or window FULL names the segment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Named {
    /// No retained, pinned or window FULL names it.
    Unnamed,
    /// Some retained, pinned or window FULL names it.
    ByFull,
}

/// The answer of one HEAD of `segments/<id>`. Only an authenticated 404 is
/// [`Head::Absent`]; a LIST never produces it (R11).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Head {
    /// The object exists.
    Present,
    /// An authenticated 404.
    Absent,
}

/// Why an absence is an integrity event instead of a retire.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AbsenceFault {
    /// The segment has a live copy.
    LiveCopy,
    /// A FULL still names the segment.
    NamedByFull,
    /// The segment's id is of the current epoch or later: this tenure's own
    /// output, which no earlier owner explains.
    CurrentOrLaterEpoch,
}

/// What absence confirmation does with one segment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Absence {
    /// The bucket still holds it: nothing changes.
    Present,
    /// Dead, unnamed, of an earlier epoch and authenticated absent: its index
    /// entries may be retired.
    Retire,
    /// Absent although something needs it: report, retire nothing.
    Integrity(AbsenceFault),
}

/// The guard of `absence.rs` (review 40 S8): retiring the index entries of a
/// segment that a root still needs would make that root unreadable.
pub fn absence(current: Epoch, seg: SegId, live: LiveCopy, named: Named, head: Head) -> Absence {
    let fault = match (live, named) {
        (LiveCopy::Live, _) => Some(AbsenceFault::LiveCopy),
        (LiveCopy::Dead, Named::ByFull) => Some(AbsenceFault::NamedByFull),
        (LiveCopy::Dead, Named::Unnamed) if seg.epoch() >= current.0 => {
            Some(AbsenceFault::CurrentOrLaterEpoch)
        }
        (LiveCopy::Dead, Named::Unnamed) => None,
    };
    match (head, fault) {
        (Head::Present, _) => Absence::Present,
        (Head::Absent, None) => Absence::Retire,
        (Head::Absent, Some(f)) => Absence::Integrity(f),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(epoch: u64, counter: u64) -> ObjId {
        ObjId::new(epoch, counter).expect("test id in range")
    }

    /// Token epoch 2, mark at (0, 10), engine opened at (0, 100).
    fn rule() -> OrphanRule {
        OrphanRule::new(
            Epoch(2),
            OpenFloor::new(id(0, 100)),
            HighWaterMark::from(id(0, 10).raw()),
        )
    }

    #[test]
    fn orphan_epoch_rule() {
        let r = rule();
        // Existence first: the ids used below are valid and ordered.
        assert!(id(0, 10) < id(0, 99) && id(0, 99) < id(0, 100));
        // At or below the mark: not this rule's business.
        assert_eq!(r.classify(id(0, 10)), AboveMark::NotAbove);
        assert_eq!(r.classify(id(0, 9)), AboveMark::NotAbove);
        // Earlier epoch, above the mark, below the open floor: orphan.
        assert_eq!(r.classify(id(0, 11)), AboveMark::Orphan);
        assert_eq!(r.classify(id(0, 99)), AboveMark::Orphan);
        // Earlier epoch, at or above the open floor: this process's own.
        assert_eq!(
            r.classify(id(0, 100)),
            AboveMark::Protected(Protect::OwnOpen)
        );
        assert_eq!(
            r.classify(id(0, 101)),
            AboveMark::Protected(Protect::OwnOpen)
        );
        assert_eq!(r.classify(id(1, 1)), AboveMark::Protected(Protect::OwnOpen));
        // Current epoch above the mark: never.
        assert_eq!(
            r.classify(id(2, 1)),
            AboveMark::Protected(Protect::CurrentEpoch)
        );
        // A later epoch's id: never.
        assert_eq!(
            r.classify(id(3, 1)),
            AboveMark::Protected(Protect::LaterEpoch)
        );
    }

    #[test]
    fn live_flip_pre_flip_ids_stay_protected_until_the_next_open() {
        // Engine opened at epoch 0 with first id (0, 7); a live backend add
        // makes the token epoch 1. Ids (0, 7..) are this process's output.
        let before_open = id(0, 6);
        let own = id(0, 9);
        let mark = HighWaterMark::from(id(0, 3).raw());
        let floor = OpenFloor::new(id(0, 7));
        let live = OrphanRule::new(Epoch(1), floor, mark);
        assert_eq!(live.classify(own), AboveMark::Protected(Protect::OwnOpen));
        assert!(live.classify(own).keeps());
        // After a restart the floor is above every old id.
        let restarted = OrphanRule::new(Epoch(1), OpenFloor::new(id(1, 1)), mark);
        assert_eq!(restarted.classify(own), AboveMark::Orphan);
        assert!(!restarted.classify(own).keeps());
        // Ids from before this open are orphans even in the live case.
        assert_eq!(live.classify(before_open), AboveMark::Orphan);
    }

    #[test]
    fn without_a_backend_nothing_above_the_mark_is_released() {
        // Phase 1: token epoch 0, so no id has an earlier epoch.
        let r = OrphanRule::new(
            Epoch(0),
            OpenFloor::new(id(0, 1000)),
            HighWaterMark::from(id(0, 10).raw()),
        );
        for c in [11, 500, 999, 1000, 5000] {
            assert!(r.classify(id(0, c)).keeps(), "counter {c}");
        }
    }

    #[test]
    fn open_floor_refuses_zero_and_zero_counter() {
        assert!(OpenFloor::try_from(0u64).is_err());
        assert!(OpenFloor::try_from(1u64 << 40).is_err());
        assert_eq!(OpenFloor::try_from(5u64).expect("valid").id().raw(), 5);
    }

    #[test]
    fn absence_confirm_only_for_dead_unnamed_earlier_epoch() {
        let cur = Epoch(2);
        let old = id(1, 5);
        let now = id(2, 5);
        // The one retire case.
        assert_eq!(
            absence(cur, old, LiveCopy::Dead, Named::Unnamed, Head::Absent),
            Absence::Retire
        );
        // Each other precondition alone turns the retire into an error.
        assert_eq!(
            absence(cur, old, LiveCopy::Live, Named::Unnamed, Head::Absent),
            Absence::Integrity(AbsenceFault::LiveCopy)
        );
        assert_eq!(
            absence(cur, old, LiveCopy::Dead, Named::ByFull, Head::Absent),
            Absence::Integrity(AbsenceFault::NamedByFull)
        );
        assert_eq!(
            absence(cur, now, LiveCopy::Dead, Named::Unnamed, Head::Absent),
            Absence::Integrity(AbsenceFault::CurrentOrLaterEpoch)
        );
        assert_eq!(
            absence(cur, id(3, 1), LiveCopy::Dead, Named::Unnamed, Head::Absent),
            Absence::Integrity(AbsenceFault::CurrentOrLaterEpoch)
        );
        // A present object is never retired, whatever else holds.
        assert_eq!(
            absence(cur, old, LiveCopy::Dead, Named::Unnamed, Head::Present),
            Absence::Present
        );
    }
}
