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
//! | `exists` | what is already at `D/<uuid>` |
//! | [`registrar`] | [`Registrar`], the registry port |
//! | `hint` | the notice and the index size hint |
//! | `build` | step 6: the local half, renamed into place |
//! | [`warm`] | the index warmer: runs, footers, `finish_lazy` |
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

pub(crate) mod authority;
mod build;
pub(crate) mod chain;
pub(crate) mod config;
pub mod error;
mod exists;
mod hint;
pub mod points;
mod policy;
pub mod registrar;
pub mod request;
mod scratch;
pub mod warm;

use std::path::PathBuf;

use lunix_crypto::VolumeCrypto;
use lunix_format::commit::ConfigCommit;
use lunix_format::local::Pin;
use lunix_format::volume::VolumeDescriptor;

use lunix_format::{CommitSeq, RunId, SegId, VolumeUuid};

pub use error::{ImportError, LocalKeyringFault};
pub use hint::{RunHint, NOTICE};
pub use points::{ImportPoints, NoImportPoints, POINTS};
pub use registrar::{Registrar, Registration};
pub use request::{ImportCredential, ImportPorts, ImportRequest};
pub use warm::{
    NoWarmPoints, Retry, WarmDeps, WarmPhase, WarmPoints, WarmStatus, WarmStop, Warmer, WARM_POINTS,
};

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
    /// it by registering (Q11). Nothing was rebuilt: `req.json` is not
    /// applied and `index` is zero.
    pub resumed: bool,
    /// The size of the index the warmer will fetch (zero when `resumed`).
    pub index: RunHint,
}

fn exists(why: &'static str) -> ImportError {
    ImportError::VolumeExists { why }
}

fn registry(op: &'static str) -> impl FnOnce(lunix_iface::Error) -> ImportError {
    move |source| ImportError::store(op, source)
}

/// Imports `req.volume` from the bucket.
///
/// The scratch lock `D/<uuid>.importing.lock` is taken first and held until
/// this function returns, so a leftover scratch directory is removed and the
/// new one renamed under one lock (S6). Durable order:
///
/// 1. scratch lock; registered name or uuid is `VolumeExists`;
/// 2. the bucket is read (steps 1 to 3, [`admit`]);
/// 3. an existing `D/<uuid>`: a floor or a stranger is `VolumeExists`, a
///    finished unregistered import is registered and returned (Q11);
/// 4. a leftover `D/<uuid>.importing` is removed (fsynced);
/// 5. the build (`build`): volume, keyring, commits, pins, lazy index, then
///    the rename of the scratch directory, which is the commit point;
/// 6. the registry entry, last (`import.after_registry`).
///
/// Runs on a plain thread (rule 1).
///
/// # Errors
/// [`ImportError`]. Before the rename an error leaves at most a scratch
/// directory and the family keyring; nothing is a volume. After it the
/// directory stays and the same command finishes by registering.
pub fn import(req: &ImportRequest<'_>, ports: &ImportPorts<'_>) -> Result<Imported, ImportError> {
    if req.at_commit.is_some() {
        return Err(ImportError::Unsupported {
            what: "import at a commit (phase 4)",
        });
    }
    if ports
        .registrar
        .name_taken(req.name)
        .map_err(registry("read the registry"))?
    {
        return Err(exists("the name is registered"));
    }
    let scratch = scratch::ScratchLock::take(req.dir, &req.volume)?;
    let json = build::settings(req, scratch.final_dir())?;
    if ports
        .registrar
        .uuid_registered(&req.volume)
        .map_err(registry("read the registry"))?
    {
        return Err(exists("the volume is registered"));
    }
    let admitted = admit(req, ports)?;
    let entry = Registration {
        name: req.name,
        volume: req.volume,
        dir: scratch.final_dir(),
    };
    let imported = |resumed, index| Imported {
        volume: req.volume,
        dir: scratch.final_dir().to_path_buf(),
        resumed,
        index,
    };

    let (resumed, index) = match exists::check(req, &admitted, ports, &scratch)? {
        exists::Existing::Finished(vol) => {
            // The rename may be only in memory (the earlier run died or failed
            // before its own fsync of `D/`): the entry is last, so make it
            // durable first.
            ports
                .store
                .fs
                .fsync_dir(scratch.root())
                .map_err(|source| ImportError::Io {
                    op: "sync the data directory",
                    source,
                })?;
            // The volume `LOCK` stays held until the entry is made.
            ports
                .registrar
                .register(&entry)
                .map_err(|e| register_error(e, entry.dir))?;
            drop(vol);
            (true, RunHint::default())
        }
        exists::Existing::Nothing => {
            scratch.remove_leftover(ports.store.fs.as_ref())?;

            tracing::warn!(volume = %req.volume, "{NOTICE}");
            let index = hint::size_runs(ports.backend, &req.volume, admitted.pending_runs());
            tracing::info!(
                volume = %req.volume,
                bytes = index.bytes,
                unsized_runs = index.unsized_runs,
                "the warm will fetch the index runs"
            );

            build::build(req, &admitted, ports, &scratch, &json)?;
            ports
                .registrar
                .register(&entry)
                .map_err(|e| register_error(e, entry.dir))?;
            (false, index)
        }
    };
    // One site for both paths: a crash point name is declared once.
    point!(ports.points, "import.after_registry")?;
    Ok(imported(resumed, index))
}

/// The directory is renamed; a registry that says the name or uuid is taken
/// leaves a finished directory no rerun can claim, so the error names it.
fn register_error(e: lunix_iface::Error, dir: &std::path::Path) -> ImportError {
    if e.kind() == lunix_iface::ErrorKind::AlreadyExists {
        ImportError::RegisteredMeanwhile {
            dir: dir.to_path_buf(),
        }
    } else {
        ImportError::Register(e)
    }
}
