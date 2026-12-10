# Report: p2 M12 `evict` (S3-FIFO and segment eviction)

## Header

- Milestone M12 `evict`, branch `p2/evict`. Plan: `02-p2-s3-backend.md`, section M12. Design note: `m12-evict-design.md` (lead), reviewed by Fable (`33-p2-evict-design-fable.md`).
- Date 2026-12-09. All builds and tests `-j 4` on the shared test host through `tools/remote.sh`, no root. Nothing was compiled on a workstation. No host detail is recorded in this branch.
- Backends: the real tier over the fault store (`FaultyStore` over `InMemory`) through the real `lunix_s3::AsyncBackend`. No MinIO cell.
- No bucket layout, `lunix-format` or file-format change: **no FREEZE item**. The policy is memory only.
- Maintainer rulings of 2026-12-09: D5 (the evidence rule) is signed off. On the study, S3-FIFO stays the working default (see "The trace study").

## What is built, run by run

| run | commits | what |
|---|---|---|
| A policy | `f7937133` policy trait and S3-FIFO, `941f337d` policy tests, `93be580a` compact S3-FIFO layout | `evict/mod.rs` (`Policy`, `Victim`, `Role`), `evict/s3fifo.rs`. One policy generic over the key, so it serves slab entries and whole segments. |
| B seams | `097d9a9d` slab entries by age and forced reclaim, `1f5d0aa7` inventory forced sidecar put, batch mark, disk-unknown flag, `3481c1a4` tier cache events, `d4fa84d1` tier local-only size, `06d50900` tier evict door | additive seams in the M10 files. The door (`tier/evict.rs`) is the only code that unlinks a segment. |
| lead, in the runs | `4e5f2f10` raw trailer and envelope of a sealed segment, `0baea217` `segment_tail` seam, `2c882bee`, `94488cba`, `9a0dbb7d` ownership and crash-point registry | the Q14 seam is built (`LocalVolume::segment_tail`), so a segment with no footer entry can be evicted. |
| door fixes | `792f5a4f` evict door fixes from the Fable review, `dd632aec` kill test at every inner point | Fable door review S1 to S8. |
| C segments | `1c234628` pins and the head probe, `059acfef` whole-segment pass, `b421b3db` restart reconcile and policy rebuild, `229eedf9` never-evict tests | `evict/evidence.rs`, `segment.rs`, `restart.rs`. |
| C fixes | `588dd22b` pin set once per batch, role guard, one listing at open, `6d2d1bbe` kill test uses the reconcile, `6ae6a83f`, `e3219040`, fmt commits | Fable run C review. |
| D steps | `d6edbe17` slab-entry eviction and sidecar reclaim, `b12dbd35` watermarks and the two ladder steps, `1479194c` idle trickle, `649d4a96` ladder tests, `3d8a98a2`, `6b09f839` | `evict/cache.rs`, `marks.rs`, `steps.rs`, `trickle.rs`. |
| study | `64210fd2` segment replay simulator, `004c7980` msr scripts and results, `445cf73a` study equivalence golden | `bench/phase2/evict/**`, `tests/evict_study_equiv.rs`. |
| D check fixes | `d53c489e` the sidecar of a segment in the door is kept by the cache pass (test), `a7233a5c` the sidecar reclaim keeps the bytes it released when it fails (**a `src/` change**, its own commit), `4af3d056` fmt | Fable run D check. |
| E | `8dc34182` integrity tests (E2), `2ae7cf4c` stack test (E1) | `tests/evict_integrity.rs`, `tests/evict_stack.rs`. |
| R | the commit of this file | |

**Shape in one paragraph.** `Evictor::open` builds both passes, installs the event feed in the tier and starts one trickle thread. `EvictCache` frees clean slab entries (policy victim, remove, then plain and forced file reclaim, then sidecars of evicted segments that no retained commit names). `EvictSynced` frees whole local segments: for each victim the pins are read (every local commit above the tip, every root), one HEAD with the local size is sent, the pins are read again after the last HEAD of the batch, and the door then writes the sidecar, the inventory record, and unlinks, in that order. Nothing is evicted unless the tier has a backend, the role is `Cache`, the guard passes, the lease is `Live` with time left, and the bucket is trusted. The ladder runs the steps in the plan's order (clean cache, cold synced, compact, throttle); the trickle brings an idle volume from 95 % to 90 % of `limit - soft`.

