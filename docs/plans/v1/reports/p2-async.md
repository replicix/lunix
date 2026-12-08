# Report: p2 M8 `asyncmode` (the engine runs async: epoch, T/B/B_max, fence, floor)

## Header

- Milestone M8 `asyncmode`, branch `p2/async` on `main` 2b40576f (M2-M7 and the M7 follow-up merged), six runs A to F of Sonnet coders,
  15 work commits plus the `deps:` commits (see "Commits"). Design: `m8-async-design.md` of the lead's directory (section 15 is the stage 2
  amendment of Fable 23 and the lead's rulings and wins over sections 1-14), reviewed by Fable 23 before code (6 MUST, 11 SHOULD, 8 NIT,
  all taken or placed in the lists below).
- Date 2026-12-07 to 2026-12-08. rustc 1.98, builds `-j 4` on the shared test host through `tools/remote.sh`, no root. Nothing was compiled on a
  workstation. fio, MinIO and provider cells are not part of M8.
- Backends the tests ran against: the fault store (`FaultyStore` over `InMemory`) through the real blocking `lunix_s3::Backend`; the real
  lease (`Authority`) and `Publisher` on one `ManualClock` shared with the engine and the gate. The engine's own fakes are the testkit's
  (`MemStore`, `MemJournal`, `MemIndex`, `MemSpace`), plus the real `lunix-space` gate in the B_max tests.
- Gate: see "Gates". The phase 1 gate commands are `tools/ci.sh` (fmt, clippy `-D warnings`, `cargo test --workspace` which runs the phase 1
  engine, GC, journal, store and `lunixd` stack suites, the `crashpoints` and `testsupport` variants, the feature-edge check and the ownership
  check); nothing in phase 1 changed status.

## What is built

| item (plan 02 M8) | what | where |
|---|---|---|
| 1 epoch in every FULL and id | `Coord` reads `AuthorityState::epoch()`; a cut under an epoch below the chain tip's writes nothing; `ids.observe((epoch << 40) \| 1)` at open and when an own EPOCH is installed (S-3); `OpenError::EpochExhausted` at 2^24 - 1; `OpenError::StaleEpoch` (S-4: below the chain tip's epoch, and with a backend not above it; judged after `BackendWithoutAuthority`, review N-1); a cut refuses an authority epoch **above** the chain tip's (review S-3: a FULL of epoch `e` needs an EPOCH of `e` below it; the fence state keeps `Claiming` out, this is the belt) | `coord.rs`, `recover.rs`, `control.rs`, `error.rs` |
| 2 observer | `CommitObserver::committed` after C6 and the release of the journal charge, before C7 (D4), then the crash point `engine.c6.after_observe` (the only new crash point, D7) | `coord.rs`, `lib.rs` |
| 3 `chain_floor` over non-FULL commits | the tip model: `chain_tip` (newest commit of any kind) beside the newest FULL; `chain_floor` = the older of the last `retain_last` FULLs (`lunix_iface::chain::expected_chain_floor`, shared with fsck), maxed with the parent FULL's; DELTA/TRANSFER above the newest FULL are refused (`UnsupportedCommit`) | `coord.rs`, `recover.rs`, `lunix-iface/src/chain.rs`, `lunix-fsck/src/chain.rs` |
| 4 the floor | `FloorMode` from the authority epoch: with a lease C7 and recover step 7 raise nothing, the attach and the publisher do (FZ6); `OpenError::BackendWithoutAuthority` when the newest CONFIG names a backend and no lease exists; P5 stops fatally on a floor above the commit it confirmed (N-7, in `lunix-sync`) | `coord.rs`, `recover.rs`, `lunix-sync/src/publish/{mod,account}.rs` |
| 5 fencing | `Inner::admission()` on the monotonic clock and `fence()`: writes park in `Claiming` and `Fencing` (no `write_seq`, no deadline, M-5 re-base), `EROFS` in `Fenced`, no cut in `Claiming` or `Fenced` (`CommitOutcome::{Fenced, Claiming, Held}`, M-3), local GC inert while `Claiming` (S-1), `Engine::evict_or_compact_ok()`, `Engine::waker()` | `queue.rs`, `coord.rs`, `gc.rs`, `engine.rs` |
| 6 control commits | `impl ControlCommits for Engine`: `hold` (a flag under the coordinator mutex, D1), `seal`, `install`, `adopt`, the start-held open and `take_initial_hold`, the open **behind** the rollback floor (M-1: only `adopt` until the chain reaches the floor, `Fork` on a hash mismatch), `Engine::abandon(hold)` (M-2), no checkpoint write at install (N-2), the seal memory (N-8); `install` of an own EPOCH refuses a volume opened without a pressure source or with `unsynced_max() == 0` (review S-4); a fork found by `adopt` (hash mismatch at the floor's height, or a commit that does not link while behind) is one value, `FORK_REFUSED` / `is_fork` (review S-5) | `control.rs`, `recover.rs`, `config.rs` |
| 7 `B_max`, `T`/`B` | the gate half in `lunix-space`: `Stalled` waiters without a deadline, the third pace input from the drain rate, holes parked only by the stall (S-6, `ReserveClass::Hole`), the M-5 re-base; the engine half: `EngineDeps.pressure` registered with the gate (M-6: `OpenError::BackendWithoutPressure`), `admitted() = ledger JournalReserved + covered_bytes` with no counter (M-4), `Engine::async_status()`, `admitted_view()` | `lunix-space/src/{gate,ledger,lib}.rs`, `pressure.rs`, `engine.rs` |
| 8 mode switch | `SyncMode` (4 variants), `EngineConfig::mode` checked against the authority at open (`OpenError::Unsupported`), `Engine::mode()` follows the lease live, `switch_mode` | `config.rs`, `engine.rs`, `error.rs` |
| 9 detach with release | `Engine::detach_async(&dyn DetachLink, DetachOptions) -> DetachOutcome`: `Held`, `Claiming` and a `Fenced` lease are answered **before anything is closed** (review S2); then GC is closed, ring waits are bounded, the **write path is latched** (no `write_seq` after it: new writes and writes the gate grants later park; Fable M-1), final forced FULLs are cut **until a FULL covers `Journal::last_issued`** (bounded by the publish bound and by progress), `drain` within the bound, and a last look under the coordinator mutex, kept across `release`, that the chain tip is the final FULL and nothing is charged to the journal; `Released` only then. `LeftToExpire` gained `JournalNotCovered` and `TipMoved`; `Fenced` carries the final FULL it cut, if any (review S3) | `detach.rs`, `engine.rs`, `queue.rs` |
| 10 GC pins | nothing to change in `lunix-index` (D3: the collector is the only caller of `delete_run`, now a grep test); the publisher's `Unpublished` roots reach the real collector through `PinUnion` | tests |
| 11 open with a lease | the attach order documented on `Engine::open` and run end to end by `tests/async_common/stack.rs` | `recover.rs`, tests |
| 12 the newest CONFIG survives locally | `TipInfo::newest_config`: the engine finds the newest CONFIG at open (window, then the store below it; a commit that does not open ends the open), moves it at `install`/`adopt`, and passes its slot; the collector keeps that commit (`Keep::NewestConfig`) and opens nothing (S-5, D2); offline fsck computes the same for its view | `recover.rs`, `coord.rs`, `control.rs`, `gc.rs`, `lunix-gc/src/collector.rs`, `lunix-iface/src/gc.rs`, `lunix-fsck/src/gc.rs` |

Carry items of the earlier runs, closed in run F:

- **(a)** the full volume's window turn counted `commit_seq` slots between the discard's FULL and the tip; it now counts FULLs cut since the open
  (`FullState::{fulls, hole_full}`), so control commits do not shorten the turn.
- **(b)** N-1: the reference table's offers go by `keep_floor` (`since <= keep_floor`, computed from the view by the collector's own rule), not
  by `2 x (retain_last - 1)` slots.
