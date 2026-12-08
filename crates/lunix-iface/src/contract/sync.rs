//! Control-commit contract tests. See the [`ControlCommits`] docs, in
//! particular "Which call, per path", "What `install` accepts" and "What
//! `adopt` accepts".
//!
//! Every test reads the **commit store** through [`ControlFixture::stored`],
//! not the engine's memory, and compares bytes. Together they fail an
//! implementation whose `seal` writes locally, whose `install` re-seals, only
//! checks that the bytes decode or trusts bytes it did not seal, whose
//! `adopt` takes an equal epoch or a commit that names objects, and which
//! lets a cut in between `seal` and `install`.

use lunix_format::{CommitSeq, Epoch};

use crate::error::ErrorKind;
use crate::sync::{ControlCommits, ControlKind, SealedControl};

/// A commit that is **not** this instance's seal, built by the fixture at a
/// given slot. Every variant opens under the volume's keys (is well-formed)
/// except `BadMac` and `WrongSlot`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Foreign {
    /// EPOCH, right slot and parent, epoch above the lease epoch.
    HigherEpoch,
    /// EPOCH, right slot and parent, epoch **equal** to the lease epoch: a
    /// second claimant of the same epoch (the lease object was lost, M6).
    SameEpochRival,
    /// EPOCH, right slot and parent, epoch below the lease epoch and not
    /// below the parent's: a previous tenure's. The one `adopt` takes.
    LowerEpoch,
    /// EPOCH, right slot and parent, epoch below the parent's.
    BelowParentEpoch,
    /// EPOCH, right slot and epoch, wrong `parent_hash`.
    WrongParent,
    /// The body names another `commit_seq` than the slot.
    WrongSlot,
    /// Right structure and fields, but the MAC does not verify.
    BadMac,
    /// FULL, right slot, parent and a lower epoch.
    Full,
    /// TRANSFER, right slot, parent and a lower epoch.
    Transfer,
    /// DELTA, right slot, parent and a lower epoch.
    Delta,
}

impl Foreign {
    /// Every variant.
    pub const ALL: [Foreign; 10] = [
        Self::HigherEpoch,
        Self::SameEpochRival,
        Self::LowerEpoch,
        Self::BelowParentEpoch,
        Self::WrongParent,
        Self::WrongSlot,
        Self::BadMac,
        Self::Full,
        Self::Transfer,
        Self::Delta,
    ];

    /// True for the one variant `adopt` takes.
    pub fn adoptable(self) -> bool {
        matches!(self, Self::LowerEpoch)
    }
}

/// What the suite needs from an implementation under test. The fixture owns a
/// commit store that survives a reopen and a local chain whose tip is
/// `local_tip()`. Its newest commit has epoch `P`, and the lease epoch `L`
/// satisfies `P <= L - 1` (so a lower epoch that is not below the parent
/// exists), and no EPOCH of epoch `L` is in the chain at the start.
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

    /// An EPOCH request at `slot` with `epoch`.
    fn kind_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind;

    /// A CONFIG request at `slot` with `epoch`.
    fn config_at(&self, slot: CommitSeq, epoch: Epoch) -> ControlKind;

    /// Drops the implementation and opens a new one over the same commit
    /// store with the same lease epoch. Nothing the old instance remembered
    /// survives.
    fn reopen(&mut self);

    /// As [`reopen`](Self::reopen), but the lease epoch is one higher (a
    /// restart: every acquire raises the epoch).
    fn reopen_next_tenure(&mut self);

    /// A commit of the given kind, for slot `slot`, relative to the tip now.
    fn foreign(&self, which: Foreign, slot: CommitSeq) -> Vec<u8>;

    /// The coordinator's timer fires: if no hold lives, a FULL is cut at the
    /// next slot and the tip moves (returns true); under a hold nothing
    /// happens (false).
    fn try_cut(&self) -> bool;
}

fn next_slot<F: ControlFixture>(f: &F) -> CommitSeq {
    CommitSeq(f.local_tip().0 + 1)
}

fn own_epoch<F: ControlFixture>(f: &F) -> ControlKind {
    f.kind_at(next_slot(f), f.lease_epoch())
}

