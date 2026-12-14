//! The RPO age of a volume with a bucket (`status.backend.rpo_age_ms`, carry
//! 10): how long the oldest commit the authority does not hold has existed.
//!
//! The engine's own figure is the age of the newest *published* commit, which
//! reads the idle time at the first cut after a quiet hour. This one counts
//! from the moment the commit observer told the track of the oldest commit
//! above the authority tip (the commits of this attach only; a backlog from
//! before the attach is published before the volume is live), on the volume's
//! monotonic clock: a wall clock that steps moves nothing. An idle volume
//! reads 0 and a held bucket reads the time the oldest commit waited.
//!
//! The figure is the age of the oldest unpublished *commit*, not of the oldest
//! acknowledged write: writes acknowledged since the last cut are in no commit
//! yet, so the figure under-reports them by at most the cut interval
//! (`unsynced_bytes` counts them). A live add gives a volume no track: the
//! figure is absent until the next attach. A figure that cannot be sourced is
//! absent, never a zero that reads healthy.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::CommitSeq;
use lunix_iface::clock::Clock;
use lunix_iface::sync::{CommitObserver, CommitPublished};

use crate::lock;

/// The most commits the track keeps. Beyond it the newest are not kept: the
/// oldest unpublished one is what the figure needs, and a figure whose commit
/// was dropped is absent rather than too small.
const TRACK_CAP: usize = 4096;

/// The monotonic time the observer told each commit at, until published.
pub struct RpoTrack {
    clock: Arc<dyn Clock>,
    told: Mutex<Told>,
}

impl std::fmt::Debug for RpoTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpoTrack").finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct Told {
    commits: BTreeMap<CommitSeq, Duration>,
    /// The highest commit `note` refused at the cap: until the authority tip
    /// reaches it, a commit above the tip is unknown, and a younger one that
    /// fits later must not stand for it.
    refused: Option<CommitSeq>,
}

impl RpoTrack {
    /// An empty track on the volume's clock.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            told: Mutex::new(Told::default()),
        }
    }

    /// Remembers a commit (the coordinator's thread, under its mutex: one
    /// short leaf lock, no I/O).
    fn note(&self, seq: CommitSeq) {
        let at = self.clock.monotonic();
        let mut told = lock(&self.told);
        if told.commits.len() < TRACK_CAP {
            told.commits.insert(seq, at);
        } else {
            told.refused = told.refused.max(Some(seq));
        }
    }

    /// Forgets the commits at or below `tip` (the authority's newest), and the
    /// refusal once the tip has reached it. Also called from the driver's
    /// refresh, so a volume nobody polls does not hold a full map.
    pub(super) fn prune(&self, tip: Option<CommitSeq>) {
        let mut told = lock(&self.told);
        Self::prune_locked(&mut told, tip);
    }

    /// Commits held (tests).
    #[cfg(all(test, feature = "testsupport"))]
    pub(super) fn held(&self) -> usize {
        lock(&self.told).commits.len()
    }

    fn prune_locked(told: &mut Told, tip: Option<CommitSeq>) {
        if let Some(tip) = tip {
            told.commits = told.commits.split_off(&CommitSeq(tip.0.saturating_add(1)));
            if told.refused.is_some_and(|r| r <= tip) {
                told.refused = None;
            }
        }
    }

    /// The figure for `status`: `local_tip` is the engine's newest durable
    /// commit and `authority_tip` the authority's newest.
    ///
    /// * nothing above the authority tip: `Some(0)`;
    /// * the oldest commit above it known: its age on the monotonic clock;
    /// * a commit above it that the track refused (more than its cap): `None`;
    /// * nothing above it known (all of them from before the observer was
    ///   armed): `None`; but when a later commit was noted, it stands in for
    ///   the older unseen ones and the figure under-reports (the age of the
    ///   oldest commit the track knows, not of the oldest waiting).
    ///
    /// Journal writes not yet cut into a commit are `unsynced_bytes`' to say.
    pub fn age_ms(&self, local_tip: CommitSeq, authority_tip: Option<CommitSeq>) -> Option<u64> {
        let now = self.clock.monotonic();
        let mut told = lock(&self.told);
        Self::prune_locked(&mut told, authority_tip);
        if local_tip <= authority_tip.unwrap_or(CommitSeq(0)) {
            return Some(0);
        }
        // A commit the track refused is above the tip and older than whatever
        // fits now: the oldest one kept is not the oldest one waiting.
        if told.refused.is_some() {
            return None;
        }
        told.commits
            .values()
            .next()
            .map(|t| u64::try_from(now.saturating_sub(*t).as_millis()).unwrap_or(u64::MAX))
    }
}

/// The observer the publisher's is armed through: it tells the track first and
/// the publisher after, so a commit the publisher confirms at once is already
/// known (and pruned by the next read).
pub struct RpoObserver {
    inner: Arc<dyn CommitObserver>,
    track: Arc<RpoTrack>,
}

