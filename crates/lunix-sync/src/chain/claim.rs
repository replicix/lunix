//! The EPOCH write (DESIGN 8.4 step 6): the first commit of an attach.
//!
//! [`EpochClaim::claim`] takes the slot from the **reconciled** tip
//! ([`ReconciledTip`], after any backlog was published: attach reconcile, M13
//! and M7), never from the bucket tip alone. It seals an EPOCH commit at
//! `slot = tip + 1` through [`ControlCommits::seal`], creates it on the bucket
//! with `put_create` on the flush lane, and only then writes the same bytes
//! locally with [`ControlCommits::install`]. Bytes are never re-sealed inside
//! an attach: the first seal of a slot is kept and every retry of the PUT
//! carries it.
//!
//! Outcomes of the PUT:
//!
//! | outcome | result |
//! |---|---|
//! | created | install, success |
//! | 412, occupant byte-equal to ours (a retried or timed-out PUT that landed, read back, rule 11; the claim nonce makes this proof in every mode) | install, success |
//! | 412, occupant authentic, a child of the tip, kind TRANSFER | [`ClaimError::AuthorityMoved`] |
//! | 412, occupant kind DELTA | [`ClaimError::Unsupported`] |
//! | 412, occupant epoch equal or higher, not ours | [`ClaimError::Fenced`] |
//! | 412, lower-epoch EPOCH or CONFIG | [`Occupants::Adopt`]: `adopt`, advance the tip, next slot; [`Occupants::Reconcile`]: [`ClaimError::NeedsReconcile`], nothing adopted |
//! | 412, lower-epoch FULL | [`ClaimError::NeedsReconcile`] (the caller runs reconcile (d) or (e) and calls `claim` again) |
//! | 412, occupant not a child of the tip, or not authentic | [`ClaimError::OccupantNotChild`], [`ClaimError::OccupantUnauthenticated`] |
//! | timeout, 5xx, 409 that outlasts its retries, a lost response | [`ClaimError::Ambiguous`]: nothing installed, the first bytes kept |
//! | lease epoch at `2^24 - 1` | [`ClaimError::EpochExhausted`], before any request |
//!
//! Every PUT attempt (the ambiguous ones and a retry after a vanished
//! occupant included) is one round; at most [`MAX_CLAIM_ROUNDS`] per attach,
//! never reset by `NeedsReconcile`, then [`ClaimError::ClaimStarved`]. After
//! an `Ambiguous` the only legal next call is `claim` with the **same** tip: a
//! reconcile in between would meet our own landed EPOCH as an equal-epoch rival
//! and fence itself.
//!
//! # I12
//!
//! Until the token returned in [`Claimed`] exists, the chain is used only for
//! the reconcile, the backlog publish and this PUT. See [`EpochConfirmed`].

use bytes::Bytes;
use lunix_format::commit::{check_child, Commit, CommonHeader};
use lunix_format::local::RollbackFloor;
use lunix_format::paths;
use lunix_format::{CommitSeq, Epoch, ObjId, VolumeUuid};
use lunix_iface::chain::Link;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::VolumeDir;
use lunix_iface::sync::{
    AuthorityState, ControlCommits, ControlHold, ControlKind, FenceState, SealedControl,
};
use lunix_iface::{Error, ErrorKind};
use lunix_s3::{is_transient, Backend, Created, Lane};

use super::COMMIT_GET_CAP;

/// PUT attempts one attach may spend on the claim.
pub const MAX_CLAIM_ROUNDS: u32 = 16;

/// Hook points of the claim, for tests that restart at each durable step
/// (the process-level `crashpoint!` of the same names is compiled out unless
/// the `crashpoints` feature is on). An `Err` aborts the claim as if the
/// process had died there.
pub trait ClaimPoints {
    /// Called at the named point; `Err` aborts the claim.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<(), Error>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoPoints;

impl ClaimPoints for NoPoints {
    fn hit(&self, _name: &'static str) -> Result<(), Error> {
        Ok(())
    }
}

/// The tip of the chain after attach reconcile: the local chain and the
/// bucket's agree on it, any backlog is published. Constructing one is a
/// promise of the caller; `ControlCommits::seal` refuses a slot that is not
/// the local tip plus 1, which is the real guard against a bare bucket tip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ReconciledTip(Link);

impl ReconciledTip {
    /// The reconciled tip.
    pub fn new(seq: CommitSeq, common: CommonHeader, hash: [u8; 32]) -> Self {
        Self(Link { seq, common, hash })
    }

