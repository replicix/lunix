//! The case table: [`decide`] is a pure function of the two commit stores.
//!
//! # `k`
//!
//! `k` is the highest height `s`, from `min(local tip, bucket tip)` down to
//! `max(lowest local commit, chain_floor)`, where the object hash of the local
//! commit equals the object hash of the bucket's. One match suffices:
//! `parent_hash` links everything below it. **`k` never comes from the floor.**
//! With a backend the floor is the bucket's verified tip (raised at P1 and P3,
//! before the local store holds those commits), so it is not a fact about this
//! host's commits; `floor` is an input only to the label of a decision with no
//! common commit. A stale volume must never read as "the same".
//!
//! # The sets
//!
//! `S` is the bucket's commits above `k` (the whole window when `k` is
//! `None`). `L` is the local commits above `k`. When `k` is `None`, `L` is
//! **every local commit**, with no floor in the rule (the floor is already the
//! bucket tip when this runs, so a floor-based `L` would always be empty and
//! the commits this host never published would be deleted by local GC), except
//! the one local commit that is byte-equal to the bucket's newest CONFIG below
//! the floor and has nothing below it (a commit below it could not be set
//! aside tip-first without it).
//!
//! # The table
//!
//! | case | condition | path |
//! |---|---|---|
//! | (a) `Same` | `S` and `L` empty | online |
//! | (b) `Backlog` | `S` empty, `L` not | online |
//! | (c) `Adopt` | `S` not empty, no FULL in `S`, `L` empty | online |
//! | (d) `Diverged` / (e) `Stale` | a FULL in `S`, or `S` and `L` not empty, or `k` is `None` | offline |
//!
//! A local chain that cannot open (no FULL, or a commit missing between the
//! newest local FULL's `chain_floor` and the tip) is **not** a reason to go
//! offline: every state a crashed window write leaves is offline for another
//! reason already, so what remains is local damage, and discarding a journal
//! and a backlog for a missing file would make the tool the cause of the loss.
//! The decision reports it ([`Decision::local_chain`]); [`repair_local_chain`]
//! fills the holes at or below `k` from the verified window and decides again,
//! and anything it cannot fill is [`ReconcileError::LocalChainDamaged`] with
//! nothing changed.
//!
//! The same error stops a decision with no common commit when every local
//! commit is above the bucket's tip: the local copy of the published tip is
//! gone, and "set it all aside" would lose a backlog.
//!
//! The journal is not an input. It only decides what the offline steps find
//! to discard.

use std::collections::BTreeSet;

use lunix_format::commit::Commit;
use lunix_format::local::RollbackFloor;
use lunix_format::CommitSeq;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;

use super::ReconcileError;
use crate::chain::Verified;

/// The bucket's newest CONFIG when it lies below `chain_floor` (so the window
/// does not hold it): authentic, opened and not linked.
#[derive(Clone, Copy, Debug)]
pub struct BelowConfig<'a> {
    /// Its slot.
    pub seq: CommitSeq,
    /// Its stored bytes.
    pub bytes: &'a [u8],
}

/// Which row of the table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Case {
    /// (a): the same chain.
    Same,
    /// (b): the bucket is a prefix of the local chain: publish the rest.
    Backlog,
    /// (c): the bucket has control commits this host lacks: adopt them.
    Adopt,
    /// (d): commits on both sides above `k`, or no common commit and local
    /// commits to set aside. Offline.
    Diverged,
    /// (e): the local state is behind (or empty) with nothing local to set
    /// aside. Offline.
    Stale,
}

/// What [`decide`] found.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Decision {
    case: Case,
    k: Option<CommitSeq>,
    bucket_tip: CommitSeq,
    local_tip: Option<CommitSeq>,
    s: Vec<CommitSeq>,
    l: Vec<CommitSeq>,
    s_full: bool,
    chain: LocalChain,
}

/// Whether the local chain reaches from its tip to the `chain_floor` of its
/// newest FULL, which `recover` needs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LocalChain {
    /// Every commit from the newest FULL's `chain_floor` to the tip is there
    /// (or the store is empty).
    Sound,
    /// These heights between the newest FULL's `chain_floor` and the tip are
    /// missing, ascending.
    Holes(Vec<CommitSeq>),
    /// The store holds commits and no FULL.
    NoFull,
}

impl Decision {
    /// The row.
    pub fn case(&self) -> Case {
        self.case
    }

    /// The highest height where local and bucket bytes are equal.
    pub fn k(&self) -> Option<CommitSeq> {
        self.k
    }

    /// The verified bucket tip.
    pub fn bucket_tip(&self) -> CommitSeq {
        self.bucket_tip
    }

    /// The highest local commit, if any.
    pub fn local_tip(&self) -> Option<CommitSeq> {
        self.local_tip
    }

    /// The bucket commits above `k`, ascending.
    pub fn bucket_above(&self) -> &[CommitSeq] {
        &self.s
    }

    /// The local commits above `k` that are not this host's to keep,
    /// ascending (with `k = None`: every local commit but the kept CONFIG).
    pub fn local_above(&self) -> &[CommitSeq] {
        &self.l
    }

