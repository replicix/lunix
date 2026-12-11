//! Rule 3 of plan M14 as one decision (design sections 3 R4-R8, R13 and 5.2).
//!
//! An object is deleted from the bucket only when **every** [`Condition`]
//! holds. [`decide`] checks them in a fixed order and names the first that
//! does not; the order does not change the answer, only the name reported.
//! Each input is an enum or a typed value from the other pure modules. A
//! fact the caller does not have is a value that defers ([`Hints::Unknown`],
//! a [`CommitVerdict::Wait`]), never the value that passes, and the object
//! kind is part of the type ([`Subject`]): a commit cannot be decided without
//! a verdict and a segment cannot be decided without a hint state.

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
    /// (R8) The hint state of the segment is not known: no decision.
    HintsUnknown,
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
            | Self::CommitRule
            | Self::HintsUnknown => false,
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
///
/// `BeganAfterGraceEnd` only for a mark that began after the grace ended,
/// **after this tenure's token was confirmed**, and that judged this object
/// dead; on a tenure change every recheck is `None` (caller obligation C11).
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
    /// `deps[seg]` is empty over every root of the mark (C2).
    Free,
    /// Some root of the mark has a hint into the segment.
    HintedByRoot,
    /// The mark did not judge the segment, or a root could not be read.
    Unknown,
}

/// The object being decided, with the facts its kind needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Subject {
    /// A segment: above-the-mark class and R8.
    Segment {
        /// Condition (c).
        above: AboveMark,
        /// Condition (R8).
        hints: Hints,
    },
    /// A map pack: above-the-mark class.
    Pack {
        /// Condition (c).
        above: AboveMark,
    },
    /// An index run: above-the-mark class.
    Run {
        /// Condition (c).
        above: AboveMark,
    },
    /// A commit object: condition (f).
    Commit(CommitVerdict),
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
    /// Condition (e).
    pub index: IndexMode,
    /// The object and its kind-specific facts.
    pub subject: Subject,
}

/// The decision.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// Every condition holds: queue the DELETE.
    Delete,
    /// The first condition that does not hold.
    Defer(Condition),
}

/// One gate of [`decide`], named for the mutation gate (C3, RC20): with the
/// `mutate` feature a test switches one off and the test of that condition
/// must go red (`tests/remote_mutate.rs`). The shipped build never switches
/// one off: [`decide`] passes `None`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Gate {
    /// The token is confirmed ([`Condition::EpochToken`]).
    EpochToken,
    /// The lease is `Live` ([`Condition::LeaseLive`]).
    LeaseLive,
    /// The object is on the condemned list ([`Condition::Condemned`]).
    Condemned,
    /// The remote grace ended ([`Condition::RemoteGrace`]).
    RemoteGrace,
    /// A recheck mark began after the grace ([`Condition::Recheck`]).
    Recheck,
    /// Not above the mark, unless an orphan ([`Condition::AboveMark`]).
    AboveMark,
    /// The index is complete ([`Condition::IndexComplete`]).
    IndexComplete,
    /// The commit rule ([`Condition::CommitRule`]).
    CommitRule,
    /// No root has a hint into the segment ([`Condition::StaleHint`] and
    /// [`Condition::HintsUnknown`]).
    StaleHint,
    /// Extents read from the bucket for compaction are opened with
    /// `verify_id`, as a scan opens them (`remote::source`, R1).
    SourceVerifyId,
}

/// Decides one object.
///
/// `Delete` queues; it deletes nothing, and it is **not** a fence check: the
/// facts are the recheck mark's and minutes old when the DELETE leaves. The
/// fence is checked per key by the reaper (obligation B1, see the module
/// docs of `remote`); [`Authority`] here is only a first filter.
pub fn decide(i: &Inputs) -> Decision {
    decide_with(i, None)
}

/// [`decide`] with one gate switched off (the mutation gate only).
#[cfg(feature = "mutate")]
pub fn decide_gated(i: &Inputs, off: Option<Gate>) -> Decision {
    decide_with(i, off)
}

