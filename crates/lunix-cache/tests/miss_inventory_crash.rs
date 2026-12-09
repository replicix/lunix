//! A kill (`SIGKILL`) at each crash point of the inventory and the footer
//! sidecars, at the first, a middle and the last hit of it. The parent reopens
//! what the child left: the open never fails, the inventory is exactly the
//! state before or after the step that was running, a sidecar that opens is
//! the right footer, and what the child saw acknowledged is there. Also the
//! registry check of every crash point of the crate. Needs
//! `--features crashpoints`.
#![cfg(feature = "crashpoints")]

mod miss_common;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use lunix_cache::inventory::sidecar::Sidecars;
use lunix_cache::inventory::{Entry, Inventory, State};
use lunix_cache::slab::io::OsIo;
use lunix_cache::tier::footer::{open_footer, parse_trailer, Footer};
use lunix_format::segment::ContainerKind;
use lunix_format::{CryptoMode, ObjId};
use lunix_s3::{ListEntry, ListPage};
use miss_common::real::{build, fixture, obj, Built, Fixture};

const POINTS: [&str; 4] = [
    "inventory.before_rename",
    "inventory.after_write",
    "sidecar.before_rename",
    "sidecar.after_write",
];

type Inv = (BTreeMap<ObjId, Entry>, bool);

/// The steps of the workload.
#[derive(Clone, Copy, Debug)]
enum Step {
    Evict(u64, u64),
    Remote(u64, u64),
    Forget(u64),
    Rebuild,
    Put(u64),
    Remove(u64),
}

const STEPS: [Step; 12] = [
    Step::Evict(1, 10),
    Step::Evict(2, 20),
    Step::Forget(1),
    Step::Remote(3, 30),
    Step::Rebuild,
    Step::Evict(6, 66),
    Step::Forget(7),
    Step::Put(100),
    Step::Put(101),
    Step::Put(100),
    Step::Remove(101),
    Step::Put(101),
];

fn listed() -> Vec<(String, u64)> {
    (4..=7u64)
        .map(|i| (format!("segments/{}", obj(i)), i * 11))
        .collect()
}

fn local() -> BTreeSet<ObjId> {
    [obj(5)].into()
}

fn containers(f: &Fixture) -> BTreeMap<u64, Built> {
    [100u64, 101]
        .into_iter()
        .map(|i| (i, build(f, ContainerKind::Segment, obj(i), i, 3)))
        .collect()
}

fn footer_of(f: &Fixture, b: &Built) -> Footer {
    let size = u64::try_from(b.object.len()).expect("len");
    let t = parse_trailer(b.trailer_bytes(), Some(size), b.kind, b.id).expect("trailer");
    open_footer(&*f.meta, f.ovh, b.kind, b.id, &t, b.envelope()).expect("footer")
}

/// The model: the inventory and the sidecar ids after the first `n` steps.
fn model(n: usize) -> (Inv, BTreeSet<u64>) {
    let mut inv: BTreeMap<ObjId, Entry> = BTreeMap::new();
    let mut listed_flag = false;
    let mut foot = BTreeSet::new();
    for step in STEPS.iter().take(n) {
        match *step {
            Step::Evict(i, s) => {
                inv.insert(
                    obj(i),
                    Entry {
                        size: s,
                        state: State::Evicted,
                    },
                );
            }
            Step::Remote(i, s) => {
                inv.entry(obj(i))
                    .and_modify(|e| e.size = s)
                    .or_insert(Entry {
                        size: s,
                        state: State::Remote,
                    });
            }
            Step::Forget(i) => {
                inv.remove(&obj(i));
            }
            Step::Rebuild => {
                let old = inv.clone();
                inv.clear();
                for (k, s) in listed() {
                    let id: ObjId = k
                        .strip_prefix("segments/")
                        .expect("prefix")
                        .parse()
                        .expect("id");
                    if local().contains(&id) {
                        continue;
                    }
                    let state = old.get(&id).map_or(State::Remote, |e| e.state);
                    inv.insert(id, Entry { size: s, state });
                }
                listed_flag = true;
            }
            Step::Put(i) => {
                foot.insert(i);
            }
            Step::Remove(i) => {
                foot.remove(&i);
            }
        }
    }
    ((inv, listed_flag), foot)
}

