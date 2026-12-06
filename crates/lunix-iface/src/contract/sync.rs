//! Control-commit contract tests. See the [`ControlCommits`] docs.

use lunix_format::CommitSeq;

use crate::error::ErrorKind;
use crate::sync::{ControlCommits, ControlKind, SealedControl};

/// What the suite needs from an implementation under test.
pub trait ControlFixture {
    /// The implementation.
    type Commits: ControlCommits;

    /// The implementation.
    fn commits(&self) -> &Self::Commits;

    /// The engine's local tip now (what a restart would find).
    fn local_tip(&self) -> CommitSeq;

    /// A control commit for the slot right after the tip.
    fn next_kind(&self) -> ControlKind;

    /// Bytes that look like a commit but were not sealed by this engine.
    fn foreign_bytes(&self) -> Vec<u8>;
}

/// `seal` returns the slot asked for and changes nothing locally.
pub fn seal_has_no_local_effect<F: ControlFixture>(f: &F) {
    let tip = f.local_tip();
    let kind = f.next_kind();
    let sealed = f.commits().seal(kind.clone()).expect("seal");
    assert_eq!(sealed.seq(), kind.slot(), "sealed at the slot asked for");
    assert!(!sealed.bytes().is_empty(), "a sealed commit has bytes");
    assert_eq!(f.local_tip(), tip, "seal must not move the tip");
    let again = f.commits().seal(kind).expect("seal again");
    assert_eq!(
        again.seq(),
        sealed.seq(),
        "an uninstalled seal leaves no trace"
    );
}

/// `install` of what `seal` returned makes it the local tip.
pub fn install_writes_the_sealed_bytes<F: ControlFixture>(f: &F) {
    let kind = f.next_kind();
    let sealed = f.commits().seal(kind.clone()).expect("seal");
    let seq = f.commits().install(&sealed).expect("install");
    assert_eq!(seq, kind.slot());
    assert_eq!(f.local_tip(), seq, "the installed commit is the tip");
}

/// `install` refuses bytes the engine did not seal and writes nothing.
pub fn install_of_foreign_bytes_is_refused<F: ControlFixture>(f: &F) {
    let tip = f.local_tip();
    let slot = f.next_kind().slot();
    let foreign = SealedControl::new(slot, f.foreign_bytes());
    let err = f.commits().install(&foreign).expect_err("must be refused");
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert_eq!(f.local_tip(), tip, "a refused install writes nothing");
}
