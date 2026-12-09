# Plan 02 — Phase 2: one S3 backend (authority), async mode

Read `docs/plans/v1/CONVENTIONS.md` first, then "Execution rules for this
plan" below. This plan overrides CONVENTIONS in the places it names (commits
in worktrees, per-milestone `CARGO_TARGET_DIR`, where code runs), exactly as
`wip/01-p1-local-volume.md` did, and it **replaces** that plan's execution
rules (the p1 rules are outdated in places: the host runs one builder at a
time, branches are `p2/<name>`, the implementer rules file is the one named
below). The structure is the phase 1 plan's: Goal, Status, Execution rules,
Dependency graph, Layout, Cross-cutting rules, Common milestone template,
milestones with gates, Spec gaps, Out of scope, Report format.

Spec context: `docs/explanation/DESIGN.md` §6 (segments, bucket layout 6.1),
§8 (cuts 8.1, FULL commit 8.2, mount from a bucket 8.4, lease and fencing
8.5), §9 (backends, S3 client), §10 (read path, miss handling, readahead,
eviction), §11 (GC, the backend side), §13.3 (attaching S3 to a local-only
volume), §15 (security as it touches the bucket), §19 (failure matrix), §21
(testing); `docs/explanation/DECISIONS.md` ADR-2, 6, 7, 8, 9, 10, 11, 14,
15, 24, 26, 31, 32, 33 and the gate-outcome blocks of ADR-2, 14, 18;
`docs/reference/on-disk-formats.md` (§10 commits, §13 lease, §17 index run,
§20 `state/pins`, §21 `volume.json`, §22 paths), `docs/reference/gc.md`,
`docs/reference/attach-matrix.md`, `crates/lunix-format/FREEZE.md`; research
`docs/explanation/research/2026-11-11-cache-consistency-s3-protocol.md` and
`2026-11-11-constellation-reuse.md`; measurements `bench/s3probe/RESULTS.md`
(P0.10) and `bench/BASELINE.md`.

**Depends on:** plan 01 (phase 1 is closed: local volume, GC, fsck, formats
frozen and signed). **Status of this document:** a draft for the lead. Every
rule the spec does not state is listed under "Spec gaps for the lead" with a
recommendation, and the milestone text that depends on it says **decided
2026-12-06 (maintainer accepted the default)**. The plan never edits DESIGN.md, DECISIONS.md or any spec file.

## Goal

Add a first S3 backend, the **authority**, to a Lunix volume, and run it in
**async mode**, so that a volume can be created local-only and given a
bucket later (`backend add`), can be attached to a bucket from another host
(`volume import`), runs with a lease and a fenced commit chain, publishes its
FULL commits to the bucket every `T`/`B`, serves a working set larger than
its local disk (cache role with eviction and ranged, coalesced, hedged
GETs), and garbage-collects the bucket. **Phase 2 adds code, never
migrations**: the on-bucket formats are frozen (ROADMAP, FREEZE.md). Every
place where the plan needs a format change or a new object body is listed
under "FREEZE items" and goes to the maintainer; the plan does not decide it.

Phase 2 delivers (ROADMAP "Phase 2"):

- `backend add` with the initial sync; `doctor`.
- The lease with EPOCH commits and fencing.
- FULL commits and async cuts to the bucket with `T`/`B`/`B_max`.
- Eviction (S3-FIFO); miss handling with ranged, coalesced, hedged GETs;
  readahead.
- `volume import` (mount elsewhere).
- The backend side of GC and compaction: remote segment delete fenced on the
  lease epoch; compaction by ranged GET. (Local GC shipped in phase 1; mirror
  GC is phase 5.)
- The fault-injecting object store.

**Phase 2 exit** (ROADMAP, with the procedures fixed in this plan; see the
exit gates X1-X4 in M16):

- X1. The "destroy local, import at the latest commit, fsck clean" loop passes.
- X2. The two-daemon fencing scenarios pass.
- X3. The Stateright model of cut/commit/lease is green.
- X4. A volume larger than its local cache passes fio verify.

## Status (2026-12-04)

Not started. The plan is a draft; no milestone has run.

| milestone | crate / owner paths | model | review | status |
|---|---|---|---|---|
| M0 lead prerequisites (deps, tools, host, iface additions) | root `Cargo.toml`, `tools/`, additive `lunix-iface` | lead | n/a | not started |
| M1 `s3fault` fault-injecting object store | `crates/lunix-s3fault` | design-heavy | Opus | not started |
| M2 `model` Stateright model of cut/commit/lease | `crates/lunix-model` | design-heavy | **Fable design review before coding**, Opus code | not started |
| M3 `s3` the S3 client (lanes, AIMD, hedging, blocking façade) | `crates/lunix-s3`, `tools/minio.sh` | design-heavy | Opus | not started |
| M4 `doctor` | `crates/lunix-s3/src/doctor/**`, `crates/lunix-cli/src/doctor.rs` | routine | lead skim | not started |
| M5 `chain` remote chain: tip discovery, verify, EPOCH write | `crates/lunix-sync/src/chain/**` | design-heavy | **Fable design + diff**, Opus | not started |
| M6 `lease` lease, renewal, self-fence, steal, release | `crates/lunix-sync/src/lease/**` | design-heavy | **Fable design + diff**, Opus | not started |
| M7 `publish` upload pipeline, commit publication order | `crates/lunix-sync/src/publish/**` | design-heavy | **Fable design + diff**, Opus | not started |
| M8 `asyncmode` engine integration: epoch, T/B/B_max, fence, floor | `crates/lunix-engine` (named files), `crates/lunix-space` (a pressure source) | design-heavy | **Fable design + diff**, Opus | not started |
| M9 `backendadd` initial sync and CONFIG | `crates/lunix-sync/src/backendadd/**` | design-heavy | **Fable design + diff**, Opus | not started |
| M10 `miss` tiered reads, slab, coalescing, hedging | `crates/lunix-cache` | design-heavy | Opus (R1 over remote: independent) | not started |
| M11 `readahead` | `crates/lunix-cache/src/readahead/**` | routine | lead skim | not started |
| M12 `evict` S3-FIFO and segment eviction | `crates/lunix-cache/src/evict/**`, `crates/lunix-space` (callbacks) | design-heavy | Opus; trace study reviewed by lead | not started |
| M13 `import` `volume import` and the open of a partial local volume | `crates/lunix-sync/src/import/**` | design-heavy | **Fable design + diff**, Opus | not started |
| M14 `remotegc` the backend side of GC and compaction | `crates/lunix-gc/src/remote/**`, `crates/lunix-sync/src/reap/**` | design-heavy | **Fable design + diff**, Opus | not started |
| M15 `fsck2` fsck for the cache role and for a bucket | `crates/lunix-fsck` (named files) | routine | recommended | not started |
| M16 `wire` daemon, CLI, control protocol, in-process stack with a bucket | `crates/lunixd`, `crates/lunix-cli`, `crates/lunix-iface/src/ctl/**` | design-heavy | Opus | not started |
| M17 `exit2` exit gates X1-X4 | `tests/exit2/`, `bench/phase2/exit/` | routine (triage by lead) | n/a | not started |
| M18 `perf2` provider cells (AWS, OVH) and the request-count report | `tests/perf2/`, `bench/phase2/perf/` | routine (analysis reviewed) | n/a | not started |

Review column: "Fable design" is a review of the milestone's section of this
plan together with the model's counterexample-free run, **before the coding
agent starts** (the lead sends it; its findings are appended to the section as
"Design review outcome"). "Fable diff" is a review of the finished diff, only
for the milestones that touch leases, fencing, commit ordering or remote
delete eligibility (token-cut rules of 2026-11-27: Fable only on design and
durability diffs, Opus for ordinary code review, test-only and docs changes
get no Fable).

## Execution rules for this plan

### Where code runs

1. **Never compile, test or run anything on the maintainer's workstation.**
   Every `cargo` invocation, every test and every script runs on the **remote
   test host**, reached with `ssh "$LUNIX_HOST"` (the lead's brief sets
   `LUNIX_HOST` and adds `/data/cst/lunix-lead/bin` to `PATH`). `tools/remote.sh`
   is the wrapper that does this (sync, cargo, run, root); use it. Editing
   files and running `git` locally is fine. No plan file, report, log or
   commit message records a host name, an address, a user, an instance id or
   type, or a path on the remote host (write the kernel as `7.0.0`). `.env.host`
   is git-ignored.
2. **One builder on the host at a time.** Agents author in parallel, but every
   `cargo` build, test and CI run on the host takes the host build lock
   (`flock` on a lock file in the host base directory; `tools/remote.sh`
   takes it for `cargo` and `run`, M0 adds it if it does not). A waiting agent
   keeps editing. Wall-clock estimates in this plan therefore count queue
   time; the lead may grant a second builder in a brief.
3. **Long jobs run detached on the host**, with stdout and stderr redirected to
   a file under the milestone's host directory; the agent polls the file with
   bounded foreground waits (at most 10 minutes per wait, and no
   "sleep until done" loops). A job that exceeds its stated budget is aborted
   and reported, never extended (W8).
4. **One host directory per milestone:** `$LUNIX_HOST_BASE/<name>/` with
   `src/`, `target/` (`CARGO_TARGET_DIR`), `scratch/` (`LUNIX_SPIKE_DIR`).
   `-j 4` and `--test-threads 4` at most. Scratch is on a real file system
   (ext4 or xfs), never tmpfs. Disk budget per milestone: 10 GiB unprivileged,
   cargo target dirs at most 8 GiB; root runs and the MinIO data directory
   follow the M0 budget table (the 200 GB cap and `LUNIX_MIN_FREE_GIB` of the
   phase 1 plan still apply, `tools/remote.sh df-guard` before every
   `mkfs` and before every MinIO bulk cell).
5. **Root and ublk tests** are serialised across the project through
   `tools/remote.sh root` exactly as in phase 1 (W1-W9 of the phase 1 plan
   still apply to every device test; they are not restated). Only M16's device
   smoke, M17 and M18 need root.
6. **Never** `pkill -f` or `killall`; kill only PIDs you started and recorded.
   **Never attach `gdb`** to a live daemon. A daemon that is killed on purpose
   in a crash loop is killed by PID with `KILL` (that is the test); teardown
   never kills.
7. **EC2 machines** are started and stopped only by the lead through the ledger.
   Agents never start, stop or reboot a machine and never run the ledger tool;
   an unreachable host is reported, not worked around.
8. Host prerequisites the lead checks once (M0): `fio >= 3.36`, e2fsprogs,
   xfsprogs, `jq`, `rsync`, `flock`, `python3`, docker or an equivalent to
   run MinIO (as `spikes/s3probe/run-minio.sh` did), the xfstests tree of
   phase 1. A missing tool is reported "blocked: <tool>" at the start.

### Test backends and credentials

