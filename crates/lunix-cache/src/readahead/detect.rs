//! The stream detector: pure state, no I/O, no clock.
//!
//! The detector sees the chunk numbers the guest reads, in order, and keeps up
//! to [`MAX_STREAMS`] streams. It answers two questions: which chunks to fetch
//! ahead of the guest ([`Detector::next_issue`]) and what became of the chunks
//! that were fetched ahead ([`Delta`]: used, wasted, cancelled).
//!
//! # Rules (plan 02, M11)
//!
//! * An access at chunk `c` **extends** a stream whose last chunk is within
//!   [`NEAR`] chunks below `c` (`c - last <= NEAR`); so does an access inside
//!   the region a sequential stream has already asked for. The same chunk
//!   again (a guest read of 4 KiB pieces) refreshes the stream and is not a
//!   hit. Any other access is a **seek**: it starts a new stream, and the
//!   stream touched just before it loses its **unissued** prefetch (what was
//!   asked for but not yet handed to the backend). Prefetch already issued
//!   is never recalled.
//! * A stream is **sequential** after [`SEQUENTIAL_AFTER`] consecutive hits (the
//!   fourth chunk of a run: the first access starts the stream and is not a
//!   hit).
//! * A sequential stream's **window** starts at [`WINDOW_START`] chunks and
//!   doubles on every hit on data that was asked for ahead, up to
//!   [`WINDOW_MAX`]. The stream is topped up to `window` chunks beyond the
//!   guest once fewer than half a window are still ahead (the async trigger
//!   of Linux's readahead), so a request is a run of half a window or more
//!   and the planner can merge its neighbours into one ranged GET.
//! * The table holds [`MAX_STREAMS`] streams; a ninth evicts the least
//!   recently touched one, whose unissued prefetch is cancelled and whose
//!   issued-but-unread chunks count as wasted.
//!
//! # Accounting
//!
//! A chunk is counted `issued` when it was actually fetched ([`Detector::settled`]:
//! chunks already local or cached, holes and failures are not), `used` when the
//! guest then read it (also when the guest read it while the fetch was still
//! on its way, because the read joined the fetch), and `wasted` when it was
//! skipped over, its stream ended, or it arrived for a stream that is gone.
//!
//! # The heat map hook (phase 4, DESIGN 10.4)
//!
//! The warm-start prefetcher of phase 4 reads `heat/` objects and fetches
//! ranges with no stream behind them. It needs the same issuer (bounds,
//! counters, tagging) and none of this detector. The pump's unit of work is
//! an [`Issue`], a run of chunks, and its bounds, resolver, skip-what-is-here
//! step and slab tag serve a heat-map run as they are. Phase 4 adds the queue
//! to take such runs from (behind the detector's own: warm-up is lower
//! priority than a guest's stream) and a settle that does not count them
//! against a stream (today a settle for a missing stream counts the chunks
//! issued and wasted, which is right for a stream that ended).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;

/// Streams tracked at once.
pub const MAX_STREAMS: usize = 8;
/// Consecutive hits that make a stream sequential.
pub const SEQUENTIAL_AFTER: u32 = 3;
/// An access this many chunks above a stream's last chunk, or fewer, extends it.
pub const NEAR: u64 = 2;
/// The window of a stream that has just become sequential, in chunks.
pub const WINDOW_START: u32 = 2;
/// The largest window, in chunks.
pub const WINDOW_MAX: u32 = 32;

/// Names a stream for as long as it lives; ids are never reused.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct StreamId(u64);

/// What changed in the counters. Chunks, not bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Delta {
    /// Chunks fetched ahead (counted by [`Detector::settled`]).
    pub issued: u64,
    /// Fetched chunks the guest read.
    pub used: u64,
    /// Fetched chunks that will not be read.
    pub wasted: u64,
    /// Chunks that were asked for and dropped before they were issued.
    pub cancelled: u64,
}

impl Delta {
    fn add(&mut self, o: Delta) {
        self.issued = self.issued.saturating_add(o.issued);
        self.used = self.used.saturating_add(o.used);
        self.wasted = self.wasted.saturating_add(o.wasted);
        self.cancelled = self.cancelled.saturating_add(o.cancelled);
    }
}

/// How an access related to the streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// A seek: nothing it extends. A new stream.
    New,
    /// The last chunk of a stream again.
    Repeat,
    /// A hit on a stream.
    Extend,
}

/// The result of one [`Detector::observe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    /// The stream the access belongs to.
    pub stream: StreamId,
    /// How it related to the table.
    pub access: Access,
    /// What changed in the counters.
    pub delta: Delta,
}

/// A run of chunks to fetch for one stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    /// The stream that wants them.
    pub stream: StreamId,
    /// The chunks, ascending.
    pub chunks: Range<u64>,
}

