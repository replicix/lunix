//! Ownership of the volume: lease, renewal, self-fence, steal and release (M6).
//!
//! | module | what |
//! |---|---|
//! | [`decide`] | the pure acquire decision: create, swap, held |
//! | [`acquire`] | [`Acquirer`]: the bounded read / decide / CAS loop |
//! | [`state`] | [`Authority`]: the atomics, the derived fence state, `confirm`, the delete fence |
//! | [`renew`] | one renewal step and the [`Renewer`] thread |
//! | [`release`] | graceful release |
//! | [`own`] | `state/lease-own`, the local proof of a restart |
//!
//! Everything is blocking code on [`lunix_s3::Backend`], on control threads.
//!
//! # The object
//!
//! `lease` is written only through `put_cas`: `If-None-Match: *` to create,
//! `If-Match` on the version of the last read or of our own last win to swap
//! or renew. `put_cas` settles a 412, a 404 and a 409 by reading the object
//! back and comparing bytes (rule 11); what is left over (a timeout, a 5xx) is
//! settled here, again by bytes.
//!
//! # Identity is bytes
//!
//! "This lease is ours" means byte equality with a body **this instance
//! sealed** in this tenure ([`state::Sent`]), never a comparison of epoch,
//! host and cluster: two nodes may share a host string (a moved StatefulSet
//! pod) and both mint the same epoch from the same expired lease. The
//! residual is two same-named twins sealing the same epoch in the same
//! millisecond in an `integrity` or `plain` volume (no nonce in those lease
//! bodies, and the format is frozen): their bytes are equal. Only the EPOCH
//! claim (its 16-byte nonce) separates them: one confirms, the other is
//! `Fenced{observed == ours}` before it uploaded anything (I12).
//!
//! The same residual has a **reclaim** form that outlives the process: the
//! reclaim proof (`state/lease-own`) is the digest of a sealed body, so a body
//! this node sealed but never landed (`{e, D}`) is byte-equal to a twin's
//! `{e, D}` sealed in the same millisecond of *its* clock, up to one skew
//! later. The restart's `--reclaim` then takes the twin's live lease without
//! an audit record; the twin is fenced by its next renewal or commit 412.
//!
//! Every renewal writes `state/lease-own` before its CAS, so renewals depend
//! on the local disk: a hung or failing disk stops the renewals and the owner
//! fences itself (fail-safe).
//!
//! # Time
//!
//! The wall clock appears only in `deadline` (and in the acquirer's expiry
//! test). Every decision about the owner's own validity compares
//! [`Clock::monotonic`](lunix_iface::clock::Clock::monotonic) with the atomic
//! `valid_until`, which is `sent + ttl - skew_allowance` where `sent` is the
//! monotonic time sampled **before** the wall clock and before the first byte
//! of the request that put the body in the object. The acquirer takes over
//! only when its wall clock is strictly past `deadline + skew_allowance`, so for
//! any pair of clock errors within the allowance the owner is invalid first.
//!
//! `SystemClock::monotonic` is `CLOCK_BOOTTIME`: a host suspend counts, so a
//! lease owner that wakes finds itself expired. A hypervisor pause that stops
//! the guest's clocks is **not** visible from inside the guest. That residual is
//! bounded, not open: the [`Renewer`] compares the wall clock with the
//! monotonic clock each slice and renews at once (and curtails its validity
//! beyond the allowance) when the wall ran ahead; the next renewal's 412 fences
//! at once; commits are the final fence (their 412); remote deletes carry the
//! clock-free rule of M14. A wall clock that steps backwards cannot shorten the
//! `deadline` of the object (it never decreases within a tenure) and the
//! owner then does not extend its own validity.
//!
//! # The fence state
//!
//! `Claiming` (until [`Authority::confirm`]) -> `Live` -> `Fencing{since}`
//! (no renewal by `valid_until`) -> `Fenced` (grace elapsed, or a 412 or a
//! missing lease). The state is **derived on every read** from atomics and the
//! monotonic clock: no lock, no network, no ticking thread, so a stalled
//! process that wakes reads the truth. `Fenced` latches and never opens again;
//! a late renewal cannot revive it.

pub mod acquire;
pub mod decide;
pub mod own;
pub mod release;
pub mod renew;
pub mod state;

mod error;

use std::time::Duration;

use lunix_format::Epoch;
use lunix_iface::Error;
use lunix_s3::BackendConfig;

pub use acquire::{AcquireMode, Acquirer, AttachFloor, Owner};
pub use decide::{decide, Decision, Observed};
pub use error::{AcquireError, ConfigError, FenceDenied};
pub use own::{FsLeaseOwn, LeaseOwn, MemLeaseOwn, OwnEntry, OwnRecord, MAX_ENTRIES};
pub use release::Released;
pub use renew::{RenewOutcome, Renewer, STOP_SLICE};
pub use state::{Authority, Waker};