fn log(path: &Path, line: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("progress");
    f.write_all(format!("{line}\n").as_bytes()).expect("log");
}

#[test]
fn child_body() {
    let (Some(dir), Some(progress)) = (
        std::env::var_os("MISS_INV_CHILD_DIR"),
        std::env::var_os("MISS_INV_PROGRESS"),
    ) else {
        return;
    };
    let (dir, progress) = (Path::new(&dir), Path::new(&progress));
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let built = containers(&f);
    let inv = Inventory::open(Arc::new(OsIo), dir).expect("inventory");
    let sc = Sidecars::open(Arc::new(OsIo), dir).expect("sidecars");
    for (n, step) in STEPS.iter().enumerate() {
        log(progress, &format!("S {n}"));
        match *step {
            Step::Evict(i, s) => inv.mark_evicted(obj(i), s).expect("evict"),
            Step::Remote(i, s) => inv.mark_remote(obj(i), s).expect("remote"),
            Step::Forget(i) => {
                inv.forget(obj(i)).expect("forget");
            }
            Step::Rebuild => {
                let names = listed();
                inv.rebuild(&local(), &mut |_| {
                    Ok(ListPage {
                        entries: names
                            .iter()
                            .map(|(k, s)| ListEntry {
                                key: k.clone(),
                                size: *s,
                            })
                            .collect(),
                        next: None,
                    })
                })
                .expect("rebuild");
            }
            Step::Put(i) => {
                let b = &built[&i];
                let ft = footer_of(&f, b);
                sc.put(b.id, &ft.trailer, b.envelope()).expect("put");
            }
            Step::Remove(i) => {
                sc.remove(obj(i)).expect("remove");
            }
        }
        log(progress, &format!("A {n}"));
    }
    println!("survived");
    lunix_iface::crashpoint::dump_counts().expect("counts");
}

fn spawn(dir: &Path, progress: &Path, envs: &[(&str, &str)]) -> std::process::Output {
    let mut c = Command::new(std::env::current_exe().expect("exe"));
    c.args(["--exact", "child_body", "--nocapture", "--test-threads=1"])
        .env("MISS_INV_CHILD_DIR", dir)
        .env("MISS_INV_PROGRESS", progress);
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().expect("spawn child")
}

