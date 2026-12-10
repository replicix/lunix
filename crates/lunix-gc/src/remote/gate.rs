//! Rule 3 of plan M14 as one decision (design sections 3 R4-R8, R13 and 5.2).
//!
//! An object is deleted from the bucket only when **every** [`Condition`]
//! holds. [`decide`] checks them in a fixed order and names the first that
//! does not; the order does not change the answer, only the name reported.
//! Each input is an enum or a typed value from the other pure modules, so a
//! caller cannot pass "true" for a condition it did not evaluate.

use std::time::Duration;

use lunix_format::Epoch;
use lunix_iface::index::IndexMode;
use lunix_iface::sync::FenceState;

use super::commits::CommitVerdict;
use super::epoch::AboveMark;

/// One condition of remote eligibility.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Condition {
    /// (d, R6) This owner's own EPOCH is confirmed and the token is current.
    EpochToken,
    /// (d, P1) The lease is `Live`.
    LeaseLive,
    /// (a) The object is on the condemned list.
    Condemned,
    /// (a) The remote grace has ended.
    RemoteGrace,
    /// (b) A recheck mark that began after the grace ended judged it.
    Recheck,
    /// (c) Not above the high-water mark, unless an earlier-epoch orphan.
    AboveMark,
    /// (e) The index is complete.
    IndexComplete,
    /// (f) A commit is below the floors and of a deletable kind.
    CommitRule,
    /// (R8) No root of the mark has a hint into the segment.
    StaleHint,
}

impl Condition {
    /// True when a deferral for this condition asks the engine for a cut: the
    /// stale-hint wait ends only when the authority window slides, and the
    /// window moves with publishes of new FULLs (review 40 S6).
    pub fn asks_for_cut(self) -> bool {
        match self {
            Self::StaleHint => true,
            Self::EpochToken
            | Self::LeaseLive
            | Self::Condemned
            | Self::RemoteGrace
            | Self::Recheck
            | Self::AboveMark
            | Self::IndexComplete
            | Self::CommitRule => false,
        }
    }
}

/// Condition (a), listing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Listing {
    /// On the condemned list.
    Condemned,
    /// Not on it.
    NotListed,
}

/// Condition (a), grace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GraceState {
    /// `max(gc_grace, gc_remote_grace)` has not passed.
    Pending,
    /// It has.
    Done,
}

/// Condition (b).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Recheck {
    /// No recheck mark yet.
    None,
    /// The newest mark began before the grace ended.
    BeganBeforeGraceEnd,
    /// A mark began after the grace ended and found the object dead.
    BeganAfterGraceEnd,
}

/// Condition (d): the owner's authority, as read just now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Authority {
    /// The token's epoch is the authority's and the lease is `Live`.
    Confirmed,
    /// There is no token: the own EPOCH is not confirmed.
    NoToken,
    /// The authority is at another epoch than the token.
    EpochChanged,
    /// Same epoch, lease not `Live`.
    NotLive(FenceState),
}

impl Authority {
    /// Reads the state: `token` is the epoch of the held `EpochConfirmed`
    /// (`None` without one), `auth_epoch` and `fence` are the authority's.
    pub fn read(token: Option<Epoch>, auth_epoch: Epoch, fence: FenceState) -> Self {
        let Some(token) = token else {
            return Self::NoToken;
        };
        if token != auth_epoch {
            return Self::EpochChanged;
        }
        match fence {
            FenceState::Live => Self::Confirmed,
            FenceState::Claiming | FenceState::Fencing { .. } | FenceState::Fenced => {
                Self::NotLive(fence)
            }
        }
    }
}

/// Condition (R8).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hints {
    /// `deps[seg]` is empty.
    Free,
    /// Some root of the mark has a hint into the segment.
    HintedByRoot,
}

