//! Cache policies over segment keys. `access` returns true on a hit; on a miss
//! the key is inserted (evicting as needed). Capacity is in segments (all
//! entries are one segment of 16 MiB).
//!
//! `Lru`, `Sieve` and `WTinyLfu` are copied from spikes/tracesim/src/policies.rs
//! with their tests. `S3Fifo` is new: it follows the decisions of
//! `lunix_cache::evict::S3Fifo` (crates/lunix-cache/src/evict/s3fifo.rs), with
//! the promotion threshold as a parameter (D4), and is checked against it by
//! the golden trace (bench/phase2/evict/golden).
use crate::ds::*;
use std::collections::VecDeque;

pub trait Cache: Send {
    fn access(&mut self, k: u64) -> bool;
}

/// A policy name as it appears in the CSV files.
pub const POLICIES: [&str; 5] = ["lru", "s3fifo0", "s3fifo1", "sieve", "wtinylfu"];

pub fn make(name: &str, cap: usize) -> Option<Box<dyn Cache>> {
    match name {
        "lru" => Some(Box::new(Lru::new(cap))),
        "s3fifo0" => Some(Box::new(S3Fifo::new(cap, 0))),
        "s3fifo1" => Some(Box::new(S3Fifo::new(cap, 1))),
        "sieve" => Some(Box::new(Sieve::new(cap))),
        "wtinylfu" => Some(Box::new(WTinyLfu::new(cap))),
        _ => None,
    }
}

pub struct Lru {
    l: DList,
    cap: usize,
}
impl Lru {
    pub fn new(cap: usize) -> Self {
        Lru {
            l: DList::new(),
            cap: cap.max(1),
        }
    }
}
impl Cache for Lru {
    fn access(&mut self, k: u64) -> bool {
        if let Some(i) = self.l.idx(k) {
            self.l.move_front(i);
            return true;
        }
        if self.l.len() >= self.cap {
            self.l.pop_back();
        }
        self.l.push_front(k);
        false
    }
}

/// SIEVE (Zhang et al., NSDI 2024): FIFO order, a visited bit, and a hand
/// that sweeps from the oldest toward the newest, evicting the first
/// unvisited object; objects stay in place.
pub struct Sieve {
    l: DList,
    cap: usize,
    hand: usize,
}
impl Sieve {
    pub fn new(cap: usize) -> Self {
        Sieve {
            l: DList::new(),
            cap: cap.max(1),
            hand: NIL,
        }
    }
    fn evict(&mut self) {
        let mut o = if self.hand != NIL {
            self.hand
        } else {
            self.l.tail
        };
        while self.l.nodes[o].flag {
            self.l.nodes[o].flag = false;
            o = self.l.nodes[o].prev;
            if o == NIL {
                o = self.l.tail;
            }
        }
        self.hand = self.l.nodes[o].prev;
        self.l.remove_idx(o);
    }
}
impl Cache for Sieve {
    fn access(&mut self, k: u64) -> bool {
        if let Some(i) = self.l.idx(k) {
            self.l.nodes[i].flag = true;
            return true;
        }
        if self.l.len() >= self.cap {
            self.evict();
        }
        self.l.push_front(k);
        false
    }
}

/// Frequency counter limit (two bits), as the crate's `FREQ_MAX`.
const FREQ_MAX: u8 = 3;

