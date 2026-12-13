//! Step 2 and rule R4: the commit chain from the tip down to `chain_floor`,
//! the rollback floor and the fork walk.

use lunix_format::commit::{check_child, check_genesis, Commit, CommitKind, Full};
use lunix_format::local::{LocalPinsFile, RollbackFloor};
use lunix_format::paths::local as lpath;
use lunix_format::CommitSeq;
use lunix_iface::chain::{expected_chain_floor, hash_at_floor, FloorCause, Link};
use lunix_iface::store::CommitStore;
use lunix_iface::ErrorKind;

use crate::code;
use crate::facts::{Facts, Retained, Tip};
use crate::report::{Finding, Sink};
use crate::session::Session;

fn name(seq: CommitSeq) -> String {
    format!("state/commits/{:016x}", seq.0)
}

fn auth_word(kind: ErrorKind) -> &'static str {
    if kind == ErrorKind::Auth {
        "does not authenticate"
    } else {
        "does not decode"
    }
}

pub(crate) fn check(s: &Session, sink: &mut Sink, facts: &mut Facts) {
    let list = match s.vol.list() {
        Ok(l) => l,
        Err(e) => {
            sink.push(Finding::new(code::IO, "state/commits", format!("{e}")));
            return;
        }
    };
    let Some(last) = list.last() else {
        sink.push(Finding::new(
            code::NO_COMMIT,
            "state/commits",
            "the directory holds no commit",
        ));
        return;
    };
    let tip_seq = last.seq;
    let tip_bytes = match s.vol.get(tip_seq) {
        Ok(b) => b,
        Err(e) => {
            sink.push(Finding::new(code::TIP_AUTH, name(tip_seq), format!("{e}")));
            return;
        }
    };
    let tip_commit = match s.commit_codec().open_commit(tip_seq, &tip_bytes) {
        Ok(c) => c,
        Err(e) => {
            sink.push(Finding::new(
                code::TIP_AUTH,
                name(tip_seq),
                format!(
                    "the tip {}; mount refuses and never falls back (repair: --repair --truncate-tip)",
                    auth_word(e.kind())
                ),
            ));
            return;
        }
    };
    facts.stats.commits += 1;
    let tip_hash = s.commit_codec().object_hash(&tip_bytes);
    // The chain tip may be an EPOCH or CONFIG commit above the newest FULL
    // (the engine's tip model, M8 item 3); the map, the journal cut and
    // `chain_floor` come from that FULL.
    let Some((full_seq, tip_full)) = newest_full(s, sink, facts, tip_seq, &tip_commit) else {
        return;
    };
    let floor_seq = tip_full.chain_floor;
    if floor_seq > full_seq {
        sink.push(Finding::new(
            code::CHAIN_FLOOR_ABOVE_TIP,
            name(full_seq),
            format!(
                "chain_floor {} is above the tip {}",
                floor_seq.0, full_seq.0
            ),
        ));
        return;
    }

    let tip_epoch = tip_commit.common().epoch.0;
    // The chain, tip first.
    let mut child_common = *tip_commit.common();
    let mut chain = vec![Retained {
        seq: tip_seq,
        commit: tip_commit,
        hash: tip_hash,
    }];
    let mut complete = true;
    let mut created_decrease: Option<u64> = None;
    let mut seq = tip_seq;
    while seq > floor_seq {
        let parent_seq = CommitSeq(seq.0 - 1);
        let bytes = match s.vol.get(parent_seq) {
            Ok(b) => b,
            Err(e) => {
                sink.push(Finding::new(
                    code::COMMIT_MISSING,
                    name(parent_seq),
                    format!(
                        "commit {} is at or above chain_floor {} and cannot be read: {e}",
                        parent_seq.0, floor_seq.0
                    ),
                ));
                complete = false;
                break;
            }
        };
        let parent = match s.commit_codec().open_commit(parent_seq, &bytes) {
            Ok(c) => c,
            Err(e) => {
                sink.push(Finding::new(
                    code::COMMIT_AUTH,
                    name(parent_seq),
                    format!("a retained commit {}", auth_word(e.kind())),
                ));
                complete = false;
                break;
            }
        };
        facts.stats.commits += 1;
        let hash = s.commit_codec().object_hash(&bytes);
        if let Err(e) = check_child(parent.common(), &hash, &child_common) {
            sink.push(Finding::new(
                code::CHAIN_BROKEN,
                name(parent_seq),
                format!("the link to commit {} is wrong: {e}", seq.0),
            ));
            complete = false;
            break;
        }
        if parent.common().created_at > child_common.created_at && created_decrease.is_none() {
            created_decrease = Some(seq.0);
        }
        child_common = *parent.common();
        chain.push(Retained {
            seq: parent_seq,
            commit: parent,
            hash,
        });
        seq = parent_seq;
    }
    if complete && floor_seq == CommitSeq(0) {
        if let Err(e) = check_genesis(&child_common, &s.volume_hash) {
            sink.push(Finding::new(
                code::CHAIN_BROKEN,
                name(CommitSeq(0)),
                format!("the genesis commit does not name this volume: {e}"),
            ));
            complete = false;
        }
    }
    if let Some(at) = created_decrease {
        sink.push(Finding::new(
            code::CREATED_AT,
            name(CommitSeq(at)),
            format!("created_at of commit {at} is below its parent's"),
        ));
    }
    epoch_pin(s, sink, facts, tip_epoch);
    chain.reverse();
    facts.chain_ok = complete;
    facts.retained = chain;
    facts.tip = Some(Tip {
        seq: tip_seq,
        hash: tip_hash,
        full_seq,
        full: tip_full.clone(),
    });

    // chain_floor against retain_last: the rule the writer uses (the older of
    // the last `retain_last` FULLs; EPOCH and CONFIG commits do not count).
    // Judged only over a chain that verified.
    if let (true, Some(json)) = (complete, &facts.json) {
        chain_floor_check(s, sink, &facts.retained, floor_seq, json.retain_last);
    }

    // The size must be a whole number of chunks.
    if !tip_full.size.is_multiple_of(u64::from(s.desc.chunk_size)) {
        sink.push(Finding::new(
            code::SIZE,
            name(full_seq),
            format!(
                "size {} is not a multiple of the chunk size {}",
                tip_full.size, s.desc.chunk_size
            ),
        ));
    }

    // Commit files below the floor are legal only while condemned; one that
    // no longer authenticates is a warning (it matters only to the R4 walk).
    let mut below: std::collections::BTreeMap<CommitSeq, Retained> =
        std::collections::BTreeMap::new();
    for info in list.iter().filter(|i| i.seq < floor_seq) {
        let opened = s.vol.get(info.seq).ok().and_then(|b| {
            let c = s.commit_codec().open_commit(info.seq, &b).ok()?;
            Some((c, s.commit_codec().object_hash(&b)))
        });
        match opened {
            Some((c, hash)) => {
                facts.stats.commits += 1;
                // Still on disk until GC deletes it: what it names is not an
                // orphan, only garbage that GC has not collected yet.
                if let Commit::Full(f) = &c {
                    facts.named_segments.extend(f.new_segments.iter().copied());
                    facts.named_packs.extend(f.map_packs.iter().copied());
                    facts.named_packs.extend(f.map_root.pack);
                }
                below.insert(
                    info.seq,
                    Retained {
                        seq: info.seq,
                        commit: c,
                        hash,
                    },
                );
            }
            None => sink.push(Finding::new(
                code::COMMIT_BELOW_FLOOR,
                name(info.seq),
                "a commit below chain_floor does not authenticate",
            )),
        }
    }

    // Names, for the orphan check.
    for r in &facts.retained {
        if let Commit::Full(f) = &r.commit {
            facts.named_segments.extend(f.new_segments.iter().copied());
            facts.named_packs.extend(f.map_packs.iter().copied());
            facts.named_packs.extend(f.map_root.pack);
            facts.high_water = facts.high_water.max(
                f.new_segments
                    .iter()
                    .chain(&f.map_packs)
                    .chain(&f.index_packs)
                    .chain(f.map_root.pack.iter())
                    .map(|i| i.raw())
                    .max()
                    .unwrap_or(0),
            );
        }
    }

    gc_window(sink, facts, floor_seq, below);
    rollback(s, sink, facts, tip_seq, &tip_hash);
}

