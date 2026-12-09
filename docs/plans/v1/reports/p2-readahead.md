# Report: p2 M11 `readahead` (stream detector, prefetch issuer)

## Header

- Milestone M11 `readahead`, branch `p2/readahead` on `main` dffa98f3 (M10 merged). Plan: `02-p2-s3-backend.md`, section M11. Design: below (brief, no separate note).
- Date 2026-12-09. Builds `-j 4` on the shared test host through `tools/remote.sh`, no root; nothing compiled on a workstation. No host detail is recorded in this branch.
- Backends: the real tier over the fault store (`FaultyStore` over `InMemory`) through the real `lunix_s3::AsyncBackend` (hedging, AIMD), paused time. No MinIO cell.
- No bucket layout, `lunix-format` or slab file-format change: **no FREEZE item**. The prefetch tag is an in-memory set in the slab.

## What is built

| commit | what |
|---|---|
| `ownership: readahead report path`, `slab, tier: in-memory prefetch tag and prefetch counters (readahead hook)` | the additive hook (below) and its ownership grant |
| `readahead: the stream detector (pure)` | `readahead/detect.rs`: the stream table, the window, the used/wasted accounting; no I/O, no clock |
| `readahead: the issuer over the tier's prefetch view` | `readahead/mod.rs`, `pump.rs`: `Readahead`, `Resolver` / `MapResolver`, `ReadaheadConfig`, the issuer task and its bounds; `TieredSegments::counters` (crate-internal, lands with its first user) |
| `readahead: tests`, `the heat map hook` comment, `the coalescing test fetches with readahead alone` | 20 tests in `readahead_detect.rs`, `readahead_tier.rs`, `readahead_gate.rs`, helpers in `readahead_common/` |