fn decide_with(i: &Inputs, off: Option<Gate>) -> Decision {
    let on = |g: Gate| off != Some(g);
    match i.authority {
        Authority::Confirmed => {}
        Authority::NoToken | Authority::EpochChanged => {
            if on(Gate::EpochToken) {
                return Decision::Defer(Condition::EpochToken);
            }
        }
        Authority::NotLive(_) => {
            if on(Gate::LeaseLive) {
                return Decision::Defer(Condition::LeaseLive);
            }
        }
    }
    match i.listing {
        Listing::Condemned => {}
        Listing::NotListed => {
            if on(Gate::Condemned) {
                return Decision::Defer(Condition::Condemned);
            }
        }
    }
    match i.grace {
        GraceState::Done => {}
        GraceState::Pending => {
            if on(Gate::RemoteGrace) {
                return Decision::Defer(Condition::RemoteGrace);
            }
        }
    }
    match i.recheck {
        Recheck::BeganAfterGraceEnd => {}
        Recheck::None | Recheck::BeganBeforeGraceEnd => {
            if on(Gate::Recheck) {
                return Decision::Defer(Condition::Recheck);
            }
        }
    }
    let above = match i.subject {
        Subject::Segment { above, .. } | Subject::Pack { above } | Subject::Run { above } => {
            Some(above)
        }
        Subject::Commit(_) => None,
    };
    if above.is_some_and(AboveMark::keeps) && on(Gate::AboveMark) {
        return Decision::Defer(Condition::AboveMark);
    }
    match i.index {
        IndexMode::Complete => {}
        IndexMode::Lazy => {
            if on(Gate::IndexComplete) {
                return Decision::Defer(Condition::IndexComplete);
            }
        }
    }
    match i.subject {
        Subject::Pack { .. } | Subject::Run { .. } => Decision::Delete,
        Subject::Segment { hints, .. } => match hints {
            Hints::Free => Decision::Delete,
            Hints::HintedByRoot | Hints::Unknown if !on(Gate::StaleHint) => Decision::Delete,
            Hints::HintedByRoot => Decision::Defer(Condition::StaleHint),
            Hints::Unknown => Decision::Defer(Condition::HintsUnknown),
        },
        Subject::Commit(v) => match v {
            CommitVerdict::Deletable => Decision::Delete,
            CommitVerdict::Keep(_) | CommitVerdict::Wait(_) => {
                if on(Gate::CommitRule) {
                    Decision::Defer(Condition::CommitRule)
                } else {
                    Decision::Delete
                }
            }
        },
    }
}

/// Whether an object may be in the bucket.
///
/// With a remote half the value is always [`Tier::Remote`]: there is no
/// "present" set (ruling Q2), so "not uploaded as far as I know" is still
/// `Remote`. [`Tier::LocalOnly`] is for a volume without a remote tier.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tier {
    /// The volume has no remote tier.
    LocalOnly,
    /// The volume has a remote tier.
    Remote,
}

/// The grace in force for one object (R13, plan rule 3a).
///
/// On a [`Tier::Remote`] volume every object kind waits
/// `max(grace, remote_grace)` whatever the pressure. A [`Tier::LocalOnly`]
/// volume may take the shorter `pressure` grace (ADR-32), which is a segment
/// rule: `pressure` is `Some` for segments only.
pub fn grace_in_force(
    grace: Duration,
    remote_grace: Duration,
    pressure: Option<Duration>,
    tier: Tier,
) -> Duration {
    match tier {
        Tier::Remote => grace.max(remote_grace),
        Tier::LocalOnly => pressure.unwrap_or(grace),
    }
}

#[cfg(test)]
mod tests {
    use lunix_format::ObjId;

    use super::super::commits::{CommitKeep, ControlKind, Wait};
    use super::super::epoch::{OpenFloor, OrphanRule, Protect};
    use super::*;

    const FENCES: [FenceState; 3] = [
        FenceState::Claiming,
        FenceState::Fencing {
            since: Duration::from_secs(1),
        },
        FenceState::Fenced,
    ];

    fn authorities() -> Vec<Authority> {
        let mut v = vec![
            Authority::Confirmed,
            Authority::NoToken,
            Authority::EpochChanged,
        ];
        v.extend(FENCES.map(Authority::NotLive));
        v
    }

