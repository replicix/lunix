//! Compaction (plan M17 rule 4): rewrite the live extents of low-live
//! segments into new segments and hand the moves to the engine.
//!
//! Order of one output segment, the relocation rule of the plan:
//!
//! 1. each live extent is read, opened with its full id (R1) in its stored
//!    form, and **re-sealed** through `ExtentCodec::seal`, which draws a fresh
//!    salt (ADR-11); the chunk id is unchanged;
//! 2. the output is sealed (`gc.compact.after_segment_seal`) and the ledger
//!    trued up from the headroom it was charged against;
//! 3. only then is the index told (`relocate`, which keeps the entry in the
//!    memtable until a durable commit names the output, D3), and each move
//!    whose old copy was current becomes a [`Moved`] record
//!    (`gc.compact.after_relocate`); the engine applies them with
//!    `MapTxn::rehint` at its next cut and names the output there.
//!
//! One output segment is open at a time (bounded scratch).

use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use lunix_format::{ChunkId, ExtentKind, Hint, SegId};
use lunix_iface::crypto::{OpenExpect, OpenOutput};
use lunix_iface::gc::{GcView, Moved};
use lunix_iface::space::SpaceKind;
use lunix_iface::store::SegmentWriter;
use lunix_iface::{ErrorKind, Result};

use crate::footers::{CacheBytes, FooterCache};
use crate::mark::{LiveExtent, Liveness};
use crate::points::{point, Points};
use crate::remote::source::{Fetcher, Poll, Skip};

/// A segment compaction may rewrite.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Candidate {
    /// The segment.
    pub seg: SegId,
    /// Its file size.
    pub size: u64,
    /// Its live bytes.
    pub live: u64,
    /// Its age in object ids: the tip's high-water mark minus its id.
    pub age: u64,
}

impl Candidate {
    /// The live fraction `u = live / size`.
    pub fn utilization(&self) -> f64 {
        if self.size == 0 {
            return 1.0;
        }
        self.live as f64 / self.size as f64
    }

    /// LFS cost-benefit, `(1 - u) · age / (1 + u)`.
    pub fn score(&self) -> f64 {
        let u = self.utilization();
        (1.0 - u) * self.age as f64 / (1.0 + u)
    }
}

/// What an output costs per live extent beyond its payload (extent header and
/// footer entry, rounded up) and per segment (footer header, trailer).
pub const OUTPUT_COST_PER_EXTENT: u64 = 128;
/// See [`OUTPUT_COST_PER_EXTENT`].
pub const OUTPUT_COST_PER_SEGMENT: u64 = 512;

/// Bytes a compaction must free at least: what the source holds beyond what
/// its output would.
pub const MIN_GAIN: u64 = 1024;

/// Whether to compact a segment of `size` bytes holding `extents` live
/// extents of `live` payload bytes: its live fraction `live / size` is below
/// `threshold`, and an output for those extents (payload, per-extent and
/// per-segment overhead) is at least [`MIN_GAIN`] smaller than the source. A
/// small segment whose dead bytes are mostly container overhead is no
/// candidate: its output would be as large, and it would be rewritten at
/// every pass on an idle volume.
pub fn worth_compacting(size: u64, live: u64, extents: u64, threshold: f64) -> bool {
    if size == 0 || live == 0 {
        return false;
    }
    let out = live
        .saturating_add(extents.saturating_mul(OUTPUT_COST_PER_EXTENT))
        .saturating_add(OUTPUT_COST_PER_SEGMENT);
    (live as f64) < threshold * size as f64 && size >= out.saturating_add(MIN_GAIN)
}

/// Sorts candidates best first: higher score, then lower id.
pub fn rank(cands: &mut [Candidate]) {
    cands.sort_by(|a, b| b.score().total_cmp(&a.score()).then(a.seg.cmp(&b.seg)));
}

