//! S3-FIFO (Yang et al., SOSP 2023) in byte form: a small FIFO, a main FIFO
//! and a ghost queue of ids and sizes.
//!
//! Layout, chosen for memory (71 to 105 B per resident entry with the ghost
//! counted, depending on arena slack; see `policy_bytes_per_entry`):
//! - Residents live in a dense arena of nodes linked by `u32` indices into
//!   two intrusive lists (small, main), so a removal from the middle is
//!   O(1). One open-addressing table of `u32` node indices finds a key; the
//!   key itself is stored once, in its node.
//! - The ghost keeps a 64-bit fingerprint of the key and a `u32` size per
//!   record, in a FIFO ring, plus one table from fingerprint to ring
//!   position. A fingerprint collision (about 2^-64 per pair) can only send
//!   one demand insert to main instead of small: harmless.
//!
//! Determinism: no `RandomState`, no clock, no random. Fingerprints come
//! from `DefaultHasher::new()`, which has fixed keys within one build (not
//! across Rust releases: never persist or compare a fingerprint), and the
//! tables are never iterated for a decision.
//!
//! Sizes are held as `u32` (an entry or segment is far below 4 GiB); a larger
//! size is counted as `u32::MAX - 1` bytes.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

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

/// No node / empty table slot.
const NIL: u32 = u32::MAX;
/// A ghost ring record that was consumed (a ghost hit, a removal).
const DEAD: u32 = u32::MAX;
/// The largest size a record holds.
const MAX_BYTES: u64 = (u32::MAX - 1) as u64;
/// The ring is renumbered before its positions get near `NIL`.
const RING_RENUMBER_AT: u32 = 1 << 31;

fn clamp_bytes(bytes: u64) -> u32 {
    u32::try_from(bytes.clamp(1, MAX_BYTES)).expect("clamped to below u32::MAX")
}

fn ix(i: u32) -> usize {
    usize::try_from(i).expect("a u32 fits in usize")
}

fn fingerprint<K: Hash>(k: &K) -> u64 {
    let mut h = DefaultHasher::new();
    k.hash(&mut h);
    h.finish()
}

const FREE: u8 = 0x80;
const LANE_MAIN: u8 = 1;
const FREQ_SHIFT: u8 = 1;
const FREQ_MASK: u8 = 0b110;

#[derive(Clone, Copy, Debug)]
struct Node<K> {
    key: K,
    prev: u32,
    /// The next node in its list, or in the free list.
    next: u32,
    bytes: u32,
    /// Bit 0: lane (main), bits 1-2: frequency, bit 7: free.
    meta: u8,
}

impl<K> Node<K> {
    fn lane(&self) -> Lane {
        if self.meta & LANE_MAIN != 0 {
            Lane::Main
        } else {
            Lane::Small
        }
    }
    fn set_lane(&mut self, lane: Lane) {
        match lane {
            Lane::Small => self.meta &= !LANE_MAIN,
            Lane::Main => self.meta |= LANE_MAIN,
        }
    }
    fn freq(&self) -> u8 {
        (self.meta & FREQ_MASK) >> FREQ_SHIFT
    }
    fn set_freq(&mut self, f: u8) {
        self.meta = (self.meta & !FREQ_MASK) | ((f.min(FREQ_MAX)) << FREQ_SHIFT);
    }
}

#[derive(Clone, Copy, Debug)]
struct List {
    head: u32,
    tail: u32,
    bytes: u64,
}

impl List {
    const EMPTY: List = List {
        head: NIL,
        tail: NIL,
        bytes: 0,
    };
}

fn lane_ix(l: Lane) -> usize {
    match l {
        Lane::Small => 0,
        Lane::Main => 1,
    }
}

/// Open addressing with linear probing over `u32` values (a node index or a
/// ring position). It never stores keys: the caller says how to compare and
/// how to hash a stored value. Load stays at or below 3/4, so a probe always
/// meets an empty slot.
#[derive(Debug, Default)]
struct Table {
    slots: Vec<u32>,
    len: usize,
}

impl Table {
    fn home(&self, h: u64) -> usize {
        let mask = u64::try_from(self.slots.len() - 1).expect("table size fits u64");
        usize::try_from(h & mask).expect("a masked value fits usize")
    }

