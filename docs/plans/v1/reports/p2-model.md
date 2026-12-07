# Report: p2 M2 `model` (the Stateright model of cut, commit and lease)

## Header

- Milestone M2 `model`, branch `p2/model`, base `f737adae` (main at the rebase), final commit: the
  one that adds this report. Date 2026-12-07 (Opus review fixes 12). Kernel 7.0.0, 16 CPUs on the host (checker runs 8
  threads, builds `-j 4`), rustc 1.98.1. No fio, no MinIO, no root. Backend: none (a model).
- stateright `=0.31.0` as pinned. No dependency added (no serde: `json.rs` is a small reader and
  writer, so `Cargo.lock` is untouched). Only `crates/lunix-model/**` and this report changed.

## What is built

`crates/lunix-model`: `state.rs` (bucket, owners, ghosts, `normalise`), `model.rs` (actions,
guards, effects, `Params`, the 15 `Mutant`s), `props.rs` (I1-I12, I7d, L1-L3, coverage
properties), `symmetry.rs` (owner renaming for `symmetry_fn`), `trace.rs` + `json.rs` (a `Trace` of
`{actor, action, args}` steps with the bucket after each, JSON round trip, replay),
`examples/probe.rs` (sizing, counterexample printing and the random-walk runner),
`tests/{exhaustive,mutants,replay,regression,smoke}.rs`.
Modelled as the plan and both Fable reviews state them: lease with ETag CAS, create-only commit
slots, EPOCH and FULL commits, attach reconcile (a)-(e), publish with the 412 outcomes, mark and
recheck, orphan delete only after the own EPOCH, the depth guard, the cross-epoch dedup rule,
evict, commit delete, restart (persisted condemned flags, chain, floor), the G4 floor rule,
strict `adopt` (lower epochs only), restarts adopt and claim at the next slot.

## Gates (command: `cargo test -p lunix-model --release --test <t> -- --ignored`, through `tools/remote.sh`)

| gate item | bounds | result |
|---|---|---|
| A `two_owners`, exhaustive, complete, no counterexample, >= 1e6 states | `Params::gate_two`: 2 owners, EMAX 3, OBJ 2, SLOTS 5, TMAX 2, TTL 3, SKEW 1, renewals 1, crashes 1, cuts per tenure 2, backlog 2, owner symmetry | **pass** (after the Opus M1 fix): 380 579 450 unique (2 952 742 337 generated), depth 97, 370 s, 8 threads, **peak RSS 4 803 852 kB (4.6 GiB)** |
| C `steal_three_owners`, exhaustive, complete | `Params::gate_steal`: 3 owners, steal, EMAX 3, OBJ 2, SLOTS 4, TMAX 2, cuts 1, backlog 1, renewals 1, crashes 1, symmetry | **pass**: 42 822 315 unique (311 066 546 generated), depth 100, 72 s (shared the host with a second test), no counterexample |
| C larger: same, SLOTS 5 | probe run before the Opus fixes (symmetry, 8 threads) | 268 237 443 unique, 450 s, no counterexample; **not rerun after M1** (the claim is withdrawn) |
| 18 mutants, each caught by its named property | per mutant, below | **pass** (`tests/mutants.rs::all_mutants`), each in under 7 s |
| every counterexample needs its mutant (Opus M3) | `counterexamples_need_their_mutant` | **pass**: the correct model refuses the enabling step for 17 mutants; `m_floor_at_local_commit` changes an effect, so every step is enabled and I9 holds along the replay |
| coverage at A (`coverage_two_owners`) | track ghosts, DFS stops when all are found | **pass**: reconcile (a)-(e), lease taken after release and after expiry, delete sent and landed, commit deleted, evicted, fenced, late landing after a higher EPOCH, crash with a PUT in flight that lands after the restart |
| coverage at C (`coverage_steal_three_owners`) | SLOTS 3 (the ghosts multiply states; SLOTS 4 ran out of memory at 8.4 GiB) | **pass**: the same list plus lease taken by steal and three distinct owners with confirmed EPOCHs. Lease taken after expiry is **not reachable at C** (offset 0, tick 2: the deadline plus the allowance is tick 4); it is reached at A |
| `m_delete_without_valid_until` does not need I7 | A, full run | **pass**: 401 394 676 unique, 391 s; I7d violated, I7 holds |
| `trace_roundtrip` (sampled paths and every counterexample) | | **pass** |
| regression: stale-claimant trace and Finding 3 trace | | **pass** on the correct model, fail under the mutants |
| B: random walks at the plan's bounds, fixed seeds | `Params::normal` and `Params::steal` (SLOTS 6/5, OBJ 3, TMAX 8, EMAX 3, budgets 2/2/2/2) | **pass, no violation** (rerun after the Opus fixes): 2 owners 866 358 958 walks, 27 353 812 280 states visited (1 h, 4 threads); 3 owners (steal) 943 361 744 walks, 23 949 555 973 states (1 h); 300 steps per walk, per-thread xorshift seeds fixed in the probe (`WALK=1`) |
| fmt, clippy `-D warnings` | | green |
| `tools/ci.sh` (includes check-features, check-ownership) | | **green** on the final tree (`ci: all green`: fmt, clippy, workspace tests, check-features, check-ownership `model ok`) |

