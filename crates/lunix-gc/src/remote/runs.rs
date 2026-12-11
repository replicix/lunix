//! The run sweep: index runs that only the bucket holds (design section 7).
//!
//! A predecessor's run, named by no window FULL and not installed in this
//! index's manifest, is collected by a small sweep with the same judge as any
//! other object. The two facts come from the **FULLs**, never from the local
//! `ChunkIndex::runs()`: a host that is not the writer of a run does not have
//! it installed, and "not in my manifest" alone would condemn a run that a
//! retained FULL still names (p2-import requirement 5, F1).

use super::epoch::AboveMark;
use super::gate::Subject;

/// Whether this index's manifest installs the run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Installed {
    /// The manifest lists it.
    Yes,
    /// It does not.
    No,
}

/// Whether a retained, pinned or window FULL names the run in `index_packs`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NamedByFull {
    /// Some FULL names it.
    Yes,
    /// None does.
    No,
    /// A FULL of the roots could not be read: nothing is known, no call.
    Unread,
}

/// Whether the run is output of this engine that the manifest has not
/// installed yet (a merge output of the mark's `outputs`, C3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InFlight {
    /// It is in `outputs`.
    Yes,
    /// It is not.
    No,
}

/// Why the sweep leaves a run alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keep {
    /// The manifest installs it.
    Installed,
    /// A FULL names it.
    Named,
    /// This engine's own output, not installed yet.
    InFlight,
    /// An id above the mark that no rule releases ([`AboveMark`]).
    AboveMark,
}

/// The sweep's verdict on one run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunVerdict {
    /// Leave it.
    Keep(Keep),
    /// A FULL could not be read: decide again at a later pass.
    Wait,
    /// It may be condemned; the normal grace, recheck and delete path judges
    /// it, [`Subject::Run`] carries the class.
    Candidate(Subject),
}

/// Judges one listed run. `installed` and `named` are read again at the
/// recheck (E-h).
pub fn judge(
    installed: Installed,
    named: NamedByFull,
    in_flight: InFlight,
    above: AboveMark,
) -> RunVerdict {
    match (installed, in_flight) {
        (Installed::Yes, _) => return RunVerdict::Keep(Keep::Installed),
        (Installed::No, InFlight::Yes) => return RunVerdict::Keep(Keep::InFlight),
        (Installed::No, InFlight::No) => {}
    }
    match named {
        NamedByFull::Yes => RunVerdict::Keep(Keep::Named),
        NamedByFull::Unread => RunVerdict::Wait,
        NamedByFull::No if above.keeps() => RunVerdict::Keep(Keep::AboveMark),
        NamedByFull::No => RunVerdict::Candidate(Subject::Run { above }),
    }
}
