//! The mark's entry buffers and the process-wide memory budget they count
//! against (P2 mark scaling, `docs/reference/gc.md` "The mark's memory").
//!
//! A mark that resolves 70 M entries against the index in id order has to hold
//! them between the map walk (chunk order) and the index lookups (id order).
//! The records live in **block lists**: fixed blocks of [`BLOCK`] records, so a
//! list wastes less than one block and a consumed block goes back to the
//! allocator at once. Every block is counted in one counter
//! for the whole process: two volumes marking at the same time share the
//! budget (`GcConfig::mark_mem_bytes`) instead of each taking it.
//!
//! The budget is a trigger, not a gate: a unit never fails for it. Each mark
//! holds at most its share of the bound (the bound divided by the marks that
//! exist, [`share`]): it checks its own bytes before the work that fills
//! buffers and drains them (footers, lookups, confirms) when it is over, so the
//! buffers stay within the budget plus what one unit produces (about 8 MiB per
//! mark). A block that cannot be allocated is not buffered: the entry is
//! resolved at once on the per-entry path.

use std::collections::VecDeque;

/// Records in a full block.
pub(crate) const BLOCK: usize = 64;

/// Records in the first block of a list: a list that holds one record (a
/// random layout puts a few entries of one walk unit into each of 68 000
/// segments) costs 112 bytes, not a full block. Blocks double up to [`BLOCK`].
const FIRST_BLOCK: usize = 2;

#[cfg(not(test))]
mod counter {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Bytes the marks of this process hold in entry buffers. Relaxed: a
    /// statistic, no other memory is published through it.
    static MARK_BYTES: AtomicUsize = AtomicUsize::new(0);
    /// Marks that exist (walking or draining) in this process.
    static MARKS: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn add(n: usize) {
        MARK_BYTES.fetch_add(n, Ordering::Relaxed);
    }
    pub(super) fn sub(n: usize) {
        MARK_BYTES.fetch_sub(n, Ordering::Relaxed);
    }
    pub(super) fn held() -> usize {
        MARK_BYTES.load(Ordering::Relaxed)
    }
    pub(super) fn marks_add(up: bool) {
        if up {
            MARKS.fetch_add(1, Ordering::Relaxed);
        } else {
            MARKS.fetch_sub(1, Ordering::Relaxed);
        }
    }
    pub(super) fn marks() -> usize {
        MARKS.load(Ordering::Relaxed)
    }
}

/// In the tests the counters are per thread: a test is one "process", so its
/// figures are exact and do not depend on the tests that run beside it.
#[cfg(test)]
mod counter {
    use std::cell::Cell;

