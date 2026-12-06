//! The seams between the engine and a backend (phase 2, plan 02 M0).
//!
//! The engine, GC and the space ladder never depend on the S3 client or on
//! tokio (ADR-18; `tools/check-features.sh` checks it). A bucket reaches them
//! only through the traits here, which `lunix-sync` implements and `lunixd`
//! wires. A volume with no backend runs with the defaults below
//! ([`NoAuthority`], [`NoObserver`]), so the local-only path is unchanged.
//!
//! | item | called by | implemented by | thread class |
//! |---|---|---|---|
//! | [`CommitObserver`] | `lunix-engine::coord`, right after C6 and before C7 | `lunix-sync::publish` | coordinator; must not block |
//! | [`AuthorityState`] | the write path (park), status, GC, eviction | `lunix-sync` | any thread, including queue threads; non-blocking |
//! | [`ControlCommits`] (`seal`, then `install`) | `lunix-sync::backendadd` and attach | `lunix-engine` | control; blocks |
//!
//! The additions that live next to older traits are
//! [`PinKind::Unpublished`](crate::store::PinKind::Unpublished) (store),
//! [`RemoteDeleter`](crate::gc::RemoteDeleter) (gc) and
//! [`SpacePressure`](crate::space::SpacePressure) (space).

use std::time::Duration;

use lunix_format::commit::Backend;
use lunix_format::{CommitSeq, Epoch, PackId, RunId, SegId, TimeMs, WriteSeq};

use crate::error::Result;

/// What the coordinator knows about a commit that is durable locally (C6).
///
/// The publisher copies the commit and everything it names to the authority
/// (plan 02, M7).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CommitPublished {
    /// The commit's position in the chain.
    pub commit_seq: CommitSeq,
    /// The write sequence the cut covers (`cut_seq` of the commit).
    pub cut_seq: WriteSeq,
    /// The owner epoch written into the commit.
    pub epoch: Epoch,
    /// The commit's `created_at`.
    pub created_at: TimeMs,
    /// Segments the cut sealed.
    pub new_segments: Vec<SegId>,
    /// Map packs the cut sealed.
    pub map_packs: Vec<PackId>,
    /// Index runs the cut produced.
    pub index_runs: Vec<RunId>,
    /// Size of the commit object in bytes.
    pub commit_bytes: u64,
    /// Total size of the segments, map packs and index runs above.
    pub object_bytes: u64,
    /// Journal bytes admitted up to this cut, from the start of the volume's
    /// current attach: the unsynced figure is the difference between this
    /// value now and at the authority tip's cut.
    pub bytes_admitted: u64,
}

/// Told about every locally durable commit, in commit order.
///
/// **Thread:** the coordinator, between C6 and C7, under its mutex.
/// **Blocks:** never; an implementation enqueues and returns. It cannot fail
/// the commit, which is already durable, so it returns nothing.
pub trait CommitObserver: Send + Sync {
    /// The commit `info` is durable locally.
    fn committed(&self, info: &CommitPublished);
}

/// Ignores every commit: the observer of a volume with no backend.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoObserver;

impl CommitObserver for NoObserver {
    fn committed(&self, _info: &CommitPublished) {}
}

/// Whether this host may still write, as the lease decides (DESIGN 8.5).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FenceState {
    /// The lease is held and was renewed in time.
    Live,
    /// No successful renewal by `valid_until`: writes park, reads continue,
    /// and a successful renewal returns to [`Live`](Self::Live).
    Fencing {
        /// The monotonic time (`Clock::monotonic`) the state began.
        since: Duration,
    },
    /// Another epoch took the lease, or the grace ran out. Terminal for this
    /// attach: the device is read-only until detach and a fresh attach.
    Fenced,
}

impl FenceState {
    /// True when a guest write may be admitted.
    pub fn admits_writes(self) -> bool {
        matches!(self, Self::Live)
    }

    /// True in the terminal state.
    pub fn is_fenced(self) -> bool {
        matches!(self, Self::Fenced)
    }
}

/// The authority's state, readable without blocking.
///
/// **Thread:** any, including queue threads. **Blocks:** never (atomics).
/// An implementation never makes a reader wait for the network; a value is as
/// fresh as the last event that updated it.
pub trait AuthorityState: Send + Sync {
    /// The owner epoch of this attach; 0 for a volume with no backend.
    fn epoch(&self) -> Epoch;

    /// The lease state. A volume with no backend is always `Live`.
    fn fence(&self) -> FenceState;

