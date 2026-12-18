//! The bucket side of the daemon (M16 run A): how a backend id becomes a
//! [`Backend`], without a credential ever leaving this module.
//!
//! | module | what |
//! |---|---|
//! | [`runtime`] | the bucket runtime: separate, multi-thread, built at the first backend use |
//! | [`creds`] | credential resolution per backend from the daemon's own environment or a profile |
//! | [`redact`] | the sentinel scaffold the redaction tests run on |
//!
//! [`BackendFactory`] is the only way the daemon builds a bucket client, so a
//! test factory (the fault store) runs the whole flow unchanged. The
//! production factory is [`ConfigBackends`].
//!
//! Every method of the factory blocks and must run on a plain thread (the
//! blocking facade of `lunix-s3` refuses a thread with a runtime context).

pub mod creds;
pub mod redact;
pub mod runtime;

#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use lunix_iface::clock::Clock;
use lunix_iface::ctl::{CtlError, ErrorCode};
use lunix_s3::{Backend, BackendConfig, BackendSpec, ServerTimeError};
use lunix_sync::backendadd::{AuthorityProbe, DoctorProbe};

use crate::config::{BackendConf, DaemonConfig};
use creds::{CredentialError, Credentials};
use runtime::{BucketRuntime, RuntimeError};

/// The call cap of the data backend (the `lunix-s3` default).
pub const DATA_CALL_CAP: Duration = Duration::from_secs(30);
/// The call cap of the lease backend: one lease call, so a release join waits
/// at most this long (M6 S6).
pub const LEASE_CALL_CAP: Duration = Duration::from_secs(10);

/// Which of a volume's two handles is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// Segments, packs, runs, commits (`call_cap` 30 s).
    Data,
    /// The lease only (`call_cap` 10 s).
    Lease,
}

/// Why a backend could not be built or probed.
#[derive(Debug, thiserror::Error)]
pub enum FactoryError {
    /// `lunixd.toml` has no `backend.<id>.*` for the id.
    #[error("backend {id:?} is not configured in lunixd.toml (backend.{id}.*)")]
    NotConfigured {
        /// The id.
        id: String,
    },
    /// The URL is not a usable bucket URL.
    #[error("backend {id:?}: {why}")]
    Url {
        /// The id.
        id: String,
        /// What is wrong (never the URL's query or userinfo).
        why: String,
    },
    /// The credentials could not be resolved.
    #[error("backend {id:?}: {source}")]
    Credentials {
        /// The id.
        id: String,
        /// Why.
        #[source]
        source: CredentialError,
    },
    /// The bucket runtime could not start.
    #[error("bucket runtime: {0}")]
    Runtime(#[from] RuntimeError),
    /// The client could not be opened.
    #[error("backend {id:?}: {source}")]
    Open {
        /// The id.
        id: String,
        /// The `lunix-s3` error (its text never echoes a reply).
        #[source]
        source: lunix_iface::Error,
    },
    /// The bucket did not answer the clock probe (it may come back).
    #[error("backend {id:?}: the bucket clock probe failed")]
    Probe {
        /// The id.
        id: String,
    },
    /// The factory has no doctor: it cannot say whether the bucket may be an
    /// authority, so an add is refused.
    #[error("backend {id:?}: no doctor is available to judge the bucket")]
    NoDoctor {
        /// The id.
        id: String,
    },
    /// The bucket's clock cannot be read: it answered without a usable `Date`,
    /// or the probe has nothing to sign with. Retrying does not help.
    #[error("backend {id:?}: the bucket's clock cannot be read ({why})")]
    ClockUnreadable {
        /// The id.
        id: String,
        /// Why.
        why: &'static str,
    },
}

impl FactoryError {
    /// The control error a call answers with.
    pub fn ctl(&self) -> CtlError {
        let code = match self {
            Self::NotConfigured { .. } => ErrorCode::BackendNotConfigured,
            Self::Url { .. } | Self::Credentials { .. } => ErrorCode::Invalid,
            Self::ClockUnreadable { .. } => ErrorCode::ClockSkew,
            Self::Open { source, .. } if lunix_s3::is_transient(source) => {
                ErrorCode::BucketUnreachable
            }
            Self::Probe { .. } => ErrorCode::BucketUnreachable,
            Self::Open { .. } => ErrorCode::Io,
            Self::Runtime(_) | Self::NoDoctor { .. } => ErrorCode::Internal,
        };
        CtlError::new(code, self.to_string())
    }
}

/// Builds the bucket clients of a volume.
pub trait BackendFactory: Send + Sync + fmt::Debug {
    /// True when the host configures backend `id` (answered without I/O).
    fn configured(&self, id: &str) -> bool;

