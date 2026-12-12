//! `lunix-fsck --bucket`: a read-only check of a volume's bucket (M15).
//!
//! The check opens the bucket through the blocking [`Backend`] and reads
//! only: `get`, `get_range`, `head` and `list` (see `io`). It never writes to
//! the bucket and never touches a local volume directory (a `local_dir`
//! given in the options is read for `state/pins` and `state/gc/condemned`
//! only). The tier of `lunix-cache` is not used: it needs a slab and a
//! `cache/` directory and would write; the pure parts of the tier (footer and
//! extent verification) and `RemoteCommitStore` are.
//!
//! # What is checked
//!
//! 1. The volume descriptor, the family keyring and the attach check (the
//!    local fsck's own unlock).
//! 2. The chain from the discovered tip to `chain_floor` and R4 as for a first
//!    attach: with no floor given the finding is the note `no_floor`; with one
//!    (`BucketOptions::floor`) a tip below it is `rollback`. `pins.max_epoch`
//!    against the chain's epoch is `epoch_below_pin`; `chain_floor` below the
//!    older of the last `retain_last` FULLs is an error, above it a warning.
//! 3. The lease object through `open_lease_fresh` (`lease_stale`).
//! 4. The **map walk from every retained root**: the FULLs from `chain_floor`
//!    to the tip and the FULLs below it that GC keeps (down to the lowest
//!    `chain_floor` a retained FULL records). Every node and entry is read
//!    from the bucket; every entry resolves to an object of one LIST of
//!    `segments/` with size at least `off + OVH + clen`.
//! 5. Segment and pack footers by ranged GET (R3), the newest FULL's index
//!    runs against their trailer hash, `gc/` evidence objects, and objects
//!    nothing names (`bucket_orphan`).
//! 6. `--deep`: every extent of the containers in use is opened over ranged
//!    GETs (tag, bounded decompression, recomputed id; with every extent
//!    selected also `seg_hash`), paced to `rate`, optionally a sample.
//!
//! # A live volume
//!
//! While the owner's lease is live its GC (`retain_last`) deletes old objects
//! as this check reads. A 404 for an object a retained root names
//! (`commit_missing`, `bucket_missing_object`, `map_node_missing`) is
//! therefore held apart; when any exists and the lease is live the pass is
//! thrown away and run again from tip discovery, at most
//! [`MAX_CLAIM_ROUNDS`] times and not again when the tip did not move (no GC
//! deletes what an unchanged tip names). A retry opens extents (`--deep`) only
//! for the objects the round before held apart. What the last pass still
//! finds missing is an error: the tip it read at names it. Only a loss of an
//! earlier round that the last pass did not reproduce is the warning
//! `bucket_live_race`, and only when the tip advanced since and no longer
//! names the object. With no live lease, no verified chain or no readable
//! clock every such loss is an error.
//!
//! # Not covered
//!
//! Incomplete multipart uploads (not objects), index entries (the walk
//! resolves an entry through its hint only; a stale hint of a root other than
//! the tip is not judged), `heat/`, `dicts/`, snapshots, readers and holds.

mod commits;
mod evidence;
mod footers;
mod io;
mod lease;
mod listing;
mod orphans;
mod policy;
mod runs;
mod walk;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use lunix_crypto::VolumeCrypto;
use lunix_format::gcfile::Condemned;
use lunix_format::local::{LocalPinsFile, Pin, RollbackFloor};
use lunix_format::paths::local as lpath;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::{ObjId, TimeMs, VolumeUuid};
use lunix_s3::Backend;
use lunix_sync::chain::MAX_CLAIM_ROUNDS;

use crate::code;
use crate::report::{Finding, Report, Sink, Stats};
use crate::session::mode_name;
use crate::Credentials;

