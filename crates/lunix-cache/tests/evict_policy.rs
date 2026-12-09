//! M12 run A: the S3-FIFO policy on its own (memory only, no tier, no slab).
//! Own test binary: `policy_bytes_per_entry` installs a counting allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeSet;

use lunix_cache::evict::{FREQ_MAX, Policy, S3Fifo, Victim};
use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::slab::Origin;
use proptest::prelude::*;

/// Counts the live bytes the current thread allocated, so tests running in
/// parallel do not disturb a measurement.
struct Counting;

thread_local! {
    static LIVE: Cell<i64> = const { Cell::new(0) };
}

fn add_live(delta: i64) {
    // The thread-local may be gone while a thread exits: then nothing counts.
    let _ = LIVE.try_with(|c| c.set(c.get() + delta));
}

fn live() -> i64 {
    LIVE.with(Cell::get)
}

fn size_i64(n: usize) -> i64 {
    i64::try_from(n).expect("an allocation size fits in i64")
}

// SAFETY: forwards every call to `System` unchanged and only counts sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        add_live(size_i64(l.size()));
        // SAFETY: same contract as ours.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        add_live(-size_i64(l.size()));
        // SAFETY: `p` came from `System.alloc` with `l` through us.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        add_live(size_i64(l.size()));
        // SAFETY: same contract as ours.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        add_live(size_i64(n) - size_i64(l.size()));
        // SAFETY: `p` and `l` are from our `alloc`; `n` is the caller's.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

const ENTRY: u64 = 16 * 1024;

/// The real slab key, 24 bytes: the policy of slab entries is `S3Fifo<Key>`.
fn key(i: u64) -> Key {
    Key {
        kind: Kind::Data,
        seg: i / 1024,
        off: u32::try_from(i % 1024).expect("below 1024") * 16 * 1024,
        clen: 16 * 1024,
    }
}

/// Insert as the cache does when full: make room first, then insert.
/// Returns the victims.
fn insert_bounded(
    p: &mut S3Fifo<u64>,
    k: u64,
    cap: usize,
    origin: Origin,
    out: &mut Vec<u64>,
) {
    while p.len() >= cap {
        let v = p.evict().expect("a full policy yields a victim");
        out.push(v.key());
    }
    p.insert(k, ENTRY, origin);
}

/// Deterministic xorshift, so every run sees the same sequence.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn check_bounds(p: &S3Fifo<u64>) {
    assert!(
        p.ghost_bytes() <= p.ghost_limit(),
        "ghost {} > limit {} (small {}, main {})",
        p.ghost_bytes(),
        p.ghost_limit(),
        p.small_bytes(),
        p.main_bytes()
    );
}

#[test]
fn s3fifo_capacity_and_ghost_bounds() {
    const CAP: usize = 100;
    let mut p = S3Fifo::<u64>::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut victims = Vec::new();
    let mut ghost_seen = 0usize;
    for n in 0..20_000u64 {
        // A zipf-ish mix: half the accesses go to 50 hot keys, the rest to
        // a wide range, so main, small and the ghost all see traffic.
        let k = if rng.below(2) == 0 {
            rng.below(50)
        } else {
            50 + rng.below(5_000)
        };
        if p.touch(&k) {
            continue;
        }
        insert_bounded(&mut p, k, CAP, Origin::Demand, &mut victims);
        assert!(p.len() <= CAP, "step {n}: {} entries", p.len());
        assert_eq!(p.bytes(), u64::try_from(p.len()).unwrap() * ENTRY);
        assert_eq!(p.bytes(), p.small_bytes() + p.main_bytes());
        check_bounds(&p);
        ghost_seen = ghost_seen.max(p.ghost_len());
    }
    // The bounds were exercised, not vacuous.
    assert_eq!(p.len(), CAP);
    assert!(!victims.is_empty());
    assert!(ghost_seen > 50, "the ghost never filled: {ghost_seen}");
    // With 100 equal entries the ghost holds at most 90 records (as many as
    // main holds in the steady state), and it did reach its bound.
    assert!(p.ghost_len() <= 90, "ghost {}", p.ghost_len());
    assert!(
        p.ghost_bytes() + 2 * ENTRY > p.ghost_limit(),
        "the ghost sits within two entries of its bound"
    );
}

#[test]
fn s3fifo_ghost_bound_follows_removals() {
    let mut p = S3Fifo::<u64>::new();
    let mut out = Vec::new();
    for k in 0..400 {
        insert_bounded(&mut p, k, 100, Origin::Demand, &mut out);
    }
    assert!(p.ghost_len() > 0);
    // Removing entries lowers the tracked bytes, so the ghost shrinks too.
    let resident: Vec<u64> = (0..400).filter(|k| p.contains(k)).collect();
    assert_eq!(resident.len(), 100);
    for k in &resident[..90] {
        assert!(p.remove(k));
        check_bounds(&p);
    }
    assert_eq!(p.len(), 10);
    assert!(p.ghost_len() <= 9);
}

