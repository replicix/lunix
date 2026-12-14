# Report: p2 M16 `wire` (the daemon and the CLI of a volume with a bucket)

## Header

- Milestone M16 `wire`, branch `p2/wire`, design `m16-wire-design.md` rev 2 of the lead's directory (the Fable review 52 and the lead
  rulings bind; the addendum of 2026-12-14 wins over older text). Plan: `docs/plans/v1/wip/02-p2-s3-backend.md`, "M16". Runs of
  fresh Sonnet implementers: L0, A, B, J, C, D, E, F, G, H, Ia/Ib/Ic, J2, K, L, M, N, plus fix rounds after each Fable or Opus review.
- Date 2026-12-12 to 2026-12-14. Nothing was compiled on a workstation; builds and tests ran on the shared test host through
  `tools/remote.sh`. The device smoke and the measurement ran as root on that host, one run each (plus the allowed re-runs).
- Scope: control messages and typed errors, `lunixd.toml` backend keys, the bucket runtime, the attach and detach flows over the merged M13
  driver, the tier, evictor and readahead in `lunixd`, the remote half of GC (M14) in the daemon, the CLI commands, `testsupport`
  (`TestBucket`, `with_backend`, `TwoHosts`), the stack tests, the M14 hard gate and the device smoke. Not in M16: `fsck --bucket` itself
  (M15; only its CLI plumbing is here), the exit gates X1 to X4 (M17), perf and request-count cells (M18), sync and write-through modes
  (phase 3), mirrors and `backend rm` (phase 5), snapshots (phase 4). No on-disk or on-bucket format changed.
- Docs written by run N: [control-protocol.md](../../../reference/control-protocol.md), [cli.md](../../../reference/cli.md),
  [gc.md](../../../reference/gc.md) (the daemon wiring), [attach-matrix.md](../../../reference/attach-matrix.md) (the bucket attach).

## Runs and commits

`p2/wire` starts at `main` `aaee1002`. 170 commits: 130 up to the merge of M15 (`dec909f3`) and 40 after it (`git log dec909f3..HEAD`).

| run | what | main commits |
|---|---|---|
| L0 | ownership block, deps (`lunix-cache`, `lunix-s3`, `lunix-destage`), `ErrorCode`s, ctl messages, `unsupported` constants, the `lunix-s3` server-time accessor, `check-seams` rule | `cdda697d` to `fb0d2e15` |
| A | `lunixd.toml` backend keys, `BackendFactory`, `ConfigBackends`, bucket runtime, credentials from the environment, redaction scaffold | `d8fb7dcf` |
| B | `TestBucket`, `HostBucket`, `with_backend` over the real `run_add`, production live set | `556365d7` |
| J | CLI: bucket commands, `--yes` rules, help texts | `d23bfd6b` |
| C | the attach flow (`stack/attach.rs`), wrappers, tier build, clock-skew probe, teardown classes T0/T1, typed errors, audit events | `7a4e50b1`, `f5056c0a`, `5359b8b3` (Fable 54) |
| D | the detach flow, `RemoteEngine`, mode cell, `pre_release`/`post`, recover threads, carry 68 (condemned re-flag at engine open) | `6e61fc47`, `6aabd96b` |
| E | `backend add`, `backend ls`, `mode`, `volume import` handlers | `c51b61ea`, `dd54036c` |
| F | evictor, lease guard, readahead; `lunix-cache` seed of the delete marks and the flight-map close (Q12) | `9de8caea`, `991cb48c`, `580a1516` |
| G | `TwoHosts`, the hard gate with positive control (`ByHand`) | `0847d3c3` and fixes |
| H | `SwitchHalf` in `lunix-sync`, the remote driver, the gate's `Daemon` variant through `attach_backend` | `a32d831f`, `276b53af`, hfix rounds |
| Ia, Ib, Ic | status cell and fields, `gc --remote-scan`, dry-run refusal, audit events; `gc_remote_*` keys, reply bounds, evidence prune, RC23; the reaper drain at stop | `a7b08ab0`, `e7711a65`, `88c435a8`, `f40b7bc9` |
| J2 | `fsck --bucket` plumbing, `status.backend`, add notices | `78b0c686` to `ce729b31` |
| K | `stack_bucket_roundtrip`, `stack_bucket_model`, `no_queue_thread_blocks_over_the_new_paths`, the churn test, `rpo_age_ms` source | `3f16d612`, `7701a496`, `735e49c4`, `b94e5ef7` |
| fix rounds | m16i (`707195cd`), m16ifix (`0420825d`), kfix, kfix2 (`640370d2`, `b7c16aaa`, `93209616`) | |
| L | `crates/lunixd/tests/root/m16-smoke.sh`, one root run | `b8547683`, `b6bd1ee8`, `7d5da03f`, `4fb938c1` |
| M | memory measurement (no code) | none |