/// Every fact one decision reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Inputs {
    /// Condition (d).
    pub authority: Authority,
    /// Condition (a): listing.
    pub listing: Listing,
    /// Condition (a): grace.
    pub grace: GraceState,
    /// Condition (b).
    pub recheck: Recheck,
    /// Condition (c), from [`OrphanRule::classify`](super::epoch::OrphanRule::classify);
    /// [`AboveMark::NotAbove`] for a commit.
    pub above_mark: AboveMark,
    /// Condition (e).
    pub index: IndexMode,
    /// Condition (f): `Some` for a commit object, `None` for every other kind.
    pub commit: Option<CommitVerdict>,
    /// Condition (R8): [`Hints::Free`] for every kind but a segment.
    pub hints: Hints,
}

/// The decision.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// Every condition holds: queue the DELETE.
    Delete,
    /// The first condition that does not hold.
    Defer(Condition),
}

/// Decides one object.
pub fn decide(i: &Inputs) -> Decision {
    match i.authority {
        Authority::Confirmed => {}
        Authority::NoToken | Authority::EpochChanged => {
            return Decision::Defer(Condition::EpochToken)
        }
        Authority::NotLive(_) => return Decision::Defer(Condition::LeaseLive),
    }
    match i.listing {
        Listing::Condemned => {}
        Listing::NotListed => return Decision::Defer(Condition::Condemned),
    }
    match i.grace {
        GraceState::Done => {}
        GraceState::Pending => return Decision::Defer(Condition::RemoteGrace),
    }
    match i.recheck {
        Recheck::BeganAfterGraceEnd => {}
        Recheck::None | Recheck::BeganBeforeGraceEnd => return Decision::Defer(Condition::Recheck),
    }
    if i.above_mark.keeps() {
        return Decision::Defer(Condition::AboveMark);
    }
    match i.index {
        IndexMode::Complete => {}
        IndexMode::Lazy => return Decision::Defer(Condition::IndexComplete),
    }
    match i.commit {
        None | Some(CommitVerdict::Deletable) => {}
        Some(CommitVerdict::Keep(_) | CommitVerdict::Wait(_)) => {
            return Decision::Defer(Condition::CommitRule)
        }
    }
    match i.hints {
        Hints::Free => Decision::Delete,
        Hints::HintedByRoot => Decision::Defer(Condition::StaleHint),
    }
}

/// The grace in force for one object (R13, plan rule 3a).
///
/// An object that may exist in the bucket waits `max(grace, remote_grace)`
/// whatever the pressure; a local-only object may take the shorter
/// `pressure` grace (ADR-32) when one is set.
pub fn grace_in_force(
    grace: Duration,
    remote_grace: Duration,
    pressure: Option<Duration>,
    may_exist_in_bucket: bool,
) -> Duration {
    if may_exist_in_bucket {
        grace.max(remote_grace)
    } else {
        pressure.unwrap_or(grace)
    }
}

#[cfg(test)]
mod tests {
    use super::super::commits::{CommitKeep, ControlKind, Wait};
    use super::super::epoch::Protect;
    use super::*;

    fn ok() -> Inputs {
        Inputs {
            authority: Authority::Confirmed,
            listing: Listing::Condemned,
            grace: GraceState::Done,
            recheck: Recheck::BeganAfterGraceEnd,
            above_mark: AboveMark::NotAbove,
            index: IndexMode::Complete,
            commit: None,
            hints: Hints::Free,
        }
    }