### Mutants (bound A unless named)

| mutant | named property | bound | states to the counterexample |
|---|---|---|---|
| m_skip_slot_check | I1 | A | 1 628 |
| m_epoch_may_drop | I2 | A | 6 108 640 |
| m_publish_before_upload | I3 | A | 1 614 |
| m_delete_without_valid_until | I7d | A | 1 614 |
| m_delete_unpublished_named | I8 | A | 1 646 |
| m_floor_at_local_commit | I9 | A | 1 617 |
| m_renew_without_ifmatch | I5 | A | 28 163 |
| m_no_skew_allowance | I5 | A | 1 639 |
| m_dedup_old_epoch_unmarked | I3 | A with SLOTS 6, no renewals, no crashes | 5 153 032 |
| m_epoch_at_bucket_tip_with_backlog | L3 | A | 12 559 |
| m_orphan_gc_before_epoch | I3 | A with SLOTS 4, no renewals, no crashes, cuts 1, backlog 1 | 9 399 |
| m_evict_before_publish | I10 | A | 1 591 |
| m_pin_dropped_before_confirm | I8 | A | 1 639 |
| m_use_chain_before_reconcile (lead) | I12 | A | 12 586 |
| m_destructive_while_claiming (lead) | I12 | A | 1 621 |
| m_mark_while_claiming (Opus M4) | I12 | A | 12 497 |
| m_dedup_while_claiming (Opus M4) | I12 | A | 4 730 |
| m_commit_delete_while_claiming (Opus M4) | I12 | A | 1 607 |

