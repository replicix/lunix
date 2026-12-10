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
//! | `scratch` | the scratch lock and the family lock |
//! | `build` | step 6: the local half, renamed into place |
//!
//! [`admit`] runs steps 0 to 3: everything an import decides from the bucket
//! before it writes a byte locally. It reads the bucket only: no write, no
//! `lease`, no segment or map read, and two LISTs of `commits/` at most (D9).

/// A crash point: the process-level `crashpoint!` (compiled out unless the
/// `crashpoints` feature is on), then the test hook, whose `Err` is the
/// process death.
macro_rules! point {
    ($pts:expr, $name:literal) => {{
        lunix_iface::crashpoint!($name);
        $pts.hit($name).map_err($crate::import::ImportError::Point)
    }};
}

mod authority;
mod build;
mod chain;
mod config;
pub mod error;
pub mod points;
mod policy;
pub mod request;
mod scratch;

use lunix_crypto::VolumeCrypto;
use lunix_format::commit::ConfigCommit;
use lunix_format::local::Pin;
use lunix_format::volume::VolumeDescriptor;
use std::path::PathBuf;

use lunix_format::{CommitSeq, RunId, SegId, VolumeUuid};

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

/// What an import made.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Imported {
    /// The volume.
    pub volume: VolumeUuid,
    /// Its directory, `D/<uuid>`.
    pub dir: PathBuf,
    /// An earlier run had already renamed the directory; this run finished
    /// it (Q11).
    pub resumed: bool,
}

/// Imports `req.volume` from the bucket: admits it, then builds the local
/// half under the scratch lock, which is held until the function returns
/// (S6). Runs on a plain thread (rule 1).
///
/// # Errors
/// [`ImportError`]. Before the rename an error leaves at most a scratch
/// directory and the family keyring; nothing is a volume.
pub fn import(req: &ImportRequest<'_>, ports: &ImportPorts<'_>) -> Result<Imported, ImportError> {
    if req.at_commit.is_some() {
        return Err(ImportError::Unsupported {
            what: "import at a commit (phase 4)",
        });
    }
    let scratch = scratch::ScratchLock::take(req.dir, &req.volume)?;
    let json = build::settings(req, scratch.final_dir())?;
    let admitted = admit(req, ports)?;
    build::build(req, &admitted, ports, &scratch, &json)?;
    Ok(Imported {
        volume: req.volume,
        dir: scratch.final_dir().to_path_buf(),
        resumed: false,
    })
}
