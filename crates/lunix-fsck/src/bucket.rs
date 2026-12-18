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
//!    The index runs of every other retained FULL get a membership check in the
//!    same LIST (snapshot, reader and hold roots stay unchecked).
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
//! finds missing is an error: the tip it read at names it. Every loss of an
//! earlier round that the last pass did not reproduce is judged, clean last
//! pass or not: read again by a complete pass whose tip names it (transient,
//! dropped); the warning `bucket_live_race` when the lease is live and the
//! tip advanced and no longer names it; otherwise its original error (an
//! incomplete last pass, a tip that did not advance or went back, no live
//! lease). The last round is not re-checked at a final tip: on a volume whose
//! tip moves through all rounds a 404 of the last pass is an error a further
//! read might have cleared (a false exit 2, never a false clean).
//!
//! # Attribution
//!
//! Only after `settle` (a live owner's GC race always has a `delete` line and
//! stays a warning): a loss that stands and that the bucket's `gc/` evidence
//! names in a `delete` line, or that is condemned and not released, or (with
//! `--local-dir`) that the local condemned list holds, is
//! `bucket_referenced_deleted`; the message says whether the owner's local
//! copy exists (repairable). With `--local-dir`, a loss with a local copy, no
//! evidence, no list entry and no lost-list marker is an I-R1 violation
//! (named by a retained root, missing, nothing explains it), and a listed
//! object whose size differs from the local file is
//! `bucket_size_differs_local`.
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
mod local;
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
use lunix_iface::store::CondemnedState;
use lunix_s3::Backend;
use lunix_store::LocalVolume;
use lunix_sync::chain::MAX_CLAIM_ROUNDS;

use crate::code;
use crate::report::{Finding, Report, Sink, Stats};
use crate::session::mode_name;
use crate::Credentials;

/// What `--local-dir` found of the local condemned list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalList {
    /// `state/gc/condemned` is absent.
    Absent,
    /// It decodes; its ids are in [`BucketOptions::condemned`].
    Decoded,
    /// It does not decode (the sentence says why): the record of an earlier
    /// DELETE may be gone.
    Undecodable(String),
}

/// What `--local-dir` says about the local copy (read only).
#[derive(Clone, Debug)]
pub struct LocalCopy {
    /// The local volume directory.
    pub(crate) dir: PathBuf,
    /// The condemned list.
    pub(crate) list: LocalList,
    /// `state/gc/lost` stands.
    pub(crate) lost_marker: bool,
    /// `state/gc/tenure` stands (the volume has had a backend tenure).
    pub(crate) tenure: bool,
}

impl LocalCopy {
    /// Whether the record of an earlier DELETE may be gone: the one rule the
    /// daemon applies (`LocalVolume::condemned_list_lost`), not a copy of it.
    pub(crate) fn list_lost(&self) -> bool {
        let shape = match &self.list {
            LocalList::Absent => CondemnedState::Absent,
            LocalList::Undecodable(_) => CondemnedState::Invalid,
            // The rule looks at the shape of the file, not at its entries.
            LocalList::Decoded => CondemnedState::List(Condemned {
                body_ver: 1,
                body: Vec::new(),
            }),
        };
        LocalVolume::condemned_list_lost(self.lost_marker, self.tenure, &shape)
    }

    /// Whether the local file `rel` (a path relative to the volume
    /// directory) exists.
    fn has(&self, rel: &str) -> bool {
        self.dir.join(rel).is_file()
    }
}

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
    /// The local copy `read_local` read, if any.
    pub local: Option<LocalCopy>,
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
            local: None,
            now: None,
        }
    }
}

