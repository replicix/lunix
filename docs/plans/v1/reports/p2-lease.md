# Report: p2 M6 `lease` (ownership of the volume)

## Header

- Milestone M6 `lease`, branch `p2/lease-m` (the clean-deps series; `p2/lease` is the first series and is left as it was), base `c621a47e` (main with M5 and M2b). Final commit: the one that adds this report.
- Date 2026-12-07. Kernel 7.0.0, rustc 1.98.1, builds on the shared remote host, one builder at a time.
- Backends the tests ran against: the fault store (`FaultyStore` over `InMemory`, default preset) through the real blocking
  `lunix_s3::Backend`, on virtual time (`ManualClock`, one shared clock per bucket, one clock per owner in the property and
  replay tests). No MinIO and no provider cell belongs to M6; nothing was skipped for lack of credentials.
- Folded in before coding: the Fable design review (3 MUST, 10 SHOULD, A1-A13 ruled) and the lead's grants (A5 `Claiming`, A8
  deferred, A9 model dev-dependency, A11 `CLOCK_BOOTTIME` with the wall-versus-monotonic probe, M3 identity by bytes).
  Fable and Opus review of the diff follow this report. The design note is `m6-lease-design.md` of the lead's directory
  (section 13 lists the amendments).

## What is built

`crates/lunix-sync/src/lease/` (blocking code on `Backend`; control threads, plus one owned renewal thread):

| module | contents |
|---|---|
| `decide` | the pure acquire decision (`Create`, `Swap`, `Held`, `Exhausted`), strict `now > deadline + allowance` |
| `acquire` | `Acquirer::acquire(floor, mode, own, audit)`: the bounded read / decide / CAS loop, `Normal`, `Wait{max}`, `Steal`, `Reclaim`; two floors (freshness `max(chain, pins)`, mint base also `lease-own` and the highest lease epoch read) |
| `state` | `Authority`: atomics (`valid_until`, the `Fenced` latch, `claiming`), the fence state **derived on every read**, `confirm`, `delete_fence`, `note_commit_lost`, `note_tip`, `note_published`, `set_waker`, `stats` |
| `renew` | `renew_once` (fresh bytes per attempt, `{bytes, sent}` records, byte-equal settle), `Renewer` thread (`STOP_SLICE` 1 s, wall-versus-monotonic probe) |
| `release` | `release`: latches `Fenced`, stops the renewer, settles, CAS `released` |
| `own` | `LeaseOwn`, `OwnRecord` (`state/lease-own`: up to 16 `{epoch, BLAKE3 of the sealed lease bytes}` entries), `FsLeaseOwn` (temp, fdatasync, rename, dir fsync), `MemLeaseOwn` |
| `error` | `AcquireError`, `ConfigError`, `FenceDenied` |

Outside the module (the `lease` block of `tools/ownership.toml`, additions only, 0 lines removed):

- `lunix_iface::clock`: `Clock::sleep` (no default), `ManualClock::sleep` as virtual time with `sleepers()`, `SystemClock::monotonic`
  on `CLOCK_BOOTTIME` (rustix `clock_gettime`; the workspace pin of rustix gains the `time` feature, no new crate); the two other
  `Clock` impls (`TokioClock`, the `lunix-s3` test clock) got a blocking `sleep`.
- `FenceState::Claiming` in `lunix_iface::sync`; `EpochConfirmed::check` refuses it (`TokenError::NotConfirmed`) with a test.
- `lunix-s3fault`: `Fault::StaleGet{back}` (per-key history of replaced versions, objects up to 64 KiB, 16 deep; a batch delete is
  not recorded) with a test.
- `chain_race.rs`: assertions that the adopt of a lower-epoch occupant, the byte-equal own retry and the same-epoch rival
  `Fenced` each happened (counts printed; the last run: see Gates).
- `lunix-sync` dev-dependencies `lunix-model` and `stateright` (F4 and F5 replay).

