# Report: p2 M10 `miss` (tiered reads, the slab, coalescing, hedging)

## Header

- Milestone M10 `miss`, branch `p2/miss` on `main` 3cf7d6a5 (M0-M9 merged), runs A0, A, B, C and D (the commits are listed under "Commits"), and this report. Design:
  `m10-miss-design.md` of the lead's directory (its second section 10, "Stage 2 amendments", is Fable 29's review and the lead's rulings and wins over sections 1-9; 10.4 wins
  over everything). Fable 29 reviewed the design before code (go with MUSTs: 3 MUST, 16 SHOULD, 12 NIT, all taken or placed in the lists below).
- Date 2026-12-09. rustc 1.98, builds `-j 4` on the shared test host through `tools/remote.sh`, no root. Nothing was compiled on a workstation. No host detail is recorded anywhere in
  this branch.
- Backends the tests ran against: the fault store (`FaultyStore` over `InMemory`) through the real `lunix_s3::AsyncBackend` (hedging, retries, AIMD); the real engine (its own bench,
  `lunix-engine/tests/common`, extended additively) with the real extent and metadata codecs of the three volume modes; the real `lunix-map` (R2), the real `lunix-destage`
  pipeline (dedup confirmation) and the real `lunix-gc` mark (footers); the real `lunix-space` gate for the `try_charge` tests. No MinIO cell (the tier has no network of its own).
- No change to the bucket layout, `lunix-format` or `volume.json`: no FREEZE item. The cache files are local-only (FZ4); their layouts are below.

## What is built

| run | commits | what |
|---|---|---|
| A0 | `deps:` and `miss: manifest` pairs (blake3, crc32c, lunix-engine, lunix-map, lunix-store, lunix-space), `ownership: miss additions`, `iface: cache read seams`, `space: try_charge`, `engine: use cache seams`, `ci: lunix-cache crashpoints step` | the seams the tier needs in the traits and every implementation and wrapper (`read_extent_cached`, `list_local`, `reject_extent`, `reject_node`, `try_charge`), the engine call sites, the `ci.sh` grep rule over every non-test impl, the crashpoint step |
| A | `slab: entry codec and append`, `index, checkpoint and recovery scan`, `read, remove, counters, space`, `sparse-file rewrite`, `miss: slab tests` | `src/slab/`: entries, files, the index, the checkpoint, the recovery scan, tombstones, the rewrite of sparse files |
| B | `inventory: file codec and Inventory`, `tier: miss planner`, `tier: pre-insert checks and footer opening`, `inventory: footer sidecars`, `miss: inventory, planner and verify tests`, `tools: lunix-cache kernel-claim test` | `src/inventory/` (inventory, sidecars), `tier/plan.rs`, `tier/verify.rs`, `tier/footer.rs` |
| C | `tier: async fetch core`, `single flight and collector`, `TieredSegments read path`, `footers, list, size, delete and whole segment`, `TieredPacks`, `miss: tier tests part 1`, `backendadd: refuse a backend on lean keyed volumes` | the fetch core, single flight, the read path, footers, `reset`, packs, S15 |
| D | `tier: authority-aware reads and status`, `tier: a refused extent is not inserted behind its reader`, `miss: engine bench`, `deps: add lunix-destage / lunix-gc` pairs, `miss: R1 and read-path tests`, `miss: footer, inventory and gate tests`, a flaky-test fix, this report | what this report describes in detail |

## The four local files

All under `<volume dir>/cache/`, all local-only, all hints: nothing in them is trusted without being checked again, and a file that does not decode is treated as missing. Little
endian everywhere.

**Slab file `cache/slab-<n:08x>`** (64 MiB by default; file numbers only grow within a run, and restart from 1 after a completed `reset()` followed by a restart, which is harmless because nothing stale survives and `get` checks the whole key). `"LXSLAB01" | n u32 | 4 zero bytes` (16 bytes), then entries back to back. An entry:

```text
0   "LXSE"
4   kind u8      0 data, 1 node; bit 0x80 set = dead (a tombstone, written by remove, reject_extent, a bad read and remove_segment)
5   ver  u8      1
6   rsvd u16     0
8   seg  u64
16  off  u32
20  clen u32     data: the hint's clen; node: the whole extent length
24  len  u32     payload length: OVH + clen (data) or clen (node)
28  pcrc u32     crc32c of the payload
32  hcrc u32     crc32c of bytes 0..32
36  payload      the sealed extent exactly as the bucket returned it (never plaintext)
```

**Checkpoint `cache/slab.idx`**: `"LXSI" | ver u8 = 1 | 3 zero bytes | n_files u32 | n_entries u64`, per file `n u32, valid_len u64` (records below `valid_len` are trusted), then `n_entries`
records `kind u8, seg u64, off u32, clen u32, file u32, foff u64` (29 bytes) ascending by key, then `crc u32` of everything before. A checkpoint that does not decode exactly is no
checkpoint: the open scans the file headers only (never payloads). Written by temp file, `fdatasync`, rename, directory `fsync`.

**Inventory `cache/inventory`**: `"LXIV" | ver u8 = 1 | listed u8 | rsvd u16 | n u32`, then `n` records `seg u64, size u64, state u8` (1 evicted, 2 remote; 17 bytes, ascending by `seg`),
then `crc u32`. Only segments that are **not** local (a local one is known from the disk). Every change is a whole-file rewrite (temp, `fdatasync`, rename, directory `fsync`) and the
method returns after it, so `mark_evicted` returns before M12 unlinks and `forget` returns before M14 deletes remotely. A rebuild is one paged LIST; a LIST that fails or is cut short
persists nothing and leaves `listed` false (`list()` is then an error, never "local only").

