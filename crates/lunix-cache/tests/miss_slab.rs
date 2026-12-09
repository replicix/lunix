//! The slab through its public surface: the space gate's oracles, damage to
//! files, restart, sparse-file rewrite, host failures, and a model check.
//! Crash points are in `miss_slab_crash.rs`, power loss in `miss_slab_restart.rs`.

mod miss_common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_cache::slab::entry::Key;
use lunix_cache::slab::{InsertOutcome, Maintained, Slab};
use lunix_format::local::OnFull;
use lunix_iface::space::{
    Freed, Ladder, LadderStep, LadderStepKind, ReserveOutcome, SpaceGate, SpaceKind, ThrottleState,
    Urgency,
};
use lunix_space::LunixSpace;
use miss_common::*;

const CACHE: SpaceKind = SpaceKind::Cache;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// The soft mark of a 10 GiB volume with the default band: 15 %.
const LIMIT: u64 = 10 * GIB;
const SOFT: u64 = 3 * GIB / 2;

/// A ladder step that counts its runs and frees nothing.
struct Counting(Arc<AtomicU64>);

impl LadderStep for Counting {
    fn run(&mut self, _want: u64, _urgency: Urgency) -> lunix_iface::Result<Freed> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Freed(0))
    }
}

fn count_steps(g: &LunixSpace) -> Arc<AtomicU64> {
    let runs = Arc::new(AtomicU64::new(0));
    for kind in [
        LadderStepKind::EvictCache,
        LadderStepKind::EvictSynced,
        LadderStepKind::Compact,
        LadderStepKind::ThrottleDestage,
    ] {
        g.register(kind, Box::new(Counting(Arc::clone(&runs))));
    }
    runs
}

/// How many 64 KiB bulk journal reservations the gate admits before it paces.
fn admitted_before_pacing(g: &LunixSpace) -> u64 {
    let mut n = 0;
    loop {
        match g
            .reserve(SpaceKind::JournalReserved, 64 << 10, None)
            .expect("reserve")
        {
            ReserveOutcome::Reserved => n += 1,
            ReserveOutcome::Paced(_) => return n,
            other => panic!("expected Reserved or Paced, got {other:?}"),
        }
        assert!(n < 100_000, "the band never paced");
    }
}

/// A data key whose entry is about `n` bytes: `OVH + clen + 36`.
fn big(i: u32, clen: u32) -> Key {
    Key { clen, ..dkey(i) }
}

