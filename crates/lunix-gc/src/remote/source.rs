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

use lunix_format::{ChunkId, Hint, SegId};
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
/// segment, with the chunk id the source's footer gives for each.
#[derive(Debug, Default)]
pub struct Scratch {
    parts: BTreeMap<(u32, u32), Vec<u8>>,
    ids: BTreeMap<(u32, u32), ChunkId>,
}

impl Scratch {
    /// The stored bytes of the extent at `hint` (`OVH + clen` of them).
    pub fn get(&self, hint: &Hint) -> Option<&[u8]> {
        self.parts.get(&(hint.off, hint.clen)).map(Vec::as_slice)
    }

    /// The chunk id the footer holds at exactly `hint`.
    pub fn id_at(&self, hint: &Hint) -> Option<ChunkId> {
        self.ids.get(&(hint.off, hint.clen)).copied()
    }

    /// Bytes held.
    pub fn bytes(&self) -> usize {
        self.parts
            .values()
            .fold(0usize, |a, p| a.saturating_add(p.len()))
    }
}

const NANOS: i128 = 1_000_000_000;

/// A byte token bucket on the monotonic clock. Tokens are kept in
/// nano-bytes, so no time is lost at small rates or short polls.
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
            tokens: i128::from(rate).saturating_mul(NANOS),
            at: now,
        }
    }

    /// Follows a change of the rate (write pressure comes and goes); the
    /// tokens already earned stay.
    pub fn set_rate(&mut self, rate: u64) {
        self.rate = rate;
        self.tokens = self.tokens.min(i128::from(rate).saturating_mul(NANOS));
    }

    /// Whether a request may be made at `now`: the bucket is not in debt. A
    /// rate of zero never allows one.
    pub fn ready(&mut self, now: Duration) -> bool {
        if self.rate == 0 {
            return false;
        }
        let dt = i128::try_from(now.saturating_sub(self.at).as_nanos()).unwrap_or(i128::MAX);
        self.at = self.at.max(now);
        self.tokens = self
            .tokens
            .saturating_add(i128::from(self.rate).saturating_mul(dt))
            .min(i128::from(self.rate).saturating_mul(NANOS));
        self.tokens >= 0
    }

    /// Charges the bytes a request really fetched.
    pub fn charge(&mut self, bytes: u64) {
        self.tokens = self
            .tokens
            .saturating_sub(i128::from(bytes).saturating_mul(NANOS));
    }
}

/// Why a source is not compacted in this pass.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Skip {
    /// An extent did not authenticate or is malformed (`Corrupt`, `Auth`,
    /// `Unsupported`, or bytes of the wrong length): reported and never
    /// picked again by this process, as for a local source.
    Bad,
    /// The bucket has no such source, the fetch failed, its deadline passed
    /// or the thread of the port is gone: counted, tried again by a later
    /// pass.
    Failed,
    /// The port answered something that is not what was asked (a fault of the
    /// port, not a property of the segment): counted apart, tried again.
    Fault,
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

/// What a failed read says about its source: bytes that do not authenticate
/// or are malformed are the source's (`Bad`); everything else may work at
/// another pass, `NotFound` included, which is "skip this source", never
/// "nothing to move" (O14). A kind added later is retried, not condemned.
fn skip_for(e: &lunix_iface::Error) -> Skip {
    match e.kind() {
        ErrorKind::Corrupt | ErrorKind::Auth | ErrorKind::Unsupported => Skip::Bad,
        _ => Skip::Failed,
    }
}

enum State {
    Idle,
    /// Asked: the hints that were sent (the answer is matched to these, never
    /// to a fresh plan), the port's progress counter when it last grew and
    /// when that was (the fetch gives up when it has not grown for a read
    /// timeout).
    Asked {
        seg: SegId,
        hints: Vec<Hint>,
        progress: u64,
        progress_at: Duration,
    },
    Ready(SegId, Scratch),
}

/// The fetch of one remote source at a time: ask, wait, scratch.
pub struct Fetcher {
    reads: Arc<dyn SourceReads>,
    budget: GetBudget,
    ovh: u64,
    state: State,
    fetched: u64,
    /// Since when a full queue of the port has kept the request from being
    /// taken.
    full_since: Option<Duration>,
}

impl std::fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher")
            .field("fetched", &self.fetched)
            .finish_non_exhaustive()
    }
}

