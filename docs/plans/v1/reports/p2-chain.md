# Report: p2 M5 `chain` (the commit chain on the bucket)

## Header

- Milestone M5 `chain`, branch `p2/chain`, base `db3aafbb` (main at M4). Final commit: the one that adds this report.
- Date 2026-12-07. Kernel 7.0.0, rustc 1.98.1, builds `-j 4` on the shared remote host, one builder at a time.
- Backends the tests ran against: the fault store (`FaultyStore` over `InMemory`, default preset) through the real blocking
  `lunix_s3::Backend`. No MinIO and no provider cell belongs to M5 (the chain tests need only the create-only and read
  semantics the fault store models); nothing was skipped for lack of credentials.
- Folded in before coding: the Fable design review (6 MUST, 8 SHOULD, rulings on Q3-Q10) and the maintainer's M1 decision
  (option a, EPOCH claim nonce, FREEZE signed off 2026-12-07). Fable and Opus review of the diff follow this report.

## What is built

`crates/lunix-sync/src/chain/` (blocking code on `Backend`; control threads only):

| module | contents |
|---|---|
| `remote` | `RemoteCommitStore`: read-only `CommitStore` over `commits/` (`put`, `delete`, `set_aside` are `Refused`), positive-only read cache, paged LIST that ignores keys that are not 16 lowercase hex digits |
| `head` | `parse_head` (tolerant), `head_body`, `publish_head` (bulk lane, plain PUT, best effort; FZ1 body `<seq:016x>\n`) |
| `tip` | `find_tip`: hint, LIST, HEAD probe forward (`PROBE_MAX` 1 024 consecutive finds) |
| `verify` | `verify_tip`, `discover_and_verify` (one rediscovery when the tip vanishes), `refresh` (S1), `Verified` |
| `r4` | `check_floor`, `check_epoch_pin`, `attach_checks`, `raise_pins`, `FloorOutcome::FloorBelowRetained` |
| `claim` | `EpochClaim`, `Claimed` (`#[must_use]`), `EpochConfirmed` token, `ClaimError`, `ClaimPoints` hooks |

Outside the module (ownership additions in the `chain` block of `tools/ownership.toml`, additions only, 0 lines removed):

- `lunix_iface::chain` (`hash_at_floor`, `FloorCause`, `Link`): the pure R4 walk over a `CommitStore`, next to the existing
  `CommitCodec::verify_chain`. The plan says `lunix_store::chain`; the engine has no `lunix-store` dependency, so the iface is
  the one place all three callers already see, and `lunix-sync/Cargo.toml` and `Cargo.lock` stay untouched.
  Call sites switched (the two the reuse note names): `lunix-engine/src/recover.rs::check_floor_on_path` and
  `lunix-fsck/src/chain.rs::fork_walk`.
- `VolumeDir::raise_floor_and_epoch(floor, max_epoch)`: one durable write of `state/pins`; implemented in `lunix-store`, the
  testkit `MemStore` and the iface trivial fixture, with one contract test (Q10, S2).
- **FREEZE: signed off 2026-12-07 (EPOCH claim nonce).** `EpochCommit.claim_nonce: [u8; 16]` at body offset 80, before
  `authority` (which moves to 96); `on-disk-formats.md` section 10.5, the `06-commit-epoch*` goldens and `f06_commit.rs`
  updated. No compatibility shim, no version bump, no old-format reader (WIP rule). Own commit `bc075613`.

Commits, in order: `1ea97416` `raise_floor_and_epoch`; `38e99850` `hash_at_floor` and the two call sites with their tests;
`bc075613` the nonce; `8bf037c6` remote, head, tip; `60c6f50d` verify and the proptest; `4aee2a0c` R4; `c8f08860` the claim
and its crash, F8 and race tests. (The `chain` module's `mod.rs` arrives in `8bf037c6` and names modules the next commits
add, so the intermediate commits do not build alone; the last one does.) The report is the final commit.

## Decisions taken

1. **The walk returns causes; each site keeps its mapping (M2).** `FloorCause::{Missing, Unreadable, BadCommit, BadLink,
   BadGenesis}` and `is_evidence()`. Engine: `Missing` is `ForkUnverifiable` (override applies), evidence is `Fork`, a failed
   reader is `Store`, genesis checked. fsck: every cause is `FORK_UNVERIFIABLE` in its phase 1 words, only a hash mismatch is
   `FORK`, no genesis check. Bucket: `r4.rs` adds the G4 epoch condition on `Missing` only.
2. **Evidence only from `Auth` and `Corrupt` (M3).** A 403, a 5xx, `Unsupported` or the façade's refusal is
   `ChainError::Store`, never `Fork`, `Unauthenticated` or `ChainBroken`; a transient GET after a 412 is `Ambiguous`.
