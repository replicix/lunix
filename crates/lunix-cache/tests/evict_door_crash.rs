//! A kill (`SIGKILL`) at each crash point of the evict door, at every hit of
//! it (a batch of two segments and a single one make three hits each). The
//! parent reopens what the child left: the volume and the cache open, the
//! evict invariant holds (a segment file that is absent has an inventory
//! record of the object's size, and a sidecar that opens), the evicted
//! segments are read from the bucket, and the door goes on from there. Needs
//! `--features crashpoints`.
#![cfg(feature = "crashpoints")]

mod evict_common;
mod miss_common;

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use evict_common::*;
use lunix_cache::inventory::{Inventory, State};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::evict::EvictOutcome;
use lunix_format::segment::ContainerKind;
use lunix_format::{Hint, SegId};
use lunix_iface::store::SegmentStore;
use miss_common::real::{cells, Fixture};

const POINTS: [&str; 3] = [
    "evict.before_sidecar",
    "evict.before_unlink",
    "evict.after_unlink",
];

/// Segments of the workload: a batch of two, then one.
const SEGMENTS: u64 = 3;

fn log(path: &Path, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("progress");
    f.write_all(format!("{line}\n").as_bytes()).expect("log");
}

fn cell(i: usize) -> Fixture {
    cells().swap_remove(i)
}

#[test]
fn child_body() {
    let (Some(dir), Some(cell_ix)) = (
        std::env::var_os("EVICT_CHILD_DIR"),
        std::env::var("EVICT_CHILD_CELL")
            .ok()
            .and_then(|c| c.parse::<usize>().ok()),
    ) else {
        return;
    };
    let dir = Path::new(&dir);
    let progress = dir.join("progress");
    let f = cell(cell_ix);
    let root = dir.join("vol");
    let b = EvictBed::new(&f, &root, Arc::new(OsIo));
    let mut segs = Vec::new();
    for i in 1..=SEGMENTS {
        let seg = b.seal(&f, i, 2);
        let object = b.object_of(seg);
        // The bucket's copy: the parent uploads it after the kill.
        std::fs::write(dir.join(format!("object-{}", seg.raw())), &object).expect("object");
        log(&progress, &format!("SEG {} {}", seg.raw(), object.len()));
        segs.push(seg);
    }
    log(&progress, "S 0");
    let tickets: Vec<_> = segs[..2]
        .iter()
        .map(|s| b.tier.evict_ticket(*s).expect("ticket"))
        .collect();
    let batch = b.tier.evict_prepare(tickets).expect("prepare");
    for (_, r) in b.tier.evict_commit(batch) {
        assert!(matches!(r.expect("commit"), EvictOutcome::Evicted { .. }));
    }
    log(&progress, "A 0");
    log(&progress, "S 1");
    let r = b.tier.evict_segment(segs[2]).expect("evict");
    assert!(matches!(r, EvictOutcome::Evicted { .. }));
    log(&progress, "A 1");
    println!("survived");
    lunix_iface::crashpoint::dump_counts().expect("counts");
}

fn spawn(dir: &Path, cell_ix: usize, envs: &[(&str, &str)]) -> std::process::Output {
    let mut c = Command::new(std::env::current_exe().expect("exe"));
    c.args(["--exact", "child_body", "--nocapture", "--test-threads=1"])
        .env("EVICT_CHILD_DIR", dir)
        .env("EVICT_CHILD_CELL", cell_ix.to_string());
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().expect("spawn child")
}

