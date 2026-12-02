//! A FIFO of decoded segment footers, indexed by extent offset, bounded in
//! bytes of memory.
//!
//! The mark resolves a map entry's hint against the **authenticated footer**
//! of its segment (R3: `SegmentStore::footer` returns it only after the
//! `MetaCodec` check), never against an unauthenticated extent header and
//! never against an index run (index runs are only checksummed, D17). The
//! footer gives the full chunk id stored at `(off, clen)`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use lunix_format::segment::FooterBody;
use lunix_format::{ChunkId, Hint, SegId};
use lunix_iface::store::SegmentStore;
use lunix_iface::{ErrorKind, Result};

/// A byte count for the footer cache. A newtype so that a bare literal (a
/// segment count in the old API) cannot silently mean bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CacheBytes(usize);

impl CacheBytes {
    pub(crate) const fn new(bytes: usize) -> Self {
        Self(bytes)
    }

    pub(crate) const fn get(self) -> usize {
        self.0
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: every thread start fails.
    pub(crate) static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Footers one `prefetch` reads at once.
pub(crate) const PREFETCH_THREADS: usize = 32;

/// What the cache did (B2 measurement): reads from the store, answers from
/// the cache, the real time of the reads and the most bytes held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FooterStats {
    pub(crate) loads: u64,
    pub(crate) hits: u64,
    pub(crate) load_us: u64,
    pub(crate) peak_bytes: usize,
}

/// One footer: `(off, clen, chunk_id)` sorted by `off`.
#[derive(Debug)]
pub(crate) struct FooterIndex {
    entries: Vec<(u32, u32, ChunkId)>,
}

impl FooterIndex {
    /// The chunk id stored at exactly `hint.off` with `hint.clen`.
    pub(crate) fn id_at(&self, hint: &Hint) -> Option<ChunkId> {
        let i = self.entries.binary_search_by_key(&hint.off, |e| e.0).ok()?;
        let (_, clen, id) = self.entries.get(i)?;
        (*clen == hint.clen).then_some(*id)
    }

    /// The chunk ids of the footer.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &ChunkId> {
        self.entries.iter().map(|e| &e.2)
    }

    fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(u32, u32, ChunkId)>()
    }
}

/// What every cache slot is charged besides its footer's bytes (its map slot
/// and queue entry), and all a cached "no such segment" costs.
pub(crate) const SLOT_COST: usize = 64;

/// Heap bytes of one footer entry.
pub(crate) const EXTENT_BYTES: usize = std::mem::size_of::<(u32, u32, ChunkId)>();

/// The charge of one cache slot: the footer's heap bytes plus the slot.
fn cost_of(f: Option<&Arc<FooterIndex>>) -> usize {
    f.map_or(SLOT_COST, |f| f.heap_bytes() + SLOT_COST)
}

/// The cache. `None` caches a segment that does not exist.
#[derive(Debug)]
pub(crate) struct FooterCache {
    /// Bound on the bytes the cached footers hold.
    cap_bytes: usize,
    /// Bytes held now (the sum of `cost_of` over `map`).
    bytes: usize,
    map: HashMap<SegId, Option<Arc<FooterIndex>>>,
    /// Footers read ahead by `prefetch`, taken by the `get` of their segment
    /// (at most [`PREFETCH_THREADS`]; not counted in the bound: they are
    /// consumed within the next few calls).
    ready: HashMap<SegId, Result<FooterBody>>,
    order: VecDeque<SegId>,
    stats: FooterStats,
}

impl FooterCache {
    /// A cache that holds at most `cap` of footers (the newest footer is kept
    /// even when it alone is larger).
    pub(crate) fn new(cap: CacheBytes) -> Self {
        Self {
            cap_bytes: cap.0,
            bytes: 0,
            map: HashMap::new(),
            ready: HashMap::new(),
            order: VecDeque::new(),
            stats: FooterStats::default(),
        }
    }

    /// The bound now.
    pub(crate) fn cap(&self) -> CacheBytes {
        CacheBytes(self.cap_bytes)
    }

    /// Sets the bound (the mark sizes it from its listing before the first
    /// footer is read; a smaller bound evicts at the next load).
    pub(crate) fn set_cap(&mut self, cap: CacheBytes) {
        self.cap_bytes = cap.0;
    }

