//! The attach driver: P1 to P6 of design 8.1 as a library.
//!
//! | step | what |
//! |---|---|
//! | P0 | the attach check against the local descriptor, pins and keyring (the stack's `unlock`, before this driver) |
//! | P1 | discover and verify the chain, R4, raise the pins |
//! | P2 | the lease, with its renewer started at once ([`AttachHost::acquire`]) |
//! | P3 | refresh the chain, R4, raise the pins, then the authority check on the newest CONFIG (S8) |
//! | **P3.5** | **[`decide`] from the two commit stores only.** No engine, no journal |
//! | P3.6 | offline: join every user of the tier ([`AttachHost::quiesce`]), [`apply_offline`](super::apply_offline), back to P3 |
//! | P4 | the publisher, then the engine **held** ([`AttachHost::open`]) |
//! | P5 | online: [`apply_online`] for (a), (b), (c); the authority check again after (c) |
//! | P6 | the publisher at the reconciled tip, the EPOCH claim, confirm, drop the hold |
//!
//! **The decision comes before the engine opens**, so the engine only opens on
//! a state that (a), (b) or (c) accepts: `recover` verifies the chain from the
//! local tip and opens the map root, and the states the offline steps leave
//! (a prefix of the window, a map root pack another tenure deleted) make that
//! fail. `Raced`, `NeedsReconcile` and a publisher `Raced` go back to **P3**,
//! never to P3.5: the refresh and the checks give the new [`Verified`] the
//! decision needs. P3 to P3.6 repeats at most [`MAX_ROUNDS`] times per attach
//! (every round is idempotent); more is [`ReconcileError::NotConverging`] and
//! changes nothing further.
//!
//! # Preconditions (fail closed, before anything is touched)
//!
//! `unsynced_max() > 0` (a zero cap would make the engine refuse its own
//! EPOCH, review S-4, Q8); one `Clock` for the engine, the lease and the
//! publisher; the lease `Backend`'s `call_cap` at most
//! [`LEASE_CALL_CAP_MAX`].
//!
//! # What the driver does not do
//!
//! It never calls evict, mark, bucket delete or dedup: from the lease CAS until
//! the own EPOCH is confirmed the owner may only reconcile, publish a backlog
//! and PUT the EPOCH (I12). The warmer (P7) starts after it returns.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lunix_format::local::RollbackFloor;
use lunix_format::VolumeUuid;
use lunix_iface::crypto::{CommitCodec, MetaCodec};
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_iface::sync::{AuthorityState, ControlCommits, ControlHold, FenceState};
use lunix_iface::ErrorKind;
use lunix_s3::Backend;
use lunix_store::{LocalVolume, StoreOptions};

use super::audit::Audit;
use super::drain::{drain_sliced, DrainCtl, SlicedDrain};
use super::engine::ReconcileEngine;
use super::offline::{apply_offline_audited, Offline, OfflineOutcome};
use super::online::{apply_online_ctl, publish_error, Online};
use super::plan::{decide, repair_local_chain, BelowConfig, Case, Decision};
use super::{ReconcileError, ReconcilePoints};
use crate::chain::{
    attach_checks, discover_and_verify, raise_pins, refresh, ClaimError, ClaimPoints, Claimed,
    EpochClaim, Occupants, ReconciledTip, RemoteCommitStore, Verified,
};
use crate::import::authority;
use crate::import::config::{newest_config, FoundConfig};
use crate::import::ImportError;
use crate::lease::{AttachFloor, Authority};
use crate::publish::Publisher;

/// P3 to P3.6 may run this many rounds per attach (N2).
pub const MAX_ROUNDS: u32 = 4;

/// The longest call the lease's client may make: a renewal that hangs longer
/// would outlive the lease it is renewing.
pub const LEASE_CALL_CAP_MAX: Duration = Duration::from_secs(10);

