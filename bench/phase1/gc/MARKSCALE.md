# Phase 2: GC mark scaling (before: fd218ff6 numbers; after: the implementation of this branch, last section) (`crates/lunix-gc/tests/mark_scale.rs`, `markscale.sh`)

One real mark (`lunix_gc::liveness`, daemon settings: pipeline on, 256 MiB footer cache, `resolve_batch` 65 536) over
a real `LsmIndex` on disk (persist and size-tiered compaction as the daemon leaves it: a persist every 262 144
entries, 8 runs per level) and the real radix map (fanout 512, three retained roots sharing every leaf) in the
testkit's memory store, 16 KiB chunks, every chunk live once. The extents are 8 byte payloads in segments of 1 024
extents (the extent count of a 16 MiB segment), so segment and map-node reads are memory copies: footer and node loads
are cheaper here than from a disk. Host: 16 vCPU, 30 GiB, NVMe, kernel 7.0.0, one other workload idle. Cold = the page
cache of the index run files dropped first (`sync` and `dd iflag=nocache`, i.e. `posix_fadvise(DONTNEED)`; no root);
warm = the same mark again. Single runs; the cold/warm gap is real, run to run noise is a few percent
(70 M cold: 189.2 s and 194.5 s in two runs, the second sampled by perf).


## After the implementation (id-ordered slices, footers once, confirms in segment order, 1 GiB buffer budget)

Default settings: `resolve_batch` 16 384, `mark_mem_bytes` 1 GiB, `leaves_per_unit` 256, 32 footer reads at once, 32 MiB footer cache.
Same host, same cells as above (seq layout, no stale entries, in-memory segments and map nodes unless a row says `file`). "Max unit" is
the longest unit of the mark (the coordinator hold); the footer and index files are cold = dropped from the page cache first.

| ids | cache | mark before | **mark after** | walk | footer pass | lookup pass | index_get | index bytes read | drains | peak heap | buffer peak | max unit |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 10 M | cold | 8.4 s | **4.4 s** | 0.5 | 1.0 | 2.7 | 1.3 | 0.5 GB | 1 | 601 MiB | 559 MiB | 7 ms |
| 10 M | warm | 7.1 s | **3.6 s** | 0.5 | 1.0 | 2.0 | 0.7 | | 1 | | | 6 ms |
| 30 M | cold | 58.1 s | **15.7 s** | 1.9 | 2.9 | 10.4 | 6.0 | 3.2 GB | 2 | 1 144 MiB | 984 MiB | 11 ms |
| 30 M | warm | 53.6 s | **12.5 s** | 1.8 | 2.9 | 7.2 | 2.9 | | 2 | | | 11 ms |
| 70 M | cold | 189.2 s | **39.5 s** | 5.9 | 6.7 | 25.8 | 15.4 | 11.6 GB | 4 | 2 194 MiB | 984 MiB | 19 ms |
| 70 M | warm | 164.9 s | **31.4 s** | 5.9 | 6.7 | 17.6 | 7.3 | 11.6 GB | 4 | | | 17 ms |

70 M ids, warm, by buffer budget (`mark_mem_bytes`): 512 MiB 32.0 s (8 drains, 21.0 GB read, heap 1 922 MiB), 1 GiB 31.8 s (4, 11.6 GB, 2 194 MiB),
2 GiB 32.3 s (2, 6.4 GB, 2 787 MiB), 4 GiB 35.4 s (1, 3.8 GB, 3 905 MiB; the budget does not bind here and the single big pass costs more cache misses).
Heap = live set (1.6 GiB) + buffers (<= the budget) + about 0.1 GiB. Slice size 65 536 instead of 16 384: same time, max unit 55 ms cold / 22 ms warm (against 17 / 19 ms).