## Gate (design section 12)

| gate item | result | where |
|---|---|---|
| the tests of section 1 | all present and green (counts in "CI") | table below |
| scan test, hot hit ratio at least 0.8 | **green: the hot hit ratio after a 5 x scan is **1.000** (limit 0.8)** | `s3fifo_scan_resistance` (hot set 20 % of capacity, then a scan of 5 x capacity) |
| ladder order test | green: evict cache, then evict synced, then compact; a clean cache that covers the write stops after the first rung | `ladder_order_evict_before_compact` |
| crash test at 100 % of the hits of the three `evict.*` points | green: 10 points (the three `evict.*` plus the seven inner sidecar, inventory and store points), 28 kills a cell, the exact state of every kill from a model, no temp file left, the restart reconcile run on what the kill left. The crashpoints step of `lunix-cache` runs it. | `evict_door_crash`: `a_kill_at_any_evict_point_leaves_a_volume_that_is_right`, `the_evict_points_are_registered_once` |
| the study with the rule applied as stated | done, part (a); outcome in "The trace study" | `bench/phase2/evict/RESULTS.md` |
| 20 repeats of every `evict_*` target | green: 19 of 19 targets, 20 of 20 each | CI section |

Plan test names to tests (`crates/lunix-cache/tests/`):

| plan name | test |
|---|---|
| `s3fifo_capacity_and_ghost_bounds`, `s3fifo_frequency_cap`, `s3fifo_scan_resistance`, `prefetch_small_only`, `policy_deterministic` | same names (`evict_policy`); also `policy_requeue_keeps_state`, `policy_bytes_per_entry`, proptest `policy_model` |
| `never_evicts_unpublished` | same name (`evict_never`, proptest over three states: sealed; uploaded with its commit above the tip; published) and `unpublished_upload_then_restart_keeps_the_file` |
| `never_evicts_cut_pinned`, `local_only_never_evicts` | same names (`evict_never`); the `Role::Store` half is `evict_role_store_never` (`evict_ladder`) |
| `never_evicts_open_read` | `open_read_survives_eviction` (D6), with the reopen case |
| `sidecar_before_unlink_order` | `the_sidecar_and_the_record_are_durable_before_the_unlink`, `the_sidecar_directory_is_synced_before_the_inventory_before_the_unlink` (`evict_seam`, `evict_door_fixes`) and the kill test above |
| `evict_vs_delete_race`, `evict_vs_reset_race`, `evict_vs_read_race` | same names (`evict_seam`) |
| `evict_to_low_watermark`, `ladder_order_evict_before_compact` | same names (`evict_ladder`); also `evict_trickle_idle`, `evict_role_store_never` |
| `evicted_segment_footer_for_gc_without_get` | same name (`evict_segment`) |
| `stack_cache_smaller_than_data` | same name (`evict_stack`), E1 below |
| `evict_integrity_requests` | same name (`evict_integrity`), E2 below |

### E1: `stack_cache_smaller_than_data`

A 256 MiB volume, a 32 MiB cache, six cells (plain, integrity, encrypted, each at 16 and 64 KiB chunks), one test.

- **Real:** the engine (writes, cuts, destage, the cold read-modify-write of a cut), the miss tier (flights, slab on a real disk, sidecars, inventory), the real codecs of each mode, the evictor with both passes, the evidence with its HEAD, the door and its durable order, the fault store behind the real `lunix_s3::AsyncBackend`.
- **Approximated, said exactly:**
  1. The engine bench has no directory volume, so the engine's store is the testkit store. `SealedLocal` (in the test file) presents each segment as the sealed object the bucket holds: its size, and its raw trailer and envelope for `segment_tail`. The door runs unchanged over it.
  2. The tier's ledger is its own 32 MiB `MemSpace`. The harness charges it the size of every sealed segment, as a real gate would be charged by the engine (the engine has a gate of its own).
  3. Upload and publication are the harness: after each cut the sealed objects are put in the bucket and the authority tip (a fake `AuthorityState`, D16) moves to the new commit. The real publisher is not in this test (carry C-S5).
  4. The cache files are on a real disk: the in-memory disk of the other tests keeps every file it ever made.
