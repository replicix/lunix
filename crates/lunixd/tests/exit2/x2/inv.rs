//! The global invariants of X2 (plan 02, "X2"): checked after every scenario
//! from the bucket's objects and the op log, and the "no silent heal" counters
//! of M5. Every check returns the violations it found, so that a negative
//! control can hand it a damaged bucket and demand a non-empty answer.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use lunix_crypto::meta::MetaSuite;
use lunix_format::commit::Commit;
use lunix_format::CommitSeq;
use lunix_fsck::{BucketOptions, Credentials, Severity};
use lunix_iface::crypto::CommitCodec;
use lunix_s3fault::{OpKind, OpRecord};
use lunixd::bucket::{BackendFactory as _, BackendKind};
use lunixd::stack::BackendAttached;
use lunixd::testsupport::{HostId, KeyKind, TestBucket};

use super::world::{World, URL};

/// Invariant checks run in this process (printed and asserted by the cell).
pub static CHECKS: AtomicU64 = AtomicU64::new(0);

/// The warning codes `fsck --bucket --deep` may print in a scenario: RC6's
/// objects no root names and nothing condemns (a zombie's late write, a
/// takeover's leftovers). Anything else of severity warning or above is a
/// finding of the cell.
pub const ALLOWED_WARNINGS: &[&str] = &[lunix_fsck::code::BUCKET_ORPHAN];

/// The bucket as the invariants see it: every object and the op log.
pub struct Snap {
    pub objects: BTreeMap<String, Vec<u8>>,
    pub ops: Vec<OpRecord>,
}

impl Snap {
    pub fn of(bucket: &TestBucket) -> Self {
        Self {
            objects: bucket
                .image()
                .objects()
                .map(|(k, v)| (k.to_owned(), v.to_vec()))
                .collect(),
            ops: bucket.ops(),
        }
    }

    /// The commits stored, by slot.
    pub fn commits(&self) -> BTreeMap<u64, &[u8]> {
        self.objects
            .iter()
            .filter(|(k, _)| KeyKind::of(k) == KeyKind::Commits)
            .filter_map(|(k, v)| {
                let hex = k.rsplit('/').next()?;
                Some((u64::from_str_radix(hex, 16).ok()?, v.as_slice()))
            })
            .collect()
    }
}

/// `(handle name, applied_seq)` of the applied PUTs of each commit slot that
/// stand now: an applied DELETE of the slot forgets the PUTs before it (an
/// operator's rollback of the bucket, a retention pass).
pub fn commit_writers(ops: &[OpRecord]) -> BTreeMap<u64, Vec<(String, u64)>> {
    let mut events: Vec<(u64, bool, u64, String)> = Vec::new();
    for r in ops {
        if KeyKind::of(&r.key) != KeyKind::Commits || !r.applied {
            continue;
        }
        let Some(hex) = r.key.rsplit('/').next() else {
            continue;
        };
        let (Ok(seq), Some(at)) = (u64::from_str_radix(hex, 16), r.applied_seq) else {
            continue;
        };
        match r.kind {
            OpKind::Put => events.push((at, true, seq, r.handle.to_string())),
            OpKind::Delete => events.push((at, false, seq, String::new())),
            _ => {}
        }
    }
    for r in ops {
        if r.kind == OpKind::DeleteBatch && r.applied {
            for (i, k) in r.applied_keys.iter().enumerate() {
                if KeyKind::of(k) != KeyKind::Commits {
                    continue;
                }
                let (Some(hex), Some(at)) = (k.rsplit('/').next(), r.applied_seq) else {
                    continue;
                };
                if let Ok(seq) = u64::from_str_radix(hex, 16) {
                    events.push((
                        at + u64::try_from(i).unwrap_or(0),
                        false,
                        seq,
                        String::new(),
                    ));
                }
            }
        }
    }
    events.sort_by_key(|e| e.0);
    let mut out: BTreeMap<u64, Vec<(String, u64)>> = BTreeMap::new();
    for (at, put, seq, handle) in events {
        if put {
            out.entry(seq).or_default().push((handle, at));
        } else {
            out.remove(&seq);
        }
    }
    out
}

/// The chain from the tip: every commit authenticates, the slots are
/// contiguous, each parent hash is the hash of the stored parent, epochs never
/// decrease, each slot has exactly one writer in the log, and each epoch has
/// one EPOCH commit at most.
pub fn chain(snap: &Snap, meta: &MetaSuite) -> Vec<String> {
    chain_with(snap, meta, ChainMode::Strict)
}

