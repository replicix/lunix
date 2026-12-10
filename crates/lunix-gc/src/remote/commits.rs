//! Commit objects in the bucket (rule 9, G13, G30, FZ-R2; review 40 S7).
//!
//! Three pure pieces:
//!
//! * [`CommitRule::judge`]: keep, wait or delete one commit, by kind and
//!   floors. EPOCH, TRANSFER, the newest CONFIG and any commit that does not
//!   decode are kept for good and never enter the condemned list.
//! * [`KindMemo`]: the kind of each candidate, read once per tenure from the
//!   **bucket's** bytes (a returning host can hold another commit at the same
//!   `seq` locally).
//! * [`next_delete`]: strictly ascending deletion over the deletable commits
//!   only, the next one after the previous is confirmed.

use std::collections::BTreeMap;

use lunix_format::commit::CommitKind;
use lunix_format::CommitSeq;

/// What opening a commit object told us about it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Probe {
    /// The commit authenticated and decoded to this kind.
    Kind(CommitKind),
    /// It did not authenticate or decode (an unknown kind included). Counter
    /// `commit_kept_undecodable`.
    Undecodable,
}

/// A commit kind that is kept for good.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ControlKind {
    /// An EPOCH commit: the slot fence of every zombie owner stands on it.
    Epoch,
    /// A TRANSFER commit.
    Transfer,
    /// The newest CONFIG at or below the authority tip.
    NewestConfig,
    /// A commit that does not decode.
    Undecodable,
}

/// Why a commit object stays.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitKeep {
    /// A kind that is never deleted (`Keep::ControlKind`).
    Control(ControlKind),
    /// At or above the lower of the authority window floor and `keep_floor`.
    AtOrAboveFloor,
    /// In the rollback-floor window (G4).
    RollbackFloor,
    /// `state/pins` could not be read.
    RollbackUnreadable,
}

/// Why every remote commit delete waits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wait {
    /// No authority tip is known, so the authority window has no floor.
    NoAuthorityWindow,
    /// The newest CONFIG is above the authority tip: the one at or below it
    /// is not known, and it must not be deleted.
    UnpublishedConfig,
    /// The bucket-only search for the newest CONFIG did not finish.
    ConfigUnknown,
}

/// The verdict for one commit object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitVerdict {
    /// Below every floor and of a deletable kind.
    Deletable,
    /// Stays; never condemned for this reason.
    Keep(CommitKeep),
    /// Not decidable yet; no commit is deleted until it is.
    Wait(Wait),
}

/// The newest CONFIG at or below the authority tip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConfigAnchor {
    /// This commit.
    Newest(CommitSeq),
    /// The chain holds no CONFIG at or below the authority tip.
    NoneBelowTip,
    /// The local newest CONFIG is above the authority tip.
    AboveAuthorityTip,
    /// Not determined.
    Unknown,
}

impl ConfigAnchor {
    /// Derives the anchor from `TipInfo::newest_config` and the authority
    /// tip. `None` for the authority tip means nothing is confirmed: the
    /// anchor is [`ConfigAnchor::Unknown`] unless the chain holds no CONFIG.
    pub fn from_tip(newest_config: Option<CommitSeq>, authority_tip: Option<CommitSeq>) -> Self {
        match (newest_config, authority_tip) {
            (None, _) => Self::NoneBelowTip,
            (Some(_), None) => Self::Unknown,
            (Some(c), Some(t)) if c <= t => Self::Newest(c),
            (Some(_), Some(_)) => Self::AboveAuthorityTip,
        }
    }
}

/// The rollback floor of `state/pins` (ADR-31).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RollbackState {
    /// Unreadable: no commit is deleted.
    Unreadable,
    /// None recorded.
    NoFloor,
    /// Commits at or above this `max_commit_seq` stay.
    Floor(CommitSeq),
}

/// The floors and anchors one pass judges commits against.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CommitRule {
    window_floor: Option<CommitSeq>,
    keep_floor: CommitSeq,
    rollback: RollbackState,
    config: ConfigAnchor,
}