/// What P4 opened.
pub struct Opened {
    /// The engine, open and held.
    pub engine: Arc<dyn ReconcileEngine>,
    /// The engine's hold: no cut until it is dropped.
    pub hold: ControlHold,
    /// The publisher, `Idle`.
    pub publisher: Publisher,
    /// The commit store the engine writes.
    pub local: Arc<dyn CommitStore>,
    /// The volume directory (floor and pins), for the raise after the claim.
    pub dir: Arc<dyn VolumeDir>,
}

/// What the driver asks of the host: the pieces only the stack can build.
///
/// **On every `Err` of [`attach`] after P2 the host stops the lease's renewer
/// and releases the lease** (`Authority::stop_renewer`, then `release`), or
/// drops the `Authority` it holds. The driver returns with the renewer
/// running: a host that keeps it renews the lease for ever while it serves
/// nothing, and every other host then needs a steal. (G1 tests it for
/// `NotConverging`, `KeepStoreStale` and `Fenced`; M16's daemon carries it.)
pub trait AttachHost {
    /// The volume's `commit.unsynced_max`.
    fn unsynced_max(&self) -> u64;
    /// The engine, the lease and the publisher share one `Clock`.
    fn shares_one_clock(&self) -> bool;
    /// The lease client's longest call.
    fn lease_call_cap(&self) -> Duration;
    /// P2: takes the lease and starts its renewer at once.
    ///
    /// # Errors
    /// Whatever the acquire answers.
    fn acquire(&mut self, floor: AttachFloor) -> Result<Authority, ReconcileError>;
    /// Joins every user of the tier and the store before the offline steps:
    /// the M12 evictor, the readahead pump and a warmer of an earlier pass.
    /// (The volume `LOCK` is the proof; the driver has dropped its own.)
    ///
    /// # Errors
    /// A user that cannot be stopped.
    fn quiesce(&mut self) -> Result<(), ReconcileError>;
    /// P4: opens the publisher, then the engine held, binds the waker.
    ///
    /// # Errors
    /// The open's error.
    fn open(&mut self, auth: &Authority) -> Result<Opened, ReconcileError>;
    /// The attach was asked to stop (a shutdown, an operator cancel). Asked
    /// between two drain slices and at the top of every round; `true` ends the
    /// attach with [`ReconcileError::Cancelled`]. The default never cancels.
    fn cancelled(&self) -> bool {
        false
    }
    /// The size of one drain slice between two cancel checks; `None` (the
    /// default) drains in one piece, as a host without a cancel does.
    fn drain_slice(&self) -> Option<Duration> {
        None
    }
    /// An offline run finished: what it discarded and set aside, before the
    /// rounds go on. Called at once, not at the end of the attach, so a host
    /// can record it even when a later step fails. The default ignores it.
    fn offline_done(&mut self, _audit: &Audit) {}
    /// An offline run failed: what its steps had discarded until then (empty
    /// when it failed before the first destructive act), called before the
    /// error leaves the driver, so a host can write the durable line with the
    /// outcome `failed`: the next attach decides again from what is left and
    /// would not know. Required: a host that ignores it loses the line.
    fn offline_failed(&mut self, discarded: &Audit);
    /// Gives an attempt up: shuts the publisher down, abandons the engine
    /// (`Engine::abandon(hold)`, which writes nothing) and drops everything
    /// that holds the volume `LOCK`.
    fn abandon(&mut self, opened: Opened);
}

/// What the driver reads and writes besides the host.
pub struct AttachDeps<'a> {
    /// The volume directory `D/<uuid>`.
    pub dir: &'a Path,
    /// Opens the volume.
    pub meta: Arc<dyn MetaCodec>,
    /// The store's options.
    pub store: StoreOptions,
    /// Opens and hashes commits.
    pub codec: &'a dyn CommitCodec,
    /// The bucket, scoped to the volume.
    pub backend: &'a Backend,
    /// The volume.
    pub volume: VolumeUuid,
    /// Hash of the `volume` object (genesis's parent).
    pub volume_hash: [u8; 32],
    /// The normalised URL the authority CONFIG must name.
    pub normal_url: &'a str,
    /// The operator accepts a detached CONFIG.
    pub force: bool,
    /// The reconcile crash hook.
    pub points: &'a dyn ReconcilePoints,
    /// The EPOCH claim's crash hook.
    pub claim_points: &'a dyn ClaimPoints,
    /// How long a backlog may take to reach the bucket.
    pub drain_bound: Duration,
}

