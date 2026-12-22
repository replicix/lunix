//! Step 8: `--repair` and its explicit companions.
//!
//! Only safe things happen without a dedicated flag: `*.tmp` and `*.open`
//! files go, the index is rebuilt when it is damaged, a damaged checkpoint is
//! rewritten. Orphans go only with `--delete-orphans`; the tip is dropped only
//! with `--truncate-tip`; the rollback floor is reset only with
//! `--reset-floor`. Every action is reported, and a refused one changes
//! nothing.

use lunix_format::commit::Commit;
use lunix_format::local::{CheckpointSlot, RollbackFloor};
use lunix_iface::store::{
    CheckpointStore, CommitStore, FloorReset, PackStore, PinSource, SegmentStore, VolumeDir,
};

use crate::code;
use crate::facts::{Facts, Retained, Tip};
use crate::gc::{self, GcContext};
use crate::indexcheck;
use crate::journal;
use crate::mapwalk;
use crate::report::{Finding, RepairAction, Severity, Sink};
use crate::resolve;
use crate::session::Session;
use crate::Options;

fn refuse(sink: &mut Sink, what: &str, why: impl Into<String>) {
    sink.push(Finding::new(
        code::REPAIR_REFUSED,
        what.to_owned(),
        why.into(),
    ));
}

/// Runs the checks again; later repairs must use the state after the earlier ones.
pub(crate) type Recheck<'a> = &'a dyn Fn(&mut Sink) -> Facts;

fn refresh(recheck: Recheck<'_>, facts: &mut Facts, found: &mut Sink) {
    let mut sink = Sink::default();
    *facts = recheck(&mut sink);
    *found = sink;
}

pub(crate) fn run(
    s: &Session,
    opts: &Options,
    facts: &mut Facts,
    found: &mut Sink,
    refusals: &mut Sink,
    actions: &mut Vec<RepairAction>,
    recheck: Recheck<'_>,
) {
    if opts.truncate_tip {
        if !opts.repair {
            refuse(refusals, "--truncate-tip", "it is a repair: add --repair");
        } else {
            let before = actions.len();
            let ok = truncate_tip(s, facts, refusals, actions);
            if actions.len() > before {
                refresh(recheck, facts, found);
            }
            if !ok {
                // Nothing else runs on a volume whose tip is in question.
                return;
            }
        }
    }
    if opts.repair_pins {
        if !opts.repair {
            refuse(refusals, "--repair-pins", "it is a repair: add --repair");
        } else if repair_pins(s, facts, refusals, actions) {
            refresh(recheck, facts, found);
        }
    }
    if opts.reset_floor {
        if !opts.repair {
            refuse(refusals, "--reset-floor", "it is a repair: add --repair");
        } else if reset_floor(s, facts, refusals, actions) {
            refresh(recheck, facts, found);
        }
    }
    if opts.gc && !opts.repair {
        refuse(refusals, "--gc", "it is a repair: add --repair");
    }
    if opts.delete_orphans && !opts.repair {
        refuse(refusals, "--delete-orphans", "it is a repair: add --repair");
    }
    if opts.repair {
        match s.vol.remove_leftovers() {
            Ok(0) => {}
            Ok(n) => {
                actions.push(RepairAction {
                    action: "remove_leftovers",
                    detail: format!("{n} *.tmp and *.open files removed"),
                });
                refresh(recheck, facts, found);
            }
            Err(e) => refuse(refusals, "leftovers", format!("{e}")),
        }
    }
    // The index first: a stale hint is resolved only through it, so what is an
    // orphan can be said only after it is whole again.
    let index_damaged = [
        code::INDEX_RUN,
        code::INDEX_MISSING,
        code::INDEX_LOST,
        code::INDEX_STALE,
        code::INDEX_EXTRA,
        code::MAP_ENTRY_UNRESOLVED,
    ]
    .iter()
    .any(|c| found.has(c));
    if opts.rebuild_index || (opts.repair && index_damaged) {
        if facts.tip.is_none() || !facts.chain_ok {
            refuse(
                refusals,
                "index",
                "the retained chain does not verify, so the segments in use are unknown; repair the chain first",
            );
        } else {
            match indexcheck::rebuild(s, facts) {
                Ok(n) => {
                    actions.push(RepairAction {
                        action: "rebuild_index",
                        detail: format!(
                            "rebuilt from every good segment at or below the high-water mark: {n} entries"
                        ),
                    });
                    refresh(recheck, facts, found);
                }
                Err(e) => refuse(refusals, "index", format!("{e}")),
            }
        }
    }
    if opts.repair && opts.delete_orphans {
        if opts.truncate_tip {
            refuse(
                refusals,
                "--delete-orphans",
                "not together with --truncate-tip: the checkpoint's id_high is zeroed with it and the ids of deleted objects could be reissued; run it after the next mount",
            );
        } else if delete_orphans(s, facts, found, refusals, actions) {
            // The index still names what was deleted: rebuild it from what is left.
            refresh(recheck, facts, found);
            if let Err(e) = indexcheck::rebuild(s, facts) {
                refuse(refusals, "index", format!("after the delete: {e}"));
            }
            refresh(recheck, facts, found);
        }
    }
    if opts.repair && found.has(code::CHECKPOINT) && !opts.truncate_tip {
        rewrite_checkpoint(s, facts, refusals, actions);
    }
    if opts.repair && opts.gc {
        let ctx = GcContext {
            session: s,
            facts,
            repair: true,
        };
        let fs = gc::check_gc(&ctx).findings;
        let ran = fs.iter().any(|f| f.code == code::GC_REPAIRED);
        for f in fs {
            refusals.push(f);
        }
        if ran {
            actions.push(RepairAction {
                action: "gc",
                detail: "the GC repair ran".to_owned(),
            });
        }
    }
}