    /// The newest commit this host has verified or published on the
    /// authority; `None` when there is no authority or no commit confirmed.
    fn authority_tip(&self) -> Option<CommitSeq>;

    /// The `cut_seq` of the newest commit published and confirmed on the
    /// authority; `None` when there is no authority or none confirmed.
    fn published_cut_seq(&self) -> Option<WriteSeq>;
}

/// The authority of a volume with no backend: epoch 0, always `Live`, nothing
/// published.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoAuthority;

impl AuthorityState for NoAuthority {
    fn epoch(&self) -> Epoch {
        Epoch(0)
    }

    fn fence(&self) -> FenceState {
        FenceState::Live
    }

    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }

    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}

/// The body of a CONFIG commit the caller wants appended (the commit header
/// is the engine's: parent hash, epoch, `created_at`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConfigSpec {
    /// Rises by 1 per CONFIG or TRANSFER; at least 1.
    pub config_version: u64,
    /// The volume is detached from its backends (ADR-26).
    pub detached: bool,
    /// Authority backend id; empty only when detached with no backends.
    pub authority: String,
    /// Version of the policy body; 0 iff `policy` is empty.
    pub policy_ver: u16,
    /// Backends sorted by id, ids unique.
    pub backends: Vec<Backend>,
    /// Opaque policy body.
    pub policy: Vec<u8>,
}

/// A commit that is not a FULL cut. It carries the **slot** the caller
/// reconciled with the authority (the reconciled tip plus 1, never a bare
/// local tip plus 1).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ControlKind {
    /// An EPOCH commit: this attach's first commit.
    Epoch {
        /// The slot (`commit_seq`) it takes.
        slot: CommitSeq,
        /// The backend that holds authority, if named.
        authority: Option<String>,
    },
    /// A CONFIG commit.
    Config {
        /// The slot (`commit_seq`) it takes.
        slot: CommitSeq,
        /// The body.
        config: ConfigSpec,
    },
}

impl ControlKind {
    /// The slot the commit takes.
    pub fn slot(&self) -> CommitSeq {
        match self {
            Self::Epoch { slot, .. } | Self::Config { slot, .. } => *slot,
        }
    }
}

/// A control commit sealed but not yet installed locally: its slot and the
/// exact bytes that go to the bucket and then to the local commit store.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SealedControl {
    seq: CommitSeq,
    bytes: Vec<u8>,
}

impl SealedControl {
    /// Wraps sealed commit `bytes` for slot `seq`. Only an implementation of
    /// [`ControlCommits`] has meaningful bytes to give it; `install` refuses
    /// any it did not seal.
    pub fn new(seq: CommitSeq, bytes: Vec<u8>) -> Self {
        Self { seq, bytes }
    }

    /// The slot (`commit_seq`) of the commit.
    pub fn seq(&self) -> CommitSeq {
        self.seq
    }

    /// The sealed commit object, as stored.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Seals and installs EPOCH and CONFIG commits on the local chain, in two
/// steps so that **the EPOCH is on the bucket before the local write** (the
/// bucket is the arbiter; plan 02, "Attach reconcile"): the caller seals,
/// puts the bytes on the bucket, and only then installs the same bytes
/// locally.
///
/// **Thread:** control. **Blocks:** yes: both steps take the coordinator mutex
/// between cuts, so no cut is in flight. Neither changes the map or the
/// journal. After `install` the engine's tip and `chain_floor` bookkeeping
/// treat the commit as part of the chain.
pub trait ControlCommits: Send + Sync {
    /// Builds and seals the commit at `kind.slot()` with the epoch of the
    /// authority and returns it. **No local effect:** nothing is written, the
    /// tip does not move, and a sealed commit that is never installed leaves
    /// no trace.
    ///
    /// # Errors
    /// `Invalid` when the slot is not the engine's tip plus 1, `ReadOnly` when
    /// the volume is read-only or `Fenced`, `Closed` after shutdown.
    fn seal(&self, kind: ControlKind) -> Result<SealedControl>;

    /// Writes exactly the bytes of `sealed` durably to the commit store, after
    /// the caller has put them on the bucket, and returns its `commit_seq`.
    ///
    /// # Errors
    /// `Refused` when the bytes are not a commit this engine sealed for that
    /// slot (nothing is written), `Invalid` when the slot is no longer the
    /// tip plus 1, `ReadOnly`, `Closed`, `Io` and `NoSpace` from the store.
    fn install(&self, sealed: &SealedControl) -> Result<CommitSeq>;
}
