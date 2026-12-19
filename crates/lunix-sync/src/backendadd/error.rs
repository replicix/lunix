//! Why an add stopped. Every variant is typed so the caller (M16, the tests)
//! decides; an error never consumes the session.

use lunix_iface::space::ThrottleState;
use lunix_iface::Error;
use lunix_s3::doctor::Verdict;

use super::intent::IntentError;
use super::switch::SwitchError;
use crate::chain::ClaimError;
use crate::lease::AcquireError;
use crate::publish::PublishError;

/// What step 0 refuses about a URL (it is written into a CONFIG commit that
/// anyone who reads the bucket sees).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UrlRefused {
    /// `s3://user:secret@bucket/..`.
    #[error("the URL carries credentials (userinfo)")]
    Userinfo,
    /// `s3://bucket/prefix?x=y`.
    #[error("the URL has a query")]
    Query,
    /// `s3://bucket/prefix#x`.
    #[error("the URL has a fragment")]
    Fragment,
    /// Not an `s3://bucket[/prefix]` URL.
    #[error("not a valid s3 URL: {why}")]
    Invalid {
        /// What is wrong.
        why: &'static str,
    },
}

/// What the closure check of the barrier found: the published window is not
/// what the mark and the upload covered. The barrier is released and the copy
/// goes on; [`ClosureGap::is_structural`] ones come back until the volume
/// changes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClosureGap {
    /// Entries of the mark resolved to no extent: a later mark may resolve
    /// them.
    #[error("the mark is not settled: {entries} entries resolve to no extent")]
    Unresolved {
        /// Entries without an extent.
        entries: u64,
    },
    /// A retained or pinned root hints a segment that cannot carry the
    /// dependency (it is gone, or does not hold the id at the hint), and the
    /// live copy of its entries is in another segment. Publishing that root is
    /// not proven safe: a restore to it needs a FULL at or below it that names
    /// the copy.
    #[error(
        "a root hints segment {hinted}, which cannot carry the dependency; the live copy is in {copy}: drop the pin or wait for the root to age out"
    )]
    OrphanCopy {
        /// The hinted segment's key, relative to the volume root.
        hinted: String,
        /// The key of a segment holding the live copy.
        copy: String,
    },
    /// A FULL of the published window is not a root of the final mark.
    #[error("the FULL {seq} of the window is not a root of the final mark")]
    WindowRootNotMarked {
        /// Its commit number.
        seq: u64,
    },
    /// The final mark is not at the tip the barrier publishes.
    #[error("the final mark is at commit {mark}, the barrier's tip is {tip}")]
    MarkAtOtherTip {
        /// The mark's tip.
        mark: u64,
        /// The barrier's tip.
        tip: u64,
    },
    /// An object of the final upload set is not on the bucket by this process.
    #[error("{key} of the final upload set is not on the bucket")]
    NotUploaded {
        /// The key, relative to the volume root.
        key: String,
    },
}

impl ClosureGap {
    /// True when waiting does not lift the gap: the barrier holds the control
    /// hold, so no FULL is cut and no root ages out meanwhile, and the same
    /// mark gives the same answer. The caller gets an error it must act on, not
    /// a request to ask again.
    pub fn is_structural(&self) -> bool {
        match self {
            Self::OrphanCopy { .. } | Self::WindowRootNotMarked { .. } => true,
            Self::Unresolved { .. } | Self::MarkAtOtherTip { .. } | Self::NotUploaded { .. } => {
                false
            }
        }
    }
}

