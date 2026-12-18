//! Step 2: the chain from the tip to `chain_floor`, R4, `chain_floor` against
//! `retain_last`, and the retained roots (the FULLs the map walk starts from).

use std::collections::{BTreeMap, HashSet};

use lunix_format::commit::{check_child, Commit, CommonHeader, Full, MapRoot};
use lunix_format::{CommitSeq, Epoch, ObjId};
use lunix_iface::chain::expected_chain_floor;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::CommitStore;
use lunix_iface::ErrorKind;
use lunix_sync::chain::{
    attach_checks, discover_and_verify, ChainError, FloorOutcome, RemoteCommitStore,
};

use super::{Ctx, Out};
use crate::code;
use crate::report::Finding;

fn name(seq: CommitSeq) -> String {
    format!("commits/{:016x}", seq.0)
}

/// A FULL the walk starts from.
#[derive(Clone, Copy, Debug)]
pub(super) struct Root {
    pub(super) map_root: MapRoot,
    pub(super) size: u64,
}

/// The verified chain and what it names.
pub(super) struct Chain {
    pub(super) tip_seq: CommitSeq,
    pub(super) tip_epoch: Epoch,
    /// The oldest commit GC keeps: the lowest `chain_floor` a retained FULL
    /// records (never above the window's own `chain_floor`).
    pub(super) gc_floor: CommitSeq,
    /// The tip's FULL first, then every other retained root, newest first.
    pub(super) roots: Vec<Root>,
    pub(super) segments: HashSet<ObjId>,
    pub(super) packs: HashSet<ObjId>,
    /// The runs the newest FULL names (its `index_packs` is the whole
    /// manifest at the cut), and every run any retained FULL names.
    pub(super) newest_runs: Vec<ObjId>,
    pub(super) all_runs: HashSet<ObjId>,
    /// `(seq of a retained FULL other than the newest, a run it names)`,
    /// newest FULL first: membership is checked for these, nothing else.
    pub(super) older_runs: Vec<(CommitSeq, ObjId)>,
    /// Every retained root down to `gc_floor` was read: false when the walk
    /// below `chain_floor` stopped at a commit, so older retained FULLs were
    /// never walked and what only they name is unknown.
    pub(super) roots_complete: bool,
}

fn finding(e: &ChainError) -> Finding {
    match e {
        ChainError::NoCommits => Finding::new(
            code::NO_COMMIT,
            "commits/",
            "the bucket holds no commit",
        ),
        ChainError::TipProbeExceeded { from } => Finding::new(
            code::CHAIN_BROKEN,
            name(*from),
            "tip discovery found more commits above the listed one than any real chain has",
        ),
        ChainError::TipVanished { seq } => Finding::new(
            code::COMMIT_MISSING,
            name(*seq),
            "the discovered tip vanished before it was read",
        ),
        ChainError::ChainGap { seq } => Finding::new(
            code::COMMIT_MISSING,
            name(*seq),
            "a commit at or above chain_floor is missing from the bucket",
        ),
        ChainError::Unauthenticated { seq, source } => Finding::new(
            code::COMMIT_AUTH,
            name(*seq),
            format!("a commit does not authenticate or decode: {source}"),
        ),
        ChainError::ChainBroken { seq, why } => {
            Finding::new(code::CHAIN_BROKEN, name(*seq), (*why).to_owned())
        }
        ChainError::AuthorityMoved { seq, .. } => Finding::new(
            code::BUCKET_UNSUPPORTED,
            name(*seq),
            "a TRANSFER commit sits in the window: authority moved and this version cannot follow it",
        ),
        ChainError::Unsupported { seq, kind } => Finding::new(
            code::BUCKET_UNSUPPORTED,
            name(*seq),
            format!("a {kind:?} commit sits in the window; this version cannot read it"),
        ),
        ChainError::Rollback { floor, tip } => Finding::new(
            code::ROLLBACK,
            "commits/",
            format!(
                "the bucket's tip is commit {} but the floor recorded commit {}",
                tip.0, floor.0
            ),
        ),
        ChainError::Fork { height } => Finding::new(
            code::FORK,
            "commits/",
            format!(
                "the chain does not pass through the commit the floor recorded at height {}",
                height.0
            ),
        ),
        ChainError::ForkUnverifiable { floor, tip } => Finding::new(
            code::FORK_UNVERIFIABLE,
            "commits/",
            format!(
                "the walk from commit {} down to the floor's commit {} cannot be completed",
                tip.0, floor.0
            ),
        ),
        ChainError::EpochBelowPin { chain, pin } => Finding::new(
            code::EPOCH_BELOW_PIN,
            "commits/",
            format!("the chain's newest epoch is {}, below the epoch {pin} the local copy has seen (max_epoch)", chain.0),
        ),
        ChainError::Store { op, source } => {
            Finding::new(code::IO, "commits/", format!("{op}: {source}"))
        }
    }
}

/// Why the history below `chain_floor` could not be followed: a commit that
/// is there but cannot be read or does not decode (a missing one is the end
/// of history, GC deleted what lies below its retained set).
type Stopped = std::cell::RefCell<Option<Finding>>;

