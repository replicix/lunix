# Report: p2 M14 `remotegc` (remote delete, bucket orphans, compaction from the bucket)

## Header

- Milestone M14 `remotegc`, branch `p2/remotegc`. Plan: `02-p2-s3-backend.md`, section M14. Code tip before this report: `a55da6cc`. The commit that adds this file and the gc.md section is the final one.
- Date 2026-12-11. All builds and tests ran on the shared test host through `tools/remote.sh`; nothing was compiled on a workstation. No host detail is recorded in this branch.
- Backends: the fault store (`FaultyStore`) through the real blocking `lunix_s3::Backend` for the reaper tests, and an in-memory rig with a manual clock for the collector, gate and figures. No MinIO cell belongs to M14.
- **Every figure below was measured in a test rig with virtual time.** Times are rig time, counts are exact for the scripted history. No price or cost figure is claimed anywhere.
- FREEZE items taken in the design: FZ-R1 (dedup vouch by the tip root's hints), FZ-R2 (commit kinds kept for good), FZ-R3 (a remote delete waits while a root hints into the segment). `lunix-format` is untouched.
- User reference: [gc.md, "Remote objects"](../../../reference/gc.md#remote-objects-phase-2).

## What is built, by area

| area | commits | what |
|---|---|---|
| seams and config | `7f63bc0d`, `56912aa5`, `5376360d`, `2107ad71`, `db8e4c65`, `3166e277` | iface seams (authority window pin, remote objects, dedup scope, open floor), `RemoteConfig`, tier delete seams (`retire_cache`, `retire_pack`, delete mark `Marked`/`Sent`), id allocators latch their open floor, `Backend::volume`, `Authority::clock` |
| pure rules | `a7710599`, `e403b0bd`, `2379dbf4` | `lunix-gc/src/remote/`: eligibility, orphan rule, commit kind rule, vouch rule, grace in force |
| reaper | `782ab3a8`, `fb9b44c0`, `ba6a3a4d`, `0b243c35` to `cc5cca40` | `lunix-sync/src/reap/`: deleter and worker (fence check per key, prep, one attempt), `PublishRoots` and the window pin, scan, absence, evidence prune, pass floor |
| index gate | `58052f66`, `c3fa1ca6`, `16f4568a` | dedup scope and vouch in `lunix-index`, orphan and run sweep |
| collector hooks | `729ea36d`, `b86bab87`, `ae23bcb0`, `40471065`, `1f85ad6f` | hooks off by default, stage A/B/C split, the half over reaper and tier, `RemotePacks`/`RemoteCommits`, the `mutate` gate |
| compaction | `162e9ea7`, `31bbd948` | remote source scratch, merged ranges, GET rate, id verification of remote extents |
| rig and tests | `d04e9a91`, `f79576ea`, `2a34f98e`, `80cb3229`, `f1e5e547`, `f1bec77f`, `ece02ffb`, `b46b41d8` | the rig, zombie, crash, returning-host and phase 1 history tests, real-tier tests |
| gate and figures | `0b5f74f0`, `19e79258`, `a55da6cc` | churn oracle, the gate, the figures |
| follow-ups | `7d526854`, `9150f33f`, `1b84476e`, `f5620b2c` | an isolated EPOCH leftover is not a tip, a FULL's `index_packs` need not be local, fsck and mark fail closed on an index that cannot answer |

## Gate

| item | result |
|---|---|
| Distinct remote delete decisions | **200 448**: each `(owner epoch, key)` that was sent is counted once. 10 979 resends are reported apart. |
| Cells | 120: 20 seeds x 2 chunk sizes (16 and 64 KiB) x 3 modes (plain, integrity, encrypted) |
| Faults met in the gate | DELETE `Status` 2 892, `Timeout` 2 746, `AppliedThen` 2 778, `Hold` 2 831; LIST failures 5 719 |
| Other events met | lagging-publisher rounds 8 527, takeovers 1 094 |
| Live deletions | **0** |
| Oracle | independent: it recounts reachability from the roots only, over the bucket's object set, and does not use the collector's own facts |
| Each `remote_delete_needs_*` test red with its gate off | the `mutate` feature of `lunix-gc` has one gate value per check (`StaleHint` covers both hint conditions; `SourceVerifyId` gates the id check of compaction reads); CI runs the feature step; `tools/check-features.sh` refuses the feature in `lunixd` (a fixture proves it) |
| Crash points and zombie trace | tests `remote_crash`, `remote_zombie`, `reap_zombie`: the crash points of gc.md converge; the zombie late-delete and the two-takeover hold cases remove nothing a root names |

The gate decisions are keys, not attempts: a key sent twice in one epoch is one decision and one resend.

## Figures (design section 16)

All in the test rig, virtual time. Labels say what kind of number each is.

| figure | value | note |
|---|---|---|
| Churn: bucket after pass 10, L = 256 MiB live, 10 passes of overwrite churn | **1.79 L** at 16 KiB chunks, **1.81 L** at 64 KiB | bound `1.6 L + 64 MiB` = 1.85 L: met. Flat from pass 6. Each pass after the first reclaims at least about 0.95 L. |
| Control without the collector | grows without bound | an earlier run at a smaller L: 145 MB against a bound of 94 MB |
| Remote requests per GiB reclaimed | DELETE 1 509, LIST 289, GET 383, HEAD 0 | the GETs are the commit-kind probes; HEAD 0 means the measured history needed no `ConfirmGone` check |
| Compaction GET ratio (bytes fetched / bytes needed) | **1.034** (1 MiB segments), **1.036** (4 MiB) | a **lower bound**; the bound by design is live bytes plus 1 MiB per merge group |
| Footer reads per pass | **69.4** and **74.8** | a **worst case**, not a typical pass |
| Local-delete delay from the remote half | phase 1 mean 4.28 rounds (max 19); with remote GC mean 5.02 (max 20) | +0.74 round, about 74 s of rig time |
| Dedup ratio | 0.729 with the cross-epoch gate, 0.851 without | -0.122 |
| Time to the first freed byte after a short-space trigger | 30 s in phase 1, 240 s with the remote half | the 240 s is `gc_remote_grace`; the pressure grace does not shorten it |

## Known limits

- The rig's lazy successor keeps its local file, so "0 freed bytes" on that path tests the fake, not the real local half.
- Compaction from bucket-only sources is tested over the rig's tier double; the real tier path through `build_half` is M16.
- The churn bound and the figures are one scripted history per shape, not a sweep of workloads.
- Volumes with a phase 1 history rely on the M13 import and warm path to resolve orphan entries on a successor; test `phase1_history_two_takeovers_orphan_entries_resolve` covers two takeovers.

## Deferred to M16

- The real tier wiring: the call of `build_half`, the scan driver (attach and on request), `passfloor::seed` at attach, the dedup scope raise at open, the reaper thread start, drain at shutdown, `gc --remote-scan`, the `gc_remote_*` keys in `lunixd.toml`.
- The item-4 hard gate through real compaction (compaction that only the bucket can feed, end to end).
- The evictor's skip set: after a restart the condemned list must be the evictor's skip set before its first eviction.
- Carried from p2-evict: the urgent compact pass excludes sources not in `list_local()` (L2); the code here does not depend on it.

`fsck --bucket` and the bucket orphan report are M15. M14 only makes orphans collectable. The kept EPOCH commits are isolated leftovers below the floor and are not orphans (told to M15).
