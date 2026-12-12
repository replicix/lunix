# Report: p2 M15 `fsck2` (fsck for the cache role and for a bucket)

## Header

- Milestone M15 `fsck2`, branch `p2/fsck2`. Plan: `02-p2-s3-backend.md`, section M15. Code tip before this report: `f10ea57e`. The commit that adds this file is the last one.
- Date 2026-12-12. All builds and tests ran on the shared test host through `tools/remote.sh`; nothing was compiled on a workstation. No host detail is recorded in this branch.
- Backends: the fault store (`FaultyStore`) through the real blocking `lunix_s3::Backend` for every bucket test, and a throwaway MinIO (`tools/minio.sh`) for the named cell.
- `lunix-format` is untouched (fsck only reads). User reference: [fsck.md](../../../reference/fsck.md).

## What is built

| area | commits | what |
|---|---|---|
| dependencies | `df863495`, `0c8a13b5` | `lunix-sync`, `lunix-s3`, `lunix-cache`, `tokio`, `bytes`, `blake3` (dev: `lunix-s3fault`); the lock change alone in `deps: add lunix-sync =0.1.0 for fsck2`. No cycle: only `lunix-cli` depends on `lunix-fsck`. |
| local review items | `fdd0d850` | `epoch_below_pin` (`pins.max_epoch` above the chain's epoch, error); the descriptor unlock is one function for both modes. Item 7 (`chain_floor` below the expected value is an error, above it a warning) was already in `chain.rs` since M14 and is covered by the new test on both modes. |
| cache role | `a98b1e30`, `df60a6a2` | `remote.rs`: evicted segments are fine with a sidecar (stands in for the footer) or an inventory record (`evicted`); `missing_local` otherwise; the local checks run as for a store role; `index_extra`/`index_stale` skip only the entries that hint at a segment evicted without a footer, and the GC checks run except the dry run and the live-bytes of segments that are not on disk. Nothing under `cache/` is written (`inventory::load`, sidecars read by name). |
| bucket check | `a25d883d`, `6782d277`, `f10ea57e` | `bucket.rs` and `bucket/` (commits, footers, listing, walk, lease, runs, evidence, orphans); `lunix-fsck --bucket URL --volume UUID [--deep] [--sample N%] [--rate B/s] [--retain-last N] [--local-dir DIR]` |
| tests and docs | `4bcf8728`, `f7638de1`, `3e1ecb6c`, `4eb47980` | fixture `tests/common/bucketfix.rs`, the tests below, `docs/reference/fsck.md` |

Design choices that differ from the plan's wording:

- **The tier is not used.** The plan names `TieredPacks`; it needs a slab and `cache/` in a volume directory and would write. The check reads through `Backend` (ranged GET) with `RemoteCommitStore`, `find_tip`, `verify_tip` and the pure footer parts of `lunix-cache`.
- **The volume is named by `--volume UUID`.** A scoped LIST needs the uuid; discovery of the volumes under a prefix is not built.
- **Orphans are warnings, exit 1** (told by the lead: a report and a cost, never an error). Every other tamper case exits 2.
- **R4 with a floor** comes from a local copy (`--local-dir`, `BucketOptions::floor`); without one the finding is the note `no_floor`.
- **Stale hints.** The walk does not read index entries. A tip entry must match the authenticated footer at its hint (`map_entry_unresolved`); for the older retained roots only the LIST (existence, size) is judged, because a stale hint there may be an extent compaction moved and only the index could say.

## The retained roots and the live volume

Roots are every FULL from `chain_floor` to the tip plus the FULLs below it down to the lowest `chain_floor` a retained FULL records (a missing, unreadable or unlinked one is `commit_missing`, `io` or `chain_broken` and ends the walk: every seq down to that floor is inside GC's retained set). Commits below that, the kept EPOCH commits among them, are isolated leftovers: not roots, not orphans, not read. A 404 for an object a root names (`commit_missing`, `bucket_missing_object`, `map_node_missing`) is held apart; with a live lease the pass is read again from tip discovery (at most `MAX_CLAIM_ROUNDS` times, and not again when the tip did not move). What persists is the error: only a loss of an earlier round that the last pass did not reproduce, with the tip advanced and no longer naming the object, is the warning `bucket_live_race`. With a dead lease, or a lease that cannot be judged (no verified chain, unreadable clock), every such loss is the error. `import` (M13, not owned here) is not changed: it has the same exposure and the same rule belongs there.

## Gate

| item | result |
|---|---|
| Every tamper case detected with its code and exit 2 | yes, see the table; the orphan is exit 1 by design |
| Zero PUT/DELETE/multipart from the op log | asserted in **every** bucket test by `BucketFix::check` (it fails on any mutation or multipart op of the `fsck` handle, and on a run that sent no read at all); `fsck_never_writes` also compares the whole bucket image and the local tree before and after; a mutant that PUTs is red |
| Clean bucket exits 0 | `bucket_clean_3_modes_2_chunk_sizes`: 3 modes x 2 chunk sizes, shallow and deep |
| Phase 1 fsck suites unchanged and green | all 29 `test result` lines (160 tests, 0 failed, with the ignored cell included) of the crate pass; no phase 1 test file was edited |
| MinIO map walk of a 32 GiB volume in at most 2 minutes | **1 027 map nodes in 0.5 s** (the whole check, loopback MinIO, 32 GiB of address space: 524 288 chunks of 64 KiB, every one mapped); gate 120 s: met |
| fmt, clippy `-D warnings` (workspace), `check-ownership.sh fsck2`, `check-features.sh`, `check-seams.sh` | all clean |

## Tests

| test | covers |
|---|---|
| `fsck_cache_role_evicted_is_clean` | sidecar and inventory: exit 0, ratios still known (3 modes) |
| `fsck_cache_role_inventory_alone_or_sidecar_alone_is_clean` | either record is enough |
| `fsck_cache_role_missing_without_sidecar_warns` | `missing_local`, exit 1, no `map_entry_unresolved` |
| `fsck_cache_role_a_damaged_sidecar_does_not_count`, `fsck_store_role_missing_segment_is_still_an_error` | sidecars are untrusted; the store role is unchanged |
| `bucket_clean_3_modes_2_chunk_sizes` | clean, exit 0 |
| `bucket_deleted_segment` | `bucket_missing_object`, exit 2 (3 modes) |
| `bucket_truncated_segment` | `container_trailer` (cut into the trailer), `bucket_size_mismatch` (cut into extents) |
| `bucket_flipped_extent_deep` | `extent_auth` and `seg_hash` with `--deep`; clean without it |
| `bucket_flipped_footer` | `footer_auth` (R3) |
| `bucket_swapped_extents_deep` | `footer_entries`/`extent_id`/`extent_auth` and `seg_hash` (R1); the footer alone cannot see it |
| `bucket_old_commit_replayed_as_tip` | with a floor `rollback`, exit 2; without, the note `no_floor` and no error |
| `bucket_spliced_chains` | `chain_broken` (plain volumes: both chains authenticate) |
| `bucket_extra_object_orphan` | `bucket_orphan`, exit 1, classified by epoch; a condemned id is not reported |
| `bucket_stale_lease_replay` | `lease_stale`, exit 2; the current lease is clean |
| `bucket_missing_commit_in_window_gap` | `commit_missing`, exit 2 |
| `bucket_garbage_in_gc_evidence_and_runs` | `bucket_evidence` (warning), `bucket_run` |
| `bucket_walk_reaches_every_retained_root` | damage in the root node of the tip, of the older window FULL and of a FULL below `chain_floor` |
| `bucket_live_*` | retry: an object the unchanged tip names, or a commit at or above `chain_floor`, is an error with a live lease; a repeated read clears a transient 404; a damaged footer is an error; a broken chain's lease is not live; a retry opens extents only for what was held apart; `settle`/`verdict`/`run_rounds` (unit): `bucket_live_race` only when the last pass is complete, the lease live and the tip advanced and no longer names the object; a new tip committed between two rounds (end to end, by parking the second tip probe) clears a transient 404; a regressed tip keeps the loss as an error |
| `bucket_zombie_late_delete_is_clean_except_condemned_ids` | the M14 zombie case: a late DELETE after a takeover; only the undeleted condemned ids are reported, with the list the bucket is clean |
| `fsck_never_writes` and three more | no write call in the sources; no credential in any output; the binary refuses bad arguments with 64 |
| `bucket_deep_sample_*`, `bucket_rate_limit_paces_the_reads`, `bucket_json_has_the_exit_code_and_the_codes` | `--sample`, `--rate`, `--json` |
| `pins_max_epoch_finding`, `chain_floor_below_expected_error` | the two p1 review items, local and bucket |
| `bucket_minio_map_walk_32gib` | the named cell (ignored; needs MinIO) |

## Mutants

One per check family, each made in the source, run against the named test, then restored (`git status` clean after each). All red.

| mutant | family | test that turned red |
|---|---|---|
| `R4_floor_ignored` | R4 / rollback | `bucket_old_commit_replayed_as_tip` |
| `lease_stale_downgraded` | lease replay | `bucket_stale_lease_replay` |
| `size_mismatch_off` | LIST size | `bucket_truncated_segment` |
| `footer_auth_off` | R3 footer | `bucket_flipped_footer` |
| `deep_reads_nothing` | --deep scan | `bucket_flipped_extent_deep` |
| `seg_hash_off` | seg_hash | `bucket_flipped_extent_deep` |
| `run_hash_off` | index run hash | `bucket_garbage_in_gc_evidence_and_runs` |
| `evidence_off` | gc/ evidence | `bucket_garbage_in_gc_evidence_and_runs` |
| `live_never_converts` | live lease rule | `bucket_live_lease_does_not_excuse_an_object_the_unchanged_tip_names` |
| `no_retry` | retry at the new tip | `bucket_live_lease_does_not_excuse_an_object_the_unchanged_tip_names` (two passes), `bucket_live_race_clears_when_the_read_is_repeated` |
| `lease_always_live` | lease liveness | `bucket_deleted_segment` |
| `orphans_off` | orphans | `bucket_extra_object_orphan` |
| `condemned_ignored` | condemned list | `bucket_zombie_late_delete_is_clean_except_condemned_ids` |
| `roots_tip_only` | every retained root | `bucket_walk_reaches_every_retained_root` |
| `gc_set_below_floor_off` | GC's set below chain_floor | `bucket_walk_reaches_every_retained_root` |
| `bucket_floor_low_off` | chain_floor below expected (bucket) | `chain_floor_below_expected_error` |
| `local_floor_low_off` | chain_floor below expected (local) | `chain_floor_below_expected_error` |
| `epoch_pin_off` | epoch_below_pin | `pins_max_epoch_finding` |
| `cache_sidecar_standin_off` | cache role sidecar | `fsck_cache_role_evicted_is_clean` |
| `missing_local_off` | cache role missing_local | `fsck_cache_role_missing_without_sidecar_warns` |
| `cache_gc_check_runs` | cache role GC checks | `fsck_cache_role_evicted_is_clean` |
| `missing_object_not_race` | 404 classes of the live rule | `bucket_live_lease_does_not_excuse_an_object_the_unchanged_tip_names` |
| `writes_to_the_bucket` | read only (a PUT added) | `bucket_clean_3_modes_2_chunk_sizes` |

## Review fixes (M1, M2, M3, S1 to S6, nits)

Each fix has a test that failed with the fix reverted in the source (one mutation each, restored after).

| finding | fix | mutant | test that turned red |
|---|---|---|---|
| M1 | a missing, unreadable or unlinked retained commit below `chain_floor` is `commit_missing`, `io` or `chain_broken` | `m1_missing`, `m1_link` (finding removed) | `bucket_retained_full_below_chain_floor_lost_or_spliced` |
| M2 | no chain: lease judged against `max_epoch`, never live; clock failure is `io` and never live | `m2_epoch0`, `m2_live`, `m2_clock`, `m2_clock_ms` | `bucket_live_lease_replayed_over_a_broken_chain_is_not_live`, `a_lease_without_a_verified_chain_is_never_live`, `an_unreadable_clock_is_never_live`, `an_unreadable_clock_is_none_not_zero` |
| M3 | cache role: `index_extra`/`index_stale` skip only entries hinting at a segment evicted without a footer; GC checks run, the dry run and `gc_liveness` of absent segments are not reported | `m3_index`, `m3_gc`, `m3_gc_filter` | `fsck_cache_role_judges_the_index_entries_of_resident_segments_while_evicted`, `fsck_cache_role_still_decodes_gc_files_and_judges_the_index_while_evicted`, `fsck_cache_role_evicted_is_clean` |
| S1 | a loss the tip read at names is an error; `bucket_live_race` only if the tip advanced and no longer names it; the retry stops when the tip did not move | `s1_moved`, `s1_named`, `s1_last_warns`, `s1_early_stop` | `a_loss_is_gc_only_when_the_tip_moved_and_no_longer_names_it`, `settle_*` (unit), `bucket_live_lease_does_not_excuse_an_object_the_unchanged_tip_names` (two passes), `bucket_live_lease_does_not_excuse_a_commit_at_or_above_chain_floor` |
| S2 | `kinds_below` stops only on NotFound; any other failure is `io`/`commit_below_floor` and leaves `chain_floor` unjudged | `s2_truncated` | `bucket_unreadable_history_below_the_window_is_not_judged` |
| S3 | a short ranged read and entries that do not tile the region are `footer_entries` (defensive: the real path cannot produce either without a forged footer; tested on the extracted `short_read` and `region_verdict`) | `s3_untiled`, `s3_short` | `an_untiled_region_is_a_finding_and_a_wrong_hash_is_another`, `a_short_read_names_its_range` |
| S4 | a retry opens extents only for the objects held apart (the first round's `--deep` findings for the rest stand) | `s4_deep_all` | `bucket_live_retry_opens_extents_only_for_what_was_held_apart` |
| S5 | ids the decoded `gc/` evidence leaves condemned are not orphans | `s5_ignored`, `s5_uncondemn` | `bucket_evidence_condemned_ids_are_expected_leftovers`, `condemned_until_released_or_deleted` |
| S6 | dead-lease tests: deleted map pack, deleted index run, flipped pack footer; cache role writes nothing (byte-identical tree); resident index entries still judged | `s6_packmissing`, `s6_runmissing`, `s6_packfooter`, `s6_nowrite` | `bucket_deleted_map_pack_and_index_run`, `bucket_flipped_pack_footer`, `fsck_cache_role_writes_nothing_to_the_local_tree` |
| nits | `--sample` needs `--deep`; URL userinfo redacted; `epoch_below_pin` unjudged says so; run trailer reserved bytes and counts checked; `bucket_junk` text; keyring GET paced and counted through `Reader` | `nit_sample`, `nit_redact`, `nit_epoch_pin`, `nit_run_reserved` | `the_binary_refuses_sample_without_deep_and_prints_no_url_userinfo`, `userinfo_of_a_url_in_a_message_is_removed`, `an_unreadable_pins_file_leaves_the_epoch_pin_uncompared_and_says_so`, `bucket_run_trailer_reserved_bytes_are_checked` |

Not mutation-proven: the keyring GET sharing `Reader::fetch` (structural; the counters are private), the `gc_pass` name error in `evidence.rs` (unreachable through the listing), and the positive `bucket_live_race` path end to end (needs a FULL that raises `chain_floor` between two rounds, which the fixture cannot commit; covered by the unit tests of `verdict`, `settle` and `run_rounds`). `Sink` keeps at most 24 findings a code, so a settled race of thousands of objects counts 24.

## Second review fixes (N1 to N8)

| finding | held? | fix | mutant | test that turned red |
|---|---|---|---|---|
| N1 | yes | an earlier loss the last pass did not reproduce is dropped only when a complete last pass still names the object (it read it); the warning only with a live lease and an advanced tip; otherwise its original error | `n1_drop` (`Lost` dropped) | `a_regressed_tip_does_not_make_a_loss_vanish`, `settle_keeps_an_earlier_loss_as_its_error_when_nothing_explains_it`, `bucket_live_a_regressed_tip_does_not_make_the_loss_disappear` (end to end, via mutant `n2_gate`) |
| N2 | yes | the `has_race` gate is gone: `run_rounds` always settles the earlier rounds | `n2_gate` | `a_clean_last_pass_still_judges_the_rounds_before_it`, `a_regressed_tip_does_not_make_a_loss_vanish`, `bucket_live_a_regressed_tip_does_not_make_the_loss_disappear` |
| N3 | yes | `Pass::complete` (verified chain and complete walk); an incomplete last pass excuses and clears nothing | `n3_complete` | `an_incomplete_last_pass_excuses_and_clears_nothing`, `settle_keeps_an_earlier_loss_as_its_error_when_nothing_explains_it` |
| N4 | yes | the authority ends at the last `@` of the word, not at the first `/`; an `@` in a path over-redacts (fail closed) | `n4_slash` | `userinfo_of_a_url_in_a_message_is_removed` (the binary's backend messages are fixed sentences and echo no URL today, so the integration test, now with a `/` in the secret, only guards against one that starts to; it cannot show the redaction) |
| N5 | yes (no defect found: the parser reads what the writer writes) | evidence test over the objects a real `--repair --gc` wrote | `n5_idlen` | `bucket_evidence_of_the_real_gc_is_read_and_its_condemned_ids_are_leftovers` |
| N6 | yes | documented (fsck.md, a live volume); no final re-read | none | none |
| N7 | no | the format decoder and encoder both reject a run with zero blocks (`nblocks == 0`, `a run has at least one entry`), so the rule matches the format | none | none |
| N8 | yes | end-to-end tests park the second tip probe and commit or delete a tip commit between the rounds | see N1, N2 | `bucket_live_a_new_tip_between_rounds_clears_a_transient_404`, `bucket_live_a_regressed_tip_does_not_make_the_loss_disappear` |

M1 note: the decode and authentication failure of a commit below `chain_floor` is a finding, then the walk of the history stops (`commit_auth`, an error, when the commit is inside GC's retained set between gc_floor and chain_floor, as a lost root is; `commit_below_floor`, a warning, only for the unretained history below); it is never a silent `break`. The commits at or above `chain_floor` fail with `commit_auth` through the chain verifier.

## MinIO cell

MinIO is available on the test host (a pinned image run by `tools/minio.sh`, one container for this milestone, started and removed by this run). The cell `bucket_minio_map_walk_32gib` builds a 32 GiB volume with the real crates (524 288 mapped chunks, 700 distinct contents), puts it under a unique prefix, runs `check_bucket` and removes the objects. Result: 1 027 map nodes (1 024 leaves and the interior nodes) read by ranged GET, 5 segments and 1 pack footers, exit 0, **0.5 s** wall time for the whole check against a gate of 120 s. The figure is one run on loopback with one single-drive container; it shows the walk is request-bound at about half a millisecond a node there, not what a remote bucket costs. The cell is `#[ignore]` and prints `SKIPPED` without the `LUNIX_S3_TEST_*` variables.

## Known limits

- The check names a volume by uuid; there is no discovery of the volumes under a prefix.
- Index entries and `heat/`, `dicts/`, snapshots, readers and holds are not read.
- A stale hint of an older retained root is not judged (see above).
- `--deep` reads whole segments of the containers in use; with `--sample` the region is not hashed.
- The cache role checks an evicted segment against its sidecar footer only; its bytes are in the bucket (`fsck --bucket`).
- The `lunix fsck NAME --bucket` plumbing and the audit lines are M16; `import`'s warn-and-retry is M13's code and is not changed here.
- The lock gained one line the manifest of `lunix-sync` already implied (`lunix-destage` as a dev-dependency); it was missing from the lock on main.