/// Returns false when the repair was refused.
fn truncate_tip(
    s: &Session,
    facts: &Facts,
    sink: &mut Sink,
    actions: &mut Vec<RepairAction>,
) -> bool {
    let what = "--truncate-tip";
    let list = match CommitStore::list(&s.vol) {
        Ok(l) => l,
        Err(e) => {
            refuse(sink, what, format!("{e}"));
            return false;
        }
    };
    let [.., prev, tip] = list.as_slice() else {
        refuse(sink, what, "there is no previous commit to make the tip");
        return false;
    };
    if prev.seq.0 + 1 != tip.seq.0 {
        refuse(sink, what, "the previous commit is absent");
        return false;
    }
    let prev_bytes = match s.vol.get(prev.seq) {
        Ok(b) => b,
        Err(e) => {
            refuse(
                sink,
                what,
                format!("the previous commit cannot be read: {e}"),
            );
            return false;
        }
    };
    let prev_commit = match s.commit_codec().open_commit(prev.seq, &prev_bytes) {
        Ok(Commit::Full(f)) => f,
        Ok(_) => {
            refuse(sink, what, "the previous commit is not a FULL commit");
            return false;
        }
        Err(_) => {
            refuse(
                sink,
                what,
                "the previous commit does not authenticate; the volume cannot be repaired by dropping the tip",
            );
            return false;
        }
    };
    if s.commit_codec()
        .verify_chain(&s.vol, prev.seq, prev_commit.chain_floor, &s.volume_hash)
        .is_err()
    {
        refuse(
            sink,
            what,
            "the chain below the previous commit does not verify",
        );
        return false;
    }
    // The previous commit must still be a root: what only it references may
    // already be collected (the rollback floor keeps its commit file, not its
    // data).
    if let Some(t) = &facts.tip {
        if prev.seq < t.full.chain_floor {
            refuse(
                sink,
                what,
                format!(
                    "the previous commit {} is below the tip's chain_floor {}: GC may have collected what only it references",
                    prev.seq.0, t.full.chain_floor.0
                ),
            );
            return false;
        }
    }
    // With retain_last below 2 and a tip that does not authenticate, the
    // previous commit was not a retained root: the walk below proves whether
    // its data is still there (M14 re-review R-2), and the action says so.
    let not_retained =
        facts.tip.is_none() && facts.json.as_ref().is_some_and(|j| j.retain_last < 2);
    let prev_hash = s.commit_codec().object_hash(&prev_bytes);
    let prev_high_water = match previous_root_resolves(s, facts, &prev_commit, prev.seq, prev_hash)
    {
        Ok(hw) => hw,
        Err(why) => {
            refuse(
                    sink,
                    what,
                    format!("the previous commit's map does not resolve completely ({why}); nothing was changed"),
                );
            return false;
        }
    };
    let new_floor = RollbackFloor {
        max_commit_seq: prev.seq,
        tip_hash: prev_hash,
    };
    // The floor first: a crash after it leaves the old tip with a lower
    // floor, and a rerun does the same again.
    if let Some(f) = facts.floor {
        if f.max_commit_seq > prev.seq {
            if let Err(e) = s
                .vol
                .reset_rollback_floor(&new_floor, FloorReset::TruncateTip)
            {
                refuse(sink, what, format!("lowering the floor failed: {e}"));
                return false;
            }
            actions.push(RepairAction {
                action: "lower_floor",
                detail: format!(
                    "rollback floor lowered from commit {} to commit {}",
                    f.max_commit_seq.0, prev.seq.0
                ),
            });
        } else if f.max_commit_seq == prev.seq && f.tip_hash != prev_hash {
            refuse(
                sink,
                what,
                "the previous commit is not the commit the floor recorded at its height: the chain forks; decide with --reset-floor",
            );
            return false;
        }
    }
    // GC's retained set reaches down to the lowest chain_floor its FULLs
    // record (N24). Under the old tip that was the previous commit's
    // chain_floor; under the new one it is one FULL further down, and that
    // FULL may be half collected already (its data deleted, its commit file
    // not yet). Nothing needs it (mount verifies down to the new tip's
    // chain_floor), so it goes before the tip is set aside (M17.B review B-2).
    let floor_seq = facts
        .floor
        .map_or(prev.seq.0, |f| f.max_commit_seq.0.min(prev.seq.0));
    let pinned: std::collections::HashSet<u64> = s
        .vol
        .roots()
        .map(|r| r.iter().map(|p| p.commit_seq.0).collect())
        .unwrap_or_default();
    let mut dropped = Vec::new();
    for q in window_floor(s, &prev_commit).0..prev_commit.chain_floor.0 {
        if q >= floor_seq || pinned.contains(&q) {
            continue;
        }
        let q = lunix_format::CommitSeq(q);
        match CommitStore::delete(&s.vol, q, prev_commit.chain_floor) {
            Ok(n) if n > 0 => dropped.push(q.0),
            Ok(_) => {}
            Err(e) => {
                refuse(
                    sink,
                    what,
                    format!("commit {} below the new chain_floor: {e}", q.0),
                );
                return false;
            }
        }
    }
    if !dropped.is_empty() {
        actions.push(RepairAction {
            action: "drop_old_commits",
            detail: format!(
                "commits {dropped:?} below the new tip's chain_floor were outside GC's retained set under the dropped tip and are deleted (GC may already have collected their data)"
            ),
        });
    }
    // What the older cut can no longer cover.
    let mut jn = Sink::default();
    let sc = journal::scan(s, &mut jn);
    let cut = prev_commit.cut_seq.0;
    let first_above = sc.seqs.iter().copied().find(|q| *q > cut);
    let lost = match first_above {
        Some(q) if q > cut + 1 => format!(
            "journal records {}..={} were reclaimed by the damaged tip's cut and are lost; recovery stops at that gap and ignores every record above it (ignored_after_gap)",
            cut + 1,
            q - 1
        ),
        Some(_) => "the journal still holds every record above the new cut".to_owned(),
        None => "the journal holds no record above the new cut; writes between the new tip's cut and the old one, if there were any, are lost".to_owned(),
    };
    // The index for the new tip before the tip goes (final review S-1). A
    // dropped tip may name a compaction output whose relocations the index
    // points at; the next open sweeps that output (above the new mark) and
    // those ids would lose their entries. Rebuilt from the good segments at
    // or below the previous commit's mark, the index is right for the new
    // tip; should the set-aside not happen (a crash, an error), the old tip
    // is still the tip and the mount's catch-up adds the entries of the
    // segments only it names (fsck says `index_missing` until then).
    match indexcheck::rebuild_upto(s, facts, prev_high_water) {
        Ok(n) => actions.push(RepairAction {
            action: "rebuild_index",
            detail: format!(
                "rebuilt for commit {} from every good segment at or below its high-water mark: {n} entries",
                prev.seq.0
            ),
        }),
        Err(e) => {
            refuse(
                sink,
                what,
                format!("the index could not be rebuilt for the previous commit ({e}); the tip was not set aside"),
            );
            return false;
        }
    }
    lunix_iface::crashpoint!("fsck.truncate_tip.after_rebuild");
    if let Err(e) = s.vol.set_aside(tip.seq) {
        // The floor may already be lowered (an action says so): nothing else
        // runs on a volume whose tip is in question.
        refuse(sink, what, format!("{e}"));
        return false;
    }
    if let Err(e) = s.vol.zero() {
        refuse(
            sink,
            "checkpoint",
            format!("the tip was set aside but the checkpoint could not be zeroed: {e}"),
        );
        actions.push(RepairAction {
            action: "truncate_tip",
            detail: format!(
                "commit {} moved aside; the checkpoint is NOT zeroed",
                tip.seq.0
            ),
        });
        return false;
    }
    actions.push(RepairAction {
        action: "truncate_tip",
        detail: format!(
            "commit {} moved aside as {:016x}.aside, commit {} is the tip, both checkpoint slots zeroed; {lost}{}",
            tip.seq.0,
            tip.seq.0,
            prev.seq.0,
            if not_retained {
                "; retain_last is below 2, so the previous commit was not a retained root: its map was walked and resolves completely"
            } else {
                ""
            }
        ),
    });
    true
}