    thread_local! {
        static MARK_BYTES: Cell<usize> = const { Cell::new(0) };
        static MARKS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn add(n: usize) {
        MARK_BYTES.with(|c| c.set(c.get() + n));
    }
    pub(super) fn sub(n: usize) {
        MARK_BYTES.with(|c| c.set(c.get() - n));
    }
    pub(super) fn held() -> usize {
        MARK_BYTES.with(Cell::get)
    }
    pub(super) fn marks_add(up: bool) {
        MARKS.with(|c| c.set(if up { c.get() + 1 } else { c.get() - 1 }));
    }
    pub(super) fn marks() -> usize {
        MARKS.with(Cell::get)
    }
}

/// Bytes held by every mark of the process now.
pub(crate) fn held_bytes() -> usize {
    counter::held()
}

/// A mark came into existence (`true`) or went (`false`).
pub(crate) fn mark_registered(up: bool) {
    counter::marks_add(up);
}

/// The share of `limit` one marking volume may hold: the bound divided by the
/// marks that exist. A volume under its share walks on whatever the others
/// hold (the shares add up to the bound); a volume over it drains.
pub(crate) fn share(limit: usize) -> usize {
    (limit / counter::marks().max(1)).max(1)
}

/// A list of records in blocks that grow from [`FIRST_BLOCK`] to [`BLOCK`]
/// records, consumed from the front.
#[derive(Debug)]
pub(crate) struct Blocks<T> {
    q: VecDeque<Vec<T>>,
    len: usize,
    bytes: usize,
}

impl<T> Default for Blocks<T> {
    fn default() -> Self {
        Self {
            q: VecDeque::new(),
            len: 0,
            bytes: 0,
        }
    }
}

fn cap_bytes<T>(v: &Vec<T>) -> usize {
    v.capacity() * std::mem::size_of::<T>()
}

impl<T> Blocks<T> {
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes this list holds (all its blocks).
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Appends `t`; returns the bytes of the block it had to add (0 when it
    /// fitted), or gives `t` back when the block cannot be allocated (best
    /// effort: the list and its map around it still abort on exhaustion).
    pub(crate) fn push(&mut self, t: T) -> Result<usize, T> {
        let mut added = 0;
        if self.q.back().is_none_or(|b| b.len() == b.capacity()) {
            let cap = self
                .q
                .back()
                .map_or(FIRST_BLOCK, |b| (b.capacity() * 2).min(BLOCK));
            let mut b: Vec<T> = Vec::new();
            if b.try_reserve_exact(cap).is_err() {
                return Err(t);
            }
            added = cap_bytes(&b);
            counter::add(added);
            self.bytes += added;
            self.q.push_back(b);
        }
        if let Some(b) = self.q.back_mut() {
            b.push(t);
        }
        self.len += 1;
        Ok(added)
    }

    /// Moves up to `n` records from the front into `out`; returns how many,
    /// and the bytes of the blocks it freed.
    pub(crate) fn take_front(&mut self, n: usize, out: &mut Vec<T>) -> (usize, usize) {
        let (mut taken, mut freed) = (0, 0);
        while taken < n {
            let Some(front) = self.q.front_mut() else {
                break;
            };
            let k = (n - taken).min(front.len());
            out.extend(front.drain(..k));
            taken += k;
            if front.is_empty() {
                let b = cap_bytes(front);
                self.q.pop_front();
                counter::sub(b);
                self.bytes -= b;
                freed += b;
            }
        }
        self.len -= taken;
        (taken, freed)
    }
}

impl<T> Drop for Blocks<T> {
    fn drop(&mut self) {
        counter::sub(self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_count_their_bytes_and_give_them_back() {
        assert_eq!(held_bytes(), 0, "per test thread");
        let mut l: Blocks<u64> = Blocks::default();
        let mut added = 0;
        for i in 0..200u64 {
            added += l.push(i).expect("push");
        }
        assert_eq!(l.len(), 200);
        assert_eq!(l.bytes(), added);
        assert_eq!(held_bytes(), added);
        let mut out = Vec::new();
        let (n, freed) = l.take_front(100, &mut out);
        assert_eq!(n, 100);
        assert_eq!(out[99], 99);
        assert_eq!(held_bytes(), added - freed);
        assert_eq!(l.bytes(), added - freed);
        let (_, freed2) = l.take_front(usize::MAX, &mut out);
        assert!(l.is_empty());
        assert_eq!(held_bytes(), added - freed - freed2);
        assert_eq!(l.bytes(), 0);
        assert_eq!(held_bytes(), 0);
    }

    #[test]
    fn a_dropped_list_releases_its_blocks() {
        assert_eq!(held_bytes(), 0);
        let mut l: Blocks<u64> = Blocks::default();
        for i in 0..100u64 {
            l.push(i).expect("push");
        }
        assert!(held_bytes() >= 100 * 8);
        drop(l);
        assert_eq!(held_bytes(), 0, "Drop gives every block back");
    }

    /// A list of one record costs a first block, not a full one: 68 000
    /// segments with a record each stay near their records.
    #[test]
    fn a_list_of_one_record_costs_a_small_block() {
        let mut lists: Vec<Blocks<[u8; 56]>> = (0..68_000).map(|_| Blocks::default()).collect();
        for l in &mut lists {
            l.push([0; 56]).expect("push");
        }
        let held = held_bytes();
        assert!(held <= 68_000 * 2 * 56, "{held} bytes for 68 000 records");
        drop(lists);
        assert_eq!(held_bytes(), 0);
    }

    #[test]
    fn the_share_divides_the_bound_by_the_marks() {
        assert_eq!(share(1 << 30), 1 << 30);
        mark_registered(true);
        mark_registered(true);
        assert_eq!(share(1 << 30), 1 << 29);
        mark_registered(false);
        mark_registered(false);
        assert_eq!(share(0), 1);
    }
}