/// One stream as the status shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamView {
    /// Its id.
    pub id: StreamId,
    /// The last chunk the guest read in it.
    pub last: u64,
    /// Consecutive hits so far.
    pub hits: u32,
    /// Whether it is sequential.
    pub sequential: bool,
    /// Its window in chunks (0 until sequential).
    pub window: u32,
    /// Chunks asked for and not yet handed out.
    pub queued: u64,
}

#[derive(Debug)]
struct Stream {
    id: StreamId,
    last: u64,
    hits: u32,
    sequential: bool,
    window: u32,
    /// Exclusive end of what was asked for ahead (queued or handed out).
    requested_to: u64,
    /// Asked for, not yet handed out; ascending, disjoint, all above `last`.
    queued: VecDeque<Range<u64>>,
    /// Handed out and not yet settled; `true` once the guest read the chunk
    /// meanwhile.
    pending: BTreeMap<u64, bool>,
    /// Fetched, not yet read, above `last`.
    ahead: BTreeSet<u64>,
    touched: u64,
}

impl Stream {
    fn new(id: StreamId, last: u64, touched: u64) -> Self {
        Self {
            id,
            last,
            hits: 0,
            sequential: false,
            window: 0,
            requested_to: 0,
            queued: VecDeque::new(),
            pending: BTreeMap::new(),
            ahead: BTreeSet::new(),
            touched,
        }
    }

    fn extends(&self, c: u64) -> bool {
        c > self.last && (c - self.last <= NEAR || (self.sequential && c < self.requested_to))
    }

    fn queued_chunks(&self) -> u64 {
        self.queued
            .iter()
            .fold(0u64, |n, r| n.saturating_add(r.end.saturating_sub(r.start)))
    }

    /// Drops what was asked for and not handed out; the stream asks again from
    /// where the handed-out part ends.
    fn cancel_queued(&mut self) -> u64 {
        let n = self.queued_chunks();
        if let Some(first) = self.queued.front() {
            self.requested_to = first.start;
        }
        self.queued.clear();
        n
    }

    /// Drops the queued chunks below `from` (the guest got there first).
    fn trim_queue(&mut self, from: u64) -> u64 {
        let mut dropped = 0u64;
        while let Some(front) = self.queued.front_mut() {
            if front.start >= from {
                break;
            }
            let cut = front.end.min(from);
            dropped = dropped.saturating_add(cut - front.start);
            if cut >= front.end {
                self.queued.pop_front();
            } else {
                front.start = cut;
                break;
            }
        }
        dropped
    }

    /// Asks for more chunks ahead of `c` when no more than half a window is
    /// left of what was asked for.
    fn top_up(&mut self, c: u64) {
        let first_ahead = c.saturating_add(1);
        let from = self.requested_to.max(first_ahead);
        let left = from - first_ahead;
        self.requested_to = from;
        if left > u64::from(self.window / 2) {
            return;
        }
        let end = first_ahead.saturating_add(u64::from(self.window));
        if end <= from {
            return;
        }
        match self.queued.back_mut() {
            Some(b) if b.end == from => b.end = end,
            _ => self.queued.push_back(from..end),
        }
        self.requested_to = end;
    }

    fn view(&self) -> StreamView {
        StreamView {
            id: self.id,
            last: self.last,
            hits: self.hits,
            sequential: self.sequential,
            window: self.window,
            queued: self.queued_chunks(),
        }
    }

    /// The stream ends: its queue is cancelled and what was fetched and not
    /// read is wasted.
    fn end(&mut self) -> Delta {
        let ahead = u64::try_from(self.ahead.len()).unwrap_or(u64::MAX);
        let cancelled = self.cancel_queued();
        self.ahead.clear();
        Delta {
            wasted: ahead,
            cancelled,
            ..Delta::default()
        }
    }
}

/// The per-volume stream table.
#[derive(Debug, Default)]
pub struct Detector {
    streams: Vec<Stream>,
    tick: u64,
    next_id: u64,
    /// The stream the last access belonged to.
    current: Option<StreamId>,
}

impl Detector {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    fn find(&mut self, id: StreamId) -> Option<&mut Stream> {
        self.streams.iter_mut().find(|s| s.id == id)
    }

    /// Takes one guest access at `chunk`.
    pub fn observe(&mut self, chunk: u64) -> Seen {
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        if let Some(s) = self.streams.iter_mut().find(|s| s.last == chunk) {
            s.touched = tick;
            self.current = Some(s.id);
            return Seen {
                stream: s.id,
                access: Access::Repeat,
                delta: Delta::default(),
            };
        }
        let nearest = self
            .streams
            .iter()
            .enumerate()
            .filter(|(_, s)| s.extends(chunk))
            .min_by_key(|(_, s)| (chunk - s.last, Reverse(s.touched)))
            .map(|(i, _)| i);
        match nearest {
            Some(i) => self.extend(i, chunk, tick),
            None => self.seek(chunk, tick),
        }
    }