- **Phases:** write the volume a cut at a time with a trickle tick after each publish; scan the whole volume; 6000 skewed reads (a hot fifth takes 80 %); partial overwrites of data that only the bucket holds (the cut reads its base remotely); a segment pass that asks for everything while the new segment is unpublished (it must stay, and the evidence counts a pin); publish; a last full scan. Every read is compared with the oracle (the bytes written).
- **Asserted:** the ledger never exceeds 32 MiB at the checks; local segments fit the cache; the scans read from the bucket; slab entries and whole segments were evicted (counters); no failed pass; the evict invariant (a segment that is not local has a record and the bucket holds it at the recorded size) over every segment created, and that the number of absent segments equals the evicted counter.
- **Figures (one run, release of the test profile `opt-level 1`):** at 16 KiB 33 segments, 31 evicted, about 34 200 slab entries evicted, 7 100 to 7 500 slab hits, about 36 000 GETs, 22 to 24 s a cell. At 64 KiB 17 segments, all 17 evicted, about 6 650 slab entries evicted, 94 000 to 104 000 slab hits, 27 000 to 34 500 GETs, about 31 s a cell. The whole test 164 s. The test re-runs itself in a child process with one malloc arena: with the default arenas the process grew to 30 GiB over the whole six-cell test (the kernel killed it; the 7.2 GiB of the S6 note is one cell), with one arena the peak is 2.3 GiB (`536754ee`), and with one arena plus a fixed mmap threshold 1.5 GiB (fix round, S6 below).
- **Mutation:** the pin check skipping every commit (`pin_set` treating all commits as published) turns the test red at "an unpublished segment was evicted".

### E2: `evict_integrity_requests`

All six cells, each with a segment batch of 1 and of 3. Five uploaded segments, the first named by a commit above the tip. After the seeding PUTs:

- The segment pass sends **only HEADs, exactly one per victim**, none for the named segment, and none a second time.
- The slab pass sends nothing. A second segment pass sends nothing (the named one is pinned before any request).
- Nothing is read ahead (`prefetch_issued` is 0). No GET follows an eviction and no object is read back after a write.
- A demand read of an evicted segment is one ranged GET (the sidecar gives the footer), no mutation.
- Same code in all three modes (rule 7).
- **Mutation:** `prove` sending its HEAD twice turns it red (two HEADs per victim).

## Policy memory

Measured by `policy_bytes_per_entry` (500 000 and 300 000 resident entries, the ghost included): **71.3 B per resident entry at 500 000 entries (4.46 MiB per GiB of tracked data at 16 KiB entries), worst 104.9 B at 300 000 entries (6.55 MiB per GiB)**. The ceiling in the test is 116 B. Layout change in `93be580a` ("compact S3-FIFO layout") brought it down from the first version. The design note guessed about 100 B (Q10); the worst case is within it.

## The trace study (ADR-14 revisit)

**Scope: the segment policy only.** The study replays whole segments. The slab-entry policy (entry granularity, the prefetch origin of D13) has no trace evidence; it uses the same S3-FIFO code and the plan's constants, and part (b) (M17) is the first place it can be measured.

Part (a): the 36 MSR Cambridge files, replayed at segment granularity (16 MiB segments, re-segmented by write order) at 16 and 64 KiB chunks, 1, 5 and 10 % of the working set. Full tables, the scan tests and the reproduction are in `bench/phase2/evict/RESULTS.md`. The rule was fixed before the run (design section 11) and applied as written.

| | 16 KiB chunks | 64 KiB chunks |
|---|---|---|
| a candidate wins 2 of 3 sizes (median at most 0.95 x S3-FIFO) | no (SIEVE wins 1 % only: 0.873) | yes: SIEVE wins 1 % (0.836) and 5 % (0.937) |
| S3-FIFO loses to LRU on 25 % or more of volumes at 1 % | fails: 24 of 30 | fails: 24 of 31 |
| S3-FIFO fails the scan test (more than 0.02 worse than LRU) | fails: 1 of 60 (mds_0, 0.5 %, +0.021) | fails: 1 of 60 (usr_0, 0.5 %, +0.031) |
| outcome of the rule | **keep S3-FIFO** | **toward SIEVE** |

