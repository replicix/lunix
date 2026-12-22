//! M17 exit 2, cell X4 (in process): the cache bound and the cold read.
//!
//! A volume of 1 GiB with a backend whose local store is a cache of 128 MiB
//! (`tier: cache`, `space.cache_max`), over the fault store with latency and
//! 503s on the data reads. A working set larger than the cache is written and
//! published; the evictor of the stack the daemon attaches brings the local
//! store under the bound; a cold read of the working set (the read cache of the
//! engine dropped) then goes to the bucket with ranged GETs.
//!
//! Per iteration (one seed, one chunk size, one crypto mode, hedging on or
//! off):
//!
//! * the local segments (and the ledger's `used`) stay at or under
//!   `cache_max + headroom` at every sample (after the eviction, after the
//!   cold read, after the writes);
//! * the cold read misses the cache (`remote_reads > 0`, segments evicted) and
//!   sends ranged GETs for segments, with `extent_auth_failures == 0`;
//! * every chunk read, the probes of the cold read and the whole written set at
//!   the end, equals the oracle (a sparse map chunk to payload seed, no 1 GiB
//!   vector);
//! * no silent heal (`uncondemn_after_send == 0`, `repair.{queued,done,lost}
//!   == 0`, no `state/gc/lost`, no `ReferencedObjectLost`), as in X1 and X2.
//!
//! The faults of the cold phase run against the production limits of the data
//! client: the cell does not touch `call_cap` (the daemon builds that client
//! with `DATA_CALL_CAP`, 30 s, and the cell asserts that the clients it got
//! carry exactly that; only the lease client, which no fault touches, gets a
//! shorter cap, because the harness lease lives 15 s), so the tier's `read_timeout` (10 s) ends a read before
//! the call cap does, as in a real volume. What is scripted:
//!
//! * latency on every ranged and whole GET of a segment (2 ms, and 250 ms for
//!   2 in 1000);
//! * 503 on ranged GETs of up to `FAULT_KEYS` distinct evicted segments, each
//!   `First(n)` with a seeded `n` in `1..=MAX_503_PER_KEY` (counted per rule,
//!   so per segment key). One GET can therefore never meet more than
//!   `MAX_503_PER_KEY` 503s, however the concurrent retries interleave. With
//!   the nominal backoffs of `lunix-s3` (100 ms doubling to 5 s, jittered to at
//!   most the nominal value) and the slow draw on every attempt, a GET survives
//!   `MAX_503_PER_KEY + 2` 503s inside `read_timeout`
//!   (`the_503_bound_is_inside_the_read_timeout`): a read that fails is a defect,
//!   never the script.
//!
//! The iteration reads the op log before the faults are cleared: no key got
//! more 503s than scripted, and at least one fired (the tally prints scripted
//! and fired). A read is never retried by the cell and no EIO is tolerated.
//!
//! The cell prints its iteration count and asserts it. Smoke settings run in
//! `tools/ci.sh`; `LUNIX_EXIT2_FULL=1` runs 100 seeds times 2 chunk sizes times
//! 3 modes (600 iterations, hedging on for the even seeds and off for the odd
//! ones, so each of the six cells has both), on `LUNIX_EXIT2_JOBS` worker
//! threads (default 6; 3 at smoke settings, which run one seed). `LUNIX_EXIT2_SEED_BASE` moves the seeds,
//! `LUNIX_EXIT2_ONLY=<seed>` runs the one seed.
//!
//! Three negative controls turn the cell red: a stack whose cache cap is far
//! above the bound the cell asserts (it keeps more than the bound), an oracle
//! that disagrees with one chunk, and a 503 storm (every ranged segment GET
//! fails, far over the budget), which must end in a failed read.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test exit2_x4
//! ```
//!
//! Not covered: the plan's "hedging on and off" is per seed, not both settings
//! of every seed; the probes of the cold read are a sample of the working set
//! (the whole set is read back once at the end).

#![cfg(feature = "testsupport")]

#[path = "exit2/x2/mod.rs"]
#[allow(
    dead_code,
    reason = "the X2 helpers are shared; this cell uses the no-silent-heal check"
)]
mod x2;