/// A finished attach.
pub struct Attached {
    /// P3 rounds spent (`reconcile_rounds` of the attach report).
    pub rounds: u32,
    /// The case of the last decision.
    pub case: Case,
    /// What each offline run discarded, in order.
    pub audits: Vec<Audit>,
    /// The EPOCH this attach claimed.
    pub claimed: Claimed,
    /// The lease.
    pub auth: Authority,
    /// The engine, no longer held.
    pub engine: Arc<dyn ReconcileEngine>,
    /// The publisher, `Live`.
    pub publisher: Publisher,
}

impl std::fmt::Debug for Attached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attached")
            .field("rounds", &self.rounds)
            .field("case", &self.case)
            .field("claimed", &self.claimed.seq())
            .finish_non_exhaustive()
    }
}

fn open_local(deps: &AttachDeps<'_>) -> Result<LocalVolume, ReconcileError> {
    LocalVolume::open(deps.dir, deps.meta.clone(), deps.store.clone()).map_err(|e| {
        if e.kind() == ErrorKind::Busy {
            ReconcileError::Busy(e)
        } else {
            ReconcileError::Local {
                op: "open the volume directory",
                source: e,
            }
        }
    })
}

/// The floor and `pins.max_epoch` as the volume directory holds them now.
fn pins(vol: &LocalVolume) -> Result<(Option<RollbackFloor>, u64), ReconcileError> {
    let floor = vol
        .rollback_floor()
        .map_err(ReconcileError::local("read the rollback floor"))?;
    let epoch = vol
        .local_pins()
        .map_err(ReconcileError::local("read the pins"))?
        .map_or(0, |p| p.max_epoch);
    Ok((floor, epoch))
}

/// R4 against the pins as they are now, then the raise, under one open.
fn check_and_raise(
    deps: &AttachDeps<'_>,
    store: &RemoteCommitStore,
    v: &Verified,
) -> Result<Option<RollbackFloor>, ReconcileError> {
    let vol = open_local(deps)?;
    let (floor, pin_epoch) = pins(&vol)?;
    let checks = attach_checks(
        store,
        deps.codec,
        &deps.volume_hash,
        v,
        floor.as_ref(),
        pin_epoch,
    )?;
    raise_pins(&vol, &checks.raise)?;
    Ok(floor)
}

/// The newest CONFIG and the authority check on it (S8): run after P3 and
/// again after (c), before the EPOCH.
fn authority_check(
    deps: &AttachDeps<'_>,
    store: &RemoteCommitStore,
    v: &Verified,
) -> Result<FoundConfig, ReconcileError> {
    let cfg = newest_config(store, deps.codec, v)?.ok_or(ImportError::NoConfig)?;
    authority::check(&cfg.config, deps.normal_url, deps.force)?;
    Ok(cfg)
}

fn preconditions(host: &dyn AttachHost) -> Result<(), ReconcileError> {
    let why = if host.unsynced_max() == 0 {
        Some("commit.unsynced_max is zero: the engine would refuse its own EPOCH")
    } else if !host.shares_one_clock() {
        Some("the engine, the lease and the publisher must share one clock")
    } else if host.lease_call_cap() > LEASE_CALL_CAP_MAX {
        Some("the lease client's call cap is above 10 s")
    } else {
        None
    };
    why.map_or(Ok(()), |why| Err(ReconcileError::Precondition { why }))
}

/// How a P4 to P6 attempt ended.
enum Attempt {
    Attached(Box<Attached>),
    /// Back to P3.
    Again,
}