    /// Whether the footer of `seg` is cached.
    pub(crate) fn contains(&self, seg: SegId) -> bool {
        self.map.contains_key(&seg) || self.ready.contains_key(&seg)
    }

    /// The figures so far.
    pub(crate) fn stats(&self) -> FooterStats {
        self.stats
    }

    /// The footer of `seg`, `None` when the segment does not exist.
    ///
    /// # Errors
    /// `Io`, `Corrupt` and `Auth` from the store: a footer that does not
    /// authenticate stops the mark (a pass never guesses).
    pub(crate) fn get(
        &mut self,
        store: &dyn SegmentStore,
        seg: SegId,
    ) -> Result<Option<Arc<FooterIndex>>> {
        if let Some(f) = self.map.get(&seg) {
            self.stats.hits += 1;
            return Ok(f.clone());
        }
        if let Some(read) = self.ready.remove(&seg) {
            return self.insert_read(seg, read);
        }
        let t0 = std::time::Instant::now();
        let read = store.footer(seg);
        self.stats.load_us = self
            .stats
            .load_us
            .saturating_add(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
        self.insert_read(seg, read)
    }

    /// Reads the footers of those of `segs` the cache lacks, concurrently
    /// (at most [`PREFETCH_THREADS`]): the mark's footer pass walks the
    /// segments in order, and on a disk each cold read is a round trip of
    /// about half a millisecond that overlaps well. The store is only read
    /// (`SegmentStore` is `Sync`); nothing else changes.
    ///
    /// Only a read that succeeded is kept: a failed read, a thread that could
    /// not be started (the OS refused it) and a thread that panicked leave the
    /// segment to [`get`](Self::get), which reads it serially and reports its
    /// error. Returns how many footers it read.
    pub(crate) fn prefetch(&mut self, store: &dyn SegmentStore, segs: &[SegId]) -> usize {
        let missing: Vec<SegId> = segs
            .iter()
            .filter(|s| !self.map.contains_key(s) && !self.ready.contains_key(s))
            .take(PREFETCH_THREADS)
            .copied()
            .collect();
        if missing.len() < 2 {
            return 0;
        }
        let t0 = std::time::Instant::now();
        let reads: Vec<(SegId, Result<FooterBody>)> = std::thread::scope(|sc| {
            let mut hs = Vec::with_capacity(missing.len());
            for &seg in &missing {
                #[cfg(test)]
                if FAIL_SPAWN.with(std::cell::Cell::get) {
                    break;
                }
                match std::thread::Builder::new().spawn_scoped(sc, move || (seg, store.footer(seg)))
                {
                    Ok(h) => hs.push(h),
                    // No more threads: the rest is read serially by `get`.
                    Err(_) => break,
                }
            }
            hs.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        self.stats.load_us = self
            .stats
            .load_us
            .saturating_add(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
        let mut n = 0;
        for (seg, read) in reads {
            if read.is_ok() {
                self.ready.insert(seg, read);
                n += 1;
            }
        }
        n
    }

    /// Caches the outcome of a footer read.
    fn insert_read(
        &mut self,
        seg: SegId,
        read: Result<FooterBody>,
    ) -> Result<Option<Arc<FooterIndex>>> {
        self.stats.loads += 1;
        let loaded = match read {
            Ok(body) => {
                let mut entries: Vec<(u32, u32, ChunkId)> = body
                    .entries
                    .iter()
                    .map(|e| (e.off, e.clen, e.chunk_id))
                    .collect();
                entries.sort_unstable_by_key(|e| e.0);
                Some(Arc::new(FooterIndex { entries }))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let cost = cost_of(loaded.as_ref());
        while self.bytes.saturating_add(cost) > self.cap_bytes {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(f) = self.map.remove(&old) {
                self.bytes = self.bytes.saturating_sub(cost_of(f.as_ref()));
            }
        }
        self.bytes = self.bytes.saturating_add(cost);
        self.stats.peak_bytes = self.stats.peak_bytes.max(self.bytes);
        self.order.push_back(seg);
        self.map.insert(seg, loaded.clone());
        Ok(loaded)
    }

    /// Forgets everything (a segment may have been deleted since).
    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.ready.clear();
        self.order.clear();
        self.bytes = 0;
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.map
            .values()
            .flatten()
            .map(|f| f.heap_bytes())
            .sum::<usize>()
            + self.map.capacity() * 48
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lunix_format::IdLen;
    use lunix_iface::store::SegmentStore;

    use super::*;
    use crate::tests::sim::{Sim, SimCfg};

    fn volume_segments(n: u64) -> (Sim, Vec<SegId>) {
        let mut cfg = SimCfg::new(16 << 10, IdLen::Sixteen);
        cfg.chunk_count = 64;
        let mut s = Sim::new(cfg);
        for i in 0..n {
            s.write(i, 100 + i);
            s.commit().expect("commit");
        }
        let segs = SegmentStore::list(&s.store)
            .expect("list")
            .iter()
            .map(|x| x.seg)
            .collect();
        (s, segs)
    }

    /// The cache is bounded in bytes: it keeps the footers that fit, evicts
    /// the oldest first, and still returns a footer larger than the bound.
    #[test]
    fn the_cache_is_bounded_by_bytes_and_evicts_the_oldest() {
        let (s, segs) = volume_segments(6);
        assert!(segs.len() >= 4);
        let get = |c: &mut FooterCache, seg| c.get(&s.store, seg).expect("footer").expect("exists");

        // Room for all: every second get is a hit.
        let mut big = FooterCache::new(CacheBytes::new(1 << 20));
        let first: Vec<_> = segs.iter().map(|&g| get(&mut big, g)).collect();
        for (g, f) in segs.iter().zip(&first) {
            assert!(Arc::ptr_eq(f, &get(&mut big, *g)), "{g:?} stays cached");
        }

        // Room for exactly two footers of this size.
        let one = cost_of(Some(&first[0]));
        let mut small = FooterCache::new(CacheBytes::new(2 * one));
        let a = get(&mut small, segs[0]);
        let b = get(&mut small, segs[1]);
        let c = get(&mut small, segs[2]);
        assert!(
            !Arc::ptr_eq(&a, &get(&mut small, segs[0])),
            "oldest evicted"
        );
        // Loading segs[0] again evicted segs[1]; segs[2] is still there.
        assert!(!Arc::ptr_eq(&b, &get(&mut small, segs[1])));
        assert!(
            small.bytes <= 2 * one,
            "bytes {} over the bound",
            small.bytes
        );
        let _ = c;

        // A bound below one footer still serves it (the newest is kept).
        let mut tiny = FooterCache::new(CacheBytes::new(1));
        let t = get(&mut tiny, segs[0]);
        assert!(Arc::ptr_eq(&t, &get(&mut tiny, segs[0])));
        let _ = get(&mut tiny, segs[1]);
        assert!(tiny.map.len() == 1 && tiny.bytes <= one + SLOT_COST);
    }

    /// A thread that cannot be started is not a panic: the footers are read
    /// serially by `get`, with the same answers.
    #[test]
    fn prefetch_without_threads_falls_back_to_serial_reads() {
        let (s, segs) = volume_segments(6);
        assert!(segs.len() >= 4);
        let mut c = FooterCache::new(CacheBytes::new(1 << 20));
        FAIL_SPAWN.with(|f| f.set(true));
        let n = c.prefetch(&s.store, &segs);
        FAIL_SPAWN.with(|f| f.set(false));
        assert_eq!(n, 0, "nothing was read ahead");
        for &g in &segs {
            assert!(c.get(&s.store, g).expect("serial read").is_some());
        }
        assert_eq!(c.stats().loads, segs.len() as u64);
        // With threads the same cache reads ahead and gives the same footers.
        let mut d = FooterCache::new(CacheBytes::new(1 << 20));
        assert!(d.prefetch(&s.store, &segs) >= 2);
        for &g in &segs {
            let (a, b) = (
                c.get(&s.store, g).expect("a").expect("exists"),
                d.get(&s.store, g).expect("b").expect("exists"),
            );
            assert_eq!(a.entries, b.entries);
        }
    }
}