Most of the "loses to LRU" count is a few thousandths (worse by more than 0.005 absolute on 9 of 30 volumes at 1 % and on none at 5 or 10 %). Absolute miss ratios are small (medians 0.8 to 4 %). S3-FIFO with promotion above 0 beats the spike's above-1 at 1 % and 5 %, so the plan's constant stays (D4). Alibaba and Tencent were never obtained.

**Maintainer ruling, 2026-12-09:** S3-FIFO stays the working default. On MSR the rule fires toward SIEVE at 64 KiB and keeps S3-FIFO at 16 KiB. The final decision comes after part (b), Lunix's own traces from M17 (X4 and pgbench). The gate-outcome block for ADR-14 is the last section of `RESULTS.md`; the lead and the maintainer record it. The simulator's S3-FIFO is tied to the crate's policy by a golden decision list (`study_s3fifo_matches_policy`).

## Review rounds

### Fable design review (33): 4 MUST, 11 SHOULD, 10 NIT, all MUST and SHOULD taken

| item | where it landed |
|---|---|
| M1 the evidence could evict an unpublished segment | D5 (signed off): pins from every local commit above the tip and every root, one HEAD, pins again after it. `evict/evidence.rs`; tests `evict_evidence`, `never_evicts_unpublished` (three states), `unpublished_upload_then_restart_keeps_the_file` |
| M2 forced sidecars never reclaimed | `CacheEvictor::drop_sidecars`; `sidecars_do_not_outgrow_the_cache` |
| M3 the segment policy never learns of new segments | per-pass diff against the listing; `write_only_volume_evicts` |
| M4 a silent bucket stalls the ladder | try-lock on the pass mutex, HEAD cap, unproven-until memo, the trickle works in slices; `head_errors_do_not_stall_the_ladder`, `a_ladder_step_never_waits_for_a_trickle_pass` |
| S1 no Named shortcut | one HEAD for every victim (E2) |
| S2 `Live` only plus a clock check | D18; `fencing_never_evicts`, `the_unlink_needs_a_live_lease_with_time_left` |
| S3 persist rule and `reset_gen` | D20; `evict_vs_reset_race` |
| S4 an existing sidecar is compared with the local bytes | `a_sidecar_of_other_bytes_keeps_the_segment` |
| S5 the urgent pass frees `want` plus a batch, one batch call | D19, `mark_evicted_many`; `the_urgent_step_frees_want_plus_one_batch_not_down_to_low` |
| S6 forced reclaim trigger and bound | `Slab::maintain_step_forced`; `evict_slab`, `evict_slab_seam` |
| S7 `Compact` picks evicted sources | carry L2 |
| S8 M16 arming precondition | carry L4 |
| S9 split B4, Fable on B2, B4b and run C | done |
| S10 the trickle loops while it frees | `evict_to_low_watermark` |
| S11 invariant wording and missing tests | `tests/evict_common` checker; tests added |
| N1 to N4, N8, N9 | taken where cheap (see the commits); N3: one maintain step per batch |
| N5, N6, N7 | carry (M13, M14, M18 notes below) |

### Fable door review (34), first part (B2 and B4b): 0 MUST, 8 SHOULD, 10 NIT

S1 (the gate across the unlink: now held for reading, counter `evict_waited_ms`), S2 (a per-segment `Skip::Io`, not a batch failure), S3 (the equal sidecar is synced: `Sidecars::sync_dir`), S4 (ledger after a failed unlink), S5 (the ticket carries the proof; `evict_segment` is test-only), S6 (the record is checked at the unlink), S7 (the kill test at ten points with a model), S8 (failure tests): all closed in `792f5a4f` and `dd632aec`. The nits N1 to N10 were taken except those listed in the carry list.

### Fable run C review: 0 MUST, 5 SHOULD, 10 NIT