impl CommitRule {
    /// `window_floor` is the two-level floor of the authority window (`None`
    /// without an authority tip); `keep_floor` is GC's own.
    pub fn new(
        window_floor: Option<CommitSeq>,
        keep_floor: CommitSeq,
        rollback: RollbackState,
        config: ConfigAnchor,
    ) -> Self {
        Self {
            window_floor,
            keep_floor,
            rollback,
            config,
        }
    }

    /// Judges commit `seq`, whose bucket bytes probed as `probe`.
    pub fn judge(&self, seq: CommitSeq, probe: Probe) -> CommitVerdict {
        let kind = match probe {
            Probe::Undecodable => {
                return CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable))
            }
            Probe::Kind(k) => k,
        };
        match kind {
            CommitKind::Epoch => {
                return CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch))
            }
            CommitKind::Transfer => {
                return CommitVerdict::Keep(CommitKeep::Control(ControlKind::Transfer))
            }
            CommitKind::Full | CommitKind::Delta | CommitKind::Config => {}
        }
        // Full, Delta and Config from here on. An unresolved CONFIG anchor
        // holds every one of them back: the commit may be the CONFIG a
        // restarting daemon needs.
        match self.config {
            ConfigAnchor::Newest(c) if c == seq => {
                return CommitVerdict::Keep(CommitKeep::Control(ControlKind::NewestConfig))
            }
            ConfigAnchor::AboveAuthorityTip => return CommitVerdict::Wait(Wait::UnpublishedConfig),
            ConfigAnchor::Unknown => return CommitVerdict::Wait(Wait::ConfigUnknown),
            ConfigAnchor::Newest(_) | ConfigAnchor::NoneBelowTip => {}
        }
        let Some(window) = self.window_floor else {
            return CommitVerdict::Wait(Wait::NoAuthorityWindow);
        };
        if seq >= window.min(self.keep_floor) {
            return CommitVerdict::Keep(CommitKeep::AtOrAboveFloor);
        }
        match self.rollback {
            RollbackState::Unreadable => CommitVerdict::Keep(CommitKeep::RollbackUnreadable),
            RollbackState::Floor(f) if seq >= f => CommitVerdict::Keep(CommitKeep::RollbackFloor),
            RollbackState::Floor(_) | RollbackState::NoFloor => CommitVerdict::Deletable,
        }
    }
}

/// Per-tenure memo of commit kinds, filled from the bucket's bytes.
///
/// Each candidate is opened at most once per tenure. The memo has no way to
/// take a kind from a local copy: [`KindMemo::resolve`] runs the caller's
/// bucket read, nothing else.
#[derive(Debug, Default)]
pub struct KindMemo {
    kinds: BTreeMap<CommitSeq, Probe>,
}

impl KindMemo {
    /// An empty memo (a new tenure).
    pub fn new() -> Self {
        Self::default()
    }

    /// The kind of `seq`: the memoized one, or the result of `open_bucket`,
    /// which is memoized and called at most once per `seq`.
    pub fn resolve(&mut self, seq: CommitSeq, open_bucket: impl FnOnce() -> Probe) -> Probe {
        *self.kinds.entry(seq).or_insert_with(open_bucket)
    }

    /// Forgets `seq` once its object is deleted.
    pub fn forget(&mut self, seq: CommitSeq) {
        self.kinds.remove(&seq);
    }

    /// Commits memoized.
    pub fn len(&self) -> usize {
        self.kinds.len()
    }

    /// True when nothing is memoized.
    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }
}

/// Where the DELETE of one deletable commit stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeleteState {
    /// Not sent.
    NotSent,
    /// Queued or sent, no result yet.
    InFlight,
    /// Confirmed deleted or already gone.
    Deleted,
    /// Sent with an unknown outcome.
    Ambiguous,
}

/// One commit of the sequence: its verdict and its delete state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CommitItem {
    /// The verdict of [`CommitRule::judge`].
    pub verdict: CommitVerdict,
    /// The delete state; meaningful for [`CommitVerdict::Deletable`].
    pub state: DeleteState,
}

