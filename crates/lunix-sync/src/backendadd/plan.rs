//! `open_plan`: what an open does with the intent it finds. Pure over durable
//! facts (the intent and a summary of the local chain), so every row of the
//! resume table is a unit test and nothing here reads a clock or a bucket.
//!
//! The classes are read from the local chain, never from the intent alone
//! (the intent can be older than the PUT it announced, never newer):
//!
//! * **A**: no local commit has epoch > 0. The bucket may hold an EPOCH of the
//!   dead tenure at the slot after the tip (a PUT that landed, nothing local).
//! * **B**: the local tip is an EPOCH of an earlier tenure (own, or adopted
//!   from the bucket) and no local CONFIG names the backend.
//! * **C**: a local CONFIG names the backend. The normal attach path takes
//!   over; the add only finishes.
//!
//! The function is total: a record and a chain that cannot both be true are
//! [`IntentError::Inconsistent`], never a guess.

use lunix_format::commit::{Commit, CommitKind};
use lunix_format::local::RollbackFloor;
use lunix_format::CommitSeq;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;

use super::intent::{Intent, IntentError, Mark, Phase};

/// The newest local commit that is an EPOCH, a CONFIG or has epoch > 0.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Marker {
    /// Its `commit_seq`.
    pub seq: CommitSeq,
    /// Its kind.
    pub kind: CommitKind,
    /// Its epoch.
    pub epoch: u64,
}

/// What the retained local chain says, read once.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ChainFacts {
    /// The tip.
    pub tip_seq: CommitSeq,
    /// BLAKE3 of the tip's stored bytes.
    pub tip_hash: [u8; 32],
    /// The tip's kind.
    pub tip_kind: CommitKind,
    /// The tip's epoch (epochs never decrease, so it is the chain's maximum).
    pub tip_epoch: u64,
    /// The newest commit that is an EPOCH, a CONFIG or has epoch > 0; `None`
    /// for a chain of epoch-0 FULL and DELTA commits (a local-only volume).
    pub marker: Option<Marker>,
    /// The backend ids of the newest CONFIG (`None` when there is none).
    pub newest_config: Option<Vec<String>>,
    /// The recorded rollback floor's `max_commit_seq`, if any.
    pub floor: Option<CommitSeq>,
}

impl ChainFacts {
    /// Reads every retained commit, newest first, authenticating each through
    /// `codec`. `None` for a store with no commit.
    ///
    /// # Errors
    /// `Chain` for a store or authentication failure (fail closed: a chain that
    /// cannot be read is not a chain that has no EPOCH).
    pub fn scan(
        commits: &dyn CommitStore,
        codec: &dyn CommitCodec,
        floor: Option<RollbackFloor>,
    ) -> Result<Option<Self>, IntentError> {
        let mut seqs: Vec<CommitSeq> = commits
            .list()
            .map_err(IntentError::Chain)?
            .into_iter()
            .map(|c| c.seq)
            .collect();
        seqs.sort_unstable();
        let Some(&tip_seq) = seqs.last() else {
            return Ok(None);
        };
        let mut facts = Self {
            tip_seq,
            tip_hash: [0; 32],
            tip_kind: CommitKind::Full,
            tip_epoch: 0,
            marker: None,
            newest_config: None,
            floor: floor.map(|f| f.max_commit_seq),
        };
        for &seq in seqs.iter().rev() {
            let bytes = commits.get(seq).map_err(IntentError::Chain)?;
            let commit = codec.open_commit(seq, &bytes).map_err(IntentError::Chain)?;
            let common = *commit.common();
            if seq == tip_seq {
                facts.tip_hash = codec.object_hash(&bytes);
                facts.tip_kind = common.kind;
                facts.tip_epoch = common.epoch.0;
            }
            let marked =
                matches!(common.kind, CommitKind::Epoch | CommitKind::Config) || common.epoch.0 > 0;
            if marked && facts.marker.is_none() {
                facts.marker = Some(Marker {
                    seq,
                    kind: common.kind,
                    epoch: common.epoch.0,
                });
            }
            if facts.newest_config.is_none() {
                if let Commit::Config(c) = &commit {
                    facts.newest_config = Some(c.backends.iter().map(|b| b.id.clone()).collect());
                }
            }
        }
        Ok(Some(facts))
    }

    fn names(&self, backend_id: &str) -> bool {
        self.newest_config
            .as_ref()
            .is_some_and(|ids| ids.iter().any(|i| i == backend_id))
    }
}

/// Which held class the open is in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HeldClass {
    /// No local commit has epoch > 0.
    A,
    /// The local tip is an EPOCH of an earlier tenure.
    B,
}