/// What to check.
#[derive(Debug)]
pub struct BucketOptions {
    /// `--deep`: open extents.
    pub deep: bool,
    /// `--sample N%` of the extents `--deep` opens, 1 to 100.
    pub sample_percent: u8,
    /// Bulk reads are paced to this many bytes a second; `None` is unpaced.
    pub rate_bytes_per_sec: Option<u64>,
    /// Credentials of a keyed volume.
    pub credentials: Credentials,
    /// The volume's `retain_last` (the bucket does not record it): the
    /// expected `chain_floor` is the older of this many FULLs.
    pub retain_last: u32,
    /// The rollback floor of a local copy, for R4.
    pub floor: Option<RollbackFloor>,
    /// `pins.max_epoch` of a local copy.
    pub max_epoch: u64,
    /// `max_keyring_seq` of a local copy.
    pub max_keyring_seq: u64,
    /// The pin of a local copy.
    pub pin: Option<Pin>,
    /// Ids the local GC condemned (`state/gc/condemned`): expected leftovers,
    /// never `bucket_orphan`.
    pub condemned: HashSet<ObjId>,
    /// Where a local `integrity.key` may be (tried after the credentials).
    pub default_key: Option<PathBuf>,
    /// The wall clock for the lease; `None` reads the system clock.
    pub now: Option<TimeMs>,
}

impl Default for BucketOptions {
    fn default() -> Self {
        Self {
            deep: false,
            sample_percent: 100,
            rate_bytes_per_sec: None,
            credentials: Credentials::default(),
            retain_last: 2,
            floor: None,
            max_epoch: 0,
            max_keyring_seq: 0,
            pin: None,
            condemned: HashSet::new(),
            default_key: None,
            now: None,
        }
    }
}

impl BucketOptions {
    /// Takes the floor, `max_epoch`, pin, `max_keyring_seq`, `integrity.key`
    /// and the condemned list of the local volume directory `dir`. Read only;
    /// a file that is absent contributes nothing, one that does not decode is
    /// an error (a floor that cannot be read is never "no floor").
    ///
    /// # Errors
    /// A sentence naming the file that could not be read or decoded.
    pub fn read_local(&mut self, dir: &Path) -> Result<(), String> {
        match std::fs::read(dir.join(lpath::state_pins())) {
            Ok(b) => {
                let f = LocalPinsFile::decode(&b)
                    .map_err(|e| format!("state/pins of the local volume is rejected: {e}"))?;
                self.floor = f.floor;
                self.max_epoch = f.pins.max_epoch;
                self.max_keyring_seq = f.pins.max_keyring_seq;
                self.pin = f.pins.pin;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot read state/pins of the local volume: {e}")),
        }
        match std::fs::read(dir.join(lpath::state_gc_condemned())) {
            Ok(b) => {
                let c = Condemned::decode(&b)
                    .map_err(|e| format!("state/gc/condemned of the local volume: {e}"))?;
                self.condemned = crate::gc::condemned_ids(&c);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "cannot read state/gc/condemned of the local volume: {e}"
                ))
            }
        }
        self.default_key = Some(dir.join(lpath::integrity_key()));
        Ok(())
    }
}

/// Findings of 404s a live owner's GC can cause.
fn is_race(code: &str) -> bool {
    code == code::COMMIT_MISSING
        || code == code::BUCKET_MISSING_OBJECT
        || code == code::MAP_NODE_MISSING
}

/// What one pass collects.
#[derive(Default)]
struct Out {
    sink: Sink,
    race: Sink,
    /// Findings of the `--deep` scan (kept apart: a retry scans only what was
    /// held apart, and the first round's findings for the rest stand).
    deep: Sink,
    stats: Stats,
    uncovered: Vec<String>,
}

impl Out {
    fn push(&mut self, f: Finding) {
        if is_race(f.code) {
            self.race.push(f);
        } else {
            self.sink.push(f);
        }
    }

    fn has_race(&self) -> bool {
        !self.race.findings.is_empty()
    }
}

/// What `--deep` opens in one pass.
#[derive(Clone, Copy)]
enum Scan<'a> {
    /// No extent is opened.
    Off,
    /// Every container whose footer was read.
    All,
    /// Only these objects (a retry re-verifies what was held apart).
    Only(&'a HashSet<String>),
}

impl Scan<'_> {
    fn wants(&self, object: &str) -> bool {
        match self {
            Scan::Off => false,
            Scan::All => true,
            Scan::Only(set) => set.contains(object),
        }
    }
}

/// What a pass learned beyond its findings.
struct Pass {
    out: Out,
    tip: Option<u64>,
    lease_live: bool,
    /// What the pass's tip names (to judge a held-apart object later).
    named: orphans::Named,
}