/// What the ascending rule allows next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Next {
    /// Queue this commit's DELETE.
    Queue(CommitSeq),
    /// The lowest open one is in flight: wait for its result.
    InFlight(CommitSeq),
    /// The lowest open one is ambiguous: the sequence stops.
    Ambiguous(CommitSeq),
    /// Some commit is undecidable: no commit is deleted.
    Hold(Wait),
    /// A higher commit is already deleted while a lower deletable one is not:
    /// a violated order, nothing is queued.
    OrderViolated(CommitSeq),
    /// Every deletable commit is deleted (or there is none).
    Done,
}

/// The next commit DELETE, ascending over the deletable commits only.
///
/// `items` is keyed by `seq`, so iteration is ascending and a `seq` cannot
/// repeat. Kept commits are skipped: a kept or undecodable commit between two
/// deletable ones does not block the higher one (review 40 S7).
pub fn next_delete(items: &BTreeMap<CommitSeq, CommitItem>) -> Next {
    if let Some(w) = items.values().find_map(|i| match i.verdict {
        CommitVerdict::Wait(w) => Some(w),
        CommitVerdict::Deletable | CommitVerdict::Keep(_) => None,
    }) {
        return Next::Hold(w);
    }
    let mut open: Option<(CommitSeq, DeleteState)> = None;
    for (&seq, item) in items {
        match item.verdict {
            CommitVerdict::Keep(_) | CommitVerdict::Wait(_) => continue,
            CommitVerdict::Deletable => {}
        }
        match (open, item.state) {
            (None, DeleteState::Deleted) => {}
            (None, _) => open = Some((seq, item.state)),
            (Some(_), DeleteState::Deleted) => return Next::OrderViolated(seq),
            (Some(_), DeleteState::NotSent | DeleteState::InFlight | DeleteState::Ambiguous) => {}
        }
    }
    match open {
        None => Next::Done,
        Some((seq, DeleteState::NotSent)) => Next::Queue(seq),
        Some((seq, DeleteState::InFlight)) => Next::InFlight(seq),
        Some((seq, DeleteState::Ambiguous)) => Next::Ambiguous(seq),
        // `open` is only set from a state other than `Deleted`.
        Some((seq, DeleteState::Deleted)) => Next::OrderViolated(seq),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> CommitSeq {
        CommitSeq(n)
    }

    /// Floors: window 40, keep 50 (so 40 is the cut), no rollback floor, the
    /// newest CONFIG at 12.
    fn rule() -> CommitRule {
        CommitRule::new(
            Some(s(40)),
            s(50),
            RollbackState::NoFloor,
            ConfigAnchor::Newest(s(12)),
        )
    }

    fn kind(k: CommitKind) -> Probe {
        Probe::Kind(k)
    }

    #[test]
    fn commit_kind_rule() {
        let r = rule();
        // The deletable kinds below the floors go.
        for k in [CommitKind::Full, CommitKind::Delta, CommitKind::Config] {
            assert_eq!(r.judge(s(5), kind(k)), CommitVerdict::Deletable, "{k:?}");
        }
        // EPOCH and TRANSFER stay below every floor, for good.
        assert_eq!(
            r.judge(s(5), kind(CommitKind::Epoch)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch))
        );
        assert_eq!(
            r.judge(s(5), kind(CommitKind::Transfer)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Transfer))
        );
        // The newest CONFIG stays, an older one goes.
        assert_eq!(
            r.judge(s(12), kind(CommitKind::Config)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::NewestConfig))
        );
        assert_eq!(
            r.judge(s(11), kind(CommitKind::Config)),
            CommitVerdict::Deletable
        );
        // A commit that does not decode stays.
        assert_eq!(
            r.judge(s(5), Probe::Undecodable),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable))
        );
    }

    #[test]
    fn epoch_commit_is_never_deleted_whatever_the_floors() {
        // Even with no authority window and an unresolved anchor the kind
        // rule keeps EPOCH, TRANSFER and undecodable commits: they must not
        // wait either, or they would sit in a hold forever.
        let r = CommitRule::new(
            None,
            s(50),
            RollbackState::Unreadable,
            ConfigAnchor::Unknown,
        );
        for p in [
            kind(CommitKind::Epoch),
            kind(CommitKind::Transfer),
            Probe::Undecodable,
        ] {
            assert!(
                matches!(
                    r.judge(s(1), p),
                    CommitVerdict::Keep(CommitKeep::Control(_))
                ),
                "{p:?}"
            );
        }
    }

    #[test]
    fn floors_keep_commits_at_or_above_the_lower_floor() {
        // window 40 < keep 50: 40 and up stay, 39 goes.
        let r = rule();
        assert_eq!(
            r.judge(s(39), kind(CommitKind::Full)),
            CommitVerdict::Deletable
        );
        assert_eq!(
            r.judge(s(40), kind(CommitKind::Full)),
            CommitVerdict::Keep(CommitKeep::AtOrAboveFloor)
        );
        // keep 30 < window 40: 30 is the cut.
        let r = CommitRule::new(
            Some(s(40)),
            s(30),
            RollbackState::NoFloor,
            ConfigAnchor::NoneBelowTip,
        );
        assert_eq!(
            r.judge(s(29), kind(CommitKind::Delta)),
            CommitVerdict::Deletable
        );
        assert_eq!(
            r.judge(s(30), kind(CommitKind::Delta)),
            CommitVerdict::Keep(CommitKeep::AtOrAboveFloor)
        );
    }

    #[test]
    fn rollback_floor_window_keeps_commits() {
        let r = CommitRule::new(
            Some(s(40)),
            s(40),
            RollbackState::Floor(s(20)),
            ConfigAnchor::NoneBelowTip,
        );
        assert_eq!(
            r.judge(s(19), kind(CommitKind::Full)),
            CommitVerdict::Deletable
        );
        assert_eq!(
            r.judge(s(20), kind(CommitKind::Full)),
            CommitVerdict::Keep(CommitKeep::RollbackFloor)
        );
        let r = CommitRule::new(
            Some(s(40)),
            s(40),
            RollbackState::Unreadable,
            ConfigAnchor::NoneBelowTip,
        );
        assert_eq!(
            r.judge(s(1), kind(CommitKind::Full)),
            CommitVerdict::Keep(CommitKeep::RollbackUnreadable)
        );
    }

    #[test]
    fn unresolved_config_or_window_makes_every_deletable_kind_wait() {
        let full = kind(CommitKind::Full);
        let r = CommitRule::new(
            Some(s(40)),
            s(40),
            RollbackState::NoFloor,
            ConfigAnchor::AboveAuthorityTip,
        );
        assert_eq!(
            r.judge(s(1), full),
            CommitVerdict::Wait(Wait::UnpublishedConfig)
        );
        assert_eq!(
            r.judge(s(1), kind(CommitKind::Config)),
            CommitVerdict::Wait(Wait::UnpublishedConfig)
        );
        let r = CommitRule::new(
            Some(s(40)),
            s(40),
            RollbackState::NoFloor,
            ConfigAnchor::Unknown,
        );
        assert_eq!(
            r.judge(s(1), full),
            CommitVerdict::Wait(Wait::ConfigUnknown)
        );
        let r = CommitRule::new(
            None,
            s(40),
            RollbackState::NoFloor,
            ConfigAnchor::NoneBelowTip,
        );
        assert_eq!(
            r.judge(s(1), full),
            CommitVerdict::Wait(Wait::NoAuthorityWindow)
        );
    }

    #[test]
    fn config_anchor_from_tip() {
        assert_eq!(
            ConfigAnchor::from_tip(None, Some(s(9))),
            ConfigAnchor::NoneBelowTip
        );
        assert_eq!(
            ConfigAnchor::from_tip(None, None),
            ConfigAnchor::NoneBelowTip
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(3)), Some(s(9))),
            ConfigAnchor::Newest(s(3))
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(9)), Some(s(9))),
            ConfigAnchor::Newest(s(9))
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(10)), Some(s(9))),
            ConfigAnchor::AboveAuthorityTip
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(3)), None),
            ConfigAnchor::Unknown
        );
    }

    #[test]
    fn kind_memo_reads_the_bucket_once_and_never_the_local_copy() {
        let mut memo = KindMemo::new();
        assert!(memo.is_empty());
        let mut calls = 0;
        // The bucket says EPOCH; a local copy at the same seq would say FULL
        // but the memo has no door for it.
        let first = memo.resolve(s(7), || {
            calls += 1;
            kind(CommitKind::Epoch)
        });
        let again = memo.resolve(s(7), || {
            calls += 1;
            kind(CommitKind::Full)
        });
        assert_eq!(memo.len(), 1);
        assert_eq!(
            (first, again, calls),
            (kind(CommitKind::Epoch), kind(CommitKind::Epoch), 1)
        );
        memo.forget(s(7));
        assert!(memo.is_empty());
    }

    fn item(verdict: CommitVerdict, state: DeleteState) -> CommitItem {
        CommitItem { verdict, state }
    }

    fn del(state: DeleteState) -> CommitItem {
        item(CommitVerdict::Deletable, state)
    }

    fn kept() -> CommitItem {
        item(
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch)),
            DeleteState::NotSent,
        )
    }

    fn map(v: &[(u64, CommitItem)]) -> BTreeMap<CommitSeq, CommitItem> {
        v.iter().map(|&(n, i)| (s(n), i)).collect()
    }

    #[test]
    fn ascending_commit_order() {
        use DeleteState::*;
        // Existence: the sequence has deletable commits to order.
        let m = map(&[(1, del(NotSent)), (2, del(NotSent)), (3, del(NotSent))]);
        assert_eq!(m.len(), 3);
        // Lowest first, one at a time.
        assert_eq!(next_delete(&m), Next::Queue(s(1)));
        // In flight: no second one.
        let m = map(&[(1, del(InFlight)), (2, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::InFlight(s(1)));
        // After the first is confirmed the next is queued.
        let m = map(&[(1, del(Deleted)), (2, del(NotSent)), (3, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Queue(s(2)));
        // Ambiguous stops the sequence.
        let m = map(&[(1, del(Deleted)), (2, del(Ambiguous)), (3, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Ambiguous(s(2)));
        // All done.
        let m = map(&[(1, del(Deleted)), (2, del(Deleted))]);
        assert_eq!(next_delete(&m), Next::Done);
        assert_eq!(next_delete(&BTreeMap::new()), Next::Done);
        // A higher commit gone while a lower one is open: refuse.
        let m = map(&[(1, del(NotSent)), (2, del(Deleted))]);
        assert_eq!(next_delete(&m), Next::OrderViolated(s(2)));
    }

    #[test]
    fn undecodable_commit_does_not_block_higher_deletes() {
        use DeleteState::*;
        let undecodable = item(
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable)),
            NotSent,
        );
        // 1 deleted, 2 kept for good, 3 deletable: 3 is next.
        let m = map(&[(1, del(Deleted)), (2, undecodable), (3, del(NotSent))]);
        assert_eq!(m.len(), 3);
        assert_eq!(next_delete(&m), Next::Queue(s(3)));
        // A kept commit below the lowest deletable one changes nothing.
        let m = map(&[(1, kept()), (2, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Queue(s(2)));
        // A kept one does not hide an ambiguous lower one.
        let m = map(&[(1, del(Ambiguous)), (2, kept()), (3, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Ambiguous(s(1)));
    }

    #[test]
    fn any_waiting_commit_holds_the_whole_sequence() {
        use DeleteState::*;
        let wait = item(CommitVerdict::Wait(Wait::UnpublishedConfig), NotSent);
        // The waiting commit is above the deletable one; still no delete.
        let m = map(&[(1, del(NotSent)), (2, wait)]);
        assert_eq!(next_delete(&m), Next::Hold(Wait::UnpublishedConfig));
    }
}
