//! Readahead over a real tier, the real S3 client (hedging, AIMD) and a fault
//! bucket, in paused time: what is fetched, how, how much, and what it costs.

#[path = "miss_common/mod.rs"]
mod miss_common;
mod readahead_common;

use std::time::Duration;

use lunix_cache::readahead::ReadaheadConfig;
use lunix_s3::{LaneKind, ReqKind};
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Select};
use miss_common::real::{fixture, modes, Fixture};
use miss_common::tier::Opts;
use miss_common::Rng;
use readahead_common::{latency, Rig};

use lunix_format::CryptoMode;

const SLOW: Duration = Duration::from_secs(2);

fn plan(f: &Fixture) -> ReadaheadConfig {
    ReadaheadConfig::plan(f.chunk_size)
}

#[tokio::test(start_paused = true)]
async fn the_plan_bounds_are_the_defaults_named() {
    let c = ReadaheadConfig::plan(16 << 10);
    assert_eq!(c.inflight_max_bytes, 64 << 20);
    assert_eq!(c.inflight_max_requests, 8);
}

#[tokio::test(start_paused = true)]
async fn prefetch_not_hedged_and_small_queue_only() {
    for f in modes(16 << 10) {
        let opts = Opts {
            hedge_budget: 1.0,
            ..Opts::patient()
        };
        let rig = Rig::new(&f, opts, 64, plan(&f)).await;
        let bed = &rig.bed;
        // Hedges are paid for by earlier demand GETs: ten of them first
        // (chunks 50..60 are the guest's, never part of a stream).
        for i in 50..60 {
            bed.tier
                .read_extent_async(&rig.hint(i))
                .await
                .expect("warm up");
        }
        let slow_first = || {
            bed.fault.clear();
            bed.fault.script(
                Select::AnyGet,
                "",
                Calls::Nth(1),
                Fault::Latency(Latency::Fixed(SLOW)),
            );
        };
        // The rig can hedge: a demand read whose first GET is slow gets a
        // second request.
        slow_first();
        let hedges = bed.be.stats().hedges_fired();
        bed.tier
            .demand()
            .read_extent_async(&rig.hint(61))
            .await
            .expect("demand");
        assert_eq!(
            bed.be.stats().hedges_fired() - hedges,
            1,
            "{:?}: the control demand read was not hedged",
            f.mode
        );

        // A stream of the guest, four chunks in a row, and its first prefetch
        // GET is slow.
        slow_first();
        let (hedges, gets, t0) = (
            bed.be.stats().hedges_fired(),
            bed.count(OpKind::GetRange),
            tokio::time::Instant::now(),
        );
        for c in 0..4 {
            rig.ra.observe(c);
        }
        rig.settle().await;
        assert!(
            bed.count(OpKind::GetRange) > gets,
            "{:?}: nothing was prefetched",
            f.mode
        );
        assert_eq!(
            bed.be.stats().hedges_fired(),
            hedges,
            "{:?}: a prefetch GET was hedged",
            f.mode
        );
        assert!(
            t0.elapsed() >= SLOW,
            "{:?}: the slow prefetch was not waited for ({:?})",
            f.mode,
            t0.elapsed()
        );

        // Small queue only: what readahead inserted is tagged, what a demand
        // read inserted is not.
        let slab = bed.tier.slab().expect("slab");
        let prefetched: Vec<usize> = (0..64)
            .filter(|&i| slab.is_prefetched(&rig.key(i)))
            .collect();
        assert_eq!(
            prefetched,
            [4, 5],
            "{:?}: the window after four hits",
            f.mode
        );
        assert_eq!(slab.prefetched_len(), 2);
        for i in (50..60).chain([61]) {
            assert!(slab.contains(&rig.key(i)), "demand chunk {i} is cached");
            assert!(
                !slab.is_prefetched(&rig.key(i)),
                "{:?}: demand chunk {i} is tagged as prefetch",
                f.mode
            );
        }
        let st = bed.tier.stats();
        assert_eq!(
            (st.prefetch_issued, st.prefetch_wasted),
            (2, 2),
            "{:?}",
            f.mode
        );
        assert_eq!(st.prefetch_issued_bytes, 2 * u64::from(f.chunk_size));
    }
}

