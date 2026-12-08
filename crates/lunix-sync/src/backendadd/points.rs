//! The crash points of the add: one list, checked against the sources by
//! `tests/backendadd_points.rs` (it walks `src/backendadd/` for `point!`
//! sites), and exercised by `tests/backendadd_resume.rs`, so the list the crash
//! tests loop over is generated from the code.

use lunix_iface::Error;

/// Every crash point of the add, in protocol order. M5's `epoch.*` points ride
/// the same hook once the flip lands.
pub const POINTS: &[&str] = &[
    "backendadd.begin",
    "backendadd.after_volume",
    "backendadd.after_keyring",
    "backendadd.after_lease",
    "copy.after_object",
    "copy.after_round",
    "barrier.paused",
    "barrier.after_delta",
    "backendadd.after_intent_barrier",
    "backendadd.after_commits",
];

/// A test hook at each durable step, as `PublishPoints` is for the publisher:
/// the process-level `crashpoint!` of the same name is compiled out unless the
/// `crashpoints` feature is on. `Err` ends the add at once: no further request
/// leaves, as if the process had been killed there.
pub trait AddPoints: Send + Sync {
    /// Called at the named point.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<(), Error>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoPoints;

impl AddPoints for NoPoints {
    fn hit(&self, _name: &'static str) -> Result<(), Error> {
        Ok(())
    }
}
