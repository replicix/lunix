# Report: p2 M17 `exit2` (the phase 2 exit gates X1-X4)

## Header

- Milestone M17, plan `docs/plans/v1/wip/02-p2-s3-backend.md`, "M17". Fixes went through `p2/exit2c` and `p2/exit2d` into `main`; the harness is on
  `p2/exit2`. Base `main` `ed42bde4`.
- Revisions: `8337d74f` (`p2/exit2` head at writing) and `c903141b`. `git diff 7e8a774f 8337d74f -- crates` changes no `src/` file: only
  `lunixd` integration tests (`tests/exit2*`) and dev-dependencies in `lunixd/Cargo.toml`. From `c903141b` to `8337d74f` the only changed file is
  `crates/lunixd/tests/exit2_x1.rs`.
- Builds and cells ran on the shared test host. A failed iteration is recorded with its seed; the fix, then a new run of the cell, follows.

## Exit gate

| item | gate | result |
|---|---|---|
| X1-A, in process | zero failed iterations | green, 771 of 771, at `8337d74f` |
| X1-B, real clients on MinIO, no device | zero failed iterations | green, 100 of 100, at `8337d74f` |
| X1-C, device cells | zero failed iterations | green, 92 of 92 points and 40 of 40 random kills, at `c903141b` |
| X1-D, provider cell (AWS) | reported | green, 3 of 3, at `8337d74f` |
| X2 in process, F1-F11 | all green | green, 19 tests, at `c903141b` |
| X2 on MinIO, F1 F3 F4 F5 F6 F7 | all green | green, at `c903141b` |
| X2 conformance replay | replay clean | green, at `c903141b`; only 1 of 21 counterexamples can be replayed (weak points) |
| X3, model | green at the merged head | green, 23 tests, at `8337d74f` |
| X4, device cell | green | green, main and small, at `c903141b` |
| X4 companion, in process | green | green, 600 of 600, at `c903141b` |
| import size gate, `backendadd_minio` and `import_minio` 20 of 20 | design 4.2 | green, 20 of 20 each, at `8337d74f`; size ratios 0.99-1.02 (bound 1.5) |
| full `tools/ci.sh` at the final head | design 4.6 | green, 6189 passed, 0 failed, at `8337d74f` |

**X3.** Exhaustive A 380,579,450 states and C 42,822,315 states, the same counts as at `3f40fc09`; all 21 mutants caught, and on each counterexample
the correct model either refuses a step or keeps the named property to the end; `repair_one_object`, families,
regression, replay and smoke green. The large model does not cover the repair of a deleted object or the lost-list marker: a green X3 says nothing about them (the small one-object model, the tests and the X1/X2 cells do).

## Cells

"n/r" means the logs do not record it.