/// What an open does.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum OpenPlan {
    /// No add in progress.
    NoAdd,
    /// Writes and cuts go on; the copy restarts. `window_lo` is where the
    /// pins start (`u64::MAX`: none yet).
    Unheld {
        /// The lowest commit the pins keep.
        window_lo: u64,
    },
    /// The open starts held: nothing may cut before the slot after the tip is
    /// read from the bucket.
    Held {
        /// A or B.
        class: HeldClass,
        /// The barrier's mark.
        mark: Mark,
        /// The lease epoch of the dead tenure.
        lease_epoch: u64,
    },
    /// Class C: a local CONFIG names the backend; only the end is left.
    Finish,
}

impl OpenPlan {
    /// True when the engine must open with `start_held` (and take its initial
    /// hold): exactly the held classes.
    pub fn start_held(&self) -> bool {
        matches!(self, Self::Held { .. })
    }
}

/// The plan for an open with `intent` (if any) over the local chain `facts`.
///
/// # Errors
/// `OtherVolume`, `FloorAboveTip`, `Inconsistent`: every one stops the open.
pub fn open_plan(
    volume_hash: &[u8; 32],
    intent: Option<&Intent>,
    facts: &ChainFacts,
) -> Result<OpenPlan, IntentError> {
    let Some(i) = intent else {
        return Ok(OpenPlan::NoAdd);
    };
    if i.volume_hash() != volume_hash {
        return Err(IntentError::OtherVolume);
    }
    if let Some(floor) = facts.floor {
        if floor > facts.tip_seq {
            return Err(IntentError::FloorAboveTip {
                floor: floor.0,
                tip: facts.tip_seq.0,
            });
        }
    }
    let bad = |why| Err(IntentError::Inconsistent { why });
    let configured = facts.names(i.backend_id());
    let pre_flip = |window_lo| {
        if facts.marker.is_some() {
            return bad("an EPOCH, a CONFIG or a commit of epoch > 0 is local before the flip");
        }
        Ok(OpenPlan::Unheld { window_lo })
    };
    match i.phase() {
        Phase::Begun | Phase::Aborted => pre_flip(u64::MAX),
        Phase::Copying { window_lo } => pre_flip(window_lo),
        Phase::Barrier(m) => pre_flip(m.window_lo),
        Phase::Finishing { .. } => {
            if configured {
                Ok(OpenPlan::Finish)
            } else {
                bad("Finishing, and no local CONFIG names the backend")
            }
        }
        Phase::EpochPut { mark, lease_epoch }
        | Phase::ConfigPut {
            mark, lease_epoch, ..
        } => {
            if configured {
                return Ok(OpenPlan::Finish);
            }
            let is_config_put = matches!(i.phase(), Phase::ConfigPut { .. });
            if facts.tip_epoch == 0 {
                // Class A: the tip is exactly what the barrier fixed.
                if is_config_put {
                    return bad("ConfigPut, and no local commit has epoch > 0");
                }
                if facts.marker.is_some()
                    || facts.tip_seq.0 != mark.tip_n
                    || facts.tip_hash != mark.tip_hash
                {
                    return bad("EpochPut, and the local tip is not the one the barrier fixed");
                }
                return Ok(OpenPlan::Held {
                    class: HeldClass::A,
                    mark,
                    lease_epoch,
                });
            }
            // Class B: the tip is an EPOCH at or above the announced slot.
            // The tip is an EPOCH of the dead tenure, or a CONFIG a restart's
            // claim adopted from the bucket (it names no backend of ours: one
            // that does is class C above).
            let tip_marker_is_tip = facts.marker.is_some_and(|m| m.seq == facts.tip_seq);
            if !matches!(facts.tip_kind, CommitKind::Epoch | CommitKind::Config)
                || !tip_marker_is_tip
                || facts.tip_seq.0 < mark.epoch_slot
                || facts.tip_epoch > lease_epoch
            {
                return bad("the local tip is not an EPOCH of the announced tenure");
            }
            Ok(OpenPlan::Held {
                class: HeldClass::B,
                mark,
                lease_epoch,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VH: [u8; 32] = [7; 32];
    const ID: &str = "s3-main";

    fn intent() -> Intent {
        Intent::begun(ID, "s3://bucket/pre", false, VH).expect("intent")
    }

    fn mark() -> Mark {
        Mark::new(2, 9, [5; 32]).expect("mark")
    }

    fn local_only() -> ChainFacts {
        ChainFacts {
            tip_seq: CommitSeq(9),
            tip_hash: [5; 32],
            tip_kind: CommitKind::Full,
            tip_epoch: 0,
            marker: None,
            newest_config: None,
            floor: Some(CommitSeq(9)),
        }
    }

    fn own_epoch(seq: u64, epoch: u64) -> ChainFacts {
        ChainFacts {
            tip_seq: CommitSeq(seq),
            tip_hash: [6; 32],
            tip_kind: CommitKind::Epoch,
            tip_epoch: epoch,
            marker: Some(Marker {
                seq: CommitSeq(seq),
                kind: CommitKind::Epoch,
                epoch,
            }),
            newest_config: None,
            floor: Some(CommitSeq(9)),
        }
    }

    fn configured(seq: u64) -> ChainFacts {
        ChainFacts {
            tip_seq: CommitSeq(seq),
            tip_hash: [8; 32],
            tip_kind: CommitKind::Config,
            tip_epoch: 2,
            marker: Some(Marker {
                seq: CommitSeq(seq),
                kind: CommitKind::Config,
                epoch: 2,
            }),
            newest_config: Some(vec![ID.to_owned()]),
            floor: Some(CommitSeq(9)),
        }
    }

    fn phase(p: Phase) -> Intent {
        intent().with_phase(p).expect("phase")
    }

    fn plan(i: &Intent, f: &ChainFacts) -> Result<OpenPlan, IntentError> {
        open_plan(&VH, Some(i), f)
    }

    fn epoch_put() -> Phase {
        Phase::EpochPut {
            mark: mark(),
            lease_epoch: 1,
        }
    }

    fn config_put() -> Phase {
        Phase::ConfigPut {
            mark: mark(),
            lease_epoch: 1,
            config_slot: 12,
        }
    }

    #[test]
    fn no_intent_is_no_add_and_another_volumes_intent_is_refused() {
        assert_eq!(
            open_plan(&VH, None, &local_only()).expect("plan"),
            OpenPlan::NoAdd
        );
        assert!(matches!(
            open_plan(&[1; 32], Some(&intent()), &local_only()),
            Err(IntentError::OtherVolume)
        ));
    }

    #[test]
    fn before_the_flip_the_open_is_not_held_and_the_pins_follow_the_phase() {
        let f = local_only();
        let rows = [
            (Phase::Begun, u64::MAX),
            (Phase::Copying { window_lo: 4 }, 4),
            (Phase::Barrier(mark()), 2),
            (Phase::Aborted, u64::MAX),
        ];
        for (p, lo) in rows {
            let got = plan(&phase(p), &f).expect("plan");
            assert_eq!(got, OpenPlan::Unheld { window_lo: lo }, "{p:?}");
            assert!(!got.start_held());
        }
    }

    #[test]
    fn the_open_is_held_exactly_in_the_two_held_phases() {
        let a = plan(&phase(epoch_put()), &local_only()).expect("class A");
        let b_epoch = own_epoch(10, 1);
        let b = plan(&phase(config_put()), &b_epoch).expect("class B");
        let held = [&a, &b];
        assert!(held.iter().all(|p| p.start_held()));
        assert_eq!(
            a,
            OpenPlan::Held {
                class: HeldClass::A,
                mark: mark(),
                lease_epoch: 1
            }
        );
        assert!(matches!(
            b,
            OpenPlan::Held {
                class: HeldClass::B,
                ..
            }
        ));
        let every_other = [
            plan(&phase(Phase::Begun), &local_only()),
            plan(&phase(Phase::Copying { window_lo: 1 }), &local_only()),
            plan(&phase(Phase::Barrier(mark())), &local_only()),
            plan(&phase(Phase::Aborted), &local_only()),
            plan(
                &phase(Phase::Finishing {
                    mark: mark(),
                    lease_epoch: 1,
                    config_slot: 12,
                }),
                &configured(12),
            ),
            plan(&phase(epoch_put()), &configured(12)),
        ];
        assert_eq!(every_other.len(), 6, "the rows exist before the property");
        for p in every_other {
            assert!(!p.expect("plan").start_held());
        }
    }

    #[test]
    fn a_class_b_tip_below_the_announced_slot_or_of_a_later_tenure_is_inconsistent() {
        let i = phase(epoch_put());
        // The EPOCH sits at the barrier's own tip: it cannot be at or above n + 1.
        assert!(matches!(
            plan(&i, &own_epoch(9, 1)),
            Err(IntentError::Inconsistent { .. })
        ));
        // An epoch above the tenure the intent announced.
        assert!(matches!(
            plan(&i, &own_epoch(10, 5)),
            Err(IntentError::Inconsistent { .. })
        ));
        // A FULL of epoch > 0 on top is not our EPOCH.
        let mut full = own_epoch(11, 1);
        full.tip_kind = CommitKind::Full;
        assert!(matches!(
            plan(&i, &full),
            Err(IntentError::Inconsistent { .. })
        ));
    }

    /// A restart's claim adopted a CONFIG of the dead tenure and died before
    /// its own EPOCH: the tip is that CONFIG (it names no backend of ours), and
    /// the open is class B, held, not inconsistent.
    #[test]
    fn a_class_b_tip_that_is_an_adopted_config_is_held() {
        let mut adopted = own_epoch(11, 1);
        adopted.tip_kind = CommitKind::Config;
        adopted.marker = Some(Marker {
            seq: CommitSeq(11),
            kind: CommitKind::Config,
            epoch: 1,
        });
        adopted.newest_config = Some(vec!["other".to_owned()]);
        for p in [epoch_put(), config_put()] {
            assert!(matches!(
                plan(&phase(p), &adopted).expect("plan"),
                OpenPlan::Held {
                    class: HeldClass::B,
                    ..
                }
            ));
        }
        // Not our CONFIG when it is below the announced slot, or of a later
        // tenure than the intent names.
        let mut low = adopted.clone();
        low.tip_seq = CommitSeq(9);
        assert!(matches!(
            plan(&phase(epoch_put()), &low),
            Err(IntentError::Inconsistent { .. })
        ));
        let mut later = adopted;
        later.tip_epoch = 5;
        assert!(matches!(
            plan(&phase(epoch_put()), &later),
            Err(IntentError::Inconsistent { .. })
        ));
    }

    #[test]
    fn epoch_put_with_a_tip_other_than_the_barriers_is_inconsistent() {
        let i = phase(epoch_put());
        let mut moved = local_only();
        moved.tip_seq = CommitSeq(10);
        assert!(matches!(
            plan(&i, &moved),
            Err(IntentError::Inconsistent { .. })
        ));
        let mut other = local_only();
        other.tip_hash = [0xee; 32];
        assert!(matches!(
            plan(&i, &other),
            Err(IntentError::Inconsistent { .. })
        ));
        // ConfigPut needs the own EPOCH locally.
        assert!(matches!(
            plan(&phase(config_put()), &local_only()),
            Err(IntentError::Inconsistent { .. })
        ));
    }

    #[test]
    fn a_local_epoch_or_config_under_a_pre_flip_intent_is_inconsistent() {
        for p in [
            Phase::Begun,
            Phase::Copying { window_lo: 3 },
            Phase::Barrier(mark()),
            Phase::Aborted,
        ] {
            for f in [own_epoch(10, 1), configured(11)] {
                assert!(
                    matches!(plan(&phase(p), &f), Err(IntentError::Inconsistent { .. })),
                    "{p:?} over {:?}",
                    f.tip_kind
                );
            }
        }
        // An epoch > 0 FULL (no EPOCH, no CONFIG) counts too.
        let mut full = local_only();
        full.tip_epoch = 3;
        full.marker = Some(Marker {
            seq: CommitSeq(9),
            kind: CommitKind::Full,
            epoch: 3,
        });
        assert!(matches!(
            plan(&phase(Phase::Copying { window_lo: 3 }), &full),
            Err(IntentError::Inconsistent { .. })
        ));
    }

    #[test]
    fn a_local_config_naming_the_backend_is_class_c_from_every_held_phase() {
        let f = configured(12);
        for p in [
            epoch_put(),
            config_put(),
            Phase::Finishing {
                mark: mark(),
                lease_epoch: 1,
                config_slot: 12,
            },
        ] {
            assert_eq!(
                plan(&phase(p), &f).expect("plan"),
                OpenPlan::Finish,
                "{p:?}"
            );
        }
        // Finishing without that CONFIG, or with a CONFIG of another backend.
        let fin = phase(Phase::Finishing {
            mark: mark(),
            lease_epoch: 1,
            config_slot: 12,
        });
        let mut other = configured(12);
        other.newest_config = Some(vec!["other".to_owned()]);
        for f in [local_only(), other] {
            assert!(matches!(
                plan(&fin, &f),
                Err(IntentError::Inconsistent { .. })
            ));
        }
    }

    #[test]
    fn a_floor_above_the_tip_fails_closed() {
        let mut f = local_only();
        f.floor = Some(CommitSeq(10));
        for p in [Phase::Begun, epoch_put()] {
            assert!(matches!(
                plan(&phase(p), &f),
                Err(IntentError::FloorAboveTip { floor: 10, tip: 9 })
            ));
        }
        // No intent: nothing to decide, no error either.
        assert_eq!(open_plan(&VH, None, &f).expect("plan"), OpenPlan::NoAdd);
    }
}