impl BucketOptions {
    /// Takes the floor, `max_epoch`, pin, `max_keyring_seq`, `integrity.key`,
    /// the condemned list and the `state/gc/{lost,tenure}` markers of the
    /// local volume directory `dir`. Read only; a file that is absent
    /// contributes nothing, `state/pins` that does not decode is an error (a
    /// floor that cannot be read is never "no floor"). A condemned list that
    /// does not decode is not an error: it is recorded
    /// ([`LocalList::Undecodable`]) and the check reports `gc_list_lost`.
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
        let list = match std::fs::read(dir.join(lpath::state_gc_condemned())) {
            Ok(b) => match Condemned::decode(&b) {
                Ok(c) if lunix_gc::CondemnedList::from_file(&c).is_some() => {
                    self.condemned = crate::gc::condemned_ids(&c);
                    LocalList::Decoded
                }
                Ok(_) => LocalList::Undecodable("its body does not decode".to_owned()),
                Err(e) => LocalList::Undecodable(e.to_string()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalList::Absent,
            Err(e) => {
                return Err(format!(
                    "cannot read state/gc/condemned of the local volume: {e}"
                ))
            }
        };
        let stands = |rel: String| {
            dir.join(&rel)
                .try_exists()
                .map_err(|e| format!("cannot read {rel} of the local volume: {e}"))
        };
        self.local = Some(LocalCopy {
            dir: dir.to_owned(),
            list,
            lost_marker: stands(lpath::state_gc_lost())?,
            tenure: stands(lpath::state_gc_tenure())?,
        });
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
    /// A verified chain and a map walk that reached every reference: only
    /// then does `named` say what the tip names, and only then is an object
    /// that was not lost again known to have been read.
    complete: bool,
    /// What attribution reads (the evidence and the listing of this pass).
    attr: local::Attr,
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
        walked_all = walked.complete && chain.roots_complete;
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
    let mut attr = local::Attr::default();
    if let Some(listing) = &listing {
        local::sizes(cx, &named, listing, &mut out);
        let ev = evidence::check(cx, listing, &mut out);
        if walked_all {
            orphans::report(
                cx,
                listing,
                &named,
                &ev.condemned,
                (tip_epoch, lease.epoch),
                &mut out,
            );
        } else {
            out.uncovered.push(
                "objects nothing names: not judged, the map walk did not complete".to_owned(),
            );
        }
        attr = local::Attr::of(ev, listing);
    } else {
        out.uncovered.push(
            "a lost object is not attributed to the owner's GC: this pass has no LIST".to_owned(),
        );
    }
    Pass {
        out,
        tip,
        lease_live: lease.live,
        named,
        complete: chain.is_some() && walked_all,
        attr,
    }
}

/// One round's held-apart 404s, kept for the final judgment.
struct Held {
    /// The tip the round read at.
    tip: Option<u64>,
    findings: Vec<Finding>,
}

/// What the last pass says about an object an earlier round lost.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The tip names it and the pass read it: the 404 was transient.
    ReadAgain,
    /// The owner's GC: see [`verdict`].
    Race,
    /// Neither: the loss stands.
    Lost,
}

/// A 404 of an object a retained root named is the owner's GC
/// (`bucket_live_race`) only when the last pass is complete, the lease is
/// live, the tip has advanced since the round read it and the new tip no
/// longer names the object. When the last pass is complete and the tip still
/// names the object, the pass read it and the loss was transient. Anything
/// else (an incomplete walk, an unchanged or regressed tip, a dead lease)
/// leaves the loss standing: a pass that did not see everything proves
/// nothing.
fn verdict(read_at: Option<u64>, last: &Pass, live: bool, object: &str) -> Verdict {
    if !last.complete {
        return Verdict::Lost;
    }
    if last.named.names(object) {
        return Verdict::ReadAgain;
    }
    match (read_at, last.tip) {
        (Some(then), Some(now)) if live && now > then => Verdict::Race,
        _ => Verdict::Lost,
    }
}

/// Settles the held-apart findings of the last pass and of the rounds before
/// it into `out.sink`. Every earlier finding the last pass did not reproduce
/// is dropped (read again), a warning (the owner's GC) or its original error;
/// none disappears unexplained.
///
/// A loss that stands is attributed here and nowhere earlier ([`local::judge`]):
/// the findings that became `bucket_live_race` or were read again never are.
fn settle(last: Pass, earlier: Vec<Held>, opts: &BucketOptions) -> Out {
    let live = last.lease_live;
    let mut last = last;
    let attr = std::mem::take(&mut last.attr);
    let race = std::mem::take(&mut last.out.race);
    let reproduced: HashSet<String> = race.findings.iter().map(|f| f.object.clone()).collect();
    for f in race.findings {
        // Named at the tip this pass read: a real loss.
        last.out.sink.push(local::judge(opts, &attr, f));
    }
    // One finding per object; its verdict over the rounds is the worst: a
    // `Lost` in any round stands over a `Race` of another.
    let mut kept: Vec<(Finding, bool)> = Vec::new();
    for held in earlier {
        for f in held.findings {
            if reproduced.contains(&f.object) {
                continue;
            }
            let (finding, lost) = match verdict(held.tip, &last, live, &f.object) {
                Verdict::ReadAgain => continue,
                Verdict::Race => (
                    Finding::new(
                        code::BUCKET_LIVE_RACE,
                        f.object.clone(),
                        format!(
                            "{} while the owner's lease is live; the tip advanced and no longer names the object (the owner's GC): {}",
                            f.code, f.message
                        ),
                    ),
                    false,
                ),
                Verdict::Lost => (f, true),
            };
            match kept.iter_mut().find(|(k, _)| k.object == finding.object) {
                Some(slot) if lost && !slot.1 => *slot = (finding, lost),
                Some(_) => {}
                None => kept.push((finding, lost)),
            }
        }
    }
    for (f, _) in kept {
        last.out.sink.push(local::judge(opts, &attr, f));
    }
    last.out
}

/// Runs passes until the result can be judged and settles the held-apart
/// findings of every round. Returns the settled output and the last tip.
fn run_rounds(opts: &BucketOptions, mut run: impl FnMut(Scan<'_>) -> Pass) -> (Out, Option<u64>) {
    let mut rounds = 0u32;
    let mut held_apart: HashSet<String> = HashSet::new();
    let mut earlier: Vec<Held> = Vec::new();
    let mut deep_findings: Vec<Finding> = Vec::new();
    let mut extents = 0u64;
    let mut retried_deep = false;
    let mut prev_tip: Option<Option<u64>> = None;
    let result = loop {
        // The first round opens what `--deep` says; a retry opens again only
        // what the round before held apart.
        let scan = match (opts.deep, rounds) {
            (false, _) => Scan::Off,
            (true, 0) => Scan::All,
            (true, _) => Scan::Only(&held_apart),
        };
        let mut p = run(scan);
        rounds += 1;
        match scan {
            Scan::All => deep_findings.clear(),
            Scan::Only(set) => deep_findings.retain(|f| !set.contains(&f.object)),
            Scan::Off => {}
        }
        deep_findings.extend(std::mem::take(&mut p.out.deep.findings));
        extents = extents.saturating_add(p.out.stats.extents);
        // Another round only helps while the owner can still be moving: at
        // the tip of the round before, the same loss is not GC's.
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
    // Every earlier round's loss is judged, whether or not the last pass
    // still sees a race: a clean last pass is what reads them again.
    let mut out = settle(result, earlier, opts);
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
    (out, tip)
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
            let (mut out, tip) = run_rounds(opts, |scan| pass(&cx, scan));
            for f in head.sink.findings {
                out.sink.push(f);
            }
            (out, tip, opts.deep)
        }
    };
    if let Some(f) = opts.local.as_ref().and_then(local::list_lost) {
        final_out.sink.push(f);
    }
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
            complete: true,
            attr: local::Attr::default(),
        }
    }

    fn incomplete(mut p: Pass) -> Pass {
        p.complete = false;
        p
    }

    fn held(tip: u64, findings: Vec<Finding>) -> Held {
        Held {
            tip: Some(tip),
            findings,
        }
    }

    fn codes(out: &Out) -> Vec<(&'static str, String)> {
        out.sink
            .findings
            .iter()
            .map(|f| (f.code, f.object.clone()))
            .collect()
    }

    fn s(n: u64) -> String {
        lunix_format::paths::segment(seg(n))
    }

    #[test]
    fn a_loss_is_gc_only_when_the_tip_moved_and_no_longer_names_it() {
        let named = || orphans::Named::of(&[seg(2)], 3..=9);
        let gone = s(1);
        let kept = s(2);
        let v = |then, now, live, obj: &str| {
            let mut p = pass_of(now, named(), live, &[]);
            p.tip = Some(now);
            verdict(Some(then), &p, live, obj)
        };
        assert_eq!(v(5, 6, true, &gone), Verdict::Race);
        assert_eq!(v(5, 5, true, &gone), Verdict::Lost, "tip stood still");
        assert_eq!(v(5, 4, true, &gone), Verdict::Lost, "tip regressed");
        assert_eq!(v(5, 6, false, &gone), Verdict::Lost, "no live lease");
        assert_eq!(v(5, 6, true, &kept), Verdict::ReadAgain, "still named");
        let none = pass_of(6, named(), true, &[]);
        assert_eq!(verdict(None, &none, true, &gone), Verdict::Lost);
        // A commit is named from the lowest retained chain_floor up.
        let commit = |n: u64| lunix_format::paths::commit(lunix_format::CommitSeq(n));
        assert_eq!(v(5, 6, true, &commit(3)), Verdict::ReadAgain);
        assert_eq!(v(5, 6, true, &commit(9)), Verdict::ReadAgain);
        assert_eq!(v(5, 6, true, &commit(2)), Verdict::Race);
    }

    #[test]
    fn an_incomplete_last_pass_excuses_and_clears_nothing() {
        // N3: `named` of a walk that stopped short says nothing.
        let last = incomplete(pass_of(6, orphans::Named::of(&[seg(2)], 0..=9), true, &[]));
        assert_eq!(verdict(Some(5), &last, true, &s(1)), Verdict::Lost);
        assert_eq!(verdict(Some(5), &last, true, &s(2)), Verdict::Lost);
    }

    #[test]
    fn settle_warns_for_what_the_owner_deleted_and_errors_for_what_the_tip_names() {
        // Round 1 (tip 5) held segments 1 and 2 apart; the last pass (tip 6)
        // names segment 2 and still finds segment 3 missing.
        let named = orphans::Named::of(&[seg(2), seg(3)], 0..=9);
        let last = pass_of(6, named, true, &[missing(seg(3))]);
        let out = settle(
            last,
            vec![held(5, vec![missing(seg(1)), missing(seg(2))])],
            &BucketOptions::default(),
        );
        let got = codes(&out);
        assert!(
            got.contains(&(code::BUCKET_MISSING_OBJECT, s(3))),
            "{got:?}"
        );
        assert!(got.contains(&(code::BUCKET_LIVE_RACE, s(1))), "{got:?}");
        assert_eq!(got.len(), 2, "segment 2 is named and readable now: {got:?}");
    }

    #[test]
    fn an_object_lost_in_several_rounds_is_an_error_when_any_round_says_lost() {
        // Round A (tip 5) can be the owner's GC, round B (tip 6, the tip the
        // last pass read) cannot: the tip stood still. Either order, `Lost`.
        let last = || pass_of(6, orphans::Named::of(&[seg(3)], 0..=9), true, &[]);
        for rounds in [[5, 6], [6, 5]] {
            let held_rounds = rounds
                .iter()
                .map(|&t| held(t, vec![missing(seg(1))]))
                .collect();
            let got = codes(&settle(last(), held_rounds, &BucketOptions::default()));
            assert_eq!(
                got,
                vec![(code::BUCKET_MISSING_OBJECT, s(1))],
                "rounds read at {rounds:?}"
            );
        }
        // Control: with only the tip-5 round it is the warning.
        let got = codes(&settle(
            last(),
            vec![held(5, vec![missing(seg(1))])],
            &BucketOptions::default(),
        ));
        assert_eq!(got, vec![(code::BUCKET_LIVE_RACE, s(1))]);
    }

    #[test]
    fn settle_keeps_an_earlier_loss_as_its_error_when_nothing_explains_it() {
        let named = || orphans::Named::of(&[seg(3)], 0..=9);
        // The tip stood still, regressed, or the lease is dead; the walk was
        // incomplete; nothing was known of the tip then: the error stands.
        for (then, now, live, complete) in [
            (Some(6), 6, true, true),
            (Some(6), 5, true, true),
            (Some(5), 6, false, true),
            (Some(5), 6, true, false),
            (None, 6, true, true),
        ] {
            let mut last = pass_of(now, named(), live, &[]);
            last.complete = complete;
            let held = vec![Held {
                tip: then,
                findings: vec![missing(seg(1))],
            }];
            let got = codes(&settle(last, held, &BucketOptions::default()));
            assert_eq!(
                got,
                vec![(code::BUCKET_MISSING_OBJECT, s(1))],
                "{then:?} {now} {live} {complete}"
            );
        }
    }

    /// Plays `passes` as the rounds of a check.
    fn rounds(passes: Vec<Pass>) -> Out {
        let n = passes.len();
        let mut it = passes.into_iter();
        let mut calls = 0;
        let (out, _) = run_rounds(&BucketOptions::default(), |_| {
            calls += 1;
            it.next().expect("a pass was scripted")
        });
        assert_eq!(calls, n, "every scripted pass ran");
        out
    }

    #[test]
    fn a_clean_last_pass_still_judges_the_rounds_before_it() {
        // N2: the owner's GC deleted segment 1 and moved the tip; the last
        // pass is clean. The warning is the finding, not silence.
        let first = pass_of(
            5,
            orphans::Named::of(&[seg(1)], 0..=5),
            true,
            &[missing(seg(1))],
        );
        let last = pass_of(6, orphans::Named::of(&[seg(2)], 0..=6), true, &[]);
        let got = codes(&rounds(vec![first, last]));
        assert_eq!(got, vec![(code::BUCKET_LIVE_RACE, s(1))]);
    }

    #[test]
    fn a_regressed_tip_does_not_make_a_loss_vanish() {
        // N1: the tip went from 6 back to 5 (commit 6 deleted); the walk of
        // the last pass stopped short. Segment 1 is not reported clean.
        let first = pass_of(
            6,
            orphans::Named::of(&[seg(1)], 0..=6),
            true,
            &[missing(seg(1))],
        );
        let last = incomplete(pass_of(5, orphans::Named::default(), true, &[]));
        let got = codes(&rounds(vec![first, last]));
        assert_eq!(got, vec![(code::BUCKET_MISSING_OBJECT, s(1))]);
    }

    fn deleted(mut p: Pass, ids: &[ObjId]) -> Pass {
        p.attr.evidence.deleted.extend(ids.iter().copied());
        p
    }

    #[test]
    fn a_live_owners_race_stays_a_warning_even_with_a_delete_line() {
        // The owner's GC always writes the `delete` line: attribution runs
        // after `settle`, so the race it explains is never an error.
        let first = deleted(
            pass_of(
                5,
                orphans::Named::of(&[seg(1)], 0..=5),
                true,
                &[missing(seg(1))],
            ),
            &[seg(1)],
        );
        let last = deleted(
            pass_of(6, orphans::Named::of(&[seg(2)], 0..=6), true, &[]),
            &[seg(1)],
        );
        let got = codes(&rounds(vec![first, last]));
        assert_eq!(got, vec![(code::BUCKET_LIVE_RACE, s(1))]);
    }

    #[test]
    fn a_loss_that_stands_is_attributed_after_settle() {
        // The tip stood still between the rounds: nothing excuses the loss,
        // and the `delete` line says whose it is.
        let first = deleted(
            pass_of(
                5,
                orphans::Named::of(&[seg(1)], 0..=5),
                true,
                &[missing(seg(1))],
            ),
            &[seg(1)],
        );
        let last = deleted(
            pass_of(5, orphans::Named::of(&[seg(2)], 0..=5), true, &[]),
            &[seg(1)],
        );
        let got = codes(&rounds(vec![first, last]));
        assert_eq!(got, vec![(code::BUCKET_REFERENCED_DELETED, s(1))]);
    }

    #[test]
    fn an_unreadable_clock_is_none_not_zero() {
        let later = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(clock_ms(UNIX_EPOCH.duration_since(later)), None);
        assert_eq!(clock_ms(Ok(Duration::from_millis(7))), Some(TimeMs(7)));
    }
}
