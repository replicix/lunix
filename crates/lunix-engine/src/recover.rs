//! Startup recovery, `Engine::open` (plan M11 step 6, DESIGN §4.4).
//!
//! Order: verify the tip and the retained chain (no fallback); R4 against
//! the rollback floor, before anything is changed; the orphan sweep and the
//! allocator floor (D17); the index catch-up from the segments the chain
//! names (after the sweep, so dedup can never adopt an orphan); the map at
//! the tip's root; the checkpoint hint (ignored when above the tip); the
//! journal recovered from the tip's `cut_seq` and the overlay rebuilt; the
//! floor raised to the tip; the ledger charged with what exists. Recovery
//! writes only the sweep's deletions and the floor, both idempotent, so a
//! crash during it is another recovery. Lanes are opened later by the queue
//! handlers; the first `open_lane` wipes the stale journal tail, after the
//! damage found here was logged.

use std::collections::HashSet;
use std::sync::Arc;

use lunix_format::commit::{Commit, Full};
use lunix_format::journal::RecordKind;
use lunix_format::local::RollbackFloor;
use lunix_format::{CommitSeq, SegId, WriteSeq};
use lunix_iface::index::{CatchUpReport, IndexMode};
use lunix_iface::journal::{record_bytes, DamagedRange, WriteSeqRange};
use lunix_iface::map::BlockMap;
use lunix_iface::overlay::BlockRange;
use lunix_iface::space::SpaceKind;
use lunix_iface::stats::EngineStats;
use lunix_iface::store::{SegmentFooters, SegmentStore, SweepReport, SweepRequest};
use lunix_iface::Result;

use crate::config::{EngineConfig, OnJournalDamage};
use crate::coord::{ChainTip, FloorMode};
use crate::deps::EngineDeps;
use crate::error::OpenError;
use crate::points::Points;

/// What `open` found and did.
#[derive(Clone, Debug, Default)]
pub struct RecoveryReport {
    /// The newest FULL at or below the chain tip (the commit the map, the
    /// journal replay and `chain_floor` come from).
    pub tip: CommitSeq,
    /// The newest commit of any kind: `tip`, or an EPOCH or CONFIG commit
    /// above it.
    pub chain_tip: CommitSeq,
    /// Its cut (the journal recovery floor).
    pub cut_seq: WriteSeq,
    /// The newest FULL's `chain_floor`.
    pub chain_floor: CommitSeq,
    /// Journal records replayed into the overlay.
    pub replayed: usize,
    /// The next `write_seq`.
    pub next_seq: WriteSeq,
    /// Valid records beyond the first gap, which the first lane open wipes.
    pub ignored_after_gap: Option<WriteSeqRange>,
    /// The first missing `write_seq` (or the one found twice), set exactly
    /// when `ignored_after_gap` is.
    pub gap_at: Option<WriteSeq>,
    /// A `write_seq` held by two valid records: never crash residue.
    pub duplicate: Option<WriteSeq>,
    /// Damaged journal ranges the resync skipped.
    pub damaged: Vec<DamagedRange>,
    /// The journal's flushed watermark: every record at or below it was
    /// durable before the crash; gaps and damage above it were crash residue.
    pub flushed: WriteSeq,
    /// No rollback floor existed: this host cannot detect a rollback of
    /// earlier history (ADR-31); the floor is set now.
    pub first_attach: bool,
    /// The orphan sweep.
    pub sweep: SweepReport,
    /// The index catch-up.
    pub catch_up: CatchUpReport,
    /// The checkpoint hint was used (written for a commit at or below the tip).
    pub checkpoint_used: bool,
}

/// What recovery hands to the engine.
pub(crate) struct Recovered {
    /// The newest FULL at or below the chain tip.
    pub(crate) tip: Full,
    /// The newest commit of any kind.
    pub(crate) chain_tip: ChainTip,
    pub(crate) retained: Vec<Commit>,
    /// The newest CONFIG at or below the chain tip, which GC keeps (S-5).
    pub(crate) newest_config: Option<CommitSeq>,
    /// M-1: the rollback floor a held open with a backend found *above* its
    /// chain tip (the attach raised it to the bucket's tip, the local chain
    /// is a few control commits short): the engine is behind and takes only
    /// `adopt` until the chain reaches it.
    pub(crate) behind: Option<RollbackFloor>,
    pub(crate) map: Arc<dyn BlockMap>,
    pub(crate) stats: Option<EngineStats>,
    pub(crate) report: RecoveryReport,
    pub(crate) journal_charged: u64,
    /// `(write_seq, record bytes)` of every replayed record: their
    /// `JournalReserved` charge goes at the first cut above them.
    pub(crate) journal_charges: Vec<(u64, u64)>,
    /// The highest `write_seq` of a replayed hole record (0: none).
    pub(crate) last_hole: u64,
    pub(crate) upto_seg: Option<SegId>,
    /// The catch-up's entries could not be persisted: the first cut retries.
    pub(crate) index_unpersisted: bool,
}