| cell | level | revision | iterations | failed | wall | seeds | disk | requests |
|---|---|---|---|---|---|---|---|---|
| X1-A | in process, fault store | `8337d74f` | 771: 600 base, 115 provoked, 12 calibration, rest top-up (12 rounds) | 0 | 3767 s | from 0 | n/r | n/r |
| X1-A replays | two earlier red iterations (623, 625) | `8337d74f` | 2 | 0 | 38 s each | 103, 104 | n/r | n/r |
| X1-B | MinIO | `8337d74f` | 100, plus 4 negative controls | 0 | 590 s | from 0 | n/r | 89,519: GET 72,412, PUT 7,092, HEAD 4,779, POST 5,236, DELETE 0 |
| X2 | in process, `TwoHosts`, virtual clock | `c903141b` | per scenario below | 0 | 319 s | per scenario | n/r | n/r |
| X2 MinIO | two processes | `c903141b` | per scenario below | 0 | 715 s (sum of scenarios) | from 0 | n/r | cumulative over the cell: host A 10,907, host B 19,257 |
| conformance | model traces on the real stack | `c903141b` | 201 paths, 4601 steps, 4601 buckets compared | 0 | 257 s | n/r | n/r | n/r |
| X4 companion | in process, latency and 503s | `c903141b` | 600 (hedging on in 300) | 0 | 5596 s | 0-99 | n/r | 1,562,806 ranged segment GETs |
| X3 | model, release build | `8337d74f` | 23 tests: A, C, 21 mutants | 0 | 19 min | exhaustive | n/a | none |
| X1-C | device, ext4 and xfs | `c903141b` | 151: 10 counting, 101 attempts at 92 points, 30 random kills on ext4, 10 on xfs | 0 | 26,249 s | from 1701 (random kills) | 35 GB | 11,603,847: GET 11,438,089, PUT 108,120, HEAD 47,449, POST 9,887, DELETE 302 |
| X4 main | device, 32 GiB, 64 KiB chunks, cache 4 GiB | `c903141b` | 1 | 0 | 5365 s (steps 1-4) | n/r | 49 GB | 2,457,911: GET 2,445,217, PUT 6,776, HEAD 3,642, POST 2,276 |
| X4 small | device, 8 GiB, 16 KiB chunks, cache 1 GiB | `c903141b` | 1 | 0 | 1237 s (steps 1-4) | n/r | 22 GB | 2,109,296: GET 2,103,960, PUT 2,736, HEAD 1,614, POST 986 |
| X1-D | device, AWS S3, 4 GiB, ext4 | `8337d74f` | 3: one graceful detach, two random kills | 0 | 489 s | 4101-4103 | n/r | 25,151 seen (GET 23,452, PUT 1,397, HEAD 237, LIST 65, DELETE 0), at most 30,239 |

**X1-A.** 180 crash points: 21 exempt with a printed reason, 34 reached only in provoked iterations, 105 of the other 159 at exactly 3 hits.
599 kills at a crash point, 1134 by the child itself, 577 steals, 0 forced imports. The one-op allowance in the prefix check (see "Red runs")
was used by 0 of 771 iterations, and by 0 of 100 in X1-B. Deviations from the plan: volume 8 MiB (plan: 256 MiB), and 63 minutes (plan budget 30).

**X2 in process** (iterations): F1-F6 6 each, F7 6 configurations of 1000 lease-race rounds, F7 on the stack 100 seeds, F8a and F8b 6 each,
F9 100 seeds, F10 18, F11 100 seeds; negative controls are among the 19 tests.

**X2 on MinIO** (iterations, seconds): F1 10 (49), F3 5 (143), F4 3 (135), F5 late commit PUT 3 (223), F5 held DELETE 2 (89), F6 3 (16),
F7 50 (60). Three negative controls turned red as required.

**X4 companion.** 8,654,400 chunks compared, 2,486,908 cache misses, 58,798 segments evicted, 16,997 hedges fired, 14,952 503s scripted and
12,503 fired. Largest local store 61 MiB, ledger 66 MiB, against a bound of 144 MiB.

**X1-C.** All 92 registered points were executed. Nine attempts ended without reaching their point and the script tried again (at most four attempts
per point; a failure is never retried): `compact.fetch.after_get`, `gc.remote.after_delete_batch` and `reap.before_send` passed on the third attempt,
`index.absorb.after_swap`, `reap.after_send` and `warm.after_absorb` on the second. The longest gap in a write heartbeat was 5.1 s and no
write waited for cache space. No I/O error and no hung task in the kernel log.

**X1-D.** Each iteration wrote through the device to the provider, was checked as in X1-C, and was then destroyed locally and imported from the bucket
with equal files. 12.6 GB sent, 9.5 GB received. The request total is the daemon's own count plus a bound (5,088) for the requests it does not show.

**X4 device.** Every read verified, warm and cold; the store peaked at 3644 of 5888 MiB (main) and 1254 of 2816 MiB (small). Verify reads ran at
23 MiB/s on main (reported here, gated in M18). The largest index run was 48.7 MiB, so multipart upload ran on a device; the largest map pack was 8.4 MiB.

Two device results older than the eviction fixes are not evidence: X4 main and small were green once before them.

## Red runs and what they were

The last rounds:

