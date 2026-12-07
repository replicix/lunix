//! The walk of rule R4 below the verified part of a chain, as a pure function
//! over a commit reader (plan 02, M5; ADR-31).
//!
//! The engine's recovery, `lunix-fsck` and the bucket's attach (`lunix-sync`)
//! all ask the same question: starting from a commit whose authentication and
//! link are already known, does the chain reach the commit at the rollback
//! floor's height, and what is that commit's hash? They differ in what they
//! make of a failure, so this function returns the **cause** and each caller
//! keeps its own mapping (the engine: `Missing` is `ForkUnverifiable`, the
//! operator override applies; fsck: every cause but a hash mismatch is
//! `FORK_UNVERIFIABLE`; the bucket: the epoch condition of G4 on `Missing`).
//! Nothing here reads a clock, a file or the network by itself.

use crate::crypto::CommitCodec;
use crate::error::{Error, ErrorKind};
use crate::store::CommitStore;
use lunix_format::commit::{check_child, check_genesis, CommitKind, CommonHeader};
use lunix_format::CommitSeq;

/// A commit whose bytes were authenticated by the caller.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Link {
    /// Its `commit_seq`.
    pub seq: CommitSeq,
    /// Its common header.
    pub common: CommonHeader,
    /// BLAKE3-256 of its stored bytes.
    pub hash: [u8; 32],
}

/// Why the walk could not reach the floor's commit.
#[derive(Debug)]
pub enum FloorCause {
    /// The commit at `seq` does not exist (`NotFound`): deleted, never written.
    Missing {
        /// Its `commit_seq`.
        seq: CommitSeq,
        /// The reader's error.
        source: Error,
    },
    /// The reader failed for another reason than `NotFound`; look at
    /// `source.kind()`: `Io` and the kinds a remote reader adds (`Refused`,
    /// `Unsupported`, `Busy`, `Closed`) say nothing about the history.
    Unreadable {
        /// Its `commit_seq`.
        seq: CommitSeq,
        /// The reader's error.
        source: Error,
    },
    /// The commit at `seq` is present but does not authenticate or decode.
    BadCommit {
        /// Its `commit_seq`.
        seq: CommitSeq,
        /// The codec's error.
        source: Error,
    },
    /// The commit at `seq` is present and authentic but does not link to its
    /// child (`commit_seq`, `parent_hash`, `epoch`).
    BadLink {
        /// The parent's `commit_seq`.
        seq: CommitSeq,
    },
    /// The walk reached commit 0 and its `parent_hash` is not the volume hash.
    BadGenesis,
}

impl FloorCause {
    /// True for the causes that are positive evidence of another history (an
    /// authenticated or decoded object that breaks a rule), as opposed to a
    /// reader that failed. `Unreadable` counts only for `Corrupt` and `Auth`,
    /// the kinds a store reports for bad stored bytes; a refusal, an I/O error
    /// or an unsupported request is not evidence.
    pub fn is_evidence(&self) -> bool {
        match self {
            Self::BadLink { .. } | Self::BadGenesis => true,
            Self::BadCommit { source, .. } => is_bad_bytes(source.kind()),
            Self::Unreadable { source, .. } => is_bad_bytes(source.kind()),
            Self::Missing { .. } => false,
        }
    }
}

/// `Auth` and `Corrupt` are the only kinds that mean "these bytes are wrong".
fn is_bad_bytes(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Auth | ErrorKind::Corrupt)
}

/// Walks down from `from` to the commit at height `floor` and returns that
/// commit's hash. Every commit passed is read from `reader`, opened through
/// `codec` and linked to its child with the chain rule; when the walk ends at
/// commit 0 and `volume_hash` is given, the genesis rule is checked too.
///
/// The caller guarantees `from.seq >= floor`: a tip below the floor is a
/// rollback and is decided before this is called. `from.seq == floor` returns
/// `from.hash`.
///
/// # Errors
/// The [`FloorCause`] of the first commit that cannot be passed.
pub fn hash_at_floor(
    reader: &dyn CommitStore,
    codec: &dyn CommitCodec,
    from: &Link,
    floor: CommitSeq,
    volume_hash: Option<&[u8; 32]>,
) -> Result<[u8; 32], FloorCause> {
    debug_assert!(from.seq >= floor, "the caller decides a rollback first");
    let mut child = from.common;
    let mut seq = from.seq;
    let mut hash = from.hash;
    while seq > floor {
        let parent_seq = CommitSeq(seq.0 - 1);
        let bytes = match reader.get(parent_seq) {
            Ok(b) => b,
            Err(source) if source.kind() == ErrorKind::NotFound => {
                return Err(FloorCause::Missing {
                    seq: parent_seq,
                    source,
                })
            }
            Err(source) => {
                return Err(FloorCause::Unreadable {
                    seq: parent_seq,
                    source,
                })
            }
        };
        let parent =
            codec
                .open_commit(parent_seq, &bytes)
                .map_err(|source| FloorCause::BadCommit {
                    seq: parent_seq,
                    source,
                })?;
        let parent_hash = codec.object_hash(&bytes);
        if check_child(parent.common(), &parent_hash, &child).is_err() {
            return Err(FloorCause::BadLink { seq: parent_seq });
        }
        child = *parent.common();
        hash = parent_hash;
        seq = parent_seq;
    }
    if floor == CommitSeq(0) && seq == CommitSeq(0) {
        if let Some(vh) = volume_hash {
            if check_genesis(&child, vh).is_err() {
                return Err(FloorCause::BadGenesis);
            }
        }
    }
    Ok(hash)
}

