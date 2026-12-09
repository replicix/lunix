//! Re-segmenting a volume by write order (model items 1 to 4).
//!
//! The builder turns a request stream into the sequence of events a cache
//! sees: a read access to one segment, or the sealing of a segment (which
//! makes it synced and so an evictable entry). Policies replay that sequence;
//! it does not depend on them.
use crate::ds::{FxMap, FxSet};
use crate::trace::{Req, BLK};
use crate::{SimError, SEG_BYTES};

/// Cut every 60 s of trace clock (microseconds).
pub const CUT_US: u64 = 60_000_000;

/// Segment ids with this bit are base segments (never written chunks, by
/// logical address); the others are write-order segments.
pub const BASE_BIT: u32 = 1 << 31;

/// One thing the cache sees. `bytes == 0`: the segment sealed and was synced
/// (a cache insert). Otherwise a read access to the segment for that many
/// request bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub seg: u32,
    pub bytes: u32,
}

impl Event {
    pub fn is_seal(self) -> bool {
        self.bytes == 0
    }
}

/// The result of re-segmenting one volume at one chunk size.
#[derive(Debug, Default)]
pub struct Layout {
    pub events: Vec<Event>,
    /// All bytes read, hits outside the cache included.
    pub read_bytes: u64,
    /// Read bytes served from dirty chunks and the open segment.
    pub local_hit_bytes: u64,
    pub written_bytes: u64,
    /// Segments sealed (write-order segments).
    pub sealed: u64,
    /// Requests whose clock went backwards (clamped).
    pub out_of_order: u64,
}

impl Layout {
    /// Distinct segments that have a read event: the working set.
    pub fn distinct_read_segs(&self) -> usize {
        let mut s: FxSet<u32> = FxSet::default();
        for e in self.events.iter().filter(|e| !e.is_seal()) {
            s.insert(e.seg);
        }
        s.len()
    }
}

pub struct Builder {
    chunk: u64,
    per_seg: u64,
    next_cut: Option<u64>,
    last_t: u64,
    /// Dirty chunks in first-write order, and a set for membership.
    dirty: Vec<u64>,
    dirty_set: FxSet<u64>,
    /// Chunk -> write-order segment holding its latest synced-or-open version.
    map: FxMap<u64, u32>,
    open: u32,
    fill: u64,
    pieces: Vec<(u32, u64)>,
    layout: Layout,
}

impl Builder {
    /// `chunk` is a power of two from one block up to one segment.
    pub fn new(chunk: u64) -> Result<Self, SimError> {
        if !(BLK..=SEG_BYTES).contains(&chunk) || !chunk.is_power_of_two() {
            return Err(SimError::Usage(format!(
                "chunk size {chunk} must be a power of two between {BLK} and {SEG_BYTES}"
            )));
        }
        Ok(Builder {
            chunk,
            per_seg: SEG_BYTES / chunk,
            next_cut: None,
            last_t: 0,
            dirty: Vec::new(),
            dirty_set: FxSet::default(),
            map: FxMap::default(),
            open: 0,
            fill: 0,
            pieces: Vec::new(),
            layout: Layout::default(),
        })
    }

    pub fn push(&mut self, r: Req) -> Result<(), SimError> {
        let t = if r.t < self.last_t {
            self.layout.out_of_order += 1;
            self.last_t
        } else {
            r.t
        };
        self.last_t = t;
        let next = match self.next_cut {
            Some(n) => n,
            None => t.checked_add(CUT_US).ok_or_else(clock_overflow)?,
        };
        self.next_cut = Some(next);
        if t >= next {
            self.cut()?;
            let skipped = (t - next) / CUT_US + 1;
            let advance = CUT_US.checked_mul(skipped).ok_or_else(clock_overflow)?;
            self.next_cut = Some(next.checked_add(advance).ok_or_else(clock_overflow)?);
        }
        let end = r
            .off
            .checked_add(r.len)
            .ok_or_else(|| SimError::Value("request end overflows".into()))?;
        if r.write {
            self.layout.written_bytes += r.len;
            for ch in r.off / self.chunk..=(end - 1) / self.chunk {
                if self.dirty_set.insert(ch) {
                    self.dirty.push(ch);
                }
            }
            return Ok(());
        }
        self.read(r.off, end)
    }