#[tokio::test(start_paused = true)]
async fn prefetched_bytes_take_the_same_verify() {
    // The keyed modes: a flipped byte is a failed tag. (A plain extent has
    // nothing to check a payload byte against; M10's flip tests cover it.)
    for f in modes(16 << 10)
        .into_iter()
        .filter(|f| f.mode != CryptoMode::Plain)
    {
        let rig = Rig::new(&f, Opts::patient(), 16, plan(&f)).await;
        // The first ranged GET (chunks 4 and 5, merged) comes back with a byte
        // of extent 5 flipped; the refetch of it is clean.
        let inside = rig.built[0].extents[4].len + 20;
        rig.bed.fault.script(
            Select::Kind(OpKind::GetRange),
            "",
            Calls::Nth(1),
            Fault::Corrupt {
                offset: inside,
                mask: 0x10,
            },
        );
        rig.observe_all(0..4, 100).await;
        rig.settle().await;
        let st = rig.bed.tier.stats();
        assert_eq!(
            st.remote_verify_refetch, 1,
            "{:?}: the verify did not catch the flip in prefetched bytes",
            f.mode
        );
        // What was cached is the bucket's bytes, not the flipped ones.
        let slab = rig.bed.tier.slab().expect("slab");
        for c in [4, 5] {
            assert!(slab.is_prefetched(&rig.key(c)), "{:?}: chunk {c}", f.mode);
            let mut got = Vec::new();
            assert!(slab.get(&rig.key(c), &mut got));
            assert_eq!(
                got,
                rig.sealed(c),
                "{:?}: chunk {c} cached wrong bytes",
                f.mode
            );
        }
        assert_eq!(rig.ra.status().failed_chunks, 0, "{:?}", f.mode);
    }
}

#[tokio::test(start_paused = true)]
async fn random_reads_make_no_request() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let rig = Rig::new(&f, Opts::patient(), 64, plan(&f)).await;
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let reads: Vec<u64> = (0..5_000).map(|_| rng.below(100_000_000)).collect();
    rig.observe_all(reads, 500).await;
    rig.settle().await;
    let s = rig.ra.status();
    assert_eq!(s.requests, 0);
    assert_eq!(s.events_dropped, 0, "the test must not lose observations");
    assert!(rig.bed.reads().is_empty(), "a random pattern made requests");
    assert_eq!(rig.bed.tier.stats().prefetch_issued, 0);
}

#[tokio::test(start_paused = true)]
async fn sequential_run_fetches_ahead_in_coalesced_gets() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let rig = Rig::new(&f, Opts::patient(), 128, plan(&f)).await;
    latency(&rig.bed, Duration::from_millis(25));
    // The guest reads a chunk every 3 ms of virtual time and fetches nothing
    // itself, so every chunk that arrives was fetched by readahead.
    for c in 0..100 {
        rig.ra.observe(c);
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    rig.settle().await;
    let st = rig.bed.tier.stats();
    assert!(st.prefetch_issued >= 50, "issued {}", st.prefetch_issued);
    let gets = rig
        .bed
        .be
        .stats()
        .requests(LaneKind::Prefetch, ReqKind::GetRange);
    assert!(
        gets * 2 <= st.prefetch_issued,
        "{gets} GETs for {} chunks: not coalesced",
        st.prefetch_issued
    );
    // Everything it fetched is in the slab and tagged, and was verified.
    assert_eq!(
        u64::try_from(rig.bed.tier.slab().expect("slab").prefetched_len()).expect("len"),
        st.prefetch_issued
    );
}

#[tokio::test(start_paused = true)]
async fn seek_cancels_unissued_requests() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let cfg = ReadaheadConfig {
        inflight_max_requests: 1,
        ..plan(&f)
    };
    let rig = Rig::new(&f, Opts::patient(), 600, cfg).await;
    latency(&rig.bed, Duration::from_millis(25));
    rig.observe_all(0..12, 100).await;
    rig.ra.flush().await;
    let before = rig.ra.status();
    assert_eq!(before.inflight_requests, 1);
    assert!(before.queued_chunks > 0, "nothing was waiting: {before:?}");
    let handed = before.inflight_bytes / u64::from(f.chunk_size);
    // The guest jumps away.
    rig.ra.observe(500);
    rig.ra.flush().await;
    let after = rig.ra.status();
    assert_eq!(
        after.queued_chunks, 0,
        "unissued prefetch survived the seek"
    );
    assert_eq!(
        after.cancelled_chunks - before.cancelled_chunks,
        before.queued_chunks,
        "the seek cancelled exactly what was waiting"
    );
    rig.settle().await;
    // Only what was already handed out was fetched.
    assert_eq!(
        u64::try_from(rig.bed.tier.slab().expect("slab").prefetched_len()).expect("len"),
        handed
    );
    assert_eq!(rig.ra.status().requests, 1);
}

