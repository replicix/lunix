# p1-seqprof: where the sequential 1 MiB write shortfall goes (gate B4 follow-up)

Measurement only. No product code changed. Branch `p1/seqprof` on `origin/main` 57ee8b45, release build of that tree
(`lunixd`, `lunix`, `lunix-ublk-testd`) on the remote test host, kernel 7.0.0, 16 CPUs, 31 GiB, AMD EPYC 9R45, fio 3.41.
Harness: the M16 Part A scripts of `origin/p1/m16` 485e10f3 (`tests/perf/partA.sh`, `rawbase.sh`, `lib.sh`, `perflib.sh`,
`bench/phase1/perf/fio/`), unmodified and not committed; the new files are only `tests/perf/seqprof.sh` (driver),
`tests/perf/seqprof-side.sh` (sidecar: 1 Hz device counters, block-issue trace, perf profile, pidstat; sampling only, no gdb, no
signal to the daemon) and `tests/perf/seqprof-analyze.py`. Same settings as the gate run: 4 queues on CPUs 0-3, daemon CPUs
0-7, fio on 8-15, 8 destage workers, `integrity` volume, 32 GiB volume, `journal_max` 1 GiB, 4 GiB working set, seqw = 1 MiB
write, QD 32, 8 jobs, 50 % compressible data, 30 s + 5 s ramp, w4k run before seqw as in the gate. Journal and store on the
ext4 root file system of one device.

## Result in one paragraph

The 36 % is the device, not the daemon. Lunix writes **1.54-1.56 bytes to the backing device per guest byte** (journal 1.00,
store segments 0.51, file system and the rest 0.03-0.05), so the device-ceiling rate is raw / amplification =
0.534 / 1.55 = **0.345 GB/s**, and the measured 0.340-0.343 GB/s is **98-100 % of that ceiling**. Of the 36.3 % shortfall,
35.3 points are the extra device bytes (33.0 store segments, about 2.3 other) and about 1 point is everything else (daemon
CPU, latency, ramp). The daemon is nowhere near saturated at that rate (0.67 core at 64 KiB chunks, 1.08 at 16 KiB, of 8
allotted; busiest thread 12-22 % of a core), and on a RAM-backed volume the same cell runs at **1.4-1.5 GB/s** (64 KiB chunks)
and **0.69-0.72 GB/s** (16 KiB chunks). The reclaim zero rewrite is not visible in the device trace any more (no write-zeroes
or rewrite I/O; all `lunix-coord` device writes, which include it, are 1.4-1.6 % of the guest bytes).

Note on the device: the raw numbers of this host are flat caps (4 KiB random 5988-5998 IOPS in 15 samples, 1 MiB sequential
500-504 IOPS), i.e. a rate-limited NVMe-presented device, not unthrottled local flash. That is why the amplification model
fits to 1 %; on a faster device the same 1.55 would still bound Lunix at raw / 1.55 until the daemon's own ceiling (below) is hit.

## 1. Throughput, Lunix against raw, back to back

Raw: `rawbase.sh` seqw (same file system, 1 MiB write, QD 32, 8 jobs), 3 repetitions before and 3 after the Lunix cells:
0.5332, 0.5335, 0.5374 / 0.5337, 0.5350, 0.5351 GB/s (median **0.534**). Lunix: 4 repetitions per chunk size in the main run
(2 more repetitions of 64 KiB in each of two further sessions: 0.338-0.344).

| cell | Lunix GB/s (reps) | median | vs raw 0.534 | device bytes / guest byte | ceiling = raw / amp | measured / ceiling |
|---|---|---|---|---|---|---|
| 64 KiB chunks seqw | 0.337, 0.341, 0.341, 0.343 | 0.341 | 63.8 % | 1.54-1.55 | 0.344-0.347 | 0.98-0.99 |
| 16 KiB chunks seqw | 0.340, 0.339, 0.340, 0.341 | 0.340 | 63.6 % | 1.55-1.56 | 0.342-0.345 | 0.98-1.00 |

Raw check: the device counters over the raw cells show about 0.52 GB/s of device writes for 0.534 GB/s of fio (amplification 1),
so the raw rate is the device's write cap.

## 2. Device bytes per guest byte

