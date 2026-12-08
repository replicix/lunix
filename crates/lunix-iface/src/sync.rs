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
//! | [`ControlCommits`] (`hold`, `seal`, `install`, `adopt`) | `lunix-sync::backendadd` and attach | `lunix-engine` | control; blocks |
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
    /// Index runs durable before this cut (the `index_packs[]` the commit
    /// names, D3 lag rule), not the run the cut itself persists afterwards: that
    /// one belongs to the next FULL. The publisher ignores this field and reads
    /// the lists from the commit it uploads (M7, D2).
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
///
/// **An edge hint, not the source of truth:** the publisher re-derives its
/// backlog from durable state (the local commits above the authority tip), so
/// a bounded queue may coalesce or drop a notification without losing a
/// commit.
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
    /// The lease is held but the EPOCH commit of this attach is not confirmed
    /// yet (reconcile and backlog publish may take minutes). Writes park,
    /// reads continue, and no destructive step runs (I12). Leaves only for
    /// [`Live`](Self::Live), through the claim's confirmation, or for
    /// [`Fenced`](Self::Fenced).
    Claiming,
    /// The lease is held, the EPOCH is confirmed and it was renewed in time.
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

    /// The end of this owner's validity on its own monotonic clock
    /// (`Clock::monotonic`); `None` without a backend. The write path
    /// compares the clock with this value itself instead of trusting a state
    /// another thread may set only after it wakes.
    fn valid_until(&self) -> Option<Duration>;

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

    fn valid_until(&self) -> Option<Duration> {
        None
    }

    fn authority_tip(&self) -> Option<CommitSeq> {
        None
    }

    fn published_cut_seq(&self) -> Option<WriteSeq> {
        None
    }
}

/// The body of a CONFIG commit the caller wants sealed (the commit header is
/// the engine's: parent hash, `created_at`). The invariants of the format
/// (backends sorted and unique, `policy_ver == 0` iff `policy` is empty) are
/// checked by `seal`, which returns `Invalid` for a body that breaks them.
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
/// local tip plus 1) and the **lease epoch** it is sealed with, which must
/// equal [`AuthorityState::epoch`] of this attach (`seal` refuses another).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ControlKind {
    /// An EPOCH commit: this attach's first commit.
    Epoch {
        /// The slot (`commit_seq`) it takes.
        slot: CommitSeq,
        /// The lease epoch of the commit.
        epoch: Epoch,
        /// The backend that holds authority, if named.
        authority: Option<String>,
    },
    /// A CONFIG commit.
    Config {
        /// The slot (`commit_seq`) it takes.
        slot: CommitSeq,
        /// The lease epoch of the commit.
        epoch: Epoch,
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

    /// The lease epoch the commit is sealed with.
    pub fn epoch(&self) -> Epoch {
        match self {
            Self::Epoch { epoch, .. } | Self::Config { epoch, .. } => *epoch,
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
    /// Wraps commit `bytes` for slot `seq`. Constructing one proves nothing:
    /// [`ControlCommits::install`] accepts only what its own `seal` returned.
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

/// Proof that no cut can start: returned by [`ControlCommits::hold`], dropped
/// to let cuts resume. Writes still enter the journal while it lives (and park
/// when the journal is full, as under any cut backlog).
#[must_use = "a dropped hold lets cuts resume"]
pub struct ControlHold {
    guard: Box<dyn std::any::Any + Send>,
}

impl ControlHold {
    /// Wraps the implementation's guard; dropping the hold drops it.
    pub fn new<G: Send + 'static>(guard: G) -> Self {
        Self {
            guard: Box::new(guard),
        }
    }

    /// The implementation's guard, when it is a `G`: how an implementation
    /// tells its own hold from another's (or from none) when a call hands one
    /// back to it.
    pub fn guard<G: 'static>(&self) -> Option<&G> {
        self.guard.downcast_ref::<G>()
    }
}

impl std::fmt::Debug for ControlHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlHold")
    }
}