/// `pins.max_epoch` against the chain's newest epoch (p1 M14 review item 8):
/// a pin above the tip's epoch means this host has seen a newer owner than
/// the chain shows, so the chain is older than what was attached before
/// (attach refuses it as `EpochBelowPin`). A pins file that does not decode
/// is the state check's finding, not this one; so is a read error, and the
/// comparison is then said to be not made.
fn epoch_pin(s: &Session, sink: &mut Sink, facts: &mut Facts, tip_epoch: u64) {
    let bytes = match std::fs::read(s.dir.join(lpath::state_pins())) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            facts
                .uncovered
                .push("epoch_below_pin: state/pins cannot be read; the pin is not compared with the chain".to_owned());
            return;
        }
    };
    let Ok(file) = LocalPinsFile::decode(&bytes) else {
        return;
    };
    let pin = file.pins.max_epoch;
    if pin > tip_epoch {
        sink.push(Finding::new(
            code::EPOCH_BELOW_PIN,
            "state/pins",
            format!("the chain's newest epoch is {tip_epoch}, below the epoch {pin} this host has seen (max_epoch)"),
        ));
    }
}

/// The newest FULL at or below the chain tip `tip` (at `tip_seq`): the tip
/// itself, or the first FULL below the EPOCH and CONFIG commits that sit above
/// it. Any other kind in between, or no FULL at all, is `tip_not_full`; a
/// commit on the way that cannot be read or authenticated is its own finding.
fn newest_full(
    s: &Session,
    sink: &mut Sink,
    facts: &mut Facts,
    tip_seq: CommitSeq,
    tip: &Commit,
) -> Option<(CommitSeq, Full)> {
    let mut seq = tip_seq;
    let mut commit = tip.clone();
    loop {
        match commit {
            Commit::Full(f) => return Some((seq, f)),
            Commit::Epoch(_) | Commit::Config(_) => {}
            Commit::Delta(_) | Commit::Transfer(_) => {
                sink.push(Finding::new(
                    code::TIP_NOT_FULL,
                    name(seq),
                    "the tip is not a FULL commit (only EPOCH and CONFIG commits may follow the newest FULL)",
                ));
                return None;
            }
        }
        let Some(below) = seq.0.checked_sub(1) else {
            sink.push(Finding::new(
                code::TIP_NOT_FULL,
                name(tip_seq),
                "the chain holds no FULL commit",
            ));
            return None;
        };
        seq = CommitSeq(below);
        let bytes = match s.vol.get(seq) {
            Ok(b) => b,
            Err(e) => {
                sink.push(Finding::new(
                    code::COMMIT_MISSING,
                    name(seq),
                    format!("a commit between the tip and the newest FULL cannot be read: {e}"),
                ));
                return None;
            }
        };
        commit = match s.commit_codec().open_commit(seq, &bytes) {
            Ok(c) => c,
            Err(e) => {
                sink.push(Finding::new(
                    code::COMMIT_AUTH,
                    name(seq),
                    format!(
                        "a commit between the tip and the newest FULL {}",
                        auth_word(e.kind())
                    ),
                ));
                return None;
            }
        };
        facts.stats.commits += 1;
    }
}

