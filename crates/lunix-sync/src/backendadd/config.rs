//! What the caller (M16, the tests) passes in. The library builds none of the
//! seams itself.

use std::sync::Arc;

use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, VolumeDir};

use super::intent::IntentStore;
use super::points::AddPoints;
use crate::lease::AcquireMode;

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
        }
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