/// What [`chain_with`] may assume of the bucket.
#[allow(
    dead_code,
    reason = "AfterGc is the X1-A cell's; the X2 test includes this file without it"
)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChainMode {
    /// Every slot from the lowest to the tip is present, with exactly one
    /// writer in the op log (the X2 cells: no GC, a log of every request).
    Strict,
    /// The op log did not survive (killed processes) and the remote GC may
    /// have run: every slot from GC's retained floor ([`GcFloors::keep`]) to
    /// the tip is present (GC deletes commits only below it, N24); the ones
    /// below may be gone; no writer is checked.
    AfterGc,
}

/// The two floors a bucket's newest FULL gives (N24), read from the bucket.
#[allow(
    dead_code,
    reason = "the X1-A cell's; the X2 test includes this file without it"
)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GcFloors {
    /// The newest authenticating FULL's `chain_floor`: the chain the volume
    /// itself verifies.
    pub floor: u64,
    /// GC's retained floor: the lowest `chain_floor` any FULL from `floor`
    /// up to the tip records (`lunix_gc::mark::keep_floor`). The collector
    /// deletes a commit only below it, so every slot from here to the tip
    /// stays, the retained FULLs below `floor` included.
    pub keep: u64,
}

/// [`GcFloors`] of `commits` (`None`: no FULL authenticates).
#[allow(
    dead_code,
    reason = "the X1-A cell's; the X2 test includes this file without it"
)]
pub fn gc_floors(commits: &BTreeMap<u64, &[u8]>, meta: &MetaSuite) -> Option<GcFloors> {
    let fulls: Vec<(u64, u64)> = commits
        .iter()
        .filter_map(
            |(seq, bytes)| match meta.open_commit(CommitSeq(*seq), bytes) {
                Ok(Commit::Full(f)) => Some((*seq, f.chain_floor.0)),
                _ => None,
            },
        )
        .collect();
    let floor = fulls.last()?.1;
    let keep = fulls
        .iter()
        .filter(|(seq, _)| *seq >= floor)
        .map(|(_, cf)| *cf)
        .min()
        .unwrap_or(floor)
        .min(floor);
    Some(GcFloors { floor, keep })
}

/// The slots missing between the lowest stored one and the tip, with the
/// floors: what a replay prints (every missing slot must be below `keep`).
#[allow(
    dead_code,
    reason = "the X1-A cell's; the X2 test includes this file without it"
)]
pub fn gc_gaps(snap: &Snap, meta: &MetaSuite) -> Option<(GcFloors, Vec<u64>)> {
    let commits = snap.commits();
    let lo = *commits.first_key_value()?.0;
    let tip = *commits.last_key_value()?.0;
    let floors = gc_floors(&commits, meta)?;
    let missing = (lo..=tip).filter(|s| !commits.contains_key(s)).collect();
    Some((floors, missing))
}

/// As [`chain`], for the bucket `mode` describes (the X1-A cell's is
/// [`ChainMode::AfterGc`]).
pub fn chain_with(snap: &Snap, meta: &MetaSuite, mode: ChainMode) -> Vec<String> {
    let check_writers = mode == ChainMode::Strict;
    CHECKS.fetch_add(1, Ordering::SeqCst);
    let mut bad = Vec::new();
    let commits = snap.commits();
    let (Some((&lo, _)), Some((&tip, _))) = (commits.first_key_value(), commits.last_key_value())
    else {
        return vec!["the bucket holds no commit".to_owned()];
    };
    let writers = commit_writers(&snap.ops);
    let mut last_epoch = 0u64;
    let mut epoch_commits: BTreeMap<u64, u32> = BTreeMap::new();
    let mut prev: Option<&[u8]> = None;
    // The slots below GC's retained floor are GC's to delete; from there to
    // the tip nothing is (the retained FULLs below the newest FULL's floor
    // included).
    let keep = match mode {
        ChainMode::Strict => lo,
        ChainMode::AfterGc => gc_floors(&commits, meta).map_or(lo, |f| f.keep.max(lo)),
    };
    for seq in lo..=tip {
        let Some(bytes) = commits.get(&seq) else {
            if seq < keep {
                prev = None;
                continue;
            }
            bad.push(format!(
                "slot {seq} is missing between {lo} and the tip {tip} (GC's retained floor is {keep})"
            ));
            prev = None;
            continue;
        };
        match meta.open_commit(CommitSeq(seq), bytes) {
            Ok(c) => {
                let common = c.common();
                if common.epoch.0 < last_epoch {
                    bad.push(format!(
                        "the epoch fell from {last_epoch} to {} at slot {seq}",
                        common.epoch.0
                    ));
                }
                last_epoch = last_epoch.max(common.epoch.0);
                if matches!(c, Commit::Epoch(_)) {
                    *epoch_commits.entry(common.epoch.0).or_default() += 1;
                }
                if let Some(p) = prev {
                    if common.parent_hash != meta.object_hash(p) {
                        bad.push(format!(
                            "slot {seq}: the parent hash is not the stored parent's"
                        ));
                    }
                }
            }
            Err(e) => bad.push(format!("slot {seq} does not authenticate: {e}")),
        }
        prev = Some(bytes);
        if !check_writers {
            continue;
        }
        match writers.get(&seq).map_or(0, Vec::len) {
            1 => {}
            0 => bad.push(format!(
                "slot {seq} is stored but no applied PUT of it is in the log"
            )),
            n => bad.push(format!("slot {seq} was written {n} times")),
        }
    }
    for (e, n) in epoch_commits {
        if n > 1 {
            bad.push(format!("epoch {e} has {n} EPOCH commits"));
        }
    }
    bad
}