/// The kinds of the history below `chain_floor`, newest first, read from the
/// commit files that still exist; the walk ends at the first one that does
/// not (GC deleted it) or does not authenticate.
fn kinds_below(
    s: &Session,
    floor: CommitSeq,
) -> impl Iterator<Item = (CommitSeq, CommitKind)> + '_ {
    (0..floor.0).rev().map_while(move |q| {
        let seq = CommitSeq(q);
        let bytes = s.vol.get(seq).ok()?;
        let commit = s.commit_codec().open_commit(seq, &bytes).ok()?;
        Some((seq, commit.kind()))
    })
}

/// `chain_floor` of the tip FULL against `expected_chain_floor` over the
/// chain (`retained` ascending, tip last), reading below the stored floor
/// when the window holds fewer than `retain_last` FULLs. A floor below the
/// expected value is an error (the writer takes the maximum with its
/// parent's floor, so it never writes one: p1 M14 review item 7); above it is
/// a warning (`retain_last` was raised, or a writer other than this one).
fn chain_floor_check(
    s: &Session,
    sink: &mut Sink,
    retained: &[Retained],
    stored: CommitSeq,
    retain_last: u32,
) {
    let window = retained.iter().rev().map(|r| (r.seq, r.commit.kind()));
    let Some(expected) = expected_chain_floor(window.chain(kinds_below(s, stored)), retain_last)
    else {
        return;
    };
    let tip_seq = retained
        .iter()
        .rev()
        .find(|r| matches!(r.commit, Commit::Full(_)))
        .map_or(stored, |r| r.seq);
    let keep = retain_last.max(1);
    if stored < expected {
        sink.push(Finding::new(
            code::CHAIN_FLOOR_LOW,
            name(tip_seq),
            format!(
                "chain_floor is {}, below {}, the older of the last {} FULL commits",
                stored.0, expected.0, keep
            ),
        ));
    } else if stored > expected {
        sink.push(Finding::new(
            code::CHAIN_FLOOR,
            name(tip_seq),
            format!(
                "chain_floor is {}, above {}, the older of the last {} FULL commits",
                stored.0, expected.0, keep
            ),
        ));
    }
}