/// The largest lease object a GET accepts: envelope header 12, fixed body 24,
/// host 64, cluster 255, `transferred_to` 64 and a tag or MAC of at most 64,
/// rounded up.
pub const LEASE_GET_CAP: u64 = 1024;

/// The timing constants (plan 02 G6): daemon settings, per-volume override
/// only through FZ2's one key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LeaseConfig {
    /// How long a renewal keeps the lease: the body's `deadline` is `now + ttl`.
    pub ttl: Duration,
    /// Time between renewals.
    pub renew: Duration,
    /// The allowed difference between two hosts' wall clocks.
    pub skew_allowance: Duration,
    /// How long `Fencing` lasts before `Fenced`.
    pub fence_grace: Duration,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(90),
            renew: Duration::from_secs(30),
            skew_allowance: Duration::from_secs(10),
            fence_grace: Duration::from_secs(30),
        }
    }
}

impl LeaseConfig {
    /// The poll of `Wait` and the spacing of renewal retries: `min(ttl/10, 5 s)`.
    pub fn poll(&self) -> Duration {
        (self.ttl / 10).min(Duration::from_secs(5))
    }

    /// `valid_until - sent`: `ttl - skew_allowance`.
    pub fn validity(&self) -> Duration {
        self.ttl.saturating_sub(self.skew_allowance)
    }

    /// Checks the constants against each other and against the backend's call
    /// cap. A renewal step is up to **two** calls (the CAS, then the read-back
    /// that settles it), and the step may start `poll` late after a failure:
    /// `renew + poll + 2 x call_cap` must stay below `ttl - skew_allowance`.
    /// With the default constants the formula passes a `call_cap` below 22.5 s
    /// (`80 - 30 - 5` over two); the recommendation is **10 s or less**, which
    /// leaves room for the connect and retry time inside a call. So the lease
    /// should use its own `Backend` (same store, `BackendConfig::call_cap`
    /// short) rather than the 30 s one of the data lanes.
    ///
    /// # Errors
    /// [`ConfigError`].
    pub fn validate(&self, backend: &BackendConfig) -> Result<(), ConfigError> {
        let zero = |d: Duration| d.is_zero();
        if zero(self.ttl) || zero(self.renew) || zero(self.skew_allowance) || zero(self.fence_grace)
        {
            return Err(ConfigError::Zero);
        }
        if self.skew_allowance >= self.ttl {
            return Err(ConfigError::SkewNotBelowTtl);
        }
        let need = self
            .renew
            .saturating_add(self.poll())
            .saturating_add(backend.call_cap.saturating_mul(2));
        if need >= self.validity() {
            return Err(ConfigError::RenewTooSlow {
                need,
                validity: self.validity(),
            });
        }
        Ok(())
    }
}

/// Hook points of the lease, for tests that restart at each durable step (the
/// process-level `crashpoint!` of the same names is compiled out unless the
/// `crashpoints` feature is on). An `Err` aborts the step as if the process
/// had died there.
pub trait LeasePoints: Send + Sync {
    /// Called at the named point; `Err` aborts the step.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<(), Error>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoPoints;

impl LeasePoints for NoPoints {
    fn hit(&self, _name: &'static str) -> Result<(), Error> {
        Ok(())
    }
}

/// Something that happened to the lease which the daemon's audit log keeps.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AuditEvent {
    /// A steal is about to swap the lease (written **before** the CAS; if it
    /// fails the steal does not happen).
    StealIntent {
        /// The volume.
        volume: lunix_format::VolumeUuid,
        /// Owner named by the lease being taken, as `host`.
        from_host: String,
        /// Its cluster.
        from_cluster: String,
        /// Its epoch.
        from_epoch: Epoch,
        /// The epoch this steal will mint.
        new_epoch: Epoch,
    },
    /// The steal's CAS finished.
    StealDone {
        /// The epoch the steal tried to mint.
        new_epoch: Epoch,
        /// What is known of the CAS.
        result: StealResult,
    },
}

/// What a steal's CAS is known to have done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StealResult {
    /// The body landed.
    Won,
    /// The store refused it: it did not land.
    Lost,
    /// Ambiguous: it may have landed, or may still land, and this host then
    /// owns the lease without a further audit line.
    Unknown,
}

/// The daemon's audit log, as far as the lease needs it.
pub trait AuditSink: Send + Sync {
    /// Records `event`.
    ///
    /// # Errors
    /// The log could not be written.
    fn record(&self, event: &AuditEvent) -> Result<(), Error>;
}
