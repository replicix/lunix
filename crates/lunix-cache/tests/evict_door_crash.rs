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
use std::fmt::Write as _;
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

/// The points of the door and the inner ones it reaches (design 5.3), with
/// how often the workload hits each: a batch of two, then one segment.
const POINTS: [(&str, u64); 10] = [
    ("evict.before_sidecar", 3),
    ("sidecar.before_rename", 3),
    ("sidecar.after_write", 3),
    ("inventory.before_rename", 2),
    ("inventory.after_write", 2),
    ("evict.before_unlink", 3),
    ("store.segment_delete.before_unlink", 3),
    ("store.segment_delete.after_unlink", 3),
    ("store.segment_delete.after_dirsync", 3),
    ("evict.after_unlink", 3),
];

/// What a kill leaves, by segment number (1 to 3): which files are gone,
/// which have an `Evicted` record, which have a sidecar.
#[derive(Debug, PartialEq, Eq)]
struct Exp {
    absent: Vec<usize>,
    records: Vec<usize>,
    sidecars: Vec<usize>,
}

fn upto(n: usize) -> Vec<usize> {
    (1..=n).collect()
}

/// The model of the workload (a batch of segments 1 and 2, then segment 3),
/// for a kill at hit `hit` (1-based) of `point`.
fn expect(point: &str, hit: usize) -> Exp {
    // Before the inventory write of the batch nothing is recorded; during the
    // single segment's preparation the batch is done.
    let batch_done = if hit == 3 { 2 } else { 0 };
    let all_recorded = if hit <= 2 { 2 } else { 3 };
    match point {
        "evict.before_sidecar" | "sidecar.before_rename" => Exp {
            absent: upto(batch_done),
            records: upto(batch_done),
            sidecars: upto(hit - 1),
        },
        "sidecar.after_write" => Exp {
            absent: upto(batch_done),
            records: upto(batch_done),
            sidecars: upto(hit),
        },
        "inventory.before_rename" => match hit {
            1 => Exp {
                absent: vec![],
                records: vec![],
                sidecars: upto(2),
            },
            _ => Exp {
                absent: upto(2),
                records: upto(2),
                sidecars: upto(3),
            },
        },
        "inventory.after_write" => match hit {
            1 => Exp {
                absent: vec![],
                records: upto(2),
                sidecars: upto(2),
            },
            _ => Exp {
                absent: upto(2),
                records: upto(3),
                sidecars: upto(3),
            },
        },
        "evict.before_unlink" | "store.segment_delete.before_unlink" => Exp {
            absent: upto(hit - 1),
            records: upto(all_recorded),
            sidecars: upto(all_recorded),
        },
        "evict.after_unlink"
        | "store.segment_delete.after_unlink"
        | "store.segment_delete.after_dirsync" => Exp {
            absent: upto(hit),
            records: upto(all_recorded),
            sidecars: upto(all_recorded),
        },
        other => panic!("no model for {other}"),
    }
}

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
        b.upload(seg);
        log(&progress, &format!("SEG {} {}", seg.raw(), object.len()));
        segs.push(seg);
    }
    log(&progress, "S 0");
    let tickets: Vec<_> = segs[..2].iter().map(|s| b.tier.proven_ticket(*s)).collect();
    let batch = b.tier.evict_prepare(tickets).expect("prepare");
    for (_, r) in b.tier.evict_commit_permitted(batch, &|| true) {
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

/// A scratch directory that is kept, and its path printed, when the test
/// panics while it is alive: a red run leaves its evidence behind.
struct Scratch(Option<tempfile::TempDir>);

impl Scratch {
    fn new() -> Self {
        Self(Some(scratch()))
    }

    fn path(&self) -> &Path {
        self.0.as_ref().expect("kept only on drop").path()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(d) = self.0.take() {
            if std::thread::panicking() {
                eprintln!("scratch directory kept at {}", d.keep().display());
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn names(dir: &Path) -> String {
    match std::fs::read_dir(dir) {
        Ok(rd) => {
            let mut v: Vec<String> = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            format!("{v:?}")
        }
        Err(e) => format!("unreadable: {e}"),
    }
}

fn file_line(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(m) => format!("exists, {} bytes", m.len()),
        Err(e) => format!("absent or unreadable: {e}"),
    }
}

/// What the parent can see of the inventory, for a failure message: the
/// handle's figures, the files, the raw bytes, and a second open.
fn inventory_report(root: &Path, inv: &Inventory) -> String {
    let cache = root.join("cache");
    let file = cache.join("inventory");
    let mut r = String::new();
    let _ = writeln!(r, "stats of the open: {:?}", inv.stats());
    let _ = writeln!(r, "entries of the open: {:?}", inv.entries());
    let _ = writeln!(r, "cache/: {}", file_line(&cache));
    let _ = writeln!(r, "cache/inventory: {}", file_line(&file));
    let _ = writeln!(
        r,
        "cache/inventory.tmp: {} (the open removes a stale one)",
        file_line(&cache.join("inventory.tmp"))
    );
    let _ = writeln!(r, "names in cache/: {}", names(&cache));
    let _ = writeln!(r, "names in vol/: {}", names(root));
    if let Some(parent) = root.parent() {
        let _ = writeln!(r, "names in the scratch directory: {}", names(parent));
    }
    match std::fs::read(&file) {
        Ok(b) => {
            let _ = writeln!(
                r,
                "raw cache/inventory: {} bytes, first 64: {}",
                b.len(),
                hex(&b[..b.len().min(64)])
            );
        }
        Err(e) => {
            let _ = writeln!(r, "raw cache/inventory: read failed: {e}");
        }
    }
    let _ = writeln!(
        r,
        "read-only load: {:?}",
        lunix_cache::inventory::load(&OsIo, root)
    );
    match Inventory::open(Arc::new(OsIo), root) {
        Ok(again) => {
            let _ = writeln!(
                r,
                "second open: stats {:?}, entries {:?}",
                again.stats(),
                again.entries()
            );
        }
        Err(e) => {
            let _ = writeln!(r, "second open failed: {e}");
        }
    }
    r
}

/// The evict invariant and the order rule, on what a kill left.
fn check_invariant(f: &Fixture, root: &Path, p: &Progress, at: &str) {
    let inv = Inventory::open(Arc::new(OsIo), root).expect("the inventory opens");
    let sc = lunix_cache::inventory::sidecar::Sidecars::open(Arc::new(OsIo), root)
        .expect("the sidecars open");
    for (seg, size) in &p.segs {
        let file = root.join(lunix_format::paths::local::segment_sealed(*seg));
        if !file.exists() {
            // "No inventory" and "no record" are different failures.
            assert!(
                !inv.stats().bad_at_open,
                "{at}: {seg} is not local and the inventory was missing or bad at open\n{}",
                inventory_report(root, &inv)
            );
            let rec = inv.get(*seg).unwrap_or_else(|| {
                panic!(
                    "{at}: {seg} is not local and has no record\n{}",
                    inventory_report(root, &inv)
                )
            });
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

/// The exact state a kill left, against the model: the files, the records
/// and the sidecars of all three segments, and no temp file after the open.
fn check_state(f: &Fixture, root: &Path, p: &Progress, exp: &Exp, at: &str) {
    let inv = Inventory::open(Arc::new(OsIo), root).expect("the inventory opens");
    let sc = lunix_cache::inventory::sidecar::Sidecars::open(Arc::new(OsIo), root)
        .expect("the sidecars open");
    let mut absent = Vec::new();
    let mut records = Vec::new();
    let mut sidecars = Vec::new();
    assert_eq!(p.segs.len(), 3, "{at}");
    for (i, (seg, size)) in p.segs.iter().enumerate() {
        let n = i + 1;
        if !root
            .join(lunix_format::paths::local::segment_sealed(*seg))
            .exists()
        {
            absent.push(n);
        }
        if let Some(rec) = inv.get(*seg) {
            assert_eq!((rec.state, rec.size), (State::Evicted, *size), "{at}: {n}");
            records.push(n);
        }
        if sc
            .open_footer(&*f.meta, f.ovh, ContainerKind::Segment, *seg)
            .is_some()
        {
            sidecars.push(n);
        }
    }
    let got = Exp {
        absent,
        records,
        sidecars,
    };
    assert_eq!(&got, exp, "{at}: the state after the kill");
    for dir in [root.join("cache"), root.join("cache").join("foot")] {
        for e in std::fs::read_dir(&dir).expect("cache dir").flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "{at}: a temp file {name} is left");
        }
    }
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
        for (point, hits) in POINTS {
            let total = counts.get(point).copied().unwrap_or(0);
            assert_eq!(
                total, hits,
                "{f:?}: {point} is hit as often as the model says (all of it is covered)"
            );
            for hit in 1..=total {
                let dir = Scratch::new();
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
                let hit_n = usize::try_from(hit).expect("small");

                // The exact state, by the model, then the invariant (a missing
                // file has its record, size and an opening sidecar).
                check_state(&f, &root, &p, &expect(point, hit_n), &at);
                check_invariant(&f, &root, &p, &at);
                let b = read_all_from_tier(&f, dir.path(), &root, &p, &at);
                // A record whose file is still there is undone (design 8
                // step 1), by the reconcile itself; then the door goes on
                // from the kill. The model: exactly the segments that have
                // both a file and a record, and none that lost its file.
                let inv = b.tier.inventory().expect("inventory");
                // Which open read empty: the tier's (here) or the checker's.
                let opened = b.tier.status().inventory.expect("inventory stats");
                let exp_records = expect(point, hit_n).records.len();
                if exp_records > 0 {
                    assert!(
                        !opened.bad_at_open,
                        "{at}: the tier's inventory was missing or bad at open\n{}",
                        inventory_report(&root, inv)
                    );
                    assert_eq!(
                        usize::try_from(opened.entries).expect("small"),
                        exp_records,
                        "{at}: the tier's inventory has the model's records\n{}",
                        inventory_report(&root, inv)
                    );
                }
                let mut model: Vec<_> = p
                    .segs
                    .iter()
                    .map(|(seg, _)| *seg)
                    .filter(|seg| {
                        b.tier.size(*seg).expect("size").is_some() && inv.get(*seg).is_some()
                    })
                    .collect();
                model.sort();
                let mut done = lunix_cache::evict::restart::reconcile(&b.tier)
                    .expect("reconcile")
                    .forgotten;
                done.sort();
                assert_eq!(
                    done, model,
                    "{at}: the reconcile forgot the model's records"
                );
                for (seg, _) in &p.segs {
                    assert!(
                        !(b.tier.size(*seg).expect("size").is_some() && inv.get(*seg).is_some()),
                        "{at}: a record is left beside a file"
                    );
                }
                for (seg, _) in &p.segs {
                    if b.tier.size(*seg).expect("size").is_some() {
                        b.charge_segment(*seg);
                        let r = b.tier.evict_segment(*seg).expect("evict after the kill");
                        assert!(matches!(r, EvictOutcome::Evicted { .. }), "{at}: {r:?}");
                    }
                }
                // Every segment is evicted by now, each with its record.
                let end = b.tier.status().inventory.expect("inventory stats");
                assert_eq!(
                    end.entries,
                    3,
                    "{at}: the tier's inventory at the end\n{}",
                    inventory_report(&root, inv)
                );
                drop(b);
                check_invariant(&f, &root, &p, &format!("{at} (after going on)"));
            }
        }
    }
    assert!(kills >= 25 * cells().len(), "{kills} kills");
}

/// The points are registered once each and every one has a kill cell here.
#[test]
fn the_evict_points_are_registered_once() {
    let registered = lunix_iface::crashpoint::registered();
    for (p, _) in POINTS {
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
    for p in [
        "evict.before_sidecar",
        "evict.before_unlink",
        "evict.after_unlink",
    ] {
        assert!(
            src.contains(&format!("crashpoint!(\"{p}\")")),
            "{p} is not in the door any more"
        );
    }
}
