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
use lunix_format::commit::{check_child, check_genesis, CommonHeader};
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
