//! Acquire: take the lease (plan 02 M6, DESIGN 8.4 step 5).
//!
//! A bounded loop of [`MAX_CLAIM_ROUNDS`] rounds: read `lease`, decide
//! ([`decide`](super::decide::decide)), CAS.
//!
//! | lease seen | flags | what happens |
//! |---|---|---|
//! | absent | any | create at `max(floor, lease-own, ...) + 1` |
//! | `released`, or `now > deadline + allowance` on the acquirer's wall clock | any | swap at `max(prev, ...) + 1` |
//! | live | `Steal` | audit intent, then swap (stale evidence still wins: no override) |
//! | ours (host, cluster) and the digest of the body read is in `lease-own` | `Reclaim` | swap at once |
//! | live, anyone, or ours without the proof | `Normal` | `LeaseHeld` at once |
//! | live | `Wait{max}` | sleep `min(ttl/10, 5 s)` on the clock, read again, until `max` |
//!
//! Two floors: the **freshness floor** `max(chain epoch, pins.max_epoch)` is
//! what `open_lease_fresh` checks (R4: below it is `LeaseStale`, rollback
//! evidence, also for a steal); the **mint base** also takes the highest `lease-own` epoch
//! and the highest lease epoch read in this call, and only raises the epoch
//! minted. The epoch never reaches `2^24 - 1` (`EpochExhausted`, before any
//! write).
//!
//! Outcomes of the CAS:
//!
//! | `put_cas` | action |
//! |---|---|
//! | `Won` (200, or our own landed write read back, rule 11) | an [`Authority`], `Claiming` |
//! | `Lost` (412), `Missing` (404 on `If-Match`) | read again, decide again |
//! | transient error (timeout, 5xx, a 409 not settled, a lost response) | read back: bytes equal to what we sent (any attempt of this call) is `Won`, with the **first** send time; else read again |
//! | other error (403) | [`AcquireError::Store`] |
//!
//! After the rounds, an unsettled ambiguous CAS is [`AcquireError::Ambiguous`]:
//! nothing installed, and the next acquire sees its own write as an expired or
//! held lease (`--reclaim` takes it back at once, thanks to `lease-own`).

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use lunix_crypto::MetaSuite;
use lunix_format::lease::Lease;
use lunix_format::{paths, Epoch, TimeMs, VolumeUuid};
use lunix_iface::clock::Clock;
use lunix_iface::{Error, ErrorKind};
use lunix_s3::{is_transient, Backend, CasOutcome, Expect};

use super::decide::{decide, Decision, Observed};
use super::own::{OwnEntry, OwnRecord};
use super::state::{ms, Authority, Init, Sent};
use super::{
    AcquireError, AuditEvent, AuditSink, LeaseConfig, LeaseOwn, LeasePoints, NoPoints, StealResult,
    LEASE_GET_CAP,
};
use crate::chain::MAX_CLAIM_ROUNDS;

/// Who the lease names.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Owner {
    /// The host, 1 to 64 of `[a-z0-9.-]`.
    pub host: String,
    /// The cluster; empty is standalone.
    pub cluster: String,
}

/// How hard to try.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AcquireMode {
    /// A live lease of anyone is `LeaseHeld` at once.
    Normal,
    /// Poll a live lease until it expires or `max` passes on the clock.
    Wait {
        /// The longest to wait.
        max: Duration,
    },
    /// The audited `--steal`: swap a live lease. It voids the delete fence of
    /// the old owner (it may still have deletes in flight; M14), not the
    /// safety of the chain (its commits 412).
    Steal,
    /// `attach --reclaim`: take back our own unexpired lease at once, only
    /// with the local proof in `state/lease-own`.
    Reclaim,
}

/// The two numbers R4 gives the acquire.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AttachFloor {
    /// The verified chain's newest epoch (`Verified::tip_epoch`); 0 for none.
    pub chain_epoch: Epoch,
    /// `pins.max_epoch` as read before this attach.
    pub pins_max_epoch: u64,
}

impl AttachFloor {
    /// The freshness floor of the lease: `max(chain epoch, pins.max_epoch)`.
    pub fn fresh(&self) -> Epoch {
        Epoch(self.chain_epoch.0.max(self.pins_max_epoch))
    }
}

/// Takes the lease of one volume.
pub struct Acquirer {
    backend: Backend,
    codec: Arc<MetaSuite>,
    clock: Arc<dyn Clock>,
    volume: VolumeUuid,
    owner: Owner,
    cfg: LeaseConfig,
    points: Arc<dyn LeasePoints>,
}

/// One body this call sealed.
struct Try {
    epoch: u64,
    sent: Sent,
}