/// The lowest `chain_floor` recorded by a FULL of `prev`'s retained chain
/// (`prev.chain_floor ..= prev`): the floor of GC's retained set once `prev`
/// is the tip. Commits that cannot be read count as `prev.chain_floor`.
fn window_floor(s: &Session, prev: &lunix_format::commit::Full) -> lunix_format::CommitSeq {
    let mut low = prev.chain_floor;
    for q in prev.chain_floor.0..prev.common.commit_seq.0 {
        let q = lunix_format::CommitSeq(q);
        if let Ok(Commit::Full(f)) = s
            .vol
            .get(q)
            .map_err(|_| ())
            .and_then(|b| s.commit_codec().open_commit(q, &b).map_err(|_| ()))
        {
            low = low.min(f.chain_floor);
        }
    }
    low
}

/// Walks the previous commit's map completely: nothing may be unresolved.
fn previous_root_resolves(
    s: &Session,
    facts: &Facts,
    prev: &lunix_format::commit::Full,
    seq: lunix_format::CommitSeq,
    hash: [u8; 32],
) -> std::result::Result<u64, String> {
    // The new tip's retained chain: what mount keeps. Everything above its
    // high-water mark that it does not name is swept at the next mount
    // (DESIGN 4.4), so a root must not resolve into it (M17.B review B-1).
    let mut retained = Vec::new();
    for q in prev.chain_floor.0..seq.0 {
        let q = lunix_format::CommitSeq(q);
        let commit = s
            .vol
            .get(q)
            .map_err(|e| format!("commit {} cannot be read: {e}", q.0))
            .and_then(|b| {
                s.commit_codec()
                    .open_commit(q, &b)
                    .map(|c| (c, s.commit_codec().object_hash(&b)))
                    .map_err(|e| format!("commit {} does not open: {e}", q.0))
            })?;
        retained.push(Retained {
            seq: q,
            commit: commit.0,
            hash: commit.1,
        });
    }
    retained.push(Retained {
        seq,
        commit: Commit::Full(prev.clone()),
        hash,
    });
    let mut named = std::collections::HashSet::new();
    for r in &retained {
        if let Commit::Full(f) = &r.commit {
            named.extend(f.new_segments.iter().copied());
            named.extend(f.map_packs.iter().copied());
            named.extend(f.index_packs.iter().copied());
            named.extend(f.map_root.pack);
        }
    }
    let high_water = named.iter().map(|id| id.raw()).max().unwrap_or(0);
    let mut f = Facts {
        segments: facts.segments.clone(),
        packs: facts.packs.clone(),
        tip: Some(Tip {
            seq,
            hash,
            full_seq: seq,
            full: prev.clone(),
        }),
        retained,
        ..Facts::default()
    };
    let mut sink = Sink::default();
    mapwalk::walk(s, &mut sink, &mut f);
    let view = indexcheck::open_view(s, &mut sink);
    resolve::run(s, view.as_ref(), &mut sink, &mut f);
    let bad = sink.findings.iter().find(|x| x.severity == Severity::Error);
    let swept = |id: &lunix_format::ObjId| id.raw() > high_water && !named.contains(id);
    let into_swept = f
        .referenced_segments
        .iter()
        .chain(f.walk.iter().flat_map(|w| w.used_packs.iter()))
        .copied()
        .filter(swept)
        .min();
    match bad {
        Some(x) => Err(format!("{}: {}", x.code, x.message)),
        None if !f.walk.as_ref().is_some_and(|w| w.fully_walked()) => {
            Err("the walk did not complete".to_owned())
        }
        None => match into_swept {
            Some(id) => Err(format!(
                "its roots resolve into object {:016x}, which only the dropped tip names: the next mount would delete it",
                id.raw()
            )),
            None => Ok(high_water),
        },
    }
}

