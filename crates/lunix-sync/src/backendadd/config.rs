//! What the caller (M16, the tests) passes in. The library builds none of the
//! seams itself.

use std::sync::Arc;
use std::time::Duration;

use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, GcStateStore, VolumeDir};
use lunix_iface::sync::ControlCommits;

use super::intent::IntentStore;
use super::points::AddPoints;
use super::switch::{EngineAdmitted, SwitchAuthority, SwitchObserver, SwitchPressure};
use crate::lease::{AcquireMode, Waker};
use crate::publish::{PublishPoints, SyncHintStore};

/// How long the barrier may hold the coordinator before the point of no
/// return: half of the engine's default `full_timeout` (60 s). The caller
/// sets half of the volume's resolved `full_timeout`; this is the figure for a
/// caller that does not know it.
pub const HOLD_BUDGET: Duration = Duration::from_secs(30);

/// Barriers that may end before the flip before the add stops with
/// `BarrierNeverConverges` (S-7, lead decision 2026-12-08).
pub const BARRIER_ABORTS_MAX: u32 = 5;

/// The operator's request and the knobs the add reads.
#[derive(Clone, Debug)]
pub struct AddConfig {
    /// The id the CONFIG names the backend by (`[a-z0-9._-]`, 1 to 64 bytes).
    pub backend_id: String,
    /// `s3://bucket[/prefix]` as typed. It is written into a CONFIG commit
    /// that anyone who reads the bucket sees: userinfo, query and fragment
    /// are refused, and the normalised form is what is stored and compared on
    /// a resume.
    pub url: String,
    /// Keep the local store as a tier after the add (M12 owns the durable
    /// setting; until then it lives only in the intent).
    pub keep_store: bool,
    /// The operator acknowledged the plain-backend warning (a `plain` volume
    /// has no keyring and the bucket will hold readable data; the library has
    /// no prompt).
    pub ack_plain: bool,
    /// The operator accepted a doctor verdict of "authority with warnings".
    pub accept_warnings: bool,
    /// How hard the lease acquire tries (`Wait` and `Steal` are the caller's).
    /// `None`: `Reclaim` when `state/lease-own` has an entry (a restart on the
    /// same host), else `Normal`.
    pub acquire_mode: Option<AcquireMode>,
    /// `B_max` the publisher will run with (`volume.json`
    /// `commit.unsynced_max`); 0 would leave the attached volume uncapped, and
    /// the engine refuses to install the own EPOCH without a cap.
    pub unsynced_max: u64,
    /// How many times a pre-flip `Fenced` (a bucket outage past validity plus
    /// grace) re-acquires the lease and goes on, before the add stops typed.
    pub reacquire_max: u32,
    /// A copy round that uploads less than this many bytes ends the copy (the
    /// plan's 64 MiB); the barrier carries the rest.
    pub barrier_bytes: u64,
    /// How long the barrier may hold the coordinator before the point of no
    /// return (set to half of the engine's `full_timeout`). Past it the
    /// barrier is abandoned: the intent goes back to `Copying`, the hold is
    /// dropped and the copy rounds go on.
    pub hold_budget: Duration,
    /// How many barriers that end before the flip the add tolerates (whatever
    /// the cause, review 28 M2); the next one stops it with
    /// `AddError::BarrierNeverConverges` (S-7).
    pub barrier_aborts_max: u32,
    /// The remaining lease validity the flip needs after its own renewal
    /// (S-1). `None`: half of the lease's validity.
    pub min_validity: Option<Duration>,
}

impl AddConfig {
    /// A request to add `backend_id` at `url` with the defaults: no acks, the
    /// mode left to the lease-own record, three re-acquires.
    pub fn new(backend_id: &str, url: &str, unsynced_max: u64) -> Self {
        Self {
            backend_id: backend_id.to_owned(),
            url: url.to_owned(),
            keep_store: false,
            ack_plain: false,
            accept_warnings: false,
            acquire_mode: None,
            unsynced_max,
            reacquire_max: 3,
            barrier_bytes: super::copy::BARRIER_BYTES,
            hold_budget: HOLD_BUDGET,
            barrier_aborts_max: BARRIER_ABORTS_MAX,
            min_validity: None,
        }
    }
}

/// The engine as the barrier and the flip see it: its control calls, the two
/// admission figures the publisher is seeded from, and the waker the lease
/// calls when the fence changes. The stack implements it over its engine
/// (`lunix-sync` does not depend on the engine crate).
pub trait AddEngine: ControlCommits {
    /// Bytes the engine admitted since this open (`Engine::admitted_bytes`).
    fn admitted_bytes(&self) -> u64;
    /// Bytes in the journal that no cut has taken yet
    /// (`Engine::journal_charged`).
    fn journal_charged(&self) -> u64;
    /// The engine's waker (`Engine::waker`).
    fn waker(&self) -> Waker;
}

/// What the flip needs besides the local seams: the three wrappers it arms
/// (the pin source is `AddDeps::pins`), the admission view the publisher
/// reads, and the publisher's local stores and hook. The stack builds them at
/// open.
#[derive(Clone)]
pub struct FlipDeps {
    /// The authority wrapper (armed last).
    pub authority: Arc<SwitchAuthority>,
    /// The commit observer wrapper.
    pub observer: Arc<SwitchObserver>,
    /// The unsynced-bytes wrapper.
    pub pressure: Arc<SwitchPressure>,
    /// The publisher's admission counter (bound to the engine's view).
    pub admitted: Arc<EngineAdmitted>,
    /// The evidence objects of the publisher.
    pub gc: Arc<dyn GcStateStore>,
    /// `state/sync`.
    pub hint: Arc<dyn SyncHintStore>,
    /// The publisher's crash hook.
    pub publish_points: Arc<dyn PublishPoints>,
}

impl std::fmt::Debug for FlipDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlipDeps").finish_non_exhaustive()
    }
}

/// The local seams of one add.
#[derive(Clone)]
pub struct Ports {
    /// The volume directory (descriptor bytes, keyring path, pins, floor).
    pub dir: Arc<dyn VolumeDir>,
    /// The local commits.
    pub commits: Arc<dyn CommitStore>,
    /// Opens and authenticates commits.
    pub codec: Arc<dyn CommitCodec>,
    /// `state/backend-add`.
    pub intents: Arc<dyn IntentStore>,
    /// The crash hook.
    pub points: Arc<dyn AddPoints>,
}

impl std::fmt::Debug for Ports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ports")
            .field("volume", &self.dir.uuid())
            .finish_non_exhaustive()
    }
}