/// Every object the log shows was PUT and later removed was removed by an
/// applied DELETE in the log; and an object `before` held that is gone now has
/// one. (A removal the log does not show is a lost record or an out-of-band
/// delete.)
pub fn removals_accounted(before: &BTreeSet<String>, now: &Snap) -> Vec<String> {
    CHECKS.fetch_add(1, Ordering::SeqCst);
    let mut deleted: BTreeSet<&str> = BTreeSet::new();
    for r in &now.ops {
        match r.kind {
            OpKind::Delete if r.applied => {
                deleted.insert(r.key.as_str());
            }
            OpKind::DeleteBatch if r.applied => {
                deleted.extend(r.applied_keys.iter().map(String::as_str));
            }
            _ => {}
        }
    }
    before
        .iter()
        .filter(|k| !now.objects.contains_key(*k) && !deleted.contains(k.as_str()))
        .map(|k| format!("{k} is gone and no applied DELETE of it is in the log"))
        .collect()
}

/// `zombie` (a host name as the op log names it) wrote no commit after
/// `fence_applied_seq` (the log position of the successor's EPOCH commit).
pub fn zombie_silent(ops: &[OpRecord], zombie: HostId, fence_applied_seq: u64) -> Vec<String> {
    CHECKS.fetch_add(1, Ordering::SeqCst);
    let name = zombie.name();
    commit_writers(ops)
        .into_iter()
        .flat_map(|(seq, ws)| ws.into_iter().map(move |(h, at)| (seq, h, at)))
        .filter(|(_, h, at)| *h == name && *at > fence_applied_seq)
        .map(|(seq, h, at)| {
            format!(
                "{h} wrote slot {seq} (log position {at}) after its fence ({fence_applied_seq})"
            )
        })
        .collect()
}

/// The log position of the applied PUT of commit slot `seq`.
pub fn applied_at(ops: &[OpRecord], seq: u64) -> Option<u64> {
    commit_writers(ops)
        .get(&seq)
        .and_then(|w| w.first())
        .map(|(_, at)| *at)
}

/// `fsck --bucket --deep` over the bucket, no errors, and only the warnings of
/// [`ALLOWED_WARNINGS`]. Returns the findings that break that, and the report
/// text when there are some.
pub fn fsck(w: &World, bucket: &TestBucket) -> Vec<String> {
    fsck_expect(w, bucket, &[])
}

/// As [`fsck`], for a bucket the scenario damaged on purpose: the codes in
/// `expected` must all be reported (the check sees the damage) and are the only
/// errors allowed.
pub fn fsck_expect(w: &World, bucket: &TestBucket, expected: &[&str]) -> Vec<String> {
    let host = bucket.host(super::world::OBSERVER);
    let clock = w.two.clock();
    let backend = host
        .open("main", URL, BackendKind::Data, clock.clone())
        .expect("a client");
    let creds = match w.mode {
        lunix_format::CryptoMode::Plain => Credentials::default(),
        lunix_format::CryptoMode::Integrity => Credentials {
            key_file: Some(w.tv.voldir.join("integrity.key")),
            passphrase: None,
        },
        lunix_format::CryptoMode::Encrypted => Credentials {
            key_file: w.tv.key_file.clone(),
            passphrase: None,
        },
    };
    fsck_backend(&backend, w.tv.uuid, creds, clock.now(), expected)
}