/// What every check of one run reads from.
struct Ctx<'a> {
    rd: io::Reader<'a>,
    desc: &'a VolumeDescriptor,
    crypto: &'a VolumeCrypto,
    volume_hash: [u8; 32],
    opts: &'a BucketOptions,
}

impl Ctx<'_> {
    fn ovh(&self) -> u32 {
        self.desc.crypto_mode.extent_ovh()
    }
}

/// The wall clock in milliseconds; `None` when it cannot be read (a clock
/// before 1970 or past `u64` milliseconds): never a made-up time.
fn clock_ms(now: Result<Duration, SystemTimeError>) -> Option<TimeMs> {
    now.ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .map(TimeMs)
}

fn now_ms(opts: &BucketOptions) -> Option<TimeMs> {
    opts.now
        .or_else(|| clock_ms(SystemTime::now().duration_since(UNIX_EPOCH)))
}

fn pass(cx: &Ctx<'_>, scan: Scan<'_>) -> Pass {
    let mut out = Out::default();
    let mut tip = None;
    let mut tip_epoch = None;
    let chain = commits::load(cx, &mut out);
    let mut named = orphans::Named::default();
    let mut walked_all = false;
    if let Some(chain) = &chain {
        tip = Some(chain.tip_seq.0);
        tip_epoch = Some(chain.tip_epoch);
        named.add_commits(chain);
    }
    // The lease is read after the chain so that a replayed lease is judged
    // against the chain's epoch; without a chain no epoch is known.
    let lease = lease::read(cx, tip_epoch, now_ms(cx.opts), &mut out);
    let listing = listing::list(cx, &mut out);
    if let (Some(chain), Some(listing)) = (&chain, &listing) {
        let mut footers = footers::Footers::default();
        let walked = walk::run(cx, chain, listing, &mut footers, &mut out);
        walked_all = walked.complete;
        named.add_walk(&walked);
        runs::check(cx, chain, listing, &mut out);
        if !matches!(scan, Scan::Off) {
            let mut deep = Out::default();
            footers::deep(cx, &footers, scan, &mut deep);
            out.stats.extents = out.stats.extents.saturating_add(deep.stats.extents);
            // A 404 in the scan is held apart like any other; the rest is
            // the scan's own.
            for f in deep.race.findings {
                out.race.push(f);
            }
            for f in deep.sink.findings {
                out.deep.push(f);
            }
        }
    }
    if let Some(listing) = &listing {
        let condemned = evidence::check(cx, listing, &mut out);
        if walked_all {
            orphans::report(
                cx,
                listing,
                &named,
                &condemned,
                (tip_epoch, lease.epoch),
                &mut out,
            );
        } else {
            out.uncovered.push(
                "objects nothing names: not judged, the map walk did not complete".to_owned(),
            );
        }
    }
    Pass {
        out,
        tip,
        lease_live: lease.live,
        named,
    }
}

/// One round's held-apart 404s, kept for the final judgment.
struct Held {
    /// The tip the round read at.
    tip: Option<u64>,
    findings: Vec<Finding>,
}

/// A 404 of an object a retained root named is the owner's GC (`bucket_live_race`)
/// only when the tip has advanced since it was read and the new tip no longer
/// names the object. At an unchanged tip, or for an object the tip still
/// names (a commit at or above `chain_floor` included), no GC deletes it:
/// the loss is real whoever holds the lease.
fn excused(
    read_at: Option<u64>,
    now: Option<u64>,
    named_now: &orphans::Named,
    object: &str,
) -> bool {
    match (read_at, now) {
        (Some(then), Some(now)) => now > then && !named_now.names(object),
        _ => false,
    }
}