impl RpoObserver {
    /// Wraps `inner`.
    pub fn new(inner: Arc<dyn CommitObserver>, track: Arc<RpoTrack>) -> Self {
        Self { inner, track }
    }
}

impl std::fmt::Debug for RpoObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpoObserver").finish_non_exhaustive()
    }
}

impl CommitObserver for RpoObserver {
    fn committed(&self, info: &CommitPublished) {
        self.track.note(info.commit_seq);
        self.inner.committed(info);
    }
}

#[cfg(test)]
mod tests {
    use lunix_format::TimeMs;
    use lunix_iface::clock::ManualClock;

    use super::*;

    fn track() -> (RpoTrack, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(TimeMs(1_000_000)));
        (RpoTrack::new(Arc::clone(&clock) as Arc<dyn Clock>), clock)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn nothing_above_the_authority_tip_is_zero_whatever_the_clock_did() {
        let (r, clock) = track();
        r.note(CommitSeq(3));
        // Published: forgotten, and an hour on the clock reads 0.
        clock.advance(ms(3_600_000));
        assert_eq!(r.age_ms(CommitSeq(3), Some(CommitSeq(3))), Some(0));
        assert!(
            lock(&r.told).commits.is_empty(),
            "the published commit is pruned"
        );
    }

    #[test]
    fn the_oldest_unpublished_commit_sets_the_age() {
        let (r, clock) = track();
        r.note(CommitSeq(4));
        clock.advance(ms(8_000));
        r.note(CommitSeq(5));
        clock.advance(ms(2_000));
        assert_eq!(r.age_ms(CommitSeq(5), Some(CommitSeq(3))), Some(10_000));
        // 4 is published: 5 is the oldest left.
        assert_eq!(r.age_ms(CommitSeq(5), Some(CommitSeq(4))), Some(2_000));
    }

    /// Fable-kfix SHOULD 4: the wall clock (the commit's `created_at`, a step
    /// of the host's clock) moves nothing; only the monotonic time counts.
    #[test]
    fn a_wall_step_moves_nothing() {
        let (r, clock) = track();
        r.note(CommitSeq(4));
        clock.advance(ms(5_000));
        clock.set_wall(TimeMs(1));
        assert_eq!(r.age_ms(CommitSeq(4), Some(CommitSeq(3))), Some(5_000));
        clock.set_wall(TimeMs(u64::MAX / 2));
        assert_eq!(r.age_ms(CommitSeq(4), Some(CommitSeq(3))), Some(5_000));
    }

    #[test]
    fn a_commit_the_track_never_saw_is_unknown_not_zero() {
        let (r, _clock) = track();
        assert_eq!(r.age_ms(CommitSeq(4), Some(CommitSeq(3))), None);
        // No authority tip at all: everything is above it.
        assert_eq!(r.age_ms(CommitSeq(2), None), None);
    }

    #[test]
    fn the_track_is_bounded_and_keeps_the_oldest() {
        let (r, _clock) = track();
        for i in 0..u64::try_from(TRACK_CAP).expect("a small cap") + 10 {
            r.note(CommitSeq(i + 1));
        }
        let told = lock(&r.told);
        assert_eq!(told.commits.len(), TRACK_CAP);
        assert_eq!(told.commits.keys().next(), Some(&CommitSeq(1)));
    }

    /// Fable-kfix MUST 1: after commits were refused at the cap, a younger
    /// commit that fits must not stand for them.
    #[test]
    fn a_refused_commit_keeps_the_figure_absent_until_the_tip_passes_it() {
        let cap = u64::try_from(TRACK_CAP).expect("a small cap");
        let (r, clock) = track();
        for i in 1..=cap {
            r.note(CommitSeq(i));
        }
        // Everything held is published; ten more are refused or dropped.
        let tip = Some(CommitSeq(cap));
        for i in 1..=10 {
            r.note(CommitSeq(cap + i));
        }
        clock.advance(ms(9_000));
        assert_eq!(r.age_ms(CommitSeq(cap + 10), tip), None);
        // The status call pruned the map: a younger commit now fits.
        r.note(CommitSeq(cap + 11));
        clock.advance(ms(1_000));
        assert_eq!(
            r.age_ms(CommitSeq(cap + 11), tip),
            None,
            "the dropped commits are older than the one that fits"
        );
        // Once the authority holds the refused ones, the kept one is the oldest.
        assert_eq!(
            r.age_ms(CommitSeq(cap + 11), Some(CommitSeq(cap + 10))),
            Some(1_000)
        );
    }

    #[test]
    fn the_driver_prune_empties_a_map_nobody_polls() {
        let (r, _clock) = track();
        r.note(CommitSeq(1));
        r.note(CommitSeq(2));
        r.prune(Some(CommitSeq(2)));
        assert!(lock(&r.told).commits.is_empty());
    }
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "rpo_tests.rs"]
mod stack_tests;