mod wire_k;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunix_format::local::{Tier, VolumeJson};
use lunix_format::CryptoMode;
use lunix_iface::block::BlockEngine as _;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::space::SpaceGate as _;
use lunix_iface::store::SegmentStore;
use lunix_s3::BackendConfig;
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Outcome, Select};
use lunixd::bucket::{BackendKind, DATA_CALL_CAP, LEASE_CALL_CAP};
use lunixd::stack::{backend_status, LeaseMode, VolumeStack};
use lunixd::testsupport::{
    close, BackendOpts, Driver, HostId, Scratch, TestBucket, TestRng, VolumeBuilder,
};

use wire_k::{attach_tuned, detach_release, wait_index_complete, CHUNK_SIZES, MODES};

const MIB: u64 = 1 << 20;
const VOLUME: u64 = 1 << 30;
const CACHE_MAX: u64 = 128 * MIB;
/// The `space.headroom` setting: the slack the bound allows over the cache.
const HEADROOM: u64 = 16 * MIB;
/// What is written before the add.
const PREFILL: u64 = 48 * MIB;
/// How long the evictor may take to bring the store under the bound.
const EVICT_BOUND: Duration = Duration::from_secs(120);
/// The most 503s one segment key gets in all (`First(n)`, `n` up to this).
const MAX_503_PER_KEY: usize = 4;
/// Segment keys that get 503s in an iteration.
const FAULT_KEYS: usize = 10;
/// The slow draw of the latency mixture, which every attempt may meet.
const SLOW: Duration = Duration::from_millis(250);

fn full() -> bool {
    std::env::var("LUNIX_EXIT2_FULL").is_ok_and(|v| v == "1")
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

/// What one iteration does.
#[derive(Clone, Copy, Debug)]
struct Plan {
    seed: u64,
    mode: CryptoMode,
    chunk: u32,
    hedge: bool,
    /// Bytes of the working set (more than the cache).
    work: u64,
    /// Chunks the cold read compares one by one.
    probes: usize,
    /// Control: the stack runs with this cache cap instead of the cell's, so
    /// that it keeps more than the bound the cell asserts.
    cache_max: u64,
    /// How long the evictor may take to bring the store under the bound.
    evict_wait: Duration,
    /// Control: the oracle holds another payload for one chunk.
    wrong_oracle: bool,
    /// Control: every ranged GET of a segment fails with a 503, far over the
    /// budget of a read.
    storm: bool,
}

impl Plan {
    fn new(seed: u64, mode: CryptoMode, chunk: u32) -> Self {
        let full = full();
        Self {
            seed,
            mode,
            chunk,
            hedge: seed.is_multiple_of(2),
            work: if full { 192 * MIB } else { 144 * MIB },
            probes: if full { 192 } else { 48 },
            cache_max: CACHE_MAX,
            evict_wait: EVICT_BOUND,
            wrong_oracle: false,
            storm: false,
        }
    }

    fn tag(&self) -> String {
        format!(
            "x4-s{}-{:?}-{}k-hedge{}",
            self.seed,
            self.mode,
            self.chunk >> 10,
            if self.hedge { "on" } else { "off" }
        )
    }
}

/// What an iteration saw, for the tally.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    remote_reads: u64,
    evicted_segments: u64,
    ranged_gets: u64,
    hedges: u64,
    max_local: u64,
    max_used: u64,
    chunks_compared: u64,
    /// 503s scripted, and 503s the op log shows fired.
    scripted_503: u64,
    fired_503: u64,
    /// Seconds: the build, the writes, the wait for the bound, the cold read,
    /// the rewrites and read-back.
    phases: [f64; 5],
}

/// The sparse oracle: chunk index to the seed of its payload.
type Oracle = BTreeMap<u64, u64>;

/// The bytes of a chunk: random, so that they do not compress and the working
/// set really is larger than the cache.
fn chunk_payload(seed: u64, chunk: u32) -> Vec<u8> {
    let mut r = TestRng::new(seed ^ 0x9e37_79b9_7f4a_7c15);
    let mut v = Vec::with_capacity(chunk as usize + 8);
    while v.len() < chunk as usize {
        v.extend_from_slice(&r.next_u64().to_le_bytes());
    }
    v.truncate(chunk as usize);
    v
}

/// Chunks of one request: 1 MiB.
fn span_chunks(chunk: u32) -> u64 {
    MIB / u64::from(chunk)
}