    /// The local commits to set aside, tip first (the order `set_aside`
    /// takes: it only moves the tip).
    pub fn aside(&self) -> Vec<CommitSeq> {
        if self.is_offline() {
            self.l.iter().rev().copied().collect()
        } else {
            Vec::new()
        }
    }

    /// A FULL is among the bucket commits above `k`.
    pub fn bucket_has_full(&self) -> bool {
        self.s_full
    }

    /// What the local chain looks like to `recover`.
    pub fn local_chain(&self) -> &LocalChain {
        &self.chain
    }

    /// The local chain cannot open an engine: no FULL, or a hole above the
    /// newest FULL's `chain_floor`. It does not change the case.
    pub fn local_unopenable(&self) -> bool {
        self.chain != LocalChain::Sound
    }

    /// Cases (d) and (e): the six offline steps, always.
    pub fn is_offline(&self) -> bool {
        matches!(self.case, Case::Diverged | Case::Stale)
    }
}

fn local<T>(op: &'static str, r: lunix_iface::Result<T>) -> Result<T, ReconcileError> {
    r.map_err(ReconcileError::local(op))
}

/// Decides, from the local commit store and the verified bucket window
/// alone, what attach reconcile does.
///
/// `floor` is the rollback floor as it is now; it does not change `k`, `S`
/// or `L` (see the module documentation) and only names the offline case with
/// no common commit: with no floor it is the plain stale case (e).
/// `below_config` is the bucket's newest CONFIG when the window does not hold
/// one. An empty local store is accepted: it decides offline.
///
/// # Errors
/// [`ReconcileError::Local`] for a failed read of the local store (including
/// a listed commit that cannot be read), [`ReconcileError::Open`] for a
/// commit the decision must open and cannot, [`ReconcileError::WindowHole`]
/// when the window misses a height.
pub fn decide(
    local_store: &dyn CommitStore,
    remote: &Verified,
    codec: &dyn CommitCodec,
    floor: Option<&RollbackFloor>,
    below_config: Option<&BelowConfig<'_>>,
) -> Result<Decision, ReconcileError> {
    let seqs: Vec<CommitSeq> = local("list the local commits", local_store.list())?
        .into_iter()
        .map(|c| c.seq)
        .collect();
    debug_assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "the listing is ascending"
    );
    let local_tip = seqs.last().copied();
    let bucket_tip = remote.tip.seq;

    let k = find_k(local_store, remote, codec, &seqs)?;
    if let (None, Some(&lowest)) = (k, seqs.first()) {
        // No common commit and every local commit above the bucket's tip: the
        // local copy of the published tip is gone. A pure backlog looks like
        // this, and setting it all aside would lose it.
        if lowest > bucket_tip {
            return Err(ReconcileError::LocalChainDamaged {
                seq: lowest,
                why: "every local commit is above the bucket's tip and the commit at the tip is not local",
            });
        }
    }
    let above = |s: &CommitSeq| k.is_none_or(|k| *s > k);
    let s: Vec<CommitSeq> = remote.window.keys().copied().filter(above).collect();
    let mut l: Vec<CommitSeq> = seqs.iter().copied().filter(above).collect();

    if k.is_none() {
        if let Some(keep) = kept_config(local_store, codec, &seqs, below_config)? {
            l.retain(|x| *x != keep);
        }
    }

    let s_full = has_full(remote, codec, &s)?;
    let chain = local_chain(local_store, codec, &seqs)?;

    let case = match (k, s.is_empty(), l.is_empty()) {
        _ if s_full || k.is_none() => offline_case(k, floor, &l),
        (_, true, true) => Case::Same,
        (_, true, false) => Case::Backlog,
        (_, false, true) => Case::Adopt,
        (_, false, false) => offline_case(k, floor, &l),
    };
    Ok(Decision {
        case,
        k,
        bucket_tip,
        local_tip,
        s,
        l,
        s_full,
        chain,
    })
}

/// (d) when there is something local to set aside, (e) when there is not, and
/// (e) for a host with no common commit and no floor (never attached): what it
/// holds is a copy of the bucket, not its data.
fn offline_case(k: Option<CommitSeq>, floor: Option<&RollbackFloor>, l: &[CommitSeq]) -> Case {
    if l.is_empty() || (k.is_none() && floor.is_none()) {
        Case::Stale
    } else {
        Case::Diverged
    }
}

