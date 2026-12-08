//! Typed mount errors of [`Engine::open`](crate::Engine::open).

use lunix_format::{CommitSeq, Epoch};
use lunix_iface::Error;

/// Why a volume did not open. Every variant leaves the volume untouched
/// except where noted (the orphan sweep is idempotent and safe to repeat).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpenError {
    /// The volume has no commit at all (not even genesis).
    #[error("the volume has no commit")]
    NoCommit,
    /// The tip does not authenticate or decode. There is no automatic
    /// fallback (DESIGN §4.4): the repair is `lunix fsck --repair --truncate-tip`.
    #[error("tip commit {tip} does not authenticate: {source}")]
    TipUnauthenticated {
        /// The tip's `commit_seq`.
        tip: CommitSeq,
        /// What failed.
        #[source]
        source: Error,
    },
    /// A link of the retained chain is missing or broken.
    #[error("commit chain below tip {tip} is broken: {source}")]
    BrokenChain {
        /// The tip's `commit_seq`.
        tip: CommitSeq,
        /// What failed.
        #[source]
        source: Error,
    },
    /// No FULL commit lies at or below the chain tip: a chain tip may be an
    /// EPOCH or CONFIG commit, but only above a FULL (genesis is one).
    #[error("no FULL commit at or below the chain tip {tip}")]
    NoFullInWindow {
        /// The chain tip's `commit_seq`.
        tip: CommitSeq,
    },
    /// A commit the engine cannot replay lies between the chain tip and the
    /// newest FULL: only EPOCH and CONFIG commits do not change the map, so a
    /// DELTA or TRANSFER above the newest FULL is refused, not skipped.
    #[error("commit {seq} is a {kind:?} commit, which this engine does not replay")]
    UnsupportedCommit {
        /// The commit's `commit_seq`.
        seq: CommitSeq,
        /// Its kind.
        kind: lunix_format::commit::CommitKind,
    },
    /// R4: the tip is below the host's rollback floor.
    #[error("rollback: tip {tip} is below the recorded floor {floor}")]
    Rollback {
        /// The floor's `max_commit_seq`.
        floor: CommitSeq,
        /// The verified tip.
        tip: CommitSeq,
    },
    /// R4: the chain from the tip does not pass through the commit the floor
    /// recorded: at the floor's height there is another commit.
    #[error("fork: the commit at height {tip} is not the one the floor recorded")]
    Fork {
        /// The height compared (the floor's `max_commit_seq`).
        tip: CommitSeq,
    },
    /// R4 (ADR-31): the tip is above the floor but a commit on the chain from
    /// the tip back to the floor's height is missing, so a fork cannot be
    /// ruled out. Refused unless `EngineConfig::allow_unverifiable_fork`. A
    /// present commit that does not authenticate or link is `Fork`.
    #[error("fork unverifiable: the chain from tip {tip} back to the floor {floor} cannot be walked: {source}")]
    ForkUnverifiable {
        /// The floor's `max_commit_seq`.
        floor: CommitSeq,
        /// The verified tip.
        tip: CommitSeq,
        /// Why the walk failed.
        #[source]
        source: Error,
    },
    /// Journal recovery found damage or records beyond a gap and the volume
    /// was opened with `on_journal_damage = refuse`. Nothing was wiped.
    #[error("journal damage found and on_journal_damage = refuse")]
    JournalDamage,
    /// The authority's epoch cannot be written into an object id: ids carry
    /// 24 epoch bits and `2^24 - 1` is never minted (M5).
    #[error("authority epoch {epoch:?} does not fit an object id")]
    EpochExhausted {
        /// The authority's epoch.
        epoch: Epoch,
    },
    /// S-4: the authority's epoch is below the chain tip's, or (with a
    /// backend, that is a non-zero epoch) not above it: every attach of a
    /// backend volume holds a higher epoch than any commit it finds. Found
    /// here, not at the first cut after writes were journalled.
    #[error("authority epoch {authority:?} is not above the chain tip's {chain_tip:?}")]
    StaleEpoch {
        /// The authority's epoch.
        authority: Epoch,
        /// The chain tip's epoch.
        chain_tip: Epoch,
    },
    /// FZ6: the newest local CONFIG commit names a backend, but the authority
    /// is the epoch-0 one of a local volume. Opened that way the engine would
    /// raise the rollback floor at every commit and recreate the state no
    /// restart can leave (the floor above the commits the bucket holds).
    #[error("CONFIG commit {config} names a backend but the volume was opened without a lease")]
    BackendWithoutAuthority {
        /// The CONFIG commit's `commit_seq`.
        config: CommitSeq,
    },
    /// M-6: the volume has a backend (a non-zero authority epoch) but no
    /// unsynced-bytes source was given, so the gate could not hold `B_max`.
    #[error("the volume has a backend (epoch {epoch:?}) but no pressure source was given")]
    BackendWithoutPressure {
        /// The authority's epoch.
        epoch: Epoch,
    },
    /// The requested mode or mode change is not available in this phase
    /// (sync and write-through: phase 3; async to local with a backend:
    /// phase 5).
    #[error("not supported: {0}")]
    Unsupported(&'static str),
    /// A configuration value does not fit the volume.
    #[error("invalid engine configuration: {0}")]
    Config(&'static str),
    /// A store, journal, index or map failure.
    #[error(transparent)]
    Store(#[from] Error),
}
