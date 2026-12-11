//! Commit objects in the bucket (rule 9, G13, G30, FZ-R2; review 40 S7).
//!
//! Three pure pieces:
//!
//! * [`CommitRule::judge`]: keep, wait or delete one commit: floors first
//!   ([`CommitRule::needs_probe`] says whether the bucket must be read at
//!   all), then kind, then the CONFIG anchor. EPOCH, TRANSFER, the newest
//!   CONFIG and any commit that does not decode are kept for good and never
//!   enter the condemned list.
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
    /// The newest CONFIG is not established: no anchor, an anchor the bucket
    /// does not confirm, or a CONFIG above the anchor.
    ConfigUnknown,
    /// The bucket read of the commit failed or did not happen. Never a
    /// "kept" state: the ascending rule must hold the higher commits.
    KindUnread,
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
    /// Derives the anchor from `TipInfo::newest_config` (read from the
    /// **local** store), the authority tip, and the bucket's probe of the
    /// anchor commit (`anchor_probe`: the seq probed and its kind; `None` when
    /// unread or a 404). A probe of any other seq counts as no probe.
    ///
    /// The anchor is [`ConfigAnchor::Newest`] only when the bucket's commit at
    /// that seq is a CONFIG: a returning host can hold another commit there.
    /// Any doubt is [`ConfigAnchor::Unknown`] (caller obligation C7).
    pub fn from_tip(
        newest_config: Option<CommitSeq>,
        authority_tip: Option<CommitSeq>,
        anchor_probe: Option<(CommitSeq, Probe)>,
    ) -> Self {
        match (newest_config, authority_tip) {
            (None, _) => Self::NoneBelowTip,
            (Some(_), None) => Self::Unknown,
            (Some(c), Some(t)) if c <= t => match anchor_probe {
                Some((seq, Probe::Kind(CommitKind::Config))) if seq == c => Self::Newest(c),
                Some(_) | None => Self::Unknown,
            },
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

    /// The floor step of [`CommitRule::judge`]: everything decidable without
    /// reading the commit.
    fn floor_step(&self, seq: CommitSeq) -> Result<(), CommitVerdict> {
        let Some(window) = self.window_floor else {
            return Err(CommitVerdict::Wait(Wait::NoAuthorityWindow));
        };
        if seq >= window.min(self.keep_floor) {
            return Err(CommitVerdict::Keep(CommitKeep::AtOrAboveFloor));
        }
        match self.rollback {
            RollbackState::Unreadable => Err(CommitVerdict::Keep(CommitKeep::RollbackUnreadable)),
            RollbackState::Floor(f) if seq >= f => {
                Err(CommitVerdict::Keep(CommitKeep::RollbackFloor))
            }
            RollbackState::Floor(_) | RollbackState::NoFloor => Ok(()),
        }
    }

    /// True when `seq` is below every floor, so its kind decides and the
    /// caller must read it from the bucket. At or above a floor, in the
    /// rollback window or with unreadable pins no GET is made (R14).
    pub fn needs_probe(&self, seq: CommitSeq) -> bool {
        self.floor_step(seq).is_ok()
    }

    /// Judges commit `seq`. `probe` is the bucket's answer: `None` when it
    /// was not read (`needs_probe` was false) or the read failed. A 404 is
    /// judged as a FULL by the caller (S6): the bucket has no such commit, so
    /// there is nothing to send and the local copy is deleted when the floors
    /// allow it. The kind keep (EPOCH, TRANSFER) cannot apply to an object
    /// the bucket never had.
    ///
    /// Order: floors, then kind, then the CONFIG anchor. A kept or waiting
    /// commit never enters the condemned list (C9).
    pub fn judge(&self, seq: CommitSeq, probe: Option<Probe>) -> CommitVerdict {
        if let Err(v) = self.floor_step(seq) {
            return v;
        }
        let kind = match probe {
            None => return CommitVerdict::Wait(Wait::KindUnread),
            Some(Probe::Undecodable) => {
                return CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable))
            }
            Some(Probe::Kind(k)) => k,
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
        let is_config = kind == CommitKind::Config;
        match self.config {
            ConfigAnchor::Newest(c) if c == seq => {
                CommitVerdict::Keep(CommitKeep::Control(ControlKind::NewestConfig))
            }
            // A CONFIG above the anchor contradicts it.
            ConfigAnchor::Newest(c) if is_config && seq > c => {
                CommitVerdict::Wait(Wait::ConfigUnknown)
            }
            ConfigAnchor::Newest(_) => CommitVerdict::Deletable,
            // No anchor, yet the bucket holds a CONFIG.
            ConfigAnchor::NoneBelowTip if is_config => CommitVerdict::Wait(Wait::ConfigUnknown),
            ConfigAnchor::NoneBelowTip => CommitVerdict::Deletable,
            ConfigAnchor::AboveAuthorityTip => CommitVerdict::Wait(Wait::UnpublishedConfig),
            ConfigAnchor::Unknown => CommitVerdict::Wait(Wait::ConfigUnknown),
        }
    }
}

