//! Control-commit contract tests. See the [`ControlCommits`] docs, in
//! particular "What ours means" and "What `adopt` accepts".
//!
//! Every test reads the **commit store** through [`ControlFixture::stored`],
//! not the engine's memory, and compares bytes. Together they fail an
//! implementation whose `seal` writes locally, whose `install` re-seals or
//! only checks that the bytes decode, or whose notion of "ours" lives in
//! process memory.

use lunix_format::{CommitSeq, Epoch};

use crate::error::ErrorKind;
use crate::sync::{ControlCommits, ControlKind, SealedControl};

/// A commit that is **not** ours, built by the fixture at a given slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Foreign {
    /// Well-formed (it opens under the volume's keys), right slot and parent,
    /// but the epoch is above the lease epoch: the race loser's rival.
    HigherEpoch,
    /// Well-formed, right slot and parent, EPOCH or CONFIG, with an epoch
    /// below the lease epoch (not below the parent's): an earlier tenure's.
    LowerEpoch,
    /// Well-formed, right slot and epoch, but a wrong `parent_hash`.
    WrongParent,
    /// Well-formed, but its body names another `commit_seq` than the slot.
    WrongSlot,
    /// Right structure and fields, but the MAC does not verify.
    BadMac,
    /// Well-formed FULL commit, right slot, parent and epoch.
    Full,
}

impl Foreign {
    /// Every variant.
    pub const ALL: [Foreign; 6] = [
        Self::HigherEpoch,
        Self::LowerEpoch,
        Self::WrongParent,
        Self::WrongSlot,
        Self::BadMac,
        Self::Full,
    ];

    /// The variants `install` refuses besides the ones `adopt` takes.
    pub fn adoptable(self) -> bool {
        matches!(self, Self::LowerEpoch)
    }
}

/// What the suite needs from an implementation under test. The fixture owns a
/// commit store that survives [`reopen`](Self::reopen), a local chain whose
/// tip is `local_tip()` and a lease epoch of at least 2 (so that a lower epoch
/// exists above the parent's).
pub trait ControlFixture {
    /// The implementation.
    type Commits: ControlCommits;

    /// The implementation under test.
    fn commits(&self) -> &Self::Commits;

    /// The engine's local tip now.
    fn local_tip(&self) -> CommitSeq;

    /// The bytes in the commit store for `seq`, read from the store itself.
    fn stored(&self, seq: CommitSeq) -> Option<Vec<u8>>;

    /// The lease epoch of this attach.
    fn lease_epoch(&self) -> Epoch;

    /// A control commit request at `slot` with `epoch`.
    fn kind_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind;

    /// Drops the implementation and opens a new one over the same commit
    /// store with the same lease epoch (a process restart). Nothing the old
    /// instance remembered survives.
    fn reopen(&mut self);

    /// A commit of the given kind, for slot `slot`.
    fn foreign(&self, which: Foreign, slot: CommitSeq) -> Vec<u8>;
}

fn next_slot<F: ControlFixture>(f: &F) -> CommitSeq {
    CommitSeq(f.local_tip().0 + 1)
}

fn own_kind<F: ControlFixture>(f: &F) -> ControlKind {
    f.kind_at(next_slot(f), f.lease_epoch())
}

/// `seal` returns the slot asked for and writes nothing, before or after a
/// restart.
pub fn seal_has_no_local_effect<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let slot = next_slot(f);
    let sealed = f.commits().seal(own_kind(f)).expect("seal");
    assert_eq!(sealed.seq(), slot, "sealed at the slot asked for");
    assert!(!sealed.bytes().is_empty(), "a sealed commit has bytes");
    assert_eq!(f.stored(slot), None, "seal must not write the commit store");
    assert_eq!(f.local_tip(), tip, "seal must not move the tip");
    f.reopen();
    assert_eq!(f.stored(slot), None, "no trace after a restart");
    assert_eq!(f.local_tip(), tip, "the tip after a restart");
}

/// `seal` refuses a slot that is not the tip plus 1 and a lease epoch that is
/// not this attach's.
pub fn seal_refuses_a_wrong_slot_or_epoch<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let lease = f.lease_epoch();
    for slot in [tip, CommitSeq(tip.0 + 2)] {
        let err = f
            .commits()
            .seal(f.kind_at(slot, lease))
            .expect_err("wrong slot");
        assert_eq!(err.kind(), ErrorKind::Invalid, "slot {slot}");
    }
    for epoch in [Epoch(lease.0 + 1), Epoch(lease.0 - 1)] {
        let err = f
            .commits()
            .seal(f.kind_at(next_slot(f), epoch))
            .expect_err("wrong epoch");
        assert_eq!(err.kind(), ErrorKind::Invalid, "epoch {epoch:?}");
    }
    assert_eq!(f.stored(next_slot(f)), None);
}