Whole cell window (status before the cell to 10 s after it, so the destage backlog is included), from `/sys/block/<dev>/stat`
at 1 Hz and the volume's status counters (`bytes_written`, `stored_clen`); the split from a block-layer issue trace
(`block:block_rq_issue`, 8 s inside the cell, bytes by issuing thread) of one repetition per chunk size, taken in two sessions
(64 KiB twice, 16 KiB twice, ratios agree within 0.02).

| chunk | device GB / guest GB (status) | journal (queue threads) | store segments (`lunix-seal`) | fs journal (jbd2) | `lunix-coord` (map, commit, zero) | kworker, other |
|---|---|---|---|---|---|---|
| 64 KiB | 1.54-1.55 (19.3 / 12.6) | 0.99 | 0.49 (status `stored_clen`: 0.51) | 0.017 | 0.014 | 0.053 |
| 16 KiB | 1.55-1.56 (19.4 / 12.5) | 0.99 | 0.43 (status: 0.51) | 0.008 | 0.016 | 0.043 |

The trace sees only 8 s, so its totals (1.48-1.57) scatter around the whole-window figure; the shares are what is used.
Only synchronous writes (`WS`, `WSM`) are issued; there is no discard, no write-zeroes and no large rewrite, so the
`FALLOC_FL_ZERO_RANGE` reclaim costs no data I/O on ext4 (unwritten extents). Map bytes written per cell: 0.00 GB.

Split of the 36.3 % shortfall (0.534 to 0.341 GB/s) with amp = 1 + 0.51 + 0.04 = 1.55:

