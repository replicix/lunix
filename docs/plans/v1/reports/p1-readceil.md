# p1-readceil: cache-hit reads against the ublk framework ceiling (ADR-33 W9)

Measurement only. No product code changed; DESIGN.md untouched. Branch `p1/readceil` on `origin/main` dec236a4, release build
(`lunixd`, `lunix`, `lunix-ublk-testd`, and `ublk-spike` of `spikes/ublk-baseline`, libublk 0.4.8) on the remote test host,
kernel 7.0.0, 16 CPUs, 31 GiB, AMD EPYC 9R45, fio 3.41. Harness: the M16 Part A scripts of `origin/p1/m16` 485e10f3
(`tests/perf/partA.sh`, `lib.sh`, `perflib.sh`, `bench/phase1/perf/fio/{fill,warm,r4k,seqr}.fio`), unmodified and not committed;
the only new file is `tests/perf/readceil.sh` (driver). One session per topology, back to back: null target (3 reps), Lunix
(3 reps), null target again (3 reps). Same on both sides: 4 queues, depth 128, queue threads on CPUs 0-3, fio 8 jobs, io_uring
direct, r4k = 4 KiB random read QD 128, seqr = 1 MiB sequential read QD 32, 4 GiB working set, 30 s + 5 s ramp. Lunix: 64 KiB
chunks, `integrity` volume, 32 GiB, `read_cache_max` = 6 GiB (volume.json; the default 128 MiB cannot hold the working set), the
set written, then one 1 MiB sequential pass to warm the cache, no write cells.

## Cache-hit confirmation

The status JSON has no read-cache hit counter (`space.cache` is the write cache and reads 0). Evidence instead, per cell:
the daemon's resident set goes from 0.57 GiB at attach to 4.86 GiB after the warm pass (the 4 GiB of decoded chunks) and then
does not move over the six measured cells (5 091 964 to 5 092 952 KiB; 5 198 800 to 5 198 860 KiB in session B), so nothing is
inserted or evicted; the four `lunix-read-N` store-read threads use 0.00 s of CPU in every measured cell (in the default-cache
run of p1-seqprof they used 20-26 s each); the queue threads use all the CPU (29.2 of 30 s). So the cells are cache hits served
on the queue threads.

## Results

Latencies are fio completion latency (clat) in ms. At 8 jobs x QD 128 = 1024 requests in flight they are queueing time
(about 1024 / IOPS), not service time; they say how deep the pile is, not how fast one read is.

Session A: the Lunix cell setup (fio on CPUs 8-15, daemon CPUs 0-7). The kernel maps CPUs 8-11 to queue 2 and 12-15 to queue 3,
so only **2 of the 4 queues carry load** (the same for both sides).

| cell | null target (6 runs, before and after) | Lunix (3 runs) | Lunix / null |
|---|---|---|---|
| 4 KiB random read, IOPS | median 241.9 K (238.3-247.1 K); p50 2.47-2.61 ms, p99 28.97-29.23 ms | median 341.2 K (339.7-342.6 K); p50 1.71-1.73 ms, p99 20.58 ms | **1.41** |
| 1 MiB sequential read, GB/s | median 19.92 (19.71-19.99); p50 13.17-13.30 ms, p99 17.43-17.69 ms | median 9.79 (9.76-9.93); p50 26.87-27.39 ms, p99 27.92-28.18 ms | **0.49** (0.49-0.50) |

Session B: fio on CPUs 4-15, daemon CPUs 0-3 (everything else as A): **3 of 4 queues carry load**.

| cell | null target (6 runs) | Lunix (3 runs) | Lunix / null |
|---|---|---|---|
| 4 KiB random read, IOPS | median 903.7 K (543-965 K, scatter 43 %); p50 0.06-0.32 ms, p99 18.7-22.4 ms | median 715.0 K (713.1-715.6 K); p50 0.79-0.81 ms, p99 10.7-11.2 ms | **0.79** (0.74 against the best null run, 1.32 against the worst) |
| 1 MiB sequential read, GB/s | median 19.95 (19.79-20.06); p50 13.17-13.30 ms, p99 17.43 ms | median 9.63 (9.62-9.66); p50 27.66-27.92 ms, p99 28.44 ms | **0.48** |

Lunix CPU: r4k 5.7-5.9 us per read (A) and 4.1-4.2 us (B); seqr 206-217 us per 1 MiB. In both sessions every loaded queue
thread is at 29.0-29.2 s of 30 s: Lunix is queue-thread-bound on cache hits.

