# M12 study (a): ADR-14 revisit at segment granularity, MSR Cambridge

Date: 2026-12-09. Status: **part (a) done on MSR Cambridge. Alibaba and Tencent: not obtained. Part (b), Lunix's own traces: pending (M17).**

This file is a proposal for the lead and the maintainer. It does not edit ADR-14. The gate-outcome block to record is in the last section.

## What was run

- **Simulator:** `bench/phase2/evict/segsim` (std only, standalone crate; unit tests included). Script: `bench/phase2/evict/run-msr.sh <trace dir> <out dir>`. Raw rows: `results/<vol>.rows.csv` and `results/<vol>.info.csv`; the generated report is `results/gate.md` (the full per-volume tables are at the end of this file).
- **Traces:** the 36 MSR Cambridge files of the test host's trace directory (`bench/tracesim/TRACES.md`), 434 million request lines, streamed with `gzip -dc` (nothing decompressed to disk), no line failed to parse, no clock went backwards.
- **Run time:** 74 s of wall time for the 36 files (5 files at a time, 3 replay threads each; the largest file, prxy_1 with 169 million lines, took 74 s). The two chunk sizes are two passes per file.
- **Equivalence:** the simulator's S3-FIFO is tied to the crate's policy by `golden/s3fifo-seed1.txt` and `crates/lunix-cache/tests/evict_study_equiv.rs` (`study_s3fifo_matches_policy`); see the S3 commit.

## Model (fixed in advance, design note section 11)