fn own_config<F: ControlFixture>(f: &F) -> ControlKind {
    f.config_at(next_slot(f), f.lease_epoch())
}

/// `seal` returns the slot asked for and writes nothing, before or after a
/// restart.
pub fn seal_has_no_local_effect<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let slot = next_slot(f);
    let hold = f.commits().hold().expect("hold");
    let sealed = f.commits().seal(&hold, own_epoch(f)).expect("seal");
    assert_eq!(sealed.seq(), slot, "sealed at the slot asked for");
    assert!(!sealed.bytes().is_empty(), "a sealed commit has bytes");
    assert_eq!(f.stored(slot), None, "seal must not write the commit store");
    assert_eq!(f.local_tip(), tip, "seal must not move the tip");
    drop(hold);
    f.reopen();
    assert_eq!(f.stored(slot), None, "no trace after a restart");
    assert_eq!(f.local_tip(), tip, "the tip after a restart");
}

/// Two seals of one slot are two different byte strings: the EPOCH body carries
/// a fresh claim nonce (FREEZE, signed off 2026-12-07), which is what makes
/// "the occupant is byte-equal" proof of one's own write in every crypto mode
/// (M5 `claim_epoch`).
pub fn two_seals_of_one_slot_differ<F: ControlFixture>(f: &mut F) {
    let hold = f.commits().hold().expect("hold");
    let a = f.commits().seal(&hold, own_epoch(f)).expect("first seal");
    let b = f.commits().seal(&hold, own_epoch(f)).expect("second seal");
    assert_eq!(a.seq(), b.seq());
    assert_ne!(a.bytes(), b.bytes(), "a deterministic EPOCH body");
}

/// `seal` refuses a slot that is not the tip plus 1 and a lease epoch that is
/// not this attach's.
pub fn seal_refuses_a_wrong_slot_or_epoch<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let lease = f.lease_epoch();
    let hold = f.commits().hold().expect("hold");
    for slot in [tip, CommitSeq(tip.0 + 2)] {
        let err = f
            .commits()
            .seal(&hold, f.kind_at(slot, lease))
            .expect_err("wrong slot");
        assert_eq!(err.kind(), ErrorKind::Invalid, "slot {slot}");
    }
    for epoch in [Epoch(lease.0 + 1), Epoch(lease.0 - 1)] {
        let err = f
            .commits()
            .seal(&hold, f.kind_at(next_slot(f), epoch))
            .expect_err("wrong epoch");
        assert_eq!(err.kind(), ErrorKind::Invalid, "epoch {epoch:?}");
    }
    assert_eq!(f.stored(next_slot(f)), None);
}

/// A CONFIG needs an EPOCH of the lease epoch below it.
pub fn seal_config_needs_an_epoch_of_the_lease_below_it<F: ControlFixture>(f: &mut F) {
    let hold = f.commits().hold().expect("hold");
    let err = f
        .commits()
        .seal(&hold, own_config(f))
        .expect_err("CONFIG before this tenure's EPOCH");
    assert_eq!(err.kind(), ErrorKind::Invalid);
    let epoch = f.commits().seal(&hold, own_epoch(f)).expect("seal EPOCH");
    f.commits().install(&hold, &epoch).expect("install EPOCH");
    let config = f.commits().seal(&hold, own_config(f)).expect("seal CONFIG");
    f.commits().install(&hold, &config).expect("install CONFIG");
    assert_eq!(f.stored(config.seq()).as_deref(), Some(config.bytes()));
}

/// `install` stores exactly the sealed bytes, byte for byte, and the tip
/// follows.
pub fn install_stores_the_sealed_bytes<F: ControlFixture>(f: &mut F) {
    let hold = f.commits().hold().expect("hold");
    let lease = f.lease_epoch();
    let (epoch_slot, config_slot) = (next_slot(f), CommitSeq(next_slot(f).0 + 1));
    for kind in [
        f.kind_at(epoch_slot, lease),
        f.config_at(config_slot, lease),
    ] {
        let slot = kind.slot();
        let sealed = f.commits().seal(&hold, kind).expect("seal");
        let seq = f.commits().install(&hold, &sealed).expect("install");
        assert_eq!(seq, slot);
        assert_eq!(
            f.stored(slot).as_deref(),
            Some(sealed.bytes()),
            "the store holds the sealed bytes, not a re-seal"
        );
        assert_eq!(f.local_tip(), slot, "the installed commit is the tip");
    }
}