/// The raw value of the highest object id any of `commits` names.
pub(crate) fn high_water(commits: &[Commit]) -> u64 {
    commits
        .iter()
        .filter_map(|c| match c {
            Commit::Full(f) => Some(f),
            _ => None,
        })
        .flat_map(|f| {
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(&f.index_packs)
                .chain(f.map_root.pack.iter())
                .map(|id| id.raw())
                .collect::<Vec<_>>()
        })
        .max()
        .unwrap_or(0)
}

/// Footers for the catch-up of a store with a remote tier: those of segments on
/// this disk as they are, those of the others kept aside (and answered empty)
/// so that they go through `absorb`.
struct RemoteAside<'a> {
    store: &'a dyn SegmentStore,
    local: &'a HashSet<SegId>,
    aside: std::sync::Mutex<Vec<(SegId, lunix_format::segment::FooterBody)>>,
}

impl SegmentFooters for RemoteAside<'_> {
    fn has_remote_tier(&self) -> bool {
        true
    }

    fn segment_footer(&self, seg: SegId) -> Result<lunix_format::segment::FooterBody> {
        let fb = self.store.footer(seg)?;
        if self.local.contains(&seg) {
            return Ok(fb);
        }
        let empty = lunix_format::segment::FooterBody {
            entries: Vec::new(),
            ..fb.clone()
        };
        self.aside
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((seg, fb));
        Ok(empty)
    }
}

struct Footers<'a>(&'a dyn SegmentStore);

impl SegmentFooters for Footers<'_> {
    fn segment_footer(&self, seg: SegId) -> Result<lunix_format::segment::FooterBody> {
        self.0.footer(seg)
    }
}

/// R4 for a tip above the floor (ADR-31, maintainer decision of 2026-11-13):
/// the chain from the tip back to the floor's height must pass through the
/// commit the floor recorded. The links down to `chain_floor` are already
/// verified; below it the walk continues over commits that may still exist
/// (GC keeps them while a floor needs them, M17).
///
/// * Only a **missing** link (`NotFound`: commits below the tip deleted) is
///   `ForkUnverifiable`, which the operator override may accept.
/// * A commit that is present but does not authenticate, does not decode or
///   does not link (`parent_hash`, `commit_seq`, `epoch`) is positive
///   evidence of another history: `Fork`, never overridable (M12a re-review
///   R2).
/// * A host I/O error is reported as such.
fn check_floor_on_path(
    cfg: &EngineConfig,
    d: &EngineDeps,
    tip: &lunix_iface::chain::Link,
    f: &RollbackFloor,
    volume_hash: &[u8; 32],
) -> std::result::Result<(), OpenError> {
    use lunix_iface::chain::hash_at_floor;
    let fork = || OpenError::Fork {
        tip: f.max_commit_seq,
    };
    match hash_at_floor(
        &*d.commits,
        &*d.commit_codec,
        tip,
        f.max_commit_seq,
        Some(volume_hash),
    ) {
        Ok(hash) if hash != f.tip_hash => Err(fork()),
        Ok(_) => Ok(()),
        Err(cause) => floor_failure(cause, cfg.allow_unverifiable_fork, tip.seq, f),
    }
}

/// What the engine makes of a walk that could not reach the floor's commit
/// (the cause is the pure function's; the mapping is phase 1's):
///
/// * `Missing` is `ForkUnverifiable`, which the operator override accepts;
/// * a commit that is present but bad (`BadCommit`, `BadLink`, `BadGenesis`,
///   and a read that failed with `Corrupt` or `Auth`) is `Fork`, never
///   overridable;
/// * a reader that failed otherwise (host I/O, and the kinds only a remote
///   reader has) is `Store`.
fn floor_failure(
    cause: lunix_iface::chain::FloorCause,
    allow_unverifiable_fork: bool,
    tip: CommitSeq,
    f: &RollbackFloor,
) -> std::result::Result<(), OpenError> {
    use lunix_iface::chain::FloorCause;
    let fork = || OpenError::Fork {
        tip: f.max_commit_seq,
    };
    match cause {
        FloorCause::Missing { source, .. } => {
            if allow_unverifiable_fork {
                tracing::warn!(
                    floor = f.max_commit_seq.0,
                    tip = tip.0,
                    error = %source,
                    "operator override: a commit between the tip and the rollback floor is missing; opening anyway"
                );
                return Ok(());
            }
            Err(OpenError::ForkUnverifiable {
                floor: f.max_commit_seq,
                tip,
                source,
            })
        }
        cause if cause.is_evidence() => {
            tracing::warn!(
                floor = f.max_commit_seq.0,
                tip = tip.0,
                cause = ?cause,
                "a commit between the tip and the rollback floor does not authenticate or link: fork"
            );
            Err(fork())
        }
        FloorCause::Unreadable { source, .. } | FloorCause::BadCommit { source, .. } => {
            Err(OpenError::Store(source))
        }
        FloorCause::BadLink { .. } | FloorCause::BadGenesis => Err(fork()),
    }
}