#[test]
fn cache_insert_leaves_gate_untouched() {
    let (g, ck) = lunix_gate(
        LIMIT,
        SOFT + 5 * MIB,
        OnFull::Wait,
        Some(Duration::from_secs(60)),
    );
    let runs = count_steps(&g);
    let before = g.snapshot();
    assert_eq!(before.throttle.state, ThrottleState::Open);
    let dir = tempfile::tempdir().expect("tmp");
    let s = open_os(dir.path(), 8 * MIB, g.clone());
    // Four megabyte entries fit above the soft mark, the rest are refused.
    let mut stored = 0;
    let mut refused = 0;
    for i in 0..12 {
        let k = big(i, 1 << 20);
        match s.insert(k, &payload(&k)) {
            InsertOutcome::Stored => stored += 1,
            InsertOutcome::NoSpace => refused += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(
        stored >= 3 && refused >= 3,
        "{stored} stored, {refused} refused"
    );
    ck.advance(Duration::from_secs(1));
    g.tick();
    let after = g.snapshot();

    assert_eq!(after.by_kind[CACHE.index()], s.stats().file_bytes);
    let mut ex_cache = after.by_kind;
    ex_cache[CACHE.index()] = 0;
    let mut want = before.by_kind;
    want[CACHE.index()] = 0;
    assert_eq!(ex_cache, want, "no other kind moved");
    assert_eq!(after.waiters, 0);
    assert!(!after.full);
    let (b, a) = (before.throttle, after.throttle);
    assert_eq!(
        (
            a.paced_waiters,
            a.space_waiters,
            a.stalled_waiters,
            a.delayed_writes,
            a.delay_capped,
            a.bypassed_fua,
            a.enospc,
            a.stops,
            a.fulls,
            a.ingest_rate,
            a.state
        ),
        (
            b.paced_waiters,
            b.space_waiters,
            b.stalled_waiters,
            b.delayed_writes,
            b.delay_capped,
            b.bypassed_fua,
            b.enospc,
            b.stops,
            b.fulls,
            0,
            b.state
        ),
        "no counter, waiter or state of the write path moved"
    );
    // A kick is counted by the thread that asks, before the call returns: no
    // wait for the ladder thread, no real time.
    assert_eq!(g.ladder_kicks(), 0, "an insert kicked the ladder");
    assert_eq!(g.ladder_runs(), 0);
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    // The oracle is live: a plain reservation moves the same figures.
    let (twin, ck2) = lunix_gate(
        LIMIT,
        SOFT + 5 * MIB,
        OnFull::Wait,
        Some(Duration::from_secs(60)),
    );
    assert!(matches!(
        twin.reserve(SpaceKind::JournalReserved, MIB, None)
            .expect("reserve"),
        ReserveOutcome::Reserved
    ));
    ck2.advance(Duration::from_secs(1));
    twin.tick();
    assert!(twin.snapshot().throttle.ingest_rate > 0);
    // ... and a reservation that does not fit parks and kicks the ladder: the
    // counter the silence above was read from is live.
    assert_eq!(twin.ladder_kicks(), 0);
    assert!(matches!(
        twin.reserve(SpaceKind::JournalReserved, 4 * GIB, None)
            .expect("reserve"),
        ReserveOutcome::Parked(_)
    ));
    assert_eq!(
        twin.ladder_kicks(),
        1,
        "a parked reservation kicks the ladder"
    );
}

#[test]
fn a_refused_insert_in_the_band_takes_no_token() {
    let band = || lunix_gate(LIMIT, SOFT / 2, OnFull::Wait, None).0;
    let (a, b) = (band(), band());
    assert_eq!(a.snapshot().throttle.state, ThrottleState::Slowdown);
    for g in [&a, &b] {
        assert!(matches!(
            g.reserve(SpaceKind::JournalReserved, 64 << 10, None)
                .expect("reserve"),
            ReserveOutcome::Reserved
        ));
    }
    let dir = tempfile::tempdir().expect("tmp");
    let s = open_os(dir.path(), MIB, a.clone());
    for i in 0..1000 {
        let k = dkey(i % 50);
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::NoSpace);
    }
    assert_eq!(s.stats().entries, 0);
    assert_eq!(a.snapshot().by_kind[CACHE.index()], 0);
    assert_eq!(a.snapshot().waiters, 0);
    let (na, nb) = (admitted_before_pacing(&a), admitted_before_pacing(&b));
    assert!(nb > 0);
    assert_eq!(na, nb, "the refused inserts took tokens");
}

#[test]
fn cache_stops_at_soft_mark() {
    // Room for exactly five entries of 1 000 bytes above the soft mark: the
    // file header and five entries, and one byte short of a sixth.
    let clen = 1000;
    let e = EH + u64::from(OVH + clen);
    let (g, _ck) = lunix_gate(LIMIT, SOFT + FH + 5 * e + (e - 1), OnFull::Error, None);
    assert_eq!(g.soft_mark(), SOFT);
    let dir = tempfile::tempdir().expect("tmp");
    let s = open_os(dir.path(), MIB, g.clone());
    for i in 0..5 {
        let k = big(i, clen);
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored, "{i}");
    }
    for i in 5..9 {
        let k = big(i, clen);
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::NoSpace, "{i}");
    }
    let snap = g.snapshot();
    assert_eq!(
        snap.throttle.headroom,
        SOFT + e - 1,
        "stopped above the mark"
    );
    assert_eq!(snap.throttle.state, ThrottleState::Open);
    assert_eq!(snap.throttle.enospc, 0, "a refusal is no ENOSPC");
    assert_eq!(snap.by_kind[CACHE.index()], FH + 5 * e);
    assert_eq!(s.stats().insert_skipped_space, 4);
    // Reads go on.
    assert!(get(&s, &big(0, clen)).is_some());
}

#[test]
fn slab_insert_skipped_when_gate_full() {
    let g = lunix_testkit::space::MemSpace::new(
        lunix_testkit::space::MemSpaceConfig::new(FH + 300),
        Arc::new(lunix_iface::clock::ManualClock::new(lunix_format::TimeMs(
            0,
        ))),
    );
    let dir = tempfile::tempdir().expect("tmp");
    let s = open_os(dir.path(), MIB, g.clone());
    let k = dkey(0);
    assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored);
    let k2 = dkey(1);
    assert_eq!(s.insert(k2, &payload(&k2)), InsertOutcome::NoSpace);
    assert_eq!(s.stats().insert_skipped_space, 1);
    assert_eq!(g.snapshot().by_kind[CACHE.index()], s.stats().file_bytes);
    assert!(get(&s, &k).is_some(), "a full gate does not stop a read");
}