    fn extend(&mut self, i: usize, c: u64, tick: u64) -> Seen {
        let Some(s) = self.streams.get_mut(i) else {
            // `i` was just taken from this table.
            return self.seek(c, tick);
        };
        s.touched = tick;
        s.hits = s.hits.saturating_add(1);
        let was_sequential = s.sequential;
        // A hit on data asked for ahead (before this access moves `last`).
        let on_prefetched = was_sequential && c < s.requested_to;
        let mut delta = Delta::default();
        // Fetched chunks up to `c`: `c` itself was used, the ones skipped over
        // will never be.
        let above = s.ahead.split_off(&c.saturating_add(1));
        for ch in std::mem::replace(&mut s.ahead, above) {
            if ch == c {
                delta.used = delta.used.saturating_add(1);
            } else {
                delta.wasted = delta.wasted.saturating_add(1);
            }
        }
        // Chunks handed out and still on their way that the guest has now
        // reached: its read joins them.
        if let Some(p) = s.pending.get_mut(&c) {
            *p = true;
        }
        delta.cancelled = s.trim_queue(c.saturating_add(1));
        s.last = c;
        if !was_sequential {
            if s.hits >= SEQUENTIAL_AFTER {
                s.sequential = true;
                s.window = WINDOW_START;
                s.requested_to = c.saturating_add(1);
            }
        } else if on_prefetched {
            s.window = s.window.saturating_mul(2).min(WINDOW_MAX);
        }
        if s.sequential {
            s.top_up(c);
        }
        let id = s.id;
        self.current = Some(id);
        Seen {
            stream: id,
            access: Access::Extend,
            delta,
        }
    }

    fn seek(&mut self, c: u64, tick: u64) -> Seen {
        let mut delta = Delta::default();
        if let Some(prev) = self.current {
            if let Some(s) = self.find(prev) {
                delta.cancelled = s.cancel_queued();
            }
        }
        if self.streams.len() >= MAX_STREAMS {
            if let Some(i) = self
                .streams
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.touched)
                .map(|(i, _)| i)
            {
                let mut gone = self.streams.swap_remove(i);
                delta.add(gone.end());
            }
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = StreamId(self.next_id);
        self.streams.push(Stream::new(id, c, tick));
        self.current = Some(id);
        Seen {
            stream: id,
            access: Access::New,
            delta,
        }
    }

    /// Hands out the next run to fetch: up to `max_chunks` chunks of the most
    /// recently touched stream that has any queued. `None` when nothing is
    /// queued or `max_chunks` is zero.
    pub fn next_issue(&mut self, max_chunks: u32) -> Option<Issue> {
        if max_chunks == 0 {
            return None;
        }
        let i = self
            .streams
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.queued.is_empty())
            .max_by_key(|(_, s)| s.touched)
            .map(|(i, _)| i)?;
        let s = self.streams.get_mut(i)?;
        let front = s.queued.front_mut()?;
        let start = front.start;
        let end = front.end.min(start.saturating_add(u64::from(max_chunks)));
        front.start = end;
        if front.start >= front.end {
            s.queued.pop_front();
        }
        for ch in start..end {
            s.pending.insert(ch, false);
        }
        Some(Issue {
            stream: s.id,
            chunks: start..end,
        })
    }

    /// An [`Issue`] is over: `fetched` are the chunks of it that were fetched
    /// from the bucket (the rest were present already, holes, or failed).
    pub fn settled(&mut self, issue: &Issue, fetched: &[u64]) -> Delta {
        let mut delta = Delta::default();
        let Some(s) = self.find(issue.stream) else {
            let n = u64::try_from(fetched.len()).unwrap_or(u64::MAX);
            delta.issued = n;
            delta.wasted = n;
            return delta;
        };
        for ch in issue.chunks.clone() {
            let read_meanwhile = s.pending.remove(&ch).unwrap_or(false);
            if fetched.binary_search(&ch).is_err() {
                continue;
            }
            delta.issued = delta.issued.saturating_add(1);
            if read_meanwhile {
                delta.used = delta.used.saturating_add(1);
            } else if ch > s.last {
                s.ahead.insert(ch);
            } else {
                delta.wasted = delta.wasted.saturating_add(1);
            }
        }
        delta
    }

    /// Ends every stream (the volume detaches, or a test ends its run).
    pub fn end_all(&mut self) -> Delta {
        let mut delta = Delta::default();
        for mut s in self.streams.drain(..) {
            delta.add(s.end());
        }
        self.current = None;
        delta
    }

    /// The streams, most recently touched first.
    pub fn views(&self) -> Vec<StreamView> {
        let mut v: Vec<(u64, StreamView)> =
            self.streams.iter().map(|s| (s.touched, s.view())).collect();
        v.sort_by_key(|(t, _)| Reverse(*t));
        v.into_iter().map(|(_, s)| s).collect()
    }

    /// Chunks asked for and not yet handed out, over all streams.
    pub fn queued_chunks(&self) -> u64 {
        self.streams
            .iter()
            .fold(0u64, |n, s| n.saturating_add(s.queued_chunks()))
    }
}