    fn find(&self, h: u64, mut eq: impl FnMut(u32) -> bool) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut i = self.home(h);
        loop {
            // `i` is masked: below `slots.len()`.
            let s = self.slots[i];
            if s == NIL {
                return None;
            }
            if eq(s) {
                return Some(i);
            }
            i = (i + 1) & mask;
        }
    }

    fn value(&self, pos: usize) -> u32 {
        self.slots[pos]
    }

    fn place(&mut self, h: u64, v: u32) {
        let mask = self.slots.len() - 1;
        let mut i = self.home(h);
        while self.slots[i] != NIL {
            i = (i + 1) & mask;
        }
        self.slots[i] = v;
    }

    /// Add `v` (not present). `rehash` hashes a stored value, for growth.
    fn insert(&mut self, h: u64, v: u32, rehash: impl Fn(u32) -> u64) {
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            let new_len = (self.slots.len() * 2).max(8);
            let old = std::mem::replace(&mut self.slots, vec![NIL; new_len]);
            for s in old.into_iter().filter(|s| *s != NIL) {
                self.place(rehash(s), s);
            }
        }
        self.place(h, v);
        self.len += 1;
    }

    /// Remove the value at `pos`, shifting later probes back (no tombstones).
    fn remove_at(&mut self, pos: usize, rehash: impl Fn(u32) -> u64) {
        let mask = self.slots.len() - 1;
        let mut i = pos;
        let mut j = pos;
        loop {
            self.slots[i] = NIL;
            loop {
                j = (j + 1) & mask;
                let s = self.slots[j];
                if s == NIL {
                    self.len -= 1;
                    return;
                }
                let k = self.home(rehash(s));
                // `k` cyclically in (i, j]: the value is already past its
                // hole and stays.
                let stays = if i <= j {
                    i < k && k <= j
                } else {
                    i < k || k <= j
                };
                if !stays {
                    self.slots[i] = s;
                    i = j;
                    break;
                }
            }
        }
    }
}

/// S3-FIFO over keys of one granularity.
#[derive(Debug)]
pub struct S3Fifo<K> {
    nodes: Vec<Node<K>>,
    free: u32,
    lists: [List; 2],
    index: Table,
    /// Ghost ring: fingerprints and sizes, oldest first. `ghost_head` is the
    /// position of the front record; a position `p` is at offset
    /// `p - ghost_head`.
    ghost_fp: VecDeque<u64>,
    ghost_sz: VecDeque<u32>,
    ghost_head: u32,
    ghost_tab: Table,
    ghost_bytes: u64,
}