Other cells (30 M ids, cold / warm): `rand` layout 22.1 / 18.6 s (before 375.6 / 371.5; 58 594 footer loads = 2 drains x 29 297 segments);
`stale=3` (5.83 GB index, 15 runs) 26.5 / 14.4 s (before 137.5 / 86.8; max unit 17 / 10 ms after the slice is cut to 4 MiB of index reads, 24 / 25 ms before); 10 % of the segments relocated (seq; 3.0 M confirm records, confirm pass 0.4 s) 16.6 / 13.5 s;
50 % of the segments relocated (rand; 15.1 M confirm records, confirm pass 2.0 s, loads 2 x 43 997) 26.7 / 21.2 s, max unit 26 / 26 ms.
Real files (`LUNIX_MS_STORE=file`: segments, map packs and commits of a `lunix-store` volume; footers authenticated and read from the disk):
70 M ids seq, cold **51.3 s** (footer pass 14.2 s, 7.08 GB read: the index 3.37 GB and the footers 3.7 GB; index build 526 s) and warm 32.1 s;
30 M ids rand + 10 % relocated, cold 33.0 s, warm 20.5 s. Max unit of the file cells is the `Init` listing of the segments (94 ms at 68 360 segments, pre-existing; every other unit under 30 ms).
Without the parallel footer reads (8 at once) the same cell was 59.1 s cold; per footer a cold read costs about 1.4 ms (open, trailer, footer, authentication), 0.2 ms effective at 8 in flight.
The 70 M cap rows and the 70 M file row were measured before the last two changes (slice cut by index bytes; 8 192 work points per round of footer reads); the 70 M default row, `stale=3`, 50 % relocated and the 30 M file row after.
The sampled equality check (every 1 024th chunk: the index's current copy, `get`, is a live extent of the mark) passed in every cell.

## Before (fd218ff6, the batch-per-64K lookup)

## The mark at 10, 30 and 70 M ids (seq layout, no stale entries)

| ids | cold/warm | mark | index_get | us/id | walk etc. (mark - index_get) | runs | index file bytes | get_many bytes read | device read | peak heap (mark) | live set |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 10 M | cold | 8.4 s | 6.2 s | 0.62 | 2.3 s | 6 | 484 MB | 39.8 GB (153 batches) | 0.48 GB | 502 MiB | 228 MiB |
| 10 M | warm | 7.1 s | 4.8 s | 0.48 | 2.2 s | 6 | | 39.8 GB | 0 | 502 MiB | |
| 30 M | cold | 58.1 s | 46.5 s | 1.55 | 11.6 s | 10 | 1.45 GB | 464 GB (458 batches) | 1.44 GB | 965 MiB | 686 MiB |
| 30 M | warm | 53.6 s | 41.8 s | 1.39 | 11.7 s | 10 | | 464 GB | 0 | 965 MiB | |
| 70 M | cold | **189.2 s** | 147.1 s | 2.10 | 42.1 s | 11 | 3.40 GB | 1 226 GB (1 069 batches) | 3.38 GB | 1 902 MiB | 1 602 MiB |
| 70 M | warm | **164.9 s** | 120.4 s | 1.72 | 44.5 s | 11 | | 1 226 GB | 0 | 1 902 MiB | |

Peak heap is the allocator's peak during the mark (a counting global allocator in the test), including the live set
the mark returns (23 bytes per entry) and the footer cache (256 MiB at its cap); what the batched lookup adds beyond
those is 19 MiB at 10 M, 24 MiB at 30 M, 44 MiB at 70 M.

Other layouts (30 M ids): `rand` (extents written in a fixed random permutation of the chunks, as random writes
leave a store) cold 375.6 s / warm 371.5 s with **15.1 M footer loads for 30 M entries** (footer cache 256 MiB, 29 297
segments); `stale=3` (three dead index entries per live id, persist every 65 536: 15 runs, 5.83 GB) cold 137.5 s /
warm 86.8 s, 4.23 / 2.55 us per id.

## The index alone at 70 M ids (11 runs, 3.40 GB; one thread unless noted; ids sorted once: 5.6 s)

| phase | what | time | per id |
|---|---|---|---|
| `scan` | one merged pass over every run (`iter_entries`), warm / cold | 5.0 s / 7.3 s (3.37 GB read) | 0.072 / 0.104 us |
| `join` | the same pass joined with all ids sorted (a one-pass merge-join on the public API), warm | 5.2 s, 70 M hits | 0.075 us |
| `sortp` / `sortk` | sort 70 M pending records (id, hint, ci; 56 B; 3.7 GiB) by id / by its first 8 bytes | 5.9 s / 3.6 s | |
| `lookupc@65536` | `get_many` of contiguous slices of the sorted ids (as a global sort hands them), warm; 1, 2, 4, 8 threads | 0.079, 0.040, 0.021, 0.012 us | |
| `lookupc@65536` cold | the same after dropping the cache (random windows, 0.51 GB read for 8.4 M ids) | 0.368 us | |
| `lookup@65536` | `get_many` of strided batches (what the mark does today), warm; 1 and 4 threads | 3.70 and 0.61 us | |

The device: 360 MB/s buffered sequential, 626 MB/s direct 1 MiB reads, 7.2 MB/s at 4 KiB queue depth 1 (about 550 us per
random read).

## The existing code at larger batches (70 M, warm; `resolve_batch` is a config knob)

| resolve_batch | mark | index_get | batches | peak heap | note |
|---|---|---|---|---|---|
| 65 536 (default) | 164.9 s | 120.4 s | 1 069 | 1 902 MiB | |
| 1 048 576 | 59.8 s | 30.8 s | 67 | 2 048 MiB | |
| 8 388 608 | 44.4 s | 14.1 s | 9 | 3 327 MiB | one unit about 1.5 s |
| 16 777 216 | 44.0 s | 12.9 s | 5 | 4 855 MiB | |

## Index shape and layout (30 M ids)

| cell | runs | index | cold / warm mark | index_get cold / warm | note |
|---|---|---|---|---|---|
| seq, 8 runs per level | 10 | 1.45 GB | 58.1 / 53.6 s | 46.5 / 41.8 s | |
| stale 3, cut 65 536, 8 per level | 15 | 5.83 GB | 137.5 / 86.8 s | 126.8 / 76.6 s | `lookupc` 0.132 us warm, `scan` 9.7 s warm |
| stale 3, 1 per level | 4 | 5.83 GB | 137.6 / 108.1 s | 127.1 / 98.1 s | `lookupc` 0.073 us warm, `scan` 7.0 s warm; index build 500 s against 163 s |
| rand layout, footer cache 256 MiB | 10 | 1.45 GB | 375.6 / 371.5 s | 49.6 / 45.4 s | 15.1 M footer loads |
| rand layout, footer cache 3 GiB | 10 | 1.45 GB | 97.8 s cold; 49.2 s warm at batch 8 M | 5.7 s at batch 8 M | 29 297 footer loads; non-index 43 s |

## The B2 xfs cell (real stack: ublk, xfs on the volume, fio verify, 16 KiB chunks, integrity mode, cache max 48 GiB, recheck cap 1 x), final tree

**PASS, FAIL=0**: longest wait in the space gate **1 811 ms** (bar 30 s), gate stops 0, no ENOSPC, fio verify clean in all six profiles and after detach/attach, guest fsck and `lunix fsck --deep` clean.
193 marks of up to 2.6 M entries; max unit over the marks: median 21 ms, p90 61 ms, **max 182 ms** (837 ms in the earlier build); the longest mark 41 s (3.5 GB of a churned index read while fio saturated the device), the others about 10 s.
The index of this cell holds about 1 000 bytes per live id (dead entries of overwritten chunks), so a mark follows index bytes over device rate.

## Stale hints (3 M ids, 30 % of the segments relocated and then deleted: 903 K entries hint a deleted segment; mem store)

Cold 1 443 s, warm 1 426 s, **all in the footer pass: 1.6 ms per `get_by_prefix`** (the lookup scans the memtable and every run for the prefix); units bounded to 16 lookups: max unit 90 / 55 ms (stage 6).
Nothing else in the mark is slow (lookup pass 0.4 s). Batching the stale lookups (one prefix scan per unit) is the follow-up; the bound on the unit is what this cell shows.

## Stale hints, after the stale pass (branch p2/stalehint; cell `sh3`: 3 M ids, 30 % of the segments relocated and deleted, 903 K stale hints, mem store)

| | cold | warm | max unit | prefix lookups | note |
|---|---|---|---|---|---|
| before (8e8e9dd8) | 1 472 s | 1 779 s (perf-sampled, CI running beside; 1 426 s unperturbed) | 89 / 100 ms (stage 6) | 903 168, 1 470 s | 1.6 ms per `get_by_prefix` |
| after, confirms inline in prefix order (first version) | 5.9 s | 5.5 s | 14 ms | 903 168 prefixes, 1.1 s | 70 177 footer loads for 3 812 segments (cache thrash) |
| **after** (final) | **2.7 s** | **2.2 s** | 12 ms (stage 7) | 903 168 prefixes, 0.9 s | 3 812 footer loads, 903 168 confirm records |
| after, `mark_mem_bytes` 16 MiB | | 3.1 s | 4.7 ms | | 12 drains, buffer peak 15 MiB |
| after, file store (real footers) | 4.1 s | 2.3 s | 14 ms | | |

perf of the before cell (warm): 98.5 % in `get_by_prefix`'s filter over the memtable's hash table (`memcmp` 67.5 %, key iteration 31.0 %); the run reads and CRCs are under 0.3 %.
The sampled equality with `get` passed in every cell. B2 xfs cell (1x recheck cap), this tree: **PASS, FAIL=0**, 49 checks, longest wait in the space gate 1 372 ms, gate stops 0, no ENOSPC, fio verify clean in six profiles and after detach/attach, guest fsck and `lunix fsck --deep` clean; 195 marks with entries (up to 2.6 M),
max unit median 22 ms, p90 60 ms, max 273 ms (a lookup slice on the saturated disk, stage 7; 182 ms in the markscale cell), longest mark 39 s.
Kill loops on this tree (release, crashpoints): `stack_gc_kill` 13 of 13 (10 660 s), `stack_kill` 7 of 7 (2 043 s). `ci.sh` rc 0 (fmt, clippy -D warnings, 2 663 tests, ownership). 70 M ids seq, default settings, same tree: cold 41.3 s, warm 32.4 s (before 40.6 / 32.3), max unit 18 / 17 ms.

## Final-tree cells (default settings, mem store)

| cell | cold | warm | max unit | note |
|---|---|---|---|---|
| 70 M seq | 40.6 s | 32.3 s | 20 / 18 ms | 5 drains, buffer peak 968 MiB, heap 2 216 MiB |
| 30 M, 3 dead per live id | 27.0 s | 14.8 s | 17 / 10 ms | |
| 30 M rand, 50 % of segments relocated | 27.4 s | 21.8 s | 26 / 24 ms | 15.1 M confirm records |

After the review SHOULDs (no read guard across run reads, fail-closed gaps, batched-path test): `ci.sh` rc 0 (2 664 tests); sh3 warm 2.3 s, max unit 12 ms, 3 812 footer loads; `stack_gc_kill` 13 of 13 (10 799 s); B2 xfs cell PASS, FAIL=0, 49 checks, gate wait 1 589 ms, 0 ENOSPC; 152 marks with entries, max unit median 28 ms, p90 62 ms, max 1 556 ms (one lookup slice, stage 7, `get_many`, no stale hints in that mark: a saturated disk reading 3.1 GB of index; the stale pass is stage 7 too but its marks show `prefix_lookups` 0 there).

## Slice cap (P2 slicecap): the B2 cell's index and the lookup units

The B2 xfs cell (16 KiB chunks, integrity, cache_max 48G, fio saturating the disk) before and after. Before (main 602191be, one cell run with the
slice diagnostics): the index held **2 256 live runs** at 0.74 GB (persists of 3 000 and 5 000 entries alternate between level 0 and level 1 and never made a window of
more than 8 runs of one level), and a lookup slice reads at least one block of every run: 13.5 MiB per slice for 4 MiB planned, **3.3 GB per mark** for an index of 0.75 GB (the
"3.1 GB" of the longest-unit report is a mark's `index_mib`, not one slice), units of 170 ms and 258 ms (stage 7, the saturated profiles); max unit p90 56 ms, p50 22 ms.
After (two cells, final tree): the index keeps its runs bounded (a merge window of the newest runs of level at most `l` when the runs outnumber `max` per level over the levels in use;
the planned bytes come from the live runs, and a slice is whole id buckets cut to 4 MiB, one bucket cut by key range), the largest slice read 4.1 MB, the longest lookup `get_many` 4 ms, mean 4.0-4.3 MiB per slice,
largest mark 1 070-1 088 MiB (index grown to 1 GB), max unit p50 9 ms, p90 10 ms, longest unit 120 and 130 ms (stage 2, a leaves unit: the map walk, unchanged by this work). Both cells PASS (FAIL=0, 49 checks),
longest wait in the space gate 0.8 s and 0.7 s, no ENOSPC. 70 M ids seq (11 runs, the same index as before): cold 40.6 s, warm 32.3 s (41.3 / 32.4 before); sh3 warm 2.27 s (2.3).