/// Whether journal damage is the kind `on_journal_damage = refuse` keeps the
/// volume offline for (maintainer decision of 2026-11-14, ADR-4; rule change
/// E1 signed off 2026-11-16): real loss, as the flushed watermark shows it.
///
/// Every record carries the highest `write_seq` a completed group flush had
/// made durable on every lane when it was appended; `Recovered::flushed` is
/// the highest such value any surviving record carries. Every record at or
/// below it was on stable storage before that later record was written, so:
///
/// * a gap at or below the watermark (`gap_at <= flushed`) is a durable record
///   that is gone: refused. Wherever a FLUSH- or FUA-covered record was lost
///   (a torn record, a zeroed block ending a file's scan, a destroyed file
///   header, a damaged mark), the record carrying the watermark lies above it
///   and the merge cannot pass the missing number, so the gap shows it;
/// * a damaged range alone is not: without a gap at or below the watermark
///   every number above the floor is held by a valid record elsewhere, so the
///   range held only numbers at or below the floor (covered by the commit) or
///   no record at all (M12b E1: a crash tearing a record at or below the cut,
///   with a later record of its lane surviving, kept every later `refuse` open
///   offline once the watermark passed it);
/// * a `write_seq` found twice is never crash residue (an earlier wipe did not
///   happen): refused at any watermark;
/// * everything above the watermark is treated as crash residue, whatever its
///   shape: a torn last record, a gap across lanes (one lane's record still in
///   its open batch at a kill), a torn batch followed by a later batch of the
///   same lane (two batches in flight). It is logged at warn and wiped, with
///   every record after the first gap.
///
/// A completed flush is witnessed only by a record appended after it
/// completed; the journal writes a mark (a record of its own that changes no
/// block) when no later flush made such a record durable within its idle
/// delay, so every flush gets a witness (review M2, 2026-11-14). The window
/// that remains is a crash within that delay: the last flush is then
/// unwitnessed, and medium damage to its records reads as residue and is
/// wiped with every record after it. A crash alone cannot damage them.
fn refuse_worthy(rec: &lunix_iface::journal::Recovered) -> bool {
    rec.duplicate.is_some() || rec.gap_at.is_some_and(|g| g <= rec.flushed)
}

/// The newest FULL at or below the chain tip `commit` (at `seq`): the tip
/// itself, or the first FULL below the EPOCH and CONFIG commits that sit above
/// it. Those two kinds change neither the map nor the journal's cut; any other
/// kind between the tip and the FULL is refused.
fn newest_full(
    d: &EngineDeps,
    tip: Commit,
    tip_seq: CommitSeq,
) -> std::result::Result<Full, OpenError> {
    let mut commit = tip;
    let mut seq = tip_seq;
    loop {
        match commit {
            Commit::Full(f) => return Ok(f),
            Commit::Epoch(_) | Commit::Config(_) => {}
            Commit::Delta(_) | Commit::Transfer(_) => {
                return Err(OpenError::UnsupportedCommit {
                    seq,
                    kind: commit.kind(),
                })
            }
        }
        let Some(below) = seq.0.checked_sub(1) else {
            return Err(OpenError::NoFullInWindow { tip: tip_seq });
        };
        seq = CommitSeq(below);
        let broken = |source| OpenError::BrokenChain {
            tip: tip_seq,
            source,
        };
        let bytes = d.commits.get(seq).map_err(broken)?;
        commit = d.commit_codec.open_commit(seq, &bytes).map_err(broken)?;
    }
}

