# Report: p2 M13 `import` (mount a volume from a bucket, attach reconcile)

## Header

- Milestone M13 `import`, branch `p2/import`. Plan: `02-p2-s3-backend.md`, section M13. Design note: `m13-import-design.md` revision 3 (lead), reviewed by Fable (`36-p2-import-design-fable.md`).
- Date 2026-12-10. All builds and tests `-j 4` on the shared test host through `tools/remote.sh`, no root. Nothing was compiled on a workstation. No host detail is recorded in this branch.
- Backends: the fault store (`FaultyStore` over `InMemory`) through the real `lunix_s3` client in every test. One MinIO cell (`import_minio`) ran on a throwaway container of the test host, removed afterwards.
- No new FREEZE item. The FZ2 keys (`tier`, `commit.unsynced_max`, `lease.ttl_ms`), the `.aside` suffix and the local-only names of the design are the signed ones.
- The first gate ran on the tree of `616e953b` (on top of `417c40d9`, the run F fixes). It was not valid for the tip: `a01f9c3c` changed a shared test fixture (`lunix-engine/tests/common/mod.rs`) after the first steps had run (Opus review S4). The fix round re-ran every step on its own tip, `27c15a8d`: see "CI (fix round)". The report commit adds this file only.

## What is built, run by run

| run | commits | what |
|---|---|---|
| lead | `35bf8def`, `edaf7424`, `bf9991c4`, `d414bc11` ownership additions; `46806d8b` FZ2 keys; `973cf334` iface lazy-index and remote-tier seams; `7950ad37`, `188851a8`, `19bae2ec`, `bd624f5d` dependencies; `59b1d893` set-aside files named `.aside` | L1 to L5 of the design |
| A index | `095032db` lazy manifest, `b59d84a6` `runs()` lists pending ids, `8cf67817` adopt a run, `95e1ceb6` absorb footers as a run, `0614d7cc` ensure pending, replace pending, staged bytes, finish | `lunix-index`: the lazy state (`pending`, `absorb`, `lazy`) in the manifest with no fallback hole, and the calls the warmer uses |
| B engine | `c0eb8e18` lazy recovery catches up local segments only, `adf593a3` the true-up counts staged bytes, `ebffcc02` GC refuses while lazy, `e349502c` typed stale-hint error and the tier-as-store seam, `45bfc9de`, `6e7c0b1e` | `lunix-engine` recovery branch, GC gate, `has_remote_tier` |
| C policy | `c5b9615e` request, errors, points; `63a3605c` volume, keyring and attach policy; `ffa638e4` chain and authority; `284f537a` policy tests; merged as `1196eb9f` | `import::{request,error,points,policy,chain,config,authority}` |
| D local | `78dfdc1a` build the directory, `3210630c` scratch lock, existing volume, registry port, `cd71c453` build tests, `a5afcc4b` crash tests | `import::{build,scratch,exists,registrar}` |
| E reconcile | `52bd4838` case table, `d680bd16` backlog and adopt, `6f10510f` offline steps and set aside, `59836ce8` the attach driver, `84fb4e1e` attach tests | `reconcile/**` |
| F warm | `77aaf86f` fetch the index runs, `4ae4e378` absorb segments in batches and finish, `7e692e47` warm tests, `b70eabf4` destage: the absorbed-hit rule | `import::warm`, the `lunix-destage` gate |
| G stack | `a01f9c3c` roundtrip over the real stack, `616e953b` MinIO and latency cells, this commit | `tests/import_roundtrip.rs`, `tests/import_minio.rs`, this report |
| fix round | after the Opus review (37) and the locking review (36, pass-on points): see "Fix round" | S1, S3, S5, S6, nits; absorb locking; late lower-epoch EPOCH; attach after a failed confirm; warmer `done` |

## Gate

