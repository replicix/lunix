//! The cross-epoch dedup gate: what a mark vouches for (FZ9, FZ-R1; review
//! 40 M2).
//!
//! A dedup hit in a segment of an earlier epoch is allowed only when **the
//! tip root's entries hint into that segment, with the id confirmed in the
//! segment's footer at the hinted offset**, at a mark that began after the
//! own EPOCH was confirmed. A hint is the one statement every host shares;
//! which copy of an id the index prefers is not (two hosts can differ), so
//! the vouch never reads "the live copy".

use std::collections::BTreeSet;

use lunix_format::{Epoch, SegId};

/// Whether the footer of a hinted segment shows the id at the hinted offset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FooterCheck {
    /// The authenticated footer holds the id at that offset.
    Confirmed,
    /// Not confirmed (absent, or the footer could not be read).
    NotConfirmed,
}

/// A segment some entry of the tip root hints into.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TipHint {
    /// The hinted segment.
    pub seg: SegId,
    /// The footer confirmation for that entry.
    pub footer: FooterCheck,
}

/// When the mark that produced the hints began.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MarkStart {
    /// After this owner's own EPOCH was confirmed.
    AfterEpochConfirmed,
    /// Before it (or unknown): its hints prove nothing about this tenure.
    Before,
}

/// The segments vouched for dedup.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Vouched(BTreeSet<SegId>);

impl Vouched {
    /// The vouch set of one mark: the tip's footer-confirmed hint targets of
    /// epochs below `scope`. Segments of `scope` or later need no vouch.
    pub fn from_tip(
        scope: Epoch,
        start: MarkStart,
        tip: impl IntoIterator<Item = TipHint>,
    ) -> Self {
        match start {
            MarkStart::Before => Self::default(),
            MarkStart::AfterEpochConfirmed => Self(
                tip.into_iter()
                    .filter(|h| h.footer == FooterCheck::Confirmed && h.seg.epoch() < scope.0)
                    .map(|h| h.seg)
                    .collect(),
            ),
        }
    }

    /// True when `seg` is vouched.
    pub fn contains(&self, seg: SegId) -> bool {
        self.0.contains(&seg)
    }

    /// The vouched segments, ascending.
    pub fn iter(&self) -> impl Iterator<Item = SegId> + '_ {
        self.0.iter().copied()
    }

    /// Number of vouched segments.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when nothing is vouched.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What the dedup lookup does with the index's copy of an id.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dedup {
    /// The copy's segment is of the scope epoch or later.
    HitCurrent,
    /// The copy's segment is of an earlier epoch and the tip hints into it.
    HitVouched,
    /// An earlier-epoch copy nobody vouches for: a miss, the write makes a
    /// new copy.
    Miss,
}

/// The reference predicate of `ChunkIndex::get_for_dedup`: the gate tests the
/// segment of the **copy the index answered**, so a hit passes only when the
/// tip itself hints into that very segment.
pub fn dedup_gate(scope: Epoch, copy_seg: SegId, vouched: &Vouched) -> Dedup {
    if copy_seg.epoch() >= scope.0 {
        Dedup::HitCurrent
    } else if vouched.contains(copy_seg) {
        Dedup::HitVouched
    } else {
        Dedup::Miss
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(epoch: u64, counter: u64) -> SegId {
        SegId::new(epoch, counter).expect("test id in range")
    }

    fn hint(seg: SegId, footer: FooterCheck) -> TipHint {
        TipHint { seg, footer }
    }

    #[test]
    fn vouch_scope_tip_hinted() {
        let scope = Epoch(3);
        let old_hinted = seg(1, 5);
        let old_unconfirmed = seg(1, 6);
        let old_not_hinted = seg(2, 7);
        let current = seg(3, 1);
        let tip = [
            hint(old_hinted, FooterCheck::Confirmed),
            hint(old_unconfirmed, FooterCheck::NotConfirmed),
            hint(current, FooterCheck::Confirmed),
        ];
        let v = Vouched::from_tip(scope, MarkStart::AfterEpochConfirmed, tip);
        // Existence: the vouch set is not empty before the properties.
        assert_eq!(v.len(), 1);
        assert!(v.contains(old_hinted));
        // Unconfirmed footers, segments no entry hints into and current-epoch
        // segments (which need none) are not vouched.
        assert!(!v.contains(old_unconfirmed));
        assert!(!v.contains(old_not_hinted));
        assert!(!v.contains(current));
        assert_eq!(v.iter().collect::<Vec<_>>(), vec![old_hinted]);
    }

    #[test]
    fn a_mark_before_the_own_epoch_vouches_nothing() {
        let tip = [hint(seg(1, 5), FooterCheck::Confirmed)];
        let v = Vouched::from_tip(Epoch(3), MarkStart::Before, tip);
        assert!(v.is_empty());
        // The same hints after the EPOCH do vouch (the state exists).
        let v = Vouched::from_tip(Epoch(3), MarkStart::AfterEpochConfirmed, tip);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn vouch_is_by_tip_hint_not_by_index_copy() {
        // One chunk id has two copies, X (older) and Y. The tip hints into Y.
        let x = seg(1, 10);
        let y = seg(2, 4);
        let scope = Epoch(3);
        let v = Vouched::from_tip(
            scope,
            MarkStart::AfterEpochConfirmed,
            [hint(y, FooterCheck::Confirmed)],
        );
        assert_eq!(v.len(), 1);
        // The index answers the copy in Y: allowed.
        assert_eq!(dedup_gate(scope, y, &v), Dedup::HitVouched);
        // The index answers the unhinted copy in X (another host's order):
        // a miss, even though Y is vouched and holds the same id.
        assert_eq!(dedup_gate(scope, x, &v), Dedup::Miss);
    }

    #[test]
    fn gate_before_the_first_mark_misses_every_earlier_epoch() {
        let scope = Epoch(2);
        let none = Vouched::default();
        assert_eq!(dedup_gate(scope, seg(0, 1), &none), Dedup::Miss);
        assert_eq!(dedup_gate(scope, seg(1, 1), &none), Dedup::Miss);
        assert_eq!(dedup_gate(scope, seg(2, 1), &none), Dedup::HitCurrent);
        assert_eq!(dedup_gate(scope, seg(3, 1), &none), Dedup::HitCurrent);
        // No backend: scope 0 gates nothing.
        assert_eq!(dedup_gate(Epoch(0), seg(0, 1), &none), Dedup::HitCurrent);
    }

    #[test]
    fn one_confirmed_entry_vouches_the_segment() {
        // Two entries hint into one segment; only one footer check holds.
        let x = seg(1, 5);
        let tip = [
            hint(x, FooterCheck::NotConfirmed),
            hint(x, FooterCheck::Confirmed),
        ];
        let v = Vouched::from_tip(Epoch(3), MarkStart::AfterEpochConfirmed, tip);
        assert!(v.contains(x));
        assert_eq!(v.len(), 1);
    }
}
