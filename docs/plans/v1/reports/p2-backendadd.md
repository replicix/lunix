# Report: p2 M9 `backendadd` (attach S3 to a local-only volume)

## Header

- Milestone M9 `backendadd`, branch `p2/backendadd` on `main` 1116affc (M2-M8 and the M8 follow-up merged), five runs A to E, commits C0 to C14
  and this report (C15); see "Commits". Design: `m9-backendadd-design.md` of the lead's directory (section 15 is the stage 2 amendment of Fable 26 and
  the lead's rulings, and "15.x Lead decisions" wins over everything), reviewed by Fable 26 before code (go with MUSTs: 4 MUST, 12 SHOULD, 10 NIT,
  all taken or placed in the lists below).
- Date 2026-12-08. rustc 1.98, builds `-j 4` on the shared test host through `tools/remote.sh`, no root. Nothing was compiled on a workstation.
  No host detail is recorded anywhere in this branch.
- Backends the tests ran against: the fault store (`FaultyStore` over `InMemory`) through the real blocking `lunix_s3::Backend`; the real engine,
  the real lease (`Authority`), the real `Publisher` and the real collector on one `ManualClock`; the real `lunix-space` gate (`LunixSpace` over a
  simulated file system) in the space tests; one cell against a real MinIO (`backendadd_minio`).
- Gate: see "Gates". No on-disk or on-bucket format change (the `state/backend-add` record is FZ4, local-only); no change to the engine or to a phase 1
  file; the M7 edit (`Publisher::begin` seeds both admission figures) and the `lunixd` stack edit are the two granted exceptions (ownership block).

## What is built

| commit | what | where (`crates/lunix-sync/src/backendadd/` unless noted) |
|---|---|---|
| C0 `deps:` and manifest | `lunix-engine`, `lunix-space` (later `lunix-s3`, `lunix-s3fault`, `lunix-sync` for `lunixd`) as dev-dependencies, one `deps:` commit per crate | `Cargo.toml`, `Cargo.lock`, `crates/lunix-sync/Cargo.toml` |
| C1 intent | the `state/backend-add` record (`Begun`, `Copying{window_lo}`, `Barrier`, `EpochPut`, `ConfigPut`, `Finishing`, `Aborted`; a damaged record is never read as absent), `IntentStore` (`FsIntentStore`, `MemIntentStore`), `open_plan` (total: N-5) | `intent.rs`, `plan.rs` |
| C2 scaffold | `AddError` (typed refusals, never consumes the session), `AddStatus`, `AddPoints`/`NoPoints`, `POINTS`, the source-walk test | `error.rs`, `status.rs`, `points.rs` |
| C3 step 0 | URL (userinfo, query, fragment refused; normalised form kept), `unsynced_max > 0`, plain ack, `AuthorityProbe`/`DoctorProbe`, notices, free-space margin, S-11 (no EPOCH, CONFIG or epoch > 0 commit in the chain) | `preflight.rs`, `url.rs`, `config.rs` |
| C4 steps 1-2 | `volume` and keyring `put_create` byte-equal, the prefix rule (M-4a: only `volume`, keyring, `lease`) | `bucket.rs` |
| C5 step 3 | lease with the floor from the local tip and a non-authoritative probe (never R4), `Reclaim` by `lease-own`, N-7 re-acquire | `lease.rs` |
| C6 switches | `SwitchAuthority` (with `held_open()`, S-2), `SwitchObserver`, `SwitchPressure`, `SwitchPins`, `EngineAdmitted`; one-way, idempotent arm, the arm order observable | `switch.rs` |
| C6a (M7 file) | `Publisher::begin` seeds `pub_admitted` and `prev_admitted` (M-2, finding F-1) | `publish/{mod,core}.rs` |
| C7 holds | `HoldPins` (level-triggered `Unpublished` roots for the local FULLs of `[window_lo ..= tip_n]`), the sliding window durable before it moves, the peak of held bytes, the space rule (S-10) | `holds.rs`, `session.rs` |
| C8 step 4 | rounds on `LiveSetSource`, HEAD then `put_create`/`put_large`, `prove_existing` (M-4b), re-mark (S-7), N-3 | `copy.rs` |
| C9 step 5a | the hold, the last delta (mark fails closed), intent `Barrier`, every commit PUT confirmed (S-12), the budget and the abort cap (S-7) | `barrier.rs` |
| C10 step 5b | S-1 health, the flip (pins, pressure, observer, authority last), `EpochClaim::claim` with `authority: None`, `raise_pins`; ends held in `Claiming` | `flip.rs` |
| C11 steps 5c-5d | CONFIG sealed, PUT first, installed; `Authority::confirm`, `Publisher::begin`/`confirm`, the hold and the copy's pins dropped, `finish()` hands the lease and the publisher on (S-9) | `finish.rs` |
| C12 resume | classes A, B, C executed; typed stops (S-5); `abandon()` (S-4) | `resume.rs` |
| C12b stack | `lunixd` opens volumes with the four wrappers, the waker, one shared clock, held-open state; `VolumeStack::run_add` | `crates/lunixd/src/stack/` |
| C13 step 6 | `EvictionSwitch` seam with the store role; `NoEviction` until M12 | `eviction.rs` |
| C14 tests | the test files below, one commit per file | `crates/lunix-sync/tests/backendadd_*.rs`, `backendadd_common/` |
| C15 | the `[backendadd]` ownership block (additions only), this report | `tools/ownership.toml`, `docs/plans/v1/reports/` |

