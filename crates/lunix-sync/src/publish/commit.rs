//! P3's 412 decision, pure (no I/O): what an occupant of our commit's slot
//! means.

use lunix_format::commit::{Commit, CommitKind};
use lunix_format::Epoch;
use lunix_iface::ErrorKind;

/// What the occupant of the slot we tried to create means.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Occupant {
    /// Byte-equal to ours: a retried PUT (or our predecessor's) landed.
    Equal,
    /// An equal or higher lease epoch: a rival or a successor holds the
    /// volume. `Authority::note_commit_lost(epoch)`.
    Fenced {
        /// The occupant's epoch.
        epoch: Epoch,
    },
    /// A lower-epoch commit of an earlier tenure, and our own EPOCH is not
    /// below this slot yet (backlog): the bucket moved after the tip was
    /// read, reconcile again. Not a fence.
    Raced {
        /// The occupant's epoch.
        epoch: Epoch,
    },
    /// It cannot belong to this chain.
    Diverged(&'static str),
    /// It does not authenticate.
    Unauthenticated,
    /// A TRANSFER (unreachable in phase 2).
    Moved,
    /// A DELTA.
    Unsupported,
}

/// Decides the occupant. The epoch is compared with the **lease** epoch, not
/// the epoch inside our commit: a backlog commit carries an earlier tenure's
/// epoch. For a commit above our own EPOCH the two are equal. `above_own_epoch`
/// is "the slot is above the EPOCH slot this attach claimed" (decided by slot,
/// not by a state flag, so the window between `Authority::confirm` and
/// `Publisher::confirm` cannot mislead it).
// The table has seven independent inputs; a struct would only rename them.
#[allow(clippy::too_many_arguments)]
pub fn decide_occupant(
    ours: &[u8],
    occupant: &[u8],
    opened: Result<&Commit, ErrorKind>,
    our_parent_hash: &[u8; 32],
    parent_epoch: Epoch,
    lease_epoch: Epoch,
    above_own_epoch: bool,
) -> Occupant {
    if ours == occupant {
        return Occupant::Equal;
    }
    let Ok(c) = opened else {
        return Occupant::Unauthenticated;
    };
    let common = c.common();
    match common.kind {
        CommitKind::Transfer => return Occupant::Moved,
        CommitKind::Delta => return Occupant::Unsupported,
        CommitKind::Full | CommitKind::Epoch | CommitKind::Config => {}
    }
    // An authenticated commit of an epoch at or above ours at our slot proves
    // a successor or a rival whatever its parent: the epoch is judged first.
    if common.epoch >= lease_epoch {
        return Occupant::Fenced {
            epoch: common.epoch,
        };
    }
    if &common.parent_hash != our_parent_hash {
        return Occupant::Diverged("the occupant is not a child of our parent commit");
    }
    if common.epoch < parent_epoch {
        return Occupant::Diverged("the occupant's epoch is below its parent's");
    }
    if above_own_epoch {
        return Occupant::Diverged("a lower-epoch commit above this attach's EPOCH cannot exist");
    }
    Occupant::Raced {
        epoch: common.epoch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunix_format::commit::Full;
    use lunix_format::TimeMs;

    fn commit(epoch: u64, parent: [u8; 32], kind: CommitKind) -> Commit {
        let mut f = Full::genesis([0; 32], 1 << 20, [1; 32], TimeMs(1));
        f.common.epoch = Epoch(epoch);
        f.common.parent_hash = parent;
        f.common.kind = kind;
        Commit::Full(f)
    }

    const P: [u8; 32] = [4; 32];

    fn d(c: &Commit, parent_epoch: u64, lease: u64, above: bool) -> Occupant {
        decide_occupant(
            b"ours",
            b"theirs",
            Ok(c),
            &P,
            Epoch(parent_epoch),
            Epoch(lease),
            above,
        )
    }

    #[test]
    fn the_table() {
        assert_eq!(
            decide_occupant(
                b"x",
                b"x",
                Err(ErrorKind::Auth),
                &P,
                Epoch(1),
                Epoch(5),
                false
            ),
            Occupant::Equal
        );
        assert_eq!(
            decide_occupant(
                b"a",
                b"b",
                Err(ErrorKind::Auth),
                &P,
                Epoch(1),
                Epoch(5),
                false
            ),
            Occupant::Unauthenticated
        );
        let full = |e| commit(e, P, CommitKind::Full);
        assert_eq!(
            d(&full(5), 1, 5, false),
            Occupant::Fenced { epoch: Epoch(5) }
        );
        assert_eq!(
            d(&full(9), 1, 5, true),
            Occupant::Fenced { epoch: Epoch(9) }
        );
        assert_eq!(
            d(&full(3), 1, 5, false),
            Occupant::Raced { epoch: Epoch(3) }
        );
        assert!(matches!(d(&full(3), 1, 5, true), Occupant::Diverged(_)));
        assert!(matches!(d(&full(2), 3, 5, false), Occupant::Diverged(_)));
        assert!(matches!(
            d(&commit(3, [9; 32], CommitKind::Full), 1, 5, false),
            Occupant::Diverged(_)
        ));
        // A higher epoch with another parent is still a successor.
        assert_eq!(
            d(&commit(9, [9; 32], CommitKind::Full), 1, 5, false),
            Occupant::Fenced { epoch: Epoch(9) }
        );
        assert_eq!(
            d(&commit(3, P, CommitKind::Transfer), 1, 5, false),
            Occupant::Moved
        );
        assert_eq!(
            d(&commit(3, P, CommitKind::Delta), 1, 5, false),
            Occupant::Unsupported
        );
    }
}