/// Why an add stopped.
#[derive(Debug, thiserror::Error)]
pub enum AddError {
    /// The barrier's closure check refused to publish (retryable).
    #[error("the backend add cannot publish yet: {0}")]
    NotClosed(#[from] ClosureGap),
    /// The intent file, or the intent and the local chain.
    #[error(transparent)]
    Intent(#[from] IntentError),
    /// The URL is refused.
    #[error(transparent)]
    Url(#[from] UrlRefused),
    /// The local chain already has an EPOCH, a CONFIG or a commit of epoch > 0
    /// and this is not the resume of this operation: the volume is not a
    /// local-only volume.
    #[error("the volume is not local-only: commit {seq} is an EPOCH, a CONFIG or has epoch > 0")]
    NotLocalOnly {
        /// The newest such commit.
        seq: u64,
    },
    /// The local store holds no commit at all.
    #[error("the local store has no commit")]
    EmptyLocalChain,
    /// The intent is past the flip (EPOCH announced, or a CONFIG installed):
    /// the resume driver runs it, not step 0.
    #[error("the intent is past the flip; the resume driver runs it")]
    PastTheFlip,
    /// Another operation (another backend) holds `state/backend-add`.
    #[error("an add of backend {backend_id} is already in progress")]
    OtherAddInProgress {
        /// Its id.
        backend_id: String,
    },
    /// `PublishConfig.unsynced_max` is 0: the own EPOCH would not install.
    #[error("the unsynced cap is 0: the volume would be uncapped after the attach")]
    UnsyncedMaxZero,
    /// A `plain` volume needs the operator's acknowledgement.
    #[error("a plain volume needs the acknowledgement of the plain-backend warning")]
    PlainNeedsAck,
    /// A lean volume (`id_len` 0) in a keyed mode cannot have a backend: every
    /// read of a lean volume is a scan, so a hostile bucket could serve any
    /// authentic extent of equal length at a hint and the map could not tell
    /// (R1 needs the id prefix). `plain` is exempt: its checksums are not
    /// keyed, so the bucket is trusted no less there.
    #[error("a backend cannot be added to a lean (id_len 0) volume in {mode} mode")]
    LeanKeyedVolume {
        /// `integrity` or `encrypted`.
        mode: &'static str,
    },
    /// The doctor said the bucket may not be an authority.
    #[error("doctor verdict {verdict:?}: the bucket cannot be the authority")]
    DoctorRefused {
        /// The verdict.
        verdict: Verdict,
    },
    /// The doctor passed with warnings and the operator did not accept them.
    #[error("doctor passed with warnings and they were not accepted")]
    DoctorWarnings,
    /// The doctor could not run.
    #[error("doctor could not run: {0}")]
    DoctorFailed(#[source] Error),
    /// The space gate is not `Open`: the copy's holds must not drive the
    /// ladder.
    #[error("the space gate is {state:?}, not open")]
    SpaceNotOpen {
        /// The state.
        state: ThrottleState,
    },
    /// The bucket prefix holds something this operation cannot own.
    #[error("the bucket prefix is not empty: {what}")]
    BucketNotEmpty {
        /// What was found (a key, never a body).
        what: String,
    },
    /// A commit slot of the bucket holds other bytes than the local commit of
    /// that slot (S-12): not ours, nothing is overwritten.
    #[error("the bucket's commits/{seq} holds other bytes than the local commit")]
    CommitSlotDiffers {
        /// The slot.
        seq: u64,
    },
    /// A keyring object of the bucket differs from the local one.
    #[error("the bucket's keyring differs from the local keyring")]
    KeyringConflict,
    /// An object found on the bucket has the local size but is not the local
    /// object (content proof, M-4b).
    #[error("the bucket's {key} is not this volume's object (same size, other content)")]
    ForeignObject {
        /// The key, relative to the volume root.
        key: String,
    },
    /// An object found on the bucket has another size than the local one.
    #[error("the bucket's {key} has {remote} bytes, the local object {local}")]
    SizeMismatch {
        /// The key, relative to the volume root.
        key: String,
        /// The local size.
        local: u64,
        /// The bucket's size.
        remote: u64,
    },
    /// An object a FULL of the window names is not in the local store: the
    /// holds make that impossible, so the local volume is damaged.
    #[error("the local object {key}, named by a retained FULL, is missing")]
    LocalObjectMissing {
        /// The key, relative to the volume root.
        key: String,
    },
    /// The local keyring or descriptor could not be read.
    #[error("reading local state: {0}")]
    Local(#[source] Error),
    /// A bucket call failed.
    #[error("bucket: {0}")]
    Store(#[source] Error),
    /// The lease could not be acquired.
    #[error("lease: {0}")]
    Lease(#[from] AcquireError),
    /// A pre-flip lease was fenced more often than `reacquire_max`.
    #[error("the lease was fenced and re-acquired {times} times; the add stops")]
    ReacquireExhausted {
        /// How many times.
        times: u32,
    },
    /// `reacquire_if_fenced` after the authority was armed in the engine.
    #[error(
        "the authority is armed: a latched lease is the volume's state, not the add's to replace"
    )]
    ReacquireAfterArming,
    /// The add was aborted: this session does nothing more.
    #[error("the add was aborted")]
    Aborted,
    /// `abort` from a phase past the point of no return.
    #[error("an abort is not allowed once the EPOCH is announced")]
    AbortRefused,
    /// `abandon` from a state it is not allowed in (S-4): only before the
    /// flip, or in class A (no local commit has epoch > 0). Classes B and C
    /// have an own EPOCH or a CONFIG that the bucket may hold.
    #[error("the add cannot be abandoned from here: {why}")]
    AbandonRefused {
        /// What forbids it.
        why: &'static str,
    },
    /// The plan, the intent and the held engine do not fit one resume.
    #[error("the resume does not fit: {why}")]
    ResumeMismatch {
        /// What does not fit.
        why: &'static str,
    },
    /// A step that needs the lease ran before step 3.
    #[error("the lease is not acquired yet")]
    NotLeased,
    /// A step ran before the one it depends on.
    #[error("{wanted} has not run")]
    OutOfOrder {
        /// The step that is missing.
        wanted: &'static str,
    },
    /// The control hold could not be taken (another hold lives, the volume is
    /// read-only or closed).
    #[error("the control hold: {0}")]
    Hold(#[source] Error),
    /// A step ran without something it needs.
    #[error("{what} is needed by this step and was not given")]
    NotWired {
        /// What is missing.
        what: &'static str,
    },
    /// The barrier ended before the flip more often than `barrier_aborts_max`
    /// (the hold budget, the lease's validity, a latched lease, a typed error).
    #[error("the barrier ended before the flip {aborts} times; the add stops")]
    BarrierNeverConverges {
        /// How many barriers were abandoned.
        aborts: u32,
    },
    /// The EPOCH claim failed in a way that is no typed stop; the hold is
    /// kept (past the `EpochPut` intent nothing releases it).
    #[error("the EPOCH claim: {0}")]
    Claim(#[from] ClaimError),
    /// A control call of the engine failed (`seal`, `install`); the hold is
    /// kept.
    #[error("{op}: {source}")]
    Control {
        /// The call.
        op: &'static str,
        /// The engine's error.
        #[source]
        source: Error,
    },
    /// The lease refused its confirmation (it is fenced, or the token is not
    /// this attach's).
    #[error("confirming the lease: {0}")]
    Confirm(#[from] crate::lease::FenceDenied),
    /// A wrapper refused to arm.
    #[error("arming the flip: {0}")]
    Arm(#[from] SwitchError),
    /// The publisher refused.
    #[error("the publisher: {0}")]
    Publish(#[from] PublishError),
    /// The publisher is stopped, fenced or dead: the add cannot hand over a
    /// publisher that publishes.
    #[error("the publisher is {state:?}")]
    PublisherStopped {
        /// What it reads.
        state: crate::publish::PublishState,
    },
    /// A value the add computed does not hold (a count that does not fit, a
    /// counter that cannot rise): a bug or a damaged volume, never a guess.
    #[error("an invariant does not hold: {what}")]
    Invariant {
        /// Which.
        what: &'static str,
    },
    /// The fresh authority does not read `Claiming` before its EPOCH is
    /// confirmed: something confirmed it, and the add does not guess.
    #[error("the authority reads {state:?} before the EPOCH, not Claiming")]
    NotClaiming {
        /// What it read.
        state: lunix_iface::sync::FenceState,
    },
    /// The eviction seam refused (step 6); the intent stays and a restart
    /// calls it again.
    #[error("switching the local store's role: {0}")]
    Eviction(#[source] Error),
    /// A crash point returned `Err` (tests: the process died here).
    #[error("stopped at crash point: {0}")]
    Point(#[source] Error),
}