impl<K: Copy + Ord + Hash> Default for S3Fifo<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Copy + Ord + Hash> S3Fifo<K> {
    /// An empty policy.
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            free: NIL,
            lists: [List::EMPTY; 2],
            index: Table::default(),
            ghost_fp: VecDeque::new(),
            ghost_sz: VecDeque::new(),
            ghost_head: 0,
            ghost_tab: Table::default(),
            ghost_bytes: 0,
        }
    }

    /// Forgets every tracked key `drop_it` names, ghost records included (as
    /// [`remove`](Policy::remove) does). One scan of the arena: the caller
    /// uses it for the keys of a deleted segment, which no pass would ever
    /// pop. Returns how many were tracked.
    pub fn remove_where(&mut self, mut drop_it: impl FnMut(&K) -> bool) -> usize
    where
        K: Send,
    {
        let dead: Vec<K> = self
            .nodes
            .iter()
            .filter(|n| n.meta & FREE == 0 && drop_it(&n.key))
            .map(|n| n.key)
            .collect();
        for k in &dead {
            Policy::remove(self, k);
        }
        dead.len()
    }

    /// Starts tracking `k` at the tail of the main queue with frequency 0
    /// (the restart rebuild: nothing is known of the heat, and a restarted
    /// cache evicts oldest first). A tracked key is left where it is.
    pub fn insert_main(&mut self, k: K, bytes: u64) {
        let fp = fingerprint(&k);
        if self.find(fp, &k).is_some() {
            return;
        }
        self.drop_ghost(fp);
        self.push(fp, k, Lane::Main, 0, clamp_bytes(bytes));
    }

    fn find(&self, fp: u64, k: &K) -> Option<(u32, usize)> {
        let pos = self.index.find(fp, |i| self.nodes[ix(i)].key == *k)?;
        Some((self.index.value(pos), pos))
    }

    /// The frequency of a tracked key (0 to [`FREQ_MAX`]).
    pub fn frequency(&self, k: &K) -> Option<u8> {
        let (i, _) = self.find(fingerprint(k), k)?;
        Some(self.nodes[ix(i)].freq())
    }

    /// Whether the key is tracked as a resident entry.
    pub fn contains(&self, k: &K) -> bool {
        self.find(fingerprint(k), k).is_some()
    }

    /// Whether the ghost remembers the key (by fingerprint).
    pub fn ghost_contains(&self, k: &K) -> bool {
        self.ghost_find(fingerprint(k)).is_some()
    }

    /// Whether the key is tracked in the small queue.
    pub fn in_small(&self, k: &K) -> bool {
        self.lane_of(k) == Some(Lane::Small)
    }

    /// Whether the key is tracked in the main queue.
    pub fn in_main(&self, k: &K) -> bool {
        self.lane_of(k) == Some(Lane::Main)
    }

    fn lane_of(&self, k: &K) -> Option<Lane> {
        let (i, _) = self.find(fingerprint(k), k)?;
        Some(self.nodes[ix(i)].lane())
    }

    /// Number of ghost records.
    pub fn ghost_len(&self) -> usize {
        self.ghost_tab.len
    }

    /// Sum of the sizes in the ghost.
    pub fn ghost_bytes(&self) -> u64 {
        self.ghost_bytes
    }

    /// Bytes in the small queue.
    pub fn small_bytes(&self) -> u64 {
        self.lists[0].bytes
    }

    /// Bytes in the main queue.
    pub fn main_bytes(&self) -> u64 {
        self.lists[1].bytes
    }

    /// The most ghost bytes allowed now: 9/10 of the tracked bytes.
    pub fn ghost_limit(&self) -> u64 {
        let t = self.lists[0].bytes.saturating_add(self.lists[1].bytes);
        // Exact floor(0.9 * t) without overflow.
        t / GHOST_DEN * GHOST_NUM + t % GHOST_DEN * GHOST_NUM / GHOST_DEN
    }

    // ---- arena and lists -------------------------------------------------

    fn alloc(&mut self, key: K, bytes: u32, lane: Lane, freq: u8) -> u32 {
        let mut node = Node {
            key,
            prev: NIL,
            next: NIL,
            bytes,
            meta: 0,
        };
        node.set_lane(lane);
        node.set_freq(freq);
        if self.free != NIL {
            let i = self.free;
            self.free = self.nodes[ix(i)].next;
            self.nodes[ix(i)] = node;
            return i;
        }
        let i = u32::try_from(self.nodes.len()).expect("fewer than 2^32 nodes");
        assert!(i != NIL, "the node arena is full");
        self.nodes.push(node);
        i
    }

    fn link_tail(&mut self, i: u32) {
        let (lane, bytes) = {
            let n = &self.nodes[ix(i)];
            (n.lane(), n.bytes)
        };
        let list = &mut self.lists[lane_ix(lane)];
        let tail = list.tail;
        list.tail = i;
        if tail == NIL {
            list.head = i;
        }
        list.bytes = list.bytes.saturating_add(u64::from(bytes));
        self.nodes[ix(i)].prev = tail;
        self.nodes[ix(i)].next = NIL;
        if tail != NIL {
            self.nodes[ix(tail)].next = i;
        }
    }

    fn unlink(&mut self, i: u32) {
        let (lane, bytes, prev, next) = {
            let n = &self.nodes[ix(i)];
            (n.lane(), n.bytes, n.prev, n.next)
        };
        let list = &mut self.lists[lane_ix(lane)];
        list.bytes = list.bytes.saturating_sub(u64::from(bytes));
        if prev == NIL {
            list.head = next;
        } else {
            self.nodes[ix(prev)].next = next;
        }
        let list = &mut self.lists[lane_ix(lane)];
        if next == NIL {
            list.tail = prev;
        } else {
            self.nodes[ix(next)].prev = prev;
        }
    }

    /// A new resident at the tail of `lane`.
    fn push(&mut self, fp: u64, key: K, lane: Lane, freq: u8, bytes: u32) {
        let i = self.alloc(key, bytes, lane, freq);
        self.link_tail(i);
        let nodes = &self.nodes;
        self.index.insert(fp, i, |s| fingerprint(&nodes[ix(s)].key));
    }

    /// Forget a resident (unlink, drop from the table, free the node).
    fn drop_node(&mut self, fp: u64, i: u32) {
        self.unlink(i);
        let pos = self
            .index
            .find(fp, |s| s == i)
            .expect("a linked node is in the index");
        let nodes = &self.nodes;
        self.index
            .remove_at(pos, |s| fingerprint(&nodes[ix(s)].key));
        let n = &mut self.nodes[ix(i)];
        n.meta = FREE;
        n.next = self.free;
        self.free = i;
    }

    // ---- ghost -----------------------------------------------------------

    fn ghost_find(&self, fp: u64) -> Option<usize> {
        self.ghost_tab
            .find(fp, |p| self.ghost_fp[ix(p - self.ghost_head)] == fp)
    }

    /// Consume the record of `fp`. True: there was one.
    fn drop_ghost(&mut self, fp: u64) -> bool {
        let Some(pos) = self.ghost_find(fp) else {
            return false;
        };
        let off = ix(self.ghost_tab.value(pos) - self.ghost_head);
        let sz = std::mem::replace(&mut self.ghost_sz[off], DEAD);
        self.ghost_bytes = self.ghost_bytes.saturating_sub(u64::from(sz));
        let (fps, head) = (&self.ghost_fp, self.ghost_head);
        self.ghost_tab.remove_at(pos, |p| fps[ix(p - head)]);
        true
    }

    fn trim_ghost(&mut self) {
        let limit = self.ghost_limit();
        while self.ghost_bytes > limit {
            let (Some(&fp), Some(&sz)) = (self.ghost_fp.front(), self.ghost_sz.front()) else {
                debug_assert!(false, "ghost bytes without a ghost record");
                self.ghost_bytes = 0;
                break;
            };
            if sz != DEAD {
                let head = self.ghost_head;
                let pos = self
                    .ghost_tab
                    .find(fp, |p| p == head)
                    .expect("a live ring record is in the table");
                let (fps, head) = (&self.ghost_fp, self.ghost_head);
                self.ghost_tab.remove_at(pos, |p| fps[ix(p - head)]);
                self.ghost_bytes = self.ghost_bytes.saturating_sub(u64::from(sz));
            }
            self.pop_ghost_front();
        }
        // Consumed records at the front only cost memory.
        while self.ghost_sz.front() == Some(&DEAD) {
            self.pop_ghost_front();
        }
    }

    fn pop_ghost_front(&mut self) {
        self.ghost_fp.pop_front();
        self.ghost_sz.pop_front();
        self.ghost_head += 1;
    }

    fn add_ghost(&mut self, fp: u64, bytes: u32) {
        self.drop_ghost(fp);
        let off = u32::try_from(self.ghost_fp.len()).expect("ring below 2^32");
        let pos = self.ghost_head + off;
        self.ghost_fp.push_back(fp);
        self.ghost_sz.push_back(bytes);
        let (fps, head) = (&self.ghost_fp, self.ghost_head);
        self.ghost_tab.insert(fp, pos, |p| fps[ix(p - head)]);
        self.ghost_bytes = self.ghost_bytes.saturating_add(u64::from(bytes));
        self.trim_ghost();
        if self.ghost_fp.len() > 2 * self.ghost_tab.len + 64 || self.ghost_head >= RING_RENUMBER_AT
        {
            self.renumber_ghost();
        }
    }

    /// Drop consumed records and number the ring from 0 again.
    fn renumber_ghost(&mut self) {
        let mut fps = VecDeque::with_capacity(self.ghost_tab.len);
        let mut szs = VecDeque::with_capacity(self.ghost_tab.len);
        for (fp, sz) in self.ghost_fp.iter().zip(&self.ghost_sz) {
            if *sz != DEAD {
                fps.push_back(*fp);
                szs.push_back(*sz);
            }
        }
        let mut tab = Table::default();
        for (p, fp) in fps.iter().enumerate() {
            let p = u32::try_from(p).expect("ring below 2^32");
            tab.insert(*fp, p, |q| fps[ix(q)]);
        }
        self.ghost_fp = fps;
        self.ghost_sz = szs;
        self.ghost_head = 0;
        self.ghost_tab = tab;
    }

    // ---- eviction --------------------------------------------------------

    fn evict_small(&mut self) -> Option<Victim<K>> {
        loop {
            let i = self.lists[0].head;
            if i == NIL {
                return None;
            }
            let n = self.nodes[ix(i)];
            if n.freq() > PROMOTE_MIN {
                // Promotion never evicts from main: pressure decides how much
                // leaves, not a fixed capacity.
                self.unlink(i);
                let n = &mut self.nodes[ix(i)];
                n.set_lane(Lane::Main);
                n.set_freq(0);
                self.link_tail(i);
                continue;
            }
            let fp = fingerprint(&n.key);
            self.drop_node(fp, i);
            self.add_ghost(fp, n.bytes);
            return Some(Victim {
                key: n.key,
                bytes: u64::from(n.bytes),
                freq: n.freq(),
                lane: Lane::Small,
            });
        }
    }

    fn evict_main(&mut self) -> Option<Victim<K>> {
        loop {
            let i = self.lists[1].head;
            if i == NIL {
                return None;
            }
            let n = self.nodes[ix(i)];
            if n.freq() > 0 {
                self.unlink(i);
                let m = &mut self.nodes[ix(i)];
                m.set_freq(n.freq() - 1);
                self.link_tail(i);
                continue;
            }
            self.drop_node(fingerprint(&n.key), i);
            // Fewer tracked bytes tighten the ghost bound.
            self.trim_ghost();
            return Some(Victim {
                key: n.key,
                bytes: u64::from(n.bytes),
                freq: 0,
                lane: Lane::Main,
            });
        }
    }
}