/// The kinds of the history below `floor`, newest first, from the commit
/// objects that still exist; the walk ends at the first one that does not
/// exist. Any other failure is recorded in `stopped` and ends the walk too:
/// what was seen is then not the whole history.
fn kinds_below<'a>(
    store: &'a RemoteCommitStore,
    codec: &'a dyn CommitCodec,
    floor: CommitSeq,
    stopped: &'a Stopped,
) -> impl Iterator<Item = (CommitSeq, lunix_format::commit::CommitKind)> + 'a {
    (0..floor.0).rev().map_while(move |q| {
        let seq = CommitSeq(q);
        let bytes = match store.get(seq) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(e) => {
                *stopped.borrow_mut() = Some(Finding::new(
                    code::IO,
                    name(seq),
                    format!("read a commit below chain_floor: {e}"),
                ));
                return None;
            }
        };
        match codec.open_commit(seq, &bytes) {
            Ok(c) => Some((seq, c.kind())),
            Err(_) => {
                *stopped.borrow_mut() = Some(Finding::new(
                    code::COMMIT_BELOW_FLOOR,
                    name(seq),
                    "a commit below chain_floor does not authenticate",
                ));
                None
            }
        }
    })
}

/// Verifies the chain and returns what the walk needs. `None` when the chain
/// does not verify (the finding says why).
pub(super) fn load(cx: &Ctx<'_>, out: &mut Out) -> Option<Chain> {
    let store = RemoteCommitStore::new(cx.rd.backend().clone());
    let codec: &dyn CommitCodec = cx.crypto.meta().as_ref();
    let (_, v) = match discover_and_verify(&store, codec, &cx.volume_hash) {
        Ok(x) => x,
        Err(e) => {
            out.push(finding(&e));
            return None;
        }
    };
    // R4 and the epoch pin, as for an attach of this host.
    match attach_checks(
        &store,
        codec,
        &cx.volume_hash,
        &v,
        cx.opts.floor.as_ref(),
        cx.opts.max_epoch,
    ) {
        Ok(c) => match c.outcome {
            FloorOutcome::NoFloor => out.push(Finding::new(
                code::NO_FLOOR,
                "state/pins",
                "no rollback floor was given: rollback of earlier history cannot be detected",
            )),
            FloorOutcome::Passed => {}
            FloorOutcome::FloorBelowRetained { floor, chain_floor } => out.push(Finding::new(
                code::FLOOR_WINDOW,
                "state/pins",
                format!(
                    "the floor (commit {}) is below the retained window (chain_floor {}) and the walk cannot complete: the volume has been held by another owner since",
                    floor.0, chain_floor.0
                ),
            )),
        },
        Err(e) => out.push(finding(&e)),
    }

    // The window, decoded.
    let mut commits: BTreeMap<CommitSeq, (Commit, [u8; 32])> = BTreeMap::new();
    for (seq, bytes) in &v.window {
        match codec.open_commit(*seq, bytes) {
            Ok(c) => {
                commits.insert(*seq, (c, codec.object_hash(bytes)));
                out.stats.commits += 1;
            }
            Err(e) => {
                out.push(Finding::new(
                    code::COMMIT_AUTH,
                    name(*seq),
                    format!("a retained commit does not decode: {e}"),
                ));
                return None;
            }
        }
    }
    let Some((Commit::Full(tip_full), _)) = commits.get(&v.newest_full) else {
        out.push(Finding::new(
            code::TIP_NOT_FULL,
            name(v.newest_full),
            "the newest FULL of the window is not a FULL",
        ));
        return None;
    };
    let tip_full: Full = tip_full.clone();
    let mut created_decrease = None;
    let mut prev: Option<CommonHeader> = None;
    for (seq, (c, _)) in &commits {
        if let Some(p) = prev {
            if c.common().created_at < p.created_at && created_decrease.is_none() {
                created_decrease = Some(*seq);
            }
        }
        prev = Some(*c.common());
    }
    if let Some(at) = created_decrease {
        out.push(Finding::new(
            code::CREATED_AT,
            name(at),
            format!("created_at of commit {} is below its parent's", at.0),
        ));
    }

    // chain_floor against retain_last: the older of the last `retain_last`
    // FULLs; below it is an error (a writer never writes one), above it a
    // warning (retain_last was raised, or another writer).
    let window_kinds = commits
        .iter()
        .rev()
        .filter(|(seq, _)| **seq <= v.newest_full)
        .map(|(seq, (c, _))| (*seq, c.kind()));
    let stopped = Stopped::default();
    let expected = expected_chain_floor(
        window_kinds.chain(kinds_below(&store, codec, v.chain_floor, &stopped)),
        cx.opts.retain_last,
    );
    if let Some(why) = stopped.into_inner() {
        // The history was cut short by a failure, not by GC: the answer
        // above is about a truncated history and is not used.
        out.push(why);
        out.uncovered.push(
            "chain_floor against retain_last: the history below the window could not be read; not judged"
                .to_owned(),
        );
    } else if let Some(expected) = expected {
        let keep = cx.opts.retain_last.max(1);
        if v.chain_floor < expected {
            out.push(Finding::new(
                code::CHAIN_FLOOR_LOW,
                name(v.newest_full),
                format!(
                    "chain_floor is {}, below {}, the older of the last {} FULL commits",
                    v.chain_floor.0, expected.0, keep
                ),
            ));
        } else if v.chain_floor > expected {
            out.push(Finding::new(
                code::CHAIN_FLOOR,
                name(v.newest_full),
                format!(
                    "chain_floor is {}, above {}, the older of the last {} FULL commits",
                    v.chain_floor.0, expected.0, keep
                ),
            ));
        }
    }
    if !tip_full.size.is_multiple_of(u64::from(cx.desc.chunk_size)) {
        out.push(Finding::new(
            code::SIZE,
            name(v.newest_full),
            format!(
                "size {} is not a multiple of the chunk size {}",
                tip_full.size, cx.desc.chunk_size
            ),
        ));
    }

    // Roots: the FULLs of the window, the tip's first.
    let mut roots = vec![Root {
        map_root: tip_full.map_root,
        size: tip_full.size,
    }];
    let mut segments = HashSet::new();
    let mut packs = HashSet::new();
    let mut all_runs = HashSet::new();
    let mut older_runs = Vec::new();
    let mut gc_floor = v.chain_floor;
    let newest_full = v.newest_full;
    let mut take = |seq: CommitSeq, c: &Commit| {
        if let Commit::Full(f) = c {
            if seq != newest_full {
                older_runs.extend(f.index_packs.iter().map(|&r| (seq, r)));
            }
            segments.extend(f.new_segments.iter().copied());
            packs.extend(f.map_packs.iter().copied());
            packs.extend(f.map_root.pack);
            all_runs.extend(f.index_packs.iter().copied());
        }
    };
    for (seq, (c, _)) in commits.iter().rev() {
        if let Commit::Full(f) = c {
            gc_floor = gc_floor.min(f.chain_floor);
            if *seq != v.newest_full {
                roots.push(Root {
                    map_root: f.map_root,
                    size: f.size,
                });
            }
        }
        take(*seq, c);
    }

    // GC keeps the FULLs below chain_floor down to the lowest chain_floor a
    // retained FULL records. They are roots too: every seq down to that
    // floor is inside GC's retained set, so a missing, unreadable or
    // unlinked commit there is a lost or spliced root, never "GC deleted it"
    // (the live-race rule may still excuse a 404 of a lease that is live).
    // Commits further down are isolated leftovers, not roots and not
    // orphans.
    let mut child = v.chain_floor_common;
    let mut seq = v.chain_floor;
    // Cleared at every break: the loop decrements `seq` before it reads, so a
    // failure on the commit at `gc_floor` itself leaves `seq == gc_floor`.
    let mut roots_complete = true;
    while seq > gc_floor {
        let Some(below) = seq.0.checked_sub(1).map(CommitSeq) else {
            roots_complete = false;
            break;
        };
        seq = below;
        let bytes = match store.get(seq) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                out.push(Finding::new(
                    code::COMMIT_MISSING,
                    name(seq),
                    "a commit inside GC's retained set below chain_floor is missing from the bucket: its map root is not walked",
                ));
                roots_complete = false;
                break;
            }
            Err(e) => {
                out.push(Finding::new(
                    code::IO,
                    name(seq),
                    format!("read a commit below chain_floor: {e}"),
                ));
                roots_complete = false;
                break;
            }
        };
        let Ok(c) = codec.open_commit(seq, &bytes) else {
            out.push(Finding::new(
                code::COMMIT_AUTH,
                name(seq),
                "a commit inside GC's retained set below chain_floor does not authenticate: its map root is not walked",
            ));
            roots_complete = false;
            break;
        };
        if check_child(c.common(), &codec.object_hash(&bytes), &child).is_err() {
            out.push(Finding::new(
                code::CHAIN_BROKEN,
                name(seq),
                "a commit inside GC's retained set below chain_floor does not link to the commit above it: its map root is not walked",
            ));
            roots_complete = false;
            break;
        }
        child = *c.common();
        out.stats.commits += 1;
        if let Commit::Full(f) = &c {
            roots.push(Root {
                map_root: f.map_root,
                size: f.size,
            });
        }
        take(seq, &c);
    }
    // The commits of the window come oldest first: the sort puts the runs of
    // the newest of the older FULLs first, so a run several FULLs name is
    // reported under the newest of them.
    older_runs.sort_by_key(|(seq, _)| std::cmp::Reverse(seq.0));
    Some(Chain {
        tip_seq: v.tip.seq,
        tip_epoch: v.tip_epoch(),
        gc_floor,
        roots,
        segments,
        packs,
        newest_runs: tip_full.index_packs.clone(),
        all_runs,
        older_runs,
        roots_complete,
    })
}
