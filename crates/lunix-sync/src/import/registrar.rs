//! The registry port (D12): `lunix-sync` has no edge to `lunixd`, so the
//! volume registry is reached through this trait, which the daemon
//! implements over its `Registry` and the tests over a map.

use std::path::Path;

use lunix_format::VolumeUuid;
use lunix_iface::Error;

/// What the registry is asked to record: the volume's local name, its uuid
/// and its directory `D/<uuid>`.
#[derive(Clone, Copy, Debug)]
pub struct Registration<'a> {
    /// The local name.
    pub name: &'a str,
    /// The volume.
    pub volume: VolumeUuid,
    /// The volume directory.
    pub dir: &'a Path,
}

/// The volume registry as an import sees it.
pub trait Registrar: Send + Sync {
    /// Whether a volume of this local name is registered.
    ///
    /// # Errors
    /// The registry could not be read.
    fn name_taken(&self, name: &str) -> Result<bool, Error>;

    /// Whether this uuid is registered.
    ///
    /// # Errors
    /// The registry could not be read.
    fn uuid_registered(&self, volume: &VolumeUuid) -> Result<bool, Error>;

    /// Records the volume, durably. The import may hold the volume's `LOCK`
    /// while it calls this: an implementation must not open the volume.
    /// `AlreadyExists` when the name or the uuid was registered in the
    /// meantime; the entry is all or nothing.
    ///
    /// # Errors
    /// `AlreadyExists`, or the registry could not be written.
    fn register(&self, entry: &Registration<'_>) -> Result<(), Error>;
}