| red | verdict |
|---|---|
| X1-A, coverage only: 786 iterations all ok, `journal.mark.after_sync` reached 1 of 3 kills after 12 top-up rounds | harness gap: the mark needs 50 ms of idle after a flush and the work child cut at once. Fixed (`2c4691af`); earlier green runs reached the point by timing |
| the first X1-A run of that fix | invalid: it ran a test binary still built from a mutant. Discarded |
| X1-A iteration 727 (seed 121): prefix check, `cut_seq` 35, the device matched 36 ops | **probable, not proven** harness cause: a journal mark takes a sequence number, so the op log held only an upper bound of an op's `write_seq`. The mechanism was reproduced on the unchanged check; the red iteration's directory was gone. Each op now logs a range, and one extra op is allowed only when the cut lies inside it (`9126b59c`, `8337d74f`). A code review found no product path. 20 replays of 727 passed, but the armed crash point (`engine.c7.checkpoint`) fired in **none** of them |
| X1-C point 37: the repair scenario removed a bucket object whose local copy was already evicted | harness: it destroyed the only copy and the daemon failed closed as designed. The scenario no longer removes anything from the bucket (`6d269238`) |
| X1-C point 16 (`barrier.paused`): writes hung 47.6 s and fio was killed | **product bug**, fixed: the evictor's 60 s memo of unconfirmed segments outlived the publish that made them evictable (`73574fa0`) |

Earlier reds, in order:

| red | verdict |
|---|---|
| X2 F9 seed 19 | harness expectation (an ambiguous renewal consumed by a re-read CAS) |
| X1-A provoked iterations 623 (seed 103) and 625 (seed 104): `bucket_referenced_deleted` | product bug 1 |
| X1-A coverage: `gc.condemn.after_list_write` 2 hits | harness: provoked from then on (`748963fd`) |
| `import_minio` 19 of 20: one second-attach ratio 5.57 (bound 1.5) | host shared with device cells; 20 of 20 on a quiet host |
| X4 companion, one EIO (seed 53) | harness gave the client a 2 s call cap; production uses 30 s. Fixed (`41ee4d3e`) |
| device cells before the full sweep: ENOSPC from the harness's own cache cap, a live add not reattached after a crash, late-crash and restart races | harness |
| device cells: local `fsck` findings (`map_node_missing`, `index_extra`, `index_stale`, `gc_liveness`) | product (fsck) bugs 2-5 |
| X4 main and small: publication stopped | product bug 8 |

**A harness defect that weakened earlier evidence.** The shared fsck filter in `tests/exit/lib.sh` hid a `jq` error, so every `fsck` exit 1 passed.
Device cells run before `1a78ab2b`, including those of earlier milestones that use this filter, accepted any warning-only result.

## Product defects found by M17

| # | defect | found by | fix |
|---|---|---|---|
| 1 | `backend add` did not upload hinted segments of retained FULLs it published: the bucket named a missing segment, without any crash | X1-A | upload and fail-closed closure gates (`8101fb0a` to `ac1e60ce`), with follow-ups from code reviews |
| 2 | local `fsck` called bucket-only map packs of a cache volume `map_node_missing` | device cells | `5e6d951d`, `58d49b9c` |
| 3 | local `fsck` `index_extra`/`index_stale` false positives on a cache volume | device cells | `2baecb3d` |
| 4 | local `fsck` `gc_liveness` mismatch on a cache volume (cause shown only in a constructed test: the red point did not reproduce in 14 runs) | device cells | `8eaebbeb`; review then found offline deletions unsafe on cache volumes, refused (`d7016c8d`) |
| 5 | local `fsck` `index_extra` for flagged and listed segments after an unfinished remote delete | device cells | `ff1f6d4f`, `030b4e8d` |
| 6 | the collector forgot a referenced, evicted segment on a HEAD 404 without reporting it | code review, confirmed by a test | `0eaf883a` |
| 7 | the readahead join returned before its pump had ended | CI | `60403705` |
| 8 | index runs and map packs above 32 MiB were refused and publication stopped for good | X4 device cell (the in-process cells use small volumes) | `c7ed396d`; review follow-ups `863fa1ef`, `2a6d50ae` (a lost multipart completion also stopped the publisher), `5e59133d` |
| 9 | writes hung while published segments stayed unevictable | X1-C | `73574fa0` |
| 10 | an eviction pass cycled in the small queue and never reached the main queue | code review of 9 | `f8538c50`, `66aaa8db` |

