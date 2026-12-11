//! Compaction from a source that is only in the bucket (design 10, O14).
//!
//! The copy path of compaction reads one extent at a time. Against a source
//! that has been evicted that would be one ranged GET per extent, so the
//! compactor takes such a source's live extents, merges the neighbours into a
//! few ranges ([`plan`]) and asks for them through
//! [`SourceReads`](super::ports::SourceReads) (`TieredSegments::read_extents_gc`:
//! class `Gc`, never hedged, never persisted). The bytes land in a scratch
//! ([`Scratch`]) of at most one source segment, and the copy reads from it.
//! Remote sources are fetched one at a time, so that bound holds.
//!
//! The pieces here are pure or hold their own state; [`Fetcher`] is the one
//! that talks to the port, and it never waits: it asks, and answers
//! [`Poll::Wait`] until the thread of the port has the bytes (RC10: no bucket
//! request runs under the coordinator mutex).
//!
//! The rate is a token bucket of **bytes fetched** (`gc_remote_get_rate`,
//! default the volume's `gc_rate`): a request is made while the bucket is not
//! in debt and is charged its whole span, so over any window `T` at most
//! `rate x T`, one second of burst and one source's ranges are fetched.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use lunix_format::{Hint, SegId};
use lunix_iface::ErrorKind;

use super::ports::{Asked, SourceReads};
use crate::mark::LiveExtent;

/// The crash point of the fetch, reached only by a compaction of a source that
/// is only in the bucket (a separate list: a collector with local sources
/// never reaches it). Right after the ranged GETs came back the bytes are in
/// the scratch and nothing is written (design 12).
pub const CRASH_POINTS: &[&str] = &["compact.fetch.after_get"];

/// Wanted extents closer than this merge into one range: the gap rule of the
/// tier's own planner (`lunix-cache` `tier/plan.rs`, `GAP`).
pub const MERGE_GAP: u64 = 1 << 20;

/// A merged range spans at most this much, as in the tier's planner
/// (`MERGE_MAX`); a single extent above it is a group of its own.
pub const MERGE_MAX: u64 = 8 << 20;

/// One merged range: neighbouring live extents of one source.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Group {
    /// The extents, ascending by offset.
    pub hints: Vec<Hint>,
    /// First byte to last byte of the range, gaps included.
    pub span: u64,
    /// Stored bytes of the extents themselves (`OVH + clen` each).
    pub live: u64,
}

/// Cuts the live extents of one source into merged ranges.
///
/// A neighbour joins a group when the gap before it is under [`MERGE_GAP`],
/// when the group's gaps together stay under [`MERGE_GAP`] too (so a group
/// fetches at most its live bytes plus 1 MiB) and when the span stays within
/// [`MERGE_MAX`]. Overlapping extents never merge: the plan stays well formed
/// for any input and the tier reads them apart.
///
/// `ovh` is the extent overhead of the volume's mode.
pub fn plan(extents: &[LiveExtent], ovh: u64) -> Vec<Group> {
    let mut hints: Vec<Hint> = extents.iter().map(|e| e.hint).collect();
    hints.sort_unstable_by_key(|h| (h.off, h.clen));
    hints.dedup();
    let mut groups: Vec<Group> = Vec::new();
    // The open group: its first offset, the end of its last extent, the gap
    // bytes it holds so far.
    let mut open: Option<(Group, u64, u64, u64)> = None;
    for h in hints {
        let start = u64::from(h.off);
        let len = ovh.saturating_add(u64::from(h.clen));
        let end = start.saturating_add(len);
        open = match open.take() {
            Some((mut g, first, last, gaps)) => {
                let joins = start >= last && {
                    let gap = start - last;
                    gap < MERGE_GAP
                        && gaps.saturating_add(gap) < MERGE_GAP
                        && end.saturating_sub(first) <= MERGE_MAX
                };
                if joins {
                    let gaps = gaps.saturating_add(start - last);
                    g.hints.push(h);
                    g.live = g.live.saturating_add(len);
                    g.span = end.saturating_sub(first);
                    Some((g, first, end, gaps))
                } else {
                    groups.push(g);
                    Some((
                        Group {
                            hints: vec![h],
                            span: len,
                            live: len,
                        },
                        start,
                        end,
                        0,
                    ))
                }
            }
            None => Some((
                Group {
                    hints: vec![h],
                    span: len,
                    live: len,
                },
                start,
                end,
                0,
            )),
        };
    }
    groups.extend(open.map(|(g, ..)| g));
    groups
}

/// The bytes of one source's live extents, as fetched: at most one source
/// segment.
#[derive(Debug, Default)]
pub struct Scratch {
    parts: BTreeMap<u32, Vec<u8>>,
}

impl Scratch {
    /// The stored bytes of the extent at `hint` (`OVH + clen` of them).
    pub fn get(&self, hint: &Hint) -> Option<&[u8]> {
        self.parts.get(&hint.off).map(Vec::as_slice)
    }

    /// Bytes held.
    pub fn bytes(&self) -> u64 {
        self.parts
            .values()
            .fold(0u64, |a, p| a.saturating_add(len64(p.len())))
    }
}

