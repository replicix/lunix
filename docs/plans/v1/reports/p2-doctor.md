# Report: p2 M4 `doctor` (`lunix doctor s3://...`)

## Header

- Milestone: M4 `doctor`. Branch `p2/doctor`, base `1868fc0a` (M3 merged). Final commit: the one that adds this report.
- Date 2026-12-07. Kernel 7.0.0. Builds with `-j 4`, no CPU pinning, no root, no fio.
- Tools: rustc 1.98.1, MinIO RELEASE.2026-11-23T00-10-37Z (the shared test container of the host, loopback), `object_store` 0.14.1,
  replicix-core at `6fb59d2` (unchanged), `reqwest` 0.13.5 (the copy `object_store` already resolves), `hmac` 0.13.0, `sha2` 0.11.0.
- Backends the tests ran against: the fault store (`FaultyStore` over `InMemory`, all six presets) and the shared MinIO
  (an unversioned and a versioned bucket, 127.0.0.1 only; the credentials file is read on the host and never printed).
- Provider cells (AWS S3 Standard, OVH Object Storage): **skipped: no credentials**. The two ignored tests in
  `tests/doctor_providers.rs` read `LUNIX_S3_<AWS|OVH>_*`, print `skipped: no credentials` without them and pass; no
  credential was available, none was written anywhere. The table of those two cells is therefore **not in this report**.
- Not applicable on MinIO and recorded as such: the 409 `ConditionalRequestConflict` (MinIO never sends it). The doctor
  reports "409 not observed" as information; the 409 path is exercised by the fault store's `AwsLike` and `OvhLike` presets.

## What was built

`crates/lunix-s3/src/doctor/` (about 2 300 lines with its unit tests), `crates/lunix-cli/src/doctor.rs`, three test files.

| file | contents |
|---|---|
| `doctor/mod.rs` | `Target` (store, backend prefix, optional signed side, local clock), `Target::open(spec, creds, clock)` (the real client, built as `AsyncBackend::open` builds it), `run(&Target, &Options) -> Report` (never fails: what cannot run is a check and the verdict `CannotRun`), `run_blocking` (own runtime, for the CLI) |
| `doctor/probes.rs` | the plan of a run and every probe, in order: preflight, CAS probes, race rounds, reads and listings, multipart, skew, latency, parallel transfer, cleanup |
| `doctor/meter.rs` | `Budget`, `Meter` and `Metered`, an `ObjectStore` wrapper that admits every request against the budget and refuses one that does not fit |
| `doctor/raw.rs` | `RawProbe` (the part `object_store` cannot express) and `RawS3`, hand-signed SigV4 over reqwest: the bucket's `Date` header, a conditional `CompleteMultipartUpload`, `ListMultipartUploads`, abort |
| `doctor/report.rs` | `Check`, `Status`, `Verdict`, `Report` (table, JSON, exit code) |
| `lunix-cli/src/doctor.rs` | `DoctorArgs` (`URL`, `--json`, `--thorough`, `--id`) and `run_doctor` (see Requests to the lead: not wired into `cli.rs`) |
| `tests/doctor_presets.rs`, `doctor_minio.rs`, `doctor_providers.rs` | the gate tests (below) |

What a run does, in order (everything under `<backend prefix>/lunix-doctor/<run-id>/`, through a `PrefixStore`, so the
`.preflight/` and `.doctor/` keys of `objcas` land there too):