- **(c)** fsck accepts an EPOCH or CONFIG at the chain tip (walks down to the newest FULL; DELTA/TRANSFER or no FULL stay `tip_not_full`);
  `Facts::tip` keeps the chain tip (the floor and the report) and the FULL beside it.
- the contract test `install_survives_a_restart` restarts at the next tenure, as a real restart must (S-4); the real engine runs it with the rest
  of the suite (its private copy is gone), the trivial fake of `lunix-iface` still passes. `lunix-sync`'s `FakeEngine` implements `ControlCommits`
  but has no `ControlFixture`: the suite never ran on it (list for M13).
- `queue.rs` top-of-file doc names `ReserveClass::Hole`; the `created_at` map behind `rpo_age_ms` has a pruning test (`Engine::created_at_len`,
  doc-hidden); the `async_model` floor probe is scoped to after `begin` (S-11) and a directed test shows why.

## The bound

`unsynced <= B_max + queues x record`. The gate judges the engine's derived figure, which lags the ledger by the records granted and not
yet appended (one per queue), so a 4-queue volume overshoots by up to four records. Measured with 256 KiB writes (record 262 208 bytes), `B_max` 4 194 304:
**4 719 744 bytes** unsynced at the stall, +525 440 = 2.0 records, against the bound of 4 records (+1 048 832). The number is the same
with the stand-in publisher (`bmax_throttle_end_to_end`) and with the real publisher on the fault store
(`bmax_throttle_with_the_real_publisher`), where the publisher's own `unsynced` figure equals the engine's at the stall.

## Gates