1. Chunk sizes 16 KiB and 64 KiB. A cut every 60 s of trace clock (as the spike).
2. Writes stay dirty and pinned until the cut. At the cut the dirty chunks of the interval (latest version of each) are appended in first-write order to the open segment. A segment seals at 16 MiB (1024 chunks of 16 KiB or 256 of 64 KiB); footer and compression are ignored. A sealed segment is treated as synced at its cut.
3. A chunk never written in the trace lives in a base segment, laid out by logical address in 16 MiB groups.
4. A read of a chunk is an access to the segment holding its latest version. A read of a dirty chunk is a hit outside the cache (as the spike's overlay hit). Entry size is 16 MiB.
5. Capacity is 1, 5 and 10 % of the distinct segments read in the volume. A volume with fewer than 100 distinct read segments is dropped.
6. Metric: byte miss ratio, request bytes whose segment is not resident over request bytes read. The fetch bytes (misses x 16 MiB) are also in the rows (`miss_segs`).
7. Policies: LRU; S3-FIFO with promotion above 0 ("S3-FIFO-0", the crate's `PROMOTE_MIN`, the plan) and above 1 ("S3-FIFO-1", the spike) (D4); SIEVE; W-TinyLFU (copied from the spike with its tests).
8. Scan test as the spike: at the trace midpoint, twice the capacity of never reused read segments, on the spike's scan volumes (`bench/tracesim/raw/scan-volumes.txt`), at the spike's six sizes (0.5, 1, 2, 5, 10, 25 %). Per test, S3-FIFO-0 must not be more than 0.02 absolute worse than LRU.
9. Rule (plan, with S3-FIFO-0 as the incumbent, medians over volumes of the byte miss ratio):
   - A candidate wins a size when its median is at most 0.95 x the S3-FIFO-0 median.
   - Switch only if one candidate wins at 2 of the 3 sizes **and** S3-FIFO-0 fails one of: it loses to LRU on 25 % or more of the volumes at 1 % (strict, per volume, by miss bytes), or the scan test.
   - If S3-FIFO-1 alone beats S3-FIFO-0 by that margin, the outcome is "change the constant", not a policy switch.

Choices the model did not state (the simulator does this; nothing was tuned after seeing results):

- A request makes one access per distinct segment it touches (a 1 MiB read is one access to the segment, not 64). Request bytes on that segment miss or hit together.
- A read of a chunk in the still open segment (not sealed, so not synced and not evictable) is a hit outside the cache, like a dirty read. Both count in the denominator (request bytes read). Overall 1.7 % of the read bytes at 16 KiB are such local hits.
- A segment enters the policy as one insert when it seals.
- The working set is the segments that have a read access in the cache (open-segment-only reads are not counted). Capacity is the share rounded up, at least one segment.
- No filter on bytes written. The spike's 27 volumes (at least 1 GiB written) are shown as an informational line below; the rule uses every volume that passes item 5.
- Requests are rounded outwards to 4 KiB blocks, as the spike.
- Not run (marked variants in the note): "synced one cut later" and "base segments by first-read order".
- **The rule names no chunk size.** Both are run and the rule is applied to each. See the outcome.

## Volumes skipped

Dropped by item 5 (fewer than 100 distinct read segments), nothing else was skipped:

- 16 KiB chunks, 6 of 36: hm_1, rsrch_1, wdev_1, wdev_2, wdev_3, web_3.
- 64 KiB chunks, 5 of 36: rsrch_1, wdev_1, wdev_2, wdev_3, web_3 (hm_1 has 100 or more at 64 KiB).

30 (16 KiB) and 31 (64 KiB) volumes enter the medians. Scan volumes: all 10 are simulated (src2_1 included, which the spike dropped for written bytes).

## Median byte miss ratio over volumes

16 KiB chunks (30 volumes):

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0244 | 0.0258 | 0.0266 | 0.0225 | 0.0276 |
| 5 % | 0.0107 | 0.0111 | 0.0113 | 0.0111 | 0.0137 |
| 10 % | 0.0076 | 0.0075 | 0.0074 | 0.0075 | 0.0083 |

64 KiB chunks (31 volumes):

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0335 | 0.0396 | 0.0410 | 0.0331 | 0.0403 |
| 5 % | 0.0117 | 0.0120 | 0.0124 | 0.0112 | 0.0150 |
| 10 % | 0.0086 | 0.0083 | 0.0083 | 0.0080 | 0.0095 |

Median relative to S3-FIFO-0 (a candidate wins a size at 0.95 or less):

16 KiB:

| candidate | 1 % | 5 % | 10 % | wins |
|---|---|---|---|---|
| lru | 0.9435 | 0.9582 | 1.0158 | 1 |
| sieve | 0.8726 | 0.9994 | 1.0064 | 1 |
| wtinylfu | 1.0708 | 1.2334 | 1.1059 | 0 |
| s3fifo1 | 1.0316 | 1.0153 | 0.9944 | 0 |

64 KiB:

| candidate | 1 % | 5 % | 10 % | wins |
|---|---|---|---|---|
| lru | 0.8464 | 0.9729 | 1.0368 | 1 |
| sieve | 0.8360 | 0.9367 | 0.9607 | 2 |
| wtinylfu | 1.0180 | 1.2514 | 1.1447 | 0 |
| s3fifo1 | 1.0356 | 1.0338 | 0.9957 | 0 |

Informational, not the rule: medians over the simulated volumes with at least 1 GiB written (the spike's selection, 26 volumes):

16 KiB:

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0794 | 0.0831 | 0.0856 | 0.0796 | 0.1019 |
| 5 % | 0.0278 | 0.0236 | 0.0255 | 0.0223 | 0.0307 |
| 10 % | 0.0123 | 0.0124 | 0.0132 | 0.0126 | 0.0165 |

64 KiB:

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0753 | 0.0801 | 0.0817 | 0.0764 | 0.0992 |
| 5 % | 0.0155 | 0.0157 | 0.0170 | 0.0152 | 0.0207 |
| 10 % | 0.0101 | 0.0100 | 0.0103 | 0.0100 | 0.0131 |

## The rule, applied as written

| | 16 KiB chunks | 64 KiB chunks |
|---|---|---|
| a candidate wins at 2 of 3 sizes | no. SIEVE wins 1 % only (0.873), LRU wins 1 % only (0.944), W-TinyLFU none | **SIEVE wins 1 % (0.836) and 5 % (0.937)**; LRU 1 % only; W-TinyLFU none |
| S3-FIFO-0 loses to LRU at 1 % on 25 % or more of volumes | **fails**: 24 of 30 (80 %) | **fails**: 24 of 31 (77 %) |
| S3-FIFO-0 fails the scan test (more than 0.02 worse than LRU) | **fails**: 1 of 60 tests (mds_0 at 0.5 %, +0.021) | **fails**: 1 of 60 tests (usr_0 at 0.5 %, +0.031) |
| S3-FIFO-1 beats S3-FIFO-0 by 5 % at 2 sizes | no (1.032, 1.015, 0.994 of S3-FIFO-0) | no (1.036, 1.034, 0.996) |
| **Outcome of the rule** | **keep S3-FIFO-0** (no candidate wins twice) | **switch to SIEVE** (a candidate wins twice and S3-FIFO-0 fails both conditions) |

Reading, not part of the rule:

- The two chunk sizes disagree, and the plan text does not say which one counts. ADR-5's amended default is 16 KiB (`bench/tracesim/RESULTS.md`); 64 KiB stays the bulk profile. A policy is one code path for both, so a rule that fires at one chunk size and not the other is not a clear signal.
- The "loses to LRU" failure is nearly all immaterial. S3-FIFO-0 is worse than LRU by more than 0.005 absolute on only 9 of 30 volumes at 1 % (8 of 31 at 64 KiB) and on none at 5 % and 10 %. The strict per-volume comparison counts differences of a few thousandths. The rule is applied as written; this is context.
- Absolute miss ratios are small (medians 0.8 to 4 %) because one 16 MiB fetch serves the next reads around it. A 5 % relative gain at 5 % cache size is about 0.0005 absolute. SIEVE's gain at 1 % is 0.003 absolute at 16 KiB and 0.0065 at 64 KiB.
- At segment granularity LRU is as good as S3-FIFO-0 or better at 1 % and 5 % (medians 0.0244 vs 0.0258, 0.0107 vs 0.0111 at 16 KiB). S3-FIFO-0 beats S3-FIFO-1 at 1 % and 5 % at both chunk sizes, so the plan's constant (promotion above 0, D4) stays.
- The scan failures are one test each, at the smallest size (0.5 %, a cache of a handful of segments for mds_0 and usr_0).

## Decision across sources

The design note recommends (pre-registration, section 11) that a switch needs the rule to fire on (a) and on (b) separately, and that a firing on (a) alone is recorded as "pending (b)" with S3-FIFO staying. Part (b) needs M17's X4 and pgbench traces, and Alibaba and Tencent were never obtained, so (a) is the only source.

On that reading the outcome is: **S3-FIFO-0 stays the working default; the rule fires at the 64 KiB chunk size only (toward SIEVE) and is recorded as pending (b).** If the lead or the maintainer rules that (a) alone decides, or that 64 KiB is the chunk size that counts, the outcome would be a switch to SIEVE. That is a ruling for you, not one this study makes.

## Gate-outcome block proposal for ADR-14

Proposed text, for the lead and the maintainer to record (placement after the phase 0 gate outcome):

> **Gate outcome (phase 2, M12 study (a), 2026-12-09):** segment-granular replay of 30 (16 KiB chunks) and 31 (64 KiB chunks) MSR Cambridge volumes, re-segmented by write order into 16 MiB segments; Alibaba and Tencent were never obtained, and Lunix's own traces (M17) are pending. Median byte miss ratios at 1 / 5 / 10 % of the distinct read segments, 16 KiB chunks: LRU 0.0244 / 0.0107 / 0.0076, S3-FIFO 0.0258 / 0.0111 / 0.0075, SIEVE 0.0225 / 0.0111 / 0.0075, W-TinyLFU 0.0276 / 0.0137 / 0.0083; 64 KiB chunks: LRU 0.0335 / 0.0117 / 0.0086, S3-FIFO 0.0396 / 0.0120 / 0.0083, SIEVE 0.0331 / 0.0112 / 0.0080, W-TinyLFU 0.0403 / 0.0150 / 0.0095. S3-FIFO loses to LRU on 80 % (16 KiB) and 77 % (64 KiB) of volumes at 1 %, by more than 0.005 on 9 of 30 and 8 of 31, and fails one scan test (0.5 % cache, 0.021 and 0.031 worse than LRU). The fixed rule (a candidate at least 5 % better at two sizes, and S3-FIFO failing one of its rules): no candidate qualifies at 16 KiB chunks; SIEVE qualifies at 64 KiB chunks (0.836 and 0.937 of S3-FIFO at 1 and 5 %). Promotion above 1 is not better than promotion above 0. S3-FIFO with promotion above 0 stays the working default: a switch needs the rule to fire on both trace sources, and (b) is pending. Evidence: [segsim](../../bench/phase2/evict/RESULTS.md).

Open for the lead and the maintainer: whether the rule's chunk size is 16 KiB (the ADR-5 default) or either, and whether (a) alone can decide.

## Pending

| source | state |
|---|---|
| Alibaba block traces 2020 | not obtained (`bench/tracesim/TRACES.md`) |
| Tencent CBS 2018 | not obtained (`bench/tracesim/TRACES.md`) |
| (b) Lunix's own traces (X4 and pgbench) | **pending**, after M17's first green X4 (S4 commit) |

## Reproduce

Build `bench/phase2/evict/segsim` (`cargo build --release --manifest-path bench/phase2/evict/segsim/Cargo.toml`) on the test host, then run `bench/phase2/evict/run-msr.sh <trace dir> <out dir> [jobs] [threads]`. The rows are deterministic: two runs gave identical files. `segsim gate <out dir>` regenerates the report from the CSV files.

# Generated report (results/gate.md)

### Chunk size 16 KiB

Volumes: 36 files, 30 simulated, 6 dropped (fewer than 100 distinct read segments): hm_1, rsrch_1, wdev_1, wdev_2, wdev_3, web_3.

#### Median byte miss ratio over volumes

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0244 | 0.0258 | 0.0266 | 0.0225 | 0.0276 |
| 5 % | 0.0107 | 0.0111 | 0.0113 | 0.0111 | 0.0137 |
| 10 % | 0.0076 | 0.0075 | 0.0074 | 0.0075 | 0.0083 |

#### Median relative to S3-FIFO-0 (a candidate wins a size at 0.95 or less)

| candidate | 1 % | 5 % | 10 % | wins |
|---|---|---|---|---|
| lru | 0.9435 | 0.9582 | 1.0158 | 1 |
| sieve | 0.8726 | 0.9994 | 1.0064 | 1 |
| wtinylfu | 1.0708 | 1.2334 | 1.1059 | 0 |
| s3fifo1 | 1.0316 | 1.0153 | 0.9944 | 0 |

#### Failure conditions of S3-FIFO-0

- Loses to LRU (strictly) at 1 %: 24 of 30 volumes = 80.0 % (fails at 25.0 % or more): **fails**.
- Scan test (worse than LRU by more than 0.02 absolute, any size): 1 of 60 tests fail: **fails**.
- Informational, not the rule: S3-FIFO-0 worse than LRU by more than 0.005 absolute on 9 of 30 volumes at 1 %, 0 of 30 at 5 %, 0 of 30 at 10 %.

Scan tests, S3-FIFO-0 minus LRU, byte miss ratio (absolute):

| volume | 0.5 % | 1 % | 2 % | 5 % | 10 % | 25 % |
|---|---|---|---|---|---|---|
| mds_0 | +0.0210 (fail) | +0.0160 | +0.0106 | -0.0001 | -0.0010 | -0.0046 |
| mds_1 | +0.0002 | +0.0001 | +0.0000 | -0.0000 | -0.0000 | -0.0001 |
| prn_0 | +0.0057 | -0.0020 | -0.0049 | -0.0022 | -0.0039 | -0.0017 |
| proj_4 | +0.0003 | +0.0002 | +0.0001 | -0.0000 | -0.0002 | -0.0003 |
| prxy_0 | +0.0157 | +0.0092 | +0.0026 | -0.0051 | -0.0095 | -0.0047 |
| prxy_1 | -0.0103 | -0.0050 | -0.0000 | -0.0000 | -0.0000 | -0.0000 |
| src1_0 | -0.0000 | -0.0003 | +0.0009 | +0.0001 | +0.0001 | +0.0011 |
| src1_2 | +0.0135 | +0.0031 | -0.0023 | -0.0064 | -0.0030 | -0.0009 |
| src2_1 | +0.0013 | +0.0007 | +0.0003 | -0.0001 | -0.0003 | -0.0001 |
| usr_0 | -0.0392 | -0.0132 | -0.0055 | -0.0047 | -0.0000 | -0.0006 |

#### Rule outcome, chunk 16 KiB: **KEEP S3-FIFO (promotion above 0)**

Informational, not the rule: medians over the 26 simulated volumes with at least 1 GiB written:

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0794 | 0.0831 | 0.0856 | 0.0796 | 0.1019 |
| 5 % | 0.0278 | 0.0236 | 0.0255 | 0.0223 | 0.0307 |
| 10 % | 0.0123 | 0.0124 | 0.0132 | 0.0126 | 0.0165 |

#### Per-volume byte miss ratio, chunk 16 KiB

Cache size 1 % of the distinct read segments:

| volume | read segs | cap | written GiB | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|---|---|---|
| hm_0 | 2217 | 23 | 23.1 | 0.1138 | 0.1179 | 0.1202 | 0.1149 | 0.1522 |
| mds_0 | 479 | 5 | 7.8 | 0.1402 | 0.1562 | 0.1628 | 0.1424 | 0.1788 |
| mds_1 | 8580 | 86 | 2.0 | 0.0039 | 0.0040 | 0.0040 | 0.0039 | 0.0041 |
| prn_0 | 2855 | 29 | 54.0 | 0.1209 | 0.1188 | 0.1192 | 0.1180 | 0.1489 |
| prn_1 | 20184 | 202 | 30.8 | 0.0821 | 0.0827 | 0.0840 | 0.0823 | 0.1152 |
| proj_0 | 3232 | 33 | 144.9 | 0.1711 | 0.1721 | 0.1730 | 0.1708 | 0.2336 |
| proj_1 | 47737 | 478 | 35.2 | 0.0091 | 0.0092 | 0.0092 | 0.0092 | 0.0110 |
| proj_2 | 37725 | 378 | 182.6 | 0.0059 | 0.0059 | 0.0060 | 0.0059 | 0.0069 |
| proj_3 | 1558 | 16 | 3.1 | 0.0094 | 0.0098 | 0.0099 | 0.0094 | 0.0119 |
| proj_4 | 8354 | 84 | 1.4 | 0.0061 | 0.0062 | 0.0063 | 0.0062 | 0.0075 |
| prxy_0 | 2233 | 23 | 83.3 | 0.1177 | 0.1269 | 0.1276 | 0.1204 | 0.1730 |
| prxy_1 | 45063 | 451 | 748.9 | 0.0152 | 0.0102 | 0.0102 | 0.0087 | 0.0068 |
| rsrch_0 | 566 | 6 | 11.0 | 0.1237 | 0.1470 | 0.1519 | 0.1280 | 0.1760 |
| rsrch_2 | 524 | 6 | 0.6 | 0.0335 | 0.0397 | 0.0412 | 0.0332 | 0.0402 |
| src1_0 | 53498 | 535 | 814.2 | 0.0115 | 0.0112 | 0.0113 | 0.0116 | 0.0131 |
| src1_1 | 10255 | 103 | 30.4 | 0.0024 | 0.0025 | 0.0025 | 0.0024 | 0.0028 |
| src1_2 | 1530 | 16 | 44.5 | 0.1109 | 0.1140 | 0.1144 | 0.1101 | 0.1403 |
| src2_0 | 925 | 10 | 10.0 | 0.2028 | 0.2425 | 0.2478 | 0.2100 | 0.2708 |
| src2_1 | 2364 | 24 | 0.2 | 0.0083 | 0.0090 | 0.0088 | 0.0084 | 0.0114 |
| src2_2 | 3627 | 37 | 42.4 | 0.0116 | 0.0119 | 0.0120 | 0.0117 | 0.0138 |
| stg_0 | 939 | 10 | 15.9 | 0.1725 | 0.1973 | 0.2028 | 0.1772 | 0.2285 |
| stg_1 | 5533 | 56 | 6.0 | 0.0118 | 0.0119 | 0.0120 | 0.0118 | 0.0151 |
| ts_0 | 1334 | 14 | 11.9 | 0.1368 | 0.1463 | 0.1465 | 0.1398 | 0.1702 |
| usr_0 | 1240 | 13 | 13.7 | 0.1522 | 0.1390 | 0.1406 | 0.1414 | 0.1518 |
| usr_1 | 47642 | 477 | 70.9 | 0.0102 | 0.0103 | 0.0103 | 0.0100 | 0.0117 |
| usr_2 | 27483 | 275 | 34.1 | 0.0111 | 0.0110 | 0.0111 | 0.0112 | 0.0150 |
| wdev_0 | 426 | 5 | 7.4 | 0.0767 | 0.0836 | 0.0873 | 0.0769 | 0.0886 |
| web_0 | 1319 | 14 | 17.1 | 0.1150 | 0.1202 | 0.1221 | 0.1158 | 0.1496 |
| web_1 | 478 | 5 | 0.9 | 0.0072 | 0.0076 | 0.0078 | 0.0072 | 0.0086 |
| web_2 | 4937 | 50 | 0.9 | 0.0045 | 0.0045 | 0.0046 | 0.0045 | 0.0048 |

Cache size 5 % of the distinct read segments:

| volume | read segs | cap | written GiB | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|---|---|---|
| hm_0 | 2217 | 111 | 23.1 | 0.0690 | 0.0672 | 0.0678 | 0.0679 | 0.0939 |
| mds_0 | 479 | 24 | 7.8 | 0.0946 | 0.0945 | 0.0958 | 0.0940 | 0.1224 |
| mds_1 | 8580 | 429 | 2.0 | 0.0039 | 0.0039 | 0.0039 | 0.0039 | 0.0039 |
| prn_0 | 2855 | 143 | 54.0 | 0.0571 | 0.0551 | 0.0555 | 0.0562 | 0.0751 |
| prn_1 | 20184 | 1010 | 30.8 | 0.0615 | 0.0617 | 0.0622 | 0.0617 | 0.0746 |
| proj_0 | 3232 | 162 | 144.9 | 0.0758 | 0.0674 | 0.0677 | 0.0685 | 0.0861 |
| proj_1 | 47737 | 2387 | 35.2 | 0.0063 | 0.0061 | 0.0062 | 0.0063 | 0.0066 |
| proj_2 | 37725 | 1887 | 182.6 | 0.0044 | 0.0044 | 0.0044 | 0.0044 | 0.0043 |
| proj_3 | 1558 | 78 | 3.1 | 0.0069 | 0.0066 | 0.0066 | 0.0068 | 0.0086 |
| proj_4 | 8354 | 418 | 1.4 | 0.0047 | 0.0046 | 0.0047 | 0.0047 | 0.0049 |
| prxy_0 | 2233 | 112 | 83.3 | 0.0790 | 0.0740 | 0.0727 | 0.0767 | 0.1002 |
| prxy_1 | 45063 | 2254 | 748.9 | 0.0001 | 0.0001 | 0.0001 | 0.0001 | 0.0001 |
| rsrch_0 | 566 | 29 | 11.0 | 0.0440 | 0.0343 | 0.0378 | 0.0318 | 0.0472 |
| rsrch_2 | 524 | 27 | 0.6 | 0.0156 | 0.0134 | 0.0141 | 0.0154 | 0.0168 |
| src1_0 | 53498 | 2675 | 814.2 | 0.0030 | 0.0031 | 0.0031 | 0.0031 | 0.0039 |
| src1_1 | 10255 | 513 | 30.4 | 0.0018 | 0.0017 | 0.0017 | 0.0018 | 0.0019 |
| src1_2 | 1530 | 77 | 44.5 | 0.0484 | 0.0419 | 0.0425 | 0.0432 | 0.0555 |
| src2_0 | 925 | 47 | 10.0 | 0.1589 | 0.1610 | 0.1594 | 0.1585 | 0.2118 |
| src2_1 | 2364 | 119 | 0.2 | 0.0076 | 0.0076 | 0.0073 | 0.0077 | 0.0097 |
| src2_2 | 3627 | 182 | 42.4 | 0.0094 | 0.0094 | 0.0095 | 0.0094 | 0.0108 |
| stg_0 | 939 | 47 | 15.9 | 0.1323 | 0.1306 | 0.1305 | 0.1291 | 0.1738 |
| stg_1 | 5533 | 277 | 6.0 | 0.0081 | 0.0081 | 0.0082 | 0.0083 | 0.0090 |
| ts_0 | 1334 | 67 | 11.9 | 0.0727 | 0.0494 | 0.0487 | 0.0503 | 0.0704 |
| usr_0 | 1240 | 62 | 13.7 | 0.0436 | 0.0389 | 0.0403 | 0.0356 | 0.0447 |
| usr_1 | 47642 | 2383 | 70.9 | 0.0043 | 0.0042 | 0.0042 | 0.0043 | 0.0046 |
| usr_2 | 27483 | 1375 | 34.1 | 0.0068 | 0.0068 | 0.0069 | 0.0069 | 0.0076 |
| wdev_0 | 426 | 22 | 7.4 | 0.0120 | 0.0129 | 0.0132 | 0.0128 | 0.0167 |
| web_0 | 1319 | 66 | 17.1 | 0.0730 | 0.0719 | 0.0726 | 0.0726 | 0.0971 |
| web_1 | 478 | 24 | 0.9 | 0.0031 | 0.0032 | 0.0032 | 0.0031 | 0.0034 |
| web_2 | 4937 | 247 | 0.9 | 0.0042 | 0.0042 | 0.0042 | 0.0042 | 0.0041 |

Cache size 10 % of the distinct read segments:

| volume | read segs | cap | written GiB | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|---|---|---|
| hm_0 | 2217 | 222 | 23.1 | 0.0464 | 0.0436 | 0.0433 | 0.0441 | 0.0521 |
| mds_0 | 479 | 48 | 7.8 | 0.0697 | 0.0686 | 0.0685 | 0.0682 | 0.0885 |
| mds_1 | 8580 | 858 | 2.0 | 0.0038 | 0.0038 | 0.0038 | 0.0038 | 0.0037 |
| prn_0 | 2855 | 286 | 54.0 | 0.0272 | 0.0237 | 0.0236 | 0.0247 | 0.0284 |
| prn_1 | 20184 | 2019 | 30.8 | 0.0499 | 0.0494 | 0.0497 | 0.0499 | 0.0575 |
| proj_0 | 3232 | 324 | 144.9 | 0.0286 | 0.0232 | 0.0235 | 0.0233 | 0.0258 |
| proj_1 | 47737 | 4774 | 35.2 | 0.0047 | 0.0046 | 0.0046 | 0.0047 | 0.0047 |
| proj_2 | 37725 | 3773 | 182.6 | 0.0037 | 0.0036 | 0.0036 | 0.0037 | 0.0034 |
| proj_3 | 1558 | 156 | 3.1 | 0.0058 | 0.0055 | 0.0054 | 0.0056 | 0.0067 |
| proj_4 | 8354 | 836 | 1.4 | 0.0040 | 0.0039 | 0.0038 | 0.0040 | 0.0037 |
| prxy_0 | 2233 | 224 | 83.3 | 0.0532 | 0.0440 | 0.0430 | 0.0449 | 0.0478 |
| prxy_1 | 45063 | 4507 | 748.9 | 0.0001 | 0.0001 | 0.0001 | 0.0001 | 0.0001 |
| rsrch_0 | 566 | 57 | 11.0 | 0.0225 | 0.0191 | 0.0210 | 0.0173 | 0.0338 |
| rsrch_2 | 524 | 53 | 0.6 | 0.0045 | 0.0064 | 0.0064 | 0.0042 | 0.0046 |
| src1_0 | 53498 | 5350 | 814.2 | 0.0023 | 0.0026 | 0.0026 | 0.0024 | 0.0027 |
| src1_1 | 10255 | 1026 | 30.4 | 0.0014 | 0.0014 | 0.0014 | 0.0014 | 0.0014 |
| src1_2 | 1530 | 153 | 44.5 | 0.0212 | 0.0183 | 0.0183 | 0.0184 | 0.0227 |
| src2_0 | 925 | 93 | 10.0 | 0.1294 | 0.1260 | 0.1260 | 0.1228 | 0.1664 |
| src2_1 | 2364 | 237 | 0.2 | 0.0068 | 0.0066 | 0.0065 | 0.0068 | 0.0074 |
| src2_2 | 3627 | 363 | 42.4 | 0.0084 | 0.0084 | 0.0084 | 0.0083 | 0.0091 |
| stg_0 | 939 | 94 | 15.9 | 0.0979 | 0.0954 | 0.0949 | 0.0989 | 0.1338 |
| stg_1 | 5533 | 554 | 6.0 | 0.0061 | 0.0059 | 0.0060 | 0.0062 | 0.0060 |
| ts_0 | 1334 | 134 | 11.9 | 0.0320 | 0.0317 | 0.0319 | 0.0313 | 0.0583 |
| usr_0 | 1240 | 124 | 13.7 | 0.0162 | 0.0162 | 0.0176 | 0.0166 | 0.0214 |
| usr_1 | 47642 | 4765 | 70.9 | 0.0027 | 0.0026 | 0.0026 | 0.0027 | 0.0028 |
| usr_2 | 27483 | 2749 | 34.1 | 0.0052 | 0.0051 | 0.0052 | 0.0053 | 0.0053 |
| wdev_0 | 426 | 43 | 7.4 | 0.0084 | 0.0087 | 0.0088 | 0.0086 | 0.0115 |
| web_0 | 1319 | 132 | 17.1 | 0.0471 | 0.0454 | 0.0458 | 0.0465 | 0.0618 |
| web_1 | 478 | 48 | 0.9 | 0.0029 | 0.0029 | 0.0029 | 0.0029 | 0.0033 |
| web_2 | 4937 | 494 | 0.9 | 0.0039 | 0.0039 | 0.0039 | 0.0040 | 0.0035 |

### Chunk size 64 KiB

Volumes: 36 files, 31 simulated, 5 dropped (fewer than 100 distinct read segments): rsrch_1, wdev_1, wdev_2, wdev_3, web_3.

#### Median byte miss ratio over volumes

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0335 | 0.0396 | 0.0410 | 0.0331 | 0.0403 |
| 5 % | 0.0117 | 0.0120 | 0.0124 | 0.0112 | 0.0150 |
| 10 % | 0.0086 | 0.0083 | 0.0083 | 0.0080 | 0.0095 |

#### Median relative to S3-FIFO-0 (a candidate wins a size at 0.95 or less)

| candidate | 1 % | 5 % | 10 % | wins |
|---|---|---|---|---|
| lru | 0.8464 | 0.9729 | 1.0368 | 1 |
| sieve | 0.8360 | 0.9367 | 0.9607 | 2 |
| wtinylfu | 1.0180 | 1.2514 | 1.1447 | 0 |
| s3fifo1 | 1.0356 | 1.0338 | 0.9957 | 0 |

#### Failure conditions of S3-FIFO-0

- Loses to LRU (strictly) at 1 %: 24 of 31 volumes = 77.4 % (fails at 25.0 % or more): **fails**.
- Scan test (worse than LRU by more than 0.02 absolute, any size): 1 of 60 tests fail: **fails**.
- Informational, not the rule: S3-FIFO-0 worse than LRU by more than 0.005 absolute on 8 of 31 volumes at 1 %, 0 of 31 at 5 %, 0 of 31 at 10 %.

Scan tests, S3-FIFO-0 minus LRU, byte miss ratio (absolute):

| volume | 0.5 % | 1 % | 2 % | 5 % | 10 % | 25 % |
|---|---|---|---|---|---|---|
| mds_0 | +0.0198 | +0.0144 | +0.0030 | -0.0006 | -0.0040 | -0.0052 |
| mds_1 | +0.0002 | +0.0001 | +0.0000 | -0.0000 | -0.0000 | -0.0001 |
| prn_0 | +0.0004 | -0.0041 | -0.0046 | -0.0024 | -0.0039 | -0.0016 |
| proj_4 | +0.0003 | +0.0001 | +0.0000 | -0.0000 | -0.0002 | -0.0004 |
| prxy_0 | +0.0157 | +0.0050 | -0.0002 | -0.0073 | -0.0110 | -0.0058 |
| prxy_1 | -0.0058 | +0.0000 | -0.0000 | -0.0000 | -0.0000 | -0.0000 |
| src1_0 | -0.0000 | -0.0002 | +0.0007 | +0.0001 | +0.0001 | +0.0010 |
| src1_2 | +0.0052 | +0.0003 | -0.0046 | -0.0035 | -0.0026 | -0.0011 |
| src2_1 | +0.0013 | +0.0007 | +0.0003 | -0.0001 | -0.0003 | -0.0002 |
| usr_0 | +0.0307 (fail) | +0.0186 | -0.0011 | -0.0002 | -0.0002 | -0.0006 |

#### Rule outcome, chunk 64 KiB: **SWITCH to sieve**

Informational, not the rule: medians over the 26 simulated volumes with at least 1 GiB written:

| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|
| 1 % | 0.0753 | 0.0801 | 0.0817 | 0.0764 | 0.0992 |
| 5 % | 0.0155 | 0.0157 | 0.0170 | 0.0152 | 0.0207 |
| 10 % | 0.0101 | 0.0100 | 0.0103 | 0.0100 | 0.0131 |

#### Per-volume byte miss ratio, chunk 64 KiB

Cache size 1 % of the distinct read segments:

| volume | read segs | cap | written GiB | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|---|---|---|
| hm_0 | 4290 | 43 | 23.1 | 0.1037 | 0.1053 | 0.1068 | 0.1047 | 0.1437 |
| hm_1 | 128 | 2 | 0.5 | 0.5482 | 0.5366 | 0.5380 | 0.5476 | 0.3414 |
| mds_0 | 605 | 7 | 7.8 | 0.1356 | 0.1500 | 0.1569 | 0.1378 | 0.1712 |
| mds_1 | 8591 | 86 | 2.0 | 0.0039 | 0.0040 | 0.0040 | 0.0039 | 0.0042 |
| prn_0 | 4607 | 47 | 54.0 | 0.1112 | 0.1071 | 0.1070 | 0.1082 | 0.1399 |
| prn_1 | 23691 | 237 | 30.8 | 0.0828 | 0.0835 | 0.0849 | 0.0831 | 0.1195 |
| proj_0 | 4034 | 41 | 144.9 | 0.1666 | 0.1658 | 0.1668 | 0.1665 | 0.2298 |
| proj_1 | 50387 | 504 | 35.2 | 0.0093 | 0.0094 | 0.0095 | 0.0094 | 0.0113 |
| proj_2 | 38618 | 387 | 182.6 | 0.0062 | 0.0062 | 0.0063 | 0.0063 | 0.0073 |
| proj_3 | 1649 | 17 | 3.1 | 0.0099 | 0.0103 | 0.0105 | 0.0099 | 0.0127 |
| proj_4 | 8484 | 85 | 1.4 | 0.0061 | 0.0062 | 0.0063 | 0.0062 | 0.0075 |
| prxy_0 | 3042 | 31 | 83.3 | 0.1161 | 0.1211 | 0.1217 | 0.1174 | 0.1726 |
| prxy_1 | 88086 | 881 | 748.9 | 0.0003 | 0.0003 | 0.0003 | 0.0003 | 0.0003 |
| rsrch_0 | 600 | 6 | 11.0 | 0.1380 | 0.1646 | 0.1702 | 0.1441 | 0.1964 |
| rsrch_2 | 525 | 6 | 0.6 | 0.0335 | 0.0396 | 0.0410 | 0.0331 | 0.0403 |
| src1_0 | 54617 | 547 | 814.2 | 0.0101 | 0.0099 | 0.0099 | 0.0102 | 0.0115 |
| src1_1 | 12173 | 122 | 30.4 | 0.0025 | 0.0025 | 0.0025 | 0.0025 | 0.0029 |
| src1_2 | 2249 | 23 | 44.5 | 0.1140 | 0.1143 | 0.1130 | 0.1134 | 0.1433 |
| src2_0 | 1393 | 14 | 10.0 | 0.2005 | 0.2203 | 0.2224 | 0.2051 | 0.2642 |
| src2_1 | 2371 | 24 | 0.2 | 0.0083 | 0.0090 | 0.0088 | 0.0085 | 0.0113 |
| src2_2 | 3738 | 38 | 42.4 | 0.0125 | 0.0128 | 0.0129 | 0.0126 | 0.0150 |
| stg_0 | 1261 | 13 | 15.9 | 0.1723 | 0.1853 | 0.1883 | 0.1760 | 0.2256 |
| stg_1 | 5644 | 57 | 6.0 | 0.0120 | 0.0121 | 0.0122 | 0.0120 | 0.0152 |
| ts_0 | 1728 | 18 | 11.9 | 0.1301 | 0.1377 | 0.1343 | 0.1318 | 0.1598 |
| usr_0 | 2176 | 22 | 13.7 | 0.1021 | 0.1207 | 0.1137 | 0.1137 | 0.1573 |
| usr_1 | 51854 | 519 | 70.9 | 0.0125 | 0.0124 | 0.0127 | 0.0124 | 0.0143 |
| usr_2 | 28664 | 287 | 34.1 | 0.0113 | 0.0112 | 0.0113 | 0.0113 | 0.0155 |
| wdev_0 | 542 | 6 | 7.4 | 0.0678 | 0.0767 | 0.0786 | 0.0696 | 0.0789 |
| web_0 | 1923 | 20 | 17.1 | 0.1117 | 0.1164 | 0.1184 | 0.1119 | 0.1464 |
| web_1 | 535 | 6 | 0.9 | 0.0080 | 0.0088 | 0.0089 | 0.0082 | 0.0096 |
| web_2 | 4946 | 50 | 0.9 | 0.0045 | 0.0045 | 0.0046 | 0.0045 | 0.0048 |

Cache size 5 % of the distinct read segments:

| volume | read segs | cap | written GiB | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|---|---|---|
| hm_0 | 4290 | 215 | 23.1 | 0.0539 | 0.0511 | 0.0510 | 0.0522 | 0.0632 |
| hm_1 | 128 | 7 | 0.5 | 0.2213 | 0.2022 | 0.2031 | 0.2083 | 0.1926 |
| mds_0 | 605 | 31 | 7.8 | 0.0934 | 0.0928 | 0.0931 | 0.0935 | 0.1216 |
| mds_1 | 8591 | 430 | 2.0 | 0.0039 | 0.0039 | 0.0039 | 0.0039 | 0.0039 |
| prn_0 | 4607 | 231 | 54.0 | 0.0441 | 0.0419 | 0.0418 | 0.0426 | 0.0531 |
| prn_1 | 23691 | 1185 | 30.8 | 0.0614 | 0.0616 | 0.0621 | 0.0615 | 0.0754 |
| proj_0 | 4034 | 202 | 144.9 | 0.0660 | 0.0582 | 0.0581 | 0.0589 | 0.0678 |
| proj_1 | 50387 | 2520 | 35.2 | 0.0064 | 0.0063 | 0.0063 | 0.0064 | 0.0067 |
| proj_2 | 38618 | 1931 | 182.6 | 0.0045 | 0.0044 | 0.0045 | 0.0045 | 0.0044 |
| proj_3 | 1649 | 83 | 3.1 | 0.0071 | 0.0068 | 0.0068 | 0.0070 | 0.0088 |
| proj_4 | 8484 | 425 | 1.4 | 0.0047 | 0.0046 | 0.0047 | 0.0047 | 0.0049 |
| prxy_0 | 3042 | 153 | 83.3 | 0.0756 | 0.0683 | 0.0671 | 0.0698 | 0.0895 |
| prxy_1 | 88086 | 4405 | 748.9 | 0.0001 | 0.0001 | 0.0001 | 0.0001 | 0.0001 |
| rsrch_0 | 600 | 30 | 11.0 | 0.0456 | 0.0396 | 0.0383 | 0.0329 | 0.0482 |
| rsrch_2 | 525 | 27 | 0.6 | 0.0157 | 0.0135 | 0.0141 | 0.0156 | 0.0165 |
| src1_0 | 54617 | 2731 | 814.2 | 0.0028 | 0.0029 | 0.0029 | 0.0029 | 0.0036 |
| src1_1 | 12173 | 609 | 30.4 | 0.0017 | 0.0017 | 0.0017 | 0.0018 | 0.0018 |
| src1_2 | 2249 | 113 | 44.5 | 0.0408 | 0.0374 | 0.0375 | 0.0383 | 0.0507 |
| src2_0 | 1393 | 70 | 10.0 | 0.1489 | 0.1449 | 0.1467 | 0.1422 | 0.1980 |
| src2_1 | 2371 | 119 | 0.2 | 0.0076 | 0.0075 | 0.0073 | 0.0076 | 0.0096 |
| src2_2 | 3738 | 187 | 42.4 | 0.0099 | 0.0100 | 0.0101 | 0.0101 | 0.0122 |
| stg_0 | 1261 | 64 | 15.9 | 0.1249 | 0.1234 | 0.1233 | 0.1248 | 0.1710 |
| stg_1 | 5644 | 283 | 6.0 | 0.0082 | 0.0082 | 0.0082 | 0.0083 | 0.0090 |
| ts_0 | 1728 | 87 | 11.9 | 0.0429 | 0.0428 | 0.0455 | 0.0394 | 0.0715 |
| usr_0 | 2176 | 109 | 13.7 | 0.0194 | 0.0193 | 0.0216 | 0.0192 | 0.0264 |
| usr_1 | 51854 | 2593 | 70.9 | 0.0043 | 0.0042 | 0.0042 | 0.0042 | 0.0046 |
| usr_2 | 28664 | 1434 | 34.1 | 0.0069 | 0.0069 | 0.0069 | 0.0070 | 0.0077 |
| wdev_0 | 542 | 28 | 7.4 | 0.0117 | 0.0120 | 0.0124 | 0.0112 | 0.0150 |
| web_0 | 1923 | 97 | 17.1 | 0.0628 | 0.0616 | 0.0621 | 0.0629 | 0.0849 |
| web_1 | 535 | 27 | 0.9 | 0.0031 | 0.0034 | 0.0034 | 0.0032 | 0.0039 |
| web_2 | 4946 | 248 | 0.9 | 0.0042 | 0.0042 | 0.0042 | 0.0042 | 0.0041 |

Cache size 10 % of the distinct read segments:

| volume | read segs | cap | written GiB | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |
|---|---|---|---|---|---|---|---|---|
| hm_0 | 4290 | 429 | 23.1 | 0.0288 | 0.0251 | 0.0248 | 0.0256 | 0.0274 |
| hm_1 | 128 | 13 | 0.5 | 0.0849 | 0.0735 | 0.0735 | 0.0748 | 0.0623 |
| mds_0 | 605 | 61 | 7.8 | 0.0695 | 0.0655 | 0.0660 | 0.0670 | 0.0869 |
| mds_1 | 8591 | 860 | 2.0 | 0.0038 | 0.0038 | 0.0038 | 0.0039 | 0.0037 |
| prn_0 | 4607 | 461 | 54.0 | 0.0178 | 0.0144 | 0.0144 | 0.0151 | 0.0185 |
| prn_1 | 23691 | 2370 | 30.8 | 0.0490 | 0.0486 | 0.0488 | 0.0487 | 0.0568 |
| proj_0 | 4034 | 404 | 144.9 | 0.0220 | 0.0180 | 0.0178 | 0.0181 | 0.0205 |
| proj_1 | 50387 | 5039 | 35.2 | 0.0048 | 0.0047 | 0.0047 | 0.0048 | 0.0048 |
| proj_2 | 38618 | 3862 | 182.6 | 0.0038 | 0.0036 | 0.0036 | 0.0038 | 0.0035 |
| proj_3 | 1649 | 165 | 3.1 | 0.0059 | 0.0056 | 0.0056 | 0.0057 | 0.0072 |
| proj_4 | 8484 | 849 | 1.4 | 0.0040 | 0.0039 | 0.0038 | 0.0040 | 0.0037 |
| prxy_0 | 3042 | 305 | 83.3 | 0.0474 | 0.0365 | 0.0357 | 0.0366 | 0.0412 |
| prxy_1 | 88086 | 8809 | 748.9 | 0.0001 | 0.0001 | 0.0001 | 0.0001 | 0.0001 |
| rsrch_0 | 600 | 60 | 11.0 | 0.0258 | 0.0198 | 0.0214 | 0.0192 | 0.0338 |
| rsrch_2 | 525 | 53 | 0.6 | 0.0045 | 0.0065 | 0.0065 | 0.0043 | 0.0046 |
| src1_0 | 54617 | 5462 | 814.2 | 0.0021 | 0.0023 | 0.0024 | 0.0022 | 0.0024 |
| src1_1 | 12173 | 1218 | 30.4 | 0.0013 | 0.0014 | 0.0014 | 0.0013 | 0.0014 |
| src1_2 | 2249 | 225 | 44.5 | 0.0186 | 0.0160 | 0.0159 | 0.0166 | 0.0183 |
| src2_0 | 1393 | 140 | 10.0 | 0.1164 | 0.1066 | 0.1070 | 0.1046 | 0.1387 |
| src2_1 | 2371 | 238 | 0.2 | 0.0068 | 0.0065 | 0.0065 | 0.0068 | 0.0073 |
| src2_2 | 3738 | 374 | 42.4 | 0.0087 | 0.0087 | 0.0088 | 0.0086 | 0.0095 |
| stg_0 | 1261 | 127 | 15.9 | 0.0917 | 0.0856 | 0.0851 | 0.0887 | 0.1200 |
| stg_1 | 5644 | 565 | 6.0 | 0.0062 | 0.0060 | 0.0060 | 0.0062 | 0.0060 |
| ts_0 | 1728 | 173 | 11.9 | 0.0315 | 0.0293 | 0.0301 | 0.0297 | 0.0559 |
| usr_0 | 2176 | 218 | 13.7 | 0.0115 | 0.0113 | 0.0119 | 0.0114 | 0.0158 |
| usr_1 | 51854 | 5186 | 70.9 | 0.0027 | 0.0026 | 0.0026 | 0.0027 | 0.0028 |
| usr_2 | 28664 | 2867 | 34.1 | 0.0053 | 0.0052 | 0.0052 | 0.0053 | 0.0054 |
| wdev_0 | 542 | 55 | 7.4 | 0.0086 | 0.0083 | 0.0083 | 0.0080 | 0.0104 |
| web_0 | 1923 | 193 | 17.1 | 0.0360 | 0.0349 | 0.0352 | 0.0349 | 0.0481 |
| web_1 | 535 | 54 | 0.9 | 0.0029 | 0.0030 | 0.0030 | 0.0030 | 0.0036 |
| web_2 | 4946 | 495 | 0.9 | 0.0039 | 0.0039 | 0.0039 | 0.0040 | 0.0035 |

### Outcome by chunk size

- 16 KiB: KEEP S3-FIFO (promotion above 0)
- 64 KiB: SWITCH to sieve
