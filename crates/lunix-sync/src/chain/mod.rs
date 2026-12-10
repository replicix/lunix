//! The commit chain on the bucket: tip discovery, verification and the EPOCH
//! write (plan 02, M5). This code decides who may write the next commit.
//!
//! | module | what |
//! |---|---|
//! | [`remote`] | [`RemoteCommitStore`]: a read-only `CommitStore` over the bucket |
//! | [`head`] | the advisory `head` object (FZ1): parse and publish |
//! | [`tip`] | tip discovery: hint, LIST, HEAD probe forward |
//! | [`verify`] | authentication and links from the tip to `chain_floor` |
//! | [`r4`] | R4 against the local floor, `pins.max_epoch`, raising both |
//! | [`claim`] | the EPOCH write (`EpochClaim`) and its outcomes |
//!
//! Everything is blocking code on [`lunix_s3::Backend`] (the façade): attach,
//! import and fsck run on control threads, and `CommitStore` is a sync trait.
//! Called from inside a runtime the façade answers `Refused`, which surfaces
//! here as [`ChainError::Store`].
//!
//! # What is never trusted
//!
//! `head` and LIST are hints: the tip is whatever the forward HEAD probe
//! finds, and every commit that matters is GET, authenticated through the
//! volume's `CommitCodec` and linked to its neighbours before it is used. A
//! read that fails for any reason other than "the bytes are wrong" is a
//! reader failure ([`ChainError::Store`]), never evidence about the history.
//!
//! # I12: the claimant's use of its chain
//!
//! From the lease CAS until its own EPOCH is confirmed, an owner may only
//! reconcile, publish a backlog and PUT its EPOCH. [`EpochConfirmed`] is the
//! proof of the last step: it is minted only by [`claim`], only after the
//! EPOCH of this instance's own seal was created (or found byte-equal) and
//! installed, and it names the volume and the lease epoch. A destructive entry
//! point of another module (mark, evict, commit delete, orphan delete, dedup)
//! takes `&EpochConfirmed` and calls [`EpochConfirmed::check`] with the live
//! [`AuthorityState`](lunix_iface::sync::AuthorityState).

pub mod claim;
pub mod head;
pub mod r4;
pub mod remote;
pub mod tip;
pub mod verify;

use lunix_format::commit::CommitKind;
use lunix_format::{CommitSeq, Epoch};
use lunix_iface::{Error, ErrorKind};

pub use claim::{
    ClaimError, ClaimPoints, Claimed, EpochClaim, EpochConfirmed, NoPoints, Occupants,
    ReconciledTip, TokenError, MAX_CLAIM_ROUNDS,
};
pub use head::{parse_head, publish_head};
pub use r4::{
    attach_checks, check_epoch_pin, check_floor, raise_pins, AttachChecks, FloorOutcome, PinRaise,
};
pub use remote::RemoteCommitStore;
pub use tip::{find_tip, HintUse, TipFound};
pub use verify::{discover_and_verify, refresh, verify_tip, Verified};

/// The largest commit object a GET accepts: the largest commit body
/// (`ObjectKind::Commit.max_body_len()`, 4 MiB) plus the envelope and the tag
/// or MAC of any form (at most 64 bytes).
pub const COMMIT_GET_CAP: u64 = (4 << 20) + 64;

/// Consecutive HEAD probes past the highest listed commit before discovery
/// gives up. A stale LIST is behind by a few commits; a store that keeps
/// answering "found" for a thousand slots in a row is not a store to trust.
pub const PROBE_MAX: u32 = 1024;

