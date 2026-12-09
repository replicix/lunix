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

**Slab file `cache/slab-<n:08x>`** (64 MiB by default; file numbers only grow and are never reused). `"LXSLAB01" | n u32 | 4 zero bytes` (16 bytes), then entries back to back. An entry:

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
fetched again, never an error that stops a mark. Written only after the footer authenticated.

## The counters

`MissStats` (tier, `status().miss`): `local_hits`, `slab_hits`, `remote_reads`, `remote_gets`, `remote_whole_gets`, `remote_heads`, `remote_bytes`, `remote_errors`,
`remote_read_timeouts`, `remote_verify_failures`, `remote_verify_refetch`, `seg_hash_failures`, `named_object_missing`, `remote_gone_after_fence`, `flights_started`, `flights_joined`,
`demand_races`, `inserts_skipped_gc`, **`inserts_skipped_rejected`** (new in run D), `inserts_skipped_stale`, `sizes_corrected`, `footer_sidecar_hits`, `footer_gets`, `footer_local`,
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
| merge boundaries exact | pass (900 KiB: 1 GET; 1 MiB - 1: 1; 1 MiB: 2; 1.2 MiB: 2; `merge_max` 8 MiB splits; half-of-size boundary both sides) |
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
- **F-D3. The engine asks the tier for the same extent more than once per guest read** (in one cell three guest reads produced 3 flights and 9 joins). The repeats are joins of the
  running flight or slab hits, never extra GETs, so nothing in this milestone is wrong, but `integrity_no_extra_reads` therefore asserts "every pread of the slab served a hit" and not
  "one pread per guest read". Worth a look when the read path is next touched.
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
  it; at most one extra miss. A tombstone that could not be written (`tombstone_failures`) holds until restart.
- **S15 outcome.** The user decided (2026-12-08) to refuse a backend on a lean volume (`id_len` 0) in integrity or encrypted mode: every read of a lean volume is a scan, so a hostile
  bucket could serve any authentic extent of equal `clen` at a hint and R1 could not catch the swap. The refusal is in the `backend add` preflight (`lunix-sync`, a typed error) and in
  `TieredSegments::new` (`TierError::LeanKeyed`, mapped to `Error::Invalid`); plain mode is exempt.
- **Q4 residual.** The inventory is an unauthenticated hint. After a LIST rebuild, a tamper-deleted object that the chain names and the LIST omits reads as `NotFound` (the guest still
  gets an error through `after_failure`; GC sees "absent", the conservative direction). `fsck --bucket` is the detector. `footer()` is never `NotFound` for a segment the inventory
  names, in any fence state.
- **A sidecar proves a footer's content, not that the object still exists.** M14's eligibility rule must not take a sidecar as presence across a foreign tenure (also in the doc
  comment of `footer_shows`).

## Carry items (10.4)

1. **M13**: reconcile (e) calls the live `TieredSegments::reset()` (generation-guarded: in-flight flights and footer fetches do not re-persist; it releases the `Cache` charge and drops the
   slab, sidecars and inventory).
2. **M14**: eligibility (e) must not treat a sidecar as the object's presence.
3. **M14**: for an evicted segment, `Inventory::forget` (durable) before the remote DELETE; the condemned list is the durable record.
4. **M14/M13**: `footer_shows` returns `Err`, never `Ok(false)`, when the footer cannot be had; callers must keep it that way.
5. **Residual** (Q4): see above; `fsck --bucket` detects it.
6. **M12**: write the inventory entry and the sidecar before unlinking a local segment (`mark_evicted` returns after the durable rename; `Sidecars::put` takes the trailer and the envelope M12 reads from the sealed file's tail; there is no `put_from_local`); register `EvictCache`
   (until then the cache stops at the soft mark through `try_charge`); `Slab::{remove, remove_segment, maintain_step}` run on the ladder thread and never call `reserve`.
7. **M3 follow-ups**: a bounded deadline or attempt limit for `Demand` reads (S11); `head` uses the `Demand` pool (N8).
8. **M16**: build the tier after the space gate; supply `gc_remote_grace`; surface `MissStatus.remote_trusted` in the status and the detach decision; pass the tier's `gc()` view to GC
   and `lunixd check` (they look up the slab and never insert).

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

## Not run

- No MinIO or provider cell: the tier talks to the bucket only through `AsyncBackend`, which has its own MinIO cells (M3, M9).
- The `lunixd` stack tests do not build a tier yet (M16).

## Remote disk use

`target/` was checked between steps; a size guard removed it whenever it passed 30 GiB and the step that then failed on a missing binary was rerun. The guard was stopped at the end.