    fn read(&mut self, off: u64, end: u64) -> Result<(), SimError> {
        self.pieces.clear();
        for ch in off / self.chunk..=(end - 1) / self.chunk {
            let lo = off.max(ch * self.chunk);
            let hi = end.min((ch + 1) * self.chunk);
            let piece = hi - lo;
            self.layout.read_bytes += piece;
            if self.dirty_set.contains(&ch) {
                self.layout.local_hit_bytes += piece;
                continue;
            }
            let seg = match self.map.get(&ch) {
                Some(&s) if s == self.open => {
                    self.layout.local_hit_bytes += piece;
                    continue;
                }
                Some(&s) => s,
                None => {
                    let g = u32::try_from(ch * self.chunk / SEG_BYTES)
                        .ok()
                        .filter(|g| g & BASE_BIT == 0)
                        .ok_or_else(|| SimError::Value("offset beyond the base range".into()))?;
                    g | BASE_BIT
                }
            };
            match self.pieces.iter_mut().find(|p| p.0 == seg) {
                Some(p) => p.1 += piece,
                None => self.pieces.push((seg, piece)),
            }
        }
        for &(seg, bytes) in &self.pieces {
            let bytes = u32::try_from(bytes)
                .map_err(|_| SimError::Value("one request reads over 4 GiB".into()))?;
            self.layout.events.push(Event { seg, bytes });
        }
        Ok(())
    }