## Decisions taken (beyond the design note)

1. **State is derived, never ticked.** `fence()` is a few atomic loads and one clock read; `Fenced` latches. A renewal applies only
   with the writer mutex held, the latch open and `now < valid_until + fence_grace`. `valid_until()` is zero once fenced; the raw
   value is `last_valid_until()`; `confirm` and `delete_fence` read the latch last (S4).
2. **Identity is bytes** (M3). A body is "ours" only if byte-equal to a `Sent` record of this tenure; the validity it grants is from
   the **earliest** record with those bytes (M2). A read-back whose version equals the `If-Match` we sent is a stale read: retry,
   never adopt, never fence. A definitive 412 with no matching record is `Fenced`.
3. **No byte reuse.** Every renewal attempt seals fresh bytes; records live until a later success supersedes them.
4. **Floors** (M1). `AttachFloor::fresh()` feeds `open_lease_fresh` only; `lease-own` and the highest lease epoch read raise the minted
   epoch. A failed CAS therefore never makes the lease still in the bucket `LeaseStale`.
5. **`Claiming`** is a unit iface variant (A5). A renewal in `Fencing` returns a claiming owner to `Claiming`, not `Live`, as the model does.
6. **Wall-clock jumps.** `deadline = max(now + ttl, last_deadline)`, and a renewal whose deadline is the max does not extend
   `valid_until` (S1). The `Renewer` compares the wall delta with the monotonic delta each slice (`JUMP_SLACK` 2 s): it renews
   at once, and when the wall ran ahead by more than the allowance it also curtails `valid_until` to now.
7. **`release`** latches `Fenced` first (no write after a release starts); an owner already fenced sends nothing.
8. **One new constant pair**: `STOP_SLICE` (1 s) and `JUMP_SLACK` (2 s), both named and documented; retry spacing is the spec's
   `min(ttl/10, 5 s)`.

## `monotonic()` users and the `CLOCK_BOOTTIME` switch (A11)

`SystemClock` has an arbitrary origin and is never persisted, so the switch changes only how a suspend is counted: it now counts.