    #[test]
    fn eligibility_each_condition_alone() {
        // Existence: all conditions satisfied is a delete.
        assert_eq!(decide(&ok()), Decision::Delete);
        // Remove one condition at a time: the verdict flips and names it.
        let cases = [
            (
                Inputs {
                    authority: Authority::NoToken,
                    ..ok()
                },
                Condition::EpochToken,
            ),
            (
                Inputs {
                    authority: Authority::EpochChanged,
                    ..ok()
                },
                Condition::EpochToken,
            ),
            (
                Inputs {
                    authority: Authority::NotLive(FenceState::Claiming),
                    ..ok()
                },
                Condition::LeaseLive,
            ),
            (
                Inputs {
                    authority: Authority::NotLive(FenceState::Fencing {
                        since: Duration::from_secs(1),
                    }),
                    ..ok()
                },
                Condition::LeaseLive,
            ),
            (
                Inputs {
                    authority: Authority::NotLive(FenceState::Fenced),
                    ..ok()
                },
                Condition::LeaseLive,
            ),
            (
                Inputs {
                    listing: Listing::NotListed,
                    ..ok()
                },
                Condition::Condemned,
            ),
            (
                Inputs {
                    grace: GraceState::Pending,
                    ..ok()
                },
                Condition::RemoteGrace,
            ),
            (
                Inputs {
                    recheck: Recheck::None,
                    ..ok()
                },
                Condition::Recheck,
            ),
            (
                Inputs {
                    recheck: Recheck::BeganBeforeGraceEnd,
                    ..ok()
                },
                Condition::Recheck,
            ),
            (
                Inputs {
                    above_mark: AboveMark::Protected(Protect::CurrentEpoch),
                    ..ok()
                },
                Condition::AboveMark,
            ),
            (
                Inputs {
                    above_mark: AboveMark::Protected(Protect::OwnOpen),
                    ..ok()
                },
                Condition::AboveMark,
            ),
            (
                Inputs {
                    index: IndexMode::Lazy,
                    ..ok()
                },
                Condition::IndexComplete,
            ),
            (
                Inputs {
                    commit: Some(CommitVerdict::Keep(CommitKeep::AtOrAboveFloor)),
                    ..ok()
                },
                Condition::CommitRule,
            ),
            (
                Inputs {
                    commit: Some(CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch))),
                    ..ok()
                },
                Condition::CommitRule,
            ),
            (
                Inputs {
                    commit: Some(CommitVerdict::Wait(Wait::UnpublishedConfig)),
                    ..ok()
                },
                Condition::CommitRule,
            ),
            (
                Inputs {
                    hints: Hints::HintedByRoot,
                    ..ok()
                },
                Condition::StaleHint,
            ),
        ];
        for (inputs, why) in cases {
            assert_eq!(decide(&inputs), Decision::Defer(why), "{inputs:?}");
        }
    }

    #[test]
    fn what_passes_each_condition() {
        // An orphan passes (c); a deletable commit passes (f).
        assert_eq!(
            decide(&Inputs {
                above_mark: AboveMark::Orphan,
                ..ok()
            }),
            Decision::Delete
        );
        assert_eq!(
            decide(&Inputs {
                commit: Some(CommitVerdict::Deletable),
                ..ok()
            }),
            Decision::Delete
        );
    }

    #[test]
    fn only_the_stale_hint_wait_asks_for_a_cut() {
        use Condition::*;
        for c in [
            EpochToken,
            LeaseLive,
            Condemned,
            RemoteGrace,
            Recheck,
            AboveMark,
            IndexComplete,
            CommitRule,
        ] {
            assert!(!c.asks_for_cut(), "{c:?}");
        }
        assert!(StaleHint.asks_for_cut());
    }

    #[test]
    fn authority_read() {
        let e = Epoch(4);
        assert_eq!(
            Authority::read(Some(e), e, FenceState::Live),
            Authority::Confirmed
        );
        assert_eq!(
            Authority::read(None, e, FenceState::Live),
            Authority::NoToken
        );
        assert_eq!(
            Authority::read(Some(Epoch(3)), e, FenceState::Live),
            Authority::EpochChanged
        );
        assert_eq!(
            Authority::read(Some(e), e, FenceState::Claiming),
            Authority::NotLive(FenceState::Claiming)
        );
        assert_eq!(
            Authority::read(Some(e), e, FenceState::Fenced),
            Authority::NotLive(FenceState::Fenced)
        );
    }

    #[test]
    fn no_pressure_grace_for_remote_objects() {
        let g = Duration::from_secs(30);
        let r = Duration::from_secs(240);
        let p = Duration::from_secs(5);
        // May be in the bucket: max(grace, remote), pressure ignored.
        assert_eq!(grace_in_force(g, r, Some(p), true), r);
        assert_eq!(grace_in_force(g, r, None, true), r);
        assert_eq!(
            grace_in_force(Duration::from_secs(600), r, Some(p), true),
            Duration::from_secs(600)
        );
        // Local only: the pressure grace applies, else the regular one.
        assert_eq!(grace_in_force(g, r, Some(p), false), p);
        assert_eq!(grace_in_force(g, r, None, false), g);
    }
}