#[tokio::test(start_paused = true)]
async fn inflight_bound_respected() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let chunk = u64::from(f.chunk_size);
    // The plan's bounds, eight streams at once: eight requests, never nine.
    // A tighter byte bound: it binds before the request cap does. A tight
    // request cap.
    for (name, cfg, want_requests) in [
        ("plan", plan(&f), Some(8usize)),
        (
            "bytes",
            ReadaheadConfig {
                inflight_max_bytes: 6 * chunk,
                ..plan(&f)
            },
            None,
        ),
        (
            "requests",
            ReadaheadConfig {
                inflight_max_requests: 3,
                ..plan(&f)
            },
            Some(3),
        ),
    ] {
        let rig = Rig::new(&f, Opts::patient(), 600, cfg).await;
        latency(&rig.bed, Duration::from_millis(25));
        let reads: Vec<u64> = (0..40)
            .flat_map(|i| (0..8u64).map(move |s| s * 64 + i))
            .collect();
        rig.observe_all(reads, 100).await;
        rig.ra.flush().await;
        let mid = rig.ra.status();
        assert!(
            mid.queued_chunks > 0,
            "{name}: nothing waited behind the bound"
        );
        rig.settle().await;
        let s = rig.ra.status();
        if let Some(n) = want_requests {
            assert_eq!(s.peak_requests, n, "{name}: peak requests");
        }
        assert!(s.peak_requests <= cfg.inflight_max_requests, "{name}");
        assert!(s.peak_bytes <= cfg.inflight_max_bytes, "{name}: {s:?}");
        assert!(s.peak_bytes > 0);
        assert_eq!((s.inflight_requests, s.inflight_bytes), (0, 0), "{name}");
        if name == "bytes" {
            assert_eq!(s.peak_bytes, 6 * chunk, "the byte bound did not bind");
        }
    }
}

/// One guest reading chunks `0..n` in order, with or without readahead; the
/// virtual time it took.
async fn cold_read(f: &Fixture, n: usize, readahead: bool) -> (Duration, Rig) {
    let rig = Rig::new(f, Opts::patient(), n + 64, plan(f)).await;
    latency(&rig.bed, Duration::from_millis(25));
    let t0 = tokio::time::Instant::now();
    for c in 0..n {
        let got = if readahead {
            rig.read(c).await
        } else {
            rig.bed
                .tier
                .demand()
                .read_extent_async(&rig.hint(c))
                .await
                .expect("guest read")
                .to_vec()
        };
        assert_eq!(got, rig.sealed(c));
    }
    (t0.elapsed(), rig)
}

#[tokio::test(start_paused = true)]
async fn cold_sequential_beats_none() {
    // 64 KiB chunks, 25 ms to the bucket, 512 chunks (32 MiB) read in order.
    let f = fixture(CryptoMode::Plain, 64 << 10, 3);
    let n = 512;
    let (without, plain) = cold_read(&f, n, false).await;
    assert!(
        plain.bed.be.stats().get_window() <= 4,
        "the baseline raised the window"
    );
    let (with, rig) = cold_read(&f, n, true).await;
    rig.settle().await;
    let bytes = (n as f64) * f64::from(f.chunk_size);
    let mbps = |d: Duration| bytes / d.as_secs_f64() / 1e6;
    let ratio = without.as_secs_f64() / with.as_secs_f64();
    let st = rig.bed.tier.stats();
    let window = rig.bed.be.stats().get_window();
    eprintln!(
        "cold_sequential: none {:.3} s ({:.1} MB/s), readahead {:.3} s ({:.1} MB/s), ratio {ratio:.1}x, \
         get window {window}, issued {} used {} wasted {}, demand races {}, GETs {}",
        without.as_secs_f64(),
        mbps(without),
        with.as_secs_f64(),
        mbps(with),
        st.prefetch_issued,
        st.prefetch_used,
        st.prefetch_wasted,
        st.demand_races,
        rig.bed.count(OpKind::GetRange),
    );
    assert!(
        ratio >= 8.0,
        "only {ratio:.1}x the throughput of no readahead"
    );
    assert!(window > 4, "the AIMD GET window stayed at {window}");
    assert!(st.prefetch_used > 0 && st.prefetch_issued > 0);
}