The two with their own bound need a sixth slot (two more tenures after a FULL that dropped the
object) or a smaller budget (the zombie's commit has to land in a run with no renewal); at bound A
a depth-first search does not reach them within 200 s, and they are caught within 2 s at the named bound.

## Opus review 12 (4 MUST closed)

- **M1** The reconcile floor check now follows the plan's R4: it refuses (`ForkUnverifiable`) only when a
  link on the walk from the tip down to the floor was deleted (`cdel`) and the window's epoch is not
  above `pins.max_epoch`; otherwise it walks and continues (a mismatch at the floor is `Fork`). This
  reopened the crash-mid-publish states; A and C were rerun from scratch (numbers above).
- **M2** The gate asserts coverage (`tests/exhaustive.rs::coverage_*`): reconcile (a)-(e), lease taken
  after release, after expiry and by steal, delete sent and landed, commit deleted, evicted, fenced,
  and the new ghosts: late landing after a higher EPOCH, a crash with a PUT in flight landing after the
  restart, and three distinct owners with confirmed EPOCHs (a bitmask that the owner symmetry relabels).
  The old `C_THIRD` property (it named owner index 2) is gone. Where a property needs another bound it
  is named in the gate table (steal and three owners: steal config only; expiry: A only; the steal
  coverage run uses SLOTS 3).
- **M3** `counterexamples_need_their_mutant` replays each counterexample on the same bounds without the
  mutant: 17 mutants hit a step the correct model refuses; `m_floor_at_local_commit` changes an
  effect, so every step is enabled and I9 holds along the replay. (Running the correct model to
  completion at the SLOTS 6 bound of `m_dedup_old_epoch_unmarked` ran out of memory, 8.4 GiB; the
  replay is the alternative the review allows.) `m_epoch_may_drop` needed a guard: `PublishAhead` is
  refused unless the mutant is on.
- **M4** The I12 ghost is set by mark, commit delete, dedup (`Reference`) and a persisted-condemned
  `Delete` as well as evict, orphan delete, publish and upload, whenever the owner is `Claiming`. New
  mutants open them one at a time (`m_mark_while_claiming` for mark and ordinary delete,
  `m_dedup_while_claiming`, `m_commit_delete_while_claiming`), each caught by I12; the three existing
  I12 mutants stay. Finding 3's regression now appends `LandGc` and asserts I3 and, at the send, I7.
- SHOULD done: S5 (a released lease has ETag 0, so it matches no owner), S8 (`i7_is_falsifiable`: the
  dedup mutant breaks I7), N1 (the vacuous asserts removed), S7 and N5 stated below.
  SHOULD left at M2, done in M2b (section "M2b widening" below): S1 (guards by the owner's record
  instead of the bucket), S2 (dedup onto evicted segments), S3 (per-process in-flight slots), S4 (lost
  EPOCH/lease responses, depth fence on commit delete), S6 (detach from `Fenced`), S9 (epoch rule
  mutant), S10 (stale reads). N2-N4 and N6 are doc or trace-format points left for M17.
- S7: I10 exempts an owner superseded by a higher epoch (a Fencing reader's safety rests on the remote
  grace, which the model does not have). N5: `retain_last = 1`, so the roots are the newest FULL only;
  the M8 item 3 window is not exercised.

## Decisions and findings

**Lead decision 2026-12-06 (I10).** "Live owner" means `Live` or `Fencing`, i.e. the owner's own
EPOCH is confirmed. A reconciled claimant's window is revalidated by the create-only EPOCH slot, so
it may be stale until then. Two counterexamples led here, both traces kept as regressions
(`tests/regression.rs`):

1. *Stale claimant* (first stop): a returning owner whose pre-reconcile chain names an object it
   evicted and another tenure legitimately orphan-deleted.
2. *Finding 3* (second stop, 3 owners, steal): o2 (a stale tenure) cuts f2 dropping X while o0 steals
   and reconciles to a window f1 that still names X; f2 lands, o2 orphan-deletes X; o0 is `Claiming`
   and reconciled with a window that names a deleted object, and its EPOCH PUT at the next slot gets
   412 (f2) and sends it back to reconcile (e). **Resolved** by the decision above.

**Lead decision 2026-12-06 (I12).** The narrowing is sound only if nothing destructive runs before
the own EPOCH. I12, "no pre-EPOCH use": from the acquire until the own EPOCH is confirmed an owner
may only reconcile, upload new segments, publish backlog commits and PUT its EPOCH. The correct model
refuses mark, evict, commit delete, orphan and ordinary delete, and dedup for a `Claiming` owner
(publish and upload also need the reconcile first: that needed a model fix, they were enabled before
it). A ghost flag records any such step; the mutants `m_use_chain_before_reconcile` (publish and
upload before the reconcile) and `m_destructive_while_claiming` (evict or orphan delete for a
reconciled claimant) set it and are caught by I12.

**Bounds (lead decision 2026-12-06) and why they suffice.** The plan's bounds (OBJ 3, SLOTS 6,
TMAX 8) are not tractable for this model: depth-first with owner symmetry still exceeded 5e8 unique
states unfinished (and one owner alone 1.1e8). Bound A keeps what the rules interact through:
OBJ 2 (evict, dedup and orphan delete interact across two objects), EMAX 3 (a returning owner after
another tenure: A, B, A), two cuts per tenure and backlog 2 (a backlog with a FULL that drops an
object), one renewal and one crash (restart, takeover by expiry with skew at both extremes), SLOTS 5
(three EPOCHs and two FULLs), TMAX 2 (a lease written at tick 0 with offset -1 is takeable at tick 2
by an offset +1 owner: the worst skew pair, and one tick of `valid_until` margin). SLOTS 6, and TMAX 3
with SLOTS 5, did not complete in 8 GiB (about 4e8 states at the cap). Offsets are the two extremes
of the allowance (an offset inside them only delays a takeover); configuration 2 uses offset 0
because a steal covers every takeover time. Where a mutant needs a sixth slot it is run at a smaller
budget (table). B covers the plan's own constants by random walks, which prove nothing about
absence, only that no violation was met.

