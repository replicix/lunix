//! The invariants I1-I11, the depth property I7d, the liveness-flavoured L1-L3
//! and the coverage properties of plan 02, M2.
//!
//! Every `always` property is a pure function of one state. The ghosts in
//! [`Ghost`](crate::state::Ghost) carry the history a property needs.

use stateright::Property;

use crate::model::LunixModel;
use crate::state::{newest_full, slot, Kind, Owner, Phase, State};

/// A slot is written at most once.
pub const I1: &str = "I1_single_commit_per_slot";
/// Epochs never decrease along the slots; an EPOCH comes first in each epoch.
pub const I2: &str = "I2_epoch_monotone";
/// Every object the newest FULL names exists.
pub const I3: &str = "I3_commit_names_exist";
/// No FULL of epoch `e` after an EPOCH of a higher epoch.
pub const I4: &str = "I4_no_zombie_commit";
/// No two owners with overlapping validity (configuration 1 only).
pub const I5: &str = "I5_no_overlapping_validity";
/// The newest published FULL is some owner's local cut; cuts rise.
pub const I6: &str = "I6_prefix_image";
/// No object doomed by an earlier epoch is named by a later chain.
pub const I7: &str = "I7_delete_fence";
/// No DELETE is sent outside the depth rule (the time fence, depth only).
pub const I7D: &str = "I7d_delete_depth";
/// The collector never deletes what an unpublished commit names.
pub const I8: &str = "I8_no_named_unpublished_loss";
/// The rollback floor never exceeds what the owner verified on the bucket.
pub const I9: &str = "I9_floor";
/// What a live owner's chain names exists locally or in the bucket.
pub const I10: &str = "I10_named_object_exists";
/// After a reconcile the local chain and the bucket's are prefix-related.
pub const I11: &str = "I11_reconciled_prefix";
/// No pre-EPOCH use: from the acquire to the own EPOCH only reconcile, new
/// uploads, backlog publication and the EPOCH PUT; nothing destructive.
pub const I12: &str = "I12_no_pre_epoch_use";
/// Coverage: a claimant whose pre-reconcile chain names an object that is
/// neither local nor in the bucket (the I10 stale-claimant state).
pub const C_STALE: &str = "C_stale_claimant_chain";
/// An attach after another tenure is reachable.
pub const L1: &str = "L1_attach_possible";
/// A live owner publishes its newest local FULL.
pub const L2: &str = "L2_publish_possible";
/// An honest owner's backlog is never set aside when no other owner wrote.
pub const L3: &str = "L3_backlog_recovers";
/// A backlog is published under the new lease and the owner goes live
/// (non-vacuity of L3).
pub const L3R: &str = "L3r_backlog_published";

/// Names of the coverage properties (registered with `Params::track`).
pub const COVERAGE: [&str; 16] = [
    "C_reconcile_a",
    "C_reconcile_b",
    "C_reconcile_c",
    "C_reconcile_d",
    "C_reconcile_e",
    "C_took_released",
    "C_took_expired",
    "C_took_stolen",
    "C_delete_sent",
    "C_delete_landed",
    "C_commit_deleted",
    "C_evicted",
    "C_fenced",
    "C_late_landing_after_higher_epoch",
    "C_crash_pinf_landed_after_restart",
    "C_three_owners_confirmed_epochs",
];

/// The coverage properties a configuration can reach: a steal and three
/// owners with confirmed EPOCHs need the steal configuration.
pub fn coverage_names(owners: u8, advisory: bool) -> Vec<&'static str> {
    COVERAGE
        .iter()
        .copied()
        .filter(|n| match *n {
            "C_took_stolen" => advisory,
            // Taking a lease by expiry needs a tick past the deadline plus the
            // allowance; the steal configuration's tick bound is too small.
            "C_took_expired" => !advisory,
            "C_three_owners_confirmed_epochs" => owners >= 3,
            _ => true,
        })
        .collect()
}