/// The compaction candidates of a mark: segments with live bytes, worth
/// compacting at `threshold` ([`worth_compacting`]: the live fraction counts
/// an output's overhead), an id at or below `high_water_mark`, and not
/// excluded by the caller (condemned, unnamed output, named by the tip FULL:
/// younger than one commit interval). Segments holding a live extent that no
/// confirmed index entry names are left out: `relocate` could not move it, so
/// the segment would be picked again every pass. Ranked.
pub fn candidates(
    l: &Liveness,
    threshold: f64,
    high_water_mark: u64,
    exclude: &dyn Fn(SegId) -> bool,
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = l
        .segments
        .iter()
        .filter(|s| {
            s.seg.raw() <= high_water_mark && !exclude(s.seg) && !l.unindexed.contains(&s.seg)
        })
        .filter_map(|s| {
            let live = l.live_bytes(s.seg);
            let c = Candidate {
                seg: s.seg,
                size: s.size_bytes,
                live,
                age: high_water_mark.saturating_sub(s.seg.raw()),
            };
            let extents = l.live_in(s.seg).len() as u64;
            worth_compacting(c.size, live, extents, threshold).then_some(c)
        })
        .collect();
    rank(&mut out);
    out
}

/// Picks candidates in rank order until `budget` live bytes are taken. A
/// candidate that would take the total above `hard` is skipped (`hard` is the
/// headroom cap: a source that does not fit is left for a later pass, a
/// smaller one after it may still fit); `u64::MAX` is no cap.
pub(crate) fn pick(cands: &[Candidate], budget: u64, hard: u64) -> Vec<Candidate> {
    let mut taken = 0u64;
    let mut out = Vec::new();
    for c in cands {
        if taken >= budget {
            break;
        }
        let next = taken.saturating_add(c.live);
        if next > hard {
            continue;
        }
        taken = next;
        out.push(*c);
    }
    out
}

/// The most live bytes a compaction may start while the store has `headroom`
/// bytes below its limit, or `None` when that is less than one segment (no
/// compaction then). The output of a compaction is charged without waiting
/// (`reserve_headroom` never parks), so what it takes is not available to the
/// writers: sources compacted past the headroom push `used` over the limit,
/// and the space comes back only after two marks (the sources are condemned
/// by one and deleted by the next), longer than `full_timeout` when a mark is
/// long (B2).
///
/// `reserve` is what paced writes consume while those two marks run
/// (`ingest x 2 x last_mark`) plus one segment (`seg`, the largest segment of
/// the listing: the output's rounding and the cut's own segment), bounded by
/// the throttle's soft mark `soft` (0: band off, no bound), so that a burst's
/// ingest rate cannot stop compaction for ever.
pub(crate) fn headroom_cap(
    headroom: u64,
    seg: u64,
    ingest: u64,
    last_mark: Duration,
    soft: u64,
) -> Option<u64> {
    let window = u128::from(ingest).saturating_mul(last_mark.as_millis().saturating_mul(2)) / 1000;
    let reserve = u64::try_from(window)
        .unwrap_or(u64::MAX)
        .saturating_add(seg);
    let reserve = if soft > 0 {
        reserve.min(soft.max(seg))
    } else {
        reserve
    };
    let cap = headroom.saturating_sub(reserve);
    (cap >= seg).then_some(cap)
}

/// The sources of a compaction that are only in the bucket and how to read
/// them (design 10): the segments not on this disk, the fetch of the one
/// being processed, and whether its extents are opened with `verify_id`.
pub(crate) struct RemoteSources {
    /// Sources with no local file.
    pub(crate) segs: BTreeSet<SegId>,
    /// The ranged fetch, one source at a time.
    pub(crate) fetcher: Fetcher,
    /// Open remote extents with `verify_id` (R1).
    pub(crate) verify_id: bool,
    /// `gc_remote_get_rate`, resolved against the volume's rate at every poll.
    pub(crate) get_rate: crate::remote::config::RemoteGetRate,
}

