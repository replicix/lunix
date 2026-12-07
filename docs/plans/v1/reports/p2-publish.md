# Report: p2 M7 `publish` (the upload pipeline and the order of publication)

## Header

- Milestone M7 `publish`, branch `p2/publish`, base `fc770c47` (main with M6 and its follow-up; the work started on `0b2b021c` and was
  re-applied on the newer main without conflicts). Final commit: the one that adds this report (id in the final message). Fix round 2026-12-07 for Fable 21 and Opus 22 appended to the branch (no history change).
- Date 2026-12-07. Kernel 7.0.0, 16 CPUs on the shared host, builds `-j 4`, rustc 1.98.1, no root. fio and MinIO were not used.
- Backends the tests ran against: the fault store (`FaultyStore` over `InMemory`, default preset) through the real blocking
  `lunix_s3::Backend`; the publisher and the lease on a `ManualClock`. No MinIO and no provider cell belongs to M7; nothing was skipped for lack
  of credentials.
- Design: `m7-publish-design.md` of the lead's directory (sections 16 and 17 are the stage 2 amendments and the as-built differences). The Fable
  design review (3 MUST, 9 SHOULD, 7 NIT) is folded in; the table at the end maps each finding to a commit.

## What is built

`crates/lunix-sync/src/publish/` (blocking code on `Backend`; owned threads: one `main`, up to 32 upload workers, one `head`, one `evidence`):

| module | contents |
|---|---|
| `mod.rs` | `Publisher` (`open`, `begin`, `drain`, `confirm`, `observer`, `pins`, `pressure`, `state`, `status`, `rpo_age`, `shutdown`), `PublishState`, `StopReason`, `PublishError`, the gate (`Shared::permit`), the three trait objects of one `Arc` |
| `net.rs` | the only file that sends a request; every call takes a `Permit` that only the gate mints |
| `core.rs` | the main thread: level-triggered scan of the local commit store, P2 dispatch in commit order, P3 (`put_commit`, the 412 read-back), control-commit confirmation |
| `commit.rs` | `decide_occupant`, the pure 412 table (unit-tested) |
| `account.rs` | P5 (floor and `max_epoch`, hint, pin drop, notes) and the drain rate |
| `pool.rs`, `aux.rs` | the object workers; the `head` thread (P4), the evidence thread (P6), `bucket_gc_high` |
| `deps.rs`, `hint.rs`, `local.rs`, `points.rs` | the four publisher-owned seams (`LocalObjects`, `AdmittedBytes`, `PublishPoints`, `SyncHintStore`), `state/sync`, `FsLocalObjects`, `POINTS` |

Outside the module (the `publish` block of `tools/ownership.toml`, additions only; the one-line `paths` became a list that keeps the three original entries):

- **EPOCH handoff (lead ruling M-2).** `EpochConfirmed::slot()` (`chain/claim.rs`: one field, one accessor; `chain_claim` asserts it equals `Claimed::seq()`).
  `Publisher::confirm(&token)` checks the token against the authority, requires the slot to be the one right after the published tip (`SlotMismatch`
  otherwise: an EPOCH above an undrained backlog) and goes `Live`. The publisher never PUTs a control commit: the main thread confirms a local
  EPOCH/CONFIG by GET and byte equality, anything else stops with `ChainDiverged`.
- **G12 seam (S-5, Q4).** `GcStateStore::seed_pass_floor(high)` and `next_pass()`, **no default body**, implemented by `lunix-store`, the testkit `MemStore` and the trivial
  fixture; the collector takes its pass from `next_pass()` (one line in `lunix-gc/src/collector.rs`); contract test `seeded_pass_floor_raises_the_next_pass` for every
  implementation. `publish::bucket_gc_high(&Backend)` is the one LIST of `gc/` the attach runs to feed it.
- `CommitPublished.index_runs` doc (Q1, D2): the publisher ignores the field and reads the lists from the commit it uploads.