/// Installing survives a restart: the store and the tip are what they were,
/// and the chain continues. The restart is the next tenure's, as a real one
/// always is (every acquire raises the epoch, and an engine with a backend
/// refuses to open at the epoch of its chain tip, S-4): it has no EPOCH of its
/// own yet, so its first control commit is an EPOCH at the new lease epoch.
pub fn install_survives_a_restart<F: ControlFixture>(f: &mut F) {
    let slot = next_slot(f);
    let hold = f.commits().hold().expect("hold");
    let sealed = f.commits().seal(&hold, own_epoch(f)).expect("seal");
    f.commits().install(&hold, &sealed).expect("install");
    drop(hold);
    f.reopen_next_tenure();
    assert_eq!(f.stored(slot).as_deref(), Some(sealed.bytes()));
    assert_eq!(f.local_tip(), slot);
    let hold = f.commits().hold().expect("hold after restart");
    let next = f
        .commits()
        .seal(&hold, own_epoch(f))
        .expect("the chain continues");
    assert_eq!(next.seq(), CommitSeq(slot.0 + 1), "at the slot above it");
}

/// `install` refuses everything this instance did not seal, well-formed or
/// not, and writes nothing; also a seal of an earlier instance.
pub fn install_refuses_what_is_not_ours<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let slot = next_slot(f);
    let hold = f.commits().hold().expect("hold");
    for which in Foreign::ALL {
        let bytes = f.foreign(which, slot);
        let err = f
            .commits()
            .install(&hold, &SealedControl::new(slot, bytes))
            .expect_err("must be refused");
        assert_eq!(err.kind(), ErrorKind::Refused, "{which:?}");
        assert_eq!(f.stored(slot), None, "{which:?} wrote the store");
        assert_eq!(f.local_tip(), tip, "{which:?} moved the tip");
    }
    let old = f.commits().seal(&hold, own_epoch(f)).expect("seal");
    drop(hold);
    f.reopen();
    let hold = f.commits().hold().expect("hold");
    let err = f
        .commits()
        .install(&hold, &old)
        .expect_err("an earlier instance's seal");
    assert_eq!(
        err.kind(),
        ErrorKind::Refused,
        "install is not for restarts"
    );
    assert_eq!(f.stored(slot), None);
}

/// A seal whose slot was overtaken is `Invalid` and writes nothing: the
/// commit that took the slot stays.
pub fn install_of_an_overtaken_slot_is_invalid<F: ControlFixture>(f: &mut F) {
    let slot = next_slot(f);
    let hold = f.commits().hold().expect("hold");
    let first = f.commits().seal(&hold, own_epoch(f)).expect("first seal");
    let second = f.commits().seal(&hold, own_epoch(f)).expect("second seal");
    f.commits().install(&hold, &second).expect("install second");
    let err = f.commits().install(&hold, &first).expect_err("overtaken");
    assert_eq!(err.kind(), ErrorKind::Invalid);
    assert_eq!(
        f.stored(slot).as_deref(),
        Some(second.bytes()),
        "the second seal took the slot"
    );
    assert_eq!(f.local_tip(), slot);
}

/// A slot that is not the tip plus 1 is `Invalid` whatever the bytes are, for
/// `install` and `adopt`.
pub fn a_wrong_slot_is_invalid_not_refused<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let far = CommitSeq(tip.0 + 2);
    let hold = f.commits().hold().expect("hold");
    for which in [Foreign::BadMac, Foreign::LowerEpoch] {
        let bytes = f.foreign(which, far);
        let err = f
            .commits()
            .install(&hold, &SealedControl::new(far, bytes.clone()))
            .expect_err("install at a wrong slot");
        assert_eq!(err.kind(), ErrorKind::Invalid, "install {which:?}");
        let err = f
            .commits()
            .adopt(&hold, far, &bytes)
            .expect_err("adopt at a wrong slot");
        assert_eq!(err.kind(), ErrorKind::Invalid, "adopt {which:?}");
    }
    assert_eq!(f.stored(far), None);
    assert_eq!(f.local_tip(), tip);
}