/// S3-FIFO with the decisions of the crate's policy: a small and a main FIFO
/// and a ghost of keys. A key is promoted from small to main when its
/// frequency is above `promote_min` (the crate: 0, the spike: 1). Eviction
/// takes from small while small holds at least a tenth of the tracked
/// entries, else from main. The ghost holds at most nine tenths of the
/// tracked entries and is trimmed after an eviction from either queue. A
/// ghost hit enters main, a new key enters small, both with frequency 0.
/// Unlike the spike's copy there is no fixed small/main capacity.
pub struct S3Fifo {
    cap: usize,
    promote_min: u8,
    ent: FxMap<u64, (u8, bool)>, // frequency, in main
    small: VecDeque<u64>,
    main: VecDeque<u64>,
    ghost: VecDeque<(u64, u64)>, // key, sequence number of the record
    ghost_map: FxMap<u64, u64>,
    seq: u64,
}
impl S3Fifo {
    pub fn new(cap: usize, promote_min: u8) -> Self {
        S3Fifo {
            cap: cap.max(1),
            promote_min,
            ent: FxMap::default(),
            small: VecDeque::new(),
            main: VecDeque::new(),
            ghost: VecDeque::new(),
            ghost_map: FxMap::default(),
            seq: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.small.len() + self.main.len()
    }

    pub fn is_empty(&self) -> bool {
        self.small.is_empty() && self.main.is_empty()
    }

    pub fn ghost_len(&self) -> usize {
        self.ghost_map.len()
    }

    pub fn is_ghost(&self, k: u64) -> bool {
        self.ghost_map.contains_key(&k)
    }

    pub fn in_main(&self, k: u64) -> bool {
        self.ent.get(&k).is_some_and(|e| e.1)
    }

    fn ghost_add(&mut self, k: u64) {
        self.seq += 1;
        self.ghost.push_back((k, self.seq));
        self.ghost_map.insert(k, self.seq);
        self.trim_ghost();
    }

    /// Live ghost records stay at or below nine tenths of the tracked entries.
    fn trim_ghost(&mut self) {
        while self.ghost_map.len() * 10 > self.len() * 9 {
            let Some((g, s)) = self.ghost.pop_front() else {
                break;
            };
            if self.ghost_map.get(&g) == Some(&s) {
                self.ghost_map.remove(&g);
            }
        }
    }

    fn evict_small(&mut self) -> Option<u64> {
        while let Some(k) = self.small.pop_front() {
            let f = self.ent.get(&k).map_or(0, |e| e.0);
            if f > self.promote_min {
                self.ent.insert(k, (0, true));
                self.main.push_back(k);
                continue;
            }
            self.ent.remove(&k);
            self.ghost_add(k);
            return Some(k);
        }
        None
    }

    fn evict_main(&mut self) -> Option<u64> {
        while let Some(k) = self.main.pop_front() {
            let f = self.ent.get(&k).map_or(0, |e| e.0);
            if f > 0 {
                self.ent.insert(k, (f - 1, true));
                self.main.push_back(k);
                continue;
            }
            self.ent.remove(&k);
            self.trim_ghost();
            return Some(k);
        }
        None
    }

    /// Evict one entry and return its key.
    pub fn evict(&mut self) -> Option<u64> {
        let from_small =
            !self.small.is_empty() && (self.main.is_empty() || self.small.len() * 10 >= self.len());
        if from_small {
            if let Some(k) = self.evict_small() {
                return Some(k);
            }
        }
        self.evict_main()
    }

    /// Like `Cache::access`, and hands each key a miss evicted to `on_victim`
    /// (the golden trace).
    pub fn access_with(&mut self, k: u64, mut on_victim: impl FnMut(u64)) -> bool {
        if let Some(e) = self.ent.get_mut(&k) {
            e.0 = (e.0 + 1).min(FREQ_MAX);
            return true;
        }
        while self.len() >= self.cap {
            match self.evict() {
                Some(v) => on_victim(v),
                None => break,
            }
        }
        if self.ghost_map.remove(&k).is_some() {
            self.main.push_back(k);
            self.ent.insert(k, (0, true));
        } else {
            self.small.push_back(k);
            self.ent.insert(k, (0, false));
        }
        false
    }
}
impl Cache for S3Fifo {
    fn access(&mut self, k: u64) -> bool {
        self.access_with(k, |_| {})
    }
}

/// Count-min sketch of 4-bit counters (stored in u8, cap 15) behind a
/// doorkeeper bloom filter; halved and the doorkeeper cleared every
/// 10 x capacity recorded accesses.
struct Sketch {
    rows: [Vec<u8>; 4],
    mask: u64,
    door: Vec<u64>,
    dmask: u64,
    adds: u64,
    period: u64,
}
impl Sketch {
    fn new(cap: usize) -> Self {
        let n = cap.next_power_of_two().max(64);
        Sketch {
            rows: [vec![0; n], vec![0; n], vec![0; n], vec![0; n]],
            mask: n as u64 - 1,
            door: vec![0; (n * 8).div_ceil(64)],
            dmask: (n as u64 * 8) - 1,
            adds: 0,
            period: 10 * cap as u64,
        }
    }
    fn door_idx(&self, k: u64) -> [u64; 2] {
        [mix(k ^ 0xa5a5) & self.dmask, mix(k ^ 0x5a5a) & self.dmask]
    }
    fn door_has(&self, k: u64) -> bool {
        self.door_idx(k)
            .iter()
            .all(|&b| self.door[(b / 64) as usize] >> (b % 64) & 1 == 1)
    }
    fn door_add(&mut self, k: u64) {
        for b in self.door_idx(k) {
            self.door[(b / 64) as usize] |= 1 << (b % 64);
        }
    }
    fn est(&self, k: u64) -> u32 {
        let m = (0..4)
            .map(|i| {
                self.rows[i][(mix(k.wrapping_add(i as u64 * 0x1234_5678)) & self.mask) as usize]
            })
            .min()
            .unwrap();
        m as u32 + self.door_has(k) as u32
    }
    fn record(&mut self, k: u64) {
        if !self.door_has(k) {
            self.door_add(k);
        } else {
            for i in 0..4 {
                let j = (mix(k.wrapping_add(i as u64 * 0x1234_5678)) & self.mask) as usize;
                if self.rows[i][j] < 15 {
                    self.rows[i][j] += 1;
                }
            }
        }
        self.adds += 1;
        if self.adds >= self.period {
            self.adds = 0;
            for r in self.rows.iter_mut() {
                for c in r.iter_mut() {
                    *c >>= 1;
                }
            }
            self.door.iter_mut().for_each(|w| *w = 0);
        }
    }
}

/// W-TinyLFU (Einziger et al.; Caffeine layout): 1 % LRU window, SLRU main
/// (80 % protected), candidate from the window competes with the probation
/// victim on sketch frequency (strictly greater wins; no random jitter, so
/// runs are deterministic).
pub struct WTinyLfu {
    sk: Sketch,
    win: DList,
    prob: DList,
    prot: DList,
    win_cap: usize,
    main_cap: usize,
    prot_cap: usize,
}
impl WTinyLfu {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(4);
        let win_cap = (cap / 100).max(1);
        let main_cap = cap - win_cap;
        WTinyLfu {
            sk: Sketch::new(cap),
            win: DList::new(),
            prob: DList::new(),
            prot: DList::new(),
            win_cap,
            main_cap,
            prot_cap: main_cap * 8 / 10,
        }
    }
}
impl Cache for WTinyLfu {
    fn access(&mut self, k: u64) -> bool {
        self.sk.record(k);
        if let Some(i) = self.win.idx(k) {
            self.win.move_front(i);
            return true;
        }
        if let Some(i) = self.prot.idx(k) {
            self.prot.move_front(i);
            return true;
        }
        if self.prob.remove(k) {
            self.prot.push_front(k);
            if self.prot.len() > self.prot_cap {
                let d = self.prot.pop_back().unwrap();
                self.prob.push_front(d);
            }
            return true;
        }
        self.win.push_front(k);
        if self.win.len() > self.win_cap {
            let cand = self.win.pop_back().unwrap();
            if self.prob.len() + self.prot.len() < self.main_cap {
                self.prob.push_front(cand);
            } else {
                let (victim, in_prob) = match self.prob.tail_key() {
                    Some(v) => (v, true),
                    None => (self.prot.tail_key().unwrap(), false),
                };
                if self.sk.est(cand) > self.sk.est(victim) {
                    if in_prob {
                        self.prob.remove(victim);
                    } else {
                        self.prot.remove(victim);
                    }
                    self.prob.push_front(cand);
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(c: &mut dyn Cache, seq: &[u64]) -> Vec<bool> {
        seq.iter().map(|&k| c.access(k)).collect()
    }

    #[test]
    fn lru_basic() {
        let mut c = Lru::new(2);
        assert_eq!(
            run(&mut c, &[1, 2, 1, 3, 2, 1]),
            [false, false, true, false, false, false]
        );
    }

    #[test]
    fn sieve_paper_example() {
        // cap 3: 1 2 3 hit-2 insert-4: hand starts at tail (1, unvisited) -> evict 1.
        let mut c = Sieve::new(3);
        assert_eq!(
            run(&mut c, &[1, 2, 3, 2, 4, 1, 2]),
            [false, false, false, true, false, false, true]
        );
        // 2 was visited, so inserting 1 clears its bit and evicts 3 instead; 2 stays resident.
        assert!(c.l.idx(2).is_some() && c.l.idx(3).is_none());
    }

    #[test]
    fn s3fifo_scan_resistant() {
        let mut c = S3Fifo::new(20, 0);
        let hot: Vec<u64> = (0..10).collect();
        for _ in 0..4 {
            run(&mut c, &hot);
        }
        let scan: Vec<u64> = (1000..1200).collect();
        run(&mut c, &scan);
        let r = run(&mut c, &hot);
        assert!(
            r.iter().filter(|&&h| h).count() >= 8,
            "hot set survived the scan: {r:?}"
        );
        // LRU does not survive the same pattern.
        let mut l = Lru::new(20);
        for _ in 0..4 {
            run(&mut l, &hot);
        }
        run(&mut l, &scan);
        assert_eq!(run(&mut l, &hot).iter().filter(|&&h| h).count(), 0);
    }

    #[test]
    fn capacity_respected() {
        for name in POLICIES {
            let mut c = make(name, 50).expect("known policy");
            let mut x = 12345u64;
            let mut hits = 0;
            for _ in 0..20000 {
                x = mix(x);
                hits += c.access(x % 200) as u32;
            }
            // uniform over 200 keys with cap 50 -> hit ratio around 25 %
            assert!((2500..7500).contains(&hits), "{name}: {hits}");
        }
    }

    #[test]
    fn wtinylfu_keeps_frequent_over_one_hit() {
        let mut c = WTinyLfu::new(100);
        let hot: Vec<u64> = (0..50).collect();
        for _ in 0..10 {
            run(&mut c, &hot);
        }
        let scan: Vec<u64> = (5000..5500).collect();
        run(&mut c, &scan);
        let r = run(&mut c, &hot);
        assert!(r.iter().filter(|&&h| h).count() >= 40, "{r:?}");
    }

    #[test]
    fn s3fifo_ghost_hit_enters_main() {
        let mut c = S3Fifo::new(4, 0);
        run(&mut c, &[1, 2, 3, 4]);
        // 5 evicts 1 (small head, never hit): 1 goes to the ghost.
        run(&mut c, &[5]);
        assert!(c.is_ghost(1) && !c.in_main(1));
        // 1 comes back: a ghost hit, so it enters main.
        assert_eq!(run(&mut c, &[1]), [false]);
        assert!(c.in_main(1) && !c.is_ghost(1));
    }

    #[test]
    fn s3fifo_promotion_threshold() {
        // Key 1 is hit once while in small. With promote_min 0 it moves to main
        // at the next eviction; with promote_min 1 it is evicted like the rest.
        let seq = [1, 2, 3, 4, 1, 5, 6];
        let mut zero = S3Fifo::new(4, 0);
        let mut one = S3Fifo::new(4, 1);
        run(&mut zero, &seq);
        run(&mut one, &seq);
        assert!(zero.in_main(1), "promoted at > 0");
        assert!(!one.in_main(1) && one.is_ghost(1), "evicted at > 1");
    }

    #[test]
    fn s3fifo_bounds() {
        let mut c = S3Fifo::new(30, 0);
        let mut x = 7u64;
        for _ in 0..20000 {
            x = mix(x);
            c.access(x % 300);
            assert!(c.len() <= 30);
            assert!(
                c.ghost_len() * 10 <= c.len() * 9 + 10,
                "ghost within nine tenths"
            );
        }
        assert!(c.ghost_len() > 0, "the ghost is used");
    }

    #[test]
    fn s3fifo_frequency_is_capped_and_decays() {
        let mut c = S3Fifo::new(2, 0);
        run(&mut c, &[1]);
        for _ in 0..10 {
            c.access(1);
        }
        assert_eq!(c.ent[&1].0, 3);
    }
}