| item | where it landed |
|---|---|
| C-S1 pin set built twice per victim | `588dd22b`: once per pass and once per batch after the last HEAD; `the_pin_set_is_read_once_per_pass_and_once_per_batch` |
| C-S2 a later commit can name a published segment again | carry C-S2 |
| C-S3 no test with a batch above one | tests with `batch: 3` (`evict_segment`); E2 also runs both batch sizes |
| C-S4 the kill test undid records by hand | `6d2d1bbe`: it runs `restart::reconcile` |
| C-S5 the real publisher is never run against eviction | carry C-S5 (with L4) |
| C-N1 two listings at open | `6ae6a83f`: one listing; `open_builds_the_policy_and_the_tracked_set_from_one_listing` |
| C-N2 no tip pins every local commit | kept (stricter than the design), listed as a deviation |
| C-N4 the HEAD cap counted other passes | the pass counts its own HEADs |
| C-N8 role guard | `588dd22b`; `the_pass_refuses_under_role_store_and_an_unknown_role` |
| C-N3, C-N5, C-N6, C-N7, C-N9, C-N10 | taken where small; the rest are in the NIT line of the carry list |

### Fable run D check: MERGE, 0 MUST, 1 SHOULD, 5 NIT

| item | where it landed |
|---|---|
| D-S1 the "no sidecar of a local segment is dropped" test was empty | `d53c489e`: a proven ticket is prepared and not committed (file, record, sidecar all present); the cache pass keeps the sidecar; after the commit a second pass drops it. Mutation: removing `local.contains(&id)` at `evict/cache.rs` turns `sidecars_do_not_outgrow_the_cache` red. |
| D-N2 an error from `keep` or a removal lost the released count | **`a7233a5c`, a `src/` change, its own commit.** The pass returns what it released and counts `sidecar_failures`; the error is returned only when nothing was released. Test `a_failing_keep_does_not_lose_the_released_bytes`; mutation (always return the error) turns it red. |
| D-N1 `local_commit_segments` reads every retained commit on each pass that reaches the sidecar step | carry (bounded by the retained chain) |
| D-N3 the dropped bytes are a delta of `stats().bytes` | carry (`Sidecars::remove` should return the bytes) |
| D-N4 sidecars of `Remote` records are never reclaimed | **carry** |
| D-N5 a commit written after `named` was read can lose a sidecar | carry, with C-S2 (cost: one GET at open) |

### Opus review (35), fix round: 1 MUST, 6 SHOULD, 10 NIT