## Why the null target is not one number for r4k

In session A the null target is **not saturated**: its two loaded queue threads are 50 % busy and fio waits on cross-CPU
completions; at 4 queues and depth 128 with one batch per wake-up the framework is latency-bound at about 240 K IOPS, and
Lunix, whose slower queue threads keep a deeper batch per wake-up, passes it. A diagnostic of the null target alone, 10 s runs
(not committed): fio on 8-15 gave 243 K; fio on CPUs 0-3 (sharing the queue CPUs) 774 K; queue threads on 0-7 491 K; depth 32
495 K; and 16 queues x depth 256 with fio on 4-7, the BASELINE.md setup, 3.93 M (4 queue threads 81-84 % busy), matching the
3.8 M of DESIGN section 20. So the framework ceiling for 4 KiB reads depends on how many queues are loaded and on the CPU
layout by a factor of 4-16; "the null target at the same queue count" is only a ceiling when the null target is kept busy.
Session B keeps three queues loaded and gives 0.9 M with a wide scatter (543-965 K over 6 runs), about 300 K per loaded queue
against Lunix's 238 K per loaded queue. The sequential read has no such problem (null 19.8-20.1 GB/s in all 12 runs,
copy-bound).

Earlier numbers for context (p1-seqprof section 6, default 128 MiB cache, so store reads through the page cache): r4k 205-216 K,
seqr 8.10-8.41 GB/s. With the working set in the read cache: 341 K and 9.8 GB/s in the same topology.

## Proposed bars (not applied)

| row | proposed bar | measured | rationale |
|---|---|---|---|
| cache-hit 1 MiB sequential read | **>= 40 % of the null-target rate** of the same session (1 MiB, QD 32, 8 jobs, 4 queues), cache holding the working set | 48-50 % in both topologies, 6 of 6 Lunix runs 0.48-0.50 | Tight ratio (null 19.7-20.1, Lunix 9.6-9.9 GB/s), independent of topology. Lunix does the copy plus assembly from 16 decoded chunks per MiB on queue threads that are 100 % busy, so half the copy-only ceiling is expected. 40 % leaves 20 % relative margin, as the 3 % floor of p1-seqprof did not. |
| cache-hit 4 KiB random read | **>= 60 % of the null-target rate of the same session**, measured with 3 or more loaded queues (fio on CPUs 4-15, daemon on 0-3, 4 queues, depth 128, QD 128 x 8), null taken as the median of at least 6 runs (before and after) | 0.79 (0.74-0.79 against the better null runs) | The ratio at 2 loaded queues is meaningless (1.41, null not saturated). With 3 loaded queues Lunix is queue-thread-bound at 4.1-4.2 us per read against about 1 us for the framework, so 25-30 % of the ceiling is the product's own work. 60 % leaves margin for the null target's 43 % scatter (a single null run of 965 K against Lunix 715 K is 0.74). If a single-number floor is preferred: 500 K IOPS (the DESIGN section 20 target, met at 715 K) in the same topology. |
| p99 latency at saturation | no bar at QD 128 x 8 | 10.7-20.6 ms (Lunix), 19-29 ms (null) | Both sides are queueing time at 1024 in flight; the DESIGN section 20 150 us is a service-time target. If wanted, a QD 1 cell (not measured here) against the null target's 3.1 us p50 / 9.9 us p99 of BASELINE.md. |

## Validity and caveats

- Both sessions: all fio exit codes 0, `lunix fsck --deep` clean, `throttled_ms` irrelevant (no writes). The harness flags
  "noisy host" because the 5-minute load average (counting blocked direct I/O of the null cells just before) was above 2 at
  the start of the Lunix part; nothing else ran (`lunixd`, `fio`, `ublk-spike`, `null_blk` absent before each session).
- Session A is the exact setup of the Lunix cells of p1-seqprof; session B differs only in fio CPUs (4-15) and daemon CPUs
  (0-3, so that the daemon's other threads do not share CPUs with fio). Queues stay at 4 on both sides, as asked; DESIGN's
  3.8 M figure used 16 queues x depth 256 and is not the same topology.
- One session each for A and B, 3 Lunix runs per cell; null target 6 runs per cell. The null target's r4k scatter in B
  (543-965 K) is a property of the framework in that topology, not of the harness.
- Raw results (fio JSON, status JSON, results.jsonl, readceil.tsv) are kept outside the repository with the logs.