/// The `chain_floor` a FULL commit must carry (spec: "the older of the last
/// `retain_last` FULL commits"; plan 02 M8 item 3), over a chain in which
/// EPOCH and CONFIG commits sit between the FULLs.
///
/// `kinds` is the history **newest first and starts with the commit being
/// judged** (the FULL about to be written, or the stored FULL fsck checks),
/// then every older commit down to the oldest one the caller can see. The
/// result is the `commit_seq` of the `retain_last`-th FULL of that sequence
/// (the first one counts as the 1st), or of the oldest FULL seen when fewer
/// exist. A `retain_last` of 0 is read as 1, as the engine's configuration
/// does.
///
/// The writer additionally takes the maximum with its parent FULL's stored
/// floor (a floor never decreases); that term is the caller's, because only
/// the caller knows the parent. A checker that sees only a window of the
/// history compares the stored floor with this value as a lower bound.
///
/// `None` when `kinds` holds no FULL, so a caller cannot take a floor from a
/// history it never judged.
pub fn expected_chain_floor(
    kinds: impl Iterator<Item = (CommitSeq, CommitKind)>,
    retain_last: u32,
) -> Option<CommitSeq> {
    let want = retain_last.max(1);
    let mut seen = 0u32;
    let mut oldest = None;
    for (seq, kind) in kinds {
        match kind {
            CommitKind::Full => {
                seen += 1;
                oldest = Some(seq);
                if seen == want {
                    break;
                }
            }
            CommitKind::Delta | CommitKind::Epoch | CommitKind::Config | CommitKind::Transfer => {}
        }
    }
    oldest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist(spec: &str) -> Vec<(CommitSeq, CommitKind)> {
        // One letter per commit from seq 0: F full, E epoch, C config.
        spec.chars()
            .enumerate()
            .map(|(i, c)| {
                let kind = match c {
                    'F' => CommitKind::Full,
                    'E' => CommitKind::Epoch,
                    'C' => CommitKind::Config,
                    other => panic!("bad kind letter {other}"),
                };
                (CommitSeq(i as u64), kind)
            })
            .collect()
    }

    fn floor(spec: &str, n: u32) -> Option<u64> {
        let h = hist(spec);
        expected_chain_floor(h.into_iter().rev(), n).map(|s| s.0)
    }

    #[test]
    fn all_fulls_is_the_phase_1_formula() {
        for n in 1..=5u32 {
            for len in 1..=9usize {
                let spec = "F".repeat(len);
                let tip = len as u64 - 1;
                let old = tip.saturating_sub(u64::from(n) - 1);
                assert_eq!(floor(&spec, n), Some(old), "n {n} len {len}");
            }
        }
    }

    #[test]
    fn control_commits_do_not_count() {
        // seq:  0 1 2 3 4 5 6
        //       F E F C F E F
        assert_eq!(floor("FEFCFEF", 1), Some(6));
        assert_eq!(floor("FEFCFEF", 2), Some(4));
        assert_eq!(floor("FEFCFEF", 3), Some(2));
        assert_eq!(floor("FEFCFEF", 4), Some(0));
        // Fewer FULLs than asked: the oldest one.
        assert_eq!(floor("FEFCFEF", 9), Some(0));
        assert_eq!(floor("FEEEEEF", 2), Some(0));
    }

    #[test]
    fn zero_is_read_as_one_and_no_full_is_none() {
        assert_eq!(floor("FEF", 0), Some(2));
        assert_eq!(floor("EC", 3), None);
        assert_eq!(expected_chain_floor(std::iter::empty(), 2), None);
    }
}