impl Acquirer {
    /// An acquirer for `volume` as `owner`; `backend` is scoped to the volume.
    pub fn new(
        backend: Backend,
        codec: Arc<MetaSuite>,
        clock: Arc<dyn Clock>,
        volume: VolumeUuid,
        owner: Owner,
        cfg: LeaseConfig,
    ) -> Self {
        Self {
            backend,
            codec,
            clock,
            volume,
            owner,
            cfg,
            points: Arc::new(NoPoints),
        }
    }

    /// Replaces the crash hook (tests).
    #[must_use]
    pub fn with_points(mut self, points: Arc<dyn LeasePoints>) -> Self {
        self.points = points;
        self
    }

    /// Takes the lease.
    ///
    /// # Errors
    /// [`AcquireError`].
    pub fn acquire(
        &self,
        floor: AttachFloor,
        mode: AcquireMode,
        own: Arc<dyn LeaseOwn>,
        audit: &dyn AuditSink,
    ) -> Result<Authority, AcquireError> {
        self.cfg.validate(self.backend.asynch().config())?;
        let key = self
            .backend
            .volume_key(&paths::lease())
            .map_err(AcquireError::Store)?;
        let fresh = floor.fresh();
        let started = self.clock.monotonic();
        let mut seen_epoch = 0u64;
        let mut tries: Vec<Try> = Vec::new();
        let mut ambiguous: Option<u64> = None;
        let mut rounds = 0u32;
        loop {
            if rounds >= MAX_CLAIM_ROUNDS {
                return Err(match ambiguous {
                    Some(e) => AcquireError::Ambiguous { epoch: Epoch(e) },
                    None => AcquireError::Starved { rounds },
                });
            }
            let got = match self.backend.get(&key, LEASE_GET_CAP) {
                Ok(g) => Some(g),
                Err(Error::NotFound { .. }) => None,
                Err(e) => {
                    return Err(match ambiguous {
                        Some(epoch) => AcquireError::Ambiguous {
                            epoch: Epoch(epoch),
                        },
                        None => AcquireError::Store(e),
                    })
                }
            };
            let mut record = own.load().map_err(AcquireError::Own)?;
            if let Some(g) = &got {
                // Our own write landed earlier (a lost response): bytes equal.
                if let Some(t) = tries
                    .iter()
                    .filter(|t| t.sent.bytes == g.body)
                    .min_by_key(|t| t.sent.sent)
                {
                    return Ok(self.won(&key, t, g.version.clone(), &own, &record));
                }
            }
            let lease = match &got {
                None => None,
                Some(g) => Some(self.open(&g.body, fresh)?),
            };
            if let Some(l) = &lease {
                seen_epoch = seen_epoch.max(l.epoch.0);
            }
            let reclaim_proof = got.as_ref().is_some_and(|g| record.holds(&g.body));
            let mint_base = fresh.0.max(record.max_epoch()).max(seen_epoch);
            let now = self.clock.now();
            let decision = decide(
                &Observed {
                    lease: lease.as_ref(),
                    now,
                    mint_base,
                    reclaim_proof,
                },
                &self.owner,
                mode,
                self.cfg.skew_allowance,
            );
            let (epoch, steal) = match decision {
                Decision::Exhausted { epoch } => {
                    return Err(AcquireError::EpochExhausted {
                        epoch: Epoch(epoch),
                    })
                }
                Decision::Held => {
                    let Some(l) = lease else {
                        return Err(AcquireError::Store(Error::Invalid {
                            why: "held without a lease",
                        }));
                    };
                    // An attempt of ours may still land: say so, do not report
                    // someone else's lease as the answer.
                    if let Some(e) = ambiguous {
                        return Err(AcquireError::Ambiguous { epoch: Epoch(e) });
                    }
                    if let AcquireMode::Wait { max } = mode {
                        let waited = self.clock.monotonic().saturating_sub(started);
                        if waited < max {
                            self.clock
                                .sleep(self.cfg.poll().min(max.saturating_sub(waited)));
                            continue;
                        }
                    }
                    return Err(AcquireError::LeaseHeld {
                        host: l.host,
                        cluster: l.cluster,
                        epoch: l.epoch,
                        deadline: l.deadline,
                    });
                }
                Decision::Create { epoch } => (epoch, false),
                Decision::Swap { epoch, steal } => (epoch, steal),
            };
            rounds = rounds.saturating_add(1);
            if steal {
                let (from_host, from_cluster, from_epoch) = lease
                    .as_ref()
                    .map_or((String::new(), String::new(), Epoch(0)), |l| {
                        (l.host.clone(), l.cluster.clone(), l.epoch)
                    });
                audit
                    .record(&AuditEvent::StealIntent {
                        volume: self.volume,
                        from_host,
                        from_cluster,
                        from_epoch,
                        new_epoch: Epoch(epoch),
                    })
                    .map_err(AcquireError::Audit)?;
            }
            // Monotonic first, then wall: the validity never outlives the
            // deadline in the body.
            let sent = self.clock.monotonic();
            let wall = self.clock.now();
            let deadline = TimeMs(wall.0.saturating_add(ms(self.cfg.ttl)));
            let body = Lease {
                released: false,
                epoch: Epoch(epoch),
                deadline,
                host: self.owner.host.clone(),
                cluster: self.owner.cluster.clone(),
                transferred_to: None,
            };
            let bytes = Bytes::from(self.codec.seal_lease(&body).map_err(AcquireError::Store)?);
            // Durable before the CAS (FZ4): a crash from here on leaves the
            // proof for the lease body we may have written.
            // The body read, and this call's tries: any of them may stand.
            let mut protected: Vec<OwnEntry> = tries
                .iter()
                .map(|t| OwnEntry::of(t.epoch, &t.sent.bytes))
                .collect();
            protected.extend(got.as_ref().and_then(|g| record.entry_of(&g.body)));
            if !record.push(OwnEntry::of(epoch, &bytes), &protected) {
                return Err(AcquireError::Own(Error::Refused {
                    why: "state/lease-own has no room for another attempt",
                }));
            }
            own.store(&record).map_err(AcquireError::Own)?;
            lunix_iface::crashpoint!("lease.acquire.before_cas");
            self.points
                .hit("lease.acquire.before_cas")
                .map_err(AcquireError::Store)?;
            tries.push(Try {
                epoch,
                sent: Sent {
                    bytes: bytes.clone(),
                    sent,
                    deadline,
                    extends: true,
                },
            });
            let expect = match &got {
                None => Expect::Absent,
                Some(g) => Expect::Version(g.version.clone()),
            };
            let r = self.backend.put_cas(&key, bytes.clone(), expect);
            lunix_iface::crashpoint!("lease.acquire.after_cas");
            self.points
                .hit("lease.acquire.after_cas")
                .map_err(AcquireError::Store)?;
            let (won_version, result) = match r {
                Ok(CasOutcome::Won(v)) => (Some(v), StealResult::Won),
                Ok(CasOutcome::Lost | CasOutcome::Missing) => (None, StealResult::Lost),
                Err(e) if is_transient(&e) => {
                    ambiguous = Some(epoch);
                    // Settle by bytes: the write may have landed.
                    match self.backend.get(&key, LEASE_GET_CAP) {
                        Ok(g) if g.body == bytes => (Some(g.version), StealResult::Won),
                        // Not there now does not mean it never will be, nor
                        // that it never was.
                        Ok(_) | Err(_) => (None, StealResult::Unknown),
                    }
                }
                Err(e) => {
                    return Err(AcquireError::Store(e));
                }
            };
            if steal {
                if let Err(e) = audit.record(&AuditEvent::StealDone {
                    new_epoch: Epoch(epoch),
                    result,
                }) {
                    tracing::warn!(error = %e, "audit log: steal result not recorded");
                }
            }
            if let Some(v) = won_version {
                let Some(t) = tries.last() else {
                    return Err(AcquireError::Starved { rounds });
                };
                return Ok(self.won(&key, t, v, &own, &record));
            }
        }
    }