    /// The one configured backend id, `None` when none or several are
    /// configured: what `volume import` takes when `--backend` is not given
    /// (design Q4). A factory that does not list its ids answers `None`.
    fn sole_id(&self) -> Option<String> {
        None
    }

    /// A client for backend `id` at `url` (a normalised `s3://` URL), sharing
    /// the engine's `clock`.
    ///
    /// # Errors
    /// [`FactoryError::NotConfigured`] before anything else is touched; the
    /// others as named.
    fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn Clock>,
    ) -> Result<Backend, FactoryError>;

    /// The runtime the bucket clients run on (the tier's request tasks run on
    /// it too).
    ///
    /// # Errors
    /// [`FactoryError::Runtime`] when it cannot start.
    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError>;

    /// The doctor for backend `id` at `url`: what `backend add` asks before a
    /// byte leaves the host (review 52: the add never assumes an authority).
    /// Its verdict needs a control thread, never a runtime context.
    ///
    /// # Errors
    /// [`FactoryError::NotConfigured`], the URL or credential errors, and
    /// [`FactoryError::NoDoctor`] for a factory that has none (the default:
    /// refused, the safe side).
    fn authority_probe(
        &self,
        id: &str,
        _url: &str,
    ) -> Result<Arc<dyn AuthorityProbe>, FactoryError> {
        Err(FactoryError::NoDoctor { id: id.to_owned() })
    }

    /// The bucket's own clock, Unix milliseconds at second resolution (the
    /// `Date` of one signed request), for the skew check of an attach. It is
    /// read through `backend`, the volume's own client (whatever credential
    /// source it opened with), not through a client of its own.
    ///
    /// # Errors
    /// [`FactoryError::NotConfigured`]; [`FactoryError::Probe`] when the bucket
    /// does not answer; [`FactoryError::ClockUnreadable`] when it answers
    /// without a usable `Date`.
    fn server_time_ms(
        &self,
        id: &str,
        backend: &Backend,
        clock: Arc<dyn Clock>,
    ) -> Result<i64, FactoryError>;
}

/// The `BackendConfig` of a handle: the defaults, the shared clock and the
/// call cap of its kind.
pub fn backend_config(kind: BackendKind, clock: Arc<dyn Clock>) -> BackendConfig {
    BackendConfig {
        call_cap: match kind {
            BackendKind::Data => DATA_CALL_CAP,
            BackendKind::Lease => LEASE_CALL_CAP,
        },
        clock,
        ..BackendConfig::default()
    }
}

/// A lookup of an environment variable by name.
pub type EnvFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The production factory: `backend.<id>.*` of `lunixd.toml` plus the
/// daemon's environment.
pub struct ConfigBackends {
    backends: std::collections::BTreeMap<String, BackendConf>,
    runtime: Arc<BucketRuntime>,
    env: EnvFn,
    files: Box<dyn Fn() -> Option<String> + Send + Sync>,
}

impl fmt::Debug for ConfigBackends {
    // Ids and runtime only: the environment closure is never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigBackends")
            .field("backends", &self.backends.keys().collect::<Vec<_>>())
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

impl ConfigBackends {
    /// The factory of `cfg`, reading the process environment and the shared
    /// credentials file.
    pub fn new(cfg: &DaemonConfig, runtime: Arc<BucketRuntime>) -> Self {
        Self::with_sources(
            cfg,
            runtime,
            Box::new(|name| std::env::var(name).ok()),
            Box::new(creds::read_shared_credentials_file),
        )
    }