`tools/ci.sh` after run G (the review fixes), run **step by step** on the host with the target directory removed between the large steps (the single script grew
`target/` past the 40 GiB budget last time), on the pushed tip (the tree differs from it only in this report's CI line): every step green. Over the whole log 3355 test cases
passed, 0 failed, 66 ignored: the `cargo test --workspace` step 299 binaries, 2492 passed, 0 failed, 52 ignored; the `crashpoints` and `testsupport` steps (iface 133, store 109,
journal 11, destage 63, engine 369 + `commit_space` 6, ublk 76, index 10, `lunixd` startup 2), the `lunixd` stack steps in release (81 + 2 + 1). The tool tests, fmt, clippy
`-D warnings` (workspace, all targets, and each feature step), the feature-edge check, the two greps and `check-ownership` (git mode, `LUNIX_BRANCH=p2/asyncmode`:
`asyncmode ok (74 changed paths)`, no line removed from `tools/ownership.toml`) all passed.

| test | rule | result |
|---|---|---|
| `async_roundtrip` (3 crypto modes x 2 chunk sizes) | writes, flushes, cuts and a discard published; `detach_async` publishes the final FULL then releases (the lease says `released`); the chain verified through M5's `verify`, every object downloaded into a fresh store, the engine opened on it: device == oracle | pass, 6 runs |
| `the_published_cut_covers_every_write_within_the_rpo_bound` (RPO) | each write's own `write_seq` is covered by a FULL published on the bucket (read back) within `T` (5 s) + 3 PUT round trips (3 x 250 ms) of **virtual** time, the cut made by the `T` timer of the background coordinator, never by the test; `the_rpo_check_fails_without_the_timer` is the negative control (the same run with the timer off must fail) | pass, 12 writes |
| `stack_model_async_{encrypted,integrity,plain}_{16k,64k}` | random {write, discard, flush, cut, publish step, partition on/off, crash + restart at a higher epoch}; the imported bucket chain is the oracle at a cut between the last published and the last cut after every publish step, restart and at the end; probes (below) | 6 x 300 = **1800 cases**, no counterexample (twice the gate's 900); every cell restarted with a backlog and partitioned (asserted; the partition count is of partitions that really began, review S9) |
| probes of the model | floor <= authority tip (after `begin`); `unsynced == T - covered(published)` **exactly** (P5 takes the edge at P5 time, S-7); `T - covered(local tip)` equals the space gate's `JournalReserved`, read from its ledger inside its mutex (M-4, review M3: the engine's own counter is no longer the comparand); the publisher's pins == the FULLs above the authority tip | exact at every quiescent point |
| `detach_release_published_then_released` (3 modes) | from the bucket's op log: the final FULL's PUT is applied before the one lease write after it, which is the release; the bucket chain alone holds the last write | pass |
| `detach_timeout_leaves_lease`, `detach_while_stalled`, `detach_under_a_hold_is_held_and_sends_nothing`, `detach_while_claiming_sends_nothing`, `detach_fenced_is_local`, `detach_no_wait`, `detach_publication_failure_leaves_lease`, `detach_release_failure_leaves_lease`, `detach_fenced_during_the_drain_is_fenced` | the outcomes of the detach | pass |
| `bmax_throttle_end_to_end`, `bmax_paced_band_engine`, `stalled_fua_write_waits`, `ring_full_give_back_under_a_partition_leaks_nothing`, `a_stall_is_not_counted_towards_the_ring_deadline`, `a_discard_waits_for_the_stall_and_for_nothing_else`, `stalled_then_fenced_gets_erofs`, `open_refuses_a_backend_without_a_pressure_source`, `the_async_status_reports_the_figures` | G2 | pass |
| `bmax_throttle_with_the_real_publisher` | the same partition with the real publisher: writers stall, none fails, a heal publishes, the imported chain is the oracle | pass |
| `fence_parks_then_readonly`, `claiming_and_fencing_park_and_live_resumes`, `a_fence_park_is_not_counted_towards_the_ring_deadline`, `no_cut_in_fenced`, `fenced_flush_is_local`, `local_gc_is_inert_while_claiming` | item 5 (virtual clock, exact times) | pass |
| `chain_floor_with_epoch_and_config_commits`, `floor_at_publication_with_backend`, `floor_at_commit_unchanged_without_backend`, `restart_after_publication_lag_is_not_rollback`, `a_backend_config_*` | items 3 and 4 | pass |
| `fenced_host_reattach_after_steal_is_not_rollback` | real lease and publisher: the thief's EPOCH takes the slot of the host's unpublished FULL, the 412 fences it, the floor stays at the last published tip, R4 passes at the reattach (`FloorOutcome::Passed`) | 3 modes |
| `ids_carry_epoch_after_every_crash_point` | every engine crash point (`CRASH_POINTS` + `engine.c6.after_observe`), hits first, middle, last, 2 chunk sizes, a counting run asserts each point is hit | pass |
| `control_commit_under_load` + the 30 tests of `async_control.rs` | an EPOCH appended while 4 queues write: no write lost, map and journal untouched; the contract suite on the real engine; M-1, M-2, S-2, S-3, N-2, N-8 | pass |
| `attach_*`, `a_raced_attach_with_the_real_publisher_reopens_clean` | the attach driver; a real 412 from the fault store gives `PublishError::Raced`, the engine is abandoned with its hold alive, the local FULL is set aside and the journal discarded, the restart adopts the commit that took the slot, claims above it, publishes and the import is clean | 3 modes |
| `unpublished_pin_with_real_gc`, `index_run_of_unpublished_full_survives` | real collector, real publisher: 12 unpublished FULLs keep their segments and commit files through a partition and `retain_last = 2`; reclaimed after the publication; the runs they name are on the bucket | 3 modes |
| `local_config_survives_churn_then_restart_finds_backend` | 40 FULLs with the real collector: the CONFIG file stays, a restart finds the backend; the control run (an EPOCH there) does not | pass |
| `the_collector_and_the_tip_repair_are_the_only_commit_deleters`, `the_collector_is_the_only_index_run_deleter` | source greps (S-5, D3) | pass |
| `the_window_turn_counts_fulls_not_commit_seq_slots`, `offers_follow_keep_floor_with_control_commits_between_fulls`, `the_created_at_map_is_pruned_to_the_unpublished_commits` | carry (a), N-1, `rpo_age_ms` | pass |
| `detach_cuts_until_the_journal_is_covered` (3 modes), `detach_with_stalled_writers_never_releases_a_missing_write`, `detach_that_cannot_cover_the_journal_leaves_the_lease`, `detach_does_not_release_when_the_chain_moved_after_the_final_cut`, `detach_latches_the_write_path` | Fable M-1 both doors, the loop bound, the last look, the latch. The first two run the real publisher and lease on the fault store with one FULL per map leaf (`max_leaves_per_cut = 1`) and with four writers stalled at `B_max` while the bucket heals during the drain; the bucket chain, imported, holds every acknowledged write and no other | pass |
| `stalled_then_fenced_gets_erofs_without_a_waker`, `a_flapping_stall_still_rebases_the_waits` | review S-1 (the ring timer wakes both stalled queues, no waker), S-2 (the level is up again at every look; the grant is the edge) | pass |
| `a_request_after_the_stall_ends_is_not_parked_behind_waiters_that_fit` | Opus S1 | pass |
| `a_cut_above_the_chains_epoch_is_refused`, `an_own_epoch_is_refused_without_a_capped_pressure_source`, `attach_behind_with_an_unlinked_commit_is_the_same_fork`, `the_floor_repairs_refuse_when_the_newest_config_names_a_backend` | S-3, S-4, S-5, S-6 | pass |
| `an_edge_that_arrives_after_the_scan_still_clears_the_figure_at_p5` | S-7 (`lunix-sync`): over the cap, nothing left to cut, the figure is 0 and no stall remains after P5 | pass |
| `a_local_volume_keeps_no_created_at_map`, `rpo_age_survives_a_restart_into_a_partition` | Opus M1, S4 | pass |
| `a_hole_is_never_refused_or_paced_for_space` (the contract suite: the trivial fake, the testkit gate and `lunix-space`) | Opus S5 | pass |
| fsck `chain_floor.rs` (6) | the writer's floor, a floor above/below, a control commit at the tip, a mixed-kind chain, the slot-counted floor flagged | pass |
| `lunix-gc` `config_guard` (2) | the `Judge` keeps the newest CONFIG and condemns its neighbours | pass |
| no queue thread blocks | the bench's `not_on_queue` wrappers stay on the store and the journal in every stack test | pass |

## Mutation tables (each applied, seen red, reverted)

Run A recorded no table (the epoch test asserts every id's epoch against its attach, so it fails without the change); run B reported one mutant
(the M-5 re-base removed: `a_fence_park_is_not_counted_towards_the_ring_deadline`).

Run C (`async_control.rs`):

| mutation | red |
|---|---|
| fork check removed | `restart_adopts_lower_epoch_epoch_commit` |
| behind allowance removed from recover | that test and `behind_adopts_several_and_stays_held_until_the_floor` |
| `abandon` drops the hold before the threads stop | `raced_after_open_reopens_clean` |
| `Held` answered as `Idle` | 5 tests |
| id-base observe removed at install | `an_own_epoch_installed_live_moves_the_id_base` |
| seal memory not cleared | `adopt_clears_the_seal_memory`, `the_seal_memory_clears_where_the_note_says`, `a_seal_does_not_outlive_its_hold` |
| checkpoint written at install | `install_writes_no_checkpoint` |

Run D (gate and engine):

| mutation | red |
|---|---|
| gate: no re-base at stall end (M-5) | 3 gate tests, `stalled_fua_write_waits` |
| gate: no stall branch in `reserve` | 11 of 16 gate tests, 4 engine tests |
| gate: the latch fails stalled requests | `the_expiry_latch_does_not_fail_a_stalled_request` |
| gate: no `Hole` class / holes not first / holes ignore the stall | 3 hole tests, `a_hole_waits_for_the_stall_and_goes_first` (twice) |
| gate: no third pace input | 4 gate tests, `bmax_paced_band_engine`, `stalled_fua_write_waits` |
| engine: no `BackendWithoutPressure` check | `open_refuses_a_backend_without_a_pressure_source` |
| engine: no re-base at stall end | `a_stall_is_not_counted_towards_the_ring_deadline` |
| engine: no `set_pressure` registration | 7 of 9 engine tests |
| engine: holes back to `charge` | `a_discard_waits_for_the_stall_and_for_nothing_else`, `stalled_then_fenced_gets_erofs` |
| engine: a ring give-back leaks into `journal_charged` (M-4) | `ring_full_give_back_under_a_partition_leaks_nothing` |
| engine: `fail` does not cancel the gate waiter | `stalled_then_fenced_gets_erofs` |
| engine: `stall` always `None` / no `note_created` | the status test, `stalled_fua_write_waits`, `bmax_throttle_end_to_end` |

Run E (detach, open, mode):

| mutation | red |
|---|---|
| `Held`/`Claiming` mapped to `Released` | `detach_under_a_hold_is_held_and_sends_nothing`, `detach_while_claiming_sends_nothing` |
| `Drained::TimedOut` treated as done | `detach_timeout_leaves_lease`, `detach_while_stalled` |
| behind acceptance removed from recover | the three behind-open tests |
| `behind` dropped from the `Held` condition | `attach_without_the_adoption_cuts_nothing` |
| mode check removed at open / `switch_mode` always Ok | 4 `async_mode` tests / `switch_mode_answers_for_both_modes` |
| driver drops the hold instead of `abandon` | `attach_raced_abandons_and_the_second_attach_is_clean` |

Run F:

| mutation | red |
|---|---|
| S-5: the newest-CONFIG check removed from `Judge::commit_kept` | `config_guard::the_newest_config_below_the_window_is_never_condemned`, `local_config_survives_churn_then_restart_finds_backend` |
| (a): control commits counted as FULLs in the turn | `the_window_turn_counts_fulls_not_commit_seq_slots` |
| (c): an EPOCH/CONFIG tip refused again | `a_control_commit_at_the_tip_is_not_tip_not_full`, `a_chain_of_mixed_kinds_is_judged_over_its_fulls` |
| N-1: the old slot-counted lag in `offer` | `offers_follow_keep_floor_with_control_commits_between_fulls` |
| `created_at` map not pruned | `the_created_at_map_is_pruned_to_the_unpublished_commits` |
| detach: `release` called before `drain` | `detach_release_published_then_released` and 5 more of `async_detach` |
| the collector does not see the publisher's pins | `unpublished_pin_with_real_gc` |
| the attach skips the backlog drain | all six `stack_model_async_*` |
| `B_max` cap off in the real-publisher test | `bmax_throttle_with_the_real_publisher` |

Run G (review fixes; each applied to the final tree, seen red, reverted):

| mutation | red |
|---|---|
| Fable M-1 door 1: the cut loop ends after the first FULL (`journal_covered` read as true) | `detach_cuts_until_the_journal_is_covered`, `detach_that_cannot_cover_the_journal_leaves_the_lease` |
| Fable M-1 door 2: the write path is not latched | `detach_with_stalled_writers_never_releases_a_missing_write` (the last look turns it into `TipMoved`, which is why the test insists on `Released` and the imported chain) |
| Fable M-1: the last look under the coordinator mutex removed | `detach_does_not_release_when_the_chain_moved_after_the_final_cut` |
| S-1: a stalled queue is not on the ring timer | `stalled_then_fenced_gets_erofs_without_a_waker` |
| S-2: no re-base when the front waiter turns `Granted` while stalled | `a_flapping_stall_still_rebases_the_waits` |
| S-3: the cut accepts an authority epoch above the chain tip's | `a_cut_above_the_chains_epoch_is_refused` |
| S-4: `install` of an own EPOCH does not check the pressure source | `an_own_epoch_is_refused_without_a_capped_pressure_source` |
| S-6: the floor repairs ignore a CONFIG that names a backend | `the_floor_repairs_refuse_when_the_newest_config_names_a_backend` |
| Opus M1: the `created_at` map is kept for an epoch 0 volume | `a_local_volume_keeps_no_created_at_map` |
| Opus M2: the `T` timer removed from the commit trigger | `the_published_cut_covers_every_write_within_the_rpo_bound` |
| Opus M3: a cut releases one byte too little to the gate's ledger | all six `stack_model_async_*` (`T - covered(local tip) = 16448 != ledger JournalReserved 16449`) |

## Deviations accepted, runs A to F

- **A.** `SpaceGate::set_pressure` is a required method with no default and `SpacePressure::admitted` is gone (Fable M-6, M-4); `expected_chain_floor`
  returns `Option` (no FULL in the history seen is `None`, never a floor from nothing); `TipNotFull` became `NoFullInWindow`; commit 2 was never run
  alone (only the rebased tip was).
- **B.** `admitted_bytes()` uses the engine's `journal_charged`, which lags a grant by one record per queue (hence the bound above); P5's N-7 stop
  is in `lunix-sync` (`StopReason::FloorAbovePublished`); `lunix-gc/tests/common` and `publish_gc.rs` take `floor_at_commit = false` for a volume with a backend.
- **C.** `ControlHold::guard` (additive, in `lunix-iface/src/sync.rs`) lets the engine tell its own hold from another's; dropping a hold cannot be
  refused, so while behind cuts answer `Held` hold or not and `abandon` is the exit; a fork at the floor is `Error::Refused` with a `fork:` reason
  (no iface `Fork` variant); the claim nonce is read from `/dev/urandom` with std (a crate would need a `deps:` commit); one sealed slot, not a
  map; `seal` also refuses epoch 0 and an epoch below the chain tip's; `seal(Config)` needs `config_version` = newest + 1 and an EPOCH of the lease epoch
  in the window or at the chain tip; `Engine::pending_seal()` is doc-hidden for N-8.
- **D.** the bound is `B_max + queues x record` (no exact ledger term: that needs a `SpacePressure`/`AdmittedBytes` change reaching the publisher);
  the stalled state lives on the ledger's parked entries and in `ThrottleFigures::stalled_waiters` (the iface is frozen: no new `WaiterState`);
  `ReserveClass::Hole` is an iface addition; the engine decides "stall ended" by reading the source level (open review point below); the testkit
  `MemSpace` treats `Hole` as a plain charge.
- **E.** `SyncMode` has four variants so the `Unsupported` arms have something to refuse; the final cut of a detach is unbounded (as `quiesce`'s),
  not `commit_bounded(true)`; `DetachLink::drain` returns an engine-local `Drained` (the engine cannot name `lunix-sync`); S-3's switchable
  `Authority` wrapper is the stack's (M9/M16), the engine side (`mode()` follows the lease live) is done.
- **F.** `MemLocalObjects` is in `tests/async_common/stack.rs`, not in the testkit: the testkit would need a `lunix-sync` dependency (a manifest
  and lock change); the testkit gets `MemStore::{container_file, install_container_file}` and `MemIndex::run_bytes` instead. The tests include
  `lunix-sync`'s `chain_common` and `lease_common` by `#[path]` (precedent: `publish_gc.rs`), and the engine takes `bytes` and `tokio` as dev-dependencies
  for them (own `deps:` commits). `TipInfo` gains `newest_config` (iface, additive; eight literals updated). `stack_model_async` runs 300 cases per
  (mode, chunk size) cell, 1800 in all, reading the plan's "300 x 2 chunk sizes x 3 modes" literally (the gate's 900 is half); the collector in the
  stack tests has no rollback-floor source, so the pins alone carry the commit files there (in the wiring the floor also protects them); the
  reconcile (d) of the Raced test (set aside the local FULL, discard the journal) is done by hand in the test, M13's job; a guard (`Kick`) moves
  the manual clock while a stack test is torn down, since the publisher's threads sleep on virtual time and a failing test would hang in the join.
- **Ownership exceptions** (all in the `[asyncmode]` block, additions only, named by reason in the file): `lunix-gc/src/collector.rs` (D2, the one
  call site) and the `TipInfo` literals of its tests; `lunix-iface/src/{gc,store,chain,space,sync}.rs`, `contract/sync.rs`; `lunix-fsck/src/{chain,code,gc,facts,repair}.rs`;
  `lunix-sync/src/publish/{mod,account}.rs` (N-7); `lunix-space/src/{gate,ledger,lib}.rs`; `lunixd/src/stack/mod.rs` (the new `EngineDeps` fields) and `tests/wiring.rs` (the `CommitOutcome` arms); `crates/lunix-engine/Cargo.toml`; the engine files outside the plan's list (`full.rs`, `refs.rs`, `queue.rs`, `gc.rs`, `deps.rs`, `error.rs`, `lib.rs`).

- **G (review fixes, run G; Fable 24 and Opus 25).** `DetachOutcome::Fenced` is now a struct variant (`final_seq`), `ExpireReason` gained
  `JournalNotCovered` and `TipMoved`; `Engine::ring_timer_tick` (doc-hidden) returns the number of queues it woke; `admitted_view()` holds the two
  counters and reads the last figure after the engine is gone (it used to read 0; N-2); `Inner::created_at` is capped (4096) and empty for epoch 0
  (Opus M1); a cut refuses an authority epoch above the chain tip's (S-3), so the test bench (`Vol::open`) installs the attach's own EPOCH after an unheld open
  of a volume with a lease (`own_epoch`, `no_auto_epoch` to switch it off) and the async tests that cut after their own control commits call it; the bench's default
  pressure source is `Roomy` (cap 2^40, nothing unsynced) instead of `NoPressure`, because an own EPOCH needs a capped source (S-4); the stack's default `unsynced_max` is
  `NO_CAP` (2^40) for the same reason. The 1 ms abandon tests (S7) run the scenario many times and read the hook's count of cuts past C1 instead of sleeping; the abandon
  order itself is a race against the eager coordinator, so the mutation "the hold drops before the threads stop" is caught with high probability per run, not by construction.
  The ring-full heal step of the two tests the design named (S8) lives in `a_stall_is_not_counted_towards_the_ring_deadline`, `a_fence_park_is_not_counted_towards_the_ring_deadline`
  and `a_flapping_stall_still_rebases_the_waits`; `fence_parks_then_readonly` and `bmax_throttle_end_to_end` do not have it. `OpenError` still accepts a backend with `unsynced_max() == 0`
  (`NoPressure` is the iface's "no cap" and the tests use it): only the live flip (`install`) refuses it, as ruled; the open is listed for M13.

## Finding (fixed in run G): the unsynced figure could over-report (M7 accounting)

The publisher scans the local commit store on its own and may read a FULL between C6 and the observer call. It then had no `bytes_admitted` for it and kept
the previous commit's, so `unsynced` over-reported by up to one cut's bytes until the next commit, and with nothing left to cut and the over-reported cut alone at
or above `B_max` the stall never ended (Fable S-7). P5 (`lunix-sync/src/publish/account.rs`) now takes the edge at P5 time, when `committed()` has run, so
`unsynced` is exact once the commit is confirmed; the model probe asserts equality and `an_edge_that_arrives_after_the_scan_still_clears_the_figure_at_p5` is the
directed case. The window that remained (an observer call slower than the whole of the commit's publication) is closed in the follow-up below (R-4).

## The stall's end (was: open review point)

The engine detects the end of a `B_max` stall by reading the source's level (D4) **and** by the edge of its own front waiter turning `Granted` while the queue is
`stall_parked` (review S-2): at steady state under a slow bucket the level flaps at every P5 (the gate grants up to one record per queue, the first append stalls it
again), so a level read alone skipped the re-base and a request with an arrival minutes old could get `ENOSPC` from the ring wait. The grant re-bases the whole parked
list. The known gap is closed for the engine; `a_flapping_stall_still_rebases_the_waits` flaps the level before every look.

## For later milestones

**M9 (backend add).**
- S-3: the switchable `Authority` wrapper, with a forwarding `CommitObserver` and `SpacePressure`, that the stack opens a local volume with, all
  inert until M9 arms them under the hold (the engine side is done: the id base moves at `install` of an own EPOCH).
- `ControlHold` must not be released while a control PUT is ambiguous (`seal` keeps its bytes until `install` or drop).
- S-10: hold time under a long hold with a full ring ends in `ENOSPC` unless M9 bounds the hold or the status says "held".

**M13 (attach, import).**
- A typed `Fork` error in the iface (S-5): today `Error::Refused` with the one value `lunix_engine::FORK_REFUSED` (`lunix_engine::is_fork`), for both the hash mismatch at the floor and a commit that does not link while behind.
- S-4, a gate item: `OpenError` accepts a backend whose pressure source has `unsynced_max() == 0` (`NoPressure`, "no cap"; only `install` refuses it, so open and `install` disagree): rule that "no cap" is a legal option for a volume with a backend, or refuse it at open.
- R-3: the production `DetachLink::release` must bound itself (the engine calls it under the coordinator mutex and has no bound to give it), and after `Released` the wiring stops the coordinator or makes the released authority read not `Live`: nothing in the engine refuses a space or control cut after the release.
- Two clocks fail the stack test (Fable known point 4): make "the engine, the lease and the publisher share one `Clock`" a gate item; the engine cannot check it.
- The ladder's registration of `EvictSynced` and `Compact` should take the `evict_or_compact_ok` check as an argument so it cannot be forgotten (Fable known point 5).
- `keep_floor` in `coord.rs` duplicates `lunix_gc::mark::keep_floor` (Opus N3): call the collector's (a normal dependency needs a `deps:` commit) or pin the two to one input in a test.
- The detach's ring bound reuses `publish_bound` (zero under `--no-wait`; Opus N5): give it its own parameter. Each `deps:` lock commit precedes its manifest commit, so no single commit builds with `--locked` (Opus N6).
- The lease `Backend` with `call_cap <= 10 s` (M6 S6): `LeaseConfig::default().validate` fails against the 30 s data-lane backend and passes with
  10 s (`the_lease_constants_validate_against_a_short_call_cap`); the engine never builds a `Backend`.
- The production `DetachLink` (two lines: `Publisher::drain` and `Authority::release`, as `PubLink` in the tests) and the wiring order: publisher,
  engine held, `Authority::set_waker(Engine::waker())`, `take_initial_hold`, adopt, `begin`, `drain`, claim, confirm the lease, confirm the publisher,
  drop the hold (`Engine::abandon` on `Raced` and on reconcile (d)/(e), then the restart at step 1; the set-aside and the journal discard are M13's).
- confirm after claim and `Authority::note_commit_lost` on a 412 from an equal or higher epoch.
- N-3: `expected_chain_floor(kinds, retain_last)` has no parent-floor argument although the writer maxes with the parent's floor; fsck sees only the window.
- N-4: every attach adds an EPOCH and `chain_floor` moves only at a FULL: a crash loop on an idle volume grows the window without bound; force one
  FULL when more than a few control commits sit above the newest FULL.
- `lunixd` passes `pressure: None` today: wire `Publisher::pressure()` (and the forwarding pressure of S-3); the engine refuses a backend without it.
- The collector's own compaction state in `Fenced` is not stoppable through the iface: the ladder's `Compact` and `EvictSynced` steps must consult
  `Engine::evict_or_compact_ok()` (`Live | Fencing`), whoever registers them.
- `lunix-sync`'s `FakeEngine` has no `ControlFixture`: add one so the contract suite runs on it (or retire the fake for the real engine).
- The importer: the test importer (`Stack::import`) is the shape (discover and verify through `discover_and_verify`, fetch every object a FULL names,
  install, open at the next epoch).

**M16 (wire).**
- N-5: `rpo_age_ms` is the age of the newest published commit, which jumps to the idle time at the first cut after a quiet hour; the `created_at`
  map the engine keeps gives `now - created_at(oldest unpublished)`: use that and saturate on a wall-clock step.
- The `lunixd` stack variant of the async model (the real journal and store under the model) is not in M8's files (D6, S-8): M16's gate names it.
- Writes stalled at `B_max` have no deadline: after any detach outcome the write path is latched (they park, N-5: the gate's `begin_close` admits them and the engine's latch parks what reaches a queue after it) and the device shutdown must fail them.
- A Date-header skew alarm (the lease's `skew_allowance` against the bucket's clock).

## Follow-up (branch `p2/async-r1`, Fable re-check of fdb91db4)

- **R-1** (the mark). Measured first: on the real journal a detach right after a FLUSH answers `Released` even without a change (`crates/lunixd/tests/async_detach_real.rs`, marks
  at 1 ms, 20 volumes, and a variant that waits for the mark to fire first): the journal skips a mark whose watermark a cut already asked for (`max_cut_asked`, set at C7) and a mark
  taken during a cut is caught by the detach's cut loop, so the window is only a mark whose number is taken after the last cut's covered check. That window is real, and the
  engine could not tell a mark from data. Fix (smaller than quiescing the journal, no trait change, no hot-path cost): the detach reads `last_issued` once, right after the latch
  barrier (`Coord::latched_seq`); every data number is at or below it, and `journal_covered` compares the tip's cut with that number, not with the live `last_issued`. Once the
  latch is set `wanted` and `coordinator_wait` do not cut or spin, so a tick cannot cut an empty FULL for a mark and move the chain tip under the last look. Test:
  `a_mark_after_the_final_cut_does_not_move_the_tip_for_a_detach` (engine bench; `MemJournal` marks switched on in the drain, with a group flush that raises the watermark, as the
  file journal's coordinator does later) fails before the fix with `LeftToExpire { why: TipMoved }`, and with only the `wanted` guard removed fails with a tick that cuts a FULL. The real-journal
  tests are regression guards: they are green before and after.
- **R-2.** `detach_async`'s doc says an `Err` is terminal like the outcomes that closed GC and latched writes (the caller stops the volume); the existing outcome docs already said so
  for everything but `Held`, `Claiming` and an already `Fenced` lease. `detach_err_leaves_the_write_path_latched` (the lease reads an epoch the chain has not reached, so the cut is
  refused) asserts `Err`, GC closed, the next write parked and no `write_seq` taken.
- **R-3.** Doc only: `DetachLink::release` runs under the coordinator mutex and the link bounds it; after `Released` the caller stops the coordinator or the authority stops
  reading `Live`. In the M13 list above.
- **R-4.** P5 reads the edge once more after it raised the tip, and `committed()` for the commit at the tip (called after P5, or between its two locks) raises `pub_admitted`
  (`fetch_max`) instead of dropping its edge; the pin of a late call is still not taken. Test: `a_committed_after_p5_for_the_commit_at_the_tip_clears_the_figure` fails before
  the fix (the figure stays 8 MiB over) and passes after.
- S-4's open-time zero cap is in the M13 list as a gate item (rule "no cap" or refuse).
- No on-disk or on-bucket format change; no `Cargo.toml` or `Cargo.lock` change.
- CI after the follow-up, step by step with `target/` removed between the large steps, on the pushed tip (the tree differs from it only in this line): fmt, clippy `-D warnings` (workspace and every feature step), the tool tests, the greps, the feature-edge check and `check-ownership` (`asyncmode ok`, no line removed from `tools/ownership.toml`) pass. `cargo test --workspace`: 300 binaries, 2497 passed, 0 failed, 52 ignored (before: 299, 2492). Feature steps: iface 133, store 109, journal 11, destage 63, engine 371 (+ `commit_space` 6), ublk 76, index 10, `lunixd` startup 2; the `lunixd` stack steps in release 81 + 2 + 1.

## Commits

`deps:` four lock commits and one manifest commit in run A, `lunix-space` lock and manifest in run D; run F added `bytes` and `tokio` (two lock
commits, one manifest commit). Work commits: epoch, tip model, observer, floor, fence, control commits, space gate, B_max and status, detach, open
with a lease (runs A-E); run F: the window turn, offers by `keep_floor`, fsck control tip, the contract reword, the queue doc, the `created_at` test,
the newest-CONFIG guard, the testkit accessors, the bench's real codec, the real stack, one commit per async test file, ownership and README, this report.
Run G (review fixes): one commit for Fable M-1 (the detach: latch, cut loop, last look, with its tests), then the stall and fence fixes, the epoch belt and the live
flip, the fork value, the fsck refusal, the P5 edge, the `created_at` map, the gate, the contract test, the tests rewritten (RPO, the M-4 probe, the sleeps) and the report.

## Not run

- fio, MinIO and the provider cells (not M8's).
- The `lunixd` stack variant of the async model (M16).

## Remote disk use

`target/` was 16 GiB before the first CI of run F and 64 GiB after one full `tools/ci.sh` (the release builds of the `lunixd` stack steps and the
new test binaries): over the 40 GiB budget inside one run, with nothing to check in between. It is removed at the end of the run. Run G
or the lead should expect a CI to need about 65 GiB of `target/` (or run `cargo clean -p` between its steps).