/// The newest CONFIG commit at or below the chain tip, `None` when the chain
/// holds none. The retained window is looked at first; a CONFIG below
/// `chain_floor` is found by listing the store and opening downwards (holes
/// are legal there: GC deletes below the floor, and keeps the newest CONFIG,
/// FZ7). A commit that does not open ends the open: a CONFIG that cannot be
/// read must not read as "no CONFIG" (S-5).
fn newest_config(
    d: &EngineDeps,
    retained: &[Commit],
    chain_floor: CommitSeq,
) -> std::result::Result<Option<lunix_format::commit::ConfigCommit>, OpenError> {
    if let Some(c) = retained.iter().rev().find_map(|c| match c {
        Commit::Config(c) => Some(c),
        _ => None,
    }) {
        return Ok(Some(c.clone()));
    }
    let below: Vec<_> = d
        .commits
        .list()?
        .into_iter()
        .filter(|i| i.seq < chain_floor)
        .collect();
    for info in below.iter().rev() {
        let bytes = d.commits.get(info.seq)?;
        if let Commit::Config(c) = d.commit_codec.open_commit(info.seq, &bytes)? {
            return Ok(Some(c));
        }
    }
    Ok(None)
}

/// Whether `config` names a backend (`!detached` with at least one backend).
fn names_backend(config: &lunix_format::commit::ConfigCommit) -> bool {
    !config.detached && !config.backends.is_empty()
}

/// Step 5a: re-derives the lazy state of an index that lost it. The runs come
/// from the newest FULL **at or below the rollback floor** (the floor is the
/// bucket's verified tip, so every run that FULL names is in the bucket); a
/// FULL above it may name a run only this host ever held. The segments come from
/// the local window. A superset of either is safe, so nothing is subtracted
/// here: the index leaves out what it has installed.
///
/// With no such FULL a state that cannot be re-derived must not be guessed: when
/// any retained FULL names a run the open fails, otherwise there is nothing
/// to fetch.
fn reinstate_lazy_state(
    d: &EngineDeps,
    retained: &[Commit],
    tip_seq: CommitSeq,
    chain_floor: CommitSeq,
    floor: Option<&RollbackFloor>,
    segs: &[SegId],
) -> std::result::Result<(), OpenError> {
    let verified = floor.map(|f| f.max_commit_seq);
    let candidate = retained.iter().rev().find_map(|c| match c {
        Commit::Full(f) if verified.is_some_and(|v| f.common.commit_seq <= v) => Some(f),
        _ => None,
    });
    // A backlog deeper than the window leaves every retained FULL above the
    // floor; the commits below the window are kept for the floor, so walk the
    // commit store down from the floor to the first FULL (a commit that does
    // not open ends the open).
    let older = match (candidate, verified) {
        (None, Some(v)) => {
            let mut below: Vec<_> = d
                .commits
                .list()?
                .into_iter()
                .filter(|i| i.seq <= v)
                .collect();
            below.sort_unstable_by_key(|i| std::cmp::Reverse(i.seq));
            let mut found = None;
            for info in below {
                let bytes = d.commits.get(info.seq)?;
                if let Commit::Full(f) = d.commit_codec.open_commit(info.seq, &bytes)? {
                    found = Some(f);
                    break;
                }
            }
            found
        }
        _ => None,
    };
    let pending: Vec<_> = match candidate.or(older.as_ref()) {
        Some(f) => f.index_packs.clone(),
        None => {
            let names_runs = retained
                .iter()
                .any(|c| matches!(c, Commit::Full(f) if !f.index_packs.is_empty()));
            if names_runs {
                return Err(OpenError::Config(
                    "the index lost its state and no FULL at or below the rollback floor names its runs",
                ));
            }
            Vec::new()
        }
    };
    tracing::warn!(
        tip = tip_seq.0,
        chain_floor = chain_floor.0,
        runs = pending.len(),
        segments = segs.len(),
        "the index lost its lazy state: re-derived from the chain"
    );
    d.index.ensure_pending(&pending, segs)?;
    Ok(())
}