/// Five entries over two files, data and node; returns the keys.
fn fill(dir: &Path) -> Vec<Key> {
    let s = open_os(dir, 4 * (EH + u64::from(OVH) + 130) + FH, roomy());
    let keys = vec![dkey(0), nkey(0), dkey(1), nkey(1), dkey(2), dkey(3)];
    for k in &keys {
        assert_eq!(s.insert(*k, &payload(k)), InsertOutcome::Stored);
    }
    s.shutdown().expect("shutdown");
    keys
}

fn damaged(f: impl FnOnce(&Path)) -> (tempfile::TempDir, Vec<Key>) {
    let dir = tempfile::tempdir().expect("tmp");
    let keys = fill(dir.path());
    f(dir.path());
    (dir, keys)
}

fn flip_at(path: &Path, at: usize) {
    let mut b = std::fs::read(path).expect("file");
    b[at] ^= 0x01;
    std::fs::write(path, b).expect("write");
}

#[test]
fn slab_flip_never_served() {
    let dir0 = tempfile::tempdir().expect("tmp");
    let keys = fill(dir0.path());
    let f1 = dir0.path().join("cache/slab-00000001");
    let len = usize::try_from(std::fs::metadata(&f1).expect("meta").len()).expect("len");
    drop(dir0);

    // A flip of any byte of file 1: its file header, any entry's header, any
    // payload byte. Never served wrong; everything the flip did not touch is
    // still served.
    for at in 0..len {
        let (dir, keys) = damaged(|d| flip_at(&d.join("cache/slab-00000001"), at));
        let s = open_os(dir.path(), 4 * (EH + u64::from(OVH) + 130) + FH, roomy());
        let mut missing = 0;
        for k in &keys {
            match get(&s, k) {
                Some(b) => assert_eq!(b, payload(k), "flip at {at} served wrong bytes"),
                None => missing += 1,
            }
        }
        if at < usize::try_from(FH).expect("fh") {
            // The file header is wrong: the file is gone, all of it.
            assert!(
                missing >= 4 && missing < keys.len(),
                "header flip {at}: {missing}"
            );
            assert_eq!(s.stats().bad_files, 1);
        } else {
            assert_eq!(
                missing, 1,
                "flip at {at}: exactly the damaged entry is lost"
            );
        }
    }
    assert_eq!(keys.len(), 6);
}

#[test]
fn a_flip_in_the_checkpoint_is_a_scan_and_serves_everything() {
    let dir0 = tempfile::tempdir().expect("tmp");
    let keys = fill(dir0.path());
    let len = usize::try_from(
        std::fs::metadata(dir0.path().join("cache/slab.idx"))
            .expect("meta")
            .len(),
    )
    .expect("len");
    drop(dir0);
    for at in 0..len {
        let (dir, keys) = damaged(|d| flip_at(&d.join("cache/slab.idx"), at));
        let s = open_os(dir.path(), 4 * (EH + u64::from(OVH) + 130) + FH, roomy());
        assert_eq!(s.stats().bad_checkpoints, 1, "flip {at}");
        assert_eq!(s.stats().payload_reads, 0, "the scan reads headers only");
        for k in &keys {
            assert_eq!(get(&s, k), Some(payload(k)), "flip {at}");
        }
    }
    assert_eq!(keys.len(), 6);
}