/// A trace of `n` chunk numbers: 90 % random reads in `100..space`, and a
/// sequential stream of 100 chunks from 0 for the other 10 %, either mixed in
/// read by read (`runs = 0`) or as `runs` contiguous runs of equal length.
fn mixed_trace(rng: &mut Rng, space: usize, n: usize, runs: usize) -> Vec<usize> {
    let random = |rng: &mut Rng| {
        100 + usize::try_from(rng.below(u64::try_from(space - 100).expect("n"))).expect("n")
    };
    let mut out = Vec::new();
    if runs == 0 {
        let mut seq = 0;
        while out.len() < n {
            if rng.below(10) == 0 && seq < 100 {
                out.push(seq);
                seq += 1;
            } else {
                out.push(random(rng));
            }
        }
        return out;
    }
    let each = 100 / runs;
    let gap = (n - 100) / (runs + 1);
    for r in 0..runs {
        out.extend((0..gap).map(|_| random(rng)));
        out.extend(r * each..(r + 1) * each);
    }
    while out.len() < n {
        out.push(random(rng));
    }
    out
}

#[tokio::test(start_paused = true)]
async fn waste_bounded() {
    // 90 % random reads and 10 % sequential: the sequential reads mixed in one
    // by one (the table of eight streams is mostly random seeks, and the
    // stream rarely survives), and as two runs of 50 (it is found and
    // followed). Either way wasted prefetch is at most a tenth of the demand
    // bytes.
    for (shape, runs) in [("mixed read by read", 0usize), ("two runs of 50", 2)] {
        let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
        let space = 600usize;
        let rig = Rig::new(&f, Opts::patient(), space + 64, plan(&f)).await;
        latency(&rig.bed, Duration::from_millis(5));
        let trace = mixed_trace(&mut Rng(0xC0FF_EE00_1234_5679), space, 1_000, runs);
        for &chunk in &trace {
            rig.read(chunk).await;
        }
        rig.settle().await;
        let st = rig.bed.tier.stats();
        let demand_bytes = u64::try_from(trace.len()).expect("len") * u64::from(f.chunk_size);
        eprintln!(
            "waste_bounded ({shape}): issued {} used {} wasted {} ({} B wasted of {demand_bytes} B \
             demand = {:.2} %)",
            st.prefetch_issued,
            st.prefetch_used,
            st.prefetch_wasted,
            st.prefetch_wasted_bytes,
            100.0 * st.prefetch_wasted_bytes as f64 / demand_bytes as f64,
        );
        assert_eq!(
            st.prefetch_issued,
            st.prefetch_used + st.prefetch_wasted,
            "{shape}: every issued chunk is settled once the streams ended"
        );
        assert!(
            st.prefetch_wasted_bytes * 10 <= demand_bytes,
            "{shape}: wasted {} B of {demand_bytes} B demand",
            st.prefetch_wasted_bytes
        );
        if runs > 0 {
            assert!(
                st.prefetch_used >= 60,
                "{shape}: the runs were not followed: {st:?}"
            );
        }
        assert!(st.prefetch_issued > 0, "{shape}: readahead did not run");
    }
}

#[tokio::test(start_paused = true)]
async fn random_large_reads_make_no_request() {
    // 1 MiB reads (16 chunks of 64 KiB) anywhere in a large volume: each is
    // one access, so no stream gets a hit and nothing is prefetched. The
    // table maps only the first chunks, the rest are holes, which is no help
    // to a prefetch that never starts.
    let f = fixture(CryptoMode::Integrity, 64 << 10, 3);
    let rig = Rig::new(&f, Opts::patient(), 128, plan(&f)).await;
    latency(&rig.bed, Duration::from_millis(25));
    let mut rng = Rng(0x0DDB_1A5E_5BAD_5EED);
    for n in 0..1_000u64 {
        rig.ra.observe_range(rng.below(50_000_000), 16);
        if n % 200 == 199 {
            rig.ra.flush().await;
        }
    }
    rig.settle().await;
    let s = rig.ra.status();
    assert_eq!(s.events_dropped, 0, "the test must not lose observations");
    assert_eq!(s.requests, 0, "a random large read made a request");
    assert!(s.streams.iter().all(|v| !v.sequential));
    assert!(rig.bed.reads().is_empty(), "a GET was made");
    let st = rig.bed.tier.stats();
    assert_eq!((st.prefetch_issued, st.prefetch_wasted_bytes), (0, 0));

    // Sequential 1 MiB reads, on the other hand, are followed: four reads in
    // a row, then one request per window.
    for k in 0..6u64 {
        rig.ra.observe_range(k * 16, 16);
        rig.ra.flush().await;
    }
    assert!(
        rig.ra.status().requests > 0,
        "a scan of large reads was not followed"
    );
    rig.settle().await;
}