The 40 commits after `dec909f3`, first-parent order (oldest first): run J2 (`fsck --bucket`, `status.backend`, notices, snapshots, the `deps:`
commit `582b68ce` for `tokio`); the m16i fix round (`98684fa2`, `d43cc024`, `707195cd`); run K (the thread-kind probe, the roundtrip and model
tests, the `deps:` commit `89c8a14f` for `object_store`, the `rpo_age_ms` source, the fence-park test, the ownership grant for the publisher
`present` set); the m16ifix round (`b0b94b1f`, `0420825d`, `b93ffde5`); the kfix round (`6d857c24` the publisher prunes its present set only
after a FULL, `e85998e4` unstarted writes parked for the fence fail at the close, `640370d2`, `ae492f87`, `bbefa867`, `c62e09b5`,
`05cb41ac`, `65563ff7`, `1563ea78`, `775811ed`, `f436a5e4`); run L (the smoke script, four commits); kfix2 (`b7c16aaa` the socket bind,
`84d09c40`, `93209616` the set-aside line of a failed offline run, `7f7b79ee`, `163339bc`); two `cargo fmt` commits.

## Reviews and rulings (summary)

- **Review 52 (Fable, design, before code):** six MUSTs, all accepted: M1 `floor_override` stays on the wire and answers `unsupported`
  (no lease waiver; recovery is deleting the stale `lease` object by hand); M2 a failed attach never releases, only the bounded detach does;
  M3 the remote stop is split into `pre_release` and `post`; M4 the unarmed `SwitchHalf` is fail-closed and marks that span an arm or swap
  read `Before`; M5 the engine-quiesce timeout is above the detach bound and a timeout never releases; M6 the hard gate has a positive control
  and is re-run through the daemon-built half. The SHOULDs were all taken (sliced waits with cancel, a clock-skew probe at every attach, carry
  68 gating run D, own bounds for the long calls).
- **Review 54 (Fable, run C):** FIX-THEN-CONTINUE, one MUST (a detach of a backend volume answered as a local one); fixed. SHOULDs: the tier
  stop and the volume `LOCK`, the leaked hold, startup cancel, the hot `Reclaim` loop, `list` blocking: fixed.