/// `install` stores exactly the sealed bytes, byte for byte.
pub fn install_stores_the_sealed_bytes<F: ControlFixture>(f: &mut F) {
    let slot = next_slot(f);
    let sealed = f.commits().seal(own_kind(f)).expect("seal");
    let seq = f.commits().install(&sealed).expect("install");
    assert_eq!(seq, slot);
    assert_eq!(
        f.stored(slot).as_deref(),
        Some(sealed.bytes()),
        "the store holds the sealed bytes, not a re-seal"
    );
    assert_eq!(f.local_tip(), slot, "the installed commit is the tip");
}

/// "Ours" is decided by the bytes, not by memory: bytes sealed by an earlier
/// instance install after a restart.
pub fn install_works_after_a_restart<F: ControlFixture>(f: &mut F) {
    let slot = next_slot(f);
    let sealed = f.commits().seal(own_kind(f)).expect("seal");
    f.reopen();
    let seq = f.commits().install(&sealed).expect("install after restart");
    assert_eq!(seq, slot);
    assert_eq!(f.stored(slot).as_deref(), Some(sealed.bytes()));
    assert_eq!(f.local_tip(), slot);
}

/// `install` refuses every well-formed or malformed commit that is not ours
/// and writes nothing.
pub fn install_refuses_what_is_not_ours<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let slot = next_slot(f);
    for which in Foreign::ALL {
        let bytes = f.foreign(which, slot);
        let err = f
            .commits()
            .install(&SealedControl::new(slot, bytes))
            .expect_err("must be refused");
        assert_eq!(err.kind(), ErrorKind::Refused, "{which:?}");
        assert_eq!(f.stored(slot), None, "{which:?} wrote the store");
        assert_eq!(f.local_tip(), tip, "{which:?} moved the tip");
    }
}

/// A seal whose slot was overtaken is `Invalid` and writes nothing: the
/// commit that took the slot stays.
pub fn install_of_an_overtaken_slot_is_invalid<F: ControlFixture>(f: &mut F) {
    let slot = next_slot(f);
    let first = f.commits().seal(own_kind(f)).expect("first seal");
    let second = f.commits().seal(own_kind(f)).expect("second seal");
    f.commits().install(&second).expect("install second");
    let err = f.commits().install(&first).expect_err("overtaken");
    assert_eq!(err.kind(), ErrorKind::Invalid);
    assert_eq!(f.stored(slot).as_deref(), Some(second.bytes()), "first won");
    assert_eq!(f.local_tip(), slot);
}

/// `adopt` takes a verified control commit of an earlier epoch at the next
/// slot, byte for byte, and then the chain continues on top of it.
pub fn adopt_takes_an_earlier_tenures_control_commit<F: ControlFixture>(f: &mut F) {
    let slot = next_slot(f);
    let bytes = f.foreign(Foreign::LowerEpoch, slot);
    let seq = f.commits().adopt(slot, &bytes).expect("adopt");
    assert_eq!(seq, slot);
    assert_eq!(f.stored(slot).as_deref(), Some(bytes.as_slice()));
    assert_eq!(f.local_tip(), slot);
    let next = f
        .commits()
        .seal(own_kind(f))
        .expect("seal on the adopted tip");
    assert_eq!(next.seq(), CommitSeq(slot.0 + 1));
}

/// `adopt` repeats the checks: it refuses all that `install` refuses except
/// the earlier epoch, and a slot that is not the tip plus 1.
pub fn adopt_refuses_what_is_not_a_verified_control_commit<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let slot = next_slot(f);
    for which in Foreign::ALL.into_iter().filter(|w| !w.adoptable()) {
        let bytes = f.foreign(which, slot);
        let err = f
            .commits()
            .adopt(slot, &bytes)
            .expect_err("must be refused");
        assert_eq!(err.kind(), ErrorKind::Refused, "{which:?}");
        assert_eq!(f.stored(slot), None, "{which:?} wrote the store");
        assert_eq!(f.local_tip(), tip, "{which:?} moved the tip");
    }
    let good = f.foreign(Foreign::LowerEpoch, slot);
    let far = CommitSeq(slot.0 + 1);
    let err = f.commits().adopt(far, &good).expect_err("wrong slot");
    assert_eq!(err.kind(), ErrorKind::Invalid);
    assert_eq!(f.stored(far), None);
    assert_eq!(f.local_tip(), tip);
}