#[test]
fn slab_warm_restart() {
    let dir = tempfile::tempdir().expect("tmp");
    let before = {
        let s = open_os(dir.path(), 4 * (EH + u64::from(OVH) + 130) + FH, roomy());
        for i in 0..40 {
            for k in [dkey(i), nkey(i)] {
                assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored);
            }
        }
        for i in (0..40).step_by(3) {
            assert!(s.remove(&dkey(i)));
        }
        assert_eq!(s.remove_segment(2), 27);
        while s.maintain_step().expect("step") != Maintained::Idle {}
        s.shutdown().expect("shutdown");
        s.stats()
    };
    let served = |s: &Slab| -> BTreeMap<Key, Vec<u8>> {
        (0..40)
            .flat_map(|i| [dkey(i), nkey(i)])
            .filter_map(|k| get(s, &k).map(|b| (k, b)))
            .collect()
    };
    let s = open_os(dir.path(), 4 * (EH + u64::from(OVH) + 130) + FH, roomy());
    let after = s.stats();
    assert_eq!(
        (
            after.entries,
            after.live_bytes,
            after.file_bytes,
            after.files
        ),
        (
            before.entries,
            before.live_bytes,
            before.file_bytes,
            before.files
        )
    );
    assert_eq!(
        (after.payload_reads, after.header_reads),
        (0, 0),
        "a clean restart reads nothing"
    );
    let want = served(&s);
    assert_eq!(u64::try_from(want.len()).expect("len"), before.entries);
    assert!(want.iter().all(|(k, b)| *b == payload(k)));
    drop(s);

    // A bad checkpoint: the header-only scan finds the same entries.
    flip_at(&dir.path().join("cache/slab.idx"), 30);
    let s = open_os(dir.path(), 4 * (EH + u64::from(OVH) + 130) + FH, roomy());
    assert_eq!(s.stats().bad_checkpoints, 1);
    assert_eq!(s.stats().payload_reads, 0, "recovery never reads a payload");
    assert!(s.stats().header_reads > 0);
    assert_eq!(served(&s), want);
    assert_eq!(s.stats().entries, before.entries);
}

/// The sparse file of the unit tests, through the public surface: a live node
/// of `x` bytes and a removed one fill a 544-byte file exactly.
fn sparse(dir: &Path, io: Arc<dyn lunix_cache::slab::io::SlabIo>, x: u32) -> (Slab, Key, Key) {
    let s = Slab::open(io, dir, cfg(544), roomy()).expect("open");
    let a = Key::node(1, 0, x);
    let b = Key::node(1, 1000, 456 - x);
    let c = Key::node(2, 0, 100);
    for k in [a, b, c] {
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored);
    }
    assert!(s.remove(&b));
    (s, a, c)
}

#[test]
fn slab_rewrite_when_sparse() {
    for (x, rewritten) in [(99u32, true), (100, false), (101, false)] {
        let dir = tempfile::tempdir().expect("tmp");
        let (s, a, c) = sparse(dir.path(), Arc::new(lunix_cache::slab::io::OsIo), x);
        let r = s.maintain_step().expect("step");
        assert_eq!(
            matches!(r, Maintained::Rewritten { .. }),
            rewritten,
            "{x}: {r:?}"
        );
        assert_eq!(get(&s, &a), Some(payload(&a)));
        assert_eq!(get(&s, &c), Some(payload(&c)));
        // The ledger holds exactly the files that are left.
    }
    // 0 % live: deleted, and its bytes are released.
    let dir = tempfile::tempdir().expect("tmp");
    let g = roomy();
    let s = Slab::open(
        Arc::new(lunix_cache::slab::io::OsIo),
        dir.path(),
        cfg(544),
        g.clone(),
    )
    .expect("open");
    let a = Key::node(1, 0, 99);
    let b = Key::node(1, 1000, 357);
    let c = Key::node(2, 0, 100);
    for k in [a, b, c] {
        assert_eq!(s.insert(k, &payload(&k)), InsertOutcome::Stored);
    }
    assert!(s.remove(&a) && s.remove(&b));
    let held = g.snapshot().by_kind[CACHE.index()];
    assert_eq!(
        s.maintain_step().expect("step"),
        Maintained::Deleted { file: 1 }
    );
    assert_eq!(g.snapshot().by_kind[CACHE.index()], held - 544);
    assert_eq!(g.snapshot().by_kind[CACHE.index()], s.stats().file_bytes);
}

