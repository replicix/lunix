# Report: p2 M1 `s3fault` (the fault-injecting object store)

## Header

- Milestone: M1 `s3fault`. Branch `p2/s3fault`, base `5857b240` (main, unchanged at push time),
  final commit: the one that adds this report.
- Date 2026-12-06 (review round the same day). Kernel 7.0.0. 16 CPUs on the host, builds with `-j 4`, no CPU pinning.
- Tools: rustc 1.98.1. fio and MinIO not used. Root not used.
- Backends: the in-process fault store over `InMemory`, and a loopback scripted-HTTP server
  answering `object_store`'s real S3 client (for the error-shape tests). No MinIO, no provider
  cell (none belongs to M1).

## What was built

`crates/lunix-s3fault` (README 27 lines, `PROVENANCE`): `Bucket` (shared durable state, op log,
hold gate, `image`/`from_image`), `FaultyStore` (one daemon's `ObjectStore` handle: script,
partitions, clock offset, liveness, crash points, counters), `Fault`/`Calls`/`Select`/`Latency`,
`Preset`, multipart (`FaultyUpload`, `CompleteMode`), `TokioClock`, `s3_error`, and
`scripted_http` (public). `s3_error.rs`, `script.rs` (the rule matcher, `Calls`, `Fault`),
`store.rs` (the wrapper design) and `scripted_http.rs` are copied from replicix-core
`objcas::faulty`/`scripted_http` at rev `6fb59d2a8b2c` and extended; MPL-2.0 headers kept;
replicix-core is unchanged.

## Commits

1. `lunix-s3fault: FaultyStore, Bucket, op log, holds, crash points, presets, multipart, image`
2. `deps: add lunix-iface =0.1.0 for s3fault`: `Cargo.lock` only. The crate gains path
   dependencies `lunix-iface` (the `Clock` and `SeededRng`), `lunix-format` (`TimeMs`) and the
   dev-dependency `replicix-objcas` (already pinned by M0; used to compare error shapes). No new
   external crate.
3. This report.
4. Review round (Opus 3 MUSTs and the cheap SHOULDs): `lunix-s3fault: sent mutations outlive their caller, ...`
   (see "Opus review" below).

## Gates (`tools/remote.sh`, id `s3fault`, at the code commits)

| gate | command | rule | measured | result |
|---|---|---|---|---|
| all tests | `tools/remote.sh cargo test -p lunix-s3fault` | all tests of the plan green | 54 tests in 12 binaries (incl. the md5 unit test), 0 failed (debug and `--release`) | pass |
| `eight_way_create_one_winner_1000_rounds` | in `tests/two_handles.rs` | 1000 of 1000 rounds, exactly one winner, no torn read | 1000/1000: 1 `Ok`, 7 `AlreadyExists` per round; stored body equals the winner's; a concurrent reader saw `NotFound` or the whole body | pass |
| `eight_way_swap_one_winner_409s_awslike_1000_rounds` | same | 1000 of 1000, one winner, no torn read | 1000/1000: 7 losers per round, every one a 409 (`AlreadyExists` wrapping the 409); the reader saw the old or the new body whole | pass |
| `eight_way_swap_one_winner_412s_miniolike` (extra) | same | 200 rounds, 412 losers | 200/200 | pass |
| `deterministic_replay` | `tests/oplog.rs` | same seed and script, byte-identical op log in 100 consecutive runs | 100 of 100 identical (scenario: 3 handles, latency draws, injected faults, a hold, a crash; over 100 log lines); another seed differs | pass |
| proptest `random_scripts_never_panic_and_log_is_total_order` | `tests/script_gen.rs` | 512 cases | 512 cases (the test counts them and asserts 512) | pass |
| no `unsafe` | `#![forbid(unsafe_code)]` in `lib.rs` | none | none | pass |
| runtime | `cargo test -p lunix-s3fault` | under 60 s | about 0.2 s of test time (the 10 binaries sum), build excluded; 31 s including a cold `--release` build | pass |
| error strings | `tests/secrets.rs` | no credential-like substring | about 130 errors over 14 fault kinds and 10 operation kinds, plus `s3_error` for 9 statuses, checked for secret, password, token, bearer, signature, `x-amz-`, authorization, `credential=` and AWS key ids (the word "credentials" in `object_store`'s own 401 text is not a leak and is not forbidden) | pass |
| fidelity (extra) | `tests/shapes.rs` | the injected error and the real client's error agree on variant, CAS status, `objcas::classify` and `cas::classify` | 30 (status, request) pairs, HEAD bodiless, and a timeout vs a hung-up reply: all agree | pass |
| fmt, clippy `-D warnings` | inside `tools/ci.sh` | clean | clean | pass |
| `tools/ci.sh` | `tools/remote.sh run tools/ci.sh` | green | "ci: all green": 2778 tests passed, 0 failed, 34 ignored (after the review round) | pass |
| `check-features` | inside `ci.sh` | ok | `check-features: ok` | pass |
| `check-ownership` | inside `ci.sh` | ok | `check-ownership: s3fault ok` (27 changed paths) | pass |

No bucket-facing request counts: nothing here talks to a real bucket. Request counts of the
fault store itself are in the crate's `Counters` (per handle and kind, with bytes).

## Decisions taken (where the plan was silent)

1. **`image()` and `from_image()` are async** (`InMemory` has no synchronous API). ETags are not
   preserved by a restore; a client holding an old ETag gets a lost swap.
2. **Op kinds** are `Put, Get, GetRange, Head, List, Delete, Copy, MultipartCreate, MultipartPart,
   MultipartComplete, MultipartAbort`; a rule selects with `Select` (`Kind`, `AnyGet`, `AnyPut`,
   `Any`). `OpRecord` has two extra fields beyond the plan's: `applied_seq` (the order in which
   mutations took effect; `n` is the order they started) and `bytes`.