/// S-6: both floor repairs set the floor to the local chain tip. On a volume
/// whose newest CONFIG names a backend that is a floor above what the bucket
/// holds (unpublished commits): the next attach would publish its backlog below
/// the floor and the publisher stops fatally, or R4 fails against the bucket.
/// They refuse there; the attach raises the floor itself.
fn refuse_with_backend(s: &Session, facts: &Facts, sink: &mut Sink, what: &'static str) -> bool {
    match gc::newest_config_commit(s, facts) {
        Ok(Some((seq, c))) if !c.detached && !c.backends.is_empty() => {
            refuse(
                sink,
                what,
                format!(
                    "the newest CONFIG (commit {}) names a backend: the floor follows the published tip there; re-attach the volume instead",
                    seq.0
                ),
            );
            true
        }
        Ok(_) => false,
        Err(e) => {
            refuse(sink, what, format!("the newest CONFIG cannot be read: {e}"));
            true
        }
    }
}

/// `--repair-pins`: a rejected `state/pins` is replaced from the verified tip.
fn repair_pins(
    s: &Session,
    facts: &Facts,
    sink: &mut Sink,
    actions: &mut Vec<RepairAction>,
) -> bool {
    let what = "--repair-pins";
    if !facts.pins_rejected {
        refuse(sink, what, "state/pins is not rejected; nothing to repair");
        return false;
    }
    let (Some(tip), true) = (&facts.tip, facts.chain_ok) else {
        refuse(sink, what, "the tip or its chain does not verify");
        return false;
    };
    if refuse_with_backend(s, facts, sink, what) {
        return false;
    }
    let new = RollbackFloor {
        max_commit_seq: tip.seq,
        tip_hash: tip.hash,
    };
    let why = FloorReset::RepairPins {
        max_keyring_seq: s.keyring_seq,
    };
    match s.vol.reset_rollback_floor(&new, why) {
        Ok(_) => {
            actions.push(RepairAction {
                action: "repair_pins",
                detail: format!(
                    "state/pins replaced; floor is commit {}; max_keyring_seq is {} (the keyring that unlocked the volume); max_epoch and the pin were reset (the next attach pins again)",
                    tip.seq.0, s.keyring_seq
                ),
            });
            true
        }
        Err(e) => {
            refuse(sink, what, format!("{e}"));
            false
        }
    }
}

