//! The acquire decision, pure: no I/O, no clock, so a property test can drive it.

use std::time::Duration;

use lunix_format::lease::Lease;
use lunix_format::{Epoch, ObjId, TimeMs};

use super::acquire::{AcquireMode, Owner};

/// What the acquirer saw.
#[derive(Clone, Copy, Debug)]
pub struct Observed<'a> {
    /// The lease, opened through `open_lease_fresh`; `None` when the object is absent.
    pub lease: Option<&'a Lease>,
    /// The acquirer's wall clock.
    pub now: TimeMs,
    /// The highest epoch minted from: `max(chain epoch, pins.max_epoch,
    /// the highest epoch in `state/lease-own`, the highest authentic lease
    /// epoch read in this call)`.
    pub mint_base: u64,
    /// The local proof for a reclaim: the digest of the lease body read is in
    /// `state/lease-own` (an epoch alone is not proof).
    pub reclaim_proof: bool,
}

/// What to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// Create the object (`If-None-Match: *`) at `epoch`.
    Create {
        /// The epoch to mint.
        epoch: u64,
    },
    /// Swap the lease seen (`If-Match`) for `epoch`.
    Swap {
        /// The epoch to mint.
        epoch: u64,
        /// An audited steal of a live lease.
        steal: bool,
    },
    /// A live lease of someone else, or of ours without the local proof.
    Held,
    /// The next epoch would be `2^24 - 1` or more.
    Exhausted {
        /// The epoch that would have been minted.
        epoch: u64,
    },
}

/// `now` is strictly past `deadline + allowance`.
pub fn expired(deadline: TimeMs, now: TimeMs, allowance: Duration) -> bool {
    let a = u64::try_from(allowance.as_millis()).unwrap_or(u64::MAX);
    now.0 > deadline.0.saturating_add(a)
}

/// Decides per the table of the module docs of [`acquire`](super::acquire).
pub fn decide(seen: &Observed<'_>, me: &Owner, mode: AcquireMode, allowance: Duration) -> Decision {
    let next = |prev: u64| -> Result<u64, u64> {
        match prev.max(seen.mint_base).checked_add(1) {
            Some(e) if e < ObjId::EPOCH_LIMIT - 1 => Ok(e),
            Some(e) => Err(e),
            None => Err(u64::MAX),
        }
    };
    let Some(lease) = seen.lease else {
        return match next(0) {
            Ok(epoch) => Decision::Create { epoch },
            Err(epoch) => Decision::Exhausted { epoch },
        };
    };
    let ours = lease.host == me.host && lease.cluster == me.cluster;
    let swap = |steal: bool| match next(lease.epoch.0) {
        Ok(epoch) => Decision::Swap { epoch, steal },
        Err(epoch) => Decision::Exhausted { epoch },
    };
    if lease.released || expired(lease.deadline, seen.now, allowance) {
        return swap(false);
    }
    if mode == AcquireMode::Steal {
        return swap(true);
    }
    if mode == AcquireMode::Reclaim && ours && seen.reclaim_proof {
        return swap(false);
    }
    Decision::Held
}

/// The epoch of a decision, if it mints one.
pub fn minted(d: Decision) -> Option<Epoch> {
    match d {
        Decision::Create { epoch } | Decision::Swap { epoch, .. } => Some(Epoch(epoch)),
        Decision::Held | Decision::Exhausted { .. } => None,
    }
}
