# p1-gates: the three phase-1 gates measured on current main, and the crash-point gap closed (2026-11-29)

Measure only: no product code was changed. Binaries: release build of `origin/main` d88ad1a4 (and `lunixd --features crashpoints` from the same tree for item 4).
Harness: the M15 exit scripts on main (`tests/exit/fio-verify.sh`, `tests/exit/crashpoints.sh`, unmodified) and the M16 Part A scripts taken unmodified from
`origin/p1/m16` at 485e10f3 (`tests/perf/partA.sh`, `tests/perf/rawbase.sh`, fio jobs under `bench/phase1/perf/fio/`; not merged, not committed here).
Raw results (about 220 MiB: fio JSON, status JSON, logs) stay off git; this file and `bench/phase1/exit/crashpoints-table.md` are the summary.

Host: 16 vCPU AMD EPYC, 31 GiB, kernel 7.0.0, Ubuntu 26.04, fio 3.41, e2fsprogs 1.47.2, xfsprogs 6.18.0; **local NVMe, ext4 root holds the journal and the store**.
Quiet host (no other lunix work). The M16 numbers quoted for comparison were measured on another host class (kernel 7.3.0, network volume, btrfs under the
journal and store), so the comparisons are against the same cells, not the same device.

## Status on main 3dccefcb (2026-12-01)

The tables and sections below are the first measurement (d88ad1a4) and stay as history; where this section differs, this section holds.

| gate | status now |
|---|---|
| B2 fio-verify, ADR-32 latency | **PASS.** Judged against ADR-32's `full_timeout` of 60 s; the 30 s figure was a misread. On main 3dccefcb (merge of p1/b2park4), xfs: worst gate wait 4.2 s, 0 stops, 0 ENOSPC/EIO; verify, audit and fscks clean; store check 49 359 of 50 944 MiB. Earlier on that branch: xfs e1 3.7 s, e2 4.4 s; raw 1.8 s; ext4 2.0 s, all with 0 ENOSPC |
| B3 M16 stall gate | PASS (unchanged) |
| B4 write throughput | **Settled** by the ADR-33 W9 bars, now in DESIGN section 20; evidence in `p1-seqprof.md` (sequential write is device-bound) and `p1-readceil.md` (read ceiling) |
| B5 crash points | PASS (unchanged); `stack_gc_kill` 13 of 13 and `stack_kill` 7 of 7 after the B2 change |

The B2 fix (milestone b2park): a stepped urgent ladder; `get_many`, a sorted index lookup for the mark, with fewer bloom-filter checks; a compaction headroom cap; and compaction from the reserved region when writes are stopped.

Superseded rows below: the B2 verdict (30 s FAIL; xfs 59.3 s with 2 stops), the B2 section and its 30 s comparison, and the B4 "no hard gate" row.

## Verdicts (first measurement, d88ad1a4; B2 and B4 rows superseded)

| gate | verdict | key numbers |
|---|---|---|
| B2 fio-verify, ADR-32 latency (30 s) | *superseded:* **FAIL** on the 30 s check; integrity PASS | fio longest completion 81.5 s raw, 56.0 s ext4, 69.2 s xfs (all profile 5); the daemon's own gate wait is 3.1 s raw, 7.0 s ext4, **59.3 s xfs** (2 stops). 0 verify errors, audit and fscks clean |
| B3 M16 stall gate (<= 25 s) | **PASS** | largest completion 17.1 s over 12 write cells (3 repetitions each, 2 chunk sizes, w4k and seqw); 0 EIO, 0 non-zero fio exit; no throttling |
| B4 write throughput | *superseded:* **no hard gate defined**; DESIGN section 20 targets not met | 4 KiB random write 12.4 K (64 KiB chunks) and 29.1 K (16 KiB chunks) IOPS against 300 K; sequential 1 MiB write 0.34 GB/s against 3 GB/s |
| B5 crash points | **PASS** | all 9 missing points reached and run at hit 1 / middle / last: 32 runs, 0 failures; 2 of the 9 need a capped volume to be reached |

## B2: fio verify against the ADR-32 latency bound (superseded: measured against 30 s, the bound is 60 s; see the status above)

Cells: the three M15 `newF16` cells (raw, ext4, xfs; 16 KiB chunks, integrity mode, 32 GiB volume, `cache_max` 48G, all six profiles, so that the store reaches the
cap exactly as in M15), run with the harness on main (loop-bounded write run, audit, gate-side check). Daemon on CPUs 0-3, fio on 4-7, 4 queues, as in
the original `newF16` run. Profiles are QD:jobs 1:1, 32:1, 128:1, 1:8, 32:8 (p4), 128:8 (p5). Per-profile numbers come from the fio JSON of the write run; p99 is fio's
completion-latency 99th percentile (fio reports it in coarse buckets at this size, 17.1 s is the bucket edge).