    /// The tip as a link.
    pub fn link(&self) -> &Link {
        &self.0
    }
}

/// Why a claim stopped.
#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    /// The lease epoch is `2^24 - 1`: no further object ids can be named.
    #[error("epoch {} is exhausted", epoch.0)]
    EpochExhausted {
        /// The lease epoch.
        epoch: Epoch,
    },
    /// [`MAX_CLAIM_ROUNDS`] PUT attempts were spent.
    #[error("the EPOCH claim was starved after {rounds} rounds")]
    ClaimStarved {
        /// Rounds spent.
        rounds: u32,
    },
    /// Another commit of an equal or higher epoch holds the slot: we lost.
    /// `observed_epoch == ours` means a rival with the same epoch (the caller
    /// acquires again); higher means this owner is superseded and stops.
    #[error("fenced: the slot is held by epoch {}", observed_epoch.0)]
    Fenced {
        /// The occupant's epoch.
        observed_epoch: Epoch,
    },
    /// A TRANSFER commit holds the slot: authority moved, phase 2 cannot
    /// follow.
    #[error("authority moved to {to:?} (commit {})", slot.0)]
    AuthorityMoved {
        /// The slot.
        slot: CommitSeq,
        /// The new authority.
        to: String,
    },
    /// A DELTA commit holds the slot.
    #[error("commit {} is of a kind this version cannot read", slot.0)]
    Unsupported {
        /// The slot.
        slot: CommitSeq,
    },
    /// This claim already succeeded; it is single use (a second call would write
    /// a second EPOCH of one epoch). Retry `Claimed::raise_pins`, not `claim`.
    #[error("the EPOCH claim already succeeded at commit {}", seq.0)]
    AlreadyClaimed {
        /// Its slot.
        seq: CommitSeq,
    },
    /// The tip's `commit_seq` has no successor.
    #[error("commit_seq overflows after {}", tip.0)]
    SlotOverflow {
        /// The tip.
        tip: CommitSeq,
    },
    /// A lower-epoch FULL holds the slot (or, in [`Occupants::Reconcile`] mode,
    /// a lower-epoch EPOCH or CONFIG): run attach reconcile, then call `claim`
    /// again with the new reconciled tip.
    #[error("the slot {} holds a FULL of epoch {}: reconcile first", slot.0, occupant_epoch.0)]
    NeedsReconcile {
        /// The slot.
        slot: CommitSeq,
        /// The occupant's epoch.
        occupant_epoch: Epoch,
    },
    /// The PUT's outcome is unknown. Nothing was installed; call `claim` again
    /// with the same tip to retry with the first bytes.
    #[error("the EPOCH PUT's outcome is unknown: {source}")]
    Ambiguous {
        /// The client's error.
        #[source]
        source: Error,
    },
    /// The occupant does not authenticate.
    #[error("the occupant of slot {} does not authenticate: {source}", slot.0)]
    OccupantUnauthenticated {
        /// The slot.
        slot: CommitSeq,
        /// The codec's error.
        #[source]
        source: Error,
    },
    /// The occupant is authentic but not a child of the verified tip.
    #[error("the occupant of slot {} is not a child of the verified tip", slot.0)]
    OccupantNotChild {
        /// The slot.
        slot: CommitSeq,
    },
    /// The local side refused or failed (`seal`, `install`, `adopt`).
    #[error("{op}: {source}")]
    Local {
        /// The step.
        op: &'static str,
        /// The engine's error.
        #[source]
        source: Error,
    },
    /// A read or write on the bucket failed permanently or for a reason that
    /// says nothing about the chain.
    #[error("{op}: {source}")]
    Store {
        /// The step.
        op: &'static str,
        /// The client's error.
        #[source]
        source: Error,
    },
    /// An injected fault ([`ClaimPoints`]).
    #[error("injected: {0}")]
    Injected(#[source] Error),
}

/// Why a token was refused by [`EpochConfirmed::check`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
pub enum TokenError {
    /// The token belongs to another volume.
    #[error("the confirmation is for another volume")]
    WrongVolume,
    /// The token's epoch is not the epoch of the live attach.
    #[error("the confirmation is for epoch {token}, the attach is at {live}")]
    EpochMismatch {
        /// The token's epoch.
        token: u64,
        /// The authority's epoch now.
        live: u64,
    },
    /// The authority is fenced: nothing destructive may run.
    #[error("the attach is fenced")]
    NotLive,
    /// The authority is still `Claiming`: the claim minted the token but the
    /// caller has not confirmed it to the authority yet (`confirm`), so no
    /// destructive step may run (fail closed between `claim` and `confirm`).
    #[error("the attach has not confirmed its EPOCH to the authority")]
    NotConfirmed,
}

/// Proof that this attach's own EPOCH is confirmed (I12).
///
/// Minted only by [`EpochClaim::claim`], after `install` of this instance's
/// own seal returned `Ok` (the PUT created it, or found it byte-equal);
/// never on `adopt`, never on a predecessor's EPOCH. It names the volume and
/// the lease epoch, so a token from an earlier attach of the same process does
/// not pass [`check`](Self::check) against a later attach's authority.
///
/// Destructive entry points of other milestones (mark, evict, commit delete,
/// orphan and ordinary delete, dedup) take `&EpochConfirmed` and call
/// `check` first.
///
/// `check` takes the volume from its caller, because `AuthorityState` does not
/// name one: an entry point passes **its own** volume handle's uuid, never the
/// token's. The token is neither `Clone` nor `PartialEq`; entry points take
/// `&EpochConfirmed`.
///
/// It cannot be built or cloned outside this module:
///
/// ```compile_fail
/// fn dup(t: &lunix_sync::chain::EpochConfirmed) -> lunix_sync::chain::EpochConfirmed {
///     t.clone()
/// }
/// ```
///
/// ```compile_fail
/// use lunix_format::{Epoch, VolumeUuid};
/// let _ = lunix_sync::chain::EpochConfirmed {
///     volume: VolumeUuid([0; 16]),
///     epoch: Epoch(1),
///     slot: lunix_format::CommitSeq(1),
/// };
/// ```
#[derive(Debug)]
pub struct EpochConfirmed {
    volume: VolumeUuid,
    epoch: Epoch,
    slot: CommitSeq,
}

impl EpochConfirmed {
    /// The volume.
    pub fn volume(&self) -> VolumeUuid {
        self.volume
    }