## Gates

Numbers are from `tools/ci.sh` on the final tree, run detached on the host. The gate commands are the test names below (`tools/remote.sh cargo test -p lunix-sync --test publish_*`).

| gate item | test | rule | measured | result |
|---|---|---|---|---|
| order, 200 seeds x 2 chunk sizes x 3 modes | `publish_order::order_no_commit_before_its_objects_{encrypted,integrity,plain}` | every applied `commits/<n>` PUT after the applied PUT of each object it names (or an object standing before the run), ascending slots, one applied PUT per slot, seeded faults (`Status` 500/503/409, `Timeout`, `AppliedThen`, `AppliedThenTimeout`, `Latency`, a partition), pins empty and chains equal at the end | 1 200 runs (400 per mode), 0 violations, each run's checker saw at least 12 commit PUTs and a named object, 14.3 s for the three tests together (they run in parallel) | pass |
| the checker's falsifiers | `checker_rejects_*` (commit before its object, descending and repeated slots), `checker_accepts_*`, `checker_ignores_unapplied_attempts` | S-6a: synthetic bad logs | 4 of 4 | pass |
| restart at every crash point, hits first, middle, last | `publish_crash::restart_resumes_from_bucket_truth_{encrypted,integrity,plain}` | every name of `POINTS` x {first, middle, last hit} (`head.after_put` first only: its count depends on virtual time) x 2 chunk sizes x 3 modes, then a kill at the fault store's `s3.put.after_apply` for **every** PUT of the counted workload (26 per run, `head` excluded); each cell must end by the kill (`Run::Died`, kill flag set), examines the dead publisher's pins, floor and hint, then restarts on the same local state and bucket: bucket == local byte for byte, each `commits/n` applied once (store check), order check over both runs, no pin left, the invariant probe (pins, floor and hint against the bucket) clean and evaluated | 312 cells, 0 failures: per (mode, chunk) 26 point cells + 26 after_apply cells = 52, six runs; 27-33 probe evaluations in each counting run; 107.5 s for the three tests together; falsified three ways (floor raised before the PUT, remote-hash compare removed, control commits confirmed on a 404 or a different body): each mutant fails its test | pass |
| the list of points | `every_crash_point_is_hit_by_the_workload_and_listed`, `points_is_the_list_of_the_sources` | S-7, N-5: each name hit at least once; `POINTS` equals the `point!` sites found by walking `src/publish/` | 10 of 10 points | pass |
| 412 table | `commit_412_equal_bytes_is_success`, `commit_412_higher_and_equal_epoch_fence`, `commit_412_lower_epoch_is_diverged`, `decide_occupant` unit test | equal bytes published; epoch >= lease epoch fences (higher and same-epoch rival) with the pin kept and no request after; lower epoch is `ChainDiverged`, not a fence | 3 + 1 | pass |
| wrong size | `object_exists_wrong_size_stops` | `SizeMismatch`, object not overwritten, no commit PUT, pin kept | 3 modes | pass |
| base proof (M-1) | `begin_refuses_a_base_the_bucket_lacks`, `confirm_refuses_an_epoch_above_an_undrained_backlog` | `BaseMismatch` for a missing commit and for a wrong hash; no pin dropped, no PUT sent | 2 of 2 | pass |
| handoff (M-2) | `control_commit_is_confirmed_not_put`, `restart_with_backlog_publishes_then_epoch` | one PUT of `commits/<epoch slot>` from the handle (the claim's), confirmed by GET; the first FULL after the claim is at EPOCH + 1; backlog before EPOCH, backlog keeps its epoch, EPOCH carries the new one | 3 modes x 2 chunk sizes | pass |
| raced backlog (M-3) | `backlog_raced_then_begin_again` | `Raced` returns `Idle`; the same three `Arc`s, `begin` again, roots match the store, a FULL fed afterwards publishes | 1 of 1 | pass |
| pins | `pin_dropped_only_after_confirm`, `lagging_publication_pins_everything` | the root of the commit in flight is present at `before_put`, `after_put`, `after_floor`, `after_hint` and the bucket holds the commit from `after_put` on; six unpublished FULLs with `retain_last = 2` keep every object, heal and drain free them | 3 modes; 6 commits | pass |
| B_max | `s3_down_unsynced_grows_then_throttles_at_bmax`, `bmax_paced_band_rate` | unsynced never above `B_max` + one cut + 1 MiB; stall at `B_max`; level-triggered resume; admitted rate within +-20 % of the drained rate in the band | `B_max` 64 MiB, cut 8 MiB, write 1 MiB: bound `B_max` + 8 MiB + 1 MiB holds in 2 modes; the band test measured admitted/drained within 0.8-1.2 | pass |
| evidence, head, hint | `evidence_uploaded_verbatim`, `evidence_lost_is_tolerated`, `head_best_effort`, `the_hint_follows_publication_and_damage_is_ignored`, `the_pass_floor_seeded_from_the_bucket_avoids_the_collision` | verbatim, create-only, 412 compares sizes (`evidence_collided`), a failing head never blocks, at most one head per virtual second | 5 of 5 | pass |
| fence | `fence_stops_everything` (S-4 wording), `puts_park_while_fencing_and_resume_after_the_lease_heals`, `fencing_past_the_grace_stops_for_good`, `backlog_has_no_head_or_evidence_until_confirmed`, `permit_is_the_only_door` | after a latch no call for a key never touched before is started beyond the calls already inside the client; no request while `Fencing`; resumes `Live`; head and evidence wait for the confirmed EPOCH; no Backend write outside `net.rs` | 5 of 5 | pass |
| model trace | `publish_trace::publish_with_the_old_owner_fenced_mid_way_replays` | the model's F6-shape trace (A's commit PUT held in flight, B steals, claims, A's PUT lands as a 412 and fences A) stepped through `LunixModel::next_state`; the bucket chain compared after every step, A's phase and pins at the settled ones | 2 modes | pass |
| throughput | `publish_throughput::throughput_vs_goodput` | >= 80 % of a store that accepts 4 segments of 16 MiB per second (`Fault::Throttle`, `upload_share` 1.0) | 24 segments of 16 MiB in 5.2 s against a cap of 4 per second | pass |
| `tools/ci.sh` | `tools/remote.sh run-detached ci.log bash tools/ci.sh` | fmt, clippy `-D warnings`, workspace tests, feature edges, ownership | `ci: all green`; the workspace test step: 2 333 passed, 0 failed, 52 ignored (the extra ignored test is the model search `explore_the_backlog_row`) (phase 1 and provider cells); fmt and clippy `-D warnings` clean; the `crashpoints` steps of the other crates unchanged and green | pass |
| `check-features`, `check-ownership` | in `ci.sh`; git mode by hand | host mode and git mode against the merge base with `origin/main` | `check-features: ok`; `check-ownership: publish ok (38 changed paths)` in host mode, and in git mode against the merge base with `origin/main` (no `Cargo.toml`/`Cargo.lock` change remains on the branch) | pass |

## Decisions taken (beyond the design note)

1. **Comparison with the lease epoch** (D1, Fable-confirmed): a lower-epoch occupant is `Raced` (not a fence) while no EPOCH of this attach is below the slot, `ChainDiverged` above it; decided by slot (N-1), not by a state flag.
2. **Backlog and control commits.** In `Backlog` a local EPOCH/CONFIG above the tip makes the main thread wait for `confirm` (the claim installs it before the publisher is told); after `confirm` it is GET-confirmed, anything else stops. The result is the same stop M-2(b) asks for, without a false stop in the window.
3. **HEAD first** for every recovered, retried and `put_large` object, and for everything not provably fresh (S-2, S-3): fresh = id epoch equals the lease epoch, the commit came through `committed()`, and a run is not named by the previous commit.
4. **`evidence_high` survives an epoch change** (it counts local pass numbers). N-6 as worded would re-upload up to 1 024 objects at each attach; the field is listed under FZ4 below.
5. **No `set_waker`**: the gate polls on the clock (at most `min(ttl/10, 1 s)`), so M8 keeps the set-once waker.
6. **`AuthorityMoved`** (unreachable in phase 2) latches the authority `Fenced` (`note_commit_lost(u64::MAX)`), so admission stops like a fence (N-2).
7. `StopReason::is_fatal()` is true only for `LocalObjectMissing` and `FloorFork` (N-3); the other stops let `B_max` stall the volume and name the reason in the status.
8. Constants: `WAIT_SLICE` 1 s, `BELL_TIMEOUT` 100 ms (condvar wake-up of a level-triggered loop), `MAX_UPLOAD_WORKERS` 32 (ruled), `EVIDENCE_PER_SEC` 16 and `HEAD_MIN_GAP` 1 s (the plan's).
9. The tests drive time with a pump thread that moves the `ManualClock` only while a thread sleeps on it (N-4); `bmax_paced_band_rate` uses a real-time pump.

## For M8 and M13 (Q11 and S-9)

- One `Publisher` per engine open; wire `observer()`, `pins()`, `pressure()` at engine open. **No collector and no index merge retire before `begin`**; **no eviction while `Claiming`**.
- C7 must **not** raise the rollback floor when a backend exists: P5 is the only raiser after the attach's own raise.
- `AdmittedBytes::admitted()` is per attach and **starts at the replayed journal bytes above the last cut** (S-9), else the `B_max` bound is off by the tail.
- The attach calls `bucket_gc_high` and `GcStateStore::seed_pass_floor` before the first pass; reconcile calls `begin(&ReconciledTip)` after (a)-(e), `drain(local tip)` for the backlog, `EpochClaim::claim`, `Authority::confirm`, `Publisher::confirm(token)`; `Raced` means reconcile again and `begin` again on the same publisher.
- `PublishState::is_fatal()` drives the read-only alarm; the status reads `Publisher::status()` (state, `authority_tip`, `unsynced`, `drain_rate`, `pinned`, counters).
- A control commit (M9) is sealed only after `drain(local tip)` under the `ControlHold`, and the hold is not released while its PUT is ambiguous (Fable, lead list).

## Spec gaps found

- The plan's M7 text says an occupant "with epoch > ours or equal" fences; with a backlog "ours" must be the lease epoch (D1). The text should say so.
- `GcStateStore` had no way to number passes above the bucket's `gc/` (G12): added (above).

## FREEZE items found

None beyond the signed ones. FZ4: `state/sync` is `version u8 | epoch u64 | tip u64 | tip_hash 32 | evidence_high u64 | BLAKE3-256 of the preceding bytes`, 89 bytes, written by temp file, `fdatasync`, rename, directory `fsync`; **`evidence_high` is a field beyond the plan's `{epoch, authority_tip, tip_hash}`** (hint only, damaged or absent = no hint, never an error).

## rust-skills (digest) conflicts

None that change behaviour. Test code uses `expect`/`panic!` as the repository's test style does.

## Skipped or not run

- `throughput_vs_goodput` uses the fault store's `Throttle` (requests per second) as the cap, not a byte-rate wrapper; the segments are 16 MiB.
- MinIO and provider cells: none belong to M7. Request counts per cell were not recorded (the counters are in `Publisher::status()` and asserted where they matter).
- NITs: all taken except N-6 in part (decision 4); the S-6 "weakened publisher" falsifier is the synthetic-log checker tests, not a weakened build of the publisher.

## Crash points added

`sync.enqueue.after_pin`, `sync.upload.after_segment`, `sync.upload.after_pack`, `sync.upload.after_run`, `sync.commit.before_put`, `sync.commit.after_put`, `sync.head.after_put`,
`sync.account.after_floor` (new, D3), `sync.account.after_hint`, `sync.evidence.after_put` (each a `lunix_iface::crashpoint!` plus the `PublishPoints` hook; `POINTS` is checked against the sources).

## New local-only files

`state/sync` (FZ4, above).

## Remote disk use

Well under the 40 GiB budget; `target/` is removed after this report.

## Fable design-review outcome (review 20)

| finding | resolution |
|---|---|
| M-1 base proof | `begin` GETs `commits/<k>`, authenticates it and compares the hash with the local commit and with `base`; `begin_refuses_a_base_the_bucket_lacks` |
| M-2 control commits | the publisher never PUTs a non-FULL; `EpochConfirmed::slot()`; `control_commit_is_confirmed_not_put`, `confirm_refuses_an_epoch_above_an_undrained_backlog` |
| M-3 `Raced` | one publisher per open, `Raced` returns to `Idle`, `begin` callable again; `backlog_raced_then_begin_again` |
| S-1 | `Present` from the newest FULL at or below `k`; P5 keeps what later entries name |
| S-2, S-3 | fresh rule; HEAD first for `put_large` |
| S-4 | `fence_stops_everything` asserts only what is true |
| S-5 | evidence 412 compares sizes; `seed_pass_floor` without default body and its contract test |
| S-6 | checker falsifiers; the checker runs over every handle and restart; the invariant probe at every hook hit. The standing falsifier is the synthetic bad logs (the shipped publisher has no weakened mode) |
| S-7 | `s3.put.after_apply` kills; every `POINTS` name hit at least once |
| S-8 | the live-fence trace; the Backlog row has no model replay (see Skipped) |
| S-9 | in "For M8" |
| N-1 to N-7 | N-1 `decide_occupant`; N-2 decision 6; N-3 `FloorFork` error-logged and fatal; N-4 pump; N-5 source walk; N-6 partial; N-7 `prev_admitted` |

## Fix round (Fable 21: Go, 0 MUST, 9 SHOULD, 10 NIT; Opus 22: 0 MUST, 9 SHOULD, 10 NIT; lead rulings)

Tip and counts are in the final message. New behaviour and tests, by finding:

| finding | resolution |
|---|---|
| Fable S-1, S-2, Opus S8 (the crash gate measures what it claims) | `publish_crash.rs` rewritten: a cell must end by the kill (`Run::Died`; any other end is a failure with its reason), asserts the kill flag, evaluates the invariant probe once on the dead publisher before the restart and asserts it evaluated at least once; the `after_apply` loop runs exactly the counted number of PUTs (26) and asserts each is a cell; `check_order_n` fails when it saw fewer commit PUTs than expected or no named object. Real per-cell counts: 312 cells, in the table above |
| Fable S-3 (FZ6 pinned) | the probe also checks that the floor and the hint name a commit the bucket holds with that hash. Falsified: raising the floor in front of the commit PUT makes `every_crash_point_is_hit_by_the_workload_and_listed` fail |
| Fable S-4 (M-1's byte compare) | `begin_refuses_a_foreign_commit_at_the_base`; falsified: removing the remote-hash compare fails it |
| Fable S-5 (M-2 rows) | `a_local_control_commit_the_bucket_lacks_stops_without_a_put`, `..._that_differs_from_the_bucket_stops`, `a_config_commit_in_live_is_confirmed_by_get`; falsified: confirming on a 404 or a different body fails the first two |
| Fable S-8 | the epoch is judged before the parent in `decide_occupant`; unit row for a higher epoch with another parent |
| Fable S-9, Opus S5 | after 412 then GET 404: back off (counted), re-check the lease through the gate, HEAD the slot above; a commit there stops with `ChainDiverged`; `a_slot_that_vanishes_below_a_later_commit_is_not_sent_blind` |
| Opus S1, Fable N-1 | the state byte has one writer lock and a fixed precedence (Dead > fatal Stopped > Fenced > Stopped); `confirm`/`go_idle_raced` are guarded transitions; `confirm` in another state names it (`NotBacklog`, `Stopped`, `Fenced`) |
| Fable S-6, S-7, Opus S2 | `committed()` below the published tip adds no pin or edge (P5 drops the pin and raises `tip_plus1` under the pins lock, prunes `edges`); `begin` replaces the pin set under the pins lock and keeps pins above the highest listed commit |
| Opus S3, S4 | a drop guard in every thread body stops publication with a reason when the thread panics; a failed spawn stops and joins the threads already started |
| Opus S6, Fable N-5 | one writer of `state/sync` at a time (snapshot and store together) |
| Opus S7 | enforced: a worker takes its object's bytes from a budget at pop time, so resident bytes are the budget plus one object |
| Opus S8 (rest), N10 | the 412 equal test asserts the read-back path ran; the empty seeding test is gone; the collector's pass number is tested against the real collector (`seed_pass_floor(500)`, evidence above it); `check_order` runs in the B_max test |
| Opus S9 | `s3_down_...`: the writer ignores the level, the publisher's figures are exact (`unsynced == admitted`, level changes at 48 and 64 MiB), and the stall ends within 1 s of virtual time after the first success; **the bound "B_max + one cut + 1 MiB" belongs to the gate that holds writes (M8, `bmax_throttle_end_to_end`)**, not to the publisher; the paced band is still one fill level, measured over 4 real seconds on a pumped virtual clock (**not three levels**); the fence tests count started calls (`counters.permits`) and allow 0 after the latch (calls inside the client may finish), the lease-`Fenced` variant counts too; sleeps used as proof of absence are replaced by "a thread is asleep on the clock" except `backlog_has_no_head_or_evidence_until_confirmed` (a bounded 300 ms, three wake-ups of the aux threads, with the counters asserted) |
| lead 6a (Backlog row on the full M2b model) | `the_backlog_row_replays_on_the_full_model`: a 24-step trace found by `explore_the_backlog_row` (ignored, breadth first, `Family::Procs`, 8 s) is replayed on the real code: A cuts an unpublished FULL and crashes, B takes the lease, A restarts at a higher epoch and sends its backlog, B's lower-epoch EPOCH lands first, A gets `Raced` (the model's `reconciled = false`), reconciles (d) and claims its own EPOCH; the bucket chain is compared after every step |
| lead 6b (real collector) | `publish_gc.rs`: the collector's own test volume (real map, index, packs, FULLs; its harness included by path, not copied); a control run without pins frees segments; with the publisher's roots and the bucket away nothing of the six FULLs is freed and every commit object stays; after the heal the roots go and the same segments are freed; the pass after `seed_pass_floor(500)` numbers above 500. Dev-dependencies `lunix-gc` and `lunix-map`: `deps: add lunix-gc =0.1.0 for publish`, `deps: add lunix-map =0.1.0 for publish` (lock only), the manifest in its own commit |
| lead 6c (ownership) | the original one-line `paths` of `[publish]` restored; the new paths are a second `paths =` key; the diff removes 0 lines |
| lead 6d | `evidence_high` is dropped when above `next_pass() - 1` (the newest local pass or the seeded floor) |
| Fable N-8 | P3 checks that the commit's parent hash is the published tip's |
| Fable N-2 | the pin test asserts the root of the commit in flight (the lowest) and the bucket's bytes at the four points |
| Fable N-3 | exact: started calls are counted |
| Opus N1, N2, N3, N7, N8 | lock-order doc; `NotBacklog`; `Permit::mint` is in the grep test; the clippy allow has a reason; the import silencers and dead loops are gone |

NITs not done, with the reason: Fable N-4 (a GET and byte compare on an equal-size evidence 412: evidence only, a collision is counted by size), N-6 (a status reason for a waiting control commit: needs a status field the engine does not read yet), N-7 (floor above a published commit: M8's list, below), N-9 (`local.rs` threshold: harmless, `put_large` is correct for any size); Opus N4 (a local `Io` retried silently in the worker: consistent enough, a log line is not worth a counter), N5 (`gc/` listed every 100 ms: a readdir), N6 (`StopReason::Local` carrying remote errors: wording), N9 (the replay compares pins at the end only).

Added to the M8 list: with C7 no longer raising the floor, a floor **above** a commit just published means "publishing below the floor" and should stop (Fable N-7); `begin` is called under the coordinator hold (S-7 keeps late pins, but the engine should not cut during reconcile).

## Follow-up (Fable re-check of 797654ad: R-1, R-3 and NITs)

Branch `p2/publish-r1` on main `04ea9e94`. `tools/ci.sh` green: workspace step 2 340 passed, 0 failed, 52 ignored; `check-features` ok; `check-ownership: publish ok (10 changed paths)` in host and git mode, 0 lines removed from `tools/ownership.toml`; fmt and clippy `-D warnings` clean. Additions only; no format, iface or ownership change (the new test file matches `publish_*.rs`).

| item | resolution |
|---|---|
| R-1 | a retryable error of the HEAD of the slot above is retried in place (counted, backed off); it never falls through to the PUT. `a_failed_look_above_a_vanished_slot_is_retried_not_skipped` (the HEAD fails for longer than the client retries; exactly one PUT of the slot) |
| re-PUT branch | `an_empty_slot_above_a_vanished_one_is_sent_again` (412, 404, slot above empty: second PUT, then the lower-epoch occupant ends it) next to the existing slot-above-occupied `ChainDiverged` test |
| R-3 | `publish_followup.rs`: `a_late_committed_below_the_published_tip_adds_no_pin_and_no_edge`, `begin_keeps_a_pin_above_everything_it_listed`, `a_thread_that_panics_stops_publication_with_a_reason`, `the_workers_hold_at_most_the_budget_plus_one_object`; unit test `terminal_states_have_a_fixed_precedence` (Dead > fatal Stopped > Fenced > ordinary Stopped, so a `FloorFork` after a fence shows). `PublishStatus` gained `edges` and `reading_max` (read-only figures) |
| NIT begin | `begin` returns the stop, fence or kill that won the race instead of `Ok` |
| NIT tip order | `note_published`/`note_tip` come before `tip_plus1` rises (with the pin drop, under the pins lock) |
| NIT P3 bytes | `fill` stores the hash of the commit bytes it read; P3 re-reads and stops (`ChainDiverged`) when the hash differs, so the bytes PUT are the bytes whose parent link was compared |
| NIT crash counting | the comment in `publish_crash.rs` states that the fault store counts `head` PUTs too and why `c.puts` leaves them out; no cell is claimed for the last `head` PUTs |
| NIT replay | the Backlog-row replay asserts that no root is left after the second `begin` |

Hand-weakened variants tried (each applied to the tree, tested, restored; no knob in shipped code), each failed its test: the HEAD error falling through (`break`) fails the R-1 test; removing the tip check in `committed()` fails the late-committed test; a plain pin replace (dropping the pins above the listing) fails the begin test; ranking a fatal stop like an ordinary one fails the precedence test; a no-op panic guard fails the panic test (60 s wait); an always-fits pop gate fails the budget test.

For later (M14/M15): R-2: once a remote deleter exists, slots `n` and `n+1` can both be gone below `chain_floor` and the HEAD of the slot above says empty, so the PUT is `Created` and P5 raises the floor to a commit off the chain; M14 must keep the newest EPOCH slots, or the publisher must stop on any vanished occupant (nothing legitimate empties a slot above the owner's tip). Not changed here.