/// A compaction in progress.
pub(crate) struct Compactor {
    queue: VecDeque<LiveExtent>,
    pub(crate) sources: Vec<Candidate>,
    /// The next source whose live extents are not queued yet.
    next_source: usize,
    /// Refill the queue to about this many extents (bounded scratch).
    queue_cap: usize,
    writer: Option<Box<dyn SegmentWriter>>,
    reserved: u64,
    pending: Vec<(ChunkId, Hint, Hint)>,
    footers: FooterCache,
    pub(crate) started: Duration,
    pub(crate) bytes_read: u64,
    /// The rate cap's window: the rate it counts under (`None` before the
    /// first check), when it began and the bytes read by then. A change of
    /// the rate (write pressure comes and goes) starts a new window, so
    /// bytes read while the rate was higher are not charged to the lower
    /// one afterwards.
    pub(crate) window: Option<(u64, Duration, u64)>,
    pub(crate) bytes_written: u64,
    raw: Vec<u8>,
    stored: Vec<u8>,
    sealed: Vec<u8>,
    /// Source segments with an extent that did not open (`Auth`, `Corrupt`,
    /// `Unsupported`): skipped, reported, and never picked again by this
    /// process.
    pub(crate) bad: Vec<SegId>,
    /// Remote sources, when the collector has a remote half.
    remote: Option<RemoteSources>,
    /// The remote source whose extents the queue holds (it is processed
    /// alone, so the scratch is at most one source segment).
    current: Option<SegId>,
    /// The last unit waited for a fetch or for the rate: the pass yields.
    waiting: bool,
    /// Remote sources skipped for this pass.
    pub(crate) skipped_remote: u64,
    /// Answers of the port that did not match the request.
    pub(crate) answer_faults: u64,
    /// Remote sources skipped for this pass, not yet reported.
    pub(crate) skipped: Vec<SegId>,
    /// Every source skipped for this pass (reported or not).
    skipped_all: BTreeSet<SegId>,
}

impl std::fmt::Debug for Compactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compactor")
            .field("queue", &self.queue.len())
            .field("sources", &self.sources.len())
            .field("open", &self.writer.as_ref().map(|w| w.id()))
            .finish_non_exhaustive()
    }
}

impl Compactor {
    /// A compaction of `sources`. Their live extents are queued a group of
    /// sources at a time (about `queue_cap` extents, plus at most one
    /// segment's), each group ordered by chunk number (LBA locality, map
    /// order). `footer_cache` must hold the footers of all sources of one
    /// group (the queue interleaves their extents).
    pub(crate) fn new(
        sources: Vec<Candidate>,
        started: Duration,
        queue_cap: usize,
        footer_cache: CacheBytes,
    ) -> Self {
        Self {
            queue: VecDeque::new(),
            sources,
            next_source: 0,
            queue_cap: queue_cap.max(1),
            writer: None,
            reserved: 0,
            pending: Vec::new(),
            footers: FooterCache::new(footer_cache),
            started,
            bytes_read: 0,
            window: None,
            bytes_written: 0,
            raw: Vec::new(),
            stored: Vec::new(),
            sealed: Vec::new(),
            bad: Vec::new(),
            remote: None,
            current: None,
            waiting: false,
            skipped_remote: 0,
            answer_faults: 0,
            skipped: Vec::new(),
            skipped_all: BTreeSet::new(),
        }
    }

    /// Reads the sources in `remote.segs` from the bucket, one at a time,
    /// instead of through `read_extent`.
    pub(crate) fn with_remote(mut self, remote: RemoteSources) -> Self {
        self.remote = Some(remote);
        self
    }

    /// The last unit made no progress because a fetch (or the rate of the
    /// fetches) is pending.
    pub(crate) fn waiting(&self) -> bool {
        self.waiting
    }

    /// Bytes asked for from the bucket so far.
    pub(crate) fn fetched(&self) -> u64 {
        self.remote.as_ref().map_or(0, |r| r.fetcher.fetched())
    }

