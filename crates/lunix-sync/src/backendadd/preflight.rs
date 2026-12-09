//! Step 0: everything that can be refused before a byte leaves the host.
//!
//! In order: the URL (no userinfo, query or fragment), the unsynced cap
//! (the own EPOCH will not install without one), a lean volume in a keyed mode
//! (S15: refused), the plain acknowledgement,
//! the intent of an earlier attempt (the same operation is adopted, another
//! is `OtherAddInProgress`), the local chain (S-11: a local-only volume has no
//! EPOCH, CONFIG or commit of epoch > 0, unless this is the resume of this
//! operation), the space gate (the copy's holds must not drive the ladder),
//! and, for a fresh start, the doctor. Then the intent `Begun` is durable and
//! `backendadd.begin` is hit. Nothing is written to the bucket here.
//!
//! A resume skips the doctor: its verdict was the condition of starting, the
//! lease CAS proves the conditional writes again, and every later object is
//! proved by content.

use lunix_format::keyring::{Keyring, SlotParams};
use lunix_format::{CryptoMode, IdLen};
use lunix_iface::space::{SpaceGate, ThrottleState};
use lunix_iface::Error;
use lunix_s3::doctor::{self, Verdict};
use lunix_s3::{BackendSpec, S3Credentials};

use super::config::{AddConfig, Ports};
use super::error::AddError;
use super::intent::Intent;
use super::local::{self, Descriptor};
use super::plan::{open_plan, ChainFacts, OpenPlan};
use super::url;

/// The doctor's say on a bucket.
pub trait AuthorityProbe: Send + Sync {
    /// The verdict.
    ///
    /// # Errors
    /// The probe could not run at all.
    fn verdict(&self) -> Result<Verdict, Error>;
}

/// The real doctor. It builds its own runtime, so [`verdict`](Self::verdict)
/// must run on a control thread, never inside a runtime; tests use a
/// fixed-verdict probe or run `doctor::run` on the fault store.
#[derive(Debug)]
pub struct DoctorProbe {
    spec: BackendSpec,
    creds: Option<S3Credentials>,
    opts: doctor::Options,
}

impl DoctorProbe {
    /// A probe of `spec` with the default (bounded) run.
    pub fn new(spec: BackendSpec, creds: Option<S3Credentials>) -> Self {
        Self {
            spec,
            creds,
            opts: doctor::Options::default(),
        }
    }
}

impl AuthorityProbe for DoctorProbe {
    fn verdict(&self) -> Result<Verdict, Error> {
        doctor::run_blocking(&self.spec, self.creds.clone(), &self.opts).map(|r| r.verdict)
    }
}

/// Something the CLI prints; the library does not.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Notice {
    /// An `integrity` volume whose only slot is the local key file: another
    /// host's `volume import` needs `integrity.key` or a passphrase slot (G14).
    IntegrityKeyFileOnly,
}

/// What step 0 hands on.
#[derive(Clone, Debug)]
pub struct Preflight {
    /// The intent, as it is now durable.
    pub intent: Intent,
    /// True when an intent of this operation was found (a resume).
    pub resumed: bool,
    /// The notices for the operator.
    pub notices: Vec<Notice>,
    /// The normalised URL.
    pub url: String,
    pub(crate) descriptor: Descriptor,
}

impl Preflight {
    /// The descriptor bytes (`volume` is these exact bytes).
    pub fn volume_bytes(&self) -> &[u8] {
        &self.descriptor.bytes
    }

    /// The volume's crypto mode.
    pub fn crypto_mode(&self) -> CryptoMode {
        self.descriptor.decoded.crypto_mode
    }

    /// The volume's key family.
    pub fn family(&self) -> lunix_format::FamilyId {
        self.descriptor.decoded.family_id
    }
}

/// The inputs of step 0 besides the request.
pub(crate) struct PreflightDeps<'a> {
    pub(crate) ports: &'a Ports,
    pub(crate) probe: &'a dyn AuthorityProbe,
    pub(crate) space: &'a dyn SpaceGate,
}

