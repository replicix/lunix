//! Errors of the lease.

use std::time::Duration;

use lunix_format::{Epoch, TimeMs};
use lunix_iface::Error;

/// Why [`LeaseConfig::validate`](super::LeaseConfig::validate) refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// A constant is zero.
    #[error("a lease constant is zero")]
    Zero,
    /// `skew_allowance >= ttl`: the validity would be empty.
    #[error("the skew allowance is not below the ttl")]
    SkewNotBelowTtl,
    /// A renewal could not finish before the validity ends.
    #[error(
        "renew + retry spacing + two call caps ({need:?}) is not below ttl - allowance ({validity:?})"
    )]
    RenewTooSlow {
        /// `renew + poll + 2 x call_cap`.
        need: Duration,
        /// `ttl - skew_allowance`.
        validity: Duration,
    },
}

/// Why an acquire did not give an [`Authority`](super::Authority).
#[derive(Debug, thiserror::Error)]
pub enum AcquireError {
    /// A live lease of someone else (or of ours without the local proof).
    #[error("the lease is held by {host} (epoch {}) until {}", epoch.0, deadline.0)]
    LeaseHeld {
        /// The holder's host.
        host: String,
        /// The holder's cluster.
        cluster: String,
        /// The holder's epoch.
        epoch: Epoch,
        /// Its deadline on the holder's wall clock.
        deadline: TimeMs,
    },
    /// The lease is authentic but below the floor: rollback evidence. The
    /// attach stops.
    #[error("the lease (epoch {}) is below the newest verified epoch {}", lease_epoch.0, floor.0)]
    LeaseStale {
        /// The lease's epoch.
        lease_epoch: Epoch,
        /// `max(chain epoch, pins.max_epoch)`.
        floor: Epoch,
    },
    /// The next epoch would be `2^24 - 1` or more: no further object ids can be
    /// named. Raised before any write.
    #[error("epoch {} is exhausted", epoch.0)]
    EpochExhausted {
        /// The epoch that would have been minted (or the lease's own).
        epoch: Epoch,
    },
    /// The lease does not authenticate or decode.
    #[error("the lease does not authenticate: {0}")]
    Unauthenticated(#[source] Error),
    /// The CAS may have applied and could not be settled in the rounds
    /// allowed; nothing is installed. A retry meets its own write.
    #[error("the acquire of epoch {} is ambiguous", epoch.0)]
    Ambiguous {
        /// The epoch attempted.
        epoch: Epoch,
    },
    /// [`MAX_CLAIM_ROUNDS`](crate::chain::MAX_CLAIM_ROUNDS) rounds were spent
    /// on lost races.
    #[error("the acquire was starved after {rounds} rounds")]
    Starved {
        /// Rounds spent.
        rounds: u32,
    },
    /// The bucket failed; not evidence about the lease.
    #[error("the lease could not be read or written: {0}")]
    Store(#[source] Error),
    /// `state/lease-own` could not be read or written.
    #[error("state/lease-own: {0}")]
    Own(#[source] Error),
    /// The audit log refused a steal's intent; the steal did not happen.
    #[error("the audit log refused the steal: {0}")]
    Audit(#[source] Error),
    /// The constants are inconsistent.
    #[error(transparent)]
    Config(#[from] ConfigError),
}

/// Why a token or the authority refused a destructive step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FenceDenied {
    /// The token did not check.
    #[error(transparent)]
    Token(#[from] crate::chain::TokenError),
    /// The authority is not `Live` (it is `Claiming`, `Fencing` or `Fenced`).
    #[error("the authority is not live")]
    NotLive,
}
