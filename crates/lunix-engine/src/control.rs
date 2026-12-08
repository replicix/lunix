//! Control commits on the local chain (plan 02 M8 item 6, `ControlCommits`).
//!
//! `hold` does not keep the coordinator mutex for the hold's life (the ladder,
//! the GC entries, status and the collector all wait on it): it sets
//! `Coord::hold` under the mutex and lets go, and `commit_once` answers
//! [`CommitOutcome::Held`] while it is set. Writes still enter the journal.
//! `seal` builds and seals, with no local effect; `install` and `adopt` write
//! the commit store and then the in-memory chain (`chain_tip`, `retained`): a
//! crash between the two is a restart, which derives the chain tip from the
//! store. Neither touches the map, the journal, the index, the checkpoint
//! hint (N-2: the old hint stays valid, `last_commit_seq` is not above the
//! chain tip) or the rollback floor (M5's `claim` raises it).
//!
//! **Behind (M-1).** A held open with a backend whose local chain tip is below
//! the rollback floor (the attach raised the floor to the bucket's tip, and a
//! crash between the EPOCH's PUT and its local install left the chain short)
//! accepts only `adopt` until the chain reaches the floor's height, where the
//! hash must equal the floor's (else the adopt is refused as a fork and nothing
//! is written). `seal`, `install` and every cut are refused meanwhile. A hold
//! cannot refuse to be dropped, so dropping it changes nothing: cuts stay
//! `Held` while behind. The way out of a rejected adoption is
//! [`Engine::abandon`].
//!
//! Lock order: see the top of `coord.rs` (the coordinator, then the commit store
//! (`put`), then the space gate's ledger; the id allocator is lock-free of
//! both).

use std::io::Read;
use std::sync::Arc;

use lunix_format::commit::{Commit, CommitKind, CommonHeader, ConfigCommit, EpochCommit};
use lunix_format::{CommitSeq, Epoch, ObjId, TimeMs};
use lunix_iface::space::SpaceKind;
use lunix_iface::sync::{ControlCommits, ControlHold, ControlKind, FenceState, SealedControl};
use lunix_iface::{Error, Result};

use crate::coord::{ChainTip, Coord};
use crate::engine::{Engine, Inner};

/// The refusal `adopt` answers for a fork (review S-5): the adopted chain is
/// not the one the local chain or the rollback floor recorded. One value for
/// both ways to see it (the hash at the floor's height differs, or the commit
/// does not link to the local tip while the open is behind), so a caller
/// compares `why` with it ([`is_fork`]) to choose between setting the chain
/// aside and stopping for the operator. A typed `Fork` in the iface is M13's.
pub const FORK_REFUSED: &str = "fork: the adopted chain is not the one the local chain recorded";

/// Whether `e` is the refusal for a fork ([`FORK_REFUSED`]).
#[must_use]
pub fn is_fork(e: &Error) -> bool {
    matches!(e, Error::Refused { why } if *why == FORK_REFUSED)
}

const NOT_LINKED: &str = "the commit does not link to the local tip";

/// The guard inside a [`ControlHold`]: clears `Coord::hold` when dropped.
pub(crate) struct HoldGuard {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        let mut co = self.inner.lock_coord();
        if co.hold == Some(self.id) {
            co.hold = None;
            // A seal never outlives the hold it was made under.
            co.sealed = None;
        }
    }
}

/// Sixteen bytes from the operating system's CSPRNG: the claim nonce of an
/// EPOCH (FREEZE, signed off 2026-12-07). An error fails the seal; there is no
/// fallback to a weaker source.
fn claim_nonce() -> Result<[u8; 16]> {
    let mut nonce = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    Ok(nonce)
}