1. `objcas::preflight` (write, read, list, create-if-absent, `If-Match`, delete). A 501 on create-if-absent marks the bucket **mirror-only**.
2. `objcas::probe_cas_semantics` (create over an existing key 412; `If-Match` stale 412 and missing key; 8-way create and 8-way swap, one winner), plus the versioning state read from the probe PUT.
3. Race rounds, 8 racers, a 409 answered by sending the same attempt again (as the client does, at most 6 times): a create race and an `If-Match` swap race per round, exactly one winner per round, every loser a 412 (or a retried 409), and **torn-read checks** (one GET during every swap round, one after it that must be the winner's body, bodies are one repeated byte).
4. Ranged GET (3 ranges), read-your-write by GET, read-your-write by LIST and LIST after PUT (size matches).
5. Multipart: create, part, abort (no object appears); create, part, complete (object equals the part); the conditional complete (below).
6. Clock skew: median of 5 samples of the bucket's `Date` header against the local clock around the request. Above 5 s a warning, above 10 s a failure.
7. Latency and throughput per size (concurrency 1) and one parallel transfer.
8. Cleanup: aborts every open upload under the run's directory (hand-signed `ListMultipartUploads`), deletes every object under it, lists again; anything left is a warning.

Verdict and exit code: `Authority` 0; `AuthorityWithWarnings` 1 (a warning: an unknown answer, skew above 5 s, skew or the conditional complete not measurable, a cleanup leftover); `MirrorOnly` (plain reads and writes work, create-if-absent answers 501), `NotCapable` (any failed requirement) and `CannotRun` (a write that fails, a budget that ran out, a phase that timed out) all 2.

## Decisions taken (where the plan was silent or an interface differs)

1. **The default run is smaller than the full sweep.** The plan says "5 samples at each of 4 KiB..16 MiB, plus 8 x 16 MiB" and "20 and 100 rounds", and also "at most 400 requests and 64 MiB per default run". They cannot both hold (16 MiB x 5 x 2 alone is 160 MiB). The default run: create race 5 rounds, swap race 8 rounds, sizes 4 KiB, 64 KiB, 1 MiB x 5 samples and 4 MiB x 3, parallel 8 x 1 MiB, no 16 MiB. `--thorough` is the P0.10 sweep: 20 create and 100 swap rounds, all five sizes x 5, parallel 8 x 16 MiB, caps 10 000 requests and 3 GB. The rounds were sized by the worst case, not by MinIO: the fault store's `AwsLike` preset (every loser of a swap answers 409 and retries once) takes 328 requests, MinIO takes 273, so a provider that does send 409s keeps about 70 requests of slack. Bytes are 53.7 MB of the 64 MiB (67.1 MB).
2. **Fail closed on the budget.** `Metered` refuses a request that does not fit, 40 requests are held back for the cleanup, and a run that was refused anything ends `CannotRun` (exit 2), never "capable". A hand-signed request is counted by the caller. Test `a_spent_budget_ends_in_cannot_run_and_still_cleans_up`.
3. **Mirror-only is a verdict of its own** (exit 2): the B2-like answer (501 on `If-None-Match`) is told apart from a bucket that ignores the header (`NoConditional`: not capable, the probe named). The plan's name `b2_like_is_mirror_only_not_authority` asked for the first.
4. **The conditional `CompleteMultipartUpload` is information only** (lead decision 1): it is sent hand-signed (create, one 1 KiB part, complete with `If-None-Match: *` onto an absent key, then onto the key that now exists; an upload whose complete failed is aborted) and reported as supported (200 then 412), accepted but not enforced (200 then 200), or not supported (the statuses). It never changes the verdict. With the AWS credential chain and no static credentials there is no signed client (the key is not available from `object_store`): the check is `skipped` and so is the skew.
5. **Skew not measured is a warning**, not a pass: without the signed client (chain credentials) the `Date` header cannot be read and the run says so (exit 1). The 1 s resolution of the header is centred (+500 ms) and the local time is the midpoint of the request.
6. **409 is information** (lead decision 2): "N answers of 409 observed and retried" or "409 not observed on this bucket (not a failure ...)". Never a failure.
7. **The single DELETE is not inferred** (lead decision 4): the doctor's only use of delete is cleanup, and its `delete object (DELETE)` line is the preflight's, which on the real client is the bulk `POST /?delete` that answers 200 for a missing key. No check claims anything about a single DELETE or about `AlreadyGone`.
8. **Versioning** is read from the probe PUT (`objcas`), as an information line. A versioned bucket is an authority exactly when its concurrent probes pass (ADR-2); the line says so and that deletes leave noncurrent versions. The versioned MinIO bucket therefore ends with empty *current* listings and keeps old versions (below).
9. **Named constants are the plan's or P0.10's**: skew 5 s / 10 s and 5 samples (G19), 8 racers and 6 retries of an attempt answered 409 (P0.10's behaviour; the retry bound is the one number the plan does not give), the race body 4 KiB, the phase timeouts (5 minutes, 30 with `--thorough`: every network wait needs a bound), and the 40-request cleanup reserve.
10. **Credentials of the CLI** come from `LUNIX_S3_<ID>_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY` and `_SESSION_TOKEN` (`--id`, default `DOCTOR`), else the AWS chain. The provider-cell tests use the plan's scheme `LUNIX_S3_<NAME>_*`. No credential is printed, logged or put in an error: `RawS3` has a redacting `Debug` and builds its errors from fixed text, `without_url()` and status codes only.
11. **Dependencies** (lead decision 1): `reqwest =0.13.5` (`default-features = false`, `rustls`), `hmac` and `sha2` from the workspace, used only under `src/doctor/`. `Cargo.lock` gained three lines (the `lunix-s3` entry lists `hmac`, `reqwest`, `sha2`); no package was added or changed. The `Cargo.toml` edit and the lock are two commits (`check-ownership` allows a `Cargo.lock` commit only when it touches nothing else).
12. **`tools/ownership.toml`: 3 added lines, 0 removed** (lead decision 5). The `[doctor]` block's own line is untouched; a second `paths = [...]` line (and two comment lines) adds `crates/lunix-s3/tests/doctor_*.rs` and `crates/lunix-s3/Cargo.toml`. `check-ownership.sh` reads every `paths` line of a block; a TOML parser would reject the repeated key, and none reads this file.
13. **What the fault-store tests approximate.** `FakeRaw` (in `doctor_presets.rs`) plays the signed side through the fault store: its clock is a `ManualClock` the test moves, its conditional complete is `begin_multipart(.., IfNoneMatch)`. The signed requests themselves ran for real only against MinIO (`doctor_minio.rs`, where the skew, the conditional complete and the open-upload listing are the real HTTP ones). `raw.rs` has unit tests of the SigV4 pieces (HMAC against RFC 4231 case 1, the date stamp and the HTTP date parser).

## Gates

Reproduced with `tools/remote.sh` (`LUNIX_M=doctor`). Every doctor test ran in debug and in `--release` with the same results (13 tests plus the 2 provider cells that print `skipped: no credentials`). The MinIO cells ran `cargo test -p lunix-s3 --test doctor_minio -- --ignored` with `LUNIX_S3_TEST_*` set on the host from its credentials file (never printed).

| gate item | command | rule | measured | result |
|---|---|---|---|---|
| presets behave as named | `--test doctor_presets` (11 tests) | the six named tests plus the extras below pass | 11 of 11 | pass |
| `aws_like_passes_with_409s` | same | exit 0, one winner in all 5 + 8 rounds, 409s observed | verdict authority-capable, exit 0; 8/8 swap rounds with exactly one winner, 56 losers lost and 56 answers of 409 retried | pass |
| `no_conditional_fails_naming_the_probe` | same | exit 2, the probe named | `create-if-absent (If-None-Match)` and `cas: create over an existing key` fail ("success (If-None-Match ignored)"), 8 winners in both concurrent probes; verdict not capable | pass |
| `versioned_non_atomic_fails` | same | exit 2 | `cas: concurrent swaps from one etag` fails, 8 won; not capable | pass |
| `b2_like_is_mirror_only_not_authority` | same | exit 2, mirror-only | create-if-absent 501; plain write, read and list pass; the conditional complete reported "not supported"; verdict mirror-only | pass |
| `skewed_clock_warns_then_fails` | same | 4 s clean, 6 s warns (exit 1), +11 s and -11 s fail (exit 2) | as stated, median read back as 4 000 ms | pass |
| `cleans_up_its_prefix_and_multiparts` | same, all six presets | the bucket holds only a neighbour's object afterwards; zero open uploads; no cleanup complaint | 6 of 6: the one neighbour key, `open_uploads()` empty | pass |
| `request_budget_respected` | same, all six presets | <= 400 requests and <= 64 MiB on the bucket's own counters; the meter never counts fewer than the bucket | MinioLike 272, AwsLike 328, OvhLike 328, NoConditional 131, VersionedNonAtomic 131, B2Like 104 requests; at most 53.9 MB | pass |
| `a_spent_budget_ends_in_cannot_run_and_still_cleans_up` | same (60-request budget) | exit 2, <= 60 requests, bucket empty, no open upload | `CannotRun`, bucket empty | pass |
| MinIO unversioned bucket | `--test doctor_minio -- --ignored` | exit 0; nothing left (current objects, open uploads) | authority-capable, exit 0, 273 requests, 53.7 MB; skew 253 ms; swaps 8/8, creates 5/5 | pass |
| MinIO versioned bucket | same | exit 0 | authority-capable, exit 0, 273 requests; versioning "enabled (version ids returned)"; skew -23 ms | pass |
| MinIO `--thorough` (extra) | `doctor_thorough_passes_on_minio` | exit 0 within the P0.10 caps | exit 0; 20/20 create and 100/100 swap rounds, 700 losers all 412, 0 torn of 200 reads; 1 527 requests, 494.5 MB | pass |
| provider cells AWS and OVH | `--test doctor_providers -- --ignored` | one run each, expected exit 0 | **skipped: no credentials** | not run |
| `cargo fmt`, clippy `-D warnings` | inside `tools/ci.sh` | clean | clean (all targets, workspace) | pass |
| `tools/ci.sh` | `tools/remote.sh run-detached ci.log bash tools/ci.sh` | green | "ci: all green": 2 851 tests passed, 0 failed, 42 ignored (4 of them are the doctor's MinIO and provider cells) | pass |
| `check-features` | inside `ci.sh` | ok | `check-features: ok` | pass |
| `check-ownership` | inside `ci.sh` | ok | `check-ownership: doctor ok` | pass |

### What a pass looks like (the table of the MinIO run, unversioned bucket, default run)

| size | n | PUT ms (p50) | GET ms (p50) | PUT MiB/s | GET MiB/s |
|---|---|---|---|---|---|
| 4 KiB | 5 | 6.8 | 0.2 | 0.6 | 17.2 |
| 64 KiB | 5 | 7.8 | 0.3 | 8.0 | 220.6 |
| 1 MiB | 5 | 15.8 | 0.9 | 63.5 | 1 102.6 |
| 4 MiB | 3 | 25.3 | 1.7 | 157.8 | 2 298.5 |
| parallel 8 x 1 MiB | | | | 226.3 | 2 203.7 |

(Loopback, a debug build on a shared host: these numbers show that the measurement works, they say nothing about a provider. `--thorough` adds 16 MiB at 284.7 PUT and 2 901.5 GET MiB/s and 8 x 16 MiB at 755.9 and 3 221.1.)

### Requests and bytes (MinIO, default run)

273 requests and 53.7 MB (51.2 MiB) moved, about 25 MiB each way, in the unversioned and in the versioned bucket alike; the
fault-store presets' counts are in the gate table. A swap round is 12 requests on MinIO (base write, 8 racers, 2 reads, a
delete) and a create round 9.

## Findings

1. **The plan's budget and its sweep contradict each other** (Decision 1). The reduced default run is the conservative reading; the lead may prefer the other cut (fewer rounds and the 16 MiB sample, say). The numbers to move are the constants in `Plan::new`.
2. **A 409 costs a request.** The fault store's `AwsLike` answers every loser of a swap with 409, so a swap round costs 19 requests there against 12 on MinIO; the real provider rate measured in P0.10 (3.7 retries per round) lies between. A default run on AWS should come to about 300 requests. Measured only on the fault store; the AWS and OVH cells will say.
3. **A versioned bucket cannot be cleaned to nothing by the client.** `DELETE` of a current object on a versioned bucket adds a delete marker and keeps the version, so the doctor leaves noncurrent versions behind (the shared versioned bucket grew by the objects of these runs). The doctor's own gate (empty current listing, no open upload) holds; the versions go with the bucket's lifecycle rule, which is also what the plan assumes for GC.
4. **`objcas`' probes write `.doctor/<uuid>/` at the root of the store they get**; the `PrefixStore` puts them under the run directory, which is why the cleanup is one listing and one delete per key.
5. **The raw status of a complete can hide in a 200 body** (S3's `<Error>` in `CompleteMultipartUpload`); `RawS3` reads it as a 500.

## Deviations from the plan text

- The default run uses 5 create and 8 swap rounds, no 16 MiB object and 3 samples at 4 MiB (Decision 1); the plan's "20 and 100 rounds" and the 16 MiB sweep are `--thorough`.
- `lunix doctor` is **not reachable from the `lunix` binary yet**: the plan makes the dispatch line in `cli.rs` M16's, and `lib.rs` and the crate's `Cargo.toml` are in no M4 path (Requests to the lead).

## Requests to the lead

1. **For M16** (the `lunix doctor` wiring), exactly these lines, none of which M4 may touch: `pub mod doctor;` in `crates/lunix-cli/src/lib.rs`; `lunix-s3.workspace = true` in `crates/lunix-cli/Cargo.toml`; in `cli.rs` a `Command::Doctor(DoctorArgs)` variant (`use crate::doctor::DoctorArgs;`, doc line "Probe a bucket: may it be an authority?"), and in `cmd.rs` the arm `Command::Doctor(a) => return run_doctor(&a)` as `Fsck` does (it returns the process exit code itself: 0, 1 or 2). I compiled and tested `doctor.rs` (clippy `-D warnings`, 2 unit tests: an address that does not parse is refused before any request, half a credential pair is refused) with exactly that wiring applied temporarily and then removed; it is not in the commits, so the CI of this branch does not compile the file. `lunix-cli` needs no `tokio` dependency (`run_blocking` owns its runtime).
2. **Provider cells**: when credentials exist, run `cargo test -p lunix-s3 --test doctor_providers -- --ignored --nocapture` with `LUNIX_S3_AWS_*` / `LUNIX_S3_OVH_*` set (bucket, region, endpoint for OVH, `PATH_STYLE`, key id, secret, token); each cell writes under `lunix-p2-doctor-<cell>/` and prints the table for this report.
3. Ownership: the doctor's block now has two `paths` lines (Decision 12). If the lead wants one line, the merge can fold them.

## Spec gaps found

- The plan lists the 400-request and 64 MiB budget and the full sweep in the same section (Findings 1).
- It does not say which statuses of the conditional complete count as "supported" (Decision 4), nor whether an unmeasurable skew (chain credentials) is a pass or a warning (Decision 5).
- G19 names no round count for the default run.

## FREEZE items found

None. The doctor writes no byte layout, `volume.json` key or path of the volume format; its keys are `lunix-doctor/<run-id>/...` under the backend prefix and are removed.

## rust-skills (digest) conflicts

None that change behaviour. Notes: `Report::table` writes with `let _ = writeln!(String, ...)` (a `String` cannot fail); `run_doctor_to` ignores a failed write of its error message to a closed stderr, as `fsck` does; the byte, millisecond and rate conversions use `u32::try_from` and `f64::from`, no `as`; `hex` uses `expect("a nibble is below 16")` for an invariant.

## Skipped or not run

The two provider cells (no credentials). No root run, no fio. The doctor was not run through the `lunix` binary (not wired, Requests 1); `run_blocking` and `Target::open` are what the binary will call, and `Target::open` was exercised by the MinIO tests.

## Deferred

A signed client for the AWS credential chain (so that skew and the conditional complete are probed without static credentials); `ListObjectVersions` cleanup of noncurrent versions on a versioned bucket; paging of `ListMultipartUploads` beyond one page (a truncated page is an error today); `--json` golden-file test of the report shape.

## Crash points added

None (a probe is not a durable protocol step).

## New local-only files

None. The run writes only under `lunix-doctor/<run-id>/` of the bucket and removes it.

## Remote disk use

The `doctor` directory held a debug target of about 37 GiB while `tools/ci.sh` ran; its `target/` is removed after this report. The shared versioned MinIO bucket now also holds the noncurrent versions of the doctor's runs (about 27 MiB per default run, the bytes uploaded: every overwrite of a size key is a version; one run so far; Findings 3).
