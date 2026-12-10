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
//! One more input takes any case offline: a local chain that cannot open
//! (no FULL, or a commit missing between the newest local FULL's
//! `chain_floor` and the tip, as a crash in the middle of the window write
//! leaves it). Opening an engine on it would fail at `recover`.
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
    unopenable: bool,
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

    /// The local chain cannot open an engine: no FULL, or a gap above the
    /// newest FULL's `chain_floor`.
    pub fn local_unopenable(&self) -> bool {
        self.unopenable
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
    let above = |s: &CommitSeq| k.is_none_or(|k| *s > k);
    let s: Vec<CommitSeq> = remote.window.keys().copied().filter(above).collect();
    let mut l: Vec<CommitSeq> = seqs.iter().copied().filter(above).collect();

    if k.is_none() {
        if let Some(keep) = kept_config(local_store, codec, &seqs, below_config)? {
            l.retain(|x| *x != keep);
        }
    }

    let s_full = has_full(remote, codec, &s)?;
    let unopenable = local_unopenable(local_store, codec, &seqs)?;

    let case = match (k, s.is_empty(), l.is_empty()) {
        _ if unopenable || s_full || k.is_none() => offline_case(k, floor, &l),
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
        unopenable,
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

/// True when `recover` could not open the local chain: no FULL, or a commit
/// missing from the newest FULL's `chain_floor` to the tip. An empty store is
/// not asked (it has no common commit and goes offline anyway).
fn local_unopenable(
    local_store: &dyn CommitStore,
    codec: &dyn CommitCodec,
    seqs: &[CommitSeq],
) -> Result<bool, ReconcileError> {
    let Some(&tip) = seqs.last() else {
        return Ok(false);
    };
    let present: BTreeSet<CommitSeq> = seqs.iter().copied().collect();
    for &seq in seqs.iter().rev() {
        let bytes = local("read a local commit", local_store.get(seq))?;
        let commit = codec
            .open_commit(seq, &bytes)
            .map_err(|source| ReconcileError::Open { seq, source })?;
        if let Commit::Full(full) = commit {
            let from = full.chain_floor;
            let want = tip
                .0
                .checked_sub(from.0)
                .and_then(|d| d.checked_add(1))
                .and_then(|n| usize::try_from(n).ok());
            let have = present.range(from..=tip).count();
            return Ok(want != Some(have));
        }
    }
    Ok(true)
}