Run E added the nine C14 commits at the end of the list under "Commits" (two bench files, seven test files).

## Plan items to tests

Every named test of plan 02 M9 and of sections 12 and 15 of the design, and the test that carries it. "E" marks what run E added; everything else was added by runs A to D.
Every test that runs a chain (not the pure codecs) runs in the three crypto modes (`all_modes()`); the two chunk sizes of the plan are not a cell here (the add copies sealed
objects whole; the bench volume has one chunk size, 16 KiB), see Deviations.

| plan or design item | test (file) |
|---|---|
| `add_idle_volume_roundtrip` | `add_finishes_and_the_bucket_is_a_volume_in_every_mode` (`backendadd_finish`): chain verifies, CONFIG fields, every object of the live set and the window present with equal size |
| `add_under_writes` (50 runs, zero errors) | **E** `add_under_writes` (`backendadd_writes`): 50 seeds x 3 modes, seeded I/O of 4 KiB to 1 MiB on four queues between the steps, zero errors, imported state == oracle at the last cut right after the add and == oracle of every acknowledged write after one more cut |
| `add_resume_at_every_crash_point` | `add_resume_at_every_crash_point_of_steps_0_to_3`, `add_resume_at_every_crash_point`, `every_point_is_in_the_matrix`, `lease_expiry_in_park` (`backendadd_resume`; generated from `POINTS` and `CLAIM_POINTS`, hits first, middle, last); **E** `add_resumes_after_every_put_that_landed` (`backendadd_storecrash`): the fault store's `PutAfterApply` at every PUT ordinal of the add (18, 18, 17 per mode), restart on a fresh handle, 53 cells all converge |
| `add_crash_after_epoch_put_no_local_commit_at_that_slot` | same name (`backendadd_flip`) |
| `add_refuses_foreign_volume_object`, `add_refuses_nonempty_prefix`, `add_keyring_conflict_refuses` | same names (`backendadd_bucket`) |
| `add_plain_requires_ack`, `add_doctor_fail_refuses`, `add_refuses_under_space_margin` | same names (`backendadd_preflight`) |
| `add_with_churn_gc_holds_objects` | **E** same name (`backendadd_churn`): the real collector between eight rounds, every object of the retained roots and the window on the bucket, the holds gone, the collector then frees what they kept; **E** `add_round_keeps_what_its_mark_named_while_the_collector_runs_inside_it` (the collector runs inside a round); `holds_keep_what_the_window_names_against_the_real_collector` (`backendadd_holds`) |
| `add_barrier_bounded` | **E** same name (`backendadd_bound`), virtual time, see Deviations |
| `add_zero_commit_chain` | **E** same name (`backendadd_zero`) |
| `add_ambiguous_epoch_put_keeps_hold` | `add_flip_ambiguous_epoch_put_keeps_hold_and_bytes` (`backendadd_flip`) |
| `add_ambiguous_config_put_keeps_hold` | `add_ambiguous_config_put_keeps_hold_and_bytes` (`backendadd_finish`; parked writes, not `ENOSPC`) |
| `add_barrier_over_budget_aborts_and_retries` | same name (`backendadd_barrier`) |
| `add_aborts_when_space_leaves_open` | same name (`backendadd_holds`, the scripted gate) and **E** `add_aborts_when_a_long_hold_drives_the_real_gate_out_of_open` (`backendadd_space`, the real gate, with the control run) |
| the space rule past the flip: pre-flip abort typed, post-flip no abort | **E** `add_barrier_refuses_when_the_real_gate_is_not_open`, `add_past_the_flip_does_not_abort_when_the_real_gate_leaves_open` (`backendadd_space`) |
| `switch_*`, `a_released_authority_...`, `ids_after_the_flip_...`, `epoch_install_refused_without_...` | `backendadd_switch` (11), `add_released_authority_after_finish_cuts_nothing`, `ids_after_the_flip_are_above_the_epoch_base` (`backendadd_finish`), `epoch_install_refused_without_a_capped_pressure_source` (`backendadd_flip`) |
| `add_write_parks_not_errors_during_flip` | **E** same name (`backendadd_writes`): four queues, a gate that parks with a 2 s `full_timeout`, 60 s of virtual time under `Claiming`, no completion and no error, then all complete |
| `add_intent_open_holds_until_slot_read` | same name (`backendadd_open`) |
| `add_keep_store_role`, `add_step6_seam` | same names (`backendadd_eviction`) |
| `backendadd_minio` | **E** same name (`backendadd_minio`), see Gates |
| M-1 `add_resume_class_a_publisher_goes_live`; `add_publisher_confirms_config_entry` | `backendadd_driver`, `backendadd_publisher` |
| M-2 `add_idle_then_first_write_is_not_stalled` | `backendadd_finish` |
| M-3 `add_session_dropped_with_config_ambiguous_cuts_nothing`, `add_session_dropped_after_epoch_put_cuts_nothing`, `add_session_drop_past_epoch_put_leaks_the_hold` | `backendadd_finish`, `backendadd_flip`, `backendadd_session` |
| M-4 `add_refuses_prefix_with_same_size_foreign_object` (+ resume variant), `prove_existing_compares_the_footer_and_trailer_of_a_large_object` | `backendadd_bucket`, `backendadd_copy` |
| S-1 `add_flip_refuses_a_lease_without_the_validity_it_needs`, `add_flip_never_arms_a_latched_lease`, `add_flip_requires_half_of_the_lease_validity_by_default` | `backendadd_flip` |
| S-2 `held_open_class_a_parks_writes_without_epoch` | `backendadd_switch` |
| S-4 `abandon_*` | `backendadd_driver` |
| S-5 typed stops | `add_config_slot_taken_by_a_rival_stops_typed` (`backendadd_finish`), `add_config_slot_taken_by_a_lower_epoch_commit_is_adopted_or_stops_typed`, `a_resumed_lease_that_cannot_carry_the_claim_stops_typed` (`backendadd_driver`) |
| S-7 `add_barrier_aborts_are_capped_at_five`, `add_barrier_mark_fails_closed_and_releases` | `backendadd_barrier` |
| S-8 `holds_are_bounded_above_by_the_barriers_tip` | `backendadd_holds` |
| S-9 `add_finish_hands_over_a_lease_that_keeps_renewing` | `backendadd_finish` |
| S-11 `add_refuses_a_local_chain_with_an_epoch_config_or_epoch_above_zero` | `backendadd_preflight` |
| S-12 `add_barrier_refuses_a_slot_with_other_bytes`, cells `lease_expiry_in_park` and `fenced_before_flip` | `backendadd_barrier` (`add_barrier_fenced_before_the_flip_holds_nothing`), `backendadd_resume`, `backendadd_lease` (`a_fence_before_the_flip_reacquires_up_to_the_bound_then_stops_typed`) |
| N-1, N-2, N-5, N-7 | `the_window_slides_up_never_down_and_is_durable_first` (`backendadd_holds`), `switch_authority_arm_forwards_and_never_goes_back`, `an_intent_the_chain_does_not_fit_is_refused_not_guessed`, the lease test above |
| gate cells: crypto modes, lease loss mid-copy, mid-barrier, in the park, churn under GC, the kill matrix | all modes in every test above; `add_copy_stops_typed_when_the_lease_was_stolen` (`backendadd_copy`); `add_barrier_fenced_before_the_flip_holds_nothing`; `lease_expiry_in_park`; the churn tests (E); the two matrices above |