3. **`Latency` and `Hold` are additive**: they combine with the first other fault that fires on
   the same call; every other fault is exclusive (first firing rule wins, later rules still count).
4. **Clock.** `lunix_iface::Clock` has no sleep, so a latency is slept on tokio's clock; the bucket
   `Clock` (default `TokioClock`, tokio time) stamps ops and decides partition windows. Under
   `start_paused` both are virtual and logs replay byte for byte. A `ManualClock` works for
   partitions and stamps, not for latency.
5. **Overlap.** Every request takes a ticket, then yields once, so requests of one batch overlap.
   A conditional write that loses and whose key was written after the loser started is
   *overlapping*: `AwsLike`/`OvhLike` answer it 409 (OVH words it `OperationAborted`), otherwise
   412; `VersionedNonAtomic` lets an overlapping conditional write win. Order-sensitive tests need
   a current-thread runtime.
6. **Natural conditional failures are reshaped** to what a provider sends (412 and its
   `AlreadyExists`/`Precondition` wrapping; 404 on `If-Match` of a missing key), so error texts
   carry the status and the S3 code like the wire's.
7. `Reject412OnRetry` is `AppliedThen(412)` (the retried create that met its own landed write).
8. `Corrupt{offset, mask}`: `offset` counts in the returned bytes (a ranged GET included).
9. **Crash points.** `s3.put.*` cover PUT, multipart complete and copy; a dead handle's calls
   fail with an I/O error and are neither logged nor counted (the process is gone); requests
   already parked still land after a kill. `s3.list.mid_page` yields the first half of the
   listing, then the error. `crash_at(point, nth)` counts from now.
10. **Multipart.** `object_store` 0.14 cannot request `If-None-Match` on Complete: a
    `CompleteMode` in `PutMultipartOptions::extensions`, or `FaultyStore::begin_multipart`, does.
    Part faults: `AppliedThen*` stages the part, then fails.
11. `StaleList` reaches back at most `UNDO_DEPTH` (4096) mutations; writes through
    `Bucket::inner()` bypass the log and the undo (for arranging state).
12. Mutations land one at a time under a bucket-wide async lock (`enter`/`commit`), so
    `applied_seq`, the undo log and the overlap test are consistent even over an inner store that
    suspends.
13. `scripted_http` is public; `real_s3` returns a `Result`; `Reply` gained a delay and a hang-up.

## Requests to the lead

None. No iface change, no other crate touched.

## Spec gaps found

- M3: the conditional multipart Complete cannot be sent through `object_store`'s trait; the
  client needs its own request (as `spikes/s3probe` did) or the extension convention above.
- M3 and the plan's wording "counted on an injected clock": `Clock` cannot sleep; see decision 4.

## FREEZE items found

None.

## rust-skills (digest) conflicts

None in the library. `scripted_http::scripted_s3_replies` uses `expect` on a loopback bind (a
test-support function, not production code).

## Skipped or not run

No MinIO cell, no provider cell, no root run (none belongs to M1).

## Deferred