/// Returns true when the floor changed.
fn reset_floor(
    s: &Session,
    facts: &Facts,
    sink: &mut Sink,
    actions: &mut Vec<RepairAction>,
) -> bool {
    let what = "--reset-floor";
    let Some(tip) = &facts.tip else {
        refuse(
            sink,
            what,
            "the tip does not authenticate; there is no verified tip to set the floor to",
        );
        return false;
    };
    if !facts.chain_ok {
        refuse(sink, what, "the chain does not verify down to chain_floor");
        return false;
    }
    if refuse_with_backend(s, facts, sink, what) {
        return false;
    }
    let new = RollbackFloor {
        max_commit_seq: tip.seq,
        tip_hash: tip.hash,
    };
    let old = facts.floor;
    if old == Some(new) {
        actions.push(RepairAction {
            action: "reset_floor",
            detail: format!("the floor is already commit {}", tip.seq.0),
        });
        return false;
    }
    let r = s.vol.reset_rollback_floor(&new, FloorReset::OperatorReset);
    match r {
        Ok(_) => {
            actions.push(RepairAction {
                action: "reset_floor",
                detail: format!(
                    "floor was {}, now commit {} ({})",
                    old.map_or_else(
                        || "absent".to_owned(),
                        |f| format!("commit {}", f.max_commit_seq.0)
                    ),
                    tip.seq.0,
                    hex8(&tip.hash)
                ),
            });
            true
        }
        Err(e) => {
            refuse(sink, what, format!("{e}"));
            false
        }
    }
}

