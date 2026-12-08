//! Step 3: the lease.
//!
//! The acquire floor is `max(chain epoch, pins.max_epoch)` and is built from
//! what is **durable locally** plus a **non-authoritative probe** of the
//! bucket: the local tip's epoch, and the epoch of every commit the bucket
//! holds above the local tip (a dead tenure's EPOCH at the next slot, found
//! by `exists`/`fetch` and authenticated by `open_commit`). The probe is
//! never R4: during an incomplete sync the bucket's tip is below the local
//! rollback floor (the local FULL commits raise it) and `check_floor` would
//! answer `Rollback`. The first R4 against the bucket is the normal attach
//! path, after the CONFIG.
//!
//! The mode is `Reclaim` when `state/lease-own` has an entry (a restart on
//! the same host takes its own unexpired lease back at once), else `Normal`;
//! `Wait` and `Steal` are the caller's (`AddConfig::acquire_mode`). The
//! renewal thread starts at once and runs for the rest of the operation.
//!
//! # Before the flip only: re-acquire after a fence (N-7)
//!
//! A bucket outage during a long copy can latch the authority `Fenced` by
//! grace. Nothing has been exposed to the bucket by then that a later epoch
//! cannot supersede (the copy's PUTs are create-only), so the add takes a new
//! `Authority` (`Reclaim`, a higher epoch) and goes on, at most
//! `AddConfig::reacquire_max` times per operation, then stops with
//! [`AddError::ReacquireExhausted`]. It must never be called after the
//! authority is armed in the engine: from then on a latched authority is the
//! volume's state, not the add's to replace.

use std::sync::Arc;

use lunix_crypto::MetaSuite;
use lunix_format::{CommitSeq, Epoch};
use lunix_iface::clock::Clock;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::Backend;

use super::config::{AddConfig, Ports};
use super::error::AddError;
use super::points::AddPoints;
use crate::chain::{RemoteCommitStore, MAX_CLAIM_ROUNDS};
use crate::lease::{
    AcquireMode, Acquirer, AttachFloor, AuditSink, Authority, LeaseConfig, LeaseOwn, Owner,
};

/// What the lease step needs besides the request and the local seams.
#[derive(Clone)]
pub struct LeaseDeps {
    /// The backend of the lease: its own `call_cap` of 10 s or less (the
    /// renewal's two calls must fit in the validity, `LeaseConfig::validate`).
    pub lease: Backend,
    /// The data lanes, for the probe of commits above the local tip.
    pub data: Backend,
    /// Seals and opens the lease.
    pub codec: Arc<MetaSuite>,
    /// The one clock the engine and the lease use.
    pub clock: Arc<dyn Clock>,
    /// Who the lease names.
    pub owner: Owner,
    /// The timing constants.
    pub config: LeaseConfig,
    /// `state/lease-own`.
    pub own: Arc<dyn LeaseOwn>,
    /// The audit log (a steal's intent).
    pub audit: Arc<dyn AuditSink>,
}

impl std::fmt::Debug for LeaseDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseDeps")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

/// The floor the acquire is given.
///
/// # Errors
/// `Local`, `Store`, `BucketNotEmpty` for more commits above the local tip
/// than the claim's own bound.
pub(crate) fn attach_floor(ports: &Ports, data: &Backend) -> Result<AttachFloor, AddError> {
    let tip = ports
        .commits
        .tip()
        .map_err(AddError::Local)?
        .ok_or(AddError::EmptyLocalChain)?;
    let bytes = ports.commits.get(tip).map_err(AddError::Local)?;
    let mut chain_epoch = ports
        .codec
        .open_commit(tip, &bytes)
        .map_err(AddError::Local)?
        .common()
        .epoch;

    // Non-authoritative: the bucket's commits above the local tip, as far as
    // they exist, each authenticated; no verification of links, no R4.
    let remote = RemoteCommitStore::new(data.clone());
    let mut seq = tip;
    for _ in 0..MAX_CLAIM_ROUNDS {
        seq = CommitSeq(seq.0.checked_add(1).ok_or(AddError::Local(
            lunix_iface::Error::invalid("the commit sequence is exhausted"),
        ))?);
        if !remote.exists(seq).map_err(AddError::Store)? {
            return finish(ports, chain_epoch);
        }
        let bytes = remote.fetch(seq).map_err(AddError::Store)?;
        let commit = ports
            .codec
            .open_commit(seq, &bytes)
            .map_err(AddError::Store)?;
        chain_epoch = chain_epoch.max(commit.common().epoch);
    }
    Err(AddError::BucketNotEmpty {
        what: "more commits above the local tip than a claim can adopt".to_owned(),
    })
}