impl Inner {
    /// What every control call needs before it looks at the hold: the engine
    /// is open and writable and the lease is not `Fenced`.
    fn control_open(&self) -> Result<()> {
        if self.closing.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::Closed);
        }
        if self.read_only() || matches!(self.authority.fence(), FenceState::Fenced) {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    /// `hold` is this engine's hold in force, not another engine's or a
    /// dropped one.
    fn current_hold(&self, co: &Coord, hold: &ControlHold) -> Result<()> {
        match hold.guard::<HoldGuard>() {
            Some(g) if std::ptr::eq(Arc::as_ptr(&g.inner), self) && co.hold == Some(g.id) => Ok(()),
            _ => Err(Error::invalid(
                "the hold is not this engine's hold in force",
            )),
        }
    }

    /// The `config_version` the next CONFIG takes: the newest CONFIG or
    /// TRANSFER of the local chain plus 1 (an adopted one counted). The window
    /// is looked at first, then the store below `chain_floor` (holes are
    /// legal there: GC deletes below the floor and keeps the newest CONFIG). A
    /// commit that does not open ends the call: a CONFIG that cannot be read
    /// must not read as "none".
    fn next_config_version(&self, co: &Coord) -> Result<u64> {
        let version_of = |c: &Commit| match c {
            Commit::Config(c) => Some(c.config_version),
            Commit::Transfer(t) => Some(t.config_version),
            Commit::Full(_) | Commit::Delta(_) | Commit::Epoch(_) => None,
        };
        let newest = match co.retained.iter().rev().find_map(version_of) {
            Some(v) => Some(v),
            None => {
                let mut below: Vec<_> = self
                    .commits
                    .list()?
                    .into_iter()
                    .filter(|i| i.seq < co.tip.chain_floor)
                    .collect();
                below.sort_by_key(|i| i.seq);
                let mut found = None;
                for info in below.iter().rev() {
                    let bytes = self.commits.get(info.seq)?;
                    let commit = self.commit_codec.open_commit(info.seq, &bytes)?;
                    if let Some(v) = version_of(&commit) {
                        found = Some(v);
                        break;
                    }
                }
                found
            }
        };
        newest
            .map_or(Some(1), |v| v.checked_add(1))
            .ok_or(Error::invalid("config_version cannot rise"))
    }

    /// Steps 2 to 4 of `adopt` (also of `install`): the bytes open at `seq`,
    /// are an EPOCH or CONFIG, and link to the chain tip.
    fn open_control(&self, co: &Coord, seq: CommitSeq, bytes: &[u8]) -> Result<Commit> {
        let commit = self
            .commit_codec
            .open_commit(seq, bytes)
            .map_err(|_| Error::Refused {
                why: "the bytes do not open as the commit of this slot",
            })?;
        match commit.kind() {
            CommitKind::Epoch | CommitKind::Config => {}
            CommitKind::Full | CommitKind::Delta | CommitKind::Transfer => {
                return Err(Error::Refused {
                    why: "only an EPOCH or CONFIG commit goes through a control call",
                });
            }
        }
        let c = commit.common();
        if c.parent_seq() != Some(co.chain_tip.seq) || c.parent_hash != co.chain_tip.hash {
            return Err(Error::Refused { why: NOT_LINKED });
        }
        if c.epoch < co.chain_tip.epoch {
            return Err(Error::Refused {
                why: "the commit's epoch is below the local tip's",
            });
        }
        Ok(commit)
    }

    /// The slot after the chain tip, which every control call works on.
    fn next_slot(co: &Coord) -> Result<CommitSeq> {
        co.chain_tip.seq.next().map_err(Error::from)
    }

    /// Writes `bytes` to the commit store, then moves the in-memory chain tip:
    /// the second half of `install` and `adopt`.
    fn record(&self, co: &mut Coord, commit: Commit, bytes: &[u8]) -> Result<CommitSeq> {
        let common = *commit.common();
        let seq = common.commit_seq;
        self.commits.put(seq, bytes)?;
        co.chain_tip = ChainTip {
            seq,
            hash: self.commit_codec.object_hash(bytes),
            epoch: common.epoch,
            created_at: common.created_at,
        };
        if commit.kind() == CommitKind::Config {
            co.newest_config = Some(seq);
        }
        co.retained.push(commit);
        co.sealed = None;
        // The file is durable and exists: the ledger counts it as recovery
        // would. A refusal here is no reason to undo a durable commit.
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if let Err(e) = self.space.charge(SpaceKind::Commits, len) {
            tracing::warn!(error = %e, commit = seq.0, "ledger charge of a control commit failed");
        }
        Ok(seq)
    }
}

impl Engine {
    /// The hold an open with `EngineConfig::start_held` took, once: `None`
    /// when the open took none or it was handed out already. A held engine
    /// cannot be forgotten about: the hold exists from the open, so `hold`
    /// answers `Busy` until this token is dropped.
    pub fn take_initial_hold(&self) -> Option<ControlHold> {
        let mut co = self.inner.lock_coord();
        if !co.initial_hold_pending {
            return None;
        }
        co.initial_hold_pending = false;
        let id = co.hold?;
        Some(ControlHold::new(HoldGuard {
            inner: Arc::clone(&self.inner),
            id,
        }))
    }