/// GC's retained set reaches below `chain_floor` (N24): the FULLs from the
/// lowest `chain_floor` a retained FULL records, linked down from the floor
/// commit (a missing or unlinked one ends the walk, as in `lunix-gc`). They
/// are roots for the walk and the orphan check. Commits further down that the
/// rollback floor keeps are reported once as a note (the window of ADR-31).
fn gc_window(
    sink: &mut Sink,
    facts: &mut Facts,
    floor_seq: CommitSeq,
    mut below: std::collections::BTreeMap<CommitSeq, Retained>,
) {
    if !facts.chain_ok {
        return;
    }
    let gc_floor = facts
        .retained
        .iter()
        .filter_map(|r| match &r.commit {
            Commit::Full(f) => Some(f.chain_floor),
            _ => None,
        })
        .min()
        .unwrap_or(floor_seq);
    facts.gc_floor = gc_floor.min(floor_seq);
    let mut child = facts.retained.first().map(|r| *r.commit.common());
    let mut seq = floor_seq;
    let mut extra = Vec::new();
    while seq > gc_floor {
        seq = CommitSeq(seq.0 - 1);
        let Some(r) = below.remove(&seq) else {
            break;
        };
        if child.is_some_and(|c| check_child(r.commit.common(), &r.hash, &c).is_err()) {
            break;
        }
        child = Some(*r.commit.common());
        extra.push(r);
    }
    extra.reverse();
    let lowest_kept = extra.first().map_or(floor_seq, |r| r.seq);
    facts.gc_extra = extra;
    let window: Vec<CommitSeq> = below
        .keys()
        .copied()
        .filter(|&q| q < lowest_kept && facts.floor.is_some_and(|f| q >= f.max_commit_seq))
        .collect();
    if let (Some(lo), Some(hi)) = (window.first(), window.last()) {
        sink.push(Finding::new(
            code::FLOOR_WINDOW,
            "state/commits",
            format!(
                "commits {}..={} lie between the rollback floor and GC's retained set: kept as chain links only, what they name is not checked",
                lo.0, hi.0
            ),
        ));
    }
}