impl<K: Copy + Ord + Hash + Send> Policy<K> for S3Fifo<K> {
    fn insert(&mut self, k: K, bytes: u64, origin: Origin) {
        let bytes = clamp_bytes(bytes);
        let fp = fingerprint(&k);
        if let Some((i, _)) = self.find(fp, &k) {
            // Already tracked: a hit with a new size, same place in the queue.
            let n = &mut self.nodes[ix(i)];
            let (old, lane) = (n.bytes, n.lane());
            n.bytes = bytes;
            n.set_freq(n.freq().saturating_add(1));
            let b = &mut self.lists[lane_ix(lane)].bytes;
            *b = b
                .saturating_sub(u64::from(old))
                .saturating_add(u64::from(bytes));
            self.trim_ghost();
            return;
        }
        let lane = match origin {
            // A ghost hit goes to main and consumes the record.
            Origin::Demand if self.drop_ghost(fp) => Lane::Main,
            Origin::Demand | Origin::Prefetch => Lane::Small,
        };
        self.push(fp, k, lane, 0, bytes);
    }

    fn touch(&mut self, k: &K) -> bool {
        match self.find(fingerprint(k), k) {
            Some((i, _)) => {
                let n = &mut self.nodes[ix(i)];
                n.set_freq(n.freq().saturating_add(1));
                true
            }
            None => false,
        }
    }