    /// The lease epoch the EPOCH commit carries.
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// The slot the EPOCH commit took. The publisher (M7) learns from it
    /// where its own chain tip is after the claim: the EPOCH is on the bucket
    /// and installed locally, so the publisher confirms that slot by a GET
    /// and a byte comparison, and never PUTs it.
    pub fn slot(&self) -> CommitSeq {
        self.slot
    }

    /// The token must belong to `volume` and to the epoch `auth` is at, and
    /// the authority must be `Live` or `Fencing` (not `Claiming`).
    ///
    /// # Errors
    /// [`TokenError`].
    pub fn check(&self, volume: &VolumeUuid, auth: &dyn AuthorityState) -> Result<(), TokenError> {
        if &self.volume != volume {
            return Err(TokenError::WrongVolume);
        }
        if auth.epoch() != self.epoch {
            return Err(TokenError::EpochMismatch {
                token: self.epoch.0,
                live: auth.epoch().0,
            });
        }
        match auth.fence() {
            FenceState::Live | FenceState::Fencing { .. } => Ok(()),
            FenceState::Claiming => Err(TokenError::NotConfirmed),
            FenceState::Fenced => Err(TokenError::NotLive),
        }
    }
}

/// The EPOCH commit is on the bucket and installed locally. The caller raises
/// the floor and `max_epoch` now ([`raise_pins`](Self::raise_pins)).
#[must_use = "the pins are raised only by raise_pins, after the bucket and the local chain hold the commit"]
#[derive(Debug)]
pub struct Claimed {
    seq: CommitSeq,
    hash: [u8; 32],
    common: CommonHeader,
    token: EpochConfirmed,
}

impl Claimed {
    /// The EPOCH commit's slot.
    pub fn seq(&self) -> CommitSeq {
        self.seq
    }

    /// Hash of the commit's stored bytes (the next commit's `parent_hash`).
    pub fn hash(&self) -> [u8; 32] {
        self.hash
    }

