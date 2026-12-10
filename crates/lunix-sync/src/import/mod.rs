//! Mounting a volume from a bucket: import and attach reconcile (M13).
//!
//! | module | what |
//! |---|---|
//! | [`request`] | [`ImportRequest`], [`ImportPorts`], [`ImportCredential`] |
//! | [`error`] | [`ImportError`] |
//! | [`points`] | [`POINTS`], [`ImportPoints`] |
//! | `policy` | step 1: the descriptor, the keyrings, the attach check |
//! | `chain` | step 2: discover and verify the window |
//! | `config` | step 3: the newest CONFIG |
//! | `authority` | step 3: the authority check |
//!
//! [`admit`] runs steps 0 to 3: everything an import decides from the bucket
//! before it writes a byte locally. It reads the bucket only: no write, no
//! `lease`, no segment or map read, and two LISTs of `commits/` at most (D9).

mod authority;
mod chain;
mod config;
pub mod error;
pub mod points;
mod policy;
pub mod request;

use lunix_crypto::VolumeCrypto;
use lunix_format::commit::ConfigCommit;
use lunix_format::local::Pin;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::{CommitSeq, RunId, SegId};

pub use error::{ImportError, LocalKeyringFault};
pub use points::{ImportPoints, NoImportPoints, POINTS};
pub use request::{ImportCredential, ImportPorts, ImportRequest};

use crate::backendadd::url::normalise;
use crate::chain::{TipFound, Verified};

/// What steps 0 to 3 of an import established. Everything in it was
/// authenticated by the attach check or the chain verification, except the
/// run and segment lists, which are hints for the index.
#[derive(Debug)]
pub struct Admitted {
    normal_url: String,
    policy: policy::Policy,
    chained: chain::Chained,
    config: config::FoundConfig,
}

impl Admitted {
    /// The normalised import URL.
    pub fn normal_url(&self) -> &str {
        &self.normal_url
    }

    /// The authenticated descriptor.
    pub fn descriptor(&self) -> &VolumeDescriptor {
        &self.policy.desc
    }

    /// The `volume` object exactly as the bucket holds it (the build writes
    /// these bytes).
    pub fn volume_bytes(&self) -> &[u8] {
        &self.policy.volume_bytes
    }

    /// The bucket's family keyring bytes (keyed volumes).
    pub fn keyring_bytes(&self) -> Option<&[u8]> {
        self.policy.keyring.as_deref()
    }

    /// The sequence of the local family keyring, when one exists. Below the
    /// bucket's the build replaces it; equal means equal bytes (checked).
    pub fn local_keyring_seq(&self) -> Option<u64> {
        self.policy.local_keyring_seq
    }

    /// The pin to record when none existed (the matrix's `Ok+pin`).
    pub fn record_pin(&self) -> Option<Pin> {
        self.policy.record_pin
    }

    /// The unlocked codecs.
    pub fn crypto(&self) -> &VolumeCrypto {
        &self.policy.crypto
    }

    /// The authenticated sequence of the bucket's family keyring (keyed
    /// volumes).
    pub fn keyring_seq(&self) -> Option<u64> {
        self.policy.keyring_seq
    }

    /// What tip discovery found.
    pub fn found(&self) -> &TipFound {
        &self.chained.found
    }

    /// The verified window.
    pub fn verified(&self) -> &Verified {
        &self.chained.verified
    }

    /// The runs the newest FULL names, ascending.
    pub fn pending_runs(&self) -> &[RunId] {
        &self.chained.pending
    }

    /// The segments whose footers the index must absorb, ascending.
    pub fn absorb_segments(&self) -> &[SegId] {
        &self.chained.absorb
    }

    /// The newest CONFIG at or below the tip: its slot, and whether it lies
    /// below the floor (so the build copies it).
    pub fn config_seq(&self) -> (CommitSeq, bool) {
        (self.config.seq, self.config.below_floor)
    }

    /// The newest CONFIG's stored bytes (copied locally when it lies below
    /// the floor, D3).
    pub fn config_bytes(&self) -> &[u8] {
        &self.config.bytes
    }

    /// The newest CONFIG's body.
    pub fn config(&self) -> &ConfigCommit {
        &self.config.config
    }
}

/// Steps 0 to 3 of an import: the request's own checks, the attach policy,
/// the chain, and the authority. Reads the bucket only.
///
/// # Errors
/// [`ImportError`]; nothing local was touched.
pub fn admit(req: &ImportRequest<'_>, ports: &ImportPorts<'_>) -> Result<Admitted, ImportError> {
    if req.at_commit.is_some() {
        return Err(ImportError::Unsupported {
            what: "import at a commit (phase 4)",
        });
    }
    let (_, normal_url) = normalise(req.backend_url)?;
    let backend = ports.backend.for_volume(&req.volume);

    let policy = policy::run(&backend, req)?;
    let chained = chain::discover(&backend, policy.codec(), &policy.volume_hash)?;
    let config = config::newest_config(&chained.store, policy.codec(), &chained.verified)?
        .ok_or(ImportError::NoConfig)?;
    authority::check(&config.config, &normal_url, req.force)?;
    Ok(Admitted {
        normal_url,
        policy,
        chained,
        config,
    })
}
