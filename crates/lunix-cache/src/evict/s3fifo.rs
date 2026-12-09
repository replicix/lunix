//! S3-FIFO (Yang et al., SOSP 2023) in byte form: a small FIFO, a main FIFO
//! and a ghost queue of ids and sizes.
//!
//! All state is `BTreeMap` and the clock is a counter, so the same calls
//! always give the same victims (no `RandomState`, no time, no random).
//! Each queue is a `BTreeMap` from an insertion number to the key; an entry
//! holds its own number, so a removal from the middle costs `O(log n)` and
//! leaves no stale records behind.

use std::collections::BTreeMap;

use super::{Lane, Policy, Victim};
use crate::slab::Origin;

/// A small-queue head with a frequency above this goes to main (the plan's
/// rule; the tracesim spike used 1, the study measures both).
pub const PROMOTE_MIN: u8 = 0;

/// The frequency counter has two bits.
pub const FREQ_MAX: u8 = 3;

/// `small` is evicted from while `small * SMALL_DIV >= small + main`.
const SMALL_DIV: u128 = 10;

/// The ghost holds at most `GHOST_NUM / GHOST_DEN` of the tracked bytes. In
/// the paper's steady state main is 90 % of the cache, so this is "as many
/// entries as main holds".
const GHOST_NUM: u64 = 9;
const GHOST_DEN: u64 = 10;

#[derive(Clone, Copy, Debug)]
struct Slot {
    lane: Lane,
    freq: u8,
    bytes: u64,
    seq: u64,
}

#[derive(Clone, Copy, Debug)]
struct Ghost {
    bytes: u64,
    seq: u64,
}

/// S3-FIFO over keys of one granularity.
#[derive(Debug)]
pub struct S3Fifo<K> {
    index: BTreeMap<K, Slot>,
    small: BTreeMap<u64, K>,
    main: BTreeMap<u64, K>,
    ghost: BTreeMap<K, Ghost>,
    ghost_q: BTreeMap<u64, K>,
    small_bytes: u64,
    main_bytes: u64,
    ghost_bytes: u64,
    next_seq: u64,
}

impl<K: Copy + Ord> Default for S3Fifo<K> {
    fn default() -> Self {
        Self::new()
    }
}

fn take_seq(next: &mut u64) -> u64 {
    let s = *next;
    *next = s
        .checked_add(1)
        .expect("a u64 insertion counter cannot reach u64::MAX");
    s
}

impl<K: Copy + Ord> S3Fifo<K> {
    /// An empty policy.
    pub fn new() -> Self {
        Self {
            index: BTreeMap::new(),
            small: BTreeMap::new(),
            main: BTreeMap::new(),
            ghost: BTreeMap::new(),
            ghost_q: BTreeMap::new(),
            small_bytes: 0,
            main_bytes: 0,
            ghost_bytes: 0,
            next_seq: 0,
        }
    }

    /// The frequency of a tracked key (0 to [`FREQ_MAX`]).
    pub fn frequency(&self, k: &K) -> Option<u8> {
        self.index.get(k).map(|s| s.freq)
    }

    /// Whether the key is tracked as a resident entry.
    pub fn contains(&self, k: &K) -> bool {
        self.index.contains_key(k)
    }

    /// Whether the ghost remembers the key.
    pub fn ghost_contains(&self, k: &K) -> bool {
        self.ghost.contains_key(k)
    }

    /// Whether the key is tracked in the small queue.
    pub fn in_small(&self, k: &K) -> bool {
        self.index.get(k).is_some_and(|s| s.lane == Lane::Small)
    }

    /// Whether the key is tracked in the main queue.
    pub fn in_main(&self, k: &K) -> bool {
        self.index.get(k).is_some_and(|s| s.lane == Lane::Main)
    }

    /// Number of ghost records.
    pub fn ghost_len(&self) -> usize {
        self.ghost.len()
    }

    /// Sum of the sizes in the ghost.
    pub fn ghost_bytes(&self) -> u64 {
        self.ghost_bytes
    }

    /// Bytes in the small queue.
    pub fn small_bytes(&self) -> u64 {
        self.small_bytes
    }

    /// Bytes in the main queue.
    pub fn main_bytes(&self) -> u64 {
        self.main_bytes
    }

    /// The most ghost bytes allowed now: 9/10 of the tracked bytes.
    pub fn ghost_limit(&self) -> u64 {
        let t = self.small_bytes.saturating_add(self.main_bytes);
        // Exact floor(0.9 * t) without overflow.
        t / GHOST_DEN * GHOST_NUM + t % GHOST_DEN * GHOST_NUM / GHOST_DEN
    }

    fn bytes_of(&mut self, lane: Lane) -> &mut u64 {
        match lane {
            Lane::Small => &mut self.small_bytes,
            Lane::Main => &mut self.main_bytes,
        }
    }

    fn queue_of(&mut self, lane: Lane) -> &mut BTreeMap<u64, K> {
        match lane {
            Lane::Small => &mut self.small,
            Lane::Main => &mut self.main,
        }
    }

    /// Put a key at the tail of a lane (it must not be tracked).
    fn push(&mut self, k: K, lane: Lane, freq: u8, bytes: u64) {
        let seq = take_seq(&mut self.next_seq);
        self.queue_of(lane).insert(seq, k);
        let b = self.bytes_of(lane);
        *b = b.saturating_add(bytes);
        self.index.insert(
            k,
            Slot {
                lane,
                freq,
                bytes,
                seq,
            },
        );
    }