**Footer sidecar `cache/foot/<16 hex>`** (the container's id; segments and packs share one counter, the kind is in the trailer): `"LXFS" | ver u8 = 1 | 3 zero bytes | trailer[64]
| env_len u32 | envelope | crc u32`. Authenticated again on every use (`MetaCodec::open` under the container's own bucket name); one that does not open is a missing sidecar, removed and
fetched again, never an error that stops a mark. Written only after the footer authenticated: by a footer fetch, and (fix round) by a whole-segment GET whose region matched the footer's `seg_hash`.

## The counters

`MissStats` (tier, `status().miss`): `local_hits`, `slab_hits`, `remote_reads`, `remote_gets`, `remote_whole_gets`, `remote_heads`, `remote_bytes`, `remote_errors`,
`remote_read_timeouts`, `remote_verify_failures`, `remote_verify_refetch`, `seg_hash_failures`, `named_object_missing`, `remote_gone_after_fence`, `flights_started`, `flights_joined`
(data extents only since the fix round), `node_flights_started`, `node_flights_joined` (map nodes; fix round),
`demand_races`, `inserts_skipped_gc`, **`inserts_skipped_rejected`** (new in run D), **`inserts_skipped_twin`** (fix round: the losing twin of a raced flight), `inserts_skipped_stale`, `sizes_corrected`, `footer_sidecar_hits`, `footer_gets`, `footer_local`,
`flight_tasks_panicked`. The engine's own: `cold_rmw` (it also counts local base reads, N2), `extent_auth_failures`, `dedup_hits`.

`SlabStats`: `entries`, `live_bytes`, `file_bytes`, `files`, `inserts`, `inserts_rejected`, `insert_failures`, `checkpoints`, `checkpoint_failures`, `bad_checkpoints`, `bad_files`,
`truncations`, `dropped_records`, `tombstones_seen`, `files_removed_at_open`, `header_reads`, `payload_reads`, `hits`, `misses`, `bad_entries`, `read_errors`, `removed`,
`tombstones_written`, `tombstone_failures`, `insert_skipped_space`, `rewrites`, `rewrite_kept`, `rewrite_dropped`, `files_deleted`.
`InventoryStats`: `entries`, `listed`, `writes`, `write_failures`, `bad_at_open`. `SidecarStats`: `files`, `bytes`, `skipped_space`, `puts`, `put_failures`, `hits`, `missing`, `bad`,
`read_errors`, `removed`, `temps_removed`. `MissStatus` also carries `remote_trusted` (false once a read found the bucket past the fence grace; sticky until `reset()`; the status reads
the fence itself, so an idle fenced tier reports it too).

## Plan items to tests

Where an extent is involved the test runs the six cells (`cells()`: plain, integrity, encrypted x 16 KiB, 64 KiB chunks) with the real codecs.

| plan item or gate | test (file in `crates/lunix-cache/tests/`) |
|---|---|
| `miss_roundtrip`, tiers in order local, slab, bucket | `miss_roundtrip`, `tier_order_local_then_slab_then_remote` (`miss_roundtrip`) |
| ranged GET of exactly `OVH + clen` | `range_is_ovh_plus_clen`, `an_extent_of_the_wrong_length_is_refused` (`miss_errors`); the planner's own `miss_plan` |
| `single_flight_64_racers_one_get` (200 rounds) | same name (`miss_flight`), and the variant with the insert skipped |
| merge gap / `merge_max` / whole segment | `merge_gap_boundary`, `merge_max_splits`, `whole_segment_over_half`, `whole_segment_seg_hash_checked` (`miss_merge`, `miss_plan`) |
| `hedge_on_demand_only` | same name (`miss_hedge`) |
| `r1_swapped_extent_refused`, `r1_relocated_extent_refused`, `r1_replayed_older_extent_refused` | same names (`miss_r1`): through the real engine, guest EIO, `extent_auth_failures` grows, the slab keeps nothing for the hint |
| `corrupt_flip_refused_never_served` (10 000 flips, 0 served) | same name (`miss_flips`): 10 500 flips over extents, nodes and footers in six cells; every flip in a wanted byte string is caught; a flip in the gap of a merged range changes nothing |
| `id_recompute_mismatch_refused` | same name (`miss_verify`) |
| `notfound_on_named_object_is_corrupt` | same name (`miss_errors`) |
| `read_timeout_gives_eio` | same name (`miss_errors`): error at 10 s of paused time, `raw_os_error()` is `None`, `remote_read_timeouts` 1 |
| `slab_crash_points`, torn entries | `a_kill_at_any_crash_point_leaves_a_slab_that_serves_only_what_is_right` (`miss_slab_crash`), `a_torn_last_entry_cut_at_every_byte_...`, `power_loss_at_every_io_call` (`miss_slab_restart`) |
| `slab_warm_restart` | same name (`miss_slab`); the gate `slab_warm_restart_16gib_under_5s` (`miss_gates`) |
| `slab_rewrite_when_sparse` | same name (`miss_slab`) |
| `footer_remote_authenticated` | same name (`miss_tier_state`, `miss_sidecar`) |
| `missing_sidecar_fetched_authenticated_persisted` | same name (`miss_footer`) |
| `unobtainable_footer_stops_the_mark` | same name (`miss_footer`): the real `lunix-gc` mark over evicted segments through the engine's collector hook |
| `index_run_hit_needs_authenticated_footer` | same name (`miss_footer`), and `footer_shows` (`miss_tier_state`) |
| `footer_sidecar_roundtrip`, `inventory_rebuild_from_list` | `miss_sidecar`, `miss_inventory`, `miss_tier_state` |
| `dedup_hit_on_remote_is_a_miss` | same name (`miss_dedup`): the production `destage_cut` over the tier; no GET in the log, stored as new; `a_hit_in_the_slab_confirms` is the other half |
| `queue_thread_never_blocks` | same name (`miss_engine`): the engine's queue-thread hook over a 30 ms bucket |
| `node_read_r2` | same name (`miss_node`): the real `RadixMap` over the tier, an authentic older node served in its place |
| cold 4 KiB read in <= 25 ms + 5 ms | `cold_4k_read_25ms_plus_5ms` (`miss_gates`) |
| phase 1 reads unchanged | `phase1_contract_with_no_backend` (the store contract suite of `lunix-iface`, 21 cases, over a tier with no backend) and `phase1_engine_roundtrip_with_tier` (`miss_phase1`) |
| cold RMW through this path | `cold_rmw_counted`, `cold_rmw_bucket_timeout_is_retry_later`, `cold_rmw_remote_auth_stops_commits` (`miss_engine`) |
| integrity: no extra reads, no writes | `integrity_no_extra_reads`, `miss_integrity_no_writes` (`miss_integrity`) |
| S9 (fence) | `fenced_footer_404_is_not_absent`, `an_extent_404_means_corrupt_before_the_grace_and_notfound_after_it`, `a_tier_built_while_fenced_counts_as_past_the_grace`, `fenced_slab_reads_continue`, `claiming_reads_continue`, `status_of_an_idle_fenced_tier_is_untrusted` (`miss_tier_state`) |
| S15 | `tier_new_refuses_lean_with_backend`, `lean_plain_with_backend_allowed` (`miss_roundtrip`); the preflight refusal tests in `lunix-sync` |
| crash points registered | `points_are_registered` (`miss_inventory_crash` and the slab crash tests) |

## Gates

`tools/ci.sh` was run **step by step** on the host (the single script grows `target/` past the 40 GiB budget; a size guard removed `target/` above 30 GiB and the step that then failed was
rerun). Every step is green on the code tip `419af5bd` (the report commit that follows changes only this file and its ownership line; `check-ownership` and `fmt --check` were run again on the final tip). Where a step failed once it
was because the size guard had removed `target/` under it (a missing binary or fingerprint file), and the rerun was green: `clippy` (a real failure, the one clippy complaint of
`miss_engine.rs`, `Fault` is `Copy`, fixed before the tip; the run on the tip is green), `test-lunix-model`, `test-lunixd` and `engine-cp-test`.

- Tool tests (`tools/tests/run.sh`): ok. `cargo fmt --all --check`: ok. `cargo clippy --workspace --all-targets -- -D warnings`: ok. `check-ownership` (git mode, `LUNIX_BRANCH=p2/miss`): `miss ok (100 changed paths)`, no line removed.
- `cargo test --workspace`, run per crate (`cargo test -p <crate> --no-fail-fast`, 22 crates): **2920 passed, 0 failed, 52 ignored**. `lunix-cache` alone **218 passed** on the tip (60 unit tests, the rest in its integration binaries). The `lunix-cache` count inside the 2920 is from the first pass over the crates, on the tip before the
  clippy fix of `miss_engine.rs`, and equals the count on the tip. Run D's integration tests: `miss_bench` 1, `miss_dedup` 2, `miss_engine` 4, `miss_flips` 1, `miss_footer` 3, `miss_gates` 2, `miss_integrity` 2, `miss_node` 1, `miss_phase1` 22
  (21 contract cases and the round trip), `miss_r1` 3, plus `miss_flight` +1 and `miss_tier_state` +2.
- Feature steps, all on the tip: iface with crashpoints 139 (1 ignored), store 118, journal 11, destage 66 (4 ignored), engine 380, engine `commit_space` with `testsupport` 6, **cache with crashpoints 223**, ublk 76 (7 ignored), index 10,
  `lunix-cache` plain (rerun on the tip) 218; clippy `-D warnings` for each of them, for `lunix-gc` and `lunixd` with `testsupport,crashpoints`, and the `lunix-crypto` library lint; the two greps (`allow_floor_reset`, the `size` and cache-seam rules of `ci.sh`) and the
  feature-edge check; `lunixd` startup 2; the `lunixd` stack steps in release 87 (2 ignored) + ring 2 + pgrace 1.
- **Flake count.** The D3/D4 tests (`miss_r1`, `miss_node`, `miss_flips`, `miss_engine`, `miss_dedup`, `miss_phase1`, `miss_integrity`, `miss_footer`, `miss_gates`, `miss_flight`, `miss_bench`) were run **20 times in a row on the tip: 20 of 20 green**. A first
  series of 20 on the previous tip failed in its 17th run in one run C test, `shutdown_wakes_every_waiter_at_once` (fixed, F-D2); the other runs of that series (16 of 16) were green.


| gate (plan) | result |
|---|---|
| `single_flight_64_racers_one_get`: exactly one request in 200 of 200 rounds | pass |
| merge boundaries exact | pass. The gap cases (900 KiB: 1 request; 1 MiB - 1: 1; 1 MiB: 2; 1.2 MiB: 2) are **planner** results (`miss_plan`, pure over the wants, no bucket); the bucket-level tests are `merge_gap_boundary` (`miss_merge`: a gap of ten extents is one GET, one of 1.1 MiB is two) and `merge_max_splits`; `merge_max` 8 MiB splits; the half-of-size boundary both sides |
| `corrupt_flip_refused_never_served` 0 of 10 000 served | pass: 10 500 cases, 0 served; the oracle is exact (see Deviations) |
| a cold 4 KiB read over a 25 ms fixed latency in <= 25 ms + 5 ms (virtual clock) | pass: **25 ms** of virtual time in all six cells, one request, no HEAD |
| warm restart of a 16 GiB slab <= 5 s (checkpoint path) | pass: 256 files of 64 MiB (16 GiB logical, sparse), **1 048 320 entries**, opened from the checkpoint in **about 0.25 s**; through the file seam 512 preads at open (one file header and one tail header per file), the largest 36 bytes: no payload is read |
| all phase 1 reads unchanged with a tier that has no backend | pass (see Deviations for what "the phase 1 stack read tests" became) |

## Mutation summary (runs A0 to D)

Runs A0 to C: the commit messages of those runs record gates and no mutation results; the design (section 8) names a mutation for every row and the tests were written against them.
**I did not re-run those mutations.** Run D's mutations were run on the committed tree (each: edit, run the named test, see it red, `git checkout` the file, tree clean):

| mutation | red test |
|---|---|
| grace applied to `footer()` (404 on a named segment past the grace is `NotFound`) | `fenced_footer_404_is_not_absent` |
| a tier built while Fenced counts as inside the grace | `a_tier_built_while_fenced_counts_as_past_the_grace`, `status_of_an_idle_fenced_tier_is_untrusted` |
| the status does not read the fence | `status_of_an_idle_fenced_tier_is_untrusted` |
| dedup confirmation falls back to a remote `read_extent` | `dedup_hit_on_remote_is_a_miss` |
| the cold RMW timeout built from errno 5 | `cold_rmw_bucket_timeout_is_retry_later` (the cut then stops committing) |
| `Auth` from `read_base` classed `Later` (does not stop commits) | `cold_rmw_remote_auth_stops_commits` |
| every non-listed error from `read_base` classed `Later` | `cold_rmw_remote_auth_stops_commits` |
| the base read routed through `read_extent_cached` | `cold_rmw_counted`, `cold_rmw_bucket_timeout_is_retry_later`, `cold_rmw_remote_auth_stops_commits` |
| the planned request reads 4096 bytes more than the extent | `integrity_no_extra_reads`, `miss_integrity_no_writes`, `range_is_ovh_plus_clen`, `adjacent_wants_are_one_get`; an expected set computed by `plan.rs` would stay green by construction, which is why it is literal |
| a flip in a wanted extent served (the pre-insert check skipped) | `corrupt_flip_refused_never_served` |
| R1 `id_prefix` check skipped in the engine | `r1_swapped_extent_refused`, `r1_relocated_extent_refused`, `r1_replayed_older_extent_refused` |
| `reject_extent` does nothing | the three R1 tests |
| `reject_node` does nothing | `node_read_r2` |
| `reject_key` does not mark the flight | `a_refusal_while_the_flight_runs_stops_its_insert` (deterministic), `node_read_r2` |
| the warm restart reads 4 KiB at open | `slab_warm_restart_16gib_under_5s` |
| the warm restart ignores the checkpoint (scan every open) | `slab_warm_restart_16gib_under_5s` |
| the engine reads inline on the queue thread | `queue_thread_never_blocks` |

## Deviations

- **The gate of the plan "phase 1 stack read tests re-run with a `TieredSegments` that has no backend"** became the store contract suite of `lunix-iface` over the tier plus an engine
  round trip (write, cut, read, restart, partial overwrite) over a tier with no backend, which also asserts that no `cache/` file and no bucket request exist (design section 8). The
  `lunixd` stack tests build the real store directly and do not take a tier; M16 wires the tier there and re-runs them.
- **The 16 GiB warm restart is built, not filled.** The test writes 256 sparse files of 64 MiB and a checkpoint naming 1 048 320 entries, and opens the slab: the property gated is the
  checkpoint path (no scan, no payload read), and filling 16 GiB through inserts would test the disk of the host.
- **The flip oracle (S14).** The plan says "0 bad bytes served". The test is exact: a flip anywhere in a single wanted extent, node or footer is an error and caches nothing; in a merged
  range only the first GET is flipped, and a flip inside a wanted extent is then **caught** (`remote_verify_refetch` +1, the extent fetched again) and the original is served, while a
  flip in the gap bytes is never looked at (no refetch). Both kinds are asserted to occur. The fault store's `Corrupt` with an offset beyond the response length never completes
  the call (the backend waits out its timeouts), which is why a persistent flip is not used on a refetch of a shorter range.
- **Plan item `response_longer_than_range_is_capped`** is `an_extent_of_the_wrong_length_is_refused` and `range_is_ovh_plus_clen` (the request is exactly the extent; a longer response
  is `Corrupt`).
- **Sidecar name** is `cache/foot/<16 hex>` (N3), not `cache/foot/<seg>` of the plan text (ids share one counter); a docs row, not a format item.
- **`remote_base_reads` was dropped** (N2): the tier cannot tell a base read from a guest read; the engine's `cold_rmw` is the counter.
- The plan's M10 text is otherwise as built; it is not edited here.

## Findings

- **F-D1. A refusal could run before the insert it should have stopped (fixed in run D, `tier: a refused extent is not inserted behind its reader`).** The flight hands verified bytes
  to its waiters and inserts them in the slab afterwards. The engine's R1 comparison and the map's R2 comparison run after the hand-over and call `reject_extent` / `reject_node`,
  which could run before the insert and find nothing to drop: the refused bytes then stayed in the slab until the next read of them was refused too (one extra EIO). The first
  engine-level R1 test found it (all three tests red). The reject calls now take the persist gate for writing, mark the flight of the key as refused and drop an entry already made; the
  insert checks the mark under the gate (`inserts_skipped_rejected`). `a_refusal_while_the_flight_runs_stops_its_insert` pins it deterministically.
- **F-D2. A flaky run C test.** `shutdown_wakes_every_waiter_at_once` counted the bucket's request log when one of four held requests had started; the others could be logged later
  (1 run of 20 failed). It now counts after the log has been still. The D3/D4 engine and tier tests then ran 20 times in a row, all green (see below).
- **F-D3. The engine asks the tier for the same extent more than once per guest read** (in one cell three guest reads produced 3 flights and 9 joins). **Cause (traced in the fix
  round, review 31 S6):** the engine's queue turns a read into one `ReadJob` per piece, and a piece is one 4 KiB block (`queue.rs`, `map_parts`, called once per overlay piece), not
  one per chunk. A 16 KiB chunk is four jobs; two read helper threads run them at once, and `ReadCtx::chunk` looks in the `ChunkCache` and on a miss reads and decodes the chunk. Jobs
  of one chunk that run together all miss the cache (it has no single flight), so each calls `read_extent`. Observed with a probe, for one guest read of one 16 KiB chunk: four
  `read_extent` calls from `ReadCtx::chunk` on the two helpers, which the tier answered as 1 flight started, 1 join and 2 slab hits. The counters then counted data and nodes
  together (the packs share the tier's flights); they are split now (`flights_*` data, `node_flights_*` nodes), and in this test only data is read, so the 9 joins were data. **The
  claim "never extra GETs" is qualified:** a repeat is a join or a slab hit only while the flight is in the map or its insert landed. After the key left the map, a repeat is a new
  GET when the insert was refused (the gate refuses at the soft mark), on a `Gc`-class flight, on a rejected extent and on a stale one. `integrity_at_the_soft_mark_repeats_may_become_gets`
  runs the same reads with a gate that takes no cache byte: every GET is still exactly the range of a wanted extent (no HEAD, no read-ahead, no read-back) and there are at most
  as many as blocks, but the count is no longer one per chunk: **3 to 6 GETs for the 3 chunk reads of the 16 KiB cells and 23 to 24 for the 64 KiB cells** (about 8 per chunk), over three
  runs, against exactly 3 with a roomy gate. A cache that is full is the steady state, so this is the cost M11 and M12 will see; the fix, when the read path is next touched, is a
  single flight in the engine's `ChunkCache` (an engine change, not this milestone's). The testkit gate has no band: `space_capacity: 1` makes its `try_charge` false, which is the
  same `Ok(false)` as the real gate's refusal at the soft mark; the real gate's own `try_charge` tests are in `lunix-space`.
- **F-D4. The S3 backend maps a 403 to `Refused`, not `Auth`.** `Retry::classify` sends `Refused` to `Never` through its default arm, so a refused base read stops the commits as S12
  intends; the test covers both a 403 and a base that does not authenticate.

## Statements the design asked the report to make

- **S11 (M3 follow-up).** M10 does not change the backend. One attempt may hang up to `request_timeout` (30 s) while the waiter gives up at `read_timeout` (10 s); the flight goes on and
  fills the slab when it lands. The hedge budget starts at 0 tokens, so the first slow demand reads are not hedged until requests have earned tokens (`hedge_on_demand_only` sets the
  budget to 1.0 and makes 20 demand GETs first). M3 should give `Demand` reads a deadline or attempt limit (for example `read_timeout / 3`).
- **N8.** `head` always uses the `Demand` pool (`backend.rs`, `head`), so a footer's HEAD of a `Gc` or `Prefetch` read counts against and waits in the demand pool.
- **N9.** A miss is verified twice: by the tier before the bytes are cached or handed on (tag, length, the recomputed id in the keyed and plain modes), and by the engine's `open_at`
  (R1 against the map's id prefix, plaintext length). The first protects the slab, the second the guest; neither can be dropped.
- **D8 and the dedup-ratio statement (S16).** A `Confirm::Verified` dedup hit (`engine/destage.rs`, `lunix-destage/src/worker.rs`) skips the confirmation read, so a verified hit on an
  evicted segment is adopted with no local copy. That is safe (plan line 1993: G26 carries no safety) but not the wording of G26. Hits on evicted segments are adopted when verified and
  are not counted as misses; a `Hinted` hit is confirmed with `read_extent_cached` and is a miss when the extent is neither local nor in the slab, so the dedup ratio of a volume with
  most of its data evicted is lower than that of a volume with the data local, by the share of hinted hits on evicted segments.
- **The cost of a checkpoint.** About **30 MB per million entries** (29 bytes per record): the checkpoint is the whole index. The index is snapshotted (cloned) under the state lock and
  written outside it (S4), so every checkpoint also costs that clone in memory for as long as it takes to write. A per-file index written once at roll was not taken (it is a format
  change).
- **Stale-entry behaviour.** An entry removed after the last checkpoint can reappear at the next open until its first `get`, which finds the tombstone written at removal (S5) and ends
  it; at most one extra miss (after a power loss the tombstone itself may be lost too, and the entry is served once more to the engine, which refuses it again: one extra refusal). A tombstone that could not be written (`tombstone_failures`) holds until restart.
- **S15 outcome.** The user decided (2026-12-08) to refuse a backend on a lean volume (`id_len` 0) in integrity or encrypted mode: every read of a lean volume is a scan, so a hostile
  bucket could serve any authentic extent of equal `clen` at a hint and R1 could not catch the swap. The refusal is in the `backend add` preflight (`lunix-sync`, a typed error) and in
  `TieredSegments::new` (`TierError::LeanKeyed`, mapped to `Error::Invalid`); plain mode is exempt.
- **Q4 residual.** The inventory is an unauthenticated hint. After a LIST rebuild, a tamper-deleted object that the chain names and the LIST omits reads as `NotFound` (the guest still
  gets an error through `after_failure`; GC sees "absent", the conservative direction). `fsck --bucket` is the detector. `footer()` is never `NotFound` for a segment the inventory
  names, in any fence state.
- **A sidecar proves a footer's content, not that the object still exists.** M14's eligibility rule must not take a sidecar as presence across a foreign tenure (also in the doc
  comment of `footer_shows`).

- **Lock order (fix round, review 30 N1, R-N3, review 31 S5).** The persist gate, then the flight map, then a slab `state` / inventory / sidecar lock or the `SegGens` mutex, then the space gate's mutex, which is a leaf (`reject_key` takes the flight map under the persist gate held for writing). The inserts call
  `try_charge` with the persist gate held for reading; that is safe because `try_charge` and `release` take the gate's state mutex for a ledger edit only and call nothing while they
  hold it, and the ladder's steps run with it dropped. The comment in `tier/core.rs` said the opposite and is corrected (carry item 6 states what M12 must keep).
- **Waits under the persist gate (review 30 N2, N14).** `persist_extent` holds the gate for reading across a slab roll, which includes the checkpoint write and `fdatasync`, so
  `reject_extent` and `delete` (the gate for writing) wait that long. `Inventory::rebuild` holds the inventory's write lock across its LIST, so a `persist_size` waits on it while
  holding the gate for reading, and `reject_extent`, `delete` and `reset` wait for the LIST too. Both are rare and bounded by the backend's own timeouts; accepted.
- **Hedging is broader than "Demand `get_range` only" (review 31 N5).** `get_range` hedges only `Demand` (`lunix-s3/src/backend.rs`), but `get_with` also hedges a `Demand` whole-object
  GET of at most 1 MiB, so the planner's whole requests for small segments are hedged, and so are the footer GETs of the demand view and `pack_footer` of a `Demand` packs view.
  `hedge_on_demand_only` covers ranged GETs only. A `gc()` or `prefetch()` view is never hedged (the packs now have both views).
- **The cold-read gate does not measure the tier's own cost (review 31 N3).** Under paused time the verify, `spawn_blocking` and the slab write cost no virtual time, so the "+ 5 ms"
  of `cold_4k_read_25ms_plus_5ms` is **not measured**; the test does catch an extra timer, a HEAD and an extra request. A real-time cell on the host was not added.
- **A delete marks the segment for good (review 30 S7).** `SegGens` keeps a mark per deleted segment for the life of the tier (one `(kind, id)` entry, 16 bytes, per `delete`;
  `reset` does not clear it, because a deleted object may still be in the bucket after a reset). A fetch that starts after the delete persists neither a sidecar nor slab entries for it.
  The bound is the number of segments this process deletes; ids are not reused.

## Carry items (10.4, with the fix round's additions)

1. **M13**: reconcile (e) calls the live `TieredSegments::reset()` (generation-guarded: in-flight flights and footer fetches do not re-persist; it releases the `Cache` charge and drops the
   slab, sidecars and inventory). **`reset` is not atomic across a power loss** (review 30 S8): the slab files are unlinked and the directory synced once at the end, so a power loss in
   between can keep any of the files, without the checkpoint, and the next open scans them back in. A reset that returned `Ok` is durable. M13 needs its own durable "reset pending"
   record (the redo record this fix round did not build) and must run `reset()` again until it returns `Ok`. `remote_trusted` is trusted again only by a reset that succeeded.
2. **M14**: eligibility (e) must not treat a sidecar as the object's presence.
3. **M14**: for an evicted segment, `Inventory::forget` (durable) before the remote DELETE; the condemned list is the durable record. A late size correction no longer re-creates a
   forgotten record (`update_size`), and a fetch that starts after `delete` persists nothing.
4. **M14/M13**: `footer_shows` returns `Err`, never `Ok(false)`, when the footer cannot be had; callers must keep it that way.
5. **Residual** (Q4): see above; `fsck --bucket` detects it.
6. **M12**: write the inventory entry and the sidecar before unlinking a local segment (`mark_evicted` returns after the durable rename; `Sidecars::put` takes the trailer and the envelope M12 reads from the sealed file's tail; there is no `put_from_local`); register `EvictCache`
   (until then the cache stops at the soft mark through `try_charge`); `Slab::{remove, remove_segment, maintain_step}` run on the ladder thread and never call `reserve`.
   **Lock-order constraint** (review 30 rulings, review 31 S5): an `EvictCache` step may take the persist gate and the slab locks, because the gate runs its steps without its state
   mutex. That property of `lunix-space` must stay, and a step must never be called from inside `reserve`, `charge`, `try_charge` or `release`.
   **A delete that set the mark and then failed** (review 30 S3 order: the mark first, then the sidecar and inventory steps, the local file kept) leaves a live segment whose fetches
   persist nothing until the next restart; if M12 evicted it in that state its reads would work and cache nothing. M12 must not evict a segment through `TieredSegments::delete`, and a
   condemned segment whose delete failed must not be evicted.
7. **M3 follow-ups**: a bounded deadline or attempt limit for `Demand` reads (S11); `head` uses the `Demand` pool (N8).
8. **M16**: build the tier after the space gate (a tier no longer has to be built once per gate: a slab and the sidecars give their charge back when dropped); supply `gc_remote_grace`;
   surface `MissStatus.remote_trusted` in the status and the detach decision; pass the tier's `gc()` view **and `packs().gc()`** to GC and `lunixd check` (they look up the slab and
   never insert). If `remote_trusted` decides a detach, **call `status()` at least once per lease renewal** (or pass the renew event to the tier): the grace is observed only on reads
   and on `status()`, so an idle tier keeps an old `last_valid`, and one that is then fenced is past the grace at once, which is early and never late (review 31 N11, review 30
   ruling). `TierConfig.id_len` must come from the decoded descriptor (review 30 N12). Decide what an attach does when `Slab::open` fails on one bad slab file (a host read or
   truncate error fails `TieredSegments::new`; one bad cache sector should not keep a volume from opening; review 30 N8). The trait methods must be called from a plain thread, not a
   `spawn_blocking` one (review 31 N6, now in the module docs).
9. **M12/M14** (review 31 S3): `TieredSegments::size()` answers the inventory's size for an evicted segment. That size is an unauthenticated hint, and `lunix-gc` takes it as local
   bytes (`collector.rs` propose, `eligible_by` and so the expedite plan). With evicted segments the ladder's expedite plan then believes a mark frees N bytes of local space that a
   delete of an evicted segment does not free, and picks an expedite that frees nothing. Latent: nothing evicts yet. Fix either by keeping `size()` local-only and adding a
   `remote_size()` for the planner, or by weighing condemned bytes by `list_local()` membership.
10. **M12/M14** (review 30 N10): `TieredPacks` has no delete; node entries and pack sidecars of a deleted pack stay charged until a reset. `Slab::remove_segment` already covers
    both kinds.
11. **M16** (review 31 S7): narrow the public surface to the design's list (`TieredSegments`, `TieredPacks`, `TierDeps`, `TierConfig`, `Slab`, `Inventory`, `MissStats`, `MissStatus`,
    `Want`). `pub mod fetch, flight, footer, plan, stats, verify` of `tier`, `pub mod entry, file, index, io, scan` of `slab` and `pub mod sidecar` are public because the integration
    tests use them (the planner, the verifiers, `Fetcher`, the checkpoint codec). Until narrowed, M11, M12 or M16 code could call `Fetcher::range` or the slab file codecs and bypass the
    flights, the verify step or the persist gate.
12. **M14** (review 30 S7, R-N2): the delete-mark set of `SegGens` grows by one `(kind, id)` entry per `delete` for the life of the process (`reset` does not clear it; the failed-cut
    deletes of destage add entries too). M14 clears the mark of a segment once its remote DELETE is confirmed: a fetch after that gets a 404 and has nothing to persist. That is
    the bound of the set.
13. **M12** (review 30 N4): `cache/inventory/mod.rs` change: when the rename succeeded and the directory sync failed, disk holds the new state and RAM the old, and a later `forget` of a
    record only disk has returns `Ok(false)` and writes nothing. Keep a "disk unknown" flag that forces the next change to write.
14. **M13** (review 30 N5): `Sidecars::reset` removes the ids of its `sizes` map, not what is in the directory, so a sidecar whose put failed after the rename survives a reset. List the
    directory instead. Reconcile (e) calls `reset`, so M13 needs it.
15. **M12** (review 30 N6): a slab file shorter than `valid_len` is truncated below it; if the recovery checkpoint then fails the old checkpoint stays, and after later appends the next
    open starts its tail scan inside an entry (misses and a second truncation, never served bytes). Remove `slab.idx` when that checkpoint fails.
16. **M16** (review 30 N13): the collector's `JoinHandle` is never observed; if `dispatch` panicked, flights already in the map would time out for every later reader of those keys. Close
    the flight map when the collector ends.
17. **M12** (review 30 R-N5): a whole GET holds its keys across the sidecar write, so a reader that joins a finished flight in that time gets its bytes even when the flight was refused
    meanwhile, and is refused again. `join_or_create` could treat a flight with `rejected` set as absent. Cost only, never wrong data.

## Fix round (reviews 30 and 31)

Fable's durability review (`30-p2-miss-fable.md`, 0 MUST, 8 SHOULD, 14 NIT) and Opus's code review (`31-p2-miss-opus.md`, 0 MUST, 9 SHOULD, 11 NIT) of tip 924ea3c7 were taken in one
round on the same branch, with the lead's rulings (S1 of Fable = S4b of Opus; the change to `end` is not needed, Opus S4a is unreachable; Opus S5 is Fable N1). The fix commits are in
"Commits" below; every code fix has a test that was red with just that fix reverted (the mutation table), and every commit builds.

### Items to commits

| review item | disposition |
|---|---|
| Fable S1 = Opus S4b: the losing twin inserted after a refusal | `e38551bc`: `deliver` returns whether its `complete` won, only a winner goes in `to_insert`, the loser is counted `inserts_skipped_twin`. Test `a_twin_that_lost_does_not_insert_after_a_refusal` |
| Opus S4a: `end` removes the key under a delivering twin | not taken: unreachable (ruling: `attempts` is 2 after the one granted race, so the removing branch needs every request failed) |
| Fable S2: a size correction undoes a `forget` | `427597e7`: `Inventory::update_size` (update only), used by `persist_size`. Test `a_late_size_update_does_not_recreate_a_forgotten_record` at the method, because the race is between two calls inside one function |
| Fable S3: `delete` loses the freed byte count | `f6ded7d4`: the cache steps first, the local delete last. Test `a_delete_that_fails_on_the_inventory_frees_nothing_and_the_retry_does` (the local file is still there and the retry returns its size) |
| Fable S4: a rebuild drops the record of a segment evicted just before | `bd17c0fc`: an old `Evicted` record is kept whatever `local` says. Test `a_rebuild_keeps_the_evicted_record_of_a_segment_its_local_snapshot_still_has` |
| Fable S5: the `Cache` charge has no owner | `9e89830a`: `Drop` of `Slab` and of `Sidecars` releases what they hold, which covers the error path of `new`. Test `a_tier_that_fails_to_build_or_is_dropped_gives_its_cache_charge_back` (builds that lose power at every file call from the start, the gate figure after each, then a second tier on one gate) |
| Fable S6: `Slab::reset` holds `state` across the unlinks | `01da0666`: `state` is taken for the short edits, `maint`, `cp` and `append` stay. Test `reset_does_not_hold_the_state_lock_across_its_unlinks` (a disk whose unlink parks) |
| Fable S7: a fetch that starts after `delete` persists | `dcea2638`: a delete marks the segment in `SegGens` for good. Test `a_fetch_that_starts_after_the_delete_persists_nothing` (a read and a footer; slab entries and sidecar files stay 0, the reader is answered) |
| Fable S8: `trust_again` only when the reset succeeded | `fe02e264`. Test `a_failed_reset_does_not_trust_the_bucket_again`. The durable redo record for reset: carried (M13, item 1) |
| Fable N1 | `6bf42107` (the comment names the real rule) |
| Fable N12: S15 on resume | `83c69587`: the same refusal in `plan_for_open` (`refuse_lean_keyed`, one function for both); `ownership.toml` gains `resume.rs`. Test `an_intent_on_a_lean_keyed_volume_is_not_resumed`. `TierConfig.id_len` from the descriptor: carried (item 8) |
| Fable R1: a losing twin that succeeds removed the flight's key before the winner inserted | `d33aab55`: `deliver` leaves the slot `Done` when its `complete` lost; the winner's `release` or its guard's drop removes the key. Test `a_twin_that_lost_leaves_the_key_to_the_winner` (red with the fix reverted: "the twin removed the winner's key") |
| Fable R-N1: `Lead::finish` completed the slot before it removed the key | `d33aab55`: key first, as for extent flights. No existing test shows the old order (the mutation left all 63 lib tests and the integration tests green); not covered |
| Fable R-N2, R-N3 | `d33aab55` and this report: carry item 12; the lock-order comment and paragraph name the full order |
| Fable R-N4: `GenState::refs` read only by a test helper | not taken: the tests assert the token count through it, so it is not a one-liner |
| Fable R-N5 | carry item 17 |
| Fable N3 (= Opus N4) | `77efdf98`: a footer leader removes only its own slot. Unit test |
| Fable N7 | `6bf42107` (the comment) |
| Fable N9: `ReadOnly` is a skip | `a762a773` (slab and sidecar). Test `a_read_only_gate_is_a_skipped_insert_not_a_failure` |
| Fable N2, N14, N11 | report statements (above) |
| Fable N8, N10 | carried (items 8, 10) |
| Fable N4 (inventory "disk unknown" flag), N5 (sidecar `reset` from the directory), N6 (remove `slab.idx` when the recovery checkpoint fails), N13 (close the flight map when the collector ends) | not taken: none is a one-liner, and each needs a failure-injection test of its own. Carried as items 13 (N4, M12), 14 (N5, M13), 15 (N6, M12) and 16 (N13, M16) |
| Opus S1: the whole GET persists the sidecar | `b05035a0`, after authentication and the `seg_hash` check, with the claim of the first flight, after the waiters were answered. `whole_segment_over_half` (sidecar present, `footer()` then makes zero requests) and `whole_segment_seg_hash_checked` (none on a hash failure). This removes a design item that runs A to D had not built and not listed |
| Opus S2: `TieredPacks` has no class views | `c8e4124a`: `demand()`, `gc()`, `prefetch()`, `class()`, and `packs()` of a view carries its class. Test `the_gc_view_of_the_packs_never_inserts_a_node` |
| Opus S3: `size()` answers an unauthenticated size for an evicted segment | carried (item 9) |
| Opus S5 | comment `6bf42107`, constraint in item 6 |
| Opus S6: F-D3 | `21f164d1` and the report: the cause is traced (F-D3 above), the claim is qualified, `integrity_at_the_soft_mark_repeats_may_become_gets` runs the second case, the flight counters are split by data and node |
| Opus S7: the wide `pub` surface | carried (item 11) |
| Opus S8: `flight_error_shared_to_all` | `388aa91f`: the request is held at the bucket until `flights_started + flights_joined` is 16 and the request is parked, then released |
| Opus S9: wall-clock spins | `0000a0f2`: `LunixSpace::ladder_kicks()` counts a kick on the asking thread, so `try_charge_leaves_the_gate_untouched` and `cache_insert_leaves_gate_untouched` read it at once, with a live control (a reservation that parks kicks once) |
| Opus N1: the seam rule | `c0b3717d`: `tools/check-seams.sh` (called by `ci.sh`) finds the end of an impl by counting braces outside strings and comments, fails when it cannot find one, and finds `impl a::b::Trait for` and nested generics; 13 tool-test cases, six of which the old rule passed |
| Opus N2 | `4635b892` (`the_planner_constants_are_the_designs`), and the gates table says which "1 GET" is the planner's |
| Opus N7 | `73fa3f07`: code, not wording: `footer()` (after a sidecar hit) and the list rebuild return `Closed` when the tier is shut down. Test `after_shutdown_footers_and_the_list_rebuild_fail_closed` |
| Opus N6 | `17bfb3a9` (module docs), item 8 |
| Opus N11 | carried (item 8) |
| Opus N3, N5 | report statements (above) |
| Opus N8 (reject on any error after a load, in the engine's `open_at` and the map's `read_interior`), N9 (the HEAD of `run_whole`, a wrong-length count), N10 (`lookup` through `read_extent_cached`) | not taken: each is a change in the engine or the map or the read path that needs its own test (N8 matters in plain mode only), not a one-liner |

### Two flakes the round's own runs found

- `28d738f7`: the whole-GET sidecar was written after the keys were released, so `whole_segment_over_half` (which waits for `in_flight() == 0`) could look before it. It is now written between the insert and the release.
- `d181c55d`: `RequestGuard::end` completed a failed flight and then removed its key, so a waiter that woke and asked again at once could join the finished flight and get its old error (seen once in 20 runs as a `Corrupt` where `NotFound` was expected). It now removes the key first. This race is older than the round (it is in the code of run C); a joiner of a failed flight is now always a new flight.

### Mutation table (fix round)

Each row: the fix reverted alone on the committed tree (or the named part of it), the test run, red seen, `git checkout`, tree clean.

| fix | what was reverted | red test |
|---|---|---|
| `e38551bc` | a lost twin pushed to `to_insert` | `a_twin_that_lost_does_not_insert_after_a_refusal` |
| `427597e7` | `update_size` inserts a missing record | `a_late_size_update_does_not_recreate_a_forgotten_record` |
| `f6ded7d4` | the local delete first again | `a_delete_that_fails_on_the_inventory_frees_nothing_and_the_retry_does` |
| `bd17c0fc` | the `Evicted` guard dropped from the rebuild | `a_rebuild_keeps_the_evicted_record_of_a_segment_its_local_snapshot_still_has` |
| `9e89830a` | the slab's `Drop` releases nothing | `a_tier_that_fails_to_build_or_is_dropped_gives_its_cache_charge_back` (red at the first build that fails after the slab charged) |
| `01da0666` | the old `reset` (the lock across the unlinks) | `reset_does_not_hold_the_state_lock_across_its_unlinks` (red by its 20 s bound) |
| `dcea2638` | the old `SegGens` (a token taken after a delete is current) | `a_fetch_that_starts_after_the_delete_persists_nothing` |
| `d181c55d` | the old order in `end` (complete, then remove the key) | `a_failed_flight_leaves_the_map_before_its_waiters_wake` (unit; the order is shown by holding the map lock) |
| `fe02e264` | `trust_again` always | `a_failed_reset_does_not_trust_the_bucket_again` |
| `77efdf98` | `finish` removes the key whatever the slot | `a_finished_leader_does_not_remove_a_newer_leaders_slot` |
| `83c69587` | the check removed from `plan_for_open` | `an_intent_on_a_lean_keyed_volume_is_not_resumed` |
| `b05035a0` | the sidecar persisted when the hash failed (inverted) | `whole_segment_over_half`, and `whole_segment_seg_hash_checked` |
| `c8e4124a` | `read_node` of a `Gc` view reads as `Demand` | `the_gc_view_of_the_packs_never_inserts_a_node` |
| `21f164d1` | node flights counted as data | `node_roundtrip` |
| `0000a0f2` | `try_charge` kicks the ladder | `try_charge_leaves_the_gate_untouched`, `cache_insert_leaves_gate_untouched` |
| `c0b3717d` | the old rule (no path, no nested generics, the end at an unindented `}`) | six of the 13 new tool-test cases |
| `73fa3f07` | the check in `footer()`, and separately the one in the rebuild, removed | `after_shutdown_footers_and_the_list_rebuild_fail_closed` (both) |
| `a762a773` | the `ReadOnly` arm removed | `a_read_only_gate_is_a_skipped_insert_not_a_failure` |

Not mutated: `388aa91f` and `4635b892` and the comment commits (tests and comments only: they have no fix to revert), `2f360c34` (formatting).

### Gates on the fix round tip

`tools/ci.sh` was run step by step again (the driver ran its commands one at a time on the host, a failed step rerun once). **Every step is green on the code tip `28d738f7`**. The one commit after it that changes code, `d181c55d` (`flight.rs` only), was then checked by `cargo fmt --check`, `clippy --workspace --all-targets`, clippy and tests of `lunix-cache` with crashpoints, `lunix-cache` plain (inside the 20x series) and `check-ownership` (`miss ok (102 changed paths)`, no line removed), all green; the other steps (the other 21 crates, the `lunixd` steps) ran on `28d738f7` and do not depend on `lunix-cache`'s flight code. The commit of this report changes only this file. The first full pass ran on `2f360c34` and found one real flake in the whole-GET sidecar (`whole_segment_over_half`: the sidecar was written after the
keys were released, so `settle()` did not cover it); the fix is `28d738f7` and the whole run was repeated on it. Three first tries failed on a linker error after the size guard removed `target/` (`lunix-engine`,
`lunix-sync`, `lunix-engine` with crashpoints) and passed on the rerun.

- Tool tests (13 new seam cases included), `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`: ok.
- `cargo test -p <crate> --no-fail-fast` for the 22 crates: **2935 passed, 0 failed, 52 ignored** (`lunix-cache` 232, `lunix-space` 162, `lunix-sync` 346, `lunix-engine` 380).
- Feature steps: iface 139, store 118, journal 11, destage 66, engine 380, engine `commit_space` 6, **cache with crashpoints 237**, ublk 76, index 10; clippy `-D warnings` for each, for `lunix-gc`, `lunixd` and `lunix-crypto`; the `allow_floor_reset` and `size` greps, the seam rule (`tools/check-seams.sh`) and the feature-edge check: ok; `lunixd` startup 2; the `lunixd` stack steps in release 87 (2 ignored) + ring 2 + pgrace 1.
- `check-ownership` (git mode, `LUNIX_BRANCH=p2/miss`): ok.
- **Flake runs, on the tip `d181c55d`: the `lunix-cache` tests (all binaries, plain) plus the engine's and destage's `miss_seams`, 20 times in a row: 20 of 20 green.** A first series on `28d738f7` was 18 of 20: run 1 was a rebuild after the size guard removed `target/` (no test ran), run 15 failed `an_extent_404_means_corrupt_before_the_grace_and_notfound_after_it` once. That was a real, older race (below), fixed in `d181c55d`, and the series was repeated on the fix.

### Deviations of the fix round

- The formatting of the round is one commit (`2f360c34`) at the end, not folded into each fix commit: `cargo fmt --check` was run once the code was done.
- `Slab` and `Sidecars` release their charge in `Drop`, not only in the error path of `TieredSegments::new` (Fable's second option is "charge once at the end of `new`", not taken). A tier that is dropped therefore returns its bytes; a process that exits does not need it.
- Fable S7's per-segment generation became a per-segment **mark** (a set of deleted `(kind, id)`), because a token taken after the delete must be stale from the start and a counter cannot say that.
- `tools/ci.sh`'s seam loop moved to `tools/check-seams.sh` (a new file, added to the milestone's paths, additions only) so that the tool tests can drive it.
- The testkit gate has no soft mark: the second `integrity` case uses a gate that refuses every `try_charge`.

## Commits

- `82157e52` deps: add blake3 =1.8.7 for miss
- `9f30fdc2` miss: manifest blake3
- `4ad04218` deps: add crc32c =0.6.9 for miss
- `06f6c74c` miss: manifest crc32c
- `8d04cc49` deps: add lunix-engine =0.1.0 for miss
- `d9d6447d` miss: manifest lunix-engine
- `70be46fe` deps: add lunix-map =0.1.0 for miss
- `56a02056` miss: manifest lunix-map
- `32e9e55a` deps: add lunix-store =0.1.0 for miss
- `cbd49280` miss: manifest lunix-store
- `e6cf0f95` deps: add lunix-space =0.1.0 for miss
- `b2baed0a` miss: manifest lunix-space
- `635a1543` ownership: miss additions
- `35fb075a` iface: cache read seams
- `d4f08431` space: try_charge
- `be6c0002` engine: use cache seams
- `247464ec` ci: lunix-cache crashpoints step
- `74919569` slab: entry codec and append
- `176ffa0c` slab: index, checkpoint and recovery scan
- `bbed7030` slab: read, remove, live counters, space
- `d6e7b470` slab: sparse-file rewrite
- `a93098dd` ownership: miss test helpers
- `b3c88c3b` miss: slab tests
- `d110dbc6` inventory: file codec and Inventory
- `9bfb786c` tier: miss planner
- `2662415f` tier: pre-insert checks and footer opening
- `c98ce260` inventory: footer sidecars
- `2c4cc274` miss: inventory, planner and verify tests
- `1c57d293` tools: lunix-cache kernel-claim test
- `89b659f3` ownership: miss run C additions
- `b34e68ca` tier: async fetch core
- `9f6bebc9` tier: single flight and collector
- `a31c19cc` tier: TieredSegments read path
- `8ed7edc0` tier: footers, list, size, delete, reset and whole segment
- `597b4f1a` tier: TieredPacks
- `718f5232` miss: tier tests part 1
- `209f5e3e` backendadd: refuse a backend on lean keyed volumes
- `8938be48` tier: authority-aware reads and status
- `f9dc31dd` tier: a refused extent is not inserted behind its reader
- `5dac8d3d` miss: engine bench
- `e82e749c` deps: add lunix-destage =0.1.0 for miss
- `5061e239` miss: manifest lunix-destage
- `61f2b086` deps: add lunix-gc =0.1.0 for miss
- `ec04ea49` miss: manifest lunix-gc
- `ae9652fe` miss: R1 and read-path tests
- `419af5bd` miss: footer, inventory and gate tests
- `<report>` miss: report (this file; `tools/ownership.toml` gains its path, additions only)

Fix round (reviews 30 and 31), on top of `924ea3c7`:

- `e38551bc` tier: only the winning request inserts (review 30 S1, review 31 S4)
- `427597e7` tier: a size correction only updates a record that exists (review 30 S2)
- `f6ded7d4` tier: delete drops the cache first and the local file last (review 30 S3)
- `bd17c0fc` inventory: a rebuild keeps the record of an evicted segment (review 30 S4)
- `9e89830a` cache: a slab and the sidecars give their Cache charge back when dropped (review 30 S5)
- `01da0666` slab: reset does not hold the state lock across its unlinks (review 30 S6)
- `dcea2638` tier: a fetch that starts after a delete persists nothing for the segment (review 30 S7)
- `fe02e264` tier: reset trusts the bucket again only when it succeeded (review 30 S8)
- `6bf42107` tier: state the real lock order; fix the rewrite comment (review 30 N1, N7; review 31 S5)
- `77efdf98` tier: a footer leader removes only its own slot (review 30 N3, review 31 N4)
- `83c69587` sync: the S15 refusal also stops a resume (review 30 N12)
- `b05035a0` tier: a whole-segment GET persists the authenticated footer as a sidecar (review 31 S1)
- `c8e4124a` tier: TieredPacks has demand, gc and prefetch views (review 31 S2)
- `21f164d1` tier: split the flight counters by data and node; run the integrity test at the soft mark (review 31 S6)
- `0000a0f2` space: count the ladder's kicks so the try_charge tests need no real-time spin (review 31 S9)
- `388aa91f` tests: flight_error_shared_to_all holds the request until every reader joined (review 31 S8)
- `c0b3717d` ci: the seam rule fails on an impl it cannot close and finds path-qualified traits (review 31 N1)
- `73fa3f07` tier: a shut down tier fails footers and the list rebuild with Closed (review 31 N7)
- `4635b892` tests: pin the planner's gap and merge limit to the design's literals (review 31 N2)
- `17bfb3a9` tier: document that a spawn_blocking thread is refused (review 31 N6)
- `a762a773` slab: a read-only gate is a skipped insert, not a failure (review 30 N9)
- `2f360c34` miss: cargo fmt of the fix round
- `28d738f7` tier: the whole-GET sidecar is written before the keys are released (review 31 S1, flake found by the CI run)
- `d181c55d` tier: a failed flight leaves the map before its waiters wake (flake found by the 20x run)
- the commit of this report

## Not run

- No MinIO or provider cell: the tier talks to the bucket only through `AsyncBackend`, which has its own MinIO cells (M3, M9).
- The `lunixd` stack tests do not build a tier yet (M16).

## Remote disk use

`target/` was checked between steps; a size guard removed it whenever it passed 30 GiB and the step that then failed on a missing binary was rerun. The guard was stopped at the end.