fn hit_counts(cell_ix: usize) -> BTreeMap<String, u64> {
    let dir = scratch();
    let counts = dir.path().join("counts");
    let out = spawn(
        dir.path(),
        cell_ix,
        &[
            ("LUNIX_CRASH_AT", "none.never:1"),
            ("LUNIX_CRASH_COUNT", counts.to_str().expect("utf8")),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    std::fs::read_to_string(&counts)
        .expect("counts")
        .lines()
        .filter_map(|l| {
            let (name, n) = l.split_once(' ')?;
            Some((name.to_owned(), n.trim().parse().ok()?))
        })
        .collect()
}

/// What the child wrote down: the segments and their object sizes, and how far
/// the workload got.
struct Progress {
    segs: Vec<(SegId, u64)>,
    started: usize,
}

fn read_progress(dir: &Path) -> Progress {
    let text = std::fs::read_to_string(dir.join("progress")).unwrap_or_default();
    let mut segs = Vec::new();
    let mut started = 0;
    for l in text.lines() {
        let mut it = l.split(' ');
        match it.next() {
            Some("SEG") => {
                let raw: u64 = it.next().expect("id").parse().expect("id");
                let size: u64 = it.next().expect("size").parse().expect("size");
                segs.push((SegId::from_raw(raw).expect("seg id"), size));
            }
            Some("S") => started += 1,
            _ => {}
        }
    }
    Progress { segs, started }
}

/// The evict invariant and the order rule, on what a kill left.
fn check_invariant(f: &Fixture, root: &Path, p: &Progress, at: &str) {
    let inv = Inventory::open(Arc::new(OsIo), root).expect("the inventory opens");
    let sc = lunix_cache::inventory::sidecar::Sidecars::open(Arc::new(OsIo), root)
        .expect("the sidecars open");
    for (seg, size) in &p.segs {
        let file = root.join(lunix_format::paths::local::segment_sealed(*seg));
        if !file.exists() {
            let rec = inv
                .get(*seg)
                .unwrap_or_else(|| panic!("{at}: {seg} is not local and has no record"));
            assert_eq!(
                (rec.state, rec.size),
                (State::Evicted, *size),
                "{at}: the record of {seg}"
            );
            assert!(
                sc.open_footer(&*f.meta, f.ovh, ContainerKind::Segment, *seg)
                    .is_some(),
                "{at}: the sidecar of {seg} was not durable before the unlink"
            );
        }
    }
    assert_eq!(sc.stats().bad, 0, "{at}: a torn sidecar");
}

/// Reads extent 0 of every segment through a new tier whose bucket holds the
/// objects, and compares it with the object's own bytes.
fn read_all_from_tier(f: &Fixture, dir: &Path, root: &Path, p: &Progress, at: &str) -> EvictBed {
    let vol = open_volume(root, f);
    let bucket = lunix_s3fault::Bucket::new();
    let b = EvictBed::over(f, vol, root, bucket, Arc::new(OsIo));
    for (seg, size) in &p.segs {
        let object = std::fs::read(dir.join(format!("object-{}", seg.raw()))).expect("object");
        assert_eq!(u64::try_from(object.len()).expect("len"), *size);
        b.upload_bytes(*seg, object.clone());
        let footer = b
            .tier
            .footer(*seg)
            .unwrap_or_else(|e| panic!("{at}: footer {seg}: {e}"));
        let mut entries = footer.entries.clone();
        entries.sort_by_key(|e| e.off);
        let e = entries[0];
        let hint = Hint {
            seg: *seg,
            off: e.off,
            clen: e.clen,
        };
        let mut got = Vec::new();
        b.tier
            .demand()
            .read_extent(&hint, &mut got)
            .unwrap_or_else(|e| panic!("{at}: read of {seg}: {e}"));
        let off = usize::try_from(e.off).expect("off");
        assert_eq!(got[..], object[off..off + got.len()], "{at}: {seg}");
    }
    b
}

#[test]
fn a_kill_at_any_evict_point_leaves_a_volume_that_is_right() {
    let mut kills = 0;
    for cell_ix in 0..cells().len() {
        let f = cell(cell_ix);
        let counts = hit_counts(cell_ix);
        for point in POINTS {
            let total = counts.get(point).copied().unwrap_or(0);
            assert_eq!(
                total, SEGMENTS,
                "{f:?}: {point} is hit once per segment (all of it is covered)"
            );
            for hit in 1..=total {
                let dir = scratch();
                let at = format!("{f:?} {point}:{hit}");
                let spec = format!("{point}:{hit}");
                let out = spawn(dir.path(), cell_ix, &[("LUNIX_CRASH_AT", &spec)]);
                assert_eq!(
                    out.status.signal(),
                    Some(9),
                    "killed at {at}: {} {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                kills += 1;
                let p = read_progress(dir.path());
                assert_eq!(p.segs.len(), 3, "{at}: the workload sealed its segments");
                assert!(p.started >= 1, "{at}: the eviction had started");
                let root = dir.path().join("vol");

                check_invariant(&f, &root, &p, &at);
                // At `before_unlink` and `after_unlink` the segment in flight
                // has its sidecar and record, and at `before_unlink` its file.
                let b = read_all_from_tier(&f, dir.path(), &root, &p, &at);
                // A record whose file is still there is undone (design 8
                // step 1); then the door goes on from the kill.
                let inv = b.tier.inventory().expect("inventory");
                for (seg, _) in &p.segs {
                    let local = b.tier.size(*seg).expect("size").is_some();
                    if local && inv.get(*seg).is_some() {
                        assert!(inv.forget(*seg).expect("forget"), "{at}");
                    }
                }
                for (seg, _) in &p.segs {
                    if b.tier.size(*seg).expect("size").is_some() {
                        b.charge_segment(*seg);
                        let r = b.tier.evict_segment(*seg).expect("evict after the kill");
                        assert!(matches!(r, EvictOutcome::Evicted { .. }), "{at}: {r:?}");
                    }
                }
                drop(b);
                check_invariant(&f, &root, &p, &format!("{at} (after going on)"));
            }
        }
    }
    assert!(kills >= 9 * cells().len(), "{kills} kills");
}

/// The three points are registered once each and every one has a kill cell
/// here.
#[test]
fn the_evict_points_are_registered_once() {
    let registered = lunix_iface::crashpoint::registered();
    for p in POINTS {
        assert_eq!(
            registered.iter().filter(|r| **r == p).count(),
            1,
            "{p}: {registered:?}"
        );
    }
    lunix_iface::crashpoint::check_registry().expect("registry");
    let src =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tier/evict.rs"))
            .expect("source");
    for p in POINTS {
        assert!(
            src.contains(&format!("crashpoint!(\"{p}\")")),
            "{p} is not in the door any more"
        );
    }
}