/// Per-tenure memo of commit kinds, filled from the bucket's bytes.
///
/// Each candidate is opened at most once per tenure, and only a successful
/// read is memoized. The memo has no way to take a kind from a local copy:
/// [`KindMemo::resolve`] runs the caller's bucket read, nothing else.
#[derive(Debug, Default)]
pub struct KindMemo {
    kinds: BTreeMap<CommitSeq, Probe>,
}

impl KindMemo {
    /// An empty memo (a new tenure).
    pub fn new() -> Self {
        Self::default()
    }

    /// The kind of `seq`: the memoized one, or the result of `open_bucket`.
    /// Only `Ok(Some(_))` is memoized. `Ok(None)` (a 404: the caller drops the
    /// id from the scan set) and an `Err` (the caller turns it into
    /// [`Wait::KindUnread`]) are returned as they are and not memoized.
    ///
    /// # Errors
    /// Whatever `open_bucket` returns.
    pub fn resolve<E>(
        &mut self,
        seq: CommitSeq,
        open_bucket: impl FnOnce() -> Result<Option<Probe>, E>,
    ) -> Result<Option<Probe>, E> {
        if let Some(p) = self.kinds.get(&seq) {
            return Ok(Some(*p));
        }
        let p = open_bucket()?;
        if let Some(p) = p {
            self.kinds.insert(seq, p);
        }
        Ok(p)
    }

    /// The memoized kind of `seq`, if any.
    pub fn get(&self, seq: CommitSeq) -> Option<Probe> {
        self.kinds.get(&seq).copied()
    }

    /// Memoizes a kind that was read (never an error).
    pub fn insert(&mut self, seq: CommitSeq, p: Probe) {
        self.kinds.insert(seq, p);
    }