pub(crate) fn recover(
    cfg: &EngineConfig,
    d: &EngineDeps,
    points: &Points,
) -> std::result::Result<Recovered, OpenError> {
    let cs = u64::from(cfg.chunk_size);
    // 1. The chain tip and the retained chain, authenticated; no fallback.
    // The chain tip is the newest commit of any kind (an EPOCH or CONFIG
    // commit may sit above the newest FULL); `tip` is that FULL.
    let volume_hash = d.commit_codec.object_hash(&d.dir.volume_bytes()?);
    let tip_seq = d.commits.tip()?.ok_or(OpenError::NoCommit)?;
    let tip_bytes = d.commits.get(tip_seq)?;
    let chain_commit = d
        .commit_codec
        .open_commit(tip_seq, &tip_bytes)
        .map_err(|source| OpenError::TipUnauthenticated {
            tip: tip_seq,
            source,
        })?;
    let chain_common = *chain_commit.common();
    let tip = newest_full(d, chain_commit, tip_seq)?;
    if !tip.size.is_multiple_of(cs) {
        return Err(OpenError::Config(
            "volume size is not a multiple of the chunk size",
        ));
    }
    let tip_hash = d.commit_codec.object_hash(&tip_bytes);
    d.commit_codec
        .verify_chain(&*d.commits, tip_seq, tip.chain_floor, &volume_hash)
        .map_err(|source| OpenError::BrokenChain {
            tip: tip_seq,
            source,
        })?;
    points.hit("engine.recover.verified")?;
    lunix_iface::crashpoint!("engine.recover.verified");

    // 2. R4: the rollback floor, before anything changes.
    let floor = d.floor.load()?;
    let mut behind = None;
    if let Some(f) = &floor {
        if tip_seq < f.max_commit_seq {
            // M-1: the attach raised the floor to the bucket's verified tip
            // before this open (M5 `raise_pins`), and a crash between the
            // EPOCH's PUT and its local install left the chain a commit short.
            // A held open with a backend takes the missing commits through
            // `adopt`, which compares the hash at the floor's height; any
            // other open is a rollback.
            if !(cfg.start_held && d.authority.epoch() != lunix_format::Epoch(0)) {
                return Err(OpenError::Rollback {
                    floor: f.max_commit_seq,
                    tip: tip_seq,
                });
            }
            behind = Some(*f);
        }
        if tip_seq == f.max_commit_seq && f.tip_hash != tip_hash {
            return Err(OpenError::Fork { tip: tip_seq });
        }
        if tip_seq > f.max_commit_seq {
            let link = lunix_iface::chain::Link {
                seq: tip_seq,
                common: chain_common,
                hash: tip_hash,
            };
            check_floor_on_path(cfg, d, &link, f, &volume_hash)?;
        }
    }

    // 3. What the retained chain names.
    let mut retained = Vec::new();
    for s in tip.chain_floor.0..=tip_seq.0 {
        let seq = CommitSeq(s);
        let bytes = d.commits.get(seq)?;
        retained.push(d.commit_codec.open_commit(seq, &bytes)?);
    }
    // FZ6, before anything is swept or written: a volume whose newest CONFIG
    // names a backend is opened with a lease or not at all.
    let newest_config = newest_config(d, &retained, tip.chain_floor)?;
    if d.authority.epoch() == lunix_format::Epoch(0) {
        if let Some(config) = newest_config.as_ref().filter(|c| names_backend(c)) {
            return Err(OpenError::BackendWithoutAuthority {
                config: config.common.commit_seq,
            });
        }
    }
    // S-4, after the check above (N-1): a backend volume opened without a
    // lease says `BackendWithoutAuthority`, which is the useful answer; the
    // epoch checks follow, still before anything is swept or written.
    let authority = d.authority.epoch();
    if authority < chain_common.epoch
        || (authority != lunix_format::Epoch(0) && authority == chain_common.epoch)
    {
        return Err(OpenError::StaleEpoch {
            authority,
            chain_tip: chain_common.epoch,
        });
    }

    let mut named_segments: HashSet<SegId> = HashSet::new();
    let mut named_packs = HashSet::new();
    for c in &retained {
        if let Commit::Full(f) = c {
            named_segments.extend(f.new_segments.iter().copied());
            named_packs.extend(f.map_packs.iter().copied());
            named_packs.extend(f.map_root.pack);
        }
    }
    let mark = high_water(&retained);

    // 4. The orphan sweep (N2), then the allocator floor (D17).
    let checkpoint = d.checkpoint.load().unwrap_or_else(|e| {
        tracing::warn!(error = %e, "checkpoint unreadable; ignored");
        None
    });
    let sweep = d.dir.sweep_orphans(&SweepRequest {
        high_water_mark: mark,
        named_segments: &named_segments,
        named_packs: &named_packs,
    })?;
    let ids = d.dir.ids();
    ids.observe(mark);
    ids.observe(sweep.highest_id_before);
    if let Some(c) = &checkpoint {
        ids.observe(c.id_high);
    }
    // G27: every id of this attach is above every id of every older epoch,
    // whichever tip a restart adopted (the epoch is the lease's, not the
    // tip's). The observed value counts as taken, so the first id is
    // `(epoch << 40) | 2`; `| 1` keeps the counter part non-zero.
    let epoch = d.authority.epoch();
    if epoch.0 != 0 {
        ids.observe((epoch.0 << 40) | 1);
    }
    if !sweep.deleted_segments.is_empty() || !sweep.deleted_packs.is_empty() {
        tracing::info!(
            segments = sweep.deleted_segments.len(),
            packs = sweep.deleted_packs.len(),
            "orphans above the tip swept"
        );
    }
    points.hit("engine.recover.swept")?;
    lunix_iface::crashpoint!("engine.recover.swept");

    // 5. The index catch-up from the segments the chain names.
    let mut segs: Vec<SegId> = named_segments.iter().copied().collect();
    segs.sort_unstable();
    let remote_tier = d.segments.has_remote_tier();
    // 5a. Lost state (M3.3, R1). Only when the index says it lost its lazy
    // state (a damaged or missing manifest) and the segments live in a bucket
    // as well. On an ordinary restart this does nothing: the engine persists
    // the index after the FULL is durable and `persist` ends with a merge, so
    // runs the tip FULL names are normally merged away, which is no loss.
    // Lost state is what the index reports (`fell_back`, an undecodable
    // manifest), or no run at all while a FULL names some (no manifest).
    if remote_tier {
        let names_runs = retained
            .iter()
            .any(|c| matches!(c, Commit::Full(f) if !f.index_packs.is_empty()));
        if d.index.lost_state() || (names_runs && d.index.runs()?.is_empty()) {
            reinstate_lazy_state(
                d,
                &retained,
                tip_seq,
                tip.chain_floor,
                floor.as_ref(),
                &segs,
            )?;
        }
    }
    // 5b. Catch-up by the index's mode, exhaustive: a new mode must choose.
    // A remote tier means "not on this disk" is not "does not exist": no
    // existence pass, no retire, and a footer that is not found is an error
    // (G16), never a dropped entry. A lazy index also skips every footer that
    // is not on this disk (they are the warmer's, one batch at a time).
    let catch_up = match d.index.mode() {
        IndexMode::Complete if remote_tier => {
            // "Verified means the bytes are on this disk": a segment that is
            // not is indexed through `absorb` (a run, so a `Hinted` entry),
            // never as a memtable hit. The adapter hands `catch_up_local` an
            // empty footer for such a segment and keeps the real one.
            let local: HashSet<SegId> = d
                .segments
                .list_local()?
                .into_iter()
                .map(|s| s.seg)
                .collect();
            let footers = RemoteAside {
                store: &*d.segments,
                local: &local,
                aside: std::sync::Mutex::new(Vec::new()),
            };
            let report = d.index.catch_up_local(&segs, &footers)?;
            let aside = footers
                .aside
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for batch in aside.chunks(lunix_iface::index::ABSORB_MAX_FOOTERS) {
                d.index.absorb(batch)?;
            }
            report
        }
        IndexMode::Complete => d.index.catch_up(&segs, &Footers(&*d.segments))?,
        IndexMode::Lazy => {
            let local: HashSet<SegId> = d
                .segments
                .list_local()?
                .into_iter()
                .map(|s| s.seg)
                .collect();
            let own: Vec<SegId> = segs.iter().copied().filter(|s| local.contains(s)).collect();
            d.index.catch_up_local(&own, &Footers(&*d.segments))?
        }
    };
    // Persisted now (N13, M12b F2): every segment it covers is named by a
    // retained FULL, and an idle volume may not cut before that FULL leaves
    // the retained window (or before the next crash). A failure is retried
    // by the first cut, which writes nothing until it succeeds.
    let upto_seg = segs.last().copied();
    let mut index_unpersisted = false;
    if catch_up.inserted > 0 {
        if let Some(upto) = upto_seg {
            if let Err(e) = d.index.persist(upto) {
                tracing::warn!(error = %e, inserted = catch_up.inserted, "index catch-up not persisted; the first commit retries it");
                index_unpersisted = true;
            }
        }
    }
    points.hit("engine.recover.caught_up")?;
    lunix_iface::crashpoint!("engine.recover.caught_up");

    // 6. The map, the checkpoint hint, the journal and the overlay.
    let map = d.maps.open(&tip.map_root, tip.size / cs)?;
    let hint = checkpoint.filter(|c| c.last_commit_seq <= tip_seq.0);
    // A checkpoint whose stats are not exactly `EngineStats::SLOTS` long is
    // not used at all (it is a hint, never authoritative).
    let (hint, stats) = match hint {
        Some(c) => match EngineStats::from_slots(&c.stats) {
            Ok(s) => (Some(c), Some(s)),
            Err(e) => {
                tracing::warn!(error = %e, "checkpoint stats malformed; checkpoint ignored");
                (None, None)
            }
        },
        None => (None, None),
    };
    let checkpoint_used = hint.is_some();
    let rec = d.journal.recover(hint.as_ref(), tip.cut_seq)?;
    if rec.ignored_after_gap.is_some() || !rec.damaged.is_empty() {
        // Logged before any lane opens: the first open_lane wipes them.
        tracing::warn!(
            ignored_after_gap = ?rec.ignored_after_gap,
            gap_at = ?rec.gap_at,
            duplicate = ?rec.duplicate,
            damaged = ?rec.damaged,
            flushed = rec.flushed.0,
            "journal recovery stopped at a gap or skipped damage"
        );
        if cfg.on_journal_damage == OnJournalDamage::Refuse && refuse_worthy(&rec) {
            return Err(OpenError::JournalDamage);
        }
        if !refuse_worthy(&rec) {
            tracing::warn!(
                flushed = rec.flushed.0,
                "no write_seq at or below the flushed watermark is missing: treated as crash residue (damaged ranges hold records at or below the cut or none; a gap lies above the watermark); wiped"
            );
        }
    }
    let mut journal_charged = 0u64;
    let mut journal_charges = Vec::with_capacity(rec.records.len());
    let mut last_hole = 0u64;
    for r in &rec.records {
        let range = BlockRange {
            lba: r.record.lba,
            blocks: u64::from(r.record.blocks),
        };
        match r.record.kind {
            RecordKind::Write => d.overlay.insert_write(range, r.loc, r.record.write_seq),
            RecordKind::Hole => {
                last_hole = last_hole.max(r.record.write_seq.0);
                d.overlay.insert_hole(range, r.record.write_seq);
            }
            // The journal keeps marks out of `records`; one that slipped in
            // changes no block and is not the engine's to charge.
            RecordKind::Mark => continue,
        }
        let bytes = record_bytes(r.record.kind, r.record.blocks);
        journal_charged += bytes;
        journal_charges.push((r.record.write_seq.0, bytes));
    }
    points.hit("engine.recover.journal")?;
    lunix_iface::crashpoint!("engine.recover.journal");

    // 7. The floor follows the verified tip (raise-only).
    let first_attach = floor.is_none();
    if first_attach {
        tracing::info!("no rollback floor on this host: rollback of earlier history cannot be detected; recording one now");
    }
    // With a backend (FZ6) the floor is the publisher's and the attach's: it
    // lags the local tip by the unpublished commits, and raising it here would
    // make the next restart a `Rollback`.
    if FloorMode::of(&*d.authority) == FloorMode::AtCommit
        && floor.is_none_or(|f| f.max_commit_seq < tip_seq)
    {
        d.floor.raise(&RollbackFloor {
            max_commit_seq: tip_seq,
            tip_hash,
        })?;
    }
    points.hit("engine.recover.floor")?;
    lunix_iface::crashpoint!("engine.recover.floor");

    // 8. The ledger: what exists on disk, and the journal records kept.
    // What is on this disk: a store with a remote tier lists more in `list`
    // (segments only the bucket holds), and those bytes are not ours to charge.
    let seg_bytes: u64 = d.segments.list_local()?.iter().map(|s| s.size_bytes).sum();
    let pack_bytes: u64 = d.packs.list_packs()?.iter().map(|p| p.size_bytes).sum();
    let commit_bytes: u64 = d.commits.list()?.iter().map(|c| c.size_bytes).sum();
    let index_charged: u64 = d.index.all_runs()?.iter().map(|r| r.size_bytes).sum();
    for (kind, bytes) in [
        (SpaceKind::Segments, seg_bytes),
        (SpaceKind::Map, pack_bytes),
        (SpaceKind::Commits, commit_bytes),
        (SpaceKind::Index, index_charged),
        (SpaceKind::JournalReserved, journal_charged),
    ] {
        if bytes > 0 {
            d.space.charge(kind, bytes)?;
        }
    }
    let report = RecoveryReport {
        tip: tip.common.commit_seq,
        chain_tip: tip_seq,
        cut_seq: tip.cut_seq,
        chain_floor: tip.chain_floor,
        replayed: rec.records.len(),
        next_seq: rec.next_seq,
        ignored_after_gap: rec.ignored_after_gap,
        gap_at: rec.gap_at,
        duplicate: rec.duplicate,
        damaged: rec.damaged,
        flushed: rec.flushed,
        first_attach,
        sweep,
        catch_up,
        checkpoint_used,
    };
    Ok(Recovered {
        tip,
        chain_tip: ChainTip {
            seq: tip_seq,
            hash: tip_hash,
            epoch: chain_common.epoch,
            created_at: chain_common.created_at,
        },
        retained,
        newest_config: newest_config.map(|c| c.common.commit_seq),
        behind,
        map,
        stats,
        report,
        journal_charged,
        journal_charges,
        last_hole,
        upto_seg,
        index_unpersisted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunix_iface::chain::FloorCause;
    use lunix_iface::journal::{LaneId, Recovered};
    use lunix_iface::{Error, ErrorKind};

    fn floor(seq: u64) -> RollbackFloor {
        RollbackFloor {
            max_commit_seq: CommitSeq(seq),
            tip_hash: [1; 32],
        }
    }

    fn io() -> Error {
        Error::Io(std::io::Error::other("host"))
    }

    /// Review M2: the engine's mapping of every cause the pure walk reports.
    #[test]
    fn each_floor_cause_keeps_its_phase_1_verdict() {
        let at = |seq| CommitSeq(seq);
        let f = floor(2);
        let go = |cause, allow| floor_failure(cause, allow, at(9), &f);
        // Missing: unverifiable, and only this one yields to the override.
        let missing = || FloorCause::Missing {
            seq: at(3),
            source: Error::not_found("commit"),
        };
        assert!(matches!(
            go(missing(), false),
            Err(OpenError::ForkUnverifiable { floor, tip, .. }) if floor == at(2) && tip == at(9)
        ));
        assert!(go(missing(), true).is_ok());
        // Present but bad: Fork, never overridable.
        let bad_commit = |source| FloorCause::BadCommit { seq: at(3), source };
        for allow in [false, true] {
            assert!(matches!(
                go(bad_commit(Error::Auth { what: "commit" }), allow),
                Err(OpenError::Fork { .. })
            ));
            assert!(matches!(
                go(
                    bad_commit(Error::Corrupt {
                        what: "commit",
                        detail: "bad"
                    }),
                    allow
                ),
                Err(OpenError::Fork { .. })
            ));
            assert!(matches!(
                go(FloorCause::BadLink { seq: at(3) }, allow),
                Err(OpenError::Fork { .. })
            ));
            assert!(matches!(
                go(FloorCause::BadGenesis, allow),
                Err(OpenError::Fork { .. })
            ));
            // A read that failed with bad bytes is evidence (as in phase 1).
            assert!(matches!(
                go(
                    FloorCause::Unreadable {
                        seq: at(3),
                        source: Error::Corrupt {
                            what: "commit",
                            detail: "short"
                        }
                    },
                    allow
                ),
                Err(OpenError::Fork { .. })
            ));
        }
        // A reader failure is a store error, never a fork (host I/O; and the
        // kinds a remote reader adds).
        for source in [
            io(),
            Error::Refused { why: "denied" },
            Error::Busy { what: "x" },
        ] {
            let kind = source.kind();
            let r = go(FloorCause::Unreadable { seq: at(3), source }, false);
            assert!(matches!(r, Err(OpenError::Store(_))), "{kind:?}: {r:?}");
        }
        assert_eq!(io().kind(), ErrorKind::Io);
    }

    fn rec(damaged: Vec<DamagedRange>, gap: bool, flushed: u64) -> Recovered {
        Recovered {
            records: Vec::new(),
            next_seq: WriteSeq(3),
            ignored_after_gap: gap.then_some(WriteSeqRange {
                first: WriteSeq(4),
                last: WriteSeq(4),
            }),
            gap_at: gap.then_some(WriteSeq(3)),
            damaged,
            flushed: WriteSeq(flushed),
            duplicate: None,
        }
    }

    fn dmg(next: Option<u64>) -> DamagedRange {
        DamagedRange {
            lane: LaneId(0),
            ordinal: 1,
            start: 8192,
            end: 12288,
            prev_seq: WriteSeq(2),
            next_seq: next.map(WriteSeq),
        }
    }

    #[test]
    fn only_loss_at_or_below_the_watermark_is_refused() {
        // Above the watermark (2): residue, whatever the shape.
        assert!(!refuse_worthy(&rec(vec![dmg(None)], false, 2)), "torn tail");
        assert!(
            !refuse_worthy(&rec(vec![dmg(Some(4))], false, 2)),
            "two batches in flight"
        );
        assert!(
            !refuse_worthy(&rec(Vec::new(), true, 2)),
            "a gap across lanes"
        );
        assert!(!refuse_worthy(&rec(Vec::new(), false, 0)), "clean");
        // At or below it: real loss.
        assert!(
            refuse_worthy(&rec(Vec::new(), true, 3)),
            "gap at the watermark"
        );
        // A damaged range without a missing number holds nothing durable
        // (E1): its numbers are at or below the floor or held elsewhere.
        assert!(
            !refuse_worthy(&rec(vec![dmg(Some(4))], false, 4)),
            "damage below the watermark, no gap"
        );
        assert!(
            refuse_worthy(&rec(vec![dmg(None)], true, 5)),
            "a durable record gone"
        );
        // A duplicate number is never residue, at any watermark.
        let mut dup = rec(Vec::new(), true, 0);
        dup.duplicate = Some(WriteSeq(2));
        assert!(refuse_worthy(&dup), "duplicate above the watermark");
    }
}
