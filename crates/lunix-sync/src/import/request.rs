//! What an import is asked to do.

use std::path::Path;

use lunix_crypto::keyring::Unlock;
use lunix_format::local::{Pin, VolumeJson};
use lunix_format::{CommitSeq, VolumeUuid};
use lunix_s3::Backend;
use lunix_store::StoreOptions;

use super::points::ImportPoints;
use super::registrar::Registrar;

/// The credential of an import. A key means the volume must be `encrypted`, an
/// integrity credential that it must be `integrity`; plain needs none and a
/// credential for it is a downgrade refusal (§8.4 step 1).
pub enum ImportCredential<'a> {
    /// Key material of an encrypted volume.
    Key(Unlock<'a>),
    /// The credential of an integrity-only volume.
    Integrity(Unlock<'a>),
}

/// One import: `volume` of the bucket at `backend_url`, into `dir`.
pub struct ImportRequest<'a> {
    /// The volume's local name (1 to 64 of `[A-Za-z0-9._-]`).
    pub name: &'a str,
    /// The data directory `D`: the volume becomes `D/<uuid>` and the family
    /// keyring `D/families/<fid>/keyring`. Absolute.
    pub dir: &'a Path,
    /// `s3://bucket[/prefix]`; the volume lives under `<prefix>/<uuid>`.
    pub backend_url: &'a str,
    /// The volume to import.
    pub volume: VolumeUuid,
    /// The credential, if any.
    pub credential: Option<ImportCredential<'a>>,
    /// The fingerprint the orchestrator supplies.
    pub fingerprint: Option<[u8; 16]>,
    /// The trust-on-first-use pin (interactive CLI).
    pub pin: Option<Pin>,
    /// The highest `keyring_seq` seen elsewhere; the local family keyring's own
    /// sequence counts as seen too.
    pub keyring_seq_seen: u64,
    /// Import a detached volume.
    pub force: bool,
    /// Phase 4 (read-only time travel): `Some` is refused as unsupported.
    pub at_commit: Option<CommitSeq>,
    /// Settings applied to the new `volume.json`.
    pub json: Option<&'a dyn Fn(&mut VolumeJson)>,
}

/// The seams an import runs on.
pub struct ImportPorts<'a> {
    /// The bucket's backend; the import scopes it to the volume itself.
    pub backend: &'a Backend,
    /// The crash-point hook.
    pub points: &'a dyn ImportPoints,
    /// The volume registry; the entry is the last step of an import.
    pub registrar: &'a dyn Registrar,
    /// The options the new local volume is created with. Its [`FsOps`]
    /// (`StoreOptions::fs`) also carries every durability call the build
    /// makes itself, so a test sees them in order.
    ///
    /// [`FsOps`]: lunix_store::FsOps
    pub store: StoreOptions,
}
