# Report: p2 M2 `model` (the Stateright model of cut, commit and lease)

**Status: STOPPED for the lead.** The correct model found a counterexample (I10, below), and the
exhaustive gate is out of reach at the plan's bounds with this model (state counts below). Nothing
was weakened to pass; the invariant stays as written and the trace is the finding.

## Header

- Milestone M2 `model`, branch `p2/model`, base `5857b240` (main), final commit: the one that adds
  this report. Date 2026-12-06. Kernel 7.0.0, 16 CPUs on the host (checker runs used 8 threads,
  builds `-j 4`), rustc 1.98.1, no fio, no MinIO. Root not used. Backend: none (a model).
- stateright `=0.31.0` as pinned. No dependency added (no serde: `trace.rs` has its own small JSON
  reader and writer, so `Cargo.lock` is untouched). Only `crates/lunix-model/**` changed.

## What is built

`crates/lunix-model`: `state.rs` (bucket, owners, ghosts), `model.rs` (actions, guards, effects,
`Params`, the 13 `Mutant`s), `props.rs` (I1-I11, I7d, L1-L3, coverage properties), `symmetry.rs`
(owner renaming for `symmetry_fn`), `trace.rs` + `json.rs` (a `Trace` of `{actor, action, args}`
steps with the bucket after each, JSON round trip, replay), `examples/probe.rs` (sizing runs),
`tests/{exhaustive,mutants,replay,smoke}.rs`. The lease, EPOCH, FULL, reconcile (a)-(e), publish
(P2/P3 with 412 outcomes), the delete rules (mark, recheck, orphan after the own EPOCH, depth guard),
the cross-epoch dedup rule, evict, commit delete, restart (persisted condemned flags, local chain,
floor) and the rollback floor are modelled as the plan and the two Fable reviews state them;
`adopt` takes only strictly lower epochs, restarts adopt and then claim at the next slot,
`install` is the same-tenure half of `seal`.

## Gates

| gate item | command | result |
|---|---|---|
| `two_owners` exhaustive, no counterexample, >= 1 000 000 states | `cargo test -p lunix-model --release --test exhaustive -- --ignored` | **not met**: see "Findings" 1 and 2 |
| `steal_three_owners` | same | **not run** (stopped) |
| 13 mutants caught by the named invariant | `--test mutants -- --ignored` | **not run** to completion; `m_skip_slot_check` was caught (I1) at small bounds by `tests/smoke.rs` on an earlier revision of the model (not re-run since) |
| `trace_roundtrip` | `--test replay` | written, not run on the host |
| fmt, clippy `-D warnings` on `lunix-model` | `tools/remote.sh run ...` | green |
| `tools/ci.sh`, check-features, check-ownership | | not run (stopped before the gate) |

## Findings

### 1. Counterexample for I10 on the correct model (a design finding or a definition gap)

`I10_named_object_exists`: "an object named by any commit of a live owner's local chain exists
locally or in the bucket." Found with 2 owners (SLOTS 6, OBJ 1, TMAX 4, EMAX 3); depth 31, found by
depth-limited DFS. Steps (`o0`, `o1` are the owners; `X` is the first segment of epoch 1; `t` the tick):

```
 0 o1 Acquire(wall offset +1)        epoch 1
 1 o1 Reconcile   2 EpochPut   3 EpochInstall            E1 at slot 0, o1 Live
 4 o1 Full(new X)                    f1 names {X}
 5 o1 Full(drop X)                   f2 names {}
 6 o1 Write  7 Mark  8 Upload(X)  9 Publish(f1)
10 o1 Renew(-1)  11 LandPub seen     f1 on the bucket at slot 1, o1 pubtip 2
12 o1 Evict(X)                       allowed: X is in the bucket, only f2 is unpublished and names nothing
13 o1 DelCommit                      slot 0 (E1) deleted: below the window of f1
14 o1 Publish(f2)  15 LandPub unseen f2 on the bucket at slot 2, o1 does not learn it
16 o1 Publish(f2) again             (resend after the unseen landing)
17 o1 Crash  18 Restart             o1 Idle, its resend still in flight
19 LandPub unseen (412 equal)  20-21 Tick, Tick     t = 2
22 o0 Acquire(offset +1)            the lease (renewed at t 0 with offset -1) is past deadline + allowance: legal takeover, epoch 2
23 o0 Reconcile = case (e)           window = f2, X is dead in it
24 o0 EpochPut  25 EpochInstall     E2 at slot 3, o0 Live
26 o0 Orphan(X)                     X: epoch 1 < 2, named by no root: DELETE sent (rules 4c, 5)
27 o0 Release (detach)
28 o1 Acquire (lease released), epoch 3, phase Claiming, **not yet reconciled**
29 LandGc(o0)                       X is deleted from the bucket
```

State after step 29: o1 is `Claiming` (epoch 3) and its stale local chain `[E1, f1, f2]` still has
`pubtip = 2`, so its roots are f1's names, `{X}`; `X` is neither in o1's local files (evicted) nor in
the bucket (legitimately deleted by epoch 2: dead in the chain o0 adopted). Everything done is
allowed by the rules: the evict (published object), the orphan delete (own EPOCH confirmed, unnamed
by any root), the restart.