/// Writes the chunks of `runs` (consecutive chunks go in one request of at
/// most a span).
fn write_chunks(d: &mut Driver, runs: &[(u64, u64)], chunk: u32) -> Result<(), String> {
    let cs = u64::from(chunk);
    let mut i = 0;
    while i < runs.len() {
        let mut j = i + 1;
        while j < runs.len()
            && runs[j].0 == runs[j - 1].0 + 1
            && ((j - i) as u64) < span_chunks(chunk)
        {
            j += 1;
        }
        let mut data = Vec::with_capacity((j - i) * chunk as usize);
        for (_, s) in &runs[i..j] {
            data.extend_from_slice(&chunk_payload(*s, chunk));
        }
        let st = d.write(0, runs[i].0 * cs, &data, false);
        if !st.is_ok() {
            return Err(format!(
                "write of chunks {}..{}: {st:?}",
                runs[i].0,
                runs[j - 1].0
            ));
        }
        i = j;
    }
    Ok(())
}

/// The chunks of the working set: one run of consecutive chunks at a seeded
/// place of the volume, a whole number of spans.
fn working_set(p: &Plan) -> Vec<u64> {
    let per = span_chunks(p.chunk);
    let spans = p.work / MIB;
    let places = VOLUME / MIB - spans;
    let mut rng = TestRng::new(p.seed ^ 0x7834_5f77_6f72_6b73);
    let first = rng.below(places) * per;
    (first..first + spans * per).collect()
}

fn local_bytes(stack: &VolumeStack) -> u64 {
    SegmentStore::list_local(&stack.store)
        .expect("the local segments")
        .iter()
        .map(|i| i.size_bytes)
        .sum()
}

/// The bound: the local store and the ledger's `used` stay at most
/// `cache_max + headroom`.
fn sample_bound(stack: &VolumeStack, when: &str, seen: &mut Seen) -> Result<(), String> {
    let local = local_bytes(stack);
    let used = stack.space.snapshot().used();
    seen.max_local = seen.max_local.max(local);
    seen.max_used = seen.max_used.max(used);
    let bound = CACHE_MAX + HEADROOM;
    if local > bound {
        return Err(format!(
            "{when}: the local store holds {local} bytes, over cache_max + headroom = {bound}"
        ));
    }
    if used > bound {
        return Err(format!(
            "{when}: the ledger charges {used} bytes, over cache_max + headroom = {bound}"
        ));
    }
    Ok(())
}