    /// Asserts that `list` holds every variant: `idx` is an exhaustive match
    /// (a new variant stops compiling) that numbers the variants `0..n`.
    fn covers<T: Copy + std::fmt::Debug>(list: &[T], idx: fn(T) -> usize, n: usize) {
        let mut seen: Vec<usize> = list.iter().map(|&t| idx(t)).collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..n).collect::<Vec<_>>(), "{list:?}");
    }

    fn protects() -> [Protect; 4] {
        let l = [
            Protect::CurrentEpoch,
            Protect::LaterEpoch,
            Protect::OwnOpen,
            Protect::NoToken,
        ];
        covers(
            &l,
            |p| match p {
                Protect::CurrentEpoch => 0,
                Protect::LaterEpoch => 1,
                Protect::OwnOpen => 2,
                Protect::NoToken => 3,
            },
            4,
        );
        l
    }

    fn aboves() -> Vec<AboveMark> {
        let mut v = vec![AboveMark::NotAbove, AboveMark::Orphan];
        v.extend(protects().map(AboveMark::Protected));
        covers(
            &v,
            |a| match a {
                AboveMark::NotAbove => 0,
                AboveMark::Orphan => 1,
                AboveMark::Protected(Protect::CurrentEpoch) => 2,
                AboveMark::Protected(Protect::LaterEpoch) => 3,
                AboveMark::Protected(Protect::OwnOpen) => 4,
                AboveMark::Protected(Protect::NoToken) => 5,
            },
            6,
        );
        v
    }

    fn verdicts() -> Vec<CommitVerdict> {
        let v = vec![
            CommitVerdict::Deletable,
            CommitVerdict::Keep(CommitKeep::AtOrAboveFloor),
            CommitVerdict::Keep(CommitKeep::RollbackFloor),
            CommitVerdict::Keep(CommitKeep::RollbackUnreadable),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Transfer)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::NewestConfig)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable)),
            CommitVerdict::Wait(Wait::NoAuthorityWindow),
            CommitVerdict::Wait(Wait::UnpublishedConfig),
            CommitVerdict::Wait(Wait::ConfigUnknown),
            CommitVerdict::Wait(Wait::KindUnread),
        ];
        covers(
            &v,
            |c| match c {
                CommitVerdict::Deletable => 0,
                CommitVerdict::Keep(CommitKeep::AtOrAboveFloor) => 1,
                CommitVerdict::Keep(CommitKeep::RollbackFloor) => 2,
                CommitVerdict::Keep(CommitKeep::RollbackUnreadable) => 3,
                CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch)) => 4,
                CommitVerdict::Keep(CommitKeep::Control(ControlKind::Transfer)) => 5,
                CommitVerdict::Keep(CommitKeep::Control(ControlKind::NewestConfig)) => 6,
                CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable)) => 7,
                CommitVerdict::Wait(Wait::NoAuthorityWindow) => 8,
                CommitVerdict::Wait(Wait::UnpublishedConfig) => 9,
                CommitVerdict::Wait(Wait::ConfigUnknown) => 10,
                CommitVerdict::Wait(Wait::KindUnread) => 11,
            },
            12,
        );
        v
    }

    fn subjects() -> Vec<Subject> {
        let mut v = Vec::new();
        for above in aboves() {
            for hints in [Hints::Free, Hints::HintedByRoot, Hints::Unknown] {
                v.push(Subject::Segment { above, hints });
            }
            v.push(Subject::Pack { above });
            v.push(Subject::Run { above });
        }
        v.extend(verdicts().into_iter().map(Subject::Commit));
        v
    }

    /// The independent oracle: the conditions that fail, in the order
    /// `decide` reports them.
    fn failing(i: &Inputs) -> Vec<Condition> {
        let mut f = Vec::new();
        match i.authority {
            Authority::Confirmed => {}
            Authority::NoToken | Authority::EpochChanged => f.push(Condition::EpochToken),
            Authority::NotLive(_) => f.push(Condition::LeaseLive),
        }
        if i.listing != Listing::Condemned {
            f.push(Condition::Condemned);
        }
        if i.grace != GraceState::Done {
            f.push(Condition::RemoteGrace);
        }
        if i.recheck != Recheck::BeganAfterGraceEnd {
            f.push(Condition::Recheck);
        }
        let above = match i.subject {
            Subject::Segment { above, .. } | Subject::Pack { above } | Subject::Run { above } => {
                Some(above)
            }
            Subject::Commit(_) => None,
        };
        if matches!(above, Some(AboveMark::Protected(_))) {
            f.push(Condition::AboveMark);
        }
        if i.index != IndexMode::Complete {
            f.push(Condition::IndexComplete);
        }
        match i.subject {
            Subject::Segment {
                hints: Hints::HintedByRoot,
                ..
            } => f.push(Condition::StaleHint),
            Subject::Segment {
                hints: Hints::Unknown,
                ..
            } => f.push(Condition::HintsUnknown),
            Subject::Commit(v) if v != CommitVerdict::Deletable => f.push(Condition::CommitRule),
            Subject::Segment { .. }
            | Subject::Pack { .. }
            | Subject::Run { .. }
            | Subject::Commit(_) => {}
        }
        f
    }

    #[test]
    fn decide_product_only_the_all_ok_tuple_deletes() {
        let mut total = 0usize;
        let mut deletes = 0usize;
        for authority in authorities() {
            for listing in [Listing::Condemned, Listing::NotListed] {
                for grace in [GraceState::Pending, GraceState::Done] {
                    for recheck in [
                        Recheck::None,
                        Recheck::BeganBeforeGraceEnd,
                        Recheck::BeganAfterGraceEnd,
                    ] {
                        for index in [IndexMode::Complete, IndexMode::Lazy] {
                            for subject in subjects() {
                                let i = Inputs {
                                    authority,
                                    listing,
                                    grace,
                                    recheck,
                                    index,
                                    subject,
                                };
                                let bad = failing(&i);
                                total += 1;
                                match decide(&i) {
                                    Decision::Delete => {
                                        deletes += 1;
                                        assert!(bad.is_empty(), "deleted with {bad:?}: {i:?}");
                                    }
                                    Decision::Defer(c) => {
                                        assert_eq!(Some(&c), bad.first(), "{i:?}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Existence: the product is large and the delete cases are present.
        // Only one tuple of the other facts is all-ok, and it has 7 ok
        // subjects: 2 passing classes of a Free segment, a pack and a run each,
        // and the deletable commit.
        assert_eq!(subjects().len(), 42);
        assert_eq!(total, 6 * 2 * 2 * 3 * 2 * 42);
        assert_eq!(deletes, 7);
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
            HintsUnknown,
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
        for f in FENCES {
            assert_eq!(Authority::read(Some(e), e, f), Authority::NotLive(f));
        }
    }

    #[test]
    fn no_pressure_grace_for_remote_objects() {
        let g = Duration::from_secs(30);
        let r = Duration::from_secs(240);
        let p = Duration::from_secs(5);
        assert_eq!(grace_in_force(g, r, Some(p), Tier::Remote), r);
        assert_eq!(grace_in_force(g, r, None, Tier::Remote), r);
        assert_eq!(
            grace_in_force(Duration::from_secs(600), r, Some(p), Tier::Remote),
            Duration::from_secs(600)
        );
        assert_eq!(grace_in_force(g, r, Some(p), Tier::LocalOnly), p);
        assert_eq!(grace_in_force(g, r, None, Tier::LocalOnly), g);
    }

    #[test]
    fn orphan_rule_feeds_the_subject() {
        // An orphan passes (c); an own pre-flip id does not.
        let rule = OrphanRule::new(
            Epoch(1),
            OpenFloor::new(ObjId::new(0, 100).expect("id")),
            super::super::epoch::HighWaterMark::from(0),
        );
        let ok = |id: ObjId| Inputs {
            authority: Authority::Confirmed,
            listing: Listing::Condemned,
            grace: GraceState::Done,
            recheck: Recheck::BeganAfterGraceEnd,
            index: IndexMode::Complete,
            subject: Subject::Pack {
                above: rule.classify(id),
            },
        };
        assert_eq!(
            decide(&ok(ObjId::new(0, 50).expect("id"))),
            Decision::Delete
        );
        assert_eq!(
            decide(&ok(ObjId::new(0, 150).expect("id"))),
            Decision::Defer(Condition::AboveMark)
        );
    }
}