    /// As [`Self::new`] with the environment (`env`) and the text of the
    /// shared credentials file (`files`) injected, for tests.
    pub fn with_sources(
        cfg: &DaemonConfig,
        runtime: Arc<BucketRuntime>,
        env: EnvFn,
        files: Box<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> Self {
        Self {
            backends: cfg.backends.clone(),
            runtime,
            env,
            files,
        }
    }

    fn conf(&self, id: &str) -> Result<&BackendConf, FactoryError> {
        self.backends
            .get(id)
            .ok_or_else(|| FactoryError::NotConfigured { id: id.to_owned() })
    }

    /// The spec of `url` with the endpoint options of `conf`.
    fn spec(id: &str, conf: &BackendConf, url: &str) -> Result<BackendSpec, FactoryError> {
        let (mut spec, _) =
            lunix_sync::backendadd::url::normalise(url).map_err(|e| FactoryError::Url {
                id: id.to_owned(),
                why: e.to_string(),
            })?;
        spec.endpoint = conf.endpoint.clone();
        if conf.region.is_some() {
            spec.region = conf.region.clone();
        }
        spec.path_style = conf.path_style;
        spec.allow_http = conf.allow_http;
        Ok(spec)
    }

    fn credentials(&self, id: &str, conf: &BackendConf) -> Result<Credentials, FactoryError> {
        creds::resolve(id, conf, &*self.env, &*self.files).map_err(|source| {
            FactoryError::Credentials {
                id: id.to_owned(),
                source,
            }
        })
    }
}

impl BackendFactory for ConfigBackends {
    fn configured(&self, id: &str) -> bool {
        self.backends.contains_key(id)
    }

    fn sole_id(&self) -> Option<String> {
        let mut ids = self.backends.keys();
        match (ids.next(), ids.next()) {
            (Some(only), None) => Some(only.clone()),
            _ => None,
        }
    }

    fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn Clock>,
    ) -> Result<Backend, FactoryError> {
        let conf = self.conf(id)?;
        let spec = Self::spec(id, conf, url)?;
        let creds = self.credentials(id, conf)?;
        let handle = self.runtime.handle()?;
        Backend::open(
            id,
            &spec,
            creds.into_static(),
            handle,
            backend_config(kind, clock),
        )
        .map_err(|source| FactoryError::Open {
            id: id.to_owned(),
            source,
        })
    }

    fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
        Ok(self.runtime.handle()?)
    }

    fn authority_probe(
        &self,
        id: &str,
        url: &str,
    ) -> Result<Arc<dyn AuthorityProbe>, FactoryError> {
        let conf = self.conf(id)?;
        let spec = Self::spec(id, conf, url)?;
        let creds = self.credentials(id, conf)?.into_static();
        Ok(Arc::new(DoctorProbe::new(spec, creds)))
    }

    fn server_time_ms(
        &self,
        id: &str,
        backend: &Backend,
        _clock: Arc<dyn Clock>,
    ) -> Result<i64, FactoryError> {
        self.conf(id)?;
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(RuntimeError::OnRuntimeThread.into());
        }
        backend.server_time_ms().map_err(|e| probe_error(id, e))
    }
}

/// What a failed clock probe is to the attach. Only an unanswered request may
/// come back; every other cause (no date, nothing to sign with, a client this
/// process could not set up, a client without a probe) is a hard refusal that
/// no retry mends, and a cause added later is one too.
fn probe_error(id: &str, e: ServerTimeError) -> FactoryError {
    let hard = |why| FactoryError::ClockUnreadable {
        id: id.to_owned(),
        why,
    };
    match e {
        ServerTimeError::Unreachable => FactoryError::Probe { id: id.to_owned() },
        ServerTimeError::NoDate => hard("the answer has no readable Date header"),
        ServerTimeError::Credentials => hard("no credentials to sign the probe with"),
        ServerTimeError::Config => hard("the probe's client could not be set up"),
        // No probe, a runtime thread, or a cause added later.
        _ => hard("the client cannot probe the clock"),
    }
}