| item | where it landed | mutation that turns a test red |
|---|---|---|
| M1 the trickle gave way to paced writes | `trickle.rs`: it gives way only to `throttle.space_waiters`; `the_trickle_works_under_paced_writes` (real gate, band on, a paced write); `the_trickle_gives_way_to_a_parked_write` asserts a space waiter | `snap.waiters` back: red |
| S1 gate and evictor held each other | the steps hold a `Weak<Evictor>`, `Evictor::drop` ends the trickle; `the_gate_and_the_evictor_do_not_keep_each_other_alive` (real gate, `register`, drop, no `shutdown`) | a strong reference kept in `register`: red |
| S2 a deleted segment's slab keys stayed in the policy | `S3Fifo::remove_where`, `CacheEvictor::removed_segment` (one scan under the policy lock, at the pace of deletes), the feed forwards it; `a_deleted_segment_leaves_the_cache_policy` | the forward removed: red |
| S3 the forced copy could copy a whole file | rule below; `the_forced_copy_stays_proportional_to_the_batch_with_realistic_files` (64 MiB files, 1 MiB batch, ten slices: bytes copied at most the bytes freed; it was about 60 times) | copy bound removed: red |
| S4 the passes were reachable around the guard | `Evictor::cache()` and `segments()` removed; counters and tracked sizes only (`cache_tracked`, `segments_tracked`, `evidence_stats`). The standalone pass types stay public for their own tests; the daemon builds only an `Evictor`. Type-level, no mutation. | none (no grep rule: `tools/check-seams.sh` is outside the `[evict]` block) |
| S5 the slab policy was built before the feed | the evictor installs the feed first and `adopt_slab` fills gaps only; `adopting_the_slab_keeps_what_the_events_already_announced` | adoption that rebuilds the policy: red. The order in `Evictor::open` itself has no test (the window is not reachable without a hook). |
| S6 the memory finding and the report | below | n/a |
| N1 N2 N4 N5 N6 N7 N8 N9 N10 | N1 a poisoned lock still serves a hit; N2 the idle test wakes the thread after `shutdown`; N4 the cache bytes of a slice stay counted when the segment pass fails; N5 comment; N6 the thread starts before the feed; N7 comment on `Normal`; N8 a Store volume's tick is not a refusal; N9 doc; N10 wording | none |
| R-S1 (re-check) | `Drop for Evictor` only signals the trickle (no join); only `shutdown` joins; `dropping_the_evictor_never_waits_for_the_trickle` | see the report of the round |
| N3 | not taken: a lowered `RING_RENUMBER_AT` and an order model for `S3Fifo` (a test-only change to run A's file) | |

**The S3 rule.** `Slab::maintain_step_forced(need, max_copy)` copies only a file whose live part is at most `max_copy`, choosing among those the lowest live share (the most freed per byte copied). `CacheEvictor` passes two batches (`FORCED_COPY_MULTIPLE = 2`), makes at most `need / batch + 1` forced steps per pass, and, when no file qualifies, takes more victims (at most one file's worth beyond `need`) until the plain 25 % rule frees a file, which copies at most a quarter of it. So a pass copies at most about two batches per batch it frees, plus the quarter of a file the plain rule always allowed. M16 passes a batch of at least a few MiB.

**S6, the memory growth of the stack test.** Measured on the first cell (Plain, 16 KiB, 256 MiB volume), peak RSS of the test process: **7.2 GiB with the default malloc settings, 2.3 GiB with one arena, 1.5 GiB with a fixed mmap threshold of 256 KiB** (one arena plus the threshold: 1.49 GiB). The harness itself holds about 1 GiB (the oracle, the engine's store and the bucket each hold the volume). So the growth is glibc keeping freed 16 MiB containers in arenas (the dynamic mmap threshold rises, and buffers freed on other threads are not returned). The evictor's own allocations are small (policy tables, HEAD requests, tails); I did not find growth that eviction itself causes, and I could not turn eviction off in the stack to prove it. The daemon allocates and frees the same container sizes on many threads, so it may show the same pattern: **carry for M16 and M18** (below), not fixed here. The test child now sets both the arena count and the threshold, and prints its peak with `LUNIX_EVICT_STACK_RSS=1`.

## Deviations (D1 to D20 as built)

- **D1** `Policy` has `requeue`, `clear`, `len`, `bytes` besides insert, touch, evict, remove, and is generic over the key.
- **D2** The ghost is bounded in bytes (9/10 of tracked bytes), not in entries.
- **D3** The 10 % small share is measured against tracked bytes.
- **D4** Promotion stays at frequency above 0 (the plan); the study measured above 1 too, and the plan's value is better at 1 % and 5 %.
- **D5** Rules 1 and 2 of the plan are replaced by the pin rule plus one HEAD plus the second pin read. **Signed off by the maintainer 2026-12-09.** Stricter in one way: with no confirmed tip every local commit pins (C-N2).
- **D6** No reader pin: an open reader survives an unlink. The test is `open_read_survives_eviction`.
- **D7** 90 % and 95 % apply to `limit - soft`.
- **D8** `lunix-space/src/policy.rs` is not touched; the callbacks are in `lunix-cache`.
- **D9** `EvictGuard` replaces `&EpochConfirmed`; M16 implements it.
- **D10** M12 edits M10 files through additive seams, granted in `ownership.toml`.
- **D11** The sidecar before the unlink is written with a forced charge.
- **D12** The study is MSR only; part (b) waits for M17.
- **D13** The prefetch origin is given at insert; the tag is not cleared on a demand hit.
- **D14** `Freed` is released bytes; a forced slab reclaim step exists.
- **D15** `TieredSegments::size()` is local only; `remote_size()` is the hint.
- **D16** The stack test uses a fake authority and a harness uploader (details in E1).
- **D17** The trickle interval is a named config value (M16 passes 1 s).
- **D18** The guard passes only in `Live` (stricter than `evict_or_compact_ok`), with a clock check before the unlink.
- **D19** The urgent step frees `want` plus a batch; the trickle goes down to LOW.
- **D20** As built, the sidecar and the record are written under the persist gate **held for reading** (door review S1), with the token and `reset_gen` checked; the plan's order is unchanged.

## Carry list

| item | for | what |
|---|---|---|
| L2 | lead, before M16 arms eviction | `lunix-gc`: the urgent compact pass must exclude candidates that are not in `list_local()` (`compact::candidates` takes sources from `list()`, evicted segments included). Needs its own test. |
| L3 | lead, before M16 | the FZ2 `tier` key (`VolumeJson.tier`). Until it exists an unknown role is `Store` after every restart; M16 may not default to `Cache`. |
| L4 and C-S5 | M16 arming precondition | before `Evictor::set_role(Cache)`, every `SegmentStore` and `SegmentFooters` user (engine reads, the cut's base read, GC, compaction, index `catch_up`, fsck) holds the `TieredSegments`, not the raw `LocalVolume` (`lunixd/src/stack/mod.rs` wires the raw store today). One daemon test with the real publisher: an eviction pass between the upload and the publish, a restart, `dispatch` goes on. |
| C-S2 | lead, before M16 | a compaction output whose re-hints are deferred is named by every cut until its moves apply; after its first publish nothing pins it. Either pin the outputs the coordinator still owes a name (the `Busy` seam), or add a `lunix-sync` test that a commit naming an object of the base FULL is published with no local file. The safety today is the publisher's `present` set. Includes D-N5. |
| M14 | M14 | a remote DELETE goes through `TieredSegments::delete` (the generation bump) before the object goes, so an eviction in flight sees a stale token and `mark_evicted_many` cannot name a deleted object again. Packs have no delete in the tier (p2-miss carry 10). |
| readahead carry 1 | small lead fix after M12 merges | the demand twin on a prefetch flight (about 6 % extra GETs in the cold sequential cell). Same files as the miss path, no overlap with M12. With p2-miss carry 17. |
| Q14 seam | done | `LocalVolume::segment_tail` exists. The fallback through `locate` stays in `read_tail` for a store without it; it can go once every store defines the seam. |
| `remote.sh fmt` | lead | it does not pull `tests/evict_*.rs` (the milestone globs only cover `*.rs` under directories named in the block). Use `remote.sh pull` for them. |
| slab note | M16, M18 | the newest slab file is never rewritten, so the forced reclaim cannot give its dead bytes back until another file is opened. |
| sidecar reclaim | M16 | D-N1, D-N3 and D-N4 above: remote-state sidecars are never reclaimed. They stop growing (they are `try_charge`d) but hold cache room until a delete or a reset. |
| N5 | M13 | commits that reconcile moves aside no longer pin their segments; if kept for salvage, their segments must not be evicted. |
| N7 | M18 | a partial-chunk write into an evicted chunk needs a GET inside the cut, so a bucket outage can stall cuts. M18 measures it. |
| study (b) | after M17 | rerun the rule on the X4 and pgbench traces (`segsim --fmt lunix`). The final decision between S3-FIFO and SIEVE is taken then. |
| memory (Opus S6) | M16, M18 | measure `lunixd` RSS under the stack pattern (writes, scans, skewed reads, overwrites of evicted data) with the default allocator. If it grows like the test (7.2 GiB against 1.5 GiB for a 256 MiB volume), reuse container buffers, or set `M_MMAP_THRESHOLD` (or the arena count) in the daemon. A release-mode check of `VmHWM` on the test host belongs with it. |
| shutdown (Opus S1) | M16 | the steps no longer keep the evictor alive, but `LunixSpace::shutdown` is still what stops the gate's threads: call it before dropping the gate, and `Evictor::shutdown` (or drop the evictor) before the tier. |
| open order (Opus S5) | M16 | `Evictor::open` installs the feed and then adopts the slab, so it may be called while the tier serves reads. A test hook between the two would pin the order; none exists. |
| standalone passes (Opus S4) | M16 | `CacheEvictor` and `SegmentEvictor` stay public with public `evict` for their own tests. The daemon must build only an `Evictor`; add a grep rule to `tools/check-seams.sh` (outside the `[evict]` block) that no `src/` file outside `evict/` names them. |
| batch size (Opus S3) | M16 | `CacheConfig.batch_bytes` a few MiB at least, so a pass's forced copy and the plain rewrite stay small against the 64 MiB slab file. |
| N3 (Opus) | any | an order model proptest for `S3Fifo` and a lowerable `RING_RENUMBER_AT` (the 2^31 renumbering is never reached by a test). |
| R-N1 (Opus) | M16 | `S3Fifo::remove_where` scans the whole arena under the policy lock on every segment delete (milliseconds with millions of entries, while read threads wait in `inserted`). Keep a per-segment key count and skip the scan when it is zero, if deletes are frequent. |
| R-N2 (Opus) | none | `adopt_slab` can re-add a key that a `removed` event dropped between its listing and its lock; a later pass pops it as `victim_gone`. Commented, harmless, once per open. |
| remaining NITs | any | C-N3 (a root whose commit cannot be read fails every pass, counted only in `failed_passes`), C-N9 (a 200 with another size has no counter of its own), C-N5 (a sidecar whose directory sync failed is not in `sizes`), C-N6 (`prove` and `remote_has` are public; grep rule: only `evict/evidence.rs` calls `prove`), C-N10. |

## CI

`tools/ci.sh` split into its steps, each run on its own on the host (the single script is too long and grows `target/` past the budget). Disk budget 40 GiB; a detached size guard removed `target/` above 30 GiB (it fired once, early in the session, and no step is known to have failed on it) and was stopped at the end.

**Round 1, on tip `76338feb`** (code of the milestone; the later commits change one test file and this document): every step green except as listed.

- Tool tests, `cargo fmt --check` (first run red: the older `evict_*` test files were not formatted, fixed in `76338feb`), clippy for the workspace and every `-D warnings` step: green.
- `cargo test -p <crate>`, tests passed (ignored in brackets): cache 383, cli 100, crypto 101, destage 64 (4), engine 380, format 167, fsck 120, gc 252 (3), iface 135 (1), index 52 (1), journal 121, map 48 (1), model 11 (23), overlay 30 (1), s3 73 (8), s3fault 55, space 162 (1), store 116, sync 346 (1), testkit 222, ublk 76 (7), lunixd 72 (1). The counts include doc tests.
- Feature steps: iface with crashpoints 139, store 118, journal 11, destage 66, engine 380, engine `commit_space` 6, cache with crashpoints 391, ublk 76, index 10; clippy of each, of gc and of crypto; the `allow_floor_reset` and `size` greps, `tools/check-seams.sh` and the feature-edge check: ok. `lunixd`: startup 2, the stack tests in release 87 (2 ignored), ring recover 2, pgrace 1. `check-ownership` with `LUNIX_M=evict`: ok.
- **Reds, said exactly.** The first attempt at three steps failed (`lunix-cache` twice, `lunix-engine` once, cache with crashpoints once) and a rerun passed. I did not keep the failed output. The cause I found afterwards: the stack test (E1) took 30 GiB of memory with the default malloc arenas and was killed by the kernel (`signal 9`), more often than not when the host was busy. The fix is `536754ee` (below). The engine failure is not explained by this and was not seen again: engine steps passed on the rerun and in the crashpoints step (380 both times).

**Round 2, on tip `536754ee`** (`lunix-cache` only): `cargo fmt --check`, clippy of the workspace, `lunix-cache` tests **384**, clippy with crashpoints, `lunix-cache` with crashpoints **392**, `check-seams`: all green at the first attempt. The other crates' steps were not rerun (the commit changes one test file of `lunix-cache`). `check-ownership` was run again on the final tip with this report: ok.

**Repeats.** All 19 `evict_*` test targets, each 20 times in a row with the `crashpoints` feature on, on tip `536754ee`'s test files: **20 of 20 green for every target.** `evict_door_crash`, `evict_door_fixes` and `evict_events` were run on `76338feb`; no file of theirs changed after it (the later commit changes `evict_stack.rs` only). `evict_stack` takes 3 minutes a run, so it ran as four series of five on `536754ee`: 20 of 20. The whole `lunix-cache` suite ran 3 times in a row on the tip: 3 of 3. Before `536754ee` the stack test was killed by the kernel (memory) in 3 of its first 4 repeat runs; that is the fault the commit fixes.


## Review rule checked

`crates/lunix-cache/src/evict/` never calls `TieredSegments::delete` or `reset`, `Slab::reset`, `reserve` or `try_charge` (the grep of the design note, section 17). Scratch and the incremental cache on the host were removed at the end.
