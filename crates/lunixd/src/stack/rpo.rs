//! The RPO age of a volume with a bucket (`status.backend.rpo_age_ms`, carry
//! 10): how long the oldest commit the authority does not hold has existed.
//!
//! The engine's own figure is the age of the newest *published* commit, which
//! reads the idle time at the first cut after a quiet hour. This one counts
//! from the `created_at` of the oldest commit above the authority tip, which
//! the commit observer tells (the commits of this attach only; a backlog from
//! before the attach is published before the volume is live), so an idle
//! volume reads 0 and a held bucket reads the time the oldest commit waited.
//! A figure that cannot be sourced is absent, never a zero that reads healthy.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use lunix_format::{CommitSeq, TimeMs};
use lunix_iface::sync::{CommitObserver, CommitPublished};

use crate::lock;

/// The most commits the track keeps. Beyond it the newest are not kept: the
/// oldest unpublished one is what the figure needs, and a figure whose commit
/// was dropped is absent rather than too small.
const TRACK_CAP: usize = 4096;

/// `created_at` of the commits told to the observer, until published.
#[derive(Debug, Default)]
pub struct RpoTrack {
    told: Mutex<BTreeMap<CommitSeq, TimeMs>>,
}

impl RpoTrack {
    /// Remembers a commit (the coordinator's thread, under its mutex: one
    /// short leaf lock, no I/O).
    fn note(&self, seq: CommitSeq, created_at: TimeMs) {
        let mut told = lock(&self.told);
        if told.len() < TRACK_CAP {
            told.insert(seq, created_at);
        }
    }

    /// `created_at` of the oldest commit above `tip` that was told; the ones at
    /// or below `tip` are forgotten.
    fn oldest_above(&self, tip: Option<CommitSeq>) -> Option<TimeMs> {
        let mut told = lock(&self.told);
        if let Some(tip) = tip {
            *told = told.split_off(&CommitSeq(tip.0.saturating_add(1)));
        }
        told.values().next().copied()
    }

    /// The figure for `status`: `local_tip` is the engine's newest durable
    /// commit and `authority_tip` the authority's newest.
    ///
    /// * nothing above the authority tip: `Some(0)`;
    /// * the oldest commit above it known: its age, saturating (a wall clock
    ///   that stepped back reads 0, never a wrapped figure);
    /// * commits above it that this track never saw (more than its cap, or a
    ///   commit from before the observer was armed): `None`.
    ///
    /// Journal writes not yet cut into a commit are `unsynced_bytes`' to say.
    pub fn age_ms(
        &self,
        local_tip: CommitSeq,
        authority_tip: Option<CommitSeq>,
        now: TimeMs,
    ) -> Option<u64> {
        let oldest = self.oldest_above(authority_tip);
        if local_tip <= authority_tip.unwrap_or(CommitSeq(0)) {
            return Some(0);
        }
        oldest.map(|t| now.0.saturating_sub(t.0))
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
        self.track.note(info.commit_seq, info.created_at);
        self.inner.committed(info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn t(ms: u64) -> TimeMs {
        TimeMs(ms)
    }

    #[test]
    fn nothing_above_the_authority_tip_is_zero_whatever_the_clock_did() {
        let r = RpoTrack::default();
        r.note(CommitSeq(3), t(1_000));
        // Published: forgotten, and an hour on the wall reads 0.
        assert_eq!(
            r.age_ms(CommitSeq(3), Some(CommitSeq(3)), t(3_601_000)),
            Some(0)
        );
        assert!(lock(&r.told).is_empty(), "the published commit is pruned");
    }

    #[test]
    fn the_oldest_unpublished_commit_sets_the_age() {
        let r = RpoTrack::default();
        r.note(CommitSeq(4), t(1_000));
        r.note(CommitSeq(5), t(9_000));
        assert_eq!(
            r.age_ms(CommitSeq(5), Some(CommitSeq(3)), t(11_000)),
            Some(10_000)
        );
        // 4 is published: 5 is the oldest left.
        assert_eq!(
            r.age_ms(CommitSeq(5), Some(CommitSeq(4)), t(11_000)),
            Some(2_000)
        );
    }

    #[test]
    fn a_wall_step_back_saturates() {
        let r = RpoTrack::default();
        r.note(CommitSeq(4), t(50_000));
        assert_eq!(
            r.age_ms(CommitSeq(4), Some(CommitSeq(3)), t(10_000)),
            Some(0)
        );
    }

    #[test]
    fn a_commit_the_track_never_saw_is_unknown_not_zero() {
        let r = RpoTrack::default();
        assert_eq!(r.age_ms(CommitSeq(4), Some(CommitSeq(3)), t(10_000)), None);
        // No authority tip at all: everything is above it.
        assert_eq!(r.age_ms(CommitSeq(2), None, t(10_000)), None);
    }

    #[test]
    fn the_track_is_bounded_and_keeps_the_oldest() {
        let r = RpoTrack::default();
        for i in 0..u64::try_from(TRACK_CAP).expect("a small cap") + 10 {
            r.note(CommitSeq(i + 1), t(i));
        }
        let told = lock(&r.told);
        assert_eq!(told.len(), TRACK_CAP);
        assert_eq!(told.keys().next(), Some(&CommitSeq(1)));
    }
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "rpo_tests.rs"]
mod stack_tests;