/// All properties; the coverage ones only when `track` is set.
pub fn all(track: bool) -> Vec<Property<LunixModel>> {
    let mut v = vec![
        Property::always(I1, |_: &LunixModel, s: &State| i1(s)),
        Property::always(I2, |_: &LunixModel, s: &State| i2(s)),
        Property::always(I3, |_: &LunixModel, s: &State| i3(s)),
        Property::always(I4, |_: &LunixModel, s: &State| i4(s)),
        Property::always(I5, i5),
        Property::always(I6, |_: &LunixModel, s: &State| i6(s)),
        Property::always(I7, |_: &LunixModel, s: &State| i7(s)),
        Property::always(I7D, |_: &LunixModel, s: &State| !s.ghost.late_del),
        Property::always(I8, |_: &LunixModel, s: &State| i8(s)),
        Property::always(I9, |_: &LunixModel, s: &State| i9(s)),
        Property::always(I10, |_: &LunixModel, s: &State| i10(s)),
        Property::always(I11, |_: &LunixModel, s: &State| !s.ghost.rec_viol),
        Property::always(L3, |_: &LunixModel, s: &State| !s.ghost.honest_loss),
        Property::always(I12, |_: &LunixModel, s: &State| !s.ghost.i12_viol),
        Property::sometimes(C_STALE, |_: &LunixModel, s: &State| {
            s.owners.iter().any(|w| {
                w.phase == Phase::Claiming
                    && !w.reconciled
                    && LunixModel::roots_of(w, false) & !(w.local | s.bucket.objs) != 0
            })
        }),
        Property::sometimes(L1, |_: &LunixModel, s: &State| l1(s)),
        Property::sometimes(L2, |_: &LunixModel, s: &State| l2(s)),
        Property::sometimes(L3R, |_: &LunixModel, s: &State| l3r(s)),
    ];
    if track {
        v.extend(coverage());
    }
    v
}

fn coverage() -> Vec<Property<LunixModel>> {
    use crate::state::{
        CASE_A, CASE_B, CASE_C, CASE_D, CASE_E, TOOK_EXPIRED, TOOK_RELEASED, TOOK_STOLEN,
    };
    vec![
        Property::sometimes(COVERAGE[0], |_: &LunixModel, s: &State| {
            s.ghost.cases & CASE_A != 0
        }),
        Property::sometimes(COVERAGE[1], |_: &LunixModel, s: &State| {
            s.ghost.cases & CASE_B != 0
        }),
        Property::sometimes(COVERAGE[2], |_: &LunixModel, s: &State| {
            s.ghost.cases & CASE_C != 0
        }),
        Property::sometimes(COVERAGE[3], |_: &LunixModel, s: &State| {
            s.ghost.cases & CASE_D != 0
        }),
        Property::sometimes(COVERAGE[4], |_: &LunixModel, s: &State| {
            s.ghost.cases & CASE_E != 0
        }),
        Property::sometimes(COVERAGE[5], |_: &LunixModel, s: &State| {
            s.ghost.cases & TOOK_RELEASED != 0
        }),
        Property::sometimes(COVERAGE[6], |_: &LunixModel, s: &State| {
            s.ghost.cases & TOOK_EXPIRED != 0
        }),
        Property::sometimes(COVERAGE[7], |_: &LunixModel, s: &State| {
            s.ghost.cases & TOOK_STOLEN != 0
        }),
        Property::sometimes(COVERAGE[8], |_: &LunixModel, s: &State| {
            s.owners.iter().any(|w| w.ginf.is_some())
        }),
        Property::sometimes(COVERAGE[9], |_: &LunixModel, s: &State| s.ghost.del_landed),
        Property::sometimes(COVERAGE[10], |_: &LunixModel, s: &State| s.bucket.cdel != 0),
        Property::sometimes(COVERAGE[11], |_: &LunixModel, s: &State| {
            s.owners.iter().any(|w| w.phase == Phase::Live && w.ev != 0)
        }),
        Property::sometimes(COVERAGE[12], |_: &LunixModel, s: &State| {
            s.owners.iter().any(|w| w.phase == Phase::Fenced)
        }),
        Property::sometimes(COVERAGE[13], |_: &LunixModel, s: &State| {
            s.ghost.cov2 & crate::state::COV_LATE_LANDING != 0
        }),
        Property::sometimes(COVERAGE[14], |_: &LunixModel, s: &State| {
            s.ghost.cov2 & crate::state::COV_CRASH_PINF_LANDED != 0
        }),
        Property::sometimes(COVERAGE[15], |_: &LunixModel, s: &State| {
            s.ghost.epoch_owners.count_ones() >= 3
        }),
    ]
}

fn i1(s: &State) -> bool {
    !s.ghost.i1_viol
}