#[tokio::test(start_paused = true)]
async fn finish_returns_while_the_bucket_hangs() {
    let f = fixture(CryptoMode::Plain, 16 << 10, 3);
    let rig = Rig::new(&f, Opts::patient(), 64, plan(&f)).await;
    latency(&rig.bed, Duration::from_secs(3_600));
    rig.observe_all(0..6, 100).await;
    rig.ra.flush().await;
    let s = rig.ra.status();
    assert!(s.inflight_requests > 0, "nothing was in flight: {s:?}");
    // A detach does not wait for it: on a paused clock a wait would jump an
    // hour.
    let t0 = tokio::time::Instant::now();
    rig.ra.finish().await;
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "finish waited {:?}",
        t0.elapsed()
    );
    let s = rig.ra.status();
    assert_eq!((s.inflight_requests, s.inflight_bytes), (0, 0));
    assert!(s.streams.is_empty());
    let st = rig.bed.tier.stats();
    assert_eq!(st.prefetch_issued, st.prefetch_used + st.prefetch_wasted);
}

/// Lets the runtime run until the tier has a flight (bounded; a pass does not
/// depend on the bound).
async fn until_in_flight(rig: &Rig, at_least: usize) {
    for _ in 0..10_000 {
        if rig.bed.tier.in_flight() >= at_least {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the tier never had {at_least} flights");
}

#[tokio::test(start_paused = true)]
async fn a_chunk_the_guest_fetched_first_is_not_prefetch() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let rig = Rig::new(&f, Opts::patient(), 64, plan(&f)).await;
    latency(&rig.bed, Duration::from_millis(25));
    // The guest's own read of chunk 5 is on its way when the stream asks for
    // chunks 4 and 5.
    let tier = rig.bed.tier.demand();
    let h = rig.hint(5);
    let guest = tokio::spawn(async move { tier.read_extent_async(&h).await });
    until_in_flight(&rig, 1).await;
    rig.observe_all(0..4, 100).await;
    rig.ra.drain().await;
    guest.await.expect("join").expect("guest read");
    rig.bed.settle_async().await;
    let slab = rig.bed.tier.slab().expect("slab");
    assert!(slab.contains(&rig.key(5)) && slab.contains(&rig.key(4)));
    assert!(
        slab.is_prefetched(&rig.key(4)),
        "chunk 4 was fetched by readahead"
    );
    assert!(
        !slab.is_prefetched(&rig.key(5)),
        "the guest's chunk is tagged as prefetch"
    );
    let st = rig.bed.tier.stats();
    assert_eq!(
        st.prefetch_issued, 1,
        "chunk 5 was not fetched by a prefetch"
    );
    assert_eq!(slab.prefetched_len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_demand_twin_on_a_prefetch_flight_leaves_the_entry_untagged() {
    let f = fixture(CryptoMode::Integrity, 16 << 10, 3);
    let rig = Rig::new(&f, Opts::patient(), 64, plan(&f)).await;
    latency(&rig.bed, Duration::from_millis(25));
    rig.observe_all(0..4, 100).await;
    rig.ra.flush().await;
    until_in_flight(&rig, 2).await;
    // Chunks 4 and 5 are on their way for readahead; the guest wants 5 now,
    // which starts a demand twin of the flight.
    let got = rig
        .bed
        .tier
        .demand()
        .read_extent_async(&rig.hint(5))
        .await
        .expect("guest read");
    assert_eq!(got.as_ref(), rig.sealed(5).as_slice());
    rig.settle().await;
    let st = rig.bed.tier.stats();
    assert!(
        st.demand_races >= 1,
        "the demand read did not race the flight"
    );
    let slab = rig.bed.tier.slab().expect("slab");
    assert!(slab.is_prefetched(&rig.key(4)));
    assert!(slab.contains(&rig.key(5)));
    assert!(
        !slab.is_prefetched(&rig.key(5)),
        "a chunk the guest asked for is tagged as prefetch"
    );
    assert_eq!(
        st.prefetch_issued, 2,
        "both chunks were fetched by the prefetch request"
    );
    assert_eq!(slab.prefetched_len(), 1);
}
