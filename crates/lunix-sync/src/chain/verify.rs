//! Authentication and chain rules from the tip down to `chain_floor`.
//!
//! The chain is verified from the **newest FULL at or below the tip** (it
//! carries `chain_floor`) down to `chain_floor`: every commit opens through
//! the volume's `CommitCodec` (a commit that does not authenticate is a typed
//! error, never skipped, never a fallback to a lower commit), `commit_seq` is
//! contiguous, `parent_hash` equals `CommitCodec::object_hash` of the parent's
//! stored bytes, `epoch` does not decrease, and at floor 0 the genesis
//! `parent_hash` is the BLAKE3 of `volume`. A commit that is missing inside
//! `[chain_floor .. tip]` is [`ChainError::ChainGap`]. Commits below
//! `chain_floor` are not read here (holes there are legal).
//!
//! Order per commit: authenticate, then kind, then link. TRANSFER and DELTA
//! commits anywhere in the window are refused ([`ChainError::AuthorityMoved`],
//! [`ChainError::Unsupported`]): phase 2 writes neither, and the window is
//! what import and GC read names from.

use std::collections::BTreeMap;

use lunix_format::commit::{check_child, Commit, CommonHeader};
use lunix_format::{CommitSeq, Epoch};
use lunix_iface::chain::{hash_at_floor, FloorCause, Link};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::ErrorKind;

use super::remote::RemoteCommitStore;
use super::tip::{find_tip, probe_forward, TipFound};
use super::ChainError;

/// A chain that verified from its tip to `chain_floor`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Verified {
    /// The tip: height, header and hash of the bytes.
    pub tip: Link,
    /// The newest FULL at or below the tip.
    pub newest_full: CommitSeq,
    /// `chain_floor` of that FULL.
    pub chain_floor: CommitSeq,
    /// The header of the commit at `chain_floor`.
    pub chain_floor_common: CommonHeader,
    /// The stored bytes of every commit in `[chain_floor .. tip]`, as
    /// verified (import and reconcile refetch nothing).
    pub window: BTreeMap<CommitSeq, Vec<u8>>,
}

impl Verified {
    /// The tip's epoch: the chain's newest, since epochs never decrease.
    pub fn tip_epoch(&self) -> Epoch {
        self.tip.common.epoch
    }
}

fn policy(seq: CommitSeq, commit: &Commit) -> Result<(), ChainError> {
    match commit {
        Commit::Transfer(t) => Err(ChainError::AuthorityMoved {
            seq,
            to: t.to.clone(),
        }),
        Commit::Delta(_) => Err(ChainError::Unsupported {
            seq,
            kind: commit.kind(),
        }),
        Commit::Full(_) | Commit::Epoch(_) | Commit::Config(_) => Ok(()),
    }
}

/// A commit of the window: present (404 is a gap), authentic.
fn read_window_commit(
    store: &RemoteCommitStore,
    codec: &dyn CommitCodec,
    seq: CommitSeq,
) -> Result<(Commit, Vec<u8>), ChainError> {
    let bytes = match store.get(seq) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(ChainError::ChainGap { seq }),
        Err(e) => return Err(ChainError::from_get("read a commit", e)),
    };
    let commit = codec
        .open_commit(seq, &bytes)
        .map_err(|e| ChainError::from_open("open a commit", seq, e))?;
    store.remember(seq, &bytes);
    Ok((commit, bytes))
}

fn map_cause(cause: FloorCause) -> ChainError {
    match cause {
        FloorCause::Missing { seq, .. } => ChainError::ChainGap { seq },
        FloorCause::Unreadable { source, .. } => ChainError::from_get("read a commit", source),
        FloorCause::BadCommit { seq, source } => {
            ChainError::from_open("open a commit", seq, source)
        }
        FloorCause::BadLink { seq } => ChainError::ChainBroken {
            seq,
            why: "the commit does not link to its child",
        },
        FloorCause::BadGenesis => ChainError::ChainBroken {
            seq: CommitSeq(0),
            why: "genesis parent_hash is not the volume hash",
        },
    }
}