| cell | p4 (32:8) fio max / p99 | p5 (128:8) fio max / p99 | gate wait max p4 / p5 (status) | gate stops | daemon latency histogram top bucket, p5 | M15 `67c7769` fio max |
|---|---|---|---|---|---|---|
| raw | 18.6 s / 2.7 s | **81.5 s** / 17.1 s | 3.1 s / 3.1 s | 0 | 2.1-4.2 s | 67.0 s |
| ext4 | 6.5 s / 3.2 s | **56.0 s** / 17.1 s | 2.8 s / 7.0 s | 0 | 4.2-8.4 s | 80.5 s |
| xfs | 23.3 s / 4.2 s | **69.2 s** / 17.1 s | 7.4 s / **59.3 s** | 2 (p5) | 33.6-67.1 s | 102.4 s |

Profiles 0-3 stay under 1.8 s (max) in every cell. Integrity (all three cells): 0 verify errors before and after the detach in all six profiles; no block changed and no
extent went written to unwritten across the detach (ext4, xfs audit); guest fsck clean twice; `lunix fsck --deep` exit 0 after the runs and after the settle; no ENOSPC, no hung-task
line; the store reached 47 GiB of the 48 GiB cap (space ledger), so the band was exercised (throttled 972 s raw, 1703 s ext4, 1935 s xfs summed over the cell's profiles).

**Against 30 s: FAIL in all three cells** on fio's completion latency. Two different causes are visible in the data:
- raw and ext4: the daemon's own worst wait is 3.1 s and 7.0 s (gate counters) and its histogram has no write above 8.4 s, so 56-81 s is outside the daemon: fio keeps 1024 writes
  outstanding (8 jobs x 128) against 128 ublk tags (one queue serves CPUs 4-7), the same tag-wait mechanism M15 diagnosed (`bench/phase1/exit/RESULTS.md`, "Finding, diagnosed on `80e1cd1`"). Not re-isolated here.
- xfs: the daemon itself is over the bound: the space gate parked writes for 59.3 s (2 stops, histogram bucket 33-67 s) in profile 5, just inside the 60 s `full_timeout` (the effective value,
  `space.full_timeout_ms` is null) and well over 30 s. The ADR-32 bound of 30 s is therefore not met by the daemon on xfs either.
Compared with M15 (`67c7769`): ext4 (56.0 vs 80.5 s) and xfs (69.2 vs 102.4 s) improved, raw is worse (81.5 vs 67.0 s); the gate wait is now bounded and visible in the status, but nothing brings fio's number under 30 s.

Harness defect found (not fixed, measure only): `fio-verify.sh` assigns `vdir` inside a trailing comment (`fto=...   # ...; vdir=$(vol_dir "$vol")`), so the store sampler
reads an empty directory and "store stayed under cache_max + ..." passes vacuously (`store_max_sampled` 0 in all three records). The cap was verified from the space ledger instead
(`space.used` after each profile, above).

## B3: M16 stall gate

Cells of `tests/perf/partA.sh` as run in the M16 T6 re-runs: 4 queues on CPUs 0-3, daemon CPUs 0-7, fio on 8-15, 8 destage workers, 4 GiB working set, `journal_max` 1 GiB, integrity volume, 3 repetitions
(w4k 60 s, seqw 30 s), 64 KiB and 16 KiB chunks, no read cells, `fsck --deep` clean after each volume. Gate: no completion above 25 s, no EIO (M16 report, stall gate). ADR-33's own
wording is "no completion above a few seconds" (research note section 7); that is stricter and is not met by the w4k cells (13-17 s in 3 of 6).

| cell | max completion per repetition (s) | worst | p99 per repetition (s) | EIO | M16 `d1850ad` (failed) | M16 T8 (`1738f2e`, other host) |
|---|---|---|---|---|---|---|
| 64 KiB w4k | 3.2 / 13.4 / 13.1 | 13.4 | 0.8 / 2.2 / 1.2 | 0 | 41.2 s | 20.1 s |
| 16 KiB w4k | 1.1 / 17.1 / 3.1 | 17.1 | 0.2 / 0.2 / 0.6 | 0 | 54.1 s | 5.1 s |
| 64 KiB seqw | 1.5 / 1.5 / 1.5 | 1.5 | 1.3 / 1.2 / 1.3 | 0 | 37.7 s | 15.8 s |
| 16 KiB seqw | 1.5 / 1.7 / 1.5 | 1.7 | 1.4 / 1.3 / 1.3 | 0 | 89.5 s, 1 EIO | 7.1 s |

All fio exit codes 0. Space gate not involved (`throttled_ms`, `delayed_writes`, `stops` 0 in every cell). Ring wait maximum since attach 4.2 s (64 KiB) and 5.5 s (16 KiB). `lunix status`
probe (1 Hz) maximum 178 ms (first sample of the first cell), otherwise 5-31 ms. **PASS.** Caveat: one session, one device class, and the two long w4k maxima (13.4 and 17.1 s) come from single
repetitions whose p99 is 2.2 s and 0.2 s, i.e. a few completions, not a sustained stall; not investigated further.

## B4: write throughput (superseded by the ADR-33 W9 bars)

Gate/bar search: the phase-1 plan (`docs/plans/v1/wip/01-p1-local-volume.md`, M16 Part A) and DESIGN section 20 list targets (4 KiB random write >= 300 K IOPS bounded by the journal device;
sequential write ingest >= 3 GB/s with `auto` on 8 workers). The M16 gate is "meet the target or explain the shortfall with evidence"; no number is set as a phase-1 exit bar for write
throughput, and the section 20 write targets are burst targets on an NVMe-backed host with a large garbage room. So there is **no hard throughput gate**; numbers below are reported against the
targets and against M16.

| cell (median of 3, min-max) | this run (local NVMe) | raw, same session (`rawbase.sh`, same file system) | DESIGN section 20 target | M16 post-fix (T8, network volume) |
|---|---|---|---|---|
| 64 KiB, 4 KiB random write QD 128 x 8, 60 s | 12.4 K IOPS (8.0-16.5 K) | 6.0 K IOPS | 300 K | 3.3 K IOPS (2.9-3.5 K) |
| 16 KiB, 4 KiB random write | 29.1 K IOPS (29.0-40.5 K) | 6.0 K IOPS | 300 K | 8.7 K IOPS (8.5-9.2 K) |
| 64 KiB, 1 MiB write QD 32 x 8, 30 s | 0.34 GB/s (316 MiB/s each repetition) | 0.53 GB/s (500 IOPS of 1 MiB) | 3 GB/s | 74 MB/s |
| 16 KiB, 1 MiB write | 0.34 GB/s (313-318 MiB/s) | 0.53 GB/s | 3 GB/s | 79 MB/s |

Not met: random write at 4-10 % of the target, sequential write at 11 % of the target. Against raw the sequential cells sit at 64 % of the same-session 1 MiB write rate of the volume
(the raw rate is the ceiling of the journal-plus-store device here, the same evidence M16 gave for the earlier host); random writes run at 2-5 x the raw 4 KiB rate because the journal batches them.
Not throttled (counters 0). No profile (CPU per I/O, `perf`) was taken in this run, so the split between device ceiling and daemon work is not established here beyond the raw comparison;
daemon CPU per I/O is in the partA records (40-99 us per 4 KiB write, about 1.7-3.1 ms per 1 MiB write). Both write cells improved 3-4 x over the M16 post-fix figures on the other host, which is
a device change and not evidence of a code change.

## B5: the nine missing crash points

The crashpoints build lists 88 points; 79 were in the table. The 9 added to `bench/phase1/exit/crashpoints-table.md`: `destage.after_seals_wait`, `destage.before_seals_wait`,
`destage.seal_submitted`, `gc.propose.after_flags`, `gc.propose.after_list_write`, `gc.propose.before_list_write`, `gc.recheck.before_delete`, `index.retire.after_swap`,
`index.retire.before_swap`. Harness: `tests/exit/crashpoints.sh` unmodified (churn workload, fio verify with backlog, two fsyncers, `lunix gc` every 15 s, 120 s workload, `commit_interval_ms` 2000,
64 KiB chunks, integrity, ext4); hit 1, middle (count+1)/2, last (80 % of the count). Every run: the daemon killed itself at the hit, recovered, fio zero errors, fsyncers clean, guest fsck clean,
`lunix fsck --deep` exit 0.

| run | points | counting run (hits) | result |
|---|---|---|---|
| default cap, 120 s | the three `destage.*seals*`/`seal_submitted`, three `gc.propose.*` | 182 / 182 / 2222; 14 each | 18 of 18 PASS (hits 1/91/145, 1/91/145, 1/1111/1777, 1/7/11 x3), recovery stall 0.36-1.6 s |
| default cap, 120 s | `index.retire.*` | 1 each | hit 1 PASS (x2); middle and last are the same hit |
| default cap, 120 s | `gc.recheck.before_delete` | **0** | UNREACHED: a recheck-only GC pass runs only while writes are paced or held (`fast_due` needs pressure), the default 48 GiB-class cap never gets there |
| 3 GiB cap (`SCEN=full SCEN_CAP=3G`, `on_full = wait`), 240 s workload and count | `gc.recheck.before_delete`, `index.retire.*`, `gc.propose.before_list_write` | 25; 46 each; 13 | 12 of 12 PASS: recheck hits 1/13/20, retire before/after 1/23/36, propose 1/7/10; recovery stall 0.31-0.34 s |

So **every point is reached**: `gc.recheck.before_delete` only on a capped volume, and `index.retire.*` has a single hit on the default workload (46 with the cap). No UNREACHED remains, no failure,
no fsck finding: 32 crash runs for the nine points, 32 PASS (20 default cap, 12 capped). The other 79 points were not rerun (their numbers date from `03b858e`; the M15 note that they should be rerun on the final main stands).

## Deviations and notes

- ADR-32 text says 30 s `full_timeout`; the daemon default in force is 60 s (`full_timeout_ms` unset). The 30 s comparison was applied as asked; the gate-side harness check (60 s + 5 s) passes in all three cells.
- fio-verify cells use fio on CPUs 4-7 (one ublk queue), as the original `newF16`; with fio on 8-15 (two queues) M15 measured a smaller tag wait. Not rerun.
- No gdb, no signals to a running daemon beyond the harnesses' own kills; no EC2 actions. The remote tree, devices and the worktree were removed after the runs (`leftovers` clean at the end of every run).
