# Phase 2: GC mark scaling (`crates/lunix-gc/tests/mark_scale.rs`, `markscale.sh`)

One real mark (`lunix_gc::liveness`, daemon settings: pipeline on, 256 MiB footer cache, `resolve_batch` 65 536) over
a real `LsmIndex` on disk (persist and size-tiered compaction as the daemon leaves it: a persist every 262 144
entries, 8 runs per level) and the real radix map (fanout 512, three retained roots sharing every leaf) in the
testkit's memory store, 16 KiB chunks, every chunk live once. The extents are 8 byte payloads in segments of 1 024
extents (the extent count of a 16 MiB segment), so segment and map-node reads are memory copies: footer and node loads
are cheaper here than from a disk. Host: 16 vCPU, 30 GiB, NVMe, kernel 7.0.0, one other workload idle. Cold = the page
cache of the index run files dropped first (`sync` and `dd iflag=nocache`, i.e. `posix_fadvise(DONTNEED)`; no root);
warm = the same mark again. Single runs; the cold/warm gap is real, run to run noise is a few percent
(70 M cold: 189.2 s and 194.5 s in two runs, the second sampled by perf).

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