The carry fixes (design runs A-D) also had their own design and code reviews, whose blocking findings were fixed before the merge (`643503cc`).

## Mutations

A mutant is a deliberate break that a named test must catch. "n/r": the count or result is not in the sources.

| change | mutants and result |
|---|---|
| A1, repair queue | M-A1-1 to M-A1-15, all red |
| A2, lost-list marker (and follow-ups) | design list M-A2-1 to M-A2-15; result n/r |
| A3, `fsck --bucket` attribution | 13 red |
| B, stop path and budgets | design list in 3.1; result of the first round n/r; review fix round 15 red |
| C, API hygiene | explicit `chain`, lazy-index error kind; review fix round red; counts n/r |
| D, tests only | 3 red; no bug found |
| backend add fixes | hold-pins test red; fix-revert and window-gate mutants asked; other results n/r |
| cache-role `fsck` fixes | footer lookup, set restriction, helper calls, accept-either mutants asked; results n/r |
| `condemned_referenced` | 5 red; the "confirmed elsewhere" rule has none |
| collector cases after a remote delete | mutants killed; lost-segment rules: result n/r |
| large uploads | mutants asked per rule; one survives (the generation check of the stop rule, covered by the permit check) |
| evictor memo and pass | memo: three mutants asked, result n/r; pass: seed-removal mutant red |
| harness | negative control per cell turns it red; X1-A point removed turns coverage red |

## Release notes

Lunix is work in progress: formats and wire change without compatibility shims. Upgrade `lunixd` and `lunix` together.

**Carried from M16**
- Default `quiesce_timeout_ms` is 45 s (was 30 s); `timeouts.engine_ms` 245000..249999 is now refused.
- The floor of `gc_remote_grace_ms` is 72 s with the defaults.
- `Detached` and `VolumeState` are wire-incompatible with an older CLI or daemon.
- An older `lunixd` takes no start lock.

**Formats (local)**
- New `state/gc/lost`, `state/gc/tenure` and `state/config-scan` (40 bytes; `on-disk-formats.md` 20.2).

**Behaviour, durability**
- A referenced object whose DELETE may have landed is put back by the publisher; its condemned entry leaves only after a HEAD confirms it.
- A lost condemned list is remembered: no dedup into older segments, no eviction, and a clearing pass against a bucket LIST.
- A detach that is not durable does not release the lease and exits 12 (`not_durable`).
- A referenced segment missing from the bucket stays listed and is reported.
- `backend add` uploads hinted segments and refuses (`OrphanCopy`) when a copy it cannot carry remains. On a compacted volume this lasts until old
  roots age out; an idle volume does not clear (see carries).
- Index runs and map packs above 32 MiB are uploaded by multipart; the remote delete grace depends on the object size.
- Eviction resumes when a publish confirms segments, and one pass reaches every segment.

**CLI, config, status**
- `backend.<id>.chain = true` is required to use the AWS credential chain.
- New verb `gc --bucket-compare`; new status fields (`remote_gc.repair`, `unproven`, the lost marker); `outage_exposure` removed.
- A lazy index answers `gc` with `index_lazy` (exit 3); a `Busy` answer can carry a typed reason.
- The daemon warns at start when the unit's stop timeout is too short for its volumes.

**fsck**
- New codes: `bucket_referenced_deleted`, `bucket_size_differs_local` (errors); `gc_list_lost`, `condemned_referenced`, `map_pack_remote`
  (warnings); `gc_pending` (note).
- `--bucket` checks the index runs of every retained FULL.
- `--repair --gc` and `--repair --delete-orphans` are refused on every cache-role volume.

## Weak points and what is not covered