    /// Whether a sealed control commit is waiting to be installed (the
    /// instance remembers the one `seal` last returned). For tests of when
    /// that memory clears: `install`, `adopt`, a second `seal`, the end of the
    /// hold (N-8).
    #[doc(hidden)]
    pub fn pending_seal(&self) -> bool {
        self.inner.lock_coord().sealed.is_some()
    }

    /// M-2: ends this engine without a cut while `hold` is still alive, so no
    /// cut can start before the engine is gone: after `Engine::open`, a
    /// reconcile outcome other than (a), (b) or (c) (`Raced`, a set-aside
    /// local chain) leaves the map, the chain tip, the overlay and the
    /// journal replay describing history that is about to be set aside, and
    /// the first FULL after the hold would carry it. The caller then restarts
    /// the attach at step 1 with a new open.
    ///
    /// The threads are stopped before `hold` is dropped; nothing is written.
    ///
    /// # Errors
    /// `Invalid` when `hold` is not this engine's hold in force. The engine
    /// is dropped, still without a cut, either way.
    pub fn abandon(self, hold: ControlHold) -> Result<()> {
        let verdict = {
            let co = self.inner.lock_coord();
            self.inner.current_hold(&co, &hold)
        };
        // No collector call starts from here on.
        self.inner
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        self.stop_threads();
        drop(self);
        drop(hold);
        verdict
    }
}

impl ControlCommits for Engine {
    fn hold(&self) -> Result<ControlHold> {
        let inner = &self.inner;
        inner.control_open()?;
        let mut co = inner.lock_coord();
        if co.hold.is_some() {
            return Err(Error::Busy {
                what: "a control hold lives",
            });
        }
        co.next_hold = co
            .next_hold
            .checked_add(1)
            .ok_or(Error::invalid("hold ids"))?;
        let id = co.next_hold;
        co.hold = Some(id);
        Ok(ControlHold::new(HoldGuard {
            inner: Arc::clone(inner),
            id,
        }))
    }

    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> Result<SealedControl> {
        let inner = &self.inner;
        inner.control_open()?;
        let mut co = inner.lock_coord();
        inner.current_hold(&co, hold)?;
        if co.behind.is_some() {
            return Err(Error::invalid(
                "behind the rollback floor: only adopt is accepted",
            ));
        }
        let slot = Inner::next_slot(&co)?;
        if kind.slot() != slot {
            return Err(Error::invalid("the slot is not the chain tip plus 1"));
        }
        let lease = inner.authority.epoch();
        let epoch = kind.epoch();
        if epoch != lease || epoch == Epoch(0) {
            return Err(Error::invalid("the epoch is not the lease epoch"));
        }
        if epoch.0 >= ObjId::EPOCH_LIMIT - 1 || epoch < co.chain_tip.epoch {
            return Err(Error::invalid("the epoch does not fit the chain"));
        }
        let common = CommonHeader {
            kind: match kind {
                ControlKind::Epoch { .. } => CommitKind::Epoch,
                ControlKind::Config { .. } => CommitKind::Config,
            },
            commit_seq: slot,
            epoch,
            parent_hash: co.chain_tip.hash,
            // D17 writer clamp: never before the parent.
            created_at: TimeMs(inner.clock.now().0.max(co.chain_tip.created_at.0)),
        };
        let commit = match kind {
            ControlKind::Epoch { authority, .. } => Commit::Epoch(EpochCommit {
                common,
                claim_nonce: claim_nonce()?,
                authority,
            }),
            ControlKind::Config { config, .. } => {
                // Every commit of epoch `e` has an EPOCH of `e` below it, and
                // epochs never decrease: the chain tip at `e` proves one, and
                // so does an EPOCH of `e` in the window.
                let epoch_below = co.chain_tip.epoch == epoch
                    || co
                        .retained
                        .iter()
                        .any(|c| matches!(c, Commit::Epoch(_)) && c.common().epoch == epoch);
                if !epoch_below {
                    return Err(Error::invalid(
                        "a CONFIG needs an EPOCH of the lease epoch below it",
                    ));
                }
                if config.config_version != inner.next_config_version(&co)? {
                    return Err(Error::invalid(
                        "config_version is not the newest CONFIG's plus 1",
                    ));
                }
                Commit::Config(ConfigCommit {
                    common,
                    config_version: config.config_version,
                    detached: config.detached,
                    authority: config.authority,
                    policy_ver: config.policy_ver,
                    backends: config.backends,
                    policy: config.policy,
                })
            }
        };
        // The body's own invariants (sorted backends, one authority, the
        // policy rule) are the format's: a body that breaks them is the
        // caller's bug, not a store error.
        commit
            .encode_body(&mut Vec::new())
            .map_err(|_| Error::invalid("the commit body breaks the format's invariants"))?;
        let sealed = inner.commit_codec.seal_commit(&commit)?;
        co.sealed = Some((slot, sealed.hash));
        Ok(SealedControl::new(slot, sealed.bytes))
    }

