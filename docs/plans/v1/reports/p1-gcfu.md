# Milestone gcfu: GC follow-ups

Base: origin/main 19b31c20 (rebased onto a later main that only added a report). Branch `p1/gcfu`, ownership entry `[gcfu]`.
Builds and tests ran only on the remote test host (kernel 7.0.0), `-j 16`. No on-disk format change.

## Items (one commit each)

| item | change |
|---|---|
| 6 | `OpenParams::gc_fast_recheck` is `FastRecheck { UseConfig, Off, On(Duration) }`; unit test of the three variants and the default. |
| 4 | `read_retry_max` and `read_retry_hist` (1, 2, 3-4, 5-8, 9-16 retries) in `EngineStats`, status line "read retries"; not checkpoint slots. Tests: 1 retry, 3 retries, give-up, and a read with none (control). |
| 3 | `GcStatusSnapshot::condemned_segments_held` (segments whose delete waits for a FULL); `next_backoff` caps the pause at the short wait only if a listed segment is not held. Control: hold off gives 0 held. |
| 5 | The `write throttle off` line carries headroom, soft mark, limit and used. The cause (headroom saw-tooth from the double count) is addressed by item 1; no hysteresis added. |
| 1 | `coord.rs`: the C4 true-up of `Segments` runs right after the destager returns, and the cut's journal charge is released at C6 (after the commit is durable) instead of C9; ring backlog note and the reclaim stay at C9. New `tests/commit_space.rs` (fails on the old code, with controls at C2 and C5). |
| 2 | Documentation only (`docs/reference/gc.md`): the base read's error classes, why the retry is unreachable today and the conditions that make it reachable; the ignored test points there. |

## Gate

* `tools/ci.sh` green (2,574 tests, 0 failed, ownership ok) after the last commit.
* Cut crash matrix: `stack_kill` with `LUNIX_KILL_HITS=all`, release, all 6 configurations pass (9,462 s).
* GC kill loops, `LUNIX_KILL_HITS=all`, release: condemn plain 16K (3,150 s), recheck plain 16K, recheck plain 64K, recheck integrity 16K, pgrace plain 16K, pgrace encrypted 16K (5 in parallel, 9,966 s): all pass.

## Measurement: `stack_throttle` pace-off case (44 MiB into a 64 MiB cap), whole suite at 13 threads, 12 runs per arm

Baseline (origin/main plus the print change): 1 of 12 runs had a bounded stop (1 stop). With the change: 2 of 12 (1 stop each). Run alone, both arms: 0 of 30 and 0 stops. This does not show the double count gone: a cut in flight still holds its journal records and the uncompressed bound from C2 until the destage ends (1b, the per-seal true-up, was not done by decision). The ledger effect is shown by `commit_space.rs`, not by this measurement; the sample is too small to separate the arms.

## Deviations

* The `[gcfu]` block grew as files were needed (`socket.rs`, `space.rs`, `engine.rs`, `full.rs`, `lunix-space/src/lib.rs`, `orphandeps.rs`), each as a pure addition.
* Comments in `space.rs`, `engine.rs`, `full.rs` and `lunix-space` now say C6 for the journal release.

## Review fixes (Opus review of f0d95914)

* S1: the ledger-invariant checks the design called for were first missing (a deviation, now closed). `commit_space.rs` compares the live
  `JournalReserved` with the charge a restart would compute from a crash image taken between C6 and C9, after every cut with an uncut
  write, and after a restart; `EngineConfig::legacy_journal_release_at_c9` (hidden, tests only) restores the old order and the
  between-C6-and-C9 check must then fail (negative control). `stack_kill` asserts the ledger equals the engine's journal charge after the
  kill, before the close, and zero after a clean close.
* S2: a comment at C9 and a test that a write parked for a full ring runs once the cut ends (approximates the ring with the fake journal's
  no-space switch).
* N1: `held_for_full` is cleared wherever a listed object leaves the list. N2: the last retry bucket reads "9 or more" everywhere.
* These were written without a build (the host was busy); the gate for them runs in phase B.