impl Drop for Fetcher {
    fn drop(&mut self) {
        // A pass that is abandoned in the middle of a fetch gives it up.
        self.reset();
    }
}

impl Fetcher {
    /// A fetcher started at `now`; `rate` is bytes per second and `ovh` the
    /// extent overhead of the volume's mode.
    pub fn new(reads: Arc<dyn SourceReads>, rate: u64, now: Duration, ovh: u64) -> Self {
        Self {
            reads,
            budget: GetBudget::new(rate, now),
            ovh,
            state: State::Idle,
            fetched: 0,
            full_since: None,
        }
    }

    /// Bytes the tier fetched for the answers taken so far.
    pub fn fetched(&self) -> u64 {
        self.fetched
    }

    /// Drops the scratch, and a fetch that is still asked: the source is done
    /// (or skipped, or the pass is abandoned).
    pub fn reset(&mut self) {
        if let State::Asked { seg, .. } = &self.state {
            self.reads.forget(*seg);
        }
        self.state = State::Idle;
        self.full_since = None;
    }

    /// The scratch of `seg`, once [`Poll::Ready`].
    pub fn scratch(&self, seg: SegId) -> Option<&Scratch> {
        match &self.state {
            State::Ready(s, scratch) if *s == seg => Some(scratch),
            State::Idle | State::Asked { .. } | State::Ready(..) => None,
        }
    }