/// Rule R4 against the floor in `state/pins`.
fn rollback(s: &Session, sink: &mut Sink, facts: &Facts, tip_seq: CommitSeq, tip_hash: &[u8; 32]) {
    let Some(f) = facts.floor else {
        sink.push(Finding::new(
            code::NO_FLOOR,
            "state/pins",
            "no rollback floor is recorded on this host",
        ));
        return;
    };
    if tip_seq < f.max_commit_seq {
        sink.push(Finding::new(
            code::ROLLBACK,
            "state/pins",
            format!(
                "the tip is commit {} but the floor recorded commit {}; a floor above the tip is never repaired silently (--repair --truncate-tip or --reset-floor, after you have decided which copy is right)",
                tip_seq.0, f.max_commit_seq.0
            ),
        ));
        return;
    }
    if tip_seq == f.max_commit_seq {
        if *tip_hash != f.tip_hash {
            sink.push(Finding::new(
                code::FORK,
                "state/pins",
                format!(
                    "commit {} is not the commit the floor recorded at that height",
                    tip_seq.0
                ),
            ));
        }
        return;
    }
    fork_walk(s, sink, facts, tip_seq, &f);
}

/// The tip is above the floor: it must descend from the floor's commit.
fn fork_walk(s: &Session, sink: &mut Sink, facts: &Facts, tip_seq: CommitSeq, f: &RollbackFloor) {
    let unverifiable = |why: String| {
        Finding::new(
            code::FORK_UNVERIFIABLE,
            "state/pins",
            format!(
                "the walk from commit {} down to the floor's commit {} cannot be completed: {why}",
                tip_seq.0, f.max_commit_seq.0
            ),
        )
    };
    // Start from the verified chain.
    let Some(first) = facts.retained.first() else {
        return;
    };
    if !facts.chain_ok {
        // The chain failure is its own finding; the walk cannot add to it.
        return;
    }
    let hash_at_floor = if f.max_commit_seq >= first.seq {
        facts
            .retained
            .iter()
            .find(|r| r.seq == f.max_commit_seq)
            .map(|r| r.hash)
    } else {
        // Below chain_floor: keep walking, every link authenticated.
        let from = Link {
            seq: first.seq,
            common: *first.commit.common(),
            hash: first.hash,
        };
        match hash_at_floor(&s.vol, s.commit_codec(), &from, f.max_commit_seq, None) {
            Ok(hash) => Some(hash),
            Err(cause) => {
                // fsck reports every cause but a hash mismatch as unverifiable.
                sink.push(unverifiable(walk_failure(cause)));
                return;
            }
        }
    };
    if hash_at_floor != Some(f.tip_hash) {
        sink.push(Finding::new(
            code::FORK,
            "state/pins",
            format!(
                "the chain does not pass through the commit the floor recorded at height {}",
                f.max_commit_seq.0
            ),
        ));
    }
}

/// fsck's wording of a walk that cannot reach the floor's commit: the cause of
/// the pure function, in the words phase 1 used (every cause but a hash
/// mismatch is `FORK_UNVERIFIABLE`).
fn walk_failure(cause: FloorCause) -> String {
    match cause {
        FloorCause::Missing { seq, source } | FloorCause::Unreadable { seq, source } => {
            format!("commit {} is missing ({source})", seq.0)
        }
        FloorCause::BadCommit { seq, .. } => format!("commit {} does not authenticate", seq.0),
        FloorCause::BadLink { seq } => format!("the link below commit {} is wrong", seq.0 + 1),
        FloorCause::BadGenesis => "the genesis commit does not name this volume".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunix_iface::Error;

    /// Review M2: fsck keeps its phase 1 wording for every cause.
    #[test]
    fn each_walk_cause_has_its_phase_1_wording() {
        let at = CommitSeq(4);
        assert_eq!(
            walk_failure(FloorCause::Missing {
                seq: at,
                source: Error::not_found("commit")
            }),
            "commit 4 is missing (not found: commit)"
        );
        assert_eq!(
            walk_failure(FloorCause::Unreadable {
                seq: at,
                source: Error::Io(std::io::Error::other("disk"))
            }),
            "commit 4 is missing (i/o error: disk)"
        );
        assert_eq!(
            walk_failure(FloorCause::BadCommit {
                seq: at,
                source: Error::Auth { what: "commit" }
            }),
            "commit 4 does not authenticate"
        );
        assert_eq!(
            walk_failure(FloorCause::BadLink { seq: at }),
            "the link below commit 5 is wrong"
        );
        assert!(walk_failure(FloorCause::BadGenesis).contains("genesis"));
    }
}