Not a test of its own (no row of the plan, no test): N-4 (the session never calls `publish_head`; the publisher's head write is the one), N-6 (`config_version` is asserted in
`add_finishes_and_the_bucket_is_a_volume_in_every_mode` and in the resume matrix), N-8 and N-9 (documentation items, below).

## Gates

`tools/ci.sh` run **step by step** on the host (the single script grows `target/` past the 40 GiB budget), the code steps on the tip `9c339195` (the report commit that follows
changes only this file and `tools/ownership.toml`; `check-ownership` and `fmt --check` were run again on the final tip): every step green.
Over the whole log 2636 test cases passed, 0 failed, 52 ignored in the `cargo test --workspace` step (run per crate, `cargo test -p <crate>`, 323 binaries: before this branch
300 binaries, 2497 passed), and the feature steps: iface 133, store 109, journal 11, destage 63, engine 371 + `commit_space` 6, ublk 76, index 10, `lunixd` startup 2; the
`lunixd` stack steps in release 83 + 2 + 1 (two more than M8's 81: the stack's add tests). The tool tests (52 ok), fmt `--check`, clippy `-D warnings` (workspace, all targets, and each
feature step: iface, store, journal, destage, engine, ublk, index, gc, `lunixd` with `testsupport,crashpoints`, crypto lib), the feature-edge check, the two greps (`allow_floor_reset`,
`SegmentStore::size`) and `check-ownership` (git mode, `LUNIX_BRANCH=p2/backendadd`: `backendadd ok`, no line removed from `tools/ownership.toml`) all passed. The known
flake `fanout_256_volume_round_trips` did not fire.