**Abstractions and deviations** (each also in the module docs).
- `retain_last = 1`; CONFIG folded into EPOCH; a late create below the retained floor not modelled.
- `Pause` is subsumed by interleaving plus `LandPub/LandGc(.., seen = false)` (a request that lands
  unseen); `Params::pause` can turn it on.
- Segment PUTs are atomic; one commit PUT and one DELETE in flight system-wide; one evicted segment
  tracked per owner; `known` = local plus that one.
- `m_delete_without_valid_until` is caught by the depth property `I7d`; I7 holds under it (the plan
  names I7 and also says the mutant is not required for I7). L3 is an always-property ("no honest
  set-aside") plus the reachability `L3r`, because the reachability form alone cannot tell the mutant
  apart. I7 is checked on DELETEs in flight (a landed one shows as I3); I8 is a flag set at the send.
- `normalise` merges states no step can tell apart (expired times, dead volatile fields); sound
  because time is only compared with a fixed reference.
- ETags are one value per writer (only equality with the owner's own ETag is asked).

## Spec gaps for the lead (evidence from the model)

- The plan's I10 needs the "own EPOCH confirmed" reading, and the claimant restriction (I12) is a
  rule M5/M8/M9 must state: no mark, evict, dedup, GC delete or commit delete between the lease and
  the confirmed own EPOCH. Publish of a backlog is allowed only after the reconcile.
- The plan's list of constants (OBJ 3, SLOTS 6, TMAX 8) cannot be explored exhaustively with the
  per-owner state the rules need; the bounds above are the replacement.

## Skipped, deferred, disk

Coverage properties with `Params::track` exist but are not part of the gate. No rust-skills (digest)
conflicts. Crash points added: none (a model). Remote disk: the model directory was well under the
40 GiB budget; `target/` removed at the end.

## M2b widening (Opus S1, S2, S3, S4, S6, S9, S10)

Branch `p2/model2`, milestone id `model2` (`tools/ownership.toml`: an addition, the crate plus this
report). The model matches the plan in the seven places the M2 review found it stricter. Each
widening is a `Params` switch, **on in `Params::normal()` and `steal()`** (so the B walks run with all
of them), **off in `gate_two()` and `gate_steal()`** (`Params::narrow()`): bounds A and C are the M2
model, and a rerun gives exactly the M2 numbers (A: 380 579 450 unique, 2 952 742 337 generated;
C: 42 822 315 unique, 311 066 546 generated). Nothing else changed in the narrow model; the
correct model with every switch on is counterexample-free in every family below.

### Switches

| switch | Opus | what the model now does |
|---|---|---|
| `own_record` | S1 | `evict` needs the commit that names the segment to be published (own chain below `pubtip`), not the segment in the true bucket (M12 rules 1-2); `publish` HEADs only names outside the tip's own set (M7 P2) |
| `dedup_evicted` | S2 | `Reference` may target a known, evicted segment; the cross-epoch rule (earlier epoch needs a mark of this tenure, not condemned) is unchanged |
| `procs` | S3 | in flight per owner and per process: the PUT and DELETE of a dead process or of a past attach (restart, detach, release) move to `zp`/`zginf` and land unseen (`LandOldPub`, `LandOldGc`), also after the restarted owner's EPOCH; no system-wide limit of one PUT and one DELETE; a restarted owner reconciles while the old PUT is in flight. A third request of an older process replaces the older (a request that never applies) |
| `lost_resp` | S4 | `EpochPutLost` (created, response lost) and the retry's 412 with a byte-equal occupant taken as success (an equal-epoch occupant that is not byte-equal stays `Fenced`); `AcquireLost` (applied, `lease_own` written) then either `AcquireReadBack` (rule 11: the read-back finds the process's own body, the attach goes on at the **same epoch** with the validity of the first send; no epoch is spent, so no dead end at EMAX) or, after a crash, the G6b reclaim at epoch + 1; and `RenewLost` (applied, owner's validity unchanged) |
| `cdel_flight` | S4 | commit-object DELETE sent under the depth fence (`t + del_margin <= valid_until`, `Live`), in flight (`cinf`), lands later (`LandCDel`, also after the sender's validity or death); keeps the newest EPOCH (the model's CONFIG, G13) |
| `fenced_detach` | S6 | `Detach` from `Fenced` (a restart without the crash, so `crash_max` is not spent), then `Acquire` again |
| `lease_gone` | S9 | `LeaseDelete` (once, at any time): `Missing`, the lease epoch is gone and `max(lease, chain, pins.max_epoch) + 1` matters; deleted under a valid tenure it voids I5's premise, so a ghost (`lease_gone_live`) exempts I5 and the owner's next renewal is `Missing` (Fenced) |
| `stale_reads` | S10 | `ReconcileStale(o, v)`: the attach reads a bucket tip of only `v` slots (an older version); `fl > v` is `Rollback` |

New properties: **I13** (no commit at or above the bucket's chain floor is deleted; with `cdel_flight`
the newest EPOCH stays, G13), and I9 now also asserts that no attach completed against a tip below the
floor (`rollback_att` ghost). I7 also judges the DELETEs of past processes.
Trace format: the new actions `LandOldPub`, `LandOldGc`, `LandCDel`, `EpochPutLost`, `AcquireLost`,
`RenewLost`, `Detach`, `ReconcileStale(v)`, `LeaseDelete` (env).

### Bounds and results (all families: 8 threads, owner symmetry, `--release`)

Common to every row: 2 owners, TMAX 2, EMAX 3, OBJ 2, backlog 2, renewals 1, cuts 2, crashes 1 unless
stated (bound A's values). Complete, no counterexample, every `sometimes` property reached.
| family (switches) | bounds beyond A | unique | generated | depth | time | peak RSS |
|---|---|---|---|---|---|---|
| OwnRecord (`own_record`, `dedup_evicted`) | A (SLOTS 5) | 381 413 374 | 2 979 883 287 | 98 | 516 s | 4.55 GiB |
| Procs (`procs`) | SLOTS 4, crashes 2 | 59 637 652 | 466 319 044 | 75 | 77 s | 1.14 GiB |
| LostResponses (`lost_resp`, `cdel_flight`) | SLOTS 4, renewals 2 | 99 967 516 | 888 450 345 | 86 | 149 s | 1.14 GiB |
| FencedDetach (`fenced_detach`) | A (SLOTS 5) | 408 104 829 | 3 096 289 362 | 101 | 543 s | 4.55 GiB |
| LeaseAndTip (`lease_gone`, `stale_reads`) | SLOTS 4, OBJ 1 | 97 131 192 | 675 040 550 | 73 | 122 s | 1.14 GiB |
| Wide (all eight switches) | SLOTS 4, OBJ 1, cuts 1 | 270 407 440 | 2 074 361 751 | 88 | 371 s | 4.55 GiB |

Procs, FencedDetach and OwnRecord use switches the re-check did not touch; their numbers are the
first measurements (the dedup enumeration fix moved OwnRecord from 380 701 754 to 381 413 374).

Sizing facts that fixed the bounds: Procs, LostResponses and LeaseAndTip at SLOTS 5 did not complete
(517 M, 553 M and 601 M unique at the 4.5e9-generated cap, 12.6 bytes per state). After the Opus
re-check made `LeaseDelete` possible under a valid tenure and added the acquire read-back, LeaseAndTip
at SLOTS 4, OBJ 2 grew to 532 M unique (9.5 GiB, over the 8 GiB gate) and Wide at SLOTS 4, OBJ 2 passed
9.4 GiB; segments do not matter for the lease and tip rules, so both use OBJ 1, and Wide also one cut per
tenure (456 M unique at cuts 2 did not complete under the cap). Bound A with every switch on is not
tractable either; the families are the replacement the brief allows.

### Coverage per family (`tests/families.rs`, depth-first, `Params::track`, every witness replays, holds every always-property and round-trips as a trace)

| family | properties reached |
|---|---|
| OwnRecord | `C_evict_of_absent_segment` (an evict of a segment the bucket lost, by the owner's record) |
| Dedup on an evicted segment | `C_dedup_on_evicted_segment`, now only for a segment of an **earlier tenure** (the cross-epoch rule): `dedup_on_evicted_earlier_epoch_coverage` (bound A with OBJ 1 and no renewal: 534 502 unique, 1 s) and `..._with_zombie_coverage` (the same with `procs` and one crash: `C_zombie_delete_after_successor_epoch`, `C_zombie_put_after_successor_epoch` and the dedup hit in one run, 10.9 M unique, 22 s). The earlier "three cuts" reason was wrong (the cross-epoch hit needs two); at the full bound A (OBJ 2, one renewal) the depth-first search does not reach the hit within 1.5e9 generated states (218 M unique), so it is asserted at the smaller bound, where the same guards and the same actions are in force. No guard was found over-strict |
| Procs | `C_zombie_put_after_successor_epoch` (a dead process's PUT lands after the restarted owner's own EPOCH; "successor" means the same owner's later tenure, a different owner's later EPOCH is `C_late_landing_after_higher_epoch`), `C_zombie_delete_after_successor_epoch`, `C_two_puts_in_flight`, `C_two_deletes_in_flight` |
| LostResponses | `C_epoch_response_lost`, `C_epoch_412_byte_equal_success`, `C_acquire_response_lost`, `C_acquire_reclaim_after_lost`, `C_acquire_readback_after_lost`, `C_renew_response_lost`, `C_commit_delete_late_landing`, `C_commit_delete_keeps_newest_epoch` |
| FencedDetach | `C_fenced_detach`, `C_fenced_reacquire_live` (a Fenced owner detaches, acquires again and is Live at epoch >= 2) |
| LeaseAndTip | `C_stale_tip_attach`, `C_acquire_after_lease_gone` |
| Wide | all of the above except the dedup hit, two DELETEs at once and the kept newest EPOCH (they need OBJ 2 or two cuts; proved in their families) |

Directed regressions (`tests/regression.rs`, replayed on the correct model, every always-property
holds along them): `zombie_put_lands_after_the_successors_epoch`,
`lost_epoch_response_then_byte_equal_412_is_success`, `fenced_owner_detaches_and_reacquires`.
A directed `zombie_delete_then_dedup_on_evicted_earlier_epoch` was not written by hand: the
`..._with_zombie_coverage` run finds such a path (zombie DELETE in flight, takeover, dedup hit) and
`coverage()` replays it asserting every always-property (I3 and I7 among them) along the path.

### Mutants (three new; each caught by its named property)

| mutant | named property | bound | states to the counterexample | replay with `mutant: None` |
|---|---|---|---|---|
| m_epoch_from_lease_only (S9: epoch = lease epoch + 1, chain and pins left out) | I2 | LeaseAndTip with EMAX 4 | 8 390 332 | every step is enabled on the correct model (it takes the higher epoch, which is below EMAX) and I2 holds along the whole path |
| m_rollback_unchecked (S10: an attach below the floor is not refused) | I9 | LeaseAndTip | 1 618 | the correct model refuses `ReconcileStale(0, 1)` (Rollback) |
| m_commit_delete_newest_config (S4/G13: the delete does not keep the newest EPOCH) | I13 | LostResponses | 1 621 | the correct model refuses `DelCommit(1)` at the step where the mutant takes slot 0 |

N1: `m_rollback_unchecked` is caught by a ghost (`rollback_att`) set on the step the mutant opens, and
`m_commit_delete_newest_config` by I13's clause that restates the keep rule: both prove the guard
exists, not what breaks without it, because the model has no mount that needs CONFIG and no bucket
that really rolls back. N3: the G13 keep uses the bucket's true newest EPOCH, looser than the code
(a zombie may delete its own EPOCH once a newer one exists); safe for checking.

The 18 older mutants are caught as before (`all_mutants`, each in under 10 s) and
`counterexamples_need_their_mutant` shows a refused step for 18 of 21 (`m_floor_at_local_commit`,
`m_renew_without_ifmatch` and `m_epoch_from_lease_only` change an effect or take another path: every
step is enabled and the named property holds along the replay). `depth_mutant_is_not_required_for_i7` at A:
401 394 676 unique, 540 s, I7 holds. `i7_is_falsifiable`, `trace_roundtrip_counterexamples` and the
sampled-path round trips (A, C, normal, every family) pass.

### Opus re-check (R1-R5, N1-N4)

- **R1 (MUST)** done: see the dedup row above. The coverage bit now means an evicted segment of an
  earlier tenure; two asserted runs, one with a takeover, a crash and a past process's DELETE.
- **R2** left, with the reason: `retire_requests` keeps one request of a past process per kind; a
  third process's reconcile therefore cannot see an older PUT land. Keeping a queue of two adds a
  `(slot, commit)` pair to every owner; the case needs two crashes and a diverging reconcile between
  them, and Procs has `crash_max` 2 for the one-older-PUT part only.
- **R3** done: `AcquireReadBack` (same epoch, validity from the first send, so no dead end at EMAX);
  the reclaim at epoch + 1 stays for the crash case. Coverage `C_acquire_readback_after_lost`.
- **R4** left: S10 models a shorter tip only. A stale lease (`LeaseStale`) cannot change an acquire in
  this model (the CAS would fail on the real ETag), and a stale view that still shows a deleted commit
  is the same as the current `cdel` for every check the reconcile makes. Both are abstractions, named.
- **R5** done: `LeaseDelete` at any time, once; under a valid tenure it sets `lease_gone_live`, which
  exempts I5 only; the owner's renewal on the missing lease is Fenced (explored).
- **N2** done: the mutant's bound has EMAX 4 and its replay is accepted by the correct model. **N4**
  noted in the coverage table.

### Gate

- exhaustive A and C (switches off), rerun after the re-check changes: 380 579 450 unique, 514 s, 4.55 GiB; 42 822 315 unique, 59 s. Coverage runs A and C: all reached.
- Families, mutants, regression, replay, smoke: green (above).
- B random walks, all switches on, at the plan's bounds (`Params::normal()`: SLOTS 6, OBJ 3, TMAX 8, EMAX 3, budgets 2/2/2/2; and `steal()`: 3 owners, SLOTS 5), run concurrently, 1 h each, 4 threads each, fixed seeds, 300 steps per walk: after the re-check changes: 2 owners 525 998 065 walks, 17 597 443 963 states visited, 0 violations; 3 owners (steal) 484 132 934 walks, 14 516 677 782 states, 0 violations (before them: 706 824 273 / 18.85 billion and 656 607 716 / 16.04 billion, 0 violations). The checker runs and walks ran detached outside the host build lock (builds under it).
- `tools/ci.sh` on the final tree: `ci: all green` (fmt, clippy, workspace tests, check-features, `check-ownership: model2 ok`). One earlier run failed `lunix-cli` `fsck_key` while the walks loaded the host; the test passes alone and in the rerun (unrelated to this crate).
- Remote `target/` removed at the end.