/// Seals, installs and adopts EPOCH and CONFIG commits on the local chain.
///
/// The order is **bucket first** (the bucket is the arbiter; plan 02, "Attach
/// reconcile" and M9): under a [`hold`](Self::hold), the caller `seal`s, puts
/// the bytes on the bucket, and only then `install`s the same bytes locally.
/// `adopt` writes a control commit that **another tenure** put on the bucket.
/// A write of a control commit to `state/commits/` goes through this trait and
/// no other path.
///
/// **Thread:** control. **Blocks:** `hold` waits for a cut in flight; the
/// other methods do local work only. None changes the map or the journal.
/// After `install` or `adopt` the engine's tip and `chain_floor` bookkeeping
/// treat the commit as part of the chain.
///
/// # The hold
///
/// No cut may take the slot between `seal`, the bucket PUT and `install`: a
/// FULL cut at that slot in the window would leave the local chain divergent
/// from the bucket on a healthy run (the next attach would set it aside and
/// lose acknowledged writes). So every method but `hold` takes `&ControlHold`.
/// `hold` is `Busy` while another hold lives. An engine opened with a pending
/// intent (M9) starts held. `Invalid` from `install` after a successful PUT
/// is a caller bug, never a normal outcome.
///
/// # Which call, per path
///
/// Epochs never repeat across tenures: every lease acquire (M6) raises the
/// epoch above the lease, the chain and the pin, so a restart always has a
/// **higher** epoch than its predecessor's commits.
///
/// | path | bytes | call |
/// |---|---|---|
/// | PUT created, or 412 with a byte-equal occupant (same process) | own seal | `install` |
/// | restart after `backendadd.after_epoch` or `epoch.after_put`; reconcile (c) | predecessor's, lower epoch | `adopt` |
/// | 412, lower-epoch EPOCH or CONFIG occupant (M5 `claim_epoch`) | zombie's | `adopt`, then `seal` at the next slot |
/// | 412, lower-epoch FULL occupant | zombie's | neither: attach reconcile (d) or (e), then `seal` |
/// | 412, equal or higher epoch, not byte-equal | a rival's | neither: `Fenced` |
///
/// After an `adopt` the resumed tenure has no EPOCH of its own: M9 resume
/// seals its own EPOCH at the slot after the adopted one, and only then its
/// CONFIG.
///
/// # What `install` accepts
///
/// `install` is the same-process second half of `seal`; **a restart never
/// calls it**, and the caller never passes it bytes read from the bucket. It
/// accepts exactly the bytes a `seal` of this instance returned for the slot
/// (the instance remembers the `object_hash` of each seal; nothing survives a
/// restart), and still checks them like `adopt` does, with step 5 below
/// replaced by `epoch` equal to the lease epoch:
///
/// 1. `seq` is the local tip plus 1; otherwise `Invalid`, nothing is written.
/// 2. The bytes were sealed by this instance for this slot; otherwise
///    `Refused`. This is what tells this owner's EPOCH from a rival's of the
///    same epoch (two claimants can compute one epoch when the lease object
///    was lost, M6).
/// 3. Steps 2 to 4 of `adopt` below hold; otherwise `Refused`.
///
/// The stored bytes are exactly `sealed.bytes()`. An implementation never
/// re-seals. A caller never re-seals a slot inside one attach either: bytes
/// are not deterministic (every EPOCH body carries a fresh 16-byte claim
/// nonce from the OS CSPRNG, FREEZE signed off 2026-12-07, so this holds in
/// every crypto mode), so after an ambiguous PUT it keeps its first bytes
/// and retries the PUT with them (a re-seal would meet its own first seal as
/// "equal epoch, not byte-equal").
///
/// # What `adopt` accepts
///
/// `adopt(seq, bytes)` takes a control commit another tenure put on the
/// bucket at the next slot. The caller has already verified the bytes as a
/// chain link through the remote commit store; `adopt` does not trust that
/// and checks, in this order:
///
/// 1. `seq` is the local tip plus 1; otherwise `Invalid`.
/// 2. The bytes open through `CommitCodec::open_commit(seq, bytes)` (MAC,
///    AEAD or checksum under this volume's keys, body `commit_seq` = `seq`);
///    otherwise `Refused`.
/// 3. The kind is EPOCH or CONFIG; FULL, TRANSFER and DELTA are `Refused`
///    (a commit that names objects goes through attach reconcile (d) or (e)).
/// 4. `parent_seq` is the local tip and `parent_hash` equals
///    `CommitCodec::object_hash` of the stored bytes of the tip.
/// 5. `parent.epoch <= epoch < lease epoch` (the epoch never decreases, and
///    **strictly** below this tenure's). An equal epoch is `Refused`: it is a
///    rival with the same epoch, and the caller maps it to `Fenced` and
///    acquires again.
///
/// # Other rules
///
/// - `seal(Config)` is `Invalid` until an EPOCH of the lease epoch is in the
///   local chain (every commit of epoch `e` has an EPOCH of `e` below it), and
///   `config_version` is the newest local CONFIG's plus 1, an adopted one
///   counted.
/// - `AuthorityState::epoch` changes from 0 to the lease epoch when backend
///   add takes the lease, under the hold at the barrier; FULLs cut before that
///   carry epoch 0.
/// - `install` after a successful PUT may return `ReadOnly` when the tenure
///   has been fenced meanwhile; nothing is lost, the next attach repairs it
///   through reconcile (c).
pub trait ControlCommits: Send + Sync {
    /// Stops cuts until the returned hold is dropped.
    ///
    /// # Errors
    /// `Busy` while another hold lives, `ReadOnly` when the volume is
    /// read-only or `Fenced`, `Closed` after shutdown.
    fn hold(&self) -> Result<ControlHold>;

    /// Builds and seals the commit at `kind.slot()` with `kind.epoch()` and
    /// returns it. **No local effect:** nothing is written, the tip does not
    /// move, and a sealed commit that is never installed leaves no trace.
    ///
    /// # Errors
    /// `Invalid` when the slot is not the local tip plus 1, when
    /// `kind.epoch()` is not [`AuthorityState::epoch`], when a CONFIG has no
    /// EPOCH of the lease epoch below it, or when a CONFIG body breaks the
    /// format's invariants; `ReadOnly` when the volume is read-only or
    /// `Fenced`; `Closed` after shutdown.
    fn seal(&self, hold: &ControlHold, kind: ControlKind) -> Result<SealedControl>;

    /// Writes exactly the bytes of `sealed` durably to the commit store, after
    /// the caller has put them on the bucket, and returns its `commit_seq`.
    /// See "What `install` accepts".
    ///
    /// # Errors
    /// `Invalid` when `sealed.seq()` is not the tip plus 1, `Refused` when the
    /// bytes fail the rule, `ReadOnly`, `Closed`, `Io` and `NoSpace` from the
    /// store.
    fn install(&self, hold: &ControlHold, sealed: &SealedControl) -> Result<CommitSeq>;

    /// Writes the control commit `bytes` that another tenure put on the bucket
    /// at slot `seq`. See "What `adopt` accepts".
    ///
    /// # Errors
    /// `Invalid` when `seq` is not the tip plus 1, `Refused` when the bytes
    /// fail the rule, `ReadOnly`, `Closed`, `Io` and `NoSpace` from the store.
    fn adopt(&self, hold: &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq>;
}