| plan gate item | result | where |
|---|---|---|
| all tests green | green, counts in "CI" | CI section |
| oracle equality in 100 of 100 seeds (in process) | **green: 100 of 100 seeds in each of the 6 cells** (3 modes, 16 and 64 KiB chunks): write, publish, import, attach, warm, read the whole device and compare with an oracle, before and after the warm. Every written chunk is in the warmed index as a hint. | `import_roundtrip` |
| first I/O after attach of an imported volume on MinIO at most 30 s | **green: 0.04 s** (0.038 to 0.046 s over 20 runs at 8 GiB; the slowest cell, 256 MiB of data at 32 GiB, 0.28 s at worst), median of 3, at 8 and at 32 GiB of address space and 64 MiB of data | `import_minio` |
| independent of the size, ratio at most 1.5 (8 and 32 GiB of data) | **not met in M13** (bench map). Measured: the same data at 8 and 32 GiB of address space gives a first-I/O ratio of 0.89 to 1.13 and a second-attach ratio of 0.78 to 1.20 over 20 runs (real ratios, no floor; this is address-space independence only, so it is not the plan's gate). The data-size part is not measured by this pair, and with four times the data at 32 GiB the ratio is 3.1 to 6.6 (first I/O) and 5.1 to 6.2 or more (second attach): the bench `FlatMap` reads the whole map at the open, so the cell cannot show independence of the data. Carried to M16 and M17 with the production map (D-G4, carries). The lead signs the carry. | `import_minio` |
| first attach and second attach after `Complete` | both measured. The second attach finds the index `Complete`, needs no warm, and takes 0.02 s. | `import_minio` |
| crash points converge at every hit | green: every hit of every `reconcile.*` point over the real engine, three scenes, six cells (`reconcile_crash_points_converge_over_the_engine`); the import points by `import_crash` and `import_kill`; the warm points by `import_warm_kill` | tests |
| 20 repeats of every `import_*` target **green: 19 targets, 20 of 20 each** on `27c15a8d`. `import_minio` counts only with the MinIO variables set (20 of 20 with a throwaway container, no `SKIPPED` line); without them it skips and is not counted. | CI (fix round) |

Plan test names: `import_roundtrip` is in `tests/import_roundtrip.rs`. The other M13 names are in `import_policy`, `import_build`, `import_crash`, `import_reconcile_plan`, `import_reconcile`, `import_warm` and the index and engine tests of design section 13. No name was dropped.

### G1 over the real stack

- **Real:** the engine (writes, cuts, destage, map, recovery), the real codecs of each mode, the real `LsmIndex` (origin and importer), the tier (`TieredSegments`) over the fault store, `import`, the attach driver, the lease, the publisher, the warmer, `decide`.
- **Approximated:** the engine's commit and segment store is the testkit `MemStore` (the engine bench has no directory volume). The second host copies the imported directory's commits into it at the open, so the claimed EPOCH lives in the engine's store and not in the directory. The origin's publication is a harness (commits, sealed segments, packs and index runs put after each session), not the publisher. The journal is the testkit's. The map is the testkit `FlatMap`.
- **Cases added** (run E review S4 and S2, run F review NIT):
  - every hit of every reconcile point is killed and the volume attached again, for a stale host, a diverged host and a host whose older map packs another tenure deleted from the bucket;
  - every prefix of the window left by a crash in the window put;
  - the first attach in the `behind` state: no floor at import, the floor above the local tip after P1, case adopt, the engine opens behind and adopts;
  - `local_chain` and `recover` are given the same stores (sound, a hole, no FULL) and agree;
  - after `NotConverging`, `KeepStoreStale` and `Fenced` the host gives the lease up, and a second host acquires without a steal once the deadline has passed;
  - an absorbed hit over the real `LsmIndex` and the real destage path never lets destage drop a good new write for a damaged remote extent, in the three real modes (a damaged and a good extent).

### G2 figures

MinIO (throwaway container, encrypted volume, 16 KiB chunks, 256 KiB segments), median of 3 imports of the same bucket. The figures are those of the first gate run; the 20 runs of the fix round are in the same range (see the gate row):

| volume | data written | first attach | first read | warm | second attach |
|---|---|---|---|---|---|
| 8 GiB | 64 MiB | 0.039 s | 0.001 s | 0.22 s | 0.019 s |
| 32 GiB | 64 MiB | 0.040 s | 0.001 s | 0.21 s | 0.022 s |
| 32 GiB | 256 MiB | 0.137 s | 0.001 s | 0.20 s | 0.110 s |

Fault store with a request latency (`import_latency`, debug build, 1 GiB volume, attach plus a 1 MiB read):

| round trip | 8 MiB of data | 32 MiB of data |
|---|---|---|
| 0 ms | 0.005 s, 90 requests | 0.005 s, 114 requests |
| 20 ms | 1.9 s | 2.4 s |
| 100 ms | 9.1 s | 11.5 s |

Of the requests, 64 are the 1 MiB read (one ranged GET per chunk), 14 are the window's commits, and the map packs are 9 or 33 (D-G4). No other request depends on the data. There is no pricing.

## CI (first gate, superseded)

The first gate ran before `a01f9c3c`'s fixture change reached every step, so it does not stand for the tip (review S4). It is kept for the counts. `tools/ci.sh` was split into its steps and each was run on its own on the tip, with the workspace tests per crate. Every step is green. Passed tests per crate (`cargo test -p`, debug): `lunix-cache` 390, `lunix-cli` 100, `lunix-crypto` 101, `lunixd` 72 (1 ignored), `lunix-destage` 68 (4), `lunix-engine` 394, `lunix-format` 170, `lunix-fsck` 123, `lunix-gc` 252 (3), `lunix-iface` 135 (1), `lunix-index` 93 (1), `lunix-journal` 121, `lunix-map` 48 (1), `lunix-model` 11 (23), `lunix-overlay` 30 (1), `lunix-s3` 73 (8), `lunix-s3fault` 55, `lunix-space` 162 (1), `lunix-store` 116, `lunix-sync` 457 (1), `lunix-testkit` 229, `lunix-ublk` 76 (7). No failure in any count.

Feature steps, passed tests: iface 139, store 118, journal 11, destage 70, engine 394 and `commit_space` 6, cache 398, ublk 76, index kill tests 22, sync kill tests 6 (`import_kill`, `import_reconcile_kill`, `import_warm_kill`), `lunixd` with `testsupport` in release 87, `stack_ring_recover` 2, `stack_pgrace` 1. `fmt`, `clippy --workspace --all-targets -D warnings` and every crashpoints clippy line are clean. The tool tests, the `allow_floor_reset` check, the `size` override check, `check-seams`, `check-features` and `check-ownership` (`LUNIX_M=import`, 84 changed paths) pass. There was no ownership refusal.

20 repeats of every `import_*` target, 20 of 20 green each, no red run: `lunix-destage` `import_absorbed`; `lunix-engine` `import_recover`; `lunix-fsck` `import_rebuild`; `lunix-index` `import_contract`, `import_crash`, `import_lazy`, `import_trailer`; `lunix-sync` `import_build`, `import_crash`, `import_kill`, `import_minio`, `import_policy`, `import_reconcile`, `import_reconcile_kill`, `import_reconcile_plan`, `import_roundtrip`, `import_stack`, `import_warm`, `import_warm_kill`.

Notes on the run of the gate: the first `clippy` step failed on a field the run F fix removed from `WarmDeps` (`index_dir`); the field was dropped from the test fixture (squashed into `a01f9c3c`) and the step passed. The `stack_pgrace` step shows a shell status from a text line of the split script, after the test itself passed. The `debug/incremental` directory of the build tree was removed once between steps to stay under the disk guard.

## CI (fix round, tip `27c15a8d`)

Every step of `tools/ci.sh` was run on the fix tip (the host copy is the worktree at `27c15a8d`, clean), with `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0` for the disk budget. Honest course of the run:

1. First run: `clippy --workspace --all-targets -D warnings` was **red** on my new test hook of `lunix-index` (`clippy::type_complexity`). Fixed in `27c15a8d` (a type alias). The run was stopped there.
2. Second run, on `27c15a8d`: steps up to `lunix-engine` crashpoints, `commit_space` green. The `lunix-cache` crashpoints step was **red once**: `evict_door_crash::a_kill_at_any_evict_point_leaves_a_volume_that_is_right` panicked at `evict_door_crash.rs:240` ("Integrity/65536 evict.after_unlink:3 (after going on): 0000000000000001 is not local and has no record"). Then the host's size guard (it removes the build tree above 30 GiB) removed the tree during the `lunix-ublk` step, so that step, and the index and sync steps after it, failed on missing build files, not on tests. I stopped that run.
3. Third run: the steps from `lunix-cache` on, with the build tree removed between steps above 20 GiB. All green, the `lunix-cache` step included. After it, `evict_door_crash` alone passed 12 of 12 times. The red of step 2 is **not reproduced and not explained**: this round touches no `lunix-cache` file, and the test is a kill sweep on its own temp directory. It needs a triage by the lead (it may be older than this branch).

Results (passed tests, no failure in any green step): tool tests, `fmt` and the workspace `clippy` clean; `cargo test --workspace` 3282 passed, 52 ignored; iface 139, store 118, journal 11, destage 70, engine 394, `commit_space` 6, cache 398, ublk 76, index kill tests 22, sync kill tests 6 (`import_kill`, `import_reconcile_kill`, `import_warm_kill`); crashpoints clippy of gc, the crypto lint, the `allow_floor_reset` and `size` checks, `check-seams`, `check-features` pass; `lunixd` startup with crashpoints 2, `lunixd` with `testsupport` in release 87 (2 ignored), `stack_ring_recover` 2, `stack_pgrace` 1; `check-ownership` (`LUNIX_M=import`, 80 changed paths) ok.

20 repeats of every `import_*` target, 20 of 20 green each, no red run, on `27c15a8d`: `lunix-destage` `import_absorbed`; `lunix-engine` `import_recover`; `lunix-fsck` `import_rebuild`; `lunix-index` `import_contract`, `import_crash` (crashpoints), `import_lazy`, `import_trailer`; `lunix-sync` `import_build`, `import_crash`, `import_kill` (crashpoints), `import_policy`, `import_reconcile`, `import_reconcile_kill` (crashpoints), `import_reconcile_plan`, `import_roundtrip`, `import_stack`, `import_warm`, `import_warm_kill` (crashpoints). `import_minio` ran 20 of 20 with `LUNIX_S3_TEST_*` set against a throwaway MinIO container (no `SKIPPED` line in any run); the container and its data were removed afterwards. Without the variables it passes by skipping, and the earlier "20 of 20" did not say which it was.

## Fix round (reviews 37 and the locking review 36)

| item | what it became | commit |
|---|---|---|
| Opus S1 | the five dead engine copies in `import/` are deleted; the live `SealStamp` forwards `has_remote_tier`; `seal_stamp_forwards_the_cache_seams` asserts it and fails without the forward | `72eb8d9d`, `f12d235d` |
| Opus S2 | round 2: wrappers must define the seams in `check-seams` (commit held back, see Carries). Round 1: not done, the fix needed paths `import` does not own (`tools/check-seams.sh`, `tools/tests/**`, `crates/lunix-store/src/container.rs`, `crates/lunix-gc/src/mark.rs`, `crates/lunix-gc/src/tests/{scale,sim,scenarios}.rs`, `crates/lunix-iface/tests/trivial/{index,store}.rs`, and more test doubles in `lunix-cache`, `lunix-destage`, `lunixd`). Granted in `d04c709d` | |
| Opus S3 | the 50 ms floor is gone, the real ratios are printed; the gate row says "not met"; carry added | `1a1be37c` |
| Opus S4 | the full gate was re-run on the fix tip (CI section) | |
| Opus S5 | `import_lazy_writes_roundtrip`: write while lazy, 12 cuts (merge happens), publish, import on a third host, oracle and `Hinted` hits | `bab0bc1f` |
| Opus S6 | this report | this commit |
| N1 | `halt_index` maps `NoSpace` to `Retry::Space` | `ea6fb49d` |
| N2 | the absorb error names the constant | `a315b39d`, `267617e6` |
| N3 | error texts of `Busy`, `Publish`, `Lease`, `Claim`, `Point` no longer repeat their source | `8cc8a35b` |
| N4 | the confirm error is kept as `ReconcileError::Confirm` (with the locking review NIT 2) | `724e4254` |
| N5 | `ReconcileError::Authority` renamed `Config` | `0695ba7f` |
| N6 | the test asserts the counter's delta; the counter stays process-wide (the counter slots are a frozen layout) | `af922953` |
| N7 | **skipped**: absorbing inside `catch_up_local`'s footer callback would re-enter the index under its own lock; the set is the segments evicted since the last persist | |
| N8 | **skipped**: the items are used by integration tests (separate crates) or sit in public signatures; M16 will consume them | |
| N9 | carried (below) | |
| N10 | `RealHost::warm_to_end` (bounded) replaces `wait` in the roundtrip and MinIO cells | `c0c084db` |
| N11, N12 | doc comments | `523a9a1a` |
| Locking S1 | `absorb` keeps `committed` for its whole body (comment at the code); `absorb_and_persist_keep_the_newer_segment` fails if it is dropped between the keep pass and the swap | `e4d1d267` |
| Locking S2 | the keep pass looks up on a snapshot, no `inner` guard held; `absorb_lookups_do_not_hold_the_inner_guard` fails if a read guard is held | `e4d1d267` |
| Locking S3 | the claim may not adopt: the driver wraps the engine's control commits and refuses `adopt` during the claim, which ends the claim before anything of ours is written; the driver goes back to P3. `attach_survives_a_late_lower_epoch_epoch` fails without it ("the publisher refused or failed") | `724e4254` |
| Locking S4 | claim points threaded through both test hosts; `attach_after_a_failed_confirm_converges` over the real engine for `epoch.after_local_write`, `epoch.after_floor` and a refused confirmation, then a re-attach from the same directory and from a second host | `f457745c` |
| Locking NIT 2 | the landed EPOCH is logged; a refused confirmation is `Confirm`, not `Fenced(Claiming)` (a latched fence stays `Fenced`) | `724e4254` |
| Locking NIT 3 | `Todo.done` documented as a per-thread cache, cleared when `finish_lazy` retries; `warm_restart_reads_superseded_footers_once` | `3b7abbc1` |

Mutation evidence (temporary, not committed):

| guard | mutation | test that turned red |
|---|---|---|
| S1 forward | the `has_remote_tier` forward removed from `SealStamp` | `seal_stamp_forwards_the_cache_seams`: "the stamped store must report the tier of the store it wraps" |
| S5 F1 | the cut's `index_packs` made from the installed runs only (pending ids filtered out in `coord.rs`) | `import_lazy_writes_roundtrip`: "FULL 12 names the pending run ...: []" |
| Locking S1 | `committed` dropped between the keep pass and the swap | `absorb_and_persist_keep_the_newer_segment`: "persist finished while absorb held `committed`" |
| Locking S2 | an `inner` read guard held across the keep pass | `absorb_lookups_do_not_hold_the_inner_guard`: "an insert and a read were stopped" |
| Locking S3 | `adopt` passed through again | `attach_survives_a_late_lower_epoch_epoch`: "the attach fails after the late EPOCH" |

Two notes. The S4 tests, and the warmer test, are coverage and pass on the code before the round too. The S5 test first tried a mutation of `LsmIndex::runs` itself; that broke the attach (the lost-state check), so the mutation above is at the cut.

The late lower-epoch EPOCH is handled by `EpochClaim` mode `Occupants::Reconcile` (`a7c35e89`, `d6bc804d`), used by the driver (`d9478ae3`); `claim_epoch_reconcile_mode_hands_back_a_lower_epoch_occupant` tests the mode at claim level. Mutations: `Occupants::Adopt` in the driver turns `attach_survives_a_late_lower_epoch_epoch` red; the mode ignored in `claim.rs` turns the claim-level test red.

## Review rounds, and where each item landed

| round | items | landed |
|---|---|---|
| Fable on the design | M1 to M5, S1 to S11, N1 to N9, then R1 to R3 and rulings 1 to 3 | design section 19 of revision 3 |
| Fable on A and B | S5 (fsck rebuild refusal), S7 (destage half of the absorbed-hit rule), the lazy read keeps `Corrupt`, recovery 5a at the floor, absorb skips against runs only, merge window above pending ids, staged run bytes, rebuild refuses while lost | `5aee388f`, `b70eabf4`, `b16d002c`, `9ad43118`, `499d4301`, `fc04d512`, `1ee7a94c`, `f1c2a7e7`, `9445d7f2`, `5d36811e`; `bcdd3d42` edited only the dead copy `import/coord.rs`, so it had no effect: the live `SealStamp` forward is `f12d235d` |
| Opus and Fable on D | S1, S2, S5, nits; tests for S1 to S5; process-kill test of the import points (S4) | `6abd2a1e`, `c55fb874`, `866c697b` |
| Fable on E | M1 (repair the local chain, never discard on damage), S1, S2 (contract, G1), S3 (audit line), S5, then R1 and R2 (a lost base of a backlog) | `d687a104`, `da1400a8`, `089ad1d0`; the S4 and S2 tests are in G1 |
| Fable on F | S1 (warmer window), S2 (stop and fence per range), S3 (leftover run copy), R1; NIT (destage over `LsmIndex`) | `417c40d9`; the NIT is in G1 |
| Opus on the branch (37), locking pass-on points (36) | see "Fix round" | fix round commits |

## Deviations

From the plan text: D1 to D17 of the design, section 15, are built as written. No run reported a change to D1 to D15. D4 matters most: the decision is made before the engine opens, from the commit stores only.

Run deviations:

- **D-G1** The origin host's publication in G1 is a harness, not the publisher (the publisher is tested by M7 and E5).
- **D-G2** The second host's engine runs over the testkit store, not a `LocalVolume`.
- **D-G3** The engine test bench shares its engine through `EngineBox` (`Running.engine` derefs to the engine; `abandon` needs the last handle), so the driver can hold the engine while the host keeps the queues. The bench gained `index_override` for the real `LsmIndex`. The policy and attach fixtures gained `World::on_backend` and `DiskHost` on a real bucket for G2.
- **D-G4** The plan's gate "independent of data size (8 and 32 GiB, ratio at most 1.5)" is **not met in M13**. The MinIO data is 64 and 256 MiB at 8 and 32 GiB of address space, not 8 and 32 GiB of data: the disk budget of the host is 40 GiB and the bench holds the origin in memory. The asserted pair holds the data equal, so it shows independence of the address space only (ratios 0.89 to 1.13 over 20 runs, printed without a floor; the earlier 1.00 came from a 50 ms floor that made any pair of small times equal). The first I/O grows with the data (about 0.04 s to 0.15 s for four times the data, ratio 3.1 to 6.6, not asserted). The bench map is the testkit `FlatMap`, which reads every node of the map at the open, and the fixture keeps every commit (no GC retention). The production map (radix over `TieredPacks`, bounded window) has not been measured at all; it is M16's wiring. Carried to M16 and M17, which the lead signs (see Carries). A linear reading of 0.14 s at 256 MiB gives about 18 s at 32 GiB of data: inside 30 s, unmeasured.
- **D-G5** `import_minio` prints `SKIPPED import_minio` and returns without the `LUNIX_S3_TEST_*` variables, and passes. A run without the variables does not count toward "20 of 20"; the fix round ran it 20 times with the variables set. M17 must assert that it ran.
- **D-G7** `import_op_budget` allows up to two GETs per window commit (`get_commits <= 2 * 4`), not the plan's "at most 6 + window commits + one LIST" GETs. D9 covers only the second LIST. The double read is M5's `discover_and_verify`: the chain walk reads the tip's ancestors and the window fetch reads them again (the shared cache holds only the newest). It is not M13 code, and it is a deviation from the plan's number.
- **D-G8** The plan's "Not to touch: the engine beyond the named step; `lunix-store`" is crossed, by lead approval (L1 and L5): `lunix-engine` `gc.rs`, `read.rs`, `coord.rs` and `recover.rs`, and `lunix-store` `commits.rs` (the set-aside files named `.aside`), with `lunix-format`, `lunix-fsck`, `lunix-cache` `tier/mod.rs` and `lunix-destage` additions listed in `tools/ownership.toml`.
- **D-G9** The test named `import_index_lazy` checks the lazy state and the HEAD total only. The plan's other parts of that item (dedup after completion, GC after completion, the oracle) are in `gc_runs_after_finish`, `import_roundtrip` and `import_lazy_writes_roundtrip`. The name is not the whole item.
- **D-G10** `EpochClaim` has a mode `Occupants::Reconcile` (default `Adopt`): a lower-epoch EPOCH or CONFIG in the slot is handed back as `NeedsReconcile`, adopting nothing. The attach driver claims in this mode and goes back to P3 (round 2 of the fix round; an earlier driver-side wrapper of `adopt` was replaced).
- **D-G6** `import_latency` lets the map packs and the window's commits vary with the history of the volume; every other request count is held equal (segments within one hedge).

## M14 requirements

1. No remote delete of a segment that a retained FULL's map hints into, until the importer's warm has ended (S2, the stale-hint rule).
2. The FZ9 cross-epoch dedup gate, and the drop of gone segments: M14 records a `dropped` segment only on its own evidence, an authenticated 404 of the object, never from a LIST alone (a dropped segment is hidden from `get_by_prefix`, and a full merge purges its entries for good).
3. A bucket run is not trusted for the delete-time invariant until an authenticated footer shows the id (G11).
4. A FULL's `index_packs` are in the bucket and need not all be local: a note for `on-disk-formats` section 10, not a format change.
5. F1: a FULL's `index_packs` comes from `index.runs()`, which reports pending ids; M14 must not read the local runs instead.
6. F6: the tier's first `list()` is a whole-prefix LIST and `mark_remote` has no caller. The first caller is GC or M14.
7. The delete-time invariant needs `IndexMode::Complete`. GC refuses while lazy, and M14 keeps that gate.

## Carries

For M16:

- The `AttachHost` must stop the renewer and release the lease on an `Err` of `attach`. G1 tests it on a test host, not on the daemon.
- The daemon wires the tier as the engine's segment and map store (F7).
- The FZ2 keys in `volume.json`.
- `lunixd` RSS with the lazy index and the warmer.

Other carries:

- `lunix-sync` tests use unbounded virtual-time pumps (`flip.rs:536`, `world.rs:67` and `:109`).
- `backendadd_switch` failed once and was not reproduced in 200 runs.
- `publish_commit::object_exists_wrong_size_stops` timed out once at 60 s in a full `lunix-sync` run and passed 3 of 3 alone. It passed in the gate run.
- `tools/remote.sh fmt` does not pull back `tests/import_*.rs` (its glob has no directory prefix). Those files were formatted on the host and copied with `remote.sh pull`.
- N3: manifests from before run A read as damaged. Lunix is WIP and keeps no compatibility.
- The five dead engine copies in `lunix-sync/src/import/` were deleted (`72eb8d9d`).
- N9: `with_clock_kick` (`lunix-engine/tests/async_common/stack.rs`) waits 5 ms of real time with sleepers before it moves virtual time. That narrows the race and keeps it: on a loaded host the publisher's real work can take longer. Add it to the carry on unbounded virtual-time pumps.
- M17 runs 8 and 32 GiB of address space at 1x and 4x the data with the production map and the retention policy, and asserts a ratio of at most 1.5 across the data (the plan's size gate; D-G4). In M13, `import_latency` can then assert that the map requests of the first read stay within the map's depth.
- Opus S2: `tools/check-seams.sh` now requires `has_remote_tier` of every `SegmentStore` impl that forwards `.list_local()` and `mode` and `lost_state` of every `ChunkIndex` impl that forwards `.iter_entries(` (leaf impls keep the defaults), with tool tests. On the tree it finds one wrapper that does not forward: the test double `Failing` in `crates/lunix-gc/src/mark.rs:2532` (`lunix-gc`, not owned). Until that file gets the one-line forward, the check is red on the tree, so the check commit is held back unpushed.
- The cut waits behind an `absorb` batch and any merge it starts: one batch plus the merge, with the coordinator lock held. Carry to the performance milestone: merge off the lock with a generation check before the swap, and a test that a cut during a merge of a large run finishes within a stated bound.
- `lunix-cache` `evict_door_crash` failed once in the gate (CI section) and was not reproduced in 13 further runs.