/// Runs the attach: see the module documentation.
///
/// # Errors
/// [`ReconcileError`]. Every refusal before the first step that discards
/// leaves the local volume as it was; an interrupted offline run is decided
/// again by the next attach. On an error the lease is not released here: no
/// commit was written under it before the EPOCH, so the host may let it
/// expire or release it.
pub fn attach(
    deps: &AttachDeps<'_>,
    host: &mut dyn AttachHost,
) -> Result<Attached, ReconcileError> {
    preconditions(host)?;
    let store = RemoteCommitStore::new(deps.backend.clone());

    // P1.
    let (_, mut verified) = discover_and_verify(&store, deps.codec, &deps.volume_hash)?;
    let floor_at_start = check_and_raise(deps, &store, &verified)?;
    let pin_epoch = {
        let vol = open_local(deps)?;
        pins(&vol)?.1
    };
    // P2.
    let auth = host.acquire(AttachFloor {
        chain_epoch: verified.tip_epoch(),
        pins_max_epoch: pin_epoch,
    })?;

    let mut audits = Vec::new();
    let mut round = 0u32;
    loop {
        round += 1;
        if host.cancelled() {
            return Err(ReconcileError::Cancelled);
        }
        if round > MAX_ROUNDS {
            return Err(ReconcileError::NotConverging { rounds: MAX_ROUNDS });
        }
        // P3.
        verified = refresh(&store, deps.codec, &deps.volume_hash, &verified)?;
        check_and_raise(deps, &store, &verified)?;
        let cfg = authority_check(deps, &store, &verified)?;
        // P3.5: from the commit stores alone.
        let below = cfg.below_floor.then_some(BelowConfig {
            seq: cfg.seq,
            bytes: &cfg.bytes,
        });
        let decision = {
            let vol = open_local(deps)?;
            let first = decide(
                &vol,
                &verified,
                deps.codec,
                floor_at_start.as_ref(),
                below.as_ref(),
            )?;
            // A hole in the local chain of an online case is refilled from
            // the window or refused: never a reason to discard.
            repair_local_chain(
                &vol,
                &verified,
                deps.codec,
                floor_at_start.as_ref(),
                below.as_ref(),
                first,
            )?
        };
        if decision.is_offline() {
            // P3.6.
            host.quiesce()?;
            let mut partial = Audit::default();
            let ran = apply_offline_audited(
                &Offline {
                    dir: deps.dir,
                    meta: deps.meta.clone(),
                    store: deps.store.clone(),
                    codec: deps.codec,
                    remote: &verified,
                    below_config: below,
                    floor_before: floor_at_start,
                    auth: &auth,
                    points: deps.points,
                },
                &mut partial,
            );
            let out = match ran {
                Ok(o) => o,
                Err(e) => {
                    // What the failed run had discarded reaches the host
                    // before the error does (kfix SHOULD 6).
                    host.offline_failed(&partial);
                    return Err(e);
                }
            };
            if let OfflineOutcome::Done { audit, .. } = out {
                host.offline_done(&audit);
                audits.push(audit);
            }
            continue;
        }
        // P4 to P6.
        match online(
            deps,
            host,
            &auth,
            &store,
            &verified,
            &decision,
            round,
            &mut audits,
        )? {
            Attempt::Attached(a) => return Ok(*a),
            Attempt::Again => {}
        }
    }
}