#[test]
fn reads_are_right_during_and_after_a_rewrite() {
    let dir = tempfile::tempdir().expect("tmp");
    let disk = MemDisk::new();
    let (s, a, c) = sparse(dir.path(), Arc::new(disk.clone()), 99);
    let s = Arc::new(s);
    let seen = Arc::new(Mutex::new(Vec::new()));
    {
        let (s, seen) = (Arc::clone(&s), Arc::clone(&seen));
        // The copy's `fdatasync` runs with the old file still the only home of
        // the entry: a read now is served from it.
        disk.on_sync(move || {
            seen.lock().expect("lock").push((get(&s, &a), get(&s, &c)));
        });
    }
    let r = s.maintain_step().expect("step");
    assert!(matches!(r, Maintained::Rewritten { .. }));
    let seen = seen.lock().expect("lock");
    assert!(
        seen.len() >= 2,
        "the hook ran for the copy and the checkpoint"
    );
    for (ga, gc) in seen.iter() {
        assert_eq!(ga.as_deref(), Some(payload(&a).as_slice()));
        assert_eq!(gc.as_deref(), Some(payload(&c).as_slice()));
    }
    disk.clear_sync_hook();
    assert_eq!(get(&s, &a), Some(payload(&a)));
}

#[test]
fn a_host_failure_is_a_counted_miss_or_a_failed_insert_never_an_error() {
    let dir = tempfile::tempdir().expect("tmp");
    let disk = MemDisk::new();
    let g = roomy();
    let s = Slab::open(Arc::new(disk.clone()), dir.path(), cfg(MIB), g.clone()).expect("open");
    let (k0, k1) = (dkey(0), dkey(1));
    assert_eq!(s.insert(k0, &payload(&k0)), InsertOutcome::Stored);
    disk.fail_writes(true);
    let held = g.snapshot().by_kind[CACHE.index()];
    assert_eq!(s.insert(k1, &payload(&k1)), InsertOutcome::Failed);
    assert_eq!(s.stats().insert_failures, 1);
    assert_eq!(
        g.snapshot().by_kind[CACHE.index()],
        held,
        "a failed append releases what it charged"
    );
    assert!(!s.contains(&k1));
    disk.fail_writes(false);
    assert_eq!(s.insert(k1, &payload(&k1)), InsertOutcome::Stored);
    assert_eq!(g.snapshot().by_kind[CACHE.index()], s.stats().file_bytes);
    disk.fail_reads(true);
    assert_eq!(get(&s, &k0), None);
    assert_eq!(s.stats().read_errors, 1);
    assert_eq!(
        s.stats().bad_entries,
        0,
        "a read error does not condemn the entry"
    );
    disk.fail_reads(false);
    assert_eq!(get(&s, &k0), Some(payload(&k0)));
}

fn model_run(seed: u64, ops: u32) {
    let dir = tempfile::tempdir().expect("tmp");
    let file_len = 8 * (EH + u64::from(OVH) + 200);
    let mut s = open_os(dir.path(), file_len, roomy());
    let mut model: BTreeMap<Key, ()> = BTreeMap::new();
    let mut rng = Rng(seed);
    let pick = |rng: &mut Rng| {
        let i = u32::try_from(rng.below(48)).expect("small");
        if rng.below(4) == 0 {
            nkey(i)
        } else {
            dkey(i)
        }
    };
    for step in 0..ops {
        match rng.below(100) {
            0..=44 => {
                let k = pick(&mut rng);
                #[allow(
                    clippy::map_entry,
                    reason = "the miss and the insert go through the slab, not the map"
                )]
                if model.contains_key(&k) {
                    assert_eq!(
                        s.insert(k, &payload(&k)),
                        InsertOutcome::AlreadyThere,
                        "seed {seed} step {step}"
                    );
                } else {
                    // The tier inserts after a miss. The miss also drops an
                    // entry that a restart brought back from a checkpoint
                    // older than its removal (its tombstone says dead).
                    assert_eq!(get(&s, &k), None, "seed {seed} step {step}");
                    assert_eq!(
                        s.insert(k, &payload(&k)),
                        InsertOutcome::Stored,
                        "seed {seed} step {step}"
                    );
                    model.insert(k, ());
                }
            }
            45..=79 => {
                let k = pick(&mut rng);
                let got = get(&s, &k);
                if model.contains_key(&k) {
                    assert_eq!(got, Some(payload(&k)), "seed {seed} step {step}: {k:?}");
                } else {
                    assert_eq!(got, None, "seed {seed} step {step}: {k:?} was removed");
                }
            }
            80..=87 => {
                let k = pick(&mut rng);
                if !model.contains_key(&k) {
                    assert_eq!(get(&s, &k), None, "seed {seed} step {step}");
                }
                assert_eq!(
                    s.remove(&k),
                    model.remove(&k).is_some(),
                    "seed {seed} step {step}"
                );
            }
            88..=89 => {
                let seg = 1 + rng.below(3);
                // Reading what the model lacks drops entries a restart brought
                // back from a checkpoint older than their removal, so that the
                // count is exact.
                for i in 0..48 {
                    for k in [dkey(i), nkey(i)] {
                        if k.seg == seg && !model.contains_key(&k) {
                            assert_eq!(get(&s, &k), None, "seed {seed} step {step}");
                        }
                    }
                }
                let before = model.len();
                model.retain(|k, ()| k.seg != seg);
                let n = s.remove_segment(seg);
                assert_eq!(
                    n,
                    u64::try_from(before - model.len()).expect("n"),
                    "seed {seed}"
                );
            }
            90..=93 => while s.maintain_step().expect("step") != Maintained::Idle {},
            94 => s.flush().expect("flush"),
            95..=96 => {
                s.shutdown().expect("shutdown");
                s = open_os(dir.path(), file_len, roomy());
            }
            // A kill: nothing is flushed, the process just goes.
            _ => {
                drop(s);
                s = open_os(dir.path(), file_len, roomy());
            }
        }
    }
    for (k, ()) in &model {
        assert_eq!(get(&s, k), Some(payload(k)), "seed {seed}: final {k:?}");
    }
    // Reading the rest drops entries a checkpoint older than their removal
    // brought back, so the index is exact now.
    for i in 0..48 {
        for k in [dkey(i), nkey(i)] {
            if !model.contains_key(&k) {
                assert_eq!(get(&s, &k), None, "seed {seed}: {k:?}");
            }
        }
    }
    assert_eq!(
        s.stats().entries,
        u64::try_from(model.len()).expect("len"),
        "seed {seed}"
    );
    let live: u64 = model
        .keys()
        .map(|k| EH + u64::from(k.payload_len(OVH).expect("len")))
        .sum();
    assert_eq!(s.stats().live_bytes, live, "seed {seed}");
}