fn hex8(h: &[u8; 32]) -> String {
    h[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        + "..."
}

fn highest_id(s: &Session, facts: &Facts) -> u64 {
    let mut hi = 0;
    for id in facts.segments.keys().chain(facts.packs.keys()) {
        hi = hi.max(id.raw());
    }
    hi.max(s.vol.ids().high_water())
}

fn checkpoint_slot(s: &Session, facts: &Facts) -> Option<CheckpointSlot> {
    let tip = facts.tip.as_ref()?;
    let old = s.vol.load().ok().flatten();
    let lanes = facts.journal_lanes.max(1);
    let named_hi = facts
        .named_segments
        .iter()
        .chain(&facts.named_packs)
        .map(|i| i.raw())
        .max()
        .unwrap_or(0);
    Some(CheckpointSlot {
        slot_seq: 1,
        volume_uuid: s.desc.volume_uuid,
        last_commit_seq: tip.seq.0,
        id_high: highest_id(s, facts)
            .max(named_hi)
            .max(old.as_ref().map_or(0, |o| o.id_high)),
        lane_tail_ordinals: vec![0; lanes],
        stats: old.map(|o| o.stats).unwrap_or_default(),
    })
}

fn rewrite_checkpoint(
    s: &Session,
    facts: &Facts,
    sink: &mut Sink,
    actions: &mut Vec<RepairAction>,
) {
    let Some(slot) = checkpoint_slot(s, facts) else {
        return;
    };
    // Two stores: each writes the older slot, so the damaged one is replaced
    // and, with a crash in between, a valid slot always remains.
    let written = s.vol.store(&slot).and_then(|()| s.vol.store(&slot));
    match written {
        Ok(()) => actions.push(RepairAction {
            action: "rewrite_checkpoint",
            detail: format!(
                "a fresh slot for commit {} with no lane tails (nothing is skipped at recovery)",
                slot.last_commit_seq
            ),
        }),
        Err(e) => refuse(sink, "checkpoint", format!("{e}")),
    }
}

/// Returns true when something was deleted.
fn delete_orphans(
    s: &Session,
    facts: &Facts,
    found: &Sink,
    sink: &mut Sink,
    actions: &mut Vec<RepairAction>,
) -> bool {
    let what = "--delete-orphans";
    // Refused on every cache-role volume, whatever the disk shows.
    if let Some(why) = crate::remote::deletion_refusal(facts) {
        refuse(sink, what, why);
        return false;
    }
    let skipped = facts.walk.as_ref().map_or(0, |w| w.skipped_subtrees);
    if skipped > 0 {
        refuse(
            sink,
            what,
            format!(
                "{skipped} map subtrees were not walked (their packs are not on this cache-role volume's disk), so nothing can be called an orphan"
            ),
        );
        return false;
    }
    // What is an orphan is said only from a complete resolution: any error
    // finding (an unresolved entry, a failed walk, a damaged container, ...),
    // a missing index view or a pin that is not understood stops it.
    let worst = found
        .findings
        .iter()
        .find(|f| f.severity == Severity::Error);
    if let Some(f) = worst {
        refuse(
            sink,
            what,
            format!(
                "the checks found an error ({}: {}); repair that first, a segment that a stale hint still reaches must never be deleted",
                f.code, f.message
            ),
        );
        return false;
    }
    let walked = facts.walk.as_ref().is_some_and(|w| w.fully_walked());
    if facts.tip.is_none() || !facts.chain_ok || !walked || !facts.index_ok {
        refuse(
            sink,
            what,
            "the retained roots could not be walked completely or the index could not be read, so nothing can be called an orphan",
        );
        return false;
    }
    if facts.pins_busy {
        refuse(
            sink,
            what,
            "there are snapshot, reader or hold pins (or they cannot be read): fsck does not walk pinned roots yet",
        );
        return false;
    }
    let used_packs = facts
        .walk
        .as_ref()
        .map(|w| w.used_packs.clone())
        .unwrap_or_default();
    let segs: Vec<_> = facts
        .segments
        .keys()
        .filter(|id| {
            !facts.named_segments.contains(id)
                && !facts.referenced_segments.contains(id)
                && !facts.condemned_ids.contains(id)
        })
        .copied()
        .collect();
    let packs: Vec<_> = facts
        .packs
        .keys()
        .filter(|id| {
            !facts.named_packs.contains(id)
                && !used_packs.contains(id)
                && !facts.condemned_ids.contains(id)
        })
        .copied()
        .collect();
    if segs.is_empty() && packs.is_empty() {
        return false;
    }
    // Ids are never reused: record the highest id on disk before any delete.
    let hi = highest_id(s, facts);
    let recorded = s.vol.load().ok().flatten().map_or(0, |c| c.id_high);
    if recorded < hi {
        if let Some(slot) = checkpoint_slot(s, facts) {
            if let Err(e) = s.vol.store(&slot) {
                refuse(sink, "checkpoint", format!("{e}"));
                return false;
            }
        }
    }
    let (mut ns, mut np, mut bytes) = (0u64, 0u64, 0u64);
    for id in segs {
        match SegmentStore::delete(&s.vol, id) {
            Ok(b) => {
                ns += 1;
                bytes += b;
            }
            Err(e) => refuse(sink, what, format!("segment {id}: {e}")),
        }
    }
    for id in packs {
        match s.vol.delete_pack(id) {
            Ok(b) => {
                np += 1;
                bytes += b;
            }
            Err(e) => refuse(sink, what, format!("pack {id}: {e}")),
        }
    }
    actions.push(RepairAction {
        action: "delete_orphans",
        detail: format!("{ns} segments and {np} packs deleted, {bytes} bytes freed"),
    });
    ns + np > 0
}
