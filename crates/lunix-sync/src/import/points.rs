//! The crash points of an import: one list, and the hook the tests install.
//!
//! The sites arrive with the build of the local half (`import::build`); the
//! list is declared first so the crash tests loop over names the sources are
//! checked against.

use lunix_iface::Error;

/// Every crash point of an import, in protocol order.
pub const POINTS: &[&str] = &[
    "import.after_volume",
    "import.after_keyring",
    "import.after_commits",
    "import.after_pins",
    "import.after_index",
    "import.after_rename",
    "import.after_registry",
];

/// A test hook at each durable step, as `AddPoints` is for the backend add:
/// the process-level `crashpoint!` of the same name is compiled out unless the
/// `crashpoints` feature is on. `Err` ends the import at once, as if the
/// process had been killed there.
pub trait ImportPoints: Send + Sync {
    /// Called at the named point.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<(), Error>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoImportPoints;

impl ImportPoints for NoImportPoints {
    fn hit(&self, _name: &'static str) -> Result<(), Error> {
        Ok(())
    }
}