    /// The commit's header.
    pub fn common(&self) -> &CommonHeader {
        &self.common
    }

    /// The EPOCH commit as a link: the new tip.
    pub fn link(&self) -> Link {
        Link {
            seq: self.seq,
            common: self.common,
            hash: self.hash,
        }
    }

    /// The proof for destructive entry points.
    pub fn token(&self) -> &EpochConfirmed {
        &self.token
    }

    /// Raises the rollback floor to the EPOCH commit and `max_epoch` to the
    /// lease epoch in one durable write, after the bucket and the local chain
    /// both hold the commit. `max_epoch` is raised here and nowhere earlier: a
    /// PUT that never landed must not leave the pin above the chain.
    ///
    /// # Errors
    /// [`ClaimError::Local`] with the volume directory's error;
    /// [`ClaimError::Injected`] from the hook.
    pub fn raise_pins(
        &self,
        dir: &dyn VolumeDir,
        points: &dyn ClaimPoints,
    ) -> Result<(), ClaimError> {
        dir.raise_floor_and_epoch(
            &RollbackFloor {
                max_commit_seq: self.seq,
                tip_hash: self.hash,
            },
            self.token.epoch.0,
        )
        .map_err(|source| ClaimError::Local {
            op: "raise the rollback floor and max_epoch",
            source,
        })?;
        points
            .hit("epoch.after_floor")
            .map_err(ClaimError::Injected)?;
        lunix_iface::crashpoint!("epoch.after_floor");
        Ok(())
    }
}

/// What a claim does with a lower-epoch EPOCH or CONFIG in its slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Occupants {
    /// Adopt it and take the next slot (the claim on its own).
    Adopt,
    /// Hand it back as [`ClaimError::NeedsReconcile`], adopting nothing: the
    /// attach driver began its publisher at the reconciled tip, which only
    /// confirms an EPOCH in the slot right above it, so a claim that moved
    /// past an occupant would land where the publisher cannot confirm. The
    /// driver goes back to P3, which adopts the occupant and begins again.
    Reconcile,
}

/// The claim of one attach: holds the seal of the slot it works on and the
/// round budget.
pub struct EpochClaim<'a> {
    ctl: &'a dyn ControlCommits,
    backend: &'a Backend,
    codec: &'a dyn CommitCodec,
    points: &'a dyn ClaimPoints,
    volume: VolumeUuid,
    epoch: Epoch,
    occupants: Occupants,
    rounds: u32,
    sealed: Option<SealedControl>,
    adopted: Option<Link>,
    unknown_put_at: Option<CommitSeq>,
    /// The slot of this claim's own EPOCH once `claim` has succeeded: a claim
    /// is single use, a second call would write a second EPOCH of one epoch.
    done: Option<CommitSeq>,
}

enum Step {
    Ours,
    Adopted(Link),
    Vanished,
}

impl std::fmt::Debug for EpochClaim<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EpochClaim")
            .field("volume", &self.volume)
            .field("epoch", &self.epoch)
            .field("rounds", &self.rounds)
            .finish_non_exhaustive()
    }
}

impl<'a> EpochClaim<'a> {
    /// A claim at `lease_epoch`. `backend` is scoped to the volume.
    pub fn new(
        ctl: &'a dyn ControlCommits,
        backend: &'a Backend,
        codec: &'a dyn CommitCodec,
        points: &'a dyn ClaimPoints,
        volume: VolumeUuid,
        lease_epoch: Epoch,
    ) -> Self {
        Self {
            ctl,
            backend,
            codec,
            points,
            volume,
            epoch: lease_epoch,
            occupants: Occupants::Adopt,
            rounds: 0,
            sealed: None,
            adopted: None,
            unknown_put_at: None,
            done: None,
        }
    }

    /// Sets what the claim does with a lower-epoch EPOCH or CONFIG in its slot
    /// (default [`Occupants::Adopt`]).
    #[must_use]
    pub fn with_occupants(mut self, occupants: Occupants) -> Self {
        self.occupants = occupants;
        self
    }

    /// PUT attempts spent so far.
    pub fn rounds(&self) -> u32 {
        self.rounds
    }