**Design in one paragraph.** The engine calls `Readahead::observe(chunk)` or `observe_range(first, n)` (one guest read is one access, whatever its length) from its read path. That is one `try_send` on a bounded queue (1024): the decision never blocks and never allocates a request. One task owns the `Detector` and the bounds. A stream is sequential after **3 hits** (the fourth chunk of a run; the first access starts the stream and is not a hit); the window starts at 2 chunks, doubles on each hit on a chunk that was handed out or fetched (not one that is only queued), caps at 32; a stream is topped up when no more than half a window is left (async trigger), so a request is a run of 1 to 32 chunks and the planner merges neighbours into one ranged GET. The task resolves chunk to hint through a `Resolver` on `spawn_blocking` (the daemon passes `MapResolver` over the block map), skips chunks that are local or already in the slab, and reads the rest as **one batch of `tier.prefetch()`** (class `Prefetch`, never hedged, joins M10's single flight, same pre-insert verify). At most `prefetch_inflight_max` 64 MiB and 8 requests are in flight (a request counts `chunks x chunk_size` until it ends); the rest waits in its stream's queue, where a seek cancels it. A seek (an access that is not within 2 chunks above any stream's last chunk) cancels the unissued queue of the stream touched just before it and starts a new stream; a ninth stream evicts the least recently touched. Everything the module tunes (3, 2, 2..32, 8 streams, 64 MiB, 8 requests) is the plan's; the only number of mine is the event queue (1024, in `ReadaheadConfig`, dropped and counted when full).

**The hook (own commit, additive, granted in `tools/ownership.toml`).** Outside `readahead/` the branch touches `slab/mod.rs` (`Origin`, `Slab::insert_as`, `is_prefetched`, `prefetched_len`: a `BTreeSet<Key>` in the slab state, memory only, pruned wherever an index entry goes), `tier/core.rs` (a `Prefetch`-class flight inserts with `Origin::Prefetch`), `tier/flight.rs` (`Flight::is_prefetch`), `tier/stats.rs` (six counters), `tier/mod.rs` (`counters()`). The engine is not touched: the call site is M16 (carry 3).

**Counters** (`MissStats`, `status().miss`): `prefetch_issued`, `prefetch_used`, `prefetch_wasted` and their `_bytes` (chunks x chunk size). Issued = chunks that came back from a prefetch batch; used = the guest read it (also while the fetch was still on its way: the read joins the fetch); wasted = skipped over, or its stream ended, or its stream is gone. After `finish()`, `issued == used + wasted`. `Readahead::status()` adds streams, in flight, peaks, queued, cancelled, present, failed, dropped observations.

## Review round (Opus, `32-p2-readahead-opus.md`)

| finding | fix |
|---|---|
| M1 a multi-chunk read counted as N hits | `Detector::observe_range(first, count)`: one guest read is **one access** (it extends a stream when `first` is within 2 chunks above `last` and `end > last`, and moves `last` to `first + count - 1`). The pump makes one call per `Observe`. Large random reads never make a stream; four large reads in a row do. Tests: `random_large_reads_make_no_request` (1 000 random 1 MiB reads: 0 requests, 0 GETs, 0 wasted; then six sequential 1 MiB reads are followed), `large_random_reads_are_one_access_each`, `one_large_read_is_one_hit`, `a_range_read_uses_every_fetched_chunk_it_covers` |
| S1 doubling on queued chunks | the window doubles only when the read covers a chunk that is **handed out or fetched**. `a_hit_beyond_what_was_asked_for_does_not_double` is replaced by `a_hit_on_a_chunk_that_was_only_queued_does_not_double` and `a_hit_on_a_handed_out_or_fetched_chunk_doubles`; `window_doubles_to_32_and_caps` now models the issuer (it settles what it hands out) |
| S2 wider take-over | removed: a stream is extended only within 2 chunks above its last chunk, sequential or not (the plan's rule). A stray read inside a window is a seek and does not take the scan over (`a_stray_read_inside_the_window_does_not_end_the_scan`). Cost: a guest that skips more than one chunk at a time loses the stream |
| S3 `finish()` waits | `finish()` ends the streams, **aborts** the requests in flight and returns (their flights go on in the tier); `drain()` is the waiting form, for tests and status reads. `finish_returns_while_the_bucket_hangs`: every GET hangs an hour on a paused clock, `finish` returns in under a second, `issued == used + wasted` |
| S4 issued and tag count chunks nobody fetched | tier hook: `TieredSegments::read_batch_flags_async` says per hint whether the call started the flight; only those chunks count `issued` (a chunk in the slab by then, or on its way for another read, counts `present`). A flight a `Demand` read joined is not a prefetch entry (`Flight::is_prefetch` is false once a demand read joined): it is not tagged. Race tests: `a_chunk_the_guest_fetched_first_is_not_prefetch` (the guest's flight exists first: issued 1, chunk untagged), `a_demand_twin_on_a_prefetch_flight_leaves_the_entry_untagged` (issued 2, tagged 1, a demand race counted). Not done: clearing the tag on a later demand **slab hit** (M12 carry 4) |
| S5 report | this document |
| N1, N2 | taken (the panic path counts the request's chunks; chunks the guest read while a request of an ended stream was on its way count `used`) |
| N5 | added to carry 3 |
| N3, N4, N6, N7 | not taken (N4 no longer applies: a range is one call). N8: the plan's test name is kept, and the five M10 paths stay in `[readahead]` (the table is additions only) |

## Integrity mode

Stated in the module doc and tested: readahead is a throughput feature, not a check. Prefetched bytes pass the same pre-insert verify as demand bytes (`prefetched_bytes_take_the_same_verify`: a flipped byte in a prefetched extent is caught and refetched, the cache holds the bucket's bytes). It adds no read-back after a write and no read whose purpose is detection. A random or demand-only pattern makes no request at **any read size**: a guest read is one access and a stream needs four in a row, each within two chunks above the last (`random_reads_make_no_request`, `random_never_triggers`, `random_large_reads_make_no_request`). M10's `integrity_no_extra_reads` ran unchanged and green (both ci.sh runs of the crate).

## Plan items to tests

| plan item | test (`crates/lunix-cache/tests/`) |
|---|---|
| sequential after 3 | `sequential_detected_after_3` (`readahead_detect`) |
| random never triggers | `random_never_triggers` (detector, 50 000 accesses), `random_reads_make_no_request` (tier: no GET) |
| 8 streams | `eight_interleaved_streams` (also: a ninth evicts the oldest and its fetched chunks are wasted) |
| window 2, doubles, caps at 32 | `window_doubles_to_32_and_caps`, `a_hit_beyond_what_was_asked_for_does_not_double` |
| within 2 chunks | `near_is_within_two_chunks_inclusive` |
| `Prefetch` class, not hedged, small queue only | `prefetch_not_hedged_and_small_queue_only` (3 modes; control: a demand read with the same slow GET is hedged; tagged chunks are exactly the prefetched ones) |
| seek cancels unissued | `seek_cancels_unissued` (detector), `seek_cancels_unissued_requests` (issuer, 1 request in flight), `the_seek_does_not_touch_other_streams_queues` |
| 64 MiB and 8 requests in flight | `inflight_bound_respected` (plan bounds with 8 streams: peak 8; a byte bound: peak bytes equals it; a request bound of 3: peak 3; work was waiting each time) |
| coalesced ranged GETs | `sequential_run_fetches_ahead_in_coalesced_gets` (GETs <= issued/2) |
| waste <= 10 % | `waste_bounded` |
| cold sequential >= 8x, window above 4 | `cold_sequential_beats_none` |
| gate: no queue-thread blocking | `observe_never_waits_for_the_issuer`, `observe_returns_while_the_bucket_hangs` (`readahead_gate`) |

`observe_never_waits_for_the_issuer` calls `observe` 10 000 times in a loop that never awaits, on a runtime that therefore cannot run the issuer: it returns, makes no request, and exactly `10 000 - queue` observations are dropped. `observe_returns_while_the_bucket_hangs` calls it from a plain thread while every GET hangs for an hour (real runtime); the only wait is `recv_timeout(10 s)` as the failure detector.

## Figures (virtual time, paused clock)

- **`cold_sequential_beats_none`** (64 KiB chunks, 25 ms per GET, 512 chunks = 32 MiB read in order): no readahead 12.800 s (2.6 MB/s); readahead 0.525 s (63.9 MB/s); **24.4x**. AIMD GET window **8** (the baseline stays at 4). Issued 531, used 507, wasted 24; 77 ranged GETs for 512 chunks (some are demand twins, carry 1; 32 races). Unchanged by the review round except the counts by one. The 1 GB/s target is M18's.
- **`waste_bounded`** (1 000 reads, 90 % random, 10 % sequential, 16 KiB chunks): the 100 sequential reads mixed in read by read: wasted 5.60 % of demand bytes (the table of eight is mostly seeks and the stream is rarely followed: issued 68, used 12); as two runs of 50: **2.40 %** (issued 98, used 74). Random 1 MiB reads (`random_large_reads_make_no_request`): 0 requests, 0 wasted. Both under the 10 % bound.

## Mutation table

Each mutation applied to the committed tree, the three readahead test targets run on the host, the tree reverted (`git status` clean afterwards).

| mutation | red |
|---|---|
| sequential after 2 instead of 3 | `sequential_detected_after_3`, `window_doubles_to_32_and_caps`, `a_hit_beyond_what_was_asked_for_does_not_double`, `accounting_used_wasted_and_late`, `prefetch_not_hedged_and_small_queue_only`, `sequential_run_fetches_ahead_in_coalesced_gets` |
| window not capped at 32 | `window_doubles_to_32_and_caps`, `seek_cancels_unissued_requests`, `waste_bounded`, and one more tier test that never finished (killed by pid) |
| prefetch hedged (the issuer reads through `demand()`) | `prefetch_not_hedged_and_small_queue_only`, `prefetched_bytes_take_the_same_verify`, `sequential_run_fetches_ahead_in_coalesced_gets`, `seek_cancels_unissued_requests`, `cold_sequential_beats_none` |
| seek does not cancel | `seek_cancels_unissued`, `the_seek_does_not_touch_other_streams_queues`, `seek_cancels_unissued_requests` |
| in-flight bound ignored (requests and bytes) | `inflight_bound_respected`, `seek_cancels_unissued_requests` |
| `<=` vs `<` at "within 2 chunks" | `near_is_within_two_chunks_inclusive`, `sequential_run_fetches_ahead_in_coalesced_gets` |
| prefetch issued inline on the caller (a blocking read in `observe`) | `observe_returns_while_the_bucket_hangs` (10.01 s: the failure detector) |

Review-round mutations (on the committed tree, reverted): each chunk of a read counted as a hit again (M1) turns `random_large_reads_make_no_request` red; the tag ignoring a demand join turns `a_demand_twin_on_a_prefetch_flight_leaves_the_entry_untagged` red; counting a joined chunk as issued turns `a_chunk_the_guest_fetched_first_is_not_prefetch` red; `finish` waiting turns `finish_returns_while_the_bucket_hangs` red; doubling on queued chunks turns `a_hit_on_a_chunk_that_was_only_queued_does_not_double` and `a_hit_on_a_handed_out_or_fetched_chunk_doubles` red; the wide take-over turns `a_stray_read_inside_the_window_does_not_end_the_scan` red.

## CI

`tools/ci.sh` split into its steps (disk budget; the workspace tests per crate), run on the host.

- Steps 00 to 22 (tool tests, fmt, clippy workspace, per-crate workspace tests, the eight crashpoint and feature steps, the three grep rules, feature edge, the three `lunixd` steps, ownership) ran on tip `9e83181c`, all green **except step 10** (`lunix-cache` with crashpoints), which went red once on `sequential_run_fetches_ahead_in_coalesced_gets` (a guest read that raced a prefetch made the entry untagged: 115 tagged against 116 issued). The test was fixed in `c92b5528` (paced observations, no demand read; 30 reruns clean).
- Steps 01 (fmt), 02 (clippy workspace), 03 `lunix-cache` (**254 passed**), and 10 (**259 passed**) were rerun on `c92b5528` and are green. The steps for the other crates were **not** rerun: `c92b5528` and the report commit change one test file of `lunix-cache` and this document.
- Counts on `9e83181c` (tests passed): cache 254, cli 100, crypto 101, destage 64, engine 380, format 167, fsck 120, gc 252, iface 135, index 52, journal 121, map 48, model 11, overlay 30, s3 73, s3fault 55, space 162, store 116, sync 346, testkit 222, ublk 76, lunixd 72; step 04 139, 05 118, 06 11, 07 66, 08 380, 09 6, 11 76, 12 10, 19 2, 20 87, 21 2, 22 1; clippy-only steps 13, 14 and the grep/feature steps 15 to 18 green.
- The size guard removed `target/` four times (during the `lunix-journal` and `lunix-testkit` workspace tests, step 10, and the final `lunix-cache` rerun); each time the step was rerun and passed.
- **Review round, on tip `16bd4ef8` (the report commit after it is docs only):** fmt, clippy workspace, `lunix-cache` tests (**263 passed**) and `lunix-cache` with crashpoints (**268 passed**) green; M10's `integrity_no_extra_reads` unchanged and green. The other crates' steps were **not** rerun in the review round (the change is in `lunix-cache` only; the workspace clippy covers every dependent).
- **The readahead tests run 20 times in a row on `16bd4ef8`: 20 of 20 green** (29 tests per run; the first round ran 20 of 20 on `c92b5528`).

## Deviations and decisions

1. **"Sequential after 3 consecutive hits"** is read as the fourth chunk of a run (a hit is an access that extends a stream; the first access starts it). Stated in `detect.rs`.
2. **A seek cancels the unissued prefetch of the stream touched just before it**, not of every stream: an access that fits no stream cannot say which stream it left. A stream that is evicted (ninth) loses its queue too. Issued requests are never recalled.
3. **`waste_bounded` has two traces** (mixed read by read, and two runs of 50) because the first is dominated by the table of eight (carry 2).
4. **No engine hook.** `Readahead` is complete and gated; the call site in the engine's read path needs the M16 wiring (it builds the tier and the map), see carry 3. No change to `lunix-s3`.
5. `TieredSegments::counters()` is in the issuer commit, not the hook commit: it would have been dead code alone.
6. (Superseded by the review round.) The tag now follows the flight: created by a prefetch and never joined by a demand read. `prefetch_issued` counts only chunks this prefetch request started. The tag is still set at insert and not cleared by a later demand slab hit.
7. **A stream is extended only within 2 chunks above its last chunk**, as the plan says; the wider rule of the first version (anything inside the requested window) was removed (review S2).

## Carry items

1. **M10 (S2 twin race), lead's call.** A demand read that joins an in-flight `Prefetch` flight starts a `Demand` twin of its own. A guest reading at network speed is always waiting on in-flight prefetch, so it races: 29 to 32 of 512 chunks in the cold test (6 %), each one extra GET of one chunk. Racing only when the prefetch request has not started or is overdue would keep S2's purpose and save the egress. Not changed here (`tier/` is M10's).
2. **Detector table size.** With 90 % random reads mixed in read by read, eight streams are replaced faster than a sequential stream is touched (12 of 71 prefetched chunks used). The plan says 8; the research note (4.3) says 16 to 64. The constant is `MAX_STREAMS` in `detect.rs`; a bench with Lunix's own traces (M18) should decide.
3. **M16 wiring.** Build `Readahead::new(&tiered_segments, Arc::new(MapResolver::new(map)), &runtime, ReadaheadConfig::plan(chunk_size))` next to the tier; call `observe_range(first_chunk, n)` once per guest read (the `ReadJob` helper has `ci`; the call is non-blocking, so the queue thread is fine too; do **not** call it once per chunk of one read, that is several accesses); `finish()` at detach (it aborts, it does not wait), `shutdown()` at stop. The resolver reads map nodes through the map's own view (Demand class, may fetch from the bucket): give `MapResolver` a map view that does not fetch and skips a chunk whose leaf is cold (review N5). `MapResolver` has no test of its own here (it needs a real `BlockMap`); the M16 stack test should read a cold volume sequentially and check `prefetch_used > 0`.
4. **M12 (S3-FIFO).** Read `Slab::is_prefetched(&Key)` for the small-queue-only admission. The tag is memory only (a restart forgets it: every entry then reads as demand) and is set when the flight inserts, so the policy has to ask when it first sees the key, or M12 adds an insert-time callback in `slab/`. `prefetched_len()` is for status.
5. **M3 (`lunix-s3`), not changed.** "The GET window reserves slots for `Demand`" **holds**: `exec.rs` admits `Demand` with `acquire_priority(demand_reserve)` (4 slots above the AIMD target), and `Prefetch` and `Gc` with plain `acquire` (the target only). It is an overshoot above the target, not a carve-out inside it, and **no `lunix-s3` test covers it**: add one (a prefetch backlog at the target does not delay a demand read). The cold test saw the window rise from 4 to 8 on prefetch traffic alone.
6. **Phase 4 heat map.** `detect.rs` says what is reusable (bounds, resolver, skip-what-is-here, tag) and what is missing (a queue of stream-less runs behind the detector's, a settle that does not count them against a stream).