/// Verifies the chain from `tip` (which discovery found; not yet read) down
/// to the `chain_floor` of the newest FULL at or below it.
///
/// # Errors
/// [`ChainError::TipVanished`] when `tip` itself answers 404; otherwise as
/// described in the module documentation.
pub fn verify_tip(
    store: &RemoteCommitStore,
    codec: &dyn CommitCodec,
    volume_hash: &[u8; 32],
    tip: CommitSeq,
) -> Result<Verified, ChainError> {
    // The tip: a 404 here is a discovery fault, not a gap.
    let tip_bytes = match store.get(tip) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(ChainError::TipVanished { seq: tip })
        }
        Err(e) => return Err(ChainError::from_get("read the tip", e)),
    };
    let tip_commit = codec
        .open_commit(tip, &tip_bytes)
        .map_err(|e| ChainError::from_open("open the tip", tip, e))?;
    store.remember(tip, &tip_bytes);
    let tip_link = Link {
        seq: tip,
        common: *tip_commit.common(),
        hash: codec.object_hash(&tip_bytes),
    };

    // Down to the newest FULL.
    let mut cur = tip_link;
    let mut cur_commit = tip_commit;
    let newest_full = loop {
        policy(cur.seq, &cur_commit)?;
        if let Commit::Full(f) = &cur_commit {
            break f.clone();
        }
        let Some(parent_seq) = cur.seq.0.checked_sub(1).map(CommitSeq) else {
            return Err(ChainError::ChainBroken {
                seq: cur.seq,
                why: "no FULL commit at or below the tip",
            });
        };
        let (parent, parent_bytes) = read_window_commit(store, codec, parent_seq)?;
        let parent_hash = codec.object_hash(&parent_bytes);
        if check_child(parent.common(), &parent_hash, &cur.common).is_err() {
            return Err(ChainError::ChainBroken {
                seq: parent_seq,
                why: "the commit does not link to its child",
            });
        }
        cur = Link {
            seq: parent_seq,
            common: *parent.common(),
            hash: parent_hash,
        };
        cur_commit = parent;
    };
    let full_link = cur;
    let floor = newest_full.chain_floor;
    if floor > full_link.seq {
        return Err(ChainError::ChainBroken {
            seq: full_link.seq,
            why: "chain_floor is above the FULL that names it",
        });
    }

    // From that FULL down to chain_floor: the phase 1 walk.
    let at_floor =
        hash_at_floor(store, codec, &full_link, floor, Some(volume_hash)).map_err(map_cause)?;

    // The kind policy and the bytes of the whole window, from the cache.
    let mut window = BTreeMap::new();
    let mut floor_common = None;
    let mut seq = floor;
    loop {
        let (commit, bytes) = read_window_commit(store, codec, seq)?;
        policy(seq, &commit)?;
        if seq == floor {
            floor_common = Some(*commit.common());
            if codec.object_hash(&bytes) != at_floor {
                return Err(ChainError::ChainBroken {
                    seq,
                    why: "the commit at chain_floor changed while it was verified",
                });
            }
        }
        window.insert(seq, bytes);
        if seq == tip {
            break;
        }
        seq = seq.checked_add(1).map_err(|_| ChainError::ChainBroken {
            seq,
            why: "commit_seq overflows",
        })?;
    }
    let chain_floor_common = floor_common.ok_or(ChainError::ChainBroken {
        seq: floor,
        why: "the window is empty",
    })?;
    Ok(Verified {
        tip: tip_link,
        newest_full: full_link.seq,
        chain_floor: floor,
        chain_floor_common,
        window,
    })
}

/// Discovers the tip and verifies the chain. A tip that vanishes between the
/// probe and its GET is discovered once more.
///
/// # Errors
/// As [`find_tip`] and [`verify_tip`].
pub fn discover_and_verify(
    store: &RemoteCommitStore,
    codec: &dyn CommitCodec,
    volume_hash: &[u8; 32],
) -> Result<(TipFound, Verified), ChainError> {
    let first = find_tip(store)?;
    match verify_tip(store, codec, volume_hash, first.seq) {
        Ok(v) => Ok((first, v)),
        Err(ChainError::TipVanished { seq }) => {
            tracing::warn!(
                seq = seq.0,
                "the discovered tip vanished; discovering again"
            );
            let second = find_tip(store)?;
            verify_tip(store, codec, volume_hash, second.seq).map(|v| (second, v))
        }
        Err(e) => Err(e),
    }
}

/// Re-runs discovery after the lease was taken: the bucket may have grown
/// since `old` was verified. Probes forward from `old`'s tip, verifies the new
/// chain, and requires that `old`'s tip is still on it (when it is within the
/// new window). The caller applies R4 and raises the pins again.
///
/// # Errors
/// As [`verify_tip`]; [`ChainError::ChainBroken`] when the new chain does not
/// contain `old`'s tip.
pub fn refresh(
    store: &RemoteCommitStore,
    codec: &dyn CommitCodec,
    volume_hash: &[u8; 32],
    old: &Verified,
) -> Result<Verified, ChainError> {
    let (new_tip, _) = probe_forward(store, old.tip.seq)?;
    if new_tip == old.tip.seq {
        return Ok(old.clone());
    }
    let v = verify_tip(store, codec, volume_hash, new_tip)?;
    if let Some(bytes) = v.window.get(&old.tip.seq) {
        if codec.object_hash(bytes) != old.tip.hash {
            return Err(ChainError::ChainBroken {
                seq: old.tip.seq,
                why: "the chain no longer passes through the tip verified earlier",
            });
        }
    }
    Ok(v)
}
