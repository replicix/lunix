//! Owner symmetry: two states that differ only by a renaming of the owners
//! have the same futures, so the depth-first checker may visit one of them.
//!
//! The representative is the smallest state over all permutations of the
//! owner indices. Owners that never ran are identical, so permuting them is
//! the identity and the unused slots of a two-owner run cost nothing but the
//! relabelling work.

use crate::state::{Commit, Lease, Owner, State, MAXO};

const PERMS: [[u8; MAXO]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];

fn map(perm: &[u8; MAXO], o: u8) -> u8 {
    perm.get(usize::from(o)).copied().unwrap_or(o)
}

fn commit(perm: &[u8; MAXO], c: &mut Option<Commit>) {
    if let Some(c) = c {
        c.owner = map(perm, c.owner);
    }
}

fn owner(perm: &[u8; MAXO], w: &mut Owner) {
    w.lchain.iter_mut().for_each(|c| commit(perm, c));
    if let Some((_, c)) = w.zp.as_mut() {
        c.owner = map(perm, c.owner);
    }
    if w.etag != 0 {
        w.etag = map(perm, w.etag - 1) + 1;
    }
}

fn lease(perm: &[u8; MAXO], l: &mut Lease) {
    l.owner = map(perm, l.owner);
    if l.etag != 0 {
        l.etag = map(perm, l.etag - 1) + 1;
    }
}

/// `s` with its owners renamed by `perm` (old index to new index).
pub fn relabel(s: &State, perm: &[u8; MAXO]) -> State {
    let mut n = *s;
    for (old, w) in (0u8..).zip(s.owners.iter()) {
        let mut w = *w;
        owner(perm, &mut w);
        if let Some(slot) = n.owners.get_mut(usize::from(map(perm, old))) {
            *slot = w;
        }
    }
    n.bucket.commits.iter_mut().for_each(|c| commit(perm, c));
    n.ghost.epoch_owners = (0u8..).zip(perm.iter()).fold(0, |acc, (old, new)| {
        if s.ghost.epoch_owners & (1 << old) != 0 {
            acc | (1 << new)
        } else {
            acc
        }
    });
    if let Some(l) = n.bucket.lease.as_mut() {
        lease(perm, l);
    }
    n
}

/// The representative of `s` under owner renaming.
pub fn representative(s: &State) -> State {
    PERMS.iter().map(|p| relabel(s, p)).min().unwrap_or(*s)
}