3. **The hint is decided by its slot (M4).** With a hint: LIST from `commit(h-1)`; if slot `h` is not listed, HEAD
   `commit(h)`; only a 404 sends discovery to the full LIST. An empty full LIST probes slot 0 before `NoCommits`.
4. **`EpochConfirmed{volume, epoch}` (M5)**: private fields, `check(volume, &dyn AuthorityState)` (volume and epoch equal,
   `Live` or `Fencing`), minted only after `install` returned `Ok`, never on `adopt`. `compile_fail` doc test.
5. **Claim bytes.** The first seal of a slot is kept in `EpochClaim`; every retry of the PUT carries it; every PUT attempt is a
   round (max 16, never reset by `NeedsReconcile`); after `Ambiguous` the next call must take the same tip (debug assert).
   `max_epoch` is raised only by `Claimed::raise_pins`, together with the floor (S8).
6. **Rulings Q3-Q10:** `EpochExhausted` at lease epoch `>= 2^24 - 1`; fixed `PROBE_MAX`; TRANSFER and DELTA refused anywhere in
   `[chain_floor .. tip]`, never read below; `COMMIT_GET_CAP` = 4 MiB + 64; stray keys under `commits/` ignored with one
   warning per LIST; a same-epoch occupant with other bytes is `Fenced{observed_epoch == ours}`.
7. **M1 (maintainer, option a).** Every seal of an EPOCH carries a fresh 16-byte nonce from the OS CSPRNG, kept with the first
   bytes across retries, so byte equality of the occupant proves the claimant's own write in all three modes.
   `claim_epoch_same_epoch_rival_identical_bytes` (un-ignored) passes in all three modes; the nonce is drawn by the engine's
   `seal` (M9 owns that code; the fake engine of the tests draws it from `/dev/urandom`).

## Gates

`tools/ci.sh` on the final tree: **`ci: all green`**, 2 950 tests passed, 0 failed, 51 ignored (the ignored are phase 1 and
provider cells, none in M5); `check-features: ok`; `check-ownership: chain ok (37 changed paths)`; fmt and clippy
`-D warnings` clean (workspace, all targets). Phase 1 engine and fsck suites ran unchanged and green.
Several ci attempts stopped on timing-sensitive phase 1 tests while the shared host ran at a load average of 24 on 16 CPUs (`lunix-cli/tests/fsck_key.rs` "busy" twice and again in the review round, `lunix-index` `behaviour`, `lunix-engine` `jcut`); each passed alone or on the next ci run, and the final ci run is green. The first stops were in `lunix-cli/tests/fsck_key.rs` ("busy: another process holds the volume lock", two different
tests); the file passed 10 of 10 alone and the third full ci run passed. Not caused by M5 as far as I can tell (no M5 code is
on that path); recorded as a flake of the shared host.

