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
//! (`commit_missing`, `bucket_missing_object`, `map_node_missing`) is therefore
//! held apart; when any exists and the lease is live the pass is thrown away
//! and run again from tip discovery, at most [`MAX_CLAIM_ROUNDS`] times. If
//! they persist they are reported as the warning `bucket_live_race` and never
//! as errors; with no live lease they stay errors.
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
use std::time::{SystemTime, UNIX_EPOCH};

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

/// What a pass learned beyond its findings.
struct Pass {
    out: Out,
    tip: Option<u64>,
    lease_live: bool,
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

fn now_ms(opts: &BucketOptions) -> TimeMs {
    opts.now.unwrap_or_else(|| {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        TimeMs(ms)
    })
}

fn pass(cx: &Ctx<'_>) -> Pass {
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
        if cx.opts.deep {
            footers::deep(cx, &footers, &mut out);
        }
    }
    if let Some(listing) = &listing {
        evidence::check(cx, listing, &mut out);
        if walked_all {
            orphans::report(cx, listing, &named, tip_epoch, lease.epoch, &mut out);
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
    }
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
            let result = loop {
                let p = pass(&cx);
                rounds += 1;
                if p.out.has_race() && p.lease_live && rounds < MAX_CLAIM_ROUNDS {
                    continue;
                }
                break p;
            };
            let mut out = result.out;
            let live = result.lease_live;
            // Settle the held-apart 404s.
            let race = std::mem::take(&mut out.race);
            for f in race.findings {
                if live {
                    out.sink.push(Finding::new(
                        code::BUCKET_LIVE_RACE,
                        f.object.clone(),
                        format!(
                            "{} while the owner's lease is live (the owner's GC may be racing this check): {}",
                            f.code, f.message
                        ),
                    ));
                } else {
                    out.sink.push(f);
                }
            }
            for f in head.sink.findings {
                out.sink.push(f);
            }
            (out, result.tip, opts.deep)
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