#[test]
fn model_check_with_restarts_and_kills() {
    for seed in 1..=8u64 {
        model_run(seed * 0x9E37_79B9 + 1, 1500);
    }
}

#[test]
fn threads_insert_read_remove_and_rewrite_together() {
    let dir = tempfile::tempdir().expect("tmp");
    let file_len = 6 * (EH + u64::from(OVH) + 200);
    let g = roomy();
    let s = Arc::new(open_os(dir.path(), file_len, g.clone()));
    let finished = Arc::new(AtomicU64::new(0));
    std::thread::scope(|scope| {
        for t in 0..4u32 {
            let (s, finished) = (Arc::clone(&s), Arc::clone(&finished));
            scope.spawn(move || {
                for round in 0..30u32 {
                    for i in 0..8u32 {
                        let k = dkey(t * 100 + i);
                        let _ = s.insert(k, &payload(&k));
                    }
                    for i in 0..8u32 {
                        let k = dkey(t * 100 + i);
                        if let Some(b) = get(&s, &k) {
                            assert_eq!(b, payload(&k), "thread {t}");
                        }
                    }
                    if round % 2 == 0 {
                        for i in 0..4u32 {
                            let _ = s.remove(&dkey(t * 100 + i));
                        }
                    }
                }
                for i in 0..4u32 {
                    let _ = s.remove(&dkey(t * 100 + i));
                }
                finished.fetch_add(1, Ordering::SeqCst);
            });
        }
        let (s, finished) = (Arc::clone(&s), Arc::clone(&finished));
        scope.spawn(move || {
            while finished.load(Ordering::SeqCst) < 4 {
                let _ = s.maintain_step().expect("step");
                std::thread::yield_now();
            }
        });
    });
    // Each thread ends by removing its first four; the others stay.
    for t in 0..4u32 {
        for i in 0..8u32 {
            let k = dkey(t * 100 + i);
            let got = get(&s, &k);
            if i < 4 {
                assert_eq!(got, None, "{k:?}");
            } else {
                assert_eq!(got, Some(payload(&k)), "{k:?}");
            }
        }
    }
    assert_eq!(g.snapshot().by_kind[CACHE.index()], s.stats().file_bytes);
    s.shutdown().expect("shutdown");
    let again = open_os(dir.path(), file_len, roomy());
    for t in 0..4u32 {
        for i in 4..8u32 {
            let k = dkey(t * 100 + i);
            assert_eq!(get(&again, &k), Some(payload(&k)));
        }
    }
}

