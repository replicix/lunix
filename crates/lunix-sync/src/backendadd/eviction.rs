//! Step 6: the eviction seam (G18). Once the CONFIG is durable the backend is
//! `InSync` by definition, and the local store changes role: a **cache** the
//! evictor may trim, or, with `--keep-store`, a **store** that keeps every
//! object. The evictor and the durable tier setting are M12's (a `tier` key of
//! `volume.json` is an on-disk format change and a FREEZE item): until then
//! the role lives only in the intent (`Intent::keep_store`), and the seam
//! is called with it.
//!
//! The call is **idempotent**: a crash between it and the clearing of the
//! intent runs it again at the restart (class C), and a retried `complete`
//! calls it again. It runs after `backendadd.after_mode` (the hold and the
//! copy's pins are gone, the add has finished its own work) and **before** the
//! intent is cleared (an intent that outlives a failed switch makes the restart
//! run it again; one cleared first would lose the role).

use lunix_iface::Error;

/// What the local store becomes after the add.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StoreRole {
    /// A cache: the evictor may drop what the bucket holds.
    Cache,
    /// `--keep-store`: the local store keeps every object as a tier.
    Store,
}

/// The switch of the local store's role. M12 implements it; the add calls it
/// once the backend is `InSync`.
pub trait EvictionSwitch: Send + Sync {
    /// Gives the local store `role`. Idempotent.
    ///
    /// # Errors
    /// The switch could not be made; the intent stays and the restart calls it
    /// again.
    fn enable(&self, role: StoreRole) -> Result<(), Error>;
}

/// The seam before M12: the store keeps everything, whatever the role.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoEviction;

impl EvictionSwitch for NoEviction {
    fn enable(&self, _role: StoreRole) -> Result<(), Error> {
        Ok(())
    }
}

/// The role a request asks for.
pub(super) fn role_of(keep_store: bool) -> StoreRole {
    if keep_store {
        StoreRole::Store
    } else {
        StoreRole::Cache
    }
}