| part | share of raw rate | how |
|---|---|---|
| journal write of the guest bytes | 0 (this is the raw baseline's own byte) | 1.00 |
| store segments (compressed 0.51x) | 33.0 points | 0.51 / 1.55 |
| fs journal, map and commit, zero reclaim, kworker | about 2.3 points | 0.04 / 1.55 (reclaim zero: at most 0.9 point, the whole `lunix-coord` write share) |
| daemon CPU, latency, ramp, rounding | about 1.0 point | measured 0.341 against ceiling 0.345 |
| **total** | **36.3 points** | |

Consequence: the sequential-write ratio to raw is set by the data's compressibility, `1 / (1 + clen/ulen + 0.04)`: 65 % at
the test data's 0.51, about 49 % for incompressible data, up to about 95 % for data that compresses to nothing. The journal
holds the guest bytes uncompressed; the store holds them compressed; both go to one device.

## 3. Daemon CPU (disk-backed cells, 0.34 GB/s)

`perf record -F 999 -g` of `lunixd` for 8 s inside the cell and `pidstat -t` (sampling only):

| | 64 KiB chunks | 16 KiB chunks |
|---|---|---|
| process CPU (pidstat, one core = 100 %) | 67 % | 108 % |
| daemon CPU per MiB written (harness) | 1.74-2.0 ms | 3.1-3.4 ms |
| cycles by thread name | `lunix-coord` 79 %, `lunix-q2` 10 %, `lunix-q3` 10 %, `lunix-seal` 1 % | `lunix-coord` 88 %, `lunix-q2/q3` 5 % each, `lunix-seal` 1 % |
| busiest single thread | `lunix-coord` 11.9 % of a core; queue threads 5.6 % | `lunix-coord` 22.5 %; queue threads 5.7 % |

`lunix-coord` is the name shared by the coordinator and the transient destage-cut worker threads (they appear in the 8 s
sample but exit before the harness reads its thread table, which is why its "split" line shows about a third of the process
CPU). No thread is near a core.

Top symbols (share of all samples):

| 64 KiB | % | 16 KiB | % |
|---|---|---|---|
| `ZSTD_compressBlock_fast` | 23.1 | `<lunix_index::bloom::Bloom>::maybe_contains` | 17.9 |
| `_blake3_hash_many_avx512` | 13.8 | `ZSTD_compressBlock_fast_noDict` | 16.1 |
| `memmove` (avx512) | 11.1 | `_blake3_hash_many_avx512` | 11.8 |
| `HUF_compress1X_usingCTable` | 8.1 | `_blake3_compress_in_place_avx512` | 7.3 |
| `HIST_count_parallel_wksp` (zstd) | 6.1 | `memmove` | 5.7 |
| kernel `_copy_to_iter` | 4.7 | `HUF_compress1X_usingCTable` | 4.0 |
| `crc32c` hw | 4.1 | `HIST_count_parallel_wksp` | 3.8 |
| `Bloom::maybe_contains` | 3.9 | kernel `_copy_to_iter` | 2.8 |
| `_blake3_compress_in_place_avx512` | 3.5 | `crc32c` hw | 2.7 |

Zstd (all `ZSTD_*`, `HUF_*`, `HIST_*`) is about 38 % at 64 KiB chunks, blake3 about 17 %. At 16 KiB chunks the dedup index
Bloom filter lookup is the single largest symbol (18 %, plus `Run::lookup` 2 %), the cost that makes 16 KiB chunks 1.7-1.8x as
expensive per MiB. None of this limits the disk-backed rate.

## 4. RAM-backed reference (daemon-only ceiling)

Journal and store on a fresh ext4 on a RAM block device (the daemon refuses a volume on tmpfs), 12 GiB volume, 2 GiB working
set, seqw 15 s + 5 s ramp, w4k 6 s (to keep the garbage room), 3 repetitions per chunk size.

| chunk | seqw GB/s (reps) | process CPU | busiest thread | w4k IOPS |
|---|---|---|---|---|
| 64 KiB | 1.467, 1.487, 1.427 (median 1.47) | 269 % | `lunix-coord` 40 %, queue threads 27 % | 64.4 K, 65.3 K, 64.4 K |
| 16 KiB | 0.715, 0.700, 0.691 (median 0.70) | 193 % | `lunix-coord` 38 %, queue threads 12-14 % | 58.1 K, 59.0 K, 73.8 K |

Daemon-only ceiling for this workload is 4.3x (64 KiB) and 2.1x (16 KiB) the disk-backed rate, so the daemon is not what
limits the disk-backed cell. Even here no thread is saturated; the status shows `ring_pace_rate` 1.7 GB/s (64 KiB) and
1.0 GB/s (16 KiB) with millions of paced writes, i.e. the ring pace (admission at the sustained cut rate) governs, and the
daemon spends 2.7 / 1.9 cores. A first RAM run with the small 8 GiB volume was throttled in every cell (14-19 s of
`throttled_ms`) and was discarded. In the reported run `throttled_ms` / `delayed_writes` per cell are 120/0, 305/205, 326/201
(64 KiB) and 0/0, 719/150, 0/0 (16 KiB) on 20 s windows: **not strictly valid** by the DESIGN section 20 rule except the 16 KiB
repetitions 1 and 3; the throttled time is at most 3.6 % of a window, so the rates are an upper-bound reference, not a gate.

## 5. Validity and garbage room (disk-backed cells)

`throttled_ms`, `delayed_writes` and `stops` are 0 in every disk-backed seqw and w4k cell (cumulative since attach, read at
the end of every cell) and in the two read sessions. Garbage room (`space.limit - space.used`) was 23-56 GB over all cells
(limit 64 GiB for the 32 GiB volume; used 10.7-11.2 GB at the end of the seqw cells, so 57.5-58 GB of room after them);
the DESIGN section 20 need at 0.34 GB/s is R x tau = 0.34 x 95 s = about 32 GB. Ring wait maximum since attach 2.1-3.1 s,
no parked writes at the end. All fio exit codes 0, deep fsck clean after each chunk size. The harness flagged "noisy host":
the 5-minute load average was high at the start of each run only because the preceding raw fio cells (queue depth 256 of
blocked direct I/O) count in it; nothing else ran (single agent, `lunixd` and `fio` absent before each start).

## 6. Reads (cheap add-on, 64 KiB chunks, 4 queues, page cache dropped before each cell)

Raw direct baselines of the same session (3 before, 3 after the Lunix cells): 4 KiB random read 5996-5998 IOPS, 1 MiB
sequential read 0.533-0.537 GB/s: both are the device caps. Lunix reads do not touch the device after warm-up: the store
segments are read through the page cache and the 4 GiB working set (about 2 GiB compressed) fits in RAM, so the
matching raw baseline is the **buffered** one, which was measured earlier the same day on the same host (graw, not back to back:
4 KiB random read through the page cache 4.61-4.68 M IOPS; 1 MiB sequential read 25.2-25.8 GB/s).

| cell | Lunix | raw direct | raw buffered (earlier today) | vs buffered | daemon CPU |
|---|---|---|---|---|---|
| 4 KiB random read, QD 128 x 8 | 205 K, 216 K, 216 K IOPS (p99 34-35 ms) | 6.0 K | 4.65 M | 4.4-4.6 % | 24-25 us per read, about 5 cores |
| 1 MiB sequential read, QD 32 x 8 | 8.10, 8.38, 8.41 GB/s | 0.535 | about 25 | 32-34 % | 0.58-0.60 ms per MiB |

## Proposed W9 percentages for DESIGN section 20 (not applied; DESIGN.md untouched)

Measured session ratios, lowest repetition taken for the floor. Proposed floors leave room for run-to-run scatter and apply
to a host whose raw rates are the reference of the same session (ADR-33 W9).

| row | raw reference | today (measured) | proposed required | rationale |
|---|---|---|---|---|
| 4K random write (64 KiB chunks) | raw direct 4 KiB random write, 6.0 K IOPS | 8.1-17.1 K = 134-285 % | **>= 100 %** | the journal batches small writes, so the device cap does not bind; 100 % keeps a floor under the worst repetition (1.34x) while the 16 KiB chunk case runs at 510-670 % |
| sequential write (1 MiB) | raw direct 1 MiB write, 0.534 GB/s | 63.6-63.8 % | **>= 55 %** with the data stated as 50 % compressible | device-bound: ratio = 1 / (1 + clen/ulen + 0.04), ceiling 65 % for this data (measured 98-100 % of it); 55 % leaves 10 points under the ceiling for scatter and must be restated if the test data's compressibility changes; no code change is implied |
| 4K random read, cache-hit | raw buffered 4 KiB random read, 4.65 M IOPS (or the null target) | 4.4-4.6 % | **>= 3 %** | daemon-CPU-bound (24-25 us per read on the queue and read paths); the raw-direct comparison (34-36x) is meaningless because the device is a 6 K IOPS cap and Lunix does not touch it; a 3 % floor is 140 K IOPS |
| sequential read, cache-hit | raw buffered 1 MiB read, about 25 GB/s | 32-34 % | **>= 25 %** | 8.1-8.4 GB/s today, above the 5 GB/s DESIGN target; copy plus crc32c bound |

The two read rows use a baseline taken earlier the same day, not back to back; they should be repeated with
`r4k-buffered`/`seqr-buffered` in the same run before DESIGN fixes them.

## Reproduction

`tools/remote.sh root env LUNIX_ROOT_TESTS=1 LUNIXD=... LUNIX=... TESTD=... LUNIX_HOST_QUIET=1 LUNIX_SPIKE_DIR=<scratch>
MODE=disk bash tests/perf/seqprof.sh` (needs the M16 `tests/perf` and `bench/phase1/perf/fio` files, which are git-excluded
here); `MODE=ram RAM_KEEP=<dir> RAM_GIB=22 DF_GIB=16 VOL_GIB=12 WS_GIB=2 RUNTIME=15 W_RUNTIME=6 LUNIX_MIN_FREE_GIB=2` for the
RAM reference; read cells with `RAWCELLS="r4k seqr" SKIP_READ_CELLS=0 SKIP_WRITE_CELLS=1 DROP_CACHES=1 CHUNKS=65536`.
`tests/perf/seqprof-analyze.py <result dir>` prints the tables above. Raw results are in the lead's log directory, not in the
repository.

## Deviations and notes

- Brief said local NVMe: the device behaves as a fixed-rate-cap device (see above); stated, not investigated.
- One session per cell family, one device class; 4 repetitions of each seqw cell (3 asked).
- The first attempt ran `rawbase.sh` while a failed `partA.sh` start (missing `LUNIX_ROOT_TESTS=1`) overlapped a second
  start; the second start refused on its leftovers check and nothing was touched. Both runs were discarded and repeated.
- The first block-trace attributed bytes without the device, so it counted the ublk device's requests too; fixed in the
  sidecar and repeated (the reported split is from the repeated traces).
- No gdb, no signals to the daemon; no machine start or stop. Remote build tree, scratch and the RAM device were removed; no ublk
  device, `lunixd`, `fio`, `perf`, `brd` or `null_blk` left on the host (`ublk_drv` stays loaded, as before).
- Reclaim zero rewrite share is an upper bound (all `lunix-coord` device writes: 1.4-1.6 % of guest bytes), because the
  trace does not separate it from map and commit writes.
- rust-skills: no Rust written.
