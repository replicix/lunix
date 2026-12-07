//! Rule R4 (DESIGN 8.4 step 4, ADR-31) against the local rollback floor, the
//! `pins.max_epoch` check, and raising both after a verified attach.
//!
//! With a verified chain ([`Verified`]) and the floor of `state/pins`:
//!
//! - the tip is below the floor's height: [`ChainError::Rollback`];
//! - at that height with another hash: [`ChainError::Fork`];
//! - above it, the chain is walked back to the floor's height (every link
//!   authenticated, below the tip's `chain_floor` too, through the reader)
//!   and must reach the recorded hash, else `Fork`. A commit that is present
//!   and does not authenticate, decode or link is `Fork`; one that cannot be
//!   read at all (I/O, a refusal, a 5xx) is [`ChainError::Store`], never
//!   `Fork`; one that is **missing** cannot complete the walk;
//! - decided 2026-12-06 (maintainer, Q5, G4, FZ8): when the walk cannot
//!   complete below the tip's `chain_floor` because another tenure's GC
//!   deleted the commits, attach goes on with the notice
//!   [`FloorOutcome::FloorBelowRetained`] only if the commit at
//!   `chain_floor` carries an epoch above `pins.max_epoch` (another owner has
//!   held the volume since this host last verified it; honest A-B-A churn
//!   passes). If it does not, or a link that should exist is missing, the
//!   result is [`ChainError::ForkUnverifiable`]. Before granting the notice
//!   the commit at the floor's own height is read: if it still exists and is
//!   not the recorded one, that is a `Fork`.
//!
//! The walk itself is `lunix_iface::chain::hash_at_floor`, the function the
//! engine's recovery and `lunix-fsck` use; each site keeps its own mapping of
//! its causes.
//!
//! The pins are read **before** [`raise_pins`] and both checks use that
//! reading; floor and `max_epoch` are raised together, once, after R4 and the
//! epoch check pass, also when the lease step then fails. The `max_epoch` the
//! host later raises for its own claim (`Claimed::raise_pins`) is a second,
//! separate raise after the EPOCH is installed.

use lunix_format::local::RollbackFloor;
use lunix_format::CommitSeq;
use lunix_iface::chain::{hash_at_floor, FloorCause};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::ErrorKind;

use super::verify::Verified;
use super::ChainError;

/// What R4 found when it did not refuse.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FloorOutcome {
    /// No floor is recorded on this host (first attach): nothing to compare.
    NoFloor,
    /// The tip is the floor's commit, or descends from it.
    Passed,
    /// The floor's height is below the retained window and the walk cannot
    /// complete, but another owner has held the volume since: attach goes on.
    FloorBelowRetained {
        /// The floor's `max_commit_seq`.
        floor: CommitSeq,
        /// The tip's `chain_floor`.
        chain_floor: CommitSeq,
    },
}

/// The values to raise after a verified chain passed R4 and the epoch check.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PinRaise {
    floor: RollbackFloor,
    max_epoch: u64,
}

impl PinRaise {
    /// The values for a verified chain: the floor is its tip, `max_epoch` its
    /// newest epoch. The only constructor, so a caller cannot raise the pin
    /// above the chain (every attach would then be `EpochBelowPin`).
    pub fn for_chain(v: &Verified) -> Self {
        Self {
            floor: RollbackFloor {
                max_commit_seq: v.tip.seq,
                tip_hash: v.tip.hash,
            },
            max_epoch: v.tip_epoch().0,
        }
    }

    /// The floor to raise to: the verified tip.
    pub fn floor(&self) -> &RollbackFloor {
        &self.floor
    }

    /// The `max_epoch` to raise to: the chain's newest epoch.
    pub fn max_epoch(&self) -> u64 {
        self.max_epoch
    }
}

/// Both checks passed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AttachChecks {
    /// R4's outcome.
    pub outcome: FloorOutcome,
    /// What to raise now.
    pub raise: PinRaise,
}