    /// Forgets `seq`. Called when its DELETE is `Deleted` and when the
    /// bucket answers 404, never on `Ambiguous`: the object may still exist.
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
    /// The delete state. [`DeleteState::InFlight`] and
    /// [`DeleteState::Ambiguous`] count whatever the verdict: a row that
    /// turned `Keep` (a new rollback floor) after its DELETE was queued
    /// still stops the sequence.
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
/// deletable ones does not block the higher one (review 40 S7). One DELETE at
/// a time: a deletable commit in flight or ambiguous **anywhere** in the map,
/// also above the lowest open one, stops the sequence, and a `Deleted` row
/// above an open one is an order violation. Nothing is queued in those cases.
///
/// Caller obligations (C10): the `commits/` listing is complete (all pages,
/// no error) before any commit delete of the pass, the map holds every listed
/// deletable commit and keeps its `Deleted` rows for the tenure, only the
/// seq of [`Next::Queue`] is admitted, and if `decide` defers that one no
/// higher commit is queued. `Ambiguous` returns to `NotSent` only at a later
/// pass. The local commit delete comes after the remote one.
pub fn next_delete(items: &BTreeMap<CommitSeq, CommitItem>) -> Next {
    if let Some(w) = items.values().find_map(|i| match i.verdict {
        CommitVerdict::Wait(w) => Some(w),
        CommitVerdict::Deletable | CommitVerdict::Keep(_) => None,
    }) {
        return Next::Hold(w);
    }
    let mut lowest_open: Option<CommitSeq> = None;
    let mut violated: Option<CommitSeq> = None;
    let mut ambiguous: Option<CommitSeq> = None;
    let mut in_flight: Option<CommitSeq> = None;
    for (&seq, item) in items {
        // The state is read before the verdict is used to skip a row: a row
        // whose DELETE is in flight or ambiguous stops the sequence even when
        // it has since turned into a kept commit.
        let deletable = match item.verdict {
            CommitVerdict::Deletable => true,
            CommitVerdict::Keep(_) | CommitVerdict::Wait(_) => false,
        };
        match item.state {
            DeleteState::Deleted => {
                if deletable && lowest_open.is_some() {
                    violated.get_or_insert(seq);
                }
            }
            DeleteState::NotSent => {
                if deletable {
                    lowest_open.get_or_insert(seq);
                }
            }
            DeleteState::InFlight => {
                lowest_open.get_or_insert(seq);
                in_flight.get_or_insert(seq);
            }
            DeleteState::Ambiguous => {
                lowest_open.get_or_insert(seq);
                ambiguous.get_or_insert(seq);
            }
        }
    }
    if let Some(seq) = violated {
        return Next::OrderViolated(seq);
    }
    if let Some(seq) = ambiguous {
        return Next::Ambiguous(seq);
    }
    if let Some(seq) = in_flight {
        return Next::InFlight(seq);
    }
    match lowest_open {
        Some(seq) => Next::Queue(seq),
        None => Next::Done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> CommitSeq {
        CommitSeq(n)
    }

    fn kind(k: CommitKind) -> Option<Probe> {
        Some(Probe::Kind(k))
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

    fn with_anchor(a: ConfigAnchor) -> CommitRule {
        CommitRule::new(Some(s(40)), s(40), RollbackState::NoFloor, a)
    }

    #[test]
    fn commit_kind_rule() {
        let r = rule();
        for k in [CommitKind::Full, CommitKind::Delta, CommitKind::Config] {
            // Config at 5 is below the anchor 12.
            assert_eq!(r.judge(s(5), kind(k)), CommitVerdict::Deletable, "{k:?}");
        }
        assert_eq!(
            r.judge(s(5), kind(CommitKind::Epoch)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Epoch))
        );
        assert_eq!(
            r.judge(s(5), kind(CommitKind::Transfer)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Transfer))
        );
        assert_eq!(
            r.judge(s(12), kind(CommitKind::Config)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::NewestConfig))
        );
        assert_eq!(
            r.judge(s(11), kind(CommitKind::Config)),
            CommitVerdict::Deletable
        );
        assert_eq!(
            r.judge(s(5), Some(Probe::Undecodable)),
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable))
        );
    }

    #[test]
    fn epoch_commit_is_never_deletable_whatever_the_floors() {
        let anchors = [
            ConfigAnchor::Newest(s(12)),
            ConfigAnchor::NoneBelowTip,
            ConfigAnchor::AboveAuthorityTip,
            ConfigAnchor::Unknown,
        ];
        let rollbacks = [
            RollbackState::Unreadable,
            RollbackState::NoFloor,
            RollbackState::Floor(s(3)),
        ];
        let mut judged = 0;
        for a in anchors {
            for rb in rollbacks {
                for window in [None, Some(s(40))] {
                    let r = CommitRule::new(window, s(50), rb, a);
                    for p in [
                        kind(CommitKind::Epoch),
                        kind(CommitKind::Transfer),
                        Some(Probe::Undecodable),
                    ] {
                        judged += 1;
                        assert_ne!(r.judge(s(1), p), CommitVerdict::Deletable, "{p:?} {r:?}");
                    }
                }
            }
        }
        assert_eq!(judged, 72);
        // Below every floor the kind keeps for good.
        for p in [
            kind(CommitKind::Epoch),
            kind(CommitKind::Transfer),
            Some(Probe::Undecodable),
        ] {
            assert!(matches!(
                rule().judge(s(1), p),
                CommitVerdict::Keep(CommitKeep::Control(_))
            ));
        }
    }

    #[test]
    fn floors_keep_commits_at_or_above_the_lower_floor() {
        let r = rule();
        assert_eq!(
            r.judge(s(39), kind(CommitKind::Full)),
            CommitVerdict::Deletable
        );
        assert_eq!(
            r.judge(s(40), kind(CommitKind::Full)),
            CommitVerdict::Keep(CommitKeep::AtOrAboveFloor)
        );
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
    fn commit_at_or_above_the_floor_is_kept_without_a_probe() {
        let r = rule();
        assert!(r.needs_probe(s(39)));
        assert!(!r.needs_probe(s(40)));
        assert!(!r.needs_probe(s(1000)));
        // No probe given: still kept, no wait, even with an unresolved anchor.
        let r = with_anchor(ConfigAnchor::Unknown);
        assert_eq!(
            r.judge(s(40), None),
            CommitVerdict::Keep(CommitKeep::AtOrAboveFloor)
        );
        // Rollback window and unreadable pins need no probe either.
        let rb = CommitRule::new(
            Some(s(40)),
            s(40),
            RollbackState::Floor(s(20)),
            ConfigAnchor::NoneBelowTip,
        );
        assert!(rb.needs_probe(s(19)));
        assert!(!rb.needs_probe(s(20)));
        let un = CommitRule::new(
            Some(s(40)),
            s(40),
            RollbackState::Unreadable,
            ConfigAnchor::NoneBelowTip,
        );
        assert!(!un.needs_probe(s(1)));
        // No authority window: nothing is decidable, no GET either way.
        let nw = CommitRule::new(
            None,
            s(40),
            RollbackState::NoFloor,
            ConfigAnchor::NoneBelowTip,
        );
        assert!(!nw.needs_probe(s(1)));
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
        let r = with_anchor(ConfigAnchor::AboveAuthorityTip);
        assert_eq!(
            r.judge(s(1), full),
            CommitVerdict::Wait(Wait::UnpublishedConfig)
        );
        assert_eq!(
            r.judge(s(1), kind(CommitKind::Config)),
            CommitVerdict::Wait(Wait::UnpublishedConfig)
        );
        let r = with_anchor(ConfigAnchor::Unknown);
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
    fn unread_commit_below_the_floors_waits() {
        assert_eq!(
            rule().judge(s(5), None),
            CommitVerdict::Wait(Wait::KindUnread)
        );
    }

    #[test]
    fn config_above_the_anchor_is_never_deletable() {
        // Anchor 12; the bucket's commit 30 is a CONFIG below the floors.
        let r = rule();
        assert_eq!(
            r.judge(s(30), kind(CommitKind::Config)),
            CommitVerdict::Wait(Wait::ConfigUnknown)
        );
        // A FULL at 30 is fine.
        assert_eq!(
            r.judge(s(30), kind(CommitKind::Full)),
            CommitVerdict::Deletable
        );
    }

    #[test]
    fn config_with_no_anchor_is_never_deletable() {
        let r = with_anchor(ConfigAnchor::NoneBelowTip);
        assert_eq!(
            r.judge(s(5), kind(CommitKind::Config)),
            CommitVerdict::Wait(Wait::ConfigUnknown)
        );
        assert_eq!(
            r.judge(s(5), kind(CommitKind::Full)),
            CommitVerdict::Deletable
        );
    }

    #[test]
    fn config_anchor_from_tip() {
        let cfg = |n: u64| Some((s(n), Probe::Kind(CommitKind::Config)));
        assert_eq!(
            ConfigAnchor::from_tip(None, Some(s(9)), None),
            ConfigAnchor::NoneBelowTip
        );
        assert_eq!(
            ConfigAnchor::from_tip(None, None, None),
            ConfigAnchor::NoneBelowTip
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(3)), Some(s(9)), cfg(3)),
            ConfigAnchor::Newest(s(3))
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(9)), Some(s(9)), cfg(9)),
            ConfigAnchor::Newest(s(9))
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(10)), Some(s(9)), None),
            ConfigAnchor::AboveAuthorityTip
        );
        assert_eq!(
            ConfigAnchor::from_tip(Some(s(3)), None, cfg(3)),
            ConfigAnchor::Unknown
        );
    }

    #[test]
    fn anchor_that_is_not_a_config_in_the_bucket_is_unknown() {
        for p in [
            None,
            Some((s(3), Probe::Undecodable)),
            Some((s(3), Probe::Kind(CommitKind::Full))),
            Some((s(3), Probe::Kind(CommitKind::Epoch))),
            // A CONFIG, but of another seq.
            Some((s(4), Probe::Kind(CommitKind::Config))),
        ] {
            assert_eq!(
                ConfigAnchor::from_tip(Some(s(3)), Some(s(9)), p),
                ConfigAnchor::Unknown,
                "{p:?}"
            );
        }
    }

    #[test]
    fn kind_memo_reads_the_bucket_once_and_never_the_local_copy() {
        let mut memo = KindMemo::new();
        assert!(memo.is_empty());
        let mut calls = 0;
        let first = memo.resolve::<()>(s(7), || {
            calls += 1;
            Ok(Some(Probe::Kind(CommitKind::Epoch)))
        });
        let again = memo.resolve::<()>(s(7), || {
            calls += 1;
            Ok(Some(Probe::Kind(CommitKind::Full)))
        });
        assert_eq!(memo.len(), 1);
        assert_eq!(first, Ok(Some(Probe::Kind(CommitKind::Epoch))));
        assert_eq!(again, Ok(Some(Probe::Kind(CommitKind::Epoch))));
        assert_eq!(calls, 1);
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
    fn read_error_is_not_memoized_and_holds_higher_deletes() {
        let mut memo = KindMemo::new();
        let r = memo.resolve(s(5), || Err("timeout"));
        assert_eq!(r, Err("timeout"));
        assert!(memo.is_empty());
        // A 404 is not memoized either.
        assert_eq!(memo.resolve::<&str>(s(5), || Ok(None)), Ok(None));
        assert!(memo.is_empty());
        // The next call reads again and a success is memoized.
        let mut calls = 0;
        let r = memo.resolve::<&str>(s(5), || {
            calls += 1;
            Ok(Some(Probe::Kind(CommitKind::Full)))
        });
        assert_eq!(
            (r, calls, memo.len()),
            (Ok(Some(Probe::Kind(CommitKind::Full))), 1, 1)
        );
        // The caller maps the failed read to Wait(KindUnread): 6 must not go.
        use DeleteState::*;
        let unread = item(CommitVerdict::Wait(Wait::KindUnread), NotSent);
        let m = map(&[(5, unread), (6, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Hold(Wait::KindUnread));
    }

    #[test]
    fn ascending_commit_order() {
        use DeleteState::*;
        let m = map(&[(1, del(NotSent)), (2, del(NotSent)), (3, del(NotSent))]);
        assert_eq!(m.len(), 3);
        assert_eq!(next_delete(&m), Next::Queue(s(1)));
        let m = map(&[(1, del(InFlight)), (2, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::InFlight(s(1)));
        let m = map(&[(1, del(Deleted)), (2, del(NotSent)), (3, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Queue(s(2)));
        let m = map(&[(1, del(Deleted)), (2, del(Ambiguous)), (3, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Ambiguous(s(2)));
        let m = map(&[(1, del(Deleted)), (2, del(Deleted))]);
        assert_eq!(next_delete(&m), Next::Done);
        assert_eq!(next_delete(&BTreeMap::new()), Next::Done);
        let m = map(&[(1, del(NotSent)), (2, del(Deleted))]);
        assert_eq!(next_delete(&m), Next::OrderViolated(s(2)));
        // A higher commit in flight or ambiguous queues nothing below it.
        let m = map(&[(1, del(NotSent)), (2, del(InFlight))]);
        assert_eq!(next_delete(&m), Next::InFlight(s(2)));
        let m = map(&[(1, del(NotSent)), (2, del(Ambiguous))]);
        assert_eq!(next_delete(&m), Next::Ambiguous(s(2)));
    }

    #[test]
    fn kept_row_in_flight_or_ambiguous_still_stops_the_sequence() {
        use DeleteState::*;
        // A new rollback floor turned row 5 into a kept commit after its
        // DELETE was queued.
        let kept_row = |state| item(CommitVerdict::Keep(CommitKeep::RollbackFloor), state);
        let m = map(&[(3, del(NotSent)), (5, kept_row(InFlight))]);
        assert_eq!(next_delete(&m), Next::InFlight(s(5)));
        let m = map(&[(3, del(NotSent)), (5, kept_row(Ambiguous))]);
        assert_eq!(next_delete(&m), Next::Ambiguous(s(5)));
        // A kept row that was never sent, or already deleted, blocks nothing.
        let m = map(&[
            (3, del(NotSent)),
            (5, kept_row(NotSent)),
            (6, kept_row(Deleted)),
        ]);
        assert_eq!(next_delete(&m), Next::Queue(s(3)));
    }

    #[test]
    fn undecodable_commit_does_not_block_higher_deletes() {
        use DeleteState::*;
        let undecodable = item(
            CommitVerdict::Keep(CommitKeep::Control(ControlKind::Undecodable)),
            NotSent,
        );
        let m = map(&[(1, del(Deleted)), (2, undecodable), (3, del(NotSent))]);
        assert_eq!(m.len(), 3);
        assert_eq!(next_delete(&m), Next::Queue(s(3)));
        let m = map(&[(1, kept()), (2, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Queue(s(2)));
        let m = map(&[(1, del(Ambiguous)), (2, kept()), (3, del(NotSent))]);
        assert_eq!(next_delete(&m), Next::Ambiguous(s(1)));
    }

    #[test]
    fn any_waiting_commit_holds_the_whole_sequence() {
        use DeleteState::*;
        let wait = item(CommitVerdict::Wait(Wait::UnpublishedConfig), NotSent);
        let m = map(&[(1, del(NotSent)), (2, wait)]);
        assert_eq!(next_delete(&m), Next::Hold(Wait::UnpublishedConfig));
    }
}