    fn drop_ghost(&mut self, k: &K) -> bool {
        match self.ghost.remove(k) {
            Some(g) => {
                self.ghost_q.remove(&g.seq);
                self.ghost_bytes = self.ghost_bytes.saturating_sub(g.bytes);
                true
            }
            None => false,
        }
    }

    fn trim_ghost(&mut self) {
        let limit = self.ghost_limit();
        while self.ghost_bytes > limit {
            let Some((_, k)) = self.ghost_q.pop_first() else {
                debug_assert!(false, "ghost bytes without a ghost record");
                self.ghost_bytes = 0;
                break;
            };
            if let Some(g) = self.ghost.remove(&k) {
                self.ghost_bytes = self.ghost_bytes.saturating_sub(g.bytes);
            }
        }
    }

    fn add_ghost(&mut self, k: K, bytes: u64) {
        self.drop_ghost(&k);
        let seq = take_seq(&mut self.next_seq);
        self.ghost.insert(k, Ghost { bytes, seq });
        self.ghost_q.insert(seq, k);
        self.ghost_bytes = self.ghost_bytes.saturating_add(bytes);
        self.trim_ghost();
    }

    fn evict_small(&mut self) -> Option<Victim<K>> {
        while let Some((_, k)) = self.small.pop_first() {
            let Some(slot) = self.index.get_mut(&k) else {
                debug_assert!(false, "small queue record without an entry");
                continue;
            };
            if slot.freq > PROMOTE_MIN {
                // Promotion never evicts from main: pressure decides how much
                // leaves, not a fixed capacity.
                let seq = take_seq(&mut self.next_seq);
                slot.lane = Lane::Main;
                slot.freq = 0;
                slot.seq = seq;
                self.small_bytes = self.small_bytes.saturating_sub(slot.bytes);
                self.main_bytes = self.main_bytes.saturating_add(slot.bytes);
                self.main.insert(seq, k);
                continue;
            }
            let slot = *slot;
            self.index.remove(&k);
            self.small_bytes = self.small_bytes.saturating_sub(slot.bytes);
            self.add_ghost(k, slot.bytes);
            return Some(Victim {
                key: k,
                bytes: slot.bytes,
                freq: slot.freq,
                lane: Lane::Small,
            });
        }
        None
    }

    fn evict_main(&mut self) -> Option<Victim<K>> {
        while let Some((_, k)) = self.main.pop_first() {
            let Some(slot) = self.index.get_mut(&k) else {
                debug_assert!(false, "main queue record without an entry");
                continue;
            };
            if slot.freq > 0 {
                let seq = take_seq(&mut self.next_seq);
                slot.freq -= 1;
                slot.seq = seq;
                self.main.insert(seq, k);
                continue;
            }
            let slot = *slot;
            self.index.remove(&k);
            self.main_bytes = self.main_bytes.saturating_sub(slot.bytes);
            // Fewer tracked bytes tighten the ghost bound.
            self.trim_ghost();
            return Some(Victim {
                key: k,
                bytes: slot.bytes,
                freq: 0,
                lane: Lane::Main,
            });
        }
        None
    }
}

impl<K: Copy + Ord + Send> Policy<K> for S3Fifo<K> {
    fn insert(&mut self, k: K, bytes: u64, origin: Origin) {
        let bytes = bytes.max(1);
        if let Some(slot) = self.index.get_mut(&k) {
            let old = slot.bytes;
            slot.bytes = bytes;
            slot.freq = slot.freq.saturating_add(1).min(FREQ_MAX);
            let lane = slot.lane;
            let b = self.bytes_of(lane);
            *b = b.saturating_sub(old).saturating_add(bytes);
            self.trim_ghost();
            return;
        }
        let lane = match origin {
            // A ghost hit goes to main and consumes the record.
            Origin::Demand if self.drop_ghost(&k) => Lane::Main,
            Origin::Demand | Origin::Prefetch => Lane::Small,
        };
        self.push(k, lane, 0, bytes);
    }

    fn touch(&mut self, k: &K) -> bool {
        match self.index.get_mut(k) {
            Some(slot) => {
                slot.freq = slot.freq.saturating_add(1).min(FREQ_MAX);
                true
            }
            None => false,
        }
    }

    fn evict(&mut self) -> Option<Victim<K>> {
        let total = u128::from(self.small_bytes) + u128::from(self.main_bytes);
        let from_small = !self.small.is_empty()
            && (self.main.is_empty() || u128::from(self.small_bytes) * SMALL_DIV >= total);
        if from_small {
            if let Some(v) = self.evict_small() {
                return Some(v);
            }
        }
        self.evict_main()
    }

    fn remove(&mut self, k: &K) -> bool {
        let had_ghost = self.drop_ghost(k);
        let Some(slot) = self.index.remove(k) else {
            if had_ghost {
                self.trim_ghost();
            }
            return false;
        };
        self.queue_of(slot.lane).remove(&slot.seq);
        let b = self.bytes_of(slot.lane);
        *b = b.saturating_sub(slot.bytes);
        // Fewer tracked bytes tighten the ghost bound.
        self.trim_ghost();
        true
    }

    fn requeue(&mut self, v: Victim<K>) {
        if self.index.contains_key(&v.key) {
            return;
        }
        self.drop_ghost(&v.key);
        self.push(v.key, v.lane, v.freq, v.bytes);
    }

    fn clear(&mut self) {
        *self = Self::new();
    }

    fn len(&self) -> usize {
        self.index.len()
    }

    fn bytes(&self) -> u64 {
        self.small_bytes.saturating_add(self.main_bytes)
    }
}