Latency on a `ManualClock` (needs a sleep seam in the iface Clock); per-part multipart state
beyond the staging map; request pacing by bandwidth (only a request rate: `Throttle`).

## Crash points added

`s3.put.before_apply`, `s3.put.after_apply`, `s3.delete.before_apply`, `s3.delete.after_apply`,
`s3.list.mid_page` (handle-level, in `lunix-s3fault`; not `crashpoint!` sites).

## New local-only files

None.

## Remote disk use

`ci.sh` builds and tests the whole workspace (debug and release stack tests): the `s3fault`
directory peaked at about 34 GiB (target 33 GiB), within the 40 GiB the review round allowed (the first round's 15 GiB was exceeded, as M0's was). The `lunix-s3fault` tests alone need under 4 GiB. `target/` is removed
after this report.

## Opus review (MERGE after 3 MUSTs): how they were closed

- **MUST 1, a sent mutation lands after its caller left.** Every mutation (PUT, DELETE, batch
  DELETE, copy, multipart complete) now runs in a task the bucket owns; the caller awaits the
  answer. Dropping the caller loses only the answer: the op log says `Outcome::Dropped` with
  `applied` as it really was. `Bucket::settle()` drains the tasks. New `Fault::LandsLater` (the
  caller times out at once, the request parks in the hold gate and lands on `release`).
  `hold_all_not_sent` is the opt-in for "never sent" (a dropped caller cancels). Tests:
  `client_timeout_put_still_lands`, `timed_out_put_lands_after_a_newer_write`,
  `lands_later_readback_absent_then_present`, `dropped_held_delete_lands_on_release`,
  `hold_all_sent_lands_on_release_even_if_the_caller_left`; the old "a dropped write never lands"
  assertion is now the `hold_all_not_sent` test.
- **MUST 2, the races vary.** Per round: seeded start delays, seeded per-handle `Latency::Uniform`
  (0 to 3 ms), seeded shuffled poll order, a mid-race reader at a random time. Asserted over the
  1000 rounds: at least 6 distinct winners, mid-read saw both "old/absent" and "winner", both 409
  and 412 losers occur under `AwsLike`, every loser that started after the winner landed got 412
  and every one that started before got 409. Replay stays deterministic per seed. Two
  `multi_thread` variants (create, `AwsLike` swap), 200 rounds each, no virtual time; run 12 times
  without a failure.
- **MUST 3.** `BucketImage` carries preset, seed and clock; `Bucket::from_image` reapplies them.
  Test `restore_keeps_preset` (an `AwsLike` overlapping swap after a restore still answers 409,
  with an ETag held from before the restore).

SHOULDs taken: 1 (content-MD5 ETags kept by the bucket, CAS judged on them in `apply_put`, GET,
HEAD, LIST and conditional GET report them, they survive a restore; multipart ETag is md5-of-md5s
and a dash and the part count; tests `etags_are_content_md5_and_survive_a_restore` incl. A, B, A),
2 (LIST pages, `BucketBuilder::list_page`, each page an op, `s3.list.mid_page` can hit page 2),
3 (`Applied*` on reads is the failure; `Corrupt` past the returned bytes fails), 4 (open uploads
`Bucket::open_uploads`, `min_part_size` default 5 MiB, 10 000 parts, `NoSuchUpload` after
complete or abort, `InvalidPart` logged), 5 (documented fake-only), 7 (`t_applied`), 8
(`OpKind::DeleteBatch`, `AppliedPartial(k)`, hold on the whole batch; one key is still a plain
`Delete`), 9 (`seen_seq` taken after the hold). NITs taken: B2's 501 carries the request's
method, `#[non_exhaustive]` on `Fault`, `OpKind`, `Outcome`, `CrashPoint`.

Not taken, owner and why:
- SHOULD 6 (a sleep seam so latency follows a `ManualClock` and runs on a multi-thread runtime
  with a paused clock): an iface change, the lead's, before M6 and M10 depend on it.
- SHOULD 10 (`Fault::StaleGet`): M5 `find_tip_head_stale_low` and M6 `stale_lease_replay_rejected`
  can arrange it through `Bucket::inner()`; add the fault when one of them asks.
- SHOULD 11 (ranged-GET edges and the 416 shape): M3, with the real client's 416 handling.
- NITs: `Calls::Nth(0)` silently never fires; `BucketImage` drops object attributes (Lunix sets
  none); a missing 5xx preset for the conditional-Complete loser (a script does it).

Opus review of this round: pending (the lead's). No Fable review for M1.