    /// Whether the occupant of a slot is the commit this instance sealed.
    ///
    /// Byte equality is proof in every crypto mode: the EPOCH body carries a
    /// 16-byte claim nonce drawn from the OS CSPRNG per seal (FREEZE, signed
    /// off 2026-12-07), so two claimants of one epoch, one tip and one
    /// millisecond never write identical bytes even where the form 0 seal is
    /// deterministic (`plain`, `integrity`; review M1). An occupant of the same
    /// epoch with other bytes is a rival: [`ClaimError::Fenced`].
    fn is_ours(occupant: &[u8], sealed: &SealedControl) -> bool {
        occupant == sealed.bytes()
    }

    fn hit(&self, name: &'static str) -> Result<(), ClaimError> {
        self.points.hit(name).map_err(ClaimError::Injected)
    }

    /// Takes the slot after `tip` (or after the occupants adopted since), writes
    /// the EPOCH commit, and returns the proof.
    ///
    /// # Errors
    /// [`ClaimError`]; see the module documentation for each outcome.
    pub fn claim(
        &mut self,
        hold: &ControlHold,
        tip: &ReconciledTip,
    ) -> Result<Claimed, ClaimError> {
        if let Some(seq) = self.done {
            return Err(ClaimError::AlreadyClaimed { seq });
        }
        if self.epoch.0 >= ObjId::EPOCH_LIMIT - 1 {
            return Err(ClaimError::EpochExhausted { epoch: self.epoch });
        }
        let mut cur = match self.adopted {
            Some(a) if a.seq >= tip.0.seq => a,
            _ => tip.0,
        };
        loop {
            if self.rounds >= MAX_CLAIM_ROUNDS {
                return Err(ClaimError::ClaimStarved {
                    rounds: self.rounds,
                });
            }
            let slot = cur
                .seq
                .checked_add(1)
                .map_err(|_| ClaimError::SlotOverflow { tip: cur.seq })?;
            debug_assert!(
                self.unknown_put_at.is_none_or(|s| s == slot),
                "after an Ambiguous the next claim takes the same tip"
            );
            let sealed = self.sealed_for(hold, slot)?;
            self.hit("epoch.before_put")?;
            lunix_iface::crashpoint!("epoch.before_put");
            self.rounds = self.rounds.saturating_add(1);
            let key = self
                .backend
                .volume_key(&paths::commit(slot))
                .map_err(|source| ClaimError::Store {
                    op: "name the EPOCH commit",
                    source,
                })?;
            match self
                .backend
                .put_create(&key, Bytes::copy_from_slice(sealed.bytes()), Lane::Flush)
            {
                Ok(Created::Created) => {
                    self.unknown_put_at = None;
                    return self.land(hold, &sealed);
                }
                Ok(Created::Exists { .. }) => {
                    match self.read_occupant(hold, slot, &cur, &sealed)? {
                        Step::Ours => {
                            self.unknown_put_at = None;
                            return self.land(hold, &sealed);
                        }
                        Step::Adopted(link) => {
                            self.unknown_put_at = None;
                            cur = link;
                        }
                        Step::Vanished => {}
                    }
                }
                Err(source) if is_transient(&source) => {
                    self.unknown_put_at = Some(slot);
                    return Err(ClaimError::Ambiguous { source });
                }
                Err(source) => {
                    return Err(ClaimError::Store {
                        op: "create the EPOCH commit",
                        source,
                    })
                }
            }
        }
    }

    /// The seal of `slot`: the first one is kept for every retry of the slot.
    fn sealed_for(
        &mut self,
        hold: &ControlHold,
        slot: CommitSeq,
    ) -> Result<SealedControl, ClaimError> {
        if let Some(s) = &self.sealed {
            if s.seq() == slot {
                return Ok(s.clone());
            }
        }
        let s = self
            .ctl
            .seal(
                hold,
                ControlKind::Epoch {
                    slot,
                    epoch: self.epoch,
                    authority: None,
                },
            )
            .map_err(|source| ClaimError::Local {
                op: "seal the EPOCH commit",
                source,
            })?;
        self.sealed = Some(s.clone());
        Ok(s)
    }