| user | use | why BOOTTIME is right or harmless |
|---|---|---|
| `lunix-gc` collector, `mark` | grace, condemn and recheck ages that protect **other hosts** and readers | right: a suspended host must not shorten a grace |
| `lunix-engine` `gc`, `pressure`, `cut`, `full`, `coord`, `engine` | cadence, backoff, yield-to-cuts, stall timestamps | harmless: after a resume a timer is due earlier, never later; stamps are compared with the same clock |
| `lunix-engine` `queue`, `read` | wait and age of parked writes and held reads | harmless: during a suspend no I/O completes either way; the wait that straddles a resume reports the true elapsed time |
| `lunix-space` `gate` | age of the file-system reading | harmless: an old reading is re-read |
| `lunixd` `daemon` | the throttle display's clock | harmless: display only |
| `lunix-s3` `exec` (delete fence), `stats` | the delete fence compares with `valid_until` of the same clock; rates and EWMAs | right for the fence (the lease's own clock); harmless for stats |
| `lunix-s3fault` bucket and tests | virtual clocks, not `SystemClock` | not affected |

## Gates

`tools/ci.sh` on the final tree: **`ci: all green`** on `p2/lease-m` after the fix round, 3 020 tests passed, 0 failed, 65 ignored (the ignored are phase 1, provider and
M2b model cells, none in M6); `check-features: ok`; `check-ownership: lease ok (38 changed paths)` (host mode and git mode against `origin/main..p2/lease-m`); fmt and clippy `-D warnings` clean
(workspace, all targets). Phase 1 engine and fsck suites ran unchanged and green. (An earlier ci attempt stopped at `cargo fmt --check`
on test files; fixed.)

| gate item | test | measured | result |
|---|---|---|---|
| acquire, 3 crypto modes in each | `lease_acquire` (20): `acquire_fresh`, `_held_fails_fast`, `_released`, `_expiry_is_strictly_past_deadline_plus_allowance` (held at +100 000 ms, taken at +100 001), `acquire_wait_until_deadline_plus_allowance` (taken at the first 5 s poll past: 105 s), `_wait_gives_up_at_max` (20 s), `stale_lease_replay_rejected` (StaleGet serves epoch 1 after epoch 2; below `pins.max_epoch`; a steal does not override and audits nothing), `acquire_failed_cas_then_retry_is_not_stale` (M1), `lease_deleted_epoch_not_reused`, `lease_deleted_two_claimants_same_epoch` (the loser fenced at its first renewal, nothing else uploaded), `reclaim_needs_local_proof`, `epoch_exhausted` (2^24-2 minted, 2^24-1 refused with 0 PUTs and no `lease-own`), `steal_audited` (intent before the CAS, a down audit log refuses the steal), `acquire_cas_outcomes` (412, 404, 409, lost response read back by `put_cas`, applied-then-every-retry-times-out settled by bytes, never applied -> `Ambiguous`), `config_must_leave_room_for_a_renewal` | 20 of 20 | pass |
| race gate | `acquire_race_8_way_1000_rounds`: 8 hosts, an expired lease, 1000 rounds per mode (3 000 races) | 1000 of 1000 in each mode: exactly one winner, epochs +1 per round, every loser `LeaseHeld` at the winner's epoch. Losers that lost the CAS / that read the winner: Encrypted 6954 / 46, Integrity 6930 / 70, Plain 6894 / 106 | pass |
| renew | `lease_renew` (13): extends from the send time (110 s after a renewal at 30 s), `renew_ambiguous_applied_then_timeout`, **`renew_retry_validity_is_from_the_first_send`** (M2: 110 s, never 115 s), `renew_lost_fences_immediately`, `renew_missing_fences_with_alarm` (alarm counter), **`renew_412_stale_read_does_not_adopt`** (M3), `renew_refused_is_not_evidence`, `a_late_success_does_not_revive`, `a_renewal_in_fencing_returns_to_live`, `release_confirms_and_fences`, `release_failure_tolerated` | 13 of 13 | pass |
| `partition_exact_boundaries` | `lease_fence`: Live at 79.999 s, `Fencing{since: 80 s}` at 80 s, still `Fencing` 1 ms before the grace ends, healed in `Fencing` -> `Live` with `valid_until` from the send time, second partition: Fenced at +30 s, heal after Fenced stays Fenced with 0 requests | exact to the millisecond on `ManualClock` | pass |
| fence machine, tokens, thread | `lease_fence` (13): `claiming_is_not_live_until_confirmed`, a claiming owner returns to `Claiming` after `Fencing`, `confirm_and_delete_fence_check_the_token`, `note_commit_lost` (equal, higher, lower), `tip_and_published_setters_only_rise`, **`fence_state_is_lock_free_read`** (every read works while another thread holds the writer mutex), S8 reader race (4 readers across the boundary, renewals with latency: `Fenced` is never followed by another state, `Live` never shows before `confirm`; the three modes), `the_waker_hears_confirm_and_fenced`, `the_renewer_keeps_the_lease_live_and_stops`, `the_renewer_renews_at_once_when_the_wall_clock_runs_ahead` (A11 probe) | 13 of 13 | pass |
| proptest `owner_validity_ends_before_any_takeover` | `lease_prop`: owner and acquirer wall offsets in `[-10 s, +10 s]` (independent), up to 5 events of waits to 120 s, renewals, and renewals whose first attempt lands but fails for the caller (retry later), 3 to 7 probes of up to 30 s between events, at every check "owner valid -> `decide` says `Held`" | 10 000 cases, about 74 000 validity checks, 0 counterexamples, 1.3 s release. Falsifiability: with `validity()` = `ttl` (no allowance) it fails on the first run | pass |
| crash points | `lease_crash` (4 x 3 modes): `before_cas` (proof down, restart mints above it, bucket untouched), `after_cas` (restart waits; `Reclaim` with proof takes it at once; without proof waits; a failed reclaim CAS keeps the proof, so the next `Reclaim` takes it at once; a deleted record waits for the deadline), `renew.after_cas` (the next attempt reads our bytes back, validity from the first send), `release.after_cas` (landed, process "died": the next acquirer takes it at once) | 4 of 4 | pass |
| model replay | `lease_trace`: F4 (partition) and F5 (pause) as action sequences stepped through `LunixModel::next_state`; after every step the model's owner phase against `fence()` (the code may be ahead between steps, equal after the acting step), `valid_until` equal to the model's `vu` x 10 s, and the lease epoch, owner, released and deadline of the bucket object against the model's. F4: heal after Fenced sends nothing | 2 of 2, every step | pass |
| Clock seam | `lunix-iface` unit tests: `manual_sleep_wakes_exactly_at_the_target_and_not_before`, `_sleepers_wake_in_target_order`, `_zero_sleep_returns_at_once`, `system_clock_is_monotonic_and_sleep_moves_it` | 4 of 4 | pass |
| StaleGet | `lunix-s3fault` `stale_get_serves_an_older_version_of_one_key` (back 1, 2, "did not exist then" = 404, beyond the history = current; ETag of the served version; HEAD unaffected; the object unchanged) | 1 of 1 | pass |
| token | `chain_claim` extended: `EpochConfirmed::check` on a `Claiming` authority is `NotConfirmed`; `contract_sync` for `Claiming` | | pass |
| `chain_race` hardening (lead decision 3) | the three paths asserted `> 0`: lower-epoch occupant adopted 325 of 500 rounds; byte-equal own retry won 82 of 150 rounds; same-epoch rival `Fenced` 750 times (5 x 150) | all above zero | pass |

## Review notes for the diff reviewers

- The decisive logic is in `decide.rs` (the table), `state.rs` (`fence_at`, `latch`, `confirm`, `delete_fence`) and `renew.rs`
  (`renew_once`, `settle`, `apply`); each is readable alone.
- The property test was checked to be falsifiable: with `validity()` returning `ttl` (no allowance subtracted) it fails in the
  first cases (`the owner is valid until 90.001s (now 88.618s) but the lease is takeable`).

## Spec gaps for the lead

- **Date-header skew alarm (G7, A8)**: deferred to M16 with an M3 change that exposes `Date`.
- **M8 and M7 wiring**: `Authority::set_waker` is the wake for parked writes (S10); M13 calls `confirm` after the claim, `note_commit_lost`
  on `ClaimError::Fenced`, and starts the renewer right after `acquire` (reconcile can outlast the validity).
- **S9 (M10/M16)**: a `Fenced` device stays readable, but the remote grace covers its bucket reads only until the last
  `valid_until + gc_remote_grace`; a later miss can 404 (R1 keeps it an error). Surface it in status or detach.
- **Unrecorded operator procedure**: a restored-from-backup lease below the floor is `LeaseStale` even for a steal (A3); the way out
  is an audited override flag in M16, not a raw delete of the object.
- **`Cargo.lock`**: two lines for the new dev-dependencies of `lunix-sync`.

## Fix round (Fable 18, Opus 19; lead rulings)

Base moved to main with M2b (`c621a47e`). The F4 and F5 replay builds against the widened model with `Params::normal()` bounds and **`.narrow()`**
(every M2b switch off: the model of the M2 gate); F4 and F5 use none of the widenings. Commit ids are of `p2/lease-m`: `bd05ec52` the lease
module, `4f3fb85d` its tests, `fc03d22d` the iface seam, `7cac5774` StaleGet, `69919789` chain_race, `13e28d72` the replay, `dc016b2f` ownership.

| finding | resolution |
|---|---|
| Fable M-1 (reclaim proof accepts another node's same-epoch lease) | `bd05ec52`: `state/lease-own` is `{epoch, digest}` entries, written before every lease CAS (acquire, steal, reclaim, renewal, release); reclaim only when the digest of the body read is recorded. Tests in `4f3fb85d`: `reclaim_after_failed_attempt_does_not_take_a_twins_lease`, `reclaim_after_a_lost_race_does_not_take_the_winners_lease`; both fail with the old epoch-only proof (checked by running them against `record.max_epoch() == lease.epoch`) |
| Opus MUST, Fable S4 (two callers) | `bd05ec52`: a renewal mutex held for the whole step (also by `release`); the step judges its own record; `renew_once_with_two_overlapping_callers` (`4f3fb85d`, 30 rounds x 3 modes with latency) |
| Fable S1 (pre-jump pending record undoes the curtail), N6 | `note_wall_jump` marks pending records non-extending and cuts `valid_until`; `a_pre_jump_attempt_does_not_undo_the_curtail`, `a_wall_clock_jump_is_fencing_until_a_renewal_wins` (observes `Fencing`) |
| Fable S2 | the next renewal is due `renew` after the send time of the body that stands (`last_sent`), not of the adopting call; `the_renewer_renews_every_renew_and_stops` now asserts exact counts per second |
| Fable S3 | `acquire_settle_same_host_twin_is_not_ours` (stale read + 412, and a timeout) |
| Fable S5 | `Ambiguous` instead of `LeaseHeld` when an own CAS may still land; `acquire_held_after_an_ambiguous_attempt_is_ambiguous` |
| Fable S6 | `validate` counts two calls: `renew + poll + 2 x call_cap < ttl - allowance`. With the defaults that needs a lease `Backend` with `call_cap` of at most 10 s; the data lanes' 30 s fails validation on purpose. **Not done:** a per-call deadline inside `lunix-s3` (the lease uses its own `Backend`; M13 wires it): a liveness item for M16. `release`'s join can still wait for one call |
| Fable N1 `>` | `renew.rs`: `extends = want > last_deadline` |
| Fable N2 | `fence_state` loads the atomics, then reads the clock |
| Fable N3 | `valid_until()` re-reads the latch after the load |
| Fable N4, Opus NIT 1 | `boottime()` saturates high; `ns`/`ms` are saturating conversions by design (comment), not a default |
| Fable N5 | `lease_acquire_before_cas` starts from an expired lease of another host; `steal_against_a_renewal_is_not_stale` |
| Opus SHOULD 1 | the `Waker` and `fence()` docs state the calling context (any thread, including inside `fence()`); `fence()` can emit a tracing event |
| Opus SHOULD 2 | `TokioClock::sleep` and the `lunix-s3` test clock refuse loudly |
| Opus SHOULD 3 | the sleep test gives a wrongly returning sleeper 300 000 yields and asserts `sleepers() == 1`, `sleeps_ended() == 0` (a `sleeps_ended` counter replaced the racy wake counter) |
| Opus SHOULD 4 | the reader test now makes renewals fail (403) across 110 s, asserts that a reader saw `Fenced`, then heals and asserts no revival |
| Opus SHOULD 5 | `lease_deleted_two_claimants_same_epoch` runs both EPOCH claims: one `Claimed`, the other `Fenced{observed == ours}`, one EPOCH commit, nothing else uploaded |
| Opus SHOULD 6 | exact renewal count per second (see S2) |
| Opus SHOULD 7 | a read older than the confirmed body (epoch below ours, or ours from the same host with a deadline not above the last) is no evidence; `renew_a_read_two_versions_back_is_no_evidence` |
| Opus SHOULD 8 | StaleGet doc says a deleted key is a 404; test added |
| Opus SHOULD 9 | `FsLeaseOwn` unit tests: round trip, replace, bad files are `Corrupt`, a missing `state/` is created |
| Opus NIT 2 (bare `u64` epochs) | skipped: the record, `decide` and `AttachFloor` keep `u64` where the lease body's `Epoch` is converted once; churn without a bug |
| Opus NIT 3 (`__hold_writer`) | skipped: the lock-free test needs an integration-test hook; it is `#[doc(hidden)]` and documented |
| Opus NIT 4 | `release` asks the derived state |
| Opus NIT 5 | one line: a later round's `lease-own` entry for epoch `e2` does not remove the proof for an earlier try `e1` any more (entries are kept) |
| Opus NIT 6 | `StealIntent` carries the volume and the cluster |
| Opus NIT 7 | comment in `chain_race.rs` says why the scripted winner proves the retry path |
| Opus NIT 8 | README line on the `StaleGet` history |
| Opus (drop of the last `Authority` with a manual-clock renewer; `DeleteFence` clock pairing) | doc on `start_renewer`; doc on `DeleteFence` |
| Deps rule | `p2/lease-m`: every `Cargo.toml` and `Cargo.lock` change is its own `deps: add <crate> =<ver> for lease` commit (`db89a2ee` rustix, `2b7c89cf` lunix-model and stateright in `crates/lunix-sync/Cargo.toml`, `2a03a201` the lock); `tools/check-ownership.sh` in git mode against `origin/main..p2/lease-m` passes |

## FREEZE items found

None. `state/lease-own` is the FZ4 local-only file: `version 1 | count | (epoch u64 le, BLAKE3 digest 32)*`, up to 16 entries, written before every lease CAS (lead ruling after review 18; it may be deleted, the cost is a wait for the deadline). The plan lines ~1122 and G6 now read `{epoch, body digest}`.

## rust-skills (digest) conflicts

None that change behaviour.

## Skipped or not run

No MinIO or provider cell. The model's JSON traces are not loaded (A9 grants the dev-dependency, not M2b's trace files); F4 and F5
are action sequences stepped through `LunixModel::next_state` with the real code compared after every step.

## Deferred

`publish_head` and the engine's use of `Authority` (M7, M8, M13): `note_tip`, `note_published`, `set_waker`, `start_renewer` are called by nothing yet.

## Crash points added

`lease.acquire.before_cas`, `lease.acquire.after_cas`, `lease.renew.after_cas`, `lease.release.after_cas`
(`lunix_iface::crashpoint!` and the `LeasePoints` hook the tests use).

## New local-only files

`state/lease-own` (FZ4).

## Remote disk use

Well under the 40 GiB budget; `target/` is removed after this report.

## Follow-up (Fable re-check of f12b0790)

Branch `p2/lease-r1` on main with M6 (`0b2b021c`).

| item | resolution |
|---|---|
| R1 (field comparison back in the fence decision) | `renew.rs`: an older own body is `record.holds(&g.body)` (digest identity) or a lease epoch below ours; the host and deadline comparison is gone. Test `lease_deleted_same_host_twin_with_a_slow_clock_fences_at_the_first_renewal` (twin clock 5 s behind: Fenced at the first renewal; with the old rule it was `Retry`) |
| N-a | `lease/mod.rs`: the residual text has the persisted, skew-shifted reclaim form, and says renewals depend on the local disk (a hung disk fences the owner) |
| N-b | the crash row of the gate table says a failed reclaim keeps the proof; `decide.rs` doc says the highest `state/lease-own` epoch; design note section 13 "S3" marked superseded by 14 |
| N-c | `release` copies the version, pending attempts and record out under a short writer lock and holds no writer mutex across the GET, the fsync and the PUT |
| N-d | `validate` doc: the formula passes a `call_cap` below 22.5 s with the defaults, the recommendation is 10 s or less |
| N-e | `FsLeaseOwn::store` fsyncs the volume directory when it creates `state/`; the disk-dependence line is in the module docs (N-a) |