/// `fsck --bucket --deep` through `backend` (a client of the bucket), as
/// [`fsck_expect`]: the part that needs no [`World`].
pub fn fsck_backend(
    backend: &lunix_s3::Backend,
    volume: lunix_format::VolumeUuid,
    creds: Credentials,
    now: lunix_format::TimeMs,
    expected: &[&str],
) -> Vec<String> {
    CHECKS.fetch_add(1, Ordering::SeqCst);
    let opts = BucketOptions {
        deep: true,
        credentials: creds,
        now: Some(now),
        ..BucketOptions::default()
    };
    let report = lunix_fsck::check_bucket(backend, volume, &opts);
    let mut bad: Vec<String> = report
        .findings
        .iter()
        .filter(|f| {
            !expected.contains(&f.code)
                && (f.severity == Severity::Error
                    || (f.severity == Severity::Warning && !ALLOWED_WARNINGS.contains(&f.code)))
        })
        .map(|f| format!("fsck {:?} {}: {}", f.severity, f.code, f.object))
        .collect();
    for code in expected {
        if !report.has(code) {
            bad.push(format!(
                "fsck did not report {code}, the damage the scenario made"
            ));
        }
    }
    if bad.is_empty() {
        assert!(
            report.tip.is_some(),
            "fsck found no tip:\n{}",
            report.render_text()
        );
        Vec::new()
    } else {
        let mut out = bad;
        out.push(report.render_text());
        out
    }
}

/// No silent heal (M5): nothing was un-condemned after a send, the repair
/// queue never ran, no lost-list marker stands, no referenced object was
/// lost.
pub fn no_silent_heal(a: &BackendAttached, what: &str) -> Vec<String> {
    CHECKS.fetch_add(1, Ordering::SeqCst);
    let mut bad = Vec::new();
    let st = lunixd::stack::backend_status(&a.stack).expect("a backend volume");
    let g = &st.remote_gc;
    if g.uncondemned_after_send != 0 {
        bad.push(format!(
            "{what}: uncondemn_after_send = {}",
            g.uncondemned_after_send
        ));
    }
    if g.repair.queued != 0 || g.repair.done != 0 || g.repair.lost != 0 {
        bad.push(format!(
            "{what}: remote_gc.repair = {}/{}/{}",
            g.repair.queued, g.repair.done, g.repair.lost
        ));
    }
    if a.stack.voldir.join("state/gc/lost").exists() {
        bad.push(format!("{what}: state/gc/lost stands"));
    }
    if st.publish.state.contains("ReferencedObjectLost") {
        bad.push(format!(
            "{what}: the publisher stopped with ReferencedObjectLost"
        ));
    }
    bad
}

/// Panics with every violation, naming the scenario.
pub fn require(what: &str, bad: Vec<String>) {
    assert!(
        bad.is_empty(),
        "{what}: {} violation(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// The bucket's tip is at or above the highest one a host confirmed as
/// published (a published commit is never lost).
pub fn tip_not_lost(snap: &Snap, published: u64) -> Vec<String> {
    CHECKS.fetch_add(1, Ordering::SeqCst);
    match snap.commits().keys().next_back() {
        Some(&tip) if tip >= published => Vec::new(),
        Some(&tip) => vec![format!(
            "the bucket's tip {tip} is below the published tip {published}"
        )],
        None => vec![format!(
            "the bucket holds no commit; {published} was published"
        )],
    }
}

/// A takeover by the clock was not early: the taker's own wall clock read
/// `taker_wall_ms` at its acquisition, the lease it took had `deadline_ms`.
pub fn takeover_not_early(
    deadline_ms: u64,
    allowance: std::time::Duration,
    taker_wall_ms: u64,
) -> Vec<String> {
    CHECKS.fetch_add(1, Ordering::SeqCst);
    let earliest = deadline_ms + u64::try_from(allowance.as_millis()).unwrap_or(u64::MAX);
    if taker_wall_ms >= earliest {
        Vec::new()
    } else {
        vec![format!(
            "an early takeover: the taker's clock read {taker_wall_ms} ms, the lease's deadline {deadline_ms} ms plus the allowance is {earliest} ms"
        )]
    }
}

/// `zombie` made no applied mutation after log position `after`, but for the
/// advisory `head` hint (never trusted: a stale one is found and ignored by
/// the tip search, `find_tip_head_stale_low`).
pub fn zombie_mutation_free(ops: &[OpRecord], zombie: HostId, after: u64) -> Vec<String> {
    CHECKS.fetch_add(1, Ordering::SeqCst);
    let name = zombie.name();
    ops.iter()
        .filter(|r| *r.handle == *name && r.kind.is_mutation() && r.applied)
        .filter(|r| !r.key.ends_with("/head"))
        .filter(|r| r.applied_seq.is_some_and(|at| at > after))
        .map(|r| {
            format!(
                "{name} applied {} {} after its fence ({after})",
                r.kind.as_str(),
                r.key
            )
        })
        .collect()
}