    fn install(&self, hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq> {
        let inner = &self.inner;
        inner.control_open()?;
        let mut co = inner.lock_coord();
        inner.current_hold(&co, hold)?;
        if co.behind.is_some() {
            return Err(Error::invalid(
                "behind the rollback floor: only adopt is accepted",
            ));
        }
        let seq = sealed.seq();
        if seq != Inner::next_slot(&co)? {
            return Err(Error::invalid("the slot is not the chain tip plus 1"));
        }
        // Only what this instance sealed for the slot: what tells this
        // owner's EPOCH from a rival's of the same epoch.
        let hash = inner.commit_codec.object_hash(sealed.bytes());
        if co.sealed != Some((seq, hash)) {
            return Err(Error::Refused {
                why: "the bytes were not sealed by this instance for this slot",
            });
        }
        let commit = inner.open_control(&co, seq, sealed.bytes())?;
        if commit.common().epoch != inner.authority.epoch() {
            return Err(Error::Refused {
                why: "the commit's epoch is not the lease epoch",
            });
        }
        let epoch = commit.common().epoch;
        let is_epoch = commit.kind() == CommitKind::Epoch;
        // S-4 (M-6 on the live flip): an own EPOCH gives the volume a backend.
        // The pressure source and the observer are fixed at open, so a volume
        // opened without them (a local volume) cannot take one: no `B_max`
        // bound would hold and nothing would say so.
        if is_epoch
            && inner
                .unsynced
                .as_ref()
                .is_none_or(|p| p.unsynced_max() == 0)
        {
            return Err(Error::Refused {
                why: "an own EPOCH needs a pressure source with a non-zero B_max: reopen with one",
            });
        }
        let seq = inner.record(&mut co, commit, sealed.bytes())?;
        if is_epoch {
            // S-3, G27: an own EPOCH installed live (a local volume taking its
            // first backend: the epoch goes 0 to `e` under the hold) puts every
            // later id of this tenure above every id of an older epoch, as the
            // open does for a restart. The base counts as taken.
            inner.dir.ids().observe((epoch.0 << 40) | 1);
        }
        Ok(seq)
    }

    fn adopt(&self, hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> {
        let inner = &self.inner;
        inner.control_open()?;
        let mut co = inner.lock_coord();
        inner.current_hold(&co, hold)?;
        if seq != Inner::next_slot(&co)? {
            return Err(Error::invalid("the slot is not the chain tip plus 1"));
        }
        let commit = match inner.open_control(&co, seq, bytes) {
            // Behind, the local chain is a prefix of the bucket's (the floor
            // says so): a commit that does not link is a fork, not noise.
            Err(Error::Refused { why }) if why == NOT_LINKED && co.behind.is_some() => {
                tracing::error!(seq = seq.0, "fork: the adopted commit does not link to the local tip while behind the floor");
                return Err(Error::Refused { why: FORK_REFUSED });
            }
            r => r?,
        };
        // The epoch never decreases and is strictly below this tenure's: an
        // equal one is a rival's.
        if commit.common().epoch >= inner.authority.epoch() {
            return Err(Error::Refused {
                why: "the commit's epoch is not below the lease epoch",
            });
        }
        // M-1: at the floor's height the chain must be the one the floor
        // recorded; the links below are proved by the parent hashes. Checked
        // before anything is written.
        let reaches_floor = match &co.behind {
            Some(f) if seq == f.max_commit_seq => {
                if inner.commit_codec.object_hash(bytes) != f.tip_hash {
                    tracing::error!(
                        floor = f.max_commit_seq.0,
                        "fork: the adopted chain does not pass through the commit the floor recorded"
                    );
                    return Err(Error::Refused { why: FORK_REFUSED });
                }
                true
            }
            Some(_) | None => false,
        };
        let seq = inner.record(&mut co, commit, bytes)?;
        if reaches_floor {
            co.behind = None;
        }
        Ok(seq)
    }
}