| gate item | test | measured | result |
|---|---|---|---|
| tip discovery | `chain_tip` (14): `find_tip_head_absent`, `_head_stale_low`, `_head_above_real_tip`, `_stale_list_probe_forward`, `_stale_list_empty_hint_valid`, `_stale_list_leftover_run_below_floor`, `_gap_is_chain_gap`, `_holes_below_chain_floor_ok`, `_kept_config_below_floor_ok`, `_empty_prefix_is_no_commits`, paging and stray keys, `_probe_is_bounded`, `RemoteCommitStore` get/list/tip and read-only | 14 of 14 | pass |
| verify, 3 crypto modes in each | `chain_verify` (10): `verify_broken_parent_hash`, `_decreasing_epoch`, `_forged_mac_integrity`, `_plain_checksum_only_detects_corruption`, `_spliced_chains`, `_transfer_and_delta_refused`, `_tip_vanished_is_rediscovered_once`, `_refused_get_is_store_not_evidence`, encrypted flips, good chain | 10 of 10 | pass |
| R4 and pins | `chain_r4` (11): `r4_rollback`, `r4_fork_at_height`, `r4_fork_above_floor_walk`, `r4_forkunverifiable_when_link_deleted`, `r4_floor_below_chain_floor_epoch_condition` (notice and attach with epoch above the pin; `ForkUnverifiable` otherwise; floor and `max_epoch` raised together, nothing raised on refusal), S3 floor slot with another hash is `Fork`, M3 refused GET is `Store`, `pins_max_epoch_above_chain`, `pins_crash_between_floor_and_epoch`, no-floor | 11 of 11 | pass |
| EPOCH write | `chain_claim` (18): `claim_epoch_clean` (+ token checks, pins raised only by `raise_pins`), `_retried_put_landed`, `_zombie_commit_in_between` (EPOCH, CONFIG), `_zombie_full_returns_needs_reconcile`, `_lost_to_equal_epoch`, `_transfer_occupant`, `_delta_occupant`, `_starved_after_16` (and the 16th round wins with one fewer), `_epoch_exhausted`, `_ambiguous_keeps_first_bytes`, `_install_failure_keeps_bytes`, occupant not a child or not authentic, transient read after 412 is `Ambiguous`, 403 PUT is `Store`, two seals differ in every mode, `claim_epoch_same_epoch_rival_identical_bytes`, own retry after a lost response is byte-equal | 18 of 18, 0 ignored | pass |
| crash points | `chain_crash`: the four `epoch.*` points x 3 modes; the restart is a new tenure at a higher epoch, adopts the predecessor's EPOCH and writes its own at the next slot (the same slot at `epoch.before_put`); at most one EPOCH of the first epoch, exactly one per epoch, floor and pins right | 12 of 12 cells | pass |
| race gate | `claim_race_8_way_500_rounds`: 8 worker threads, a lease holder against a late zombie publishing up to 3 FULLs at random moments, 3 crypto modes | 500 of 500 verify, exactly one EPOCH of ours, nothing else; zombie commits (FULLs and lower-epoch EPOCHs, so both `NeedsReconcile` and `adopt` are raced) landed before our EPOCH (0, 1, 2, 3): 191, 72, 44, 193, measured on the final tree | pass |
| `claim_race_same_epoch_rivals` (review) | six claimants of one epoch, one tip, a frozen clock, all 3 modes, about half of their first PUTs landing with a lost response, 150 rounds | exactly one confirmed, every other `Fenced{ours}` and nothing installed, one EPOCH on the bucket | pass |
| F8 | `f8_zombie_commit_before_our_epoch_write` (B replays A's commit, claims the next slot, A's next PUT is 412), `_after_` (A's PUT is 412, our EPOCH stands) | both | pass |
| proptest | `chain_verify_never_accepts_a_different_chain`, 2 000 cases, mutations {flip, drop, swap, replay, replace epoch, cut tail, none} | 1 128 verified to the oracle's own bytes, 872 rejected, 32 admitted differences (all a re-sealed tip, the one change no link pins) | pass |
| M2 per cause | engine unit `each_floor_cause_keeps_its_phase_1_verdict`; fsck unit `each_walk_cause_has_its_phase_1_wording`; fsck `r4_causes` (5): mismatch, missing, bad commit, bad link, unreadable; phase 1 `basic.rs` R4 tests unchanged | all | pass |
| format | `epoch_claim_nonce_is_at_offset_80_and_round_trips`, goldens, `epoch_rejections` (offsets moved 80 to 96), proptest round trip | | pass |
| iface | contract `raise_floor_and_epoch_raises_both_and_never_lowers` on the store, the testkit and the trivial fixture | | pass |

## Diff reviews (Fable 1 MUST 6 SHOULD; Opus 2 MUST 9 SHOULD 9 NIT), one round

Each MUST has a test that fails on the tree before the fix (checked by running it against the old code).

- **Fable MUST, a reader's `Corrupt` is not evidence.** `ChainError::from_get` / `from_open`; R4 maps `Unreadable` to `Store`
  whatever its kind, `Fork` only from the codec (`BadCommit`), the chain rule and genesis; same in `verify` and in the claim's
  occupant read. Test `r4_oversize_get_below_chain_floor_is_store_not_fork`.
- **Opus MUST 1, nested keys.** `parse_commit_key` strips the `commits/` prefix and takes exactly 16 lowercase hex digits.
  `find_tip_pages_through_a_long_listing_and_ignores_stray_keys` now has `commits/tmp/...` keys.
- **Opus MUST 2, single-use claim.** A second `claim` after a success is `ClaimError::AlreadyClaimed`, with no I/O.
  Test `claim_epoch_is_single_use`.
- **Race (Fable S2):** the zombie writes FULLs and EPOCHs (so `adopt` is raced), and `claim_race_same_epoch_rivals` is the
  byte-equal and rival path after the nonce (histogram above, rerun on the final tree).
- **Other fixes:** Fable S1 (`unknown_put_at` cleared when a foreign occupant is read; `claim_epoch_ambiguous_then_zombie_full_then_reconcile`),
  S3 and Opus S8 (iface contract test `two_seals_of_one_slot_differ`, so M9's `seal` cannot ship a constant nonce), S4 (an
  unreadable `head` is `Store`, `find_tip_with_an_unreadable_head_is_a_store_error_not_no_hint`), S5 and Opus S9 (three `refresh`
  tests), S6 (the vacuous assertion is gone, the reason is in the test); Opus S1 (a read is cached only after it authenticated,
  `a_damaged_read_is_not_cached`), S2 (a LIST cursor that does not advance is refused), S3 (`EpochConfirmed` is not `Clone`
  or `PartialEq`, doc test, and the doc says the volume comes from the entry point's own handle), S4 (`PinRaise` has private
  fields and one constructor from a verified chain), S5 (a bad commit at the floor's own height is `Fork`,
  `r4_floor_slot_that_is_present_and_not_authentic_is_fork`); NIT 1 (`SlotOverflow`), NIT 2 (the sealed bytes are opened
  before `install`), NIT 7 (the duplicate test is gone, the "8-way" wording is explained), NIT 9 (`head` matches by kind, the
  `_ =>` arm of `tip()` is explicit).
- **Left, with the reason:** Opus S6 and S7 (collapse `CommitCodec::verify_chain` into `hash_at_floor`, share the floor-raise
  rules between the store, the testkit and the new method): each touches phase 1 code paths and tests outside M5 for no
  behaviour change; better in a cleanup with the M13 attach wiring. Opus NIT 3 (unreachable arms kept so a new variant must
  be handled), NIT 4 (the cap constant stays hand-computed with its derivation in the comment), NIT 5 (`u64` epochs match
  `LocalPins.max_epoch`), NIT 8 (proptest mutation bias: the 1 128 figure includes mutations below the floor that are
  correctly not read, the property is unchanged), NIT 9 remainder (`FamilyId([0;16])` in the testkit's created pins,
  `ClaimPoints` as a second hook, two copies of the window). Fable "not counted": the whole-window cache is a bound to add
  before fsck (M15) uses it. Opus NIT 6: **phase 1 mapping is not literally unchanged**: `Refused`, `Busy` and `Unsupported`
  from a commit read, and a `BadCommit` of those kinds, are `Store` in the engine where phase 1's catch-all said `Fork`; the
  local store never emits them on that path, and `each_floor_cause_keeps_its_phase_1_verdict` asserts the new mapping.

## Review map (Fable design review)

M1 nonce (above). M2 `lunix_iface::chain` and its per-cause tests. M3 `r4_refused_get_is_store_not_fork`,
`verify_refused_get_is_store_not_evidence`, `claim_epoch_transient_read_after_412_is_ambiguous`. M4 the two stale-list tests.
M5 `EpochConfirmed`. M6 `chain_crash`. S1 `refresh` (three tests; wired by M13/M16). S2
`pins_crash_between_floor_and_epoch`. S3 `r4_floor_slot_that_survives_with_another_hash_is_fork`. S4 rounds and the debug
assert. S5 `claim_epoch_install_failure_keeps_bytes`. S7 `verify_tip_vanished_is_rediscovered_once`. S8
`claim_epoch_ambiguous_keeps_first_bytes`. S6 below.

## Spec gaps for the lead

- **M14 (S6).** Remote commit deletes must keep leftovers contiguous with the window (ascending, next batch only after the
  previous one is confirmed), or never leave a FULL with its whole window below a hole. Otherwise a fresh host with a lagging
  LIST and no usable `head` can discover and verify an old run. M5 cannot close it: with no hint, the highest listed key is
  all discovery has.
- **Plan text, M5 reuse note:** the pure function lives in `lunix_iface::chain`, not `lunix_store::chain`.
- **Plan text, M5 crash points:** the restart after each `epoch.*` point is a new tenure at a higher epoch that adopts the
  predecessor's EPOCH (reconcile (c)) and writes its own; it never "accepts its own bytes" (the lead rewords the sentence).
- **M6, M7, M12, M14** take `&EpochConfirmed` in every destructive entry point (mark, evict, commit delete, orphan and ordinary
  delete, dedup) and call `check` with the live `AuthorityState`; M6 must not mint epoch `2^24 - 1`.
- **M9 (engine `seal`):** draw the 16-byte claim nonce from the OS CSPRNG once per `seal` of an EPOCH.

## FREEZE items found

EPOCH `claim_nonce` (signed off 2026-12-07). No other layout, `volume.json` key or path was added; `head` uses the signed FZ1 body.

## rust-skills (digest) conflicts

None that change behaviour.

## Skipped or not run

No MinIO or provider cell (none belongs to M5). The model's F8 trace is not loaded from JSON (no `lunix-model`
dev-dependency was granted): `chain_race.rs` holds the two F8 orders as fixed sequences; M17 does the conformance replay.

## Deferred

`publish_head` is called by nothing yet (M7 P4). `refresh` and `attach_checks` are not wired into an attach flow (M13, M16).
A DELTA occupant larger than `COMMIT_GET_CAP` (a DELTA object may be 68 MiB) reads as `OccupantUnauthenticated` rather than
`Unsupported`.

## Crash points added

`epoch.before_put`, `epoch.after_put`, `epoch.after_local_write`, `epoch.after_floor` (`lunix_iface::crashpoint!`, and the
`ClaimPoints` hook the tests use). Testkit fault points `pins.floor_epoch.before` and `.after`.

## New local-only files

None.

## Remote disk use

Well under the 40 GiB budget; `target/` is removed after this report.