    fn open(&self, bytes: &[u8], fresh: Epoch) -> Result<Lease, AcquireError> {
        match self.codec.open_lease_fresh(bytes, fresh) {
            Ok(l) => Ok(l),
            Err(e) if e.kind() == ErrorKind::Refused => match self.codec.open_lease(bytes) {
                Ok(l) => Err(AcquireError::LeaseStale {
                    lease_epoch: l.epoch,
                    floor: fresh,
                }),
                Err(e) => Err(AcquireError::Unauthenticated(e)),
            },
            Err(e) => Err(AcquireError::Unauthenticated(e)),
        }
    }

    fn won(
        &self,
        key: &lunix_s3::ObjectKey,
        t: &Try,
        version: lunix_s3::Version,
        own: &Arc<dyn LeaseOwn>,
        record: &OwnRecord,
    ) -> Authority {
        tracing::info!(epoch = t.epoch, "lease acquired: claiming");
        Authority::new(Init {
            backend: self.backend.clone(),
            codec: self.codec.clone(),
            clock: self.clock.clone(),
            cfg: self.cfg,
            volume: self.volume,
            me: self.owner.clone(),
            epoch: Epoch(t.epoch),
            key: key.clone(),
            points: self.points.clone(),
            own: own.clone(),
            record: record.clone(),
            confirmed: OwnEntry::of(t.epoch, &t.sent.bytes),
            version,
            deadline: t.sent.deadline,
            sent: t.sent.sent,
        })
    }
}