/// The highest common height, searched over the local commits only.
fn find_k(
    local_store: &dyn CommitStore,
    remote: &Verified,
    codec: &dyn CommitCodec,
    seqs: &[CommitSeq],
) -> Result<Option<CommitSeq>, ReconcileError> {
    let (Some(&low), Some(&tip)) = (seqs.first(), seqs.last()) else {
        return Ok(None);
    };
    let hi = tip.min(remote.tip.seq);
    let lo = low.max(remote.chain_floor);
    for &s in seqs.iter().rev().filter(|s| (lo..=hi).contains(s)) {
        let theirs = remote
            .window
            .get(&s)
            .ok_or(ReconcileError::WindowHole { seq: s })?;
        let ours = local("read a local commit", local_store.get(s))?;
        if codec.object_hash(&ours) == codec.object_hash(theirs) {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

/// The local commit to leave in place when nothing is common: byte-equal to
/// the bucket's CONFIG below the floor, and the lowest local commit (anything
/// below it could not be set aside tip-first around it).
fn kept_config(
    local_store: &dyn CommitStore,
    codec: &dyn CommitCodec,
    seqs: &[CommitSeq],
    below: Option<&BelowConfig<'_>>,
) -> Result<Option<CommitSeq>, ReconcileError> {
    let Some(b) = below else {
        return Ok(None);
    };
    if seqs.first() != Some(&b.seq) {
        return Ok(None);
    }
    let ours = local("read a local commit", local_store.get(b.seq))?;
    Ok((codec.object_hash(&ours) == codec.object_hash(b.bytes)).then_some(b.seq))
}

/// A FULL among the bucket commits `s`.
fn has_full(
    remote: &Verified,
    codec: &dyn CommitCodec,
    s: &[CommitSeq],
) -> Result<bool, ReconcileError> {
    for seq in s {
        let bytes = remote
            .window
            .get(seq)
            .ok_or(ReconcileError::WindowHole { seq: *seq })?;
        let commit = codec
            .open_commit(*seq, bytes)
            .map_err(|source| ReconcileError::Open { seq: *seq, source })?;
        if matches!(commit, Commit::Full(_)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What `recover` would find: no FULL, or the heights missing from the newest
/// FULL's `chain_floor` to the tip. An empty store is sound (it has no common
/// commit and goes offline anyway).
fn local_chain(
    local_store: &dyn CommitStore,
    codec: &dyn CommitCodec,
    seqs: &[CommitSeq],
) -> Result<LocalChain, ReconcileError> {
    let Some(&tip) = seqs.last() else {
        return Ok(LocalChain::Sound);
    };
    let present: BTreeSet<CommitSeq> = seqs.iter().copied().collect();
    for &seq in seqs.iter().rev() {
        let bytes = local("read a local commit", local_store.get(seq))?;
        let commit = codec
            .open_commit(seq, &bytes)
            .map_err(|source| ReconcileError::Open { seq, source })?;
        if let Commit::Full(full) = commit {
            let holes: Vec<CommitSeq> = (full.chain_floor.0..=tip.0)
                .map(CommitSeq)
                .filter(|s| !present.contains(s))
                .collect();
            return Ok(if holes.is_empty() {
                LocalChain::Sound
            } else {
                LocalChain::Holes(holes)
            });
        }
    }
    Ok(LocalChain::NoFull)
}

/// Fills the holes of a local chain that is otherwise online ((a), (b), (c))
/// from the verified window, create-only, and decides again. Only heights at
/// or below `k` and inside the window are filled: they are the bucket's own
/// commits, linked to `k` by hash, so nothing is invented and nothing is
/// discarded.
///
/// Anything else (a hole above `k`, below the window, or a store with no
/// FULL) is [`ReconcileError::LocalChainDamaged`] and nothing has been
/// written. A decision that is offline is returned as it is: the offline
/// steps write the window themselves.
///
/// # Errors
/// [`ReconcileError::LocalChainDamaged`], and those of [`decide`].
pub fn repair_local_chain(
    local_store: &dyn CommitStore,
    remote: &Verified,
    codec: &dyn CommitCodec,
    floor: Option<&RollbackFloor>,
    below_config: Option<&BelowConfig<'_>>,
    decision: Decision,
) -> Result<Decision, ReconcileError> {
    if decision.is_offline() {
        return Ok(decision);
    }
    let holes = match decision.local_chain() {
        LocalChain::Sound => return Ok(decision),
        LocalChain::NoFull => {
            return Err(ReconcileError::LocalChainDamaged {
                seq: decision.local_tip().unwrap_or(CommitSeq(0)),
                why: "the local store has no FULL",
            })
        }
        LocalChain::Holes(h) => h.clone(),
    };
    let k = decision.k().ok_or(ReconcileError::LocalChainDamaged {
        seq: holes[0],
        why: "a hole and no common commit",
    })?;
    // Check every hole before writing any.
    let mut fill = Vec::new();
    for h in &holes {
        match remote.window.get(h) {
            Some(bytes) if *h <= k => fill.push((*h, bytes)),
            _ => {
                return Err(ReconcileError::LocalChainDamaged {
                    seq: *h,
                    why: "a missing local commit the verified window cannot supply",
                })
            }
        }
    }
    for (seq, bytes) in fill {
        local("refill a missing local commit", local_store.put(seq, bytes))?;
    }
    let again = decide(local_store, remote, codec, floor, below_config)?;
    if again.local_unopenable() && !again.is_offline() {
        return Err(ReconcileError::LocalChainDamaged {
            seq: holes[0],
            why: "the local chain still cannot open after the refill",
        });
    }
    Ok(again)
}