/// Settles the held-apart findings of the last pass and of the rounds before
/// it into `out.sink`.
fn settle(last: Pass, earlier: Vec<Held>) -> Out {
    let mut out = last.out;
    let live = last.lease_live;
    let race = std::mem::take(&mut out.race);
    let reproduced: HashSet<String> = race.findings.iter().map(|f| f.object.clone()).collect();
    for f in race.findings {
        // Named at the tip this pass read: a real loss.
        out.sink.push(f);
    }
    if !live {
        return out;
    }
    // Findings of earlier rounds that the last pass did not reproduce: the
    // owner's GC, when the tip moved on and no longer names the object.
    for held in earlier {
        for f in held.findings {
            if reproduced.contains(&f.object)
                || !excused(held.tip, last.tip, &last.named, &f.object)
            {
                continue;
            }
            out.sink.push(Finding::new(
                code::BUCKET_LIVE_RACE,
                f.object.clone(),
                format!(
                    "{} while the owner's lease is live; the tip advanced and no longer names the object (the owner's GC): {}",
                    f.code, f.message
                ),
            ));
        }
    }
    out
}

/// Checks the bucket of `volume`. `backend` is the unscoped backend of the
/// bucket (its prefix is the one the volumes live under); the volume's scope
/// is applied here.
///
/// Never panics on a damaged bucket and never returns an error: every failure
/// is a finding. The returned report's exit code is 0 for a clean bucket, 1
/// for warnings only and 2 for errors.
pub fn check_bucket(backend: &Backend, volume: VolumeUuid, opts: &BucketOptions) -> Report {
    let vb = backend.for_volume(&volume);
    let mut head = Out::default();
    let rd = io::Reader::new(&vb, opts.rate_bytes_per_sec);
    let unlocked = policy::open(&rd, volume, opts, &mut head);
    let mut mode = None;
    let (mut final_out, tip, deep) = match &unlocked {
        None => (head, None, opts.deep),
        Some(u) => {
            mode = Some(mode_name(u.desc.crypto_mode));
            let cx = Ctx {
                rd,
                desc: &u.desc,
                crypto: &u.crypto,
                volume_hash: u.volume_hash,
                opts,
            };
            let mut rounds = 0u32;
            let mut held_apart: HashSet<String> = HashSet::new();
            let mut earlier: Vec<Held> = Vec::new();
            let mut deep_findings: Vec<Finding> = Vec::new();
            let mut extents = 0u64;
            let mut retried_deep = false;
            let mut prev_tip: Option<Option<u64>> = None;
            let result = loop {
                // The first round opens what `--deep` says; a retry opens
                // again only what the round before held apart.
                let scan = match (opts.deep, rounds) {
                    (false, _) => Scan::Off,
                    (true, 0) => Scan::All,
                    (true, _) => Scan::Only(&held_apart),
                };
                let mut p = pass(&cx, scan);
                rounds += 1;
                match scan {
                    Scan::All => deep_findings.clear(),
                    Scan::Only(set) => deep_findings.retain(|f| !set.contains(&f.object)),
                    Scan::Off => {}
                }
                deep_findings.extend(std::mem::take(&mut p.out.deep.findings));
                extents = extents.saturating_add(p.out.stats.extents);
                // Another round only helps while the owner can still be
                // moving: at the tip of the round before, the same loss
                // is not GC's.
                let moved = prev_tip.is_none_or(|t| t != p.tip);
                if p.out.has_race() && p.lease_live && rounds < MAX_CLAIM_ROUNDS && moved {
                    held_apart = p
                        .out
                        .race
                        .findings
                        .iter()
                        .map(|f| f.object.clone())
                        .collect();
                    retried_deep |= opts.deep;
                    prev_tip = Some(p.tip);
                    earlier.push(Held {
                        tip: p.tip,
                        findings: std::mem::take(&mut p.out.race.findings),
                    });
                    continue;
                }
                break p;
            };
            let tip = result.tip;
            let had_race = result.out.has_race();
            let mut out = settle(result, if had_race { earlier } else { Vec::new() });
            for f in deep_findings {
                out.sink.push(f);
            }
            out.stats.extents = extents;
            if retried_deep {
                out.uncovered.push(
                    "--deep: after a retry the extents were opened again only for the objects held apart"
                        .to_owned(),
                );
            }
            for f in head.sink.findings {
                out.sink.push(f);
            }
            (out, tip, opts.deep)
        }
    };
    final_out.uncovered.push(
        "index entries: not read; a stale hint of a root other than the tip is not judged"
            .to_owned(),
    );
    if !deep {
        final_out.uncovered.push(
            "extents: tags, ids and seg_hash are not opened without --deep (footers are)"
                .to_owned(),
        );
    }
    let (findings, counts) = final_out.sink.into_parts();
    Report {
        volume: Some(volume.to_string()),
        mode,
        tip,
        deep,
        findings,
        counts,
        ratios: None,
        gc_dry_run: None,
        stats: final_out.stats,
        repairs: Vec::new(),
        uncovered: final_out.uncovered,
        peak_rss_kib: crate::peak_rss_kib(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(n: u64) -> ObjId {
        ObjId::new(0, n).expect("id")
    }

    fn missing(id: ObjId) -> Finding {
        Finding::new(
            code::BUCKET_MISSING_OBJECT,
            lunix_format::paths::segment(id),
            "gone",
        )
    }

    fn pass_of(tip: u64, named: orphans::Named, live: bool, race: &[Finding]) -> Pass {
        let mut out = Out::default();
        for f in race {
            out.push(f.clone());
        }
        Pass {
            out,
            tip: Some(tip),
            lease_live: live,
            named,
        }
    }

    fn codes(out: &Out) -> Vec<(&'static str, String)> {
        out.sink
            .findings
            .iter()
            .map(|f| (f.code, f.object.clone()))
            .collect()
    }

    #[test]
    fn a_loss_is_gc_only_when_the_tip_moved_and_no_longer_names_it() {
        let named = orphans::Named::of(&[seg(2)], 3..=9);
        let gone = lunix_format::paths::segment(seg(1));
        let kept = lunix_format::paths::segment(seg(2));
        assert!(excused(Some(5), Some(6), &named, &gone));
        assert!(!excused(Some(5), Some(5), &named, &gone), "tip stood still");
        assert!(!excused(Some(5), Some(6), &named, &kept), "still named");
        assert!(!excused(None, Some(6), &named, &gone), "no tip then");
        assert!(!excused(Some(5), None, &named, &gone), "no tip now");
        // A commit is named from the lowest retained chain_floor up.
        let commit = |n: u64| lunix_format::paths::commit(lunix_format::CommitSeq(n));
        assert!(!excused(Some(5), Some(6), &named, &commit(3)));
        assert!(!excused(Some(5), Some(6), &named, &commit(9)));
        assert!(excused(Some(5), Some(6), &named, &commit(2)));
    }

    #[test]
    fn settle_warns_for_what_the_owner_deleted_and_errors_for_what_the_tip_names() {
        // Round 1 (tip 5) held segments 1 and 2 apart; the last pass (tip 6)
        // names segment 2 and still finds segment 3 missing.
        let named = orphans::Named::of(&[seg(2), seg(3)], 0..=9);
        let last = pass_of(6, named, true, &[missing(seg(3))]);
        let earlier = vec![Held {
            tip: Some(5),
            findings: vec![missing(seg(1)), missing(seg(2))],
        }];
        let out = settle(last, earlier);
        let got = codes(&out);
        let s = |n| lunix_format::paths::segment(seg(n));
        assert!(
            got.contains(&(code::BUCKET_MISSING_OBJECT, s(3))),
            "{got:?}"
        );
        assert!(got.contains(&(code::BUCKET_LIVE_RACE, s(1))), "{got:?}");
        assert_eq!(got.len(), 2, "segment 2 is named and readable now: {got:?}");
    }

    #[test]
    fn settle_excuses_nothing_without_a_live_lease_or_a_moved_tip() {
        let named = || orphans::Named::of(&[seg(3)], 0..=9);
        let held = |tip| {
            vec![Held {
                tip: Some(tip),
                findings: vec![missing(seg(1))],
            }]
        };
        let dead = settle(pass_of(6, named(), false, &[missing(seg(3))]), held(5));
        assert_eq!(codes(&dead).len(), 1, "{:?}", codes(&dead));
        let still = settle(pass_of(6, named(), true, &[missing(seg(3))]), held(6));
        assert_eq!(codes(&still).len(), 1, "{:?}", codes(&still));
    }

    #[test]
    fn an_unreadable_clock_is_none_not_zero() {
        let later = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(clock_ms(UNIX_EPOCH.duration_since(later)), None);
        assert_eq!(clock_ms(Ok(Duration::from_millis(7))), Some(TimeMs(7)));
    }
}