fn len64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// A byte token bucket on the monotonic clock.
#[derive(Debug)]
pub struct GetBudget {
    rate: u64,
    tokens: i128,
    at: Duration,
}

impl GetBudget {
    /// A bucket of `rate` bytes per second, full (one second of burst) at
    /// `now`.
    pub fn new(rate: u64, now: Duration) -> Self {
        Self {
            rate,
            tokens: i128::from(rate),
            at: now,
        }
    }

    /// Whether a request may be made at `now`: the bucket is not in debt. A
    /// rate of zero never allows one.
    pub fn ready(&mut self, now: Duration) -> bool {
        if self.rate == 0 {
            return false;
        }
        let dt = now.saturating_sub(self.at).as_millis();
        if dt > 0 {
            let add = i128::try_from(u128::from(self.rate).saturating_mul(dt) / 1000)
                .unwrap_or(i128::MAX);
            self.tokens = self.tokens.saturating_add(add).min(i128::from(self.rate));
            self.at = now;
        }
        self.tokens >= 0
    }

    /// Charges the bytes of a request that was made.
    pub fn charge(&mut self, bytes: u64) {
        self.tokens = self.tokens.saturating_sub(i128::from(bytes));
    }
}

/// Why a source is not compacted in this pass.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Skip {
    /// An extent did not authenticate or is malformed (`Corrupt`, `Auth`,
    /// `Unsupported`, or bytes of the wrong length): reported and never
    /// picked again by this process, as for a local source.
    Bad,
    /// The bucket has no such source, the fetch failed or the thread of the
    /// port is gone: counted, tried again by a later pass.
    Failed,
}

/// What the fetch of the current source says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Poll {
    /// Not yet (the rate, a full queue or the bytes are on their way): the
    /// pass yields.
    Wait,
    /// The bytes arrived with this very call: nothing is written yet.
    Got,
    /// The scratch holds the source.
    Ready,
    /// The source is skipped for this pass.
    Skipped(Skip),
}

enum State {
    Idle,
    Asked(SegId),
    Ready(SegId, Scratch),
}

/// The fetch of one remote source at a time: ask, wait, scratch.
pub struct Fetcher {
    reads: Arc<dyn SourceReads>,
    budget: GetBudget,
    ovh: u64,
    state: State,
    fetched: u64,
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher")
            .field("fetched", &self.fetched)
            .finish_non_exhaustive()
    }
}

impl Fetcher {
    /// A fetcher at `rate` bytes per second, started at `now`; `ovh` is the
    /// extent overhead of the volume's mode.
    pub fn new(reads: Arc<dyn SourceReads>, rate: u64, now: Duration, ovh: u64) -> Self {
        Self {
            reads,
            budget: GetBudget::new(rate, now),
            ovh,
            state: State::Idle,
            fetched: 0,
        }
    }

    /// Bytes asked for so far (spans of the merged ranges).
    pub fn fetched(&self) -> u64 {
        self.fetched
    }

    /// Drops the scratch: the source is done (or skipped).
    pub fn reset(&mut self) {
        self.state = State::Idle;
    }

    /// The scratch of `seg`, once [`Poll::Ready`].
    pub fn scratch(&self, seg: SegId) -> Option<&Scratch> {
        match &self.state {
            State::Ready(s, scratch) if *s == seg => Some(scratch),
            State::Idle | State::Asked(_) | State::Ready(..) => None,
        }
    }