**Evidence**
- The large model (X3) does not cover repair or the lost-list marker.
- The cause of the iteration 727 red is probable only; its replays never fired the crash point.
- X1-A used all 12 allowed top-up rounds; many points sit at exactly 3 hits, the four provoked GC delete and list points among them.
- Conformance: 1 of 21 counterexamples replays on the real stack (the rest need steps it cannot drive); the replay has no renewal, self-fence or GC steps.
- X1-B has no scripted provocations. X2 on MinIO covers F1 and F3-F7 only. Per-scenario detail logs of X2 MinIO are not kept.
- The X4 companion's lease client keeps a 2 s call cap (harness lease 15 s; no fault is scripted on the lease).
- X1-A exempts eviction points (8 MiB volumes) and remote compaction fetch; X1-C exempts phase 1 points swept in M15.
- The size gate does not exercise retention, and a fixed first-I/O cost of about 0.8 s may hide growth.
- `import_minio` prints, without a bound, the cost at 4x the data: first attach and read 0.045 s to 0.283 s, second attach 0.021 s to 0.133 s (about 6x).
  The gate compares equal data across address space there; the size gate through the daemon shows no such growth.

**Not exercised**
- A map pack above 32 MiB on a device; import of such a pack; its repair followed by a delete.
- A detach and reattach during a large upload at the stack level.
- X1-D is three short iterations against one region; the daemon sent no DELETE, so the remote delete path ran on MinIO only.

**Known limits of the product**
- A cold read returns EIO after 10 s of S3 throttling or outage; a mounted file system may then go read-only.
- A repair relies on a time bound against a late DELETE: one that lands after the repair and the eviction loses the object.
- Eviction can still stall: a pass may end before the main queue (more than 64 unconfirmed or 4096 pinned segments), the ladder thread does not
  evict during a long GC mark, one hanging HEAD holds a pass up to 30 s, and after a repair without a new tip the memo lasts up to 60 s.
- An expired lease of a dead host with unpublished acknowledged writes can be taken by a normal attach (strict takeover is planned after M17).
- Orphan objects stay in the bucket (no absence driver); orphan multipart uploads need a lifecycle rule.

## Carries to M18

**Durability and GC**
- Late DELETE against repair: review, and a test that holds a DELETE past the floor, repairs, evicts and then lets it land.
- Lost-list path: list a flagged used segment; drain of `Deleted` before the verdict; `repairing` not cleared on a deferral; full mark every pass.
- `fsck` root set misses in-memory pins and failed walks; `--repair` should refuse a cache volume by tier; below-mark orphans of a cache volume are never removed.
- `Unsent` edge leaves an object unrecorded until the next inventory LIST; evictor at marker clear plus a bounded-space test.

**Backend add**
- Publish an exact set of durable orphans, with `fsck` `BUCKET_STALE_HINT` and a verified index fallback, so add works on compacted idle volumes.
- Post-add verification; generation of hold pins across restarts; the copy round does not see the daemon's cancel.

**Large objects and writes**
- Byte budget and repair accounting under hung or large uploads; entry list unbounded behind a large upload; per-part retry and resume.
- A pack footer above 64 MiB is reported corrupt by `fsck --bucket`; local `fsck` reads a whole extent region; grace floor per object in `start_graces`.
- Reads during an outage (longer or unbounded wait); eviction during a long mark; eviction counters in the "writes wait for space" line.

**Tests, tooling and documents**
- Test infrastructure: pumped lease and clock, engine-level dirty-map drain, doctor exit codes, concurrent join and stop-during-upload tests.
- Conformance renewal, self-fence and GC steps; one `publish_commit` test failed once; `tier` default in `volume.json` to check.
- Deferred from M16 and earlier: the RC6 absence driver, E3, the `RssFile` split and soak, `tip_resolver` time, the `p2-wire.md` M18 list.
- ADR-14 part (b), the X4 access trace: both X4 device cells captured one (2,245,501 and 1,030,925 requests), but the files were deleted with the
  cells' scratch before they were copied. Capture them again in M18.