    /// Append the dirty chunks to the open segment in first-write order; every
    /// segment that fills seals and is synced now.
    fn cut(&mut self) -> Result<(), SimError> {
        let dirty = std::mem::take(&mut self.dirty);
        self.dirty_set.clear();
        for ch in dirty {
            self.map.insert(ch, self.open);
            self.fill += 1;
            if self.fill == self.per_seg {
                self.layout.events.push(Event {
                    seg: self.open,
                    bytes: 0,
                });
                self.layout.sealed += 1;
                self.open += 1;
                if self.open & BASE_BIT != 0 {
                    return Err(SimError::Value("too many segments".into()));
                }
                self.fill = 0;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Layout {
        self.layout
    }
}

fn clock_overflow() -> SimError {
    SimError::Value("trace clock overflows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: u64 = 16384;
    const S: u64 = 1_000_000; // one second in microseconds

    fn req(t_s: u64, ch: u64, n: u64, write: bool) -> Req {
        Req {
            t: t_s * S,
            off: ch * C,
            len: n * C,
            write,
        }
    }

    fn build(c: u64, reqs: &[Req]) -> Layout {
        let mut b = Builder::new(c).expect("chunk size");
        for r in reqs {
            b.push(*r).expect("push");
        }
        b.finish()
    }

    #[test]
    fn segments_seal_at_16_mib_in_write_order() {
        // 2100 chunks written in one interval, then a read after the cut.
        let mut reqs: Vec<Req> = (0..2100).map(|i| req(0, i, 1, true)).collect();
        reqs.push(req(61, 0, 1, false)); // segment 0
        reqs.push(req(61, 2047, 1, false)); // segment 1
        reqs.push(req(61, 2050, 1, false)); // open segment 2: local
        let l = build(C, &reqs);
        assert_eq!(l.sealed, 2);
        assert_eq!(
            l.events,
            [
                Event { seg: 0, bytes: 0 },
                Event { seg: 1, bytes: 0 },
                Event {
                    seg: 0,
                    bytes: 16384
                },
                Event {
                    seg: 1,
                    bytes: 16384
                },
            ]
        );
        assert_eq!((l.read_bytes, l.local_hit_bytes), (3 * C, C));
        assert_eq!(l.distinct_read_segs(), 2);
    }

    #[test]
    fn segment_holds_256_chunks_of_64_kib() {
        let c = 65536;
        let mut reqs: Vec<Req> = (0..256)
            .map(|i| Req {
                t: 0,
                off: i * c,
                len: c,
                write: true,
            })
            .collect();
        reqs.push(Req {
            t: 61 * S,
            off: 0,
            len: c,
            write: false,
        });
        let l = build(c, &reqs);
        assert_eq!(l.sealed, 1);
        assert_eq!(l.events.len(), 2);
    }

    #[test]
    fn a_read_of_a_dirty_chunk_is_a_local_hit() {
        let l = build(C, &[req(0, 7, 1, true), req(1, 7, 1, false)]);
        assert!(l.events.is_empty());
        assert_eq!((l.read_bytes, l.local_hit_bytes), (C, C));
    }

    #[test]
    fn unwritten_chunks_live_in_base_segments_by_address() {
        let l = build(
            C,
            &[
                Req {
                    t: 0,
                    off: 5 * SEG_BYTES + 100 * C,
                    len: C,
                    write: false,
                },
                // Straddles the 16 MiB boundary: two segments, one event each.
                Req {
                    t: 0,
                    off: SEG_BYTES - C,
                    len: 2 * C,
                    write: false,
                },
                // Two chunks of one segment: one access.
                Req {
                    t: 0,
                    off: 2 * SEG_BYTES,
                    len: 2 * C,
                    write: false,
                },
            ],
        );
        assert_eq!(
            l.events,
            [
                Event {
                    seg: BASE_BIT | 5,
                    bytes: 16384
                },
                Event {
                    seg: BASE_BIT,
                    bytes: 16384
                },
                Event {
                    seg: BASE_BIT | 1,
                    bytes: 16384
                },
                Event {
                    seg: BASE_BIT | 2,
                    bytes: 32768
                },
            ]
        );
    }

    #[test]
    fn a_rewrite_moves_the_chunk_to_the_open_segment() {
        let mut reqs: Vec<Req> = (0..1024).map(|i| req(0, i, 1, true)).collect();
        reqs.push(req(61, 1, 1, false)); // cut: segment 0 sealed; read from it
        reqs.push(req(62, 0, 1, true)); // rewrite chunk 0
        reqs.push(req(130, 0, 1, false)); // cut: chunk 0 now in open segment 1
        reqs.push(req(130, 1, 1, false)); // chunk 1 still in segment 0
        let l = build(C, &reqs);
        assert_eq!(
            l.events,
            [
                Event { seg: 0, bytes: 0 },
                Event {
                    seg: 0,
                    bytes: 16384
                },
                Event {
                    seg: 0,
                    bytes: 16384
                },
            ]
        );
        assert_eq!(l.local_hit_bytes, C);
    }

    #[test]
    fn first_write_order_is_kept_for_rewrites_in_one_interval() {
        // Chunk 7 first, then 1024 others, then chunk 7 again: 1025 distinct
        // chunks. Appended in first-write order, chunk 7 is the first of
        // segment 0 and the last other chunk spills into the open segment.
        let mut reqs = vec![req(0, 7, 1, true)];
        reqs.extend((100..1124).map(|i| req(0, i, 1, true)));
        reqs.push(req(1, 7, 1, true));
        reqs.push(req(61, 7, 1, false));
        reqs.push(req(61, 1123, 1, false));
        let l = build(C, &reqs);
        assert_eq!(
            l.events,
            [
                Event { seg: 0, bytes: 0 },
                Event {
                    seg: 0,
                    bytes: 16384
                }
            ]
        );
        assert_eq!(l.local_hit_bytes, C, "chunk 1123 is in the open segment");
    }

    #[test]
    fn a_clock_that_goes_back_is_clamped_and_counted() {
        let l = build(C, &[req(100, 0, 1, false), req(5, 0, 1, false)]);
        assert_eq!(l.out_of_order, 1);
    }

    #[test]
    fn a_bad_chunk_size_is_refused() {
        for c in [0, 1000, 8192 * 3, SEG_BYTES * 2] {
            assert!(Builder::new(c).is_err(), "{c}");
        }
    }
}
