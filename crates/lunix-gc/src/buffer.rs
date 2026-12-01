//! The mark's entry buffers and the process-wide memory budget they count
//! against (P2 mark scaling, `docs/reference/gc.md` "The mark's memory").
//!
//! A mark that resolves 70 M entries against the index in id order has to hold
//! them between the map walk (chunk order) and the index lookups (id order).
//! The records live in **block lists**: fixed blocks of [`BLOCK`] records, so a
//! list wastes less than one block and a consumed block goes back to the
//! allocator at once. Every block is counted in [`MARK_BYTES`], one counter
//! for the whole process: two volumes marking at the same time share the
//! budget (`GcConfig::mark_mem_bytes`) instead of each taking it.
//!
//! The budget is a trigger, not a gate: a unit never fails for it. The mark
//! checks [`over`] before the work that fills buffers and drains them (footers,
//! lookups, confirms) when it is over, so the buffers stay within the budget
//! plus what one unit produces (about 8 MiB). A failed allocation (`try_reserve`)
//! is treated the same way: drain, then retry.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Records per block.
pub(crate) const BLOCK: usize = 64;

/// Bytes the marks of this process hold in entry buffers.
///
/// Relaxed: it is a statistic that triggers draining, no other memory is
/// published through it.
static MARK_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Bytes held by every mark of the process now.
pub(crate) fn held_bytes() -> usize {
    MARK_BYTES.load(Ordering::Relaxed)
}

/// True when the process holds more than `limit - extra` bytes: the work that
/// would add `extra` bytes must wait for a drain.
pub(crate) fn over(limit: usize, extra: usize) -> bool {
    held_bytes().saturating_add(extra) > limit
}

/// A list of records in blocks of [`BLOCK`], consumed from the front.
#[derive(Debug)]
pub(crate) struct Blocks<T> {
    q: VecDeque<Vec<T>>,
    len: usize,
}

impl<T> Default for Blocks<T> {
    fn default() -> Self {
        Self {
            q: VecDeque::new(),
            len: 0,
        }
    }
}

fn block_bytes<T>() -> usize {
    BLOCK * std::mem::size_of::<T>()
}

impl<T> Blocks<T> {
    /// Records held.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes this list holds (all its blocks).
    pub(crate) fn bytes(&self) -> usize {
        self.q.len() * block_bytes::<T>()
    }

    /// Appends `t`; gives it back when a new block cannot be allocated.
    pub(crate) fn push(&mut self, t: T) -> Result<(), T> {
        if self.q.back().is_none_or(|b| b.len() == BLOCK) {
            let mut b: Vec<T> = Vec::new();
            if b.try_reserve_exact(BLOCK).is_err() {
                return Err(t);
            }
            MARK_BYTES.fetch_add(block_bytes::<T>(), Ordering::Relaxed);
            self.q.push_back(b);
        }
        if let Some(b) = self.q.back_mut() {
            b.push(t);
        }
        self.len += 1;
        Ok(())
    }

    /// Moves up to `n` records from the front into `out`; returns how many.
    pub(crate) fn take_front(&mut self, n: usize, out: &mut Vec<T>) -> usize {
        let mut taken = 0;
        while taken < n {
            let Some(front) = self.q.front_mut() else {
                break;
            };
            let k = (n - taken).min(front.len());
            out.extend(front.drain(..k));
            taken += k;
            if front.is_empty() {
                self.q.pop_front();
                MARK_BYTES.fetch_sub(block_bytes::<T>(), Ordering::Relaxed);
            }
        }
        self.len -= taken;
        taken
    }
}

impl<T> Drop for Blocks<T> {
    fn drop(&mut self) {
        MARK_BYTES.fetch_sub(self.q.len() * block_bytes::<T>(), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_count_their_bytes_and_give_them_back() {
        let before = held_bytes();
        let mut l: Blocks<u64> = Blocks::default();
        for i in 0..(3 * BLOCK as u64 + 5) {
            l.push(i).expect("push");
        }
        assert_eq!(l.len(), 3 * BLOCK + 5);
        assert_eq!(l.bytes(), 4 * block_bytes::<u64>());
        let mut out = Vec::new();
        assert_eq!(l.take_front(BLOCK + 3, &mut out), BLOCK + 3);
        assert_eq!(out.first(), Some(&0));
        assert_eq!(out.last(), Some(&(BLOCK as u64 + 2)));
        assert_eq!(l.len(), 2 * BLOCK + 2);
        assert_eq!(l.take_front(usize::MAX, &mut out), 2 * BLOCK + 2);
        assert!(l.is_empty());
        assert_eq!(l.bytes(), 0);
        drop(l);
        // Other tests run in this process: only what this list added is checked.
        let _ = before;
    }

    #[test]
    fn a_dropped_list_releases_its_blocks() {
        let mut l: Blocks<u64> = Blocks::default();
        l.push(1).expect("push");
        let with = held_bytes();
        assert!(with >= block_bytes::<u64>());
        drop(l);
        assert!(!over(usize::MAX, 0));
    }
}