/// A restart is a new tenure with a higher epoch: the predecessor's EPOCH is
/// adopted (never installed), the new tenure then seals its own EPOCH, and
/// only then its CONFIG.
pub fn a_restart_adopts_the_predecessors_epoch_then_claims_its_own<F: ControlFixture>(f: &mut F) {
    let slot = next_slot(f);
    let hold = f.commits().hold().expect("hold");
    let old = f.commits().seal(&hold, own_epoch(f)).expect("seal");
    drop(hold);
    f.reopen_next_tenure();
    let hold = f.commits().hold().expect("hold");
    let err = f
        .commits()
        .install(&hold, &old)
        .expect_err("install is not for restarts");
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert_eq!(f.stored(slot), None);
    let seq = f.commits().adopt(&hold, slot, old.bytes()).expect("adopt");
    assert_eq!(seq, slot);
    assert_eq!(
        f.stored(slot).as_deref(),
        Some(old.bytes()),
        "byte for byte"
    );
    let err = f
        .commits()
        .seal(&hold, own_config(f))
        .expect_err("no EPOCH of this tenure yet");
    assert_eq!(err.kind(), ErrorKind::Invalid);
    let own = f
        .commits()
        .seal(&hold, own_epoch(f))
        .expect("own EPOCH at the next slot");
    assert_eq!(own.seq(), CommitSeq(slot.0 + 1));
    f.commits().install(&hold, &own).expect("install own EPOCH");
    let config = f
        .commits()
        .seal(&hold, own_config(f))
        .expect("CONFIG after it");
    assert_eq!(config.seq(), CommitSeq(slot.0 + 2));
}

/// `adopt` takes control commits of earlier tenures, several in a row, byte
/// for byte.
pub fn adopt_takes_earlier_tenures_control_commits<F: ControlFixture>(f: &mut F) {
    let hold = f.commits().hold().expect("hold");
    for _ in 0..2 {
        let slot = next_slot(f);
        let bytes = f.foreign(Foreign::LowerEpoch, slot);
        let seq = f.commits().adopt(&hold, slot, &bytes).expect("adopt");
        assert_eq!(seq, slot);
        assert_eq!(f.stored(slot).as_deref(), Some(bytes.as_slice()));
        assert_eq!(f.local_tip(), slot);
    }
}

/// `adopt` refuses an equal or higher epoch, one below the parent's, a
/// commit that names objects, a wrong parent and bytes that do not open; it
/// writes nothing.
pub fn adopt_refuses_what_is_not_a_lower_tenures_control_commit<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let slot = next_slot(f);
    let hold = f.commits().hold().expect("hold");
    for which in Foreign::ALL.into_iter().filter(|w| !w.adoptable()) {
        let bytes = f.foreign(which, slot);
        let err = f
            .commits()
            .adopt(&hold, slot, &bytes)
            .expect_err("must be refused");
        assert_eq!(err.kind(), ErrorKind::Refused, "{which:?}");
        assert_eq!(f.stored(slot), None, "{which:?} wrote the store");
        assert_eq!(f.local_tip(), tip, "{which:?} moved the tip");
    }
}

/// While a hold lives no cut takes the slot between `seal` and `install`; a
/// second hold is `Busy`; cuts resume when the hold is dropped.
pub fn a_hold_keeps_cuts_out<F: ControlFixture>(f: &mut F) {
    let tip = f.local_tip();
    let slot = next_slot(f);
    let hold = f.commits().hold().expect("hold");
    let err = f.commits().hold().expect_err("a second hold");
    assert_eq!(err.kind(), ErrorKind::Busy);
    let sealed = f.commits().seal(&hold, own_epoch(f)).expect("seal");
    assert!(!f.try_cut(), "no cut between seal and the PUT");
    assert_eq!(f.local_tip(), tip);
    assert!(!f.try_cut(), "no cut before install");
    f.commits()
        .install(&hold, &sealed)
        .expect("install still has its slot");
    assert_eq!(f.stored(slot).as_deref(), Some(sealed.bytes()));
    drop(hold);
    assert!(f.try_cut(), "cuts resume once the hold is dropped");
    assert_eq!(f.local_tip(), CommitSeq(slot.0 + 1));
}