/// R4 for a verified chain.
///
/// `pin_epoch` is `pins.max_epoch` as read before this attach.
///
/// # Errors
/// `Rollback`, `Fork`, `ForkUnverifiable`, `Store`.
pub fn check_floor(
    reader: &dyn CommitStore,
    codec: &dyn CommitCodec,
    volume_hash: &[u8; 32],
    v: &Verified,
    floor: Option<&RollbackFloor>,
    pin_epoch: u64,
) -> Result<FloorOutcome, ChainError> {
    let Some(f) = floor else {
        return Ok(FloorOutcome::NoFloor);
    };
    let fork = || ChainError::Fork {
        height: f.max_commit_seq,
    };
    if v.tip.seq < f.max_commit_seq {
        return Err(ChainError::Rollback {
            floor: f.max_commit_seq,
            tip: v.tip.seq,
        });
    }
    let cause = match hash_at_floor(reader, codec, &v.tip, f.max_commit_seq, Some(volume_hash)) {
        Ok(hash) if hash == f.tip_hash => return Ok(FloorOutcome::Passed),
        Ok(_) => return Err(fork()),
        Err(cause) => cause,
    };
    match cause {
        FloorCause::Missing { seq, .. } => below_retained(reader, codec, v, f, pin_epoch, seq),
        // A reader that failed, whatever kind its client gave the fault, says
        // nothing about the history: the remote reader's `Corrupt` is a
        // response fault (over the cap, a body of another length than
        // announced), never authenticated bytes. Only the codec and the chain
        // rule below produce evidence.
        FloorCause::Unreadable { source, .. } => {
            Err(ChainError::from_get("walk to the rollback floor", source))
        }
        FloorCause::BadCommit { seq, source } => {
            if matches!(source.kind(), ErrorKind::Auth | ErrorKind::Corrupt) {
                tracing::warn!(
                    floor = f.max_commit_seq.0,
                    tip = v.tip.seq.0,
                    seq = seq.0,
                    "a commit between the tip and the rollback floor does not authenticate"
                );
                Err(fork())
            } else {
                Err(ChainError::from_open(
                    "walk to the rollback floor",
                    seq,
                    source,
                ))
            }
        }
        FloorCause::BadLink { .. } | FloorCause::BadGenesis => {
            tracing::warn!(
                floor = f.max_commit_seq.0,
                tip = v.tip.seq.0,
                cause = ?cause,
                "a commit between the tip and the rollback floor does not link"
            );
            Err(fork())
        }
    }
}

/// The walk met a missing commit `missing`.
fn below_retained(
    reader: &dyn CommitStore,
    codec: &dyn CommitCodec,
    v: &Verified,
    f: &RollbackFloor,
    pin_epoch: u64,
    missing: CommitSeq,
) -> Result<FloorOutcome, ChainError> {
    let unverifiable = || ChainError::ForkUnverifiable {
        floor: f.max_commit_seq,
        tip: v.tip.seq,
    };
    // A link at or above chain_floor should exist: it was verified.
    if missing >= v.chain_floor || f.max_commit_seq >= v.chain_floor {
        return Err(unverifiable());
    }
    // The floor's own slot, if it survives, must be the recorded commit.
    match reader.get(f.max_commit_seq) {
        Ok(bytes) => {
            match codec.open_commit(f.max_commit_seq, &bytes) {
                Ok(_) => {}
                // Present and not authentic: the same evidence as on the walk.
                Err(e) if matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt) => {
                    return Err(ChainError::Fork {
                        height: f.max_commit_seq,
                    })
                }
                Err(e) => {
                    return Err(ChainError::from_open(
                        "open the floor's commit",
                        f.max_commit_seq,
                        e,
                    ))
                }
            }
            if codec.object_hash(&bytes) != f.tip_hash {
                return Err(ChainError::Fork {
                    height: f.max_commit_seq,
                });
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(ChainError::from_get("read the floor's commit", e)),
    }
    if v.chain_floor_common.epoch.0 > pin_epoch {
        Ok(FloorOutcome::FloorBelowRetained {
            floor: f.max_commit_seq,
            chain_floor: v.chain_floor,
        })
    } else {
        Err(unverifiable())
    }
}

/// The chain's newest epoch must not be below `pins.max_epoch`.
///
/// # Errors
/// [`ChainError::EpochBelowPin`].
pub fn check_epoch_pin(v: &Verified, pin_epoch: u64) -> Result<(), ChainError> {
    if v.tip_epoch().0 < pin_epoch {
        return Err(ChainError::EpochBelowPin {
            chain: v.tip_epoch(),
            pin: pin_epoch,
        });
    }
    Ok(())
}

/// R4, then the epoch pin; on success the values [`raise_pins`] writes.
///
/// # Errors
/// Those of [`check_floor`] and [`check_epoch_pin`].
pub fn attach_checks(
    reader: &dyn CommitStore,
    codec: &dyn CommitCodec,
    volume_hash: &[u8; 32],
    v: &Verified,
    floor: Option<&RollbackFloor>,
    pin_epoch: u64,
) -> Result<AttachChecks, ChainError> {
    let outcome = check_floor(reader, codec, volume_hash, v, floor, pin_epoch)?;
    check_epoch_pin(v, pin_epoch)?;
    Ok(AttachChecks {
        outcome,
        raise: PinRaise::for_chain(v),
    })
}

/// Raises the floor and `max_epoch` together, in one durable write
/// (`VolumeDir::raise_floor_and_epoch`): a crash leaves both or neither.
///
/// # Errors
/// [`ChainError::Store`] with the volume directory's error.
pub fn raise_pins(dir: &dyn VolumeDir, raise: &PinRaise) -> Result<(), ChainError> {
    dir.raise_floor_and_epoch(raise.floor(), raise.max_epoch())
        .map_err(|e| ChainError::store("raise the rollback floor and max_epoch", e))
}