- **Review 55 (Fable, run D):** CONTINUE, no MUST. The release has one site; the quiesce, SIGTERM and watchdog paths never release.
- **Run E (Opus):** FIX-THEN-CONTINUE, two MUSTs (a detach after a live `backend add` answered as a local volume; an engine change outside
  the run's ownership, granted by the lead); fixed with the SHOULDs.
- **Run F (Fable):** FIX-THEN-CONTINUE, two MUSTs (readahead stop did not join, so `LOCK` could outlive the detach answer; the evictor role
  was read from the open-time snapshot); fixed.
- **Run G (Fable):** FIX-THEN-CONTINUE; findings taken before H.
- **Run H (Fable), then H fix (Fable):** FIX-THEN-CONTINUE twice; the half is armed only after both MUSTs and the STOP item were resolved.
- **Run I (Fable), then I fix (Fable):** FIX-THEN-CONTINUE (the new `DELETE` path), then CONTINUE.
- **Runs K, ifix2, pfix (Fable):** FIX-THEN-CONTINUE, one MUST (`rpo_age_ms` could read too small after the track dropped commits); fixed in
  `kfix`.
- **kfix (Fable):** FIX-THEN-CONTINUE, one MUST (the control socket publish replaced the path); fixed in `kfix2`.
- **kfix2 (Fable):** FIX-THEN-CONTINUE, one MUST (the start lock was a directory `flock` dropped at bind return); fixed in `kfix3` with a
  lock file held until exit, and the grace floor widened to the longest PUT.
- **kfix3 (Fable):** CONTINUE, no MUST; its SHOULDs and NITs landed in `nfix`.
- **Whole branch (Opus, two halves):** FIX-THEN-MERGE. Daemon M1 (class-B add resume) not real: a CONFIG naming the backend makes the
  plan `Finish`, which the attach path completes (cold test `class_c_restart_attaches_and_publishes`). M2 (a stuck engine's hold dropped)
  fixed: the hold is kept until restart and the offline steps refuse. Library S1 (an object whose DELETE landed and that is referenced
  again is never re-PUT) fixed for objects a FULL names again (distrust probe over the condemned list); S2 (a lost condemned list lets
  dedup into a deleted segment) fixed with `CondemnedState` and flag-all; the rest fixed or carried (`fina`, `finb`, `finc`).
- **Final round (Fable):** FIX-THEN-MERGE, one MUST (the flag-all collected one id per index entry, an OOM on a large volume); fixed in
  `find` (one id per segment). Lead answer to its S1: the evictor removes a local copy only after a HEAD answers 200 with the same size
  (`lunix-cache` `evict/evidence.rs`), so an object whose DELETE landed is never evicted; the persisted lost-list marker is carried.
- Review texts are in the lead's directory.
- **Lead rulings:** Q1, Q2, Q5, Q7, Q17 as Fable; Q6, Q9, Q10 accepted; Q12 grants (a) and (b) land before run F; Q13 required; the design
  answers to Q3 (flat dotted keys), Q4 (backend id, endpoint not bound by the CONFIG URL), Q18 (reconcile (d) set-aside is automatic, audited).

## Tests added

About 460 test functions over the branch (count of added `#[test]` and `#[tokio::test]` attributes from the merge base, proptest cases not
counted): `lunixd` 315, `lunix-cli` 49, `lunix-sync` 41, `lunix-cache` 23, `lunix-iface` 14, `lunix-engine` 8, `lunix-s3` 7, `lunix-gc` 5.
The mapped suites of the design (section 9): control-call tests with typed errors and the `unsupported` texts verbatim; the CLI snapshot and
redaction tests; `attach_with_backend_order`, `detach_release_order`, `attach_bucket_unreachable_waits_and_fails_typed`;
`stack_bucket_roundtrip` (3 modes x 2 chunk sizes), `stack_bucket_model`; `no_queue_thread_blocks_over_the_new_paths`;
`add_with_churn_gc_holds_objects`; the audit and redaction tests; the unit tests of `SwitchHalf` (every method unarmed, marks across an arm
or swap, no join under the coordinator mutex). The mutation targets of design section 9 were run by the implementers of the runs that
introduced each check. The final-tip gate results (fmt, clippy, tests, ownership, features, seams) are the lead's; this docs run ran none of
them.

**The hard gate** (`stack_bucket_orphan_gate`): green with its positive control (a known-dead object D is deleted on each host, at least two
complete marks after the EPOCH confirm, the clock past the grace) through both builders, `ByHand` and `Daemon` (through
`stack::attach_backend`); `gate_control_fails_for_a_half_that_never_admits` proves the control has teeth.

## Device smoke (run L2)

`m16-smoke.sh` against MinIO, one root run on the test host (no host detail here). Steps: create, attach, `backend add` under load, mkfs,
1 GiB fio verify, detach with release, import into a second directory, attach, verify again, second detach, leftovers check.

| step | result |
|---|---|
| `backend add` under fio load | 1.39 s |
| 1 GiB fio write | about 200 MiB/s |
| detach with release | 0.92 s |
| `volume import` | 88 ms |
| attach of the imported volume | about 10 s (the lazy index loads) |
| read on the imported volume | 413 MiB/s |
| `fsck`, leak grep, leftovers check | clean |

## Measure

`MALLOC_ARENA_MAX`, the lazy index and the warmer, and the `tip_resolver` cost (carries 50, 60, Q14 and the run F NIT). Measurement only; no
code changed (run M).

**Method.** Release build of `lunixd` from `p2/wire` at `4fb938c1` on the test host with a throwaway MinIO (`tools/minio.sh`), one root run
per variant, the daemon pinned to 4 CPUs as in `m16-smoke.sh` (the host has 16 CPUs, so glibc's default arena cap is 8 x 16 = 128). A 4 GiB
volume with 64 KiB chunks, integrity mode, `ext4`, 1 GiB written and verified with fio. Daemon 1: create, attach, `backend_add` (live), 20 s
idle, mkfs, 1 GiB write, detach (left to expire), attach `--reclaim` (publishes the backlog; `unsynced_bytes` reached 0 within 1 s), 30 s
idle, detach with release. Daemon 2 (own state directory, as a second host): `volume_import` (lazy index), attach, poll `volume_status`
until `index_state` is `complete`, 20 s idle, mount and verify the 1 GiB, detach with release. A sampler read `/proc/<pid>/status` (`VmRSS`,
`VmHWM`, `Threads`) and `/proc/<pid>/maps` once a second; arenas are anonymous `rw-p` mappings on a 64 MiB boundary whose mapping plus an
adjacent `---p` tail is exactly 64 MiB (glibc non-main heaps). Variant A: default environment. Variant B: `MALLOC_ARENA_MAX=2
MALLOC_MMAP_THRESHOLD_=131072`. fio throughput was the same in both (write 196 and 199 MiB/s, verify read 418 and 409 MiB/s). Not measured:
`RssAnon`, `RssFile` and `RssShmem`, so the split of RSS into malloc and other memory is inferred. One volume size and one write pattern only.

**Daemon 1 (backend volume, local data), MiB, RSS first / peak / last, arenas (writable heap MiB).**

| phase | A: RSS | A: arenas | B: RSS | B: arenas |
|---|---|---|---|---|
| started, idle | 8 | 5 (1) | 8 | 1 (0) |
| attached, no backend | 11 / 76 / 76 | 6 (1) | 11 / 76 / 76 | 1 (0) |
| after `backend_add`, 20 s idle | 570 / 577 / 576 | 56 (26) | 569 / 570 / 569 | 0 (0) |
| 1 GiB write | 618 / 1273 / 1273 | 61 (721) | 678 / 796 / 796 | 1 (9) |
| after reclaim attach and publish, 30 s idle | 1689 / 1689 / 1411 | 65 (817) | 1080 / 1080 / 1067 | 0 (0) |
| after detach, daemon alive | 384 | 73 (1098) | 141 | 1 (64) |
| `VmHWM` over the run | 1689 | | 1080 | |

**Daemon 2 (import, lazy index, warmer).**

| phase | A: RSS | A: arenas | B: RSS | B: arenas |
|---|---|---|---|---|
| started | 8 | 5 | 8 | 1 |
| import and attach reply | 21 / 87 / 87 | 46 (7) | 21 / 87 / 87 | 1 (1) |
| warmer running to `Complete` (3 s) | 666 / 1076 / 1076 | 122 (30) | 1069 / 1069 / 1069 | 1 (5) |
| 20 s idle after Complete | 1076 / 1076 / 1070 | 122 (30) | 1069 / 1069 / 1065 | 1 (5) |
| verify read of 1 GiB | 1072 / 1214 / 1214 | 122 (172) | 1068 / 1207 / 1207 | 2 (76) |
| after detach, daemon alive | 129 | 127 (180) | 164 | 2 (76) |
| `VmHWM` over the run | 1218 | | 1209 | |

Steady values: an idle backend volume 570 MiB (both); a backend volume after the 1 GiB write and publish, idle 1411 MiB (A) against 1067 MiB
(B); an imported volume with a complete index 1065 to 1070 MiB (both). Peaks: 1689 (A) against 1080 MiB (B) on daemon 1; 1218 against 1209
MiB on daemon 2. Threads peak at 66 (daemon 1) and 97 (daemon 2).

**Findings.**

1. No unbounded growth: RSS is flat while idle, `VmHWM` stays within 1.0 to 1.1 x the largest sample, arenas stop at the glibc cap. Only one
   1 GiB cycle ran; a long soak (many attach and detach cycles in one daemon) is open.
2. With default glibc settings the arenas multiply to the cap: 65 on daemon 1 and 122 to 127 on daemon 2 (97 threads). With
   `MALLOC_ARENA_MAX=2` there are 0 to 2 heaps plus the main arena.
3. The cap matters on the write path: the peak of daemon 1 falls by 0.6 GiB (1689 to 1080 MiB) and the residue after the detach from 384 to 141
   MiB (A keeps 1.1 GiB of arena heaps mapped, mostly freed but retained). On the import path it changes almost nothing (1218 against
   1209 MiB): the memory there is not in malloc heaps (writable heaps 30 MiB against 1.07 GiB RSS).
4. Not malloc: attaching the backend adds about 490 MiB at once (76 to 570 MiB, same in A and B) and a lazily imported 1 GiB volume reaches
   1.07 GiB RSS within 3 s of the attach. Carry 60's question is answered (the warmer reaches `Complete` in 3 s and RSS is flat after it) but
   the 0.5 to 1.0 GiB base per backend volume is unexplained; most likely mapped files (ring, slab) and caches, which `RssFile` would show.
5. Log noise: `lunix_gc::collector` warns "the commits/ listing is incomplete" at each pass on a volume with a backend until the remote half is
   adopted; this is expected (see [gc.md](../../../reference/gc.md#the-daemon-wiring-lunixd)).

**`tip_resolver` RAM (run F NIT).** It lists the local commits, reads and decodes each one and keeps only the highest FULL (at most one decoded
commit lives at a time), then opens a second `RadixMap` over the local nodes for the readahead resolver. Estimates, not measured: transient
about 22 KiB for the 21-commit smoke volume and about 1.6 MB of `CommitInfo` list at 1e5 commits; retained one tip commit and the second map,
whose leaf cache is bounded by `map_cache_max` (default 256 MiB) and fills only with leaves the readahead resolves. The RAM does not matter at
1e5 commits; the time does (1e5 reads, decryption and decode at each attach and each evictor start), not measured. A cheaper tip lookup would
remove both costs: a carry.

**Recommendation (in [cli.md](../../../reference/cli.md#unit-file-environment)).** Set `Environment=MALLOC_ARENA_MAX=2` and
`Environment=MALLOC_MMAP_THRESHOLD_=131072` in the `lunixd` unit file. They were measured together; the effect is the arena cap. The
threshold line is a precaution against the dynamic mmap threshold growing to 32 MiB; its separate effect was not isolated and it showed no
throughput cost. `mallopt` is not an option (`lunixd` denies `unsafe`). The settings do not bound the base of finding 4; budget about 1.1 GiB
RSS per attached backend volume of this shape.

## Deviations from the design

Where the code (or a later lead note) differs from design rev 2 plus its addendum:

- The control socket start differs from the design addendum (directory `flock`): after review a `.<name>.lock` file next to the socket
  (0600, never unlinked) is locked for the life of the listener (until process exit); the staging directory is bound directly and through
  `/proc/self/fd` only when the path would be too long; publish is by `link`, never by rename (`kfix2`, `kfix3`, `nfix`).
- The floor of `gc_remote_grace_ms` is the client's own deadline for the largest PUT (32 MiB, twice the segment target; call cap plus body
  at the minimum rate) plus the skew allowance: 72 s by default (the addendum had call cap plus skew, 40 s). The default grace is 240 s.
- `reconcile_set_aside` with `then:"failed"` is documented as upper bounds, per the lead.
- `gc` on a volume whose index is still lazy answers `busy` ("the index is still loading, ask again"), matched on the engine's refusal
  text, because the engine's error kind is the generic `Refused` (`nfix`).
- `DetachBody::Held` exists on the wire but the daemon never sends it: an engine `Held` or `Claiming` outcome is answered
  `left_to_expire` with a reason.
- An unknown `unpublished_bytes` is `u64::MAX` on the wire; the CLI prints `unknown` (`nfix`).
- `lunix detach --release` sends the same request as a plain detach (the daemon releases by default); the flag only turns a non-release into
  exit 10. `--no-wait` sends `release: false` and `no_wait: true`.
- A real `gc` pass is a long call with no reply bound (design 2.1 named only `BackendAdd`, `VolumeImport`, `Attach`, `Detach`); a call past
  its bound or a gone client answers `still_running` (exit 11, added by the addendum), also for ordinary calls.
- `volume_status.backend` carries fields the design did not name: `eviction`, `attach_note`, `remote_gc.uncondemned_marked`,
  `remote_gc.runs_without_local_file`, `remote_gc.starts_at_next_attach`, `remote_gc.kind_read_backoffs`; `warm.phase` words include
  `complete` and `not started`. `outage_exposure` and `requests.errors` are always absent (no source); `rpo_age_ms` has a source since run K.
- `mode local` on a local volume is a no-op that answers `now`; the design did not say.
- The design's 3.4 scan "at attach (after warm-up)" is the tenure's step 4, before the arm; the evidence prune is bounded to the newest 1024
  `gc/` objects.
- The carry 79 doc lines (N18 to N20) are in gc.md ("Records of the half"), where they belong, not in attach-matrix.md; attach-matrix.md
  points to them.
- `doctor` has its own exit codes (0, 1, 2) beside the generic table; `fsck` has 0, 1, 2 and 64.
- Release note, wire incompatibility: `Response::Detached` changed from a unit to a struct variant and the `VolumeState` variants now carry
  data, so an old CLI and a new daemon (or the reverse) do not decode each other: a successful detach shows as a protocol error. Accepted
  under the no-compat rule; upgrade both together.
- The control layer rejects `detach` with `release` and `no_wait` both set, and `mode` with `max_unsynced` 0 (`volume.json` refuses 0).
- The stop's last phase has four bounded joins (`POST_JOINS` 4: the retired half, publisher, renewer, tier); the detach bound is 250 s with
  the defaults. A quiesce reserves 5 s for the engine's local final commit, so `quiesce_timeout_ms` defaults to 45 s (was 30 s), and a daemon
  with a backend refuses at load a `quiesce_timeout_ms` that is not above `quiesce_publish_ms + 4 * remote_stop_join_ms + 5 s`.

## Carries to M17

- RC6 absence (the dedup-scope dependency).
- E3: `MarkProbe` stays until E3 (the collector publishes its uncondemn counters through the half; status reads them).
- A pumped clock (the tests advance a manual clock by hand).
- Dirty-map drain.
- Doctor exit-code tests.
- Index runs that only the bucket holds (`runs_without_local_file`) are never condemned by a pass of this host.
- Readahead refresh at the FULL cut.
- `delete_pack` order is untested.
- Share the grace floor code between the config load and the attach.
- A body-size check (`<= MAX_PUT_BYTES`) at the `lunix-s3` upload entry for every lane; today a const assert bounds segments only.
- `AttachHost::offline_failed` becomes a required method (the test hosts in `lunix-sync/tests/import_common` implement it).
- A non-blocking connect for the stale-socket probe (needs the `rustix` `net` feature).
- The `gc` lazy-index refusal gets its own engine error kind instead of a text match.
- Explicit-stop clock advance in the tests.
- `outage_exposure` has no source.
- A detach before the warmer has armed (C1) answers `left_to_expire`.

### From the final reviews (Opus whole-branch, Fable final round)

- First M17 item: a collector-to-publisher repair queue, so a segment or map pack whose DELETE landed after its introducing FULL and that is found referenced is PUT again (today only objects a FULL names again are re-PUT); plus a referenced-but-missing check in `fsck --bucket`. Release note: after such an event the bucket may lack an object until then; the local copy stays pinned (the evictor needs HEAD 200 with the same size).
- A persisted "condemned list was lost" marker, cleared only by a pass that checked every local object against a bucket LIST; while it stands, no evictor and every local object distrusted (Fable m16fin S1).
- Run repair when the list entry is dropped by a mark before the next FULL; a collector-driven distrust test (S2). Required `condemned_state` and an explicit has-backend flag (S3). A lazy index with a lost list refuses the open: a tenure-wide "no dedup into segments that existed at open" switch instead (S4). Re-PUT once per tenure (S5 remainder).
- A daemon-tested panic path for every stop step; `drop_when_alone` backoff and end.
- Daemon S4 remainder: skip the CONFIG scan on volumes that never had one (needs a state marker: format decision); share the rule with `check.rs`; confirm fsck clears a damaged old commit.
- Server-side bound of `gc --remote-scan` tested (S8).
- Credentials: explicit `chain = true` instead of the silent fall-through; `skew.rs` typed `NoDate` and a config-error variant for `RawS3::new`.
- Orphan path: the code drops the renewer (lease expires); amend design 3.4 row 7.
- Stuck engine: drop it once alone instead of leaking until restart; later attaches say why the volume is locked.
- Inventory LIST: a cancel check between pages, so a stopped driver overhangs one call cap at most; a held bucket call can keep LOCK after Detached (a reopen answers Busy).
- Budgets: repeat the quiesce budget check at backend attach (a backend volume needs no backend key); require one `remote_stop_join_ms` of headroom; enforce the 5 s commit reserve; tier join gets a share of the bound; unit file `TimeoutStopSec` against 45 s per device.
- Release notes: default `quiesce_timeout_ms` 45 s; `timeouts.engine_ms` 245000..249999 now refused; grace floor 72 s; wire incompat of `Detached`/`VolumeState`; an older lunixd takes no start lock.
- `AttachHost::offline_failed` required; non-blocking stale-socket probe; upload-entry body bound check in lunix-s3; gc lazy refusal its own error kind.

## Carries to M18

- `RssAnon`/`RssFile` split and a long soak (many attach cycles in one daemon), from the measure.
- `tip_resolver` time at 1e5 commits (or a cheaper tip lookup).
- A count of the two-lock mutants.
- The `hedges` assertion is vacuous.
- The `remote_drain` result pump.
- Live-add tier grace: a live `backend add` does not reach the grace check until the next attach.
- A live add does not start the evictor until the next attach.
- The accidental bucket repair at claim is lost: the publisher's `present` set is seeded at the claim and trusted for the whole tenure, so a
  claim no longer re-PUTs objects the next FULL names.