The model's reading: the violated state is **before o1's attach reconcile**, where its chain is
stale by design (reconcile (a)/(c) will replace it by the bucket's chain, and nothing but
`Reconcile` reads the stale chain). So either I10 is a definition gap ("live owner" should mean
reconciled and attached) or it points at something real: a returning host whose local chain names an
evicted object that another tenure deleted must not use that chain before the reconcile (publish of
a backlog, a dedup against its index, a GC mark all read it). The plan says STOP; I did not narrow
I10 to reconciled owners (an edit I drafted and reverted). **Lead's decision needed:** state
"live owner" in I10 as `Live` or `Fencing`, or `Claiming` after its reconcile, and confirm that no
step before the reconcile reads the pre-reconcile chain, or give another reading.

The trace is deterministic: replay the action list above from the initial state of
`Params { owners: 2, slots: 6, tmax: 4, emax: 3, obj: 1, .. }` (the `probe` example with
`OWNERS=2 TMAX=4 EMAX=3 SLOTS=6 OBJ=1 STOP=1 DEPTH=32` prints it).

### 2. The plan's bounds are not tractable for this model (state counts)

With the full rule set the reachable space at the plan's bounds is far above the gate's budget
(30 min, 8 GiB). Depth-first, 8 threads, symmetry off unless stated, `target_state_count` cap on
generated states (a run that reaches its cap is **not** complete):

| bounds | owners | unique states when stopped | time | complete |
|---|---|---|---|---|
| SLOTS 6, OBJ 3, TMAX 8, EMAX 3 (the plan) | 2 | 502 128 906 | 250 s (timeout) | no |
| same, budgets (renewals 2, crashes 2, 2 cuts per tenure, backlog 2), owner symmetry | 2 | 70 339 901 at 600 M generated | 70 s | no |
| same with OBJ 1 | 2 | 71 518 464 | 50 s | no |
| same, 1 owner | 1 | 109 958 695 | 50 s | no |
| SLOTS 4, OBJ 1, TMAX 8, EMAX 3, 1 owner | 1 | 5 969 193 | 10 s | **yes** |
| SLOTS 4, OBJ 1, TMAX 4, EMAX 2 | 2 | 63 941 433 | 30 s | **yes** |

Memory is not the limit (about 18 bytes per state, 4.7 GiB at 260 M states); the space is. Even one
owner with all bounds exceeds 1.1e8 states. The model keeps per-owner chains, object sets, flags,
in-flight requests and time, and the owners' histories multiply. I cut what a rule does not need
(upload is atomic, one in-flight publish and one in-flight delete system-wide, wall-clock offsets
chosen at the lease write and at the takeover instead of per-owner state, expired times
canonicalised, one tracked evicted segment, `Pause` subsumed by interleaving plus
`LandPub/LandGc(.., seen=false)`), and it is still too big. What would bring it inside the budget
needs a decision of yours (any of: OBJ 1 by data independence of the object rules, SLOTS 5, TMAX 6,
EMAX 3 with at most one FULL cut per tenure, or a split of the chain/lease invariants from the
object invariants into two runs with the same constants).

## Decisions taken where the plan was silent

- `retain_last = 1` (a FULL's window is itself and what follows); CONFIG folded into EPOCH (both are
  control commits that `adopt` takes); a late create below the retained floor is not modelled.
- Roots of an owner = names of the FULLs from its newest confirmed FULL on, plus every FULL above its
  pin (the `Unpublished` roots); the pin and the floor rise with the verified tip together.
- Wall clocks: a lease write and a takeover use one of the two extremes of the allowance; an offset
  inside them only delays a takeover. Configuration 2 (`Steal` always enabled) uses offset 0
  because a steal covers every takeover time.
- `Orphan` and `Delete` both set the condemned flag when sent (a dedup then skips the id).
- I7 is checked on the DELETEs in flight (a landed one shows as I3); I8 is a flag set at the send;
  I1 a flag set when a create-only PUT overwrote. `m_delete_without_valid_until` is caught by the
  depth property `I7d`, and the test asserts I7 still holds under it; L3 is an `always` property
  ("no honest set-aside") because a reachability form cannot tell the mutant apart (the correct
  interleaving stays reachable in the mutant); `L3r` is the reachability counterpart.
- I10 "live" = attached and not superseded by a commit of a higher epoch (the first reading; see
  Finding 1 for the stale-claimant case).

## Spec gaps for the lead (evidence from the model)

- The reading of "live owner" in I10 (Finding 1).
- Reconcile with a floor below the bucket's retained window is modelled as the plan's G4 rule (epoch
  condition on `pins.max_epoch`); a returning host's local commits above its floor then count as
  divergent (case d).

## Skipped, not run, deferred

The exhaustive runs, the mutant runs, `trace_roundtrip` on the host, `tools/ci.sh`,
check-features and check-ownership were not run (stopped at the counterexample and the sizing
result). `tests/{exhaustive,mutants,replay}.rs` are written against the plan's gate and marked
`#[ignore]` for the long ones. Coverage properties (`Params::track`) exist for the reconcile cases,
the three ways of taking the lease, delete sent and landed, commit delete, evict and fence.

## Remote disk use

`target/` of the model directory on the host removed at the end; the source tree is a few
megabytes.