    /// The PUT created our commit (or the occupant is byte-equal): install.
    fn land(&mut self, hold: &ControlHold, sealed: &SealedControl) -> Result<Claimed, ClaimError> {
        self.hit("epoch.after_put")?;
        lunix_iface::crashpoint!("epoch.after_put");
        // Our own bytes, opened before `install`, so that no failure can come
        // between the local write and the token.
        let common = *self
            .codec
            .open_commit(sealed.seq(), sealed.bytes())
            .map_err(|source| ClaimError::Local {
                op: "read back the sealed EPOCH commit",
                source,
            })?
            .common();
        // On failure the first bytes stay in `self.sealed`: the retry meets its
        // own commit on the bucket, byte-equal.
        self.ctl
            .install(hold, sealed)
            .map_err(|source| ClaimError::Local {
                op: "install the EPOCH commit",
                source,
            })?;
        self.done = Some(sealed.seq());
        self.sealed = None;
        self.hit("epoch.after_local_write")?;
        lunix_iface::crashpoint!("epoch.after_local_write");
        Ok(Claimed {
            seq: sealed.seq(),
            hash: self.codec.object_hash(sealed.bytes()),
            common,
            token: EpochConfirmed {
                volume: self.volume,
                epoch: self.epoch,
                slot: sealed.seq(),
            },
        })
    }

    /// 412: reads and classifies whatever holds `slot`.
    fn read_occupant(
        &mut self,
        hold: &ControlHold,
        slot: CommitSeq,
        cur: &Link,
        sealed: &SealedControl,
    ) -> Result<Step, ClaimError> {
        let key = self
            .backend
            .volume_key(&paths::commit(slot))
            .map_err(|source| ClaimError::Store {
                op: "name the occupant",
                source,
            })?;
        let bytes = match self.backend.get(&key, COMMIT_GET_CAP) {
            Ok(got) => got.body.to_vec(),
            // Create-only slots are not deleted above the floor, but a vanished
            // occupant just means the next PUT decides.
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Step::Vanished),
            Err(source) if is_transient(&source) => {
                self.unknown_put_at = Some(slot);
                return Err(ClaimError::Ambiguous { source });
            }
            // A GET that failed says nothing about the occupant (the remote
            // reader's `Corrupt` is a response fault).
            Err(source) => {
                return Err(ClaimError::Store {
                    op: "read the occupant",
                    source,
                })
            }
        };
        if Self::is_ours(&bytes, sealed) {
            return Ok(Step::Ours);
        }
        // Someone else's commit holds the slot: whatever our earlier PUT did, it
        // did not land there, so the next claim may take another tip.
        self.unknown_put_at = None;
        let occupant = self.codec.open_commit(slot, &bytes).map_err(|source| {
            if matches!(source.kind(), ErrorKind::Auth | ErrorKind::Corrupt) {
                ClaimError::OccupantUnauthenticated { slot, source }
            } else {
                ClaimError::Store {
                    op: "open the occupant",
                    source,
                }
            }
        })?;
        let hash = self.codec.object_hash(&bytes);
        if check_child(&cur.common, &cur.hash, occupant.common()).is_err() {
            return Err(ClaimError::OccupantNotChild { slot });
        }
        match &occupant {
            Commit::Transfer(t) => {
                return Err(ClaimError::AuthorityMoved {
                    slot,
                    to: t.to.clone(),
                })
            }
            Commit::Delta(_) => return Err(ClaimError::Unsupported { slot }),
            Commit::Full(_) | Commit::Epoch(_) | Commit::Config(_) => {}
        }
        let their = occupant.common().epoch;
        if their >= self.epoch {
            return Err(ClaimError::Fenced {
                observed_epoch: their,
            });
        }
        match occupant {
            Commit::Full(_) => Err(ClaimError::NeedsReconcile {
                slot,
                occupant_epoch: their,
            }),
            Commit::Epoch(_) | Commit::Config(_) if self.occupants == Occupants::Reconcile => {
                Err(ClaimError::NeedsReconcile {
                    slot,
                    occupant_epoch: their,
                })
            }
            Commit::Epoch(_) | Commit::Config(_) => {
                self.ctl
                    .adopt(hold, slot, &bytes)
                    .map_err(|source| ClaimError::Local {
                        op: "adopt the occupant",
                        source,
                    })?;
                let link = Link {
                    seq: slot,
                    common: *occupant.common(),
                    hash,
                };
                self.adopted = Some(link);
                self.sealed = None;
                Ok(Step::Adopted(link))
            }
            // Refused above.
            Commit::Delta(_) | Commit::Transfer(_) => Err(ClaimError::Unsupported { slot }),
        }
    }
}