123 integration test functions in 23 files (`crates/lunix-sync/tests/backendadd_*.rs`; run E added 12 of them in 7 files: `space` 3, `writes` 2, `churn` 2,
`bound` 1, `zero` 1, `storecrash` 1, `minio` 1), 16 unit tests in `src/backendadd/` (`intent` 4, `plan` 9, `url` 3), 2 stack tests in `lunixd` (`stack_runs_one_add_end_to_end`,
`stack_resumes_after_a_crash_past_the_epoch_put`): 141 test functions; `cargo test -p lunix-sync` runs 53 binaries and 324 cases (1 ignored, not M9's). Loops inside them: `add_under_writes`
150 runs; the store matrix 53 killed cells; the step-0-to-3 matrix and the late matrix as before.

| gate (plan) | result |
|---|---|
| all tests green, in three crypto modes | pass |
| `add_resume_at_every_crash_point` converges at every generated point | pass: the list is `POINTS` + `CLAIM_POINTS`, hits first, middle, last; the store-level matrix adds every landed PUT (53 cells) |
| `add_under_writes` zero errors in 50 runs | pass: 150 runs (50 seeds x 3 modes), 0 I/O errors, in 4-5 s in total |
| MinIO cell: 4 GiB volume, 2 GiB written first, 1 GiB during the copy, barrier <= 5 s | **pass at full scale, once, on a throwaway MinIO container of the build host (removed afterwards): barrier 0.70 s** (scale 4: 0.11 s; scale 64: 0.03 s). The lead's run on the benchmark host is still the cell of record |
| the bucket afterwards passes the `find_tip` + `verify` + object-presence check | pass in the MinIO cell and in every finished cell; `fsck --bucket` (M15) and import (M13) are not merged: the bench has its own importer (`backendadd_common/import.rs`: discover and verify, download every object, open the engine on it, read the device) |

## Mutation summary (runs A to E)

Runs A to D did not record their mutation tables in their commit messages (the messages describe what each commit does and the tests that fail without it: for example
`add_publisher_confirms_config_entry` failed before the M-2 seed, `507cad44` made the tests fail instead of hang). The tests whose names state the guard they pin are
the table the lead can replay: `switch_*` (the one-way arm and its order), `add_barrier_*` (the budget, the cap, the closed mark, the other bytes), `holds_*` (the pins, the bound, the
window), `a_fence_*`, `add_flip_*`, `add_*_stops_typed`, the matrices. The lead adds the numbers if they want them.

Run E (each applied, seen red, reverted; the space rows are the ones the brief names):

| mutation | red |
|---|---|
| `holds::check_space` always `Ok` (the space-abort mutant) | `add_aborts_when_space_leaves_open`, `the_space_rule_is_open_or_a_typed_refusal`, `an_abort_releases_the_control_hold_of_the_engine` (`backendadd_holds`), `add_copy_aborts_a_round_when_space_leaves_open` (`backendadd_copy`), and all three tests of `backendadd_space` (`add_aborts_when_a_long_hold_drives_the_real_gate_out_of_open`, `add_barrier_refuses_when_the_real_gate_is_not_open`, `add_past_the_flip_does_not_abort_when_the_real_gate_leaves_open`): 7 red |
| `put_window` runs one worker (sequential 5a) | `add_barrier_bounded`: "the barrier took 5s over 5 round trips, bound 4s" (green: 3 s, 3 round trips) |
| `HoldPins::roots` returns nothing | `holds_pin_the_full_commits_of_the_window_and_no_control_commit`, `holds_are_level_triggered_a_new_full_is_covered_at_once`, `holds_are_bounded_above_by_the_barriers_tip`, `holds_keep_what_the_window_names_against_the_real_collector` (`backendadd_holds`), `add_round_keeps_what_its_mark_named_while_the_collector_runs_inside_it` (`backendadd_churn`: "the collector reclaimed [ObjId(0xd)] under the holds"): 5 red; `add_with_churn_gc_holds_objects`, `backendadd_copy` and `backendadd_barrier` stay green |
| the 5a PUT of an existing slot with equal bytes is refused | `add_resumes_after_every_put_that_landed` ("commits/2 holds other bytes than the local commit" on the restart) |

`add_with_churn_gc_holds_objects` does not go red when the holds are removed: the churn between rounds is bounded by the window sliding to the floor at every round start, so
the collector never has a window object to reclaim between two rounds of the single-threaded bench. The mid-round test above is the one that carries the holds.

## Deviations

- **E1. The barrier bound.** The plan says "3 PUT round trips + the last delta's transfer + 1 s". It holds while the commits of the window fit the flush lane's connections
  (`flush_conns`, 3): the window is one parallel batch, then the EPOCH, then the CONFIG. A longer window costs one more round trip per `flush_conns` commits. The test computes
  `(ceil(k / flush_conns) + 2)` round trips + 1 s from the client's own setting and checks two windows (genesis + 2 FULLs: the plan's bound exactly; genesis + 7: 5 round trips),
  each against its own sequential cost, so the bound tells parallel PUTs from sequential ones (the sequential mutant is red, see above). The plan's text should say so.
