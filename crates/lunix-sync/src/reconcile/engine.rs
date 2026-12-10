//! What the online path needs of the engine.

use lunix_iface::sync::ControlCommits;

use crate::lease::Waker;

/// The engine as attach reconcile sees it: its control calls (`hold`, `seal`,
/// `install`, `adopt`), the two admission figures the publisher is seeded
/// from, and the waker the lease calls when the fence changes. The stack
/// implements it over its engine (`lunix-sync` does not depend on the engine
/// crate), the way `AddEngine` does for a backend add.
pub trait ReconcileEngine: ControlCommits {
    /// Bytes the engine admitted since this open (`Engine::admitted_bytes`).
    fn admitted_bytes(&self) -> u64;
    /// Bytes in the journal that no cut has taken yet
    /// (`Engine::journal_charged`).
    fn journal_charged(&self) -> u64;
    /// The engine's waker (`Engine::waker`).
    fn waker(&self) -> Waker;
}