fn hit_counts() -> Vec<(String, u64)> {
    let dir = tempfile::tempdir().expect("tmp");
    let counts = dir.path().join("counts");
    let out = spawn(
        &dir.path().join("vol"),
        &dir.path().join("progress"),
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

fn hits_to_kill(total: u64) -> Vec<u64> {
    let mut v: BTreeSet<u64> = BTreeSet::new();
    if total <= 14 {
        v.extend(1..=total);
    } else {
        v.extend([1, 2, total / 2, total - 1, total]);
    }
    v.into_iter().collect()
}

#[test]
fn a_kill_at_any_crash_point_leaves_inventory_and_sidecars_that_are_right() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let built = containers(&f);
    let counts = hit_counts();
    let mut kills = 0;
    for point in POINTS {
        let total = counts
            .iter()
            .find(|(n, _)| n == point)
            .map_or(0, |(_, n)| *n);
        assert!(total > 0, "the workload never reaches {point}");
        for hit in hits_to_kill(total) {
            let dir = tempfile::tempdir().expect("tmp");
            let vol = dir.path().join("vol");
            let progress = dir.path().join("progress");
            let at = format!("{point}:{hit}");
            let out = spawn(&vol, &progress, &[("LUNIX_CRASH_AT", &at)]);
            assert_eq!(
                out.status.signal(),
                Some(9),
                "killed at {at}: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            kills += 1;
            let text = std::fs::read_to_string(&progress).unwrap_or_default();
            let started = text.lines().filter(|l| l.starts_with("S ")).count();
            let acked = text.lines().filter(|l| l.starts_with("A ")).count();
            assert!(started == acked || started == acked + 1, "{at}: {text}");

            let inv = Inventory::open(Arc::new(OsIo), &vol).expect("the inventory opens");
            let sc = Sidecars::open(Arc::new(OsIo), &vol).expect("the sidecars open");
            // The inventory is the state after the acknowledged steps or after
            // the one that was running.
            let got: Inv = (inv.entries().into_iter().collect(), inv.listed());
            let (a, _) = model(acked);
            let (b, _) = model(started);
            assert!(got == a.clone() || got == b.clone(), "{at}: {got:?}");
            if got != a {
                assert!(
                    started > acked,
                    "{at}: a step that never started took effect"
                );
            }
            // The sidecars: what opens is the right footer; what was
            // acknowledged is there.
            let (_, foot_a) = model(acked);
            let (_, foot_b) = model(started);
            for (id, b) in &built {
                let opened = sc.open_footer(&*f.meta, f.ovh, ContainerKind::Segment, b.id);
                if let Some(o) = &opened {
                    assert_eq!(*o, footer_of(&f, b), "{at}: {id}");
                }
                if foot_a.contains(id) && foot_b.contains(id) {
                    assert!(
                        opened.is_some(),
                        "{at}: sidecar {id} was stored and is gone"
                    );
                }
                if !foot_a.contains(id) && !foot_b.contains(id) {
                    assert!(opened.is_none(), "{at}: sidecar {id} was never stored");
                }
            }
            assert_eq!(sc.stats().bad, 0, "{at}: a torn sidecar");
            // Both go on from whatever the kill left.
            inv.mark_evicted(obj(50), 5).expect("a mark after a kill");
            let again = Inventory::open(Arc::new(OsIo), &vol).expect("reopen");
            assert_eq!(again.get(obj(50)).map(|e| e.size), Some(5), "{at}");
            for name in std::fs::read_dir(vol.join("cache"))
                .expect("cache")
                .flatten()
            {
                let n = name.file_name().to_string_lossy().into_owned();
                assert!(!n.ends_with(".tmp"), "{at}: {n} was left behind");
            }
        }
    }
    assert!(kills >= 12, "{kills} kills");
}

/// Every `crashpoint!` of the crate is registered and has a kill cell: its
/// name is in the `POINTS` list of a `miss_*_crash.rs` test.
#[test]
fn points_are_registered() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut literals = BTreeSet::new();
    let mut stack = vec![root.join("src")];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).expect("src").flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&p).expect("source");
                for part in text.split("crashpoint!(\"").skip(1) {
                    let name = part.split('"').next().expect("literal");
                    literals.insert(name.to_owned());
                }
            }
        }
    }
    assert!(literals.len() >= 10, "{literals:?}");
    let mut cells = String::new();
    for e in std::fs::read_dir(root.join("tests"))
        .expect("tests")
        .flatten()
    {
        let n = e.file_name().to_string_lossy().into_owned();
        if (n.starts_with("miss_") || n.starts_with("evict_")) && n.ends_with("_crash.rs") {
            cells.push_str(&std::fs::read_to_string(e.path()).expect("cell file"));
        }
    }
    let registered = lunix_iface::crashpoint::registered();
    for l in &literals {
        assert!(
            registered.contains(&l.as_str()),
            "{l} is not registered: {registered:?}"
        );
        assert!(cells.contains(&format!("\"{l}\"")), "{l} has no kill cell");
    }
    for p in POINTS {
        assert!(literals.contains(p), "{p} is not in the source any more");
    }
    lunix_iface::crashpoint::check_registry().expect("registry");
}
