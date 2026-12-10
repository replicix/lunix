//! Why an import stopped. Every variant is typed so the caller decides.

use lunix_crypto::AttachError;
use lunix_format::{FormatError, VolumeUuid};
use lunix_iface::Error;

use crate::backendadd::UrlRefused;
use crate::chain::ChainError;

/// Why the local family keyring was refused (a file that exists is never
/// treated as absent: the rule of §20 for pins).
#[derive(Debug, thiserror::Error)]
pub enum LocalKeyringFault {
    /// The bytes do not decode.
    #[error("it does not decode: {0}")]
    Decode(#[from] FormatError),
    /// It names another family than its path.
    #[error("it belongs to another family")]
    WrongFamily,
}

/// Why an import stopped.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The URL is refused.
    #[error(transparent)]
    Url(#[from] UrlRefused),
    /// A request that this phase does not serve (`at_commit`).
    #[error("unsupported: {what}")]
    Unsupported {
        /// What was asked.
        what: &'static str,
    },
    /// The bucket holds no `volume` object under that uuid.
    #[error("the bucket holds no volume {0:?}")]
    NoVolume(VolumeUuid),
    /// The descriptor names another volume than the one asked for.
    #[error("the descriptor is of volume {found:?}, not {wanted:?}")]
    WrongVolume {
        /// The uuid asked for.
        wanted: VolumeUuid,
        /// The uuid the descriptor carries.
        found: VolumeUuid,
    },
    /// The descriptor is not a valid structure.
    #[error("the volume descriptor is invalid: {0}")]
    Descriptor(#[source] FormatError),
    /// The attach check refused (the matrix's results).
    #[error("attach refused: {0}")]
    Attach(#[from] AttachError),
    /// The local family keyring exists and is not usable.
    #[error("the local family keyring is rejected: {0}")]
    LocalKeyringRejected(#[source] LocalKeyringFault),
    /// The local family keyring and the bucket's have the same sequence and
    /// different bytes.
    #[error("the local family keyring and the bucket's have the same sequence and differ")]
    KeyringFork,
    /// A lean (`id_len` 0) volume in a keyed mode cannot use a backend: its
    /// reads cannot check an extent against the map's id prefix.
    #[error("a backend cannot be used on a lean (id_len 0) volume in {mode} mode")]
    LeanKeyed {
        /// `integrity` or `encrypted`.
        mode: &'static str,
    },
    /// The chain: discovery, authentication, links, policy.
    #[error(transparent)]
    Chain(#[from] ChainError),
    /// No CONFIG at or below the tip: an unfinished initial sync.
    #[error("the chain has no CONFIG at or below its tip: an unfinished initial sync")]
    NoConfig,
    /// The newest CONFIG says the volume is detached.
    #[error("the volume is detached; import it with force")]
    Detached,
    /// The newest CONFIG names an authority that is not the import URL.
    #[error("the authority is {authority}, not {import}")]
    AuthorityUrlMismatch {
        /// The authority's URL as the CONFIG carries it.
        authority: String,
        /// The normalised import URL.
        import: String,
    },
    /// The newest CONFIG names an authority that none of its backends has.
    #[error("the CONFIG names the authority {id:?}, which is not one of its backends")]
    AuthorityUnknown {
        /// The authority id.
        id: String,
    },
    /// Listed commits kept answering 404 while the newest CONFIG was sought.
    #[error("the newest CONFIG could not be found: listed commits vanished in {rounds} rounds")]
    ConfigUnstable {
        /// LIST rounds tried.
        rounds: u32,
    },
    /// A request failed for a reason that says nothing about the bucket's
    /// content: I/O, a transient or permanent S3 failure, a refusal.
    #[error("{op}: {source}")]
    Store {
        /// What was attempted.
        op: &'static str,
        /// The reader's error.
        #[source]
        source: Error,
    },
    /// Reading the local family keyring failed for a reason other than its
    /// absence.
    #[error("{op}: {source}")]
    Io {
        /// What was attempted.
        op: &'static str,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// A volume of this name or uuid is already there: registered, attached
    /// before (a rollback floor), or a directory that is not this import's.
    /// Nothing was touched.
    #[error("volume exists: {why}")]
    VolumeExists {
        /// Which rule found it.
        why: &'static str,
    },
    /// `D/<uuid>.importing` is a symlink or a file, not a directory.
    #[error("the scratch name is not a directory; remove it by hand")]
    ScratchNotDirectory,
    /// The directory is built and renamed but the registry refused or
    /// failed. The directory stays; the same command finishes it.
    #[error("imported, not registered; run the same command again: {0}")]
    Register(#[source] Error),
    /// The directory is built and renamed, but the registry took the name or
    /// the uuid in the meantime. The directory is whole and unregistered; the
    /// same command cannot claim it while the name is taken.
    #[error(
        "imported into {} but the registry took the name or uuid meanwhile; \
         remove that directory, or run the import again under the same name once it is free",
        dir.display()
    )]
    RegisteredMeanwhile {
        /// The finished directory.
        dir: std::path::PathBuf,
    },
    /// Another process holds a lock the import needs: the scratch lock (an
    /// import of this uuid is running) or the family lock (a key change).
    #[error("busy: {what}")]
    Busy {
        /// The lock.
        what: &'static str,
    },
    /// An injected crash point.
    #[error("crash point: {0}")]
    Point(#[source] Error),
}

impl ImportError {
    pub(crate) fn store(op: &'static str, source: Error) -> Self {
        Self::Store { op, source }
    }
}