#[test]
fn s3fifo_frequency_cap() {
    let mut p = S3Fifo::<u64>::new();
    p.insert(1, ENTRY, Origin::Demand);
    assert_eq!(p.frequency(&1), Some(0));
    for _ in 0..50 {
        assert!(p.touch(&1));
    }
    assert_eq!(p.frequency(&1), Some(FREQ_MAX));
    assert_eq!(FREQ_MAX, 3, "two bits");

    // Put `a` and `b` into main: touched small heads are promoted when `c`
    // is evicted behind them.
    let (a, b, c) = (10u64, 11u64, 12u64);
    let mut q = S3Fifo::<u64>::new();
    for k in [a, b, c] {
        q.insert(k, ENTRY, Origin::Demand);
    }
    q.touch(&a);
    q.touch(&b);
    assert_eq!(q.evict().map(|v| v.key()), Some(c));
    assert!(q.in_main(&a) && q.in_main(&b));
    assert_eq!(q.frequency(&a), Some(0), "promotion resets the counter");
    // 50 touches count as 3: `a` pays one pass per eviction and is the
    // victim on the fourth, while `b` (cold) is evicted and requeued.
    for _ in 0..50 {
        q.touch(&a);
    }
    assert_eq!(q.frequency(&a), Some(FREQ_MAX));
    let mut rounds = 0;
    loop {
        let v = q.evict().expect("something to evict");
        if v.key() == a {
            break;
        }
        assert_eq!(v.key(), b);
        q.requeue(v);
        rounds += 1;
        assert!(rounds < 100, "the hot key was never evicted");
    }
    assert_eq!(rounds, usize::from(FREQ_MAX), "survives FREQ_MAX passes");
}

fn hit_ratio(p: &mut S3Fifo<u64>, keys: &[u64]) -> f64 {
    let mut hits = 0usize;
    for k in keys {
        if p.touch(k) {
            hits += 1;
        }
    }
    hits as f64 / keys.len() as f64
}

#[test]
fn s3fifo_scan_resistance() {
    const CAP: usize = 1_000;
    const HOT: u64 = 200; // 20 % of capacity
    let mut p = S3Fifo::<u64>::new();
    let mut out = Vec::new();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    // Warm up: the hot set is accessed repeatedly, interleaved with a light
    // background of one-off keys.
    let mut cold = 1_000_000u64;
    for round in 0..40 {
        for k in 0..HOT {
            if !p.touch(&k) {
                insert_bounded(&mut p, k, CAP, Origin::Demand, &mut out);
            }
        }
        for _ in 0..50 {
            cold += 1;
            insert_bounded(&mut p, cold, CAP, Origin::Demand, &mut out);
        }
        let _ = (round, rng.next());
    }
    let before = hit_ratio(&mut p, &(0..HOT).collect::<Vec<_>>());
    assert!(before > 0.99, "hot set resident before the scan: {before}");
    // A sequential scan of 5 x capacity, never touched twice.
    for i in 0..(5 * CAP as u64) {
        insert_bounded(&mut p, 10_000_000 + i, CAP, Origin::Demand, &mut out);
    }
    let hot: Vec<u64> = (0..HOT).collect();
    let after = hit_ratio(&mut p, &hot);
    println!("scan: hot hit ratio after a 5x scan = {after:.3}");
    assert!(after >= 0.8, "hot hit ratio {after}");
    assert!(p.len() <= CAP);
}

#[test]
fn prefetch_small_only() {
    let mut p = S3Fifo::<u64>::new();
    // A key the ghost remembers: a demand insert goes to main, a prefetch
    // insert does not, and it does not consume the ghost record.
    let mut out = Vec::new();
    for k in 0..200 {
        insert_bounded(&mut p, k, 100, Origin::Demand, &mut out);
    }
    let remembered = *out.last().expect("victims exist");
    assert!(p.ghost_contains(&remembered));
    p.insert(remembered, ENTRY, Origin::Prefetch);
    assert!(p.in_small(&remembered), "prefetch enters small only");
    assert!(
        p.ghost_contains(&remembered),
        "a prefetch insert leaves the ghost record"
    );
    // The same key as a demand insert (from a fresh state) goes to main.
    let mut d = S3Fifo::<u64>::new();
    let mut out = Vec::new();
    for k in 0..200 {
        insert_bounded(&mut d, k, 100, Origin::Demand, &mut out);
    }
    let remembered = *out.last().expect("victims exist");
    d.insert(remembered, ENTRY, Origin::Demand);
    assert!(d.in_main(&remembered), "a demand ghost hit goes to main");
    assert!(!d.ghost_contains(&remembered), "and consumes the record");
    // A prefetch burst never reaches main by itself.
    let mut p = S3Fifo::<u64>::new();
    for k in 0..300 {
        while p.len() >= 100 {
            let _ = p.evict().expect("victim");
        }
        p.insert(k, ENTRY, Origin::Prefetch);
        assert_eq!(p.main_bytes(), 0, "prefetch never enters main");
    }
    // A prefetched entry that a guest then hits is promoted like any other.
    assert!(p.touch(&250));
    let mut promoted = false;
    for _ in 0..90 {
        let v = p.evict().expect("victim");
        assert_ne!(v.key(), 250, "the touched entry outlives the cold ones");
        if p.in_main(&250) {
            promoted = true;
            break;
        }
    }
    assert!(promoted, "a touched prefetch entry reaches main");
}