fn wait_bound(stack: &VolumeStack, seen: &mut Seen, wait: Duration) -> Result<(), String> {
    let t0 = Instant::now();
    loop {
        match sample_bound(stack, "after the eviction", seen) {
            Ok(()) => return Ok(()),
            Err(e) if t0.elapsed() >= wait => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn wait_published(stack: &VolumeStack) -> Result<(), String> {
    let t0 = Instant::now();
    loop {
        let st = backend_status(stack).ok_or("no backend status")?;
        if st.unsynced_bytes == 0 {
            return Ok(());
        }
        if t0.elapsed() > Duration::from_secs(120) {
            return Err(format!("{} unsynced bytes after 120 s", st.unsynced_bytes));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn segment_range_gets(bucket: &TestBucket) -> u64 {
    bucket
        .ops()
        .iter()
        .filter(|r| r.kind == OpKind::GetRange && r.key.contains("segments/") && r.range.is_some())
        .count() as u64
}

/// Reads `n` chunks from chunk `c` and compares them with the oracle (a chunk
/// the set does not hold reads as zeroes).
fn check_chunks(d: &mut Driver, o: &Oracle, c: u64, n: u64, chunk: u32) -> Result<(), String> {
    let got = d
        .read(
            0,
            c * u64::from(chunk),
            u32::try_from(n).expect("small") * chunk,
        )
        .map_err(|s| format!("read of chunk {c}+{n}: {s:?}"))?;
    let mut want = Vec::with_capacity(got.len());
    for k in c..c + n {
        match o.get(&k) {
            Some(s) => want.extend_from_slice(&chunk_payload(*s, chunk)),
            None => want.resize(want.len() + chunk as usize, 0),
        }
    }
    if got != want {
        let at = got.iter().zip(&want).position(|(a, b)| a != b);
        return Err(format!(
            "chunks {c}+{n} differ from the oracle at byte {at:?}"
        ));
    }
    Ok(())
}

/// The 503 script: up to `FAULT_KEYS` distinct keys of `keys`, each with a
/// seeded count `n` in `1..=MAX_503_PER_KEY`. Pure, so that its bound can be
/// tested over every seed.
fn fault_plan(seed: u64, keys: &[String]) -> Vec<(String, usize)> {
    let mut rng = TestRng::new(seed ^ 0x3530_335f_6661_756c);
    let mut pool: Vec<&String> = keys.iter().collect();
    let mut plan = Vec::new();
    while plan.len() < FAULT_KEYS && !pool.is_empty() {
        let i =
            usize::try_from(rng.below(u64::try_from(pool.len()).expect("small"))).expect("small");
        let key = pool.swap_remove(i);
        let n = 1 + usize::try_from(rng.below(u64::try_from(MAX_503_PER_KEY).expect("small")))
            .expect("small");
        plan.push((key.clone(), n));
    }
    plan
}

/// The evicted segments: in the bucket, not on the local disk (a cold read of
/// them is a ranged GET).
fn evicted_segment_keys(bucket: &TestBucket, stack: &VolumeStack) -> Vec<String> {
    let local: BTreeSet<String> = SegmentStore::list_local(&stack.store)
        .expect("the local segments")
        .iter()
        .map(|i| format!("segments/{:016x}", i.seg.raw()))
        .collect();
    let deleted: BTreeSet<String> = bucket.deletes().into_iter().collect();
    let mut keys = BTreeSet::new();
    for r in bucket.ops() {
        if r.applied
            && matches!(r.kind, OpKind::Put | OpKind::MultipartComplete)
            && r.key.contains("segments/")
            && !deleted.contains(&r.key)
            && !local.iter().any(|l| r.key.ends_with(l.as_str()))
        {
            keys.insert(r.key);
        }
    }
    keys.into_iter().collect()
}

/// The faults of the cold phase: latency on every data read, and the 503 of
/// `fault_plan` on ranged reads (the backend retries them). Returns the plan.
fn script_faults(
    host: &lunixd::testsupport::HostBucket,
    p: &Plan,
    keys: &[String],
) -> Vec<(String, usize)> {
    let store = host.store();
    store.script(
        Select::AnyGet,
        "segments/",
        Calls::Every,
        Fault::Latency(Latency::Mixture {
            fast: Duration::from_millis(2),
            slow: SLOW,
            slow_per_mille: 20,
        }),
    );
    if p.storm {
        store.script(
            Select::Kind(OpKind::GetRange),
            "segments/",
            Calls::Every,
            Fault::Status(503),
        );
        return Vec::new();
    }
    let plan = fault_plan(p.seed, keys);
    for (key, n) in &plan {
        store.script(
            Select::Kind(OpKind::GetRange),
            key,
            Calls::First(*n),
            Fault::Status(503),
        );
    }
    plan
}

/// The 503s the op log shows on the keys of `plan`; `Err` when a key got more
/// than it was scripted.
fn fired_503(bucket: &TestBucket, plan: &[(String, usize)]) -> Result<u64, String> {
    let mut per: BTreeMap<&str, usize> = BTreeMap::new();
    for r in bucket.ops() {
        if r.kind == OpKind::GetRange && r.outcome == Outcome::Status(503) {
            if let Some((k, _)) = plan.iter().find(|(k, _)| *k == r.key) {
                *per.entry(k.as_str()).or_default() += 1;
            }
        }
    }
    let mut total = 0;
    for (k, n) in plan {
        let got = per.get(k.as_str()).copied().unwrap_or(0);
        if got > *n {
            return Err(format!("{k} got {got} 503s, {n} were scripted"));
        }
        total += u64::try_from(got).expect("small");
    }
    Ok(total)
}

/// The longest a GET can take for `k` 503s and then a success: the backoffs of
/// `exec.rs` (jittered to at most the nominal, doubling to `backoff_max`) and
/// the slow latency draw on each of the `k + 1` attempts.
fn worst_case(k: usize, cfg: &BackendConfig) -> Duration {
    let mut backoff = cfg.backoff_base;
    let mut total = SLOW * u32::try_from(k + 1).expect("small");
    for _ in 0..k {
        total += backoff;
        backoff = (backoff * 2).min(cfg.backoff_max);
    }
    total
}

/// One iteration. `Err` names the first check that failed.
fn iteration(p: &Plan) -> Result<Seen, String> {
    let t_build = Instant::now();
    let scratch = Scratch::new(&p.tag());
    let bucket = TestBucket::new();
    let set = working_set(p);
    let chunk = p.chunk;
    let mut oracle: Oracle = BTreeMap::new();
    for (i, c) in set.iter().enumerate() {
        oracle.insert(
            *c,
            p.seed.wrapping_mul(1_000_003).wrapping_add(i as u64 + 1),
        );
    }
    // The first part is written before the add (the add refuses a gate that
    // is not open, so it stays well under the cache); the rest is written
    // through the attached volume, which the evictor keeps under the bound.
    let first_n = usize::try_from(PREFILL / u64::from(chunk)).expect("small");
    let writes: Vec<(u64, u64)> = set.iter().take(first_n).map(|c| (*c, oracle[c])).collect();
    let later: Vec<(u64, u64)> = set.iter().skip(first_n).map(|c| (*c, oracle[c])).collect();
    let cache_max = p.cache_max;

    let mut b = VolumeBuilder::new(scratch.path().join("vol"))
        .mode(p.mode)
        .chunk_size(chunk)
        .size_bytes(VOLUME)
        .small_journal(4);
    b.json = Some(Box::new(move |j| {
        j.space.cache_max = Some(cache_max);
        j.space.cache_max_percent = None;
        j.space.headroom = HEADROOM;
        j.tier = Tier::Cache;
    }));
    let origin = b
        .with_backend(
            &bucket,
            HostId(0),
            BackendOpts {
                unsynced_max: 64 * MIB,
                ack_plain: true,
                prefill: Some(Arc::new(move |stack: &VolumeStack| {
                    let mut d = Driver::new(stack).expect("driver");
                    write_chunks(&mut d, &writes, chunk).expect("the prefill");
                    let st = d.flush(0);
                    assert!(st.is_ok(), "prefill flush: {st:?}");
                })),
                ..BackendOpts::default()
            },
        )
        .map_err(|e| format!("the volume with its backend: {e}"))?;
    let tv = origin.tv;
    close(origin.stack).map_err(|e| format!("the local close: {e}"))?;

    let host = bucket.host(HostId(0));
    let hb = if p.hedge { 0.05 } else { 0.0 };
    let host = host.with_config(move |c| {
        c.hedge_budget = hb;
        // Only the lease client gets the short cap: the harness lease
        // (validity 15 s) cannot carry the daemon's 10 s lease cap, and no
        // fault touches the lease object. The data client keeps its own.
        if c.call_cap == LEASE_CALL_CAP {
            c.call_cap = Duration::from_secs(2);
        }
    });
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let a = attach_tuned(&tv, &tv, &host, &clock, LeaseMode::Reclaim, |r| {
        r.evict.trickle = Duration::from_millis(100);
        r.evict.guard_margin = Duration::from_secs(1);
    });
    wait_index_complete(&a);
    // The limits are the production ones: every data client the host built
    // carries the daemon's call cap (the cell sets no cap of its own).
    let data_caps: Vec<Duration> = host
        .built()
        .into_iter()
        .filter(|(k, _)| *k == BackendKind::Data)
        .map(|(_, c)| c)
        .collect();
    if data_caps.is_empty() || data_caps.iter().any(|c| *c != DATA_CALL_CAP) {
        return Err(format!(
            "the data clients' call caps are {data_caps:?}, not {DATA_CALL_CAP:?}"
        ));
    }
    let mut seen = Seen::default();
    let mut mark = Instant::now();
    seen.phases[0] = t_build.elapsed().as_secs_f64();
    let outcome = (|| -> Result<(), String> {
        // The rest of the working set: more than the cache holds, so the
        // writes meet the space ladder and the evictor frees what is published.
        let mut w = Driver::new(&a.stack).map_err(|e| format!("driver: {e}"))?;
        for (n, run) in later.chunks(span_chunks(chunk) as usize).enumerate() {
            write_chunks(&mut w, run, chunk)?;
            if (n + 1) % 16 == 0 {
                let st = w.flush(0);
                if !st.is_ok() {
                    return Err(format!("flush: {st:?}"));
                }
                sample_bound(&a.stack, "while the set is written", &mut seen)?;
            }
        }
        let st = w.flush(0);
        if !st.is_ok() {
            return Err(format!("flush: {st:?}"));
        }
        drop(w);
        wait_published(&a.stack)?;
        wait_bound(&a.stack, &mut seen, p.evict_wait)?;
        seen.phases[1] = mark.elapsed().as_secs_f64();
        mark = Instant::now();

        // The cold read: the engine's own read cache is dropped, the data
        // reads are slow and some fail with a 503.
        a.stack.engine.release_read_cache();
        let evicted = evicted_segment_keys(&bucket, &a.stack);
        let plan = script_faults(&host, p, &evicted);
        seen.scripted_503 = plan
            .iter()
            .map(|(_, n)| u64::try_from(*n).expect("small"))
            .sum();
        if !p.storm && plan.is_empty() {
            return Err("no evicted segment in the bucket to script 503s on".to_owned());
        }
        let gets0 = segment_range_gets(&bucket);
        let tier = a
            .stack
            .remote
            .as_ref()
            .ok_or("no remote half")?
            .tier()
            .ok_or("no tier")?;
        let t0 = tier.status();
        seen.phases[2] = mark.elapsed().as_secs_f64();
        mark = Instant::now();
        let mut d = Driver::new(&a.stack).map_err(|e| format!("driver: {e}"))?;
        let mut rng = TestRng::new(p.seed ^ 0x636f_6c64_7265_6164);
        let mut oracle_c = oracle.clone();
        if p.wrong_oracle {
            if let Some((_, s)) = oracle_c.iter_mut().next() {
                *s ^= 0x55;
            }
        }
        let keys: Vec<u64> = oracle_c.keys().copied().collect();
        let per = span_chunks(chunk);
        let spans = keys.len() as u64 / per;
        for i in 0..p.probes {
            // A span of the set (the first probe is the first span), now and
            // then a chunk the set never wrote.
            let (c, n) = if i == 0 && p.wrong_oracle {
                (keys[0], per)
            } else if i % 8 == 7 {
                (rng.below(VOLUME / u64::from(chunk)), 1)
            } else {
                (keys[0] + rng.below(spans) * per, per)
            };
            check_chunks(&mut d, &oracle_c, c, n, chunk)?;
            seen.chunks_compared += n;
        }
        sample_bound(&a.stack, "after the cold read", &mut seen)?;
        let t1 = tier.status();
        seen.remote_reads = t1.miss.remote_reads - t0.miss.remote_reads;
        seen.evicted_segments = t1.miss.evicted_segments;
        seen.ranged_gets = segment_range_gets(&bucket) - gets0;
        seen.hedges = backend_status(&a.stack).map_or(0, |s| s.hedges);
        if seen.remote_reads == 0 {
            return Err(format!("the cold read missed nothing: {t1:?}"));
        }
        if seen.evicted_segments == 0 {
            return Err("no segment was evicted".to_owned());
        }
        if seen.ranged_gets == 0 {
            return Err("the cold read sent no ranged GET".to_owned());
        }
        let bad = a.stack.engine.stats().extent_auth_failures;
        if bad != 0 {
            return Err(format!("extent_auth_failures = {bad}"));
        }

        // Writes over evicted chunks (a cold read-modify-write), then the whole
        // set read back.
        let mut oracle = oracle;
        let rewrites: Vec<u64> = keys
            .iter()
            .step_by((keys.len() / 24).max(1))
            .copied()
            .collect();
        for (i, c) in rewrites.iter().enumerate() {
            let s = p.seed.wrapping_mul(7_919).wrapping_add(900_000 + i as u64);
            write_chunks(&mut d, &[(*c, s)], chunk)?;
            oracle.insert(*c, s);
        }
        let st = d.flush(0);
        if !st.is_ok() {
            return Err(format!("flush: {st:?}"));
        }
        seen.fired_503 = fired_503(&bucket, &plan)?;
        if !p.storm && seen.fired_503 == 0 {
            return Err(format!(
                "none of the {} scripted 503s fired: the faults were lost",
                seen.scripted_503
            ));
        }
        host.store().clear();
        wait_published(&a.stack)?;
        wait_bound(&a.stack, &mut seen, p.evict_wait)?;
        seen.phases[3] = mark.elapsed().as_secs_f64();
        mark = Instant::now();
        a.stack.engine.release_read_cache();
        for sp in 0..spans {
            check_chunks(&mut d, &oracle, keys[0] + sp * per, per, chunk)?;
            seen.chunks_compared += per;
        }
        sample_bound(&a.stack, "after the read-back", &mut seen)?;
        seen.phases[4] = mark.elapsed().as_secs_f64();
        let bad = a.stack.engine.stats().extent_auth_failures;
        if bad != 0 {
            return Err(format!("extent_auth_failures = {bad} after the read-back"));
        }
        let heal = x2::inv::no_silent_heal(&a, &p.tag());
        if !heal.is_empty() {
            return Err(heal.join("; "));
        }
        Ok(())
    })();
    drop_ctl(a, outcome.is_ok());
    outcome.map(|()| seen)
}

/// A clean detach on success; on a failure the stack is just dropped.
fn drop_ctl(a: lunixd::stack::BackendAttached, clean: bool) {
    if clean {
        let _ = detach_release(a);
    } else {
        drop(a);
    }
}

// ------------------------------------------------------------------ the cell

#[derive(Default)]
struct Tally {
    iterations: u64,
    chunks: u64,
    remote_reads: u64,
    ranged_gets: u64,
    evicted: u64,
    hedges_on: u64,
    hedges_fired: u64,
    scripted_503: u64,
    fired_503: u64,
    max_local: u64,
    max_used: u64,
    per_cell: BTreeMap<String, u64>,
}

#[test]
fn x4_cache_bound_and_cold_read() {
    let t0 = Instant::now();
    let seeds: u64 = if full() { 100 } else { 1 };
    let base = env_u64("LUNIX_EXIT2_SEED_BASE").unwrap_or(0);
    let only = env_u64("LUNIX_EXIT2_ONLY");
    let jobs = usize::try_from(env_u64("LUNIX_EXIT2_JOBS").unwrap_or(if full() { 6 } else { 3 }))
        .expect("small")
        .max(1);
    let mut plans = Vec::new();
    for s in 0..seeds {
        let seed = base + s + 1;
        if only.is_some_and(|o| o != seed) {
            continue;
        }
        for chunk in CHUNK_SIZES {
            for mode in MODES {
                plans.push(Plan::new(seed, mode, chunk));
            }
        }
    }
    let want = if only.is_some() {
        plans.len() as u64
    } else {
        seeds * CHUNK_SIZES.len() as u64 * MODES.len() as u64
    };
    let next = AtomicUsize::new(0);
    let failed = AtomicU64::new(0);
    let tally = Mutex::new(Tally::default());
    let first_failure: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|sc| {
        for _ in 0..jobs {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= plans.len() || failed.load(Ordering::SeqCst) != 0 {
                    return;
                }
                let p = plans[i];
                let t = Instant::now();
                let r = std::panic::catch_unwind(|| iteration(&p));
                let r = match r {
                    Ok(r) => r,
                    Err(e) => {
                        let msg = e
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                            .unwrap_or_else(|| "a panic".to_owned());
                        Err(format!("panic: {msg}"))
                    }
                };
                match r {
                    Ok(seen) => {
                        let mut t_ = tally.lock().expect("tally");
                        t_.iterations += 1;
                        t_.chunks += seen.chunks_compared;
                        t_.remote_reads += seen.remote_reads;
                        t_.ranged_gets += seen.ranged_gets;
                        t_.evicted += seen.evicted_segments;
                        t_.hedges_on += u64::from(p.hedge);
                        t_.hedges_fired += seen.hedges;
                        t_.scripted_503 += seen.scripted_503;
                        t_.fired_503 += seen.fired_503;
                        t_.max_local = t_.max_local.max(seen.max_local);
                        t_.max_used = t_.max_used.max(seen.max_used);
                        *t_
                            .per_cell
                            .entry(format!("{:?}/{}k", p.mode, p.chunk >> 10))
                            .or_default() += 1;
                        if std::env::var("LUNIX_EXIT2_TRACE").is_ok_and(|v| v == "1") {
                            eprintln!("[{}] ok in {:?}: {seen:?}", p.tag(), t.elapsed());
                        }
                    }
                    Err(e) => {
                        failed.fetch_add(1, Ordering::SeqCst);
                        let msg = format!(
                            "X4 iteration [{}] FAILED: {e}\n  rerun: LUNIX_EXIT2_ONLY={} {} cargo test --release -p lunixd --features testsupport --test exit2_x4",
                            p.tag(),
                            p.seed,
                            if full() { "LUNIX_EXIT2_FULL=1" } else { "" },
                        );
                        eprintln!("{msg}");
                        first_failure.lock().expect("failure").get_or_insert(msg);
                    }
                }
            });
        }
    });
    if let Some(m) = first_failure.lock().expect("failure").as_ref() {
        panic!("{m}");
    }
    let t = tally.lock().expect("tally");
    println!(
        "X4 cache bound and cold read: {} iterations (expected {want}), {} chunks compared, {} cache misses, {} ranged segment GETs, {} segments evicted, hedging on in {}, {} hedges fired, {} 503s scripted and {} fired, largest local store {} MiB and ledger {} MiB against cache_max + headroom {} MiB, full {}, {} jobs, {:?}",
        t.iterations,
        t.chunks,
        t.remote_reads,
        t.ranged_gets,
        t.evicted,
        t.hedges_on,
        t.hedges_fired,
        t.scripted_503,
        t.fired_503,
        t.max_local / MIB,
        t.max_used / MIB,
        (CACHE_MAX + HEADROOM) / MIB,
        full(),
        jobs,
        t0.elapsed()
    );
    println!("  per cell: {:?}", t.per_cell);
    assert_eq!(t.iterations, want, "the iteration count");
    assert!(t.remote_reads > 0 && t.ranged_gets > 0, "the cold read");
    assert!(t.scripted_503 > 0 && t.fired_503 > 0, "the 503 script");
}

// ---------------------------------------------------------- negative controls

/// A stack that runs with a cache cap far above the bound the cell asserts
/// keeps more than the bound: the iteration is red.
#[test]
fn control_a_cache_bound_that_is_violated_turns_x4_red() {
    let mut p = Plan::new(7, CryptoMode::Integrity, 64 << 10);
    p.work = 192 * MIB;
    p.cache_max = VOLUME;
    p.evict_wait = Duration::from_secs(5);
    let e = iteration(&p).expect_err("the bound must be violated");
    assert!(e.contains("cache_max + headroom"), "{e}");
}

/// An oracle that disagrees with one chunk turns the iteration red.
#[test]
fn control_an_oracle_that_disagrees_turns_x4_red() {
    let mut p = Plan::new(8, CryptoMode::Plain, 16 << 10);
    p.wrong_oracle = true;
    let e = iteration(&p).expect_err("the oracle must disagree");
    assert!(e.contains("differ from the oracle"), "{e}");
}

/// Every ranged segment GET fails with a 503, far over the budget of a read
/// (production limits): the read must end in an error, so the cell can go red
/// on a failed read.
#[test]
fn control_a_read_over_the_503_budget_turns_x4_red() {
    let mut p = Plan::new(9, CryptoMode::Integrity, 64 << 10);
    p.storm = true;
    let e = iteration(&p).expect_err("the read must fail");
    assert!(e.contains("read of chunk"), "{e}");
}

// ------------------------------------------------------- the script itself

/// No key of the script gets more than `MAX_503_PER_KEY` 503s, over every seed
/// of the full cell; keys are distinct and the script is not empty.
#[test]
fn the_503_script_stays_within_the_bound_for_every_seed() {
    let keys: Vec<String> = (1..=40).map(|i| format!("vol/segments/{i:016x}")).collect();
    let mut seen_n = BTreeSet::new();
    for seed in 1..=100 {
        let plan = fault_plan(seed, &keys);
        assert_eq!(plan.len(), FAULT_KEYS, "seed {seed}: keys scripted");
        let distinct: BTreeSet<&String> = plan.iter().map(|(k, _)| k).collect();
        assert_eq!(distinct.len(), plan.len(), "seed {seed}: distinct keys");
        for (k, n) in &plan {
            assert!(keys.contains(k), "seed {seed}: {k} is a segment key");
            assert!(
                (1..=MAX_503_PER_KEY).contains(n),
                "seed {seed}: {k} gets {n} 503s"
            );
            seen_n.insert(*n);
        }
    }
    assert_eq!(
        seen_n,
        (1..=MAX_503_PER_KEY).collect::<BTreeSet<_>>(),
        "every count of the range is drawn"
    );
    // Fewer keys than the script wants: all of them, none twice.
    assert_eq!(fault_plan(1, &keys[..3]).len(), 3);
    assert!(fault_plan(1, &[]).is_empty());
}

/// A GET that meets `MAX_503_PER_KEY + 2` 503s (a margin of two attempts) still
/// ends inside the tier's `read_timeout` with the nominal backoffs.
#[test]
fn the_503_bound_is_inside_the_read_timeout() {
    let cfg = BackendConfig::default();
    let timeout = Duration::from_millis(VolumeJson::default().read_timeout_ms);
    assert_eq!(cfg.call_cap, DATA_CALL_CAP, "the default is the data cap");
    let worst = worst_case(MAX_503_PER_KEY + 2, &cfg);
    assert!(
        worst < timeout,
        "{} 503s need up to {worst:?}, read_timeout is {timeout:?}",
        MAX_503_PER_KEY + 2
    );
    // The arithmetic is not vacuous: far more 503s do not fit.
    assert!(worst_case(12, &cfg) > timeout);
}