    /// One step of the fetch of `seg`, whose live extents are `extents`.
    pub fn poll(&mut self, seg: SegId, extents: &[LiveExtent], now: Duration) -> Poll {
        match &self.state {
            State::Ready(s, _) if *s == seg => return Poll::Ready,
            State::Idle | State::Asked(_) | State::Ready(..) => {}
        }
        if !matches!(&self.state, State::Asked(s) if *s == seg) {
            if !self.budget.ready(now) {
                return Poll::Wait;
            }
            let groups = plan(extents, self.ovh);
            if groups.is_empty() {
                // Nothing live to fetch: an empty scratch.
                self.state = State::Ready(seg, Scratch::default());
                return Poll::Got;
            }
            let span = groups.iter().fold(0u64, |a, g| a.saturating_add(g.span));
            let hints: Vec<Vec<Hint>> = groups.into_iter().map(|g| g.hints).collect();
            match self.reads.request(seg, hints) {
                Asked::Taken => {}
                Asked::Full => return Poll::Wait,
                Asked::Closed => {
                    tracing::warn!(
                        seg = seg.raw(),
                        "gc compaction: the remote read thread is gone; the source is skipped"
                    );
                    return Poll::Skipped(Skip::Failed);
                }
            }
            self.budget.charge(span);
            self.fetched = self.fetched.saturating_add(span);
            self.state = State::Asked(seg);
        }
        let Some(results) = self.reads.take(seg) else {
            return Poll::Wait;
        };
        self.state = State::Idle;
        let wanted: Vec<Hint> = plan(extents, self.ovh)
            .into_iter()
            .flat_map(|g| g.hints)
            .collect();
        if results.len() != wanted.len() {
            tracing::warn!(
                seg = seg.raw(),
                asked = wanted.len(),
                got = results.len(),
                "gc compaction: a remote read answered the wrong number of extents; the source is skipped"
            );
            return Poll::Skipped(Skip::Bad);
        }
        let mut scratch = Scratch::default();
        for (h, r) in wanted.iter().zip(results) {
            match r {
                Ok(bytes) => {
                    let want = self.ovh.saturating_add(u64::from(h.clen));
                    if len64(bytes.len()) != want {
                        tracing::warn!(seg = seg.raw(), off = h.off, "gc compaction: a remote extent has the wrong length; the source is skipped");
                        return Poll::Skipped(Skip::Bad);
                    }
                    scratch.parts.insert(h.off, bytes);
                }
                Err(e) => {
                    return match e.kind() {
                        ErrorKind::Corrupt | ErrorKind::Auth | ErrorKind::Unsupported => {
                            tracing::warn!(seg = seg.raw(), error = %e, "gc compaction: a remote extent did not verify; the source is skipped");
                            Poll::Skipped(Skip::Bad)
                        }
                        // NotFound is "skip this source", never "nothing to
                        // move" (O14).
                        _ => {
                            tracing::warn!(seg = seg.raw(), error = %e, "gc compaction: a remote source did not read; skipped for this pass");
                            Poll::Skipped(Skip::Failed)
                        }
                    };
                }
            }
        }
        self.state = State::Ready(seg, scratch);
        Poll::Got
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunix_format::ObjId;

    fn seg() -> SegId {
        ObjId::new(1, 1).expect("id")
    }

    fn ext(off: u32, clen: u32) -> LiveExtent {
        LiveExtent {
            hint: Hint {
                seg: seg(),
                off,
                clen,
            },
            ci: 0,
        }
    }

    const OVH: u64 = 56;

    #[test]
    fn neighbours_under_the_gap_merge_and_far_ones_do_not() {
        let k = 16 << 10;
        // Extents 0, 1 and 5 are close; extent 200 is 3 MiB away.
        let at = |i: u32| i * (k + 56);
        let g = plan(
            &[ext(at(0), k), ext(at(1), k), ext(at(5), k), ext(at(200), k)],
            OVH,
        );
        assert_eq!(g.len(), 2, "{g:?}");
        assert_eq!(g[0].hints.len(), 3);
        assert_eq!(g[1].hints.len(), 1);
        assert!(g[0].span > g[0].live, "the gap is fetched");
    }

    #[test]
    fn a_group_fetches_at_most_its_live_bytes_plus_one_mib() {
        // Each gap is just under the merge gap: pairwise they merge, but the
        // gaps of one group stay under 1 MiB together.
        let k = 4096u32;
        let step = u32::try_from(MERGE_GAP).expect("fits") - 1 + k + 56;
        let extents: Vec<LiveExtent> = (0..6).map(|i| ext(i * step, k)).collect();
        let groups = plan(&extents, OVH);
        assert!(groups.len() >= 2, "the gaps add up: {groups:?}");
        for g in &groups {
            assert!(g.span <= g.live + MERGE_GAP, "{g:?}");
        }
        let total: usize = groups.iter().map(|g| g.hints.len()).sum();
        assert_eq!(total, 6, "every extent is in one group");
    }

    #[test]
    fn a_group_is_cut_at_the_merge_max() {
        let k = 1u32 << 20;
        let extents: Vec<LiveExtent> = (0..12).map(|i| ext(i * (k + 56), k)).collect();
        for g in plan(&extents, OVH) {
            assert!(g.span <= MERGE_MAX, "{g:?}");
        }
    }

    #[test]
    fn overlaps_and_duplicates_are_never_merged_into_one_wrong_range() {
        let g = plan(&[ext(0, 1000), ext(0, 1000), ext(500, 1000)], OVH);
        assert_eq!(g.len(), 2, "the overlapping extent is a group of its own");
        assert!(plan(&[], OVH).is_empty());
    }

    #[test]
    fn the_bucket_allows_a_request_only_out_of_debt() {
        let s = Duration::from_secs(1);
        let mut b = GetBudget::new(1000, Duration::ZERO);
        assert!(b.ready(Duration::ZERO), "full at the start");
        b.charge(3500);
        assert!(!b.ready(Duration::ZERO));
        assert!(!b.ready(s), "1000 B refilled, 1500 B in debt");
        assert!(!b.ready(2 * s), "500 B in debt");
        assert!(b.ready(3 * s), "out of debt after three seconds");
        let mut zero = GetBudget::new(0, Duration::ZERO);
        assert!(!zero.ready(10 * s), "a rate of 0 allows nothing");
    }

    #[test]
    fn the_burst_is_one_second_whatever_the_idle_time() {
        let mut b = GetBudget::new(1000, Duration::ZERO);
        assert!(b.ready(Duration::from_secs(3600)));
        b.charge(1000 + 10);
        assert!(!b.ready(Duration::from_secs(3600)), "no hoarding");
    }
}