- **E2. The driver of `add_under_writes` is cooperative, not threaded.** The engine's test bench (`Running`) is single-threaded by construction; the driver is the test thread,
  interleaved with the session's steps (a few seeded writes and sometimes a cut between every two steps, then writes submitted without waiting under `Claiming`). What it keeps:
  the writes land in the journal during the copy, the barrier and the flip, and park under `Claiming`. What it does not: real concurrency inside one step (the churn test does that
  with the add on a thread of its own, at a crash point). The oracle is exact: the model of every acknowledged write, the model at the last cut before the barrier, each compared with the
  bucket imported into a fresh engine.
- **E3. Two chunk sizes.** The plan's cell "3 crypto modes x 2 chunk sizes" is 3 modes here: the add copies sealed objects whole, and no code path of M9 reads the chunk size
  (the live set comes from the collector's mark). The bench volume is 16 KiB chunks. If the lead wants the second size it is one constant of the bench.
- **E4. The space tests do not use a throttle script.** `MemSpace::set_throttle_state` is not called in `backendadd_space`; the real gate leaves `Open` because the ledger fills
  (a long hold plus churn pushes the ledger past the band's soft mark, and the control run with the same cuts and no hold stays open with a lower ledger figure) or because the
  file system's free bytes are moved (`SimFs::set_external`).
  The tests that remain scripted (`backendadd_holds`, `backendadd_copy`) say so in their docs.
- Carried from runs A to D (in the commit messages): the session is one value with a method per step (`step`/`step_with`), an error never consumes it; `BackendAdd::finish` hands the
  authority and the publisher on; the engine's control calls are an `AddEngine` trait implemented by the stack over `Arc<Engine>` (`lunix-sync` does not depend on the engine crate);
  `PENDING_C12` in the matrix is gone.

## Findings

- **F-E1. `peak_held_bytes` reads 0 in steady state.** The session slides the window to the chain floor at the start of a round and marks with and without the pins *after* the
  slide, so the two marks cover the same FULLs and the difference is 0 whenever the collector's retention equals the engine's. The design (section 7) and the plan ask the churn test to
  assert it is non-zero; on the bench it is 0 over eight rounds of churn (`copy_rounds: 8`, `peak_held_bytes: 0`). Taking the two marks *before* the slide would measure what the holds kept
  during the previous round. This is a source change (`session.rs`, `copy_round`), not made in run E; the churn test asserts the objects, not the figure. Lead's decision.
- **F-E2. The hold's job is bounded by the round.** With D2 the pins only reach `[floor .. tip]` of the round start; nothing between two rounds needs them. What they protect is the
  upload inside one round (the mark names the FULLs of the window, a cut moves the retained roots on, the collector then finds the dropped FULL's segment dead). The mid-round
  test is the only test that fails without them.

## For later milestones

**M12 (eviction, tier).**
- `keep_store` lives only in the intent (the intent's `keep_store` byte, `StoreRole`); a **durable tier setting is an M12 FREEZE item** (the FZ2 `tier` key). A restart of a class C add runs
  step 6 from the intent; after the intent is cleared nothing remembers the choice.
- `EvictionSwitch` is called once, after the CONFIG is local and `after_mode` was hit, before the intent is cleared; `NoEviction` is the seam until then.

**M13 (attach, import).**
- Class C restart (a local CONFIG naming the backend) leaves the lease and the publisher to the attach path: M9 only finishes step 6 and clears the intent (`finish_resumed`);
  the first R4 and the lease are M13's (and M16's wiring).
- `ConfigSlotOccupied` is unreachable in a valid chain: the engine's `adopt` refuses a lower epoch, so a lower-epoch occupant at the CONFIG slot gives a typed `Control{adopt}` stop with
  the hold kept (the test `add_config_slot_taken_by_a_lower_epoch_commit_is_adopted_or_stops_typed` pins both outcomes). The variant stays as the documented reason.
- The prefix check (`bucket::check_prefix`) lists only the known directories (`commits`, `segments`, `map`, `index`, `gc`) and HEADs `head`; an **unknown key at the volume root is
  invisible to it**. Decide whether import and fsck must refuse one.
- M-4b proves an existing data object larger than 1 MiB by its tail only (footer and trailer ranged GETs against the local ones); **a difference confined to the middle is not
  detected** (design rule: whole object up to 1 MiB, tail above). Objects this process uploaded are trusted without it.
- The bench importer (`backendadd_common/import.rs`) is the shape of M13's: discover and verify, download every object of the bucket (the index is rebuilt by the open), install, open at
  the next epoch, read the device. The window of the bucket starts at the chain floor, so the import's local commits start there too.

**M14 (bucket GC).**
- N-9: orphans of slid windows and aborted barriers carry epoch 0 ids; stray commits may sit below the floor with holes (a copy that was aborted and not resumed leaves its
  objects, `Aborted` says it may reuse them with a content proof, and `abandon()` leaves them for the operator).

**M16 (wire).**
- A typed `StackError` variant for add errors: today the stack reports `StackError::Invalid` with the `AddError` text.
- The production `LiveSetSource` (the stack builds it over its own handles, as `backendadd_common/liveset.rs` does over the bench's) and **re-run
  `add_with_churn_gc_holds_objects` against it (S-10)**; F-E1 (the peak figure) belongs in the same review.
- N-9 / S-10 notes of the design: the B2 mark runs under the hold with fixed roots; the status reports `outage_exposure` (a bucket outage past validity plus grace after the flip gives
  `EROFS`, one way until restart).
- The CLI prints `PLAIN_BACKEND_WARNING` and passes `ack_plain`; the notice for a key-file-only integrity volume is in the preflight's `notices` (G14).

**M17 (conformance).** `backendadd_minio` must run, not skip: it prints `SKIPPED backendadd_minio` without the `LUNIX_S3_TEST_*` variables and returns; M17 asserts the cell ran.
`LUNIX_BACKENDADD_MINIO_SCALE` divides the three sizes (smoke); the gate runs at 1.

**Known flake.** `fanout_256_volume_round_trips` (`lunixd`, stack tests) failed once during run D with `Store Busy "volume lock"` and passed on the rerun; not seen since, not
caused by this branch (the test does not open a backend add).

**Test infrastructure.**
- A failing assertion with a live `Publisher` or renewer on virtual time **hangs** unless the session ends through the bench's `Run` guard, `with_clock_kick` or `pumped(...)`
  (`backendadd_common/flip.rs`, `world.rs`): their threads sleep on the manual clock and notice a stop only when it moves. Every test of this branch does; a new test must.
- `tools/remote.sh fmt` does not pull glob-named test files (`tests/backendadd_*.rs`) back: run `tools/remote.sh run cargo fmt --all`, pull the changed files by name, and check
  `cargo fmt --all --check` before committing.
- `tools/remote.sh cargo` adds `-j` itself: do not pass one.

## Commits

`main` 1116affc to the commit before this report, oldest first (the `deps:` commits are one per crate, the lock and the manifest together in each, so every commit builds with
`--locked`; the stack's manifest and ownership lines follow their `deps:` commits):

| commit | title |
|---|---|
| `a4b61f53` | deps: add lunix-engine =0.1.0 for backendadd |
| `b4e5cc6a` | deps: add lunix-space =0.1.0 for backendadd |
| `e8d866c0` | lunix-sync: dev-dependencies lunix-engine and lunix-space for the backendadd tests |
| `1b8db0ba` | ownership: [backendadd] test bench directory and lunix-sync manifest |
| `f5afd3cb` | backendadd: intent record |
| `143ddac7` | backendadd: errors, status, points scaffold |
| `3fbe1a1f` | backendadd: preflight (step 0) |
| `29af4d39` | backendadd: volume and keyring objects (steps 1-2) |
| `39f7fb6f` | backendadd: lease (step 3) |
| `ef28ab72` | backendadd: switchable authority, observer, pressure, pins (S-3) |
| `eb3cd919` | publish: Publisher::begin seeds pub_admitted and prev_admitted |
| `3ed67da6` | backendadd: BackendAdd session (steps 0-3 folded) |
| `498e6110` | backendadd: copy holds and held bytes |
| `e667b8c8` | backendadd: bulk copy rounds (step 4) |
| `e481fe39` | backendadd: add_intent_open_holds_until_slot_read on the real engine |
| `a4ce342f` | backendadd: barrier, hold, delta, commits (step 5 up to 5a) |
| `38d0cfc2` | backendadd: barrier, health, flip and EPOCH (5b) |
| `65f18622` | backendadd: barrier, CONFIG, confirm and finish (5c-5d) |
| `7d90e972` | backendadd: the arm order of the wrappers is observable |
| `507cad44` | backendadd: tests fail instead of hanging on a live publisher |
| `69ad1e3e` | backendadd: rustfmt the test files |
| `9a610a92` | backendadd: resume driver |
| `a4bb3b6f` | deps: add lunix-s3 =0.1.0 for backendadd |
| `cb6f7d1e` | deps: add lunix-s3fault =0.1.0 for backendadd |
| `f6c13435` | deps: add lunix-sync =0.1.0 for backendadd |
| `d24cc0df` | lunixd: depend on lunix-sync, dev-depend on lunix-s3 and lunix-s3fault |
| `e22a3d5c` | ownership: [backendadd] lunixd manifest |
| `068d8804` | lunixd: stack opens volumes with switch wrappers, waker, shared clock, held-open state |
| `922a3fad` | backendadd: eviction seam (step 6) |
| `895da394` | backendadd: bench for the real space gate |
| `6dea4b9d` | backendadd: the space rule on the real gate |
| `a55cb420` | backendadd: import bench |
| `b02db322` | backendadd: the add under seeded writes |
| `e915cb52` | backendadd: churn under the real collector |
| `ba1712d7` | backendadd: add_barrier_bounded on virtual time |
| `ad80359c` | backendadd: add_zero_commit_chain |
| `5360b6d1` | backendadd: the kill matrix at the store |
| `9c339195` | backendadd: the MinIO cell |

The last commit is this report with the `[backendadd]` ownership addition (four lines, none removed). Runs A to D: the commits up to and including `922a3fad` (C0 to C13); run E: `895da394` to `9c339195` (C14) and this report (C15).
`e481fe39` (holds, copy), C `a4ce342f` to `69ad1e3e` (barrier, flip, finish), D `9a610a92` to `922a3fad` (resume, the stack, the seam), E `895da394` to `9c339195` and this report.

## Not run

- `fsck --bucket` (M15) and import (M13): not merged; the bench's own importer stands in.
- The MinIO cell on the benchmark host (the lead's); it ran once at full scale on the build host's throwaway container.
- fio and provider cells (not M9's).

## Remote disk use

`target/` was checked between the per-crate steps and between the feature steps: peak 31.6 GiB (after `lunixd`'s tests), removed whenever it passed 30 GiB (twice) and at the end of the run;
the release steps of the `lunixd` stack peaked at 21.8 GiB on a fresh `target/`. The MinIO smoke runs used a throwaway container that was removed with its data.