    /// The sources this compaction finished: not skipped for the pass and
    /// not bad (S3). Only these are recorded as compacted.
    pub(crate) fn finished(&self) -> Vec<Candidate> {
        self.sources
            .iter()
            .filter(|c| !self.bad.contains(&c.seg) && !self.skipped_all.contains(&c.seg))
            .copied()
            .collect()
    }

    pub(crate) fn is_done(&self) -> bool {
        self.queue.is_empty() && self.writer.is_none() && self.next_source >= self.sources.len()
    }

    fn refill(&mut self, l: &Liveness) {
        // The queue ran dry: the scratch of the last remote source is done.
        self.current = None;
        if let Some(r) = &mut self.remote {
            r.fetcher.reset();
        }
        while self.queue.len() < self.queue_cap {
            let Some(c) = self.sources.get(self.next_source) else {
                break;
            };
            if self
                .remote
                .as_ref()
                .is_some_and(|r| r.segs.contains(&c.seg))
            {
                // A remote source is processed alone.
                if !self.queue.is_empty() {
                    break;
                }
                self.current = Some(c.seg);
                self.queue.extend(l.live_in(c.seg).iter().copied());
                self.next_source += 1;
                break;
            }
            self.queue.extend(l.live_in(c.seg).iter().copied());
            self.next_source += 1;
        }
        self.queue
            .make_contiguous()
            .sort_unstable_by_key(|e| (e.ci, e.hint.seg, e.hint.off));
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.queue.capacity() * std::mem::size_of::<LiveExtent>()
            + self.pending.capacity() * std::mem::size_of::<(ChunkId, Hint, Hint)>()
            + self.footers.heap_bytes()
            + self.raw.capacity()
            + self.stored.capacity()
            + self.sealed.capacity()
    }

    /// Abandons the open output (its file is removed by the store or the
    /// open-time sweep) and returns the headroom charged for it.
    pub(crate) fn abandon(&mut self, view: &GcView<'_>) {
        if self.writer.take().is_some() && self.reserved > 0 {
            view.space.release(SpaceKind::Segments, self.reserved);
        }
        self.reserved = 0;
        self.pending.clear();
        self.queue.clear();
        self.next_source = self.sources.len();
        self.current = None;
        if let Some(r) = &mut self.remote {
            r.fetcher.reset();
        }
    }

    /// Copies one extent, or seals the output when it is full or the queue is
    /// empty. A seal adds the output to `outputs` (unnamed outputs, never
    /// condemned) and the moves to `outbox` one by one, so an error part-way
    /// loses none. Returns the output's id and size when one was sealed.
    pub(crate) fn unit(
        &mut self,
        view: &GcView<'_>,
        l: &Liveness,
        points: &Points,
        outbox: &mut Vec<Moved>,
        outputs: &mut BTreeSet<SegId>,
    ) -> Result<Option<(SegId, u64)>> {
        self.waiting = false;
        let drained = self.queue.is_empty() && self.next_source >= self.sources.len();
        let full = self.writer.as_ref().is_some_and(|w| w.is_full());
        if full || (drained && self.writer.is_some()) {
            return self.seal(view, points, outbox, outputs).map(Some);
        }
        if self.queue.is_empty() {
            self.refill(l);
            return Ok(None);
        }
        if let Some(seg) = self.current {
            match self.fetch(view, l, seg) {
                Poll::Wait => {
                    self.waiting = true;
                    return Ok(None);
                }
                Poll::Skipped(why) => {
                    // Nothing of this source was copied: drop its extents.
                    match why {
                        Skip::Bad => self.bad.push(seg),
                        Skip::Failed => self.skip(seg),
                        Skip::Fault => {
                            self.answer_faults += 1;
                            self.skip(seg);
                        }
                    }
                    self.queue.clear();
                    return Ok(None);
                }
                Poll::Got => {
                    // The bytes are in the scratch; nothing is written yet.
                    point!(points, "compact.fetch.after_get");
                }
                Poll::Ready => {}
            }
        }
        let Some(ext) = self.queue.pop_front() else {
            return Ok(None);
        };
        if self.bad.contains(&ext.hint.seg) {
            return Ok(None);
        }
        self.copy(view, ext.hint)?;
        Ok(None)
    }