/// A mixed workload, as a function of the seed only.
fn run_workload(seed: u64) -> Vec<(u64, u64)> {
    let mut p = S3Fifo::<u64>::new();
    let mut rng = Rng(seed | 1);
    let mut log = Vec::new();
    for _ in 0..5_000 {
        let k = rng.below(400);
        let size = 1 + rng.below(8) * 4096;
        match rng.below(10) {
            0 => {
                p.remove(&k);
            }
            1 | 2 => {
                if let Some(v) = p.evict() {
                    log.push((v.key(), v.bytes()));
                }
            }
            3 => p.insert(k, size, Origin::Prefetch),
            _ => {
                if !p.touch(&k) {
                    p.insert(k, size, Origin::Demand);
                }
            }
        }
    }
    while let Some(v) = p.evict() {
        log.push((v.key(), v.bytes()));
    }
    log
}

#[test]
fn policy_deterministic() {
    let a = run_workload(7);
    let b = run_workload(7);
    assert!(a.len() > 500, "the run produced victims: {}", a.len());
    assert_eq!(a, b);
    assert_ne!(a, run_workload(8), "the seed matters");
}

#[test]
fn policy_requeue_keeps_state() {
    let mut p = S3Fifo::<u64>::new();
    for k in 0..4 {
        p.insert(k, ENTRY, Origin::Demand);
    }
    p.touch(&1);
    // 0 is the first cold small head.
    let v = p.evict().expect("victim");
    assert_eq!(v.key(), 0);
    assert!(p.ghost_contains(&0), "a small victim leaves a ghost record");
    assert_eq!(p.len(), 3);
    p.requeue(v);
    // Back in small with its bytes, no ghost record, and it is the tail now.
    assert_eq!(p.len(), 4);
    assert_eq!(p.bytes(), 4 * ENTRY);
    assert!(p.in_small(&0));
    assert!(!p.ghost_contains(&0), "requeue drops the ghost record");
    // Its place: after 2 and 3. The next victims are 2, 3 (1 is promoted).
    let order: Vec<u64> = std::iter::from_fn(|| p.evict())
        .map(|v| v.key())
        .collect();
    assert_eq!(order, vec![2, 3, 0, 1]);

    // A main victim goes back to main, and a requeue does not change the
    // counters of the others.
    // (5 is large so that the ghost bound keeps 6's record.)
    let mut p = S3Fifo::<u64>::new();
    p.insert(5, 10 * ENTRY, Origin::Demand);
    p.touch(&5);
    p.insert(6, ENTRY, Origin::Demand);
    let v = p.evict().expect("victim"); // 5 is promoted, 6 is the victim
    assert_eq!(v.key(), 6);
    p.insert(6, ENTRY, Origin::Demand); // ghost hit: main
    assert!(p.in_main(&5) && p.in_main(&6));
    p.touch(&5);
    p.touch(&5);
    let v = p.evict().expect("victim"); // 5 pays one pass, 6 goes
    assert_eq!(v.key(), 6);
    assert!(!p.ghost_contains(&6), "a main victim leaves no ghost record");
    p.requeue(v);
    assert!(p.in_main(&6), "a main victim returns to main");
    assert_eq!(p.frequency(&5), Some(1), "the others keep their counters");
    assert_eq!(p.bytes(), 11 * ENTRY);

    // A victim whose key was inserted again meanwhile is dropped.
    let mut p = S3Fifo::<u64>::new();
    p.insert(1, ENTRY, Origin::Demand);
    let v = p.evict().expect("victim");
    p.insert(1, 2 * ENTRY, Origin::Demand);
    let bytes = p.bytes();
    p.requeue(v);
    assert_eq!(p.len(), 1);
    assert_eq!(p.bytes(), bytes);
}