fn i2(s: &State) -> bool {
    let mut last = 0;
    let mut has_epoch: u8 = 0;
    for c in s.bucket.commits.iter().flatten() {
        if c.epoch < last {
            return false;
        }
        last = c.epoch;
        match c.kind {
            Kind::Epoch => has_epoch |= 1u8 << c.epoch,
            Kind::Full => {
                if has_epoch & (1u8 << c.epoch) == 0 {
                    return false;
                }
            }
        }
    }
    true
}

fn i3(s: &State) -> bool {
    newest_full(&s.bucket.commits, crate::state::MAXS_U8)
        .is_none_or(|(_, c)| c.names & !s.bucket.objs == 0)
}

fn i4(s: &State) -> bool {
    let mut top_epoch = 0;
    for c in s.bucket.commits.iter().flatten() {
        match c.kind {
            Kind::Epoch => top_epoch = top_epoch.max(c.epoch),
            Kind::Full => {
                if c.epoch < top_epoch {
                    return false;
                }
            }
        }
    }
    true
}

fn i5(m: &LunixModel, s: &State) -> bool {
    if m.p.advisory {
        return true;
    }
    let valid =
        |w: &Owner| matches!(w.phase, Phase::Claiming | Phase::Live | Phase::Fencing) && s.t < w.vu;
    let n = usize::from(m.p.owners);
    let mut count = 0;
    for w in s.owners.iter().take(n) {
        if valid(w) {
            count += 1;
        }
    }
    count <= 1
}

fn i6(s: &State) -> bool {
    let mut cut = 0;
    for c in s.bucket.commits.iter().flatten() {
        if c.kind == Kind::Full {
            if c.cut < cut {
                return false;
            }
            cut = c.cut;
        }
    }
    match newest_full(&s.bucket.commits, crate::state::MAXS_U8) {
        None => true,
        Some((_, f)) => s
            .owners
            .iter()
            .any(|w| w.lchain.iter().flatten().any(|c| *c == f)),
    }
}

/// I7 on the DELETEs in flight: none targets a segment the newest FULL on
/// the bucket names, nor one a FULL of a later epoch than the sender's tenure
/// names (an earlier-epoch zombie DELETE released at any later time must
/// remove nothing a later chain names). A DELETE that has landed shows as I3.
fn i7(s: &State) -> bool {
    let newest = newest_full(&s.bucket.commits, crate::state::MAXS_U8).map_or(0, |(_, f)| f.names);
    s.owners.iter().all(|d| match d.ginf {
        None => true,
        Some(x) => {
            let b = crate::state::bit(x);
            newest & b == 0
                && s.owners.iter().all(|o| {
                    o.lchain
                        .iter()
                        .flatten()
                        .all(|c| c.kind != Kind::Full || c.epoch <= d.ginf_ep || c.names & b == 0)
                })
        }
    })
}

fn i8(s: &State) -> bool {
    !s.ghost.i8_viol
}

fn i9(s: &State) -> bool {
    s.owners
        .iter()
        .all(|w| w.floor <= w.pubtip && w.floor <= s.agree_len(w))
}

fn i10(s: &State) -> bool {
    s.owners.iter().all(|w| {
        // Lead decision 2026-12-06: a live owner has its own EPOCH
        // confirmed; until then its window is revalidated by the
        // create-only EPOCH slot (I12 checks nothing destructive runs).
        let live = matches!(w.phase, Phase::Live | Phase::Fencing);
        let superseded = s.bucket.commits.iter().flatten().any(|c| c.epoch > w.epoch);
        !live || superseded || LunixModel::roots_of(w, false) & !(w.local | s.bucket.objs) == 0
    })
}

fn l1(s: &State) -> bool {
    s.owners
        .iter()
        .any(|w| w.phase == Phase::Live && w.epoch >= 2)
}

fn l2(s: &State) -> bool {
    s.owners.iter().any(|w| {
        w.phase == Phase::Live
            && w.ltip > 0
            && w.pubtip == w.ltip
            && slot(&w.lchain, w.ltip - 1).is_some_and(|c| {
                c.kind == Kind::Full
                    && s.bucket
                        .commits
                        .get(usize::from(w.ltip - 1))
                        .copied()
                        .flatten()
                        == Some(c)
            })
    })
}

fn l3r(s: &State) -> bool {
    s.ghost.backlog_pub
        && s.owners
            .iter()
            .any(|w| w.phase == Phase::Live && w.pubtip == w.ltip)
}