/// S15: a backend cannot be used on a lean (`id_len` 0) volume in a keyed
/// mode. The preflight and the resume of an add both ask.
///
/// # Errors
/// `LeanKeyedVolume`.
pub(crate) fn refuse_lean_keyed(id_len: IdLen, mode: CryptoMode) -> Result<(), AddError> {
    if id_len != IdLen::Zero {
        return Ok(());
    }
    match mode {
        CryptoMode::Plain => Ok(()),
        CryptoMode::Integrity => Err(AddError::LeanKeyedVolume { mode: "integrity" }),
        CryptoMode::Encrypted => Err(AddError::LeanKeyedVolume { mode: "encrypted" }),
    }
}

/// Runs step 0.
///
/// # Errors
/// [`AddError`]: every refusal is typed and nothing is left behind but,
/// after the last check, the intent `Begun`.
pub(crate) fn run(cfg: &AddConfig, deps: &PreflightDeps<'_>) -> Result<Preflight, AddError> {
    let ports = deps.ports;
    let (_spec, url) = url::normalise(&cfg.url)?;
    if cfg.unsynced_max == 0 {
        return Err(AddError::UnsyncedMaxZero);
    }
    let desc = local::descriptor(&*ports.dir)?;
    // S15: before anything else about the volume is asked.
    refuse_lean_keyed(desc.decoded.id_len, desc.decoded.crypto_mode)?;
    if desc.decoded.crypto_mode == CryptoMode::Plain && !cfg.ack_plain {
        return Err(AddError::PlainNeedsAck);
    }

    let existing = ports.intents.load()?;
    if let Some(i) = &existing {
        if !i.is_same_operation(&cfg.backend_id, &url) {
            return Err(AddError::OtherAddInProgress {
                backend_id: i.backend_id().to_owned(),
            });
        }
    }
    let floor = ports.dir.rollback_floor().map_err(AddError::Local)?;
    let facts = ChainFacts::scan(&*ports.commits, &*ports.codec, floor)?
        .ok_or(AddError::EmptyLocalChain)?;
    match &existing {
        None => {
            // S-11: a local-only volume has none of these; 5a would upload
            // them and `NoConfig` would no longer decide that the bucket is
            // not yet a volume.
            if let Some(m) = facts.marker {
                return Err(AddError::NotLocalOnly { seq: m.seq.0 });
            }
        }
        Some(i) => match open_plan(&desc.hash, Some(i), &facts)? {
            OpenPlan::Unheld { .. } => {}
            OpenPlan::NoAdd | OpenPlan::Held { .. } | OpenPlan::Finish => {
                return Err(AddError::PastTheFlip);
            }
        },
    }

    let state = deps.space.snapshot().throttle.state;
    if state != ThrottleState::Open {
        return Err(AddError::SpaceNotOpen { state });
    }

    let notices = notices(&desc, &*ports.dir)?;

    if existing.is_none() {
        match deps.probe.verdict().map_err(AddError::DoctorFailed)? {
            Verdict::Authority => {}
            Verdict::AuthorityWithWarnings => {
                if !cfg.accept_warnings {
                    return Err(AddError::DoctorWarnings);
                }
            }
            verdict @ (Verdict::MirrorOnly | Verdict::NotCapable | Verdict::CannotRun) => {
                return Err(AddError::DoctorRefused { verdict });
            }
        }
    }

    let (intent, resumed) = match existing {
        Some(i) => (i, true),
        None => {
            let i = Intent::begun(&cfg.backend_id, &url, cfg.keep_store, desc.hash)?;
            ports.intents.store(&i)?;
            point!(ports.points, "backendadd.begin")?;
            (i, false)
        }
    };
    Ok(Preflight {
        intent,
        resumed,
        notices,
        url,
        descriptor: desc,
    })
}

fn notices(
    desc: &Descriptor,
    dir: &dyn lunix_iface::store::VolumeDir,
) -> Result<Vec<Notice>, AddError> {
    if desc.decoded.crypto_mode != CryptoMode::Integrity {
        return Ok(Vec::new());
    }
    let bytes = local::keyring_bytes(dir, &desc.decoded.family_id)?;
    let ring = Keyring::decode(&bytes).map_err(|e| AddError::Local(e.into()))?;
    let only_file = !ring.slots.is_empty()
        && ring
            .slots
            .iter()
            .all(|s| matches!(s.params, SlotParams::KeyFile));
    Ok(if only_file {
        vec![Notice::IntegrityKeyFileOnly]
    } else {
        Vec::new()
    })
}
