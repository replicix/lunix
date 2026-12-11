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
}

/// Why the sweep leaves a run alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keep {
    /// The manifest installs it.
    Installed,
    /// A FULL names it.
    Named,
    /// An id above the mark that no rule releases ([`AboveMark`]).
    AboveMark,
}

/// The sweep's verdict on one run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunVerdict {
    /// Leave it.
    Keep(Keep),
    /// It may be condemned; the normal grace, recheck and delete path judges
    /// it, [`Subject::Run`] carries the class.
    Candidate(Subject),
}

/// Judges one listed run.
pub fn judge(installed: Installed, named: NamedByFull, above: AboveMark) -> RunVerdict {
    match (installed, named) {
        (Installed::Yes, _) => RunVerdict::Keep(Keep::Installed),
        (Installed::No, NamedByFull::Yes) => RunVerdict::Keep(Keep::Named),
        (Installed::No, NamedByFull::No) if above.keeps() => RunVerdict::Keep(Keep::AboveMark),
        (Installed::No, NamedByFull::No) => RunVerdict::Candidate(Subject::Run { above }),
    }
}
