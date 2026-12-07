# Report: p2 M7 `publish` (the upload pipeline and the order of publication)

## Header

- Milestone M7 `publish`, branch `p2/publish`, base `fc770c47` (main with M6 and its follow-up; the work started on `0b2b021c` and was
  re-applied on the newer main without conflicts). Final commit: the one that adds this report (id in the final message).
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
| order, 200 seeds x 2 chunk sizes x 3 modes | `publish_order::order_no_commit_before_its_objects_{encrypted,integrity,plain}` | every applied `commits/<n>` PUT after the applied PUT of each object it names (or an object standing before the run), ascending slots, one applied PUT per slot, seeded faults (`Status` 500/503/409, `Timeout`, `AppliedThen`, `AppliedThenTimeout`, `Latency`, a partition), pins empty and chains equal at the end | 1 200 runs (400 per mode), 0 violations, 14.4 s for the three tests together (they run in parallel) | pass |
| the checker's falsifiers | `checker_rejects_*` (commit before its object, descending and repeated slots), `checker_accepts_*`, `checker_ignores_unapplied_attempts` | S-6a: synthetic bad logs | 4 of 4 | pass |
| restart at every crash point, hits first, middle, last | `publish_crash::restart_resumes_from_bucket_truth_{encrypted,integrity,plain}` | every name of `POINTS` x {first, middle, last hit} x 2 chunk sizes x 3 modes, then every `s3.put.after_apply` nth (the process dies after the bucket applied a PUT) until the workload has no more; restart on the same local state and the same bucket converges: bucket == local byte for byte, each `commits/n` applied exactly once across both runs, the order check over both, no pin left, the S-6c invariant (every local FULL not in `roots()` is byte-equal on the bucket) at every hook hit | 106 cells per mode (the `Plain` run counted them: 10 points x up to 3 hits x 2 chunk sizes, then the `after_apply` kills), 0 failures, 106 s for the three tests together | pass |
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
| `tools/ci.sh` | `tools/remote.sh run-detached ci.log bash tools/ci.sh` | fmt, clippy `-D warnings`, workspace tests, feature edges, ownership | `ci: all green`; the workspace test step: 2 328 passed, 0 failed, 51 ignored (phase 1 and provider cells); fmt and clippy `-D warnings` clean; the `crashpoints` steps of the other crates unchanged and green | pass |
| `check-features`, `check-ownership` | in `ci.sh`; git mode by hand | host mode and git mode against the merge base with `origin/main` | `check-features: ok`; `check-ownership: publish ok (34 changed paths)` in host mode, and in git mode against the merge base with `origin/main` (no `Cargo.toml`/`Cargo.lock` change remains on the branch) | pass |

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
- The model's `Raced` row (`reconciled = false`) cannot be reached in the narrowed M2 model (it needs per-process requests, `procs`); it has no model replay (see Skipped).

## FREEZE items found

None beyond the signed ones. FZ4: `state/sync` is `version u8 | epoch u64 | tip u64 | tip_hash 32 | evidence_high u64 | BLAKE3-256 of the preceding bytes`, 89 bytes, written by temp file, `fdatasync`, rename, directory `fsync`; **`evidence_high` is a field beyond the plan's `{epoch, authority_tip, tip_hash}`** (hint only, damaged or absent = no hint, never an error).

## rust-skills (digest) conflicts

None that change behaviour. Test code uses `expect`/`panic!` as the repository's test style does.

## Skipped or not run

- **Real collector in `lagging_publication_pins_everything` (Q8).** The `lunix-gc` dev-dependency was granted, tried and dropped (history rewritten, no `deps:` commits remain): the test applies the iface rule (`retain_last` plus every `Unpublished` root) itself. M8's `unpublished_pin_with_real_gc` is the real-collector test.
- **S-8 as a model replay for the Backlog row.** Not possible in the narrowed model (above); the code path is `backlog_raced_then_begin_again` and `decide_occupant`'s unit test. The gate's trace ("publish with the old owner fenced mid-way") is replayed.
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