fn finish(ports: &Ports, chain_epoch: Epoch) -> Result<AttachFloor, AddError> {
    let pins_max_epoch = ports
        .dir
        .local_pins()
        .map_err(AddError::Local)?
        .map_or(0, |p| p.max_epoch);
    Ok(AttachFloor {
        chain_epoch,
        pins_max_epoch,
    })
}

/// The lease of one add, with its renewer running.
pub(crate) struct LeaseHolder {
    authority: Authority,
    reacquires: u32,
}

impl std::fmt::Debug for LeaseHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseHolder")
            .field("epoch", &self.authority.epoch())
            .field("reacquires", &self.reacquires)
            .finish()
    }
}

fn take(mode: AcquireMode, ports: &Ports, deps: &LeaseDeps) -> Result<Authority, AddError> {
    let floor = attach_floor(ports, &deps.data)?;
    let acquirer = Acquirer::new(
        deps.lease.clone(),
        deps.codec.clone(),
        deps.clock.clone(),
        ports.dir.uuid(),
        deps.owner.clone(),
        deps.config,
    );
    let authority = acquirer.acquire(floor, mode, deps.own.clone(), &*deps.audit)?;
    authority.start_renewer().map_err(AddError::Local)?;
    Ok(authority)
}

impl LeaseHolder {
    /// Acquires the lease (step 3) and starts its renewer. Hits nothing: the
    /// crash point is [`checkpoint`](Self::checkpoint), so an error there
    /// leaves the holder with the caller (the renewer joins on drop).
    ///
    /// # Errors
    /// `Lease` (held, stale, ambiguous, ...), `Store`, `Local`.
    pub(crate) fn acquire(
        cfg: &AddConfig,
        ports: &Ports,
        deps: &LeaseDeps,
    ) -> Result<Self, AddError> {
        let mode = match cfg.acquire_mode {
            Some(m) => m,
            None => {
                let record = deps.own.load().map_err(AddError::Local)?;
                if record.entries().is_empty() {
                    AcquireMode::Normal
                } else {
                    AcquireMode::Reclaim
                }
            }
        };
        Ok(Self {
            authority: take(mode, ports, deps)?,
            reacquires: 0,
        })
    }

    /// A holder over a lease that was won before the engine opened (a resume
    /// of class B opens with it). Its renewer runs already.
    pub(crate) fn from_authority(authority: Authority) -> Self {
        Self {
            authority,
            reacquires: 0,
        }
    }

    /// `backendadd.after_lease`: the lease is won and renewed.
    ///
    /// # Errors
    /// `Point`.
    pub(crate) fn checkpoint(&self, points: &dyn AddPoints) -> Result<(), AddError> {
        point!(points, "backendadd.after_lease")
    }

    /// The authority.
    pub(crate) fn authority(&self) -> &Authority {
        &self.authority
    }

    /// How many times the lease was re-acquired after a fence.
    pub(crate) fn reacquires(&self) -> u32 {
        self.reacquires
    }

    /// If the authority latched `Fenced`, takes a new one (`Reclaim`, a higher
    /// epoch). `Ok(true)` when it did, `Ok(false)` when the lease is not
    /// fenced. Before the flip only (module docs). On an error the old
    /// authority is kept.
    ///
    /// # Errors
    /// [`AddError::ReacquireExhausted`] past `AddConfig::reacquire_max`, or
    /// whatever the acquire answers (`Lease(LeaseHeld)` when someone took the
    /// lease).
    pub(crate) fn reacquire_if_fenced(
        &mut self,
        cfg: &AddConfig,
        ports: &Ports,
        deps: &LeaseDeps,
    ) -> Result<bool, AddError> {
        if self.authority.fence() != FenceState::Fenced {
            return Ok(false);
        }
        if self.reacquires >= cfg.reacquire_max {
            return Err(AddError::ReacquireExhausted {
                times: self.reacquires,
            });
        }
        self.authority.stop_renewer();
        let fresh = take(AcquireMode::Reclaim, ports, deps)?;
        self.authority = fresh;
        self.reacquires = self.reacquires.saturating_add(1);
        Ok(true)
    }

    /// Hands the authority on (the flip, a later commit).
    pub(crate) fn into_authority(self) -> Authority {
        self.authority
    }
}