| backend | used for | credentials | when it is absent |
|---|---|---|---|
| `FaultyStore` over `InMemory` (M1), in process | unit tests, proptests, model conformance, every fault scenario, crash loops in the in-process stack | none | never absent |
| a local MinIO started by `tools/minio.sh` (M3), 127.0.0.1 only, throwaway credentials generated per run, unversioned and versioned bucket | integration tests, kill loops, exit gates X1, X2, X4, fio runs | generated by the script, held in a 0600 env file deleted at stop, never printed or committed | the test **SKIPs loudly** (script exit 77; `#[test]` prints `SKIP: <reason>` on stderr and returns). SKIP is acceptable on a host without docker only if the lead says so in the brief; M17's gates are mandatory and a SKIP there is a failed gate |
| AWS S3 Standard (same region as the host) and OVH Object Storage | **only** the named cells of M4 (doctor, one run each), M17 (X1 provider cell: 3 iterations) and M18 (perf and compat) | from the environment or an AWS profile only: `LUNIX_S3_<NAME>_BUCKET`, `_ENDPOINT` (omitted for AWS), `_REGION`, `_PATH_STYLE`, `_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY`, `_SESSION_TOKEN` (the P0.10 probe's variable scheme), never hardcoded, never in a file, never on a command line; the lead pipes short-lived credentials over ssh stdin | the step is **skipped and reported "skipped: no credentials"**; the milestone's own gate does not depend on it, the named cell does |

Every provider cell caps itself at 10 000 requests and 3 GB per run (the P0.10
caps) and writes only under its own key prefix (`lunix-p2-<cell>/<run-id>/`),
which it deletes at the end.

### Git workflow for parallel agents

1. Each milestone works in its **own worktree** `/data/cst/lunix-wt/<name>` on
   branch `p2/<name>` (the names are in the Status table), with logs in
   `/data/cst/lunix-wt/<name>-logs`, created by the lead from the commit that
   carries the milestone's dependencies.
2. **Commits are signed** (`git commit -S`, signing key via the ssh agent the
   brief names; never disable signing), message `<crate>: <what changed>`,
   **no trailers of any kind** (no `Co-Authored-By`, no "Generated with", no
   session link), and the same rule for every report, comment, issue and
   pull-request text. Never force-push, never touch `main` or another branch,
   never rewrite a merged commit. The lead reviews and merges.
3. **Ownership.** A milestone edits only the paths in its "Owns" line.
   `tools/check-ownership.sh` compares the branch with its merge base. M0
   teaches it the `p2/` branch prefix and the `p2-<name>.md` report name (it
   hardcodes `p1`). `tools/ownership.toml`: **each agent only adds its own
   block** `[<name>]` (and the shared `tools/ownership.toml` path is in every
   Owns line for that reason); `tools/remote.sh` refuses a milestone without
   a block. Always allowed: the milestone's report
   `docs/plans/v1/reports/p2-<name>.md`, `crates/<owned crate>/README.md` (at
   most 40 lines), and a dependency commit (`deps: add <crate> =<version> for
   <name>`, root `Cargo.toml` and `Cargo.lock` only; M0 pre-declares the ones
   this plan expects).
4. **Frozen crates.** `lunix-format` changes only through the maintainer
   (FREEZE.md). `lunix-iface` changes only through the lead and **only
   additively** (M0 lists the additions below; a milestone that needs another
   writes it under "Requests to the lead" with the exact diff). No backward
   compatibility, no compatibility shims, no version bumps (maintainer, 2026-11-14;
   kernel support older than 7.0 is the one exception): change code, goldens
   and tests directly. Reviewers do not raise missing compatibility.
5. **Done** means: every gate green on the host at the rebased head (command,
   commit id and result in the report); `tools/ci.sh` green; rebased on `main`;
   gates re-run after the rebase; signed, no trailers; the report committed
   last and used as the final message.
6. **Implementer rules:** `/data/cst/lunix-lead/p1-implementer-rules.md`
   (still the rules file; where it says `p1` read `p2`). **Rust style:** the
   one-page digest `/data/cst/briefs/rust-digest.txt` replaces loading the full
   `rust-skills` skill (maintainer exception of 2026-11-27); the project's
   conventions and this plan win on conflict, and conflicts are listed in the
   report.
7. **Integrity mode** detects tampering without preemptively reading data and
   without reading it back after writes; this holds for bucket reads too. The
   uploader therefore never GETs an object it has just PUT to verify it (a
   HEAD for size is not a data read and is allowed; the read-back of a *commit
   or lease* whose conditional PUT outcome is ambiguous is an ownership
   decision, not an integrity check, and is allowed; see rule 11).
8. **No pricing** in any report or bench file. Request counts and bytes are
   fine and required (PUT, GET, HEAD, LIST, DELETE per GiB written/read).
9. Agents never write anything under `/home` (snapshotted). No IP, host name,
   user or remote path appears in a file that is committed.

### Pace and priority

Long poles first: M1 and M2 start together (no dependency on each other),
then M3, then M5 and M6 together, then M7, M8, M9. M10 can start as soon as M3
merges. The durability milestones (M5-M9, M13, M14) each wait for their Fable
design review; the lead runs those reviews while the earlier code milestones
are in progress.

## Dependency graph

```
M0 lead prerequisites ──────────────────────────────────────────────────────────┐
   │                                                                            │
   ├── M1 s3fault (FaultyStore API) ────────────┐                               │
   │                                            ├── M3 s3 (client)              │
   ├── M2 model (Stateright, no code deps) ─────┤       │                       │
   │        │ (counterexample-free run)         │       ├── M4 doctor           │
   │        ▼                                    │       │                       │
   │   Fable design review of M5-M9, M13, M14    │       ├── M5 chain ──┐        │
   │                                             │       ├── M6 lease ──┤        │
   │                                             │       │              ├── M7 publish ── M8 asyncmode ── M9 backendadd
   │                                             │       │              │                       │              │
   │                                             │       ├── M10 miss ── M11 readahead          │              │
   │                                             │       │      │                               │              │
   │                                             │       │      └── M12 evict (needs M7 watermark)             │
   │                                             │       │                                                     │
   │                              M13 import  (needs M5, M6, M10, M8) ─────────────────────────────────────────┤
   │                              M14 remotegc (needs M7, M8, M10; M12 for the eviction/GC interplay)           │
   │                              M15 fsck2   (needs M10, M13)                                                   │
   │                              M16 wire    (needs M4, M8, M9, M13; starts the CLI/ctl part after M4)          │
   └─ M17 exit2 (needs M14, M15, M16, M12, M11, M2)   M18 perf2 (needs M17's first green X1, X4)
```

Crate dependencies (Cargo): `lunix-s3fault` (dev-dependency of everything that
talks to a bucket in tests) ← `lunix-s3` ← `lunix-sync`, `lunix-cache`.
`lunix-engine`, `lunix-ublk`, `lunix-journal`, `lunix-overlay`, `lunix-map`,
`lunix-index`, `lunix-store`, `lunix-destage`, `lunix-gc` stay free of
`lunix-s3` and of tokio: the engine talks to the bucket only through the
additive `lunix-iface` traits of M0 (below), implemented in `lunix-sync` and
`lunix-cache` and wired in `lunixd` (ADR-18: queue threads never run tokio and
never block; `tools/check-features.sh` gains a `cargo tree` check that none of
these crates depends on `lunix-s3` or `tokio`, M0). `lunix-fsck` depends on
`lunix-s3` and `lunix-cache` (M15) for its bucket mode. `lunixd` depends on
every crate. `lunix-model` depends on `stateright` and, for the conformance
tests of M17, on `lunix-sync` and `lunix-s3fault` as dev-dependencies only.

## Layout produced by this plan

```
crates/
  lunix-s3fault/   FaultyStore (ObjectStore wrapper), op log, Hold gate, bucket snapshots     (M1)
  lunix-s3/        Backend client: lanes, AIMD, hedged ranged GET, blocking façade, doctor    (M3, M4)
  lunix-sync/      chain/ lease/ publish/ backendadd/ import/ reap/   (everything that talks
                   to the authority and implements the iface traits for the engine)          (M5-M9, M13, M14)
  lunix-cache/     slab, TieredSegments/TieredPacks, miss coalescer, readahead, S3-FIFO,
                   eviction                                                                  (M10-M12)
  lunix-model/     Stateright model of cut/commit/lease, mutants, trace conformance          (M2)
  lunix-gc/src/remote/   the remote delete/compaction hooks (M14)
tests/exit2/       X1-X4 scripts, prefix writer, fencing harness                            (M17)
tests/perf2/       provider cells                                                           (M18)
bench/phase2/{s3,exit,perf,evict}/   RESULTS.md and raw/ per CONVENTIONS hygiene
tools/minio.sh     throwaway MinIO for the host (M3)
docs/plans/v1/reports/p2-<name>.md   one report per milestone
```

New binaries: none. `lunix doctor` is a subcommand of `lunix`; `lunixd` gains
the backend runtime (below). New control calls and CLI commands are in M16.

### Additive `lunix-iface` seams (M0 lands them; names are proposals)

The engine, GC and the space ladder are written against traits, so a bucket
joins them through new traits, never through a new dependency:

| trait / type | crate that defines it | implemented by | used by |
|---|---|---|---|
| `CommitObserver { fn committed(&self, info: &CommitPublished) }` (called by the coordinator right after C6, before C7) | `lunix-iface::sync` | `lunix-sync::publish` | `lunix-engine::coord` |
| `AuthorityState` (epoch, `FenceState::{Live, Fencing{since}, Fenced}`, `authority_tip`, `published_cut_seq`) read non-blockingly | `lunix-iface::sync` | `lunix-sync` | engine write path (park), status, GC, eviction |
| `ControlCommits { fn hold(&self) -> Result<ControlHold>; fn seal(&self, &ControlHold, kind: ControlKind) -> Result<SealedControl>; fn install(&self, &ControlHold, &SealedControl) -> Result<CommitSeq>; fn adopt(&self, &ControlHold, seq: CommitSeq, bytes: &[u8]) -> Result<CommitSeq> }` (EPOCH, CONFIG under the coordinator mutex; bucket first) | `lunix-iface::sync` | `lunix-engine` | `lunix-sync::backendadd`, attach |
| `PinKind::Unpublished` (one `PinRoot` per local commit above the authority tip) | `lunix-iface::store` | `lunix-sync::publish` as a `PinSource` | `lunix-gc` (already reads every `PinSource`) |
| `RemoteDeleter { fn delete_batch(&self, fence: &DeleteFence, keys: &[RemoteKey]) -> Result<DeleteReport> }` | `lunix-iface::gc` | `lunix-sync::reap` | `lunix-gc::remote` |
| `ExtentSource` chain: `TieredSegments: SegmentStore`, `TieredPacks: PackRead` (local, then slab, then bucket) | `lunix-cache` (implements existing traits) | `lunix-cache` | wiring only |
| `EvictHooks` for the two existing ladder steps `EvictCache`, `EvictSynced` (`lunix-iface::space` already names them) | existing | `lunix-cache::evict` | `lunix-space` |
| `SpacePressure` source "unsynced bytes" (ADR-32 anticipated it: "in phase 2 the unsynced bytes and the cache tier as further pressure sources of the same gate") | `lunix-iface::space` | `lunix-sync::publish` | `lunix-space::gate` |

`SpaceKind::Cache` already exists in the ledger and is charged for the slab.

## Cross-cutting design rules every milestone obeys

1. **Queue threads never block and never run tokio** (ADR-18). The bucket
   runtime is a dedicated multi-thread tokio runtime owned by `lunixd`
   (separate from the control server's); `lunix-s3::Backend` exposes a
   **blocking façade** for worker, read-helper and background threads that
   enters the runtime with `Handle::block_on` from a non-runtime thread, and
   returns `Error::Refused("blocking call on a runtime thread")` instead of
   deadlocking when called from inside a runtime. Queue-thread code never
   calls it; a miss parks the tag and resumes from the wake fd, as a store
   read does in phase 1 (`lunix-engine::read` helper pool).
2. **Bounded decode, bounded allocation, checked arithmetic**, now also for
   everything read from a bucket: a ranged GET is capped by the expected
   `OVH + clen` (the map entry's, never the response's `Content-Length`),
   LIST pages by a count, object sizes by the container limit, commit bodies
   by the §10.6 maxima. Sizes in a response are never trusted (DESIGN §15).
3. **Durable order, restated for the bucket.** An object a commit names is
   durable **in the bucket** before the commit object is created there
   (ADR-9). The local FULL protocol C1-C10 is unchanged; publication is a
   second stage that starts after C6 (M7). The `head` update is last and
   best effort. Local objects are deleted or evicted only by the rules of M12
   and M14.
4. **Fencing is the commit slot, not the clock.** Safety of the chain rests
   on create-only `commits/<n>` (`If-None-Match: *`) and on `epoch`
   monotonicity; the lease only decides *when to try* to take over and gives
   the owner a reason to stop. The one place the clock is safety-relevant is
   remote **delete** (S3 DELETE is not conditional): M14 states its rule.
5. **Never trust the bucket** (§15, R1-R4 apply to every read from it).
   Every ranged GET of data passes `OpenExpect` (R1) and recomputes the chunk
   id; map nodes are R2-checked; footers go through `MetaCodec::open` (R3);
   the lease is opened only through `open_lease_fresh(bytes, max(chain epoch,
   pins.max_epoch))` (R4); the chain is walked from the tip back to the floor's
   height through `RemoteCommitStore`, whose reads authenticate every commit.
6. **Crash points.** Every durable step of every new protocol has a named
   `crashpoint!("<crate>.<step>")` (names in each milestone, registered
   statically so `lunixd --list-crashpoints` prints them; M17 loops over the
   list). The fault store has its own **named fault points** for the bucket
   side (`s3.put.before_apply`, `s3.put.after_apply`, ...), which model the
   *other* machine surviving while this one dies.
7. **Both chunk sizes**: every property and crash test that sees chunks runs
   at 16 KiB and 64 KiB. **All three crypto modes** (`integrity`, `plain`,
   `encrypted`) run through every bucket-facing test that parses or seals a
   commit, a lease or a footer.
8. **Epoch.** From the first lease, `epoch >= 1`; every object id the owner
   allocates is `(epoch << 40) | counter` (the frozen `ObjId`), the allocator
   starts at `max(phase-1 rule, (epoch << 40) | 1)`, and an epoch of 2^24 − 1
   refuses a further attach with a typed error (test in M6).
9. **No format change.** A milestone that needs a byte layout, an object
   body, a `volume.json` key or a path not in FREEZE.md stops and asks the
   lead (the list is under "FREEZE items"). Local-only files a milestone adds
   (`state/sync`, `state/backend-add`, `cache/`, footer sidecars) are listed
   in its report and in FREEZE item FZ4; they are hints or operation journals
   that can be deleted and rebuilt.
10. **Errors.** `thiserror` in libraries, `anyhow` with context in binaries;
    S3 errors are redacted before they leave `lunix-s3` (no access key, no
    session token, no signed URL, no bucket path with credentials; a test
    greps every error string produced by the fault scenarios for the
    credential values); provider status codes map onto `lunix_iface::ErrorKind`
    (404 `NotFound`, 412 `AlreadyExists`/`Lost`, 5xx and timeouts `Io` with a
    `transient` flag in the typed error, 403 `Refused`).
11. **Read-back.** After an ambiguous conditional PUT (timeout, 5xx, 409 that
    outlasts its retries, a 412 on a retry) the client reads the object back
    and compares the bytes with its own body (`objcas::Verify::Body`) to learn
    whether its own write landed. This is used for `lease`, `commits/*` and
    `families/*/keyring` only, never for segments, packs or runs.
12. **Hedging** applies to GET and ranged GET only; never to PUT, DELETE or
    any conditional request (a doubled CAS is a bug generator).

## Common milestone template

Every milestone states: **Owns**, **Reads**, **Depends on**, **Model/Review**,
**Steps**, **Tests** (names, so the lead can grep), **Gate** (all must be
green; thresholds fixed in advance and not changed after seeing data,
CONVENTIONS rule 4), **Not to touch**. Every milestone also ends with the
common gate (`tools/ci.sh` green on the host, rebased, signed, report) and the
report format at the end of this file. "Not to touch" always includes: any
path outside Owns, `docs/explanation/DESIGN.md`, `DECISIONS.md`, the other
spec files, `lunix-format` (and `lunix-iface` except through the lead).

---

## M0 — Lead prerequisites (not an agent milestone)

The lead does these before dispatching M1 and records them in the first
status update. None of it is Rust the milestones own.

1. **Dependencies** (root `Cargo.toml`, exact `=x.y.z` pins, one `deps:` commit):
   `object_store =0.14.1` (the version replicix-core and the P0.10 probe use,
   features `aws`), `replicix-objcas` and `replicix-upload-concurrency` as git
   dependencies at the `replicix-core` rev already pinned for `chunkfmt`
   (`6fb59d2` today; if `objcas` needs a newer rev, that is a replicix-core
   change announced to the Constellation session first, see M1 step 1),
   `bytes`, `futures`, `async-trait` at the versions replicix-core resolves,
   and `stateright` (the lead names the exact version at dispatch time; it is
   the one new unknown). `tokio` is already pinned (`rt-multi-thread`).
2. **Tools.** `tools/check-ownership.sh` and `tools/remote.sh` accept the `p2/`
   branch prefix and `p2-<name>.md` reports; `tools/remote.sh` takes the host
   build lock for `cargo` and `run` (execution rule 2); `tools/check-features.sh`
   gets the `cargo tree` rule of the dependency section (engine, ublk, journal,
   overlay, map, index, store, destage and gc depend on neither `lunix-s3` nor
   `tokio`; fsck and lunixd may).
3. **Additive iface seams** of the table above, as one commit with docs and
   contract tests for the defaults; nothing else in `lunix-iface` changes.
   **Crate skeletons** for `lunix-s3fault`, `lunix-s3`, `lunix-sync` (empty
   modules `chain`, `lease`, `publish`, `backendadd`, `import`, `reap`),
   `lunix-cache` (empty modules `slab`, `tier`, `readahead`, `evict`) and
   `lunix-model`, with their `ownership.toml` stubs, so that parallel
   milestones never both create `lib.rs`.
4. **MinIO on the host** (docker image as `spikes/s3probe/run-minio.sh`
   used, or a binary); `tools/minio.sh` itself is M3's.
5. **Credentials** for the named provider cells (M4, M17, M18) are requested
   from the maintainer by the lead; without them those cells are skipped.
6. **Decisions** the lead takes from "Questions for the maintainer" before the
   milestone that needs them starts (each question names its milestone).
7. **FREEZE items.** FZ6, FZ8, FZ9 and FZ11 (rules the model and `chain`
   encode) are put to the maintainer **before M2 and M5 start**, together with
   Q4, Q5, Q8, Q18 and Q19; the rest of FZ1-FZ10 before M8. Nothing blocks M1,
   M3 or M4. The milestone text states the recommended answer of each question
   and the maintainer accepted the recommended answers on 2026-12-06.
8. **Disk and host budget table** (extends the phase 1 table): MinIO data
   directory at most 40 GiB for M17's X4 cell, 10 GiB elsewhere; M17 root
   runs at most 100 GiB peak, one at a time.

---

## M1 — `s3fault`: the fault-injecting object store

**Owns:** `crates/lunix-s3fault/**`, `tools/ownership.toml` (its block).
**Depends on:** M0. **Model:** design-heavy. **Review:** Opus.
**Reads:** DESIGN §19, §21 ("Fault-injecting object store: Constellation's
`faulty.rs` and `scripted_http.rs` pattern, covering CAS races, torn PUT
responses and latency"); `replicix-core/crates/objcas/src/faulty.rs` (the
pattern: `FaultyStore`, `OpKind`, `Calls`, `Fault`, `s3_error`) and
`scripted_http.rs`; `crates/lunix-testkit/src/faults.rs` (the crash-fault
vocabulary of the phase 1 fakes: `.before`/`.after` pairs, "dead handle,
durable image"); `bench/s3probe/RESULTS.md` (what real providers answer:
409 on concurrent `If-Match`, 412 on create races, a 5xx on a race loser).

**Why first:** every later milestone is tested against this store. Its API is
therefore fixed by this milestone and documented in the crate README (at most
40 lines) and rustdoc; later milestones may add faults, not change signatures.

**Reuse decision (decided 2026-12-06 (maintainer accepted the default), Q1):** `objcas::faulty` and
`objcas::scripted_http` are `#[cfg(test)] pub(crate)`, so they are not
importable. Default: copy the design and the code that serves it into
`lunix-s3fault` (MPL header kept on copied code, a `PROVENANCE` line naming
the replicix-core rev) and extend it. The alternative is an additive
`testing` feature in replicix-core that exports them (a replicix-core change
the lead announces to the Constellation session; both consumers then share
it). The API below does not depend on the choice.

**Steps:**

1. **`FaultyStore`**: an `object_store::ObjectStore` wrapper over any inner
   store (default `InMemory`), so the **real client of M3 runs on top of it**
   (retries, classification and CAS read-back are part of what is tested). One
   `Bucket` (the shared durable state) and any number of `Handle`s onto it:
   `Bucket::new() -> Arc<Bucket>`, `bucket.handle(name) -> Arc<FaultyStore>`.
   Each handle has its own fault script, its own clock offset and its own
   liveness, so one test can run **two daemons against one bucket**.
2. **Scripted faults** (per handle, matched by op kind, key substring and call
   ordinal like `objcas::faulty`; `Calls::{Nth(n), First(n), Every}`):
   - `Status(code)` and `Bodiless(code)`: 409, 412, 500, 503 (`SlowDown`),
     403, 404; the operation has no effect. The S3 error body is built the
     way `object_store` words it, so `objcas::classify` sees what it sees on
     the wire (`s3_error`).
   - `Timeout`: no effect. `AppliedThen(status)`, `AppliedThenTimeout`: the
     operation **takes effect**, the caller sees the failure (the torn PUT
     response: the case that makes create-only commits and lease renewals
     ambiguous).
   - `Truncated(n)`: GET returns the first `n` bytes as a complete response.
   - `Corrupt{offset, mask}`: GET (and ranged GET) returns the bytes with one
     byte xored. For tamper tests of R1-R3 through the bucket.
   - `Latency(dist)`: fixed, uniform, or a two-point mixture (for hedging
     tests: 99% 20 ms, 1% 2 s), counted on an **injected clock** (a
     `lunix_iface::clock::Clock`; tests use a virtual clock and
     `tokio::time::pause`), never on wall time.
   - `Partition{from, to}` on a handle: every op in the window times out
     (before or after applying, a parameter; "after" models in-flight
     requests that land during the partition).
   - `Hold`: the op is **parked** until the test calls `release(op_id)` or
     `release_all()`, then it proceeds (to the inner store, applying then).
     This is the **zombie gate**: an in-flight DELETE or PUT that lands
     minutes late. `hold_all(handle)` models a SIGSTOP'd process.
   - `StaleList{ops}`: LIST returns the state as of `ops` mutations ago
     (providers without read-after-write LIST; the tip probe must not rely
     on LIST alone).
   - `Reject412OnRetry`: a create whose first response was lost answers 412
     on the retry (the retried-PUT-landed case).
   - `Throttle{rps}`: 503 `SlowDown` above a request rate.
3. **Named crash faults on the bucket side**: `s3.put.before_apply`,
   `s3.put.after_apply`, `s3.delete.before_apply`, `s3.delete.after_apply`,
   `s3.list.mid_page`: `CrashAt{point, nth}` marks the **handle dead** (that
   daemon died: every later op from this handle fails with `Io`), while the
   bucket keeps its state (the other machine survives). `bucket.image()` and
   `Bucket::from_image(img)` snapshot and restore the whole bucket
   (kill-loop restarts in process).
4. **Op log**: every op, in one total order across handles:
   `OpRecord { n, handle, kind, key, range, outcome, applied: bool, t_start,
   t_end }`; `bucket.ops()` returns them. Tests assert ordering properties on
   it ("no commit PUT before every object it names was applied", "no DELETE
   applied by a handle after its fence").
5. **Counters**: per handle and kind (PUT, GET, ranged GET, HEAD, LIST,
   DELETE, bytes) for the request-count reports.
6. **Multipart** (create, put part, complete with `If-None-Match`, abort) with
   the same fault vocabulary, since index runs and large objects use it (M3).
7. **Providers as presets**: `Preset::{AwsLike, OvhLike, MinioLike,
   NoConditional, VersionedNonAtomic, B2Like}`: `AwsLike` answers concurrent
   `If-Match` swaps with 409 (the measured behaviour), `NoConditional`
   ignores `If-None-Match` (for doctor's negative case), `VersionedNonAtomic`
   lets two concurrent conditional PUTs both win (the Ceph RGW case),
   `B2Like` answers 501 for `If-None-Match: *`.

**Tests** (`crates/lunix-s3fault/tests/`): `faults.rs` one test per fault
kind (`applied_then_timeout_create_only`, `truncated_get`,
`corrupt_ranged_get`, `partition_window`, `hold_then_release_delete_lands_late`,
`stale_list`, `throttle_slowdown`); `two_handles.rs`
(`eight_way_create_one_winner_1000_rounds`,
`eight_way_swap_one_winner_409s_awslike_1000_rounds`); `oplog.rs`
(`total_order_across_handles`, `deterministic_replay`); `image.rs`
(`image_restore_roundtrip`); proptest `script_gen.rs`
(`random_scripts_never_panic_and_log_is_total_order`, 512 cases).

**Gate:** all tests above green; `eight_way_*` pass **1000 of 1000 rounds**
with exactly one winner and no torn read; `deterministic_replay`: the same
seed and script give a byte-identical op log in 100 consecutive runs; the
proptest runs 512 cases; no `unsafe`; `cargo test -p lunix-s3fault` finishes
in under 60 s; error strings of every fault contain no credential-like
substring. **Not to touch:** everything outside the crate.

---

## M2 — `model`: the Stateright model of cut/commit/lease

**Owns:** `crates/lunix-model/**`, `tools/ownership.toml` (its block).
**Depends on:** M0 (the `stateright` pin). No code dependency: the model is
written from the spec, so it can start with M1. **Model:** design-heavy.
**Review:** **Fable design review of the model's rules before coding** (the
list of rules below, with the lead's resolutions of G3-G10 attached), Opus on
the code. **Reads:** DESIGN §8.1-8.5, §11 (delete), §19; ADR-9, 24 (only the
lease/EPOCH parts), 31; the research note §3.3; this plan's G3-G10.

The model is the contract the code is checked against twice: before coding
(its exhaustive run and its mutants validate the protocol rules the lead is
about to hand to M5-M9, M14), and after (M17's conformance tests replay model
traces against the real `lunix-sync` on the fault store).

**State** (all small, bounded by constants):
- **Bucket**: `lease: Option<{epoch, owner, deadline, released}>` (versioned
  by an ETag counter so CAS is modelled), `commits: [Option<Commit>; SLOTS]`
  with `Commit {kind: FULL|EPOCH, epoch, owner, names: Set<ObjId>, cut}`,
  `objects: Set<ObjId>` (segments, with their `(epoch << 40) | n` identity as
  a pair `(epoch, n)`), `deleted: Set<ObjId>`.
- **Time**: a global tick `t` in `0..TMAX`; every owner has a **clock offset**
  in `{-SKEW, 0, +SKEW}` (so skew is explored, not assumed away) and a pause
  flag (a paused owner takes no step, then resumes with stale beliefs).
- **Owners** (2 by default, 3 in the steal configuration): `phase`
  (`Idle | Claiming | Live | Fencing | Fenced | Dead`), `epoch`,
  `lease_etag`, `valid_until` (own clock; set at the **send** time of the last
  successful renew), `local_tip: Seq`, `published: Seq` (highest own FULL on
  the bucket), `local_commits: [Seq -> {names}]` (async: local FULLs ahead of
  publication), `uploaded: Set<ObjId>`, `condemned: Map<ObjId, t>`,
  `inflight: Option<Op>` (one PUT/DELETE in flight that may land later: the
  zombie request).
- **Cut** abstraction: `write_seq` is a counter; a FULL commit has `cut ≥`
  every earlier cut; the model's data are the **sets of segment ids** a FULL
  names and the **liveness** of each id (an id is live iff the newest
  published FULL's map reaches it; the map is abstracted as a set).

**Two configurations.** (1) *Normal*: the lease is honoured, skew within the
allowance. (2) *Advisory lease*: `Steal` always enabled, clock offsets
**unbounded**, pauses arbitrary. **Safety (I1-I4, I6-I8, I10, I11) must hold in
configuration 2**; only I5 may use time, and only in configuration 1. Clocks
guard liveness and defence in depth, never I3 or I7 (Fable review, MUST 3 and 9).

**Added actions** (the rules under review): `Reference(o, id)` (a dedup hit: a
new local commit of `o` names an existing object `id`; allowed only under the
cross-epoch rule below), `Evict(o, id)` (drop the local copy), `Reconcile(o)`
(the attach reconcile cases (a)-(e) of the "Attach reconcile" section: publish
the backlog then EPOCH, or set aside and adopt), `DeleteCommit(o, seq)` (remote
commit delete below `chain_floor`, keeping the newest CONFIG), `OrphanDelete(o,
id)` (an earlier-epoch orphan, only after `o`'s own EPOCH is confirmed in the
bucket). `Restart(o)` keeps local commits and the persisted condemned flags.

**Cross-epoch rule in the model (normative, FZ9):** `Reference(o, id)` may
target an object whose id carries an **earlier epoch** only if a mark of `o`'s
*current* tenure found it live and it is not condemned; until that first mark
such entries are misses. Current-epoch ids follow the phase 1 rule.

**Actions** (each a named transition):
`Tick`, `SetSkew`, `Pause/Resume`, `Crash(o)` (loses local volatile state and
unpublished local commits? no: **keeps** local commits, loses `inflight`'s
fate: it may still land), `Restart(o)`; `LeaseAcquire(o)` (create, or CAS
swap when `released` or `deadline + skew_allowance` passed by o's clock, or
`Steal`), `LeaseRenew(o)`, `LeaseRelease(o)`, `LeaseLoseDetected(o)`;
`EpochCommit(o, slot)` (create-only at `tip+1`; on a taken slot: `Reread` then
retry or fence), `LocalFull(o)` (a local FULL with a fresh segment set,
possibly dropping an old live set to make garbage), `Upload(o, id)` (an
object PUT: may be `inflight`, lands later), `Publish(o)` (create-only commit
at its next slot, only if every named object is **in the bucket**; else
disabled), `Head(o)`, `Condemn(o, id)`, `Recheck(o)`, `DeleteBatch(o, ids)`
(**guarded by o's own `valid_until` margin**, the rule under test),
`LandInflight(o)`, `SelfFence(o)`, `ReadOnly(o)`.

**Invariants** (checked in every reachable state; each has a named property):
- `I1_single_commit_per_slot`: a slot is written at most once (create-only).
- `I2_epoch_monotone`: along slot order, `epoch` never decreases; every commit
  of epoch `e` has an EPOCH commit of epoch `e` at a lower or equal slot (its
  own EPOCH commit is its first commit in the chain).
- `I3_commit_names_exist`: at all times, every object named by a commit in the
  bucket's retained window exists in the bucket **or** is condemned-and-
  deleted only through a path that required it to be unnamed (this is the
  invariant the delete rule exists to keep): `no named object is ever absent`.
- `I4_no_zombie_commit`: a FULL of epoch `e` is never created after an EPOCH
  commit of epoch `> e` exists at a lower slot (the 412 rule).
- `I5_no_overlapping_validity`: while skew ≤ allowance, no two owners have
  **real-time-overlapping** validity windows (configuration 1 only; the earlier
  "same bucket epoch" wording was vacuous).
- `I6_prefix_image`: the chain of the bucket, replayed, equals the state of
  some local cut of some owner (the published image is a prefix cut).
- `I7_delete_fence`: a `DeleteBatch` is never applied (landed) at a bucket time
  at which a different owner's lease is already valid, **unless** the object
  was unreferenced by every commit the new owner could have seen and by every
  local unpublished commit of the deleting owner (the rule M14 gives); the
  property is "no live object deleted, and no object named by any chain a later
  owner adopts is ever deleted by an earlier owner, whenever its DELETE lands",
  stated on liveness and checked in configuration 2 (no clock in the premise).
- `I10_named_object_exists`: an object named by any commit of a live owner's
  **local** chain exists locally or in the bucket.
- `I11_reconciled_prefix`: after `Reconcile(o)` the owner's local chain is a
  prefix of the bucket's or the bucket's of it.
- `I8_no_named_unpublished_loss`: an object named by an unpublished local
  commit of a live owner is never deleted by that owner's GC (the
  `Unpublished` pin).
- `I9_floor`: an owner whose rollback floor is `f` never attaches to a tip
  `< f` (Rollback) and, with the G3 resolution, its floor is never above its
  own `published` tip while it holds a backend (the floor-after-publication
  rule).
- Liveness-flavoured (checked as reachability, not as always-properties):
  `L1_attach_possible`: from every reachable state with all owners dead or
  released, an owner can reach `Live`; `L3_backlog_recovers`: an honest owner that crashed with an unpublished
  backlog reaches `Live` and publishes it when no other owner acted;
  `L2_publish_possible`: a `Live` owner
  with no faults can publish its newest local FULL.

**Size and gate** (fixed in advance): constants `SLOTS = 6`, `OBJ = 3`
segment ids per epoch, `TMAX = 8`, `TTL = 3`, `SKEW = 1`, 2 owners with at
most 2 epochs each (`epochs 1..=3` including the first); the steal
configuration (3 owners, `SLOTS = 5`) separately. Required: the exhaustive
`checker().spawn_bfs()` (or `spawn_dfs` with symmetry reduction if memory
needs) finishes with **no counterexample** within **30 minutes and 8 GiB**
on the host with 8 threads, and the explored state count is **at least 1 000
000** (so the bounds are not vacuous). The report states the state count, the
unique count, the depth and the time per configuration.

**Mutants (the model's own tests; eight from the first draft, five added by the design review).** Each mutant disables one rule and the
checker must find a counterexample within the same bounds, and the test
asserts **which invariant** it breaks: `m_skip_slot_check` (commit without
the 412 rule: I1), `m_epoch_may_drop` (I2), `m_publish_before_upload` (I3),
`m_delete_without_valid_until` (I7), `m_delete_unpublished_named` (I8),
`m_floor_at_local_commit` (I9), `m_renew_without_ifmatch` (I5),
`m_no_skew_allowance` (I5 with `SetSkew` enabled), plus five from the design
review: `m_dedup_old_epoch_unmarked` (I3), `m_epoch_at_bucket_tip_with_backlog`
(L3), `m_orphan_gc_before_epoch` (I3), `m_evict_before_publish` (I10),
`m_pin_dropped_before_confirm` (I8). (`m_delete_without_valid_until` now breaks
nothing in configuration 2 by itself: it is kept as the depth-only mutant and
asserted to **not** be required for I7.) All thirteen must produce a
counterexample; a mutant that does not is a bug in the model.

**Tests:** `tests/exhaustive.rs::{two_owners, steal_three_owners}`,
`tests/mutants.rs::{all_thirteen}`, `tests/replay.rs::{trace_roundtrip}` (every
counterexample and every sampled path serialises to a `Trace` JSON that M17
replays: a list of `{actor, action, args}` steps and the expected bucket
state after each).

**Gate:** both exhaustive runs green at the bounds above; all thirteen mutants
caught with the named invariant; `trace_roundtrip` green; the report lists
every rule the model needed that the spec does not state (these become
entries of "Spec gaps for the lead", with the model's result as evidence).
**Not to touch:** everything outside the crate.

---

## M3 — `s3`: the S3 client

**Owns:** `crates/lunix-s3/**` (except `src/doctor/**`, M4's), `tools/minio.sh`,
`tools/ownership.toml` (its block). **Depends on:** M0, and the **merged API of
M1** (the lead merges M1's first commit with the `FaultyStore` signatures
before M3 starts its tests; M3 may start the library earlier).
**Model:** design-heavy. **Review:** Opus; the blocking façade and the hedging
logic get an independent read. **Reads:** DESIGN §9, §10.2 (miss handling),
§8.2 (upload order, AIMD); ADR-2 (including the gate outcome: 409 on
concurrent `If-Match`, 412 on create races), ADR-28 (two lanes: the flush
lane for commits and small DELTA bodies, the bulk lane with `upload_inflight_max`
32 MiB and `upload_share` 0.8 of measured goodput; phase 2 uses the lanes for
commits against segments, the DELTA part is phase 3), ADR-18; replicix-core
`objcas` (`cas.rs`, `classify.rs`, `aws_auth.rs`, `preflight.rs`, `probe.rs`)
and `upload-concurrency` (`AdaptiveConcurrency`, `ConcurrencyGate`);
Constellation `crates/engine/src/sources.rs` (EWMA and hedge scoring; read,
not a dependency); `bench/s3probe/RESULTS.md`.

**Reuse, in order of preference:** `objcas::amazon_s3_builder_resolved(_with)`
(credential chain, 30 s retry cap, `RedactingConnector`), `objcas::put_conditional`
and `CasPut` (409 retry of the same attempt, 412 read-back), `objcas::classify`,
`objcas::probe_cas_semantics` and `preflight` (M4), `upload-concurrency` for
both the PUT window and the GET window. **New code** is only what Lunix adds:
lanes, the segment-shaped uploads and ranged GETs, hedging, the blocking
façade, the Lunix key mapping, metrics.

**Steps:**

1. **`BackendSpec`** parsed from `s3://bucket/prefix` (+ `?region=&endpoint=
   &path_style=&allow_http=` for MinIO and non-AWS endpoints; the same options
   are read from `LUNIX_S3_<ID>_*` environment, never from a file). The
   volume root key is `lunix_format::paths::bucket_volume_prefix(prefix, uuid)`;
   **every** key is built by `lunix_format::paths` functions (never
   `format!`).
2. **`Backend`**: `Backend::open(spec, creds, runtime: Handle)` and
   `Backend::from_store(id, Arc<dyn ObjectStore>, runtime, cfg)` (tests pass
   `FaultyStore` or MinIO). Blocking API (cross-cutting rule 1):
   `get`, `get_range(key, range, ReadClass::{Demand, Prefetch, Gc})`, `head`,
   `put_create(key, Bytes, Lane)` returning `Created | Exists{size}` (a 412 on
   a create-only object is "already there": for segments, packs and runs the
   caller compares the size from a HEAD; for commits the caller reads the
   body, M5), `put_cas(key, Bytes, Expect::{Absent, Version(v)})` returning
   `Won(v) | Lost | Missing`, `put_plain` (`head`), `list(prefix, start_after,
   limit)` (paged), `delete(key, &DeleteFence)` (the fence is a closure-free
   token `{owner_epoch, valid_until: Instant}` checked **immediately before
   the request is sent and again before every retry**; an expired fence
   returns `Fenced` without a request, M14), multipart `put_large(key, reader
   or file, len)` (16 MiB parts, abort on failure, conditional
   `CompleteMultipartUpload` (`If-None-Match: *`) where `doctor` found it to
   work (AWS and OVH, P0.10), a plain complete only as the fallback; names are
   unique by the epoch rule either way). Delete requests carry the client-side
   time fence as **depth only**; safety of remote delete never rests on it
   (M14 rule 4).
   Async twins exist for `lunix-sync`'s own tasks. All errors are
   `lunix_iface::Error` with a `Transient` flag (cross-cutting rule 10).
3. **Single PUT up to 32 MiB; multipart above** (P0.10: multipart pays from
   25-32 MiB; segments target 16 MiB, so only index runs and a compaction
   output above the limit go multipart). The threshold is a config key
   `multipart_threshold` (default 32 MiB).
4. **Two lanes** (ADR-28 as used in phase 2): the **flush lane** (commit
   objects, `lease`, `keyring`, `head`; a small connection pool, default 3,
   never queued behind bulk) and the **bulk lane** (segments, packs, runs,
   `gc/` evidence, GET traffic has its own pools: demand, prefetch, gc). The
   bulk PUT lane has an in-flight byte cap `upload_inflight_max` (default
   32 MiB) and a token bucket at `upload_share` (default 0.8) of the measured
   goodput. Separate `reqwest`/`object_store` clients per lane so that a bulk
   upload cannot hold the commit's connection (P0.10 "lane" suite: a 4 KiB PUT
   during 8 × 16 MiB uploads stayed at idle latency with a separate client).
5. **AIMD** (`AdaptiveConcurrency` + `ConcurrencyGate`) separately for the PUT
   window and the GET window of each backend: initial 4, min 1, max 128 (the
   Constellation cap), observation windows as the crate defines them.
6. **Hedged GET.** Per backend, per `ReadClass::Demand` only (prefetch and gc
   reads are never hedged): an EWMA of p95 latency over the last 1 000 GETs
   (size-normalised: latency − size/goodput), a hedge fires when a request
   has been outstanding longer than `max(p95, hedge_min)` with `hedge_min` =
   20 ms; a **hedge budget** of 5 % extra requests over a sliding window of
   1 000 requests (a token bucket refilled 0.05 per request); the first
   response wins, the loser is dropped; hedged requests are counted
   separately. Never for PUT, DELETE, HEAD of a CAS or any conditional
   request (rule 12).
7. **Retries.** Transient failures (5xx, timeouts, connection errors, 503
   `SlowDown`) retry with exponential backoff and jitter, capped at **30 s per
   call** (DESIGN §9) by `objcas`' client; above the call cap the typed error
   `Transient` goes to the caller, who decides ("hard mount" policies are the
   callers': the uploader retries forever in async mode, a guest read gives
   up after `read_timeout_ms`). 409 on a conditional PUT retries the same
   attempt (`objcas::busy_retries`, 5, backoff 50 ms to 1 s).
8. **Metrics** (`BackendStats`, lock-free counters): requests per kind and
   lane, bytes, hedges fired/won/budget-denied, retries, 409s, 412s, 5xx,
   in-flight, AIMD windows, EWMA p50/p95 per lane, `last_success_at`.
9. **`tools/minio.sh start|stop|env|clean`** generalising
   `spikes/s3probe/run-minio.sh`: one throwaway container per agent (name and
   port derived from the milestone name), bound to 127.0.0.1 only, data
   directory under the milestone scratch, throwaway credentials generated
   from `/dev/urandom` into a 0600 env file (`LUNIX_S3_TEST_ENDPOINT`,
   `_BUCKET`, `_VBUCKET` for the versioned bucket, `_ACCESS_KEY_ID`,
   `_SECRET_ACCESS_KEY`, `_REGION`, `_PATH_STYLE=1`, `_ALLOW_HTTP=1`),
   removed on `stop`/exit; refuses to run when the container exists; exit 77
   when docker is missing.

**Tests:** `tests/client_faults.rs` (every method × `{ok, 404, 412, 409 then
ok, 409 × 6 (exceeds retries), 500 then ok, timeout, applied-then-timeout}`:
`create_only_applied_then_timeout_reads_back_own_body`,
`delete_fenced_before_request`, `delete_fenced_before_retry`,
`range_get_exact_bytes_and_cap`), `tests/lanes.rs`
(`flush_lane_not_queued_behind_bulk`: 8 × 16 MiB uploads against a
latency-injected store on a virtual clock, then a 4 KiB create-only PUT on the
flush lane), `tests/aimd.rs` (`window_finds_knee`), `tests/hedge.rs`
(`hedge_cuts_p99_within_budget`, `hedge_budget_zero_sends_none`,
`hedge_never_on_put_or_cas`, `prefetch_not_hedged`), `tests/redaction.rs`
(`no_credentials_in_any_error_string`: the access key, secret and session
token of the test are generated and grepped for in every error and `Debug`
output of every fault scenario), `tests/blocking.rs`
(`blocking_call_from_runtime_thread_is_refused_not_deadlocked`),
`tests/keys.rs` (every key built through `paths::*`; a `grep`-style test over
the crate source fails on `format!("segments/` and the like),
`tests/minio.rs` (ignored; env-gated: the full method set against MinIO,
unversioned and versioned buckets, 100 rounds of the 8-way create and 8-way
swap, a 40 MiB multipart object, ranged GET at object edges).

**Gate (fixed in advance):**
- Everything above green; the MinIO test runs (not skipped) on the host.
- `flush_lane_not_queued_behind_bulk`: the flush-lane 4 KiB PUT's p50 and p99
  while 8 bulk uploads are in flight are each ≤ 1.5 × the idle values (virtual
  clock, 200 samples); on MinIO the same cell is recorded but not gated.
- `window_finds_knee`: a store whose throughput saturates at 64 MiB/s with a
  per-request latency of 100 ms: after 120 virtual seconds the PUT window is
  within ±25 % of the knee window and never moves more than 2 steps between
  adjacent observation windows over the last 60 s.
- `hedge_cuts_p99_within_budget`: 20 000 GETs against a 99 % 20 ms / 1 % 2 s
  mixture: p99 with hedging ≤ 3 × p50, and extra requests ≤ 5.5 % of the
  total; with the budget at 0, exactly 0 extra requests.
- `no_credentials_in_any_error_string`: zero hits across ≥ 2 000 injected
  errors.
- The crate has no dependency from queue-thread crates (the M0 check).
**Not to touch:** `lunix-format`, `lunix-iface`, every other crate.

---

## M4 — `doctor`

**Owns:** `crates/lunix-s3/src/doctor/**`, `crates/lunix-cli/src/doctor.rs`
(the clap subcommand definition and its call into the library; the dispatch
line in `cli.rs` is M16's), `tools/ownership.toml` (its block).
**Depends on:** M3. **Model:** routine. **Review:** lead skim.
**Reads:** DESIGN §9 ("`lunix doctor s3://…` probes"); ADR-2 (the authority
rule and the versioned-bucket rule); `objcas::probe` (`probe_cas_semantics`,
`CasProbeReport`, `Versioning`) and `preflight` (`PreflightCheck`);
`spikes/s3probe/` (suites `sem`, `cond`, `sizes`, `pairs`, `lane`, `net`) and
`bench/s3probe/RESULTS.md` (what a pass looks like).

**What it decides:** may this bucket be an **authority** (`backend add`
refuses a bucket that fails), and what its latency and throughput are.

**Steps:** reuse `probe_cas_semantics` and `preflight` for the checks
DESIGN lists (create-if-absent 412; `If-Match` swap and stale 412; the 8-way
concurrent create and the 8-way concurrent `If-Match` swap with one winner in
every round, 20 and 100 rounds as P0.10; ranged GET; read-your-write by GET and
LIST; LIST after PUT; multipart create/abort and a **conditional**
`CompleteMultipartUpload` is probed and reported but not required, since
phase 2 uses no conditional multipart), add: clock skew against the bucket's
`Date` header (median of 5), latency and throughput at 4 KiB, 64 KiB, 1 MiB,
4 MiB, 16 MiB (5 samples each, concurrency 1; plus 8 × 16 MiB parallel), bucket
versioning state (read-only; **the verdict comes from the concurrent-CAS probe
on the versioned bucket, not from the status**, OVH reports no status while it
returns version ids), and a hand-off verdict. Output: a table, `--json`, and
the exit code 0 (authority-capable), 1 (capable with warnings), 2 (not capable
or cannot run). Everything is written under `lunix-doctor/<run-id>/` and
removed at the end, including open multipart uploads (aborted).

**Thresholds (decided 2026-12-06 (maintainer accepted the default), G19, defaults used until then):** skew
above 5 s is a warning, above the allowance (10 s) fails the authority verdict
(lease TTL 90 s, renewal 30 s; after the clock-free delete rule of M14 skew
costs liveness and defence in depth only). The renewals of M6 also read the
bucket's `Date` header and alarm above the allowance; a probe round with more than one winner or any
torn read fails; budget per run: at most 400 requests and 64 MiB transferred
(the P0.10 sweep was 8 000 requests; doctor is not a benchmark), `--thorough`
raises it to the P0.10 caps (10 000 requests, 3 GB).

**Tests:** `tests/doctor_presets.rs` against `FaultyStore` presets
(`aws_like_passes_with_409s`, `no_conditional_fails_naming_the_probe`,
`versioned_non_atomic_fails`, `b2_like_is_mirror_only_not_authority`,
`skewed_clock_warns_then_fails`, `cleans_up_its_prefix_and_multiparts`:
`list` of the bucket is empty afterwards, `request_budget_respected`),
`tests/doctor_minio.rs` (ignored, env-gated: passes on the unversioned and the
versioned MinIO bucket).

**Gate:** presets behave as named; the cleanup test leaves **zero** objects
and zero open multiparts; request budget respected on every preset; MinIO run
passes (exit 0) on both buckets. Provider cells (**named cells, need
credentials, skipped and reported without them**): one run each against AWS
S3 Standard and OVH, expected exit 0; the report records the table.
**Not to touch:** `lunix-s3` outside `doctor/`.

---

## M5 — `chain`: the commit chain on the bucket

**Owns:** `crates/lunix-sync/src/chain/**`, `crates/lunix-sync/tests/chain_*.rs`,
`tools/ownership.toml` (its block). **Depends on:** M3 (client), M1; the model
(M2) run is the design input. **Model:** design-heavy. **Review:** **Fable
design review before coding; Fable and Opus review of the diff** (it decides
who may write the next commit).
**Reads:** DESIGN §8.2 (numbering, chain fields, upload order), §8.4 steps
1-4 and 6, §15 (R4); ADR-9 (including the 2026-11-12 amendment), ADR-24 (only
the discovery steps and the EPOCH `authority` field), ADR-31;
on-disk-formats §10 (commit bodies, chain rules 10.7), §20 (`state/pins`,
the walk back to the floor); `crates/lunix-fsck/src/chain.rs` and
`crates/lunix-engine/src/recover.rs` (the phase 1 chain verification and R4
code: reuse it, do not fork it); `crates/lunix-crypto/src/attach.rs`;
`attach-matrix.md`; the phase 1 reviews `01-p1-m12a-review.md` (fork window)
and `01-p1-m14-m13a-review.md` item 8 (`pins.max_epoch` against the chain).

**Rules to implement (restated; get them exactly):**

- **Tip discovery** (§8.4 step 2): `head` is an **advisory hint**, never
  trusted. Start from the hint, LIST `commits/` from it
  (`start_after = commit(hint - 1)` so the hint's own slot is included), take
  the highest key, then **probe forward with HEAD** `commits/<tip+1>` until
  404. A hint that is absent, unparsable, or above the real tip (its slot is
  404) falls back to a LIST of the whole `commits/` prefix (it holds only the
  retained window, small). Contiguity is required **only inside the
  window `[chain_floor .. tip]`** of the newest FULL at or below the tip: a
  missing commit there is `ChainGap`, never a silent shorter chain. Keys
  **below** `chain_floor` may have holes (the newest CONFIG kept by G13, the
  rollback-floor window, remote commit deletes interrupted in the middle of a
  batch) and are ignored except for the CONFIG lookup and the R4 walk. LIST alone is never trusted (a store with stale LIST
  is a fault preset): the forward probe is what finds the true tip.
- **Authentication.** Every commit read is opened through the volume's
  `CommitCodec` (AEAD in `encrypted`, HMAC in `integrity`, checksum in
  `plain`); a commit that does not authenticate is a typed error, never
  skipped. The chain is verified from the **newest FULL ≤ tip** (it carries
  `chain_floor`) down to `chain_floor`: `parent_hash` equals
  `CommitCodec::object_hash(parent bytes)`, `commit_seq` contiguous, `epoch`
  non-decreasing. Verification stops at `chain_floor`, whose parent may be
  absent; the genesis `parent_hash` is the BLAKE3 of `volume`.
- **R4** (normative, §8.4 step 4 and ADR-31): after the chain verifies,
  compare the tip with the local floor from `state/pins`: below
  `max_commit_seq` is `Rollback`; at that height with another hash is `Fork`;
  above it the chain is walked back to height `max_commit_seq` (every link
  authenticated, **also below the tip's `chain_floor`**, through the bucket
  here) and must reach `tip_hash`, else `Fork`; a walk that cannot be
  completed is `ForkUnverifiable`. **Decided 2026-12-06 (maintainer, Q5, G4, FZ8):** when the floor's height is *below the tip's*
  `chain_floor` because another tenure's GC deleted those commits, the walk
  cannot complete. Return the typed notice `FloorBelowRetained{floor,
  chain_floor}` and attach **only if the commit at the tip's `chain_floor`
  carries an epoch above `pins.max_epoch`** (another owner has held the volume
  since this host last verified it; honest A-B-A churn passes). If that epoch
  is not above the pin, or a link that *should* exist (at or above
  `chain_floor`) is missing, the result is `ForkUnverifiable`. Floor and
  `max_epoch` are raised **together** whenever a chain verifies and R4 passes,
  also if the lease step then fails.
- **`pins.max_epoch`** is compared with the chain's newest epoch (item 8 of
  the M14 review): the lease and the chain must not show an epoch below it
  (`EpochBelowPin`), and the pin is raised after a verified attach.
- **EPOCH write** (§8.4 step 6): `claim_epoch(lease_epoch, slot, tip)` takes
  the slot **from the reconciled tip** of the "Attach reconcile" section (after
  any backlog was published, Fable MUST 1), never from the bucket tip alone. It
  builds an EPOCH commit at `slot` (= reconciled `tip + 1`) (`parent_seq = tip`, `parent_hash`, `epoch = lease_epoch`,
  `created_at = max(now, parent.created_at)`, optional `authority` field
  unused in phase 2) through `ControlCommits::seal`, `put_create` on the flush lane;
  the local write is `ControlCommits::install` (created, or a byte-equal occupant), `adopt` for a lower-epoch EPOCH or CONFIG occupant, and for a lower-epoch **FULL** occupant a return to attach reconcile (d) or (e) before the retry; an occupant of an equal or higher epoch that is not byte-equal is `Fenced`. Never re-seal a slot inside one attach: keep the first bytes and retry the PUT with them. Outcomes:
  - created: success; the caller writes the same bytes to `state/commits/` and
    raises the floor **after both are durable** (the deferred item "the
    floor after an attach-time EPOCH commit", p1 M12a review).
  - 412 whose occupant is **byte-equal** to ours (a retried or timed-out PUT
    that had landed, read back, rule 11): success.
  - 412 whose occupant is another owner's commit of a **lower epoch**
    (a zombie of the previous tenure published between our lease CAS and our
    EPOCH write): re-read, verify the occupant (it is a valid continuation),
    advance `tip` (`adopt` for EPOCH or CONFIG; reconcile (d) or (e) for a
    FULL), retry at the next slot. Bounded: at most 16 rounds, then
    `ClaimStarved`.
  - 412 whose occupant has an epoch **equal or higher** than ours but is not
    ours: we lost; `Fenced{observed_epoch}`; the caller stops.
  - an occupant of kind **TRANSFER** (authority moved, phase 5 writes it):
    `AuthorityMoved{to}`; phase 2 refuses with a clear message (it cannot
    follow); the code path exists and is tested because the *reader* must
    never mistake it for data.
  - an occupant of kind DELTA (phase 3 writes them): `Unsupported`.
  - epoch at 2^24 − 1: `EpochExhausted`.
- **`RemoteCommitStore`**: a read-only `lunix_iface::store::CommitStore` over
  the bucket (`get`, `list`, `tip` through the rules above; `put`, `delete`,
  `set_aside` return `Refused`), so `lunix-fsck` (M15) and import (M13) read
  the bucket through the code the engine already trusts.
- **`head`** (FZ1): `publish_head(seq)` writes the advisory body on the bulk
  lane, best effort; the format is the one the maintainer signs off (default
  `<commit_seq:016x>\n` as UTF-8). Readers parse tolerantly and treat any
  failure as "no hint".

**Reuse note.** The phase 1 engine and fsck each have their own R4 and chain
code. If the check is not a pure function today, M5 extracts one pure
function `lunix_store::chain::check_floor(...)`/`verify_links(...)` over a
`Fn(CommitSeq) -> Result<Vec<u8>>` reader, switches the engine's recovery and
fsck to it in the same commit (ownership exception: those two call sites
only, named in the report), and the phase 1 tests must stay green unchanged.

**Tests:** `find_tip_head_absent`, `find_tip_head_stale_low`,
`find_tip_head_above_real_tip`, `find_tip_stale_list_probe_forward`,
`find_tip_gap_is_chain_gap` (inside the window only),
`find_tip_holes_below_chain_floor_ok`, `find_tip_kept_config_below_floor_ok`,
`r4_floor_below_chain_floor_epoch_condition` (epoch above the pin: notice and
attach; not above: `ForkUnverifiable`; floor and `max_epoch` raised together), `verify_broken_parent_hash`,
`verify_decreasing_epoch`, `verify_forged_mac_integrity`,
`verify_plain_checksum_only_detects_corruption`, `verify_spliced_chains`
(two valid chains, a commit of one at a slot of the other: caught by
`parent_hash`), `r4_rollback`, `r4_fork_at_height`, `r4_fork_above_floor_walk`,
`r4_forkunverifiable_when_link_deleted`, 
`pins_max_epoch_above_chain`, `claim_epoch_clean`, `claim_epoch_retried_put_landed`
(applied-then-timeout), `claim_epoch_zombie_commit_in_between`,
`claim_epoch_lost_to_equal_epoch`, `claim_epoch_transfer_occupant`,
`claim_epoch_delta_occupant`, `claim_epoch_starved_after_16`,
`claim_epoch_epoch_exhausted`, the 3 crypto modes in each verify test, proptest
`chain_verify_never_accepts_a_different_chain` (2 000 cases: a generated
chain with one random mutation among {byte flip, drop, swap, replay an older
commit at a slot, replace an epoch, cut the tail}; the verifier either returns
the oracle's chain unchanged or errors, never a different chain, with
`plain` mode allowed to accept a flip only where the checksum is recomputed by
the mutator).

**Crash points:** `epoch.before_put`, `epoch.after_put`, `epoch.after_local_write`,
`epoch.after_floor` (the engine side restarts at each; the next attach must find
the EPOCH commit already in the bucket, accept its own bytes, and not write a
second one).

**Gate:** all tests green on the fault store; the 8-claimant race
(`claim_race_8_way_500_rounds`, two daemons' worth of lease holders is not
possible, so the race is **between a lease holder and a late zombie commit**,
the F8 scenario below) yields in 500 of 500 rounds a chain that verifies and
has exactly one EPOCH commit per epoch; the model's trace for F8 replays
against the real code (M17 does the full conformance; here one trace); the
proptest 2 000 cases; phase 1's engine and fsck suites unchanged and green if
the reuse extraction was needed. **Not to touch:** `lunix-sync` outside
`chain/`; engine and fsck except the named call sites.

---

## M6 — `lease`: ownership of the volume

**Owns:** `crates/lunix-sync/src/lease/**`, `crates/lunix-sync/tests/lease_*.rs`,
`tools/ownership.toml` (its block). **Depends on:** M3, M1; M5 for the chain
epoch (a stub `ChainEpoch` trait lets M6 start in parallel). **Model:**
design-heavy. **Review:** **Fable design review before coding; Fable and Opus
diff review.**
**Reads:** DESIGN §8.4 step 5, §8.5, §19 (network partition, two daemons);
ADR-2, ADR-9 (ownership), ADR-24 (`transferred_to`); on-disk-formats §13
(the lease body), §4.4 (metadata AAD); `lunix-format/src/lease.rs`,
`lunix-crypto/src/meta.rs` (`seal_lease`, `open_lease`, **`open_lease_fresh`**,
`lease_is_stale`); `objcas::lease` is Constellation's lease (a different body
and semantics) and is **not** reused except as a pattern for the renewal
loop; attach-matrix R4 rows; ADR-31.

**The object.** `lease` at `<volume prefix>/lease`, a sealed (encrypted) or
MAC'd (integrity) or checksummed (plain) envelope of kind 2 whose body is
`{epoch, owner.host, owner.cluster, deadline (TimeMs), released,
transferred_to?}`. Mutated only with `If-Match` on the last ETag; created with
`If-None-Match: *`.

**Constants (decided 2026-12-06 (maintainer accepted the default) G6; the design review agrees):** `ttl` 90 s,
`renew` 30 s, `skew_allowance` 10 s, `fence_grace` 30 s. They are daemon
settings (`lunixd.toml`) with per-volume override only through FZ2's one key.

**Rules to implement:**

- **Acquire.** Read `lease`. Absent: create with
  `epoch = max(chain_epoch, pins.max_epoch) + 1` (a lease object that was
  deleted or lost must not let the epoch go backwards). Present: open it
  **only through `open_lease_fresh(bytes, max(chain epoch, pins.max_epoch))`**
  (R4); a lease below that floor is `LeaseStale` (the bucket served an old
  sealed version: this is rollback evidence, the attach stops). If it is
  `released`, or its `deadline + skew_allowance` is in the past by the
  acquirer's wall clock, or the caller passed the audited `Steal` flag:
  CAS-swap with `epoch = max(prev.epoch, chain_epoch, pins.max_epoch) + 1`,
  `deadline = now + ttl`, `released = false`. A lost CAS (412, or 409 that
  outlasts its retries) re-reads and re-evaluates (bounded loop). A live,
  unexpired lease held by someone else is `LeaseHeld{owner, deadline}` unless
  the caller passed `Wait{max}` (poll every `min(ttl/10, 5 s)`).
- **Renew** every `renew` via `If-Match`, `deadline = now + ttl`. The owner
  records `valid_until` as the monotonic time at which the successful renewal
  was **sent**, plus `ttl`, minus `skew_allowance` (conservative: the send
  time, not the response time).
  `Lost` means another epoch took it: **Fenced at once**. `Missing` (the
  lease object is gone: tampering or an operator) is also Fenced and an
  alarm. An ambiguous outcome (timeout, 5xx, an applied-then-timeout) reads
  back and compares bytes (rule 11): our renewed body means success.
- **Self-fence** (§8.5): `FenceState` machine on `AuthorityState`: `Live` →
  (no successful renewal by `valid_until`) `Fencing{since}`: **writes park**,
  reads continue, renewal keeps trying → (`fence_grace` elapsed) `Fenced`:
  the device goes **read-only** until detach and a fresh attach; a renewal that
  succeeds during `Fencing` returns to `Live` (a successful CAS proves nobody
  took the lease). `Fenced` is terminal for this attach: there is no
  resurrection (the local state may already have diverged from a new owner's
  chain). A commit publication that gets 412 from M7 calls
  `Authority::note_commit_lost(observed_epoch)`: `Fenced` immediately
  (commits are the final fence).
- **Release** (graceful detach, after the final FULL is **published**): CAS
  `released = true` with the same epoch; a failure is logged and tolerated (the
  lease expires).
- **Steal**: only through an explicit `Steal` (CLI `--steal`), audit-logged
  (the daemon's audit log), swaps whatever lease is there, bumps the epoch.
  Safety of the chain does not depend on it (the old owner's commits 412); what
  it voids is the **delete fence** (M14): the old owner may still have
  deletes in flight. Documented in the CLI help.
- **Clock use.** Wall clock only for `deadline` in the object (others compare
  it with their own clock plus `skew_allowance`); every decision about the
  owner's **own** validity uses the injected monotonic clock. An owner's
  validity always ends before any other party's earliest takeover for any
  skew within the allowance (property test).
- **Epoch** is `< 2^24`; at the limit acquire fails `EpochExhausted`.

**Interfaces out:** `Authority` implements `AuthorityState` (non-blocking
reads for queue threads: an `AtomicU8` fence state, `epoch`), emits fence events
to the engine through the M0 seam, and exposes `delete_fence() ->
DeleteFence{epoch, valid_until}` for M14.

**Tests (all on a virtual clock and the fault store; 3 crypto modes):**
`acquire_fresh`, `acquire_wait_until_deadline_plus_allowance`,
`acquire_held_fails_fast`, `acquire_released`, `acquire_race_8_way_1000_rounds`
(exactly one winner, epochs strictly increasing, the loser gets `LeaseHeld`),
`stale_lease_replay_rejected` (a sealed lease of epoch e re-served after e+1
exists, and one below `pins.max_epoch`: both `LeaseStale`; the p1 deferred
"R4 lease case"), `lease_deleted_epoch_not_reused`, `lease_deleted_two_claimants_same_epoch`
(both compute the same epoch; the EPOCH slot decides; the loser has uploaded
nothing), `reclaim_needs_local_proof` (a matching host string without
`state/lease-own` waits for the deadline), `renew_ambiguous_applied_then_timeout`,
`renew_lost_fences_immediately`, `renew_missing_fences_with_alarm`,
`partition_exact_boundaries` (partition for ttl − skew − 1 s: stays `Live`;
+2 s: `Fencing`; + `fence_grace`: `Fenced`; heal during `Fencing`: `Live`;
heal after `Fenced`: stays `Fenced`), `steal_audited`, `release_failure_tolerated`,
`epoch_exhausted`, proptest `owner_validity_ends_before_any_takeover` (10 000
cases over skews in `[-allowance, +allowance]`, pauses and renewal delays),
`fence_state_is_lock_free_read` (the state read does not take a lock: it is an
atomic; a test on the type).

**Crash points:** `lease.acquire.before_cas`, `lease.acquire.after_cas`,
`lease.renew.after_cas`, `lease.release.after_cas`: a kill after an acquire
CAS leaves an unexpired lease held by this very host, which its restart must
be able to take back. **decided 2026-12-06 (maintainer accepted the default) (G6b):** the recommendation is
that the same host may re-acquire its own unexpired lease at once with
`epoch + 1` (a restart is not a competitor; the CLI flag is `attach
--reclaim`) **only with a local proof**: a record `state/lease-own {epoch, body digest}`
(the last entries; the BLAKE3 of the sealed lease bytes) written durably *before* each lease CAS
(FZ4, renewals included) whose digest matches the lease body read (an epoch alone is not proof: another
node of the same host name can hold the same epoch);
`owner.host` + `cluster` alone is not identity (StatefulSet pods move between
nodes). Without the proof it waits for the deadline. Every validity decision of
the owner compares the monotonic clock with an **atomic `valid_until`** (a
stalled process that wakes must not read a state another thread has yet to set).

**Gate:** all tests green; `acquire_race_8_way_1000_rounds` 1000 of 1000;
`partition_exact_boundaries` exact to the second on the virtual clock; the
property test 10 000 cases without a counterexample; the model trace for F4 and
F5 (partition and pause) replays on the real code (one trace each).
**Not to touch:** `lunix-sync` outside `lease/`.

---

## M7 — `publish`: the upload pipeline and the order of publication

**Owns:** `crates/lunix-sync/src/publish/**`, `crates/lunix-sync/tests/publish_*.rs`,
`tools/ownership.toml` (its block). **Depends on:** M3, M5, M6, M1.
**Model:** design-heavy. **Review:** **Fable design review before coding;
Fable and Opus diff review.** **Reads:** DESIGN §8.2 ("Upload order", "Index
runs a FULL names", "Local commit order"), §8.1, §13.3 step 4, §19 (S3
unreachable, async); ADR-9, ADR-10 (async), ADR-32 (the unsynced-bytes
pressure source); `docs/reference/gc.md` N9 (the `gc/<pass>` objects upload
verbatim); phase 1 reports `p1-m11.md` (C1-C10) and the `lunix-engine::coord`
module doc.

**What it is.** The **second stage of every FULL commit**: after C6 the local
commit is durable; `Publisher` (implements `CommitObserver`, `PinSource`,
`SpacePressure`) copies the commit and everything it names to the authority,
in an order that keeps the bucket's chain valid at every instant.

**The protocol (P1-P6; each has a crash point):**

1. **P1 Observe.** The coordinator calls `committed(info)` after C6 (the
   commit is durable locally; `info` names its `new_segments`, `map_packs`,
   `index_packs`, `cut_seq`, `commit_seq`, sizes, and the byte offset
   `bytes_admitted` at its cut). The publisher enqueues it in commit order and
   **at once** reports `PinKind::Unpublished` roots for it (rule G5: local GC
   must not delete anything an unpublished commit names, including the commit
   object itself).
2. **P2 Objects.** For each object the commit names that is not yet known
   present (the authority tip's own set is known; everything above it is
   checked): `put_create` on the bulk lane for segments (`segments/<seg>`),
   map packs (`map/<pack>`), index runs (`index/<run>`; multipart above 32
   MiB, non-conditional, M3). `412 exists` is accepted **only after a HEAD
   shows the same size** as the local sealed file (ids are never reused and an
   id carries its epoch, so an equal-id object of a different size is a bug
   or an attack: stop publication, alarm, never overwrite). Uploads are
   pipelined across commits (AIMD windows from M3, `upload_inflight_max`
   bytes) but each object upload reads its **local sealed file** and never
   reads back what it wrote (rule 7). A local file that vanished (evicted or
   deleted) before upload is a bug: the Unpublished pin and M12's rule make it
   impossible; the publisher treats it as fatal for the volume (read-only
   alarm), never as a skip.
3. **P3 Commit.** When **every** object of commit `n` is present in the bucket
   **and** commit `n-1` is published, `put_create` `commits/<n>` (the exact
   local bytes, sealed under their bucket-relative name so they upload
   verbatim, D9) on the **flush lane**. Strictly ascending: commit `n+1`'s
   PUT never starts before `n`'s succeeded; its **objects** may already be
   uploading.
   - created: published.
   - 412: read the occupant (rule 11). Byte-equal: published (a retried PUT
     landed). A **different** commit with `epoch >` ours or equal: we were
     fenced: `note_commit_lost(epoch)`, stop all publication, the local
     commits from `n` up are **unpublished for good** (the zombie's writes
     after its last published commit are lost, which is correct, §8.5).
     A different commit with a lower epoch at a slot above our EPOCH commit
     cannot happen (a zombie's slots are all ≤ our EPOCH slot): treat as
     `ChainDiverged`, stop and alarm.
   - transient errors: retry forever with backoff (async is a hard mount);
     the unsynced counter grows; the B_max throttle (M8) is the backstop.
4. **P4 Head.** Best-effort `head` update (FZ1), coalesced to at most one per
   second, errors ignored.
5. **P5 Account.** `authority_tip = n`, `published_cut_seq = cut_seq(n)`,
   `unsynced = bytes_admitted_now − bytes_admitted(cut(n))`, the commit's
   `Unpublished` pin is dropped **only here, after the PUT created the object
   or a read-back found it byte-equal**, **M12's synced watermark advances**
   and (FZ6, decided 2026-12-06, Q4) the **rollback floor is raised** here,
   after the bucket holds the commit, **not at C7**: with a backend the floor
   is the highest commit this host has verified **on the authority** (M8 item 4). Persist the hint
   `state/sync {epoch, authority_tip, tip_hash}` (a local-only file, FZ4;
   `fdatasync`, rename, dir fsync) so a restart does not have to HEAD
   everything.
6. **P6 Evidence.** `gc/<pass:016x>` objects the local collector wrote are
   uploaded **verbatim** (N9; create-only; the pass number rule is G12/FZ5),
   bulk lane, after the pass's own deletes, errors tolerated (a lost evidence
   object loses evidence only), at most 16 per second.

**Restart.** `state/sync` is a hint and is never the source of the pin set: at
open **every local commit above the floor in `state/pins` is `Unpublished`**
until the publisher confirms it, and that set exists before the first GC pass
and the first index-merge retire. A restart with a backlog goes through the
**attach reconcile** (section below): the backlog is published under the new
lease **before** the attach's EPOCH commit, never after it. The publisher then
runs `find_tip` (M5) and treats the discovered tip as truth: every local commit above it is re-enqueued and each named object
is checked by HEAD (size) before being uploaded again. It never assumes
anything from a persisted hint that the bucket does not confirm.

**Accounting and throttling (the `SpacePressure` source, G2).** `unsynced` =
journal bytes admitted after the authority tip's cut. Below `0.75 × B_max`
nothing; between `0.75 × B_max` and `B_max` the gate paces admission at the
drain rate of the last four publications (ADR-32's paced band); at `B_max`
writes **stall** (no ENOSPC, no timeout: DESIGN says "writes stall at B_max"; a
bucket outage therefore stalls the volume; the status says why). `T`/`B` keep
cutting local FULLs as in phase 1; publication carries **every** local FULL
in order, none is skipped (G1: the chain is contiguous and `parent_hash`
links them, so a folded FULL would be a different object).
**RPO age** = now − `created_at` of the newest published commit's cut (status
and alert).

**Tests (fault store, virtual clock; both chunk sizes and 3 modes where a
commit is built; the in-process engine is replaced by a `FeedEngine` that
produces real sealed commits and files with `lunix-testkit`):**
- `order_no_commit_before_its_objects`: 200 seeds with random faults
  (`Status`, `Timeout`, `AppliedThen`, `Latency`, `Partition`); the **op log**
  must show, for every commit PUT that applied, all named objects applied
  earlier; and every commit PUT applied in ascending slot order.
- `commit_412_equal_bytes_is_success`, `commit_412_higher_epoch_fences`,
  `commit_412_lower_epoch_is_diverged`, `object_exists_wrong_size_stops` ("same size" is accepted in phase 2: the
  EPOCH slot rules out a second honest writer of an id), `restart_with_backlog_publishes_then_epoch`
  (at every `sync.*` crash point), `pin_dropped_only_after_confirm`.
- `restart_resumes_from_bucket_truth` (kill at every crash point below,
  restart with the same local dir and the **same bucket image**: publication
  converges to bucket chain == local chain; no commit appears twice).
- `lagging_publication_pins_everything` (local GC with `PinSource` from the
  publisher cannot delete a segment, pack, run or commit of an unpublished
  commit, including after local `retain_last` would allow it: use 6 local
  FULLs unpublished with `retain_last = 2`).
- `s3_down_unsynced_grows_then_throttles_at_bmax`: partition the bucket,
  drive writes: admitted bytes after the last publication never exceed
  `B_max` + one cut's bytes + 1 MiB; on heal, publication drains in order and
  writes resume within 1 s of the first success.
- `bmax_paced_band_rate`: between 0.75 and 1.0 × B_max the admitted rate stays
  within ±20 % of the measured drain rate.
- `evidence_uploaded_verbatim` (bytes equal, create-only, 412 tolerated),
  `evidence_lost_is_tolerated`.
- `head_best_effort` (a failing head PUT never blocks publication).
- `throughput_vs_goodput` (fault store with a rate cap: the publisher sustains
  ≥ 80 % of the store's cap with 16 MiB segments).
- `fence_stops_everything` (after `note_commit_lost`, no further PUT of any
  kind is issued: asserted from the op log).

**Crash points:** `sync.enqueue.after_pin`, `sync.upload.after_segment`,
`sync.upload.after_pack`, `sync.upload.after_run`, `sync.commit.before_put`,
`sync.commit.after_put`, `sync.head.after_put`, `sync.account.after_hint`,
`sync.evidence.after_put`.

**Gate:** every test above green; `order_no_commit_before_its_objects` clean
over **200 seeds × 2 chunk sizes × 3 modes**; `restart_resumes_from_bucket_truth`
converges at **every** crash point with hits {first, middle, last} (the
crash-point list is generated, not typed); `s3_down_...` bounds exact as
stated; the model trace for "publish with the old owner fenced mid-way"
replays. **Not to touch:** `lunix-sync` outside `publish/`; the engine (M8
wires the observer).

---

## M8 — `asyncmode`: the engine runs async

**Owns:** `crates/lunix-engine/src/{coord.rs,engine.rs,recover.rs,queue.rs,
config.rs,stats.rs,points.rs,refs.rs}` (only the changes this milestone
lists), `crates/lunix-engine/tests/async_*.rs`,
`crates/lunix-space/src/{gate.rs,policy.rs}` (the pressure source),
`crates/lunix-index/src/{manifest,merge}.rs` (the retire call only),
`crates/lunix-testkit/src/**` (fakes for the new traits),
`crates/lunix-engine/README.md`, `tools/ownership.toml` (its block).
**Depends on:** M5, M6, M7, M0's seams. **Model:** design-heavy. **Review:**
**Fable design review before coding; Fable and Opus diff review** (commit
ordering, the floor, the fence). **Reads:** DESIGN §3.1, §4, §8.1-8.5, §13.3,
§19; ADR-9, 10, 31, 32; the engine module docs (`coord.rs`, `recover.rs`);
p1 reports `p1-m11.md`, `p1-m12a.md` ("Checks the brief asked for": the floor
and `chain_floor` with non-FULL commits are phase 2), `01-p1-m12a-review.md`;
`lunix-space` gate docs.

**Work items (each its own commit):**

1. **`epoch` in every commit and id.** The coordinator reads the epoch from
   `AuthorityState` (0 for a local-only volume, ≥ 1 once a lease exists) and
   writes it into FULL commits; the `IdAllocator` base becomes
   `max(phase 1 rule, (epoch << 40) | 1)`, so a new attach never reissues an
   id of an earlier epoch (a test replays a crash at every point and asserts
   the ids of the new epoch are all above every old id).
2. **Observer.** Call `CommitObserver::committed` right after C6 and before C7
   (new crash point `engine.c6.after_observe`). It never blocks the
   coordinator (it enqueues).
3. **`chain_floor` over non-FULL commits.** The phase 1 formula `max(parent.chain_floor,
   seq − (retain_last − 1))` assumes every commit is a FULL. Replace it by
   "the `commit_seq` of the **older of the last `retain_last` FULL commits**"
   (the rule the spec states) with EPOCH and CONFIG commits interleaved; the
   reader-side check in `lunix-fsck` (M15) mirrors it ("a `chain_floor` below
   the expected value is an error", p1 M14 review item 7).
4. **The floor** (**decided 2026-12-06 (maintainer, Q4 / FZ6); required by the attach
   reconcile**). Today C7 raises the rollback floor
   after every durable FULL. **With a backend the floor is the highest commit
   this host has verified on the authority**: the verified pre-EPOCH tip after
   R4; its own EPOCH once confirmed in the bucket **and** local; each own
   commit at M7 P5. Floor and `max_epoch` are raised together whenever a chain
   verifies and R4 passes, also when the lease step then fails. **Without a
   backend** the phase 1 behaviour (C7) is unchanged. There is **no
   `AtCommit` mode for a volume with a backend** (a switch would keep a mode
   that cannot restart after a publication lag: floor `n+k` above bucket tip
   `n` is `Rollback`). **At open, every local commit above the floor is an
   `Unpublished` root** until confirmed (the pin set comes from `state/pins`,
   not from the `state/sync` hint, and exists before the first GC pass and
   the first index merge retire).
5. **Fencing.** The write path compares the monotonic clock with the atomic
   `valid_until` (not a state another thread sets after it wakes) and reads
   `AuthorityState::fence()` (an atomic): in
   `Fencing` a write parks like `Full` does (no `write_seq` consumed); in
   `Fenced` writes fail with the read-only errno (`EROFS`) and cuts stop
   (nothing is published, the journal keeps what it has); reads, FLUSH of
   already-journalled data, and `detach` keep working. A FLUSH in `Fenced` state
   completes with the **local** journal sync as in async (FLUSH is local); the
   status says `fenced`.
6. **Control commits.** `ControlCommits::hold()` takes the coordinator mutex
   (no cut starts while the hold lives; writes still enter the journal), and
   `seal(&hold, kind)` builds and seals an EPOCH or CONFIG commit at
   the **slot the caller names** (the reconciled tip + 1 of the "Attach
   reconcile" section, never a bare `local_tip + 1`) with the lease epoch the
   caller passes in `kind`, without any local effect; `install` writes exactly
   those bytes durably to `state/commits/` **only after** the caller has put
   them on the bucket (order: bucket first for EPOCH, it is the arbiter; see
   M9), and only bytes this instance sealed; `adopt` writes a verified EPOCH
   or CONFIG of a **strictly lower** epoch that an earlier tenure put on the
   bucket (restart resume, reconcile (c), the occupant after a 412). A restart
   always has a higher epoch (every M6 acquire raises it), so it adopts and
   never installs. The rules and the call per path are in the trait docs. None
   changes the map or the journal. An engine opened with a pending intent
   starts held. The engine's tip and `chain_floor` bookkeeping treat the
   commit as part of the chain.
7. **`B_max` and `T`/`B`.** `T` (`commit.interval_ms`) and `B`
   (`commit.dirty_bytes`) keep cutting local FULLs exactly as in phase 1.
   `B_max` is the unsynced cap of M7; the engine registers the `SpacePressure`
   source in the gate and exposes `unsynced_bytes`, `rpo_age_ms`,
   `published_cut_seq`, `authority_tip` in the status snapshot.
8. **Mode switch** `local ↔ async` live: `local → async` only through backend
   add (M9); `async → local` while a backend exists is `Unsupported` in phase
   2 (it is "remove the last backend", phase 5). `sync` and `write-through` are
   `Unsupported` (phase 3).
9. **Detach with release.** Final cut, FULL, **publish with a bound**
   (`detach_publish_timeout`, default 120 s, `lunixd.toml`), then release the
   lease. If the bound passes (S3 down), detach completes locally without
   releasing; the lease expires; the status and CLI say so. `detach --no-wait`
   skips the bound.
10. **GC pins.** `lunix-gc` already reads every `PinSource`; the new
    `Unpublished` kind counts as a root for **objects and commit files**
    (`gc.md` retained set), tested in M7 and again here with the real GC.
    **Index runs are retired by `lunix-index` (LSM merge), not by GC**: a run
    named by an unpublished FULL's `index_packs[]` must survive a local merge
    until that commit is published (G22). The retire step therefore consults the
    same pin source (`crates/lunix-index/src/{manifest,merge}.rs`, the retire
    call only; named in the report); the phase 1 index tests stay green.
12. **The newest CONFIG survives locally** (Fable MUST 7, FZ7).
    `volume.json` never holds the backend set, so a restarting daemon learns the
    bucket from the local CONFIG commit. `CommitStore::delete(seq, chain_floor)`
    (`crates/lunix-store/src/commits.rs`, the delete guard only) and the local
    collector keep **the newest CONFIG at or below the tip**, the same rule as
    the bucket's. The fsck check of item 3 and the engine's `chain_floor` land
    in **one** commit.
11. **Open with a lease.** `Engine::open` is unchanged for a local volume. For
    a volume with a backend the caller (M9/M16) has already done: verify chain
    and R4 (M5), acquire the lease (M6), EPOCH commit (M5), floor raise; the
    engine then opens at the verified tip as in §4.4 with the epoch known.

**Tests (stack tests with the fault store; `lunix-engine/tests/async_*.rs` and
the testkit fakes):** `async_roundtrip` (3 modes × 2 chunk sizes: writes,
flushes, cuts, publication, detach with release, **import-free reopen**),
`chain_floor_with_epoch_and_config_commits`, `floor_at_publication_with_backend`,
`floor_at_commit_unchanged_without_backend`,
`restart_after_publication_lag_is_not_rollback` (floor `n+k`-style lag cannot
occur: the floor never exceeds the published tip),
`fenced_host_reattach_after_steal_is_not_rollback` (floor stays at the last
published tip; the adoption itself is M13's `fenced_host_reattach_sets_aside_and_adopts`),
`local_config_survives_churn_then_restart_finds_backend` (item 12), `fence_parks_then_readonly` (virtual clock, exact times),
`fenced_flush_is_local`, `bmax_throttle_end_to_end`,
`ids_carry_epoch_after_every_crash_point`, `control_commit_under_load` (an
EPOCH commit appended while 4 queues write: no write is lost, no I/O error,
the map and journal are untouched), `detach_release_published_then_released`
(order asserted from the op log: final FULL commit PUT, then lease release),
`detach_timeout_leaves_lease`, `unpublished_pin_with_real_gc`, proptest
`stack_model_async` (extends the phase 1 `stack_model` oracle: after any
sequence of {write, discard, flush, cut, publish step, partition on/off,
crash and restart}, **the bucket's published chain imports to the oracle's
state at some cut at or after the last published cut and never beyond the
last cut**; 300 cases × 2 chunk sizes × 3 modes).

**Gate:** all phase 1 engine, GC and stack suites still green (the milestone
changes the engine; nothing in phase 1 may regress: the **phase 1 gate
commands are re-run and recorded**); the tests above green; `stack_model_async`
900 cases without a counterexample; RPO test: with the bucket reachable and
`T` = 5 s, the published `cut_seq` after 5 s + 3 PUT RTT (virtual) covers
every write made before the 5 s mark (asserted 100 times); no queue thread
blocks (the existing `queue_thread` hook check runs over the new paths).
**Not to touch:** `lunix-format`; `lunix-iface` except through the lead; the
other engine files.

---

## Attach reconcile (shared by M5, M7, M8, M13, M16; Fable MUST 1 and 2)

After a restart, a return after another owner, or an import, the host's local
state and the bucket's chain can disagree. The attach flow runs this step
**between R4 and the EPOCH write**, under the new lease. Let `k` = the highest
`commit_seq` at which the local commit's hash equals the bucket's (R4
guarantees `k ≥ floor`), `S` = the bucket commits above `k`.

- **(a)** local tip = bucket tip: continue.
- **(b)** `S` empty, local tip > `k` (local ahead: an unpublished backlog):
  publish `k+1 .. local tip` (objects first, M7 P2/P3 unchanged, commits keep
  their epoch), **then** write the EPOCH at `local tip + 1`, bucket first. A
  412 with foreign bytes during this turns into (d). The device does not start
  before this ends; attach time grows with the backlog, bounded by `B_max`
  (decided 2026-12-06 (maintainer), Q19).
- **(c)** `S` holds only EPOCH/CONFIG commits and local has nothing above `k`:
  write them to `state/commits/`, keep the journal (covers a crash at
  `epoch.after_put`).
- **(d)** divergent (local commits or journal records above `k` while `S` is
  non-empty): **set aside** the local commits above `k` (a durable aside
  location, never deleted silently, FZ4), discard the journal and checkpoint,
  audit-log the byte count and show it in `status`; then (e). **Decided 2026-12-06
  (maintainer), Q18:** automatic, with the audit line (§8.5 already
  calls those writes lost); the alternative is refusing until an operator flag.
- **(e)** stale (local tip = `k`, `S` has a FULL, journal empty): refetch the
  window commits; **replace the index** from the tip's `index_packs[]`
  (`IndexMode::Lazy`, as import); drop slab, sidecars and inventory; keep a
  local segment file only if the adopted window names it and its footer opens
  (R3), delete the rest **before dedup is enabled**. A `--keep-store` volume
  would need hydration (phase 5): attach refuses with a typed error or the
  volume is downgraded to `cache`, and the status says so.

Reconcile cases (a)-(c) never rebuild the index (the persisted condemned flags
of a same-host restart must survive). Implemented in `crates/lunix-sync/src/reconcile/**`
(owned by M13; M5 and M8 take its output, the slot). Tests:
`restart_with_backlog_publishes_then_epoch`, `return_after_foreign_tenure_dedup_never_targets_deleted`
(host A owns, B owns and GC deletes X, A returns with X on disk and in its
index: the new FULL never names X), `fenced_host_reattach_sets_aside_and_adopts`,
`reconcile_keep_store_refused_or_downgraded`.

---

## M9 — `backendadd`: attach S3 to a local-only volume

**Owns:** `crates/lunix-sync/src/backendadd/**`,
`crates/lunix-sync/tests/backendadd_*.rs`, `tools/ownership.toml` (its block).
**Depends on:** M4, M5, M6, M7, M8. **Model:** design-heavy. **Review:**
**Fable design review before coding; Fable and Opus diff review.**
**Reads:** DESIGN §13.3, §8.2, §9, §11 ("GC roots"), §15 (plain warning);
ADR-24 (CONFIG), ADR-26 (the copy invariant: adding a backend never disrupts
the device); on-disk-formats §10.5 (CONFIG), §11 (`volume` bytes), §12
(keyring); `lunix-gc::mark::liveness` (the live set of the retained roots:
`Liveness::{live_in, segment_size, pack_size, run, commit_size}`);
`lunix-cli/src/warn.rs` (`PLAIN_BACKEND_WARNING`, `check_plain_backend`, the
deferred `--yes`).

**The sequence (§13.3, with the ordering made explicit; every step has a
crash point and is idempotent on resume).** The volume stays **attached and
serving I/O** throughout (decided 2026-12-06 (maintainer accepted the default) G17: attached-only in phase
2; a detached volume is attached first). State is kept in the operation
journal `state/backend-add` (FZ4; local-only, `fdatasync`+rename), so a crash
or a restart resumes the same operation.

0. **Preconditions.** The volume is `local` mode with no backend; the URL
   parses; `doctor` (M4) says authority-capable (a warning verdict needs
   `--accept-warnings`); a `plain` volume prints `PLAIN_BACKEND_WARNING` and
   requires `--yes` (the library takes `ack_plain: true`; without it, refuse);
   an `integrity` volume whose only slot is the local key file prints a notice
   that `volume import` on another host needs `integrity.key` or a passphrase
   slot (G14). Crash point `backendadd.begin`.
1. **`volume`.** `put_create` the **exact bytes of the local `volume` file**
   at `volume`. If an object exists: byte-equal is a resume; anything else
   refuses (`BucketNotEmpty`: another volume or a corrupt copy). The bucket
   prefix must hold nothing else (a LIST of the volume prefix: only a `volume`
   and, on resume, objects this operation wrote). Crash point
   `backendadd.after_volume`.
2. **Keyring** (not in `plain` mode): `put_create` the family keyring
   (`families/<family>/keyring`, CAS later); existing and equal is a resume,
   existing and different refuses. Crash point `backendadd.after_keyring`.
3. **Lease.** `Authority::acquire` (M6) on the empty bucket: epoch 1 (or the
   next epoch of an abandoned earlier attempt). From here the lease is
   renewed by the daemon for the rest of the operation. Crash point
   `backendadd.after_lease`.
4. **Bulk copy (concurrent with live I/O).** Take the live set of the retained
   roots (`lunix_gc::mark::liveness` over the retained commits plus pins;
   **superset by construction**: add every object named by any local
   commit in `[chain_floor_oldest .. tip]`), install an **`Unpublished` hold
   on every retained commit** (GC cannot delete an object of the set while it
   is being copied), and upload every segment, map pack and index run of the
   set, then keep up with commits made meanwhile (a second round for the
   objects of commits created during the copy, repeated until a round
   uploads less than `barrier_bytes` = 64 MiB or 8 rounds passed). No commit
   object is uploaded yet. Objects uploaded are never verified by reading back
   (rule 7). Throughput is shaped by the bulk lane (`upload_share`) so the
   guest's own I/O is not starved (the copy yields to the journal like GC
   does). Crash point `backendadd.copy.after_object` (per object; M17 hits
   first, middle, last).
5. **Barrier (short).** `ControlCommits` pauses the coordinator between cuts
   (writes continue into the journal; **no write fails**, a full journal parks
   writers exactly as it does under any cut backlog), the **last delta of
   objects** is uploaded, then in this order:
   a. the retained local commits `[chain_floor_oldest .. n]` are uploaded
      ascending with `put_create` on the flush lane (they carry `epoch = 0`;
      the chain rule is "epoch never decreases", and the EPOCH commit that
      follows has epoch 1). Existing and byte-equal is a resume.
   b. the **EPOCH commit** (epoch 1) at `n + 1` through `claim_epoch` (M5): the
      bucket write first (it is the arbiter), then the same bytes to
      `state/commits/`, then the floor raise (FZ6).
   c. the **first CONFIG commit** at `n + 2` (also written to `state/commits/`
      after the bucket, and kept there by M8 item 12) naming this backend as the
      authority: `{config_version: 1, authority: <id>, backends: [{id, url,
      role: authority, state: InSync, since_seq: n + 2}], policy: none}`
      (decided 2026-12-06 (maintainer accepted the default) G18: `InSync` directly; the authority is by
      definition in sync with its own chain; `Joining`/`CatchingUp` are for
      mirrors). Bucket first, then local.
   d. `head` update; the publisher (M7) is armed from `n + 2`; the coordinator
      resumes; mode becomes `async`; the `Unpublished` holds are dropped.
   The barrier is bounded by: the last object delta (≤ 64 MiB) and the commit
   PUTs: for a commit window of `k = n - floor + 1` commits,
   `ceil(k / flush_conns) + 2` PUT round trips (the window in parallel batches of
   at most `flush_conns`, then the EPOCH, then the CONFIG; 3 when
   `k <= flush_conns`). The flip's lease renewal (one PUT) and the publisher's
   base read (one GET) are two further sequential requests of the chain, each a
   round trip of its own. Crash points
   `backendadd.barrier.paused`, `backendadd.after_commits`,
   `backendadd.after_epoch`, `backendadd.after_config`, `backendadd.after_mode`.
6. **Enable eviction** (§13.3 step 7): once the backend is `InSync` the
   volume's tier becomes `cache` and M12's evictor starts, unless the
   operator passed `--keep-store` (role `store`: a full local replica, nothing
   evicted). `cache → store` hydration is phase 5, so the choice is one-way in
   phase 2 (**decided 2026-12-06 (maintainer accepted the default), Q9**; the recommendation is the spec's
   default, eviction on).

**Intent records and the coordinator (Fable MUST 6).** A durable intent in
`state/backend-add` naming the **slot** is written before step 5a and before
each of the EPOCH and CONFIG PUTs. An open that finds an intent **holds the
coordinator** (writes go to the journal, no cut) until the slot is read from the
bucket and adopted or found empty, so a crash at `backendadd.after_epoch`
cannot let the reopened local-only volume cut a FULL at `n+1` with epoch 0.
**R4 runs against the local chain only until CONFIG is durable** (during an
incomplete sync the bucket tip is below the local floor and would say
`Rollback`). The copy holds are re-installed from the journal before GC and
index merge start. The holds pin every retained commit for the whole copy, so
the milestone reports the **peak held bytes** and refuses to start under a
free-space margin (the ladder must not be driven by the hold). Test
`add_crash_after_epoch_put_no_local_commit_at_that_slot`.

**Resume table (what a restart at each crash point does):** after
`backendadd.begin` and `after_volume`: re-run steps 1-: idempotent (equal
bytes accepted). After `after_lease`: the lease is the host's own and
unexpired: the same host re-acquires (G6b). During the copy: uploaded objects
are found by HEAD (size equal), the rest uploaded. At the barrier: if some
commits `[..n]` are in the bucket and no EPOCH commit: continue; if the EPOCH
commit exists: the resumed lease has a higher epoch (every acquire raises it, G6b), so
`adopt` the bucket's EPOCH at `n+1`, `claim_epoch` this tenure's own EPOCH at
`n+2`, then CONFIG at `n+3` (the slot of the CONFIG is re-derived, not read back
from the intent); if CONFIG exists: finish the mode switch. **A crash at no point leaves a bucket another host would treat as
a valid volume until CONFIG is durable**: decided **on the chain alone**: no
CONFIG at or below the tip means the initial sync is unfinished, and `volume
import` refuses with `NoConfig`. The lease is **not** compared (a lease with no
EPOCH of its epoch is also true after any crash at `lease.acquire.after_cas`
and during every takeover; `import` takes no lease, so a lease-based refusal
would never clear).

**Tests (fault store, plus the in-process driver; 3 modes × 2 chunk sizes):**
`add_idle_volume_roundtrip` (add to a volume with 6 commits, then
`find_tip`+verify from the bucket equals the local chain, and every object of
the retained roots is in the bucket), `add_under_writes` (the driver writes
random 4 KiB-1 MiB I/O for the whole operation; **zero I/O errors**; every
write acknowledged before the barrier ends is in the imported state or later),
`add_resume_at_every_crash_point` (generated list × hits {1, middle, last}),
`add_refuses_foreign_volume_object`, `add_refuses_nonempty_prefix`,
`add_plain_requires_ack`, `add_doctor_fail_refuses`,
`add_with_churn_gc_holds_objects` (GC runs during the copy and compaction
moves segments: the copy still ends with every object of the retained roots
present; the holds are dropped afterwards and GC proceeds),
`add_barrier_bounded` (the barrier's virtual duration ≤ `ceil(k / flush_conns) + 2`
PUT RTT for a commit window of `k` commits (3 when `k <= flush_conns`) + the lease
renewal and the base read + the last delta's transfer time + 1 s),
`add_keyring_conflict_refuses`,
`add_zero_commit_chain` (a volume with only genesis).

**Gate (fixed in advance):** all tests green; `add_resume_at_every_crash_point`
converges at **every** point (the list is generated from the registered names);
`add_under_writes`: zero errors in 50 runs; on MinIO (named integration test,
not skippable in M17) a 4 GiB volume with 2 GiB of data copies and the barrier
lasts ≤ 5 s with 1 GiB written during the copy; the bucket afterwards passes
`fsck --bucket` (M15) and imports (M13) once those merge (until then: the
`find_tip` + `verify` + object-presence check). **Not to touch:** the engine
(M8's API only); `lunix-cli` (M16 wires the command).

---

## M10 — `miss`: tiered reads, the slab, coalescing, hedging

**Owns:** `crates/lunix-cache/src/{slab,tier,inventory}/**`, `crates/lunix-cache/tests/miss_*.rs`,
`crates/lunix-cache/Cargo.toml`, `tools/ownership.toml` (its block).
**Depends on:** M3 (M1 for tests). **Model:** design-heavy. **Review:** Opus;
an independent read of the R1/R2/R3 paths (this milestone is where bytes from
a hostile bucket enter the engine). **Reads:** DESIGN §10.1-10.2, §6 (R1,
R3), §7 (R2), §15 ("Reading from a hostile bucket"); ADR-6, ADR-8, ADR-11;
`lunix-engine/src/read.rs` (`ExtentReader::open_at` is the **only** caller of
`SegmentStore::read_extent`), `lunix-iface/src/store.rs` (`SegmentStore`,
`PackRead`), `lunix-space` (`SpaceKind::Cache`); the Constellation `DiskCache`
state machine (design only, ADR-14: clean/pinned/dirty; temp + `fdatasync` +
rename; rescan at start; not its file-per-chunk layout).

**What it builds.** `TieredSegments: SegmentStore` and `TieredPacks:
PackRead`: the existing traits, so the engine does not change. A read of a
hint tries **(1)** the local sealed file, **(2)** the slab, **(3)** the
bucket, in that order.

**Rules:**

- **Remote read** = ranged GET of exactly `OVH + clen` bytes at `off` of
  `segments/<seg>` (never the response's own length; cross-cutting rule 2),
  class `Demand`, hedged (M3). The bytes then pass the **same checks as a
  local extent** (R1 `OpenExpect` with the entry's `id_prefix` and the chunk
  size; the tag; and, because it came from a backend, **the chunk id is
  recomputed** from the plaintext, DESIGN §6 and ADR-11). Failing any check is
  an `Auth`/`Corrupt` error and an `extent_auth_failures` event, **never
  data**, and nothing is inserted into the slab.
- **Coalescing (single flight).** Concurrent misses on the same
  `(seg, off, clen)` share one request; waiters are woken together.
- **Adjacent misses merge** into one ranged GET when the gap between their
  ranges is **under 1 MiB**, up to `merge_max` = 8 MiB per request (longer runs
  split); a **whole-segment GET** only when the ranges wanted from one
  segment total at least half of its size (size known from the inventory or the
  first `Content-Range`).
- **Slab.** Append-only slab files (64 MiB each, `cache/slab-<n>`), entries
  `{magic, kind (data|node), seg, off, clen, crc, bytes}`; the in-memory index
  maps `Hint → (file, off)` and is checkpointed (`cache/slab.idx`, crc'd) so a
  restart does not scan the slab; a missing or bad checkpoint falls back to a
  bounded scan. **Keyed by the hint, not by the id prefix** (decided 2026-12-06,
  G25: DESIGN §10.1 says 16-byte `id_prefix`; the iface passes the
  hint to the store and an extent never moves, so hint keying is exact and R1
  still compares the header id with the expectation; the cost is that two
  copies of one chunk in two segments are two entries). A slab read re-verifies
  tag and R1 like any local read (the slab is untrusted disk). Charged to
  `SpaceKind::Cache`. Insertion is a clean-data operation: nothing the cut or
  the journal needs is ever only in the slab.
- **Reclaim of slab space** is M12's policy; this milestone gives the slab
  `remove(hint)`, per-file live counters, and whole-file rewrite when a file is
  below 25 % live.
- **Footers and the inventory.** `SegmentStore::footer(seg)` for a segment not
  on local disk fetches the tail (`trailer` 64 B, then the footer) with ranged
  GETs and authenticates it through `MetaCodec::open` (R3); the `seg_hash`
  check applies only when the whole region is read (compaction, fsck).
  `SegmentStore::list()` returns **local sealed segments plus the inventory**
  (`cache/inventory`: id, size, state `local|evicted|remote`; a local-only
  hint rebuilt by a one-time paged LIST of `segments/` after an import or when
  missing). Evicted segments leave a footer **sidecar** (`cache/foot/<seg>`, the sealed
  footer bytes; a `cache/` path, because the id scan in `lunix-store` logs
  unknown names in `segments/`) so GC's footer pass needs no GET in the steady
  state (G11). **A missing sidecar** (after an import, a cold cache or a deleted
  `cache/`) is **fetched by ranged GET, opened with `MetaCodec::open` (R3) and
  persisted**; a footer that cannot be had **stops the GC mark** (never "segment
  absent"); a current copy named by a bucket-fetched index run counts for the
  delete-time invariant **only after the authenticated footer of that segment
  shows the id** (index runs are checksummed, not authenticated). Footer GETs
  per pass are reported. Sidecars and the inventory are FZ4 local-only files.
- **Map nodes.** `TieredPacks::get_node` does the same for `map/<pack>`: the
  node's `Hint` (pack, off, clen) ranged GET, **R2** (the hash against the
  parent's `child_hash`, codec 0) is enforced by the map as in phase 1, and the
  verified node bytes go to the slab (`kind = node`) and the map's RAM cache.
- **Errors and time.** A transient error retries within `read_timeout_ms`
  (volume.json, default 10 s; decided 2026-12-06 (maintainer accepted the default) G16/Q14); after it the read
  fails with `Io` (the guest sees EIO; the device stays up; a counter
  `remote_read_timeouts` and the status say why). A `NotFound` on an object a
  verified commit names is **not** retried: it is `Corrupt` (an object the
  chain names is missing from the bucket: tampering or a GC bug) with the
  object named in the event.
- **Queue threads.** A miss never runs on a queue thread: the tag parks and the
  read-helper pool (blocking façade, M3) resumes it through the wake fd, as a
  local store read does today.
- **Dedup and RMW.** A dedup hit whose extent is not local or in the slab is
  **a miss** ("an unconfirmed hit is a miss", ADR-9, G26), so destage never
  blocks on the bucket to confirm. A partial-chunk write whose base chunk is
  remote is a cold RMW through this path (counted: `cold_rmw`).

**Tests (fault store; 3 modes × 2 chunk sizes where an extent is involved):**
`miss_roundtrip`, `single_flight_64_racers_one_get` (200 rounds),
`merge_gap_boundary` (900 KiB apart: one GET; 1.2 MiB: two), `merge_max_splits`,
`whole_segment_over_half`, `hedge_on_demand_only`, `r1_swapped_extent_refused`,
`r1_relocated_extent_refused`, `r1_replayed_older_extent_refused`,
`corrupt_flip_refused_never_served` (10 000 random single-byte flips through
the `Corrupt` fault over extents, node and footer reads: **0 bad bytes served**),
`id_recompute_mismatch_refused`, `response_longer_than_range_is_capped`,
`notfound_on_named_object_is_corrupt`, `read_timeout_gives_eio`,
`slab_crash_points` (kill at `slab.after_append`, `slab.after_checkpoint`; a
torn entry is dropped, never served), `slab_warm_restart`,
`slab_rewrite_when_sparse`, `footer_remote_authenticated`, `missing_sidecar_fetched_authenticated_persisted`,
`unobtainable_footer_stops_the_mark`, `index_run_hit_needs_authenticated_footer`,
`footer_sidecar_roundtrip`, `inventory_rebuild_from_list`,
`dedup_hit_on_remote_is_a_miss`, `queue_thread_never_blocks` (the engine's
queue-thread hook over a fake slow remote), `node_read_r2`.

**Gate:** `single_flight_64_racers_one_get` exactly one request in 200 of 200
rounds; the merge boundaries exact; `corrupt_flip_refused_never_served` 0 of
10 000 served; a cold 4 KiB read on a store with 25 ms fixed latency completes
in ≤ 25 ms + 5 ms (virtual clock); warm restart of a 16 GiB slab ≤ 5 s on the
host (checkpoint path); all phase 1 reads unchanged (the phase 1 stack read
tests re-run with a `TieredSegments` that has no backend). **Not to touch:** the
engine; `lunix-store`.

---

## M11 — `readahead`

**Owns:** `crates/lunix-cache/src/readahead/**`, `crates/lunix-cache/tests/readahead_*.rs`,
`tools/ownership.toml` (its block). **Depends on:** M10. **Model:** routine.
**Review:** lead skim. **Reads:** DESIGN §10.3, §10.4 (only to leave the hook
for the heat map, phase 4), research note §4.3.

**Rules:** a per-volume stream detector tracking up to 8 concurrent streams
(an access at chunk `c` extends a stream whose last chunk is within 2 chunks
below `c`); a stream is **sequential after 3 consecutive hits**; the window
starts at **2 chunks and doubles on every hit on prefetched data up to 32**;
prefetch is issued as **coalesced ranged GETs** through M10 with class
`Prefetch` (never hedged, lower AIMD priority than demand: the GET window
reserves slots for `Demand`); prefetch-tagged slab entries are admitted to
S3-FIFO's **small queue only** (M12); a seek (an access outside every stream's
window) cancels that stream's unissued prefetch; bounded: at most
`prefetch_inflight_max` = 64 MiB in flight per volume and 8 requests; wasted
prefetch is counted (`prefetch_issued`, `prefetch_used`, `prefetch_wasted`).

**Tests:** `sequential_detected_after_3`, `random_never_triggers`,
`eight_interleaved_streams`, `window_doubles_to_32_and_caps`,
`prefetch_not_hedged_and_small_queue_only`, `seek_cancels_unissued`,
`inflight_bound_respected`, `waste_bounded` (a mix of 90 % random and 10 %
sequential reads: wasted bytes ≤ 10 % of demand bytes),
`cold_sequential_beats_none` (fault store, 25 ms latency, 64 KiB chunks:
sequential read with readahead is **≥ 8 ×** the throughput of the same read
without it, and the AIMD GET window rises above 4).
**Gate:** the tests above; no queue-thread blocking (hook). The cold
sequential **throughput target** (≥ 1 GB/s from the host's own region) is
measured in M18, not here. **Not to touch:** `lunix-cache` outside
`readahead/`.

---

## M12 — `evict`: S3-FIFO and segment eviction

**Owns:** `crates/lunix-cache/src/evict/**`, `crates/lunix-cache/tests/evict_*.rs`,
`crates/lunix-space/src/policy.rs` (the two registered callbacks only),
`bench/phase2/evict/**`, `tools/ownership.toml` (its block).
**Depends on:** M7 (the synced watermark), M10. **Model:** design-heavy.
**Review:** Opus; the trace study is reviewed by the lead. **Reads:** DESIGN
§10.5, §4.3 (the ladder: evict clean, evict cold synced, compact, throttle),
§13.2, §13.3 step 7; ADR-14 (and its gate outcome: S3-FIFO is the working
default and phase 2 revisits it with segment-granular eviction and Lunix's
own traces); `bench/tracesim/RESULTS.md`, `spikes/tracesim/`;
`lunix-iface/src/space.rs` (`EvictCache`, `EvictSynced`).

**Policy.** **S3-FIFO** over clean entries: a small FIFO (10 % of capacity), a
main FIFO, a ghost queue (ids only, as many entries as the main queue holds);
a 2-bit frequency counter per entry; an entry evicted from small with
frequency > 0 moves to main, else to ghost; a ghost hit inserts into main;
main evicts with reinsertion while frequency > 0 (decrementing). Prefetch-
tagged entries enter small only. The policy sits behind a `trait Policy`
(insert, touch, evict, remove): it is **implementation only** (nothing on disk
or in the bucket), so replacing it is a code change.

**Two granularities:** slab entries (extents and nodes, M10) and **whole own
segments** (the local `.seg` files). The ladder's two existing steps map to
them: `EvictCache` evicts slab entries; `EvictSynced` evicts whole cold synced
segments.

**Eligibility of a whole segment (all must hold; restated because a mistake
loses data):**
1. **no unpublished commit names it**: every local commit above
   `authority_tip` pins its new segments, and every `roots()` entry pins its
   segments. The check runs before the HEAD of rule 2 and **again after the
   HEAD returns**, so a commit written meanwhile is seen. An uploaded but
   unnamed object can still be collected as an orphan, so presence alone
   proves nothing;
2. **one HEAD per victim** shows the object **present with the local size**.
   A 404 or another size means "unproven" (kept, asked again later). Any other
   answer ends the pass. The publisher keeps no upload record, so the proof
   is taken from the bucket at eviction time (maintainer sign-off,
   2026-12-09, replacing "the publisher's upload record");
3. it is not an input or output of the cut in flight or of a compaction step,
   and has no `ExtentLocation` or read in flight (pin count 0);
4. it is cold by the policy;
5. its **footer sidecar is durable** (`cache/foot/<seg>`: temp, `fdatasync`,
   rename, directory `fsync`) **before** the segment file is unlinked, and the
   inventory marks it `evicted`; then unlink + directory `fsync` (crash points
   `evict.before_sidecar`, `evict.before_unlink`, `evict.after_unlink`).
Never evictable: the journal, dirty data, anything an `Unpublished` pin names,
the open segment, data pinned by an in-flight cut, **anything at all when the
volume has no backend or role `store`** (local-only volumes evict nothing).
Map packs and index runs are small and are not evicted in phase 2.
**Invariant (a test):** a segment file absent from disk always has a sidecar
or an inventory entry, and the bucket holds it.

**Triggers and watermarks.** The ladder calls `EvictCache` first, then
`EvictSynced`, before `Compact` and throttle (§4.3 order). High watermark: the
local store above `limit − headroom` (the `cache_max`/`fs_free` limit of §2);
evict to 90 % of the limit (hysteresis). A background trickle keeps the store
at or below 95 % when idle.

**The ADR-14 revisit (a study, not code).** Trace-replay the three candidates
(S3-FIFO, SIEVE, LRU; W-TinyLFU optional) at **segment granularity** on (a) the
phase 0 MSR/Alibaba/Tencent traces re-segmented by write order into 16 MiB
segments, (b) the block traces M17 captures from the X4 workload and from a
pgbench run (the engine's request log is the trace source). Metric: byte miss
ratio at 1, 5, 10 % of the working set. **Rule fixed in advance:** keep S3-FIFO
unless some candidate has a median miss ratio at least **5 % lower (relative)
at two of the three sizes** *and* S3-FIFO fails one of the rules its gate
outcome stated (loses to LRU on 25 % or more of volumes at 1 %, or fails the
scan test). The outcome is recorded as a gate-outcome block proposal for
ADR-14 in the report (the lead and maintainer record it).

**Tests:** `s3fifo_capacity_and_ghost_bounds`, `s3fifo_frequency_cap`,
`s3fifo_scan_resistance` (a hot set of 20 % of capacity accessed repeatedly, then
a sequential scan of 5 × capacity: the hot hit ratio afterwards is ≥ 0.8),
`prefetch_small_only`, `policy_deterministic`, proptest
`never_evicts_unpublished` (random interleavings of publish watermark, reads,
cuts), `never_evicts_cut_pinned`, `never_evicts_open_read`,
`local_only_never_evicts`, `sidecar_before_unlink_order` (crash at each
point; after restart the invariant above holds and a read of the evicted
segment succeeds from the bucket), `evict_to_low_watermark`,
`ladder_order_evict_before_compact`, `evicted_segment_footer_for_gc_without_get`,
`stack_cache_smaller_than_data` (in process: a 256 MiB volume with a 32 MiB
cache passes the oracle compare through the fault store, 3 modes × 2 chunk
sizes).

**Gate:** the tests above; the scan test ≥ 0.8; the ladder test; the crash
test at 100 % of the crash-point hits; the study report with the decision
applied as stated. **Not to touch:** the rest of `lunix-space`.

---

## M13 — `import` and attach reconcile: mount a volume from a bucket

**Owns:** `crates/lunix-sync/src/import/**`, `crates/lunix-sync/tests/import_*.rs`,
`crates/lunix-engine/src/recover.rs` (the index catch-up step of §4.4 only, a
`IndexMode::{Complete, Lazy}` input), `tools/ownership.toml` (its block).
**Depends on:** M5, M6, M8, M10. **Model:** design-heavy. **Review:** **Fable
design review before coding; Fable and Opus diff review.** **Reads:** DESIGN
§8.4 (all of it), §4.4 (open and recovery), §13.3, §15 (downgrade defence),
§19 ("local disk lost"); ADR-11 (attach policy), ADR-24 (discovery);
`attach-matrix.md` (every row applies to import: the Tables A-E);
on-disk-formats §11 (descriptor), §12 (keyring), §20 (`state/pins`), §21
(`volume.json`, `volumes.json`).

**What `lunix volume import NAME s3://bucket/prefix/<uuid> --dir D` does.** It
creates the **local half** of a volume whose truth is in the bucket, **offline**
(no lease): the later `attach` claims the lease (M6) and the EPOCH commit (M5).
`import` is also the "destroy local" recovery path of §19.

1. Open the backend; read `volume` and run the **attach policy** of §8.4 step
   1 (a supplied credential means the volume must be encrypted or integrity;
   plain needs none and a credential for it is a downgrade refusal; verify the
   descriptor MAC; read the family `keyring`, unwrap, verify its MAC, reject a
   `keyring_seq` below the pin, check a supplied fingerprint). The attach-matrix
   tables are the expected results; an import test per row.
2. `find_tip` and verify the chain (M5); the tip is the **latest commit**
   (`--at-commit N` is phase 4: read-only time travel, `Unsupported`).
   A chain with **no CONFIG at or below the tip** is an unfinished initial sync
   (M9): refuse as `NoConfig` (decided on the chain alone; the lease is not
   consulted). A tip of kind TRANSFER: `AuthorityMoved` refusal.
3. **Authority** (§8.4 step 3): read the newest CONFIG at or below the tip (M14
   keeps it, G13). `detached: local` refuses without `--force`; an authority
   whose `url` differs from the import URL after normalization refuses with
   both URLs (phase 2 has one backend).
4. **No floor is recorded at import** (**decided 2026-12-06 (maintainer), Q8/FZ6, G29**:
   import holds no lease and the chain moves; recording it would walk a churning
   volume straight into G4). Print and log the notice "rollback cannot be
   detected on a host with no floor" (ADR-31); `state/pins` gets `max_keyring_seq`
   and the TOFU pin only; **the first attach records the floor** and
   `max_epoch` after it verifies the chain. If a floor already exists for this uuid
   in an existing registry/pins file the import refuses (`volume exists`).
5. **Build the local directory atomically**: `D/<uuid>.importing/` with
   `volume` (the exact bytes), `volume.json` (defaults, tier `cache`, FZ2),
   `families/<id>/keyring` (copy), `state/pins`, `state/commits/` = the
   retained window `[chain_floor..tip]` fetched through `RemoteCommitStore`
   (verbatim bytes, each re-checked against the chain, create-only), empty
   journal and segment dirs; `fsync` everything; rename to `D/<uuid>`;
   registry entry last. A crash leaves at most an `*.importing` directory,
   removed by the next run of the same command. Crash points
   `import.after_volume`, `import.after_keyring`, `import.after_commits`,
   `import.after_pins`, `import.after_rename`, `import.after_registry`.
6. **Index.** The tip FULL's `index_packs[]` name the runs; they can be large
   (48 bytes per chunk). Import fetches them **after** the volume is usable:
   the attach does not wait. While the local index is **incomplete** the engine
   runs `IndexMode::Lazy`: dedup against missing entries is a miss (safe, G26),
   GC refuses to start (it needs the full index for stale-hint resolution and
   the delete-time invariant), and a background task fetches the runs (bulk
   lane, resumable, verified against their crc/`run_hash`) and then runs
   `index.catch_up` over segments the chain names that no fetched run covers,
   reading their footers through M10; when done the mode becomes `Complete`
   and GC may run. Status shows `index: warming n/m`.
7. **Map packs are not fetched**: nodes fault in through `TieredPacks` (M10).

**Also owned here: the attach reconcile** (section above) in
`crates/lunix-sync/src/reconcile/**`. **Tests (fault store and, in the exit
gates, MinIO; 3 modes × 2 chunk sizes):** the four reconcile tests of that
section, and `import_roundtrip` (oracle equality after import + attach, reading through the
bucket), `import_attach_matrix_rows` (every row of Tables A-D),
`import_downgrade_refused`, `import_tampered_descriptor_mac`,
`import_keyring_rollback_refused`, `import_records_no_floor_first_attach_does`,
`import_existing_volume_refused`, `import_no_config_refused` (including a lease with no EPOCH of its epoch:
refused only because no CONFIG exists, and a bucket with CONFIG and such a lease
imports),
`import_detached_local_needs_force` (CONFIG built by a test; phase 5 writes it),
`import_authority_url_mismatch`, `import_no_config_refused`,
`import_crash_points_leave_nothing_usable_or_complete`, `import_index_lazy`
(dedup miss while warming, GC refuses, after completion dedup and GC work and the
oracle still equals), `import_large_window` (50 EPOCH/CONFIG commits in the
window), `import_op_budget` (the op log of an import: ≤ 6 + window commits +
one LIST of `commits/` GETs and **zero** data-extent reads).
**Gate:** all green; oracle equality in **100 of 100** iterations over the
seeds (in process); first-I/O latency after `attach` of an imported 32 GiB
volume on MinIO ≤ 30 s and independent of data size (measured at 8 GiB and 32
GiB: ratio ≤ 1.5); crash points converge at every hit. **Not to touch:**
the engine beyond the named step; `lunix-store`.

---

## M14 — `remotegc`: the backend side of GC and compaction

**Owns:** `crates/lunix-gc/src/remote/**`, `crates/lunix-gc/tests/remote_*.rs`,
`crates/lunix-sync/src/reap/**`, `docs/reference/gc.md` (the "Remote objects"
section **only**; the maintainer signs FZ5/FZ7 first), `tools/ownership.toml`
(its block). **Depends on:** M6, M7, M8, M10; M12 for the eviction interplay.
**Model:** design-heavy. **Review:** **Fable design review before coding;
Fable and Opus diff review** (remote delete eligibility is durability).
**Reads:** DESIGN §11 (all of it, "Delete", "Mirrors", "Ownership"), §8.7;
`docs/reference/gc.md` (the whole file: the retained set, the live-copy rule,
the grace rules, the evidence, crash points); ADR-24 purge rule; ADR-32
(amendment of 2026-11-26: the pressure grace is for **local** segments);
`lunix-gc` module docs, `GcHooks`, `mark::liveness`; the model's I3, I7, I8.

**Rules (the part an agent can get wrong; implement exactly, test each):**

1. **Roots** for any remote delete: the local retained set (gc.md), **plus** the
   authority's retained window (the commits from the bucket's `chain_floor` to
   the authority tip), **plus** every `Unpublished` root (M7), **plus** the
   snapshot/reader/hold pins (empty in phase 2), **plus the newest CONFIG at or
   below the tip** (G13/FZ7: mount needs it and it may lie below
   `chain_floor`). An object any of these names or reaches is live.
2. **Order: remote first, then local.** A dead object is deleted from the
   bucket first and its local copy afterwards, so a failure at any point leaves
   a *superfluous copy*, never a missing one. An evicted segment has only the
   remote step. A crash after the remote delete and before the local one leaves
   a local file the next pass finds unreferenced and removes.
3. **Eligibility.** An object is remote-deleted only when **all** hold:
   (a) it is condemned by the existing local mark and has completed the
   **remote grace** `gc_remote_grace = 2 × lease TTL + read grace` (default
   240 s; **not** shortened by the pressure grace of ADR-32, a local-segment
   rule; it now protects **readers only**, decided 2026-12-06 (maintainer, Q10));
   (b) a **recheck mark that began after the grace ended** still finds it
   unreferenced under rule 1; (c) it is not above the tip's high-water mark
   unless it is an orphan of an earlier epoch (rule 5); (d) rule 4 holds;
   (e) the delete-time index invariant of §11 holds for its ids over the
   **complete** index (`IndexMode::Complete`), with every footer it relies on
   authenticated (M10); (f) a commit object is below `chain_floor`, is not the
   newest CONFIG and is not needed by the floor rule of G4.
4. **Safety is clock-free; the time fence is depth only** (Fable MUST 3; S3
   DELETE is not conditional, and a process stalled between a fence check and
   the send, hosts 2 × allowance apart, `--steal` and the G6b reclaim all void
   a time argument). The rules:
   - (a) **What an owner may delete is fixed by its own roots**: the bucket
     window from the `chain_floor` of its last **confirmed** published FULL to
     that tip, plus every local commit not confirmed published (the pin is
     dropped only at M7 P5, after created or byte-equal read-back), plus the
     newest CONFIG. Any successor adopts a tip this owner published, so the
     successor's window is a **subset** of these roots: an object this owner
     deletes is named by no chain a successor can adopt.
   - (b) **No resurrection across epochs** (FZ9, normative): a dedup hit may
     target a segment whose id carries an **earlier epoch** only if a mark of
     the **current** tenure found it live and it is not condemned; until that
     first mark such entries are misses. Current-epoch segments follow the
     phase 1 rule. Carried by the index's condemned-flag path
     (`mark_condemned_all`) or a dedup scope in the lookup. With (a), nothing a
     previous owner could still delete can gain a reference. (G26 stays a cache
     rule; it carries no safety.)
   - (c) **No remote delete, orphan collection included, before this owner's
     own EPOCH commit is confirmed in the bucket**, with the roots read from
     the chain up to that slot (a lower-epoch commit cannot appear after it).
   - (d) A same-host restart is covered by the persisted condemned flags, so
     reconcile cases (a)-(c) never rebuild the index.
   - **Depth only:** no request and no retry is sent after
     `valid_until − delete_batch_max` (default 5 s) and none unless the lease is
     `Live`; requests time out at 5 s; an ambiguous outcome is never resent
     after the fence expires. `--steal` and the reclaim therefore void
     **nothing** of safety. F5(c)/(d) of M17 become: "a held DELETE released at
     any later time removes no object any chain names", tested with `Hold`
     across two takeovers and a returning host.
5. **Orphans of earlier epochs.** An object `segments/<id>`, `map/<id>`,
   `index/<id>` whose id's **epoch field is below the current epoch**, that no
   commit in rule 1's roots names, and whose bucket `last_modified` is older
   than `gc_remote_grace`, is an orphan (a crashed or fenced owner's upload)
   and is collected by the same condemn/grace/recheck/delete path (G9). The
   inventory is built by paged LIST (the one place GC lists `segments/`), run
   on attach when the inventory is missing or older than `gc_remote_scan`
   (default 7 days) and on `lunix gc --remote-scan`; LIST pages are bounded
   and rate-limited. Ids of the **current** epoch above the high-water mark are
   never condemned (in-flight output), as in phase 1.
6. **Evidence.** The local pass writes `gc/<pass>`; M7 uploads it verbatim. The
   remote deletes appear in the same evidence as `delete` lines (`reason`
   "unreferenced after grace and recheck", or `already gone` for a 404); the
   frozen line format is not extended. The bucket keeps the newest 1 024
   evidence objects (the local bound), deleting the oldest beyond that, at most
   16 per pass, fenced like any delete. The pass number rule is G12/FZ5.
7. **Compaction by ranged GET.** Candidate choice is unchanged (segments below
   50 % live, LFS cost-benefit). Live extents are read through
   `TieredSegments` (the local file if present, else coalesced ranged GETs,
   class `Gc`, never hedged, rate-limited by `gc_remote_get_rate`, default =
   `gc_rate`); they are read as **scans** (`verify_id`, R1 scan semantics),
   re-sealed with fresh salts into new local segments (N10), published by M7
   like any segment, re-hinted by a cut, and the **sources** become dead only
   when every retained root that still points at them has left the window
   (nothing special: rule 1). The report states bytes GET per byte reclaimed.
8. **Local GC with a backend.** The collector's footer pass reads sidecars and
   the inventory (M10), never GETs per segment; condemned local segments of a
   cache volume that are evicted are remote-only deletes. A missing sidecar is
   fetched, authenticated and persisted, and an unobtainable footer **stops the
   mark** (M10; footer GETs per pass are reported). `Unpublished` pins and
   the in-flight hold of M9 are roots.
9. **Remote commit deletion.** Commit objects below the authority's
   `chain_floor` are deleted from the bucket after the local collector decides
   (same grace/recheck/fence), **except** the newest CONFIG at or below the tip
   and, while the floor rule of G4 needs them, the commits down to the
   owner's rollback floor height (§8.7). Other hosts' floors are unknown to the
   bucket; G4 is the lead's decision on what that means for a host that returns.

**Crash points:** `gc.remote.after_condemn`, `gc.remote.before_delete_batch`,
`gc.remote.after_delete_batch`, `gc.remote.after_evidence_put`,
`gc.remote.commit_delete.after`, `compact.fetch.after_get`.

**Tests (fault store; 3 modes × 2 chunk sizes; the phase 1 GC oracle extended
to the bucket):** `remote_delete_needs_grace_recheck_epoch_confirmed` (each of the conditions
removed in turn: the delete must not happen, one test per
condition), `never_deletes_named_by_window`,
`never_deletes_unpublished_named` (6 unpublished FULLs, `retain_last` 2),
`no_dedup_on_earlier_epoch_before_first_mark` (the cross-epoch rule),
`no_remote_delete_before_own_epoch_confirmed`,
`held_delete_across_two_takeovers_removes_nothing_named`,
`fence_expired_no_request_sent` (depth only; op log: zero DELETE requests *sent* after
`valid_until − delete_batch_max`), `ambiguous_delete_not_resent_after_fence`,
`zombie_late_delete_lands_after_takeover` (the **F5(d) scenario**: a held
DELETE released after a new owner took over and wrote identical content; the
new owner's chain stays complete and `fsck --bucket` is clean, and the new
owner's dedup of the identical content produced a new copy, not a reference to
the doomed object), `orphan_of_earlier_epoch_collected_after_grace`,
`orphan_of_current_epoch_never_collected`, `latest_config_kept_below_floor`,
`evidence_bound_remote`, `compaction_from_evicted_source_ranged_get`
(bytes fetched ≤ live bytes + 1 MiB per merge group), `remote_first_then_local`
(crash at each crash point: no state where a live object is missing),
`incomplete_index_blocks_gc`, `churn_oracle_remote` (the phase 1 oracle: an
**independent reachability recount from the roots over the bucket's object
set** after every pass; and steady state: after 10 passes of overwrite churn at
a fixed live size `L`, bucket bytes ≤ `1.6 × L + 64 MiB`).

**Gate:** zero live-object deletions across **at least 200 000 remote delete
decisions** over 20 seeds × 2 chunk sizes × 3 modes with faults on DELETE and
LIST (`Status`, `Timeout`, `AppliedThen`, `Hold`); every
`remote_delete_needs_*` test fails when its condition is removed (mutation
check: the test suite has a `--features mutate` variant per condition as phase 1's
`mutate.rs` does); `churn_oracle_remote` steady-state bound; crash points
converge at 100 % of hits; the model trace for the zombie delete replays. The
report states the **remote requests per GiB reclaimed**. **Not to touch:** the
local collector's decisions (phase 1 gates re-run and recorded); `lunix-format`.

---

## M15 — `fsck2`: fsck for the cache role and for a bucket

**Owns:** `crates/lunix-fsck/src/{bucket.rs,remote.rs,code.rs,chain.rs,
containers.rs,session.rs}` (the changes listed), `crates/lunix-fsck/tests/bucket_*.rs`,
`tools/ownership.toml` (its block). **Depends on:** M5, M10, M13. **Model:**
routine. **Review:** recommended (Opus). **Reads:** `lunix-fsck` module docs
(checks 1-8, exit codes 0/1/2), the phase 1 reviews `01-p1-m14-m13a-review.md`
items 7-8, DESIGN §6 R1-R3, §8.4.

**Work:** (1) **Cache role.** `lunix fsck NAME` on a `tier = cache` volume treats a
sealed segment absent from disk as fine when it has a sidecar or an inventory
entry (`evicted`), reports `missing_local` (warning) for one without, and never
reports evicted data as `missing`; the local checks (journal, index, packs,
checkpoint) are unchanged. (2) **`lunix fsck --bucket s3://… [--deep]
[--sample N%] [credential options]`**, **read-only**: opens the bucket through
`RemoteCommitStore` and `TieredPacks`, verifies the volume descriptor and
keyring, the chain from tip to `chain_floor` and R4 as for a first attach (no
floor: notice), the lease object (`open_lease_fresh`, `lease_stale` finding),
**the map walk from every retained root** (R2) with every entry resolved to an
object of the bucket (a LIST of `segments/` once, size ≥ `off + OVH + clen`;
`bucket_missing_object`, `bucket_size_mismatch`), segment and pack footers by
ranged GET through `MetaCodec::open` (R3), index runs against their checksum
(trailer), `gc/` evidence parseable, objects nothing names as `bucket_orphan`
(classified by the epoch of the id), `--deep` opens extents (tag, bounded
decompression, recomputed id: a scan) over ranged GETs, rate-limited, optional
`--sample`. (3) The two p1 review items: `pins.max_epoch` against the chain's
epoch (`epoch_below_pin`), and a `chain_floor` **below** the expected value
(older of the last `retain_last` FULLs, the M8 rule) is an error, above it a
warning. (3b) **Readers of a live volume:** while the lease is live the owner's GC
(`retain_last` 2) races `fsck --bucket` and `import`: both warn, retry at the new
tip, and **do not report `bucket_missing_object` as an error while the lease is
live**. (4) Output and exit codes as phase 1 (0 clean, 1 warnings, 2 errors),
`--json`; never prints a credential; **never writes to the bucket or to a local
volume** (the op log of every test shows zero PUT/DELETE).

**Tests:** `fsck_cache_role_evicted_is_clean`, `fsck_cache_role_missing_without_sidecar_warns`,
`bucket_clean_3_modes_2_chunk_sizes`, tamper matrix on a bucket image:
`bucket_deleted_segment`, `bucket_truncated_segment`, `bucket_flipped_extent_deep`
(auth), `bucket_flipped_footer` (R3), `bucket_swapped_extents_deep` (R1),
`bucket_old_commit_replayed_as_tip` (with a floor: rollback; without:
notice), `bucket_spliced_chains`, `bucket_extra_object_orphan`,
`bucket_stale_lease_replay`, `bucket_missing_commit_in_window_gap`,
`fsck_never_writes`, `pins_max_epoch_finding`, `chain_floor_below_expected_error`.
**Gate:** every tamper case detected with its expected finding code and exit 2
(a clean bucket exits 0); zero writes asserted from the op log; on MinIO the
map walk of a 32 GiB volume completes in ≤ 2 minutes (named integration cell);
phase 1 fsck suites unchanged and green. **Not to touch:** the other fsck
files.

---

## M16 — `wire`: daemon, CLI, control protocol, the in-process stack with a bucket

**Owns:** `crates/lunixd/**`, `crates/lunix-cli/**` (except `src/doctor.rs`,
M4's, and `src/fsck.rs`, M15's flag plumbing only), `crates/lunix-iface/src/ctl/**`
(additive messages, the lead lands them first), `crates/lunixd/tests/stack_bucket_*.rs`,
`crates/lunixd/tests/root/m16-smoke.sh`, `tools/ownership.toml` (its block).
**Depends on:** M4, M8, M9, M13 (M14, M15 for the full gate). **Model:**
design-heavy. **Review:** Opus. **Reads:** DESIGN §3, §16 (CLI sketch,
control API), §8.4-8.5, §13.3, §15 (audit log: "every mutating control call
is audit-logged"); `lunixd` module docs (`stack`, `testsupport`, `daemon`,
`server`); `lunix-cli/src/warn.rs` and the p1 report `p1-m13a.md` ("`--yes` and
the `backend` command: phase 2").

**Work:**

1. **Control protocol (additive; not an on-disk format):** `BackendAdd`,
   `BackendList` (and the backend block of `VolumeStatus`), `VolumeImport`,
   `Attach` options (`wait`, `steal`, `floor_override` (audited), `reclaim`),
   `Detach{release, no_wait}`, `Mode` (async and local only; the rest
   `Unsupported` with the phase that adds it), `Gc` option `remote_scan`,
   status fields (`authority_epoch`, `lease`, `fence`, `unsynced_bytes`,
   `rpo_age_ms`, `authority_tip`, `published_cut_seq`, `index_state`,
   `backend` request counters, hedges, cache hit ratio, slab bytes, evicted
   segments, `remote_read_timeouts`, `cold_rmw`). Credentials never travel in
   a request or a response (the `secret` module of `ctl`): a backend is
   referenced by id; its credentials come from the daemon's environment or
   `lunixd.toml` (`[backend.<id>]` with `profile`, `endpoint`, `region`,
   `path_style`, `allow_http`, and the name of an environment-variable prefix),
   resolved per host (ADR-24 item 5; G14b). Every mutating call is audit-logged
   (backend add, import, steal, floor override, remote scan).
2. **Daemon wiring.** The bucket runtime (a separate multi-thread tokio
   runtime, `[s3] threads` default 4); per-volume `Backend`, `Authority`,
   `Publisher`, `TieredSegments`/`TieredPacks`, `Evictor`, `RemoteReaper`,
   `ReadaheadDetector`; **the attach flow** with a backend, in this order:
   (1) read `volume`, unlock, attach policy; (2) find tip, verify chain, R4
   (floor rule of M5, Q5); (2b) acquire the lease (`Wait`, `Steal`, `reclaim`
   with its local proof); (3) **attach reconcile** (section above: publish a
   backlog, or set aside and adopt); (4) EPOCH commit at the reconciled slot
   (bucket, then local, then floor and `max_epoch` together); (5) `Engine::open` at the
   verified tip with the epoch; (6) start renewal, publisher, evictor, reaper;
   (7) start the device. **The detach flow:** final cut, FULL, bounded publish,
   release, then device teardown (M8 item 9). Startup of a volume that has a
   backend in its **local CONFIG commit** (`volumes.json` has no such key) but no
reachable bucket (a reboot during an outage keeps an async volume with a full
local store down; correct, and listed for DESIGN §19 and the maintainer): attach waits
   (bounded by `--wait`) or fails with `BucketUnreachable`; it never starts the
   device on stale state with a lease it could not renew.
3. **CLI:** `lunix backend add NAME s3://… [--role authority] [--yes]
   [--accept-warnings] [--keep-store]`, `lunix backend ls NAME`,
   `lunix volume import NAME s3://… --dir D [--passphrase | --key-file F]
   [--fingerprint HEX] [--force]`, `lunix doctor s3://… [--json] [--thorough]`,
   `lunix attach NAME [--wait[=DUR]] [--steal] [--reclaim]`, `lunix detach NAME
   [--release] [--no-wait]`, `lunix mode NAME async [--interval 30s]
   [--max-unsynced 1G] | local`, `lunix gc NAME [--remote-scan]`, `lunix fsck
   NAME [--bucket URL]`. `--yes` (the deferred phase 1 item) answers the plain
   volume warning without a terminal; without `--yes` a non-terminal stdin is
   a refusal. `--steal` and `--force` print their consequence and need
   `--yes` as well. Help texts state what each voids.
4. **`lunixd::testsupport`** gains `TestBucket` (a `FaultyStore` bucket plus
   handles) and `VolumeBuilder::with_backend(...)`, and a **two-host harness**
   `TwoHosts` (two daemons' worth of engines against one `Bucket`, each with its
   own clock offset and fault script, one `Hold` gate per host) for X2.
5. **Device smoke** (root, serialised): `m16-smoke.sh` creates a volume, adds a
   MinIO backend under fio load, runs mkfs.ext4 + 1 GiB fio verify, detaches
   with release, imports into a second directory, attaches, verifies again,
   leftovers clean.

**Tests:** control call tests (typed errors, `Unsupported` messages), CLI
snapshot tests (help, warnings, `--yes` handling, no credential in any output),
`attach_with_backend_order` (the op log shows: volume read, tip find, lease CAS,
EPOCH PUT, then `Engine::open`), `detach_release_order`,
`attach_bucket_unreachable_waits_and_fails_typed`, `attach_never_starts_device_on_unrenewable_lease`,
`stack_bucket_roundtrip` (3 modes × 2 chunk sizes: create, add backend under
load, write, detach, import elsewhere, attach, oracle equal), `redaction`
(the daemon log, status and audit output of a full session contain no
credential value), `audit_log_lines_for_mutating_calls`.
**Gate:** all green; the p1 `lunixd` and CLI suites unchanged; `m16-smoke.sh`
green on the host (one root run); no queue-thread blocking over the new paths;
the whole session's logs grep-clean of credentials. **Not to touch:** the
crates M1-M15 own, except through their public API.

---

## M17 — `exit2`: the phase 2 exit gates X1-X4

**Owns:** `tests/exit2/**`, `bench/phase2/exit/**`, `docs/plans/v1/reports/p2-exit2.md`,
`tools/ownership.toml` (its block). **Depends on:** M2, M11, M12, M14, M15,
M16. **Model:** routine (the lead triages). **Review:** n/a. **Root:** yes
(device cells), serialised through `tools/remote.sh root`; the W1-W9 safety rules
of the phase 1 plan apply to every device cell; the harness `tests/exit/lib.sh`
and `crashlib.sh` are **reused** (a new `tests/exit2/lib2.sh` adds the MinIO
lifecycle, the prefix-writer and the bucket checks). **Reads:** ROADMAP phase
2 exit; DESIGN §19, §21; `tests/exit/{lib.sh,crashlib.sh,crashpoints.sh,
crash-random.sh,fio-verify.sh,readcheck.py,blockmap.py}`; the phase 1 M15
reports for the budgets and the SKIP conventions.

**Common conditions.** A cell that needs MinIO and finds none is a **failed
gate, not a skip** (the lead guarantees MinIO; a missing prerequisite is
"blocked: <tool>" at the start). Provider cells without credentials are skipped
and reported. Every cell records: kernel (`7.0.0`), CPU model and count,
filesystems, fio and MinIO versions, the exact command, the seed, the git
revision, the disk used, request counts per kind (no pricing). Every loop has
a wall-clock budget stated here; a run past it is aborted and reported, not
extended. Raw outputs under `bench/phase2/exit/raw/`.

### X1 — "destroy local, import at the latest commit, fsck clean"

**One iteration:** create a volume (size and chunk below), add the backend
(half the iterations **before** the load starts, half **under** load), run a
workload (writes of 4 KiB to 1 MiB, discards, write-zeroes, flushes; compressible
mix 50 %), **crash** the daemon at a chosen crash point (or end gracefully), let
the daemon restart on the same directory 0-2 times (**in half of the
iterations the bucket is partitioned before the kill, so an unpublished backlog
exists** and the restart must publish it before its EPOCH), then **destroy local**
(`rm -rf` of the volume directory including the journal, `state/`, the
cache and, for a key-file volume, `integrity.key`; the credential is kept
outside: a passphrase slot in half the iterations, a saved key file given
to `--key-file` in the other half), `lunix volume import` at the **latest
commit**, `lunix attach`, then check:
1. import succeeds and `lunix fsck --bucket --deep` (M15) exits 0;
2. **the device content equals the oracle's state at the imported tip's
   `cut_seq`** (prefix-consistency: every write with `write_seq ≤ cut_seq` is
   present, none after; checked by the write log with `readcheck.py`/`blockmap.py`
   on the device cells and by the `DeviceModel` oracle in process);
3. **nothing published is lost:** the imported `cut_seq` ≥ the `cut_seq` of the
   newest commit the harness saw published before the crash (from the op log
   or the bucket's chain), and ≥ the newest cut ended at least `T + 3 PUT RTT`
   before the crash when the bucket was reachable (the bounded RPO of async);
4. a guest file system (the device cells) mounts, its journal replays, and
   `fsck.ext4 -fn` / `xfs_repair -n` is clean; the prefix-writer's records
   (a file appended and fsynced with a checksummed counter, one per 100 ms)
   form a **contiguous prefix** `0..k` with `k ≥` the counter value written
   `T + 3 PUT RTT` before the crash;
5. after the check the volume detaches (`--release`) cleanly and a second
   import of the same bucket succeeds and reads identically.

**Levels and counts (fixed in advance):**
- **X1-A, in process** (`lunixd::testsupport`, fault store, no root, CI-runnable):
  **600 iterations**: 100 seeds × chunk {16 KiB, 64 KiB} × mode {integrity,
  plain, encrypted}; volume 256 MiB; crash points drawn uniformly from every
  point `lunixd --list-crashpoints` prints (phase 1's and phase 2's: `epoch.*`,
  `lease.*`, `sync.*`, `backendadd.*`, `import.*`, `evict.*`, `slab.*`,
  `gc.remote.*`, `compact.*`, engine `c*`) plus bucket-side crash faults
  (`s3.put.before_apply` ... ) and `Partition` windows; every point must be hit
  at least 3 times across the run (the harness counts and tops up). Budget
  30 minutes.
- **X1-B, real daemon against MinIO, no device** (the in-process stack with the
  MinIO backend instead of the fault store): **100 iterations**, chunk
  alternating, modes rotating, volume 4 GiB, crash by `kill -9` at points chosen
  as in X1-A (the crashpoints build), budget 3 hours.
- **X1-C, device cells** (root, ext4 and xfs, fio + the prefix-writer):
  **30 iterations on ext4 and 10 on xfs**, volume 8 GiB, journal_max 512 MiB,
  2 queues; kill points: **every registered phase 2 crash point once at hit
  "middle"** (counting run first, as `crashpoints.sh` does) plus 10 random-time
  kills; budget 6 hours.
- **X1-D, provider cell (AWS Standard, same region; needs credentials)**: 3
  iterations of X1-C minus the point sweep (one graceful, two random-time
  `kill -9`), volume 4 GiB, budget 1 hour, request caps as above.
- **Pass rule:** zero failed iterations at every level; an iteration that fails
  is not retried silently: it is recorded with its seed, and the cell is red.

### X2 — two-daemon fencing scenarios

Run **both** in process (`TwoHosts`, virtual clock, fault store: the exact
scenarios, 100 seeds each for the randomised ones) **and** on MinIO with two
real daemons for scenarios F1, F3, F4, F6, F7 (volume 1 GiB, each daemon its
own directory and queue-less in-process stack; F4 with a real
`SIGSTOP`/`SIGCONT` of the old daemon, by PID). Each scenario asserts the
listed outcome **and** the global invariants after it: the chain verifies from
the tip; every slot has exactly one writer; epochs never decrease; every
object a commit names exists; `fsck --bucket --deep` exits 0; the current
owner's data equals its oracle; **the zombie never wrote a commit past its
fence** (op log).

| id | scenario | required outcome |
|---|---|---|
| F1 | A detaches with release; B attaches | B acquires without waiting; B's epoch = A's + 1; B sees A's last published state; no `LeaseHeld` |
| F2 | B attaches while A holds a live lease and keeps renewing (3 × TTL) | B fails `LeaseHeld{owner, deadline}` (default) or waits with `--wait` and never acquires; A is undisturbed |
| F3 | A is killed (`kill -9`); B attaches after TTL + skew allowance | B acquires; A's **unpublished** commits are absent from B's state; B's EPOCH commit is at published tip + 1; no earlier than `deadline + skew_allowance` on B's clock |
| F4 | A is partitioned from the bucket (local I/O continues) for 2 × TTL; B steals after the deadline; the partition heals | A self-fences at `ttl − skew`, parks writes, goes read-only after `fence_grace`; B's chain is clean; after the heal A's commit publication gets 412 (or A is already `Fenced`), A writes **no** object that B's chain names, A's reads still work; A's re-attach **succeeds**: the unpublished state is set aside and audited, the volume adopts B's chain (reconcile (d)/(e), decided 2026-12-06 (maintainer), Q18) |
| F5 | A is paused (SIGSTOP / `hold_all`) for 3 × TTL while holding GC work: (a) renew in flight, (b) a commit PUT in flight, (c) a DELETE batch in flight, (d) a **held DELETE of an object B's workload has meanwhile rewritten with identical content** | on resume: (a) renew `Lost` → `Fenced`; (b) the commit PUT lands as 412 or, if it was *applied before* B's EPOCH, it is a valid lower-epoch commit B replayed; (c) no DELETE request is **sent** after `valid_until − delete_batch_max` (depth only); (d) **a held DELETE released at any later time removes no object any chain names**, across two takeovers and a returning host: B's dedup never targets an earlier-epoch segment before its first mark |
| F6 | B runs `attach --steal` while A is alive and healthy | B acquires at once, audit line written; A's next renew or commit fences A; A's in-flight commit 412s; B's data intact; A's unpublished commits lost; the help text's warning about deletes is printed |
| F7 | A and B attach simultaneously to a free volume, 1000 rounds in process with random delays and `AwsLike` 409s (50 rounds on MinIO) | exactly one acquires per round; the loser gets `LeaseHeld`; one EPOCH commit per epoch; chain verifies |
| F8 | B's lease CAS succeeded, then A (expired lease, unaware) publishes a commit **before** B's EPOCH write; and the variant where A's commit comes **after** | before: B's EPOCH gets 412, B replays A's valid commit, retries at the next slot, A then fences; after: A's commit gets 412 and A fences |
| F9 | ambiguous CAS: `AppliedThenTimeout` on acquire, on renew, on release, on the EPOCH PUT | read-back of our own bytes resolves each as success; no duplicate EPOCH, no lost lease |
| F10 | bucket rollback: the bucket serves (a) an old sealed lease, (b) an older valid chain prefix to a host with a floor, (c) a fork at the floor height | (a) `LeaseStale`, attach refused; (b) `Rollback`; (c) `Fork`; no write occurs before the refusal (op log) |
| F11 | clock skew within and beyond the allowance (±5 s, ±15 s) | within: no early steal, zero overlapping validity; beyond: `doctor` fails the authority verdict, and the property "no commit accepted twice at a slot" still holds (the lease only costs liveness) |

**Conformance.** Every counterexample and 200 sampled paths of the Stateright
model (M2, `tests/replay.rs` traces) are **replayed against the real
`lunix-sync` on `TwoHosts`**; the real implementation must reach the same
bucket state after every step. A divergence is a bug in one of the two and is
triaged by the lead (the model is the contract; a model that was wrong gets a
mutant added).

### X3 — the Stateright model

Re-run the exhaustive configurations of M2 at the **merged head** (two owners
and the steal configuration), plus the thirteen mutants. Gate: no counterexample,
state counts at least those M2 reported, the thirteen mutants still caught, the
conformance replay of X2 clean. Budget 1 hour on the host. If M5-M9 or M14
changed a rule after M2 merged, the model is updated **first**, its Fable
review repeated, and X3 run on the new model.

### X4 — a volume larger than its local cache passes fio verify

**Device cell (root, MinIO, ext4 not required: raw device):** volume **32 GiB**,
chunk 64 KiB (and the 16 KiB variant on an 8 GiB volume with 1 GiB cache),
mode integrity, role `cache` with `space.cache_max` = **4 GiB** (an eighth of
the volume), `journal_max` 512 MiB, 4 queues, readahead on. Steps:
1. fio `--rw=randwrite` with mixed block sizes 4 KiB-1 MiB, `verify=crc32c`,
   `--size=32GiB` (every block of the volume written at least once, 50 %
   compressible), bounded `--runtime` and `--io_size`; the daemon's local
   store never exceeds `cache_max` + headroom (status ledger sampled every
   10 s; asserted) and no write sees an I/O error;
2. wait until `unsynced_bytes` = 0 and the evictor has brought local use below
   the high watermark (`status`);
3. fio `--verify_only` (random order, 100 % of the volume): **zero verify
   failures, zero I/O errors**, `extent_auth_failures` 0, and the status shows
   cache misses > 0 and ranged GETs issued (the run really read the bucket);
4. detach with release; **delete the local `segments/` and `cache/`** (cold
   cache; `state/` and `volume` kept); attach; verify again (this pass reads
   essentially everything from the bucket; the cold sequential rate is
   reported, M18 gates it);
5. concurrent phase: verify of region A while a writer rewrites region B at
   50 MB/s for 5 minutes; no errors; the local store stays under the limit;
6. the in-process **companion** (fault store with latency and 503s, volume 1
   GiB, cache 128 MiB, 100 seeds × 2 chunk sizes × 3 modes): the oracle compare
   passes with hedging on and off.
Budgets: step 1-4 ≤ 90 minutes on the host; disk: MinIO data ≤ 40 GiB, local
store ≤ 5 GiB, `df-guard` before the cell.

**Gate for M17:** X1-A, X1-B, X1-C green with zero failed iterations; X1-D
reported (skipped without credentials); X2 all scenarios green in both
harnesses; X3 green; X4 green. The report is the table of cells with seeds,
counts and the disk and request totals. **Not to touch:** any crate (a defect
found is reported with a failing test; the lead dispatches the fix).

---

## M18 — `perf2`: provider cells, request counts and the cold-read target

**Owns:** `tests/perf2/**`, `bench/phase2/perf/**`, `docs/plans/v1/reports/p2-perf2.md`,
`tools/ownership.toml` (its block). **Depends on:** M17's first green X1-B and X4
(the host must be quiet; the lead says when). **Model:** routine. **Review:**
analysis reviewed by the lead. **Credentials:** the AWS S3 Standard cell and
the OVH cell need them; without them the cells are **skipped and reported**
and the milestone's MinIO cells still run. **Reads:** CONVENTIONS "Benchmark
hygiene" (context, medians and min/max of at least 3 runs, CPU cost,
disjoint CPU sets, raw JSON committed), `bench/BASELINE.md` (the S3 table and
the §20 targets), DESIGN §20.

**Cells** (each repeated at least 3 times, medians and ranges reported, noisy
cells (max/min > 1.2) listed; request counts per kind and bytes per cell;
**no pricing**):
1. **Async upload goodput.** A sequential 8 GiB write, compressible 50 %, async
   mode, `T` 30 s: the bytes published per second. Target: **≥ 80 % of the raw
   goodput** the same client achieves with 16 MiB PUTs at the same concurrency
   against the same bucket in the same session (P0.10: 535 MB/s at 8 in flight
   on AWS from the host's region), the RPO age stays < `T + 10 s` at steady
   state, the guest write rate is not throttled by the bucket
   (`throttled_ms` = 0) while goodput ≥ the write rate; where the write rate
   exceeds goodput, `B_max` throttles and the report shows the bound held.
2. **Cold sequential read, same region** (DESIGN §20 "≥ 1 GB/s with readahead
   and parallel ranged GETs"): attach after deleting `segments/` and `cache/`,
   `fio --rw=read --bs=1M --iodepth=32` over a region of 16 GiB. **Target ≥ 1
   GB/s on AWS (same region)**; if lower, the report **explains the shortfall**
   (per-request latency, AIMD window reached, hedges, CPU) as phase 1 did. OVH
   and MinIO are reported without a target.
3. **Cold 4 KiB random read latency**, same region: p50 within **1.3 ×** the
   same-session single-GET p50 of a 4 KiB ranged GET (24 ms in P0.10), p99
   reported with and without hedging; extra requests of hedging ≤ 5.5 %.
4. **Readahead and coalescing effect:** the cold sequential cell and a cold 64
   KiB 8-stream mix with readahead on and off (ratio reported), merged-GET
   counts (requests per GiB read).
5. **Eviction under a working set larger than the cache:** the X4 workload as a
   steady-state read mix (zipf 0.9 over the volume) at cache sizes 1, 5, 10 % of
   the data: hit ratio and GETs per GiB, S3-FIFO against the study's candidate
   if M12's rule picked one.
6. **GC and compaction on the bucket:** a churn workload at fixed live size for
   30 minutes: bucket bytes against live, remote DELETEs and GETs per GiB
   reclaimed (M14's number), the steady-state bound `1.6 × L + 64 MiB` held.
7. **Request-count ledger per GiB written and read** for async steady state
   (PUT, GET, HEAD, LIST, DELETE counts), so the maintainer can price it.
8. **Provider compat cell (AWS and OVH, needs credentials):** `doctor`, then one
   X1-D iteration, then a F3/F4-style fencing scenario with real latency (two
   daemons). Skipped and reported without credentials.
**Gate:** every cell run or explicitly skipped with the reason; the targets
above met or the shortfall explained with the measured cause; raw JSON and
scripts committed; request counts present. **Not to touch:** any crate.

---

## Spec gaps for the lead

Where DESIGN, the ADRs and the frozen references are silent, ambiguous or
contradictory for phase 2. Each has a recommendation; the milestone text
carries the maintainer's decision of 2026-12-06. "Where" names the
milestone that waits.

| # | gap | where | recommended resolution |
|---|---|---|---|
| G1 | **What `T` and `B` mean once a backend exists.** Phase 1 already cuts local FULLs on `T`, `B` and ring pressure (ADR-33 bounded cuts), often far more often than every 30 s. DESIGN §8.2 says "a FULL commit is cut every `T`/`B`" in async mode. A skipped FULL is impossible: `commit_seq` is contiguous and `parent_hash` links every commit, and a "folded" FULL would be a different object from the local one (breaking "uploads verbatim") | M7, M8 | Local cutting stays exactly as in phase 1. **Publication carries every local FULL, in order, none skipped**; `T`/`B` bound how much is *unpublished*, through `B_max`, not how often a commit is made. State this in DESIGN §8.2 |
| G2 | **`B_max`: default, definition, behaviour.** DESIGN names it and gives no default; "writes stall" vs ADR-32's paced band | M7, M8 | `unsynced_bytes` = journal bytes admitted after the authority tip's cut. Default `B_max` = 4 × `B` = **4 GiB** (a disk bound, not RAM). Paced band 0.75-1.0 × `B_max` at the drain rate of the last four publications, hard **stall** at `B_max` (no ENOSPC, no timeout: it is a promise), the status says why; alert on RPO age |
| G3 | **When is the rollback floor raised with a backend?** | M8, M2 (I9) | **Required, decided 2026-12-06 (maintainer, Q4):** with a backend the floor is the highest commit this host has verified **on the authority** (verified pre-EPOCH tip; own EPOCH once confirmed in bucket and local; each own commit at P5); floor and `max_epoch` raised together; no `AtCommit` mode with a backend; without a backend C7 as today (FZ6) |
| G4 | **A returning host's floor below the bucket's `chain_floor`** (A-B-A churn makes the ADR-31 walk impossible) | M5, M13, M14 | **Decided 2026-12-06 (maintainer, Q5):** a notice only when the commit at the tip's `chain_floor` carries an epoch above `pins.max_epoch`; otherwise `ForkUnverifiable`; a missing link at or above `chain_floor` stays refused (FZ8) |
| G5 | **Local GC against unpublished commits.** | M7, M8 | `PinKind::Unpublished` roots for every local commit above the floor at open (derived from `state/pins`, never from `state/sync`), consumed by `lunix-gc` and by `lunix-index`'s merge retire; dropped only at P5 after confirm. Bounded by `B_max` |
| G6 | **Lease constants.** G6b: restart of the same host | M6 | `ttl` 90 s, `renew` 30 s, `skew_allowance` 10 s, `fence_grace` 30 s; validity from the **send time** of the last renewal on the monotonic clock (atomic `valid_until`). G6b needs a local proof (`state/lease-own {epoch, body digest}` written before each lease CAS), not `owner.host` |
| G7 | **Clocks.** | M6 | Others compare `deadline` with their wall clock plus the allowance; the owner uses the monotonic clock. Doctor fails at the allowance (10 s); renewals read the `Date` header and alarm above it. After the clock-free delete rule skew costs liveness only |
| G8 | **No conditional DELETE.** | M14 | **Replaced** (Fable): safety is clock-free: delete eligibility fixed by the owner's own roots (subset argument), no resurrection across epochs (a dedup hit on an earlier-epoch segment is a miss until a mark of the current tenure finds it live), no remote delete before the own EPOCH is confirmed. The time fence stays as depth only. FZ9 |
| G9 | **Orphans across epochs and the high-water mark.** | M14 | Earlier-epoch ids named by no root are orphans, collected by the normal path, **never before the own EPOCH is confirmed**; the age test is optional; current-epoch ids above the mark stay protected |
| G10 | **Remote grace.** | M14 | 240 s, never shortened by pressure; now protects **readers only** (decided 2026-12-06, Q10) |
| G11 | **GC's footer pass over evicted segments and after import.** | M10, M12, M14 | Footer sidecars in `cache/foot/<seg>` (not `segments/`); a missing sidecar is fetched by ranged GET, authenticated (R3) and persisted; an unobtainable footer **stops the mark**; a bucket-fetched index run counts for the delete-time invariant only after the authenticated footer shows the id (FZ4) |
| G12 | **`gc/<pass>` numbering across owners.** "`pass` is one above the highest `gc/` object present" (gc.md) counts only the local directory; after an import or an owner change the local directory is empty and a new `gc/<pass>` collides with the previous owner's object (create-only 412) | M7, M14 | `pass` = max(local, the bucket's highest `gc/` key, found by one LIST of `gc/` at attach) + 1. No byte changes; gc.md rule change (FZ5) |
| G13 | **The newest CONFIG may fall below `chain_floor`**, in the bucket **and locally** | M8, M13, M14 | Never deleted by either commit store (local `CommitStore::delete` and the bucket); tip discovery tolerates holes below `chain_floor` (FZ7, FZ11) |
| G14 | **Moving a volume needs key material the bucket does not hold.** A default integrity volume's key-file slot (`integrity.key`) is local; its slot is in the bucket's keyring but the key is not. `volume import` on another host (or after "destroy local") needs the key file or a passphrase slot. G14b: where credentials of backend ids live (ADR-24 item 5) | M9, M13, M16 | `backend add` prints a notice for a key-file-only volume; `import` takes `--key-file` or `--passphrase`; `lunixd.toml [backend.<id>]` (profile/endpoint/env prefix) holds credential *references* only; no new file kind (no FZ) |
| G15 | **What "fsck clean" means for a cache volume and a bucket** (evicted segments, objects that exist only remotely) | M15 | As specified in M15: sidecar or inventory makes absence legitimate; the bucket mode is the check for the bucket; both exit 0 for the exit gate |
| G16 | **A remote read that never succeeds.** Sync mode retries forever; async reads have no stated bound | M10 | Retry within `read_timeout_ms` (default 10 s, in volume.json already), then EIO for that read; the device stays up; a counter and the status say why. A `NotFound` of an object the verified chain names is `Corrupt`, not retried |
| G17 | **Is `backend add` live or offline?** | M9 | Attached volumes only in phase 2 (it is a live transition, ADR-26); a detached volume is attached first |
| G18 | **State of the first backend in the first CONFIG.** ADR-24's lifecycle starts at `Joining` | M9 | The first (authority) backend is written `InSync` in one CONFIG at the end of the initial sync; `Joining`/`CatchingUp` are mirror states (phase 5) |
| G19 | **Doctor thresholds and budgets** | M4 | skew > 5 s warn, > 10 s (the allowance) fail; ≤ 400 requests and 64 MiB per default run; `--thorough` = the P0.10 caps |
| G20 | **Integrity mode's "no read-back after writes" against the CAS read-back.** `objcas::put_conditional` reads the object back after an ambiguous result | M3 | Allowed and required for `lease`, `commits/*` and `keyring` (an ownership decision on bytes, no verification of data); forbidden for every data object |
| G21 | **Hedging scope and parameters** (ADR/DESIGN: "EWMA p95, 5 % budget") | M3 | GET and ranged GET of class `Demand` only; `hedge_min` 20 ms; budget a token bucket of 0.05 per request; never PUT, DELETE or conditional requests |
| G22 | **Index runs in the bucket.** | M3, M7, M8 | Multipart above 32 MiB with conditional complete where doctor found it, plain as fallback; the `Unpublished` pin reaches the merge retire step; import fetches runs lazily with GC held off until complete |
| G23 | **Tier after `backend add`.** §13.3 step 7 enables eviction; the topology table allows `store` | M9, M12 | Default `cache` with eviction on; `--keep-store` keeps a full replica; `cache → store` is phase 5 |
| G24 | **`mode`, `local`, `durability` commands in phase 2** | M16 | Only `async` and `local` (local only before a backend exists; `async → local` with a backend is "remove the last backend", phase 5). `sync`, `write-through`, `local none` are `Unsupported`, naming phase 3 |
| G25 | **Slab key.** §10.1 keys the cache slab by the 16-byte `id_prefix`; the `SegmentStore` iface passes a `Hint` | M10 | Key by hint (immutable, exact); R1 still compares header id with the expectation. Costs duplicate entries for one chunk in two segments |
| G26 | **Dedup against evicted or remote-only data.** A hit must be confirmed against the extent's id and tag (ADR-9: "an unconfirmed hit is a miss") | M10, M13 | A hit whose extent is not local or in the slab is a miss; destage never blocks on the bucket. The dedup ratio of a cache volume is lower than a store volume's and the report says so |
| G27 | **Epoch growth and ids.** Every attach bumps the epoch; `ObjId` epoch is 24 bits | M6, M8 | Typed refusal at 2^24 − 1; the ids of a new epoch are always above every older id (allocator rule `max(…, (epoch << 40) | 1)`) |
| G28 | **ADR-14 revisit.** "Phase 2 revisits the policy with segment-granular eviction and Lunix's own traces" gives no rule | M12 | The rule of M12 (keep S3-FIFO unless a candidate is 5 % better at two of three sizes and S3-FIFO fails one of its ADR-14 rules) |
| G29 | **Where the first attach's floor comes from on import.** | M13 | **Not at import** (Fable, decided 2026-12-06, Q8/FZ6): import holds no lease and the chain moves; the first attach records floor and `max_epoch` |
| G30 | **Bucket commit retention window.** | M14 | The same retained set from the same commit objects, taking the window from the owner's last **confirmed** published tip |

## FREEZE items

Phase 1 froze the formats; phase 2 **adds code, not migrations**. These are the
places where the plan needs a change or a new object body, a new reference
rule or a new local file kind. Each needed the maintainer's FREEZE sign-off
**before the milestone named starts**. **FZ1-FZ11 are signed as amended,
2026-12-06 (maintainer, Q8)**; FZ6, FZ8, FZ9 and FZ11 were required before M2
and M5.

| # | item | needed by | proposal | alternative if refused |
|---|---|---|---|---|
| FZ1 (signed) | **Body of `head`** (bucket object, advisory, "not defined here" in on-disk-formats §4.3) | M5 | UTF-8 `<commit_seq:016x>\n` (17 bytes), plain PUT, never trusted, tolerant parser | no `head`: tip discovery by LIST + probe only (costs one LIST per attach) |
| FZ2 (signed) | **`volume.json` keys** (unknown keys are rejected; precedent F1/F2): `commit.unsynced_max` (`B_max`, bytes, default 4 GiB), `tier` (`store`, `cache`; default `store` for a created volume, `cache` for an imported one), `lease.ttl_ms`. Everything else is daemon config in `lunixd.toml` (not frozen) | M8 | the three keys | `lunixd.toml` holds `B_max` and lease TTL per daemon (loses per-volume values); tier is derived from the CONFIG and the presence of `.foot` sidecars |
| FZ3 (signed) | **CONFIG `policy` body** (`policy_ver` "defined by phase 2/5") | M9 | phase 2 writes `policy_len = 0`: no body is defined; phase 5 defines it | none needed |
| FZ4 (signed) | **New local-only paths in the §22 table**: `state/sync` (publication hint), `state/backend-add` (operation journal), `cache/slab-<n>`, `cache/slab.idx`, `cache/inventory`, `state/gc/remote-scan` (timestamp), `state/lease-own` (SHOULD: local proof for reclaim), the aside location for diverged local commits (reconcile (d)), the intent fields of `state/backend-add`, and `cache/foot/<seg>` instead of `segments/<seg>.foot` (the id scan in `lunix-store` logs unknown names in `segments/`) | M7, M9, M10, M12 | list them as local-only, hints or journals that may be deleted and rebuilt | none: M12's eviction needs the sidecar (or GC needs a GET per segment, G11) |
| FZ5 (signed) | **gc.md rule:** `pass` allocation counts the bucket's `gc/` too (G12); remote delete lines reuse the existing evidence format | M7, M14 | as stated | ad-hoc epoch-prefixed pass numbers (changes the name rule) |
| FZ6 (signed) | **ADR-31 / on-disk-formats §20 rule:** with a backend the floor is the highest commit verified on the authority; floor and `max_epoch` raised together; no floor at import (G3, G29) | M2, M5, M8 | as stated | keep C7 and document the `Rollback` of a fenced host as an operator reset (`floor-resets.log`) |
| FZ7 (signed) | **§8.7 / gc.md rule:** the newest CONFIG at or below the tip is never deleted, in the bucket **and the local commit store** (G13) | M8, M14 | as stated | CONFIG repeated in each FULL's `heat?`-like field: a body change (not proposed) |
| FZ8 (signed) | **ADR-31 rule:** a floor below the tip's `chain_floor` is a notice only when the commit at `chain_floor` has an epoch above `pins.max_epoch`, else `ForkUnverifiable` (G4) | M2, M5 | as stated | keep `ForkUnverifiable` and keep commits down to the floor of every host that ever attached (impossible for the bucket to know) |
| FZ9 (signed, new) | on-disk-formats §17.3 "Dedup (writers)" and gc.md "Why a stale mark is safe": the cross-epoch dedup rule and "no remote delete before the own EPOCH is confirmed" | M2, M5, M14 | as stated | none: remote delete would rest on clocks |
| FZ10 (signed, new) | gc.md "What is kept": the authority window and `Unpublished` roots; index merge retire honours them | M7, M8, M14 | as stated | none |
| FZ11 (signed, new) | DESIGN §8.4 steps 2 and 6 and on-disk-formats §10.7: contiguity only inside the window; the backlog is published before the EPOCH | M2, M5, M8 | as stated | none |

An optional `config_seq` in FULL (a body change, so the newest CONFIG could be
hash-linked to the tip; Fable SHOULD 9) is **not taken**: see Q20; phase 5 can
decide with sign-off.

Everything else phase 2 writes uses frozen layouts unchanged: `lease` (§13),
EPOCH and CONFIG (§10.5), FULL (§10.2), `index/` runs (§17), `gc/<pass>`
(§16), `keyring` (§12), `volume` (§11). The ObjId epoch split is frozen.

## Questions for the maintainer

Short, each with the default the plan assumes until answered.

1. **Q1 (M1), decided 2026-12-06 (maintainer): copy and extend.** Copy objcas's `faulty.rs`/`scripted_http.rs` into `lunix-s3fault`
   (MPL header kept) or export them from replicix-core behind a `testing`
   feature? *Default: copy and extend; tell the Constellation session.*
2. **Q2 (M8).** `B_max` default 4 GiB, hard stall at the cap (G2)? *Default yes.*
3. **Q3 (M6).** Lease constants TTL 90 s / renew 30 s / skew allowance 10 s /
   `fence_grace` 30 s (G6)? *Default yes.*
4. **Q4 (M8, FZ6), decided 2026-12-06 (maintainer): yes.** Raise the rollback floor at publication when a backend
   exists (G3)? *Default yes.*
5. **Q5 (M5, FZ8), decided 2026-12-06 (maintainer): notice only with the epoch condition.** A floor below the bucket's `chain_floor` is a notice
   rather than `ForkUnverifiable` (G4)? *Default notice; `Refuse` selectable.*
6. **Q6 (M9).** `backend add` on attached volumes only (G17)? *Default yes.*
7. **Q7 (M9).** First CONFIG with the authority `InSync` (G18)? *Default yes.*
8. **Q8 (M0), decided 2026-12-06 (maintainer): FZ1-FZ8 as amended by the design review plus FZ9-FZ11 signed.** FZ1-FZ8 as proposed? *Default: sign FZ1-FZ4, FZ6, FZ7; FZ5 and
   FZ8 per Q5 and the gc.md text.*
9. **Q9 (M9, M12).** Eviction on by default after `backend add`, `--keep-store`
   to opt out, `cache → store` in phase 5 (G23)? *Default yes.*
10. **Q10 (M14).** `gc_remote_grace` = 240 s, not shortened by pressure (G10)?
    *Default yes.*
11. **Q11 (M14).** Keep the newest CONFIG below `chain_floor` (G13)? *Default yes.*
12. **Q12 (M18, M17), decided 2026-12-06 (maintainer): AWS S3 Standard and OVH only; credentials are requested at M17/M18.** Which provider cells and when: AWS S3 Standard (same
    region) and OVH, one session each, with the P0.10 caps? *Default: AWS and OVH
    in M18, AWS only for X1-D; no R2/GCS/B2 (no credentials).*
13. **Q13 (M3, M17).** MinIO from the same container image as P0.10 (a
    Chainguard build) or a binary on the host? *Default: the P0.10 image.*
14. **Q14 (M10).** A guest read on a miss retries for `read_timeout_ms` then
    EIO (G16)? *Default yes.*
15. **Q15 (M16).** `sync`, `write-through`, `local none`, `backend rm`,
    `cache → store`, mirrors: all `Unsupported` in phase 2 (G24)? *Default yes.*
16. **Q16 (M4).** `lunix doctor` runs in the CLI process with the caller's own
    credentials (no daemon needed)? *Default yes.*
17. **Q17 (M12).** The ADR-14 revisit rule of M12 (G28)? *Default as written.*
18. **Q18 (M13, reconcile), decided 2026-12-06 (maintainer): automatic set-aside
    with an audit line.** A host that returns with unpublished state after
    another owner: set aside automatically (§8.5 calls those writes lost), or
    refuse until an operator flag?
19. **Q19 (M5, M8, M16), decided 2026-12-06 (maintainer): publish the backlog,
    then the EPOCH, before the device starts** (attach time bounded by
    `B_max`), rather than starting at once with a local-first EPOCH.
20. **Q20 (FZ, optional).** `config_seq` in FULL now, or phase 5? *Default: not
    now (Fable SHOULD 9).* All other defaults of Q2, Q3, Q6, Q7, Q9-Q11, Q13-Q17
    were accepted 2026-12-06.

## Deferred items from phase 1 that this plan collects

| item (source) | milestone |
|---|---|
| R4 lease case: an old sealed lease below `max(chain epoch, pins.max_epoch)` is rejected (`p1-m11.md`) | M6 `stale_lease_replay_rejected`, M5 `pins_max_epoch_above_chain`, X2 F10 |
| `chain_floor` with non-FULL commits (`01-p1-m12a-review.md`, `p1-m12a.md`) | M8 item 3 |
| the floor after an attach-time EPOCH commit (on-disk-formats §20, `p1-m12a.md`) | M5 (`claim_epoch`), M8 item 4, M16 attach flow |
| fork window above the floor, through the bucket (`ForkUnverifiable`, `01-p1-m12a-review.md`) | M5 R4 |
| `pins.max_epoch` against the chain (`01-p1-m14-m13a-review.md` item 8); `chain_floor` below the expected value is an error (item 7) | M5, M15 |
| `--yes` and the `backend` command (`p1-m13a.md`, `warn.rs`) | M9 (library), M16 (CLI) |
| uploads-verbatim N9 rule: `gc/<pass>` evidence, commits sealed under bucket-relative names (`gc.md`, D9) | M7 P3 and P6; the pass-number collision G12 |
| index runs in the bucket under the same name (`DESIGN §6.1`) | M7, M13, G22 |
| phase 2 "reads again" the segment grace rule for remote objects (ADR-32 amendment, DESIGN §11) | M14 rules 3-4, G10 |
| S3-FIFO revisit with segment-granular eviction (ADR-14, DESIGN §22.4) | M12 |
| the memory/CPU of the daemon with a bucket (the p1 M12a memory gate was "mlocked buffers + 150 MiB" at 4 queues) | M16 reports the delta of the bucket runtime and slab index; the lead decides whether the gate wording changes |

## Out of scope

- DELTA commits, flush-group coalescing, `flush_timeout`, `sync` and
  `write-through` modes, the flush lane's DELTA discipline, S3-only volumes (the
  memfd write buffer and keeper), the bucket-resident index lookup, live
  local-tier changes (`none ↔ cache`): **phase 3**. The fault store and the
  client already carry the flush lane and the `Hold`/latency faults they will need.
- Snapshots, pins written by Lunix (`snapshots/`, `readers/`, `holds/`), time
  travel and `mount-at` (so `import --at-commit` is `Unsupported`), rollback,
  tiered retention, `gc --dry-run` space figures, `heat/`: **phase 4**.
- Mirrors and backfill, source selection across backends, authority transfer
  (TRANSFER is *read and refused* in phase 2, never written), `steal` as a
  DR from a mirror, mirror GC, hydration `cache → store`, removing the last
  backend, provider adapters (GCS generation preconditions, Tigris header),
  `migrate plan`, rollback anchors beyond the local floor: **phase 5**.
- Kubernetes (CSI, `LunixBackendSet`): phase 6. Mobility and `warm`: phase 7.
- Express One Zone, Cloudflare R2, GCS, B2 and other providers (no
  credentials; their doctor verdicts are a phase 8 matrix).
- Fuzz harnesses (phase 8); power-cut emulation (`dm-flakey`) stays phase 8.
- A bucket-side notary, KMS slots, FIPS sealing, `lunix upgrade`, packaging.

## Report format

Follow CONVENTIONS "Reporting back" and the phase 1 plan's report format, with
these differences. Each milestone's report (`docs/plans/v1/reports/p2-<name>.md`,
also the final message, **under 300 words in the message**, the file may be
longer) has:

1. **Header:** milestone, branch, final and base commit ids, date, kernel as
   `7.0.0`, CPU count (no host name, address, user or path), tool versions
   (rustc, fio, MinIO), whether root was used, which backends the tests ran
   against (fault store, MinIO, a named provider) and which cells were skipped
   for lack of credentials.
2. **Gates:** a table of every gate item: the reproducing command through
   `tools/remote.sh`, the rule restated, the measured value, pass or fail;
   request counts and bytes for every bucket-facing cell (no pricing).
3. **Decisions taken** where the plan was silent (each answers or adds to a
   gap), **Requests to the lead** (iface additions with exact diffs), **Spec
   gaps found** beyond G1-G30, **FREEZE items found** beyond FZ1-FZ8,
   **rust-skills (digest) conflicts**, **Skipped or not run**, **Deferred**.
4. **Crash points added** (names), **new local-only files** (for FZ4) and the
   **remote disk use**.
5. For the durability milestones: the **Fable design-review outcome** the lead
   attached, and which of its findings the code addresses, one line each.