/// Why a chain operation failed. Variants that name a commit carry its
/// `commit_seq`.
#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    /// `commits/` is empty and slot 0 does not exist: no volume here.
    #[error("the bucket holds no commit")]
    NoCommits,
    /// The forward probe found [`PROBE_MAX`] commits in a row above `from`.
    #[error("tip discovery: more than {PROBE_MAX} commits above listed commit {}", from.0)]
    TipProbeExceeded {
        /// The highest commit the listing or the hint named.
        from: CommitSeq,
    },
    /// The commit discovery named as the tip answered 404 on its GET (a
    /// delete or a lagging store between the HEAD and the GET): discovery is
    /// run again, once.
    #[error("the discovered tip {} vanished before it was read", seq.0)]
    TipVanished {
        /// The commit.
        seq: CommitSeq,
    },
    /// A commit inside `[chain_floor .. tip]` does not exist: never a shorter
    /// chain.
    #[error("chain gap: commit {} inside the retained window does not exist", seq.0)]
    ChainGap {
        /// The missing commit.
        seq: CommitSeq,
    },
    /// A commit is present but its bytes do not authenticate or decode.
    #[error("commit {} does not authenticate: {source}", seq.0)]
    Unauthenticated {
        /// The commit.
        seq: CommitSeq,
        /// The codec's or reader's error.
        #[source]
        source: Error,
    },
    /// Authentic commits that do not link (`commit_seq`, `parent_hash`,
    /// `epoch`, genesis), or a malformed window.
    #[error("broken chain at commit {}: {why}", seq.0)]
    ChainBroken {
        /// The commit where the break was seen.
        seq: CommitSeq,
        /// Which rule.
        why: &'static str,
    },
    /// A TRANSFER commit sits in the window: authority moved and this phase
    /// cannot follow it.
    #[error("authority moved to {to:?} at commit {}", seq.0)]
    AuthorityMoved {
        /// The TRANSFER commit.
        seq: CommitSeq,
        /// The new authority backend.
        to: String,
    },
    /// A commit kind phase 2 does not write or read (DELTA).
    #[error("commit {} is of kind {kind:?}, which this version cannot read", seq.0)]
    Unsupported {
        /// The commit.
        seq: CommitSeq,
        /// Its kind.
        kind: CommitKind,
    },
    /// R4: the tip is below the local floor.
    #[error("rollback: the bucket tip {} is below the recorded floor {}", tip.0, floor.0)]
    Rollback {
        /// The floor's `max_commit_seq`.
        floor: CommitSeq,
        /// The verified tip.
        tip: CommitSeq,
    },
    /// R4: another commit at the floor's height, or a chain that does not
    /// pass through the recorded commit.
    #[error("fork: the chain does not pass through the commit recorded at height {}", height.0)]
    Fork {
        /// The floor's `max_commit_seq`.
        height: CommitSeq,
    },
    /// R4: the walk to the floor cannot be completed and the epoch condition
    /// of the G4 decision does not hold.
    #[error("fork unverifiable: the walk from tip {} to floor {} cannot be completed", tip.0, floor.0)]
    ForkUnverifiable {
        /// The floor's `max_commit_seq`.
        floor: CommitSeq,
        /// The verified tip.
        tip: CommitSeq,
    },
    /// The chain's newest epoch is below `pins.max_epoch`.
    #[error("the chain's epoch {} is below the pinned epoch {}", chain.0, pin)]
    EpochBelowPin {
        /// The tip's epoch.
        chain: Epoch,
        /// `pins.max_epoch`.
        pin: u64,
    },
    /// A read or write failed for a reason that says nothing about the
    /// history: I/O, a transient or permanent S3 failure, a refusal.
    #[error("{op}: {source}")]
    Store {
        /// What was attempted.
        op: &'static str,
        /// The reader's error.
        #[source]
        source: Error,
    },
}

impl ChainError {
    /// A reader failure.
    pub(crate) fn store(op: &'static str, source: Error) -> Self {
        Self::Store { op, source }
    }

    /// A failed open of commit `seq` through the codec: `Auth` and `Corrupt`
    /// are bad bytes, every other kind is a reader failure.
    pub(crate) fn from_open(op: &'static str, seq: CommitSeq, source: Error) -> Self {
        match source.kind() {
            ErrorKind::Auth | ErrorKind::Corrupt => Self::Unauthenticated { seq, source },
            _ => Self::store(op, source),
        }
    }

    /// A failed GET (404 handled by the caller). Whatever the kind, it says
    /// nothing about the history: the remote reader's `Corrupt` means "larger
    /// than the cap" or "a body of another length than announced", a fault of
    /// the response, not authenticated bytes.
    pub(crate) fn from_get(op: &'static str, source: Error) -> Self {
        Self::store(op, source)
    }
}