/// P4 to P6 for an online decision. Any end but success gives the attempt up
/// first, so the volume `LOCK` is free for the next round.
#[allow(clippy::too_many_arguments, reason = "the driver's state, passed once")]
fn online(
    deps: &AttachDeps<'_>,
    host: &mut dyn AttachHost,
    auth: &Authority,
    store: &RemoteCommitStore,
    verified: &Verified,
    decision: &Decision,
    round: u32,
    audits: &mut Vec<Audit>,
) -> Result<Attempt, ReconcileError> {
    // P4.
    let opened = host.open(auth)?;
    let cancel = || host.cancelled();
    let ctl = DrainCtl {
        slice: host.drain_slice(),
        cancel: &cancel,
    };
    let steps = || -> Result<ReconciledTip, ReconcileError> {
        // P5.
        let tip = apply_online_ctl(
            decision,
            verified,
            &Online {
                engine: opened.engine.as_ref(),
                hold: &opened.hold,
                publisher: &opened.publisher,
                local: opened.local.as_ref(),
                codec: deps.codec,
                auth,
                lease: auth,
                points: deps.points,
                drain_bound: deps.drain_bound,
            },
            &ctl,
        )?;
        if decision.case() == Case::Adopt {
            authority_check(deps, store, verified)?;
        }
        // P6: (b) began the publisher and drained it; (a) and (c) begin at
        // the reconciled tip.
        if decision.case() != Case::Backlog {
            opened.publisher.begin(&tip, 0).map_err(publish_error)?;
            match drain_sliced(&opened.publisher, tip.link().seq, deps.drain_bound, &ctl) {
                Ok(SlicedDrain::Done) => {}
                Ok(SlicedDrain::TimedOut { tip: at }) => {
                    return Err(ReconcileError::DrainTimeout {
                        tip: at,
                        target: tip.link().seq,
                    })
                }
                Ok(SlicedDrain::Cancelled) => return Err(ReconcileError::Cancelled),
                Err(e) => return Err(publish_error(e)),
            }
        }
        Ok(tip)
    };
    let tip = match steps() {
        Ok(tip) => tip,
        // A rival moved the bucket: refresh and decide again.
        Err(ReconcileError::Raced { slot, epoch }) => {
            tracing::warn!(slot, epoch, round, "the backlog met a rival: back to P3");
            host.abandon(opened);
            return Ok(Attempt::Again);
        }
        Err(e) => {
            host.abandon(opened);
            return Err(e);
        }
    };
    // The publisher began at `tip` and confirms only an EPOCH in the slot
    // right above it. A claim that adopts a lower-epoch EPOCH or CONFIG would
    // land its own one slot higher, where `Publisher::confirm` refuses it. So
    // the claim hands such an occupant back (`NeedsReconcile`, nothing of ours
    // written) and the driver decides again: P3 adopts the occupant as case
    // (c) and begins above it.
    let engine: &dyn ControlCommits = opened.engine.as_ref();
    let mut claim = EpochClaim::new(
        engine,
        deps.backend,
        deps.codec,
        deps.claim_points,
        deps.volume,
        AuthorityState::epoch(auth),
    )
    .with_occupants(Occupants::Reconcile);
    let claimed = match claim.claim(&opened.hold, &tip) {
        Ok(c) => c,
        Err(ClaimError::NeedsReconcile { .. }) => {
            host.abandon(opened);
            return Ok(Attempt::Again);
        }
        Err(ClaimError::Fenced { observed_epoch }) => {
            auth.note_commit_lost(observed_epoch);
            host.abandon(opened);
            return Err(ReconcileError::Fenced(FenceState::Fenced));
        }
        Err(e) => {
            host.abandon(opened);
            return Err(ReconcileError::Claim(e));
        }
    };
    let done = || -> Result<(), ReconcileError> {
        // A fence is a fence; any other refusal (a token of another volume or
        // epoch) is reported as it is, not as a `Claiming` fence that did not
        // happen.
        auth.confirm(claimed.token())
            .map_err(|e| match auth.fence() {
                FenceState::Fenced => ReconcileError::Fenced(FenceState::Fenced),
                _ => ReconcileError::Confirm(e),
            })?;
        opened
            .publisher
            .confirm(claimed.token())
            .map_err(publish_error)?;
        claimed
            .raise_pins(opened.dir.as_ref(), deps.claim_points)
            .map_err(ReconcileError::Claim)
    };
    if let Err(e) = done() {
        tracing::warn!(
            slot = claimed.seq().0,
            epoch = AuthorityState::epoch(auth).0,
            "the EPOCH is in the bucket and the attach failed after it; the next attach continues above it"
        );
        host.abandon(opened);
        return Err(e);
    }
    let Opened {
        engine,
        hold,
        publisher,
        ..
    } = opened;
    drop(hold);
    Ok(Attempt::Attached(Box::new(Attached {
        rounds: round,
        case: decision.case(),
        audits: std::mem::take(audits),
        claimed,
        auth: auth.clone(),
        engine,
        publisher,
    })))
}