    /// One step of the fetch of `seg`, whose live extents are `extents`.
    /// `rate` is the GET rate now; `timeout` is the tier's read timeout (a
    /// fetch is given up after one per range plus one for the footer).
    pub fn poll(
        &mut self,
        seg: SegId,
        extents: &[LiveExtent],
        now: Duration,
        rate: u64,
        timeout: Duration,
    ) -> Poll {
        if matches!(&self.state, State::Ready(s, _) if *s == seg) {
            return Poll::Ready;
        }
        let dropped = self.reads.take_dropped();
        if dropped > 0 {
            // A fetch that was given up still cost the bucket these bytes.
            self.budget.charge(dropped);
            self.fetched = self.fetched.saturating_add(dropped);
        }
        if timeout.is_zero() {
            // No wait can be bounded: refused, not asked (a read timeout of
            // 0 is a setting nobody can mean).
            tracing::warn!(
                "gc compaction: the read timeout is zero; remote sources are not fetched"
            );
            return Poll::Skipped(Skip::Failed);
        }
        self.budget.set_rate(rate);
        if !matches!(&self.state, State::Asked { seg: s, .. } if *s == seg) {
            // A fetch of another source cannot be waiting: drop it.
            self.reset();
            if !self.budget.ready(now) {
                return Poll::Wait;
            }
            let groups = plan(extents, self.ovh);
            if groups.is_empty() {
                self.state = State::Ready(seg, Scratch::default());
                return Poll::Got;
            }
            let hints: Vec<Hint> = groups
                .iter()
                .flat_map(|g| g.hints.iter().copied())
                .collect();
            let asked: Vec<Vec<Hint>> = groups.into_iter().map(|g| g.hints).collect();
            match self.reads.request(seg, asked) {
                Asked::Taken => {}
                Asked::Full => {
                    let since = *self.full_since.get_or_insert(now);
                    if now.saturating_sub(since) >= timeout {
                        tracing::warn!(seg = seg.raw(), "gc compaction: the remote read queue stayed full; the source is skipped");
                        self.full_since = None;
                        return Poll::Skipped(Skip::Failed);
                    }
                    return Poll::Wait;
                }
                Asked::Closed => {
                    tracing::warn!(
                        seg = seg.raw(),
                        "gc compaction: the remote read thread is gone; the source is skipped"
                    );
                    return Poll::Skipped(Skip::Failed);
                }
            }
            self.full_since = None;
            self.state = State::Asked {
                seg,
                hints,
                progress: self.reads.progress(),
                progress_at: now,
            };
        }
        let Some(answer) = self.reads.take(seg) else {
            let seen = self.reads.progress();
            if let State::Asked {
                progress,
                progress_at,
                ..
            } = &mut self.state
            {
                if seen != *progress {
                    *progress = seen;
                    *progress_at = now;
                } else if now.saturating_sub(*progress_at) >= timeout {
                    tracing::warn!(
                        seg = seg.raw(),
                        "gc compaction: a remote read made no progress for a read timeout; the source is skipped"
                    );
                    self.reset();
                    return Poll::Skipped(Skip::Failed);
                }
            }
            return Poll::Wait;
        };
        let State::Asked { hints, .. } = std::mem::replace(&mut self.state, State::Idle) else {
            return Poll::Skipped(Skip::Fault);
        };
        self.budget.charge(answer.fetched);
        self.fetched = self.fetched.saturating_add(answer.fetched);
        if answer.results.len() != hints.len() {
            tracing::error!(
                seg = seg.raw(),
                asked = hints.len(),
                got = answer.results.len(),
                "gc compaction: a remote read answered the wrong number of extents; the source is skipped for this pass"
            );
            return Poll::Skipped(Skip::Fault);
        }
        let mut scratch = Scratch::default();
        for (h, r) in hints.iter().zip(answer.results) {
            match r {
                Ok(bytes) => {
                    let want = self.ovh.saturating_add(u64::from(h.clen));
                    // Compared in `usize`: a length that does not fit is not
                    // the one asked for.
                    if !usize::try_from(want).is_ok_and(|w| w == bytes.len()) {
                        tracing::warn!(seg = seg.raw(), off = h.off, "gc compaction: a remote extent has the wrong length; the source is skipped");
                        return Poll::Skipped(Skip::Bad);
                    }
                    scratch.parts.insert((h.off, h.clen), bytes);
                }
                Err(e) => {
                    tracing::warn!(seg = seg.raw(), error = %e, "gc compaction: a remote extent did not read; the source is skipped");
                    return Poll::Skipped(skip_for(&e));
                }
            }
        }
        match answer.footer {
            Ok(body) => {
                for e in &body.entries {
                    scratch.ids.insert((e.off, e.clen), e.chunk_id);
                }
            }
            Err(e) => {
                tracing::warn!(seg = seg.raw(), error = %e, "gc compaction: the footer of a remote source did not read; the source is skipped");
                return Poll::Skipped(skip_for(&e));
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

    /// S4: at 500 B/s polled every millisecond, `rate x dt` is under 1 byte;
    /// the time is not thrown away and the debt is paid in the expected time.
    #[test]
    fn a_small_rate_polled_every_millisecond_still_refills() {
        let mut b = GetBudget::new(500, Duration::ZERO);
        assert!(b.ready(Duration::ZERO));
        b.charge(1500); // 500 B of burst, so 1000 B in debt: two seconds
        let first = (1..=3000u64)
            .map(Duration::from_millis)
            .find(|t| b.ready(*t))
            .expect("out of debt");
        assert_eq!(first, Duration::from_millis(2000));
    }

    #[test]
    fn the_rate_can_change_between_polls() {
        let mut b = GetBudget::new(1000, Duration::ZERO);
        b.charge(2500);
        assert!(!b.ready(Duration::from_secs(1)));
        b.set_rate(10_000);
        assert!(b.ready(Duration::from_secs(1) + Duration::from_millis(200)));
    }

    /// R-N5: a read timeout of zero bounds no wait, so nothing is asked.
    #[test]
    fn a_zero_read_timeout_asks_for_nothing() {
        use crate::remote::ports::{Asked, SourceAnswer};
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Count(AtomicU64);
        impl SourceReads for Count {
            fn request(&self, _s: SegId, _g: Vec<Vec<Hint>>) -> Asked {
                self.0.fetch_add(1, Ordering::Relaxed);
                Asked::Taken
            }
            fn take(&self, _s: SegId) -> Option<SourceAnswer> {
                None
            }
            fn forget(&self, _s: SegId) {}
            fn progress(&self) -> u64 {
                0
            }
            fn take_dropped(&self) -> u64 {
                0
            }
        }
        let port = Arc::new(Count(AtomicU64::new(0)));
        let mut f = Fetcher::new(port.clone(), 1_000_000, Duration::ZERO, OVH);
        let p = f.poll(
            seg(),
            &[ext(0, 100)],
            Duration::ZERO,
            1_000_000,
            Duration::ZERO,
        );
        assert_eq!(p, Poll::Skipped(Skip::Failed));
        assert_eq!(port.0.load(Ordering::Relaxed), 0);
    }
}