/// Heap bytes per resident entry for `n` residents and a full ghost (it
/// holds up to 9/10 of the tracked bytes): the whole policy, ghost included.
fn measure(n: u64) -> (f64, u64) {
    let before = live();
    let mut p = S3Fifo::<Key>::new();
    let mut next = 0u64;
    while p.len() < usize::try_from(n).expect("n fits") {
        p.insert(key(next), ENTRY, Origin::Demand);
        next += 1;
    }
    // Heat a tenth so main is non-empty and the ghost sees promotion churn.
    for i in (0..next).step_by(10) {
        p.touch(&key(i));
    }
    for _ in 0..n * 2 {
        let v: Victim<Key> = p.evict().expect("victim");
        drop(v);
        p.insert(key(next), ENTRY, Origin::Demand);
        next += 1;
    }
    assert_eq!(p.len() as u64, n);
    let used = u64::try_from(live() - before).expect("memory grew");
    let ghost = p.ghost_len() as u64;
    assert!(ghost * 2 >= n, "the ghost is populated: {ghost} of {n}");
    std::mem::forget(p);
    (used as f64 / n as f64, ghost)
}

/// Most policy memory per resident entry, ghost included, at the two sizes
/// measured: 500 000 (arena nearly full after doubling) and 300 000 (arena
/// at 57 % of its capacity, the worst slack of the doubling). Measured 71.3
/// and 104.9 B; the ceiling is the larger plus about 10 %.
const CEILING_BYTES_PER_ENTRY: f64 = 116.0;

#[test]
fn policy_bytes_per_entry() {
    let mut worst = 0.0f64;
    for n in [500_000u64, 300_000] {
        let (per_entry, ghost) = measure(n);
        // Per GiB of tracked data at 16 KiB entries: 65 536 entries.
        let per_gib = per_entry * (1u64 << 30) as f64 / ENTRY as f64;
        println!(
            "policy memory at {n} entries: {per_entry:.1} B per resident entry \
             (ghost {ghost} records included), {:.2} MiB per GiB of tracked data at 16 KiB entries",
            per_gib / (1024.0 * 1024.0),
        );
        assert!(per_entry > 24.0, "implausibly small: {per_entry}");
        worst = worst.max(per_entry);
    }
    assert!(
        worst <= CEILING_BYTES_PER_ENTRY,
        "policy memory per entry: {worst}"
    );
}

#[derive(Clone, Debug)]
enum Op {
    Insert(u8, u8, bool),
    Touch(u8),
    Remove(u8),
    Evict,
    EvictRequeue,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0u8..40, 1u8..8, any::<bool>()).prop_map(|(k, s, p)| Op::Insert(k, s, p)),
        3 => (0u8..40).prop_map(Op::Touch),
        1 => (0u8..40).prop_map(Op::Remove),
        3 => Just(Op::Evict),
        1 => Just(Op::EvictRequeue),
    ]
}

proptest! {
    /// Against a plain model of what is tracked: sizes, membership, the
    /// frequency cap and the ghost bound hold after every step.
    #[test]
    fn policy_model(ops in proptest::collection::vec(op(), 1..300)) {
        let mut p = S3Fifo::<u8>::new();
        let mut model: BTreeSet<u8> = BTreeSet::new();
        let mut sizes = std::collections::BTreeMap::new();
        for o in ops {
            match o {
                Op::Insert(k, s, pf) => {
                    let o = if pf { Origin::Prefetch } else { Origin::Demand };
                    p.insert(k, u64::from(s) * 4096, o);
                    model.insert(k);
                    sizes.insert(k, u64::from(s) * 4096);
                }
                Op::Touch(k) => prop_assert_eq!(p.touch(&k), model.contains(&k)),
                Op::Remove(k) => prop_assert_eq!(p.remove(&k), model.remove(&k)),
                Op::Evict => {
                    let v = p.evict();
                    prop_assert_eq!(v.is_some(), !model.is_empty());
                    if let Some(v) = v {
                        prop_assert!(model.remove(&v.key()));
                        prop_assert_eq!(v.bytes(), sizes[&v.key()]);
                    }
                }
                Op::EvictRequeue => {
                    if let Some(v) = p.evict() {
                        let k = v.key();
                        prop_assert!(model.contains(&k));
                        p.requeue(v);
                        prop_assert!(p.contains(&k));
                    }
                }
            }
            prop_assert_eq!(p.len(), model.len());
            let total: u64 = model.iter().map(|k| sizes[k]).sum();
            prop_assert_eq!(p.bytes(), total);
            prop_assert!(p.ghost_bytes() <= p.ghost_limit());
            for k in &model {
                prop_assert!(p.frequency(k).is_some_and(|f| f <= FREQ_MAX));
            }
        }
    }
}