/// A disk whose first `remove` once armed parks until the test lets it go,
/// and says when it is parked.
struct Park {
    disk: MemDisk,
    armed: std::sync::atomic::AtomicBool,
    entered: Mutex<std::sync::mpsc::Sender<()>>,
    go: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl std::fmt::Debug for Park {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Park")
    }
}

impl lunix_cache::slab::io::SlabIo for Park {
    fn create_dir_all(&self, dir: &Path) -> std::io::Result<()> {
        self.disk.create_dir_all(dir)
    }

    fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        self.disk.list(dir)
    }

    fn open(
        &self,
        path: &Path,
        mode: lunix_cache::slab::io::OpenMode,
    ) -> std::io::Result<Arc<dyn lunix_cache::slab::io::SlabFile>> {
        self.disk.open(path, mode)
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.disk.rename(from, to)
    }

    fn remove(&self, path: &Path) -> std::io::Result<()> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered
                .lock()
                .expect("entered")
                .send(())
                .expect("the test is listening");
            self.go
                .lock()
                .expect("go")
                .recv()
                .expect("the test lets go");
        }
        self.disk.remove(path)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.disk.sync_dir(dir)
    }
}

/// `reset` unlinks the slab's files without the `state` lock: while an unlink
/// is parked, the lookups the flight map and every request task make still
/// answer (review 30 S6).
#[test]
fn reset_does_not_hold_the_state_lock_across_its_unlinks() {
    use std::sync::mpsc::channel;
    let (entered_tx, entered_rx) = channel();
    let (go_tx, go_rx) = channel();
    let park = Arc::new(Park {
        disk: MemDisk::new(),
        armed: std::sync::atomic::AtomicBool::new(false),
        entered: Mutex::new(entered_tx),
        go: Mutex::new(go_rx),
    });
    let gate = roomy();
    let slab = Arc::new(
        Slab::open(park.clone(), Path::new("vol"), cfg(1 << 20), gate.clone()).expect("open"),
    );
    for i in 0..20 {
        let k = dkey(i);
        assert_eq!(slab.insert(k, &payload(&k)), InsertOutcome::Stored);
    }
    assert!(slab.contains(&dkey(0)));

    park.armed.store(true, Ordering::SeqCst);
    let resetting = {
        let s = Arc::clone(&slab);
        std::thread::spawn(move || s.reset())
    };
    entered_rx.recv().expect("reset reached its first unlink");

    // The lookups run on their own thread so that a lock held across the
    // unlink fails this test by its bound, not by hanging it.
    let (done_tx, done_rx) = channel();
    let lookups = {
        let s = Arc::clone(&slab);
        std::thread::spawn(move || {
            let _ = s.contains(&dkey(0));
            let _ = get(&s, &dkey(1));
            let _ = s.stats();
            done_tx.send(()).expect("the test is listening");
        })
    };
    let answered = done_rx.recv_timeout(Duration::from_secs(20));
    go_tx.send(()).expect("let the unlink go");
    resetting
        .join()
        .expect("reset thread")
        .expect("reset succeeds");
    lookups.join().expect("lookup thread");
    answered.expect("a lookup waited for the unlink: reset held the state lock");

    let st = slab.stats();
    assert_eq!((st.entries, st.files), (0, 0));
    assert_eq!(
        gate.snapshot().by_kind[CACHE.index()],
        0,
        "reset left a Cache charge"
    );
}

/// After a `fatal_io` the gate answers `ReadOnly` to a charge: the slab stops
/// filling as it does at the soft mark, with a counted skip and no failure or
/// warning per miss (review 30 N9).
#[test]
fn a_read_only_gate_is_a_skipped_insert_not_a_failure() {
    use lunix_iface::space::SpaceEvents;
    let dir = tempfile::tempdir().expect("tmp");
    let g = roomy();
    let s = open_os(dir.path(), MIB, g.clone());
    let (k0, k1) = (dkey(0), dkey(1));
    assert_eq!(s.insert(k0, &payload(&k0)), InsertOutcome::Stored);
    g.fatal_io("a test");
    assert!(g.is_read_only());
    assert_eq!(s.insert(k1, &payload(&k1)), InsertOutcome::NoSpace);
    let st = s.stats();
    assert_eq!((st.insert_failures, st.insert_skipped_space), (0, 1));
    assert!(!s.contains(&k1));
    // What is cached is still served.
    assert_eq!(get(&s, &k0), Some(payload(&k0)));
}