    fn evict(&mut self) -> Option<Victim<K>> {
        let (small, main) = (self.lists[0].bytes, self.lists[1].bytes);
        let total = u128::from(small) + u128::from(main);
        let from_small = self.lists[0].head != NIL
            && (self.lists[1].head == NIL || u128::from(small) * SMALL_DIV >= total);
        if from_small {
            if let Some(v) = self.evict_small() {
                return Some(v);
            }
        }
        self.evict_main()
    }

    fn remove(&mut self, k: &K) -> bool {
        let fp = fingerprint(k);
        let had_ghost = self.drop_ghost(fp);
        let Some((i, _)) = self.find(fp, k) else {
            if had_ghost {
                self.trim_ghost();
            }
            return false;
        };
        self.drop_node(fp, i);
        // Fewer tracked bytes tighten the ghost bound.
        self.trim_ghost();
        true
    }

    fn requeue(&mut self, v: Victim<K>) {
        let fp = fingerprint(&v.key);
        if self.find(fp, &v.key).is_some() {
            return;
        }
        self.drop_ghost(fp);
        self.push(fp, v.key, v.lane, v.freq, clamp_bytes(v.bytes));
    }

    fn clear(&mut self) {
        *self = Self::new();
    }

    fn len(&self) -> usize {
        self.index.len
    }

    fn bytes(&self) -> u64 {
        self.lists[0].bytes.saturating_add(self.lists[1].bytes)
    }
}