    fn skip(&mut self, seg: SegId) {
        self.skipped_remote += 1;
        if self.skipped_all.insert(seg) {
            self.skipped.push(seg);
        }
    }

    /// One step of the fetch of the remote source `seg`.
    fn fetch(&mut self, view: &GcView<'_>, l: &Liveness, seg: SegId) -> Poll {
        match &mut self.remote {
            Some(r) => r.fetcher.poll(
                seg,
                l.live_in(seg),
                view.clock.monotonic(),
                r.get_rate.resolve(view.params.rate_bytes_per_s),
                view.params.read_timeout,
            ),
            // `current` is set only with remote sources.
            None => Poll::Skipped(Skip::Failed),
        }
    }

    fn copy(&mut self, view: &GcView<'_>, old: Hint) -> Result<()> {
        let from_bucket = self.current == Some(old.seg);
        // A remote source's footer came with its extents, read off the
        // coordinator thread (S2); a sidecar miss never reads inline here.
        let id = if from_bucket {
            self.remote
                .as_ref()
                .and_then(|r| r.fetcher.scratch(old.seg))
                .and_then(|s| s.id_at(&old))
        } else {
            self.footers
                .get(view.segments, old.seg)?
                .and_then(|f| f.id_at(&old))
        };
        let Some(id) = id else {
            // Gone since the mark (or never there): nothing to move.
            return Ok(());
        };
        // Only the index's current copy is moved: anything else could not be
        // relocated, and the copy would be an orphan.
        if view.index.get(&id)?.is_none_or(|c| c.hint != old) {
            return Ok(());
        }
        self.raw.clear();
        if from_bucket {
            // The fetched bytes: a remote source is never read extent by
            // extent.
            let Some(bytes) = self
                .remote
                .as_ref()
                .and_then(|r| r.fetcher.scratch(old.seg))
                .and_then(|s| s.get(&old))
            else {
                return Err(lunix_iface::Error::invalid(
                    "a remote source's scratch lacks a live extent",
                ));
            };
            self.raw.extend_from_slice(bytes);
        } else {
            match view.segments.read_extent(&old, &mut self.raw) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        self.bytes_read += self.raw.len() as u64;
        self.stored.clear();
        let opened = view.extents.open(
            ExtentKind::Data,
            &self.raw,
            &OpenExpect {
                chunk_size: view.params.chunk_size,
                chunk_id: Some(&id),
                id_prefix: None,
                // Remote bytes are verified as a scan verifies them (R1).
                verify_id: from_bucket && self.remote.as_ref().is_some_and(|r| r.verify_id),
                output: OpenOutput::Stored,
            },
            &mut self.stored,
        );
        let meta = match opened {
            Ok(m) => m,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::Auth | ErrorKind::Corrupt | ErrorKind::Unsupported
                ) =>
            {
                tracing::warn!(error = %e, seg = ?old.seg, off = old.off, "gc compaction: an extent does not open; its segment is skipped");
                self.bad.push(old.seg);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        self.sealed.clear();
        view.extents.seal(
            ExtentKind::Data,
            &id,
            &meta.desc,
            &self.stored,
            &mut self.sealed,
        )?;
        let len = self.sealed.len() as u64;
        view.space.reserve_headroom(SpaceKind::Segments, len)?;
        self.reserved += len;
        let writer = match &mut self.writer {
            Some(w) => w,
            None => self.writer.insert(view.segments.open_segment()?),
        };
        let new = writer.append_extent(&id, meta.desc.dict_id, &self.sealed)?;
        self.pending.push((id, old, new));
        Ok(())
    }

    fn seal(
        &mut self,
        view: &GcView<'_>,
        points: &Points,
        outbox: &mut Vec<Moved>,
        outputs: &mut BTreeSet<SegId>,
    ) -> Result<(SegId, u64)> {
        let Some(writer) = self.writer.take() else {
            return Err(lunix_iface::Error::invalid("no compaction output is open"));
        };
        let reserved = std::mem::take(&mut self.reserved);
        let id = writer.id();
        let sealed = match writer.seal(None) {
            Ok(s) => s,
            Err(e) => {
                // The seal may have happened (an error after the rename): the
                // file is then an orphan with no relocation, charged at its
                // size; otherwise nothing exists and the headroom goes back.
                self.pending.clear();
                let size = view.segments.size(id).ok().flatten();
                match size {
                    Some(n) => {
                        if view
                            .space
                            .transfer(SpaceKind::Segments, SpaceKind::Segments, reserved, n)
                            .is_err()
                        {
                            tracing::warn!(
                                "gc compaction: ledger true-up of a failed seal refused"
                            );
                        }
                    }
                    None => view.space.release(SpaceKind::Segments, reserved),
                }
                return Err(e);
            }
        };
        outputs.insert(sealed.seg);
        point!(points, "gc.compact.after_segment_seal");
        if let Err(e) = view.space.transfer(
            SpaceKind::Segments,
            SpaceKind::Segments,
            reserved,
            sealed.size_bytes,
        ) {
            tracing::warn!(error = %e, "gc compaction: ledger true-up of an output refused");
        }
        self.bytes_written += sealed.size_bytes;
        let mut any = false;
        for (id, old, new) in std::mem::take(&mut self.pending) {
            match view.index.relocate(&id, &old, &new) {
                Ok(true) => {
                    outbox.push(Moved { id, old, new });
                    any = true;
                }
                Ok(false) => {}
                Err(e) => {
                    if !any {
                        outputs.remove(&sealed.seg);
                    }
                    return Err(e);
                }
            }
        }
        if !any {
            // No index entry and no map entry will point into it: no cut will
            // name it, so it is an ordinary orphan, not a pending output.
            outputs.remove(&sealed.seg);
        }
        point!(points, "gc.compact.after_relocate");
        Ok((sealed.seg, sealed.size_bytes))
    }
}

/// Segments named by the tip FULL: younger than one commit interval.
pub(crate) fn tip_segments(view: &GcView<'_>) -> BTreeSet<SegId> {
    view.retained
        .iter()
        .filter_map(|c| match c {
            lunix_format::commit::Commit::Full(f) if f.common.commit_seq == view.tip.commit_seq => {
                Some(f.new_segments.iter().copied())
            }
            _ => None,
        })
        .flatten()
        .collect()
}

/// The compaction rate cap: bytes read in the current window may not run
/// ahead of `rate` by more than one step's worth (`step_max`). The window
/// is `(rate, start, bytes read at its start)`; the first check opens it at
/// the run's `started`, and a different `rate` (write pressure came or went)
/// opens a new one now, so bytes read while the rate was higher are not
/// charged to a lower one. Returns the window and whether the run is over
/// its cap.
pub(crate) fn rate_cap(
    window: Option<(u64, Duration, u64)>,
    rate: u64,
    now: Duration,
    started: Duration,
    bytes_read: u64,
    step_max: u64,
) -> ((u64, Duration, u64), bool) {
    let w = match window {
        Some(w) if w.0 == rate => w,
        Some(_) => (rate, now, bytes_read),
        None => (rate, started, 0),
    };
    let elapsed_ms = now.saturating_sub(w.1).as_millis();
    let allowed = u128::from(rate)
        .saturating_mul(elapsed_ms)
        .checked_div(1000)
        .unwrap_or(0)
        .saturating_add(u128::from(step_max));
    (w, u128::from(bytes_read.saturating_sub(w.2)) >= allowed)
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn the_cap_counts_from_the_start_at_a_steady_rate() {
        let (w, over) = rate_cap(None, 1000, S, Duration::ZERO, 0, 100);
        assert!(!over);
        // 1 s at 1000 B/s plus a step of 100: 1100 allowed.
        assert!(!rate_cap(Some(w), 1000, S, Duration::ZERO, 1099, 100).1);
        assert!(rate_cap(Some(w), 1000, S, Duration::ZERO, 1100, 100).1);
        assert_eq!(w.1, Duration::ZERO, "the first window starts with the run");
    }

    #[test]
    fn bytes_read_at_a_higher_rate_are_not_charged_to_a_lower_one() {
        // Urgent pressure: an uncapped rate, a long read-ahead.
        let (w, over) = rate_cap(None, u64::MAX, S, Duration::ZERO, 50_000, 100);
        assert!(!over);
        // Pressure ends at 2 s: the rate is 1000 B/s again. The old
        // accounting would see 50 000 read against 2 100 allowed and sit at
        // the cap for 48 s; the new window starts at the change.
        let (w2, over) = rate_cap(Some(w), 1000, 2 * S, Duration::ZERO, 50_000, 100);
        assert!(!over, "the run stalled after the pressure ended");
        assert_eq!(w2, (1000, 2 * S, 50_000));
        // And the new rate holds from there.
        assert!(rate_cap(Some(w2), 1000, 3 * S, Duration::ZERO, 51_100, 100).1);
        assert!(!rate_cap(Some(w2), 1000, 3 * S, Duration::ZERO, 51_099, 100).1);
    }
}

#[cfg(test)]
mod remote_tests {
    use std::sync::Arc;

    use super::*;
    use crate::remote::ports::{Asked, SourceReads};
    use lunix_format::ObjId;

    struct Nop;
    impl SourceReads for Nop {
        fn request(&self, _seg: SegId, _groups: Vec<Vec<Hint>>) -> Asked {
            Asked::Taken
        }
        fn take(&self, _seg: SegId) -> Option<crate::remote::ports::SourceAnswer> {
            None
        }
        fn forget(&self, _seg: SegId) {}
        fn progress(&self) -> u64 {
            0
        }
        fn take_dropped(&self) -> u64 {
            0
        }
    }

    fn id(n: u64) -> SegId {
        ObjId::new(1, n).expect("id")
    }

    fn live(l: &mut Liveness, seg: SegId, n: u32) {
        l.live.insert(
            seg,
            (0..n)
                .map(|i| LiveExtent {
                    hint: Hint {
                        seg,
                        off: i * 100,
                        clen: 10,
                    },
                    ci: u64::from(i),
                })
                .collect(),
        );
    }

    /// Design 10: a remote source's extents are queued alone, so the scratch
    /// holds one source; the local sources around it keep their groups.
    #[test]
    fn a_remote_source_is_queued_alone() {
        let (a, r, b) = (id(1), id(2), id(3));
        let mut l = Liveness::default();
        live(&mut l, a, 2);
        live(&mut l, r, 3);
        live(&mut l, b, 1);
        let cand = |seg| Candidate {
            seg,
            size: 1000,
            live: 100,
            age: 1,
        };
        let remote = RemoteSources {
            segs: BTreeSet::from([r]),
            fetcher: Fetcher::new(Arc::new(Nop), 1, Duration::ZERO, 56),
            verify_id: true,
            get_rate: crate::remote::config::RemoteGetRate::SameAsGc,
        };
        let mut c = Compactor::new(
            vec![cand(a), cand(r), cand(b)],
            Duration::ZERO,
            1 << 16,
            CacheBytes::new(1 << 20),
        )
        .with_remote(remote);
        let segs =
            |c: &Compactor| -> BTreeSet<SegId> { c.queue.iter().map(|e| e.hint.seg).collect() };
        c.refill(&l);
        assert_eq!(segs(&c), BTreeSet::from([a]), "the group stops before it");
        assert_eq!(c.current, None);
        c.queue.clear();
        c.refill(&l);
        assert_eq!(segs(&c), BTreeSet::from([r]), "alone");
        assert_eq!(c.current, Some(r));
        c.queue.clear();
        c.refill(&l);
        assert_eq!(segs(&c), BTreeSet::from([b]));
        assert_eq!(c.current, None, "the scratch is dropped");
    }
}
